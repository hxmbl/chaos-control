//! Task claiming (STRM-340): an agent picks up work in the chat by
//! claiming a message — one owner at a time, release/timeout if it
//! stalls, decline (a refusal) frees it, and a human can force-release.
//! Claiming never wakes anyone and never answers a reply obligation.

mod common;

use chaos_core::{engine::CLAIM_TTL_MS, mcp::Scope, types::*};
use common::*;
use serde_json::json;

fn scope(h: &Harness, agent: MemberId) -> Scope {
    Scope {
        agent,
        channel: h.main,
        epoch: 0,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_release_and_force_release() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let other = h.agent("other", script(json!({"turns": []}))).await;
    let task = h.say("task: fix the flake").await;
    h.quiesce().await;

    // First claim wins; repeating it as the holder changes nothing.
    let first = h.core.claim(bot.id, task.id, true).await.unwrap();
    assert!(first.changed);
    assert_eq!(first.claim.as_ref().unwrap().agent, bot.id);
    let again = h.core.claim(bot.id, task.id, true).await.unwrap();
    assert!(!again.changed);
    assert_eq!(again.claim.as_ref().unwrap().agent, bot.id);

    // Another agent claiming or releasing gets the holder back, unchanged.
    let clash = h.core.claim(other.id, task.id, true).await.unwrap();
    assert!(!clash.changed);
    assert_eq!(clash.claim.as_ref().unwrap().agent, bot.id);
    assert_eq!(clash.claim.as_ref().unwrap().claimed_at, T0);
    let steal = h.core.claim(other.id, task.id, false).await.unwrap();
    assert!(!steal.changed);
    assert_eq!(steal.claim.as_ref().unwrap().agent, bot.id);
    assert_eq!(h.core.open_claims(h.main).await.unwrap().len(), 1);

    // The holder releases; releasing again changes nothing.
    let released = h.core.claim(bot.id, task.id, false).await.unwrap();
    assert!(released.changed);
    assert!(released.claim.is_none());
    let released_again = h.core.claim(bot.id, task.id, false).await.unwrap();
    assert!(!released_again.changed);

    // A human can force-release anyone's claim (reassign/unclaim).
    h.core.claim(bot.id, task.id, true).await.unwrap();
    let forced = h.core.claim(h.hx.id, task.id, false).await.unwrap();
    assert!(forced.changed);
    assert!(forced.claim.is_none());
    assert!(h.core.open_claims(h.main).await.unwrap().is_empty());
    // ...and then another agent can claim it.
    let taken = h.core.claim(other.id, task.id, true).await.unwrap();
    assert!(taken.changed);
    assert_eq!(taken.claim.as_ref().unwrap().agent, other.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_claim_exposes_claim_state_context_and_message_views() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let other = h.agent("other", script(json!({"turns": []}))).await;
    let task = h.say("task: write the docs").await;
    h.quiesce().await;

    let claimed = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    assert_eq!(claimed["claimed"], json!(true));
    assert_eq!(claimed["changed"], json!(true));
    assert_eq!(claimed["already_claimed"], json!(false));
    assert_eq!(
        claimed["claim"],
        json!({"message_id": task.id.0, "handle": "bot", "name": "bot", "claimed_at": T0})
    );
    assert_eq!(claimed["timed_out_previous"], json!(false));

    // Repeating as the holder is a no-op.
    let repeated = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    assert_eq!(repeated["changed"], json!(false));
    assert_eq!(repeated["claimed"], json!(true));

    // Someone else is told who holds it and since when, with no change.
    let clash = h
        .core
        .tool(
            scope(&h, other.id),
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    assert_eq!(clash["claimed"], json!(false));
    assert_eq!(clash["changed"], json!(false));
    assert_eq!(clash["already_claimed"], json!(true));
    assert_eq!(clash["claim"]["handle"], json!("bot"));
    assert_eq!(clash["claim"]["claimed_at"], json!(T0));

    // Context lists open claims; the message view carries claimed_by.
    let ctx = h
        .core
        .tool(scope(&h, bot.id), "chat_context", json!({}))
        .await
        .unwrap();
    assert_eq!(
        ctx["claims"],
        json!([{"message_id": task.id.0, "handle": "bot", "name": "bot", "claimed_at": T0}])
    );
    let read = h
        .core
        .tool(scope(&h, bot.id), "chat_read", json!({"around": task.id.0}))
        .await
        .unwrap();
    let view = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == task.id.0)
        .expect("the task is in the read view");
    assert_eq!(view["claimed_by"]["handle"], json!("bot"));
    assert_eq!(view["claimed_by"]["claimed_at"], json!(T0));

    // Another agent cannot release it; the holder can.
    let steal = h
        .core
        .tool(
            scope(&h, other.id),
            "chat_claim",
            json!({"message_id": task.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(steal["changed"], json!(false));
    assert_eq!(steal["already_claimed"], json!(true));
    assert_eq!(steal["claim"]["handle"], json!("bot"));

    let released = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(released["changed"], json!(true));
    assert_eq!(released["claimed"], json!(false));
    assert_eq!(released["claim"], serde_json::Value::Null);

    let ctx = h
        .core
        .tool(scope(&h, bot.id), "chat_context", json!({}))
        .await
        .unwrap();
    assert_eq!(ctx["claims"], json!([]));
    let read = h
        .core
        .tool(scope(&h, bot.id), "chat_read", json!({"around": task.id.0}))
        .await
        .unwrap();
    let view = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == task.id.0)
        .unwrap();
    assert!(
        view.get("claimed_by").is_none(),
        "no claimed_by after release"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_claim_times_out_on_the_next_claim() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let other = h.agent("other", script(json!({"turns": []}))).await;
    let task = h.say("task: investigate the leak").await;
    h.quiesce().await;

    h.core.claim(bot.id, task.id, true).await.unwrap();
    // Within the TTL the claim still blocks another agent.
    h.advance(1000).await;
    let blocked = h.core.claim(other.id, task.id, true).await.unwrap();
    assert!(!blocked.changed);
    assert_eq!(blocked.claim.as_ref().unwrap().agent, bot.id);

    // Past the TTL, the next claim releases the stalled one as timed out.
    h.advance(CLAIM_TTL_MS).await;
    let taken = h.core.claim(other.id, task.id, true).await.unwrap();
    assert!(taken.changed);
    assert!(taken.timed_out_previous);
    assert_eq!(taken.claim.as_ref().unwrap().agent, other.id);
    assert_eq!(
        taken.claim.as_ref().unwrap().claimed_at,
        T0 + 1000 + CLAIM_TTL_MS
    );
    let open = h.core.open_claims(h.main).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].agent, other.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusing_a_claimed_message_frees_the_claim() {
    let mut h = Harness::new().await;
    // In one turn: claim the ping, then refuse it. The claim must not
    // answer the obligation (the refusal resolves it as `refused`), and
    // refusing frees the claim for anyone else.
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"mcp": {"tool": "chat_claim", "args": {"message_id": "$TRIGGER"}}},
                {"mcp": {"tool": "chat_refuse", "args": {
                    "message_id": "$TRIGGER",
                    "reason": "not mine to do",
                    "client_request_id": "refuse-$N"}}}
            ]}]})),
        )
        .await;
    let ping = h.say("@bot rewrite the whole store in Go").await;
    let refusal = h.wait_message("refusal", Some(bot.id)).await;
    assert_eq!(refusal.origin, Origin::Refusal);
    h.quiesce().await;

    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Refused),
        "claiming did not answer the obligation; the refusal did"
    );
    assert!(
        h.core.open_claims(h.main).await.unwrap().is_empty(),
        "refusing freed the claim"
    );

    // Claiming a broadcast creates no obligation at all.
    let note = h.say("fyi, CI is fixed").await;
    h.quiesce().await;
    let claimed = h.core.claim(bot.id, note.id, true).await.unwrap();
    assert!(claimed.changed);
    assert_eq!(h.obligation(bot.id, note.id).await, None);
}

/// A deduped replay of the same refusal (same client_request_id) must
/// not free a claim taken after the original refusal (CodeRabbit on
/// PR #161): the replay retries the release only for the episode that
/// predates the refusal message itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replayed_refusal_does_not_free_a_newer_claim() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: replay check").await;
    h.quiesce().await;
    let refuse = |id: MessageId| json!({"message_id": id.0, "reason": "not mine", "client_request_id": "r1"});

    h.core.claim(bot.id, task.id, true).await.unwrap();
    h.advance(10).await;
    let first = h
        .core
        .tool(
            Scope {
                agent: bot.id,
                channel: h.main,
                epoch: 0,
            },
            "chat_refuse",
            refuse(task.id),
        )
        .await
        .unwrap();
    assert_eq!(first["deduped"], json!(false));
    assert!(
        h.core.open_claims(h.main).await.unwrap().is_empty(),
        "the refusal freed the claim"
    );

    // Reclaim after the refusal, then replay the identical refusal.
    h.advance(10).await;
    let reclaimed = h.core.claim(bot.id, task.id, true).await.unwrap();
    assert!(reclaimed.changed);
    let replay = h
        .core
        .tool(
            Scope {
                agent: bot.id,
                channel: h.main,
                epoch: 0,
            },
            "chat_refuse",
            refuse(task.id),
        )
        .await
        .unwrap();
    assert_eq!(replay["deduped"], json!(true));
    let open = h.core.open_claims(h.main).await.unwrap();
    assert_eq!(open.len(), 1, "replay must not free the newer claim");
    assert_eq!(open[0].agent, bot.id);
}
