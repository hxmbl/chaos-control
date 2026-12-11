//! Emoji reactions (STRM-467): add and remove are idempotent, a reaction
//! never wakes anyone (not even the message's author), a pinged agent's
//! reaction with an answering emoji (✅/👍 by default; per agent, then per
//! project, configurable; never 👀) closes its obligation as handled, and agents
//! see reactions in `chat_read`, `chat_context` and their next prompt.

mod common;

use std::sync::Arc;

use chaos_core::{
    acp::{AcpAdapter, FnTransport},
    engine::CoreEvent,
    engine::PostError,
    fake::{self, FakeAgent},
    host::MemberSpec,
    mcp, reaction,
    types::*,
};
use common::*;
use serde_json::{Value, json};

fn react(emoji: &str) -> Value {
    json!({"mcp": {"tool": "chat_react", "args": {"message_id": "$TRIGGER", "emoji": emoji}}})
}

async fn tool(h: &Harness, agent: MemberId, name: &'static str, args: Value) -> Value {
    let scope = mcp::Scope {
        agent,
        channel: h.main,
        epoch: 0,
    };
    h.core
        .with_engine(move |e, now| mcp::call_tool(e, now, scope, name, &args))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{name} failed: {}", e.0))
}

async fn settled(h: &mut Harness, n: i64) {
    h.until("batches settled", move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            == n
    })
    .await;
}

/// Every batch has finished; robust when several settle between polls.
async fn settled_all(h: &Harness) {
    h.until("all batches settled", |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state != 'settled'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n == 0)
        .unwrap_or(false)
    })
    .await;
}

async fn resolved_kind(h: &Harness, message: MessageId) -> Option<String> {
    h.core
        .with_engine(move |e, _| {
            if let Ok(v) = e.conn().query_row(
                "SELECT resolved_kind FROM obligations WHERE message_id = ?1",
                [message.0],
                |r| r.get::<_, Option<String>>(0),
            ) {
                return v;
            }
            for proj in e.store().projects().unwrap_or_default() {
                if let Ok(ag) = e.store().project_agents(&proj.id)
                    && let Ok(v) = ag.query_row(
                        "SELECT resolved_kind FROM obligations WHERE message_id = ?1",
                        [message.0],
                        |r| r.get::<_, Option<String>>(0),
                    )
                {
                    return v;
                }
            }
            None
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn by_default_check_and_thumbs_up_answer_a_ping_and_other_emoji_dont() {
    let mut h = Harness::new().await;
    // ✅ and nothing else: handled, not ignored, and nothing posted.
    let check = h
        .agent(
            "check",
            script(json!({"turns": [{"steps": [react(":white_check_mark:")]}]})),
        )
        .await;
    let ping = h.say("@check did CI pass?").await;
    h.wait_for(
        "check reaction",
        |e| matches!(e, CoreEvent::Reaction { member, added: true, .. } if *member == check.id),
    )
    .await;
    settled_all(&h).await;
    assert_eq!(
        h.obligation(check.id, ping.id).await,
        Some(ObligationState::Satisfied)
    );
    assert_eq!(resolved_kind(&h, ping.id).await.as_deref(), Some("react"));
    assert!(h.by(check.id).await.is_empty(), "a reaction posts nothing");
    let st = h.core.status(check.id, h.main).await.unwrap();
    assert_ne!(
        st.presence.as_deref(),
        Some("read, chose not to reply"),
        "reacted is not ignored"
    );
    // The prompt named the answering emoji.
    assert!(
        h.prompts("check")[0].contains("✅ or 👍 answers it"),
        "{}",
        h.prompts("check")[0]
    );

    // 💀 is recorded but doesn't answer: the obligation stays open during the
    // turn and the usual turn-end rules apply. Final text is private, so with
    // no explicit reply the ping is ignored; with no text it is ignored too.
    let skull = h
        .agent(
            "skull",
            script(json!({"turns": [{"steps": [react("💀"), {"text": "Ouch."}]}]})),
        )
        .await;
    let ping2 = h.say("@skull I broke CI again").await;
    settled_all(&h).await;
    assert_eq!(
        h.obligation(skull.id, ping2.id).await,
        Some(ObligationState::Ignored)
    );
    assert!(h.by(skull.id).await.is_empty(), "final text stays private");
    assert_eq!(
        h.count("SELECT COUNT(*) FROM reactions WHERE emoji = '💀'")
            .await,
        1
    );

    let quiet = h
        .agent(
            "quiet",
            script(json!({"turns": [{"steps": [react("💀")]}]})),
        )
        .await;
    let ping3 = h.say("@quiet I broke it again").await;
    settled_all(&h).await;
    assert_eq!(
        h.obligation(quiet.id, ping3.id).await,
        Some(ObligationState::Ignored)
    );

    // 👀 ("on it") holds the obligation during the turn; with no final text
    // the turn still counts as handled, not ignored.
    let eyes = h
        .agent(
            "eyes",
            script(json!({"turns": [{"steps": [react(":eyes:")]}]})),
        )
        .await;
    let ping4 = h.say("@eyes can you look").await;
    settled_all(&h).await;
    assert_eq!(
        h.obligation(eyes.id, ping4.id).await,
        Some(ObligationState::Satisfied)
    );
    assert_eq!(resolved_kind(&h, ping4.id).await.as_deref(), Some("react"));

    // No reaction and no text is still `ignored`.
    let mute = h
        .agent("mute", script(json!({"turns": [{"steps": []}]})))
        .await;
    let ping5 = h.say("@mute hello?").await;
    settled_all(&h).await;
    assert_eq!(
        h.obligation(mute.id, ping5.id).await,
        Some(ObligationState::Ignored)
    );

    // Taking the reaction back later doesn't reopen anything and wakes
    // nobody: no new prompt for @check, whose other prompts are the
    // broadcast hearings (STRM-536) of the messages above.
    let prompts_before_remove = h.prompts("check").len();
    h.core.react(check.id, ping.id, "✅", false).await.unwrap();
    assert_eq!(
        h.obligation(check.id, ping.id).await,
        Some(ObligationState::Satisfied)
    );
    h.advance(10 * 60 * 1000).await;
    assert_eq!(
        h.prompts("check").len(),
        prompts_before_remove,
        "never retried"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_own_list_wins_over_the_project_setting() {
    let mut h = Harness::new().await;
    // The project says only 🚀 answers; @own says only 💀 does.
    let set = h
        .core
        .set_ping_answer_reactions(project_id(), Some(vec![":rocket:".into()]))
        .await
        .unwrap();
    assert_eq!(set, vec!["🚀"]);
    assert_eq!(
        h.core.ping_answer_reactions(project_id()).await.unwrap(),
        Some(vec!["🚀".to_string()])
    );
    let own = h
        .agent_answering(
            "own",
            script(json!({"turns": [{"steps": [react("💀")]}, {"steps": [react("🚀")]}]})),
            &["💀"],
        )
        .await;
    let proj = h
        .agent(
            "proj",
            script(json!({"turns": [{"steps": [react("🚀")]}, {"steps": [react("✅")]}]})),
        )
        .await;
    let p1 = h.say("@own @proj ship?").await;
    settled(&mut h, 2).await;
    assert_eq!(
        h.obligation(own.id, p1.id).await,
        Some(ObligationState::Satisfied)
    );
    assert_eq!(
        h.obligation(proj.id, p1.id).await,
        Some(ObligationState::Satisfied)
    );
    // The other way round: 🚀 doesn't answer for @own, ✅ (the default) not
    // for @proj while the project setting is in force.
    let p2 = h.say("@own @proj and now?").await;
    settled(&mut h, 4).await;
    assert_eq!(
        h.obligation(own.id, p2.id).await,
        Some(ObligationState::Ignored)
    );
    assert_eq!(
        h.obligation(proj.id, p2.id).await,
        Some(ObligationState::Ignored)
    );
    // chat_context tells each agent its own list.
    let ctx = tool(&h, own.id, "chat_context", json!({})).await;
    assert_eq!(ctx["ping_answer_reactions"], json!(["💀"]));
    let ctx = tool(&h, proj.id, "chat_context", json!({})).await;
    assert_eq!(ctx["ping_answer_reactions"], json!(["🚀"]));

    // Clearing the project setting goes back to the default.
    let cleared = h
        .core
        .set_ping_answer_reactions(project_id(), None)
        .await
        .unwrap();
    assert_eq!(cleared, vec!["✅", "👍"]);
    assert_eq!(
        h.core.ping_answer_reactions(project_id()).await.unwrap(),
        None
    );
    let ctx = tool(&h, proj.id, "chat_context", json!({})).await;
    assert_eq!(ctx["ping_answer_reactions"], json!(["✅", "👍"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wildcard_lets_any_emoji_but_eyes_answer() {
    let mut h = Harness::new().await;
    h.core
        .set_ping_answer_reactions(project_id(), Some(vec!["*".into()]))
        .await
        .unwrap();
    let skull = h
        .agent(
            "skull",
            script(json!({"turns": [{"steps": [react("💀")]}]})),
        )
        .await;
    let ping = h.say("@skull I broke CI again").await;
    settled(&mut h, 1).await;
    assert_eq!(
        h.obligation(skull.id, ping.id).await,
        Some(ObligationState::Satisfied)
    );
    assert_eq!(resolved_kind(&h, ping.id).await.as_deref(), Some("react"));
    assert!(
        h.prompts("skull")[0].contains("any emoji but 👀 answers it"),
        "{}",
        h.prompts("skull")[0]
    );
    // chat_react says whether it answered.
    let other = h.say("another").await;
    let r = tool(
        &h,
        skull.id,
        "chat_react",
        json!({"message_id": other.id.0, "emoji": "🎉"}),
    )
    .await;
    assert_eq!(r["answers_pings"], json!(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eyes_always_keeps_the_obligation_open_during_the_turn() {
    let mut h = Harness::new().await;
    // Even when every emoji answers (project "*" and the agent's own "*"),
    // 👀 leaves the reply owed during the turn. Final text stays private, so
    // the obligation is ignored when the turn completes without an explicit
    // reply.
    h.core
        .set_ping_answer_reactions(project_id(), Some(vec!["*".into()]))
        .await
        .unwrap();
    let eyes = h
        .agent_answering(
            "eyes",
            script(json!({"turns": [{"steps": [react("👀"), {"text": "Looking now."}]}]})),
            &["*"],
        )
        .await;
    let ping = h.say("@eyes can you look").await;
    settled(&mut h, 1).await;
    assert_eq!(
        h.obligation(eyes.id, ping.id).await,
        Some(ObligationState::Satisfied)
    );
    assert!(h.by(eyes.id).await.is_empty(), "final text stays private");
    let other = h.say("another").await;
    let r = tool(
        &h,
        eyes.id,
        "chat_react",
        json!({"message_id": other.id.0, "emoji": ":eyes:"}),
    )
    .await;
    assert_eq!(r["answers_pings"], json!(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_list_is_rejected_whole_with_every_bad_entry_named() {
    let h = Harness::new().await;
    h.core
        .set_ping_answer_reactions(project_id(), Some(vec!["👍".into()]))
        .await
        .unwrap();
    let err = h
        .core
        .set_ping_answer_reactions(
            project_id(),
            Some(vec!["✅".into(), "lol".into(), "👀".into(), "".into()]),
        )
        .await
        .unwrap_err();
    assert!(err.contains("invalid ping_answer_reactions"), "{err}");
    assert!(err.contains("\"lol\""), "{err}");
    assert!(err.contains("\"👀\""), "{err}");
    assert!(err.contains("never answers a ping"), "{err}");
    // Nothing was written: the old setting stands.
    assert_eq!(
        h.core.ping_answer_reactions(project_id()).await.unwrap(),
        Some(vec!["👍".to_string()])
    );
    // A project core doesn't know is refused too.
    let unknown = ProjectId::parse("11111111-2222-4333-8444-555555555555").unwrap();
    let err = h
        .core
        .set_ping_answer_reactions(unknown, Some(vec!["✅".into()]))
        .await
        .unwrap_err();
    assert_eq!(err, "no such project");
    // A stored value that no longer parses (hand-edited) counts as unset.
    h.core
        .with_engine(|e, _| {
            let p = project_id();
            let ws = e.store().project_workspace(&p).unwrap();
            ws.execute(
                "UPDATE project_settings SET value = '[\"nope\"]' WHERE key = 'ping_answer_reactions'",
                [],
            )
            .unwrap();
        })
        .await
        .unwrap();
    assert_eq!(
        h.core.ping_answer_reactions(project_id()).await.unwrap(),
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reaction_wakes_nobody_not_even_the_author() {
    let mut h = Harness::new().await;
    let poster = h
        .agent(
            "poster",
            script(json!({"turns": [{"steps": [send_reply("Shipped.")]}, {"steps": []}]})),
        )
        .await;
    let other = h
        .agent("other", script(json!({"turns": [{"steps": []}]})))
        .await;
    h.say("@poster ship it").await;
    let shipped = h.wait_message("poster's reply", Some(poster.id)).await;
    settled_all(&h).await; // @poster's mention wake and @other's broadcast
    h.quiesce().await;
    let batches = h.count("SELECT COUNT(*) FROM batches").await;
    let triggers = h.count("SELECT COUNT(*) FROM triggers").await;

    // A human and another agent react to the poster's message; the poster
    // is mentioned nowhere and replied to by no one.
    h.core.react(h.hx.id, shipped.id, "🎉", true).await.unwrap();
    h.core
        .react(other.id, shipped.id, "💀", true)
        .await
        .unwrap();
    // A reaction on a message that mentions an agent wakes that agent no
    // more than any other.
    let mention = h
        .core
        .post(poster.id, h.main, "thanks @other", None)
        .await
        .unwrap();
    settled_all(&h).await; // @other's own wake from the mention
    let after_mention_batches = h.count("SELECT COUNT(*) FROM batches").await;
    let after_mention_triggers = h.count("SELECT COUNT(*) FROM triggers").await;
    h.core.react(h.hx.id, mention.id, "👍", true).await.unwrap();
    h.advance(60_000).await;

    assert_eq!(after_mention_batches, batches + 1);
    assert_eq!(after_mention_triggers, triggers + 1);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM batches").await,
        after_mention_batches,
        "no batch for any reaction"
    );
    assert_eq!(
        h.count("SELECT COUNT(*) FROM triggers").await,
        after_mention_triggers,
        "no trigger for any reaction"
    );
    assert_eq!(h.prompts("poster").len(), 1, "the author is not woken");
    assert_eq!(
        h.prompts("other").len(),
        3,
        "two broadcasts (the ping and poster's reply) and the mention reached @other; reactions woke nobody"
    );
    let st = h.core.status(poster.id, h.main).await.unwrap();
    assert_ne!(st.glow, Glow::Unresponsive);
    // The UI still hears about each one.
    for member in [h.hx.id, other.id] {
        h.wait_for(
            "reaction event",
            |e| matches!(e, CoreEvent::Reaction { member: m, message, added: true, .. } if *m == member && *message == shipped.id),
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_and_remove_are_idempotent() {
    let mut h = Harness::new().await;
    let m = h.say("ship it").await;
    let first = h.core.react(h.hx.id, m.id, "👍", true).await.unwrap();
    assert!(first.changed);
    // The same emoji again, and its shortcode: no change, no event.
    let again = h.core.react(h.hx.id, m.id, ":+1:", true).await.unwrap();
    assert!(!again.changed);
    assert_eq!(&*again.emoji, "👍");
    assert_eq!(h.count("SELECT COUNT(*) FROM reactions").await, 1);
    // A second, different emoji from the same member is its own reaction.
    assert!(
        h.core
            .react(h.hx.id, m.id, "💀", true)
            .await
            .unwrap()
            .changed
    );
    assert_eq!(h.count("SELECT COUNT(*) FROM reactions").await, 2);

    assert!(
        h.core
            .react(h.hx.id, m.id, "👍", false)
            .await
            .unwrap()
            .changed
    );
    assert!(
        !h.core
            .react(h.hx.id, m.id, "👍", false)
            .await
            .unwrap()
            .changed
    );
    assert_eq!(h.count("SELECT COUNT(*) FROM reactions").await, 1);

    h.quiesce().await;
    h.drain();
    let events: Vec<(bool, String)> = h
        .seen
        .iter()
        .filter_map(|e| match e {
            CoreEvent::Reaction { emoji, added, .. } => Some((*added, emoji.to_string())),
            _ => None,
        })
        .collect();
    assert_eq!(
        events,
        vec![
            (true, "👍".to_string()),
            (true, "💀".to_string()),
            (false, "👍".to_string())
        ],
        "one event per real change"
    );

    // Not an emoji, or not something this member can see.
    assert_eq!(
        h.core.react(h.hx.id, m.id, "nice", true).await.unwrap_err(),
        PostError::InvalidEmoji
    );
    assert_eq!(
        h.core
            .react(h.hx.id, MessageId(9_999), "👍", true)
            .await
            .unwrap_err(),
        PostError::UnknownMessage
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_see_reactions_in_read_context_and_tools() {
    let mut h = Harness::new().await;
    let bot = h
        .agent("bot", script(json!({"turns": [{"steps": []}]})))
        .await;
    let m = h.say("deploy is green").await;
    h.core.react(h.hx.id, m.id, "✅", true).await.unwrap();

    // chat_react adds and removes, and reports the message's reactions.
    let added = tool(
        &h,
        bot.id,
        "chat_react",
        json!({"message_id": m.id.0, "emoji": "✅"}),
    )
    .await;
    assert_eq!(added["changed"], json!(true));
    assert_eq!(
        added["reactions"],
        json!([{"emoji": "✅", "count": 2, "by": ["hx", "bot"]}])
    );
    let removed = tool(
        &h,
        bot.id,
        "chat_react",
        json!({"message_id": m.id.0, "emoji": "✅", "remove": true}),
    )
    .await;
    assert_eq!(removed["changed"], json!(true));
    assert_eq!(removed["removed"], json!(true));
    let removed_again = tool(
        &h,
        bot.id,
        "chat_react",
        json!({"message_id": m.id.0, "emoji": "✅", "remove": true}),
    )
    .await;
    assert_eq!(removed_again["changed"], json!(false));
    tool(
        &h,
        bot.id,
        "chat_react",
        json!({"message_id": m.id.0, "emoji": "skull"}),
    )
    .await;

    let read = tool(&h, bot.id, "chat_read", json!({"after_seq": 0})).await;
    let view = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == json!(m.id.0))
        .unwrap()
        .clone();
    assert_eq!(
        view["reactions"],
        json!([
            {"emoji": "✅", "count": 1, "by": ["hx"]},
            {"emoji": "💀", "count": 1, "by": ["bot"]}
        ])
    );

    let ctx = tool(&h, bot.id, "chat_context", json!({})).await;
    let recent = ctx["recent_reactions"].as_array().unwrap();
    let summaries: Vec<&str> = recent
        .iter()
        .map(|r| r["summary"].as_str().unwrap())
        .collect();
    assert_eq!(
        summaries,
        vec![
            format!("Hx reacted ✅ to #{}", m.seq),
            format!("bot reacted 💀 to #{}", m.seq)
        ]
    );

    // A word is refused with a readable error.
    let scope = mcp::Scope {
        agent: bot.id,
        channel: h.main,
        epoch: 0,
    };
    let err = h
        .core
        .with_engine(move |e, now| {
            mcp::call_tool(
                e,
                now,
                scope,
                "chat_react",
                &json!({"message_id": m.id.0, "emoji": "lol"}),
            )
        })
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.0.starts_with("invalid_emoji"), "{}", err.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompts_show_reactions_compactly() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({"turns": [
                {"steps": []},
                {"steps": [send_reply("On it.")]},
                {"steps": []}
            ]})),
        )
        .await;
    // The untargeted note is heard as a broadcast (STRM-536, turn 1, silent);
    // the reaction lands before the mention, whose prompt shows the note as
    // the reply parent, carrying its reaction on the line.
    let note = h.say("the flaky test is back").await;
    h.core.react(h.hx.id, note.id, "💀", true).await.unwrap();
    let ping = h.say_reply("@bot can you look", note.id).await;
    let prompts = h.wait_prompts("bot", 2).await;
    assert!(
        prompts[1].contains("the flaky test is back [💀 @hx]"),
        "reactions ride on the message line: {}",
        prompts[1]
    );
    assert!(
        prompts[1].contains("react with chat_react"),
        "the owed line mentions reacting: {}",
        prompts[1]
    );
    let reply = h.wait_message("reply", Some(bot.id)).await;
    settled_all(&h).await;

    // After the turn: a reaction on the ping (already read) and one on the
    // bot's own reply. Neither wakes it; the next prompt carries both.
    h.advance(1_000).await;
    let prompts_before_react = h.prompts("bot").len();
    h.core.react(h.hx.id, ping.id, "👍", true).await.unwrap();
    h.core.react(h.hx.id, reply.id, "🎉", true).await.unwrap();
    h.advance(1_000).await;
    assert_eq!(
        h.prompts("bot").len(),
        prompts_before_react,
        "reactions don't wake"
    );
    h.say("@bot thanks").await;
    let prompts = h.wait_prompts("bot", 3).await;
    let p = &prompts[2];
    assert!(
        p.contains(&format!(
            "Reactions since you last read: 👍 @hx on #{}",
            ping.seq
        )),
        "older message's reaction gets its own line: {p}"
    );
    assert!(
        p.contains("On it. [🎉 @hx]"),
        "shown messages carry theirs inline: {p}"
    );
    assert!(
        !p.contains(&format!("🎉 @hx on #{}", reply.seq)),
        "not listed twice: {p}"
    );
}

/// A roster model member through a scripted fake ACP harness.
async fn model_member(h: &Harness, name: &str, script: fake::Script) -> Member {
    let agent = FakeAgent::new(script);
    let adapter = Arc::new(AcpAdapter::new(Arc::new(FnTransport(
        format!("fake:{name}"),
        move || fake::in_process(agent.clone()),
    ))));
    let added = h
        .core
        .add_model_member(
            MemberSpec {
                harness: "fx".into(),
                model: Some(name.to_lowercase()),
                model_name: name.into(),
                adapter,
                cwd: Some(std::env::temp_dir()),
            },
            h.main,
        )
        .await
        .unwrap();
    // These tests are about reactions/broadcasts, not lifecycle activation.
    activate_agent(&h.core, added.member.id).await;
    added.member
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_roster_members_own_list_wins_over_the_project_setting() {
    let mut h = Harness::new().await;
    h.core
        .set_ping_answer_reactions(project_id(), Some(vec!["🚀".into()]))
        .await
        .unwrap();
    let mm = model_member(
        &h,
        "Skull One",
        script(json!({"turns": [{"steps": [react("💀")]}, {"steps": [react("🚀")]}]})),
    )
    .await;
    // No own list yet: the project's applies.
    assert_eq!(
        h.core.member_ping_answer_reactions(mm.id).await.unwrap(),
        None
    );
    let ctx = tool(&h, mm.id, "chat_context", json!({})).await;
    assert_eq!(ctx["ping_answer_reactions"], json!(["🚀"]));

    let set = h
        .core
        .set_member_ping_answer_reactions(mm.id, Some(vec![":skull:".into()]))
        .await
        .unwrap();
    assert_eq!(set, Some(vec!["💀".to_string()]));
    assert_eq!(
        h.core.member_ping_answer_reactions(mm.id).await.unwrap(),
        Some(vec!["💀".to_string()])
    );
    let ctx = tool(&h, mm.id, "chat_context", json!({})).await;
    assert_eq!(ctx["ping_answer_reactions"], json!(["💀"]));

    // 💀 answers for the member; the project's 🚀 no longer does.
    let p1 = h.say(&format!("@{} ship?", mm.handle)).await;
    settled(&mut h, 1).await;
    assert_eq!(
        h.obligation(mm.id, p1.id).await,
        Some(ObligationState::Satisfied)
    );
    let p2 = h.say(&format!("@{} and now?", mm.handle)).await;
    settled(&mut h, 2).await;
    assert_eq!(
        h.obligation(mm.id, p2.id).await,
        Some(ObligationState::Ignored)
    );

    // Same validation as agents.json: 👀 in a list is refused whole.
    let err = h
        .core
        .set_member_ping_answer_reactions(mm.id, Some(vec!["✅".into(), "👀".into()]))
        .await
        .unwrap_err();
    assert!(err.contains("invalid ping_answer_reactions"), "{err}");
    assert_eq!(
        h.core.member_ping_answer_reactions(mm.id).await.unwrap(),
        Some(vec!["💀".to_string()])
    );

    // Clearing it follows the project again, then the default.
    let cleared = h
        .core
        .set_member_ping_answer_reactions(mm.id, None)
        .await
        .unwrap();
    assert_eq!(cleared, None);
    let ctx = tool(&h, mm.id, "chat_context", json!({})).await;
    assert_eq!(ctx["ping_answer_reactions"], json!(["🚀"]));
    h.core
        .set_ping_answer_reactions(project_id(), None)
        .await
        .unwrap();
    let ctx = tool(&h, mm.id, "chat_context", json!({})).await;
    assert_eq!(ctx["ping_answer_reactions"], json!(["✅", "👍"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_json_lists_still_win_and_plain_agents_have_no_member_slot() {
    let mut h = Harness::new().await;
    let own = h
        .agent_answering("own", script(json!({"turns": []})), &["✅"])
        .await;
    let err = h
        .core
        .set_member_ping_answer_reactions(own.id, Some(vec!["💀".into()]))
        .await
        .unwrap_err();
    assert!(err.contains("not a roster model member"), "{err}");
    let ctx = tool(&h, own.id, "chat_context", json!({})).await;
    assert_eq!(ctx["ping_answer_reactions"], json!(["✅"]));

    // Order: agents.json list, then the member's own, then the project.
    let mm = model_member(&h, "Order Two", script(json!({"turns": []}))).await;
    h.core
        .set_ping_answer_reactions(project_id(), Some(vec!["🚀".into()]))
        .await
        .unwrap();
    h.core
        .set_member_ping_answer_reactions(mm.id, Some(vec!["*".into()]))
        .await
        .unwrap();
    let main = h.main;
    let (member, file) = h
        .core
        .with_engine(move |e, _| {
            let member = e.ping_answers(mm.id, main).to_list();
            let list = reaction::PingAnswers::parse(&["👍"]).unwrap();
            e.set_agent_ping_answers(mm.id, Some(list));
            (member, e.ping_answers(mm.id, main).to_list())
        })
        .await
        .unwrap();
    assert_eq!(member, vec!["*"]);
    assert_eq!(file, vec!["👍"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untargeted_messages_wake_agents_without_reply_obligations() {
    let mut h = Harness::new().await;
    let bot = h
        .agent("bot", script(json!({"turns": [{"steps": []}]})))
        .await;
    let message = h.say("the flaky test is back").await;
    let prompts = h.wait_prompts("bot", 1).await;
    assert!(
        prompts[0].contains("posted a message"),
        "untargeted messages are identified as broadcasts: {}",
        prompts[0]
    );
    assert!(prompts[0].contains("No reply is owed."), "{}", prompts[0]);
    assert_eq!(h.obligation(bot.id, message.id).await, None);
    settled(&mut h, 1).await;
    assert_eq!(h.prompts("bot").len(), 1);
}
