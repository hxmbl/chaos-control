use chaos_log::{Config, Level, Verbosity};
fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("chaos-log-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn per_component_level_can_differ() {
    let dir = temp_dir("percomp");
    let mut cfg = Config {
        log_dir: Some(dir.clone()),
        stderr: false,
        ..Config::default()
    };
    cfg.max_level = Verbosity::AtLeast(Level::Warn);
    chaos_log::init(cfg);
    chaos_log::set_component_level("chatty", Verbosity::AtLeast(Level::Trace));
    chaos_log::log(Level::Trace, "chatty", "noisy trace shown");
    chaos_log::log(Level::Trace, "quiet", "noisy trace hidden");
    chaos_log::flush();
    let contents = std::fs::read_to_string(chaos_log::log_file().unwrap()).unwrap();
    assert!(contents.contains("noisy trace shown"), "{contents}");
    assert!(!contents.contains("noisy trace hidden"), "{contents}");
    chaos_log::shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
