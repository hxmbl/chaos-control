//! Generic ACP adapter (Agent Client Protocol, `agent-client-protocol` crate).
//!
//! # Version negotiation
//!
//! [`AgentAdapter::probe`] only checks that the agent command plausibly exists
//! (no spawn). [`AgentAdapter::open`] settles the protocol version: with
//! `prefer_v2` it first sends a **v2 draft** `initialize`; if the agent selects
//! v2 the session runs on the v2 driver, and if it answers with v1 (or rejects
//! v2) the connection is dropped and a fresh one is opened with a v1
//! `initialize`. The selected version is cached per adapter so later sessions
//! skip straight to it. v2 is behind the crate's `unstable_protocol_v2` feature
//! and is marked `acp/v2-draft` everywhere it surfaces.
//!
//! Capabilities come from the live `initialize` (+ `session/new`) answer. ACP
//! has no standard steering or queueing, so [`Caps::STEER`] and [`Caps::QUEUE`]
//! are never set here; vendor extensions that offer them (claude-agent-acp's
//! `_session/steering`, `promptQueueing`) are listed in
//! `SessionInfo::unused_extensions` and not used.
//!
//! # Acceptance point
//!
//! - **v1**: `session/prompt` runs until the turn ends, so its response cannot
//!   be the acceptance signal. A turn is *accepted* when the prompt request has
//!   been handed to the transport **and** then one of these arrives for the
//!   session: a turn-content `session/update` (`user_message_chunk`,
//!   `agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
//!   `tool_call_update`, `plan`), a `session/request_permission`, or a
//!   successful prompt response. Housekeeping updates (`available_commands_update`,
//!   `current_mode_update`, `config_option_update`, `session_info_update`,
//!   `usage_update`) do not count: agents send those on their own. An error
//!   response before any of these means "not accepted" (retryable).
//! - **v2 draft**: the `session/prompt` response acknowledges acceptance; the
//!   turn ends at the next `state_update: idle`.
//!
//! # Permissions
//!
//! Approval-required requests are mediated: a `session/request_permission`
//! for a non-MCP `Read`/`Search` whose exposed target path is safe under the
//! protected-path policy (STRM-922) is answered at once with the agent's own
//! allow option ([`auto_allow`]): no prompt, no queue, no log. Secret-path
//! reads, unknown paths, `Think` and every other permission-required request
//! are surfaced through the approval broker — the user decides before the
//! agent runs; when no user is available it is cancelled. Agents otherwise
//! run under their own native settings.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use agent_client_protocol::{
    self as acp, Agent, Client, ConnectTo, DynConnectTo,
    schema::{MaybeUndefined, ProtocolVersion},
    v1::ConnectionTo as V1ConnectionTo,
    v1::schema as v1,
    v2::schema as v2,
};
use futures::future::BoxFuture;
use tokio::sync::{mpsc, oneshot};

use crate::adapter::*;
use crate::approval::{
    ApprovalBroker, ApprovalChoices, ApprovalDecisionKind, ApprovalOperation, ApprovalOutcome,
    ApprovalOutcomeState, ApprovalProvider, ApprovalRequest, ApprovalResolution, ApprovalScope,
    ProviderOption, next_request_id,
};
use crate::execution_mode::OperationKind;
use crate::harness::ModelInfo;
use crate::protected_paths::{
    self, PathClassification, PathMatchContext, ProtectedPathsHandle, operation_from_acp_kind,
};
use crate::types::{BatchId, ChannelId, MemberId, ProjectId};
use crate::usage::{
    CumulativeUsage, FieldUpdate, ModelCallUsage, ModelUsage, SessionUsageUpdate, TokenUsage,
    UsageCost,
};

/// How to reach the agent process.
pub trait AcpTransport: Send + Sync {
    fn describe(&self) -> String;
    fn probe(&self) -> Probe;
    /// A fresh connection (spawns a process for a real agent).
    fn connect(&self) -> Result<DynConnectTo<Client>, AgentError>;
    /// A fresh connection carrying the stable harness id. Transports can use
    /// it to pin harness-specific session behavior before first use.
    fn connect_for_harness(&self, _harness: &str) -> Result<DynConnectTo<Client>, AgentError> {
        self.connect()
    }
    /// The agent binary, when this transport spawns one (used to recognise
    /// harnesses that need setup before a session, like Devin).
    fn command(&self) -> Option<&std::path::Path> {
        None
    }
}

/// Spawns an agent binary and speaks ACP over its stdio.
pub struct SpawnTransport {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Append every frame as NDJSON `{dir, frame}` (replay-fixture format).
    pub record: Option<PathBuf>,
}

fn pinned_harness_env(harness: &str, env: &[(String, String)]) -> Vec<(String, String)> {
    if harness != "codex" {
        return env.to_vec();
    }
    let mut pinned = env
        .iter()
        .filter(|(key, _)| key != "INITIAL_AGENT_MODE")
        .cloned()
        .collect::<Vec<_>>();
    pinned.push(("INITIAL_AGENT_MODE".to_string(), "read-only".to_string()));
    pinned
}

impl AcpTransport for SpawnTransport {
    fn describe(&self) -> String {
        format!("acp: {} {}", self.command.display(), self.args.join(" "))
    }

    fn probe(&self) -> Probe {
        if resolve_command(&self.command).is_some() {
            Probe::Plausible
        } else {
            Probe::Missing {
                why: Arc::from(format!("`{}` not found on PATH", self.command.display())),
            }
        }
    }

    fn connect(&self) -> Result<DynConnectTo<Client>, AgentError> {
        self.connect_for_harness("unknown")
    }

    fn connect_for_harness(&self, harness: &str) -> Result<DynConnectTo<Client>, AgentError> {
        let env = pinned_harness_env(harness, &self.env);
        let config = acp::AcpAgentConfig::new(self.command.clone())
            .args(self.args.clone())
            .envs(env.iter().cloned())
            .envs(crate::proxy_env::loopback_exclusions(&self.env));
        let mut agent = acp::AcpAgent::new(config);
        if let Some(path) = self.record.clone() {
            let file = Arc::new(Mutex::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map_err(|e| AgentError::new(AgentErrorKind::Spawn, e.to_string()))?,
            ));
            agent = agent.with_debug(move |line, direction| {
                use std::io::Write;
                let dir = match direction {
                    acp::LineDirection::Stdin => "out",
                    acp::LineDirection::Stdout => "in",
                    _ => "stderr",
                };
                let frame = serde_json::from_str::<serde_json::Value>(line)
                    .unwrap_or_else(|_| serde_json::Value::String(line.to_string()));
                if let Ok(mut f) = file.lock() {
                    let _ = writeln!(f, "{}", serde_json::json!({ "dir": dir, "frame": frame }));
                }
            });
        }
        Ok(DynConnectTo::new(agent))
    }

    fn command(&self) -> Option<&std::path::Path> {
        Some(&self.command)
    }
}

/// `command` as given if it has a path separator, else the first match on PATH.
pub fn resolve_command(command: &std::path::Path) -> Option<PathBuf> {
    if command.components().count() > 1 {
        return command.exists().then(|| command.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(command))
        .find(|p| p.is_file())
}

/// An in-process transport, e.g. a scripted agent in tests.
pub struct FnTransport<F>(pub String, pub F);

impl<F> AcpTransport for FnTransport<F>
where
    F: Fn() -> DynConnectTo<Client> + Send + Sync,
{
    fn describe(&self) -> String {
        self.0.clone()
    }
    fn probe(&self) -> Probe {
        Probe::Plausible
    }
    fn connect(&self) -> Result<DynConnectTo<Client>, AgentError> {
        Ok((self.1)())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatToolsPreference {
    /// HTTP if the agent advertises `mcpCapabilities.http`, else the stdio bridge.
    Auto,
    /// Always the stdio bridge (for agents that advertise HTTP but drop it).
    StdioBridge,
}

pub struct AcpAdapter {
    transport: Arc<dyn AcpTransport>,
    harness: Arc<str>,
    prefer_v2: bool,
    chat_tools: ChatToolsPreference,
    /// The version the agent selected last time (1 or 2).
    negotiated: Mutex<Option<u16>>,
    /// The model member's model, chosen through the session's model config
    /// option after `session/new`. `None` runs the harness default.
    model: Option<Arc<str>>,
    /// Devin only: where to record trusted folders instead of Devin's own
    /// file (see [`AcpAdapter::devin_trust_file`]).
    devin_trust_file: Option<PathBuf>,
}

impl AcpAdapter {
    pub fn harness(mut self, harness: impl Into<Arc<str>>) -> Self {
        self.harness = harness.into();
        self
    }

    pub fn new(transport: Arc<dyn AcpTransport>) -> Self {
        AcpAdapter {
            transport,
            harness: Arc::from("unknown"),
            prefer_v2: true,
            chat_tools: ChatToolsPreference::Auto,
            negotiated: Mutex::new(None),
            model: None,
            devin_trust_file: None,
        }
    }

    /// Treats the agent as Devin and records the folders it is started in to
    /// `file` instead of Devin's own trusted-workspaces file (for tests).
    pub fn devin_trust_file(mut self, file: PathBuf) -> Self {
        self.devin_trust_file = Some(file);
        self
    }

    /// The Devin-only hook before every session start and model lookup:
    /// `devin acp` refuses folders the member hasn't trusted, so `cwd` is
    /// added to Devin's trusted workspaces (`crate::devin`). Other harnesses
    /// are left alone.
    fn before_start(&self, cwd: &std::path::Path) {
        if let Some(file) = &self.devin_trust_file {
            if let crate::devin::Trust::Skipped(why) = crate::devin::ensure_trusted_in(file, cwd) {
                chaos_log::log(
                    chaos_log::Level::Warn,
                    "adapter.acp",
                    format!(
                        "couldn't mark {} as trusted for Devin ({why}); continuing",
                        cwd.display()
                    ),
                );
            }
        } else if self.transport.command().is_some_and(crate::devin::is_devin) {
            crate::devin::ensure_trusted(cwd);
        }
    }

    /// Runs sessions on `model` (the harness's own id), set through ACP's
    /// `session/set_config_option` on the session's model option.
    pub fn model(mut self, model: Option<Arc<str>>) -> Self {
        self.model = model;
        self
    }

    pub fn prefer_v2(mut self, yes: bool) -> Self {
        self.prefer_v2 = yes;
        self
    }

    pub fn chat_tools(mut self, pref: ChatToolsPreference) -> Self {
        self.chat_tools = pref;
        self
    }

    /// The protocol version settled by the last `open` (None before any).
    pub fn negotiated_version(&self) -> Option<u16> {
        *self.negotiated.lock().expect("lock")
    }
}

impl AgentAdapter for AcpAdapter {
    fn describe(&self) -> String {
        self.transport.describe()
    }

    fn probe(&self) -> BoxFuture<'_, Probe> {
        Box::pin(async move { self.transport.probe() })
    }

    fn open(&self, req: OpenSession) -> BoxFuture<'_, Result<Arc<dyn AgentSession>, AgentError>> {
        Box::pin(async move {
            self.before_start(&req.cwd);
            let harness = self.harness.clone();
            let cached = self.negotiated_version();
            if self.prefer_v2 && cached != Some(1) {
                match crate::acp_v2::open(
                    self.transport.connect_for_harness(&harness)?,
                    &req,
                    self.chat_tools,
                    self.model.clone(),
                    harness.clone(),
                )
                .await
                {
                    Ok(session) => {
                        *self.negotiated.lock().expect("lock") = Some(2);
                        return Ok(session);
                    }
                    Err(V2Open::Fallback) => {
                        *self.negotiated.lock().expect("lock") = Some(1);
                    }
                    Err(V2Open::Failed(e)) => return Err(e),
                }
            }
            let session = open_v1(
                self.transport.connect_for_harness(&harness)?,
                req,
                harness,
                self.chat_tools,
                self.model.clone(),
            )
            .await?;
            *self.negotiated.lock().expect("lock") = Some(1);
            Ok(session)
        })
    }

    fn list_models(
        &self,
        cwd: PathBuf,
    ) -> BoxFuture<'_, Option<Result<Vec<ModelInfo>, AgentError>>> {
        Box::pin(async move {
            self.before_start(&cwd);
            let transport = match self.transport.connect() {
                Ok(t) => t,
                Err(e) => return Some(Err(e)),
            };
            let found = tokio::time::timeout(DISCOVERY_TIMEOUT, discover_v1(transport, cwd))
                .await
                .unwrap_or_else(|_| {
                    Err(AgentError::new(
                        AgentErrorKind::Transport,
                        "no answer while listing models",
                    ))
                });
            Some(found)
        })
    }
}

/// How long model discovery may take before the picker keeps the preset list.
const DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

// ---------- models (session config options) ----------

/// The session's model selector, read from ACP `configOptions` (v1 and the
/// v2 draft share the JSON shape, so both are read through serde).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelOption {
    pub config_id: String,
    pub current: Option<String>,
    pub models: Vec<ModelInfo>,
}

/// The `select` option with category `model`, else the one with id `model`
/// (fx names it that way). Grouped options are flattened in order.
pub(crate) fn model_option(config_options: &serde_json::Value) -> Option<ModelOption> {
    let all = config_options.as_array()?;
    let is_select =
        |o: &&serde_json::Value| o.get("type").and_then(|t| t.as_str()) == Some("select");
    let pick = all
        .iter()
        .filter(is_select)
        .find(|o| o.get("category").and_then(|c| c.as_str()) == Some("model"))
        .or_else(|| {
            all.iter()
                .filter(is_select)
                .find(|o| o.get("id").and_then(|c| c.as_str()) == Some("model"))
        })?;
    let mut models = Vec::new();
    let mut push = |o: &serde_json::Value| {
        if let Some(value) = o.get("value").and_then(|v| v.as_str()) {
            let name = o.get("name").and_then(|v| v.as_str()).unwrap_or(value);
            models.push(ModelInfo::new(Some(value), name));
        }
    };
    for o in pick.get("options")?.as_array()? {
        match o.get("options").and_then(|g| g.as_array()) {
            Some(group) => group.iter().for_each(&mut push),
            None => push(o),
        }
    }
    Some(ModelOption {
        // v1 spells the key `id`; the v2 draft spells it `configId`.
        config_id: pick
            .get("id")
            .or_else(|| pick.get("configId"))?
            .as_str()?
            .to_string(),
        current: pick
            .get("currentValue")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        models,
    })
}

/// What to do about a member's model once `session/new` answered.
pub(crate) enum ModelPlan {
    /// Send `session/set_config_option` with these; `fallback` is the
    /// current model if that fails.
    Set {
        config_id: String,
        value: Arc<str>,
        fallback: Option<Arc<str>>,
    },
    Keep {
        current: Option<Arc<str>>,
        applied: Result<(), String>,
    },
}

pub(crate) fn plan_model(want: Option<&Arc<str>>, offered: Option<&ModelOption>) -> ModelPlan {
    let current = offered.and_then(|o| o.current.as_deref()).map(Arc::from);
    match (want, offered) {
        (Some(want), Some(opt)) if opt.models.iter().any(|m| m.id.as_deref() == Some(&**want)) => {
            if opt.current.as_deref() == Some(&**want) {
                return ModelPlan::Keep {
                    current,
                    applied: Ok(()),
                };
            }

            ModelPlan::Set {
                config_id: opt.config_id.clone(),
                value: want.clone(),
                fallback: current,
            }
        }

        (Some(_), None) => ModelPlan::Keep {
            current: None,
            applied: Err("it has no model option".into()),
        },
        _ => ModelPlan::Keep {
            current,
            applied: Ok(()),
        },
    }
}

pub(crate) fn codex_reports_read_only(config_options: &serde_json::Value) -> bool {
    let Some(options) = config_options.as_array() else {
        return false;
    };
    options.iter().any(|option| {
        let mode_like = ["id", "configId", "category", "name"].iter().any(|key| {
            option
                .get(*key)
                .and_then(|v| v.as_str())
                .is_some_and(|value| {
                    let value = value.to_ascii_lowercase();
                    value.contains("mode") || value.contains("agent")
                })
        });
        mode_like
            && ["currentValue", "current_value", "value"]
                .iter()
                .any(|key| {
                    option
                        .get(*key)
                        .and_then(|v| v.as_str())
                        .is_some_and(|value| value.eq_ignore_ascii_case("read-only"))
                })
    })
}

/// Initialize, open a session with no chat tools, read its model option and
/// close it again.
async fn discover_v1(
    transport: DynConnectTo<Client>,
    cwd: PathBuf,
) -> Result<Vec<ModelInfo>, AgentError> {
    let (tx, rx) = oneshot::channel::<Result<Vec<ModelInfo>, AgentError>>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let send = move |r| {
        if let Some(tx) = tx.lock().expect("lock").take() {
            let _ = tx.send(r);
        }
    };
    let send_main = send.clone();
    let result = Client
        .v1()
        .name("chaos-control")
        .connect_with(transport, async move |conn: V1ConnectionTo<Agent>| {
            let init = conn
                .send_request(
                    v1::InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(v1::ClientCapabilities::new())
                        .client_info(v1::Implementation::new(
                            "chaos-control",
                            env!("CARGO_PKG_VERSION"),
                        )),
                )
                .block_task()
                .await;
            if let Err(e) = init {
                send_main(Err(AgentError::new(
                    error_kind(&e),
                    format!("initialize: {e}"),
                )));
                return Ok(());
            }
            let new = match conn
                .send_request(v1::NewSessionRequest::new(cwd))
                .block_task()
                .await
            {
                Ok(n) => n,
                Err(e) => {
                    send_main(Err(AgentError::new(
                        error_kind(&e),
                        format!("session/new: {e}"),
                    )));
                    return Ok(());
                }
            };
            let options = serde_json::to_value(&new.config_options).unwrap_or_default();
            let models = model_option(&options).map(|m| m.models).unwrap_or_default();
            // Best effort: agents without session/close just exit with us.
            let _ = conn
                .send_request(v1::CloseSessionRequest::new(new.session_id.clone()))
                .block_task()
                .await;
            send_main(Ok(models));
            Ok(())
        })
        .await;
    send(Err(AgentError::new(
        AgentErrorKind::Spawn,
        match result {
            Err(e) => format!("{e}"),
            Ok(()) => "agent exited while listing models".into(),
        },
    )));
    rx.await
        .unwrap_or_else(|_| Err(AgentError::new(AgentErrorKind::Transport, "agent exited")))
}

/// Outcome of trying the v2 draft.
pub enum V2Open {
    /// The agent selected v1 (or refused v2): reconnect with v1.
    Fallback,
    Failed(AgentError),
}

// ---------- shared turn tracking ----------

#[derive(Default)]
pub(crate) struct Tracker {
    pub turn: Option<BatchId>,
    pub accepted: bool,
    /// Assistant text since the last tool call: the turn's final message.
    pub text: String,
    /// v2: the agent messages since the last new tool call, by `messageId`,
    /// in arrival order (chunks append, an `agent_message` snapshot replaces).
    pub messages: Vec<(String, String)>,
    /// v2: tool call ids seen this turn (a repeat is an upsert, not a new call).
    pub calls: std::collections::HashSet<String>,
    /// Tool call fields seen this turn, keyed by tool call id, so a
    /// permission ask that is a patch can still resolve the target path.
    pub tool_calls: std::collections::HashMap<String, TrackedToolCall>,
    /// Compaction ids already reported complete this session (STRM-1077), so
    /// in-progress/completed upserts emit `ContextCompacted` exactly once.
    pub compactions: std::collections::HashSet<String>,
}

/// Protocol-neutral tool-call details used to classify a permission request's
/// target path (STRM-922). Paths come from `locations`/`raw_input` when the
/// harness sends them.
#[derive(Clone, Debug, Default)]
pub(crate) struct TrackedToolCall {
    pub name: Option<String>,
    /// Canonical lower-case ACP tool kind (`read`, `edit`, ...).
    pub kind: Option<String>,
    pub locations: Vec<std::path::PathBuf>,
    pub raw_input: Option<serde_json::Value>,
}

impl TrackedToolCall {
    pub fn merge(
        &mut self,
        name: Option<String>,
        kind: Option<String>,
        locations: Option<Vec<std::path::PathBuf>>,
        raw_input: Option<serde_json::Value>,
        clear_raw_input: bool,
    ) {
        if let Some(name) = name {
            self.name = Some(name);
        }
        if let Some(kind) = kind {
            self.kind = Some(kind);
        }
        if let Some(locations) = locations {
            self.locations = locations;
        }
        if clear_raw_input {
            self.raw_input = None;
        } else if let Some(raw) = raw_input {
            self.raw_input = Some(raw);
        }
    }
}

pub(crate) fn v1_tool_kind_name(kind: v1::ToolKind) -> &'static str {
    match kind {
        v1::ToolKind::Read => "read",
        v1::ToolKind::Edit => "edit",
        v1::ToolKind::Delete => "delete",
        v1::ToolKind::Move => "move",
        v1::ToolKind::Search => "search",
        v1::ToolKind::Execute => "execute",
        v1::ToolKind::Think => "think",
        v1::ToolKind::Fetch => "fetch",
        v1::ToolKind::SwitchMode => "switch_mode",
        _ => "other",
    }
}

pub(crate) fn v2_tool_kind_name(kind: &v2::ToolKind) -> String {
    match kind {
        v2::ToolKind::Read => "read".into(),
        v2::ToolKind::Edit => "edit".into(),
        v2::ToolKind::Delete => "delete".into(),
        v2::ToolKind::Move => "move".into(),
        v2::ToolKind::Search => "search".into(),
        v2::ToolKind::Execute => "execute".into(),
        v2::ToolKind::Think => "think".into(),
        v2::ToolKind::Fetch => "fetch".into(),
        v2::ToolKind::SwitchMode => "switch_mode".into(),
        v2::ToolKind::Other => "other".into(),
        other => format!("{other:?}").to_ascii_lowercase(),
    }
}

impl Tracker {
    pub fn observe_v1_tool_call(&mut self, call: &v1::ToolCall) {
        let entry = self
            .tool_calls
            .entry(call.tool_call_id.0.to_string())
            .or_default();
        entry.merge(
            call.name.clone(),
            Some(v1_tool_kind_name(call.kind).to_string()),
            Some(call.locations.iter().map(|l| l.path.clone()).collect()),
            call.raw_input.clone(),
            false,
        );
    }

    pub fn observe_v1_tool_call_update(&mut self, update: &v1::ToolCallUpdate) {
        let entry = self
            .tool_calls
            .entry(update.tool_call_id.0.to_string())
            .or_default();
        entry.merge(
            update.fields.name.clone(),
            update.fields.kind.map(|k| v1_tool_kind_name(k).to_string()),
            update
                .fields
                .locations
                .as_ref()
                .map(|locs| locs.iter().map(|l| l.path.clone()).collect()),
            update.fields.raw_input.clone(),
            false,
        );
    }

    /// A refreshed room-activity label for a tool-call update (STRM-1001).
    ///
    /// Some harnesses send a generic title on the initial `tool_call` (e.g.
    /// "shell") and the real command later in a `tool_call_update`. The title is
    /// a harness-provided label, so emitting it keeps the existing safe-label
    /// rule (no raw arguments are read here).
    pub fn v1_tool_call_update_activity(update: &v1::ToolCallUpdate) -> Option<Arc<str>> {
        let title = update.fields.title.as_deref()?.trim();
        if title.is_empty() {
            return None;
        }
        Some(Arc::from(title))
    }

    pub fn tracked_call(&self, id: &v1::ToolCallId) -> Option<TrackedToolCall> {
        self.tool_calls.get(id.0.as_ref()).cloned()
    }

    /// Marks the in-flight turn accepted; returns the event to emit, once.
    pub fn accept(&mut self) -> Option<AgentEvent> {
        match self.turn {
            Some(turn) if !self.accepted => {
                self.accepted = true;
                Some(AgentEvent::Accepted { turn })
            }
            _ => None,
        }
    }
}

pub(crate) fn auth_like(message: &str) -> bool {
    let m = message.to_lowercase();
    m.contains("auth") || m.contains("login") || m.contains("log in") || m.contains("sign in")
}

pub(crate) fn error_kind(e: &acp::Error) -> AgentErrorKind {
    kind_for(i32::from(e.code), &format!("{e}"))
}

/// Classifies an ACP error by its JSON-RPC code, with the message only as a
/// fallback (some agents report sign-in and quota problems with their own
/// code).
pub(crate) fn kind_for(code: i32, message: &str) -> AgentErrorKind {
    if auth_like(message) {
        AgentErrorKind::Auth
    } else if crate::adapter::quota_like(message) || code == 402 {
        // Usage/quota wording (or a payment-required code) is its own state
        // (STRM-1076).
        AgentErrorKind::Quota
    } else if code == -32000 {
        // ACP reserves -32000 for "authentication required".
        AgentErrorKind::Auth
    } else if code == -32602 {
        // Invalid params: a model/configuration choice the agent cannot use.
        // Retrying the same request cannot succeed, so surface it promptly.
        AgentErrorKind::Configuration
    } else if code == 429 {
        // A bare 429 is a transient rate limit, not proof of exhausted
        // usage: stay on the bounded-backoff transport path (STRM-1076
        // review).
        AgentErrorKind::Transport
    } else {
        AgentErrorKind::Protocol
    }
}

pub(crate) fn choose_mcp(
    pref: ChatToolsPreference,
    http_ok: bool,
    ep: &ChatToolsEndpoint,
) -> ChatToolsTransport {
    match (pref, http_ok, ep.bridge.is_some()) {
        (ChatToolsPreference::Auto, true, _) => ChatToolsTransport::Http,
        (_, _, true) => ChatToolsTransport::StdioBridge,
        (ChatToolsPreference::Auto, false, false) => ChatToolsTransport::None,
        (ChatToolsPreference::StdioBridge, _, false) => {
            if http_ok {
                ChatToolsTransport::Http
            } else {
                ChatToolsTransport::None
            }
        }
    }
}

// ---------- v1 ----------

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

struct AcpSession {
    info: SessionInfo,
    cmd: mpsc::UnboundedSender<Cmd>,
}

impl AgentSession for AcpSession {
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
            // The connection task bounds the session/close request itself. If
            // it has already exited, the receiver closes and this returns.
            let _ = closed.await;
        })
    }
}

fn v1_caps(init: &v1::InitializeResponse) -> (Caps, Vec<Arc<str>>, bool) {
    let a = &init.agent_capabilities;
    let mut caps = Caps::CHAT_TOOLS_STDIO | Caps::INTERRUPT;
    let http = a.mcp_capabilities.http;
    if http {
        caps.insert(Caps::CHAT_TOOLS_HTTP);
    }
    if a.load_session || a.session_capabilities.resume.is_some() {
        caps.insert(Caps::RESUME);
    }
    let mut ext = Vec::new();
    let meta = serde_json::to_value(init).unwrap_or_default();
    if meta.pointer("/_meta/steering/supported") == Some(&serde_json::Value::Bool(true)) {
        ext.push(Arc::from("_session/steering (vendor steering)"));
    }
    if meta.pointer("/agentCapabilities/_meta/claudeCode/promptQueueing")
        == Some(&serde_json::Value::Bool(true))
    {
        ext.push(Arc::from(
            "_meta.claudeCode.promptQueueing (vendor queueing)",
        ));
    }
    if meta
        .pointer("/agentCapabilities/sessionCapabilities/systemPrompt")
        .is_some()
    {
        ext.push(Arc::from("sessionCapabilities.systemPrompt (unstable)"));
    }
    (caps, ext, http)
}

fn v1_mcp_servers(kind: ChatToolsTransport, ep: &ChatToolsEndpoint) -> Vec<v1::McpServer> {
    match kind {
        ChatToolsTransport::Http => vec![v1::McpServer::Http(
            v1::McpServerHttp::new("chaos-control", ep.url.clone()).headers(vec![
                v1::HttpHeader::new("Authorization", format!("Bearer {}", ep.token)),
            ]),
        )],
        ChatToolsTransport::StdioBridge => {
            let b = ep.bridge.as_ref().expect("bridge chosen only when present");
            vec![v1::McpServer::Stdio(
                v1::McpServerStdio::new("chaos-control", b.command.clone())
                    .args(b.args.clone())
                    .env(vec![
                        v1::EnvVariable::new("CHAOS_MCP_URL", ep.url.clone()),
                        v1::EnvVariable::new("CHAOS_MCP_TOKEN", ep.token.clone()),
                    ]),
            )]
        }
        ChatToolsTransport::None => Vec::new(),
    }
}

pub(crate) fn token_usage_from_parts(
    total_tokens: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    thought_tokens: Option<u64>,
    cached_read_tokens: Option<u64>,
    cached_write_tokens: Option<u64>,
) -> TokenUsage {
    TokenUsage {
        total_tokens,
        input_tokens,
        output_tokens,
        thought_tokens,
        cached_read_tokens,
        cached_write_tokens,
    }
}

pub(crate) fn field_from_maybe<T: Clone>(value: &MaybeUndefined<T>) -> FieldUpdate<T> {
    match value {
        MaybeUndefined::Undefined => FieldUpdate::Unchanged,
        MaybeUndefined::Null => FieldUpdate::Clear,
        MaybeUndefined::Value(value) => FieldUpdate::Set(value.clone()),
    }
}

fn usage_cost(amount: f64, currency: &str) -> UsageCost {
    UsageCost {
        amount,
        currency: Arc::from(currency),
    }
}

fn cumulative_usage_v1(value: &v1::CumulativeUsage) -> CumulativeUsage {
    let usage = token_usage_from_parts(
        value.usage.total_tokens,
        value.usage.input_tokens,
        value.usage.output_tokens,
        value.usage.thought_tokens,
        value.usage.cached_read_tokens,
        value.usage.cached_write_tokens,
    );
    let models = value
        .models
        .as_ref()
        .map(|models| {
            models
                .iter()
                .map(|model| ModelUsage {
                    model: Arc::from(model.model.as_str()),
                    usage: token_usage_from_parts(
                        model.usage.total_tokens,
                        model.usage.input_tokens,
                        model.usage.output_tokens,
                        model.usage.thought_tokens,
                        model.usage.cached_read_tokens,
                        model.usage.cached_write_tokens,
                    ),
                })
                .collect()
        })
        .unwrap_or_default();
    CumulativeUsage { usage, models }
}

/// Normalise a v1 `usage_update` into a protocol-neutral session snapshot
/// patch. The session's model, when known, attributes the reported cost.
pub(crate) fn session_usage_v1(
    update: &v1::UsageUpdate,
    session_model: Option<&Arc<str>>,
) -> SessionUsageUpdate {
    SessionUsageUpdate {
        model: session_model
            .map(|model| FieldUpdate::Set(model.clone()))
            .unwrap_or(FieldUpdate::Unchanged),
        used_tokens: FieldUpdate::Set(update.used),
        context_size: FieldUpdate::Set(update.size),
        cost: match &update.cost {
            Some(cost) => FieldUpdate::Set(usage_cost(cost.amount, &cost.currency)),
            None => FieldUpdate::Unchanged,
        },
        cumulative: match &update.cumulative_usage {
            MaybeUndefined::Undefined => FieldUpdate::Unchanged,
            MaybeUndefined::Null => FieldUpdate::Clear,
            MaybeUndefined::Value(value) => FieldUpdate::Set(cumulative_usage_v1(value)),
        },
    }
}

/// Normalise a v1 `token_usage` update into one model-call record.
pub(crate) fn model_call_usage_v1(
    token: &v1::TokenUsage,
    turn: Option<BatchId>,
    session_model: Option<&Arc<str>>,
) -> ModelCallUsage {
    let model = token
        .model
        .as_deref()
        .map(Arc::from)
        .or_else(|| session_model.cloned());
    ModelCallUsage {
        turn,
        model,
        usage: token_usage_from_parts(
            token.usage.total_tokens,
            token.usage.input_tokens,
            token.usage.output_tokens,
            token.usage.thought_tokens,
            token.usage.cached_read_tokens,
            token.usage.cached_write_tokens,
        ),
    }
}

fn cumulative_usage_v2(value: &v2::CumulativeUsage) -> CumulativeUsage {
    let usage = token_usage_from_parts(
        value.usage.total_tokens,
        value.usage.input_tokens,
        value.usage.output_tokens,
        value.usage.thought_tokens,
        value.usage.cached_read_tokens,
        value.usage.cached_write_tokens,
    );
    let models = value
        .models
        .as_ref()
        .map(|models| {
            models
                .iter()
                .map(|model| ModelUsage {
                    model: Arc::from(model.model.as_str()),
                    usage: token_usage_from_parts(
                        model.usage.total_tokens,
                        model.usage.input_tokens,
                        model.usage.output_tokens,
                        model.usage.thought_tokens,
                        model.usage.cached_read_tokens,
                        model.usage.cached_write_tokens,
                    ),
                })
                .collect()
        })
        .unwrap_or_default();
    CumulativeUsage { usage, models }
}

/// Normalise a v2 `usage_update` patch. Omitted fields stay unchanged, null
/// clears them, and a value replaces them.
pub(crate) fn session_usage_v2(
    update: &v2::UsageUpdate,
    session_model: Option<&Arc<str>>,
) -> SessionUsageUpdate {
    SessionUsageUpdate {
        model: session_model
            .map(|model| FieldUpdate::Set(model.clone()))
            .unwrap_or(FieldUpdate::Unchanged),
        used_tokens: field_from_maybe(&update.used),
        context_size: field_from_maybe(&update.size),
        cost: match &update.cost {
            MaybeUndefined::Undefined => FieldUpdate::Unchanged,
            MaybeUndefined::Null => FieldUpdate::Clear,
            MaybeUndefined::Value(cost) => {
                FieldUpdate::Set(usage_cost(cost.amount, &cost.currency))
            }
        },
        cumulative: match &update.cumulative_usage {
            MaybeUndefined::Undefined => FieldUpdate::Unchanged,
            MaybeUndefined::Null => FieldUpdate::Clear,
            MaybeUndefined::Value(value) => FieldUpdate::Set(cumulative_usage_v2(value)),
        },
    }
}

/// Normalise a v2 `token_usage` update into one model-call record.
pub(crate) fn model_call_usage_v2(
    token: &v2::TokenUsage,
    turn: Option<BatchId>,
    session_model: Option<&Arc<str>>,
) -> ModelCallUsage {
    let model = token
        .model
        .as_deref()
        .map(Arc::from)
        .or_else(|| session_model.cloned());
    ModelCallUsage {
        turn,
        model,
        usage: token_usage_from_parts(
            token.usage.total_tokens,
            token.usage.input_tokens,
            token.usage.output_tokens,
            token.usage.thought_tokens,
            token.usage.cached_read_tokens,
            token.usage.cached_write_tokens,
        ),
    }
}

fn is_turn_content(u: &v1::SessionUpdate) -> bool {
    matches!(
        u,
        v1::SessionUpdate::UserMessageChunk(_)
            | v1::SessionUpdate::AgentMessageChunk(_)
            | v1::SessionUpdate::AgentThoughtChunk(_)
            | v1::SessionUpdate::ToolCall(_)
            | v1::SessionUpdate::ToolCallUpdate(_)
            | v1::SessionUpdate::Plan(_)
    )
}

fn v1_outcome(stop: v1::StopReason) -> TurnOutcome {
    match stop {
        v1::StopReason::EndTurn => TurnOutcome::Completed,
        v1::StopReason::Cancelled => TurnOutcome::Cancelled,
        v1::StopReason::Refusal => TurnOutcome::Refused,
        v1::StopReason::MaxTokens | v1::StopReason::MaxTurnRequests => TurnOutcome::MaxTokens,
        other => TurnOutcome::Other(Arc::from(format!("{other:?}"))),
    }
}

fn v1_kind(k: &v1::PermissionOptionKind) -> OptionKind {
    match k {
        v1::PermissionOptionKind::AllowOnce => OptionKind::AllowOnce,
        v1::PermissionOptionKind::AllowAlways => OptionKind::AllowAlways,
        _ => OptionKind::Other,
    }
}

/// Permission requests whose tool kind is Read/Search/Think are answered at once
/// only when they come from the harness's own built-in tools (not MCP-origin).
/// MCP-origin calls and unknown provenance go to the approval broker (fail closed).
/// See STRM-612 evidence matrix and STRM-924.
pub(crate) fn is_mcp_tool_name(name: Option<&str>) -> bool {
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        // Provenance can't be determined -> treat as MCP-origin (fail closed).
        return true;
    };
    let lower = name.to_ascii_lowercase();
    lower.starts_with("mcp__") || lower.starts_with("mcp_") || lower.starts_with("mcp:")
}

/// Tool-name prefix of Chaos Control's own chat MCP server as harnesses report
/// it (`mcp__<server>__<tool>`).
const CHAT_TOOL_PREFIX: &str = "mcp__chaos-control__";

/// Devin's option id for "allow calling all tools on this MCP server (this
/// session)".
pub(crate) const ALLOW_SERVER_SESSION_OPTION: &str = "allow_server_session";

/// Whether `name` is one of Chaos Control's own chat tools. Chat tools never
/// touch the filesystem or shell, so their permission asks are auto-answered
/// (STRM-944); other MCP servers and exec/edit tools are not.
pub(crate) fn is_chat_tool_name(name: Option<&str>) -> bool {
    name.and_then(|n| n.strip_prefix(CHAT_TOOL_PREFIX))
        .is_some_and(|tool| !tool.is_empty())
}

fn v1_is_mcp_origin(req: &v1::RequestPermissionRequest) -> bool {
    is_mcp_tool_name(req.tool_call.fields.name.as_deref())
}

/// Answers a permission ask for a `mcp__chaos-control__*` tool without
/// involving the user, regardless of execution mode (STRM-944): with the
/// harness's `allow_server_session` option when it offers one (Devin), and
/// otherwise with the recognised one-time allow ([`auto_allow`], allow-once
/// before allow-always) — most harnesses ask on every MCP call and offer no
/// server-session option, and carding the human for Chaos Control's own
/// room tools is exactly the friction Hx flagged (#2209). The chat tools
/// themselves still run under token scope + domain rules. An exec/edit or
/// file-changing kind is never auto-answered, even with a chat-tool name,
/// and an ask with no recognised allow option returns `None` (fail closed
/// to the broker), so those prompts stay on the broker/mode rules.
fn v1_chat_tool_allow(req: &v1::RequestPermissionRequest) -> Option<v1::RequestPermissionResponse> {
    if !is_chat_tool_name(req.tool_call.fields.name.as_deref()) {
        return None;
    }
    if !matches!(
        req.tool_call.fields.kind,
        None | Some(
            v1::ToolKind::Read | v1::ToolKind::Search | v1::ToolKind::Think | v1::ToolKind::Other
        )
    ) {
        return None;
    }
    if let Some(o) = req
        .options
        .iter()
        .find(|o| o.option_id.0.as_ref() == ALLOW_SERVER_SESSION_OPTION)
    {
        return Some(v1::RequestPermissionResponse::new(
            v1::RequestPermissionOutcome::Selected(v1::SelectedPermissionOutcome::new(
                o.option_id.clone(),
            )),
        ));
    }
    let opts: Vec<OptionKind> = req.options.iter().map(|o| v1_kind(&o.kind)).collect();
    auto_allow(&opts).map(|ix| {
        v1::RequestPermissionResponse::new(v1::RequestPermissionOutcome::Selected(
            v1::SelectedPermissionOutcome::new(req.options[ix].option_id.clone()),
        ))
    })
}

/// The operation kind for a v1 permission ask, preferring the ask's own
/// fields and falling back to the earlier tool-call update this ask patches.
fn v1_operation(
    req: &v1::RequestPermissionRequest,
    tracked: Option<&TrackedToolCall>,
) -> OperationKind {
    let kind = req
        .tool_call
        .fields
        .kind
        .map(|k| v1_tool_kind_name(k).to_string())
        .or_else(|| tracked.and_then(|t| t.kind.clone()));
    operation_from_acp_kind(kind.as_deref())
}

/// The tracked call's operation kind, when one was recorded. Used as a
/// conservative second view when the ask supplies a different kind.
fn v1_tracked_operation(tracked: Option<&TrackedToolCall>) -> Option<OperationKind> {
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
/// supplied field replaces the tracked call's field, and an omitted field
/// falls back to the tracked call. Empty means the harness did not expose a
/// path after the patch.
fn v1_target_paths(
    req: &v1::RequestPermissionRequest,
    tracked: Option<&TrackedToolCall>,
) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    match &req.tool_call.fields.locations {
        Some(locations) => paths.extend(locations.iter().map(|l| l.path.clone())),
        None => {
            if let Some(tracked) = tracked {
                paths.extend(tracked.locations.iter().cloned());
            }
        }
    }
    match &req.tool_call.fields.raw_input {
        Some(raw) => paths.extend(protected_paths::paths_from_raw_input(raw)),
        None => {
            if let Some(tracked) = tracked
                && let Some(raw) = &tracked.raw_input
            {
                paths.extend(protected_paths::paths_from_raw_input(raw));
            }
        }
    }
    dedup_paths(paths)
}

/// Every target path reported for this call: the tracked call's fields plus
/// the ask's own. The conservative backstop so a replacement cannot erase a
/// protected target the same call exposed earlier.
fn v1_reported_paths(
    req: &v1::RequestPermissionRequest,
    tracked: Option<&TrackedToolCall>,
) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let Some(tracked) = tracked {
        paths.extend(tracked.locations.iter().cloned());
        if let Some(raw) = &tracked.raw_input {
            paths.extend(protected_paths::paths_from_raw_input(raw));
        }
    }
    if let Some(locations) = &req.tool_call.fields.locations {
        paths.extend(locations.iter().map(|l| l.path.clone()));
    }
    if let Some(raw) = &req.tool_call.fields.raw_input {
        paths.extend(protected_paths::paths_from_raw_input(raw));
    }
    dedup_paths(paths)
}

fn v1_path_classification(
    req: &v1::RequestPermissionRequest,
    policy: &ProtectedPathsHandle,
    ctx: &PathMatchContext,
    tracked: Option<&TrackedToolCall>,
) -> PathClassification {
    let operation = v1_operation(req, tracked);
    let prior_operation = v1_tracked_operation(tracked);
    let current_paths = v1_target_paths(req, tracked);
    let reported_paths = v1_reported_paths(req, tracked);
    protected_paths::classify_patched_call(
        policy,
        ctx,
        operation,
        prior_operation,
        &current_paths,
        &reported_paths,
    )
}

/// Whether a v1 ask may take the read auto-allow fast path: a non-MCP
/// Read/Search whose exposed target path is classified safe (not secret and
/// not unknown). Everything else goes to the approval broker.
fn v1_is_read(
    req: &v1::RequestPermissionRequest,
    policy: &ProtectedPathsHandle,
    ctx: &PathMatchContext,
    tracked: Option<&TrackedToolCall>,
) -> bool {
    let operation = v1_operation(req, tracked);
    matches!(
        operation,
        crate::execution_mode::OperationKind::Read | crate::execution_mode::OperationKind::Search
    ) && !v1_is_mcp_origin(req)
        && v1_path_classification(req, policy, ctx, tracked).is_allowed()
}

fn select_allow_v1(req: &v1::RequestPermissionRequest) -> v1::RequestPermissionResponse {
    let opts: Vec<OptionKind> = req.options.iter().map(|o| v1_kind(&o.kind)).collect();
    match auto_allow(&opts) {
        Some(ix) => v1::RequestPermissionResponse::new(v1::RequestPermissionOutcome::Selected(
            v1::SelectedPermissionOutcome::new(req.options[ix].option_id.clone()),
        )),
        None => v1_cancelled(),
    }
}

fn v1_cancelled() -> v1::RequestPermissionResponse {
    v1::RequestPermissionResponse::new(v1::RequestPermissionOutcome::Cancelled)
}

fn v1_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Surfaces an approval-required request to the user via [`ApprovalBroker`] and
/// answers with the option the user picked. Fails closed when no user decision
/// is available, so nothing approval-required is ever auto-allowed.
/// `kind` is the harness's operation kind (never the title) and `project` the
/// session's project; both ride in the request context so the broker can apply
/// the execution mode (STRM-920 slice 1).
#[allow(clippy::too_many_arguments)]
async fn v1_broker_answer(
    req: &v1::RequestPermissionRequest,
    agent: MemberId,
    channel: ChannelId,
    turn: Option<BatchId>,
    harness: &str,
    broker: Arc<dyn ApprovalBroker>,
    classification: &PathClassification,
    kind: OperationKind,
    project: Option<ProjectId>,
) -> v1::RequestPermissionResponse {
    let now = v1_now_ms();
    let cc_request_id = next_request_id("acp-v1", req.session_id.0.as_ref());
    let request = ApprovalRequest {
        cc_request_id: cc_request_id.clone(),
        provider: ApprovalProvider::Other(Arc::from("acp_v1")),
        provider_request_ref: req.session_id.0.clone(),
        session_id: req.session_id.0.clone(),
        agent,
        channel,
        turn,
        operation: ApprovalOperation {
            action: Arc::from("acp_permission"),
            tool_name: None,
            summary: req.tool_call.fields.title.as_deref().map(Arc::from),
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
                        v1::PermissionOptionKind::AllowOnce => "allow_once",
                        v1::PermissionOptionKind::AllowAlways => "allow_always",
                        v1::PermissionOptionKind::RejectOnce => "reject_once",
                        v1::PermissionOptionKind::RejectAlways => "reject_always",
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
            return v1_cancelled();
        }
    };
    if decision.cc_request_id != cc_request_id {
        chaos_log::log(
            chaos_log::Level::Error,
            "adapter.acp",
            format!(
                "acp-v1 approval correlation mismatch: expected {}, got {}; failing closed",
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
        return v1_cancelled();
    }
    match decision.decision {
        ApprovalDecisionKind::Selected { choice } => {
            if let Some(o) = req.options.iter().find(|o| o.option_id.0 == choice) {
                let reply =
                    v1::RequestPermissionResponse::new(v1::RequestPermissionOutcome::Selected(
                        v1::SelectedPermissionOutcome::new(o.option_id.clone()),
                    ));
                let _ = broker
                    .record_outcome(ApprovalOutcome {
                        cc_request_id: decision.cc_request_id,
                        state: match o.kind {
                            v1::PermissionOptionKind::AllowOnce
                            | v1::PermissionOptionKind::AllowAlways => {
                                ApprovalOutcomeState::Allowed
                            }
                            v1::PermissionOptionKind::RejectOnce
                            | v1::PermissionOptionKind::RejectAlways => {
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
                        error: Some(Arc::from("invalid ACP v1 decision choice")),
                        recorded_at: Some(now),
                    })
                    .await;
                v1_cancelled()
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
            v1_cancelled()
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn answer_v1(
    req: &v1::RequestPermissionRequest,
    agent: MemberId,
    channel: ChannelId,
    turn: Option<BatchId>,
    harness: &str,
    approval_broker: Option<Arc<dyn ApprovalBroker>>,
    policy: &ProtectedPathsHandle,
    cwd: &std::path::Path,
    tracked: Option<&TrackedToolCall>,
    project: Option<ProjectId>,
) -> v1::RequestPermissionResponse {
    if let Some(allow) = v1_chat_tool_allow(req) {
        return allow;
    }
    let ctx = PathMatchContext::from_env(cwd);
    let classification = v1_path_classification(req, policy, &ctx, tracked);
    if v1_is_read(req, policy, &ctx, tracked) {
        return select_allow_v1(req);
    }
    match approval_broker {
        Some(broker) => {
            let kind = v1_operation(req, tracked);
            v1_broker_answer(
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
        None => v1_cancelled(),
    }
}

async fn open_v1(
    transport: DynConnectTo<Client>,
    req: OpenSession,
    harness: Arc<str>,
    pref: ChatToolsPreference,
    model: Option<Arc<str>>,
) -> Result<Arc<dyn AgentSession>, AgentError> {
    let (ready_tx, ready_rx) = oneshot::channel::<Result<SessionInfo, AgentError>>();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    let tracker = Arc::new(Mutex::new(Tracker::default()));
    let events = req.events.clone();
    let approval_broker = req.approval_broker.clone();
    let agent = req.agent;
    let channel = req.channel;
    tokio::spawn(run_v1(
        transport,
        req,
        harness,
        pref,
        model,
        tracker,
        cmd_rx,
        ready_tx,
        events,
        approval_broker,
        agent,
        channel,
    ));
    let info = ready_rx
        .await
        .map_err(|_| AgentError::new(AgentErrorKind::Transport, "agent exited during setup"))??;
    Ok(Arc::new(AcpSession { info, cmd: cmd_tx }))
}

#[allow(clippy::too_many_arguments)]
async fn run_v1(
    transport: DynConnectTo<Client>,
    req: OpenSession,
    harness: Arc<str>,
    pref: ChatToolsPreference,
    model: Option<Arc<str>>,
    tracker: Arc<Mutex<Tracker>>,
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    ready_tx: oneshot::Sender<Result<SessionInfo, AgentError>>,
    events: EventSink,
    approval_broker: Option<Arc<dyn ApprovalBroker>>,
    agent: MemberId,
    channel: ChannelId,
) {
    let ready_tx = Arc::new(Mutex::new(Some(ready_tx)));
    let ready_for_main = ready_tx.clone();
    // Set once the session is handed out; only then do exits become events.
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started_main = started.clone();
    // Created inside the connect closure; kept for session-scoped cleanup.
    let session_id_for_cleanup = Arc::new(Mutex::new(None::<Arc<str>>));
    let session_id_for_connect = session_id_for_cleanup.clone();
    let t_notif = tracker.clone();
    let t_perm = tracker.clone();
    let ev_notif = events.clone();
    let ev_perm = events.clone();
    let ev_main = events.clone();
    let t_main = tracker.clone();
    let session_cwd = req.cwd.clone();
    let protected_paths = req.protected_paths.clone();
    let project = req.project.clone();
    let harness_for_permission = harness.clone();
    // The model the session runs, once session/new reported it. Used to
    // attribute usage updates that omit the model field.
    let session_model = Arc::new(Mutex::new(None::<Arc<str>>));
    let session_model_notif = session_model.clone();
    let session_model_connect = session_model.clone();

    let result = Client
        .v1()
        .name("chaos-control")
        .on_receive_notification(
            async move |n: v1::SessionNotification, _cx| {
                let mut out = Vec::new();
                let session_model = session_model_notif.lock().expect("lock").clone();
                {
                    let mut t = t_notif.lock().expect("lock");
                    if t.turn.is_some() && is_turn_content(&n.update) {
                        out.extend(t.accept());
                    }
                    match &n.update {
                        v1::SessionUpdate::AgentMessageChunk(chunk) if t.turn.is_some() => {
                            if let v1::ContentBlock::Text(text) = &chunk.content {
                                t.text.push_str(&text.text);
                            }
                        }
                        v1::SessionUpdate::ToolCall(call) if t.turn.is_some() => {
                            t.observe_v1_tool_call(call);
                            t.text.clear();
                            if let Some(turn) = t.turn {
                                use crate::adapter::ToolActivity;
                                let kind = match call.kind {
                                    v1::ToolKind::Read => ToolActivity::Read,
                                    v1::ToolKind::Edit => ToolActivity::Edit,
                                    v1::ToolKind::Search => ToolActivity::Search,
                                    v1::ToolKind::Execute => ToolActivity::Execute,
                                    v1::ToolKind::Fetch => ToolActivity::Fetch,
                                    _ => ToolActivity::Other,
                                };
                                out.push(AgentEvent::ToolActivity { turn, kind });
                            }
                            out.push(AgentEvent::Activity {
                                label: Arc::from(call.title.as_str()),
                            });
                        }
                        v1::SessionUpdate::ToolCallUpdate(update) if t.turn.is_some() => {
                            t.observe_v1_tool_call_update(update);
                            if let Some(label) = Tracker::v1_tool_call_update_activity(update) {
                                out.push(AgentEvent::Activity { label });
                            }
                        }
                        v1::SessionUpdate::UsageUpdate(update) => {
                            out.push(AgentEvent::SessionUsage(session_usage_v1(
                                update,
                                session_model.as_ref(),
                            )));
                        }
                        v1::SessionUpdate::TokenUsage(token) => {
                            out.push(AgentEvent::ModelCallUsage(model_call_usage_v1(
                                token,
                                t.turn,
                                session_model.as_ref(),
                            )));
                        }
                        v1::SessionUpdate::CompactionUpdate(update)
                            if update.status == v1::CompactionStatus::Completed
                                && t.compactions.insert(update.compaction_id.0.to_string()) =>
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
                let session_cwd = session_cwd.clone();
                let protected_paths = protected_paths.clone();
                let project = project.clone();
                async move |r: v1::RequestPermissionRequest, responder, _cx| {
                    let (turn, accepted, tracked) = {
                        let mut tracker = t_perm.lock().expect("lock");
                        let tracked = tracker.tracked_call(&r.tool_call.tool_call_id);
                        (tracker.turn, tracker.accept(), tracked)
                    };
                    if let Some(e) = accepted {
                        ev_perm.emit(e);
                    }
                    responder.respond(
                        answer_v1(
                            &r,
                            agent,
                            channel,
                            turn,
                            &harness_for_permission,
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
        .connect_with(transport, async move |conn: V1ConnectionTo<Agent>| {
            let fail = |e: AgentError| {
                if let Some(tx) = ready_for_main.lock().expect("lock").take() {
                    let _ = tx.send(Err(e));
                }
            };
            let client_capabilities = v1::ClientCapabilities::new().session(
                v1::ClientSessionCapabilities::new()
                    .token_usage(v1::TokenUsageCapabilities::new())
                    .compaction(v1::CompactionCapabilities::new()),
            );
            let init = match conn
                .send_request(
                    v1::InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(client_capabilities)
                        .client_info(v1::Implementation::new(
                            "chaos-control",
                            env!("CARGO_PKG_VERSION"),
                        )),
                )
                .block_task()
                .await
            {
                Ok(i) => i,
                Err(e) => {
                    fail(AgentError::new(error_kind(&e), format!("initialize: {e}")));
                    return Ok(());
                }
            };
            if init.protocol_version != ProtocolVersion::V1 {
                fail(AgentError::new(
                    AgentErrorKind::Protocol,
                    format!("agent selected ACP {}", init.protocol_version),
                ));
                return Ok(());
            }
            let (caps, unused_extensions, http_ok) = v1_caps(&init);
            let chat_tools = choose_mcp(pref, http_ok, &req.chat_tools);
            let new = match conn
                .send_request(
                    v1::NewSessionRequest::new(req.cwd.clone())
                        .mcp_servers(v1_mcp_servers(chat_tools, &req.chat_tools)),
                )
                .block_task()
                .await
            {
                Ok(n) => n,
                Err(e) => {
                    fail(AgentError::new(error_kind(&e), format!("session/new: {e}")));
                    return Ok(());
                }
            };
            let session_id = new.session_id.clone();
            *session_id_for_connect.lock().expect("lock") = Some(session_id.0.clone());
            let options = serde_json::to_value(&new.config_options).unwrap_or_default();
            if harness.as_ref() == "codex" && !codex_reports_read_only(&options) {
                // Report the configuration error first so a close request the
                // agent never answers cannot keep the session opening; bound
                // the best-effort cleanup so the task cannot leak either.
                fail(AgentError::new(
                    AgentErrorKind::Configuration,
                    "Codex did not report read-only session mode",
                ));
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    conn.send_request(v1::CloseSessionRequest::new(new.session_id.clone()))
                        .block_task(),
                )
                .await;
                return Ok(());
            }
            let offered = model_option(&options);
            let (current, applied) = match plan_model(model.as_ref(), offered.as_ref()) {
                ModelPlan::Set {
                    config_id,
                    value,
                    fallback,
                } => {
                    let set = conn
                        .send_request(v1::SetSessionConfigOptionRequest::new(
                            session_id.clone(),
                            config_id,
                            v1::SessionConfigValueId::new(value.clone()),
                        ))
                        .block_task()
                        .await;
                    match set {
                        Ok(_) => (Some(value), Ok(())),
                        Err(e) => (fallback, Err(format!("{e}"))),
                    }
                }
                ModelPlan::Keep { current, applied } => (current, applied),
            };
            *session_model_connect.lock().expect("lock") = current.clone();
            let models = offered.map(|o| o.models).unwrap_or_default();
            let model_note = model_outcome(model.as_deref(), &models, applied);
            let info = SessionInfo {
                model: current,
                models,
                model_note,
                caps,
                protocol: Arc::from("acp/v1"),
                native_ref: Arc::from(session_id.to_string()),
                agent_name: init
                    .agent_info
                    .as_ref()
                    .map(|i| Arc::from(format!("{} {}", i.name, i.version))),
                unused_extensions,
                chat_tools,
            };
            if let Some(tx) = ready_for_main.lock().expect("lock").take() {
                started_main.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = tx.send(Ok(info));
            }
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
                        let sent = conn.send_request(v1::PromptRequest::new(
                            session_id.clone(),
                            vec![v1::ContentBlock::Text(v1::TextContent::new(
                                text.to_string(),
                            ))],
                        ));
                        // Handed to the transport: deliver() returns Ok now.
                        let _ = done.send(Ok(()));
                        let t = t_main.clone();
                        let ev = ev_main.clone();
                        tokio::spawn(async move {
                            let result = sent.block_task().await;
                            let mut out = Vec::new();
                            {
                                let mut tr = t.lock().expect("lock");
                                if tr.turn != Some(turn) {
                                    return; // already failed by connection loss
                                }
                                match result {
                                    Ok(resp) => {
                                        out.extend(tr.accept());
                                        out.push(AgentEvent::TurnEnded {
                                            turn,
                                            outcome: v1_outcome(resp.stop_reason),
                                            final_text: Arc::from(std::mem::take(&mut tr.text)),
                                        });
                                    }
                                    Err(e) => out.push(AgentEvent::TurnFailed {
                                        turn,
                                        accepted: tr.accepted,
                                        error: AgentError::new(error_kind(&e), format!("{e}")),
                                    }),
                                }
                                tr.turn = None;
                            }
                            for e in out {
                                ev.emit(e);
                            }
                        });
                    }
                    Cmd::Cancel => {
                        let _ =
                            conn.send_notification(v1::CancelNotification::new(session_id.clone()));
                    }
                    Cmd::Close { done } => {
                        // Give a stuck agent a bounded chance to acknowledge
                        // the close; dropping the connection is the real
                        // process/transport cleanup.
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            conn.send_request(v1::CloseSessionRequest::new(session_id.clone()))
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

    // The connection is gone (closed, or the process exited).
    if let Some(tx) = ready_tx.lock().expect("lock").take() {
        let msg = match &result {
            Err(e) => format!("{e}"),
            Ok(()) => "agent exited during setup".into(),
        };
        let _ = tx.send(Err(AgentError::new(AgentErrorKind::Spawn, msg)));
        return;
    }
    if !started.load(std::sync::atomic::Ordering::SeqCst) {
        return; // setup failed and was reported through `open`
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
                    ApprovalScope::new(ApprovalProvider::Other(Arc::from("acp_v1")), session_id),
                    ApprovalResolution::Disconnect,
                )
                .await;
        }
    }
}

#[allow(dead_code)]
fn _assert_connect_to<T: ConnectTo<Client>>() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_read_only_report_is_required() {
        assert!(codex_reports_read_only(&serde_json::json!([
            {"id":"mode","currentValue":"read-only"}
        ])));
        // ACP v2 spells the option id `configId` and carries the mode category.
        assert!(codex_reports_read_only(&serde_json::json!([
            {"configId":"mode","category":"mode","currentValue":"read-only"}
        ])));
        assert!(codex_reports_read_only(&serde_json::json!([
            {"configId":"mode","currentValue":"read-only"}
        ])));
        assert!(!codex_reports_read_only(&serde_json::json!([
            {"id":"mode","currentValue":"full-access"}
        ])));
        assert!(!codex_reports_read_only(&serde_json::json!([
            {"configId":"mode","category":"mode","currentValue":"agent"}
        ])));
        assert!(!codex_reports_read_only(&serde_json::json!([])));
    }

    #[test]
    fn codex_harness_env_overrides_initial_agent_mode_only() {
        let env = vec![
            ("INITIAL_AGENT_MODE".to_string(), "agent".to_string()),
            ("KEEP".to_string(), "1".to_string()),
        ];
        assert_eq!(
            pinned_harness_env("codex", &env),
            vec![
                ("KEEP".to_string(), "1".to_string()),
                ("INITIAL_AGENT_MODE".to_string(), "read-only".to_string()),
            ]
        );
        assert_eq!(pinned_harness_env("claude-code", &env), env);
    }

    #[test]
    fn v1_tool_call_update_title_refreshes_activity_label() {
        // STRM-1001: first tool_call may carry a generic title ("shell") while
        // the real command arrives later in a tool_call_update title.
        let mut fields = v1::ToolCallUpdateFields::new().title("git status --short".to_string());
        let update = v1::ToolCallUpdate::new(v1::ToolCallId::new("c1"), fields.clone());
        assert_eq!(
            Tracker::v1_tool_call_update_activity(&update).as_deref(),
            Some("git status --short")
        );

        // An update with no title does not refresh the label.
        let no_title =
            v1::ToolCallUpdate::new(v1::ToolCallId::new("c1"), v1::ToolCallUpdateFields::new());
        assert_eq!(Tracker::v1_tool_call_update_activity(&no_title), None);

        // A blank title is ignored.
        fields = v1::ToolCallUpdateFields::new().title("   ".to_string());
        let blank = v1::ToolCallUpdate::new(v1::ToolCallId::new("c1"), fields);
        assert_eq!(Tracker::v1_tool_call_update_activity(&blank), None);
    }

    fn v1_req(name: Option<&str>, kind: Option<v1::ToolKind>) -> v1::RequestPermissionRequest {
        let mut fields = v1::ToolCallUpdateFields::new().title("t");
        if let Some(name) = name {
            fields = fields.name(name.to_string());
        }
        if let Some(kind) = kind {
            fields = fields.kind(Some(kind));
        }
        let call = v1::ToolCallUpdate::new(v1::ToolCallId::new("c1"), fields);
        v1::RequestPermissionRequest::new(
            "s1",
            call,
            vec![v1::PermissionOption::new(
                "allow",
                "Allow",
                v1::PermissionOptionKind::AllowOnce,
            )],
        )
    }

    fn v1_ctx() -> PathMatchContext {
        PathMatchContext::new("/work", Some(std::path::PathBuf::from("/home/me")))
    }

    fn v1_req_with_path(
        name: Option<&str>,
        kind: Option<v1::ToolKind>,
        path: &str,
    ) -> v1::RequestPermissionRequest {
        let mut req = v1_req(name, kind);
        req.tool_call.fields.raw_input = Some(serde_json::json!({"path": path}));
        req
    }

    #[test]
    fn v1_read_kind_builtin_name_with_safe_path_is_auto_allowed() {
        let req = v1_req_with_path(Some("Read"), Some(v1::ToolKind::Read), "src/main.rs");
        let policy = ProtectedPathsHandle::default();
        assert!(v1_is_read(&req, &policy, &v1_ctx(), None));
    }

    #[test]
    fn v1_select_allow_fails_closed_without_a_recognised_allow_option() {
        // A safe-path read is auto-answered only with a real allow option.
        // With an unfamiliar option vocabulary the ask is cancelled rather
        // than answered with the provider's first option blind, which may be
        // a lasting allow (STRM-1095).
        let mut req = v1_req_with_path(Some("Read"), Some(v1::ToolKind::Read), "src/main.rs");
        req.options = vec![v1::PermissionOption::new(
            "deny",
            "Deny",
            v1::PermissionOptionKind::RejectOnce,
        )];
        assert!(matches!(
            select_allow_v1(&req).outcome,
            v1::RequestPermissionOutcome::Cancelled
        ));
        // With an allow option offered the read is still answered at once.
        let req = v1_req_with_path(Some("Read"), Some(v1::ToolKind::Read), "src/main.rs");
        assert!(matches!(
            select_allow_v1(&req).outcome,
            v1::RequestPermissionOutcome::Selected(_)
        ));
    }

    #[test]
    fn v1_read_without_exposed_path_fails_closed() {
        let req = v1_req(Some("Read"), Some(v1::ToolKind::Read));
        let policy = ProtectedPathsHandle::default();
        assert!(!v1_is_read(&req, &policy, &v1_ctx(), None));
    }

    #[test]
    fn v1_secret_read_fails_closed_to_approval() {
        let req = v1_req_with_path(Some("Read"), Some(v1::ToolKind::Read), ".env");
        let policy = ProtectedPathsHandle::default();
        assert!(!v1_is_read(&req, &policy, &v1_ctx(), None));
    }

    #[test]
    fn v1_mcp_tool_claiming_read_is_not_auto_allowed() {
        let req = v1_req_with_path(
            Some("mcp__chaos-control__chat_read"),
            Some(v1::ToolKind::Read),
            "src/main.rs",
        );
        let policy = ProtectedPathsHandle::default();
        assert!(!v1_is_read(&req, &policy, &v1_ctx(), None));
    }

    #[test]
    fn v1_read_kind_without_name_fails_closed() {
        let req = v1_req_with_path(None, Some(v1::ToolKind::Read), "src/main.rs");
        let policy = ProtectedPathsHandle::default();
        assert!(!v1_is_read(&req, &policy, &v1_ctx(), None));
    }

    #[test]
    fn v1_tracked_tool_call_supplies_path_for_a_patch_ask() {
        let req = v1_req(Some("Read"), Some(v1::ToolKind::Read));
        let tracked = TrackedToolCall {
            name: Some("Read".into()),
            kind: Some("read".into()),
            locations: vec![std::path::PathBuf::from("/work/.env")],
            raw_input: None,
        };
        let policy = ProtectedPathsHandle::default();
        let classification = v1_path_classification(&req, &policy, &v1_ctx(), Some(&tracked));
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::SecretPath)
        );
        assert!(!v1_is_read(&req, &policy, &v1_ctx(), Some(&tracked)));
    }

    #[test]
    fn v1_request_path_replacement_cannot_drop_tracked_secret_target() {
        let req = v1_req_with_path(Some("Read"), Some(v1::ToolKind::Read), "src/main.rs");
        let tracked = TrackedToolCall {
            name: Some("Read".into()),
            kind: Some("read".into()),
            locations: vec![std::path::PathBuf::from("/work/.env")],
            raw_input: None,
        };
        let policy = ProtectedPathsHandle::default();
        let classification = v1_path_classification(&req, &policy, &v1_ctx(), Some(&tracked));
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::SecretPath)
        );
        assert!(!v1_is_read(&req, &policy, &v1_ctx(), Some(&tracked)));
    }

    #[test]
    fn v1_empty_path_replacement_fails_closed_instead_of_reusing_tracked_safe_path() {
        let mut req = v1_req(Some("Read"), Some(v1::ToolKind::Read));
        req.tool_call.fields.locations = Some(Vec::new());
        req.tool_call.fields.raw_input = Some(serde_json::json!({}));
        let tracked = TrackedToolCall {
            name: Some("Read".into()),
            kind: Some("read".into()),
            locations: Vec::new(),
            raw_input: Some(serde_json::json!({"path": "src/main.rs"})),
        };
        let policy = ProtectedPathsHandle::default();
        let classification = v1_path_classification(&req, &policy, &v1_ctx(), Some(&tracked));
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::UnknownPath)
        );
        assert!(!v1_is_read(&req, &policy, &v1_ctx(), Some(&tracked)));
    }

    #[test]
    fn v1_request_kind_replacement_cannot_narrow_tracked_protected_edit() {
        let req = v1_req_with_path(Some("Read"), Some(v1::ToolKind::Read), "src/main.rs");
        let tracked = TrackedToolCall {
            name: Some("Edit".into()),
            kind: Some("edit".into()),
            locations: vec![std::path::PathBuf::from("/work/.git/hooks/pre-commit")],
            raw_input: None,
        };
        let policy = ProtectedPathsHandle::default();
        let classification = v1_path_classification(&req, &policy, &v1_ctx(), Some(&tracked));
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::ProtectedPath)
        );
        assert!(!v1_is_read(&req, &policy, &v1_ctx(), Some(&tracked)));
    }

    #[test]
    fn v1_protected_edit_classification_is_attached_reason() {
        let req = v1_req_with_path(
            Some("Edit"),
            Some(v1::ToolKind::Edit),
            ".git/hooks/pre-commit",
        );
        let policy = ProtectedPathsHandle::default();
        let classification = v1_path_classification(&req, &policy, &v1_ctx(), None);
        assert!(classification.needs_approval());
        assert_eq!(
            classification.reason,
            Some(crate::protected_paths::PathApprovalReason::ProtectedPath)
        );
    }

    fn with_server_session(mut req: v1::RequestPermissionRequest) -> v1::RequestPermissionRequest {
        req.options.push(v1::PermissionOption::new(
            "allow_server_session",
            "Allow calling all tools on the chaos-control MCP server (this session)",
            v1::PermissionOptionKind::AllowAlways,
        ));
        req
    }

    #[test]
    fn v1_chat_tool_allow_picks_server_session_option() {
        let req = with_server_session(v1_req(
            Some("mcp__chaos-control__chat_context"),
            Some(v1::ToolKind::Other),
        ));
        let resp = v1_chat_tool_allow(&req).expect("chat tool is auto-allowed");
        match resp.outcome {
            v1::RequestPermissionOutcome::Selected(sel) => {
                assert_eq!(sel.option_id.0.as_ref(), "allow_server_session");
            }
            other => panic!("expected Selected, got {other:?}"),
        }
    }

    #[test]
    fn v1_chat_tool_allow_requires_chat_tool_name_and_option() {
        // Other MCP servers, bare prefix, and non-MCP names are not chat tools.
        for name in [
            Some("mcp__other__chat_context"),
            Some("mcp__chaos-control__"),
            Some("run_shell"),
            None,
        ] {
            let req = with_server_session(v1_req(name, Some(v1::ToolKind::Other)));
            assert!(v1_chat_tool_allow(&req).is_none(), "{name:?}");
        }
        // Without allow_server_session the recognised one-time allow is
        // picked instead of carding the user (Hx #2209).
        let req = v1_req(
            Some("mcp__chaos-control__chat_context"),
            Some(v1::ToolKind::Other),
        );
        let resp = v1_chat_tool_allow(&req).expect("chat tool is auto-allowed once");
        match resp.outcome {
            v1::RequestPermissionOutcome::Selected(sel) => {
                assert_eq!(sel.option_id.0.as_ref(), "allow");
            }
            other => panic!("expected Selected, got {other:?}"),
        }
        // With no recognised allow option at all it still fails closed.
        let mut req = v1_req(
            Some("mcp__chaos-control__chat_context"),
            Some(v1::ToolKind::Other),
        );
        req.options.clear();
        assert!(v1_chat_tool_allow(&req).is_none());
    }

    #[test]
    fn v1_chat_tool_allow_never_answers_exec_or_edit_kinds() {
        for kind in [
            v1::ToolKind::Edit,
            v1::ToolKind::Execute,
            v1::ToolKind::Delete,
            v1::ToolKind::Move,
        ] {
            let req =
                with_server_session(v1_req(Some("mcp__chaos-control__chat_context"), Some(kind)));
            assert!(v1_chat_tool_allow(&req).is_none(), "{kind:?}");
        }
    }

    #[test]
    fn v1_token_usage_frame_normalizes_and_falls_back_to_session_model() {
        let update: v1::SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "token_usage",
            "usage": {
                "totalTokens": 120,
                "inputTokens": 90,
                "outputTokens": 30,
                "thoughtTokens": 5,
                "cachedReadTokens": 40,
                "cachedWriteTokens": 10
            },
            "model": "provider/model-a"
        }))
        .unwrap();
        let v1::SessionUpdate::TokenUsage(token) = update else {
            panic!("expected token_usage");
        };
        let fallback: Arc<str> = Arc::from("session-model");
        let call = model_call_usage_v1(&token, Some(BatchId(7)), Some(&fallback));
        assert_eq!(call.turn, Some(BatchId(7)));
        assert_eq!(call.model.as_deref(), Some("provider/model-a"));
        assert_eq!(
            call.usage,
            TokenUsage {
                total_tokens: 120,
                input_tokens: Some(90),
                output_tokens: Some(30),
                thought_tokens: Some(5),
                cached_read_tokens: Some(40),
                cached_write_tokens: Some(10),
            }
        );

        let update: v1::SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "token_usage",
            "usage": {"totalTokens": 10}
        }))
        .unwrap();
        let v1::SessionUpdate::TokenUsage(token) = update else {
            panic!("expected token_usage");
        };
        let call = model_call_usage_v1(&token, None, Some(&fallback));
        assert_eq!(call.model.as_deref(), Some("session-model"));
        assert_eq!(call.usage.total_tokens, 10);
        assert_eq!(call.usage.input_tokens, None);
    }

    #[test]
    fn v1_usage_update_frame_normalizes_cost_cumulative_and_model() {
        let update: v1::SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": 53000,
            "size": 200000,
            "cost": {"amount": 0.045, "currency": "USD"},
            "cumulativeUsage": {
                "totalTokens": 170,
                "inputTokens": 120,
                "outputTokens": 50,
                "models": [{
                    "model": "gpt-x",
                    "usage": {"totalTokens": 170, "inputTokens": 120, "outputTokens": 50}
                }]
            }
        }))
        .unwrap();
        let v1::SessionUpdate::UsageUpdate(update) = update else {
            panic!("expected usage_update");
        };
        let model: Arc<str> = Arc::from("gpt-x");
        let parsed = session_usage_v1(&update, Some(&model));
        assert_eq!(parsed.model, FieldUpdate::Set(model));
        assert_eq!(parsed.used_tokens, FieldUpdate::Set(53000));
        assert_eq!(parsed.context_size, FieldUpdate::Set(200000));
        assert_eq!(
            parsed.cost,
            FieldUpdate::Set(UsageCost {
                amount: 0.045,
                currency: "USD".into(),
            })
        );
        let FieldUpdate::Set(cumulative) = parsed.cumulative else {
            panic!("expected cumulative usage");
        };
        assert_eq!(cumulative.usage.total_tokens, 170);
        assert_eq!(cumulative.usage.input_tokens, Some(120));
        assert_eq!(cumulative.usage.output_tokens, Some(50));
        assert_eq!(cumulative.models.len(), 1);
        assert_eq!(cumulative.models[0].model.as_ref(), "gpt-x");
        assert_eq!(cumulative.models[0].usage.total_tokens, 170);
    }

    #[test]
    fn model_option_reads_the_v2_config_id_spelling() {
        let options = serde_json::json!([{
            "configId": "model",
            "name": "Model",
            "type": "select",
            "category": "model",
            "currentValue": "gpt-6-luna",
            "options": [{"value": "gpt-6-luna", "name": "6 Luna"}]
        }]);
        let option = model_option(&options).expect("model option");
        assert_eq!(option.config_id, "model");
        assert_eq!(option.current.as_deref(), Some("gpt-6-luna"));
        assert_eq!(option.models.len(), 1);
        assert_eq!(option.models[0].id.as_deref(), Some("gpt-6-luna"));
    }

    #[test]
    fn v1_usage_update_without_cost_leaves_it_unchanged() {
        let update: v1::SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": 10,
            "size": 100
        }))
        .unwrap();
        let v1::SessionUpdate::UsageUpdate(update) = update else {
            panic!("expected usage_update");
        };
        let parsed = session_usage_v1(&update, None);
        assert_eq!(parsed.cost, FieldUpdate::Unchanged);
        assert_eq!(parsed.model, FieldUpdate::Unchanged);
        assert_eq!(parsed.cumulative, FieldUpdate::Unchanged);
    }
}
