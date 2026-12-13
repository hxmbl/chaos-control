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
//! output is drained while the deadline runs so an inherited pipe
//! cannot extend that wait either.
//!
//! Safety is deliberately conservative: repository-location variables
//! are scrubbed from the environment, an existing checkout is only
//! reused after proving it is this agent x channel's worktree of this
//! repository on the expected branch, and removal refuses tracked
//! edits hidden by assume-unchanged/skip-worktree as well as ordinary
//! dirty state. The branch is always kept.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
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

/// Reads one pipe to EOF on its own thread. The receiver bounds the
/// caller's wait; a child that leaves an inherited pipe open can only
/// delay that reader, never `git()`.
fn drain(mut pipe: impl Read + Send + 'static, tx: mpsc::Sender<std::io::Result<Vec<u8>>>) {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = tx.send(pipe.read_to_end(&mut buf).map(|_| buf));
    });
}

fn collect(
    rx: mpsc::Receiver<std::io::Result<Vec<u8>>>,
    deadline: Instant,
    what: &str,
) -> Result<Vec<u8>, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    rx.recv_timeout(remaining)
        .map_err(|_| {
            format!(
                "{what} did not close before the {}s timeout",
                GIT_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("could not read {what}: {e}"))
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = git_command(dir);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("could not run git: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "could not capture git stdout".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "could not capture git stderr".to_string())?;
    let (tx_out, rx_out) = mpsc::channel();
    let (tx_err, rx_err) = mpsc::channel();
    drain(stdout, tx_out);
    drain(stderr, tx_err);

    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child
            .try_wait()
            .map_err(|e| format!("could not run git: {e}"))?
        {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "git {} timed out after {}s",
                        args.join(" "),
                        GIT_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    // The child is reaped, but a hook's background child can still hold
    // the pipes. Collection shares the same deadline instead of waiting
    // on those handles without a bound.
    let out = collect(rx_out, deadline, "git stdout")?;
    let err = collect(rx_err, deadline, "git stderr")?;
    if status.success() {
        Ok(String::from_utf8_lossy(&out).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&err);
        Err(format!("git {} failed: {}", args.join(" "), stderr.trim()))
    }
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
        let head = git(&path, &["symbolic-ref", "--short", "HEAD"])
            .map_err(|_| format!("{} is on a detached HEAD, not {branch}", path.display()))?;
        if head.trim() != branch {
            return Err(format!(
                "{} is on {}, expected {branch}",
                path.display(),
                head.trim()
            ));
        }
    }
    Ok(())
}

/// Tracked files whose edits `git status` hides because they are
/// marked assume-unchanged or skip-worktree. Comparing each flagged
/// file's filtered hash with its index blob catches the edit without
/// refreshing or otherwise changing the live index.
fn hidden_tracked_edits(path: &Path) -> Result<Vec<String>, String> {
    let listed = git(path, &["ls-files", "-v", "-z"])?;
    let mut hidden = Vec::new();
    for entry in listed.split('\0') {
        let Some((tag, file)) = entry.split_once(' ') else {
            continue;
        };
        let flagged = tag == "S" || tag.starts_with(|c: char| c.is_ascii_lowercase());
        if !flagged || file.is_empty() {
            continue;
        }
        let index = git(path, &["ls-files", "-s", "--", file])?;
        let Some(line) = index.lines().next() else {
            continue;
        };
        let mut parts = line.split_whitespace();
        let mode = parts.next().unwrap_or("");
        let sha = parts.next().unwrap_or("");
        // Submodules are covered by `status --ignore-submodules=none`.
        if mode == "160000" || sha.is_empty() {
            continue;
        }
        let hash = git(
            path,
            &["hash-object", &format!("--path={file}"), "--", file],
        );
        match hash {
            Ok(hash) if hash.trim() == sha => {}
            _ => hidden.push(file.to_string()),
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
    Ok(Ensured {
        path,
        branch,
        created: true,
    })
}

/// Removes the worktree at `path`, refusing while it has uncommitted
/// changes: removing is the agent's own tidy-up, never a way to lose
/// work. The branch is kept either way. Tracked modifications and
/// untracked files always refuse, including edits hidden from
/// `git status` by assume-unchanged/skip-worktree. Ignored files
/// (build output and the like) also refuse unless `force_ignored`,
/// in which case only ignored files are cleaned (`git clean -fdX`)
/// before removal: keeping the branch cannot recover an ignored
/// file's contents, so deleting one is an explicit choice, never a
/// silent side effect.
pub fn remove(root: &Path, path: &Path, force_ignored: bool) -> Result<(), String> {
    if !exists(path) {
        return Err(format!("{} is not a worktree", path.display()));
    }
    verify_worktree(root, path, None)?;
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
    if !ignored.trim().is_empty() {
        if !force_ignored {
            let n = ignored.lines().count();
            return Err(format!(
                "{} has {n} ignored file entr{} and no other changes; \
                 remove them yourself or pass force to discard ignored files with the checkout",
                path.display(),
                if n == 1 { "y" } else { "ies" }
            ));
        }
        git(path, &["clean", "-fdX"])?;
    }
    git(root, &["worktree", "remove", &path.to_string_lossy()])?;
    Ok(())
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
}
