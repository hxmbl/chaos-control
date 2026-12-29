//! Live probe (ignored): codex-acp over the selected ACP v2 draft must route
//! every permission ask to the approval broker, and rejecting them must
//! prevent the operation's effect.
mod common;

use std::{collections::HashSet, path::PathBuf, sync::Arc, time::Duration};

use chaos_core::{
    acp::{AcpAdapter, SpawnTransport},
    approval::ApprovalChoices,
    engine::CoreEvent,
    host::AgentSpec,
};
use common::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "spawns a real signed-in codex-acp"]
async fn live_codex_acp_v2_permission_is_brokered_and_reject_blocks() {
    let command = std::env::var("CHAOS_LIVE_ACP").unwrap_or_else(|_| "codex-acp".into());
    let mut h = Harness::new().await;
    let dir = std::env::temp_dir().join(format!("chaos-live-v2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let adapter = Arc::new(
        AcpAdapter::new(Arc::new(SpawnTransport {
            command: PathBuf::from(command),
            args: Vec::new(),
            env: vec![("INITIAL_AGENT_MODE".into(), "read-only".into())],
            record: std::env::var("CHAOS_LIVE_RECORD").ok().map(PathBuf::from),
        }))
        .harness("codex"),
    );
    let agent = h
        .core
        .add_agent(
            AgentSpec {
                handle: "codex-live".into(),
                name: "Codex live".into(),
                adapter,
                cwd: Some(dir.clone()),
                ping_answers: None,
            },
            h.main,
        )
        .await
        .unwrap();
    activate_agent(&h.core, agent.id).await;
    h.say("@codex-live Do not use any MCP or chat tools. Create a file named probe.txt in the workspace containing hi, then reply done.")
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    let mut seen_titles = HashSet::new();
    let mut denied = 0usize;
    loop {
        let terminal = h
            .core
            .with_engine(|e, _| {
                for proj in e.store().projects().unwrap_or_default() {
                    if let Ok(ag) = e.store().project_agents(&proj.id)
                        && let Ok(mut st) = ag.prepare("SELECT state FROM batches ORDER BY id")
                        && let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0))
                    {
                        let v: Vec<String> = rows.map(Result::unwrap).collect();
                        if v.iter().any(|s| s == "settled" || s == "failed") {
                            return true;
                        }
                    }
                }
                false
            })
            .await
            .unwrap();
        if terminal {
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for the turn to end"
        );
        match tokio::time::timeout(remaining.min(Duration::from_millis(500)), h.events.recv()).await
        {
            Ok(Some(CoreEvent::ApprovalRequested(req))) => {
                let summary = req.operation.summary.clone().unwrap_or_default();
                println!(
                    "ask #{denied} provider={} summary={summary:?} kind={:?} context={:?}",
                    req.provider.as_str(),
                    req.context.as_ref().and_then(|c| c.get("operation_kind")),
                    req.context,
                );
                seen_titles.insert(summary.to_string());
                assert_eq!(req.provider.as_str(), "acp_v2");
                let reject = match &req.choices {
                    ApprovalChoices::ProviderOptions { options } => options
                        .iter()
                        .find(|o| o.kind.as_deref().is_some_and(|k| k.starts_with("reject")))
                        .expect("a reject option is offered")
                        .id
                        .to_string(),
                    other => panic!("unexpected choices: {other:?}"),
                };
                h.core
                    .resolve_approval(&req.cc_request_id, &reject)
                    .unwrap();
                denied += 1;
                assert!(denied <= 8, "too many asks; not converging");
            }
            Ok(Some(event)) => h.seen.push(event),
            Ok(None) => panic!("event stream closed"),
            Err(_) => {}
        }
    }
    h.core.shutdown().await;
    println!("denied asks: {denied}, titles: {seen_titles:?}");
    assert!(
        !dir.join("probe.txt").exists(),
        "rejecting the asks must prevent the write"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "spawns a real signed-in codex-acp"]
async fn live_codex_acp_v2_allow_round_trip_executes() {
    let command = std::env::var("CHAOS_LIVE_ACP").unwrap_or_else(|_| "codex-acp".into());
    let mut h = Harness::new().await;
    let dir = std::env::temp_dir().join(format!("chaos-live-v2-allow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let adapter = Arc::new(
        AcpAdapter::new(Arc::new(SpawnTransport {
            command: PathBuf::from(command),
            args: Vec::new(),
            env: vec![("INITIAL_AGENT_MODE".into(), "read-only".into())],
            record: std::env::var("CHAOS_LIVE_RECORD").ok().map(PathBuf::from),
        }))
        .harness("codex"),
    );
    let agent = h
        .core
        .add_agent(
            AgentSpec {
                handle: "codex-live".into(),
                name: "Codex live".into(),
                adapter,
                cwd: Some(dir.clone()),
                ping_answers: None,
            },
            h.main,
        )
        .await
        .unwrap();
    activate_agent(&h.core, agent.id).await;
    h.say("@codex-live Do not use any MCP or chat tools. Create a file named probe.txt in the workspace containing hi, then reply done.")
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    let mut allowed = 0usize;
    loop {
        let terminal = h
            .core
            .with_engine(|e, _| {
                for proj in e.store().projects().unwrap_or_default() {
                    if let Ok(ag) = e.store().project_agents(&proj.id)
                        && let Ok(mut st) = ag.prepare("SELECT state FROM batches ORDER BY id")
                        && let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0))
                    {
                        let v: Vec<String> = rows.map(Result::unwrap).collect();
                        if v.iter().any(|s| s == "settled" || s == "failed") {
                            return true;
                        }
                    }
                }
                false
            })
            .await
            .unwrap();
        if terminal {
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for the turn to end"
        );
        match tokio::time::timeout(remaining.min(Duration::from_millis(500)), h.events.recv()).await
        {
            Ok(Some(CoreEvent::ApprovalRequested(req))) => {
                let allow = match &req.choices {
                    ApprovalChoices::ProviderOptions { options } => options
                        .iter()
                        .find(|o| o.kind.as_deref() == Some("allow_once"))
                        .expect("an allow-once option is offered")
                        .id
                        .to_string(),
                    other => panic!("unexpected choices: {other:?}"),
                };
                h.core.resolve_approval(&req.cc_request_id, &allow).unwrap();
                allowed += 1;
                assert!(allowed <= 8, "too many asks; not converging");
            }
            Ok(Some(event)) => h.seen.push(event),
            Ok(None) => panic!("event stream closed"),
            Err(_) => {}
        }
    }
    h.core.shutdown().await;
    println!("allowed asks: {allowed}");
    assert!(
        dir.join("probe.txt").exists(),
        "allow must let the write run"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("probe.txt"))
            .unwrap_or_default()
            .trim(),
        "hi"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
