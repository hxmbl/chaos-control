//! Env-gated smoke mode for the packaged macOS app startup smoke test
//! (STRM-996). When `CHAOS_CONTROL_SMOKE=1`, the app prints explicit marker
//! lines on stdout (`CHAOS_CONTROL_SMOKE: <event>`) and quits cleanly on its
//! own after a short delay, so a harness can verify packaged startup without
//! a human at the keyboard. `CHAOS_CONTROL_SMOKE_PICKER` drives the startup
//! directory picker through its normal paths: `dismiss` or `confirm:<path>`.

use std::path::PathBuf;
use std::time::Duration;

/// Enables smoke mode when set to `1` (or `true`).
pub const SMOKE_ENV: &str = "CHAOS_CONTROL_SMOKE";
/// Drives the startup directory picker: `dismiss` or `confirm:<path>`.
pub const PICKER_ENV: &str = "CHAOS_CONTROL_SMOKE_PICKER";
/// Prefix of every smoke marker line printed on stdout.
pub const MARKER_PREFIX: &str = "CHAOS_CONTROL_SMOKE: ";

/// How long after the startup window opens the app waits before quitting,
/// giving the picker action and any project open time to settle.
pub const QUIT_DELAY: Duration = Duration::from_secs(5);

/// What smoke mode asks the startup directory picker to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerAction {
    Dismiss,
    Confirm(PathBuf),
}

/// Smoke-mode settings parsed from the environment. `None` means smoke mode
/// is off and the app behaves normally.
#[derive(Debug, Clone)]
pub struct SmokeConfig {
    pub picker: Option<PickerAction>,
    pub quit_delay: Duration,
}

impl SmokeConfig {
    pub fn from_env() -> Option<Self> {
        Self::parse(
            std::env::var(SMOKE_ENV).ok(),
            std::env::var(PICKER_ENV).ok(),
        )
    }

    fn parse(enabled: Option<String>, picker: Option<String>) -> Option<Self> {
        match enabled.as_deref() {
            Some("1") | Some("true") => {}
            _ => return None,
        }
        let picker = picker.as_deref().and_then(parse_picker_action);
        Some(Self {
            picker,
            quit_delay: QUIT_DELAY,
        })
    }
}

/// The picker action requested by `CHAOS_CONTROL_SMOKE_PICKER`, if smoke mode
/// is on and the value is valid.
pub fn picker_action_from_env() -> Option<PickerAction> {
    SmokeConfig::from_env()?.picker
}

fn parse_picker_action(value: &str) -> Option<PickerAction> {
    if value == "dismiss" {
        return Some(PickerAction::Dismiss);
    }
    if let Some(path) = value.strip_prefix("confirm:")
        && !path.is_empty()
    {
        return Some(PickerAction::Confirm(PathBuf::from(path)));
    }
    eprintln!(
        "smoke: ignoring invalid {PICKER_ENV}={value:?} (expected 'dismiss' or 'confirm:<path>')"
    );
    None
}

/// Prints a smoke marker line on stdout and flushes, so a harness reading
/// the process output sees it immediately.
pub fn mark(event: &str) {
    println!("{MARKER_PREFIX}{event}");
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_mode_is_off_unless_explicitly_enabled() {
        assert!(SmokeConfig::parse(None, None).is_none());
        assert!(SmokeConfig::parse(Some("0".into()), None).is_none());
        assert!(SmokeConfig::parse(Some("yes".into()), None).is_none());
    }

    #[test]
    fn smoke_mode_without_picker_action() {
        let config = SmokeConfig::parse(Some("1".into()), None).unwrap();
        assert!(config.picker.is_none());
        assert_eq!(config.quit_delay, QUIT_DELAY);
    }

    #[test]
    fn parses_dismiss_and_confirm_picker_actions() {
        let config = SmokeConfig::parse(Some("1".into()), Some("dismiss".into())).unwrap();
        assert_eq!(config.picker, Some(PickerAction::Dismiss));

        let config =
            SmokeConfig::parse(Some("true".into()), Some("confirm:/tmp/project".into())).unwrap();
        assert_eq!(
            config.picker,
            Some(PickerAction::Confirm(PathBuf::from("/tmp/project")))
        );
    }

    #[test]
    fn invalid_picker_values_are_ignored() {
        let config = SmokeConfig::parse(Some("1".into()), Some("bogus".into())).unwrap();
        assert!(config.picker.is_none());
        let config = SmokeConfig::parse(Some("1".into()), Some("confirm:".into())).unwrap();
        assert!(config.picker.is_none());
    }
}
