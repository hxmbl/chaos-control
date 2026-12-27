//! Process-wide app ownership, terminal-independent lifetime and single-host
//! handoff (STRM-948).
//!
//! The first launch becomes the host and holds the OS-backed `app.lock`; it
//! also listens on a private control socket in the data directory. A second
//! launch finds the lock held, connects to that socket, asks the running host
//! to show (or reopen) its window, and exits without starting another host.

use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub struct InstanceLock {
    _file: File,
}

/// Name of the host's attach socket on platforms without Unix sockets.
#[cfg(not(unix))]
const CONTROL_SOCKET: &str = "control.sock";
#[cfg(unix)]
const ATTACH_REQUEST: &[u8] = b"ATTACH\n";
#[cfg(unix)]
const ATTACH_OK: &[u8] = b"OK\n";

/// The host's control socket path for `data_dir`. On Unix this lives in a
/// per-user private directory under `/tmp` with a short hashed name, because
/// Unix socket paths are limited to ~100 bytes and data directories can be
/// deeper than that.
pub fn control_socket_path(data_dir: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        let abs = std::path::absolute(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in abs.to_string_lossy().as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // SAFETY: geteuid has no preconditions and no side effects.
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/chaos-control-{uid}/{hash:016x}.sock"))
    }
    #[cfg(not(unix))]
    {
        data_dir.join(CONTROL_SOCKET)
    }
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

/// The host's attach listener. Keeps the socket path alive while the host
/// runs and removes it on drop.
pub struct ControlListener {
    #[cfg(unix)]
    path: PathBuf,
}

impl Drop for ControlListener {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.path);
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

/// Starts listening for second launches on the host's private control socket.
/// `on_attach` runs for each valid `ATTACH` request (on the listener thread),
/// so the UI can bring its window forward or open a new one.
pub fn listen(
    data_dir: &Path,
    on_attach: impl Fn() + Send + 'static,
) -> io::Result<ControlListener> {
    #[cfg(unix)]
    {
        use std::{
            io::Write,
            os::unix::{fs::PermissionsExt, net::UnixListener},
        };

        let path = control_socket_path(data_dir);
        if let Some(parent) = path.parent() {
            chaos_core::permissions::ensure_private_dir(parent)?;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        // The data directory is already private; keep the socket itself 0600
        // too, so only the local user can ask the host to show its window.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        std::thread::Builder::new()
            .name("chaos-control-attach".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    if read_attach_request(&mut stream) {
                        on_attach();
                        let _ = stream.write_all(ATTACH_OK);
                    } else {
                        let _ = stream.write_all(b"ERR\n");
                    }
                }
            })?;
        Ok(ControlListener { path })
    }
    #[cfg(not(unix))]
    {
        let _ = (data_dir, on_attach);
        Ok(ControlListener {})
    }
}

#[cfg(unix)]
fn read_attach_request(stream: &mut std::os::unix::net::UnixStream) -> bool {
    use std::io::Read;
    let mut request = Vec::new();
    let mut byte = [0u8; 1];
    while request.len() < 64 {
        match stream.read(&mut byte) {
            Ok(1) => {
                request.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            _ => break,
        }
    }
    request == ATTACH_REQUEST
}

/// Asks an already-running host to show its window. Returns `Ok(false)` when
/// no host is listening on the control socket.
pub fn attach_to_running(data_dir: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixStream,
        };

        let path = control_socket_path(data_dir);
        let mut stream = match UnixStream::connect(&path) {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(ATTACH_REQUEST)?;
        stream.flush()?;
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply)?;
        Ok(reply.trim() == "OK")
    }
    #[cfg(not(unix))]
    {
        let _ = data_dir;
        Ok(false)
    }
}

/// Retries [`attach_to_running`] until `timeout` so a second launch during the
/// first host's startup still attaches once its socket is bound.
pub fn attach_to_running_host(data_dir: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match attach_to_running(data_dir) {
            Ok(true) => return true,
            Ok(false) | Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => return false,
        }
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

    #[test]
    fn second_launch_attaches_to_the_running_host() {
        let dir =
            std::env::temp_dir().join(format!("chaos-control-attach-{}", uuid::Uuid::new_v4()));
        let (tx, rx) = std::sync::mpsc::channel();
        let listener = listen(&dir, move || {
            let _ = tx.send(());
        })
        .unwrap();

        assert!(
            attach_to_running_host(&dir, Duration::from_millis(200)),
            "a second launch connects to the running host"
        );
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the host is asked to show its window");
        assert!(control_socket_path(&dir).exists());

        // A data dir with no host listening does not attach.
        let other = dir.with_extension("none");
        assert!(!attach_to_running(&other).unwrap());
        assert!(!attach_to_running_host(&other, Duration::from_millis(50)));

        // Once the host stops listening, the socket is gone and attach fails
        // cleanly instead of starting a second host.
        drop(listener);
        assert!(!control_socket_path(&dir).exists());
        assert!(!attach_to_running(&dir).unwrap());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&other);
    }

    #[cfg(unix)]
    #[test]
    fn sighup_does_not_shut_down_the_running_host() {
        const CHILD: &str = "CHAOS_CONTROL_TEST_HOST_SIGHUP";
        if std::env::var_os(CHILD).is_some() {
            let dir = std::env::var_os(CHILD).unwrap();
            let dir = Path::new(&dir);
            let _lock = acquire(dir).unwrap().unwrap();
            let (tx, _rx) = std::sync::mpsc::channel();
            let _listener = listen(dir, move || {
                let _ = tx.send(());
            })
            .unwrap();
            ignore_terminal_hangup().unwrap();
            fs::write(dir.join("ready"), b"ready").unwrap();
            // Stay alive until explicit Quit; SIGHUP must not end the host.
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "chaos-control-sighup-host-{}",
            uuid::Uuid::new_v4()
        ));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "instance::tests::sighup_does_not_shut_down_the_running_host",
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
                panic!("host child exited before becoming ready: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for host child"
            );
            thread::sleep(Duration::from_millis(10));
        }

        // SAFETY: the child pid is valid until reaped; SIGHUP is a signal number.
        assert_eq!(
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGHUP) },
            0
        );
        thread::sleep(Duration::from_millis(150));
        assert!(
            child.try_wait().unwrap().is_none(),
            "SIGHUP must not stop the host"
        );
        assert!(
            attach_to_running(&dir).unwrap(),
            "the host still serves attach after SIGHUP"
        );

        child.stdin.as_mut().unwrap().write_all(b"quit\n").unwrap();
        assert!(child.wait().unwrap().success(), "explicit quit exits 0");
        let _ = fs::remove_dir_all(&dir);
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
