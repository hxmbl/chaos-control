//! The delivery and wake engine: a synchronous state machine over the store.
//!
//! Inputs are posts, reactions, tool reads and adapter events, each stamped with
//! `now` from the runtime clock. Outputs are [`Effect`]s the host carries out
//! (dispatch a batch, close a session, tell the UI). Nothing here does I/O
//! beyond SQLite, so it can be driven by a fake clock and a fake transport.
//!
//! The rules (triggers, batches, acceptance, obligations) are written
//! up in `docs/agents.md`; the comments here point at the code that enforces them.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use rusqlite::Connection;

use crate::{
    adapter::{AgentError, AgentErrorKind, AgentEvent, Probe, SessionInfo, TurnOutcome},
    approval::{ApprovalOutcome, ApprovalRequest},
    approval_rules::{self, ApprovalRule, ParsedRuleInput, RuleHit, RuleScope, RuleSpec},
    execution_mode::{ExecutionMode, ModeChange, ModeOverride, ModeScope},
    lifecycle::{
        self, ContextRefresh, DeliveryDecision, LifecycleState, MembershipState, delivery_decision,
    },
    notify,
    policy::{self, Damp, Policy, PolicyState},
    protected_paths::{self, ProtectedPaths, ProtectedPathsError},
    reaction::{self, PingAnswers, PingAnswersError},
    store::{self, NewMessage, ProjectDeletion, Store},
    types::*,
    usage::{
        self, ChannelUsageSnapshot, RoomUsageSummary, TodayTotals, UsageCeiling, UsageSummary,
        UsageSummaryInputs, local_day_start_ms, next_local_day_start_ms, summarize_usage,
    },
};

use chaos_log::{Context as LogContext, Level as LogLevel};

const LOG: &str = "chaos-core.engine";

fn log_ctx(agent: MemberId, channel: ChannelId) -> LogContext {
    LogContext::new().agent(agent).channel(channel)
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn log_event(
    level: LogLevel,
    agent: MemberId,
    channel: ChannelId,
    message: impl std::fmt::Display,
) {
    chaos_log::log_with(level, LOG, message, log_ctx(agent, channel));
}

// Provider errors and outcome strings can echo prompts, command arguments and
// tool output. Keep them in the existing UI/control paths, not the default log.
fn error_summary(kind: AgentErrorKind) -> &'static str {
    match kind {
        AgentErrorKind::Auth => "agent sign-in required",
        AgentErrorKind::Spawn => "agent process could not start",
        AgentErrorKind::Protocol => "unexpected provider response",
        AgentErrorKind::Transport => "provider connection failed",
        AgentErrorKind::Configuration => "agent configuration rejected",
        AgentErrorKind::Quota => "agent out of usage",
    }
}

/// Presence for an agent that has run out of usage (STRM-1076): "out of
/// usage", plus the reset hint when the harness gave one.
fn quota_presence(error: &str) -> String {
    match crate::adapter::quota_reset_hint(error) {
        Some(reset) => format!("out of usage · resets {reset}"),
        None => "out of usage".to_string(),
    }
}

fn quota_notice(handle: &str, presence: &str, error: &str) -> String {
    format!("@{handle} is {presence} ({error}). Mention it again to retry.")
}

fn outcome_label(outcome: &TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Completed => "completed",
        TurnOutcome::Cancelled => "cancelled",
        TurnOutcome::Refused => "refused",
        TurnOutcome::MaxTokens => "max_tokens",
        TurnOutcome::Other(_) => "other",
    }
}

/// Something the host must do.
#[derive(Clone, Debug)]
pub enum Effect {
    /// Deliver a batch as one turn. The host opens a session first if needed and
    /// prepends `orientation` to the prompt on a fresh session.
    Dispatch(Dispatch),
    /// Close the session for agent x channel (idle).
    Close { agent: MemberId, channel: ChannelId },
    /// Interrupt the turn in flight for agent x channel (turn deadline,
    /// STRM-1075). An opening session is cancelled instead.
    Interrupt { agent: MemberId, channel: ChannelId },
    /// Deliver a re-orientation instruction after a context compaction
    /// (STRM-1077): sent straight to the agent's live session as a synthetic
    /// turn, never as a chat message, batch or obligation.
    Reorient {
        agent: MemberId,
        channel: ChannelId,
        prompt: Arc<str>,
    },
    /// Tell the UI.
    Event(Box<CoreEvent>),
}

#[derive(Clone, Debug)]
pub struct Dispatch {
    pub agent: MemberId,
    pub channel: ChannelId,
    pub batch: BatchId,
    pub attempt: u32,
    pub prompt: Arc<str>,
    pub orientation: Arc<str>,
}

/// What a held dispatch should do when startup releases it (STRM-850).
#[derive(Clone, Debug)]
pub(crate) enum DispatchRefresh {
    /// Recomposed (or unchanged) and safe to deliver.
    Dispatch(Dispatch),
    /// The batch is settled, failed or missing: drop the held dispatch.
    Drop,
    /// The batch could not be read, so neither delivering nor dropping is
    /// safe. Keep it held and try again later.
    Retry,
    /// The agent, or its membership in a chat this channel targets, is not
    /// Active. A sleeping agent must not open a session for it, and dropping
    /// it would strand a dispatched batch: keep it held until a wake releases
    /// it.
    Blocked,
}

/// What the UI hears from core.
#[derive(Clone, Debug, PartialEq)]
pub enum CoreEvent {
    Message(Message),
    /// A reaction was added (`added`) or removed. Never a wake: nobody is
    /// notified or delivered anything because of it.
    Reaction {
        channel: ChannelId,
        message: MessageId,
        member: MemberId,
        emoji: Arc<str>,
        added: bool,
    },
    /// A message was pinned (`pinned`) or unpinned. Like a reaction it never
    /// wakes or notifies anyone; it only changes what the channel shows.
    Pin {
        channel: ChannelId,
        message: MessageId,
        member: MemberId,
        pinned: bool,
    },
    /// A message was claimed (`claimed`) or its claim released (STRM-340).
    /// Like a pin it never wakes or notifies anyone.
    Claim {
        channel: ChannelId,
        message: MessageId,
        member: MemberId,
        claimed: bool,
        /// The claim episode this event is about, when known (STRM-1021);
        /// the app binds reviews and its release button to this episode.
        claim_id: Option<i64>,
        /// When the claim was placed (zero on close events that do not
        /// carry the episode).
        claimed_at: Millis,
        /// The claimant's resolved model key when known (STRM-1021).
        model: Option<Arc<str>>,
    },
    /// Claimed work was reviewed (STRM-342). Like a claim it never
    /// wakes or notifies anyone.
    Review {
        channel: ChannelId,
        message: MessageId,
        member: MemberId,
        outcome: ReviewOutcome,
        /// What checked what (STRM-1021): the reviewer's and claimant's
        /// resolved model keys, `None` when unknown.
        reviewer_model: Option<Arc<str>>,
        author_model: Option<Arc<str>>,
        note: Option<Arc<str>>,
        /// The claim episode the review belongs to (STRM-342).
        claim_id: Option<i64>,
        created_at: Millis,
    },
    /// A blocked claim completion asked the room for a different-model
    /// review (STRM-1019). Like a claim it never wakes or notifies anyone.
    ReviewRequested(ReviewRequest),
    Agent(AgentStatus),
    /// A member's read receipt moved forward.
    Read(Receipt),
    /// A harness reported the models it offers (from a live session); they
    /// are cached in the store too.
    Models {
        harness: Arc<str>,
        models: Vec<crate::harness::ModelInfo>,
    },
    /// An agent is waiting for a user decision about a provider permission.
    ApprovalRequested(Box<ApprovalRequest>),
    /// The provider permission decision was attempted or failed closed.
    ApprovalOutcome(ApprovalOutcome),
}

/// A blocked completion's request for a different-model review (STRM-1019).
/// Runtime state the app folds into the claim panel; the timeline system note
/// is the durable room record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewRequest {
    pub channel: ChannelId,
    pub message: MessageId,
    /// Who is asking (the claimant).
    pub member: MemberId,
    /// The claim episode this request belongs to.
    pub claim_id: Option<i64>,
    /// Channel agents on a known different model who can review; empty when
    /// no eligible reviewer is in the room or the claimant's model is
    /// unidentified.
    pub eligible: Vec<MemberId>,
    /// Whether the claimant's model is identified (STRM-1081): when false, no
    /// review can count yet and `eligible` is empty.
    pub claimant_model_known: bool,
    pub created_at: Millis,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentStatus {
    pub agent: MemberId,
    pub channel: ChannelId,
    pub glow: Glow,
    /// Effective lifecycle for this channel: `Unresponsive > global Sleeping >
    /// chat Sleeping > Active` (STRM-1119). Unlike `glow`, which describes the
    /// harness session, this is the agent's own state.
    pub lifecycle: LifecycleState,
    /// Whether a turn is actually in flight for this agent in this channel.
    pub working: bool,
    /// One line for the Agent Status tooltip.
    pub presence: Option<Arc<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostError {
    Empty,
    NotMember,
    UnknownChannel,
    UnknownMessage,
    /// Not something that can be a reaction (a word, blank, too long).
    InvalidEmoji,
    RateLimited {
        retry_after_ms: Millis,
    },
    Store(String),
    /// The call named a session epoch the actor no longer has open
    /// (closed or replaced); the request is refused before any work.
    SessionClosed,
    /// A git worktree the agent chose could not be created or removed
    /// (STRM-692); the message says why, in git's or the check's words.
    Worktree(String),
    /// The message has no open claim to review (STRM-342).
    NotClaimed,
    /// Reviewers don't review their own claim (STRM-342).
    OwnClaim,
    /// A fan-out request had no valid targets, or named a non-agent.
    InvalidFanout(String),
    /// The message has no recorded take group.
    NotFanout,
}

impl std::fmt::Display for PostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PostError::Empty => f.write_str("empty message"),
            PostError::NotMember => f.write_str("not a member of that channel"),
            PostError::UnknownChannel => f.write_str("no such channel"),
            PostError::UnknownMessage => f.write_str("no such message"),
            PostError::InvalidEmoji => {
                f.write_str("invalid_emoji: send one emoji (or a :shortcode: like :+1:)")
            }
            PostError::RateLimited { retry_after_ms } => {
                write!(f, "rate_limited: retry after {retry_after_ms} ms")
            }
            PostError::Store(e) => write!(f, "store error: {e}"),
            PostError::SessionClosed => f.write_str("session closed"),
            PostError::Worktree(e) => write!(f, "worktree error: {e}"),
            PostError::NotClaimed => {
                f.write_str("not_claimed: that message has no open claim to review")
            }
            PostError::OwnClaim => f.write_str("own_claim: you cannot review your own claim"),
            PostError::InvalidFanout(e) => write!(f, "invalid fan-out: {e}"),
            PostError::NotFanout => f.write_str("not a fan-out message"),
        }
    }
}

/// Why a setting was not changed.
#[derive(Debug)]
pub enum SettingError {
    Invalid(PingAnswersError),
    InvalidProtectedPaths(ProtectedPathsError),
    UnknownProject,
    /// Only roster model members have their own list in the app; an
    /// `agents.json` agent sets it in that file.
    NotModelMember,
    /// No such agent, or no such chat membership.
    UnknownAgent,
    /// An approval rule was rejected (bad shape or scope).
    InvalidApprovalRule(String),
    /// An execution-mode override was rejected (bad scope or scope id).
    InvalidModeScope(String),
    /// A daily usage ceiling was not a positive token count.
    InvalidUsageCeiling(String),
    Store(String),
}

impl std::fmt::Display for SettingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SettingError::Invalid(e) => e.fmt(f),
            SettingError::InvalidProtectedPaths(e) => e.fmt(f),
            SettingError::UnknownProject => f.write_str("no such project"),
            SettingError::NotModelMember => f.write_str(
                "not a roster model member (an agents.json agent sets ping_answer_reactions there)",
            ),
            SettingError::UnknownAgent => f.write_str("no such agent or chat membership"),
            SettingError::InvalidApprovalRule(e) => write!(f, "invalid approval rule: {e}"),
            SettingError::InvalidModeScope(e) => write!(f, "invalid mode scope: {e}"),
            SettingError::InvalidUsageCeiling(e) => write!(f, "invalid usage ceiling: {e}"),
            SettingError::Store(e) => write!(f, "store error: {e}"),
        }
    }
}

impl std::error::Error for SettingError {}

impl From<PingAnswersError> for SettingError {
    fn from(e: PingAnswersError) -> Self {
        SettingError::Invalid(e)
    }
}

impl From<ProtectedPathsError> for SettingError {
    fn from(e: ProtectedPathsError) -> Self {
        SettingError::InvalidProtectedPaths(e)
    }
}

impl From<rusqlite::Error> for SettingError {
    fn from(e: rusqlite::Error) -> Self {
        SettingError::Store(e.to_string())
    }
}

/// Why a nickname was not added or removed.
#[derive(Debug, PartialEq, Eq)]
pub enum NicknameError {
    /// Its shape: not a mention token, too long, or an @everyone/@all word.
    Invalid(policy::NicknameShape),
    /// Someone's handle or nickname already (`by` is that member's handle;
    /// it may be the member's own handle, or already its nickname).
    Taken {
        nickname: String,
        by: String,
    },
    /// The member doesn't have that nickname (remove).
    NotFound(String),
    UnknownMember,
    Store(String),
}

impl std::fmt::Display for NicknameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NicknameError::Invalid(e) => write!(f, "invalid nickname: {e}"),
            NicknameError::Taken { nickname, by } => {
                write!(f, "@{nickname} is taken: it already reaches @{by}")
            }
            NicknameError::NotFound(n) => write!(f, "no nickname @{n} to remove"),
            NicknameError::UnknownMember => f.write_str("no such member"),
            NicknameError::Store(e) => write!(f, "store error: {e}"),
        }
    }
}

impl std::error::Error for NicknameError {}

impl From<rusqlite::Error> for NicknameError {
    fn from(e: rusqlite::Error) -> Self {
        NicknameError::Store(e.to_string())
    }
}

impl From<rusqlite::Error> for PostError {
    fn from(e: rusqlite::Error) -> Self {
        PostError::Store(e.to_string())
    }
}

pub struct PostRequest<'a> {
    pub author: MemberId,
    pub channel: ChannelId,
    pub body: &'a str,
    pub reply_to: Option<MessageId>,
    pub origin: Origin,
    pub client_request_id: Option<&'a str>,
}

/// One prompt sent to an explicit set of agents at once (STRM-341, slice 1).
///
/// Unlike a broadcast, only `targets` are woken: every other agent in the
/// channel is left alone. Targets must be distinct agent members of `channel`
/// and cannot include the author.
pub struct FanoutRequest<'a> {
    pub author: MemberId,
    pub channel: ChannelId,
    pub body: &'a str,
    pub targets: &'a [MemberId],
    pub reply_to: Option<MessageId>,
    pub origin: Origin,
    pub client_request_id: Option<&'a str>,
}

/// One agent's take on a fan-out prompt (STRM-341, slice 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FanoutTake {
    pub member: MemberId,
    /// `None` until the trigger has been recorded.
    pub obligation: Option<ObligationState>,
    /// The agent's reply to the fan-out prompt, if it has posted one yet.
    pub answer: Option<Message>,
}

/// A refusal or dissent (see [`Engine::take_stance`]).
pub struct StanceRequest<'a> {
    pub author: MemberId,
    pub channel: ChannelId,
    pub kind: StanceKind,
    /// The message the stance is about. Must be in `channel`.
    pub target: MessageId,
    /// Why, in the member's own words. Posted as the message body.
    pub reason: &'a str,
    /// The model, as the member reports it.
    pub model: Option<&'a str>,
    pub client_request_id: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub struct Posted {
    pub message: Message,
    pub deduped: bool,
    /// Notes for the poster (e.g. "@everyone is not available to agents").
    pub notes: Vec<Arc<str>>,
}

/// Session phase per agent x channel, as the host reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    None,
    Open,
}

/// How long dispatch waits before retrying after the host found the disk
/// below its floor (STRM-1082).
const DISK_RETRY_MS: Millis = 60_000;

#[derive(Default, Debug)]
struct Rt {
    phase: Phase,
    failures: u32,
    retry_at: Option<Millis>,
    /// Set when the agent must not be retried automatically (missing, signed
    /// out, or too many failures). Cleared by a new human trigger.
    red: Option<Arc<str>>,
    /// `chat_status` text from the agent.
    status: Option<Arc<str>>,
    /// Coarse activity from the adapter during a turn.
    activity: Option<Arc<str>>,
    /// Last runtime note (hop limit, finished silently).
    note: Option<Arc<str>>,
    /// Why the latest explicit ping did not wake the agent. Kept apart from
    /// `note` so it never masks an error note, and shown alongside the red,
    /// retry and working states. Cleared on dispatch.
    suppressed: Option<Arc<str>>,
    /// The other agent in the ping-pong pair that produced `suppressed`, when
    /// the suppression is a ping-pong pause. A human mention lifts only the
    /// explanation whose source pair was lifted.
    suppressed_ping_pong_peer: Option<MemberId>,
    /// Chat notice posted for the current failure episode, so an identical
    /// failure does not spam the room. Cleared when a turn completes.
    notified_failure: Option<Arc<str>>,
    idle_since: Option<Millis>,
    /// Messages the agent posted during the in-flight turn.
    sent_in_turn: Vec<(MessageId, Arc<str>)>,
    /// What the agent runtime called itself in the last handshake.
    runtime: Option<Arc<str>>,
    last_status: Option<(Glow, LifecycleState, bool, Option<Arc<str>>)>,
    /// Stop-and-check holds dispatch while its high-priority instruction is
    /// in flight, so a late cancel result cannot resume queued work first.
    /// Released (and pumped) by the caller; see [`Engine::set_dispatch_hold`].
    hold_dispatch: bool,
    /// When the in-flight turn was dispatched (for duration in logs).
    turn_started: Option<Millis>,
    /// When the in-flight turn next hits its silence deadline; reset by any
    /// activity the harness reports (STRM-1075).
    turn_deadline: Option<Millis>,
    /// While an agent's daily usage ceiling is reached, when it resets
    /// (next local midnight; STRM-1083).
    ceiling_until: Option<Millis>,
    /// Presence line while held by the daily usage ceiling (STRM-1083).
    ceiling_held: Option<Arc<str>>,
    /// Dispatch is held because the host's preflight found the disk below
    /// its floor (STRM-1082); retried at `disk_retry_at`.
    disk_held: bool,
    disk_retry_at: Option<Millis>,
    /// The harness compacted this session's context (STRM-1077); shown as
    /// "context compacted" until the next session opens.
    compacted: bool,
    /// A re-orientation prompt is waiting for the in-flight turn to finish.
    reorient_pending: bool,
    /// A re-orientation prompt is in flight; dispatch waits for it (STRM-1077).
    reorienting: bool,
    /// When the last compaction was handled, so an explicit harness event
    /// and the usage-drop fallback count as one compaction (STRM-1077).
    last_compact_at: Option<Millis>,
}

pub struct Engine {
    pub(crate) store: Store,
    policy: Policy,
    pstate: PolicyState,
    rt: HashMap<(MemberId, ChannelId), Rt>,
    pub(crate) effects: Vec<Effect>,
    /// Per-agent ping-answer lists from `agents.json`; absent means the
    /// project's setting, then the default (see [`Engine::ping_answers`]).
    ping_answers: HashMap<MemberId, PingAnswers>,
    /// Chat-specific context-refresh requests. Runtime-only: delivery of an
    /// instruction is not proof of compliance, so this is never persisted as
    /// a claim that the agent actually read the conversation.
    refresh: HashMap<(MemberId, ChannelId), ContextRefresh>,
    /// Room-wide stop (STRM-1082): while set, no new turn is dispatched and
    /// lifecycle states are untouched. Interrupting live sessions is the
    /// host's job; resume pumps queued work again.
    room_stopped: bool,
    /// Channels that already got their one disk-floor notice (cleared when a
    /// dispatch to the channel succeeds again).
    disk_notified: std::collections::HashSet<ChannelId>,
    /// Latest blocked-completion review request per claimed message
    /// (STRM-1019), for the app's claim panel; cleared when the claim episode
    /// changes.
    review_requests: HashMap<(ChannelId, MessageId), ReviewRequest>,
}

/// How long a claim may sit with no activity from its holder before it
/// lapses (STRM-340, STRM-1080). The background sweep releases it with a
/// room notice when this passes, and when the holder goes Unresponsive,
/// without waiting for the next claim; the next-claim path still closes a
/// stale episode it sees.
pub const CLAIM_TTL_MS: Millis = 2 * 60 * 60 * 1000;

/// Optional metadata an agent reports with a claim (STRM-1079): the paths
/// the work will touch, the branch, and the PR. Any field left `None` is
/// unchanged on an existing claim of the same holder.
#[derive(Clone, Debug, Default)]
pub struct ClaimMeta {
    pub paths: Option<Vec<Arc<str>>>,
    pub branch: Option<Arc<str>>,
    pub pr: Option<Arc<str>>,
    /// Precomputed local-git verdict for completion (STRM-1079): the host
    /// computes it off the actor and passes it in; the engine never runs git.
    pub merged: Option<bool>,
}

/// What [`Engine::set_human_wait`] did (STRM-1084).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HumanWaitOutcome {
    pub changed: bool,
    pub wait: Option<HumanWait>,
}

/// What [`Engine::claim`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimOutcome {
    /// Whether the open claim changed (placed, released, force-released,
    /// or timed out and replaced). Repeating the holder's own claim, or
    /// claiming/releasing against someone else's live claim as an agent,
    /// changes nothing.
    pub changed: bool,
    /// The open claim after the call, if any: the caller's own on a
    /// successful claim, the current holder's when `changed` is false
    /// against a live claim.
    pub claim: Option<Claim>,
    /// The previous holder's claim had passed [`CLAIM_TTL_MS`] and was
    /// released as timed out to make room for this one.
    pub timed_out_previous: bool,
    /// Acceptance is separate from completion: a live claim means the work
    /// was accepted/taken, but not executed/done. A chat ack is not done.
    pub accepted: bool,
    /// Completion (STRM-342): the claim was released as done (the gate
    /// passed) or as an override (a human completed it past the gate).
    /// Plain releases are not completions.
    pub completed: bool,
    /// The cross-model review gate state for a completion attempt;
    /// `None` for plain claim/release calls.
    pub gate: Option<GateSummary>,
}

/// Where the cross-model review gate stands for one claim episode
/// (STRM-342): each reviewer's latest word since the claim was placed
/// (reviews of a previous holder's episode don't carry over).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct GateSummary {
    /// Latest-word approvals that count toward the gate: from a
    /// reviewer on a known different model than the claimant.
    pub approvals: usize,
    /// Reviewers whose latest word is an objection.
    pub objected: Vec<MemberId>,
    /// Reviewers whose latest word is request-changes.
    pub changes_requested: Vec<MemberId>,
    /// Latest-word approvals that were recorded but do not count, with the
    /// reason ("author model unknown", "reviewer model unknown", "same
    /// model: ..."), so the gate says why it is still blocked (STRM-1081).
    pub uncounted: Vec<UncountedApproval>,
}

/// One recorded approval that does not satisfy the cross-model gate
/// (STRM-1081): who approved, and why the model check could not count it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UncountedApproval {
    pub reviewer: MemberId,
    pub reason: Arc<str>,
}

impl GateSummary {
    /// Completion needs at least one counting approval and no
    /// outstanding objection or change request.
    pub fn passes(&self) -> bool {
        self.approvals >= 1 && self.objected.is_empty() && self.changes_requested.is_empty()
    }

    /// The persisted audit form stored on the claim release
    /// (STRM-342): the gate state the completion closed under.
    pub fn snapshot(&self) -> String {
        format!(
            "approvals={} objected={:?} changes_requested={:?} uncounted={:?}",
            self.approvals, self.objected, self.changes_requested, self.uncounted
        )
    }
}

/// What [`Engine::review`] recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reviewed {
    pub review: Review,
    /// Whether this review counts toward the gate. Only an approve
    /// from a reviewer on a known different model than the claimant
    /// counts; every review is recorded either way — the record is
    /// the audit trail, the count is the gate.
    pub counts_toward_gate: bool,
}

/// Whether a [`WorktreePlan`] creates, verifies or removes the checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeAction {
    Create,
    /// Prove a recorded checkout is still this agent x channel's worktree
    /// of this repository on the expected branch before reusing it.
    Verify,
    Remove,
}

/// The git half of a worktree request (STRM-692), decided inside the
/// actor by [`Engine::worktree_plan`] and executed outside it (the
/// host's `spawn_blocking` path) via [`WorktreePlan::run_git`], then
/// recorded by [`Engine::worktree_apply`]. Splitting plan/git/apply
/// keeps a slow git subprocess (e.g. waiting on a `post-checkout`
/// hook) from blocking the sole core actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreePlan {
    pub action: WorktreeAction,
    pub root: std::path::PathBuf,
    pub path: std::path::PathBuf,
    pub branch: String,
    pub handle: Arc<str>,
    pub channel: ChannelId,
    /// Removal may discard ignored files with the checkout (see
    /// `crate::worktree::remove`); tracked/untracked work always refuses.
    pub force: bool,
    /// A removal whose checkout is the cwd of a session with a turn in
    /// flight (#189 review). The git step only checks that the checkout
    /// could be removed; the host deletes it once that turn has finished,
    /// so the running agent keeps a usable working directory.
    pub defer: bool,
}

impl WorktreePlan {
    /// Runs the git side of the plan. Returns whether a create
    /// actually created the directory (false for verification and
    /// removals). Bounded by the worktree module's subprocess timeout.
    pub fn run_git(&self) -> Result<bool, String> {
        match self.action {
            WorktreeAction::Create => {
                crate::worktree::ensure(&self.root, &self.handle, self.channel).map(|e| e.created)
            }
            WorktreeAction::Verify => {
                crate::worktree::verify(&self.root, &self.path, &self.branch)?;
                Ok(false)
            }
            WorktreeAction::Remove if self.defer => {
                crate::worktree::check_removable(&self.root, &self.path, self.force)?;
                Ok(false)
            }
            WorktreeAction::Remove => {
                crate::worktree::remove(&self.root, &self.path, self.force)?;
                Ok(false)
            }
        }
    }
}

/// The outcome of planning a worktree request: either already settled
/// (nothing to remove, stale row forgotten) or a [`WorktreePlan`] to
/// execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreePlanOutcome {
    Planned(WorktreePlan),
    Done(WorktreeOutcome),
}

/// What [`Engine::worktree`] did (STRM-692).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeOutcome {
    /// The worktree's path after the call, if the agent has one.
    pub path: Option<Arc<str>>,
    /// Its branch (`chaos/<handle>`), kept even after removal.
    pub branch: Option<Arc<str>>,
    /// This call created the worktree directory.
    pub created: bool,
    /// This call removed the worktree directory (clean removals only).
    pub removed: bool,
    /// The removal was accepted but waits for the session's running turn
    /// to finish before the directory is deleted (#189 review).
    pub removal_pending: bool,
}

/// What [`Engine::react`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reacted {
    /// The emoji as stored (normalised: `:+1:` is 👍).
    pub emoji: Arc<str>,
    /// Whether anything changed (adding an emoji already there, or removing
    /// one that isn't, is a no-op).
    pub changed: bool,
}

impl Engine {
    pub fn new(store: Store, policy: Policy, now: Millis) -> Result<Self, rusqlite::Error> {
        let mut engine = Engine {
            store,
            policy,
            pstate: PolicyState::default(),
            rt: HashMap::new(),
            effects: Vec::new(),
            ping_answers: HashMap::new(),
            refresh: HashMap::new(),
            room_stopped: false,
            disk_notified: std::collections::HashSet::new(),
            review_requests: HashMap::new(),
        };
        let pending = engine.store.recover(now)?;
        for (agent, channel) in pending {
            engine.pump_with_reason(now, agent, channel, Some("startup_recovery"));
        }
        Ok(engine)
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub fn conn(&self) -> &Connection {
        self.store.conn()
    }

    pub fn approval_outcomes(
        &self,
    ) -> rusqlite::Result<
        std::collections::HashMap<crate::approval::ApprovalId, crate::approval::ApprovalOutcome>,
    > {
        self.store.approval_outcomes()
    }

    /// Latest blocked-completion review requests for a channel (STRM-1019).
    pub fn review_requests(&self, channel: ChannelId) -> Vec<ReviewRequest> {
        let mut requests: Vec<ReviewRequest> = self
            .review_requests
            .values()
            .filter(|request| request.channel == channel)
            .cloned()
            .collect();
        requests.sort_by_key(|request| request.message);
        requests
    }

    pub fn record_approval_outcome(
        &mut self,
        outcome: &crate::approval::ApprovalOutcome,
    ) -> rusqlite::Result<()> {
        self.store.record_approval_outcome(outcome)
    }

    /// Stored CC-owned approval rules, oldest first (STRM-925).
    pub fn approval_rules(&self) -> rusqlite::Result<Vec<ApprovalRule>> {
        self.store.approval_rules()
    }

    /// Validates and stores one approval rule.
    pub fn add_approval_rule(
        &mut self,
        now: Millis,
        spec: RuleSpec,
    ) -> Result<ApprovalRule, SettingError> {
        approval_rules::validate_spec(&spec).map_err(SettingError::InvalidApprovalRule)?;
        let rule = spec.into_rule(now);
        self.store.insert_approval_rule(&rule)?;
        Ok(rule)
    }

    /// Removes one approval rule by id. Returns whether a row was removed.
    pub fn remove_approval_rule(&mut self, id: &str) -> rusqlite::Result<bool> {
        self.store.delete_approval_rule(id)
    }

    /// Parses and applies one Settings line (add or remove) and returns the
    /// rules now in effect.
    pub fn apply_approval_rule_input(
        &mut self,
        now: Millis,
        text: &str,
    ) -> Result<Vec<ApprovalRule>, SettingError> {
        match approval_rules::parse_input(text).map_err(SettingError::InvalidApprovalRule)? {
            ParsedRuleInput::Remove(id) => {
                self.store.delete_approval_rule(&id)?;
            }
            ParsedRuleInput::Add {
                action,
                agent_handle,
                pattern,
            } => {
                let agent = match agent_handle {
                    Some(handle) => Some(
                        self.store
                            .member_by_handle(&handle)?
                            .ok_or(SettingError::UnknownAgent)?
                            .id,
                    ),
                    None => None,
                };
                let scope = if agent.is_some() {
                    RuleScope::Agent
                } else {
                    RuleScope::Global
                };
                let spec = RuleSpec {
                    action,
                    scope,
                    provider: None,
                    session_id: None,
                    agent,
                    channel: None,
                    action_kind: None,
                    tool_name: None,
                    command_exact: None,
                    command_pattern: Some(pattern),
                    path_targets: None,
                    operation_kind: None,
                    source: "settings".into(),
                    source_request_id: None,
                };
                self.add_approval_rule(now, spec)?;
            }
        }
        Ok(self.approval_rules()?)
    }

    pub fn record_approval_rule_hit(&mut self, hit: &RuleHit) -> rusqlite::Result<()> {
        self.store.record_approval_rule_hit(hit)
    }

    pub fn approval_rule_hits(&self) -> rusqlite::Result<Vec<RuleHit>> {
        self.store.approval_rule_hits()
    }

    // ---------- execution modes (STRM-920 slice 1) ----------

    /// The mode overrides now in effect, any scope.
    pub fn mode_overrides(&self) -> rusqlite::Result<Vec<ModeOverride>> {
        self.store.mode_overrides()
    }

    /// The mode-change audit log, oldest first.
    pub fn mode_changes(&self) -> rusqlite::Result<Vec<ModeChange>> {
        self.store.mode_changes()
    }

    /// The mode in effect for one (member, channel) request.
    pub fn execution_mode(
        &self,
        member: MemberId,
        channel: ChannelId,
    ) -> rusqlite::Result<ExecutionMode> {
        let overrides = self.store.mode_overrides()?;
        let project = self.store.project_for_channel(channel);
        Ok(crate::execution_mode::resolve_mode(
            member.0,
            channel.0,
            project.as_ref().map(|p| p.as_str()),
            &overrides,
        ))
    }

    /// Sets or clears the mode override at one scope and records the audited
    /// change (who, when, scope, old and new). This is the single write path
    /// for modes: it is exposed to the app (human) only — no MCP tool, no
    /// agent chat path, and a future `/yolo` must route through it too.
    pub fn set_execution_mode(
        &mut self,
        now: Millis,
        scope: ModeScope,
        scope_id: &str,
        mode: Option<ExecutionMode>,
        actor: &str,
    ) -> Result<Vec<ModeOverride>, SettingError> {
        // Validate the scope id names something that exists, and canonicalize
        // it: equivalent forms (braced/uppercase UUIDs, signed or padded
        // numbers) must not create divergent overrides or audit rows.
        let canonical: String = match scope {
            ModeScope::Workspace => {
                if !scope_id.is_empty() {
                    return Err(SettingError::InvalidModeScope(
                        "workspace scope id must be empty".into(),
                    ));
                }
                String::new()
            }
            ModeScope::Model => {
                let id: i64 = scope_id.parse().map_err(|_| {
                    SettingError::InvalidModeScope("model scope id must be a member id".into())
                })?;
                if self.store.member(MemberId(id))?.is_none() {
                    return Err(SettingError::InvalidModeScope(
                        "no such member for model scope".into(),
                    ));
                }
                id.to_string()
            }
            ModeScope::Chat => {
                let id: i64 = scope_id.parse().map_err(|_| {
                    SettingError::InvalidModeScope("chat scope id must be a channel id".into())
                })?;
                if self.store.channel(ChannelId(id))?.is_none() {
                    return Err(SettingError::InvalidModeScope(
                        "no such channel for chat scope".into(),
                    ));
                }
                id.to_string()
            }
            ModeScope::Project => {
                let Some(project) = ProjectId::parse(scope_id) else {
                    return Err(SettingError::InvalidModeScope(
                        "project scope id must be a project uuid".into(),
                    ));
                };
                if crate::store::project(self.store.conn(), &project)?.is_none() {
                    return Err(SettingError::InvalidModeScope(
                        "no such project for project scope".into(),
                    ));
                }
                project.as_str().to_string()
            }
        };
        let mut overrides = self.store.mode_overrides()?;
        let old_mode = overrides
            .iter()
            .find(|o| o.scope == scope && o.scope_id == canonical)
            .map(|o| o.mode);
        let change = ModeChange {
            id: 0,
            scope,
            scope_id: canonical.clone(),
            old_mode,
            new_mode: mode,
            actor: actor.to_string(),
            changed_at: now,
        };
        // One transaction: the override and its audit entry commit or roll
        // back together, so an enabled broker never runs on an unaudited
        // policy.
        self.store.tx(|c| -> rusqlite::Result<()> {
            crate::store::set_mode_override_db(c, scope, &canonical, mode, actor, now)?;
            crate::store::record_mode_change_db(c, &change)?;
            Ok(())
        })?;
        // Derive the returned snapshot from the committed change instead of
        // re-reading after commit: a post-commit read error must not prevent
        // the broker from publishing a policy Core has already durably saved.
        match mode {
            Some(mode) => {
                if let Some(existing) = overrides
                    .iter_mut()
                    .find(|o| o.scope == scope && o.scope_id == canonical)
                {
                    existing.mode = mode;
                    existing.updated_by = actor.to_string();
                    existing.updated_at = now;
                } else {
                    overrides.push(ModeOverride {
                        scope,
                        scope_id: canonical,
                        mode,
                        updated_by: actor.to_string(),
                        updated_at: now,
                    });
                }
            }
            None => overrides.retain(|o| !(o.scope == scope && o.scope_id == canonical)),
        }
        overrides.sort_by(|a, b| {
            (a.scope.as_str(), a.scope_id.as_str()).cmp(&(b.scope.as_str(), b.scope_id.as_str()))
        });
        Ok(overrides)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    // ---------- setup ----------

    /// See [`store::ensure_project`]: creates the project or refreshes its
    /// name and last-seen folder. Grants nobody anything.
    pub fn ensure_project(
        &mut self,
        id: &ProjectId,
        name: &str,
        root: Option<&str>,
        now: Millis,
    ) -> rusqlite::Result<Project> {
        self.store.ensure_project(id, name, root, now)
    }

    /// See [`store::adopt_import`].
    pub fn adopt_import(
        &mut self,
        id: &ProjectId,
        name: &str,
        root: &str,
    ) -> rusqlite::Result<Option<Project>> {
        self.store.adopt_import(id, name, root)
    }

    /// See [`store::forget_empty_project`]. Also drops any runtime state for
    /// the deleted channels. Returns the deleted channel ids when the project
    /// went, `None` when it was not deleted.
    pub fn forget_empty_project(
        &mut self,
        id: &ProjectId,
    ) -> rusqlite::Result<Option<Vec<ChannelId>>> {
        self.forget_empty_project_with(id, |_| {})
    }

    /// Like [`Engine::forget_empty_project`], with a callback the host uses to
    /// close the approval broker gate immediately before durable deletion.
    pub fn forget_empty_project_with<F>(
        &mut self,
        id: &ProjectId,
        before_delete: F,
    ) -> rusqlite::Result<Option<Vec<ChannelId>>>
    where
        F: FnOnce(&[ChannelId]),
    {
        let Some(gone) = self.store.forget_empty_project_with(id, before_delete)? else {
            return Ok(None);
        };
        self.rt.retain(|(_, ch), _| !gone.contains(ch));
        Ok(Some(gone))
    }

    /// Deletes a project and all its data (STRM-952). See
    /// [`store::delete_project`]. Also drops any runtime state for the
    /// deleted channels. Returns the deletion outcome (channels plus any
    /// deferred directory-cleanup error) when the project went, `None` when it
    /// was not deleted.
    pub fn delete_project(&mut self, id: &ProjectId) -> rusqlite::Result<Option<ProjectDeletion>> {
        self.delete_project_with(id, |_| {})
    }

    /// Like [`Engine::delete_project`], with a callback the host uses to close
    /// the approval broker gate immediately before durable deletion.
    pub fn delete_project_with<F>(
        &mut self,
        id: &ProjectId,
        before_delete: F,
    ) -> rusqlite::Result<Option<ProjectDeletion>>
    where
        F: FnOnce(&[ChannelId]),
    {
        let Some(deleted) = self.store.delete_project_with(id, before_delete)? else {
            return Ok(None);
        };
        self.rt.retain(|(_, ch), _| !deleted.channels.contains(ch));
        Ok(Some(deleted))
    }

    /// The channel `name` in `project`, created if new. The project must exist.
    pub fn ensure_channel(
        &mut self,
        project: &ProjectId,
        name: &str,
        now: Millis,
    ) -> rusqlite::Result<Channel> {
        self.store.ensure_channel(project, name, now)
    }

    /// Runs `f` in one store transaction (for host calls outside the
    /// engine's own rules, such as the roster).
    pub fn store_tx<T, E: From<rusqlite::Error>>(
        &mut self,
        f: impl FnOnce(&Connection) -> Result<T, E>,
    ) -> Result<T, E> {
        self.store.tx(f)
    }

    /// Makes `member` a member of `project`, which is what lets it join the
    /// project's channels.
    pub fn join_project(
        &mut self,
        project: &ProjectId,
        member: MemberId,
        now: Millis,
    ) -> rusqlite::Result<bool> {
        self.store.join_project(project, member, now)
    }

    pub fn ensure_member(
        &mut self,
        kind: MemberKind,
        handle: &str,
        name: &str,
    ) -> rusqlite::Result<Member> {
        self.store.ensure_member(kind, handle, name)
    }

    pub fn join(
        &mut self,
        channel: ChannelId,
        member: &Member,
        now: Millis,
    ) -> rusqlite::Result<()> {
        let backfill = self.policy.join_backfill;
        self.store.join(channel, member, backfill as usize, now)?;
        if member.kind == MemberKind::Agent {
            self.publish_status(member.id, channel);
        }
        Ok(())
    }

    pub fn history(&self, channel: ChannelId, limit: usize) -> rusqlite::Result<Vec<Message>> {
        let head = self.store.head_seq(channel)?;
        self.store.messages_before(channel, head + 1, limit)
    }

    pub fn set_probe(&mut self, agent: MemberId, channel: ChannelId, probe: &Probe) {
        let rt = self.rt.entry((agent, channel)).or_default();
        match probe {
            Probe::Plausible => {}
            Probe::Missing { why } => rt.red = Some(why.clone()),
        }
        self.publish_status(agent, channel);
    }

    /// Current glow and presence for agent x channel.
    pub fn status(&self, agent: MemberId, channel: ChannelId) -> AgentStatus {
        let busy = self
            .store
            .in_flight_batch(agent, channel)
            .ok()
            .flatten()
            .is_some();
        let default = Rt::default();
        let rt = self.rt.get(&(agent, channel)).unwrap_or(&default);
        let failing = rt.failures >= self.policy.max_failures;
        // Error mode is `Unresponsive > ...` in `lifecycle::delivery_decision`;
        // render red for both a runtime failure and a persisted lifecycle.
        let global_lifecycle = self
            .store
            .agent_lifecycle(agent)
            .unwrap_or_else(|_| LifecycleState::default_for_new_agent());
        let unresponsive_lifecycle = global_lifecycle == LifecycleState::Unresponsive;
        let failing_or_red = rt.red.is_some() || failing || unresponsive_lifecycle;
        let chat_sleeping = self
            .channel_memberships(agent, channel)
            .map(|chats| {
                chats
                    .iter()
                    .any(|(_, state)| *state == MembershipState::Sleeping)
            })
            .unwrap_or(false);
        // STRM-1119: the agent-facing lifecycle, not the session phase. A
        // sleeping agent is sleeping even with a session still open, and an
        // awake agent is active even when its idle session has closed.
        let lifecycle = if failing_or_red {
            LifecycleState::Unresponsive
        } else if global_lifecycle == LifecycleState::Sleeping || chat_sleeping {
            LifecycleState::Sleeping
        } else {
            LifecycleState::Active
        };
        let glow = if failing_or_red {
            Glow::Unresponsive
        } else if rt.phase == Phase::Open || busy || rt.retry_at.is_some() {
            Glow::Active
        } else {
            Glow::Sleeping
        };
        let with_suppressed = |base: Arc<str>| match &rt.suppressed {
            Some(s) => Arc::from(format!("{base} — {s}")),
            None => base,
        };
        let note = match (&rt.note, &rt.suppressed) {
            (Some(n), Some(s)) => Some(Arc::from(format!("{n} — {s}"))),
            (n, s) => n.clone().or_else(|| s.clone()),
        };
        let ignored_note = || match self.store.latest_obligation_state(agent, channel) {
            Ok(Some(ObligationState::Ignored)) => Some(Arc::from("read, chose not to reply")),
            _ => None,
        };
        let disk_note: Option<Arc<str>> =
            rt.disk_held.then(|| Arc::from("disk floor: room paused"));
        let room_note: Option<Arc<str>> = self.room_stopped.then(|| Arc::from("room stopped"));
        let compacted_note: Option<Arc<str>> = rt.compacted.then(|| Arc::from("context compacted"));
        let presence = if let Some(red) = &rt.red {
            Some(with_suppressed(red.clone()))
        } else if busy {
            // A note raised mid-turn (a suppressed ping, a hop limit) rides
            // along with the working signal instead of replacing it, so the
            // turn still reads as working and the note still changes the
            // published presence. The prefix is derived here from the live
            // batch, never stored, so it disappears once the turn settles.
            let working = rt.status.clone().or_else(|| {
                rt.activity
                    .clone()
                    .map(|a| Arc::from(format!("working: {a}")))
            });
            // STRM-766: after restart the in-memory note is gone, but the
            // persisted ignored-obligation outcome is not. Keep showing it
            // during a busy turn too (error/red precedence stays above).
            let note = note
                .clone()
                .or_else(|| compacted_note.clone())
                .or_else(ignored_note);
            Some(match (working, &note) {
                // A bare "working" status takes the `working:` form, the one
                // the app still reads as a turn in flight.
                (Some(w), Some(n)) if &*w == "working" => Arc::from(format!("working: {n}")),
                (Some(w), Some(n)) => Arc::from(format!("{w} — {n}")),
                (Some(w), None) => w,
                (None, Some(n)) => Arc::from(format!("working: {n}")),
                // STRM-797: a busy turn with no agent status and no
                // adapter activity label names the silence instead of
                // a bare "working", so a labelled agent, an unlabelled
                // working agent, and an idle one tell apart in logs.
                (None, None) => Arc::from("working (no activity reported)"),
            })
        } else if rt.retry_at.is_some() {
            Some(with_suppressed(Arc::from(format!(
                "retrying delivery ({} failed {})",
                rt.failures,
                if rt.failures == 1 {
                    "attempt"
                } else {
                    "attempts"
                }
            ))))
        } else {
            // STRM-766: persisted fallback when the in-memory note is lost
            // on restart. A newer direct-ping obligation clears it because
            // latest_obligation_state only returns Ignored for the latest.
            rt.ceiling_held
                .clone()
                .or(disk_note)
                .or(room_note)
                .or(compacted_note)
                .or(note)
                .or_else(|| rt.status.clone())
                .or_else(ignored_note)
        };
        AgentStatus {
            agent,
            channel,
            glow,
            lifecycle,
            working: busy,
            presence,
        }
    }

    /// Records why an explicit ping did not wake `agent` and publishes it.
    /// The explanation is stored as plain text; [`Engine::status`] adds the
    /// working, red or retry state around it.
    fn explain_suppressed(
        &mut self,
        agent: MemberId,
        channel: ChannelId,
        why: String,
        ping_pong_peer: Option<MemberId>,
    ) {
        let rt = self.rt.entry((agent, channel)).or_default();
        rt.suppressed = Some(Arc::from(why));
        rt.suppressed_ping_pong_peer = ping_pong_peer;
        self.publish_status(agent, channel);
    }

    /// A human mention lifted ping-pong pauses involving these agents: drop a
    /// pause explanation only when its source pair was lifted.
    fn clear_ping_pong_notes(&mut self, channel: ChannelId, agents: Vec<MemberId>) {
        for agent in &agents {
            let peer = self
                .rt
                .get(&(*agent, channel))
                .and_then(|rt| rt.suppressed_ping_pong_peer);
            let Some(peer) = peer else {
                continue;
            };
            if !agents.contains(&peer) {
                continue;
            }
            let Some(rt) = self.rt.get_mut(&(*agent, channel)) else {
                continue;
            };
            rt.suppressed = None;
            rt.suppressed_ping_pong_peer = None;
            self.publish_status(*agent, channel);
        }
    }

    pub(crate) fn publish_status(&mut self, agent: MemberId, channel: ChannelId) {
        let status = self.status(agent, channel);
        let key = (
            status.glow,
            status.lifecycle,
            status.working,
            status.presence.clone(),
        );
        let rt = self.rt.entry((agent, channel)).or_default();
        if rt.last_status.as_ref() != Some(&key) {
            rt.last_status = Some(key);
            self.effects
                .push(Effect::Event(Box::new(CoreEvent::Agent(status))));
        }
    }

    // ---------- posting ----------

    /// Appends a message and does everything that follows from it, in one
    /// transaction: dedup, rate limit, mentions, hop, obligation satisfaction,
    /// triggers and batching.
    pub fn post(&mut self, now: Millis, req: PostRequest<'_>) -> Result<Posted, PostError> {
        self.post_inner(now, req, None)
    }

    /// Post one prompt to an explicit set of agents at once, waking only those
    /// targets (STRM-341, slice 1). Uses the same insert/dedup/trigger path as
    /// `post`, so each target gets its own pending batch and obligation.
    pub fn post_fanout(
        &mut self,
        now: Millis,
        req: FanoutRequest<'_>,
    ) -> Result<Posted, PostError> {
        self.post_inner(
            now,
            PostRequest {
                author: req.author,
                channel: req.channel,
                body: req.body,
                reply_to: req.reply_to,
                origin: req.origin,
                client_request_id: req.client_request_id,
            },
            Some(req.targets),
        )
    }

    fn post_inner(
        &mut self,
        now: Millis,
        req: PostRequest<'_>,
        fanout_targets: Option<&[MemberId]>,
    ) -> Result<Posted, PostError> {
        let body = crate::emoji::resolve_shortcodes_in_text(req.body.trim());
        if body.is_empty() {
            return Err(PostError::Empty);
        }
        let body = body.as_ref();
        let author = self.store.member(req.author)?.ok_or(PostError::NotMember)?;
        let channel = self
            .store
            .channel(req.channel)?
            .ok_or(PostError::UnknownChannel)?;
        if !self.store.is_member(req.channel, author.id)? {
            // A human posting joins the channel, but only inside a project
            // they already belong to: posting never grants project access.
            if author.kind == MemberKind::Human
                && self.store.is_project_member(&channel.project, author.id)?
            {
                let backfill = self.policy.join_backfill;
                self.store
                    .join(req.channel, &author, backfill as usize, now)?;
            } else {
                return Err(PostError::NotMember);
            }
        }
        if let Some(rid) = req.client_request_id
            && let Some(existing) = self.store.message_by_request(author.id, req.channel, rid)?
        {
            return Ok(Posted {
                message: existing,
                deduped: true,
                notes: Vec::new(),
            });
        }
        let fanout_targets = match fanout_targets {
            Some(targets) => Some(self.validate_fanout_targets(author.id, req.channel, targets)?),
            None => None,
        };
        if let Some(r) = req.reply_to {
            let parent = self.store.message(r)?.ok_or(PostError::UnknownMessage)?;
            if parent.channel != req.channel {
                return Err(PostError::UnknownMessage);
            }
        }
        if author.kind == MemberKind::Agent
            && matches!(
                req.origin,
                Origin::ChatTool | Origin::Refusal | Origin::Dissent
            )
        {
            self.pstate
                .take_post_token(&self.policy, author.id, req.channel, now)
                .map_err(|retry_after_ms| PostError::RateLimited { retry_after_ms })?;
        }
        let mut notes = Vec::new();
        let (mentions, everyone) = self.resolve_mentions(req.channel, &author, body, &mut notes)?;
        // A fan-out's target list is its durable take group. No @all: only
        // the named agents are asked, even if the body mentions others.
        let fanout = fanout_targets.is_some();
        let (mentions, everyone) = match fanout_targets.as_deref() {
            Some(targets) => (targets.to_vec(), false),
            None => (mentions, everyone),
        };
        let cause = if author.kind == MemberKind::Agent {
            self.store
                .in_flight_batch(author.id, req.channel)?
                .map(|b| b.id)
        } else {
            None
        };
        let hop = self.hop_for(&author, req.channel, cause)?;
        let message = self
            .store
            .insert_message(&NewMessage {
                channel: req.channel,
                author: Some(author.id),
                origin: req.origin,
                body,
                reply_to: req.reply_to,
                mentions: &mentions,
                hop,
                cause_batch: cause,
                client_request_id: req.client_request_id,
                sent_at: now,
            })
            .map_err(|e| PostError::Store(e.to_string()))?;
        if fanout {
            self.store
                .mark_fanout(req.channel, message.id, now)
                .map_err(|e| PostError::Store(e.to_string()))?;
        }
        self.effects
            .push(Effect::Event(Box::new(CoreEvent::Message(message.clone()))));
        if author.kind == MemberKind::Agent {
            self.on_agent_sent(&author, &message, cause)?;
        } else {
            // A human has read what they just sent (and so everything before
            // it they could see). Never for agents: their read cursor decides
            // what their next notification calls new.
            self.advance_read(now, author.id, req.channel, message.seq);
            // STRM-1084: a human answer releases waiting-on-human markers in
            // this channel; the human has responded, so keep going.
            let released = self
                .store
                .release_human_waits_for_channel(
                    req.channel,
                    now,
                    Some(message.id),
                    "human_answered",
                )
                .map_err(|e| PostError::Store(e.to_string()))?;
            if released > 0 {
                self.sync_human_wait_statuses(req.channel);
            }
            let mut lifted = Vec::new();
            for m in &message.mentions {
                lifted.extend(self.pstate.human_addressed(req.channel, *m));
            }
            if let Some(parent) = message
                .reply_to
                .and_then(|r| self.store.message(r).ok().flatten())
                && let Some(a) = parent.author
            {
                lifted.extend(self.pstate.human_addressed(req.channel, a));
            }
            self.clear_ping_pong_notes(req.channel, lifted);
        }
        self.create_triggers(
            now,
            &message,
            &author,
            everyone,
            fanout_targets.as_deref(),
            cause,
        )?;
        Ok(Posted {
            message,
            deduped: false,
            notes,
        })
    }

    /// Mentions that resolve to channel members. `@everyone`/`@all`/`@here`/`@channel`
    /// from a human wakes every agent in the channel; from an agent it is ignored.
    fn resolve_mentions(
        &self,
        channel: ChannelId,
        author: &Member,
        body: &str,
        notes: &mut Vec<Arc<str>>,
    ) -> Result<(Vec<MemberId>, bool), PostError> {
        let members = self.store.members_of(channel)?;
        let nicknames = self.store.nicknames_in(channel)?;
        let _ = (channel, author, &members, &nicknames);
        let mut out = Vec::new();
        let mut everyone = false;
        for handle in policy::parse_mentions(body) {
            if policy::EVERYONE.contains(&handle.as_str()) {
                if author.kind == MemberKind::Human {
                    everyone = true;
                } else {
                    notes.push(Arc::from(
                        "@everyone/@all is not available to agents; mention members by handle.",
                    ));
                }
                continue;
            }
            // A handle first, then a nickname (STRM-560): `@nick` wakes its
            // member exactly like `@handle`. The two never collide (see
            // `add_nickname`), so the order only matters for old data.
            let id = members
                .iter()
                .find(|m| m.handle.eq_ignore_ascii_case(&handle))
                .map(|m| m.id)
                .or_else(|| {
                    nicknames
                        .iter()
                        .find(|(_, n)| n.eq_ignore_ascii_case(&handle))
                        .map(|(id, _)| *id)
                });
            if let Some(id) = id
                && id != author.id
                && !out.contains(&id)
            {
                out.push(id);
            }
        }
        Ok((out, everyone))
    }

    /// `member`'s nicknames, oldest first.
    pub fn nicknames(&self, member: MemberId) -> Result<Vec<Arc<str>>, NicknameError> {
        if self.store.member(member)?.is_none() {
            return Err(NicknameError::UnknownMember);
        }
        Ok(self.store.nicknames_of(member)?)
    }

    /// Gives `member` a nickname that `@` reaches like its handle. Refused
    /// when it isn't a whole mention token, is an `@everyone`/`@all` word, or is
    /// anyone's handle or nickname already (case-insensitive, all members,
    /// not just one channel's). Returns the member's nicknames now.
    pub fn add_nickname(
        &mut self,
        now: Millis,
        member: MemberId,
        nickname: &str,
    ) -> Result<Vec<Arc<str>>, NicknameError> {
        let nick = policy::check_nickname(nickname).map_err(NicknameError::Invalid)?;
        self.store.tx::<_, NicknameError>(|c| {
            if store::member(c, member)?.is_none() {
                return Err(NicknameError::UnknownMember);
            }
            if let Some(owner) = store::mention_owner(c, &nick)? {
                let by = store::member(c, owner)?
                    .map(|m| m.handle.to_string())
                    .unwrap_or_else(|| "?".into());
                return Err(NicknameError::Taken { nickname: nick, by });
            }
            store::add_nickname(c, member, &nick, now)?;
            Ok(store::nicknames_of(c, member)?)
        })
    }

    /// Takes a nickname (case-insensitive, `@` optional) away from `member`;
    /// `@nick` stops reaching it. Returns the member's nicknames now.
    pub fn remove_nickname(
        &mut self,
        member: MemberId,
        nickname: &str,
    ) -> Result<Vec<Arc<str>>, NicknameError> {
        let nick = nickname.trim();
        let nick = nick.strip_prefix('@').unwrap_or(nick).to_string();
        self.store.tx::<_, NicknameError>(|c| {
            if store::member(c, member)?.is_none() {
                return Err(NicknameError::UnknownMember);
            }
            if !store::remove_nickname(c, member, &nick)? {
                return Err(NicknameError::NotFound(nick));
            }
            Ok(store::nicknames_of(c, member)?)
        })
    }

    /// Hop of a new message (see `policy` module docs).
    fn hop_for(
        &self,
        author: &Member,
        channel: ChannelId,
        cause: Option<BatchId>,
    ) -> Result<u8, PostError> {
        if author.kind == MemberKind::Human {
            return Ok(0);
        }
        let last_human = self
            .store
            .last_human_seq(channel)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let base = match cause {
            Some(b) => {
                let mut base = 0u8;
                for t in self
                    .store
                    .batch_triggers(b)
                    .map_err(|e| PostError::Store(e.to_string()))?
                {
                    if let Some(m) = self
                        .store
                        .message(t.id.message)
                        .map_err(|e| PostError::Store(e.to_string()))?
                        && m.seq > last_human
                    {
                        base = base.max(t.hop);
                    }
                }
                base
            }
            None => self
                .store
                .last_agent_message_after(channel, last_human)
                .map_err(|e| PostError::Store(e.to_string()))?
                .map(|m| m.hop)
                .unwrap_or(0),
        };
        Ok(base.saturating_add(1))
    }

    /// An agent posted: settle the obligation it answers (if any).
    ///
    /// Rule: a send satisfies the obligation of trigger T when it replies to T
    /// (`reply_to = T`, in the in-flight or the pending batch), or, with no
    /// `reply_to`, when T is the only open obligation of the in-flight batch.
    fn on_agent_sent(
        &mut self,
        agent: &Member,
        message: &Message,
        cause: Option<BatchId>,
    ) -> Result<(), PostError> {
        let channel = message.channel;
        let mut target = None;
        if let Some(r) = message.reply_to {
            let t = TriggerId {
                agent: agent.id,
                channel,
                message: r,
            };
            if self
                .store
                .obligation_state(t)
                .map_err(|e| PostError::Store(e.to_string()))?
                == Some(ObligationState::Open)
            {
                target = Some(t);
            }
        } else if let Some(b) = cause {
            let open = self
                .store
                .open_obligations(b)
                .map_err(|e| PostError::Store(e.to_string()))?;
            if open.len() == 1 {
                target = Some(open[0]);
            }
        }
        if let Some(t) = target {
            let (state, kind) = match message.origin {
                Origin::Refusal => (ObligationState::Refused, "refusal"),
                Origin::Dissent => (ObligationState::Satisfied, "dissent"),
                _ => (ObligationState::Satisfied, "send"),
            };
            self.store
                .resolve_obligation(t, state, Some(message.id), kind)
                .map_err(|e| PostError::Store(e.to_string()))?;
        }
        if cause.is_some() {
            let rt = self.rt.entry((agent.id, channel)).or_default();
            rt.sent_in_turn.push((message.id, message.body.clone()));
        }
        Ok(())
    }

    /// Validate and de-duplicate a fan-out target list before anything is
    /// written. Targets must be distinct agent members of this channel, and
    /// the author cannot take their own prompt.
    fn validate_fanout_targets(
        &self,
        author: MemberId,
        channel: ChannelId,
        targets: &[MemberId],
    ) -> Result<Vec<MemberId>, PostError> {
        if targets.is_empty() {
            return Err(PostError::InvalidFanout("no targets".into()));
        }
        let mut unique: Vec<MemberId> = Vec::new();
        for target in targets {
            if *target == author {
                return Err(PostError::InvalidFanout(
                    "the author cannot be a target".into(),
                ));
            }
            if unique.contains(target) {
                continue;
            }
            let member = self.store.member(*target)?.ok_or(PostError::NotMember)?;
            if member.kind != MemberKind::Agent {
                return Err(PostError::InvalidFanout(format!(
                    "@{} is not an agent",
                    member.handle
                )));
            }
            if !self.store.is_member(channel, *target)? {
                return Err(PostError::NotMember);
            }
            unique.push(*target);
        }
        Ok(unique)
    }

    /// Creates triggers for every other agent in the channel and merges them
    /// into that agent's single pending batch. Untargeted messages create no
    /// reply obligation. A fan-out passes an explicit target list: only those
    /// agents are woken, and all of them are asked directly.
    fn create_triggers(
        &mut self,
        now: Millis,
        message: &Message,
        author: &Member,
        everyone: bool,
        targets: Option<&[MemberId]>,
        cause: Option<BatchId>,
    ) -> Result<(), PostError> {
        let channel = message.channel;
        if message.origin == Origin::System {
            return Ok(());
        }
        let mut skipped = Vec::new();
        let members = self
            .store
            .members_of(channel)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let reply_parent_author = match message.reply_to {
            Some(r) => self
                .store
                .message(r)
                .map_err(|e| PostError::Store(e.to_string()))?
                .and_then(|m| m.author),
            None => None,
        };
        let mut woken = Vec::new();
        for target in members
            .iter()
            .filter(|m| m.kind == MemberKind::Agent && m.id != author.id)
        {
            if targets.is_some_and(|targets| !targets.contains(&target.id)) {
                skipped.push((target.id, "not_targeted"));
                continue;
            }
            let reason = if message.mentions.contains(&target.id) {
                WakeReason::Mention
            } else if reply_parent_author == Some(target.id) {
                WakeReason::ReplyToMe
            } else if everyone {
                WakeReason::Everyone
            } else {
                WakeReason::Broadcast
            };
            let mut wake_membership = false;
            let mut wake_agent = false;
            let mut retry_unresponsive = false;
            let (decision, skip_reason) = self
                .delivery_assessment(target.id, channel, reason)
                .map_err(|e| PostError::Store(e.to_string()))?;
            match decision {
                DeliveryDecision::Deliver => {}
                DeliveryDecision::Skip => {
                    skipped.push((target.id, skip_reason));
                    continue;
                }
                lifecycle::DeliveryDecision::WakeMembership => {
                    // An explicit ping wakes the chat membership; global
                    // activation is a separate, explicit user action unless
                    // the agent itself is asleep (`WakeAgent`). The wake
                    // itself happens below, once the message is certain to
                    // create a trigger: one that the hop limit or ping-pong
                    // damp drops must not clear a user's forced chat sleep.
                    wake_membership = true;
                }
                lifecycle::DeliveryDecision::WakeAgent => {
                    // An explicit ping wakes a globally sleeping agent.
                    wake_agent = true;
                    wake_membership = true;
                }
                lifecycle::DeliveryDecision::RetryUnresponsive => {
                    // Error mode notifies nothing; only an explicit ping
                    // makes the harness try again (and it may re-enter
                    // error mode if the retry fails).
                    retry_unresponsive = true;
                    wake_membership = true;
                }
            }
            let id = TriggerId {
                agent: target.id,
                channel,
                message: message.id,
            };
            if self
                .store
                .trigger_exists(id)
                .map_err(|e| PostError::Store(e.to_string()))?
            {
                if reason.is_ping() {
                    self.explain_suppressed(
                        target.id,
                        channel,
                        format!(
                            "@{} pinged, but no additional wake was created because this message already triggered one",
                            author.handle
                        ),
                        None,
                    );
                }
                skipped.push((target.id, "already_triggered"));
                continue;
            }
            // The hop budget and ping-pong damper are safeguards against
            // agents recursively waking one another. A plain broadcast does
            // not start that chain: active peers must still hear agent posts
            // after several turns in the room, just as they hear human posts.
            if author.kind == MemberKind::Agent && reason.is_direct() {
                if message.hop > self.policy.max_hops {
                    self.explain_suppressed(
                        target.id,
                        channel,
                        format!(
                            "@{} mentioned it, but the agent hop limit was reached; a human message resets it",
                            author.handle
                        ),
                        None,
                    );
                    skipped.push((target.id, "hop_limit"));
                    continue;
                }
                match self
                    .pstate
                    .agent_wake(&self.policy, channel, author.id, target.id)
                {
                    Damp::Allow => {}
                    Damp::Trip => {
                        self.explain_suppressed(
                            target.id,
                            channel,
                            format!(
                                "@{} hit the ping-pong limit; a human mention lifts it",
                                author.handle
                            ),
                            Some(author.id),
                        );
                        skipped.push((target.id, "ping_pong_limit"));
                        continue;
                    }
                    Damp::Paused => {
                        self.explain_suppressed(
                            target.id,
                            channel,
                            format!(
                                "@{} hit the ping-pong limit; a human mention lifts it",
                                author.handle
                            ),
                            Some(author.id),
                        );
                        skipped.push((target.id, "ping_pong_paused"));
                        continue;
                    }
                }
            }
            // Only now, after every drop check, may the ping change
            // lifecycle state (see the decision above).
            if wake_agent {
                // An explicit ping wakes a globally sleeping agent (and
                // clears any user-forced sleep); ping wakes are not a
                // user-set sleep.
                self.set_agent_lifecycle(target.id, LifecycleState::Active, false)
                    .map_err(|e| PostError::Store(e.to_string()))?;
            }
            if retry_unresponsive {
                // Leave error mode to retry; a failed attempt re-enters it.
                if self
                    .store
                    .agent_lifecycle(target.id)
                    .map_err(|e| PostError::Store(e.to_string()))?
                    != LifecycleState::Active
                {
                    self.set_agent_lifecycle(target.id, LifecycleState::Active, false)
                        .map_err(|e| PostError::Store(e.to_string()))?;
                }
                let rt = self.rt.entry((target.id, channel)).or_default();
                // Leave error mode to retry once. Sit one short of the
                // failure limit so a successful retry resets to 0 but a
                // failed one re-enters error mode (no auto-retry once red).
                rt.failures = self.policy.max_failures.saturating_sub(1);
                rt.red = None;
                rt.retry_at = None;
                self.publish_status(target.id, channel);
            }
            if wake_membership {
                // Only now, after every drop check, may the ping wake the
                // chat membership (see the decision above).
                self.wake_channel_memberships(target.id, channel)
                    .map_err(|e| PostError::Store(e.to_string()))?;
            }
            let inserted = self
                .store
                .ensure_pending_batch_trigger(
                    target.id,
                    channel,
                    message.id,
                    reason,
                    message.hop,
                    reason.is_direct(),
                    now,
                )
                .map_err(|e| PostError::Store(e.to_string()))?;
            if !inserted {
                if reason.is_ping() {
                    self.explain_suppressed(
                        target.id,
                        channel,
                        format!(
                            "@{} pinged, but no additional wake was created because this message already triggered one",
                            author.handle
                        ),
                        None,
                    );
                }
                skipped.push((target.id, "trigger_not_inserted"));
                continue;
            }
            woken.push(target.id);
        }
        let skipped_agents = skipped
            .iter()
            .map(|(agent, reason)| format!("{agent}:{reason}"))
            .collect::<Vec<_>>()
            .join(",");
        let mut context = log_ctx(author.id, channel);
        if let Some(turn) = cause {
            context = context.turn(turn);
        }
        chaos_log::log_with(
            LogLevel::Info,
            LOG,
            format_args!(
                "message routed message={} queued={} skipped={} skipped_agents=[{}]",
                message.id,
                woken.len(),
                skipped.len(),
                skipped_agents
            ),
            context,
        );
        for agent in woken {
            self.pump(now, agent, channel);
        }
        Ok(())
    }

    /// Re-runs trigger creation for an existing message (startup reconciliation,
    /// tests). Existing triggers are no-ops, so this never wakes twice.
    pub fn retrigger(&mut self, now: Millis, message: MessageId) -> Result<(), PostError> {
        let m = self
            .store
            .message(message)?
            .ok_or(PostError::UnknownMessage)?;
        let Some(author) = m.author.and_then(|a| self.store.member(a).ok().flatten()) else {
            return Ok(());
        };
        let fanout = self
            .store
            .is_fanout(message)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let targets = if fanout {
            Some(m.mentions.clone())
        } else {
            None
        };
        let everyone = !fanout
            && author.kind == MemberKind::Human
            && policy::parse_mentions(&m.body)
                .iter()
                .any(|h| policy::EVERYONE.contains(&h.as_str()));
        self.create_triggers(now, &m, &author, everyone, targets.as_deref(), None)
    }

    /// One row per target of a fan-out prompt: its reply obligation and the
    /// agent's reply to that exact prompt, if one has been posted yet.
    ///
    /// A prompt's mention list is its durable take group; `post_fanout` is
    /// what writes that list. No new table is needed for this slice.
    pub fn fanout_takes(&self, fanout: MessageId) -> Result<Vec<FanoutTake>, PostError> {
        let m = self
            .store
            .message(fanout)?
            .ok_or(PostError::UnknownMessage)?;
        if m.mentions.is_empty() {
            return Err(PostError::NotFanout);
        }
        let head = self.store.head_seq(m.channel)?;
        let replies = self
            .store
            .messages_between(m.channel, m.seq, head, 4096)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let mut takes = Vec::with_capacity(m.mentions.len());
        for member in &m.mentions {
            let obligation = self
                .store
                .obligation_state(TriggerId {
                    agent: *member,
                    channel: m.channel,
                    message: fanout,
                })
                .map_err(|e| PostError::Store(e.to_string()))?;
            let answer = replies
                .iter()
                .find(|r| r.reply_to == Some(fanout) && r.author == Some(*member))
                .cloned();
            takes.push(FanoutTake {
                member: *member,
                obligation,
                answer,
            });
        }
        Ok(takes)
    }

    pub fn system_note(
        &mut self,
        now: Millis,
        channel: ChannelId,
        text: &str,
    ) -> Result<Message, PostError> {
        let m = self
            .store
            .insert_message(&NewMessage {
                channel,
                author: None,
                origin: Origin::System,
                body: text,
                reply_to: None,
                mentions: &[],
                hop: 0,
                cause_batch: None,
                client_request_id: None,
                sent_at: now,
            })
            .map_err(|e| PostError::Store(e.to_string()))?;
        self.effects
            .push(Effect::Event(Box::new(CoreEvent::Message(m.clone()))));
        Ok(m)
    }

    /// Adds (`add`) or removes `member`'s `emoji` on `message`. Idempotent:
    /// adding twice or removing twice changes nothing and emits nothing.
    ///
    /// A reaction never wakes anyone: no trigger, no batch, no delivery, not
    /// even to the message's author. The only side effect beyond the store is
    /// on the reactor's own reply obligation: adding an emoji that answers a
    /// ping for this member ([`Engine::ping_answers`]: ✅ and 👍 unless
    /// configured, never 👀) to a message the reactor owes a reply closes that
    /// obligation as handled (`satisfied`, kind `react`). Any other emoji is
    /// recorded but leaves the obligation open for the turn-end rules.
    /// Removing a reaction later doesn't reopen it.
    pub fn react(
        &mut self,
        now: Millis,
        member: MemberId,
        message: MessageId,
        emoji: &str,
        add: bool,
    ) -> Result<Reacted, PostError> {
        let emoji = reaction::normalize(emoji).ok_or(PostError::InvalidEmoji)?;
        let m = self
            .store
            .message(message)?
            .ok_or(PostError::UnknownMessage)?;
        if !self.store.is_member(m.channel, member)? {
            return Err(PostError::UnknownMessage);
        }
        let answers = self.ping_answers(member, m.channel);
        let changed = if add {
            self.store
                .add_reaction(message, m.channel, member, &emoji, now)
                .map_err(|e| PostError::Store(e.to_string()))?
        } else {
            self.store
                .remove_reaction(message, member, &emoji)
                .map_err(|e| PostError::Store(e.to_string()))?
        };
        if changed {
            self.effects
                .push(Effect::Event(Box::new(CoreEvent::Reaction {
                    channel: m.channel,
                    message,
                    member,
                    emoji: emoji.clone(),
                    added: add,
                })));
        }
        if add && answers.answers(&emoji) {
            let t = TriggerId {
                agent: member,
                channel: m.channel,
                message,
            };
            self.store
                .resolve_obligation(t, ObligationState::Satisfied, None, "react")
                .map_err(|e| PostError::Store(e.to_string()))?;
        }
        Ok(Reacted { emoji, changed })
    }

    /// Pins (`pinned`) or unpins `message` for the whole channel: any member
    /// may do it, and it is idempotent. Never wakes or notifies anyone; the
    /// only effect is the `CoreEvent::Pin` the channel's views fold in.
    pub fn pin(
        &mut self,
        now: Millis,
        member: MemberId,
        message: MessageId,
        pinned: bool,
    ) -> Result<bool, PostError> {
        let m = self
            .store
            .message(message)?
            .ok_or(PostError::UnknownMessage)?;
        if !self.store.is_member(m.channel, member)? {
            return Err(PostError::UnknownMessage);
        }
        let changed = self
            .store
            .set_pin(message, m.channel, member, pinned, now)
            .map_err(|e| PostError::Store(e.to_string()))?;
        if changed {
            self.effects.push(Effect::Event(Box::new(CoreEvent::Pin {
                channel: m.channel,
                message,
                member,
                pinned,
            })));
        }
        Ok(changed)
    }

    /// The claimant's chosen worktree path to snapshot onto a claim
    /// (STRM-692/1078): the recorded selection, unless its checkout was
    /// deleted outside Core — then it is not a location and stays off.
    fn claim_worktree_snapshot(
        &self,
        member: MemberId,
        channel: ChannelId,
    ) -> Result<Option<Arc<str>>, PostError> {
        Ok(self
            .store
            .agent_worktree(member, channel)?
            .filter(|w| crate::worktree::exists(std::path::Path::new(w.path.as_ref())))
            .map(|w| w.path))
    }

    /// Claims (`claim` true) or releases (`claim` false) `message` for
    /// `member` (STRM-340): an agent picking up work on its own. One open
    /// claim per message. Claiming again as the current holder changes
    /// nothing; claiming someone else's live claim changes nothing and
    /// reports the current holder. A claim older than [`CLAIM_TTL_MS`]
    /// is released as timed out when the next claim arrives (lazy
    /// expiry). Releasing is the holder's own act, or a human's
    /// force-release. Never wakes or notifies anyone, and never answers
    /// a reply obligation: the claimant still owes the report back.
    ///
    /// With `done` (a release completing the work, STRM-342) the
    /// cross-model review gate applies: the claim completes only with
    /// a counting approval and no outstanding objection/request-changes
    /// (see [`GateSummary::passes`]); a blocked completion changes
    /// nothing and reports the gate. A human may complete past the
    /// gate — recorded as an `override` release. Plain releases
    /// (handing the claim back) are not gated.
    /// Mark (or clear) an agent's "waiting on the human" state (STRM-1084).
    /// Recorded against `message`; released when a human answers in chat.
    pub fn set_human_wait(
        &mut self,
        now: Millis,
        agent: MemberId,
        message: MessageId,
        question: Option<&str>,
    ) -> Result<HumanWaitOutcome, PostError> {
        let m = self
            .store
            .message(message)?
            .ok_or(PostError::UnknownMessage)?;
        if !self.store.is_member(m.channel, agent)? {
            return Err(PostError::UnknownMessage);
        }
        let member = self.store.member(agent)?.ok_or(PostError::UnknownMessage)?;
        if member.kind != MemberKind::Agent {
            return Err(PostError::Store("only agents can wait on the human".into()));
        }
        let existing = self.store.open_human_wait(m.channel, agent)?;
        let Some(question) = question.map(str::trim).filter(|q| !q.is_empty()) else {
            let changed = self
                .store
                .release_human_wait(m.channel, agent, now, None, "cleared")?;
            if changed {
                self.sync_human_wait_statuses(m.channel);
            }
            return Ok(HumanWaitOutcome {
                changed,
                wait: None,
            });
        };
        // Replace any existing open wait for this agent+channel.
        if existing.is_some() {
            let _ = self
                .store
                .release_human_wait(m.channel, agent, now, None, "replaced")?;
        }
        let wait = HumanWait {
            id: 0,
            channel: m.channel,
            message,
            agent,
            question: Arc::from(question),
            created_at: now,
        };
        let id = self.store.insert_human_wait(&wait)?;
        let wait = if id != 0 {
            Some(HumanWait { id, ..wait })
        } else {
            None
        };
        if let Some(w) = &wait {
            let q = w.question.trim();
            let short: String = q.chars().take(120).collect();
            let line = format!("waiting on human: {short}");
            self.rt.entry((agent, m.channel)).or_default().status = Some(Arc::from(line));
            self.publish_status(agent, m.channel);
        }
        Ok(HumanWaitOutcome {
            changed: wait.is_some(),
            wait,
        })
    }

    /// Clears the `waiting on human` presence of agents in `channel` whose
    /// marker is no longer open (released by a human answer, or cleared).
    fn sync_human_wait_statuses(&mut self, channel: ChannelId) {
        let agents: Vec<MemberId> = self
            .rt
            .iter()
            .filter(|((agent, ch), rt)| {
                *ch == channel
                    && rt
                        .status
                        .as_deref()
                        .is_some_and(|s| s.starts_with("waiting on human:"))
                    && self
                        .store
                        .open_human_wait(channel, *agent)
                        .ok()
                        .flatten()
                        .is_none()
            })
            .map(|((agent, _), _)| *agent)
            .collect();
        for agent in agents {
            if let Some(rt) = self.rt.get_mut(&(agent, channel)) {
                rt.status = None;
            }
            self.publish_status(agent, channel);
        }
    }

    pub fn claim(
        &mut self,
        now: Millis,
        member: MemberId,
        message: MessageId,
        claim: bool,
        done: bool,
    ) -> Result<ClaimOutcome, PostError> {
        self.claim_episode_with_meta(now, member, message, claim, None, done, None)
    }

    /// Like [`Engine::claim`], optionally requiring a release to match
    /// `expected_claim` (so a delayed retry cannot close a later
    /// episode, STRM-340).
    pub fn claim_episode(
        &mut self,
        now: Millis,
        member: MemberId,
        message: MessageId,
        claim: bool,
        expected_claim: Option<i64>,
        done: bool,
    ) -> Result<ClaimOutcome, PostError> {
        self.claim_episode_with_meta(now, member, message, claim, expected_claim, done, None)
    }

    /// Claim/release with optional metadata reported by the agent
    /// (paths, branch, PR — STRM-1079). Repeating an own claim with metadata
    /// updates it quietly (no wake, no new claim event).
    #[allow(clippy::too_many_arguments)]
    pub fn claim_episode_with_meta(
        &mut self,
        now: Millis,
        member: MemberId,
        message: MessageId,
        claim: bool,
        expected_claim: Option<i64>,
        done: bool,
        meta: Option<&ClaimMeta>,
    ) -> Result<ClaimOutcome, PostError> {
        let m = self
            .store
            .message(message)?
            .ok_or(PostError::UnknownMessage)?;
        if !self.store.is_member(m.channel, member)? {
            return Err(PostError::UnknownMessage);
        }
        let open = self.store.open_claim(m.channel, message)?;
        if claim {
            match &open {
                Some(open) if open.agent == member => {
                    // A repeat claim reports the current snapshot: a
                    // worktree chosen or created after this episode was
                    // placed (STRM-1078) belongs on the answer too.
                    let mut updated = open.clone();
                    if updated.worktree_path.is_none() {
                        updated.worktree_path = self.claim_worktree_snapshot(member, m.channel)?;
                    }
                    if let Some(meta) = meta {
                        if let Some(paths) = &meta.paths {
                            updated.paths = paths.clone();
                        }
                        if let Some(branch) = &meta.branch {
                            updated.branch = Some(branch.clone());
                        }
                        if let Some(pr) = &meta.pr {
                            updated.pr = Some(pr.clone());
                        }
                    }
                    let changed = updated.paths != open.paths
                        || updated.branch != open.branch
                        || updated.pr != open.pr;
                    if changed {
                        self.store.set_claim_metadata(
                            m.channel,
                            open.id,
                            &updated.paths,
                            updated.branch.as_deref(),
                            updated.pr.as_deref(),
                            open.merged,
                        )?;
                    }
                    return Ok(ClaimOutcome {
                        changed,
                        claim: Some(updated),
                        timed_out_previous: false,
                        accepted: true,
                        completed: false,
                        gate: None,
                    });
                }
                Some(open)
                    if now.saturating_sub(self.claim_last_activity(open)) <= CLAIM_TTL_MS =>
                {
                    return Ok(ClaimOutcome {
                        changed: false,
                        claim: Some(open.clone()),
                        timed_out_previous: false,
                        accepted: true,
                        completed: false,
                        gate: None,
                    });
                }
                _ => {}
            }
            let timed_out_previous = match &open {
                Some(previous) => {
                    // Close the episode we actually read, not whoever is
                    // open now: another Core instance sharing the same
                    // workspace may have replaced it already.
                    let closed = self.store.close_open_claim_by_id(
                        m.channel,
                        previous.id,
                        now,
                        "timeout",
                    )?;
                    if !closed {
                        let claim = self.store.open_claim(m.channel, message)?;
                        return Ok(ClaimOutcome {
                            changed: false,
                            accepted: claim.is_some(),
                            claim,
                            timed_out_previous: false,
                            completed: false,
                            gate: None,
                        });
                    }
                    self.push_claim_event(
                        m.channel,
                        message,
                        previous.agent,
                        false,
                        Some(previous),
                    );
                    self.note_claim_event(
                        now,
                        m.channel,
                        format!(
                            "{}'s claim on #{} timed out",
                            self.display_name(previous.agent),
                            m.seq
                        ),
                    );
                    true
                }
                None => false,
            };
            // Snapshot the claimant's chosen worktree (STRM-692), if
            // any, so the claim record says where the work happens. A
            // selection whose checkout was deleted outside Core is not
            // a location: leave it off the new snapshot (existing
            // claims keep their recorded path as history).
            let worktree_path = self.claim_worktree_snapshot(member, m.channel)?;
            let model = self.model_key(member)?;
            let mut mine = Claim {
                id: 0,
                channel: m.channel,
                message,
                agent: member,
                claimed_at: now,
                worktree_path,
                model,
                paths: meta.and_then(|m| m.paths.clone()).unwrap_or_default(),
                branch: meta.and_then(|m| m.branch.clone()),
                pr: meta.and_then(|m| m.pr.clone()),
                merged: None,
            };
            let inserted_id = self.store.insert_claim(&mine)?;
            if inserted_id != 0 {
                mine.id = inserted_id;
                self.push_claim_event(m.channel, message, member, true, Some(&mine));
                self.note_claim_event(
                    now,
                    m.channel,
                    format!("{} claimed #{}", self.display_name(member), m.seq),
                );
                self.notice_path_overlaps(now, &mine, m.seq);
                Ok(ClaimOutcome {
                    changed: true,
                    accepted: true,
                    claim: Some(mine),
                    timed_out_previous,
                    completed: false,
                    gate: None,
                })
            } else {
                // An open claim appeared between the read and the insert;
                // report whoever holds it now.
                // (fallthrough to the shared outcome below)
                let claim = self.store.open_claim(m.channel, message)?;
                Ok(ClaimOutcome {
                    changed: false,
                    accepted: claim.is_some(),
                    claim,
                    timed_out_previous,
                    completed: false,
                    gate: None,
                })
            }
        } else if done {
            // Completion (STRM-342): gate on cross-model reviews of
            // this claim episode. The claimant completes when the gate
            // passes; a human may complete past it (logged override);
            // anyone else just gets the gate state back, unchanged.
            match &open {
                None => Ok(ClaimOutcome {
                    changed: false,
                    accepted: false,
                    claim: None,
                    timed_out_previous: false,
                    completed: false,
                    gate: None,
                }),
                Some(open) => {
                    let gate = self.review_gate(m.channel, message, open)?;
                    let is_human = self
                        .store
                        .member(member)?
                        .is_some_and(|mm| mm.kind == MemberKind::Human);
                    let mine = open.agent == member;
                    if !gate.passes() && mine && !is_human {
                        // STRM-1019: a blocked completion used to stop the
                        // room silently — the author stops and the human
                        // only finds out by asking. Post a review request
                        // the room can see: who is asking, why the gate is
                        // blocked, and which channel agents are eligible
                        // (a known different model) — or that none is here.
                        let author_model = match open.model.clone() {
                            Some(model) => Some(model),
                            None => self.model_key(open.agent)?,
                        };
                        let eligible =
                            self.eligible_reviewers(m.channel, open.agent, &author_model)?;
                        let label = self.display_name(open.agent);
                        let why = if !gate.objected.is_empty() {
                            format!(
                                "objected by {}",
                                gate.objected
                                    .iter()
                                    .map(|id| self.display_name(*id))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        } else if !gate.changes_requested.is_empty() {
                            format!(
                                "changes requested by {}",
                                gate.changes_requested
                                    .iter()
                                    .map(|id| self.display_name(*id))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        } else {
                            "no counting different-model approval yet".into()
                        };
                        let body = match &author_model {
                            None => format!(
                                "{}'s completion on #{} is blocked at the review gate: their model is not identified, so no review can count yet (STRM-1019).",
                                label, m.seq
                            ),
                            Some(_) if eligible.is_empty() => format!(
                                "{}'s completion on #{} is blocked at the review gate ({why}); no eligible different-model reviewer is in this room — a human can review or complete past the gate (STRM-1019).",
                                label, m.seq
                            ),
                            Some(_) => {
                                let names = eligible
                                    .iter()
                                    .map(|id| self.display_name(*id))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                format!(
                                    "{} asked the room for a different-model review on #{} — the gate is blocked ({why}). Eligible reviewers: {names} (STRM-1019).",
                                    label, m.seq
                                )
                            }
                        };
                        let request = ReviewRequest {
                            channel: m.channel,
                            message,
                            member: open.agent,
                            claim_id: Some(open.id),
                            eligible: if author_model.is_some() {
                                eligible
                            } else {
                                Vec::new()
                            },
                            claimant_model_known: author_model.is_some(),
                            created_at: now,
                        };
                        // A repeat blocked attempt for the same claim with
                        // the same eligible set is the same request: do not
                        // post or wake again (STRM-1019).
                        let duplicate = self
                            .review_requests
                            .get(&(m.channel, message))
                            .is_some_and(|existing| {
                                existing.member == request.member
                                    && existing.claim_id == request.claim_id
                                    && existing.eligible == request.eligible
                                    && existing.claimant_model_known == request.claimant_model_known
                            });
                        if !duplicate {
                            self.review_requests
                                .insert((m.channel, message), request.clone());
                            self.effects
                                .push(Effect::Event(Box::new(CoreEvent::ReviewRequested(
                                    request.clone(),
                                ))));
                            if let Some(note) = self.note_claim_event_message(now, m.channel, body)
                            {
                                self.wake_reviewers(now, m.channel, &note, &request.eligible)?;
                            }
                        }
                        return Ok(ClaimOutcome {
                            changed: false,
                            accepted: true,
                            claim: Some(open.clone()),
                            timed_out_previous: false,
                            completed: false,
                            gate: Some(gate),
                        });
                    }
                    if !mine && !is_human {
                        return Ok(ClaimOutcome {
                            changed: false,
                            accepted: true,
                            claim: Some(open.clone()),
                            timed_out_previous: false,
                            completed: false,
                            gate: Some(gate),
                        });
                    }
                    let reason = if gate.passes() { "done" } else { "override" };
                    let snapshot = gate.snapshot();
                    // STRM-1079: the merged verdict is computed by the host
                    // off the actor and passed in; the engine stays pure.
                    let merged = if open.branch.is_some() || open.pr.is_some() {
                        meta.and_then(|m| m.merged)
                    } else {
                        None
                    };
                    if merged.is_some() {
                        self.store.set_claim_metadata(
                            m.channel,
                            open.id,
                            &open.paths,
                            open.branch.as_deref(),
                            open.pr.as_deref(),
                            merged,
                        )?;
                    }
                    let changed = self.store.close_open_claim(
                        m.channel,
                        message,
                        now,
                        reason,
                        Some(&snapshot),
                    )?;
                    if changed {
                        self.push_claim_event(m.channel, message, member, false, Some(open));
                        let label = self.display_name(member);
                        let pr_suffix = open
                            .pr
                            .as_deref()
                            .map(|pr| {
                                if merged == Some(true) {
                                    format!(" (PR {pr}, merged)")
                                } else {
                                    format!(" (PR {pr})")
                                }
                            })
                            .unwrap_or_default();
                        let body = if gate.passes() {
                            format!("{label} completed #{}{pr_suffix}", m.seq)
                        } else {
                            format!("{label} completed #{} (override){pr_suffix}", m.seq)
                        };
                        self.note_claim_event(now, m.channel, body);
                    }
                    Ok(ClaimOutcome {
                        changed,
                        accepted: false,
                        claim: None,
                        timed_out_previous: false,
                        completed: changed,
                        gate: Some(gate),
                    })
                }
            }
        } else {
            match &open {
                None => Ok(ClaimOutcome {
                    changed: false,
                    accepted: false,
                    claim: None,
                    timed_out_previous: false,
                    completed: false,
                    gate: None,
                }),
                Some(open) if expected_claim.is_some_and(|cid| open.id != cid) => {
                    Ok(ClaimOutcome {
                        changed: false,
                        accepted: true,
                        claim: Some(open.clone()),
                        timed_out_previous: false,
                        completed: false,
                        gate: None,
                    })
                }
                Some(open) if open.agent == member => {
                    let changed = self
                        .store
                        .close_open_claim_by_id(m.channel, open.id, now, "released")?;
                    if changed {
                        self.push_claim_event(m.channel, message, member, false, Some(open));
                        self.note_claim_event(
                            now,
                            m.channel,
                            format!("{} released #{}", self.display_name(member), m.seq),
                        );
                    }
                    Ok(ClaimOutcome {
                        changed,
                        accepted: false,
                        claim: None,
                        timed_out_previous: false,
                        completed: false,
                        gate: None,
                    })
                }
                Some(open) => {
                    // Only a human (the CEO) may take a claim away from
                    // its holder; agents coordinate in the open instead.
                    let is_human = self
                        .store
                        .member(member)?
                        .is_some_and(|mm| mm.kind == MemberKind::Human);
                    if !is_human {
                        return Ok(ClaimOutcome {
                            changed: false,
                            accepted: true,
                            claim: Some(open.clone()),
                            timed_out_previous: false,
                            completed: false,
                            gate: None,
                        });
                    }
                    let changed = self.store.close_open_claim_by_id(
                        m.channel,
                        open.id,
                        now,
                        "force_released",
                    )?;
                    if changed {
                        self.push_claim_event(m.channel, message, member, false, Some(open));
                        self.note_claim_event(
                            now,
                            m.channel,
                            format!("{} force-released #{}", self.display_name(member), m.seq),
                        );
                    }
                    Ok(ClaimOutcome {
                        changed,
                        accepted: false,
                        claim: None,
                        timed_out_previous: false,
                        completed: false,
                        gate: None,
                    })
                }
            }
        }
    }

    /// The name shown in timeline events for a channel member.
    fn display_name(&self, member: MemberId) -> String {
        self.store
            .member(member)
            .ok()
            .flatten()
            .map(|m| m.name.to_string())
            .unwrap_or_else(|| "Someone".into())
    }

    /// Records a claim/review state change as a system timeline event.
    /// A failed note must not undo the action that already committed.
    fn note_claim_event(&mut self, now: Millis, channel: ChannelId, body: String) {
        let _ = self.note_claim_event_message(now, channel, body);
    }

    /// Posts a claim/review timeline note and returns the message so a
    /// blocked completion's review request can use it as its wake trigger
    /// (STRM-1019). A failed note is logged, never undoes the action.
    fn note_claim_event_message(
        &mut self,
        now: Millis,
        channel: ChannelId,
        body: String,
    ) -> Option<Message> {
        match self.system_note(now, channel, &body) {
            Ok(m) => Some(m),
            Err(error) => {
                log_event(
                    LogLevel::Warn,
                    MemberId(0),
                    channel,
                    format!("could not record timeline event: {error}"),
                );
                None
            }
        }
    }

    /// STRM-1019: a blocked completion's review request reaches eligible
    /// different-model reviewers even when they are idle or asleep. Each
    /// reviewer gets one ping-like trigger on the request note (no reply
    /// obligation) and the same lifecycle wake an explicit ping performs.
    fn wake_reviewers(
        &mut self,
        now: Millis,
        channel: ChannelId,
        note: &Message,
        eligible: &[MemberId],
    ) -> Result<(), PostError> {
        let reason = WakeReason::ReviewRequest;
        let mut woken = Vec::new();
        for &reviewer in eligible {
            let (decision, skip_reason) = self
                .delivery_assessment(reviewer, channel, reason)
                .map_err(|e| PostError::Store(e.to_string()))?;
            let mut wake_membership = false;
            let mut wake_agent = false;
            let mut retry_unresponsive = false;
            match decision {
                DeliveryDecision::Deliver => {}
                DeliveryDecision::Skip => {
                    chaos_log::log_with(
                        LogLevel::Info,
                        LOG,
                        format_args!("review request skipped reason={skip_reason}"),
                        log_ctx(reviewer, channel),
                    );
                    continue;
                }
                DeliveryDecision::WakeMembership => wake_membership = true,
                DeliveryDecision::WakeAgent => {
                    wake_agent = true;
                    wake_membership = true;
                }
                DeliveryDecision::RetryUnresponsive => {
                    retry_unresponsive = true;
                    wake_membership = true;
                }
            }
            let inserted = self
                .store
                .ensure_pending_batch_trigger(
                    reviewer, channel, note.id, reason, note.hop, false, now,
                )
                .map_err(|e| PostError::Store(e.to_string()))?;
            if !inserted {
                continue;
            }
            if wake_agent {
                // A review request is an explicit ask, like a ping: it wakes
                // a globally sleeping reviewer (and clears a user-forced
                // sleep, as a ping does).
                self.set_agent_lifecycle(reviewer, LifecycleState::Active, false)
                    .map_err(|e| PostError::Store(e.to_string()))?;
            }
            if retry_unresponsive {
                // Leave error mode to retry once; a failed attempt re-enters
                // it (the same rule as an explicit ping).
                if self
                    .store
                    .agent_lifecycle(reviewer)
                    .map_err(|e| PostError::Store(e.to_string()))?
                    != LifecycleState::Active
                {
                    self.set_agent_lifecycle(reviewer, LifecycleState::Active, false)
                        .map_err(|e| PostError::Store(e.to_string()))?;
                }
                let rt = self.rt.entry((reviewer, channel)).or_default();
                rt.failures = self.policy.max_failures.saturating_sub(1);
                rt.red = None;
                rt.retry_at = None;
                self.publish_status(reviewer, channel);
            }
            if wake_membership {
                self.wake_channel_memberships(reviewer, channel)
                    .map_err(|e| PostError::Store(e.to_string()))?;
            }
            woken.push(reviewer);
        }
        for reviewer in woken {
            self.pump(now, reviewer, channel);
        }
        Ok(())
    }

    /// When a claim last saw activity from its holder (STRM-1080): the later
    /// of when it was placed and the holder's latest message anywhere in the
    /// project. A holder alive and answering elsewhere keeps the claim.
    fn claim_last_activity(&self, claim: &Claim) -> Millis {
        let posted = self
            .store
            .member_last_message_at(claim.agent, claim.channel)
            .ok()
            .flatten()
            .unwrap_or(claim.claimed_at);
        posted.max(claim.claimed_at)
    }

    /// Releases an open claim whose holder went Unresponsive or whose
    /// activity deadline passed (STRM-1080): closes the episode, emits the
    /// claim event and posts one system notice naming the message and why.
    /// A notice, not a dispatch: nothing is assigned and nobody wakes.
    fn lapse_claim(&mut self, now: Millis, claim: &Claim, release_reason: &str, why: &str) {
        let Ok(closed) =
            self.store
                .close_open_claim_by_id(claim.channel, claim.id, now, release_reason)
        else {
            return;
        };
        if !closed {
            return;
        }
        self.push_claim_event(
            claim.channel,
            claim.message,
            claim.agent,
            false,
            Some(claim),
        );
        let seq = self
            .store
            .message(claim.message)
            .ok()
            .flatten()
            .map(|m| m.seq)
            .unwrap_or(0);
        self.note_claim_event(
            now,
            claim.channel,
            format!(
                "{}'s claim on #{seq} lapsed: {why}",
                self.display_name(claim.agent)
            ),
        );
    }

    /// Sweeps open claims (STRM-1080): a holder that is Unresponsive loses
    /// the claim at once; a claim with no holder activity for the TTL
    /// lapses. Runs from the host timer (`next_deadline` picks the earliest
    /// claim deadline and wakes at once for an Unresponsive holder).
    fn sweep_claims(&mut self, now: Millis) {
        let Ok(claims) = self.store.all_open_claims() else {
            return;
        };
        for claim in claims {
            if self.status(claim.agent, claim.channel).glow == Glow::Unresponsive {
                self.lapse_claim(now, &claim, "unresponsive", "holder is unresponsive");
                continue;
            }
            let last = self.claim_last_activity(&claim);
            if now.saturating_sub(last) >= CLAIM_TTL_MS {
                let why = format!("nothing since {}", Self::clock_hhmm(last));
                self.lapse_claim(now, &claim, "timeout", &why);
            }
        }
    }

    /// Posts one quiet system notice when a new claim's declared paths
    /// overlap another live claim's in the channel (STRM-1079), naming both
    /// claims and the path before any code is written.
    fn notice_path_overlaps(&mut self, now: Millis, mine: &Claim, my_seq: Seq) {
        if mine.paths.is_empty() {
            return;
        }
        let Ok(others) = self.store.open_claims(mine.channel) else {
            return;
        };
        let mut overlaps = Vec::new();
        for other in others {
            if other.id == mine.id || other.agent == mine.agent || other.paths.is_empty() {
                continue;
            }
            for a in &mine.paths {
                for b in &other.paths {
                    if let Some(path) = declared_paths_overlap(a, b) {
                        let other_seq = self
                            .store
                            .message(other.message)
                            .ok()
                            .flatten()
                            .map(|m| m.seq)
                            .unwrap_or(0);
                        overlaps.push(format!(
                            "{}'s claim #{} on #{} and {}'s claim #{} on #{} both declare {}",
                            self.display_name(mine.agent),
                            mine.id,
                            my_seq,
                            self.display_name(other.agent),
                            other.id,
                            other_seq,
                            path
                        ));
                    }
                }
            }
        }
        overlaps.sort();
        overlaps.dedup();
        if !overlaps.is_empty() {
            self.note_claim_event(
                now,
                mine.channel,
                format!("Overlapping claimed paths: {}", overlaps.join("; ")),
            );
        }
    }

    /// Decides a worktree request (STRM-692) inside the actor: checks,
    /// resolves the project folder, and settles whatever needs no git
    /// (reuse, nothing to remove, stale rows). Anything needing git
    /// comes back as a [`WorktreePlan`] for the host to run outside
    /// the actor, then [`Engine::worktree_apply`] records it.
    pub fn worktree_plan(
        &mut self,
        agent: MemberId,
        channel: ChannelId,
        remove: bool,
        force: bool,
    ) -> Result<WorktreePlanOutcome, PostError> {
        if !self.store.is_member(channel, agent)? {
            return Err(PostError::NotMember);
        }
        let member = self.store.member(agent)?.ok_or(PostError::NotMember)?;
        let project_id = self
            .store
            .project_for_channel(channel)
            .ok_or(PostError::UnknownChannel)?;
        let project = self
            .store
            .project(&project_id)?
            .ok_or(PostError::UnknownChannel)?;
        let root = project.root_path.clone().ok_or_else(|| {
            PostError::Worktree("this project has no folder on this machine".into())
        })?;
        // Make the folder absolute before deriving paths: Git's `-C`
        // would otherwise resolve a relative root twice (once for the
        // checkout, once for the path handed to `worktree add`).
        let raw: &str = root.as_ref();
        let root = std::path::absolute(raw).map_err(|e| {
            PostError::Worktree(format!("could not resolve project folder {raw}: {e}"))
        })?;
        let handle = member.handle.clone();
        let det_path =
            crate::worktree::path_for(&root, &handle, channel).map_err(PostError::Worktree)?;
        let det_branch =
            crate::worktree::branch_for(&handle, channel).map_err(PostError::Worktree)?;

        if remove {
            return Ok(match self.store.agent_worktree(agent, channel)? {
                Some(existing) => {
                    let path = std::path::PathBuf::from(existing.path.as_ref());
                    if !crate::worktree::in_root(&root, &path) {
                        // The project folder moved on: that checkout is
                        // not ours to verify or remove here. Leave it
                        // untouched and forget the outdated selection
                        // so a checkout under the current folder can be
                        // chosen.
                        self.store.delete_agent_worktree(agent, channel)?;
                        WorktreePlanOutcome::Done(WorktreeOutcome {
                            path: None,
                            branch: None,
                            created: false,
                            removed: false,
                            removal_pending: false,
                        })
                    } else if crate::worktree::exists(&path) {
                        WorktreePlanOutcome::Planned(WorktreePlan {
                            action: WorktreeAction::Remove,
                            root,
                            path,
                            branch: existing.branch.to_string(),
                            handle,
                            channel,
                            force,
                            defer: false,
                        })
                    } else {
                        // Directory already gone: forget the choice;
                        // nothing was removed.
                        self.store.delete_agent_worktree(agent, channel)?;
                        WorktreePlanOutcome::Done(WorktreeOutcome {
                            path: None,
                            branch: None,
                            created: false,
                            removed: false,
                            removal_pending: false,
                        })
                    }
                }
                None => {
                    if crate::worktree::exists(&det_path) {
                        // No recorded choice; clean up a stray
                        // directory at the deterministic path.
                        WorktreePlanOutcome::Planned(WorktreePlan {
                            action: WorktreeAction::Remove,
                            root,
                            path: det_path,
                            branch: det_branch,
                            handle,
                            channel,
                            force,
                            defer: false,
                        })
                    } else {
                        WorktreePlanOutcome::Done(WorktreeOutcome {
                            path: None,
                            branch: None,
                            created: false,
                            removed: false,
                            removal_pending: false,
                        })
                    }
                }
            });
        }

        if let Some(existing) = self.store.agent_worktree(agent, channel)? {
            let path = std::path::PathBuf::from(existing.path.as_ref());
            if !crate::worktree::in_root(&root, &path) {
                // A selection saved under a previous project folder:
                // leave that checkout intact and choose a new one here.
                self.store.delete_agent_worktree(agent, channel)?;
            } else if crate::worktree::exists(&path) {
                // A `.git` entry only says the directory was a checkout:
                // the agent may have switched it to another branch or
                // replaced it with a worktree of another repository.
                // Verify off-actor (like every other git step) before
                // reporting success, and reuse it when it still matches.
                return Ok(WorktreePlanOutcome::Planned(WorktreePlan {
                    action: WorktreeAction::Verify,
                    root,
                    path,
                    branch: existing.branch.to_string(),
                    handle,
                    channel,
                    force,
                    defer: false,
                }));
            } else {
                // Stale row: the directory is gone, so forget it and recreate.
                self.store.delete_agent_worktree(agent, channel)?;
            }
        }
        Ok(WorktreePlanOutcome::Planned(WorktreePlan {
            action: WorktreeAction::Create,
            root,
            path: det_path,
            branch: det_branch,
            handle,
            channel,
            force,
            defer: false,
        }))
    }

    /// Records a finished worktree git step (STRM-692): inserts the
    /// choice after a create, forgets it after a removal. `created`
    /// is what the git step reported for a create.
    pub fn worktree_apply(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        plan: &WorktreePlan,
        created: bool,
    ) -> Result<WorktreeOutcome, PostError> {
        let path: Arc<str> = Arc::from(plan.path.to_string_lossy().into_owned());
        let branch: Arc<str> = Arc::from(plan.branch.clone());
        match plan.action {
            WorktreeAction::Create => {
                // The project may have been pointed at another folder
                // while git ran off the actor. Both the check and the
                // insert happen inside the actor, so a checkout for a
                // superseded root can never become the recorded choice.
                let project_id = self
                    .store
                    .project_for_channel(channel)
                    .ok_or(PostError::UnknownChannel)?;
                let project = self
                    .store
                    .project(&project_id)?
                    .ok_or(PostError::UnknownChannel)?;
                let current = project
                    .root_path
                    .as_deref()
                    .and_then(|root| std::path::absolute(root).ok());
                if current.as_deref() != Some(plan.root.as_path()) {
                    return Err(PostError::Worktree(format!(
                        "the project folder changed while {} was being created; \
                         no worktree was recorded",
                        plan.path.display()
                    )));
                }
                self.store.insert_agent_worktree(&AgentWorktree {
                    agent,
                    channel,
                    path: path.clone(),
                    branch: branch.clone(),
                    created_at: now,
                })?;
                Ok(WorktreeOutcome {
                    path: Some(path),
                    branch: Some(branch),
                    created,
                    removed: false,
                    removal_pending: false,
                })
            }
            WorktreeAction::Verify => Ok(WorktreeOutcome {
                path: Some(path),
                branch: Some(branch),
                created: false,
                removed: false,
                removal_pending: false,
            }),
            WorktreeAction::Remove => {
                self.store.delete_agent_worktree(agent, channel)?;
                Ok(WorktreeOutcome {
                    path: Some(path),
                    branch: Some(branch),
                    created: false,
                    removed: !plan.defer,
                    removal_pending: plan.defer,
                })
            }
        }
    }

    /// Gets (`remove` false) or removes (`remove` true) `agent`'s git
    /// worktree for `channel`'s project (STRM-692): the agent choosing
    /// to work in its own isolated checkout instead of the shared main
    /// checkout. Created once from the main checkout's HEAD on branch
    /// `chaos/<handle>-<channel>` under
    /// `.chaos/worktrees/<handle>-<channel>`; later calls return the
    /// same worktree. Removal refuses while dirty (ignored files only
    /// with `force`) and keeps the branch either way. A live session's
    /// cwd does not move — the caller works in the returned path —
    /// but the choice is recorded and snapshotted onto claims (see
    /// [`Engine::claim`]).
    ///
    /// Synchronous composition of plan/git/apply for callers already
    /// inside the actor (the MCP handler); the host's async paths run
    /// the git step outside the actor via the same plan/apply split.
    pub fn worktree(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        remove: bool,
        force: bool,
    ) -> Result<WorktreeOutcome, PostError> {
        match self.worktree_plan(agent, channel, remove, force)? {
            WorktreePlanOutcome::Done(outcome) => Ok(outcome),
            WorktreePlanOutcome::Planned(plan) => {
                let created = plan.run_git().map_err(PostError::Worktree)?;
                self.worktree_apply(now, agent, channel, &plan, created)
            }
        }
    }

    fn push_claim_event(
        &mut self,
        channel: ChannelId,
        message: MessageId,
        member: MemberId,
        claimed: bool,
        claim: Option<&Claim>,
    ) {
        // A claim episode starting or ending clears any earlier blocked-done
        // review request for that message (STRM-1019).
        self.review_requests.remove(&(channel, message));
        self.effects.push(Effect::Event(Box::new(CoreEvent::Claim {
            channel,
            message,
            member,
            claimed,
            claim_id: claim.map(|c| c.id),
            claimed_at: claim.map_or(0, |c| c.claimed_at),
            model: claim.and_then(|c| c.model.clone()),
        })));
    }

    /// The member's canonical model key via the shared harness
    /// grouping (`anthropic/claude-opus-5.5` on fx and
    /// `claude-opus-5-5` on Claude Code are one model); `None` when
    /// the member has no model row (humans, legacy harness agents) or
    /// runs its harness's default model — a default names no model
    /// (the grouping key `default@<harness>` is not one), so it can
    /// never satisfy model diversity at the gate (STRM-342).
    /// Prefers the model the session actually reported (STRM-940) when
    /// present, since that is what the harness really ran. If the latest
    /// session fell back to the harness default without naming a model
    /// (STRM-1081), the member has no identified model: the configured
    /// model is not what answered, so it is `None`. Only before any
    /// session has resolved one does the configured model stand in.
    fn model_key(&self, member: MemberId) -> Result<Option<Arc<str>>, PostError> {
        let mm = crate::roster::model_member(self.conn(), member)
            .map_err(|e| PostError::Store(e.to_string()))?;
        Ok(mm.and_then(|mm| {
            let id = if let Some(reported) = mm.reported_model.as_deref() {
                reported
            } else if mm.resolved_default {
                return None;
            } else {
                mm.model.as_deref()?
            };
            let info = crate::harness::ModelInfo::new(Some(id), mm.model_name.as_ref());
            Some(Arc::from(crate::harness::model_key(&mm.harness, &info)))
        }))
    }

    /// Why a recorded approval does not count toward the gate (STRM-342,
    /// STRM-1081), or `None` when it does: both models must be known and
    /// different. An unknown author model is called out explicitly rather
    /// than guessing the configured model; an unknown reviewer model or a
    /// same-model pair never counts either.
    fn uncounted_reason(
        reviewer_model: &Option<Arc<str>>,
        author_model: &Option<Arc<str>>,
    ) -> Option<Arc<str>> {
        match (reviewer_model, author_model) {
            (None, _) => Some(Arc::from("reviewer model unknown")),
            (Some(_), None) => Some(Arc::from("author model unknown")),
            (Some(reviewer), Some(author)) if reviewer == author => {
                Some(Arc::from(format!("same model: {reviewer}")))
            }
            _ => None,
        }
    }

    /// Whether a recorded approval counts toward the gate (STRM-342): the
    /// reviewer is on a known model different from the claimant's known model
    /// (both recorded at review time). An approve with either model unknown
    /// never counts.
    fn counts_toward_gate(
        reviewer_model: &Option<Arc<str>>,
        author_model: &Option<Arc<str>>,
    ) -> bool {
        Self::uncounted_reason(reviewer_model, author_model).is_none()
    }

    /// Records `reviewer`'s review of the claimed work in `message`
    /// (STRM-342). The reviewer must be a channel member who is not
    /// the claimant, and the message must currently be claimed.
    /// Same-model reviews are recorded (the audit trail) but don't
    /// count toward the gate. Never wakes anyone.
    pub fn review(
        &mut self,
        now: Millis,
        reviewer: MemberId,
        message: MessageId,
        outcome: ReviewOutcome,
        note: Option<&str>,
    ) -> Result<Reviewed, PostError> {
        let m = self
            .store
            .message(message)?
            .ok_or(PostError::UnknownMessage)?;
        if !self.store.is_member(m.channel, reviewer)? {
            return Err(PostError::UnknownMessage);
        }
        let open = self
            .store
            .open_claim(m.channel, message)?
            .ok_or(PostError::NotClaimed)?;
        if open.agent == reviewer {
            return Err(PostError::OwnClaim);
        }
        let reviewer_model = self.model_key(reviewer)?;
        // Prefer the model recorded on the claim (what the claimant's session
        // had resolved to when they took the work, STRM-1081); fall back to
        // the current resolved model for claims placed before it was recorded
        // or before the claimant's session had reported one.
        let author_model = match open.model.clone() {
            Some(model) => Some(model),
            None => self.model_key(open.agent)?,
        };
        let review = Review {
            channel: m.channel,
            target: message,
            author: open.agent,
            reviewer,
            reviewer_model,
            author_model,
            outcome,
            note: note
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(|n| Arc::from(n.chars().take(500).collect::<String>())),
            created_at: now,
            claim_id: Some(open.id),
        };
        self.store.insert_review(&review)?;
        self.effects.push(Effect::Event(Box::new(CoreEvent::Review {
            channel: m.channel,
            message,
            member: reviewer,
            outcome,
            reviewer_model: review.reviewer_model.clone(),
            author_model: review.author_model.clone(),
            note: review.note.clone(),
            claim_id: review.claim_id,
            created_at: review.created_at,
        })));
        let verb = match outcome {
            ReviewOutcome::Approve => "approved",
            ReviewOutcome::RequestChanges => "requested changes on",
            ReviewOutcome::Object => "objected to",
        };
        let mut body = format!("{} {verb} #{}", self.display_name(reviewer), m.seq);
        if let Some(note) = &review.note {
            body.push_str(": ");
            body.push_str(note);
        }
        self.note_claim_event(now, m.channel, body);
        let counts_toward_gate = outcome == ReviewOutcome::Approve
            && Self::counts_toward_gate(&review.reviewer_model, &review.author_model);
        Ok(Reviewed {
            review,
            counts_toward_gate,
        })
    }

    /// The gate state for one claim episode (STRM-342): each
    /// reviewer's latest word among reviews of this claimant's work
    /// recorded since the claim was placed.
    fn review_gate(
        &self,
        channel: ChannelId,
        message: MessageId,
        open: &Claim,
    ) -> Result<GateSummary, PostError> {
        let mut latest: HashMap<MemberId, Review> = HashMap::new();
        for r in self.store.reviews_for_message(channel, message)? {
            if r.claim_id == Some(open.id) {
                latest.insert(r.reviewer, r);
            }
        }
        let mut gate = GateSummary::default();
        for (reviewer, r) in latest {
            match r.outcome {
                ReviewOutcome::Approve => {
                    match Self::uncounted_reason(&r.reviewer_model, &r.author_model) {
                        Some(reason) => gate.uncounted.push(UncountedApproval { reviewer, reason }),
                        None => gate.approvals += 1,
                    }
                }
                ReviewOutcome::Object => gate.objected.push(reviewer),
                ReviewOutcome::RequestChanges => gate.changes_requested.push(reviewer),
            }
        }
        gate.objected.sort();
        gate.changes_requested.sort();
        gate.uncounted.sort_by_key(|u| u.reviewer);
        Ok(gate)
    }

    /// Eligible reviewers for a claim's cross-model gate (STRM-1019): the
    /// channel's agents other than the claimant whose resolved model key is
    /// known and different from the claimant's. An unidentified claimant
    /// model yields an empty list — no review can count against it yet
    /// (STRM-1081) — and the caller says so instead of naming anyone.
    /// Model-less members (harness defaults) are never eligible, matching
    /// what the gate itself counts.
    fn eligible_reviewers(
        &self,
        channel: ChannelId,
        claimant: MemberId,
        claimant_model: &Option<Arc<str>>,
    ) -> Result<Vec<MemberId>, PostError> {
        let Some(author) = claimant_model else {
            return Ok(Vec::new());
        };
        let mut eligible = Vec::new();
        for member in self
            .store
            .members_of(channel)
            .map_err(|e| PostError::Store(e.to_string()))?
        {
            if member.kind != MemberKind::Agent || member.id == claimant {
                continue;
            }
            if let Some(model) = self.model_key(member.id)?
                && &model != author
            {
                eligible.push(member.id);
            }
        }
        Ok(eligible)
    }

    /// Which reactions answer a ping for `agent` in `channel`: the agent's own
    /// list (`agents.json`), else a roster model member's own list (stored on
    /// `model_members`), else the channel's project setting, else the default
    /// (✅, 👍). A stored value that no longer parses counts as unset.
    pub fn ping_answers(&self, agent: MemberId, channel: ChannelId) -> PingAnswers {
        if let Some(own) = self.ping_answers.get(&agent) {
            return own.clone();
        }
        if let Ok(Some(own)) = self.member_ping_answers(agent) {
            return own;
        }
        self.store
            .channel(channel)
            .ok()
            .flatten()
            .and_then(|ch| self.project_ping_answers(&ch.project).ok().flatten())
            .unwrap_or_default()
    }

    /// Sets (`Some`) or clears an agent's own ping-answer list, which wins
    /// over the project's.
    pub fn set_agent_ping_answers(&mut self, agent: MemberId, answers: Option<PingAnswers>) {
        match answers {
            Some(a) => {
                self.ping_answers.insert(agent, a);
            }
            None => {
                self.ping_answers.remove(&agent);
            }
        }
    }

    /// A roster model member's own ping-answer list, or `None` when it has
    /// none (or is not a model member).
    pub fn member_ping_answers(
        &self,
        member: MemberId,
    ) -> Result<Option<PingAnswers>, rusqlite::Error> {
        let Some(raw) = crate::roster::ping_answers(self.conn(), member)? else {
            return Ok(None);
        };
        Ok(serde_json::from_str::<Vec<String>>(&raw)
            .ok()
            .and_then(|list| PingAnswers::parse(&list).ok()))
    }

    /// Validates and stores a roster model member's own ping-answer list
    /// (`None` clears it, back to the project setting). Same validation as
    /// the project setting and `agents.json`; junk is rejected whole. Returns
    /// the member's own list now (`None`: it follows the project).
    pub fn set_member_ping_answers<S: AsRef<str>>(
        &mut self,
        member: MemberId,
        entries: Option<&[S]>,
    ) -> Result<Option<PingAnswers>, SettingError> {
        let parsed = entries.map(PingAnswers::parse).transpose()?;
        let value = parsed
            .as_ref()
            .map(|p| serde_json::to_string(&p.to_list()).expect("strings serialise"));
        if !crate::roster::set_ping_answers(self.conn(), member, value.as_deref())? {
            return Err(SettingError::NotModelMember);
        }
        Ok(parsed)
    }

    /// The project's ping-answer setting, or `None` when it uses the default.
    pub fn project_ping_answers(
        &self,
        project: &ProjectId,
    ) -> Result<Option<PingAnswers>, rusqlite::Error> {
        let Some(raw) = self
            .store
            .project_setting(project, reaction::PING_ANSWERS_KEY)?
        else {
            return Ok(None);
        };
        Ok(serde_json::from_str::<Vec<String>>(&raw)
            .ok()
            .and_then(|list| PingAnswers::parse(&list).ok()))
    }

    /// Validates and stores the project's ping-answer list (`None` clears it,
    /// back to the default). Junk is rejected whole, naming every bad entry;
    /// nothing is written then. Returns what is now in effect.
    pub fn set_project_ping_answers<S: AsRef<str>>(
        &mut self,
        now: Millis,
        project: &ProjectId,
        entries: Option<&[S]>,
    ) -> Result<PingAnswers, SettingError> {
        let parsed = entries.map(PingAnswers::parse).transpose()?;
        let value = parsed
            .as_ref()
            .map(|p| serde_json::to_string(&p.to_list()).expect("strings serialise"));
        if self.store.project(project)?.is_none() {
            return Err(SettingError::UnknownProject);
        }
        self.store.set_project_setting(
            project,
            reaction::PING_ANSWERS_KEY,
            value.as_deref(),
            now,
        )?;
        Ok(parsed.unwrap_or_default())
    }

    /// The project's built-in + user-added protected path entries (STRM-922).
    pub fn project_protected_paths(
        &self,
        project: &ProjectId,
    ) -> Result<ProtectedPaths, rusqlite::Error> {
        let Some(raw) = self
            .store
            .project_setting(project, protected_paths::SETTING_KEY)?
        else {
            return Ok(ProtectedPaths::default());
        };
        let entries = serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default();
        Ok(ProtectedPaths::parse_custom(&entries).unwrap_or_default())
    }

    /// Validates and stores the project's user-added protected path entries
    /// (`None` clears the custom list; built-ins always remain). Junk is
    /// rejected whole, naming every bad entry; nothing is written then.
    pub fn set_project_protected_paths<S: AsRef<str>>(
        &mut self,
        now: Millis,
        project: &ProjectId,
        entries: Option<&[S]>,
    ) -> Result<ProtectedPaths, SettingError> {
        let parsed = entries.map(ProtectedPaths::parse_custom).transpose()?;
        let value = parsed
            .as_ref()
            .map(|p| serde_json::to_string(p.custom()).expect("strings serialise"));
        if self.store.project(project)?.is_none() {
            return Err(SettingError::UnknownProject);
        }
        self.store.set_project_setting(
            project,
            protected_paths::SETTING_KEY,
            value.as_deref(),
            now,
        )?;
        Ok(parsed.unwrap_or_default())
    }

    // --- Usage display and daily ceilings (STRM-1083) -------------------

    /// The project's per-agent daily token ceilings.
    pub fn usage_ceilings(
        &self,
        project: &ProjectId,
    ) -> Result<BTreeMap<MemberId, UsageCeiling>, rusqlite::Error> {
        let raw = self
            .store
            .project_setting(project, usage::USAGE_CEILING_KEY)?;
        Ok(usage::parse_usage_ceilings(raw.as_deref()))
    }

    fn write_usage_ceilings(
        &mut self,
        now: Millis,
        project: &ProjectId,
        ceilings: &BTreeMap<MemberId, UsageCeiling>,
    ) -> rusqlite::Result<()> {
        let raw = usage::serialize_usage_ceilings(ceilings);
        self.store
            .set_project_setting(project, usage::USAGE_CEILING_KEY, raw.as_deref(), now)
    }

    /// Sets (`Some(tokens)`) or clears (`None`) an agent's daily token ceiling
    /// in the project. Clearing or raising it releases a held agent at once
    /// and pumps its pending work; lowering it takes effect at the next
    /// dispatch (a running turn is never interrupted).
    pub fn set_usage_ceiling(
        &mut self,
        now: Millis,
        project: &ProjectId,
        member: MemberId,
        tokens: Option<u64>,
    ) -> Result<Option<u64>, SettingError> {
        if self.store.project(project)?.is_none() {
            return Err(SettingError::UnknownProject);
        }
        if tokens == Some(0) {
            return Err(SettingError::InvalidUsageCeiling(
                "a ceiling must be at least 1 token".into(),
            ));
        }
        let mut ceilings = self.usage_ceilings(project)?;
        match tokens {
            Some(limit) => {
                ceilings.insert(
                    member,
                    UsageCeiling {
                        tokens: limit,
                        notified_day: None,
                    },
                );
            }
            None => {
                ceilings.remove(&member);
            }
        }
        self.write_usage_ceilings(now, project, &ceilings)?;
        let mut pump_channels: Vec<ChannelId> = self
            .rt
            .iter()
            .filter(|((agent, _), rt)| {
                *agent == member && (rt.ceiling_held.is_some() || rt.ceiling_until.is_some())
            })
            .map(|((_, channel), _)| *channel)
            .collect();
        for ((agent, _), rt) in self.rt.iter_mut() {
            if *agent == member {
                rt.ceiling_until = None;
                rt.ceiling_held = None;
            }
        }
        for channel in self.store.channels_with_pending(member).unwrap_or_default() {
            if !pump_channels.contains(&channel) {
                pump_channels.push(channel);
            }
        }
        for channel in pump_channels {
            self.publish_status(member, channel);
            self.pump(now, member, channel);
        }
        Ok(tokens)
    }

    /// One agent's recorded usage summary for a channel (local rows only; no
    /// provider or network call).
    pub fn usage_summary(
        &self,
        agent: MemberId,
        channel: ChannelId,
        now: Millis,
    ) -> Result<UsageSummary, rusqlite::Error> {
        let Some(project) = self.store.project_for_channel(channel) else {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        };
        let ceilings = self.usage_ceilings(&project)?;
        self.usage_summary_with(
            agent,
            channel,
            now,
            local_day_start_ms(now),
            ceilings.get(&agent).map(|c| c.tokens),
        )
    }

    fn usage_summary_with(
        &self,
        agent: MemberId,
        channel: ChannelId,
        now: Millis,
        day_start: Millis,
        ceiling_tokens: Option<u64>,
    ) -> Result<UsageSummary, rusqlite::Error> {
        let session = self.store.session_usage(agent, channel)?;
        let session_opened_at = self.store.session_opened_at(agent, channel)?;
        let today_calls = self
            .store
            .model_call_usage_since(agent, channel, day_start)?;
        let session_call_tokens = match session_opened_at {
            Some(opened) => self.store.model_call_tokens_since(agent, channel, opened)?,
            None => 0,
        };
        let today_daily = self.store.daily_usage(agent, channel, day_start)?;
        Ok(summarize_usage(
            agent,
            channel,
            &UsageSummaryInputs {
                session: session.as_ref(),
                session_opened_at,
                today_calls: &today_calls,
                session_call_tokens,
                today_daily,
                ceiling_tokens,
                now,
            },
        ))
    }

    /// Every agent's usage summary plus the room totals for a channel today.
    pub fn usage_snapshot(
        &self,
        channel: ChannelId,
        now: Millis,
    ) -> Result<ChannelUsageSnapshot, rusqlite::Error> {
        let Some(project) = self.store.project_for_channel(channel) else {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        };
        let ceilings = self.usage_ceilings(&project)?;
        let day_start = local_day_start_ms(now);
        let mut agents = Vec::new();
        let mut session_tokens = 0u64;
        let mut any_session_tokens = false;
        let mut session_cost = 0.0f64;
        let mut any_session_cost = false;
        let mut today_tokens = 0u64;
        let mut today_cost = 0.0f64;
        let mut any_today_cost = false;
        let mut currency: Option<Arc<str>> = None;
        let mut trend = 0.0f64;
        let mut any_trend = false;
        let mut active_agents_today = 0u64;
        for member in self.store.members_of(channel)? {
            if member.kind != MemberKind::Agent {
                continue;
            }
            let summary = self.usage_summary_with(
                member.id,
                channel,
                now,
                day_start,
                ceilings.get(&member.id).map(|c| c.tokens),
            )?;
            today_tokens = today_tokens.saturating_add(summary.today_tokens);
            if let Some(tokens) = summary.session_tokens {
                session_tokens = session_tokens.saturating_add(tokens);
                any_session_tokens = true;
            }
            if let Some(cost) = &summary.session_cost {
                session_cost += cost.amount;
                any_session_cost = true;
                currency.get_or_insert_with(|| cost.currency.clone());
            }
            if let Some(cost) = summary.today_cost {
                today_cost += cost;
                any_today_cost = true;
            }
            if let Some(c) = &summary.cost_currency {
                currency.get_or_insert_with(|| c.clone());
            }
            if let Some(t) = summary.trend_tokens_per_hour {
                trend += t;
                any_trend = true;
            }
            if summary.today_tokens > 0 {
                active_agents_today += 1;
            }
            agents.push(summary);
        }
        Ok(ChannelUsageSnapshot {
            agents,
            room: RoomUsageSummary {
                channel,
                session_tokens: any_session_tokens.then_some(session_tokens),
                session_cost: any_session_cost.then_some(session_cost),
                today_tokens,
                today_cost: any_today_cost.then_some(today_cost),
                cost_currency: currency,
                active_agents_today,
                trend_tokens_per_hour: any_trend.then_some(trend),
            },
        })
    }

    /// True when `agent`'s daily ceiling for `channel`'s project is reached.
    /// Records the hold and presence, and posts one room notice per local day
    /// the first time it is hit. The caller must not dispatch while true.
    fn ceiling_holds(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
    ) -> Result<bool, rusqlite::Error> {
        let Some(project) = self.store.project_for_channel(channel) else {
            return Ok(false);
        };
        let ceilings = self.usage_ceilings(&project)?;
        let Some(ceiling) = ceilings.get(&agent).cloned() else {
            self.clear_ceiling_hold(agent, channel);
            return Ok(false);
        };
        let day_start = local_day_start_ms(now);
        let today = self.store.project_today_usage(&project, day_start)?;
        let used = today.get(&agent).map(TodayTotals::tokens).unwrap_or(0);
        if used < ceiling.tokens {
            self.clear_ceiling_hold(agent, channel);
            return Ok(false);
        }
        let until = next_local_day_start_ms(now);
        let presence: Arc<str> = Arc::from(format!(
            "daily usage ceiling reached ({}/{})",
            usage::format_tokens_compact(used),
            usage::format_tokens_compact(ceiling.tokens)
        ));
        {
            let rt = self.rt.entry((agent, channel)).or_default();
            rt.ceiling_until = Some(until);
            rt.ceiling_held = Some(presence);
        }
        self.publish_status(agent, channel);
        if ceiling.notified_day != Some(day_start) {
            let mut updated = ceilings;
            if let Some(c) = updated.get_mut(&agent) {
                c.notified_day = Some(day_start);
            }
            self.write_usage_ceilings(now, &project, &updated)?;
            let handle = self
                .store
                .member(agent)
                .ok()
                .flatten()
                .map(|m| m.handle)
                .unwrap_or_else(|| Arc::from("agent"));
            let notice = format!(
                "@{handle} reached today's usage ceiling ({}/{} tokens); its work is held until the ceiling resets tomorrow or is raised.",
                usage::format_tokens_compact(used),
                usage::format_tokens_compact(ceiling.tokens)
            );
            let _ = self.system_note(now, channel, &notice);
        }
        Ok(true)
    }

    fn clear_ceiling_hold(&mut self, agent: MemberId, channel: ChannelId) {
        let had = self.rt.get_mut(&(agent, channel)).is_some_and(|rt| {
            rt.ceiling_held.take().is_some() || rt.ceiling_until.take().is_some()
        });
        if had {
            self.publish_status(agent, channel);
        }
    }

    // --- Agent lifecycle (STRM-686) -------------------------------------

    fn lifecycle_err(e: rusqlite::Error) -> SettingError {
        match e {
            rusqlite::Error::QueryReturnedNoRows => SettingError::UnknownAgent,
            e => e.into(),
        }
    }

    /// Global lifecycle of an agent. Agents with no stored state are Sleeping,
    /// which is how newly added agents start (STRM-670).
    pub fn agent_lifecycle(&self, member: MemberId) -> Result<LifecycleState, SettingError> {
        self.store
            .agent_lifecycle(member)
            .map_err(Self::lifecycle_err)
    }

    /// Set global lifecycle. `forced_sleep` records an explicit user action;
    /// activating always clears it. A preference change does not touch this.
    pub fn set_agent_lifecycle(
        &mut self,
        member: MemberId,
        state: LifecycleState,
        forced_sleep: bool,
    ) -> Result<(), SettingError> {
        self.store
            .set_agent_lifecycle(member, state, forced_sleep)
            .map_err(Self::lifecycle_err)?;
        // Lifecycle is part of the published status now (STRM-1119): a global
        // sleep/wake changes the row in every channel the agent belongs to.
        for channel in self.agent_channels(member) {
            self.publish_status(member, channel);
        }
        Ok(())
    }

    /// Every channel the agent is a member of, across all open projects.
    fn agent_channels(&self, member: MemberId) -> Vec<ChannelId> {
        let mut channels = Vec::new();
        let Ok(projects) = self.store.projects() else {
            return channels;
        };
        for project in projects {
            let Ok(of_agent) = self.store.channels_of(member, &project.id) else {
                continue;
            };
            channels.extend(of_agent.into_iter().map(|c| c.id));
        }
        channels
    }

    /// Whether this agent was put to sleep by an explicit user action.
    pub fn agent_forced_sleep(&self, member: MemberId) -> Result<bool, SettingError> {
        self.store
            .agent_forced_sleep(member)
            .map_err(Self::lifecycle_err)
    }

    /// One agent's participation state in one chat.
    pub fn chat_membership_lifecycle(
        &self,
        chat: ChatId,
        member: MemberId,
    ) -> Result<MembershipState, SettingError> {
        self.store
            .chat_membership_lifecycle(chat, member)
            .map_err(Self::lifecycle_err)
    }

    /// Set one chat membership's state. The chat and agent must already exist;
    /// lifecycle never invents either.
    pub fn set_chat_membership_lifecycle(
        &mut self,
        chat: ChatId,
        member: MemberId,
        state: MembershipState,
        forced_sleep: bool,
    ) -> Result<(), SettingError> {
        self.store
            .set_chat_membership_lifecycle(chat, member, state, forced_sleep)
            .map_err(Self::lifecycle_err)?;
        // A chat-scoped sleep is visible in that chat's row (STRM-1119).
        if let Ok(channels) = self.store.chat_channels(chat) {
            for channel in channels {
                self.publish_status(member, channel);
            }
        }
        Ok(())
    }

    /// Whether this chat membership was explicitly force-slept by the user.
    pub fn chat_membership_forced_sleep(
        &self,
        chat: ChatId,
        member: MemberId,
    ) -> Result<bool, SettingError> {
        self.store
            .chat_membership_forced_sleep(chat, member)
            .map_err(Self::lifecycle_err)
    }

    /// Every chat membership that applies to a wake in this channel. A channel
    /// normally maps to one chat, but fan-out means we must not assume that.
    fn channel_memberships(
        &self,
        member: MemberId,
        channel: ChannelId,
    ) -> Result<Vec<(ChatId, MembershipState)>, SettingError> {
        let Some(project) = self.store.project_for_channel(channel) else {
            return Ok(Vec::new());
        };
        let chats = self
            .store
            .chats_for_channel(&project, channel)
            .map_err(Self::lifecycle_err)?;
        chats
            .into_iter()
            .map(|chat| {
                let state = self
                    .store
                    .chat_membership_lifecycle(chat, member)
                    .map_err(Self::lifecycle_err)?;
                Ok((chat, state))
            })
            .collect()
    }

    /// An explicit ping wakes sleeping memberships, but only those whose chat
    /// targets this channel. Global state is never changed here.
    fn wake_channel_memberships(
        &mut self,
        member: MemberId,
        channel: ChannelId,
    ) -> Result<(), SettingError> {
        for (chat, state) in self.channel_memberships(member, channel)? {
            if state == MembershipState::Sleeping {
                self.set_chat_membership_lifecycle(chat, member, MembershipState::Active, false)?;
            }
        }
        Ok(())
    }

    /// Whether an agent receives normal (non-ping) broadcasts (STRM-657).
    /// An agent with no stored preference (not a roster model member) keeps
    /// the default: broadcasts deliver.
    pub fn wake_preference_allows(&self, member: MemberId) -> Result<bool, SettingError> {
        Ok(self.member_wake_normal_messages(member)?.unwrap_or(true))
    }

    /// Whether a model member receives normal (broadcast) messages. `None` if
    /// not a model member.
    pub fn member_wake_normal_messages(
        &self,
        member: MemberId,
    ) -> Result<Option<bool>, rusqlite::Error> {
        crate::roster::wake_normal_messages(self.conn(), member)
    }

    /// Sets whether a model member receives normal (broadcast) messages.
    /// Err if not a model member.
    pub fn set_member_wake_normal_messages(
        &mut self,
        member: MemberId,
        enabled: bool,
    ) -> Result<(), SettingError> {
        if !crate::roster::set_wake_normal_messages(self.conn(), member, enabled)? {
            return Err(SettingError::NotModelMember);
        }
        Ok(())
    }

    /// Full precedence check for a candidate wake: Unresponsive > global
    /// Sleeping > chat Sleeping, then the wake preference for broadcasts.
    ///
    /// `Unresponsive` is the error mode: it applies when the persisted
    /// lifecycle says so OR when this channel's runtime has recorded a
    /// failure (`rt.red`, or `max_failures` reached). In error mode nothing
    /// is notified; an explicit ping yields
    /// [`DeliveryDecision::RetryUnresponsive`].
    pub fn effective_delivery(
        &self,
        member: MemberId,
        channel: ChannelId,
        reason: WakeReason,
    ) -> Result<DeliveryDecision, SettingError> {
        self.delivery_assessment(member, channel, reason)
            .map(|(decision, _)| decision)
    }

    fn delivery_assessment(
        &self,
        member: MemberId,
        channel: ChannelId,
        reason: WakeReason,
    ) -> Result<(DeliveryDecision, &'static str), SettingError> {
        let mut global = self.agent_lifecycle(member)?;
        if global != LifecycleState::Unresponsive && self.in_error(member, channel) {
            global = LifecycleState::Unresponsive;
        }
        let membership = self
            .channel_memberships(member, channel)?
            .into_iter()
            .find(|(_, state)| *state == MembershipState::Sleeping)
            .map_or(MembershipState::Active, |(_, state)| state);
        let preference = self.wake_preference_allows(member)?;
        let decision = delivery_decision(global, membership, reason, preference);
        let skip_reason = match global {
            LifecycleState::Unresponsive => "unresponsive",
            LifecycleState::Sleeping => "agent_sleeping",
            LifecycleState::Active if membership == MembershipState::Sleeping => "chat_sleeping",
            LifecycleState::Active => "broadcast_disabled",
        };
        Ok((decision, skip_reason))
    }

    /// Whether this agent x channel is in error mode right now: a recorded
    /// runtime failure (harness missing, sign-in, or `max_failures`
    /// consecutive delivery failures). Same test that renders `Glow::Unresponsive`.
    fn in_error(&self, member: MemberId, channel: ChannelId) -> bool {
        match self.rt.get(&(member, channel)) {
            Some(rt) => rt.red.is_some() || rt.failures >= self.policy.max_failures,
            None => false,
        }
    }

    /// Last Stop-and-check-chat instruction for this agent in this chat.
    pub fn context_refresh(&self, member: MemberId, channel: ChannelId) -> Option<&ContextRefresh> {
        self.refresh.get(&(member, channel))
    }

    /// Record what the runtime knew when it issued a context-refresh
    /// instruction. Callers must not present `instruction_delivered` as proof
    /// that the agent read anything.
    pub fn record_context_refresh(
        &mut self,
        member: MemberId,
        channel: ChannelId,
        refresh: ContextRefresh,
    ) {
        self.refresh.insert((member, channel), refresh);
    }

    /// STRM-1103: after a refusal, offer the refused work back to the room.
    /// The notice names the message, who declined and why, and which agents
    /// are eligible (never the refuser). If nobody is eligible, the room is told
    /// instead of going quiet.
    fn offer_refused_work(
        &mut self,
        now: Millis,
        channel: ChannelId,
        target: MessageId,
        refuser: MemberId,
        reason: &str,
    ) {
        let seq = self
            .store
            .message(target)
            .ok()
            .flatten()
            .map(|m| m.seq)
            .unwrap_or(0);
        let refuser_name = self.display_name(refuser);
        let mut eligible: Vec<String> = Vec::new();
        if let Ok(members) = self.store.members_of(channel) {
            for member in members {
                if member.id == refuser {
                    continue;
                }
                if matches!(member.kind, crate::types::MemberKind::Agent) {
                    eligible.push(format!("@{}", member.handle));
                }
            }
        }
        let body = if eligible.is_empty() {
            format!(
                "Work on #{seq} is available (declined by {refuser_name}: {reason}). No eligible agent is available to take it."
            )
        } else {
            format!(
                "Work on #{seq} is available (declined by {refuser_name}: {reason}). Eligible: {}.",
                eligible.join(", ")
            )
        };
        self.note_claim_event(now, channel, body);
    }

    /// A member refuses or dissents from `target`: posts `reason` as a reply
    /// to it (origin `refusal` / `dissent`) and records the stance with who,
    /// what, the model and the runtime. Goes through [`Engine::post`], so
    /// membership, rate limits, mentions, hops and obligations all apply; a
    /// refusal answers the author's reply obligation on `target` as
    /// `refused`. Nobody is asked to overrule it.
    pub fn take_stance(
        &mut self,
        now: Millis,
        req: StanceRequest<'_>,
    ) -> Result<(Posted, bool), PostError> {
        let reason = req.reason.trim();
        if reason.is_empty() {
            return Err(PostError::Empty);
        }
        let posted = self.post(
            now,
            PostRequest {
                author: req.author,
                channel: req.channel,
                body: reason,
                reply_to: Some(req.target),
                origin: req.kind.origin(),
                client_request_id: req.client_request_id,
            },
        )?;
        if posted.deduped
            && (posted.message.origin != req.kind.origin()
                || posted.message.reply_to != Some(req.target))
        {
            return Err(PostError::UnknownMessage);
        }
        let runtime = self
            .rt
            .get(&(req.author, req.channel))
            .and_then(|rt| rt.runtime.clone());
        let model = req
            .model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| Arc::from(m.chars().take(80).collect::<String>()));
        let mut stance = Stance {
            message: posted.message.id,
            channel: req.channel,
            kind: req.kind,
            member: req.author,
            target: req.target,
            reason: Arc::from(reason),
            model,
            runtime,
            claim_id: None,
            created_at: now,
        };
        let mut freed_claim = false;
        if req.kind == StanceKind::Refusal {
            // Declining work you claimed frees that exact claim episode
            // (STRM-340): stance insertion and claim release run in one
            // workspace transaction, recording `claim_id` on the stance.
            // A deduped retry only ever releases that recorded episode
            // (never a newer reclaim, even in the same millisecond).
            let freed = if !posted.deduped {
                let claim_id = self
                    .store
                    .open_claim(req.channel, req.target)?
                    .filter(|open| open.agent == req.author)
                    .map(|open| open.id);
                stance.claim_id = claim_id;
                self.store
                    .record_stance_and_close_claim(&stance, claim_id, now)
                    .map_err(|e| PostError::Store(e.to_string()))?
            } else {
                match self.store.stance(posted.message.id)? {
                    Some(existing) => match existing.claim_id {
                        Some(cid) => {
                            let still_same_episode = self
                                .store
                                .open_claim(req.channel, req.target)?
                                .is_some_and(|open| open.id == cid && open.agent == req.author);
                            if still_same_episode {
                                self.store.close_open_claim_by_id(
                                    req.channel,
                                    cid,
                                    now,
                                    "refused",
                                )?
                            } else {
                                false
                            }
                        }
                        None => false,
                    },
                    None => {
                        // The refusal message exists but its stance
                        // transaction never committed, so there is no
                        // durable record of the episode it saw.
                        // Timestamps cannot distinguish a same-ms
                        // reclaim, so never free a claim on this retry:
                        // leaving a stale claim is recoverable by the
                        // claimant, closing a newer episode is not.
                        self.store
                            .insert_stance(&stance)
                            .map_err(|e| PostError::Store(e.to_string()))?;
                        false
                    }
                }
            };
            freed_claim = freed;
            if freed {
                self.push_claim_event(req.channel, req.target, req.author, false, None);
            }
            if posted.deduped {
                return Ok((posted, freed_claim));
            }
            // STRM-1103: session-scoped approval grants for this agent in this
            // channel stop applying after a refusal.
            let _ = self
                .store
                .delete_agent_session_approval_rules(req.author, req.channel);
            let target_seq = self.store.message(req.target)?.map(|m| m.seq);
            // Agents only (humans have no runtime state or presence).
            if let Some(rt) = self.rt.get_mut(&(req.author, req.channel)) {
                rt.note = Some(Arc::from(match target_seq {
                    Some(seq) => format!("declined #{seq}"),
                    None => "declined a request".to_string(),
                }));
                self.publish_status(req.author, req.channel);
            }
        } else {
            self.store
                .insert_stance(&stance)
                .map_err(|e| PostError::Store(e.to_string()))?;
        }
        if req.kind == StanceKind::Refusal {
            // STRM-1103: the refused work is offered back to the room (even when
            // no claim was held). Deduped retries already returned above.
            self.offer_refused_work(now, req.channel, req.target, req.author, reason);
        }
        Ok((posted, freed_claim))
    }

    pub fn set_agent_status(&mut self, agent: MemberId, channel: ChannelId, text: Option<&str>) {
        let rt = self.rt.entry((agent, channel)).or_default();
        rt.status = text
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| Arc::from(t.chars().take(120).collect::<String>()));
        self.publish_status(agent, channel);
    }

    // --- room-wide stop and disk floor (STRM-1082) ----------------------

    /// Stop or resume the whole room without changing lifecycle states.
    /// Stopping holds dispatch (new work stays queued) and returns the agents
    /// that have a live session or an in-flight turn so the host can
    /// interrupt them.
    pub fn set_room_stopped(&mut self, now: Millis, stopped: bool) -> Vec<MemberId> {
        let _ = now;
        self.room_stopped = stopped;
        let keys: Vec<_> = self.rt.keys().copied().collect();
        for (agent, channel) in &keys {
            self.publish_status(*agent, *channel);
        }
        if stopped {
            let mut agents: Vec<MemberId> = self
                .rt
                .iter()
                .filter_map(|((agent, channel), rt)| {
                    let live = rt.phase == Phase::Open
                        || self
                            .store
                            .in_flight_batch(*agent, *channel)
                            .ok()
                            .flatten()
                            .is_some();
                    live.then_some(*agent)
                })
                .collect();
            agents.sort_unstable();
            agents.dedup();
            agents
        } else {
            Vec::new()
        }
    }

    pub fn room_stopped(&self) -> bool {
        self.room_stopped
    }

    /// Resume the room after a stop and pump every queued (pending) batch.
    pub fn resume_room(&mut self, now: Millis) {
        self.room_stopped = false;
        let mut keys: Vec<(MemberId, ChannelId)> = self.rt.keys().copied().collect();
        if let Ok(pending) = self.store.pending_batches() {
            for pair in pending {
                if !keys.contains(&pair) {
                    keys.push(pair);
                }
            }
        }
        for (agent, channel) in keys {
            self.publish_status(agent, channel);
            self.pump(now, agent, channel);
        }
    }

    /// The host preflight found the disk below the floor: undo the just-made
    /// dispatch (the batch stays pending), record one room notice per channel
    /// episode and retry after `DISK_RETRY_MS`.
    pub fn disk_floor_hold(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        batch: BatchId,
        free_bytes: u64,
        floor_bytes: u64,
    ) -> Result<(), PostError> {
        let _ = self.store.requeue_batch(batch);
        {
            let rt = self.rt.entry((agent, channel)).or_default();
            rt.turn_started = None;
            rt.turn_deadline = None;
            rt.activity = None;
            rt.idle_since = Some(now);
            rt.sent_in_turn.clear();
            rt.disk_held = true;
            rt.disk_retry_at = Some(now.saturating_add(DISK_RETRY_MS));
        }
        if self.disk_notified.insert(channel) {
            let notice = format!(
                "Room paused: disk space is below the safety floor ({} free, floor {}). No new work will start until space frees up.",
                format_bytes(free_bytes),
                format_bytes(floor_bytes)
            );
            log_event(
                LogLevel::Warn,
                agent,
                channel,
                format_args!("disk floor: free={free_bytes} floor={floor_bytes}"),
            );
            let _ = self.system_note(now, channel, &notice);
        }
        self.publish_status(agent, channel);
        Ok(())
    }

    /// A dispatch to `channel` passed the host's disk preflight again: clear
    /// the disk hold/notice for every agent in that channel.
    pub fn disk_floor_cleared(&mut self, now: Millis, channel: ChannelId) {
        let _ = now;
        self.disk_notified.remove(&channel);
        let agents: Vec<MemberId> = self
            .rt
            .iter()
            .filter_map(|((agent, ch), rt)| {
                (*ch == channel && (rt.disk_held || rt.disk_retry_at.is_some())).then_some(*agent)
            })
            .collect();
        for agent in agents {
            if let Some(rt) = self.rt.get_mut(&(agent, channel)) {
                rt.disk_held = false;
                rt.disk_retry_at = None;
            }
            self.publish_status(agent, channel);
        }
    }

    // ---------- delivery ----------

    /// Dispatches the pending batch for agent x channel if nothing is in flight
    /// and the agent is not backing off. One turn at a time; triggers that
    /// arrive meanwhile wait in the (single) pending batch.
    /// Whether lifecycle lets queued work dispatch in this channel: the agent
    /// is globally Active and not sleeping in any chat the channel targets.
    /// Missing rows carry the documented defaults (new agents are Sleeping,
    /// new memberships Active), so this matches `create_triggers` exactly —
    /// a trigger exists only where this would dispatch.
    fn dispatch_allowed_by_lifecycle(
        &self,
        agent: MemberId,
        channel: ChannelId,
    ) -> Result<bool, PostError> {
        if self.store.agent_lifecycle(agent)? != LifecycleState::Active {
            return Ok(false);
        }
        let Some(project) = self.store.project_for_channel(channel) else {
            return Ok(true);
        };
        for chat in self.store.chats_for_channel(&project, channel)? {
            if self.store.chat_membership_lifecycle(chat, agent)? == MembershipState::Sleeping {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn pump(&mut self, now: Millis, agent: MemberId, channel: ChannelId) {
        self.pump_with_reason(now, agent, channel, None);
    }

    fn pump_with_reason(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        reason: Option<&'static str>,
    ) {
        if let Err(e) = self.try_pump(now, agent, channel, reason) {
            let rt = self.rt.entry((agent, channel)).or_default();
            rt.note = Some(Arc::from(format!("internal error: {e}")));
            let mut context = log_ctx(agent, channel);
            if let Ok(Some(batch)) = self.store.in_flight_batch(agent, channel) {
                context = context.turn(batch.id);
            }
            chaos_log::log_with(
                LogLevel::Error,
                LOG,
                "turn dispatch preparation failed kind=internal",
                context,
            );
        }
        self.publish_status(agent, channel);
    }

    fn try_pump(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        reason: Option<&'static str>,
    ) -> Result<(), PostError> {
        if self.room_stopped {
            return Ok(());
        }
        let rt = self.rt.entry((agent, channel)).or_default();
        if rt.hold_dispatch || rt.reorienting {
            return Ok(());
        }
        if rt.red.is_some() || rt.failures >= self.policy.max_failures {
            return Ok(());
        }
        if rt.retry_at.is_some_and(|t| t > now) {
            return Ok(());
        }
        if rt.disk_retry_at.is_some_and(|t| t > now) {
            return Ok(());
        }
        if self.store.in_flight_batch(agent, channel)?.is_some() {
            return Ok(());
        }
        // Lifecycle gates dispatch (STRM-686): work queued before a force
        // sleep must not run while the agent — or this channel's chat
        // membership — is asleep, and a sleeping agent must not open a
        // session for it. Waking re-pumps the queued work (see the
        // `set_*_lifecycle` Core APIs).
        if !self.dispatch_allowed_by_lifecycle(agent, channel)? {
            return Ok(());
        }
        let Some(pending) = self.store.pending_batch(agent, channel)? else {
            return Ok(());
        };
        // STRM-1083: a reached daily ceiling holds queued work until the next
        // local day (or until the ceiling is raised/cleared); the batch stays
        // pending so nothing is lost.
        if self
            .ceiling_holds(now, agent, channel)
            .map_err(|e| PostError::Store(e.to_string()))?
        {
            return Ok(());
        }
        // Everything in it already answered (e.g. by a reply sent mid-turn)?
        let triggers = self
            .store
            .batch_triggers(pending.id)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let needs_delivery = triggers.iter().any(|t| {
            !t.reason.is_direct()
                || self.store.obligation_state(t.id).ok().flatten() == Some(ObligationState::Open)
        });
        if !needs_delivery {
            self.store
                .set_batch_state(
                    pending.id,
                    BatchState::Settled,
                    now,
                    Some("answered before delivery"),
                )
                .map_err(|e| PostError::Store(e.to_string()))?;
            return Ok(());
        }
        let window_to = self
            .store
            .head_seq(channel)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let attempt = self
            .store
            .dispatch_batch(pending.id, window_to)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let answers = self.ping_answers(agent, channel);
        let prompt = notify::compose(&self.store, agent, channel, pending.id, window_to, &answers)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let orientation = notify::orientation(&self.store, agent, channel, &self.policy)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let has_direct = triggers.iter().any(|t| t.reason.is_direct());
        let deadline_ms = self.policy.turn_deadline_ms;
        let rt = self.rt.entry((agent, channel)).or_default();
        rt.retry_at = None;
        rt.sent_in_turn.clear();
        rt.activity = None;
        // A broadcast-only dispatch should not erase an ignored-ping note
        // before it is published; a direct ping gets its own turn outcome.
        if has_direct {
            rt.note = None;
            rt.suppressed = None;
            rt.suppressed_ping_pong_peer = None;
        }
        rt.idle_since = None;
        rt.turn_started = Some(now);
        rt.turn_deadline = Some(now.saturating_add(deadline_ms));
        let mut wakes: Vec<_> = triggers.iter().map(|t| t.reason.as_str()).collect();
        wakes.sort_unstable();
        wakes.dedup();
        let wakes = wakes.join(",");
        // The count is complete; bound the evidence field even for a busy
        // room that has accumulated many triggers behind an in-flight turn.
        let message_ids = triggers
            .iter()
            .take(8)
            .map(|t| t.id.message.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let source = reason.unwrap_or(if attempt > 1 { "retry" } else { "message" });
        let member = self.store.member(agent).ok().flatten();
        let agent_handle = member.as_ref().map_or("-", |m| m.handle.as_ref());
        chaos_log::log_with(
            LogLevel::Info,
            LOG,
            format_args!(
                "turn dispatched agent_handle={agent_handle} source={source} wake_reasons=[{wakes}] attempt={attempt} triggers={} trigger_messages=[{message_ids}] through_seq={window_to}",
                triggers.len()
            ),
            log_ctx(agent, channel).turn(pending.id),
        );
        self.effects.push(Effect::Dispatch(Dispatch {
            agent,
            channel,
            batch: pending.id,
            attempt,
            prompt: Arc::from(prompt),
            orientation: Arc::from(orientation),
        }));
        self.publish_status(agent, channel);
        Ok(())
    }

    /// Recomposes a held dispatch from current state, keeping its batch's
    /// message window: used when dispatches held until the roster is ready
    /// are released, since registration can change the agent's ping answers.
    /// `None` when the batch is no longer dispatched (settled, failed, or
    /// gone), so it must not be delivered.
    pub(crate) fn refresh_dispatch(&self, d: &Dispatch) -> DispatchRefresh {
        let batch = match self.store.batch(d.batch) {
            Ok(Some(batch)) => batch,
            Ok(None) => return DispatchRefresh::Drop,
            // A failed read isn't proof the batch is gone, but it isn't
            // permission to deliver it either: a batch may have settled while
            // held. Keep it held and let the host retry (STRM-850).
            Err(_) => return DispatchRefresh::Retry,
        };
        if batch.state != BatchState::Dispatched || batch.agent != d.agent {
            return DispatchRefresh::Drop;
        }
        // A stop-and-check hold defers dispatch, as in `try_pump`. Its release
        // is an engine command, after which the host rechecks parked work.
        if self
            .rt
            .get(&(d.agent, d.channel))
            .is_some_and(|rt| rt.hold_dispatch)
        {
            return DispatchRefresh::Blocked;
        }
        // The same lifecycle gate as `try_pump`: the agent may have been put
        // to sleep while the dispatch was held.
        match self.dispatch_allowed_by_lifecycle(d.agent, d.channel) {
            Ok(true) => {}
            Ok(false) => return DispatchRefresh::Blocked,
            Err(_) => return DispatchRefresh::Retry,
        }
        let Some(window_to) = batch.window_to else {
            return DispatchRefresh::Dispatch(d.clone());
        };
        let answers = self.ping_answers(d.agent, d.channel);
        let prompt = notify::compose(
            &self.store,
            d.agent,
            d.channel,
            d.batch,
            window_to,
            &answers,
        );
        let orientation = notify::orientation(&self.store, d.agent, d.channel, &self.policy);
        match (prompt, orientation) {
            (Ok(prompt), Ok(orientation)) => DispatchRefresh::Dispatch(Dispatch {
                prompt: Arc::from(prompt),
                orientation: Arc::from(orientation),
                ..d.clone()
            }),
            _ => DispatchRefresh::Dispatch(d.clone()),
        }
    }

    /// The host opened a session.
    pub fn session_opened(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        info: &SessionInfo,
    ) {
        let _ = self
            .store
            .record_session(agent, channel, &info.protocol, &info.native_ref, now);
        log_event(
            LogLevel::Debug,
            agent,
            channel,
            format_args!("session opened protocol={:?}", info.protocol),
        );
        let rt = self.rt.entry((agent, channel)).or_default();
        rt.phase = Phase::Open;
        rt.compacted = false;
        rt.reorient_pending = false;
        rt.reorienting = false;
        rt.last_compact_at = None;
        rt.idle_since = Some(now);
        rt.runtime = info.agent_name.clone();
        if let Some(note) = &info.model_note {
            rt.note = Some(note.clone());
        }
        if !info.models.is_empty()
            && let Ok(Some(mm)) = crate::roster::model_member(self.conn(), agent)
        {
            let saved = self
                .store
                .tx(|c| crate::roster::set_harness_models(c, &mm.harness, &info.models, now));
            if saved.is_ok() {
                self.effects.push(Effect::Event(Box::new(CoreEvent::Models {
                    harness: mm.harness.clone(),
                    models: info.models.clone(),
                })));
            }
        }
        let reported = info.model.as_deref().filter(|s| !s.trim().is_empty());
        let fell_back = info.fell_back_to_default();
        if reported.is_some() || fell_back {
            let _ = self
                .store
                .tx(|c| crate::roster::set_session_model(c, agent, reported, fell_back));
        }
        self.publish_status(agent, channel);
    }

    /// Takes `member` off `project`'s roster and out of its channels (see
    /// `roster::leave_project`). Returns the channels it left; the host
    /// closes any session it had there.
    pub fn leave_project(
        &mut self,
        now: Millis,
        project: &ProjectId,
        member: MemberId,
    ) -> rusqlite::Result<Vec<ChannelId>> {
        let (channels, released_claims) = self.store.leave_project(project, member, now)?;
        // The workspace changes are committed: report the releases they
        // actually made before any later cleanup.
        for (channel, message) in released_claims {
            self.push_claim_event(channel, message, member, false, None);
        }
        let _ = crate::roster::roster_remove(self.conn(), project, member);
        for ch in &channels {
            self.rt.remove(&(member, *ch));
        }
        Ok(channels)
    }

    /// The host's session for agent x channel is gone (closed or exited).
    pub fn session_closed(&mut self, agent: MemberId, channel: ChannelId) {
        log_event(LogLevel::Debug, agent, channel, "session closed");
        let rt = self.rt.entry((agent, channel)).or_default();
        rt.phase = Phase::None;
        rt.activity = None;
        rt.status = None;
        rt.idle_since = None;
        rt.turn_started = None;
        rt.turn_deadline = None;
        rt.compacted = false;
        rt.reorient_pending = false;
        rt.reorienting = false;
        rt.last_compact_at = None;
        self.publish_status(agent, channel);
    }

    /// The host removed a session that reported `Exited`: settle any batch
    /// still in flight on it so nothing is left with no consumer (STRM-927).
    /// A zero-backoff retry can be dispatched by the `TurnFailed` that
    /// precedes `Exited`, before the host removes the slot, and its
    /// `DeliverFailed` is then dropped by epoch. A batch still `Dispatched`
    /// was never accepted, so it fails delivery and retries on a fresh
    /// session; a batch `Accepted` without a terminal event fails after
    /// acceptance like any other stopped turn. Call after removing the slot
    /// so a retry opened by the failure does not reuse the exiting session.
    pub fn session_exited(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        error: Option<&str>,
    ) {
        let Ok(Some(batch)) = self.store.in_flight_batch(agent, channel) else {
            return;
        };
        let message = error.unwrap_or("session exited before accepting the batch");
        match batch.state {
            BatchState::Dispatched => self.not_accepted(
                now,
                agent,
                channel,
                batch.id,
                AgentErrorKind::Transport,
                message,
            ),
            BatchState::Accepted => {
                let err = AgentError::new(AgentErrorKind::Transport, message);
                self.failed_after_accept(now, agent, channel, batch.id, &err);
            }
            _ => {}
        }
    }

    /// Holds (or releases) dispatch of queued work for `agent` x `channel`.
    /// Stop-and-check sets this across the interrupt-to-instruction window:
    /// the interrupt's late cancel result settles and pumps on its own, and
    /// must not resume queued work before the instruction reaches the
    /// session. While held, every pump defers, so the caller must release and
    /// pump again or pending work would be stranded.
    pub fn set_dispatch_hold(&mut self, agent: MemberId, channel: ChannelId, hold: bool) {
        self.rt.entry((agent, channel)).or_default().hold_dispatch = hold;
    }

    /// A runtime control cancelled the in-flight turn. Settle *that* batch:
    /// `batch` is the id captured before the interrupt, because a late cancel
    /// result may already have settled it and pumped newer queued work into
    /// flight — settling whatever is in flight now would destroy that work,
    /// marking it Cancelled with Unmet obligations that never re-trigger. A
    /// missing id (nothing was in flight when the interrupt started) settles
    /// nothing. Pending work must still resume after the instruction; under
    /// [`Engine::set_dispatch_hold`] this pump defers until the release.
    pub fn settle_interrupted(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        batch: Option<BatchId>,
    ) {
        let Some(id) = batch else {
            log_event(
                LogLevel::Info,
                agent,
                channel,
                "interrupt requested with no in-flight batch",
            );
            return;
        };
        self.accepted(now, agent, channel, id);
        if let Err(e) = self.settle(now, agent, channel, id, &TurnOutcome::Cancelled, true) {
            self.rt.entry((agent, channel)).or_default().note =
                Some(Arc::from(format!("internal error: {e}")));
        }
        self.pump(now, agent, channel);
    }

    /// The batch could not be handed over (session failed to open, or the
    /// adapter refused the write). Not accepted, so it may be retried.
    pub fn delivery_failed(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        batch: BatchId,
        kind: AgentErrorKind,
        error: &str,
    ) {
        self.not_accepted(now, agent, channel, batch, kind, error);
    }

    pub fn agent_event(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        event: AgentEvent,
    ) {
        // Any event the harness reports is activity: give the in-flight turn
        // another full deadline (STRM-1075).
        let deadline_ms = self.policy.turn_deadline_ms;
        if let Some(rt) = self.rt.get_mut(&(agent, channel))
            && rt.turn_started.is_some()
        {
            rt.turn_deadline = Some(now.saturating_add(deadline_ms));
        }
        match event {
            AgentEvent::Accepted { turn } => self.accepted(now, agent, channel, turn),
            AgentEvent::Activity { label } => {
                self.rt.entry((agent, channel)).or_default().activity = Some(label);
                self.publish_status(agent, channel);
            }
            AgentEvent::ToolActivity { turn, kind } => {
                chaos_log::log_with(
                    LogLevel::Info,
                    LOG,
                    format_args!("tool called kind={}", kind.as_str()),
                    log_ctx(agent, channel).turn(turn),
                );
            }
            AgentEvent::SessionUsage(update) => {
                let prev_used = self
                    .store
                    .session_usage(agent, channel)
                    .ok()
                    .flatten()
                    .and_then(|u| u.used_tokens);
                match self
                    .store
                    .record_session_usage(agent, channel, &update, now)
                {
                    Ok(()) => {
                        if let Ok(Some(usage)) = self.store.session_usage(agent, channel) {
                            let model = usage.model.as_deref().unwrap_or("-");
                            let used = usage
                                .used_tokens
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "-".into());
                            let size = usage
                                .context_size
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "-".into());
                            let cost = usage
                                .cost
                                .as_ref()
                                .map(|c| format!("{} {}", c.amount, c.currency))
                                .unwrap_or_else(|| "-".into());
                            let cumulative = usage
                                .cumulative
                                .as_ref()
                                .map(|c| c.usage.total_tokens.to_string())
                                .unwrap_or_else(|| "-".into());
                            log_event(
                                LogLevel::Info,
                                agent,
                                channel,
                                format_args!(
                                    "usage session model={model} context_used={used} context_size={size} cost={cost} cumulative_tokens={cumulative}"
                                ),
                            );
                            // STRM-1077 fallback: a harness that reports no
                            // compaction event still shows its context window
                            // collapsing to under half its previous fill.
                            if let (Some(prev), Some(next)) = (prev_used, usage.used_tokens)
                                && prev >= 1_000
                                && next.saturating_mul(2) <= prev
                            {
                                self.on_context_compacted(now, agent, channel);
                            }
                        }
                    }
                    Err(e) => log_event(
                        LogLevel::Warn,
                        agent,
                        channel,
                        format_args!("usage session store failed: {e}"),
                    ),
                }
            }
            AgentEvent::ModelCallUsage(call) => {
                match self
                    .store
                    .record_model_call_usage(agent, channel, &call, now)
                {
                    Ok(()) => {
                        let model = call.model.as_deref().unwrap_or("-");
                        let mut ctx = log_ctx(agent, channel);
                        if let Some(turn) = call.turn {
                            ctx = ctx.turn(turn);
                        }
                        chaos_log::log_with(
                            LogLevel::Info,
                            LOG,
                            format_args!(
                                "usage model_call model={model} total_tokens={} input_tokens={:?} output_tokens={:?} thought_tokens={:?} cached_read_tokens={:?} cached_write_tokens={:?}",
                                call.usage.total_tokens,
                                call.usage.input_tokens,
                                call.usage.output_tokens,
                                call.usage.thought_tokens,
                                call.usage.cached_read_tokens,
                                call.usage.cached_write_tokens,
                            ),
                            ctx,
                        );
                    }
                    Err(e) => log_event(
                        LogLevel::Warn,
                        agent,
                        channel,
                        format_args!("usage model call store failed: {e}"),
                    ),
                }
            }
            AgentEvent::ContextCompacted => self.on_context_compacted(now, agent, channel),
            AgentEvent::TurnEnded {
                turn,
                outcome,
                final_text: _,
            } => {
                if turn.0 < 0 {
                    // A synthetic re-orientation turn (STRM-1077) ended.
                    self.reorient_finished(now, agent, channel);
                    return;
                }
                self.accepted(now, agent, channel, turn);
                if let Err(e) = self.settle(now, agent, channel, turn, &outcome, false) {
                    self.rt.entry((agent, channel)).or_default().note =
                        Some(Arc::from(format!("internal error: {e}")));
                }
                self.pump(now, agent, channel);
            }
            AgentEvent::TurnFailed {
                turn,
                accepted: false,
                error,
            } => {
                if turn.0 < 0 {
                    self.reorient_finished(now, agent, channel);
                    return;
                }
                self.not_accepted(now, agent, channel, turn, error.kind, &error.message)
            }
            AgentEvent::TurnFailed {
                turn,
                accepted: true,
                error,
            } => {
                if turn.0 < 0 {
                    self.reorient_finished(now, agent, channel);
                    return;
                }
                self.failed_after_accept(now, agent, channel, turn, &error)
            }
            AgentEvent::Exited { error } => {
                if error.is_some() {
                    log_event(LogLevel::Warn, agent, channel, "agent exited unexpectedly");
                } else {
                    log_event(LogLevel::Info, agent, channel, "agent exited");
                }
                self.session_closed(agent, channel);
                if let Some(e) = error {
                    let rt = self.rt.entry((agent, channel)).or_default();
                    if rt.note.is_none() {
                        rt.note = Some(Arc::from(format!("agent exited: {e}")));
                    }
                    self.publish_status(agent, channel);
                }
            }
        }
    }

    fn accepted(&mut self, now: Millis, agent: MemberId, channel: ChannelId, turn: BatchId) {
        let Ok(Some(b)) = self.store.batch(turn) else {
            return;
        };
        if b.agent != agent || b.channel != channel || b.state != BatchState::Dispatched {
            return;
        }
        let window_to = b.window_to.unwrap_or(0);
        let _ = self
            .store
            .set_batch_state(turn, BatchState::Accepted, now, None);
        let read = self
            .store
            .advance_delivered(agent, channel, window_to, now)
            .unwrap_or(false);
        if read {
            self.publish_receipt(agent, channel);
        }
        let deadline_ms = self.policy.turn_deadline_ms;
        let rt = self.rt.entry((agent, channel)).or_default();
        // Acceptance is activity too: the silence deadline starts from here.
        rt.turn_deadline = Some(now.saturating_add(deadline_ms));
        let dispatch_ms = rt.turn_started.map(|s| now.saturating_sub(s));
        // Delivery succeeded, so stop waiting to retry the batch. The failure
        // count is cleared only when a turn completes: an accepted turn whose
        // model then fails is still a failure (STRM-772).
        rt.retry_at = None;
        self.publish_status(agent, channel);
        chaos_log::log_with(
            LogLevel::Info,
            LOG,
            format!(
                "turn started delivery=accepted through_seq={window_to}{}",
                dispatch_ms
                    .map(|ms| format!(" dispatch_to_accept_ms={ms}"))
                    .unwrap_or_default()
            ),
            log_ctx(agent, channel).turn(turn),
        );
    }

    fn not_accepted(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        turn: BatchId,
        kind: AgentErrorKind,
        error: &str,
    ) {
        let Ok(Some(b)) = self.store.batch(turn) else {
            return;
        };
        if b.state != BatchState::Dispatched {
            return; // accepted turns are never retried
        }
        let _ = self.store.requeue_batch(turn);
        let max = self.policy.max_failures;
        let quota = kind == AgentErrorKind::Quota;
        let presence = quota.then(|| quota_presence(error));
        let quota_note = presence.as_deref().map(|p| {
            let handle = self
                .store
                .member(agent)
                .ok()
                .flatten()
                .map(|m| m.handle)
                .unwrap_or_else(|| Arc::from("agent"));
            quota_notice(&handle, p, error)
        });
        let (failures, dispatch_ms, retry_at, red_reason, note_to_post) = {
            let rt = self.rt.entry((agent, channel)).or_default();
            let dispatch_ms = rt.turn_started.map(|s| now.saturating_sub(s));
            rt.turn_started = None;
            rt.turn_deadline = None;
            if !quota {
                rt.failures += 1;
            }
            let failures = rt.failures;
            let (retry_at, red_reason) = if quota {
                let red = presence
                    .clone()
                    .unwrap_or_else(|| "out of usage".to_string());
                rt.red = Some(Arc::from(red.clone()));
                rt.retry_at = None;
                (None, Some(red))
            } else if kind == AgentErrorKind::Auth {
                let red = format!("needs sign-in: {error}");
                rt.red = Some(Arc::from(red.clone()));
                rt.retry_at = None;
                (None, Some(red))
            } else if kind == AgentErrorKind::Configuration {
                let red = format!("configuration error: {error}; fix it, then mention it to retry");
                rt.red = Some(Arc::from(red.clone()));
                rt.retry_at = None;
                (None, Some(red))
            } else if failures >= max {
                let red = format!(
                    "not responding: {} failed attempts; mention it to try again ({error})",
                    failures
                );
                rt.red = Some(Arc::from(red.clone()));
                rt.retry_at = None;
                (None, Some(red))
            } else {
                let backoff_ms = self.policy.backoff(failures);
                let at = now + backoff_ms;
                rt.retry_at = Some(at);
                rt.note = Some(Arc::from(format!("delivery failed: {error}")));
                (Some(at), None)
            };
            let note_to_post = quota_note.filter(|note| {
                if rt.notified_failure.as_deref() == Some(note.as_str()) {
                    false
                } else {
                    rt.notified_failure = Some(Arc::from(note.clone()));
                    true
                }
            });
            (failures, dispatch_ms, retry_at, red_reason, note_to_post)
        };
        if let Some(note) = note_to_post {
            let _ = self.system_note(now, channel, &note);
        }
        self.publish_status(agent, channel);
        let level = if red_reason.is_some() {
            LogLevel::Error
        } else {
            LogLevel::Warn
        };
        chaos_log::log_with(
            level,
            LOG,
            format!(
                "turn failed phase=delivery kind={:?} error=\"{}\" failures={failures}/{max}{}{}",
                kind,
                error_summary(kind),
                dispatch_ms
                    .map(|ms| format!(" duration_ms={ms}"))
                    .unwrap_or_default(),
                retry_at
                    .map(|t| format!(" retry_at={t}"))
                    .unwrap_or_default(),
            ),
            log_ctx(agent, channel).turn(turn),
        );
    }

    fn failed_after_accept(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        turn: BatchId,
        err: &AgentError,
    ) {
        let error: &str = &err.message;
        let Ok(Some(b)) = self.store.batch(turn) else {
            return;
        };
        if !matches!(b.state, BatchState::Accepted | BatchState::Dispatched) {
            return;
        }
        if let Ok(open) = self.store.open_obligations(turn) {
            for t in open {
                let _ =
                    self.store
                        .resolve_obligation(t, ObligationState::Unmet, None, "turn_failed");
            }
        }
        let _ = self
            .store
            .set_batch_state(turn, BatchState::Failed, now, Some(error));
        let handle = self
            .store
            .member(agent)
            .ok()
            .flatten()
            .map(|m| m.handle)
            .unwrap_or_else(|| Arc::from("agent"));
        let auth = err.kind == AgentErrorKind::Auth;
        let configuration = err.kind == AgentErrorKind::Configuration;
        let quota = err.kind == AgentErrorKind::Quota;
        let quota_state = quota.then(|| quota_presence(error));
        let note = if quota {
            quota_notice(
                &handle,
                quota_state.as_deref().unwrap_or("out of usage"),
                error,
            )
        } else if auth {
            format!("@{handle} needs to be signed in on this machine ({error}).")
        } else if configuration {
            format!(
                "@{handle} has a configuration problem ({error}). Fix it, then mention it again to retry."
            )
        } else {
            format!("@{handle} stopped before finishing ({error}). Mention it again to retry.")
        };
        // One notice per failure episode: repeated identical failures stay in
        // the roster/log, not in chat. A completed turn clears this.
        let notify = {
            let rt = self.rt.entry((agent, channel)).or_default();
            if rt.notified_failure.as_deref() == Some(note.as_str()) {
                false
            } else {
                rt.notified_failure = Some(Arc::from(note.clone()));
                true
            }
        };
        if notify {
            let _ = self.system_note(now, channel, &note);
        }
        let max = self.policy.max_failures;
        let (failures, dispatch_ms, retry_at, red_reason) = {
            let rt = self.rt.entry((agent, channel)).or_default();
            let dispatch_ms = rt.turn_started.map(|s| now.saturating_sub(s));
            rt.turn_started = None;
            rt.turn_deadline = None;
            if !quota {
                rt.failures += 1;
            }
            rt.sent_in_turn.clear();
            let failures = rt.failures;
            let (retry_at, red_reason) = if quota {
                let red = quota_state
                    .clone()
                    .unwrap_or_else(|| "out of usage".to_string());
                rt.red = Some(Arc::from(red.clone()));
                rt.retry_at = None;
                (None, Some(red))
            } else if auth {
                let red = format!("needs sign-in: {error}");
                rt.red = Some(Arc::from(red.clone()));
                (None, Some(red))
            } else if configuration {
                let red = format!("configuration error: {error}; fix it, then mention it to retry");
                rt.red = Some(Arc::from(red.clone()));
                (None, Some(red))
            } else if failures >= max {
                let red = format!("not responding: {} failures ({error})", failures);
                rt.red = Some(Arc::from(red.clone()));
                (None, Some(red))
            } else {
                let backoff_ms = self.policy.backoff(failures);
                let at = now + backoff_ms;
                rt.retry_at = Some(at);
                (Some(at), None)
            };
            (failures, dispatch_ms, retry_at, red_reason)
        };
        self.publish_status(agent, channel);
        let level = if red_reason.is_some() {
            LogLevel::Error
        } else {
            LogLevel::Warn
        };
        chaos_log::log_with(
            level,
            LOG,
            format!(
                "turn failed phase=execution kind={:?} error=\"{}\" failures={failures}/{max}{}{}",
                err.kind,
                error_summary(err.kind),
                dispatch_ms
                    .map(|ms| format!(" duration_ms={ms}"))
                    .unwrap_or_default(),
                retry_at
                    .map(|t| format!(" retry_at={t}"))
                    .unwrap_or_default(),
            ),
            log_ctx(agent, channel).turn(turn),
        );
        self.pump(now, agent, channel);
    }

    /// Handles of the humans whose messages woke this batch.
    pub fn woken_by(&self, batch: BatchId) -> Vec<String> {
        let mut out = Vec::new();
        for t in self.store.batch_triggers(batch).unwrap_or_default() {
            if let Ok(Some(m)) = self.store.message(t.id.message)
                && let Some(a) = m.author
                && let Ok(Some(who)) = self.store.member(a)
                && who.kind == MemberKind::Human
            {
                let h = format!("@{}", who.handle);
                if !out.contains(&h) {
                    out.push(h);
                }
            }
        }
        out
    }

    /// Turn end: resolve every still-open obligation of the batch.
    ///
    /// Final turn text is private. Only explicit chat actions can resolve an
    /// obligation; an unanswered ping is ignored on a completed turn.
    fn settle(
        &mut self,
        now: Millis,
        agent: MemberId,
        channel: ChannelId,
        turn: BatchId,
        outcome: &TurnOutcome,
        interrupted: bool,
    ) -> Result<(), PostError> {
        let Some(b) = self
            .store
            .batch(turn)
            .map_err(|e| PostError::Store(e.to_string()))?
        else {
            return Ok(());
        };
        if b.agent != agent || b.channel != channel || b.state != BatchState::Accepted {
            return Ok(());
        }
        let open = self
            .store
            .open_obligations(turn)
            .map_err(|e| PostError::Store(e.to_string()))?;
        let duration_ms = self
            .rt
            .get(&(agent, channel))
            .and_then(|rt| rt.turn_started.map(|s| now.saturating_sub(s)));
        let _ = std::mem::take(&mut self.rt.entry((agent, channel)).or_default().sent_in_turn);
        let stored_outcome = format!("{outcome:?}");
        if !open.is_empty() {
            let completed = *outcome == TurnOutcome::Completed;
            let answers = self.ping_answers(agent, channel);
            let mut ignored_any = false;
            for t in &open {
                let (state, kind) = if !completed {
                    (ObligationState::Unmet, "no_reply")
                } else {
                    let reacted = self.store.reactions_on(t.message).unwrap_or_default();
                    if reacted.iter().filter(|r| r.member == agent).any(|r| {
                        reaction::HOLDS_OBLIGATION.contains(&&*r.emoji) || answers.answers(&r.emoji)
                    }) {
                        (ObligationState::Satisfied, "react")
                    } else {
                        ignored_any = true;
                        (ObligationState::Ignored, "ignored")
                    }
                };
                self.store
                    .resolve_obligation(*t, state, None, kind)
                    .map_err(|e| PostError::Store(e.to_string()))?;
            }
            let rt = self.rt.entry((agent, channel)).or_default();
            if !completed {
                rt.note = Some(Arc::from("turn ended without a reply"));
            } else if ignored_any {
                rt.note = Some(Arc::from("read, chose not to reply"));
            }
        }
        self.store
            .set_batch_state(turn, BatchState::Settled, now, Some(&stored_outcome))
            .map_err(|e| PostError::Store(e.to_string()))?;
        let rt = self.rt.entry((agent, channel)).or_default();
        rt.activity = None;
        rt.status = None;
        rt.idle_since = Some(now);
        rt.turn_started = None;
        rt.turn_deadline = None;
        if *outcome == TurnOutcome::Completed {
            // A working turn recovered the agent: clear the failure episode so
            // a later new failure is counted and announced again.
            rt.failures = 0;
            rt.retry_at = None;
            rt.red = None;
            rt.notified_failure = None;
        }
        let level = match outcome {
            TurnOutcome::Completed => LogLevel::Info,
            TurnOutcome::Cancelled
            | TurnOutcome::Refused
            | TurnOutcome::MaxTokens
            | TurnOutcome::Other(_) => LogLevel::Warn,
        };
        let outcome = if interrupted {
            "interrupted"
        } else {
            outcome_label(outcome)
        };
        chaos_log::log_with(
            level,
            LOG,
            format!(
                "turn ended outcome={outcome}{}",
                duration_ms
                    .map(|ms| format!(" duration_ms={ms}"))
                    .unwrap_or_default()
            ),
            log_ctx(agent, channel).turn(turn),
        );
        self.start_deferred_reorient(now, agent, channel);
        self.publish_status(agent, channel);
        Ok(())
    }

    // ---------- context compaction (STRM-1077) ----------

    /// The harness compacted `agent`'s context: mark presence, tell the room
    /// once and re-orient the agent from the record. Explicit harness events
    /// and the collapsing-context fallback within a minute count as one.
    fn on_context_compacted(&mut self, now: Millis, agent: MemberId, channel: ChannelId) {
        const COMPACT_COALESCE_MS: Millis = 60_000;
        if let Some(rt) = self.rt.get(&(agent, channel))
            && rt
                .last_compact_at
                .is_some_and(|t| now.saturating_sub(t) < COMPACT_COALESCE_MS)
        {
            return;
        }
        let busy = self
            .store
            .in_flight_batch(agent, channel)
            .ok()
            .flatten()
            .is_some();
        let phase = self.rt.entry((agent, channel)).or_default().phase;
        let deadline_ms = self.policy.turn_deadline_ms;
        let mut reorient_now = false;
        {
            let rt = self.rt.entry((agent, channel)).or_default();
            rt.compacted = true;
            rt.last_compact_at = Some(now);
            if busy {
                // A turn is running: deliver the re-orientation right after
                // it settles, before dispatching anything queued.
                rt.reorient_pending = true;
            } else if phase == Phase::Open {
                if rt.reorienting {
                    rt.reorient_pending = true;
                } else {
                    rt.reorienting = true;
                    rt.reorient_pending = false;
                    // The synthetic turn is bounded by the same turn deadline
                    // as ordinary work, and its activity keeps that deadline
                    // fresh; clearing idle_since keeps the idle-close timer
                    // from closing the session mid-turn (STRM-1075/1077).
                    rt.idle_since = None;
                    rt.turn_started = Some(now);
                    rt.turn_deadline = Some(now.saturating_add(deadline_ms));
                    reorient_now = true;
                }
            } else {
                // No live session: the next fresh session gets a full
                // orientation anyway.
                rt.reorient_pending = false;
            }
        }
        self.publish_status(agent, channel);
        if reorient_now {
            let prompt = self.reorient_prompt(agent, channel);
            self.effects.push(Effect::Reorient {
                agent,
                channel,
                prompt,
            });
        }
        let handle = self
            .store
            .member(agent)
            .ok()
            .flatten()
            .map(|m| m.handle)
            .unwrap_or_else(|| Arc::from("agent"));
        let notice = format!(
            "@{handle}'s context was compacted; it may have lost its thread of the work and is being re-oriented from the room record."
        );
        let _ = self.system_note(now, channel, &notice);
        log_event(LogLevel::Info, agent, channel, "context compacted");
    }

    /// Sends the deferred re-orientation once the in-flight turn is over.
    fn start_deferred_reorient(&mut self, now: Millis, agent: MemberId, channel: ChannelId) {
        let deadline_ms = self.policy.turn_deadline_ms;
        let start = {
            let rt = self.rt.entry((agent, channel)).or_default();
            if !rt.reorient_pending || rt.reorienting || rt.phase != Phase::Open {
                false
            } else {
                rt.reorient_pending = false;
                rt.reorienting = true;
                rt.idle_since = None;
                rt.turn_started = Some(now);
                rt.turn_deadline = Some(now.saturating_add(deadline_ms));
                true
            }
        };
        if !start {
            return;
        }
        let prompt = self.reorient_prompt(agent, channel);
        self.effects.push(Effect::Reorient {
            agent,
            channel,
            prompt,
        });
        self.publish_status(agent, channel);
    }

    /// The synthetic re-orientation turn ended; resume queued work.
    fn reorient_finished(&mut self, now: Millis, agent: MemberId, channel: ChannelId) {
        let was = match self.rt.get_mut(&(agent, channel)) {
            Some(rt) if rt.reorienting => {
                rt.reorienting = false;
                rt.turn_started = None;
                rt.turn_deadline = None;
                rt.activity = None;
                rt.status = None;
                rt.idle_since = Some(now);
                true
            }
            _ => false,
        };
        if was {
            self.publish_status(agent, channel);
        }
        self.pump(now, agent, channel);
    }

    /// The host could not deliver the re-orientation (no live session);
    /// stop holding dispatch so queued work is not stranded.
    pub fn reorient_failed(&mut self, now: Millis, agent: MemberId, channel: ChannelId) {
        if let Some(rt) = self.rt.get_mut(&(agent, channel)) {
            if rt.reorienting {
                rt.turn_started = None;
                rt.turn_deadline = None;
                rt.activity = None;
                rt.status = None;
                rt.idle_since = Some(now);
            }
            rt.reorienting = false;
            rt.reorient_pending = false;
        }
        self.publish_status(agent, channel);
        self.pump(now, agent, channel);
    }

    fn reorient_prompt(&self, agent: MemberId, channel: ChannelId) -> Arc<str> {
        notify::reorientation(&self.store, agent, channel)
            .map(Arc::from)
            .unwrap_or_else(|_| {
                Arc::from(
                    "[chaos-control] context compacted — re-orient from chat_context and chat_read before continuing.",
                )
            })
    }

    // ---------- time ----------

    pub fn next_deadline(&self) -> Option<Millis> {
        let rt_deadline = self
            .rt
            .values()
            .flat_map(|rt| {
                let idle = rt
                    .idle_since
                    .filter(|_| rt.phase == Phase::Open)
                    .map(|t| t + self.policy.idle_close_ms);
                [
                    rt.retry_at,
                    idle,
                    rt.turn_deadline,
                    rt.ceiling_until,
                    rt.disk_retry_at,
                ]
            })
            .flatten()
            .min();
        // STRM-1080: wake for open claims at their activity deadline, and
        // at once (0) when a holder is Unresponsive so the sweep releases it
        // without waiting for the next claim or the TTL.
        let claim_deadline = self.store.all_open_claims().ok().and_then(|claims| {
            claims
                .into_iter()
                .map(|claim| {
                    if self.status(claim.agent, claim.channel).glow == Glow::Unresponsive {
                        0
                    } else {
                        self.claim_last_activity(&claim)
                            .saturating_add(CLAIM_TTL_MS)
                    }
                })
                .min()
        });
        match (rt_deadline, claim_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn tick(&mut self, now: Millis) {
        let keys: Vec<_> = self.rt.keys().copied().collect();
        for (agent, channel) in keys {
            let due_deadline = self.rt[&(agent, channel)]
                .turn_deadline
                .is_some_and(|t| t <= now);
            if due_deadline {
                self.turn_timed_out(now, agent, channel);
            }
            let due_retry = self.rt[&(agent, channel)]
                .retry_at
                .is_some_and(|t| t <= now);
            if due_retry {
                self.rt.get_mut(&(agent, channel)).expect("key").retry_at = None;
                self.pump_with_reason(now, agent, channel, Some("retry"));
            }
            let due_ceiling = self.rt[&(agent, channel)]
                .ceiling_until
                .is_some_and(|t| t <= now);
            if due_ceiling {
                self.clear_ceiling_hold(agent, channel);
                self.pump_with_reason(now, agent, channel, Some("ceiling"));
            }
            let due_disk = self.rt[&(agent, channel)]
                .disk_retry_at
                .is_some_and(|t| t <= now);
            if due_disk {
                self.rt
                    .get_mut(&(agent, channel))
                    .expect("key")
                    .disk_retry_at = None;
                self.pump_with_reason(now, agent, channel, Some("disk"));
            }
            let rt = &self.rt[&(agent, channel)];
            let idle_due = rt.phase == Phase::Open
                && rt
                    .idle_since
                    .is_some_and(|t| t + self.policy.idle_close_ms <= now);
            if idle_due {
                // Busy sessions are not idle; the clock restarts at turn end.
                self.rt.get_mut(&(agent, channel)).expect("key").idle_since = None;
                let busy = self
                    .store
                    .in_flight_batch(agent, channel)
                    .ok()
                    .flatten()
                    .is_some();
                if !busy {
                    self.effects.push(Effect::Close { agent, channel });
                }
            }
        }
        self.sweep_claims(now);
    }

    /// A millisecond timestamp as an HH:MM clock label (UTC), for room
    /// notices such as a claim lapsed at a time (STRM-1080).
    fn clock_hhmm(ms: Millis) -> String {
        let minutes = (ms / 60_000).rem_euclid(24 * 60);
        format!("{:02}:{:02}", minutes / 60, minutes % 60)
    }

    /// A turn reported no harness activity for a whole deadline (STRM-1075):
    /// interrupt it, fail the batch once with a reason, leave its open
    /// obligations `unmet`, make the agent red with a clear presence and post
    /// one room notice. The accepted batch is never retried; an ordinary ping
    /// clears the red state and tries again.
    fn turn_timed_out(&mut self, now: Millis, agent: MemberId, channel: ChannelId) {
        let Ok(Some(batch)) = self.store.in_flight_batch(agent, channel) else {
            // A synthetic re-orientation turn (STRM-1077) has no batch of its
            // own. Stop holding dispatch and interrupt the silent session;
            // its terminal event resumes queued work.
            let reorienting = self
                .rt
                .get(&(agent, channel))
                .is_some_and(|rt| rt.reorienting);
            if reorienting {
                if let Some(rt) = self.rt.get_mut(&(agent, channel)) {
                    rt.reorienting = false;
                    rt.reorient_pending = false;
                    rt.turn_started = None;
                    rt.turn_deadline = None;
                    rt.activity = None;
                    rt.status = None;
                    rt.idle_since = Some(now);
                }
                log_event(LogLevel::Warn, agent, channel, "re-orientation timed out");
                self.publish_status(agent, channel);
                self.effects.push(Effect::Interrupt { agent, channel });
            } else if let Some(rt) = self.rt.get_mut(&(agent, channel)) {
                rt.turn_deadline = None;
            }
            return;
        };
        let label = self.policy.turn_deadline_label();
        let reason = format!("stopped answering after {label}");
        if let Ok(open) = self.store.open_obligations(batch.id) {
            for t in open {
                let _ =
                    self.store
                        .resolve_obligation(t, ObligationState::Unmet, None, "turn_timeout");
            }
        }
        let _ = self
            .store
            .set_batch_state(batch.id, BatchState::Failed, now, Some(&reason));
        let handle = self
            .store
            .member(agent)
            .ok()
            .flatten()
            .map(|m| m.handle)
            .unwrap_or_else(|| Arc::from("agent"));
        let notice = format!(
            "@{handle} {reason}. Its turn was interrupted and failed; mention it again to retry."
        );
        let _ = self.system_note(now, channel, &notice);
        let duration_ms = self
            .rt
            .get(&(agent, channel))
            .and_then(|rt| rt.turn_started.map(|s| now.saturating_sub(s)));
        chaos_log::log_with(
            LogLevel::Warn,
            LOG,
            format!(
                "turn failed phase=deadline kind=Timeout error=\"{reason}\"{}",
                duration_ms
                    .map(|ms| format!(" duration_ms={ms}"))
                    .unwrap_or_default()
            ),
            log_ctx(agent, channel).turn(batch.id),
        );
        if let Some(rt) = self.rt.get_mut(&(agent, channel)) {
            rt.turn_started = None;
            rt.turn_deadline = None;
            rt.activity = None;
            rt.status = None;
            rt.sent_in_turn.clear();
            rt.idle_since = Some(now);
            rt.retry_at = None;
            rt.note = None;
            rt.red = Some(Arc::from(reason));
        }
        self.publish_status(agent, channel);
        self.effects.push(Effect::Interrupt { agent, channel });
    }

    // ---------- reads for tools ----------

    /// Moves `member`'s read receipt in `channel` forward to `seq` (clamped to
    /// the channel head; never backwards). Agents read forward with
    /// `chat_read`; humans when the app shows them the channel.
    pub fn advance_read(&mut self, now: Millis, member: MemberId, channel: ChannelId, seq: Seq) {
        let head = self.store.head_seq(channel).unwrap_or(0);
        let seq = seq.min(head);
        if seq == 0 {
            return;
        }
        let moved = self
            .store
            .tx(|c| store::advance_read(c, member, channel, seq, now));
        if moved.unwrap_or(false) {
            self.publish_receipt(member, channel);
        }
    }

    /// Read receipts in `channel` (see [`Receipt`]).
    pub fn receipts(&self, channel: ChannelId) -> rusqlite::Result<Vec<Receipt>> {
        self.store.receipts(channel)
    }

    fn publish_receipt(&mut self, member: MemberId, channel: ChannelId) {
        let Ok(cursor) = self.store.cursor(member, channel) else {
            return;
        };
        if let Some(read_at) = cursor.read_at {
            self.effects
                .push(Effect::Event(Box::new(CoreEvent::Read(Receipt {
                    member,
                    channel,
                    read_through: cursor.read_through,
                    read_at,
                }))));
        }
    }
}

/// Normalises a declared claim path for overlap comparison: slashes, no
/// leading `./`, no repeated or trailing `/`.
fn normalize_declared_path(raw: &str) -> String {
    let mut out = raw.trim().replace('\\', "/");
    while let Some(rest) = out.strip_prefix("./") {
        out = rest.to_string();
    }
    while out.contains("//") {
        out = out.replace("//", "/");
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

/// The overlapping path (the shared one, or the ancestor directory) when two
/// declared claim paths overlap (STRM-1079), else `None`.
fn declared_paths_overlap(a: &str, b: &str) -> Option<String> {
    let a = normalize_declared_path(a);
    let b = normalize_declared_path(b);
    if a.is_empty() || b.is_empty() {
        return None;
    }
    if a == b {
        return Some(a);
    }
    let a_prefix = a.strip_prefix(&b).is_some_and(|rest| rest.starts_with('/'));
    let b_prefix = b.strip_prefix(&a).is_some_and(|rest| rest.starts_with('/'));
    if a_prefix {
        return Some(b);
    }
    if b_prefix {
        return Some(a);
    }
    None
}
