//! First-party chat tools run directly under their bearer-token + membership
//! scope: pure chat, knowledge reads/writes/deletes, plain claims, reviews and
//! claim completion never raise a broker card (the STRM-923 `chat_mcp` gate was
//! removed at Hx's request on 2026-12-31). The domain rules still apply — a
//! claim cannot complete without a passing cross-model review gate, and a
//! review cannot target your own claim. Worktree creation is covered in
//! `worktrees.rs`.

mod common;

use std::path::{Path, PathBuf};

use chaos_core::{engine::CoreEvent, mcp::Scope, types::MemberId};
use common::*;
use serde_json::json;

fn temp_root(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "cc-chat-tools-{name}-{}-{nanos}",
        std::process::id()
    ));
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
async fn pure_chat_knowledge_and_claims_run_without_approval_cards() {
    let mut h = Harness::new().await;
    let root = temp_root("pure");
    give_project_a_folder(&h, &root).await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let bot_scope = scope(&h, bot.id);
    let msg = h.say("hello").await;

    // Every first-party room tool executes without an approval round trip.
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
        "room tools must not raise approval requests: {:#?}",
        h.seen
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn knowledge_write_and_delete_run_without_approval() {
    let mut h = Harness::new().await;
    let root = temp_root("knowledge");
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
async fn review_and_claim_completion_run_without_broker_cards() {
    let mut h = Harness::new().await;
    let root = temp_root("review-claim");
    give_project_a_folder(&h, &root).await;
    let author = h.agent("author", script(json!({"turns": []}))).await;
    let reviewer = h.agent("reviewer", script(json!({"turns": []}))).await;
    let author_scope = scope(&h, author.id);
    let reviewer_scope = scope(&h, reviewer.id);
    let task = h.say("task: direct review and completion").await;
    h.quiesce().await;

    // Plain claim is direct.
    let claimed = h
        .core
        .tool(author_scope, "chat_claim", json!({"message_id": task.id.0}))
        .await
        .unwrap();
    assert_eq!(claimed["claimed"], json!(true));

    // Review records immediately — no approval card.
    let reviewed = h
        .core
        .tool(
            reviewer_scope,
            "chat_review",
            json!({"message_id": task.id.0, "outcome": "approve", "note": "ok"}),
        )
        .await
        .unwrap();
    assert_eq!(reviewed["review"]["note"], json!("ok"));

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
        view.get("reviews").is_some(),
        "direct review must be recorded"
    );

    // Claim completion is also a direct call (no broker card). In the harness
    // the fake agents carry no resolved distinct models, so the cross-model
    // gate does not pass and the claim stays open — the domain gate, not the
    // broker, is what blocks completion.
    let _ = h
        .core
        .tool(
            author_scope,
            "chat_claim",
            json!({"message_id": task.id.0, "done": true}),
        )
        .await;
    assert_eq!(
        h.core.open_claims(h.main).await.unwrap().len(),
        1,
        "claim must remain open without a counting cross-model approval"
    );

    h.drain();
    assert!(
        !h.seen.iter().any(|e| approval_request(e).is_some()),
        "review/claim completion must not raise approval requests: {:#?}",
        h.seen
    );
    let _ = std::fs::remove_dir_all(&root);
}
