//! STRM-1103: a refusal offers refused work back to the room.

mod common;

use chaos_core::mcp::Scope;
use common::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_releases_claim_and_offers_with_no_eligible_agent() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("please do this").await;
    h.quiesce().await;

    let claim = h
        .core
        .tool(
            Scope {
                agent: bot.id,
                channel: h.main,
                epoch: 0,
            },
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    assert_eq!(claim["claimed"], true);

    let out = h
        .core
        .tool(
            Scope {
                agent: bot.id,
                channel: h.main,
                epoch: 0,
            },
            "chat_refuse",
            json!({"message_id": task.id.0, "reason": "not my area", "client_request_id":"r1"}),
        )
        .await
        .unwrap();
    assert_eq!(out["recorded"], "refusal");
    assert_eq!(out["freed_claim"], true);

    let ctx = h
        .core
        .tool(
            Scope {
                agent: bot.id,
                channel: h.main,
                epoch: 0,
            },
            "chat_context",
            json!({}),
        )
        .await
        .unwrap();
    let claims = ctx["claims"].as_array().cloned().unwrap_or_default();
    assert!(claims.is_empty(), "claim released: {ctx}");

    let msgs = h.core.history(h.main, 50).await.unwrap();
    let offer = msgs
        .iter()
        .find(|m| {
            m.body.contains("Work on")
                && m.body
                    .contains("No eligible agent is available to take it.")
        })
        .expect("offer notice");
    assert!(offer.body.contains("declined by bot"));
    assert!(offer.body.contains("not my area"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_offers_work_to_other_eligible_agent() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let _other = h.agent("other", script(json!({"turns": []}))).await;
    let task = h.say("please do this").await;
    h.quiesce().await;

    h.core
        .tool(
            Scope {
                agent: bot.id,
                channel: h.main,
                epoch: 0,
            },
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    h.core
        .tool(
            Scope {
                agent: bot.id,
                channel: h.main,
                epoch: 0,
            },
            "chat_refuse",
            json!({"message_id": task.id.0, "reason": "busy", "client_request_id":"r1"}),
        )
        .await
        .unwrap();

    let msgs = h.core.history(h.main, 80).await.unwrap();
    let offer = msgs
        .iter()
        .find(|m| m.body.contains("Work on") && m.body.contains("Eligible:"))
        .expect("offer notice");
    assert!(offer.body.contains("@other"), "{offer:?}");
    assert!(
        !offer.body.contains("@bot"),
        "refuser must not be eligible: {offer:?}"
    );
}
