//! First-party coordination tools with real side effects go through the
//! approval broker (STRM-923): pure chat, knowledge reads and knowledge
//! write/delete never prompt (the knowledge base is a peer-edited store);
//! worktree, review and claim completion wait for an explicit allow, fail
//! closed on reject/cancel/session close, and record the outcome.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use chaos_core::{
    approval::ApprovalOutcomeState,
    engine::CoreEvent,
    mcp::{self, Scope},
    types::MemberId,
};
use common::*;
use serde_json::json;

fn temp_root(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("cc-strm923-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let _ = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["init", "-q"])
        .status();
    root
}

async fn give_project_a_folder(h: &Harness, root: &Path) {
    h.core
        .ensure_project(project_id(), "Test", Some(root.to_str().unwrap()))
        .await
        .unwrap();
}

fn scope(h: &Harness, agent: MemberId) -> Scope {
    Scope {
        agent,
        channel: h.main,
        epoch: 0,
    }
}

fn approval_request(event: &CoreEvent) -> Option<&chaos_core::approval::ApprovalRequest> {
    match event {
        CoreEvent::ApprovalRequested(request) => Some(request),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pure_chat_and_knowledge_calls_never_ask_for_approval() {
    let mut h = Harness::new().await;
    let root = temp_root("pure");
    give_project_a_folder(&h, &root).await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let bot_scope = scope(&h, bot.id);
    let msg = h.say("hello").await;

    assert!(!mcp::requires_approval("chat_context", &json!({})));
    assert!(!mcp::requires_approval("chat_send", &json!({"body": "x"})));
    assert!(!mcp::requires_approval("chat_react", &json!({})));
    assert!(!mcp::requires_approval(
        "chat_knowledge",
        &json!({"topic": "guide"})
    ));
    assert!(!mcp::requires_approval(
        "chat_knowledge",
        &json!({"op": "read", "topic": "guide"})
    ));
    assert!(!mcp::requires_approval(
        "chat_claim",
        &json!({"message_id": msg.id.0})
    ));
    assert!(!mcp::requires_approval(
        "chat_knowledge",
        &json!({"op": "write", "topic": "x", "body": "y"})
    ));
    assert!(!mcp::requires_approval(
        "chat_knowledge",
        &json!({"op": "delete", "topic": "x"})
    ));
    assert!(mcp::requires_approval("chat_worktree", &json!({})));
    assert!(mcp::requires_approval(
        "chat_review",
        &json!({"message_id": 1, "outcome": "approve"})
    ));
    assert!(mcp::requires_approval(
        "chat_claim",
        &json!({"message_id": 1, "done": true})
    ));

    // Every ungated call runs without raising an approval request.
    h.core
        .tool(bot_scope, "chat_context", json!({}))
        .await
        .unwrap();
    h.core
        .tool(bot_scope, "chat_read", json!({}))
        .await
        .unwrap();
    h.core
        .tool(bot_scope, "chat_knowledge", json!({}))
        .await
        .unwrap();
    h.core
        .tool(
            bot_scope,
            "chat_knowledge",
            json!({"op": "write", "topic": "ungated", "body": "# Ungated\n"}),
        )
        .await
        .unwrap();
    h.core
        .tool(
            bot_scope,
            "chat_knowledge",
            json!({"op": "delete", "topic": "ungated"}),
        )
        .await
        .unwrap();
    h.core
        .tool(bot_scope, "chat_claim", json!({"message_id": msg.id.0}))
        .await
        .unwrap();
    h.core
        .tool(
            bot_scope,
            "chat_react",
            json!({"message_id": msg.id.0, "emoji": "👍"}),
        )
        .await
        .unwrap();
    h.drain();
    assert!(
        !h.seen.iter().any(|e| approval_request(e).is_some()),
        "ungated calls raised an approval: {:#?}",
        h.seen
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn knowledge_write_and_delete_run_without_approval() {
    let mut h = Harness::new().await;
    let root = temp_root("knowledge-ungated");
    give_project_a_folder(&h, &root).await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let bot_scope = scope(&h, bot.id);
    let note = root.join(".chaos/knowledge/ungated.md");

    // Write lands immediately: no broker event and no approval round trip.
    let written = h
        .core
        .tool(
            bot_scope,
            "chat_knowledge",
            json!({"op": "write", "topic": "ungated", "body": "# Note\nbody\n"}),
        )
        .await
        .unwrap();
    assert_eq!(written["ok"], json!(true));
    assert!(note.exists(), "ungated write must land on disk");

    // A rewrite and delete are equally direct peer operations.
    h.core
        .tool(
            bot_scope,
            "chat_knowledge",
            json!({"op": "write", "topic": "ungated", "body": "# Note\nv2\n"}),
        )
        .await
        .unwrap();
    h.core
        .tool(
            bot_scope,
            "chat_knowledge",
            json!({"op": "delete", "topic": "ungated"}),
        )
        .await
        .unwrap();
    assert!(!note.exists(), "ungated delete must remove the note");

    h.drain();
    assert!(
        !h.seen.iter().any(|e| approval_request(e).is_some()),
        "knowledge writes/deletes must not raise approval requests: {:#?}",
        h.seen
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_and_claim_completion_are_gated_but_plain_claim_is_not() {
    let mut h = Harness::new().await;
    let author = h.agent("author", script(json!({"turns": []}))).await;
    let reviewer = h.agent("reviewer", script(json!({"turns": []}))).await;
    let author_scope = scope(&h, author.id);
    let reviewer_scope = scope(&h, reviewer.id);
    let task = h.say("task: gated completion").await;
    h.quiesce().await;

    // Plain claim is coordination and stays ungated.
    let claimed = h
        .core
        .tool(author_scope, "chat_claim", json!({"message_id": task.id.0}))
        .await
        .unwrap();
    assert_eq!(claimed["claimed"], json!(true));
    h.drain();
    assert!(
        !h.seen.iter().any(|e| approval_request(e).is_some()),
        "plain claim must not ask for approval"
    );

    // Claim completion asks; rejecting leaves the claim open.
    let core = h.core.clone();
    let complete = tokio::spawn(async move {
        core.tool(
            author_scope,
            "chat_claim",
            json!({"message_id": task.id.0, "done": true}),
        )
        .await
    });
    let event = h
        .wait_for("claim completion approval", |e| {
            approval_request(e).is_some()
        })
        .await;
    let request = approval_request(&event).unwrap().clone();
    assert_eq!(request.operation.action.as_ref(), "chat_claim done");
    h.core
        .resolve_approval(&request.cc_request_id, "reject")
        .unwrap();
    let err = complete.await.unwrap().unwrap_err();
    assert!(err.contains("approval denied"), "error was: {err}");
    assert_eq!(h.core.open_claims(h.main).await.unwrap().len(), 1);
    assert_eq!(
        h.core
            .approval_outcome(&request.cc_request_id)
            .unwrap()
            .unwrap()
            .state,
        ApprovalOutcomeState::Denied
    );

    // Review asks; rejecting records no review.
    let core = h.core.clone();
    let review = tokio::spawn(async move {
        core.tool(
            reviewer_scope,
            "chat_review",
            json!({"message_id": task.id.0, "outcome": "approve", "note": "no"}),
        )
        .await
    });
    let event = h
        .wait_for("review approval", |e| approval_request(e).is_some())
        .await;
    let request = approval_request(&event).unwrap().clone();
    assert_eq!(request.operation.action.as_ref(), "chat_review");
    h.core
        .resolve_approval(&request.cc_request_id, "reject")
        .unwrap();
    let err = review.await.unwrap().unwrap_err();
    assert!(err.contains("approval denied"), "error was: {err}");
    let read = h
        .core
        .tool(author_scope, "chat_read", json!({"around": task.id.0}))
        .await
        .unwrap();
    let view = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == task.id.0)
        .unwrap();
    assert!(
        view.get("reviews").is_none(),
        "rejected review was recorded"
    );

    // Review asks; approving records it.
    let core = h.core.clone();
    let review = tokio::spawn(async move {
        core.tool(
            reviewer_scope,
            "chat_review",
            json!({"message_id": task.id.0, "outcome": "approve", "note": "ok"}),
        )
        .await
    });
    let event = h
        .wait_for("review approval 2", |e| approval_request(e).is_some())
        .await;
    let request = approval_request(&event).unwrap().clone();
    h.core
        .resolve_approval(&request.cc_request_id, "once")
        .unwrap();
    let reviewed = review.await.unwrap().unwrap();
    assert_eq!(reviewed["review"]["note"], json!("ok"));
    assert_eq!(
        h.core
            .approval_outcome(&request.cc_request_id)
            .unwrap()
            .unwrap()
            .state,
        ApprovalOutcomeState::Allowed
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_session_cancels_its_pending_tool_approval() {
    let mut h = Harness::new().await;
    let root = temp_root("retire");
    give_project_a_folder(&h, &root).await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"mcp": {"tool": "chat_worktree", "args": {}}}
            ]}]})),
        )
        .await;
    h.say("@bot write the note").await;
    let event = h
        .wait_for("session tool approval", |e| approval_request(e).is_some())
        .await;
    let request = approval_request(&event).unwrap().clone();
    assert_ne!(request.session_id.as_ref(), "agent:0:channel:0:epoch:0");

    // Closing the session (removing the member closes its slots) fails the
    // pending approval closed instead of leaving it answerable.
    h.core.remove_member(&project_id(), bot.id).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(outcome) = h.core.approval_outcome(&request.cc_request_id).unwrap() {
            assert_eq!(outcome.state, ApprovalOutcomeState::NotSent);
            assert_eq!(outcome.execution_effect, Some(json!({"executed": false})));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the cancelled tool approval outcome"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        h.core
            .resolve_approval(&request.cc_request_id, "once")
            .is_err(),
        "a retired session's approval must not remain pending"
    );
    assert!(
        !root.join(".chaos/worktrees").exists(),
        "a cancelled worktree approval must not create a checkout"
    );
    let _ = std::fs::remove_dir_all(&root);
}
