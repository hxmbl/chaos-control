//! Persistent project knowledge (STRM-674).
//!
//! One Markdown file per topic under `<project-root>/.chaos/knowledge/`,
//! plus a generated short `INDEX.md`. Notes are plain files in the
//! project folder: they survive an agent's context refresh or
//! compaction and a restart, and a human can read or edit them
//! directly, without Chaos Control running.
//!
//! Who may update: any member of the project's channels — agents
//! through the scoped `chat_knowledge` tool, the human by editing
//! the files. Membership is checked by the caller (the tool's
//! session scope); this module only sees a resolved project root.
//!
//! Peer editing: there is no overwrite gate. A tool write replaces
//! the whole file and a delete removes it, exactly like editing the
//! files directly; chat tool calls happen to run serially through
//! the core actor in one live process. Across clones and branches,
//! ordinary git history and merges are the record and the conflict
//! mechanism. Writes are atomic (temp file in the same directory,
//! then rename), so readers never see a half-written note.
//! `INDEX.md` regeneration is safe-or-skip and advisory: it is
//! attempted on each write/delete only when `git check-ignore`
//! verifies which notes are shareable. If that check fails, or
//! the verified write fails, the note itself has still landed,
//! the previous on-disk index is left untouched (none is
//! created), and the result reports `index_written: false`
//! with `index_error` saying why; the returned index text is
//! then the header alone, naming no notes. Snapshots never
//! write the index. The tool listing (not the on-disk index)
//! is authoritative.
//!
//! Containment: the tool never follows a symlinked `.chaos/` or
//! `knowledge/` directory, nor a symlinked note. The knowledge
//! directory must resolve to exactly `<project>/.chaos/knowledge`
//! under the canonical project root, and a note must resolve to a
//! plain file directly inside it; anything else is refused rather
//! than read, written, or deleted through the link. (A peer with
//! shell access can still remove a stray link by hand.) Reads go
//! through the opened handle, whose regular-file type and
//! device/inode identity are verified against the scan before
//! any bytes are read, and writes/deletes re-verify the
//! directory and the existing entry after building the index,
//! immediately before mutating — so a swap that lands while a
//! call is in flight is refused instead of followed through the
//! pathname. One residual window remains by design: a swap
//! landing in the final instant between that recheck and the
//! rename/unlink syscall itself cannot be excluded without
//! fd-relative syscalls, and a peer with direct filesystem
//! access can edit files between calls exactly as with any
//! peer file. Explicit reads also refuse bodies over
//! [`MAX_READ_BYTES`] rather than loading them whole. The
//! writer's `.staging-*.tmp` staging files (a namespace no
//! final `.md` note can match) are covered by the recommended
//! user-owned exclude rules the app shows when local state is
//! not git-excluded (see the app's `project.rs` module docs);
//! the product itself never writes ignore rules.
//!
//! Topics round-trip: the topic a listing returns always selects
//! the note it came from. Ordinarily that is the file's stem
//! (`guide.md` → `guide`), but when stems would collide —
//! `guide.md` beside `guide.MD`, or `guide.md` beside
//! `guide.md.md`, on a case-sensitive volume — the listing uses
//! the full file name as the topic instead, and asking for a
//! stem that now matches several files is an explicit
//! `ambiguous` error rather than a silent pick. A file whose
//! name is not valid UTF-8 is skipped entirely: it gets no lossy
//! topic that could alias a different file (a file literally
//! named with `�` is valid UTF-8 and stays addressable).
//!
//! One bad note does not block the rest: a hand-placed `.md` that
//! is unreadable, non-UTF-8, a directory, or a symlink is skipped
//! by listings and hints instead of failing them, and a regular
//! bad file can still be repaired (written over) or removed
//! (deleted) by topic through the tool — writes and deletes work
//! from a directory scan by name, not from reading every note.
//! Listings/hints only read a bounded prefix of each note to
//! find its title, never the whole body; full-body reads stay
//! in the explicit single-note read.
//!
//! Shared in git: notes live in the repository at
//! `.chaos/knowledge/` and travel with it. The rest of `.chaos/`
//! (project identity, worktrees) stays local; the knowledge folder
//! is excepted from that local exclusion (see `ARCHITECTURE.md`).
//!
//! Recommended format (not enforced beyond one `.md` file per
//! topic): a filename that says the topic — a slug is handy,
//! e.g. `strm-612-permissions.md` — then `# Title`, followed by
//! Context / Facts / Decisions / Sources as needed.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The generated index file inside the knowledge directory.
pub const INDEX_FILE: &str = "INDEX.md";
/// How much of the generated index `chat_context` carries.
pub const INDEX_PREVIEW_CHARS: usize = 4_000;
/// The largest note a tool write accepts, in characters.
pub const MAX_BODY_CHARS: usize = 32_000;
/// The largest note an explicit read loads, in bytes: generous
/// headroom over anything a tool write can produce, while a
/// hand-placed oversized file is refused instead of being loaded
/// whole on the core actor (it can be opened as a file directly).
const MAX_READ_BYTES: u64 = 1_048_576;
const MAX_TOPIC_CHARS: usize = 64;

/// Where a project's notes live, relative to its root folder,
/// as shown to agents.
pub const KNOWLEDGE_DIR_LABEL: &str = ".chaos/knowledge";
const GIT_LOCATION_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteMeta {
    /// The round-tripping identifier (see the module docs): the
    /// stem normally, the full file name when stems collide.
    pub topic: String,
    pub title: String,
    /// The actual file name in the knowledge directory, so a
    /// reader never has to guess whether `topic` already carries
    /// its `.md` suffix.
    pub file_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    /// The round-tripping identifier, as in [`NoteMeta::topic`].
    pub topic: String,
    pub title: String,
    pub body: String,
    /// The actual file name, as in [`NoteMeta::file_name`].
    pub file_name: String,
}

impl Note {
    pub fn meta(&self) -> NoteMeta {
        NoteMeta {
            topic: self.topic.clone(),
            title: self.title.clone(),
            file_name: self.file_name.clone(),
        }
    }
}

/// What a directory snapshot offers a reader: every topic and the
/// generated index text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub notes: Vec<NoteMeta>,
    pub index: String,
}

/// The result of a successful write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    pub note: Note,
    pub created: bool,
    pub index: String,
    /// Whether the advisory `INDEX.md` regeneration also landed.
    /// `false` means the note is written and readable through the
    /// tool, but the on-disk index is stale until the next write.
    pub index_written: bool,
    /// Why the on-disk index was not updated, when it was not:
    /// shareability could not be verified (git check failed, so
    /// the previous index was left untouched and none created),
    /// or the verified index could not be written. `None` when
    /// `index_written` is `true`.
    pub index_error: Option<String>,
}

/// The result of a successful delete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deleted {
    pub topic: String,
    pub index: String,
    /// Whether the advisory `INDEX.md` regeneration also landed
    /// (see [`Written::index_written`]).
    pub index_written: bool,
    /// Why the on-disk index was not updated, when it was not
    /// (see [`Written::index_error`]).
    pub index_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KnowledgeError {
    /// The message is the explanation, built where the rule broke.
    InvalidTopic(String),
    ReservedTopic,
    NotFound(String),
    /// The topic matches several notes (e.g. `guide` when both
    /// `guide.md` and `guide.MD` are filed): never silently pick
    /// one — the caller chose a note, so the tool must not
    /// read, overwrite, or delete a different one.
    AmbiguousTopic(String),
    EmptyBody,
    TooLarge {
        chars: usize,
    },
    /// A path would escape the knowledge directory, or a symlink
    /// was refused instead of followed.
    UnsafePath(String),
    Io(String),
}

impl fmt::Display for KnowledgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KnowledgeError::InvalidTopic(reason) => write!(f, "{reason}"),
            KnowledgeError::ReservedTopic => write!(
                f,
                "invalid topic \"index\": INDEX.md is generated; pick another topic"
            ),
            KnowledgeError::NotFound(topic) => write!(
                f,
                "not_found: no knowledge note \"{topic}\" (chat_knowledge with no topic lists them)"
            ),
            KnowledgeError::AmbiguousTopic(reason) => {
                write!(f, "ambiguous topic: {reason}")
            }
            KnowledgeError::EmptyBody => write!(f, "body is required"),
            KnowledgeError::TooLarge { chars } => write!(
                f,
                "note too large: {chars} characters (max {MAX_BODY_CHARS})"
            ),
            KnowledgeError::UnsafePath(reason) => write!(f, "unsafe knowledge path: {reason}"),
            KnowledgeError::Io(message) => write!(f, "knowledge store error: {message}"),
        }
    }
}

impl std::error::Error for KnowledgeError {}

pub type Result<T> = std::result::Result<T, KnowledgeError>;

fn io(context: &str, e: std::io::Error) -> KnowledgeError {
    KnowledgeError::Io(format!("{context}: {e}"))
}

fn refuse_symlink(path: &Path) -> KnowledgeError {
    KnowledgeError::UnsafePath(format!(
        "refusing to follow symbolic link at {} (remove the link to use the tool here)",
        path.display()
    ))
}

/// The knowledge directory for a project root.
pub fn dir(root: &Path) -> PathBuf {
    root.join(".chaos").join("knowledge")
}

/// Truncate `text` to `max` characters, marking the cut with "…".
pub fn clipped(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max).collect::<String>() + "…"
    }
}

/// The first `#` heading in `body`, or the topic itself.
fn title_of(body: &str, topic: &str) -> String {
    for line in body.lines() {
        if let Some(title) = line.strip_prefix("# ") {
            let title = title.trim();
            if !title.is_empty() {
                return title.to_string();
            }
        }
    }
    topic.to_string()
}

/// Strip one trailing `.md` (case-insensitive), if present.
fn strip_md_suffix(s: &str) -> Option<&str> {
    let tail = s.get(s.len().saturating_sub(3)..)?;
    if tail.eq_ignore_ascii_case(".md") {
        s.get(..s.len() - 3)
    } else {
        None
    }
}

fn validate_stem(stem: &str, max_chars: usize, topic: &str) -> Result<()> {
    let invalid = || {
        KnowledgeError::InvalidTopic(format!(
            "invalid topic \"{topic}\": use a single file name of at most {MAX_TOPIC_CHARS} \
             characters, with no '/', '\\\\', ':' or '..'"
        ))
    };
    // Windows device names and `C:` drive prefixes are refused
    // wherever the note may end up: a stem is one portable file
    // name, so ':' and the other Windows-forbidden characters are
    // invalid outright, and a device stem (`CON`, `con.md`, ...)
    // never names a note.
    let device_base = stem.split('.').next().unwrap_or(stem).to_ascii_lowercase();
    let is_device = matches!(device_base.as_str(), "con" | "prn" | "aux" | "nul")
        || (matches!(
            device_base.chars().take(3).collect::<String>().as_str(),
            "com" | "lpt"
        ) && {
            let mut rest = device_base.chars().skip(3);
            matches!(rest.next(), Some('1'..='9' | '¹' | '²' | '³')) && rest.next().is_none()
        });
    if stem.is_empty()
        || stem.chars().count() > max_chars
        || stem == "."
        || stem == ".."
        || stem.ends_with('.')
        || stem.ends_with(' ')
        || stem.contains('/')
        || stem.contains('\\')
        || stem.contains(':')
        || stem.contains(['<', '>', '"', '|', '?', '*'])
        || stem.chars().any(|c| c.is_control())
        || is_device
    {
        return Err(invalid());
    }
    Ok(())
}

/// The stems a topic may mean, most-preferred first.
///
/// Writing always appends `.md` to the stem, so a topic could
/// itself end in `.md` (`guide.md`, filed as `guide.md.md`; its
/// listing topic is `guide.md`). These candidates are the
/// validation set and the new-note preference: a brand new note
/// uses the first candidate (the `.md`-stripped stem), so
/// ordinary topics — with or without a typed `.md` — keep their
/// historical file. Resolution of an existing note is a separate
/// staged match (see [`resolve_index`]): the raw topic as a full
/// file name / stem wins over the stripped reading, so a topic a
/// listing returned always selects the note it came from, even
/// when `guide.md` and `guide.md.md` coexist.
fn topic_candidates(topic: &str) -> Result<Vec<String>> {
    let trimmed = topic.trim();
    let mut candidates: Vec<String> = Vec::new();
    if let Some(stripped) = strip_md_suffix(trimmed) {
        candidates.push(stripped.to_string());
    }
    if !candidates.iter().any(|c| c == trimmed) {
        candidates.push(trimmed.to_string());
    }
    if candidates[0].eq_ignore_ascii_case("index") {
        return Err(KnowledgeError::ReservedTopic);
    }
    for (i, stem) in candidates.iter().enumerate() {
        // The preferred stem is the eventual topic for a new note
        // and keeps the historical limit; the raw fallback may run
        // 3 chars over (the `.md` it carries), since it is only
        // ever a stem when such a file already exists on disk.
        let max = if i == 0 {
            MAX_TOPIC_CHARS
        } else {
            MAX_TOPIC_CHARS + 3
        };
        validate_stem(stem, max, topic)?;
    }
    Ok(candidates)
}

fn stem_from_file_name(file_name: &str) -> Option<String> {
    let stem = strip_md_suffix(file_name)?;
    (!stem.is_empty()).then(|| stem.to_string())
}

/// One `.md`-named entry found by scanning the directory by name.
/// Scanning never reads file contents, so a bad entry cannot
/// block discovery of the others.
#[derive(Clone, Debug)]
struct Scanned {
    stem: String,
    file_name: String,
    path: PathBuf,
    is_symlink: bool,
    is_file: bool,
    /// Filesystem identity captured at scan time (Unix), so a
    /// later open/mutation can refuse if the directory entry was
    /// swapped for a different file under the same name.
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn scan_dir(dir: &Path) -> Result<Vec<Scanned>> {
    let entries = fs::read_dir(dir).map_err(|e| io(&format!("reading {}", dir.display()), e))?;
    let mut out = Vec::new();
    for entry in entries {
        // A single entry that fails mid-scan is skipped, not fatal.
        let Ok(entry) = entry else { continue };
        let Some(file_name) = entry.file_name().to_str().map(|s| s.to_owned()) else {
            // Non-UTF-8 filenames can't be represented as a
            // reversible topic string; skip them rather than
            // mapping to a lossy `�` name that could collide.
            continue;
        };
        let Some(stem) = stem_from_file_name(&file_name) else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        out.push(Scanned {
            stem,
            file_name,
            path,
            is_symlink: meta.file_type().is_symlink(),
            is_file: meta.is_file(),
            #[cfg(unix)]
            dev: {
                use std::os::unix::fs::MetadataExt;
                meta.dev()
            },
            #[cfg(unix)]
            ino: {
                use std::os::unix::fs::MetadataExt;
                meta.ino()
            },
        });
    }
    out.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    Ok(out)
}

fn same_stem(a: &str, b: &str) -> bool {
    a == b || a.eq_ignore_ascii_case(b)
}

/// The listing topic for every scanned entry (parallel to
/// `scanned`): normally the stem, but the full file name when the
/// stem would not round-trip — several files share a stem
/// case-insensitively (`guide.md` beside `guide.MD`), or a stem
/// equals another file's name (`guide.md.md`'s stem `guide.md`
/// beside the file `guide.md` itself). Promoting the colliding
/// entries to their file names keeps every listed topic unique
/// and resolvable to its own note by [`resolve_index`].
fn listed_topics(scanned: &[Scanned]) -> Vec<String> {
    let mut ids: Vec<String> = scanned.iter().map(|s| s.stem.clone()).collect();
    loop {
        // Indexed lookups built once per pass: case-folded stem
        // counts, current id counts, and the lowercased file
        // names — no pairwise comparisons.
        let mut stem_counts: HashMap<String, usize> = HashMap::new();
        let mut id_counts: HashMap<String, usize> = HashMap::new();
        let mut file_names_lower: HashSet<String> = HashSet::new();
        for (entry, id) in scanned.iter().zip(ids.iter()) {
            *stem_counts
                .entry(entry.stem.to_ascii_lowercase())
                .or_insert(0) += 1;
            *id_counts.entry(id.clone()).or_insert(0) += 1;
            file_names_lower.insert(entry.file_name.to_ascii_lowercase());
        }
        let mut changed = false;
        for i in 0..scanned.len() {
            if ids[i] == scanned[i].file_name {
                continue;
            }
            // Promote this entry to its full file name when its
            // stem identity would not select it uniquely: another
            // file shares the stem (case-insensitively), another
            // file's stem-id is the same string, this stem is
            // itself another file's name (the `guide.md` stem of
            // `guide.md.md` beside the file `guide.md`), or the
            // stem as a topic is reserved (`index.md` for the
            // file `index.md.md`, whose usable topic is its name).
            let collides = stem_counts
                .get(&scanned[i].stem.to_ascii_lowercase())
                .is_some_and(|&n| n > 1)
                || id_counts.get(&ids[i]).is_some_and(|&n| n > 1)
                || file_names_lower.contains(&ids[i].to_ascii_lowercase())
                || strip_md_suffix(&ids[i]).is_some_and(|s| s.eq_ignore_ascii_case("index"))
                // The stem as a request fails validation (its
                // stripped form ends in a space, it is `.md`,
                // a device name, ...): the full file name is
                // the identifier that can be asked for, when
                // it validates.
                || topic_candidates(&ids[i]).is_err()
                // A stem itself ending in `.md` (`guide.md` from
                // `guide.md.md`): advertise the stable full file
                // name — the identifier destructive resolution
                // accepts — provided the file name validates.
                // (When it does not, e.g. overlong stems, the
                // short stem stays listed for read/write and
                // delete by exact file name still works.)
                || (strip_md_suffix(&ids[i]).is_some()
                    && topic_candidates(&scanned[i].file_name).is_ok());
            if collides {
                ids[i] = scanned[i].file_name.clone();
                changed = true;
            }
        }
        if !changed {
            return ids;
        }
    }
}

/// Whether a scanned entry is advertised in listings (and
/// counted as available by hints): a regular, non-symlink,
/// non-index file whose emitted identity could be asked for
/// as-is — no leading/trailing space requests would trim to a
/// different note, and the identity passes the same request
/// validation a caller gets. Files failing this remain ordinary
/// files a peer can open directly; they are simply not topics.
/// Whether `name` is a single safe file name (no separators,
/// drives, controls, or dot segments) — the validated form an
/// exact-file-name delete accepts without request-length limits.
fn is_single_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.ends_with('.')
        && !name.ends_with(' ')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(':')
        && !name.chars().any(|c| c.is_control())
}

fn listed_eligible(entry: &Scanned, identity: &str) -> bool {
    entry.is_file
        && !entry.is_symlink
        && !entry.stem.eq_ignore_ascii_case("index")
        && identity.trim() == identity
        && topic_candidates(identity).is_ok()
}

fn ambiguous_error(topic: &str, scanned: &[Scanned], picks: &[usize]) -> KnowledgeError {
    let names: Vec<&str> = picks
        .iter()
        .map(|&i| scanned[i].file_name.as_str())
        .collect();
    KnowledgeError::AmbiguousTopic(format!(
        "\"{topic}\" matches more than one note ({}); use a full file name from the listing",
        names.join(", ")
    ))
}

/// What one resolution stage's picks mean: none (fall through),
/// one (that entry), or several (an explicit ambiguous error —
/// never silently read, overwrite, or delete a different note
/// than the caller named).
fn pick_stage(topic: &str, scanned: &[Scanned], picks: Vec<usize>) -> Result<Option<usize>> {
    match picks.len() {
        0 => Ok(None),
        1 => Ok(Some(picks[0])),
        _ => Err(ambiguous_error(topic, scanned, &picks)),
    }
}

/// The entry a delete names, by *stable* filename identity.
///
/// Destructive resolution deliberately differs from read/write:
/// a `.md`-suffixed request must match an exact file name, and
/// stem/list aliases are not accepted for it. A listed topic
/// can change when a neighbour is deleted (promotions demote),
/// so a repeated delete of the same string would otherwise
/// drift onto the next note; a full file name cannot drift —
/// when it is gone, the delete fails closed. Unsuffixed stems
/// keep exact stem matching, which is stable (a file's stem
/// never changes); case-insensitive stem aliases are refused
/// for the same retry-drift reason.
fn resolve_delete_index(scanned: &[Scanned], topic: &str) -> Result<Option<usize>> {
    let trimmed = topic.trim();
    let exact_file = picks_of(scanned, &|s: &Scanned| s.file_name == trimmed);
    if let Some(index) = pick_stage(trimmed, scanned, exact_file)? {
        return Ok(Some(index));
    }
    if strip_md_suffix(trimmed).is_some() {
        return Ok(None);
    }
    // Exact stem only — no case-insensitive stem stage: with
    // `Alpha.md` and `alpha.md` both filed, a retry of
    // `delete("Alpha")` after it lands must not drift onto the
    // surviving case variant. (Case-insensitive *reads* keep
    // working; destructive callers use the exact listed stem or
    // the full file name, and the alias fallback in `delete`
    // names the stable form.)
    let exact_stem = picks_of(scanned, &|s: &Scanned| s.stem == trimmed);
    pick_stage(trimmed, scanned, exact_stem)
}

fn picks_of(scanned: &[Scanned], pred: &dyn Fn(&Scanned) -> bool) -> Vec<usize> {
    scanned
        .iter()
        .enumerate()
        .filter(|(_, s)| pred(s))
        .map(|(i, _)| i)
        .collect()
}

/// The entry a topic names, by staged filesystem identity.
///
/// An exact listed-topic match wins first. Exact readings then
/// come before case-insensitive ones, and the raw topic before
/// its `.md`-stripped reading, so a listed topic always selects
/// its own note: `guide.md` is the file `guide.md` when that
/// file exists (exact file name), the stem of `guide.md.md`
/// when it doesn't (exact stem), and the stripped stem only
/// when neither matches — while a bare `guide` matching both
/// `guide.md` and `guide.MD` stems is an ambiguous error, not
/// a pick. The exact-stem stages additionally fail closed: a
/// `.md`-suffixed request whose stem match is listed under a
/// different topic is refused as ambiguous, so a repeated
/// request cannot drift onto a different note after its first
/// target was deleted (e.g. `guide.md` must not silently become
/// the stem of `guide.md.md`). Case-insensitive stages exist
/// for case-insensitive volumes (`alpha` finds the filed
/// `Alpha.md`) and likewise refuse to choose among several
/// case-only variants. Returns the index into `scanned`.
fn resolve_index(scanned: &[Scanned], topic: &str) -> Result<Option<usize>> {
    resolve_index_inner(scanned, topic, true)
}

/// Mutation resolution: same as [`resolve_index`] for exact
/// matches, but refuses case-insensitive fallback for a request
/// that names an exact file/stem form. This prevents a retried
/// overwrite/delete-alias path from drifting onto a different
/// case-variant note after the originally named note was removed.
fn resolve_index_for_mutation(scanned: &[Scanned], topic: &str) -> Result<Option<usize>> {
    resolve_index_inner(scanned, topic, false)
}

fn resolve_index_inner(
    scanned: &[Scanned],
    topic: &str,
    allow_case_insensitive: bool,
) -> Result<Option<usize>> {
    let trimmed = topic.trim();
    let identities = listed_topics(scanned);
    if let Some(position) = identities.iter().position(|id| id == trimmed) {
        return Ok(Some(position));
    }
    let stripped = strip_md_suffix(trimmed);
    let picks = |pred: &dyn Fn(&Scanned) -> bool| -> Vec<usize> {
        scanned
            .iter()
            .enumerate()
            .filter(|(_, s)| pred(s))
            .map(|(i, _)| i)
            .collect()
    };
    let stages: Vec<(usize, Vec<usize>)> = vec![
        (0, picks(&|s: &Scanned| s.file_name == trimmed)),
        (1, picks(&|s: &Scanned| s.stem == trimmed)),
        (
            2,
            match stripped {
                Some(stem) => picks(&|s: &Scanned| s.stem == stem),
                None => Vec::new(),
            },
        ),
        (3, picks(&|s: &Scanned| same_stem(&s.file_name, trimmed))),
        (4, picks(&|s: &Scanned| same_stem(&s.stem, trimmed))),
        (
            5,
            match stripped {
                Some(stem) => picks(&|s: &Scanned| same_stem(&s.stem, stem)),
                None => Vec::new(),
            },
        ),
    ];
    for (stage_no, stage) in stages.into_iter() {
        if !allow_case_insensitive && stage_no >= 3 {
            // For mutations, only allow case-insensitive fallback
            // for plain stem requests (e.g. "alpha" -> "Alpha.md").
            // A request that names an explicit .md filename/stem
            // form must not drift to a different case-variant note
            // after the original target is gone.
            if stripped.is_some() {
                break;
            }
        }
        if let Some(index) = pick_stage(trimmed, scanned, stage)? {
            // Fail closed on the exact-stem stages (1 and 2): a
            // `.md`-suffixed request that only matches by stem,
            // under a different listed topic, may be a retry
            // whose original target is gone — refuse it and
            // name the listed topic instead of drifting onto
            // another note.
            if matches!(stage_no, 1 | 2) && stripped.is_some() && identities[index] != trimmed {
                return Err(KnowledgeError::AmbiguousTopic(format!(
                    "\"{trimmed}\" matches no note under that name now (listed as \"{}\"); use the listed topic",
                    identities[index]
                )));
            }
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// Open a note file without blocking on special files: on Unix
/// the open itself is nonblocking, so a FIFO swapped in after
/// the scan cannot hang the actor — `verify_opened` then rejects
/// it by type/identity before any byte is read. (Regular files
/// are unaffected by O_NONBLOCK.)
fn open_note_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK: Linux 0o4000, macOS/*BSD 0x0004.
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(target_os = "linux"))]
        const O_NONBLOCK: i32 = 0x0004;
        options.custom_flags(O_NONBLOCK);
    }
    options.open(path)
}

/// Whether an opened file is still the entry the scan captured:
/// a regular file with the scanned device/inode identity (Unix).
/// Reads go through the opened handle only after this passes, so
/// an entry swapped between verification and open is refused
/// instead of read through the pathname.
fn verify_opened(entry: &Scanned, file: &fs::File) -> Result<()> {
    let meta = file
        .metadata()
        .map_err(|e| io(&format!("inspecting {}", entry.path.display()), e))?;
    if !meta.is_file() {
        return Err(KnowledgeError::UnsafePath(format!(
            "note {} is not a regular file",
            entry.path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != entry.dev || meta.ino() != entry.ino {
            return Err(KnowledgeError::UnsafePath(format!(
                "note {} changed while it was being accessed; try again",
                entry.path.display()
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = entry;
    Ok(())
}

/// Whether the entry at `entry.path` is still the file the scan
/// captured (same kind, and on Unix the same device/inode):
/// re-checked immediately before a write/delete mutation, after
/// the index build, for a swap during that interval.
fn verify_entry_unchanged(entry: &Scanned) -> Result<()> {
    let meta = fs::symlink_metadata(&entry.path)
        .map_err(|e| io(&format!("inspecting {}", entry.path.display()), e))?;
    if meta.file_type().is_symlink() != entry.is_symlink || meta.is_file() != entry.is_file {
        return Err(KnowledgeError::UnsafePath(format!(
            "note {} changed while it was being accessed; try again",
            entry.path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != entry.dev || meta.ino() != entry.ino {
            return Err(KnowledgeError::UnsafePath(format!(
                "note {} changed while it was being accessed; try again",
                entry.path.display()
            )));
        }
    }
    Ok(())
}

/// Re-verify a scanned note relative to the verified directory
/// handle before mutating it. This ensures the name still refers
/// to the same regular file object inside that directory copy.
fn verify_scanned_entry_in_dir(
    dir_handle: &std::fs::File,
    dir: &Path,
    entry: &Scanned,
) -> Result<()> {
    let path = dir.join(&entry.file_name);
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let c = std::ffi::CString::new(entry.file_name.as_str())
            .map_err(|_| KnowledgeError::UnsafePath(format!("{} contains NUL", path.display())))?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dir_handle.as_raw_fd(),
                c.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io(
                &format!("inspecting {}", path.display()),
                std::io::Error::last_os_error(),
            ));
        }
        let mode = st.st_mode & libc::S_IFMT;
        if mode == libc::S_IFLNK || mode != libc::S_IFREG {
            return Err(KnowledgeError::UnsafePath(format!(
                "note {} changed while it was being accessed; try again",
                path.display()
            )));
        }
        #[allow(clippy::unnecessary_cast)] // dev_t is i32/u32 on macOS, u64 on Linux
        let dev = st.st_dev as u64;
        #[allow(clippy::unnecessary_cast)] // ino_t width varies by platform
        let ino = st.st_ino as u64;
        if dev != entry.dev || ino != entry.ino {
            return Err(KnowledgeError::UnsafePath(format!(
                "note {} changed while it was being accessed; try again",
                path.display()
            )));
        }
        let _ = dir_handle;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| io(&format!("inspecting {}", path.display()), e))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(KnowledgeError::UnsafePath(format!(
                "note {} changed while it was being accessed; try again",
                path.display()
            )));
        }
        let _ = (dir_handle, entry);
        Ok(())
    }
}

/// `path` exists as a plain (non-symlink) directory?
fn plain_dir_state(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(refuse_symlink(path)),
        Ok(meta) if !meta.is_dir() => Err(KnowledgeError::UnsafePath(format!(
            "{} is not a directory",
            path.display()
        ))),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io(&format!("inspecting {}", path.display()), e)),
    }
}

/// The resolved knowledge directory must be exactly
/// `<canonical root>/.chaos/knowledge`: no symlinked component we
/// own, and no redirect anywhere else.
fn verify_knowledge_dir(dir: &Path) -> Result<()> {
    let resolved =
        fs::canonicalize(dir).map_err(|e| io(&format!("resolving {}", dir.display()), e))?;
    if resolved != dir {
        return Err(KnowledgeError::UnsafePath(format!(
            "knowledge directory {} resolves outside the project folder ({})",
            dir.display(),
            resolved.display()
        )));
    }
    Ok(())
}

/// The existing knowledge directory, verified, or `None` when the
/// project has none yet. A symlinked `.chaos/` or `knowledge/`
/// refuses rather than being followed.
fn existing_dir(root: &Path) -> Result<Option<PathBuf>> {
    let canon_root = match fs::canonicalize(root) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io(&format!("resolving {}", root.display()), e)),
    };
    let chaos = canon_root.join(".chaos");
    if !plain_dir_state(&chaos)? {
        return Ok(None);
    }
    let kdir = chaos.join("knowledge");
    if !plain_dir_state(&kdir)? {
        return Ok(None);
    }
    verify_knowledge_dir(&kdir)?;
    Ok(Some(kdir))
}

/// Like [`existing_dir`], creating the directory (and the project
/// folder itself, if missing) when needed, still refusing any
/// symlinked component.
fn ensure_dir(root: &Path) -> Result<PathBuf> {
    fs::create_dir_all(root).map_err(|e| io(&format!("creating {}", root.display()), e))?;
    let canon_root =
        fs::canonicalize(root).map_err(|e| io(&format!("resolving {}", root.display()), e))?;
    let chaos = canon_root.join(".chaos");
    if !plain_dir_state(&chaos)? {
        fs::create_dir_all(&chaos).map_err(|e| io(&format!("creating {}", chaos.display()), e))?;
        plain_dir_state(&chaos)?;
    }
    let kdir = chaos.join("knowledge");
    if !plain_dir_state(&kdir)? {
        fs::create_dir_all(&kdir).map_err(|e| io(&format!("creating {}", kdir.display()), e))?;
        plain_dir_state(&kdir)?;
    }
    verify_knowledge_dir(&kdir)?;
    Ok(kdir)
}

/// The on-disk path of a scanned entry, verified to resolve to a
/// plain file directly inside the verified knowledge directory.
/// Returns the resolved (canonicalized) path so callers operate on
/// the path that was actually checked, not a pathname that could be
/// swapped after verification.
fn verified_note_path(dir: &Path, entry: &Scanned) -> Result<PathBuf> {
    if entry.is_symlink {
        return Err(refuse_symlink(&entry.path));
    }
    let resolved = fs::canonicalize(&entry.path)
        .map_err(|e| io(&format!("resolving {}", entry.path.display()), e))?;
    let expected = dir.join(entry.path.file_name().unwrap_or_default());
    if resolved != expected {
        return Err(KnowledgeError::UnsafePath(format!(
            "note {} resolves outside the knowledge directory ({})",
            entry.path.display(),
            resolved.display()
        )));
    }
    // Re-check the resolved target is not a symlink/dir at the moment
    // we hand it back (best-effort TOCTOU tightening) and that it is
    // the same filesystem object we scanned.
    let meta = fs::symlink_metadata(&resolved)
        .map_err(|e| io(&format!("inspecting {}", resolved.display()), e))?;
    if meta.file_type().is_symlink() {
        return Err(refuse_symlink(&resolved));
    }
    if !meta.is_file() {
        return Err(KnowledgeError::Io(format!(
            "{} is not a regular file",
            resolved.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != entry.dev || meta.ino() != entry.ino {
            return Err(KnowledgeError::UnsafePath(format!(
                "note {} changed during verification",
                entry.path.display()
            )));
        }
    }
    Ok(resolved)
}

fn note_from(topic: String, file_name: String, body: String) -> Note {
    // The title fallback is the stem (never the promoted full
    // file name, and never topic text beyond the file's own stem).
    let stem = strip_md_suffix(&file_name).unwrap_or(&file_name);
    Note {
        title: title_of(&body, stem),
        topic,
        file_name,
        body,
    }
}

/// Decode a bounded prefix: valid UTF-8 as-is, clipped at
/// `valid_up_to()` only when the cut split a codepoint at the
/// limit, and `None` for genuinely malformed UTF-8 anywhere in
/// the prefix (validated once — no trimming-until-valid loop).
fn decode_prefix(bytes: &[u8], truncated: bool) -> Option<String> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s.to_string()),
        // Clip only an incomplete codepoint at a truncation
        // boundary; the same bytes at EOF are malformed input.
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()])
                .ok()
                .map(|s| s.to_string())
        }
        Err(_) => None,
    }
}

/// The title a listing would show for `body`: bounded-prefix
/// extraction, so generated indexes and listings always agree
/// (an explicit read still returns the full body and its title).
fn bounded_title(body: &str, stem: &str) -> String {
    let limit = body.len().min(META_READ_BYTES);
    match decode_prefix(&body.as_bytes()[..limit], body.len() > limit) {
        Some(prefix) => title_of(&prefix, stem),
        None => stem.to_string(),
    }
}

/// Read at most `max_bytes` of a note for metadata extraction
/// (title), from the handle whose identity was just verified
/// against the scan. Bounded so a large hand-placed note does
/// not make every `chat_context` / hint read it whole on the
/// core actor. Malformed UTF-8 inside the prefix is unreadable
/// (the note is skipped by listings, same as before).
fn read_prefix(entry: &Scanned, path: &Path, max_bytes: usize) -> std::io::Result<String> {
    let mut file = open_note_file(path)?;
    verify_opened(entry, &file)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let mut buf = vec![0u8; max_bytes];
    let mut read = 0usize;
    while read < max_bytes {
        let n = file.read(&mut buf[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    buf.truncate(read);
    // Truncated only if more bytes follow the filled buffer; a
    // buffer that merely filled exactly at EOF is not a cut.
    let truncated = if read == max_bytes {
        let mut probe = [0u8; 1];
        file.read(&mut probe)? > 0
    } else {
        false
    };
    decode_prefix(&buf, truncated)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "not utf-8"))
}

const META_READ_BYTES: usize = 8 * 1024;

/// Read one note by topic. Topic resolution is by directory scan
/// (see [`topic_candidates`] for validation and [`resolve_index`]
/// for the staged match), so a trailing `.md`, a `.md`-ending
/// topic, and case variants all find the note that is actually
/// filed. A symlinked note is refused, never followed.
pub fn read(root: &Path, topic: &str) -> Result<Note> {
    let candidates = topic_candidates(topic)?;
    let Some(dir) = existing_dir(root)? else {
        return Err(KnowledgeError::NotFound(candidates[0].clone()));
    };
    let scanned = scan_dir(&dir)?;
    let Some(index) = resolve_index(&scanned, topic)? else {
        return Err(KnowledgeError::NotFound(candidates[0].clone()));
    };
    let entry = &scanned[index];
    let identity = listed_topics(&scanned)[index].clone();
    let path = verified_note_path(&dir, entry)?;
    if !entry.is_file {
        return Err(KnowledgeError::Io(format!(
            "reading {}: not a regular file",
            path.display()
        )));
    }
    // Read from the opened handle (identity-checked), with a
    // body-size bound: a hand-placed oversized note must not be
    // loaded whole onto the core actor. Tool-written notes are
    // at most MAX_BODY_CHARS, far below this bound; anything
    // larger can be opened as a file directly.
    let file = match open_note_file(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(KnowledgeError::NotFound(identity));
        }
        Err(e) => return Err(io(&format!("reading {}", path.display()), e)),
    };
    verify_opened(entry, &file)?;
    let len = file
        .metadata()
        .map_err(|e| io(&format!("reading {}", path.display()), e))?
        .len();
    if len > MAX_READ_BYTES {
        return Err(KnowledgeError::Io(format!(
            "reading {}: note is {len} bytes (max {MAX_READ_BYTES}); open the file directly to read it",
            path.display()
        )));
    }
    let mut bytes = Vec::with_capacity(len.min(MAX_READ_BYTES) as usize);
    // Bound the read itself, not just the pre-check: the file
    // may grow after the metadata check above.
    match file.take(MAX_READ_BYTES + 1).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() as u64 > MAX_READ_BYTES => Err(KnowledgeError::Io(format!(
            "reading {}: note is over {MAX_READ_BYTES} bytes; open the file directly to read it",
            path.display()
        ))),
        Ok(_) => match String::from_utf8(bytes) {
            Ok(body) => Ok(note_from(identity, entry.file_name.clone(), body)),
            Err(e) => Err(io(
                &format!("reading {}", path.display()),
                std::io::Error::new(std::io::ErrorKind::InvalidData, e),
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(KnowledgeError::NotFound(identity))
        }
        Err(e) => Err(io(&format!("reading {}", path.display()), e)),
    }
}

/// Every readable note in a verified directory, sorted by topic.
/// Unreadable, non-UTF-8, symlinked, and non-file entries are
/// skipped: one hand-placed bad note must not hide (or, through
/// the index build, block) the rest.
fn list_in_dir(dir: &Path) -> Result<Vec<NoteMeta>> {
    let scanned = scan_dir(dir)?;
    let identities = listed_topics(&scanned);
    let mut notes = Vec::new();
    for (index, entry) in scanned.iter().enumerate() {
        // Not advertised as a tool topic when the emitted
        // identifier could not be asked for as-is (leading
        // space — requests trim it to a different note — or a
        // form request validation rejects, like device names):
        // passing a listed topic back must select this note,
        // never a different one, and must not be refused.
        if !listed_eligible(entry, &identities[index]) {
            continue;
        }
        let Ok(path) = verified_note_path(dir, entry) else {
            continue;
        };
        let Ok(prefix) = read_prefix(entry, &path, META_READ_BYTES) else {
            continue;
        };
        notes.push(NoteMeta {
            title: title_of(&prefix, &entry.stem),
            topic: identities[index].clone(),
            file_name: entry.file_name.clone(),
        });
    }
    notes.sort_by(|a, b| a.topic.cmp(&b.topic));
    Ok(notes)
}

/// Every note in the directory, sorted by topic. A missing
/// directory is an empty knowledge base, not an error; individual
/// unreadable entries are skipped (see the module docs).
pub fn list(root: &Path) -> Result<Vec<NoteMeta>> {
    match existing_dir(root)? {
        None => Ok(Vec::new()),
        Some(dir) => list_in_dir(&dir),
    }
}

/// The generated index header: what the file is, and its
/// advisory status. Published as the whole index text when
/// shareability cannot be verified (fail closed: no note names
/// or titles are emitted — see [`verified_index_text`]).
const INDEX_HEADER: &str = "# Project knowledge\n\n\
     Shared peer knowledge in `.chaos/knowledge/`, committed with the repo. \
     One Markdown file per topic; recommended shape: `# Title`, then \
     Context / Facts / Decisions / Sources as needed. This index is \
     generated — update notes with `chat_knowledge` or by editing files, \
     not this file. It is advisory: regenerated on each write/delete \
     only when git confirms which notes are shareable (otherwise the \
     previous index is left untouched and the result says so), so a \
     failure there never blocks the note itself; \
     the `chat_knowledge` listing is authoritative. When generated, \
     it lists only notes git does not ignore — committing it must \
     not disclose locally-excluded notes' file names or titles.\n";

/// The generated `INDEX.md` text for a listing: one short line per
/// topic. Regenerated on every tool write/delete whose git
/// shareability check succeeds; hand edits to the file are
/// overwritten by the next such write.
pub fn index_text(notes: &[NoteMeta]) -> String {
    let mut out = String::from(INDEX_HEADER);
    if notes.is_empty() {
        out.push_str(
            "\nNo notes yet. `chat_knowledge` with `op: \"write\"` creates the first one.\n",
        );
    } else {
        for note in notes {
            // The actual file name, always: a promoted topic
            // (`guide.MD`) already is one, and guessing from the
            // topic would misprint the other member of a pair.
            out.push_str(&format!("\n- `{}` — {}", note.file_name, note.title));
        }
        out.push('\n');
    }
    out
}

/// The subset of `metas` git would share: notes git ignores in
/// this project (untracked and matched by exclude rules) are
/// kept out of the generated, shareable `INDEX.md`, so committing
/// the index cannot disclose a locally-excluded note's file name
/// or title. Tracked notes are included (git does not report
/// tracked files as ignored). Fail closed: when git sharing
/// cannot be verified (git unavailable or errors), this is
/// `None` and callers must not publish an index at all — the
/// previous on-disk index stays untouched, and no new one is
/// created. The tool listing itself is unaffected — local notes
/// remain listed and readable through the tool.
fn shareable_metas(root: &Path, metas: &[NoteMeta]) -> Option<Vec<NoteMeta>> {
    let ignored = git_ignored_file_names(root, metas)?;
    if ignored.is_empty() {
        return Some(metas.to_vec());
    }
    Some(
        metas
            .iter()
            .filter(|m| !ignored.contains(&m.file_name))
            .cloned()
            .collect(),
    )
}

/// The index text that may be published (in a snapshot result
/// or on disk), or `None` when shareability cannot be verified
/// and nothing may be published.
fn verified_index_text(root: &Path, metas: &[NoteMeta]) -> Option<String> {
    shareable_metas(root, metas).map(|shareable| index_text(&shareable))
}

/// Publish a verified index after a note mutation landed.
/// Returns `(returned index text, index_written, index_error)`.
/// Unverified (`None`): nothing is written — the previous
/// `INDEX.md` is left untouched and none is created — and the
/// returned text is the header alone, naming no notes. A
/// verified index that cannot be written is still returned in
/// full, with the failure reported rather than hidden.
fn publish_index(
    dir_handle: &std::fs::File,
    dir: &Path,
    verified: Option<String>,
) -> (String, bool, Option<String>) {
    match verified {
        Some(index) => {
            let written = atomic_write_in_dir(dir_handle, dir, INDEX_FILE, &index).is_ok();
            if written {
                (index, true, None)
            } else {
                (
                    index,
                    false,
                    Some(
                        "index was not updated: INDEX.md could not be written \
                         (the note itself landed)"
                            .to_string(),
                    ),
                )
            }
        }
        None => (
            INDEX_HEADER.to_string(),
            false,
            Some(
                "index was not updated because shareability could not be verified \
                 (git check-ignore failed); the existing INDEX.md was left untouched"
                    .to_string(),
            ),
        ),
    }
}

/// The file names git ignores, or `None` when that cannot be
/// verified (spawn/read failure, or a git status other than
/// 0 = some ignored / 1 = none).
fn git_ignored_file_names(
    root: &Path,
    metas: &[NoteMeta],
) -> Option<std::collections::HashSet<String>> {
    use std::io::Write as _;
    let mut ignored = std::collections::HashSet::new();
    // No empty-list shortcut: even with nothing to share, the
    // check must run and pass before an (empty) index may be
    // published — unverifiable stays unverifiable.
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(root)
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Inherit no repository-location vars; -C must select the root.
    // Mirrors GIT_LOCATION_ENV in worktree.rs (kept local to avoid
    // cross-module coupling in core).
    for var in GIT_LOCATION_VARS {
        cmd.env_remove(var);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return None,
    };
    // Write stdin from a thread while this thread drains stdout
    // via wait_with_output: with many notes the request exceeds
    // the pipe buffer in both directions, and writing it all
    // before reading would deadlock against git's output.
    let mut stdin = child.stdin.take()?;
    let requests: Vec<String> = metas
        .iter()
        .map(|meta| format!("{KNOWLEDGE_DIR_LABEL}/{}\0", meta.file_name))
        .collect();
    let writer = std::thread::spawn(move || {
        for request in &requests {
            if write!(stdin, "{request}").is_err() {
                break;
            }
        }
    });
    let output = child.wait_with_output();
    let _ = writer.join();
    let Ok(output) = output else {
        return None;
    };
    // Any warning/error output means the ignore result is not
    // trustworthy enough to publish shareable metadata.
    if !output.stderr.is_empty() {
        return None;
    }
    // Exit 0 = some paths ignored, 1 = none; anything else is an
    // error (not a repo, no git, ...): shareability unverified.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return None;
    }
    for path in output.stdout.split(|b| *b == 0) {
        if let Ok(path) = std::str::from_utf8(path)
            && let Some(name) = path.strip_prefix(&format!("{KNOWLEDGE_DIR_LABEL}/"))
        {
            ignored.insert(name.to_string());
        }
    }
    Some(ignored)
}

/// The listing plus its generated index, for readers.
///
/// The snapshot is read-only: it never writes `INDEX.md`. The
/// returned index is the verified generated text when git
/// sharing can be confirmed, or the header alone (naming no
/// notes) when it cannot. The on-disk index is regenerated
/// only by an explicit write/delete whose check passes, so a
/// read path can neither publish an unverified index nor
/// destroy the previous one.
pub fn snapshot(root: &Path) -> Result<Snapshot> {
    let notes = list(root)?;
    let index = verified_index_text(root, &notes).unwrap_or_else(|| INDEX_HEADER.to_string());
    Ok(Snapshot { notes, index })
}

/// A one-block reminder for a fresh session's orientation and for
/// the context-refresh instruction, noting that knowledge exists
/// when anything is filed. `None` when there are no notes (or the
/// directory cannot be read — a knowledge hiccup must not break a
/// session).
///
/// Topics and titles are peer-supplied file contents/names, and this
/// block lands inside session guidance, so neither may appear here
/// as text that could phrase itself as an instruction. They remain
/// available as data in `INDEX.md`, `chat_context`, and the
/// `chat_knowledge` listing (where a reader asked for them).
pub fn hint(root: &Path) -> Option<String> {
    // Cheap path for session guidance: scan names only (no
    // index generation) and confirm at least one listed note
    // is readable with a bounded prefix read. The full snapshot
    // (titles + index) stays available as data through
    // `chat_context`/`chat_knowledge`.
    let dir = existing_dir(root).ok()??;
    let scanned = scan_dir(&dir).ok()?;
    // No count: skipped entries (unreadable, malformed,
    // unaddressable) would inflate it past what the listing
    // shows. The hint only claims knowledge is available, once
    // one readable note is found.
    let identities = listed_topics(&scanned);
    let mut any_readable = false;
    for (index, entry) in scanned.iter().enumerate() {
        // Same eligibility predicate as listings, on the emitted
        // identity (a 65-character identity from a 62-char stem
        // plus `.md` is listed, so hints must see it too).
        if !listed_eligible(entry, &identities[index]) {
            continue;
        }
        if !any_readable
            && let Ok(path) = verified_note_path(&dir, entry)
            && read_prefix(entry, &path, META_READ_BYTES).is_ok()
        {
            any_readable = true;
            break;
        }
    }
    if !any_readable {
        return None;
    }
    Some(format!(
        "Project knowledge (shared in git, survives context refreshes): `{KNOWLEDGE_DIR_LABEL}/` \
         holds notes (one Markdown file per topic) and an INDEX.md. \
         List or read them with `chat_knowledge` (no topic lists them); edit or delete a note \
         the same way, or directly as a peer file. Check there before \
         re-asking the human something a previous agent may have written down."
    ))
}

/// Write one note atomically and regenerate `INDEX.md` (best
/// effort; see [`Written::index_written`]).
///
/// There is no overwrite rule: an existing note is replaced
/// wholesale, like editing the file directly — including a note
/// whose current contents are unreadable or non-UTF-8, which this
/// repairs. `created` says whether the topic was new. A symlinked
/// note or knowledge directory is refused, never followed.
pub fn write(root: &Path, topic: &str, body: &str) -> Result<Written> {
    let trimmed = topic.trim();
    let candidates = topic_candidates(topic)?;
    if body.trim().is_empty() {
        return Err(KnowledgeError::EmptyBody);
    }
    let chars = body.chars().count();
    if chars > MAX_BODY_CHARS {
        return Err(KnowledgeError::TooLarge { chars });
    }
    let dir = ensure_dir(root)?;
    let scanned = scan_dir(&dir)?;
    // An ambiguous topic errors here, before anything is created
    // or overwritten: a write must never silently pick a note.
    // Mutation resolution refuses case-insensitive fallback for an
    // exact name so a retry cannot retarget a different case-variant.
    let resolved = resolve_index_for_mutation(&scanned, topic)?;
    let verified_existing = resolved
        .map(|index| {
            let entry = &scanned[index];
            verified_note_path(&dir, entry).map(|p| (index, entry, p))
        })
        .transpose()?;
    let (actual_topic, file_name, _path, created) = match verified_existing {
        Some((index, entry, path)) => (
            listed_topics(&scanned)[index].clone(),
            entry.file_name.clone(),
            path,
            !entry.is_file,
        ),
        None => {
            let stem = candidates[0].clone();
            let file_name = format!("{stem}.md");
            let path = dir.join(&file_name);
            // A request that names an explicit .md file/stem but did not
            // resolve to an existing note must not create by renaming over a
            // different case-variant that exists on a case-insensitive volume.
            // Only fail when the destination path already exists under the
            // volume's lookup rules; on case-sensitive volumes distinct-case
            // names can coexist.
            if strip_md_suffix(trimmed).is_some() {
                match fs::symlink_metadata(&path) {
                    Ok(_) => {
                        let existing = scanned
                            .iter()
                            .find(|s| {
                                s.file_name == file_name
                                    || s.file_name.eq_ignore_ascii_case(&file_name)
                            })
                            .map(|s| s.file_name.clone())
                            .unwrap_or_else(|| file_name.clone());
                        return Err(KnowledgeError::AmbiguousTopic(format!(
                            "\"{trimmed}\" resolves to existing note \"{}\" on this filesystem; use that exact file name",
                            existing
                        )));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io(&format!("inspecting {}", path.display()), e)),
                }
            }
            // The same ID rule as listings: when the stem is not
            // a usable topic (the reserved `index.md`, or `.md`
            // whose stripped stem is empty), or the stem itself
            // ends in `.md` (the stable full file name is the
            // advertised, deletable identifier), return the full
            // file name, which round-trips through read, write,
            // and delete.
            let topic = if stem.trim() == stem.as_str()
                && strip_md_suffix(&stem).is_none()
                && topic_candidates(&stem).is_ok()
            {
                stem.clone()
            } else {
                file_name.clone()
            };
            (topic, file_name, path, true)
        }
    };
    let mut stored = body.to_string();
    if !stored.ends_with('\n') {
        stored.push('\n');
    }
    let note = note_from(actual_topic.clone(), file_name, stored.clone());
    // Build the index before anything lands, from the current
    // (tolerant) listing plus this note: a directory-scan failure
    // then refuses the write cleanly instead of reporting an error
    // for a note that has in fact been written, while one bad note
    // no longer blocks the write. (Tool calls are serialised by
    // the core actor, so this listing cannot go stale mid-write; a
    // direct peer edit is picked up by the next write or in git.)
    let mut metas = list_in_dir(&dir)?;
    metas.retain(|meta| meta.topic != actual_topic && meta.file_name != note.file_name);
    // The index entry uses the same bounded title extraction as
    // listings, so it cannot disagree with the next snapshot
    // (the written note itself still reports its full title).
    let mut meta = note.meta();
    meta.title = bounded_title(
        &stored,
        strip_md_suffix(&note.file_name).unwrap_or(&note.file_name),
    );
    metas.push(meta);
    metas.sort_by(|a, b| a.topic.cmp(&b.topic));
    let verified_index = verified_index_text(root, &metas);
    // Recheck the directory and any existing entry at the
    // mutation boundary, after the index build: a swap during
    // that interval is refused instead of renamed through.
    let dir_handle = open_verified_dir(&dir)?;
    if let Some(index) = resolved {
        let entry = &scanned[index];
        verify_entry_unchanged(entry)?;
        verify_scanned_entry_in_dir(&dir_handle, &dir, entry)?;
    }
    atomic_write_in_dir(&dir_handle, &dir, &note.file_name, &stored)?;
    // Safe-or-skip: the note above is committed either way, but
    // the shared index is only published when sharing was
    // verified. A failed index write (INDEX.md replaced by a
    // directory, say) must not make the caller retry a write
    // that has in fact landed — the next verified write
    // regenerates the file — but it is reported via
    // `index_written`/`index_error` instead of passing silently.
    let (index, index_written, index_error) = publish_index(&dir_handle, &dir, verified_index);
    Ok(Written {
        note,
        created,
        index,
        index_written,
        index_error,
    })
}

/// Delete one note and regenerate `INDEX.md` when sharing is
/// verified (safe-or-skip; see [`Deleted::index_written`]),
/// like removing the file directly.
/// A missing topic is `not_found`. Works by directory scan, so an
/// unreadable or non-UTF-8 note can be removed through the tool;
/// a symlinked note is refused, never followed or removed through.
pub fn delete(root: &Path, topic: &str) -> Result<Deleted> {
    let trimmed = topic.trim();
    let Some(dir) = existing_dir(root)? else {
        let candidates = topic_candidates(topic)?;
        return Err(KnowledgeError::NotFound(candidates[0].clone()));
    };
    let scanned = scan_dir(&dir)?;
    // Exact full file name of an existing note first: allows
    // deleting longer-named notes (whose stem/file name exceed
    // request-validation length limits) by the one stable,
    // validated-as-a-single-name form — without loosening
    // validation for any other form. The generated index file
    // itself is never deletable this way.
    let exact_name = is_single_file_name(trimmed)
        && !trimmed.eq_ignore_ascii_case(INDEX_FILE)
        && scanned.iter().any(|s| s.file_name == trimmed);
    let index = if exact_name {
        scanned.iter().position(|s| s.file_name == trimmed)
    } else {
        let candidates = topic_candidates(topic)?;
        // Destructive resolution is filename-stable (see
        // `resolve_delete_index`): a repeated delete of the same
        // string fails closed instead of drifting to the next
        // note when listed topics demote after a neighbour is
        // removed.
        match resolve_delete_index(&scanned, topic)? {
            Some(index) => Some(index),
            None => {
                // Alias forms read accepts (case variants) are
                // refused here with the stable name, rather than
                // reported as simply missing. Mutation resolution
                // does not use case-insensitive fallback, so a
                // retry cannot drift to a different case-variant.
                if let Some(alias_index) = resolve_index(&scanned, topic)? {
                    return Err(KnowledgeError::AmbiguousTopic(format!(
                        "\"{}\" identifies a note by alias; delete uses its full file name \"{}\"",
                        trimmed, scanned[alias_index].file_name
                    )));
                }
                return Err(KnowledgeError::NotFound(candidates[0].clone()));
            }
        }
    };
    let Some(index) = index else {
        return Err(KnowledgeError::NotFound(trimmed.to_string()));
    };
    let entry = &scanned[index];
    let _path = verified_note_path(&dir, entry)?;
    let actual_topic = listed_topics(&scanned)[index].clone();
    // Build the index before anything is removed, for the same
    // clean-refusal reason as `write`.
    let mut metas = list_in_dir(&dir)?;
    metas.retain(|meta| meta.topic != actual_topic && meta.file_name != entry.file_name);
    let verified_index = verified_index_text(root, &metas);
    // Recheck at the mutation boundary (after the index build),
    // as in `write`: a swapped directory or entry is refused
    // instead of removed through the pathname.
    let dir_handle = open_verified_dir(&dir)?;
    verify_entry_unchanged(entry)?;
    verify_scanned_entry_in_dir(&dir_handle, &dir, entry)?;
    match remove_file_in_dir(&dir_handle, &dir, &entry.file_name) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(KnowledgeError::NotFound(actual_topic));
        }
        Err(e) => {
            return Err(io(
                &format!("removing {}/{}", dir.display(), entry.file_name),
                e,
            ));
        }
    }
    // Safe-or-skip, as in `write`: the deletion has landed, but
    // the shared index is only published when sharing verified.
    let (index, index_written, index_error) = publish_index(&dir_handle, &dir, verified_index);
    Ok(Deleted {
        topic: actual_topic,
        index,
        index_written,
        index_error,
    })
}

#[cfg(unix)]
fn open_verified_dir(dir: &Path) -> Result<std::fs::File> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| KnowledgeError::UnsafePath(format!("{} contains NUL", dir.display())))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io(
            &format!("opening {}", dir.display()),
            std::io::Error::last_os_error(),
        ));
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let opened = file
        .metadata()
        .map_err(|e| io(&format!("inspecting {}", dir.display()), e))?;
    if !opened.is_dir() {
        return Err(KnowledgeError::Io(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let path_meta =
        fs::symlink_metadata(dir).map_err(|e| io(&format!("inspecting {}", dir.display()), e))?;
    if path_meta.file_type().is_symlink() || !path_meta.is_dir() {
        return Err(refuse_symlink(dir));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != path_meta.dev() || opened.ino() != path_meta.ino() {
            return Err(KnowledgeError::UnsafePath(format!(
                "knowledge directory {} changed during verification",
                dir.display()
            )));
        }
    }
    // Also ensure the canonical target is still the expected knowledge dir.
    verify_knowledge_dir(dir)?;
    Ok(file)
}

#[cfg(not(unix))]
fn open_verified_dir(dir: &Path) -> Result<std::fs::File> {
    // Non-Unix fallback: keep path-level verification and use the
    // opened directory only as a capability token for the same API.
    // This preserves functionality on Windows; Unix uses O_DIRECTORY
    // + fd-relative mutations for stronger containment.
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS is required to open a directory handle.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
            .map_err(|e| io(&format!("opening {}", dir.display()), e))?
    };
    #[cfg(not(windows))]
    let file =
        std::fs::File::open(dir).map_err(|e| io(&format!("opening {}", dir.display()), e))?;
    let opened = file
        .metadata()
        .map_err(|e| io(&format!("inspecting {}", dir.display()), e))?;
    if !opened.is_dir() {
        return Err(KnowledgeError::Io(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let path_meta =
        fs::symlink_metadata(dir).map_err(|e| io(&format!("inspecting {}", dir.display()), e))?;
    if path_meta.file_type().is_symlink() || !path_meta.is_dir() {
        return Err(refuse_symlink(dir));
    }
    verify_knowledge_dir(dir)?;
    Ok(file)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // st_mode is u16 on macOS/BSD, u32 on Linux
fn existing_mode_in_dir(dir_handle: &std::fs::File, file_name: &str) -> Option<u32> {
    use std::os::unix::io::AsRawFd;
    let c = std::ffi::CString::new(file_name).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            dir_handle.as_raw_fd(),
            c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return None;
    }
    let is_file = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
    if !is_file {
        return None;
    }
    Some((st.st_mode as u32) & 0o777)
}

#[cfg(unix)]
fn atomic_write_in_dir(
    dir_handle: &std::fs::File,
    dir: &Path,
    file_name: &str,
    contents: &str,
) -> Result<()> {
    use std::os::unix::io::{AsRawFd, FromRawFd};

    if file_name.contains('/') || file_name.contains('\0') {
        return Err(KnowledgeError::UnsafePath(file_name.to_string()));
    }
    // Read mode from the verified target in the bound directory (not a
    // pathname re-resolve). Preserve it, but never keep a mode unreadable
    // by the owner (e.g. 000 or 0200) after a repair/write.
    let mode = existing_mode_in_dir(dir_handle, file_name).unwrap_or(0o600);
    let mode = if mode & 0o400 == 0 { 0o600 } else { mode };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let tmp_name = format!(
            ".staging-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let tmp_c = std::ffi::CString::new(tmp_name.as_str())
            .map_err(|_| KnowledgeError::UnsafePath(tmp_name.clone()))?;
        let fd = unsafe {
            libc::openat(
                dir_handle.as_raw_fd(),
                tmp_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(io(&format!("creating {}/{}", dir.display(), tmp_name), err));
        }
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        let written = (|| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            let rc = unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) };
            if rc != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })();
        drop(file);
        if let Err(e) = written {
            let _ = unlink_name(dir_handle, &tmp_name);
            return Err(io(&format!("writing {}/{}", dir.display(), tmp_name), e));
        }
        let dst_c = std::ffi::CString::new(file_name)
            .map_err(|_| KnowledgeError::UnsafePath(file_name.to_string()))?;
        let rc = unsafe {
            libc::renameat(
                dir_handle.as_raw_fd(),
                tmp_c.as_ptr(),
                dir_handle.as_raw_fd(),
                dst_c.as_ptr(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            let _ = unlink_name(dir_handle, &tmp_name);
            return Err(io(
                &format!("renaming {}/{} into place", dir.display(), tmp_name),
                err,
            ));
        }
        return Ok(());
    }
}

#[cfg(not(unix))]
fn atomic_write_in_dir(
    _dir_handle: &std::fs::File,
    dir: &Path,
    file_name: &str,
    contents: &str,
) -> Result<()> {
    // Path-verified fallback for non-Unix platforms.
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains('\0') {
        return Err(KnowledgeError::UnsafePath(file_name.to_string()));
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let tmp_name = format!(
            ".staging-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let tmp_path = dir.join(&tmp_name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut file) => {
                if let Err(e) = file
                    .write_all(contents.as_bytes())
                    .and_then(|()| file.sync_all())
                {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(io(&format!("writing {}", tmp_path.display()), e));
                }
                // Best-effort restrictive mode on non-Unix platforms.
                #[cfg(windows)]
                {
                    let mut perms = file.metadata().map(|m| m.permissions()).ok();
                    if let Some(ref mut p) = perms {
                        p.set_readonly(false);
                        let _ = fs::set_permissions(&tmp_path, p.clone());
                    }
                }
                // Case-variant collision is checked before mutation in write();
                // this fallback only renames the verified temp file into place.
                if let Err(e) = fs::rename(&tmp_path, dir.join(file_name)) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(io(
                        &format!("renaming {} into place", tmp_path.display()),
                        e,
                    ));
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io(&format!("creating {}", tmp_path.display()), e)),
        }
    }
}

#[cfg(unix)]
fn unlink_name(dir_handle: &std::fs::File, file_name: &str) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let c = std::ffi::CString::new(file_name)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "name contains NUL"))?;
    let rc = unsafe { libc::unlinkat(dir_handle.as_raw_fd(), c.as_ptr(), 0) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn remove_file_in_dir(
    dir_handle: &std::fs::File,
    _dir: &Path,
    file_name: &str,
) -> std::io::Result<()> {
    if file_name.contains('/') || file_name.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unsafe file name",
        ));
    }
    unlink_name(dir_handle, file_name)
}

#[cfg(not(unix))]
fn remove_file_in_dir(
    _dir_handle: &std::fs::File,
    dir: &Path,
    file_name: &str,
) -> std::io::Result<()> {
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unsafe file name",
        ));
    }
    fs::remove_file(dir.join(file_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "cc-strm674-{name}-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir(&root)).unwrap();
        // Most tests exercise verified index publication, which
        // needs a git repo for `check-ignore` to succeed; init
        // one best-effort (tests for the unverifiable path
        // remove or avoid it explicitly).
        let _ = {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&root);
            for var in GIT_LOCATION_VARS {
                cmd.env_remove(var);
            }
            cmd.args(["init", "-q", "--template="]).status()
        };
        let _ = {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&root);
            for var in GIT_LOCATION_VARS {
                cmd.env_remove(var);
            }
            cmd.args(["config", "core.excludesFile", ""]).status()
        };
        let _ = {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&root);
            for var in GIT_LOCATION_VARS {
                cmd.env_remove(var);
            }
            cmd.args(["config", "commit.gpgsign", "false"]).status()
        };
        root
    }

    fn cleanup(root: &Path) {
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn write_creates_note_index_and_roundtrips() {
        let root = temp_root("create");
        let written = write(
            &root,
            "deploy-freeze",
            "# Deploy freeze\nNo deploys on Fridays.",
        )
        .unwrap();
        assert!(written.created);
        assert!(written.index_written);
        assert_eq!(written.note.title, "Deploy freeze");
        assert!(written.note.body.ends_with('\n'));

        let note = read(&root, "deploy-freeze").unwrap();
        assert_eq!(note, written.note);
        assert_eq!(read(&root, "deploy-freeze.md").unwrap(), note);

        let on_disk = fs::read_to_string(dir(&root).join("deploy-freeze.md")).unwrap();
        assert_eq!(on_disk, written.note.body);
        let index = fs::read_to_string(dir(&root).join(INDEX_FILE)).unwrap();
        assert_eq!(index, written.index);
        assert!(index.contains("`deploy-freeze.md` — Deploy freeze"));

        let listed = list(&root).unwrap();
        assert_eq!(listed, vec![note.meta()]);
        assert!(snapshot(&root).unwrap().index.contains("deploy-freeze"));
        cleanup(&root);
    }

    #[test]
    fn overwrite_is_unconditional_and_delete_removes_the_note() {
        let root = temp_root("peeredit");
        let first = write(&root, "topic-a", "one").unwrap();
        assert!(first.created);

        // No gate: a plain rewrite replaces the note wholesale.
        let second = write(&root, "topic-a", "two").unwrap();
        assert!(!second.created);
        assert_eq!(read(&root, "topic-a").unwrap().body, "two\n");

        // Delete removes the file and drops it from the index.
        let deleted = delete(&root, "topic-a").unwrap();
        assert_eq!(deleted.topic, "topic-a");
        assert!(deleted.index_written);
        assert!(!deleted.index.contains("topic-a.md"), "{}", deleted.index);
        assert!(!dir(&root).join("topic-a.md").exists());
        assert!(matches!(
            read(&root, "topic-a"),
            Err(KnowledgeError::NotFound(_))
        ));
        assert!(matches!(
            delete(&root, "topic-a"),
            Err(KnowledgeError::NotFound(_))
        ));
        cleanup(&root);
    }

    #[test]
    fn topics_are_validated_and_index_is_reserved() {
        let root = temp_root("topics");
        for bad in [
            "../escape",
            "a/b",
            "a\\b",
            "",
            "  ",
            ".",
            "..",
            // Windows drive prefixes, streams, and device names.
            "C:evil",
            "note:stream",
            "CON",
            "con.md",
            "COM1",
            "LPT1",
            "COM¹",
            "LPT²",
            "LPT³",
            "a|b",
            "note.",
        ] {
            assert!(
                matches!(read(&root, bad), Err(KnowledgeError::InvalidTopic(_))),
                "{bad:?} should be invalid"
            );
        }
        assert!(matches!(
            read(&root, "index"),
            Err(KnowledgeError::ReservedTopic)
        ));
        // Names are free within the safe single-component rule.
        for free in ["My Note", "Upper", "-leading-dash", "has space"] {
            let written = write(&root, free, "body").unwrap();
            assert_eq!(written.note.topic, free);
            assert_eq!(read(&root, free).unwrap().body, "body\n");
        }
        // Nothing escaped the knowledge directory.
        assert!(!root.join("escape.md").exists());
        cleanup(&root);
    }

    #[test]
    fn topics_ending_in_md_round_trip() {
        let root = temp_root("mdsuffix");
        // A topic that itself ends in `.md` is filed with one more
        // suffix, and every name for it reads back the same note.
        let written = write(&root, "guide.md.md", "# Guide\nbody").unwrap();
        // A stem ending in `.md` is advertised and returned
        // under its stable full file name (the identifier
        // destructive resolution accepts).
        assert_eq!(written.note.topic, "guide.md.md");
        assert!(dir(&root).join("guide.md.md").is_file());
        assert_eq!(read(&root, "guide.md.md").unwrap(), written.note);
        assert_eq!(
            list(&root).unwrap()[0].topic,
            "guide.md.md",
            "the listing topic round-trips"
        );

        // Ordinary topics keep the historical mapping: a typed
        // `.md` suffix is the suffix, not part of the topic.
        let plain = write(&root, "plain.md", "# Plain\nx").unwrap();
        assert_eq!(plain.note.topic, "plain");
        assert_eq!(read(&root, "plain").unwrap(), plain.note);
        assert_eq!(read(&root, "plain.md").unwrap(), plain.note);

        // The plain topic `guide` is unambiguous and creates the
        // shorter file. Once both files exist, the stem `guide.md`
        // would collide with the shorter file's name, so the
        // longer note's listed topic promotes to its full file
        // name: `guide.md` is the shorter file (its filename),
        // `guide.md.md` is the longer note, and both listed
        // topics round-trip to their own notes.
        write(&root, "guide", "# Guide\nshorter").unwrap();
        assert_eq!(read(&root, "guide.md").unwrap().topic, "guide");
        let longer = read(&root, "guide.md.md").unwrap();
        assert_eq!(longer.topic, "guide.md.md");
        assert_eq!(longer.body, "# Guide\nbody\n");
        let topics: Vec<String> = list(&root)
            .unwrap()
            .iter()
            .map(|n| n.topic.clone())
            .collect();
        assert_eq!(topics, ["guide", "guide.md.md", "plain"]);
        cleanup(&root);
    }

    #[test]
    fn case_variant_extensions_are_distinct_notes_and_the_bare_stem_is_ambiguous() {
        let root = temp_root("extcase");
        fs::write(dir(&root).join("guide.md"), "# Lower\nlower\n").unwrap();
        fs::write(dir(&root).join("guide.MD"), "# Upper\nupper\n").unwrap();
        // A case-insensitive volume cannot hold both files (the
        // second write lands on the first): nothing distinct to
        // exercise there.
        let mut names: Vec<String> = fs::read_dir(dir(&root))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        if names != ["guide.MD", "guide.md"] {
            cleanup(&root);
            return;
        }

        // Both notes list under their full file names, and the
        // generated index prints each real file name.
        let listed = list(&root).unwrap();
        let topics: Vec<&str> = listed.iter().map(|n| n.topic.as_str()).collect();
        assert_eq!(topics, ["guide.MD", "guide.md"]);
        let index = index_text(&listed);
        assert!(index.contains("`guide.md` — Lower"), "{index}");
        assert!(index.contains("`guide.MD` — Upper"), "{index}");

        // Each full file name selects its own note...
        assert_eq!(read(&root, "guide.md").unwrap().body, "# Lower\nlower\n");
        assert_eq!(read(&root, "guide.MD").unwrap().body, "# Upper\nupper\n");
        // ...while the shared bare stem is an explicit ambiguous
        // error for reads, writes, and deletes alike — never a
        // silent pick (a write must not overwrite either file).
        for result in [
            read(&root, "guide").map(|n| n.topic),
            write(&root, "guide", "evil").map(|w| w.note.topic),
            delete(&root, "guide").map(|d| d.topic),
        ] {
            assert!(
                matches!(result, Err(KnowledgeError::AmbiguousTopic(_))),
                "{result:?}"
            );
        }
        assert_eq!(
            fs::read_to_string(dir(&root).join("guide.md")).unwrap(),
            "# Lower\nlower\n"
        );
        assert_eq!(
            fs::read_to_string(dir(&root).join("guide.MD")).unwrap(),
            "# Upper\nupper\n"
        );

        // Deleting one by its full name removes only that file;
        // the survivor's listed topic demotes back to the stem.
        let deleted = delete(&root, "guide.md").unwrap();
        assert_eq!(deleted.topic, "guide.md");
        assert!(!dir(&root).join("guide.md").exists());
        // A retry of the same request fails closed instead of
        // drifting onto the survivor via its stem.
        assert!(
            matches!(
                delete(&root, "guide.md"),
                Err(KnowledgeError::AmbiguousTopic(_))
            ),
            "retry must not delete the other note: {:?}",
            read(&root, "guide")
        );
        assert!(dir(&root).join("guide.MD").is_file());
        assert_eq!(read(&root, "guide").unwrap().body, "# Upper\nupper\n");
        assert_eq!(list(&root).unwrap()[0].topic, "guide");
        cleanup(&root);
    }

    #[test]
    fn long_multibyte_topics_can_be_written() {
        // 60 four-byte characters: the destination name fits the
        // 255-byte limit, and so must the temp name (which used
        // to embed the destination and overflow it).
        let root = temp_root("longtopic");
        let topic = "😀".repeat(60);
        let written = write(&root, &topic, "# Long\nbody").unwrap();
        assert_eq!(written.note.topic, topic);
        assert_eq!(read(&root, &topic).unwrap(), written.note);
        assert_eq!(list(&root).unwrap().len(), 1);
        cleanup(&root);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_filenames_are_skipped_not_lossy_mapped() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let root = temp_root("badfilename");
        write(&root, "topic-a", "one").unwrap();
        let bad_name = OsStr::from_bytes(b"bad\xffname.md");
        // Some filesystems (APFS) refuse non-UTF-8 names outright;
        // on those, this situation cannot arise from a checkout.
        if fs::write(dir(&root).join(bad_name), "bad bytes\n").is_err() {
            cleanup(&root);
            return;
        }
        // A file literally named with U+FFFD is valid UTF-8 and
        // stays addressable under its real name.
        fs::write(
            dir(&root).join("bad\u{fffd}name.md"),
            "# Literal\nliteral\n",
        )
        .unwrap();

        let topics: Vec<String> = list(&root)
            .unwrap()
            .iter()
            .map(|n| n.topic.clone())
            .collect();
        assert_eq!(topics, ["bad\u{fffd}name", "topic-a"]);
        assert_eq!(
            read(&root, "bad\u{fffd}name").unwrap().body,
            "# Literal\nliteral\n"
        );
        // The non-UTF-8 file was never read through the lossy
        // topic, and other writes still work.
        assert_eq!(fs::read(dir(&root).join(bad_name)).unwrap(), b"bad bytes\n");
        write(&root, "topic-b", "two").unwrap();
        cleanup(&root);
    }

    #[test]
    fn listing_titles_come_from_a_bounded_prefix() {
        let root = temp_root("bigprefix");
        fs::write(
            dir(&root).join("big.md"),
            format!("# Big title\n{}", "x".repeat(200_000)),
        )
        .unwrap();
        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].title, "Big title");
        // The explicit single-note read still returns the body.
        assert!(read(&root, "big").unwrap().body.len() > 200_000);
        cleanup(&root);
    }

    #[test]
    fn leading_space_stems_are_not_advertised_as_topics() {
        let root = temp_root("leadingspace");
        fs::write(dir(&root).join(" guide.md"), "# Space\nspace file\n").unwrap();
        fs::write(dir(&root).join("guide.md"), "# Plain\nguide file\n").unwrap();
        // The leading-space stem can never be asked for as-is
        // (requests trim), so listing it would hand back a topic
        // that selects the other note. Only `guide` is advertised.
        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].topic, "guide");
        assert_eq!(
            read(&root, " guide").unwrap().body,
            "# Plain\nguide file\n",
            "a trimmed request selects the plain note, as before"
        );
        cleanup(&root);
    }

    #[test]
    fn index_md_md_note_returns_a_usable_topic() {
        let root = temp_root("indexmdmd");
        let written = write(&root, "index.md.md", "# Index-ish\nbody").unwrap();
        assert_eq!(written.note.topic, "index.md.md");
        assert_eq!(read(&root, "index.md.md").unwrap(), written.note);
        assert_eq!(
            list(&root).unwrap()[0].topic,
            "index.md.md",
            "the listing topic round-trips too"
        );
        // The generated index stays reserved under its short names.
        assert!(matches!(
            read(&root, "index.md"),
            Err(KnowledgeError::ReservedTopic)
        ));
        let deleted = delete(&root, "index.md.md").unwrap();
        assert_eq!(deleted.topic, "index.md.md");
        assert!(!dir(&root).join("index.md.md").exists());
        cleanup(&root);
    }

    #[test]
    fn oversized_hand_placed_notes_are_refused_on_explicit_read() {
        let root = temp_root("oversize");
        fs::write(
            dir(&root).join("huge.md"),
            format!("# Huge\n{}", "x".repeat(MAX_READ_BYTES as usize)),
        )
        .unwrap();
        let err = read(&root, "huge").unwrap_err();
        assert!(matches!(err, KnowledgeError::Io(_)), "{err}");
        assert!(err.to_string().contains("bytes"), "{err}");
        cleanup(&root);
    }

    #[test]
    fn malformed_utf8_within_the_prefix_skips_but_a_split_codepoint_lists() {
        let root = temp_root("prefixutf8");
        // Exactly at the prefix limit with an invalid byte inside:
        // skipped, like any malformed note (explicit read agrees).
        let mut bad = b"# Title\n".to_vec();
        bad.push(0xff);
        bad.resize(META_READ_BYTES, b'x');
        fs::write(dir(&root).join("badfull.md"), &bad).unwrap();
        assert!(list(&root).unwrap().is_empty());
        assert!(read(&root, "badfull").is_err());
        fs::remove_file(dir(&root).join("badfull.md")).unwrap();

        // An incomplete codepoint at EOF (no truncation) is
        // malformed like any other invalid byte: skipped, and
        // an explicit read fails the same way.
        let eof = [b"# Title\n".as_slice(), &[0xc3]].concat();
        fs::write(dir(&root).join("eof.md"), &eof).unwrap();
        assert!(list(&root).unwrap().is_empty());
        assert!(read(&root, "eof").is_err());
        fs::remove_file(dir(&root).join("eof.md")).unwrap();

        // A valid multibyte codepoint split by the limit is a
        // truncation artifact, not malformed content: listed.
        // The continuation byte sits beyond the limit.
        let mut split = b"# Title\n".to_vec();
        split.resize(META_READ_BYTES - 1, b'x');
        split.push(0xc3); // first byte of `é`, at the limit
        split.push(0xa9); // its continuation, beyond the limit
        split.resize(META_READ_BYTES + 16, b'x');
        fs::write(dir(&root).join("split.md"), &split).unwrap();
        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].title, "Title");
        cleanup(&root);
    }

    #[test]
    fn generated_index_uses_the_bounded_listing_title() {
        let root = temp_root("latetitle");
        let body = format!("{}# Late\nbody", "\n".repeat(META_READ_BYTES + 16));
        let written = write(&root, "late-topic", &body).unwrap();
        // The note itself reports its full title...
        assert_eq!(written.note.title, "Late");
        assert_eq!(read(&root, "late-topic").unwrap().title, "Late");
        // ...but the generated index uses the bounded listing
        // title (the stem here), exactly as a snapshot would, so
        // the next write cannot silently rename the entry.
        assert!(
            written.index.contains("`late-topic.md` — late-topic"),
            "{}",
            written.index
        );
        assert_eq!(
            snapshot(&root).unwrap().index,
            written.index,
            "index generation and snapshot agree"
        );
        cleanup(&root);
    }

    #[test]
    fn dot_md_md_write_returns_a_usable_topic() {
        let root = temp_root("dotmdmd");
        let written = write(&root, ".md.md", "# Dot\nbody").unwrap();
        assert_eq!(written.note.topic, ".md.md");
        assert_eq!(read(&root, ".md.md").unwrap(), written.note);
        assert_eq!(list(&root).unwrap()[0].topic, ".md.md");
        let deleted = delete(&root, ".md.md").unwrap();
        assert_eq!(deleted.topic, ".md.md");
        cleanup(&root);
    }

    #[test]
    fn stems_failing_request_validation_list_under_their_file_name() {
        let root = temp_root("spaceext");
        // Stem `guide .md` fails request validation as a topic
        // (its stripped form ends in a space), so the listing
        // advertises the full file name, which does validate
        // and resolves back to this note.
        fs::write(dir(&root).join("guide .md.md"), "# SpaceMD\nbody\n").unwrap();
        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].topic, "guide .md.md");
        assert_eq!(
            read(&root, "guide .md.md").unwrap().body,
            "# SpaceMD\nbody\n"
        );
        cleanup(&root);
    }

    #[test]
    fn a_repeated_delete_fails_closed_instead_of_drifting() {
        let root = temp_root("deletestable");
        write(&root, "guide", "# Guide\nshorter").unwrap();
        write(&root, "guide.md.md", "# Guide\nlonger").unwrap();
        // First delete by exact file name removes only that note.
        let deleted = delete(&root, "guide.md").unwrap();
        assert_eq!(deleted.topic, "guide");
        assert!(!dir(&root).join("guide.md").exists());
        // The survivor is listed under its stable full file name;
        // repeating the same destructive request must not drift
        // onto it: delete fails closed and names the stable
        // full file name.
        let err = delete(&root, "guide.md").unwrap_err();
        assert!(matches!(err, KnowledgeError::AmbiguousTopic(_)), "{err}");
        assert!(
            err.to_string().contains("guide.md.md"),
            "names the stable file name to use: {err}"
        );
        assert_eq!(
            read(&root, "guide.md.md").unwrap().body,
            "# Guide\nlonger\n",
            "the survivor is intact under its stable name"
        );
        assert!(
            matches!(
                read(&root, "guide.md"),
                Err(KnowledgeError::AmbiguousTopic(_))
            ),
            "the ambiguous short form fails closed for reads too"
        );
        // Deleting by the stable full name works.
        delete(&root, "guide.md.md").unwrap();
        assert!(list(&root).unwrap().is_empty());
        cleanup(&root);
    }

    #[test]
    fn hint_sees_notes_whose_identity_is_over_the_stem_limit() {
        // Stem is 62 chars + `.md` = a 65-character identity,
        // which request validation accepts (raw fallback allows
        // the suffix) even though the stem limit alone would
        // not. Listings show it; guidance must see it too.
        let root = temp_root("longident");
        let stem62 = "a".repeat(62);
        fs::write(dir(&root).join(format!("{stem62}.md.md")), "# Long\nbody\n").unwrap();
        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].topic, format!("{stem62}.md"));
        assert!(hint(&root).is_some(), "guidance must not omit it");
        cleanup(&root);
    }

    #[test]
    fn longer_named_notes_delete_by_exact_file_name() {
        // Stem is 62 chars + `.md` (65): listed under that stem
        // (its full name exceeds request-validation limits), and
        // deletable by the exact full file name, which the
        // delete path accepts as a validated single name.
        let root = temp_root("longdelete");
        let stem62 = "a".repeat(62);
        let file_name = format!("{stem62}.md.md");
        fs::write(dir(&root).join(&file_name), "# Long\nbody\n").unwrap();
        assert_eq!(list(&root).unwrap()[0].topic, format!("{stem62}.md"));
        // The short listed stem refuses destructively (retry
        // drift guard) and names the stable file name...
        let refused = delete(&root, &format!("{stem62}.md")).unwrap_err();
        assert!(
            matches!(refused, KnowledgeError::AmbiguousTopic(_)),
            "{refused}"
        );
        assert!(dir(&root).join(&file_name).exists());
        // ...while the exact file name deletes it.
        let deleted = delete(&root, &file_name).unwrap();
        assert_eq!(deleted.topic, format!("{stem62}.md"));
        assert!(!dir(&root).join(&file_name).exists());
        cleanup(&root);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_notes_are_refused_without_blocking() {
        let root = temp_root("fifo");
        let fifo = dir(&root).join("pipe.md");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !made {
            cleanup(&root);
            return;
        }
        // Listing skips non-regular entries; a read refuses on
        // type instead of opening the FIFO and blocking.
        assert!(list(&root).unwrap().is_empty());
        assert!(matches!(
            read(&root, "pipe"),
            Err(KnowledgeError::Io(_)) | Err(KnowledgeError::UnsafePath(_))
        ));
        cleanup(&root);
    }

    #[test]
    fn git_ignored_notes_stay_out_of_the_generated_index() {
        let root = temp_root("gitignoredindex");
        // A real git repo where one note is locally excluded.
        let git_ok = {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&root);
            for var in GIT_LOCATION_VARS {
                cmd.env_remove(var);
            }
            cmd.args(["init", "-q", "--template="])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        if !git_ok {
            cleanup(&root);
            return;
        }
        fs::write(dir(&root).join("secret.md"), "# Secret title\nlocal only\n").unwrap();
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(
            root.join(".git/info/exclude"),
            ".chaos/knowledge/secret.md\n",
        )
        .unwrap();

        // A tool write elsewhere regenerates the index: the
        // ignored note stays readable/listable through the tool,
        // but its name and title must not reach the shareable
        // INDEX.md (on disk, returned, or in snapshots).
        let written = write(&root, "public-note", "# Public\nbody").unwrap();
        assert!(!written.index.contains("secret"), "{}", written.index);
        assert!(written.index.contains("public-note"), "{}", written.index);
        let on_disk = fs::read_to_string(dir(&root).join(INDEX_FILE)).unwrap();
        assert!(!on_disk.contains("secret"), "{on_disk}");
        assert!(
            !snapshot(&root).unwrap().index.contains("secret"),
            "snapshot index agrees"
        );
        let topics: Vec<String> = list(&root)
            .unwrap()
            .iter()
            .map(|n| n.topic.clone())
            .collect();
        assert!(topics.contains(&"secret".to_string()), "{topics:?}");
        assert_eq!(
            read(&root, "secret").unwrap().body,
            "# Secret title\nlocal only\n"
        );
        cleanup(&root);
    }

    #[test]
    fn a_snapshot_returns_a_filtered_index_without_touching_the_on_disk_one() {
        let root = temp_root("staleindex");
        fs::write(dir(&root).join("secret.md"), "# Secret title\nlocal only\n").unwrap();
        // Indexed while not yet excluded: the on-disk index
        // legitimately contains it at this point.
        write(&root, "public-note", "# Public\nbody").unwrap();
        let before = fs::read_to_string(dir(&root).join(INDEX_FILE)).unwrap();
        assert!(before.contains("secret"), "{before}");

        // Excluding it afterwards: the snapshot *returns* a
        // filtered index, but snapshots never write the file —
        // the on-disk index stays as it was until the next
        // verified write/delete regenerates it.
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(
            root.join(".git/info/exclude"),
            ".chaos/knowledge/secret.md\n",
        )
        .unwrap();
        let snap = snapshot(&root).unwrap();
        assert!(!snap.index.contains("secret"), "{}", snap.index);
        assert_eq!(
            fs::read_to_string(dir(&root).join(INDEX_FILE)).unwrap(),
            before
        );
        cleanup(&root);
    }

    #[test]
    fn a_snapshot_does_not_rewrite_an_oversized_on_disk_index() {
        let root = temp_root("oversizedindex");
        write(&root, "topic-a", "# Alpha\nbody").unwrap();
        let index_path = dir(&root).join(INDEX_FILE);
        let generated = fs::read_to_string(&index_path).unwrap();
        // A hand-placed oversized index is left exactly as is:
        // snapshots are read-only and never load it to compare.
        fs::write(&index_path, "x".repeat(1_000_000)).unwrap();
        let snap = snapshot(&root).unwrap();
        assert_eq!(snap.index, generated);
        assert_eq!(fs::read_to_string(&index_path).unwrap().len(), 1_000_000);
        cleanup(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_leaves_a_symlinked_index_untouched() {
        let root = temp_root("indexlink");
        write(&root, "topic-a", "# Alpha\nbody").unwrap();
        let index_path = dir(&root).join(INDEX_FILE);
        let generated = fs::read_to_string(&index_path).unwrap();
        let outside = root.join("outside-index.md");
        fs::write(&outside, &generated).unwrap();
        fs::remove_file(&index_path).unwrap();
        std::os::unix::fs::symlink(&outside, &index_path).unwrap();
        let snap = snapshot(&root).unwrap();
        assert_eq!(snap.index, generated);
        // The snapshot neither follows nor replaces the link;
        // the target outside the knowledge dir is untouched.
        let meta = fs::symlink_metadata(&index_path).unwrap();
        assert!(meta.file_type().is_symlink(), "link untouched");
        assert_eq!(fs::read_to_string(&outside).unwrap(), generated);
        cleanup(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_does_not_block_on_or_touch_a_fifo_index() {
        use std::os::unix::fs::FileTypeExt;
        let root = temp_root("indexfifo");
        write(&root, "topic-a", "# Alpha\nbody").unwrap();
        let index_path = dir(&root).join(INDEX_FILE);
        let generated = fs::read_to_string(&index_path).unwrap();
        fs::remove_file(&index_path).unwrap();
        let mkfifo = std::process::Command::new("mkfifo")
            .arg(&index_path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !mkfifo {
            cleanup(&root);
            return;
        }
        // Snapshots never open the on-disk index, so a FIFO
        // there can neither block the actor nor be replaced.
        let snap = snapshot(&root).unwrap();
        assert_eq!(snap.index, generated);
        let meta = fs::symlink_metadata(&index_path).unwrap();
        assert!(meta.file_type().is_fifo(), "fifo untouched");
        cleanup(&root);
    }

    #[test]
    fn case_variants_resolve_to_the_filed_note() {
        let root = temp_root("casefold");
        write(&root, "Alpha", "# Alpha\none").unwrap();
        // Any case finds the one filed note, by its real topic...
        let found = read(&root, "alpha").unwrap();
        assert_eq!(found.topic, "Alpha");
        // ...a rewrite under another case lands on that same file
        // (no second note, no duplicated index entry)...
        let rewritten = write(&root, "alpha", "# Alpha\ntwo").unwrap();
        assert!(!rewritten.created);
        assert_eq!(rewritten.note.topic, "Alpha");
        assert_eq!(list(&root).unwrap().len(), 1, "still a single note");
        assert_eq!(read(&root, "ALPHA").unwrap().body, "# Alpha\ntwo\n");
        // Deletes are exact-stem only (a case-variant retry must
        // never drift onto a surviving case variant): aLpHa is
        // refused with the stable name, Alpha itself deletes.
        let refused = delete(&root, "aLpHa").unwrap_err();
        assert!(
            matches!(refused, KnowledgeError::AmbiguousTopic(_)),
            "{refused}"
        );
        assert_eq!(read(&root, "Alpha").unwrap().body, "# Alpha\ntwo\n");
        let deleted = delete(&root, "Alpha").unwrap();
        assert_eq!(deleted.topic, "Alpha");
        assert!(list(&root).unwrap().is_empty());
        cleanup(&root);
    }

    #[test]
    fn hand_placed_files_are_listed_and_readable_by_exact_stem() {
        let root = temp_root("handplaced");
        fs::write(dir(&root).join("My Note.md"), "placed by hand\n").unwrap();
        fs::write(dir(&root).join("plain.txt"), "not markdown\n").unwrap();
        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].topic, "My Note");
        assert_eq!(
            listed[0].title, "My Note",
            "no heading: the stem is the title"
        );
        assert_eq!(read(&root, "My Note").unwrap().body, "placed by hand\n");
        cleanup(&root);
    }

    #[test]
    fn empty_and_oversized_bodies_are_refused() {
        let root = temp_root("size");
        assert!(matches!(
            write(&root, "topic-a", "  \n "),
            Err(KnowledgeError::EmptyBody)
        ));
        let big = "x".repeat(MAX_BODY_CHARS + 1);
        assert!(matches!(
            write(&root, "topic-a", &big),
            Err(KnowledgeError::TooLarge { .. })
        ));
        assert!(list(&root).unwrap().is_empty());
        cleanup(&root);
    }

    #[test]
    fn body_limit_counts_characters_and_a_rejected_overwrite_keeps_the_note() {
        let root = temp_root("body-boundary");
        let body = "界".repeat(MAX_BODY_CHARS - 1) + "\n";
        write(&root, "guide", &body).unwrap();

        let oversized = body.clone() + "界";
        assert_eq!(
            write(&root, "guide", &oversized).unwrap_err(),
            KnowledgeError::TooLarge {
                chars: MAX_BODY_CHARS + 1
            }
        );
        assert_eq!(read(&root, "guide").unwrap().body, body);
        cleanup(&root);
    }

    #[test]
    fn missing_directory_is_an_empty_base_not_an_error() {
        let root = std::env::temp_dir().join(format!("cc-strm674-absent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        assert!(list(&root).unwrap().is_empty());
        assert!(hint(&root).is_none());
        assert!(matches!(
            read(&root, "nope"),
            Err(KnowledgeError::NotFound(_))
        ));
        cleanup(&root);
    }

    #[test]
    fn hint_names_topics_only_when_notes_exist() {
        let root = temp_root("hint");
        assert!(hint(&root).is_none());
        write(&root, "topic-a", "# Alpha\nbody").unwrap();
        let hint = hint(&root).expect("a hint once a note exists");
        assert!(hint.contains("Project knowledge"), "{hint}");
        assert!(hint.contains("chat_knowledge"), "{hint}");
        // Peer-supplied topic names/titles must not be phrased into
        // session guidance (prompt-injection surface).
        assert!(!hint.contains("`topic-a`"), "{hint}");
        assert!(!hint.contains("Alpha"), "{hint}");
        // No count either: skipped notes would inflate it.
        assert!(!hint.contains("1 note"), "{hint}");
        cleanup(&root);
    }

    #[test]
    fn writes_leave_no_temp_files_and_regenerate_the_index() {
        let root = temp_root("atomic");
        write(&root, "topic-a", "one").unwrap();
        let leftovers: Vec<String> = fs::read_dir(dir(&root))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".staging-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        // A stale hand-edited index is replaced by the next write.
        fs::write(dir(&root).join(INDEX_FILE), "stale\n").unwrap();
        write(&root, "topic-b", "two").unwrap();
        let index = fs::read_to_string(dir(&root).join(INDEX_FILE)).unwrap();
        assert!(
            index.contains("topic-a") && index.contains("topic-b"),
            "{index}"
        );
        cleanup(&root);
    }

    #[test]
    fn a_failed_index_write_is_reported_but_the_note_still_lands() {
        let root = temp_root("indexfails");
        write(&root, "topic-a", "one").unwrap();
        // Block INDEX.md with a directory: the advisory index write
        // cannot land (rename over a directory fails).
        fs::remove_file(dir(&root).join(INDEX_FILE)).unwrap();
        fs::create_dir(dir(&root).join(INDEX_FILE)).unwrap();

        let written = write(&root, "topic-b", "two").unwrap();
        assert!(
            !written.index_written,
            "the failure is reported: {written:?}"
        );
        assert!(
            written
                .index_error
                .as_deref()
                .is_some_and(|e| e.contains("could not be written")),
            "the reason is reported: {written:?}"
        );
        assert!(
            written.index.contains("topic-b"),
            "the returned index is still generated in memory: {}",
            written.index
        );
        assert_eq!(read(&root, "topic-b").unwrap().body, "two\n");

        let deleted = delete(&root, "topic-b").unwrap();
        assert!(!deleted.index_written);
        assert!(deleted.index_error.is_some(), "{deleted:?}");
        assert!(matches!(
            read(&root, "topic-b"),
            Err(KnowledgeError::NotFound(_))
        ));

        // The live listing remains authoritative while INDEX.md is unavailable.
        let live = snapshot(&root).unwrap();
        assert!(live.index.contains("`topic-a.md`"));
        assert!(!live.index.contains("`topic-b.md`"));
        assert_eq!(deleted.index, live.index);

        let index_path = dir(&root).join(INDEX_FILE);
        fs::remove_dir(&index_path).unwrap();
        let recovered = write(&root, "topic-c", "three").unwrap();
        assert!(recovered.index_written);
        assert!(recovered.index_error.is_none());
        let rebuilt = fs::read_to_string(index_path).unwrap();
        assert!(rebuilt.contains("`topic-a.md`"));
        assert!(rebuilt.contains("`topic-c.md`"));
        assert!(!rebuilt.contains("`topic-b.md`"));
        cleanup(&root);
    }

    #[test]
    fn an_unverifiable_write_leaves_no_index_and_reports_why() {
        // No git repo: `git check-ignore` cannot verify sharing,
        // so the write lands but no index is created or
        // published, and the reason is reported.
        let root = temp_root("nogitwrite");
        fs::remove_dir_all(root.join(".git")).unwrap();
        let written = write(&root, "topic-a", "# Alpha\nbody").unwrap();
        assert!(written.created);
        assert!(!written.index_written, "{written:?}");
        assert!(
            written
                .index_error
                .as_deref()
                .is_some_and(|e| e.contains("could not be verified")),
            "{written:?}"
        );
        assert!(
            !written.index.contains("topic-a"),
            "returned index names no notes: {}",
            written.index
        );
        assert!(!dir(&root).join(INDEX_FILE).exists(), "no index created");
        // The note itself landed and is readable.
        assert_eq!(read(&root, "topic-a").unwrap().body, "# Alpha\nbody\n");
        // And a snapshot likewise publishes no note names.
        let snap = snapshot(&root).unwrap();
        assert!(!snap.index.contains("topic-a"), "{}", snap.index);
        assert_eq!(snap.notes.len(), 1, "listing still authoritative");
        cleanup(&root);
    }

    #[test]
    fn an_unverifiable_write_leaves_the_existing_index_untouched() {
        let root = temp_root("nogitkeep");
        write(&root, "topic-a", "# Alpha\nbody").unwrap();
        let index_path = dir(&root).join(INDEX_FILE);
        let before = fs::read_to_string(&index_path).unwrap();
        assert!(before.contains("topic-a"), "{before}");
        // Break verification, then write again: the note lands,
        // the previous index is byte-identical afterwards.
        fs::remove_dir_all(root.join(".git")).unwrap();
        let written = write(&root, "topic-b", "# Beta\nbody").unwrap();
        assert!(!written.index_written, "{written:?}");
        assert!(written.index_error.is_some(), "{written:?}");
        assert_eq!(fs::read_to_string(&index_path).unwrap(), before);
        assert_eq!(read(&root, "topic-b").unwrap().body, "# Beta\nbody\n");
        cleanup(&root);
    }

    #[test]
    fn an_unverifiable_delete_leaves_the_existing_index_untouched() {
        let root = temp_root("nogitdelete");
        write(&root, "topic-a", "# Alpha\nbody").unwrap();
        let index_path = dir(&root).join(INDEX_FILE);
        let before = fs::read_to_string(&index_path).unwrap();
        fs::remove_dir_all(root.join(".git")).unwrap();
        let deleted = delete(&root, "topic-a").unwrap();
        assert!(!deleted.index_written, "{deleted:?}");
        assert!(deleted.index_error.is_some(), "{deleted:?}");
        assert!(!deleted.index.contains("topic-a"), "{}", deleted.index);
        assert_eq!(fs::read_to_string(&index_path).unwrap(), before);
        assert!(list(&root).unwrap().is_empty());
        cleanup(&root);
    }

    #[test]
    fn a_non_utf8_note_does_not_block_others_and_can_be_repaired_or_deleted() {
        let root = temp_root("badutf8");
        write(&root, "topic-a", "one").unwrap();
        fs::write(dir(&root).join("broken.md"), [0xff, 0xfe, 0x00]).unwrap();

        // Listing skips the bad entry instead of failing wholesale.
        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].topic, "topic-a");
        // The hint still appears when good notes exist (without
        // leaking peer-supplied topic names into guidance).
        let h = hint(&root).unwrap();
        assert!(h.contains("Project knowledge"));
        assert!(!h.contains("`topic-a`"));

        // Other writes and deletes are not blocked by it.
        write(&root, "topic-b", "two").unwrap();
        assert_eq!(read(&root, "topic-a").unwrap().body, "one\n");

        // The bad note itself can be repaired by a write...
        let repaired = write(&root, "broken", "# Broken\nfixed").unwrap();
        assert!(!repaired.created);
        assert_eq!(read(&root, "broken").unwrap().body, "# Broken\nfixed\n");

        // ...or removed by a delete without ever being readable.
        fs::write(dir(&root).join("broken.md"), [0xff]).unwrap();
        let deleted = delete(&root, "broken").unwrap();
        assert_eq!(deleted.topic, "broken");
        assert!(!dir(&root).join("broken.md").exists());
        let listed = list(&root).unwrap();
        let topics: Vec<&str> = listed.iter().map(|n| n.topic.as_str()).collect();
        assert_eq!(topics, ["topic-a", "topic-b"]);
        cleanup(&root);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_note_does_not_block_others_and_can_be_repaired() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("unreadable");
        write(&root, "topic-a", "one").unwrap();
        let broken = dir(&root).join("broken.md");
        fs::write(&broken, "secret\n").unwrap();
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o000)).unwrap();

        // Listing and other writes skip the unreadable entry.
        assert_eq!(list(&root).unwrap().len(), 1);
        let written = write(&root, "topic-b", "two").unwrap();
        assert!(written.created);
        assert_eq!(read(&root, "topic-a").unwrap().body, "one\n");

        // A write to the broken topic itself replaces it (the
        // rename needs directory write access, not read access).
        let repaired = write(&root, "broken", "fixed").unwrap();
        assert!(!repaired.created);
        assert_eq!(read(&root, "broken").unwrap().body, "fixed\n");
        cleanup(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_notes_and_directories_are_refused_not_followed() {
        use std::os::unix::fs::symlink;

        let root = temp_root("symlinknote");
        let outside = temp_root("outside");
        let secret = outside.join("secret.md");
        fs::write(&secret, "outside the project\n").unwrap();
        write(&root, "topic-a", "one").unwrap();
        let link = dir(&root).join("topic-a.md");
        fs::remove_file(&link).unwrap();
        symlink(&secret, &link).unwrap();

        // Read refuses to follow the link out of the project...
        assert!(
            matches!(read(&root, "topic-a"), Err(KnowledgeError::UnsafePath(_))),
            "{:?}",
            read(&root, "topic-a")
        );
        // ...listings skip it instead of leaking its title...
        assert!(list(&root).unwrap().is_empty());
        // ...writes refuse rather than replacing through it...
        assert!(matches!(
            write(&root, "topic-a", "evil"),
            Err(KnowledgeError::UnsafePath(_))
        ));
        // ...and deletes refuse rather than unlinking through it.
        assert!(matches!(
            delete(&root, "topic-a"),
            Err(KnowledgeError::UnsafePath(_))
        ));
        assert_eq!(
            fs::read_to_string(&secret).unwrap(),
            "outside the project\n"
        );
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());

        // A symlinked knowledge directory refuses everything and
        // writes nothing into its target.
        let linked = temp_root("symlinkdir");
        // temp_root already made a real knowledge dir; replace it
        // with the link under test.
        fs::remove_dir(linked.join(".chaos/knowledge")).unwrap();
        symlink(&outside, linked.join(".chaos/knowledge")).unwrap();
        assert!(matches!(list(&linked), Err(KnowledgeError::UnsafePath(_))));
        assert!(matches!(
            write(&linked, "evil-topic", "evil"),
            Err(KnowledgeError::UnsafePath(_))
        ));
        assert!(matches!(
            read(&linked, "secret"),
            Err(KnowledgeError::UnsafePath(_))
        ));
        assert!(
            !outside.join("evil-topic.md").exists(),
            "nothing landed outside the project"
        );
        assert_eq!(
            fs::read_to_string(&secret).unwrap(),
            "outside the project\n"
        );

        cleanup(&root);
        cleanup(&outside);
        cleanup(&linked);
    }
}
