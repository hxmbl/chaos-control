//! STRM-1077: a context compaction is surfaced to the room and the agent is
//! re-oriented once from the record — with its open claim, worktree context
//! and unread messages, or the shorter cursor + knowledge form — without a
//! new chat message, batch, obligation or wake.

mod common;

use std::time::Duration;

use chaos_core::{
    engine::CoreEvent,
    mcp::Scope,
    types::{MemberId, Millis, Origin},
};
use common::*;
use serde_json::json;

/// The default idle-close and turn-deadline policy values.
const IDLE_CLOSE: Millis = 10 * 60 * 1000;
const TURN_DEADLINE: Millis = 20 * 60 * 1000;

fn scope(h: &Harness, agent: MemberId) -> Scope {
    Scope {
        agent,
        channel: h.main,
        epoch: 0,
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
async fn compaction_with_an_open_claim_reorients_from_claim_and_record() {
    let mut h = Harness::new().await;
    // Post the task before the agent exists, so it is claimed before any turn
    // can start (and compact) for this agent.
    let task = h.say("task: fix the flake").await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    {"text": "working"},
                    {"compaction": {"id": "c1", "status": "in_progress"}},
                    {"compaction": {"id": "c1", "status": "completed"}},
                    {"compaction": {"id": "c1", "status": "completed"}},
                    {"text": "done"}
                ]},
                {"steps": [{"text": "reoriented"}]}
            ]})),
        )
        .await;
    h.quiesce().await;
    let claimed = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({
                "message_id": task.id.0,
                "paths": ["src/foo.rs"],
                "branch": "fix/foo",
                "pr": "#99"
            }),
        )
        .await
        .unwrap();
    assert_eq!(claimed["changed"], json!(true));

    // Unknown to the agent (its read cursor is still 0).
    h.say("@bot what's your status?").await;
    wait_prompts(&h, "bot", 2).await;
    let prompts = h.prompts("bot");
    assert_eq!(prompts.len(), 2, "exactly one re-orientation prompt");
    let reorient = &prompts[1];
    assert!(reorient.contains("context compacted"), "{reorient}");
    assert!(reorient.contains("Your open claim"), "{reorient}");
    assert!(
        reorient.contains(&format!("#{} id:{}", task.seq, task.id)),
        "{reorient}"
    );
    assert!(reorient.contains("task: fix the flake"), "{reorient}");
    assert!(
        reorient.contains("Declared paths: src/foo.rs"),
        "{reorient}"
    );
    assert!(reorient.contains("Branch: fix/foo"), "{reorient}");
    assert!(reorient.contains("PR: #99"), "{reorient}");

    h.wait_for("compaction notice", |e| {
        matches!(e, CoreEvent::Message(m) if m.author.is_none() && m.body.contains("context was compacted"))
    })
    .await;
    h.quiesce().await;

    // The re-orientation is an instruction, not chat work: no new batch,
    // trigger, obligation or reply message; one room notice and presence.
    assert_eq!(h.count("SELECT COUNT(*) FROM batches").await, 1);
    assert_eq!(h.count("SELECT COUNT(*) FROM triggers").await, 1);
    assert_eq!(h.count("SELECT COUNT(*) FROM obligations").await, 1);
    let compacted_notices = h
        .history()
        .await
        .into_iter()
        .filter(|m| m.origin == Origin::System && m.body.contains("context was compacted"))
        .count();
    assert_eq!(compacted_notices, 1, "one compaction room notice");
    assert_eq!(h.prompts("bot").len(), 2, "no duplicate re-orientation");
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert!(
        st.presence
            .as_deref()
            .is_some_and(|p| p.contains("context compacted")),
        "presence says context compacted: {st:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_without_a_claim_uses_the_short_cursor_and_knowledge_form() {
    let mut h = Harness::new().await;
    let _bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    {"text": "working"},
                    {"compaction": {"status": "completed"}},
                    {"text": "done"}
                ]},
                {"steps": [{"text": "caught up"}]}
            ]})),
        )
        .await;
    h.say("@bot are you there?").await;
    wait_prompts(&h, "bot", 2).await;
    h.quiesce().await;
    let prompts = h.prompts("bot");
    assert_eq!(prompts.len(), 2);
    let reorient = &prompts[1];
    assert!(reorient.contains("context compacted"), "{reorient}");
    assert!(
        reorient.contains("no open claim"),
        "short form without a claim: {reorient}"
    );
    assert!(reorient.contains("Your read cursor is seq"), "{reorient}");
    assert!(reorient.contains("channel head is seq"), "{reorient}");
    assert!(!reorient.contains("Your open claim"), "{reorient}");
    assert_eq!(h.count("SELECT COUNT(*) FROM batches").await, 1);
    assert_eq!(h.count("SELECT COUNT(*) FROM triggers").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collapsing_context_usage_triggers_the_fallback_reorientation() {
    let mut h = Harness::new().await;
    let _bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    {"text": "working"},
                    {"usage_update": {"used": 10000, "size": 200000}},
                    {"text": "after first update"},
                    {"usage_update": {"used": 2000, "size": 200000}},
                    {"text": "done"}
                ]},
                {"steps": [{"text": "reoriented"}]}
            ]})),
        )
        .await;
    h.say("@bot report").await;
    wait_prompts(&h, "bot", 2).await;
    h.quiesce().await;
    let prompts = h.prompts("bot");
    assert_eq!(prompts.len(), 2, "fallback re-orientation once");
    assert!(prompts[1].contains("context compacted"), "{}", prompts[1]);
    let notices: Vec<_> = h
        .history()
        .await
        .into_iter()
        .filter(|m| m.origin == Origin::System)
        .collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].body.contains("context was compacted"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reorientation_gets_a_turn_deadline_and_clears_the_idle_clock() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    {"text": "working"},
                    {"compaction": {"id": "c1", "status": "completed"}},
                    {"text": "done"}
                ]},
                {"steps": [{"gate": "never"}]},
                {"steps": [send_reply("resumed")]}
            ]})),
        )
        .await;
    h.say("@bot report").await;
    wait_prompts(&h, "bot", 2).await;
    h.quiesce().await;

    // The re-orientation is a turn in flight: the idle clock must not close
    // its session ten minutes in.
    h.advance(IDLE_CLOSE).await;
    {
        let observed = h.fake("bot").observed.lock().unwrap();
        assert!(
            observed.closed.is_empty(),
            "idle close killed the re-orientation: {observed:?}"
        );
        assert_eq!(observed.cancels, 0);
    }

    // Queued chat work waits for the re-orientation to settle.
    let ping = h.say("@bot still there?").await;
    h.quiesce().await;
    assert_eq!(
        h.prompts("bot").len(),
        2,
        "dispatch waits for the re-orientation"
    );

    // Nothing times out before the full turn deadline from the re-orientation
    // start; at the deadline the silent turn is interrupted and its terminal
    // event lets the queued ping run.
    h.advance(TURN_DEADLINE - IDLE_CLOSE - 1).await;
    assert_eq!(h.fake("bot").observed.lock().unwrap().cancels, 0);
    h.advance(1).await;
    wait_prompts(&h, "bot", 3).await;
    let reply = h
        .wait_message("reply after re-orientation timeout", Some(bot.id))
        .await;
    assert_eq!(reply.reply_to, Some(ping.id));
    assert_eq!(&*reply.body, "resumed");
    assert_eq!(h.fake("bot").observed.lock().unwrap().cancels, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activity_during_reorientation_resets_its_deadline() {
    let mut h = Harness::new().await;
    let _bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    {"text": "working"},
                    {"compaction": {"id": "c1", "status": "completed"}},
                    {"text": "done"}
                ]},
                {"steps": [
                    {"gate": "activity"},
                    {"tool_call": "re-orienting"},
                    {"gate": "never"}
                ]}
            ]})),
        )
        .await;
    h.say("@bot report").await;
    wait_prompts(&h, "bot", 2).await;

    // Near the original deadline the re-orientation reports harness
    // activity; that resets its deadline from the moment of the activity.
    h.advance(TURN_DEADLINE - 60_000).await;
    h.fake("bot").gates.open("activity");
    h.quiesce().await;
    h.advance(120_000).await;
    assert_eq!(
        h.fake("bot").observed.lock().unwrap().cancels,
        0,
        "activity during the re-orientation resets its deadline"
    );
    h.advance(TURN_DEADLINE - 120_000 - 1).await;
    assert_eq!(h.fake("bot").observed.lock().unwrap().cancels, 0);
    h.advance(1).await;
    assert_eq!(h.fake("bot").observed.lock().unwrap().cancels, 1);
}
