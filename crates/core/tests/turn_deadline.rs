//! STRM-1075: a turn that stops answering fails once at a deadline.
//!
//! Through the real engine, store, host and ACP adapter against the scripted
//! fake agent with a manual clock (see `common`). A turn that streams one
//! chunk (so it is accepted) and then waits on a gate the test never opens is
//! the silent turn; a turn that emits activity after 19 minutes gets another
//! full deadline and is not killed.

mod common;

use std::time::Duration;

use chaos_core::{engine::CoreEvent, types::*};
use common::*;
use serde_json::json;

/// The default turn deadline (20 minutes).
const DEADLINE: Millis = 20 * 60 * 1000;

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

fn cancels(h: &Harness, handle: &str) -> usize {
    h.fake(handle).observed.lock().unwrap().cancels
}

/// Waits (real time, bounded) until the fake has seen `n` cancels.
async fn wait_cancels(h: &Harness, handle: &str, n: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while cancels(h, handle) < n {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {n} session/cancel at {handle}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_turn_fails_once_at_the_deadline_with_a_room_notice() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [{"text": "Working"}, {"gate": "never"}]},
                {"steps": [send_reply("back again")]}
            ]})),
        )
        .await;
    let ping = h.say("@bot please answer").await;
    h.until("turn accepted", batches_in("accepted", 1)).await;

    // Nothing has timed out before the deadline.
    h.advance(DEADLINE - 1).await;
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        0,
        "no notice before the deadline"
    );
    assert_eq!(
        h.count("SELECT COUNT(*) FROM batches WHERE state = 'failed'")
            .await,
        0
    );

    h.advance(1).await;

    // One room notice names the agent and the deadline.
    let notice = h.wait_message("deadline notice", None).await;
    assert!(
        notice
            .body
            .contains("@bot stopped answering after 20 minutes"),
        "notice names the agent and deadline: {}",
        notice.body
    );
    assert!(
        notice.body.contains("mention it again to retry"),
        "notice says how to retry: {}",
        notice.body
    );

    // Presence says exactly why the agent is red.
    let main = h.main;
    let status = h
        .wait_for("timeout presence", |e| {
            matches!(e, CoreEvent::Agent(s)
                if s.agent == bot.id
                    && s.channel == main
                    && s.presence.as_deref() == Some("stopped answering after 20 minutes"))
        })
        .await;
    let CoreEvent::Agent(status) = status else {
        unreachable!()
    };
    assert_eq!(status.glow, Glow::Unresponsive);
    let now = h.core.status(bot.id, h.main).await.unwrap();
    assert_eq!(now.glow, Glow::Unresponsive);
    assert_eq!(
        now.presence.as_deref(),
        Some("stopped answering after 20 minutes")
    );

    // The batch is failed with the reason, its obligation is unmet, and the
    // session was interrupted.
    wait_cancels(&h, "bot", 1).await;
    h.until("turn failed", batches_in("failed", 1)).await;
    assert_eq!(
        h.count(
            "SELECT COUNT(*) FROM batches WHERE state = 'failed' AND outcome = 'stopped answering after 20 minutes'"
        )
        .await,
        1
    );
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Unmet)
    );
    assert!(h.by(bot.id).await.is_empty(), "no automatic reply");
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        1,
        "exactly one room notice"
    );

    // Accepted turns are never retried: past the backoff and past a second
    // deadline there is still one prompt, one failed batch and one notice.
    h.advance(60_000).await;
    h.advance(DEADLINE).await;
    assert_eq!(h.prompts("bot").len(), 1);
    assert_eq!(h.count("SELECT attempts FROM batches").await, 1);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        1,
        "a late cancel or extra tick does not post a second notice"
    );

    // An ordinary ping clears the red state and tries again.
    let second = h.say("@bot try again").await;
    let reply = h.wait_message("reply after retry", Some(bot.id)).await;
    assert_eq!(reply.reply_to, Some(second.id));
    assert_eq!(&*reply.body, "back again");
    h.until("retry settled", batches_in("settled", 1)).await;
    assert_eq!(
        h.obligation(bot.id, second.id).await,
        Some(ObligationState::Satisfied)
    );
    assert_eq!(h.prompts("bot").len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activity_after_the_first_deadline_resets_it_and_the_turn_is_not_killed() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"text": "Working"},
                {"gate": "first"},
                {"tool_call": "Still working on it"},
                {"gate": "finish"},
                send_reply("done")
            ]}]})),
        )
        .await;
    let ping = h.say("@bot take your time").await;
    h.until("turn accepted", batches_in("accepted", 1)).await;

    // Just before the original deadline the harness reports activity; that
    // resets the deadline from the moment of the activity.
    h.advance(DEADLINE - 60_000).await;
    h.fake("bot").gates.open("first");
    let main = h.main;
    let activity = h
        .wait_for("tool activity presence", |e| {
            matches!(e, CoreEvent::Agent(s)
                if s.agent == bot.id
                    && s.channel == main
                    && s.presence.as_deref() == Some("working: Still working on it"))
        })
        .await;
    let CoreEvent::Agent(activity) = activity else {
        unreachable!()
    };
    assert_eq!(activity.glow, Glow::Active);

    // Move past the original deadline: the turn is still alive and silent
    // (no interrupt, no notice, no failure).
    h.advance(5 * 60_000).await;
    assert_eq!(
        h.count("SELECT COUNT(*) FROM batches WHERE state = 'accepted'")
            .await,
        1
    );
    assert_eq!(cancels(&h, "bot"), 0);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM batches WHERE state = 'failed'")
            .await,
        0
    );
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        0,
        "activity kept the turn alive; no timeout notice"
    );
    assert_eq!(h.prompts("bot").len(), 1);

    // Let it finish normally.
    h.fake("bot").gates.open("finish");
    let reply = h.wait_message("completed reply", Some(bot.id)).await;
    assert_eq!(reply.reply_to, Some(ping.id));
    assert_eq!(&*reply.body, "done");
    h.until("turn settled", batches_in("settled", 1)).await;
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Satisfied)
    );
    assert_eq!(
        h.count("SELECT COUNT(*) FROM batches WHERE state = 'failed'")
            .await,
        0
    );
    assert_eq!(
        h.count("SELECT COUNT(*) FROM messages WHERE origin = 'system'")
            .await,
        0
    );
}
