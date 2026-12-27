//! Persistent project knowledge (STRM-674): one agent writes a
//! note and another finds and uses it after a context refresh
//! without the human repeating it; edits and deletes are plain
//! peer file operations with no overwrite gate.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use chaos_core::knowledge::INDEX_PREVIEW_CHARS;
use chaos_core::lifecycle::LifecycleScope;
use chaos_core::mcp::Scope;
use chaos_core::types::MemberId;
use common::*;
use serde_json::json;

fn temp_root(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("cc-strm674-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    // Index publication needs a verifiable git repo (safe-or-skip).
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

async fn wait_prompt_containing(h: &Harness, handle: &str, needle: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(p) = h.prompts(handle).into_iter().find(|p| p.contains(needle)) {
            return p;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for a prompt containing {needle:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_agent_writes_and_another_finds_and_uses_it_after_a_refresh() {
    let mut h = Harness::new().await;
    let root = temp_root("finds");
    give_project_a_folder(&h, &root).await;
    let writer = h.agent("writer", script(json!({"turns": []}))).await;
    let reader = h.agent("reader", script(json!({"turns": []}))).await;
    let writer_scope = scope(&h, writer.id);
    let reader_scope = scope(&h, reader.id);

    // Agent A writes the note.
    let written = h
        .tool_approved(
            writer_scope,
            "chat_knowledge",
            json!({"op": "write", "topic": "deploy-freeze",
                   "body": "# Deploy freeze\nNo deploys on Fridays."}),
        )
        .await
        .unwrap();
    assert_eq!(written["ok"], json!(true));
    assert_eq!(written["created"], json!(true));
    assert_eq!(written["topic"], json!("deploy-freeze"));
    assert_eq!(written["index_written"], json!(true));
    assert_eq!(written["title"], json!("Deploy freeze"));
    assert!(written["index"].as_str().unwrap().contains("deploy-freeze"));
    assert!(written["version"].is_null(), "no version gate: {written}");

    // Agent B, who was never told the note's contents, finds it in
    // chat_context — the call an agent makes first after a refresh.
    let ctx = h
        .core
        .tool(reader_scope, "chat_context", json!({}))
        .await
        .unwrap();
    assert_eq!(ctx["knowledge"]["dir"], json!(".chaos/knowledge"));
    let notes = ctx["knowledge"]["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["topic"], json!("deploy-freeze"));
    assert_eq!(notes[0]["title"], json!("Deploy freeze"));
    assert!(
        ctx["knowledge"]["index"]
            .as_str()
            .unwrap()
            .contains("deploy-freeze")
    );

    // B reads and uses it.
    let read = h
        .core
        .tool(
            reader_scope,
            "chat_knowledge",
            json!({"topic": "deploy-freeze"}),
        )
        .await
        .unwrap();
    assert!(
        read["body"]
            .as_str()
            .unwrap()
            .contains("No deploys on Fridays"),
        "{read}"
    );

    // B updates it with a plain rewrite — no version, no gate.
    let updated = h
        .tool_approved(
            reader_scope,
            "chat_knowledge",
            json!({"op": "write", "topic": "deploy-freeze",
                   "body": "# Deploy freeze\nNo deploys on Fridays or Mondays."}),
        )
        .await
        .unwrap();
    assert_eq!(updated["created"], json!(false));

    // A rewrites it again just as plainly: in one live core the
    // serialised tool calls mean the last write is the note. (Across
    // clones, git history/merges carry the peer record.)
    let rewritten = h
        .tool_approved(
            writer_scope,
            "chat_knowledge",
            json!({"op": "write", "topic": "deploy-freeze",
                   "body": "# Deploy freeze\nDeploys whenever."}),
        )
        .await
        .unwrap();
    assert_eq!(rewritten["created"], json!(false));

    let final_read = h
        .core
        .tool(
            writer_scope,
            "chat_knowledge",
            json!({"topic": "deploy-freeze"}),
        )
        .await
        .unwrap();
    assert!(
        final_read["body"]
            .as_str()
            .unwrap()
            .contains("Deploys whenever"),
        "{final_read}"
    );

    // And it is really filed in the project folder.
    let dir = root.join(".chaos/knowledge");
    let on_disk = std::fs::read_to_string(dir.join("deploy-freeze.md")).unwrap();
    assert!(on_disk.contains("Deploys whenever"), "{on_disk}");
    let index = std::fs::read_to_string(dir.join("INDEX.md")).unwrap();
    assert!(index.contains("deploy-freeze"), "{index}");

    // Delete is a plain peer operation too.
    let deleted = h
        .tool_approved(
            reader_scope,
            "chat_knowledge",
            json!({"op": "delete", "topic": "deploy-freeze"}),
        )
        .await
        .unwrap();
    assert_eq!(deleted["deleted"], json!(true));
    assert_eq!(deleted["index_written"], json!(true));
    assert_eq!(deleted["topic"], json!("deploy-freeze"));
    assert!(!dir.join("deploy-freeze.md").exists());
    let index = std::fs::read_to_string(dir.join("INDEX.md")).unwrap();
    assert!(!index.contains("deploy-freeze"), "{index}");
    let gone = h
        .core
        .tool(
            reader_scope,
            "chat_knowledge",
            json!({"topic": "deploy-freeze"}),
        )
        .await
        .unwrap_err();
    assert!(gone.contains("not_found"), "{gone}");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn knowledge_needs_a_project_folder_and_reports_its_absence() {
    // The shared harness project has no folder on this machine.
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let ctx = h
        .core
        .tool(scope(&h, bot.id), "chat_context", json!({}))
        .await
        .unwrap();
    assert!(ctx["knowledge"].is_null(), "{ctx}");
    let err = h
        .core
        .tool(scope(&h, bot.id), "chat_knowledge", json!({}))
        .await
        .unwrap_err();
    assert!(err.contains("no folder"), "{err}");

    // With a folder but no notes yet: an empty base, honestly said.
    let mut h2 = Harness::new().await;
    let root = temp_root("empty");
    give_project_a_folder(&h2, &root).await;
    let bot2 = h2.agent("bot", script(json!({"turns": []}))).await;
    let listed = h2
        .core
        .tool(scope(&h2, bot2.id), "chat_knowledge", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["notes"], json!([]));
    assert!(
        listed["index"].as_str().unwrap().contains("No notes yet"),
        "{listed}"
    );
    let err = h2
        .core
        .tool(
            scope(&h2, bot2.id),
            "chat_knowledge",
            json!({"topic": "missing"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("not_found"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_topics_bodies_and_ops_write_nothing() {
    let mut h = Harness::new().await;
    let root = temp_root("bad");
    give_project_a_folder(&h, &root).await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let bot_scope = scope(&h, bot.id);

    let err = h
        .tool_approved(
            bot_scope,
            "chat_knowledge",
            json!({"op": "write", "topic": "../escape", "body": "x"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("invalid topic"), "{err}");
    let err = h
        .tool_approved(
            bot_scope,
            "chat_knowledge",
            json!({"op": "write", "topic": "index", "body": "x"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("INDEX.md is generated"), "{err}");
    let err = h
        .tool_approved(
            bot_scope,
            "chat_knowledge",
            json!({"op": "write", "topic": "fine-topic", "body": "  "}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("body is required"), "{err}");
    let err = h
        .tool_approved(
            bot_scope,
            "chat_knowledge",
            json!({"op": "remove", "topic": "fine-topic"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("op must be"), "{err}");
    let err = h
        .tool_approved(
            bot_scope,
            "chat_knowledge",
            json!({"op": "delete", "topic": "fine-topic"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("not_found"), "{err}");

    let listed = h
        .core
        .tool(bot_scope, "chat_knowledge", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["notes"], json!([]), "nothing was written: {listed}");
    assert!(!root.join("escape.md").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_limits_the_index_preview_but_keeps_every_note() {
    let mut h = Harness::new().await;
    let root = temp_root("index-preview");
    give_project_a_folder(&h, &root).await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let dir = root.join(".chaos/knowledge");
    std::fs::create_dir_all(&dir).unwrap();
    let title = "界".repeat(300);
    for number in 0..20 {
        std::fs::write(
            dir.join(format!("note-{number:02}.md")),
            format!("# {title}\n"),
        )
        .unwrap();
    }
    // A hand-edited index cannot hide notes added directly by peers.
    std::fs::write(dir.join("INDEX.md"), "# Stale index\n").unwrap();

    let scope = scope(&h, bot.id);
    let context = h.core.tool(scope, "chat_context", json!({})).await.unwrap();
    let listing = h
        .core
        .tool(scope, "chat_knowledge", json!({}))
        .await
        .unwrap();
    let preview = context["knowledge"]["index"].as_str().unwrap();
    let full = listing["index"].as_str().unwrap();
    let prefix = preview.strip_suffix('…').expect("truncation marker");
    assert_eq!(prefix.chars().count(), INDEX_PREVIEW_CHARS);
    assert!(full.starts_with(prefix));
    assert!(!preview.contains("`note-19.md`"));
    assert!(full.contains("`note-19.md`"));
    assert!(!full.contains("Stale index"));
    let notes = listing["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 20);
    assert_eq!(notes[19], json!({"topic": "note-19", "title": title}));
    assert_eq!(context["knowledge"]["notes"], listing["notes"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn knowledge_requires_channel_membership_for_every_operation() {
    let mut h = Harness::new().await;
    let root = temp_root("non-member");
    give_project_a_folder(&h, &root).await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let member_scope = scope(&h, bot.id);
    let outsider_scope = scope(&h, MemberId(-1));
    let original = "# Existing note\nOriginal text\n";
    h.tool_approved(
        member_scope,
        "chat_knowledge",
        json!({"op": "write", "topic": "guide", "body": original}),
    )
    .await
    .unwrap();

    for args in [
        json!({}),
        json!({"topic": "guide"}),
        json!({"op": "write", "topic": "guide", "body": "Changed"}),
        json!({"op": "delete", "topic": "guide"}),
    ] {
        let error = h
            .core
            .tool(outsider_scope, "chat_knowledge", args.clone())
            .await
            .unwrap_err();
        assert_eq!(error, "not_found: no such channel", "{args}");
    }
    let note = h
        .core
        .tool(member_scope, "chat_knowledge", json!({"topic": "guide"}))
        .await
        .unwrap();
    assert_eq!(note["body"], json!(original));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_session_and_context_refresh_name_the_notes() {
    let mut h = Harness::new().await;
    let root = temp_root("refresh");
    give_project_a_folder(&h, &root).await;
    // A note filed before this session: the refreshed agent must be
    // told it exists without anyone repeating its contents.
    let dir = root.join(".chaos/knowledge");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("strm-612-permissions.md"),
        "# STRM-612 permission mediation\nThe broker persists outcomes before publishing.\n",
    )
    .unwrap();

    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": [{"gate": "never"}]},
                {"steps": [{"text": "Checked."}]}
            ]})),
        )
        .await;
    h.say("@bot based on our notes, what holds?").await;
    let first = h.wait_prompts("bot", 1).await.remove(0);
    assert!(first.contains("Project knowledge"), "prompt: {first}");
    assert!(first.contains("chat_knowledge"), "prompt: {first}");
    // Peer-supplied topic names must not be injected into guidance.
    assert!(
        !first.contains("strm-612-permissions"),
        "topic name should not leak into prompt: {first}"
    );

    // The literal context-refresh instruction carries the same generic hint.
    h.core
        .stop_and_check_chat(bot.id, LifecycleScope::Global)
        .await
        .unwrap();
    let refresh = wait_prompt_containing(&h, "bot", "runtime instruction").await;
    assert!(refresh.contains("Project knowledge"), "prompt: {refresh}");
    assert!(refresh.contains("chat_knowledge"), "prompt: {refresh}");
    assert!(
        !refresh.contains("strm-612-permissions"),
        "topic name should not leak into refresh prompt: {refresh}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
