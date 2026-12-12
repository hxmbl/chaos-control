//! Agent-chosen worktrees (STRM-692): an MCP tool creates (once) the
//! agent's own git worktree for the project so parallel agents never
//! touch each other's files; claims placed while one is chosen record
//! where the work happens; removal refuses while dirty and keeps the
//! branch.

mod common;

use std::sync::Arc;

use chaos_core::{
    acp::{AcpAdapter, FnTransport},
    engine::PostError,
    fake::{self, FakeAgent},
    host::{AgentSpec, Core, HostConfig, ManualClock},
    lifecycle::LifecycleState,
    mcp::Scope,
};
use common::*;
use serde_json::json;

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_create_reuse_claim_snapshot_and_clean_removal() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("cc-strm692-root-{nanos}"));
    let data = std::env::temp_dir().join(format!("cc-strm692-data-{nanos}"));
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    git(&root, &["config", "user.name", "Test"]);
    std::fs::write(root.join("README.md"), "hello\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "init"]);

    let config = HostConfig {
        db: Some(data.clone()),
        ..HostConfig::default()
    };
    let (core, _events) = Core::start(config, ManualClock::new(T0)).await.unwrap();
    core.ensure_project(project_id(), "Test", Some(root.to_str().unwrap()))
        .await
        .unwrap();
    let main = main_channel(&core).await.id;
    let hx = core.human("hx", "Hx", main).await.unwrap();

    let fresh = FakeAgent::new(script(json!({"turns": []})));
    let f = fresh.clone();
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "bot".into(),
                name: "Bot".into(),
                adapter: Arc::new(AcpAdapter::new(Arc::new(FnTransport(
                    "fake:bot".into(),
                    move || fake::in_process(f.clone()),
                )))),
                cwd: Some(std::env::temp_dir()),
                ping_answers: None,
            },
            main,
        )
        .await
        .unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();

    // First get creates the worktree; the second reuses it.
    let expected_path = root
        .join(".chaos")
        .join("worktrees")
        .join(format!("bot-{}", main.0));
    let expected_branch = format!("chaos/bot-{}", main.0);
    let created = core.worktree(bot.id, main, false, false).await.unwrap();
    assert!(created.created);
    assert!(!created.removed);
    assert_eq!(
        created.path.as_deref(),
        Some(expected_path.to_str().unwrap())
    );
    assert_eq!(created.branch.as_deref(), Some(expected_branch.as_str()));
    assert!(expected_path.join("README.md").exists());
    let reused = core.worktree(bot.id, main, false, false).await.unwrap();
    assert!(!reused.created);
    assert_eq!(reused.path, created.path);

    // The MCP tool reports the same worktree, and context carries it.
    let scope = Scope {
        agent: bot.id,
        channel: main,
        epoch: 0,
    };
    let via_tool = core.tool(scope, "chat_worktree", json!({})).await.unwrap();
    assert_eq!(via_tool["created"], json!(false));
    assert_eq!(
        via_tool["worktree"],
        json!({"path": expected_path.to_str().unwrap(), "branch": expected_branch})
    );
    let ctx = core.tool(scope, "chat_context", json!({})).await.unwrap();
    assert_eq!(
        ctx["worktree"]["path"],
        json!(expected_path.to_str().unwrap())
    );
    assert_eq!(ctx["worktree"]["branch"], json!(expected_branch));

    // A claim placed now snapshots where the work happens (STRM-692),
    // and the message view shows it.
    let task = core
        .post(hx.id, main, "task: do the thing in your worktree", None)
        .await
        .unwrap();
    let claim = core.claim(bot.id, task.id, true).await.unwrap();
    assert_eq!(
        claim.claim.as_ref().unwrap().worktree_path.as_deref(),
        Some(expected_path.to_str().unwrap())
    );
    let read = core
        .tool(scope, "chat_read", json!({"around": task.id.0}))
        .await
        .unwrap();
    let view = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == task.id.0)
        .unwrap();
    assert_eq!(
        view["claimed_by"]["worktree_path"],
        json!(expected_path.to_str().unwrap())
    );

    // Dirty removal is refused and keeps everything; clean removal
    // deletes the directory but keeps the branch and the open claim.
    std::fs::write(expected_path.join("scratch.txt"), "mine\n").unwrap();
    let err = core.worktree(bot.id, main, true, false).await.unwrap_err();
    assert!(
        matches!(err, PostError::Worktree(_)),
        "dirty removal should be a worktree error, got {err:?}"
    );
    assert!(err.to_string().contains("uncommitted"), "error was: {err}");
    assert!(expected_path.exists());
    std::fs::remove_file(expected_path.join("scratch.txt")).unwrap();

    let removed = core.worktree(bot.id, main, true, false).await.unwrap();
    assert!(removed.removed);
    assert!(!expected_path.exists());
    assert_eq!(core.open_claims(main).await.unwrap().len(), 1);

    // Getting it again recreates on the kept branch.
    let recreated = core.worktree(bot.id, main, false, false).await.unwrap();
    assert!(recreated.created);
    assert_eq!(recreated.branch.as_deref(), Some(expected_branch.as_str()));

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_without_a_project_folder_is_an_error() {
    // The shared harness project has no root_path (no folder on this
    // machine), so there is nowhere to put a worktree.
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    let err = h
        .core
        .worktree(bot.id, h.main, false, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no folder"), "error was: {err}");
}
