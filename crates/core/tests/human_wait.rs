//! STRM-1084: an agent can say it is waiting on the human, the room can see
//! it, a human answer releases it, and the marker survives a restart.

mod common;

use chaos_core::{
    engine::{Engine, PostRequest},
    mcp::Scope,
    policy::Policy,
    store::Store,
    types::*,
};
use common::*;
use serde_json::json;

const T0: Millis = 1_000_000;
const PROJECT: &str = "0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59";

fn scope(h: &Harness, agent: MemberId) -> Scope {
    Scope {
        agent,
        channel: h.main,
        epoch: 0,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_on_human_is_visible_and_released_by_a_human_answer() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: decide the API shape").await;
    h.quiesce().await;

    let out = h
        .core
        .tool(
            scope(&h, bot.id),
            "chat_wait",
            json!({"message_id": task.id.0, "question": "Which API shape do you want?"}),
        )
        .await
        .unwrap();
    assert_eq!(out["ok"], true);
    assert_eq!(out["waiting"], true);
    assert_eq!(out["wait"]["question"], "Which API shape do you want?");

    let ctx = h
        .core
        .tool(scope(&h, bot.id), "chat_context", json!({}))
        .await
        .unwrap();
    let waiting = ctx["waiting_on_human"].as_array().unwrap();
    assert_eq!(waiting.len(), 1, "{ctx}");
    assert_eq!(waiting[0]["handle"], "bot");
    assert_eq!(waiting[0]["message_id"], task.id.0);
    assert_eq!(waiting[0]["question"], "Which API shape do you want?");
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert!(
        st.presence
            .as_deref()
            .is_some_and(|p| p.contains("waiting on human: Which API shape do you want?")),
        "presence shows the wait: {st:?}"
    );

    // A human answer in the channel releases the wait and clears presence.
    h.say("Use option A.").await;
    h.quiesce().await;
    let ctx = h
        .core
        .tool(scope(&h, bot.id), "chat_context", json!({}))
        .await
        .unwrap();
    assert!(ctx["waiting_on_human"].as_array().unwrap().is_empty());
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert!(
        !st.presence
            .as_deref()
            .is_some_and(|p| p.contains("waiting on human")),
        "human answer clears presence: {st:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_can_be_cleared_and_replaced() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let task = h.say("task: decide").await;
    h.quiesce().await;
    let bot_scope = scope(&h, bot.id);

    let first = h
        .core
        .tool(
            bot_scope,
            "chat_wait",
            json!({"message_id": task.id.0, "question": "First question?"}),
        )
        .await
        .unwrap();
    assert_eq!(first["waiting"], true);
    let second = h
        .core
        .tool(
            bot_scope,
            "chat_wait",
            json!({"message_id": task.id.0, "question": "Second question?"}),
        )
        .await
        .unwrap();
    assert_eq!(second["waiting"], true);
    let ctx = h
        .core
        .tool(bot_scope, "chat_context", json!({}))
        .await
        .unwrap();
    let waits = ctx["waiting_on_human"].as_array().unwrap();
    assert_eq!(waits.len(), 1, "one open wait per agent: {ctx}");
    assert_eq!(waits[0]["question"], "Second question?");

    let cleared = h
        .core
        .tool(
            bot_scope,
            "chat_wait",
            json!({"message_id": task.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(cleared["waiting"], false);
    assert_eq!(cleared["changed"], true);
    let ctx = h
        .core
        .tool(bot_scope, "chat_context", json!({}))
        .await
        .unwrap();
    assert!(ctx["waiting_on_human"].as_array().unwrap().is_empty());
}

#[test]
fn open_wait_survives_restart() {
    let dir = std::env::temp_dir().join(format!(
        "chaos-human-wait-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = ProjectId::parse(PROJECT).unwrap();
    let (channel, bot, message) = {
        let mut store = Store::open(&dir).unwrap();
        store.ensure_project(&p, "Test", None, T0).unwrap();
        let channel = store.ensure_channel(&p, "main", T0).unwrap();
        let hx = store.ensure_member(MemberKind::Human, "hx", "Hx").unwrap();
        let bot = store
            .ensure_member(MemberKind::Agent, "bot", "Bot")
            .unwrap();
        store.join_project(&p, hx.id, T0).unwrap();
        store.join_project(&p, bot.id, T0).unwrap();
        store.join(channel.id, &hx, 20, T0).unwrap();
        store.join(channel.id, &bot, 20, T0).unwrap();
        let mut engine = Engine::new(store, Policy::default(), T0).unwrap();
        let posted = engine
            .post(
                T0,
                PostRequest {
                    author: hx.id,
                    channel: channel.id,
                    body: "task: decide",
                    reply_to: None,
                    origin: Origin::Composer,
                    client_request_id: None,
                },
            )
            .unwrap();
        engine
            .set_human_wait(T0 + 1, bot.id, posted.message.id, Some("Need a decision"))
            .unwrap();
        (channel.id, bot.id, posted.message.id)
    };
    let _ = message;
    let store = Store::open(&dir).unwrap();
    let waits = store.open_human_waits(channel).unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].agent, bot);
    assert_eq!(waits[0].question.as_ref(), "Need a decision");
    let _ = std::fs::remove_dir_all(&dir);
}
