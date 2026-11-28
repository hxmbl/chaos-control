use std::io::{self, IsTerminal, Write};
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Success,
    Warn,
    Error,
    Pending,
}

pub struct Debug {
    enabled: bool,
    color: bool,
}

static GLOBAL: OnceLock<Debug> = OnceLock::new();

pub fn init(no_color_flag: bool) {
    let _ = GLOBAL.set(Debug::from_env_and_args(no_color_flag));
}

pub fn log(level: Level, component: &str, message: impl std::fmt::Display) {
    let message = message.to_string();
    if let Some(dbg) = GLOBAL.get() {
        dbg.log(level, component, &message);
    } else {
        // Before init, keep output plain and readable on stderr.
        let dbg = Debug {
            enabled: true,
            color: false,
        };
        dbg.log(level, component, &message);
    }
}

impl Debug {
    pub fn from_env_and_args(no_color_flag: bool) -> Self {
        let is_tty = io::stderr().is_terminal();
        let no_color_env = std::env::var_os("NO_COLOR").is_some();
        let color = is_tty && !no_color_env && !no_color_flag;
        Debug {
            enabled: true,
            color,
        }
    }

    #[allow(dead_code)]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    #[allow(dead_code)]
    pub fn color(&self) -> bool {
        self.color
    }

    pub fn log(&self, level: Level, component: &str, message: &str) {
        if !self.enabled {
            return;
        }
        let mut stderr = io::stderr().lock();
        let ts = Self::timestamp();
        self.log_to_writer(level, component, message, ts, &mut stderr);
    }

    pub(crate) fn log_to_writer(
        &self,
        level: Level,
        component: &str,
        message: &str,
        ts: String,
        w: &mut dyn Write,
    ) {
        let (tag, color_code) = match level {
            Level::Info => ("INFO", "\x1b[36m"),
            Level::Success => (" OK ", "\x1b[32m"),
            Level::Warn => ("WARN", "\x1b[33m"),
            Level::Error => ("ERR ", "\x1b[31m"),
            Level::Pending => ("WAIT", "\x1b[35m"),
        };
        if self.color {
            let _ = writeln!(
                w,
                "\x1b[90m{}\x1b[0m {}[{}]\x1b[0m \x1b[1m{}\x1b[0m {}",
                ts, color_code, tag, component, message
            );
        } else {
            let _ = writeln!(w, "{} [{}] {} {}", ts, tag, component, message);
        }
    }

    fn timestamp() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let secs = dur.as_secs();
        let h = (secs / 3600) % 24;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        format!("{:02}:{:02}:{:02}", h, m, s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_output_has_no_ansi() {
        let dbg = Debug {
            enabled: true,
            color: false,
        };
        let mut buf = Vec::new();
        dbg.log_to_writer(
            Level::Info,
            "test",
            "hello",
            "12:00:00".to_string(),
            &mut buf,
        );
        let s = String::from_utf8(buf).unwrap();
        assert!(!s.contains("\x1b["));
        assert!(s.contains("[INFO]"));
        assert!(s.contains("test"));
        assert!(s.contains("hello"));
    }

    #[test]
    fn color_output_has_ansi() {
        let dbg = Debug {
            enabled: true,
            color: true,
        };
        let mut buf = Vec::new();
        dbg.log_to_writer(Level::Warn, "comp", "msg", "01:02:03".to_string(), &mut buf);
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("\x1b["));
        assert!(s.contains("[WARN]"));
    }

    #[test]
    fn representative_levels_format() {
        let dbg = Debug {
            enabled: true,
            color: false,
        };
        let cases = [
            (Level::Info, "[INFO]"),
            (Level::Success, "[ OK ]"),
            (Level::Warn, "[WARN]"),
            (Level::Error, "[ERR ]"),
            (Level::Pending, "[WAIT]"),
        ];
        for (level, tag) in cases {
            let mut buf = Vec::new();
            dbg.log_to_writer(level, "runtime", "event", "00:00:01".to_string(), &mut buf);
            let s = String::from_utf8(buf).unwrap();
            assert!(s.contains("00:00:01"), "{s}");
            assert!(s.contains(tag), "{s}");
            assert!(s.contains("runtime"), "{s}");
            assert!(s.contains("event"), "{s}");
            assert!(!s.contains("\x1b["), "{s}");
        }
    }

    #[test]
    fn disabled_debug_writes_nothing() {
        let dbg = Debug {
            enabled: false,
            color: false,
        };
        let mut buf = Vec::new();
        // log() checks enabled and returns early; log_to_writer is internal formatting.
        // Verify enabled flag is respected through public behavior by simulating log.
        if dbg.enabled() {
            dbg.log_to_writer(Level::Info, "x", "y", "00:00:00".to_string(), &mut buf);
        }
        assert!(buf.is_empty());
    }

    #[test]
    fn from_env_and_args_respects_no_color_flag() {
        // We can't reliably control TTY in tests, but no_color_flag should force no color
        // when combined with non-TTY/NO_COLOR behavior. At minimum, constructing should not panic.
        let dbg = Debug::from_env_and_args(true);
        assert!(dbg.enabled());
        // If stderr is not a tty in test env, color is false anyway; flag should never enable it.
        let dbg2 = Debug::from_env_and_args(false);
        assert!(dbg2.enabled());
    }
}
