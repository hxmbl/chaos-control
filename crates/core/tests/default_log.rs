//! Exercises default log output through the real host, store, engine, ACP
//! adapters and file sink. Only the agent transport and clock are faked.
mod common;

use std::{fs, time::SystemTime};

use chaos_core::{lifecycle::LifecycleState, types::BatchId};
use common::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_log_follows_three_agent_routing_without_payloads() {
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cc-log-836-{}-{nonce}", std::process::id()));
    chaos_log::init(chaos_log::Config {
        log_dir: Some(dir.clone()),
        stderr: false,
        ..Default::default()
    });
    let mut h = Harness::new().await;
    let one = h.agent("one", script(json!({"turns": [{"steps": [
        {"tool_call": "execute echo TOOL_TITLE_SENTINEL"},
        {"permission_kind": {"title": "PERMISSION_TITLE_SENTINEL", "kind": "execute", "name": "TOOL_NAME_SENTINEL", "raw_input": {"command": "ARGUMENT_SENTINEL"}}},
        {"text": "FINAL_TEXT_SENTINEL"}
    ]}]}))).await;
    let two = h
        .agent(
            "two",
            script(json!({"protocol": 2, "turns": [{"steps": [
                {"tool_call": "SECOND_TOOL_SENTINEL"},
                {"error": "PROVIDER_FAILURE_SENTINEL"}
            ]}]})),
        )
        .await;
    let three = h
        .agent(
            "three",
            script(json!({"turns": [{"steps": [
        {"tool_call": "THIRD_TOOL_SENTINEL"}, {"gate": "finish"}
    ], "stop": "cancelled"}]})),
        )
        .await;
    h.core
        .set_agent_lifecycle(three.id, LifecycleState::Sleeping, true)
        .await
        .unwrap();

    let post = h.say("@one MESSAGE_BODY_SENTINEL").await;
    let approval = h
        .wait_for("approval requested", |event| {
            matches!(event, chaos_core::engine::CoreEvent::ApprovalRequested(_))
        })
        .await;
    let chaos_core::engine::CoreEvent::ApprovalRequested(request) = approval else {
        unreachable!();
    };
    assert_eq!(
        request.operation.summary.as_deref(),
        Some("PERMISSION_TITLE_SENTINEL")
    );
    assert_eq!(request.agent, one.id);
    let raw = request
        .operation
        .raw
        .as_ref()
        .expect("ACP retains the original request")
        .to_string();
    assert!(raw.contains("ARGUMENT_SENTINEL"));
    assert!(raw.contains("TOOL_NAME_SENTINEL"));
    let one_turn = request.turn.expect("request belongs to one's turn");
    let chaos_core::approval::ApprovalChoices::ProviderOptions { options } = &request.choices
    else {
        panic!("expected ACP provider options");
    };
    let deny = options
        .iter()
        .find(|option| {
            option.kind.as_deref() == Some("reject_once") || option.id.as_ref() == "deny"
        })
        .unwrap();
    h.core
        .resolve_approval(&request.cc_request_id, &deny.id)
        .unwrap();

    h.until("one settled and two failed", |db| {
        db.query_row(
            "SELECT COUNT(*) FROM batches WHERE state IN ('settled', 'failed')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .ok()
            == Some(2)
    })
    .await;
    assert!(h.prompts("one")[0].contains("MESSAGE_BODY_SENTINEL"));
    assert!(h.prompts("three").is_empty());

    // Wake the previously skipped agent, then simulate a long-running turn
    // without a five-minute wall-clock wait or relying on real provider access.
    for agent in [one.id, two.id] {
        h.core
            .set_agent_lifecycle(agent, LifecycleState::Sleeping, true)
            .await
            .unwrap();
    }
    let third_post = h.say("@three follow-up").await;
    assert_eq!(h.wait_prompts("three", 1).await.len(), 1);
    h.clock.advance(300_000);
    h.fake("three").gates.open("finish");
    h.until("third turn settled", |db| {
        db.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .ok()
            == Some(2)
    })
    .await;

    h.core.shutdown().await;
    chaos_log::shutdown();
    let log = fs::read_to_string(dir.join("chaos-control.log")).unwrap();
    fs::remove_dir_all(dir).unwrap();

    let route = log
        .lines()
        .find(|line| line.contains(&format!("message routed message={}", post.id)))
        .unwrap();
    assert!(route.contains("queued=2 skipped=1"), "{route}");
    assert!(
        route.contains(&format!("{}:agent_sleeping", three.id)),
        "{route}"
    );
    let trace = |turn| {
        log.lines()
            .filter(move |line| {
                line.split_whitespace()
                    .any(|field| field == format!("turn={turn}"))
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let one_log = trace(one_turn);
    for part in [
        "wake_reasons=[mention]",
        "turn started delivery=accepted",
        "tool called kind=other",
        "approval requested",
        "approval decided outcome=selected",
        "turn ended outcome=completed",
        "duration_ms=",
    ] {
        assert!(one_log.contains(part), "missing {part}: {one_log}");
    }
    let dispatched_turn = |handle| {
        let prefix = format!("turn dispatched agent_handle={handle} ");
        let line = log.lines().find(|line| line.contains(&prefix)).unwrap();
        BatchId(
            line.split_whitespace()
                .find_map(|field| field.strip_prefix("turn="))
                .unwrap()
                .parse()
                .unwrap(),
        )
    };
    let two_log = trace(dispatched_turn("two"));
    for part in [
        "wake_reasons=[broadcast]",
        "tool called kind=other",
        "turn failed phase=execution kind=Protocol",
        "error=\"unexpected provider response\"",
        "duration_ms=",
        "retry_at=",
    ] {
        assert!(two_log.contains(part), "missing {part}: {two_log}");
    }
    assert!(two_log.contains(&format!("agent={}", two.id)));
    let three_log = trace(dispatched_turn("three"));
    for part in [
        "wake_reasons=[mention]",
        &format!("trigger_messages=[{}]", third_post.id),
        "tool called kind=other",
        "turn ended outcome=cancelled duration_ms=300000",
    ] {
        assert!(three_log.contains(part), "missing {part}: {three_log}");
    }
    for content in [
        "MESSAGE_BODY_SENTINEL",
        "TOOL_TITLE_SENTINEL",
        "PERMISSION_TITLE_SENTINEL",
        "TOOL_NAME_SENTINEL",
        "ARGUMENT_SENTINEL",
        "FINAL_TEXT_SENTINEL",
        "SECOND_TOOL_SENTINEL",
        "THIRD_TOOL_SENTINEL",
        "PROVIDER_FAILURE_SENTINEL",
    ] {
        assert!(
            !log.contains(content),
            "default log leaked {content}: {log}"
        );
    }
}
