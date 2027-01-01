//! Cross-model review gate (STRM-342): claimed work completes only
//! after a reviewer on a different model approves it, with no
//! outstanding objection or change request. Same-model reviews are
//! recorded but don't count; a human may complete past the gate
//! (logged override).

mod common;

use std::sync::Arc;

use chaos_core::{
    acp::{AcpAdapter, FnTransport},
    engine::{CoreEvent, PostError},
    fake::{self, FakeAgent},
    host::MemberSpec,
    lifecycle::LifecycleState,
    mcp::Scope,
    roster::ModelMember,
    types::*,
};
use common::*;
use serde_json::json;

async fn add_model(h: &Harness, harness: &str, model: &str, name: &str) -> ModelMember {
    // Advertise the configured model as the session's current model so a
    // session that opens reports what actually answered (STRM-1081). With no
    // model id the member runs its harness default, as before.
    let fake_script = if model.is_empty() {
        json!({"turns": []})
    } else {
        json!({"turns": [], "models": [[model, name]]})
    };
    let fake = FakeAgent::new(script(fake_script));
    let f = fake.clone();
    let added = h
        .core
        .add_model_member(
            MemberSpec {
                harness: harness.into(),
                model: Some(model.into()),
                model_name: name.into(),
                adapter: Arc::new(AcpAdapter::new(Arc::new(FnTransport(
                    "fake".into(),
                    move || fake::in_process(f.clone()),
                )))),
                cwd: Some(std::env::temp_dir()),
            },
            h.main,
        )
        .await
        .unwrap();
    activate_agent(&h.core, added.member.id).await;
    added
}

/// Adds a model member without activating it (new members start Sleeping,
/// STRM-670) and returns its fake agent so tests can observe prompts.
async fn add_sleeping_model(
    h: &Harness,
    harness: &str,
    model: &str,
    name: &str,
) -> (ModelMember, FakeAgent) {
    let fake = FakeAgent::new(script(json!({"turns": [], "models": [[model, name]]})));
    let f = fake.clone();
    let added = h
        .core
        .add_model_member(
            MemberSpec {
                harness: harness.into(),
                model: Some(model.into()),
                model_name: name.into(),
                adapter: Arc::new(AcpAdapter::new(Arc::new(FnTransport(
                    "fake".into(),
                    move || fake::in_process(f.clone()),
                )))),
                cwd: Some(std::env::temp_dir()),
            },
            h.main,
        )
        .await
        .unwrap();
    (added, fake)
}

fn scope(h: &Harness, agent: MemberId) -> Scope {
    Scope {
        agent,
        channel: h.main,
        epoch: 0,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_counts_only_different_model_approvals() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "anthropic/claude-opus-5.5", "Alpha Model").await;
    // Same model through a different harness under its other id
    // spelling: a different member, but the same canonical model —
    // its approval must not count (STRM-342: not just a different
    // persona on the same model).
    let same = add_model(&h, "codex", "claude-opus-5-5", "Alpha Two").await;
    let diff = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: ship it").await;
    h.quiesce().await;
    h.core.claim(author.member.id, task.id, true).await.unwrap();

    let same_review = h
        .core
        .review(same.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    assert!(
        !same_review.counts_toward_gate,
        "same-model approval is recorded but does not count"
    );
    assert_eq!(
        same_review.review.reviewer_model.as_deref(),
        Some("claude-opus-5-5"),
        "vendor-prefixed and dotted spellings share one canonical key"
    );
    assert_eq!(
        same_review.review.author_model.as_deref(),
        Some("claude-opus-5-5")
    );

    // Blocked: nothing changed, the claim is still open, gate says why.
    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked.completed);
    assert!(!blocked.changed);
    let gate = blocked.gate.as_ref().unwrap();
    assert_eq!(gate.approvals, 0);
    assert!(gate.objected.is_empty());
    assert_eq!(h.core.open_claims(h.main).await.unwrap().len(), 1);

    // A different model's approval counts, and completion goes through.
    let diff_review = h
        .core
        .review(diff.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    assert!(diff_review.counts_toward_gate);
    let done = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(done.completed);
    assert!(done.changed);
    assert!(done.claim.is_none());
    assert_eq!(done.gate.as_ref().unwrap().approvals, 1);
    assert!(h.core.open_claims(h.main).await.unwrap().is_empty());
}

/// STRM-1021: the claim and review events the app folds carry the episode id,
/// claimant model and review model pair/note the claim panel renders.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_and_review_events_carry_episode_and_model_details() {
    let mut h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let reviewer = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: event details").await;
    h.quiesce().await;

    let claimed = h.core.claim(author.member.id, task.id, true).await.unwrap();
    let claim = claimed.claim.as_ref().unwrap();
    let claim_id = claim.id;
    let claimed_at = claim.claimed_at;
    let event = h
        .wait_for(
            "claim event",
            |e| matches!(e, CoreEvent::Claim { claimed: true, message, .. } if *message == task.id),
        )
        .await;
    let CoreEvent::Claim {
        member,
        claim_id: event_claim_id,
        claimed_at: event_claimed_at,
        model,
        ..
    } = event
    else {
        unreachable!()
    };
    assert_eq!(member, author.member.id);
    assert_eq!(event_claim_id, Some(claim_id));
    assert_eq!(event_claimed_at, claimed_at);
    assert_eq!(model.as_deref(), Some("model-a"));

    let reviewed = h
        .core
        .review(
            reviewer.member.id,
            task.id,
            ReviewOutcome::RequestChanges,
            Some("fix it"),
        )
        .await
        .unwrap();
    let event = h
        .wait_for(
            "review event",
            |e| matches!(e, CoreEvent::Review { message, .. } if *message == task.id),
        )
        .await;
    let CoreEvent::Review {
        member,
        outcome,
        reviewer_model,
        author_model,
        note,
        claim_id: event_claim_id,
        created_at,
        ..
    } = event
    else {
        unreachable!()
    };
    assert_eq!(member, reviewer.member.id);
    assert_eq!(outcome, ReviewOutcome::RequestChanges);
    assert_eq!(reviewer_model.as_deref(), Some("model-b"));
    assert_eq!(author_model.as_deref(), Some("model-a"));
    assert_eq!(note.as_deref(), Some("fix it"));
    assert_eq!(event_claim_id, Some(claim_id));
    assert_eq!(created_at, reviewed.review.created_at);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn objections_and_change_requests_block_until_superseded() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let reviewer = add_model(&h, "fx", "model-b", "Beta Model").await;

    // An objection blocks; the same reviewer's later approve (their
    // latest word) unblocks.
    let task = h.say("task: first").await;
    h.quiesce().await;
    h.core.claim(author.member.id, task.id, true).await.unwrap();
    let objected = h
        .core
        .review(
            reviewer.member.id,
            task.id,
            ReviewOutcome::Object,
            Some("nope"),
        )
        .await
        .unwrap();
    assert!(
        !objected.counts_toward_gate,
        "only an approve can count, whatever the models"
    );
    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked.completed);
    assert_eq!(
        blocked.gate.as_ref().unwrap().objected,
        vec![reviewer.member.id]
    );

    h.core
        .review(reviewer.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    let done = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(done.completed, "superseding approve unblocks completion");

    // Request-changes blocks the same way.
    let task2 = h.say("task: second").await;
    h.quiesce().await;
    h.core
        .claim(author.member.id, task2.id, true)
        .await
        .unwrap();
    h.core
        .review(
            reviewer.member.id,
            task2.id,
            ReviewOutcome::RequestChanges,
            None,
        )
        .await
        .unwrap();
    let blocked = h
        .core
        .complete_claim(author.member.id, task2.id)
        .await
        .unwrap();
    assert!(!blocked.completed);
    assert_eq!(
        blocked.gate.as_ref().unwrap().changes_requested,
        vec![reviewer.member.id]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_refusals_and_views() {
    let mut h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let reviewer = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: reviewed work").await;
    let other_msg = h.say("just a note").await;
    h.quiesce().await;
    h.core.claim(author.member.id, task.id, true).await.unwrap();

    // You cannot review your own claim, and unclaimed messages have
    // nothing to review.
    let own = h
        .core
        .review(author.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap_err();
    assert!(matches!(own, PostError::OwnClaim), "got {own:?}");
    let unclaimed = h
        .core
        .review(
            reviewer.member.id,
            other_msg.id,
            ReviewOutcome::Approve,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(unclaimed, PostError::NotClaimed),
        "got {unclaimed:?}"
    );

    // The MCP tool records with models and note, and reports counting.
    let reviewer_scope = scope(&h, reviewer.member.id);
    let reviewed = h
        .tool_approved(
            reviewer_scope,
            "chat_review",
            json!({"message_id": task.id.0, "outcome": "approve", "note": "lgtm"}),
        )
        .await
        .unwrap();
    assert_eq!(reviewed["counts_toward_gate"], json!(true));
    assert_eq!(reviewed["review"]["outcome"], json!("approve"));
    assert_eq!(reviewed["review"]["reviewer_model"], json!("model-b"));
    assert_eq!(reviewed["review"]["author_model"], json!("model-a"));
    assert_eq!(
        reviewed["review"]["model_pair"],
        json!("model-b vs model-a")
    );
    assert_eq!(reviewed["review"]["note"], json!("lgtm"));
    assert_eq!(reviewed["review"]["target_seq"], json!(task.seq));
    assert!(
        reviewed["review"]["summary"]
            .as_str()
            .unwrap()
            .contains("approved"),
        "summary was: {}",
        reviewed["review"]["summary"]
    );

    // Message view carries the review; context lists recent reviews.
    let read = h
        .core
        .tool(
            scope(&h, author.member.id),
            "chat_read",
            json!({"around": task.id.0}),
        )
        .await
        .unwrap();
    let view = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == task.id.0)
        .unwrap();
    assert_eq!(view["reviews"].as_array().unwrap().len(), 1);
    assert_eq!(view["reviews"][0]["handle"], json!("beta-model"));
    assert_eq!(view["reviews"][0]["note"], json!("lgtm"));

    let ctx = h
        .core
        .tool(scope(&h, author.member.id), "chat_context", json!({}))
        .await
        .unwrap();
    assert_eq!(ctx["reviews"].as_array().unwrap().len(), 1);
    assert!(
        ctx["reviews"][0]["summary"]
            .as_str()
            .unwrap()
            .contains("approved")
    );

    // An invalid outcome is rejected whole.
    let bad = h
        .tool_approved(
            reviewer_scope,
            "chat_review",
            json!({"message_id": task.id.0, "outcome": "shrug"}),
        )
        .await
        .unwrap_err();
    assert!(bad.contains("outcome is required"), "error was: {bad}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_override_completes_past_the_gate_others_cannot() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let bystander = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: override me").await;
    h.quiesce().await;
    h.core.claim(author.member.id, task.id, true).await.unwrap();

    // Another agent cannot complete someone else's claim, gate or not.
    let refused = h
        .core
        .complete_claim(bystander.member.id, task.id)
        .await
        .unwrap();
    assert!(!refused.completed);
    assert!(!refused.changed);
    assert_eq!(refused.claim.as_ref().unwrap().agent, author.member.id);

    // The human can: completion is recorded as completed with the
    // (failing) gate state attached for the audit trail.
    let overridden = h.core.complete_claim(h.hx.id, task.id).await.unwrap();
    assert!(overridden.completed);
    assert!(overridden.changed);
    assert_eq!(overridden.gate.as_ref().unwrap().approvals, 0);
    assert!(h.core.open_claims(h.main).await.unwrap().is_empty());

    // A human who claimed the work themselves can also complete past
    // the gate (they are the override authority, claimant or not).
    let own = h.say("task: mine").await;
    h.quiesce().await;
    h.core.claim(h.hx.id, own.id, true).await.unwrap();
    let own_done = h.core.complete_claim(h.hx.id, own.id).await.unwrap();
    assert!(own_done.completed);
    assert!(own_done.changed);
}

/// Reviews bind to the claim episode they reviewed (STRM-342): an
/// approval from a released episode must not complete a same-
/// millisecond reclaim by the same agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_does_not_carry_into_a_reclaimed_episode() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let reviewer = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: episode check").await;
    h.quiesce().await;

    // The manual clock never advances in this test: every event
    // shares one millisecond, so only episode identity can tell the
    // two claims apart.
    h.core.claim(author.member.id, task.id, true).await.unwrap();
    h.core
        .review(reviewer.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    // Hand the claim back and take it again: a new episode.
    h.core
        .claim(author.member.id, task.id, false)
        .await
        .unwrap();
    h.core.claim(author.member.id, task.id, true).await.unwrap();

    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked.completed, "old episode's approval must not carry");
    assert_eq!(blocked.gate.as_ref().unwrap().approvals, 0);

    h.core
        .review(reviewer.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    let done = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(done.completed);
}

/// A reviewer on its harness's default model has no identified model:
/// its approval is recorded but must not count toward the gate — the
/// synthetic `default@<harness>` grouping key does not name a model,
/// and the default could be the claimant's very model (STRM-342).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_model_reviewer_approval_does_not_count() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    // No model id: this member runs the fx harness's default model.
    let default_reviewer = add_model(&h, "fx", "", "Default Model").await;
    let diff = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: default reviewer").await;
    h.quiesce().await;
    h.core.claim(author.member.id, task.id, true).await.unwrap();

    let default_review = h
        .core
        .review(
            default_reviewer.member.id,
            task.id,
            ReviewOutcome::Approve,
            None,
        )
        .await
        .unwrap();
    assert!(
        !default_review.counts_toward_gate,
        "a default-model approval is recorded but does not count"
    );
    assert_eq!(
        default_review.review.reviewer_model, None,
        "a harness default has no identified model key"
    );

    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked.completed);
    assert_eq!(blocked.gate.as_ref().unwrap().approvals, 0);

    // An identified different-model approval still completes the claim.
    let diff_review = h
        .core
        .review(diff.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    assert!(diff_review.counts_toward_gate);
    let done = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(done.completed);
}

/// STRM-940: a default-model member has no identified model until the session
/// reports one. Once the harness reports the real model at session open, its
/// approval counts toward the gate (and the reported model wins).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reported_session_model_counts_toward_gate() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    // No model id: runs the harness default until the session reports one.
    let reviewer = add_model(&h, "vibe", "", "Vibe Reviewer").await;
    let task = h.say("task: reported model").await;
    h.quiesce().await;
    h.core.claim(author.member.id, task.id, true).await.unwrap();

    // Before the session reports a model, the approval does not count.
    let before = h
        .core
        .review(reviewer.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    assert!(!before.counts_toward_gate);
    assert_eq!(before.review.reviewer_model, None);

    // The harness reports the real model when the session opens.
    h.core
        .with_engine(move |e, now| {
            e.session_opened(
                now,
                reviewer.member.id,
                h.main,
                &chaos_core::adapter::SessionInfo {
                    caps: chaos_core::adapter::Caps::empty(),
                    protocol: Arc::from("acp/v1"),
                    native_ref: Arc::from("sess-1"),
                    agent_name: Some(Arc::from("vibe")),
                    unused_extensions: Vec::new(),
                    chat_tools: chaos_core::adapter::ChatToolsTransport::None,
                    model: Some(Arc::from("devstral-small")),
                    models: Vec::new(),
                    model_note: None,
                },
            );
        })
        .await
        .unwrap();

    // A fresh approval after the report counts (different model).
    let after = h
        .core
        .review(
            reviewer.member.id,
            task.id,
            ReviewOutcome::Approve,
            Some("re-reviewed after model reported"),
        )
        .await
        .unwrap();
    assert!(
        after.counts_toward_gate,
        "reported session model should count"
    );
    assert_eq!(
        after.review.reviewer_model.as_deref(),
        Some("devstral-small")
    );

    let done = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(done.completed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_and_completion_are_system_timeline_events() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let reviewer = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: timeline review events").await;
    h.quiesce().await;
    h.core.claim(author.member.id, task.id, true).await.unwrap();
    h.core
        .review(
            reviewer.member.id,
            task.id,
            ReviewOutcome::Approve,
            Some("looks good"),
        )
        .await
        .unwrap();
    let done = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(done.completed);

    let history = h.core.history(h.main, 100).await.unwrap();
    let events: Vec<String> = history
        .iter()
        .filter(|m| m.origin == Origin::System)
        .map(|m| m.body.to_string())
        .collect();
    assert_eq!(
        events,
        vec![
            format!("Alpha Model claimed #{}", task.seq),
            format!("Beta Model approved #{}: looks good", task.seq),
            format!("Alpha Model completed #{}", task.seq),
        ]
    );
}

/// STRM-1081: an approval on a claim whose author model is unknown is
/// recorded (the audit trail keeps it) but never counts; the gate says
/// "author model unknown" rather than guessing the configured model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_author_model_records_approval_but_gate_says_unknown() {
    let mut h = Harness::new().await;
    let author = add_model(&h, "fx", "", "Unknown Author").await;
    let reviewer = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: unknown author").await;
    h.quiesce().await;

    let claimed = h.core.claim(author.member.id, task.id, true).await.unwrap();
    assert_eq!(
        claimed.claim.as_ref().unwrap().model,
        None,
        "a member with no identified model records no claim model"
    );
    let reviewed = h
        .core
        .review(reviewer.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    assert!(
        !reviewed.counts_toward_gate,
        "an approval with unknown author model must not count"
    );
    assert_eq!(reviewed.review.reviewer_model.as_deref(), Some("model-b"));
    assert_eq!(reviewed.review.author_model, None);

    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked.completed);
    let gate = blocked.gate.as_ref().unwrap();
    assert_eq!(gate.approvals, 0);
    assert_eq!(gate.uncounted.len(), 1);
    assert_eq!(gate.uncounted[0].reviewer, reviewer.member.id);
    assert_eq!(gate.uncounted[0].reason.as_ref(), "author model unknown");

    // The gate summary the room reads carries the same reason (MCP view).
    let scope_author = scope(&h, author.member.id);
    let tool = h
        .tool_approved(
            scope_author,
            "chat_claim",
            json!({"message_id": task.id.0, "done": true}),
        )
        .await
        .unwrap();
    assert_eq!(tool["completed"], json!(false));
    assert_eq!(tool["gate"]["passes"], json!(false));
    assert_eq!(tool["gate"]["approvals"], json!(0));
    assert_eq!(
        tool["gate"]["uncounted"][0]["reason"],
        json!("author model unknown")
    );
    assert_eq!(
        tool["gate"]["uncounted"][0]["reviewer"],
        json!(reviewer.member.handle.as_ref())
    );
}

/// STRM-1081: two members configured with different models that both fell
/// back to the same harness default do not count for each other, even
/// though their configured models differ. A genuinely different resolved
/// model still counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn members_fallen_back_to_the_same_default_do_not_count() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let reviewer = add_model(&h, "fx", "model-b", "Beta Model").await;
    let other = add_model(&h, "fx", "model-c", "Gamma Model").await;
    let task = h.say("task: same fallback default").await;
    h.quiesce().await;

    for member in [author.member.id, reviewer.member.id] {
        let (channel, member) = (h.main, member);
        h.core
            .with_engine(move |e, now| {
                e.session_opened(
                    now,
                    member,
                    channel,
                    &chaos_core::adapter::SessionInfo {
                        caps: chaos_core::adapter::Caps::empty(),
                        protocol: Arc::from("acp/v1"),
                        native_ref: Arc::from("sess-default"),
                        agent_name: Some(Arc::from("fx")),
                        unused_extensions: Vec::new(),
                        chat_tools: chaos_core::adapter::ChatToolsTransport::None,
                        model: Some(Arc::from("harness-default")),
                        models: Vec::new(),
                        model_note: Some(Arc::from(
                            "this harness doesn't offer the requested model now; running its default",
                        )),
                    },
                );
            })
            .await
            .unwrap();
    }

    let claimed = h.core.claim(author.member.id, task.id, true).await.unwrap();
    assert_eq!(
        claimed.claim.as_ref().unwrap().model.as_deref(),
        Some("harness-default"),
        "the claim records the resolved default, not the configured model"
    );
    let reviewed = h
        .core
        .review(reviewer.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    assert!(
        !reviewed.counts_toward_gate,
        "same resolved default must not count even with different configured models"
    );
    assert_eq!(
        reviewed.review.reviewer_model.as_deref(),
        Some("harness-default")
    );
    assert_eq!(
        reviewed.review.author_model.as_deref(),
        Some("harness-default")
    );

    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked.completed);
    let gate = blocked.gate.as_ref().unwrap();
    assert_eq!(gate.approvals, 0);
    assert_eq!(
        gate.uncounted[0].reason.as_ref(),
        "same model: harness-default"
    );

    // A genuinely different resolved model still counts.
    let ok = h
        .core
        .review(other.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    assert!(ok.counts_toward_gate);
    let done = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(done.completed);
    assert_eq!(done.gate.as_ref().unwrap().approvals, 1);
}

/// STRM-1081: a session that fell back to the harness default without naming
/// a model has no identified model; the configured model is not substituted
/// for it. With the author on that fallback, the gate says "author model
/// unknown" instead of counting a different-model approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_default_without_model_id_is_unknown_not_configured() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let reviewer = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: unnamed fallback").await;
    h.quiesce().await;

    let (channel, member) = (h.main, author.member.id);
    h.core
        .with_engine(move |e, now| {
            e.session_opened(
                now,
                member,
                channel,
                &chaos_core::adapter::SessionInfo {
                    caps: chaos_core::adapter::Caps::empty(),
                    protocol: Arc::from("acp/v1"),
                    native_ref: Arc::from("sess-fallback"),
                    agent_name: Some(Arc::from("fx")),
                    unused_extensions: Vec::new(),
                    chat_tools: chaos_core::adapter::ChatToolsTransport::None,
                    model: None,
                    models: Vec::new(),
                    model_note: Some(Arc::from(
                        "this harness doesn't offer model-a now; running its default",
                    )),
                },
            );
        })
        .await
        .unwrap();

    let claimed = h.core.claim(author.member.id, task.id, true).await.unwrap();
    assert_eq!(
        claimed.claim.as_ref().unwrap().model,
        None,
        "an unnamed default fallback has no model key to record"
    );
    let reviewed = h
        .core
        .review(reviewer.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    assert!(!reviewed.counts_toward_gate);
    assert_eq!(reviewed.review.reviewer_model.as_deref(), Some("model-b"));
    assert_eq!(reviewed.review.author_model, None);
    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    let gate = blocked.gate.as_ref().unwrap();
    assert_eq!(gate.approvals, 0);
    assert_eq!(gate.uncounted[0].reason.as_ref(), "author model unknown");
}

/// STRM-1019 slice 1: a claim whose completion is blocked at the review
/// gate posts a review request the room can see, naming the eligible
/// different-model reviewers — same-model and model-less agents are not
/// eligible.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_completion_posts_review_request_naming_eligible_reviewers() {
    let mut h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    // Same canonical model through another harness: recorded, but not
    // eligible (the gate would not count its approval either).
    let same = add_model(&h, "codex", "model-a", "Alpha Same").await;
    let diff = add_model(&h, "fx", "model-b", "Beta Model").await;
    let task = h.say("task: ship it").await;
    h.quiesce().await;
    let claim = h
        .core
        .claim(author.member.id, task.id, true)
        .await
        .unwrap()
        .claim
        .unwrap();

    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked.completed);
    assert!(!blocked.changed);

    // STRM-1019/1021: the app gets the structured request for its claim panel.
    let event = h
        .wait_for(
            "review request event",
            |e| matches!(e, CoreEvent::ReviewRequested(r) if r.message == task.id),
        )
        .await;
    let CoreEvent::ReviewRequested(request) = event else {
        unreachable!()
    };
    assert_eq!(request.channel, h.main);
    assert_eq!(request.member, author.member.id);
    assert_eq!(request.claim_id, Some(claim.id));
    assert_eq!(request.eligible, vec![diff.member.id]);
    assert!(request.claimant_model_known);
    let snapshot = h.core.review_requests(h.main).await.unwrap();
    assert_eq!(snapshot, vec![request.clone()]);

    let notes: Vec<String> = h
        .history()
        .await
        .into_iter()
        .filter(|m| m.origin == Origin::System && m.body.contains("STRM-1019"))
        .map(|m| m.body.to_string())
        .collect();
    assert_eq!(notes.len(), 1, "one review request in the room: {notes:?}");
    let note = &notes[0];
    assert!(
        note.contains("asked the room for a different-model review"),
        "note asks for a review: {note}"
    );
    assert!(
        note.contains("Eligible reviewers: Beta Model"),
        "the different-model agent is named: {note}"
    );
    assert!(
        !note.contains("Alpha Same"),
        "the same-model agent is not eligible: {note}"
    );
    assert!(
        !note.contains("Hx"),
        "the human is not listed as an eligible agent reviewer: {note}"
    );
    // The claim stays open for the review to land.
    assert_eq!(h.core.open_claims(h.main).await.unwrap().len(), 1);

    // A counting approval lets the completion through and clears the request.
    h.core
        .review(diff.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    let done = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(done.completed);
    assert!(h.core.review_requests(h.main).await.unwrap().is_empty());
    let _ = same;
}

/// STRM-1019 slice 1: with no eligible different-model agent in the
/// room, the blocked completion says so instead of waiting silently.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_completion_without_eligible_reviewer_says_so() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let task = h.say("task: ship it alone").await;
    h.quiesce().await;
    h.core.claim(author.member.id, task.id, true).await.unwrap();

    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked.completed);

    let notes: Vec<String> = h
        .history()
        .await
        .into_iter()
        .filter(|m| m.origin == Origin::System && m.body.contains("STRM-1019"))
        .map(|m| m.body.to_string())
        .collect();
    assert_eq!(notes.len(), 1, "one review request in the room: {notes:?}");
    assert!(
        notes[0].contains("no eligible different-model reviewer is in this room"),
        "the room is told no reviewer is eligible: {}",
        notes[0]
    );
    assert!(
        notes[0].contains("a human can review or complete past the gate"),
        "the human escape hatch is named: {}",
        notes[0]
    );
    // The structured request says the same thing for the app's claim panel.
    let requests = h.core.review_requests(h.main).await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].eligible.is_empty());
    assert!(requests[0].claimant_model_known);
}

/// STRM-1019 slice 1: when the claimant's model is not identified, no
/// review can count yet — the note says that instead of naming
/// "eligible" reviewers the gate would never count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_completion_with_unidentified_claimant_model_says_so() {
    let mut h = Harness::new().await;
    // A plain harness agent runs its default: no identified model.
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: ship it default").await;
    h.quiesce().await;
    h.core.claim(bot.id, task.id, true).await.unwrap();

    let blocked = h.core.complete_claim(bot.id, task.id).await.unwrap();
    assert!(!blocked.completed);

    let notes: Vec<String> = h
        .history()
        .await
        .into_iter()
        .filter(|m| m.origin == Origin::System && m.body.contains("STRM-1019"))
        .map(|m| m.body.to_string())
        .collect();
    assert_eq!(notes.len(), 1, "one review request in the room: {notes:?}");
    assert!(
        notes[0].contains("their model is not identified, so no review can count yet"),
        "the unidentified-model case is explained: {}",
        notes[0]
    );
    // The app's structured request flags the unidentified claimant model.
    let requests = h.core.review_requests(h.main).await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].eligible.is_empty());
    assert!(!requests[0].claimant_model_known);
}

/// STRM-1019 wake path: a blocked completion wakes an eligible different-model
/// reviewer even when it is asleep, with a request it can act on and no reply
/// obligation. A same-model agent is not woken, and repeating the blocked
/// completion neither re-posts nor re-wakes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_completion_wakes_sleeping_eligible_reviewer() {
    let h = Harness::new().await;
    let author = add_model(&h, "fx", "model-a", "Alpha Model").await;
    let (diff, diff_fake) = add_sleeping_model(&h, "fx", "model-b", "Beta Model").await;
    let (same, same_fake) = add_sleeping_model(&h, "codex", "model-a", "Alpha Same").await;
    let prompts = |fake: &FakeAgent| fake.observed.lock().unwrap().prompts.clone();

    // Models start asleep; a human broadcast does not wake them.
    let task = h.say("task: wake the reviewer").await;
    h.quiesce().await;
    assert_eq!(
        h.core.agent_lifecycle(author.member.id).await.unwrap(),
        LifecycleState::Active
    );
    assert_eq!(
        h.core.agent_lifecycle(diff.member.id).await.unwrap(),
        LifecycleState::Sleeping
    );
    assert!(prompts(&diff_fake).is_empty());
    assert!(prompts(&same_fake).is_empty());

    // Claiming is quiet too.
    let claimed = h.core.claim(author.member.id, task.id, true).await.unwrap();
    let claim = claimed.claim.unwrap();
    assert_eq!(
        h.core.agent_lifecycle(diff.member.id).await.unwrap(),
        LifecycleState::Sleeping
    );
    assert!(prompts(&diff_fake).is_empty());

    // Blocked completion wakes the eligible reviewer with the request.
    let blocked = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked.completed);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if h.core.agent_lifecycle(diff.member.id).await.unwrap() == LifecycleState::Active
            && !prompts(&diff_fake).is_empty()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "eligible reviewer was not woken: lifecycle={:?} prompts={:?}",
            h.core.agent_lifecycle(diff.member.id).await.unwrap(),
            prompts(&diff_fake)
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    h.quiesce().await;
    assert_eq!(
        h.core.agent_lifecycle(diff.member.id).await.unwrap(),
        LifecycleState::Active
    );
    let seen = prompts(&diff_fake);
    assert_eq!(seen.len(), 1, "one review request prompt: {seen:?}");
    assert!(
        seen[0].contains("asked you for a review"),
        "prompt says why it woke: {}",
        seen[0]
    );
    assert!(
        seen[0].contains("STRM-1019"),
        "prompt carries the request note: {}",
        seen[0]
    );
    assert!(
        seen[0].contains("No reply is owed"),
        "a review request is not a reply ping: {}",
        seen[0]
    );
    // Same-model agent stays asleep and untouched.
    assert_eq!(
        h.core.agent_lifecycle(same.member.id).await.unwrap(),
        LifecycleState::Sleeping
    );
    assert!(prompts(&same_fake).is_empty());

    // The wake trigger is not a reply obligation.
    let note = h
        .history()
        .await
        .into_iter()
        .find(|m| m.origin == Origin::System && m.body.contains("STRM-1019"))
        .expect("review request note");
    assert_eq!(h.obligation(diff.member.id, note.id).await, None);

    // A repeat blocked attempt for the same claim is the same request: no
    // second note and no second wake.
    let blocked_again = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(!blocked_again.completed);
    h.quiesce().await;
    let notes = h
        .history()
        .await
        .into_iter()
        .filter(|m| m.origin == Origin::System && m.body.contains("STRM-1019"))
        .count();
    assert_eq!(notes, 1, "duplicate blocked attempt does not re-post");
    assert_eq!(
        prompts(&diff_fake).len(),
        1,
        "duplicate blocked attempt does not re-wake"
    );

    // The woken reviewer can approve and the claim completes.
    let reviewed = h
        .core
        .review(diff.member.id, task.id, ReviewOutcome::Approve, None)
        .await
        .unwrap();
    assert!(reviewed.counts_toward_gate);
    let done = h
        .core
        .complete_claim(author.member.id, task.id)
        .await
        .unwrap();
    assert!(done.completed);
    assert_eq!(done.gate.as_ref().unwrap().approvals, 1);
    let _ = claim;
}
