//! The in-process runtime: one actor task owns the [`Engine`], the agent
//! sessions and the chat MCP server, behind the cloneable [`Core`] handle.
//!
//! The handle is the API boundary that could later move behind a daemon: every
//! call is a message to the actor, every answer comes back on a channel, and UI
//! updates arrive as [`CoreEvent`]s.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::future::BoxFuture;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    adapter::*,
    approval::{
        ApprovalBroker, ApprovalBrokerError, ApprovalChoices, ApprovalDecision,
        ApprovalDecisionKind, ApprovalId, ApprovalOperation, ApprovalOutcome, ApprovalOutcomeState,
        ApprovalProvider, ApprovalRequest, ApprovalResolution, ApprovalScope, GRANT_ALWAYS,
        GRANT_ONCE, GRANT_SESSION, next_request_id,
    },
    approval_rules::{self, ApprovalRule, RuleAction, RuleDecision, RuleHit, RuleScope, RuleSpec},
    engine::{
        AgentStatus, CLAIM_TTL_MS, CoreEvent, Dispatch, DispatchRefresh, Effect, Engine, PostError,
        PostRequest, Reacted, StanceRequest,
    },
    execution_mode::{ExecutionMode, ModeChange, ModeOverride, ModeScope, OperationKind},
    lifecycle::{
        ContextRefresh, ControlOutcome, DeliveryDecision, InterruptOutcome, LifecycleScope,
        LifecycleState, MembershipState, RefreshOutcome, SleepApplied,
    },
    mcp::{self, Scope, Tokens},
    policy::Policy,
    protected_paths::{ProtectedPaths, ProtectedPathsHandle, ProtectedPathsView},
    reaction::PingAnswers,
    store::{OpenError, Store},
    types::*,
};

// ---------- clock ----------

/// The runtime's only source of time. Tests use [`ManualClock`].
pub trait Clock: Send + Sync {
    fn now(&self) -> Millis;
    fn sleep_until(&self, deadline: Millis) -> BoxFuture<'static, ()>;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Millis {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as Millis)
            .unwrap_or_default()
    }

    fn sleep_until(&self, deadline: Millis) -> BoxFuture<'static, ()> {
        let wait = deadline.saturating_sub(self.now());
        Box::pin(tokio::time::sleep(std::time::Duration::from_millis(wait)))
    }
}

/// A clock that only moves when told to.
pub struct ManualClock {
    now: watch::Sender<Millis>,
}

impl ManualClock {
    pub fn new(start: Millis) -> Arc<Self> {
        Arc::new(ManualClock {
            now: watch::channel(start).0,
        })
    }

    pub fn advance(&self, ms: Millis) {
        self.now.send_modify(|t| *t += ms);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Millis {
        *self.now.borrow()
    }

    fn sleep_until(&self, deadline: Millis) -> BoxFuture<'static, ()> {
        let mut rx = self.now.subscribe();
        Box::pin(async move {
            let _ = rx.wait_for(|t| *t >= deadline).await;
        })
    }
}

// ---------- config ----------

/// Default preflight floor: when the volume holding the project (or the data
/// directory) has less than this much free space, the room holds new work and
/// warns once (STRM-1082).
pub const DEFAULT_DISK_FLOOR_BYTES: u64 = 256 * 1024 * 1024;

/// Returns the bytes available to the current user on the volume holding
/// `path`; `None` when it cannot be determined (treated as "do not block").
pub type DiskFreeProbe = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

#[cfg(unix)]
fn system_disk_free(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let bytes = st.f_bavail as u128 * st.f_frsize as u128;
    Some(bytes.min(u64::MAX as u128) as u64)
}

#[cfg(not(unix))]
fn system_disk_free(_path: &Path) -> Option<u64> {
    None
}

pub struct HostConfig {
    /// SQLite file; `None` for an in-memory database.
    pub db: Option<PathBuf>,
    pub policy: Policy,
    /// Where the chat MCP server listens (port 0 = ephemeral).
    pub mcp_bind: SocketAddr,
    /// How agents can start the stdio bridge, if this process can be one.
    pub bridge: Option<BridgeCommand>,
    /// Working directory for agents that don't set their own.
    pub default_cwd: PathBuf,
    /// Harness/provider pairs with a live-verified execution-mode contract (STRM-920
    /// slice 1). Defaults to [`crate::execution_mode::LIVE_VERIFIED_PROVIDERS`]
    /// keys use `protocol:harness` (for example `acp_v1:codex`);
    /// anything not listed fails closed and modes have no effect on it.
    pub mode_verified_providers: Vec<String>,
    /// Preflight disk-space floor in bytes (0 disables the check; STRM-1082).
    /// When the project/data volume has less free space than this, dispatch is
    /// held (the queued batch stays pending), presence says so and one room
    /// notice is posted per channel episode.
    pub disk_floor_bytes: u64,
    /// Free-space probe (tests/diagnostics). `None` uses the OS `statvfs` on
    /// unix; unknown (`None`) never blocks.
    pub disk_free_probe: Option<DiskFreeProbe>,
}

impl Default for HostConfig {
    fn default() -> Self {
        HostConfig {
            db: None,
            policy: Policy::default(),
            mcp_bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            bridge: None,
            default_cwd: std::env::temp_dir(),
            mode_verified_providers: crate::execution_mode::LIVE_VERIFIED_PROVIDERS
                .iter()
                .map(|p| p.to_string())
                .collect(),
            disk_floor_bytes: DEFAULT_DISK_FLOOR_BYTES,
            disk_free_probe: None,
        }
    }
}

pub struct AgentSpec {
    pub handle: String,
    pub name: String,
    pub adapter: Arc<dyn AgentAdapter>,
    pub cwd: Option<PathBuf>,
    /// The agent's own list of reactions that answer a ping
    /// (`ping_answer_reactions` in `agents.json`); `None` uses the project's
    /// setting, then the default (see `Engine::ping_answers`).
    pub ping_answers: Option<PingAnswers>,
}

/// What happened when deleting a project (STRM-952).
///
/// `Err` from [`Core::delete_project`] means deletion did not happen (for
/// example the last-project guard or a catalog error). Once the catalog
/// deletion commits, a failure to remove the project's data directory is
/// reported here as [`DeleteProjectOutcome::DeletedWithCleanupError`] so
/// callers still reconcile the now-deleted project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteProjectOutcome {
    /// The project did not exist; nothing changed.
    NotFound,
    /// Catalog rows, runtime state and data directory were deleted.
    Deleted,
    /// Catalog rows and runtime state were deleted, but removing the
    /// project's data directory failed. The message is the filesystem error.
    DeletedWithCleanupError(String),
}

impl DeleteProjectOutcome {
    /// Whether the project's catalog rows and runtime state were deleted.
    pub fn deleted(&self) -> bool {
        !matches!(self, Self::NotFound)
    }

    /// The post-commit filesystem cleanup error, if there was one.
    pub fn cleanup_error(&self) -> Option<&str> {
        match self {
            Self::DeletedWithCleanupError(error) => Some(error),
            _ => None,
        }
    }
}

/// Why a human's display name couldn't also become their `@` alias.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AliasRefusal {
    /// The name is empty.
    Empty,
    /// The name is longer than a mention token may be.
    TooLong,
    /// The name isn't a whole mention token (it has spaces, punctuation, ...).
    NotAToken,
    /// The name is one of the broadcast words (`everyone`, `here`, `channel`).
    Reserved,
    /// Someone else's handle or nickname already reaches this name.
    Taken,
}

impl From<crate::policy::NicknameShape> for AliasRefusal {
    fn from(shape: crate::policy::NicknameShape) -> Self {
        match shape {
            crate::policy::NicknameShape::Empty => AliasRefusal::Empty,
            crate::policy::NicknameShape::TooLong => AliasRefusal::TooLong,
            crate::policy::NicknameShape::NotAToken => AliasRefusal::NotAToken,
            crate::policy::NicknameShape::Reserved => AliasRefusal::Reserved,
        }
    }
}

/// The member and how their display name reaches people after a rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HumanIdentity {
    pub member: Member,
    /// The nickname that currently stands in for the display name, when it is
    /// not the handle. On a refusal this is the alias kept from an earlier
    /// name, if there was one.
    pub alias: Option<Arc<str>>,
    /// `Some` when this display name couldn't become an alias. The name is
    /// still saved; `@handle` always works and `alias` (when present) is the
    /// older token that was kept.
    pub refused: Option<AliasRefusal>,
}

// ---------- handle ----------

type EngineFn = Box<dyn FnOnce(&mut Engine, Millis) + Send>;

enum Cmd {
    Engine(EngineFn),
    /// An HTTP MCP tool call: carries the session's `Scope` so the actor
    /// rejects calls from retired or superseded session epochs.
    McpTool {
        scope: Scope,
        name: String,
        args: Value,
        /// Host-computed local-git merged verdict for a `chat_claim`
        /// completion (STRM-1079); `None` for every other tool call.
        claim_merged: Option<bool>,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Preflight for a side-effecting chat tool before it asks for approval:
    /// whether `scope` still names a live session and a channel member, so a
    /// retired session or outsider is rejected without prompting (STRM-923).
    ToolScopeCheck {
        scope: Scope,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Plans a `chat_worktree` call for a session scope. Carries the
    /// epoch so a call admitted under a closed or replaced session is
    /// rejected before any git runs (STRM-692 review).
    WorktreePlan {
        scope: Scope,
        remove: bool,
        force: bool,
        reply: oneshot::Sender<Result<crate::engine::WorktreePlanOutcome, PostError>>,
    },
    /// Applies a completed git operation and invalidates a changed selection
    /// before the actor can process another dispatch.
    WorktreeApply {
        scope: Scope,
        plan: crate::engine::WorktreePlan,
        created: bool,
        reply: oneshot::Sender<Result<crate::engine::WorktreeOutcome, PostError>>,
    },
    AddAgent {
        spec: AgentSpec,
        channel: ChannelId,
        reply: oneshot::Sender<Result<Member, String>>,
    },
    Opened {
        agent: MemberId,
        channel: ChannelId,
        epoch: u64,
        result: Result<Arc<dyn AgentSession>, AgentError>,
    },
    Event {
        agent: MemberId,
        channel: ChannelId,
        epoch: u64,
        event: AgentEvent,
    },
    DeliverFailed {
        agent: MemberId,
        channel: ChannelId,
        epoch: u64,
        batch: BatchId,
        error: AgentError,
    },
    Interrupt {
        agent: MemberId,
        channel: ChannelId,
    },
    /// Scoped interruption with an observable per-session result.
    InterruptScoped {
        agent: MemberId,
        channels: Vec<ChannelId>,
        fallback_close: bool,
        reply: oneshot::Sender<Vec<(ChannelId, InterruptOutcome)>>,
    },
    /// Closes idle sessions after a user forced the agent to sleep. Any
    /// opening session is invalidated; its eventual result closes as stale.
    RetireSessions {
        agent: MemberId,
        channels: Vec<ChannelId>,
        reply: oneshot::Sender<()>,
    },
    /// Startup recovery has registered every agent it is going to register.
    /// Dispatches held while the roster was being built are released now, and
    /// later dispatches for an unknown agent fail as before.
    RosterReady {
        reply: oneshot::Sender<()>,
    },
    /// A session was closed as the fallback for an interrupt the integration
    /// could not confirm. Drop the owned slot and settle the killed turn so a
    /// later message can reconnect instead of waiting on a dead session.
    SlotClosed {
        agent: MemberId,
        channel: ChannelId,
        epoch: u64,
        /// The batch in flight when the interrupt started; a fallback close
        /// settles exactly that one (see `Engine::settle_interrupted`).
        batch: Option<BatchId>,
    },
    /// A high-priority runtime instruction, sent straight to a live session.
    /// It deliberately bypasses the message graph: no batch, no obligation, no
    /// chat message, and no claim that the agent complied.
    DeliverInstruction {
        agent: MemberId,
        channel: ChannelId,
        prompt: Arc<str>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// The synthetic re-orientation prompt could not be delivered (STRM-1077).
    ReorientFailed {
        agent: MemberId,
        channel: ChannelId,
    },
    RemoveMember {
        project: ProjectId,
        member: MemberId,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Deletes or forgets a project and retires its host sessions before the
    /// broker publishes the reduced mode overrides (STRM-920).
    DeleteProject {
        id: ProjectId,
        forget_empty: bool,
        reply: oneshot::Sender<Result<DeleteProjectOutcome, String>>,
    },
    /// Retries held dispatches whose batch could not be read at release.
    /// Sent by the host itself after a backoff (STRM-850).
    RevalidateDispatches {
        attempt: u32,
        /// The retry sequence that scheduled this attempt. Only the current
        /// sequence acts; a timer from one that was replaced is ignored
        /// (STRM-856).
        sequence: u64,
    },
    /// How many dispatches the host is holding (waiting for their agent to
    /// register, for a batch read, or for a sleeping agent). For tests.
    HeldDispatches {
        reply: oneshot::Sender<usize>,
    },
    /// How many revalidation passes the host has run. For tests.
    RevalidationPasses {
        reply: oneshot::Sender<u64>,
    },
    /// Stops the actor after closing sessions and finishing held removals.
    /// Re-enters itself after each awaited stage so the actor keeps answering
    /// engine checks; every stage logs its counts (#207).
    Shutdown(oneshot::Sender<()>),
    /// Replaces the project's user-added protected path entries and updates
    /// live sessions' shared policy handle (STRM-922).
    SetProtectedPaths {
        project: ProjectId,
        entries: Option<Vec<String>>,
        reply: oneshot::Sender<Result<ProtectedPaths, String>>,
    },
    /// Appends one user entry to the project's protected path list.
    AddProtectedPath {
        project: ProjectId,
        entry: String,
        reply: oneshot::Sender<Result<ProtectedPaths, String>>,
    },
}

/// A model member to add (or re-register at startup): which model, through
/// which harness, and the adapter that harness gets for it.
pub struct MemberSpec {
    pub harness: String,
    /// The harness's model id; `None` runs its default model.
    pub model: Option<String>,
    pub model_name: String,
    pub adapter: Arc<dyn AgentAdapter>,
    pub cwd: Option<PathBuf>,
}

/// Cheap, cloneable handle to the runtime.
#[derive(Clone)]
pub struct Core {
    tx: mpsc::UnboundedSender<Cmd>,
    mcp_url: Arc<str>,
    tokens: Arc<Tokens>,
    approvals: Arc<RuntimeApprovalBroker>,
    /// The tokio runtime core was started on. Anything that touches a
    /// harness (process spawns, pipes, timers, `tokio::spawn`) runs here,
    /// never in the caller's future: the app awaits core from GPUI's
    /// executor, which is not a tokio runtime, and tokio I/O polled there
    /// panics ("there is no reactor running").
    rt: tokio::runtime::Handle,
    worktree_operations: Arc<tokio::sync::Mutex<()>>,
}

const GONE: &str = "chaos-control core has stopped";

/// How many times a held dispatch whose batch could not be read at release is
/// retried before it is left queued for a later roster release (STRM-850).
const REVALIDATION_MAX_ATTEMPTS: u32 = 8;

/// Backoff between held-dispatch revalidations: 250ms, 500ms, 1s, ... 30s.
fn revalidation_delay(attempt: u32) -> std::time::Duration {
    let millis = 250u64.saturating_mul(1u64 << attempt.min(7));
    std::time::Duration::from_millis(millis.min(30_000))
}

/// Why [`Core::start`] failed.
#[derive(Debug)]
pub enum StartError {
    /// The database was written by a newer build. It was left untouched, and
    /// the app should say so rather than run without it.
    NewerData(OpenError),
    Other(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::NewerData(e) => write!(f, "{e}"),
            StartError::Other(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for StartError {}

impl From<String> for StartError {
    fn from(e: String) -> Self {
        StartError::Other(e)
    }
}

struct PendingApproval {
    request: ApprovalRequest,
    decision: oneshot::Sender<ApprovalDecision>,
}

pub(crate) struct RuntimeApprovalBroker {
    events: mpsc::UnboundedSender<CoreEvent>,
    engine_tx: Option<mpsc::UnboundedSender<Cmd>>,
    clock: Arc<dyn Clock>,
    /// Pending requests, keyed by their CC-assigned id. Protected by its own
    /// lock. `closed_scopes` is intentionally stored inside the same logical
    /// region: checking and inserting into `pending` must observe `closed_scopes`
    /// atomically, so both are protected by this single lock.
    ///
    /// A scope `(provider, session_id)` present in `closed_scopes` means
    /// the session has retired and no new requests from it may be registered;
    /// any that arrive after the scope closes are immediately fail-closed and
    /// recorded as `NotSent` so they cannot replay later.
    pending: std::sync::Mutex<PendingState>,
    /// Outcome bookkeeping, protected by one lock so checking, claiming, and
    /// recording an outcome are atomic. The first recorded outcome for an id
    /// is final; later writes are ignored.
    outcomes: std::sync::Mutex<OutcomeState>,
    /// CC-owned approval rules (STRM-925), loaded from the store at start and
    /// kept in step with every add/remove/session retirement.
    rules: std::sync::Mutex<Vec<ApprovalRule>>,
    /// Execution-mode overrides (STRM-920 slice 1), loaded from the store at
    /// start and kept in step with every human mode change. Read per request
    /// so a mode change applies to new requests only.
    mode_overrides: std::sync::Mutex<Vec<ModeOverride>>,
    /// Providers with a live-verified mode contract (STRM-920 slice 1), from
    /// the host config. Anything not listed fails closed: modes have no
    /// effect on its requests.
    mode_verified_providers: Vec<String>,
}

/// What auto-decided an approval request: a stored rule (STRM-925) or the
/// execution mode (STRM-920 slice 1). Rules keep their decision in every
/// mode; the mode only auto-allows grantable requests no rule decided.
enum AutoDecision {
    Rule(Box<ApprovalRule>),
    Mode(ExecutionMode),
}

/// State protected by `RuntimeApprovalBroker::outcomes`.
#[derive(Default)]
struct OutcomeState {
    outcomes: HashMap<ApprovalId, crate::approval::ApprovalOutcome>,
    /// Ids whose outcome write failed. They still block replay in this
    /// process, but are not published as recorded outcomes: a restart cannot
    /// recover them, so nothing should claim they were stored.
    unpersisted: HashSet<ApprovalId>,
    /// Ids with an in-flight `record_outcome` persist. Claims the first writer
    /// before it awaits the engine so a concurrent duplicate cannot race it.
    recording: HashSet<ApprovalId>,
    /// Requests auto-decided by a stored rule. They never enter the pending
    /// table, so this keeps a same-process replay from reopening them.
    auto_resolved: HashSet<ApprovalId>,
}

/// State protected by `RuntimeApprovalBroker::pending`.
struct PendingState {
    requests: HashMap<ApprovalId, PendingApproval>,
    /// Retired provider sessions: `(provider, session_id)`. Once a scope
    /// enters this set it never leaves; any new request from a closed scope is
    /// immediately rejected and recorded `NotSent` so it cannot replay
    /// (STRM-867).
    closed_scopes: HashSet<(ApprovalProvider, Arc<str>)>,
    /// Retired channels whose project was deleted/forgotten. A request still
    /// carrying one of these channel ids is rejected even if its provider
    /// session was never closed cleanly, so a late in-flight request cannot
    /// pick up a reduced mode override.
    closed_channels: HashSet<ChannelId>,
}

impl RuntimeApprovalBroker {
    #[cfg(test)]
    pub(crate) fn in_memory_for_tests(
        events: mpsc::UnboundedSender<CoreEvent>,
        clock: Arc<dyn Clock>,
        outcomes: HashMap<ApprovalId, crate::approval::ApprovalOutcome>,
    ) -> Self {
        Self::new(events, None, clock, outcomes)
    }

    fn new(
        events: mpsc::UnboundedSender<CoreEvent>,
        engine_tx: Option<mpsc::UnboundedSender<Cmd>>,
        clock: Arc<dyn Clock>,
        outcomes: HashMap<ApprovalId, crate::approval::ApprovalOutcome>,
    ) -> Self {
        Self {
            events,
            engine_tx,
            clock,
            pending: std::sync::Mutex::new(PendingState {
                requests: HashMap::new(),
                closed_scopes: HashSet::new(),
                closed_channels: HashSet::new(),
            }),
            outcomes: std::sync::Mutex::new(OutcomeState {
                outcomes,
                unpersisted: HashSet::new(),
                recording: HashSet::new(),
                auto_resolved: HashSet::new(),
            }),
            rules: std::sync::Mutex::new(Vec::new()),
            mode_overrides: std::sync::Mutex::new(Vec::new()),
            mode_verified_providers: crate::execution_mode::LIVE_VERIFIED_PROVIDERS
                .iter()
                .map(|p| p.to_string())
                .collect(),
        }
    }

    fn rules_snapshot(&self) -> Vec<ApprovalRule> {
        self.rules
            .lock()
            .map(|rules| rules.clone())
            .unwrap_or_default()
    }

    fn replace_rules(&self, rules: Vec<ApprovalRule>) {
        if let Ok(mut current) = self.rules.lock() {
            *current = rules;
        }
    }

    fn mode_overrides_snapshot(&self) -> Vec<ModeOverride> {
        self.mode_overrides
            .lock()
            .map(|overrides| overrides.clone())
            .unwrap_or_default()
    }

    pub(crate) fn replace_mode_overrides(&self, overrides: Vec<ModeOverride>) {
        if let Ok(mut current) = self.mode_overrides.lock() {
            *current = overrides;
        }
    }

    pub(crate) fn replace_mode_verified_providers(&mut self, providers: Vec<String>) {
        self.mode_verified_providers = providers;
    }

    /// The execution mode in effect for one request, and the harness's
    /// operation kind it carries. `None` when the provider has no
    /// live-verified mode contract (fail closed: modes have no effect), the
    /// request carries no kind, or an unclassified operation (command/fetch/
    /// unknown kind) exposed no target path at all — 922 cannot prove such an
    /// operation safe, so it keeps asking in every mode. Hard edges themselves
    /// are excluded earlier by `grants_apply_to`.
    fn mode_for_request(
        &self,
        request: &ApprovalRequest,
    ) -> Option<(ExecutionMode, OperationKind)> {
        let harness = request
            .context
            .as_ref()
            .and_then(|c| c.get("harness"))
            .and_then(|v| v.as_str());
        let verified_key = harness.map(|h| format!("{}:{}", request.provider.as_str(), h));
        if !self
            .mode_verified_providers
            .iter()
            .any(|p| verified_key.as_deref() == Some(p.as_str()))
        {
            return None;
        }
        let context = request.context.as_ref()?;
        let kind = context
            .get("operation_kind")
            .and_then(|v| v.as_str())
            .and_then(OperationKind::parse)?;
        if let Some(classification) = approval_rules::path_classification(request)
            && matches!(
                classification.reason,
                Some(crate::protected_paths::PathApprovalReason::UnclassifiedOperation)
            )
            && classification.targets.is_empty()
        {
            return None;
        }
        let project = context
            .get("project")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let mode = crate::execution_mode::resolve_mode(
            request.agent.0,
            request.channel.0,
            project.as_deref(),
            &self.mode_overrides_snapshot(),
        );
        Some((mode, kind))
    }

    /// Sends a persist of one card-created rule to the engine. Returns an
    /// error only when the runtime is gone (nothing was stored or queued).
    fn queue_persist_rule(&self, rule: ApprovalRule) -> Result<(), String> {
        let Some(tx) = &self.engine_tx else {
            return Ok(());
        };
        let f: EngineFn = Box::new(move |engine, _now| {
            if let Err(error) = engine.store_mut().insert_approval_rule(&rule) {
                chaos_log::log(
                    chaos_log::Level::Error,
                    "chaos-core.approval",
                    format!("approval rule persist failed: {error}"),
                );
            }
        });
        tx.send(Cmd::Engine(f))
            .map_err(|_| "core runtime is gone".to_string())
    }

    fn queue_delete_rule(&self, id: String) {
        let Some(tx) = &self.engine_tx else {
            return;
        };
        let f: EngineFn = Box::new(move |engine, _now| {
            if let Err(error) = engine.store_mut().delete_approval_rule(&id) {
                chaos_log::log(
                    chaos_log::Level::Error,
                    "chaos-core.approval",
                    format!("approval rule delete failed: {error}"),
                );
            }
        });
        let _ = tx.send(Cmd::Engine(f));
    }

    fn queue_rule_hit(&self, hit: RuleHit) {
        let Some(tx) = &self.engine_tx else {
            return;
        };
        let f: EngineFn = Box::new(move |engine, _now| {
            if let Err(error) = engine.record_approval_rule_hit(&hit) {
                chaos_log::log(
                    chaos_log::Level::Error,
                    "chaos-core.approval",
                    format!("approval rule hit persist failed: {error}"),
                );
            }
        });
        let _ = tx.send(Cmd::Engine(f));
    }

    /// Fail closed the pending requests accepted by `matches`. Called from
    /// session-level cleanup, so a failing session cannot answer requests that
    /// belong to another agent.
    fn cancel_matching(
        &self,
        matches: impl Fn(&ApprovalRequest) -> bool,
        resolution: ApprovalResolution,
    ) -> Result<(), ApprovalBrokerError> {
        let mut pending_state = self
            .pending
            .lock()
            .map_err(|_| ApprovalBrokerError::new("approval broker lock poisoned"))?;
        let ids: Vec<ApprovalId> = pending_state
            .requests
            .iter()
            .filter(|(_, entry)| matches(&entry.request))
            .map(|(id, _)| id.clone())
            .collect();
        let cancelled: Vec<_> = ids
            .into_iter()
            .filter_map(|id| {
                pending_state
                    .requests
                    .remove(&id)
                    .map(|entry| (id, entry.request, entry.decision))
            })
            .collect();
        drop(pending_state);
        for (id, request, decision) in cancelled {
            let decided_at = self.clock.now();
            let wait_ms = decided_at.saturating_sub(request.requested_at);
            chaos_log::log_with(
                chaos_log::Level::Warn,
                "chaos-core.approval",
                format_args!("approval resolved outcome={resolution:?} wait_ms={wait_ms}"),
                approval_log_context(&request),
            );
            decision
                .send(ApprovalDecision {
                    cc_request_id: id,
                    decision: ApprovalDecisionKind::NotResolved { resolution },
                    decided_at,
                    actor: None,
                })
                .map_err(|_| ApprovalBrokerError::new("approval request was already abandoned"))?;
        }
        Ok(())
    }

    fn resolve(&self, id: &ApprovalId, choice: &str) -> Result<(), String> {
        let mut pending_state = self
            .pending
            .lock()
            .map_err(|_| "approval broker lock poisoned".to_string())?;
        let request = pending_state
            .requests
            .get(id)
            .ok_or_else(|| format!("approval request {} is no longer pending", id.as_str()))?
            .request
            .clone();
        // Map the card/API choice to a provider-honored one-time choice and
        // decide whether a Chaos Control rule is remembered (STRM-925).
        let mut new_rule: Option<(RuleAction, RuleScope)> = None;
        let mapped: Arc<str> = if request.grantable {
            match choice {
                GRANT_ONCE => request
                    .choices
                    .allow_once_choice()
                    .ok_or_else(|| "provider offered no one-time allow choice".to_string())?,
                GRANT_SESSION => {
                    new_rule = Some((RuleAction::Allow, RuleScope::Session));
                    request
                        .choices
                        .allow_once_choice()
                        .ok_or_else(|| "provider offered no one-time allow choice".to_string())?
                }
                GRANT_ALWAYS => {
                    new_rule = Some((RuleAction::Allow, RuleScope::Agent));
                    request
                        .choices
                        .allow_once_choice()
                        .ok_or_else(|| "provider offered no one-time allow choice".to_string())?
                }
                other if request.choices.is_always_choice(other) => {
                    // A harness's own "always": CC remembers it as a rule and
                    // answers the harness with a one-time allow.
                    new_rule = Some((RuleAction::Allow, RuleScope::Agent));
                    request
                        .choices
                        .allow_once_choice()
                        .ok_or_else(|| "provider offered no one-time allow choice".to_string())?
                }
                other if request.choices.is_reject_always_choice(other) => {
                    new_rule = Some((RuleAction::Deny, RuleScope::Agent));
                    request
                        .choices
                        .reject_once_choice()
                        .unwrap_or_else(|| Arc::from(other))
                }
                other if request.choices.contains_choice(other) => Arc::from(other),
                other => {
                    return Err(format!("choice {other:?} is not valid for this approval"));
                }
            }
        } else {
            if choice == GRANT_ONCE || choice == GRANT_SESSION || choice == GRANT_ALWAYS {
                return Err("this request always asks: no session or lasting grant applies".into());
            }
            if !request.choices.contains_choice(choice) {
                return Err(format!("choice {choice:?} is not valid for this approval"));
            }
            if request.choices.is_always_choice(choice) {
                return Err(
                    "lasting grants are not available for this request: protected paths and side-effect gates always ask"
                        .into(),
                );
            }
            // CC owns the memory on this path too: a provider's lasting deny
            // is answered once with its one-time reject, never remembered by
            // the harness.
            if request.choices.is_reject_always_choice(choice) {
                request
                    .choices
                    .reject_once_choice()
                    .ok_or_else(|| "provider offered no one-time reject choice".to_string())?
            } else {
                Arc::from(choice)
            }
        };
        let decided_at = self.clock.now();
        let rule = match new_rule {
            Some((action, scope)) => {
                let spec = approval_rules::rule_spec_from_request(action, scope, &request)?;
                Some(spec.into_rule(decided_at))
            }
            None => None,
        };
        if let Some(rule) = &rule {
            // Queue the persist before taking the pending entry: if the
            // runtime is gone, refuse the choice instead of granting without
            // a record.
            self.queue_persist_rule(rule.clone())?;
        }
        let entry = pending_state
            .requests
            .remove(id)
            .ok_or_else(|| format!("approval request {} is no longer pending", id.as_str()))?;
        drop(pending_state);
        if let Some(rule) = &rule {
            if let Ok(mut rules) = self.rules.lock() {
                rules.push(rule.clone());
            }
            chaos_log::log_with(
                chaos_log::Level::Info,
                "chaos-core.approval",
                format_args!(
                    "approval grant stored rule={} action={} scope={}",
                    rule.id,
                    rule.action.as_str(),
                    rule.scope.as_str()
                ),
                approval_log_context(&request),
            );
        }
        chaos_log::log_with(
            chaos_log::Level::Info,
            "chaos-core.approval",
            format_args!(
                "approval decided outcome=selected wait_ms={}",
                decided_at.saturating_sub(entry.request.requested_at)
            ),
            approval_log_context(&entry.request),
        );
        entry
            .decision
            .send(ApprovalDecision {
                cc_request_id: id.clone(),
                decision: ApprovalDecisionKind::Selected { choice: mapped },
                decided_at,
                actor: None,
            })
            .map_err(|_| format!("approval request {} was already abandoned", id.as_str()))
    }

    fn cancel(&self, id: &ApprovalId) -> Result<(), String> {
        let pending = self
            .pending
            .lock()
            .map_err(|_| "approval broker lock poisoned".to_string())?
            .requests
            .remove(id)
            .ok_or_else(|| format!("approval request {} is no longer pending", id.as_str()))?;
        let decided_at = self.clock.now();
        chaos_log::log_with(
            chaos_log::Level::Warn,
            "chaos-core.approval",
            format_args!(
                "approval cancelled wait_ms={}",
                decided_at.saturating_sub(pending.request.requested_at)
            ),
            approval_log_context(&pending.request),
        );
        pending
            .decision
            .send(ApprovalDecision {
                cc_request_id: id.clone(),
                decision: ApprovalDecisionKind::NotResolved {
                    resolution: ApprovalResolution::Cancelled,
                },
                decided_at,
                actor: None,
            })
            .map_err(|_| format!("approval request {} was already abandoned", id.as_str()))
    }
}

fn approval_log_context(request: &ApprovalRequest) -> chaos_log::Context {
    let context = chaos_log::Context::new()
        .agent(request.agent)
        .channel(request.channel)
        .request(request.cc_request_id.as_str());
    match request.turn {
        Some(turn) => context.turn(turn),
        None => context,
    }
}

/// Provider key for approvals raised by Chaos Control's own chat MCP tools
/// (STRM-923). Distinct from harness adapter providers so a retired chat
/// session's closed scope never collides with a harness session.
const CHAT_MCP_PROVIDER: &str = "chat_mcp";

fn chat_mcp_provider() -> ApprovalProvider {
    ApprovalProvider::Other(Arc::from(CHAT_MCP_PROVIDER))
}

/// Scope key for one chat MCP session (agent x channel x epoch).
fn chat_mcp_session_id(agent: MemberId, channel: ChannelId, epoch: u64) -> Arc<str> {
    Arc::from(format!("agent:{agent}:channel:{channel}:epoch:{epoch}"))
}

fn chat_mcp_scope(agent: MemberId, channel: ChannelId, epoch: u64) -> ApprovalScope {
    ApprovalScope::new(
        chat_mcp_provider(),
        chat_mcp_session_id(agent, channel, epoch),
    )
}

async fn record_chat_tool_outcome(
    approvals: &RuntimeApprovalBroker,
    id: ApprovalId,
    state: ApprovalOutcomeState,
    provider_reply: Option<Value>,
    execution_effect: Option<Value>,
    error: Option<Arc<str>>,
) {
    let _ = approvals
        .record_outcome(ApprovalOutcome {
            cc_request_id: id,
            state,
            provider_reply,
            execution_effect,
            error,
            recorded_at: Some(approvals.clock.now()),
        })
        .await;
}

/// Asks the approval broker for a decision on a side-effecting chat tool call
/// (STRM-923). Returns the CC request id on an allow decision; any denial,
/// cancellation, correlation mismatch or broker failure records the matching
/// outcome and returns an error, so the caller never executes without an
/// explicit allow.
async fn request_chat_tool_approval(
    approvals: &RuntimeApprovalBroker,
    scope: Scope,
    name: &str,
    args: &Value,
) -> Result<ApprovalId, String> {
    let now = approvals.clock.now();
    let id = next_request_id(
        CHAT_MCP_PROVIDER,
        &chat_mcp_session_id(scope.agent, scope.channel, scope.epoch),
    );
    let (action, summary) = mcp::approval_operation(name, args);
    let request = ApprovalRequest {
        cc_request_id: id.clone(),
        provider: chat_mcp_provider(),
        provider_request_ref: Arc::from(name),
        session_id: chat_mcp_session_id(scope.agent, scope.channel, scope.epoch),
        agent: scope.agent,
        channel: scope.channel,
        turn: None,
        operation: ApprovalOperation {
            action: Arc::from(action),
            tool_name: Some(Arc::from(name)),
            summary: Some(Arc::from(summary)),
            arguments: Some(args.clone()),
            raw: None,
        },
        choices: ApprovalChoices::DecisionVocabulary {
            decisions: vec![Arc::from("reject"), Arc::from("once")],
            raw: None,
        },
        requested_at: now,
        context: Some(serde_json::json!({"epoch": scope.epoch})),
        grantable: false,
    };
    let decision = match approvals.request_decision(request).await {
        Ok(decision) => decision,
        Err(error) => {
            // A retired scope's `NotSent` is already recorded by the broker;
            // an already-resolved id keeps its first outcome.
            let message = error.message.as_ref();
            if !message.contains("already resolved") && !message.contains("retired") {
                record_chat_tool_outcome(
                    approvals,
                    id,
                    ApprovalOutcomeState::Failed,
                    None,
                    None,
                    Some(Arc::from(message)),
                )
                .await;
            }
            return Err(format!("approval failed: {error}"));
        }
    };
    if decision.cc_request_id != id {
        record_chat_tool_outcome(
            approvals,
            id,
            ApprovalOutcomeState::Failed,
            None,
            None,
            Some(Arc::from("approval decision correlation mismatch")),
        )
        .await;
        return Err("approval failed: decision correlation mismatch".into());
    }
    match decision.decision {
        ApprovalDecisionKind::Selected { choice } if choice.as_ref() == "once" => Ok(id),
        ApprovalDecisionKind::Selected { choice } if choice.as_ref() == "reject" => {
            record_chat_tool_outcome(
                approvals,
                id,
                ApprovalOutcomeState::Denied,
                Some(serde_json::json!({"choice": "reject"})),
                Some(serde_json::json!({"executed": false})),
                None,
            )
            .await;
            Err(format!("approval denied: {name} was rejected"))
        }
        ApprovalDecisionKind::Selected { .. } => {
            record_chat_tool_outcome(
                approvals,
                id,
                ApprovalOutcomeState::Failed,
                None,
                Some(serde_json::json!({"executed": false})),
                Some(Arc::from("invalid chat tool approval choice")),
            )
            .await;
            Err("approval failed: invalid choice".into())
        }
        ApprovalDecisionKind::NotResolved { resolution } => {
            let resolution_name = match resolution {
                ApprovalResolution::Lost => "lost",
                ApprovalResolution::Timeout => "timeout",
                ApprovalResolution::Disconnect => "disconnect",
                ApprovalResolution::Cancelled => "cancelled",
            };
            record_chat_tool_outcome(
                approvals,
                id,
                ApprovalOutcomeState::NotSent,
                None,
                Some(serde_json::json!({"executed": false})),
                Some(Arc::from(format!("approval unresolved: {resolution_name}"))),
            )
            .await;
            Err(format!("approval not granted: {resolution_name}"))
        }
    }
}

async fn check_tool_scope(tx: &mpsc::UnboundedSender<Cmd>, scope: Scope) -> Result<(), String> {
    let (reply, wait) = oneshot::channel();
    tx.send(Cmd::ToolScopeCheck { scope, reply })
        .map_err(|_| GONE.to_string())?;
    wait.await.map_err(|_| GONE.to_string())?
}

/// Runs a chat tool call on the actor (or the off-actor git path for
/// `chat_worktree`, or the claim-worktree tidy-up for `chat_claim`).
async fn execute_chat_tool(
    tx: &mpsc::UnboundedSender<Cmd>,
    rt: &tokio::runtime::Handle,
    operations: Arc<tokio::sync::Mutex<()>>,
    scope: Scope,
    name: String,
    args: Value,
) -> Result<Value, String> {
    // chat_worktree runs its git step off the actor (STRM-692 review):
    // plan/apply round-trips bookend a blocking git task instead of one
    // actor call.
    if name == "chat_worktree" {
        return run_worktree_tool(tx, rt, operations, scope, &args).await;
    }
    // STRM-1078: a claim ensures the claimant's worktree off the actor
    // first (the claim then snapshots its path), and the holder's
    // release or completion tidies it up afterwards. This is the one
    // path both the HTTP caller and the approval-gated caller share,
    // so the tidy-up lives here rather than at either call site.
    if name == "chat_claim" {
        let message = args
            .get("message_id")
            .and_then(Value::as_u64)
            .map(|id| MessageId(id as i64));
        let done = args.get("done").and_then(Value::as_bool).unwrap_or(false);
        let release = done || args.get("remove").and_then(Value::as_bool).unwrap_or(false);
        let normal = move |claim_merged: Option<bool>| async move {
            let (reply, wait) = oneshot::channel();
            tx.send(Cmd::McpTool {
                scope,
                name,
                args,
                claim_merged,
                reply,
            })
            .map_err(|_| GONE.to_string())?;
            wait.await.map_err(|_| GONE.to_string())?
        };
        return run_claim_tool(tx, rt, operations, scope, message, release, done, normal).await;
    }
    if name == "chat_refuse" {
        let message = args
            .get("message_id")
            .and_then(Value::as_u64)
            .map(|id| MessageId(id as i64));
        let (reply, wait) = oneshot::channel();
        tx.send(Cmd::McpTool {
            scope,
            name,
            args,
            claim_merged: None,
            reply,
        })
        .map_err(|_| GONE.to_string())?;
        let mut result = wait.await.map_err(|_| GONE.to_string())??;
        let freed = result
            .get("freed_claim")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let deduped = result
            .get("deduped")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if freed
            && !deduped
            && let Some(message) = message
            && let Ok(Some(prep)) = claim_prep(tx, scope.agent, message).await
            && prep.is_agent
        {
            let work_scope = if prep.channel == scope.channel {
                scope
            } else {
                Scope {
                    agent: scope.agent,
                    channel: prep.channel,
                    epoch: 0,
                }
            };
            let (removed, note) =
                remove_claim_worktree(tx, rt, operations, work_scope, prep.channel)
                    .await
                    .map_err(|e| e.to_string())?;
            if let Some(obj) = result.as_object_mut() {
                obj.insert("worktree_removed".into(), Value::Bool(removed));
                if let Some(note) = note {
                    obj.insert("worktree_note".into(), Value::String(note));
                }
            }
        }
        return Ok(result);
    }
    let (reply, wait) = oneshot::channel();
    tx.send(Cmd::McpTool {
        scope,
        name,
        args,
        claim_merged: None,
        reply,
    })
    .map_err(|_| GONE.to_string())?;
    wait.await.map_err(|_| GONE.to_string())?
}

/// Gates and runs a side-effecting chat tool: check the session is live,
/// ask the broker, execute only on an explicit allow, and record the outcome
/// (STRM-923).
async fn gated_chat_tool(
    approvals: &RuntimeApprovalBroker,
    tx: &mpsc::UnboundedSender<Cmd>,
    rt: &tokio::runtime::Handle,
    operations: Arc<tokio::sync::Mutex<()>>,
    scope: Scope,
    name: String,
    args: Value,
) -> Result<Value, String> {
    check_tool_scope(tx, scope).await?;
    let approval_id = request_chat_tool_approval(approvals, scope, &name, &args).await?;
    let result = execute_chat_tool(tx, rt, operations, scope, name, args).await;
    let (effect, error) = match &result {
        Ok(_) => (serde_json::json!({"executed": true}), None),
        Err(error) => (
            serde_json::json!({"executed": false, "error": error}),
            Some(Arc::from(error.as_str())),
        ),
    };
    record_chat_tool_outcome(
        approvals,
        approval_id,
        ApprovalOutcomeState::Allowed,
        Some(serde_json::json!({"choice": "once"})),
        Some(effect),
        error,
    )
    .await;
    result
}

impl ApprovalBroker for RuntimeApprovalBroker {
    fn request_decision(
        &self,
        mut request: ApprovalRequest,
    ) -> futures::future::BoxFuture<'_, Result<ApprovalDecision, ApprovalBrokerError>> {
        Box::pin(async move {
            let id = request.cc_request_id.clone();
            let provider = request.provider.as_str();
            let (decision, wait) = oneshot::channel();
            // Grant eligibility: protected paths (STRM-922), first-party
            // side-effect gates (STRM-923) and delegated work (STRM-744) always
            // ask; a grant also needs a concrete one-time allow choice to
            // answer the harness with.
            request.grantable = approval_rules::grants_apply_to(&request)
                && request.choices.allow_once_choice().is_some();
            let mut auto: Option<(AutoDecision, Arc<str>)> = None;
            let retired = {
                let mut pending_state = self
                    .pending
                    .lock()
                    .map_err(|_| ApprovalBrokerError::new("approval broker lock poisoned"))?;
                if pending_state.requests.contains_key(&id) {
                    return Err(ApprovalBrokerError::new(format!(
                        "approval request {} is already pending",
                        id.as_str()
                    )));
                }
                // Replay guard: an id that already resolved — user decision,
                // fail-closed cleanup, a rule auto-decision, an outcome
                // recovered from the store, or one whose store write failed —
                // must never reopen as a new request.
                let recorded = {
                    let outcomes = self
                        .outcomes
                        .lock()
                        .map_err(|_| ApprovalBrokerError::new("approval broker lock poisoned"))?;
                    outcomes.outcomes.contains_key(&id)
                        || outcomes.unpersisted.contains(&id)
                        || outcomes.recording.contains(&id)
                        || outcomes.auto_resolved.contains(&id)
                };
                if recorded {
                    return Err(ApprovalBrokerError::new(format!(
                        "approval request {} is already resolved",
                        id.as_str()
                    )));
                }
                // Closed-scope guard (STRM-867): a retired session must not
                // register new approvals. This is checked inside the pending
                // lock so the check and the insert are atomic with respect to
                // `cancel_pending_for`, which also holds this lock when it
                // marks the scope closed. A closed scope is fail-closed after
                // the lock is released and its `NotSent` outcome recorded.
                let scope_key = (request.provider.clone(), request.session_id.clone());
                if pending_state.closed_scopes.contains(&scope_key)
                    || pending_state.closed_channels.contains(&request.channel)
                {
                    true
                } else {
                    if request.grantable {
                        let rules = self.rules_snapshot();
                        // A stored rule governs the request even when it cannot
                        // be answered automatically (an ask rule, or a deny with
                        // no reject choice): the mode fallback must not take over
                        // a decision the rules reserved for a human.
                        let governed = match approval_rules::evaluate(&rules, &request) {
                            RuleDecision::Allow(rule) => {
                                if let Some(choice) = request.choices.allow_once_choice() {
                                    auto = Some((AutoDecision::Rule(Box::new(rule)), choice));
                                }
                                true
                            }
                            RuleDecision::Deny(rule) => {
                                if let Some(choice) = request.choices.reject_choice() {
                                    auto = Some((AutoDecision::Rule(Box::new(rule)), choice));
                                }
                                true
                            }
                            RuleDecision::Ask { rule } => rule.is_some(),
                        };
                        // STRM-920 slice 1: only when no stored rule governs the
                        // request may the execution mode auto-allow it. Rules
                        // win in every mode, and the mode only ever auto-allows
                        // requests `grants_apply_to` has already cleared of
                        // every hard edge (protected paths, side-effect chat
                        // gates, delegated work).
                        if !governed
                            && let Some((mode, kind)) = self.mode_for_request(&request)
                            && crate::execution_mode::mode_verdict(mode, kind)
                                == crate::execution_mode::ModeVerdict::Allow
                            && let Some(choice) = request.choices.allow_once_choice()
                        {
                            auto = Some((AutoDecision::Mode(mode), choice));
                        }
                    }
                    if let Some((source, _)) = &auto {
                        // The adapter records the provider outcome after
                        // replying (first recorder wins); `auto_resolved` keeps
                        // the replay guard closed in this process and the hit
                        // row persists which rule decided it (rules only).
                        let log = match source {
                            AutoDecision::Rule(rule) => format!(
                                "approval auto-decided rule={} action={}",
                                rule.id,
                                rule.action.as_str()
                            ),
                            AutoDecision::Mode(mode) => {
                                format!("approval auto-decided mode={}", mode.as_str())
                            }
                        };
                        chaos_log::log_with(
                            chaos_log::Level::Info,
                            "chaos-core.approval",
                            format_args!("{log}"),
                            approval_log_context(&request),
                        );
                        let mut outcomes = self.outcomes.lock().map_err(|_| {
                            ApprovalBrokerError::new("approval broker lock poisoned")
                        })?;
                        outcomes.auto_resolved.insert(id.clone());
                    } else {
                        pending_state.requests.insert(
                            id.clone(),
                            PendingApproval {
                                request: request.clone(),
                                decision,
                            },
                        );
                    }
                    false
                }
            };
            if retired {
                let error = format!(
                    "approval request {} rejected: session is retired",
                    id.as_str()
                );
                let _ = self
                    .record_outcome(ApprovalOutcome {
                        cc_request_id: id.clone(),
                        state: ApprovalOutcomeState::NotSent,
                        provider_reply: None,
                        execution_effect: None,
                        error: Some(Arc::from(error.as_str())),
                        recorded_at: Some(self.clock.now()),
                    })
                    .await;
                chaos_log::log_with(
                    chaos_log::Level::Warn,
                    "chaos-core.approval",
                    format_args!("approval request rejected: session retired provider={provider}"),
                    approval_log_context(&request),
                );
                return Err(ApprovalBrokerError::new(error));
            }
            if let Some((source, choice)) = auto {
                let decided_at = self.clock.now();
                let actor = match &source {
                    AutoDecision::Rule(rule) => {
                        self.queue_rule_hit(RuleHit {
                            cc_request_id: id.as_str().to_string(),
                            rule_id: rule.id.clone(),
                            action: rule.action,
                            decided_at,
                        });
                        format!("rule:{}", rule.id)
                    }
                    AutoDecision::Mode(mode) => format!("mode:{}", mode.as_str()),
                };
                return Ok(ApprovalDecision {
                    cc_request_id: id,
                    decision: ApprovalDecisionKind::Selected { choice },
                    decided_at,
                    actor: Some(Arc::from(actor)),
                });
            }
            chaos_log::log_with(
                chaos_log::Level::Info,
                "chaos-core.approval",
                format_args!("approval requested provider={provider}"),
                approval_log_context(&request),
            );
            if self
                .events
                .send(CoreEvent::ApprovalRequested(Box::new(request)))
                .is_err()
            {
                self.pending
                    .lock()
                    .map_err(|_| ApprovalBrokerError::new("approval broker lock poisoned"))?
                    .requests
                    .remove(&id);
                return Err(ApprovalBrokerError::new("approval event receiver is gone"));
            }
            let result = wait.await.map_err(|_| {
                ApprovalBrokerError::new("approval request was abandoned before resolution")
            });
            if let Ok(mut pending_state) = self.pending.lock() {
                pending_state.requests.remove(&id);
            }
            result
        })
    }

    fn record_outcome(
        &self,
        outcome: crate::approval::ApprovalOutcome,
    ) -> futures::future::BoxFuture<'_, Result<(), ApprovalBrokerError>> {
        Box::pin(async move {
            // First writer wins: an outcome already recorded (or claimed by a
            // concurrent record_outcome) is final. Adapters' Err arms record
            // `Failed` after the broker already recorded `NotSent` for a
            // retired scope, and replays used to overwrite the original
            // outcome; ignoring later writes keeps the state the authority
            // observed.
            {
                let mut state = self
                    .outcomes
                    .lock()
                    .map_err(|_| ApprovalBrokerError::new("approval outcome lock poisoned"))?;
                if state.outcomes.contains_key(&outcome.cc_request_id)
                    || state.unpersisted.contains(&outcome.cc_request_id)
                    || !state.recording.insert(outcome.cc_request_id.clone())
                {
                    chaos_log::log_with(
                        chaos_log::Level::Info,
                        "chaos-core.approval",
                        format_args!(
                            "ignoring duplicate approval outcome state={:?}",
                            outcome.state
                        ),
                        chaos_log::Context::new().request(outcome.cc_request_id.as_str()),
                    );
                    return Ok(());
                }
            }

            // Persist before publishing. Otherwise a failed write leaves this
            // process believing in an outcome that a restart forgets, and the
            // UI showing a decision that was never recorded.
            let persisted = if let Some(tx) = &self.engine_tx {
                let (reply, wait) = oneshot::channel();
                let outcome_for_store = outcome.clone();
                let f: EngineFn = Box::new(move |engine, _now| {
                    let result = engine
                        .record_approval_outcome(&outcome_for_store)
                        .map_err(|error| error.to_string());
                    let _ = reply.send(result);
                });
                if tx.send(Cmd::Engine(f)).is_err() {
                    Err("core runtime is gone".to_string())
                } else {
                    match wait.await {
                        Ok(result) => result,
                        Err(_) => Err("approval outcome store was abandoned".to_string()),
                    }
                }
            } else {
                Ok(())
            };

            if let Err(error) = persisted {
                chaos_log::log_with(
                    chaos_log::Level::Error,
                    "chaos-core.approval",
                    format_args!("approval outcome persist failed state={:?}", outcome.state),
                    chaos_log::Context::new().request(outcome.cc_request_id.as_str()),
                );
                // The decision may already have reached the provider, so keep
                // the id blocked for replay in this process. It is deliberately
                // not added to `outcomes`: that map is the durable record.
                let mut state = self
                    .outcomes
                    .lock()
                    .map_err(|_| ApprovalBrokerError::new("approval outcome lock poisoned"))?;
                state.recording.remove(&outcome.cc_request_id);
                state.unpersisted.insert(outcome.cc_request_id.clone());
                return Err(ApprovalBrokerError::new(error));
            }

            {
                let mut state = self
                    .outcomes
                    .lock()
                    .map_err(|_| ApprovalBrokerError::new("approval outcome lock poisoned"))?;
                state.recording.remove(&outcome.cc_request_id);
                state.unpersisted.remove(&outcome.cc_request_id);
                state
                    .outcomes
                    .insert(outcome.cc_request_id.clone(), outcome.clone());
            }
            chaos_log::log_with(
                chaos_log::Level::Info,
                "chaos-core.approval",
                format_args!("approval outcome recorded state={:?}", outcome.state),
                chaos_log::Context::new().request(outcome.cc_request_id.as_str()),
            );
            if self
                .events
                .send(CoreEvent::ApprovalOutcome(outcome.clone()))
                .is_err()
            {
                return Err(ApprovalBrokerError::new("approval event receiver is gone"));
            }
            Ok(())
        })
    }

    fn cancel_pending(
        &self,
        resolution: ApprovalResolution,
    ) -> futures::future::BoxFuture<'_, Result<(), ApprovalBrokerError>> {
        Box::pin(async move { self.cancel_matching(|_| true, resolution) })
    }

    fn cancel_pending_for(
        &self,
        scope: ApprovalScope,
        resolution: ApprovalResolution,
    ) -> futures::future::BoxFuture<'_, Result<(), ApprovalBrokerError>> {
        Box::pin(async move { self.cancel_scope_now(scope, resolution) })
    }
}

impl RuntimeApprovalBroker {
    /// Synchronous form of [`ApprovalBroker::cancel_pending_for`], usable from
    /// the actor task (STRM-923 chat-tool approvals on session close).
    fn cancel_scope_now(
        &self,
        scope: ApprovalScope,
        resolution: ApprovalResolution,
    ) -> Result<(), ApprovalBrokerError> {
        // STRM-867: atomically mark the scope closed and drain its pending
        // requests while holding the same lock that `request_decision` uses
        // to check closed scopes before inserting. This prevents the race
        // where a request arrives after `cancel_pending_for` returns.
        let scope_key = (scope.provider.clone(), scope.session_id.clone());
        let cancelled = {
            let mut pending_state = self
                .pending
                .lock()
                .map_err(|_| ApprovalBrokerError::new("approval broker lock poisoned"))?;
            // Mark the scope closed first; subsequent request_decision
            // calls for this scope will be rejected before inserting.
            pending_state.closed_scopes.insert(scope_key);
            // Drain any requests that were already pending for this scope.
            let ids: Vec<ApprovalId> = pending_state
                .requests
                .iter()
                .filter(|(_, entry)| {
                    entry.request.provider == scope.provider
                        && entry.request.session_id == scope.session_id
                })
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| {
                    pending_state
                        .requests
                        .remove(&id)
                        .map(|entry| (id, entry.request, entry.decision))
                })
                .collect::<Vec<_>>()
        };
        let mut notify_error = None;
        for (id, request, decision) in cancelled {
            let decided_at = self.clock.now();
            let wait_ms = decided_at.saturating_sub(request.requested_at);
            chaos_log::log_with(
                chaos_log::Level::Warn,
                "chaos-core.approval",
                format_args!("approval resolved outcome={resolution:?} wait_ms={wait_ms}"),
                approval_log_context(&request),
            );
            if decision
                .send(ApprovalDecision {
                    cc_request_id: id,
                    decision: ApprovalDecisionKind::NotResolved { resolution },
                    decided_at,
                    actor: None,
                })
                .is_err()
            {
                notify_error.get_or_insert_with(|| {
                    ApprovalBrokerError::new("approval request was already abandoned")
                });
            }
        }
        // Session-scoped grants die with their session even if one cancelled
        // request's receiver was already gone.
        let mut expired = Vec::new();
        if let Ok(mut rules) = self.rules.lock() {
            rules.retain(|rule| {
                let matches = rule.scope == RuleScope::Session
                    && rule.provider.as_deref() == Some(scope.provider.as_str())
                    && rule.session_id.as_deref() == Some(scope.session_id.as_ref());
                if matches {
                    expired.push(rule.id.clone());
                }
                !matches
            });
        }
        for id in expired {
            self.queue_delete_rule(id);
        }
        if let Some(error) = notify_error {
            return Err(error);
        }
        Ok(())
    }

    /// Retires every approval scope belonging to deleted channels. Marks the
    /// channels closed before any reduced mode overrides are published, cancels
    /// pending requests from them, and expires their session-scoped rules.
    /// Unlike `cancel_scope_now`, this needs no provider session id: a host
    /// session for a deleted project may still be in flight and can emit a
    /// late request carrying only the channel id.
    fn retire_channels(&self, channels: &[ChannelId]) -> Result<(), ApprovalBrokerError> {
        if channels.is_empty() {
            return Ok(());
        }
        let channels: HashSet<ChannelId> = channels.iter().copied().collect();
        let cancelled = {
            let mut pending_state = self
                .pending
                .lock()
                .map_err(|_| ApprovalBrokerError::new("approval broker lock poisoned"))?;
            pending_state
                .closed_channels
                .extend(channels.iter().copied());
            let ids: Vec<ApprovalId> = pending_state
                .requests
                .iter()
                .filter(|(_, entry)| channels.contains(&entry.request.channel))
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| {
                    pending_state
                        .requests
                        .remove(&id)
                        .map(|entry| (id, entry.request, entry.decision))
                })
                .collect::<Vec<_>>()
        };
        let mut notify_error = None;
        for (id, request, decision) in cancelled {
            let decided_at = self.clock.now();
            let wait_ms = decided_at.saturating_sub(request.requested_at);
            chaos_log::log_with(
                chaos_log::Level::Warn,
                "chaos-core.approval",
                format_args!(
                    "approval resolved outcome={:?} wait_ms={wait_ms}",
                    ApprovalResolution::Disconnect
                ),
                approval_log_context(&request),
            );
            if decision
                .send(ApprovalDecision {
                    cc_request_id: id,
                    decision: ApprovalDecisionKind::NotResolved {
                        resolution: ApprovalResolution::Disconnect,
                    },
                    decided_at,
                    actor: None,
                })
                .is_err()
            {
                notify_error.get_or_insert_with(|| {
                    ApprovalBrokerError::new("approval request was already abandoned")
                });
            }
        }
        // Session-scoped grants die with their deleted channel even if one
        // cancelled request's receiver was already gone.
        let mut expired = Vec::new();
        if let Ok(mut rules) = self.rules.lock() {
            rules.retain(|rule| {
                let matches = rule.scope == RuleScope::Session
                    && rule
                        .channel
                        .is_some_and(|channel| channels.contains(&channel));
                if matches {
                    expired.push(rule.id.clone());
                }
                !matches
            });
        }
        for id in expired {
            self.queue_delete_rule(id);
        }
        if let Some(error) = notify_error {
            return Err(error);
        }
        Ok(())
    }

    /// Restores channels that were retired by `retire_channels` when the
    /// corresponding deletion did not go through (e.g. the catalog transaction
    /// failed after the callback fired). Removes the channels from
    /// `closed_channels` so new approval requests can be registered again.
    /// Pending requests already cancelled by `retire_channels` are NOT
    /// restored, and session-scoped rules expired by `retire_channels` are
    /// NOT restored either — the owning agents must re-issue requests and
    /// re-create grants. This is fail-closed: the project retains approval
    /// service for new requests, but prior state is lost.
    fn restore_channels(&self, channels: &[ChannelId]) -> Result<(), ApprovalBrokerError> {
        if channels.is_empty() {
            return Ok(());
        }
        let mut pending_state = self
            .pending
            .lock()
            .map_err(|_| ApprovalBrokerError::new("approval broker lock poisoned"))?;
        for channel in channels {
            pending_state.closed_channels.remove(channel);
        }
        Ok(())
    }

    /// Drops mode overrides owned by a deleted project and its channels from
    /// the live snapshot. Callers apply this after durable deletion instead of
    /// re-reading the store, so a failed read cannot leave a revoked permissive
    /// policy active (and a reused project id starts without a stale override).
    fn remove_deleted_project_overrides(&self, project: &ProjectId, channels: &[ChannelId]) {
        if let Ok(mut current) = self.mode_overrides.lock() {
            let deleted_channels: HashSet<String> = channels
                .iter()
                .map(|channel| channel.0.to_string())
                .collect();
            current.retain(|override_| {
                !((override_.scope == ModeScope::Project && override_.scope_id == project.as_str())
                    || (override_.scope == ModeScope::Chat
                        && deleted_channels.contains(&override_.scope_id)))
            });
        }
    }
}

#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod approval_tests {
    use super::*;
    use crate::approval::{
        ApprovalChoices, ApprovalOperation, ApprovalOutcome, ApprovalOutcomeState,
        ApprovalProvider, ApprovalScope,
    };

    fn request() -> ApprovalRequest {
        ApprovalRequest {
            cc_request_id: ApprovalId::from("opencode-v2:s1:p1"),
            provider: ApprovalProvider::OpenCodeV2,
            provider_request_ref: Arc::from("p1"),
            session_id: Arc::from("s1"),
            agent: MemberId(7),
            channel: ChannelId(4),
            turn: Some(BatchId(9)),
            operation: ApprovalOperation {
                action: Arc::from("shell"),
                tool_name: None,
                summary: Some(Arc::from("echo OK")),
                arguments: None,
                raw: None,
            },
            choices: ApprovalChoices::DecisionVocabulary {
                decisions: vec![Arc::from("reject"), Arc::from("once")],
                raw: None,
            },
            requested_at: 1,
            context: None,
            grantable: false,
        }
    }

    #[tokio::test]
    async fn runtime_approval_broker_emits_validates_and_records_decisions() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let pending_id = request().cc_request_id;
        let pending_broker = broker.clone();
        let pending = tokio::spawn(async move { pending_broker.request_decision(request()).await });

        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));
        assert!(broker.resolve(&pending_id, "always").is_err());
        broker.resolve(&pending_id, "once").unwrap();
        let decision = pending.await.unwrap().unwrap();
        assert_eq!(decision.cc_request_id, pending_id);
        assert_eq!(
            decision.decision,
            ApprovalDecisionKind::Selected {
                choice: Arc::from("once")
            }
        );

        let outcome = ApprovalOutcome {
            cc_request_id: pending_id.clone(),
            state: ApprovalOutcomeState::Allowed,
            provider_reply: None,
            execution_effect: None,
            error: None,
            recorded_at: Some(2),
        };
        broker.record_outcome(outcome.clone()).await.unwrap();
        assert_eq!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalOutcome(outcome.clone()))
        );
        assert_eq!(
            broker.outcomes.lock().unwrap().outcomes.get(&pending_id),
            Some(&outcome)
        );
    }

    #[tokio::test]
    async fn runtime_approval_broker_keeps_the_first_recorded_outcome() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let id = ApprovalId::from("opencode-v2:s1:late");
        let not_sent = ApprovalOutcome {
            cc_request_id: id.clone(),
            state: ApprovalOutcomeState::NotSent,
            provider_reply: None,
            execution_effect: None,
            error: Some(Arc::from("session is retired")),
            recorded_at: Some(2),
        };
        broker.record_outcome(not_sent.clone()).await.unwrap();
        assert!(matches!(
            events_rx.try_recv(),
            Ok(CoreEvent::ApprovalOutcome(ref outcome)) if outcome == &not_sent
        ));

        // An adapter's Err arm recording Failed for the same id must not
        // overwrite the NotSent outcome the broker already recorded.
        broker
            .record_outcome(ApprovalOutcome {
                cc_request_id: id.clone(),
                state: ApprovalOutcomeState::Failed,
                provider_reply: None,
                execution_effect: None,
                error: Some(Arc::from("approval broker failed")),
                recorded_at: Some(3),
            })
            .await
            .unwrap();
        assert_eq!(
            broker.outcomes.lock().unwrap().outcomes.get(&id),
            Some(&not_sent)
        );
        assert!(
            events_rx.try_recv().is_err(),
            "a duplicate outcome must not be published"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_outcome_records_keep_exactly_one_first_writer() {
        for i in 0..16 {
            let (events_tx, mut events_rx) = mpsc::unbounded_channel();
            let broker = Arc::new(RuntimeApprovalBroker::new(
                events_tx,
                None,
                Arc::new(SystemClock),
                HashMap::new(),
            ));
            let id = ApprovalId::from(format!("opencode-v2:s{i}:race"));
            let first = Arc::new(ApprovalOutcome {
                cc_request_id: id.clone(),
                state: ApprovalOutcomeState::NotSent,
                provider_reply: None,
                execution_effect: None,
                error: Some(Arc::from("retired")),
                recorded_at: Some(2),
            });
            let second = Arc::new(ApprovalOutcome {
                cc_request_id: id.clone(),
                state: ApprovalOutcomeState::Failed,
                provider_reply: None,
                execution_effect: None,
                error: Some(Arc::from("adapter err arm")),
                recorded_at: Some(3),
            });
            let first_broker = broker.clone();
            let second_broker = broker.clone();
            let first_outcome = first.clone();
            let second_outcome = second.clone();
            let a =
                tokio::spawn(
                    async move { first_broker.record_outcome((*first_outcome).clone()).await },
                );
            let b = tokio::spawn(async move {
                second_broker
                    .record_outcome((*second_outcome).clone())
                    .await
            });
            a.await.unwrap().unwrap();
            b.await.unwrap().unwrap();

            let mut published = Vec::new();
            while let Ok(event) = events_rx.try_recv() {
                if let CoreEvent::ApprovalOutcome(outcome) = event {
                    published.push(outcome);
                }
            }
            assert_eq!(published.len(), 1, "exactly one outcome may be published");
            assert_eq!(
                broker.outcomes.lock().unwrap().outcomes.get(&id),
                Some(&published[0])
            );
        }
    }

    #[tokio::test]
    async fn approval_decisions_use_the_injected_clock() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let clock = ManualClock::new(1234);
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            clock.clone(),
            HashMap::new(),
        ));
        let pending_id = request().cc_request_id;
        let pending_broker = broker.clone();
        let pending = tokio::spawn(async move { pending_broker.request_decision(request()).await });
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));

        clock.advance(50);
        broker.cancel(&pending_id).unwrap();

        let decision = pending.await.unwrap().unwrap();
        assert_eq!(decision.decided_at, 1284);
    }

    #[tokio::test]
    async fn runtime_approval_broker_rejects_duplicate_requests_and_cancels_once() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let pending_id = request().cc_request_id;

        let first_broker = broker.clone();
        let first = tokio::spawn(async move { first_broker.request_decision(request()).await });
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));

        let duplicate = broker.request_decision(request()).await.unwrap_err();
        assert!(duplicate.message.as_ref().contains("already pending"));

        broker.cancel(&pending_id).unwrap();
        let decision = first.await.unwrap().unwrap();
        assert_eq!(
            decision.decision,
            ApprovalDecisionKind::NotResolved {
                resolution: ApprovalResolution::Cancelled,
            }
        );
        assert!(broker.cancel(&pending_id).is_err());
    }

    #[tokio::test]
    async fn runtime_approval_broker_lost_event_callback_is_fail_closed() {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        drop(events_rx);
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let pending_id = request().cc_request_id;

        let result = broker.request_decision(request()).await;

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .message
                .as_ref()
                .contains("event receiver is gone")
        );
        assert!(
            !broker
                .pending
                .lock()
                .unwrap()
                .requests
                .contains_key(&pending_id)
        );
        assert!(broker.resolve(&pending_id, "once").is_err());
        assert!(broker.cancel(&pending_id).is_err());
    }

    #[tokio::test]
    async fn runtime_approval_broker_cancel_pending_resolves_as_disconnect() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let pending_id = request().cc_request_id;
        let pending_broker = broker.clone();
        let pending = tokio::spawn(async move { pending_broker.request_decision(request()).await });

        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));
        broker
            .cancel_pending(ApprovalResolution::Disconnect)
            .await
            .unwrap();

        let decision = pending.await.unwrap().unwrap();
        assert_eq!(
            decision.decision,
            ApprovalDecisionKind::NotResolved {
                resolution: ApprovalResolution::Disconnect,
            }
        );
        assert!(broker.pending.lock().unwrap().requests.is_empty());
        assert!(broker.resolve(&pending_id, "once").is_err());
    }

    #[tokio::test]
    async fn runtime_approval_broker_rejects_replays_after_resolution() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let pending_id = request().cc_request_id;

        let first_broker = broker.clone();
        let first = tokio::spawn(async move { first_broker.request_decision(request()).await });
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));
        broker.resolve(&pending_id, "once").unwrap();
        let decision = first.await.unwrap().unwrap();
        assert_eq!(
            decision.decision,
            ApprovalDecisionKind::Selected {
                choice: Arc::from("once")
            }
        );
        broker
            .record_outcome(ApprovalOutcome {
                cc_request_id: pending_id.clone(),
                state: ApprovalOutcomeState::Allowed,
                provider_reply: None,
                execution_effect: None,
                error: None,
                recorded_at: Some(2),
            })
            .await
            .unwrap();

        // A replay of the resolved id must fail closed; it must not reopen
        // the approval as a new request.
        let replay = broker.request_decision(request()).await.unwrap_err();
        assert!(
            replay.message.as_ref().contains("already resolved"),
            "unexpected replay error: {}",
            replay.message
        );
        assert!(broker.pending.lock().unwrap().requests.is_empty());
    }

    #[tokio::test]
    async fn cancelling_one_session_leaves_other_sessions_pending() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let clock = ManualClock::new(1000);
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            clock.clone(),
            HashMap::new(),
        ));

        let mut first_request = request();
        first_request.cc_request_id = ApprovalId::from("opencode-v2:s1:p1");
        first_request.session_id = Arc::from("s1");
        let second_id = ApprovalId::from("opencode-v2:s2:p2");
        let mut second_request = request();
        second_request.cc_request_id = second_id.clone();
        second_request.session_id = Arc::from("s2");
        second_request.agent = MemberId(8);

        let first_broker = broker.clone();
        let first = tokio::spawn(async move { first_broker.request_decision(first_request).await });
        let second_broker = broker.clone();
        let second =
            tokio::spawn(async move { second_broker.request_decision(second_request).await });
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));

        clock.advance(25);
        broker
            .cancel_pending_for(
                ApprovalScope::new(ApprovalProvider::OpenCodeV2, Arc::from("s1")),
                ApprovalResolution::Disconnect,
            )
            .await
            .unwrap();

        let first_decision = first.await.unwrap().unwrap();
        assert_eq!(
            first_decision.decision,
            ApprovalDecisionKind::NotResolved {
                resolution: ApprovalResolution::Disconnect,
            }
        );
        assert_eq!(first_decision.decided_at, 1025);

        // The other session's request is still pending and answerable.
        assert!(
            broker
                .pending
                .lock()
                .unwrap()
                .requests
                .contains_key(&second_id)
        );
        broker.resolve(&second_id, "once").unwrap();
        let second_decision = second.await.unwrap().unwrap();
        assert_eq!(
            second_decision.decision,
            ApprovalDecisionKind::Selected {
                choice: Arc::from("once")
            }
        );
    }

    #[tokio::test]
    async fn runtime_approval_broker_does_not_publish_an_unpersisted_outcome() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        // Remove the outcome table so the engine write fails while the broker
        // is otherwise live.
        let store = Store::open_in_memory().unwrap();
        store
            .conn()
            .execute_batch("DROP TABLE approval_outcomes")
            .unwrap();
        let mut engine = Engine::new(store, Policy::default(), 1).unwrap();
        let (engine_tx, mut engine_rx) = mpsc::unbounded_channel();
        let driver = tokio::spawn(async move {
            while let Some(cmd) = engine_rx.recv().await {
                if let Cmd::Engine(f) = cmd {
                    f(&mut engine, 2);
                }
            }
        });

        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            Some(engine_tx),
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let outcome = ApprovalOutcome {
            cc_request_id: ApprovalId::from("opencode-v2:s1:p1"),
            state: ApprovalOutcomeState::Allowed,
            provider_reply: None,
            execution_effect: None,
            error: None,
            recorded_at: Some(2),
        };
        assert!(broker.record_outcome(outcome).await.is_err());

        // A store failure must not be published as a recorded outcome: the UI
        // would show a decision that a restart cannot recover.
        assert!(events_rx.try_recv().is_err());

        // Fail closed: the decision may already have reached the provider, so
        // a replay must not re-open the request in this process.
        let replay = broker.request_decision(request()).await.unwrap_err();
        assert!(
            replay.message.as_ref().contains("already resolved"),
            "unexpected replay error: {}",
            replay.message
        );

        drop(broker);
        driver.await.unwrap();
    }

    /// STRM-867: a retired session must not register new approvals.
    ///
    /// A request that arrives after `cancel_pending_for` returns must be
    /// rejected immediately and recorded as `NotSent` so it cannot replay.
    /// The scope closed state and the pending map are updated atomically, so
    /// a racing `request_decision` that starts before the close but inserts
    /// after it is blocked by the closed-scope check inside the same lock.
    #[tokio::test]
    async fn retired_session_must_not_register_new_approvals() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));

        let scope = ApprovalScope::new(ApprovalProvider::OpenCodeV2, Arc::from("s1"));

        // Retire the session with no pending requests.
        broker
            .cancel_pending_for(scope.clone(), ApprovalResolution::Disconnect)
            .await
            .unwrap();

        // A new request for the retired session must be rejected immediately.
        let late_id = ApprovalId::from("opencode-v2:s1:late");
        let mut late_request = request();
        late_request.cc_request_id = late_id.clone();
        let err = broker.request_decision(late_request).await.unwrap_err();
        assert!(
            err.message.as_ref().contains("retired"),
            "expected 'retired' in error, got: {}",
            err.message
        );

        // The late request must not be surfaced, but its NotSent outcome is
        // recorded (and published) so it cannot replay.
        match events_rx.try_recv() {
            Ok(CoreEvent::ApprovalOutcome(outcome)) => {
                assert_eq!(outcome.cc_request_id, late_id);
                assert_eq!(outcome.state, ApprovalOutcomeState::NotSent);
            }
            other => panic!("expected recorded NotSent outcome, got {other:?}"),
        }
        assert_eq!(
            broker
                .outcomes
                .lock()
                .unwrap()
                .outcomes
                .get(&late_id)
                .map(|outcome| outcome.state),
            Some(ApprovalOutcomeState::NotSent),
            "late request must have a recorded NotSent outcome"
        );

        // Replaying the late id is rejected as already resolved, with no
        // second outcome event.
        let err = broker
            .request_decision(late_request_again())
            .await
            .unwrap_err();
        assert!(
            err.message.as_ref().contains("already resolved"),
            "replay must hit the replay guard, got: {}",
            err.message
        );
        assert!(events_rx.try_recv().is_err());

        // A different session on the same provider must still be accepted.
        let other_id = ApprovalId::from("opencode-v2:s2:p1");
        let mut other_request = request();
        other_request.cc_request_id = other_id.clone();
        other_request.session_id = Arc::from("s2");
        let other_broker = broker.clone();
        let pending =
            tokio::spawn(async move { other_broker.request_decision(other_request).await });
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));
        broker.resolve(&other_id, "once").unwrap();
        let decision = pending.await.unwrap().unwrap();
        assert_eq!(
            decision.decision,
            ApprovalDecisionKind::Selected {
                choice: Arc::from("once")
            }
        );
    }

    /// Deleting a project retires its channels at the broker: a late request
    /// carrying only the deleted channel id is rejected even if its provider
    /// session was never marked closed, and pending requests/session grants
    /// for that channel are cancelled.
    #[tokio::test]
    async fn retired_channel_rejects_late_requests_and_expires_session_grants() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let deleted = ChannelId(4);
        let survivor = ChannelId(5);

        // A session-scoped grant for the deleted channel must die with it.
        let session_rule = ApprovalRule {
            id: "rule-deleted-channel".into(),
            action: RuleAction::Allow,
            scope: RuleScope::Session,
            provider: Some("opencode_v2".into()),
            session_id: Some("s1".into()),
            agent: Some(MemberId(7)),
            channel: Some(deleted),
            action_kind: None,
            tool_name: None,
            command_exact: Some("echo OK".into()),
            command_pattern: None,
            created_at: 1,
            source: "card".into(),
            source_request_id: None,
        };
        broker.replace_rules(vec![session_rule]);

        // One pending request in the deleted channel, one in a live channel.
        let mut doomed_request = request();
        doomed_request.cc_request_id = ApprovalId::from("opencode-v2:s1:doomed");
        let doom_id = doomed_request.cc_request_id.clone();
        let doom_broker = broker.clone();
        let doomed =
            tokio::spawn(async move { doom_broker.request_decision(doomed_request).await });
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));

        let mut survivor_request = request();
        survivor_request.cc_request_id = ApprovalId::from("opencode-v2:s2:survivor");
        survivor_request.session_id = Arc::from("s2");
        survivor_request.channel = survivor;
        let survivor_id = survivor_request.cc_request_id.clone();
        let survivor_broker = broker.clone();
        let surviving =
            tokio::spawn(async move { survivor_broker.request_decision(survivor_request).await });
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));

        broker.retire_channels(&[deleted]).unwrap();

        let decided = doomed.await.unwrap().unwrap();
        assert_eq!(
            decided.decision,
            ApprovalDecisionKind::NotResolved {
                resolution: ApprovalResolution::Disconnect,
            }
        );
        assert!(broker.rules_snapshot().is_empty());

        // A late request from a session that was never closed is still
        // rejected as retired because its channel is closed.
        let mut late = request();
        late.cc_request_id = ApprovalId::from("opencode-v2:s1:late-after-delete");
        late.session_id = Arc::from("s3");
        let err = broker.request_decision(late).await.unwrap_err();
        assert!(
            err.message.as_ref().contains("retired"),
            "expected 'retired' in error, got: {}",
            err.message
        );
        assert_eq!(doom_id.as_str(), "opencode-v2:s1:doomed");

        // The surviving channel's pending request is still answerable.
        broker.resolve(&survivor_id, "once").unwrap();
        let decision = surviving.await.unwrap().unwrap();
        assert_eq!(
            decision.decision,
            ApprovalDecisionKind::Selected {
                choice: Arc::from("once")
            }
        );
    }

    /// A cancelled request whose receiver is already gone must not stop
    /// channel retirement from draining the rest or expiring session grants.
    #[tokio::test]
    async fn retire_channels_closed_receiver_still_drains_and_expires_grants() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let deleted = ChannelId(4);
        broker.replace_rules(vec![ApprovalRule {
            id: "rule-closed-receiver".into(),
            action: RuleAction::Allow,
            scope: RuleScope::Session,
            provider: Some("opencode_v2".into()),
            session_id: Some("s1".into()),
            agent: Some(MemberId(7)),
            channel: Some(deleted),
            action_kind: None,
            tool_name: None,
            command_exact: Some("echo OK".into()),
            command_pattern: None,
            created_at: 1,
            source: "card".into(),
            source_request_id: None,
        }]);

        let mut abandoned = request();
        abandoned.cc_request_id = ApprovalId::from("opencode-v2:s1:abandoned");
        let abandoned_broker = broker.clone();
        let waiting =
            tokio::spawn(async move { abandoned_broker.request_decision(abandoned).await });
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));
        waiting.abort();
        let _ = waiting.await;

        let err = broker.retire_channels(&[deleted]).unwrap_err();
        assert!(
            err.message
                .as_ref()
                .contains("approval request was already abandoned"),
            "unexpected error: {}",
            err.message
        );
        assert!(broker.rules_snapshot().is_empty());
        assert!(
            broker.pending.lock().unwrap().requests.is_empty(),
            "cancelled request must still be drained"
        );

        // The closed-channel gate still rejects later requests from the
        // deleted channel.
        let mut late = request();
        late.cc_request_id = ApprovalId::from("opencode-v2:s1:late-closed-receiver");
        let err = broker.request_decision(late).await.unwrap_err();
        assert!(
            err.message.as_ref().contains("retired"),
            "expected 'retired' in error, got: {}",
            err.message
        );
    }

    #[test]
    fn deleted_project_overrides_are_removed_from_the_live_snapshot() {
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let broker =
            RuntimeApprovalBroker::new(events_tx, None, Arc::new(SystemClock), HashMap::new());
        let project = ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
        let survivor = ProjectId::parse("11111111-2222-4333-8444-555555555555").unwrap();
        let deleted = ChannelId(4);
        let survivor_channel = ChannelId(5);
        let override_ = |scope: ModeScope, scope_id: &str, mode: ExecutionMode| ModeOverride {
            scope,
            scope_id: scope_id.to_string(),
            mode,
            updated_by: "hx".into(),
            updated_at: 1,
        };
        broker.replace_mode_overrides(vec![
            override_(ModeScope::Project, project.as_str(), ExecutionMode::Yolo),
            override_(ModeScope::Chat, &deleted.0.to_string(), ExecutionMode::Yolo),
            override_(
                ModeScope::Chat,
                &survivor_channel.0.to_string(),
                ExecutionMode::AcceptEdits,
            ),
            override_(ModeScope::Project, survivor.as_str(), ExecutionMode::AskAll),
        ]);

        broker.remove_deleted_project_overrides(&project, &[deleted]);

        let remaining = broker.mode_overrides_snapshot();
        assert_eq!(remaining.len(), 2, "unexpected snapshot: {remaining:?}");
        assert!(remaining.iter().all(|o| {
            o.scope_id == survivor_channel.0.to_string() || o.scope_id == survivor.as_str()
        }));
    }

    /// A replay of the late retired request from the previous test.
    fn late_request_again() -> ApprovalRequest {
        let mut late = request();
        late.cc_request_id = ApprovalId::from("opencode-v2:s1:late");
        late
    }

    /// STRM-867 review follow-up: scope keys distinguish provider variants,
    /// so retiring `OpenCodeV2` must not close `Other("opencode_v2")`.
    #[tokio::test]
    async fn retired_scope_key_distinguishes_provider_variants() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        broker
            .cancel_pending_for(
                ApprovalScope::new(ApprovalProvider::OpenCodeV2, Arc::from("s1")),
                ApprovalResolution::Disconnect,
            )
            .await
            .unwrap();

        let other_id = ApprovalId::from("other:s1:p1");
        let mut other = request();
        other.cc_request_id = other_id.clone();
        other.provider = ApprovalProvider::Other(Arc::from("opencode_v2"));
        let other_broker = broker.clone();
        let pending = tokio::spawn(async move { other_broker.request_decision(other).await });
        assert!(matches!(
            events_rx.recv().await,
            Some(CoreEvent::ApprovalRequested(_))
        ));
        broker.resolve(&other_id, "once").unwrap();
        let decision = pending.await.unwrap().unwrap();
        assert_eq!(
            decision.decision,
            ApprovalDecisionKind::Selected {
                choice: Arc::from("once")
            }
        );
    }

    /// STRM-867 review follow-up: a real concurrent registration/retirement
    /// race. Whichever side wins the lock, the request is either drained as
    /// `NotResolved(Disconnect)` or rejected as retired; nothing stays pending,
    /// and a later registration is rejected and recorded `NotSent`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retired_session_concurrent_registration_races_cancel_atomically() {
        for i in 0..16 {
            let (events_tx, _events_rx) = mpsc::unbounded_channel();
            let broker = Arc::new(RuntimeApprovalBroker::new(
                events_tx,
                None,
                Arc::new(SystemClock),
                HashMap::new(),
            ));
            let session = format!("race-{i}");
            let id = ApprovalId::from(format!("opencode-v2:{session}:race"));
            let mut req = request();
            req.cc_request_id = id;
            req.session_id = Arc::from(session.as_str());

            let register_broker = broker.clone();
            let cancel_broker = broker.clone();
            let scope =
                ApprovalScope::new(ApprovalProvider::OpenCodeV2, Arc::from(session.as_str()));
            let register = tokio::spawn(async move { register_broker.request_decision(req).await });
            let cancel = tokio::spawn(async move {
                cancel_broker
                    .cancel_pending_for(scope, ApprovalResolution::Disconnect)
                    .await
            });
            let (register, cancel) = tokio::join!(register, cancel);
            cancel.unwrap().unwrap();
            match register.unwrap() {
                Ok(decision) => assert_eq!(
                    decision.decision,
                    ApprovalDecisionKind::NotResolved {
                        resolution: ApprovalResolution::Disconnect,
                    }
                ),
                Err(err) => assert!(
                    err.message.as_ref().contains("retired"),
                    "unexpected error: {}",
                    err.message
                ),
            }
            assert!(
                broker.pending.lock().unwrap().requests.is_empty(),
                "no request may remain pending after retirement"
            );

            let late_id = ApprovalId::from(format!("opencode-v2:{session}:late"));
            let mut late = request();
            late.cc_request_id = late_id.clone();
            late.session_id = Arc::from(session.as_str());
            let err = broker.request_decision(late).await.unwrap_err();
            assert!(err.message.as_ref().contains("retired"));
            assert_eq!(
                broker
                    .outcomes
                    .lock()
                    .unwrap()
                    .outcomes
                    .get(&late_id)
                    .map(|outcome| outcome.state),
                Some(ApprovalOutcomeState::NotSent)
            );
        }
    }

    /// STRM-925: a stored rule answers without a card, a same-process replay
    /// of that request is refused (fail closed, never re-executed), and a
    /// session-scoped grant expires when the session scope retires.
    #[tokio::test]
    async fn rule_auto_decision_blocks_replay_and_session_grant_expires_with_scope() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = RuntimeApprovalBroker::in_memory_for_tests(
            events_tx,
            Arc::new(SystemClock),
            HashMap::new(),
        );
        let mut req = request();
        req.cc_request_id = ApprovalId::from("req-auto");
        req.operation.arguments = Some(serde_json::json!({"command": "cargo test"}));
        req.context = Some(serde_json::json!({
            "path_policy": {
                "decision": "approval",
                "reason": "unclassified_operation",
                "targets": [],
                "matched": []
            }
        }));
        req.grantable = false;
        let provider = req.provider.clone();
        let session_id = req.session_id.clone();
        let rule = ApprovalRule {
            id: "rule-session-1".into(),
            action: RuleAction::Allow,
            scope: RuleScope::Session,
            provider: Some(req.provider.as_str().to_string()),
            session_id: Some(req.session_id.to_string()),
            agent: Some(req.agent),
            channel: Some(req.channel),
            action_kind: None,
            tool_name: None,
            command_exact: Some("cargo test".into()),
            command_pattern: None,
            created_at: 1,
            source: "card".into(),
            source_request_id: None,
        };
        broker.replace_rules(vec![rule]);
        // Even though the caller left `grantable` false, the broker computes
        // eligibility itself and the stored rule answers the request.
        let decision = broker.request_decision(req.clone()).await.unwrap();
        assert_eq!(
            decision.decision,
            ApprovalDecisionKind::Selected {
                choice: Arc::from("once")
            }
        );
        assert!(
            events_rx.try_recv().is_err(),
            "rule-resolved request never raises a card"
        );
        let replay = broker.request_decision(req.clone()).await.unwrap_err();
        assert!(
            replay.message.as_ref().contains("already resolved"),
            "{}",
            replay.message
        );
        // A second, fresh request in the closed session is rejected as
        // retired and the session-scoped rule is dropped.
        let mut late = req;
        late.cc_request_id = ApprovalId::from("req-auto-2");
        broker
            .cancel_scope_now(
                ApprovalScope::new(provider, session_id),
                ApprovalResolution::Disconnect,
            )
            .unwrap();
        assert!(broker.rules_snapshot().is_empty());
        let err = broker.request_decision(late).await.unwrap_err();
        assert!(err.message.as_ref().contains("retired"), "{}", err.message);
    }

    /// Review follow-up: on an always-ask request (protected path), a
    /// provider's lasting reject is answered once with its one-time reject and
    /// the card never offers lasting provider options.
    #[tokio::test]
    async fn non_grantable_request_maps_provider_reject_always_to_one_time_reject() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::in_memory_for_tests(
            events_tx,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let mut req = request();
        req.cc_request_id = ApprovalId::from("req-protected-reject-always");
        req.choices = ApprovalChoices::ProviderOptions {
            options: vec![
                crate::approval::ProviderOption {
                    id: Arc::from("allow"),
                    label: None,
                    kind: Some(Arc::from("allow_once")),
                    raw: None,
                },
                crate::approval::ProviderOption {
                    id: Arc::from("deny-once"),
                    label: None,
                    kind: Some(Arc::from("reject_once")),
                    raw: None,
                },
                crate::approval::ProviderOption {
                    id: Arc::from("deny-always"),
                    label: None,
                    kind: Some(Arc::from("reject_always")),
                    raw: None,
                },
            ],
        };
        req.context = Some(serde_json::json!({
            "path_policy": {
                "decision": "approval",
                "reason": "protected_path",
                "targets": ["/work/.git/hooks/pre-commit"],
                "matched": ["**/.git/hooks"]
            }
        }));
        let card_ids: Vec<String> = crate::approval::card_choices(&req)
            .into_iter()
            .map(|choice| choice.id.to_string())
            .collect();
        assert!(
            !card_ids.contains(&"deny-always".to_string()),
            "{card_ids:?}"
        );
        assert!(card_ids.contains(&"deny-once".to_string()), "{card_ids:?}");
        let request_broker = broker.clone();
        let pending = tokio::spawn(async move { request_broker.request_decision(req).await });
        let event = events_rx.recv().await.expect("approval event");
        let CoreEvent::ApprovalRequested(request) = event else {
            panic!("unexpected event");
        };
        assert!(!request.grantable);
        assert!(
            broker
                .resolve(&request.cc_request_id, "grant:always")
                .is_err()
        );
        broker
            .resolve(&request.cc_request_id, "deny-always")
            .unwrap();
        let decision = pending.await.unwrap().unwrap();
        assert_eq!(
            decision.decision,
            ApprovalDecisionKind::Selected {
                choice: Arc::from("deny-once")
            }
        );
    }

    /// `restore_channels` reopens channels retired by `retire_channels` when
    /// the corresponding deletion failed after the callback fired. New
    /// requests from restored channels must be registerable again.
    #[tokio::test]
    async fn restore_channels_reopens_retired_gate() {
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let broker = Arc::new(RuntimeApprovalBroker::new(
            events_tx,
            None,
            Arc::new(SystemClock),
            HashMap::new(),
        ));
        let channel = ChannelId(42);

        // Retire the channel: it goes into closed_channels.
        broker.retire_channels(&[channel]).unwrap();

        // A new request from the retired channel must be rejected.
        let mut req = request();
        req.channel = channel;
        req.cc_request_id = ApprovalId::from("opencode-v2:s1:after-retire");
        let result = broker.request_decision(req).await;
        assert!(
            result.is_err(),
            "retired channel must reject new requests, got: {result:?}"
        );

        // Restore the channel: the gate reopens.
        broker.restore_channels(&[channel]).unwrap();

        // A new request from the restored channel must NOT be rejected as
        // retired. Spawn it; if it goes to pending we resolve it, if it was
        // auto-decided or rejected for another reason that's also acceptable
        // — the key point is it was not rejected as "retired".
        let mut req2 = request();
        req2.channel = channel;
        req2.cc_request_id = ApprovalId::from("opencode-v2:s1:after-restore");
        let pending_id = req2.cc_request_id.clone();
        let pending_broker = broker.clone();
        let handle = tokio::spawn(async move { pending_broker.request_decision(req2).await });

        // Give the task a chance to run, then check: if it's still pending
        // (not completed), the channel was restored (not retired). If it
        // completed with a "retired" error, restore failed.
        tokio::task::yield_now().await;
        if handle.is_finished() {
            let result = handle.await.unwrap();
            if let Err(e) = result {
                let msg = e.to_string();
                assert!(
                    !msg.contains("retired"),
                    "restored channel should not be rejected as retired, got: {msg}"
                );
            }
        } else {
            // Still pending — the channel was restored. Resolve to clean up.
            broker.resolve(&pending_id, "once").unwrap();
            let _ = handle.await;
        }
    }
}

/// Runs a `chat_worktree` tool call (STRM-692) around the actor: plan
/// inside it, git on a blocking task outside it, apply inside it — so
/// a slow git subprocess never stalls the sole core actor. Used by
/// the HTTP MCP caller, which only holds the command channel.
async fn run_worktree_tool(
    tx: &tokio::sync::mpsc::UnboundedSender<Cmd>,
    rt: &tokio::runtime::Handle,
    operations: Arc<tokio::sync::Mutex<()>>,
    scope: Scope,
    args: &Value,
) -> Result<Value, String> {
    let remove = args.get("remove").and_then(Value::as_bool).unwrap_or(false);
    let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
    let outcome = run_worktree_operation(tx, rt, operations, scope, remove, force)
        .await
        .map_err(|e| e.to_string())?;
    Ok(mcp::worktree_tool_json(&outcome))
}

/// Runs plan, Git, and apply as one owned operation. The coordinator lock is
/// held until apply has updated the store, and the Core-runtime task continues
/// if its original caller drops the future. Planning carries the caller's
/// [`Scope`], so the actor rejects a closed or replaced session before Git
/// starts; the git step itself runs off the actor.
async fn run_worktree_operation(
    tx: &tokio::sync::mpsc::UnboundedSender<Cmd>,
    rt: &tokio::runtime::Handle,
    operations: Arc<tokio::sync::Mutex<()>>,
    scope: Scope,
    remove: bool,
    force: bool,
) -> Result<crate::engine::WorktreeOutcome, PostError> {
    let guard = operations.lock_owned().await;
    let tx = tx.clone();
    let rt = rt.clone();
    let operation_runtime = rt.clone();
    rt.spawn(async move {
        let _guard = guard;
        use crate::engine::WorktreePlanOutcome;
        let (reply, wait) = oneshot::channel();
        tx.send(Cmd::WorktreePlan {
            scope,
            remove,
            force,
            reply,
        })
        .map_err(|_| PostError::Store(GONE.into()))?;
        let plan = wait.await.map_err(|_| PostError::Store(GONE.into()))??;
        match plan {
            WorktreePlanOutcome::Done(outcome) => Ok(outcome),
            WorktreePlanOutcome::Planned(plan) => {
                let git_plan = plan.clone();
                let created = operation_runtime
                    .spawn_blocking(move || git_plan.run_git())
                    .await
                    .map_err(|e| PostError::Worktree(format!("git task failed: {e}")))?
                    .map_err(PostError::Worktree)?;
                let (reply, wait) = oneshot::channel();
                tx.send(Cmd::WorktreeApply {
                    scope,
                    plan,
                    created,
                    reply,
                })
                .map_err(|_| PostError::Store(GONE.into()))?;
                wait.await.map_err(|_| PostError::Store(GONE.into()))?
            }
        }
    })
    .await
    .map_err(|e| PostError::Worktree(format!("worktree operation task failed: {e}")))?
}

/// Whether two paths name the same directory, resolving symlinks when
/// both exist and comparing them as given otherwise.
fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Whether `cwd` is `checkout` or lies inside it, resolving symlinks when
/// both exist (STRM-979). A session whose cwd is inside a checkout loses
/// its working directory if that checkout is removed.
fn cwd_in_checkout(cwd: &std::path::Path, checkout: &std::path::Path) -> bool {
    match (cwd.canonicalize(), checkout.canonicalize()) {
        (Ok(cwd), Ok(checkout)) => cwd.starts_with(checkout),
        _ => cwd.starts_with(checkout),
    }
}

/// What a claim about one message needs before it runs (STRM-1078),
/// read inside the actor without the session check the tool call
/// itself performs — a stale session still fails there, and the
/// prep read alone starts no git work.
struct ClaimPrep {
    /// The claimed message's channel (the claim's own scope).
    channel: ChannelId,
    /// The claimant is an agent member. Humans keep working in the
    /// project folder, so they never get a claim worktree.
    is_agent: bool,
    /// The caller currently holds the open claim, so their release
    /// or completion may tidy the worktree up afterwards.
    is_holder: bool,
    /// Another member's live claim blocks this one: there is no
    /// claim to place, so no worktree to ensure.
    blocked: bool,
    /// The open claim's reported branch/PR, for the host's local-git
    /// merged verdict on completion (STRM-1079).
    branch: Option<Arc<str>>,
    pr: Option<Arc<str>>,
}

fn claim_prep_inner(
    engine: &Engine,
    now: Millis,
    member: MemberId,
    message: MessageId,
) -> Result<Option<ClaimPrep>, PostError> {
    let store = engine.store();
    let Some(m) = store.message(message)? else {
        return Ok(None);
    };
    if !store.is_member(m.channel, member)? {
        return Ok(None);
    }
    let is_agent = matches!(store.member(member)?, Some(mm) if mm.kind == MemberKind::Agent);
    let (is_holder, blocked, branch, pr) = match store.open_claim(m.channel, message)? {
        Some(open) if open.agent == member => (true, false, open.branch, open.pr),
        Some(open) if now.saturating_sub(open.claimed_at) <= CLAIM_TTL_MS => {
            (false, true, open.branch, open.pr)
        }
        _ => (false, false, None, None),
    };
    Ok(Some(ClaimPrep {
        channel: m.channel,
        is_agent,
        is_holder,
        blocked,
        branch,
        pr,
    }))
}

/// Computes the local-git merged verdict for a claim completion off the
/// actor (STRM-1079). `None` when the claim has no branch/PR to check;
/// `Some(false)` when local git cannot see it, so a merge is never invented.
async fn compute_claim_merged(
    tx: &mpsc::UnboundedSender<Cmd>,
    rt: &tokio::runtime::Handle,
    channel: ChannelId,
    branch: Option<Arc<str>>,
    pr: Option<Arc<str>>,
) -> Option<bool> {
    if branch.is_none() && pr.is_none() {
        return None;
    }
    let Some(root) = claim_project_root(tx, channel).await.ok().flatten() else {
        return Some(false);
    };
    let branch = branch.map(|b| b.to_string());
    let pr = pr.map(|p| p.to_string());
    match rt
        .spawn_blocking(move || {
            crate::worktree::merged_on_default(&root, branch.as_deref(), pr.as_deref())
        })
        .await
    {
        Ok(merged) => Some(merged),
        Err(_) => Some(false),
    }
}

async fn claim_prep(
    tx: &mpsc::UnboundedSender<Cmd>,
    member: MemberId,
    message: MessageId,
) -> Result<Option<ClaimPrep>, PostError> {
    let (reply, wait) = oneshot::channel();
    let f: EngineFn = Box::new(move |engine, now| {
        let _ = reply.send(claim_prep_inner(engine, now, member, message));
    });
    tx.send(Cmd::Engine(f))
        .map_err(|_| PostError::Store(GONE.into()))?;
    wait.await.map_err(|_| PostError::Store(GONE.into()))?
}

/// The project folder `channel` belongs to, when it has one.
async fn claim_project_root(
    tx: &mpsc::UnboundedSender<Cmd>,
    channel: ChannelId,
) -> Result<Option<PathBuf>, PostError> {
    let (reply, wait) = oneshot::channel();
    let f: EngineFn = Box::new(move |engine, _now| {
        let r = (|| {
            let store = engine.store();
            let Some(project_id) = store.project_for_channel(channel) else {
                return Ok(None);
            };
            Ok(store
                .project(&project_id)?
                .and_then(|p| p.root_path.map(|root| PathBuf::from(root.as_ref()))))
        })();
        let _ = reply.send(r);
    });
    tx.send(Cmd::Engine(f))
        .map_err(|_| PostError::Store(GONE.into()))?;
    wait.await.map_err(|_| PostError::Store(GONE.into()))?
}

/// Ensures `scope`'s worktree before a claim (STRM-1078) so the claim
/// snapshots it. Returns a degrade note when there is nowhere to put
/// one — no project folder, a folder that is not a git repository, or
/// a repository with no commits yet to branch from — and the claim
/// simply works in the project folder. Other failures
/// (a recorded checkout since switched to another branch, a hook
/// timeout) stay errors: silently sharing the folder is the bug this
/// fixes, so the caller hears about the stale checkout instead.
async fn ensure_claim_worktree(
    tx: &mpsc::UnboundedSender<Cmd>,
    rt: &tokio::runtime::Handle,
    operations: Arc<tokio::sync::Mutex<()>>,
    scope: Scope,
) -> Result<Option<String>, PostError> {
    let Some(root) = claim_project_root(tx, scope.channel).await? else {
        return Ok(Some(
            "this project has no folder on this machine, so the claim works in the project folder"
                .into(),
        ));
    };
    let root = std::path::absolute(&root).map_err(|e| {
        PostError::Worktree(format!(
            "could not resolve project folder {}: {e}",
            root.display()
        ))
    })?;
    let (is_repo, has_head) = rt
        .spawn_blocking(move || {
            (
                crate::worktree::is_repository(&root),
                crate::worktree::has_head(&root),
            )
        })
        .await
        .map_err(|e| PostError::Worktree(format!("git task failed: {e}")))?;
    if !is_repo {
        return Ok(Some(
            "the project folder is not a git repository, so the claim works in the project folder"
                .into(),
        ));
    }
    if !has_head {
        return Ok(Some(
            "the project folder is a git repository with no commits yet, so the claim works in the project folder"
                .into(),
        ));
    }
    run_worktree_operation(tx, rt, operations, scope, false, false).await?;
    Ok(None)
}

/// Removes `scope`'s worktree after the holder's last claim in
/// `channel` released (STRM-1078): a clean checkout goes (its branch
/// is kept), while a dirty one — or another claim still open — keeps
/// it, and the returned note says so. Ignored files keep it too (a
/// forced discard stays an explicit `chat_worktree` choice). A clean
/// removal under a live session with a turn in flight is deferred by
/// the worktree plan (`removal_pending`, STRM-979) until that session
/// closes; the note says so instead of claiming the checkout went.
async fn remove_claim_worktree(
    tx: &mpsc::UnboundedSender<Cmd>,
    rt: &tokio::runtime::Handle,
    operations: Arc<tokio::sync::Mutex<()>>,
    scope: Scope,
    channel: ChannelId,
) -> Result<(bool, Option<String>), PostError> {
    let (reply, wait) = oneshot::channel();
    let agent = scope.agent;
    let worktree_channel = scope.channel;
    let f: EngineFn = Box::new(move |engine, _now| {
        let r: Result<(bool, bool), PostError> = (|| {
            let store = engine.store();
            let other_open = store.open_claims(channel)?.iter().any(|c| c.agent == agent);
            let recorded = store.agent_worktree(agent, worktree_channel)?.is_some();
            Ok((other_open, recorded))
        })();
        let _ = reply.send(r);
    });
    tx.send(Cmd::Engine(f))
        .map_err(|_| PostError::Store(GONE.into()))?;
    let (other_open, recorded) = wait.await.map_err(|_| PostError::Store(GONE.into()))??;
    if !recorded {
        return Ok((false, None));
    }
    if other_open {
        return Ok((
            false,
            Some("worktree kept: this agent still holds other claims in the channel".into()),
        ));
    }
    match run_worktree_operation(tx, rt, operations, scope, true, false).await {
        Ok(outcome) if outcome.removed => Ok((true, None)),
        Ok(outcome) if outcome.removal_pending => Ok((
            false,
            Some("worktree kept for now: its removal is deferred until this session closes".into()),
        )),
        Ok(_) => Ok((false, Some("worktree kept".into()))),
        Err(PostError::Worktree(e)) => Ok((false, Some(format!("worktree kept: {e}")))),
        Err(e) => Err(e),
    }
}

/// Runs a `chat_claim` tool call with its worktree tidy-up
/// (STRM-1078): an agent's claim first ensures the agent's git
/// worktree off the actor (the claim then snapshots its path), and
/// the holder's release or completion afterwards removes a clean
/// worktree or reports keeping a dirty one. `normal` is the plain
/// tool call, run in between; `message`/`release` are its parsed
/// shape, re-read here from the same args the caller forwards.
#[allow(clippy::too_many_arguments)]
async fn run_claim_tool<F, Fut>(
    tx: &mpsc::UnboundedSender<Cmd>,
    rt: &tokio::runtime::Handle,
    operations: Arc<tokio::sync::Mutex<()>>,
    scope: Scope,
    message: Option<MessageId>,
    release: bool,
    done: bool,
    normal: F,
) -> Result<Value, String>
where
    F: FnOnce(Option<bool>) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let Some(message) = message else {
        return normal(None).await;
    };
    let prep = claim_prep(tx, scope.agent, message).await.ok().flatten();
    let Some(prep) = prep else {
        return normal(None).await;
    };
    let merged = if done {
        compute_claim_merged(tx, rt, prep.channel, prep.branch.clone(), prep.pr.clone()).await
    } else {
        None
    };
    if !prep.is_agent {
        return normal(merged).await;
    }
    // The worktree is per agent x channel of the claimed message. A
    // claim can name a message in another channel of the same project
    // than the session's own; epoch 0 (the `Core::worktree` API's
    // scope) addresses that channel's selection without pretending to
    // be its live session, while the claim tool call itself still
    // runs — and is session-checked — under `scope`.
    let work_scope = if prep.channel == scope.channel {
        scope
    } else {
        Scope {
            agent: scope.agent,
            channel: prep.channel,
            epoch: 0,
        }
    };
    if release {
        let mut result = normal(merged).await?;
        let released = result
            .get("changed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !result
                .get("claimed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if released && prep.is_holder {
            let (removed, note) =
                remove_claim_worktree(tx, rt, operations, work_scope, prep.channel)
                    .await
                    .map_err(|e| e.to_string())?;
            if let Some(obj) = result.as_object_mut() {
                obj.insert("worktree_removed".into(), Value::Bool(removed));
                if let Some(note) = note {
                    obj.insert("worktree_note".into(), Value::String(note));
                }
            }
        }
        return Ok(result);
    }
    let mut note = None;
    if !prep.blocked {
        note = ensure_claim_worktree(tx, rt, operations.clone(), work_scope)
            .await
            .map_err(|e| e.to_string())?;
    }
    let mut result = normal(merged).await?;
    if let (Some(note), Some(obj)) = (note, result.as_object_mut()) {
        obj.insert("worktree_note".into(), Value::String(note));
    }
    Ok(result)
}

impl Core {
    /// Starts the runtime on the current tokio runtime. Returns the handle and
    /// the stream of UI events.
    pub async fn start(
        config: HostConfig,
        clock: Arc<dyn Clock>,
    ) -> Result<(Core, mpsc::UnboundedReceiver<CoreEvent>), StartError> {
        let store = match &config.db {
            // `Store::open` creates the directory privately when needed.
            Some(path) => Store::open(path),
            None => Store::open_in_memory(),
        }
        .map_err(|e| match e {
            OpenError::NewerSchema { .. } => StartError::NewerData(e),
            e => StartError::Other(format!("open database: {e}")),
        })?;
        let engine = Engine::new(store, config.policy.clone(), clock.now())
            .map_err(|e| format!("recover: {e}"))?;
        let (tx, rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let approval_outcomes = engine
            .approval_outcomes()
            .map_err(|e| format!("recover approval outcomes: {e}"))?;
        let approval_rules = engine
            .approval_rules()
            .map_err(|e| format!("recover approval rules: {e}"))?;
        let mode_overrides = engine
            .mode_overrides()
            .map_err(|e| format!("recover execution mode overrides: {e}"))?;
        let mut broker = RuntimeApprovalBroker::new(
            events_tx.clone(),
            Some(tx.clone()),
            clock.clone(),
            approval_outcomes,
        );
        broker.replace_mode_verified_providers(config.mode_verified_providers.clone());
        let approvals = Arc::new(broker);
        approvals.replace_rules(approval_rules);
        approvals.replace_mode_overrides(mode_overrides);
        let tokens = Arc::new(Tokens::default());
        let caller_tx = tx.clone();
        let worktree_operations = Arc::new(tokio::sync::Mutex::new(()));
        let caller_worktree_operations = worktree_operations.clone();
        let core_runtime = tokio::runtime::Handle::current();
        let caller_runtime = core_runtime.clone();
        let caller_approvals = approvals.clone();
        let caller: mcp::ToolCaller = Arc::new(move |scope: Scope, name: String, args: Value| {
            let tx = caller_tx.clone();
            let operations = caller_worktree_operations.clone();
            let rt = caller_runtime.clone();
            let approvals = caller_approvals.clone();
            Box::pin(async move {
                if mcp::requires_approval(&name, &args) {
                    return gated_chat_tool(&approvals, &tx, &rt, operations, scope, name, args)
                        .await;
                }
                execute_chat_tool(&tx, &rt, operations, scope, name, args).await
            })
        });
        let mcp_url = mcp::serve(config.mcp_bind, tokens.clone(), caller)
            .await
            .map_err(|e| format!("start chat MCP server: {e}"))?;
        let disk_floor_bytes = config.disk_floor_bytes;
        let disk_free_probe: DiskFreeProbe = config
            .disk_free_probe
            .unwrap_or_else(|| Arc::new(|path: &Path| system_disk_free(path)));
        let actor = Actor {
            engine,
            clock,
            tokens: tokens.clone(),
            mcp_url: mcp_url.clone(),
            bridge: config.bridge,
            default_cwd: config.default_cwd,
            agents: HashMap::new(),
            deferred: HashMap::new(),
            starting: true,
            slots: HashMap::new(),
            approvals: approvals.clone(),
            next_epoch: 1,
            tx: tx.clone(),
            events: events_tx,
            alive: true,
            deferred_dispatches: Vec::new(),
            blocked_dispatches: Vec::new(),
            revalidation_sequence: 0,
            revalidation_pending: false,
            revalidation_passes: 0,
            worktree_operations: worktree_operations.clone(),
            pending_removals: HashMap::new(),
            cleanup_handoffs: Vec::new(),
            shutdown_step: ShutdownStep::Idle,
            protected_paths: HashMap::new(),
            disk_floor_bytes,
            disk_free_probe,
        };
        tokio::spawn(actor.run(rx));
        Ok((
            Core {
                tx,
                mcp_url: Arc::from(mcp_url),
                tokens,
                approvals,
                rt: core_runtime,
                worktree_operations,
            },
            events_rx,
        ))
    }

    pub fn mcp_url(&self) -> &str {
        &self.mcp_url
    }

    /// Live (unrevoked) chat tokens. For tests and diagnostics.
    pub fn live_tokens(&self) -> usize {
        self.tokens.len()
    }

    /// Resolve a pending provider permission with one of its advertised choices.
    pub fn resolve_approval(&self, id: &ApprovalId, choice: &str) -> Result<(), String> {
        self.approvals.resolve(id, choice)
    }

    /// Leave a pending provider permission unanswered, closing the provider path.
    pub fn cancel_approval(&self, id: &ApprovalId) -> Result<(), String> {
        self.approvals.cancel(id)
    }

    /// CC-owned approval rules currently in effect (STRM-925), oldest first.
    pub fn approval_rules(&self) -> Result<Vec<ApprovalRule>, String> {
        self.approvals
            .rules
            .lock()
            .map(|rules| rules.clone())
            .map_err(|_| "approval rules lock poisoned".to_string())
    }

    /// Parses and applies one Settings line (`allow|ask|deny [@handle] <pattern>`,
    /// `remove <id>`) and returns the rules now in effect.
    pub async fn apply_approval_rule_input(&self, text: &str) -> Result<Vec<ApprovalRule>, String> {
        let text = text.to_string();
        let rules = self
            .with_engine(move |engine, now| {
                engine
                    .apply_approval_rule_input(now, &text)
                    .map_err(|e| e.to_string())
            })
            .await??;
        self.approvals.replace_rules(rules.clone());
        Ok(rules)
    }

    /// Adds one rule through the API (same validation as Settings) and
    /// returns the rules now in effect.
    pub async fn add_approval_rule(&self, spec: RuleSpec) -> Result<Vec<ApprovalRule>, String> {
        let all = self
            .with_engine(move |engine, now| {
                engine
                    .add_approval_rule(now, spec)
                    .map_err(|e| e.to_string())?;
                engine.approval_rules().map_err(|e| e.to_string())
            })
            .await??;
        self.approvals.replace_rules(all.clone());
        Ok(all)
    }

    /// Revokes one rule by id; returns whether a rule was removed.
    pub async fn remove_approval_rule(&self, id: &str) -> Result<bool, String> {
        let id = id.to_string();
        let removed = self
            .with_engine(move |engine, _| {
                engine.remove_approval_rule(&id).map_err(|e| e.to_string())
            })
            .await??;
        let all = self
            .with_engine(|engine, _| engine.approval_rules().map_err(|e| e.to_string()))
            .await??;
        self.approvals.replace_rules(all);
        Ok(removed)
    }

    /// Audit join: which stored rule auto-decided each approval request.
    pub async fn approval_rule_hits(&self) -> Result<Vec<RuleHit>, String> {
        self.with_engine(|engine, _| engine.approval_rule_hits().map_err(|e| e.to_string()))
            .await?
    }

    // ---------- execution modes (STRM-920 slice 1) ----------

    /// The mode overrides now in effect, any scope.
    pub async fn mode_overrides(&self) -> Result<Vec<ModeOverride>, String> {
        self.with_engine(|engine, _| engine.mode_overrides().map_err(|e| e.to_string()))
            .await?
    }

    /// The mode-change audit log, oldest first (who, when, scope, old/new).
    pub async fn mode_changes(&self) -> Result<Vec<ModeChange>, String> {
        self.with_engine(|engine, _| engine.mode_changes().map_err(|e| e.to_string()))
            .await?
    }

    /// The mode in effect for one (member, channel) request.
    pub async fn execution_mode(
        &self,
        member: MemberId,
        channel: ChannelId,
    ) -> Result<ExecutionMode, String> {
        self.with_engine(move |engine, _| {
            engine
                .execution_mode(member, channel)
                .map_err(|e| e.to_string())
        })
        .await?
    }

    /// Sets or clears the mode override at one scope. Human-only surface: the
    /// app calls this; no MCP tool or agent chat path exists for modes, and a
    /// future `/yolo` must route through here too. Every change is audited.
    pub async fn set_execution_mode(
        &self,
        scope: ModeScope,
        scope_id: &str,
        mode: Option<ExecutionMode>,
        actor: &str,
    ) -> Result<Vec<ModeOverride>, String> {
        let scope_id = scope_id.to_string();
        let actor = actor.to_string();
        let approvals = self.approvals.clone();
        let overrides = self
            .with_engine(move |engine, now| -> Result<Vec<ModeOverride>, String> {
                let overrides = engine
                    .set_execution_mode(now, scope, &scope_id, mode, &actor)
                    .map_err(|e| e.to_string())?;
                // Publish in commit order inside the engine actor: a slow or
                // dropped caller cannot leave the broker on a stale snapshot
                // after the commit.
                approvals.replace_mode_overrides(overrides.clone());
                Ok(overrides)
            })
            .await??;
        Ok(overrides)
    }

    /// Most recently recorded handling outcome for a provider permission.
    pub fn approval_outcome(
        &self,
        id: &ApprovalId,
    ) -> Result<Option<crate::approval::ApprovalOutcome>, String> {
        self.approvals
            .outcomes
            .lock()
            .map(|state| state.outcomes.get(id).cloned())
            .map_err(|_| "approval outcome lock poisoned".to_string())
    }

    /// Runs `f` on the engine inside the actor and returns its result.
    pub async fn with_engine<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Engine, Millis) -> R + Send + 'static,
    ) -> Result<R, String> {
        let (reply, wait) = oneshot::channel();
        let f: EngineFn = Box::new(move |engine, now| {
            let _ = reply.send(f(engine, now));
        });
        self.tx.send(Cmd::Engine(f)).map_err(|_| GONE.to_string())?;
        wait.await.map_err(|_| GONE.to_string())
    }

    /// Creates the project `id` or refreshes its display name and the folder
    /// it was last seen in (`root`). Deciding *which* id a folder gets, and
    /// asking the user when that changes, is the caller's job; this grants
    /// no one access to anything.
    pub async fn ensure_project(
        &self,
        id: ProjectId,
        name: &str,
        root: Option<&str>,
    ) -> Result<Project, String> {
        let (name, root) = (name.to_string(), root.map(str::to_string));
        self.with_engine(move |e, now| e.ensure_project(&id, &name, root.as_deref(), now))
            .await?
            .map_err(|e| e.to_string())
    }

    pub async fn project(&self, id: ProjectId) -> Result<Option<Project>, String> {
        self.with_engine(move |e, _| crate::store::project(e.conn(), &id))
            .await?
            .map_err(|e| e.to_string())
    }

    /// The project last opened from `root`, if any.
    pub async fn project_by_root(&self, root: &str) -> Result<Option<Project>, String> {
        let root = root.to_string();
        self.with_engine(move |e, _| crate::store::project_by_root(e.conn(), &root))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Every project, oldest first.
    pub async fn projects(&self) -> Result<Vec<Project>, String> {
        self.with_engine(|e, _| crate::store::projects(e.conn()))
            .await?
            .map_err(|e| e.to_string())
    }

    /// The migrated "Imported" project, while no folder has adopted it. Never
    /// a project with a folder.
    pub async fn unclaimed_import(&self) -> Result<Option<Project>, String> {
        self.with_engine(|e, _| crate::store::unclaimed_import(e.conn()))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Makes the unclaimed import `id` the project of the folder `root`,
    /// named `name`, once. Fails if `id` is not (or no longer) an unclaimed
    /// import without a folder. Grants no one anything.
    pub async fn adopt_import(
        &self,
        id: ProjectId,
        name: &str,
        root: &str,
    ) -> Result<Project, String> {
        let (name, root) = (name.to_string(), root.to_string());
        self.with_engine(move |e, _| e.adopt_import(&id, &name, &root))
            .await?
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "that history is no longer available to adopt".to_string())
    }

    /// Whether anything was ever said in `id`'s channels.
    pub async fn project_has_messages(&self, id: ProjectId) -> Result<bool, String> {
        self.with_engine(move |e, _| {
            let Ok(ws) = e.store().project_workspace(&id) else {
                return Ok(false);
            };
            ws.query_row("SELECT EXISTS(SELECT 1 FROM messages)", [], |r| r.get(0))
        })
        .await?
        .map_err(|e| e.to_string())
    }

    /// Deletes `id` if it has no folder, no messages and isn't the unclaimed
    /// import (see `store::forget_empty_project`). Returns whether it went.
    pub async fn forget_empty_project(&self, id: ProjectId) -> Result<bool, String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::DeleteProject {
                id,
                forget_empty: true,
                reply,
            })
            .map_err(|_| GONE.to_string())?;
        match wait.await.map_err(|_| GONE.to_string())?? {
            DeleteProjectOutcome::NotFound => Ok(false),
            DeleteProjectOutcome::Deleted | DeleteProjectOutcome::DeletedWithCleanupError(_) => {
                Ok(true)
            }
        }
    }

    /// Deletes a project and all its data (STRM-952). Unlike
    /// `forget_empty_project`, this removes projects even with a folder or
    /// messages. The folder on disk and `.chaos/project.toml` are never
    /// touched. Fails if this is the last remaining project.
    ///
    /// Once the catalog deletion commits, a failure to remove the project's
    /// data directory is returned as
    /// [`DeleteProjectOutcome::DeletedWithCleanupError`] rather than `Err`, so
    /// callers can tell a committed deletion from a refused one and
    /// reconcile UI state.
    pub async fn delete_project(&self, id: ProjectId) -> Result<DeleteProjectOutcome, String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::DeleteProject {
                id,
                forget_empty: false,
                reply,
            })
            .map_err(|_| GONE.to_string())?;
        wait.await.map_err(|_| GONE.to_string())?
    }

    /// Archives a project (STRM-951): hidden from project lists, full history
    /// kept in the DB. No runtime teardown — the project's DB and channels
    /// stay as they are. Returns whether a row changed.
    pub async fn archive_project(&self, id: ProjectId) -> Result<bool, String> {
        self.with_engine(move |e, now| crate::store::archive_project_row(e.conn(), &id, now))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Restores an archived project (STRM-951). Returns whether a row changed.
    pub async fn unarchive_project(&self, id: ProjectId) -> Result<bool, String> {
        self.with_engine(move |e, _| crate::store::unarchive_project_row(e.conn(), &id))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Renames a project. Its id, channels and history stay.
    pub async fn rename_project(&self, id: ProjectId, name: &str) -> Result<(), String> {
        let name = name.to_string();
        self.with_engine(move |e, _| crate::store::rename_project(e.conn(), &id, &name))
            .await?
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// The channel `name` in `project`, created if new. Channel names are
    /// only unique within a project.
    pub async fn channel(&self, project: &ProjectId, name: &str) -> Result<Channel, String> {
        let (project, name) = (project.clone(), name.to_string());
        self.with_engine(move |e, now| e.ensure_channel(&project, &name, now))
            .await?
            .map_err(|e| e.to_string())
    }

    /// A project's channels, in `::N` order.
    pub async fn channels(&self, project: &ProjectId) -> Result<Vec<Channel>, String> {
        let project = project.clone();
        self.with_engine(move |e, _| e.store().channels_in_project(&project))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Every project with its channels, oldest project first, each project's
    /// channels in `::N` order. The cross-project chat list is built from this
    /// one answer so a stale per-project loop cannot interleave (STRM-737).
    pub async fn project_catalog(&self) -> Result<Vec<(Project, Vec<Channel>)>, String> {
        self.with_engine(|e, _| e.store().project_catalog())
            .await?
            .map_err(|e| e.to_string())
    }

    /// Workspace-level chats (STRM-745). v1: one chat per channel.
    pub async fn chats(&self) -> Result<Vec<Chat>, String> {
        self.with_engine(|e, _| e.store().chats())
            .await?
            .map_err(|e| e.to_string())
    }

    /// Renames a channel. Its id, `::N` and history stay.
    pub async fn rename_channel(&self, channel: ChannelId, name: &str) -> Result<(), String> {
        let name = name.to_string();
        self.with_engine(move |e, _| e.store().rename_channel(channel, &name))
            .await?
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Grants `member` membership of `project` (the permission to join its
    /// channels).
    pub async fn join_project(&self, project: &ProjectId, member: MemberId) -> Result<(), String> {
        let project = project.clone();
        self.with_engine(move |e, now| e.join_project(&project, member, now))
            .await?
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Joins `member` to `channel`. Refused (`not_a_project_member`) unless
    /// the member already belongs to the channel's project.
    pub async fn join(&self, member: MemberId, channel: ChannelId) -> Result<(), String> {
        self.with_engine(move |e, now| {
            let m = crate::store::member(e.conn(), member)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            e.join(channel, &m, now)
        })
        .await?
        .map_err(|e| e.to_string())
    }

    /// A human member, created if new, made a member of `channel`'s project
    /// and joined to `channel`. Calling this is the host granting that
    /// person the project (the person at the keyboard, for the app).
    ///
    /// The display name also reaches the member like a nickname (`@name`),
    /// so people who read the name in the room can address them with it; the
    /// handle keeps working either way (STRM-644 follow-up).
    pub async fn human(
        &self,
        handle: &str,
        name: &str,
        channel: ChannelId,
    ) -> Result<Member, String> {
        Ok(self.human_with_alias(handle, name, channel).await?.member)
    }

    /// Same as [`Core::human`], but also reports whether the display name
    /// became an `@` alias. Callers that rename a person use this to explain a
    /// name that can't be addressed (STRM-833).
    pub async fn human_with_alias(
        &self,
        handle: &str,
        name: &str,
        channel: ChannelId,
    ) -> Result<HumanIdentity, String> {
        let (handle, name) = (handle.to_string(), name.to_string());
        self.with_engine(move |e, now| {
            let m = e.ensure_member(MemberKind::Human, &handle, &name)?;
            let ch = e
                .store()
                .channel(channel)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            e.join_project(&ch.project, m.id, now)?;
            e.join(channel, &m, now)?;
            let (alias, refused) = sync_human_nickname(e, &m, now)?;
            Ok::<_, rusqlite::Error>(HumanIdentity {
                member: m,
                alias,
                refused,
            })
        })
        .await?
        .map_err(|e| e.to_string())
    }

    /// Adds an agent to `channel` (joins it with the backfill cursor and runs
    /// the adapter's probe). No session starts until the agent is woken.
    ///
    /// This is the host's explicit grant: the agent also becomes a member of
    /// the channel's project. Nothing an agent does can reach this path.
    pub async fn add_agent(&self, spec: AgentSpec, channel: ChannelId) -> Result<Member, String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::AddAgent {
                spec,
                channel,
                reply,
            })
            .map_err(|_| GONE.to_string())?;
        wait.await.map_err(|_| GONE.to_string())?
    }

    /// Adds a model member to `channel`'s project roster and joins it to
    /// `channel`, like [`Core::add_agent`]. Idempotent: the same harness and
    /// model is always the same member, so this also re-registers roster
    /// members at startup. One harness can host many members (one adapter
    /// each).
    pub async fn add_model_member(
        &self,
        spec: MemberSpec,
        channel: ChannelId,
    ) -> Result<crate::roster::ModelMember, String> {
        let (harness, model, name) = (
            spec.harness.clone(),
            spec.model.clone(),
            spec.model_name.clone(),
        );
        let mm = self
            .with_engine(move |e, now| {
                let project = e
                    .store()
                    .channel(channel)?
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?
                    .project;
                let core = e.conn();
                let mm =
                    crate::roster::ensure_model_member(core, &harness, model.as_deref(), &name)?;
                crate::roster::roster_add(core, &project, mm.member.id, now)?;
                Ok::<_, rusqlite::Error>(mm)
            })
            .await?
            .map_err(|e| e.to_string())?;
        self.add_agent(
            AgentSpec {
                handle: mm.member.handle.to_string(),
                name: mm.model_name.to_string(),
                adapter: spec.adapter,
                cwd: spec.cwd,
                ping_answers: None,
            },
            channel,
        )
        .await?;
        Ok(mm)
    }

    /// How many dispatches are held rather than delivered: waiting for their
    /// agent to register, for a batch read to succeed, or for a sleeping agent
    /// to wake.
    #[doc(hidden)]
    pub async fn held_dispatch_count(&self) -> Result<usize, String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::HeldDispatches { reply })
            .map_err(|_| GONE.to_string())?;
        wait.await.map_err(|_| GONE.to_string())
    }

    /// How many times the host has re-read the batches of dispatches held
    /// because a read failed (STRM-850). Only one retry sequence runs at a
    /// time (STRM-856), so this grows by at most one per backoff step.
    #[doc(hidden)]
    pub async fn revalidation_passes(&self) -> Result<u64, String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::RevalidationPasses { reply })
            .map_err(|_| GONE.to_string())?;
        wait.await.map_err(|_| GONE.to_string())
    }

    /// Releases dispatches held while the startup roster was being registered.
    ///
    /// Startup recovery runs before the app has built any adapters, so its
    /// dispatches would otherwise fail with "this agent is not configured in
    /// this run" (STRM-810). The app calls this once every agent it is going to
    /// register has been added; agents still unknown at that point fail like
    /// any other misconfigured dispatch.
    ///
    /// Every caller of [`Core::start`] has to call this, tests included:
    /// recovered work has no timeout and is not released by registration
    /// alone. Work created before it (a post, an activation) is not held; if
    /// a later registration replaces its agent's adapter, that work moves to
    /// the new adapter (STRM-857).
    pub async fn roster_ready(&self) -> Result<(), String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::RosterReady { reply })
            .map_err(|_| GONE.to_string())?;
        wait.await.map_err(|_| GONE.to_string())
    }

    /// Takes a member off `project`'s roster and out of its channels; any
    /// session it had there is interrupted and closed, and anything still
    /// owed to it is dropped (see `roster::leave_project`). Its messages
    /// stay.
    pub async fn remove_member(&self, project: &ProjectId, member: MemberId) -> Result<(), String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::RemoveMember {
                project: project.clone(),
                member,
                reply,
            })
            .map_err(|_| GONE.to_string())?;
        wait.await.map_err(|_| GONE.to_string())?
    }

    /// The project's model members, in the order they were added.
    pub async fn roster(
        &self,
        project: &ProjectId,
    ) -> Result<Vec<crate::roster::ModelMember>, String> {
        let project = project.clone();
        self.with_engine(move |e, _| crate::roster::roster(e.conn(), &project))
            .await?
            .map_err(|e| e.to_string())
    }

    /// True the first time it is asked for `project`: the caller then applies
    /// the initial roster decision for that project. Afterwards the roster is
    /// the user's.
    pub async fn seed_roster_once(&self, project: &ProjectId) -> Result<bool, String> {
        let project = project.clone();
        self.with_engine(move |e, now| e.store_tx(|c| crate::roster::mark_seeded(c, &project, now)))
            .await?
            .map_err(|e| e.to_string())
    }

    /// The harness's cached model list (empty until it reported one).
    pub async fn harness_models(
        &self,
        harness: &str,
    ) -> Result<Vec<crate::harness::ModelInfo>, String> {
        let harness = harness.to_string();
        self.with_engine(move |e, _| crate::roster::harness_models(e.conn(), &harness))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Asks `adapter` for its harness's models (`AgentAdapter::list_models`)
    /// and caches a non-empty answer in the store. Spawns the harness once,
    /// on core's own runtime (the `rt` handle), so this is safe to await
    /// from any executor; a panic inside the adapter comes back as an error
    /// instead of taking the caller down. Callers run it in the background
    /// (at startup, or when a cached list is stale), never while the user
    /// waits.
    pub async fn discover_models(
        &self,
        harness: &str,
        adapter: Arc<dyn AgentAdapter>,
        cwd: PathBuf,
    ) -> Result<Vec<crate::harness::ModelInfo>, String> {
        let listed = self
            .rt
            .spawn(async move { adapter.list_models(cwd).await })
            .await
            .map_err(|e| {
                if e.is_panic() {
                    "the harness adapter panicked while listing models".to_string()
                } else {
                    "listing models was cancelled".to_string()
                }
            })?;
        let found = match listed {
            None => return Ok(Vec::new()),
            Some(r) => r.map_err(|e| e.to_string())?,
        };
        if !found.is_empty() {
            let (h, models) = (harness.to_string(), found.clone());
            self.with_engine(move |e, now| {
                e.store_tx(|c| crate::roster::set_harness_models(c, &h, &models, now))
            })
            .await?
            .map_err(|e| e.to_string())?;
        }
        Ok(found)
    }

    /// Probes `harness` for its models in the background (on core's runtime,
    /// like [`Core::discover_models`]) and writes a non-empty answer to the
    /// on-disk model cache in `cache_dir` under `version` (see
    /// `model_cache`). Returns what was cached.
    pub async fn probe_models(
        &self,
        harness: &str,
        version: &str,
        adapter: Arc<dyn AgentAdapter>,
        cwd: PathBuf,
        cache_dir: PathBuf,
    ) -> Result<crate::model_cache::CachedModels, String> {
        let found = self.discover_models(harness, adapter, cwd).await?;
        if found.is_empty() {
            return Err("it listed no models".to_string());
        }
        let cached = crate::model_cache::CachedModels::new(
            harness,
            version,
            crate::model_cache::now_secs(),
            &found,
        );
        let to_save = cached.clone();
        self.rt
            .spawn_blocking(move || crate::model_cache::save(&cache_dir, &to_save))
            .await
            .map_err(|_| "saving the model list was cancelled".to_string())?
            .map_err(|e| format!("could not save the model list: {e}"))?;
        Ok(cached)
    }

    /// Every agent member core has ever had, including removed ones (their
    /// messages stay, and read as a previous agent's).
    pub async fn agent_members(&self) -> Result<Vec<MemberId>, String> {
        self.with_engine(|e, _| crate::store::agent_member_ids(e.conn()))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Every `@token` of an agent that was in `project` and has been
    /// removed from it, as `(member, token)` (see
    /// [`crate::store::former_project_agent_mention_tokens`]).
    pub async fn former_project_agent_mention_tokens(
        &self,
        project: &ProjectId,
    ) -> Result<Vec<(MemberId, Arc<str>)>, String> {
        let project = project.clone();
        self.with_engine(move |e, _| e.store().former_project_agent_mention_tokens(&project))
            .await?
            .map_err(|e| e.to_string())
    }

    pub async fn post(
        &self,
        author: MemberId,
        channel: ChannelId,
        body: &str,
        reply_to: Option<MessageId>,
    ) -> Result<Message, PostError> {
        let body = body.to_string();
        self.with_engine(move |e, now| {
            e.post(
                now,
                PostRequest {
                    author,
                    channel,
                    body: &body,
                    reply_to,
                    origin: Origin::Composer,
                    client_request_id: None,
                },
            )
            .map(|p| p.message)
        })
        .await
        .map_err(PostError::Store)?
    }

    /// Adds (`add`) or removes `member`'s reaction. Idempotent, and never a
    /// wake (see [`Engine::react`]).
    pub async fn react(
        &self,
        member: MemberId,
        message: MessageId,
        emoji: &str,
        add: bool,
    ) -> Result<Reacted, PostError> {
        let emoji = emoji.to_string();
        self.with_engine(move |e, now| e.react(now, member, message, &emoji, add))
            .await
            .map_err(PostError::Store)?
    }

    /// Pins (`pinned`) or unpins a message for everyone in its channel.
    /// Idempotent, and never a wake (see [`Engine::pin`]).
    pub async fn pin(
        &self,
        member: MemberId,
        message: MessageId,
        pinned: bool,
    ) -> Result<bool, PostError> {
        self.with_engine(move |e, now| e.pin(now, member, message, pinned))
            .await
            .map_err(PostError::Store)?
    }

    /// The channel's pinned messages, newest pin first.
    pub async fn pins(&self, channel: ChannelId) -> Result<Vec<MessageId>, String> {
        self.with_engine(move |e, _| e.store().pins(channel))
            .await?
            .map_err(|e| e.to_string())
    }

    /// STRM-1078 tidy-up after a claim release or completion through
    /// this API: the holder's clean worktree is removed. Best-effort
    /// (see `claim`): the tool path reports the outcome, this API has
    /// no note field to report it in.
    async fn tidy_released_claim_worktree(
        &self,
        member: MemberId,
        prep: &Option<ClaimPrep>,
        released_by_holder: bool,
    ) {
        let Some(p) = prep else { return };
        if !released_by_holder || !p.is_agent || !p.is_holder {
            return;
        }
        let _ = remove_claim_worktree(
            &self.tx,
            &self.rt,
            self.worktree_operations.clone(),
            Scope {
                agent: member,
                channel: p.channel,
                epoch: 0,
            },
            p.channel,
        )
        .await;
    }

    /// Claims (`claim` true) or releases a message's claim for `member`
    /// (STRM-340). Idempotent against the current holder, and never a
    /// wake (see [`Engine::claim`]). A human member force-releases.
    pub async fn claim(
        &self,
        member: MemberId,
        message: MessageId,
        claim: bool,
    ) -> Result<crate::engine::ClaimOutcome, PostError> {
        // STRM-1078: like the `chat_claim` tool, an agent's claim
        // ensures its worktree first (the claim snapshots the path)
        // and the holder's release removes a clean one afterwards.
        // The tool path reports the kept/removed note; this API has
        // no note field, so the tidy-up here is best-effort.
        let prep = claim_prep(&self.tx, member, message).await.ok().flatten();
        let ensure_scope = match (&prep, claim) {
            (Some(p), true) if p.is_agent && !p.blocked => Some(Scope {
                agent: member,
                channel: p.channel,
                epoch: 0,
            }),
            _ => None,
        };
        if let Some(scope) = ensure_scope {
            ensure_claim_worktree(&self.tx, &self.rt, self.worktree_operations.clone(), scope)
                .await?;
        }
        let outcome = self
            .with_engine(move |e, now| e.claim(now, member, message, claim, false))
            .await
            .map_err(PostError::Store)??;
        self.tidy_released_claim_worktree(
            member,
            &prep,
            !claim && outcome.changed && outcome.claim.is_none(),
        )
        .await;
        Ok(outcome)
    }

    /// Completes (`member`'s or, for a human, anyone's) claim on
    /// `message` through the cross-model review gate (STRM-342).
    /// Blocked completions change nothing and report the gate in the
    /// outcome; a human completing past the gate records an override.
    pub async fn complete_claim(
        &self,
        member: MemberId,
        message: MessageId,
    ) -> Result<crate::engine::ClaimOutcome, PostError> {
        // STRM-1078: completing is a release for worktree tidy-up
        // (see `claim`): the holder's clean worktree is removed.
        let prep = claim_prep(&self.tx, member, message).await.ok().flatten();
        // STRM-1079: compute the local-git merged verdict off the actor and
        // pass it in; the engine never shells out.
        let merged = match &prep {
            Some(p) => {
                compute_claim_merged(
                    &self.tx,
                    &self.rt,
                    p.channel,
                    p.branch.clone(),
                    p.pr.clone(),
                )
                .await
            }
            None => None,
        };
        let meta = crate::engine::ClaimMeta {
            merged,
            ..Default::default()
        };
        let outcome = self
            .with_engine(move |e, now| {
                let has_meta = meta.merged.is_some();
                e.claim_episode_with_meta(
                    now,
                    member,
                    message,
                    false,
                    None,
                    true,
                    has_meta.then_some(&meta),
                )
            })
            .await
            .map_err(PostError::Store)??;
        self.tidy_released_claim_worktree(
            member,
            &prep,
            outcome.changed && outcome.claim.is_none(),
        )
        .await;
        Ok(outcome)
    }

    /// Records `reviewer`'s review of the claimed work in `message`
    /// (STRM-342). Never a wake (see [`Engine::review`]).
    pub async fn review(
        &self,
        reviewer: MemberId,
        message: MessageId,
        outcome: ReviewOutcome,
        note: Option<&str>,
    ) -> Result<crate::engine::Reviewed, PostError> {
        let note = note.map(str::to_string);
        self.with_engine(move |e, now| e.review(now, reviewer, message, outcome, note.as_deref()))
            .await
            .map_err(PostError::Store)?
    }

    /// The channel's open claims, oldest first (STRM-340).
    pub async fn open_claims(&self, channel: ChannelId) -> Result<Vec<Claim>, String> {
        self.with_engine(move |e, _| e.store().open_claims(channel))
            .await?
            .map_err(|e| e.to_string())
    }

    /// The channel's newest `limit` reviews, oldest first (STRM-342,
    /// STRM-1021: the app hydrates review state for loaded messages).
    pub async fn reviews(
        &self,
        channel: ChannelId,
        limit: usize,
    ) -> Result<Vec<crate::types::Review>, String> {
        self.with_engine(move |e, _| e.store().recent_reviews(channel, limit))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Gets (`remove` false) or removes (`remove` true) `member`'s git
    /// worktree for `channel`'s project (STRM-692). Removal refuses
    /// while the worktree is dirty (ignored files only with `force`);
    /// the branch is always kept. The git subprocess runs on a
    /// blocking task outside the core actor (plan/apply round-trips
    /// bookend it), so a slow hook cannot stall the room.
    pub async fn worktree(
        &self,
        member: MemberId,
        channel: ChannelId,
        remove: bool,
        force: bool,
    ) -> Result<crate::engine::WorktreeOutcome, PostError> {
        run_worktree_operation(
            &self.tx,
            &self.rt,
            self.worktree_operations.clone(),
            Scope {
                agent: member,
                channel,
                epoch: 0,
            },
            remove,
            force,
        )
        .await
    }

    /// The open project's visible protected-path list: every built-in entry
    /// plus user-added entries (STRM-922).
    pub async fn protected_paths(&self, project: ProjectId) -> Result<ProtectedPathsView, String> {
        self.with_engine(move |e, _| {
            e.project_protected_paths(&project)
                .map(|p| p.view())
                .map_err(|e| e.to_string())
        })
        .await?
    }

    /// Replaces the project's user-added protected path entries (`None`
    /// clears them; built-ins always remain) and updates live sessions.
    pub async fn set_protected_paths(
        &self,
        project: ProjectId,
        entries: Option<Vec<String>>,
    ) -> Result<ProtectedPathsView, String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::SetProtectedPaths {
                project,
                entries,
                reply,
            })
            .map_err(|_| GONE.to_string())?;
        wait.await.map_err(|_| GONE.to_string())?.map(|p| p.view())
    }

    /// The project's per-agent daily token ceilings (`member -> tokens`).
    pub async fn usage_ceilings(
        &self,
        project: ProjectId,
    ) -> Result<BTreeMap<MemberId, u64>, String> {
        self.with_engine(move |e, _| {
            e.usage_ceilings(&project)
                .map(|m| m.into_iter().map(|(k, v)| (k, v.tokens)).collect())
                .map_err(|e| e.to_string())
        })
        .await?
    }

    /// Sets (`Some(tokens)`) or clears (`None`) an agent's daily token ceiling
    /// in the project (STRM-1083). A released agent's pending work is pumped
    /// at once.
    pub async fn set_usage_ceiling(
        &self,
        project: ProjectId,
        member: MemberId,
        tokens: Option<u64>,
    ) -> Result<Option<u64>, String> {
        self.with_engine(move |e, now| {
            e.set_usage_ceiling(now, &project, member, tokens)
                .map_err(|e| e.to_string())
        })
        .await?
    }

    /// Current recorded usage snapshot for a channel (tokens, cost, context,
    /// trend and any ceiling hold). Local store rows only.
    pub async fn usage_snapshot(
        &self,
        channel: ChannelId,
    ) -> Result<crate::usage::ChannelUsageSnapshot, String> {
        self.with_engine(move |e, now| e.usage_snapshot(channel, now).map_err(|e| e.to_string()))
            .await?
    }

    /// Appends one user entry to the project's protected path list and
    /// updates live sessions.
    pub async fn add_protected_path(
        &self,
        project: ProjectId,
        entry: &str,
    ) -> Result<ProtectedPathsView, String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::AddProtectedPath {
                project,
                entry: entry.to_string(),
                reply,
            })
            .map_err(|_| GONE.to_string())?;
        wait.await.map_err(|_| GONE.to_string())?.map(|p| p.view())
    }

    /// The project's list of reactions that answer a ping, as stored (`["*"]`
    /// or emoji), or `None` when it uses the default (✅, 👍).
    pub async fn ping_answer_reactions(
        &self,
        project: ProjectId,
    ) -> Result<Option<Vec<String>>, String> {
        self.with_engine(move |e, _| e.project_ping_answers(&project))
            .await?
            .map(|p| p.map(|p| p.to_list()))
            .map_err(|e| e.to_string())
    }

    /// Validates and saves the project's list of reactions that answer a
    /// ping (`None` goes back to the default). Junk is rejected whole with an
    /// error naming each bad entry. Returns the list now in effect.
    pub async fn set_ping_answer_reactions(
        &self,
        project: ProjectId,
        entries: Option<Vec<String>>,
    ) -> Result<Vec<String>, String> {
        self.with_engine(move |e, now| {
            e.set_project_ping_answers(now, &project, entries.as_deref())
                .map(|p| p.to_list())
                .map_err(|e| e.to_string())
        })
        .await?
    }

    /// `member`'s nicknames (STRM-560), oldest first. Each reaches the member
    /// with `@` exactly like its handle.
    pub async fn nicknames(&self, member: MemberId) -> Result<Vec<Arc<str>>, String> {
        self.with_engine(move |e, _| e.nicknames(member).map_err(|e| e.to_string()))
            .await?
    }

    /// Gives `member` a nickname. Refused (with a message saying why) when
    /// it is not a mention token, is @everyone/@all/@here/@channel, or already
    /// reaches someone as a handle or nickname. Returns its nicknames now.
    pub async fn add_nickname(
        &self,
        member: MemberId,
        nickname: &str,
    ) -> Result<Vec<Arc<str>>, String> {
        let nickname = nickname.to_string();
        self.with_engine(move |e, now| {
            e.add_nickname(now, member, &nickname)
                .map_err(|e| e.to_string())
        })
        .await?
    }

    /// Takes a nickname away from `member`. Returns its nicknames now.
    pub async fn remove_nickname(
        &self,
        member: MemberId,
        nickname: &str,
    ) -> Result<Vec<Arc<str>>, String> {
        let nickname = nickname.to_string();
        self.with_engine(move |e, _| {
            e.remove_nickname(member, &nickname)
                .map_err(|e| e.to_string())
        })
        .await?
    }

    /// A roster model member's own list of reactions that answer a ping, as
    /// stored, or `None` when it follows the project setting.
    pub async fn member_ping_answer_reactions(
        &self,
        member: MemberId,
    ) -> Result<Option<Vec<String>>, String> {
        self.with_engine(move |e, _| e.member_ping_answers(member))
            .await?
            .map(|p| p.map(|p| p.to_list()))
            .map_err(|e| e.to_string())
    }

    /// Validates and saves a roster model member's own list of reactions
    /// that answer a ping (`None` clears it). It wins over the project
    /// setting; an `agents.json` list still wins over it. Returns the
    /// member's own list now (`None`: it follows the project).
    pub async fn set_member_ping_answer_reactions(
        &self,
        member: MemberId,
        entries: Option<Vec<String>>,
    ) -> Result<Option<Vec<String>>, String> {
        self.with_engine(move |e, _| {
            e.set_member_ping_answers(member, entries.as_deref())
                .map(|p| p.map(|p| p.to_list()))
                .map_err(|e| e.to_string())
        })
        .await?
    }

    /// Whether a roster model member receives normal (broadcast) messages
    /// (STRM-657). `None` when the agent has no preference stored.
    pub async fn member_wake_normal_messages(
        &self,
        member: MemberId,
    ) -> Result<Option<bool>, String> {
        self.with_engine(move |e, _| e.member_wake_normal_messages(member))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Sets whether a roster model member receives normal (broadcast)
    /// messages (STRM-657). Err when the agent is not a roster model member.
    pub async fn set_member_wake_normal_messages(
        &self,
        member: MemberId,
        enabled: bool,
    ) -> Result<(), String> {
        self.with_engine(move |e, _| {
            e.set_member_wake_normal_messages(member, enabled)
                .map_err(|e| e.to_string())
        })
        .await?
    }

    // --- Agent lifecycle (STRM-686) -------------------------------------

    /// Global lifecycle of an agent. With no stored state it is Sleeping.
    pub async fn agent_lifecycle(&self, member: MemberId) -> Result<LifecycleState, String> {
        self.with_engine(move |e, _| e.agent_lifecycle(member))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Set global lifecycle. `forced_sleep` records an explicit user action;
    /// activation clears it. Sleeping memberships are left untouched.
    /// Activation re-pumps work queued while the agent slept: lifecycle
    /// gates dispatch, so queued work would otherwise wait for the next post.
    pub async fn set_agent_lifecycle(
        &self,
        member: MemberId,
        state: LifecycleState,
        forced_sleep: bool,
    ) -> Result<(), String> {
        self.with_engine(move |e, now| {
            e.set_agent_lifecycle(member, state, forced_sleep)
                .map_err(|e| e.to_string())?;
            if state == LifecycleState::Active {
                let channels = e
                    .store()
                    .channels_with_pending(member)
                    .map_err(|e| e.to_string())?;
                for channel in channels {
                    e.pump(now, member, channel);
                }
            }
            Ok(())
        })
        .await?
    }

    /// Whether an agent was put to sleep by an explicit user action.
    pub async fn agent_forced_sleep(&self, member: MemberId) -> Result<bool, String> {
        self.with_engine(move |e, _| e.agent_forced_sleep(member))
            .await?
            .map_err(|e| e.to_string())
    }

    /// One agent's participation state in one chat.
    pub async fn chat_membership_lifecycle(
        &self,
        chat: ChatId,
        member: MemberId,
    ) -> Result<MembershipState, String> {
        self.with_engine(move |e, _| e.chat_membership_lifecycle(chat, member))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Set one chat membership's state. The chat and agent must exist.
    /// Activation re-pumps that chat's queued work (lifecycle gates
    /// dispatch).
    pub async fn set_chat_membership_lifecycle(
        &self,
        chat: ChatId,
        member: MemberId,
        state: MembershipState,
        forced_sleep: bool,
    ) -> Result<(), String> {
        self.with_engine(move |e, now| {
            e.set_chat_membership_lifecycle(chat, member, state, forced_sleep)
                .map_err(|e| e.to_string())?;
            if state == MembershipState::Active {
                let channels = e.store().chat_channels(chat).map_err(|e| e.to_string())?;
                for channel in channels {
                    e.pump(now, member, channel);
                }
            }
            Ok(())
        })
        .await?
    }

    /// Whether this chat membership was explicitly force-slept by the user.
    pub async fn chat_membership_forced_sleep(
        &self,
        chat: ChatId,
        member: MemberId,
    ) -> Result<bool, String> {
        self.with_engine(move |e, _| e.chat_membership_forced_sleep(chat, member))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Precedence check for a candidate wake, exposed for UI/tests.
    pub async fn effective_delivery(
        &self,
        member: MemberId,
        channel: ChannelId,
        reason: WakeReason,
    ) -> Result<DeliveryDecision, String> {
        self.with_engine(move |e, _| e.effective_delivery(member, channel, reason))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Reactions on the messages of `channel` after `after_seq`, oldest first
    /// (load them with the history they belong to).
    pub async fn reactions(
        &self,
        channel: ChannelId,
        after_seq: Seq,
    ) -> Result<Vec<Reaction>, String> {
        self.with_engine(move |e, _| e.store().reactions_after_seq(channel, after_seq))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Reactions on specific messages of `channel`, oldest first across all
    /// requested messages (for pinned messages that fall outside the recent
    /// history window).
    pub async fn reactions_for_messages(
        &self,
        channel: ChannelId,
        message_ids: Vec<MessageId>,
    ) -> Result<Vec<Reaction>, String> {
        self.with_engine(move |e, _| -> crate::store::Result<Vec<Reaction>> {
            let mut out = Vec::new();
            for id in message_ids {
                out.extend(e.store().reactions_for_message(channel, id)?);
            }
            // Each message's own list is oldest first; the caller reads one
            // combined oldest-first sequence, with a deterministic tie-break
            // for reactions sharing a timestamp.
            out.sort_by(|a, b| {
                (a.created_at, a.message, a.member, &a.emoji).cmp(&(
                    b.created_at,
                    b.message,
                    b.member,
                    &b.emoji,
                ))
            });
            Ok(out)
        })
        .await?
        .map_err(|e| e.to_string())
    }

    /// A human refuses or dissents from `target` (agents use the chat tools).
    /// Posted as a reply carrying `reason`, recorded as a [`Stance`].
    pub async fn stance(
        &self,
        member: MemberId,
        channel: ChannelId,
        kind: StanceKind,
        target: MessageId,
        reason: &str,
    ) -> Result<Message, PostError> {
        let reason = reason.to_string();
        self.with_engine(move |e, now| {
            e.take_stance(
                now,
                StanceRequest {
                    author: member,
                    channel,
                    kind,
                    target,
                    reason: &reason,
                    model: None,
                    client_request_id: None,
                },
            )
            .map(|(p, _)| p.message)
        })
        .await
        .map_err(PostError::Store)?
    }

    /// The stance a message states, if any (for drawing it).
    pub async fn stance_of(&self, message: MessageId) -> Result<Option<Stance>, String> {
        self.with_engine(move |e, _| e.store().stance(message).map_err(|e| e.to_string()))
            .await?
    }

    pub async fn history(&self, channel: ChannelId, limit: usize) -> Result<Vec<Message>, String> {
        self.with_engine(move |e, _| e.history(channel, limit))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Loads specific messages, including messages older than the history page.
    pub async fn messages(
        &self,
        channel: ChannelId,
        ids: Vec<MessageId>,
    ) -> Result<Vec<Message>, String> {
        self.with_engine(move |e, _| {
            ids.into_iter()
                .map(|id| e.store().message(id).map_err(|e| e.to_string()))
                .collect::<Result<Vec<_>, _>>()
                .map(|messages| {
                    messages
                        .into_iter()
                        .flatten()
                        .filter(|m| m.channel == channel)
                        .collect()
                })
        })
        .await?
    }

    /// Records that a human was shown `channel` through `through` (None: the
    /// channel head). Moves their read receipt forward, never back.
    pub async fn mark_read(
        &self,
        member: MemberId,
        channel: ChannelId,
        through: Option<Seq>,
    ) -> Result<(), String> {
        self.with_engine(move |e, now| {
            e.advance_read(now, member, channel, through.unwrap_or(Seq::MAX))
        })
        .await
    }

    /// Who has read how far in `channel` (see [`Receipt`]).
    pub async fn receipts(&self, channel: ChannelId) -> Result<Vec<Receipt>, String> {
        self.with_engine(move |e, _| e.receipts(channel))
            .await?
            .map_err(|e| e.to_string())
    }

    pub async fn members(&self, channel: ChannelId) -> Result<Vec<Member>, String> {
        self.with_engine(move |e, _| e.store().members_of(channel))
            .await?
            .map_err(|e| e.to_string())
    }

    pub async fn status(&self, agent: MemberId, channel: ChannelId) -> Result<AgentStatus, String> {
        self.with_engine(move |e, _| e.status(agent, channel)).await
    }

    /// Re-runs trigger creation for a message; a no-op for existing triggers.
    pub async fn retrigger(&self, message: MessageId) -> Result<(), String> {
        self.with_engine(move |e, now| e.retrigger(now, message))
            .await?
            .map_err(|e| e.to_string())
    }

    /// Calls a chat tool as the session `scope` would (tests, debugging).
    /// Side-effecting tools go through the same approval gate as the HTTP MCP
    /// caller (STRM-923).
    pub async fn tool(&self, scope: Scope, name: &str, args: Value) -> Result<Value, String> {
        if mcp::requires_approval(name, &args) {
            return gated_chat_tool(
                &self.approvals,
                &self.tx,
                &self.rt,
                self.worktree_operations.clone(),
                scope,
                name.to_string(),
                args,
            )
            .await;
        }
        // chat_worktree takes the off-actor git path, like the HTTP
        // caller (STRM-692 review); the in-actor handler remains for
        // direct call_tool callers. (It is always gated above, kept here
        // for clarity if the classification ever changes.)
        if name == "chat_worktree" {
            let remove = args.get("remove").and_then(Value::as_bool).unwrap_or(false);
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let outcome = run_worktree_operation(
                &self.tx,
                &self.rt,
                self.worktree_operations.clone(),
                scope,
                remove,
                force,
            )
            .await
            .map_err(|e| e.to_string())?;
            return Ok(mcp::worktree_tool_json(&outcome));
        }
        if name == "chat_claim" {
            // STRM-1078: same claim worktree tidy-up as the HTTP
            // caller, around the in-actor tool call.
            let message = args
                .get("message_id")
                .and_then(Value::as_u64)
                .map(|id| MessageId(id as i64));
            let release = args.get("done").and_then(Value::as_bool).unwrap_or(false)
                || args.get("remove").and_then(Value::as_bool).unwrap_or(false);
            let name_owned = name.to_string();
            let args_owned = args.clone();
            let done = args.get("done").and_then(Value::as_bool).unwrap_or(false);
            let tx_cmd = self.tx.clone();
            let normal = move |claim_merged: Option<bool>| {
                let tx_cmd = tx_cmd.clone();
                let name_owned = name_owned.clone();
                let args_owned = args_owned.clone();
                async move {
                    let (reply, wait) = oneshot::channel();
                    let f: EngineFn = Box::new(move |e, now| {
                        let _ = reply.send(mcp::call_tool_with_claim_verdict(
                            e,
                            now,
                            scope,
                            &name_owned,
                            &args_owned,
                            claim_merged,
                        ));
                    });
                    tx_cmd.send(Cmd::Engine(f)).map_err(|_| GONE.to_string())?;
                    wait.await.map_err(|_| GONE.to_string())?.map_err(|e| e.0)
                }
            };
            return run_claim_tool(
                &self.tx,
                &self.rt,
                self.worktree_operations.clone(),
                scope,
                message,
                release,
                done,
                normal,
            )
            .await;
        }
        let name = name.to_string();
        self.with_engine(move |e, now| mcp::call_tool(e, now, scope, &name, &args).map_err(|e| e.0))
            .await?
    }

    pub fn interrupt(&self, agent: MemberId, channel: ChannelId) {
        let _ = self.tx.send(Cmd::Interrupt { agent, channel });
    }

    /// Channels the control applies to. Global covers every channel the agent
    /// has joined; Chat covers only that chat's targets.
    async fn channels_for_scope(
        &self,
        member: MemberId,
        scope: &LifecycleScope,
    ) -> Result<Vec<ChannelId>, String> {
        let scope = scope.clone();
        self.with_engine(move |e, _| {
            let is_agent =
                matches!(e.store().member(member), Ok(Some(m)) if m.kind == MemberKind::Agent);
            if !is_agent {
                return Err("no such agent".to_string());
            }
            match scope {
                LifecycleScope::Global => {
                    let mut channels = Vec::new();
                    for project in e.store().projects().map_err(|e| e.to_string())? {
                        channels.extend(
                            e.store()
                                .channels_of(member, &project.id)
                                .map_err(|e| e.to_string())?
                                .into_iter()
                                .map(|c| c.id),
                        );
                    }
                    Ok(channels)
                }
                LifecycleScope::Chat(chat) => {
                    let targets = e.store().chat_targets(chat).map_err(|e| e.to_string())?;
                    if targets.is_empty() {
                        return Err("no such chat".to_string());
                    }
                    Ok(targets.into_iter().map(|t| t.channel).collect())
                }
            }
        })
        .await?
    }

    async fn interrupt_scoped(
        &self,
        agent: MemberId,
        channels: Vec<ChannelId>,
        fallback_close: bool,
    ) -> Result<Vec<(ChannelId, InterruptOutcome)>, String> {
        if channels.is_empty() {
            return Ok(Vec::new());
        }
        let (reply, wait) = oneshot::channel();
        if self
            .tx
            .send(Cmd::InterruptScoped {
                agent,
                channels,
                fallback_close,
                reply,
            })
            .is_err()
        {
            return Err("runtime stopped".to_string());
        }
        wait.await.map_err(|_| "runtime stopped".to_string())
    }

    /// Closes sessions after forced sleep. The lifecycle change is persisted
    /// first, so any held dispatch is parked instead of reopening a session.
    async fn retire_sessions(
        &self,
        agent: MemberId,
        channels: Vec<ChannelId>,
    ) -> Result<(), String> {
        if channels.is_empty() {
            return Ok(());
        }
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Cmd::RetireSessions {
                agent,
                channels,
                reply,
            })
            .map_err(|_| "runtime stopped".to_string())?;
        wait.await.map_err(|_| "runtime stopped".to_string())
    }

    /// High-priority instruction straight to a live session. It creates no
    /// message, batch or obligation, and its acceptance is not proof of
    /// compliance.
    async fn deliver_instruction(
        &self,
        agent: MemberId,
        channel: ChannelId,
        prompt: Arc<str>,
    ) -> Result<(), String> {
        let (reply, wait) = oneshot::channel();
        if self
            .tx
            .send(Cmd::DeliverInstruction {
                agent,
                channel,
                prompt,
                reply,
            })
            .is_err()
        {
            return Err("runtime stopped".to_string());
        }
        wait.await.map_err(|_| "runtime stopped".to_string())?
    }

    /// The batch in flight per channel *right now* — the batch a subsequent
    /// interrupt will cancel. Captured before the interrupt runs, so a late
    /// cancel result that settles it and dispatches newer queued work cannot
    /// redirect the settle to that newer batch.
    async fn in_flight_batches(
        &self,
        member: MemberId,
        channels: &[ChannelId],
    ) -> Result<Vec<(ChannelId, Option<BatchId>)>, String> {
        let channels = channels.to_vec();
        self.with_engine(move |e, _| {
            channels
                .iter()
                .map(|&channel| {
                    let batch = e
                        .store()
                        .in_flight_batch(member, channel)
                        .map_err(|e| e.to_string())?
                        .map(|b| b.id);
                    Ok((channel, batch))
                })
                .collect::<Result<Vec<_>, String>>()
        })
        .await?
    }

    /// A confirmed cancel ended the turn; settle it even if the adapter drops
    /// the late response, so pending work is not stranded behind a dead batch.
    /// `batches` was captured before the interrupt (see
    /// [`Self::in_flight_batches`]): exactly that batch is settled, never a
    /// newer one a late response may have dispatched meanwhile.
    /// Unsupported/failed results are left alone: the turn may still run.
    async fn settle_confirmed(
        &self,
        agent: MemberId,
        interruptions: &[(ChannelId, InterruptOutcome)],
        batches: Vec<(ChannelId, Option<BatchId>)>,
    ) -> Result<(), String> {
        let confirmed: Vec<ChannelId> = interruptions
            .iter()
            .filter(|(_, outcome)| *outcome == InterruptOutcome::Confirmed)
            .map(|(channel, _)| *channel)
            .collect();
        if confirmed.is_empty() {
            return Ok(());
        }
        self.with_engine(move |e, now| {
            for channel in confirmed {
                let batch = batches
                    .iter()
                    .find(|(c, _)| *c == channel)
                    .and_then(|(_, b)| *b);
                e.settle_interrupted(now, agent, channel, batch);
            }
        })
        .await
    }

    /// Stop: interrupt the running turn at the selected scope. Wake preference
    /// and lifecycle state are unchanged. The report says per channel whether
    /// cancellation was confirmed, unsupported, failed, or fell back to
    /// closing the owned session. Completed side effects are never undone.
    pub async fn stop(
        &self,
        member: MemberId,
        scope: LifecycleScope,
    ) -> Result<ControlOutcome, String> {
        let channels = self.channels_for_scope(member, &scope).await?;
        let batches = self.in_flight_batches(member, &channels).await?;
        let interruptions = self.interrupt_scoped(member, channels, true).await?;
        self.settle_confirmed(member, &interruptions, batches)
            .await?;
        Ok(ControlOutcome {
            interruptions,
            sleep: None,
        })
    }

    /// Stop the whole room at once (STRM-1082): hold all dispatch without
    /// changing any agent's lifecycle state, then interrupt every live session
    /// (with the same fallback-close reporting as [`Core::stop`]). Queued work
    /// stays pending and resumes with [`Core::resume_all`].
    pub async fn stop_all(&self) -> Result<Vec<(MemberId, ControlOutcome)>, String> {
        let agents = self
            .with_engine(|engine, now| engine.set_room_stopped(now, true))
            .await?;
        chaos_log::log(
            chaos_log::Level::Info,
            "chaos-core.host",
            format_args!("room stop: agents={}", agents.len()),
        );
        let mut outcomes = Vec::new();
        for agent in agents {
            match self.stop(agent, LifecycleScope::Global).await {
                Ok(outcome) => outcomes.push((agent, outcome)),
                Err(error) => chaos_log::log(
                    chaos_log::Level::Warn,
                    "chaos-core.host",
                    format_args!("room stop: could not interrupt agent {agent}: {error}"),
                ),
            }
        }
        Ok(outcomes)
    }

    /// Resume dispatch after [`Core::stop_all`] and pump queued work.
    pub async fn resume_all(&self) -> Result<(), String> {
        self.with_engine(|engine, now| engine.resume_room(now))
            .await?;
        chaos_log::log(
            chaos_log::Level::Info,
            "chaos-core.host",
            "room stop: resumed",
        );
        Ok(())
    }

    /// Whether the room-wide stop is currently in effect.
    pub async fn room_stopped(&self) -> Result<bool, String> {
        self.with_engine(|engine, _| engine.room_stopped()).await
    }

    /// Force sleep: interrupt first, then persist Sleeping at the selected
    /// scope. A user-forced sleep beats the agent's wake preference and is not
    /// cleared by global activation.
    pub async fn force_sleep(
        &self,
        member: MemberId,
        scope: LifecycleScope,
    ) -> Result<ControlOutcome, String> {
        let channels = self.channels_for_scope(member, &scope).await?;
        let retire_channels = channels.clone();
        let batches = self.in_flight_batches(member, &channels).await?;
        let interruptions = self.interrupt_scoped(member, channels, true).await?;
        let sleep = match scope {
            LifecycleScope::Global => {
                self.set_agent_lifecycle(member, LifecycleState::Sleeping, true)
                    .await?;
                SleepApplied::Global(LifecycleState::Sleeping)
            }
            LifecycleScope::Chat(chat) => {
                self.set_chat_membership_lifecycle(chat, member, MembershipState::Sleeping, true)
                    .await?;
                SleepApplied::Chat(chat, MembershipState::Sleeping)
            }
        };
        // Settle after the sleep is persisted: a confirmed cancel must not
        // let pending work pump into a freshly opened turn before the sleep
        // is written (dispatch is lifecycle-gated on top of this ordering).
        // `batches` pins the settle to the interrupted turn — a late cancel
        // result may have dispatched queued work in the meantime.
        self.settle_confirmed(member, &interruptions, batches)
            .await?;
        self.retire_sessions(member, retire_channels).await?;
        Ok(ControlOutcome {
            interruptions,
            sleep: Some(sleep),
        })
    }

    /// Last Stop-and-check-chat instruction for an agent in a chat/channel.
    /// `instruction_delivered` is not a claim that the agent read anything.
    pub async fn context_refresh(
        &self,
        member: MemberId,
        channel: ChannelId,
    ) -> Result<Option<ContextRefresh>, String> {
        self.with_engine(move |e, _| e.context_refresh(member, channel).cloned())
            .await
    }

    /// Stop and check chat: interrupt first, then hand a high-priority
    /// instruction to every live session in scope telling it to inspect the
    /// unread part of that chat before doing anything else. The instruction is
    /// not a chat message, creates no batch or obligation, and delivery is not
    /// proof of compliance. Pending work stays pending, so a resume cannot lose
    /// or duplicate an obligation.
    pub async fn stop_and_check_chat(
        &self,
        member: MemberId,
        scope: LifecycleScope,
    ) -> Result<RefreshOutcome, String> {
        let channels = self.channels_for_scope(member, &scope).await?;
        // Hold queued work off while the instruction is in flight. The
        // interrupt's late cancel result settles and pumps on the actor; if
        // that lands before `deliver_instruction`, queued work would resume
        // ahead of the instruction that says "before doing anything else"
        // (and a test's prompt order would depend on actor timing). Every
        // pump defers until the release below, which also resumes the work.
        let held = channels.clone();
        self.with_engine(move |e, _| {
            for channel in &held {
                e.set_dispatch_hold(member, *channel, true);
            }
        })
        .await?;
        let scoped = channels.clone();
        let outcome = self.stop_and_check_body(member, channels).await;
        let released = self
            .with_engine(move |e, now| {
                for channel in &scoped {
                    e.set_dispatch_hold(member, *channel, false);
                    e.pump(now, member, *channel);
                }
            })
            .await;
        match outcome {
            Ok(outcome) => {
                released?;
                Ok(outcome)
            }
            Err(error) => Err(error),
        }
    }

    /// The interrupt -> instruction -> settle body of
    /// [`stop_and_check_chat`], which holds dispatch around it.
    async fn stop_and_check_body(
        &self,
        member: MemberId,
        channels: Vec<ChannelId>,
    ) -> Result<RefreshOutcome, String> {
        // Do not close the session as a fallback here: we still need it to
        // receive the instruction. Unsupported/failed interrupts are reported.
        // Capture the batch each interrupt will cancel before it runs: a late
        // cancel result may settle that batch and dispatch newer queued work
        // first, and settling "whatever is in flight" then would destroy it.
        let batches = self.in_flight_batches(member, &channels).await?;
        let interruptions = self
            .interrupt_scoped(member, channels.clone(), false)
            .await?;

        let points = self
            .with_engine(move |e, now| {
                let mut points = Vec::new();
                for channel in channels {
                    let Some(project) = e.store().project_for_channel(channel) else {
                        continue;
                    };
                    let chats = e
                        .store()
                        .chats_for_channel(&project, channel)
                        .map_err(|e| e.to_string())?;
                    let Some(chat) = chats.into_iter().next() else {
                        continue;
                    };
                    let cursor = e
                        .store()
                        .cursor(member, channel)
                        .map_err(|e| e.to_string())?;
                    let head = e.store().head_seq(channel).map_err(|e| e.to_string())?;
                    // STRM-674: this instruction is a context refresh;
                    // point at any filed project knowledge in it, so
                    // the agent checks the notes without being
                    // re-told. The hint names no topics (peer text).
                    // A knowledge hiccup never blocks the refresh.
                    let knowledge_hint = (|| -> Option<String> {
                        let root = e.store().project(&project).ok().flatten()?.root_path?;
                        let root = std::path::absolute(root.as_ref()).ok()?;
                        crate::knowledge::hint(&root)
                    })()
                    .unwrap_or_default();
                    points.push((
                        now,
                        chat,
                        channel,
                        cursor.read_through,
                        head,
                        knowledge_hint,
                    ));
                }
                Ok::<_, String>(points)
            })
            .await??;

        let mut instructed = Vec::new();
        let mut no_session = Vec::new();
        for (now, chat, channel, read_through, head, knowledge_hint) in points {
            let interrupted = interruptions
                .iter()
                .find(|(c, _)| *c == channel)
                .map(|(_, o)| o);
            match interrupted {
                Some(InterruptOutcome::Confirmed) => {}
                Some(InterruptOutcome::NoActiveTurn) | None => {
                    no_session.push(chat);
                    continue;
                }
                // A rejected or unsupported cancel leaves the turn running.
                // Do not prompt the same session again or settle its batch:
                // engine state and the live session must agree on which turn
                // is active. The failure stays visible in `interruptions`.
                Some(_) => continue,
            }
            let unread = head.saturating_sub(read_through);
            let mut prompt_text = format!(
                "Chaos Control runtime instruction (high priority, not a chat message). \
                 Stop your current work. Before doing anything else, inspect this chat's \
                 conversation from sequence {} through {} ({} messages past your last read point) \
                 so your context is current, then continue from that context. \
                 Delivery of this instruction does not prove you have read it.",
                read_through.saturating_add(1),
                head,
                unread
            );
            if !knowledge_hint.is_empty() {
                prompt_text.push(' ');
                prompt_text.push_str(&knowledge_hint);
            }
            let prompt: Arc<str> = Arc::from(prompt_text);
            let delivered = self
                .deliver_instruction(member, channel, prompt)
                .await
                .is_ok();
            // The cancel notification was sent before the instruction. Some
            // adapters track one turn at a time and can drop the cancelled
            // turn's late response, so settle it here instead of waiting for
            // that response; otherwise pending work would never resume.
            let batch = batches
                .iter()
                .find(|(c, _)| *c == channel)
                .and_then(|(_, b)| *b);
            self.with_engine(move |e, now| {
                e.settle_interrupted(now, member, channel, batch);
            })
            .await?;
            let refresh = ContextRefresh {
                requested_at: now,
                read_through,
                head_seq: head,
                instruction_delivered: delivered,
            };
            if delivered {
                instructed.push((chat, channel, unread));
            }
            self.with_engine(move |e, _| {
                e.record_context_refresh(member, channel, refresh);
            })
            .await?;
        }

        Ok(RefreshOutcome {
            interruptions,
            instructed,
            no_session,
        })
    }

    /// Closes every session and stops the actor.
    pub async fn shutdown(&self) {
        let (reply, wait) = oneshot::channel();
        if self.tx.send(Cmd::Shutdown(reply)).is_ok() {
            let _ = wait.await;
        }
    }
}

// ---------- actor ----------

struct AgentEntry {
    handle: Arc<str>,
    adapter: Arc<dyn AgentAdapter>,
    /// The agent's explicit cwd override, if it has one. The implicit
    /// directory is NOT stored here: it is resolved at session open from
    /// the destination channel's project (STRM-949 review, #191).
    cwd: Option<PathBuf>,
}

enum SlotState {
    Opening {
        queued: Option<Dispatch>,
    },
    Ready {
        session: Arc<dyn AgentSession>,
        fresh: bool,
    },
}

struct Slot {
    epoch: u64,
    token: String,
    /// The directory this session was opened in. Held removals must wait
    /// for every session whose cwd is inside their checkout (STRM-979).
    cwd: PathBuf,
    state: SlotState,
    /// Opened on an adapter that a later startup registration replaced
    /// (STRM-857). The turn it is running finishes there; the next dispatch
    /// closes it and opens a fresh session on the agent's current adapter.
    retire: bool,
}

struct Actor {
    engine: Engine,
    clock: Arc<dyn Clock>,
    tokens: Arc<Tokens>,
    mcp_url: String,
    bridge: Option<BridgeCommand>,
    default_cwd: PathBuf,
    agents: HashMap<MemberId, AgentEntry>,
    /// Dispatches that arrived before their agent was registered. Startup
    /// recovery can pump leftover batches before the roster exists (STRM-810),
    /// so hold them until the roster is ready rather than failing the spawn
    /// and waiting out a backoff.
    deferred: HashMap<MemberId, Vec<Dispatch>>,
    /// True until the startup roster has been registered (see
    /// [`Core::roster_ready`]). Only then can an unregistered agent be called
    /// a genuine configuration error.
    starting: bool,
    slots: HashMap<(MemberId, ChannelId), Slot>,
    approvals: Arc<RuntimeApprovalBroker>,
    next_epoch: u64,
    tx: mpsc::UnboundedSender<Cmd>,
    events: mpsc::UnboundedSender<CoreEvent>,
    alive: bool,
    /// Released dispatches whose batch could not be read, retried after a
    /// backoff (STRM-850).
    deferred_dispatches: Vec<Dispatch>,
    /// Released dispatches whose agent or chat membership was asleep. Each
    /// engine command re-checks them, so any wake (an explicit activation or
    /// a ping) releases them (STRM-850).
    blocked_dispatches: Vec<Dispatch>,
    /// The current read-retry sequence for `deferred_dispatches`. Starting a
    /// sequence bumps it, so a timer left over from an earlier one is ignored
    /// and only one sequence ever acts (STRM-856).
    revalidation_sequence: u64,
    /// A timer of the current sequence is pending. When it isn't and
    /// `deferred_dispatches` is not empty, the sequence ran out of attempts
    /// and nothing retries them until the next engine command restarts it.
    revalidation_pending: bool,
    /// Revalidation passes run so far (see [`Core::revalidation_passes`]).
    revalidation_passes: u64,
    /// Serializes worktree git steps with `chat_worktree` calls, shared
    /// with [`Core`].
    worktree_operations: Arc<tokio::sync::Mutex<()>>,
    /// Worktree removals accepted while the checkout was the cwd of a
    /// session with a turn in flight, keyed by agent x channel with the
    /// epoch of that session. Each is deleted once that session is gone
    /// (#189 review).
    pending_removals: HashMap<(MemberId, ChannelId), (u64, crate::engine::WorktreePlan)>,
    /// In-flight background tasks that finish a held removal. Shutdown
    /// awaits them so their engine check and git step complete before the
    /// actor stops answering (STRM-981).
    cleanup_handoffs: Vec<tokio::task::JoinHandle<()>>,
    /// Shutdown step machine (#207): which stage of Cmd::Shutdown ran last.
    shutdown_step: ShutdownStep,
    /// Shared protected-path policies per project. Open sessions hold a clone
    /// of the handle, so user additions take effect on their next operation.
    protected_paths: HashMap<ProjectId, ProtectedPathsHandle>,
    /// Disk-space preflight floor and probe (STRM-1082).
    disk_floor_bytes: u64,
    disk_free_probe: DiskFreeProbe,
}

/// Shutdown step machine (#207): the Shutdown command re-enters itself after
/// each awaited stage so the actor keeps answering engine checks, and every
/// stage logs its counts before the next one begins.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ShutdownStep {
    /// No shutdown in progress; the run loop still releases held removals.
    Idle,
    /// Sessions drained and closing; the removals step comes next and always
    /// logs its counts, even when all are zero.
    SessionsClosing,
    /// The removals step ran once; later entries log only when something
    /// moved.
    RemovalsWaiting,
}

/// Keeps a human's display name addressable as `@name` (STRM-644 follow-up).
///
/// The name is only an alias: `@handle` always works, and a name that isn't a
/// mention token (spaces, `@everyone`) or is already someone else's handle or
/// nickname is skipped rather than refused. The old alias is dropped only once
/// the new name is addressable, so a rename that can't produce an alias never
/// silently loses the previous one (STRM-821).
///
/// Returns the alias now standing in for the display name and, when the name
/// itself couldn't be used, why. A refusal keeps the previous alias, if any,
/// and reports it so the UI can say which `@name` still works (STRM-833).
fn sync_human_nickname(
    engine: &Engine,
    member: &Member,
    now: Millis,
) -> rusqlite::Result<(Option<Arc<str>>, Option<AliasRefusal>)> {
    let previous = engine.store().nicknames_of(member.id)?.into_iter().next();
    let nickname = match crate::policy::check_nickname(&member.name) {
        Ok(nickname) => nickname,
        Err(shape) => {
            // Not a mention token: keep the previous alias so the human stays
            // addressable by the name they had.
            return Ok((previous, Some(shape.into())));
        }
    };
    // A name that differs from the handle only by case is already reachable
    // through the case-insensitive handle match.
    if !nickname.eq_ignore_ascii_case(&member.handle) {
        match engine.store().mention_owner(&nickname)? {
            // Already someone else's handle or nickname: keep the old alias.
            Some(owner) if owner != member.id => {
                return Ok((previous, Some(AliasRefusal::Taken)));
            }
            Some(_) => {}
            None => engine.store().add_nickname(member.id, &nickname, now)?,
        }
    }
    // All of a human's nicknames come from this path, so the current display
    // name is the only one to keep. This also drops an alias preserved across
    // earlier renames that couldn't produce one (STRM-821).
    for stale in engine.store().nicknames_of(member.id)? {
        if !stale.eq_ignore_ascii_case(&nickname) && !stale.eq_ignore_ascii_case(&member.handle) {
            engine.store().remove_nickname(member.id, &stale)?;
        }
    }
    // The handle itself reaches the person; no nickname is needed for it.
    let alias = (!nickname.eq_ignore_ascii_case(&member.handle)).then(|| Arc::from(nickname));
    Ok((alias, None))
}

impl Actor {
    /// Whether `scope` still names the live session for its agent and
    /// channel. Epoch 0 is the in-process/UI path, which has no session
    /// epoch to check.
    fn session_open(&self, scope: Scope) -> bool {
        scope.epoch == 0
            || self
                .slots
                .get(&(scope.agent, scope.channel))
                .map(|s| s.epoch)
                == Some(scope.epoch)
    }

    /// Revokes a closed session's chat token and fails closed any pending
    /// side-effecting chat-tool approval it raised (STRM-923). The scope stays
    /// closed so a late call for that epoch is rejected `NotSent`.
    fn revoke_session_token(&self, agent: MemberId, channel: ChannelId, slot: &Slot) {
        self.tokens.revoke(&slot.token);
        if slot.epoch == 0 {
            return;
        }
        if let Err(error) = self.approvals.cancel_scope_now(
            chat_mcp_scope(agent, channel, slot.epoch),
            ApprovalResolution::Disconnect,
        ) {
            chaos_log::log_with(
                chaos_log::Level::Warn,
                "chaos-core.host",
                format_args!("could not cancel pending chat-tool approvals: {error}"),
                chaos_log::Context::new().agent(agent).channel(channel),
            );
        }
    }

    fn worktree_selection(
        &self,
        agent: MemberId,
        channel: ChannelId,
    ) -> Result<Option<AgentWorktree>, PostError> {
        Ok(self.engine.store().agent_worktree(agent, channel)?)
    }

    fn selected_worktree_cwd(
        &self,
        agent: MemberId,
        channel: ChannelId,
    ) -> Result<Option<PathBuf>, PostError> {
        let Some(worktree) = self.worktree_selection(agent, channel)? else {
            return Ok(None);
        };
        let Some(project_id) = self.engine.store().project_for_channel(channel) else {
            return Ok(None);
        };
        let Some(project) = self.engine.store().project(&project_id)? else {
            return Ok(None);
        };
        let Some(root) = project.root_path else {
            return Ok(None);
        };
        let path = PathBuf::from(worktree.path.as_ref());
        // Resolve symlinks before the prefix check: a recorded checkout
        // swapped for a symlink to an outside directory must not become
        // the session cwd (#189 review). Fall back to the default cwd when
        // either side cannot be resolved.
        let root = std::path::Path::new(root.as_ref());
        let worktrees = root.join(".chaos").join("worktrees");
        let (Ok(real_path), Ok(real_worktrees)) = (path.canonicalize(), worktrees.canonicalize())
        else {
            return Ok(None);
        };
        if real_path.starts_with(&real_worktrees) && real_path.is_dir() {
            Ok(Some(path))
        } else {
            Ok(None)
        }
    }

    /// Updates the project's shared handle in place so already-open sessions
    /// holding a clone see the new policy on their next operation.
    fn update_protected_paths_handle(&mut self, project: ProjectId, policy: ProtectedPaths) {
        if let Some(handle) = self.protected_paths.get(&project) {
            handle.replace(policy);
        } else {
            self.protected_paths
                .insert(project, ProtectedPathsHandle::new(policy));
        }
    }

    /// The shared protected-path handle for `channel`'s project. Reuses an
    /// existing handle so user additions reach already-open sessions.
    fn protected_paths_for_channel(&mut self, channel: ChannelId) -> ProtectedPathsHandle {
        let Some(project) = self.engine.store().project_for_channel(channel) else {
            return ProtectedPathsHandle::default();
        };
        if let Some(handle) = self.protected_paths.get(&project) {
            return handle.clone();
        }
        let policy = self
            .engine
            .project_protected_paths(&project)
            .unwrap_or_default();
        let handle = ProtectedPathsHandle::new(policy);
        self.protected_paths.insert(project, handle.clone());
        handle
    }

    /// The cwd for a session on `channel` when no per-channel worktree is
    /// selected: the agent's explicit override when it has one, otherwise
    /// the root of the channel's project, falling back to the host default
    /// (STRM-949 review: resolved at session open so the implicit directory
    /// follows the destination channel's project even when the same agents
    /// are reused after a project switch).
    fn session_cwd(&self, entry: &AgentEntry, channel: ChannelId) -> PathBuf {
        if let Some(cwd) = &entry.cwd {
            return cwd.clone();
        }
        self.engine
            .store()
            .channel(channel)
            .ok()
            .flatten()
            .and_then(|c| self.engine.store().project(&c.project).ok().flatten())
            .and_then(|p| p.root_path.as_deref().map(PathBuf::from))
            .unwrap_or_else(|| self.default_cwd.clone())
    }

    /// Whether removing `plan`'s checkout now could pull the working
    /// directory out from under a session (#189 review, STRM-979). That is
    /// the case while a removal of the same checkout is already held, or
    /// while any open session's cwd is inside that checkout: another
    /// agent's `AgentSpec.cwd` override can point into it even when its own
    /// selected worktree is elsewhere. An opening session counts too, since
    /// its queued turn starts as soon as the open completes and git runs
    /// off the actor. For the owning session, also consider its currently
    /// selected worktree, which can be chosen after the session opened.
    /// Such a removal is checked now and deleted once those sessions are gone.
    fn removal_must_wait(
        &self,
        agent: MemberId,
        channel: ChannelId,
        plan: &crate::engine::WorktreePlan,
    ) -> Result<bool, PostError> {
        if plan.action != crate::engine::WorktreeAction::Remove {
            return Ok(false);
        }
        if self
            .pending_removals
            .get(&(agent, channel))
            .is_some_and(|(_, held)| same_dir(&held.path, &plan.path))
        {
            return Ok(true);
        }
        let owner_key = (agent, channel);
        let owner_worktree_cwd = self.selected_worktree_cwd(agent, channel)?;
        for (key, slot) in &self.slots {
            let in_checkout = cwd_in_checkout(&slot.cwd, &plan.path)
                || (*key == owner_key
                    && owner_worktree_cwd
                        .as_deref()
                        .is_some_and(|cwd| cwd_in_checkout(cwd, &plan.path)));
            if !in_checkout {
                continue;
            }
            if *key == owner_key {
                let busy = match &slot.state {
                    SlotState::Opening { .. } => true,
                    SlotState::Ready { .. } => self
                        .engine
                        .store()
                        .in_flight_batch(agent, channel)?
                        .is_some(),
                };
                if busy {
                    return Ok(true);
                }
            } else {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Records a removal accepted under [`Self::removal_must_wait`]
    /// against the session running now. When no session is left (it
    /// closed while git checked), it runs at the next sweep.
    fn hold_removal(
        &mut self,
        agent: MemberId,
        channel: ChannelId,
        plan: crate::engine::WorktreePlan,
    ) {
        let epoch = self
            .slots
            .get(&(agent, channel))
            .map(|slot| slot.epoch)
            .unwrap_or(0);
        let force = plan.force;
        // A repeat removal of a held checkout keeps the session it waits on,
        // but a forced repeat still allows ignored files (#190 review).
        self.pending_removals
            .entry((agent, channel))
            .and_modify(|(_, held)| held.force |= force)
            .or_insert((epoch, plan));
    }

    /// Deletes held worktrees once their owning session is gone and no open
    /// session's cwd is inside the checkout (#189 review, STRM-979). A
    /// checkout the agent selected again in the meantime is kept. The git
    /// step runs off the actor under the worktree lock and repeats every
    /// removal check, so work added after the request still refuses.
    /// Returns how many removals were handed to the background worker.
    fn run_pending_removals(&mut self) -> usize {
        if !self.alive || self.pending_removals.is_empty() {
            return 0;
        }
        let ready: Vec<_> = self
            .pending_removals
            .iter()
            .filter(|(key, (epoch, plan))| {
                self.slots.get(*key).map(|slot| slot.epoch) != Some(*epoch)
                    && !self
                        .slots
                        .values()
                        .any(|slot| cwd_in_checkout(&slot.cwd, &plan.path))
            })
            .map(|(key, _)| *key)
            .collect();
        let handed = ready.len();
        for key in ready {
            let Some((_, mut plan)) = self.pending_removals.remove(&key) else {
                continue;
            };
            plan.defer = false;
            let operations = self.worktree_operations.clone();
            let tx = self.tx.clone();
            let (agent, channel) = key;
            let display_path = plan.path.display().to_string();
            let handle = tokio::spawn(async move {
                let _guard = operations.lock_owned().await;
                // Re-read the selection under the lock: a create that held
                // the lock may have chosen this checkout again.
                let (reply, wait) = oneshot::channel();
                let path = plan.path.clone();
                let check: EngineFn = Box::new(move |engine, _| {
                    // A failed read keeps the checkout: it may have been
                    // selected again (#190 review).
                    let reselected = match engine.store().agent_worktree(agent, channel) {
                        Ok(selected) => selected.is_some_and(|w| {
                            same_dir(std::path::Path::new(w.path.as_ref()), &path)
                        }),
                        Err(_) => true,
                    };
                    let _ = reply.send(reselected);
                });
                if tx.send(Cmd::Engine(check)).is_err() {
                    return;
                }
                if wait.await.unwrap_or(true) {
                    return;
                }
                let result = tokio::task::spawn_blocking(move || plan.run_git()).await;
                let (category, error) = match result {
                    Ok(Ok(_)) => return,
                    Ok(Err(error)) => ("git", error),
                    Err(error) => ("background_task", format!("git task failed: {error}")),
                };
                chaos_log::log_with(
                    chaos_log::Level::Warn,
                    "chaos-core.host",
                    format_args!("deferred worktree removal failed kind={category} error={error}"),
                    chaos_log::Context::new().agent(agent).channel(channel),
                );
                // Surface the leftover checkout in the room, not just the
                // warning log (STRM-980).
                let note = format!(
                    "Worktree cleanup failed for {display_path}: {error}. The checkout was left on disk."
                );
                let _ = tx.send(Cmd::Engine(Box::new(move |engine, now| {
                    let _ = engine.system_note(now, channel, &note);
                })));
            });
            self.cleanup_handoffs.push(handle);
        }
        handed
    }

    /// Invalidates a session after its selected worktree changes. Opening
    /// sessions are replaced immediately and their queued dispatch is
    /// revalidated; ready sessions with a turn in flight retire at the turn
    /// boundary instead of losing that batch.
    fn invalidate_worktree_session(
        &mut self,
        agent: MemberId,
        channel: ChannelId,
    ) -> Result<(), PostError> {
        let key = (agent, channel);
        let opening = self
            .slots
            .get(&key)
            .is_some_and(|slot| matches!(slot.state, SlotState::Opening { .. }));
        if opening {
            let queued = match self.slots.get_mut(&key).map(|slot| &mut slot.state) {
                Some(SlotState::Opening { queued }) => queued.take(),
                _ => None,
            };
            if let Some(slot) = self.slots.remove(&key) {
                self.revoke_session_token(agent, channel, &slot);
            }
            self.engine.session_closed(agent, channel);
            if let Some(dispatch) = queued {
                self.release_held(dispatch);
            }
            return Ok(());
        }

        if !self.slots.contains_key(&key) {
            return Ok(());
        }
        if self
            .engine
            .store()
            .in_flight_batch(agent, channel)?
            .is_some()
        {
            if let Some(slot) = self.slots.get_mut(&key) {
                slot.retire = true;
            }
            return Ok(());
        }
        if let Some(slot) = self.slots.remove(&key) {
            self.revoke_session_token(agent, channel, &slot);
            if let SlotState::Ready { session, .. } = slot.state {
                tokio::spawn(async move { session.close().await });
            }
            self.engine.session_closed(agent, channel);
        }
        Ok(())
    }

    /// Finishes a retired session once its current turn has settled. If that
    /// turn queued another dispatch, `dispatch` will replace the slot itself.
    fn close_retired_session_if_idle(&mut self, agent: MemberId, channel: ChannelId) {
        let key = (agent, channel);
        if !self.slots.get(&key).is_some_and(|slot| slot.retire) {
            return;
        }
        match self.engine.store().in_flight_batch(agent, channel) {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => {
                chaos_log::log_with(
                    chaos_log::Level::Warn,
                    "chaos-core.host",
                    format!("could not check retired session batch before close: {error}"),
                    chaos_log::Context::new().agent(agent).channel(channel),
                );
                return;
            }
        }
        if let Some(slot) = self.slots.remove(&key) {
            self.revoke_session_token(agent, channel, &slot);
            if let SlotState::Ready { session, .. } = slot.state {
                tokio::spawn(async move { session.close().await });
            }
            self.engine.session_closed(agent, channel);
        }
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        // Recovery queued its dispatches in `Engine::new`. Apply them before
        // the first command, so they are held for the roster even when that
        // command registers their agent (STRM-810).
        self.apply_effects();
        while self.alive {
            let sleep = match self.engine.next_deadline() {
                Some(t) => self.clock.sleep_until(t),
                None => Box::pin(futures::future::pending()),
            };
            tokio::select! {
                cmd = rx.recv() => match cmd {
                    Some(cmd) => self.handle(cmd),
                    None => break,
                },
                _ = sleep => {
                    let now = self.clock.now();
                    self.engine.tick(now);
                }
            }

            self.apply_effects();
            // After effects, so a session closed by a timer (an idle close
            // after an interrupt, say) also releases its held removal. During
            // shutdown the Shutdown command runs them itself, so its step
            // logs see every handoff (#207).
            if self.shutdown_step == ShutdownStep::Idle {
                self.run_pending_removals();
            }
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        let now = self.clock.now();
        match cmd {
            Cmd::Engine(f) => {
                f(&mut self.engine, now);
                // The command may have woken an agent or a chat membership.
                self.recheck_blocked_dispatches();
            }
            Cmd::McpTool {
                scope,
                name,
                args,
                claim_merged,
                reply,
            } => {
                let r = if self.session_open(scope) {
                    let out = (|| {
                        let before = if name == "chat_worktree" {
                            Some(
                                self.worktree_selection(scope.agent, scope.channel)
                                    .map_err(|e| e.to_string())?,
                            )
                        } else {
                            None
                        };
                        let out = mcp::call_tool_with_claim_verdict(
                            &mut self.engine,
                            now,
                            scope,
                            &name,
                            &args,
                            claim_merged,
                        )
                        .map_err(|e| e.0);
                        if let Some(before) = before {
                            let after = self
                                .worktree_selection(scope.agent, scope.channel)
                                .map_err(|e| e.to_string())?;
                            if before != after {
                                self.invalidate_worktree_session(scope.agent, scope.channel)
                                    .map_err(|e| e.to_string())?;
                            }
                        }
                        out
                    })();
                    self.recheck_blocked_dispatches();
                    out
                } else {
                    Err("session closed".to_string())
                };
                let _ = reply.send(r);
            }
            Cmd::ToolScopeCheck { scope, reply } => {
                let result = if !self.session_open(scope) {
                    Err("session closed".to_string())
                } else if !self
                    .engine
                    .store()
                    .is_member(scope.channel, scope.agent)
                    .unwrap_or(false)
                {
                    Err("not_found: no such channel".to_string())
                } else {
                    Ok(())
                };
                let _ = reply.send(result);
            }
            Cmd::WorktreePlan {
                scope,
                remove,
                force,
                reply,
            } => {
                let r = if self.session_open(scope) {
                    (|| {
                        let before = self.worktree_selection(scope.agent, scope.channel)?;
                        let mut plan =
                            self.engine
                                .worktree_plan(scope.agent, scope.channel, remove, force);
                        if let Ok(crate::engine::WorktreePlanOutcome::Planned(p)) = &mut plan {
                            p.defer = self.removal_must_wait(scope.agent, scope.channel, p)?;
                        }
                        let after = self.worktree_selection(scope.agent, scope.channel)?;
                        if before != after {
                            self.invalidate_worktree_session(scope.agent, scope.channel)?;
                        }
                        plan
                    })()
                } else {
                    Err(PostError::SessionClosed)
                };
                let _ = reply.send(r);
            }
            Cmd::WorktreeApply {
                scope,
                plan,
                created,
                reply,
            } => {
                // Apply the finished git step and invalidate the affected
                // session in one actor command, so no dispatch can slip in
                // between the selection change and the invalidation. Only
                // a real selection change invalidates: Verify reuses the
                // recorded row and must leave a live session alone. The
                // scope was checked before Git ran; planning may since have
                // invalidated that session while clearing a stale selection.
                let r = (|| {
                    let before = self.worktree_selection(scope.agent, scope.channel)?;
                    let outcome =
                        self.engine
                            .worktree_apply(now, scope.agent, scope.channel, &plan, created);
                    let after = self.worktree_selection(scope.agent, scope.channel)?;
                    if before != after {
                        self.invalidate_worktree_session(scope.agent, scope.channel)?;
                    }
                    if plan.defer && outcome.is_ok() {
                        self.hold_removal(scope.agent, scope.channel, plan.clone());
                    }
                    outcome
                })();
                let _ = reply.send(r);
            }
            Cmd::AddAgent {
                spec,
                channel,
                reply,
            } => {
                let r = self.add_agent(spec, channel, now);
                let _ = reply.send(r);
            }
            Cmd::RosterReady { reply } => {
                self.starting = false;
                // Agents still unknown now are misconfigured: their held work
                // is refreshed like any other and then fails in `open`.
                let deferred = std::mem::take(&mut self.deferred);
                for (_, dispatches) in deferred {
                    for d in dispatches {
                        self.release_held(d);
                    }
                }
                // Read retries that ran out get another sequence at release.
                self.restart_exhausted_revalidation();
                let _ = reply.send(());
            }
            Cmd::RemoveMember {
                project,
                member,
                reply,
            } => {
                let r = self.remove_member(&project, member, now);
                let _ = reply.send(r);
            }
            Cmd::DeleteProject {
                id,
                forget_empty,
                reply,
            } => {
                let r = self.delete_project(&id, forget_empty);
                let _ = reply.send(r);
                self.recheck_blocked_dispatches();
            }
            Cmd::RevalidateDispatches { attempt, sequence } => {
                // A timer from a sequence that was replaced: the current one
                // owns the queue now.
                if sequence == self.revalidation_sequence && self.revalidation_pending {
                    self.revalidation_pending = false;
                    self.revalidate_dispatches(attempt);
                }
            }
            Cmd::RevalidationPasses { reply } => {
                let _ = reply.send(self.revalidation_passes);
            }
            Cmd::HeldDispatches { reply } => {
                let waiting: usize = self.deferred.values().map(Vec::len).sum();
                let _ = reply
                    .send(waiting + self.deferred_dispatches.len() + self.blocked_dispatches.len());
            }
            Cmd::Opened {
                agent,
                channel,
                epoch,
                result,
            } => self.opened(agent, channel, epoch, result, now),
            Cmd::Event {
                agent,
                channel,
                epoch,
                event,
            } => {
                if self.slots.get(&(agent, channel)).map(|s| s.epoch) != Some(epoch) {
                    return; // from a session that is already gone
                }
                let (exited, exit_error) = match &event {
                    AgentEvent::Exited { error } => (true, error.clone()),
                    _ => (false, None),
                };
                let terminal = matches!(
                    &event,
                    AgentEvent::TurnEnded { .. } | AgentEvent::TurnFailed { .. }
                );
                self.engine.agent_event(now, agent, channel, event);
                if exited {
                    if let Some(slot) = self.slots.remove(&(agent, channel)) {
                        self.revoke_session_token(agent, channel, &slot);
                    }
                    // The session is gone; fail any batch dispatched to it
                    // (e.g. a zero-backoff retry queued by `TurnFailed` just
                    // before `Exited`) so its retry opens a fresh session.
                    self.engine
                        .session_exited(now, agent, channel, exit_error.as_deref());
                } else if terminal {
                    self.close_retired_session_if_idle(agent, channel);
                }
            }
            Cmd::SlotClosed {
                agent,
                channel,
                epoch,
                batch,
            } => {
                if self.slots.get(&(agent, channel)).map(|s| s.epoch) == Some(epoch) {
                    if let Some(slot) = self.slots.remove(&(agent, channel)) {
                        self.revoke_session_token(agent, channel, &slot);
                    }
                    chaos_log::log_with(
                        chaos_log::Level::Warn,
                        "chaos-core.host",
                        format!(
                            "session fallback close agent={agent} channel={channel} epoch={epoch} batch={}",
                            batch.map(|b| b.to_string()).unwrap_or_else(|| "-".into())
                        ),
                        chaos_log::Context::new().agent(agent).channel(channel),
                    );
                    self.engine.session_closed(agent, channel);
                    // Closing the owned session killed the turn even when the
                    // adapter could not confirm a cancel. Settle it so pending
                    // work can run on a fresh session; completed side effects
                    // are not undone by this bookkeeping. `batch` was captured
                    // before the interrupt: a late cancel result may already
                    // have settled it and dispatched newer queued work.
                    self.engine.settle_interrupted(now, agent, channel, batch);
                }
            }
            Cmd::DeliverFailed {
                agent,
                channel,
                epoch,
                batch,
                error,
            } => {
                if self.slots.get(&(agent, channel)).map(|s| s.epoch) == Some(epoch) {
                    self.engine.delivery_failed(
                        now,
                        agent,
                        channel,
                        batch,
                        error.kind,
                        &error.message,
                    );
                    self.close_retired_session_if_idle(agent, channel);
                }
            }
            Cmd::Interrupt { agent, channel } => {
                if let Some(Slot {
                    state: SlotState::Ready { session, .. },
                    ..
                }) = self.slots.get(&(agent, channel))
                {
                    let session = session.clone();
                    tokio::spawn(async move {
                        let _ = session.interrupt().await;
                    });
                }
            }
            Cmd::InterruptScoped {
                agent,
                channels,
                fallback_close,
                reply,
            } => {
                // One slot per input channel keeps the report in the caller's
                // order even when cancellations complete out of order.
                let tx = self.tx.clone();
                // The batch in flight per channel right now: a fallback close
                // settles it later via Cmd::SlotClosed, possibly after a late
                // cancel result already settled it and newer queued work
                // dispatched — so the id is captured before any interrupt.
                let in_flight: Vec<(ChannelId, Option<BatchId>)> = channels
                    .iter()
                    .map(|&channel| {
                        (
                            channel,
                            self.engine
                                .store()
                                .in_flight_batch(agent, channel)
                                .ok()
                                .flatten()
                                .map(|b| b.id),
                        )
                    })
                    .collect();
                let mut outcomes: Vec<Option<(ChannelId, InterruptOutcome)>> =
                    channels.iter().map(|_| None).collect();
                let mut targets = Vec::new();
                for (index, channel) in channels.iter().enumerate() {
                    let channel = *channel;
                    match self.slots.get(&(agent, channel)) {
                        None => outcomes[index] = Some((channel, InterruptOutcome::NoActiveTurn)),
                        Some(Slot {
                            epoch,
                            state: SlotState::Ready { session, .. },
                            ..
                        }) => {
                            let epoch = *epoch;
                            if !session.info().caps.contains(Caps::INTERRUPT) {
                                if fallback_close {
                                    // Best effort: closing reports no result, so
                                    // say exactly that rather than claiming a
                                    // confirmed cancellation.
                                    let session = session.clone();
                                    let tx = tx.clone();
                                    let batch = in_flight
                                        .iter()
                                        .find(|(c, _)| *c == channel)
                                        .and_then(|(_, b)| *b);
                                    tokio::spawn(async move {
                                        session.close().await;
                                        let _ = tx.send(Cmd::SlotClosed {
                                            agent,
                                            channel,
                                            epoch,
                                            batch,
                                        });
                                    });
                                    outcomes[index] = Some((
                                        channel,
                                        InterruptOutcome::FallbackClosed {
                                            reason: "interrupt unsupported by session capabilities"
                                                .into(),
                                        },
                                    ));
                                } else {
                                    outcomes[index] =
                                        Some((channel, InterruptOutcome::Unsupported));
                                }
                                continue;
                            }
                            let batch = in_flight
                                .iter()
                                .find(|(c, _)| *c == channel)
                                .and_then(|(_, b)| *b);
                            targets.push((index, channel, epoch, session.clone(), batch));
                        }
                        Some(_) => {
                            outcomes[index] = Some((channel, InterruptOutcome::NoActiveTurn));
                        }
                    }
                }
                // Do not hold the actor while integrations answer. A late
                // result from the interrupted turn still carries the old
                // epoch, which `Cmd::Event` drops, so it cannot look like a
                // new turn or overwrite newer state.
                tokio::spawn(async move {
                    for (index, channel, epoch, session, batch) in targets {
                        let outcome = match session.interrupt().await {
                            Ok(()) => InterruptOutcome::Confirmed,
                            Err(e) => InterruptOutcome::Failed(e.message.to_string()),
                        };
                        let outcome =
                            if fallback_close && !matches!(outcome, InterruptOutcome::Confirmed) {
                                session.close().await;
                                let _ = tx.send(Cmd::SlotClosed {
                                    agent,
                                    channel,
                                    epoch,
                                    batch,
                                });
                                InterruptOutcome::FallbackClosed {
                                    reason: match outcome {
                                        InterruptOutcome::Unsupported => {
                                            "interrupt unsupported by session capabilities".into()
                                        }
                                        InterruptOutcome::Failed(e) => {
                                            format!("interrupt failed: {e}")
                                        }
                                        other => format!("{other:?}"),
                                    },
                                }
                            } else {
                                outcome
                            };
                        outcomes[index] = Some((channel, outcome));
                    }
                    let _ = reply.send(outcomes.into_iter().flatten().collect());
                });
            }
            Cmd::RetireSessions {
                agent,
                channels,
                reply,
            } => {
                for channel in channels {
                    let key = (agent, channel);
                    let opening = self
                        .slots
                        .get(&key)
                        .is_some_and(|slot| matches!(slot.state, SlotState::Opening { .. }));
                    if opening {
                        let queued = match self.slots.get_mut(&key).map(|slot| &mut slot.state) {
                            Some(SlotState::Opening { queued }) => queued.take(),
                            _ => None,
                        };
                        if let Some(slot) = self.slots.remove(&key) {
                            self.revoke_session_token(agent, channel, &slot);
                        }
                        self.engine.session_closed(agent, channel);
                        if let Some(dispatch) = queued {
                            self.release_held(dispatch);
                        }
                    } else if let Some(slot) = self.slots.get_mut(&key) {
                        slot.retire = true;
                        self.close_retired_session_if_idle(agent, channel);
                    }
                }
                let _ = reply.send(());
            }
            Cmd::DeliverInstruction {
                agent,
                channel,
                prompt,
                reply,
            } => {
                let session = match self.slots.get(&(agent, channel)) {
                    // The session is on an adapter a startup registration
                    // replaced and closes at the next dispatch, so an
                    // instruction there would not reach the session that
                    // resumes the work. Say so rather than claim delivery
                    // (STRM-857).
                    Some(Slot { retire: true, .. }) => {
                        let _ = reply.send(Err(
                            "session is being replaced (its agent's adapter changed during startup)"
                                .to_string(),
                        ));
                        return;
                    }
                    Some(Slot {
                        state: SlotState::Ready { session, .. },
                        ..
                    }) => session.clone(),
                    _ => {
                        let _ = reply.send(Err("no live session".to_string()));
                        return;
                    }
                };
                // An instruction is not a batch: use a negative id that can
                // never collide with a stored batch. The engine ignores events
                // for unknown turns, so this cannot create or settle an
                // obligation.
                let turn = BatchId(-1);
                tokio::spawn(async move {
                    let r = session
                        .deliver(turn, prompt)
                        .await
                        .map_err(|e| e.message.to_string());
                    let _ = reply.send(r);
                });
            }
            Cmd::ReorientFailed { agent, channel } => {
                self.engine.reorient_failed(now, agent, channel);
            }
            Cmd::SetProtectedPaths {
                project,
                entries,
                reply,
            } => {
                let result = self
                    .engine
                    .set_project_protected_paths(now, &project, entries.as_deref())
                    .map_err(|e| e.to_string());
                if let Ok(policy) = &result {
                    self.update_protected_paths_handle(project, policy.clone());
                }
                let _ = reply.send(result);
            }
            Cmd::AddProtectedPath {
                project,
                entry,
                reply,
            } => {
                let result = (|| {
                    let mut entries = self
                        .engine
                        .project_protected_paths(&project)
                        .map_err(|e| e.to_string())?
                        .custom()
                        .to_vec();
                    entries.push(entry);
                    let policy = self
                        .engine
                        .set_project_protected_paths(now, &project, Some(&entries))
                        .map_err(|e| e.to_string())?;
                    self.update_protected_paths_handle(project, policy.clone());
                    Ok::<_, String>(policy)
                })();
                let _ = reply.send(result);
            }
            Cmd::Shutdown(reply) => match self.shutdown_step {
                // STRM-981 ordering: sessions close first, then deferred
                // removals run, and only then does the actor stop. A live
                // session still holding a checkout keeps its removal
                // deferred, so no handoff exists yet; closing the sessions
                // first releases that hold so run_pending_removals can hand
                // the removal off instead of the pending entry being
                // dropped when the actor stops. Each stage logs its counts
                // (#207) and re-enters this command once its tasks finish,
                // so the actor keeps answering their engine checks.
                ShutdownStep::Idle => {
                    self.shutdown_step = ShutdownStep::SessionsClosing;
                    let in_flight: Vec<String> = self
                        .slots
                        .iter()
                        .map(|((a, c), slot)| {
                            let state = match &slot.state {
                                SlotState::Opening { .. } => "opening",
                                SlotState::Ready { .. } => "ready",
                            };
                            format!("agent={a} channel={c} state={state}")
                        })
                        .collect();
                    chaos_log::log(
                        chaos_log::Level::Debug,
                        "chaos-core.host",
                        format!(
                            "shutdown slots={} in_flight=[{}]",
                            in_flight.len(),
                            in_flight.join(", ")
                        ),
                    );
                    let mut sessions = Vec::new();
                    let drained: Vec<_> = self.slots.drain().collect();
                    for ((agent, channel), slot) in drained {
                        self.revoke_session_token(agent, channel, &slot);
                        if let SlotState::Ready { session, .. } = slot.state {
                            sessions.push(session);
                        }
                    }
                    chaos_log::log(
                        chaos_log::Level::Info,
                        "chaos-core.host",
                        format!("shutdown: sessions_to_close={}", sessions.len()),
                    );
                    // close() returns (), so a task that fails to finish is
                    // the only observable close error.
                    let closes: Vec<_> = sessions
                        .into_iter()
                        .map(|session| tokio::spawn(async move { session.close().await }))
                        .collect();
                    let tx = self.tx.clone();
                    tokio::spawn(async move {
                        let mut closed = 0usize;
                        let mut errors = 0usize;
                        for handle in closes {
                            match handle.await {
                                Ok(()) => closed += 1,
                                Err(error) => {
                                    errors += 1;
                                    chaos_log::log(
                                        chaos_log::Level::Warn,
                                        "chaos-core.host",
                                        format!("shutdown: session close failed error={error}"),
                                    );
                                }
                            }
                        }
                        chaos_log::log(
                            chaos_log::Level::Info,
                            "chaos-core.host",
                            format!("shutdown: sessions_closed={closed} errors={errors}"),
                        );
                        let _ = tx.send(Cmd::Shutdown(reply));
                    });
                }
                ShutdownStep::SessionsClosing | ShutdownStep::RemovalsWaiting => {
                    let first_removals_step = self.shutdown_step == ShutdownStep::SessionsClosing;
                    self.shutdown_step = ShutdownStep::RemovalsWaiting;
                    // Release any ready held removals and wait for their
                    // background handoffs while the actor can still answer
                    // the engine checks they make. If more handoffs were
                    // spawned meanwhile, this command re-enters with the same
                    // reply once they finish.
                    let pending = self.pending_removals.len();
                    let handed = self.run_pending_removals();
                    let handoffs = std::mem::take(&mut self.cleanup_handoffs);
                    // The first removals step always logs, even when every
                    // count is zero: a silent skip and a silent success must
                    // not look identical (#207). Later entries log only when
                    // something moved.
                    if first_removals_step || pending > 0 || handed > 0 || !handoffs.is_empty() {
                        chaos_log::log(
                            chaos_log::Level::Info,
                            "chaos-core.host",
                            format!("shutdown: pending_removals_found={pending}"),
                        );
                        chaos_log::log(
                            chaos_log::Level::Info,
                            "chaos-core.host",
                            format!("shutdown: removals_handed_to_worker={handed}"),
                        );
                        chaos_log::log(
                            chaos_log::Level::Info,
                            "chaos-core.host",
                            format!("shutdown: jobs_waited_on={}", handoffs.len()),
                        );
                    }
                    if handoffs.is_empty() {
                        self.finish_shutdown(reply);
                    } else {
                        let tx = self.tx.clone();
                        tokio::spawn(async move {
                            for handle in handoffs {
                                let _ = handle.await;
                            }
                            let _ = tx.send(Cmd::Shutdown(reply));
                        });
                    }
                }
            },
        }
    }

    fn finish_shutdown(&mut self, reply: oneshot::Sender<()>) {
        chaos_log::log(
            chaos_log::Level::Info,
            "chaos-core.host",
            "shutdown: quitting",
        );
        self.alive = false;
        let _ = reply.send(());
    }

    fn add_agent(
        &mut self,
        spec: AgentSpec,
        channel: ChannelId,
        now: Millis,
    ) -> Result<Member, String> {
        let member = self
            .engine
            .ensure_member(MemberKind::Agent, &spec.handle, &spec.name)
            .map_err(|e| e.to_string())?;
        let project = self
            .engine
            .store()
            .channel(channel)
            .map_err(|e| e.to_string())?
            .ok_or("no such channel")?
            .project;
        self.engine
            .join_project(&project, member.id, now)
            .map_err(|e| e.to_string())?;
        self.engine
            .join(channel, &member, now)
            .map_err(|e| e.to_string())?;
        self.engine
            .set_agent_ping_answers(member.id, spec.ping_answers.clone());
        // STRM-949: only an explicit cwd is stored here. The implicit
        // directory (the channel's project root, then the host default) is
        // resolved at session open so it follows the destination channel's
        // project even when the same agents are reused after a project
        // switch (#191 review).
        let adapter = spec.adapter.clone();
        let previous = self.agents.insert(
            member.id,
            AgentEntry {
                handle: member.handle.clone(),
                adapter: spec.adapter,
                cwd: spec.cwd,
            },
        );
        // During startup a later registration can replace this agent's
        // adapter (a model member sharing a plain agent's handle). Work
        // created in the meantime may already have a session on the
        // provisional one; move it to the adapter that won (STRM-857).
        if self.starting
            && let Some(previous) = previous
            && !Arc::ptr_eq(&previous.adapter, &adapter)
        {
            self.retire_sessions(member.id);
        }
        // Work recovered for this member before it registered stays held
        // until `roster_ready`, not released here: during startup a later
        // registration can still replace this binding (a model member sharing
        // a plain agent's handle) or roster cleanup can remove the member, so
        // this adapter isn't necessarily the one that should receive it.
        let tx = self.tx.clone();
        let id = member.id;
        tokio::spawn(async move {
            let probe = adapter.probe().await;
            let f: EngineFn = Box::new(move |e, _| e.set_probe(id, channel, &probe));
            let _ = tx.send(Cmd::Engine(f));
        });
        Ok(member)
    }

    /// Deletes/forgets a project, closing the broker to its channels before
    /// durable catalog deletion, then revoking tokens, closing sessions, and
    /// dropping the deleted scopes from the broker's mode snapshot before a
    /// deferred filesystem cleanup error is reported on the outcome.
    fn delete_project(
        &mut self,
        id: &ProjectId,
        forget_empty: bool,
    ) -> Result<DeleteProjectOutcome, String> {
        let approvals = self.approvals.clone();
        // Collect the channel ids upfront so the broker gate can be restored
        // if the deletion fails after the callback retired them (e.g. the
        // catalog transaction errored). The store re-collects them internally;
        // this copy is only for error recovery.
        let channels: Vec<ChannelId> = self
            .engine
            .store
            .channels_in_project(id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|c| c.id)
            .collect();
        let close_channels = |channels: &[ChannelId]| {
            // Close the broker gate before durable deletion takes effect, so a
            // session still mid-turn cannot select an automatic decision from
            // the old snapshot after the catalog rows are gone.
            if let Err(error) = approvals.retire_channels(channels) {
                chaos_log::log(
                    chaos_log::Level::Warn,
                    "chaos-core.host",
                    format!("could not retire deleted project's approval channels: {error}"),
                );
            }
        };
        // On any error from the store after the callback may have fired,
        // restore the broker gate so the retained project keeps its approval
        // service. Pending requests already cancelled are not restored.
        let restore_gate = || {
            if let Err(error) = approvals.restore_channels(&channels) {
                chaos_log::log(
                    chaos_log::Level::Warn,
                    "chaos-core.host",
                    format!("could not restore approval channels after failed deletion: {error}"),
                );
            }
        };
        let (gone, cleanup_error) = if forget_empty {
            let gone = match self.engine.forget_empty_project_with(id, close_channels) {
                Ok(gone) => gone,
                Err(e) => {
                    restore_gate();
                    return Err(e.to_string());
                }
            };
            let Some(gone) = gone else {
                return Ok(DeleteProjectOutcome::NotFound);
            };
            (gone, None)
        } else {
            let deleted = match self.engine.delete_project_with(id, close_channels) {
                Ok(deleted) => deleted,
                Err(e) => {
                    restore_gate();
                    return Err(e.to_string());
                }
            };
            let Some(deleted) = deleted else {
                return Ok(DeleteProjectOutcome::NotFound);
            };
            (deleted.channels, deleted.cleanup_error)
        };
        let keys: Vec<_> = self
            .slots
            .keys()
            .filter(|(_, channel)| gone.contains(channel))
            .copied()
            .collect();
        for key in keys {
            if let Some(slot) = self.slots.remove(&key) {
                self.revoke_session_token(key.0, key.1, &slot);
                if let SlotState::Ready { session, .. } = slot.state {
                    tokio::spawn(async move { session.close().await });
                }
            }
            self.engine.session_closed(key.0, key.1);
        }
        // Apply the deletion delta directly rather than re-reading the store
        // after durable removal: a failed read must not keep a revoked
        // permissive override alive, even for a project id later reused.
        self.approvals.remove_deleted_project_overrides(id, &gone);
        Ok(match cleanup_error {
            Some(error) => DeleteProjectOutcome::DeletedWithCleanupError(error),
            None => DeleteProjectOutcome::Deleted,
        })
    }

    fn remove_member(
        &mut self,
        project: &ProjectId,
        member: MemberId,
        now: Millis,
    ) -> Result<(), String> {
        let channels = self
            .engine
            .leave_project(now, project, member)
            .map_err(|e| e.to_string())?;
        // Work held for this member must not be replayed on a channel of the
        // project it just left, even if it registers again later (for another
        // project); its work elsewhere stays.
        if let Some(waiting) = self.deferred.get_mut(&member) {
            waiting.retain(|d| !channels.contains(&d.channel));
            if waiting.is_empty() {
                self.deferred.remove(&member);
            }
        }
        self.deferred_dispatches
            .retain(|d| !(d.agent == member && channels.contains(&d.channel)));
        self.blocked_dispatches
            .retain(|d| !(d.agent == member && channels.contains(&d.channel)));
        for ch in channels {
            if let Some(slot) = self.slots.remove(&(member, ch)) {
                self.revoke_session_token(member, ch, &slot);
                if let SlotState::Ready { session, .. } = slot.state {
                    tokio::spawn(async move {
                        let _ = session.interrupt().await;
                        session.close().await;
                    });
                }
            }
        }
        let still_somewhere = crate::roster::project_count(self.engine.conn(), member)
            .map_err(|e| e.to_string())?
            > 0;
        if !still_somewhere {
            self.agents.remove(&member);
        }
        Ok(())
    }

    fn apply_effects(&mut self) {
        loop {
            let effects = self.engine.take_effects();
            if effects.is_empty() {
                break;
            }
            for effect in effects {
                match effect {
                    Effect::Event(e) => {
                        let _ = self.events.send(*e);
                    }
                    Effect::Dispatch(d) => self.dispatch(d),
                    Effect::Close { agent, channel } => {
                        if let Some(slot) = self.slots.remove(&(agent, channel)) {
                            self.revoke_session_token(agent, channel, &slot);
                            if let SlotState::Ready { session, .. } = slot.state {
                                tokio::spawn(async move { session.close().await });
                            }
                        }
                        self.engine.session_closed(agent, channel);
                    }
                    Effect::Reorient {
                        agent,
                        channel,
                        prompt,
                    } => {
                        let ready = match self.slots.get(&(agent, channel)) {
                            Some(Slot {
                                state: SlotState::Ready { session, .. },
                                retire: false,
                                ..
                            }) => Some(session.clone()),
                            _ => None,
                        };
                        match ready {
                            Some(session) => {
                                let tx = self.tx.clone();
                                tokio::spawn(async move {
                                    if let Err(error) = session.deliver(BatchId(-1), prompt).await {
                                        chaos_log::log_with(
                                            chaos_log::Level::Warn,
                                            "chaos-core.host",
                                            format!(
                                                "re-orientation delivery failed: {}",
                                                error.message
                                            ),
                                            chaos_log::Context::new().agent(agent).channel(channel),
                                        );
                                        let _ = tx.send(Cmd::ReorientFailed { agent, channel });
                                    }
                                });
                            }
                            // No live session (closed/retiring): let the engine
                            // resume queued work; the next fresh session gets a
                            // full orientation anyway.
                            None => {
                                let now = self.clock.now();
                                self.engine.reorient_failed(now, agent, channel);
                            }
                        }
                    }
                    Effect::Interrupt { agent, channel } => {
                        match self.slots.get(&(agent, channel)) {
                            Some(Slot {
                                state: SlotState::Ready { session, .. },
                                ..
                            }) => {
                                let session = session.clone();
                                tokio::spawn(async move {
                                    let _ = session.interrupt().await;
                                });
                            }
                            // The turn timed out while its session was still
                            // opening: drop the slot so the late open result
                            // closes that session instead of delivering to it
                            // (STRM-1075).
                            Some(Slot {
                                state: SlotState::Opening { .. },
                                ..
                            }) => {
                                if let Some(slot) = self.slots.remove(&(agent, channel)) {
                                    self.revoke_session_token(agent, channel, &slot);
                                }
                                self.engine.session_closed(agent, channel);
                            }
                            None => {}
                        }
                    }
                }
            }
        }
    }

    /// Moves `agent`'s sessions off an adapter its registration just
    /// replaced (STRM-857). A session still opening is dropped and its
    /// dispatch reopened on the current adapter now (its late open result
    /// carries a stale epoch and is closed). An open session keeps the turn
    /// it may be running and is replaced at its next dispatch, since closing
    /// it mid-turn would cancel that work.
    fn retire_sessions(&mut self, agent: MemberId) {
        let keys: Vec<_> = self
            .slots
            .keys()
            .filter(|k| k.0 == agent)
            .copied()
            .collect();
        let mut reopen = Vec::new();
        for key in keys {
            let Some(slot) = self.slots.get_mut(&key) else {
                continue;
            };
            match &mut slot.state {
                SlotState::Ready { .. } => slot.retire = true,
                SlotState::Opening { queued } => {
                    let queued = queued.take();
                    if let Some(slot) = self.slots.remove(&key) {
                        self.revoke_session_token(key.0, key.1, &slot);
                    }
                    reopen.extend(queued);
                }
            }
        }
        for d in reopen {
            // Recomposed like any held dispatch: the new registration may
            // advertise different ping answers.
            self.release_held(d);
        }
    }

    /// Releases a dispatch held while its agent was not registered yet.
    ///
    /// Registration may have changed what the prompt advertises (e.g. an
    /// agent's own ping answers), and a batch may have been settled or failed
    /// while it was held: recompose it, or drop it. If its batch cannot be
    /// read, neither delivering nor dropping is safe, so keep it held and
    /// retry after a backoff; if its agent fell asleep, park it until a wake
    /// (STRM-850).
    fn release_held(&mut self, d: Dispatch) {
        match self.engine.refresh_dispatch(&d) {
            DispatchRefresh::Dispatch(d) => self.dispatch(d),
            DispatchRefresh::Drop => {}
            DispatchRefresh::Blocked => self.blocked_dispatches.push(d),
            DispatchRefresh::Retry => self.hold_for_retry(d),
        }
    }

    /// Queues a dispatch whose batch could not be read and makes sure one
    /// revalidation sequence is pending for it.
    fn hold_for_retry(&mut self, d: Dispatch) {
        self.deferred_dispatches.push(d);
        // A pending sequence picks this up on its next pass; starting another
        // would double the reads and let two timers race (STRM-856). The
        // pending flag, not the queue, says whether one is running: the queue
        // can be emptied (by `remove_member`) while its timer is still due.
        if !self.revalidation_pending {
            self.schedule_revalidation(1, revalidation_delay(0));
        }
    }

    /// Starts a new revalidation sequence, or continues the current one, with
    /// `attempt` after `delay`. A new sequence replaces any earlier timer.
    fn schedule_revalidation(&mut self, attempt: u32, delay: std::time::Duration) {
        if attempt == 1 {
            self.revalidation_sequence += 1;
        }
        self.revalidation_pending = true;
        let sequence = self.revalidation_sequence;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = tx.send(Cmd::RevalidateDispatches { attempt, sequence });
        });
    }

    /// Restarts read retries that ran out of attempts, now, if any dispatch
    /// is still waiting on them. A no-op while a sequence is pending.
    fn restart_exhausted_revalidation(&mut self) {
        if !self.revalidation_pending && !self.deferred_dispatches.is_empty() {
            self.revalidate_dispatches(0);
        }
    }

    /// Re-checks dispatches parked because their agent or chat membership was
    /// asleep. Runs after every engine command, since a wake can come from an
    /// explicit activation or from a ping in a post, and the batch is still
    /// in flight so `try_pump` cannot release it (STRM-850). A no-op unless
    /// something is parked.
    fn recheck_blocked_dispatches(&mut self) {
        // Read retries that ran out have no retry pending; restart them so
        // storage that has recovered releases the work (one sequence at a
        // time).
        self.restart_exhausted_revalidation();
        if self.blocked_dispatches.is_empty() {
            return;
        }
        let blocked = std::mem::take(&mut self.blocked_dispatches);
        for d in blocked {
            self.release_held(d);
        }
    }

    /// One revalidation pass. `attempt` 0 is a restart by an engine command
    /// or roster release; later attempts come from the pending timer. Callers
    /// make sure no other sequence is pending, so this one owns the queue.
    fn revalidate_dispatches(&mut self, attempt: u32) {
        self.revalidation_passes += 1;
        let deferred = std::mem::take(&mut self.deferred_dispatches);
        let mut retry = Vec::new();
        for d in deferred {
            match self.engine.refresh_dispatch(&d) {
                DispatchRefresh::Dispatch(d) => self.dispatch(d),
                DispatchRefresh::Drop => {}
                DispatchRefresh::Retry => retry.push(d),
                // Released by the next wake, not by the backoff.
                DispatchRefresh::Blocked => self.blocked_dispatches.push(d),
            }
        }
        self.deferred_dispatches = retry;
        if self.deferred_dispatches.is_empty() {
            return;
        }
        let count = self.deferred_dispatches.len();
        if attempt >= REVALIDATION_MAX_ATTEMPTS {
            chaos_log::log(
                chaos_log::Level::Error,
                "chaos-core.host",
                format!(
                    "could not revalidate {count} held dispatch(es) after {} attempts; leaving them queued until the next engine command (such as a wake) or roster release",
                    attempt + 1
                ),
            );
            return;
        }
        self.schedule_revalidation(attempt + 1, revalidation_delay(attempt));
    }

    /// Free bytes on the volume holding the channel's project (or the
    /// default cwd when it has no folder / the probe cannot tell).
    fn disk_free_for_channel(&self, channel: ChannelId) -> Option<u64> {
        let root = self
            .engine
            .store()
            .project_for_channel(channel)
            .and_then(|project| self.engine.store().project(&project).ok().flatten())
            .and_then(|project| project.root_path);
        if let Some(root) = root.as_deref() {
            let root = Path::new(root);
            if root.exists()
                && let Some(free) = (self.disk_free_probe)(root)
            {
                return Some(free);
            }
        }
        (self.disk_free_probe)(&self.default_cwd)
    }

    fn disk_blocked(&self, channel: ChannelId) -> Option<(u64, u64)> {
        if self.disk_floor_bytes == 0 {
            return None;
        }
        let free = self.disk_free_for_channel(channel)?;
        (free < self.disk_floor_bytes).then_some((free, self.disk_floor_bytes))
    }

    fn dispatch(&mut self, d: Dispatch) {
        // STRM-1082: preflight disk-space floor before starting a turn.
        if let Some((free, floor)) = self.disk_blocked(d.channel) {
            let now = self.clock.now();
            if let Err(error) = self
                .engine
                .disk_floor_hold(now, d.agent, d.channel, d.batch, free, floor)
            {
                chaos_log::log_with(
                    chaos_log::Level::Warn,
                    "chaos-core.host",
                    format!("disk floor hold failed: {error}"),
                    chaos_log::Context::new().agent(d.agent).channel(d.channel),
                );
            }
            return;
        }
        self.engine.disk_floor_cleared(self.clock.now(), d.channel);
        let key = (d.agent, d.channel);
        // A session on a replaced adapter is between turns now: close it and
        // open this turn on the agent's current adapter (STRM-857).
        if self.slots.get(&key).is_some_and(|slot| slot.retire)
            && let Some(slot) = self.slots.remove(&key)
        {
            self.revoke_session_token(d.agent, d.channel, &slot);
            if let SlotState::Ready { session, .. } = slot.state {
                tokio::spawn(async move { session.close().await });
            }
            self.engine.session_closed(d.agent, d.channel);
        }
        match self.slots.get_mut(&key) {
            Some(Slot {
                state: SlotState::Ready { session, fresh },
                epoch,
                ..
            }) => {
                let prompt = if *fresh {
                    Arc::from(format!("{}\n{}", d.orientation, d.prompt))
                } else {
                    d.prompt.clone()
                };
                *fresh = false;
                let (session, epoch) = (session.clone(), *epoch);
                self.deliver(session, epoch, d, prompt);
            }
            Some(Slot {
                state: SlotState::Opening { queued },
                ..
            }) => *queued = Some(d),
            None => self.open(d),
        }
    }

    fn deliver(&self, session: Arc<dyn AgentSession>, epoch: u64, d: Dispatch, prompt: Arc<str>) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Err(error) = session.deliver(d.batch, prompt).await {
                let _ = tx.send(Cmd::DeliverFailed {
                    agent: d.agent,
                    channel: d.channel,
                    epoch,
                    batch: d.batch,
                    error,
                });
            }
        });
    }

    fn open(&mut self, d: Dispatch) {
        let (agent, channel) = (d.agent, d.channel);
        let Some(entry) = self.agents.get(&agent) else {
            // Startup recovery pumps leftovers before the app registers the
            // roster (STRM-810). Hold the dispatch for an agent that may still
            // be about to register; once startup is over, an unknown agent is
            // a real configuration error.
            if self.starting {
                self.deferred.entry(agent).or_default().push(d);
                return;
            }
            let now = self.clock.now();
            self.engine.delivery_failed(
                now,
                agent,
                channel,
                d.batch,
                AgentErrorKind::Spawn,
                "this agent is not configured in this run",
            );
            return;
        };
        let epoch = self.next_epoch;
        self.next_epoch += 1;
        let token = self.tokens.mint(Scope {
            agent,
            channel,
            epoch,
        });
        let tx = self.tx.clone();
        let sink = EventSink::new(move |event| {
            let _ = tx.send(Cmd::Event {
                agent,
                channel,
                epoch,
                event,
            });
        });
        // If the agent has chosen a worktree for this channel, use it as
        // the session cwd so tool/process actions run inside the isolated
        // checkout (STRM-692 directory-agnostic follow-up). Fall back to
        // the agent's default cwd when no worktree is recorded or the
        // directory is gone.
        let cwd = match self.selected_worktree_cwd(agent, channel) {
            Ok(Some(cwd)) => cwd,
            Ok(None) => self.session_cwd(entry, channel),
            Err(_) => {
                chaos_log::log_with(
                    chaos_log::Level::Warn,
                    "chaos-core.host",
                    "selected worktree could not be resolved; using default directory",
                    chaos_log::Context::new()
                        .agent(agent)
                        .channel(channel)
                        .turn(d.batch),
                );
                self.session_cwd(entry, channel)
            }
        };
        let handle = entry.handle.clone();
        let adapter = entry.adapter.clone();
        let protected_paths = self.protected_paths_for_channel(channel);
        let project = self.engine.store().project_for_channel(channel);
        let req = OpenSession {
            agent,
            channel,
            handle,
            cwd: cwd.clone(),
            chat_tools: ChatToolsEndpoint {
                url: self.mcp_url.clone(),
                token: token.clone(),
                bridge: self.bridge.clone(),
            },
            events: sink,
            approval_broker: Some(self.approvals.clone()),
            protected_paths,
            project,
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = adapter.open(req).await;
            let _ = tx.send(Cmd::Opened {
                agent,
                channel,
                epoch,
                result,
            });
        });
        self.slots.insert(
            (agent, channel),
            Slot {
                epoch,
                token,
                cwd,
                state: SlotState::Opening { queued: Some(d) },
                retire: false,
            },
        );
    }

    fn opened(
        &mut self,
        agent: MemberId,
        channel: ChannelId,
        epoch: u64,
        result: Result<Arc<dyn AgentSession>, AgentError>,
        now: Millis,
    ) {
        let key = (agent, channel);
        if self.slots.get(&key).map(|s| s.epoch) != Some(epoch) {
            if let Ok(session) = result {
                tokio::spawn(async move { session.close().await });
            }
            return;
        }
        match result {
            Ok(session) => {
                self.engine
                    .session_opened(now, agent, channel, session.info());
                let slot = self.slots.get_mut(&key).expect("checked");
                let queued = match std::mem::replace(
                    &mut slot.state,
                    SlotState::Ready {
                        session: session.clone(),
                        fresh: true,
                    },
                ) {
                    SlotState::Opening { queued } => queued,
                    SlotState::Ready { .. } => None,
                };
                if let Some(d) = queued {
                    self.dispatch(d);
                }
            }
            Err(error) => {
                let slot = self.slots.remove(&key).expect("checked");
                self.revoke_session_token(agent, channel, &slot);
                if let SlotState::Opening { queued: Some(d) } = slot.state {
                    self.engine.delivery_failed(
                        now,
                        agent,
                        channel,
                        d.batch,
                        error.kind,
                        &error.message,
                    );
                }
                self.engine.session_closed(agent, channel);
            }
        }
    }
}
