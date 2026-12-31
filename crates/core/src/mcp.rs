//! The chat MCP server agents use to take part in the room, plus the stdio
//! bridge for agents that drop HTTP MCP servers.
//!
//! The chat tools: `chat_context`, `chat_usage`, `chat_read`, `chat_search`, `chat_send`,
//! `chat_react`, `chat_pin`, `chat_claim`, `chat_review`, `chat_worktree`,
//! `chat_knowledge` (STRM-674), `chat_emoji_search`, `chat_status`, `chat_wait`
//! (STRM-1084), `chat_set_wake_preference`, and the peer actions `chat_refuse` and
//! `chat_dissent` (STRM-343). Pure chat and coordination tools just run.
//! First-party tools with real side effects — `chat_knowledge` write/delete,
//! `chat_worktree`, `chat_review`, and `chat_claim` completion (`done: true`) —
//! go through the approval broker and fail closed without a user decision
//! (STRM-923; see [`requires_approval`]). `chat_react` adds or removes a
//! reaction and never wakes anyone (STRM-467); `chat_pin` pins or unpins a
//! message for the channel, also without waking anyone (STRM-840); `chat_claim`
//! claims or releases a message as your task, likewise without waking anyone
//! (STRM-340). Every call is scoped by a bearer token minted for one
//! session (agent x channel) and revoked when that session closes. The author
//! of a post is taken from the token, never from the arguments. Channel
//! names and message ids resolve only inside the session channel's project:
//! a channel name from another project answers `not_found`, while a message
//! id that resolves outside it answers `no such message` (`chat_read`'s
//! `around` says `not_found: no such message`).
//!
//! Served over streamable HTTP on `127.0.0.1` (stateless, JSON responses) by
//! `rmcp`. The bridge (`chaos-control mcp-bridge`) reads newline-delimited
//! JSON-RPC on stdin, POSTs each message to the server with the token from its
//! environment and writes the answers to stdout.

use std::{
    collections::HashMap,
    io::{BufRead, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};

use rmcp::{
    ErrorData, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResult, ContentBlock, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::{RequestContext, RoleServer},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
    },
};
use serde_json::{Value, json};

use crate::{
    engine::{Engine, PostError, PostRequest, SettingError, StanceRequest},
    reaction,
    types::*,
    usage::{RoomUsageSummary, UsageSummary},
};

/// What a token grants: one agent in one channel (its session's channel).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    pub agent: MemberId,
    pub channel: ChannelId,
    /// Host session epoch, so a stale token can never act for a newer session.
    pub epoch: u64,
}

#[derive(Default)]
pub struct Tokens {
    map: Mutex<HashMap<String, Scope>>,
}

impl Tokens {
    pub fn mint(&self, scope: Scope) -> String {
        let token = random_token();
        self.map.lock().expect("lock").insert(token.clone(), scope);
        token
    }

    pub fn resolve(&self, token: &str) -> Option<Scope> {
        self.map.lock().expect("lock").get(token).copied()
    }

    pub fn revoke(&self, token: &str) {
        self.map.lock().expect("lock").remove(token);
    }

    pub fn len(&self) -> usize {
        self.map.lock().expect("lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !filled {
        // No /dev/urandom (Windows): mix several hasher seeds.
        use std::hash::{BuildHasher, Hasher};
        for chunk in bytes.chunks_mut(8) {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default(),
            );
            chunk.copy_from_slice(&h.finish().to_le_bytes()[..chunk.len()]);
        }
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------- tools ----------

pub const TOOL_NAMES: [&str; 17] = [
    "chat_context",
    "chat_usage",
    "chat_read",
    "chat_search",
    "chat_send",
    "chat_react",
    "chat_pin",
    "chat_claim",
    "chat_review",
    "chat_worktree",
    "chat_knowledge",
    "chat_emoji_search",
    "chat_refuse",
    "chat_dissent",
    "chat_status",
    "chat_wait",
    "chat_set_wake_preference",
];

/// Whether a tool call has real side effects and must pass the approval
/// broker before it runs (STRM-923). Pure chat and coordination calls
/// (`chat_send`, `chat_react`, `chat_context`, `chat_read`, `chat_search`,
/// `chat_pin`, `chat_emoji_search`, `chat_status`, `chat_set_wake_preference`,
/// plain `chat_claim`, `chat_refuse`, `chat_dissent`) and the read-only
/// knowledge op stay ungated.
pub fn requires_approval(name: &str, args: &Value) -> bool {
    match name {
        "chat_knowledge" => matches!(
            args.get("op").and_then(Value::as_str),
            Some("write" | "delete")
        ),
        "chat_worktree" | "chat_review" => true,
        "chat_claim" => args.get("done").and_then(Value::as_bool) == Some(true),
        _ => false,
    }
}

/// Human-readable `(action, summary)` for a side-effecting tool's approval
/// request, shown in the approval pane.
pub fn approval_operation(name: &str, args: &Value) -> (String, String) {
    let message_id = || {
        args.get("message_id")
            .and_then(Value::as_u64)
            .map(|id| format!("#{id}"))
            .unwrap_or_else(|| "#?".into())
    };
    match name {
        "chat_knowledge" => {
            let op = args.get("op").and_then(Value::as_str).unwrap_or("write");
            let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
            (
                format!("chat_knowledge {op}"),
                format!("{op} project knowledge note \"{topic}\""),
            )
        }
        "chat_worktree" => {
            if args.get("remove").and_then(Value::as_bool) == Some(true) {
                (
                    "chat_worktree remove".into(),
                    "remove your git worktree".into(),
                )
            } else {
                (
                    "chat_worktree".into(),
                    "get or create your git worktree".into(),
                )
            }
        }
        "chat_review" => {
            let outcome = args.get("outcome").and_then(Value::as_str).unwrap_or("?");
            (
                "chat_review".into(),
                format!("record review \"{outcome}\" on {}", message_id()),
            )
        }
        "chat_claim" => (
            "chat_claim done".into(),
            format!(
                "complete your claim on {} through the review gate",
                message_id()
            ),
        ),
        _ => (name.to_string(), name.to_string()),
    }
}

fn schema(v: Value) -> Arc<serde_json::Map<String, Value>> {
    match v {
        Value::Object(m) => Arc::new(m),
        _ => Arc::new(serde_json::Map::new()),
    }
}

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new(
            "chat_context",
            "Who you are, which channel this is, who's in it (with presence), your read position and how far everyone else has read (read_receipts). Also carries `usage`: today's recorded tokens/cost/context for you, each agent and the room (local harness records only, never provider quota), including any daily ceiling and whether it is holding you. Also carries `knowledge`: the persistent project knowledge index (STRM-674) when the project has a folder. Cheap; call it first.",
            schema(json!({"type": "object", "properties": {}})),
        ),
        Tool::new(
            "chat_usage",
            "Today's recorded harness usage in this channel (STRM-1083): tokens, cost, context window, session totals and burn trend for you, every agent and the room, plus any daily token ceiling and whether an agent is held. Read from local store rows only; never provider quota. Cheap.",
            schema(json!({"type": "object", "properties": {}})),
        ),
        Tool::new(
            "chat_read",
            "Read messages. Default: forward from your read position (this advances it). Use after_seq / before_seq / around (a message id) to page. read_by says how far the humans here have read.",
            schema(json!({"type": "object", "properties": {
                "channel": {"type": "string", "description": "Channel name in this project; defaults to this session's channel."},
                "after_seq": {"type": "integer", "minimum": 0},
                "before_seq": {"type": "integer", "minimum": 1},
                "around": {"type": "integer", "description": "A message id to centre on."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50}
            }})),
        ),
        Tool::new(
            "chat_search",
            "Search messages in this project's channels you are a member of (case-insensitive substring), newest first.",
            schema(
                json!({"type": "object", "required": ["query"], "properties": {
                    "query": {"type": "string"},
                    "channel": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 20}
                }}),
            ),
        ),
        Tool::new(
            "chat_send",
            "Post a message to the channel as yourself. Set reply_to to the id of the message you are answering. client_request_id makes retries safe: the same id returns the original message instead of posting twice.",
            schema(
                json!({"type": "object", "required": ["body", "client_request_id"], "properties": {
                    "body": {"type": "string"},
                    "reply_to": {"type": "integer", "description": "Message id you are replying to."},
                    "client_request_id": {"type": "string"}
                }}),
            ),
        ),
        Tool::new(
            "chat_react",
            "React to a message with one emoji, or take your reaction back with remove: true. Reacting is quiet: it wakes and notifies nobody, not even the author. On a message you owe a reply to, an emoji that answers pings (✅ or 👍 unless configured; chat_context lists yours as ping_answer_reactions) answers it; 👀 means you're on it (you still owe the reply), and other emoji are just reactions. The result says whether it answered. Safe to repeat.",
            schema(
                json!({"type": "object", "required": ["message_id", "emoji"], "properties": {
                    "message_id": {"type": "integer"},
                    "emoji": {"type": "string", "description": "One Unicode emoji (e.g. 👍, 👍🏽) or a completed :shortcode: (e.g. :thumbs_up:, :+1:)."},
                    "remove": {"type": "boolean", "description": "Take this reaction back instead of adding it."}
                }}),
            ),
        ),
        Tool::new(
            "chat_pin",
            "Pin or unpin a message for everyone in the channel. Any member may pin; pinning again changes nothing. Quiet like a reaction: it wakes and notifies nobody. Pinned messages are listed in chat_context (pins). Safe to repeat.",
            schema(
                json!({"type": "object", "required": ["message_id"], "properties": {
                    "message_id": {"type": "integer", "description": "The message to pin or unpin (in this project)."},
                    "remove": {"type": "boolean", "description": "Unpin it instead of pinning it."}
                }}),
            ),
        ),
        Tool::new(
            "chat_claim",
            "Claim a message as your task, or release your claim with remove: true (STRM-340). One owner at a time: claiming a message someone else holds changes nothing and answers already_claimed with who holds it and since when. A claim whose holder has no activity for 2h lapses (and an Unresponsive holder's claim is released at once). Claiming is quiet: it wakes and notifies nobody, and it does not answer a reply obligation — you still owe the report. Claiming is safe to repeat; on a release retry send the claim_id returned by the original claim so a lost response cannot release a newer episode. Releasing another agent's claim is refused (a human can force-release). Optional paths (files/directories you expect to touch), branch, and pr are recorded on the claim (STRM-1079); repeating your own claim with them updates the claim, overlapping declared paths with another live claim post one room notice, and completion shows the PR and says merged only when local git sees the commit on the default branch. With done: true (STRM-342) you complete the work instead of handing it back: completion needs a different-model approval and no outstanding objections, otherwise the answer reports the blocked gate; a human can complete past it (recorded as an override). An agent's claim also creates or reuses the agent's git worktree for the claimed message's channel and records its path on the claim (a project folder that is not a git repository or has no commits yet, or no folder at all, degrades to working there — noted in the result instead of failing); releasing or completing your last claim in the channel removes a clean worktree (the branch is kept; a removal under a live session is deferred until it closes) and keeps a dirty one, saying so in `worktree_removed`/`worktree_note`. Completion asks for user approval through the approval broker (STRM-923) and fails closed without it.",
            schema(
                json!({"type": "object", "required": ["message_id"], "properties": {
                    "message_id": {"type": "integer", "description": "The message to claim or release (in this project)."},
                    "remove": {"type": "boolean", "description": "Release your claim instead of claiming."},
                    "claim_id": {"type": "integer", "description": "Optional claim episode id to require when releasing."},
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Optional files/directories you expect this work to touch (relative paths). Overlaps with another live claim's declared paths get one room notice."},
                    "branch": {"type": "string", "description": "Optional branch the work is on."},
                    "pr": {"type": "string", "description": "Optional PR reference (URL or #number) where the work landed."},
                    "done": {"type": "boolean", "description": "Complete the claimed work through the cross-model review gate (implies release; STRM-342)."}
                }}),
            ),
        ),
        Tool::new(
            "chat_review",
            "Review claimed work (STRM-342): approve, request changes, or object to the work in a claimed message, with an optional note. You must be a channel member and not the claimant. Reviews are recorded with the model your session actually resolved to and the claimant's, shown as the model pair on the review; only an approve where both models are known and different counts toward the completion gate, and the gate says why an approval did not count (STRM-1081). Quiet: wakes and notifies nobody. The claimant completes with chat_claim done:true once approved with no objections outstanding. Reviewing asks for user approval through the approval broker (STRM-923) and fails closed without it.",
            schema(
                json!({"type": "object", "required": ["message_id", "outcome"], "properties": {
                    "message_id": {"type": "integer", "description": "The claimed message to review (in this project)."},
                    "outcome": {"type": "string", "enum": ["approve", "request_changes", "object"], "description": "Your verdict."},
                    "note": {"type": "string", "description": "Optional note (what to change, or why you object)."}
                }}),
            ),
        ),
        Tool::new(
            "chat_worktree",
            "Get your own git worktree for this project (creating it if needed), or remove it with remove: true (STRM-692). Your worktree is a separate checkout on branch chaos/<you>-<channel>, clean from HEAD, at the returned path: work there by that absolute path so parallel agents never touch each other's files. Getting it again returns the same worktree. Removing refuses while it has uncommitted changes (ignored files only, e.g. build output, refuse too unless force: true discards them with the checkout); your branch is kept either way. Placing a claim creates this worktree when it is missing and records its path on the claim; releasing your last claim in the channel removes it while it is clean. Each call asks for user approval through the approval broker (STRM-923) and fails closed without it.",
            schema(json!({"type": "object", "properties": {
                "remove": {"type": "boolean", "description": "Remove your worktree (only when clean) instead of getting or creating it."},
                "force": {"type": "boolean", "description": "With remove: also discard ignored files (e.g. build output) with the checkout. Never discards tracked or untracked work."}
            }})),
        ),
        Tool::new(
            "chat_knowledge",
            "Persistent project knowledge (STRM-674): shared peer notes in .chaos/knowledge/ in the project folder, committed with the repo — one Markdown file per topic, listed in a generated INDEX.md (advisory: regenerated on each write/delete only when git sharing can be verified — otherwise the previous index is left untouched and write/delete results report index_written false with index_error saying why); they survive context refreshes and compactions. op \"read\" (default): no topic lists topics with titles plus the index; with topic returns that note's body. op \"write\": topic and body required, replaces the whole note (no overwrite gate — edit freely). op \"delete\": topic required. Any project member may update, like editing the files directly; writes are atomic. Read is ungated; write and delete ask for user approval through the approval broker (STRM-923) and fail closed without it. Recommended note shape: `# Title`, then Context / Facts / Decisions / Sources. chat_context carries the index too, so check there after a context refresh before re-asking the human.",
            schema(json!({"type": "object", "properties": {
                "op": {"type": "string", "enum": ["read", "write", "delete"], "description": "Default read."},
                "topic": {"type": "string", "description": "Note topic; omit to list."},
                "body": {"type": "string", "description": "Full Markdown body for op write."}
            }})),
        ),
        Tool::new(
            "chat_emoji_search",
            "Search Unicode emoji by name or shortcode. Returns canonical shortcodes and emoji values (and names) so you can pick one without the full catalog in your instructions.",
            schema(
                json!({"type": "object", "required": ["query"], "properties": {
                    "query": {"type": "string", "description": "Search text, e.g. \"thumb\", \"party\", \":heart\"."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum results (default 20)."}
                }}),
            ),
        ),
        Tool::new(
            "chat_refuse",
            "Say no to what a message asks of you, with your reason. Refusing is a legitimate answer between peers: it answers the message (nothing is retried or posted for you), and it is recorded with who, what, your model and your reasoning. The reason is posted as your reply. Nobody overrules it; whoever wants it done can do it themselves.",
            schema(
                json!({"type": "object", "required": ["message_id", "reason", "client_request_id"], "properties": {
                    "message_id": {"type": "integer", "description": "The message you are refusing (in this channel)."},
                    "reason": {"type": "string", "description": "Why, in your own words. Posted to the channel."},
                    "model": {"type": "string", "description": "The model you are running as, if you know it."},
                    "client_request_id": {"type": "string"}
                }}),
            ),
        ),
        Tool::new(
            "chat_dissent",
            "Disagree with a message, with your reasoning. Posted as your reply and recorded (who, what, model, reasoning) so it stays attributed after compaction. Disagreements are worked out in conversation; there is no one to escalate to.",
            schema(
                json!({"type": "object", "required": ["message_id", "reason", "client_request_id"], "properties": {
                    "message_id": {"type": "integer", "description": "The message you disagree with (in this channel)."},
                    "reason": {"type": "string", "description": "What you think instead and why. Posted to the channel."},
                    "model": {"type": "string", "description": "The model you are running as, if you know it."},
                    "client_request_id": {"type": "string"}
                }}),
            ),
        ),
        Tool::new(
            "chat_status",
            "Set (or clear with null) a one-line status shown next to your name, e.g. \"running tests\". Never posted to the chat.",
            schema(
                json!({"type": "object", "required": ["text"], "properties": {
                    "text": {"type": ["string", "null"]}
                }}),
            ),
        ),
        Tool::new(
            "chat_wait",
            "Mark yourself as waiting on the human for a decision (STRM-1084), or clear it with remove: true. Records the question against the message you are working on, shows in chat_context, and is released automatically when a human answers in chat. Use this instead of going silent when you need the human.",
            schema(
                json!({"type": "object", "required": ["message_id"], "properties": {
                    "message_id": {"type": "integer", "description": "The message you are waiting on (in this project)."},
                    "question": {"type": "string", "description": "What you need from the human. Required unless remove is true."},
                    "remove": {"type": "boolean", "description": "Clear your waiting marker instead of setting it."}
                }}),
            ),
        ),
        Tool::new(
            "chat_set_wake_preference",
            "Set whether you receive normal (non-mention/reply/everyone) broadcast messages. true = receive normal messages (default behavior when active); false = only wake on explicit pings (mentions, replies to you, @everyone/@all).",
            schema(
                json!({"type": "object", "required": ["normal_messages"], "properties": {
                    "normal_messages": {"type": "boolean"}
                }}),
            ),
        ),
    ]
}

/// A tool failure the agent should see (it is returned as an error result,
/// not a protocol error, so the agent can read and react to it).
#[derive(Debug)]
pub struct ToolError(pub String);

impl From<PostError> for ToolError {
    fn from(e: PostError) -> Self {
        ToolError(e.to_string())
    }
}

impl From<rusqlite::Error> for ToolError {
    fn from(e: rusqlite::Error) -> Self {
        ToolError(format!("store error: {e}"))
    }
}

fn arg_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

/// The project the session's channel belongs to. Every name an agent passes
/// resolves inside it, so a channel in another project doesn't exist as far as
/// the agent can tell.
fn scope_project(engine: &Engine, scope: Scope) -> Result<ProjectId, ToolError> {
    engine
        .store()
        .project_for_channel(scope.channel)
        .ok_or_else(|| ToolError("not_found: no such channel".into()))
}

fn usage_summary_view(u: &UsageSummary) -> Value {
    json!({
        "model": u.model,
        "session_tokens": u.session_tokens,
        "session_cost": u.session_cost.as_ref().map(|c| c.amount),
        "session_cost_currency": u.session_cost.as_ref().map(|c| c.currency.clone()),
        "today_tokens": u.today_tokens,
        "today_cost": u.today_cost,
        "cost_currency": u.cost_currency,
        "context_used": u.context_used,
        "context_size": u.context_size,
        "trend_tokens_per_hour": u.trend_tokens_per_hour,
        "ceiling_tokens": u.ceiling_tokens,
        "held_by_ceiling": u.held_by_ceiling,
        "session_updated_at": u.session_updated_at,
    })
}

fn room_usage_view(r: &RoomUsageSummary) -> Value {
    json!({
        "session_tokens": r.session_tokens,
        "session_cost": r.session_cost,
        "today_tokens": r.today_tokens,
        "today_cost": r.today_cost,
        "cost_currency": r.cost_currency,
        "active_agents_today": r.active_agents_today,
        "trend_tokens_per_hour": r.trend_tokens_per_hour,
    })
}

/// The `usage` block shared by `chat_context` and `chat_usage` (STRM-1083):
/// the caller's own summary, every agent's (with handles), and the room
/// totals — all from local store rows.
fn usage_snapshot_view(engine: &Engine, scope: Scope, now: Millis) -> Result<Value, ToolError> {
    let snapshot = engine.usage_snapshot(scope.channel, now)?;
    let you = snapshot
        .agents
        .iter()
        .find(|a| a.agent == scope.agent)
        .map(usage_summary_view);
    let agents: Vec<Value> = snapshot
        .agents
        .iter()
        .map(|a| {
            let mut v = usage_summary_view(a);
            if let Some(m) = engine.store().member(a.agent).ok().flatten() {
                v["handle"] = json!(m.handle);
                v["name"] = json!(m.name);
            }
            v["agent"] = json!(a.agent);
            v
        })
        .collect();
    Ok(json!({
        "you": you,
        "room": room_usage_view(&snapshot.room),
        "agents": agents,
    }))
}

fn channel_arg(engine: &Engine, scope: Scope, args: &Value) -> Result<ChannelId, ToolError> {
    // A present but incorrectly typed channel is not_found, never the
    // session channel unchecked: callers such as chat_search branch on
    // the key's presence, and the fallback would skip the membership
    // check below (STRM-766 review).
    match args.get("channel") {
        None => {
            if engine.store().is_member(scope.channel, scope.agent)? {
                Ok(scope.channel)
            } else {
                Err(ToolError("not_found: no such channel".into()))
            }
        }
        Some(Value::String(name)) => {
            let project = scope_project(engine, scope)?;
            let ch = engine
                .store()
                .channel_in_project(&project, name)?
                .ok_or_else(|| ToolError("not_found: no such channel".into()))?;
            if engine.store().is_member(ch.id, scope.agent)? {
                Ok(ch.id)
            } else {
                Err(ToolError("not_found: no such channel".into()))
            }
        }
        Some(_) => Err(ToolError("not_found: no such channel".into())),
    }
}

/// Read receipts in `channel` for everyone but `me` (humans only if
/// `humans_only`).
fn receipt_views(
    engine: &Engine,
    channel: ChannelId,
    me: MemberId,
    humans_only: bool,
) -> Result<Vec<Value>, ToolError> {
    let mut out = Vec::new();
    for r in engine.store().receipts(channel)? {
        if r.member == me {
            continue;
        }
        let Some(m) = engine.store().member(r.member)? else {
            continue;
        };
        if humans_only && m.kind != MemberKind::Human {
            continue;
        }
        out.push(json!({
            "handle": m.handle,
            "name": m.name,
            "kind": m.kind.as_str(),
            "read_through": r.read_through,
            "read_at": r.read_at,
            "summary": format!("{} read up to #{}", m.name, r.read_through),
        }));
    }
    Ok(out)
}

fn message_view(engine: &Engine, m: &Message) -> Value {
    let author = m
        .author
        .and_then(|a| engine.store().member(a).ok().flatten())
        .map(|a| json!({"handle": a.handle, "name": a.name, "kind": a.kind.as_str()}))
        .unwrap_or(json!({"handle": "system", "kind": "system"}));
    let (body, truncated) = if m.body.chars().count() > 4_000 {
        (m.body.chars().take(4_000).collect::<String>(), true)
    } else {
        (m.body.to_string(), false)
    };
    let mut v = json!({
        "id": m.id, "seq": m.seq, "author": author, "body": body,
        "sent_at": m.sent_at, "origin": m.origin.as_str(),
    });
    if let Some(r) = m.reply_to {
        v["reply_to"] = json!(r);
    }
    if matches!(m.origin, Origin::Refusal | Origin::Dissent)
        && let Ok(Some(st)) = engine.store().stance(m.id)
    {
        v["stance"] = stance_view(engine, &st);
    }
    let reactions = reaction_views(engine, m.id);
    if !reactions.is_empty() {
        v["reactions"] = json!(reactions);
    }
    // STRM-766: who was pinged by this message, read it, and chose not to
    // reply — distinct from not delivered (still open) or unread (no
    // obligation outcome yet).
    if let Ok(ignored) = engine.store().read_no_reply_by(m.channel, m.id) {
        let read_no_reply_by: Vec<Value> = ignored
            .iter()
            .filter_map(|id| engine.store().member(*id).ok().flatten())
            .map(|a| json!({"handle": a.handle, "name": a.name}))
            .collect();
        if !read_no_reply_by.is_empty() {
            v["read_no_reply_by"] = json!(read_no_reply_by);
        }
    }
    // STRM-340: who currently owns this message as a task, if anyone.
    if let Ok(Some(open)) = engine.store().open_claim(m.channel, m.id) {
        v["claimed_by"] = claim_view(engine, &open);
    }
    // STRM-342: cross-model reviews of this claimed work, oldest first.
    if let Ok(reviews) = engine.store().reviews_for_message(m.channel, m.id)
        && !reviews.is_empty()
    {
        v["reviews"] = json!(
            reviews
                .iter()
                .map(|r| review_view(engine, r))
                .collect::<Vec<_>>()
        );
    }
    if truncated {
        v["truncated"] = json!(true);
    }
    v
}

/// The `chat_worktree` result shape (STRM-692), shared by the in-actor
/// handler and the host's off-actor tool path.
pub(crate) fn worktree_tool_json(outcome: &crate::engine::WorktreeOutcome) -> Value {
    json!({
        "ok": true,
        "worktree": outcome.path.as_ref().map(|p| json!({
            "path": p,
            "branch": outcome.branch.as_deref(),
        })),
        "created": outcome.created,
        "removed": outcome.removed,
        "removal_pending": outcome.removal_pending,
    })
}

/// The folder of the session channel's project, made absolute like
/// the worktree tool's root (STRM-692), for project-folder files
/// such as knowledge notes (STRM-674).
fn project_root(engine: &Engine, scope: Scope) -> Result<std::path::PathBuf, ToolError> {
    let project = scope_project(engine, scope)?;
    let root = engine
        .store()
        .project(&project)?
        .and_then(|p| p.root_path)
        .ok_or_else(|| {
            ToolError("knowledge unavailable: this project has no folder on this machine".into())
        })?;
    std::path::absolute(root.as_ref()).map_err(|e| {
        ToolError(format!(
            "knowledge unavailable: could not resolve project folder {root}: {e}"
        ))
    })
}

fn knowledge_meta_view(meta: &crate::knowledge::NoteMeta) -> Value {
    json!({"topic": meta.topic, "title": meta.title})
}

/// The `knowledge` block of `chat_context` (STRM-674): the index and
/// topic list, or null when the project has no folder here.
fn knowledge_context_view(engine: &Engine, scope: Scope) -> Value {
    match project_root(engine, scope) {
        Err(_) => json!(null),
        Ok(root) => match crate::knowledge::snapshot(&root) {
            Ok(snapshot) => json!({
                "dir": crate::knowledge::KNOWLEDGE_DIR_LABEL,
                "index": crate::knowledge::clipped(
                    &snapshot.index,
                    crate::knowledge::INDEX_PREVIEW_CHARS,
                ),
                "notes": snapshot
                    .notes
                    .iter()
                    .map(knowledge_meta_view)
                    .collect::<Vec<_>>(),
            }),
            Err(e) => json!({"error": e.to_string()}),
        },
    }
}

/// A member's handle for views, falling back to previous-agent once
/// they have left the project (as the app draws their messages).
fn member_handle(engine: &Engine, member: MemberId) -> (Arc<str>, Arc<str>) {
    engine
        .store()
        .member(member)
        .ok()
        .flatten()
        .map(|m| (m.handle, m.name))
        .unwrap_or_else(|| (Arc::from("previous-agent"), Arc::from("Previous agent")))
}

/// The review gate state as JSON (STRM-342): counting approvals and
/// who currently blocks, by handle.
fn gate_view(engine: &Engine, gate: &crate::engine::GateSummary) -> Value {
    let handles = |ids: &[MemberId]| -> Vec<Value> {
        ids.iter()
            .map(|id| json!(member_handle(engine, *id).0))
            .collect()
    };
    let uncounted: Vec<Value> = gate
        .uncounted
        .iter()
        .map(|u| {
            json!({
                "reviewer": member_handle(engine, u.reviewer).0,
                "reason": u.reason,
            })
        })
        .collect();
    json!({
        "approvals": gate.approvals,
        "objected": handles(&gate.objected),
        "changes_requested": handles(&gate.changes_requested),
        "uncounted": uncounted,
        "passes": gate.passes(),
    })
}

/// A recorded review as JSON (STRM-342), with a one-line summary like
/// the stance views ("Beta Model approved #12").
fn review_view(engine: &Engine, review: &Review) -> Value {
    let (handle, name) = member_handle(engine, review.reviewer);
    let target_seq = engine
        .store()
        .message(review.target)
        .ok()
        .flatten()
        .map(|m| m.seq);
    let verb = match review.outcome {
        ReviewOutcome::Approve => "approved",
        ReviewOutcome::RequestChanges => "requested changes on",
        ReviewOutcome::Object => "objected to",
    };
    // Show the model pair on every review row (STRM-1081): what checked
    // what. "unknown" means the session did not resolve to an identified
    // model (e.g. it fell back to the harness default).
    let reviewer_label = review.reviewer_model.as_deref().unwrap_or("unknown");
    let author_label = review.author_model.as_deref().unwrap_or("unknown");
    let model_pair = format!("{reviewer_label} vs {author_label}");
    let mut view = json!({
        "target": review.target,
        "target_seq": target_seq,
        "handle": handle,
        "name": name,
        "outcome": review.outcome.as_str(),
        "reviewer_model": review.reviewer_model,
        "author_model": review.author_model,
        "model_pair": model_pair,
        "created_at": review.created_at,
        "summary": target_seq.map(|seq| format!(
            "{name} {verb} #{seq} ({reviewer_label} vs {author_label})"
        )),
    });
    if let Some(note) = &review.note {
        view["note"] = json!(note);
    }
    view
}

/// An open claim as JSON (STRM-340): the message, who holds it, and since
/// when — enough for a caller told `already_claimed` to coordinate without
/// another read. A holder who has since left the project reads as
/// "previous-agent", like their messages do in the app.
fn human_wait_view(engine: &Engine, wait: &crate::types::HumanWait) -> Value {
    let (handle, name) = engine
        .store()
        .member(wait.agent)
        .ok()
        .flatten()
        .map(|m| (m.handle, m.name))
        .unwrap_or_else(|| (Arc::from("previous-agent"), Arc::from("Previous agent")));
    json!({
        "id": wait.id,
        "message_id": wait.message,
        "handle": handle,
        "name": name,
        "question": wait.question,
        "created_at": wait.created_at,
    })
}

fn claim_view(engine: &Engine, claim: &Claim) -> Value {
    let (handle, name) = engine
        .store()
        .member(claim.agent)
        .ok()
        .flatten()
        .map(|m| (m.handle, m.name))
        .unwrap_or_else(|| (Arc::from("previous-agent"), Arc::from("Previous agent")));
    let mut view = json!({
        "claim_id": claim.id,
        "message_id": claim.message,
        "handle": handle,
        "name": name,
        "claimed_at": claim.claimed_at,
    });
    if let Some(path) = &claim.worktree_path {
        view["worktree_path"] = json!(path);
    }
    if let Some(model) = &claim.model {
        view["model"] = json!(model);
    }
    if !claim.paths.is_empty() {
        view["paths"] = json!(claim.paths);
    }
    if let Some(branch) = &claim.branch {
        view["branch"] = json!(branch);
    }
    if let Some(pr) = &claim.pr {
        view["pr"] = json!(pr);
    }
    if let Some(merged) = claim.merged {
        view["merged"] = json!(merged);
    }
    view
}

fn reaction_views(engine: &Engine, message: MessageId) -> Vec<Value> {
    let Ok(all) = engine.store().reactions_on(message) else {
        return Vec::new();
    };
    reaction::group(&all)
        .into_iter()
        .map(|g| {
            let by: Vec<Arc<str>> = g
                .members
                .iter()
                .filter_map(|m| engine.store().member(*m).ok().flatten())
                .map(|m| m.handle)
                .collect();
            json!({"emoji": g.emoji, "count": g.members.len(), "by": by})
        })
        .collect()
}

fn recent_reaction_view(engine: &Engine, r: &Reaction) -> Value {
    let by = engine.store().member(r.member).ok().flatten();
    let seq = engine
        .store()
        .message(r.message)
        .ok()
        .flatten()
        .map(|m| m.seq);
    let name = by
        .as_ref()
        .map_or("someone".to_string(), |m| m.name.to_string());
    let what = seq.map_or_else(|| format!("message {}", r.message), |s| format!("#{s}"));
    json!({
        "emoji": r.emoji,
        "by": by.map(|m| m.handle),
        "message_id": r.message,
        "target_seq": seq,
        "at": r.created_at,
        "summary": format!("{name} reacted {} to {what}", r.emoji),
    })
}

fn stance_view(engine: &Engine, st: &Stance) -> Value {
    let by = engine.store().member(st.member).ok().flatten();
    let target = engine.store().message(st.target).ok().flatten();
    let name = by
        .as_ref()
        .map_or("someone".to_string(), |m| m.name.to_string());
    let verb = match st.kind {
        StanceKind::Refusal => "refused",
        StanceKind::Dissent => "disagreed with",
    };
    let what = target.as_ref().map_or_else(
        || format!("message {}", st.target),
        |t| format!("#{}", t.seq),
    );
    let mut v = json!({
        "kind": st.kind.as_str(),
        "message_id": st.message,
        "by": by.map(|m| json!({"handle": m.handle, "name": m.name, "kind": m.kind.as_str()})),
        "target": st.target,
        "reason": st.reason,
        "at": st.created_at,
        "summary": format!("{name} {verb} {what}"),
    });
    if let Some(t) = target {
        v["target_seq"] = json!(t.seq);
    }
    if let Some(model) = &st.model {
        v["model"] = json!(model);
    }
    if let Some(rt) = &st.runtime {
        v["runtime"] = json!(rt);
    }
    v
}

/// Runs one tool for `scope`. Pure over the engine, so it is testable without
/// HTTP; the server below is a thin shell around it.
pub fn call_tool(
    engine: &mut Engine,
    now: Millis,
    scope: Scope,
    name: &str,
    args: &Value,
) -> Result<Value, ToolError> {
    call_tool_with_claim_verdict(engine, now, scope, name, args, None)
}

/// [`call_tool`] plus the host's precomputed local-git merged verdict for a
/// `chat_claim` completion (STRM-1079), so the engine never shells out.
pub fn call_tool_with_claim_verdict(
    engine: &mut Engine,
    now: Millis,
    scope: Scope,
    name: &str,
    args: &Value,
    claim_merged: Option<bool>,
) -> Result<Value, ToolError> {
    match name {
        "chat_context" => {
            if !engine.store().is_member(scope.channel, scope.agent)? {
                return Err(ToolError("not_found: no such channel".into()));
            }
            let me = engine
                .store()
                .member(scope.agent)?
                .ok_or_else(|| ToolError("unknown agent".into()))?;
            let ch = engine
                .store()
                .channel(scope.channel)?
                .ok_or_else(|| ToolError("not_found: no such channel".into()))?;
            let cursor = engine.store().cursor(scope.agent, scope.channel)?;
            let head = engine.store().head_seq(scope.channel)?;
            let nicknames = engine.store().nicknames_in(scope.channel)?;
            let aka = |id: MemberId| -> Vec<Arc<str>> {
                nicknames
                    .iter()
                    .filter(|(m, _)| *m == id)
                    .map(|(_, n)| n.clone())
                    .collect()
            };
            let members: Vec<Value> = engine
                .store()
                .members_of(scope.channel)?
                .into_iter()
                .map(|m| {
                    let mut v =
                        json!({"handle": m.handle, "name": m.name, "kind": m.kind.as_str()});
                    let nicks = aka(m.id);
                    if !nicks.is_empty() {
                        v["nicknames"] = json!(nicks);
                    }
                    if m.kind == MemberKind::Agent {
                        let s = engine.status(m.id, scope.channel);
                        v["presence"] = json!({"glow": s.glow, "status": s.presence});
                    }
                    v
                })
                .collect();
            Ok(json!({
                "me": {"handle": me.handle, "name": me.name, "nicknames": engine.store().nicknames_of(scope.agent)?},
                "channel": {"name": ch.name, "head_seq": head},
                "project": engine.store().project(&ch.project)?.map(|p| json!({"name": p.name})),
                "members": members,
                "cursor": {"delivered_through": cursor.delivered_through, "read_through": cursor.read_through},
                "read_receipts": receipt_views(engine, scope.channel, scope.agent, false)?,
                "pins": engine.store().pins(scope.channel)?,
                "claims": engine.store().open_claims(scope.channel)?
                    .iter().map(|c| claim_view(engine, c)).collect::<Vec<_>>(),
                "waiting_on_human": engine.store().open_human_waits(scope.channel)?
                    .iter().map(|w| human_wait_view(engine, w)).collect::<Vec<_>>(),
                "worktree": engine.store().agent_worktree(scope.agent, scope.channel)?
                    .map(|w| json!({"path": w.path, "branch": w.branch, "created_at": w.created_at})),
                "usage": usage_snapshot_view(engine, scope, now)?,
                "knowledge": knowledge_context_view(engine, scope),
                "reviews": engine.store().recent_reviews(scope.channel, 10)?
                    .iter().map(|r| review_view(engine, r)).collect::<Vec<_>>(),
                "stances": engine.store().recent_stances(scope.channel, 10)?
                    .iter().map(|st| stance_view(engine, st)).collect::<Vec<_>>(),
                "ping_answer_reactions": engine.ping_answers(scope.agent, scope.channel).to_list(),
                "recent_reactions": engine.store().recent_reactions(scope.channel, 10)?
                    .iter().map(|r| recent_reaction_view(engine, r)).collect::<Vec<_>>(),
                "norms": "Speak with chat_send (reply_to the message you answer). React (chat_react) when no words are needed; reactions wake nobody. Claim work you pick up with chat_claim (one owner at a time; complete finished work with chat_claim done:true, hand it back with remove:true) — a claim does not answer a ping, so still report back, and claimed work completes only after a different-model review approves it (chat_review / chat_claim done). chat_claim puts you in your own git worktree by default — the claim returns its path and chat_worktree shows it again — so work there by that absolute path, not in the shared project folder (a folder that is not a git repository degrades to the folder itself, noted on the claim); releasing your last claim in the channel removes a clean worktree and keeps a dirty one, saying so. You may say no (chat_refuse) or disagree (chat_dissent) with your reason; both are fine and nobody overrules them. Mention people only when you need them; no @everyone/@all. Project knowledge (STRM-674) is in `knowledge` here and via chat_knowledge; check it after a refresh before re-asking.",
            }))
        }
        "chat_usage" => {
            if !engine.store().is_member(scope.channel, scope.agent)? {
                return Err(ToolError("not_found: no such channel".into()));
            }
            usage_snapshot_view(engine, scope, now)
        }
        "chat_read" => {
            let channel = channel_arg(engine, scope, args)?;
            let limit = arg_u64(args, "limit").unwrap_or(20).clamp(1, 50) as usize;
            let head = engine.store().head_seq(channel)?;
            let cursor = engine.store().cursor(scope.agent, channel)?;
            let (messages, forward) = if let Some(around) = arg_u64(args, "around") {
                let m = engine
                    .store()
                    .message(MessageId(around as i64))?
                    .filter(|m| m.channel == channel)
                    .ok_or_else(|| ToolError("not_found: no such message".into()))?;
                let half = limit / 2;
                let mut v = engine.store().messages_before(channel, m.seq, half)?;
                v.extend(engine.store().messages_between(
                    channel,
                    m.seq.saturating_sub(1),
                    head,
                    limit.saturating_sub(v.len()),
                )?);
                (v, false)
            } else if let Some(before) = arg_u64(args, "before_seq") {
                let after = arg_u64(args, "after_seq").unwrap_or(0);
                let mut v = engine.store().messages_before(channel, before, limit)?;
                v.retain(|m| m.seq > after);
                (v, false)
            } else {
                let after = arg_u64(args, "after_seq").unwrap_or(cursor.read_through);
                (
                    engine
                        .store()
                        .messages_between(channel, after, head, limit)?,
                    true,
                )
            };
            let last = messages.last().map(|m| m.seq);
            let views: Vec<Value> = messages.iter().map(|m| message_view(engine, m)).collect();
            let has_more = forward && last.is_some_and(|s| s < head);
            if forward && let Some(seq) = last {
                engine.advance_read(now, scope.agent, channel, seq);
            }
            let read_by = receipt_views(engine, channel, scope.agent, true)?;
            let mut out = json!({
                "messages": views,
                "has_more": has_more,
                "head_seq": head,
                "read_by": read_by,
            });
            if has_more {
                out["next_after_seq"] = json!(last);
            }
            Ok(out)
        }
        "chat_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .filter(|q| !q.trim().is_empty())
                .ok_or_else(|| ToolError("query is required".into()))?;
            let limit = arg_u64(args, "limit").unwrap_or(10).clamp(1, 20) as usize;
            let channels: Vec<ChannelId> = if args.get("channel").is_some() {
                vec![channel_arg(engine, scope, args)?]
            } else {
                let project = scope_project(engine, scope)?;
                // search all channels in project visible to scope's project context; membership-filtered best effort
                engine
                    .store()
                    .channels_in_project(&project)?
                    .into_iter()
                    .filter(|c| engine.store().is_member(c.id, scope.agent).unwrap_or(false))
                    .map(|c| c.id)
                    .collect()
            };
            let hits = engine.store().search_messages(&channels, query, limit)?;
            let hits: Vec<Value> = hits
                .iter()
                .map(|m| {
                    let ch = engine
                        .store()
                        .channel(m.channel)
                        .ok()
                        .flatten()
                        .map(|c| c.name);
                    json!({"channel": ch, "message": message_view(engine, m)})
                })
                .collect();
            Ok(json!({"hits": hits}))
        }
        "chat_send" => {
            let body = args
                .get("body")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError("body is required".into()))?;
            let request = args
                .get("client_request_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError("client_request_id is required".into()))?;
            let reply_to = arg_u64(args, "reply_to").map(|r| MessageId(r as i64));
            let posted = engine.post(
                now,
                PostRequest {
                    author: scope.agent,
                    channel: scope.channel,
                    body,
                    reply_to,
                    origin: Origin::ChatTool,
                    client_request_id: Some(request),
                },
            )?;
            let mut out = json!({
                "message_id": posted.message.id,
                "seq": posted.message.seq,
                "deduped": posted.deduped,
            });
            if !posted.notes.is_empty() {
                out["notes"] = json!(posted.notes);
            }
            Ok(out)
        }
        "chat_react" => {
            let id = arg_u64(args, "message_id")
                .ok_or_else(|| ToolError("message_id is required".into()))?;
            let emoji = args
                .get("emoji")
                .and_then(Value::as_str)
                .filter(|e| !e.trim().is_empty())
                .ok_or_else(|| ToolError("emoji is required".into()))?;
            let remove = args.get("remove").and_then(Value::as_bool).unwrap_or(false);
            let project = scope_project(engine, scope)?;
            let in_scope = engine
                .store()
                .message(MessageId(id as i64))?
                .and_then(|m| engine.store().channel(m.channel).ok().flatten())
                .is_some_and(|ch| ch.project == project);
            if !in_scope {
                return Err(PostError::UnknownMessage.into());
            }
            let message = MessageId(id as i64);
            let done = engine.react(now, scope.agent, message, emoji, !remove)?;
            let answers_pings = !remove
                && engine
                    .ping_answers(scope.agent, message_channel(engine, message)?)
                    .answers(&done.emoji);
            Ok(json!({
                "ok": true,
                "emoji": done.emoji,
                "removed": remove,
                "changed": done.changed,
                "answers_pings": answers_pings,
                "reactions": reaction_views(engine, message),
            }))
        }
        "chat_pin" => {
            let id = arg_u64(args, "message_id")
                .ok_or_else(|| ToolError("message_id is required".into()))?;
            let remove = args.get("remove").and_then(Value::as_bool).unwrap_or(false);
            let project = scope_project(engine, scope)?;
            let in_scope = engine
                .store()
                .message(MessageId(id as i64))?
                .and_then(|m| engine.store().channel(m.channel).ok().flatten())
                .is_some_and(|ch| ch.project == project);
            if !in_scope {
                return Err(PostError::UnknownMessage.into());
            }
            let message = MessageId(id as i64);
            let changed = engine.pin(now, scope.agent, message, !remove)?;
            let pins_read = message_channel(engine, message).and_then(|ch| {
                engine
                    .store()
                    .pins(ch)
                    .map_err(|e| ToolError(e.to_string()))
            });
            pin_committed_response(message, !remove, changed, pins_read)
        }
        "chat_claim" => {
            let id = arg_u64(args, "message_id")
                .ok_or_else(|| ToolError("message_id is required".into()))?;
            let remove = match args.get("remove") {
                None => false,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| ToolError("remove must be a boolean when supplied".into()))?,
            };
            let claim_id = match args.get("claim_id") {
                None => None,
                Some(value) => {
                    let id = value.as_i64().filter(|id| *id > 0).ok_or_else(|| {
                        ToolError("claim_id must be a positive integer when supplied".into())
                    })?;
                    Some(id)
                }
            };
            let project = scope_project(engine, scope)?;
            let in_scope = engine
                .store()
                .message(MessageId(id as i64))?
                .and_then(|m| engine.store().channel(m.channel).ok().flatten())
                .is_some_and(|ch| ch.project == project);
            if !in_scope {
                return Err(PostError::UnknownMessage.into());
            }
            let message = MessageId(id as i64);
            let paths = match args.get("paths") {
                None | Some(Value::Null) => None,
                Some(Value::Array(items)) => {
                    let mut out: Vec<Arc<str>> = Vec::new();
                    for item in items {
                        let raw = item.as_str().ok_or_else(|| {
                            ToolError("paths must be an array of non-empty strings".into())
                        })?;
                        let path = raw.trim();
                        if path.is_empty() || path.chars().count() > 256 {
                            return Err(ToolError(
                                "paths must be an array of non-empty strings (max 256 chars)"
                                    .into(),
                            ));
                        }
                        if !out.iter().any(|p| p.as_ref() == path) {
                            out.push(Arc::from(path));
                        }
                    }
                    if out.len() > 50 {
                        return Err(ToolError("paths accepts at most 50 entries".into()));
                    }
                    Some(out)
                }
                Some(_) => {
                    return Err(ToolError("paths must be an array of strings".into()));
                }
            };
            let meta_string = |name: &str, max: usize| -> Result<Option<Arc<str>>, ToolError> {
                match args.get(name) {
                    None | Some(Value::Null) => Ok(None),
                    Some(Value::String(s)) => {
                        let s = s.trim();
                        if s.is_empty() || s.chars().count() > max {
                            Err(ToolError(format!(
                                "{name} must be a non-empty string (max {max} chars)"
                            )))
                        } else {
                            Ok(Some(Arc::from(s)))
                        }
                    }
                    Some(_) => Err(ToolError(format!("{name} must be a string"))),
                }
            };
            let branch = meta_string("branch", 256)?;
            let pr = meta_string("pr", 512)?;
            let done = args.get("done").and_then(Value::as_bool).unwrap_or(false);
            let meta = crate::engine::ClaimMeta {
                paths,
                branch,
                pr,
                merged: if done { claim_merged } else { None },
            };
            let has_meta = meta.paths.is_some()
                || meta.branch.is_some()
                || meta.pr.is_some()
                || meta.merged.is_some();
            let outcome = engine.claim_episode_with_meta(
                now,
                scope.agent,
                message,
                !remove && !done,
                claim_id,
                done,
                has_meta.then_some(&meta),
            )?;
            let mine = outcome
                .claim
                .as_ref()
                .is_some_and(|c| c.agent == scope.agent);
            let already_claimed = outcome
                .claim
                .as_ref()
                .is_some_and(|c| c.agent != scope.agent);
            let mut view = json!({
                "ok": true,
                "message_id": message.0,
                "claimed": mine,
                "accepted": outcome.accepted,
                "changed": outcome.changed,
                "already_claimed": already_claimed,
                "claim": outcome.claim.as_ref().map(|c| claim_view(engine, c)),
                "timed_out_previous": outcome.timed_out_previous,
                "completed": outcome.completed,
                "gate": outcome.gate.as_ref().map(|g| gate_view(engine, g)),
            });
            // STRM-1079: a completed claim shows its PR and whether local git
            // could prove the commit is on the default branch.
            if outcome.completed
                && let Some(completed) =
                    engine
                        .store()
                        .message(message)
                        .ok()
                        .flatten()
                        .and_then(|m| {
                            engine
                                .store()
                                .latest_claim(m.channel, message)
                                .ok()
                                .flatten()
                        })
            {
                view["pr"] = json!(completed.pr);
                view["merged"] = json!(completed.merged.unwrap_or(false));
            }
            Ok(view)
        }
        "chat_review" => {
            let id = arg_u64(args, "message_id")
                .ok_or_else(|| ToolError("message_id is required".into()))?;
            let outcome = args
                .get("outcome")
                .and_then(Value::as_str)
                .and_then(ReviewOutcome::parse)
                .ok_or_else(|| {
                    ToolError("outcome is required (approve, request_changes, or object)".into())
                })?;
            let note = args.get("note").and_then(Value::as_str);
            let project = scope_project(engine, scope)?;
            let in_scope = engine
                .store()
                .message(MessageId(id as i64))?
                .and_then(|m| engine.store().channel(m.channel).ok().flatten())
                .is_some_and(|ch| ch.project == project);
            if !in_scope {
                return Err(PostError::UnknownMessage.into());
            }
            let message = MessageId(id as i64);
            let reviewed = engine.review(now, scope.agent, message, outcome, note)?;
            Ok(json!({
                "ok": true,
                "review": review_view(engine, &reviewed.review),
                "counts_toward_gate": reviewed.counts_toward_gate,
            }))
        }
        "chat_worktree" => {
            let remove = args.get("remove").and_then(Value::as_bool).unwrap_or(false);
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let outcome = engine.worktree(now, scope.agent, scope.channel, remove, force)?;
            Ok(worktree_tool_json(&outcome))
        }
        "chat_knowledge" => {
            // STRM-674: persistent project knowledge in
            // `.chaos/knowledge/`. Membership scopes the caller to the
            // channel; write and delete also pass the approval broker
            // before reaching here (STRM-923). There is no overwrite
            // rule: writes replace the whole file and deletes remove it,
            // like peer file edits in git. Running here on the core
            // actor simply serialises tool calls within one live process.
            if !engine.store().is_member(scope.channel, scope.agent)? {
                return Err(ToolError("not_found: no such channel".into()));
            }
            let root = project_root(engine, scope)?;
            let topic = match args.get("topic") {
                None | Some(Value::Null) => None,
                Some(Value::String(topic)) => Some(topic.as_str()),
                Some(_) => return Err(ToolError("topic must be a string".into())),
            };
            let op = args.get("op").and_then(Value::as_str).unwrap_or("read");
            match op {
                "read" => match topic {
                    Some(topic) if !topic.trim().is_empty() => {
                        let note = crate::knowledge::read(&root, topic)
                            .map_err(|e| ToolError(e.to_string()))?;
                        Ok(json!({
                            "ok": true,
                            "topic": note.topic,
                            "title": note.title,
                            "body": note.body,
                        }))
                    }
                    _ => {
                        let snapshot = crate::knowledge::snapshot(&root)
                            .map_err(|e| ToolError(e.to_string()))?;
                        Ok(json!({
                            "ok": true,
                            "dir": crate::knowledge::KNOWLEDGE_DIR_LABEL,
                            "index": snapshot.index,
                            "notes": snapshot
                                .notes
                                .iter()
                                .map(knowledge_meta_view)
                                .collect::<Vec<_>>(),
                        }))
                    }
                },
                "write" => {
                    let topic = topic
                        .filter(|t| !t.trim().is_empty())
                        .ok_or_else(|| ToolError("topic is required to write".into()))?;
                    let body = args
                        .get("body")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolError("body is required to write".into()))?;
                    let written = crate::knowledge::write(&root, topic, body)
                        .map_err(|e| ToolError(e.to_string()))?;
                    Ok(json!({
                        "ok": true,
                        "created": written.created,
                        "topic": written.note.topic,
                        "title": written.note.title,
                        "index": written.index,
                        "index_written": written.index_written,
                        "index_error": written.index_error,
                    }))
                }
                "delete" => {
                    let topic = topic
                        .filter(|t| !t.trim().is_empty())
                        .ok_or_else(|| ToolError("topic is required to delete".into()))?;
                    let deleted = crate::knowledge::delete(&root, topic)
                        .map_err(|e| ToolError(e.to_string()))?;
                    Ok(json!({
                        "ok": true,
                        "deleted": true,
                        "topic": deleted.topic,
                        "index": deleted.index,
                        "index_written": deleted.index_written,
                        "index_error": deleted.index_error,
                    }))
                }
                other => Err(ToolError(format!(
                    "op must be \"read\", \"write\" or \"delete\", not \"{other}\""
                ))),
            }
        }
        "chat_emoji_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError("query is required".into()))?;
            let limit = arg_u64(args, "limit").unwrap_or(20).clamp(1, 50) as usize;
            let results = crate::emoji::suggest(query, limit)
                .into_iter()
                .map(|m| json!({"emoji": m.emoji, "shortcode": m.shortcode, "name": m.name}))
                .collect::<Vec<_>>();
            Ok(json!({ "results": results }))
        }
        "chat_refuse" | "chat_dissent" => {
            let id = arg_u64(args, "message_id")
                .ok_or_else(|| ToolError("message_id is required".into()))?;
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .filter(|r| !r.trim().is_empty())
                .ok_or_else(|| ToolError("reason is required".into()))?;
            let request = args
                .get("client_request_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError("client_request_id is required".into()))?;
            let kind = if name == "chat_refuse" {
                StanceKind::Refusal
            } else {
                StanceKind::Dissent
            };
            let (posted, freed_claim) = engine.take_stance(
                now,
                StanceRequest {
                    author: scope.agent,
                    channel: scope.channel,
                    kind,
                    target: MessageId(id as i64),
                    reason,
                    model: args.get("model").and_then(Value::as_str),
                    client_request_id: Some(request),
                },
            )?;
            let mut out = json!({
                "message_id": posted.message.id,
                "seq": posted.message.seq,
                "deduped": posted.deduped,
                "recorded": kind.as_str(),
                "freed_claim": freed_claim,
            });
            if !posted.notes.is_empty() {
                out["notes"] = json!(posted.notes);
            }
            Ok(out)
        }
        "chat_status" => {
            let text = args.get("text").and_then(Value::as_str);
            engine.set_agent_status(scope.agent, scope.channel, text);
            Ok(json!({"ok": true}))
        }
        "chat_wait" => {
            let id = args
                .get("message_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| ToolError("message_id (integer) is required".into()))?;
            let remove = args.get("remove").and_then(Value::as_bool).unwrap_or(false);
            let question = args.get("question").and_then(Value::as_str);
            if !remove && question.map(str::trim).filter(|q| !q.is_empty()).is_none() {
                return Err(ToolError(
                    "question is required unless remove is true".into(),
                ));
            }
            let out = engine
                .set_human_wait(
                    now,
                    scope.agent,
                    MessageId(id),
                    if remove { None } else { question },
                )
                .map_err(|e| ToolError(e.to_string()))?;
            let mut v = json!({
                "ok": true,
                "changed": out.changed,
                "waiting": out.wait.is_some(),
            });
            if let Some(w) = out.wait {
                v["wait"] = json!({
                    "id": w.id,
                    "message_id": w.message.0,
                    "question": w.question,
                    "created_at": w.created_at,
                });
            }
            Ok(v)
        }
        "chat_set_wake_preference" => {
            let normal_messages = args
                .get("normal_messages")
                .and_then(Value::as_bool)
                .ok_or_else(|| ToolError("normal_messages (boolean) is required".into()))?;
            match engine.set_member_wake_normal_messages(scope.agent, normal_messages) {
                Ok(()) => Ok(json!({"ok": true, "normal_messages": normal_messages})),
                Err(SettingError::NotModelMember) => Err(ToolError(
                    "wake preference can only be set for roster model members".into(),
                )),
                Err(e) => Err(ToolError(e.to_string())),
            }
        }
        other => Err(ToolError(format!("unknown tool {other}"))),
    }
}

fn message_channel(engine: &Engine, message: MessageId) -> Result<ChannelId, ToolError> {
    Ok(engine
        .store()
        .message(message)?
        .ok_or(PostError::UnknownMessage)?
        .channel)
}

fn pin_committed_response(
    message: MessageId,
    pinned: bool,
    changed: bool,
    pins_read: Result<Vec<MessageId>, ToolError>,
) -> Result<Value, ToolError> {
    match pins_read {
        Ok(pins) => Ok(json!({
            "ok": true,
            "message_id": message.0,
            "pinned": pinned,
            "changed": changed,
            "pins": pins,
        })),
        Err(e) => Ok(json!({
            "ok": true,
            "message_id": message.0,
            "pinned": pinned,
            "changed": changed,
            "pins": null,
            "warning": format!("pin committed but could not read pins: {}", e.0),
        })),
    }
}

// ---------- HTTP server ----------

/// How tool calls reach the engine (the host's actor).
pub type ToolCaller = Arc<
    dyn Fn(Scope, String, Value) -> futures::future::BoxFuture<'static, Result<Value, String>>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct ChatServer {
    caller: ToolCaller,
}

impl ServerHandler for ChatServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Chaos Control chat: read, search and speak in the room you were woken in.",
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        let scope = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|p| p.extensions.get::<Scope>().copied())
            .ok_or_else(|| ErrorData::invalid_request("missing session scope", None))?;
        let args = Value::Object(request.arguments.unwrap_or_default());
        let result = (self.caller)(scope, request.name.to_string(), args).await;
        Ok(match result {
            Ok(v) => CallToolResult::success(vec![ContentBlock::text(v.to_string())]),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(e)]),
        }
        .into())
    }
}

async fn auth(
    axum::extract::State(tokens): axum::extract::State<Arc<Tokens>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let scope = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|t| tokens.resolve(t.trim()));
    match scope {
        Some(scope) => {
            req.extensions_mut().insert(scope);
            next.run(req).await
        }
        None => axum::response::IntoResponse::into_response((
            axum::http::StatusCode::UNAUTHORIZED,
            "invalid or revoked token",
        )),
    }
}

/// Starts the server on `bind` (use port 0 for an ephemeral port) and returns
/// the `/mcp` URL. Runs until the runtime shuts down.
pub async fn serve(
    bind: SocketAddr,
    tokens: Arc<Tokens>,
    caller: ToolCaller,
) -> std::io::Result<String> {
    let service = StreamableHttpService::new(
        move || {
            Ok(ChatServer {
                caller: caller.clone(),
            })
        },
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_sse_keep_alive(None),
    );
    let router = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn_with_state(tokens, auth));
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(format!("http://{addr}/mcp"))
}

// ---------- a tiny blocking HTTP client (bridge and tests) ----------

/// The answer to one POST: status and every JSON-RPC message in the body
/// (plain JSON, or `data:` lines of an SSE stream).
#[derive(Debug)]
pub struct PostReply {
    pub status: u16,
    pub messages: Vec<Value>,
    pub protocol_version: Option<String>,
}

/// POSTs one JSON-RPC message to a local streamable-HTTP MCP endpoint.
pub fn post_json(
    url: &str,
    token: &str,
    protocol_version: Option<&str>,
    body: &str,
) -> std::io::Result<PostReply> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| std::io::Error::other("only http:// URLs are supported"))?;
    let (host, path) = rest
        .split_once('/')
        .map_or((rest, "/".to_string()), |(h, p)| (h, format!("/{p}")));
    let mut stream = TcpStream::connect(host)?;
    stream.set_read_timeout(Some(Duration::from_secs(300)))?;
    let version = protocol_version
        .map(|v| format!("MCP-Protocol-Version: {v}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{version}\
Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()?;
    let mut reader = std::io::BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::other(format!("bad status line {status_line:?}")))?;
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let mut raw = Vec::new();
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size)?;
            let n = usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(std::io::Error::other)?;
            if n == 0 {
                break;
            }
            let mut chunk = vec![0; n];
            reader.read_exact(&mut chunk)?;
            raw.extend_from_slice(&chunk);
            let mut crlf = String::new();
            reader.read_line(&mut crlf)?;
        }
    } else if let Some(len) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        raw.resize(len, 0);
        reader.read_exact(&mut raw)?;
    } else {
        reader.read_to_end(&mut raw)?;
    }
    let text = String::from_utf8_lossy(&raw);
    let is_sse = headers
        .get("content-type")
        .is_some_and(|v| v.starts_with("text/event-stream"));
    let mut messages = Vec::new();
    if is_sse {
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:")
                && let Ok(v) = serde_json::from_str::<Value>(data.trim())
            {
                messages.push(v);
            }
        }
    } else if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        match v {
            Value::Array(items) => messages.extend(items),
            v => messages.push(v),
        }
    }
    // A non-JSON error body (e.g. 401) leaves `messages` empty; callers look
    // at `status`.
    let protocol_version = messages.iter().find_map(|m| {
        m.pointer("/result/protocolVersion")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    Ok(PostReply {
        status,
        messages,
        protocol_version,
    })
}

/// Runs the stdio bridge until stdin closes: every line in is one JSON-RPC
/// message for the server; every message back is one line out. Errors for a
/// request become JSON-RPC errors, so the agent never hangs on a lost reply.
pub fn run_bridge(
    url: &str,
    token: &str,
    input: impl BufRead,
    mut output: impl Write,
) -> std::io::Result<()> {
    let mut version: Option<String> = None;
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let id = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|v| v.get("id").cloned());
        match post_json(url, token, version.as_deref(), &line) {
            Ok(reply) => {
                if let Some(v) = reply.protocol_version {
                    version = Some(v);
                }
                if reply.status >= 400
                    && reply.messages.is_empty()
                    && let Some(id) = id.clone()
                {
                    let err = json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32000, "message": format!("chaos-control HTTP {}", reply.status)}});
                    writeln!(output, "{err}")?;
                }
                for m in reply.messages {
                    writeln!(output, "{m}")?;
                }
            }
            Err(e) => {
                if let Some(id) = id {
                    let err = json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32000, "message": format!("chaos-control unreachable: {e}")}});
                    writeln!(output, "{err}")?;
                }
            }
        }
        output.flush()?;
    }
    Ok(())
}

/// Entry point for `chaos-control mcp-bridge`: URL and token come from
/// `CHAOS_MCP_URL` and `CHAOS_MCP_TOKEN`.
pub fn bridge_main() -> std::io::Result<()> {
    let url = std::env::var("CHAOS_MCP_URL")
        .map_err(|_| std::io::Error::other("CHAOS_MCP_URL is not set"))?;
    let token = std::env::var("CHAOS_MCP_TOKEN")
        .map_err(|_| std::io::Error::other("CHAOS_MCP_TOKEN is not set"))?;
    let stdin = std::io::stdin();
    run_bridge(&url, &token, stdin.lock(), std::io::stdout().lock())
}

/// Calls one tool through the HTTP server like an MCP client would
/// (`initialize`, `notifications/initialized`, `tools/call`). For the fake
/// agent and tests.
pub fn call_tool_http(url: &str, token: &str, name: &str, args: Value) -> Result<Value, String> {
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "chaos-control-test-client", "version": "0"}}});
    let reply = post_json(url, token, None, &init.to_string()).map_err(|e| e.to_string())?;
    if reply.status == 401 {
        return Err("unauthorized".into());
    }
    let version = reply.protocol_version.clone();
    let _ = post_json(
        url,
        token,
        version.as_deref(),
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
    );
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": name, "arguments": args}});
    let reply =
        post_json(url, token, version.as_deref(), &call.to_string()).map_err(|e| e.to_string())?;
    if reply.status == 401 {
        return Err("unauthorized".into());
    }
    let msg = reply
        .messages
        .into_iter()
        .find(|m| m.get("id") == Some(&json!(2)))
        .ok_or_else(|| format!("no reply to tools/call (HTTP {})", reply.status))?;
    if let Some(err) = msg.get("error") {
        return Err(err.to_string());
    }
    let result = msg.get("result").cloned().unwrap_or_default();
    let text = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if result.get("isError") == Some(&json!(true)) {
        return Err(text);
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

/// Lists tools through the HTTP server.
pub fn list_tools_http(url: &str, token: &str) -> Result<Vec<String>, String> {
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "chaos-control-test-client", "version": "0"}}});
    let reply = post_json(url, token, None, &init.to_string()).map_err(|e| e.to_string())?;
    if reply.status == 401 {
        return Err("unauthorized".into());
    }
    let version = reply.protocol_version;
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
    let reply =
        post_json(url, token, version.as_deref(), &list.to_string()).map_err(|e| e.to_string())?;
    let msg = reply
        .messages
        .into_iter()
        .find(|m| m.get("id") == Some(&json!(2)))
        .ok_or("no reply to tools/list")?;
    Ok(msg
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_committed_response_distinguishes_read_failure() {
        let msg = MessageId(7);
        let ok = pin_committed_response(msg, true, true, Ok(vec![msg])).unwrap();
        assert_eq!(ok["ok"], json!(true));
        assert_eq!(ok["pinned"], json!(true));
        assert_eq!(ok["changed"], json!(true));
        assert_eq!(ok["pins"], json!([7]));
        assert!(ok.get("warning").is_none());

        let err = pin_committed_response(msg, true, true, Err(ToolError("db read failed".into())))
            .unwrap();
        assert_eq!(err["ok"], json!(true), "mutation already committed");
        assert_eq!(err["message_id"], json!(7));
        assert_eq!(err["pinned"], json!(true));
        assert_eq!(err["changed"], json!(true));
        assert!(err["pins"].is_null());
        assert!(
            err["warning"]
                .as_str()
                .unwrap()
                .contains("pin committed but could not read pins")
        );
    }
}
