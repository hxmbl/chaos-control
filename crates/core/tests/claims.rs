//! Task claiming (STRM-340): an agent picks up work in the chat by
//! claiming a message — one owner at a time, release/timeout if it
//! stalls, decline (a refusal) frees it, and a human can force-release.
//! Claiming never wakes anyone and never answers a reply obligation.

mod common;

use chaos_core::{
    engine::{CLAIM_TTL_MS, CoreEvent},
    lifecycle::LifecycleState,
    mcp::Scope,
    types::*,
};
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
async fn claim_acceptance_is_separate_from_completion() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: separate acceptance from completion").await;
    h.quiesce().await;

    // Placing a claim is acceptance, not completion.
    let accepted = h.core.claim(bot.id, task.id, true).await.unwrap();
    assert!(accepted.changed);
    assert!(accepted.accepted);
    assert!(!accepted.completed);
    assert!(accepted.claim.is_some());

    // Releasing without done hands the claim back: neither accepted nor completed.
    let released = h.core.claim(bot.id, task.id, false).await.unwrap();
    assert!(released.changed);
    assert!(!released.accepted);
    assert!(!released.completed);
    assert!(released.claim.is_none());

    // Completing without a passing review gate is blocked: still accepted, not completed.
    h.core.claim(bot.id, task.id, true).await.unwrap();
    let blocked = h.core.complete_claim(bot.id, task.id).await.unwrap();
    assert!(!blocked.changed);
    assert!(blocked.accepted);
    assert!(!blocked.completed);
    assert!(blocked.claim.is_some());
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
    let claim_id = claimed["claim"]["claim_id"].as_i64().unwrap();
    assert!(claim_id > 0);
    assert_eq!(
        claimed["claim"],
        json!({
            "claim_id": claim_id,
            "message_id": task.id.0,
            "handle": "bot",
            "name": "bot",
            "claimed_at": T0
        })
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
        json!([{
            "claim_id": claim_id,
            "message_id": task.id.0,
            "handle": "bot",
            "name": "bot",
            "claimed_at": T0
        }])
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

fn lapsed_notes(history: &[Message]) -> Vec<&Message> {
    history
        .iter()
        .filter(|m| m.origin == Origin::System && m.body.contains("lapsed:"))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_claim_lapses_with_one_notice_and_no_double_timeout() {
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

    // Past the TTL with no holder activity, the background sweep releases
    // the stalled claim and says so, without waiting for another claim.
    h.advance(CLAIM_TTL_MS).await;
    assert!(
        h.core.open_claims(h.main).await.unwrap().is_empty(),
        "the stalled claim lapsed on its own"
    );
    let history = h.history().await;
    let lapsed = lapsed_notes(&history);
    assert_eq!(lapsed.len(), 1, "one lapsed notice: {lapsed:?}");
    assert!(lapsed[0].body.contains(&format!("#{}", task.seq)));
    assert!(lapsed[0].body.contains("nothing since"));

    // A later claim succeeds and does not double-post the timeout event.
    let taken = h.core.claim(other.id, task.id, true).await.unwrap();
    assert!(taken.changed);
    assert!(
        !taken.timed_out_previous,
        "the claim already lapsed; no second timeout"
    );
    assert_eq!(taken.claim.as_ref().unwrap().agent, other.id);
    assert_eq!(
        taken.claim.as_ref().unwrap().claimed_at,
        T0 + 1000 + CLAIM_TTL_MS
    );
    let open = h.core.open_claims(h.main).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].agent, other.id);
    assert_eq!(
        lapsed_notes(&h.history().await).len(),
        1,
        "later claim must not post another lapsed notice"
    );
}

/// STRM-1080: a claim whose holder goes Unresponsive is released at once
/// with a claim event and notice, not at the two-hour mark; a later claim
/// does not double-post.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unresponsive_holder_claim_is_released_at_once_with_event() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let other = h.agent("other", script(json!({"turns": []}))).await;
    let task = h.say("task: held by someone who goes dark").await;
    h.quiesce().await;
    h.core.claim(bot.id, task.id, true).await.unwrap();

    h.core
        .set_agent_lifecycle(bot.id, LifecycleState::Unresponsive, false)
        .await
        .unwrap();
    let released = h
        .wait_for("claim release event", |e| {
            matches!(e, CoreEvent::Claim { claimed: false, .. })
        })
        .await;
    let CoreEvent::Claim {
        message, member, ..
    } = released
    else {
        unreachable!()
    };
    assert_eq!(message, task.id);
    assert_eq!(member, bot.id);
    assert!(
        h.core.open_claims(h.main).await.unwrap().is_empty(),
        "an Unresponsive holder's claim is released immediately"
    );
    let history = h.history().await;
    let lapsed = lapsed_notes(&history);
    assert_eq!(lapsed.len(), 1);
    assert!(lapsed[0].body.contains(&format!("#{}", task.seq)));
    assert!(lapsed[0].body.contains("unresponsive"));

    // Someone else can take the now-free message; no second timeout event.
    let taken = h.core.claim(other.id, task.id, true).await.unwrap();
    assert!(taken.changed);
    assert!(!taken.timed_out_previous);
    assert_eq!(lapsed_notes(&h.history().await).len(), 1);
}

/// STRM-1080: a holder merely quiet on this claim but alive and answering
/// elsewhere keeps the claim past the old claim-age TTL; it lapses only
/// after a full TTL with no activity from the holder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quiet_but_alive_holder_keeps_their_claim() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let other = h.agent("other", script(json!({"turns": []}))).await;
    let task = h.say("task: quiet holder still around").await;
    h.quiesce().await;

    h.core.claim(bot.id, task.id, true).await.unwrap();
    h.advance(1000).await;
    // The holder posts a message (answering elsewhere): activity after the
    // claim moves their deadline forward by the same amount.
    h.core
        .post(bot.id, h.main, "still here, working on it", None)
        .await
        .unwrap();

    // The old claim-age TTL passes, but the holder was active 1000ms after
    // claiming, so the claim is still alive and still blocks another claimant.
    h.advance(CLAIM_TTL_MS - 500).await;
    assert_eq!(
        h.core.open_claims(h.main).await.unwrap().len(),
        1,
        "a quiet but alive holder keeps the claim"
    );
    let blocked = h.core.claim(other.id, task.id, true).await.unwrap();
    assert!(!blocked.changed);

    // Once a full TTL passes with no further activity, it lapses.
    h.advance(1000).await;
    assert!(h.core.open_claims(h.main).await.unwrap().is_empty());
    let history = h.history().await;
    let lapsed = lapsed_notes(&history);
    assert_eq!(lapsed.len(), 1);
    assert!(lapsed[0].body.contains("nothing since"));
}

/// STRM-1079: declared paths, branch and PR are recorded on the claim,
/// shown in claim views/chat_context, and updatable by the holder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_metadata_paths_branch_and_pr_are_recorded_and_updated() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: claim metadata").await;
    h.quiesce().await;
    let bot_scope = scope(&h, bot.id);

    let claimed = h
        .core
        .tool(
            bot_scope,
            "chat_claim",
            json!({
                "message_id": task.id.0,
                "paths": ["src/lib.rs", "src/lib.rs", "crates/core/src/engine.rs"],
                "branch": "feat/strm-1079",
                "pr": "#241"
            }),
        )
        .await
        .unwrap();
    assert_eq!(claimed["changed"], json!(true));
    assert_eq!(
        claimed["claim"]["paths"],
        json!(["src/lib.rs", "crates/core/src/engine.rs"]),
        "declared paths are normalised and deduped"
    );
    assert_eq!(claimed["claim"]["branch"], json!("feat/strm-1079"));
    assert_eq!(claimed["claim"]["pr"], json!("#241"));

    let ctx = h
        .core
        .tool(bot_scope, "chat_context", json!({}))
        .await
        .unwrap();
    assert_eq!(ctx["claims"][0]["paths"], claimed["claim"]["paths"]);
    assert_eq!(ctx["claims"][0]["branch"], json!("feat/strm-1079"));
    assert_eq!(ctx["claims"][0]["pr"], json!("#241"));
    let read = h
        .core
        .tool(bot_scope, "chat_read", json!({"around": task.id.0}))
        .await
        .unwrap();
    let view = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == task.id.0)
        .unwrap();
    assert_eq!(view["claimed_by"]["pr"], json!("#241"));

    // Repeating the own claim with new metadata updates it quietly.
    let updated = h
        .core
        .tool(
            bot_scope,
            "chat_claim",
            json!({
                "message_id": task.id.0,
                "paths": ["docs/agents.md"],
                "branch": "feat/strm-1079-v2",
                "pr": "#250"
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated["changed"], json!(true));
    assert_eq!(updated["claim"]["paths"], json!(["docs/agents.md"]));
    assert_eq!(updated["claim"]["branch"], json!("feat/strm-1079-v2"));
    assert_eq!(updated["claim"]["pr"], json!("#250"));

    // Bad metadata is rejected whole and changes nothing.
    let bad = h
        .core
        .tool(
            bot_scope,
            "chat_claim",
            json!({"message_id": task.id.0, "pr": ""}),
        )
        .await
        .unwrap_err();
    assert!(
        bad.contains("pr must be a non-empty string"),
        "error: {bad}"
    );
    assert_eq!(
        h.core.open_claims(h.main).await.unwrap()[0].pr.as_deref(),
        Some("#250")
    );
}

/// STRM-1079: two live claims declaring an overlapping path get one room
/// notice naming both claims and the path; non-overlapping declarations
/// don't.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_declared_paths_post_one_notice_naming_both_and_path() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let other = h.agent("other", script(json!({"turns": []}))).await;
    let task1 = h.say("task: one").await;
    let task2 = h.say("task: two").await;
    let task3 = h.say("task: three").await;
    h.quiesce().await;

    let first = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task1.id.0, "paths": ["crates/core/src/engine.rs"]}),
        )
        .await
        .unwrap();
    let first_id = first["claim"]["claim_id"].as_i64().unwrap();

    let second = h
        .core
        .tool(
            scope(&h, other.id),
            "chat_claim",
            json!({"message_id": task2.id.0, "paths": ["crates/core/src", "docs"]}),
        )
        .await
        .unwrap();
    let second_id = second["claim"]["claim_id"].as_i64().unwrap();

    let history = h.history().await;
    let notices: Vec<_> = history
        .iter()
        .filter(|m| m.origin == Origin::System && m.body.contains("Overlapping claimed paths"))
        .collect();
    assert_eq!(notices.len(), 1, "one overlap notice: {notices:?}");
    let body = notices[0].body.as_ref();
    assert!(body.contains(&format!("claim #{first_id}")), "body: {body}");
    assert!(
        body.contains(&format!("claim #{second_id}")),
        "body: {body}"
    );
    assert!(body.contains("crates/core/src"), "body: {body}");
    assert!(body.contains(&format!("#{}", task1.seq)), "body: {body}");
    assert!(body.contains(&format!("#{}", task2.seq)), "body: {body}");

    // A non-overlapping declaration adds no notice.
    h.core
        .tool(
            scope(&h, other.id),
            "chat_claim",
            json!({"message_id": task3.id.0, "paths": ["README.md"]}),
        )
        .await
        .unwrap();
    let history = h.history().await;
    assert_eq!(
        history
            .iter()
            .filter(|m| m.origin == Origin::System && m.body.contains("Overlapping"))
            .count(),
        1
    );
}

/// STRM-1079: completion shows the PR and says merged only when local git
/// can see it (here no project folder, so PR shows without inventing merged).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_shows_pr_and_never_invents_merged() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: completed with PR").await;
    h.quiesce().await;
    h.core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0, "pr": "#241", "branch": "feat/x"}),
        )
        .await
        .unwrap();

    // Human completes past the gate (recorded as override); completion
    // still carries PR metadata and the local-git merged verdict (false,
    // not invented).
    let done = h.core.complete_claim(h.hx.id, task.id).await.unwrap();
    assert!(done.completed);
    let history = h.history().await;
    let note = history
        .iter()
        .find(|m| m.origin == Origin::System && m.body.contains("completed #"))
        .unwrap();
    assert!(note.body.contains("(PR #241)"), "note: {}", note.body);
    assert!(!note.body.contains("merged"), "note: {}", note.body);
    let stored = h
        .core
        .with_engine({
            let task_id = task.id;
            let main = h.main;
            move |e, _| e.store().latest_claim(main, task_id)
        })
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stored.pr.as_deref(), Some("#241"));
    assert_eq!(stored.merged, Some(false));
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_claim_rejects_invalid_remove_and_claim_id() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: validate the arguments").await;
    h.quiesce().await;

    // A supplied, wrongly-typed remove must not silently become a claim.
    let err = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0, "remove": "true"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("boolean"), "error was: {err}");
    assert!(h.core.open_claims(h.main).await.unwrap().is_empty());

    let claimed = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    let claim_id = claimed["claim"]["claim_id"].as_i64().unwrap();

    // A supplied invalid episode id must not become an unqualified release.
    let err = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0, "remove": true, "claim_id": -1}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("positive"), "error was: {err}");
    assert_eq!(h.core.open_claims(h.main).await.unwrap()[0].id, claim_id);

    let released = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0, "remove": true, "claim_id": claim_id}),
        )
        .await
        .unwrap();
    assert_eq!(released["changed"], json!(true));
    assert!(h.core.open_claims(h.main).await.unwrap().is_empty());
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

/// Same-millisecond reclaim + refusal replay must not close the newer
/// claim, and reusing a refusal `client_request_id` against a different
/// message must reject without freeing the second claim (PR #161/#165).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_ms_reclaim_and_mismatched_refusal_replay_keep_claims() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task_a = h.say("task A").await;
    let task_b = h.say("task B").await;
    h.quiesce().await;

    h.core.claim(bot.id, task_a.id, true).await.unwrap();
    h.core.claim(bot.id, task_b.id, true).await.unwrap();

    // Claim A, refuse A, and reclaim A all within the same millisecond (no h.advance).
    let first = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_refuse",
            json!({"message_id": task_a.id.0, "reason": "not mine", "client_request_id": "r-same-ms"}),
        )
        .await
        .unwrap();
    assert_eq!(first["deduped"], json!(false));

    let reclaimed = h.core.claim(bot.id, task_a.id, true).await.unwrap();
    assert!(reclaimed.changed);
    let new_claim_id = reclaimed.claim.as_ref().unwrap().id;

    // Identical replay in the same millisecond leaves the new claim open.
    let replay = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_refuse",
            json!({"message_id": task_a.id.0, "reason": "not mine", "client_request_id": "r-same-ms"}),
        )
        .await
        .unwrap();
    assert_eq!(replay["deduped"], json!(true));
    let open = h.core.open_claims(h.main).await.unwrap();
    assert!(open.iter().any(|c| c.id == new_claim_id));

    // Reusing the same client_request_id on task B fails and leaves task B claimed.
    let mismatch = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_refuse",
            json!({"message_id": task_b.id.0, "reason": "other", "client_request_id": "r-same-ms"}),
        )
        .await
        .unwrap_err();
    assert!(mismatch.contains("no such message"), "got: {mismatch}");
    let open = h.core.open_claims(h.main).await.unwrap();
    assert!(
        open.iter()
            .any(|c| c.message == task_b.id && c.agent == bot.id)
    );
}

/// Optional `claim_id` on `chat_claim` release guards against closing a
/// newer claim episode; removed project members lose read/context access
/// and have their open claims released (PR #161/#165).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn episode_bound_release_and_member_removal_cleanup() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: ownership").await;
    h.quiesce().await;

    let first = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    let old_claim_id = first["claim"]["claim_id"].as_i64().unwrap();
    h.core.claim(bot.id, task.id, false).await.unwrap();

    let second = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    let new_claim_id = second["claim"]["claim_id"].as_i64().unwrap();
    assert_ne!(old_claim_id, new_claim_id);

    // Delayed release naming old_claim_id does not close new_claim_id.
    let stale_release = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_claim",
            json!({"message_id": task.id.0, "remove": true, "claim_id": old_claim_id}),
        )
        .await
        .unwrap();
    assert_eq!(stale_release["changed"], json!(false));
    assert_eq!(stale_release["claimed"], json!(true));

    // Removing the member releases their open claim and revokes chat_context / chat_read.
    h.core.remove_member(&project_id(), bot.id).await.unwrap();
    assert!(
        h.core.open_claims(h.main).await.unwrap().is_empty(),
        "removing the claimant frees their open claims"
    );
    let ctx_err = h
        .core
        .tool(scope(&h, bot.id), "chat_context", json!({}))
        .await
        .unwrap_err();
    assert!(ctx_err.starts_with("not_found"), "got: {ctx_err}");
    let read_err = h
        .core
        .tool(scope(&h, bot.id), "chat_read", json!({}))
        .await
        .unwrap_err();
    assert!(read_err.starts_with("not_found"), "got: {read_err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_state_changes_are_system_timeline_events() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: timeline claim events").await;
    h.quiesce().await;

    h.core.claim(bot.id, task.id, true).await.unwrap();
    h.core.claim(bot.id, task.id, false).await.unwrap();
    h.core.claim(bot.id, task.id, true).await.unwrap();
    h.core.claim(h.hx.id, task.id, false).await.unwrap();

    let history = h.core.history(h.main, 100).await.unwrap();
    let events: Vec<String> = history
        .iter()
        .filter(|m| m.origin == Origin::System)
        .map(|m| m.body.to_string())
        .collect();
    assert_eq!(
        events,
        vec![
            format!("bot claimed #{}", task.seq),
            format!("bot released #{}", task.seq),
            format!("bot claimed #{}", task.seq),
            format!("Hx force-released #{}", task.seq),
        ]
    );
    assert!(
        history
            .iter()
            .all(|m| m.author != Some(bot.id) || m.id == task.id)
    );
}
