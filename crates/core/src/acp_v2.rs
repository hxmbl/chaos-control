//! ACP **v2 draft** session driver (`unstable_protocol_v2`).
//!
//! Status: draft protocol. claude-agent-acp 0.97.0 selects v2 when offered;
//! live-verified against it signed out: initialize, `session/new` with the HTTP
//! chat MCP server, prompt acceptance and `state_update` running -> idle (with
//! an `error` stop: "Authentication required"). Agent output, tool calls and
//! permission requests over v2 are not verified live yet (they need a signed-in
//! agent). codex-acp 0.16.0 answers v1. The scripted fake agent's v2 mode
//! covers agent output, tool calls, permission requests and cancel
//! (`tests/v2.rs`).
//!
//! Final text: agent messages are keyed by `messageId`. Chunks append to their
//! message, an `agent_message` snapshot replaces it. Tool calls are keyed
//! upserts: only a `toolCallId` not seen this turn is a new call, which starts
//! a new final message and becomes the agent's activity.
//!
//! Acceptance point: the `session/prompt` response (v2 acknowledges acceptance
//! there), or an earlier `state_update` (`running` or `idle`) for the in-flight
//! turn, since the response is awaited on another task and the agent's updates
//! can overtake it. The turn ends at the next `state_update` of kind `idle`.

use std::sync::{Arc, Mutex};

use agent_client_protocol::{
    self as acp, Agent, Client, DynConnectTo,
    schema::{MaybeUndefined, ProtocolVersion},
    v2::{ConnectionTo as V2ConnectionTo, InitializeOutcome, schema as v2},
};
use futures::future::BoxFuture;
use tokio::sync::{mpsc, oneshot};

use crate::acp::{
    ChatToolsPreference, TrackedToolCall, Tracker, V2Open, choose_mcp, error_kind,
    v2_tool_kind_name,
};
use crate::adapter::*;
use crate::approval::{
    ApprovalBroker, ApprovalChoices, ApprovalDecisionKind, ApprovalOperation, ApprovalOutcome,
    ApprovalOutcomeState, ApprovalProvider, ApprovalRequest, ApprovalResolution, ApprovalScope,
    ProviderOption, next_request_id,
};
use crate::execution_mode::OperationKind;
use crate::protected_paths::{
    self, PathClassification, PathMatchContext, ProtectedPathsHandle, operation_from_acp_kind,
};
use crate::types::{BatchId, ChannelId, MemberId, ProjectId};
use std::time::{SystemTime, UNIX_EPOCH};

enum Cmd {
    Prompt {
        turn: BatchId,
        text: Arc<str>,
        done: oneshot::Sender<Result<(), AgentError>>,
    },
    Cancel,
    Close {
        done: oneshot::Sender<()>,
    },
}

struct V2Session {
    info: SessionInfo,
    cmd: mpsc::UnboundedSender<Cmd>,
}

impl AgentSession for V2Session {
    fn info(&self) -> &SessionInfo {
        &self.info
    }

    fn deliver(&self, turn: BatchId, prompt: Arc<str>) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let (done, rx) = oneshot::channel();
            self.cmd
                .send(Cmd::Prompt {
                    turn,
                    text: prompt,
                    done,
                })
                .map_err(|_| AgentError::new(AgentErrorKind::Transport, "session is closed"))?;
            rx.await
                .map_err(|_| AgentError::new(AgentErrorKind::Transport, "session is closed"))?
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            self.cmd
                .send(Cmd::Cancel)
                .map_err(|_| AgentError::new(AgentErrorKind::Transport, "session is closed"))
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let (done, closed) = oneshot::channel();
            if self.cmd.send(Cmd::Close { done }).is_err() {
                return;
            }
            let _ = closed.await;
        })
    }
}

enum Ready {
    Session(SessionInfo),
    Fallback,
    Failed(AgentError),
}

fn mcp_servers(kind: ChatToolsTransport, ep: &ChatToolsEndpoint) -> Vec<v2::McpServer> {
    match kind {
        ChatToolsTransport::Http => vec![v2::McpServer::Http(
            v2::McpServerHttp::new("chaos-control", ep.url.clone()).headers(vec![
                v2::HttpHeader::new("Authorization", format!("Bearer {}", ep.token)),
            ]),
        )],
        ChatToolsTransport::StdioBridge => {
            let b = ep.bridge.as_ref().expect("bridge chosen only when present");
            vec![v2::McpServer::Stdio(
                v2::McpServerStdio::new("chaos-control", b.command.clone())
                    .args(b.args.clone())
                    .env(vec![
                        v2::EnvVariable::new("CHAOS_MCP_URL", ep.url.clone()),
                        v2::EnvVariable::new("CHAOS_MCP_TOKEN", ep.token.clone()),
                    ]),
            )]
        }
        ChatToolsTransport::None => Vec::new(),
    }
}

fn kind(k: &v2::PermissionOptionKind) -> OptionKind {
    match k {
        v2::PermissionOptionKind::AllowOnce => OptionKind::AllowOnce,
        v2::PermissionOptionKind::AllowAlways => OptionKind::AllowAlways,
        _ => OptionKind::Other,
    }
}

/// Permission requests whose tool kind is Read/Search/Think are answered at once
/// only when they come from the harness's own built-in tools (not MCP-origin).
/// MCP-origin calls and unknown provenance go to the approval broker (fail closed).
/// See STRM-612 evidence matrix and STRM-924.
fn v2_is_mcp_origin(req: &v2::RequestPermissionRequest) -> bool {
    match &req.subject {
        Some(v2::RequestPermissionSubject::ToolCall(s)) => {
            let name = s.tool_call.name.value().map(|s| s.as_str());
            crate::acp::is_mcp_tool_name(name)
        }
        // No tool-call subject (or unknown subject) -> provenance unknown, fail closed.
        _ => true,
    }
}

/// Answers a permission ask for a `mcp__chaos-control__*` tool without
/// involving the user, regardless of execution mode (STRM-944): with the
/// harness's `allow_server_session` option when it offers one (Devin), and
/// otherwise with the recognised one-time allow (`auto_allow`, allow-once
/// before allow-always) — most harnesses ask on every MCP call and offer no
/// server-session option, and carding the human for Chaos Control's own
/// room tools is exactly the friction Hx flagged (#2209). The chat tools
/// themselves still run under token scope + domain rules. An exec/edit or
/// file-changing kind is never auto-answered, even with a chat-tool name,
/// and an ask with no recognised allow option returns `None` (fail closed
/// to the broker), so those prompts stay on the broker/mode rules.
fn v2_chat_tool_allow(req: &v2::RequestPermissionRequest) -> Option<v2::RequestPermissionResponse> {
    let (name, safe_kind) = match &req.subject {
        Some(v2::RequestPermissionSubject::ToolCall(s)) => (
            s.tool_call.name.value().map(|s| s.as_str()),
            matches!(
                &s.tool_call.kind,
                MaybeUndefined::Undefined
                    | MaybeUndefined::Null
                    | MaybeUndefined::Value(
                        v2::ToolKind::Read
                            | v2::ToolKind::Search
                            | v2::ToolKind::Think
                            | v2::ToolKind::Other
                    )
            ),
        ),
        _ => (None, false),
    };
    if !safe_kind || !crate::acp::is_chat_tool_name(name) {
        return None;
    }
    if let Some(o) = req
        .options
        .iter()
        .find(|o| o.option_id.0.as_ref() == crate::acp::ALLOW_SERVER_SESSION_OPTION)
    {
        return Some(v2::RequestPermissionResponse::new(
            v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new(
                o.option_id.clone(),
            )),
        ));
    }
    let opts: Vec<OptionKind> = req.options.iter().map(|o| kind(&o.kind)).collect();
    auto_allow(&opts).map(|ix| {
        v2::RequestPermissionResponse::new(v2::RequestPermissionOutcome::Selected(
            v2::SelectedPermissionOutcome::new(req.options[ix].option_id.clone()),
        ))
    })
}

fn v2_subject_tool_call(req: &v2::RequestPermissionRequest) -> Option<&v2::ToolCallUpdate> {
    match &req.subject {
        Some(v2::RequestPermissionSubject::ToolCall(s)) => Some(&s.tool_call),
        _ => None,
    }
}

fn v2_subject_tool_call_id(req: &v2::RequestPermissionRequest) -> Option<&v2::ToolCallId> {
    match &req.subject {
        Some(v2::RequestPermissionSubject::ToolCall(s)) => Some(&s.tool_call.tool_call_id),
        Some(v2::RequestPermissionSubject::Command(c)) => c.tool_call_id.as_ref(),
        _ => None,
    }
}

fn v2_operation(
    req: &v2::RequestPermissionRequest,
    tracked: Option<&TrackedToolCall>,
) -> OperationKind {
    let kind = match &req.subject {
        Some(v2::RequestPermissionSubject::ToolCall(s)) => match &s.tool_call.kind {
            MaybeUndefined::Value(k) => Some(v2_tool_kind_name(k)),
            _ => tracked.and_then(|t| t.kind.clone()),
        },
        Some(v2::RequestPermissionSubject::Command(_)) => return OperationKind::Command,
        _ => return OperationKind::Unknown,
    };
    operation_from_acp_kind(kind.as_deref())
}

/// The tracked call's operation kind, when one was recorded. Used as a
/// conservative second view when the ask supplies a different kind.
fn v2_tracked_operation(tracked: Option<&TrackedToolCall>) -> Option<OperationKind> {
    let kind = tracked?.kind.as_deref()?;
    Some(operation_from_acp_kind(Some(kind)))
}

fn dedup_paths(paths: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

/// Target paths the ask itself declares, applying ACP patch semantics: a
/// supplied field (including an explicit `null`) replaces the tracked call's
/// field, and an omitted (`undefined`) field falls back to the tracked call.
/// Empty means the harness did not expose a path after the patch.
fn v2_target_paths(
    req: &v2::RequestPermissionRequest,
    tracked: Option<&TrackedToolCall>,
) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let Some(call) = v2_subject_tool_call(req) {
        match &call.locations {
            MaybeUndefined::Value(locations) => {
                paths.extend(locations.iter().map(|l| l.path.0.clone()));
            }
            MaybeUndefined::Null => {}
            MaybeUndefined::Undefined => {
                if let Some(tracked) = tracked {
                    paths.extend(tracked.locations.iter().cloned());
                }
            }
        }
        match &call.raw_input {
            MaybeUndefined::Value(raw) => {
                paths.extend(protected_paths::paths_from_raw_input(raw));
            }
            MaybeUndefined::Null => {}
            MaybeUndefined::Undefined => {
                if let Some(tracked) = tracked
                    && let Some(raw) = &tracked.raw_input
                {
                    paths.extend(protected_paths::paths_from_raw_input(raw));
                }
            }
        }
    } else if let Some(tracked) = tracked {
        paths.extend(tracked.locations.iter().cloned());
        if let Some(raw) = &tracked.raw_input {
            paths.extend(protected_paths::paths_from_raw_input(raw));
        }
    }
    dedup_paths(paths)
}

/// Every target path reported for this call: the tracked call's fields plus
/// the ask's own. The conservative backstop so a replacement (including an
/// explicit `null`) cannot erase a protected target the same call exposed
/// earlier.
fn v2_reported_paths(
    req: &v2::RequestPermissionRequest,
    tracked: Option<&TrackedToolCall>,
) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let Some(tracked) = tracked {
        paths.extend(tracked.locations.iter().cloned());
        if let Some(raw) = &tracked.raw_input {
            paths.extend(protected_paths::paths_from_raw_input(raw));
        }
    }
    if let Some(call) = v2_subject_tool_call(req) {
        match &call.locations {
            MaybeUndefined::Value(locations) => {
                paths.extend(locations.iter().map(|l| l.path.0.clone()));
            }
            MaybeUndefined::Null | MaybeUndefined::Undefined => {}
        }
        if let MaybeUndefined::Value(raw) = &call.raw_input {
            paths.extend(protected_paths::paths_from_raw_input(raw));
        }
    }
    dedup_paths(paths)
}

fn v2_path_classification(
    req: &v2::RequestPermissionRequest,
    policy: &ProtectedPathsHandle,
    ctx: &PathMatchContext,
    tracked: Option<&TrackedToolCall>,
) -> PathClassification {
    let operation = v2_operation(req, tracked);
    let prior_operation = v2_tracked_operation(tracked);
    let current_paths = v2_target_paths(req, tracked);
    let reported_paths = v2_reported_paths(req, tracked);
    protected_paths::classify_patched_call(
        policy,
        ctx,
        operation,
        prior_operation,
        &current_paths,
        &reported_paths,
    )
}

/// Whether a v2 ask may take the read auto-allow fast path: a non-MCP
/// Read/Search whose exposed target path is classified safe. Everything else
/// (secret/unknown paths, Think/Other, edits, commands) goes to the broker.
fn v2_is_read(
    req: &v2::RequestPermissionRequest,
    policy: &ProtectedPathsHandle,
    ctx: &PathMatchContext,
    tracked: Option<&TrackedToolCall>,
) -> bool {
    matches!(
        v2_operation(req, tracked),
        OperationKind::Read | OperationKind::Search
    ) && !v2_is_mcp_origin(req)
        && v2_path_classification(req, policy, ctx, tracked).is_allowed()
}

fn track_v2_call(tracker: &mut Tracker, call: &v2::ToolCallUpdate) {
    let entry = tracker
        .tool_calls
        .entry(call.tool_call_id.to_string())
        .or_default();
    match &call.name {
        MaybeUndefined::Value(name) => entry.name = Some(name.clone()),
        MaybeUndefined::Null => entry.name = None,
        MaybeUndefined::Undefined => {}
    }
    match &call.kind {
        MaybeUndefined::Value(kind) => entry.kind = Some(v2_tool_kind_name(kind)),
        MaybeUndefined::Null => entry.kind = None,
        MaybeUndefined::Undefined => {}
    }
    match &call.locations {
        MaybeUndefined::Value(locations) => {
            entry.locations = locations.iter().map(|l| l.path.0.clone()).collect();
        }
        MaybeUndefined::Null => entry.locations.clear(),
        MaybeUndefined::Undefined => {}
    }
    match &call.raw_input {
        MaybeUndefined::Value(raw) => entry.raw_input = Some(raw.clone()),
        MaybeUndefined::Null => entry.raw_input = None,
        MaybeUndefined::Undefined => {}
    }
}

fn select_allow_v2(req: &v2::RequestPermissionRequest) -> v2::RequestPermissionResponse {
    let opts: Vec<OptionKind> = req.options.iter().map(|o| kind(&o.kind)).collect();
    match auto_allow(&opts) {
        Some(ix) => v2::RequestPermissionResponse::new(v2::RequestPermissionOutcome::Selected(
            v2::SelectedPermissionOutcome::new(req.options[ix].option_id.clone()),
        )),
        None => v2_cancelled(),
    }
}

fn v2_cancelled() -> v2::RequestPermissionResponse {
    v2::RequestPermissionResponse::new(v2::CancelledPermissionOutcome::new().into())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Surfaces an approval-required request to the user via [`ApprovalBroker`] and
/// answers with the option the user picked. Fails closed when no user decision
/// is available, so nothing approval-required is ever auto-allowed.
#[allow(clippy::too_many_arguments)]
async fn v2_broker_answer(
    req: &v2::RequestPermissionRequest,
    agent: MemberId,
    channel: ChannelId,
    turn: Option<BatchId>,
    harness: &str,
    broker: Arc<dyn ApprovalBroker>,
    classification: &PathClassification,
    kind: OperationKind,
    project: Option<ProjectId>,
) -> v2::RequestPermissionResponse {
    let now = now_ms();
    let cc_request_id = next_request_id("acp-v2", req.session_id.0.as_ref());
    let request = ApprovalRequest {
        cc_request_id: cc_request_id.clone(),
        provider: ApprovalProvider::Other(Arc::from("acp_v2")),
        provider_request_ref: Arc::from(req.title.as_str()),
        session_id: req.session_id.0.clone(),
        agent,
        channel,
        turn,
        operation: ApprovalOperation {
            action: Arc::from("acp_permission"),
            tool_name: None,
            summary: Some(Arc::from(req.title.as_str())),
            arguments: None,
            raw: Some(serde_json::to_value(req).unwrap_or_default()),
        },
        choices: ApprovalChoices::ProviderOptions {
            options: req
                .options
                .iter()
                .map(|o| ProviderOption {
                    id: o.option_id.0.clone(),
                    label: None,
                    kind: Some(Arc::from(match o.kind {
                        v2::PermissionOptionKind::AllowOnce => "allow_once",
                        v2::PermissionOptionKind::AllowAlways => "allow_always",
                        v2::PermissionOptionKind::RejectOnce => "reject_once",
                        v2::PermissionOptionKind::RejectAlways => "reject_always",
                        _ => "other",
                    })),
                    raw: None,
                })
                .collect(),
        },
        requested_at: now,
        context: Some(serde_json::json!({
            "path_policy": classification,
            "operation_kind": kind.as_str(),
            "project": project.as_ref().map(|p| p.as_str()),
            "harness": harness,
        })),
        grantable: false,
    };
    let decision = match broker.request_decision(request).await {
        Ok(decision) => decision,
        Err(_) => {
            let _ = broker
                .record_outcome(ApprovalOutcome {
                    cc_request_id,
                    state: ApprovalOutcomeState::Failed,
                    provider_reply: None,
                    execution_effect: None,
                    error: Some(Arc::from("approval broker failed")),
                    recorded_at: Some(now),
                })
                .await;
            return v2_cancelled();
        }
    };
    if decision.cc_request_id != cc_request_id {
        chaos_log::log(
            chaos_log::Level::Error,
            "adapter.acp",
            format!(
                "acp-v2 approval correlation mismatch: expected {}, got {}; failing closed",
                cc_request_id.as_str(),
                decision.cc_request_id.as_str()
            ),
        );
        let _ = broker
            .record_outcome(ApprovalOutcome {
                cc_request_id,
                state: ApprovalOutcomeState::Failed,
                provider_reply: None,
                execution_effect: None,
                error: Some(Arc::from("approval decision correlation mismatch")),
                recorded_at: Some(now),
            })
            .await;
        return v2_cancelled();
    }
    match decision.decision {
        ApprovalDecisionKind::Selected { choice } => {
            if let Some(o) = req.options.iter().find(|o| o.option_id.0 == choice) {
                let reply =
                    v2::RequestPermissionResponse::new(v2::RequestPermissionOutcome::Selected(
                        v2::SelectedPermissionOutcome::new(o.option_id.clone()),
                    ));
                let _ = broker
                    .record_outcome(ApprovalOutcome {
                        cc_request_id: decision.cc_request_id,
                        state: match o.kind {
                            v2::PermissionOptionKind::AllowOnce
                            | v2::PermissionOptionKind::AllowAlways => {
                                ApprovalOutcomeState::Allowed
                            }
                            v2::PermissionOptionKind::RejectOnce
                            | v2::PermissionOptionKind::RejectAlways => {
                                ApprovalOutcomeState::Denied
                            }
                            _ => ApprovalOutcomeState::Sent,
                        },
                        provider_reply: Some(serde_json::to_value(&reply).unwrap_or_default()),
                        execution_effect: None,
                        error: None,
                        recorded_at: Some(now),
                    })
                    .await;
                reply
            } else {
                let _ = broker
                    .record_outcome(ApprovalOutcome {
                        cc_request_id: decision.cc_request_id,
                        state: ApprovalOutcomeState::Failed,
                        provider_reply: None,
                        execution_effect: None,
                        error: Some(Arc::from("invalid ACP v2 decision choice")),
                        recorded_at: Some(now),
                    })
                    .await;
                v2_cancelled()
            }
        }
        ApprovalDecisionKind::NotResolved { resolution } => {
            let resolution_name = match resolution {
                ApprovalResolution::Lost => "lost",
                ApprovalResolution::Timeout => "timeout",
                ApprovalResolution::Disconnect => "disconnect",
                ApprovalResolution::Cancelled => "cancelled",
            };
            let _ = broker
                .record_outcome(ApprovalOutcome {
                    cc_request_id: decision.cc_request_id,
                    state: ApprovalOutcomeState::NotSent,
                    provider_reply: None,
                    execution_effect: None,
                    error: Some(Arc::from(format!("approval unresolved: {resolution_name}"))),
                    recorded_at: Some(now),
                })
                .await;
            v2_cancelled()
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn answer(
    req: &v2::RequestPermissionRequest,
    agent: MemberId,
    channel: ChannelId,
    turn: Option<BatchId>,
    harness: &str,
    approval_broker: Option<Arc<dyn ApprovalBroker>>,
    policy: &ProtectedPathsHandle,
    cwd: &std::path::Path,
    tracked: Option<&TrackedToolCall>,
    project: Option<ProjectId>,
) -> v2::RequestPermissionResponse {
    if let Some(allow) = v2_chat_tool_allow(req) {
        return allow;
    }
    let ctx = PathMatchContext::from_env(cwd);
    let classification = v2_path_classification(req, policy, &ctx, tracked);
    if v2_is_read(req, policy, &ctx, tracked) {
        return select_allow_v2(req);
    }
    match approval_broker {
        Some(broker) => {
            let kind = v2_operation(req, tracked);
            v2_broker_answer(
                req,
                agent,
                channel,
                turn,
                harness,
                broker,
                &classification,
                kind,
                project,
            )
            .await
        }
        None => v2_cancelled(),
    }
}

/// The text of the agent message `id`, added at the end if it is new.
fn message<'a>(t: &'a mut Tracker, id: &v2::MessageId) -> &'a mut String {
    let id = id.to_string();
    let i = match t.messages.iter().position(|(m, _)| *m == id) {
        Some(i) => i,
        None => {
            t.messages.push((id, String::new()));
            t.messages.len() - 1
        }
    };
    &mut t.messages[i].1
}

fn text_of(blocks: &[v2::ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            v2::ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect()
}

/// The turn's final message: the agent messages since the last new tool call.
fn final_text(t: &mut Tracker) -> String {
    std::mem::take(&mut t.messages)
        .into_iter()
        .map(|(_, text)| text)
        .collect()
}

fn outcome(stop: Option<v2::StopReason>) -> TurnOutcome {
    match stop {
        None | Some(v2::StopReason::EndTurn) => TurnOutcome::Completed,
        Some(v2::StopReason::Cancelled) => TurnOutcome::Cancelled,
        Some(v2::StopReason::Refusal) => TurnOutcome::Refused,
        Some(v2::StopReason::MaxTokens | v2::StopReason::MaxTurnRequests) => TurnOutcome::MaxTokens,
        Some(other) => TurnOutcome::Other(Arc::from(format!("{other:?}"))),
    }
}

pub(crate) async fn open(
    transport: DynConnectTo<Client>,
    req: &OpenSession,
    pref: ChatToolsPreference,
    model: Option<Arc<str>>,
    harness: Arc<str>,
) -> Result<Arc<dyn AgentSession>, V2Open> {
    let (ready_tx, ready_rx) = oneshot::channel::<Ready>();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    let tracker = Arc::new(Mutex::new(Tracker::default()));
    let events = req.events.clone();
    let cwd = req.cwd.clone();
    let endpoint = req.chat_tools.clone();
    let approval_broker = req.approval_broker.clone();
    let agent = req.agent;
    let channel = req.channel;
    tokio::spawn(run(
        transport,
        cwd,
        endpoint,
        pref,
        model,
        tracker,
        cmd_rx,
        ready_tx,
        events,
        approval_broker,
        req.protected_paths.clone(),
        req.project.clone(),
        agent,
        channel,
        harness,
    ));
    match ready_rx.await {
        Ok(Ready::Session(info)) => Ok(Arc::new(V2Session { info, cmd: cmd_tx })),
        Ok(Ready::Fallback) => Err(V2Open::Fallback),
        Ok(Ready::Failed(e)) => Err(V2Open::Failed(e)),
        Err(_) => Err(V2Open::Failed(AgentError::new(
            AgentErrorKind::Spawn,
            "agent exited during setup",
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    transport: DynConnectTo<Client>,
    cwd: std::path::PathBuf,
    endpoint: ChatToolsEndpoint,
    pref: ChatToolsPreference,
    model: Option<Arc<str>>,
    tracker: Arc<Mutex<Tracker>>,
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    ready_tx: oneshot::Sender<Ready>,
    events: EventSink,
    approval_broker: Option<Arc<dyn ApprovalBroker>>,
    protected_paths: ProtectedPathsHandle,
    project: Option<ProjectId>,
    agent: MemberId,
    channel: ChannelId,
    harness: Arc<str>,
) {
    let ready = Arc::new(Mutex::new(Some(ready_tx)));
    let ready_main = ready.clone();
    let (t_notif, t_main) = (tracker.clone(), tracker.clone());
    let (ev_notif, ev_main) = (events.clone(), events.clone());
    let session_cwd = cwd.clone();
    // The model the session runs, once session/new reported it. Used to
    // attribute usage updates that omit the model field.
    let session_model = Arc::new(Mutex::new(None::<Arc<str>>));
    let session_model_notif = session_model.clone();
    let session_model_connect = session_model.clone();
    // Set once the session is handed out; only then do exits become events.
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started_main = started.clone();
    // Created inside the connect closure; kept for session-scoped cleanup.
    let session_id_for_cleanup = Arc::new(Mutex::new(None::<Arc<str>>));
    let session_id_for_connect = session_id_for_cleanup.clone();
    let send_ready = move |r: Ready| {
        if let Some(tx) = ready_main.lock().expect("lock").take() {
            if matches!(r, Ready::Session(_)) {
                started_main.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let _ = tx.send(r);
        }
    };

    let result = Client
        .v2()
        .name("chaos-control")
        .on_receive_notification(
            async move |n: v2::UpdateSessionNotification, _cx: V2ConnectionTo<Agent>| {
                let mut out = Vec::new();
                let session_model = session_model_notif.lock().expect("lock").clone();
                {
                    let mut t = t_notif.lock().expect("lock");
                    match &n.update {
                        v2::SessionUpdate::AgentMessageChunk(chunk) if t.turn.is_some() => {
                            if let v2::ContentBlock::Text(text) = &chunk.content {
                                message(&mut t, &chunk.message_id).push_str(&text.text);
                            }
                        }
                        // A snapshot replaces what the chunks of that message said.
                        v2::SessionUpdate::AgentMessage(m) if t.turn.is_some() => {
                            match &m.content {
                                MaybeUndefined::Value(blocks) => {
                                    *message(&mut t, &m.message_id) = text_of(blocks);
                                }
                                MaybeUndefined::Null => message(&mut t, &m.message_id).clear(),
                                MaybeUndefined::Undefined => {}
                            }
                        }
                        // Tool calls are keyed upserts: only a call id not seen this
                        // turn is a new call. It starts a new final message and is
                        // the agent's activity; a later update to it (e.g. status
                        // `completed`) changes neither.
                        v2::SessionUpdate::ToolCallUpdate(call) if t.turn.is_some() => {
                            track_v2_call(&mut t, call);
                            if t.calls.insert(call.tool_call_id.to_string()) {
                                t.messages.clear();
                                if let Some(turn) = t.turn {
                                    use crate::adapter::ToolActivity;
                                    let kind = match &call.kind {
                                        MaybeUndefined::Value(v2::ToolKind::Read) => {
                                            ToolActivity::Read
                                        }
                                        MaybeUndefined::Value(v2::ToolKind::Edit) => {
                                            ToolActivity::Edit
                                        }
                                        MaybeUndefined::Value(v2::ToolKind::Search) => {
                                            ToolActivity::Search
                                        }
                                        MaybeUndefined::Value(v2::ToolKind::Execute) => {
                                            ToolActivity::Execute
                                        }
                                        MaybeUndefined::Value(v2::ToolKind::Fetch) => {
                                            ToolActivity::Fetch
                                        }
                                        _ => ToolActivity::Other,
                                    };
                                    out.push(AgentEvent::ToolActivity { turn, kind });
                                }
                                if let MaybeUndefined::Value(title) = &call.title {
                                    out.push(AgentEvent::Activity {
                                        label: Arc::from(title.as_str()),
                                    });
                                }
                            }
                        }
                        // The agent went `running` on our prompt: that is acceptance
                        // too. The prompt response is handled on another task, so a
                        // fast agent's state updates can overtake it.
                        v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(_)) => {
                            out.extend(t.accept());
                        }
                        v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(idle))
                            if t.turn.is_some() =>
                        {
                            // `idle` after our prompt means the agent took it, even if
                            // the response has not been seen yet: never re-send it.
                            out.extend(t.accept());
                            if let Some(turn) = t.turn.take() {
                                // An `error` stop is a failed turn (e.g. claude-agent-acp
                                // signed out: -32000 "Authentication required").
                                if let Some(v2::StopReason::Error(e)) = &idle.stop_reason {
                                    let error = match e.error.as_deref() {
                                        Some(err) => {
                                            let kind = crate::acp::kind_for(
                                                i32::from(err.code),
                                                &err.message,
                                            );
                                            AgentError::new(kind, err.message.clone())
                                        }
                                        None => {
                                            AgentError::new(AgentErrorKind::Protocol, "turn failed")
                                        }
                                    };
                                    t.messages.clear();
                                    out.push(AgentEvent::TurnFailed {
                                        turn,
                                        accepted: true,
                                        error,
                                    });
                                } else {
                                    out.push(AgentEvent::TurnEnded {
                                        turn,
                                        outcome: outcome(idle.stop_reason.clone()),
                                        final_text: Arc::from(final_text(&mut t)),
                                    });
                                }
                            }
                        }
                        v2::SessionUpdate::UsageUpdate(update) => {
                            out.push(AgentEvent::SessionUsage(crate::acp::session_usage_v2(
                                update,
                                session_model.as_ref(),
                            )));
                        }
                        v2::SessionUpdate::TokenUsage(token) => {
                            out.push(AgentEvent::ModelCallUsage(crate::acp::model_call_usage_v2(
                                token,
                                t.turn,
                                session_model.as_ref(),
                            )));
                        }
                        v2::SessionUpdate::CompactionUpdate(update)
                            if matches!(
                                update.status,
                                MaybeUndefined::Value(v2::CompactionStatus::Completed)
                            ) && t.compactions.insert(update.compaction_id.0.to_string()) =>
                        {
                            out.push(AgentEvent::ContextCompacted);
                        }
                        _ => {}
                    }
                }
                for e in out {
                    ev_notif.emit(e);
                }
                Ok(())
            },
            acp::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let approval_broker = approval_broker.clone();
                let t_perm = tracker.clone();
                let session_cwd = session_cwd.clone();
                let protected_paths = protected_paths.clone();
                let project = project.clone();
                let harness = harness.clone();
                async move |r: v2::RequestPermissionRequest,
                            responder,
                            _cx: V2ConnectionTo<Agent>| {
                    let (turn, tracked) = {
                        let tracker = t_perm.lock().expect("lock");
                        let tracked = v2_subject_tool_call_id(&r)
                            .and_then(|id| tracker.tool_calls.get(id.0.as_ref()).cloned());
                        (tracker.turn, tracked)
                    };
                    responder.respond(
                        answer(
                            &r,
                            agent,
                            channel,
                            turn,
                            &harness,
                            approval_broker.clone(),
                            &protected_paths,
                            &session_cwd,
                            tracked.as_ref(),
                            project.clone(),
                        )
                        .await,
                    )
                }
            },
            acp::on_receive_request!(),
        )
        .connect_with(transport, async move |conn: V2ConnectionTo<Agent>| {
            let init = conn
                .send_initialize(v2::InitializeRequest::new(
                    ProtocolVersion::V2,
                    v2::Implementation::new("chaos-control", env!("CARGO_PKG_VERSION")),
                ))
                .block_task()
                .await;
            let init = match init {
                Ok(InitializeOutcome::Initialized(i)) => i,
                // A v1 answer, or a refusal of v2: try v1 on a fresh connection.
                Ok(_) | Err(_) => {
                    send_ready(Ready::Fallback);
                    return Ok(());
                }
            };
            let http_ok = init
                .capabilities
                .session
                .as_ref()
                .and_then(|s| s.mcp.as_ref())
                .is_some_and(|m| m.http.is_some());
            let chat_tools = choose_mcp(pref, http_ok, &endpoint);
            let mut caps = Caps::CHAT_TOOLS_STDIO | Caps::INTERRUPT | Caps::BACKGROUND_WORK;
            if http_ok {
                caps.insert(Caps::CHAT_TOOLS_HTTP);
            }
            let new = conn
                .send_request(
                    v2::NewSessionRequest::new(cwd).mcp_servers(mcp_servers(chat_tools, &endpoint)),
                )
                .block_task()
                .await;
            let new = match new {
                Ok(n) => n,
                Err(e) => {
                    send_ready(Ready::Failed(AgentError::new(
                        error_kind(&e),
                        format!("session/new: {e}"),
                    )));
                    return Ok(());
                }
            };
            let session_id = new.session_id.clone();
            *session_id_for_connect.lock().expect("lock") = Some(session_id.0.clone());
            let options = serde_json::to_value(&new.config_options).unwrap_or_default();
            if harness.as_ref() == "codex" && !crate::acp::codex_reports_read_only(&options) {
                // Codex must prove the read-only launch pin took effect; without
                // it the harness may auto-run tools before any ask reaches the
                // broker. Fail closed and close the session best-effort.
                send_ready(Ready::Failed(AgentError::new(
                    AgentErrorKind::Configuration,
                    "Codex did not report read-only session mode",
                )));
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    conn.send_request(v2::CloseSessionRequest::new(session_id.clone()))
                        .block_task(),
                )
                .await;
                return Ok(());
            }
            let offered = crate::acp::model_option(&options);
            let (current, applied) = match crate::acp::plan_model(model.as_ref(), offered.as_ref())
            {
                crate::acp::ModelPlan::Set {
                    config_id,
                    value,
                    fallback,
                } => {
                    let set = conn
                        .send_request(v2::SetSessionConfigOptionRequest::new(
                            session_id.clone(),
                            config_id,
                            v2::SessionConfigValueId::new(value.clone()),
                        ))
                        .block_task()
                        .await;
                    match set {
                        Ok(_) => (Some(value), Ok(())),
                        Err(e) => (fallback, Err(format!("{e}"))),
                    }
                }
                crate::acp::ModelPlan::Keep { current, applied } => (current, applied),
            };
            *session_model_connect.lock().expect("lock") = current.clone();
            let models = offered.map(|o| o.models).unwrap_or_default();
            let model_note = crate::adapter::model_outcome(model.as_deref(), &models, applied);
            send_ready(Ready::Session(SessionInfo {
                model: current,
                models,
                model_note,
                caps,
                protocol: Arc::from("acp/v2-draft"),
                native_ref: Arc::from(session_id.to_string()),
                agent_name: Some(Arc::from(format!(
                    "{} {}",
                    init.info.name, init.info.version
                ))),
                unused_extensions: Vec::new(),
                chat_tools,
            }));
            loop {
                // The agent closing its end (process exit) ends the session.
                let cmd = tokio::select! {
                    cmd = cmd_rx.recv() => cmd,
                    _ = conn.incoming_closed() => None,
                };
                let Some(cmd) = cmd else { break };
                match cmd {
                    Cmd::Prompt { turn, text, done } => {
                        {
                            let mut t = t_main.lock().expect("lock");
                            let compactions = std::mem::take(&mut t.compactions);
                            *t = Tracker {
                                turn: Some(turn),
                                compactions,
                                ..Tracker::default()
                            };
                        }
                        let sent = conn.send_request(v2::PromptRequest::new(
                            session_id.clone(),
                            vec![v2::ContentBlock::Text(v2::TextContent::new(
                                text.to_string(),
                            ))],
                        ));
                        let _ = done.send(Ok(()));
                        let t = t_main.clone();
                        let ev = ev_main.clone();
                        tokio::spawn(async move {
                            let result = sent.block_task().await;
                            let event = {
                                let mut tr = t.lock().expect("lock");
                                if tr.turn != Some(turn) {
                                    return;
                                }
                                match result {
                                    Ok(_) => tr.accept(),
                                    Err(e) => {
                                        tr.turn = None;
                                        Some(AgentEvent::TurnFailed {
                                            turn,
                                            accepted: false,
                                            error: AgentError::new(error_kind(&e), format!("{e}")),
                                        })
                                    }
                                }
                            };
                            if let Some(e) = event {
                                ev.emit(e);
                            }
                        });
                    }
                    Cmd::Cancel => {
                        let _ = conn.send_notification(v2::CancelSessionNotification::new(
                            session_id.clone(),
                        ));
                    }
                    Cmd::Close { done } => {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            conn.send_request(v2::CloseSessionRequest::new(session_id.clone()))
                                .block_task(),
                        )
                        .await;
                        let _ = done.send(());
                        break;
                    }
                }
            }
            Ok(())
        })
        .await;

    if let Some(tx) = ready.lock().expect("lock").take() {
        let _ = tx.send(Ready::Failed(AgentError::new(
            AgentErrorKind::Spawn,
            result
                .as_ref()
                .err()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "agent exited during setup".into()),
        )));
        return;
    }
    if !started.load(std::sync::atomic::Ordering::SeqCst) {
        return; // fallback or setup failure, reported through `open`
    }
    let failed = {
        let mut t = tracker.lock().expect("lock");
        t.turn.take().map(|turn| (turn, t.accepted))
    };
    let why = result.err().map(|e| Arc::from(format!("{e}")));
    if let Some((turn, accepted)) = failed {
        events.emit(AgentEvent::TurnFailed {
            turn,
            accepted,
            error: AgentError::new(
                AgentErrorKind::Transport,
                why.clone().unwrap_or_else(|| Arc::from("agent exited")),
            ),
        });
    }
    events.emit(AgentEvent::Exited { error: why });
    if let Some(broker) = &approval_broker {
        let session_id = session_id_for_cleanup.lock().expect("lock").clone();
        if let Some(session_id) = session_id {
            let _ = broker
                .cancel_pending_for(
                    ApprovalScope::new(ApprovalProvider::Other(Arc::from("acp_v2")), session_id),
                    ApprovalResolution::Disconnect,
                )
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2_req(name: Option<&str>, kind: Option<v2::ToolKind>) -> v2::RequestPermissionRequest {
        let mut req = v2::RequestPermissionRequest::new(
            "s1",
            "read something",
            vec![v2::PermissionOption::new(
                "allow",
                "Allow",
                v2::PermissionOptionKind::AllowOnce,
            )],
        );
        let mut tool_call = v2::ToolCallUpdate::new("c1");
        if let Some(name) = name {
            tool_call = tool_call.name(name.to_string());
        }
        if let Some(kind) = kind {
            tool_call = tool_call.kind(kind);
        }
        req = req.subject(v2::RequestPermissionSubject::ToolCall(Box::new(
            v2::ToolCallPermissionSubject::new(tool_call),
        )));
        req
    }

    fn v2_ctx() -> PathMatchContext {
        PathMatchContext::new("/work", Some(std::path::PathBuf::from("/home/me")))
    }

    fn v2_req_with_path(
        name: Option<&str>,
        kind: Option<v2::ToolKind>,
        path: &str,
    ) -> v2::RequestPermissionRequest {
        let mut req = v2_req(name, kind);
        if let Some(v2::RequestPermissionSubject::ToolCall(s)) = &mut req.subject {
            s.tool_call.raw_input = MaybeUndefined::Value(serde_json::json!({"path": path}));
        }
        req
    }

    #[test]
    fn v2_read_kind_builtin_name_with_safe_path_is_auto_allowed() {
        let req = v2_req_with_path(Some("Read"), Some(v2::ToolKind::Read), "src/main.rs");
        let policy = ProtectedPathsHandle::default();
        assert!(v2_is_read(&req, &policy, &v2_ctx(), None));
    }

    #[test]
    fn v2_select_allow_fails_closed_without_a_recognised_allow_option() {
        // Same fail-closed contract as v1 (STRM-1095): no recognised allow
        // option means cancelled, never the provider's first option blind.
        let mut req = v2_req_with_path(Some("Read"), Some(v2::ToolKind::Read), "src/main.rs");
        req.options = vec![v2::PermissionOption::new(
            "deny",
            "Deny",
            v2::PermissionOptionKind::RejectOnce,
        )];
        assert!(matches!(
            select_allow_v2(&req).outcome,
            v2::RequestPermissionOutcome::Cancelled(_)
        ));
        let req = v2_req_with_path(Some("Read"), Some(v2::ToolKind::Read), "src/main.rs");
        assert!(matches!(
            select_allow_v2(&req).outcome,
            v2::RequestPermissionOutcome::Selected(_)
        ));
    }

    #[test]
    fn v2_read_without_exposed_path_fails_closed() {
        let req = v2_req(Some("Read"), Some(v2::ToolKind::Read));
        let policy = ProtectedPathsHandle::default();
        assert!(!v2_is_read(&req, &policy, &v2_ctx(), None));
    }

    #[test]
    fn v2_secret_read_fails_closed_to_approval() {
        let req = v2_req_with_path(Some("Read"), Some(v2::ToolKind::Read), ".env");
        let policy = ProtectedPathsHandle::default();
        assert!(!v2_is_read(&req, &policy, &v2_ctx(), None));
    }

    #[test]
    fn v2_mcp_tool_claiming_read_is_not_auto_allowed() {
        let req = v2_req_with_path(
            Some("mcp__chaos-control__chat_read"),
            Some(v2::ToolKind::Read),
            "src/main.rs",
        );
        let policy = ProtectedPathsHandle::default();
        assert!(!v2_is_read(&req, &policy, &v2_ctx(), None));
    }

    #[test]
    fn v2_read_kind_without_name_fails_closed() {
        let req = v2_req_with_path(None, Some(v2::ToolKind::Read), "src/main.rs");
        let policy = ProtectedPathsHandle::default();
        assert!(!v2_is_read(&req, &policy, &v2_ctx(), None));
    }

    #[test]
    fn v2_tracked_tool_call_supplies_path_for_a_patch_ask() {
        let req = v2_req(Some("Read"), Some(v2::ToolKind::Read));
        let tracked = TrackedToolCall {
            name: Some("Read".into()),
            kind: Some("read".into()),
            locations: vec![std::path::PathBuf::from("/work/.env")],
            raw_input: None,
        };
        let policy = ProtectedPathsHandle::default();
        let classification = v2_path_classification(&req, &policy, &v2_ctx(), Some(&tracked));
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::SecretPath)
        );
        assert!(!v2_is_read(&req, &policy, &v2_ctx(), Some(&tracked)));
    }

    #[test]
    fn v2_request_path_replacement_cannot_drop_tracked_secret_target() {
        let req = v2_req_with_path(Some("Read"), Some(v2::ToolKind::Read), "src/main.rs");
        let tracked = TrackedToolCall {
            name: Some("Read".into()),
            kind: Some("read".into()),
            locations: vec![std::path::PathBuf::from("/work/.env")],
            raw_input: None,
        };
        let policy = ProtectedPathsHandle::default();
        let classification = v2_path_classification(&req, &policy, &v2_ctx(), Some(&tracked));
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::SecretPath)
        );
        assert!(!v2_is_read(&req, &policy, &v2_ctx(), Some(&tracked)));
    }

    #[test]
    fn v2_explicit_null_replacement_cannot_drop_tracked_secret_target() {
        let mut req = v2_req(Some("Read"), Some(v2::ToolKind::Read));
        if let Some(v2::RequestPermissionSubject::ToolCall(s)) = &mut req.subject {
            s.tool_call.locations = MaybeUndefined::Null;
            s.tool_call.raw_input = MaybeUndefined::Null;
        }
        let tracked = TrackedToolCall {
            name: Some("Read".into()),
            kind: Some("read".into()),
            locations: vec![std::path::PathBuf::from("/work/.env")],
            raw_input: None,
        };
        let policy = ProtectedPathsHandle::default();
        let classification = v2_path_classification(&req, &policy, &v2_ctx(), Some(&tracked));
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::SecretPath)
        );
        assert!(!v2_is_read(&req, &policy, &v2_ctx(), Some(&tracked)));
    }

    #[test]
    fn v2_empty_path_replacement_fails_closed_instead_of_reusing_tracked_safe_path() {
        let mut req = v2_req(Some("Read"), Some(v2::ToolKind::Read));
        if let Some(v2::RequestPermissionSubject::ToolCall(s)) = &mut req.subject {
            s.tool_call.locations = MaybeUndefined::Value(Vec::new());
            s.tool_call.raw_input = MaybeUndefined::Value(serde_json::json!({}));
        }
        let tracked = TrackedToolCall {
            name: Some("Read".into()),
            kind: Some("read".into()),
            locations: Vec::new(),
            raw_input: Some(serde_json::json!({"path": "src/main.rs"})),
        };
        let policy = ProtectedPathsHandle::default();
        let classification = v2_path_classification(&req, &policy, &v2_ctx(), Some(&tracked));
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::UnknownPath)
        );
        assert!(!v2_is_read(&req, &policy, &v2_ctx(), Some(&tracked)));
    }

    #[test]
    fn v2_request_kind_replacement_cannot_narrow_tracked_protected_edit() {
        let req = v2_req_with_path(Some("Read"), Some(v2::ToolKind::Read), "src/main.rs");
        let tracked = TrackedToolCall {
            name: Some("Edit".into()),
            kind: Some("edit".into()),
            locations: vec![std::path::PathBuf::from("/work/.git/hooks/pre-commit")],
            raw_input: None,
        };
        let policy = ProtectedPathsHandle::default();
        let classification = v2_path_classification(&req, &policy, &v2_ctx(), Some(&tracked));
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::ProtectedPath)
        );
        assert!(!v2_is_read(&req, &policy, &v2_ctx(), Some(&tracked)));
    }

    #[test]
    fn v2_protected_edit_classification_is_attached_reason() {
        let req = v2_req_with_path(
            Some("Edit"),
            Some(v2::ToolKind::Edit),
            ".git/hooks/pre-commit",
        );
        let policy = ProtectedPathsHandle::default();
        let classification = v2_path_classification(&req, &policy, &v2_ctx(), None);
        assert!(classification.needs_approval());
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::ProtectedPath)
        );
    }

    fn with_server_session(mut req: v2::RequestPermissionRequest) -> v2::RequestPermissionRequest {
        req.options.push(v2::PermissionOption::new(
            "allow_server_session",
            "Allow calling all tools on the chaos-control MCP server (this session)",
            v2::PermissionOptionKind::AllowAlways,
        ));
        req
    }

    #[test]
    fn v2_chat_tool_allow_picks_server_session_option() {
        let req = with_server_session(v2_req(
            Some("mcp__chaos-control__chat_context"),
            Some(v2::ToolKind::Other),
        ));
        let resp = v2_chat_tool_allow(&req).expect("chat tool is auto-allowed");
        match resp.outcome {
            v2::RequestPermissionOutcome::Selected(sel) => {
                assert_eq!(sel.option_id.0.as_ref(), "allow_server_session");
            }
            other => panic!("expected Selected, got {other:?}"),
        }
    }

    #[test]
    fn v2_chat_tool_allow_requires_chat_tool_name_and_option() {
        for name in [
            Some("mcp__other__chat_context"),
            Some("mcp__chaos-control__"),
            Some("run_shell"),
            None,
        ] {
            let req = with_server_session(v2_req(name, Some(v2::ToolKind::Other)));
            assert!(v2_chat_tool_allow(&req).is_none(), "{name:?}");
        }
        // A permission request with no tool-call subject fails closed.
        let req = with_server_session(v2::RequestPermissionRequest::new(
            "s1",
            "chat",
            vec![v2::PermissionOption::new(
                "allow",
                "Allow",
                v2::PermissionOptionKind::AllowOnce,
            )],
        ));
        assert!(v2_chat_tool_allow(&req).is_none());
        // Without allow_server_session the recognised one-time allow is
        // picked instead of carding the user (Hx #2209).
        let req = v2_req(
            Some("mcp__chaos-control__chat_context"),
            Some(v2::ToolKind::Other),
        );
        let resp = v2_chat_tool_allow(&req).expect("chat tool is auto-allowed once");
        match resp.outcome {
            v2::RequestPermissionOutcome::Selected(sel) => {
                assert_eq!(sel.option_id.0.as_ref(), "allow");
            }
            other => panic!("expected Selected, got {other:?}"),
        }
        // With no recognised allow option at all it still fails closed.
        let mut req = v2_req(
            Some("mcp__chaos-control__chat_context"),
            Some(v2::ToolKind::Other),
        );
        req.options.clear();
        assert!(v2_chat_tool_allow(&req).is_none());
    }

    #[test]
    fn v2_chat_tool_allow_never_answers_exec_or_edit_kinds() {
        for kind in [
            v2::ToolKind::Edit,
            v2::ToolKind::Execute,
            v2::ToolKind::Delete,
            v2::ToolKind::Move,
        ] {
            let label = format!("{kind:?}");
            let req =
                with_server_session(v2_req(Some("mcp__chaos-control__chat_context"), Some(kind)));
            assert!(v2_chat_tool_allow(&req).is_none(), "{label}");
        }
    }

    #[test]
    fn v2_usage_frames_normalize_patches_and_model_calls() {
        let update: v2::SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": 10,
            "cost": {"amount": 1.25, "currency": "USD"}
        }))
        .unwrap();
        let v2::SessionUpdate::UsageUpdate(update) = update else {
            panic!("expected usage_update");
        };
        let parsed = crate::acp::session_usage_v2(&update, None);
        assert_eq!(parsed.used_tokens, crate::usage::FieldUpdate::Set(10));
        assert_eq!(parsed.context_size, crate::usage::FieldUpdate::Unchanged);
        assert_eq!(
            parsed.cost,
            crate::usage::FieldUpdate::Set(crate::usage::UsageCost {
                amount: 1.25,
                currency: "USD".into(),
            })
        );
        assert_eq!(parsed.cumulative, crate::usage::FieldUpdate::Unchanged);

        let clear: v2::SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": null
        }))
        .unwrap();
        let v2::SessionUpdate::UsageUpdate(clear) = clear else {
            panic!("expected usage_update");
        };
        let parsed = crate::acp::session_usage_v2(&clear, None);
        assert_eq!(parsed.used_tokens, crate::usage::FieldUpdate::Clear);
        assert_eq!(parsed.context_size, crate::usage::FieldUpdate::Unchanged);

        let token: v2::SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "token_usage",
            "usage": {"totalTokens": 12, "inputTokens": 9, "outputTokens": 3}
        }))
        .unwrap();
        let v2::SessionUpdate::TokenUsage(token) = token else {
            panic!("expected token_usage");
        };
        let fallback: Arc<str> = Arc::from("session-model");
        let call = crate::acp::model_call_usage_v2(&token, Some(BatchId(3)), Some(&fallback));
        assert_eq!(call.turn, Some(BatchId(3)));
        assert_eq!(call.model.as_deref(), Some("session-model"));
        assert_eq!(call.usage.total_tokens, 12);
        assert_eq!(call.usage.input_tokens, Some(9));
        assert_eq!(call.usage.output_tokens, Some(3));
    }
}
