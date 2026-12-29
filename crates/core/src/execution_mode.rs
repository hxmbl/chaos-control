//! Execution modes and per-harness permission capability contract (STRM-920).
//!
//! This is the shared, fail-closed model: modes describe what Chaos Control
//! intends, capabilities describe what a harness can actually be made to do.
//! Anything unverified is unsupported and must fail closed (no silent allow).

use serde::{Deserialize, Serialize};

/// Canonical execution mode. Default is [`ExecutionMode::AskAll`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    /// Reads/searches allowed; edits/commands/fetches/unknown require approval.
    #[default]
    AskAll,
    /// Reads/searches/edits allowed; commands queued; fetches/unknown require approval.
    AcceptEdits,
    /// Everything allowed (within harness limits). Still no mode-change authority for agents.
    Yolo,
}

impl ExecutionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AskAll => "ask-all",
            Self::AcceptEdits => "accept-edits",
            Self::Yolo => "yolo",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::AskAll => "Ask all",
            Self::AcceptEdits => "Accept edits",
            Self::Yolo => "YOLO",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ask-all" => Some(Self::AskAll),
            "accept-edits" => Some(Self::AcceptEdits),
            "yolo" => Some(Self::Yolo),
            _ => None,
        }
    }
}

/// Operation kind used for mode decisions. Missing/unfamiliar kinds are treated
/// as unknown, never as a read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperationKind {
    Read,
    Search,
    Edit,
    Delete,
    Move,
    Command,
    Fetch,
    Unknown,
}

impl OperationKind {
    pub const fn is_read_like(self) -> bool {
        matches!(self, Self::Read | Self::Search)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Search => "search",
            Self::Edit => "edit",
            Self::Delete => "delete",
            Self::Move => "move",
            Self::Command => "command",
            Self::Fetch => "fetch",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "search" => Some(Self::Search),
            "edit" => Some(Self::Edit),
            "delete" => Some(Self::Delete),
            "move" => Some(Self::Move),
            "command" => Some(Self::Command),
            "fetch" => Some(Self::Fetch),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// Whether Chaos Control can enforce/observe a mode for a harness.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModeSupport {
    /// Verified end-to-end for the pinned harness/protocol version.
    Supported,
    /// Known to be unavailable / not controllable; must fail closed.
    #[default]
    Unsupported,
}

impl ModeSupport {
    pub const fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }
}

/// Whether a harness exposes the target path of an operation, so the adapter
/// can classify it against the protected-path list (STRM-922). This is part
/// of STRM-920's per-harness capability matrix; anything short of exposed is
/// fail-closed (unknown path goes to approval).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PathExposure {
    /// The protocol carries file locations and/or raw tool input
    /// (ACP v1/v2 `toolCall.locations` + `rawInput`). Adapter reads both,
    /// including earlier tool-call updates the permission ask patches.
    ProtocolExposed,
    /// The native API exposes action + resources/tool arguments (OpenCode v2
    /// `permission.asked` + correlated `session.tool.*` input); best effort,
    /// unverified live for every action shape.
    ActionFields,
    /// No path is exposed; operations fail closed to approval.
    #[default]
    Unavailable,
}

impl PathExposure {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProtocolExposed => "protocol-exposed",
            Self::ActionFields => "action-fields",
            Self::Unavailable => "unavailable",
        }
    }

    /// Only an explicitly observed path source may classify; everything else
    /// fails closed.
    pub const fn can_classify(self) -> bool {
        !matches!(self, Self::Unavailable)
    }
}

/// Per-harness, per-mode capability contract. Unverified means unsupported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessModeCapabilities {
    pub harness_id: &'static str,
    pub ask_all: ModeSupport,
    pub accept_edits: ModeSupport,
    pub yolo: ModeSupport,
    /// Whether/how this harness exposes operation target paths for the
    /// protected-path policy (STRM-922).
    pub target_paths: PathExposure,
    /// Human-readable note/evidence pointer (kept short).
    pub note: &'static str,
}

impl HarnessModeCapabilities {
    pub const fn support_for(self, mode: ExecutionMode) -> ModeSupport {
        match mode {
            ExecutionMode::AskAll => self.ask_all,
            ExecutionMode::AcceptEdits => self.accept_edits,
            ExecutionMode::Yolo => self.yolo,
        }
    }
}

/// Conservative default: nothing verified as a mode-control contract.
/// Approval mediation evidence exists separately in docs/agents.md; this matrix
/// tracks mode-setting/enforcement capability, not approval-broker coverage.
pub const UNSUPPORTED: HarnessModeCapabilities = HarnessModeCapabilities {
    harness_id: "",
    ask_all: ModeSupport::Unsupported,
    accept_edits: ModeSupport::Unsupported,
    yolo: ModeSupport::Unsupported,
    target_paths: PathExposure::Unavailable,
    note: "No verified mode-control contract; fail closed.",
};

/// Target-path exposure for a harness's configured transport (STRM-922).
/// Every preset is driven over ACP (which carries `locations`/`rawInput`),
/// except native OpenCode v2 (action/resources + correlated tool arguments).
pub const fn path_exposure_for_harness(harness_id: &'static str) -> PathExposure {
    if str_eq(harness_id, "opencode") {
        PathExposure::ActionFields
    } else {
        PathExposure::ProtocolExposed
    }
}

const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

pub const fn capabilities_for_harness(harness_id: &'static str) -> HarnessModeCapabilities {
    if str_eq(harness_id, "codex") {
        return HarnessModeCapabilities {
            harness_id,
            ask_all: ModeSupport::Supported,
            accept_edits: ModeSupport::Supported,
            yolo: ModeSupport::Supported,
            target_paths: PathExposure::ProtocolExposed,
            note: "Verified: codex-acp 2.13.0 ACP v1 with INITIAL_AGENT_MODE=read-only.",
        };
    }
    // Fail closed for all modes until a per-harness adapter is verified.
    // STRM-920 requires a capability matrix pinned to harness/protocol version.
    // Path exposure is recorded now for STRM-922's protected-path policy.
    HarnessModeCapabilities {
        harness_id,
        target_paths: path_exposure_for_harness(harness_id),
        ..UNSUPPORTED
    }
}

pub const fn default_mode() -> ExecutionMode {
    ExecutionMode::AskAll
}

/// The mode gate's verdict for one approval request: auto-allow the
/// harness's permission ask, or ask (surface the approval card). Hard edges
/// (protected paths, side-effect chat gates, delegated work, missing or
/// protected path classification) never reach this function: the broker only
/// calls it for grantable requests, which `grants_apply_to` has already
/// cleared of every hard edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeVerdict {
    Allow,
    Ask,
}

/// The mode decision table (STRM-920). Classification is by the harness's
/// operation kind, never the title; an unknown kind fails closed in every
/// mode. Commands ask in every mode, including yolo, until a harness's
/// exposed target paths are verified to cover every side effect of a command
/// (STRM-926); a location reported alongside a command cannot describe what
/// the shell command will actually touch. Fetches and unknown ops ask in
/// every mode except yolo, where a known kind is auto-allowed.
pub fn mode_verdict(mode: ExecutionMode, kind: OperationKind) -> ModeVerdict {
    if kind == OperationKind::Command {
        return ModeVerdict::Ask;
    }
    match mode {
        ExecutionMode::AskAll => ModeVerdict::Ask,
        ExecutionMode::AcceptEdits => match kind {
            OperationKind::Edit | OperationKind::Delete | OperationKind::Move => ModeVerdict::Allow,
            _ => ModeVerdict::Ask,
        },
        ExecutionMode::Yolo => match kind {
            OperationKind::Command | OperationKind::Unknown => ModeVerdict::Ask,
            _ => ModeVerdict::Allow,
        },
    }
}

/// The providers live verification has pinned so far. Empty until a harness
/// and protocol version are verified end to end (STRM-920 slice 1); the host
/// config carries the list into each broker instance, so anything unverified
/// fails closed and modes have no effect on its requests. Live verification
/// pins the harness and protocol version here and in the docs/agents.md
/// capability matrix.
pub const LIVE_VERIFIED_PROVIDERS: &[&str] = &["acp_v1:codex", "acp_v2:codex"];

/// Where a mode override applies (STRM-920 scope item 2). Ids are stored as
/// strings: the member id for `Model`, the channel id for `Chat`, the project
/// id for `Project`, and the empty string for `Workspace`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModeScope {
    /// Per-model default: one mode per model member, global across projects.
    Model,
    /// One mode for the whole workspace (install).
    Workspace,
    /// One mode per project.
    Project,
    /// One mode per chat channel.
    Chat,
}

impl ModeScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Workspace => "workspace",
            Self::Project => "project",
            Self::Chat => "chat",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "model" => Some(Self::Model),
            "workspace" => Some(Self::Workspace),
            "project" => Some(Self::Project),
            "chat" => Some(Self::Chat),
            _ => None,
        }
    }
}

/// A stored mode override at one scope (STRM-920). The most specific scope
/// wins: chat > project > workspace > model default > ask-all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeOverride {
    pub scope: ModeScope,
    pub scope_id: String,
    pub mode: ExecutionMode,
    /// Human handle who set it (mode changes are human-only).
    pub updated_by: String,
    pub updated_at: u64,
}

/// Audit row for one mode change: who, when, scope, old and new mode
/// (STRM-920 item 8). `old_mode`/`new_mode` are the previous and new override
/// at that scope; `None` means the scope had no override (cleared), so the
/// resolved default applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeChange {
    pub id: i64,
    pub scope: ModeScope,
    pub scope_id: String,
    pub old_mode: Option<ExecutionMode>,
    pub new_mode: Option<ExecutionMode>,
    pub actor: String,
    pub changed_at: u64,
}

/// The mode in effect for one (member, channel) request, from the stored
/// overrides. Most specific scope wins; anything unset falls through to the
/// per-model default and then ask-all. Pure: the caller supplies the channel's
/// project (when known) and the full override list.
pub fn resolve_mode(
    member_id: i64,
    channel_id: i64,
    project_id: Option<&str>,
    overrides: &[ModeOverride],
) -> ExecutionMode {
    let find = |scope: ModeScope, id: &str| {
        overrides
            .iter()
            .find(|o| o.scope == scope && o.scope_id == id)
            .map(|o| o.mode)
    };
    if let Some(mode) = find(ModeScope::Chat, &channel_id.to_string()) {
        return mode;
    }
    if let Some(mode) = project_id.and_then(|p| find(ModeScope::Project, p)) {
        return mode;
    }
    if let Some(mode) = find(ModeScope::Workspace, "") {
        return mode;
    }
    if let Some(mode) = find(ModeScope::Model, &member_id.to_string()) {
        return mode;
    }
    default_mode()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mode_is_ask_all() {
        assert_eq!(default_mode(), ExecutionMode::AskAll);
        assert_eq!(ExecutionMode::default(), ExecutionMode::AskAll);
    }

    #[test]
    fn mode_strings_are_stable() {
        assert_eq!(ExecutionMode::AskAll.as_str(), "ask-all");
        assert_eq!(ExecutionMode::AcceptEdits.as_str(), "accept-edits");
        assert_eq!(ExecutionMode::Yolo.as_str(), "yolo");
    }

    #[test]
    fn unknown_is_not_read_like() {
        assert!(!OperationKind::Unknown.is_read_like());
        assert!(!OperationKind::Fetch.is_read_like());
        assert!(OperationKind::Read.is_read_like());
        assert!(OperationKind::Search.is_read_like());
    }

    #[test]
    fn capabilities_fail_closed() {
        let caps = capabilities_for_harness("opencode");
        assert_eq!(
            caps.support_for(ExecutionMode::AskAll),
            ModeSupport::Unsupported
        );
        assert_eq!(
            caps.support_for(ExecutionMode::AcceptEdits),
            ModeSupport::Unsupported
        );
        assert_eq!(
            caps.support_for(ExecutionMode::Yolo),
            ModeSupport::Unsupported
        );
        assert!(!caps.support_for(ExecutionMode::Yolo).is_supported());
    }

    #[test]
    fn path_exposure_is_recorded_for_the_matrix() {
        let codex = capabilities_for_harness("codex");
        assert_eq!(
            codex.support_for(ExecutionMode::AskAll),
            ModeSupport::Supported
        );
        assert_eq!(
            codex.support_for(ExecutionMode::AcceptEdits),
            ModeSupport::Supported
        );
        assert_eq!(
            codex.support_for(ExecutionMode::Yolo),
            ModeSupport::Supported
        );
        assert_eq!(
            capabilities_for_harness("codex").target_paths,
            PathExposure::ProtocolExposed
        );
        assert_eq!(
            capabilities_for_harness("claude-code").target_paths,
            PathExposure::ProtocolExposed
        );
        assert_eq!(
            capabilities_for_harness("opencode").target_paths,
            PathExposure::ActionFields
        );
        assert!(PathExposure::ProtocolExposed.can_classify());
        assert!(PathExposure::ActionFields.can_classify());
        assert!(!PathExposure::Unavailable.can_classify());
    }

    fn over(scope: ModeScope, scope_id: &str, mode: ExecutionMode) -> ModeOverride {
        ModeOverride {
            scope,
            scope_id: scope_id.to_string(),
            mode,
            updated_by: "hx".to_string(),
            updated_at: 1,
        }
    }

    #[test]
    fn resolve_mode_falls_through_to_ask_all() {
        assert_eq!(resolve_mode(1, 2, Some("p1"), &[]), ExecutionMode::AskAll);
    }

    #[test]
    fn resolve_mode_precedence_chat_project_workspace_model() {
        let model = over(ModeScope::Model, "1", ExecutionMode::AcceptEdits);
        let workspace = over(ModeScope::Workspace, "", ExecutionMode::Yolo);
        let project = over(ModeScope::Project, "p1", ExecutionMode::AcceptEdits);
        let chat = over(ModeScope::Chat, "2", ExecutionMode::Yolo);
        // chat wins over everything
        assert_eq!(
            resolve_mode(
                1,
                2,
                Some("p1"),
                &[
                    model.clone(),
                    workspace.clone(),
                    project.clone(),
                    chat.clone()
                ]
            ),
            ExecutionMode::Yolo
        );
        // without chat, project wins
        assert_eq!(
            resolve_mode(
                1,
                2,
                Some("p1"),
                &[model.clone(), workspace.clone(), project.clone()]
            ),
            ExecutionMode::AcceptEdits
        );
        // without project, workspace wins over the model default
        assert_eq!(
            resolve_mode(1, 2, Some("p1"), &[model.clone(), workspace.clone()]),
            ExecutionMode::Yolo
        );
        // without workspace, the model default applies
        assert_eq!(
            resolve_mode(1, 2, Some("p1"), std::slice::from_ref(&model)),
            ExecutionMode::AcceptEdits
        );
        // a chat override on another channel does not apply
        assert_eq!(
            resolve_mode(1, 3, Some("p1"), std::slice::from_ref(&chat)),
            ExecutionMode::AskAll
        );
        // a project override on another project does not apply
        assert_eq!(
            resolve_mode(1, 2, Some("p2"), std::slice::from_ref(&project)),
            ExecutionMode::AskAll
        );
    }

    #[test]
    fn mode_scope_strings_round_trip() {
        for scope in [
            ModeScope::Model,
            ModeScope::Workspace,
            ModeScope::Project,
            ModeScope::Chat,
        ] {
            assert_eq!(ModeScope::parse(scope.as_str()), Some(scope));
        }
        assert_eq!(ModeScope::parse("nope"), None);
    }

    #[test]
    fn mode_verdict_table() {
        use OperationKind::*;
        // ask-all asks everything that reaches the broker.
        for kind in [Read, Search, Edit, Delete, Move, Command, Fetch, Unknown] {
            assert_eq!(mode_verdict(ExecutionMode::AskAll, kind), ModeVerdict::Ask);
        }
        // accept-edits allows edits only; commands ask (queue is STRM-926).
        for kind in [Edit, Delete, Move] {
            assert_eq!(
                mode_verdict(ExecutionMode::AcceptEdits, kind),
                ModeVerdict::Allow
            );
        }
        for kind in [Read, Search, Command, Fetch, Unknown] {
            assert_eq!(
                mode_verdict(ExecutionMode::AcceptEdits, kind),
                ModeVerdict::Ask
            );
        }
        // Commands ask in every mode until complete side-effect target
        // exposure is verified (STRM-926); a reported location is not enough.
        for mode in [
            ExecutionMode::AskAll,
            ExecutionMode::AcceptEdits,
            ExecutionMode::Yolo,
        ] {
            assert_eq!(mode_verdict(mode, Command), ModeVerdict::Ask);
        }
        // yolo allows every other known kind; unknown fails closed.
        for kind in [Read, Search, Edit, Delete, Move, Fetch] {
            assert_eq!(mode_verdict(ExecutionMode::Yolo, kind), ModeVerdict::Allow);
        }
        for kind in [Command, Unknown] {
            assert_eq!(mode_verdict(ExecutionMode::Yolo, kind), ModeVerdict::Ask);
        }
    }

    #[test]
    fn live_verified_harness_pairs_are_explicit() {
        assert_eq!(LIVE_VERIFIED_PROVIDERS, &["acp_v1:codex", "acp_v2:codex"]);
    }
}
