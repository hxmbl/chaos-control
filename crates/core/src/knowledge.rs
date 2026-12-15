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
//! shell access can still remove a stray link by hand.)
//!
//! One bad note does not block the rest: a hand-placed `.md` that
//! is unreadable, non-UTF-8, a directory, or a symlink is skipped
//! by listings and hints instead of failing them, and a regular
//! bad file can still be repaired (written over) or removed
//! (deleted) by topic through the tool — writes and deletes work
//! from a directory scan by name, not from reading every note.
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
/// Topics named in one orientation/refresh hint before "+N more".
const HINT_MAX_LISTED: usize = 10;

/// Where a project's notes live, relative to its root folder,
/// as shown to agents.
pub const KNOWLEDGE_DIR_LABEL: &str = ".chaos/knowledge";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteMeta {
    pub topic: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub topic: String,
    pub title: String,
    pub body: String,
}

impl Note {
    pub fn meta(&self) -> NoteMeta {
        NoteMeta {
            topic: self.topic.clone(),
            title: self.title.clone(),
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
            matches!(rest.next(), Some('1'..='9')) && rest.next().is_none()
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
/// listing topic is `guide.md`). To keep every returned topic
/// round-tripping, resolution checks an existing file for the
/// `.md`-stripped stem first (the historical reading of
/// `guide.md` as topic `guide`), then for the raw topic. A brand
/// new note uses the first candidate, so ordinary topics — with
/// or without a typed `.md` — keep their historical file.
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
}

fn scan_dir(dir: &Path) -> Result<Vec<Scanned>> {
    let entries = fs::read_dir(dir).map_err(|e| io(&format!("reading {}", dir.display()), e))?;
    let mut out = Vec::new();
    for entry in entries {
        // A single entry that fails mid-scan is skipped, not fatal.
        let Ok(entry) = entry else { continue };
        let file_name = entry.file_name().to_string_lossy().into_owned();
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
        });
    }
    out.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    Ok(out)
}

fn same_stem(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

/// The entry a stem names, by filesystem identity rather than by
/// hoping the filesystem agrees: an exact stem match wins;
/// otherwise a single case-insensitive match is that note (so
/// `read("alpha")` finds `Alpha.md` on a case-insensitive volume,
/// and writes/deletes land on the real file instead of reporting
/// `not_found` or duplicating the index). When several files
/// differ only by case (only possible on a case-sensitive volume)
/// and none matches exactly, there is no single identity to pick.
fn find_scanned<'a>(scanned: &'a [Scanned], stem: &str) -> Option<&'a Scanned> {
    if let Some(exact) = scanned.iter().find(|s| s.stem == stem) {
        return Some(exact);
    }
    let mut insensitive = scanned.iter().filter(|s| same_stem(&s.stem, stem));
    match (insensitive.next(), insensitive.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

fn resolve_scanned<'a>(scanned: &'a [Scanned], candidates: &[String]) -> Option<&'a Scanned> {
    candidates.iter().find_map(|c| find_scanned(scanned, c))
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
    Ok(entry.path.clone())
}

fn note_from(stem: String, body: String) -> Note {
    Note {
        title: title_of(&body, &stem),
        topic: stem,
        body,
    }
}

/// Read one note by topic. Topic resolution is by directory scan
/// (see [`topic_candidates`] and [`find_scanned`]), so a trailing
/// `.md`, a `.md`-ending topic, and case variants all find the
/// note that is actually filed. A symlinked note is refused, never
/// followed.
pub fn read(root: &Path, topic: &str) -> Result<Note> {
    let candidates = topic_candidates(topic)?;
    let Some(dir) = existing_dir(root)? else {
        return Err(KnowledgeError::NotFound(candidates[0].clone()));
    };
    let scanned = scan_dir(&dir)?;
    let Some(entry) = resolve_scanned(&scanned, &candidates) else {
        return Err(KnowledgeError::NotFound(candidates[0].clone()));
    };
    let path = verified_note_path(&dir, entry)?;
    if !entry.is_file {
        return Err(KnowledgeError::Io(format!(
            "reading {}: not a regular file",
            path.display()
        )));
    }
    match fs::read_to_string(&path) {
        Ok(body) => Ok(note_from(entry.stem.clone(), body)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(KnowledgeError::NotFound(entry.stem.clone()))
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
    let mut notes = Vec::new();
    for entry in scanned.iter().filter(|e| e.is_file && !e.is_symlink) {
        if entry.stem.eq_ignore_ascii_case("index") {
            continue;
        }
        let Ok(body) = fs::read_to_string(&entry.path) else {
            continue;
        };
        notes.push(note_from(entry.stem.clone(), body).meta());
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
            out.push_str(&format!("\n- `{}.md` — {}", note.topic, note.title));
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
/// the context-refresh instruction, naming what is filed when
/// anything is. `None` when there are no notes (or the directory
/// cannot be read — a knowledge hiccup must not break a session).
///
/// Topics only, never note titles: titles are peer-supplied file
/// contents, and this block lands inside session guidance, so a
/// title must not be able to phrase itself as an instruction. The
/// titles themselves stay available in `INDEX.md`, `chat_context`,
/// and the `chat_knowledge` listing, where they are data a reader
/// asked for.
pub fn hint(root: &Path) -> Option<String> {
    let snapshot = snapshot(root).ok()?;
    if snapshot.notes.is_empty() {
        return None;
    }
    let listed: Vec<String> = snapshot
        .notes
        .iter()
        .take(HINT_MAX_LISTED)
        .map(|n| format!("`{}`", n.topic))
        .collect();
    let more = snapshot.notes.len().saturating_sub(HINT_MAX_LISTED);
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    Some(format!(
        "Project knowledge (shared in git, survives context refreshes): `{KNOWLEDGE_DIR_LABEL}/` \
         holds one Markdown file per topic and its INDEX.md lists them — {} {}. \
         Read one with `chat_knowledge` (no topic lists them); edit or delete it \
         the same way, or directly as a peer file. Check there before \
         re-asking the human something a previous agent may have written down.",
        listed.join(", "),
        more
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
    let resolved = resolve_scanned(&scanned, &candidates);
    if let Some(entry) = resolved {
        verified_note_path(&dir, entry)?;
    }
    let (actual_stem, path, created) = match resolved {
        Some(entry) => (entry.stem.clone(), entry.path.clone(), !entry.is_file),
        None => {
            let stem = candidates[0].clone();
            let path = dir.join(format!("{stem}.md"));
            (stem, path, true)
        }
    };
    let mut stored = body.to_string();
    if !stored.ends_with('\n') {
        stored.push('\n');
    }
    let note = note_from(actual_stem.clone(), stored.clone());
    // Build the index before anything lands, from the current
    // (tolerant) listing plus this note: a directory-scan failure
    // then refuses the write cleanly instead of reporting an error
    // for a note that has in fact been written, while one bad note
    // no longer blocks the write. (Tool calls are serialised by
    // the core actor, so this listing cannot go stale mid-write; a
    // direct peer edit is picked up by the next write or in git.)
    let mut metas = list_in_dir(&dir)?;
    metas.retain(|meta| meta.topic != actual_stem);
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
    let Some(entry) = resolve_scanned(&scanned, &candidates) else {
        return Err(KnowledgeError::NotFound(candidates[0].clone()));
    };
    let path = verified_note_path(&dir, entry)?;
    if !entry.is_file {
        return Err(KnowledgeError::Io(format!(
            "removing {}: not a regular file",
            path.display()
        )));
    }
    let actual_stem = entry.stem.clone();
    // Build the index before anything is removed, for the same
    // clean-refusal reason as `write`.
    let mut metas = list_in_dir(&dir)?;
    metas.retain(|meta| meta.topic != actual_stem);
    let index = index_text(&metas);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(KnowledgeError::NotFound(actual_stem));
        }
        Err(e) => return Err(io(&format!("removing {}", path.display()), e)),
    }
    // Best effort, as in `write`: the deletion has landed and the
    // returned index is generated in memory either way.
    let index_written = atomic_write(&dir.join(INDEX_FILE), &index).is_ok();
    Ok(Deleted {
        topic: actual_stem,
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
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "note".to_string());
    loop {
        let tmp = dir.join(format!(
            ".tmp-{name}-{}-{}",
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
        // shorter file; once both files exist, the stripped
        // reading wins for `guide.md` and the double-suffixed note
        // stays reachable by its own full topic.
        write(&root, "guide", "# Guide\nshorter").unwrap();
        assert_eq!(read(&root, "guide.md").unwrap().topic, "guide");
        assert_eq!(read(&root, "guide.md.md").unwrap().topic, "guide.md");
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
        assert!(hint.contains("`topic-a`"), "{hint}");
        // Titles are peer-supplied content and must not be phrased
        // into session guidance; topics are enough to find the note.
        assert!(!hint.contains("Alpha"), "{hint}");
        assert!(hint.contains("chat_knowledge"), "{hint}");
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
        // The hint still appears for the good notes.
        assert!(hint(&root).unwrap().contains("`topic-a`"));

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
