//! The ACP **v2 draft** client path (`acp_v2.rs`) end to end against the
//! scripted fake agent in v2 mode (`"protocol": 2`, see `chaos_core::fake`),
//! through the real engine, store, host and chat MCP server (see `common`),
//! plus the `fake-acp-agent` binary speaking raw v2 JSON-RPC over stdio.
//!
//! Before the fake had a v2 mode, the v2 client path was covered only by the
//! recorded claude-agent-acp transcripts in `replay.rs` (signed out, so no
//! agent output, tool calls or permission requests).

mod common;

use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use chaos_core::{
    engine::CoreEvent,
    execution_mode::{ExecutionMode, ModeScope},
    host::HostConfig,
    types::*,
};
use common::*;
use serde_json::{Value, json};

/// A v2-mode script with these turns.
fn v2(turns: Value) -> chaos_core::fake::Script {
    script(json!({"protocol": 2, "turns": turns}))
}

fn batches_in(state: &'static str, n: i64) -> impl Fn(&rusqlite::Connection) -> bool + Clone {
    move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM batches WHERE state = ?1",
            [state],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            == n
    }
}

async fn outcomes(h: &Harness) -> Vec<(String, Option<String>)> {
    h.core
        .with_engine(|e, _| {
            for proj in e.store().projects().unwrap_or_default() {
                if let Ok(ag) = e.store().project_agents(&proj.id)
                    && let Ok(mut st) = ag.prepare("SELECT state, outcome FROM batches ORDER BY id")
                    && let Ok(rows) = st.query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                {
                    let v: Vec<_> = rows.map(Result::unwrap).collect();
                    if !v.is_empty() || e.store().projects().unwrap_or_default().len() == 1 {
                        return v;
                    }
                }
            }
            vec![]
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_agent_is_negotiated_and_replies_through_the_chat_tools() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                send_reply("on it: the flake is a timezone bug"),
                {"text": "I replied in the channel."}
            ]}])),
        )
        .await;
    let ping = h.say("@bot why is CI red?").await;
    let reply = h.wait_message("bot's reply", Some(bot.id)).await;
    assert_eq!(reply.reply_to, Some(ping.id));
    assert_eq!(reply.origin, Origin::ChatTool);
    h.until("batch settled", batches_in("settled", 1)).await;
    h.quiesce().await;

    let adapter = h.agents["bot"].2.clone();
    assert_eq!(
        adapter.negotiated_version(),
        Some(2),
        "v2 offered first and selected: no v1 fallback"
    );
    assert_eq!(
        h.fake("bot").observed.lock().unwrap().protocols,
        vec![2],
        "one initialize, answered on v2"
    );
    let sessions = h.fake("bot").observed.lock().unwrap().sessions.clone();
    assert_eq!(sessions.len(), 1);
    let servers = sessions[0]["mcpServers"].as_array().unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(
        servers[0]["type"],
        json!("http"),
        "the v2 capability was read"
    );
    assert_eq!(servers[0]["name"], json!("chaos-control"));

    assert_eq!(h.by(bot.id).await.len(), 1, "one reply, no fallback");
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Satisfied)
    );
    assert_eq!(
        outcomes(&h).await,
        vec![("settled".to_string(), Some("Completed".to_string()))]
    );
}

/// Keyed upserts: chunks and an `agent_message` snapshot of the same message
/// are one message (the snapshot replaces, never appends); a tool call's
/// `completed` upsert arriving after the next message has started neither
/// clears that message nor counts as a new tool call. Final turn text is kept
/// private unless the agent explicitly posts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_final_text_stays_private_across_keyed_message_and_tool_call_upserts() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"text": "Looking at the logs."},
                {"tool_call": "Reading the CI logs"},
                {"gate": "look"},
                // Agent message 1 starts; the fake then upserts the tool call
                // to `completed`, after this text.
                {"text": "The flake is "},
                {"text": "a timezne bug."},
                // A snapshot of message 1 with the typo fixed.
                {"agent_message": "The flake is a timezone bug."},
                {"text": " Fix in #12."}
            ]}])),
        )
        .await;
    let ping = h.say("@bot why is CI red?").await;
    h.until("turn accepted", batches_in("accepted", 1)).await;
    // Accepted fires on the first text chunk; the tool-call label is a later
    // event. Wait for the presence event instead of racing it.
    let st = {
        let (main, bot_id) = (h.main, bot.id);
        match h
            .wait_for("tool-call presence", |e| {
                matches!(e, CoreEvent::Agent(s) if s.agent == bot_id
                    && s.channel == main
                    && s.presence.as_deref() == Some("working: Reading the CI logs"))
            })
            .await
        {
            CoreEvent::Agent(s) => s,
            _ => unreachable!(),
        }
    };
    assert_eq!(st.glow, Glow::Active);
    assert_eq!(
        st.presence.as_deref(),
        Some("working: Reading the CI logs"),
        "a new v2 tool call is the agent's activity"
    );
    h.fake("bot").gates.open("look");

    h.until("batch settled", batches_in("settled", 1)).await;
    h.quiesce().await;
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Ignored)
    );
    assert!(
        h.by(bot.id).await.is_empty(),
        "final text is not auto-posted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_permission_read_is_auto_allowed_without_prompt() {
    // Built-in reads are auto-allowed: the agent's own allow option is selected at
    // once, with no note, prompt or queue. (MCP-origin / unknown-provenance reads
    // are not auto-allowed; see STRM-924.)
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission_kind": {"title": "List files", "kind": "read", "name": "Read", "raw_input": {"path": "src/main.rs"}}},
                {"text": "Listed files."}
            ]}])),
        )
        .await;
    let ping = h.say("@bot list the files").await;
    h.until("batch settled", batches_in("settled", 1)).await;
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
async fn v2_permission_chat_tool_is_auto_allowed_with_server_session() {
    // Devin asks permission for Chaos's own chat MCP tools on every call;
    // answer with its `allow_server_session` option instead of stalling on a
    // broker decision (STRM-944).
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission_kind": {
                    "title": "Call chat_context",
                    "kind": "other",
                    "name": "mcp__chaos-control__chat_context",
                    "server_session": true
                }},
                {"text": "Read the room."}
            ]}])),
        )
        .await;
    let ping = h.say("@bot check the room").await;
    h.until("batch settled", batches_in("settled", 1)).await;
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
async fn v2_permission_chat_tool_without_server_session_is_auto_allowed_once() {
    // Most harnesses ask on every MCP call and offer no
    // `allow_server_session` option; answer their one-time allow instead of
    // carding the user for Chaos's own chat tools (Hx #2209).
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission_kind": {
                    "title": "Call chat_context",
                    "kind": "other",
                    "name": "mcp__chaos-control__chat_context",
                    "server_session": false
                }},
                {"text": "Read the room."}
            ]}])),
        )
        .await;
    let ping = h.say("@bot check the room").await;
    h.until("batch settled", batches_in("settled", 1)).await;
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
async fn v2_permission_chat_tool_name_with_execute_kind_is_still_asked() {
    // An execute-kind ask is never auto-answered by name alone (STRM-944
    // review): exec/edit prompts stay on the broker/mode rules.
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission_kind": {
                    "title": "Run a command",
                    "kind": "execute",
                    "name": "mcp__chaos-control__chat_context",
                    "server_session": true
                }},
                {"text": "Done."}
            ]}])),
        )
        .await;
    let _ping = h.say("@bot run something").await;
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
async fn v2_permission_non_read_is_asked_and_not_auto_allowed() {
    // Approval-required, non-read requests are surfaced through the approval
    // broker; the agent is not answered without a user decision.
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission": "rm -rf build/"},
                {"text": "Deleted build/."}
            ]}])),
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
async fn v2_unverified_provider_fails_closed_in_yolo() {
    // Only acp_v1:codex is trusted here, so a v2 codex request is unverified:
    // even yolo must leave it on the approval card, never auto-allow it.
    let mut h = Harness::new_with_config(HostConfig {
        mode_verified_providers: vec!["acp_v1:codex".to_string()],
        ..Default::default()
    })
    .await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission_kind": {
                    "title": "Edit file",
                    "kind": "edit",
                    "name": "Edit",
                    "raw_input": {},
                    "locations": ["src/main.rs"]
                }},
                {"text": "Done."}
            ]}])),
        )
        .await;
    h.core
        .set_execution_mode(
            ModeScope::Chat,
            &h.main.0.to_string(),
            Some(ExecutionMode::Yolo),
            "hx",
        )
        .await
        .unwrap();
    let _ping = h.say("@bot edit the file").await;
    h.wait_for(
        "unverified v2 edit asks even in yolo",
        |e| matches!(e, CoreEvent::ApprovalRequested(a) if a.agent == bot.id),
    )
    .await;
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert!(
        outcomes.is_empty(),
        "unverified v2 path must not auto-allow: {outcomes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_verified_codex_yolo_auto_allows_safe_edit() {
    // Default verified providers include acp_v2:codex (live-verified with
    // codex-acp 2.18.0): a safe edit is auto-allowed under yolo, no card.
    let mut h = Harness::new().await;
    let _bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"permission_kind": {
                    "title": "Edit file",
                    "kind": "edit",
                    "name": "Edit",
                    "raw_input": {},
                    "locations": ["src/main.rs"]
                }},
                {"text": "Done."}
            ]}])),
        )
        .await;
    h.core
        .set_execution_mode(
            ModeScope::Chat,
            &h.main.0.to_string(),
            Some(ExecutionMode::Yolo),
            "hx",
        )
        .await
        .unwrap();
    h.say("@bot edit the file").await;
    h.until("turn settled after auto-allow", batches_in("settled", 1))
        .await;
    let outcomes = h
        .fake("bot")
        .observed
        .lock()
        .unwrap()
        .permission_outcomes
        .clone();
    assert_eq!(
        outcomes.len(),
        1,
        "yolo answered the safe edit: {outcomes:?}"
    );
    assert_eq!(outcomes[0]["outcome"]["optionId"], json!("allow"));
    h.drain();
    assert!(
        !h.seen
            .iter()
            .any(|e| matches!(e, CoreEvent::ApprovalRequested(_))),
        "yolo must not prompt for a safe verified v2 edit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_codex_session_must_report_read_only() {
    // The read-only launch pin is unverified unless session/new reports it;
    // a codex v2 session that reports another mode must fail closed.
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            script(json!({
                "protocol": 2,
                "session_mode": "agent",
                "turns": [{"steps": [{"text": "should not run"}]}]
            })),
        )
        .await;
    let _ping = h.say("@bot hello").await;
    let status = h
        .wait_for("red configuration error", |e| {
            matches!(e, CoreEvent::Agent(s) if s.agent == bot.id && s.glow == Glow::Unresponsive)
        })
        .await;
    let CoreEvent::Agent(status) = status else {
        unreachable!()
    };
    assert!(
        status
            .presence
            .as_deref()
            .is_some_and(|p| p.contains("read-only session mode")),
        "expected the read-only config error, got: {:?}",
        status.presence
    );
    assert!(h.by(bot.id).await.is_empty());
    assert!(
        h.fake("bot").observed.lock().unwrap().prompts.is_empty(),
        "the prompt must not reach a session that failed the read-only check"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_interrupt_ends_the_turn_cancelled_and_unmet() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([
                {"steps": [
                    {"text": "Looking into it."},
                    {"tool_call": "Reading the CI logs"},
                    {"gate": "never"},
                    {"text": "Found it."}
                ]},
                {"steps": [{"text": "second: all green"}]}
            ])),
        )
        .await;
    let first = h.say("@bot why is CI red?").await;
    h.until("turn accepted", batches_in("accepted", 1)).await;
    h.core.interrupt(bot.id, h.main);
    h.until("turn settled", batches_in("settled", 1)).await;
    assert_eq!(h.fake("bot").observed.lock().unwrap().cancels, 1);
    assert_eq!(
        outcomes(&h).await,
        vec![("settled".to_string(), Some("Cancelled".to_string()))]
    );
    assert_eq!(
        h.obligation(bot.id, first.id).await,
        Some(ObligationState::Unmet)
    );
    assert!(h.by(bot.id).await.is_empty(), "no reply, no fallback");

    // The next turn on the same v2 session runs normally; final text remains
    // private and the obligation is ignored.
    let second = h.say("@bot and now?").await;
    h.until("both turns settled", batches_in("settled", 2))
        .await;
    assert_eq!(
        h.obligation(bot.id, second.id).await,
        Some(ObligationState::Ignored)
    );
    assert!(h.by(bot.id).await.is_empty(), "no automatic fallback reply");
    assert_eq!(h.fake("bot").observed.lock().unwrap().sessions.len(), 1);
}

/// A scripted error after acceptance ends the v2 turn `idle` with an `error`
/// stop: a failed, accepted turn, never re-sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_error_stop_after_acceptance_is_not_retried() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([{"steps": [
                {"text": "Starting."},
                {"error": "model overloaded"}
            ]}])),
        )
        .await;
    let ping = h.say("@bot run it").await;
    let note = h.wait_message("system note", None).await;
    assert!(
        note.body
            .contains("@bot stopped before finishing (model overloaded)"),
        "{}",
        note.body
    );
    h.until("batch failed", batches_in("failed", 1)).await;
    assert_eq!(
        h.obligation(bot.id, ping.id).await,
        Some(ObligationState::Unmet)
    );
    for _ in 0..6 {
        h.advance(60_000).await;
    }
    assert_eq!(h.prompts("bot").len(), 1, "accepted, so never re-sent");
    assert_eq!(h.count("SELECT attempts FROM batches").await, 1);
    assert!(h.by(bot.id).await.is_empty());
}

async fn failure_notes(h: &Harness) -> Vec<String> {
    h.history()
        .await
        .into_iter()
        .filter(|m| m.origin == Origin::System)
        .map(|m| m.body.to_string())
        .collect()
}

/// One chat notice per failure episode: an identical failure after accept is
/// not repeated, a materially different one is, and a completed turn re-arms
/// the notice for a later new failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_identical_failures_post_one_notice_and_recovery_rearms_it() {
    let mut h = Harness::new().await;
    let bot = h
        .agent(
            "bot",
            v2(json!([
                {"steps": [{"text": "Starting."}, {"error": "model overloaded"}]},
                {"steps": [{"text": "Starting."}, {"error": "model overloaded"}]},
                {"steps": [{"text": "Starting."}, {"error": "model overloaded"}]},
                {"steps": [{"text": "Starting."}, {"error": "quota exhausted"}]},
                {"steps": [send_reply("back")]},
                {"steps": [{"text": "Starting."}, {"error": "model overloaded"}]}
            ])),
        )
        .await;

    h.say("@bot one").await;
    h.until("first failure", batches_in("failed", 1)).await;
    h.advance(2_000).await; // past the first backoff
    h.say("@bot two").await;
    h.until("second failure", batches_in("failed", 2)).await;
    let notes = failure_notes(&h).await;
    assert_eq!(notes.len(), 1, "identical failure is not repeated");
    assert!(notes[0].contains("model overloaded"), "{}", notes[0]);

    // Third identical failure turns it red; the notice is still not repeated.
    h.advance(6_000).await; // past the second backoff
    h.say("@bot three").await;
    h.until("third failure", batches_in("failed", 3)).await;
    assert_eq!(failure_notes(&h).await.len(), 1);

    // A ping retries once; a materially different error is announced.
    h.say("@bot four").await;
    h.until("fourth failure", batches_in("failed", 4)).await;
    let notes = failure_notes(&h).await;
    assert_eq!(notes.len(), 2);
    assert!(notes[1].contains("quota exhausted"), "{}", notes[1]);

    // A completed turn ends the episode, so a new failure is announced again.
    h.say("@bot five").await;
    h.wait_message("reply", Some(bot.id)).await;
    h.quiesce().await; // the completed turn must settle before the next one
    h.say("@bot six").await;
    h.until("sixth failure", batches_in("failed", 5)).await;
    let notes = failure_notes(&h).await;
    assert_eq!(notes.len(), 3, "recovery re-arms the notice");
    assert!(notes[2].contains("model overloaded"), "{}", notes[2]);
}

/// The binary over real stdio, raw v2 JSON-RPC (the way the ACP TCK's v2
/// suite drives it), and the same binary still answering a v1 `initialize`.
#[test]
fn fake_agent_binary_speaks_v2_when_scripted() {
    let dir = std::env::temp_dir().join(format!("cc-fake-v2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script_path = dir.join("script.json");
    std::fs::write(
        &script_path,
        json!({"protocol": 2, "turns": [
            {"steps": [{"text": "Working"}, {"tool_call": "Look"}, {"text": "Done"}]},
            {"steps": [{"tool_call": "Look again"}, {"sleep_ms": 30_000}]}
        ]})
        .to_string(),
    )
    .unwrap();
    let spawn = || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_fake-acp-agent"))
            .env("FAKE_ACP_SCRIPT", &script_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel::<Value>();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str(&line)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        (child, stdin, rx)
    };
    let response = |id: u64| move |v: &Value| v["id"] == json!(id) && v.get("method").is_none();

    // v2.
    let (mut child, mut stdin, rx) = spawn();
    let mut send = |v: Value| {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    };
    let frames = std::cell::RefCell::new(Vec::new());
    let next = |what: &str, pred: &dyn Fn(&Value) -> bool| -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match rx.recv_timeout(left) {
                Ok(v) => {
                    frames.borrow_mut().push(v.clone());
                    if pred(&v) {
                        return v;
                    }
                }
                Err(e) => panic!("no {what}: {e}; frames so far: {:#?}", frames.borrow()),
            }
        }
    };
    send(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {"protocolVersion": 2,
            "info": {"name": "test", "version": "0"}, "capabilities": {}}}));
    let init = next("initialize response", &response(0));
    assert_eq!(init["result"]["protocolVersion"], json!(2), "{init}");
    assert!(
        init["result"]["capabilities"]["session"]["mcp"]["http"].is_object(),
        "{init}"
    );
    send(json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
        "params": {"cwd": dir.display().to_string()}}));
    let sid = next("session/new response", &response(1))["result"]["sessionId"].clone();
    assert!(sid.is_string(), "{sid}");
    let prompt = |id: u64, text: &str| {
        json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": text}]}})
    };
    let idle = |v: &Value| {
        v["method"] == "session/update"
            && v["params"]["update"]["sessionUpdate"] == "state_update"
            && v["params"]["update"]["state"] == "idle"
            && v["params"]["update"].get("stopReason").is_some()
    };

    send(prompt(2, "quick one"));
    let ack = next("prompt response", &response(2));
    assert!(ack["result"]["messageId"].is_string(), "{ack}");
    let user_message = ack["result"]["messageId"].clone();
    let end = next("idle with a stop reason", &idle);
    assert_eq!(end["params"]["update"]["stopReason"], json!("end_turn"));
    let seen = frames.borrow().clone();
    let updates: Vec<&Value> = seen
        .iter()
        .filter(|v| v["method"] == "session/update")
        .map(|v| &v["params"]["update"])
        .collect();
    let kinds: Vec<String> = updates
        .iter()
        .map(|u| match u["sessionUpdate"].as_str().unwrap() {
            "state_update" => format!("state:{}", u["state"].as_str().unwrap()),
            "tool_call_update" => format!("tool:{}", u["status"].as_str().unwrap()),
            other => other.to_string(),
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            "state:idle", // the fresh session is ready
            "user_message",
            "state:running",
            "agent_message_chunk",
            "tool:in_progress",
            "agent_message_chunk",
            "tool:completed",
            "state:idle",
        ],
        "{updates:#?}"
    );
    assert_eq!(
        updates[1]["messageId"], user_message,
        "the accepted prompt is echoed as the keyed user message"
    );
    let chunks: Vec<&Value> = updates
        .iter()
        .copied()
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .collect();
    assert_ne!(
        chunks[0]["messageId"], chunks[1]["messageId"],
        "a tool call starts a new agent message"
    );
    let calls: Vec<&Value> = updates
        .iter()
        .copied()
        .filter(|u| u["sessionUpdate"] == "tool_call_update")
        .collect();
    assert_eq!(
        calls[0]["toolCallId"], calls[1]["toolCallId"],
        "completed is an upsert"
    );
    assert_eq!(calls[0]["title"], json!("Look"));
    assert!(calls[1].get("title").is_none(), "status-only upsert");

    // Cancel mid-turn: the turn ends idle/cancelled, the open call cancelled.
    send(prompt(3, "slow one"));
    next("second prompt response", &response(3));
    next("tool call", &|v| {
        v["params"]["update"]["sessionUpdate"] == "tool_call_update"
    });
    let started = std::time::Instant::now();
    send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": sid}}));
    let end = next("cancelled idle", &idle);
    assert_eq!(end["params"]["update"]["stopReason"], json!("cancelled"));
    assert!(started.elapsed() < Duration::from_secs(5));
    let _ = child.kill();
    let _ = child.wait();

    // The same script still answers a v1 client with v1.
    let (mut child, mut stdin, rx) = spawn();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}}})
    )
    .unwrap();
    stdin.flush().unwrap();
    let init = loop {
        let v = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        if response(0)(&v) {
            break v;
        }
    };
    assert_eq!(init["result"]["protocolVersion"], json!(1), "{init}");
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
