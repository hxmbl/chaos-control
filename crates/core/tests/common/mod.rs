//! Replay harness: the real engine, store, host, ACP adapter and chat MCP server
//! (over real localhost HTTP), with only the agent transport (an in-memory line
//! transport to the scripted fake agent) and the clock faked.

#![allow(dead_code)]

use std::{collections::HashMap, sync::Arc, time::Duration};

use chaos_core::{
    acp::{AcpAdapter, FnTransport},
    engine::CoreEvent,
    fake::{self, FakeAgent, Script},
    host::{AgentSpec, Core, HostConfig, ManualClock},
    lifecycle::LifecycleState,
    mcp::Scope,
    store,
    types::*,
};
use serde_json::Value;
use tokio::sync::mpsc;

/// Runs a chat tool and resolves any approval request it raises with "once".
/// For tests whose subject is not the STRM-923 gate itself.
pub async fn tool_approved_on(
    core: &Core,
    events: &mut mpsc::UnboundedReceiver<CoreEvent>,
    seen: &mut Vec<CoreEvent>,
    scope: Scope,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    let fut = core.tool(scope, name, args);
    tokio::pin!(fut);
    loop {
        tokio::select! {
            res = &mut fut => return res,
            event = events.recv() => match event {
                Some(CoreEvent::ApprovalRequested(request)) => {
                    core.resolve_approval(&request.cc_request_id, "once")
                        .expect("resolve tool approval");
                }
                Some(event) => seen.push(event),
                None => return fut.await,
            },
        }
    }
}

/// Activate an agent explicitly in tests whose subject is delivery, not
/// lifecycle. New agents start globally Sleeping (STRM-670).
pub async fn activate_agent(core: &Core, member: MemberId) {
    core.set_agent_lifecycle(member, LifecycleState::Active, false)
        .await
        .unwrap();
}

pub struct Harness {
    pub core: Core,
    pub events: mpsc::UnboundedReceiver<CoreEvent>,
    pub seen: Vec<CoreEvent>,
    pub clock: Arc<ManualClock>,
    pub main: ChannelId,
    pub hx: Member,
    pub agents: HashMap<String, (Member, FakeAgent, Arc<AcpAdapter>)>,
}

pub const T0: Millis = 1_000_000;

/// The project every harness runs in.
pub const PROJECT: &str = "0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59";

pub fn project_id() -> ProjectId {
    ProjectId::parse(PROJECT).unwrap()
}

/// The test project's #main (project created if new).
pub async fn main_channel(core: &Core) -> Channel {
    core.ensure_project(project_id(), "Test", None)
        .await
        .unwrap();
    core.channel(&project_id(), "main").await.unwrap()
}

impl Harness {
    pub async fn new() -> Self {
        Self::new_with_config(HostConfig::default()).await
    }

    pub async fn new_with_config(config: HostConfig) -> Self {
        let clock = ManualClock::new(T0);
        let (core, events) = Core::start(config, clock.clone())
            .await
            .expect("core starts");
        let main = main_channel(&core).await.id;
        let hx = core.human("hx", "Hx", main).await.unwrap();
        Harness {
            core,
            events,
            seen: Vec::new(),
            clock,
            main,
            hx,
            agents: HashMap::new(),
        }
    }

    pub async fn agent(&mut self, handle: &str, script: Script) -> Member {
        self.agent_with(handle, script, None).await
    }

    /// An agent with its own list of reactions that answer a ping (as
    /// `ping_answer_reactions` in `agents.json`).
    pub async fn agent_answering(
        &mut self,
        handle: &str,
        script: Script,
        answers: &[&str],
    ) -> Member {
        let answers = chaos_core::reaction::PingAnswers::parse(answers).expect("valid list");
        self.agent_with(handle, script, Some(answers)).await
    }

    pub async fn agent_with(
        &mut self,
        handle: &str,
        script: Script,
        ping_answers: Option<chaos_core::reaction::PingAnswers>,
    ) -> Member {
        let fake = FakeAgent::new(script);
        let f = fake.clone();
        let adapter = Arc::new(
            AcpAdapter::new(Arc::new(FnTransport(format!("fake:{handle}"), move || {
                fake::in_process(f.clone())
            })))
            .harness("codex"),
        );
        let member = self
            .core
            .add_agent(
                AgentSpec {
                    handle: handle.into(),
                    name: handle.into(),
                    adapter: adapter.clone(),
                    cwd: Some(std::env::temp_dir()),
                    ping_answers,
                },
                self.main,
            )
            .await
            .unwrap();
        // New agents start globally Sleeping (STRM-670). These tests are about
        // delivery, not activation, so wake the agent explicitly here.
        self.core
            .set_agent_lifecycle(member.id, LifecycleState::Active, false)
            .await
            .unwrap();
        self.agents
            .insert(handle.into(), (member.clone(), fake, adapter));
        member
    }

    pub fn fake(&self, handle: &str) -> &FakeAgent {
        &self.agents[handle].1
    }

    pub fn id(&self, handle: &str) -> MemberId {
        self.agents[handle].0.id
    }

    pub fn prompts(&self, handle: &str) -> Vec<String> {
        self.fake(handle).observed.lock().unwrap().prompts.clone()
    }

    /// Waits (real time, bounded) until the fake agent has seen `n` prompts.
    /// A dispatch is recorded before the session opens, so the prompt lands later.
    pub async fn wait_prompts(&self, handle: &str, n: usize) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let prompts = self.prompts(handle);
            if prompts.len() >= n || tokio::time::Instant::now() > deadline {
                return prompts;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn say(&self, body: &str) -> Message {
        self.core
            .post(self.hx.id, self.main, body, None)
            .await
            .unwrap()
    }

    pub async fn say_reply(&self, body: &str, to: MessageId) -> Message {
        self.core
            .post(self.hx.id, self.main, body, Some(to))
            .await
            .unwrap()
    }

    /// Runs a chat tool and auto-approves any approval request it raises.
    pub async fn tool_approved(
        &mut self,
        scope: Scope,
        name: &str,
        args: Value,
    ) -> Result<Value, String> {
        let Harness {
            core, events, seen, ..
        } = self;
        tool_approved_on(core, events, seen, scope, name, args).await
    }

    /// Waits (real time, bounded) for an event matching `pred`, in order.
    pub async fn wait_for(&mut self, what: &str, pred: impl Fn(&CoreEvent) -> bool) -> CoreEvent {
        if let Some(e) = self.seen.iter().find(|e| pred(e)) {
            let e = e.clone();
            self.seen.retain(|x| *x != e);
            return e;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            match tokio::time::timeout_at(deadline, self.events.recv()).await {
                Ok(Some(e)) if pred(&e) => return e,
                Ok(Some(e)) => self.seen.push(e),
                Ok(None) => panic!("core stopped while waiting for {what}"),
                Err(_) => panic!(
                    "timed out waiting for {what}; events so far: {:#?}",
                    self.seen
                ),
            }
        }
    }

    /// Moves every event already emitted into `seen` without waiting.
    pub fn drain(&mut self) {
        while let Ok(e) = self.events.try_recv() {
            self.seen.push(e);
        }
    }

    /// Waits for a message by `author` (None = system).
    pub async fn wait_message(&mut self, what: &str, author: Option<MemberId>) -> Message {
        match self
            .wait_for(
                what,
                |e| matches!(e, CoreEvent::Message(m) if m.author == author),
            )
            .await
        {
            CoreEvent::Message(m) => m,
            _ => unreachable!(),
        }
    }

    /// Polls until `pred` holds over the engine (real time, bounded).
    pub async fn until(
        &self,
        what: &str,
        pred: impl Fn(&rusqlite::Connection) -> bool + Send + Sync + Clone + 'static,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let p = pred.clone();
            let ok = self
                .core
                .with_engine(move |e, _| {
                    let try_p = |c: &rusqlite::Connection| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p(c)))
                            .unwrap_or(false)
                    };
                    if try_p(e.conn()) {
                        return true;
                    }
                    for proj in e.store().projects().unwrap_or_default() {
                        if let Ok(ws) = e.store().project_workspace(&proj.id)
                            && try_p(ws)
                        {
                            return true;
                        }
                        if let Ok(ag) = e.store().project_agents(&proj.id)
                            && try_p(ag)
                        {
                            return true;
                        }
                    }
                    false
                })
                .await
                .unwrap();
            if ok {
                return;
            }
            if tokio::time::Instant::now() > deadline {
                panic!("timed out waiting until {what}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Lets in-flight work run without advancing the fake clock.
    pub async fn quiesce(&self) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = self.core.with_engine(|_, _| ()).await;
    }

    /// Advances the fake clock and gives the actor a moment to react.
    pub async fn advance(&self, ms: Millis) {
        self.clock.advance(ms);
        self.quiesce().await;
    }

    pub async fn history(&self) -> Vec<Message> {
        self.core.history(self.main, 1000).await.unwrap()
    }

    pub async fn by(&self, author: MemberId) -> Vec<Message> {
        self.history()
            .await
            .into_iter()
            .filter(|m| m.author == Some(author))
            .collect()
    }

    pub async fn obligation(&self, agent: MemberId, message: MessageId) -> Option<ObligationState> {
        let main = self.main;
        self.core
            .with_engine(move |e, _| {
                let project = e.store().project_for_channel(main).unwrap();
                let ag = e.store().project_agents(&project).unwrap();
                store::obligation_state(
                    ag,
                    TriggerId {
                        agent,
                        channel: main,
                        message,
                    },
                )
                .unwrap()
            })
            .await
            .unwrap()
    }

    pub async fn count(&self, sql: &'static str) -> i64 {
        self.core
            .with_engine(move |e, _| {
                // Try core DB first, then project DBs (batches/messages/channels live in project DBs).
                if let Ok(v) = e.conn().query_row(sql, [], |r| r.get::<_, i64>(0)) {
                    return v;
                }
                for proj in e.store().projects().unwrap_or_default() {
                    if let Ok(ws) = e.store().project_workspace(&proj.id)
                        && let Ok(v) = ws.query_row(sql, [], |r| r.get::<_, i64>(0))
                    {
                        return v;
                    }
                    if let Ok(ag) = e.store().project_agents(&proj.id)
                        && let Ok(v) = ag.query_row(sql, [], |r| r.get::<_, i64>(0))
                    {
                        return v;
                    }
                }
                panic!("count query failed: {sql}");
            })
            .await
            .unwrap()
    }
}

pub fn script(json: serde_json::Value) -> Script {
    serde_json::from_value(json).expect("valid script")
}

/// A reply through `chat_send` to the owed trigger.
pub fn send_reply(body: &str) -> serde_json::Value {
    serde_json::json!({"mcp": {"tool": "chat_send", "args": {
        "body": body, "reply_to": "$TRIGGER", "client_request_id": "req-$N"}}})
}
