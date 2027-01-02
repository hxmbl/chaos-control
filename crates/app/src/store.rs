//! The app's single source of truth for chat state.
//!
//! Views hold an `Entity<ChatStore>` and subscribe to its events instead of
//! sharing data by cloning it around. Each event says exactly what changed, so a
//! view only re-renders (or re-measures list rows) for the part it shows.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use chaos_core::{
    approval::{ApprovalId, ApprovalOutcomeState, ApprovalRequest, card_choices, exact_step},
    approval_rules::ApprovalRule,
    engine::CoreEvent,
    execution_mode::{ExecutionMode, ModeChange, ModeOverride, ModeScope},
    harness::{self, Catalog, HarnessModels, ModelInfo, ModelSource},
    host::{AliasRefusal, DeleteProjectOutcome},
    model_cache::{self, CachedModels, Freshness},
    types as ct,
};
use gpui::{Context, EventEmitter, Task};
use model::pane::{REPLY_QUOTE_CHARS, quote_line};
use model::{
    Agent, AgentState, ApprovalChoice, ApprovalQuestion, Author, ChannelLog, CorpusChannel, Id,
    Message, PaneActionKind, PaneContent, ProjectEntry, ProjectQuestion, ProjectQuestionKind,
    ReplyRef, SearchCorpus, Stance, Workspace,
};

use crate::{
    agents::{self, CoreLink, DormantMember, LinkedAgent, OpenProject},
    agents_file, chats,
    claims::{ClaimBoard, ClaimView},
    lifecycle_controls::LifecycleCommand,
    lifecycle_runtime::{self, ControlScope},
    project::{self, Confirm, Question, Target},
    project_context::{ProjectContext, ProjectLifecycle},
    recents,
};

/// How long after a failed probe (signed out, timed out) a harness is left
/// alone before the picker opening asks it again.
const PROBE_RETRY: Duration = Duration::from_secs(5 * 60);

/// Model ids for things that come from core sit above these, clear of the
/// sample data and local echoes.
const CORE_AGENT_BASE: u32 = 100_000;
const CORE_CHANNEL_BASE: u32 = 0x2000_0000;
const CORE_MESSAGE_BASE: u32 = 0x4000_0000;

/// Expands a leading `~` or `~/` to `$HOME` (STRM-950, Assert review).
/// `display_path` produces `~/…` for display, but the path must be a real
/// absolute path before it can be opened.
fn expand_tilde(path: &std::path::Path) -> std::path::PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return std::path::PathBuf::from(home).join(rest);
    }
    if s == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return std::path::PathBuf::from(home);
    }
    path.to_path_buf()
}
/// Shown in the composer where sending is off (see [`SendRoute::Unwired`]).
pub const UNWIRED_NOTE: &str = "Only #main is live for now";

/// Receives events/notifications from store mutations without depending on GPUI
/// in tests for the core event-folding logic.
pub(crate) trait EventSink {
    fn emit(&mut self, event: StoreEvent);
    fn notify(&mut self);
}

fn emit_store_event(cx: &mut Context<'_, ChatStore>, event: StoreEvent) {
    cx.emit(event);
}

fn notify_store(cx: &mut Context<'_, ChatStore>) {
    cx.notify();
}

impl EventSink for Context<'_, ChatStore> {
    fn emit(&mut self, event: StoreEvent) {
        emit_store_event(self, event);
    }

    fn notify(&mut self) {
        notify_store(self);
    }
}

/// A recent approval that did not end in an allow. Kept for the right
/// sidebar's visible "blocked" signal: an outcome is not just bookkeeping.
#[derive(Clone, Debug)]
pub struct ApprovalNotice {
    /// The core request id, so a row can be dismissed individually (STRM-1118).
    pub request_id: Arc<str>,
    pub state: ApprovalOutcomeState,
    pub error: Option<Arc<str>>,
}

impl ApprovalNotice {
    /// Short label for the sidebar row.
    pub fn label(&self) -> &'static str {
        match self.state {
            ApprovalOutcomeState::Allowed => "Allowed",
            ApprovalOutcomeState::Denied => "Blocked: denied",
            ApprovalOutcomeState::Sent => "Blocked: outcome unknown after reply",
            ApprovalOutcomeState::NotSent => "Blocked: no reply sent",
            ApprovalOutcomeState::Failed => "Blocked: request failed",
        }
    }
}

/// A pinned message shown in the conversation strip.
#[derive(Clone, Debug)]
pub struct PinnedMessageRow {
    pub message_id: Id,
    pub preview: Arc<str>,
}

/// How many recent blocked approvals the sidebar keeps.
const MAX_APPROVAL_NOTICES: usize = 8;

/// A failed pin payload fetch retries this many times before giving up until
/// the next pin change (STRM-840).
const MAX_PIN_PAYLOAD_RETRIES: u8 = 3;
/// Delay between pin payload fetch retries.
const PIN_PAYLOAD_RETRY_DELAY: Duration = Duration::from_secs(2);

/// A pending permission request as the right sidebar shows it: what was asked
/// for, which agent asked, and what it affects (project/channel). The full
/// choices stay in the pane; this row exists so a request is hard to miss.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingApprovalRow {
    pub id: Arc<str>,
    pub agent: Arc<str>,
    pub action: Arc<str>,
    pub project: Arc<str>,
    pub channel: Arc<str>,
    pub detail: Arc<str>,
}

/// Turns a provider request into a compact sidebar row without leaking the
/// core's approval types into the view. Falls back through the fields that
/// actually describe the operation when the provider gave no summary.
fn pending_approval_row(
    request: &ApprovalRequest,
    agent: Arc<str>,
    project: Arc<str>,
    channel: Arc<str>,
) -> PendingApprovalRow {
    let detail = request
        .operation
        .summary
        .clone()
        .or_else(|| request.operation.tool_name.clone())
        .or_else(|| {
            request
                .operation
                .arguments
                .as_ref()
                .map(|value| Arc::from(value.to_string()))
        })
        .unwrap_or_default();
    PendingApprovalRow {
        id: request.cc_request_id.as_str().into(),
        agent,
        action: request.operation.action.clone(),
        project,
        channel,
        detail,
    }
}

/// Drops a resolved request from the queue. Returns true when it was the one
/// being shown, so the pane must advance or close.
fn drop_pending_approval(pending: &mut Vec<ApprovalRequest>, id: &ApprovalId) -> bool {
    let displayed = pending
        .first()
        .is_some_and(|request| request.cc_request_id == *id);
    pending.retain(|request| request.cc_request_id != *id);
    displayed
}

/// Where a composer message in the selected channel goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendRoute {
    /// Core's channel: posted to core, shown when core reports it back.
    Core,
    /// Core is attached but this channel isn't wired to it: nothing would
    /// store or deliver the message, so sending is off (no local echo).
    Unwired,
    /// No core (sample data): a local echo.
    Local,
}

/// `core_channel` is the app channel core is wired to, if core is attached.
pub fn send_route(core_channel: Option<Id>, selected: Id) -> SendRoute {
    match core_channel {
        Some(channel) if channel == selected => SendRoute::Core,
        Some(_) => SendRoute::Unwired,
        None => SendRoute::Local,
    }
}

pub enum StoreEvent {
    /// The selected channel changed.
    Selected,
    /// Whole messages were appended to a channel's log at `range`.
    Appended {
        channel: Id,
        range: std::ops::Range<usize>,
    },
    /// A message was inserted into a channel's log at `index`.
    Inserted { channel: Id, index: usize },
    /// Scroll to and highlight a message (from search). Follows `Selected` when
    /// the message is in another channel.
    Reveal { channel: Id, index: usize },
    /// Read receipts moved: these rows of `channel` gained or lost readers
    /// (their heights may change).
    Receipts { channel: Id, rows: Vec<usize> },
    /// Reactions changed on these rows of `channel` (a chip row may appear,
    /// change or go, so their heights may change).
    Reactions { channel: Id, rows: Vec<usize> },
    /// Message pins changed on these rows of `channel` (a pinned row may gain
    /// or lose its header/marker, so its height may change). `rows` is empty
    /// when only the pinned strip changed (every affected pin sits outside
    /// the loaded window).
    Pins { channel: Id, rows: Vec<usize> },
    /// Claim or review state changed on these rows of `channel` (STRM-1021):
    /// a claim panel may appear, change or go, so their heights may change.
    Claims { channel: Id, rows: Vec<usize> },
    /// Sending a human message failed; the composer keeps its draft.
    SendFailed {
        channel: Id,
        #[allow(dead_code)]
        error: Arc<str>,
    },
    /// A permission request arrived and should be shown to the user.
    ApprovalRequested,
    /// The local human was pinged (mentioned by someone else) in `channel`
    /// (STRM-685). The workspace alerts when the app is in the background,
    /// and the conversation pulses `message` (STRM-818).
    Ping { channel: Id, message: Id },
    /// The cross-project chat catalogue changed (STRM-737).
    Chats,
    /// The approval shown in the pane was resolved elsewhere (for example on
    /// disconnect): advance to the next queued request or close the pane.
    ApprovalResolved,
    /// A profile rename was saved, but the new display name couldn't become
    /// an `@` alias (STRM-833). `kept` is the older alias that still reaches
    /// the human, when there was one.
    AliasNotSaved {
        refused: AliasRefusal,
        kept: Option<Arc<str>>,
        handle: Arc<str>,
    },
    /// The directory confirm failed: `open_folder` errored or returned no
    /// open project (STRM-950 New Chat, STRM-947 launch). The workspace
    /// reopens the directory picker with `prefill` in the same mode and
    /// shows a toast with `error`. `launch` marks the launch-time picker
    /// (STRM-947) so a retry keeps "Open project" instead of flipping to
    /// "Create chat".
    NewChatFailed {
        error: Arc<str>,
        prefill: String,
        launch: bool,
    },
    /// A user action failed; show a toast.
    ActionFailed { title: Arc<str>, body: Arc<str> },
    /// A slash command finished; the workspace shows a toast with `message`
    /// (info when `ok`, error otherwise). Settings edits still report under
    /// the Settings field.
    SlashCommandResult { ok: bool, message: Arc<str> },
    /// Request to open a pane with the given content (STRM-952 delete
    /// confirm). The workspace opens the pane host with this content.
    PaneRequested(PaneContent),
}

/// Someone who has read up to a message (Slack/iMessage-style read marks).
#[derive(Clone, Debug)]
pub struct Reader {
    pub author: Author,
    pub name: Arc<str>,
    /// When they got this far, seconds since the Unix epoch.
    pub read_at: u64,
}

/// How far an agent has read in the selected channel, for Agent Status.
#[derive(Clone, Copy, Debug)]
pub struct AgentSeen {
    /// When the agent last moved its read cursor, seconds since the Unix epoch.
    pub read_at: u64,
    /// Messages after that cursor (0 means it has seen the newest one).
    pub behind: usize,
}

pub struct ChatStore {
    workspace: Workspace,
    logs: HashMap<Id, ChannelLog>,
    selected: Id,
    next_message_id: u32,
    /// Authoritative active project context (app/runtime boundary).
    project_context: ProjectContext,
    /// Compatibility mirror of `project_context.generation`.
    project_generation: u64,
    core: Option<Attached>,
    /// Core runtime running with no project opened.
    no_project_core: Option<CoreLink>,
    /// True while a New Chat folder-open request is in flight (STRM-950).
    /// Prevents concurrent confirmations from racing.
    folder_open_inflight: bool,
    /// Recent non-allowed approval outcomes, newest first, for the sidebar.
    approval_notices: Vec<ApprovalNotice>,
    /// Per-chat working-tree baselines, parallel to `logs` (STRM-762).
    baselines: HashMap<Id, ChatBaseline>,
    /// Previous display names of the local human for display-only mention rewrite.
    human_former_names: Vec<Arc<str>>,
    /// Every project with its chats, for the cross-project sidebar (STRM-737).
    chat_catalog: Vec<model::ChatProject>,
    /// Archived projects (STRM-951), shown in the sidebar's Archived section.
    archived_catalog: Vec<model::ChatProject>,
    /// Increments per catalogue request, so a slow answer cannot overwrite a
    /// newer one after a project switch.
    chat_catalog_seq: u64,
    /// Per-channel brand scan cache (STRM-1107): how many leading messages
    /// were scanned and the distinct brands seen. Reset when the log shrinks.
    brand_cache: HashMap<Id, BrandScan>,
    /// Directory holding recents, profile and other app-local state. Kept on
    /// the store so tests can point it at a scratch directory (STRM-999).
    data_dir: PathBuf,
}

/// Cached result of scanning one channel log for agent brands.
#[derive(Clone, Debug, Default)]
struct BrandScan {
    scanned: usize,
    brands: Vec<model::Brand>,
    /// An agent author was not in the workspace yet when scanned; rescan from
    /// the start next time so its brand is picked up once known.
    unresolved: bool,
}

/// One emoji under a message: how many put it there and who.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReactionChip {
    pub emoji: Arc<str>,
    pub count: usize,
    /// The human at this keyboard is one of them (clicking takes it back).
    pub mine: bool,
    /// Who reacted, in the order they did ("You" for the local human).
    pub names: Vec<Arc<str>>,
}

/// How [`ChatStore::switch_to`] opens the project.
enum Switch {
    /// Open this project (writing the folder's file if `true`).
    Open(Target, bool),
    /// Adopt the unclaimed pre-project history as this folder's project.
    Adopt(Target),
}

/// Core behind #main (see `agents.rs`).
struct Attached {
    link: CoreLink,
    /// Generation of the project context this attached state belongs to.
    generation: u64,
    /// The app channel core's main channel shows in.
    channel: Id,
    /// Core message id -> index in that channel's log (dedups history vs events).
    seen: HashMap<ct::MessageId, usize>,
    /// Core seq -> index in that channel's log, for placing read receipts.
    by_seq: BTreeMap<ct::Seq, usize>,
    /// The newest read receipt per member in #main (never the local human).
    receipts: HashMap<ct::MemberId, ct::Receipt>,
    /// Member names for receipts from people who aren't linked agents.
    names: HashMap<ct::MemberId, Arc<str>>,
    /// Reactions per core message in #main, in the order they were added.
    reactions: HashMap<ct::MessageId, Vec<ct::Reaction>>,
    /// Pinned core messages in #main, newest pin first (STRM-840).
    pins: Vec<ct::MessageId>,
    /// Open claims and their reviews in #main (STRM-1021).
    claims: ClaimBoard,
    /// While the claim/review snapshot is being fetched, live claim/review
    /// events are buffered and replayed after the snapshot so a stale await
    /// cannot erase them.
    claims_snapshot_inflight: bool,
    buffered_claim_events: Vec<CoreEvent>,
    /// Cached core messages for pinned ids that fall outside the loaded
    /// history window, so the strip can preview them and a jump can place
    /// them in sequence order without replaying them as live messages.
    pin_cache: HashMap<ct::MessageId, ct::Message>,
    /// While a pin snapshot is being fetched, live pin changes are buffered
    /// and replayed after the snapshot so a stale await cannot erase them.
    pin_snapshot_inflight: bool,
    buffered_pin_changes: Vec<(ct::MessageId, bool)>,
    /// Bounded retry budget for a failed pin payload fetch; a fresh pin or
    /// snapshot resets it.
    pin_payload_retries: u8,
    /// Reaction identities touched by live events: newer than any reactions
    /// snapshot in flight, so hydration must not overwrite that live state.
    /// Keyed by (message, member, emoji).
    reactions_live: HashSet<(ct::MessageId, ct::MemberId, Arc<str>)>,
    /// The newest seq applied to the log from core. Read receipts ack through
    /// this, not through rows inserted for navigation (a pinned-message
    /// jump), which may never have been shown as channel history.
    max_applied_seq: Option<ct::Seq>,
    /// Latest per-agent status by core channel, for authoritative working state.
    agent_statuses: HashMap<(ct::MemberId, ct::ChannelId), chaos_core::engine::AgentStatus>,
    /// When the app last heard from the harness about (member, channel): the
    /// arrival time of the newest status event, whether or not its note was a
    /// repeat. A working turn with no event since is quiet for that long
    /// (STRM-1120).
    agent_activity_at: HashMap<(ct::MemberId, ct::ChannelId), Instant>,
    /// Bumped when a member is removed or re-added (STRM-802). A status
    /// observation is only current while its member's version is unchanged:
    /// core sends no clearing status on removal, so an in-flight snapshot
    /// captured before removal must not be applied after a re-add.
    member_versions: HashMap<ct::MemberId, u64>,
    /// An unanswered project-identity question (see `project::decide`).
    confirm: Option<Confirm>,
    /// Permission requests waiting for a user decision.
    pending_approvals: Vec<ApprovalRequest>,
    /// Each usable harness's models: its cached list (`model_cache`), else
    /// its preset list until it reports its own.
    models: HashMap<&'static str, HarnessModels>,
    /// Harnesses being asked for their models right now (in the background,
    /// on core's runtime; never while the user waits).
    discovering: HashSet<&'static str>,
    /// Harnesses whose cached list is missing, stale or from another
    /// version: probed in the background.
    stale: HashSet<&'static str>,
    /// When a harness's last probe failed, so a signed-out harness isn't
    /// started again every time the picker opens.
    failed_at: HashMap<&'static str, Instant>,
    /// Members (harness, model) whose add is in flight: saving to
    /// agents.json, enrolling in core, or rolling the file back. A second
    /// add of the same member waits until this one has fully settled, so a
    /// late rollback can't delete a retry's entry.
    adding: HashSet<(Arc<str>, Option<Arc<str>>)>,
    /// Every agent member core knows, current or removed: their messages
    /// read as an agent's ("Previous agent" once they're gone).
    agent_ids: HashSet<ct::MemberId>,
    /// Every `@token` (handle or nickname) of an agent that was in the open
    /// project and has been removed from it, so a mention of one reads as
    /// `@previous-agent` (STRM-561). An agent that was never in this project
    /// isn't in it: its mention stays as typed and reaches nobody.
    former_tokens: Vec<(ct::MemberId, Arc<str>)>,
    /// Previous display names of the local human, so old @name mentions
    /// render as the current name (display-only, STRM-561).
    human_former_names: Vec<Arc<str>>,
    /// The project's `ping_answer_reactions` as core stores it (`None`: the
    /// default), and the last error from saving it.
    ping_answers: Option<Vec<String>>,
    ping_answers_error: Option<Arc<str>>,
    /// Roster model members' own `ping_answer_reactions` (only those that
    /// have one), and the last error from saving one.
    member_ping_answers: HashMap<ct::MemberId, Vec<String>>,
    member_ping_answers_error: Option<Arc<str>>,
    /// The project's visible protected-path list (built-ins + user entries;
    /// STRM-922), and the last error from adding an entry.
    protected_paths: Option<chaos_core::protected_paths::ProtectedPathsView>,
    protected_paths_error: Option<Arc<str>>,
    /// CC-owned approval rules (STRM-925) for Settings, and the last error
    /// from adding or removing one.
    approval_rules: Option<Vec<ApprovalRule>>,
    approval_rules_error: Option<Arc<str>>,
    /// Execution-mode overrides and the audited change log (STRM-920 slice 1),
    /// and the last error from changing a mode.
    mode_overrides: Option<Vec<ModeOverride>>,
    mode_changes: Option<Vec<ModeChange>>,
    mode_error: Option<Arc<str>>,
    /// Each linked agent's nicknames (STRM-560; only those that have any),
    /// and the last error from changing one.
    nicknames: HashMap<ct::MemberId, Vec<Arc<str>>>,
    nicknames_error: Option<Arc<str>>,
    /// Live #main messages that arrived after a project switch, held until
    /// that project's history is applied so they land after it (`None`: not
    /// holding).
    held_live: Option<Vec<ct::Message>>,
    _events: Task<()>,
}

impl Attached {
    /// Forget every cached status for `member` and invalidate observations
    /// taken under the previous version (STRM-802). Core does not publish a
    /// clearing status when a member is removed, so neither a retained cache
    /// nor an in-flight snapshot from before the removal may survive a re-add.
    fn invalidate_member(&mut self, member: ct::MemberId) {
        *self.member_versions.entry(member).or_insert(0) += 1;
        self.agent_statuses.retain(|(m, _), _| *m != member);
        self.agent_activity_at.retain(|(m, _), _| *m != member);
    }
}

/// The Settings pane's view of which reactions answer a ping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PingAnswersSetting {
    /// What is in effect: `["*"]` or emoji.
    pub list: Vec<String>,
    /// The built-in default (✅ 👍), not a project setting.
    pub is_default: bool,
    /// Why the last save was refused, if it was.
    pub error: Option<Arc<str>>,
}

/// What the Settings pane's emoji-list field asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PingAnswersInput {
    /// Blank: nothing to do.
    Nothing,
    /// `default`: clear the project setting.
    Reset,
    /// Emoji, :shortcodes: or `*`, split on spaces and commas (core
    /// validates them).
    Entries(Vec<String>),
}

pub fn parse_ping_answers_input(text: &str) -> PingAnswersInput {
    let entries: Vec<String> = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|e| !e.is_empty())
        .map(str::to_string)
        .collect();
    match entries.as_slice() {
        [] => PingAnswersInput::Nothing,
        [one] if one.eq_ignore_ascii_case("default") => PingAnswersInput::Reset,
        _ => PingAnswersInput::Entries(entries),
    }
}

/// The Settings pane's view of the project's protected paths (STRM-922).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtectedPathsSetting {
    pub view: chaos_core::protected_paths::ProtectedPathsView,
    pub error: Option<Arc<str>>,
}

/// The Settings pane's view of CC-owned approval rules (STRM-925).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRulesSetting {
    pub rules: Vec<ApprovalRule>,
    pub error: Option<Arc<str>>,
}

/// The Settings pane's view of execution modes (STRM-920 slice 1 / STRM-1010):
/// the stored overrides and the audited change log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeSetting {
    pub overrides: Vec<ModeOverride>,
    pub changes: Vec<ModeChange>,
    pub error: Option<Arc<str>>,
}

/// The Settings pane's view of roster members' own ping-answer lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberPingAnswers {
    /// Each roster model member's handle and its own list (`None`: it
    /// follows the project setting), in roster order.
    pub members: Vec<(Arc<str>, Option<Vec<String>>)>,
    /// Why the last save was refused, if it was.
    pub error: Option<Arc<str>>,
}

/// Splits the member field's `@handle ✅ 👍` (or `@handle default`) into
/// the handle (without `@`, as typed) and the rest. `None` without a
/// leading `@handle`.
pub fn parse_member_ping_answers_input(text: &str) -> Option<(String, PingAnswersInput)> {
    let text = text.trim_start();
    let rest = text.strip_prefix('@')?;
    let end = rest
        .find(|c: char| c.is_whitespace() || c == ',')
        .unwrap_or(rest.len());
    let (handle, rest) = rest.split_at(end);
    if handle.is_empty() {
        return None;
    }
    Some((handle.to_string(), parse_ping_answers_input(rest)))
}

/// The Settings pane's view of agents' nicknames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NicknamesSetting {
    /// Each linked agent's handle and its nicknames, in Agent Status order.
    pub members: Vec<(Arc<str>, Vec<Arc<str>>)>,
    /// Why the last change was refused, if it was.
    pub error: Option<Arc<str>>,
}

/// A project member the composer can @-mention.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionCandidate {
    /// The token inserted after `@`.
    pub handle: Arc<str>,
    pub name: Arc<str>,
    pub nicknames: Vec<Arc<str>>,
}

/// A slash command the composer can suggest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashCommandCandidate {
    /// Command name without the leading `/`.
    pub name: Arc<str>,
    pub description: Arc<str>,
    /// Optional argument hint shown after the command name (e.g. `<path>`).
    pub argument_hint: Option<Arc<str>>,
}

/// A slash command invocation selected in the composer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashCommandInvocation {
    /// Command name without the leading `/`.
    pub name: Arc<str>,
    /// Arguments text after the command token.
    pub arguments: String,
}

/// The composer's built-in slash commands: name, description, argument hint.
/// All of them are human app commands; none is exposed to agents or MCP.
const SLASH_COMMANDS: &[(&str, &str, Option<&str>)] = &[
    (
        "yolo",
        "Set the project execution mode to YOLO (commands and protected paths still ask)",
        None,
    ),
    (
        "accept-edits",
        "Set the project execution mode to accept-edits",
        None,
    ),
    (
        "ask-all",
        "Set the project execution mode to ask-all (default)",
        None,
    ),
    (
        "mode",
        "Show or set the project execution mode",
        Some("<ask-all|accept-edits|yolo|default>"),
    ),
    ("help", "List the available slash commands", None),
];

/// Parses a leading `/command args` line into an invocation. Returns `None`
/// when the text does not start with a non-empty slash token; callers decide
/// whether an unknown command is still text to post.
pub fn parse_slash_command(text: &str) -> Option<SlashCommandInvocation> {
    let rest = text.trim_start().strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() {
        return None;
    }
    Some(SlashCommandInvocation {
        name: Arc::from(name.to_ascii_lowercase()),
        arguments: rest[end..].trim().to_string(),
    })
}

/// Builds the `/help` body from the composer's candidate list.
fn slash_command_help(candidates: &[SlashCommandCandidate]) -> String {
    candidates
        .iter()
        .map(|candidate| match &candidate.argument_hint {
            Some(hint) => format!("/{} {hint} — {}", candidate.name, candidate.description),
            None => format!("/{} — {}", candidate.name, candidate.description),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One change from the Settings nickname field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NicknameEdit {
    Add(String),
    Remove(String),
}

/// Splits the nickname field's `@handle cody -cx` into the handle (without
/// `@`, as typed) and its edits: a plain word adds a nickname, `-word`
/// removes one (a leading `@` on either is dropped; core validates). `None`
/// without a leading `@handle`.
pub fn parse_nickname_input(text: &str) -> Option<(String, Vec<NicknameEdit>)> {
    let text = text.trim_start();
    let rest = text.strip_prefix('@')?;
    let end = rest
        .find(|c: char| c.is_whitespace() || c == ',')
        .unwrap_or(rest.len());
    let (handle, rest) = rest.split_at(end);
    if handle.is_empty() {
        return None;
    }
    let edits = rest
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|e| !e.is_empty())
        .filter_map(|e| match e.strip_prefix('-') {
            Some(n) => {
                let n = n.strip_prefix('@').unwrap_or(n);
                (!n.is_empty()).then(|| NicknameEdit::Remove(n.to_string()))
            }
            None => {
                let n = e.strip_prefix('@').unwrap_or(e);
                (!n.is_empty()).then(|| NicknameEdit::Add(n.to_string()))
            }
        })
        .collect();
    Some((handle.to_string(), edits))
}

/// One harness in the model picker's filter row.
#[derive(Clone, Debug)]
pub struct HarnessChip {
    pub id: &'static str,
    pub name: &'static str,
    pub brand: model::Brand,
    /// Asking the harness for its models right now.
    pub checking: bool,
    /// Its list is the preset guess, not the harness's own answer.
    pub preset_only: bool,
    /// Why its own list is missing ("signed out"), if a discovery failed.
    pub note: Option<Arc<str>>,
}

impl EventEmitter<StoreEvent> for ChatStore {}

/// One file in the open project's working tree, as shown in the right
/// sidebar's Changes section (STRM-762). `stat` is git's own short
/// summary, e.g. `3 ++-`, or a status word for an untracked file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub stat: String,
}

/// The working-tree snapshot a chat started from. Core has no session-open
/// event, so a chat's first view is the honest boundary (STRM-762).
#[derive(Clone, Debug)]
struct ChatBaseline {
    generation: u64,
    root: String,
    files: Vec<ChangedFile>,
}

/// Turn the file rows of `git diff --stat` into sidebar rows. The trailing
/// `N files changed, …` line has no ` | ` separator, so it falls out.
fn parse_diff_stat(text: &str) -> Vec<ChangedFile> {
    text.lines()
        .filter_map(|line| {
            let (path, stat) = line.split_once(" | ")?;
            let path = path.trim();
            (!path.is_empty()).then(|| ChangedFile {
                path: path.to_string(),
                stat: stat.trim().to_string(),
            })
        })
        .collect()
}

impl ChatStore {
    /// Current active project-context generation. Async results must match this
    /// generation before being applied to avoid stale cross-project writes.
    #[allow(dead_code)]
    pub fn project_generation(&self) -> u64 {
        self.project_context.generation
    }

    /// Authoritative active project context.
    #[allow(dead_code)]
    pub fn project_context(&self) -> &ProjectContext {
        &self.project_context
    }

    fn bump_project_generation(&mut self) -> u64 {
        let generation = self.project_context.bump();
        self.project_generation = generation;
        generation
    }

    fn is_current_generation(&self, generation: u64) -> bool {
        self.project_context.is_current(generation)
    }

    /// The open project's working-tree changes as a pane (STRM-628). Read from git
    /// on demand so what shows is the working tree right now, not a snapshot
    /// captured when an agent's message arrived.
    pub fn diff_pane(&self) -> PaneContent {
        let title = Arc::from("Working tree diff");
        let Some(root) = self.project_context.location.path.as_deref() else {
            return PaneContent::Diff {
                title,
                text: Arc::from("No project folder is open."),
            };
        };
        let run = |args: &[&str]| -> String {
            std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                .unwrap_or_default()
        };
        // `HEAD` includes staged changes too; on a repo with no commit yet the
        // plain form still shows the working tree against the index.
        let stat = {
            let s = run(&["diff", "HEAD", "--stat"]);
            if s.is_empty() {
                run(&["diff", "--stat"])
            } else {
                s
            }
        };
        let patch = {
            let p = run(&["diff", "HEAD", "--unified=3"]);
            if p.is_empty() {
                run(&["diff", "--unified=3"])
            } else {
                p
            }
        };
        let text = if stat.is_empty() && patch.is_empty() {
            "No working-tree changes in this project.".to_string()
        } else {
            let combined = format!("{stat}\n{patch}");
            const LIMIT: usize = 20_000;
            if combined.chars().count() > LIMIT {
                let cut: String = combined.chars().take(LIMIT).collect();
                format!("{cut}\n\n… diff truncated …")
            } else {
                combined
            }
        };
        PaneContent::Diff {
            title,
            text: Arc::from(text),
        }
    }

    /// The open project's changed files, for the right sidebar. Like
    /// `diff_pane` this reads git on demand — views call it on construction and
    /// on an explicit refresh, never from `render`. Rename targets are
    /// normalised to the new path and duplicate rows are dropped.
    pub fn changed_files(&self) -> Vec<ChangedFile> {
        let Some(root) = self.project_context.location.path.as_deref() else {
            return Vec::new();
        };
        let run = |args: &[&str]| -> String {
            std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                .unwrap_or_default()
        };
        let stat = {
            let s = run(&["diff", "HEAD", "--stat"]);
            if s.is_empty() {
                run(&["diff", "--stat"])
            } else {
                s
            }
        };
        let mut files = parse_diff_stat(&stat);
        // `--stat` does not include untracked files, but they are changes the
        // user still wants to see and open a diff for.
        for line in run(&["status", "--porcelain=v1", "--untracked-files=normal"]).lines() {
            let status = line.get(..2).unwrap_or("");
            let path = line.get(3..).unwrap_or("").trim();
            let path = path.split(" -> ").last().unwrap_or(path);
            if path.is_empty() || files.iter().any(|f| f.path == path) {
                continue;
            }
            let label = match status.trim() {
                "??" => "untracked",
                "A" | "AM" => "added",
                "D" | "DM" => "deleted",
                "M" | "MM" => "modified",
                "R" | "RM" => "renamed",
                _ => "changed",
            };
            files.push(ChangedFile {
                path: path.to_string(),
                stat: label.to_string(),
            });
        }
        files
    }

    /// Capture a chat's working-tree baseline on first view (or after a project
    /// switch). Refreshing never overwrites it: the baseline is what makes a
    /// change "this chat's work" rather than an old project change.
    pub fn ensure_baseline(&mut self, channel: Id) {
        let Some(root) = self.project_context.location.path.clone() else {
            return;
        };
        let generation = self.project_context.generation;
        let stale = self
            .baselines
            .get(&channel)
            .is_some_and(|b| b.generation != generation || b.root != root);
        if self.baselines.contains_key(&channel) && !stale {
            return;
        }
        let files = self.changed_files();
        self.baselines.insert(
            channel,
            ChatBaseline {
                generation,
                root,
                files,
            },
        );
    }

    /// Working-tree changes made since `channel`'s baseline. A file counts as
    /// new when its path is new or its git summary changed (more edits).
    pub fn changed_files_for(&self, channel: Id) -> Vec<ChangedFile> {
        let Some(baseline) = self.baselines.get(&channel) else {
            return Vec::new();
        };
        if baseline.generation != self.project_context.generation
            || Some(&baseline.root) != self.project_context.location.path.as_ref()
        {
            return Vec::new();
        }
        self.changed_files()
            .into_iter()
            .filter(|f| {
                baseline
                    .files
                    .iter()
                    .all(|b| b.path != f.path || b.stat != f.stat)
            })
            .collect()
    }

    /// Changes already present when this chat was first viewed, so the sidebar's
    /// empty state can point at them instead of silently hiding them.
    pub fn baseline_len(&self, channel: Id) -> usize {
        self.baselines.get(&channel).map_or(0, |b| b.files.len())
    }

    pub fn new(workspace: Workspace) -> Self {
        // Standalone launch has no project channels yet. Keep a sentinel
        // selection until `show_project` installs the real #main channel.
        let selected = workspace
            .channels
            .first()
            .map_or(Id(0), |channel| channel.id);
        let logs = workspace
            .channels
            .iter()
            .map(|c| (c.id, ChannelLog::default()))
            .collect();
        Self {
            workspace,
            logs,
            selected,
            next_message_id: 1_000_000,
            project_context: ProjectContext::new(),
            project_generation: 0,
            core: None,
            no_project_core: None,
            folder_open_inflight: false,
            approval_notices: Vec::new(),
            baselines: HashMap::new(),
            human_former_names: Vec::new(),
            chat_catalog: Vec::new(),
            archived_catalog: Vec::new(),
            chat_catalog_seq: 0,
            brand_cache: HashMap::new(),
            data_dir: agents::data_dir(),
        }
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// Applies a display name from the profile editor. The room names the
    /// human with it immediately, and core renames the human member so agents
    /// see the same name. An empty name falls back to agents.json.
    pub fn set_human_name(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(attached) = self.core.as_ref() else {
            return;
        };
        let name = name.trim();
        let shown: Arc<str> = if name.is_empty() {
            attached.link.human_name_fallback.clone()
        } else {
            Arc::from(name)
        };
        if self.workspace.human_name == shown {
            return;
        }
        self.workspace.human_name = shown.clone();
        cx.notify();
        let (Some(handle), Some(main)) = (
            attached.link.human_handle.clone(),
            attached.link.open.as_ref().map(|open| open.main.id),
        ) else {
            return;
        };
        let core = attached.link.core.clone();
        let shown = shown.to_string();
        cx.spawn(async move |this, cx| {
            match core.human_with_alias(&handle, &shown, main).await {
                // Core keeps the display name as a nickname so `@name`
                // reaches the human; refresh the cache the chat highlights
                // mentions from (STRM-644 follow-up), and say so when the
                // name couldn't become an alias (STRM-833).
                Ok(identity) => {
                    let refused = identity.refused;
                    let kept = identity.alias;
                    let handle = identity.member.handle;
                    this.update(cx, |store, cx| {
                        if let Some(refused) = refused {
                            cx.emit(StoreEvent::AliasNotSaved {
                                refused,
                                kept,
                                handle,
                            });
                        }
                        store.load_nicknames(cx);
                    })
                    .ok();
                }
                Err(error) => crate::debug::log(
                    crate::debug::Level::Error,
                    "profile",
                    format!("could not rename the human member: {error}"),
                ),
            }
        })
        .detach();
    }

    /// Recent approvals that blocked an operation, newest first (STRM-612).
    pub fn approval_notices(&self) -> &[ApprovalNotice] {
        &self.approval_notices
    }

    /// Removes one blocked-approval row from the sidebar (STRM-1118). The
    /// outcome stays recorded in core; this only clears the view. Returns
    /// whether a row was removed.
    pub fn dismiss_approval_notice(&mut self, request_id: &str) -> bool {
        let before = self.approval_notices.len();
        self.approval_notices
            .retain(|notice| notice.request_id.as_ref() != request_id);
        self.approval_notices.len() != before
    }

    /// Clears every blocked-approval row from the sidebar (STRM-1118).
    /// Returns whether there was anything to clear.
    pub fn clear_approval_notices(&mut self) -> bool {
        let had = !self.approval_notices.is_empty();
        self.approval_notices.clear();
        had
    }

    /// Seeds one sidebar notice in tests without an attached core (STRM-1118).
    #[cfg(test)]
    pub(crate) fn push_approval_notice_for_test(
        &mut self,
        request_id: &str,
        state: ApprovalOutcomeState,
        error: Option<&str>,
    ) {
        self.approval_notices.insert(
            0,
            ApprovalNotice {
                request_id: Arc::from(request_id),
                state,
                error: error.map(Arc::from),
            },
        );
    }

    fn approval_source(&self, channel: ct::ChannelId) -> (Arc<str>, Arc<str>) {
        let Some(attached) = &self.core else {
            return (Arc::from("Unknown project"), Arc::from("unknown channel"));
        };
        if let Some(open) = &attached.link.open
            && let Some(ch) = open.channels.iter().find(|c| c.id == channel)
        {
            return (open.project.name.clone(), ch.name.clone());
        }
        (
            Arc::from("Another project"),
            Arc::from(format!("channel {}", channel.0)),
        )
    }

    /// Pending permission requests, oldest first, for the right sidebar's
    /// at-a-glance surface (STRM-757).
    pub fn pending_approval_rows(&self) -> Vec<PendingApprovalRow> {
        let Some(attached) = &self.core else {
            return Vec::new();
        };
        attached
            .pending_approvals
            .iter()
            .map(|request| {
                let agent = attached
                    .link
                    .agents
                    .iter()
                    .find(|agent| agent.member == request.agent)
                    .map_or_else(|| Arc::from("Agent"), |agent| agent.name.clone());
                let (project, channel) = self.approval_source(request.channel);
                pending_approval_row(request, agent, project, channel)
            })
            .collect()
    }

    pub fn selected(&self) -> Id {
        self.selected
    }

    pub fn selected_channel(&self) -> Option<&model::Channel> {
        self.workspace
            .channel(self.selected)
            .or_else(|| self.workspace.channels.first())
    }

    /// Where a message sent in the selected channel would go.
    pub fn send_route(&self) -> SendRoute {
        if self.selected_channel().is_none() {
            return SendRoute::Unwired;
        }
        send_route(self.core.as_ref().map(|a| a.channel), self.selected)
    }

    pub fn log(&self, channel: Id) -> Option<&ChannelLog> {
        self.logs.get(&channel)
    }

    fn restore_last_selected_channel(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let data_dir = &self.data_dir;
        let state = recents::load(data_dir);
        if state.last_active_project_id.as_deref() != Some(project_id) {
            return;
        }
        let Some(name) = state.last_active_channel.as_deref() else {
            return;
        };
        if let Some(id) = self
            .workspace
            .channels
            .iter()
            .find(|c| c.name.as_ref() == name)
            .map(|c| c.id)
            && self.selected != id
        {
            self.selected = id;
            if let Some(c) = self.workspace.channels.iter_mut().find(|c| c.id == id) {
                c.unread = false;
            }
            cx.emit(StoreEvent::Selected);
        }
    }

    fn persist_recents(&self, selected_channel_name: Option<&str>) {
        let Some(attached) = &self.core else { return };
        let Some(open) = &attached.link.open else {
            return;
        };
        let data_dir = &self.data_dir;
        let mut state = recents::load(data_dir);
        let project = &open.project;
        let path = project.root_path.as_deref();
        state.upsert_opened(
            &project.id.to_string(),
            &project.name,
            path,
            selected_channel_name.or_else(|| {
                self.workspace
                    .channel(self.selected)
                    .map(|c| c.name.as_ref())
            }),
        );
        let _ = recents::save(data_dir, &state);
    }

    pub fn select(&mut self, channel: Id, cx: &mut Context<Self>) {
        if self.selected != channel && self.workspace.channel(channel).is_some() {
            self.selected = channel;
            if let Some(c) = self.workspace.channels.iter_mut().find(|c| c.id == channel) {
                c.unread = false;
                c.unread_mentions = false;
            }
            cx.emit(StoreEvent::Selected);
            cx.notify();
            self.mark_main_read(cx);
            self.persist_recents(None);
        }
    }

    /// How many channels hold unread mentions of the local human — the dock
    /// badge count (STRM-685).
    pub fn unread_mention_count(&self) -> usize {
        self.workspace
            .channels
            .iter()
            .filter(|c| c.unread_mentions)
            .count()
    }

    /// Every project with its chats, in sidebar order (the open project first,
    /// then the others by recency). Empty until the first background answer
    /// arrives, or when core is not running.
    pub fn chats(&self) -> &[model::ChatProject] {
        &self.chat_catalog
    }

    /// Archived projects for the sidebar's Archived section (STRM-951).
    pub fn archived_chats(&self) -> &[model::ChatProject] {
        &self.archived_catalog
    }

    /// Reloads the cross-project chat list in the background. Cheap to call:
    /// it only schedules core work and returns; a newer request wins over an
    /// older answer (STRM-737).
    pub fn refresh_chats(&mut self, cx: &mut Context<Self>) {
        let Some(link) = self
            .core
            .as_ref()
            .map(|a| &a.link)
            .or(self.no_project_core.as_ref())
        else {
            return;
        };
        let core = link.core.clone();
        self.chat_catalog_seq = self.chat_catalog_seq.wrapping_add(1);
        let seq = self.chat_catalog_seq;
        cx.spawn(async move |this, cx| {
            let result = async {
                let chats = core.chats().await?;
                let catalog = core.project_catalog().await?;
                Ok::<_, String>((chats, catalog))
            }
            .await;
            if let Ok((chats, catalog)) = result {
                this.update(cx, |store, cx| {
                    if store.chat_catalog_seq == seq {
                        store.apply_chat_catalog(chats, catalog, cx);
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    /// Distinct agent brands in a channel, reusing the previous scan and only
    /// looking at messages that arrived since (STRM-1107). A cached scan is
    /// discarded when the log shrinks (project switch) or an agent author was
    /// not resolvable yet.
    fn channel_brands(&mut self, cid: Id) -> Vec<model::Brand> {
        let Some(log) = self.logs.get(&cid) else {
            return Vec::new();
        };
        let len = log.len();
        let (scanned, mut brands, mut unresolved) = match self.brand_cache.get(&cid) {
            Some(cache) if cache.scanned <= len && !cache.unresolved => {
                (cache.scanned, cache.brands.clone(), false)
            }
            _ => (0, Vec::new(), false),
        };
        for i in scanned..len {
            if let Some(msg) = log.get(i)
                && let model::Author::Agent(id) = msg.author
            {
                match self.workspace.agent(id) {
                    Some(agent) => {
                        if !brands.contains(&agent.brand) {
                            brands.push(agent.brand);
                        }
                    }
                    None => unresolved = true,
                }
            }
        }
        self.brand_cache.insert(
            cid,
            BrandScan {
                scanned: len,
                brands: brands.clone(),
                unresolved,
            },
        );
        brands
    }

    /// Folds workspace chats into sidebar groups. v1 maps one chat to one
    /// channel target; unread marks are only known for the open project.
    fn apply_chat_catalog(
        &mut self,
        chats: Vec<ct::Chat>,
        catalog: Vec<(ct::Project, Vec<ct::Channel>)>,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .core
            .as_ref()
            .and_then(|a| a.link.open.as_ref())
            .map(|o| o.project.id.to_string());
        let recents = recents::load(&self.data_dir);
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let unread: HashMap<Id, bool> = self
            .workspace
            .channels
            .iter()
            .map(|c| (c.id, c.unread))
            .collect();
        let unread_mentions: HashMap<Id, bool> = self
            .workspace
            .channels
            .iter()
            .map(|c| (c.id, c.unread_mentions))
            .collect();
        let mut by_project: HashMap<String, (ct::Project, Vec<ct::Channel>)> = catalog
            .into_iter()
            .map(|(p, c)| (p.id.to_string(), (p, c)))
            .collect();
        let mut sources: Vec<chats::CatalogSource> = Vec::new();
        let mut archived_sources: Vec<chats::CatalogSource> = Vec::new();
        // Build a source per project, but prefer chat entities (v1 1:1).
        let mut project_chats: HashMap<String, Vec<chats::CatalogChat>> = HashMap::new();
        for chat in chats {
            let Some(target) = chat.targets.first() else {
                continue;
            };
            let pid = target.project.to_string();
            let (name, ordinal) = by_project
                .get(&pid)
                .and_then(|(_, chans)| chans.iter().find(|c| c.id == target.channel))
                .map(|c| (c.name.clone(), Some(c.ordinal)))
                .unwrap_or_else(|| (chat.title.clone(), None));
            let cid = channel_id(target.channel);
            let last_moved = self
                .logs
                .get(&cid)
                .and_then(|log| {
                    (0..log.len())
                        .rev()
                        .find_map(|i| log.get(i).map(|m| m.sent_at))
                })
                .or(Some(chat.created_at / 1000));
            let agents = self.channel_brands(cid);
            // Archived grouping is per-room (chat.archived_at), not project-level.
            let is_archived = chat.archived_at.is_some();
            project_chats
                .entry(pid)
                .or_default()
                .push(chats::CatalogChat {
                    channel: cid,
                    name,
                    ordinal,
                    agents,
                    last_moved,
                    archived: is_archived,
                });
        }
        for (pid, (project, _channels)) in by_project.drain() {
            let last_opened = recents
                .projects
                .iter()
                .find(|recent| recent.id == pid)
                .map_or(0, |recent| recent.last_opened);
            let source = chats::CatalogSource {
                id: Arc::from(pid),
                name: project.name.clone(),
                path: project
                    .root_path
                    .as_deref()
                    .map(|root| Arc::from(project::display_path(Path::new(root), home.as_deref()))),
                chats: project_chats
                    .remove(project.id.as_str())
                    .unwrap_or_default(),
                last_opened,
            };
            // Archived projects (STRM-951) leave the main catalog and are
            // shown in the sidebar's Archived section instead.
            if project.archived_at.is_some() {
                archived_sources.push(source);
            } else {
                sources.push(source);
            }
        }
        self.chat_catalog = chats::build(current.as_deref(), sources, &unread, &unread_mentions);
        self.archived_catalog = chats::build(None, archived_sources, &unread, &unread_mentions);
        cx.emit(StoreEvent::Chats);
        cx.notify();
    }

    /// Opens a chat from the cross-project list. In the open project this is a
    /// channel selection; in another project it switches the window to that
    /// project first, without rewriting either folder's `project.toml`
    /// (STRM-737). `None` opens the project's #main.
    pub fn open_chat(&mut self, project_id: Arc<str>, channel: Option<Id>, cx: &mut Context<Self>) {
        let current = self
            .core
            .as_ref()
            .and_then(|a| a.link.open.as_ref())
            .map(|o| o.project.id.to_string());
        if current.as_deref() == Some(project_id.as_ref()) {
            if let Some(channel) = channel {
                self.select(channel, cx);
            }
            return;
        }
        // Without a project open there is no human member to join the target
        // project, so the list is read-only until the app starts in a folder.
        let Some(link) = self.core.as_ref().map(|a| &a.link) else {
            return;
        };
        let Some(id) = ct::ProjectId::parse(&project_id) else {
            return;
        };
        let core = link.core.clone();
        let members: Vec<ct::MemberId> = link
            .human
            .into_iter()
            .chain(link.agents.iter().map(|a| a.member))
            .collect();
        self.project_context.lifecycle = ProjectLifecycle::Switching;
        cx.spawn(async move |this, cx| {
            let opened = agents::view_project(core.clone(), id, members).await;
            match opened {
                Ok(open) => {
                    let _ = this.update(cx, |store, cx| {
                        let (generation, main, project_id) = store.opened(open, cx);
                        if let Some(channel) = channel {
                            store.select(channel, cx);
                        }
                        store.load_project_history(core.clone(), generation, main, project_id, cx);
                    });
                }
                Err(e) => {
                    this.update(cx, |store, cx| {
                        store.project_context.lifecycle = ProjectLifecycle::Open;
                        store.system_note(&format!("Could not open that project: {e}"), cx)
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// A fresh channel name for a new chat: `new-chat`, then `new-chat-2`,
    /// skipping names the project already has (STRM-750).
    fn new_chat_name(taken: &HashSet<String>) -> String {
        let mut n = 1;
        loop {
            let candidate = if n == 1 {
                "new-chat".to_string()
            } else {
                format!("new-chat-{n}")
            };
            if !taken.contains(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Starts a new chat in the open project (STRM-750).
    ///
    /// In v1 one chat is one channel, so this asks core for a new channel and
    /// shows it in the sidebar. Core streams only #main into the app, so a new
    /// chat is read-only for now: the composer's existing unwired note says so.
    /// That is the minimal flow the issue asks for, not a promise of a live
    /// multi-channel session.
    pub fn create_chat(&mut self, cx: &mut Context<Self>) {
        let Some(attached) = self.core.as_ref() else {
            return;
        };
        let Some(open) = attached.link.open.as_ref() else {
            return;
        };
        let project = open.project.id.clone();
        let project_key = project.to_string();
        let taken: HashSet<String> = open.channels.iter().map(|c| c.name.to_string()).collect();
        let generation = attached.generation;
        let core = attached.link.core.clone();

        cx.spawn(async move |this, cx| {
            let name = ChatStore::new_chat_name(&taken);
            let Ok(channel) = core.channel(&project, &name).await else {
                return;
            };
            this.update(cx, |store, cx| {
                if store.add_new_channel(channel, generation, &project_key, cx) {
                    store.refresh_chats(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// The folder to prefill the New Chat directory prompt with (STRM-950):
    /// the open project's root, else the most recently opened project from
    /// recents, else empty (the user must pick).
    /// Whether a standalone launch should show the directory picker
    /// (STRM-947): a core runtime exists but no project is open. Without a
    /// core runtime the picker cannot open folders, so it stays silent.
    pub fn launch_needs_picker(&self) -> bool {
        match (&self.core, &self.no_project_core) {
            (Some(attached), _) => attached.link.open.is_none(),
            (None, Some(_)) => true,
            (None, None) => false,
        }
    }

    pub fn new_chat_prefill(&self) -> String {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        if let Some(attached) = self.core.as_ref()
            && let Some(open) = attached.link.open.as_ref()
        {
            if let Some(root) = open.project.root_path.as_deref() {
                return project::display_path(Path::new(root), home.as_deref());
            }
            return project::display_path(&attached.link.folder, home.as_deref());
        }
        // No project open: prefill the last used folder (STRM-947), falling
        // back to the most recent recents entry.
        let rec = recents::load(&self.data_dir);
        for recent in rec.last_active().into_iter().chain(rec.projects.last()) {
            if let Some(path) = &recent.path
                && !recent.unavailable
            {
                return project::display_path(Path::new(path), home.as_deref());
            }
        }
        String::new()
    }

    /// Creates a chat in the given folder (STRM-950). Called when the user
    /// confirms the directory in the New Chat picker.
    pub fn create_chat_in_folder(&mut self, folder: std::path::PathBuf, cx: &mut Context<Self>) {
        self.open_folder_flow(folder, false, cx);
    }

    /// Opens the given folder as a project without creating a chat
    /// (STRM-947). Called when the user confirms the directory in the
    /// launch-time picker: the project — and with it its agents — start in
    /// the confirmed folder, and the window shows the project's #main.
    pub fn open_folder_at_launch(&mut self, folder: std::path::PathBuf, cx: &mut Context<Self>) {
        self.open_folder_flow(folder, true, cx);
    }

    /// Shared folder-open flow (STRM-950 New Chat, STRM-947 launch). If no
    /// project is open (first-run), this opens the folder as a project and
    /// promotes the no-project core to an attached one. If a project is
    /// already open and the folder differs, it switches to that folder
    /// first. Agents work in the chosen folder's root, never the launch
    /// directory (STRM-949 session_cwd). `launch` selects the goal: open the
    /// project only, instead of also creating a chat in it.
    fn open_folder_flow(
        &mut self,
        folder: std::path::PathBuf,
        launch: bool,
        cx: &mut Context<Self>,
    ) {
        // Guard against concurrent folder-open requests (Assert #5).
        if self.folder_open_inflight {
            return;
        }
        self.folder_open_inflight = true;

        // Expand ~ to $HOME (Assert #1): the prefill uses display_path
        // which produces ~/…, but the path must be a real absolute path.
        let folder = expand_tilde(&folder);

        // Reject non-directory paths (Assert #2).
        if !folder.is_dir() {
            self.folder_open_inflight = false;
            cx.emit(StoreEvent::NewChatFailed {
                error: Arc::from(format!("Not a directory: {}", folder.display())),
                prefill: self.new_chat_prefill(),
                launch,
            });
            cx.notify();
            return;
        }

        // Grab the core link (attached or no-project).
        let link = self
            .core
            .as_ref()
            .map(|a| &a.link)
            .or(self.no_project_core.as_ref());
        let Some(link) = link else {
            // No core runtime available (Assert #3): surface the failure.
            self.folder_open_inflight = false;
            cx.emit(StoreEvent::NewChatFailed {
                error: Arc::from(if launch {
                    "No core runtime available — cannot open a project."
                } else {
                    "No core runtime available — cannot create a chat."
                }),
                prefill: self.new_chat_prefill(),
                launch,
            });
            cx.notify();
            return;
        };
        let core = link.core.clone();
        let harnesses = link.harnesses.clone();
        let agents_path = link.agents_path.clone();
        let data = self.data_dir.clone();
        let was_attached = self.core.is_some();
        let prefill = self.new_chat_prefill();

        cx.spawn(async move |this, cx| {
            // Re-read agents.json (from the link's path) for the
            // human/members/agents config.
            let config = std::fs::read_to_string(agents_path.as_ref())
                .ok()
                .and_then(|t| serde_json::from_str::<agents::AgentsConfig>(&t).ok())
                .unwrap_or_default();
            // The profile name wins over agents.json (STRM-644).
            let profile_name = crate::profile::load(&data).name.trim().to_string();
            let human_name = if profile_name.is_empty() {
                config.human.name.clone()
            } else {
                profile_name
            };
            let human_config = agents::HumanConfig {
                handle: config.human.handle.clone(),
                name: human_name,
            };

            let result = agents::open_folder(
                &core,
                &folder,
                &harnesses,
                &agents_path,
                &human_config,
                &config.members,
                config.agents.clone(),
            )
            .await;

            let (open, confirm, human, agents, dormant) = match result {
                Ok((Some(open), confirm, human, agents, dormant)) => {
                    (open, confirm, human, agents, dormant)
                }
                Ok((None, _, _, _, _)) => {
                    let _ = this.update(cx, |store, cx| {
                        store.folder_open_inflight = false;
                        cx.emit(StoreEvent::NewChatFailed {
                            error: Arc::from("The folder did not produce an open project."),
                            prefill: prefill.clone(),
                            launch,
                        });
                        cx.notify();
                    });
                    return;
                }
                Err(e) => {
                    let error = format!("Could not open the folder: {e}");
                    let _ = this.update(cx, |store, cx| {
                        store.folder_open_inflight = false;
                        cx.emit(StoreEvent::NewChatFailed {
                            error: Arc::from(error),
                            prefill: prefill.clone(),
                            launch,
                        });
                        cx.notify();
                    });
                    return;
                }
            };

            let human_handle: Arc<str> = Arc::from(human_config.handle.as_str());
            let human_name_arc: Arc<str> = Arc::from(human_config.name.as_str());
            let human_name_fallback: Arc<str> = Arc::from(config.human.name.as_str());

            this.update(cx, |store, cx| {
                store.folder_open_inflight = false;

                // If there's an identity question (Assert #4), surface it
                // via the pane and defer chat creation until it's answered.
                if confirm.is_some() {
                    if was_attached {
                        if let Some(attached) = store.core.as_mut() {
                            attached.link.apply_opened_folder(
                                folder.clone(),
                                agents::OpenedFolder {
                                    open: open.clone(),
                                    confirm,
                                    human,
                                    agents,
                                    dormant,
                                    human_handle,
                                    human_name: human_name_arc,
                                    human_name_fallback,
                                },
                            );
                            // pending_identity and answer_identity read
                            // Attached.confirm, not link.confirm — move it
                            // across the way attach_core does (STRM-947
                            // review: the in-place path never surfaced the
                            // pane).
                            attached.confirm = attached.link.confirm.take();
                        }
                    } else if let Some(mut link) = store.no_project_core.take() {
                        // First-run / launch (STRM-947): promote the link so
                        // the identity question resolves against the attached
                        // core — pending_identity and answer_identity read
                        // self.core, and attach_core moves the confirm into
                        // the attached state.
                        link.apply_opened_folder(
                            folder.clone(),
                            agents::OpenedFolder {
                                open: open.clone(),
                                confirm,
                                human,
                                agents,
                                dormant,
                                human_handle,
                                human_name: human_name_arc,
                                human_name_fallback,
                            },
                        );
                        store.attach_core(link, cx);
                    }
                    // Surface the identity question via the pane.
                    if let Some(content) = store.pending_identity() {
                        cx.emit(StoreEvent::PaneRequested(content));
                    }
                    cx.notify();
                    return;
                }

                let opened = agents::OpenedFolder {
                    open,
                    confirm: None,
                    human,
                    agents,
                    dormant,
                    human_handle,
                    human_name: human_name_arc,
                    human_name_fallback,
                };

                if was_attached {
                    // A project was already open: update the link in place,
                    // then switch the UI to the newly opened project (Assert #6:
                    // load history after opening).
                    if let Some(attached) = store.core.as_mut() {
                        attached.link.apply_opened_folder(folder.clone(), opened);
                    }
                    let open_for_switch = store.core.as_ref().and_then(|a| a.link.open.clone());
                    if let Some(open) = open_for_switch {
                        let (generation, main, project_id) = store.opened(open, cx);
                        let core_clone = store.core.as_ref().map(|a| a.link.core.clone());
                        if let Some(core_clone) = core_clone {
                            store
                                .load_project_history(core_clone, generation, main, project_id, cx);
                        }
                        if !launch {
                            store.create_chat(cx);
                        }
                    }
                } else {
                    // First-run: take the no-project link, update it, and
                    // promote it to attached.
                    if let Some(mut link) = store.no_project_core.take() {
                        link.apply_opened_folder(folder.clone(), opened);
                        store.attach_core(link, cx);
                        if !launch {
                            store.create_chat(cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Folds a newly created channel into the open project's views (STRM-750).
    /// Returns false if the project changed while core was working, so a stale
    /// answer cannot leak into a different project.
    fn add_new_channel(
        &mut self,
        channel: ct::Channel,
        generation: u64,
        project_key: &str,
        cx: &mut impl EventSink,
    ) -> bool {
        let Some(attached) = self.core.as_mut() else {
            return false;
        };
        if attached.generation != generation {
            return false;
        }
        let Some(open) = attached.link.open.as_mut() else {
            return false;
        };
        if open.project.id.as_str() != project_key {
            return false;
        }
        open.channels.push(channel.clone());
        open.channels.sort_by_key(|c| c.ordinal);

        let id = channel_id(channel.id);
        self.workspace.channels.push(model::Channel {
            id,
            name: channel.name.clone(),
            ordinal: Some(channel.ordinal),
            linear_issue: None,
            unread: false,
            unread_mentions: false,
            project_wide: false,
        });
        self.workspace.channels.sort_by_key(|c| c.ordinal);
        self.logs.entry(id).or_default();
        self.selected = id;
        cx.emit(StoreEvent::Selected);
        true
    }

    /// Who has read up to (and no further than) the message at `index` of
    /// `channel`, oldest read first. Only core channels have receipts.
    pub fn readers(&self, channel: Id, index: usize) -> Vec<Reader> {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return Vec::new();
        };
        let mut out: Vec<Reader> = attached
            .receipts
            .values()
            .filter(|r| row_at(&attached.by_seq, r.read_through) == Some(index))
            .map(|r| {
                let linked = attached.link.agents.iter().find(|a| a.member == r.member);
                Reader {
                    author: match linked {
                        Some(a) => Author::Agent(agent_id(a.member)),
                        None => Author::Human,
                    },
                    name: linked
                        .map(|a| a.name.clone())
                        .or_else(|| attached.names.get(&r.member).cloned())
                        .unwrap_or_else(|| Arc::from("Someone")),
                    read_at: r.read_at / 1000,
                }
            })
            .collect();
        out.sort_by(|a, b| a.read_at.cmp(&b.read_at).then(a.name.cmp(&b.name)));
        out
    }

    /// How far the agent has read in `channel`, if core has a receipt for it
    /// there. Only core channels have receipts.
    pub fn agent_seen(&self, channel: Id, agent: Id) -> Option<AgentSeen> {
        let attached = self.core.as_ref().filter(|a| a.channel == channel)?;
        let member = ct::MemberId(i64::from(agent.0.checked_sub(CORE_AGENT_BASE)?));
        let receipt = attached.receipts.get(&member)?;
        let read_row = row_at(&attached.by_seq, receipt.read_through)?;
        let len = self.logs.get(&channel).map_or(0, |l| l.len());
        Some(AgentSeen {
            read_at: receipt.read_at / 1000,
            behind: len.saturating_sub(read_row + 1),
        })
    }

    /// The current core status for `agent` in `channel`, if core has reported
    /// one (STRM-1119). The Agents panel's row reads the lifecycle, working
    /// flag and current presence from here, never a trail of older notes.
    pub fn agent_status(&self, channel: Id, agent: Id) -> Option<chaos_core::engine::AgentStatus> {
        let attached = self.core.as_ref()?;
        let member = core_member(agent)?;
        let cc = core_channel(channel)?;
        attached.agent_statuses.get(&(member, cc)).cloned()
    }

    /// When the app last heard from the harness about `agent` in `channel`
    /// (the newest status event, STRM-1120). The Agents panel measures quiet
    /// time on a working turn against this; `None` before any status event.
    pub fn agent_activity_at(&self, channel: Id, agent: Id) -> Option<Instant> {
        let attached = self.core.as_ref()?;
        let member = core_member(agent)?;
        let cc = core_channel(channel)?;
        attached.agent_activity_at.get(&(member, cc)).copied()
    }

    /// Whether `agent` is actively working a turn in any channel of the open
    /// project (STRM-802/1119). Kept for tests of the status cache. Removed
    /// agents and statuses from other projects are ignored.
    #[cfg(test)]
    pub fn agent_working(&self, agent: Id) -> bool {
        let Some(attached) = self.core.as_ref() else {
            return false;
        };
        let Some(member) = core_member(agent) else {
            return false;
        };
        let open: HashSet<ct::ChannelId> = attached
            .link
            .open
            .as_ref()
            .map(|o| o.channels.iter().map(|c| c.id).collect())
            .unwrap_or_default();
        agent_working_in(
            attached
                .agent_statuses
                .iter()
                .filter(|((m, ch), _)| *m == member && open.contains(ch))
                .map(|(_, s)| s),
        )
    }

    /// Runs a lifecycle control from the Agent Status surface and reports the
    /// runtime's honest outcome as a local note in the channel where it was
    /// asked. No note claims a guaranteed stop, rollback, or context compliance.
    pub fn run_lifecycle_command(
        &mut self,
        agent: Id,
        command: LifecycleCommand,
        scope: ControlScope,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = self.core.as_ref() else {
            self.system_note("Lifecycle controls need a running project.", cx);
            return;
        };
        let Some(member) = core_member(agent) else {
            return;
        };
        let core = attached.link.core.clone();
        let generation = attached.generation;
        let channel = self.selected;
        let core_channel = core_channel(channel);
        cx.spawn(async move |this, cx| {
            let chat = if scope == ControlScope::Global {
                None
            } else {
                let Some(target) = core_channel else {
                    this.update(cx, |s, cx| {
                        s.system_note_in(
                            channel,
                            "This chat has no core chat id; choose agent-wide scope.",
                            cx,
                        )
                    })
                    .ok();
                    return;
                };
                match core.chats().await {
                    Ok(chats) => chats
                        .into_iter()
                        .find(|c| c.targets.iter().any(|t| t.channel == target))
                        .map(|c| c.id),
                    Err(error) => {
                        this.update(cx, |s, cx| {
                            s.system_note_in(
                                channel,
                                &format!("Could not resolve this chat's scope: {error}"),
                                cx,
                            )
                        })
                        .ok();
                        return;
                    }
                }
            };
            let note = match lifecycle_runtime::run(&core, member, chat, command, scope).await {
                Ok(note) => note,
                Err(error) => format!("{command:?} could not run: {error}"),
            };
            this.update(cx, move |store, cx| {
                if store
                    .core
                    .as_ref()
                    .is_some_and(|a| a.generation == generation)
                {
                    store.system_note_in(channel, &note, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// App channels in the open project with at least one agent working a turn
    /// right now, for the sidebar's working indicator (STRM-760). Channel ids
    /// repeat across projects, so only the open project's channels are mapped.
    pub fn working_channels(&self) -> HashSet<Id> {
        let Some(attached) = &self.core else {
            return HashSet::new();
        };
        let Some(open) = &attached.link.open else {
            return HashSet::new();
        };
        let open_ids: Vec<ct::ChannelId> = open.channels.iter().map(|c| c.id).collect();
        let members: Vec<ct::MemberId> = attached.link.agents.iter().map(|a| a.member).collect();
        working_channel_ids(attached.agent_statuses.values(), &open_ids, &members)
    }

    /// Agents actively working in `channel`, as `(display name, verb)` pairs in
    /// a stable order. Derived from authoritative per-agent/per-channel core
    /// status (an in-flight turn reported as Active with a "working" presence).
    #[allow(dead_code)]
    pub fn working_agents(&self, channel: Id) -> Vec<(Arc<str>, &'static str)> {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return Vec::new();
        };
        let Some(main) = attached.link.main() else {
            return Vec::new();
        };
        let mut out: Vec<(Arc<str>, &'static str)> = attached
            .agent_statuses
            .values()
            .filter(|s| s.channel == main && s.working)
            .filter_map(|s| {
                let name = attached
                    .link
                    .agents
                    .iter()
                    .find(|a| a.member == s.agent)
                    .map(|a| a.name.clone())
                    .or_else(|| {
                        self.workspace
                            .agents
                            .iter()
                            .find(|a| a.id == agent_id(s.agent))
                            .map(|a| a.name.clone())
                    })?;
                Some((name, working_verb(s.agent, main)))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.dedup_by(|a, b| a.0 == b.0);
        out
    }

    /// Ids of the agents actively working a turn in `channel` right now
    /// (STRM-1115): the per-row form of [`Self::working_agents`]. The Agents
    /// panel animates exactly these rows' working line, using the same
    /// authoritative status source (Active glow plus a recognized working
    /// presence) as the composer's indicator.
    pub fn working_agent_ids(&self, channel: Id) -> HashSet<Id> {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return HashSet::new();
        };
        let Some(main) = attached.link.main() else {
            return HashSet::new();
        };
        attached
            .agent_statuses
            .values()
            .filter(|s| s.channel == main && s.working)
            .map(|s| agent_id(s.agent))
            .collect()
    }

    /// The reaction chips under the message at `index` of `channel`, in order
    /// of each emoji's first use. Only core messages have reactions.
    pub fn reactions(&self, channel: Id, index: usize) -> Vec<ReactionChip> {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return Vec::new();
        };
        let Some(id) = self
            .logs
            .get(&channel)
            .and_then(|l| l.get(index))
            .and_then(|m| core_message_id(m.id))
        else {
            return Vec::new();
        };
        let Some(all) = attached.reactions.get(&id).filter(|v| !v.is_empty()) else {
            return Vec::new();
        };
        chaos_core::reaction::group(all)
            .into_iter()
            .map(|g| ReactionChip {
                count: g.members.len(),
                mine: attached.link.human.is_some_and(|h| g.members.contains(&h)),
                names: g.members.iter().map(|m| self.reactor_name(*m)).collect(),
                emoji: g.emoji,
            })
            .collect()
    }

    /// Whether the local human can react to the message at `index` (it came
    /// from core, so there is somewhere to store the reaction).
    pub fn can_react(&self, channel: Id, index: usize) -> bool {
        self.core.as_ref().is_some_and(|a| a.channel == channel)
            && self
                .logs
                .get(&channel)
                .and_then(|l| l.get(index))
                .and_then(|m| core_message_id(m.id))
                .is_some()
    }

    /// Adds the local human's `emoji` to the message at `index`, or takes it
    /// back if it is already theirs. Core echoes the change as an event, which
    /// is what redraws the chips.
    pub fn toggle_reaction(
        &mut self,
        channel: Id,
        index: usize,
        emoji: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return;
        };
        let Some(id) = self
            .logs
            .get(&channel)
            .and_then(|l| l.get(index))
            .and_then(|m| core_message_id(m.id))
        else {
            return;
        };
        let Some(human) = attached.link.human else {
            return;
        };
        let mine = attached
            .reactions
            .get(&id)
            .is_some_and(|v| v.iter().any(|r| r.member == human && &*r.emoji == emoji));
        let core = attached.link.core.clone();
        let emoji = emoji.to_string();
        cx.spawn(async move |this, cx| {
            if let Err(e) = core.react(human, id, &emoji, !mine).await {
                this.update(cx, |store, cx| {
                    store.system_note(&format!("Couldn't react: {e}"), cx)
                })
                .ok();
            }
        })
        .detach();
    }

    /// Adds the local human's `emoji` to the message identified by `message_id`
    /// in `channel`, or takes it back if it is already theirs. Resolves the
    /// target by stable message identity rather than a captured list index.
    pub fn toggle_reaction_for_message(
        &mut self,
        channel: Id,
        message_id: Id,
        emoji: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return;
        };
        let Some(id) = self.logs.get(&channel).and_then(|log| {
            (0..log.len()).find_map(|i| {
                log.get(i)
                    .filter(|m| m.id == message_id)
                    .and_then(|m| core_message_id(m.id))
            })
        }) else {
            return;
        };
        let Some(human) = attached.link.human else {
            return;
        };
        let mine = attached
            .reactions
            .get(&id)
            .is_some_and(|v| v.iter().any(|r| r.member == human && &*r.emoji == emoji));
        let core = attached.link.core.clone();
        let emoji = emoji.to_string();
        cx.spawn(async move |this, cx| {
            if let Err(e) = core.react(human, id, &emoji, !mine).await {
                this.update(cx, |store, cx| {
                    store.system_note(&format!("Couldn't react: {e}"), cx)
                })
                .ok();
            }
        })
        .detach();
    }

    /// Whether the message at `index` in `channel` is pinned (STRM-840).
    pub fn is_pinned(&self, channel: Id, index: usize) -> bool {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return false;
        };
        let Some(id) = self
            .logs
            .get(&channel)
            .and_then(|l| l.get(index))
            .and_then(|m| core_message_id(m.id))
        else {
            return false;
        };
        attached.pins.contains(&id)
    }

    /// Pinned messages for `channel`, newest pin first. Includes pins whose
    /// target message falls outside the loaded history window.
    pub fn pinned_messages(&self, channel: Id) -> Vec<PinnedMessageRow> {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return Vec::new();
        };
        attached
            .pins
            .iter()
            .filter_map(|id| {
                if let Some(row) = attached.seen.get(id).copied() {
                    let message = self.logs.get(&channel).and_then(|l| l.get(row))?;
                    let preview: Arc<str> = message.body.replace(['\n', '\r'], " ").into();
                    return Some(PinnedMessageRow {
                        message_id: message.id,
                        preview,
                    });
                }
                let message = attached.pin_cache.get(id)?;
                let preview: Arc<str> = message.body.replace(['\n', '\r'], " ").into();
                Some(PinnedMessageRow {
                    message_id: Id(CORE_MESSAGE_BASE.saturating_add(message.id.0 as u32)),
                    preview,
                })
            })
            .collect()
    }

    /// Ensures a pinned message is present in the loaded log so it can be
    /// jumped to. Off-window pins are inserted in sequence order without
    /// replaying live mention effects.
    pub fn ensure_pinned_message_loaded(
        &mut self,
        channel: Id,
        message_id: Id,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let core_id = core_message_id(message_id)?;
        let attached = self.core.as_ref().filter(|a| a.channel == channel)?;
        // A project switch folds the new project's history first: inserting
        // a row now would race the fold and land out of sequence order. The
        // strip returns with the new project's pin snapshot.
        if attached.held_live.is_some() {
            return None;
        }
        if let Some(&row) = attached.seen.get(&core_id) {
            return Some(row);
        }
        // A cached payload belongs to the channel it was pinned in; never
        // insert another channel's message (or its seq) into this log.
        let msg = attached
            .pin_cache
            .get(&core_id)
            .filter(|m| Some(m.channel) == attached.link.main())?
            .clone();
        let insert_at = attached
            .by_seq
            .iter()
            .find(|(seq, _)| **seq > msg.seq)
            .map(|(_, row)| *row)
            .unwrap_or_else(|| self.logs.get(&channel).map_or(0, |l| l.len()));
        let is_linked_agent = msg
            .author
            .is_some_and(|id| attached.link.agents.iter().any(|a| a.member == id));
        let known_agent = msg
            .author
            .is_some_and(|id| attached.agent_ids.contains(&id));
        let author = match msg.author {
            _ if msg.origin == ct::Origin::System => Author::System,
            None => Author::System,
            Some(id) if is_linked_agent || known_agent => Author::Agent(agent_id(id)),
            Some(_) => Author::Human,
        };
        let reply_to_core = msg.reply_to;

        let attached = self.core.as_mut().filter(|a| a.channel == channel)?;
        for row in attached.seen.values_mut() {
            if *row >= insert_at {
                *row += 1;
            }
        }
        let mut shifted = BTreeMap::new();
        for (seq, row) in std::mem::take(&mut attached.by_seq) {
            shifted.insert(seq, if row >= insert_at { row + 1 } else { row });
        }
        shifted.insert(msg.seq, insert_at);
        attached.by_seq = shifted;
        attached.seen.insert(core_id, insert_at);
        let reply_row = reply_to_core.and_then(|r| attached.seen.get(&r).copied());

        let reply_to = reply_row
            .and_then(|ix| self.logs.get(&channel)?.get(ix).map(ReplyRef::to))
            .or_else(|| {
                // The parent can be pinned off-window itself: quote it from
                // the pin cache so the link works whichever pin is jumped to
                // first.
                let parent = attached.pin_cache.get(&reply_to_core?)?;
                let is_linked_agent = parent
                    .author
                    .is_some_and(|id| attached.link.agents.iter().any(|a| a.member == id));
                let known_agent = parent
                    .author
                    .is_some_and(|id| attached.agent_ids.contains(&id));
                let author = match parent.author {
                    _ if parent.origin == ct::Origin::System => Author::System,
                    None => Author::System,
                    Some(id) if is_linked_agent || known_agent => Author::Agent(agent_id(id)),
                    Some(_) => Author::Human,
                };
                Some(ReplyRef {
                    message: Id(CORE_MESSAGE_BASE.saturating_add(parent.id.0 as u32)),
                    author,
                    quote: quote_line(&parent.body, REPLY_QUOTE_CHARS),
                })
            });
        let message = Message {
            id: Id(CORE_MESSAGE_BASE.saturating_add(msg.id.0 as u32)),
            author,
            sent_at: msg.sent_at / 1000,
            body: msg.body.clone(),
            reply_to,
            stance: match msg.origin {
                ct::Origin::Refusal => Some(Stance::Refusal),
                ct::Origin::Dissent => Some(Stance::Dissent),
                _ => None,
            },
        };

        let log = self.logs.get_mut(&channel)?;
        log.insert(insert_at, message);
        cx.emit(StoreEvent::Inserted {
            channel,
            index: insert_at,
        });
        cx.notify();
        Some(insert_at)
    }

    /// Sets the requested pin state for `message_id` in `channel`, resolved by
    /// stable identity rather than a captured list index. The requested state
    /// is explicit so a delayed request cannot invert a newer live change.
    pub fn set_pin_for_message(
        &mut self,
        channel: Id,
        message_id: Id,
        pinned: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return;
        };
        let Some(id) = self.logs.get(&channel).and_then(|log| {
            (0..log.len()).find_map(|i| {
                log.get(i)
                    .filter(|m| m.id == message_id)
                    .and_then(|m| core_message_id(m.id))
            })
        }) else {
            return;
        };
        let Some(human) = attached.link.human else {
            return;
        };
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            if let Err(e) = core.pin(human, id, pinned).await {
                this.update(cx, |store, cx| {
                    store.system_note(&format!("Couldn't pin: {e}"), cx)
                })
                .ok();
            }
        })
        .detach();
    }

    /// The claim state for the message at `index` in `channel` (STRM-1021):
    /// who holds its open claim, how it stands after reviews, and whether the
    /// local human can release it.
    pub fn claim_view(&self, channel: Id, index: usize) -> Option<ClaimView> {
        let attached = self.core.as_ref().filter(|a| a.channel == channel)?;
        let message = self.logs.get(&channel)?.get(index)?;
        let id = core_message_id(message.id)?;
        let can_release = attached.link.human.is_some();
        attached
            .claims
            .view(id, |member| self.reactor_name(member), can_release)
    }

    /// Lets the local human force-release the open claim on `message_id` in
    /// `channel` (STRM-1021). Core records the release and emits the claim
    /// event the board folds; errors land as a local notice like pin/reaction
    /// failures do.
    pub fn release_claim_for_message(
        &mut self,
        channel: Id,
        message_id: Id,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = self.core.as_ref().filter(|a| a.channel == channel) else {
            return;
        };
        let Some(id) = self.logs.get(&channel).and_then(|log| {
            (0..log.len()).find_map(|i| {
                log.get(i)
                    .filter(|m| m.id == message_id)
                    .and_then(|m| core_message_id(m.id))
            })
        }) else {
            return;
        };
        let Some(human) = attached.link.human else {
            return;
        };
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            if let Err(e) = core.claim(human, id, false).await {
                this.update(cx, |store, cx| {
                    store.system_note(&format!("Couldn't release claim: {e}"), cx)
                })
                .ok();
            }
        })
        .detach();
    }

    /// A member's display name: "You" for the local human, a linked agent's
    /// name, else what core calls them.
    fn reactor_name(&self, member: ct::MemberId) -> Arc<str> {
        let Some(attached) = self.core.as_ref() else {
            return Arc::from("Someone");
        };
        if attached.link.human == Some(member) {
            return Arc::from("You");
        }
        crate::agents::unique_display_labels(&attached.link.agents)
            .into_iter()
            .zip(&attached.link.agents)
            .find(|(_, a)| a.member == member)
            .map(|(label, _)| label)
            .or_else(|| attached.names.get(&member).cloned())
            .unwrap_or_else(|| Arc::from("Someone"))
    }

    /// The human at this keyboard has seen #main up to the newest message
    /// this view has actually applied while it is the selected channel. Acking
    /// the channel head here would advance past messages that arrived in core
    /// but have not reached the view yet; the cursor can't move back. Core
    /// ignores a cursor that would not move, so repeating this is cheap.
    fn mark_main_read(&mut self, cx: &mut Context<Self>) {
        let Some(attached) = &self.core else {
            return;
        };
        let Some(through) =
            Self::read_ack_watermark(attached.max_applied_seq, attached.channel, self.selected)
        else {
            return;
        };
        let core = attached.link.core.clone();
        let (Some(human), Some(main)) = (attached.link.human, attached.link.main()) else {
            return;
        };
        cx.spawn(async move |_, _| {
            if let Err(e) = core.mark_read(human, main, Some(through)).await {
                crate::debug::log(
                    crate::debug::Level::Error,
                    "store",
                    format!("could not record a read receipt: {e}"),
                );
            }
        })
        .detach();
    }

    /// The seq a read receipt may advance to: only a message actually applied
    /// to the log. `None` means nothing has been applied (e.g. switched away
    /// and back before history loaded), so no ack should be sent - acking with
    /// an absent watermark would be interpreted as the channel head.
    fn read_ack_watermark(
        max_applied_seq: Option<ct::Seq>,
        attached_channel: Id,
        selected: Id,
    ) -> Option<ct::Seq> {
        if attached_channel != selected {
            return None;
        }
        max_applied_seq
    }

    /// Switches to `channel` and reveals `message`, resolving its row now:
    /// a pin insertion shifts rows, so an index captured when a search ran
    /// can point at a different message by the time the hit is confirmed.
    /// Falls back to the captured index (clamped) when the message is gone.
    pub fn reveal_message(
        &mut self,
        channel: Id,
        message: Id,
        fallback: usize,
        cx: &mut Context<Self>,
    ) {
        let index = self
            .logs
            .get(&channel)
            .and_then(|log| (0..log.len()).find(|&i| log.get(i).is_some_and(|m| m.id == message)));
        let index = index.unwrap_or_else(|| {
            let last = self
                .logs
                .get(&channel)
                .map_or(0, |l| l.len().saturating_sub(1));
            fallback.min(last)
        });
        self.reveal(channel, index, cx);
    }

    /// Switches to `channel` and asks its view to scroll to the message at
    /// `index` in its log (logs are append-only, so indices are stable).
    pub fn reveal(&mut self, channel: Id, index: usize, cx: &mut Context<Self>) {
        self.select(channel, cx);
        if self.selected == channel {
            cx.emit(StoreEvent::Reveal { channel, index });
        }
    }

    /// Everything search reads, as a snapshot it can take to another thread.
    /// Only clones `Arc`s, so it is cheap even with very large histories.
    pub fn search_corpus(&self) -> SearchCorpus {
        SearchCorpus {
            channels: self
                .workspace
                .channels
                .iter()
                .map(|c| CorpusChannel {
                    id: c.id,
                    name: c.name.clone(),
                    messages: self
                        .logs
                        .get(&c.id)
                        .map(|log| log.snapshot())
                        .unwrap_or_default(),
                })
                .collect(),
        }
    }

    /// Appends complete messages to a channel. This is where messages from agents
    /// will land once there is a backend: one call per finished message (or batch).
    pub fn append(&mut self, channel: Id, batch: Vec<Message>, cx: &mut Context<Self>) {
        let Some(log) = self.logs.get_mut(&channel) else {
            return;
        };
        let range = log.extend(batch);
        if !range.is_empty() {
            cx.emit(StoreEvent::Appended { channel, range });
        }
    }

    /// Sends a composer message. #main goes through core when it is attached
    /// (the message shows up when core reports it back). Other channels aren't
    /// wired to core yet, so nothing is sent there; without core (sample
    /// data) it is a local echo.
    pub fn post_from_human(
        &mut self,
        body: &str,
        reply_to: Option<ReplyRef>,
        cx: &mut Context<Self>,
    ) {
        let body = body.trim();
        if body.is_empty() {
            return;
        }
        if self.send_route() == SendRoute::Unwired {
            return;
        }
        if let Some(attached) = &self.core
            && attached.channel == self.selected
        {
            let core = attached.link.core.clone();
            let (Some(author), Some(channel)) = (attached.link.human, attached.link.main()) else {
                return;
            };
            let reply = reply_to.and_then(|r| core_message_id(r.message));
            let body = body.to_string();
            let app_channel = self.selected;
            cx.spawn(async move |this, cx| {
                if let Err(e) = core.post(author, channel, &body, reply).await {
                    let error: Arc<str> = Arc::from(e.to_string());
                    this.update(cx, |store, cx| {
                        store.system_note(&format!("Not sent: {error}"), cx);
                        cx.emit(StoreEvent::SendFailed {
                            channel: app_channel,
                            error,
                        });
                    })
                    .ok();
                }
            })
            .detach();
            return;
        }
        let id = Id(self.next_message_id);
        self.next_message_id += 1;
        let sent_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let message = Message {
            id,
            author: Author::Human,
            sent_at,
            body: Arc::from(body),
            reply_to,
            stance: None,
        };
        self.append(self.selected, vec![message], cx);
    }

    /// The core handle for the quit path (#207): the quit action awaits
    /// `Core::shutdown` before quitting, so the per-step shutdown logs appear
    /// between "quit requested" and "application quitting". Covers both the
    /// attached core and a core running with no project opened.
    pub fn core_handle(&self) -> Option<chaos_core::host::Core> {
        self.core
            .as_ref()
            .map(|attached| attached.link.core.clone())
            .or_else(|| self.no_project_core.as_ref().map(|link| link.core.clone()))
    }

    /// Puts core behind the launch project: its channels replace the sample
    /// ones (each project has its own #main), the picker lists core's
    /// projects, its agents join Agent Status, #main's history loads and its
    /// events flow in from here on. If no project is open, core runs without
    /// an active project attached.
    pub fn attach_core(&mut self, mut link: CoreLink, cx: &mut Context<Self>) {
        self.workspace.human_name = link.human_name.clone();
        if link.open.is_none() {
            // Core running with no project opened: keep project list visible.
            self.workspace.agents.clear();
            self.workspace.mentions.clear();
            self.workspace.channels.clear();
            self.logs.clear();
            self.baselines.clear();
            self.brand_cache.clear();
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let shown_path = |root: Option<&str>| {
                root.map(|r| Arc::from(project::display_path(Path::new(r), home.as_deref())))
            };
            self.workspace.project = model::Project {
                id: Id(0),
                name: Arc::from(""),
                emoji: Arc::from(""),
                path: None,
            };
            self.workspace.projects = link
                .known_projects
                .iter()
                .map(|q| ProjectEntry {
                    name: q.name.clone(),
                    path: shown_path(q.root_path.as_deref()),
                    current: false,
                })
                .collect();
            self.project_context = crate::project_context::ProjectContext::new();
            self.project_context.lifecycle = ProjectLifecycle::Closed;
            self.project_generation = self.project_context.generation;
            self.core = None;
            self.no_project_core = Some(link);
            self.refresh_chats(cx);
            cx.emit(StoreEvent::Selected);
            cx.notify();
            return;
        }
        // Agent Status is the project's members now, not the sample cast
        // (and the sample mentions name sample agents).
        self.workspace.agents = status_agents(&link.agents);
        self.workspace.mentions.clear();
        // Each harness starts on its cached list when there is one (shown at
        // once, even if stale), else its preset list. Missing or stale lists
        // are probed in the background right after this.
        let now = model_cache::now_secs();
        let mut stale = HashSet::new();
        let models: HashMap<&'static str, HarnessModels> = link
            .harnesses
            .iter()
            .map(|h| {
                let cached = link.cached_models.get(h.preset.id);
                if cached.is_none_or(|c| c.freshness(&h.version(), now) != Freshness::Fresh) {
                    stale.insert(h.preset.id);
                }
                let entry = match cached {
                    Some(c) if !c.models.is_empty() => HarnessModels {
                        harness: h.preset,
                        source: ModelSource::Live,
                        models: with_default(h.preset, c.models()),
                        note: None,
                    },
                    _ => HarnessModels {
                        harness: h.preset,
                        source: ModelSource::Preset,
                        models: harness::preset_models(h.preset),
                        note: None,
                    },
                };
                (h.preset.id, entry)
            })
            .collect();
        let open = link.open.as_ref().expect("open project");
        let channel = self.show_project(open, &link.folder, cx);
        let confirm = link.confirm.take();
        let mut events = link.events.take();
        let core = link.core.clone();
        let claims_core = core.clone();
        let project_id_for_claims = open.project.id.to_string();
        let main = link.main().expect("open project main");
        let generation = self.bump_project_generation();
        self.project_context.identity = Some(open.project.id.clone());
        self.project_context.location.path = Some(project::root_key(&link.folder));
        self.project_context.lifecycle = ProjectLifecycle::Open;
        let task = cx.spawn(async move |this, cx| {
            // Who was ever an agent, before the history that needs it.
            if let Ok(ids) = core.agent_members().await {
                let ok = this.update(cx, |store, _| {
                    if !store.is_current_generation(generation) {
                        return;
                    }
                    if let Some(a) = &mut store.core
                        && a.generation == generation
                    {
                        a.agent_ids.extend(ids);
                    }
                });
                if ok.is_err() {
                    return;
                }
            }
            match core.history(main, 200).await {
                Ok(history) => {
                    let window_after = history.first().map_or(0, |m| m.seq.saturating_sub(1));
                    let ok = this.update(cx, |store, cx| {
                        if !store.is_current_generation(generation) {
                            return;
                        }
                        if store
                            .core
                            .as_ref()
                            .is_none_or(|a| a.generation != generation)
                        {
                            return;
                        }
                        for m in history {
                            store.apply_core_event(CoreEvent::Message(m), cx);
                        }
                    });
                    if ok.is_err() {
                        return;
                    }

                    let _ = this.update(cx, |store, _| {
                        if !store.is_current_generation(generation) {
                            return;
                        }
                        if let Some(a) = &mut store.core
                            && a.generation == generation
                        {
                            a.pin_snapshot_inflight = true;
                            a.buffered_pin_changes.clear();
                        }
                    });

                    let pins = core.pins(main).await.ok();
                    let pinned_messages = if let Some(ref pins) = pins {
                        core.messages(main, pins.clone()).await.ok()
                    } else {
                        None
                    };
                    let outside_pinned: Vec<ct::MessageId> = match &pinned_messages {
                        Some(msgs) => msgs
                            .iter()
                            .filter(|m| m.seq <= window_after)
                            .map(|m| m.id)
                            .collect(),
                        None => pins.clone().unwrap_or_default(),
                    };

                    if let Ok(reactions) = core.reactions(main, window_after).await {
                        let ok = this.update(cx, |store, cx| {
                            if !store.is_current_generation(generation) {
                                return;
                            }
                            if store
                                .core
                                .as_ref()
                                .is_none_or(|a| a.generation != generation)
                            {
                                return;
                            }
                            store.load_reactions(reactions, cx)
                        });
                        if ok.is_err() {
                            return;
                        }
                    }
                    if !outside_pinned.is_empty()
                        && let Ok(reactions) =
                            core.reactions_for_messages(main, outside_pinned).await
                    {
                        let ok = this.update(cx, |store, cx| {
                            if !store.is_current_generation(generation) {
                                return;
                            }
                            if store
                                .core
                                .as_ref()
                                .is_none_or(|a| a.generation != generation)
                            {
                                return;
                            }
                            store.load_reactions(reactions, cx)
                        });
                        if ok.is_err() {
                            return;
                        }
                    }

                    let ok = this.update(cx, |store, cx| {
                        if !store.is_current_generation(generation)
                            || store
                                .core
                                .as_ref()
                                .is_none_or(|a| a.generation != generation)
                        {
                            // A newer attachment owns the pin snapshot state
                            // now; its buffer and in-flight flag are not this
                            // load's to clear.
                            return;
                        }
                        if let Some(ref msgs) = pinned_messages {
                            store.cache_pinned_messages(main, msgs.clone());
                        }
                        if let Some(pins) = pins {
                            store.finish_pin_snapshot(pins, cx);
                        } else {
                            store.finish_pin_snapshot_failed(cx);
                        }
                    });
                    if ok.is_err() {
                        return;
                    }
                }
                Err(e) => crate::debug::log(
                    crate::debug::Level::Error,
                    "store",
                    format!("could not load #main history: {e}"),
                ),
            }
            if let Ok(members) = core.members(main).await {
                let ok = this.update(cx, |store, _| {
                    if !store.is_current_generation(generation) {
                        return;
                    }
                    if let Some(a) = &mut store.core
                        && a.generation == generation
                        && a.link.main() == Some(main)
                    {
                        a.names = members.into_iter().map(|m| (m.id, m.name)).collect();
                    }
                });
                if ok.is_err() {
                    return;
                }
            }
            if let Ok(receipts) = core.receipts(main).await {
                let ok = this.update(cx, |store, cx| {
                    if !store.is_current_generation(generation) {
                        return;
                    }
                    if store
                        .core
                        .as_ref()
                        .is_none_or(|a| a.generation != generation)
                    {
                        return;
                    }
                    for r in receipts {
                        store.apply_core_event(CoreEvent::Read(r), cx);
                    }
                    store.mark_main_read(cx);
                });
                if ok.is_err() {
                    return;
                }
            }
            let Some(events) = events.as_mut() else {
                return;
            };
            while let Some(event) = events.recv().await {
                if this
                    .update(cx, |store, cx| {
                        // Live events belong to this core session: the task is
                        // dropped with its attachment, so a stale stream can't
                        // reach a newer one. A project switch keeps the
                        // attachment and bumps the generation, so follow the
                        // project open now rather than the one open when this
                        // task started (STRM-811): apply_core_event filters by
                        // its #main, and agent statuses by its channels.
                        if !store.core.as_ref().is_some_and(|a| {
                            live_event_in_open_project(a.link.open.as_ref(), &event)
                        }) {
                            return;
                        }
                        if let CoreEvent::Message(m) = &event
                            && store.hold_live_message(m)
                        {
                            return;
                        }
                        // Only a message in the open #main is read here.
                        let main_message = matches!(&event, CoreEvent::Message(m)
                            if store.core.as_ref().and_then(|a| a.link.main()) == Some(m.channel));
                        // A live pin can name a message outside the loaded
                        // window; fetch its payload for the strip once the pin
                        // is applied.
                        let live_pin = matches!(&event, CoreEvent::Pin { pinned: true, .. });
                        store.apply_core_event(event, cx);
                        if live_pin {
                            store.fetch_missing_pin_payloads(cx);
                        }
                        if main_message {
                            store.mark_main_read(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        self.no_project_core = None;
        self.core = Some(Attached {
            link,
            generation,
            channel,
            seen: HashMap::new(),
            by_seq: BTreeMap::new(),
            receipts: HashMap::new(),
            names: HashMap::new(),
            reactions: HashMap::new(),
            pins: Vec::new(),
            claims: ClaimBoard::default(),
            claims_snapshot_inflight: true,
            buffered_claim_events: Vec::new(),
            pin_cache: HashMap::new(),
            pin_snapshot_inflight: false,
            buffered_pin_changes: Vec::new(),
            pin_payload_retries: 0,
            reactions_live: HashSet::new(),
            max_applied_seq: None,
            agent_statuses: HashMap::new(),
            agent_activity_at: HashMap::new(),
            member_versions: HashMap::new(),
            confirm,
            pending_approvals: Vec::new(),
            models,
            discovering: HashSet::new(),
            stale,
            failed_at: HashMap::new(),
            adding: HashSet::new(),
            agent_ids: HashSet::new(),
            former_tokens: Vec::new(),
            human_former_names: Vec::new(),
            ping_answers: None,
            ping_answers_error: None,
            member_ping_answers: HashMap::new(),
            member_ping_answers_error: None,
            protected_paths: None,
            protected_paths_error: None,
            approval_rules: None,
            approval_rules_error: None,
            mode_overrides: None,
            mode_changes: None,
            mode_error: None,
            nicknames: HashMap::new(),
            nicknames_error: None,
            held_live: None,
            _events: task,
        });
        self.load_claims_for(claims_core, generation, main, project_id_for_claims, cx);
        // Probe the harnesses without a fresh cached list, in the background.
        self.refresh_models(cx);
        self.load_ping_answers(cx);
        self.load_protected_paths(cx);
        self.load_approval_rules(cx);
        self.load_mode_setting(cx);
        self.load_nicknames(cx);
        self.load_former_project_agents(cx);
        let project_id = self
            .core
            .as_ref()
            .and_then(|a| a.link.open.as_ref().map(|o| o.project.id.to_string()));
        if let Some(id) = project_id {
            self.restore_last_selected_channel(&id, cx);
            self.persist_recents(None);
        }
        self.refresh_chats(cx);
        cx.notify();
    }

    // ---------- members (models through harnesses) ----------

    /// Whether core runs (so members can be added and removed).
    pub fn has_core(&self) -> bool {
        self.core.is_some()
    }

    /// Core is running, with or without a project open, so the cross-project
    /// chat list has something to ask.
    pub fn has_chat_source(&self) -> bool {
        self.core.is_some() || self.no_project_core.is_some()
    }

    /// Every usable harness's models, grouped by model (see
    /// `harness::Catalog`): the model picker's rows.
    pub fn catalog(&self) -> Catalog {
        let Some(attached) = &self.core else {
            return Catalog::default();
        };
        let lists: Vec<HarnessModels> = attached
            .link
            .harnesses
            .iter()
            .filter_map(|h| attached.models.get(h.preset.id).cloned())
            .collect();
        Catalog::build(&lists)
    }

    /// The picker's harness filter, in preset order.
    pub fn harness_chips(&self) -> Vec<HarnessChip> {
        let Some(attached) = &self.core else {
            return Vec::new();
        };
        attached
            .link
            .harnesses
            .iter()
            .map(|h| {
                let m = attached.models.get(h.preset.id);
                HarnessChip {
                    id: h.preset.id,
                    name: h.preset.name,
                    brand: h.brand(),
                    checking: attached.discovering.contains(h.preset.id),
                    preset_only: m.is_none_or(|m| m.source == ModelSource::Preset),
                    note: m.and_then(|m| m.note.clone()),
                }
            })
            .collect()
    }

    /// Roster members whose harness isn't installed (the picker lists them
    /// greyed, "not installed").
    pub fn dormant(&self) -> &[DormantMember] {
        match &self.core {
            Some(a) => &a.link.dormant,
            None => &[],
        }
    }

    /// Whether the member running `model` on `harness` is already here.
    pub fn has_member(&self, harness: &str, model: Option<&str>) -> bool {
        self.core.as_ref().is_some_and(|a| {
            a.link
                .agents
                .iter()
                .any(|x| x.harness_id.as_deref() == Some(harness) && x.model.as_deref() == model)
        })
    }

    /// Probes, in the background, every harness whose cached model list is
    /// missing, stale or from another version (see `model_cache`). Called
    /// when core starts and when the model picker opens; it only schedules
    /// work and returns at once. Each probe spawns its harness once, on
    /// core's own tokio runtime (`Core::probe_models`), and its answer is
    /// written to the cache and lands in the picker. A harness whose probe
    /// failed is left alone for `PROBE_RETRY`.
    pub fn refresh_models(&mut self, cx: &mut Context<Self>) {
        let Some(attached) = &mut self.core else {
            return;
        };
        let core = attached.link.core.clone();
        let folder = attached.link.folder.clone();
        let cache_dir = attached.link.model_cache_dir.clone();
        let todo: Vec<agents::Harness> = attached
            .link
            .harnesses
            .iter()
            .filter(|h| attached.stale.contains(h.preset.id))
            .filter(|h| !attached.discovering.contains(h.preset.id))
            .filter(|h| {
                attached
                    .failed_at
                    .get(h.preset.id)
                    .is_none_or(|at| at.elapsed() >= PROBE_RETRY)
            })
            .cloned()
            .collect();
        for h in todo {
            let id = h.preset.id;
            attached.discovering.insert(id);
            let (core, folder, cache_dir) = (core.clone(), folder.clone(), cache_dir.clone());
            cx.spawn(async move |this, cx| {
                let version = h.version();
                let found = core
                    .probe_models(id, &version, h.adapter(None), folder, cache_dir)
                    .await;
                this.update(cx, |store, cx| {
                    if let Some(a) = &mut store.core {
                        a.discovering.remove(id);
                        match &found {
                            Ok(_) => {
                                a.stale.remove(id);
                                a.failed_at.remove(id);
                            }
                            Err(_) => {
                                a.failed_at.insert(id, Instant::now());
                            }
                        }
                    }
                    match found {
                        Ok(cached) => store.set_models(id, cached.models(), cx),
                        Err(e) => store.note_models(id, Some(short_reason(&e)), cx),
                    }
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }

    /// A harness's own model list arrived.
    fn set_models(&mut self, id: &str, list: Vec<ModelInfo>, cx: &mut impl EventSink) {
        let Some(attached) = &mut self.core else {
            return;
        };
        let Some(entry) = attached.models.values_mut().find(|m| m.harness.id == id) else {
            return;
        };
        entry.models = with_default(entry.harness, list);
        entry.source = ModelSource::Live;
        entry.note = None;
        cx.notify();
    }

    /// Discovery for `id` ended without a list (`why` when it failed).
    fn note_models(&mut self, id: &str, why: Option<Arc<str>>, cx: &mut impl EventSink) {
        if let Some(entry) = self
            .core
            .as_mut()
            .and_then(|a| a.models.values_mut().find(|m| m.harness.id == id))
        {
            entry.note = why;
            cx.notify();
        }
    }

    /// Adds the member running `model` on `harness` to this project. It
    /// shows in Agent Status once core has it (sleeping until pinged).
    pub fn add_member(
        &mut self,
        harness: &str,
        model: Option<Arc<str>>,
        name: Arc<str>,
        cx: &mut Context<Self>,
    ) {
        if self.has_member(harness, model.as_deref()) {
            return;
        }
        let key: (Arc<str>, Option<Arc<str>>) = (Arc::from(harness), model.clone());
        if self.core.as_ref().is_some_and(|a| a.adding.contains(&key)) {
            self.system_note(
                "That model is already being added or removed; try again in a moment.",
                cx,
            );
            return;
        }
        let Some(attached) = self.core.as_mut() else {
            return;
        };
        let Some(h) = attached.link.harness(harness).cloned() else {
            return;
        };
        let core = attached.link.core.clone();
        let Some(main) = attached.link.main() else {
            return;
        };
        let path = attached.link.agents_path.clone();
        let entry = agents_file::Entry::new(harness, model.as_deref(), &name);
        attached.adding.insert(key.clone());
        cx.spawn(async move |this, cx| {
            // Persist before committing to core so a failed/interrupted file
            // write can't leave core enrolled while agents.json still omits the
            // member (startup would reconcile by removing it). The write runs
            // on the background executor: it takes a lock and does blocking
            // file I/O, which must not stall the UI thread.
            let saved = {
                let path = path.clone();
                let entry = entry.clone();
                cx.background_executor()
                    .spawn(async move { agents_file::add_member(&path, &entry) })
                    .await
            };
            let inserted = match saved {
                Ok(inserted) => inserted,
                Err(e) => {
                    this.update(cx, |store, cx| {
                        store.done_adding(&key);
                        store.system_note(
                            &format!("Could not save that model to agents.json: {e}"),
                            cx,
                        )
                    })
                    .ok();
                    return;
                }
            };
            let added = agents::add_member(core, h, model, name, main).await;
            let added = match added {
                Ok(linked) => Ok(linked),
                Err(e) => {
                    // Only roll back an entry this attempt inserted. A pre-existing
                    // entry (e.g. a configured model that failed to enroll at startup)
                    // must keep its extra fields; removing it would silently drop them.
                    if inserted {
                        let rolled_back = {
                            let path = path.clone();
                            let entry = entry.clone();
                            cx.background_executor()
                                .spawn(async move { agents_file::remove_member_if_same(&path, &entry) })
                                .await
                        };
                        if let Err(re) = rolled_back {
                            crate::debug::log(
                                crate::debug::Level::Error,
                                "config",
                                format!("could not update the members in {}: {re}", path.display()),
                            );
                        }
                    }
                    Err(e)
                }
            };
            this.update(cx, |store, cx| {
                store.done_adding(&key);
                match added {
                    Ok(linked) => store.linked(linked, cx),
                    Err(e) => store.system_note(&format!("Could not add that model: {e}"), cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// The add of `key` has settled (saved and linked, or failed and rolled
    /// back), so the same member can be added again.
    fn done_adding(&mut self, key: &(Arc<str>, Option<Arc<str>>)) {
        if let Some(attached) = self.core.as_mut() {
            attached.adding.remove(key);
        }
    }

    /// Which reactions answer a ping in the open project, for Settings.
    /// `None` without core (sample data has no agents to ping).
    pub fn ping_answers(&self) -> Option<PingAnswersSetting> {
        let attached = self.core.as_ref()?;
        let default = || {
            chaos_core::reaction::DEFAULT_PING_ANSWERS
                .iter()
                .map(|e| e.to_string())
                .collect()
        };
        Some(PingAnswersSetting {
            list: attached.ping_answers.clone().unwrap_or_else(default),
            is_default: attached.ping_answers.is_none(),
            error: attached.ping_answers_error.clone(),
        })
    }

    /// The open project's visible protected-path list (built-ins + user
    /// entries), for Settings. `None` without core.
    pub fn protected_paths(&self) -> Option<ProtectedPathsSetting> {
        let attached = self.core.as_ref()?;
        let view = attached.protected_paths.clone()?;
        Some(ProtectedPathsSetting {
            view,
            error: attached.protected_paths_error.clone(),
        })
    }

    /// Reads the open project's protected-path list from core.
    fn load_protected_paths(&mut self, cx: &mut Context<Self>) {
        let Some((generation, project)) = self.core.as_ref().and_then(|a| {
            a.link
                .open
                .as_ref()
                .map(|o| (a.generation, o.project.id.clone()))
        }) else {
            return;
        };
        self.load_protected_paths_for(generation, project, cx);
    }

    fn load_protected_paths_for(
        &mut self,
        generation: u64,
        project: ct::ProjectId,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = &self.core else {
            return;
        };
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            let result = core.protected_paths(project.clone()).await;
            this.update(cx, |store, cx| {
                store.apply_loaded_protected_paths_result(generation, &project, result, cx);
            })
            .ok();
        })
        .detach();
    }

    fn apply_loaded_protected_paths_result(
        &mut self,
        generation: u64,
        project: &ct::ProjectId,
        result: Result<chaos_core::protected_paths::ProtectedPathsView, String>,
        cx: &mut impl EventSink,
    ) {
        if !self.is_current_generation(generation) {
            return;
        }
        let Some(a) = &mut self.core else {
            return;
        };
        if a.generation != generation
            || a.link
                .open
                .as_ref()
                .is_none_or(|o| &o.project.id != project)
        {
            return;
        }
        match result {
            Ok(view) => {
                a.protected_paths = Some(view);
                a.protected_paths_error = None;
            }
            Err(e) => a.protected_paths_error = Some(Arc::from(e)),
        }
        cx.notify();
    }

    /// Adds one user entry to the open project's protected-path list
    /// (STRM-922). Core validates it and keeps built-ins in effect; a refusal
    /// is shown under the field. Returns whether a save was started (blank
    /// input does nothing).
    pub fn add_protected_path(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let entry = text.trim();
        if entry.is_empty() {
            return false;
        }
        let Some(attached) = &mut self.core else {
            return false;
        };
        let entry = entry.to_string();
        let Some(project) = attached.link.open.as_ref().map(|o| o.project.id.clone()) else {
            return false;
        };
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            let result = core.add_protected_path(project, &entry).await;
            this.update(cx, |store, cx| {
                let Some(a) = &mut store.core else {
                    return;
                };
                match result {
                    Ok(view) => {
                        a.protected_paths = Some(view);
                        a.protected_paths_error = None;
                    }
                    Err(e) => a.protected_paths_error = Some(Arc::from(e)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        true
    }

    /// CC-owned approval rules in effect, for Settings (STRM-925).
    pub fn approval_rules(&self) -> Option<ApprovalRulesSetting> {
        let attached = self.core.as_ref()?;
        Some(ApprovalRulesSetting {
            rules: attached.approval_rules.clone().unwrap_or_default(),
            error: attached.approval_rules_error.clone(),
        })
    }

    /// Reads the CC-owned approval rules from core.
    fn load_approval_rules(&mut self, cx: &mut Context<Self>) {
        let Some(attached) = &self.core else {
            return;
        };
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            let result = core.approval_rules();
            this.update(cx, |store, cx| {
                let Some(a) = &mut store.core else {
                    return;
                };
                match result {
                    Ok(rules) => {
                        a.approval_rules = Some(rules);
                        a.approval_rules_error = None;
                    }
                    Err(e) => a.approval_rules_error = Some(Arc::from(e)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Applies one Settings rule line (`allow|ask|deny [@handle] <pattern>`,
    /// `remove <id>`). Core validates; a refusal shows under the field.
    /// Returns whether a save was started (blank input does nothing).
    pub fn submit_approval_rule(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let text = text.trim();
        if text.is_empty() {
            return false;
        }
        let Some(attached) = &self.core else {
            return false;
        };
        let core = attached.link.core.clone();
        let text = text.to_string();
        cx.spawn(async move |this, cx| {
            let result = core.apply_approval_rule_input(&text).await;
            this.update(cx, |store, cx| {
                let Some(a) = &mut store.core else {
                    return;
                };
                match result {
                    Ok(rules) => {
                        a.approval_rules = Some(rules);
                        a.approval_rules_error = None;
                    }
                    Err(e) => a.approval_rules_error = Some(Arc::from(e)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        true
    }

    /// The Settings pane's view of execution modes (STRM-920 slice 1).
    pub fn mode_setting(&self) -> Option<ModeSetting> {
        let attached = self.core.as_ref()?;
        Some(ModeSetting {
            overrides: attached.mode_overrides.clone().unwrap_or_default(),
            changes: attached.mode_changes.clone().unwrap_or_default(),
            error: attached.mode_error.clone(),
        })
    }

    /// The project open in the attached core, if any — the scope the Settings
    /// pane's mode row writes and reads.
    pub fn open_project_id(&self) -> Option<ct::ProjectId> {
        self.core
            .as_ref()
            .and_then(|a| a.link.open.as_ref().map(|o| o.project.id.clone()))
    }

    /// Reads the mode overrides and the audited change log from core.
    fn load_mode_setting(&mut self, cx: &mut Context<Self>) {
        let Some(attached) = &self.core else {
            return;
        };
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            let overrides = core.mode_overrides().await;
            let changes = core.mode_changes().await;
            this.update(cx, |store, cx| {
                let Some(a) = &mut store.core else {
                    return;
                };
                match (overrides, changes) {
                    (Ok(overrides), Ok(changes)) => {
                        a.mode_overrides = Some(overrides);
                        a.mode_changes = Some(changes);
                        a.mode_error = None;
                    }
                    (Err(e), _) | (_, Err(e)) => a.mode_error = Some(Arc::from(e)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Applies one Settings mode line (`mode ask-all|accept-edits|yolo`,
    /// `mode default` to clear) at the open project's scope (STRM-920 slice 1
    /// / STRM-1010). Only a human reaches this: the Settings pane is the
    /// app's surface, and every change is audited with the human's handle.
    /// Core validates; a refusal shows under the field. Returns whether a
    /// save was started (blank input does nothing).
    pub fn submit_mode_input(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let text = text.trim();
        if text.is_empty() {
            return false;
        }
        let preset = text
            .strip_prefix("mode ")
            .unwrap_or(text)
            .trim()
            .to_string();
        self.apply_mode_preset(preset, false, cx)
    }

    /// Writes one execution-mode preset
    /// (`ask-all|accept-edits|yolo|default`) at project scope through the
    /// audited `Core::set_execution_mode` gate. `toast` reports the result as
    /// a `SlashCommandResult` event for the composer's slash commands; the
    /// Settings field reads `mode_error` instead and passes `false`.
    fn apply_mode_preset(&mut self, preset: String, toast: bool, cx: &mut Context<Self>) -> bool {
        let ready = self.core.as_ref().and_then(|attached| {
            let project = attached.link.open.as_ref()?.project.id.clone();
            let actor = attached.link.human_handle.clone()?;
            Some((project, actor, attached.link.core.clone()))
        });
        let Some((project, actor, core)) = ready else {
            if toast {
                self.slash_notice(
                    false,
                    "Cannot change the execution mode: no project or human identity is open.",
                    cx,
                );
            }
            return false;
        };
        cx.spawn(async move |this, cx| {
            // `set_execution_mode` returns the committed override snapshot;
            // apply it even if the follow-up audit read fails so Settings
            // never shows the previous policy after a committed save.
            let result = async {
                let preset = preset.trim();
                let mode = match preset {
                    "ask-all" => Some(ExecutionMode::AskAll),
                    "accept-edits" => Some(ExecutionMode::AcceptEdits),
                    "yolo" => Some(ExecutionMode::Yolo),
                    "default" => None,
                    other => {
                        return Err(format!(
                            "unknown mode preset: {other} (ask-all, accept-edits, yolo, default)"
                        ));
                    }
                };
                let overrides = core
                    .set_execution_mode(ModeScope::Project, project.as_str(), mode, &actor)
                    .await?;
                let changes = core.mode_changes().await;
                Ok::<
                    (
                        Option<ExecutionMode>,
                        Vec<ModeOverride>,
                        Result<Vec<ModeChange>, String>,
                    ),
                    String,
                >((mode, overrides, changes))
            }
            .await;
            this.update(cx, |store, cx| {
                let Some(a) = &mut store.core else {
                    return;
                };
                let mut notice: Option<(bool, String)> = None;
                match result {
                    Ok((mode, overrides, changes)) => {
                        a.mode_overrides = Some(overrides);
                        match changes {
                            Ok(changes) => {
                                a.mode_changes = Some(changes);
                                a.mode_error = None;
                                if toast {
                                    notice = Some((
                                        true,
                                        match mode {
                                            Some(mode) => format!(
                                                "Execution mode set to {} (project)",
                                                mode.label()
                                            ),
                                            None => "Execution mode cleared (project default)"
                                                .to_string(),
                                        },
                                    ));
                                }
                            }
                            Err(e) => {
                                let message =
                                    format!("mode saved, but refreshing mode history failed: {e}");
                                a.mode_error = Some(Arc::from(message.clone()));
                                if toast {
                                    notice = Some((false, message));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        a.mode_error = Some(Arc::from(e.clone()));
                        if toast {
                            notice = Some((false, e));
                        }
                    }
                }
                if let Some((ok, message)) = notice {
                    cx.emit(StoreEvent::SlashCommandResult {
                        ok,
                        message: Arc::from(message),
                    });
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        true
    }

    /// Reads the open project's ping-answer list from core.
    fn load_ping_answers(&mut self, cx: &mut Context<Self>) {
        let Some((generation, project)) = self.core.as_ref().and_then(|a| {
            a.link
                .open
                .as_ref()
                .map(|o| (a.generation, o.project.id.clone()))
        }) else {
            return;
        };
        self.load_ping_answers_for(generation, project, cx);
    }

    fn load_ping_answers_for(
        &mut self,
        generation: u64,
        project: ct::ProjectId,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = &self.core else {
            return;
        };
        let core = attached.link.core.clone();
        let members: Vec<ct::MemberId> = attached
            .link
            .agents
            .iter()
            .filter(|a| a.removable)
            .map(|a| a.member)
            .collect();
        cx.spawn(async move |this, cx| {
            let result = core.ping_answer_reactions(project.clone()).await;
            let mut own = HashMap::new();
            for m in members {
                if let Ok(Some(list)) = core.member_ping_answer_reactions(m).await {
                    own.insert(m, list);
                }
            }
            this.update(cx, |store, cx| {
                store.apply_loaded_ping_answers_result(generation, &project, result, own, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Applies a ping-answers load result only if it still belongs to the
    /// current project/generation (real async-apply path).
    fn apply_loaded_ping_answers_result(
        &mut self,
        generation: u64,
        project: &ct::ProjectId,
        result: Result<Option<Vec<String>>, String>,
        own: HashMap<ct::MemberId, Vec<String>>,
        cx: &mut impl EventSink,
    ) {
        if !self.is_current_generation(generation) {
            return;
        }
        let Some(a) = &mut self.core else {
            return;
        };
        if a.generation != generation
            || a.link
                .open
                .as_ref()
                .is_none_or(|o| &o.project.id != project)
        {
            return;
        }
        match result {
            Ok(list) => a.ping_answers = list,
            Err(e) => a.ping_answers_error = Some(Arc::from(e)),
        }
        a.member_ping_answers = own;
        cx.notify();
    }

    fn linked(&mut self, linked: LinkedAgent, cx: &mut Context<Self>) {
        let Some(attached) = &mut self.core else {
            return;
        };
        if attached
            .link
            .agents
            .iter()
            .any(|a| a.member == linked.member)
        {
            return;
        }
        // A re-add reuses the member identity. Drop anything that arrived
        // while it was gone and date subsequent observations to this version
        // (STRM-802).
        attached.invalidate_member(linked.member);
        attached.names.insert(linked.member, linked.name.clone());
        attached.agent_ids.insert(linked.member);
        attached.link.agents.push(linked);
        self.workspace.agents = status_agents(&attached.link.agents);
        // A re-added member keeps its own ping-answer list and nicknames.
        self.load_ping_answers(cx);
        self.load_nicknames(cx);
        cx.notify();
    }

    /// Takes a roster member out of this project (Agent Status's remove).
    /// Its messages stay in the chat.
    pub fn remove_agent(&mut self, id: Id, cx: &mut Context<Self>) {
        let Some(attached) = &mut self.core else {
            return;
        };
        let Some(ix) = attached
            .link
            .agents
            .iter()
            .position(|a| agent_id(a.member) == id && a.removable)
        else {
            return;
        };
        let removed = attached.link.agents.remove(ix);
        let member = removed.member;
        // Core tears a removed agent's runtime down without publishing a
        // clearing status, so cached statuses would outlive the row. If the
        // model is later re-added (same member identity), a stale Active /
        // working record in another open channel would light the STRM-802
        // badge for an idle agent. Drop them now; the next live status is
        // the authoritative one.
        attached.invalidate_member(member);
        // Its messages stay, and read as a previous agent's; so do mentions
        // of it, by handle or by a nickname it got this session.
        attached.agent_ids.insert(member);
        let mut gone = vec![removed.handle.clone()];
        gone.extend(attached.nicknames.get(&member).cloned().unwrap_or_default());
        for token in gone {
            if !attached
                .former_tokens
                .iter()
                .any(|(m, t)| *m == member && t.eq_ignore_ascii_case(&token))
            {
                attached.former_tokens.push((member, token));
            }
        }
        let key = removed
            .harness_id
            .clone()
            .map(|h| (h, removed.model.clone()));
        if let Some(key) = key.clone() {
            // Block a same-key re-add until the roster file removal completes,
            // so a delayed removal cannot erase a later re-add's persisted entry.
            attached.adding.insert(key.clone());
        }
        self.workspace.agents.retain(|a| a.id != id);
        let core = attached.link.core.clone();
        let project = attached.link.open.as_ref().map(|o| o.project.id.clone());
        let path = attached.link.agents_path.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            // Revoke in core without waiting for roster-file I/O: Agent Status
            // already hides the member, and blocking revocation on the file lock
            // or slow storage would leave an authorized session live.
            let file_task = key.clone().map(|(harness, model)| {
                let bg_path = path.clone();
                cx.background_executor().spawn(async move {
                    agents_file::remove_member(&bg_path, &harness, model.as_deref())
                })
            });
            if let Some(project) = project
                && let Err(e) = core.remove_member(&project, member).await
            {
                this.update(cx, |store, cx| {
                    store.system_note(&format!("Could not remove that member: {e}"), cx)
                })
                .ok();
            }
            // Keep the same-key add guard until file removal settles, so a
            // delayed delete cannot erase a re-add's persisted entry.
            if let Some(task) = file_task
                && let Err(e) = task.await
            {
                crate::debug::log(
                    crate::debug::Level::Error,
                    "config",
                    format!("could not update the members in {}: {e}", path.display()),
                );
            }
            if let Some(key) = key {
                this.update(cx, |store, _| {
                    store.done_adding(&key);
                })
                .ok();
            }
        })
        .detach();
    }

    /// Reads every linked agent's nicknames from core.
    fn load_nicknames(&mut self, cx: &mut Context<Self>) {
        let Some((generation, project)) = self.core.as_ref().and_then(|a| {
            a.link
                .open
                .as_ref()
                .map(|o| (a.generation, o.project.id.clone()))
        }) else {
            return;
        };
        self.load_nicknames_for(generation, project, cx);
    }

    fn load_nicknames_for(
        &mut self,
        generation: u64,
        project: ct::ProjectId,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = &self.core else {
            return;
        };
        let core = attached.link.core.clone();
        let mut members: Vec<ct::MemberId> =
            attached.link.agents.iter().map(|a| a.member).collect();
        // The human's display name is a nickname too, for highlighting.
        if let Some(human) = attached.link.human
            && !members.contains(&human)
        {
            members.push(human);
        }
        cx.spawn(async move |this, cx| {
            let mut all = HashMap::new();
            for m in members {
                if let Ok(list) = core.nicknames(m).await
                    && !list.is_empty()
                {
                    all.insert(m, list);
                }
            }
            this.update(cx, |store, cx| {
                if !store.is_current_generation(generation) {
                    return;
                }
                let Some(a) = &mut store.core else {
                    return;
                };
                if a.generation != generation
                    || a.link.open.as_ref().is_none_or(|o| o.project.id != project)
                {
                    return;
                }
                a.nicknames = all;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Holds a live message while a switched-to project's history loads.
    /// False when not holding: apply it now.
    fn hold_live_message(&mut self, message: &ct::Message) -> bool {
        match self.core.as_mut().and_then(|a| a.held_live.as_mut()) {
            Some(held) => {
                held.push(message.clone());
                true
            }
            None => false,
        }
    }

    /// Stops holding live messages and applies those held, in sequence
    /// order, after the history that was loading. True if any were applied.
    fn release_held_live(&mut self, cx: &mut impl EventSink) -> bool {
        let Some(mut held) = self.core.as_mut().and_then(|a| a.held_live.take()) else {
            return false;
        };
        held.sort_by_key(|m| m.seq);
        let any = !held.is_empty();
        for m in held {
            self.apply_core_event(CoreEvent::Message(m), cx);
        }
        any
    }

    /// Applies a loaded status snapshot through the live-event path, so the
    /// sidebar's agents get the aggregated state and presence, not just the
    /// cache. A key a live event already set since the swap reset is newer
    /// than the snapshot and is kept.
    fn apply_status_snapshot(
        &mut self,
        statuses: impl IntoIterator<Item = chaos_core::engine::AgentStatus>,
        cx: &mut impl EventSink,
    ) {
        for status in statuses {
            let live = self.core.as_ref().is_some_and(|a| {
                a.agent_statuses
                    .contains_key(&(status.agent, status.channel))
            });
            if !live {
                self.apply_core_event(CoreEvent::Agent(status), cx);
            }
        }
    }

    /// Loads current agent statuses from core for every channel in the new
    /// project after a project swap (STRM-811). Without this, agents that are
    /// working in the new project incorrectly appear as Sleeping because
    /// agent_statuses is cleared during the swap. Every channel is polled so the
    /// sidebar's per-chat working indicator is right immediately (STRM-760).
    fn load_agent_statuses_for(
        &mut self,
        generation: u64,
        project: ct::ProjectId,
        channels: Vec<ct::ChannelId>,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = &self.core else {
            return;
        };
        let core = attached.link.core.clone();
        let agents: Vec<ct::MemberId> = attached.link.agents.iter().map(|a| a.member).collect();
        // A member removed (and possibly re-added) while these statuses are
        // being polled invalidates any observation taken before that change.
        let versions = attached.member_versions.clone();
        cx.spawn(async move |this, cx| {
            let mut statuses = HashMap::new();
            for agent in agents {
                for channel in &channels {
                    if let Ok(status) = core.status(agent, *channel).await {
                        statuses.insert((agent, *channel), status);
                    }
                }
            }
            this.update(cx, |store, cx| {
                if !store.is_current_generation(generation) {
                    return;
                }
                let Some(a) = store.core.as_ref() else {
                    return;
                };
                if a.generation != generation
                    || a.link.open.as_ref().is_none_or(|o| o.project.id != project)
                {
                    return;
                }
                let fresh: Vec<_> = statuses
                    .into_iter()
                    .filter(|(agent, _)| {
                        observation_is_current(&a.member_versions, &versions, agent.0)
                    })
                    .map(|(_, s)| s)
                    .collect();
                store.apply_status_snapshot(fresh, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// An Agent Status agent's nicknames (empty without core or when it has
    /// none).
    pub fn agent_nicknames(&self, id: Id) -> Vec<Arc<str>> {
        let Some(attached) = &self.core else {
            return Vec::new();
        };
        attached
            .link
            .agents
            .iter()
            .find(|a| agent_id(a.member) == id)
            .and_then(|a| attached.nicknames.get(&a.member).cloned())
            .unwrap_or_default()
    }

    /// Reads the open project's removed agents' `@tokens` from core.
    fn load_former_project_agents(&mut self, cx: &mut Context<Self>) {
        let Some((generation, project)) = self.core.as_ref().and_then(|a| {
            a.link
                .open
                .as_ref()
                .map(|o| (a.generation, o.project.id.clone()))
        }) else {
            return;
        };
        self.load_former_project_agents_for(generation, project, cx);
    }

    fn load_former_project_agents_for(
        &mut self,
        generation: u64,
        project: ct::ProjectId,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = &self.core else {
            return;
        };
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            let Ok(tokens) = core.former_project_agent_mention_tokens(&project).await else {
                return;
            };
            this.update(cx, |store, cx| {
                if !store.is_current_generation(generation) {
                    return;
                }
                let Some(a) = &mut store.core else {
                    return;
                };
                if a.generation != generation
                    || a.link.open.as_ref().is_none_or(|o| o.project.id != project)
                {
                    return;
                }
                // Keep any removed this session that core's answer predates.
                for (m, t) in tokens {
                    if !a
                        .former_tokens
                        .iter()
                        .any(|(fm, ft)| *fm == m && ft.eq_ignore_ascii_case(&t))
                    {
                        a.former_tokens.push((m, t));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// True when `@token` (as typed, without `@`) names an agent that was in
    /// the open project and has been removed from it: the chat draws it as
    /// `@previous-agent` (STRM-561). Agents are invited to a project, not a
    /// channel. A linked agent's handle or nickname never is, nor is an
    /// agent that was never in this project (its mention stays as typed and
    /// wakes nobody), a human, `@everyone`/`@all` or a typo.
    pub fn is_former_project_agent_mention(&self, token: &str) -> bool {
        let Some(attached) = &self.core else {
            return false;
        };
        let agents = &attached.link.agents;
        former_project_agent_mention(
            token,
            |m| agents.iter().any(|a| a.member == m),
            agents.iter().map(|a| &a.handle).chain(
                agents
                    .iter()
                    .filter_map(|a| attached.nicknames.get(&a.member))
                    .flatten(),
            ),
            &attached.former_tokens,
        )
    }

    /// Previous human display names used for display-only mention rewriting.
    pub fn set_human_former_names(&mut self, names: Vec<String>) {
        self.human_former_names = names
            .into_iter()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .map(Arc::from)
            .collect();
        if let Some(attached) = &mut self.core {
            attached.human_former_names = self.human_former_names.clone();
        }
    }

    /// Hover card info for a mention identity (lowercased handle).
    pub fn mention_info(&self, identity: &str) -> Option<gpui::SharedString> {
        let id = identity.trim().to_ascii_lowercase();
        if id.is_empty() {
            return None;
        }
        let Some(attached) = &self.core else {
            return None;
        };
        if let Some(agent) = attached
            .link
            .agents
            .iter()
            .find(|a| a.handle.eq_ignore_ascii_case(&id))
        {
            let mut lines: Vec<String> = Vec::new();
            lines.push(format!("@{}", agent.handle));
            lines.push(agent.name.to_string());
            if let Some(h) = &agent.harness {
                lines.push(format!("Harness: {}", h));
            }
            if let Some(hid) = &agent.harness_id {
                lines.push(format!("Provider: {}", hid));
            }
            if let Some(model) = &agent.model {
                lines.push(format!("Model: {}", model));
            }

            return Some(gpui::SharedString::from(lines.join("\n")));
        }
        if let Some(handle) = attached.link.human_handle.as_ref()
            && handle.eq_ignore_ascii_case(&id)
        {
            let mut lines = vec![
                format!("@{}", handle),
                self.workspace.human_name.to_string(),
            ];
            lines.push("Human".to_string());
            return Some(gpui::SharedString::from(lines.join("\n")));
        }
        None
    }

    /// Text as the chat draws it, with mentions of agents removed from this
    /// project rewritten to `@previous-agent` and old human display-name
    /// mentions rewritten to the current name (display-only, STRM-561).
    /// The stored text is untouched, so copy and reply still use what was typed.
    pub fn shown_text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let after_agents = model::mentions::rewrite_former_mentions(text, |token| {
            self.is_former_project_agent_mention(token)
        });
        self.rewrite_human_former_mentions(after_agents)
    }

    fn rewrite_human_former_mentions<'a>(&self, text: Cow<'a, str>) -> Cow<'a, str> {
        if self.human_former_names.is_empty() {
            return text;
        }
        let current = self.workspace.human_name.trim();
        let replacement = if current.is_empty() { "You" } else { current };
        let src = text.as_ref();
        let mut out = String::with_capacity(src.len());
        let mut changed = false;
        let mut prev: Option<char> = None;
        let mut chars = src.char_indices().peekable();
        let mut last = 0usize;
        while let Some((at, c)) = chars.next() {
            let starts = c == '@' && !prev.is_some_and(|p| p.is_alphanumeric() || p == '_');
            prev = Some(c);
            if !starts {
                continue;
            }
            let start = at + c.len_utf8();
            let mut end = start;
            while let Some(&(i, d)) = chars.peek() {
                if d.is_alphanumeric() || matches!(d, '_' | '-' | '.') {
                    end = i + d.len_utf8();
                    prev = Some(d);
                    chars.next();
                } else {
                    break;
                }
            }
            let raw = &src[start..end];
            let token = raw.trim_end_matches('.');
            if token.is_empty() {
                continue;
            }
            let matched = self
                .human_former_names
                .iter()
                .any(|n| n.eq_ignore_ascii_case(token));
            if !matched {
                continue;
            }
            out.push_str(&src[last..at]);
            out.push('@');
            out.push_str(replacement);
            out.push_str(&raw[token.len()..]);
            last = end;
            changed = true;
        }
        if !changed {
            return text;
        }
        out.push_str(&src[last..]);
        Cow::Owned(out)
    }

    /// Every linked agent's nicknames, for Settings. `None` without core.
    pub fn nicknames(&self) -> Option<NicknamesSetting> {
        let attached = self.core.as_ref()?;
        Some(NicknamesSetting {
            members: attached
                .link
                .agents
                .iter()
                .map(|a| {
                    (
                        a.handle.clone(),
                        attached
                            .nicknames
                            .get(&a.member)
                            .cloned()
                            .unwrap_or_default(),
                    )
                })
                .collect(),
            error: attached.nicknames_error.clone(),
        })
    }

    /// Current project members that can be @-mentioned: linked agents with
    /// their handles, names and nicknames. Removed agents are not offered.
    pub fn mention_candidates(&self) -> Vec<MentionCandidate> {
        let Some(attached) = &self.core else {
            return Vec::new();
        };
        attached
            .link
            .agents
            .iter()
            .map(|a| MentionCandidate {
                handle: a.handle.clone(),
                name: crate::agents::display_model_label(
                    a.harness_id.as_deref(),
                    a.model.as_deref(),
                    &a.name,
                ),
                nicknames: attached
                    .nicknames
                    .get(&a.member)
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect()
    }

    /// Members whose `@handle` is highlighted in rendered messages and the
    /// composer: linked agents plus the local human. The human is left out of
    /// [`ChatStore::mention_candidates`] so the suggestion list never offers
    /// people their own handle (STRM-685 follow-up).
    pub fn highlight_members(&self) -> Vec<MentionCandidate> {
        let mut members = self.mention_candidates();
        if let Some(attached) = &self.core
            && let Some(handle) = attached.link.human_handle.clone()
            && !members.iter().any(|m| m.handle == handle)
        {
            members.push(MentionCandidate {
                name: handle.clone(),
                handle,
                // The display name is a nickname in core, so `@name` is
                // highlighted like `@handle` (STRM-644 follow-up).
                nicknames: attached
                    .link
                    .human
                    .and_then(|id| attached.nicknames.get(&id).cloned())
                    .unwrap_or_default(),
            });
        }
        members
    }

    /// Slash commands available to the composer (STRM-590). They are human
    /// app commands backed by the same audited writes as Settings; agents and
    /// MCP have no slash-command surface.
    pub fn slash_command_candidates(&self) -> Vec<SlashCommandCandidate> {
        SLASH_COMMANDS
            .iter()
            .map(|(name, description, hint)| SlashCommandCandidate {
                name: Arc::from(*name),
                description: Arc::from(*description),
                argument_hint: (*hint).map(Arc::from),
            })
            .collect()
    }

    /// Runs a slash-command invocation from the composer (STRM-590). Returns
    /// true when the name is one of our commands (even if it reports an error
    /// toast); false leaves the text to be posted as an ordinary message (so
    /// a message starting with a path like `/tmp/...` is never swallowed).
    pub fn dispatch_slash_command(
        &mut self,
        invocation: SlashCommandInvocation,
        cx: &mut Context<Self>,
    ) -> bool {
        let name = invocation.name.as_ref();
        let args = invocation.arguments.trim();
        let no_args = |this: &mut Self, cx: &mut Context<Self>| {
            this.slash_notice(false, format!("/{name} does not take arguments"), cx);
        };
        match name {
            "help" => {
                if args.is_empty() {
                    let help = slash_command_help(&self.slash_command_candidates());
                    self.slash_notice(true, help, cx);
                } else {
                    no_args(self, cx);
                }
                true
            }
            "mode" if args.is_empty() => {
                let message = match self.project_execution_mode() {
                    Some(Some(mode)) => format!(
                        "Project execution mode: {} (set by the project override)",
                        mode.label()
                    ),
                    Some(None) => {
                        "Project execution mode: Ask all (default; no project override)".to_string()
                    }
                    None => "Project execution mode is not loaded yet; /mode <preset> sets one."
                        .to_string(),
                };
                self.slash_notice(true, message, cx);
                true
            }
            "mode" => {
                let preset = args.to_ascii_lowercase();
                if !matches!(
                    preset.as_str(),
                    "ask-all" | "accept-edits" | "yolo" | "default"
                ) {
                    self.slash_notice(
                        false,
                        "usage: /mode <ask-all|accept-edits|yolo|default>",
                        cx,
                    );
                    return true;
                }
                self.apply_mode_preset(preset, true, cx);
                true
            }
            "yolo" | "accept-edits" | "ask-all" => {
                if !args.is_empty() {
                    no_args(self, cx);
                    return true;
                }
                self.apply_mode_preset(name.to_string(), true, cx);
                true
            }
            _ => false,
        }
    }

    /// The open project's own execution-mode override: `None` when core, an
    /// open project, or the override snapshot is not loaded yet; the inner
    /// `None` means loaded and no project override.
    fn project_execution_mode(&self) -> Option<Option<ExecutionMode>> {
        let attached = self.core.as_ref()?;
        let project = attached.link.open.as_ref()?.project.id.as_str();
        let overrides = attached.mode_overrides.as_ref()?;
        Some(
            overrides
                .iter()
                .find(|o| o.scope == ModeScope::Project && o.scope_id == project)
                .map(|o| o.mode),
        )
    }

    fn slash_notice(&mut self, ok: bool, message: impl Into<Arc<str>>, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::SlashCommandResult {
            ok,
            message: message.into(),
        });
        cx.notify();
    }

    /// Applies the Settings nickname field (`@handle cody -cx`; see
    /// [`parse_nickname_input`]) to that agent, in order. Core validates
    /// each one (a mention token, not @everyone/@all, nobody's handle or nickname
    /// yet); the first refusal stops the rest and is kept for the pane to
    /// show. Returns whether anything was started.
    pub fn edit_nicknames(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let Some(attached) = &mut self.core else {
            return false;
        };
        let Some((handle, edits)) = parse_nickname_input(text) else {
            attached.nicknames_error = Some(Arc::from(
                "Start with the agent's @handle, e.g. @codex cody",
            ));
            cx.notify();
            return false;
        };
        if edits.is_empty() {
            return false;
        }
        let Some(member) = attached
            .link
            .agents
            .iter()
            .find(|a| a.handle.eq_ignore_ascii_case(&handle))
            .map(|a| a.member)
        else {
            attached.nicknames_error = Some(Arc::from(format!(
                "@{handle} isn't an agent in this project"
            )));
            cx.notify();
            return false;
        };
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            let mut now: Option<Vec<Arc<str>>> = None;
            let mut error: Option<String> = None;
            for edit in edits {
                let result = match &edit {
                    NicknameEdit::Add(n) => core.add_nickname(member, n).await,
                    NicknameEdit::Remove(n) => core.remove_nickname(member, n).await,
                };
                match result {
                    Ok(list) => now = Some(list),
                    Err(e) => {
                        error = Some(e);
                        break;
                    }
                }
            }
            this.update(cx, |store, cx| {
                let Some(a) = &mut store.core else {
                    return;
                };
                if let Some(list) = now {
                    if list.is_empty() {
                        a.nicknames.remove(&member);
                    } else {
                        a.nicknames.insert(member, list);
                    }
                }
                a.nicknames_error = error.map(Arc::from);
                cx.notify();
            })
            .ok();
        })
        .detach();
        true
    }

    /// Roster model members' own ping-answer lists, for Settings. `None`
    /// without core.
    pub fn member_ping_answers(&self) -> Option<MemberPingAnswers> {
        let attached = self.core.as_ref()?;
        Some(MemberPingAnswers {
            members: attached
                .link
                .agents
                .iter()
                .filter(|a| a.removable)
                .map(|a| {
                    (
                        a.handle.clone(),
                        attached.member_ping_answers.get(&a.member).cloned(),
                    )
                })
                .collect(),
            error: attached.member_ping_answers_error.clone(),
        })
    }

    /// Saves the Settings member field (`@handle ✅ 👍`, `@handle default`;
    /// see [`parse_member_ping_answers_input`]) as that roster member's own
    /// list. Core validates it like the project setting; a refusal is kept
    /// for the pane to show. Returns whether a save was started.
    pub fn set_member_ping_answers(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let Some(attached) = &mut self.core else {
            return false;
        };
        let Some((handle, input)) = parse_member_ping_answers_input(text) else {
            attached.member_ping_answers_error = Some(Arc::from(
                "Start with the member's @handle, e.g. @codex ✅ 👍",
            ));
            cx.notify();
            return false;
        };
        let entries = match input {
            PingAnswersInput::Nothing => return false,
            PingAnswersInput::Reset => None,
            PingAnswersInput::Entries(e) => Some(e),
        };
        let Some(member) = attached
            .link
            .agents
            .iter()
            .find(|a| a.removable && a.handle.eq_ignore_ascii_case(&handle))
            .map(|a| a.member)
        else {
            attached.member_ping_answers_error = Some(Arc::from(format!(
                "@{handle} isn't a roster member here (an agents.json agent sets ping_answer_reactions in that file)"
            )));
            cx.notify();
            return false;
        };
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            let result = core.set_member_ping_answer_reactions(member, entries).await;
            this.update(cx, |store, cx| {
                let Some(a) = &mut store.core else {
                    return;
                };
                match result {
                    Ok(Some(list)) => {
                        a.member_ping_answers.insert(member, list);
                        a.member_ping_answers_error = None;
                    }
                    Ok(None) => {
                        a.member_ping_answers.remove(&member);
                        a.member_ping_answers_error = None;
                    }
                    Err(e) => a.member_ping_answers_error = Some(Arc::from(e)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        true
    }

    /// Saves the Settings field (see [`parse_ping_answers_input`]) as the
    /// open project's ping-answer list. Core validates it; a refusal is kept
    /// for the pane to show, and the old list stays. Returns whether a save
    /// was started (blank input does nothing).
    pub fn set_ping_answers(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let Some(attached) = &mut self.core else {
            return false;
        };
        let Some(project) = attached.link.open.as_ref().map(|o| o.project.id.clone()) else {
            return false;
        };
        let entries = match parse_ping_answers_input(text) {
            PingAnswersInput::Nothing => return false,
            PingAnswersInput::Reset => None,
            PingAnswersInput::Entries(e) => Some(e),
        };
        let reset = entries.is_none();
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            let result = core.set_ping_answer_reactions(project, entries).await;
            this.update(cx, |store, cx| {
                let Some(a) = &mut store.core else {
                    return;
                };
                match result {
                    Ok(list) => {
                        a.ping_answers = (!reset).then_some(list);
                        a.ping_answers_error = None;
                    }
                    Err(e) => a.ping_answers_error = Some(Arc::from(e)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        true
    }

    /// Shows `open` as the workspace's project: header, picker and channels.
    /// Project-scoped UI state is replaced atomically: previous channel logs and
    /// selection are dropped so nothing from the prior project can leak into this one.
    /// Every shown channel starts with an empty log (history reloads), and #main is
    /// selected. Returns #main's app id.
    fn show_project(&mut self, open: &OpenProject, folder: &Path, cx: &mut Context<Self>) -> Id {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let shown_path = |root: Option<&str>| {
            root.map(|r| Arc::from(project::display_path(Path::new(r), home.as_deref())))
        };
        let p = &open.project;
        let path = shown_path(p.root_path.as_deref())
            .or_else(|| Some(Arc::from(project::display_path(folder, home.as_deref()))));
        self.workspace.project = model::Project {
            id: Id(0),
            name: p.name.clone(),
            emoji: Arc::from(monogram(&p.name)),
            path,
        };
        self.workspace.projects = open
            .all
            .iter()
            .map(|q| ProjectEntry {
                name: q.name.clone(),
                path: shown_path(q.root_path.as_deref()),
                current: q.id == p.id,
            })
            .collect();
        self.workspace.channels = open
            .channels
            .iter()
            .map(|c| model::Channel {
                id: channel_id(c.id),
                name: c.name.clone(),
                ordinal: Some(c.ordinal),
                linear_issue: None,
                unread: false,
                unread_mentions: false,
                project_wide: c.id == open.main.id,
            })
            .collect();
        // Atomic project-context swap for channel state: drop all previous logs and
        // create fresh empty logs only for the new project's channels.
        self.logs.clear();
        self.baselines.clear();
        self.brand_cache.clear();
        for c in &self.workspace.channels {
            self.logs.insert(c.id, ChannelLog::default());
        }
        let main = channel_id(open.main.id);
        self.selected = main;
        cx.emit(StoreEvent::Selected);
        cx.notify();
        main
    }

    /// The project-identity question to put in the pane, if one is waiting.
    pub fn pending_identity(&self) -> Option<PaneContent> {
        let c = self.core.as_ref()?.confirm.as_ref()?;
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        Some(PaneContent::ProjectIdentity(ProjectQuestion {
            kind: match &c.question {
                Question::Changed => ProjectQuestionKind::Changed,
                Question::CopiedFrom { root } => ProjectQuestionKind::CopiedFrom(Arc::from(
                    project::display_path(Path::new(root), home.as_deref()),
                )),
                Question::Imported => ProjectQuestionKind::Imported,
            },
            current: Arc::from(c.current.name.as_str()),
            proposed: Arc::from(c.proposed.name.as_str()),
            proposed_id: Arc::from(c.proposed.id.as_str()),
        }))
    }

    /// The oldest provider permission request awaiting a user decision.
    pub fn pending_approval(&self) -> Option<PaneContent> {
        let attached = self.core.as_ref()?;
        let request = attached.pending_approvals.first()?;
        let agent = attached
            .link
            .agents
            .iter()
            .find(|agent| agent.member == request.agent)
            .map_or_else(|| Arc::from("Agent"), |agent| agent.name.clone());
        let choices = card_choices(request)
            .into_iter()
            .map(|choice| ApprovalChoice {
                id: choice.id,
                label: choice.label,
            })
            .collect();
        let (project, channel) = self.approval_source(request.channel);
        Some(PaneContent::Approval(ApprovalQuestion {
            id: Arc::from(request.cc_request_id.as_str()),
            agent,
            action: request.operation.action.clone(),
            project,
            channel,
            tool: request.operation.tool_name.clone(),
            step: exact_step(request).map(Arc::from),
            summary: request.operation.summary.clone(),
            arguments: request
                .operation
                .arguments
                .as_ref()
                .map(|value| Arc::from(value.to_string())),
            grantable: request.grantable,
            choices,
        }))
    }

    /// Resolve or cancel the approval currently shown in the pane.
    pub fn answer_approval(
        &mut self,
        request_id: &str,
        choice: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let id = ApprovalId::from(request_id);
        let Some(attached) = self.core.as_ref() else {
            return;
        };
        if !attached
            .pending_approvals
            .iter()
            .any(|pending| pending.cc_request_id == id)
        {
            return;
        }
        let core = attached.link.core.clone();
        let result = match choice {
            Some(choice) => core.resolve_approval(&id, choice),
            None => core.cancel_approval(&id),
        };
        match result {
            Ok(()) => {
                if let Some(attached) = &mut self.core {
                    attached
                        .pending_approvals
                        .retain(|pending| pending.cc_request_id != id);
                }
                cx.notify();
            }
            Err(error) => self.system_note(&format!("Could not resolve approval: {error}"), cx),
        }
    }

    /// The user's answer to the identity question. Nothing about the folder's
    /// project changed before this.
    pub fn answer_identity(&mut self, answer: &PaneActionKind, cx: &mut Context<Self>) {
        let Some(attached) = &mut self.core else {
            return;
        };
        let Some(confirm) = attached.confirm.take() else {
            return;
        };
        match answer {
            // Stay, and make the file name what is open so it stops asking.
            // For the import question this is "Start fresh".
            PaneActionKind::KeepProject => agents::keep(&attached.link.folder, &confirm.current),
            // Open what the file names; the file already says so. A copy's
            // separate project was only a placeholder: it goes if still empty.
            PaneActionKind::UseProposedProject => {
                let forget = match confirm.question {
                    Question::CopiedFrom { .. } => Some(confirm.current.id.clone()),
                    _ => None,
                };
                self.switch_to(Switch::Open(confirm.proposed, false), forget, cx)
            }
            PaneActionKind::NewProject => {
                let target = Target {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: confirm.proposed.name,
                };
                self.switch_to(Switch::Open(target, true), None, cx);
            }
            // Give this folder the pre-project history; the fresh project
            // opened meanwhile goes if nothing was said in it.
            PaneActionKind::AdoptImported if confirm.question == Question::Imported => {
                let forget = Some(confirm.current.id.clone());
                self.switch_to(Switch::Adopt(confirm.proposed), forget, cx)
            }
            _ => attached.confirm = Some(confirm),
        }
    }

    /// Surfaces the project-delete confirm pane (STRM-952). Called when the
    /// user triggers a delete from the UI (sidebar project rows). Shows a
    /// confirm dialog; on confirm, calls `core.delete_project` and cleans up
    /// recents.
    pub fn request_delete_project(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let Some(attached) = self.core.as_ref() else {
            return;
        };
        let Some(open) = attached.link.open.as_ref() else {
            return;
        };
        // Find the project in the catalog.
        let Some(project) = open.all.iter().find(|p| p.id.as_str() == project_id) else {
            return;
        };
        // Count projects for the last-project guard.
        let is_last = open.all.len() <= 1;
        let question = model::ProjectDeleteQuestion {
            name: project.name.clone(),
            project_id: Arc::from(project_id),
            is_last,
        };
        let pane = PaneContent::ProjectDelete(question);
        cx.emit(StoreEvent::PaneRequested(pane));
        cx.notify();
    }

    /// Confirms deletion of a project (STRM-952). Called from the confirm
    /// pane's "Delete project" action. Calls core.delete_project, cleans up
    /// recents, and if the deleted project was open, transitions to the
    /// no-project state. A deletion that committed but failed post-commit
    /// directory cleanup still reconciles the UI and surfaces the cleanup
    /// error.
    pub fn confirm_delete_project(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let Some(attached) = self.core.as_ref() else {
            return;
        };
        let core = attached.link.core.clone();
        let Some(project_id_owned) = chaos_core::types::ProjectId::parse(project_id) else {
            cx.emit(StoreEvent::ActionFailed {
                title: Arc::from("Could not delete project"),
                body: Arc::from("Invalid project id."),
            });
            cx.notify();
            return;
        };
        let was_open = attached
            .link
            .open
            .as_ref()
            .is_some_and(|o| o.project.id.as_str() == project_id);
        let data = self.data_dir.clone();
        let project_id_owned_str: String = project_id.to_string();

        cx.spawn(async move |this, cx| {
            let result = core.delete_project(project_id_owned).await;
            this.update(cx, |store, cx| {
                let (deleted, cleanup_error) = match result {
                    Ok(DeleteProjectOutcome::Deleted) => (true, None),
                    Ok(DeleteProjectOutcome::DeletedWithCleanupError(err)) => (true, Some(err)),
                    Ok(DeleteProjectOutcome::NotFound) => {
                        cx.emit(StoreEvent::ActionFailed {
                            title: Arc::from("Could not delete project"),
                            body: Arc::from("Project was not found."),
                        });
                        (false, None)
                    }
                    Err(err) => {
                        cx.emit(StoreEvent::ActionFailed {
                            title: Arc::from("Could not delete project"),
                            body: Arc::from(err),
                        });
                        (false, None)
                    }
                };
                if deleted {
                    // The catalog deletion committed (possibly with a
                    // post-commit cleanup error): reconcile the UI even if
                    // the data directory could not be removed.
                    let mut rec = recents::load(&data);
                    rec.remove(&project_id_owned_str);
                    let _ = recents::save(&data, &rec);

                    if was_open {
                        // The deleted project was open: take the attached
                        // link, clear its open project, and re-attach as
                        // no-project so the catalog is shown.
                        if let Some(mut attached) = store.core.take() {
                            attached.link.open = None;
                            attached.link.confirm = None;
                            attached.link.human = None;
                            attached.link.agents = Vec::new();
                            attached.link.dormant = Vec::new();
                            store.attach_core(attached.link, cx);
                        }
                    }
                    store.refresh_chats(cx);
                    if let Some(err) = cleanup_error {
                        cx.emit(StoreEvent::ActionFailed {
                            title: Arc::from("Project deleted, but its data was not cleaned up"),
                            body: Arc::from(err),
                        });
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Surfaces the project-archive confirm pane (STRM-951). Called when the
    /// user triggers an archive from the UI (sidebar project rows). On
    /// confirm, calls `core.archive_project` and cleans up recents.
    pub fn request_archive_project(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let Some(attached) = self.core.as_ref() else {
            return;
        };
        let Some(open) = attached.link.open.as_ref() else {
            return;
        };
        // Find the project in the catalog.
        let Some(project) = open.all.iter().find(|p| p.id.as_str() == project_id) else {
            return;
        };
        let question = model::ProjectArchiveQuestion {
            name: project.name.clone(),
            project_id: Arc::from(project_id),
        };
        let pane = PaneContent::ProjectArchive(question);
        cx.emit(StoreEvent::PaneRequested(pane));
        cx.notify();
    }

    /// Confirms archiving of a project (STRM-951). Calls core.archive_project,
    /// cleans up recents (an archived project is hidden, so it must not be
    /// the one restored on next launch), and if the archived project was
    /// open, transitions to the no-project state. The DB and its history
    /// stay; the project returns via the Archived section or by reopening
    /// its folder.
    pub fn confirm_archive_project(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let Some(attached) = self.core.as_ref() else {
            return;
        };
        let core = attached.link.core.clone();
        let Some(project_id_owned) = ct::ProjectId::parse(project_id) else {
            return;
        };
        let was_open = attached
            .link
            .open
            .as_ref()
            .is_some_and(|o| o.project.id.as_str() == project_id);
        let data = self.data_dir.clone();
        let project_id_owned_str: String = project_id.to_string();

        cx.spawn(async move |this, cx| {
            let result = core.archive_project(project_id_owned).await;
            this.update(cx, |store, cx| {
                if let Ok(true) = result {
                    let mut rec = recents::load(&data);
                    rec.remove(&project_id_owned_str);
                    let _ = recents::save(&data, &rec);

                    if was_open {
                        // The archived project was open: re-attach as
                        // no-project so the catalog is shown.
                        if let Some(mut attached) = store.core.take() {
                            attached.link.open = None;
                            attached.link.confirm = None;
                            attached.link.human = None;
                            attached.link.agents = Vec::new();
                            attached.link.dormant = Vec::new();
                            store.attach_core(attached.link, cx);
                        }
                    }
                    store.refresh_chats(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Unarchives one individually archived room (STRM-1106): clears the
    /// chat's `archived_at` without touching the project. Called from the
    /// Archived section of the sidebar; no confirm needed.
    pub fn unarchive_chat(&mut self, project_id: &str, channel: Id, cx: &mut Context<Self>) {
        let Some(link) = self
            .core
            .as_ref()
            .map(|a| &a.link)
            .or(self.no_project_core.as_ref())
        else {
            return;
        };
        let core = link.core.clone();
        let Some(project_id_owned) = ct::ProjectId::parse(project_id) else {
            return;
        };
        let channel_owned = ct::ChannelId(channel.0.into());
        cx.spawn(async move |this, cx| {
            let result = core.unarchive_chat(project_id_owned, channel_owned).await;
            this.update(cx, |store, cx| {
                if let Ok(true) = result {
                    store.refresh_chats(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Unarchives a project (STRM-951): restores it to the project lists.
    /// Called from the Archived section of the sidebar; no confirm needed.
    pub fn unarchive_project(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let Some(link) = self
            .core
            .as_ref()
            .map(|a| &a.link)
            .or(self.no_project_core.as_ref())
        else {
            return;
        };
        let core = link.core.clone();
        let Some(project_id_owned) = ct::ProjectId::parse(project_id) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = core.unarchive_project(project_id_owned).await;
            this.update(cx, |store, cx| {
                if let Ok(true) = result {
                    store.refresh_chats(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Opens another project in this folder, then deletes `forget` (the
    /// project that was open) if the switch left it empty and folderless.
    fn switch_to(&mut self, how: Switch, forget: Option<String>, cx: &mut Context<Self>) {
        let Some(attached) = &self.core else {
            return;
        };
        self.project_context.lifecycle = ProjectLifecycle::Switching;
        let link = &attached.link;
        let core = link.core.clone();
        let folder = link.folder.clone();
        let members = link
            .human
            .into_iter()
            .chain(link.agents.iter().map(|a| a.member))
            .collect();
        cx.spawn(async move |this, cx| {
            let opened = match how {
                Switch::Open(target, write_file) => {
                    agents::switch_project(core.clone(), folder, target, write_file, members).await
                }
                Switch::Adopt(target) => {
                    agents::adopt_import(core.clone(), folder, target, members).await
                }
            };
            let _ = match opened {
                Ok(open) => {
                    if let Some(id) = forget.filter(|id| *id != open.project.id.to_string()) {
                        agents::forget_placeholder(&core, &id).await;
                    }
                    // The picker re-reads projects so a forgotten one is gone.
                    // Archived projects (STRM-951) stay out of the picker.
                    let open = match core.projects().await {
                        Ok(all) => OpenProject {
                            all: all
                                .into_iter()
                                .filter(|p| p.archived_at.is_none())
                                .collect(),
                            ..open
                        },
                        Err(_) => open,
                    };
                    match this.update(cx, |store, cx| {
                        let out = store.opened(open, cx);
                        store.load_project_history(core.clone(), out.0, out.1, out.2.clone(), cx);
                        out
                    }) {
                        Ok(v) => v,
                        Err(_) => return,
                    }
                }
                Err(e) => {
                    this.update(cx, |store, cx| {
                        store.project_context.lifecycle = ProjectLifecycle::Open;
                        store.system_note(&format!("Could not open that project: {e}"), cx)
                    })
                    .ok();
                    return;
                }
            };
        })
        .detach();
    }

    /// Loads the newly opened project's #main history, reactions, receipts and
    /// member names in the background. Used after both a folder switch and a
    /// switch from the cross-project chat list. Every answer is dropped unless
    /// the generation and open project still match, so a fast second switch
    /// cannot leak the first project's history into the second.
    fn load_project_history(
        &mut self,
        core: chaos_core::host::Core,
        generation: u64,
        main: ct::ChannelId,
        project_id: String,
        cx: &mut Context<Self>,
    ) {
        self.load_claims_for(core.clone(), generation, main, project_id.clone(), cx);
        cx.spawn(async move |this, cx| {
            let history = core.history(main, 200).await;
            if history.is_err() {
                // No history to wait for: let held live messages through.
                this.update(cx, |store, cx| {
                    if store.is_current_generation(generation)
                        && store
                            .core
                            .as_ref()
                            .is_some_and(|a| a.generation == generation)
                        && store.release_held_live(cx)
                    {
                        store.mark_main_read(cx);
                    }
                })
                .ok();
            }
            let window_after = history
                .as_ref()
                .ok()
                .map(|h| h.first().map_or(0, |m| m.seq.saturating_sub(1)));
            if let Ok(history) = history {
                let after = window_after.unwrap_or(0);
                this.update(cx, |store, cx| {
                    if !store.is_current_generation(generation) {
                        return;
                    }
                    if store.core.as_ref().is_none_or(|a| {
                        a.generation != generation
                            || a.link
                                .open
                                .as_ref()
                                .is_none_or(|o| o.project.id.to_string() != project_id)
                    }) {
                        return;
                    }
                    for m in history {
                        store.apply_core_event(CoreEvent::Message(m), cx);
                    }
                    store.release_held_live(cx);
                    store.mark_main_read(cx);
                })
                .ok();
                if let Ok(reactions) = core.reactions(main, after).await {
                    this.update(cx, |store, cx| {
                        if !store.is_current_generation(generation) {
                            return;
                        }
                        if store.core.as_ref().is_none_or(|a| {
                            a.generation != generation
                                || a.link
                                    .open
                                    .as_ref()
                                    .is_none_or(|o| o.project.id.to_string() != project_id)
                        }) {
                            return;
                        }
                        store.load_reactions(reactions, cx)
                    })
                    .ok();
                }
            }
            if let Ok(receipts) = core.receipts(main).await {
                this.update(cx, |store, cx| {
                    if !store.is_current_generation(generation) {
                        return;
                    }
                    if store.core.as_ref().is_none_or(|a| {
                        a.generation != generation
                            || a.link
                                .open
                                .as_ref()
                                .is_none_or(|o| o.project.id.to_string() != project_id)
                    }) {
                        return;
                    }
                    for r in receipts {
                        store.apply_core_event(CoreEvent::Read(r), cx);
                    }
                })
                .ok();
            }
            let _ = this.update(cx, |store, _| {
                if !store.is_current_generation(generation) {
                    return;
                }
                if let Some(a) = &mut store.core
                    && a.generation == generation
                    && a.link
                        .open
                        .as_ref()
                        .is_some_and(|o| o.project.id.to_string() == project_id)
                {
                    a.pin_snapshot_inflight = true;
                    a.buffered_pin_changes.clear();
                }
            });

            let pins = core.pins(main).await.ok();
            let pinned_messages = if let Some(ref pins) = pins {
                core.messages(main, pins.clone()).await.ok()
            } else {
                None
            };
            let outside_pinned: Vec<ct::MessageId> = match (&pinned_messages, window_after) {
                (Some(msgs), Some(after)) => msgs
                    .iter()
                    .filter(|m| m.seq <= after)
                    .map(|m| m.id)
                    .collect(),
                _ => pins.clone().unwrap_or_default(),
            };
            if !outside_pinned.is_empty()
                && let Ok(reactions) = core.reactions_for_messages(main, outside_pinned).await
            {
                let _ = this.update(cx, |store, cx| {
                    if !store.is_current_generation(generation) {
                        return;
                    }
                    if store.core.as_ref().is_none_or(|a| {
                        a.generation != generation
                            || a.link
                                .open
                                .as_ref()
                                .is_none_or(|o| o.project.id.to_string() != project_id)
                    }) {
                        return;
                    }
                    store.load_reactions(reactions, cx)
                });
            }

            this.update(cx, |store, cx| {
                if !store.is_current_generation(generation)
                    || store.core.as_ref().is_none_or(|a| {
                        a.generation != generation
                            || a.link
                                .open
                                .as_ref()
                                .is_none_or(|o| o.project.id.to_string() != project_id)
                    })
                {
                    // A newer attachment owns the pin snapshot state now; its
                    // buffer and in-flight flag are not this load's to clear.
                    return;
                }
                if let Some(ref msgs) = pinned_messages {
                    store.cache_pinned_messages(main, msgs.clone());
                }
                if let Some(pins) = pins {
                    store.finish_pin_snapshot(pins, cx);
                } else {
                    store.finish_pin_snapshot_failed(cx);
                }
            })
            .ok();
            if let Ok(members) = core.members(main).await {
                this.update(cx, |store, _| {
                    if !store.is_current_generation(generation) {
                        return;
                    }
                    if let Some(a) = &mut store.core {
                        // Only apply if this is still the active project's context.
                        if a.generation == generation
                            && a.link
                                .open
                                .as_ref()
                                .is_some_and(|o| o.project.id.to_string() == project_id)
                            && a.link.main() == Some(main)
                        {
                            a.names = members.into_iter().map(|m| (m.id, m.name)).collect();
                        }
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    /// A switch finished: show the new project.
    /// Project-scoped attached state is reset atomically with the UI swap so no
    /// agent/session/message/reaction/setting state from the previous project can
    /// leak into the new context. Bumps the project generation so stale async
    /// results from the previous context are ignored.
    fn opened(
        &mut self,
        open: OpenProject,
        cx: &mut Context<Self>,
    ) -> (u64, ct::ChannelId, String) {
        let Some(mut attached) = self.core.take() else {
            let generation = self.bump_project_generation();
            return (generation, ct::ChannelId(0), String::new());
        };
        let generation = self.bump_project_generation();
        let folder = attached.link.folder.clone();
        let location = open
            .project
            .root_path
            .as_deref()
            .map(Path::new)
            .unwrap_or(folder.as_path());
        self.project_context.identity = Some(open.project.id.clone());
        self.project_context.location.path = Some(project::root_key(location));
        self.project_context.lifecycle = ProjectLifecycle::Open;
        attached.generation = generation;
        attached.channel = self.show_project(&open, &folder, cx);
        attached.seen.clear();
        attached.by_seq.clear();
        attached.receipts.clear();
        attached.names.clear();
        attached.reactions.clear();
        // The old project's pins mean nothing in this one: a cached payload
        // carries its old channel's seq, which must never enter this
        // project's log or receipt index.
        attached.pins.clear();
        attached.claims.clear();
        attached.claims_snapshot_inflight = true;
        attached.buffered_claim_events.clear();
        attached.pin_cache.clear();
        attached.buffered_pin_changes.clear();
        attached.pin_snapshot_inflight = false;
        attached.pin_payload_retries = 0;
        attached.reactions_live.clear();
        attached.max_applied_seq = None;
        attached.agent_statuses.clear();
        attached.confirm = None;
        attached.ping_answers = None;
        attached.ping_answers_error = None;
        attached.member_ping_answers.clear();
        attached.member_ping_answers_error = None;
        attached.protected_paths = None;
        attached.protected_paths_error = None;
        attached.approval_rules = None;
        attached.approval_rules_error = None;
        attached.nicknames.clear();
        attached.nicknames_error = None;
        attached.held_live = Some(Vec::new());
        // Agents removed from the last project mean nothing in this one.
        attached.former_tokens.clear();
        // Refresh workspace agent/member views for the new project context.
        self.workspace.agents = status_agents(&attached.link.agents);
        self.workspace.mentions.clear();
        let main = open.main.id;
        let project_id = open.project.id.clone();
        let channels: Vec<ct::ChannelId> = open.channels.iter().map(|c| c.id).collect();
        attached.link.open = Some(open);
        self.core = Some(attached);
        self.load_ping_answers_for(generation, project_id.clone(), cx);
        self.load_protected_paths_for(generation, project_id.clone(), cx);
        self.load_approval_rules(cx);
        self.load_nicknames_for(generation, project_id.clone(), cx);
        self.load_former_project_agents_for(generation, project_id.clone(), cx);
        self.load_agent_statuses_for(generation, project_id.clone(), channels, cx);
        self.restore_last_selected_channel(&project_id.to_string(), cx);
        self.persist_recents(None);
        self.refresh_chats(cx);
        (generation, main, project_id.to_string())
    }

    /// Folds one core event into the app's state.
    pub fn apply_core_event(&mut self, event: CoreEvent, cx: &mut impl EventSink) {
        if let CoreEvent::ApprovalRequested(request) = event {
            let Some(attached) = &mut self.core else {
                return;
            };
            if !attached
                .pending_approvals
                .iter()
                .any(|pending| pending.cc_request_id == request.cc_request_id)
            {
                let should_show = attached.pending_approvals.is_empty();
                attached.pending_approvals.push(*request);
                if should_show {
                    cx.emit(StoreEvent::ApprovalRequested);
                }
                cx.notify();
            }
            return;
        }
        if let CoreEvent::ApprovalOutcome(ref outcome) = event
            && let Some(attached) = &mut self.core
            && drop_pending_approval(&mut attached.pending_approvals, &outcome.cc_request_id)
        {
            // Removing a resolved request does not by itself refresh the pane;
            // tell it to show the next queued request or close.
            cx.emit(StoreEvent::ApprovalResolved);
            // Fall through so apply_core_event_state records the visible notice.
        }
        // Models has side effects (cache write, harness lookup) that need the
        // attached link; handle it separately.
        if let CoreEvent::Models { harness, models } = event {
            let Some(attached) = &self.core else { return };
            let found = attached.link.harness(&harness).map(|h| {
                (
                    h.preset.id,
                    h.version(),
                    attached.link.model_cache_dir.clone(),
                )
            });
            if let Some((id, version, dir)) = found
                && !models.is_empty()
            {
                let cached = CachedModels::new(id, &version, model_cache::now_secs(), &models);
                std::thread::spawn(move || {
                    if let Err(e) = model_cache::save(&dir, &cached) {
                        crate::debug::log(
                            crate::debug::Level::Error,
                            "models",
                            format!("could not cache the {id} models: {e}"),
                        );
                    }
                });
                if let Some(a) = &mut self.core {
                    a.stale.remove(id);
                }
                self.set_models(id, models, cx);
            }
            return;
        }

        let Some(attached_ref) = &self.core else {
            return;
        };
        let Some(main) = attached_ref.link.main() else {
            return;
        };
        let app_channel = attached_ref.channel;
        let human = attached_ref.link.human;
        let agents: Vec<ct::MemberId> = attached_ref.link.agents.iter().map(|a| a.member).collect();
        let agent_ids_snapshot = attached_ref.agent_ids.clone();
        let is_claim_event = match &event {
            CoreEvent::Claim { channel, .. } | CoreEvent::Review { channel, .. } => {
                *channel == main
            }
            CoreEvent::ReviewRequested(request) => request.channel == main,
            _ => false,
        };
        if is_claim_event {
            let Some(attached) = &mut self.core else {
                return;
            };
            if attached.claims_snapshot_inflight {
                attached.buffered_claim_events.push(event);
                return;
            }
            let rows = attached
                .claims
                .apply_event(&event)
                .and_then(|message| attached.seen.get(&message).copied())
                .into_iter()
                .collect();
            cx.emit(StoreEvent::Claims {
                channel: app_channel,
                rows,
            });
            cx.notify();
            return;
        }
        let Some(human) = human else {
            return;
        };
        if let Some(attached) = &mut self.core
            && attached.pin_snapshot_inflight
            && let CoreEvent::Pin {
                channel,
                message,
                pinned,
                ..
            } = &event
            && *channel == main
        {
            attached.buffered_pin_changes.push((*message, *pinned));
            return;
        }
        let (mut seen, mut by_seq, mut receipts, mut reactions, mut pins) = (
            std::mem::take(&mut self.core.as_mut().unwrap().seen),
            std::mem::take(&mut self.core.as_mut().unwrap().by_seq),
            std::mem::take(&mut self.core.as_mut().unwrap().receipts),
            std::mem::take(&mut self.core.as_mut().unwrap().reactions),
            std::mem::take(&mut self.core.as_mut().unwrap().pins),
        );
        self.apply_core_event_state(
            event,
            main,
            human,
            app_channel,
            &agents,
            &agent_ids_snapshot,
            &mut seen,
            &mut by_seq,
            &mut receipts,
            &mut reactions,
            &mut pins,
            cx,
        );
        if let Some(attached) = &mut self.core {
            attached.seen = seen;
            attached.by_seq = by_seq;
            attached.receipts = receipts;
            attached.reactions = reactions;
            attached.pins = pins;
        }
    }

    /// UI-free core of [`apply_core_event`] for message/read/reaction/agent and
    /// approval-outcome events. Mutates the provided state and app/channel/log
    /// state on `self`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_core_event_state(
        &mut self,
        event: CoreEvent,
        main: ct::ChannelId,
        human: ct::MemberId,
        app_channel: Id,
        agents: &[ct::MemberId],
        agent_ids: &HashSet<ct::MemberId>,
        seen: &mut HashMap<ct::MessageId, usize>,
        by_seq: &mut BTreeMap<ct::Seq, usize>,
        receipts: &mut HashMap<ct::MemberId, ct::Receipt>,
        reactions: &mut HashMap<ct::MessageId, Vec<ct::Reaction>>,
        pins: &mut Vec<ct::MessageId>,
        cx: &mut impl EventSink,
    ) {
        match event {
            CoreEvent::Message(m) => {
                // Advance the watermark before the seen check so that
                // messages already in `seen` still advance the applied seq.
                if m.channel == main
                    && let Some(a) = self.core.as_mut()
                {
                    a.max_applied_seq = Some(a.max_applied_seq.map_or(m.seq, |s| s.max(m.seq)));
                }
                if m.channel != main || seen.contains_key(&m.id) {
                    return;
                }
                let is_linked_agent = m.author.is_some_and(|id| agents.contains(&id));
                let known_agent = m.author.is_some_and(|id| agent_ids.contains(&id));
                let author = match m.author {
                    _ if m.origin == ct::Origin::System => Author::System,
                    None => Author::System,
                    Some(id) if is_linked_agent || known_agent => Author::Agent(agent_id(id)),
                    Some(_) => Author::Human,
                };
                let reply_to = m.reply_to.and_then(|r| {
                    let ix = *seen.get(&r)?;
                    self.logs.get(&app_channel)?.get(ix).map(ReplyRef::to)
                });
                let message = Message {
                    id: Id(CORE_MESSAGE_BASE.saturating_add(m.id.0 as u32)),
                    author,
                    sent_at: m.sent_at / 1000,
                    body: m.body.clone(),
                    reply_to,
                    stance: match m.origin {
                        ct::Origin::Refusal => Some(Stance::Refusal),
                        ct::Origin::Dissent => Some(Stance::Dissent),
                        _ => None,
                    },
                };
                let ix = self.logs.get(&app_channel).map_or(0, |l| l.len());
                let moved: Vec<usize> = receipts
                    .values()
                    .filter(|r| r.read_through >= m.seq)
                    .filter_map(|r| row_at(by_seq, r.read_through))
                    .collect();
                seen.insert(m.id, ix);
                by_seq.insert(m.seq, ix);
                if let Some(a) = self.core.as_mut() {
                    a.max_applied_seq = Some(a.max_applied_seq.map_or(m.seq, |s| s.max(m.seq)));
                }
                // Captured before the log takes ownership; a ping in this
                // channel pulses this row (STRM-818).
                let message_id = message.id;
                if let Some(log) = self.logs.get_mut(&app_channel) {
                    let range = log.extend(vec![message]);
                    if !range.is_empty() {
                        cx.emit(StoreEvent::Appended {
                            channel: app_channel,
                            range,
                        });
                    }
                }
                // Mark the channel as having unread mentions if the human was
                // mentioned, and alert them (STRM-685). The human's own
                // messages mentioning them are never a ping.
                if m.mentions.contains(&human) && m.author != Some(human) {
                    if let Some(c) = self
                        .workspace
                        .channels
                        .iter_mut()
                        .find(|c| c.id == app_channel)
                    {
                        c.unread = true;
                        c.unread_mentions = true;
                    }
                    cx.emit(StoreEvent::Ping {
                        channel: app_channel,
                        message: message_id,
                    });
                }
                if !moved.is_empty() {
                    let mut rows = moved;
                    rows.push(ix);
                    cx.emit(StoreEvent::Receipts {
                        channel: app_channel,
                        rows,
                    });
                }
            }
            CoreEvent::Read(r) => {
                if r.channel != main || r.member == human {
                    return;
                }
                let old = receipts
                    .get(&r.member)
                    .and_then(|k| row_at(by_seq, k.read_through));
                let new = row_at(by_seq, r.read_through);
                receipts.insert(r.member, r);
                let rows: Vec<usize> = old.into_iter().chain(new).collect();
                if !rows.is_empty() {
                    cx.emit(StoreEvent::Receipts {
                        channel: app_channel,
                        rows,
                    });
                }
                cx.notify();
            }
            CoreEvent::Agent(status) => {
                if let Some(attached) = self.core.as_mut() {
                    // Any status event is the harness reporting in: restart
                    // the quiet clock even when the presence text repeats
                    // (STRM-1120).
                    attached
                        .agent_activity_at
                        .insert((status.agent, status.channel), Instant::now());
                    attached
                        .agent_statuses
                        .insert((status.agent, status.channel), status.clone());
                }
                let aggregated = self.core.as_ref().and_then(|attached| {
                    let statuses: Vec<_> = attached
                        .agent_statuses
                        .iter()
                        .filter(|((agent, _), _)| *agent == status.agent)
                        .map(|(_, s)| s.clone())
                        .collect();
                    aggregate_agent_status(&statuses)
                });
                let (state, presence) = aggregated.unwrap_or_else(|| {
                    (
                        state_from_lifecycle(status.lifecycle),
                        status.presence.clone(),
                    )
                });
                let id = agent_id(status.agent);
                if let Some(agent) = self.workspace.agents.iter_mut().find(|a| a.id == id) {
                    // Presence can contain agent-written text. Keep it in the UI;
                    // the engine logs the related turn and content-free activity.
                    agent.state = state;
                    agent.presence = presence;
                } else {
                    crate::debug::log(
                        crate::debug::Level::Warn,
                        "agent",
                        format!("status update for unknown agent id={}", id.0),
                    );
                }
                cx.notify();
            }
            CoreEvent::Reaction {
                channel,
                message,
                member,
                emoji,
                added,
            } => {
                if channel != main {
                    return;
                }
                // A live change is newer than any reactions snapshot in
                // flight; load_reactions keeps it over the read.
                if let Some(a) = self.core.as_mut() {
                    a.reactions_live.insert((message, member, emoji.clone()));
                }
                let row = seen.get(&message).copied();
                let list = reactions.entry(message).or_default();
                let at = list
                    .iter()
                    .position(|r| r.member == member && r.emoji == emoji);
                match (added, at) {
                    (true, None) => list.push(ct::Reaction {
                        message,
                        channel,
                        member,
                        emoji,
                        created_at: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| d.as_millis() as ct::Millis),
                    }),
                    (false, Some(ix)) => {
                        list.remove(ix);
                    }
                    _ => return,
                }
                if let Some(row) = row {
                    cx.emit(StoreEvent::Reactions {
                        channel: app_channel,
                        rows: vec![row],
                    });
                }
                cx.notify();
            }
            CoreEvent::Pin {
                channel,
                message,
                pinned,
                ..
            } => {
                if channel != main {
                    return;
                }
                let row = seen.get(&message).copied();
                if pinned {
                    if !pins.contains(&message) {
                        pins.insert(0, message);
                    }
                    // A fresh pin gets its own payload-fetch budget.
                    if let Some(a) = self.core.as_mut() {
                        a.pin_payload_retries = 0;
                    }
                } else {
                    pins.retain(|m| *m != message);
                }
                // The strip can change without any loaded row changing (an
                // off-window pin), so emit even when no row needs re-measuring.
                cx.emit(StoreEvent::Pins {
                    channel: app_channel,
                    rows: row.into_iter().collect(),
                });
                cx.notify();
            }
            // Claims (STRM-340), reviews (STRM-342) and review requests
            // (STRM-1019) also land in the timeline as system messages from
            // core; the live events are folded into the claim board in
            // `apply_core_event` before the shared state path (STRM-1021).
            CoreEvent::Claim { .. } => {}
            CoreEvent::Review { .. } => {}
            CoreEvent::ReviewRequested(_) => {}
            CoreEvent::Models { .. } => {}
            CoreEvent::ApprovalRequested(_) => {}
            CoreEvent::ApprovalOutcome(outcome) => {
                if outcome.state != ApprovalOutcomeState::Allowed {
                    self.approval_notices.insert(
                        0,
                        ApprovalNotice {
                            request_id: outcome.cc_request_id.0.clone(),
                            state: outcome.state,
                            error: outcome.error.clone(),
                        },
                    );
                    self.approval_notices.truncate(MAX_APPROVAL_NOTICES);
                }
                cx.notify();
            }
        }
    }

    /// Reactions loaded with history (oldest first, real timestamps). Replaces
    /// what was known for those messages, except where a live reaction event
    /// landed since: that state is newer than this read, and the read must
    /// not restore a reaction it removed or drop one it added.
    fn load_reactions(&mut self, reactions: Vec<ct::Reaction>, cx: &mut Context<Self>) {
        let Some(attached) = &mut self.core else {
            return;
        };
        let mut rows = Self::reconcile_loaded_reactions(attached, reactions);
        if !rows.is_empty() {
            rows.sort_unstable();
            cx.emit(StoreEvent::Reactions {
                channel: attached.channel,
                rows,
            });
        }
        cx.notify();
    }

    /// Merges a persisted reactions snapshot into live state. Reactions whose
    /// (message, member, emoji) identity was touched by a live event keep the
    /// live state (so live adds/removals win). Untouched identities come from
    /// the persisted snapshot. Returns rows that changed.
    fn reconcile_loaded_reactions(
        attached: &mut Attached,
        reactions: Vec<ct::Reaction>,
    ) -> Vec<usize> {
        let mut rows = Vec::new();
        let mut fresh: HashMap<ct::MessageId, Vec<ct::Reaction>> = HashMap::new();
        for r in reactions {
            if attached.link.main() == Some(r.channel) {
                fresh.entry(r.message).or_default().push(r);
            }
        }
        for (message, persisted) in fresh {
            let merged = Self::merge_reactions_for_message(
                attached.reactions.get(&message),
                persisted,
                &attached.reactions_live,
                message,
            );
            if let Some(&row) = attached.seen.get(&message) {
                rows.push(row);
            }
            attached.reactions.insert(message, merged);
        }
        rows
    }

    /// Identity-level reaction merge for one message.
    ///
    /// - Identities touched by live events keep the current live state
    ///   (preserving live additions and live removals).
    /// - Identities not touched by live events come from the persisted
    ///   snapshot.
    ///
    /// This makes hydration order-independent: the same final state results
    /// whether live events arrived before or after the snapshot was loaded.
    fn merge_reactions_for_message(
        live: Option<&Vec<ct::Reaction>>,
        persisted: Vec<ct::Reaction>,
        reactions_live: &HashSet<(ct::MessageId, ct::MemberId, Arc<str>)>,
        message: ct::MessageId,
    ) -> Vec<ct::Reaction> {
        let live_touched = |member: ct::MemberId, emoji: &Arc<str>| {
            reactions_live.contains(&(message, member, emoji.clone()))
        };

        let any_live_touched = live
            .is_some_and(|l| l.iter().any(|r| live_touched(r.member, &r.emoji)))
            || persisted.iter().any(|r| live_touched(r.member, &r.emoji));
        if !any_live_touched {
            return persisted;
        }

        let mut merged: Vec<ct::Reaction> = Vec::new();
        let mut seen: HashSet<(ct::MemberId, Arc<str>)> = HashSet::new();

        for r in persisted {
            if live_touched(r.member, &r.emoji) {
                continue;
            }
            let key = (r.member, r.emoji.clone());
            if seen.insert(key) {
                merged.push(r);
            }
        }

        if let Some(live) = live {
            for r in live {
                if !live_touched(r.member, &r.emoji) {
                    continue;
                }
                let key = (r.member, r.emoji.clone());
                if seen.insert(key) {
                    merged.push(r.clone());
                }
            }
        }

        merged
    }

    /// Caches pinned message payloads so the strip can preview and jump to pins
    /// that are outside the loaded history window.
    fn cache_pinned_messages(&mut self, channel: ct::ChannelId, messages: Vec<ct::Message>) {
        let Some(attached) = &mut self.core else {
            return;
        };
        if attached.link.main() != Some(channel) {
            return;
        }
        for message in messages {
            attached.pin_cache.insert(message.id, message);
        }
    }

    /// Installs a pin snapshot and replays the pin changes that arrived
    /// while it was being fetched, so a stale await cannot erase a live
    /// unpin/pin.
    fn replay_buffered_pin_events(
        snapshot: Vec<ct::MessageId>,
        buffered: Vec<(ct::MessageId, bool)>,
    ) -> Vec<ct::MessageId> {
        let mut next = snapshot;
        for (message, pinned) in buffered {
            if pinned {
                if !next.contains(&message) {
                    next.insert(0, message);
                }
            } else {
                next.retain(|m| *m != message);
            }
        }
        next
    }

    /// Fetches the open project's open claims and recent reviews for #main
    /// (STRM-1021) and publishes them once the generation/project still
    /// match. Live claim/review events that arrive meanwhile stay buffered
    /// and replay after the snapshot in [`Self::finish_claim_snapshot`].
    fn load_claims_for(
        &mut self,
        core: chaos_core::host::Core,
        generation: u64,
        main: ct::ChannelId,
        project_id: String,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let claims = core.open_claims(main).await.unwrap_or_default();
            let reviews = core.reviews(main, 1000).await.unwrap_or_default();
            let requests = core.review_requests(main).await.unwrap_or_default();
            this.update(cx, |store, cx| {
                if !store.is_current_generation(generation) {
                    return;
                }
                if store.core.as_ref().is_none_or(|a| {
                    a.generation != generation
                        || a.link
                            .open
                            .as_ref()
                            .is_none_or(|o| o.project.id.to_string() != project_id)
                }) {
                    return;
                }
                store.finish_claim_snapshot(claims, reviews, requests, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Applies the claim/review snapshot and replays live events buffered
    /// while it was in flight (STRM-1021).
    fn finish_claim_snapshot(
        &mut self,
        claims: Vec<ct::Claim>,
        reviews: Vec<ct::Review>,
        requests: Vec<chaos_core::engine::ReviewRequest>,
        cx: &mut impl EventSink,
    ) {
        let Some(attached) = &mut self.core else {
            return;
        };
        let buffered = std::mem::take(&mut attached.buffered_claim_events);
        attached.claims_snapshot_inflight = false;
        let mut affected = attached.claims.replace_snapshot(claims, reviews, requests);
        for event in &buffered {
            if let Some(message) = attached.claims.apply_event(event) {
                affected.push(message);
            }
        }
        let mut rows: Vec<usize> = affected
            .iter()
            .filter_map(|id| attached.seen.get(id).copied())
            .collect();
        rows.sort_unstable();
        rows.dedup();
        let app_channel = attached.channel;
        cx.emit(StoreEvent::Claims {
            channel: app_channel,
            rows,
        });
        cx.notify();
    }

    fn finish_pin_snapshot(&mut self, pins: Vec<ct::MessageId>, cx: &mut Context<Self>) {
        let Some(attached) = &mut self.core else {
            return;
        };
        let buffered = std::mem::take(&mut attached.buffered_pin_changes);
        attached.pin_snapshot_inflight = false;

        let mut affected: Vec<usize> = attached
            .pins
            .iter()
            .chain(pins.iter())
            .filter_map(|id| attached.seen.get(id).copied())
            .collect();
        for (message, _) in &buffered {
            if let Some(row) = attached.seen.get(message).copied() {
                affected.push(row);
            }
        }

        // The snapshot is the ordering boundary: start from it, then replay
        // buffered pin/unpin events in arrival order, matching the live
        // handler. Prepend only absent pins, remove on unpin, and leave
        // existing snapshot pins in place unless unpinned.
        attached.pins = Self::replay_buffered_pin_events(pins, buffered);

        for id in &attached.pins {
            if let Some(row) = attached.seen.get(id).copied() {
                affected.push(row);
            }
        }
        affected.sort_unstable();
        affected.dedup();
        // The strip can change without any loaded row changing (every
        // restored pin off-window), so emit even when no row needs
        // re-measuring.
        let app_channel = attached.channel;
        cx.emit(StoreEvent::Pins {
            channel: app_channel,
            rows: affected,
        });
        cx.notify();
        self.fetch_missing_pin_payloads(cx);
    }

    /// The pin snapshot read failed: stop buffering and apply the changes
    /// buffered during the await to the pins already held, so a live pin or
    /// unpin is not lost. Retrying the failed snapshot is a separate concern.
    fn finish_pin_snapshot_failed(&mut self, cx: &mut Context<Self>) {
        let Some(current) = self.core.as_ref().map(|a| a.pins.clone()) else {
            return;
        };
        self.finish_pin_snapshot(current, cx);
    }

    /// Fetches payloads for pinned messages that are neither in the loaded
    /// log nor the pin cache, so the strip can show a pin that arrived live
    /// (or was replayed) after the snapshot's payload request was made. A
    /// result is published only while it still belongs to the active project
    /// and the message is still pinned.
    fn fetch_missing_pin_payloads(&mut self, cx: &mut Context<Self>) {
        let Some(attached) = self.core.as_ref() else {
            return;
        };
        let missing: Vec<ct::MessageId> = attached
            .pins
            .iter()
            .copied()
            .filter(|id| !attached.seen.contains_key(id) && !attached.pin_cache.contains_key(id))
            .collect();
        if missing.is_empty() {
            return;
        }
        let Some(main) = attached.link.main() else {
            return;
        };
        let generation = attached.generation;
        let core = attached.link.core.clone();
        cx.spawn(async move |this, cx| {
            let Ok(messages) = core.messages(main, missing).await else {
                // A transient failure leaves the strip without previews:
                // retry with a bounded policy while the pins remain, so
                // repeating the same Pin request is not the only recovery.
                let _ = this.update(cx, |store, cx| {
                    let Some(attached) = store.core.as_mut() else {
                        return;
                    };
                    if attached.generation != generation || attached.link.main() != Some(main) {
                        return;
                    }
                    store.schedule_pin_payload_retry(cx);
                });
                return;
            };
            // Stored reactions for the same messages, so a pin outside the
            // history window shows its chips when it is jumped to. Live
            // reaction events keep winning over this read (load_reactions).
            let ids: Vec<ct::MessageId> = messages.iter().map(|m| m.id).collect();
            let reactions = core
                .reactions_for_messages(main, ids)
                .await
                .unwrap_or_default();
            this.update(cx, |store, cx| {
                let Some(attached) = store.core.as_mut() else {
                    return;
                };
                if attached.generation != generation || attached.link.main() != Some(main) {
                    return;
                }
                let mut changed = false;
                for message in messages {
                    if attached.pins.contains(&message.id) {
                        attached.pin_cache.insert(message.id, message);
                        changed = true;
                    }
                }
                if changed {
                    attached.pin_payload_retries = 0;
                    cx.emit(StoreEvent::Pins {
                        channel: attached.channel,
                        rows: Vec::new(),
                    });
                    cx.notify();
                }
                store.load_reactions(reactions, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Retries a failed pin payload fetch after a short delay, up to
    /// [`MAX_PIN_PAYLOAD_RETRIES`] times. The fetch itself re-checks that the
    /// pins are still attached and still missing; a fresh pin or snapshot
    /// resets the budget.
    fn schedule_pin_payload_retry(&mut self, cx: &mut Context<Self>) {
        let Some(attached) = self.core.as_mut() else {
            return;
        };
        if attached.pin_payload_retries >= MAX_PIN_PAYLOAD_RETRIES {
            return;
        }
        attached.pin_payload_retries += 1;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(PIN_PAYLOAD_RETRY_DELAY)
                .await;
            this.update(cx, |store, cx| store.fetch_missing_pin_payloads(cx))
                .ok();
        })
        .detach();
    }

    /// A local notice in the selected channel (e.g. a post core refused).
    fn system_note(&mut self, body: &str, cx: &mut Context<Self>) {
        let channel = self.selected;
        self.system_note_in(channel, body, cx);
    }

    /// A local notice in a captured channel, so an async control result lands
    /// where the user asked for it even if the selection changed meanwhile.
    fn system_note_in(&mut self, channel: Id, body: &str, cx: &mut Context<Self>) {
        let id = Id(self.next_message_id);
        self.next_message_id += 1;
        let sent_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let message = Message {
            id,
            author: Author::System,
            sent_at,
            body: Arc::from(body),
            reply_to: None,
            stance: None,
        };
        self.append(channel, vec![message], cx);
    }

    /// The sample conversation in #main (see `model::sample_history`).
    pub fn load_sample_history(&mut self, cx: &mut Context<Self>) {
        let (channel, messages) = model::sample_history();
        self.append(channel, messages, cx);
    }

    pub fn load_demo_history(&mut self, count: usize, cx: &mut Context<Self>) {
        let Some(main) = self.workspace.channels.first().map(|channel| channel.id) else {
            return;
        };
        self.append(main, model::demo_history(count).collect(), cx);
    }
}

fn channel_id(channel: ct::ChannelId) -> Id {
    Id(CORE_CHANNEL_BASE.saturating_add(channel.0 as u32))
}

fn core_channel(channel: Id) -> Option<ct::ChannelId> {
    Some(ct::ChannelId(i64::from(
        channel.0.checked_sub(CORE_CHANNEL_BASE)?,
    )))
}

/// True when any status shows a turn actually in flight (STRM-802/1119):
/// `AgentStatus::working` is authoritative, so an arbitrary agent-set status
/// line or a turn parked on an approval still counts.
#[cfg(test)]
fn agent_working_in<'a>(
    statuses: impl IntoIterator<Item = &'a chaos_core::engine::AgentStatus>,
) -> bool {
    statuses.into_iter().any(|s| s.working)
}

/// The row's dot state for a core lifecycle (STRM-1119).
pub(crate) fn state_from_lifecycle(lifecycle: chaos_core::lifecycle::LifecycleState) -> AgentState {
    match lifecycle {
        chaos_core::lifecycle::LifecycleState::Active => AgentState::Active,
        chaos_core::lifecycle::LifecycleState::Sleeping => AgentState::Sleeping,
        chaos_core::lifecycle::LifecycleState::Unresponsive => AgentState::Unresponsive,
    }
}

/// Whether an async status observation captured under `captured` is still
/// current (STRM-802). A member removed or re-added since then has a new
/// version, so its old observation must not be applied over the live state.
fn observation_is_current(
    now: &HashMap<ct::MemberId, u64>,
    captured: &HashMap<ct::MemberId, u64>,
    agent: ct::MemberId,
) -> bool {
    now.get(&agent) == captured.get(&agent)
}

/// App channels in `open` where at least one status is an Active agent whose
/// presence says it is working a turn. Statuses from other projects can share
/// channel numbers, so `open` filters them out (STRM-760). Only `members`
/// (the agents still attached) count: core sends no clearing status after a
/// removal, so a cached status from a member that is no longer attached must
/// not keep a chat marked as working.
fn working_channel_ids<'a>(
    statuses: impl IntoIterator<Item = &'a chaos_core::engine::AgentStatus>,
    open: &[ct::ChannelId],
    members: &[ct::MemberId],
) -> HashSet<Id> {
    statuses
        .into_iter()
        .filter(|s| members.contains(&s.agent))
        .filter(|s| s.working)
        .filter(|s| open.contains(&s.channel))
        .map(|s| channel_id(s.channel))
        .collect()
}

fn core_member(agent: Id) -> Option<ct::MemberId> {
    Some(ct::MemberId(i64::from(
        agent.0.checked_sub(CORE_AGENT_BASE)?,
    )))
}

/// The picker's badge for a project without an emoji: its first letter.
fn monogram(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map_or_else(|| "#".to_string(), |c| c.to_uppercase().collect())
}

/// How a linked agent shows in Agent Status (sleeping until core says).
fn status_agent(a: &LinkedAgent, name: Arc<str>) -> Agent {
    Agent {
        id: agent_id(a.member),
        name,
        brand: a.brand,
        state: AgentState::Sleeping,
        presence: None,
        harness: a.harness.clone(),
        model: a.model.clone(),
        removable: a.removable,
    }
}

/// The project's agents as Agent Status shows them. Labels are made unique
/// across agents of the same harness and model (STRM-753).
fn status_agents(agents: &[LinkedAgent]) -> Vec<Agent> {
    crate::agents::unique_display_labels(agents)
        .into_iter()
        .zip(agents)
        .map(|(name, a)| status_agent(a, name))
        .collect()
}

/// A harness's model list with "the harness default" first: it is always a
/// valid choice, whatever the harness listed.
fn with_default(preset: &'static harness::HarnessPreset, list: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let mut models = vec![ModelInfo::default_for(preset)];
    models.extend(list.into_iter().filter(|m| m.id.is_some()));
    models
}

/// A discovery error, short enough for the picker ("signed out").
fn short_reason(e: &str) -> Arc<str> {
    let lower = e.to_lowercase();
    if ["auth", "login", "log in", "sign in"]
        .iter()
        .any(|k| lower.contains(k))
    {
        return Arc::from("signed out");
    }
    Arc::from(e.chars().take(80).collect::<String>())
}

/// See [`ChatStore::is_former_project_agent_mention`]: `token` belongs to
/// some agent in `former` (`(member, handle or nickname)` of agents removed
/// from this project) that is not `linked` again, and isn't one of the
/// `current` linked agents' tokens.
fn former_project_agent_mention<'a>(
    token: &str,
    linked: impl Fn(ct::MemberId) -> bool,
    mut current: impl Iterator<Item = &'a Arc<str>>,
    former: &[(ct::MemberId, Arc<str>)],
) -> bool {
    if current.any(|t| t.eq_ignore_ascii_case(token)) {
        return false;
    }
    former
        .iter()
        .any(|(m, t)| !linked(*m) && t.eq_ignore_ascii_case(token))
}

fn agent_id(member: ct::MemberId) -> Id {
    Id(CORE_AGENT_BASE.saturating_add(member.0 as u32))
}

/// The roster state for one agent across every channel it is in.
///
/// Unresponsive wins over Active, which wins over Sleeping: a healthy status
/// from one chat must not erase a failure reported by another. The presence
/// line comes from the most severe status that has one, so the tooltip keeps
/// the failure reason instead of whichever channel reported last.
/// Whether a live core event belongs to the open project. Agent statuses
/// carry only a channel, so keep those for the open project's channels; other
/// events are filtered by `apply_core_event` against its #main.
fn live_event_in_open_project(open: Option<&OpenProject>, event: &CoreEvent) -> bool {
    match event {
        CoreEvent::Agent(status) => {
            open.is_some_and(|o| o.channels.iter().any(|c| c.id == status.channel))
        }
        _ => true,
    }
}

fn aggregate_agent_status(
    statuses: &[chaos_core::engine::AgentStatus],
) -> Option<(AgentState, Option<Arc<str>>)> {
    use chaos_core::lifecycle::LifecycleState;
    fn rank(lifecycle: LifecycleState) -> u8 {
        match lifecycle {
            LifecycleState::Unresponsive => 2,
            LifecycleState::Active => 1,
            LifecycleState::Sleeping => 0,
        }
    }
    let best = statuses.iter().map(|s| rank(s.lifecycle)).max()?;
    let presence = statuses
        .iter()
        .filter(|s| rank(s.lifecycle) == best)
        .find_map(|s| s.presence.clone());
    let state = match best {
        2 => AgentState::Unresponsive,
        1 => AgentState::Active,
        _ => AgentState::Sleeping,
    };
    Some((state, presence))
}

fn core_message_id(id: Id) -> Option<ct::MessageId> {
    id.0.checked_sub(CORE_MESSAGE_BASE)
        .map(|n| ct::MessageId(i64::from(n)))
}

#[allow(dead_code)]
const WORKING_VERBS: &[&str] = &[
    "Accomplishing",
    "Actioning",
    "Actualizing",
    "Architecting",
    "Baking",
    "Beaming",
    "Befuddling",
    "Billowing",
    "Booping",
    "Bootstrapping",
    "Brewing",
    "Calculating",
    "Cascading",
    "Cerebrating",
    "Churning",
    "Coalescing",
    "Cogitating",
    "Combobulating",
    "Composing",
    "Computing",
    "Concocting",
    "Considering",
    "Contemplating",
    "Cooking",
    "Crafting",
    "Creating",
    "Crystallizing",
    "Cultivating",
    "Crunching",
    "Deciphering",
    "Deliberating",
    "Determining",
    "Doodling",
    "Elucidating",
    "Enchanting",
    "Envisioning",
    "Fermenting",
    "Flowing",
    "Forging",
    "Forming",
    "Generating",
    "Germinating",
    "Grooving",
    "Harmonizing",
    "Hashing",
    "Hatching",
    "Ideating",
    "Imagining",
    "Incubating",
    "Inferring",
    "Manifesting",
    "Marinating",
    "Meandering",
    "Metamorphosing",
    "Mulling",
    "Musing",
    "Noodling",
    "Orbiting",
    "Orchestrating",
    "Percolating",
    "Philosophising",
    "Pondering",
    "Processing",
    "Puzzling",
    "Ruminating",
    "Scheming",
    "Simmering",
    "Sketching",
    "Spinning",
    "Stewing",
    "Synthesizing",
    "Thinking",
    "Tinkering",
    "Transmuting",
    "Vibing",
    "Weaving",
    "Whirring",
    "Whisking",
    "Working",
    "Wrangling",
    "Zesting",
];

#[allow(dead_code)]
fn working_verb(agent: ct::MemberId, channel: ct::ChannelId) -> &'static str {
    // Stable per agent+channel so the label doesn't flicker between renders.
    let mut h: u64 = 1469598103934665603;
    for b in agent.0.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    for b in channel.0.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    WORKING_VERBS[(h as usize) % WORKING_VERBS.len()]
}

/// The log row for the newest message at or before `seq`, if any is loaded.
fn row_at(by_seq: &BTreeMap<ct::Seq, usize>, seq: ct::Seq) -> Option<usize> {
    by_seq.range(..=seq).next_back().map(|(_, ix)| *ix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chaos_core::lifecycle::LifecycleState;

    fn lifecycle_from_glow(glow: ct::Glow) -> LifecycleState {
        match glow {
            ct::Glow::Active => LifecycleState::Active,
            ct::Glow::Sleeping => LifecycleState::Sleeping,
            ct::Glow::Unresponsive => LifecycleState::Unresponsive,
        }
    }

    fn status(glow: ct::Glow, presence: Option<&str>) -> chaos_core::engine::AgentStatus {
        chaos_core::engine::AgentStatus {
            agent: ct::MemberId(1),
            channel: ct::ChannelId(1),
            glow,
            lifecycle: lifecycle_from_glow(glow),
            working: false,
            presence: presence.map(Arc::from),
        }
    }

    fn working_status(presence: Option<&str>) -> chaos_core::engine::AgentStatus {
        chaos_core::engine::AgentStatus {
            working: true,
            ..status(ct::Glow::Active, presence)
        }
    }

    #[test]
    fn agent_working_in_uses_the_authoritative_working_flag() {
        // Only a turn actually in flight counts (STRM-802/1119), whatever
        // its presence says: a turn parked on an approval is still working.
        assert!(agent_working_in([&working_status(Some(
            "working: Reading the CI logs"
        ))]));
        assert!(agent_working_in([&working_status(Some(
            "working (no activity reported)"
        ))]));
        assert!(agent_working_in([&working_status(None)]));
        assert!(agent_working_in([&working_status(Some(
            "waiting for approval"
        ))]));

        // Ready-but-idle, sleeping and red are not "doing something".
        assert!(!agent_working_in([&status(ct::Glow::Active, None)]));
        assert!(!agent_working_in([&status(
            ct::Glow::Active,
            Some("working directory ready")
        )]));
        assert!(!agent_working_in([&status(
            ct::Glow::Sleeping,
            Some("working: stale note")
        )]));
        assert!(!agent_working_in([&status(
            ct::Glow::Unresponsive,
            Some("working: before it failed")
        )]));
        assert!(!agent_working_in(std::iter::empty()));

        // Any one channel working is enough across an agent's statuses.
        let statuses = [
            status(ct::Glow::Sleeping, None),
            working_status(Some("working: thinking")),
        ];
        assert!(agent_working_in(statuses.iter()));
    }

    #[test]
    fn observation_is_current_only_for_unchanged_members() {
        let member = ct::MemberId(5);
        let other = ct::MemberId(6);
        let mut captured = HashMap::new();
        captured.insert(member, 1);
        let mut now = captured.clone();

        assert!(observation_is_current(&now, &captured, member));
        // A member nobody has touched keeps its (absent) version.
        assert!(observation_is_current(&now, &captured, other));

        // Removal or re-add invalidates observations taken under the old
        // version, without disturbing other members' snapshots.
        now.insert(member, 2);
        assert!(!observation_is_current(&now, &captured, member));
        assert!(observation_is_current(&now, &captured, other));
    }

    #[test]
    fn parse_diff_stat_reads_file_rows_and_skips_the_summary() {
        let stat = " crates/app/src/a.rs | 3 ++-\n b.txt | 1 +\n 2 files changed, 3 insertions(+), 1 deletion(-)\n";
        let files = parse_diff_stat(stat);
        assert_eq!(files.len(), 2);
        assert_eq!(
            files[0],
            ChangedFile {
                path: "crates/app/src/a.rs".into(),
                stat: "3 ++-".into()
            }
        );
        assert_eq!(
            files[1],
            ChangedFile {
                path: "b.txt".into(),
                stat: "1 +".into()
            }
        );
    }

    #[test]
    fn changed_files_lists_tracked_edits_and_untracked_files() {
        let mut store = ChatStore::new(Workspace {
            project: model::Project {
                id: Id(1),
                name: Arc::from("test"),
                emoji: Arc::from("🧪"),
                path: None,
            },
            human_name: Arc::from("Hx"),
            projects: Vec::new(),
            channels: vec![model::Channel {
                id: Id(1),
                name: Arc::from("main"),
                ordinal: Some(1),
                linear_issue: None,
                unread: false,
                unread_mentions: false,
                project_wide: true,
            }],
            quick_links: Vec::new(),
            agents: Vec::new(),
            mentions: Vec::new(),
        });
        assert!(store.changed_files().is_empty());

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cc-changed-files-{nanos}"));
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&dir)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        std::fs::create_dir_all(&dir).unwrap();
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("tracked.txt"), "before\n").unwrap();
        git(&["add", "tracked.txt"]);
        git(&["commit", "-qm", "initial"]);
        store.project_context.location.path = Some(project::root_key(&dir));

        assert!(store.changed_files().is_empty());
        std::fs::write(dir.join("tracked.txt"), "before\nafter\n").unwrap();
        std::fs::write(dir.join("new.txt"), "new\n").unwrap();
        let files = store.changed_files();
        assert_eq!(files.len(), 2, "{files:?}");
        let tracked = files.iter().find(|f| f.path == "tracked.txt").unwrap();
        assert!(tracked.stat.contains('+'), "{tracked:?}");
        let new = files.iter().find(|f| f.path == "new.txt").unwrap();
        assert_eq!(new.stat, "untracked");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chat_baseline_scopes_changes_and_resets_on_generation_change() {
        let mut store = ChatStore::new(Workspace {
            project: model::Project {
                id: Id(1),
                name: Arc::from("test"),
                emoji: Arc::from("🧪"),
                path: None,
            },
            human_name: Arc::from("Hx"),
            projects: Vec::new(),
            channels: vec![model::Channel {
                id: Id(1),
                name: Arc::from("main"),
                ordinal: Some(1),
                linear_issue: None,
                unread: false,
                unread_mentions: false,
                project_wide: true,
            }],
            quick_links: Vec::new(),
            agents: Vec::new(),
            mentions: Vec::new(),
        });
        let channel = Id(1);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cc-chat-baseline-{nanos}"));
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&dir)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        std::fs::create_dir_all(&dir).unwrap();
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("tracked.txt"), "before\n").unwrap();
        git(&["add", "tracked.txt"]);
        git(&["commit", "-qm", "initial"]);
        store.project_context.location.path = Some(project::root_key(&dir));

        store.ensure_baseline(channel);
        assert_eq!(store.baseline_len(channel), 0);
        assert!(store.changed_files_for(channel).is_empty());

        std::fs::write(dir.join("tracked.txt"), "before\nafter\n").unwrap();
        std::fs::write(dir.join("new.txt"), "new\n").unwrap();
        let files = store.changed_files_for(channel);
        assert_eq!(files.len(), 2, "{files:?}");

        // Refreshing updates the view but must not move the baseline.
        store.ensure_baseline(channel);
        assert_eq!(store.baseline_len(channel), 0);
        assert_eq!(store.changed_files_for(channel).len(), 2);

        // A project switch starts a fresh baseline from the current tree.
        store.bump_project_generation();
        store.ensure_baseline(channel);
        assert_eq!(store.baseline_len(channel), 2);
        assert!(store.changed_files_for(channel).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_pane_shows_the_working_tree_and_handles_an_absent_project() {
        let mut store = ChatStore::new(Workspace {
            project: model::Project {
                id: Id(1),
                name: Arc::from("test"),
                emoji: Arc::from("🧪"),
                path: None,
            },
            human_name: Arc::from("Hx"),
            projects: Vec::new(),
            channels: vec![model::Channel {
                id: Id(1),
                name: Arc::from("main"),
                ordinal: Some(1),
                linear_issue: None,
                unread: false,
                unread_mentions: false,
                project_wide: true,
            }],
            quick_links: Vec::new(),
            agents: Vec::new(),
            mentions: Vec::new(),
        });
        // No folder open: no git command should run.
        let empty = store.diff_pane();
        let PaneContent::Diff { text, .. } = empty else {
            panic!("expected a diff pane");
        };
        assert_eq!(&*text, "No project folder is open.");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cc-diff-pane-{nanos}"));
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&dir)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        std::fs::create_dir_all(&dir).unwrap();
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("file.txt"), "before\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-qm", "initial"]);

        // With no changes the pane explains itself instead of showing a blank.
        store.project_context.location.path = Some(project::root_key(&dir));
        let PaneContent::Diff { text, .. } = store.diff_pane() else {
            panic!("expected a diff pane");
        };
        assert_eq!(&*text, "No working-tree changes in this project.");

        // An agent's edit shows up as a unified diff, with the changed line.
        std::fs::write(dir.join("file.txt"), "before\nafter\n").unwrap();
        let PaneContent::Diff { title, text } = store.diff_pane() else {
            panic!("expected a diff pane");
        };
        assert_eq!(&*title, "Working tree diff");
        assert!(text.contains("file.txt"), "{text}");
        assert!(text.contains("+after"), "{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_workspace_has_no_channel_and_disables_sending() {
        let mut workspace = model::sample();
        workspace.channels.clear();
        let store = ChatStore::new(workspace);

        assert!(store.selected_channel().is_none());
        assert_eq!(store.send_route(), SendRoute::Unwired);
    }

    #[test]
    fn only_cores_channel_sends_while_core_is_attached() {
        let (main, design) = (Id(1), Id(2));
        assert_eq!(send_route(Some(main), main), SendRoute::Core);
        assert_eq!(send_route(Some(main), design), SendRoute::Unwired);
        // Sample data, no core: every channel echoes locally.
        assert_eq!(send_route(None, main), SendRoute::Local);
        assert_eq!(send_route(None, design), SendRoute::Local);
    }

    #[test]
    fn new_chat_name_skips_channels_the_project_already_has() {
        let taken: HashSet<String> = ["main", "new-chat", "new-chat-2"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(ChatStore::new_chat_name(&taken), "new-chat-3");
        assert_eq!(ChatStore::new_chat_name(&HashSet::new()), "new-chat");
    }

    #[test]
    fn only_an_agent_removed_from_this_project_reads_as_previous_agent() {
        let (codex, claude, gemini) = (ct::MemberId(1), ct::MemberId(2), ct::MemberId(3));
        // What core lists for this project: codex was in #main and was
        // removed; gemini only ever spoke in #design and was removed. claude
        // was removed too and has been added back this session (so it is
        // linked again), with a nickname it had before and a new one.
        let former = vec![
            (codex, Arc::<str>::from("codex")),
            (codex, Arc::from("cody")),
            (claude, Arc::from("claude")),
            (claude, Arc::from("cx")),
            (gemini, Arc::from("gemini")),
        ];
        let current: Vec<Arc<str>> = vec![Arc::from("claude"), Arc::from("cl")];
        let is_former = |token: &str| {
            former_project_agent_mention(token, |m| m == claude, current.iter(), &former)
        };
        assert!(is_former("codex"));
        assert!(is_former("CODY"));
        assert!(is_former("gemini"));
        // Members are never rewritten, by handle or any nickname.
        assert!(!is_former("claude"));
        assert!(!is_former("cl"));
        assert!(!is_former("cx"));
        // An agent from another project (core never lists it for this one), a
        // human, @everyone/@all and typos stay as typed.
        assert!(!is_former("devin"));
        assert!(!is_former("everyone"));
        assert!(!is_former("hx"));
        assert!(!is_former("codx"));
        assert_eq!(
            model::mentions::rewrite_former_mentions(
                "@codex, @Cody, @devin and @claude?",
                is_former
            ),
            "@previous-agent, @previous-agent, @devin and @claude?"
        );
    }

    #[test]
    fn nickname_input_adds_and_removes() {
        assert_eq!(
            parse_nickname_input(" @codex cody, -@cx @Sol"),
            Some((
                "codex".to_string(),
                vec![
                    NicknameEdit::Add("cody".into()),
                    NicknameEdit::Remove("cx".into()),
                    NicknameEdit::Add("Sol".into()),
                ]
            ))
        );
        assert_eq!(
            parse_nickname_input("@codex"),
            Some(("codex".into(), vec![]))
        );
        assert_eq!(parse_nickname_input("cody"), None);
        assert_eq!(parse_nickname_input("@ cody"), None);
    }

    #[test]
    fn member_ping_answers_input_needs_a_handle_first() {
        assert_eq!(parse_member_ping_answers_input("✅ 👍"), None);
        assert_eq!(parse_member_ping_answers_input("@ ✅"), None);
        assert_eq!(
            parse_member_ping_answers_input(" @codex ✅, 👍"),
            Some((
                "codex".into(),
                PingAnswersInput::Entries(vec!["✅".into(), "👍".into()])
            ))
        );
        assert_eq!(
            parse_member_ping_answers_input("@gpt-6 default"),
            Some(("gpt-6".into(), PingAnswersInput::Reset))
        );
        assert_eq!(
            parse_member_ping_answers_input("@gpt-6"),
            Some(("gpt-6".into(), PingAnswersInput::Nothing))
        );
    }

    #[test]
    fn ping_answers_input_splits_on_spaces_and_commas() {
        assert_eq!(parse_ping_answers_input("   "), PingAnswersInput::Nothing);
        assert_eq!(
            parse_ping_answers_input(" Default "),
            PingAnswersInput::Reset
        );
        assert_eq!(
            parse_ping_answers_input("✅ 👍, :rocket:"),
            PingAnswersInput::Entries(vec!["✅".into(), "👍".into(), ":rocket:".into()])
        );
        assert_eq!(
            parse_ping_answers_input("*"),
            PingAnswersInput::Entries(vec!["*".into()])
        );
    }
}

#[cfg(test)]
mod apply_core_event_tests {
    use super::*;
    use chaos_core::engine::{AgentStatus, CoreEvent};
    use chaos_core::lifecycle::LifecycleState;
    use chaos_core::types as ct;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::sync::Arc;

    fn lifecycle_from_glow(glow: ct::Glow) -> LifecycleState {
        match glow {
            ct::Glow::Active => LifecycleState::Active,
            ct::Glow::Sleeping => LifecycleState::Sleeping,
            ct::Glow::Unresponsive => LifecycleState::Unresponsive,
        }
    }

    #[derive(Default)]
    struct Sink {
        events: Vec<StoreEvent>,
        notifies: usize,
    }

    impl EventSink for Sink {
        fn emit(&mut self, event: StoreEvent) {
            self.events.push(event);
        }
        fn notify(&mut self) {
            self.notifies += 1;
        }
    }

    fn workspace_with_main(app_channel: Id) -> Workspace {
        Workspace {
            project: model::Project {
                id: Id(1),
                name: Arc::from("test"),
                emoji: Arc::from("🧪"),
                path: None,
            },
            human_name: Arc::from("Hx"),
            projects: Vec::new(),
            channels: vec![model::Channel {
                id: app_channel,
                name: Arc::from("main"),
                ordinal: Some(1),
                linear_issue: None,
                unread: false,
                unread_mentions: false,
                project_wide: true,
            }],
            quick_links: Vec::new(),
            agents: Vec::new(),
            mentions: Vec::new(),
        }
    }

    fn store_with_main(app_channel: Id) -> ChatStore {
        let mut store = ChatStore::new(workspace_with_main(app_channel));
        store.logs.entry(app_channel).or_default();
        store
    }

    struct MsgSpec<'a> {
        channel: ct::ChannelId,
        author: Option<ct::MemberId>,
        body: &'a str,
        origin: ct::Origin,
        reply_to: Option<ct::MessageId>,
        sent_at: ct::Millis,
    }

    fn core_msg(id: i64, seq: u64, spec: MsgSpec<'_>) -> ct::Message {
        ct::Message {
            id: ct::MessageId(id),
            channel: spec.channel,
            seq,
            author: spec.author,
            origin: spec.origin,
            body: Arc::from(spec.body),
            reply_to: spec.reply_to,
            mentions: Vec::new(),
            hop: 0,
            sent_at: spec.sent_at,
        }
    }

    struct ApplyCtx<'a> {
        main: ct::ChannelId,
        human: ct::MemberId,
        app_channel: Id,
        agents: &'a [ct::MemberId],
        agent_ids: &'a HashSet<ct::MemberId>,
    }

    #[derive(Default)]
    struct ApplyState {
        seen: HashMap<ct::MessageId, usize>,
        by_seq: BTreeMap<ct::Seq, usize>,
        receipts: HashMap<ct::MemberId, ct::Receipt>,
        reactions: HashMap<ct::MessageId, Vec<ct::Reaction>>,
        pins: Vec<ct::MessageId>,
    }

    fn apply(
        store: &mut ChatStore,
        sink: &mut Sink,
        event: CoreEvent,
        ctx: &ApplyCtx<'_>,
        state: &mut ApplyState,
    ) {
        store.apply_core_event_state(
            event,
            ctx.main,
            ctx.human,
            ctx.app_channel,
            ctx.agents,
            ctx.agent_ids,
            &mut state.seen,
            &mut state.by_seq,
            &mut state.receipts,
            &mut state.reactions,
            &mut state.pins,
            sink,
        );
    }

    #[test]
    fn human_mention_pings_but_own_and_plain_messages_do_not() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let human = ct::MemberId(1);
        let agent = ct::MemberId(42);
        let agent_ids: HashSet<_> = [agent].into_iter().collect();
        let ctx = ApplyCtx {
            main,
            human,
            app_channel,
            agents: &[],
            agent_ids: &agent_ids,
        };
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();

        // An agent mentioning the human: one ping, and the channel counts.
        let mut mentioned = core_msg(
            7,
            3,
            MsgSpec {
                channel: main,
                author: Some(agent),
                body: "hey @hx, take a look",
                origin: ct::Origin::ChatTool,
                reply_to: None,
                sent_at: 1,
            },
        );
        mentioned.mentions = vec![human];
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(mentioned),
            &ctx,
            &mut state,
        );
        assert!(matches!(
            sink.events.last(),
            Some(StoreEvent::Ping { channel, .. }) if *channel == app_channel
        ));
        let pinged = store
            .log(app_channel)
            .and_then(|log| log.get(log.len() - 1))
            .map(|m| m.id);
        assert!(
            matches!(
                sink.events.last(),
                Some(StoreEvent::Ping { message, .. }) if Some(*message) == pinged
            ),
            "the ping names the message it is about (STRM-818)"
        );
        assert_eq!(store.unread_mention_count(), 1);
        let channel = store
            .workspace
            .channels
            .iter()
            .find(|c| c.id == app_channel)
            .unwrap();
        assert!(channel.unread_mentions);

        // The human's own message mentioning them is not a ping.
        sink.events.clear();
        let mut own = core_msg(
            8,
            4,
            MsgSpec {
                channel: main,
                author: Some(human),
                body: "@me, for the record",
                origin: ct::Origin::ChatTool,
                reply_to: None,
                sent_at: 2,
            },
        );
        own.mentions = vec![human];
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(own),
            &ctx,
            &mut state,
        );
        assert!(
            !sink
                .events
                .iter()
                .any(|e| matches!(e, StoreEvent::Ping { .. }))
        );

        // A plain message without a mention is not a ping either.
        sink.events.clear();
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                9,
                5,
                MsgSpec {
                    channel: main,
                    author: Some(agent),
                    body: "no one in particular",
                    origin: ct::Origin::ChatTool,
                    reply_to: None,
                    sent_at: 3,
                },
            )),
            &ctx,
            &mut state,
        );
        assert!(
            !sink
                .events
                .iter()
                .any(|e| matches!(e, StoreEvent::Ping { .. }))
        );
    }

    #[test]
    fn pinged_reply_pulses_the_reply_itself_not_its_parent() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let human = ct::MemberId(1);
        let agent = ct::MemberId(42);
        let agent_ids: HashSet<_> = [agent].into_iter().collect();
        let ctx = ApplyCtx {
            main,
            human,
            app_channel,
            agents: &[],
            agent_ids: &agent_ids,
        };
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();

        // The parent message itself does not ping.
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                1,
                1,
                MsgSpec {
                    channel: main,
                    author: Some(human),
                    body: "parent",
                    origin: ct::Origin::Composer,
                    reply_to: None,
                    sent_at: 1000,
                },
            )),
            &ctx,
            &mut state,
        );
        sink.events.clear();
        let parent_id = store
            .log(app_channel)
            .and_then(|log| log.get(log.len().saturating_sub(1)))
            .map(|m| m.id);

        // A pinged reply pulses the reply's own row, not the parent it quotes.
        let mut pinged_reply = core_msg(
            2,
            2,
            MsgSpec {
                channel: main,
                author: Some(agent),
                body: "answering you @hx",
                origin: ct::Origin::ChatTool,
                reply_to: Some(ct::MessageId(1)),
                sent_at: 2000,
            },
        );
        pinged_reply.mentions = vec![human];
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(pinged_reply),
            &ctx,
            &mut state,
        );
        let pinged_reply_id = store
            .log(app_channel)
            .and_then(|log| log.get(log.len().saturating_sub(1)))
            .map(|m| m.id);
        assert!(
            matches!(
                sink.events.last(),
                Some(StoreEvent::Ping { channel, message })
                    if *channel == app_channel
                        && Some(*message) == pinged_reply_id
                        && Some(*message) != parent_id
            ),
            "a pinged reply pulses the reply's own message id, not its parent"
        );

        // A reply without a ping does not pulse.
        sink.events.clear();
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                3,
                3,
                MsgSpec {
                    channel: main,
                    author: Some(agent),
                    body: "following up",
                    origin: ct::Origin::ChatTool,
                    reply_to: Some(ct::MessageId(1)),
                    sent_at: 3000,
                },
            )),
            &ctx,
            &mut state,
        );
        assert!(
            !sink
                .events
                .iter()
                .any(|e| matches!(e, StoreEvent::Ping { .. })),
            "a reply without a ping does not pulse"
        );
    }

    #[test]
    fn blocked_approval_outcomes_are_kept_for_the_sidebar() {
        use chaos_core::approval::{ApprovalId, ApprovalOutcome};

        let app_channel = Id(10);
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let agent_ids = HashSet::new();
        let ctx = ApplyCtx {
            main: ct::ChannelId(1),
            human: ct::MemberId(1),
            app_channel,
            agents: &[],
            agent_ids: &agent_ids,
        };
        let outcome = |id: &str, st, error: Option<&str>| {
            CoreEvent::ApprovalOutcome(ApprovalOutcome {
                cc_request_id: ApprovalId(Arc::from(id)),
                state: st,
                provider_reply: None,
                execution_effect: None,
                error: error.map(Arc::from),
                recorded_at: None,
            })
        };

        apply(
            &mut store,
            &mut sink,
            outcome("ok", ApprovalOutcomeState::Allowed, None),
            &ctx,
            &mut state,
        );
        assert!(store.approval_notices().is_empty());

        apply(
            &mut store,
            &mut sink,
            outcome("deny", ApprovalOutcomeState::Denied, None),
            &ctx,
            &mut state,
        );
        apply(
            &mut store,
            &mut sink,
            outcome(
                "lost",
                ApprovalOutcomeState::NotSent,
                Some("approval unresolved: lost"),
            ),
            &ctx,
            &mut state,
        );

        let notices = store.approval_notices();
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].label(), "Blocked: no reply sent");
        assert_eq!(
            notices[0].error.as_deref(),
            Some("approval unresolved: lost")
        );
        assert_eq!(notices[1].label(), "Blocked: denied");
        assert_eq!(sink.notifies, 3);
    }

    #[test]
    fn blocked_approval_notices_can_be_dismissed_or_cleared() {
        use chaos_core::approval::{ApprovalId, ApprovalOutcome};

        let app_channel = Id(10);
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let agent_ids = HashSet::new();
        let ctx = ApplyCtx {
            main: ct::ChannelId(1),
            human: ct::MemberId(1),
            app_channel,
            agents: &[],
            agent_ids: &agent_ids,
        };
        let outcome = |id: &str, st| {
            CoreEvent::ApprovalOutcome(ApprovalOutcome {
                cc_request_id: ApprovalId(Arc::from(id)),
                state: st,
                provider_reply: None,
                execution_effect: None,
                error: None,
                recorded_at: None,
            })
        };
        apply(
            &mut store,
            &mut sink,
            outcome("deny", ApprovalOutcomeState::Denied),
            &ctx,
            &mut state,
        );
        apply(
            &mut store,
            &mut sink,
            outcome("lost", ApprovalOutcomeState::NotSent),
            &ctx,
            &mut state,
        );
        assert_eq!(store.approval_notices().len(), 2);

        // Dismissing one row keeps the others, and does so by request id
        // rather than by list position (STRM-1118).
        assert!(store.dismiss_approval_notice("lost"));
        assert_eq!(store.approval_notices().len(), 1);
        assert_eq!(store.approval_notices()[0].request_id.as_ref(), "deny");
        assert!(!store.dismiss_approval_notice("lost"));

        assert!(store.clear_approval_notices());
        assert!(store.approval_notices().is_empty());
        assert!(!store.clear_approval_notices());
    }

    #[test]
    fn message_appends_and_maps_author_stance_and_time() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let agent = ct::MemberId(42);
        let agent_ids: HashSet<_> = [agent].into_iter().collect();
        let ctx = ApplyCtx {
            main,
            human: ct::MemberId(1),
            app_channel,
            agents: &[],
            agent_ids: &agent_ids,
        };

        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                7,
                3,
                MsgSpec {
                    channel: main,
                    author: Some(agent),
                    body: "hello",
                    origin: ct::Origin::ChatTool,
                    reply_to: None,
                    sent_at: 12_345,
                },
            )),
            &ctx,
            &mut state,
        );

        let log = store.log(app_channel).unwrap();
        assert_eq!(log.len(), 1);
        let m = log.get(0).unwrap();
        assert_eq!(m.id, Id(CORE_MESSAGE_BASE + 7));
        assert_eq!(m.author, Author::Agent(agent_id(agent)));
        assert_eq!(&*m.body, "hello");
        assert_eq!(m.sent_at, 12);
        assert_eq!(m.stance, None);
        assert_eq!(state.seen.get(&ct::MessageId(7)), Some(&0));
        assert_eq!(state.by_seq.get(&3), Some(&0));
        assert!(matches!(
            sink.events.as_slice(),
            [StoreEvent::Appended { channel, range }] if *channel == app_channel && range.start == 0 && range.end == 1
        ));

        sink.events.clear();
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                8,
                4,
                MsgSpec {
                    channel: main,
                    author: Some(agent),
                    body: "no",
                    origin: ct::Origin::Refusal,
                    reply_to: None,
                    sent_at: 20_000,
                },
            )),
            &ctx,
            &mut state,
        );
        assert_eq!(
            store.log(app_channel).unwrap().get(1).unwrap().stance,
            Some(Stance::Refusal)
        );
    }

    #[test]
    fn history_vs_live_dedupe_by_core_message_id() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let no_agents = HashSet::new();
        let ctx = ApplyCtx {
            main,
            human: ct::MemberId(1),
            app_channel,
            agents: &[],
            agent_ids: &no_agents,
        };

        let msg = core_msg(
            7,
            1,
            MsgSpec {
                channel: main,
                author: Some(ct::MemberId(2)),
                body: "same",
                origin: ct::Origin::Composer,
                reply_to: None,
                sent_at: 1000,
            },
        );
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(msg.clone()),
            &ctx,
            &mut state,
        );
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(msg),
            &ctx,
            &mut state,
        );

        assert_eq!(store.log(app_channel).unwrap().len(), 1);
        assert_eq!(sink.events.len(), 1);
    }

    #[test]
    fn reply_refs_resolve_to_seen_messages() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let author = ct::MemberId(2);
        let agent_ids: HashSet<_> = [author].into_iter().collect();
        let ctx = ApplyCtx {
            main,
            human: ct::MemberId(1),
            app_channel,
            agents: &[],
            agent_ids: &agent_ids,
        };

        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                1,
                1,
                MsgSpec {
                    channel: main,
                    author: Some(author),
                    body: "parent",
                    origin: ct::Origin::ChatTool,
                    reply_to: None,
                    sent_at: 1000,
                },
            )),
            &ctx,
            &mut state,
        );
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                2,
                2,
                MsgSpec {
                    channel: main,
                    author: Some(author),
                    body: "child",
                    origin: ct::Origin::ChatTool,
                    reply_to: Some(ct::MessageId(1)),
                    sent_at: 2000,
                },
            )),
            &ctx,
            &mut state,
        );

        let child = store.log(app_channel).unwrap().get(1).unwrap();
        let reply = child.reply_to.as_ref().expect("reply ref");
        assert_eq!(reply.message, Id(CORE_MESSAGE_BASE + 1));
        assert_eq!(reply.author, Author::Agent(agent_id(author)));
    }

    #[test]
    fn read_receipts_track_rows_and_emit_updates() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let human = ct::MemberId(1);
        let reader = ct::MemberId(9);
        let no_agents = HashSet::new();
        let ctx = ApplyCtx {
            main,
            human,
            app_channel,
            agents: &[],
            agent_ids: &no_agents,
        };

        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                1,
                1,
                MsgSpec {
                    channel: main,
                    author: Some(human),
                    body: "a",
                    origin: ct::Origin::Composer,
                    reply_to: None,
                    sent_at: 1000,
                },
            )),
            &ctx,
            &mut state,
        );
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                2,
                2,
                MsgSpec {
                    channel: main,
                    author: Some(human),
                    body: "b",
                    origin: ct::Origin::Composer,
                    reply_to: None,
                    sent_at: 2000,
                },
            )),
            &ctx,
            &mut state,
        );
        sink.events.clear();
        sink.notifies = 0;

        let r1 = ct::Receipt {
            member: reader,
            channel: main,
            read_through: 1,
            read_at: 3000,
        };
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Read(r1.clone()),
            &ctx,
            &mut state,
        );
        assert_eq!(state.receipts.get(&reader), Some(&r1));
        assert!(
            matches!(sink.events.as_slice(), [StoreEvent::Receipts { channel, rows }] if *channel == app_channel && rows == &vec![0])
        );
        assert_eq!(sink.notifies, 1);

        sink.events.clear();
        let r2 = ct::Receipt {
            member: reader,
            channel: main,
            read_through: 2,
            read_at: 4000,
        };
        apply(&mut store, &mut sink, CoreEvent::Read(r2), &ctx, &mut state);
        assert!(
            matches!(sink.events.as_slice(), [StoreEvent::Receipts { channel, rows }] if *channel == app_channel && rows == &vec![0, 1])
        );

        sink.events.clear();
        sink.notifies = 0;
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Read(ct::Receipt {
                member: human,
                channel: main,
                read_through: 2,
                read_at: 5000,
            }),
            &ctx,
            &mut state,
        );
        assert!(sink.events.is_empty());
        assert_eq!(sink.notifies, 0);
    }

    #[test]
    fn message_after_receipt_emits_receipt_move_to_new_row() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let human = ct::MemberId(1);
        let reader = ct::MemberId(9);
        let no_agents = HashSet::new();
        let ctx = ApplyCtx {
            main,
            human,
            app_channel,
            agents: &[],
            agent_ids: &no_agents,
        };

        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                1,
                1,
                MsgSpec {
                    channel: main,
                    author: Some(human),
                    body: "a",
                    origin: ct::Origin::Composer,
                    reply_to: None,
                    sent_at: 1000,
                },
            )),
            &ctx,
            &mut state,
        );
        state.receipts.insert(
            reader,
            ct::Receipt {
                member: reader,
                channel: main,
                read_through: 5,
                read_at: 1000,
            },
        );
        sink.events.clear();

        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                2,
                2,
                MsgSpec {
                    channel: main,
                    author: Some(human),
                    body: "b",
                    origin: ct::Origin::Composer,
                    reply_to: None,
                    sent_at: 2000,
                },
            )),
            &ctx,
            &mut state,
        );
        assert!(sink.events.iter().any(|e| matches!(
            e,
            StoreEvent::Receipts { channel, rows } if *channel == app_channel && rows.contains(&1)
        )));
    }

    #[test]
    fn reactions_add_remove_and_toggle_state() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let human = ct::MemberId(1);
        let member = ct::MemberId(2);
        let no_agents = HashSet::new();
        let ctx = ApplyCtx {
            main,
            human,
            app_channel,
            agents: &[],
            agent_ids: &no_agents,
        };

        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                7,
                1,
                MsgSpec {
                    channel: main,
                    author: Some(human),
                    body: "hi",
                    origin: ct::Origin::Composer,
                    reply_to: None,
                    sent_at: 1000,
                },
            )),
            &ctx,
            &mut state,
        );
        sink.events.clear();
        sink.notifies = 0;

        apply(
            &mut store,
            &mut sink,
            CoreEvent::Reaction {
                channel: main,
                message: ct::MessageId(7),
                member,
                emoji: Arc::from("👍"),
                added: true,
            },
            &ctx,
            &mut state,
        );
        assert_eq!(state.reactions.get(&ct::MessageId(7)).unwrap().len(), 1);
        assert!(
            matches!(sink.events.as_slice(), [StoreEvent::Reactions { channel, rows }] if *channel == app_channel && rows == &vec![0])
        );
        assert_eq!(sink.notifies, 1);

        sink.events.clear();
        sink.notifies = 0;
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Reaction {
                channel: main,
                message: ct::MessageId(7),
                member,
                emoji: Arc::from("👍"),
                added: true,
            },
            &ctx,
            &mut state,
        );
        assert!(sink.events.is_empty());
        assert_eq!(sink.notifies, 0);

        sink.events.clear();
        sink.notifies = 0;
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Reaction {
                channel: main,
                message: ct::MessageId(7),
                member,
                emoji: Arc::from("👍"),
                added: false,
            },
            &ctx,
            &mut state,
        );
        assert!(state.reactions.get(&ct::MessageId(7)).unwrap().is_empty());
        assert!(
            matches!(sink.events.as_slice(), [StoreEvent::Reactions { channel, rows }] if *channel == app_channel && rows == &vec![0])
        );
        assert_eq!(sink.notifies, 1);
    }

    #[test]
    fn channel_brands_are_cached_and_rescanned_when_needed() {
        let app_channel = Id(10);
        let mut store = store_with_main(app_channel);
        let agent = |id: u32, brand: model::Brand| model::Agent {
            id: Id(id),
            name: Arc::from("bot"),
            brand,
            state: AgentState::Sleeping,
            presence: None,
            harness: None,
            model: None,
            removable: false,
        };
        let msg = |id: u32, author: Id| model::Message {
            id: Id(id),
            author: Author::Agent(author),
            sent_at: 1,
            body: Arc::from("hi"),
            reply_to: None,
            stance: None,
        };
        store.workspace.agents.push(agent(5, model::Brand::Claude));

        store
            .logs
            .get_mut(&app_channel)
            .unwrap()
            .extend([msg(1, Id(5))]);
        assert_eq!(
            store.channel_brands(app_channel),
            vec![model::Brand::Claude]
        );
        assert_eq!(store.brand_cache[&app_channel].scanned, 1);

        // A new message by a known agent only scans the new tail.
        store
            .logs
            .get_mut(&app_channel)
            .unwrap()
            .extend([msg(2, Id(5))]);
        assert_eq!(
            store.channel_brands(app_channel),
            vec![model::Brand::Claude]
        );
        assert_eq!(store.brand_cache[&app_channel].scanned, 2);

        // An unknown agent leaves the cache unresolved so it is picked up
        // once the workspace knows the agent.
        store
            .logs
            .get_mut(&app_channel)
            .unwrap()
            .extend([msg(3, Id(7))]);
        assert_eq!(
            store.channel_brands(app_channel),
            vec![model::Brand::Claude]
        );
        assert!(store.brand_cache[&app_channel].unresolved);
        store.workspace.agents.push(agent(7, model::Brand::OpenAi));
        assert_eq!(
            store.channel_brands(app_channel),
            vec![model::Brand::Claude, model::Brand::OpenAi]
        );
        assert!(!store.brand_cache[&app_channel].unresolved);

        // A shorter log (project switch) invalidates the scan.
        store.logs.insert(app_channel, model::ChannelLog::default());
        store
            .logs
            .get_mut(&app_channel)
            .unwrap()
            .extend([msg(4, Id(7))]);
        assert_eq!(
            store.channel_brands(app_channel),
            vec![model::Brand::OpenAi]
        );
    }

    #[test]
    fn agent_glow_and_presence_update_workspace() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let agent_core = ct::MemberId(5);
        let app_id = agent_id(agent_core);
        store.workspace.agents.push(model::Agent {
            model: None,
            id: app_id,
            name: Arc::from("bot"),
            brand: model::Brand::OpenAi,
            state: AgentState::Sleeping,
            presence: None,
            harness: None,
            removable: false,
        });
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let no_agents = HashSet::new();
        let ctx = ApplyCtx {
            main,
            human: ct::MemberId(1),
            app_channel,
            agents: &[],
            agent_ids: &no_agents,
        };

        apply(
            &mut store,
            &mut sink,
            CoreEvent::Agent(AgentStatus {
                agent: agent_core,
                channel: main,
                glow: ct::Glow::Active,
                lifecycle: LifecycleState::Active,
                working: false,
                presence: Some(Arc::from("thinking")),
            }),
            &ctx,
            &mut state,
        );

        let a = store
            .workspace
            .agents
            .iter()
            .find(|a| a.id == app_id)
            .unwrap();
        assert_eq!(a.state, AgentState::Active);
        assert_eq!(a.presence.as_deref(), Some("thinking"));
        assert_eq!(sink.notifies, 1);
    }

    #[test]
    fn row_state_follows_lifecycle_not_the_session_glow() {
        // STRM-1119: a sleeping agent keeps the sleeping state even when its
        // session is still open, and an awake idle agent with a closed session
        // is active, not sleeping.
        let sleeping = AgentStatus {
            agent: ct::MemberId(5),
            channel: ct::ChannelId(1),
            glow: ct::Glow::Active,
            lifecycle: LifecycleState::Sleeping,
            working: false,
            presence: Some(Arc::from("working: an earlier turn")),
        };
        let awake_idle = AgentStatus {
            agent: ct::MemberId(5),
            channel: ct::ChannelId(1),
            glow: ct::Glow::Sleeping,
            lifecycle: LifecycleState::Active,
            working: false,
            presence: Some(Arc::from("turn ended without a reply")),
        };
        assert_eq!(
            aggregate_agent_status(&[sleeping]).unwrap().0,
            AgentState::Sleeping
        );
        assert_eq!(
            aggregate_agent_status(&[awake_idle]).unwrap().0,
            AgentState::Active
        );
    }

    #[test]
    fn agent_status_returns_the_current_channel_status() {
        let main = ct::ChannelId(1);
        let app_channel = channel_id(main);
        let project = ct::ProjectId::parse("00000000-0000-0000-0000-000000000003").unwrap();
        let mut store = store_with_main(app_channel);
        attach_core_for_project(&mut store, 1, app_channel, project);
        let member = ct::MemberId(5);
        let agent = agent_id(member);
        let status = AgentStatus {
            agent: member,
            channel: main,
            glow: ct::Glow::Active,
            lifecycle: LifecycleState::Active,
            working: true,
            presence: Some(Arc::from("waiting for approval")),
        };
        let no_agents = HashSet::new();
        let ctx = ApplyCtx {
            main,
            human: ct::MemberId(1),
            app_channel,
            agents: &[],
            agent_ids: &no_agents,
        };
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Agent(status.clone()),
            &ctx,
            &mut state,
        );
        let now = store.agent_status(app_channel, agent).unwrap();
        assert_eq!(now.lifecycle, LifecycleState::Active);
        assert!(now.working);
        assert_eq!(now.presence.as_deref(), Some("waiting for approval"));
        assert_eq!(
            store.agent_status(app_channel, agent_id(ct::MemberId(6))),
            None
        );
    }

    #[test]
    fn agent_activity_at_tracks_every_status_event() {
        // STRM-1120: the quiet clock restarts on any status event, including
        // a repeated presence note, and is cleared when the member goes.
        let main = ct::ChannelId(1);
        let app_channel = channel_id(main);
        let project = ct::ProjectId::parse("00000000-0000-0000-0000-000000000003").unwrap();
        let mut store = store_with_main(app_channel);
        assert_eq!(
            store.agent_activity_at(app_channel, agent_id(ct::MemberId(5))),
            None
        );
        attach_core_for_project(&mut store, 1, app_channel, project);
        let member = ct::MemberId(5);
        let agent = agent_id(member);
        let no_agents = HashSet::new();
        let ctx = ApplyCtx {
            main,
            human: ct::MemberId(1),
            app_channel,
            agents: &[],
            agent_ids: &no_agents,
        };
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let mut note = |store: &mut ChatStore, presence: Option<&str>| {
            apply(
                store,
                &mut sink,
                CoreEvent::Agent(AgentStatus {
                    agent: member,
                    channel: main,
                    glow: ct::Glow::Active,
                    lifecycle: LifecycleState::Active,
                    working: false,
                    presence: presence.map(Arc::from),
                }),
                &ctx,
                &mut state,
            );
        };
        note(&mut store, Some("working: Running tests"));
        let first = store
            .agent_activity_at(app_channel, agent)
            .expect("a status event sets the clock");
        std::thread::sleep(Duration::from_millis(2));
        note(&mut store, Some("working: Running tests"));
        let repeat = store
            .agent_activity_at(app_channel, agent)
            .expect("a repeat event still restarts the clock");
        assert!(repeat > first);
        assert_eq!(
            store.agent_activity_at(channel_id(ct::ChannelId(2)), agent),
            None
        );

        store.core.as_mut().unwrap().invalidate_member(member);
        assert_eq!(store.agent_activity_at(app_channel, agent), None);
    }

    #[test]
    fn live_agent_statuses_follow_the_open_project() {
        let project = ct::ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
        let channel = |id: i64, name: &str| ct::Channel {
            id: ct::ChannelId(id),
            project: project.clone(),
            name: Arc::from(name),
            ordinal: id as u32,
        };
        let open = OpenProject {
            project: ct::Project {
                id: project.clone(),
                name: Arc::from("B"),
                root_path: None,
                created_at: 0,
                archived_at: None,
            },
            main: channel(4, "main"),
            channels: vec![channel(4, "main"), channel(5, "design")],
            all: Vec::new(),
        };
        let status = |id: i64| {
            CoreEvent::Agent(AgentStatus {
                agent: ct::MemberId(5),
                channel: ct::ChannelId(id),
                glow: ct::Glow::Sleeping,
                lifecycle: LifecycleState::Sleeping,
                working: false,
                presence: None,
            })
        };
        // The open project's channels pass, whichever project opened first.
        assert!(live_event_in_open_project(Some(&open), &status(4)));
        assert!(live_event_in_open_project(Some(&open), &status(5)));
        // Another project's channel doesn't leak into this one's agents.
        assert!(!live_event_in_open_project(Some(&open), &status(1)));
        assert!(!live_event_in_open_project(None, &status(4)));
    }

    #[test]
    fn live_messages_held_during_a_switch_land_after_history() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let project = ct::ProjectId::parse("00000000-0000-0000-0000-000000000001").unwrap();
        attach_core_for_project(&mut store, 1, app_channel, project);
        let human = ct::MemberId(1);
        store.core.as_mut().unwrap().link.human = Some(human);
        store.core.as_mut().unwrap().held_live = Some(Vec::new());
        let msg = |id: i64, seq: u64, body: &'static str| {
            core_msg(
                id,
                seq,
                MsgSpec {
                    channel: main,
                    author: Some(human),
                    body,
                    origin: ct::Origin::Composer,
                    reply_to: None,
                    sent_at: 0,
                },
            )
        };
        let mut sink = Sink::default();

        // A live message arrives before the history that precedes it.
        assert!(store.hold_live_message(&msg(3, 3, "live")));
        store.apply_core_event(CoreEvent::Message(msg(2, 2, "history")), &mut sink);
        assert!(store.release_held_live(&mut sink));
        assert!(!store.hold_live_message(&msg(4, 4, "later")));

        let bodies: Vec<String> = store.logs[&app_channel]
            .snapshot()
            .iter()
            .map(|m| m.body.to_string())
            .collect();
        assert_eq!(bodies, vec!["history".to_string(), "live".to_string()]);
    }

    #[test]
    fn status_snapshot_keeps_a_newer_live_status() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let project = ct::ProjectId::parse("00000000-0000-0000-0000-000000000001").unwrap();
        attach_core_for_project(&mut store, 1, app_channel, project);
        store.core.as_mut().unwrap().link.human = Some(ct::MemberId(1));
        let status = |agent: i64, glow: ct::Glow| AgentStatus {
            agent: ct::MemberId(agent),
            channel: main,
            glow,
            lifecycle: lifecycle_from_glow(glow),
            working: false,
            presence: None,
        };
        let mut sink = Sink::default();

        // A live event lands between the reset and the snapshot.
        store.apply_core_event(CoreEvent::Agent(status(5, ct::Glow::Sleeping)), &mut sink);
        store.apply_status_snapshot(
            [status(5, ct::Glow::Active), status(6, ct::Glow::Active)],
            &mut sink,
        );

        let statuses = &store.core.as_ref().unwrap().agent_statuses;
        assert_eq!(
            statuses[&(ct::MemberId(5), main)].glow,
            ct::Glow::Sleeping,
            "the newer live status wins"
        );
        assert_eq!(statuses[&(ct::MemberId(6), main)].glow, ct::Glow::Active);
    }

    #[test]
    fn working_channels_are_in_flight_channels_of_the_open_project() {
        let status =
            |agent: i64, channel: i64, working: bool, presence: Option<&str>| AgentStatus {
                agent: ct::MemberId(agent),
                channel: ct::ChannelId(channel),
                glow: if working {
                    ct::Glow::Active
                } else {
                    ct::Glow::Sleeping
                },
                lifecycle: if working {
                    LifecycleState::Active
                } else {
                    LifecycleState::Sleeping
                },
                working,
                presence: presence.map(Arc::from),
            };
        // Each negative case has a channel of its own, so dropping any one
        // filter puts that channel in the result.
        let open: Vec<ct::ChannelId> = (4..=9).map(ct::ChannelId).collect();
        let members: Vec<ct::MemberId> = (5..=10).map(ct::MemberId).collect();
        let statuses = [
            status(5, 4, true, Some("working")),
            // Backing off, not a turn in flight.
            status(6, 5, false, Some("retrying delivery (2 failed 1m ago)")),
            status(7, 6, true, Some("working: running tests")),
            // A status line that mentions working is not enough on its own.
            status(8, 7, false, Some("working")),
            // No presence at all: the working flag still counts.
            status(10, 8, true, None),
            // Another project's channel number (ids repeat per project).
            status(9, 1, true, Some("working")),
            // A removed agent's last cached status.
            status(11, 9, true, Some("working")),
        ];

        let ids = working_channel_ids(statuses.iter(), &open, &members);
        let expected: HashSet<Id> = [
            channel_id(ct::ChannelId(4)),
            channel_id(ct::ChannelId(6)),
            channel_id(ct::ChannelId(8)),
        ]
        .into_iter()
        .collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn unresponsive_status_beats_a_healthy_channel_regardless_of_order() {
        let agent = ct::MemberId(5);
        let main = ct::ChannelId(1);
        let other = ct::ChannelId(2);
        let red = AgentStatus {
            agent,
            channel: main,
            glow: ct::Glow::Unresponsive,
            lifecycle: LifecycleState::Unresponsive,
            working: false,
            presence: Some(Arc::from("needs sign-in: expired")),
        };
        let green = AgentStatus {
            agent,
            channel: other,
            glow: ct::Glow::Active,
            lifecycle: LifecycleState::Active,
            working: false,
            presence: Some(Arc::from("working")),
        };

        for order in [[red.clone(), green.clone()], [green.clone(), red.clone()]] {
            let (state, presence) = aggregate_agent_status(&order).unwrap();
            assert_eq!(state, AgentState::Unresponsive);
            assert_eq!(presence.as_deref(), Some("needs sign-in: expired"));
        }

        // With nothing red, Active dominates Sleeping and keeps a presence.
        let sleeping = AgentStatus {
            agent,
            channel: main,
            glow: ct::Glow::Sleeping,
            lifecycle: LifecycleState::Sleeping,
            working: false,
            presence: None,
        };
        let (state, presence) = aggregate_agent_status(&[sleeping, green]).unwrap();
        assert_eq!(state, AgentState::Active);
        assert_eq!(presence.as_deref(), Some("working"));
    }

    #[test]
    fn system_origin_messages_become_system_author() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let no_agents = HashSet::new();
        let ctx = ApplyCtx {
            main,
            human: ct::MemberId(1),
            app_channel,
            agents: &[],
            agent_ids: &no_agents,
        };

        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                1,
                1,
                MsgSpec {
                    channel: main,
                    author: Some(ct::MemberId(99)),
                    body: "sys",
                    origin: ct::Origin::System,
                    reply_to: None,
                    sent_at: 1000,
                },
            )),
            &ctx,
            &mut state,
        );
        let m = store.log(app_channel).unwrap().get(0).unwrap();
        assert_eq!(m.author, Author::System);
    }

    #[test]
    fn a_new_chat_is_added_to_the_open_project_and_selected() {
        let main = channel_id(ct::ChannelId(1));
        let mut store = store_with_main(main);
        let project = ct::ProjectId::parse("00000000-0000-0000-0000-000000000001").unwrap();
        attach_core_for_project(&mut store, 7, main, project.clone());
        let channel = ct::Channel {
            id: ct::ChannelId(2),
            project: project.clone(),
            name: Arc::from("new-chat"),
            ordinal: 2,
        };

        let mut sink = Sink::default();
        assert!(store.add_new_channel(channel.clone(), 7, project.as_str(), &mut sink));
        assert_eq!(store.selected, channel_id(channel.id));
        assert!(store.logs.contains_key(&channel_id(channel.id)));
        assert_eq!(store.workspace.channels.len(), 2);
        assert_eq!(store.workspace.channels[1].name.as_ref(), "new-chat");
        assert_eq!(
            store
                .core
                .as_ref()
                .and_then(|a| a.link.open.as_ref())
                .map(|o| o.channels.len()),
            Some(2)
        );
        assert!(matches!(sink.events.last(), Some(StoreEvent::Selected)));

        // A late answer from a previous project must change nothing.
        let stale = ct::Channel {
            id: ct::ChannelId(3),
            project: project.clone(),
            name: Arc::from("new-chat-2"),
            ordinal: 3,
        };
        let mut sink = Sink::default();
        assert!(!store.add_new_channel(stale, 6, project.as_str(), &mut sink));
        assert_eq!(store.workspace.channels.len(), 2);
        assert!(sink.events.is_empty());
    }

    /// Attach a real core link for `project` under `generation`. The async
    /// guard has two layers (project generation and attached core), so a test
    /// with `store.core == None` would pass even with both checks deleted.
    #[test]
    fn launch_picker_shows_only_when_core_has_no_project_open() {
        // No core runtime at all: the picker cannot open folders, stays silent.
        let store = store_with_main(Id(10));
        assert!(!store.launch_needs_picker());

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cc-launch-picker-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        // Core running with no project open: the launch picker shows.
        let link = crate::agents::start_with_in(
            crate::agents::AgentsConfig::default(),
            Vec::new(),
            dir.join("agents.json"),
            dir.join("data"),
            None,
        )
        .unwrap();
        let mut store = store_with_main(Id(10));
        store.no_project_core = Some(link);
        assert!(store.launch_needs_picker());

        // A project open in the attached core: no launch picker.
        let project = ct::ProjectId::parse("00000000-0000-0000-0000-000000000001").unwrap();
        let mut store = store_with_main(Id(10));
        attach_core_for_project(&mut store, 1, Id(10), project);
        assert!(!store.launch_needs_picker());
    }

    fn attach_core_for_project(
        store: &mut ChatStore,
        generation: u64,
        channel: Id,
        project: ct::ProjectId,
    ) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cc-gen-guard-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut link = crate::agents::start_with_in(
            crate::agents::AgentsConfig::default(),
            Vec::new(),
            dir.join("agents.json"),
            dir.join("data"),
            Some(dir.clone()),
        )
        .unwrap();
        let main = ct::Channel {
            id: ct::ChannelId(1),
            project: project.clone(),
            name: Arc::from("main"),
            ordinal: 1,
        };
        link.open = Some(OpenProject {
            project: ct::Project {
                id: project,
                name: Arc::from("A"),
                root_path: None,
                created_at: 0,
                archived_at: None,
            },
            main: main.clone(),
            channels: vec![main],
            all: Vec::new(),
        });
        store.core = Some(Attached {
            link,
            generation,
            channel,
            seen: HashMap::new(),
            by_seq: BTreeMap::new(),
            receipts: HashMap::new(),
            names: HashMap::new(),
            reactions: HashMap::new(),
            pins: Vec::new(),
            claims: ClaimBoard::default(),
            claims_snapshot_inflight: false,
            buffered_claim_events: Vec::new(),
            pin_cache: HashMap::new(),
            pin_snapshot_inflight: false,
            buffered_pin_changes: Vec::new(),
            pin_payload_retries: 0,
            reactions_live: HashSet::new(),
            max_applied_seq: None,
            agent_statuses: HashMap::new(),
            agent_activity_at: HashMap::new(),
            member_versions: HashMap::new(),
            confirm: None,
            pending_approvals: Vec::new(),
            models: HashMap::new(),
            discovering: HashSet::new(),
            stale: HashSet::new(),
            failed_at: HashMap::new(),
            adding: HashSet::new(),
            agent_ids: HashSet::new(),
            former_tokens: Vec::new(),
            human_former_names: Vec::new(),
            ping_answers: None,
            ping_answers_error: None,
            member_ping_answers: HashMap::new(),
            member_ping_answers_error: None,
            protected_paths: None,
            protected_paths_error: None,
            approval_rules: None,
            approval_rules_error: None,
            mode_overrides: None,
            mode_changes: None,
            mode_error: None,
            nicknames: HashMap::new(),
            nicknames_error: None,
            held_live: None,
            _events: Task::ready(()),
        });
    }

    #[test]
    fn removal_drops_stale_statuses_before_a_readd() {
        // Core does not publish a clearing status when an agent is removed.
        // Without this, a re-added (idle) member could inherit an old
        // Active/working record from a channel it is no longer running in.
        let app_channel = Id(10);
        let project = ct::ProjectId::parse("00000000-0000-0000-0000-000000000002").unwrap();
        let mut store = store_with_main(app_channel);
        attach_core_for_project(&mut store, 1, app_channel, project);

        let member = ct::MemberId(5);
        let agent = agent_id(member);
        let channel = ct::ChannelId(1);
        let stale = AgentStatus {
            agent: member,
            channel,
            glow: ct::Glow::Active,
            lifecycle: LifecycleState::Active,
            working: true,
            presence: Some(Arc::from("working: a turn that already ended")),
        };
        store
            .core
            .as_mut()
            .unwrap()
            .agent_statuses
            .insert((member, channel), stale.clone());
        assert!(store.agent_working(agent));

        let captured = store.core.as_ref().unwrap().member_versions.clone();
        store.core.as_mut().unwrap().invalidate_member(member);
        assert!(!store.agent_working(agent));
        let now = store.core.as_ref().unwrap().member_versions.clone();
        assert!(!observation_is_current(&now, &captured, member));

        // A different member's live working status is not collateral damage.
        let other = ct::MemberId(6);
        store.core.as_mut().unwrap().agent_statuses.insert(
            (other, channel),
            AgentStatus {
                agent: other,
                ..stale
            },
        );
        store.core.as_mut().unwrap().invalidate_member(member);
        assert!(store.agent_working(agent_id(other)));
    }

    #[test]
    fn delayed_async_result_from_a_is_dropped_once_b_is_active() {
        use std::collections::HashMap as StdHashMap;

        let app_channel = Id(10);
        let mut store = store_with_main(app_channel);

        // Async work started under A captures A's generation/project.
        let gen_a = store.bump_project_generation();
        let project_a = ct::ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
        store.project_context.identity = Some(project_a.clone());
        store.project_context.lifecycle = crate::project_context::ProjectLifecycle::Open;
        attach_core_for_project(&mut store, gen_a, app_channel, project_a.clone());
        // The guard's second layer must be live too: the core is attached for A.
        assert!(store.core.is_some());

        // B becomes active before A's result is delivered.
        let gen_b = store.bump_project_generation();
        let project_b = ct::ProjectId::parse("5f0c9d1a-7b2e-4e8f-a1c3-9d8e7f6a5b4c").unwrap();
        store.project_context.identity = Some(project_b.clone());
        assert!(store.is_current_generation(gen_b));
        assert!(!store.is_current_generation(gen_a));

        // Deliver A's result through the real ChatStore guarded apply path.
        // With a core attached, dropping either the generation check or the
        // attached-core generation/project check would apply it to B.
        let mut sink = Sink::default();
        store.apply_loaded_ping_answers_result(
            gen_a,
            &project_a,
            Ok(Some(vec!["✅".to_string()])),
            StdHashMap::new(),
            &mut sink,
        );
        assert_eq!(sink.notifies, 0, "stale A result dropped before apply");
        assert!(sink.events.is_empty());
        let attached = store.core.as_ref().unwrap();
        assert_eq!(attached.ping_answers, None, "A's answers never reached B");
        assert!(attached.ping_answers_error.is_none());
        assert!(attached.member_ping_answers.is_empty());

        // A result for the current project still applies, so the test would
        // also catch a guard that dropped everything.
        attach_core_for_project(&mut store, gen_b, app_channel, project_b.clone());
        store.apply_loaded_ping_answers_result(
            gen_b,
            &project_b,
            Ok(Some(vec!["👍".to_string()])),
            StdHashMap::new(),
            &mut sink,
        );
        assert_eq!(sink.notifies, 1, "current B result applies");
        assert_eq!(
            store.core.as_ref().unwrap().ping_answers,
            Some(vec!["👍".to_string()])
        );
    }

    #[test]
    fn read_ack_watermark_requires_applied_history() {
        let channel = Id(10);
        // No applied history: switching away/back before history loads must not ack.
        assert_eq!(ChatStore::read_ack_watermark(None, channel, channel), None);
        // Applied history: ack through the applied seq only.
        assert_eq!(
            ChatStore::read_ack_watermark(Some(42), channel, channel),
            Some(42)
        );
        // Different selected channel: never ack.
        assert_eq!(
            ChatStore::read_ack_watermark(Some(42), channel, Id(99)),
            None
        );
    }

    #[test]
    fn buffered_pin_replay_uses_arrival_order() {
        let a = ct::MessageId(1);
        let b = ct::MessageId(2);
        // Pin A, Pin B, Unpin A, Pin A from an empty snapshot => [A, B].
        let out = ChatStore::replay_buffered_pin_events(
            Vec::new(),
            vec![(a, true), (b, true), (a, false), (a, true)],
        );
        assert_eq!(out, vec![a, b]);
    }

    #[test]
    fn opening_pinned_message_does_not_advance_watermark_but_late_message_does() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let human = ct::MemberId(1);
        let agent_ids: HashSet<_> = HashSet::new();
        let ctx = ApplyCtx {
            main,
            human,
            app_channel,
            agents: &[],
            agent_ids: &agent_ids,
        };
        let mut store = store_with_main(app_channel);
        let mut sink = Sink::default();
        let mut state = ApplyState::default();
        let generation = store.bump_project_generation();
        let project = ct::ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
        attach_core_for_project(&mut store, generation, app_channel, project);

        // Watermark at 300.
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(core_msg(
                300,
                300,
                MsgSpec {
                    channel: main,
                    author: Some(ct::MemberId(2)),
                    body: "m300",
                    origin: ct::Origin::ChatTool,
                    reply_to: None,
                    sent_at: 1,
                },
            )),
            &ctx,
            &mut state,
        );
        assert_eq!(store.core.as_ref().unwrap().max_applied_seq, Some(300));
        let len_before = store.logs.get(&app_channel).unwrap().len();

        // Simulate opening pinned message 301 (off-window): inserted into the
        // log/seen/by_seq like ensure_pinned_message_loaded does, without
        // advancing the watermark.
        let pinned = core_msg(
            301,
            301,
            MsgSpec {
                channel: main,
                author: Some(ct::MemberId(2)),
                body: "pinned-301",
                origin: ct::Origin::ChatTool,
                reply_to: None,
                sent_at: 2,
            },
        );
        let insert_at = len_before;
        store.logs.get_mut(&app_channel).unwrap().insert(
            insert_at,
            Message {
                id: Id(CORE_MESSAGE_BASE.saturating_add(pinned.id.0 as u32)),
                author: Author::Human,
                sent_at: 2,
                body: pinned.body.clone(),
                reply_to: None,
                stance: None,
            },
        );
        state.seen.insert(pinned.id, insert_at);
        state.by_seq.insert(pinned.seq, insert_at);
        assert_eq!(
            store.core.as_ref().unwrap().max_applied_seq,
            Some(300),
            "opening a pin must not advance the watermark on its own"
        );

        // Receiving Message(301) later advances watermark but does not
        // duplicate the row already inserted by the pin open.
        apply(
            &mut store,
            &mut sink,
            CoreEvent::Message(pinned),
            &ctx,
            &mut state,
        );
        assert_eq!(store.core.as_ref().unwrap().max_applied_seq, Some(301));
        assert_eq!(
            store.logs.get(&app_channel).unwrap().len(),
            len_before + 1,
            "message must not be duplicated"
        );
    }

    #[test]
    fn load_reactions_merges_persisted_and_live_by_identity() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let mut store = store_with_main(app_channel);
        let generation = store.bump_project_generation();
        let project = ct::ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
        attach_core_for_project(&mut store, generation, app_channel, project);

        let human = ct::MemberId(1);
        let other = ct::MemberId(2);
        let msg = ct::MessageId(7);

        let attached = store.core.as_mut().unwrap();
        attached.seen.insert(msg, 0);
        // Live event added B before hydration; A existed only in persisted snapshot.
        attached.reactions.insert(
            msg,
            vec![ct::Reaction {
                message: msg,
                channel: main,
                member: other,
                emoji: Arc::from("🔥"),
                created_at: 200,
            }],
        );
        attached
            .reactions_live
            .insert((msg, other, Arc::from("🔥")));

        let persisted = vec![
            ct::Reaction {
                message: msg,
                channel: main,
                member: human,
                emoji: Arc::from("👍"),
                created_at: 100,
            },
            ct::Reaction {
                message: msg,
                channel: main,
                member: other,
                emoji: Arc::from("🔥"),
                created_at: 100,
            },
        ];

        let rows = ChatStore::reconcile_loaded_reactions(attached, persisted);
        assert_eq!(rows, vec![0]);

        let list = attached.reactions.get(&msg).unwrap();
        assert!(
            list.iter()
                .any(|r| r.member == human && r.emoji.as_ref() == "👍"),
            "persisted untouched reaction A must survive hydration"
        );
        assert!(
            list.iter()
                .any(|r| r.member == other && r.emoji.as_ref() == "🔥"),
            "live-added reaction B must survive hydration"
        );
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn load_reactions_preserves_live_removal_and_is_order_independent() {
        let app_channel = Id(10);
        let main = ct::ChannelId(1);
        let human = ct::MemberId(1);
        let other = ct::MemberId(2);
        let msg = ct::MessageId(7);
        let project = ct::ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
        let persisted = vec![ct::Reaction {
            message: msg,
            channel: main,
            member: human,
            emoji: Arc::from("👍"),
            created_at: 100,
        }];

        // Case 1: live removal/addition happened before hydration.
        let mut store = store_with_main(app_channel);
        let generation = store.bump_project_generation();
        attach_core_for_project(&mut store, generation, app_channel, project.clone());
        {
            let attached = store.core.as_mut().unwrap();
            attached.seen.insert(msg, 0);
            // A was removed live (identity touched, not present in live state).
            attached.reactions.insert(msg, vec![]);
            attached
                .reactions_live
                .insert((msg, human, Arc::from("👍")));
            // B was added live.
            attached
                .reactions
                .get_mut(&msg)
                .unwrap()
                .push(ct::Reaction {
                    message: msg,
                    channel: main,
                    member: other,
                    emoji: Arc::from("🔥"),
                    created_at: 200,
                });
            attached
                .reactions_live
                .insert((msg, other, Arc::from("🔥")));
            let rows = ChatStore::reconcile_loaded_reactions(attached, persisted.clone());
            assert_eq!(rows, vec![0]);
        }
        let list = store.core.as_ref().unwrap().reactions.get(&msg).unwrap();
        assert!(
            !list
                .iter()
                .any(|r| r.member == human && r.emoji.as_ref() == "👍"),
            "live removal must not be restored by hydration"
        );
        assert!(
            list.iter()
                .any(|r| r.member == other && r.emoji.as_ref() == "🔥"),
            "live addition must be preserved"
        );
        assert_eq!(list.len(), 1);
        let final_state = list.clone();

        // Case 2: hydration first, then live events, then late hydration.
        let mut store2 = store_with_main(app_channel);
        let generation2 = store2.bump_project_generation();
        attach_core_for_project(&mut store2, generation2, app_channel, project);
        {
            let attached = store2.core.as_mut().unwrap();
            attached.seen.insert(msg, 0);
            // Hydration first.
            let rows = ChatStore::reconcile_loaded_reactions(attached, persisted.clone());
            assert_eq!(rows, vec![0]);
            // Live removal of A.
            if let Some(list) = attached.reactions.get_mut(&msg) {
                list.retain(|r| !(r.member == human && r.emoji.as_ref() == "👍"));
            }
            attached
                .reactions_live
                .insert((msg, human, Arc::from("👍")));
            // Live addition of B.
            attached
                .reactions
                .entry(msg)
                .or_default()
                .push(ct::Reaction {
                    message: msg,
                    channel: main,
                    member: other,
                    emoji: Arc::from("🔥"),
                    created_at: 200,
                });
            attached
                .reactions_live
                .insert((msg, other, Arc::from("🔥")));
            // Late hydration arrives after live events.
            let rows = ChatStore::reconcile_loaded_reactions(attached, persisted);
            assert_eq!(rows, vec![0]);
        }
        let list2 = store2.core.as_ref().unwrap().reactions.get(&msg).unwrap();
        assert!(
            !list2
                .iter()
                .any(|r| r.member == human && r.emoji.as_ref() == "👍"),
            "live removal must remain after late hydration"
        );
        assert!(
            list2
                .iter()
                .any(|r| r.member == other && r.emoji.as_ref() == "🔥"),
            "live addition must remain after late hydration"
        );
        assert_eq!(
            list2, &final_state,
            "final reaction state must be order-independent"
        );
    }

    #[test]
    fn sent_outcome_does_not_claim_failure() {
        let notice = ApprovalNotice {
            request_id: Arc::from("req-1"),
            state: ApprovalOutcomeState::Sent,
            error: None,
        };
        assert_eq!(notice.label(), "Blocked: outcome unknown after reply");
    }

    #[test]
    fn pending_approval_row_shows_who_what_and_where() {
        use chaos_core::approval::{
            ApprovalChoices, ApprovalId, ApprovalOperation, ApprovalProvider, ApprovalRequest,
        };

        let request = ApprovalRequest {
            cc_request_id: ApprovalId(Arc::from("req-1")),
            provider: ApprovalProvider::OpenCodeV2,
            provider_request_ref: Arc::from("p-1"),
            session_id: Arc::from("s1"),
            agent: ct::MemberId(2),
            channel: ct::ChannelId(1),
            turn: None,
            operation: ApprovalOperation {
                action: Arc::from("shell"),
                tool_name: Some(Arc::from("Bash")),
                summary: Some(Arc::from("delete ./build")),
                arguments: None,
                raw: None,
            },
            choices: ApprovalChoices::DecisionVocabulary {
                decisions: vec![Arc::from("once"), Arc::from("reject")],
                raw: None,
            },
            requested_at: 1,
            context: None,
            grantable: false,
        };
        let row = pending_approval_row(
            &request,
            Arc::from("Hy4"),
            Arc::from("Chaos Control"),
            Arc::from("main"),
        );
        assert_eq!(&*row.id, "req-1");
        assert_eq!(&*row.agent, "Hy4");
        assert_eq!(&*row.action, "shell");
        assert_eq!(&*row.project, "Chaos Control");
        assert_eq!(&*row.channel, "main");
        assert_eq!(
            &*row.detail, "delete ./build",
            "summary wins over tool name"
        );

        let mut without_summary = request.clone();
        without_summary.operation.summary = None;
        let row = pending_approval_row(
            &without_summary,
            Arc::from("Hy4"),
            Arc::from("Chaos Control"),
            Arc::from("main"),
        );
        assert_eq!(&*row.detail, "Bash", "tool name is the next honest detail");
    }

    #[test]
    fn claim_and_review_events_drive_the_claim_panel() {
        let app_channel = Id(10);
        let project = ct::ProjectId::parse("00000000-0000-0000-0000-000000000003").unwrap();
        let mut store = store_with_main(app_channel);
        attach_core_for_project(&mut store, 1, app_channel, project);
        {
            let attached = store.core.as_mut().unwrap();
            attached.link.human = Some(ct::MemberId(1));
            attached.names.insert(ct::MemberId(7), Arc::from("Bot"));
            attached.names.insert(ct::MemberId(8), Arc::from("Rev"));
        }
        store
            .logs
            .get_mut(&app_channel)
            .unwrap()
            .extend(vec![Message {
                id: Id(CORE_MESSAGE_BASE + 5),
                author: Author::Human,
                sent_at: 0,
                body: Arc::from("task"),
                reply_to: None,
                stance: None,
            }]);
        store
            .core
            .as_mut()
            .unwrap()
            .seen
            .insert(ct::MessageId(5), 0);
        let mut sink = Sink::default();
        let main = ct::ChannelId(1);

        store.apply_core_event(
            CoreEvent::Claim {
                channel: main,
                message: ct::MessageId(5),
                member: ct::MemberId(7),
                claimed: true,
                claim_id: Some(12),
                claimed_at: 1000,
                model: Some(Arc::from("model-a")),
            },
            &mut sink,
        );
        let view = store
            .claim_view(app_channel, 0)
            .expect("open claim visible");
        assert_eq!(view.status, crate::claims::ClaimStatus::Claimed);
        assert_eq!(&*view.claimant, "Bot");
        assert_eq!(view.claimed_at, 1000);
        assert!(view.can_release);
        assert!(sink.events.iter().any(|event| matches!(
            event,
            StoreEvent::Claims { channel, rows }
                if *channel == app_channel && rows == &vec![0usize]
        )));

        store.apply_core_event(
            CoreEvent::ReviewRequested(chaos_core::engine::ReviewRequest {
                channel: main,
                message: ct::MessageId(5),
                member: ct::MemberId(7),
                claim_id: Some(12),
                eligible: vec![ct::MemberId(8)],
                claimant_model_known: true,
                created_at: 1500,
            }),
            &mut sink,
        );
        let view = store.claim_view(app_channel, 0).unwrap();
        assert_eq!(
            view.request_line().as_deref(),
            Some("Review requested — awaiting a different-model review from Rev.")
        );

        store.apply_core_event(
            CoreEvent::Review {
                channel: main,
                message: ct::MessageId(5),
                member: ct::MemberId(8),
                outcome: ct::ReviewOutcome::Approve,
                reviewer_model: Some(Arc::from("model-b")),
                author_model: Some(Arc::from("model-a")),
                note: Some(Arc::from("lgtm")),
                claim_id: Some(12),
                created_at: 2000,
            },
            &mut sink,
        );
        let view = store.claim_view(app_channel, 0).unwrap();
        assert_eq!(view.status, crate::claims::ClaimStatus::Approved);
        assert_eq!(view.reviews.len(), 1);
        assert_eq!(&*view.reviews[0].reviewer, "Rev");
        assert_eq!(&*view.reviews[0].model_pair, "model-b vs model-a");
        assert!(
            view.request_line().is_none(),
            "the request line hides once the gate is approved"
        );

        store.apply_core_event(
            CoreEvent::Claim {
                channel: main,
                message: ct::MessageId(5),
                member: ct::MemberId(7),
                claimed: false,
                claim_id: Some(12),
                claimed_at: 0,
                model: None,
            },
            &mut sink,
        );
        assert!(store.claim_view(app_channel, 0).is_none());
    }

    #[test]
    fn claim_snapshot_replays_events_buffered_during_the_fetch() {
        let app_channel = Id(10);
        let project = ct::ProjectId::parse("00000000-0000-0000-0000-000000000004").unwrap();
        let mut store = store_with_main(app_channel);
        attach_core_for_project(&mut store, 1, app_channel, project);
        store.core.as_mut().unwrap().claims_snapshot_inflight = true;
        let mut sink = Sink::default();
        let main = ct::ChannelId(1);
        store.apply_core_event(
            CoreEvent::Claim {
                channel: main,
                message: ct::MessageId(5),
                member: ct::MemberId(7),
                claimed: true,
                claim_id: Some(21),
                claimed_at: 1000,
                model: None,
            },
            &mut sink,
        );
        // Buffered while the snapshot is in flight: nothing exposed yet.
        let buffered_view = |store: &ChatStore| {
            store.core.as_ref().unwrap().claims.view(
                ct::MessageId(5),
                |m| Arc::from(format!("member-{}", m.0)),
                true,
            )
        };
        assert!(buffered_view(&store).is_none());
        store.finish_claim_snapshot(Vec::new(), Vec::new(), Vec::new(), &mut sink);
        let view = buffered_view(&store).expect("buffered claim survives the snapshot");
        assert_eq!(view.claimed_at, 1000);
        assert!(!store.core.as_ref().unwrap().claims_snapshot_inflight);
    }

    #[test]
    fn resolving_the_displayed_approval_advances_the_queue() {
        use chaos_core::approval::{
            ApprovalChoices, ApprovalId, ApprovalOperation, ApprovalProvider, ApprovalRequest,
        };

        let request = |id: &str| ApprovalRequest {
            cc_request_id: ApprovalId(Arc::from(id)),
            provider: ApprovalProvider::OpenCodeV2,
            provider_request_ref: Arc::from(id),
            session_id: Arc::from("s1"),
            agent: ct::MemberId(2),
            channel: ct::ChannelId(1),
            turn: None,
            operation: ApprovalOperation {
                action: Arc::from("shell"),
                tool_name: None,
                summary: None,
                arguments: None,
                raw: None,
            },
            choices: ApprovalChoices::DecisionVocabulary {
                decisions: vec![Arc::from("once"), Arc::from("reject")],
                raw: None,
            },
            requested_at: 1,
            context: None,
            grantable: false,
        };

        let mut pending = vec![request("first"), request("second")];
        assert!(drop_pending_approval(
            &mut pending,
            &ApprovalId(Arc::from("first"))
        ));
        assert_eq!(pending.len(), 1);
        assert_eq!(&*pending[0].cc_request_id.0, "second");

        // A queued request resolving elsewhere must not disturb the displayed one.
        assert!(!drop_pending_approval(
            &mut pending,
            &ApprovalId(Arc::from("missing"))
        ));
        assert_eq!(pending.len(), 1);
        assert_eq!(&*pending[0].cc_request_id.0, "second");
    }
}

/// STRM-999: app/store-level project state-transition regressions.
///
/// Core-level boundaries live in `crates/core/tests/project_state.rs`; these
/// exercise the store transitions the UI drives: opening a folder from the
/// no-project state, archiving/deleting the active project (including the
/// last-project guard), recovering from an invalid folder, and switching
/// projects without leaking selection, routing or cached catalog identity.
#[cfg(test)]
mod project_transition_tests {
    use super::*;
    use gpui::{AppContext, Entity, Subscription, TestAppContext};
    use std::{cell::RefCell, path::PathBuf, rc::Rc};

    struct Scratch {
        root: PathBuf,
        data: PathBuf,
        folder_a: PathBuf,
        folder_b: PathBuf,
    }

    impl Scratch {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("cc-{name}-{}", uuid::Uuid::new_v4()));
            let data = root.join("data");
            let folder_a = root.join("project-a");
            let folder_b = root.join("project-b");
            std::fs::create_dir_all(&data).unwrap();
            Self {
                root,
                data,
                folder_a,
                folder_b,
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[derive(Default)]
    struct Observed {
        new_chat_failures: Vec<(String, bool)>,
        action_failures: Vec<(String, String)>,
        delete_questions: Vec<(String, bool)>,
        archive_questions: Vec<String>,
        selected_events: usize,
        chats_events: usize,
        slash_results: Vec<(bool, String)>,
    }

    fn init_store(cx: &mut TestAppContext, scratch: &Scratch) -> Entity<ChatStore> {
        cx.update(|cx| {
            ui::init(cx);
            crate::settings::init(cx);
        });
        // Store tasks await core work on a real tokio runtime; allow them to
        // stay parked between executor ticks while a test polls.
        cx.executor().allow_parking();
        let data = scratch.data.clone();
        cx.update(|cx| {
            cx.new(|_| {
                let mut store = ChatStore::new(model::sample());
                store.data_dir = data;
                store
            })
        })
    }

    fn observe(
        cx: &TestAppContext,
        store: &Entity<ChatStore>,
    ) -> (Rc<RefCell<Observed>>, Subscription) {
        let observed = Rc::new(RefCell::new(Observed::default()));
        let sink = observed.clone();
        let subscription = cx.update(|cx| {
            cx.subscribe(store, move |_, event: &StoreEvent, _| {
                let mut o = sink.borrow_mut();
                match event {
                    StoreEvent::NewChatFailed { error, launch, .. } => {
                        o.new_chat_failures.push((error.to_string(), *launch));
                    }
                    StoreEvent::ActionFailed { title, body } => {
                        o.action_failures
                            .push((title.to_string(), body.to_string()));
                    }
                    StoreEvent::PaneRequested(PaneContent::ProjectDelete(q)) => {
                        o.delete_questions.push((q.name.to_string(), q.is_last));
                    }
                    StoreEvent::PaneRequested(PaneContent::ProjectArchive(q)) => {
                        o.archive_questions.push(q.name.to_string());
                    }
                    StoreEvent::Selected => o.selected_events += 1,
                    StoreEvent::Chats => o.chats_events += 1,
                    StoreEvent::SlashCommandResult { ok, message } => {
                        o.slash_results.push((*ok, message.to_string()));
                    }
                    _ => {}
                }
            })
        });
        (observed, subscription)
    }

    fn start_no_project(scratch: &Scratch) -> CoreLink {
        agents::start_with_in(
            agents::AgentsConfig::default(),
            Vec::new(),
            scratch.data.join("agents.json"),
            scratch.data.clone(),
            None,
        )
        .expect("core should start without a project")
    }

    fn open_scratch_folder(scratch: &Scratch) -> PathBuf {
        std::fs::create_dir_all(&scratch.folder_a).unwrap();
        scratch.folder_a.clone()
    }

    async fn wait_for(
        cx: &mut TestAppContext,
        what: &str,
        mut condition: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        for _ in 0..2000 {
            cx.run_until_parked();
            if condition(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for {what}");
    }

    fn open_id(cx: &mut TestAppContext, store: &Entity<ChatStore>) -> Option<String> {
        cx.update(|cx| {
            store.read_with(cx, |store, _| {
                store.open_project_id().map(|id| id.to_string())
            })
        })
    }

    #[gpui::test]
    async fn opening_and_archiving_a_project_round_trips_through_no_project(
        cx: &mut TestAppContext,
    ) {
        let scratch = Scratch::new("project-open-archive");
        let folder = open_scratch_folder(&scratch);
        let store = init_store(cx, &scratch);
        let (observed, _sub) = observe(cx, &store);

        let link = start_no_project(&scratch);
        cx.update(|cx| {
            store.update(cx, |store, cx| store.attach_core(link, cx));
        });

        // No project: the picker is needed, nothing is selected, nothing sends.
        cx.read(|cx| {
            let store = store.read(cx);
            assert!(!store.has_core());
            assert!(store.has_chat_source());
            assert!(store.launch_needs_picker());
            assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Closed);
            assert!(store.open_project_id().is_none());
            assert!(store.selected_channel().is_none());
            assert_eq!(store.send_route(), SendRoute::Unwired);
        });

        // Open a valid folder: the store attaches it and selects its #main.
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_folder_at_launch(folder.clone(), cx)
            });
        });
        wait_for(cx, "project A to open", |cx| open_id(cx, &store).is_some()).await;
        let project_a = open_id(cx, &store).unwrap();
        let generation_a = cx.update(|cx| {
            store.read_with(cx, |store, _| {
                assert!(store.has_core());
                assert!(!store.launch_needs_picker());
                assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Open);
                assert_eq!(
                    store
                        .project_context()
                        .identity
                        .as_ref()
                        .map(|id| id.to_string()),
                    Some(project_a.clone())
                );
                assert!(store.project_context().location.path.is_some());
                let channel = store.selected_channel().expect("main selected");
                assert_eq!(channel.name.as_ref(), "main");
                assert_eq!(store.send_route(), SendRoute::Core);
                assert_eq!(store.workspace().channels.len(), 1);
                assert!(store.core.as_ref().is_some_and(|a| a.link.open.is_some()));
                assert!(store.no_project_core.is_none());
                store.project_generation
            })
        });
        assert!(generation_a > 0);

        // Archive the open project: board the confirm question, then confirm.
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.request_archive_project(&project_a, cx)
            });
        });
        {
            let o = observed.borrow();
            assert_eq!(o.archive_questions.len(), 1);
            assert!(o.archive_questions[0].contains("project-a"));
        }

        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.confirm_archive_project(&project_a, cx)
            });
        });
        wait_for(cx, "archive to return to no-project", |cx| {
            cx.read(|cx| {
                let store = store.read(cx);
                !store.has_core() && store.open_project_id().is_none()
            })
        })
        .await;

        // Back to no-project: channels/logs cleared, picker returns, nothing
        // routes, and the archived project leaves the active catalog.
        cx.read(|cx| {
            let store = store.read(cx);
            assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Closed);
            assert!(store.project_context().identity.is_none());
            assert!(store.has_chat_source());
            assert!(store.launch_needs_picker());
            assert!(store.workspace().channels.is_empty());
            assert!(store.selected_channel().is_none());
            assert_eq!(store.send_route(), SendRoute::Unwired);
            assert!(store.logs.is_empty());
            assert!(store.brand_cache.is_empty());
            assert!(store.core.is_none());
            assert!(store.no_project_core.is_some());
        });
        wait_for(cx, "archived catalog to show project A", |cx| {
            cx.read(|cx| {
                let store = store.read(cx);
                store
                    .archived_chats()
                    .iter()
                    .any(|p| p.id.as_ref() == project_a)
            })
        })
        .await;
        cx.read(|cx| {
            let store = store.read(cx);
            assert!(
                !store.chats().iter().any(|p| p.id.as_ref() == project_a),
                "archived project must leave the active catalog"
            );
        });

        // Reopening the folder revives the archived project instead of
        // stranding the store in no-project.
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_folder_at_launch(folder.clone(), cx)
            });
        });
        wait_for(cx, "project A to reopen", |cx| {
            open_id(cx, &store).as_deref() == Some(project_a.as_str())
        })
        .await;
        cx.read(|cx| {
            let store = store.read(cx);
            assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Open);
            assert_eq!(store.send_route(), SendRoute::Core);
            assert_eq!(
                store.selected_channel().map(|c| c.name.as_ref()),
                Some("main")
            );
        });
        wait_for(cx, "reopened project to return to active catalog", |cx| {
            cx.read(|cx| {
                let store = store.read(cx);
                store.chats().iter().any(|p| p.id.as_ref() == project_a)
                    && store
                        .archived_chats()
                        .iter()
                        .all(|p| p.id.as_ref() != project_a)
            })
        })
        .await;
    }

    #[gpui::test]
    async fn deleting_the_active_project_respects_last_project_and_returns_to_no_project(
        cx: &mut TestAppContext,
    ) {
        let scratch = Scratch::new("project-delete");
        let folder_a = open_scratch_folder(&scratch);
        std::fs::create_dir_all(&scratch.folder_b).unwrap();
        let store = init_store(cx, &scratch);
        let (observed, _sub) = observe(cx, &store);

        let link = start_no_project(&scratch);
        cx.update(|cx| {
            store.update(cx, |store, cx| store.attach_core(link, cx));
        });

        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_folder_at_launch(folder_a.clone(), cx)
            });
        });
        wait_for(cx, "project A to open", |cx| open_id(cx, &store).is_some()).await;
        let project_a = open_id(cx, &store).unwrap();

        // Deleting the only project asks with is_last and is refused by core;
        // the store must stay open and surface the failure.
        cx.update(|cx| {
            store.update(cx, |store, cx| store.request_delete_project(&project_a, cx));
        });
        {
            let o = observed.borrow();
            assert_eq!(o.delete_questions.len(), 1);
            assert!(o.delete_questions[0].1, "sole project must be marked last");
        }
        cx.update(|cx| {
            store.update(cx, |store, cx| store.confirm_delete_project(&project_a, cx));
        });
        wait_for(cx, "last-project delete refusal", |_| {
            !observed.borrow().action_failures.is_empty()
        })
        .await;
        {
            let o = observed.borrow();
            assert!(
                o.action_failures
                    .iter()
                    .any(|(title, body)| title.contains("Could not delete project")
                        && body.contains("last project cannot be deleted")),
                "unexpected failures: {:?}",
                o.action_failures
            );
        }
        cx.read(|cx| {
            let store = store.read(cx);
            assert_eq!(
                store.open_project_id().map(|id| id.to_string()),
                Some(project_a.clone()),
                "refused delete must leave the project open"
            );
            assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Open);
            assert_eq!(store.send_route(), SendRoute::Core);
            assert!(store.has_core());
        });

        // Open B too: switching keeps A known, so deleting the active B is
        // allowed and returns the store to no-project with A in the catalog.
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_folder_at_launch(scratch.folder_b.clone(), cx)
            });
        });
        wait_for(cx, "project B to open", |cx| {
            open_id(cx, &store).is_some_and(|id| id != project_a)
        })
        .await;
        let project_b = open_id(cx, &store).unwrap();
        cx.update(|cx| {
            store.update(cx, |store, cx| store.request_delete_project(&project_b, cx));
        });
        {
            let o = observed.borrow();
            assert_eq!(o.delete_questions.len(), 2);
            assert!(
                !o.delete_questions[1].1,
                "a second project means the delete is not the last-project boundary"
            );
        }
        cx.update(|cx| {
            store.update(cx, |store, cx| store.confirm_delete_project(&project_b, cx));
        });
        wait_for(cx, "deleting active B to return to no-project", |cx| {
            cx.read(|cx| {
                let store = store.read(cx);
                !store.has_core() && store.open_project_id().is_none()
            })
        })
        .await;

        cx.read(|cx| {
            let store = store.read(cx);
            assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Closed);
            assert!(store.project_context().identity.is_none());
            assert!(store.launch_needs_picker());
            assert!(store.workspace().channels.is_empty());
            assert!(store.selected_channel().is_none());
            assert_eq!(store.send_route(), SendRoute::Unwired);
            assert!(store.logs.is_empty());
        });
        wait_for(cx, "catalog to drop B and keep A", |cx| {
            cx.read(|cx| {
                let store = store.read(cx);
                let ids: Vec<&str> = store.chats().iter().map(|p| p.id.as_ref()).collect();
                ids.contains(&project_a.as_str()) && !ids.contains(&project_b.as_str())
            })
        })
        .await;

        // The remaining project can still be opened after the failed last
        // delete and the successful delete of B.
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_folder_at_launch(folder_a.clone(), cx)
            });
        });
        wait_for(cx, "project A to open again", |cx| {
            open_id(cx, &store).as_deref() == Some(project_a.as_str())
        })
        .await;
        assert_eq!(cx.read(|cx| store.read(cx).send_route()), SendRoute::Core);
    }

    #[gpui::test]
    async fn invalid_folder_failure_is_recoverable_for_retry(cx: &mut TestAppContext) {
        let scratch = Scratch::new("project-invalid-retry");
        let target = scratch.root.join("corrected-folder");
        // The path exists as a regular file, so the first open is rejected.
        std::fs::write(&target, "not a directory").unwrap();

        let store = init_store(cx, &scratch);
        let (observed, _sub) = observe(cx, &store);
        let link = start_no_project(&scratch);
        cx.update(|cx| {
            store.update(cx, |store, cx| store.attach_core(link, cx));
        });

        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_folder_at_launch(target.clone(), cx)
            });
        });
        cx.run_until_parked();
        {
            let o = observed.borrow();
            assert_eq!(o.new_chat_failures.len(), 1);
            let (error, launch) = &o.new_chat_failures[0];
            assert!(*launch, "retry must stay in launch mode");
            assert!(
                error.contains("Not a directory"),
                "unexpected error: {error}"
            );
        }
        cx.read(|cx| {
            let store = store.read(cx);
            assert!(
                !store.folder_open_inflight,
                "a rejected folder must clear the in-flight guard"
            );
            assert!(store.open_project_id().is_none());
            assert!(store.launch_needs_picker());
            assert!(store.has_chat_source());
            assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Closed);
        });

        // Correct the path and retry: the same store now opens the project.
        std::fs::remove_file(&target).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let generation_before = cx.read(|cx| store.read(cx).project_generation());
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_folder_at_launch(target.clone(), cx)
            });
        });
        wait_for(cx, "corrected folder to open", |cx| {
            open_id(cx, &store).is_some()
        })
        .await;
        cx.read(|cx| {
            let store = store.read(cx);
            assert_eq!(observed.borrow().new_chat_failures.len(), 1);
            assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Open);
            assert!(store.project_generation() > generation_before);
            assert_eq!(store.send_route(), SendRoute::Core);
            assert_eq!(
                store.selected_channel().map(|c| c.name.as_ref()),
                Some("main")
            );
        });
    }

    #[gpui::test]
    async fn switching_projects_resets_selection_recents_routing_and_catalog(
        cx: &mut TestAppContext,
    ) {
        let scratch = Scratch::new("project-switch");
        let folder_a = open_scratch_folder(&scratch);
        std::fs::create_dir_all(&scratch.folder_b).unwrap();
        let store = init_store(cx, &scratch);
        let _sub = observe(cx, &store);
        let link = start_no_project(&scratch);
        cx.update(|cx| {
            store.update(cx, |store, cx| store.attach_core(link, cx));
        });

        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_folder_at_launch(folder_a.clone(), cx)
            });
        });
        wait_for(cx, "project A to open", |cx| open_id(cx, &store).is_some()).await;
        let project_a = open_id(cx, &store).unwrap();
        let main_a = cx.read(|cx| store.read(cx).selected_channel().expect("A main").id);

        // A second room in A: creating it selects it, which also makes send
        // routing unwired (only #main is wired) and caches a brand scan.
        cx.update(|cx| {
            store.update(cx, |store, cx| store.create_chat(cx));
        });
        wait_for(cx, "new chat in A", |cx| {
            cx.read(|cx| {
                let store = store.read(cx);
                store.workspace().channels.len() == 2 && store.selected() != main_a
            })
        })
        .await;
        let extra_a = cx.read(|cx| store.read(cx).selected());
        cx.update(|cx| {
            store.update(cx, |store, _| {
                store.brand_cache.insert(
                    main_a,
                    BrandScan {
                        scanned: 3,
                        brands: vec![model::Brand::Claude],
                        unresolved: false,
                    },
                );
            });
        });
        cx.read(|cx| {
            let store = store.read(cx);
            assert_eq!(
                store.selected_channel().map(|c| c.name.as_ref()),
                Some("new-chat")
            );
            assert_eq!(store.send_route(), SendRoute::Unwired);
            assert_eq!(
                store.core.as_ref().map(|a| a.channel),
                Some(main_a),
                "core stays wired to A's #main even when another room is selected"
            );
        });

        // Switch to B through the folder-open path (in-place project swap).
        let generation_a = cx.read(|cx| store.read(cx).project_generation());
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_folder_at_launch(scratch.folder_b.clone(), cx)
            });
        });
        wait_for(cx, "project B to open", |cx| {
            open_id(cx, &store).is_some_and(|id| id != project_a)
        })
        .await;
        let project_b = open_id(cx, &store).unwrap();
        cx.read(|cx| {
            let store = store.read(cx);
            assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Open);
            assert_eq!(
                store
                    .project_context()
                    .identity
                    .as_ref()
                    .map(|id| id.to_string()),
                Some(project_b.clone())
            );
            assert!(store.project_generation() > generation_a);
            // Selection, channels, logs and brand cache belong to B now.
            assert_ne!(store.selected(), extra_a);
            assert_eq!(
                store.selected_channel().map(|c| c.name.as_ref()),
                Some("main")
            );
            assert_eq!(store.workspace().channels.len(), 1);
            assert_eq!(store.workspace().channels[0].name.as_ref(), "main");
            assert_eq!(store.send_route(), SendRoute::Core);
            assert_eq!(
                store
                    .core
                    .as_ref()
                    .and_then(|a| a.link.main())
                    .map(channel_id),
                Some(store.selected())
            );
            assert!(store.logs.contains_key(&store.selected()));
            assert_eq!(store.logs.len(), 1);
            assert!(
                store.brand_cache.is_empty(),
                "cached agent brands from A must not leak into B"
            );
        });

        // The cross-project catalog marks B current and keeps A distinct.
        wait_for(cx, "catalog to mark B current", |cx| {
            cx.read(|cx| {
                let store = store.read(cx);
                store
                    .chats()
                    .first()
                    .is_some_and(|p| p.id.as_ref() == project_b && p.current)
            })
        })
        .await;
        cx.read(|cx| {
            let store = store.read(cx);
            let groups = store.chats();
            let a = groups
                .iter()
                .find(|p| p.id.as_ref() == project_a)
                .expect("A in catalog");
            let b = groups
                .iter()
                .find(|p| p.id.as_ref() == project_b)
                .expect("B in catalog");
            assert!(!a.current);
            assert!(b.current);
            assert_eq!(b.chats.len(), 1);
            assert_eq!(b.chats[0].name.as_ref(), "main");
            assert!(
                a.chats.iter().any(|c| c.name.as_ref() == "new-chat"),
                "A's rooms stay under A, not B"
            );
        });

        // Switch back through the cross-project chat list: A's #main is
        // selected (not its old extra room) and routing is wired again.
        let generation_b = cx.read(|cx| store.read(cx).project_generation());
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.open_chat(Arc::from(project_a.as_str()), None, cx)
            });
        });
        wait_for(cx, "switching back to A", |cx| {
            open_id(cx, &store).as_deref() == Some(project_a.as_str())
        })
        .await;
        cx.read(|cx| {
            let store = store.read(cx);
            assert_eq!(store.project_context().lifecycle, ProjectLifecycle::Open);
            assert!(store.project_generation() > generation_b);
            assert_eq!(store.workspace().channels.len(), 2);
            assert_eq!(
                store.selected_channel().map(|c| c.name.as_ref()),
                Some("main")
            );
            assert_eq!(store.selected(), main_a);
            assert_eq!(store.send_route(), SendRoute::Core);
            assert_eq!(
                store
                    .core
                    .as_ref()
                    .and_then(|a| a.link.main())
                    .map(channel_id),
                Some(main_a)
            );
            assert!(store.logs.contains_key(&main_a));
            assert!(store.logs.contains_key(&extra_a));
            assert_eq!(store.logs.len(), 2);
            assert!(store.brand_cache.is_empty());
        });
    }

    #[gpui::test]
    async fn slash_mode_commands_route_through_the_audited_mode_gate(cx: &mut TestAppContext) {
        let scratch = Scratch::new("slash-commands");
        let folder = open_scratch_folder(&scratch);
        let store = init_store(cx, &scratch);
        let (observed, _sub) = observe(cx, &store);

        // The composer's candidates are the built-in commands, and parsing is
        // case-tolerant with arguments kept after the command token.
        cx.read(|cx| {
            let names: Vec<String> = store
                .read(cx)
                .slash_command_candidates()
                .into_iter()
                .map(|c| c.name.to_string())
                .collect();
            for expected in ["yolo", "accept-edits", "ask-all", "mode", "help"] {
                assert!(names.iter().any(|n| n == expected), "{expected} listed");
            }
        });
        let parsed = parse_slash_command("  /MODE  yolo ").unwrap();
        assert_eq!(parsed.name.as_ref(), "mode");
        assert_eq!(parsed.arguments, "yolo");
        assert!(parse_slash_command("/").is_none());
        assert!(parse_slash_command("hello").is_none());

        // Unknown slash text is left for the composer to post as a message;
        // /help is handled and lists the commands in a result event.
        cx.update(|cx| {
            let handled = store.update(cx, |store, cx| {
                store.dispatch_slash_command(
                    parse_slash_command("/tmp/notes.txt please").unwrap(),
                    cx,
                )
            });
            assert!(!handled);
            let handled = store.update(cx, |store, cx| {
                store.dispatch_slash_command(parse_slash_command("/help").unwrap(), cx)
            });
            assert!(handled);
        });
        {
            let o = observed.borrow();
            assert_eq!(o.slash_results.len(), 1);
            assert!(o.slash_results[0].0);
            assert!(o.slash_results[0].1.contains("/yolo"));
        }

        // Without an open project /yolo is handled but reports why it did not
        // write rather than silently posting text.
        cx.update(|cx| {
            let handled = store.update(cx, |store, cx| {
                store.dispatch_slash_command(parse_slash_command("/yolo").unwrap(), cx)
            });
            assert!(handled);
        });
        {
            let o = observed.borrow();
            assert_eq!(o.slash_results.len(), 2);
            assert!(!o.slash_results[1].0);
            assert!(
                o.slash_results[1]
                    .1
                    .contains("Cannot change the execution mode")
            );
        }

        // Open a project: /yolo writes the project override through the same
        // audited gate as Settings, and /mode reads it back.
        let link = start_no_project(&scratch);
        cx.update(|cx| {
            store.update(cx, |store, cx| store.attach_core(link, cx));
        });
        cx.update(|cx| {
            store.update(cx, |store, cx| store.open_folder_at_launch(folder, cx));
        });
        wait_for(cx, "project to open", |cx| open_id(cx, &store).is_some()).await;

        cx.update(|cx| {
            let handled = store.update(cx, |store, cx| {
                store.dispatch_slash_command(parse_slash_command("/yolo").unwrap(), cx)
            });
            assert!(handled);
        });
        wait_for(cx, "YOLO mode override", |cx| {
            cx.read(|cx| {
                store.read(cx).mode_setting().is_some_and(|setting| {
                    setting
                        .overrides
                        .iter()
                        .any(|o| o.scope == ModeScope::Project && o.mode == ExecutionMode::Yolo)
                })
            })
        })
        .await;
        {
            let o = observed.borrow();
            assert!(
                o.slash_results
                    .iter()
                    .any(|(ok, msg)| *ok && msg.contains("YOLO"))
            );
        }

        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.dispatch_slash_command(parse_slash_command("/mode").unwrap(), cx)
            });
        });
        {
            let o = observed.borrow();
            assert!(
                o.slash_results
                    .iter()
                    .any(|(ok, msg)| { *ok && msg.starts_with("Project execution mode: YOLO") })
            );
        }

        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.dispatch_slash_command(parse_slash_command("/mode default").unwrap(), cx)
            });
        });
        wait_for(cx, "mode override cleared", |cx| {
            cx.read(|cx| {
                store.read(cx).mode_setting().is_some_and(|setting| {
                    !setting
                        .overrides
                        .iter()
                        .any(|o| o.scope == ModeScope::Project)
                })
            })
        })
        .await;
    }
}
