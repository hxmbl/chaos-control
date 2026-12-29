//! Agent-chosen git worktrees (STRM-692).
//!
//! One worktree per agent x channel inside the project folder at
//! `.chaos/worktrees/<encoded-handle>-<channel-id>` — `.chaos/` is
//! already git-excluded in the main checkout, so worktrees never show
//! up as untracked noise there — on branch
//! `chaos/<encoded-handle>-<channel-id>`, clean from the main
//! checkout's HEAD at creation. Parallel agents (and one agent in two
//! channels) get physically separate checkouts: collisions become
//! impossible by construction, while agents who decline a worktree
//! keep sharing the main checkout as before.
//!
//! This module only runs git. Callers run it off the core actor (the
//! host's `spawn_blocking` path) — every git subprocess here is
//! time-bounded so a waiting hook cannot hang a caller forever, and
//! output goes to private capture files rather than pipes so a hook
//! descendant that inherits the descriptor cannot outlive the deadline
//! by keeping a reader blocked. Each subprocess also leads its own
//! process group, so a timeout or a post-spawn error stops git and its
//! hooks together instead of leaving a hook running past the deadline
//! (#167 review, STRM-914).
//!
//! Safety is deliberately conservative: repository-location variables
//! are scrubbed from the environment, an existing checkout is only
//! reused after proving it is this agent x channel's worktree of this
//! repository on the expected branch, and removal refuses tracked
//! edits hidden by assume-unchanged/skip-worktree as well as ordinary
//! dirty state. The branch is always kept.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::types::ChannelId;

/// Upper bound for any single git subprocess. `worktree add` waits
/// for the repository's `post-checkout` hook, so an unbounded wait
/// could hang on a slow or interactive hook.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Inherited variables that can make `git -C dir` operate on a
/// different repository (or index/worktree) than `dir` names. They are
/// removed from every subprocess environment.
const GIT_LOCATION_ENV: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
];

/// The outcome of [`ensure`]: the worktree's path and branch, and
/// whether this call created it (false when an existing worktree was
/// reused as-is).
#[derive(Debug)]
pub struct Ensured {
    pub path: PathBuf,
    pub branch: String,
    pub created: bool,
}

/// A `git` command rooted at `dir` with repository-location variables
/// removed, so `-C` cannot be overridden by the caller's environment.
fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).stdin(Stdio::null());
    for var in GIT_LOCATION_ENV {
        cmd.env_remove(var);
    }
    cmd
}

/// A private capture file for a git subprocess's output. Files rather
/// than pipes: a hook descendant that inherits the descriptor can never
/// keep a reader thread alive after the deadline, because there is no
/// reader waiting on EOF — the file is read once the child is reaped.
struct Capture {
    path: PathBuf,
    file: File,
}

impl Capture {
    fn new() -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        loop {
            let path = dir.join(format!(
                "chaos-git-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut options = OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(file) => return Ok(Self { path, file }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("could not create a git output file: {e}")),
            }
        }
    }

    fn contents(&mut self) -> Result<Vec<u8>, String> {
        self.file
            .seek(SeekFrom::Start(0))
            .and_then(|_| {
                let mut buf = Vec::new();
                self.file.read_to_end(&mut buf).map(|_| buf)
            })
            .map_err(|e| format!("could not read git output: {e}"))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Stops a spawned git process and its whole process group — its
/// hooks and their descendants — then reaps it. On unix the child
/// leads its own group (see the `process_group(0)` at spawn), so the
/// group id is the child's pid and a negative-pid signal reaches the
/// whole tree; the group can outlive its leader (git can die while a
/// hook still runs), so the group is signalled even if the child has
/// already exited — ESRCH just means nothing is left. On other
/// platforms only the direct child can be stopped.
fn stop_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The byte-exact core of the git runner: raw stdout bytes on
/// success. Filename-carrying listings (`ls-files -z`) are not valid
/// UTF-8 in general, so callers that handle filenames use this
/// instead of the lossy string wrappers (#167 review, STRM-914).
fn git_raw<S: AsRef<OsStr>>(
    dir: &Path,
    args: &[S],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let joined = args
        .iter()
        .map(|arg| arg.as_ref().to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = Capture::new()?;
    let mut err = Capture::new()?;
    let stdout = out
        .file
        .try_clone()
        .map_err(|e| format!("could not capture git stdout: {e}"))?;
    let stderr = err
        .file
        .try_clone()
        .map_err(|e| format!("could not capture git stderr: {e}"))?;
    let mut cmd = git_command(dir);
    cmd.args(args)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    // Lead a new process group so that a timeout or a post-spawn
    // error can stop git AND its post-checkout hook together: killing
    // only the git process leaves the hook running, and a retry could
    // overlap the original hook (#167 review, STRM-914).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not run git: {e}"))?;
    if let Some(data) = input {
        // An error after spawning must not leak the process tree (or
        // leave a zombie): stop git and its hooks before reporting.
        let write_result = (|| -> Result<(), String> {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "could not open git stdin".to_string())?;
            stdin
                .write_all(data)
                .map_err(|e| format!("could not write to git: {e}"))?;
            Ok(())
            // Dropping closes stdin, so git sees EOF.
        })();
        if let Err(e) = write_result {
            stop_process_tree(&mut child);
            return Err(e);
        }
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    stop_process_tree(&mut child);
                    return Err(format!(
                        "git {joined} timed out after {}s",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                stop_process_tree(&mut child);
                return Err(format!("could not run git: {e}"));
            }
        }
    };
    let out = out.contents()?;
    let err = err.contents()?;
    if status.success() {
        Ok(out)
    } else {
        let stderr = String::from_utf8_lossy(&err);
        Err(format!("git {joined} failed: {}", stderr.trim()))
    }
}

/// Runs git with an optional stdin payload. Output goes to capture
/// files, so a child (or a hook descendant) holding the write end open
/// cannot extend the caller's wait past [`GIT_TIMEOUT`]; a timed-out
/// child and its process group are killed and nothing is read back.
/// The output is lossy UTF-8 — fine for status text, not for
/// filenames; filename-carrying output uses [`git_raw`].
fn git_input(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Result<String, String> {
    git_input_timeout(dir, args, input, GIT_TIMEOUT)
}

/// [`git_input`] with an explicit deadline, so tests can exercise the
/// timeout path without waiting out [`GIT_TIMEOUT`].
fn git_input_timeout(
    dir: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<String, String> {
    let out = git_raw(dir, args, input, timeout)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_input(dir, args, None)
}

/// Whether local git can see the claim's `branch` (or a squash/merge commit
/// naming the PR number in `pr`) on the repository's default branch
/// (STRM-1079). Offline only: never asks a provider or network; false when
/// local git cannot tell, so a merge is never invented.
pub fn merged_on_default(root: &Path, branch: Option<&str>, pr: Option<&str>) -> bool {
    if !root.is_dir() {
        return false;
    }
    let default = git(
        root,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .ok()
    .and_then(|s| s.trim().strip_prefix("origin/").map(str::to_string))
    .or_else(|| {
        ["main", "master"]
            .into_iter()
            .find(|b| {
                git(
                    root,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{b}^{{commit}}"),
                    ],
                )
                .is_ok()
            })
            .map(str::to_string)
    });
    let Some(default) = default else {
        return false;
    };
    if let Some(branch) = branch.map(str::trim).filter(|b| !b.is_empty()) {
        let branch = branch.strip_prefix("origin/").unwrap_or(branch);
        if git(root, &["merge-base", "--is-ancestor", branch, &default]).is_ok() {
            return true;
        }
    }
    if let Some(number) = pr.and_then(pr_number) {
        let grep = format!("(#{number})");
        if let Ok(out) = git(
            root,
            &[
                "log",
                "--format=%H",
                "--fixed-strings",
                "--grep",
                &grep,
                &default,
                "-1",
            ],
        ) && !out.trim().is_empty()
        {
            return true;
        }
    }
    false
}

/// The trailing number of a PR reference ("#241", "PR 241", a GitHub PR URL).
fn pr_number(pr: &str) -> Option<String> {
    let trimmed = pr.trim().trim_end_matches('/');
    let digits: String = trimmed
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    (!digits.is_empty()).then_some(digits)
}

/// [`git`] returning raw stdout bytes, for listings that carry
/// filenames (#167 review, STRM-914).
fn git_bytes<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Vec<u8>, String> {
    git_raw(dir, args, None, GIT_TIMEOUT)
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(path).map_err(|e| format!("could not resolve {}: {e}", path.display()))
}

fn common_git_dir(dir: &Path) -> Result<PathBuf, String> {
    let out = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    canonical(Path::new(out.trim()))
}

/// Proves `path` is one of this root's `.chaos/worktrees` checkouts of
/// the same repository, at the top of that checkout, and (when given)
/// on `branch`. Reuse and removal both refuse anything else.
fn verify_worktree(root: &Path, path: &Path, branch: Option<&str>) -> Result<(), String> {
    let root = canonical(root)?;
    let path = canonical(path)?;
    let allowed = root.join(".chaos").join("worktrees");
    if path == allowed || !path.starts_with(&allowed) {
        return Err(format!(
            "{} is not inside {}",
            path.display(),
            allowed.display()
        ));
    }
    if common_git_dir(&path)? != common_git_dir(&root)? {
        return Err(format!(
            "{} is a worktree of a different repository than {}",
            path.display(),
            root.display()
        ));
    }
    let top = git(&path, &["rev-parse", "--show-toplevel"])?;
    if canonical(Path::new(top.trim()))? != path {
        return Err(format!("{} is not the top of its checkout", path.display()));
    }
    if let Some(branch) = branch {
        let head = git(&path, &["symbolic-ref", "HEAD"])
            .map_err(|_| format!("{} is on a detached HEAD, not {branch}", path.display()))?;
        let expected = format!("refs/heads/{branch}");
        if head.trim() != expected {
            return Err(format!(
                "{} is on {}, expected {branch}",
                path.display(),
                head.trim()
            ));
        }
    }
    Ok(())
}

/// The platform-exact path for a raw git filename (the bytes git
/// stores, as printed by `ls-files -z`). Unix paths are byte strings,
/// so the name round-trips exactly; on platforms that need UTF-8, a
/// name that is not valid UTF-8 is refused rather than approximated —
/// removal must never act on a mangled path (#167 review, STRM-914).
#[cfg(unix)]
fn os_str_from_bytes(bytes: &[u8]) -> Result<&OsStr, String> {
    use std::os::unix::ffi::OsStrExt;
    Ok(OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn os_str_from_bytes(bytes: &[u8]) -> Result<&OsStr, String> {
    std::str::from_utf8(bytes).map(OsStr::new).map_err(|_| {
        "a tracked filename is not valid UTF-8 and this platform cannot represent it \
         exactly; refusing removal"
            .to_string()
    })
}

/// Trims ASCII whitespace from both ends of a byte slice.
fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if !first.is_ascii_whitespace() {
            break;
        }
        bytes = rest;
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if !last.is_ascii_whitespace() {
            break;
        }
        bytes = rest;
    }
    bytes
}

/// The directories a cone-mode sparse checkout includes. `None` when
/// sparse checkout is off or not in cone mode: non-cone patterns are
/// gitignore-style and not evaluated here, so a missing flagged file
/// stays a hidden deletion (the safe refusal). Directory names are
/// raw bytes, like the filenames they are matched against.
struct SparseCone {
    dirs: Vec<Vec<u8>>,
}

impl SparseCone {
    /// Whether `file` sits outside every included directory. Files at
    /// the repository root are always in the cone, and so are files
    /// directly inside a cone directory's ancestor directories — cone
    /// mode includes those too (#167 review, STRM-914).
    fn excludes(&self, file: &[u8]) -> bool {
        let Some(slash) = file.iter().rposition(|b| *b == b'/') else {
            return false;
        };
        let parent = &file[..slash];
        !self.dirs.iter().any(|dir| {
            file == dir.as_slice()
                || file
                    .strip_prefix(dir.as_slice())
                    .is_some_and(|rest| rest.starts_with(b"/"))
                || dir
                    .strip_prefix(parent)
                    .is_some_and(|rest| rest.starts_with(b"/"))
        })
    }
}

fn sparse_cone(path: &Path) -> Option<SparseCone> {
    let enabled = |key: &str| {
        git(path, &["config", "--bool", key])
            .ok()
            .is_some_and(|v| v.trim() == "true")
    };
    if !enabled("core.sparseCheckout") || !enabled("core.sparseCheckoutCone") {
        return None;
    }
    let list = git_bytes(path, &["sparse-checkout", "list"]).ok()?;
    let dirs = list
        .split(|b| *b == b'\n')
        .map(trim_ascii)
        .filter(|line| !line.is_empty())
        .map(|line| line.strip_suffix(b"/").unwrap_or(line).to_vec())
        .collect();
    Some(SparseCone { dirs })
}

/// Tracked files whose edits (or deletions) `git status` hides because
/// they are marked assume-unchanged or skip-worktree. Flag and index
/// metadata come from one `ls-files` listing compared against each
/// file's own entry, never a pathspec lookup that a bracketed name
/// could widen. The listing is parsed as raw bytes: git filenames are
/// byte strings, not necessarily UTF-8, and a lossy conversion would
/// open the wrong file or miss a real edit (#167 review, STRM-914).
/// Regular files compare their filtered hash; symlinks compare the
/// link text the index stores. A skip-worktree path that a cone-mode
/// sparse checkout excludes is absent by design and skipped.
fn hidden_tracked_edits(path: &Path) -> Result<Vec<String>, String> {
    let listed = git_bytes(path, &["ls-files", "-v", "-s", "-z"])?;
    let mut hidden = Vec::new();
    let mut sparse: Option<Option<SparseCone>> = None;
    // Executable-bit changes are tracked only when core.fileMode is on
    // (unset means on). Without this a `chmod +x` hidden by
    // assume-unchanged would look clean and removal would lose the
    // record of it.
    #[cfg(unix)]
    let file_mode = git(path, &["config", "--bool", "core.fileMode"])
        .ok()
        .map(|value| value.trim() != "false")
        .unwrap_or(true);
    for entry in listed.split(|b| *b == b'\0') {
        if entry.is_empty() {
            continue;
        }
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let (meta, file) = entry.split_at(tab);
        let file = &file[1..]; // skip the TAB
        // The metadata fields are ASCII: flag tag, mode, object id.
        let Ok(meta) = std::str::from_utf8(meta) else {
            continue;
        };
        let mut parts = meta.split(' ');
        let tag = parts.next().unwrap_or("");
        let mode = parts.next().unwrap_or("");
        let sha = parts.next().unwrap_or("");
        let flagged = tag == "S" || tag.starts_with(|c: char| c.is_ascii_lowercase());
        // Submodules are covered by `status --ignore-submodules=none`.
        if !flagged || file.is_empty() || sha.is_empty() || mode == "160000" {
            continue;
        }
        let file_os = os_str_from_bytes(file)?;
        let full = path.join(file_os);
        if std::fs::symlink_metadata(&full).is_err() {
            let cone = sparse.get_or_insert_with(|| sparse_cone(path));
            if tag == "S" && cone.as_ref().is_some_and(|c| c.excludes(file)) {
                continue;
            }
            hidden.push(String::from_utf8_lossy(file).into_owned());
            continue;
        }
        let hash = if mode == "120000" {
            match std::fs::read_link(&full) {
                Ok(target) => git_raw(
                    path,
                    &["hash-object", "--stdin"],
                    Some(target.as_os_str().as_encoded_bytes()),
                    GIT_TIMEOUT,
                )
                .map(|out| String::from_utf8_lossy(&out).into_owned()),
                Err(e) => Err(format!("could not read link {}: {e}", full.display())),
            }
        } else {
            // An indexed regular file replaced by a symlink is a type
            // change, not a content match: `hash-object` would follow
            // the link and could return the original blob hash
            // (#167 review, STRM-914).
            let is_link = std::fs::symlink_metadata(&full)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(false);
            if is_link {
                Err("type change".to_string())
            } else {
                let mut path_arg = OsString::from("--path=");
                path_arg.push(file_os);
                git_bytes(
                    path,
                    &[
                        OsString::from("hash-object"),
                        path_arg,
                        OsString::from("--"),
                        file_os.to_os_string(),
                    ],
                )
                .map(|out| String::from_utf8_lossy(&out).into_owned())
            }
        };
        let mut changed = !matches!(hash, Ok(ref hash) if hash.trim() == sha);
        #[cfg(unix)]
        if !changed && file_mode && mode != "120000" {
            use std::os::unix::fs::PermissionsExt;
            // Git tracks the owner execute bit only: a mode such as
            // 0645 on a 100755 file is a real change, while 0744 still
            // counts as executable (#167 review, STRM-914).
            let executable = std::fs::metadata(&full)
                .map(|meta| meta.permissions().mode() & 0o100 != 0)
                .unwrap_or(false);
            changed = executable != (mode == "100755");
        }
        if changed {
            hidden.push(String::from_utf8_lossy(file).into_owned());
        }
    }
    Ok(hidden)
}

/// The one encoding used for both the path component and the branch
/// suffix: percent-encode every byte outside `[A-Za-z0-9_-]`, so
/// distinct handles always derive distinct identities (`a/b` and
/// `a-b` cannot collide the way lossy sanitizing made them). Dots are
/// encoded too because Git rejects ref names with `..`, a leading dot
/// or a `.lock` component.
fn encode_handle(handle: &str) -> Result<String, String> {
    if handle.is_empty() || handle == "." || handle == ".." {
        return Err(format!("invalid agent handle for a worktree: {handle:?}"));
    }
    let mut out = String::with_capacity(handle.len());
    for b in handle.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    Ok(out)
}

/// The identity shared by [`path_for`] and [`branch_for`]: the encoded
/// handle plus the channel, so one agent's worktrees in two channels
/// of the same project are distinct checkouts.
fn identity(handle: &str, channel: ChannelId) -> Result<String, String> {
    Ok(format!("{}-{}", encode_handle(handle)?, channel.0))
}

/// Where `handle`'s worktree in `channel` lives inside `root`.
pub fn path_for(root: &Path, handle: &str, channel: ChannelId) -> Result<PathBuf, String> {
    Ok(root
        .join(".chaos")
        .join("worktrees")
        .join(identity(handle, channel)?))
}

/// The branch `handle`'s worktree in `channel` is checked out on.
pub fn branch_for(handle: &str, channel: ChannelId) -> Result<String, String> {
    Ok(format!("chaos/{}", identity(handle, channel)?))
}

/// Whether `path` is currently a git worktree (has a `.git` entry:
/// a file for linked worktrees, a directory for a main checkout).
pub fn exists(path: &Path) -> bool {
    path.join(".git").exists()
}

/// Whether `root` is inside a git repository (STRM-1078): a project
/// folder that is not one cannot host worktrees, so a claim there
/// degrades to working in the folder itself instead of failing.
pub fn is_repository(root: &Path) -> bool {
    git(root, &["rev-parse", "--git-dir"]).is_ok()
}

/// Whether `root`'s repository has a commit to branch a worktree
/// from (STRM-1078): a freshly initialized repository (unborn
/// `HEAD`) cannot host one yet, so a claim there degrades to the
/// folder itself like a non-repository folder.
pub fn has_head(root: &Path) -> bool {
    git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok()
}

/// Whether `path` is inside `root`'s `.chaos/worktrees` (lexically,
/// with both made absolute). A recorded selection outside it belongs
/// to a previous project folder: it is left alone and forgotten, never
/// verified or removed against the new folder.
pub fn in_root(root: &Path, path: &Path) -> bool {
    let resolve = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    resolve(path).starts_with(resolve(root).join(".chaos").join("worktrees"))
}

/// Proves `path` is still `branch`'s checkout of `root`'s repository
/// inside `root/.chaos/worktrees` (STRM-692 review). Reusing a recorded
/// checkout goes through this instead of trusting an existing `.git`:
/// an agent may have switched it to another branch, detached it, or
/// swapped in a worktree of a different repository.
pub fn verify(root: &Path, path: &Path, branch: &str) -> Result<(), String> {
    if !exists(path) {
        return Err(format!("{} is not a worktree", path.display()));
    }
    verify_worktree(root, path, Some(branch))
}

/// Creates `handle`'s worktree in `channel` at [`path_for`] on
/// [`branch_for`] from the main checkout's HEAD, or returns the
/// existing one after proving it is the expected checkout. A branch
/// left behind by an earlier removed worktree is reused, so work is
/// never lost by removing a worktree.
pub fn ensure(root: &Path, handle: &str, channel: ChannelId) -> Result<Ensured, String> {
    // Resolve a relative root before deriving the destination: a
    // relative path passed to `git -C root` as the worktree-add
    // argument is resolved against root again and registers the
    // checkout under root/root/... (#167 review, STRM-914). The
    // canonical root keeps Git, the stored path and the returned
    // path referring to the same checkout.
    let root = canonical(root)?;
    let root = root.as_path();
    let path = path_for(root, handle, channel)?;
    let branch = branch_for(handle, channel)?;
    if exists(&path) {
        verify(root, &path, &branch)?;
        return Ok(Ensured {
            path,
            branch,
            created: false,
        });
    }
    if path.exists()
        && !(path.is_dir()
            && std::fs::read_dir(&path)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false))
    {
        return Err(format!(
            "{} exists and is not an empty directory or a worktree",
            path.display()
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    // If the directory was deleted outside git, git still has it
    // registered and `worktree add` fails ("missing but already
    // registered") on every retry. Prune registrations whose
    // directories are gone (locked worktrees are spared by git), then
    // adding can proceed; the branch itself is untouched. Pruning is
    // unconditional here — porcelain paths may be symlink-resolved
    // differently from the path we were given — and a prune failure
    // just falls through to the add's own error.
    let _ = git(root, &["worktree", "prune", "--expire", "now"]);
    let branch_exists = git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok();
    let path_arg = path.to_string_lossy().into_owned();
    if branch_exists {
        git(root, &["worktree", "add", &path_arg, &branch])?;
    } else {
        git(root, &["worktree", "add", "-b", &branch, &path_arg, "HEAD"])?;
    }
    // A `post-checkout` hook can leave the new checkout on another
    // branch or detached. Verify what git created before reporting
    // success; on a mismatch the checkout stays for inspection.
    verify(root, &path, &branch)?;
    Ok(Ensured {
        path,
        branch,
        created: true,
    })
}

/// Runs every check [`remove`] makes before deleting anything, without
/// deleting. Used to accept a removal that must wait for a running turn.
pub fn check_removable(root: &Path, path: &Path, force_ignored: bool) -> Result<(), String> {
    if !exists(path) {
        return Err(format!("{} is not a worktree", path.display()));
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Err(format!("{} has no worktree name", path.display()));
    };
    // A locked worktree makes `git worktree remove` refuse. Check it here
    // so a removal accepted now (and deleted later) fails up front instead
    // (#190 review).
    // `-z` separates fields with NUL, so a path holding a newline still
    // parses (#190 review).
    let list = git(root, &["worktree", "list", "--porcelain", "-z"])?;
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    for entry in list.split("\0\0") {
        let mut lines = entry.split('\0').filter(|l| !l.is_empty());
        let Some(listed) = lines.next().and_then(|l| l.strip_prefix("worktree ")) else {
            continue;
        };
        let listed = Path::new(listed);
        let listed = listed
            .canonicalize()
            .unwrap_or_else(|_| listed.to_path_buf());
        if listed == target && lines.any(|l| l == "locked" || l.starts_with("locked ")) {
            return Err(format!(
                "{} is locked; unlock it with `git worktree unlock` before removing",
                path.display()
            ));
        }
    }
    // Require the checkout to still be on its agent branch. A detached
    // HEAD (or another branch) can hold commits no retained ref
    // protects, and removing the checkout would leave them unreachable;
    // the agent can put the work on the branch and retry.
    let branch = format!("chaos/{name}");
    verify_worktree(root, path, Some(&branch))?;
    let status = git(
        path,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    if !status.trim().is_empty() {
        let n = status.lines().count();
        return Err(format!(
            "{} has {n} uncommitted change(s); commit or discard them first",
            path.display()
        ));
    }
    let hidden = hidden_tracked_edits(path)?;
    if !hidden.is_empty() {
        return Err(format!(
            "{} has {} tracked file(s) with hidden assume-unchanged/skip-worktree edits \
             ({}); clear the flag or commit the work before removing",
            path.display(),
            hidden.len(),
            hidden.join(", ")
        ));
    }
    let ignored = git(
        path,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "--ignored=matching",
        ],
    )?;
    if !ignored.trim().is_empty() && !force_ignored {
        let n = ignored.lines().count();
        return Err(format!(
            "{} has {n} ignored file entr{} and no other changes; \
             remove them yourself or pass force to discard ignored files with the checkout",
            path.display(),
            if n == 1 { "y" } else { "ies" }
        ));
    }
    Ok(())
}

/// Removes the worktree at `path`, refusing while it has uncommitted
/// changes: removing is the agent's own tidy-up, never a way to lose
/// work. The branch is kept either way. Tracked modifications and
/// untracked files always refuse, including edits hidden from
/// `git status` by assume-unchanged/skip-worktree, and the checkout
/// must still be on its `chaos/<identity>` branch so detached work is
/// never left unreachable. Ignored files (build output and the like)
/// also refuse unless `force_ignored`, in which case they are discarded
/// together with the checkout: keeping the branch cannot recover an
/// ignored file's contents, so deleting one is an explicit choice,
/// never a silent side effect. Without `force_ignored` the checkout is
/// first moved aside atomically and the ignored files are re-checked on
/// the moved directory immediately before deletion, so an ignored file
/// created after the up-front status check is preserved rather than
/// silently discarded with it (#167 review, STRM-914). Git's own
/// removal checks (a locked worktree, for instance) run first and can
/// only refuse, never lose the ignored files.
pub fn remove(root: &Path, path: &Path, force_ignored: bool) -> Result<(), String> {
    check_removable(root, path, force_ignored)?;
    if force_ignored {
        // `git worktree remove` deletes the checkout (ignored files
        // with it) and checks for blockers such as a locked worktree
        // before touching anything. Do not pre-clean: a refusal must
        // leave ignored files in place, and `force` only authorizes
        // losing them together with the checkout, never bypassing
        // git's own checks.
        git(root, &["worktree", "remove", &path.to_string_lossy()])?;
        return Ok(());
    }
    // No-force removal must never delete an ignored file, including
    // one created after check_removable's status check: another status
    // check would only narrow the interval, not enforce the guarantee.
    // So the checkout is first moved aside atomically — the original
    // path stops existing, so a build writing to it fails loudly — the
    // ignored files are re-checked on the moved directory as the last
    // step, and only then is it removed. Git's own cleanliness check
    // still refuses untracked or modified content at removal time; on
    // any failure the checkout is moved back for inspection.
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{} has no worktree name", path.display()))?;
    let quarantine = path.with_file_name(format!(".{name}.removing-{}", std::process::id()));
    git(
        root,
        &[
            "worktree",
            "move",
            &path.to_string_lossy(),
            &quarantine.to_string_lossy(),
        ],
    )?;
    let result = (|| -> Result<(), String> {
        let ignored = git_bytes(
            &quarantine,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "-z",
            ],
        )?;
        if !ignored.is_empty() {
            return Err(format!(
                "{} gained ignored file(s) while being removed; refusing — remove them \
                 yourself or pass force to discard them with the checkout",
                path.display()
            ));
        }
        git(root, &["worktree", "remove", &quarantine.to_string_lossy()])?;
        Ok(())
    })();
    if result.is_err() {
        // Hand the checkout back at its original path for inspection.
        let _ = git(
            root,
            &[
                "worktree",
                "move",
                &quarantine.to_string_lossy(),
                &path.to_string_lossy(),
            ],
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cc-worktree-{name}-{nanos}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let out = git_command(&dir).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        // A developer's global commit.gpgsign=true must not make
        // test commits fail or prompt.
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        dir
    }

    #[test]
    fn ensure_creates_once_then_reuses() {
        let root = repo("ensure");
        let first = ensure(&root, "bot", ChannelId(7)).unwrap();
        assert!(first.created);
        assert_eq!(first.branch, "chaos/bot-7");
        assert!(first.path.join(".git").exists());
        assert!(first.path.join("README.md").exists());

        let second = ensure(&root, "bot", ChannelId(7)).unwrap();
        assert!(!second.created);
        assert_eq!(second.path, first.path);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_resolves_a_relative_root() {
        let root = repo("relative-root");
        // A relative path to the same directory: enough `..`
        // components to reach the filesystem root from the test's
        // working directory, then the absolute path without its
        // leading slash (#167 review, STRM-914).
        let depth = std::env::current_dir().unwrap().components().count();
        let mut relative = PathBuf::new();
        for _ in 0..depth + 1 {
            relative.push("..");
        }
        relative.push(root.strip_prefix("/").unwrap());
        let wt = ensure(&relative, "bot", ChannelId(24)).unwrap();
        // The checkout lands at the real location — not nested under
        // a relative re-resolution — and the returned path is clean.
        assert!(wt.path.is_absolute(), "path was: {}", wt.path.display());
        assert!(
            !wt.path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        );
        assert!(wt.path.join("README.md").exists());
        assert_eq!(
            wt.path,
            canonical(&root)
                .unwrap()
                .join(".chaos/worktrees")
                .join("bot-24")
        );
        remove(&root, &wt.path, false).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn channels_get_distinct_worktrees() {
        let root = repo("channels");
        let one = ensure(&root, "bot", ChannelId(1)).unwrap();
        let two = ensure(&root, "bot", ChannelId(2)).unwrap();
        assert_ne!(one.path, two.path);
        assert_ne!(one.branch, two.branch);
        // Removing one channel's worktree leaves the other's intact.
        remove(&root, &one.path, false).unwrap();
        assert!(!one.path.exists());
        assert!(two.path.join("README.md").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_deleted_directory_is_pruned_and_recreated() {
        let root = repo("stale");
        let wt = ensure(&root, "bot", ChannelId(3)).unwrap();
        // Delete the checkout behind git's back: the registration is
        // stale and a bare `worktree add` would fail on every retry.
        std::fs::remove_dir_all(&wt.path).unwrap();
        let again = ensure(&root, "bot", ChannelId(3)).unwrap();
        assert!(again.created);
        assert!(again.path.join("README.md").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_timed_out_git_takes_its_hook_process_group_with_it() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let root = repo("hook-kill");
            // A post-checkout hook that records its pid and then
            // sleeps: git waits for the hook, so `worktree add`
            // outlives a short deadline and the timeout path must
            // stop the whole process group, hook included (#167
            // review, STRM-914).
            let pid_file = root.join("hook.pid");
            let hook = root.join(".git/hooks/post-checkout");
            std::fs::write(
                &hook,
                format!("#!/bin/sh\necho $$ > '{}'\nsleep 60\n", pid_file.display()),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&hook).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook, perms).unwrap();

            let wt = root.join(".chaos/worktrees/hook-1");
            let err = git_input_timeout(
                &root,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "chaos/hook-1",
                    wt.to_str().unwrap(),
                ],
                None,
                Duration::from_millis(1500),
            )
            .unwrap_err();
            assert!(err.contains("timed out"), "error was: {err}");

            // The hook (and its `sleep`) must be gone, not just git.
            let hook_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
                .expect("the hook should have run before the deadline")
                .trim()
                .parse()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if unsafe { libc::kill(hook_pid, 0) } != 0 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "hook process {hook_pid} survived the timeout kill"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn ignored_files_refuse_removal_unless_forced() {
        let root = repo("ignored");
        let wt = ensure(&root, "bot", ChannelId(4)).unwrap();
        let run = |args: &[&str]| {
            let out = git_command(&wt.path).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        std::fs::write(wt.path.join(".gitignore"), "scratch.txt\n").unwrap();
        run(&["add", ".gitignore"]);
        run(&["commit", "-qm", "ignore scratch"]);
        std::fs::write(wt.path.join("scratch.txt"), "ignored work\n").unwrap();

        let err = remove(&root, &wt.path, false).unwrap_err();
        assert!(err.contains("ignored"), "error was: {err}");
        assert!(wt.path.join("scratch.txt").exists());

        remove(&root, &wt.path, true).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_removed_worktrees_branch_is_reused_not_recreated() {
        let root = repo("reuse-branch");
        let wt = ensure(&root, "bot", ChannelId(7)).unwrap();
        // Commit work on the agent branch, then remove the (clean)
        // worktree: the branch and its commits stay.
        std::fs::write(wt.path.join("work.txt"), "agent work\n").unwrap();
        let run = |args: &[&str]| {
            let out = git_command(&wt.path).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        run(&["add", "."]);
        run(&["commit", "-qm", "agent work"]);
        remove(&root, &wt.path, false).unwrap();
        assert!(!wt.path.exists());

        let again = ensure(&root, "bot", ChannelId(7)).unwrap();
        assert!(again.created);
        assert_eq!(
            std::fs::read_to_string(again.path.join("work.txt")).unwrap(),
            "agent work\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_refuses_a_dirty_worktree() {
        let root = repo("dirty");
        let wt = ensure(&root, "bot", ChannelId(7)).unwrap();
        std::fs::write(wt.path.join("scratch.txt"), "untracked\n").unwrap();
        let err = remove(&root, &wt.path, false).unwrap_err();
        assert!(err.contains("uncommitted"), "error was: {err}");
        assert!(wt.path.exists(), "dirty worktree is kept");

        std::fs::remove_file(wt.path.join("scratch.txt")).unwrap();
        remove(&root, &wt.path, false).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn check_removable_refuses_a_locked_worktree() {
        let root = repo("locked");
        let wt = ensure(&root, "bot", ChannelId(7)).unwrap();
        git(&root, &["worktree", "lock", &wt.path.to_string_lossy()]).unwrap();
        let err = check_removable(&root, &wt.path, false).unwrap_err();
        assert!(err.contains("locked"), "error was: {err}");
        assert!(wt.path.exists());

        git(&root, &["worktree", "unlock", &wt.path.to_string_lossy()]).unwrap();
        check_removable(&root, &wt.path, false).unwrap();
        remove(&root, &wt.path, false).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn handles_become_one_safe_component() {
        assert_eq!(
            branch_for("muse-ember-1-1-free", ChannelId(3)).unwrap(),
            "chaos/muse-ember-1-1-free-3"
        );
        assert!(
            path_for(Path::new("/r"), "../evil", ChannelId(1))
                .unwrap()
                .starts_with("/r/.chaos/worktrees")
        );
        // Percent-encoding keeps distinct handles distinct: lossy
        // sanitizing made "a/b" and "a-b" the same component.
        assert_ne!(
            branch_for("a/b", ChannelId(1)).unwrap(),
            branch_for("a-b", ChannelId(1)).unwrap()
        );
        assert_eq!(encode_handle("a/b").unwrap(), "a%2Fb");
        assert_eq!(encode_handle("a.b").unwrap(), "a%2Eb");
        assert!(encode_handle("..").is_err());
        assert!(encode_handle("").is_err());
    }

    #[test]
    fn encoded_handles_are_valid_git_refs() {
        let root = repo("refs");
        for handle in ["a..b", ".bot", "a.b", "a/b", "muse-ember-1-1-free"] {
            let branch = branch_for(handle, ChannelId(1)).unwrap();
            let out = git_command(&root)
                .args(["check-ref-format", "--branch", &branch])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{branch} is not a valid branch: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reuse_refuses_a_checkout_on_the_wrong_branch() {
        let root = repo("wrong-branch");
        let wt = ensure(&root, "bot", ChannelId(6)).unwrap();
        let out = git_command(&wt.path)
            .args(["switch", "-c", "other-work"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let err = ensure(&root, "bot", ChannelId(6)).unwrap_err();
        assert!(err.contains("expected chaos/bot-6"), "error was: {err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reuse_refuses_a_checkout_of_another_repository() {
        let root = repo("foreign-a");
        let other = repo("foreign-b");
        let wt = ensure(&root, "bot", ChannelId(7)).unwrap();
        // Replace the checkout with one of a different repository at
        // the same path: the identity must not be trusted by location.
        std::fs::remove_dir_all(&wt.path).unwrap();
        let out = git_command(&other)
            .args(["worktree", "add", wt.path.to_str().unwrap(), "HEAD"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "foreign worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let err = ensure(&root, "bot", ChannelId(7)).unwrap_err();
        assert!(err.contains("different repository"), "error was: {err}");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn hidden_tracked_edits_refuse_removal() {
        let root = repo("hidden");
        let wt = ensure(&root, "bot", ChannelId(5)).unwrap();
        let run = |args: &[&str]| {
            let out = git_command(&wt.path).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        for (flag, clear) in [
            ("--assume-unchanged", "--no-assume-unchanged"),
            ("--skip-worktree", "--no-skip-worktree"),
        ] {
            run(&["update-index", flag, "README.md"]);
            std::fs::write(wt.path.join("README.md"), "hidden edit\n").unwrap();
            let err = remove(&root, &wt.path, false).unwrap_err();
            assert!(err.contains("hidden"), "error was: {err}");
            assert!(wt.path.exists());
            run(&["update-index", clear, "README.md"]);
            std::fs::write(wt.path.join("README.md"), "hello\n").unwrap();
        }
        remove(&root, &wt.path, false).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn user_status_config_cannot_hide_untracked_files() {
        let root = repo("status-config");
        let wt = ensure(&root, "bot", ChannelId(8)).unwrap();
        let run = |args: &[&str]| {
            let out = git_command(&wt.path).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        run(&["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(wt.path.join("scratch.txt"), "untracked work\n").unwrap();
        let err = remove(&root, &wt.path, false).unwrap_err();
        assert!(err.contains("uncommitted"), "error was: {err}");

        std::fs::remove_file(wt.path.join("scratch.txt")).unwrap();
        // Clean removal still works with that config in place.
        remove(&root, &wt.path, false).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn flagged_files_are_compared_with_their_own_index_entry() {
        let root = repo("bracketed");
        let run = |args: &[&str]| {
            let out = git_command(&root).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        // `z[1]` is also a pathspec that matches `z1`: a per-file
        // `ls-files -s -- <name>` lookup could compare the wrong row.
        std::fs::write(root.join("z1"), "sibling\n").unwrap();
        std::fs::write(root.join("z[1]"), "flagged\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "bracketed names"]);
        let wt = ensure(&root, "bot", ChannelId(9)).unwrap();
        let run_wt = |args: &[&str]| {
            let out = git_command(&wt.path).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };

        // A clean flagged file is not a hidden edit, even though its
        // pathspec also names a sibling with a different hash.
        run_wt(&["update-index", "--assume-unchanged", "z[1]"]);
        remove(&root, &wt.path, false).unwrap();
        assert!(!wt.path.exists());

        let again = ensure(&root, "bot", ChannelId(9)).unwrap();
        let run_again = |args: &[&str]| {
            let out = git_command(&again.path).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        run_again(&["update-index", "--assume-unchanged", "z[1]"]);
        std::fs::write(again.path.join("z[1]"), "edited\n").unwrap();
        let err = remove(&root, &again.path, false).unwrap_err();
        assert!(err.contains("hidden"), "error was: {err}");
        assert!(again.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn flagged_symlinks_compare_the_link_text() {
        #[cfg(unix)]
        {
            let root = repo("symlink");
            std::fs::write(root.join("target.txt"), "target\n").unwrap();
            std::os::unix::fs::symlink("target.txt", root.join("link.txt")).unwrap();
            let out = git_command(&root).args(["add", "."]).output().unwrap();
            assert!(out.status.success());
            let out = git_command(&root)
                .args(["commit", "-qm", "symlink"])
                .output()
                .unwrap();
            assert!(out.status.success());

            let wt = ensure(&root, "bot", ChannelId(10)).unwrap();
            let run = |args: &[&str]| {
                let out = git_command(&wt.path).args(args).output().unwrap();
                assert!(out.status.success(), "git {args:?} failed");
            };
            // Unchanged link text hashes like the index blob, not the
            // target file's contents.
            run(&["update-index", "--assume-unchanged", "link.txt"]);
            remove(&root, &wt.path, false).unwrap();
            assert!(!wt.path.exists());

            let again = ensure(&root, "bot", ChannelId(10)).unwrap();
            run(&["update-index", "--assume-unchanged", "link.txt"]);
            std::fs::remove_file(again.path.join("link.txt")).unwrap();
            std::os::unix::fs::symlink("other.txt", again.path.join("link.txt")).unwrap();
            let err = remove(&root, &again.path, false).unwrap_err();
            assert!(err.contains("hidden"), "error was: {err}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn flagged_executable_bits_refuse_removal() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = repo("mode");
            // The blob hash ignores the executable bit, so a hidden
            // `chmod +x` must be compared against the tracked mode.
            let out = git_command(&root)
                .args(["config", "core.fileMode", "true"])
                .output()
                .unwrap();
            assert!(out.status.success());
            let wt = ensure(&root, "bot", ChannelId(13)).unwrap();
            let run = |args: &[&str]| {
                let out = git_command(&wt.path).args(args).output().unwrap();
                assert!(out.status.success(), "git {args:?} failed");
            };
            let file = wt.path.join("README.md");
            let mut perms = std::fs::metadata(&file).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&file, perms).unwrap();
            run(&["update-index", "--assume-unchanged", "README.md"]);
            let err = remove(&root, &wt.path, false).unwrap_err();
            assert!(err.contains("hidden"), "error was: {err}");
            assert!(wt.path.exists());

            run(&["update-index", "--no-assume-unchanged", "README.md"]);
            let mut perms = std::fs::metadata(&file).unwrap().permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&file, perms).unwrap();
            remove(&root, &wt.path, false).unwrap();
            assert!(!wt.path.exists());
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn non_utf8_filenames_are_checked_byte_exactly() {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            let root = repo("non-utf8");
            let run = |args: &[&str]| {
                let out = git_command(&root).args(args).output().unwrap();
                assert!(
                    out.status.success(),
                    "git {args:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            // macOS filesystems reject non-UTF-8 names, so the raw
            // name lives only in git objects and the index (added
            // with `--cacheinfo`, which never touches the
            // filesystem) — the state a Linux-created repository
            // produces on a Mac. Its lossy UTF-8 form names a real,
            // unchanged sibling with the same blob: the old lossy
            // parsing compared the sibling and let the missing
            // flagged file pass (#167 review, STRM-914).
            let raw = std::ffi::OsStr::from_bytes(b"bad-\xff-name.txt");
            let sibling = std::ffi::OsStr::from_bytes(b"bad-\xef\xbf\xbd-name.txt");
            std::fs::write(root.join(sibling), "payload\n").unwrap();
            let out = git_command(&root)
                .arg("add")
                .arg("--")
                .arg(sibling)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git add failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            run(&["commit", "-qm", "lossy sibling"]);
            let sha = git(&root, &["hash-object", "--", sibling.to_str().unwrap()]).unwrap();
            // Put the raw name into HEAD through the index: commit
            // reads the index, never the filesystem.
            let out = git_command(&root)
                .arg("update-index")
                .arg("--add")
                .arg("--cacheinfo")
                .arg("100644")
                .arg(sha.trim())
                .arg(raw)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "cacheinfo failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            run(&["commit", "-qm", "raw name in tree"]);
            let out = git_command(&root)
                .arg("update-index")
                .arg("--assume-unchanged")
                .arg(raw)
                .output()
                .unwrap();
            assert!(out.status.success());
            // The byte-exact check must report the missing flagged
            // file; a lossy comparison would have matched the
            // unchanged sibling instead and reported nothing.
            let hidden = hidden_tracked_edits(&root).unwrap();
            assert_eq!(hidden.len(), 1, "hidden was: {hidden:?}");
            assert!(hidden[0].contains('\u{FFFD}'), "hidden was: {hidden:?}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn sparse_cone_ancestor_files_are_protected() {
        let root = repo("cone-ancestor");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("a/b/inner.txt"), "inner\n").unwrap();
        std::fs::write(root.join("a/peer.txt"), "peer\n").unwrap();
        std::fs::write(root.join("other/excluded.txt"), "excluded\n").unwrap();
        let run = |args: &[&str]| {
            let out = git_command(&root).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["add", "."]);
        run(&["commit", "-qm", "cone candidates"]);
        run(&["sparse-checkout", "set", "a/b"]);

        let wt = ensure(&root, "bot", ChannelId(22)).unwrap();
        let run_wt = |args: &[&str]| {
            let out = git_command(&wt.path).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        // Cone mode includes files directly under the ancestor
        // directory `a`, so `a/peer.txt` is present in the checkout.
        assert!(wt.path.join("a/peer.txt").exists());
        assert!(!wt.path.join("other/excluded.txt").exists());

        // Deleting a file directly under the ancestor directory is a
        // hidden deletion, not an intentional sparse absence
        // (#167 review, STRM-914).
        std::fs::remove_file(wt.path.join("a/peer.txt")).unwrap();
        run_wt(&["update-index", "--skip-worktree", "a/peer.txt"]);
        let err = remove(&root, &wt.path, false).unwrap_err();
        assert!(err.contains("hidden"), "error was: {err}");
        assert!(wt.path.exists());

        // Restore it: the genuinely excluded `other/excluded.txt`
        // stays absent by design and removal proceeds.
        run_wt(&["update-index", "--no-skip-worktree", "a/peer.txt"]);
        run_wt(&["checkout", "--", "a/peer.txt"]);
        remove(&root, &wt.path, false).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn flagged_execute_bit_comparison_uses_the_owner_bit() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let root = repo("owner-exec");
            let run = |args: &[&str]| {
                let out = git_command(&root).args(args).output().unwrap();
                assert!(
                    out.status.success(),
                    "git {args:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            run(&["config", "core.fileMode", "true"]);
            // Track README.md as executable (index mode 100755).
            let mut perms = std::fs::metadata(root.join("README.md"))
                .unwrap()
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(root.join("README.md"), perms).unwrap();
            run(&["add", "README.md"]);
            run(&["commit", "-qm", "executable readme"]);

            let wt = ensure(&root, "bot", ChannelId(23)).unwrap();
            let file = wt.path.join("README.md");
            let run_wt = |args: &[&str]| {
                let out = git_command(&wt.path).args(args).output().unwrap();
                assert!(
                    out.status.success(),
                    "git {args:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            // 100755 -> 0645: the group/other execute bits are set but
            // not the owner's. Git reports this change; the hidden
            // check must too (#167 review, STRM-914).
            let mut perms = std::fs::metadata(&file).unwrap().permissions();
            perms.set_mode(0o645);
            std::fs::set_permissions(&file, perms).unwrap();
            run_wt(&["update-index", "--assume-unchanged", "README.md"]);
            let err = remove(&root, &wt.path, false).unwrap_err();
            assert!(err.contains("hidden"), "error was: {err}");
            assert!(wt.path.exists());

            // 0744: the owner execute bit is set, so the file still
            // counts as executable and the flagged edit is clean.
            let mut perms = std::fs::metadata(&file).unwrap().permissions();
            perms.set_mode(0o744);
            std::fs::set_permissions(&file, perms).unwrap();
            remove(&root, &wt.path, false).unwrap();
            assert!(!wt.path.exists());
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn flagged_regular_file_replaced_by_symlink_refuses_removal() {
        #[cfg(unix)]
        {
            let root = repo("type-change");
            let run = |args: &[&str]| {
                let out = git_command(&root).args(args).output().unwrap();
                assert!(
                    out.status.success(),
                    "git {args:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            // A second file with README.md's content ("hello\n").
            std::fs::write(root.join("target.txt"), "hello\n").unwrap();
            run(&["add", "."]);
            run(&["commit", "-qm", "same content"]);

            let wt = ensure(&root, "bot", ChannelId(25)).unwrap();
            let run_wt = |args: &[&str]| {
                let out = git_command(&wt.path).args(args).output().unwrap();
                assert!(
                    out.status.success(),
                    "git {args:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            // Replace the tracked regular file with a symlink to a
            // file with identical contents: `hash-object` would
            // follow the link and match the original blob, but the
            // type change is real (#167 review, STRM-914).
            std::fs::remove_file(wt.path.join("README.md")).unwrap();
            std::os::unix::fs::symlink("target.txt", wt.path.join("README.md")).unwrap();
            run_wt(&["update-index", "--assume-unchanged", "README.md"]);
            let err = remove(&root, &wt.path, false).unwrap_err();
            assert!(err.contains("hidden"), "error was: {err}");
            assert!(wt.path.exists());
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn intentional_sparse_absences_do_not_block_removal() {
        let root = repo("sparse");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("src/included.txt"), "included\n").unwrap();
        std::fs::write(root.join("other/excluded.txt"), "excluded\n").unwrap();
        let run = |args: &[&str]| {
            let out = git_command(&root).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        run(&["add", "."]);
        run(&["commit", "-qm", "sparse candidates"]);
        run(&["sparse-checkout", "set", "src"]);

        let wt = ensure(&root, "bot", ChannelId(11)).unwrap();
        assert!(
            !wt.path.join("other/excluded.txt").exists(),
            "sparse checkout should omit the excluded file"
        );
        remove(&root, &wt.path, false).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_locked_worktree_keeps_ignored_files_when_forced_removal_fails() {
        let root = repo("locked");
        std::fs::write(root.join(".gitignore"), "*.ignored\n").unwrap();
        let run = |args: &[&str]| {
            let out = git_command(&root).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        run(&["add", ".gitignore"]);
        run(&["commit", "-qm", "ignore scratch"]);
        let wt = ensure(&root, "bot", ChannelId(12)).unwrap();
        std::fs::write(wt.path.join("scratch.ignored"), "keep me\n").unwrap();
        run(&["worktree", "lock", wt.path.to_str().unwrap()]);

        // `force` authorizes losing ignored files with the checkout, not
        // bypassing git's lock: the refusal must leave them in place.
        let err = remove(&root, &wt.path, true).unwrap_err();
        assert!(err.contains("locked"), "error was: {err}");
        assert!(wt.path.join("scratch.ignored").exists());

        run(&["worktree", "unlock", wt.path.to_str().unwrap()]);
        remove(&root, &wt.path, true).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merged_on_default_sees_merged_branch_and_pr_commit_only_when_local_git_proves_it() {
        let root = repo("merged");
        let run = |args: &[&str]| {
            let out = git_command(&root).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        // An unmerged branch is not on main; a PR number no commit names is
        // not merged either (never invented).
        run(&["checkout", "-qb", "feature/x"]);
        std::fs::write(root.join("x.txt"), "x\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "feature work"]);
        assert!(!merged_on_default(&root, Some("feature/x"), None));
        assert!(!merged_on_default(&root, None, Some("#999")));
        assert!(!merged_on_default(&root, None, None));

        // Fast-forward/merge the branch onto main: now the branch commit is
        // on the default branch.
        run(&["checkout", "-q", "main"]);
        run(&[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge feature/x",
            "feature/x",
        ]);
        assert!(merged_on_default(&root, Some("feature/x"), None));
        assert!(!merged_on_default(
            &root,
            None,
            Some("https://github.com/o/r/pull/999")
        ));

        // A squash/merge commit naming "(#241)" lets a PR reference count
        // without a branch.
        std::fs::write(root.join("y.txt"), "y\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "fix: thing (#241)"]);
        assert!(merged_on_default(&root, None, Some("#241")));
        assert!(!merged_on_default(&root, Some("missing-branch"), None));
        let _ = std::fs::remove_dir_all(&root);
    }
}
