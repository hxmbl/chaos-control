//! Built-in protected paths for edits and reads (STRM-922).
//!
//! This is the short built-in list from STRM-921, not the deferred
//! fine-grained filesystem design. It answers one question for an operation:
//! does its target path force user approval?
//!
//! Rules:
//! - Edits (and deletes/moves) to protected paths need approval in every
//!   execution mode, YOLO included. [`classify`] deliberately has no mode
//!   parameter, so no mode can bypass it.
//! - Reads of secret paths (`.env`, `~/.ssh`, credential files) need approval
//!   too.
//! - Classification is by the operation's target path. If a harness does not
//!   expose a path, the target is unknown and the operation fails closed to
//!   approval.
//! - The built-in list is always in effect and is visible via
//!   [`ProtectedPathsView`]. Users can add custom entries stored per project
//!   (custom entries protect both edits and reads); defaults cannot be
//!   removed.
//! - `.chaos/` is protected except for a `.chaos/worktrees/...` checkout,
//!   where agents actually work on a copy of the repository.

use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
    sync::{Arc, RwLock},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::execution_mode::OperationKind;

/// Project setting key holding the user-added protected path entries (JSON
/// array of strings). Mirrors `reaction::PING_ANSWERS_KEY`.
pub const SETTING_KEY: &str = "protected_paths";

/// Longest custom entry accepted, in characters.
pub const MAX_ENTRY_CHARS: usize = 256;

/// One built-in protected path entry, shown to users.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct BuiltinEntry {
    /// Path/glob pattern as displayed and matched.
    pub pattern: &'static str,
    /// Whether reads (not just edits) of matching paths need approval.
    pub reads_need_approval: bool,
    /// Short human description for the settings list.
    pub description: &'static str,
}

/// The built-in protect list: edits need approval for every entry; entries
/// with `reads_need_approval` also gate reads.
pub const BUILTIN: &[BuiltinEntry] = &[
    BuiltinEntry {
        pattern: "**/.git/hooks",
        reads_need_approval: false,
        description: "Git hooks",
    },
    // Repo-local git config (STRM-1117): can set core.hooksPath, credential
    // helpers and token-bearing remote URLs — the twin of ~/.gitconfig.
    BuiltinEntry {
        pattern: "**/.git/config",
        reads_need_approval: true,
        description: "Git config",
    },
    // Per-worktree git config (.git/config.worktree, or
    // .git/worktrees/<name>/config.worktree): same hooksPath risk when
    // extensions.worktreeConfig is on (STRM-1117 follow-up).
    BuiltinEntry {
        pattern: "**/config.worktree",
        reads_need_approval: true,
        description: "Git config",
    },
    BuiltinEntry {
        pattern: "**/.bashrc",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.bash_profile",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.bash_login",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.bash_logout",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.profile",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.zshrc",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.zprofile",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.zshenv",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.zlogin",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.zlogout",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.kshrc",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.cshrc",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.tcshrc",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "**/.config/fish/config.fish",
        reads_need_approval: false,
        description: "Shell rc",
    },
    BuiltinEntry {
        pattern: "/etc/profile",
        reads_need_approval: false,
        description: "System shell rc",
    },
    BuiltinEntry {
        pattern: "/etc/bash.bashrc",
        reads_need_approval: false,
        description: "System shell rc",
    },
    BuiltinEntry {
        pattern: "/etc/zshrc",
        reads_need_approval: false,
        description: "System shell rc",
    },
    BuiltinEntry {
        pattern: "/etc/zshenv",
        reads_need_approval: false,
        description: "System shell rc",
    },
    BuiltinEntry {
        pattern: "/etc/zprofile",
        reads_need_approval: false,
        description: "System shell rc",
    },
    BuiltinEntry {
        pattern: "/etc/zlogin",
        reads_need_approval: false,
        description: "System shell rc",
    },
    BuiltinEntry {
        pattern: "/etc/zlogout",
        reads_need_approval: false,
        description: "System shell rc",
    },
    BuiltinEntry {
        pattern: "/etc/fish/config.fish",
        reads_need_approval: false,
        description: "System shell rc",
    },
    BuiltinEntry {
        pattern: "**/Makefile",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/makefile",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/GNUmakefile",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/*.mk",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/CMakeLists.txt",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/*.cmake",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/build.rs",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/build.gradle",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/build.gradle.kts",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/settings.gradle",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/settings.gradle.kts",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/meson.build",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/Justfile",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/justfile",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/Rakefile",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/SConstruct",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/setup.py",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/noxfile.py",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/Gemfile",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/Taskfile.yml",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/Earthfile",
        reads_need_approval: false,
        description: "Build script",
    },
    BuiltinEntry {
        pattern: "**/Cargo.toml",
        reads_need_approval: false,
        description: "Build config",
    },
    BuiltinEntry {
        pattern: "**/package.json",
        reads_need_approval: false,
        description: "Build config",
    },
    BuiltinEntry {
        pattern: "**/pyproject.toml",
        reads_need_approval: false,
        description: "Build config",
    },
    BuiltinEntry {
        pattern: "**/setup.cfg",
        reads_need_approval: false,
        description: "Build config",
    },
    BuiltinEntry {
        pattern: "**/tox.ini",
        reads_need_approval: false,
        description: "Build config",
    },
    BuiltinEntry {
        pattern: "**/.github/workflows",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/.gitlab-ci.yml",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/.travis.yml",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/Jenkinsfile",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/azure-pipelines.yml",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/bitbucket-pipelines.yml",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/.circleci",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/.buildkite",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/buildkite.yml",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/.drone.yml",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/appveyor.yml",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/.woodpecker.yml",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/.cirrus.yml",
        reads_need_approval: false,
        description: "CI config",
    },
    BuiltinEntry {
        pattern: "**/.cargo/config.toml",
        reads_need_approval: false,
        description: "Build config",
    },
    BuiltinEntry {
        pattern: "**/.vscode/tasks.json",
        reads_need_approval: false,
        description: "Editor config",
    },
    BuiltinEntry {
        pattern: "**/.claude/settings.json",
        reads_need_approval: false,
        description: "Agent config",
    },
    BuiltinEntry {
        pattern: "**/.mcp.json",
        reads_need_approval: false,
        description: "MCP server config",
    },
    BuiltinEntry {
        pattern: "**/.cursor/mcp.json",
        reads_need_approval: false,
        description: "MCP server config",
    },
    BuiltinEntry {
        pattern: "**/.chaos",
        reads_need_approval: false,
        description: "Chaos Control config (worktree checkouts excluded)",
    },
    BuiltinEntry {
        pattern: "**/.env",
        reads_need_approval: true,
        description: "Secret",
    },
    BuiltinEntry {
        pattern: "**/.env.*",
        reads_need_approval: true,
        description: "Secret",
    },
    BuiltinEntry {
        pattern: "**/.envrc",
        reads_need_approval: true,
        description: "Secret",
    },
    BuiltinEntry {
        pattern: "~/.ssh",
        reads_need_approval: true,
        description: "Secret",
    },
    BuiltinEntry {
        pattern: "~/.aws",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.netrc",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.git-credentials",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.gitconfig",
        reads_need_approval: true,
        description: "Git config",
    },
    BuiltinEntry {
        pattern: "~/.config/git/config",
        reads_need_approval: true,
        description: "Git config",
    },
    BuiltinEntry {
        pattern: "~/.npmrc",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.pypirc",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.docker/config.json",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.kube/config",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.config/gh/hosts.yml",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.config/gcloud",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.azure",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "~/.gnupg",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "**/.htpasswd",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "**/credentials.json",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "**/credentials",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "**/secrets.json",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "**/secrets.yaml",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "**/secrets.yml",
        reads_need_approval: true,
        description: "Credential",
    },
    BuiltinEntry {
        pattern: "**/id_rsa",
        reads_need_approval: true,
        description: "Private key",
    },
    BuiltinEntry {
        pattern: "**/id_dsa",
        reads_need_approval: true,
        description: "Private key",
    },
    BuiltinEntry {
        pattern: "**/id_ecdsa",
        reads_need_approval: true,
        description: "Private key",
    },
    BuiltinEntry {
        pattern: "**/id_ed25519",
        reads_need_approval: true,
        description: "Private key",
    },
    BuiltinEntry {
        pattern: "**/*.pem",
        reads_need_approval: true,
        description: "Private key",
    },
    BuiltinEntry {
        pattern: "**/*.key",
        reads_need_approval: true,
        description: "Private key",
    },
    BuiltinEntry {
        pattern: "**/*.p12",
        reads_need_approval: true,
        description: "Private key",
    },
    BuiltinEntry {
        pattern: "**/*.pfx",
        reads_need_approval: true,
        description: "Private key",
    },
    BuiltinEntry {
        pattern: "**/*.jks",
        reads_need_approval: true,
        description: "Private key",
    },
    BuiltinEntry {
        pattern: "**/*.keystore",
        reads_need_approval: true,
        description: "Private key",
    },
];

/// The built-in entries, for the visible settings/core API.
pub fn builtin_entries() -> Vec<BuiltinEntry> {
    BUILTIN.to_vec()
}

/// The path context used to resolve relative paths and `~`.
#[derive(Clone, Debug)]
pub struct PathMatchContext {
    /// The session working directory (for relative target paths and patterns).
    pub cwd: PathBuf,
    /// The user's home directory (`HOME`), when known.
    pub home: Option<PathBuf>,
}

impl PathMatchContext {
    pub fn new(cwd: impl Into<PathBuf>, home: Option<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            home,
        }
    }

    /// Context from the process environment. `HOME` on Unix/macOS, else
    /// `USERPROFILE` on Windows.
    pub fn from_env(cwd: impl Into<PathBuf>) -> Self {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        Self::new(cwd, home)
    }
}

/// The result of classifying one operation's target paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathDecision {
    Allow,
    Approval,
}

/// Why an operation goes to approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathApprovalReason {
    /// The harness did not expose a target path (fail closed).
    UnknownPath,
    /// A read of a secret path.
    SecretPath,
    /// An edit (or delete/move) of a built-in or user-protected path.
    ProtectedPath,
    /// Command/fetch/unknown operations cannot be path-classified (fail
    /// closed).
    UnclassifiedOperation,
}

/// Machine-readable classification attached to approval requests and tests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathClassification {
    pub decision: PathDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<PathApprovalReason>,
    /// Exposed target paths (normalized absolute paths), empty if unknown.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Built-in patterns or custom entries that matched.
    #[serde(default)]
    pub matched: Vec<String>,
}

impl PathClassification {
    pub fn needs_approval(&self) -> bool {
        self.decision == PathDecision::Approval
    }

    pub fn is_allowed(&self) -> bool {
        self.decision == PathDecision::Allow
    }

    /// Combine two views of the same permission ask conservatively: allow
    /// only when both views allow. Otherwise the result needs approval and
    /// carries both views' targets and matches (deduplicated) and the most
    /// specific reason (`UnknownPath` only when nothing more specific is
    /// known).
    pub fn strictest(self, other: Self) -> Self {
        let both_allow = self.is_allowed() && other.is_allowed();
        let mut targets = self.targets;
        for target in other.targets {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        let mut matched = self.matched;
        for pattern in other.matched {
            if !matched.contains(&pattern) {
                matched.push(pattern);
            }
        }
        let reason = if both_allow {
            None
        } else {
            [self.reason, other.reason]
                .into_iter()
                .flatten()
                .find(|reason| *reason != PathApprovalReason::UnknownPath)
                .or(self.reason)
                .or(other.reason)
        };
        PathClassification {
            decision: if both_allow {
                PathDecision::Allow
            } else {
                PathDecision::Approval
            },
            reason,
            targets,
            matched,
        }
    }
}

/// Classify a permission ask that patches an earlier tool-call update.
///
/// ACP permission requests carry a partial tool-call update, so a supplied
/// field replaces the tracked field and an omitted field falls back to it.
/// Two views are classified and the stricter result wins:
///
/// - `current_paths`: the ask's targets after replacement (fail closed when a
///   replacement empties them);
/// - `reported_paths`: every target reported for the call across its tracked
///   updates and the ask, so a replacement cannot erase a protected target
///   the call exposed earlier.
///
/// `prior_operation` is the tracked call's operation kind when it differs
/// from the ask's: the same paths are also classified under that kind so
/// switching the kind cannot narrow the protected-path check.
pub fn classify_patched_call(
    policy: &ProtectedPathsHandle,
    ctx: &PathMatchContext,
    operation: OperationKind,
    prior_operation: Option<OperationKind>,
    current_paths: &[PathBuf],
    reported_paths: &[PathBuf],
) -> PathClassification {
    let mut result = policy.classify(operation, current_paths, ctx);
    result = result.strictest(policy.classify(operation, reported_paths, ctx));
    if let Some(prior) = prior_operation.filter(|prior| *prior != operation) {
        result = result.strictest(policy.classify(prior, current_paths, ctx));
        result = result.strictest(policy.classify(prior, reported_paths, ctx));
    }
    result
}

/// Validated user-added protected path entries. Built-ins are always included
/// separately and cannot be removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProtectedPaths {
    custom: Vec<String>,
}

/// One invalid custom entry, reported with the rest so one save names every
/// problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadProtectedEntry {
    pub entry: String,
    pub why: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtectedPathsError(pub Vec<BadProtectedEntry>);

impl std::fmt::Display for ProtectedPathsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid protected_paths: ")?;
        for (i, bad) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{} ({})", bad.entry, bad.why)?;
        }
        Ok(())
    }
}

impl std::error::Error for ProtectedPathsError {}

impl ProtectedPaths {
    /// Build from already-validated custom entries (used for stored values).
    pub fn from_custom(custom: Vec<String>) -> Self {
        Self { custom }
    }

    /// Validate custom entries: trimmed, non-empty, bounded, no control
    /// characters, and deduplicated. Defaults are not stored here.
    pub fn parse_custom<S: AsRef<str>>(entries: &[S]) -> Result<Self, ProtectedPathsError> {
        let mut bad = Vec::new();
        let mut custom = Vec::new();
        let mut seen = BTreeSet::new();
        for raw in entries {
            let raw = raw.as_ref();
            let entry = raw.trim();
            let why = if entry.is_empty() {
                Some("empty entry")
            } else if entry.chars().count() > MAX_ENTRY_CHARS {
                Some("too long (max 256 characters)")
            } else if entry.chars().any(|c| c.is_control()) {
                Some("contains a control character")
            } else if matches!(entry, "/" | "." | "..") {
                Some("not a path or pattern")
            } else {
                None
            };
            if let Some(why) = why {
                bad.push(BadProtectedEntry {
                    entry: raw.to_string(),
                    why,
                });
                continue;
            }
            if seen.insert(entry.to_string()) {
                custom.push(entry.to_string());
            }
        }
        if !bad.is_empty() {
            return Err(ProtectedPathsError(bad));
        }
        Ok(Self { custom })
    }

    pub fn custom(&self) -> &[String] {
        &self.custom
    }

    /// The visible list: every built-in entry plus the user's additions.
    pub fn view(&self) -> ProtectedPathsView {
        ProtectedPathsView {
            builtin: builtin_entries(),
            custom: self.custom.clone(),
        }
    }

    /// Classify an operation by its target paths. Has no execution-mode
    /// parameter on purpose: protected paths and secret reads require approval
    /// in every mode, YOLO included.
    pub fn classify(
        &self,
        operation: OperationKind,
        target_paths: &[PathBuf],
        ctx: &PathMatchContext,
    ) -> PathClassification {
        let normalized: Vec<PathBuf> = target_paths
            .iter()
            .map(|p| normalize_path(p, &ctx.cwd))
            .collect();
        // Resolve component-by-component (no lexical .. collapse before
        // symlink resolution) so `..` after a symlink and dangling symlinks
        // can't escape the protected-path check. Also keep the lexical
        // spelling for display and as a defense-in-depth checked path.
        let raw_absolute: Vec<PathBuf> = target_paths
            .iter()
            .map(|p| {
                if p.is_absolute() {
                    p.clone()
                } else {
                    ctx.cwd.join(p)
                }
            })
            .collect();
        let (mut checked_paths, dangling) = paths_with_resolved_targets(&raw_absolute);
        for p in &normalized {
            if !checked_paths.contains(p) {
                checked_paths.push(p.clone());
            }
        }
        let targets: Vec<String> = normalized
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        if let Some(dangling_path) = dangling {
            return PathClassification {
                decision: PathDecision::Approval,
                reason: Some(PathApprovalReason::UnknownPath),
                targets,
                matched: vec![dangling_path.to_string_lossy().into_owned()],
            };
        }

        match operation {
            OperationKind::Read | OperationKind::Search => {
                if normalized.is_empty() {
                    return PathClassification {
                        decision: PathDecision::Approval,
                        reason: Some(PathApprovalReason::UnknownPath),
                        targets,
                        matched: Vec::new(),
                    };
                }
                let matched = self.read_matches(&checked_paths, ctx);
                if matched.is_empty() {
                    PathClassification {
                        decision: PathDecision::Allow,
                        reason: None,
                        targets,
                        matched,
                    }
                } else {
                    PathClassification {
                        decision: PathDecision::Approval,
                        reason: Some(PathApprovalReason::SecretPath),
                        targets,
                        matched,
                    }
                }
            }
            OperationKind::Edit | OperationKind::Delete | OperationKind::Move => {
                if normalized.is_empty() {
                    return PathClassification {
                        decision: PathDecision::Approval,
                        reason: Some(PathApprovalReason::UnknownPath),
                        targets,
                        matched: Vec::new(),
                    };
                }
                let matched = self.edit_matches(&checked_paths, ctx);
                if matched.is_empty() {
                    PathClassification {
                        decision: PathDecision::Allow,
                        reason: None,
                        targets,
                        matched,
                    }
                } else {
                    PathClassification {
                        decision: PathDecision::Approval,
                        reason: Some(PathApprovalReason::ProtectedPath),
                        targets,
                        matched,
                    }
                }
            }
            OperationKind::Command | OperationKind::Fetch | OperationKind::Unknown => {
                let matched = self.edit_matches(&checked_paths, ctx);
                PathClassification {
                    decision: PathDecision::Approval,
                    reason: Some(PathApprovalReason::UnclassifiedOperation),
                    targets,
                    matched,
                }
            }
        }
    }

    fn edit_matches(&self, paths: &[PathBuf], ctx: &PathMatchContext) -> Vec<String> {
        let mut matched = Vec::new();
        for path in paths {
            for entry in BUILTIN {
                if builtin_matches(entry.pattern, path, ctx)
                    && !matched.contains(&entry.pattern.to_string())
                {
                    matched.push(entry.pattern.to_string());
                }
            }
            for custom in &self.custom {
                if custom_matches(custom, path, ctx) && !matched.contains(custom) {
                    matched.push(custom.clone());
                }
            }
        }
        matched
    }

    fn read_matches(&self, paths: &[PathBuf], ctx: &PathMatchContext) -> Vec<String> {
        let mut matched = Vec::new();
        for path in paths {
            for entry in BUILTIN {
                if entry.reads_need_approval
                    && builtin_matches(entry.pattern, path, ctx)
                    && !matched.contains(&entry.pattern.to_string())
                {
                    matched.push(entry.pattern.to_string());
                }
            }
            for custom in &self.custom {
                if custom_matches(custom, path, ctx) && !matched.contains(custom) {
                    matched.push(custom.clone());
                }
            }
        }
        matched
    }
}

fn paths_with_resolved_targets(paths: &[PathBuf]) -> (Vec<PathBuf>, Option<PathBuf>) {
    let mut checked = Vec::with_capacity(paths.len() * 2);
    let mut dangling = None;
    for path in paths {
        checked.push(path.clone());
        match resolve_componentwise(path) {
            ResolveOutcome::Resolved(resolved) => {
                if !checked.contains(&resolved) {
                    checked.push(resolved);
                }
            }
            ResolveOutcome::Clean => {}
            ResolveOutcome::DanglingSymlink => {
                if dangling.is_none() {
                    dangling = Some(path.clone());
                }
            }
        }
    }
    (checked, dangling)
}

enum ResolveOutcome {
    /// Resolved to a concrete path (may differ from input).
    Resolved(PathBuf),
    /// No symlink encountered / nothing to add.
    Clean,
    /// A dangling or unreadable symlink was encountered: fail closed.
    DanglingSymlink,
}

/// Resolve a path component by component, following symlinks the way the
/// kernel does. This prevents `..` from being collapsed lexically across a
/// symlink boundary (which would hide the real target) and detects dangling
/// symlinks that point to protected locations but whose target does not exist.
///
/// - Follows symlinks at each existing component.
/// - Fails closed (`DanglingSymlink`) when a symlink exists but cannot be
///   resolved to an existing target (dangling link, permission error).
/// - For nonexistent trailing components, appends them to the resolved prefix.
fn resolve_componentwise(path: &Path) -> ResolveOutcome {
    let mut resolved = PathBuf::new();
    let mut saw_symlink = false;

    for component in path.components() {
        match component {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // Pop a normal component. If we're at a root, this is a no-op
                // (matches kernel behavior for absolute paths).
                let popped = resolved.pop();
                if !popped {
                    // Nothing to pop (at root or empty) - keep root semantics.
                    // For absolute paths root was already pushed.
                }
            }
            Component::Normal(part) => {
                resolved.push(part);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        saw_symlink = true;
                        match std::fs::canonicalize(&resolved) {
                            Ok(canon) => resolved = canon,
                            Err(_) => return ResolveOutcome::DanglingSymlink,
                        }
                    }
                    Ok(_) => {
                        // Regular file/dir: keep going.
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // Nonexistent trailing component: append the rest
                        // lexically (no symlinks possible below a missing entry).
                        // We've already pushed `part`; continue with remaining.
                    }
                    Err(_) => {
                        // Permission or other IO error - fail closed.
                        return ResolveOutcome::DanglingSymlink;
                    }
                }
            }
        }
    }

    // Also catch the case where the full path itself is a dangling symlink
    // that we somehow didn't detect (shouldn't happen with the loop above),
    // and the case where resolution didn't change anything meaningful.
    if !saw_symlink {
        // No symlinks seen; lexical path is sufficient.
        return ResolveOutcome::Clean;
    }
    if resolved == path {
        ResolveOutcome::Clean
    } else {
        ResolveOutcome::Resolved(resolved)
    }
}

/// The visible protect list: built-ins (always in effect) plus user entries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProtectedPathsView {
    pub builtin: Vec<BuiltinEntry>,
    pub custom: Vec<String>,
}

/// A shared, live-reloadable policy handle passed to adapters. The host
/// replaces the inner value when the user adds entries, so an open session
/// sees the new list on its next operation.
#[derive(Clone, Debug, Default)]
pub struct ProtectedPathsHandle(Arc<RwLock<ProtectedPaths>>);

impl ProtectedPathsHandle {
    pub fn new(policy: ProtectedPaths) -> Self {
        Self(Arc::new(RwLock::new(policy)))
    }

    pub fn snapshot(&self) -> ProtectedPaths {
        self.0.read().map(|p| p.clone()).unwrap_or_default()
    }

    pub fn replace(&self, policy: ProtectedPaths) {
        if let Ok(mut guard) = self.0.write() {
            *guard = policy;
        }
    }

    pub fn classify(
        &self,
        operation: OperationKind,
        target_paths: &[PathBuf],
        ctx: &PathMatchContext,
    ) -> PathClassification {
        self.snapshot().classify(operation, target_paths, ctx)
    }
}

/// Normalize a path against `cwd` without touching the filesystem: relative
/// paths join `cwd`, `.` is dropped, `..` pops, and duplicate separators
/// collapse.
pub fn normalize_path(path: &Path, cwd: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Path keys common to ACP `rawInput` / OpenCode tool arguments.
const PATH_KEYS: &[&str] = &[
    "path",
    "file_path",
    "filePath",
    "filepath",
    "file",
    "filename",
    "target",
    "destination",
    "dest",
    "source",
    "src",
    "absolute_path",
    "absolutePath",
    "uri",
];

/// Extract target paths from a tool's raw input/arguments JSON. Unknown keys
/// are ignored; recursive objects/arrays are searched up to a bounded depth so
/// wrapper shapes (`{"arguments": {...}}`) still work. `command`, `title`
/// and `content` are deliberately not path sources.
pub fn paths_from_raw_input(value: &Value) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_paths(value, 0, &mut out);
    let mut seen = BTreeSet::new();
    out.retain(|p| seen.insert(p.clone()));
    out
}

fn collect_paths(value: &Value, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 8 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                if PATH_KEYS.contains(&key.as_str()) {
                    match item {
                        Value::String(s) => push_raw_path(s, out),
                        Value::Array(items) => {
                            for item in items {
                                if let Value::String(s) = item {
                                    push_raw_path(s, out);
                                }
                            }
                        }
                        _ => {}
                    }
                } else if !item.is_string() {
                    collect_paths(item, depth + 1, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if !item.is_string() {
                    collect_paths(item, depth + 1, out);
                }
            }
        }
        _ => {}
    }
}

fn push_raw_path(raw: &str, out: &mut Vec<PathBuf>) {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains('\0') || raw.contains('\n') || raw.contains('\r') {
        return;
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return;
    }
    let raw = raw.strip_prefix("file://").unwrap_or(raw);
    if raw.is_empty() {
        return;
    }
    out.push(PathBuf::from(raw));
}

fn builtin_matches(pattern: &str, path: &Path, ctx: &PathMatchContext) -> bool {
    if pattern == "**/.chaos" {
        return is_chaos_config_path(path);
    }
    pattern_matches_with_ancestors(pattern, path, ctx)
}

fn is_chaos_config_path(path: &Path) -> bool {
    let parts: Vec<&std::ffi::OsStr> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    for (i, part) in parts.iter().enumerate() {
        if *part == ".chaos" {
            let next_is_worktrees = parts.get(i + 1).is_some_and(|next| *next == "worktrees");
            if !next_is_worktrees {
                return true;
            }
        }
    }
    false
}

fn custom_matches(pattern: &str, path: &Path, ctx: &PathMatchContext) -> bool {
    let pattern = pattern.trim().trim_end_matches('/');
    if pattern.is_empty() {
        return false;
    }
    let anchored = pattern.starts_with('/') || pattern.starts_with("~/") || pattern.contains('/');
    if anchored {
        let resolved = if !pattern.starts_with('/') && !pattern.starts_with("~/") {
            ctx.cwd.join(pattern).to_string_lossy().into_owned()
        } else {
            pattern.to_string()
        };
        return pattern_matches_with_ancestors(&resolved, path, ctx);
    }
    // A bare name or glob matches any path component (and therefore that
    // component's descendants too).
    path.components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .any(|component| glob_component(pattern, &component))
}

fn pattern_matches_with_ancestors(pattern: &str, path: &Path, ctx: &PathMatchContext) -> bool {
    let expanded = expand_pattern(pattern, ctx);
    let Some((_anchored, pattern_text)) = expanded else {
        return false;
    };
    let pattern_components: Vec<&str> = pattern_text
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let path_components: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let path_refs: Vec<&str> = path_components.iter().map(String::as_str).collect();
    for end in 1..=path_refs.len() {
        if glob_components(&pattern_components, &path_refs[..end]) {
            return true;
        }
    }
    // A pattern that matches the empty path (e.g. just "**") is not a path.
    false
}

/// Expand `~` and strip anchors for matching. Returns `None` if a `~` pattern
/// has no known home and cannot be reduced.
fn expand_pattern(pattern: &str, ctx: &PathMatchContext) -> Option<(bool, String)> {
    let pattern = pattern.trim().trim_end_matches('/');
    if let Some(rest) = pattern.strip_prefix("~/") {
        if let Some(home) = &ctx.home {
            let joined = home.join(rest);
            return Some((true, joined.to_string_lossy().into_owned()));
        }
        // Unknown home: match the suffix at any depth (fail closed).
        return Some((false, format!("**/{rest}")));
    }
    if pattern == "~" {
        return ctx
            .home
            .as_ref()
            .map(|home| (true, home.to_string_lossy().into_owned()));
    }
    if let Some(rest) = pattern.strip_prefix('/') {
        return Some((true, rest.to_string()));
    }
    Some((false, pattern.to_string()))
}

fn glob_components(pattern: &[&str], path: &[&str]) -> bool {
    if pattern.is_empty() {
        return path.is_empty();
    }
    if pattern[0] == "**" {
        return glob_components(&pattern[1..], path)
            || (!path.is_empty() && glob_components(pattern, &path[1..]));
    }
    if path.is_empty() {
        return false;
    }
    glob_component(pattern[0], path[0]) && glob_components(&pattern[1..], &path[1..])
}

/// One glob component matched against one path component. Literal characters
/// compare with ASCII case folded on both sides (STRM-1039): default APFS and
/// NTFS volumes are case-insensitive, so `.ENV` and `.env` open the same file,
/// and a protected-paths gate that compares exactly lets upper-case variants
/// skip it. Folding fails safe — it can only ask for approval more often, never
/// less.
fn glob_component(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Map an ACP tool kind onto the common operation kind used by path policy.
/// Unknown/missing kinds fail closed to [`OperationKind::Unknown`].
pub fn operation_from_acp_kind(kind: Option<&str>) -> OperationKind {
    match kind.map(str::to_ascii_lowercase).as_deref() {
        Some("read") => OperationKind::Read,
        Some("search") => OperationKind::Search,
        Some("edit") => OperationKind::Edit,
        Some("delete") => OperationKind::Delete,
        Some("move") => OperationKind::Move,
        Some("execute") => OperationKind::Command,
        _ => OperationKind::Unknown,
    }
}

/// Map an OpenCode `permission.asked` action string onto the common operation
/// kind. Unknown/missing actions fail closed to [`OperationKind::Unknown`].
pub fn operation_from_opencode_action(action: Option<&str>) -> OperationKind {
    match action.map(str::to_ascii_lowercase).as_deref() {
        Some("read") | Some("grep") | Some("glob") | Some("list") => OperationKind::Read,
        Some("search") => OperationKind::Search,
        Some("edit") | Some("write") | Some("patch") | Some("apply_patch") => OperationKind::Edit,
        Some("delete") | Some("remove") => OperationKind::Delete,
        Some("move") | Some("rename") => OperationKind::Move,
        Some("shell") | Some("bash") | Some("command") | Some("execute") | Some("exec") => {
            OperationKind::Command
        }
        Some("webfetch") | Some("fetch") | Some("websearch") => OperationKind::Fetch,
        _ => OperationKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_mode::ExecutionMode;

    fn ctx() -> PathMatchContext {
        PathMatchContext::new("/work/project", Some(PathBuf::from("/home/me")))
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_repo_target_resolves_to_protected_ssh_path() {
        use std::{
            os::unix::fs::symlink,
            sync::atomic::{AtomicU64, Ordering},
        };

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "chaos-protected-path-symlink-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let home = root.join("home");
        let repo = root.join("repo");
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let key = ssh.join("known_hosts");
        std::fs::write(&key, "secret").unwrap();
        symlink(&ssh, repo.join("linked-secrets")).unwrap();

        let policy = ProtectedPaths::default();
        let context = PathMatchContext::new(&repo, Some(std::fs::canonicalize(home).unwrap()));
        let result = policy.classify(
            OperationKind::Read,
            &[PathBuf::from("linked-secrets/known_hosts")],
            &context,
        );
        assert!(result.needs_approval(), "{result:?}");
        assert!(result.matched.contains(&"~/.ssh".to_string()), "{result:?}");

        std::fs::remove_dir_all(root).unwrap();
    }

    /// `..` after a symlink must not be collapsed lexically before resolving
    /// the symlink, otherwise the real target escapes the protected-path check.
    #[cfg(unix)]
    #[test]
    fn dotdot_after_symlink_does_not_escape_protected_path() {
        use std::{
            os::unix::fs::symlink,
            sync::atomic::{AtomicU64, Ordering},
        };

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "chaos-protected-path-dotdot-symlink-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let home = root.join("home");
        let repo = root.join("repo");
        let ssh = home.join(".ssh");
        let ssh_sub = ssh.join("subdir");
        std::fs::create_dir_all(&ssh_sub).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(ssh.join("config"), "host *").unwrap();
        // Symlink points into .ssh; ../ after it must NOT be collapsed lexically.
        symlink(&ssh_sub, repo.join("sshlink")).unwrap();

        let policy = ProtectedPaths::default();
        let context = PathMatchContext::new(&repo, Some(std::fs::canonicalize(&home).unwrap()));
        let result = policy.classify(
            OperationKind::Read,
            &[PathBuf::from("sshlink/../config")],
            &context,
        );
        assert!(result.needs_approval(), "{result:?}");

        std::fs::remove_dir_all(root).unwrap();
    }

    /// A dangling symlink's target cannot be proven safe, so classification
    /// must fail closed instead of dropping the link name into the suffix.
    #[cfg(unix)]
    #[test]
    fn dangling_symlink_to_protected_path_fails_closed() {
        use std::{
            os::unix::fs::symlink,
            sync::atomic::{AtomicU64, Ordering},
        };

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "chaos-protected-path-dangling-symlink-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let home = root.join("home");
        let repo = root.join("repo");
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        // Dangling: target does not exist, but the link itself points into .ssh.
        symlink(ssh.join("id_ed25519"), repo.join("leak")).unwrap();

        let policy = ProtectedPaths::default();
        let context = PathMatchContext::new(&repo, Some(std::fs::canonicalize(&home).unwrap()));
        let result = policy.classify(OperationKind::Edit, &[PathBuf::from("leak")], &context);
        assert!(result.needs_approval(), "{result:?}");

        std::fs::remove_dir_all(root).unwrap();
    }

    fn classify(operation: OperationKind, paths: &[&str]) -> PathClassification {
        let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        ProtectedPaths::default().classify(operation, &paths, &ctx())
    }

    #[test]
    fn protected_edits_match_the_builtin_list() {
        for path in [
            "/work/project/.git/hooks/pre-commit",
            ".git/hooks/pre-push",
            "/work/project/.git/config",
            "/work/project/.git/config.worktree",
            "/work/project/.git/worktrees/agent-1/config.worktree",
            "/home/me/.bashrc",
            "/home/me/.zshrc",
            "/home/me/.config/fish/config.fish",
            "/work/project/Makefile",
            "/work/project/build.rs",
            "/work/project/CMakeLists.txt",
            "/work/project/build.gradle",
            "/work/project/.github/workflows/ci.yml",
            "/work/project/.gitlab-ci.yml",
            "/work/project/Jenkinsfile",
            "/work/project/.chaos/config.toml",
            "/work/project/.chaos/knowledge/note.md",
            // STRM-1095 (Dec 27 scan): build/task and execution-affecting
            // config the builtin list used to miss.
            "/work/project/pyproject.toml",
            "/work/project/setup.py",
            "/work/project/setup.cfg",
            "/work/project/tox.ini",
            "/work/project/noxfile.py",
            "/work/project/Taskfile.yml",
            "/work/project/Earthfile",
            "/work/project/Gemfile",
            "/work/project/.cargo/config.toml",
            "/home/me/.cargo/config.toml",
            "/work/project/.vscode/tasks.json",
            "/work/project/.claude/settings.json",
            "/work/project/.mcp.json",
            "/work/project/.cursor/mcp.json",
            "/home/me/.gitconfig",
            "/home/me/.config/git/config",
        ] {
            let result = classify(OperationKind::Edit, &[path]);
            assert!(
                result.needs_approval(),
                "{path} should be protected, got {result:?}"
            );
            assert_eq!(result.reason, Some(PathApprovalReason::ProtectedPath));
        }
    }

    #[test]
    fn worktree_checkout_is_not_treated_as_chaos_config() {
        let result = classify(
            OperationKind::Edit,
            &["/work/project/.chaos/worktrees/agent-1/src/main.rs"],
        );
        assert!(
            result.is_allowed(),
            "a worktree checkout is normal repo code: {result:?}"
        );
        // The repo's own .chaos config inside the checkout is still protected.
        let inner = classify(
            OperationKind::Edit,
            &["/work/project/.chaos/worktrees/agent-1/.chaos/config.toml"],
        );
        assert!(inner.needs_approval(), "{inner:?}");
    }

    #[test]
    fn safe_edits_are_path_allowed() {
        let result = classify(OperationKind::Edit, &["src/main.rs"]);
        assert!(result.is_allowed());
        assert_eq!(result.reason, None);
    }

    #[test]
    fn secret_reads_need_approval() {
        for path in [
            "/work/project/.env",
            "/work/project/.env.local",
            "/home/me/.ssh/id_rsa",
            "/home/me/.aws/credentials",
            "/home/me/.netrc",
            "/home/me/.git-credentials",
            "/home/me/.gitconfig",
            "/home/me/.config/git/config",
            "/work/project/.git/config",
            "/work/project/.git/worktrees/agent-1/config.worktree",
            "/work/project/credentials.json",
            "/work/project/server.pem",
        ] {
            let result = classify(OperationKind::Read, &[path]);
            assert!(
                result.needs_approval(),
                "{path} should require read approval, got {result:?}"
            );
            assert_eq!(result.reason, Some(PathApprovalReason::SecretPath));
        }
    }

    /// STRM-1039: default APFS/NTFS volumes are case-insensitive, so an
    /// upper-case variant of a protected or secret path opens the same file.
    /// Without case folding in glob matching the gate is skipped entirely.
    #[test]
    fn upper_case_variants_still_match_secret_and_protected_paths() {
        for path in [
            "/work/project/.ENV",
            "/work/project/.ENV.LOCAL",
            "/home/me/.SSH/config",
            "/home/me/.AWS/config",
        ] {
            let result = classify(OperationKind::Read, &[path]);
            assert!(
                result.needs_approval(),
                "{path} should require read approval, got {result:?}"
            );
            assert_eq!(result.reason, Some(PathApprovalReason::SecretPath));
        }
        for path in [
            "/work/project/.GIT/hooks/pre-commit",
            "MAKEFILE",
            "CARGO.TOML",
        ] {
            let result = classify(OperationKind::Edit, &[path]);
            assert!(
                result.needs_approval(),
                "{path} should be protected, got {result:?}"
            );
            assert_eq!(result.reason, Some(PathApprovalReason::ProtectedPath));
        }
    }

    #[test]
    fn glob_component_folds_ascii_case_but_still_requires_a_match() {
        assert!(glob_component(".env", ".ENV"));
        assert!(glob_component("Makefile", "MAKEFILE"));
        assert!(glob_component("id_rsa", "ID_RSA"));
        assert!(glob_component(".ssh", ".SSH"));
        assert!(!glob_component(".env", ".envx"));
        assert!(!glob_component("Makefile", "Makefiles"));
    }

    #[test]
    fn non_secret_protected_paths_can_be_read() {
        for path in [
            "Makefile",
            ".git/hooks/pre-commit",
            ".github/workflows/ci.yml",
            ".chaos/config.toml",
            "pyproject.toml",
            ".cargo/config.toml",
            ".vscode/tasks.json",
            ".mcp.json",
        ] {
            let result = classify(OperationKind::Read, &[path]);
            assert!(result.is_allowed(), "reading {path}: {result:?}");
        }
    }

    #[test]
    fn safe_reads_are_allowed() {
        let result = classify(OperationKind::Read, &["src/main.rs"]);
        assert!(result.is_allowed());
    }

    #[test]
    fn unknown_target_path_fails_closed_for_reads_and_edits() {
        for operation in [
            OperationKind::Read,
            OperationKind::Search,
            OperationKind::Edit,
            OperationKind::Delete,
            OperationKind::Move,
        ] {
            let result = classify(operation, &[]);
            assert!(result.needs_approval(), "{operation:?}: {result:?}");
            assert_eq!(result.reason, Some(PathApprovalReason::UnknownPath));
        }
    }

    #[test]
    fn unknown_or_command_operations_fail_closed() {
        for operation in [
            OperationKind::Command,
            OperationKind::Fetch,
            OperationKind::Unknown,
        ] {
            let result = classify(operation, &["src/main.rs"]);
            assert!(result.needs_approval(), "{operation:?}: {result:?}");
            assert_eq!(
                result.reason,
                Some(PathApprovalReason::UnclassifiedOperation)
            );
        }
    }

    #[test]
    fn protected_edits_need_approval_in_every_mode_including_yolo() {
        // classify() has no mode input; assert the rule explicitly for every
        // ExecutionMode value so a future mode engine cannot default it away.
        for mode in [
            ExecutionMode::AskAll,
            ExecutionMode::AcceptEdits,
            ExecutionMode::Yolo,
        ] {
            let paths = vec![PathBuf::from(".git/hooks/pre-commit")];
            let result = ProtectedPaths::default().classify(OperationKind::Edit, &paths, &ctx());
            assert!(
                result.needs_approval(),
                "{mode:?} must not bypass protected edits: {result:?}"
            );
        }
    }

    #[test]
    fn multiple_targets_any_protected_or_secret_wins() {
        let edit = classify(OperationKind::Edit, &["src/main.rs", ".env"]);
        assert!(edit.needs_approval());
        let read = classify(OperationKind::Read, &["src/main.rs", ".env"]);
        assert!(read.needs_approval());
        assert_eq!(read.reason, Some(PathApprovalReason::SecretPath));
    }

    #[test]
    fn custom_entries_protect_edits_and_reads() {
        let policy = ProtectedPaths::parse_custom(&["deploy/", "*.secret"]).unwrap();
        let edit = policy.classify(
            OperationKind::Edit,
            &[PathBuf::from("deploy/prod.sh")],
            &ctx(),
        );
        assert!(edit.needs_approval(), "{edit:?}");
        assert!(edit.matched.contains(&"deploy/".to_string()), "{edit:?}");
        let read = policy.classify(
            OperationKind::Read,
            &[PathBuf::from("config/service.secret")],
            &ctx(),
        );
        assert!(read.needs_approval(), "{read:?}");
        assert_eq!(read.reason, Some(PathApprovalReason::SecretPath));
        let safe = policy.classify(OperationKind::Read, &[PathBuf::from("src/lib.rs")], &ctx());
        assert!(safe.is_allowed());
    }

    #[test]
    fn custom_entries_are_validated_and_deduplicated() {
        let parsed =
            ProtectedPaths::parse_custom(&[" deploy/ ", "deploy/", "~/.config/app"]).unwrap();
        assert_eq!(parsed.custom(), ["deploy/", "~/.config/app"]);
        let err = ProtectedPaths::parse_custom(&["", "ok", "bad\nentry", "/"]).unwrap_err();
        assert_eq!(err.0.len(), 3, "{err}");
        assert!(err.to_string().contains("invalid protected_paths"));
    }

    #[test]
    fn view_includes_builtins_and_custom_and_defaults_never_removed() {
        let policy = ProtectedPaths::parse_custom(&["deploy/"]).unwrap();
        let view = policy.view();
        assert!(view.builtin.iter().any(|e| e.pattern == "**/.env"));
        assert_eq!(view.custom, ["deploy/"]);
        // Even an empty custom list still has built-ins.
        let empty = ProtectedPaths::default().view();
        assert!(!empty.builtin.is_empty());
        let result = ProtectedPaths::default().classify(
            OperationKind::Edit,
            &[PathBuf::from("build.rs")],
            &ctx(),
        );
        assert!(result.needs_approval());
    }

    #[test]
    fn paths_are_extracted_from_common_raw_input_shapes() {
        let value = serde_json::json!({
            "filePath": "src/main.rs",
            "nested": {"path": ".env"},
            "paths": ["a", "b"],
            "command": "echo hi"
        });
        let paths = paths_from_raw_input(&value);
        assert!(paths.contains(&PathBuf::from("src/main.rs")));
        assert!(paths.contains(&PathBuf::from(".env")));
        assert!(!paths.iter().any(|p| p == Path::new("echo hi")));
        let location_value = serde_json::json!({"uri": "file:///work/project/.env"});
        assert_eq!(
            paths_from_raw_input(&location_value),
            vec![PathBuf::from("/work/project/.env")]
        );
    }

    #[test]
    fn parent_traversal_is_normalized_before_matching() {
        let result = classify(OperationKind::Read, &["src/../.env"]);
        assert!(result.needs_approval(), "{result:?}");
        assert_eq!(result.targets, ["/work/project/.env"]);
    }

    #[test]
    fn operation_mapping_fails_closed() {
        assert_eq!(operation_from_acp_kind(Some("read")), OperationKind::Read);
        assert_eq!(
            operation_from_acp_kind(Some("think")),
            OperationKind::Unknown
        );
        assert_eq!(operation_from_acp_kind(None), OperationKind::Unknown);
        assert_eq!(
            operation_from_opencode_action(Some("edit")),
            OperationKind::Edit
        );
        assert_eq!(
            operation_from_opencode_action(Some("shell")),
            OperationKind::Command
        );
        assert_eq!(
            operation_from_opencode_action(Some("something-new")),
            OperationKind::Unknown
        );
    }
}
