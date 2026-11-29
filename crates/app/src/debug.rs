//! App-side shim over the shared `chaos-log` crate.
//!
//! One logger for the whole app and `chaos-core` (STRM-799). Everything writes
//! through `chaos-log`; nothing writes to stderr directly. Kept as `debug::`
//! so existing call sites and `Level::` names stay valid.

use std::io::IsTerminal;

pub use chaos_log::Level;

/// Concise default output. Verbose bumps to `trace`.
pub const DEFAULT_MAX_LEVEL: chaos_log::Verbosity = chaos_log::Verbosity::AtLeast(Level::Info);

pub struct Init {
    pub no_color_flag: bool,
    pub verbose: bool,
    pub quiet: bool,
    pub log_level: Option<chaos_log::Verbosity>,
    pub log_file: Option<std::path::PathBuf>,
}

/// Initialise the shared logger. Honours `--no-color`, `NO_COLOR`, `--verbose`,
/// `CC_LOG`, `--log-level`, `--quiet`. Always writes a log file in the
/// platform log dir unless `--no-log-file`.
pub fn init(init: Init) {
    let color_tty = std::io::stderr().is_terminal();
    let no_color_env = std::env::var_os("NO_COLOR").is_some();
    let color = color_tty && !no_color_env && !init.no_color_flag;

    let (stderr_level, file_level) = if init.quiet {
        (chaos_log::Verbosity::Off, DEFAULT_MAX_LEVEL)
    } else if let Some(v) = init.log_level {
        (v, v)
    } else if init.verbose {
        (
            chaos_log::Verbosity::AtLeast(Level::Trace),
            chaos_log::Verbosity::AtLeast(Level::Trace),
        )
    } else {
        (DEFAULT_MAX_LEVEL, DEFAULT_MAX_LEVEL)
    };

    // CC_LOG may set a global level + per-component overrides; it is applied
    // inside chaos_log::init on top of this base.
    let no_log_file = std::env::args().any(|a| a == "--no-log-file");

    let mut config = chaos_log::Config {
        app_name: "Chaos Control".to_string(),
        file_name: "chaos-control.log".to_string(),
        log_dir: None,
        max_level: file_level,
        stderr_level: Some(stderr_level),
        file_level: Some(file_level),
        component_levels: Vec::new(),
        color_stderr: color,
        stderr: true,
        file: !no_log_file,
        ..Default::default()
    };
    if let Some(path) = init.log_file {
        // `--log-file PATH`: explicit file; keep it inside an existing dir.
        if let Some(parent) = path.parent() {
            config.log_dir = Some(parent.to_path_buf());
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            config.file_name = name.to_string();
        }
    }

    chaos_log::init(config);
    chaos_log::install_panic_hook();
}

/// Back-compat shim for `debug::init(bool)`.
#[allow(dead_code)]
pub fn init_simple(no_color_flag: bool) {
    init(Init {
        no_color_flag,
        verbose: std::env::args().any(|a| a == "--verbose" || a == "-v"),
        quiet: false,
        log_level: None,
        log_file: None,
    });
}

pub fn log(level: Level, component: &str, message: impl std::fmt::Display) {
    chaos_log::log(level, component, message);
}

/// Log with correlation ids (agent / channel / turn / request / session).
#[allow(dead_code)]
pub fn log_with(
    level: Level,
    component: &str,
    message: impl std::fmt::Display,
    context: chaos_log::Context,
) {
    chaos_log::log_with(level, component, message, context);
}

/// The platform log directory (for "reveal log folder").
pub fn log_dir() -> Option<std::path::PathBuf> {
    chaos_log::log_dir()
}

/// The active log file.
#[allow(dead_code)]
pub fn log_file() -> Option<std::path::PathBuf> {
    chaos_log::log_file()
}

/// Recent (already redacted) lines for a bug report.
pub fn recent_lines(n: usize) -> Vec<String> {
    chaos_log::recent_lines(n)
}

/// Flush + mark clean shutdown + stop the writer thread.
pub fn shutdown() {
    chaos_log::shutdown();
}
