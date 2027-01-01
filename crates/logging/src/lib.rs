//! `chaos-log`: one shared, observational logging facade for every crate.
//!
//! Design (STRM-799 / STRM-798 / STRM-776):
//!
//! - **Usable from every crate.** No GPUI, no async runtime, no other crates of
//!   this workspace. [`log`] is a fire-and-forget call; it never returns an
//!   error and never changes control flow.
//! - **Never blocks.** Records are handed to a background writer thread over an
//!   unbounded channel; formatting, redaction, stderr and file writes happen
//!   off the calling thread. Before [`init`] a plain stderr fallback is used;
//!   it stays observational.
//! - **Always a file.** Every record is written to a log file in the platform
//!   log directory (macOS `~/Library/Logs/Chaos Control/`, Linux
//!   `$XDG_STATE_HOME/chaos-control/logs` or `~/.local/state/chaos-control/logs`,
//!   Windows `%LOCALAPPDATA%\Chaos Control\logs`), in addition to stderr. The
//!   file rotates by size and the total size is capped.
//! - **Levels.** `error`, `warn`, `info`, `debug`, `trace` (plus display-only
//!   `success` / `pending`, which filter as `info`). A quiet default; set
//!   globally and per component. See [`Config::max_level`].
//! - **Full shape.** Every line carries an RFC-3339 timestamp with date and an
//!   explicit UTC zone, level, component, and the ids that exist (`agent`,
//!   `channel`, `turn`, `request`, `session`).
//! - **Never secrets.** Prompt text, tool arguments and file contents are never
//!   passed in; [`redact`] additionally scrubs secrets, tokens, API keys and
//!   bearer credentials from every line as defence in depth. See the tests.
//! - **Crashes.** [`install_panic_hook`] records panics with location and
//!   message; an unclean previous exit is reported on the next start, a clean
//!   one is not.

use std::{
    collections::VecDeque,
    fmt,
    io::Write as _,
    panic,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, RwLock,
        mpsc::{self, Sender},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use regex::Regex;

/// What happened, for filtering. `Success`/`Pending` are presentation
/// variants; they filter as [`Level::Info`]. The five standard levels
/// `error`/`warn`/`info`/`debug`/`trace` are always available.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum Level {
    Error = 0,
    Warn = 1,
    Info = 2,
    Success = 3,
    Pending = 4,
    Debug = 5,
    Trace = 6,
}

impl Level {
    /// Rank used for filtering. `success`/`pending` rank as `info`.
    pub fn rank(self) -> u8 {
        match self {
            Level::Error => 0,
            Level::Warn => 1,
            Level::Info | Level::Success | Level::Pending => 2,
            Level::Debug => 3,
            Level::Trace => 4,
        }
    }

    /// Short tag rendered in each line.
    pub fn tag(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Success => "OK",
            Level::Pending => "WAIT",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        }
    }

    /// ANSI colour for the tag when writing to a TTY.
    pub fn ansi(self) -> &'static str {
        match self {
            Level::Error => "\x1b[31m",   // red
            Level::Warn => "\x1b[33m",    // yellow
            Level::Info => "\x1b[36m",    // cyan
            Level::Success => "\x1b[32m", // green
            Level::Pending => "\x1b[35m", // magenta
            Level::Debug => "\x1b[90m",   // bright black
            Level::Trace => "\x1b[90m",   // bright black
        }
    }

    /// Parse a level name (case-insensitive); aliases accepted. `off` disables.
    pub fn parse(s: &str) -> Option<Level> {
        match s.trim().to_ascii_lowercase().as_str() {
            "error" | "err" => Some(Level::Error),
            "warn" | "warning" => Some(Level::Warn),
            "info" => Some(Level::Info),
            "success" | "ok" => Some(Level::Success),
            "pending" | "wait" => Some(Level::Pending),
            "debug" | "verbose" => Some(Level::Debug),
            "trace" => Some(Level::Trace),
            _ => None,
        }
    }
}

/// `off` sentinel: a max level of `Off` suppresses everything.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verbosity {
    Off,
    AtLeast(Level),
}

impl Verbosity {
    pub fn permits(self, level: Level) -> bool {
        match self {
            Verbosity::Off => false,
            Verbosity::AtLeast(max) => level.rank() <= max.rank(),
        }
    }

    pub fn parse(s: &str) -> Option<Verbosity> {
        let t = s.trim().to_ascii_lowercase();
        if t == "off" || t == "none" || t == "silent" || t == "quiet" {
            return Some(Verbosity::Off);
        }
        Level::parse(&t).map(Verbosity::AtLeast)
    }
}

/// Correlation ids attached to a line where they exist. `None` is omitted.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Context {
    pub agent: Option<String>,
    pub channel: Option<String>,
    pub turn: Option<String>,
    pub request: Option<String>,
    pub session: Option<String>,
}

impl Context {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn agent(mut self, v: impl fmt::Display) -> Self {
        self.agent = Some(v.to_string());
        self
    }
    pub fn channel(mut self, v: impl fmt::Display) -> Self {
        self.channel = Some(v.to_string());
        self
    }
    pub fn turn(mut self, v: impl fmt::Display) -> Self {
        self.turn = Some(v.to_string());
        self
    }
    pub fn request(mut self, v: impl fmt::Display) -> Self {
        self.request = Some(v.to_string());
        self
    }
    pub fn session(mut self, v: impl fmt::Display) -> Self {
        self.session = Some(v.to_string());
        self
    }
    pub fn is_empty(&self) -> bool {
        self.agent.is_none()
            && self.channel.is_none()
            && self.turn.is_none()
            && self.request.is_none()
            && self.session.is_none()
    }
}

/// One fully-shaped log line's data (pre-render).
#[derive(Clone, Debug)]
pub struct Record {
    pub timestamp: String,
    pub level: Level,
    pub component: String,
    pub message: String,
    pub context: Context,
}

/// How to start the logger.
#[derive(Clone, Debug)]
pub struct Config {
    /// App name used for the log directory.
    pub app_name: String,
    /// Log file name inside `log_dir`.
    pub file_name: String,
    /// Override the log directory; `None` uses [`default_log_dir`].
    pub log_dir: Option<PathBuf>,
    /// Global default for both sinks when per-sink levels are not set.
    /// `Verbosity::AtLeast(Level::Info)` is concise; `Debug/Trace` is verbose.
    pub max_level: Verbosity,
    /// Stderr verbosity. `None` follows `max_level`. `--quiet` should set this
    /// to `Off` while keeping `file_level` active for diagnostics.
    pub stderr_level: Option<Verbosity>,
    /// File/recent-buffer verbosity. `None` follows `max_level`.
    pub file_level: Option<Verbosity>,
    /// Per-component overrides (`component` prefix match). Longest match wins.
    /// Applied to both sinks.
    pub component_levels: Vec<(String, Verbosity)>,
    /// Colour on stderr (only when it is a TTY and not `NO_COLOR`).
    pub color_stderr: bool,
    /// Write to stderr.
    pub stderr: bool,
    /// Always write to the log file.
    pub file: bool,
    /// Rotate when the active file would exceed this many bytes.
    pub max_bytes: u64,
    /// Keep this many rotated files in addition to the active one.
    pub max_files: usize,
    /// Cap total bytes across all log files; oldest are pruned.
    pub total_cap_bytes: u64,
    /// How many recent lines to keep for "copy recent lines".
    pub recent_capacity: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            app_name: "Chaos Control".to_string(),
            file_name: "chaos-control.log".to_string(),
            log_dir: None,
            max_level: Verbosity::AtLeast(Level::Info),
            stderr_level: None,
            file_level: None,
            component_levels: Vec::new(),
            color_stderr: true,
            stderr: true,
            file: true,
            max_bytes: 10 * 1024 * 1024,
            max_files: 5,
            total_cap_bytes: 64 * 1024 * 1024,
            recent_capacity: 1000,
        }
    }
}

enum Msg {
    Record(Record),
    Flush(Sender<()>),
    Shutdown(Sender<()>),
}

struct QueueState {
    buf: VecDeque<Msg>,
    cap: usize,
    closed: bool,
    dropped_records: u64,
    dropped_high_priority: u64,
}

struct LogQueue {
    inner: Mutex<QueueState>,
    cond: Condvar,
}

impl LogQueue {
    fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(QueueState {
                buf: VecDeque::with_capacity(cap.min(4096)),
                cap: cap.max(64),
                closed: false,
                dropped_records: 0,
                dropped_high_priority: 0,
            }),
            cond: Condvar::new(),
        })
    }

    /// Non-blocking: used by logging call sites. Never blocks.
    fn try_push_record(&self, record: Record) {
        let mut st = self.inner.lock().unwrap();
        if st.closed {
            return;
        }
        if st.buf.len() < st.cap {
            st.buf.push_back(Msg::Record(record));
            self.cond.notify_one();
            return;
        }
        let high_priority = record.level.rank() <= Level::Warn.rank();
        // Overflow: drop lower-priority incoming records first.
        if !high_priority {
            st.dropped_records += 1;
            return;
        }
        // High-priority record: evict one oldest low-priority record to make room.
        if let Some(pos) = st
            .buf
            .iter()
            .position(|m| matches!(m, Msg::Record(r) if r.level.rank() >= Level::Info.rank()))
        {
            st.buf.remove(pos);
            st.dropped_records += 1;
            st.buf.push_back(Msg::Record(record));
            self.cond.notify_one();
            return;
        }
        // Queue is full of high-priority/control messages; drop incoming as last resort.
        st.dropped_records += 1;
        st.dropped_high_priority += 1;
    }

    /// Blocking push for control messages (flush/shutdown). These are rare.
    fn push_control(&self, msg: Msg) {
        let mut st = self.inner.lock().unwrap();
        while st.buf.len() >= st.cap && !st.closed {
            st = self.cond.wait(st).unwrap();
        }
        if st.closed {
            return;
        }
        st.buf.push_back(msg);
        self.cond.notify_one();
    }

    fn pop(&self) -> Option<Msg> {
        let mut st = self.inner.lock().unwrap();
        loop {
            if let Some(msg) = st.buf.pop_front() {
                return Some(msg);
            }
            if st.closed {
                return None;
            }
            st = self.cond.wait(st).unwrap();
        }
    }

    fn close(&self) {
        let mut st = self.inner.lock().unwrap();
        st.closed = true;
        self.cond.notify_all();
    }

    fn take_dropped(&self) -> (u64, u64) {
        let mut st = self.inner.lock().unwrap();
        let total = st.dropped_records;
        let high = st.dropped_high_priority;
        st.dropped_records = 0;
        st.dropped_high_priority = 0;
        (total, high)
    }
}

struct Inner {
    queue: Arc<LogQueue>,
    max_level: RwLock<Verbosity>,
    stderr_level: Arc<RwLock<Verbosity>>,
    file_level: Arc<RwLock<Verbosity>>,
    component_levels: Arc<RwLock<Vec<(String, Verbosity)>>>,
    recent: Arc<Mutex<VecDeque<String>>>,
    log_dir: PathBuf,
    log_file: PathBuf,
}

static GLOBAL: OnceLock<Arc<Inner>> = OnceLock::new();

/// Platform log directory. macOS `~/Library/Logs/<app>/`.
pub fn default_log_dir(app_name: &str) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join("Library").join("Logs").join(app_name)
    }
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join(app_name).join("logs")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join(app_name.to_ascii_lowercase().replace(' ', "-"))
            .join("logs")
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        PathBuf::from(".").join("logs")
    }
}

/// The active log directory, if [`init`] has run.
pub fn log_dir() -> Option<PathBuf> {
    GLOBAL.get().map(|g| g.log_dir.clone())
}

/// The active log file, if [`init`] has run.
pub fn log_file() -> Option<PathBuf> {
    GLOBAL.get().map(|g| g.log_file.clone())
}

// ---------- redaction ----------

fn scrubbers() -> &'static Vec<Regex> {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        vec![
            // PEM blocks.
            Regex::new(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----").unwrap(),
            // Authorization / Bearer headers and schemes (bearer first).
            Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._\-+/=~]+").unwrap(),
            Regex::new(r"(?i)\bbasic\s+[A-Za-z0-9+/=]+").unwrap(),
            Regex::new(r"(?i)\bauthorization\s*[:=]\s*(?:bearer\s+|basic\s+)?\S+").unwrap(),
            // key=value / key: value secrets.
            Regex::new(
                r#"(?i)\b(api[_-]?key|apikey|access[_-]?token|refresh[_-]?token|auth[_-]?token|id[_-]?token|token|secret|client[_-]?secret|password|passwd|pwd|credential|credentials|private[_-]?key|session[_-]?key|bearer[_-]?token)\b\s*[:=]\s*("[^"]*"|'[^']*'|[^\s,;]+)"#,
            ).unwrap(),
            // JSON-style "key": "value".
            Regex::new(
                r#"(?i)"(api[_-]?key|apikey|access[_-]?token|refresh[_-]?token|auth[_-]?token|token|secret|client[_-]?secret|password|credential|credentials|private[_-]?key)"\s*:\s*"[^"]*""#,
            ).unwrap(),
            // Known token shapes.
            Regex::new(r"\bsk-ant-[A-Za-z0-9_\-]{8,}").unwrap(),
            Regex::new(r"\bsk-proj-[A-Za-z0-9_\-]{8,}").unwrap(),
            Regex::new(r"\bsk-[A-Za-z0-9]{16,}").unwrap(),
            Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{8,}").unwrap(),
            Regex::new(r"\bgh[pousr]_[A-Za-z0-9]{16,}").unwrap(),
            Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{16,}").unwrap(),
            Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap(),
            Regex::new(r"\bAIza[0-9A-Za-z_\-]{20,}").unwrap(),
            Regex::new(r"\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}").unwrap(), // JWT
        ]
    })
}

const REDACTED: &str = "[REDACTED]";

/// Scrub secrets, tokens, keys and credentials from a string. Applied to every
/// line before it is written; safe to call directly. Never logs prompt text or
/// tool arguments by contract at call sites; this is defence in depth.
pub fn redact(input: &str) -> String {
    let mut out = input.to_string();
    for re in scrubbers() {
        out = re.replace_all(&out, REDACTED).into_owned();
    }
    out
}

// ---------- timestamps ----------

/// RFC-3339 UTC timestamp `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn format_timestamp(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let secs_of_day = secs % 86_400;
    let (y, mo, d) = civil_from_days(days);
    let h = secs_of_day / 3600;
    let m = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y, mo, d, h, m, s, millis
    )
}

pub fn now_timestamp() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format_timestamp(dur.as_secs(), dur.subsec_millis())
}

/// Howard Hinnant's civil_from_days. `days` since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------- rendering ----------

/// Render one record to a single line (no trailing newline). `color` adds ANSI.
pub fn render(record: &Record, color: bool) -> String {
    let ts = &record.timestamp;
    let tag = record.level.tag();
    let component = &record.component;
    let message = &record.message;
    let ids = render_context(&record.context);
    if color {
        format!(
            "\x1b[90m{ts}\x1b[0m {ansi}[{tag}]\x1b[0m \x1b[1m{component}\x1b[0m {message}{ids}",
            ansi = record.level.ansi(),
        )
    } else {
        format!("{ts} [{tag}] {component} {message}{ids}")
    }
}

fn render_context(ctx: &Context) -> String {
    if ctx.is_empty() {
        return String::new();
    }
    let mut s = String::new();
    if let Some(v) = &ctx.agent {
        s.push_str(&format!(" agent={v}"));
    }
    if let Some(v) = &ctx.channel {
        s.push_str(&format!(" channel={v}"));
    }
    if let Some(v) = &ctx.turn {
        s.push_str(&format!(" turn={v}"));
    }
    if let Some(v) = &ctx.request {
        s.push_str(&format!(" request={v}"));
    }
    if let Some(v) = &ctx.session {
        s.push_str(&format!(" session={v}"));
    }
    s
}

// ---------- private file creation ----------

/// Create `path` (and parents) if needed and, on unix, tighten the directory
/// itself to `0700` — including when it already existed with looser modes.
/// Logs carry agent/channel ids, approval events and command strings, so they
/// get the same private posture as the rest of the app's files (STRM-1095).
/// Non-unix keeps the default behaviour.
fn ensure_private_dir(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
}

/// Open `path` for appending, creating it `0600` on unix and tightening a
/// pre-existing file to `0600` on open.
fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

/// Write `contents` to `path` (truncate/create), `0600` on unix, tightening a
/// pre-existing file to `0600`.
fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    file.write_all(contents.as_bytes())
}

// ---------- init / logging ----------

/// Start the logger. Safe to call once; later calls are ignored. Creates the
/// log directory, applies `CC_LOG`, installs no panic hook (see
/// [`install_panic_hook`]). Returns the log directory.
pub fn init(mut config: Config) -> PathBuf {
    if let Some(g) = GLOBAL.get() {
        return g.log_dir.clone();
    }
    // CC_LOG env overrides (and can extend) configuration.
    if let Ok(spec) = std::env::var("CC_LOG") {
        apply_env_spec(&spec, &mut config);
    }
    // NO_COLOR convention + not-a-tty handled by caller, but honour env here.
    if std::env::var_os("NO_COLOR").is_some() {
        config.color_stderr = false;
    }
    let log_dir = config
        .log_dir
        .clone()
        .unwrap_or_else(|| default_log_dir(&config.app_name));
    ensure_private_dir(&log_dir);
    let log_file = log_dir.join(&config.file_name);

    // Crash marker: a previous `running` state means unclean exit.
    let marker = log_dir.join("session.state");
    let prev_unclean = std::fs::read_to_string(&marker)
        .map(|s| s.trim() == "running")
        .unwrap_or(false);
    let _ = write_private(&marker, "running");

    let queue = LogQueue::new(8192);
    let recent = Arc::new(Mutex::new(VecDeque::with_capacity(
        config.recent_capacity.min(4096),
    )));
    let recent_capacity = config.recent_capacity;
    let recent_for_worker = recent.clone();

    let sink = Sink {
        stderr: config.stderr,
        color_stderr: config.color_stderr,
        file: config.file.then(|| {
            RotatingFile::new(
                log_dir.clone(),
                config.file_name.clone(),
                config.max_bytes,
                config.max_files,
                config.total_cap_bytes,
            )
        }),
    };

    let stderr_level = Arc::new(RwLock::new(config.stderr_level.unwrap_or(config.max_level)));
    let file_level = Arc::new(RwLock::new(config.file_level.unwrap_or(config.max_level)));
    let component_levels = Arc::new(RwLock::new(config.component_levels.clone()));
    let inner = Arc::new(Inner {
        queue: queue.clone(),
        max_level: RwLock::new(config.max_level),
        stderr_level: stderr_level.clone(),
        file_level: file_level.clone(),
        component_levels: component_levels.clone(),
        recent,
        log_dir: log_dir.clone(),
        log_file,
    });

    let levels = WorkerLevels {
        stderr_level,
        file_level,
        component_levels,
    };
    // Worker thread owns all sinks; callers never block.
    std::thread::Builder::new()
        .name("chaos-log".to_string())
        .spawn(move || worker(queue, sink, recent_for_worker, recent_capacity, levels))
        .expect("spawn chaos-log worker");

    let _ = GLOBAL.set(inner);

    // Report unclean previous exit once the logger is up.
    if prev_unclean {
        log(
            Level::Warn,
            "startup",
            "previous session exited uncleanly (no clean shutdown recorded); see prior log lines and any crash record",
        );
    }
    log(
        Level::Info,
        "startup",
        format!("logging to {}", log_file_display(&log_dir)),
    );
    log_dir
}

fn log_file_display(dir: &Path) -> String {
    GLOBAL
        .get()
        .map(|g| g.log_file.display().to_string())
        .unwrap_or_else(|| dir.display().to_string())
}

/// Apply `CC_LOG` syntax: `level` or comma list `component=level`, e.g.
/// `CC_LOG=warn,chaos_core=trace`. `off` disables a scope.
pub fn apply_env_spec(spec: &str, config: &mut Config) {
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((component, level)) = part.split_once('=') {
            let component = component.trim();
            if let Some(v) = Verbosity::parse(level.trim()) {
                config.component_levels.push((component.to_string(), v));
            }
        } else if let Some(v) = Verbosity::parse(part) {
            config.max_level = v;
        }
    }
}

/// Current global max level (default for both sinks).
pub fn max_level() -> Verbosity {
    GLOBAL
        .get()
        .map(|g| *g.max_level.read().unwrap())
        .unwrap_or(Verbosity::AtLeast(Level::Info))
}

/// Set the global max level at runtime for both stderr and file sinks.
/// Returns previous global level.
pub fn set_max_level(v: Verbosity) -> Verbosity {
    if let Some(g) = GLOBAL.get() {
        let mut w = g.max_level.write().unwrap();
        let prev = *w;
        *w = v;
        *g.stderr_level.write().unwrap() = v;
        *g.file_level.write().unwrap() = v;
        prev
    } else {
        Verbosity::AtLeast(Level::Info)
    }
}

/// Set stderr verbosity only. File verbosity is unchanged.
pub fn set_stderr_level(v: Verbosity) {
    if let Some(g) = GLOBAL.get() {
        *g.stderr_level.write().unwrap() = v;
    }
}

/// Set file/recent verbosity only. Stderr verbosity is unchanged.
pub fn set_file_level(v: Verbosity) {
    if let Some(g) = GLOBAL.get() {
        *g.file_level.write().unwrap() = v;
    }
}

/// `--verbose` / `-v`: bump both sinks to `trace`. Returns previous global.
pub fn set_verbose(on: bool) -> Verbosity {
    set_max_level(if on {
        Verbosity::AtLeast(Level::Trace)
    } else {
        Verbosity::AtLeast(Level::Info)
    })
}

/// Per-component override. `component` is a prefix (`chaos_core` matches
/// `chaos_core.engine`). Longest matching prefix wins. Applied to both sinks.
pub fn set_component_level(component: impl Into<String>, v: Verbosity) {
    if let Some(g) = GLOBAL.get() {
        let mut w = g.component_levels.write().unwrap();
        let component = component.into();
        w.retain(|(c, _)| c != &component);
        w.push((component, v));
    }
}

/// Whether a record at `level` for `component` would be emitted to any sink.
pub fn enabled(component: &str, level: Level) -> bool {
    match GLOBAL.get() {
        Some(g) => enabled_for(g, component, level),
        None => Verbosity::AtLeast(Level::Info).permits(level),
    }
}

fn enabled_for(g: &Inner, component: &str, level: Level) -> bool {
    let comps = g.component_levels.read().unwrap();
    let stderr_v = verbosity_for_parts(*g.stderr_level.read().unwrap(), &comps, component);
    let file_v = verbosity_for_parts(*g.file_level.read().unwrap(), &comps, component);
    stderr_v.permits(level) || file_v.permits(level)
}

/// Log a line. Fire-and-forget; never fails; never blocks the caller.
pub fn log(level: Level, component: &str, message: impl fmt::Display) {
    log_with(level, component, message, Context::new());
}

/// Log a line with correlation ids.
pub fn log_with(level: Level, component: &str, message: impl fmt::Display, context: Context) {
    let component = component.to_string();
    match GLOBAL.get() {
        Some(g) => {
            if !enabled_for(g, &component, level) {
                return;
            }
            let message = redact(&message.to_string());
            let record = Record {
                timestamp: now_timestamp(),
                level,
                component,
                message,
                context,
            };
            // Non-blocking; if the worker has gone, drop silently.
            g.queue.try_push_record(record);
        }
        None => {
            // Pre-init fallback: plain stderr, observational only.
            if !Verbosity::AtLeast(Level::Info).permits(level) {
                return;
            }
            let record = Record {
                timestamp: now_timestamp(),
                level,
                component,
                message: redact(&message.to_string()),
                context,
            };
            let line = render(&record, false);
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }
}

/// Convenience macros.
#[macro_export]
macro_rules! error {
    ($component:expr, $($arg:tt)*) => { $crate::log($crate::Level::Error, $component, format!($($arg)*)) };
}
#[macro_export]
macro_rules! warn {
    ($component:expr, $($arg:tt)*) => { $crate::log($crate::Level::Warn, $component, format!($($arg)*)) };
}
#[macro_export]
macro_rules! info {
    ($component:expr, $($arg:tt)*) => { $crate::log($crate::Level::Info, $component, format!($($arg)*)) };
}
#[macro_export]
macro_rules! debug {
    ($component:expr, $($arg:tt)*) => { $crate::log($crate::Level::Debug, $component, format!($($arg)*)) };
}
#[macro_export]
macro_rules! trace {
    ($component:expr, $($arg:tt)*) => { $crate::log($crate::Level::Trace, $component, format!($($arg)*)) };
}

/// Block until the worker has written everything queued so far.
pub fn flush() {
    if let Some(g) = GLOBAL.get() {
        let (tx, rx) = mpsc::channel();
        g.queue.push_control(Msg::Flush(tx));
        let _ = rx.recv();
    }
}

/// Flush, mark clean shutdown, stop the worker.
pub fn shutdown() {
    if let Some(g) = GLOBAL.get() {
        let (tx, rx) = mpsc::channel();
        g.queue.push_control(Msg::Shutdown(tx));
        let _ = rx.recv();
        g.queue.close();
        // Clean shutdown marker.
        let marker = g.log_dir.join("session.state");
        let _ = write_private(&marker, "clean");
    }
}

/// Recently written lines (already redacted + rendered without colour).
pub fn recent_lines(n: usize) -> Vec<String> {
    GLOBAL
        .get()
        .map(|g| {
            let buf = g.recent.lock().unwrap();
            let skip = buf.len().saturating_sub(n);
            buf.iter().skip(skip).cloned().collect()
        })
        .unwrap_or_default()
}

// ---------- panic hook ----------

/// Install a panic hook that records panics with location and message in the
/// log (and stderr), then chains the previous hook. Does not change control
/// flow. Safe to call once.
pub fn install_panic_hook() {
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let message = panic_message(info);
        let line = format!(
            "{} [PANIC] crash panic at {location}: {message}",
            now_timestamp()
        );
        let line = redact(&line);
        // Best effort: direct stderr + synchronous file append; the worker may
        // be unwinding or gone. Never panic inside the hook.
        let _ = writeln!(std::io::stderr(), "{line}");
        if let Some(g) = GLOBAL.get() {
            let path = g.log_file.clone();
            if let Ok(mut f) = open_private_append(&path) {
                let _ = writeln!(f, "{line}");
            }
            let _ = write_private(&g.log_dir.join("session.state"), "running");
        }
        previous(info);
    }));
}

fn panic_message(info: &panic::PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

// ---------- sinks ----------

struct Sink {
    stderr: bool,
    color_stderr: bool,
    file: Option<RotatingFile>,
}

struct WorkerLevels {
    stderr_level: Arc<RwLock<Verbosity>>,
    file_level: Arc<RwLock<Verbosity>>,
    component_levels: Arc<RwLock<Vec<(String, Verbosity)>>>,
}

fn verbosity_for_parts(
    base: Verbosity,
    component_levels: &[(String, Verbosity)],
    component: &str,
) -> Verbosity {
    let mut best: Option<(usize, Verbosity)> = None;
    for (prefix, v) in component_levels.iter() {
        if component == prefix || component.starts_with(&format!("{prefix}.")) {
            let len = prefix.len();
            if best.is_none_or(|(l, _)| len > l) {
                best = Some((len, *v));
            }
        }
    }
    best.map(|(_, v)| v).unwrap_or(base)
}

fn worker(
    queue: Arc<LogQueue>,
    mut sink: Sink,
    recent: Arc<Mutex<VecDeque<String>>>,
    recent_capacity: usize,
    levels: WorkerLevels,
) {
    while let Some(msg) = queue.pop() {
        match msg {
            Msg::Record(record) => {
                let comps = levels.component_levels.read().unwrap().clone();
                let stderr_v = verbosity_for_parts(
                    *levels.stderr_level.read().unwrap(),
                    &comps,
                    &record.component,
                );
                let file_v = verbosity_for_parts(
                    *levels.file_level.read().unwrap(),
                    &comps,
                    &record.component,
                );
                let write_stderr = sink.stderr && stderr_v.permits(record.level);
                let write_file = sink.file.is_some() && file_v.permits(record.level);
                let write_recent = file_v.permits(record.level);
                if write_stderr {
                    let line = render(&record, sink.color_stderr);
                    let _ = writeln!(std::io::stderr(), "{line}");
                }
                if write_file || write_recent {
                    let plain = render(&record, false);
                    if write_file && let Some(file) = sink.file.as_mut() {
                        file.write_line(&plain);
                    }
                    if write_recent {
                        let mut buf = recent.lock().unwrap();
                        if buf.len() >= recent_capacity {
                            buf.pop_front();
                        }
                        buf.push_back(plain);
                    }
                }
            }
            Msg::Flush(ack) => {
                let _ = ack.send(());
            }
            Msg::Shutdown(ack) => {
                let (dropped, dropped_high) = queue.take_dropped();
                if dropped > 0 {
                    let detail = if dropped_high > 0 {
                        format!(" ({dropped_high} high-priority)")
                    } else {
                        String::new()
                    };
                    let record = Record {
                        timestamp: now_timestamp(),
                        level: Level::Warn,
                        component: "logger".into(),
                        message: format!(
                            "dropped {dropped} log records due to queue overflow{detail}"
                        ),
                        context: Context::new(),
                    };
                    let plain = render(&record, false);
                    if sink.stderr {
                        let line = render(&record, sink.color_stderr);
                        let _ = writeln!(std::io::stderr(), "{line}");
                    }
                    if let Some(file) = sink.file.as_mut() {
                        file.write_line(&plain);
                    }
                    let mut buf = recent.lock().unwrap();
                    if buf.len() >= recent_capacity {
                        buf.pop_front();
                    }
                    buf.push_back(plain);
                }
                let _ = ack.send(());
                break;
            }
        }
    }
}

/// Size-rotating append-only log file. Keeps `max_files` rotated siblings and
/// prunes total size to `total_cap_bytes`.
struct RotatingFile {
    dir: PathBuf,
    name: String,
    max_bytes: u64,
    max_files: usize,
    total_cap_bytes: u64,
    current_size: u64,
    file: Option<std::fs::File>,
}

impl RotatingFile {
    fn new(
        dir: PathBuf,
        name: String,
        max_bytes: u64,
        max_files: usize,
        total_cap_bytes: u64,
    ) -> Self {
        ensure_private_dir(&dir);
        let path = dir.join(&name);
        let current_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let file = open_private_append(&path).ok();
        RotatingFile {
            dir,
            name,
            max_bytes,
            max_files,
            total_cap_bytes,
            current_size,
            file,
        }
    }

    fn active_path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }

    fn rotated_path(&self, n: usize) -> PathBuf {
        let stem = self.name.trim_end_matches(".log");
        self.dir.join(format!("{stem}.{n}.log"))
    }

    fn write_line(&mut self, line: &str) {
        let bytes = line.len() as u64 + 1;
        if self.current_size > 0 && self.current_size + bytes > self.max_bytes {
            self.rotate();
        }
        if let Some(f) = self.file.as_mut()
            && writeln!(f, "{line}").is_ok()
        {
            self.current_size += bytes;
            let _ = f.flush();
        }
        self.prune_total();
    }

    fn rotate(&mut self) {
        self.file = None;
        // Shift .N -> .N+1, drop the oldest.
        if self.max_files == 0 {
            let _ = std::fs::remove_file(self.active_path());
        } else {
            let _ = std::fs::remove_file(self.rotated_path(self.max_files));
            for n in (1..self.max_files).rev() {
                let from = self.rotated_path(n);
                let to = self.rotated_path(n + 1);
                if from.exists() {
                    let _ = std::fs::rename(&from, &to);
                }
            }
            let _ = std::fs::rename(self.active_path(), self.rotated_path(1));
        }
        self.current_size = 0;
        self.file = open_private_append(&self.active_path()).ok();
        self.prune_total();
    }

    fn prune_total(&self) {
        // Gather (modified, size, path), prune oldest until under cap. Never
        // remove the active file.
        let active = self.active_path();
        let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                let is_log = name == self.name
                    || (name.starts_with(self.name.trim_end_matches(".log"))
                        && name.ends_with(".log"));
                if !is_log {
                    continue;
                }
                if let Ok(meta) = entry.metadata() {
                    files.push((meta.modified().unwrap_or(UNIX_EPOCH), meta.len(), path));
                }
            }
        }
        let total: u64 = files.iter().map(|f| f.1).sum();
        if total <= self.total_cap_bytes {
            return;
        }
        files.sort_by_key(|f| f.0);
        let mut total = total;
        for (_, size, path) in files {
            if total <= self.total_cap_bytes {
                break;
            }
            if path == active {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
            }
        }
    }
}

#[cfg(test)]
mod tests;
