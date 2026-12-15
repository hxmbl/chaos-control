//! Which project the launch folder is.
//!
//! The folder Chaos Control is launched from is the project. Its identity
//! travels with the folder in `.chaos/project.toml`, which holds only a stable
//! UUID and a display name:
//!
//! ```toml
//! version = 1
//! id = "0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59"
//! name = "starpoint"
//! ```
//!
//! Everything else (channels, messages, membership, cursors, agents) lives in
//! the app's data directory, keyed by that UUID (see "Storage model" in
//! `ARCHITECTURE.md`). The file is a hint, not a key: [`decide`] never lets a
//! changed or copied file quietly open another project's history. When the
//! file and what core remembers about the folder disagree, the app keeps what
//! it had and asks in the pane.
//!
//! Local `.chaos/` state is added to the repository's
//! `.git/info/exclude` (never `.gitignore`), so identity and worktrees do
//! not show up in `git status` — except `.chaos/knowledge/`, which is
//! excepted so shared project knowledge travels with the repo. That
//! scheme is only installed when the file has no broad `.chaos` rule
//! of the repo owner's own: such a rule is preserved as-is, and
//! then notes can stay hidden from `git status` while a subfolder
//! project's `.chaos/project.toml` can show as untracked — check
//! `git status` for both before committing with custom rules.
//! Installs are staged rewrites needing a sibling temp file: a
//! directory that allows appending the existing file but not
//! creating one cannot be installed automatically (the failure
//! is logged, the previous policy left intact) — add the rules
//! by hand there and verify with `git status`. Tracked
//! `.gitignore` rules outrank this file: a repo tracking
//! blanket knowledge exceptions there needs local note
//! exclusions recorded in the tracked file too, and a tracked
//! exception for a local path (identity, worktrees) blocks
//! migration paths that would remove a broad `.chaos/` rule
//! (the broad rule is left in place until the exception is
//! removed by hand; first install falls back to the broad
//! block itself while one holds), because no re-exclusion in
//! this file can override a tracked negation. The inspection
//! covers every sibling worktree sharing this file and the
//! triggering project folder's own ignore files. The writer's staging-file
//! exclusions sit last in this file so operator rules here
//! cannot re-include them; a tracked knowledge negation would
//! still outrank them — check `git status` there too.
//! Committing `project.toml` itself remains a later, explicit
//! "Share project identity" action.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

pub const DIR: &str = ".chaos";
pub const FILE: &str = "project.toml";
pub const VERSION: u32 = 1;

/// The contents of `.chaos/project.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectFile {
    pub version: u32,
    pub id: String,
    pub name: String,
}

/// What reading the file found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileState {
    Missing,
    /// There, but not something this version can use (bad TOML, a future
    /// `version`, an id that isn't a UUID). Left alone on disk.
    Unusable(String),
    Present(ProjectFile),
}

/// A project core already knows, as far as deciding needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    pub id: String,
    pub name: String,
    pub root: Option<String>,
}

/// Everything [`decide`] looks at, gathered by the caller.
#[derive(Clone, Debug)]
pub struct Inputs<'a> {
    pub file: &'a FileState,
    /// The project core last opened from this folder.
    pub by_root: Option<&'a Known>,
    /// The project the file's UUID names, if core knows it.
    pub by_file_id: Option<&'a Known>,
    /// For `by_file_id` with another root: whether that folder still exists
    /// and still names the same UUID (a copy or clone, not a move).
    pub other_root_still_claims_it: bool,
    /// This folder's name, the default display name.
    pub folder_name: &'a str,
    /// A freshly minted UUID, used if a new project is needed.
    pub fresh_id: &'a str,
    /// The project migration 2 made from pre-project history, if no folder
    /// has adopted it yet (`Core::unclaimed_import`).
    pub unclaimed_import: Option<&'a Known>,
    /// Whether `by_root` has no messages at all (the placeholder opened while
    /// an earlier import question went unanswered).
    pub by_root_is_empty: bool,
}

/// The project to open now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub id: String,
    pub name: String,
}

/// Why the user is being asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    /// A folder core knows now names a different UUID (`git pull`, a hand
    /// edit, a copied file). We kept the old project open.
    Changed,
    /// The file names a project core knows from another folder that still
    /// exists, so this is a copy rather than a move. We opened a separate
    /// project for this folder.
    CopiedFrom { root: String },
    /// A folder with no file and nothing (or only an empty placeholder) in
    /// core, while history from before projects is still unclaimed. A fresh
    /// project is open; the user may adopt the old history here instead.
    Imported,
}

/// A pending identity question, shown in the pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirm {
    pub question: Question,
    /// What is open now.
    pub current: Target,
    /// What the file asks for.
    pub proposed: Target,
}

/// Which branch [`decide`] took. For tests and logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    /// No usable file; core knows this folder: relink to that project.
    Relink,
    /// No usable file and an unknown folder: a new project.
    Create,
    /// The file and core agree.
    Match,
    /// Known folder, different UUID in the file: keep the old one and ask.
    Changed,
    /// Unknown folder, unknown UUID (a cloned repo that shared its file): a
    /// new local project under that UUID. Shared identity, not shared chat.
    Unknown,
    /// Unknown folder, a UUID core knows from a folder that is gone: the
    /// project moved here.
    Moved,
    /// Unknown folder, a UUID core knows from a folder that still exists and
    /// still claims it: a copy. A separate project opens and the user is asked.
    Copied,
    /// No file, an unknown folder (or one whose project is still empty) and
    /// unclaimed pre-project history: open fresh and offer the history.
    OfferImport,
}

/// The outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub case: Case,
    pub open: Target,
    /// Rewrite `.chaos/project.toml` to name `open`.
    pub write_file: bool,
    pub confirm: Option<Confirm>,
}

/// Decides which project this folder opens as. Pure, so every trust rule is
/// unit-tested: an identity change never silently grants another project's
/// history.
pub fn decide(i: &Inputs<'_>) -> Plan {
    let file = match i.file {
        FileState::Present(f) => Some(f),
        _ => None,
    };
    // Never overwrite a file we couldn't read: it may be newer than us.
    let may_write = !matches!(i.file, FileState::Unusable(_));
    let target = |k: &Known| Target {
        id: k.id.clone(),
        name: k.name.clone(),
    };
    // Only a missing file: an unreadable one can't record the answer (and is
    // never overwritten). Only an import with no folder: a live root is never
    // up for adoption.
    let import = i
        .unclaimed_import
        .filter(|k| k.root.is_none() && matches!(i.file, FileState::Missing));
    let Some(file) = file else {
        if let Some(import) = import {
            let current = match i.by_root {
                None => Target {
                    id: i.fresh_id.to_string(),
                    name: i.folder_name.to_string(),
                },
                Some(k) if i.by_root_is_empty && k.id != import.id => target(k),
                Some(_) => return relink_or_create(i, may_write),
            };
            return Plan {
                case: Case::OfferImport,
                open: current.clone(),
                // Not yet: the answer is what writes the file. "Start fresh"
                // writes it for `current`, so this folder never asks again.
                write_file: false,
                confirm: Some(Confirm {
                    question: Question::Imported,
                    current,
                    // Adopted, it takes the folder's name ("Imported" says
                    // nothing once it lives somewhere).
                    proposed: Target {
                        id: import.id.clone(),
                        name: i.folder_name.to_string(),
                    },
                }),
            };
        }
        return relink_or_create(i, may_write);
    };
    let from_file = Target {
        id: file.id.clone(),
        name: file.name.clone(),
    };
    match i.by_root {
        Some(known) if known.id == file.id => Plan {
            case: Case::Match,
            // The file carries the display name: renaming there renames here.
            open: from_file,
            write_file: false,
            confirm: None,
        },
        Some(known) => Plan {
            case: Case::Changed,
            open: target(known),
            write_file: false,
            confirm: Some(Confirm {
                question: Question::Changed,
                current: target(known),
                proposed: from_file,
            }),
        },
        None => match i.by_file_id {
            None => Plan {
                case: Case::Unknown,
                open: from_file,
                write_file: false,
                confirm: None,
            },
            Some(_) if !i.other_root_still_claims_it => Plan {
                case: Case::Moved,
                open: from_file,
                write_file: false,
                confirm: None,
            },
            Some(known) => {
                let separate = Target {
                    id: i.fresh_id.to_string(),
                    name: file.name.clone(),
                };
                Plan {
                    case: Case::Copied,
                    open: separate.clone(),
                    // Not yet: until the user answers, the file keeps naming
                    // the original. Next launch this folder is known (as the
                    // separate project), so it asks again as `Changed`.
                    write_file: false,
                    confirm: Some(Confirm {
                        question: Question::CopiedFrom {
                            root: known.root.clone().unwrap_or_default(),
                        },
                        current: separate,
                        proposed: from_file,
                    }),
                }
            }
        },
    }
}

/// No usable file and nothing to offer: relink to what core knows about the
/// folder, or start a new project named after it.
fn relink_or_create(i: &Inputs<'_>, may_write: bool) -> Plan {
    match i.by_root {
        Some(known) => Plan {
            case: Case::Relink,
            open: Target {
                id: known.id.clone(),
                name: known.name.clone(),
            },
            write_file: may_write,
            confirm: None,
        },
        None => Plan {
            case: Case::Create,
            open: Target {
                id: i.fresh_id.to_string(),
                name: i.folder_name.to_string(),
            },
            write_file: may_write,
            confirm: None,
        },
    }
}

/// The folder as core stores it: canonical when possible, so a symlinked
/// path finds the same project.
pub fn root_key(folder: &Path) -> String {
    std::fs::canonicalize(folder)
        .unwrap_or_else(|_| folder.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub fn folder_name(folder: &Path) -> String {
    std::fs::canonicalize(folder)
        .unwrap_or_else(|_| folder.to_path_buf())
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Untitled".into())
}

/// A folder as the header shows it: under the home directory it starts
/// with `~` (`~/Projects/everything`).
pub fn display_path(folder: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && !home.as_os_str().is_empty()
        && let Ok(rest) = folder.strip_prefix(home)
    {
        return if rest.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rest.display())
        };
    }
    folder.display().to_string()
}

pub fn file_path(folder: &Path) -> PathBuf {
    folder.join(DIR).join(FILE)
}

/// Reads `.chaos/project.toml`. `valid_id` is core's UUID check.
pub fn read(folder: &Path, valid_id: impl Fn(&str) -> Option<String>) -> FileState {
    let path = file_path(folder);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileState::Missing,
        Err(e) => return FileState::Unusable(format!("{}: {e}", path.display())),
    };
    parse(&text, valid_id)
}

pub fn parse(text: &str, valid_id: impl Fn(&str) -> Option<String>) -> FileState {
    let file: ProjectFile = match toml::from_str(text) {
        Ok(f) => f,
        Err(e) => return FileState::Unusable(format!("not valid: {e}")),
    };
    if file.version != VERSION {
        return FileState::Unusable(format!(
            "version {} (this build reads version {VERSION})",
            file.version
        ));
    }
    let Some(id) = valid_id(&file.id) else {
        return FileState::Unusable(format!("id {:?} is not a UUID", file.id));
    };
    let name = file.name.trim();
    FileState::Present(ProjectFile {
        version: VERSION,
        id,
        name: if name.is_empty() {
            "Untitled".into()
        } else {
            name.into()
        },
    })
}

pub fn render(target: &Target) -> String {
    let body = toml::to_string(&ProjectFile {
        version: VERSION,
        id: target.id.clone(),
        name: target.name.clone(),
    })
    .unwrap_or_default();
    format!(
        "# Chaos Control project identity. Only the id and display name live\n\
         # here; chat history stays in the app's data directory.\n{body}"
    )
}

/// Writes `.chaos/project.toml` for `target`.
pub fn write(folder: &Path, target: &Target) -> std::io::Result<()> {
    let dir = folder.join(DIR);
    std::fs::create_dir_all(&dir)?;
    // Write then rename, so a crash never leaves half a file.
    let tmp = dir.join(format!("{FILE}.tmp"));
    std::fs::write(&tmp, render(target))?;
    std::fs::rename(tmp, file_path(folder))
}

// ---------- git ----------

/// The directory git reads `info/exclude` from for the repository holding
/// `folder`, if any. Walks up to the repository root. A `.git` *file*
/// (worktrees, submodules) points at the real git dir with `gitdir: ...`; a
/// worktree's git dir has a `commondir` file naming the shared one, which is
/// where `info/exclude` lives.
pub fn git_common_dir(folder: &Path) -> Option<PathBuf> {
    let start = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
            let gitdir = dir.join(gitdir);
            let common = std::fs::read_to_string(gitdir.join("commondir"))
                .ok()
                .map(|c| gitdir.join(c.trim()));
            return Some(common.unwrap_or(gitdir));
        }
    }
    None
}

/// The exclude block this build appends: local `.chaos/` state stays
/// out of git, while `.chaos/knowledge/` is excepted so shared project
/// knowledge shows in `git status` and travels with the repo. The
/// `**/` forms match `.chaos/` at any depth, not only at the repo
/// root: a project launched from a subfolder keeps its whole local
/// `.chaos/` (identity, worktrees) out of git too, exactly as the
/// older anchored-or-bare `.chaos/` block did at every level. The
/// last two patterns keep the knowledge writer's `.staging-*.tmp`
/// staging files out of git too, so a concurrent `git add` (or a
/// crash before the rename) cannot stage one — and they are
/// placed *last* in the file (see [`scheme_upgrade`]) so an
/// operator rule in the same file, including a knowledge
/// negation meant for notes, cannot re-include them. (A tracked
/// `.gitignore` negation still outranks `info/exclude` entirely;
/// see the module docs.) The staging namespace cannot match a
/// final `.md` note (valid topics may start with `.tmp-`), so
/// notes and `INDEX.md` stay visible.
const GIT_EXCLUDE_HEADER: &str =
    "# Chaos Control local state (shared knowledge travels with the repo)";
const GIT_EXCLUDE_PATTERNS: [&str; 8] = [
    ".chaos/*",
    "**/.chaos/*",
    "!.chaos/knowledge/",
    "!**/.chaos/knowledge/",
    "!.chaos/knowledge/**",
    "!**/.chaos/knowledge/**",
    ".chaos/knowledge/.staging-*.tmp",
    "**/.chaos/knowledge/.staging-*.tmp",
];
/// How many leading patterns form the core scheme (everything but
/// the staging-file exclusions, which older installs may lack).
const GIT_EXCLUDE_CORE_PATTERNS: usize = 6;
/// The staging exclusions older builds installed before the
/// staging namespace moved out of the `.tmp-*` space final notes
/// can occupy. Recognised only so upgrades can retire them.
const LEGACY_STAGING_PATTERNS: [&str; 2] =
    [".chaos/knowledge/.tmp-*", "**/.chaos/knowledge/.tmp-*"];
/// The block older builds appended, migrated in place when found.
const LEGACY_GIT_EXCLUDE_HEADER: &str = "# Chaos Control project identity (local unless shared)";

/// Whether a trimmed line is a broad `.chaos/` rule (all of it).
fn is_broad_chaos_line(line: &str) -> bool {
    matches!(line, ".chaos" | ".chaos/" | "/.chaos" | "/.chaos/")
}

/// Whether an exclude file already ignores all of `.chaos/`.
fn excludes_chaos(text: &str) -> bool {
    text.lines().map(str::trim).any(is_broad_chaos_line)
}

/// The legacy block older builds appended, replaced by the shared
/// scheme when found exactly. A broad entry anywhere else is the
/// repo owner's own choice and is never migrated away.
/// Exclusions that restore the base effect for operator
/// negations targeting local `.chaos/` paths (anything under
/// `.chaos/` except the knowledge subtree). Under the legacy
/// broad `.chaos/` directory exclusion such negations could
/// never re-include a file (git does not reopen an excluded
/// parent), so they were ineffective; under the scheme's
/// child patterns (`!` lines after the hides) they would
/// suddenly expose e.g. `.chaos/project.toml`. Re-emitting the
/// negated path as a plain exclusion after everything keeps
/// it hidden, as it was. Knowledge negations are exempt:
/// exposing knowledge is the scheme's whole point.
fn local_negation_exclusions(lines: &[&str]) -> Vec<String> {
    // Known local-state paths whose exclusion never matches the
    // knowledge subtree (root and any-depth forms).
    const LOCAL_EXCLUSIONS: [&str; 4] = [
        ".chaos/project.toml",
        "**/.chaos/project.toml",
        ".chaos/worktrees/**",
        "**/.chaos/worktrees/**",
    ];
    let mut out: Vec<String> = Vec::new();
    let push = |exclusion: &str, out: &mut Vec<String>| {
        if !out.iter().any(|e| e == exclusion) {
            out.push(exclusion.to_string());
        }
    };
    for line in lines {
        let trimmed = line.trim();
        let Some(pattern) = trimmed.strip_prefix('!') else {
            continue;
        };
        let segments: Vec<&str> = pattern.split('/').collect();
        let Some(pos) = segments.windows(2).position(|w| w[0] == ".chaos") else {
            // Generic negations (no literal `.chaos` segment)
            // still match at any depth: `!project.toml` (or
            // `!*.toml`) re-includes `.chaos/project.toml`,
            // which the broad base rule kept hidden while the
            // root file stayed visible. Re-exclude only the
            // identity path; root files are untouched.
            if !pattern.contains('/') && glob_matches_basename(pattern, "project.toml") {
                push(".chaos/project.toml", &mut out);
                push("**/.chaos/project.toml", &mut out);
            }
            continue;
        };
        let Some(child) = segments.get(pos + 1) else {
            continue;
        };
        if *child == "knowledge" {
            continue;
        }
        if child.contains('*') || child.contains('?') || child.contains('[') {
            // A wildcard child (`*`, `**`, `k*`, ...) could match
            // the knowledge directory itself: echoing it as an
            // exclusion would hide shared notes. Protect the
            // known local-state paths instead, which never
            // match the knowledge subtree.
            for exclusion in LOCAL_EXCLUSIONS {
                push(exclusion, &mut out);
            }
        } else {
            push(pattern, &mut out);
        }
    }
    out
}

/// Minimal gitignore basename glob (`*`/`?` only; character
/// classes are treated as matching conservatively by the
/// caller via the `]` fallback in `glob_matches_basename`'s
/// callers — here `[...]` patterns simply fail to match
/// literally, which is the conservative direction for the
/// identity-file check only when they cannot match either).
fn glob_matches_basename(pattern: &str, name: &str) -> bool {
    // Bounded dynamic programming over (pattern, name) offsets:
    // `dp[pi][ni]` is "pattern[pi..] matches name[ni..]", filled
    // from the ends backwards so each suffix pair is evaluated
    // once — a pattern of many `*`s against a non-matching name
    // stays linear in the suffix-pair count instead of
    // exploring every split recursively. Semantics (including
    // the `[...]` fallback to a literal `[`) are unchanged.
    let pattern = pattern.as_bytes();
    let name = name.as_bytes();
    let mut dp = vec![vec![false; name.len() + 1]; pattern.len() + 1];
    for pi in (0..=pattern.len()).rev() {
        for ni in (0..=name.len()).rev() {
            dp[pi][ni] = if pi == pattern.len() {
                ni == name.len()
            } else {
                match pattern[pi] {
                    b'*' => dp[pi + 1][ni] || (ni < name.len() && dp[pi][ni + 1]),
                    b'?' => ni < name.len() && dp[pi + 1][ni + 1],
                    b'[' => match pattern[pi..].iter().position(|&b| b == b']') {
                        Some(end) if end > 1 => {
                            ni < name.len()
                                && pattern[pi + 1..pi + end].contains(&name[ni])
                                && dp[pi + end + 1][ni + 1]
                        }
                        _ => ni < name.len() && pattern[pi] == name[ni] && dp[pi + 1][ni + 1],
                    },
                    b => ni < name.len() && name[ni] == b && dp[pi + 1][ni + 1],
                }
            };
        }
    }
    dp[0][0]
}

/// `tracked_exception` (see [`tracked_local_exception`]): a tracked
/// `.gitignore` negation for a local `.chaos/` path outranks
/// `info/exclude`, so the local re-exclusions below could not
/// keep that path hidden once the broad parent rule is gone.
/// Migration is then skipped (`None`, broad rule preserved)
/// until the tracked exception is removed by hand.
fn migrated_legacy_block(text: &str, tracked_exception: bool) -> Option<String> {
    if tracked_exception {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let pos = lines
        .windows(2)
        .position(|w| w[0].trim() == LEGACY_GIT_EXCLUDE_HEADER && w[1].trim() == ".chaos/")?;
    // An operator's own exclude (not a negation or comment) naming
    // the knowledge subtree, sitting before the legacy block,
    // would be silently overridden by the replacement block's
    // recursive knowledge exceptions landing after it — its
    // effect reversed though its text survives. Move such lines
    // to just after the replacement block so the exclusion the
    // operator wrote stays effective.
    // Only rules targeting the intended `.chaos/knowledge`
    // subtree (a `.chaos` segment immediately followed by a
    // `knowledge` segment): unrelated rules mentioning
    // "knowledge" elsewhere stay put, order and all.
    let is_knowledge_exclude = |line: &str| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            return false;
        }
        let segments: Vec<&str> = line.split('/').collect();
        segments.windows(2).any(|w| w == [".chaos", "knowledge"])
    };
    let mut migrated_lines: Vec<&str> =
        Vec::with_capacity(lines.len() + GIT_EXCLUDE_PATTERNS.len());
    let mut moved: Vec<&str> = Vec::new();
    for line in &lines[..pos] {
        if is_knowledge_exclude(line) {
            moved.push(*line);
        } else {
            migrated_lines.push(*line);
        }
    }
    migrated_lines.push(GIT_EXCLUDE_HEADER);
    // The core scheme only here; the staging exclusions go last
    // in the file (below) so operator rules that follow the
    // migrated block cannot re-include staging files.
    migrated_lines.extend(
        GIT_EXCLUDE_PATTERNS[..GIT_EXCLUDE_CORE_PATTERNS]
            .iter()
            .copied(),
    );
    migrated_lines.extend(moved);
    migrated_lines.extend(&lines[pos + 2..]);
    // Restore the base (hidden) effect of local-path negations
    // that the broad directory exclusion used to nullify.
    let re_exclusions = local_negation_exclusions(&lines);
    migrated_lines.extend(re_exclusions.iter().map(|s| s.as_str()));
    migrated_lines.extend(
        GIT_EXCLUDE_PATTERNS[GIT_EXCLUDE_CORE_PATTERNS..]
            .iter()
            .copied(),
    );
    let lines = migrated_lines;
    let mut migrated = lines.join("\n");
    if text.ends_with('\n') || !text.is_empty() {
        migrated.push('\n');
    }
    Some(migrated)
}

/// Brings an installed core scheme up to date, canonically:
/// removes exact app-managed legacy blocks wherever they occur
/// (above the scheme they exclude the `.chaos/` directory
/// itself, which no child exception can undo; below it they win
/// as the last match), drops the staging-exclusion lines
/// inside the managed block region (current or superseded
/// namespace; identical operator lines elsewhere are preserved
/// as theirs), and places the current staging patterns last in
/// the file, after every operator rule — so no operator rule
/// in `info/exclude` (including a knowledge negation meant for
/// notes) can re-include a staging file. Rules outside the
/// managed block are otherwise preserved.
/// `None` when the file is already canonical.
/// `tracked_exception` (see [`tracked_local_exception`]): when a
/// tracked `.gitignore` negation excepts a local `.chaos/` path,
/// removing an app-managed legacy broad block could expose it
/// (tracked rules outrank the local re-exclusions), so an
/// upgrade that would remove such a block is skipped entirely
/// until the tracked exception is removed by hand.
fn scheme_upgrade(text: &str, tracked_exception: bool) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    if tracked_exception
        && lines
            .windows(2)
            .any(|w| w[0].trim() == LEGACY_GIT_EXCLUDE_HEADER && w[1].trim() == ".chaos/")
    {
        return None;
    }
    let core_pos = core_block_pos(&lines)?;
    let staging_lines: Vec<&str> = GIT_EXCLUDE_PATTERNS[GIT_EXCLUDE_CORE_PATTERNS..].to_vec();
    // The managed staging region, located relative to the core
    // block itself (a comment between header and core must not
    // disguise it): an exact staging pair (current or superseded
    // namespace) in the two slots right after the core, or
    // immediately before the core (or before its header line).
    // Only an exact pair there is ours to retire/reinsert — a
    // single staging-shaped operator line, in or out of the
    // region, is theirs and stays untouched, and the pair
    // re-asserted at the end below covers it either way.
    let staging_pair_at = |start: usize| -> bool {
        start + 1 < lines.len()
            && ((lines[start].trim() == staging_lines[0]
                && lines[start + 1].trim() == staging_lines[1])
                || (lines[start].trim() == LEGACY_STAGING_PATTERNS[0]
                    && lines[start + 1].trim() == LEGACY_STAGING_PATTERNS[1]))
    };
    let after_core = core_pos + GIT_EXCLUDE_CORE_PATTERNS;
    let forward = if staging_pair_at(after_core) {
        after_core..after_core + 2
    } else {
        after_core..after_core
    };
    let mut backward = core_pos..core_pos;
    if core_pos >= 2 && staging_pair_at(core_pos - 2) {
        backward = core_pos - 2..core_pos;
    } else if core_pos >= 3
        && lines[core_pos - 1].trim() == GIT_EXCLUDE_HEADER
        && staging_pair_at(core_pos - 3)
    {
        backward = core_pos - 3..core_pos - 1;
    }
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len() + staging_lines.len());
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed == LEGACY_GIT_EXCLUDE_HEADER
            && lines.get(i + 1).is_some_and(|l| l.trim() == ".chaos/")
        {
            i += 2;
        } else if backward.contains(&i) || forward.contains(&i) {
            i += 1;
        } else {
            kept.push(lines[i]);
            i += 1;
        }
    }
    core_block_pos(&kept)?;
    // Rollback repair gets the same local-negation protection
    // as install/migration: a `!.chaos/project.toml` still in
    // the file must not expose the identity file once the
    // legacy block is gone. Append only exclusions not already
    // present, so canonical files stay byte-identical.
    let re_exclusions = local_negation_exclusions(&lines);
    for exclusion in &re_exclusions {
        if !kept.iter().any(|l| l.trim() == exclusion.as_str()) {
            kept.push(exclusion);
        }
    }
    // Staging exclusions last: retire the managed-region pair
    // (above) and re-assert the pair after every rule that
    // remains, unless the file already ends with it (an
    // operator's own identical lines elsewhere stay theirs).
    let ends_with_staging_pair = |lines: &[&str]| {
        let Some(last) = lines.iter().rposition(|l| !l.trim().is_empty()) else {
            return false;
        };
        last >= 1
            && lines[last - 1].trim() == staging_lines[0]
            && lines[last].trim() == staging_lines[1]
    };
    if !ends_with_staging_pair(&kept) {
        kept.extend(staging_lines.iter().copied());
    }
    let mut upgraded = kept.join("\n");
    if text.ends_with('\n') || !text.is_empty() {
        upgraded.push('\n');
    }
    let normalized = if text.ends_with('\n') || text.is_empty() {
        text.to_string()
    } else {
        format!("{text}\n")
    };
    (upgraded != normalized).then_some(upgraded)
}

/// The position of the contiguous, in-order core scheme block
/// (hide patterns then knowledge exceptions) in `lines`, if the
/// file carries one. Presence alone is not enough: git applies
/// the last matching pattern, so scattered rules in the wrong
/// order do not form the scheme.
fn core_block_pos(lines: &[&str]) -> Option<usize> {
    let core = &GIT_EXCLUDE_PATTERNS[..GIT_EXCLUDE_CORE_PATTERNS];
    lines
        .windows(core.len())
        .position(|w| w.iter().map(|l| l.trim()).eq(core.iter().copied()))
}

/// Rewrites `path` by temp file in the same directory plus rename,
/// preserving the file's permissions when it has any. The migration
/// below replaces an operator's `info/exclude` wholesale (other
/// entries included), so it must never truncate in place: a failed
/// or interrupted `fs::write` would lose those entries too, while a
/// rename either lands the whole new file or leaves the old one.
///
/// `expected` is the file's contents as the caller read them to
/// compute `contents`: if the file no longer matches just before
/// the rename (an operator saved a rule meanwhile), the rewrite
/// is refused (`Ok(false)`) and the caller recomputes from the
/// current contents. Returns whether the rewrite landed. The
/// comparison-plus-rename is not atomic against writers outside
/// the app's own lock (see `exclude_from_git`): a save landing in
/// the final instant before the rename can still be replaced —
/// that residual window is documented for operators rather than
/// promised away.
fn atomic_rewrite(path: &Path, contents: &str, expected: &str) -> std::io::Result<bool> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let permissions = std::fs::metadata(path).ok().map(|m| m.permissions());
    loop {
        let tmp = dir.join(format!(
            ".tmp-exclude-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let written = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Some(permissions) = &permissions {
            let _ = std::fs::set_permissions(&tmp, permissions.clone());
        }
        // Refuse to clobber a version newer than the snapshot the
        // replacement was computed from.
        let current = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        if current != expected {
            let _ = std::fs::remove_file(&tmp);
            return Ok(false);
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        return Ok(true);
    }
}

/// Excludes local `.chaos/` state from the repository's `info/exclude`
/// once, excepting shared knowledge. Migrates the broad block older
/// builds appended; a broad entry from anywhere else is respected.
/// Returns whether it changed the file. Never touches `.gitignore`
/// (a repo may carry its same exception there for fresh clones, as
/// this one does); does nothing outside a repo.
///
/// App writers are serialised on a process-wide lock across the
/// whole read-compute-replace cycle, so concurrent opens in this
/// process cannot replace each other's newer save with a stale
/// snapshot. A direct editor save cannot join that protocol: the
/// expected-contents check in `atomic_rewrite` catches saves that
/// land before its final comparison and the caller recomputes,
/// but a save in the final instant before the rename can still
/// be lost — keep a copy of hand-written rules, and check
/// `git status` after an upgrade (see the module docs).
pub fn exclude_from_git(folder: &Path) -> std::io::Result<bool> {
    static EXCLUDE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = EXCLUDE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    exclude_from_git_inner(folder)
}

/// The file setup should actually rewrite: the exclude file
/// itself, or the final target of its symlink chain when the
/// operator has symlinked it (every link stays intact either
/// way). A dangling chain whose final target's directory exists
/// resolves to that final path, so setup creates the file there
/// as the append-based base did; only a chain that cannot be
/// resolved that far (loops, missing directories) is reported
/// rather than replaced.
fn exclude_target(path: &Path) -> std::io::Result<PathBuf> {
    fn unresolvable(e: &std::io::Error) -> std::io::Error {
        std::io::Error::new(
            e.kind(),
            format!(
                "info/exclude is a symlink whose target cannot be resolved ({e}); \
                 install the Chaos Control exclude rules at its target by hand"
            ),
        )
    }
    let mut current = path.to_path_buf();
    let mut followed_link = false;
    for _ in 0..40 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                followed_link = true;
                let raw = std::fs::read_link(&current).map_err(|e| unresolvable(&e))?;
                current = if raw.is_absolute() {
                    raw
                } else {
                    current.parent().unwrap_or(Path::new(".")).join(raw)
                };
            }
            Ok(_) => return Ok(current),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !followed_link {
                    // Plain missing file (its info directory may
                    // not exist yet): the normal install path
                    // creates both.
                    return Ok(current);
                }
                // Final missing target of a dangling chain:
                // creatable when its directory exists (setup
                // creates the file there).
                return match current.parent() {
                    Some(parent) if parent.is_dir() => Ok(current),
                    _ => Err(unresolvable(&e)),
                };
            }
            Err(e) => return Err(unresolvable(&e)),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "info/exclude is a symlink chain that does not resolve within 40 hops; \
         install the Chaos Control exclude rules at its target by hand",
    ))
}

/// The repository root holding `folder` (first ancestor with a
/// `.git` entry), if any.
fn repo_root(folder: &Path) -> Option<PathBuf> {
    let start = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// Roots of every checkout sharing this repo's `info/exclude`:
/// the main worktree plus each linked worktree registered in
/// the common git dir. A rewrite of the shared file affects
/// them all, so their tracked rules count too.
fn sibling_worktree_roots(folder: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(common) = git_common_dir(folder) {
        if let Some(parent) = common.parent() {
            roots.push(parent.to_path_buf());
        }
        if let Ok(entries) = std::fs::read_dir(common.join("worktrees")) {
            for entry in entries.flatten() {
                if let Ok(text) = std::fs::read_to_string(entry.path().join("gitdir")) {
                    let gitfile = PathBuf::from(text.trim());
                    if let Some(parent) = gitfile.parent() {
                        roots.push(parent.to_path_buf());
                    }
                }
            }
        }
    }
    roots
}

/// A negation pattern from the `.gitignore` in directory
/// `dir_rel` (relative to the repo root, `""` for the root),
/// resolved to the root-relative form
/// [`local_negation_exclusions`] classifies. Git semantics:
/// a leading `/` anchors at `dir_rel` (so `/project.toml` in
/// the root ignore file is the root file, never identity,
/// while in `.chaos/` it is identity); a pattern containing a
/// slash is relative to `dir_rel`; a slash-less pattern (or a
/// `**/`-only prefix) matches a basename at any depth under
/// `dir_rel`.
fn resolve_negation(dir_rel: &str, pattern: &str) -> String {
    if let Some(anchored) = pattern.strip_prefix('/') {
        if dir_rel.is_empty() {
            format!("/{anchored}")
        } else {
            format!("{dir_rel}/{anchored}")
        }
    } else {
        let mut basename = pattern;
        while let Some(rest) = basename.strip_prefix("**/") {
            basename = rest;
        }
        if !basename.contains('/') {
            if dir_rel.ends_with(".chaos") {
                format!("{dir_rel}/{basename}")
            } else {
                basename.to_string()
            }
        } else if dir_rel.is_empty() {
            pattern.to_string()
        } else {
            format!("{dir_rel}/{pattern}")
        }
    }
}

/// Whether the `.gitignore` at `path` (in repo-relative
/// directory `dir_rel`) negates a local `.chaos/` path.
fn ignore_file_has_local_exception(path: &Path, dir_rel: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| {
        let owned: Vec<String> = text
            .lines()
            .map(|line| match line.trim().strip_prefix('!') {
                Some(pattern) => format!("!{}", resolve_negation(dir_rel, pattern)),
                None => line.to_string(),
            })
            .collect();
        let lines: Vec<&str> = owned.iter().map(String::as_str).collect();
        !local_negation_exclusions(&lines).is_empty()
    })
}

/// Whether any tracked `.gitignore` that applies to a local
/// `.chaos/` path sharing this `info/exclude` excepts such a
/// path — identity, worktrees — with a negation: every sibling
/// worktree's root and `.chaos/` ignore files, plus the
/// triggering project folder's own when it is a subfolder
/// project. Tracked per-directory rules outrank
/// `info/exclude`, so such an exception would become effective
/// the moment a broad parent exclusion is replaced by the
/// scheme's child patterns, and no re-exclusion recorded in
/// `info/exclude` can override it. Paths that would remove a
/// broad rule inspect this first and leave the file untouched
/// while it holds (see [`migrated_legacy_block`] /
/// [`scheme_upgrade`]); first install falls back to the broad
/// block itself. Knowledge negations don't count: exposing
/// notes is the scheme's point.
fn tracked_local_exception(folder: &Path) -> bool {
    let Some(root) = repo_root(folder) else {
        return false;
    };
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for candidate in sibling_worktree_roots(folder)
        .into_iter()
        .chain([root.clone()])
    {
        let key = std::fs::canonicalize(&candidate).unwrap_or(candidate.clone());
        if !seen.contains(&key) {
            seen.push(key);
            roots.push(candidate);
        }
    }
    for worktree in &roots {
        if ignore_file_has_local_exception(&worktree.join(".gitignore"), "")
            || ignore_file_has_local_exception(&worktree.join(".chaos/.gitignore"), ".chaos")
        {
            return true;
        }
    }
    // The triggering project folder itself, when it sits below
    // the repo root (a subfolder project): its own ignore files
    // apply to its `.chaos/` paths.
    let canon_folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    if canon_folder != root
        && let Ok(rel) = canon_folder.strip_prefix(&root)
    {
        let rel = rel.to_string_lossy().replace('\\', "/");
        let chaos_rel = format!("{rel}/.chaos");
        if ignore_file_has_local_exception(&canon_folder.join(".gitignore"), &rel)
            || ignore_file_has_local_exception(&canon_folder.join(".chaos/.gitignore"), &chaos_rel)
        {
            return true;
        }
    }
    false
}

fn exclude_from_git_inner(folder: &Path) -> std::io::Result<bool> {
    let Some(git) = git_common_dir(folder) else {
        return Ok(false);
    };
    let info = git.join("info");
    let link_path = info.join("exclude");
    // A symlinked exclude file is the operator's own arrangement:
    // update its target atomically and leave the link itself
    // intact, rather than replacing the link with a regular file.
    // The target is re-resolved on every attempt (and rechecked
    // at each mutation boundary below), so a retargeted link is
    // followed to its new target instead of rewriting the old one.
    // The rewrite cases re-read and recompute if the file changed
    // under them (see `atomic_rewrite`'s expected-contents check),
    // so an operator's concurrent save is merged into the
    // replacement instead of being replaced by a stale snapshot.
    for _ in 0..8 {
        let path = exclude_target(&link_path)?;
        let existing = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        // Tracked `.gitignore` exceptions for local paths
        // outrank this file: paths that would remove a broad
        // parent rule inspect them and skip while one holds.
        let tracked_exception = tracked_local_exception(folder);
        if core_block_pos(&existing.lines().collect::<Vec<_>>()).is_some() {
            // Already migrated — unless the install needs its
            // upgrade: an exact legacy block (from any position,
            // e.g. appended by a rollback build) or scheme
            // patterns an older install lacks.
            let Some(upgraded) = scheme_upgrade(&existing, tracked_exception) else {
                return Ok(false);
            };
            if exclude_target(&link_path)? != path {
                continue;
            }
            if atomic_rewrite(&path, &upgraded, &existing)? {
                return Ok(true);
            }
            continue;
        }
        if excludes_chaos(&existing) {
            // Only migrate the exact block older builds appended; any
            // other broad entry is the repo owner's own choice.
            let Some(migrated) = migrated_legacy_block(&existing, tracked_exception) else {
                return Ok(false);
            };
            if exclude_target(&link_path)? != path {
                continue;
            }
            if atomic_rewrite(&path, &migrated, &existing)? {
                return Ok(true);
            }
            continue;
        }
        // First install goes through the same staged replacement
        // as migration: a failed multi-line append could otherwise
        // leave the hide patterns installed without the knowledge
        // exceptions behind them. The core block is placed
        // *before* the existing contents, so operator rules
        // already in the file (e.g. an explicit exclusion for one
        // knowledge note) keep their precedence over the new
        // exceptions instead of being silently reversed by them.
        // The staging exclusions are the exception: they go
        // *after* the existing contents (last in the file), so
        // an existing knowledge negation meant for notes cannot
        // re-include the writer's staging files.
        std::fs::create_dir_all(&info)?;
        let mut installed = String::new();
        if tracked_exception {
            // A tracked negation excepts a local path and
            // outranks this file, so the scheme's child patterns
            // could not keep it hidden — the previous installer
            // protected it with the broad parent exclusion, so
            // install that (in the exact legacy-block form the
            // migration path recognises) until the tracked
            // exception is removed by hand. Notes stay hidden
            // meanwhile: the safe side.
            installed.push_str(LEGACY_GIT_EXCLUDE_HEADER);
            installed.push_str("\n.chaos/\n");
            installed.push_str(&existing);
        } else {
            installed.push_str(GIT_EXCLUDE_HEADER);
            installed.push('\n');
            for pattern in &GIT_EXCLUDE_PATTERNS[..GIT_EXCLUDE_CORE_PATTERNS] {
                installed.push_str(pattern);
                installed.push('\n');
            }
            installed.push_str(&existing);
            // As in migration: keep local-path negations that the
            // base broad rule nullified from exposing identity or
            // worktree state under the scheme's child patterns.
            for exclusion in local_negation_exclusions(&existing.lines().collect::<Vec<_>>()) {
                if !installed.ends_with('\n') {
                    installed.push('\n');
                }
                installed.push_str(&exclusion);
                installed.push('\n');
            }
            for pattern in &GIT_EXCLUDE_PATTERNS[GIT_EXCLUDE_CORE_PATTERNS..] {
                if !installed.ends_with('\n') {
                    installed.push('\n');
                }
                installed.push_str(pattern);
                installed.push('\n');
            }
        }
        if exclude_target(&link_path)? != path {
            continue;
        }
        if atomic_rewrite(&path, &installed, &existing)? {
            return Ok(true);
        }
        continue;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "info/exclude kept changing while updating it; left untouched",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59";
    const B: &str = "5f0c9d1a-7b2e-4e8f-a1c3-9d8e7f6a5b4c";
    const FRESH: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";

    fn known(id: &str, name: &str, root: &str) -> Known {
        Known {
            id: id.into(),
            name: name.into(),
            root: Some(root.into()),
        }
    }

    fn file(id: &str, name: &str) -> FileState {
        FileState::Present(ProjectFile {
            version: 1,
            id: id.into(),
            name: name.into(),
        })
    }

    fn inputs<'a>(
        file: &'a FileState,
        by_root: Option<&'a Known>,
        by_file_id: Option<&'a Known>,
    ) -> Inputs<'a> {
        Inputs {
            file,
            by_root,
            by_file_id,
            other_root_still_claims_it: false,
            folder_name: "starpoint",
            fresh_id: FRESH,
            unclaimed_import: None,
            by_root_is_empty: false,
        }
    }

    const IMPORTED: &str = "1c2d3e4f-5a6b-4c7d-8e9f-0a1b2c3d4e5f";

    fn imported() -> Known {
        Known {
            id: IMPORTED.into(),
            name: "Imported".into(),
            root: None,
        }
    }

    #[test]
    fn a_new_folder_is_offered_the_unclaimed_import() {
        let imp = imported();
        let mut i = inputs(&FileState::Missing, None, None);
        i.unclaimed_import = Some(&imp);
        let plan = decide(&i);
        assert_eq!(plan.case, Case::OfferImport);
        assert_eq!(plan.open.id, FRESH, "starts fresh until the user answers");
        assert!(!plan.write_file, "the answer writes the file");
        let c = plan.confirm.unwrap();
        assert_eq!(c.question, Question::Imported);
        assert_eq!(c.current.id, FRESH);
        assert_eq!(c.proposed.id, IMPORTED);
        assert_eq!(
            c.proposed.name, "starpoint",
            "adopted, it takes the folder's name"
        );
    }

    #[test]
    fn an_unanswered_offer_is_made_again_while_the_placeholder_is_empty() {
        let imp = imported();
        let placeholder = known(A, "starpoint", "/src/starpoint");
        let mut i = inputs(&FileState::Missing, Some(&placeholder), None);
        i.unclaimed_import = Some(&imp);
        i.by_root_is_empty = true;
        let plan = decide(&i);
        assert_eq!(plan.case, Case::OfferImport);
        assert_eq!(plan.open.id, A, "keeps the placeholder, no second project");
        assert_eq!(plan.confirm.unwrap().current.id, A);
        // Once something was said there, the folder is just known.
        i.by_root_is_empty = false;
        let plan = decide(&i);
        assert_eq!(plan.case, Case::Relink);
        assert!(plan.confirm.is_none());
    }

    #[test]
    fn the_import_is_never_offered_once_the_folder_has_a_file() {
        let imp = imported();
        // "Start fresh" wrote the file: it matches, so nothing is asked.
        let k = known(A, "starpoint", "/src/starpoint");
        let f = file(A, "starpoint");
        let mut i = inputs(&f, Some(&k), Some(&k));
        i.unclaimed_import = Some(&imp);
        i.by_root_is_empty = true;
        assert_eq!(decide(&i).case, Case::Match);
        assert!(decide(&i).confirm.is_none());
        // A cloned repo's file with an unknown UUID: its own project.
        let f = file(B, "everything");
        let mut i = inputs(&f, None, None);
        i.unclaimed_import = Some(&imp);
        assert_eq!(decide(&i).case, Case::Unknown);
        // An unreadable file can't record an answer: no offer.
        let f = FileState::Unusable("version 2".into());
        let mut i = inputs(&f, None, None);
        i.unclaimed_import = Some(&imp);
        assert_eq!(decide(&i).case, Case::Create);
    }

    #[test]
    fn a_project_with_a_live_root_is_never_offered() {
        let rooted = Known {
            root: Some("/src/elsewhere".into()),
            ..imported()
        };
        let mut i = inputs(&FileState::Missing, None, None);
        i.unclaimed_import = Some(&rooted);
        let plan = decide(&i);
        assert_eq!(plan.case, Case::Create);
        assert!(plan.confirm.is_none());
    }

    #[test]
    fn missing_file_in_an_unknown_folder_creates_a_project() {
        let plan = decide(&inputs(&FileState::Missing, None, None));
        assert_eq!(plan.case, Case::Create);
        assert_eq!(plan.open.id, FRESH);
        assert_eq!(plan.open.name, "starpoint");
        assert!(plan.write_file);
        assert!(plan.confirm.is_none());
    }

    #[test]
    fn missing_file_in_a_known_folder_relinks() {
        let k = known(A, "Starpoint", "/src/starpoint");
        let plan = decide(&inputs(&FileState::Missing, Some(&k), None));
        assert_eq!(plan.case, Case::Relink);
        assert_eq!(plan.open.id, A);
        assert_eq!(plan.open.name, "Starpoint");
        assert!(plan.write_file, "rewrites the file with the known UUID");
    }

    #[test]
    fn matching_file_opens_it_and_takes_its_name() {
        let k = known(A, "Old name", "/src/starpoint");
        let f = file(A, "New name");
        let plan = decide(&inputs(&f, Some(&k), Some(&k)));
        assert_eq!(plan.case, Case::Match);
        assert_eq!(plan.open.id, A);
        assert_eq!(plan.open.name, "New name", "renaming changes the name only");
        assert!(!plan.write_file);
        assert!(plan.confirm.is_none());
    }

    #[test]
    fn changed_uuid_in_a_known_folder_keeps_the_old_project_and_asks() {
        let k = known(A, "Starpoint", "/src/starpoint");
        let f = file(B, "Someone else's");
        let plan = decide(&inputs(&f, Some(&k), None));
        assert_eq!(plan.case, Case::Changed);
        assert_eq!(plan.open.id, A, "never switches silently");
        assert!(
            !plan.write_file,
            "the file is left as found until the user answers"
        );
        let c = plan.confirm.unwrap();
        assert_eq!(c.question, Question::Changed);
        assert_eq!(c.current.id, A);
        assert_eq!(c.proposed.id, B);
    }

    #[test]
    fn unknown_uuid_starts_a_local_project_under_it() {
        let f = file(B, "everything");
        let plan = decide(&inputs(&f, None, None));
        assert_eq!(plan.case, Case::Unknown);
        assert_eq!(plan.open.id, B);
        assert_eq!(plan.open.name, "everything");
        assert!(!plan.write_file);
        assert!(plan.confirm.is_none());
    }

    #[test]
    fn known_uuid_from_a_folder_that_is_gone_moved_here() {
        let k = known(B, "everything", "/old/everything");
        let f = file(B, "everything");
        let plan = decide(&inputs(&f, None, Some(&k)));
        assert_eq!(plan.case, Case::Moved);
        assert_eq!(plan.open.id, B);
    }

    #[test]
    fn known_uuid_from_a_folder_that_still_claims_it_is_a_copy() {
        let k = known(B, "everything", "/src/everything");
        let f = file(B, "everything");
        let mut i = inputs(&f, None, Some(&k));
        i.other_root_still_claims_it = true;
        let plan = decide(&i);
        assert_eq!(plan.case, Case::Copied);
        assert_eq!(
            plan.open.id, FRESH,
            "a copy never opens the original's history"
        );
        assert!(!plan.write_file);
        let c = plan.confirm.unwrap();
        assert_eq!(
            c.question,
            Question::CopiedFrom {
                root: "/src/everything".into()
            }
        );
        assert_eq!(c.proposed.id, B);
    }

    #[test]
    fn unusable_file_is_never_overwritten() {
        let f = FileState::Unusable("version 2".into());
        let plan = decide(&inputs(&f, None, None));
        assert_eq!(plan.case, Case::Create);
        assert!(!plan.write_file);
        let k = known(A, "Starpoint", "/src/starpoint");
        let plan = decide(&inputs(&f, Some(&k), None));
        assert_eq!(plan.case, Case::Relink);
        assert!(!plan.write_file);
    }

    #[test]
    fn paths_under_home_start_with_a_tilde() {
        let home = Path::new("/home/hx");
        assert_eq!(
            display_path(Path::new("/home/hx/Projects/everything"), Some(home)),
            "~/Projects/everything"
        );
        assert_eq!(display_path(Path::new("/home/hx"), Some(home)), "~");
        assert_eq!(
            display_path(Path::new("/home/hxx/a"), Some(home)),
            "/home/hxx/a"
        );
        assert_eq!(display_path(Path::new("/srv/x"), None), "/srv/x");
    }

    fn uuid_ok(s: &str) -> Option<String> {
        (s.len() == 36).then(|| s.to_ascii_lowercase())
    }

    #[test]
    fn parse_and_render_round_trip() {
        let t = Target {
            id: A.into(),
            name: "Star \"point\"".into(),
        };
        let text = render(&t);
        assert!(text.starts_with('#'));
        match parse(&text, uuid_ok) {
            FileState::Present(f) => {
                assert_eq!(f.id, A);
                assert_eq!(f.name, "Star \"point\"");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse("version = 2\nid = \"x\"\nname = \"y\"", uuid_ok),
            FileState::Unusable(_)
        ));
        assert!(matches!(
            parse("version = 1\nid = \"nope\"\nname = \"y\"", uuid_ok),
            FileState::Unusable(_)
        ));
        assert!(matches!(
            parse("not toml [", uuid_ok),
            FileState::Unusable(_)
        ));
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cc-project-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_then_read() {
        let dir = temp("rw");
        assert_eq!(read(&dir, uuid_ok), FileState::Missing);
        let t = Target {
            id: A.into(),
            name: "starpoint".into(),
        };
        write(&dir, &t).unwrap();
        assert_eq!(
            read(&dir, uuid_ok),
            FileState::Present(ProjectFile {
                version: 1,
                id: A.into(),
                name: "starpoint".into()
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exclude_is_appended_once_and_gitignore_is_untouched() {
        let repo = temp("exclude");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::write(
            repo.join(".git/info/exclude"),
            "# git ls-files --others\n*.log",
        )
        .unwrap();
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        let sub = repo.join("crates/app");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        assert!(
            !exclude_from_git(&sub).unwrap(),
            "found from a subfolder too"
        );
        let text = std::fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
        // Local state excluded at any depth, shared knowledge excepted.
        assert!(text.contains(
            ".chaos/*\n**/.chaos/*\n!.chaos/knowledge/\n!**/.chaos/knowledge/\n\
             !.chaos/knowledge/**\n!**/.chaos/knowledge/**\n"
        ));
        // The staging exclusions come after the operator's
        // existing rules, last in the file, so no rule there can
        // re-include a staging file.
        assert!(
            text.ends_with(".chaos/knowledge/.staging-*.tmp\n**/.chaos/knowledge/.staging-*.tmp\n"),
            "staging exclusions last: {text}"
        );
        // The managed block is installed before the operator's
        // existing rules, whose precedence it must not reverse.
        assert!(text.starts_with(GIT_EXCLUDE_HEADER), "{text}");
        assert!(
            text.find("# git ls-files --others\n*.log")
                .is_some_and(|pos| pos > text.find("!**/.chaos/knowledge/**").unwrap()),
            "existing rules follow the managed block: {text}"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join(".gitignore")).unwrap(),
            "target/\n"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn exclude_creates_info_and_respects_an_existing_entry() {
        let repo = temp("exclude-new");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        assert!(repo.join(".git/info/exclude").is_file());
        let other = temp("exclude-existing");
        std::fs::create_dir_all(other.join(".git/info")).unwrap();
        std::fs::write(other.join(".git/info/exclude"), "/.chaos\n").unwrap();
        assert!(!exclude_from_git(&other).unwrap());
        let none = temp("no-repo");
        assert!(!exclude_from_git(&none).unwrap());
        for d in [repo, other, none] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn legacy_broad_exclude_block_is_migrated_to_shared_knowledge() {
        let repo = temp("exclude-migrate");
        let init = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["init", "--quiet", "--template="])
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "git init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::write(
            repo.join(".git/info/exclude"),
            "*.log\n# Chaos Control project identity (local unless shared)\n.chaos/\nbuild/\n",
        )
        .unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        assert!(
            !exclude_from_git(&repo).unwrap(),
            "idempotent after migration"
        );
        let text = std::fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
        assert!(text.starts_with("*.log\n"));
        assert!(text.contains(
            ".chaos/*\n**/.chaos/*\n!.chaos/knowledge/\n!**/.chaos/knowledge/\n\
             !.chaos/knowledge/**\n!**/.chaos/knowledge/**\n"
        ));
        // The operator's `build/` rule stays, and the staging
        // exclusions follow it, last in the file.
        let build = text.find("\nbuild/\n").unwrap();
        let staging = text.rfind(".chaos/knowledge/.staging-*.tmp").unwrap();
        assert!(staging > build, "{text}");
        assert!(text.ends_with("**/.chaos/knowledge/.staging-*.tmp\n"));
        assert!(!text.lines().any(|l| l.trim() == ".chaos/"));

        // Check Git's interpretation of the rules, including parent
        // directories and the later exclusion of temporary staging files.
        for prefix in ["", "subproject/"] {
            for (path, ignored) in [
                (".chaos/project.toml", true),
                (".chaos/worktrees/agent/work.md", true),
                (".chaos/knowledge/INDEX.md", false),
                (".chaos/knowledge/guide.md", false),
                (".chaos/knowledge/.staging-note.tmp", true),
            ] {
                let path = format!("{prefix}{path}");
                let result = std::process::Command::new("git")
                    .current_dir(&repo)
                    .args(["-c", "core.excludesFile=", "check-ignore", "--quiet", "--"])
                    .arg(&path)
                    .output()
                    .unwrap();
                assert_eq!(
                    result.status.code(),
                    Some(if ignored { 0 } else { 1 }),
                    "{path}: {}",
                    String::from_utf8_lossy(&result.stderr)
                );
            }
        }

        // The migration rewrote the file atomically: no temp left behind.
        let leftovers: Vec<String> = std::fs::read_dir(repo.join(".git/info"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".tmp-exclude-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn atomic_rewrite_refuses_to_clobber_a_newer_exclude_file() {
        let repo = temp("exclude-stale");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        std::fs::write(&path, "operator rule\n").unwrap();
        // Computed from a stale snapshot: refused, nothing changes.
        assert!(!atomic_rewrite(&path, "stale rewrite\n", "an older snapshot\n").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "operator rule\n");
        // Computed from the current contents: lands.
        assert!(atomic_rewrite(&path, "replacement\n", "operator rule\n").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement\n");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn legacy_block_appended_after_the_scheme_by_a_rollback_is_repaired() {
        let repo = temp("exclude-rollback");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let path = repo.join(".git/info/exclude");
        // Simulate an older build reopening the migrated checkout:
        // it appends its broad block after the scheme, which would
        // override the knowledge exceptions (last match wins).
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            write!(
                f,
                "# Chaos Control project identity (local unless shared)\n.chaos/\n"
            )
            .unwrap();
        }
        assert!(exclude_from_git(&repo).unwrap(), "the repair lands");
        assert!(!exclude_from_git(&repo).unwrap(), "and is idempotent");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("!.chaos/knowledge/**"), "{text}");
        assert!(
            !text.lines().any(|l| l.trim() == ".chaos/"),
            "the broad legacy rule is gone: {text}"
        );
        assert!(
            !text.contains(LEGACY_GIT_EXCLUDE_HEADER),
            "its header goes with it: {text}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn an_operators_own_broad_entry_after_the_scheme_is_respected() {
        let repo = temp("exclude-operator-broad");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let path = repo.join(".git/info/exclude");
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f, "/.chaos").unwrap();
        }
        // Not the app-managed legacy block, so it stays (and the
        // docs scope the knowledge guarantee accordingly). The
        // staging pair is re-asserted after it (last in file)
        // on the first reopen, then the file is canonical.
        assert!(exclude_from_git(&repo).unwrap(), "staging moves last");
        assert!(!exclude_from_git(&repo).unwrap(), "then idempotent");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.lines().any(|l| l.trim() == "/.chaos"), "{text}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn legacy_block_above_the_scheme_is_removed_too() {
        // A legacy broad rule above the scheme excludes the
        // `.chaos/` directory itself, which no child exception
        // can undo — position does not matter, the exact
        // app-managed block goes.
        let repo = temp("exclude-legacy-above");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let path = repo.join(".git/info/exclude");
        let scheme = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            format!("# Chaos Control project identity (local unless shared)\n.chaos/\n{scheme}"),
        )
        .unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(LEGACY_GIT_EXCLUDE_HEADER), "{text}");
        assert!(!text.lines().any(|l| l.trim() == ".chaos/"), "{text}");
        assert!(text.contains("!.chaos/knowledge/**"), "{text}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn an_older_six_pattern_install_gains_the_staging_exclusions() {
        let repo = temp("exclude-upgrade");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        std::fs::write(
            &path,
            "# Chaos Control local state (shared knowledge travels with the repo)\n\
             .chaos/*\n**/.chaos/*\n!.chaos/knowledge/\n!**/.chaos/knowledge/\n\
             !.chaos/knowledge/**\n!**/.chaos/knowledge/**\n",
        )
        .unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        assert!(
            !exclude_from_git(&repo).unwrap(),
            "idempotent after upgrade"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        // Placed last in the file, after the core block, so staging files lose.
        let exceptions = text.rfind("!**/.chaos/knowledge/**").unwrap();
        let staging = text.rfind("**/.chaos/knowledge/.staging-*.tmp").unwrap();
        assert!(staging > exceptions, "{text}");
        assert!(text.contains(".chaos/knowledge/.staging-*.tmp\n"), "{text}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn staging_exclusions_above_the_core_block_are_moved_after_it() {
        // Git applies the last matching pattern: staging rules
        // sitting above the knowledge exceptions lose to them.
        // The upgrade recognises the core block in order and
        // re-inserts staging exclusions last in the file.
        let repo = temp("exclude-staging-order");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let path = repo.join(".git/info/exclude");
        let scheme = std::fs::read_to_string(&path).unwrap();
        let staging: Vec<&str> = scheme.lines().filter(|l| l.contains(".staging-")).collect();
        let rest: Vec<&str> = scheme
            .lines()
            .filter(|l| !l.contains(".staging-"))
            .collect();
        let mut shuffled = staging;
        shuffled.extend(rest);
        std::fs::write(&path, format!("{}\n", shuffled.join("\n"))).unwrap();
        assert!(exclude_from_git(&repo).unwrap(), "the reorder lands");
        assert!(
            !exclude_from_git(&repo).unwrap(),
            "idempotent once canonical"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let exceptions = text.rfind("!**/.chaos/knowledge/**").unwrap();
        let staging_pos = text.rfind("**/.chaos/knowledge/.staging-*.tmp").unwrap();
        assert!(staging_pos > exceptions, "{text}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_exclude_file_keeps_its_link_and_updates_the_target() {
        let repo = temp("exclude-symlink");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let target = repo.join("shared-exclude");
        std::fs::write(&target, "*.log\n").unwrap();
        let link = repo.join(".git/info/exclude");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the operator's symlink is not replaced"
        );
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.starts_with(GIT_EXCLUDE_HEADER), "{text}");
        assert!(text.contains("*.log\n"), "{text}");
        assert!(text.contains("!.chaos/knowledge/**"), "{text}");
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn migration_keeps_an_operators_knowledge_exclusion_effective() {
        // The operator excluded one knowledge file before the
        // legacy block. The replacement block's recursive
        // exception landing after that line would silently
        // reverse it, so migration moves the line after the
        // block: text preserved, effect preserved.
        let repo = temp("exclude-keep-secret");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        std::fs::write(
            &path,
            "*.log\nknowledge/*.md\n!knowledge/public.md\n.chaos/knowledge/secret.md\n\
             # Chaos Control project identity (local unless shared)\n.chaos/\n\
             !.chaos/project.toml\nbuild/\n",
        )
        .unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        let exceptions = text.rfind("!**/.chaos/knowledge/**").unwrap();
        let secret = text.rfind(".chaos/knowledge/secret.md").unwrap();
        assert!(
            secret > exceptions,
            "operator exclusion must follow the exceptions: {text}"
        );
        // Unrelated `knowledge/` rules (not `.chaos/knowledge`)
        // stay where they were, in their original order: moving
        // the positive rule after its negation would hide
        // `knowledge/public.md` outside `.chaos/`.
        let star = text.find("*.log").unwrap();
        let any_md = text.find("knowledge/*.md").unwrap();
        let public = text.find("!knowledge/public.md").unwrap();
        let header = text.find(GIT_EXCLUDE_HEADER).unwrap();
        assert!(
            star < any_md && any_md < public && public < header,
            "unrelated rules preserved in place and order: {text}"
        );
        // A pre-existing negation for a local-state path was
        // ineffective under the broad directory exclusion; the
        // migration re-excludes it after the negation so the
        // identity file does not become stageable.
        let negation = text.rfind("!.chaos/project.toml").unwrap();
        let re_exclusion = text[negation..].find("\n.chaos/project.toml\n").unwrap();
        assert!(re_exclusion > 0, "{text}");
        assert!(text.starts_with("*.log\n"), "{text}");
        assert!(text.contains("\nbuild/\n"), "{text}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_exclude_symlink_gets_its_target_created() {
        let repo = temp("exclude-dangling");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::create_dir_all(repo.join("shared")).unwrap();
        let target = repo.join("shared/exclude");
        let link = repo.join(".git/info/exclude");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link itself is preserved"
        );
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.contains("!.chaos/knowledge/**"), "{text}");
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_chain_creates_only_the_final_target() {
        // exclude -> alias -> final (missing): setup must create
        // `final` and leave both links intact, never replace the
        // intermediate alias with a regular file.
        let repo = temp("exclude-chain");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::create_dir_all(repo.join("shared")).unwrap();
        let final_target = repo.join("shared/final-exclude");
        let alias = repo.join("shared/alias");
        std::os::unix::fs::symlink(&final_target, &alias).unwrap();
        let link = repo.join(".git/info/exclude");
        std::os::unix::fs::symlink(&alias, &link).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        for p in [&link, &alias] {
            assert!(
                std::fs::symlink_metadata(p)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{p:?} must remain a symlink"
            );
        }
        let text = std::fs::read_to_string(&final_target).unwrap();
        assert!(text.contains("!.chaos/knowledge/**"), "{text}");
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn first_install_preserves_an_existing_knowledge_exclusion() {
        // The operator already excluded one note. Installing the
        // managed block after it would put the knowledge
        // exceptions last and silently un-exclude the note, so
        // the block goes before the existing contents.
        let repo = temp("exclude-first-secret");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        std::fs::write(
            &path,
            "*.log\n!.chaos/project.toml\n.chaos/knowledge/secret.md\n",
        )
        .unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        let text = std::fs::read_to_string(&path).unwrap();
        let exceptions = text.rfind("!**/.chaos/knowledge/**").unwrap();
        let secret = text.rfind(".chaos/knowledge/secret.md").unwrap();
        assert!(
            secret > exceptions,
            "existing exclusion stays effective: {text}"
        );
        // And the local-path negation gains a re-exclusion after
        // it, keeping the identity file hidden as it was.
        let negation = text.rfind("!.chaos/project.toml").unwrap();
        assert!(
            text[negation..].contains("\n.chaos/project.toml\n"),
            "identity re-excluded after its negation: {text}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_customized_core_block_is_not_silently_superseded() {
        // An exclusion inserted inside the installed block breaks
        // contiguity; reopening must not append a fresh block
        // after it (which would reverse the exclusion). The
        // prepend path keeps the operator's line last.
        let repo = temp("exclude-customized");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let path = repo.join(".git/info/exclude");
        let installed = std::fs::read_to_string(&path).unwrap();
        // Break contiguity with an operator line inside the block
        // and put the exclusion after every exception (where it
        // is effective): reopening must not supersede it.
        let customized = installed
            .replace(
                "!.chaos/knowledge/\n",
                "!.chaos/knowledge/\n# operator addition\n",
            )
            .replace(
                "!**/.chaos/knowledge/**\n",
                "!**/.chaos/knowledge/**\n.chaos/knowledge/secret.md\n",
            );
        assert_ne!(customized, installed);
        std::fs::write(&path, &customized).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        let exceptions = text.rfind("!**/.chaos/knowledge/**").unwrap();
        let secret = text.rfind(".chaos/knowledge/secret.md").unwrap();
        assert!(
            secret > exceptions,
            "customized exclusion stays effective: {text}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn an_operators_own_staging_line_outside_the_block_survives() {
        // A `.tmp-*` exclusion the operator wrote for their own
        // drafts (same text as the superseded staging pattern)
        // sits outside the managed region: upgrades must not
        // delete what they cannot prove is theirs.
        let repo = temp("exclude-operator-staging");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let path = repo.join(".git/info/exclude");
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f, ".chaos/knowledge/.tmp-*").unwrap();
        }
        // The managed staging pair moves after the operator
        // line (last in file); the line itself is not the
        // managed pair and survives every later upgrade.
        assert!(exclude_from_git(&repo).unwrap(), "staging moves last");
        assert!(!exclude_from_git(&repo).unwrap(), "then idempotent");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.lines().any(|l| l.trim() == ".chaos/knowledge/.tmp-*"),
            "operator line preserved: {text}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn glob_matcher_is_bounded_and_preserves_semantics() {
        for (pattern, name, expected) in [
            ("project.toml", "project.toml", true),
            ("*.toml", "project.toml", true),
            ("p*.toml", "project.toml", true),
            ("*.toml", "project.tom", false),
            ("project.tom?", "project.toml", true),
            ("project.tom?", "project.tom", false),
            ("[p]roject.toml", "project.toml", true),
            // Ranges are not interpreted: `[a-z]` is the
            // literal bytes `a`, `-`, `z`, so `p` misses.
            ("[a-z]roject.toml", "project.toml", false),
            ("[q]roject.toml", "project.toml", false),
            // `[]` has no valid class (the `]` is the first char
            // after `[`), so both brackets match literally.
            ("[]", "[]", true),
            ("[", "[", true),
            ("*", "project.toml", true),
            ("", "", true),
            ("", "x", false),
            // Twenty stars against a non-match explored
            // hundreds of millions of recursive splits before
            // the bounded DP; it must simply answer.
            ("********************x", "project.toml", false),
            ("********************x", "x", true),
            ("********************x", "abcx", true),
        ] {
            assert_eq!(
                glob_matches_basename(pattern, name),
                expected,
                "{pattern:?} vs {name:?}"
            );
        }
    }

    #[test]
    fn staging_exclusions_win_over_an_existing_knowledge_negation() {
        // An operator negation for the knowledge subtree in the
        // pre-existing exclude file is meant for notes, but it
        // sits before the staging exclusions (installed last),
        // so it cannot re-include a staging file.
        let repo = temp("exclude-staging-last");
        let init = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["init", "--quiet", "--template="])
            .output()
            .unwrap();
        assert!(init.status.success(), "git init");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        std::fs::write(&path, "!.chaos/knowledge/**\n").unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        for (checked, ignored) in [
            (".chaos/knowledge/.staging-note.tmp", true),
            (".chaos/knowledge/guide.md", false),
            (".chaos/project.toml", true),
        ] {
            let result = std::process::Command::new("git")
                .current_dir(&repo)
                .args([
                    "-c",
                    "core.excludesFile=",
                    "check-ignore",
                    "--quiet",
                    "--",
                    checked,
                ])
                .output()
                .unwrap();
            assert_eq!(
                result.status.code(),
                Some(if ignored { 0 } else { 1 }),
                "{checked}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_tracked_local_exception_blocks_legacy_migration() {
        // A tracked `.gitignore` negation for the identity file
        // outranks `info/exclude`: migrating the broad legacy
        // block away would expose it, so migration is skipped
        // (broad rule preserved) until the exception goes.
        let repo = temp("exclude-tracked-migrate");
        let init = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["init", "--quiet", "--template="])
            .output()
            .unwrap();
        assert!(init.status.success(), "git init");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        let legacy = "*.log\n# Chaos Control project identity (local unless shared)\n.chaos/\n";
        std::fs::write(&path, legacy).unwrap();
        std::fs::write(repo.join(".gitignore"), "!.chaos/project.toml\n").unwrap();
        assert!(!exclude_from_git(&repo).unwrap(), "migration skipped");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        // Removing the tracked exception unblocks migration.
        std::fs::write(repo.join(".gitignore"), "# none\n").unwrap();
        assert!(exclude_from_git(&repo).unwrap(), "migration lands");
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(GIT_EXCLUDE_HEADER), "{text}");
        assert!(!text.lines().any(|l| l.trim() == ".chaos/"), "{text}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_tracked_local_exception_blocks_legacy_removal_in_scheme_upgrade() {
        // Same guard on the rollback-repair path: a legacy
        // block appended after the scheme is left in place
        // while a tracked negation excepts a local path.
        let repo = temp("exclude-tracked-upgrade");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let path = repo.join(".git/info/exclude");
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            write!(
                f,
                "# Chaos Control project identity (local unless shared)\n.chaos/\n"
            )
            .unwrap();
        }
        std::fs::write(repo.join(".gitignore"), "!.chaos/project.toml\n").unwrap();
        assert!(!exclude_from_git(&repo).unwrap(), "upgrade skipped");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.lines().any(|l| l.trim() == ".chaos/"),
            "legacy broad rule preserved: {text}"
        );
        std::fs::write(repo.join(".gitignore"), "# none\n").unwrap();
        assert!(exclude_from_git(&repo).unwrap(), "repair lands");
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.lines().any(|l| l.trim() == ".chaos/"), "{text}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn first_install_falls_back_to_the_broad_block_under_a_tracked_exception() {
        // With a tracked negation for identity and no broad
        // rule yet, installing the child-pattern scheme would
        // report success while leaving identity stageable (the
        // tracked rule outranks it). Instead the broad legacy
        // block goes in — identity stays hidden, notes hidden
        // with it — and migrates once the exception is removed.
        let repo = temp("exclude-first-tracked");
        let init = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["init", "--quiet", "--template="])
            .output()
            .unwrap();
        assert!(init.status.success(), "git init");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        std::fs::write(&path, "*.log\n").unwrap();
        std::fs::write(repo.join(".gitignore"), "!.chaos/project.toml\n").unwrap();
        assert!(exclude_from_git(&repo).unwrap(), "broad fallback installs");
        assert!(
            !exclude_from_git(&repo).unwrap(),
            "stable while exception holds"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(LEGACY_GIT_EXCLUDE_HEADER), "{text}");
        assert!(text.lines().any(|l| l.trim() == ".chaos/"), "{text}");
        assert!(!text.contains(GIT_EXCLUDE_HEADER), "{text}");
        for (checked, ignored) in [
            (".chaos/project.toml", true),
            (".chaos/knowledge/guide.md", true),
        ] {
            let result = std::process::Command::new("git")
                .current_dir(&repo)
                .args([
                    "-c",
                    "core.excludesFile=",
                    "check-ignore",
                    "--quiet",
                    "--",
                    checked,
                ])
                .output()
                .unwrap();
            assert_eq!(
                result.status.code(),
                Some(if ignored { 0 } else { 1 }),
                "{checked} under broad fallback"
            );
        }
        std::fs::write(repo.join(".gitignore"), "# none\n").unwrap();
        assert!(
            exclude_from_git(&repo).unwrap(),
            "migrates once exception goes"
        );
        assert!(
            !exclude_from_git(&repo).unwrap(),
            "idempotent after migration"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(GIT_EXCLUDE_HEADER), "{text}");
        assert!(!text.lines().any(|l| l.trim() == ".chaos/"), "{text}");
        let note = std::process::Command::new("git")
            .current_dir(&repo)
            .args([
                "-c",
                "core.excludesFile=",
                "check-ignore",
                "--quiet",
                "--",
                ".chaos/knowledge/guide.md",
            ])
            .output()
            .unwrap();
        assert_eq!(note.status.code(), Some(1), "notes visible again");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn tracked_exception_matching_respects_leading_slash_anchoring() {
        // `!/project.toml` in the root ignore file excepts the
        // root file only, never `.chaos/project.toml`: it must
        // not block migration. `!/.chaos/project.toml` does.
        let repo = temp("exclude-anchor-root");
        let init = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["init", "--quiet", "--template="])
            .output()
            .unwrap();
        assert!(init.status.success(), "git init");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        let legacy = "# Chaos Control project identity (local unless shared)\n.chaos/\n";
        std::fs::write(&path, legacy).unwrap();
        std::fs::write(repo.join(".gitignore"), "!/project.toml\n").unwrap();
        assert!(
            exclude_from_git(&repo).unwrap(),
            "root-anchored file is not identity"
        );
        let _ = std::fs::remove_dir_all(&repo);

        let repo = temp("exclude-anchor-identity");
        let init = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["init", "--quiet", "--template="])
            .output()
            .unwrap();
        assert!(init.status.success(), "git init");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        std::fs::write(&path, legacy).unwrap();
        std::fs::write(repo.join(".gitignore"), "!/.chaos/project.toml\n").unwrap();
        assert!(
            !exclude_from_git(&repo).unwrap(),
            "anchored identity exception blocks"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        // In `.chaos/.gitignore`, `!/project.toml` anchors at
        // `.chaos/` — that one *is* identity and also blocks.
        std::fs::write(repo.join(".gitignore"), "# none\n").unwrap();
        std::fs::create_dir_all(repo.join(".chaos")).unwrap();
        std::fs::write(repo.join(".chaos/.gitignore"), "!/project.toml\n").unwrap();
        assert!(
            !exclude_from_git(&repo).unwrap(),
            ".chaos-anchored exception blocks"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        std::fs::write(repo.join(".chaos/.gitignore"), "# none\n").unwrap();
        assert!(exclude_from_git(&repo).unwrap(), "migrates once clear");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_subfolder_projects_own_ignore_files_block_migration() {
        // The shared exclude file serves the subfolder project
        // too: negations in its own `.gitignore` (or its
        // `.chaos/.gitignore`) count, resolved relative to it.
        let repo = temp("exclude-subfolder-tracked");
        let init = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["init", "--quiet", "--template="])
            .output()
            .unwrap();
        assert!(init.status.success(), "git init");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let sub = repo.join("sub");
        std::fs::create_dir_all(sub.join(".chaos")).unwrap();
        let path = repo.join(".git/info/exclude");
        let legacy = "# Chaos Control project identity (local unless shared)\n.chaos/\n";
        std::fs::write(&path, legacy).unwrap();
        std::fs::write(sub.join(".gitignore"), "!.chaos/project.toml\n").unwrap();
        assert!(
            !exclude_from_git(&sub).unwrap(),
            "subfolder exception blocks"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        std::fs::write(sub.join(".gitignore"), "# none\n").unwrap();
        std::fs::write(sub.join(".chaos/.gitignore"), "!worktrees/**\n").unwrap();
        assert!(
            !exclude_from_git(&sub).unwrap(),
            "subfolder .chaos exception blocks"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        std::fs::write(sub.join(".chaos/.gitignore"), "# none\n").unwrap();
        assert!(exclude_from_git(&sub).unwrap(), "migrates once clear");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_sibling_worktrees_tracked_exception_blocks_migration() {
        // Linked worktrees share the rewritten exclude file:
        // an exception in a sibling checkout blocks migration
        // triggered from this one.
        let repo = temp("exclude-sibling");
        let sibling = temp("exclude-sibling-wt");
        let _ = std::fs::remove_dir_all(&sibling);
        let run = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&repo, &["init", "--quiet", "--template="]);
        std::fs::write(repo.join("seed.txt"), "seed\n").unwrap();
        run(&repo, &["add", "seed.txt"]);
        run(
            &repo,
            &[
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "--quiet",
                "-m",
                "seed",
            ],
        );
        run(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                sibling.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let path = repo.join(".git/info/exclude");
        let legacy = "# Chaos Control project identity (local unless shared)\n.chaos/\n";
        std::fs::write(&path, legacy).unwrap();
        std::fs::write(sibling.join(".gitignore"), "!.chaos/project.toml\n").unwrap();
        assert!(
            !exclude_from_git(&repo).unwrap(),
            "sibling exception blocks"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        std::fs::write(sibling.join(".gitignore"), "# none\n").unwrap();
        assert!(
            exclude_from_git(&repo).unwrap(),
            "migrates once sibling is clear"
        );
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&sibling);
    }

    #[test]
    fn a_comment_between_header_and_core_does_not_duplicate_staging_rules() {
        // The staging region is located relative to the core
        // block, so a comment after the header cannot disguise
        // the installed staging rules — no duplicate pair, no
        // rewrite on every open.
        let repo = temp("exclude-comment");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let path = repo.join(".git/info/exclude");
        let installed = std::fs::read_to_string(&path).unwrap();
        let with_comment = installed.replacen(".chaos/*\n", "# operator note\n.chaos/*\n", 1);
        std::fs::write(&path, &with_comment).unwrap();
        assert!(
            !exclude_from_git(&repo).unwrap(),
            "already canonical relative to the core block"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let staging_count = text
            .lines()
            .filter(|l| l.trim() == "**/.chaos/knowledge/.staging-*.tmp")
            .count();
        assert_eq!(staging_count, 1, "{text}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn generic_and_wildcard_negations_do_not_expose_local_state() {
        // `!project.toml` (generic basename negation) would
        // re-include `.chaos/project.toml`; `!.chaos/**` would
        // re-include everything. Installation re-excludes the
        // identity/worktree paths specifically — never with a
        // pattern that also matches the knowledge subtree.
        for (name, existing) in [
            ("exclude-generic-neg", "*.toml\n!project.toml\n"),
            ("exclude-wildcard-neg", "!.chaos/**\n"),
        ] {
            let repo = temp(name);
            std::fs::create_dir_all(repo.join(".git/info")).unwrap();
            let path = repo.join(".git/info/exclude");
            std::fs::write(&path, existing).unwrap();
            assert!(exclude_from_git(&repo).unwrap(), "{name}");
            assert!(!exclude_from_git(&repo).unwrap(), "{name} idempotent");
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(
                text.lines().any(|l| l.trim() == ".chaos/project.toml"),
                "{name}: identity re-excluded: {text}"
            );
            assert!(
                !text.lines().any(|l| l.trim() == ".chaos/**"),
                "{name}: no knowledge-matching exclusion generated: {text}"
            );
            assert!(
                text.contains("!.chaos/knowledge/**"),
                "{name}: knowledge stays excepted: {text}"
            );
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    #[test]
    fn rollback_repair_preserves_local_negation_protection() {
        // Scheme + appended legacy block + a later identity
        // negation: removing the legacy pair must not expose
        // `.chaos/project.toml` (the upgrade appends the same
        // re-exclusion installation/migration would).
        let repo = temp("exclude-rollback-neg");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        assert!(exclude_from_git(&repo).unwrap());
        let path = repo.join(".git/info/exclude");
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            write!(
                f,
                "# Chaos Control project identity (local unless shared)\n.chaos/\n!.chaos/project.toml\n"
            )
            .unwrap();
        }
        assert!(exclude_from_git(&repo).unwrap(), "repair lands");
        assert!(!exclude_from_git(&repo).unwrap(), "idempotent");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(LEGACY_GIT_EXCLUDE_HEADER), "{text}");
        let negation = text.rfind("!.chaos/project.toml").unwrap();
        assert!(
            text[negation..].contains("\n.chaos/project.toml"),
            "identity re-excluded after negation: {text}"
        );
        assert!(text.contains("!.chaos/knowledge/**"), "{text}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn worktrees_exclude_in_the_common_git_dir() {
        let main = temp("wt-main");
        std::fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        std::fs::write(main.join(".git/worktrees/feature/commondir"), "../..\n").unwrap();
        let wt = temp("wt-feature");
        std::fs::write(
            wt.join(".git"),
            format!(
                "gitdir: {}\n",
                main.join(".git/worktrees/feature").display()
            ),
        )
        .unwrap();
        assert!(exclude_from_git(&wt).unwrap());
        let text = std::fs::read_to_string(main.join(".git/info/exclude")).unwrap();
        assert!(text.contains(".chaos/"));
        assert!(!wt.join(".git/info").exists());
        for d in [main, wt] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}
