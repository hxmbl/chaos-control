//! Panic path: the hook records location + message to the log file without
//! panicking itself, and `session.state` reflects the run.

use chaos_log::{Config, Level, Verbosity};

#[test]
fn panic_is_recorded_with_location_and_message() {
    let dir = std::env::temp_dir().join(format!("chaos-log-panic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    chaos_log::init(Config {
        log_dir: Some(dir.clone()),
        max_level: Verbosity::AtLeast(Level::Trace),
        stderr: false,
        ..Config::default()
    });
    // silence default noise, then install ours (it chains the silent one)
    std::panic::set_hook(Box::new(|_| {}));
    chaos_log::install_panic_hook();

    let _ = std::panic::catch_unwind(|| {
        panic!("kaboom-location-test");
    });
    chaos_log::flush();

    let path = chaos_log::log_file().unwrap();
    let contents = std::fs::read_to_string(path).unwrap_or_default();
    assert!(contents.contains("kaboom-location-test"), "{contents}");
    assert!(contents.contains("PANIC"), "{contents}");
    assert!(contents.contains("panic.rs"), "{contents}"); // location present

    let state = std::fs::read_to_string(dir.join("session.state")).unwrap_or_default();
    assert_eq!(state.trim(), "running", "{state}");

    let _ = std::fs::remove_dir_all(&dir);
}
