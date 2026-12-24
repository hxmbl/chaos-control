//! Agent-chosen worktrees (STRM-692): an MCP tool creates (once) the
//! agent's own git worktree for the project so parallel agents never
//! touch each other's files; claims placed while one is chosen record
//! where the work happens; removal refuses while dirty and keeps the
//! branch.

mod common;

use std::sync::Arc;
use std::time::Duration;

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

async fn worktree_fixture(
    name: &str,
) -> (
    Core,
    chaos_core::types::MemberId,
    chaos_core::types::ChannelId,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("cc-strm692-{name}-root-{nanos}"));
    let data = std::env::temp_dir().join(format!("cc-strm692-{name}-data-{nanos}"));
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    git(&root, &["config", "user.name", "Test"]);
    std::fs::write(root.join("README.md"), "hello\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "init"]);
    // Pin hooks to this fixture so a developer's global core.hooksPath
    // cannot suppress the gate hook the timing tests install.
    git(
        &root,
        &[
            "config",
            "core.hooksPath",
            root.join(".git/hooks").to_str().unwrap(),
        ],
    );

    let (core, _events) = Core::start(
        HostConfig {
            db: Some(data.clone()),
            ..HostConfig::default()
        },
        ManualClock::new(T0),
    )
    .await
    .unwrap();
    core.ensure_project(project_id(), "Test", Some(root.to_str().unwrap()))
        .await
        .unwrap();
    let channel = main_channel(&core).await.id;
    let human = core.human("bot", "Bot", channel).await.unwrap();
    (core, human.id, channel, root, data)
}

fn gate_worktree_git(root: &std::path::Path, started: &std::path::Path, release: &std::path::Path) {
    let hook = root.join(".git/hooks/post-checkout");
    let quote =
        |path: &std::path::Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nprintf started > {}\nwhile [ ! -f {} ]; do sleep 0.01; done\n",
            quote(started),
            quote(release)
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

struct ReleaseHook(std::path::PathBuf, bool);

impl ReleaseHook {
    fn new(path: &std::path::Path) -> Self {
        Self(path.to_path_buf(), false)
    }

    fn release(&mut self) {
        if !self.1 {
            let _ = std::fs::write(&self.0, "continue\n");
            self.1 = true;
        }
    }
}

impl Drop for ReleaseHook {
    fn drop(&mut self) {
        self.release();
    }
}

async fn wait_for_file(path: &std::path::Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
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
async fn reusing_a_recorded_worktree_verifies_its_branch() {
    let (core, member, channel, root, data) = worktree_fixture("verify-reuse").await;
    let wt = core.worktree(member, channel, false, false).await.unwrap();
    let path = std::path::PathBuf::from(wt.path.as_deref().unwrap());
    assert!(path.join("README.md").exists());

    // Switching the checkout to another branch leaves `.git` in place;
    // reuse must refuse instead of reporting the recorded branch.
    git(&path, &["switch", "-c", "other-work"]);
    let err = core
        .worktree(member, channel, false, false)
        .await
        .unwrap_err();
    assert!(matches!(err, PostError::Worktree(_)), "got {err:?}");
    assert!(
        err.to_string().contains("expected chaos/bot-"),
        "error was: {err}"
    );

    // Back on the expected branch the same checkout is reusable as-is.
    git(&path, &["switch", "-"]);
    let reused = core.worktree(member, channel, false, false).await.unwrap();
    assert!(!reused.created);
    assert_eq!(reused.path.as_deref(), Some(path.to_str().unwrap()));

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_checkout_is_not_recorded_on_a_new_claim() {
    let (core, member, channel, root, data) = worktree_fixture("missing-claim").await;
    let wt = core.worktree(member, channel, false, false).await.unwrap();
    let path = std::path::PathBuf::from(wt.path.as_deref().unwrap());
    // Deleted outside Core: the saved selection now points nowhere and
    // must not become the recorded location of new work.
    std::fs::remove_dir_all(&path).unwrap();
    let task = core.post(member, channel, "task", None).await.unwrap();
    let claim = core.claim(member, task.id, true).await.unwrap();
    assert_eq!(claim.claim.as_ref().unwrap().worktree_path.as_deref(), None);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_worktree_rejects_a_stale_session_epoch() {
    let (core, member, channel, root, data) = worktree_fixture("stale-epoch").await;
    let err = core
        .tool(
            Scope {
                agent: member,
                channel,
                epoch: 999,
            },
            "chat_worktree",
            json!({}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("session closed"), "error was: {err}");
    assert!(
        !root.join(".chaos").join("worktrees").exists(),
        "a stale session must not start git"
    );

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worktree_for_a_superseded_project_root_is_not_recorded() {
    let (core, member, channel, root, data) = worktree_fixture("root-change").await;
    let other_root = std::env::temp_dir().join(format!(
        "cc-strm692-root-change-other-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&other_root).unwrap();
    let started = root.join("create-started");
    let release = root.join("release-create");
    let mut release_hook = ReleaseHook::new(&release);
    gate_worktree_git(&root, &started, &release);

    let creating_core = core.clone();
    let create =
        tokio::spawn(async move { creating_core.worktree(member, channel, false, false).await });
    wait_for_file(&started).await;
    // Point the project at another folder while git runs for the old one.
    core.ensure_project(project_id(), "Test", Some(other_root.to_str().unwrap()))
        .await
        .unwrap();
    release_hook.release();

    let err = create.await.unwrap().unwrap_err();
    assert!(matches!(err, PostError::Worktree(_)), "got {err:?}");
    assert!(err.to_string().contains("changed"), "error was: {err}");
    let context = core
        .tool(
            Scope {
                agent: member,
                channel,
                epoch: 0,
            },
            "chat_context",
            json!({}),
        )
        .await
        .unwrap();
    assert!(
        context["worktree"].is_null(),
        "a checkout for the old folder must not be recorded"
    );

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&other_root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relative_project_root_is_resolved_once() {
    let (core, member, channel, root, data) = worktree_fixture("relative").await;
    let rel = std::path::PathBuf::from("target").join(format!(
        "cc-strm692-relative-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let abs = std::env::current_dir().unwrap().join(&rel);
    let _ = std::fs::remove_dir_all(&abs);
    std::fs::create_dir_all(&abs).unwrap();
    git(&abs, &["init", "-q", "-b", "main"]);
    git(&abs, &["config", "user.email", "test@example.com"]);
    git(&abs, &["config", "user.name", "Test"]);
    std::fs::write(abs.join("README.md"), "hello\n").unwrap();
    git(&abs, &["add", "."]);
    git(&abs, &["commit", "-qm", "init"]);

    core.ensure_project(project_id(), "Test", Some(rel.to_str().unwrap()))
        .await
        .unwrap();
    let created = core.worktree(member, channel, false, false).await.unwrap();
    let path = std::path::PathBuf::from(created.path.as_deref().unwrap());
    assert!(
        path.is_absolute(),
        "recorded path must be absolute: {path:?}"
    );
    assert_eq!(
        path,
        abs.join(".chaos")
            .join("worktrees")
            .join(format!("bot-{}", channel.0))
    );
    assert!(path.join("README.md").exists());
    // The old bug handed `git -C <root>` a root-relative path, nesting
    // the checkout a second time under the folder itself.
    assert!(!abs.join(&rel).exists(), "root was resolved twice");

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&abs);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_worktree_operations_apply_in_order() {
    let (core, member, channel, root, data) = worktree_fixture("ordering").await;
    let started = root.join("create-started");
    let release = root.join("release-create");
    let mut release_hook = ReleaseHook::new(&release);
    gate_worktree_git(&root, &started, &release);

    let creating_core = core.clone();
    let create =
        tokio::spawn(async move { creating_core.worktree(member, channel, false, false).await });
    wait_for_file(&started).await;

    let removing_core = core.clone();
    let remove =
        tokio::spawn(async move { removing_core.worktree(member, channel, true, false).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!remove.is_finished(), "remove must wait for create's apply");

    release_hook.release();
    let created = create.await.unwrap().unwrap();
    assert!(created.created);
    let created_path = std::path::PathBuf::from(created.path.clone().unwrap().as_ref());
    assert!(remove.await.unwrap().unwrap().removed);
    let context = core
        .tool(
            Scope {
                agent: member,
                channel,
                epoch: 0,
            },
            "chat_context",
            json!({}),
        )
        .await
        .unwrap();
    assert!(context["worktree"].is_null());
    assert!(
        !created_path.exists(),
        "removed worktree checkout should be gone: {}",
        created_path.display()
    );

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_worktree_caller_does_not_skip_apply() {
    let (core, member, channel, root, data) = worktree_fixture("cancel").await;
    let started = root.join("create-started");
    let release = root.join("release-create");
    let mut release_hook = ReleaseHook::new(&release);
    gate_worktree_git(&root, &started, &release);

    let creating_core = core.clone();
    let create =
        tokio::spawn(async move { creating_core.worktree(member, channel, false, false).await });
    wait_for_file(&started).await;
    create.abort();
    let err = create.await.unwrap_err();
    assert!(err.is_cancelled(), "aborted caller should be cancelled");
    release_hook.release();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let context = loop {
        let context = core
            .tool(
                Scope {
                    agent: member,
                    channel,
                    epoch: 0,
                },
                "chat_context",
                json!({}),
            )
            .await
            .unwrap();
        if !context["worktree"].is_null() {
            break context;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for stored worktree selection after caller cancellation"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let path = context["worktree"]["path"].as_str().unwrap();
    assert!(std::path::Path::new(path).join("README.md").exists());

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

/// An adapter that captures the cwd from each `OpenSession` request so a
/// test can verify which directory the session was opened in.
struct CwdCaptureAdapter {
    inner: AcpAdapter,
    cwds: Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
}

impl chaos_core::adapter::AgentAdapter for CwdCaptureAdapter {
    fn describe(&self) -> String {
        self.inner.describe()
    }

    fn probe(&self) -> futures::future::BoxFuture<'_, chaos_core::adapter::Probe> {
        self.inner.probe()
    }

    fn open(
        &self,
        req: chaos_core::adapter::OpenSession,
    ) -> futures::future::BoxFuture<
        '_,
        Result<Arc<dyn chaos_core::adapter::AgentSession>, chaos_core::adapter::AgentError>,
    > {
        self.cwds.lock().unwrap().push(req.cwd.clone());
        self.inner.open(req)
    }

    fn list_models(
        &self,
        cwd: std::path::PathBuf,
    ) -> futures::future::BoxFuture<
        '_,
        Option<Result<Vec<chaos_core::harness::ModelInfo>, chaos_core::adapter::AgentError>>,
    > {
        self.inner.list_models(cwd)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_cwd_follows_worktree_create_and_remove() {
    let (core, _member, channel, root, data) = worktree_fixture("cwd-follow").await;

    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-capture".into(),
        move || fake::in_process(fake.clone()),
    )));
    let adapter = CwdCaptureAdapter {
        inner,
        cwds: cwds.clone(),
    };

    let bot = core
        .add_agent(
            AgentSpec {
                handle: "cwd-bot".into(),
                name: "Cwd Bot".into(),
                adapter: Arc::new(adapter),
                cwd: Some(root.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();

    // First dispatch opens a session with the agent's default cwd (the root).
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "hello", None).await.unwrap();
    // Wait for the session to open.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(cwds.lock().unwrap().len(), 1);
    assert_eq!(cwds.lock().unwrap()[0], root);

    // Create a worktree. This should close the session.
    let wt = core.worktree(bot.id, channel, false, false).await.unwrap();
    let wt_path = std::path::PathBuf::from(wt.path.as_deref().unwrap());
    assert!(wt_path.exists());

    // Wait for the session to close (the WorktreeChanged command).
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Second dispatch reopens the session, now with the worktree as cwd.
    core.post(hx.id, channel, "hello again", None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(cwds.lock().unwrap().len(), 2);
    assert_eq!(cwds.lock().unwrap()[1], wt_path);

    // Remove the worktree. This should close the session again.
    core.worktree(bot.id, channel, true, false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Third dispatch reopens with the default cwd again.
    core.post(hx.id, channel, "hello third", None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(cwds.lock().unwrap().len(), 3);
    assert_eq!(cwds.lock().unwrap()[2], root);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

/// Bounded wait for the session-open cwd captures; avoids fixed sleeps so
/// the assertions do not depend on CI scheduling.
async fn wait_cwd_captures(cwds: &Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>, n: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if cwds.lock().unwrap().len() >= n {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "timed out waiting for {n} cwd captures, got {:?}",
                cwds.lock().unwrap()
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_invalidates_when_planner_clears_stale_selection() {
    let (core, _member, channel, root, data) = worktree_fixture("cwd-stale-clear").await;

    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-stale-clear".into(),
        move || fake::in_process(fake.clone()),
    )));
    let adapter = CwdCaptureAdapter {
        inner,
        cwds: cwds.clone(),
    };

    let bot = core
        .add_agent(
            AgentSpec {
                handle: "stale-bot".into(),
                name: "Stale Bot".into(),
                adapter: Arc::new(adapter),
                cwd: Some(root.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();

    // Open a session in the default cwd, then create a worktree and reopen
    // in it.
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "hello", None).await.unwrap();
    wait_cwd_captures(&cwds, 1).await;
    assert_eq!(cwds.lock().unwrap()[0], root);

    let wt = core.worktree(bot.id, channel, false, false).await.unwrap();
    let wt_path = std::path::PathBuf::from(wt.path.as_deref().unwrap());
    core.post(hx.id, channel, "hello again", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 2).await;
    assert_eq!(cwds.lock().unwrap()[1], wt_path);

    // The checkout disappears outside the tool. The next remove call finds
    // the directory already gone, forgets the selection, and returns a Done
    // outcome — but the session must still be invalidated so the next
    // dispatch falls back to the configured cwd.
    std::fs::remove_dir_all(&wt_path).unwrap();
    let outcome = core.worktree(bot.id, channel, true, false).await.unwrap();
    assert!(outcome.path.is_none());
    assert!(!outcome.removed);
    assert!(outcome.selection_cleared);

    core.post(hx.id, channel, "hello third", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 3).await;
    assert_eq!(cwds.lock().unwrap()[2], root);

    // A genuine no-op removal (no selection, no stray directory) must not
    // close the session: the next dispatch reuses it without a new open.
    let outcome = core.worktree(bot.id, channel, true, false).await.unwrap();
    assert!(!outcome.selection_cleared);
    core.post(hx.id, channel, "hello fourth", None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(cwds.lock().unwrap().len(), 3);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}
