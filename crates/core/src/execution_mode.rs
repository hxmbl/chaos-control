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

/// Per-harness, per-mode capability contract. Unverified means unsupported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessModeCapabilities {
    pub harness_id: &'static str,
    pub ask_all: ModeSupport,
    pub accept_edits: ModeSupport,
    pub yolo: ModeSupport,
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
    note: "No verified mode-control contract; fail closed.",
};

pub const fn capabilities_for_harness(harness_id: &'static str) -> HarnessModeCapabilities {
    // Fail closed for all harnesses until a per-harness adapter is verified.
    // STRM-920 requires a capability matrix pinned to harness/protocol version.
    HarnessModeCapabilities {
        harness_id,
        ..UNSUPPORTED
    }
}

pub const fn default_mode() -> ExecutionMode {
    ExecutionMode::AskAll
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
}
