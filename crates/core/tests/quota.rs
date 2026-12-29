//! STRM-1076: running out of usage is its own state, named in the room.
//!
//! Through the real engine, store, host and ACP adapter against the scripted
//! fake agent with a manual clock (see `common`): a quota error before
//! acceptance (the batch stays pending) and after acceptance (the batch fails)
//! both go red as "out of usage", post one room notice, are not retried
//! automatically, and an ordinary ping retries them.

mod common;

use chaos_core::{engine::CoreEvent, types::*};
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_before_acceptance_shows_reset_time_one_notice_and_ping_retries() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [{"error": "usage limit reached; resets 2027-01-01 00:00 UTC"}]},
                {"steps": [send_reply("back")]}
            ]})),
        )
        .await;
    let ping = h.say("@bot hello").await;
    let notice = h.wait_message("quota notice", None).await;
    assert!(
        notice.body.contains("out of usage"),
        "notice names the state: {}",
        notice.body
    );
    assert!(
        notice.body.contains("2027-01-01 00:00 UTC"),
        "notice carries the reset hint: {}",
        notice.body
    );
    assert!(
        notice.body.contains("usage limit reached"),
        "notice keeps the harness's reason: {}",
        notice.body
    );

    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_eq!(st.glow, Glow::Unresponsive);
    assert_eq!(
        st.presence.as_deref(),
        Some("out of usage · resets 2027-01-01 00:00 UTC")
    );
    // Before acceptance the batch is still pending, not failed.
    assert_eq!(h.prompts("bot").len(), 1);
    h.until("pending batch", batches_in("pending", 1)).await;
    assert_eq!(
        h.count("SELECT COUNT(*) FROM batches WHERE state = 'failed'")
            .await,
        0
    );
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        1
    );

    // No retry storm and no automatic dispatch while out of usage.
    h.advance(60_000).await;
    h.say("ordinary chatter, no ping").await;
    h.quiesce().await;
    assert_eq!(h.prompts("bot").len(), 1);
    assert_eq!(h.count("SELECT attempts FROM batches").await, 1);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        1
    );
    assert_eq!(
        h.core.status(bot.id, h.main).await.unwrap().glow,
        Glow::Unresponsive
    );

    // A ping clears the quota state and retries the pending batch; the fake
    // answers the first owed trigger in that batch.
    h.say("@bot try again").await;
    let reply = h.wait_message("reply after ping", Some(bot.id)).await;
    assert_eq!(reply.reply_to, Some(ping.id));
    assert_eq!(&*reply.body, "back");
    h.until("turn settled", batches_in("settled", 1)).await;
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Satisfied)
    );
    assert_eq!(h.prompts("bot").len(), 2);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        1
    );
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_ne!(st.glow, Glow::Unresponsive, "{st:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_quota_error_is_one_episode_and_recovers_on_ping() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [{"text": "Starting."}, {"error": "quota exhausted"}]},
                {"steps": [{"text": "Starting."}, {"error": "quota exhausted"}]},
                {"steps": [send_reply("back")]}
            ]})),
        )
        .await;
    h.say("@bot go").await;
    h.until("first quota failure", batches_in("failed", 1))
        .await;
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_eq!(st.glow, Glow::Unresponsive);
    assert_eq!(st.presence.as_deref(), Some("out of usage"));
    let notes: Vec<_> = h
        .history()
        .await
        .into_iter()
        .filter(|m| m.origin == Origin::System)
        .collect();
    assert_eq!(notes.len(), 1, "one room notice: {notes:#?}");
    assert!(notes[0].body.contains("out of usage"), "{}", notes[0].body);
    assert!(
        notes[0].body.contains("quota exhausted"),
        "{}",
        notes[0].body
    );
    // Accepted turns are not retried automatically.
    h.advance(60_000).await;
    assert_eq!(h.prompts("bot").len(), 1);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        1
    );

    // A ping retries; the same quota error is still the same episode, so the
    // notice is not repeated.
    h.say("@bot again").await;
    h.until("second quota failure", batches_in("failed", 2))
        .await;
    assert_eq!(h.prompts("bot").len(), 2);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        1,
        "one notice per quota episode"
    );
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_eq!(st.glow, Glow::Unresponsive);
    assert_eq!(st.presence.as_deref(), Some("out of usage"));

    // A later ping after the quota resets completes and clears the state.
    let third = h.say("@bot third try").await;
    let reply = h.wait_message("recovered reply", Some(bot.id)).await;
    assert_eq!(reply.reply_to, Some(third.id));
    assert_eq!(&*reply.body, "back");
    h.until("recovered turn settled", batches_in("settled", 1))
        .await;
    assert_eq!(
        h.obligation(bot.id, third.id).await,
        Some(ObligationState::Satisfied)
    );
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_eq!(st.glow, Glow::Active);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_429_with_quota_wording_is_quota() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [{"error_code": {"code": 429, "message": "usage limit reached"}}]},
                {"steps": [send_reply("back")]}
            ]})),
        )
        .await;
    h.say("@bot hello").await;
    global_event_wait(&mut h, bot.id).await;
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_eq!(st.glow, Glow::Unresponsive);
    assert_eq!(st.presence.as_deref(), Some("out of usage"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_429_without_quota_wording_stays_on_the_transport_backoff_path() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [{"error_code": {"code": 429, "message": "slow down"}}]},
                {"steps": [send_reply("back")]}
            ]})),
        )
        .await;
    h.say("@bot hello").await;
    h.until("first failure pending", batches_in("pending", 1))
        .await;
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_ne!(st.glow, Glow::Unresponsive, "{st:?}");
    let presence = st.presence.as_deref().unwrap_or("");
    assert!(
        presence.starts_with("retrying delivery"),
        "expected bounded backoff, got {presence:?}"
    );
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        0,
        "a transient 429 is not announced as out of usage"
    );

    // Past the first backoff it retries on its own and completes.
    h.advance(2_000).await;
    let reply = h.wait_message("reply after backoff", Some(bot.id)).await;
    assert_eq!(&*reply.body, "back");
    h.until("turn settled", batches_in("settled", 1)).await;
    assert_eq!(h.prompts("bot").len(), 2);
}

async fn global_event_wait(h: &mut Harness, bot: MemberId) {
    let main = h.main;
    let status = h
        .wait_for("quota presence event", |e| {
            matches!(e, CoreEvent::Agent(s)
                if s.agent == bot
                    && s.channel == main
                    && s.glow == Glow::Unresponsive
                    && s.presence.as_deref() == Some("out of usage"))
        })
        .await;
    let CoreEvent::Agent(status) = status else {
        unreachable!()
    };
    assert_eq!(status.presence.as_deref(), Some("out of usage"));
}
