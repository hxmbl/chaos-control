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
//! time-bounded so a waiting hook cannot hang a caller forever.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::types::ChannelId;

/// Upper bound for any single git subprocess. `worktree add` waits
/// for the repository's `post-checkout` hook, so an unbounded wait
/// could hang on a slow or interactive hook.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The outcome of [`ensure`]: the worktree's path and branch, and
/// whether this call created it (false when an existing worktree was
/// reused as-is).
pub struct Ensured {
    pub path: PathBuf,
    pub branch: String,
    pub created: bool,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run git: {e}"))?;
    let deadline = Instant::now() + GIT_TIMEOUT;
    loop {
        match child
            .try_wait()
            .map_err(|e| format!("could not run git: {e}"))?
        {
            Some(_) => break,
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
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("could not run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(format!("git {} failed: {}", args.join(" "), stderr.trim()))
    }
}

/// The one encoding used for both the path component and the branch
/// suffix: percent-encode every byte outside `[A-Za-z0-9._-]`, so
/// distinct handles always derive distinct identities (`a/b` and
/// `a-b` cannot collide the way lossy sanitizing made them).
fn encode_handle(handle: &str) -> Result<String, String> {
    if handle.is_empty() || handle == "." || handle == ".." {
        return Err(format!("invalid agent handle for a worktree: {handle:?}"));
    }
    let mut out = String::with_capacity(handle.len());
    for b in handle.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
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

/// Creates `handle`'s worktree in `channel` at [`path_for`] on
/// [`branch_for`] from the main checkout's HEAD, or returns the
/// existing one untouched. A branch left behind by an earlier removed
/// worktree is reused, so work is never lost by removing a worktree.
pub fn ensure(root: &Path, handle: &str, channel: ChannelId) -> Result<Ensured, String> {
    let path = path_for(root, handle, channel)?;
    let branch = branch_for(handle, channel)?;
    if exists(&path) {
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
/// untracked files always refuse. Ignored files (build output and
/// the like — invisible to a plain `git status`) also refuse unless
/// `force_ignored`, in which case only ignored files are cleaned
/// (`git clean -fdX`) before removal: keeping the branch cannot
/// recover an ignored file's contents, so deleting one is an explicit
/// choice, never a silent side effect.
pub fn remove(root: &Path, path: &Path, force_ignored: bool) -> Result<(), String> {
    if !exists(path) {
        return Err(format!("{} is not a worktree", path.display()));
    }
    let status = git(path, &["status", "--porcelain"])?;
    if !status.trim().is_empty() {
        let n = status.lines().count();
        return Err(format!(
            "{} has {n} uncommitted change(s); commit or discard them first",
            path.display()
        ));
    }
    let ignored = git(path, &["status", "--porcelain", "--ignored=matching"])?;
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
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap();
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
            let out = Command::new("git")
                .arg("-C")
                .arg(&wt.path)
                .args(args)
                .output()
                .unwrap();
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
            let out = Command::new("git")
                .arg("-C")
                .arg(&wt.path)
                .args(args)
                .output()
                .unwrap();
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
        assert!(encode_handle("..").is_err());
        assert!(encode_handle("").is_err());
    }
}
