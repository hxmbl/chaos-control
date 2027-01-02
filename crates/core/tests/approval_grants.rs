//! STRM-925 / STRM-1012: CC-owned approval grants, stored rules and the card
//! choices. A card grant answers the harness once and remembers the rule in
//! Chaos Control; protected paths and delegated work always ask and never
//! accept a grant; command patterns must match every shell segment.

mod common;

use std::time::Duration;

use chaos_core::{
    approval::{ApprovalRequest, GRANT_COMMAND_FAMILY_SESSION, card_choices, exact_step},
    approval_rules::{RuleAction, RuleScope},
    engine::CoreEvent,
};
use common::*;
use serde_json::{Value, json};

fn approval_request(event: &CoreEvent) -> Option<&ApprovalRequest> {
    match event {
        CoreEvent::ApprovalRequested(request) => Some(request),
        _ => None,
    }
}

fn permission_kind(title: &str, kind: &str, name: &str, raw_input: Value) -> Value {
    json!({
        "permission_kind": {
            "title": title,
            "kind": kind,
            "name": name,
            "raw_input": raw_input,
        }
    })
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn card_session_grant_answers_once_then_reuses_the_rule_without_prompting() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    permission_kind("Run tests", "execute", "Bash", json!({"command": "cargo test"})),
                    {"text": "Tests passed."}
                ]},
                {"steps": [
                    permission_kind("Run tests", "execute", "Bash", json!({"command": "cargo test"})),
                    {"text": "Tests passed again."}
                ]}
            ]})),
        )
        .await;

    h.say("@bot run the tests").await;
    let asked = h
        .wait_for(
            "approval asked",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request = approval_request(&asked).unwrap().clone();
    assert!(request.grantable, "execute command must be grantable");
    assert_eq!(
        exact_step(&request).as_deref(),
        Some("command: cargo test"),
        "the card shows the exact command"
    );
    let ids: Vec<String> = card_choices(&request)
        .into_iter()
        .map(|c| c.id.to_string())
        .collect();
    assert!(ids.contains(&"grant:once".to_string()), "{ids:?}");
    assert!(ids.contains(&"grant:session".to_string()), "{ids:?}");
    assert!(ids.contains(&"grant:always".to_string()), "{ids:?}");
    assert!(
        ids.contains(&"deny".to_string()),
        "provider reject kept: {ids:?}"
    );

    h.core
        .resolve_approval(&request.cc_request_id, "grant:session")
        .unwrap();
    let outcomes = wait_outcomes(&h, "bot", 1).await;
    assert_eq!(outcomes.len(), 1, "harness received a reply: {outcomes:?}");
    // CC owns the memory: the harness gets its one-time allow, never a
    // harness-native "always".
    let reply = outcomes[0].to_string();
    assert!(reply.contains("allow"), "one-time allow sent: {reply}");
    let rules = h.core.approval_rules().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].action, RuleAction::Allow);
    assert_eq!(rules[0].scope, RuleScope::Session);
    assert_eq!(rules[0].command_exact.as_deref(), Some("cargo test"));
    assert_eq!(rules[0].source, "card");

    // Second identical request in the same session: the rule answers it, no
    // card and no approval event.
    h.say("@bot run the tests again").await;
    let outcomes = wait_outcomes(&h, "bot", 2).await;
    assert_eq!(outcomes.len(), 2, "rule-driven reply sent: {outcomes:?}");
    h.drain();
    assert!(
        !h.seen
            .iter()
            .any(|e| approval_request(e).is_some_and(|r| r.agent == bot.id)),
        "session grant must not prompt again: {:#?}",
        h.seen
    );
    let hits = h.core.approval_rule_hits().await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].rule_id, rules[0].id);
    assert_eq!(hits[0].action, RuleAction::Allow);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn card_command_family_grant_remembers_prefix_and_allows_variant() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    permission_kind("Git status", "execute", "Bash", json!({"command": "git status --short"})),
                    {"text": "Status shown."}
                ]},
                {"steps": [
                    permission_kind("Git diff", "execute", "Bash", json!({"command": "git diff --stat"})),
                    {"text": "Diff shown."}
                ]}
            ]})),
        )
        .await;

    h.say("@bot show git status").await;
    let asked = h
        .wait_for(
            "approval asked",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request = approval_request(&asked).unwrap().clone();
    let ids: Vec<String> = card_choices(&request)
        .into_iter()
        .map(|c| c.id.to_string())
        .collect();
    assert!(
        ids.contains(&GRANT_COMMAND_FAMILY_SESSION.to_string()),
        "command family choice must be offered for a simple command: {ids:?}"
    );
    let family_label = card_choices(&request)
        .into_iter()
        .find_map(|choice| {
            (choice.id.as_ref() == GRANT_COMMAND_FAMILY_SESSION).then_some(choice.label)
        })
        .expect("family choice");
    assert!(family_label.contains("git *"), "{family_label}");

    h.core
        .resolve_approval(&request.cc_request_id, GRANT_COMMAND_FAMILY_SESSION)
        .unwrap();
    let outcomes = wait_outcomes(&h, "bot", 1).await;
    assert_eq!(outcomes.len(), 1, "harness received the one-time allow");

    let rules = h.core.approval_rules().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].action, RuleAction::Allow);
    assert_eq!(rules[0].scope, RuleScope::Session);
    assert_eq!(rules[0].command_exact, None);
    assert_eq!(rules[0].command_pattern.as_deref(), Some("git *"));
    assert_eq!(rules[0].source, "card");

    h.drain();
    h.say("@bot show the diff stat").await;
    let outcomes = wait_outcomes(&h, "bot", 2).await;
    assert_eq!(outcomes.len(), 2, "pattern rule sends a second allow");
    assert!(
        !h.seen
            .iter()
            .any(|e| approval_request(e).is_some_and(|r| r.agent == bot.id)),
        "same command family must not prompt again: {:#?}",
        h.seen
    );

    let hits = h.core.approval_rule_hits().await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].rule_id, rules[0].id);
    assert_eq!(hits[0].action, RuleAction::Allow);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_paths_always_ask_and_refuse_grant_tokens() {
    let mut h = Harness::new().await;
    let hook = json!({
        "path": ".git/hooks/pre-commit",
        "locations": [".git/hooks/pre-commit"],
    });
    let mut step1 = permission_kind("Edit hook", "edit", "Write", hook.clone());
    step1["permission_kind"]["locations"] = json!([".git/hooks/pre-commit"]);
    let mut step2 = permission_kind("Edit hook", "edit", "Write", hook);
    step2["permission_kind"]["locations"] = json!([".git/hooks/pre-commit"]);
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [step1, {"text": "Edited."}]},
                {"steps": [step2, {"text": "Edited again."}]}
            ]})),
        )
        .await;

    for turn in 1..=2 {
        h.say(&format!("@bot edit the hook {turn}")).await;
        let asked = h
            .wait_for(
                "protected path asks",
                |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
            )
            .await;
        let request = approval_request(&asked).unwrap().clone();
        assert!(
            !request.grantable,
            "protected path must never be grantable (turn {turn})"
        );
        let ids: Vec<String> = card_choices(&request)
            .into_iter()
            .map(|c| c.id.to_string())
            .collect();
        assert!(ids.iter().all(|id| !id.starts_with("grant:")), "{ids:?}");
        assert_eq!(
            h.core
                .resolve_approval(&request.cc_request_id, "grant:session")
                .unwrap_err(),
            "this request always asks: no session or lasting grant applies"
        );
        h.core
            .resolve_approval(&request.cc_request_id, "allow")
            .unwrap();
        let outcomes = wait_outcomes(&h, "bot", turn).await;
        assert_eq!(outcomes.len(), turn);
    }
    assert!(
        h.core.approval_rules().unwrap().is_empty(),
        "no rule was remembered from a protected path"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_pattern_rules_allow_ask_deny_and_revoke() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [
                    permission_kind("Run tests", "execute", "Bash", json!({"command": "cargo test --all"})),
                    {"text": "ok 1"}
                ]},
                {"steps": [
                    permission_kind("Run tests", "execute", "Bash", json!({"command": "cargo test && rm -rf /"})),
                    {"text": "ok 2"}
                ]},
                {"steps": [
                    permission_kind("Push", "execute", "Bash", json!({"command": "git push origin main"})),
                    {"text": "ok 3"}
                ]},
                {"steps": [
                    permission_kind("Run tests", "execute", "Bash", json!({"command": "cargo test > ~/.zshrc"})),
                    {"text": "ok 4"}
                ]},
                {"steps": [
                    permission_kind("Run tests", "execute", "Bash", json!({"command": "LD_PRELOAD=/tmp/evil.so cargo test --all"})),
                    {"text": "ok 5"}
                ]}
            ]})),
        )
        .await;

    let rules = h
        .core
        .apply_approval_rule_input("allow cargo test *")
        .await
        .unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].scope, RuleScope::Global);
    assert_eq!(rules[0].command_pattern.as_deref(), Some("cargo test *"));

    // Matching command auto-allows without a card.
    h.say("@bot run tests").await;
    let outcomes = wait_outcomes(&h, "bot", 1).await;
    assert_eq!(outcomes.len(), 1, "rule allowed it: {outcomes:?}");
    assert!(outcomes[0].to_string().contains("allow"), "{outcomes:?}");
    h.drain();
    assert!(
        !h.seen.iter().any(|e| approval_request(e).is_some()),
        "no card for a rule-allowed command: {:#?}",
        h.seen
    );

    // A chained command must have every segment match; the second segment
    // does not, so it still asks.
    h.say("@bot chain it").await;
    let asked = h
        .wait_for(
            "chained command asks",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request = approval_request(&asked).unwrap().clone();
    assert!(request.grantable);
    h.core
        .resolve_approval(&request.cc_request_id, "grant:once")
        .unwrap();
    let outcomes = wait_outcomes(&h, "bot", 2).await;
    assert_eq!(outcomes.len(), 2);

    // Deny beats ask beats allow; a deny rule auto-denies without a card.
    h.core
        .apply_approval_rule_input("deny git push *")
        .await
        .unwrap();
    h.say("@bot push").await;
    let outcomes = wait_outcomes(&h, "bot", 3).await;
    assert_eq!(outcomes.len(), 3, "deny rule answered: {outcomes:?}");
    assert!(outcomes[2].to_string().contains("deny"), "{outcomes:?}");
    h.drain();
    assert!(
        !h.seen.iter().any(|e| approval_request(e).is_some()),
        "deny rule needs no card: {:#?}",
        h.seen
    );

    // A redirect and an env prefix must not ride the `cargo test *` rule:
    // both still ask for a card.
    h.say("@bot redirect it").await;
    let asked = h
        .wait_for(
            "redirected command asks",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request = approval_request(&asked).unwrap().clone();
    assert!(request.grantable);
    assert!(
        format!("{request:?}").contains("cargo test > ~/.zshrc"),
        "expected the redirecting command in the card: {request:?}"
    );
    h.core
        .resolve_approval(&request.cc_request_id, "grant:once")
        .unwrap();
    let outcomes = wait_outcomes(&h, "bot", 4).await;
    assert_eq!(outcomes.len(), 4);
    h.drain();

    h.say("@bot env it").await;
    let asked = h
        .wait_for(
            "env-prefixed command asks",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request = approval_request(&asked).unwrap().clone();
    assert!(request.grantable);
    h.core
        .resolve_approval(&request.cc_request_id, "grant:once")
        .unwrap();
    let outcomes = wait_outcomes(&h, "bot", 5).await;
    assert_eq!(outcomes.len(), 5);

    // Revoking every rule returns the agent to always asking.
    for rule in h.core.approval_rules().unwrap() {
        h.core
            .apply_approval_rule_input(&format!("remove {}", rule.id))
            .await
            .unwrap();
    }
    assert!(h.core.approval_rules().unwrap().is_empty());
    assert!(h.core.apply_approval_rule_input("allow *").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn card_always_grant_is_agent_scoped_revocable_and_protected_still_asks() {
    let mut h = Harness::new().await;
    let edit = permission_kind("Edit file", "edit", "Write", json!({"path": "src/main.rs"}));
    let hook = permission_kind(
        "Edit hook",
        "edit",
        "Write",
        json!({"path": ".git/hooks/pre-commit"}),
    );
    let mut protected = hook.clone();
    protected["permission_kind"]["locations"] = json!([".git/hooks/pre-commit"]);
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [edit.clone(), {"text": "1"}]},
                {"steps": [protected, {"text": "2"}]},
                {"steps": [edit.clone(), {"text": "3"}]}
            ]})),
        )
        .await;
    let other = h
        .agent(
            "other",
            script(json!({"turns": [
                {"steps": [edit.clone(), {"text": "other"}]}
            ]})),
        )
        .await;

    h.say("@bot edit main").await;
    let asked = h
        .wait_for(
            "edit asks",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request = approval_request(&asked).unwrap().clone();
    assert!(request.grantable, "unprotected edit is grantable");
    h.core
        .resolve_approval(&request.cc_request_id, "grant:always")
        .unwrap();
    wait_outcomes(&h, "bot", 1).await;
    let rules = h.core.approval_rules().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].scope, RuleScope::Agent);
    assert_eq!(rules[0].agent, Some(bot.id));

    // Another agent does not inherit the grant (and a delegation ceiling
    // would likewise keep it from carrying, STRM-744).
    h.say("@other edit main").await;
    let asked = h
        .wait_for(
            "other agent asks",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == other.id),
        )
        .await;
    let other_request = approval_request(&asked).unwrap().clone();
    assert!(other_request.grantable);
    h.core
        .resolve_approval(&other_request.cc_request_id, "grant:once")
        .unwrap();
    wait_outcomes(&h, "other", 1).await;

    // The same agent's protected-path edit still asks, never auto-allowed.
    h.say("@bot edit the hook").await;
    let asked = h
        .wait_for(
            "protected edit asks",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let protected_request = approval_request(&asked).unwrap().clone();
    assert!(!protected_request.grantable);
    h.core
        .resolve_approval(&protected_request.cc_request_id, "grant:always")
        .unwrap_err();
    h.core
        .resolve_approval(&protected_request.cc_request_id, "allow")
        .unwrap();
    wait_outcomes(&h, "bot", 2).await;

    // Revoke, and the same agent's unprotected edit asks again.
    let id = rules[0].id.clone();
    assert!(h.core.remove_approval_rule(&id).await.unwrap());
    h.say("@bot edit main again").await;
    let asked = h
        .wait_for(
            "edit asks after revoke",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request = approval_request(&asked).unwrap().clone();
    h.core
        .resolve_approval(&request.cc_request_id, "grant:once")
        .unwrap();
    wait_outcomes(&h, "bot", 3).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn always_grant_on_one_file_does_not_auto_allow_another_file() {
    // STRM-1095: "Always allow" on one file edit must stay scoped to that
    // file. Before the fix the stored rule matched every grantable ACP
    // operation for the agent (action_kind = acp_permission, no target).
    let mut h = Harness::new().await;
    let edit_a = permission_kind(
        "Edit a",
        "edit",
        "Write",
        json!({"path": "src/grant_scope_a.rs"}),
    );
    let edit_b = permission_kind(
        "Edit b",
        "edit",
        "Write",
        json!({"path": "src/grant_scope_b.rs"}),
    );
    let edit_a_again = edit_a.clone();
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [edit_a, {"text": "a1"}]},
                {"steps": [edit_b, {"text": "b"}]},
                {"steps": [edit_a_again, {"text": "a2"}]}
            ]})),
        )
        .await;

    // Turn 1: edit A asks; Always stores a path-scoped rule.
    h.say("@bot edit file a").await;
    let asked = h
        .wait_for(
            "edit A asks",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request_a = approval_request(&asked).unwrap().clone();
    assert!(request_a.grantable, "unprotected file edit is grantable");
    h.core
        .resolve_approval(&request_a.cc_request_id, "grant:always")
        .unwrap();
    wait_outcomes(&h, "bot", 1).await;

    let rules = h.core.approval_rules().unwrap();
    assert_eq!(rules.len(), 1);
    let targets = rules[0]
        .path_targets
        .clone()
        .expect("file-op Always grant stores path targets");
    assert!(
        targets.iter().any(|t| t.ends_with("grant_scope_a.rs")),
        "rule must name the granted file, got {targets:?}"
    );
    assert_eq!(
        rules[0].operation_kind.as_deref(),
        Some("edit"),
        "the grant also remembers the file operation kind"
    );

    // Turn 2: a different file still raises a card.
    h.say("@bot edit file b").await;
    let asked_b = h
        .wait_for(
            "edit B asks",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    let request_b = approval_request(&asked_b).unwrap().clone();
    assert!(request_b.grantable);
    h.core
        .resolve_approval(&request_b.cc_request_id, "grant:once")
        .unwrap();
    wait_outcomes(&h, "bot", 2).await;

    // Turn 3: the granted file is answered by the stored rule with no card.
    h.say("@bot edit file a again").await;
    let outcomes = wait_outcomes(&h, "bot", 3).await;
    assert_eq!(outcomes.len(), 3, "every permission ask got a reply");
    let hits = h.core.approval_rule_hits().await.unwrap();
    let rule_id = rules[0].id.clone();
    assert_eq!(
        hits.iter().filter(|hit| hit.rule_id == rule_id).count(),
        1,
        "the repeat A edit was auto-allowed by the path-scoped rule, and B was not"
    );
}
