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
//! Two agents editing at once: chat tool calls run serially through
//! the core actor, and on top of that every write is optimistic —
//! the caller names the `base_version` of the contents it based its
//! edit on (see [`version_of`]) and a mismatch refuses the write,
//! reporting the current version and writing nothing. Creating a
//! note passes no base version and refuses if the topic appeared in
//! the meantime. The note is written atomically (temp file in the
//! same directory, then rename) and `INDEX.md` is regenerated on
//! each write, so readers never see a
//! half-written note and tool writes never leave a stale index. A
//! human editing files directly bypasses the actor, but the next
//! tool write still catches the change through the version check.
//!
//! `.chaos/` is git-excluded by default (see `ARCHITECTURE.md`), so
//! notes are local to this project folder on this machine — the
//! standing `project.toml` has — unless a file is deliberately
//! tracked.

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
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub topic: String,
    pub title: String,
    pub version: String,
    pub body: String,
}

impl Note {
    pub fn meta(&self) -> NoteMeta {
        NoteMeta {
            topic: self.topic.clone(),
            title: self.title.clone(),
            version: self.version.clone(),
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
    /// An optimistic-concurrency refusal; nothing was written.
    Conflict {
        topic: String,
        current_version: Option<String>,
        had_base: bool,
    },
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
            KnowledgeError::Conflict {
                topic,
                current_version: Some(version),
                had_base: true,
            } => write!(
                f,
                "conflict: \"{topic}\" changed since you read it (current version {version}); \
                 re-read it with chat_knowledge and retry — nothing was written"
            ),
            KnowledgeError::Conflict {
                topic,
                current_version: Some(version),
                had_base: false,
            } => write!(
                f,
                "conflict: \"{topic}\" already exists (version {version}); read it first and \
                 pass its base_version to overwrite — nothing was written"
            ),
            KnowledgeError::Conflict { topic, .. } => write!(
                f,
                "conflict: \"{topic}\" no longer exists; re-list with chat_knowledge — \
                 nothing was written"
            ),
            KnowledgeError::Io(message) => write!(f, "knowledge store error: {message}"),
        }
    }
}

impl std::error::Error for KnowledgeError {}

pub type Result<T> = std::result::Result<T, KnowledgeError>;

fn io(context: &str, e: std::io::Error) -> KnowledgeError {
    KnowledgeError::Io(format!("{context}: {e}"))
}

/// A note's version token: a hash of its exact contents, so a writer
/// can name the text its edit was based on. FNV-1a, not a security
/// hash — it only has to notice a change.
pub fn version_of(body: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in body.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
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

/// A topic as a single safe file stem: trimmed, one trailing `.md`
/// dropped, no separators or control characters. Case is kept, so
/// a hand-placed `My Note.md` is listable and readable by its exact
/// stem.
fn stem_of(topic: &str) -> Result<String> {
    let trimmed = topic.trim();
    let stem = trimmed
        .strip_suffix(".md")
        .or_else(|| trimmed.strip_suffix(".MD"))
        .unwrap_or(trimmed);
    let invalid = || {
        KnowledgeError::InvalidTopic(format!(
            "invalid topic \"{topic}\": use a single file name of at most {MAX_TOPIC_CHARS} \
             characters, with no '/', '\\\\' or '..'"
        ))
    };
    if stem.is_empty()
        || stem.chars().count() > MAX_TOPIC_CHARS
        || stem == "."
        || stem == ".."
        || stem.contains('/')
        || stem.contains('\\')
        || stem.chars().any(|c| c.is_control())
    {
        return Err(invalid());
    }
    if stem.eq_ignore_ascii_case("index") {
        return Err(KnowledgeError::ReservedTopic);
    }
    Ok(stem.to_string())
}

/// A topic a tool write may create or replace: lowercase slug only,
/// so tool-made file names stay portable and linkable from the index.
fn slug_stem(topic: &str) -> Result<String> {
    let stem = stem_of(topic)?;
    let slug = stem
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && stem
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if !slug {
        return Err(KnowledgeError::InvalidTopic(format!(
            "invalid topic \"{topic}\": tool-written topics are slugs — lowercase letters, \
             digits, '-' and '_', starting with a letter or digit, at most {MAX_TOPIC_CHARS} \
             characters"
        )));
    }
    Ok(stem)
}

fn file_for(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.md"))
}

fn note_from(stem: String, body: String) -> Note {
    Note {
        title: title_of(&body, &stem),
        version: version_of(&body),
        topic: stem,
        body,
    }
}

/// Read one note by topic (a trailing `.md` is accepted).
pub fn read(root: &Path, topic: &str) -> Result<Note> {
    let stem = stem_of(topic)?;
    let path = file_for(&dir(root), &stem);
    match fs::read_to_string(&path) {
        Ok(body) => Ok(note_from(stem, body)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(KnowledgeError::NotFound(stem)),
        Err(e) => Err(io(&format!("reading {}", path.display()), e)),
    }
}

/// Every note in the directory, sorted by topic. A missing directory
/// is an empty knowledge base, not an error.
pub fn list(root: &Path) -> Result<Vec<NoteMeta>> {
    let dir = dir(root);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io(&format!("reading {}", dir.display()), e)),
    };
    let mut notes = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| io("reading the knowledge directory", e))?;
        let path = entry.path();
        if !path.is_file() || !path.extension().is_some_and(|ext| ext == "md") {
            continue;
        }
        let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        if stem.eq_ignore_ascii_case("index") {
            continue;
        }
        let body =
            fs::read_to_string(&path).map_err(|e| io(&format!("reading {}", path.display()), e))?;
        notes.push(note_from(stem, body).meta());
    }
    notes.sort_by(|a, b| a.topic.cmp(&b.topic));
    Ok(notes)
}

/// The generated `INDEX.md` text for a listing: one short line per
/// topic. Regenerated on every tool write; hand edits to the file
/// are overwritten by the next write.
pub fn index_text(notes: &[NoteMeta]) -> String {
    let mut out = String::from(
        "# Project knowledge\n\n\
         One Markdown file per topic in `.chaos/knowledge/`. This index is \
         generated — update notes with `chat_knowledge`, not this file.\n",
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
pub fn hint(root: &Path) -> Option<String> {
    let snapshot = snapshot(root).ok()?;
    if snapshot.notes.is_empty() {
        return None;
    }
    let listed: Vec<String> = snapshot
        .notes
        .iter()
        .take(HINT_MAX_LISTED)
        .map(|n| format!("`{}` ({})", n.topic, n.title))
        .collect();
    let more = snapshot.notes.len().saturating_sub(HINT_MAX_LISTED);
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    Some(format!(
        "Project knowledge (persistent, survives context refreshes): `{KNOWLEDGE_DIR_LABEL}/` \
         holds one Markdown file per topic and its INDEX.md lists them — {} {}. \
         Read one with `chat_knowledge` (no topic lists them) and update it the same way, \
         passing `base_version` from your last read to overwrite. Check there before \
         re-asking the human something a previous agent may have written down.",
        listed.join(", "),
        more
    ))
}

/// Write one note atomically and regenerate `INDEX.md`.
///
/// `base_version` is the version of the contents the caller based
/// its edit on: required to overwrite (pass the value `read`
/// returned), and must be `None` to create. A mismatch is a
/// [`KnowledgeError::Conflict`] and nothing is written.
pub fn write(root: &Path, topic: &str, body: &str, base_version: Option<&str>) -> Result<Written> {
    let stem = slug_stem(topic)?;
    if body.trim().is_empty() {
        return Err(KnowledgeError::EmptyBody);
    }
    let chars = body.chars().count();
    if chars > MAX_BODY_CHARS {
        return Err(KnowledgeError::TooLarge { chars });
    }
    let dir = dir(root);
    fs::create_dir_all(&dir).map_err(|e| io(&format!("creating {}", dir.display()), e))?;
    let path = file_for(&dir, &stem);
    let existing = match fs::read_to_string(&path) {
        Ok(body) => Some(body),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io(&format!("reading {}", path.display()), e)),
    };
    let created = existing.is_none();
    match (&existing, base_version) {
        (None, None) => {}
        (Some(current), Some(base)) if version_of(current) == base => {}
        (Some(current), Some(_)) => {
            return Err(KnowledgeError::Conflict {
                topic: stem,
                current_version: Some(version_of(current)),
                had_base: true,
            });
        }
        (Some(current), None) => {
            return Err(KnowledgeError::Conflict {
                topic: stem,
                current_version: Some(version_of(current)),
                had_base: false,
            });
        }
        (None, Some(_)) => {
            return Err(KnowledgeError::Conflict {
                topic: stem,
                current_version: None,
                had_base: true,
            });
        }
    }
    let mut stored = body.to_string();
    if !stored.ends_with('\n') {
        stored.push('\n');
    }
    let note = note_from(stem, stored.clone());
    // Build the index before anything lands, from the current
    // listing plus this note: a listing failure then refuses the
    // write cleanly instead of reporting an error for a note that
    // has in fact been written. (Tool calls are serialised by the
    // core actor, so this listing cannot go stale mid-write; a
    // direct human edit is picked up by the next write.)
    let mut metas = list(root)?;
    metas.retain(|meta| meta.topic != note.topic);
    metas.push(note.meta());
    metas.sort_by(|a, b| a.topic.cmp(&b.topic));
    let index = index_text(&metas);
    atomic_write(&path, &stored)?;
    // Best effort: the note above is committed and the returned
    // index text is generated in memory either way. A failed index
    // write (INDEX.md replaced by a directory, say) must not make
    // the caller retry a write that has in fact landed — the next
    // successful write regenerates the file.
    let _ = atomic_write(&dir.join(INDEX_FILE), &index);
    Ok(Written {
        note,
        created,
        index,
    })
}

/// Write `contents` to `path` by temp file in the same directory
/// plus rename, so a reader only ever sees the old or the new file.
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
            None,
        )
        .unwrap();
        assert!(written.created);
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
    fn overwrite_needs_the_base_version_it_was_based_on() {
        let root = temp_root("conflict");
        let first = write(&root, "topic-a", "one", None).unwrap();
        // No base version: refused, and the note is untouched.
        let err = write(&root, "topic-a", "two", None).unwrap_err();
        assert!(matches!(
            err,
            KnowledgeError::Conflict {
                current_version: Some(_),
                had_base: false,
                ..
            }
        ));
        assert!(err.to_string().contains("already exists"), "{err}");
        // Stale base version: refused the same way.
        let err = write(&root, "topic-a", "two", Some("deadbeefdeadbeef")).unwrap_err();
        assert!(
            err.to_string().contains("changed since you read it"),
            "{err}"
        );
        assert_eq!(read(&root, "topic-a").unwrap().body, "one\n");

        // The current base version overwrites.
        let second = write(&root, "topic-a", "two", Some(&first.note.version)).unwrap();
        assert!(!second.created);
        assert_ne!(second.note.version, first.note.version);
        assert_eq!(read(&root, "topic-a").unwrap().body, "two\n");

        // A base version for a note that is not there is a conflict too.
        let err = write(&root, "topic-b", "x", Some(&second.note.version)).unwrap_err();
        assert!(err.to_string().contains("no longer exists"), "{err}");
        assert!(read(&root, "topic-b").is_err());
        cleanup(&root);
    }

    #[test]
    fn topics_are_validated_and_index_is_reserved() {
        let root = temp_root("topics");
        for bad in ["../escape", "a/b", "a\\b", "", "  ", ".", ".."] {
            assert!(
                matches!(read(&root, bad), Err(KnowledgeError::InvalidTopic(_))),
                "{bad:?} should be invalid"
            );
        }
        assert!(matches!(
            read(&root, "index"),
            Err(KnowledgeError::ReservedTopic)
        ));
        // Tool writes take slugs only.
        for bad in ["My Note", "Upper", "-leading-dash", "has space"] {
            assert!(
                matches!(
                    write(&root, bad, "body", None),
                    Err(KnowledgeError::InvalidTopic(_))
                ),
                "{bad:?} should be refused for writing"
            );
        }
        // Nothing escaped the knowledge directory.
        assert!(!root.join("escape.md").exists());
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
            write(&root, "topic-a", "  \n ", None),
            Err(KnowledgeError::EmptyBody)
        ));
        let big = "x".repeat(MAX_BODY_CHARS + 1);
        assert!(matches!(
            write(&root, "topic-a", &big, None),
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
        write(&root, "topic-a", "# Alpha\nbody", None).unwrap();
        let hint = hint(&root).expect("a hint once a note exists");
        assert!(hint.contains("`topic-a` (Alpha)"), "{hint}");
        assert!(hint.contains("chat_knowledge"), "{hint}");
        cleanup(&root);
    }

    #[test]
    fn writes_leave_no_temp_files_and_regenerate_the_index() {
        let root = temp_root("atomic");
        write(&root, "topic-a", "one", None).unwrap();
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
        write(&root, "topic-b", "two", None).unwrap();
        let index = fs::read_to_string(dir(&root).join(INDEX_FILE)).unwrap();
        assert!(
            index.contains("topic-a") && index.contains("topic-b"),
            "{index}"
        );
        cleanup(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_listing_failure_refuses_before_anything_lands() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("listfails");
        write(&root, "topic-a", "one", None).unwrap();
        // An unreadable hand-placed note makes listing fail.
        let broken = dir(&root).join("broken.md");
        fs::write(&broken, "secret\n").unwrap();
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o000)).unwrap();

        let err = write(&root, "topic-b", "two", None).unwrap_err();
        assert!(matches!(err, KnowledgeError::Io(_)), "{err}");
        // Nothing landed: no topic-b file, topic-a untouched.
        assert!(!dir(&root).join("topic-b.md").exists());
        assert_eq!(read(&root, "topic-a").unwrap().body, "one\n");

        fs::set_permissions(&broken, fs::Permissions::from_mode(0o644)).unwrap();
        cleanup(&root);
    }
}
