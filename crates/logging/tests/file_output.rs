//! End-to-end: `init` always writes a file in the log dir + stderr; recent
//! lines are captured; `shutdown` marks a clean exit.

use chaos_log::{Config, Level, Verbosity};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("chaos-log-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn always_writes_file_and_captures_recent_lines() {
    let dir = temp_dir("file");
    let config = Config {
        app_name: "Chaos Control".into(),
        file_name: "chaos-control.log".into(),
        log_dir: Some(dir.clone()),
        max_level: Verbosity::AtLeast(Level::Trace),
        stderr: false, // don't pollute test output; file still must be written
        file: true,
        ..Config::default()
    };
    let returned = chaos_log::init(config);
    assert_eq!(returned, dir);

    chaos_log::log(Level::Info, "startup", "hello file");
    chaos_log::log_with(
        Level::Debug,
        "engine",
        "message posted",
        chaos_log::Context::new().agent("7").channel("3").turn("42"),
    );
    chaos_log::log(Level::Error, "adapter", "api_key=SUPERSECRET123 boom");
    chaos_log::flush();

    let path = chaos_log::log_file().expect("log file");
    let contents = std::fs::read_to_string(&path).expect("read log file");
    assert!(contents.contains("hello file"), "{contents}");
    assert!(contents.contains("message posted"), "{contents}");
    assert!(contents.contains("agent=7"), "{contents}");
    assert!(contents.contains("turn=42"), "{contents}");
    assert!(contents.contains("[INFO]"), "{contents}");
    // secrets never hit disk
    assert!(!contents.contains("SUPERSECRET123"), "{contents}");
    // full timestamp shape
    assert!(
        contents.contains("T") && contents.contains("Z"),
        "{contents}"
    );

    // recent lines for bug report
    let recent = chaos_log::recent_lines(10);
    assert!(
        recent.iter().any(|l| l.contains("message posted")),
        "{recent:?}"
    );
    assert!(
        recent.iter().all(|l| !l.contains('\x1b')),
        "no ansi in recent"
    );

    chaos_log::shutdown();
    let state = std::fs::read_to_string(dir.join("session.state")).unwrap();
    assert_eq!(state.trim(), "clean");

    // STRM-1095: log dir/files are owner-private on unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700, "log dir mode");
        assert_eq!(mode(&path), 0o600, "log file mode");
        assert_eq!(mode(&dir.join("session.state")), 0o600, "marker mode");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
