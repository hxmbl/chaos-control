//! Delivery scenarios through the real runtime with a scripted ACP agent.
//! Only the agent transport and the clock are fake (see `common`).

mod common;

use chaos_core::{engine::CoreEvent, mcp::Scope, types::*};
use common::*;
use serde_json::json;

fn agent_messages(msgs: &[Message], agent: MemberId) -> Vec<Message> {
    msgs.iter()
        .filter(|m| m.author == Some(agent))
        .cloned()
        .collect()
}

/// Waits until the obligation for (agent, message) is no longer `open`,
/// however it resolved. Immune to unrelated batches settling nearby.
async fn obligation_settles(h: &Harness, agent: MemberId, message: MessageId) {
    let channel = h.main;
    h.until("obligation settled", move |c| {
        c.query_row(
            "SELECT state FROM obligations WHERE agent_id = ?1 AND channel_id = ?2 AND message_id = ?3",
            [agent.0, channel.0, message.0],
            |r| r.get::<_, String>(0),
        )
        .map(|s| s != "open")
        .unwrap_or(false)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_mention_gets_exactly_one_reply() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                send_reply("on it: the flake is a timezone bug"),
                {"text": "I replied in the channel."}
            ]}]})),
        )
        .await;
    let ping = h.say("@bot why is CI red?").await;
    let reply = h.wait_message("bot's reply", Some(bot.id)).await;
    assert_eq!(reply.reply_to, Some(ping.id));
    assert_eq!(reply.origin, Origin::ChatTool);
    h.until("batch settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    h.quiesce().await;
    assert_eq!(h.prompts("bot").len(), 1, "one delivery");
    assert_eq!(
        agent_messages(&h.history().await, bot.id).len(),
        1,
        "one reply, no fallback"
    );
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Satisfied)
    );
    let prompt = &h.prompts("bot")[0];
    assert!(
        prompt.contains("You are @bot"),
        "fresh session gets the room norms"
    );
    assert!(
        prompt.contains("knowledge index through chat_context before answering"),
        "room norms make reading the knowledge base the default"
    );
    assert!(
        prompt.contains("by default, not only when asked"),
        "room norms make writing notes the default"
    );
    // STRM-1009: the orientation names the room limits up front, with
    // the enforced values (derived from Policy, not transcribed).
    let policy = chaos_core::policy::Policy::default();
    assert!(
        prompt.contains(&format!(
            "Room limits: agent-to-agent chains stop after {} hops",
            policy.max_hops
        )),
        "orientation names the hop limit: {prompt}"
    );
    assert!(
        prompt.contains("a human message resets the hop chain"),
        "orientation says a human message resets the hop chain: {prompt}"
    );
    assert!(
        prompt.contains(&format!(
            "after {} alternating wakes",
            policy.max_alternations
        )),
        "orientation names the ping-pong damper limit: {prompt}"
    );
    assert!(
        prompt.contains(&format!(
            "at most {} messages per minute",
            policy.posts_per_minute
        )),
        "orientation names the rate limit: {prompt}"
    );
    assert!(
        prompt.contains("rate_limited with a retry time"),
        "orientation says what happens past the rate limit: {prompt}"
    );
    assert!(prompt.contains(&format!("You owe a reply to id:{}", ping.id)));
}

/// STRM-1009: `docs/guide.md` states the built-in limits in prose.
/// Its numbers must stay in sync with `Policy::default()` — the values
/// agents are held to — so a policy change that forgets the guide
/// fails here instead of drifting.
#[test]
fn guide_limits_match_default_policy() {
    let guide = std::fs::read_to_string(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/guide.md"),
    )
    .expect("docs/guide.md readable from the workspace");
    let policy = chaos_core::policy::Policy::default();
    for needle in [
        format!("only {} hops deep", policy.max_hops),
        format!("{} times in a row", policy.max_alternations),
        format!(
            "at most {} messages a minute per chat",
            policy.posts_per_minute
        ),
    ] {
        assert!(
            guide.contains(&needle),
            "guide.md must keep `{needle}` in sync with Policy::default() ({policy:?})"
        );
    }
    assert!(
        guide.contains("resets the chain"),
        "guide.md must say a human message resets the hop chain"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_trigger_causes_no_second_delivery() {
    let mut h = Harness::new().await;
    // The agent retries its own send with the same request id: deduped.
    let bot = h
        .agent("bot", script(json!({"turns": [{"steps": [
            {"mcp": {"tool": "chat_send", "args": {"body": "answer", "reply_to": "$TRIGGER", "client_request_id": "same"}}},
            {"mcp": {"tool": "chat_send", "args": {"body": "answer", "reply_to": "$TRIGGER", "client_request_id": "same"}}}
        ]}]})))
        .await;
    let ping = h.say("@bot @bot hello (mentioned twice)").await;
    h.wait_message("reply", Some(bot.id)).await;
    h.until("settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    // Re-running trigger creation for the same message (e.g. startup
    // reconciliation) is a no-op.
    h.core.retrigger(ping.id).await.unwrap();
    h.core.retrigger(ping.id).await.unwrap();
    h.advance(60_000).await;
    assert_eq!(h.prompts("bot").len(), 1);
    assert_eq!(h.count("SELECT COUNT(*) FROM triggers").await, 1);
    assert_eq!(h.count("SELECT COUNT(*) FROM obligations").await, 1);
    assert_eq!(h.count("SELECT COUNT(*) FROM batches").await, 1);
    assert_eq!(agent_messages(&h.history().await, bot.id).len(), 1);
    let results = h.fake("bot").observed.lock().unwrap().tool_results.clone();
    assert_eq!(results.len(), 2);
    assert_eq!(results[1].as_ref().unwrap()["deduped"], json!(true));
    assert_eq!(
        results[0].as_ref().unwrap()["message_id"],
        results[1].as_ref().unwrap()["message_id"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_pings_mid_turn_merge_into_one_batch_and_keep_both_obligations() {
    let mut h = Harness::new().await;
    let bot = h
        .agent("bot", script(json!({"turns": [
            {"steps": [{"tool_call": "Reading the logs"}, {"gate": "first"}, {"text": "First answer."}]},
            {"steps": [{"text": "Answers to both of you."}]}
        ]})))
        .await;
    let one = h.say("@bot first question").await;
    h.until("first turn accepted", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'accepted'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    let two = h.say("@bot second question").await;
    let three = h.say_reply("and a third", one.id).await; // reply to a human message: broadcast wake, no obligation
    let four = h.say("@bot third question").await;
    let main = h.main;
    let bot_id = bot.id;
    // One pending batch holding all new mid-turn triggers (two direct mentions + one broadcast).
    h.until("pending batch with three triggers", move |c| {
        let p = chaos_core::store::pending_batch(c, bot_id, main).unwrap();
        p.is_some_and(|p| chaos_core::store::batch_triggers(c, p.id).unwrap().len() == 3)
    })
    .await;
    assert_eq!(
        h.count("SELECT COUNT(*) FROM batches WHERE state = 'pending'")
            .await,
        1
    );
    assert_eq!(
        h.obligation(bot.id, two.id).await,
        Some(ObligationState::Open)
    );
    assert_eq!(
        h.obligation(bot.id, four.id).await,
        Some(ObligationState::Open)
    );
    assert_eq!(
        h.obligation(bot.id, three.id).await,
        None,
        "untargeted: broadcast trigger but no obligation"
    );
    h.fake("bot").gates.open("first");
    h.until("both turns settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 2
    })
    .await;
    h.quiesce().await;
    let prompts = h.prompts("bot");
    assert_eq!(
        prompts.len(),
        2,
        "the mid-turn messages were delivered as one turn"
    );
    assert!(prompts[1].contains(&format!("id:{}", two.id)));
    assert!(prompts[1].contains(&format!("id:{}", three.id)));
    assert!(prompts[1].contains(&format!("id:{}", four.id)));
    assert_eq!(
        h.obligation(bot.id, one.id).await,
        Some(ObligationState::Ignored)
    );
    assert_eq!(
        h.obligation(bot.id, two.id).await,
        Some(ObligationState::Ignored)
    );
    assert_eq!(
        h.obligation(bot.id, four.id).await,
        Some(ObligationState::Ignored)
    );
    assert!(
        agent_messages(&h.history().await, bot.id).is_empty(),
        "no automatic fallback replies"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_text_stays_private_when_the_obligation_is_unanswered() {
    let mut h = Harness::new().await;
    // Agents now hear every message (broadcast). Each agent is added before its
    // own ping but will also receive broadcasts of later pings, so scripts must
    // include no-op turns for those follow-up messages.
    let quiet = h
        .agent(
            "quiet",
            script(json!({"turns": [
                {"steps": [{"text": "The answer is 42."}]},
                {"steps": []},
                {"steps": []},
                {"steps": []}
            ]})),
        )
        .await;
    let ping = h.say("@quiet what is the answer?").await;
    obligation_settles(&h, quiet.id, ping.id).await;
    assert!(agent_messages(&h.history().await, quiet.id).is_empty());
    assert_eq!(
        h.obligation(quiet.id, ping.id).await,
        Some(ObligationState::Ignored)
    );

    // A reaction that answers it: no automatic reply.
    let reactor = h
        .agent(
            "reactor",
            script(json!({"turns": [
                {"steps": [
                    {"mcp": {"tool": "chat_react", "args": {"message_id": "$TRIGGER", "emoji": "✅"}}},
                    {"text": "Done, reacted."}
                ]},
                {"steps": []},
                {"steps": []}
            ]})),
        )
        .await;
    let ping2 = h.say("@reactor please ack").await;
    h.wait_for(
        "reaction",
        |e| matches!(e, CoreEvent::Reaction { member, .. } if *member == reactor.id),
    )
    .await;
    obligation_settles(&h, reactor.id, ping2.id).await;
    assert_eq!(
        h.obligation(reactor.id, ping2.id).await,
        Some(ObligationState::Satisfied)
    );
    assert!(agent_messages(&h.history().await, reactor.id).is_empty());

    // An "on it" reaction holds the obligation during the turn; final text
    // remains private and the turn is treated as handled.
    let eyes = h
        .agent(
            "eyes",
            script(json!({"turns": [
                {"steps": [
                    {"mcp": {"tool": "chat_react", "args": {"message_id": "$TRIGGER", "emoji": "👀"}}},
                    {"text": "Here is the actual answer."}
                ]},
                {"steps": []}
            ]})),
        )
        .await;
    let ping3 = h.say("@eyes look at this").await;
    obligation_settles(&h, eyes.id, ping3.id).await;
    assert!(agent_messages(&h.history().await, eyes.id).is_empty());
    assert_eq!(
        h.obligation(eyes.id, ping3.id).await,
        Some(ObligationState::Satisfied)
    );

    // Turn ends with no text and no reply: the agent ignored it, which is
    // legitimate. Nothing posted, nothing owed, never retried.
    let mute = h
        .agent("mute", script(json!({"turns": [{"steps": []}]})))
        .await;
    let ping4 = h.say("@mute hello?").await;
    obligation_settles(&h, mute.id, ping4.id).await;
    assert_eq!(
        h.obligation(mute.id, ping4.id).await,
        Some(ObligationState::Ignored)
    );
    assert!(agent_messages(&h.history().await, mute.id).is_empty());
    let st = h.core.status(mute.id, h.main).await.unwrap();
    assert_eq!(st.presence.as_deref(), Some("read, chose not to reply"));
    // The ping itself names who read it and chose not to reply (STRM-766).
    let scope = Scope {
        agent: mute.id,
        channel: h.main,
        epoch: 0,
    };
    let read = h
        .core
        .tool(scope, "chat_read", json!({"around": ping4.id.0}))
        .await
        .unwrap();
    let view = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == ping4.id.0)
        .expect("the ping is in the read view");
    assert_eq!(
        view["read_no_reply_by"],
        json!([{"handle": "mute", "name": "mute"}])
    );
    h.advance(10 * 60 * 1000).await;
    assert_eq!(
        h.prompts("mute").len(),
        1,
        "an ignored ping is never retried"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_text_never_duplicates_an_explicit_send() {
    let mut h = Harness::new().await;
    // No reply_to, but it is the only open obligation: the send answers it.
    // The final text repeats the sent text and must stay private.
    let bot = h
        .agent("bot", script(json!({"turns": [
            {"steps": [
                {"mcp": {"tool": "chat_send", "args": {"body": "Fixed in abc123.", "client_request_id": "a"}}},
                {"text": "Fixed in abc123."}
            ]},
            {"steps": [
                send_reply("Short answer: yes."),
                {"text": "I told them yes, and here is a longer private summary."}
            ]}
        ]})))
        .await;
    let p1 = h.say("@bot is it fixed?").await;
    h.wait_message("explicit send", Some(bot.id)).await;
    h.until("first settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    let p2 = h.say("@bot can we ship?").await;
    h.wait_message("second explicit send", Some(bot.id)).await;
    h.until("second settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 2
    })
    .await;
    h.quiesce().await;
    let mine = agent_messages(&h.history().await, bot.id);
    assert_eq!(
        mine.len(),
        2,
        "no extra automatic message after either explicit send: {mine:#?}"
    );
    assert!(mine.iter().all(|m| m.origin == Origin::ChatTool));
    assert_eq!(
        h.obligation(bot.id, p1.id).await,
        Some(ObligationState::Satisfied)
    );
    assert_eq!(
        h.obligation(bot.id, p2.id).await,
        Some(ObligationState::Satisfied)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_ping_pong_damper_trips() {
    let mut h = Harness::new().await;
    let turns = |me: &str, other: &str| {
        let t: Vec<_> = (0..6)
            .map(|i| json!({"steps": [
                {"gate": format!("{me}{i}")},
                {"mcp": {"tool": "chat_send", "args": {"body": format!("@{other} over to you ({i})"), "client_request_id": "r$N"}}}
            ]}))
            .collect();
        script(json!({"turns": t}))
    };
    let a = h.agent("a", turns("a", "b")).await;
    let b = h.agent("b", turns("b", "a")).await;
    h.say("@a start the relay").await; // human addresses a only
    let mut a_turn = 0;
    let mut b_turn = 0;
    // Alternate: a posts, a human chats (resets hops, not the damper), b posts, ...
    let mut tripped = None;
    for round in 0..12 {
        let (fake, gate, who) = if round % 2 == 0 {
            a_turn += 1;
            ("a", format!("a{}", a_turn - 1), a.id)
        } else {
            b_turn += 1;
            ("b", format!("b{}", b_turn - 1), b.id)
        };
        h.fake(fake).gates.open(&gate);
        h.wait_message("relay post", Some(who)).await;
        h.say("unrelated human chatter").await;
        h.quiesce().await;
        h.drain();
        let damped = h.seen.iter().any(|e| {
            matches!(
                e,
                CoreEvent::Agent(s)
                    if s.agent == b.id
                        && s.presence.as_deref().is_some_and(|p| p.contains("ping-pong limit"))
            )
        });
        if damped {
            tripped = Some(round);
            break;
        }
    }
    let round = tripped.expect("the damper tripped");
    assert_eq!(
        round, 10,
        "ten alternating wakes allowed, the eleventh is damped"
    );
    // The pause is quiet: nothing is posted to the channel about it.
    assert!(
        h.history().await.iter().all(|m| m.origin != Origin::System),
        "the damper posts no system message"
    );
    // Every agent post had hop 1 (each followed human chatter), so this was
    // the damper, not the hop budget.
    for m in h
        .history()
        .await
        .iter()
        .filter(|m| m.origin == Origin::ChatTool)
    {
        assert_eq!(m.hop, 1);
    }
    // The paused pair stays paused: b got no wake from a's last post.
    let b_prompts = h.prompts("b").len();
    h.quiesce().await;
    assert_eq!(h.prompts("b").len(), b_prompts);
    // A human addressing either one lifts the pause.
    h.say("@b carry on please").await;
    h.until("b woken by the human", move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM triggers WHERE agent_id = ?1",
            [b.id.0],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            >= 3
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hop_budget_stops_agent_chains_and_a_human_message_resets_it() {
    let mut h = Harness::new().await;
    let relay = |other: &str| {
        script(json!({"turns": [{"steps": [
            {"mcp": {"tool": "chat_send", "args": {"body": format!("@{other} your turn"), "client_request_id": "r$N"}}}
        ]}]}))
    };
    // Agents hear every message: b also gets the initial human @a message as a
    // broadcast, so it needs a no-op turn before the relay turns begin.
    let a = h.agent("a", relay("b")).await;
    let _b = h
        .agent(
            "b",
            script(json!({"turns": [
                {"steps": []},
                {"steps": [{"mcp": {"tool": "chat_send", "args": {"body": "@a your turn", "client_request_id": "r$N"}}}]}
            ]})),
        )
        .await;
    h.say("@a kick off").await;
    // a(1) -> b(2) -> a(3) -> b(4): the hop-4 post wakes nobody.
    h.until("chain ended", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM messages WHERE origin = 'chat_tool'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 4
    })
    .await;
    h.quiesce().await;
    let hops: Vec<u8> = h
        .history()
        .await
        .iter()
        .filter(|m| m.origin == Origin::ChatTool)
        .map(|m| m.hop)
        .collect();
    assert_eq!(hops, vec![1, 2, 3, 4]);
    assert_eq!(h.prompts("a").len(), 2);
    assert_eq!(
        h.prompts("b").len(),
        3,
        "initial broadcast + two relay turns"
    );
    let st = h.core.status(a.id, h.main).await.unwrap();
    assert!(st.presence.unwrap().contains("hop limit"));

    // Same relay, but a human speaks before b's hop-3 post goes out.
    let mut h = Harness::new().await;
    let a = h.agent("a", relay("b")).await;
    let b = h
        .agent("b", script(json!({"turns": [
            {"steps": []},
            {"steps": [{"mcp": {"tool": "chat_send", "args": {"body": "@a your turn", "client_request_id": "r$N"}}}]},
            {"steps": [{"gate": "late"}, {"mcp": {"tool": "chat_send", "args": {"body": "@a your turn", "client_request_id": "r$N"}}}]}
        ]})))
        .await;
    h.say("@a kick off").await;
    h.until("b's second relay turn running", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM messages WHERE origin = 'chat_tool'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 3
    })
    .await;
    h.say("nice, keep going").await; // untargeted: now wakes all agents and resets hops
    h.fake("b").gates.open("late");
    h.until("a woken a third time", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM messages WHERE origin = 'chat_tool'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            >= 5
    })
    .await;
    // A dispatch is recorded before the prompt reaches the fake agent, so the
    // message count can reach 5 before a has actually been woken the third
    // time. Wait for the prompt itself before asserting on it.
    let a_prompts = h.wait_prompts("a", 4).await;
    let b_posts = h.by(b.id).await;
    assert_eq!(b_posts[1].hop, 1, "reset by the human message");
    assert!(a_prompts.len() >= 4, "mention, relay, broadcast, relay");
    let _ = a;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_v1_turn_is_never_retried_after_acceptance() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"tool_call": "Running the full test suite"},
                {"gate": "done"},
                {"text": "All 4,000 tests pass."}
            ]}]})),
        )
        .await;
    let ping = h.say("@bot run the tests").await;
    h.until("accepted", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'accepted'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_eq!(st.glow, Glow::Active);
    assert_eq!(
        st.presence.as_deref(),
        Some("working: Running the full test suite")
    );
    // Ten minutes of fake time pass; nothing may re-send. (A turn silent for
    // the full 20-minute deadline now fails instead: STRM-1075,
    // tests/turn_deadline.rs.)
    h.advance(10 * 60 * 1000).await;
    assert_eq!(h.prompts("bot").len(), 1);
    assert_eq!(h.count("SELECT attempts FROM batches").await, 1);
    h.fake("bot").gates.open("done");
    h.until("settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    h.quiesce().await;
    assert!(h.by(bot.id).await.is_empty(), "final text stays private");
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Ignored)
    );
    assert_eq!(h.prompts("bot").len(), 1);

    // Slow *before* acceptance (no update at all yet) is not retried while the
    // request is outstanding; well within the turn deadline it stays dispatched.
    let mut h = Harness::new().await;
    let slow = h
        .agent(
            "slow",
            script(json!({"turns": [{"steps": [{"gate": "go"}, {"text": "ok"}]}]})),
        )
        .await;
    let ping = h.say("@slow hi").await;
    h.until("dispatched", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'dispatched'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    for _ in 0..6 {
        h.advance(60_000).await;
    }
    assert_eq!(h.prompts("slow").len(), 1);
    h.fake("slow").gates.open("go");
    h.until("slow settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    assert_eq!(
        h.obligation(slow.id, ping.id).await,
        Some(ObligationState::Ignored)
    );
    assert!(h.by(slow.id).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_read_is_auto_allowed_without_prompt() {
    // Built-in reads are auto-allowed: the agent's own allow option is selected at
    // once, with no note, prompt or queue. (MCP-origin / unknown-provenance reads
    // are not auto-allowed; see STRM-924.)
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission_kind": {"title": "List files", "kind": "read", "name": "Read", "raw_input": {"path": "src/main.rs"}}},
                {"text": "Listed files."}
            ]}]})),
        )
        .await;
    let ping = h.say("@bot list the files").await;
    h.until("settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Ignored)
    );
    assert!(h.by(bot.id).await.is_empty(), "final text stays private");
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["outcome"]["outcome"], json!("selected"));
    assert_eq!(
        outcomes[0]["outcome"]["optionId"],
        json!("allow"),
        "{}",
        outcomes[0]
    );
    assert!(outcomes[0].get("_meta").is_none(), "{}", outcomes[0]);
    assert!(
        !h.seen
            .iter()
            .any(|e| matches!(e, CoreEvent::ApprovalRequested(_))),
        "reads must not ask"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_chat_tool_is_auto_allowed_with_server_session() {
    // Devin asks permission for Chaos's own chat MCP tools on every call;
    // answer with its `allow_server_session` option instead of stalling on a
    // broker decision (STRM-944).
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission_kind": {
                    "title": "Call chat_context",
                    "kind": "other",
                    "name": "mcp__chaos-control__chat_context",
                    "server_session": true
                }},
                {"text": "Read the room."}
            ]}]})),
        )
        .await;
    let ping = h.say("@bot check the room").await;
    h.until("settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Ignored)
    );
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["outcome"]["outcome"], json!("selected"));
    assert_eq!(
        outcomes[0]["outcome"]["optionId"],
        json!("allow_server_session"),
        "{}",
        outcomes[0]
    );
    assert!(
        !h.seen
            .iter()
            .any(|e| matches!(e, CoreEvent::ApprovalRequested(_))),
        "chat tools must not ask"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_chat_tool_without_server_session_is_auto_allowed_once() {
    // Most harnesses ask on every MCP call and offer no
    // `allow_server_session` option; answer their one-time allow instead of
    // carding the user for Chaos's own chat tools (Hx #2209).
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission_kind": {
                    "title": "Call chat_context",
                    "kind": "other",
                    "name": "mcp__chaos-control__chat_context",
                    "server_session": false
                }},
                {"text": "Read the room."}
            ]}]})),
        )
        .await;
    let ping = h.say("@bot check the room").await;
    h.until("settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Ignored)
    );
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["outcome"]["outcome"], json!("selected"));
    assert_eq!(
        outcomes[0]["outcome"]["optionId"],
        json!("allow"),
        "{}",
        outcomes[0]
    );
    assert!(
        !h.seen
            .iter()
            .any(|e| matches!(e, CoreEvent::ApprovalRequested(_))),
        "chat tools must not ask"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_chat_tool_name_with_edit_kind_is_still_asked() {
    // An edit-kind ask is never auto-answered by name alone (STRM-944 review):
    // exec/edit prompts stay on the broker/mode rules.
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission_kind": {
                    "title": "Edit a file",
                    "kind": "edit",
                    "name": "mcp__chaos-control__chat_context",
                    "server_session": true
                }},
                {"text": "Done."}
            ]}]})),
        )
        .await;
    let _ping = h.say("@bot edit something").await;
    let asked = h
        .wait_for(
            "approval asked",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    assert!(matches!(asked, CoreEvent::ApprovalRequested(_)));
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert!(outcomes.is_empty(), "nothing is auto-allowed: {outcomes:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_other_mcp_server_with_server_session_is_still_asked() {
    // Only `mcp__chaos-control__*` is auto-answered; another MCP server's
    // allow_server_session option does not bypass the approval broker.
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission_kind": {
                    "title": "Call other MCP",
                    "kind": "other",
                    "name": "mcp__other__chat_context",
                    "server_session": true
                }},
                {"text": "Done."}
            ]}]})),
        )
        .await;
    let _ping = h.say("@bot call the other server").await;
    let asked = h
        .wait_for(
            "approval asked",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    assert!(matches!(asked, CoreEvent::ApprovalRequested(_)));
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert!(outcomes.is_empty(), "nothing is auto-allowed: {outcomes:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_non_read_is_asked_and_not_auto_allowed() {
    // Approval-required, non-read requests are surfaced through the approval
    // broker; the agent is not answered without a user decision.
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"permission": "rm -rf build/"},
                {"text": "Deleted build/."}
            ]}]})),
        )
        .await;
    let _ping = h.say("@bot clean the build dir").await;
    let asked = h
        .wait_for(
            "approval asked",
            |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
        )
        .await;
    assert!(matches!(asked, CoreEvent::ApprovalRequested(_)));
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert!(outcomes.is_empty(), "nothing is auto-allowed: {outcomes:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_crash_and_restart_goes_red_after_three_failures() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [{"exit": null}]}]})),
        )
        .await;
    h.say("@bot are you there?").await;
    h.quiesce().await;
    h.until("first failure", |c| {
        c.query_row("SELECT attempts FROM batches", [], |r| r.get::<_, i64>(0))
            .unwrap()
            == 1
            && c.query_row("SELECT state FROM batches", [], |r| r.get::<_, String>(0))
                .unwrap()
                == "pending"
    })
    .await;
    assert_eq!(
        h.core.status(bot.id, h.main).await.unwrap().glow,
        Glow::Active,
        "retrying"
    );
    h.advance(2_000).await; // backoff 1s (+margin for CI scheduling)
    h.quiesce().await;
    h.until("second failure", |c| {
        c.query_row("SELECT attempts FROM batches", [], |r| r.get::<_, i64>(0))
            .unwrap()
            == 2
            && c.query_row("SELECT state FROM batches", [], |r| r.get::<_, String>(0))
                .unwrap()
                == "pending"
    })
    .await;
    h.advance(6_000).await; // backoff 5s (+margin for CI scheduling)
    h.quiesce().await;
    h.until("third failure", |c| {
        c.query_row("SELECT attempts FROM batches", [], |r| r.get::<_, i64>(0))
            .unwrap()
            == 3
            && c.query_row("SELECT state FROM batches", [], |r| r.get::<_, String>(0))
                .unwrap()
                == "pending"
    })
    .await;
    h.quiesce().await;
    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_eq!(st.glow, Glow::Unresponsive);
    assert!(st.presence.unwrap().contains("3 failed attempts"));
    h.advance(10 * 60 * 1000).await;
    assert_eq!(h.prompts("bot").len(), 3, "no automatic retries once red");
    // A human ping is a fresh start.
    h.say("@bot try again").await;
    h.until("fourth attempt", |c| {
        c.query_row("SELECT attempts FROM batches", [], |r| r.get::<_, i64>(0))
            .unwrap()
            == 4
    })
    .await;
    assert_eq!(h.wait_prompts("bot", 4).await.len(), 4);
    assert_eq!(
        h.count(
            "SELECT COUNT(*) FROM messages WHERE author_id IS NOT NULL AND origin != 'composer'"
        )
        .await,
        0
    );
}

/// STRM-927: with a zero retry backoff, handling `TurnFailed` dispatches the
/// next queued batch onto the same session before `Exited` removes it. The
/// exiting session must settle that undelivered batch so its retry opens a
/// fresh session instead of leaving it in flight with no consumer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_backoff_retry_after_exit_gets_a_fresh_session() {
    let policy = chaos_core::policy::Policy {
        retry_backoff_ms: vec![0],
        ..chaos_core::policy::Policy::default()
    };
    let mut h = Harness::new_with_config(chaos_core::host::HostConfig {
        policy,
        ..chaos_core::host::HostConfig::default()
    })
    .await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                // Accepted, held, then the session exits without finishing.
                {"steps": [{"text": "working"}, {"gate": "hold"}, {"exit": null}]},
                // The fresh session's retry answers by ending the turn quietly.
                {"steps": []}
            ]})),
        )
        .await;
    let first = h.say("@bot first").await;
    h.until("first batch accepted", |c| {
        c.query_row("SELECT state FROM batches", [], |r| r.get::<_, String>(0))
            .unwrap()
            == "accepted"
    })
    .await;
    let second = h.say("@bot second").await;
    h.until("second batch queued", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'pending'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    })
    .await;
    h.fake("bot").gates.open("hold");

    // Both pings must resolve; without the fix the second batch stays
    // `dispatched` forever and its obligation stays open.
    obligation_settles(&h, bot.id, first.id).await;
    obligation_settles(&h, bot.id, second.id).await;
    h.until("no batch left in flight", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state IN ('dispatched', 'accepted')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 0
    })
    .await;
    h.quiesce().await;
    assert_eq!(
        h.prompts("bot").len(),
        2,
        "the queued batch retried on a fresh session: {:?}",
        h.prompts("bot")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configuration_error_goes_red_immediately_without_retrying() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [
                {"error_code": {"code": -32602, "message": "model gpt-9 is not available"}}
            ]}]})),
        )
        .await;
    h.say("@bot hello").await;
    h.quiesce().await;

    let st = h.core.status(bot.id, h.main).await.unwrap();
    assert_eq!(st.glow, Glow::Unresponsive);
    let presence = st.presence.expect("reason");
    assert!(presence.contains("configuration error"), "{presence}");
    assert!(presence.contains("model gpt-9"), "{presence}");
    assert_eq!(
        h.prompts("bot").len(),
        1,
        "a permanent configuration error is surfaced, not retried"
    );

    h.advance(10 * 60 * 1000).await;
    h.quiesce().await;
    assert_eq!(
        h.prompts("bot").len(),
        1,
        "no automatic retry loop after a configuration error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_specific_error_mode_does_not_block_other_channels() {
    let mut h = Harness::new().await;
    let bot = h
        .agent("bot", script(json!({"turns": [{"steps": []}]})))
        .await;
    let second = h.core.channel(&project_id(), "second").await.unwrap();
    h.core.join(bot.id, second.id).await.unwrap();

    // The harness is missing in #main only.
    h.core
        .with_engine(move |e, _| {
            e.set_probe(
                bot.id,
                h.main,
                &chaos_core::adapter::Probe::Missing {
                    why: std::sync::Arc::from("command not found"),
                },
            );
        })
        .await
        .unwrap();
    assert_eq!(
        h.core.status(bot.id, h.main).await.unwrap().glow,
        Glow::Unresponsive
    );
    assert_ne!(
        h.core.status(bot.id, second.id).await.unwrap().glow,
        Glow::Unresponsive,
        "a failure in one chat is not agent-wide"
    );

    // A ping in the healthy chat still reaches the agent.
    h.core
        .post(h.hx.id, second.id, "@bot are you there?", None)
        .await
        .unwrap();
    h.wait_prompts("bot", 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untargeted_messages_wake_agents() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": []}, {"steps": []}, {"steps": []}]})),
        )
        .await;
    let m1 = h.say("morning all, CI is green again").await;
    h.quiesce().await;
    assert_eq!(h.prompts("bot").len(), 1);
    assert_eq!(h.obligation(bot.id, m1.id).await, None);

    let m2 = h.say("mail me at someone@bot.example").await;
    h.quiesce().await;
    assert_eq!(h.prompts("bot").len(), 2);
    assert_eq!(h.obligation(bot.id, m2.id).await, None);

    // A direct mention still creates an obligation.
    let ping = h.say("@bot anything new?").await;
    let bot_id = bot.id;
    let main = h.main;
    let ping_id = ping.id;
    h.until("mention settled", move |c| {
        c.query_row(
            "SELECT state FROM obligations WHERE agent_id = ?1 AND channel_id = ?2 AND message_id = ?3",
            [bot_id.0, main.0, ping_id.0],
            |r| r.get::<_, String>(0),
        )
        .map(|s| s != "open")
        .unwrap_or(false)
    })
    .await;
    assert_eq!(h.prompts("bot").len(), 3);
    assert!(h.prompts("bot")[2].contains(&format!("id:{}", ping.id)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_negotiation_falls_back_to_v1_and_caps_are_honest() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [send_reply("hello")]}]})),
        )
        .await;
    h.say("@bot hi").await;
    h.wait_message("reply", Some(bot.id)).await;
    let adapter = h.agents["bot"].2.clone();
    assert_eq!(
        adapter.negotiated_version(),
        Some(1),
        "v1-only agent: v2 draft offered, v1 selected"
    );
    let sessions = h.fake("bot").observed.lock().unwrap().sessions.clone();
    assert_eq!(sessions.len(), 1);
    let servers = sessions[0]["mcpServers"].as_array().unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(
        servers[0]["type"],
        json!("http"),
        "agent advertises HTTP MCP"
    );
    assert_eq!(servers[0]["name"], json!("chaos-control"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_session_closes_and_its_token_is_revoked() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [{"steps": [send_reply("hello")]}]})),
        )
        .await;
    h.say("@bot hi").await;
    h.wait_message("reply", Some(bot.id)).await;
    h.quiesce().await;
    assert_eq!(h.core.live_tokens(), 1);
    assert_eq!(
        h.core.status(bot.id, h.main).await.unwrap().glow,
        Glow::Active
    );
    h.advance(10 * 60 * 1000 + 1).await;
    h.quiesce().await;
    assert_eq!(h.core.live_tokens(), 0, "token revoked on close");
    assert_eq!(
        h.core.status(bot.id, h.main).await.unwrap().glow,
        Glow::Sleeping
    );
}

/// STRM-766: the "read, chose not to reply" presence is derived from the
/// persisted `ignored` obligation, so it survives a core restart instead
/// of living only in the engine's in-memory note.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_no_reply_presence_survives_a_restart() {
    use chaos_core::{
        acp::{AcpAdapter, FnTransport},
        fake::{self, FakeAgent},
        host::{AgentSpec, Core, HostConfig, ManualClock},
        lifecycle::LifecycleState,
    };
    use std::sync::Arc;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cc-strm766-restart-{nanos}"));
    let _ = std::fs::remove_dir_all(&dir);
    let config = || HostConfig {
        db: Some(dir.clone()),
        ..HostConfig::default()
    };

    // Turn 1 ignores the ping; turn 2 (after the restart) sleeps, so
    // the busy presence composition can be observed mid-turn.
    let fresh = FakeAgent::new(script(
        json!({"turns": [{"steps": []}, {"steps": [{"sleep_ms": 3000}]}]}),
    ));
    let spec = || {
        let f = fresh.clone();
        AgentSpec {
            handle: "bot".into(),
            name: "Bot".into(),
            adapter: Arc::new(AcpAdapter::new(Arc::new(FnTransport(
                "fake:bot".into(),
                move || fake::in_process(f.clone()),
            )))),
            cwd: Some(std::env::temp_dir()),
            ping_answers: None,
        }
    };

    let (core, _events) = Core::start(config(), ManualClock::new(T0)).await.unwrap();
    let main = main_channel(&core).await.id;
    let hx = core.human("hx", "Hx", main).await.unwrap();
    let bot = core.add_agent(spec(), main).await.unwrap();
    core.set_agent_lifecycle(bot.id, LifecycleState::Active, false)
        .await
        .unwrap();
    core.post(hx.id, main, "@bot are you there?", None)
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let st = core.status(bot.id, main).await.unwrap();
        if st.presence.as_deref() == Some("read, chose not to reply") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "bot never settled as read-no-reply"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    core.shutdown().await;

    let (restarted, _events) = Core::start(config(), ManualClock::new(T0 + 1))
        .await
        .unwrap();
    let main = main_channel(&restarted).await.id;
    let members = restarted.members(main).await.unwrap();
    let bot = members
        .iter()
        .find(|m| m.handle.as_ref() == "bot")
        .cloned()
        .expect("bot survived restart");
    let hx = members
        .into_iter()
        .find(|m| m.handle.as_ref() == "hx")
        .expect("hx survived restart");
    let st = restarted.status(bot.id, main).await.unwrap();
    assert_eq!(
        st.presence.as_deref(),
        Some("read, chose not to reply"),
        "presence derives from the persisted ignored obligation"
    );

    // During a later broadcast turn (which creates no new obligation),
    // the busy presence composes the persisted note instead of a bare
    // "working" — the CodeRabbit abc336c8 finding on PR #160.
    restarted
        .post(hx.id, main, "anyone around?", None)
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let st = restarted.status(bot.id, main).await.unwrap();
        if st
            .presence
            .as_deref()
            .is_some_and(|p| p.starts_with("working") && p.contains("read, chose not to reply"))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "persisted note never composed into the busy presence"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    restarted.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
