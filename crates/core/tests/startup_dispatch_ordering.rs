mod common;

use std::{sync::Arc, time::Duration};

use chaos_core::{
    acp::{AcpAdapter, FnTransport},
    fake::{self, FakeAgent, Script},
    host::{AgentSpec, Core, HostConfig, ManualClock},
    lifecycle::LifecycleState,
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

    let recovered_prompts = FakeAgent::new(Script::default());
    let probe = recovered_prompts.clone();
    restarted
        .add_agent(spec("bot", recovered_prompts), main)
        .await
        .unwrap();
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

    restarted.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
