//! The boundary between the runtime and an agent protocol.
//!
//! The room runtime reads [`Caps`] from a live session and never branches on
//! which adapter (or brand) it is talking to for delivery, obligations or
//! policy. Adapters translate their protocol into [`AgentEvent`]s and hold no
//! room policy: no dampers, no obligations, no retries. Those all live in the
//! engine. Adapters can still do harness-specific setup (Devin's trusted-folder
//! step is the current example).
//!
//! # Delivery contract (every adapter)
//!
//! - [`AgentSession::deliver`] hands one prompt (one batch) to the agent and
//!   returns once it is written to the transport. An `Err` means it was never
//!   handed over; the engine may retry.
//! - After an `Ok`, the adapter emits exactly one terminal event for that turn:
//!   [`AgentEvent::TurnEnded`] or [`AgentEvent::TurnFailed`].
//! - Before the terminal event it emits [`AgentEvent::Accepted`] at most once,
//!   at its protocol's *acceptance point*. `TurnEnded` implies acceptance (the
//!   adapter emits `Accepted` first if it had not yet). `TurnFailed` carries
//!   whether acceptance happened. The engine retries only turns that failed
//!   before acceptance, so the acceptance point must never come too early.
//! - Each adapter documents its acceptance point (see `acp.rs`).

use std::{fmt, path::PathBuf, sync::Arc};

use futures::future::BoxFuture;

use crate::harness::ModelInfo;
use crate::types::{BatchId, ChannelId, MemberId};
use crate::usage::{ModelCallUsage, SessionUsageUpdate};

/// Capabilities negotiated for one live session.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Caps(u32);

impl Caps {
    /// Accepts our chat MCP server over HTTP.
    pub const CHAT_TOOLS_HTTP: Caps = Caps(1 << 0);
    /// Accepts a stdio MCP server (the `mcp-bridge`).
    pub const CHAT_TOOLS_STDIO: Caps = Caps(1 << 1);
    /// Can take new input into a running turn. Never assumed for ACP.
    pub const STEER: Caps = Caps(1 << 2);
    /// Queues a prompt sent while busy. Never assumed for ACP.
    pub const QUEUE: Caps = Caps(1 << 3);
    /// Can cancel a running turn.
    pub const INTERRUPT: Caps = Caps(1 << 4);
    /// Can reopen a native session after the process exits.
    pub const RESUME: Caps = Caps(1 << 5);
    /// Takes instructions at session start.
    pub const INSTRUCTIONS: Caps = Caps(1 << 6);
    /// May keep working after a turn ends (ACP v2 draft background work).
    pub const BACKGROUND_WORK: Caps = Caps(1 << 7);

    pub const fn empty() -> Caps {
        Caps(0)
    }

    pub const fn union(self, other: Caps) -> Caps {
        Caps(self.0 | other.0)
    }

    pub const fn contains(self, other: Caps) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn insert(&mut self, other: Caps) {
        self.0 |= other.0;
    }
}

impl std::ops::BitOr for Caps {
    type Output = Caps;
    fn bitor(self, rhs: Caps) -> Caps {
        self.union(rhs)
    }
}

impl fmt::Debug for Caps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = [
            (Caps::CHAT_TOOLS_HTTP, "chat_tools_http"),
            (Caps::CHAT_TOOLS_STDIO, "chat_tools_stdio"),
            (Caps::STEER, "steer"),
            (Caps::QUEUE, "queue"),
            (Caps::INTERRUPT, "interrupt"),
            (Caps::RESUME, "resume"),
            (Caps::INSTRUCTIONS, "instructions"),
            (Caps::BACKGROUND_WORK, "background_work"),
        ];
        let set: Vec<_> = names
            .iter()
            .filter(|(c, _)| self.contains(*c))
            .map(|(_, n)| *n)
            .collect();
        write!(f, "Caps({})", set.join("|"))
    }
}

/// What a live session turned out to be.
#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub caps: Caps,
    /// e.g. "acp/v1", "acp/v2-draft".
    pub protocol: Arc<str>,
    /// Agent-side session id, kept for resume.
    pub native_ref: Arc<str>,
    /// What the agent calls itself (`agentInfo` in ACP).
    pub agent_name: Option<Arc<str>>,
    /// Vendor extensions the agent advertised that we do not use (informational).
    pub unused_extensions: Vec<Arc<str>>,
    /// Which chat-tools transport was injected.
    pub chat_tools: ChatToolsTransport,
    /// The model the session runs, as the harness named it (`None` when it
    /// did not say).
    pub model: Option<Arc<str>>,
    /// The models the harness offered for this session (ACP session config
    /// options, Codex `model/list`). Empty when it offered none.
    pub models: Vec<ModelInfo>,
    /// Why the member's model could not be applied, if it could not (the
    /// session then runs the harness default). Shown as presence.
    pub model_note: Option<Arc<str>>,
}

impl SessionInfo {
    /// True when the session fell back to the harness default without naming
    /// the model it runs, because the requested model could not be applied
    /// (STRM-1081). The member then has no identified model for review
    /// gating: the configured model is not what answered.
    pub fn fell_back_to_default(&self) -> bool {
        self.model.as_deref().is_none_or(|m| m.trim().is_empty())
            && self
                .model_note
                .as_deref()
                .is_some_and(|note| note.to_ascii_lowercase().contains("default"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatToolsTransport {
    Http,
    StdioBridge,
    None,
}

/// Result of a cheap, side-effect-free availability check: no process spawn, no
/// session, no sign-in. It only says an agent is *plausibly* available; the
/// protocol version and capabilities are settled by `open`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    Plausible,
    Missing { why: Arc<str> },
}

/// Where the agent reaches our chat tools.
#[derive(Clone, Debug)]
pub struct ChatToolsEndpoint {
    /// `http://127.0.0.1:<port>/mcp`
    pub url: String,
    /// Bearer token scoped to this session; revoked when it closes.
    pub token: String,
    /// How to start the stdio bridge (`chaos-control mcp-bridge`), if available.
    pub bridge: Option<BridgeCommand>,
}

#[derive(Clone, Debug)]
pub struct BridgeCommand {
    pub command: PathBuf,
    pub args: Vec<String>,
}

/// Where adapter events go. Cheap to clone.
#[derive(Clone)]
pub struct EventSink(Arc<dyn Fn(AgentEvent) + Send + Sync>);

impl EventSink {
    pub fn new(f: impl Fn(AgentEvent) + Send + Sync + 'static) -> Self {
        EventSink(Arc::new(f))
    }

    pub fn emit(&self, event: AgentEvent) {
        (self.0)(event)
    }
}

impl fmt::Debug for EventSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EventSink")
    }
}

pub struct OpenSession {
    pub agent: MemberId,
    pub channel: ChannelId,
    pub handle: Arc<str>,
    pub cwd: PathBuf,
    pub chat_tools: ChatToolsEndpoint,
    pub events: EventSink,
    pub approval_broker: Option<Arc<dyn crate::approval::ApprovalBroker>>,
    /// Built-in + user-added protected paths for this project (STRM-922).
    /// Shared with the host so user additions apply to open sessions.
    pub protected_paths: crate::protected_paths::ProtectedPathsHandle,
    /// The project of `channel`, when known. Carried into approval request
    /// context so the broker can resolve the execution mode's project scope
    /// (STRM-920 slice 1).
    pub project: Option<crate::types::ProjectId>,
}

/// The kinds of option an agent offers on a permission request, across
/// protocol versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionKind {
    AllowOnce,
    AllowAlways,
    Other,
}

/// The option Chaos Control auto-answers for safe-path read/search permission
/// requests (ACP and V2, STRM-922): the agent is answered at once with its
/// own allow option. Allow-once wins over allow-always, which can write a
/// lasting rule into the agent's settings.
/// `None` when no allow option is offered or recognised, so an unfamiliar
/// provider's option vocabulary fails closed instead of answering its first
/// option blind — that option may be a lasting allow, and a harness-side
/// lasting allow would run later reads without ever reaching CC (STRM-1095).
/// Approval-required non-read requests are never auto-allowed: on ACP they
/// are surfaced to the user through the approval broker; on V2 they are
/// CC-mediated.
pub fn auto_allow(options: &[OptionKind]) -> Option<usize> {
    options
        .iter()
        .position(|k| *k == OptionKind::AllowOnce)
        .or_else(|| options.iter().position(|k| *k == OptionKind::AllowAlways))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentErrorKind {
    /// The agent needs a sign-in. Retrying will not help.
    Auth,
    /// Could not start the process.
    Spawn,
    /// The agent answered, but not with something we can use.
    Protocol,
    /// The connection broke.
    Transport,
    /// Permanent configuration problem (for example the selected model is
    /// unavailable). Retrying the same request will not help, so surface it
    /// immediately instead of waiting for the failure threshold.
    Configuration,
    /// The agent has run out of usage/quota (usage limit, credits, 429).
    /// It is a named state of its own (STRM-1076): the roster says "out of
    /// usage" (with a reset hint when the harness gives one), one notice is
    /// posted, and an ordinary ping retries it.
    Quota,
}

#[derive(Clone, Debug)]
pub struct AgentError {
    pub kind: AgentErrorKind,
    pub message: Arc<str>,
}

impl AgentError {
    pub fn new(kind: AgentErrorKind, message: impl Into<Arc<str>>) -> Self {
        AgentError {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for AgentError {}

/// How a turn ended, normalised across protocols.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Refused,
    MaxTokens,
    Other(Arc<str>),
}

/// Content-free classification for the CLI log. Provider titles, arbitrary
/// names and arguments never cross this boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolActivity {
    Read,
    Edit,
    Search,
    Execute,
    Fetch,
    Other,
}

impl ToolActivity {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Search => "search",
            Self::Execute => "execute",
            Self::Fetch => "fetch",
            Self::Other => "other",
        }
    }

    /// Content-free presence label for [`AgentEvent::Activity`]. Never
    /// includes provider tool names, titles or arguments.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Read => "reading a file",
            Self::Edit => "editing files",
            Self::Search => "searching",
            Self::Execute => "running a command",
            Self::Fetch => "fetching data",
            Self::Other => "using a tool",
        }
    }
}

/// Normalised events out of a session. No token deltas: text is collected by
/// the adapter and handed over once, at turn end.
#[derive(Clone, Debug)]
pub enum AgentEvent {
    /// The adapter's delivery-accepted point for `turn` (see the module docs).
    Accepted { turn: BatchId },
    /// Coarse activity ("Running tests"). Presence only, never the chat.
    Activity { label: Arc<str> },
    /// Observed tool activity, separate from free-form UI presence.
    ToolActivity { turn: BatchId, kind: ToolActivity },
    /// Harness-reported session-level usage snapshot (context window, cost,
    /// cumulative total).
    SessionUsage(SessionUsageUpdate),
    /// Harness-reported token usage for one model call.
    ModelCallUsage(ModelCallUsage),
    /// The harness compacted the session's context (STRM-1077): the
    /// conversation it was carrying was replaced by whatever the harness kept.
    /// Emitted once per completed compaction; the engine also raises it from
    /// a collapsing context-usage count when the harness reports no compaction.
    ContextCompacted,
    /// The turn finished. `final_text` is the agent's last assistant text, a
    /// fallback-reply candidate; it is never posted on its own.
    TurnEnded {
        turn: BatchId,
        outcome: TurnOutcome,
        final_text: Arc<str>,
    },
    /// The turn could not finish.
    TurnFailed {
        turn: BatchId,
        accepted: bool,
        error: AgentError,
    },
    /// The agent process or connection is gone. Sent after `TurnFailed` for a
    /// turn that was in flight.
    Exited { error: Option<Arc<str>> },
}

pub trait AgentSession: Send + Sync {
    fn info(&self) -> &SessionInfo;
    /// Hands one prompt to the agent as a new turn (see the delivery contract).
    fn deliver(&self, turn: BatchId, prompt: Arc<str>) -> BoxFuture<'_, Result<(), AgentError>>;
    /// Asks the agent to stop the running turn.
    fn interrupt(&self) -> BoxFuture<'_, Result<(), AgentError>>;
    /// Closes politely and ends the process.
    fn close(&self) -> BoxFuture<'_, ()>;
}

pub trait AgentAdapter: Send + Sync {
    /// Human-readable, for logs and tooltips ("acp: npx claude-agent-acp").
    fn describe(&self) -> String;
    /// Cheap and side-effect free (see [`Probe`]).
    fn probe(&self) -> BoxFuture<'_, Probe>;
    /// Starts a session: negotiates the protocol, injects chat tools.
    fn open(&self, req: OpenSession) -> BoxFuture<'_, Result<Arc<dyn AgentSession>, AgentError>>;
    /// Asks the harness which models it offers, without joining any chat:
    /// for ACP a throwaway `session/new` (no chat tools) that is closed at
    /// once, for Codex `model/list`. Spawns a process, so the host only
    /// calls it when the user opens the model picker, and caches the answer.
    /// `None` when this adapter cannot list models.
    fn list_models(
        &self,
        cwd: PathBuf,
    ) -> BoxFuture<'_, Option<Result<Vec<ModelInfo>, AgentError>>> {
        let _ = cwd;
        Box::pin(async { None })
    }
}

/// Harness wording that means the agent has run out of usage/quota, rather
/// than a crash or a transient transport failure (STRM-1076). Generic rate
/// limit wording is deliberately excluded: a 429 that does not name a quota
/// condition stays on the bounded-backoff transport path.
pub(crate) fn quota_like(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    const PHRASES: &[&str] = &[
        "usage limit",
        "usage_limit",
        "usagelimit",
        "out of usage",
        "free-limit",
        "free limit",
        "used up",
        "run out of",
        "out of tokens",
        "pay-as-you-go",
    ];
    if PHRASES.iter().any(|p| m.contains(p)) {
        return true;
    }
    // Single words are matched as whole tokens: "quotation" contains "quota"
    // and "accreditation" contains "credit"; harnesses say "quota exceeded",
    // "out of credits", "your plan's usage", "upgrade your plan", etc.
    m.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| {
        matches!(
            word,
            "quota" | "quotas" | "credit" | "credits" | "plan" | "plans"
        )
    })
}

/// The reset time a quota error mentions ("resets 2027-01-01 00:00 UTC",
/// "reset at 14:00", "reset time: ..."), clipped for the presence line.
/// `None` when the harness gives no reset hint.
pub(crate) fn quota_reset_hint(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("reset") {
        let at = search_from + rel;
        search_from = at + "reset".len();
        if at > 0
            && lower[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            continue;
        }
        let mut rest = &message[search_from..];
        if rest.starts_with('s') || rest.starts_with('S') {
            rest = &rest[1..];
        }
        if let Some(stripped) = rest.strip_prefix(" time") {
            rest = stripped;
        }
        rest = rest.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ':' | '=' | '-' | '—' | '·' | ',' | '"')
        });
        for prefix in ["at ", "on ", "At ", "On "] {
            if let Some(stripped) = rest.strip_prefix(prefix) {
                rest = stripped;
                break;
            }
        }
        let end = rest
            .find(['.', ';', '\n', ')', ',', '|', '"'])
            .unwrap_or(rest.len());
        let hint: String = rest[..end].trim().chars().take(60).collect();
        if !hint.is_empty() {
            return Some(hint);
        }
    }
    None
}

/// Where a member's model choice ended up, for `SessionInfo`.
pub(crate) fn model_outcome(
    wanted: Option<&str>,
    offered: &[ModelInfo],
    applied: Result<(), String>,
) -> Option<Arc<str>> {
    let wanted = wanted?;
    if !offered.is_empty() && !offered.iter().any(|m| m.id.as_deref() == Some(wanted)) {
        return Some(Arc::from(format!(
            "this harness doesn't offer {wanted} now; running its default"
        )));
    }
    match applied {
        Ok(()) => None,
        Err(e) => Some(Arc::from(format!(
            "couldn't switch to {wanted} ({e}); running the harness default"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{OptionKind::*, auto_allow, quota_like, quota_reset_hint};

    #[test]
    fn auto_allow_prefers_allow_once_then_allow_always_and_fails_closed() {
        assert_eq!(auto_allow(&[Other, AllowAlways, AllowOnce]), Some(2));
        assert_eq!(auto_allow(&[Other, AllowAlways]), Some(1));
        assert_eq!(auto_allow(&[AllowOnce]), Some(0));
        // No recognised allow kind: never answer the first option blind
        // (it may be a lasting allow); fail closed instead (STRM-1095).
        assert_eq!(auto_allow(&[Other, Other]), None);
        assert_eq!(auto_allow(&[Other]), None);
        assert_eq!(auto_allow(&[]), None);
    }

    #[test]
    fn quota_wording_is_recognised_without_matching_ordinary_prose() {
        assert!(quota_like("usage limit reached"));
        assert!(quota_like("Free usage limit reached."));
        assert!(quota_like("quota exhausted"));
        assert!(quota_like("out of credits"));
        assert!(quota_like(
            "Your plan's monthly included Vibe usage is used up"
        ));
        assert!(quota_like("upgrade your plan"));
        assert!(!quota_like("model overloaded"));
        assert!(!quota_like("this explanation is harmless"));
        assert!(!quota_like("Authentication required"));
        assert!(!quota_like("quotation is not an error"));
        assert!(!quota_like("rate limit exceeded"));
        assert!(!quota_like("HTTP 429: too many requests"));
    }

    #[test]
    fn quota_reset_hint_extracts_the_harness_reset_time() {
        assert_eq!(
            quota_reset_hint(
                "Your plan's monthly included Vibe usage is used up · resets 2027-01-01 00:00 UTC. Enable pay-as-you-go."
            )
            .as_deref(),
            Some("2027-01-01 00:00 UTC")
        );
        assert_eq!(
            quota_reset_hint("usage limit reached; reset at 14:00").as_deref(),
            Some("14:00")
        );
        assert_eq!(
            quota_reset_hint("quota exceeded, reset time: tomorrow").as_deref(),
            Some("tomorrow")
        );
        assert_eq!(quota_reset_hint("usage limit reached"), None);
    }
}
