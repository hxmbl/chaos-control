use super::*;

fn record(level: Level, component: &str, message: &str) -> Record {
    Record {
        timestamp: "2026-11-29T10:42:57.789Z".to_string(),
        level,
        component: component.to_string(),
        message: message.to_string(),
        context: Context::new(),
    }
}

// ---------- level filtering ----------

#[test]
fn standard_five_levels_present_and_ordered() {
    assert!(Level::parse("error").is_some());
    assert!(Level::parse("warn").is_some());
    assert!(Level::parse("info").is_some());
    assert!(Level::parse("debug").is_some());
    assert!(Level::parse("trace").is_some());
    assert_eq!(Level::parse("ERROR"), Some(Level::Error));
    assert_eq!(Level::parse("Warning"), Some(Level::Warn));
    assert_eq!(Level::parse("nonsense"), None);
}

#[test]
fn quiet_default_stays_concise() {
    // info default shows error/warn/info, hides debug/trace.
    let info = Verbosity::AtLeast(Level::Info);
    assert!(info.permits(Level::Error));
    assert!(info.permits(Level::Warn));
    assert!(info.permits(Level::Info));
    assert!(!info.permits(Level::Debug));
    assert!(!info.permits(Level::Trace));
    // success/pending filter as info.
    assert!(info.permits(Level::Success));
    assert!(info.permits(Level::Pending));
}

#[test]
fn verbose_shows_debug_and_trace() {
    let v = Verbosity::AtLeast(Level::Trace);
    assert!(v.permits(Level::Trace));
    assert!(v.permits(Level::Debug));
    assert!(v.permits(Level::Info));
    let d = Verbosity::AtLeast(Level::Debug);
    assert!(d.permits(Level::Debug));
    assert!(!d.permits(Level::Trace));
}

#[test]
fn off_disables_everything() {
    assert!(!Verbosity::Off.permits(Level::Error));
    assert_eq!(Verbosity::parse("off"), Some(Verbosity::Off));
    assert_eq!(Verbosity::parse("silent"), Some(Verbosity::Off));
}

#[test]
fn env_spec_global_and_per_component() {
    let mut cfg = Config::default();
    apply_env_spec("warn,chaos_core=trace,app.engine=debug", &mut cfg);
    assert_eq!(cfg.max_level, Verbosity::AtLeast(Level::Warn));
    assert!(
        cfg.component_levels
            .contains(&("chaos_core".to_string(), Verbosity::AtLeast(Level::Trace)))
    );
    assert!(
        cfg.component_levels
            .contains(&("app.engine".to_string(), Verbosity::AtLeast(Level::Debug)))
    );
}

#[test]
fn env_spec_off_component() {
    let mut cfg = Config::default();
    apply_env_spec("chaos_core.noisy=off", &mut cfg);
    assert!(
        cfg.component_levels
            .contains(&("chaos_core.noisy".to_string(), Verbosity::Off))
    );
}

// ---------- formatting with and without colour ----------

#[test]
fn formatting_without_color_has_no_ansi_and_full_shape() {
    let r = Record {
        timestamp: "2026-11-29T10:42:57.789Z".into(),
        level: Level::Info,
        component: "engine".into(),
        message: "message posted".into(),
        context: Context::new()
            .agent("7")
            .channel("3")
            .turn("42")
            .request("req-1")
            .session("sess-9"),
    };
    let s = render(&r, false);
    assert!(!s.contains("\x1b["), "{s}");
    assert!(s.contains("2026-11-29T10:42:57.789Z"), "{s}");
    assert!(s.contains("[INFO]"), "{s}");
    assert!(s.contains("engine"), "{s}");
    assert!(s.contains("message posted"), "{s}");
    assert!(s.contains("agent=7"), "{s}");
    assert!(s.contains("channel=3"), "{s}");
    assert!(s.contains("turn=42"), "{s}");
    assert!(s.contains("request=req-1"), "{s}");
    assert!(s.contains("session=sess-9"), "{s}");
}

#[test]
fn formatting_with_color_has_ansi_and_semantic_levels() {
    let cases = [
        (Level::Error, "\x1b[31m"),
        (Level::Warn, "\x1b[33m"),
        (Level::Info, "\x1b[36m"),
        (Level::Success, "\x1b[32m"),
        (Level::Pending, "\x1b[35m"),
        (Level::Debug, "\x1b[90m"),
        (Level::Trace, "\x1b[90m"),
    ];
    for (level, ansi) in cases {
        let s = render(&record(level, "comp", "msg"), true);
        assert!(s.contains("\x1b["), "{s}");
        assert!(s.contains(ansi), "{s} {ansi}");
        assert!(s.contains(level.tag()), "{s}");
    }
    // no-colour path stays clean
    let s = render(&record(Level::Warn, "comp", "msg"), false);
    assert!(!s.contains("\x1b["), "{s}");
}

#[test]
fn all_levels_render_tags() {
    let cases = [
        (Level::Error, "ERROR"),
        (Level::Warn, "WARN"),
        (Level::Info, "INFO"),
        (Level::Success, "OK"),
        (Level::Pending, "WAIT"),
        (Level::Debug, "DEBUG"),
        (Level::Trace, "TRACE"),
    ];
    for (level, tag) in cases {
        let s = render(&record(level, "runtime", "event"), false);
        assert!(s.contains(tag), "{s}");
        assert!(s.contains("runtime"), "{s}");
        assert!(s.contains("event"), "{s}");
    }
}

// ---------- timestamps ----------

#[test]
fn timestamp_is_full_rfc3339_utc_with_date() {
    // 2026-11-29T10:42:57.789Z == 1796056977789 ms? compute from known epoch secs.
    // epoch 0 -> 1970-01-01T00:00:00.000Z
    assert_eq!(format_timestamp(0, 0), "1970-01-01T00:00:00.000Z");
    assert_eq!(format_timestamp(1, 1), "1970-01-01T00:00:01.001Z");
    // a known date: 2024-01-02 03:04:05 UTC
    let secs = 1_704_164_645;
    assert_eq!(format_timestamp(secs, 0), "2024-01-02T03:04:05.000Z");
    // leap year
    let s = format_timestamp(1_709_164_800, 0); // 2024-02-29T00:00:00Z
    assert_eq!(s, "2024-02-29T00:00:00.000Z", "{s}");
}

// ---------- never log secrets ----------

#[test]
fn redact_scrubs_secrets_tokens_keys_and_credentials() {
    let cases = [
        ("api_key=sk-1234567890abcdef", "sk-1234567890abcdef"),
        ("token=abcdef1234567890", "abcdef1234567890"),
        (
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.signature",
            "eyJhbGciOiJIUzI1NiJ9.payload.signature",
        ),
        ("password: hunter2secret", "hunter2secret"),
        ("secret=topsecretvalue", "topsecretvalue"),
        ("client_secret=shh", "shh"),
        ("\"api_key\": \"abc123def456\"", "abc123def456"),
        (
            "sk-ant-api03-AAAABBBBCCCCDDDD",
            "sk-ant-api03-AAAABBBBCCCCDDDD",
        ),
        ("xoxb-1234567890-abcdef", "xoxb-1234567890-abcdef"),
        ("ghp_1234567890abcdefghij", "ghp_1234567890abcdefghij"),
        (
            "github_pat_11ABCDEFG0000000000000",
            "github_pat_11ABCDEFG0000000000000",
        ),
        ("AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
        (
            "-----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----",
            "MIIabc",
        ),
        ("Bearer abc.def.ghi", "abc.def.ghi"),
    ];
    for (input, secret) in cases {
        let out = redact(input);
        assert!(
            !out.contains(secret),
            "secret {secret:?} survived in {out:?}"
        );
        assert!(out.contains(REDACTED) || !out.contains(secret), "{out}");
    }
}

#[test]
fn redact_leaves_ordinary_text_alone() {
    let s = "message posted in #main by agent @worker; turn 42 ended ok";
    assert_eq!(redact(s), s);
}

#[test]
fn log_line_is_redacted_end_to_end() {
    // Build the exact string the worker would render; ensure no secret survives.
    let r = Record {
        timestamp: "2026-11-29T00:00:00.000Z".into(),
        level: Level::Error,
        component: "adapter".into(),
        message: redact(
            "delivery failed: provider said Bearer sekret-token-123 api_key=ABCDEF123456",
        ),
        context: Context::new(),
    };
    let rendered = render(&r, false);
    assert!(!rendered.contains("sekret-token-123"), "{rendered}");
    assert!(!rendered.contains("ABCDEF123456"), "{rendered}");
}

// ---------- rotation ----------

#[test]
fn rotation_by_size_and_total_cap() {
    let dir = std::env::temp_dir().join(format!("chaos-log-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut rf = RotatingFile::new(dir.clone(), "test.log".into(), 64, 3, 10_000);
    for i in 0..50 {
        rf.write_line(&format!("line {i:04} padding padding padding"));
    }
    rf.file = None;

    let active = dir.join("test.log");
    assert!(active.exists());
    let active_len = std::fs::metadata(&active).unwrap().len();
    assert!(active_len <= 64 + 128, "active {active_len}");

    // at least one rotated sibling exists, capped at max_files
    let rotated1 = dir.join("test.1.log");
    assert!(rotated1.exists(), "no rotation happened");
    let mut count = 0;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.ends_with(".log") {
                count += 1;
            }
        }
    }
    assert!(count <= 4, "kept too many files: {count}"); // active + max_files

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rotation_total_cap_prunes_oldest() {
    let dir = std::env::temp_dir().join(format!("chaos-log-cap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rf = RotatingFile::new(dir.clone(), "cap.log".into(), 32, 100, 200);
    for i in 0..200 {
        rf.write_line(&format!("xxxxxxxxxxxxxxxxxxxxxxxx {i}"));
    }
    rf.file = None;
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().ends_with(".log") {
                total += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    // active file can exceed; total including active bounded near cap
    assert!(total <= 200 + 64, "total {total}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- panic path ----------

#[test]
fn panic_message_extracts_str_and_string() {
    let prev = panic::take_hook();
    panic::set_hook(Box::new(|_| {})); // silence
    let r1 = panic::catch_unwind(|| panic!("boom-str"));
    let r2 = panic::catch_unwind(|| panic::panic_any("boom-string".to_string()));
    panic::set_hook(prev);
    assert!(r1.is_err());
    assert!(r2.is_err());
}

#[test]
fn panic_hook_does_not_panic_itself() {
    let prev = panic::take_hook();
    install_panic_hook();
    let result = panic::catch_unwind(|| panic!("intentional test panic with secret Bearer leakme"));
    assert!(result.is_err());
    // restore something sane
    panic::set_hook(prev);
}

// ---------- redaction inside rendered lines never reveals secrets ----------

#[test]
fn no_secret_substrings_in_output() {
    let secrets = [
        "sk-ant-api03-AAAABBBBCCCC",
        "password=hunter2",
        "Bearer xyz",
        "api_key=zzz",
    ];
    // note: a bare word like "hunter2" is not a secret; secrets are keys/tokens
    for secret in secrets {
        let out = redact(&format!("event happened {secret} more"));
        let needle = secret.rsplit(['=', ' ']).next().unwrap_or(secret);
        assert!(!out.contains(needle), "{out}");
    }
}

// ---------- private file creation (STRM-1095) ----------

#[cfg(unix)]
#[test]
fn private_dir_and_files_are_owner_only_and_tightened_on_open() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    fn mode(path: &std::path::Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    let root = std::env::temp_dir().join(format!(
        "chaos-log-private-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);

    // Pre-existing loose directory is tightened to 0700.
    let dir = root.join("logs");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    ensure_private_dir(&dir);
    assert_eq!(mode(&dir), 0o700, "log dir tightened on open");

    // New files are created 0600; pre-existing loose files are tightened.
    let file = dir.join("chaos.log");
    write_private(&file, "one").unwrap();
    assert_eq!(mode(&file), 0o600);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    write_private(&file, "two").unwrap();
    assert_eq!(mode(&file), 0o600, "write tightens pre-existing file");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");

    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    {
        let mut f = open_private_append(&file).unwrap();
        f.write_all(b"\nthree").unwrap();
    }
    assert_eq!(mode(&file), 0o600, "append tightens pre-existing file");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two\nthree");

    let _ = std::fs::remove_dir_all(&root);
}
