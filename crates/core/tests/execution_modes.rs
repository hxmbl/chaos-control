//! STRM-920 slice 1 + STRM-1010: execution modes wired into the ACP adapter
//! through the approval broker. Modes only loosen the baseline for operations
//! the STRM-922/744 hard edges already consider safe — a hard edge always asks
//! in every mode, rules win in every mode, and unknown kinds fail closed.
//! Tests pin the verified `(ACP v1, codex)` harness key through the same host
//! config startup uses.

mod common;

use std::time::Duration;

use chaos_core::{
    engine::CoreEvent,
    execution_mode::{ExecutionMode, ModeScope},
    types::MemberId,
};
use common::*;
use serde_json::{Value, json};

/// The harness with the `(ACP v1, codex)` pair pinned as mode-verified.
async fn harness_with_modes() -> Harness {
    Harness::new_with_config(chaos_core::host::HostConfig {
        mode_verified_providers: vec!["acp_v1:codex".to_string()],
        ..Default::default()
    })
    .await
}

fn perm(title: &str, kind: &str, raw_input: Value, locations: Option<Vec<&str>>) -> Value {
    json!({
        "permission_kind": {
            "title": title,
            "kind": kind,
            "name": "Tool",
            "raw_input": raw_input,
            "locations": locations,
        }
    })
}

fn chat_scope(h: &Harness) -> String {
    h.main.0.to_string()
}

async fn wait_outcomes(h: &Harness, handle: &str, n: usize) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let outcomes = h
            .fake(handle)
            .observed
            .lock()
            .unwrap()
            .permission_outcomes
            .clone();
        if outcomes.len() >= n || tokio::time::Instant::now() > deadline {
            return outcomes;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn approval_request(event: &CoreEvent) -> Option<&chaos_core::approval::ApprovalRequest> {
    match event {
        CoreEvent::ApprovalRequested(request) => Some(request),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_all_asks_for_edit_requests() {
    let mut h = harness_with_modes().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                perm("Edit file", "edit", json!({}), Some(vec!["src/main.rs"])),
                {"text": "Done."}
            ]}]})),
        )
        .await;

    h.say("@bot edit the file").await;
    let asked = h
        .wait_for(
            "edit asks in ask-all",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request = approval_request(&asked).unwrap().clone();
    assert!(request.grantable, "a safe edit is grantable");
    // No mode override: ask-all surfaces the card, nothing auto-answered.
    let outcomes = wait_outcomes(&h, "bot", 1).await;
    assert!(
        outcomes.is_empty(),
        "no reply before a decision: {outcomes:?}"
    );
    h.core
        .resolve_approval(&request.cc_request_id, "deny")
        .unwrap();
    let outcomes = wait_outcomes(&h, "bot", 1).await;
    assert_eq!(outcomes.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn yolo_auto_allows_safe_edits_but_protected_paths_still_ask() {
    let mut h = harness_with_modes().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    perm("Edit file", "edit", json!({}), Some(vec!["src/main.rs"])),
                    {"text": "Done."}
                ]},
                {"steps": [
                    perm(
                        "Edit hook",
                        "edit",
                        json!({}),
                        Some(vec![".git/hooks/pre-commit"]),
                    ),
                    {"text": "Done again."}
                ]}
            ]})),
        )
        .await;

    h.core
        .set_execution_mode(
            ModeScope::Chat,
            &chat_scope(&h),
            Some(ExecutionMode::Yolo),
            "hx",
        )
        .await
        .unwrap();

    // Safe edit: auto-allowed, no card.
    h.say("@bot edit the file").await;
    let outcomes = wait_outcomes(&h, "bot", 1).await;
    assert_eq!(
        outcomes.len(),
        1,
        "yolo answered the safe edit: {outcomes:?}"
    );
    assert!(
        outcomes[0].to_string().contains("allow"),
        "the harness got its one-time allow: {}",
        outcomes[0]
    );
    h.drain();
    assert!(
        !h.seen.iter().any(|e| approval_request(e).is_some()),
        "yolo must not prompt for a safe edit: {:#?}",
        h.seen
    );

    // Protected path: still asks in yolo (922 hard edge).
    h.say("@bot edit the hook").await;
    h.wait_for(
        "protected path asks in yolo",
        |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn yolo_asks_commands_without_exposed_paths() {
    let mut h = harness_with_modes().await;
    let _bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                perm("Run tests", "execute", json!({"command": "cargo test"}), None),
                {"text": "Done."}
            ]}]})),
        )
        .await;

    h.core
        .set_execution_mode(
            ModeScope::Chat,
            &chat_scope(&h),
            Some(ExecutionMode::Yolo),
            "hx",
        )
        .await
        .unwrap();

    // A command with no exposed target path cannot be proven safe under 922:
    // it asks in every mode, yolo included.
    h.say("@bot run the tests").await;
    h.wait_for("command without exposed paths asks in yolo", |e| {
        matches!(e, CoreEvent::ApprovalRequested(_))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn yolo_asks_commands_even_with_exposed_safe_paths() {
    let mut h = harness_with_modes().await;
    let _bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                perm(
                    "Build",
                    "execute",
                    json!({"command": "rm .git/hooks/pre-commit"}),
                    Some(vec!["src/main.rs"]),
                ),
                {"text": "Done."}
            ]}]})),
        )
        .await;

    h.core
        .set_execution_mode(
            ModeScope::Chat,
            &chat_scope(&h),
            Some(ExecutionMode::Yolo),
            "hx",
        )
        .await
        .unwrap();

    // A command's reported location cannot describe the command's side
    // effects (`rm .git/hooks/pre-commit` is not a write to src/main.rs), so
    // commands ask in every mode until complete target exposure is verified.
    h.say("@bot build").await;
    h.wait_for("commands ask in yolo even with an exposed location", |e| {
        matches!(e, CoreEvent::ApprovalRequested(_))
    })
    .await;
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert!(
        outcomes.is_empty(),
        "no auto-allow for a command: {outcomes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accept_edits_allows_edits_and_asks_commands() {
    let mut h = harness_with_modes().await;
    let _bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    perm("Edit file", "edit", json!({}), Some(vec!["src/main.rs"])),
                    {"text": "Done."}
                ]},
                {"steps": [
                    perm(
                        "Build",
                        "execute",
                        json!({"command": "cargo build"}),
                        Some(vec!["src/main.rs"]),
                    ),
                    {"text": "Done again."}
                ]}
            ]})),
        )
        .await;

    h.core
        .set_execution_mode(
            ModeScope::Chat,
            &chat_scope(&h),
            Some(ExecutionMode::AcceptEdits),
            "hx",
        )
        .await
        .unwrap();

    // Edits are allowed in accept-edits.
    h.say("@bot edit the file").await;
    let outcomes = wait_outcomes(&h, "bot", 1).await;
    assert_eq!(outcomes.len(), 1, "accept-edits allowed the edit");
    assert!(
        outcomes[0].to_string().contains("allow"),
        "the harness got its one-time allow: {}",
        outcomes[0]
    );
    h.drain();
    assert!(!h.seen.iter().any(|e| approval_request(e).is_some()));

    // Commands ask: the accept-edits command queue is STRM-926, out of slice.
    h.say("@bot build").await;
    h.wait_for("commands ask in accept-edits this slice", |e| {
        matches!(e, CoreEvent::ApprovalRequested(_))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mode_changes_are_audited_and_apply_to_new_requests_only() {
    let mut h = harness_with_modes().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    perm("Edit file", "edit", json!({}), Some(vec!["src/main.rs"])),
                    {"text": "Done."}
                ]},
                {"steps": [
                    perm("Edit file", "edit", json!({}), Some(vec!["src/main.rs"])),
                    {"text": "Done again."}
                ]}
            ]})),
        )
        .await;

    // First request under ask-all: the card is shown.
    h.say("@bot edit the file").await;
    let asked = h
        .wait_for(
            "edit asks before the mode change",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request = approval_request(&asked).unwrap().clone();

    // The human switches the chat to yolo: the queued request is NOT approved
    // retroactively; it stays pending until decided.
    h.core
        .set_execution_mode(
            ModeScope::Chat,
            &chat_scope(&h),
            Some(ExecutionMode::Yolo),
            "hx",
        )
        .await
        .unwrap();
    h.core
        .resolve_approval(&request.cc_request_id, "deny")
        .unwrap();
    let outcomes = wait_outcomes(&h, "bot", 1).await;
    assert_eq!(outcomes.len(), 1);
    assert!(
        outcomes[0].to_string().contains("deny"),
        "the queued request kept its own decision: {}",
        outcomes[0]
    );

    // The next request runs under yolo and is auto-allowed.
    h.say("@bot edit the file again").await;
    let outcomes = wait_outcomes(&h, "bot", 2).await;
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes[1].to_string().contains("allow"));

    // Every change is audited: who, when, scope, old and new.
    let changes = h.core.mode_changes().await.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].scope, ModeScope::Chat);
    assert_eq!(changes[0].scope_id, chat_scope(&h));
    assert_eq!(changes[0].old_mode, None);
    assert_eq!(changes[0].new_mode, Some(ExecutionMode::Yolo));
    assert_eq!(changes[0].actor, "hx");

    // Resolution: the chat override wins over the ask-all default.
    let mode = h.core.execution_mode(bot.id, h.main).await.unwrap();
    assert_eq!(mode, ExecutionMode::Yolo);

    // Bad scope ids are refused and audited as nothing.
    let err = h
        .core
        .set_execution_mode(
            ModeScope::Chat,
            "not-a-channel",
            Some(ExecutionMode::Yolo),
            "hx",
        )
        .await;
    assert!(err.is_err());
    assert_eq!(h.core.mode_changes().await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deny_rules_still_win_in_yolo() {
    let mut h = harness_with_modes().await;
    let _bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                perm(
                    "Run tests",
                    "execute",
                    json!({"command": "cargo test"}),
                    Some(vec!["src/main.rs"]),
                ),
                {"text": "Done."}
            ]}]})),
        )
        .await;

    // A stored deny rule applies in every mode, yolo included.
    h.core
        .apply_approval_rule_input("deny cargo test")
        .await
        .unwrap();
    h.core
        .set_execution_mode(
            ModeScope::Chat,
            &chat_scope(&h),
            Some(ExecutionMode::Yolo),
            "hx",
        )
        .await
        .unwrap();

    h.say("@bot run the tests").await;
    let outcomes = wait_outcomes(&h, "bot", 1).await;
    assert_eq!(outcomes.len(), 1, "the deny rule answered: {outcomes:?}");
    assert!(
        outcomes[0].to_string().contains("deny"),
        "the deny rule wins over yolo: {}",
        outcomes[0]
    );
    h.drain();
    assert!(
        !h.seen.iter().any(|e| approval_request(e).is_some()),
        "a deny rule auto-decides without a card: {:#?}",
        h.seen
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_rule_still_asks_in_yolo() {
    let mut h = harness_with_modes().await;
    let _bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                perm(
                    "Run tests",
                    "execute",
                    json!({"command": "cargo test"}),
                    Some(vec!["src/main.rs"]),
                ),
                {"text": "Done."}
            ]}]})),
        )
        .await;

    // An explicit ask rule governs the request in every mode, yolo included:
    // the mode fallback must not auto-allow over a decision the rules
    // reserved for a human.
    h.core
        .apply_approval_rule_input("ask cargo test")
        .await
        .unwrap();
    h.core
        .set_execution_mode(
            ModeScope::Chat,
            &chat_scope(&h),
            Some(ExecutionMode::Yolo),
            "hx",
        )
        .await
        .unwrap();

    h.say("@bot run the tests").await;
    h.wait_for("ask rule still asks in yolo", |e| {
        matches!(e, CoreEvent::ApprovalRequested(_))
    })
    .await;
    // The card is up; nothing was auto-answered.
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert!(
        outcomes.is_empty(),
        "no auto-allow over an ask rule: {outcomes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_scope_ids_are_canonicalized() {
    let h = harness_with_modes().await;
    // An uppercase, braced UUID names the same project and is stored and
    // audited in canonical form, so equivalent forms cannot diverge.
    let upper = format!("{{{}}}", PROJECT.to_uppercase());
    h.core
        .set_execution_mode(ModeScope::Project, &upper, Some(ExecutionMode::Yolo), "hx")
        .await
        .unwrap();

    let overrides = h.core.mode_overrides().await.unwrap();
    assert_eq!(overrides.len(), 1);
    assert_eq!(overrides[0].scope_id, PROJECT);
    let changes = h.core.mode_changes().await.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].scope_id, PROJECT);
}

#[allow(dead_code)]
fn _member_id_used(_: MemberId) {}
