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
//! `INDEX.md` regeneration is best-effort and advisory: it is
//! attempted on each write/delete, but if that write fails the note
//! itself has still landed, the result reports `index_written:
//! false`, and the next successful write rebuilds the file. The
//! tool listing (not the on-disk index) is authoritative.
//!
//! Containment: the tool never follows a symlinked `.chaos/` or
//! `knowledge/` directory, nor a symlinked note. The knowledge
//! directory must resolve to exactly `<project>/.chaos/knowledge`
//! under the canonical project root, and a note must resolve to a
//! plain file directly inside it; anything else is refused rather
//! than read, written, or deleted through the link. (A peer with
//! shell access can still remove a stray link by hand.) The
//! directory and the note's identity are also re-verified
//! immediately before a read opens the file (reads go through the
//! opened handle) and before a write/delete mutates it, so a swap
//! that lands while a call is building its listing is refused
//! instead of being followed through the path. A peer with direct
//! filesystem access can still edit files between calls, exactly
//! as with any peer file.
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

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The generated index file inside the knowledge directory.
pub const INDEX_FILE: &str = "INDEX.md";
/// How much of the generated index `chat_context` carries.
pub const INDEX_PREVIEW_CHARS: usize = 4_000;
/// The largest note a tool write accepts, in characters.
pub const MAX_BODY_CHARS: usize = 32_000;
const MAX_TOPIC_CHARS: usize = 64;

/// Where a project's notes live, relative to its root folder,
/// as shown to agents.
pub const KNOWLEDGE_DIR_LABEL: &str = ".chaos/knowledge";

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
}

/// The result of a successful delete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deleted {
    pub topic: String,
    pub index: String,
    /// Whether the advisory `INDEX.md` regeneration also landed
    /// (see [`Written::index_written`]).
    pub index_written: bool,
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
        let mut changed = false;
        for i in 0..scanned.len() {
            if ids[i] == scanned[i].file_name {
                continue;
            }
            // Promote this entry to its full file name when its
            // stem identity would not select it uniquely: another
            // file shares the stem (case-insensitively), another
            // file's stem-id is the same string, or this stem is
            // itself another file's name (the `guide.md` stem of
            // `guide.md.md` beside the file `guide.md`).
            let collides = scanned.iter().enumerate().any(|(j, s)| {
                j != i
                    && (same_stem(&s.stem, &scanned[i].stem)
                        || ids[j] == ids[i]
                        || same_stem(&s.file_name, &ids[i]))
            });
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

/// The entry a topic names, by staged filesystem identity.
///
/// Exact readings come before case-insensitive ones, and the raw
/// topic before its `.md`-stripped reading, so a listed topic
/// always selects its own note: `guide.md` is the file
/// `guide.md` when that file exists (exact file name), the stem
/// of `guide.md.md` when it doesn't (exact stem), and the
/// stripped stem only when neither matches — while a bare
/// `guide` matching both `guide.md` and `guide.MD` stems is an
/// ambiguous error, not a pick. Case-insensitive stages exist
/// for case-insensitive volumes (`alpha` finds the filed
/// `Alpha.md`) and likewise refuse to choose among several
/// case-only variants. Returns the index into `scanned`.
fn resolve_index(scanned: &[Scanned], topic: &str) -> Result<Option<usize>> {
    let trimmed = topic.trim();
    let stripped = strip_md_suffix(trimmed);
    let picks = |pred: &dyn Fn(&Scanned) -> bool| -> Vec<usize> {
        scanned
            .iter()
            .enumerate()
            .filter(|(_, s)| pred(s))
            .map(|(i, _)| i)
            .collect()
    };
    let stages: Vec<Vec<usize>> = vec![
        picks(&|s: &Scanned| s.file_name == trimmed),
        picks(&|s: &Scanned| s.stem == trimmed),
        match stripped {
            Some(stem) => picks(&|s: &Scanned| s.stem == stem),
            None => Vec::new(),
        },
        picks(&|s: &Scanned| same_stem(&s.file_name, trimmed)),
        picks(&|s: &Scanned| same_stem(&s.stem, trimmed)),
        match stripped {
            Some(stem) => picks(&|s: &Scanned| same_stem(&s.stem, stem)),
            None => Vec::new(),
        },
    ];
    for stage in stages {
        if let Some(index) = pick_stage(trimmed, scanned, stage)? {
            return Ok(Some(index));
        }
    }
    Ok(None)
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

/// Read at most `max_bytes` of a file for metadata extraction
/// (title). Bounded so a large hand-placed note does not make
/// every `chat_context` / hint read it whole on the core actor.
/// Non-UTF-8 is treated as unreadable (the note is skipped by
/// listings, same as before).
fn read_prefix(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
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
    // If we cut mid-codepoint, trim to a valid UTF-8 boundary.
    if read == max_bytes {
        while !buf.is_empty() && std::str::from_utf8(&buf).is_err() {
            buf.pop();
        }
    }
    String::from_utf8(buf)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "not utf-8"))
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
    match fs::read_to_string(&path) {
        Ok(body) => Ok(note_from(identity, entry.file_name.clone(), body)),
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
        if !entry.is_file || entry.is_symlink {
            continue;
        }
        if entry.stem.eq_ignore_ascii_case("index") {
            continue;
        }
        let Ok(path) = verified_note_path(dir, entry) else {
            continue;
        };
        let Ok(prefix) = read_prefix(&path, META_READ_BYTES) else {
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

/// The generated `INDEX.md` text for a listing: one short line per
/// topic. Regenerated (best effort) on every tool write/delete;
/// hand edits to the file are overwritten by the next write.
pub fn index_text(notes: &[NoteMeta]) -> String {
    let mut out = String::from(
        "# Project knowledge\n\n\
         Shared peer knowledge in `.chaos/knowledge/`, committed with the repo. \
         One Markdown file per topic; recommended shape: `# Title`, then \
         Context / Facts / Decisions / Sources as needed. This index is \
         generated — update notes with `chat_knowledge` or by editing files, \
         not this file. It is advisory: regenerated best-effort on each \
         write/delete, so a failure there never blocks the note itself; \
         the `chat_knowledge` listing is authoritative.\n",
    );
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

/// The listing plus its generated index, for readers.
pub fn snapshot(root: &Path) -> Result<Snapshot> {
    let notes = list(root)?;
    let index = index_text(&notes);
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
    let snapshot = snapshot(root).ok()?;
    if snapshot.notes.is_empty() {
        return None;
    }
    let count = snapshot.notes.len();
    let noun = if count == 1 { "note" } else { "notes" };
    Some(format!(
        "Project knowledge (shared in git, survives context refreshes): `{KNOWLEDGE_DIR_LABEL}/` \
         holds {count} {noun} (one Markdown file per topic) and an INDEX.md. \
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
    let resolved = resolve_index(&scanned, topic)?;
    let verified_existing = resolved
        .map(|index| {
            let entry = &scanned[index];
            verified_note_path(&dir, entry).map(|p| (index, entry, p))
        })
        .transpose()?;
    let (actual_topic, file_name, path, created) = match verified_existing {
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
            (stem, file_name, path, true)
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
    metas.push(note.meta());
    metas.sort_by(|a, b| a.topic.cmp(&b.topic));
    let index = index_text(&metas);
    atomic_write(&path, &stored)?;
    // Best effort: the note above is committed and the returned
    // index text is generated in memory either way. A failed index
    // write (INDEX.md replaced by a directory, say) must not make
    // the caller retry a write that has in fact landed — the next
    // successful write regenerates the file — but it is reported
    // via `index_written` instead of passing silently.
    let index_written = atomic_write(&dir.join(INDEX_FILE), &index).is_ok();
    Ok(Written {
        note,
        created,
        index,
        index_written,
    })
}

/// Delete one note and regenerate `INDEX.md` (best effort; see
/// [`Deleted::index_written`]), like removing the file directly.
/// A missing topic is `not_found`. Works by directory scan, so an
/// unreadable or non-UTF-8 note can be removed through the tool;
/// a symlinked note is refused, never followed or removed through.
pub fn delete(root: &Path, topic: &str) -> Result<Deleted> {
    let candidates = topic_candidates(topic)?;
    let Some(dir) = existing_dir(root)? else {
        return Err(KnowledgeError::NotFound(candidates[0].clone()));
    };
    let scanned = scan_dir(&dir)?;
    let Some(index) = resolve_index(&scanned, topic)? else {
        return Err(KnowledgeError::NotFound(candidates[0].clone()));
    };
    let entry = &scanned[index];
    let path = verified_note_path(&dir, entry)?;
    let actual_topic = listed_topics(&scanned)[index].clone();
    // Build the index before anything is removed, for the same
    // clean-refusal reason as `write`.
    let mut metas = list_in_dir(&dir)?;
    metas.retain(|meta| meta.topic != actual_topic && meta.file_name != entry.file_name);
    let index = index_text(&metas);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(KnowledgeError::NotFound(actual_topic));
        }
        Err(e) => return Err(io(&format!("removing {}", path.display()), e)),
    }
    // Best effort, as in `write`: the deletion has landed and the
    // returned index is generated in memory either way.
    let index_written = atomic_write(&dir.join(INDEX_FILE), &index).is_ok();
    Ok(Deleted {
        topic: actual_topic,
        index,
        index_written,
    })
}

/// Write `contents` to `path` by temp file in the same directory
/// plus rename, so a reader only ever sees the old or the new file.
/// Renaming over a symlink replaces the link itself, never its
/// target; callers additionally refuse symlinked notes up front.
fn atomic_write(path: &Path, contents: &str) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    loop {
        let tmp = dir.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io(&format!("creating {}", tmp.display()), e)),
        };
        let written = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(io(&format!("writing {}", tmp.display()), e));
        }
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(io(&format!("renaming {} into place", tmp.display()), e));
        }
        return Ok(());
    }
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
        assert_eq!(written.note.topic, "guide.md");
        assert!(dir(&root).join("guide.md.md").is_file());
        assert_eq!(read(&root, "guide.md").unwrap(), written.note);
        assert_eq!(read(&root, "guide.md.md").unwrap(), written.note);
        assert_eq!(
            list(&root).unwrap()[0].topic,
            "guide.md",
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
        // ...and so does a delete.
        let deleted = delete(&root, "aLpHa").unwrap();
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
        cleanup(&root);
    }

    #[test]
    fn writes_leave_no_temp_files_and_regenerate_the_index() {
        let root = temp_root("atomic");
        write(&root, "topic-a", "one").unwrap();
        let leftovers: Vec<String> = fs::read_dir(dir(&root))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".tmp-"))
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
            written.index.contains("topic-b"),
            "the returned index is still generated in memory: {}",
            written.index
        );
        assert_eq!(read(&root, "topic-b").unwrap().body, "two\n");

        let deleted = delete(&root, "topic-b").unwrap();
        assert!(!deleted.index_written);
        assert!(matches!(
            read(&root, "topic-b"),
            Err(KnowledgeError::NotFound(_))
        ));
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
