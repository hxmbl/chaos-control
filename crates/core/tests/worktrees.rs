//! Agent-chosen worktrees (STRM-692): an MCP tool creates (once) the
//! agent's own git worktree for the project so parallel agents never
//! touch each other's files; claims placed while one is chosen record
//! where the work happens; removal refuses while dirty and keeps the
//! branch.

mod common;

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use chaos_core::{
    acp::{AcpAdapter, FnTransport},
    approval::ApprovalOutcomeState,
    engine::{CoreEvent, PostError},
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
    let (core, _events, member, channel, root, data) = worktree_fixture_with_events(name).await;
    (core, member, channel, root, data)
}

async fn worktree_fixture_with_events(
    name: &str,
) -> (
    Core,
    tokio::sync::mpsc::UnboundedReceiver<chaos_core::engine::CoreEvent>,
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
    // A developer's global commit.gpgsign=true must not make the
    // fixture commit fail or prompt for a signer (#167 review).
    git(&root, &["config", "commit.gpgsign", "false"]);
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

    let (core, events) = Core::start(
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
    (core, events, human.id, channel, root, data)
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
    // A developer's global commit.gpgsign=true must not make the
    // fixture commit fail or prompt for a signer (#167 review).
    git(&root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("README.md"), "hello\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "init"]);

    let config = HostConfig {
        db: Some(data.clone()),
        ..HostConfig::default()
    };
    let (core, mut events) = Core::start(config, ManualClock::new(T0)).await.unwrap();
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
    let mut seen = Vec::new();
    let via_tool = tool_approved_on(
        &core,
        &mut events,
        &mut seen,
        scope,
        "chat_worktree",
        json!({}),
    )
    .await
    .unwrap();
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
async fn chat_worktree_asks_for_approval_and_fails_closed() {
    let (core, mut events, member, channel, root, data) =
        worktree_fixture_with_events("gate").await;
    let scope = Scope {
        agent: member,
        channel,
        epoch: 0,
    };
    let worktrees = root.join(".chaos").join("worktrees");

    // Reject: the tool fails and no git worktree is started.
    let creating = core.clone();
    let call = tokio::spawn(async move { creating.tool(scope, "chat_worktree", json!({})).await });
    let request = loop {
        if let CoreEvent::ApprovalRequested(request) = events.recv().await.unwrap() {
            break request;
        }
    };
    assert_eq!(request.operation.action.as_ref(), "chat_worktree");
    core.resolve_approval(&request.cc_request_id, "reject")
        .unwrap();
    let err = call.await.unwrap().unwrap_err();
    assert!(err.contains("approval denied"), "error was: {err}");
    assert!(
        !worktrees.exists(),
        "a rejected chat_worktree must not create a checkout"
    );
    assert_eq!(
        core.approval_outcome(&request.cc_request_id)
            .unwrap()
            .unwrap()
            .state,
        ApprovalOutcomeState::Denied
    );

    // Approve: the worktree is created and Allowed is recorded.
    let creating = core.clone();
    let call = tokio::spawn(async move { creating.tool(scope, "chat_worktree", json!({})).await });
    let request = loop {
        if let CoreEvent::ApprovalRequested(request) = events.recv().await.unwrap() {
            break request;
        }
    };
    core.resolve_approval(&request.cc_request_id, "once")
        .unwrap();
    let out = call.await.unwrap().unwrap();
    assert_eq!(out["created"], json!(true));
    assert!(worktrees.exists());
    assert_eq!(
        core.approval_outcome(&request.cc_request_id)
            .unwrap()
            .unwrap()
            .state,
        ApprovalOutcomeState::Allowed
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
    let mut remove =
        tokio::spawn(async move { removing_core.worktree(member, channel, true, false).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut remove)
            .await
            .is_err(),
        "remove must wait for create's apply"
    );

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
    deliveries: Arc<AtomicUsize>,
    opening_gate: Option<Arc<OpenGate>>,
    delivery_gate: Option<Arc<OpenGate>>,
}

struct OpenGate {
    first: AtomicBool,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl OpenGate {
    fn new() -> Self {
        Self {
            first: AtomicBool::new(false),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        }
    }
}

struct ReleaseOpenOnDrop(Arc<OpenGate>);

impl Drop for ReleaseOpenOnDrop {
    fn drop(&mut self) {
        self.0.release.notify_one();
    }
}

struct CountingSession {
    inner: Arc<dyn chaos_core::adapter::AgentSession>,
    deliveries: Arc<AtomicUsize>,
    delivery_gate: Option<Arc<OpenGate>>,
}

impl chaos_core::adapter::AgentSession for CountingSession {
    fn info(&self) -> &chaos_core::adapter::SessionInfo {
        self.inner.info()
    }

    fn deliver(
        &self,
        turn: chaos_core::types::BatchId,
        prompt: Arc<str>,
    ) -> futures::future::BoxFuture<'_, Result<(), chaos_core::adapter::AgentError>> {
        self.deliveries.fetch_add(1, Ordering::SeqCst);
        let inner = self.inner.clone();
        let gate = self.delivery_gate.clone();
        Box::pin(async move {
            if let Some(gate) = gate
                && !gate.first.swap(true, Ordering::SeqCst)
            {
                gate.started.notify_one();
                gate.release.notified().await;
            }
            inner.deliver(turn, prompt).await
        })
    }

    fn interrupt(
        &self,
    ) -> futures::future::BoxFuture<'_, Result<(), chaos_core::adapter::AgentError>> {
        self.inner.interrupt()
    }

    fn close(&self) -> futures::future::BoxFuture<'_, ()> {
        self.inner.close()
    }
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
        let deliveries = self.deliveries.clone();
        let opening_gate = self.opening_gate.clone();
        let delivery_gate = self.delivery_gate.clone();
        let open = self.inner.open(req);
        Box::pin(async move {
            if let Some(gate) = opening_gate
                && !gate.first.swap(true, Ordering::SeqCst)
            {
                gate.started.notify_one();
                gate.release.notified().await;
            }
            let inner = open.await?;
            Ok(Arc::new(CountingSession {
                inner,
                deliveries,
                delivery_gate,
            }) as Arc<dyn chaos_core::adapter::AgentSession>)
        })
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
    let deliveries = Arc::new(AtomicUsize::new(0));
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-capture".into(),
        move || fake::in_process(fake.clone()),
    )));
    let adapter = CwdCaptureAdapter {
        inner,
        cwds: cwds.clone(),
        deliveries: deliveries.clone(),
        opening_gate: None,
        delivery_gate: None,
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
    wait_cwd_captures(&cwds, 1).await;
    assert_eq!(cwds.lock().unwrap().len(), 1);
    assert_eq!(cwds.lock().unwrap()[0], root);

    // Create a worktree. This should close the session.
    let wt = core.worktree(bot.id, channel, false, false).await.unwrap();
    let wt_path = std::path::PathBuf::from(wt.path.as_deref().unwrap());
    assert!(wt_path.exists());

    // Second dispatch reopens the session, now with the worktree as cwd.
    core.post(hx.id, channel, "hello again", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 2).await;
    assert_eq!(cwds.lock().unwrap().len(), 2);
    assert_eq!(cwds.lock().unwrap()[1], wt_path);

    // Remove the worktree. This should close the session again.
    core.worktree(bot.id, channel, true, false).await.unwrap();
    // Third dispatch reopens with the default cwd again.
    core.post(hx.id, channel, "hello third", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 3).await;
    assert_eq!(cwds.lock().unwrap().len(), 3);
    assert_eq!(cwds.lock().unwrap()[2], root);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_cwd_follows_channel_project_across_switch() {
    // #191 review: an agent reused across a project switch must open its
    // sessions in the destination channel's project, not the project that
    // registered it; an explicit cwd override still wins everywhere.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root_a = std::env::temp_dir().join(format!("cc-cwd-switch-a-{nanos}"));
    let root_b = std::env::temp_dir().join(format!("cc-cwd-switch-b-{nanos}"));
    let explicit = std::env::temp_dir().join(format!("cc-cwd-switch-explicit-{nanos}"));
    let data = std::env::temp_dir().join(format!("cc-cwd-switch-data-{nanos}"));
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    std::fs::create_dir_all(&explicit).unwrap();

    let (core, _events) = Core::start(
        HostConfig {
            db: Some(data.clone()),
            ..HostConfig::default()
        },
        ManualClock::new(T0),
    )
    .await
    .unwrap();
    let project_a = project_id();
    core.ensure_project(
        project_a.clone(),
        "Project A",
        Some(root_a.to_str().unwrap()),
    )
    .await
    .unwrap();
    let channel_a = core.channel(&project_a, "main").await.unwrap().id;
    let project_b =
        chaos_core::types::ProjectId::parse("3f6b9c2e-7a41-4d58-b2e0-9c1f5a8d6e47").unwrap();
    core.ensure_project(
        project_b.clone(),
        "Project B",
        Some(root_b.to_str().unwrap()),
    )
    .await
    .unwrap();
    let channel_b = core.channel(&project_b, "main").await.unwrap().id;
    let hx = core.human("hx", "Hx", channel_a).await.unwrap();

    // An agent registered on project A with no explicit cwd.
    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport("fake:cwd-switch".into(), move || {
        fake::in_process(fake.clone())
    })));
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "switch-bot".into(),
                name: "Switch Bot".into(),
                adapter: Arc::new(CwdCaptureAdapter {
                    inner,
                    cwds: cwds.clone(),
                    deliveries: deliveries.clone(),
                    opening_gate: None,
                    delivery_gate: None,
                }),
                cwd: None,
                ping_answers: None,
            },
            channel_a,
        )
        .await
        .unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();

    // An agent with an explicit cwd override, also registered on project A.
    let cwds_explicit = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries_explicit = Arc::new(AtomicUsize::new(0));
    let fake_explicit = FakeAgent::new(script(json!({"turns": []})));
    let inner_explicit = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-switch-explicit".into(),
        move || fake::in_process(fake_explicit.clone()),
    )));
    let explicit_bot = core
        .add_agent(
            AgentSpec {
                handle: "explicit-bot".into(),
                name: "Explicit Bot".into(),
                adapter: Arc::new(CwdCaptureAdapter {
                    inner: inner_explicit,
                    cwds: cwds_explicit.clone(),
                    deliveries: deliveries_explicit.clone(),
                    opening_gate: None,
                    delivery_gate: None,
                }),
                cwd: Some(explicit.clone()),
                ping_answers: None,
            },
            channel_a,
        )
        .await
        .unwrap();
    core.set_agent_lifecycle(explicit_bot.id, LifecycleState::Active, false)
        .await
        .unwrap();

    // First sessions on A's channel: implicit cwd is A's root, explicit
    // override is honored.
    core.post(hx.id, channel_a, "hello A", None).await.unwrap();
    wait_cwd_captures(&cwds, 1).await;
    wait_cwd_captures(&cwds_explicit, 1).await;
    assert_eq!(cwds.lock().unwrap()[0], root_a);
    assert_eq!(cwds_explicit.lock().unwrap()[0], explicit);

    // Switch to project B: the same agents (and the human) join B and its
    // channel, the way a project switch reuses the roster.
    core.join_project(&project_b, bot.id).await.unwrap();
    core.join(bot.id, channel_b).await.unwrap();
    core.join_project(&project_b, explicit_bot.id)
        .await
        .unwrap();
    core.join(explicit_bot.id, channel_b).await.unwrap();
    core.join_project(&project_b, hx.id).await.unwrap();
    core.join(hx.id, channel_b).await.unwrap();

    // Sessions on B's channel open in B's root — not A's — while the
    // explicit override still wins.
    core.post(hx.id, channel_b, "hello B", None).await.unwrap();
    wait_cwd_captures(&cwds, 2).await;
    wait_cwd_captures(&cwds_explicit, 2).await;
    assert_eq!(cwds.lock().unwrap()[1], root_b);
    assert_eq!(cwds_explicit.lock().unwrap()[1], explicit);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root_a);
    let _ = std::fs::remove_dir_all(root_b);
    let _ = std::fs::remove_dir_all(explicit);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_change_revalidates_dispatch_queued_while_opening() {
    let (core, _member, channel, root, data) = worktree_fixture("cwd-opening-queue").await;
    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(OpenGate::new());
    let _release_on_drop = ReleaseOpenOnDrop(gate.clone());
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-opening-queue".into(),
        move || fake::in_process(fake.clone()),
    )));
    let adapter = CwdCaptureAdapter {
        inner,
        cwds: cwds.clone(),
        deliveries: deliveries.clone(),
        opening_gate: Some(gate.clone()),
        delivery_gate: None,
    };
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "opening-queue-bot".into(),
                name: "Opening Queue Bot".into(),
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
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "queued before open completes", None)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(15), gate.started.notified())
        .await
        .expect("timed out waiting for the first session open");
    let worktree = core.worktree(bot.id, channel, false, false).await.unwrap();
    let worktree_path = std::path::PathBuf::from(worktree.path.as_deref().unwrap());

    // The first open remains blocked and its queued dispatch must be
    // revalidated into a second session using the new selection.
    wait_cwd_captures(&cwds, 2).await;
    assert_eq!(cwds.lock().unwrap()[0], root);
    assert_eq!(cwds.lock().unwrap()[1], worktree_path);
    wait_deliveries(&deliveries, 1).await;

    gate.release.notify_one();
    core.post(hx.id, channel, "next dispatch", None)
        .await
        .unwrap();
    wait_deliveries(&deliveries, 2).await;
    assert_eq!(cwds.lock().unwrap().len(), 2);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_change_retires_busy_session_after_turn() {
    let (core, _member, channel, root, data) = worktree_fixture("cwd-busy-retire").await;
    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(OpenGate::new());
    let _release_on_drop = ReleaseOpenOnDrop(gate.clone());
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-busy-retire".into(),
        move || fake::in_process(fake.clone()),
    )));
    let adapter = CwdCaptureAdapter {
        inner,
        cwds: cwds.clone(),
        deliveries: deliveries.clone(),
        opening_gate: None,
        delivery_gate: Some(gate.clone()),
    };
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "busy-retire-bot".into(),
                name: "Busy Retire Bot".into(),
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
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "turn in flight", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 1).await;
    tokio::time::timeout(Duration::from_secs(15), gate.started.notified())
        .await
        .expect("timed out waiting for the in-flight delivery");

    let worktree = core.worktree(bot.id, channel, false, false).await.unwrap();
    let worktree_path = std::path::PathBuf::from(worktree.path.as_deref().unwrap());
    core.post(hx.id, channel, "queued behind in-flight turn", None)
        .await
        .unwrap();
    gate.release.notify_one();

    // The first turn must settle on its old session, then the queued batch
    // opens a new session at the selected worktree rather than being orphaned.
    wait_cwd_captures(&cwds, 2).await;
    wait_deliveries(&deliveries, 2).await;
    assert_eq!(cwds.lock().unwrap()[0], root);
    assert_eq!(cwds.lock().unwrap()[1], worktree_path);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_busy_sessions_worktree_waits_for_its_turn() {
    // #189 review: a session running in its worktree keeps that cwd until
    // its turn finishes, even when the checkout is removed mid-turn.
    let (core, _member, channel, root, data) = worktree_fixture("cwd-busy-remove").await;
    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(OpenGate::new());
    let _release_on_drop = ReleaseOpenOnDrop(gate.clone());
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-busy-remove".into(),
        move || fake::in_process(fake.clone()),
    )));
    let adapter = CwdCaptureAdapter {
        inner,
        cwds: cwds.clone(),
        deliveries: deliveries.clone(),
        opening_gate: None,
        delivery_gate: Some(gate.clone()),
    };
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "busy-remove-bot".into(),
                name: "Busy Remove Bot".into(),
                adapter: Arc::new(adapter),
                cwd: Some(root.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    let worktree = core.worktree(bot.id, channel, false, false).await.unwrap();
    let worktree_path = std::path::PathBuf::from(worktree.path.as_deref().unwrap());
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "turn in flight", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 1).await;
    assert_eq!(cwds.lock().unwrap()[0], worktree_path);
    tokio::time::timeout(Duration::from_secs(15), gate.started.notified())
        .await
        .expect("timed out waiting for the in-flight delivery");

    let removed = core.worktree(bot.id, channel, true, false).await.unwrap();
    assert!(!removed.removed);
    assert!(removed.removal_pending);
    assert!(
        worktree_path.exists(),
        "the running turn's cwd must survive until the turn ends"
    );
    // A second removal finds no selection, only the checkout on disk,
    // and must still wait for the same turn (#190 review).
    let again = core.worktree(bot.id, channel, true, false).await.unwrap();
    assert!(again.removal_pending);
    assert!(worktree_path.exists());

    gate.release.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while worktree_path.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "deferred removal never ran: {}",
            worktree_path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn planner_clears_old_selection_before_git_worktree_creation() {
    let (core, _member, channel, root, data) = worktree_fixture("cwd-plan-clear").await;
    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-plan-clear".into(),
        move || fake::in_process(fake.clone()),
    )));
    let adapter = CwdCaptureAdapter {
        inner,
        cwds: cwds.clone(),
        deliveries: deliveries.clone(),
        opening_gate: None,
        delivery_gate: None,
    };
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "plan-clear-bot".into(),
                name: "Plan Clear Bot".into(),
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
    let first = core.worktree(bot.id, channel, false, false).await.unwrap();
    let first_path = std::path::PathBuf::from(first.path.as_deref().unwrap());
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "open in old worktree", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 1).await;
    wait_deliveries(&deliveries, 1).await;
    assert_eq!(cwds.lock().unwrap()[0], first_path);

    let new_root = root.with_file_name(format!(
        "cc-strm692-cwd-plan-clear-new-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&new_root).unwrap();
    git(&new_root, &["init", "-q", "-b", "main"]);
    git(&new_root, &["config", "user.email", "test@example.com"]);
    git(&new_root, &["config", "user.name", "Test"]);
    std::fs::write(new_root.join("README.md"), "new project\n").unwrap();
    git(&new_root, &["add", "."]);
    git(&new_root, &["commit", "-qm", "init"]);
    git(
        &new_root,
        &[
            "config",
            "core.hooksPath",
            new_root.join(".git/hooks").to_str().unwrap(),
        ],
    );
    core.ensure_project(project_id(), "Test", Some(new_root.to_str().unwrap()))
        .await
        .unwrap();

    let started = new_root.join("create-started");
    let release = new_root.join("release-create");
    let mut release_hook = ReleaseHook::new(&release);
    gate_worktree_git(&new_root, &started, &release);
    let creating_core = core.clone();
    let create =
        tokio::spawn(async move { creating_core.worktree(bot.id, channel, false, false).await });
    wait_for_file(&started).await;

    // The planner has cleared the old selection while Git is blocked.
    // Dispatch now must use the configured cwd, not the old checkout.
    core.post(hx.id, channel, "post while new worktree is creating", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 2).await;
    wait_deliveries(&deliveries, 2).await;
    assert_eq!(cwds.lock().unwrap()[1], root);
    assert_ne!(cwds.lock().unwrap()[1], first_path);

    release_hook.release();
    let created = create.await.unwrap().unwrap();
    assert!(created.created);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(new_root);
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

async fn wait_deliveries(deliveries: &AtomicUsize, n: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while deliveries.load(Ordering::SeqCst) < n {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {n} deliveries, got {}",
            deliveries.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_live_tokens(core: &Core, n: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while core.live_tokens() != n {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {n} live tokens, got {}",
            core.live_tokens()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_open_ignores_worktree_outside_current_project_root() {
    let (core, _member, channel, root, data) = worktree_fixture("cwd-moved-root").await;

    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-moved-root".into(),
        move || fake::in_process(fake.clone()),
    )));
    let adapter = CwdCaptureAdapter {
        inner,
        cwds: cwds.clone(),
        deliveries: deliveries.clone(),
        opening_gate: None,
        delivery_gate: None,
    };
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "moved-root-bot".into(),
                name: "Moved Root Bot".into(),
                adapter: Arc::new(adapter),
                cwd: Some(root.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    let worktree = core.worktree(bot.id, channel, false, false).await.unwrap();
    let worktree_path = std::path::PathBuf::from(worktree.path.as_deref().unwrap());

    let new_root = root.with_file_name(format!(
        "cc-strm692-cwd-moved-root-new-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&new_root).unwrap();
    core.ensure_project(project_id(), "Test", Some(new_root.to_str().unwrap()))
        .await
        .unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();

    // The recorded checkout still exists, but it belongs to the old project
    // root and must not become the cwd of a new session.
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "hello", None).await.unwrap();
    wait_cwd_captures(&cwds, 1).await;
    assert_eq!(cwds.lock().unwrap()[0], root);
    assert_ne!(cwds.lock().unwrap()[0], worktree_path);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(new_root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_invalidates_when_planner_clears_stale_selection() {
    let (core, _member, channel, root, data) = worktree_fixture("cwd-stale-clear").await;

    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:cwd-stale-clear".into(),
        move || fake::in_process(fake.clone()),
    )));
    let adapter = CwdCaptureAdapter {
        inner,
        cwds: cwds.clone(),
        deliveries: deliveries.clone(),
        opening_gate: None,
        delivery_gate: None,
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

    // Re-selecting the same worktree is a Verify no-op: the stored
    // selection does not change, so the live session must stay open and
    // the next dispatch must not capture a new cwd.
    wait_deliveries(&deliveries, 2).await;
    core.worktree(bot.id, channel, false, false).await.unwrap();
    core.post(hx.id, channel, "hello verify", None)
        .await
        .unwrap();
    wait_deliveries(&deliveries, 3).await;
    assert_eq!(cwds.lock().unwrap().len(), 2);

    // The checkout disappears outside the tool. The next remove call finds
    // the directory already gone, forgets the selection, and returns a Done
    // outcome — but the session must still be invalidated so the next
    // dispatch falls back to the configured cwd.
    std::fs::remove_dir_all(&wt_path).unwrap();
    let outcome = core.worktree(bot.id, channel, true, false).await.unwrap();
    assert!(outcome.path.is_none());
    assert!(!outcome.removed);

    core.post(hx.id, channel, "hello third", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 3).await;
    wait_deliveries(&deliveries, 4).await;
    assert_eq!(cwds.lock().unwrap()[2], root);

    // A genuine no-op removal (no selection, no stray directory) must not
    // close the session: the next dispatch reuses it without a new open.
    let outcome = core.worktree(bot.id, channel, true, false).await.unwrap();
    assert!(outcome.path.is_none());
    assert!(!outcome.removed);
    core.post(hx.id, channel, "hello fourth", None)
        .await
        .unwrap();
    wait_deliveries(&deliveries, 5).await;
    assert_eq!(cwds.lock().unwrap().len(), 3);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_removal_waits_for_other_session_in_checkout() {
    // STRM-979: an explicit cwd override into the held checkout keeps it
    // alive even after the owning turn ends.
    let (core, _events, _member, channel, root, data) =
        worktree_fixture_with_events("cwd-other-session").await;
    std::fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
    git(&root, &["add", ".gitignore"]);
    git(&root, &["commit", "-qm", "ignore"]);

    let make_adapter = |transport: &str,
                        cwds: Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
                        deliveries: Arc<AtomicUsize>,
                        gate: Arc<OpenGate>| {
        let fake = FakeAgent::new(script(json!({"turns": []})));
        let inner = AcpAdapter::new(Arc::new(FnTransport(transport.into(), move || {
            fake::in_process(fake.clone())
        })));
        CwdCaptureAdapter {
            inner,
            cwds,
            deliveries,
            opening_gate: None,
            delivery_gate: Some(gate),
        }
    };

    let cwds_a = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries_a = Arc::new(AtomicUsize::new(0));
    let gate_a = Arc::new(OpenGate::new());
    let _release_a = ReleaseOpenOnDrop(gate_a.clone());
    let owner = core
        .add_agent(
            AgentSpec {
                handle: "owner-bot".into(),
                name: "Owner Bot".into(),
                adapter: Arc::new(make_adapter(
                    "fake:other-session-owner",
                    cwds_a.clone(),
                    deliveries_a.clone(),
                    gate_a.clone(),
                )),
                cwd: Some(root.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    let worktree = core
        .worktree(owner.id, channel, false, false)
        .await
        .unwrap();
    let worktree_path = std::path::PathBuf::from(worktree.path.as_deref().unwrap());
    let subdir = worktree_path.join("ignored");
    std::fs::create_dir_all(&subdir).unwrap();

    let cwds_b = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries_b = Arc::new(AtomicUsize::new(0));
    let gate_b = Arc::new(OpenGate::new());
    let _release_b = ReleaseOpenOnDrop(gate_b.clone());
    let other = core
        .add_agent(
            AgentSpec {
                handle: "other-bot".into(),
                name: "Other Bot".into(),
                adapter: Arc::new(make_adapter(
                    "fake:other-session-other",
                    cwds_b.clone(),
                    deliveries_b.clone(),
                    gate_b.clone(),
                )),
                cwd: Some(subdir.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    for member in [owner.id, other.id] {
        core.set_agent_lifecycle(member, LifecycleState::Active, false)
            .await
            .unwrap();
    }
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "both go", None).await.unwrap();
    wait_cwd_captures(&cwds_a, 1).await;
    wait_cwd_captures(&cwds_b, 1).await;
    assert_eq!(cwds_a.lock().unwrap()[0], worktree_path);
    assert_eq!(cwds_b.lock().unwrap()[0], subdir);
    tokio::time::timeout(Duration::from_secs(15), gate_a.started.notified())
        .await
        .expect("timed out waiting for owner delivery");
    tokio::time::timeout(Duration::from_secs(15), gate_b.started.notified())
        .await
        .expect("timed out waiting for other delivery");

    // `force` permits the ignored subdir; removal still has to wait.
    let removed = core.worktree(owner.id, channel, true, true).await.unwrap();
    assert!(!removed.removed);
    assert!(removed.removal_pending);
    assert!(worktree_path.exists());

    gate_a.release.notify_one();
    wait_live_tokens(&core, 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        worktree_path.exists(),
        "another session's cwd is inside this checkout"
    );

    // Give the other agent its own worktree so its busy session retires at
    // the turn boundary, then let that turn finish.
    core.worktree(other.id, channel, false, false)
        .await
        .unwrap();
    gate_b.release.notify_one();
    wait_live_tokens(&core, 0).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while worktree_path.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "deferred removal never ran after the other session closed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_deferred_removal_is_surfaced_to_the_user() {
    // STRM-980: a deferred removal that fails leaves a system note in the
    // room, not just a Warn log.
    let (core, mut events, _member, channel, root, data) =
        worktree_fixture_with_events("cwd-failed-cleanup").await;
    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(OpenGate::new());
    let _release_on_drop = ReleaseOpenOnDrop(gate.clone());
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:failed-cleanup".into(),
        move || fake::in_process(fake.clone()),
    )));
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "fail-cleanup-bot".into(),
                name: "Fail Cleanup Bot".into(),
                adapter: Arc::new(CwdCaptureAdapter {
                    inner,
                    cwds: cwds.clone(),
                    deliveries: deliveries.clone(),
                    opening_gate: None,
                    delivery_gate: Some(gate.clone()),
                }),
                cwd: Some(root.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    let worktree = core.worktree(bot.id, channel, false, false).await.unwrap();
    let worktree_path = std::path::PathBuf::from(worktree.path.as_deref().unwrap());
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "turn in flight", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 1).await;
    tokio::time::timeout(Duration::from_secs(15), gate.started.notified())
        .await
        .expect("timed out waiting for the in-flight delivery");

    let removed = core.worktree(bot.id, channel, true, false).await.unwrap();
    assert!(removed.removal_pending);
    // Make the checkout dirty while the removal is held so the deferred
    // git step refuses it.
    std::fs::write(worktree_path.join("README.md"), "dirty\n").unwrap();

    gate.release.notify_one();
    let path_text = worktree_path.display().to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut surfaced = false;
    loop {
        match tokio::time::timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            events.recv(),
        )
        .await
        {
            Ok(Some(CoreEvent::Message(m)))
                if m.body.contains("Worktree cleanup failed") && m.body.contains(&path_text) =>
            {
                surfaced = true;
                break;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(
        surfaced,
        "failed deferred removal must post a system note naming the checkout"
    );
    assert!(
        worktree_path.exists(),
        "a failed removal keeps the checkout"
    );

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_pending_worktree_cleanup_handoff() {
    // STRM-981: shutdown must not stop the actor while a deferred-removal
    // handoff still needs it for its engine check.
    let (core, _events, _member, channel, root, data) =
        worktree_fixture_with_events("cwd-shutdown-handoff").await;
    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(OpenGate::new());
    let _release_on_drop = ReleaseOpenOnDrop(gate.clone());
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:shutdown-handoff".into(),
        move || fake::in_process(fake.clone()),
    )));
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "handoff-bot".into(),
                name: "Handoff Bot".into(),
                adapter: Arc::new(CwdCaptureAdapter {
                    inner,
                    cwds: cwds.clone(),
                    deliveries: deliveries.clone(),
                    opening_gate: None,
                    delivery_gate: Some(gate.clone()),
                }),
                cwd: Some(root.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    let worktree = core.worktree(bot.id, channel, false, false).await.unwrap();
    let worktree_path = std::path::PathBuf::from(worktree.path.as_deref().unwrap());
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "turn in flight", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 1).await;
    tokio::time::timeout(Duration::from_secs(15), gate.started.notified())
        .await
        .expect("timed out waiting for the in-flight delivery");
    let removed = core.worktree(bot.id, channel, true, false).await.unwrap();
    assert!(removed.removal_pending);

    // Gate a create so the shared worktree-operation lock is held when the
    // held removal is released into its background handoff.
    let other_fake = FakeAgent::new(script(json!({"turns": []})));
    let other_inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:shutdown-other".into(),
        move || fake::in_process(other_fake.clone()),
    )));
    let other = core
        .add_agent(
            AgentSpec {
                handle: "handoff-other".into(),
                name: "Handoff Other".into(),
                adapter: Arc::new(CwdCaptureAdapter {
                    inner: other_inner,
                    cwds: Arc::new(std::sync::Mutex::new(Vec::new())),
                    deliveries: Arc::new(AtomicUsize::new(0)),
                    opening_gate: None,
                    delivery_gate: None,
                }),
                cwd: Some(root.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    let started = root.join("create-started");
    let release = root.join("release-create");
    let mut release_hook = ReleaseHook::new(&release);
    gate_worktree_git(&root, &started, &release);
    let creating_core = core.clone();
    let create = tokio::spawn(async move {
        creating_core
            .worktree(other.id, channel, false, false)
            .await
    });
    wait_for_file(&started).await;

    gate.release.notify_one();
    wait_live_tokens(&core, 0).await;
    assert!(worktree_path.exists());

    release_hook.release();
    core.shutdown().await;
    assert!(
        !worktree_path.exists(),
        "shutdown dropped the pending cleanup handoff"
    );
    let _ = create.await;

    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_runs_deferred_removal_while_session_still_live() {
    // STRM-981 ordering: shutdown starts while the owning session is
    // still live with its turn in flight, so the removal is deferred and
    // no cleanup handoff exists yet. Shutdown must close the session
    // first and then run the removal, not drop the pending entry when
    // the actor stops.
    let (core, _events, _member, channel, root, data) =
        worktree_fixture_with_events("cwd-shutdown-live").await;
    let cwds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deliveries = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(OpenGate::new());
    let _release_on_drop = ReleaseOpenOnDrop(gate.clone());
    let fake = FakeAgent::new(script(json!({"turns": []})));
    let inner = AcpAdapter::new(Arc::new(FnTransport(
        "fake:shutdown-live".into(),
        move || fake::in_process(fake.clone()),
    )));
    let bot = core
        .add_agent(
            AgentSpec {
                handle: "live-bot".into(),
                name: "Live Bot".into(),
                adapter: Arc::new(CwdCaptureAdapter {
                    inner,
                    cwds: cwds.clone(),
                    deliveries: deliveries.clone(),
                    opening_gate: None,
                    delivery_gate: Some(gate.clone()),
                }),
                cwd: Some(root.clone()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    let worktree = core.worktree(bot.id, channel, false, false).await.unwrap();
    let worktree_path = std::path::PathBuf::from(worktree.path.as_deref().unwrap());
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    let hx = core.human("hx", "Hx", channel).await.unwrap();
    core.post(hx.id, channel, "turn in flight", None)
        .await
        .unwrap();
    wait_cwd_captures(&cwds, 1).await;
    tokio::time::timeout(Duration::from_secs(15), gate.started.notified())
        .await
        .expect("timed out waiting for the in-flight delivery");
    let removed = core.worktree(bot.id, channel, true, false).await.unwrap();
    assert!(removed.removal_pending);
    assert!(worktree_path.exists());

    // The session is still live and its turn still in flight: no handoff
    // exists, so shutdown must close the session and run the deferred
    // removal itself.
    core.shutdown().await;
    assert!(
        !worktree_path.exists(),
        "shutdown dropped the deferred removal of a live session"
    );

    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(data);
}

/// Adds an agent member to a fixture core (the fixture's own member is
/// the human), active and ready to claim through its tool scope.
async fn claim_agent(
    core: &Core,
    channel: chaos_core::types::ChannelId,
    handle: &str,
) -> chaos_core::types::Member {
    let fresh = FakeAgent::new(script(json!({"turns": []})));
    let f = fresh.clone();
    let bot = core
        .add_agent(
            AgentSpec {
                handle: handle.into(),
                name: handle.into(),
                adapter: Arc::new(AcpAdapter::new(Arc::new(FnTransport(
                    format!("fake:{handle}"),
                    move || fake::in_process(f.clone()),
                )))),
                cwd: Some(std::env::temp_dir()),
                ping_answers: None,
            },
            channel,
        )
        .await
        .unwrap();
    activate_agent(core, bot.id).await;
    bot
}

fn claim_path(
    root: &std::path::Path,
    handle: &str,
    channel: chaos_core::types::ChannelId,
) -> std::path::PathBuf {
    root.join(".chaos")
        .join("worktrees")
        .join(format!("{handle}-{}", channel.0))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_creates_a_worktree_per_agent_and_clean_release_removes_it() {
    let (core, human, channel, root, data) = worktree_fixture("claim-create").await;
    let wrench = claim_agent(&core, channel, "wrench").await;
    let spanner = claim_agent(&core, channel, "spanner").await;
    let wrench_path = claim_path(&root, "wrench", channel);
    let spanner_path = claim_path(&root, "spanner", channel);

    // Claiming creates the claimant's worktree and records its path.
    let task = core
        .post(human, channel, "task for wrench", None)
        .await
        .unwrap();
    let scope = Scope {
        agent: wrench.id,
        channel,
        epoch: 0,
    };
    let claimed = core
        .tool(scope, "chat_claim", json!({"message_id": task.id.0}))
        .await
        .unwrap();
    assert_eq!(claimed["claimed"], json!(true));
    assert_eq!(
        claimed["claim"]["worktree_path"],
        json!(wrench_path.to_str().unwrap())
    );
    assert!(wrench_path.join("README.md").exists());

    // A simultaneous claim by another agent gets its own folder.
    let other_task = core
        .post(human, channel, "task for spanner", None)
        .await
        .unwrap();
    let other_claimed = core
        .tool(
            Scope {
                agent: spanner.id,
                channel,
                epoch: 0,
            },
            "chat_claim",
            json!({"message_id": other_task.id.0}),
        )
        .await
        .unwrap();
    assert_eq!(
        other_claimed["claim"]["worktree_path"],
        json!(spanner_path.to_str().unwrap())
    );
    assert_ne!(wrench_path, spanner_path);
    assert!(spanner_path.exists());

    // Claiming a message someone else already holds creates no
    // worktree for the latecomer.
    let third = claim_agent(&core, channel, "third").await;
    let late = core
        .tool(
            Scope {
                agent: third.id,
                channel,
                epoch: 0,
            },
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    assert_eq!(late["already_claimed"], json!(true));
    assert!(!claim_path(&root, "third", channel).exists());

    // Clean release removes the checkout but keeps the branch, and
    // leaves the other agent's worktree alone.
    let released = core
        .tool(
            scope,
            "chat_claim",
            json!({"message_id": task.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(released["changed"], json!(true));
    assert_eq!(released["worktree_removed"], json!(true));
    assert!(!wrench_path.exists());
    git(
        &root,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/heads/chaos/wrench-{}", channel.0),
        ],
    );
    assert!(spanner_path.exists());

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_with_uncommitted_work_keeps_the_worktree_and_says_so() {
    let (core, human, channel, root, data) = worktree_fixture("claim-dirty").await;
    let wrench = claim_agent(&core, channel, "wrench").await;
    let wt = claim_path(&root, "wrench", channel);
    let scope = Scope {
        agent: wrench.id,
        channel,
        epoch: 0,
    };

    let task = core.post(human, channel, "task", None).await.unwrap();
    core.tool(scope, "chat_claim", json!({"message_id": task.id.0}))
        .await
        .unwrap();
    assert!(wt.exists());

    std::fs::write(wt.join("scratch.txt"), "mine\n").unwrap();
    let released = core
        .tool(
            scope,
            "chat_claim",
            json!({"message_id": task.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(released["changed"], json!(true));
    assert_eq!(released["worktree_removed"], json!(false));
    let note = released["worktree_note"].as_str().unwrap();
    assert!(note.contains("kept"), "note was: {note}");
    assert!(note.contains("uncommitted"), "note was: {note}");
    assert!(wt.join("scratch.txt").exists(), "dirty worktree is kept");

    // Tidy up, claim again (same worktree reused), release clean.
    std::fs::remove_file(wt.join("scratch.txt")).unwrap();
    let task2 = core.post(human, channel, "task 2", None).await.unwrap();
    let claimed2 = core
        .tool(scope, "chat_claim", json!({"message_id": task2.id.0}))
        .await
        .unwrap();
    assert_eq!(
        claimed2["claim"]["worktree_path"],
        json!(wt.to_str().unwrap())
    );
    let released2 = core
        .tool(
            scope,
            "chat_claim",
            json!({"message_id": task2.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(released2["worktree_removed"], json!(true));
    assert!(!wt.exists());

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_one_of_two_claims_keeps_the_worktree() {
    let (core, human, channel, root, data) = worktree_fixture("claim-multi").await;
    let wrench = claim_agent(&core, channel, "wrench").await;
    let wt = claim_path(&root, "wrench", channel);
    let scope = Scope {
        agent: wrench.id,
        channel,
        epoch: 0,
    };

    let first = core.post(human, channel, "first", None).await.unwrap();
    let second = core.post(human, channel, "second", None).await.unwrap();
    for task in [&first, &second] {
        let claimed = core
            .tool(scope, "chat_claim", json!({"message_id": task.id.0}))
            .await
            .unwrap();
        assert_eq!(
            claimed["claim"]["worktree_path"],
            json!(wt.to_str().unwrap()),
            "both claims share the agent's one worktree"
        );
    }

    let released = core
        .tool(
            scope,
            "chat_claim",
            json!({"message_id": first.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(released["worktree_removed"], json!(false));
    let note = released["worktree_note"].as_str().unwrap();
    assert!(note.contains("other claims"), "note was: {note}");
    assert!(wt.exists());

    let released = core
        .tool(
            scope,
            "chat_claim",
            json!({"message_id": second.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(released["worktree_removed"], json!(true));
    assert!(!wt.exists());

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_in_a_non_git_folder_degrades_to_the_folder() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("cc-strm1078-nongit-root-{nanos}"));
    let data = std::env::temp_dir().join(format!("cc-strm1078-nongit-data-{nanos}"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("README.md"), "hello\n").unwrap();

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
    let human = core.human("hx", "Hx", channel).await.unwrap();
    let wrench = claim_agent(&core, channel, "wrench").await;

    let task = core.post(human.id, channel, "task", None).await.unwrap();
    let claimed = core
        .tool(
            Scope {
                agent: wrench.id,
                channel,
                epoch: 0,
            },
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    assert_eq!(claimed["claimed"], json!(true));
    assert!(
        claimed["claim"]["worktree_path"].is_null(),
        "no worktree path on a degraded claim: {claimed}"
    );
    let note = claimed["worktree_note"].as_str().unwrap();
    assert!(note.contains("not a git repository"), "note was: {note}");
    assert!(
        !root.join(".chaos").join("worktrees").exists(),
        "no worktree was started in a non-git folder"
    );

    let released = core
        .tool(
            Scope {
                agent: wrench.id,
                channel,
                epoch: 0,
            },
            "chat_claim",
            json!({"message_id": task.id.0, "remove": true}),
        )
        .await
        .unwrap();
    assert_eq!(released["changed"], json!(true));
    assert_eq!(released["worktree_removed"], json!(false));

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_in_a_repo_with_no_commits_degrades_to_the_folder() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("cc-strm1078-unborn-root-{nanos}"));
    let data = std::env::temp_dir().join(format!("cc-strm1078-unborn-data-{nanos}"));
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("README.md"), "hello\n").unwrap();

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
    let human = core.human("hx", "Hx", channel).await.unwrap();
    let wrench = claim_agent(&core, channel, "wrench").await;

    // An unborn HEAD has no commit to branch a worktree from: the
    // claim still lands, degraded to the folder with a note.
    let task = core.post(human.id, channel, "task", None).await.unwrap();
    let claimed = core
        .tool(
            Scope {
                agent: wrench.id,
                channel,
                epoch: 0,
            },
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    assert_eq!(claimed["claimed"], json!(true));
    assert!(
        claimed["claim"]["worktree_path"].is_null(),
        "no worktree path on a degraded claim: {claimed}"
    );
    let note = claimed["worktree_note"].as_str().unwrap();
    assert!(note.contains("no commits yet"), "note was: {note}");
    assert!(
        !root.join(".chaos").join("worktrees").exists(),
        "no worktree was started without a commit to branch from"
    );

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_without_a_project_folder_degrades_too() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", script(json!({"turns": []}))).await;
    activate_agent(&h.core, bot.id).await;
    let task = h.core.post(h.hx.id, h.main, "task", None).await.unwrap();
    let claimed = h
        .core
        .tool(
            Scope {
                agent: bot.id,
                channel: h.main,
                epoch: 0,
            },
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap();
    assert_eq!(claimed["claimed"], json!(true));
    assert!(claimed["claim"]["worktree_path"].is_null());
    let note = claimed["worktree_note"].as_str().unwrap();
    assert!(note.contains("no folder"), "note was: {note}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_session_claim_does_not_start_git() {
    let (core, human, channel, root, data) = worktree_fixture("claim-stale-epoch").await;
    let wrench = claim_agent(&core, channel, "wrench").await;
    let task = core.post(human, channel, "task", None).await.unwrap();
    let err = core
        .tool(
            Scope {
                agent: wrench.id,
                channel,
                epoch: 999,
            },
            "chat_claim",
            json!({"message_id": task.id.0}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("session closed"), "error was: {err}");
    assert!(
        !claim_path(&root, "wrench", channel).exists(),
        "a stale session must not start git"
    );
    assert!(
        core.open_claims(channel).await.unwrap().is_empty(),
        "a stale session must not place the claim either"
    );

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&data);
}
