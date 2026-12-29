//! STRM-1082: stop the whole room at once without changing lifecycle, and
//! hold new work when the disk is below the preflight floor.

mod common;

use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use chaos_core::{
    host::HostConfig,
    lifecycle::LifecycleState,
    types::{ObligationState, Origin},
};
use common::*;
use serde_json::json;

fn batches_in(state: &'static str, n: i64) -> impl Fn(&rusqlite::Connection) -> bool + Clone {
    move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = ?1",
            [state],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            == n
    }
}

async fn wait_prompts(h: &Harness, handle: &str, n: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while h.prompts(handle).len() < n {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {n} prompt(s); got {:#?}",
            h.prompts(handle)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_all_interrupts_holds_dispatch_and_resume_pumps_queued_work() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [{"gate": "never"}, {"text": "never finishes"}]},
                {"steps": [send_reply("after resume")]}
            ]})),
        )
        .await;
    let first = h.say("@bot start working").await;
    wait_prompts(&h, "bot", 1).await;
    h.until("first turn in flight", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state IN ('dispatched', 'accepted')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            == 1
    })
    .await;

    let outcomes = h.core.stop_all().await.unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].0, bot.id);
    assert!(h.core.room_stopped().await.unwrap());
    // Lifecycle is deliberately unchanged.
    assert_eq!(
        h.core.agent_lifecycle(bot.id).await.unwrap(),
        LifecycleState::Active
    );
    h.until("interrupted batch settled", batches_in("settled", 1))
        .await;
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert!(
        st.presence
            .as_deref()
            .is_some_and(|p| p.contains("room stopped")),
        "room stop is visible: {st:?}"
    );

    // A new ping queues but does not dispatch while the room is stopped.
    let second = h.say("@bot another job").await;
    h.quiesce().await;
    assert_eq!(h.prompts("bot").len(), 1, "no new prompt while stopped");
    h.until("queued batch pending", batches_in("pending", 1))
        .await;

    h.core.resume_all().await.unwrap();
    assert!(!h.core.room_stopped().await.unwrap());
    wait_prompts(&h, "bot", 2).await;
    let reply = h.wait_message("reply after resume", Some(bot.id)).await;
    assert_eq!(&*reply.body, "after resume");
    assert_eq!(reply.reply_to, Some(second.id));
    h.until("second turn settled", batches_in("settled", 2))
        .await;
    assert_eq!(
        h.obligation(bot.id, first.id).await,
        Some(ObligationState::Unmet),
        "the interrupted first turn was settled as interrupted"
    );
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert!(
        !st.presence
            .as_deref()
            .is_some_and(|p| p.contains("room stopped")),
        "resume clears the stop presence: {st:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disk_floor_holds_dispatch_with_one_notice_and_retries_when_space_frees() {
    let free = Arc::new(AtomicU64::new(100));
    let probe_free = free.clone();
    let mut h = Harness::new_with_config(HostConfig {
        disk_floor_bytes: 1_000,
        disk_free_probe: Some(Arc::new(move |_path: &Path| {
            Some(probe_free.load(Ordering::SeqCst))
        })),
        ..Default::default()
    })
    .await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [send_reply("ran when disk freed")]}]})),
        )
        .await;
    let ping = h.say("@bot do the work").await;
    h.quiesce().await;

    assert_eq!(
        h.prompts("bot").len(),
        0,
        "no harness starts below the floor"
    );
    h.until("batch stays pending", batches_in("pending", 1))
        .await;
    let notices: Vec<_> = h
        .history()
        .await
        .into_iter()
        .filter(|m| m.origin == Origin::System)
        .collect();
    assert_eq!(notices.len(), 1, "one disk notice: {notices:?}");
    assert!(
        notices[0]
            .body
            .contains("disk space is below the safety floor"),
        "{}",
        notices[0].body
    );
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert!(
        st.presence
            .as_deref()
            .is_some_and(|p| p.contains("disk floor")),
        "presence shows the disk hold: {st:?}"
    );

    // Still below the floor after a retry interval: no prompt, still one notice.
    h.advance(60_000).await;
    assert_eq!(h.prompts("bot").len(), 0);
    assert_eq!(
        h.history()
            .await
            .into_iter()
            .filter(|m| m.origin == Origin::System)
            .count(),
        1
    );

    // Once space is back, the next retry dispatches the queued work.
    free.store(10_000, Ordering::SeqCst);
    h.advance(60_000).await;
    wait_prompts(&h, "bot", 1).await;
    let reply = h.wait_message("reply after disk frees", Some(bot.id)).await;
    assert_eq!(&*reply.body, "ran when disk freed");
    assert_eq!(reply.reply_to, Some(ping.id));
    h.until("turn settled", batches_in("settled", 1)).await;
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert!(
        !st.presence
            .as_deref()
            .is_some_and(|p| p.contains("disk floor")),
        "presence clears after a successful dispatch: {st:?}"
    );
}
