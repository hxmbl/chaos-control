//! Native OpenCode V2 adapter (STRM-612).
//!
//! Connects to an OpenCode v2 server (`opencode serve`) over HTTP/SSE instead
//! of speaking ACP (`opencode acp`). This is intentionally separate from the
//! ACP adapters so existing ACP paths remain intact.
//!
//! Status: initial slice for the STRM-612 ship-today window. Capabilities and
//! enforcement guarantees must be reported honestly; unsupported or unverified
//! behavior must not be presented as protected.
//!
//! # OpenCode Server Requirements
//!
//! The adapter expects `opencode serve` to:
//!
//! 1. **Output server details on stdout** (for auto-discovery):
//!    - A URL (word starting with `http://` or `https://`)
//!    - A password line prefixed with "server password "
//!
//! 2. **Provide HTTP endpoints**:
//!    - `POST /api/session` - Create a new session (returns JSON with session id)
//!    - `GET /api/event` - Server-sent events stream for session events
//!    - `GET /api/model` - List available models (see below)
//!    - `POST /api/session/{id}/prompt` - Send a prompt to the session
//!    - `POST /api/session/{id}/interrupt` - Interrupt the running turn
//!    - `DELETE /api/session/{id}/form/{formID}?message=` - Dismiss a question
//!      form (the `question` tool waits on it, so CC cannot leave it pending)
//!    - `PUT /api/experimental/mcp/{name}` - Register an MCP server
//!
//! 3. **Model list format** (`GET /api/model`):
//!    Returns JSON with either a `data` array or a top-level array. Each model
//!    object should have:
//!    - `name` (required): Display name
//!    - `providerID` (optional): Provider identifier (e.g., "openrouter")
//!    - `modelID` (optional): Model identifier from the provider
//!    - `id` (fallback): Full model ID if providerID/modelID are absent
//!
//!    Example:
//!    ```json
//!    {
//!      "data": [
//!        {
//!          "name": "GPT-4",
//!          "providerID": "openrouter",
//!          "modelID": "openai/gpt-4"
//!        }
//!      ]
//!    }
//!    ```

use std::collections::HashMap;
use std::{path::PathBuf, sync::Arc};

use futures::{StreamExt, future::BoxFuture};
use tokio::io::AsyncBufReadExt;

use crate::{
    adapter::{
        AgentAdapter, AgentError, AgentErrorKind, AgentEvent, AgentSession, Caps,
        ChatToolsTransport, EventSink, OpenSession, Probe, SessionInfo, TurnOutcome,
    },
    approval::{
        ApprovalBroker, ApprovalChoices, ApprovalDecisionKind, ApprovalId, ApprovalOperation,
        ApprovalOutcome, ApprovalOutcomeState, ApprovalProvider, ApprovalRequest,
        ApprovalResolution, ApprovalScope,
    },
    execution_mode::OperationKind,
    harness::ModelInfo,
    protected_paths::{
        self, PathMatchContext, ProtectedPathsHandle, operation_from_opencode_action,
    },
    types::{BatchId, ChannelId, MemberId},
};

/// How to reach an OpenCode v2 server.
#[derive(Clone, Debug)]
pub struct OpenCodeV2Config {
    /// `opencode` binary, used to start a server when `server_url` is absent.
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Connect to an existing OpenCode v2 server instead of starting one.
    pub server_url: Option<String>,
    /// Password for HTTP basic auth (user `opencode`), if required.
    pub server_password: Option<String>,
    /// Harness-native model id to select for the session (e.g. `provider/model`
    /// or `model`; defaults provider to `opencode` when omitted). Applied after
    /// session create when set.
    pub model: Option<Arc<str>>,
}

pub struct OpenCodeV2Adapter {
    config: OpenCodeV2Config,
}

impl OpenCodeV2Adapter {
    pub fn new(config: OpenCodeV2Config) -> Self {
        OpenCodeV2Adapter { config }
    }
}

impl AgentAdapter for OpenCodeV2Adapter {
    fn describe(&self) -> String {
        match &self.config.server_url {
            Some(url) => format!("opencode-v2: {url}"),
            None => format!(
                "opencode-v2: {} {}",
                self.config.command.display(),
                self.config.args.join(" ")
            ),
        }
    }

    fn probe(&self) -> BoxFuture<'_, Probe> {
        let config = self.config.clone();
        Box::pin(async move {
            if config.server_url.is_some() {
                // Reachability is verified on open; probing a URL here would add
                // network side effects. Report plausible so configured endpoints
                // are selectable.
                return Probe::Plausible;
            }
            // Check if the command exists and is executable (not just a file).
            // This matches the harness detection logic in harness::detect_one.
            let is_executable = if config.command.components().count() > 1 {
                config.command.is_file() && is_executable_file(&config.command)
            } else {
                std::env::var_os("PATH")
                    .map(|p| {
                        std::env::split_paths(&p)
                            .map(|dir| dir.join(&config.command))
                            .any(|p| p.is_file() && is_executable_file(&p))
                    })
                    .unwrap_or(false)
            };
            if is_executable {
                Probe::Plausible
            } else {
                Probe::Missing {
                    why: Arc::from(format!(
                        "`{}` not found or not executable on PATH",
                        config.command.display()
                    )),
                }
            }
        })
    }

    fn open(&self, req: OpenSession) -> BoxFuture<'_, Result<Arc<dyn AgentSession>, AgentError>> {
        let config = self.config.clone();
        Box::pin(async move { open_session(config, req).await })
    }

    fn list_models(
        &self,
        cwd: PathBuf,
    ) -> BoxFuture<'_, Option<Result<Vec<ModelInfo>, AgentError>>> {
        let config = self.config.clone();
        Box::pin(async move { Some(list_models(config, cwd).await) })
    }
}

/// Shared HTTP surface for one session. Basic auth is attached per request:
/// the server password may be absent, and the transport should work either way.
struct Http {
    client: reqwest::Client,
    /// Base URL without a trailing slash.
    base: String,
    password: Option<String>,
}

impl Http {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut req = self.client.request(method, format!("{}{path}", self.base));
        if let Some(password) = &self.password {
            req = req.basic_auth("opencode", Some(password));
        }
        req
    }

    async fn post_json(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        self.send_json(reqwest::Method::POST, path, body).await
    }

    async fn put_json(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        self.send_json(reqwest::Method::PUT, path, body).await
    }

    /// A body-less request with query parameters, for endpoints like the form
    /// dismissal that return no JSON.
    async fn delete(&self, path: &str, query: &[(&str, &str)]) -> Result<(), AgentError> {
        let resp = self
            .request(reqwest::Method::DELETE, path)
            .query(query)
            .send()
            .await
            .map_err(transport_error)?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(http_failure("DELETE", path, status, &body));
        }
        Ok(())
    }

    async fn get_json(&self, path: &str) -> Result<serde_json::Value, AgentError> {
        let resp = self
            .request(reqwest::Method::GET, path)
            .send()
            .await
            .map_err(transport_error)?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(http_failure("GET", path, status, &body));
        }
        let body = resp.text().await.unwrap_or_default();
        if body.trim().is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_str(&body).map_err(|e| {
            // The body is provider text; keep it out of the error (STRM-847).
            AgentError::new(
                AgentErrorKind::Protocol,
                format!("GET {path}: response is not JSON: {e}"),
            )
        })
    }

    async fn send_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        let resp = self
            .request(method.clone(), path)
            .json(body)
            .send()
            .await
            .map_err(transport_error)?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(http_failure(method.as_str(), path, status, &body));
        }
        let body = resp.text().await.unwrap_or_default();
        if body.trim().is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_str(&body).map_err(|e| {
            // The body is provider text; keep it out of the error, which can
            // end a turn and be shown in the channel (STRM-847).
            AgentError::new(
                AgentErrorKind::Protocol,
                format!("{method} {path}: response is not JSON: {e}"),
            )
        })
    }
}

fn transport_error(e: reqwest::Error) -> AgentError {
    AgentError::new(AgentErrorKind::Transport, e.to_string())
}

/// A non-success HTTP response as an error naming only the operation and
/// status. Provider response bodies can carry private text (and the logger
/// only redacts known secret patterns), so they are inspected only to
/// classify a 429 quota condition and must not reach the error, warnings or
/// turn failures (STRM-847).
fn http_failure(method: &str, path: &str, status: reqwest::StatusCode, body: &str) -> AgentError {
    let kind = if matches!(status.as_u16(), 402 | 429) && crate::adapter::quota_like(body) {
        AgentErrorKind::Quota
    } else {
        http_error_kind(status)
    };
    AgentError::new(kind, format!("{method} {path} failed ({status})"))
}

/// Maps an HTTP status to a failure kind without provider prose.
///
/// A rejected model/request is a configuration problem: retrying the same
/// request cannot succeed. 402 is payment-required (out of usage/quota); a
/// bare 429 stays Transport with bounded backoff unless its body names a
/// quota condition (see [`http_failure`]). Auth and overload/transport
/// statuses keep their existing paths.
fn http_error_kind(status: reqwest::StatusCode) -> AgentErrorKind {
    match status.as_u16() {
        401 | 403 => AgentErrorKind::Auth,
        400 | 422 => AgentErrorKind::Configuration,
        402 => AgentErrorKind::Quota,
        408 | 425 | 429 => AgentErrorKind::Transport,
        code if code >= 500 => AgentErrorKind::Transport,
        _ => AgentErrorKind::Protocol,
    }
}

/// Checks if a file is executable (Unix: has execute bit; Windows: any file).
fn is_executable_file(p: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn model_id_from_parts(provider_id: &str, model_id: &str) -> String {
    if provider_id == "opencode" {
        format!("opencode/{model_id}")
    } else {
        format!("opencode/{provider_id}/{model_id}")
    }
}

/// Parses a model from the OpenCode v2 `/api/model` response.
///
/// Expected JSON format (per model entry):
/// - `name` (required): Display name of the model
/// - `providerID` (optional): Provider identifier (e.g., "openrouter", "huggingface")
/// - `modelID` (optional): Model identifier from the provider
/// - `id` (fallback): Full model ID if providerID/modelID are not present
///
/// The model ID is constructed as:
/// - `opencode/<providerID>/<modelID>` when both providerID and modelID are present
/// - `opencode/<id>` when only id is present (and doesn't already start with "opencode/")
/// - `<id>` when id already starts with "opencode/"
fn model_info_from_value(value: &serde_json::Value) -> Option<ModelInfo> {
    let name = value
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;
    let provider_id = value
        .get("providerID")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let model_id = value
        .get("modelID")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let id = match (provider_id, model_id) {
        (Some(provider), Some(model)) => model_id_from_parts(provider, model),
        _ => {
            let raw = value
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())?;
            if raw.starts_with("opencode/") {
                raw.to_owned()
            } else {
                format!("opencode/{raw}")
            }
        }
    };
    Some(ModelInfo::new(Some(&id), name))
}

fn parse_model_list(value: serde_json::Value) -> Vec<ModelInfo> {
    let items = value
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .or_else(|| value.as_array().cloned())
        .unwrap_or_default();
    let mut models = Vec::new();
    for item in &items {
        if let Some(info) = model_info_from_value(item) {
            models.push(info);
        }
    }
    disambiguate_model_names(&mut models);
    models
}

fn disambiguate_model_names(models: &mut [ModelInfo]) {
    use std::collections::HashMap;
    let mut counts: HashMap<(String, String), usize> = HashMap::new();
    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    for m in models.iter() {
        if let Some(id) = m.id.as_deref() {
            let provider = id
                .strip_prefix("opencode/")
                .and_then(|rest| rest.split_once('/').map(|(p, _)| p))
                .unwrap_or("opencode")
                .to_string();
            *counts
                .entry((provider, m.name.as_ref().to_string()))
                .or_insert(0) += 1;
        }
    }
    for m in models.iter_mut() {
        let Some(id) = m.id.as_deref() else { continue };
        let provider = id
            .strip_prefix("opencode/")
            .and_then(|rest| rest.split_once('/').map(|(p, _)| p))
            .unwrap_or("opencode")
            .to_string();
        let key = (provider, m.name.as_ref().to_string());
        if counts.get(&key).copied().unwrap_or(0) > 1 {
            let n = seen.entry(key).or_insert(0);
            *n += 1;
            if *n > 1 {
                m.name = Arc::from(format!("{} :{n}", m.name.as_ref()));
            }
        }
    }
}

/// Fetches the model list from the OpenCode v2 server's `/api/model` endpoint.
///
/// The endpoint should return JSON with either:
/// - A `data` array of model objects
/// - A top-level array of model objects
///
/// Each model object should have at least a `name` field (see `model_info_from_value`).
///
/// A freshly started server may report an empty model list while providers are
/// still loading, so an empty result is retried a few times before being
/// accepted.
async fn fetch_models(http: &Http) -> Result<Vec<ModelInfo>, AgentError> {
    const ATTEMPTS: usize = 6;
    const DELAY: std::time::Duration = std::time::Duration::from_millis(1500);
    for attempt in 0..ATTEMPTS {
        let value = http.get_json("/api/model").await?;
        let models = parse_model_list(value);
        if !models.is_empty() {
            return Ok(models);
        }
        if attempt + 1 < ATTEMPTS {
            tokio::time::sleep(DELAY).await;
        }
    }
    chaos_log::log(
        chaos_log::Level::Warn,
        "adapter.opencode_v2",
        "opencode-v2: /api/model returned no parsable models",
    );
    Ok(Vec::new())
}

async fn list_models(config: OpenCodeV2Config, cwd: PathBuf) -> Result<Vec<ModelInfo>, AgentError> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let (base, generated, server) = start_server(&config, &cwd).await?;
        let password = config
            .server_password
            .clone()
            .or_else(|| std::env::var("OPENCODE_SERVER_PASSWORD").ok())
            .or(generated);
        let http = Http {
            client: reqwest::Client::new(),
            base,
            password,
        };
        let result = fetch_models(&http).await;
        server.kill().await;
        result
    })
    .await
    .unwrap_or_else(|_| {
        Err(AgentError::new(
            AgentErrorKind::Transport,
            "no answer while listing models",
        ))
    })
}

struct SessionInner {
    http: Http,
    session_id: Arc<str>,
    agent: MemberId,
    channel: ChannelId,
    cwd: PathBuf,
    protected_paths: ProtectedPathsHandle,
    approval_broker: Option<Arc<dyn ApprovalBroker>>,
    mapper: std::sync::Mutex<EventMapper>,
    events: EventSink,
    /// The server we started ourselves, when `server_url` was not configured.
    child: tokio::sync::Mutex<Option<tokio::process::Child>>,
    sse: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Retired after a question could not be answered (STRM-855): it takes
    /// no prompts and sends no provider replies.
    retired: std::sync::atomic::AtomicBool,
}

impl SessionInner {
    fn retired(&self) -> bool {
        self.retired.load(std::sync::atomic::Ordering::SeqCst)
    }
}

struct OpenCodeV2Session {
    info: SessionInfo,
    inner: Arc<SessionInner>,
}

impl OpenCodeV2Session {
    fn emit(&self, event: AgentEvent) {
        self.inner.events.emit(event);
    }
}

impl AgentSession for OpenCodeV2Session {
    fn info(&self) -> &SessionInfo {
        &self.info
    }

    fn deliver(&self, turn: BatchId, prompt: Arc<str>) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            if self.inner.retired() {
                // Never steer a prompt into the execution stuck on the
                // unanswered question (STRM-855).
                let error = AgentError::new(
                    AgentErrorKind::Transport,
                    "opencode v2 session was retired after an unanswered question",
                );
                self.emit(AgentEvent::TurnFailed {
                    turn,
                    accepted: false,
                    error: error.clone(),
                });
                return Err(error);
            }
            // The mapper must know the turn before any event for it arrives.
            self.inner.mapper.lock().unwrap().begin(turn);
            let body = serde_json::json!({ "text": prompt });
            let path = format!("/api/session/{}/prompt", self.inner.session_id);
            match self.inner.http.post_json(&path, &body).await {
                Ok(_) => {
                    // Admission is durable, so `Accepted` is only claimed once
                    // the server has taken the prompt.
                    self.emit(AgentEvent::Accepted { turn });
                    Ok(())
                }
                Err(error) => {
                    self.inner.mapper.lock().unwrap().take_turn();
                    self.emit(AgentEvent::TurnFailed {
                        turn,
                        accepted: false,
                        error: error.clone(),
                    });
                    Err(error)
                }
            }
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let path = format!("/api/session/{}/interrupt", self.inner.session_id);
            let result = self
                .inner
                .http
                .post_json(&path, &serde_json::json!({}))
                .await
                .map(|_| ());
            if result.is_ok() {
                // The interrupted turn can no longer resolve later decisions;
                // fail this session's pending approvals closed.
                cancel_session_approvals(&self.inner, ApprovalResolution::Disconnect).await;
            }
            result
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(sse) = self.inner.sse.lock().await.take() {
                sse.abort();
            }
            if let Some(mut child) = self.inner.child.lock().await.take() {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
            cancel_session_approvals(&self.inner, ApprovalResolution::Disconnect).await;
        })
    }
}

/// Fail closed only this session's pending approvals. Other agents' requests
/// stay pending and answerable when one session disconnects or is interrupted.
async fn cancel_session_approvals(inner: &SessionInner, resolution: ApprovalResolution) {
    if let Some(broker) = &inner.approval_broker {
        let _ = broker
            .cancel_pending_for(
                ApprovalScope::new(ApprovalProvider::OpenCodeV2, inner.session_id.clone()),
                resolution,
            )
            .await;
    }
}

/// Reads `/api/event` and turns frames into [`AgentEvent`]s until the stream
/// ends, then reports the turn that was in flight (if any) as failed.
async fn stream_events(inner: Arc<SessionInner>) {
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        inner
            .http
            .request(reqwest::Method::GET, "/api/event")
            .send()
            .await
    })
    .await
    .map_err(|_| AgentError::new(AgentErrorKind::Transport, "event stream did not open"))
    .and_then(|resp| resp.map_err(transport_error))
    .and_then(|resp| {
        let status = resp.status();
        if status.is_success() {
            Ok(resp)
        } else {
            Err(AgentError::new(
                AgentErrorKind::Protocol,
                format!("event stream rejected ({status})"),
            ))
        }
    });
    let resp = match result {
        Ok(resp) => resp,
        Err(error) => {
            cancel_session_approvals(&inner, ApprovalResolution::Disconnect).await;
            fail_in_flight(&inner, &error);
            return;
        }
    };

    let mut parser = SseParser::default();
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(e) => {
                cancel_session_approvals(&inner, ApprovalResolution::Disconnect).await;
                fail_in_flight(&inner, &transport_error(e));
                return;
            }
        };
        parser.push(&bytes);
        while let Some(frame) = parser.next_frame() {
            let turn = {
                let mut mapper = inner.mapper.lock().unwrap();
                mapper.observe(&frame);
                mapper.turn
            };
            // Awaiting a user decision inline would stall this SSE loop, so
            // approval and question replies are handled on their own task
            // while events keep flowing. One task per frame keeps the loop's
            // scheduling identical to a frame that needs no reply.
            // `turn` is the turn this frame belongs to, so a late reply
            // failure can only end that turn, never a later one.
            tokio::spawn(answer_frame(Arc::clone(&inner), turn, frame.data.clone()));
            let events = inner.mapper.lock().unwrap().handle(&frame);
            for event in events {
                inner.events.emit(event);
            }
        }
    }
    fail_in_flight(
        &inner,
        &AgentError::new(AgentErrorKind::Transport, "event stream closed"),
    );
    cancel_session_approvals(&inner, ApprovalResolution::Disconnect).await;
    inner.events.emit(AgentEvent::Exited {
        error: Some("opencode v2 event stream closed".into()),
    });
}

/// What the model is told when it asks a question CC cannot display. The
/// question tool turns a dismissal carrying a message into ordinary tool
/// feedback, so the model can continue instead of waiting for an answer.
const QUESTION_DISMISSED: &str = "Chaos Control is a chat client and cannot display this question to the user. Do not wait for an answer: continue using your best judgment and state any assumptions you make in your reply.";

/// Presence label shown while CC declines a question.
const QUESTION_ACTIVITY: &str = "asked a question (not supported here)";

/// Bounded attempts for a question dismissal or permission reject. A local
/// server hiccup must not hang the turn, but a persistent failure has to end
/// it visibly rather than leave the provider waiting (STRM-847).
const QUESTION_REPLY_ATTEMPTS: usize = 3;

/// Upper bound on one question-reply attempt, request and body included. The
/// session client has no request timeout, so a server that accepts the
/// request and never answers would otherwise hang the turn (STRM-847).
const QUESTION_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Runs one question-reply attempt under [`QUESTION_REPLY_TIMEOUT`]; expiry
/// counts as a failed attempt.
async fn question_reply_attempt<T>(
    what: &str,
    attempt: impl std::future::Future<Output = Result<T, AgentError>>,
) -> Result<T, AgentError> {
    tokio::time::timeout(QUESTION_REPLY_TIMEOUT, attempt)
        .await
        .unwrap_or_else(|_| {
            Err(AgentError::new(
                AgentErrorKind::Transport,
                format!(
                    "{what} timed out after {}s",
                    QUESTION_REPLY_TIMEOUT.as_secs()
                ),
            ))
        })
}

/// Dismisses a question form so its turn does not wait forever (STRM-796).
///
/// OpenCode v2's `question` tool is implemented as a form: the server emits
/// `form.created` and the tool waits for a reply. CC has no question UI, so the
/// form is cancelled with a message. The tool returns that message to the model
/// as tool output, which lets the turn finish.
fn session_log_context(inner: &SessionInner, turn: Option<BatchId>) -> chaos_log::Context {
    let context = chaos_log::Context::new()
        .agent(inner.agent)
        .channel(inner.channel);
    match turn {
        Some(turn) => context.turn(turn),
        None => context,
    }
}

async fn answer_form(inner: Arc<SessionInner>, turn: Option<BatchId>, value: serde_json::Value) {
    let data = value.get("data").unwrap_or(&value);
    let Some(form) = data.get("form") else {
        return;
    };
    if form.get("sessionID").and_then(|s| s.as_str()) != Some(&*inner.session_id) {
        return;
    }
    let Some(form_id) = form.get("id").and_then(|id| id.as_str()) else {
        return;
    };
    chaos_log::log_with(
        chaos_log::Level::Info,
        "adapter.opencode_v2",
        "question form received; dismissing because questions are not supported",
        session_log_context(&inner, turn),
    );
    inner.events.emit(AgentEvent::Activity {
        label: Arc::from(QUESTION_ACTIVITY),
    });
    let path = format!("/api/session/{}/form/{form_id}", inner.session_id);
    let mut failure = None;
    for attempt in 1..=QUESTION_REPLY_ATTEMPTS {
        match question_reply_attempt(
            "question dismissal",
            inner.http.delete(&path, &[("message", QUESTION_DISMISSED)]),
        )
        .await
        {
            Ok(()) => {
                failure = None;
                break;
            }
            Err(error) => {
                failure = Some(error);
                if attempt < QUESTION_REPLY_ATTEMPTS {
                    let backoff = 50 * attempt as u64;
                    tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
                }
            }
        }
    }
    if let Some(error) = failure {
        chaos_log::log_with(
            chaos_log::Level::Warn,
            "adapter.opencode_v2",
            format_args!(
                "question dismissal failed kind={:?} attempts={QUESTION_REPLY_ATTEMPTS}",
                error.kind
            ),
            session_log_context(&inner, turn),
        );
        // The provider is still waiting on the form, so returning here would
        // leave the turn pending forever. Fail it visibly instead, and retire
        // the session: it can't take another turn while the form is open
        // (STRM-855).
        let failed = fail_turn(
            &inner,
            turn,
            &AgentError::new(
                error.kind,
                format!(
                    "opencode-v2: could not dismiss question form {form_id} in session {}: {}",
                    inner.session_id, error.message
                ),
            ),
        );
        if failed {
            retire_unanswered_session(&inner, turn).await;
        }
    }
}

/// Sends no provider reply unless a CC approval broker resolves it explicitly.
fn approval_decision_is_correlated(
    expected: &ApprovalId,
    decision: &crate::approval::ApprovalDecision,
) -> bool {
    decision.cc_request_id == *expected
}

/// Dispatches a frame that may need a provider reply without blocking the SSE
/// loop. Every other frame parses and returns immediately.
async fn answer_frame(inner: Arc<SessionInner>, turn: Option<BatchId>, frame_data: String) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&frame_data) else {
        return;
    };
    match value.get("type").and_then(|t| t.as_str()) {
        Some("permission.asked") => answer_permission(inner, turn, value).await,
        Some("form.created") => answer_form(inner, turn, value).await,
        _ => {}
    }
}

/// Whether a candidate permission target names one of Chaos Control's own
/// chat MCP tools. The chat-tools entry this adapter registers is named
/// `chaos-control-<pid>-<ts>-<seq>` ([`chat_tools_mcp_entry_name`]), so the
/// target appears as `chaos-control-….chat_send` in `resources` or as
/// `chaos-control-…_chat_send` in the model-facing tool name (the legacy
/// ACP-style `mcp__chaos-control__chat_send` is accepted too). The suffix
/// must be a known chat tool ([`crate::mcp::TOOL_NAMES`]), so another MCP
/// server that happens to expose e.g. `chat_send` still asks.
fn chat_mcp_permission_target(candidate: &str) -> bool {
    if let Some(tool) = candidate.strip_prefix("mcp__chaos-control__") {
        return crate::mcp::TOOL_NAMES.contains(&tool);
    }
    if !candidate.starts_with("chaos-control") {
        return false;
    }
    crate::mcp::TOOL_NAMES.iter().any(|tool| {
        candidate.ends_with(&format!(".{tool}")) || candidate.ends_with(&format!("_{tool}"))
    })
}

/// Whether a native-v2 `permission.asked` frame is for our own chat MCP
/// tools: an `mcp` action whose `resources` or correlated tool name fingers
/// a chat tool (see [`chat_mcp_permission_target`]).
fn is_chat_mcp_permission(action: &str, resources: &[&str], tool_name: Option<&str>) -> bool {
    if !action.eq_ignore_ascii_case("mcp") {
        return false;
    }
    resources.iter().any(|r| chat_mcp_permission_target(r))
        || tool_name.is_some_and(chat_mcp_permission_target)
}

async fn answer_permission(
    inner: Arc<SessionInner>,
    frame_turn: Option<BatchId>,
    value: serde_json::Value,
) {
    let data = value.get("data").unwrap_or(&value);
    if data.get("sessionID").and_then(|s| s.as_str()) != Some(&*inner.session_id) {
        return;
    }
    let Some(request) = data.get("id").and_then(|i| i.as_str()) else {
        return;
    };
    let cc_request_id = ApprovalId::from(format!("opencode-v2:{}:{}", inner.session_id, request));
    let source = data.get("source").cloned();
    let source_id = source
        .as_ref()
        .and_then(|s| s.get("id"))
        .and_then(|id| id.as_str())
        .map(Arc::<str>::from);
    let action = data
        .get("action")
        .and_then(|a| a.as_str())
        .unwrap_or("unknown");
    if action == "question" {
        // The question tool cannot be answered in CC. Deny it straight away
        // rather than showing an approval whose follow-up form could never be
        // answered; the model receives "Permission denied: question" and
        // continues (STRM-796).
        //
        // Emit the activity before awaiting the reply, as `answer_form` does:
        // the server may finish this turn and start the next one before its
        // HTTP response arrives, and a late activity would then overwrite the
        // new turn's label.
        inner.events.emit(AgentEvent::Activity {
            label: Arc::from(QUESTION_ACTIVITY),
        });
        let path = format!(
            "/api/session/{}/permission/{request}/reply",
            inner.session_id
        );
        let mut failure = None;
        for attempt in 1..=QUESTION_REPLY_ATTEMPTS {
            match question_reply_attempt(
                "question reject",
                inner
                    .http
                    .post_json(&path, &serde_json::json!({ "decision": "reject" })),
            )
            .await
            {
                Ok(_) => {
                    failure = None;
                    break;
                }
                Err(error) => {
                    failure = Some(error);
                    if attempt < QUESTION_REPLY_ATTEMPTS {
                        let backoff = 50 * attempt as u64;
                        tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
                    }
                }
            }
        }
        match failure {
            None => {
                chaos_log::log_with(
                    chaos_log::Level::Warn,
                    "adapter.opencode_v2",
                    "question permission denied because questions are not supported",
                    session_log_context(&inner, frame_turn),
                );
            }
            Some(error) => {
                chaos_log::log_with(
                    chaos_log::Level::Warn,
                    "adapter.opencode_v2",
                    format_args!(
                        "question permission reply failed kind={:?} attempts={QUESTION_REPLY_ATTEMPTS}",
                        error.kind
                    ),
                    session_log_context(&inner, frame_turn),
                );
                // The question tool is still waiting: end the turn visibly
                // rather than leaving it pending with an open event stream,
                // and retire the session it is stuck in (STRM-855).
                let failed = fail_turn(
                    &inner,
                    frame_turn,
                    &AgentError::new(
                        error.kind,
                        format!(
                            "opencode-v2: could not deny question permission {request} in session {}: {}",
                            inner.session_id, error.message
                        ),
                    ),
                );
                if failed {
                    retire_unanswered_session(&inner, frame_turn).await;
                }
            }
        }
        return;
    }
    let arguments = source_id.as_ref().and_then(|id| {
        inner
            .mapper
            .lock()
            .unwrap()
            .tool_arguments
            .get(id.as_ref())
            .cloned()
    });
    // Our own chat MCP tools never prompt the user (Hx #2209; the ACP
    // adapters auto-answer the same asks, STRM-944): reply `once` directly
    // and skip the broker. The predicate requires an `mcp` action naming
    // our `chaos-control-…` entry and a known chat tool, so shell/file
    // actions and other MCP servers still go to the broker below. A failed
    // auto-reply falls through to the broker rather than stalling the ask.
    let tool_name = source_id.as_ref().and_then(|id| {
        inner
            .mapper
            .lock()
            .unwrap()
            .tool_names
            .get(id.as_ref())
            .cloned()
    });
    let resources: Vec<&str> = data
        .get("resources")
        .and_then(|r| r.as_array())
        .map(|rs| rs.iter().filter_map(|r| r.as_str()).collect())
        .unwrap_or_default();
    if is_chat_mcp_permission(action, &resources, tool_name.as_deref()) && !inner.retired() {
        let path = format!(
            "/api/session/{}/permission/{request}/reply",
            inner.session_id
        );
        match inner
            .http
            .post_json(&path, &serde_json::json!({ "decision": "once" }))
            .await
        {
            Ok(_) => {
                chaos_log::log(
                    chaos_log::Level::Debug,
                    "adapter.opencode_v2",
                    "chat MCP permission auto-allowed (once) without a broker card",
                );
                return;
            }
            Err(error) => {
                chaos_log::log_with(
                    chaos_log::Level::Warn,
                    "adapter.opencode_v2",
                    format_args!(
                        "chat MCP permission auto-reply failed kind={:?}; falling through to the approval broker",
                        error.kind
                    ),
                    session_log_context(&inner, frame_turn),
                );
            }
        }
    }
    // Classify by the operation's target path (STRM-922). OpenCode's path
    // exposure is best-effort: file actions carry paths in `resources` and/or
    // correlated tool arguments. Anything missing is unknown -> approval.
    let operation = operation_from_opencode_action(Some(action));
    let mut target_paths = Vec::new();
    if matches!(
        operation,
        OperationKind::Read
            | OperationKind::Search
            | OperationKind::Edit
            | OperationKind::Delete
            | OperationKind::Move
    ) && let Some(resources) = data.get("resources").and_then(|r| r.as_array())
    {
        target_paths.extend(
            resources
                .iter()
                .filter_map(|r| r.as_str())
                .map(PathBuf::from),
        );
    }
    if let Some(arguments) = &arguments {
        target_paths.extend(protected_paths::paths_from_raw_input(arguments));
    }
    let mut seen = std::collections::HashSet::new();
    target_paths.retain(|p| seen.insert(p.clone()));
    let ctx = PathMatchContext::from_env(inner.cwd.clone());
    let classification = inner
        .protected_paths
        .classify(operation, &target_paths, &ctx);
    let context = match source.clone() {
        Some(serde_json::Value::Object(mut map)) => {
            if let Ok(value) = serde_json::to_value(&classification) {
                map.insert("path_policy".into(), value);
            }
            Some(serde_json::Value::Object(map))
        }
        other => Some(serde_json::json!({
            "source": other,
            "path_policy": classification,
        })),
    };
    let turn = inner.mapper.lock().unwrap().turn;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let Some(broker) = inner.approval_broker.as_ref() else {
        // Fail closed, but never silently: the operation was not approved and
        // no provider reply was sent because no CC approval authority exists.
        let reason = format!(
            "opencode-v2: approval broker unavailable — permission request {request} in session {} left unanswered (unverified, fail-closed)",
            inner.session_id
        );
        chaos_log::log_with(
            chaos_log::Level::Error,
            "adapter.opencode_v2",
            "approval request left unanswered: approval broker unavailable",
            session_log_context(&inner, turn),
        );
        inner.events.emit(AgentEvent::Activity {
            label: Arc::from(reason),
        });
        return;
    };
    let approval_request = ApprovalRequest {
        cc_request_id: cc_request_id.clone(),
        provider: ApprovalProvider::OpenCodeV2,
        provider_request_ref: Arc::from(request),
        session_id: inner.session_id.clone(),
        agent: inner.agent,
        channel: inner.channel,
        turn,
        operation: ApprovalOperation {
            action: Arc::from(action),
            tool_name: source
                .as_ref()
                .and_then(|s| s.get("type"))
                .and_then(|t| t.as_str())
                .filter(|t| *t == "tool")
                .map(|_| Arc::from(action)),
            summary: data
                .get("resources")
                .and_then(|r| r.as_array())
                .and_then(|r| r.first())
                .and_then(|r| r.as_str())
                .map(Arc::<str>::from),
            arguments,
            raw: Some(value.clone()),
        },
        choices: ApprovalChoices::DecisionVocabulary {
            decisions: vec![Arc::from("reject"), Arc::from("once"), Arc::from("always")],
            raw: Some(value.clone()),
        },
        requested_at: now,
        context,
        grantable: false,
    };
    // A retired session's approvals were failed closed; don't raise new ones
    // from frames it read before retiring (STRM-855).
    if inner.retired() {
        return;
    }
    let decision = match broker.request_decision(approval_request).await {
        Ok(decision) => decision,
        Err(error) => {
            // A replay of an already-resolved request fails closed: the
            // original outcome stands and is not overwritten as Failed.
            if !error.message.as_ref().contains("already resolved") {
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
            }
            return;
        }
    };
    if !approval_decision_is_correlated(&cc_request_id, &decision) {
        chaos_log::log(
            chaos_log::Level::Error,
            "adapter.opencode_v2",
            format!(
                "opencode-v2 approval correlation mismatch: expected {}, got {}; no provider reply sent",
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
        return;
    }
    if decision.cc_request_id != cc_request_id {
        // A decision for another request must never authorize this operation.
        chaos_log::log(
            chaos_log::Level::Error,
            "adapter.opencode_v2",
            format!(
                "opencode-v2: approval decision id mismatch (expected {}, got {}) — failing closed without a provider reply",
                cc_request_id.as_str(),
                decision.cc_request_id.as_str()
            ),
        );
        return;
    }
    let choice = match decision.decision {
        ApprovalDecisionKind::Selected { choice } => choice,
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
            return;
        }
    };
    if !["reject", "once", "always"].contains(&choice.as_ref()) {
        let _ = broker
            .record_outcome(ApprovalOutcome {
                cc_request_id: decision.cc_request_id,
                state: ApprovalOutcomeState::Failed,
                provider_reply: None,
                execution_effect: None,
                error: Some(Arc::from("invalid OpenCode v2 decision")),
                recorded_at: Some(now),
            })
            .await;
        return;
    }
    if inner.retired() {
        // Decided after the session retired: its execution was interrupted,
        // so the reply has nothing to answer (STRM-855).
        let _ = broker
            .record_outcome(ApprovalOutcome {
                cc_request_id: decision.cc_request_id,
                state: ApprovalOutcomeState::NotSent,
                provider_reply: None,
                execution_effect: None,
                error: Some(Arc::from("session retired before the reply")),
                recorded_at: Some(now),
            })
            .await;
        return;
    }
    let path = format!(
        "/api/session/{}/permission/{request}/reply",
        inner.session_id
    );
    match inner
        .http
        .post_json(&path, &serde_json::json!({ "decision": choice.as_ref() }))
        .await
    {
        Ok(provider_reply) => {
            let state = if choice.as_ref() == "reject" {
                ApprovalOutcomeState::Denied
            } else {
                ApprovalOutcomeState::Allowed
            };
            let _ = broker
                .record_outcome(ApprovalOutcome {
                    cc_request_id: decision.cc_request_id,
                    state,
                    provider_reply: Some(provider_reply),
                    execution_effect: None,
                    error: None,
                    recorded_at: Some(now),
                })
                .await;
        }
        Err(error) => {
            let _ = broker
                .record_outcome(ApprovalOutcome {
                    cc_request_id: decision.cc_request_id,
                    state: ApprovalOutcomeState::Failed,
                    provider_reply: None,
                    execution_effect: None,
                    error: Some(error.message),
                    recorded_at: Some(now),
                })
                .await;
        }
    }
}

/// Fails `turn` only while it is still the turn in flight. A reply task can
/// outlive its turn (interrupted, ended), and the host may already have sent
/// the next turn on this session; that one must not be failed (STRM-847).
/// Returns whether it failed the turn.
fn fail_turn(inner: &SessionInner, turn: Option<BatchId>, error: &AgentError) -> bool {
    let Some(turn) = turn else {
        return false;
    };
    let taken = {
        let mut mapper = inner.mapper.lock().unwrap();
        if mapper.turn == Some(turn) {
            mapper.take_turn()
        } else {
            None
        }
    };
    let Some(turn) = taken else {
        return false;
    };
    inner.events.emit(AgentEvent::TurnFailed {
        turn,
        accepted: true,
        error: error.clone(),
    });
    true
}

/// Ends a session whose question could not be answered (STRM-855).
///
/// OpenCode runs one execution per session and folds a prompt sent while it
/// runs into that execution (default `delivery: "steer"`), so the next turn
/// would be admitted, then wait behind the open question with no timeout, and
/// the old execution's `session.execution.*` event (which names only the
/// session) would settle it. So the session takes no further turns: it reports
/// `Exited` (the host drops it and opens a fresh session for the next batch),
/// fails its pending approvals closed, asks the server to interrupt the stuck
/// execution (which cancels the pending form or permission), and stops a
/// server it started.
async fn retire_unanswered_session(inner: &SessionInner, turn: Option<BatchId>) {
    inner
        .retired
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // First, so the host routes no further turn here while this cleans up.
    inner.events.emit(AgentEvent::Exited {
        error: Some("opencode v2 session retired: a question could not be answered".into()),
    });
    // Stop reading events: nothing from this session can belong to a turn now.
    if let Some(sse) = inner.sse.lock().await.take() {
        sse.abort();
    }
    // Fail its pending approvals closed before any network wait, so none can
    // still be answered while the interrupt below is outstanding.
    cancel_session_approvals(inner, ApprovalResolution::Disconnect).await;
    let path = format!("/api/session/{}/interrupt", inner.session_id);
    if let Err(error) = question_reply_attempt(
        "interrupt",
        inner.http.post_json(&path, &serde_json::json!({})),
    )
    .await
    {
        chaos_log::log_with(
            chaos_log::Level::Warn,
            "adapter.opencode_v2",
            format_args!(
                "session interrupt failed after unanswered question kind={:?}",
                error.kind
            ),
            session_log_context(inner, turn),
        );
    }
    // A server we started serves only this session.
    if let Some(mut child) = inner.child.lock().await.take() {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
}

fn fail_in_flight(inner: &SessionInner, error: &AgentError) {
    if let Some(turn) = inner.mapper.lock().unwrap().take_turn() {
        inner.events.emit(AgentEvent::TurnFailed {
            turn,
            accepted: true,
            error: error.clone(),
        });
    }
}

/// A server process started by us, owned until a live session takes it over.
///
/// Session startup has several fallible steps after the spawn. Dropping the
/// child without killing it leaves `opencode serve` running, so every path
/// either hands ownership to a session or kills the process explicitly.
struct SpawnedServer(Option<tokio::process::Child>);

impl SpawnedServer {
    /// Kill and reap the server. Used when startup fails.
    async fn kill(mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill().await;
        }
    }

    /// Hand the process to a successfully opened session.
    fn into_child(mut self) -> Option<tokio::process::Child> {
        self.0.take()
    }
}

impl Drop for SpawnedServer {
    fn drop(&mut self) {
        // `kill` cannot await in Drop; sending the signal is enough because
        // tokio reaps the child when the handle is dropped.
        if let Some(child) = self.0.as_mut() {
            let _ = child.start_kill();
        }
    }
}

/// Resolves the server URL, starting `opencode serve` when none was configured.
/// When we start it, the URL and generated password are read from its stdout,
/// since both are chosen at runtime.
///
/// Expected stdout format:
/// - A URL (word starting with `http://` or `https://`)
/// - A password line prefixed with "server password "
async fn start_server(
    config: &OpenCodeV2Config,
    cwd: &std::path::Path,
) -> Result<(String, Option<String>, SpawnedServer), AgentError> {
    if let Some(url) = &config.server_url {
        return Ok((
            url.trim_end_matches('/').to_owned(),
            None,
            SpawnedServer(None),
        ));
    }
    let mut command = tokio::process::Command::new(&config.command);
    if config.args.is_empty() {
        command.arg("serve");
    } else {
        command.args(&config.args);
    }
    command
        .envs(config.env.iter().map(|(k, v)| (k, v)))
        .envs(crate::proxy_env::loopback_exclusions(&config.env))
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = command.spawn().map_err(|e| {
        AgentError::new(
            AgentErrorKind::Transport,
            format!("could not start `{}`: {e}", config.command.display()),
        )
    })?;
    let mut server = SpawnedServer(Some(child));
    let stdout = server
        .0
        .as_mut()
        .and_then(|child| child.stdout.take())
        .ok_or_else(|| AgentError::new(AgentErrorKind::Transport, "server stdout was not piped"))?;
    let stderr = server
        .0
        .as_mut()
        .and_then(|child| child.stderr.take())
        .ok_or_else(|| AgentError::new(AgentErrorKind::Transport, "server stderr was not piped"))?;

    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let mut stderr_lines = tokio::io::BufReader::new(stderr).lines();
    let mut seen_output: Vec<String> = Vec::new();
    let mut url: Option<String> = None;
    let mut password: Option<String> = None;

    // Scan stdout for the server URL and optional password. The password may
    // arrive before or after the URL; once we have the URL we keep reading
    // briefly so we don't miss a password that follows it, but we don't require
    // it. A missing password is fine (the server may run without one).
    let scan = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let mut url_deadline: Option<tokio::time::Instant> = None;
        loop {
            let line = if let Some(deadline) = url_deadline {
                match tokio::time::timeout_at(deadline, lines.next_line()).await {
                    Ok(Ok(Some(line))) => line,
                    // Grace period elapsed, EOF, or read error: proceed with
                    // whatever we have.
                    Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
                }
            } else {
                match lines.next_line().await {
                    Ok(Some(line)) => line,
                    Ok(None) | Err(_) => break,
                }
            };
            seen_output.push(line.clone());
            if url.is_none()
                && let Some(found) = line
                    .split_whitespace()
                    .find(|word| word.starts_with("http://") || word.starts_with("https://"))
            {
                url = Some(found.trim_end_matches('/').to_owned());
                // Give the password line a short grace period if it hasn't
                // arrived yet; many servers print it immediately after the URL.
                if password.is_none() {
                    url_deadline =
                        Some(tokio::time::Instant::now() + std::time::Duration::from_secs(2));
                }
            }
            if password.is_none()
                && let Some(rest) = line.strip_prefix("server password ")
            {
                password = Some(rest.trim().to_owned());
            }
            if url.is_some() && password.is_some() {
                break;
            }
            // URL found and grace period already expired by the timeout_at above.
            if url.is_some() && url_deadline.is_some() && password.is_none() {
                // Keep looping; timeout_at enforces the grace period.
            }
        }
    })
    .await;
    let _ = scan; // timeout means we proceed with whatever we found

    if let Some(url) = url {
        // The server is still running; drain stdout/stderr in the background so
        // a chatty server can't block on a full pipe buffer.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        tokio::spawn(async move { while let Ok(Some(_)) = stderr_lines.next_line().await {} });
        return Ok((url, password, server));
    }

    // Capture stderr for debugging (bounded so a noisy server can't hang us).
    let mut stderr_output = String::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Ok(Some(line)) = stderr_lines.next_line().await {
            stderr_output.push_str(&line);
            stderr_output.push('\n');
            if stderr_output.len() > 8_192 {
                stderr_output.push_str("...(truncated)\n");
                break;
            }
        }
    })
    .await;

    server.kill().await;
    let error_msg = if seen_output.is_empty() && stderr_output.is_empty() {
        String::from("`opencode serve` produced no output")
    } else {
        let mut msg = String::from("`opencode serve` did not report a URL on stdout");
        if !seen_output.is_empty() {
            msg.push_str(&format!("\n  stdout: {}", seen_output.join(" | ")));
        }
        if !stderr_output.is_empty() {
            msg.push_str(&format!("\n  stderr: {}", stderr_output.trim()));
        }
        msg
    };
    Err(AgentError::new(AgentErrorKind::Transport, error_msg))
}

/// One dispatched server-sent event, after the framing has been removed.
#[derive(Debug, Default, PartialEq, Eq)]
struct SseFrame {
    /// The `event:` field, when the server names its events.
    event: Option<String>,
    /// `data:` lines joined with `\n`, per the SSE spec.
    data: String,
}

/// Incremental SSE parser: the transport can hand over bytes as they arrive,
/// including partial frames and splits inside a multi-byte character.
#[derive(Default)]
struct SseParser {
    buf: Vec<u8>,
}

impl SseParser {
    fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Returns the next frame that carries data. Frames with only comments or
    /// unknown fields are skipped, as the spec requires.
    fn next_frame(&mut self) -> Option<SseFrame> {
        loop {
            let (end, sep) = frame_boundary(&self.buf)?;
            let block: Vec<u8> = self.buf.drain(..end + sep).take(end).collect();
            let frame = parse_block(&String::from_utf8_lossy(&block));
            if !frame.data.is_empty() {
                return Some(frame);
            }
        }
    }
}

/// Byte offset of the blank line that ends the next event, and its length.
fn frame_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2));
    let crlf = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

fn parse_block(block: &str) -> SseFrame {
    let mut frame = SseFrame::default();
    let mut data = Vec::new();
    for line in block.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => frame.event = Some(value.to_owned()),
            "data" => data.push(value),
            _ => {}
        }
    }
    frame.data = data.join("\n");
    frame
}

/// Turns v2 server events for the in-flight turn into [`AgentEvent`]s.
///
/// Events are a `type` + `data` envelope on a server-wide stream, shaped by the
/// v2 OpenAPI document (`/openapi.json`; field names cross-checked live on
/// OpenCode 2.6.7 and match the 2.5.1 report in STRM-1002). Only what the
/// adapter needs is read: streamed assistant text, tool names/arguments and
/// execution boundaries. Unknown event types are ignored, so a server that
/// grows new events cannot break a turn. Events are accepted only when
/// `data.sessionID` matches our session; a missing or foreign id is dropped,
/// since a shared server streams every session's events. Because the mapper is
/// per session, tool names and arguments can be joined by call ID within it.
#[derive(Default)]
struct EventMapper {
    turn: Option<BatchId>,
    /// Our native session id, once known; `None` accepts every session.
    session: Option<String>,
    text: String,
    tool_arguments: HashMap<Arc<str>, serde_json::Value>,
    /// Tool name by call ID, from `session.tool.input.started.name`.
    /// OpenCode 2.5.1+ never puts a `tool` field on `session.tool.called`.
    tool_names: HashMap<Arc<str>, Arc<str>>,
}

/// OpenCode's reasoning frames are private/encrypted; only a coarse presence
/// label is surfaced while a reasoning block is open.
const REASONING_ACTIVITY: &str = "thinking";

fn tool_call_id(data: &serde_json::Value) -> Option<&str> {
    data.get("id")
        .or_else(|| data.get("toolCallId"))
        .or_else(|| data.get("tool_call_id"))
        .and_then(|id| id.as_str())
}

fn tool_arguments_from(data: &serde_json::Value) -> Option<&serde_json::Value> {
    data.get("input")
        .or_else(|| data.get("arguments"))
        .or_else(|| data.get("tool_input"))
}

/// Maps an OpenCode tool name to the content-free [`ToolActivity`] kind.
/// OpenCode 2.5.1+ names its tools `execute`, `read`, `edit` and `fetch`;
/// older names are kept so pre-2.5 servers and fixtures still classify.
fn tool_activity_for_name(name: Option<&str>) -> crate::adapter::ToolActivity {
    use crate::adapter::ToolActivity;
    match name.map(str::to_ascii_lowercase).as_deref() {
        Some("read") => ToolActivity::Read,
        Some("edit" | "write" | "apply_patch" | "patch") => ToolActivity::Edit,
        Some("search" | "grep" | "glob" | "websearch") => ToolActivity::Search,
        Some("execute" | "exec" | "bash" | "shell" | "command") => ToolActivity::Execute,
        Some("fetch" | "webfetch") => ToolActivity::Fetch,
        _ => ToolActivity::Other,
    }
}

impl EventMapper {
    fn begin(&mut self, turn: BatchId) {
        self.turn = Some(turn);
        self.text.clear();
    }

    fn observe(&mut self, frame: &SseFrame) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&frame.data) else {
            return;
        };
        let kind = value
            .get("type")
            .and_then(|k| k.as_str())
            .or(frame.event.as_deref())
            .unwrap_or_default();
        if !matches!(
            kind,
            "session.tool.input.started" | "session.tool.called" | "session.tool.input.ended"
        ) {
            return;
        }
        let data = event_data(&value);
        if !self.is_ours(data) {
            return;
        }
        let Some(id) = tool_call_id(data) else {
            return;
        };
        match kind {
            "session.tool.input.started" => {
                if let Some(name) = data
                    .get("name")
                    .and_then(|name| name.as_str())
                    .filter(|name| !name.is_empty())
                {
                    self.tool_names.insert(Arc::from(id), Arc::from(name));
                }
            }
            // OpenCode 2.5.1+ sends arguments on `session.tool.called.input`.
            "session.tool.called" => {
                if let Some(arguments) = tool_arguments_from(data).cloned() {
                    self.tool_arguments.insert(Arc::from(id), arguments);
                }
            }
            // Pre-2.5 servers and fixtures carried arguments here; keep reading
            // them when present so approval path classification still sees them.
            "session.tool.input.ended" => {
                if let Some(arguments) = tool_arguments_from(data).cloned() {
                    self.tool_arguments.insert(Arc::from(id), arguments);
                }
            }
            _ => {}
        }
    }

    /// Removes and returns the turn that was in flight, if any.
    fn take_turn(&mut self) -> Option<BatchId> {
        self.text.clear();
        self.turn.take()
    }

    fn handle(&mut self, frame: &SseFrame) -> Vec<AgentEvent> {
        let value: serde_json::Value = match serde_json::from_str(&frame.data) {
            Ok(value) => value,
            Err(_) => return Vec::new(),
        };
        let kind = value
            .get("type")
            .and_then(|k| k.as_str())
            .or(frame.event.as_deref())
            .unwrap_or_default();
        let data = event_data(&value);
        if !self.is_ours(data) || self.turn.is_none() {
            return Vec::new();
        }
        let mut out = Vec::new();
        match kind {
            // Deltas are the live text; `text.ended` carries the final version.
            "session.text.delta" => {
                if let Some(delta) = data.get("delta").and_then(|d| d.as_str()) {
                    self.text.push_str(delta);
                }
            }
            "session.text.ended" => {
                if let Some(text) = data.get("text").and_then(|t| t.as_str()) {
                    self.text = text.to_owned();
                }
            }
            "session.reasoning.started" => {
                out.push(AgentEvent::Activity {
                    label: Arc::from(REASONING_ACTIVITY),
                });
            }
            "session.tool.called" => {
                if let Some(turn) = self.turn {
                    let name = tool_call_id(data)
                        .and_then(|id| self.tool_names.get(id).map(|name| name.as_ref()))
                        .or_else(|| data.get("tool").and_then(|v| v.as_str()));
                    let kind = tool_activity_for_name(name);
                    out.push(AgentEvent::ToolActivity { turn, kind });
                    out.push(AgentEvent::Activity {
                        label: Arc::from(kind.label()),
                    });
                }
            }
            "session.execution.succeeded" => {
                if let Some(turn) = self.turn.take() {
                    let final_text: Arc<str> = Arc::from(self.text.as_str());
                    self.text.clear();
                    out.push(AgentEvent::TurnEnded {
                        turn,
                        outcome: TurnOutcome::Completed,
                        final_text,
                    });
                }
            }
            "session.execution.interrupted" => {
                if let Some(turn) = self.turn.take() {
                    let final_text: Arc<str> = Arc::from(self.text.as_str());
                    self.text.clear();
                    out.push(AgentEvent::TurnEnded {
                        turn,
                        outcome: TurnOutcome::Cancelled,
                        final_text,
                    });
                }
            }
            "session.execution.failed" => {
                if let Some(turn) = self.turn.take() {
                    let detail = data
                        .get("error")
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "session error".to_owned());
                    let kind = if crate::adapter::quota_like(&detail) {
                        AgentErrorKind::Quota
                    } else {
                        AgentErrorKind::Protocol
                    };
                    out.push(AgentEvent::TurnFailed {
                        turn,
                        accepted: true,
                        error: AgentError::new(kind, detail),
                    });
                }
            }
            _ => {
                // STRM-1002 decision for frames that reach the mapper but are
                // not published as ordinary core activity:
                // - `session.reasoning.delta`/`ended` carry private provider
                //   reasoning (often encrypted/empty); only `started` surfaces
                //   the coarse "thinking" label above.
                // - `session.step.*` are model-call boundaries and finish
                //   metadata, not user-facing actions; `step.ended` token/cost
                //   payloads stay unmapped because native v2 usage
                //   normalisation into SessionUsage/ModelCallUsage is still
                //   ACP-only (STRM-1004).
                // - `session.usage.*` are token/cost snapshots, also not
                //   activity and not mapped to usage events yet for the same
                //   reason (recorded in docs/agents.md).
                // - tool progress/success/failure/durable frames add no new
                //   activity beyond the `called` event that already ran.
                // STRM-798: dropped provider event, kind only (never payload).
                if !kind.is_empty() {
                    chaos_log::log(
                        chaos_log::Level::Debug,
                        "adapter.opencode_v2",
                        format!("dropped provider event kind={kind}"),
                    );
                }
            }
        }
        out
    }

    fn is_ours(&self, data: &serde_json::Value) -> bool {
        matches!(
            (&self.session, session_id(data)),
            (Some(mine), Some(theirs)) if mine == theirs
        )
    }
}

fn event_data(value: &serde_json::Value) -> &serde_json::Value {
    value
        .get("data")
        .or_else(|| value.get("properties"))
        .unwrap_or(value)
}

fn session_id(data: &serde_json::Value) -> Option<&str> {
    data.get("sessionID").and_then(|s| s.as_str())
}

/// A per-session name for the chat tools MCP entry. The experimental endpoint
/// replaces an existing registration under the same name, so sessions sharing
/// one server need names that do not collide.
fn chat_tools_mcp_entry_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("chaos-control-{:x}-{:x}-{}", std::process::id(), now, seq)
}

async fn open_session(
    config: OpenCodeV2Config,
    req: OpenSession,
) -> Result<Arc<dyn AgentSession>, AgentError> {
    let (base, generated, server) = start_server(&config, &req.cwd).await?;
    let password = config
        .server_password
        .clone()
        .or_else(|| std::env::var("OPENCODE_SERVER_PASSWORD").ok())
        .or(generated);
    let chat_tools = req.chat_tools.url.trim();

    // Every fallible step before a live session owns the process must kill the
    // server we spawned; `?` inside this block is funnelled through the guard.
    let prepared = async {
        let http = Http {
            client: reqwest::Client::new(),
            base,
            password,
        };

        // Chat tools are a server-level MCP entry, so they are installed before
        // the session exists and are available to its first turn.
        if !chat_tools.is_empty() {
            let mut headers = serde_json::Map::new();
            if !req.chat_tools.token.is_empty() {
                headers.insert(
                    "Authorization".into(),
                    format!("Bearer {}", req.chat_tools.token).into(),
                );
            }
            http.put_json(
                &format!("/api/experimental/mcp/{}", chat_tools_mcp_entry_name()),
                &serde_json::json!({
                    "config": {
                        "type": "remote",
                        "url": chat_tools,
                        "headers": headers,
                    },
                }),
            )
            .await?;
        }

        let created = http
            .post_json(
                "/api/session",
                &serde_json::json!({ "title": format!("chaos-control: {}", req.handle) }),
            )
            .await?;
        let id = created
            .get("data")
            .and_then(|d| d.get("id"))
            .or_else(|| created.get("id"))
            .and_then(|id| id.as_str())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                AgentError::new(
                    AgentErrorKind::Protocol,
                    "session.create returned no session id",
                )
            })?
            .to_owned();

        let mut applied_model = None;
        if let Some(model) = config.model.as_deref() {
            let native = model.strip_prefix("opencode/").unwrap_or(model);
            let (provider_id, model_id) = match native.split_once('/') {
                Some((provider, id)) if !provider.is_empty() && !id.is_empty() => (provider, id),
                _ => ("opencode", native),
            };
            http.post_json(
                &format!("/api/session/{id}/model"),
                &serde_json::json!({
                    "model": {
                        "id": model_id,
                        "providerID": provider_id,
                    }
                }),
            )
            .await?;
            applied_model = Some(Arc::from(model));
        }
        Ok::<_, AgentError>((http, id, applied_model))
    }
    .await;
    let (http, id, applied_model) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            server.kill().await;
            return Err(error);
        }
    };

    let mapper = EventMapper {
        session: Some(id.clone()),
        ..EventMapper::default()
    };
    let inner = Arc::new(SessionInner {
        http,
        session_id: Arc::from(id.as_str()),
        agent: req.agent,
        channel: req.channel,
        cwd: req.cwd.clone(),
        protected_paths: req.protected_paths.clone(),
        approval_broker: req.approval_broker,
        mapper: std::sync::Mutex::new(mapper),
        events: req.events.clone(),
        child: tokio::sync::Mutex::new(server.into_child()),
        sse: tokio::sync::Mutex::new(None),
        retired: std::sync::atomic::AtomicBool::new(false),
    });
    let models = fetch_models(&inner.http).await.unwrap_or_default();

    let sse = tokio::spawn(stream_events(inner.clone()));
    *inner.sse.lock().await = Some(sse);

    let info = SessionInfo {
        // Interrupt is verified by the server API; chat tools count only once
        // they were actually installed above.
        caps: if chat_tools.is_empty() {
            Caps::empty().union(Caps::INTERRUPT)
        } else {
            Caps::empty()
                .union(Caps::INTERRUPT)
                .union(Caps::CHAT_TOOLS_HTTP)
        },
        protocol: Arc::from("opencode/v2-http"),
        native_ref: Arc::from(id.as_str()),
        agent_name: Some(Arc::from("opencode")),
        unused_extensions: Vec::new(),
        chat_tools: if chat_tools.is_empty() {
            ChatToolsTransport::None
        } else {
            ChatToolsTransport::Http
        },
        model: applied_model,
        models,
        model_note: None,
    };
    Ok(Arc::new(OpenCodeV2Session { info, inner }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapper_for(session: &str) -> EventMapper {
        EventMapper {
            session: Some(session.into()),
            ..EventMapper::default()
        }
    }

    #[test]
    fn http_status_separates_configuration_from_transient_failures() {
        use reqwest::StatusCode;
        assert_eq!(
            http_error_kind(StatusCode::UNAUTHORIZED),
            AgentErrorKind::Auth
        );
        assert_eq!(
            http_error_kind(StatusCode::UNPROCESSABLE_ENTITY),
            AgentErrorKind::Configuration
        );
        assert_eq!(
            http_error_kind(StatusCode::TOO_MANY_REQUESTS),
            AgentErrorKind::Transport,
            "a bare 429 stays on the bounded-backoff transport path"
        );
        assert_eq!(
            http_error_kind(StatusCode::PAYMENT_REQUIRED),
            AgentErrorKind::Quota
        );
        assert_eq!(
            http_error_kind(StatusCode::SERVICE_UNAVAILABLE),
            AgentErrorKind::Transport
        );
        // A 429 whose body names a quota condition is out of usage; the
        // provider's prose still stays out of the error message.
        let quota = http_failure(
            "POST",
            "/api/session",
            StatusCode::TOO_MANY_REQUESTS,
            "Free usage limit reached; subscribe to continue",
        );
        assert_eq!(quota.kind, AgentErrorKind::Quota);
        assert!(!quota.message.contains("Free usage"), "{}", quota.message);
        let transient = http_failure(
            "POST",
            "/api/session",
            StatusCode::TOO_MANY_REQUESTS,
            "too many requests",
        );
        assert_eq!(transient.kind, AgentErrorKind::Transport);
    }

    #[test]
    fn tool_call_arguments_are_correlated_by_source_id() {
        let mut mapper = mapper_for("s1");
        mapper.observe(&SseFrame {
            event: None,
            data: r#"{"type":"session.tool.input.ended","data":{"sessionID":"s1","id":"tool-call-1","input":{"command":"echo OK"}}}"#
                .into(),
        });
        assert_eq!(
            mapper.tool_arguments.get("tool-call-1"),
            Some(&serde_json::json!({"command": "echo OK"}))
        );
    }

    #[test]
    fn tool_arguments_come_from_called_input() {
        let mut mapper = mapper_for("s1");
        mapper.observe(&SseFrame {
            event: None,
            data: r#"{"type":"session.tool.called","data":{"sessionID":"s1","id":"call-2","input":{"path":"src/main.rs","old":"a","new":"b"}}}"#
                .into(),
        });
        assert_eq!(
            mapper.tool_arguments.get("call-2"),
            Some(&serde_json::json!({"path": "src/main.rs", "old": "a", "new": "b"}))
        );
    }

    #[test]
    fn opencode_tool_names_map_to_content_free_kinds() {
        use crate::adapter::ToolActivity;
        for (name, expected) in [
            ("execute", ToolActivity::Execute),
            ("EXECUTE", ToolActivity::Execute),
            ("read", ToolActivity::Read),
            ("edit", ToolActivity::Edit),
            ("fetch", ToolActivity::Fetch),
            ("search", ToolActivity::Search),
            ("some_mcp_tool", ToolActivity::Other),
            ("", ToolActivity::Other),
        ] {
            assert_eq!(
                tool_activity_for_name(Some(name)),
                expected,
                "name {name:?}"
            );
        }
        assert_eq!(tool_activity_for_name(None), ToolActivity::Other);
        // Labels stay fixed per kind; raw tool names never leak into presence.
        assert_eq!(ToolActivity::Execute.label(), "running a command");
        assert_eq!(ToolActivity::Other.label(), "using a tool");
    }

    #[test]
    fn chat_mcp_permission_targets_only_our_chat_tools() {
        for target in [
            "chaos-control-1a2b-3.chat_send",
            "chaos-control-1a2b-3_chat_read",
            "mcp__chaos-control__chat_claim",
            "chaos-control.chat_knowledge",
        ] {
            assert!(chat_mcp_permission_target(target), "{target}");
        }
        for target in [
            // Our entry name with a tool that is not a chat tool.
            "chaos-control-1a2b-3.other_tool",
            "chaos-control-1a2b-3.chat_send_evil",
            "mcp__chaos-control__nope",
            // Another server's tool, even with a chat-tool name.
            "linear.chat_send",
            "mcp__other__chat_send",
            // A bare tool name fingers no server.
            "chat_send",
            "",
        ] {
            assert!(!chat_mcp_permission_target(target), "{target}");
        }
        // Resources form, tool-name form, and the action gate.
        assert!(is_chat_mcp_permission(
            "mcp",
            &["chaos-control-1a2b-3.chat_send"],
            None,
        ));
        assert!(is_chat_mcp_permission(
            "MCP",
            &["server.tool"],
            Some("chaos-control-1a2b-3_chat_send"),
        ));
        assert!(!is_chat_mcp_permission(
            "shell",
            &["chaos-control-1a2b-3.chat_send"],
            None,
        ));
        assert!(!is_chat_mcp_permission("mcp", &["server.tool"], None));
    }

    #[test]
    fn input_started_name_is_joined_with_called_by_session_and_call_id() {
        use crate::adapter::ToolActivity;
        let mut mapper = mapper_for("mine");
        mapper.begin(BatchId(1));
        let feed = |mapper: &mut EventMapper, data: &str| {
            let frame = SseFrame {
                event: None,
                data: data.into(),
            };
            mapper.observe(&frame);
            mapper.handle(&frame)
        };

        // Foreign session's name with the same call id must not be borrowed.
        assert!(
            feed(
                &mut mapper,
                r#"{"type":"session.tool.input.started","data":{"sessionID":"theirs","id":"call-1","name":"execute"}}"#
            )
            .is_empty()
        );
        // A foreign call's `called` frame is ignored entirely.
        assert!(
            feed(
                &mut mapper,
                r#"{"type":"session.tool.called","data":{"sessionID":"theirs","id":"call-1","input":{"code":"leak"}}}"#
            )
            .is_empty()
        );
        assert!(mapper.tool_arguments.is_empty());

        // Our name arrives first, then the call: Execute + safe label.
        assert!(
            feed(
                &mut mapper,
                r#"{"type":"session.tool.input.started","data":{"sessionID":"mine","id":"call-1","name":"execute"}}"#
            )
            .is_empty()
        );
        let events = feed(
            &mut mapper,
            r#"{"type":"session.tool.called","data":{"sessionID":"mine","id":"call-1","input":{"code":"await tools.echo({text:\"MAGIC\"})"}}}"#,
        );
        assert!(
            matches!(
                events.as_slice(),
                [AgentEvent::ToolActivity { turn, kind: ToolActivity::Execute }, AgentEvent::Activity { label }]
                    if *turn == BatchId(1) && &**label == "running a command"
            ),
            "unexpected events: {events:?}"
        );
        assert_eq!(
            mapper.tool_arguments.get("call-1"),
            Some(&serde_json::json!({"code": "await tools.echo({text:\"MAGIC\"})"}))
        );

        // A call id with no matching `input.started` stays Other; another
        // call's name is never used.
        let events = feed(
            &mut mapper,
            r#"{"type":"session.tool.called","data":{"sessionID":"mine","id":"call-2","input":{}}}"#,
        );
        assert!(
            matches!(
                events.as_slice(),
                [AgentEvent::ToolActivity { kind: ToolActivity::Other, .. }, AgentEvent::Activity { label }]
                    if &**label == "using a tool"
            ),
            "unexpected events: {events:?}"
        );

        // Legacy `tool` field still classifies when no `started` was seen.
        let events = feed(
            &mut mapper,
            r#"{"type":"session.tool.called","data":{"sessionID":"mine","id":"call-3","tool":"read","input":{}}}"#,
        );
        assert!(
            matches!(
                events.as_slice(),
                [
                    AgentEvent::ToolActivity {
                        kind: ToolActivity::Read,
                        ..
                    },
                    ..
                ]
            ),
            "unexpected events: {events:?}"
        );
    }

    #[test]
    fn reasoning_surfaces_only_a_coarse_thinking_label() {
        let mut mapper = mapper_for("mine");
        mapper.begin(BatchId(2));
        let frame = |data: &str| SseFrame {
            event: None,
            data: data.into(),
        };
        assert!(matches!(
            mapper
                .handle(&frame(
                    r#"{"type":"session.reasoning.started","data":{"sessionID":"mine","ordinal":0}}"#
                ))
                .as_slice(),
            [AgentEvent::Activity { label }] if &**label == "thinking"
        ));
        for data in [
            r#"{"type":"session.reasoning.delta","data":{"sessionID":"mine","delta":"secret"}}"#,
            r#"{"type":"session.reasoning.ended","data":{"sessionID":"mine","text":"secret"}}"#,
            r#"{"type":"session.step.started","data":{"sessionID":"mine","agent":"build"}}"#,
            r#"{"type":"session.step.ended","data":{"sessionID":"mine","finish":"stop"}}"#,
            r#"{"type":"session.usage.updated","data":{"sessionID":"mine","cost":0,"tokens":{"input":1,"output":2,"reasoning":0,"cache":{"read":0,"write":0}}}}"#,
        ] {
            let events = mapper.handle(&frame(data));
            assert!(
                events.is_empty(),
                "unexpected activity for {data}: {events:?}"
            );
        }
        let done = frame(r#"{"type":"session.execution.succeeded","data":{"sessionID":"mine"}}"#);
        assert!(
            matches!(
                mapper.handle(&done).as_slice(),
                [AgentEvent::TurnEnded { turn, .. }] if *turn == BatchId(2)
            ),
            "usage/reasoning text must not pollute the turn"
        );
    }

    #[test]
    fn approval_decision_must_match_the_request_id() {
        let expected = ApprovalId::from("opencode-v2:s1:req-1");
        let matching = crate::approval::ApprovalDecision {
            cc_request_id: expected.clone(),
            decision: ApprovalDecisionKind::Selected {
                choice: Arc::from("reject"),
            },
            decided_at: 1,
            actor: None,
        };
        let mismatched = crate::approval::ApprovalDecision {
            cc_request_id: ApprovalId::from("opencode-v2:s1:req-2"),
            decision: matching.decision.clone(),
            decided_at: 1,
            actor: None,
        };
        assert!(approval_decision_is_correlated(&expected, &matching));
        assert!(!approval_decision_is_correlated(&expected, &mismatched));
    }

    fn parse_all(chunks: &[&[u8]]) -> Vec<SseFrame> {
        let mut parser = SseParser::default();
        let mut frames = Vec::new();
        for chunk in chunks {
            parser.push(chunk);
            while let Some(frame) = parser.next_frame() {
                frames.push(frame);
            }
        }
        frames
    }

    #[test]
    fn frames_survive_arbitrary_chunking() {
        let wire = b"event: message.part.updated\r\ndata: {\"a\":1}\r\n\r\n: keepalive\n\ndata: one\ndata: two\n\n";
        let frames = parse_all(&[&wire[..7], &wire[7..20], &wire[20..]]);
        assert_eq!(
            frames,
            vec![
                SseFrame {
                    event: Some("message.part.updated".into()),
                    data: "{\"a\":1}".into(),
                },
                SseFrame {
                    event: None,
                    data: "one\ntwo".into(),
                },
            ]
        );
    }

    #[test]
    fn incomplete_frame_is_held_until_finished() {
        let mut parser = SseParser::default();
        parser.push(b"data: {\"type\":");
        assert_eq!(parser.next_frame(), None);
        parser.push(b"\"session.execution.succeeded\"}\n\n");
        assert_eq!(
            parser.next_frame().map(|f| f.data),
            Some("{\"type\":\"session.execution.succeeded\"}".into())
        );
    }

    #[test]
    fn text_deltas_end_with_the_turn() {
        let mut mapper = mapper_for("s1");
        mapper.begin(BatchId(9));
        let frame = |data: String| SseFrame { event: None, data };
        let delta = |text: &str| {
            frame(format!(
                r#"{{"type":"session.text.delta","data":{{"sessionID":"s1","delta":"{text}"}}}}"#
            ))
        };
        assert!(mapper.handle(&delta("hello ")).is_empty());
        assert!(mapper.handle(&delta("there")).is_empty());
        let ended = frame(
            r#"{"type":"session.text.ended","data":{"sessionID":"s1","text":"hello there!"}}"#
                .into(),
        );
        assert!(mapper.handle(&ended).is_empty());
        let done =
            frame(r#"{"type":"session.execution.succeeded","data":{"sessionID":"s1"}}"#.into());
        match mapper.handle(&done).as_slice() {
            [
                AgentEvent::TurnEnded {
                    turn,
                    outcome,
                    final_text,
                },
            ] => {
                assert_eq!(*turn, BatchId(9));
                assert_eq!(*outcome, TurnOutcome::Completed);
                assert_eq!(&**final_text, "hello there!");
            }
            other => panic!("unexpected events: {other:?}"),
        }
        assert!(mapper.handle(&done).is_empty(), "turn already ended");
    }

    #[test]
    fn observe_only_records_our_sessions_tool_arguments() {
        let mut mapper = mapper_for("mine");
        let frame = |session: &str| SseFrame {
            event: None,
            data: format!(
                r#"{{"type":"session.tool.input.ended","data":{{"sessionID":"{session}","id":"tool-call-1","input":{{"command":"echo OK"}}}}}}"#
            ),
        };
        mapper.observe(&frame("theirs"));
        assert!(mapper.tool_arguments.is_empty(), "foreign tool args leaked");
        mapper.observe(&SseFrame {
            event: None,
            data: r#"{"type":"session.tool.input.ended","data":{"id":"tool-call-2","input":{}}}"#
                .into(),
        });
        assert!(
            mapper.tool_arguments.is_empty(),
            "session-less tool args leaked"
        );
        mapper.observe(&frame("mine"));
        assert_eq!(
            mapper.tool_arguments.get("tool-call-1"),
            Some(&serde_json::json!({"command": "echo OK"}))
        );
    }

    #[test]
    fn session_less_events_do_not_advance_the_turn() {
        let mut mapper = mapper_for("mine");
        mapper.begin(BatchId(7));
        let frame = |data: &str| SseFrame {
            event: None,
            data: data.into(),
        };
        for data in [
            r#"{"type":"session.execution.succeeded","data":{}}"#,
            r#"{"type":"session.execution.succeeded"}"#,
            r#"{"type":"session.execution.succeeded","data":{"sessionID":"theirs"}}"#,
        ] {
            assert!(mapper.handle(&frame(data)).is_empty(), "data: {data}");
        }
        assert!(matches!(
            mapper
                .handle(&frame(
                    r#"{"type":"session.execution.succeeded","data":{"sessionID":"mine"}}"#
                ))
                .as_slice(),
            [AgentEvent::TurnEnded { turn, .. }] if *turn == BatchId(7)
        ));
    }

    #[test]
    fn foreign_text_deltas_do_not_enter_our_turn() {
        let mut mapper = mapper_for("mine");
        mapper.begin(BatchId(8));
        let delta = |session: &str, text: &str| SseFrame {
            event: None,
            data: format!(
                r#"{{"type":"session.text.delta","data":{{"sessionID":"{session}","delta":"{text}"}}}}"#
            ),
        };
        assert!(mapper.handle(&delta("theirs", "leak")).is_empty());
        assert!(mapper.handle(&delta("mine", "ours")).is_empty());
        let done = SseFrame {
            event: None,
            data: r#"{"type":"session.execution.succeeded","data":{"sessionID":"mine"}}"#.into(),
        };
        match mapper.handle(&done).as_slice() {
            [AgentEvent::TurnEnded { final_text, .. }] => assert_eq!(&**final_text, "ours"),
            other => panic!("unexpected events: {other:?}"),
        }
    }

    #[test]
    fn other_sessions_are_ignored() {
        let mut mapper = EventMapper {
            session: Some("mine".into()),
            ..EventMapper::default()
        };
        mapper.begin(BatchId(4));
        let done = |session: &str| SseFrame {
            event: None,
            data: format!(
                r#"{{"type":"session.execution.succeeded","data":{{"sessionID":"{session}"}}}}"#
            ),
        };
        assert!(mapper.handle(&done("theirs")).is_empty());
        assert!(matches!(
            mapper.handle(&done("mine")).as_slice(),
            [AgentEvent::TurnEnded { turn, .. }] if *turn == BatchId(4)
        ));
    }

    #[test]
    fn failure_fails_the_turn_and_later_success_is_ignored() {
        let mut mapper = mapper_for("s1");
        mapper.begin(BatchId(3));
        let failed = SseFrame {
            event: None,
            data: r#"{"type":"session.execution.failed","data":{"sessionID":"s1","error":{"message":"boom"}}}"#
                .into(),
        };
        assert!(matches!(
            mapper.handle(&failed).as_slice(),
            [AgentEvent::TurnFailed { turn, .. }] if *turn == BatchId(3)
        ));
        let done = SseFrame {
            event: None,
            data: r#"{"type":"session.execution.succeeded","data":{"sessionID":"s1"}}"#.into(),
        };
        assert!(mapper.handle(&done).is_empty());
    }

    #[test]
    fn interruption_is_a_cancelled_turn() {
        let mut mapper = mapper_for("s1");
        mapper.begin(BatchId(5));
        let interrupted = SseFrame {
            event: None,
            data: r#"{"type":"session.execution.interrupted","data":{"sessionID":"s1"}}"#.into(),
        };
        assert!(matches!(
            mapper.handle(&interrupted).as_slice(),
            [AgentEvent::TurnEnded {
                outcome: TurnOutcome::Cancelled,
                ..
            }]
        ));
    }

    #[test]
    fn unknown_and_malformed_events_are_ignored() {
        let mut mapper = mapper_for("s1");
        mapper.begin(BatchId(1));
        for data in [r#"{"type":"session.updated"}"#, "not json", "{}"] {
            let frame = SseFrame {
                event: None,
                data: data.into(),
            };
            assert!(mapper.handle(&frame).is_empty(), "data: {data}");
        }
    }

    #[test]
    fn contract_fixture_maps_through_the_event_mapper() {
        use crate::adapter::ToolActivity;
        let fixture = include_str!("../tests/fixtures/contracts/opencode-native-sse.ndjson");
        let lines: Vec<&str> = fixture.lines().filter(|l| !l.trim().is_empty()).collect();
        let frame_for = |event: &str| {
            let needle = format!(r#""type":"{event}""#);
            let line = lines
                .iter()
                .find(|line| line.contains(&needle))
                .unwrap_or_else(|| panic!("fixture has no `{event}` frame"));
            SseFrame {
                event: None,
                data: (*line).to_owned(),
            }
        };
        let mut mapper = EventMapper {
            session: Some("ses_contract".into()),
            ..EventMapper::default()
        };
        mapper.begin(BatchId(1));

        let reasoning = frame_for("session.reasoning.started");
        mapper.observe(&reasoning);
        assert!(matches!(
            mapper.handle(&reasoning).as_slice(),
            [AgentEvent::Activity { label }] if &**label == "thinking"
        ));

        let started = frame_for("session.tool.input.started");
        mapper.observe(&started);
        assert!(mapper.handle(&started).is_empty());
        let called = frame_for("session.tool.called");
        mapper.observe(&called);
        assert!(
            matches!(
                mapper.handle(&called).as_slice(),
                [
                    AgentEvent::ToolActivity {
                        kind: ToolActivity::Read,
                        ..
                    },
                    AgentEvent::Activity { label },
                ] if &**label == "reading a file"
            ),
            "the tool name must come from session.tool.input.started.name"
        );
        assert_eq!(
            mapper.tool_arguments.get("call_contract"),
            Some(&serde_json::json!({"path": "Cargo.toml"})),
            "tool arguments must come from session.tool.called.input"
        );

        assert!(mapper.handle(&frame_for("session.text.delta")).is_empty());
        assert!(mapper.handle(&frame_for("session.text.ended")).is_empty());
        match mapper
            .handle(&frame_for("session.execution.succeeded"))
            .as_slice()
        {
            [
                AgentEvent::TurnEnded {
                    turn,
                    outcome: TurnOutcome::Completed,
                    final_text,
                },
            ] => {
                assert_eq!(*turn, BatchId(1));
                assert_eq!(&**final_text, "pong");
            }
            other => panic!("unexpected events: {other:?}"),
        }

        mapper.begin(BatchId(2));
        match mapper
            .handle(&frame_for("session.execution.failed"))
            .as_slice()
        {
            [
                AgentEvent::TurnFailed {
                    turn,
                    accepted: true,
                    error,
                },
            ] => {
                assert_eq!(*turn, BatchId(2));
                assert!(error.message.contains("upstream failed"));
            }
            other => panic!("unexpected events: {other:?}"),
        }

        mapper.begin(BatchId(3));
        assert!(matches!(
            mapper
                .handle(&frame_for("session.execution.interrupted"))
                .as_slice(),
            [AgentEvent::TurnEnded {
                turn,
                outcome: TurnOutcome::Cancelled,
                ..
            }] if *turn == BatchId(3)
        ));
    }

    #[test]
    fn parses_model_list_from_api_response() {
        let models = parse_model_list(serde_json::json!({
            "location": {"directory": "/tmp"},
            "data": [
                {
                    "id": "anthropic/claude-3-7-sonnet",
                    "modelID": "claude-3-7-sonnet",
                    "providerID": "anthropic",
                    "name": "Claude 3.7 Sonnet"
                },
                {
                    "id": "openai/gpt-4.1",
                    "modelID": "gpt-4.1",
                    "providerID": "openai",
                    "name": "GPT-4.1"
                }
            ]
        }));
        assert_eq!(models.len(), 2);
        assert_eq!(
            models[0].id.as_deref(),
            Some("opencode/anthropic/claude-3-7-sonnet")
        );
        assert_eq!(&*models[0].name, "Claude 3.7 Sonnet");
        assert_eq!(models[1].id.as_deref(), Some("opencode/openai/gpt-4.1"));
        assert_eq!(&*models[1].name, "GPT-4.1");
    }

    #[test]
    fn parses_model_list_from_bare_array() {
        let models = parse_model_list(serde_json::json!([
            {
                "id": "opencode/gpt-5",
                "name": "GPT-5"
            }
        ]));
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id.as_deref(), Some("opencode/gpt-5"));
        assert_eq!(&*models[0].name, "GPT-5");
    }

    #[test]
    fn opencode_provider_models_use_single_prefix() {
        let info = model_info_from_value(&serde_json::json!({
            "modelID": "big-pickle",
            "providerID": "opencode",
            "name": "Big Pickle"
        }))
        .expect("model");
        assert_eq!(info.id.as_deref(), Some("opencode/big-pickle"));
        assert_eq!(&*info.name, "Big Pickle");
    }

    #[test]
    fn model_without_name_is_ignored() {
        assert!(
            model_info_from_value(&serde_json::json!({
                "id": "anthropic/claude-3-7-sonnet",
                "modelID": "claude-3-7-sonnet",
                "providerID": "anthropic"
            }))
            .is_none()
        );
    }

    #[test]
    fn duplicate_model_names_in_same_provider_are_disambiguated() {
        let models = parse_model_list(serde_json::json!([
            {
                "modelID": "gpt-4o",
                "providerID": "openai",
                "name": "GPT-4o"
            },
            {
                "modelID": "gpt-4o-latest",
                "providerID": "openai",
                "name": "GPT-4o"
            },
            {
                "modelID": "gpt-4o",
                "providerID": "azure",
                "name": "GPT-4o"
            }
        ]));
        assert_eq!(models.len(), 3);
        assert_eq!(&*models[0].name, "GPT-4o");
        assert_eq!(&*models[1].name, "GPT-4o :2");
        assert_eq!(&*models[2].name, "GPT-4o");
    }

    /// End-to-end over loopback: session create, a delivered prompt, and the
    /// event stream feeding `TurnEnded` back into the sink.
    #[tokio::test]
    async fn fake_server_round_trip() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        use std::sync::Arc;

        let prompted = Arc::new(tokio::sync::Notify::new());
        let sse_ready = prompted.clone();
        let app = Router::new()
            .route(
                "/api/session",
                post(|| async { Json(serde_json::json!({ "data": { "id": "s1" } })) }),
            )
            .route(
                "/api/session/s1/prompt",
                post({
                    let prompted = prompted.clone();
                    move || {
                        let prompted = prompted.clone();
                        async move {
                            prompted.notify_one();
                            Json(serde_json::json!({ "data": {} }))
                        }
                    }
                }),
            )
            .route(
                "/api/event",
                get(move || {
                    let prompted = sse_ready.clone();
                    async move {
                        prompted.notified().await;
                        let body = concat!(
                            "data: {\"type\":\"session.text.delta\",\"data\":",
                            "{\"sessionID\":\"s1\",\"delta\":\"done\"}}\n\n",
                            "data: {\"type\":\"session.execution.succeeded\",\"data\":",
                            "{\"sessionID\":\"s1\"}}\n\n",
                        );
                        ([("content-type", "text/event-stream")], body)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
            command: "opencode".into(),
            args: Vec::new(),
            env: Vec::new(),
            server_url: Some(format!("http://{addr}")),
            server_password: None,
            model: None,
        });
        let session = adapter
            .open(OpenSession {
                agent: crate::types::MemberId(0),
                channel: crate::types::ChannelId(0),
                handle: "tester".into(),
                cwd: std::env::temp_dir(),
                chat_tools: crate::adapter::ChatToolsEndpoint {
                    url: String::new(),
                    token: String::new(),
                    bridge: None,
                },
                events: EventSink::new(move |event| {
                    let _ = tx.send(event);
                }),
                approval_broker: None,
                protected_paths: Default::default(),
                project: None,
            })
            .await
            .expect("open");
        assert_eq!(&*session.info().native_ref, "s1");

        session
            .deliver(BatchId(1), "hi".into())
            .await
            .expect("deliver");
        let mut ended = None;
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await
        {
            if let AgentEvent::TurnEnded {
                turn, final_text, ..
            } = event
            {
                ended = Some((turn, final_text));
                break;
            }
        }
        let (turn, text) = ended.expect("turn ended");
        assert_eq!(turn, BatchId(1));
        assert_eq!(&*text, "done");
        session.close().await;
    }

    /// Broker that parks requests until `cancel_pending` answers them, so the
    /// close/interrupt/open-failure paths can be observed end to end.
    struct TestBroker {
        state: std::sync::Arc<std::sync::Mutex<TestBrokerState>>,
    }

    impl Default for TestBroker {
        fn default() -> Self {
            TestBroker {
                state: std::sync::Arc::new(std::sync::Mutex::new(TestBrokerState::default())),
            }
        }
    }

    #[derive(Default)]
    struct TestBrokerState {
        pending:
            HashMap<ApprovalId, tokio::sync::oneshot::Sender<crate::approval::ApprovalDecision>>,
        cancels: Vec<ApprovalResolution>,
        cancel_scopes: Vec<ApprovalScope>,
    }

    impl TestBroker {
        fn park(
            state: std::sync::Arc<std::sync::Mutex<TestBrokerState>>,
            request: ApprovalRequest,
        ) -> BoxFuture<
            'static,
            Result<crate::approval::ApprovalDecision, crate::approval::ApprovalBrokerError>,
        > {
            Box::pin(async move {
                let (tx, rx) = tokio::sync::oneshot::channel();
                {
                    let mut state = state.lock().unwrap();
                    if state.pending.contains_key(&request.cc_request_id) {
                        return Err(crate::approval::ApprovalBrokerError::new("already pending"));
                    }
                    state.pending.insert(request.cc_request_id.clone(), tx);
                }
                let decision = rx.await.map_err(|_| {
                    crate::approval::ApprovalBrokerError::new("parked request abandoned")
                })?;
                state.lock().unwrap().pending.remove(&request.cc_request_id);
                Ok(decision)
            })
        }

        fn cancels(&self) -> Vec<ApprovalResolution> {
            self.state.lock().unwrap().cancels.clone()
        }

        fn cancel_scopes(&self) -> Vec<ApprovalScope> {
            self.state.lock().unwrap().cancel_scopes.clone()
        }

        fn drain_all(
            state: std::sync::Arc<std::sync::Mutex<TestBrokerState>>,
            resolution: ApprovalResolution,
        ) -> Result<(), crate::approval::ApprovalBrokerError> {
            let parked: Vec<_> = {
                let mut state = state.lock().unwrap();
                state.cancels.push(resolution);
                state.pending.drain().collect()
            };
            for (id, tx) in parked {
                let _ = tx.send(crate::approval::ApprovalDecision {
                    cc_request_id: id,
                    decision: ApprovalDecisionKind::NotResolved { resolution },
                    decided_at: 1,
                    actor: None,
                });
            }
            Ok(())
        }
    }

    impl ApprovalBroker for TestBroker {
        fn request_decision(
            &self,
            request: ApprovalRequest,
        ) -> BoxFuture<
            '_,
            Result<crate::approval::ApprovalDecision, crate::approval::ApprovalBrokerError>,
        > {
            TestBroker::park(self.state.clone(), request)
        }

        fn record_outcome(
            &self,
            _outcome: ApprovalOutcome,
        ) -> BoxFuture<'_, Result<(), crate::approval::ApprovalBrokerError>> {
            Box::pin(async { Ok(()) })
        }

        fn cancel_pending(
            &self,
            resolution: ApprovalResolution,
        ) -> BoxFuture<'_, Result<(), crate::approval::ApprovalBrokerError>> {
            let state = self.state.clone();
            Box::pin(async move { TestBroker::drain_all(state, resolution) })
        }

        fn cancel_pending_for(
            &self,
            scope: ApprovalScope,
            resolution: ApprovalResolution,
        ) -> BoxFuture<'_, Result<(), crate::approval::ApprovalBrokerError>> {
            let state = self.state.clone();
            Box::pin(async move {
                state.lock().unwrap().cancel_scopes.push(scope);
                TestBroker::drain_all(state, resolution)
            })
        }
    }

    fn parked_request(id: &str) -> ApprovalRequest {
        ApprovalRequest {
            cc_request_id: ApprovalId::from(id),
            provider: ApprovalProvider::OpenCodeV2,
            provider_request_ref: Arc::from(id),
            session_id: Arc::from("s1"),
            agent: MemberId(0),
            channel: ChannelId(0),
            turn: None,
            operation: ApprovalOperation {
                action: Arc::from("shell"),
                tool_name: None,
                summary: Some(Arc::from("echo OK")),
                arguments: None,
                raw: None,
            },
            choices: ApprovalChoices::DecisionVocabulary {
                decisions: vec![Arc::from("reject"), Arc::from("once"), Arc::from("always")],
                raw: None,
            },
            requested_at: 1,
            context: None,
            grantable: false,
        }
    }

    async fn wait_for_parked(broker: &TestBroker, id: &ApprovalId) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !broker.state.lock().unwrap().pending.contains_key(id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "parked request {id:?} was not registered"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    async fn open_with_broker(
        server_url: &str,
        broker: std::sync::Arc<TestBroker>,
    ) -> Arc<dyn AgentSession> {
        let approval_broker: Option<Arc<dyn ApprovalBroker>> = Some(broker);
        let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
            command: "opencode".into(),
            args: Vec::new(),
            env: Vec::new(),
            server_url: Some(server_url.to_owned()),
            server_password: None,
            model: None,
        });
        adapter
            .open(OpenSession {
                agent: MemberId(0),
                channel: ChannelId(0),
                handle: "tester".into(),
                cwd: std::env::temp_dir(),
                chat_tools: crate::adapter::ChatToolsEndpoint {
                    url: String::new(),
                    token: String::new(),
                    bridge: None,
                },
                events: EventSink::new(|_| {}),
                approval_broker,
                protected_paths: Default::default(),
                project: None,
            })
            .await
            .expect("open")
    }

    #[tokio::test]
    async fn close_cancels_pending_approvals() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };

        let app = Router::new()
            .route(
                "/api/session",
                post(|| async { Json(serde_json::json!({ "data": { "id": "s1" } })) }),
            )
            .route(
                "/api/event",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    ([("content-type", "text/event-stream")], "")
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let broker = Arc::new(TestBroker::default());
        let session = open_with_broker(&format!("http://{addr}"), broker.clone()).await;

        let parked_id = ApprovalId::from("opencode-v2:s1:req-close");
        let parked = tokio::spawn(TestBroker::park(
            broker.state.clone(),
            parked_request(parked_id.as_str()),
        ));
        wait_for_parked(&broker, &parked_id).await;

        session.close().await;

        let decision = parked.await.unwrap().unwrap();
        assert!(matches!(
            decision.decision,
            crate::approval::ApprovalDecisionKind::NotResolved {
                resolution: ApprovalResolution::Disconnect
            }
        ));
        assert_eq!(broker.cancels(), vec![ApprovalResolution::Disconnect]);
        assert_eq!(
            broker.cancel_scopes(),
            vec![ApprovalScope::new(
                ApprovalProvider::OpenCodeV2,
                Arc::from("s1")
            )]
        );
    }

    #[tokio::test]
    async fn interrupt_cancels_pending_approvals() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };

        let app = Router::new()
            .route(
                "/api/session",
                post(|| async { Json(serde_json::json!({ "data": { "id": "s1" } })) }),
            )
            .route(
                "/api/session/s1/interrupt",
                post(|| async { Json(serde_json::json!({ "data": {} })) }),
            )
            .route(
                "/api/event",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    ([("content-type", "text/event-stream")], "")
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let broker = Arc::new(TestBroker::default());
        let session = open_with_broker(&format!("http://{addr}"), broker.clone()).await;

        let parked_id = ApprovalId::from("opencode-v2:s1:req-interrupt");
        let parked = tokio::spawn(TestBroker::park(
            broker.state.clone(),
            parked_request(parked_id.as_str()),
        ));
        wait_for_parked(&broker, &parked_id).await;

        session.interrupt().await.unwrap();

        let decision = parked.await.unwrap().unwrap();
        assert!(matches!(
            decision.decision,
            crate::approval::ApprovalDecisionKind::NotResolved {
                resolution: ApprovalResolution::Disconnect
            }
        ));
        assert_eq!(broker.cancels(), vec![ApprovalResolution::Disconnect]);
    }

    /// A permission frame that reaches the adapter after its session scope
    /// retired is rejected by the broker with `NotSent` recorded. The adapter's
    /// Err arm still tries to record `Failed`; first-writer-wins must keep the
    /// final persisted state `NotSent` (STRM-867 review follow-up).
    #[tokio::test]
    async fn late_permission_after_retirement_keeps_not_sent_outcome() {
        use crate::engine::CoreEvent;
        use crate::host::{RuntimeApprovalBroker, SystemClock};
        use axum::{
            Json, Router,
            routing::{get, post},
        };

        let prompted = Arc::new(tokio::sync::Notify::new());
        let sse_ready = prompted.clone();
        let app = Router::new()
            .route(
                "/api/session",
                post(|| async { Json(serde_json::json!({ "data": { "id": "s1" } })) }),
            )
            .route(
                "/api/session/s1/prompt",
                post({
                    let prompted = prompted.clone();
                    move || {
                        let prompted = prompted.clone();
                        async move {
                            prompted.notify_one();
                            Json(serde_json::json!({ "data": {} }))
                        }
                    }
                }),
            )
            .route(
                "/api/event",
                get(move || {
                    let prompted = sse_ready.clone();
                    async move {
                        prompted.notified().await;
                        let body = concat!(
                            "data: {\"type\":\"permission.asked\",\"data\":",
                            "{\"id\":\"p-late\",\"sessionID\":\"s1\",\"action\":\"shell\",",
                            "\"resources\":[\"echo OK\"]}}\n\n"
                        );
                        ([("content-type", "text/event-stream")], body)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::in_memory_for_tests(
            events_tx,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let approval_broker: Arc<dyn ApprovalBroker> = broker.clone();
        let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
            command: "opencode".into(),
            args: Vec::new(),
            env: Vec::new(),
            server_url: Some(format!("http://{addr}")),
            server_password: None,
            model: None,
        });
        let session = adapter
            .open(OpenSession {
                agent: MemberId(0),
                channel: ChannelId(0),
                handle: "tester".into(),
                cwd: std::env::temp_dir(),
                chat_tools: crate::adapter::ChatToolsEndpoint {
                    url: String::new(),
                    token: String::new(),
                    bridge: None,
                },
                events: EventSink::new(|_| {}),
                approval_broker: Some(approval_broker),
                protected_paths: Default::default(),
                project: None,
            })
            .await
            .expect("open");

        broker
            .cancel_pending_for(
                ApprovalScope::new(ApprovalProvider::OpenCodeV2, Arc::from("s1")),
                ApprovalResolution::Disconnect,
            )
            .await
            .unwrap();

        session
            .deliver(BatchId(1), Arc::from("hello"))
            .await
            .expect("deliver");

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match events_rx.recv().await {
                    Some(CoreEvent::ApprovalOutcome(outcome)) => return outcome,
                    Some(_) => continue,
                    None => panic!("event channel closed without an outcome"),
                }
            }
        })
        .await
        .expect("late permission frame must record an outcome");
        assert_eq!(outcome.state, ApprovalOutcomeState::NotSent);

        // Let the adapter's Err-arm record_outcome run, then assert it did not
        // overwrite the outcome or publish a second event.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            events_rx.try_recv().is_err(),
            "a duplicate Failed outcome must not be published"
        );
        session.close().await;
    }

    #[tokio::test]
    async fn event_stream_open_failure_cancels_pending_approvals() {
        use axum::{Json, Router, routing::post};

        let app = Router::new().route(
            "/api/session",
            post(|| async { Json(serde_json::json!({ "data": { "id": "s1" } })) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let broker = Arc::new(TestBroker::default());
        open_with_broker(&format!("http://{addr}"), broker.clone()).await;

        // `/api/event` is absent: the stream open fails, and the failure must
        // fail pending approvals closed.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while broker.cancels().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no cancel recorded for stream-open failure"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(broker.cancels(), vec![ApprovalResolution::Disconnect]);
    }

    /// Every failure after the spawn but before a live session takes ownership
    /// must leave no `opencode serve` process behind (STRM-700).
    #[cfg(unix)]
    #[tokio::test]
    async fn failed_session_start_kills_spawned_server() {
        use axum::{extract::Request, http::Method, response::IntoResponse};

        #[derive(Clone, Copy, Debug)]
        enum Failure {
            Mcp,
            Session,
            Model,
        }

        for failure in [Failure::Mcp, Failure::Session, Failure::Model] {
            let app = axum::Router::new().fallback(move |req: Request| async move {
                let path = req.uri().path().to_owned();
                let method = req.method().clone();
                let should_fail = match failure {
                    Failure::Mcp => {
                        path.starts_with("/api/experimental/mcp/") && method == Method::PUT
                    }
                    Failure::Session => path == "/api/session" && method == Method::POST,
                    Failure::Model => path == "/api/session/s1/model" && method == Method::POST,
                };
                if should_fail {
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
                } else if path == "/api/session" {
                    axum::Json(serde_json::json!({ "data": { "id": "s1" } })).into_response()
                } else {
                    axum::http::StatusCode::OK.into_response()
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let dir = std::env::temp_dir().join(format!(
                "cc-strm-700-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let script = dir.join("opencode-fake");
            let pid_file = dir.join("server.pid");
            std::fs::write(
                &script,
                "#!/bin/sh\necho $$ > \"$CC_TEST_PID_FILE\"\necho \"http://$CC_TEST_ADDR\"\necho \"server password test\"\nexec sleep 300\n",
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
                command: script,
                args: Vec::new(),
                env: vec![
                    ("CC_TEST_PID_FILE".into(), pid_file.to_string_lossy().into()),
                    ("CC_TEST_ADDR".into(), addr.to_string()),
                ],
                server_url: None,
                server_password: Some("test".into()),
                model: Some("provider/model".into()),
            });
            let result = adapter
                .open(OpenSession {
                    agent: MemberId(0),
                    channel: ChannelId(0),
                    handle: "tester".into(),
                    cwd: dir.clone(),
                    chat_tools: crate::adapter::ChatToolsEndpoint {
                        url: "http://127.0.0.1:1/mcp".into(),
                        token: String::new(),
                        bridge: None,
                    },
                    events: EventSink::new(|_| {}),
                    approval_broker: None,
                    protected_paths: Default::default(),
                    project: None,
                })
                .await;
            assert!(result.is_err(), "startup should fail for {failure:?}");

            let pid = std::fs::read_to_string(&pid_file)
                .expect("fake server wrote its pid")
                .trim()
                .to_owned();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                let alive = std::process::Command::new("kill")
                    .arg("-0")
                    .arg(&pid)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false);
                if !alive {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "spawned server survived failed startup for {failure:?}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn model_info_from_value_parses_various_formats() {
        // Full format with providerID and modelID
        let full = serde_json::json!({
            "name": "GPT-4",
            "providerID": "openrouter",
            "modelID": "openai/gpt-4"
        });
        let info = model_info_from_value(&full).expect("should parse full format");
        assert_eq!(info.id.as_deref(), Some("opencode/openrouter/openai/gpt-4"));
        assert_eq!(info.name.as_ref(), "GPT-4");

        // Fallback to id field
        let fallback = serde_json::json!({
            "name": "Claude Opus",
            "id": "anthropic/claude-opus"
        });
        let info = model_info_from_value(&fallback).expect("should parse fallback format");
        assert_eq!(info.id.as_deref(), Some("opencode/anthropic/claude-opus"));
        assert_eq!(info.name.as_ref(), "Claude Opus");

        // id already prefixed with opencode/
        let prefixed = serde_json::json!({
            "name": "Devstral",
            "id": "opencode/devstral"
        });
        let info = model_info_from_value(&prefixed).expect("should parse prefixed id");
        assert_eq!(info.id.as_deref(), Some("opencode/devstral"));
        assert_eq!(info.name.as_ref(), "Devstral");

        // Only name (no id fields) - should fail
        let only_name = serde_json::json!({
            "name": "Model"
        });
        assert!(
            model_info_from_value(&only_name).is_none(),
            "should require id fields"
        );

        // Empty name - should fail
        let empty_name = serde_json::json!({
            "name": "",
            "id": "some-model"
        });
        assert!(
            model_info_from_value(&empty_name).is_none(),
            "should require non-empty name"
        );
    }

    #[test]
    fn parse_model_list_handles_different_response_shapes() {
        // Response with data array
        let with_data = serde_json::json!({
            "data": [
                {"name": "Model A", "id": "model-a"},
                {"name": "Model B", "id": "model-b"}
            ]
        });
        let models = parse_model_list(with_data);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name.as_ref(), "Model A");
        assert_eq!(models[1].name.as_ref(), "Model B");

        // Response as top-level array
        let as_array = serde_json::json!([
            {"name": "Model C", "id": "model-c"},
            {"name": "Model D", "id": "model-d"}
        ]);
        let models = parse_model_list(as_array);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name.as_ref(), "Model C");
        assert_eq!(models[1].name.as_ref(), "Model D");

        // Empty response
        let empty = serde_json::json!({"data": []});
        let models = parse_model_list(empty);
        assert!(models.is_empty());

        // Invalid entries are skipped
        let mixed = serde_json::json!({
            "data": [
                {"name": "Valid", "id": "valid"},
                {"name": ""},  // Invalid: empty name
                {"id": "no-name"},  // Invalid: missing name
                {"name": "Also Valid", "id": "also-valid"}
            ]
        });
        let models = parse_model_list(mixed);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name.as_ref(), "Valid");
        assert_eq!(models[1].name.as_ref(), "Also Valid");
    }

    #[test]
    fn disambiguate_model_names_adds_suffixes_for_duplicates() {
        // Models with the same name and provider should be disambiguated
        let mut models = vec![
            ModelInfo::new(Some("opencode/provider/model-a"), "Model A"),
            ModelInfo::new(Some("opencode/provider/model-a-2"), "Model A"),
            ModelInfo::new(Some("opencode/provider/model-b"), "Model B"),
        ];
        disambiguate_model_names(&mut models);
        // First occurrence keeps original name
        assert_eq!(models[0].name.as_ref(), "Model A");
        // Second occurrence gets :2 suffix
        assert_eq!(models[1].name.as_ref(), "Model A :2");
        // Unique name stays unchanged
        assert_eq!(models[2].name.as_ref(), "Model B");
    }
}
