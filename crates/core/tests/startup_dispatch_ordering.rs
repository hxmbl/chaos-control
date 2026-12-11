mod common;

use std::{sync::Arc, time::Duration};

use chaos_core::{
    acp::{AcpAdapter, FnTransport},
    fake::{self, FakeAgent, Script},
    host::{AgentSpec, Core, HostConfig, ManualClock},
    lifecycle::LifecycleState,
    reaction::PingAnswers,
    types::ProjectId,
};

fn adapter(label: &str, agent: FakeAgent) -> Arc<AcpAdapter> {
    let f = agent.clone();
    Arc::new(AcpAdapter::new(Arc::new(FnTransport(
        format!("fake:{label}"),
        move || fake::in_process(f.clone()),
    ))))
}

fn spec(label: &str, agent: FakeAgent) -> AgentSpec {
    AgentSpec {
        handle: label.into(),
        name: label.into(),
        adapter: adapter(label, agent),
        cwd: Some(std::env::temp_dir()),
        ping_answers: None,
    }
}

async fn wait_for_prompt(agent: &FakeAgent, n: usize) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let prompts = agent.observed.lock().unwrap().prompts.clone();
        if prompts.len() >= n || tokio::time::Instant::now() > deadline {
            return prompts;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovered_dispatches_wait_for_the_agent_roster() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cc-startup-dispatch-{nanos}"));
    let _ = std::fs::remove_dir_all(&dir);
    let config = || HostConfig {
        db: Some(dir.clone()),
        ..HostConfig::default()
    };

    let (core, _events) = Core::start(config(), ManualClock::new(common::T0))
        .await
        .unwrap();
    let main = common::main_channel(&core).await.id;
    core.set_roster_ready(false).await.unwrap();
    let hx = core.human("hx", "Hx", main).await.unwrap();
    let agent = FakeAgent::new(Script::default());
    let bot = core.add_agent(spec("bot", agent), main).await.unwrap();
    let member = bot.id;
    core.set_agent_lifecycle(member, LifecycleState::Active, false)
        .await
        .unwrap();
    core.post(hx.id, main, "@bot recovered work", None)
        .await
        .unwrap();

    let dispatched = core
        .with_engine(move |e, _| e.store().in_flight_batch(member, main))
        .await
        .unwrap()
        .unwrap()
        .expect("a recovered turn was dispatched");
    assert_eq!(dispatched.attempts, 1);
    core.shutdown().await;

    let (restarted, _events) = Core::start(config(), ManualClock::new(common::T0 + 1))
        .await
        .unwrap();
    restarted.set_roster_ready(false).await.unwrap();
    // Mimic startup touching core before agents are registered.
    restarted.with_engine(|_, _| ()).await.unwrap();

    // Registration turns answer reactions off for this agent; the held
    // prompt was composed before that and must be refreshed on release.
    let recovered_prompts = FakeAgent::new(Script::default());
    let probe = recovered_prompts.clone();
    let mut plain = spec("bot", recovered_prompts);
    plain.ping_answers = Some(PingAnswers::Only(Vec::new()));
    restarted.add_agent(plain, main).await.unwrap();
    assert!(
        probe.observed.lock().unwrap().prompts.is_empty(),
        "nothing is dispatched before roster readiness"
    );

    restarted.set_roster_ready(true).await.unwrap();
    let prompts = wait_for_prompt(&probe, 1).await;
    assert!(
        prompts.iter().any(|p| p.contains("@bot recovered work")),
        "recovered dispatch was delivered once, got {prompts:#?}"
    );
    assert!(
        prompts
            .iter()
            .any(|p| p.contains("reactions don't answer pings here")),
        "released prompt reflects the registered ping answers, got {prompts:#?}"
    );
    assert!(
        !prompts.iter().any(|p| p.contains("react with chat_react")),
        "released prompt must not advertise answer reactions, got {prompts:#?}"
    );

    restarted.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_dispatch_is_retried_when_the_batch_read_fails_at_release() {
    let (core, _events) = Core::start(HostConfig::default(), ManualClock::new(common::T0))
        .await
        .unwrap();
    let main = common::main_channel(&core).await.id;
    core.set_roster_ready(false).await.unwrap();
    let hx = core.human("hx", "Hx", main).await.unwrap();
    let agent = FakeAgent::new(Script::default());
    let probe = agent.clone();
    let bot = core.add_agent(spec("bot", agent), main).await.unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    core.post(hx.id, main, "@bot revalidate me", None)
        .await
        .unwrap();

    // Hide the batches table so the release-time batch read fails.
    let project = common::project_id();
    let hidden = project.clone();
    core.with_engine(move |e, _| {
        e.store_mut()
            .project_agents_mut(&hidden)
            .unwrap()
            .execute_batch("ALTER TABLE batches RENAME TO batches_hidden")
            .unwrap();
    })
    .await
    .unwrap();

    core.set_roster_ready(true).await.unwrap();
    // Release does not wait for session opening or delivery, so keep the
    // table hidden long enough for a wrongly released dispatch (and the first
    // two revalidations, at 250ms and 500ms) to reach the agent.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(
        core.held_dispatch_count().await.unwrap(),
        1,
        "a dispatch whose batch cannot be read stays held"
    );
    assert!(
        probe.observed.lock().unwrap().prompts.is_empty(),
        "a dispatch whose batch cannot be read must stay held, not be delivered"
    );

    // Once reads work again, the scheduled revalidation releases it.
    core.with_engine(move |e, _| {
        e.store_mut()
            .project_agents_mut(&project)
            .unwrap()
            .execute_batch("ALTER TABLE batches_hidden RENAME TO batches")
            .unwrap();
    })
    .await
    .unwrap();

    let prompts = wait_for_prompt(&probe, 1).await;
    assert!(
        prompts.iter().any(|p| p.contains("revalidate me")),
        "the held dispatch is delivered after the read succeeds again, got {prompts:#?}"
    );
    assert_eq!(prompts.len(), 1, "delivered exactly once, got {prompts:#?}");
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_dispatch_waits_for_a_wake_when_the_agent_fell_asleep() {
    let (core, _events) = Core::start(HostConfig::default(), ManualClock::new(common::T0))
        .await
        .unwrap();
    let main = common::main_channel(&core).await.id;
    core.set_roster_ready(false).await.unwrap();
    let hx = core.human("hx", "Hx", main).await.unwrap();
    let agent = FakeAgent::new(Script::default());
    let probe = agent.clone();
    let bot = core.add_agent(spec("bot", agent), main).await.unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    core.post(hx.id, main, "@bot after the nap", None)
        .await
        .unwrap();

    // Put to sleep while the dispatch is held: release must not deliver it.
    core.set_agent_lifecycle(bot.id, LifecycleState::Sleeping, true)
        .await
        .unwrap();
    core.set_roster_ready(true).await.unwrap();
    // The release ran in the actor before set_roster_ready replied, so the
    // dispatch is either still held or already handed to a session.
    assert_eq!(
        core.held_dispatch_count().await.unwrap(),
        1,
        "a sleeping agent's dispatch stays held at release"
    );
    assert!(
        probe.observed.lock().unwrap().prompts.is_empty(),
        "a sleeping agent must not receive a held dispatch"
    );

    // A ping wakes the agent (engine-side, not a Core lifecycle call) and
    // releases the held dispatch, once.
    core.post(hx.id, main, "@bot wake up", None).await.unwrap();
    let prompts = wait_for_prompt(&probe, 1).await;
    // The ping's own batch follows once the held turn ends, so only the first
    // prompt is the held one.
    assert!(
        prompts.first().is_some_and(|p| p.contains("after the nap")),
        "the held dispatch is delivered first after the wake, got {prompts:#?}"
    );
    assert_eq!(core.held_dispatch_count().await.unwrap(), 0);
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_while_the_roster_is_not_ready_releases_at_the_next_release() {
    let (core, _events) = Core::start(HostConfig::default(), ManualClock::new(common::T0))
        .await
        .unwrap();
    let main = common::main_channel(&core).await.id;
    core.set_roster_ready(false).await.unwrap();
    let hx = core.human("hx", "Hx", main).await.unwrap();
    let agent = FakeAgent::new(Script::default());
    let probe = agent.clone();
    let bot = core.add_agent(spec("bot", agent), main).await.unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    core.post(hx.id, main, "@bot parked", None).await.unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Sleeping, true)
        .await
        .unwrap();
    core.set_roster_ready(true).await.unwrap();
    assert_eq!(core.held_dispatch_count().await.unwrap(), 1);

    // Wake while the roster is held again: nothing is released yet...
    core.set_roster_ready(false).await.unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    assert_eq!(core.held_dispatch_count().await.unwrap(), 1);
    assert!(probe.observed.lock().unwrap().prompts.is_empty());

    // ...and the release itself delivers it.
    core.set_roster_ready(true).await.unwrap();
    assert_eq!(core.held_dispatch_count().await.unwrap(), 0);
    let prompts = wait_for_prompt(&probe, 1).await;
    assert!(
        prompts.first().is_some_and(|p| p.contains("parked")),
        "the parked dispatch is delivered at release, got {prompts:#?}"
    );
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_dispatches_are_dropped_for_a_member_removed_from_that_project() {
    let (core, _events) = Core::start(HostConfig::default(), ManualClock::new(common::T0))
        .await
        .unwrap();
    let main = common::main_channel(&core).await.id;
    let other = ProjectId::parse("5f0c9d1a-7b2e-4e8f-a1c3-9d8e7f6a5b4c").unwrap();
    core.ensure_project(other.clone(), "Other", None)
        .await
        .unwrap();
    let other_main = core.channel(&other, "main").await.unwrap().id;

    let hx = core.human("hx", "Hx", main).await.unwrap();
    core.join_project(&other, hx.id).await.unwrap();
    core.join(hx.id, other_main).await.unwrap();
    let agent = FakeAgent::new(Script::default());
    let probe = agent.clone();
    let bot = core.add_agent(spec("bot", agent), main).await.unwrap();
    core.join_project(&other, bot.id).await.unwrap();
    core.join(bot.id, other_main).await.unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();

    core.set_roster_ready(false).await.unwrap();
    core.post(hx.id, main, "@bot work in the first project", None)
        .await
        .unwrap();
    core.post(hx.id, other_main, "@bot work in the other project", None)
        .await
        .unwrap();
    core.remove_member(&common::project_id(), bot.id)
        .await
        .unwrap();
    core.set_roster_ready(true).await.unwrap();

    let prompts = wait_for_prompt(&probe, 1).await;
    assert!(
        prompts
            .iter()
            .any(|p| p.contains("work in the other project")),
        "work in a project the member still belongs to is delivered, got {prompts:#?}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let prompts = probe.observed.lock().unwrap().prompts.clone();
    assert!(
        !prompts
            .iter()
            .any(|p| p.contains("work in the first project")),
        "held work is not replayed to a member removed from that project, got {prompts:#?}"
    );
    core.shutdown().await;
}
