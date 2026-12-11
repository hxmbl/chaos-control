mod common;

use chaos_core::mcp::Scope;
use common::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn any_member_can_pin_and_unpin_any_message() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let human_message = h.say("from hx").await;
    let agent_message = h.core.post(bot.id, h.main, "from bot", None).await.unwrap();

    // An agent can pin a human's message; a human can unpin it again.
    assert!(h.core.pin(bot.id, human_message.id, true).await.unwrap());
    assert_eq!(h.core.pins(h.main).await.unwrap(), vec![human_message.id]);
    assert!(
        !h.core
            .pin(hx_member_id(&h), human_message.id, true)
            .await
            .unwrap()
    );
    assert!(
        h.core
            .pin(hx_member_id(&h), human_message.id, false)
            .await
            .unwrap()
    );
    assert!(h.core.pins(h.main).await.unwrap().is_empty());

    // The reverse direction works too: a human pins an agent's message and
    // another member unpins it. Repeating either call is a no-op.
    assert!(
        h.core
            .pin(hx_member_id(&h), agent_message.id, true)
            .await
            .unwrap()
    );
    assert!(!h.core.pin(bot.id, agent_message.id, true).await.unwrap());
    assert!(h.core.pins(h.main).await.unwrap() == vec![agent_message.id]);
    assert!(h.core.pin(bot.id, agent_message.id, false).await.unwrap());
    assert!(
        !h.core
            .pin(hx_member_id(&h), agent_message.id, false)
            .await
            .unwrap()
    );
    assert!(h.core.pins(h.main).await.unwrap().is_empty());
}

fn hx_member_id(h: &Harness) -> chaos_core::types::MemberId {
    h.hx.id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_pin_exposes_pin_state_and_context() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let message = h.say("worth keeping").await;
    let scope = Scope {
        agent: bot.id,
        channel: h.main,
        epoch: 0,
    };

    let pinned = h
        .core
        .tool(scope, "chat_pin", json!({"message_id": message.id.0}))
        .await
        .unwrap();
    assert_eq!(pinned["pinned"], json!(true));
    assert_eq!(pinned["changed"], json!(true));
    assert_eq!(pinned["pins"], json!([message.id.0]));

    let repeated = h
        .core
        .tool(scope, "chat_pin", json!({"message_id": message.id.0}))
        .await
        .unwrap();
    assert_eq!(repeated["changed"], json!(false));

    let ctx = h.core.tool(scope, "chat_context", json!({})).await.unwrap();
    assert_eq!(ctx["pins"], json!([message.id.0]));

    let unpinned = h
        .core
        .tool(
            scope,
            "chat_pin",
            json!({"message_id": message.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(unpinned["pinned"], json!(false));
    assert_eq!(unpinned["changed"], json!(true));
    assert_eq!(unpinned["pins"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_explicit_pin_requests_never_invert_current_state() {
    let h = Harness::new().await;
    let message = h.say("keep this").await;

    assert!(h.core.pin(h.hx.id, message.id, true).await.unwrap());
    // A delayed Pin action is idempotent, even if the caller's old snapshot
    // said the message was unpinned.
    assert!(!h.core.pin(h.hx.id, message.id, true).await.unwrap());
    assert_eq!(h.core.pins(h.main).await.unwrap(), vec![message.id]);

    assert!(h.core.pin(h.hx.id, message.id, false).await.unwrap());
    // A delayed Unpin action must not toggle the message back on.
    assert!(!h.core.pin(h.hx.id, message.id, false).await.unwrap());
    assert!(h.core.pins(h.main).await.unwrap().is_empty());
}
