//! Agent-chosen git worktrees (STRM-692).
//!
//! One worktree per agent (by handle) inside the project folder at
//! `.chaos/worktrees/<handle>` — `.chaos/` is already git-excluded in
//! the main checkout, so worktrees never show up as untracked noise
//! there — on branch `chaos/<handle>`, clean from the main checkout's
//! HEAD at creation. Parallel agents get physically separate checkouts:
//! collisions become impossible by construction, while agents who
//! decline a worktree keep sharing the main checkout as before.
//!
//! This module only runs git; the engine owns when a worktree is
//! chosen, recorded, and attached to claims.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The outcome of [`ensure`]: the worktree's path and branch, and
/// whether this call created it (false when an existing worktree was
/// reused as-is).
pub struct Ensured {
    pub path: PathBuf,
    pub branch: String,
    pub created: bool,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(format!("git {} failed: {}", args.join(" "), stderr.trim()))
    }
}

/// A handle made safe as one path component and one branch suffix.
/// Member handles already are `[A-Za-z0-9._-]`, so this only refuses
/// values that could escape the worktrees directory.
fn sanitize(handle: &str) -> Result<String, String> {
    let cleaned: String = handle
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return Err(format!("invalid agent handle for a worktree: {handle:?}"));
    }
    Ok(cleaned)
}

/// Where `handle`'s worktree lives inside `root`.
pub fn path_for(root: &Path, handle: &str) -> Result<PathBuf, String> {
    Ok(root
        .join(".chaos")
        .join("worktrees")
        .join(sanitize(handle)?))
}

/// The branch `handle`'s worktree is checked out on.
pub fn branch_for(handle: &str) -> Result<String, String> {
    Ok(format!("chaos/{}", sanitize(handle)?))
}

/// Whether `path` is currently a git worktree (has a `.git` entry:
/// a file for linked worktrees, a directory for a main checkout).
pub fn exists(path: &Path) -> bool {
    path.join(".git").exists()
}

/// Creates `handle`'s worktree at [`path_for`] on [`branch_for`] from
/// the main checkout's HEAD, or returns the existing one untouched.
/// A branch left behind by an earlier removed worktree is reused, so
/// work is never lost by removing a worktree.
pub fn ensure(root: &Path, handle: &str) -> Result<Ensured, String> {
    let path = path_for(root, handle)?;
    let branch = branch_for(handle)?;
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
/// changes (tracked modifications or untracked files): removing is
/// the agent's own tidy-up, never a way to lose work. The branch is
/// kept either way.
pub fn remove(root: &Path, path: &Path) -> Result<(), String> {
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
        let first = ensure(&root, "bot").unwrap();
        assert!(first.created);
        assert_eq!(first.branch, "chaos/bot");
        assert!(first.path.join(".git").exists());
        assert!(first.path.join("README.md").exists());

        let second = ensure(&root, "bot").unwrap();
        assert!(!second.created);
        assert_eq!(second.path, first.path);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_removed_worktrees_branch_is_reused_not_recreated() {
        let root = repo("reuse-branch");
        let wt = ensure(&root, "bot").unwrap();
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
        remove(&root, &wt.path).unwrap();
        assert!(!wt.path.exists());

        let again = ensure(&root, "bot").unwrap();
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
        let wt = ensure(&root, "bot").unwrap();
        std::fs::write(wt.path.join("scratch.txt"), "untracked\n").unwrap();
        let err = remove(&root, &wt.path).unwrap_err();
        assert!(err.contains("uncommitted"), "error was: {err}");
        assert!(wt.path.exists(), "dirty worktree is kept");

        std::fs::remove_file(wt.path.join("scratch.txt")).unwrap();
        remove(&root, &wt.path).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn handles_become_one_safe_component() {
        assert_eq!(
            branch_for("muse-ember-1-1-free").unwrap(),
            "chaos/muse-ember-1-1-free"
        );
        assert!(
            path_for(Path::new("/r"), "../evil")
                .unwrap()
                .starts_with("/r/.chaos/worktrees")
        );
        assert!(sanitize("..").is_err());
        assert!(sanitize("").is_err());
    }
}
