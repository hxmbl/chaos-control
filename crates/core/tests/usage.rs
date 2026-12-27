//! STRM-1004: harness-reported usage flows from ACP updates into the store,
//! per session and per model call, while a harness that reports none writes
//! nothing.
mod common;

use std::{path::PathBuf, sync::Arc, time::Duration};

use chaos_core::{
    acp::{AcpAdapter, SpawnTransport},
    host::AgentSpec,
    usage::{TokenUsage, UsageCost},
};
use common::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_usage_updates_are_stored_per_session_and_per_model_call() {
    let mut h = Harness::new().await;
    let agent = h
        .agent(
            "usage",
            script(json!({
                "models": [["gpt-6-luna", "6 Luna"]],
                "turns": [{"steps": [
                    {"text": "working"},
                    {"token_usage": {
                        "total_tokens": 120,
                        "input_tokens": 90,
                        "output_tokens": 30,
                        "thought_tokens": 5,
                        "cached_read_tokens": 40,
                        "cached_write_tokens": 10,
                        "model": "provider/model-a"
                    }},
                    {"token_usage": {
                        "total_tokens": 50,
                        "input_tokens": 40,
                        "output_tokens": 10
                    }},
                    {"usage_update": {
                        "used": 120,
                        "size": 200000,
                        "cost_amount": 0.045,
                        "cost_currency": "USD",
                        "cumulative_total_tokens": 170
                    }},
                    {"usage_update": {"used": 130, "size": 200000}},
                    {"text": "done"}
                ]}]
            })),
        )
        .await;
    h.say("@usage report your usage").await;
    h.until("turn settled", |db| {
        db.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .ok()
            == Some(1)
    })
    .await;

    let channel = h.main;
    let (session, calls) = h
        .core
        .with_engine(move |e, _| {
            (
                e.store().session_usage(agent.id, channel),
                e.store().model_call_usage(agent.id, channel),
            )
        })
        .await
        .unwrap();

    let session = session.unwrap().expect("session usage stored");
    assert_eq!(session.model.as_deref(), Some("gpt-6-luna"));
    assert_eq!(session.used_tokens, Some(130));
    assert_eq!(session.context_size, Some(200_000));
    let cost = session.cost.expect("cost stored");
    assert!((cost.amount - 0.045).abs() < 1e-9);
    assert_eq!(cost.currency.as_ref(), "USD");
    let cumulative = session.cumulative.expect("cumulative total stored");
    assert_eq!(cumulative.usage.total_tokens, 170);
    assert!(cumulative.models.is_empty());

    let calls = calls.unwrap();
    assert_eq!(calls.len(), 2);
    assert!(
        calls.iter().all(|call| call.turn.is_some()),
        "both calls belong to the turn: {calls:?}"
    );
    assert_eq!(calls[0].model.as_deref(), Some("provider/model-a"));
    assert_eq!(
        calls[0].usage,
        TokenUsage {
            total_tokens: 120,
            input_tokens: Some(90),
            output_tokens: Some(30),
            thought_tokens: Some(5),
            cached_read_tokens: Some(40),
            cached_write_tokens: Some(10),
        }
    );
    // The second update omitted `model`; it is attributed to the session's
    // configured model.
    assert_eq!(calls[1].model.as_deref(), Some("gpt-6-luna"));
    assert_eq!(
        calls[1].usage,
        TokenUsage {
            total_tokens: 50,
            input_tokens: Some(40),
            output_tokens: Some(10),
            ..TokenUsage::default()
        }
    );

    // Opening a fresh session resets the session-level snapshot but keeps
    // the per-call history.
    let (session, calls) = h
        .core
        .with_engine(move |e, _| {
            e.store()
                .record_session(agent.id, channel, "acp/v1", "fresh-session", T0 + 1)
                .unwrap();
            (
                e.store().session_usage(agent.id, channel),
                e.store().model_call_usage(agent.id, channel),
            )
        })
        .await
        .unwrap();
    assert!(
        session.unwrap().is_none(),
        "fresh session has no stale usage"
    );
    assert_eq!(calls.unwrap().len(), 2, "per-call history survives reopen");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_v2_usage_updates_patch_the_session_snapshot() {
    let mut h = Harness::new().await;
    let agent = h
        .agent(
            "usage2",
            script(json!({
                "protocol": 2,
                "models": [["gpt-6-luna", "6 Luna"]],
                "turns": [{"steps": [
                    {"token_usage": {"total_tokens": 12, "input_tokens": 9, "output_tokens": 3, "model": "gpt-6-luna"}},
                    {"usage_update": {
                        "used": 12,
                        "size": 258400,
                        "cost_amount": 0.5,
                        "cost_currency": "USD"
                    }},
                    {"usage_update": {"used": 20, "size": 258400}},
                    {"text": "done"}
                ]}]
            })),
        )
        .await;
    h.say("@usage2 report your usage").await;
    h.until("turn settled", |db| {
        db.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .ok()
            == Some(1)
    })
    .await;

    let channel = h.main;
    let (session, calls) = h
        .core
        .with_engine(move |e, _| {
            (
                e.store().session_usage(agent.id, channel),
                e.store().model_call_usage(agent.id, channel),
            )
        })
        .await
        .unwrap();
    let session = session.unwrap().expect("session usage stored");
    assert_eq!(session.used_tokens, Some(20));
    assert_eq!(session.context_size, Some(258_400));
    assert_eq!(
        session.cost,
        Some(UsageCost {
            amount: 0.5,
            currency: "USD".into(),
        })
    );
    let calls = calls.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model.as_deref(), Some("gpt-6-luna"));
    assert!(calls[0].turn.is_some());
    assert_eq!(calls[0].usage.total_tokens, 12);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_that_sends_no_usage_records_nothing() {
    let mut h = Harness::new().await;
    let agent = h
        .agent(
            "silent",
            script(json!({"turns": [{"steps": [{"text": "plain reply"}]}]})),
        )
        .await;
    h.say("@silent hello").await;
    h.until("turn settled", |db| {
        db.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .ok()
            == Some(1)
    })
    .await;

    let channel = h.main;
    let (session, calls) = h
        .core
        .with_engine(move |e, _| {
            (
                e.store().session_usage(agent.id, channel),
                e.store().model_call_usage(agent.id, channel),
            )
        })
        .await
        .unwrap();
    assert!(session.unwrap().is_none(), "no session usage row");
    assert!(calls.unwrap().is_empty(), "no model-call usage rows");
}

/// Live verification (ignored): a signed-in codex-acp 2.18.0 reports
/// `token_usage` per model call and a session `usage_update`.
///
/// ```sh
/// CHAOS_LIVE_ACP=codex-acp cargo test -p chaos-core --test usage live_codex \
///   -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "spawns a real signed-in agent"]
async fn live_codex_acp_2_18_reports_per_call_usage() {
    let command = std::env::var("CHAOS_LIVE_ACP").unwrap_or_else(|_| "codex-acp".into());
    let h = Harness::new().await;
    let adapter = Arc::new(AcpAdapter::new(Arc::new(SpawnTransport {
        command: PathBuf::from(command),
        args: Vec::new(),
        env: vec![("INITIAL_AGENT_MODE".into(), "read-only".into())],
        record: std::env::var("CHAOS_LIVE_RECORD").ok().map(PathBuf::from),
    })));
    let agent = h
        .core
        .add_agent(
            AgentSpec {
                handle: "codex-live".into(),
                name: "Codex live".into(),
                adapter,
                cwd: Some(std::env::temp_dir()),
                ping_answers: None,
            },
            h.main,
        )
        .await
        .unwrap();
    activate_agent(&h.core, agent.id).await;
    h.say("@codex-live Reply with exactly one word: pong").await;

    let channel = h.main;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let (session, calls) = loop {
        let (session, calls) = h
            .core
            .with_engine(move |e, _| {
                (
                    e.store().session_usage(agent.id, channel),
                    e.store().model_call_usage(agent.id, channel),
                )
            })
            .await
            .unwrap();
        let (session, calls) = (session.unwrap(), calls.unwrap());
        if session.is_some() && !calls.is_empty() {
            break (session, calls);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for live usage (session={session:?}, calls={calls:?})"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    println!("live session usage: {session:?}");
    println!("live model calls: {calls:?}");
    let session = session.expect("session usage");
    assert!(session.used_tokens.unwrap_or(0) > 0);
    assert!(session.context_size.unwrap_or(0) > 0);
    assert!(calls.iter().any(|call| call.usage.total_tokens > 0));
    h.core.shutdown().await;
}
