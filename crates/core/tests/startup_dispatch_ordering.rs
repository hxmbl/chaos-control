mod common;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use chaos_core::{
    acp::{AcpAdapter, FnTransport},
    fake::{self, FakeAgent, Script, Step, Turn},
    host::{AgentSpec, Core, HostConfig, ManualClock},
    lifecycle::LifecycleState,
    policy::Policy,
    reaction::PingAnswers,
    types::{ChannelId, MemberId, ProjectId},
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

/// A fake whose turns wait on a gate nobody opens, so a dispatched batch stays
/// in flight until shutdown instead of settling on `end_turn`.
fn held_turns() -> FakeAgent {
    FakeAgent::new(Script {
        turns: vec![Turn {
            steps: vec![Step::Gate("never".into())],
            stop: None,
        }],
        ..Script::default()
    })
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

fn temp_db(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cc-startup-{tag}-{nanos}"));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn config(dir: &Path) -> HostConfig {
    HostConfig {
        db: Some(dir.to_path_buf()),
        ..HostConfig::default()
    }
}

/// The chat a test works in, and who is in it.
struct Room {
    main: ChannelId,
    hx: MemberId,
    bot: MemberId,
}

/// Starts a core on `dir` with `hx` and an active `bot` whose turns never end.
async fn first_run(dir: &Path) -> (Core, Room) {
    let (core, _events) = Core::start(config(dir), ManualClock::new(common::T0))
        .await
        .unwrap();
    let main = common::main_channel(&core).await.id;
    let hx = core.human("hx", "Hx", main).await.unwrap();
    let bot = core
        .add_agent(spec("bot", held_turns()), main)
        .await
        .unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    (
        core,
        Room {
            main,
            hx: hx.id,
            bot: bot.id,
        },
    )
}

async fn assert_in_flight(core: &Core, bot: MemberId, channel: ChannelId) {
    let dispatched = core
        .with_engine(move |e, _| e.store().in_flight_batch(bot, channel))
        .await
        .unwrap()
        .unwrap()
        .expect("a turn is in flight");
    assert_eq!(dispatched.attempts, 1);
}

/// Restarts on `dir`: recovery runs before any agent is registered, so its
/// dispatches wait for the roster. Nothing else touches core first, so the
/// next command (often `add_agent`) is the first one the actor handles.
async fn restart(dir: &Path) -> Core {
    let (restarted, _events) = Core::start(config(dir), ManualClock::new(common::T0 + 1))
        .await
        .unwrap();
    restarted
}

/// An adapter whose sessions never finish opening, standing in for a
/// provisional registration that is replaced while its session is opening.
struct NeverOpens {
    opens: Arc<std::sync::atomic::AtomicUsize>,
}

impl chaos_core::adapter::AgentAdapter for NeverOpens {
    fn describe(&self) -> String {
        "never opens".into()
    }

    fn probe(&self) -> futures::future::BoxFuture<'_, chaos_core::adapter::Probe> {
        Box::pin(async { chaos_core::adapter::Probe::Plausible })
    }

    fn open(
        &self,
        _req: chaos_core::adapter::OpenSession,
    ) -> futures::future::BoxFuture<
        '_,
        Result<Arc<dyn chaos_core::adapter::AgentSession>, chaos_core::adapter::AgentError>,
    > {
        self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(futures::future::pending())
    }
}

/// Starts a fresh core (still in its startup window: nobody has called
/// `roster_ready`) with `hx` and `bot` registered on `first`.
async fn fresh_start(
    dir: &Path,
    first: Arc<dyn chaos_core::adapter::AgentAdapter>,
) -> (Core, Room) {
    let (core, _events) = Core::start(config(dir), ManualClock::new(common::T0))
        .await
        .unwrap();
    let main = common::main_channel(&core).await.id;
    let hx = core.human("hx", "Hx", main).await.unwrap();
    let bot = core
        .add_agent(
            AgentSpec {
                adapter: first,
                ..spec("bot", FakeAgent::new(Script::default()))
            },
            main,
        )
        .await
        .unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    (
        core,
        Room {
            main,
            hx: hx.id,
            bot: bot.id,
        },
    )
}

/// New work in the startup window opens a session on the agent registered
/// so far. When a later registration replaces that adapter while the session
/// is still opening, the turn moves to the new adapter (STRM-857).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_work_opening_on_a_replaced_adapter_moves_to_the_new_one() {
    let dir = temp_db("rebind-opening");
    let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (core, room) = fresh_start(
        &dir,
        Arc::new(NeverOpens {
            opens: opens.clone(),
        }),
    )
    .await;
    core.post(room.hx, room.main, "@bot during startup", None)
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while opens.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no session opened");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let agent = FakeAgent::new(Script::default());
    let probe = agent.clone();
    core.add_agent(spec("bot", agent), room.main).await.unwrap();
    let prompts = wait_for_prompt(&probe, 1).await;
    assert!(
        prompts.iter().any(|p| p.contains("during startup")),
        "the turn opens on the adapter that replaced the provisional one, got {prompts:#?}"
    );
    assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 1);
    core.roster_ready().await.unwrap();
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A session already open on the provisional adapter keeps the turn it is
/// running, but the agent's next turn opens on the adapter that replaced it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_session_on_a_replaced_adapter_is_replaced_at_the_next_turn() {
    let dir = temp_db("rebind-open");
    // The first turn waits on a gate, so it is still running when the adapter
    // is replaced and the second turn is queued behind it.
    let provisional = FakeAgent::new(Script {
        turns: vec![Turn {
            steps: vec![Step::Gate("first".into())],
            stop: None,
        }],
        ..Script::default()
    });
    let provisional_probe = provisional.clone();
    let (core, room) = fresh_start(&dir, adapter("bot", provisional)).await;
    core.post(room.hx, room.main, "@bot first turn", None)
        .await
        .unwrap();
    let prompts = wait_for_prompt(&provisional_probe, 1).await;
    assert!(
        prompts.iter().any(|p| p.contains("first turn")),
        "the first turn runs on the adapter registered so far, got {prompts:#?}"
    );

    let agent = FakeAgent::new(Script::default());
    let probe = agent.clone();
    core.add_agent(spec("bot", agent), room.main).await.unwrap();
    core.post(room.hx, room.main, "@bot second turn", None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        probe.observed.lock().unwrap().prompts.is_empty(),
        "the second turn waits for the first, which keeps running"
    );
    assert_in_flight(&core, room.bot, room.main).await;

    // The first turn finishes on its own session; only then does the next
    // turn go out, on the replacing adapter.
    provisional_probe.gates.open("first");
    let prompts = wait_for_prompt(&probe, 1).await;
    assert!(
        prompts.iter().any(|p| p.contains("second turn")),
        "the next turn opens on the replacing adapter, got {prompts:#?}"
    );
    assert_eq!(
        provisional_probe.observed.lock().unwrap().prompts.len(),
        1,
        "the replaced adapter's session gets no further turns"
    );
    core.roster_ready().await.unwrap();
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stop and check chat doesn't hand its instruction to a session that is
/// about to be replaced: the replacement would resume the work without it.
/// It reports the instruction as not delivered instead (STRM-857).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_and_check_skips_a_session_on_a_replaced_adapter() {
    let dir = temp_db("rebind-instruction");
    let provisional = FakeAgent::new(Script::default());
    let provisional_probe = provisional.clone();
    let (core, room) = fresh_start(&dir, adapter("bot", provisional)).await;
    core.post(room.hx, room.main, "@bot first turn", None)
        .await
        .unwrap();
    wait_for_prompt(&provisional_probe, 1).await;
    let replacement = FakeAgent::new(Script::default());
    core.add_agent(spec("bot", replacement), room.main)
        .await
        .unwrap();

    let outcome = core
        .stop_and_check_chat(room.bot, chaos_core::lifecycle::LifecycleScope::Global)
        .await
        .unwrap();
    assert!(
        outcome.instructed.is_empty(),
        "no instruction is claimed for a session being replaced, got {outcome:?}"
    );
    let refresh = core
        .context_refresh(room.bot, room.main)
        .await
        .unwrap()
        .expect("the refresh is recorded");
    assert!(!refresh.instruction_delivered);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !provisional_probe
            .observed
            .lock()
            .unwrap()
            .prompts
            .iter()
            .any(|p| p.contains("runtime instruction")),
        "the replaced session never gets the instruction"
    );
    core.roster_ready().await.unwrap();
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovered_dispatches_wait_for_the_agent_roster() {
    let dir = temp_db("roster");
    let (core, room) = first_run(&dir).await;
    core.post(room.hx, room.main, "@bot recovered work", None)
        .await
        .unwrap();
    assert_in_flight(&core, room.bot, room.main).await;
    core.shutdown().await;

    let restarted = restart(&dir).await;
    // Registering is the first command after the restart, and that first
    // registration is replaced before startup finishes (as a model member can
    // replace a plain agent sharing its handle): the held work must not go to
    // the adapter it replaced.
    let replaced = FakeAgent::new(Script::default());
    let replaced_probe = replaced.clone();
    restarted
        .add_agent(spec("bot", replaced), room.main)
        .await
        .unwrap();

    // Registration turns answer reactions off for this agent; the held
    // prompt was composed before that and must be refreshed on release.
    let recovered_prompts = FakeAgent::new(Script::default());
    let probe = recovered_prompts.clone();
    let mut plain = spec("bot", recovered_prompts);
    plain.ping_answers = Some(PingAnswers::Only(Vec::new()));
    restarted.add_agent(plain, room.main).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        probe.observed.lock().unwrap().prompts.is_empty(),
        "nothing recovered is dispatched before the roster is ready"
    );
    assert_eq!(restarted.held_dispatch_count().await.unwrap(), 1);

    restarted.roster_ready().await.unwrap();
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
    // STRM-1009: releasing a held dispatch recomposes its orientation
    // too (the refresh_dispatch call site), so the delivered fresh-session
    // prompt carries the policy-derived room-limits line.
    let limits = Policy::default().limits_line();
    assert!(
        prompts.iter().any(|p| p.contains(&limits)),
        "released orientation carries the room limits line `{limits}`, got {prompts:#?}"
    );
    assert!(
        replaced_probe.observed.lock().unwrap().prompts.is_empty(),
        "the replaced registration never receives the recovered work"
    );

    restarted.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_dispatch_is_retried_when_the_batch_read_fails_at_release() {
    let dir = temp_db("retry");
    let (core, room) = first_run(&dir).await;
    core.post(room.hx, room.main, "@bot revalidate me", None)
        .await
        .unwrap();
    assert_in_flight(&core, room.bot, room.main).await;
    core.shutdown().await;

    let restarted = restart(&dir).await;
    // Hide the batches table so the release-time batch read fails.
    let project = common::project_id();
    let hidden = project.clone();
    restarted
        .with_engine(move |e, _| {
            e.store_mut()
                .project_agents_mut(&hidden)
                .unwrap()
                .execute_batch("ALTER TABLE batches RENAME TO batches_hidden")
                .unwrap();
        })
        .await
        .unwrap();

    let agent = FakeAgent::new(Script::default());
    let probe = agent.clone();
    restarted
        .add_agent(spec("bot", agent), room.main)
        .await
        .unwrap();
    restarted.roster_ready().await.unwrap();
    // Release does not wait for session opening or delivery, so keep the
    // table hidden long enough for a wrongly released dispatch (and the first
    // two revalidations, at 250ms and 500ms) to reach the agent.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(
        restarted.held_dispatch_count().await.unwrap(),
        1,
        "a dispatch whose batch cannot be read stays held"
    );
    assert!(
        probe.observed.lock().unwrap().prompts.is_empty(),
        "a dispatch whose batch cannot be read must stay held, not be delivered"
    );

    // Once reads work again, the scheduled revalidation releases it.
    restarted
        .with_engine(move |e, _| {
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
    restarted.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_dispatch_waits_for_a_wake_when_the_agent_fell_asleep() {
    let dir = temp_db("asleep");
    let (core, room) = first_run(&dir).await;
    core.post(room.hx, room.main, "@bot after the nap", None)
        .await
        .unwrap();
    assert_in_flight(&core, room.bot, room.main).await;
    core.shutdown().await;

    let restarted = restart(&dir).await;
    // Put to sleep while the dispatch is held: registering must not deliver it.
    restarted
        .set_agent_lifecycle(room.bot, LifecycleState::Sleeping, true)
        .await
        .unwrap();
    let agent = FakeAgent::new(Script::default());
    let probe = agent.clone();
    restarted
        .add_agent(spec("bot", agent), room.main)
        .await
        .unwrap();
    restarted.roster_ready().await.unwrap();
    // The release ran in the actor before roster_ready replied, so the
    // dispatch is either still held or already handed to a session.
    assert_eq!(
        restarted.held_dispatch_count().await.unwrap(),
        1,
        "a sleeping agent's dispatch stays held at release"
    );
    assert!(
        probe.observed.lock().unwrap().prompts.is_empty(),
        "a sleeping agent must not receive a held dispatch"
    );

    // A ping wakes the agent (engine-side, not a Core lifecycle call) and
    // releases the held dispatch, once.
    restarted
        .post(room.hx, room.main, "@bot wake up", None)
        .await
        .unwrap();
    let prompts = wait_for_prompt(&probe, 1).await;
    // The ping's own batch follows once the held turn ends, so only the first
    // prompt is the held one.
    assert!(
        prompts.first().is_some_and(|p| p.contains("after the nap")),
        "the held dispatch is delivered first after the wake, got {prompts:#?}"
    );
    assert_eq!(restarted.held_dispatch_count().await.unwrap(), 0);
    restarted.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_dispatches_are_dropped_for_a_member_removed_from_that_project() {
    let dir = temp_db("removed");
    let (core, room) = first_run(&dir).await;
    let other = ProjectId::parse("5f0c9d1a-7b2e-4e8f-a1c3-9d8e7f6a5b4c").unwrap();
    core.ensure_project(other.clone(), "Other", None)
        .await
        .unwrap();
    let other_main = core.channel(&other, "main").await.unwrap().id;
    core.join_project(&other, room.hx).await.unwrap();
    core.join(room.hx, other_main).await.unwrap();
    core.join_project(&other, room.bot).await.unwrap();
    core.join(room.bot, other_main).await.unwrap();

    core.post(room.hx, room.main, "@bot work in the first project", None)
        .await
        .unwrap();
    core.post(room.hx, other_main, "@bot work in the other project", None)
        .await
        .unwrap();
    assert_in_flight(&core, room.bot, room.main).await;
    assert_in_flight(&core, room.bot, other_main).await;
    core.shutdown().await;

    let restarted = restart(&dir).await;
    assert_eq!(restarted.held_dispatch_count().await.unwrap(), 2);
    // Removed from the first project while its work is held, then registered
    // again for the other project only.
    restarted
        .remove_member(&common::project_id(), room.bot)
        .await
        .unwrap();
    let agent = FakeAgent::new(Script::default());
    let probe = agent.clone();
    restarted
        .add_agent(spec("bot", agent), other_main)
        .await
        .unwrap();
    restarted.roster_ready().await.unwrap();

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
    restarted.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Hides (or restores) `project`'s batches table so batch reads fail there.
async fn hide_batches(core: &Core, project: &ProjectId, hide: bool) {
    let project = project.clone();
    let sql = if hide {
        "ALTER TABLE batches RENAME TO batches_hidden"
    } else {
        "ALTER TABLE batches_hidden RENAME TO batches"
    };
    core.with_engine(move |e, _| {
        e.store_mut()
            .project_agents_mut(&project)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    })
    .await
    .unwrap();
}

/// Only one read-retry sequence runs at a time (STRM-856). Here the first
/// sequence's queue is emptied (its member left the project) while its timer
/// is still due, and then another dispatch needs a retry: it joins the pending
/// sequence instead of starting a second timer chain beside it.
#[tokio::test(start_paused = true)]
async fn held_dispatch_retries_share_one_sequence() {
    let dir = temp_db("one-sequence");
    let (core, room) = first_run(&dir).await;
    let first = common::project_id();
    let other = ProjectId::parse("5f0c9d1a-7b2e-4e8f-a1c3-9d8e7f6a5b4c").unwrap();
    core.ensure_project(other.clone(), "Other", None)
        .await
        .unwrap();
    let other_main = core.channel(&other, "main").await.unwrap().id;
    core.join_project(&other, room.hx).await.unwrap();
    core.join(room.hx, other_main).await.unwrap();
    core.join_project(&other, room.bot).await.unwrap();
    core.join(room.bot, other_main).await.unwrap();
    core.post(room.hx, room.main, "@bot first project", None)
        .await
        .unwrap();
    core.post(room.hx, other_main, "@bot other project", None)
        .await
        .unwrap();
    assert_in_flight(&core, room.bot, room.main).await;
    assert_in_flight(&core, room.bot, other_main).await;
    core.shutdown().await;

    let restarted = restart(&dir).await;
    // At release the first project's batch can't be read (a retry sequence
    // starts) and the agent is asleep, so the other project's work is parked.
    hide_batches(&restarted, &first, true).await;
    restarted
        .set_agent_lifecycle(room.bot, LifecycleState::Sleeping, true)
        .await
        .unwrap();
    restarted
        .add_agent(spec("bot", held_turns()), room.main)
        .await
        .unwrap();
    restarted.roster_ready().await.unwrap();
    assert_eq!(restarted.held_dispatch_count().await.unwrap(), 2);
    assert_eq!(restarted.revalidation_passes().await.unwrap(), 0);

    // Leaving the first project empties the retry queue; its timer is still
    // due (leaving reads that project's batches, so they come back first).
    // Then the parked dispatch's batch becomes unreadable too, so the next
    // engine command moves it to the retry queue.
    hide_batches(&restarted, &first, false).await;
    restarted.remove_member(&first, room.bot).await.unwrap();
    hide_batches(&restarted, &other, true).await;
    assert_eq!(restarted.held_dispatch_count().await.unwrap(), 1);

    // Let every backoff run out (about a minute of virtual time).
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(
        restarted.revalidation_passes().await.unwrap(),
        8,
        "one sequence of retries, not one per dispatch that needed it"
    );
    assert_eq!(restarted.held_dispatch_count().await.unwrap(), 1);

    // Exhausted means no timer is left: the next engine command starts the
    // one new sequence, whose first pass runs at once.
    hide_batches(&restarted, &other, false).await;
    assert_eq!(restarted.revalidation_passes().await.unwrap(), 9);
    restarted.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
