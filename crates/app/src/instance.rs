//! Process-wide app ownership and terminal-independent lifetime.

use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};

pub struct InstanceLock {
    _file: File,
}

/// Acquires the per-user app lock. `None` means another instance owns it.
pub fn acquire(data_dir: &Path) -> io::Result<Option<InstanceLock>> {
    chaos_core::permissions::ensure_private_dir(data_dir)?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(data_dir.join("app.lock"))?;

    match file.try_lock() {
        Ok(()) => Ok(Some(InstanceLock { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Keep closing a terminal from sending SIGHUP to the app and its room.
#[cfg(unix)]
pub fn ignore_terminal_hangup() -> io::Result<()> {
    // SAFETY: SIGHUP is ignored for the lifetime of this process.
    if unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) } == libc::SIG_ERR {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(unix))]
pub fn ignore_terminal_hangup() -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn lock_allows_only_one_owner_and_releases_on_drop() {
        let dir =
            std::env::temp_dir().join(format!("chaos-control-instance-{}", uuid::Uuid::new_v4()));
        let first = acquire(&dir).unwrap().unwrap();
        assert!(acquire(&dir).unwrap().is_none());

        drop(first);
        assert!(acquire(&dir).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lock_is_exclusive_across_processes_and_data_dirs() {
        const CHILD: &str = "CHAOS_CONTROL_TEST_INSTANCE_LOCK";
        if std::env::var_os(CHILD).is_some() {
            let dir = std::env::var_os(CHILD).unwrap();
            let _lock = acquire(Path::new(&dir)).unwrap().unwrap();
            fs::write(Path::new(&dir).join("ready"), b"ready").unwrap();
            std::io::stdin().read_line(&mut String::new()).unwrap();
            return;
        }

        let dir =
            std::env::temp_dir().join(format!("chaos-control-instance-{}", uuid::Uuid::new_v4()));
        let other_dir = dir.with_extension("other");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "instance::tests::lock_is_exclusive_across_processes_and_data_dirs",
                "--nocapture",
            ])
            .env(CHILD, &dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let ready = dir.join("ready");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("lock-holder child exited before acquiring lock: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for lock-holder child"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(acquire(&dir).unwrap().is_none());
        assert!(acquire(&other_dir).unwrap().is_some());

        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"release\n")
            .unwrap();
        assert!(child.wait().unwrap().success());
        assert!(acquire(&dir).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(other_dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn terminal_hangup_is_ignored() {
        const CHILD: &str = "CHAOS_CONTROL_TEST_IGNORE_HANGUP";
        if std::env::var_os(CHILD).is_some() {
            ignore_terminal_hangup().unwrap();
            // SAFETY: This test verifies the installed SIGHUP disposition.
            assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
            return;
        }

        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "instance::tests::terminal_hangup_is_ignored"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "child exited with {status}");
    }
}
