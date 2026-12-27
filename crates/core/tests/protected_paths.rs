//! Built-in protected paths for edits and reads (STRM-922), through the real
//! runtime and scripted ACP v1/v2 agents:
//! - secret reads go to approval instead of the read auto-allow;
//! - unknown target paths fail closed to approval;
//! - protected edits go to approval with the path-policy classification;
//! - the built-in list is visible and user entries are stored and live.

mod common;

use chaos_core::engine::CoreEvent;
use chaos_core::protected_paths::PathApprovalReason;
use chaos_core::types::*;
use common::*;
use serde_json::json;

fn v2(turns: serde_json::Value) -> chaos_core::fake::Script {
    script(json!({"protocol": 2, "turns": turns}))
}

fn settled(n: i64) -> impl Fn(&rusqlite::Connection) -> bool + Clone + Send + Sync + 'static {
    move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            == n
    }
}

async fn approval_request(h: &mut Harness, bot: MemberId) -> chaos_core::approval::ApprovalRequest {
    let event = h
        .wait_for(
            "approval asked",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot),
        )
        .await;
    match event {
        CoreEvent::ApprovalRequested(req) => *req,
        other => panic!("unexpected event: {other:?}"),
    }
}

fn path_policy(req: &chaos_core::approval::ApprovalRequest) -> &serde_json::Value {
    &req.context.as_ref().expect("approval context")["path_policy"]
}

fn reason_json(reason: PathApprovalReason) -> &'static str {
    match reason {
        PathApprovalReason::UnknownPath => "unknown_path",
        PathApprovalReason::SecretPath => "secret_path",
        PathApprovalReason::ProtectedPath => "protected_path",
        PathApprovalReason::UnclassifiedOperation => "unclassified_operation",
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_v1_secret_read_goes_to_approval() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission_kind": {
                    "title": "Read .env",
                    "kind": "read",
                    "name": "Read",
                    "raw_input": {"path": ".env"}
                }},
                {"text": "Read it."}
            ]}]})),
        )
        .await;
    let _ping = h.say("@bot read .env").await;
    let req = approval_request(&mut h, bot.id).await;
    let policy = path_policy(&req);
    assert_eq!(policy["decision"], json!("approval"));
    assert_eq!(
        policy["reason"],
        json!(reason_json(PathApprovalReason::SecretPath))
    );
    assert!(
        policy["matched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "**/.env"),
        "{policy}"
    );
    h.core.resolve_approval(&req.cc_request_id, "deny").unwrap();
    h.until("settled", settled(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_v2_secret_read_goes_to_approval() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission_kind": {
                    "title": "Read .env",
                    "kind": "read",
                    "name": "Read",
                    "raw_input": {"path": ".env"}
                }},
                {"text": "Read it."}
            ]}])),
        )
        .await;
    let _ping = h.say("@bot read .env").await;
    let req = approval_request(&mut h, bot.id).await;
    let policy = path_policy(&req);
    assert_eq!(policy["decision"], json!("approval"));
    assert_eq!(
        policy["reason"],
        json!(reason_json(PathApprovalReason::SecretPath))
    );
    h.core.resolve_approval(&req.cc_request_id, "deny").unwrap();
    h.until("settled", settled(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_v1_unknown_read_path_fails_closed_to_approval() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission_kind": {"title": "List files", "kind": "read", "name": "Read"}},
                {"text": "Listed."}
            ]}]})),
        )
        .await;
    let _ping = h.say("@bot list files").await;
    let req = approval_request(&mut h, bot.id).await;
    let policy = path_policy(&req);
    assert_eq!(policy["decision"], json!("approval"));
    assert_eq!(
        policy["reason"],
        json!(reason_json(PathApprovalReason::UnknownPath))
    );
    assert_eq!(policy["targets"], json!([]));
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert!(outcomes.is_empty(), "nothing auto-allowed: {outcomes:?}");
    h.core.resolve_approval(&req.cc_request_id, "deny").unwrap();
    h.until("settled", settled(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_v2_unknown_read_path_fails_closed_to_approval() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission_kind": {"title": "List files", "kind": "read", "name": "Read"}},
                {"text": "Listed."}
            ]}])),
        )
        .await;
    let _ping = h.say("@bot list files").await;
    let req = approval_request(&mut h, bot.id).await;
    assert_eq!(
        path_policy(&req)["reason"],
        json!(reason_json(PathApprovalReason::UnknownPath))
    );
    h.core.resolve_approval(&req.cc_request_id, "deny").unwrap();
    h.until("settled", settled(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_v1_locations_expose_a_secret_path() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission_kind": {
                    "title": "Read credentials",
                    "kind": "read",
                    "name": "Read",
                    "locations": ["credentials.json"]
                }},
                {"text": "Read it."}
            ]}]})),
        )
        .await;
    let _ping = h.say("@bot read credentials").await;
    let req = approval_request(&mut h, bot.id).await;
    assert_eq!(
        path_policy(&req)["reason"],
        json!(reason_json(PathApprovalReason::SecretPath))
    );
    h.core.resolve_approval(&req.cc_request_id, "deny").unwrap();
    h.until("settled", settled(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_v1_protected_edit_goes_to_approval_with_classification() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission_kind": {
                    "title": "Edit CI",
                    "kind": "edit",
                    "name": "Edit",
                    "raw_input": {"file_path": ".github/workflows/ci.yml"}
                }},
                {"text": "Edited."}
            ]}]})),
        )
        .await;
    let _ping = h.say("@bot edit CI").await;
    let req = approval_request(&mut h, bot.id).await;
    let policy = path_policy(&req);
    assert_eq!(policy["decision"], json!("approval"));
    assert_eq!(
        policy["reason"],
        json!(reason_json(PathApprovalReason::ProtectedPath))
    );
    assert!(
        policy["matched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "**/.github/workflows"),
        "{policy}"
    );
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert!(outcomes.is_empty(), "nothing auto-allowed: {outcomes:?}");
    h.core.resolve_approval(&req.cc_request_id, "deny").unwrap();
    h.until("settled", settled(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_v2_protected_edit_goes_to_approval_with_classification() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission_kind": {
                    "title": "Edit build script",
                    "kind": "edit",
                    "name": "Edit",
                    "raw_input": {"path": "Makefile"}
                }},
                {"text": "Edited."}
            ]}])),
        )
        .await;
    let _ping = h.say("@bot edit Makefile").await;
    let req = approval_request(&mut h, bot.id).await;
    let policy = path_policy(&req);
    assert_eq!(
        policy["reason"],
        json!(reason_json(PathApprovalReason::ProtectedPath))
    );
    h.core.resolve_approval(&req.cc_request_id, "deny").unwrap();
    h.until("settled", settled(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn visible_list_contains_defaults_and_user_additions_keep_them() {
    let h = Harness::new().await;
    h.core
        .ensure_project(project_id(), "Test", None)
        .await
        .unwrap();

    let initial = h.core.protected_paths(project_id()).await.unwrap();
    assert!(initial.builtin.iter().any(|e| e.pattern == "**/.git/hooks"));
    assert!(initial.builtin.iter().any(|e| e.pattern == "**/.env"));
    assert!(initial.builtin.iter().any(|e| e.pattern == "~/.ssh"));
    assert!(initial.custom.is_empty());

    let after_add = h
        .core
        .add_protected_path(project_id(), "deploy/")
        .await
        .unwrap();
    assert_eq!(after_add.custom, ["deploy/"]);
    assert!(after_add.builtin.iter().any(|e| e.pattern == "**/Makefile"));

    // Invalid entries are rejected whole with a useful message.
    let err = h
        .core
        .add_protected_path(project_id(), "bad\nentry")
        .await
        .unwrap_err();
    assert!(err.contains("invalid protected_paths"), "{err}");
    let unchanged = h.core.protected_paths(project_id()).await.unwrap();
    assert_eq!(unchanged.custom, ["deploy/"]);

    // Clearing the custom list never removes built-ins.
    let cleared = h
        .core
        .set_protected_paths(project_id(), None)
        .await
        .unwrap();
    assert!(cleared.custom.is_empty());
    assert!(cleared.builtin.iter().any(|e| e.pattern == "**/.env"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_entry_protects_reads_and_applies_to_an_open_session() {
    let mut h = Harness::new().await;
    h.core
        .ensure_project(project_id(), "Test", None)
        .await
        .unwrap();
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    {"permission_kind": {
                        "title": "Read deploy file",
                        "kind": "read",
                        "name": "Read",
                        "raw_input": {"path": "deploy/run.sh"}
                    }},
                    {"text": "Read."}
                ]},
                {"steps": [
                    {"permission_kind": {
                        "title": "Read deploy file again",
                        "kind": "read",
                        "name": "Read",
                        "raw_input": {"path": "deploy/run.sh"}
                    }},
                    {"text": "Read again."}
                ]}
            ]})),
        )
        .await;

    // Before the user adds it, a read of deploy/ is safe and auto-allowed.
    let _first = h.say("@bot read deploy/run.sh").await;
    h.until("first turn settled", settled(1)).await;
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["outcome"]["optionId"], json!("allow"));

    // Adding an entry reaches the already-open session on its next operation.
    h.core
        .add_protected_path(project_id(), "deploy/")
        .await
        .unwrap();
    let _second = h.say("@bot read deploy/run.sh again").await;
    let req = approval_request(&mut h, bot.id).await;
    let policy = path_policy(&req);
    assert_eq!(policy["decision"], json!("approval"));
    assert_eq!(
        policy["reason"],
        json!(reason_json(PathApprovalReason::SecretPath))
    );
    assert!(
        policy["matched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "deploy/"),
        "{policy}"
    );
    h.core.resolve_approval(&req.cc_request_id, "deny").unwrap();
    h.until("second turn settled", settled(2)).await;
}
