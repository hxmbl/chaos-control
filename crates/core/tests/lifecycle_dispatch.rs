//! Regression tests for the dispatch-gate / settle findings:
//!
//! - F1: lifecycle gates dispatch, not just trigger creation. Queued work is
//!   not pumped while the agent — or its chat membership in the target chat —
//!   is asleep, and waking re-pumps work queued while asleep.
//! - F2: a runtime control settles the batch captured before the interrupt,
//!   never a newer batch a late cancel response dispatched in the meantime.
//! - F4: a ping whose message is dropped (trigger already exists / hop limit /
//!   ping-pong damp) must not clear a user's forced chat sleep.

mod common;

use std::sync::Arc;

use chaos_core::{
    adapter::{AgentErrorKind, AgentEvent, TurnOutcome},
    engine::{Effect, Engine, PostRequest},
    lifecycle::{LifecycleState, MembershipState},
    policy::Policy,
    store::Store,
    types::*,
};
use common::*;
use serde_json::json;

fn empty_script() -> chaos_core::fake::Script {
    script(json!({"turns": []}))
}

fn ping<'a>(author: MemberId, channel: ChannelId, body: &'a str) -> PostRequest<'a> {
    PostRequest {
        author,
        channel,
        body,
        reply_to: None,
        origin: Origin::Composer,
        client_request_id: None,
    }
}

fn dispatched(effects: Vec<Effect>) -> Vec<(MemberId, ChannelId, BatchId)> {
    effects
        .into_iter()
        .filter_map(|e| match e {
            Effect::Dispatch(d) => Some((d.agent, d.channel, d.batch)),
            _ => None,
        })
        .collect()
}

/// Fresh in-memory engine: one project, #main, human `hx`, agent `bot`
/// (globally Active). Returns `(engine, hx, bot, channel)`.
fn engine() -> (Engine, Member, Member, ChannelId) {
    let mut s = Store::open_in_memory().unwrap();
    let p = ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
    s.ensure_project(&p, "Test", None, 0).unwrap();
    let ch = s.ensure_channel(&p, "main", 0).unwrap();
    let hx = s.ensure_member(MemberKind::Human, "hx", "Hx").unwrap();
    let bot = s.ensure_member(MemberKind::Agent, "bot", "Bot").unwrap();
    s.join_project(&p, hx.id, 0).unwrap();
    s.join_project(&p, bot.id, 0).unwrap();
    s.join(ch.id, &hx, 20, 0).unwrap();
    s.join(ch.id, &bot, 20, 0).unwrap();
    s.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .unwrap();
    let e = Engine::new(s, Policy::default(), 0).unwrap();
    (e, hx, bot, ch.id)
}

/// F1: work queued while active must not dispatch once the agent is
/// force-slept, even when something pumps; nothing opens a session while
/// asleep. Global sleep and per-chat sleep both gate dispatch.
#[test]
fn sleeping_agent_does_not_dispatch_queued_work() {
    let (mut e, hx, bot, ch) = engine();

    // Queue a ping without letting it dispatch, then force-sleep while queued.
    e.set_dispatch_hold(bot.id, ch, true);
    e.post(1, ping(hx.id, ch, "@bot hi")).unwrap();
    let _ = e.take_effects();
    assert!(e.store().pending_batch(bot.id, ch).unwrap().is_some());
    e.set_agent_lifecycle(bot.id, LifecycleState::Sleeping, true)
        .unwrap();
    e.set_dispatch_hold(bot.id, ch, false);

    // Pump (the tail of every control path) must be a no-op while asleep.
    e.settle_interrupted(2, bot.id, ch, Some(BatchId(999_999_999)));
    assert!(
        dispatched(e.take_effects()).is_empty(),
        "no dispatch while globally sleeping"
    );
    assert!(
        e.store().in_flight_batch(bot.id, ch).unwrap().is_none(),
        "no session opened while sleeping"
    );
    // Queued work is preserved, not dropped.
    assert!(e.store().pending_batch(bot.id, ch).unwrap().is_some());
}

/// F1: a per-chat sleeping membership blocks dispatch in that chat even when
/// the agent is globally Active.
#[test]
fn sleeping_chat_membership_does_not_dispatch_queued_work() {
    let (mut e, hx, bot, ch) = engine();

    e.set_dispatch_hold(bot.id, ch, true);
    e.post(1, ping(hx.id, ch, "@bot hi")).unwrap();
    let _ = e.take_effects();
    // Sleep the chat membership for every chat on this channel.
    let chat = e.store().chats().unwrap()[0].id;
    e.set_chat_membership_lifecycle(chat, bot.id, MembershipState::Sleeping, true)
        .unwrap();
    e.set_dispatch_hold(bot.id, ch, false);

    e.settle_interrupted(2, bot.id, ch, Some(BatchId(999_999_999)));
    assert!(dispatched(e.take_effects()).is_empty());
    assert!(e.store().in_flight_batch(bot.id, ch).unwrap().is_none());
    assert!(e.store().pending_batch(bot.id, ch).unwrap().is_some());
}

/// F1: activating re-pumps work queued while the agent was asleep.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waking_repumps_work_queued_while_asleep() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", empty_script()).await;
    let main = h.main;

    // Queue a ping while dispatch is held, then force-sleep; nothing runs.
    h.core
        .with_engine(move |e, now| {
            e.set_dispatch_hold(bot.id, main, true);
            let _ = e.post(
                now,
                PostRequest {
                    author: h.hx.id,
                    channel: main,
                    body: "@bot hi",
                    reply_to: None,
                    origin: Origin::Composer,
                    client_request_id: None,
                },
            );
            e.set_agent_lifecycle(bot.id, LifecycleState::Sleeping, true)
                .unwrap();
            e.set_dispatch_hold(bot.id, main, false);
        })
        .await
        .unwrap();
    h.quiesce().await;
    assert!(
        h.prompts("bot").is_empty(),
        "nothing dispatches while asleep"
    );

    // Global activation wakes + re-pumps the queued ping.
    h.core
        .set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    h.quiesce().await;
    assert_eq!(h.prompts("bot").len(), 1, "activation re-pumps queued work");
}

/// F2: a runtime control settles the batch captured before the interrupt —
/// never a newer batch that a late cancel response pumped in meanwhile.
#[test]
fn settle_interrupted_settles_the_captured_batch_not_in_flight() {
    let (mut e, hx, bot, ch) = engine();

    // A starts; a second ping queues B behind it; then A's late TurnEnded
    // settles A and pumps B in flight.
    e.post(1, ping(hx.id, ch, "@bot first")).unwrap();
    let a = e
        .store()
        .in_flight_batch(bot.id, ch)
        .unwrap()
        .expect("A in flight");
    e.post(2, ping(hx.id, ch, "@bot second")).unwrap();
    let _ = e.take_effects();
    e.agent_event(
        3,
        bot.id,
        ch,
        AgentEvent::TurnEnded {
            turn: a.id,
            outcome: TurnOutcome::Completed,
            final_text: Arc::from(""),
        },
    );
    let _ = e.take_effects();
    let b = e
        .store()
        .in_flight_batch(bot.id, ch)
        .unwrap()
        .expect("B pumped in after A settled");
    assert_ne!(a.id, b.id);

    // The runtime control carries A (captured before the interrupt); the late
    // response already settled A. B must not be force-cancelled.
    e.settle_interrupted(4, bot.id, ch, Some(a.id));
    let _ = e.take_effects();
    let still = e
        .store()
        .in_flight_batch(bot.id, ch)
        .unwrap()
        .expect("B still in flight");
    assert_eq!(still.id, b.id, "the newer batch is not destroyed");
}

/// F2: nothing was in flight when the interrupt started → settle nothing,
/// even if something is in flight now.
#[test]
fn settle_interrupted_with_no_captured_batch_settles_nothing() {
    let (mut e, hx, bot, ch) = engine();
    e.post(1, ping(hx.id, ch, "@bot hi")).unwrap();
    let _ = e.take_effects();
    let in_flight = e.store().in_flight_batch(bot.id, ch).unwrap().unwrap();

    e.settle_interrupted(2, bot.id, ch, None);
    let _ = e.take_effects();
    assert_eq!(
        e.store().in_flight_batch(bot.id, ch).unwrap().unwrap().id,
        in_flight.id,
        "None captured batch settles nothing"
    );
}

/// F4: a ping whose trigger is dropped (already exists / hop limit / damp)
/// must not clear a user's forced chat sleep.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_ping_does_not_clear_forced_chat_sleep() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", empty_script()).await;
    let chat = h.core.chats().await.unwrap()[0].id;

    // A ping that does create a trigger (and wakes a sleeping membership).
    let posted = h.core.post(h.hx.id, h.main, "@bot hi", None).await.unwrap();
    h.quiesce().await;

    // User force-sleeps the chat membership afterwards.
    h.core
        .set_chat_membership_lifecycle(chat, bot.id, MembershipState::Sleeping, true)
        .await
        .unwrap();

    // Retriggering the same message pings the agent but is dropped because
    // the trigger already exists; the forced sleep must survive.
    h.core.retrigger(posted.id).await.unwrap();
    h.quiesce().await;

    assert!(
        h.core
            .chat_membership_forced_sleep(chat, bot.id)
            .await
            .unwrap(),
        "a dropped ping must not clear forced chat sleep"
    );
    assert_eq!(
        h.core
            .chat_membership_lifecycle(chat, bot.id)
            .await
            .unwrap(),
        MembershipState::Sleeping
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retriggered_explicit_ping_explains_no_additional_wake() {
    let mut h = Harness::new().await;
    let bot = h.agent("bot", empty_script()).await;
    let posted = h.core.post(h.hx.id, h.main, "@bot hi", None).await.unwrap();
    h.quiesce().await;

    // Retriggering an already-handled message is a no-op for dispatch, but an
    // explicit ping should not disappear without an explanation.
    h.core.retrigger(posted.id).await.unwrap();

    let status = h.core.status(bot.id, h.main).await.unwrap();
    let presence = status
        .presence
        .expect("an explanation for the ignored ping");
    assert!(
        presence.contains("no additional wake was created"),
        "unexpected presence: {presence}"
    );
    assert!(
        presence.contains("already triggered"),
        "unexpected presence: {presence}"
    );
}

#[test]
fn paused_ping_pong_republishes_its_reason() {
    let mut s = Store::open_in_memory().unwrap();
    let p = ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
    s.ensure_project(&p, "Test", None, 0).unwrap();
    let ch = s.ensure_channel(&p, "main", 0).unwrap();
    let hx = s.ensure_member(MemberKind::Human, "hx", "Hx").unwrap();
    let a = s.ensure_member(MemberKind::Agent, "a", "A").unwrap();
    let bot = s.ensure_member(MemberKind::Agent, "bot", "Bot").unwrap();
    s.join_project(&p, hx.id, 0).unwrap();
    s.join_project(&p, a.id, 0).unwrap();
    s.join_project(&p, bot.id, 0).unwrap();
    s.join(ch.id, &a, 20, 0).unwrap();
    s.join(ch.id, &bot, 20, 0).unwrap();
    s.set_agent_lifecycle(a.id, LifecycleState::Active, false)
        .unwrap();
    s.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .unwrap();

    let policy = Policy {
        max_alternations: 1,
        ..Policy::default()
    };
    let mut e = Engine::new(s, policy, 0).unwrap();

    e.post(1, ping(a.id, ch.id, "@bot first")).unwrap();
    let _ = e.take_effects();
    e.post(2, ping(bot.id, ch.id, "@a first")).unwrap();
    let _ = e.take_effects();
    e.post(3, ping(a.id, ch.id, "@bot again")).unwrap();

    let presence = e.status(bot.id, ch.id).presence.expect("ping-pong reason");
    assert!(presence.contains("ping-pong limit"), "{presence}");
}

fn published_presence(effects: &[Effect], agent: MemberId) -> Vec<Option<Arc<str>>> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Event(ev) => match ev.as_ref() {
                chaos_core::engine::CoreEvent::Agent(s) if s.agent == agent => {
                    Some(s.presence.clone())
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// A ping suppressed mid-turn keeps the working signal while the turn runs,
/// and the idle agent does not keep reporting "working" once it settles.
#[test]
fn suppressed_ping_during_turn_does_not_stay_working_after_settle() {
    let (mut e, hx, bot, ch) = engine();
    let posted = e.post(1, ping(hx.id, ch, "@bot hi")).unwrap();
    let turn = e
        .store()
        .in_flight_batch(bot.id, ch)
        .unwrap()
        .expect("turn in flight");
    let _ = e.take_effects();

    e.retrigger(2, posted.message.id).unwrap();
    let busy = e.status(bot.id, ch).presence.expect("busy presence");
    assert!(busy.starts_with("working:"), "keeps working signal: {busy}");
    assert!(busy.contains("already triggered"), "explains: {busy}");

    // The agent answers the ping, so settle leaves the note alone.
    let mut reply = ping(bot.id, ch, "hello");
    reply.reply_to = Some(posted.message.id);
    e.post(3, reply).unwrap();
    e.agent_event(
        4,
        bot.id,
        ch,
        AgentEvent::TurnEnded {
            turn: turn.id,
            outcome: TurnOutcome::Completed,
            final_text: Arc::from(""),
        },
    );
    let _ = e.take_effects();
    assert!(e.store().in_flight_batch(bot.id, ch).unwrap().is_none());

    let idle = e.status(bot.id, ch).presence.expect("idle presence");
    assert!(
        !idle.starts_with("working"),
        "idle agent still working: {idle}"
    );
    assert!(
        idle.contains("already triggered"),
        "keeps explanation: {idle}"
    );
}

/// When the target already reported activity, a suppressed ping still
/// changes the published presence (activity kept, explanation added).
#[test]
fn suppressed_ping_publishes_explanation_alongside_activity() {
    let (mut e, hx, bot, ch) = engine();
    let posted = e.post(1, ping(hx.id, ch, "@bot hi")).unwrap();
    e.agent_event(
        2,
        bot.id,
        ch,
        AgentEvent::Activity {
            label: Arc::from("running tests"),
        },
    );
    let _ = e.take_effects();

    e.retrigger(3, posted.message.id).unwrap();
    let published = published_presence(&e.take_effects(), bot.id);
    let presence = published
        .last()
        .cloned()
        .flatten()
        .expect("a presence event for the suppressed ping");
    assert!(
        presence.starts_with("working: running tests"),
        "keeps activity: {presence}"
    );
    assert!(
        presence.contains("no additional wake was created"),
        "explains: {presence}"
    );
}

/// An agent whose chat status is exactly "working" keeps a presence the app
/// reads as working when a suppressed ping adds a note mid-turn.
#[test]
fn suppressed_ping_keeps_bare_working_status_readable_as_working() {
    let (mut e, hx, bot, ch) = engine();
    let posted = e.post(1, ping(hx.id, ch, "@bot hi")).unwrap();
    e.set_agent_status(bot.id, ch, Some("working"));
    let _ = e.take_effects();

    e.retrigger(2, posted.message.id).unwrap();
    let presence = e.status(bot.id, ch).presence.expect("busy presence");
    assert!(
        presence.starts_with("working:"),
        "keeps working signal: {presence}"
    );
    assert!(
        presence.contains("already triggered"),
        "explains: {presence}"
    );
}

/// STRM-797: a busy turn with no agent status and no adapter activity
/// label says so, instead of a bare "working" that reads the same
/// whether the adapter reported anything or not.
#[test]
fn busy_turn_without_activity_names_the_silence() {
    let (mut e, hx, bot, ch) = engine();
    e.post(1, ping(hx.id, ch, "@bot hi")).unwrap();
    assert_eq!(
        e.status(bot.id, ch).presence.as_deref(),
        Some("working (no activity reported)")
    );

    // Once the adapter reports activity, the label takes over.
    e.agent_event(
        2,
        bot.id,
        ch,
        AgentEvent::Activity {
            label: Arc::from("running tests"),
        },
    );
    assert_eq!(
        e.status(bot.id, ch).presence.as_deref(),
        Some("working: running tests")
    );
}

/// A ping suppressed mid-turn must not hide an exit error: the exit error
/// still reaches presence, with the explanation kept alongside it.
#[test]
fn suppressed_ping_does_not_hide_exit_error() {
    let (mut e, hx, bot, ch) = engine();
    let posted = e.post(1, ping(hx.id, ch, "@bot hi")).unwrap();
    e.retrigger(2, posted.message.id).unwrap();
    let _ = e.take_effects();

    e.agent_event(
        3,
        bot.id,
        ch,
        AgentEvent::Exited {
            error: Some(Arc::from("boom")),
        },
    );
    let presence = e.status(bot.id, ch).presence.expect("exit presence");
    assert!(presence.contains("agent exited: boom"), "{presence}");
    assert!(presence.contains("already triggered"), "{presence}");
}

/// Dispatches `bot`'s first turn and fails its delivery with `kind`, then
/// retriggers the ping. Returns the engine, with the retrigger's effects
/// still pending, and `bot`.
fn retrigger_after_failed_delivery(kind: AgentErrorKind) -> (Engine, MemberId) {
    let (mut e, hx, bot, ch) = engine();
    let posted = e.post(1, ping(hx.id, ch, "@bot hi")).unwrap();
    let turn = e
        .store()
        .in_flight_batch(bot.id, ch)
        .unwrap()
        .expect("turn in flight");
    e.delivery_failed(2, bot.id, ch, turn.id, kind, "nope");
    let _ = e.take_effects();
    e.retrigger(3, posted.message.id).unwrap();
    (e, bot.id)
}

/// During a sign-in failure the red state stays, and the explanation for a
/// retriggered ping is still published next to it.
#[test]
fn suppressed_ping_is_published_while_red() {
    let (mut e, bot) = retrigger_after_failed_delivery(AgentErrorKind::Auth);
    let published = published_presence(&e.take_effects(), bot);
    let presence = published
        .last()
        .cloned()
        .flatten()
        .expect("a presence event for the suppressed ping");
    assert!(presence.starts_with("needs sign-in"), "{presence}");
    assert!(presence.contains("already triggered"), "{presence}");
}

/// During retry backoff the retry state stays, and the explanation for a
/// retriggered ping is still published next to it.
#[test]
fn suppressed_ping_is_published_during_retry() {
    let (mut e, bot) = retrigger_after_failed_delivery(AgentErrorKind::Transport);
    let published = published_presence(&e.take_effects(), bot);
    let presence = published
        .last()
        .cloned()
        .flatten()
        .expect("a presence event for the suppressed ping");
    assert!(presence.starts_with("retrying delivery"), "{presence}");
    assert!(presence.contains("already triggered"), "{presence}");
}

/// A human mention of one side of a paused ping-pong pair lifts the pause
/// for both, so the partner's "hit the ping-pong limit" note goes too.
#[test]
fn human_mention_clears_partner_ping_pong_note() {
    let mut s = Store::open_in_memory().unwrap();
    let p = ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
    s.ensure_project(&p, "Test", None, 0).unwrap();
    let ch = s.ensure_channel(&p, "main", 0).unwrap();
    let hx = s.ensure_member(MemberKind::Human, "hx", "Hx").unwrap();
    let a = s.ensure_member(MemberKind::Agent, "a", "A").unwrap();
    let bot = s.ensure_member(MemberKind::Agent, "bot", "Bot").unwrap();
    s.join_project(&p, hx.id, 0).unwrap();
    s.join_project(&p, a.id, 0).unwrap();
    s.join_project(&p, bot.id, 0).unwrap();
    s.join(ch.id, &hx, 20, 0).unwrap();
    s.join(ch.id, &a, 20, 0).unwrap();
    s.join(ch.id, &bot, 20, 0).unwrap();
    s.set_agent_lifecycle(a.id, LifecycleState::Active, false)
        .unwrap();
    s.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .unwrap();
    let policy = Policy {
        max_alternations: 1,
        ..Policy::default()
    };
    let mut e = Engine::new(s, policy, 0).unwrap();

    e.post(1, ping(a.id, ch.id, "@bot first")).unwrap();
    e.post(2, ping(bot.id, ch.id, "@a first")).unwrap();
    e.post(3, ping(a.id, ch.id, "@bot again")).unwrap();
    let paused = e.status(bot.id, ch.id).presence.expect("ping-pong reason");
    assert!(paused.contains("ping-pong limit"), "{paused}");
    let _ = e.take_effects();

    // The human addresses `a` only; `bot` gets no trigger from it.
    e.post(4, ping(hx.id, ch.id, "@a carry on")).unwrap();
    let published = published_presence(&e.take_effects(), bot.id);
    assert!(
        !published.is_empty(),
        "bot's cleared status was not republished"
    );
    let now = e.status(bot.id, ch.id).presence;
    assert!(
        !now.as_deref().unwrap_or("").contains("ping-pong limit"),
        "stale pause note: {now:?}"
    );
}

/// A human mention lifts only the paused pair it addresses: an explanation
/// sourced from another still-paused pair stays on the target.
#[test]
fn human_mention_only_clears_lifted_pair_explanation() {
    let mut s = Store::open_in_memory().unwrap();
    let p = ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
    s.ensure_project(&p, "Test", None, 0).unwrap();
    let ch = s.ensure_channel(&p, "main", 0).unwrap();
    let hx = s.ensure_member(MemberKind::Human, "hx", "Hx").unwrap();
    let a = s.ensure_member(MemberKind::Agent, "a", "A").unwrap();
    let b = s.ensure_member(MemberKind::Agent, "b", "B").unwrap();
    let c = s.ensure_member(MemberKind::Agent, "c", "C").unwrap();
    for m in [&hx, &a, &b, &c] {
        s.join_project(&p, m.id, 0).unwrap();
        s.join(ch.id, m, 20, 0).unwrap();
    }
    for m in [&a, &b, &c] {
        s.set_agent_lifecycle(m.id, LifecycleState::Active, false)
            .unwrap();
    }
    let mut e = Engine::new(
        s,
        Policy {
            max_alternations: 1,
            ..Policy::default()
        },
        0,
    )
    .unwrap();

    // Get all three turns in flight.
    e.post(1, ping(hx.id, ch.id, "@a @b @c start")).unwrap();
    assert!(e.store().in_flight_batch(a.id, ch.id).unwrap().is_some());
    assert!(e.store().in_flight_batch(b.id, ch.id).unwrap().is_some());
    assert!(e.store().in_flight_batch(c.id, ch.id).unwrap().is_some());

    // A<->B and C<->B alternate until each pair pauses; turns stay in flight.
    e.post(2, ping(a.id, ch.id, "@b hi")).unwrap();
    e.post(3, ping(b.id, ch.id, "@a hi")).unwrap();
    e.post(4, ping(c.id, ch.id, "@b hi")).unwrap();
    e.post(5, ping(b.id, ch.id, "@c hi")).unwrap();
    e.post(6, ping(c.id, ch.id, "@b again")).unwrap();

    let b_paused = e.status(b.id, ch.id).presence.expect("B paused");
    assert!(b_paused.contains("ping-pong limit"), "{b_paused}");
    assert!(
        b_paused.contains("@c hit"),
        "latest explanation is for B-C: {b_paused}"
    );
    let c_paused = e.status(c.id, ch.id).presence.expect("C paused");
    assert!(c_paused.contains("@b hit"), "C paused by B-C: {c_paused}");
    let _ = e.take_effects();

    // A human mentions A: lifts A-B only. B-C stays paused and B keeps its
    // B-C explanation.
    e.post(7, ping(hx.id, ch.id, "@a carry on")).unwrap();

    let a_presence = e.status(a.id, ch.id).presence;
    assert!(
        !a_presence
            .as_deref()
            .unwrap_or("")
            .contains("ping-pong limit"),
        "A-B lifted for A: {a_presence:?}"
    );
    let b_presence = e
        .status(b.id, ch.id)
        .presence
        .expect("B still paused by B-C");
    assert!(b_presence.contains("ping-pong limit"), "{b_presence}");
    assert!(
        b_presence.contains("@c hit"),
        "B keeps B-C explanation: {b_presence}"
    );
    let c_presence = e.status(c.id, ch.id).presence.expect("C still paused");
    assert!(
        c_presence.contains("ping-pong limit"),
        "B-C still paused for C: {c_presence}"
    );

    // Lifting the pair that owns B's explanation clears it.
    let _ = e.take_effects();
    e.post(8, ping(hx.id, ch.id, "@c carry on")).unwrap();
    let b_after = e.status(b.id, ch.id).presence;
    assert!(
        !b_after.as_deref().unwrap_or("").contains("ping-pong limit"),
        "B-C lifted clears B explanation: {b_after:?}"
    );
    let c_after = e.status(c.id, ch.id).presence;
    assert!(
        !c_after.as_deref().unwrap_or("").contains("ping-pong limit"),
        "B-C lifted clears C explanation: {c_after:?}"
    );
}
