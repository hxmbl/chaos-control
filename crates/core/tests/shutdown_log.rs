//! #207: shutdown logs each step as counts — sessions to close/closed,
//! pending removals found/handed off, jobs waited on, quitting — so a silent
//! skip and a silent success no longer look identical.
mod common;

use std::{fs, time::SystemTime};

use common::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_logs_each_step_as_counts() {
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cc-shutdown-log-{}-{nonce}", std::process::id()));
    chaos_log::init(chaos_log::Config {
        log_dir: Some(dir.clone()),
        stderr: false,
        ..Default::default()
    });
    let mut h = Harness::new().await;
    h.agent(
        "one",
        script(json!({"turns": [{"steps": [{"text": "ONE_DONE"}]}]})),
    )
    .await;
    h.agent(
        "two",
        script(json!({"turns": [{"steps": [{"text": "TWO_DONE"}]}]})),
    )
    .await;
    // Sessions open on first dispatch; without this the slots are still
    // opening and there is nothing to close.
    h.say("@one hello").await;
    h.say("@two hello").await;
    h.quiesce().await;

    h.core.shutdown().await;
    chaos_log::shutdown();
    let log = fs::read_to_string(dir.join("chaos-control.log")).unwrap();
    fs::remove_dir_all(dir).unwrap();

    for expected in [
        "shutdown: sessions_to_close=2",
        "shutdown: sessions_closed=2 errors=0",
        "shutdown: pending_removals_found=0",
        "shutdown: removals_handed_to_worker=0",
        "shutdown: jobs_waited_on=0",
        "shutdown: quitting",
    ] {
        assert!(
            log.contains(expected),
            "missing {expected:?} in log:\n{log}"
        );
    }
}
