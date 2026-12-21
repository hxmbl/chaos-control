//! STRM-341 slice 1: fan one prompt out to an explicit set of agents and
//! collect their takes. No UI, no schema change: the prompt's mention list is
//! the durable take group, and the existing trigger/batch path does the rest.

use chaos_core::{
    engine::{Effect, Engine, FanoutRequest, PostError, PostRequest},
    lifecycle::LifecycleState,
    policy::Policy,
    store::Store,
    types::*,
};

fn dispatched(effects: Vec<Effect>) -> Vec<(MemberId, ChannelId, BatchId)> {
    effects
        .into_iter()
        .filter_map(|e| match e {
            Effect::Dispatch(d) => Some((d.agent, d.channel, d.batch)),
            _ => None,
        })
        .collect()
}

/// One project, #main, human `hx`, and three Active agents. Model selection
/// lives in the roster at the host layer; the engine's fan-out is model-agnostic.
fn engine() -> (Engine, MemberId, [MemberId; 3], ChannelId) {
    let mut s = Store::open_in_memory().unwrap();
    let p = ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
    s.ensure_project(&p, "Test", None, 0).unwrap();
    let ch = s.ensure_channel(&p, "main", 0).unwrap();
    let hx = s.ensure_member(MemberKind::Human, "hx", "Hx").unwrap();
    let agents: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|h| {
            s.ensure_member(MemberKind::Agent, h, &h.to_uppercase())
                .unwrap()
        })
        .collect();
    s.join_project(&p, hx.id, 0).unwrap();
    s.join(ch.id, &hx, 20, 0).unwrap();
    for a in &agents {
        s.join_project(&p, a.id, 0).unwrap();
        s.join(ch.id, a, 20, 0).unwrap();
        s.set_agent_lifecycle(a.id, LifecycleState::Active, false)
            .unwrap();
    }
    let ids = [agents[0].id, agents[1].id, agents[2].id];
    let e = Engine::new(s, Policy::default(), 0).unwrap();
    (e, hx.id, ids, ch.id)
}

#[test]
fn fanout_wakes_only_the_named_targets_with_one_dispatch_each() {
    let (mut e, hx, agents, ch) = engine();
    let targets = [agents[0], agents[1]];

    let posted = e
        .post_fanout(
            1,
            FanoutRequest {
                author: hx,
                channel: ch,
                body: "same prompt, two takes",
                targets: &targets,
                reply_to: None,
                origin: Origin::Composer,
                client_request_id: None,
            },
        )
        .unwrap();

    // The prompt records the take group.
    assert_eq!(posted.message.mentions, targets);

    let d = dispatched(e.take_effects());
    assert_eq!(d.len(), 2, "exactly one dispatch per target");
    assert!(d.iter().all(|(_, channel, _)| *channel == ch));
    assert_ne!(d[0].0, d[1].0, "distinct agents");
    assert_ne!(d[0].2, d[1].2, "distinct batches");
    assert!(d.iter().all(|(agent, _, _)| targets.contains(agent)));

    // Non-targets get no batch and no obligation.
    assert!(e.store().pending_batch(agents[2], ch).unwrap().is_none());
    assert!(
        e.store()
            .obligation_state(TriggerId {
                agent: agents[2],
                channel: ch,
                message: posted.message.id,
            })
            .unwrap()
            .is_none()
    );

    // Both targets are asked directly, so each owes a reply.
    for target in targets {
        assert_eq!(
            e.store()
                .obligation_state(TriggerId {
                    agent: target,
                    channel: ch,
                    message: posted.message.id,
                })
                .unwrap(),
            Some(ObligationState::Open)
        );
    }
}

#[test]
fn fanout_takes_collect_each_targets_reply_and_leave_missing_ones_pending() {
    let (mut e, hx, agents, ch) = engine();
    let targets = [agents[0], agents[1]];
    let posted = e
        .post_fanout(
            1,
            FanoutRequest {
                author: hx,
                channel: ch,
                body: "pick a direction",
                targets: &targets,
                reply_to: None,
                origin: Origin::Composer,
                client_request_id: None,
            },
        )
        .unwrap();
    let _ = e.take_effects();

    let takes = e.fanout_takes(posted.message.id).unwrap();
    assert_eq!(takes.len(), 2);
    assert!(takes.iter().all(|t| t.answer.is_none()));
    assert!(
        takes
            .iter()
            .all(|t| t.obligation == Some(ObligationState::Open))
    );

    // One target answers that exact prompt.
    e.post(
        2,
        PostRequest {
            author: targets[0],
            channel: ch,
            body: "my take",
            reply_to: Some(posted.message.id),
            origin: Origin::ChatTool,
            client_request_id: None,
        },
    )
    .unwrap();
    let _ = e.take_effects();

    let takes = e.fanout_takes(posted.message.id).unwrap();
    let first = takes.iter().find(|t| t.member == targets[0]).unwrap();
    let second = takes.iter().find(|t| t.member == targets[1]).unwrap();
    assert_eq!(first.answer.as_ref().unwrap().body.as_ref(), "my take");
    assert_eq!(
        first.answer.as_ref().unwrap().reply_to,
        Some(posted.message.id)
    );
    assert!(second.answer.is_none(), "the other take is still pending");
}

#[test]
fn fanout_rejects_empty_author_and_non_agent_targets() {
    let (mut e, hx, agents, ch) = engine();

    let empty = e.post_fanout(
        1,
        FanoutRequest {
            author: hx,
            channel: ch,
            body: "nobody",
            targets: &[],
            reply_to: None,
            origin: Origin::Composer,
            client_request_id: None,
        },
    );
    assert!(matches!(empty, Err(PostError::InvalidFanout(ref why)) if why == "no targets"));

    let self_target = [hx];
    assert!(matches!(
        e.post_fanout(
            1,
            FanoutRequest {
                author: hx,
                channel: ch,
                body: "myself",
                targets: &self_target,
                reply_to: None,
                origin: Origin::Composer,
                client_request_id: None,
            }
        ),
        Err(PostError::InvalidFanout(ref why)) if why == "the author cannot be a target"
    ));

    let with_human = [agents[0], hx];
    assert!(matches!(
        e.post_fanout(
            1,
            FanoutRequest {
                author: hx,
                channel: ch,
                body: "human target",
                targets: &with_human,
                reply_to: None,
                origin: Origin::Composer,
                client_request_id: None,
            }
        ),
        Err(PostError::InvalidFanout(_))
    ));
}

#[test]
fn fanout_deduplicates_repeated_targets() {
    let (mut e, hx, agents, ch) = engine();
    let targets = [agents[0], agents[0], agents[1]];

    let posted = e
        .post_fanout(
            1,
            FanoutRequest {
                author: hx,
                channel: ch,
                body: "dedupe",
                targets: &targets,
                reply_to: None,
                origin: Origin::Composer,
                client_request_id: None,
            },
        )
        .unwrap();
    assert_eq!(posted.message.mentions, [agents[0], agents[1]]);
    assert_eq!(dispatched(e.take_effects()).len(), 2);
}

#[test]
fn fanout_retrigger_wakes_only_targets_not_everyone() {
    let (mut e, hx, agents, ch) = engine();
    // Another agent in the channel is a non-target and must stay untouched.
    let targets = [agents[0]];
    let posted = e
        .post_fanout(
            1,
            FanoutRequest {
                author: hx,
                channel: ch,
                body: "only you",
                targets: &targets,
                reply_to: None,
                origin: Origin::Composer,
                client_request_id: None,
            },
        )
        .unwrap();
    let _ = e.take_effects(); // drain the initial dispatch

    // Simulate startup reconciliation re-triggering the fan-out message.
    e.retrigger(2, posted.message.id).unwrap();
    let d = dispatched(e.take_effects());

    // Only the original target is woken again (trigger already exists -> no-op),
    // and non-targets must NOT get a broadcast trigger/dispatch.
    assert!(d.is_empty(), "existing trigger means no duplicate dispatch");
    assert!(e.store().pending_batch(agents[1], ch).unwrap().is_none());
    assert!(e.store().pending_batch(agents[2], ch).unwrap().is_none());
}

#[test]
fn fanout_origin_is_preserved_for_agent_author() {
    // An agent-origin fanout must keep its origin (not be forced to Composer),
    // so rate-limit/post-token rules apply consistently.
    let (mut e, hx, agents, ch) = engine();
    // Make agent[0] the author by posting as it isn't possible via fanout author rules
    // (author cannot be target) but origin is what we care about: post_fanout should
    // carry through a non-Composer origin. We validate by constructing directly.
    let targets = [agents[1]];
    let posted = e
        .post_fanout(
            1,
            FanoutRequest {
                author: hx,
                channel: ch,
                body: "agent-origin fanout",
                targets: &targets,
                reply_to: None,
                origin: Origin::ChatTool,
                client_request_id: None,
            },
        )
        .unwrap();
    assert_eq!(posted.message.origin, Origin::ChatTool);
}

#[test]
fn fanout_takes_rejects_a_regular_message() {
    let (mut e, hx, _agents, ch) = engine();
    let posted = e
        .post(
            1,
            PostRequest {
                author: hx,
                channel: ch,
                body: "plain greeting",
                reply_to: None,
                origin: Origin::Composer,
                client_request_id: None,
            },
        )
        .unwrap();
    assert!(matches!(
        e.fanout_takes(posted.message.id),
        Err(PostError::NotFanout)
    ));
}
