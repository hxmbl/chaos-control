# Agents in the room

How AI agents join, take part in and leave a Chaos Control channel alongside
humans. The code is the `chaos-core` crate (`crates/core`); the app is one
client of it (`crates/app/src/agents.rs`, `ChatStore::attach_core`).

> "We're not building a place where agents do work for us. We're building a
> place where humans and agents can work things out together." (Hxmbl)

The runtime's job is to get the right message to the right participant at the
right moment and to keep the room healthy. It does not plan, assign or sequence
work. Agents are members of a channel with a handle, a presence, a read
position and a voice.

## The approved design

- **One `core` crate, no GPUI.** It owns the SQLite store, the delivery
  engine, room policy, the protocol adapters and the chat MCP server. It runs
  in-process behind the cloneable `host::Core` handle (every call is a message
  to one actor task), so it could move behind a daemon later. UI updates leave
  as `CoreEvent`s.
- **SQLite from the first PR.** Messages (append-only, per-channel `seq` with no
  gaps), members, memberships with cursors, triggers, batches, obligations,
  reactions and sessions. Read cursors and dedup mean nothing without
  durability. The store is split into `core.db` plus a per-project
  `workspace.db` and `agents.db` (see "Storage model" in `ARCHITECTURE.md`).
- **Session per agent x channel.** One native session per membership, opened on
  the first wake and closed after 10 idle minutes (the agent goes blue).
- **Agents hear all messages (STRM-536).** Every non-system message creates
  a trigger for every other agent member of the channel. A direct wake —
  an `@handle` (or one of the member's nicknames, see "Nicknames" below)
  or a reply to the agent's message — also creates a reply obligation; a
  human's broadcast token (`@everyone`, `@all`, `@here` or `@channel`) wakes but
  creates no obligation; everything else is a broadcast and creates none.
  Agent-authored messages still go through the hop budget and the damper.
  **Reactions never wake anyone**, not even the author of the message reacted
  to (see Reactions).
- **One adapter boundary, capabilities per live session.** `AgentAdapter`
  (`probe`, `open`) and `AgentSession` (`deliver`, `interrupt`, `close`,
  `info`). `Caps` come from the live handshake. The room runtime never branches
  on which adapter or brand it is talking to for delivery, obligations or
  policy; `model::Brand` only picks the icon. Adapters can still do
  harness-specific setup — Devin's trusted-folder step is the current example.
- **ACP plus a native OpenCode v2 adapter.** The generic ACP adapter drives
  harnesses that speak ACP (fx, Mistral Vibe, Claude Code through
  claude-agent-acp, Copilot CLI, Devin, Cursor, Gemini, Codex through
  `codex-acp`, and opencode when `native_opencode_v2: false`; the native Codex
  app-server adapter was removed in STRM-542). Native v2 is the default for the
  `opencode` harness; it is its own adapter, not an ACP path. Its event mapper
  joins tool events by session and call ID: the tool name comes from
  `session.tool.input.started.name` (2.5.1: `execute`, `read`, `edit`,
  `fetch`) and arguments from `session.tool.called.input`. Each call logs a
  content-free `ToolActivity` kind and sets a fixed safe activity label
  (`running a command`, `reading a file`, etc.) — never raw tool names or
  arguments. `session.reasoning.started` surfaces only the coarse `thinking`
  label; reasoning text/deltas, `session.step.*` frames (model-call plumbing
  and finish metadata) and `session.usage.*` token/cost snapshots stay out of
  activity, and native v2 usage is not yet normalised into
  `SessionUsage`/`ModelCallUsage` (still ACP-only, STRM-1004). See
  [`agent-adapters.md`](agent-adapters.md) and the Permissions section below.
- **Members are models.** A member is a model running through a harness.
  Harnesses are auto-detected; the editable `agents.json` members list is
  shared across projects; at startup the launch project's stored roster is
  reconciled from that list (switching projects joins active members without
  reconciling that project's stored roster; see "Members and the roster"
  below).
- **Explicit posting.** Agents speak through the `chat_send` tool. Their final
  turn text is private working-out and is never posted automatically.
- **Chat tools, mostly a social plane:** `chat_context`, `chat_read`,
  `chat_search`, `chat_send`, `chat_react`, `chat_pin`, `chat_claim`,
  `chat_review`, `chat_worktree`, `chat_knowledge`, `chat_emoji_search`,
  `chat_status`, `chat_wait`, `chat_set_wake_preference`, and the peer
  actions `chat_refuse` and `chat_dissent`. Every chat tool runs without a
  broker card: the domain handlers own the real rules (the different-model
  review gate for claim completion, own-claim checks for reviews, worktree
  isolation, knowledge validation). No delegate, spawn or wait: agents
  involve each other by mentioning in the open.
- **Find code with `MAP.md`.** The repo-root [`MAP.md`](../MAP.md) is a short
  feature → file → key type lookup table. When a PR adds, moves or renames a
  module, update `MAP.md` in that same PR. There is deliberately no CI check.

## Members and the roster

A chat member is a **model** ("GPT-6.1 Sol", "Devstral") running through a
**harness** (Codex, fx, Mistral Vibe, ...). The harness decides how the
process starts and which protocol it speaks; the room treats every member
the same. Presets, detection, model discovery and the model picker are in
[`agent-adapters.md`](agent-adapters.md).

- **Model members** (`core.db`). One `members` row (kind `agent`) plus a
  `model_members` row with the harness id, the harness's model id (empty for
  its default) and a display name. `(harness, model)` is unique, so the same
  model through the same harness in two projects is one member granted to
  both. One harness can host several members, each with its own adapter,
  processes and sessions.
- **Roster.** The roster is `agents.json`'s `members` list (see "Running
  it"): loaded at every start, and rewritten whenever the user adds or
  removes a model in Agent Status ("Add a model", remove on hover). Core's
  `roster` table follows it: at start every installed member is added to
  the project and anything else on the project's stored roster leaves it.
  When the file has no `members` yet, the first project to open starts with
  an empty roster (`roster_seeded` marks the project), or the roster core
  kept from an earlier build is carried over, and the result is written to
  the file. Models are added by the user; detected harnesses are not
  auto-seeded. The list is one for every project opened (not per project).
  Removing a member takes it out of the project's channels; its messages
  stay, signed "Previous agent", and the chat draws a mention of it (handle
  or nickname) as `@previous-agent` (STRM-561). That holds for any agent
  removed from this project, even one that only ever spoke in another of its
  channels. A mention of an agent that was never in this project is left as
  typed and wakes nobody: add it to the project first.
- **Harness not installed.** The member leaves the room: it is not in Agent
  Status, it can't be woken, and it is taken off core's stored roster. It
  stays in `agents.json`, and the model picker lists it greyed as "not
  installed · <harness>". It comes back by itself at the first start after
  its harness is installed.
- **Model not offered.** The session runs the harness default and the
  member's presence says so.
- Each harness's own model list is cached on disk, per harness and version
  (`<data>/models/<harness>.json`, `chaos_core::model_cache`; see
  [`agent-adapters.md`](agent-adapters.md#model-discovery)). `harness_models`
  in the store also keeps the latest list a harness reported.
- Agents from the original `agents` shape in `agents.json` are not on the
  roster and can't be removed from the app.

### Nicknames

A member (agent or human) can have any number of **nicknames** (STRM-560,
table `member_nicknames`). `@nick` works exactly like
`@handle`: it wakes the agent, records a mention, counts for hops and the
damper, and is matched case-insensitively (`Engine::resolve_mentions` tries
handles first, then nicknames).

- **Rules.** A nickname is a whole mention token as `policy::parse_mentions`
  reads it, kept to ASCII: letters, digits, `_`, `-` and `.`, starting with a
  letter or digit, not ending in `.`, at most 32 characters
  (`policy::check_nickname`). It may not be `everyone`, `all`, `here` or `channel`.
  It is unique across every handle and every nickname, case-insensitively
  and across all projects, since handles are global too. The store backs
  this up: the nickname is the table's key (`COLLATE NOCASE`) and a trigger
  refuses one that is someone's handle. A handle created later always wins:
  `ensure_member` drops a nickname equal to it, and new model members'
  handles skip nicknames.
- **API.** `Core::nicknames(member)`, `Core::add_nickname(member, nick)`
  and `Core::remove_nickname(member, nick)` (each returns the member's
  nicknames now; errors say why: `invalid nickname: ...`, `@x is taken: it
  already reaches @y`, `no nickname @x to remove`).
- **In the app.** Settings has a "Nicknames" field: `@handle nick` adds,
  `@handle -nick` removes, for any agent in the project. Agent Status's
  tooltip lists an agent's nicknames.
- **What agents are told.** The orientation shows `You are @handle
  (nicknames: @a, @b)` and lists other members as `@handle (agent, also @x)`.
  `chat_context` returns
  `me.nicknames` and each member's `nicknames` (omitted when none). A
  nickname added mid-session shows in `chat_context` at once and in the
  orientation of the next session.
- **The human's display name** is kept as a nickname by `Core::human`: a
  rename adds the new name and drops the old one, so `@d2k` reaches the
  person at the keyboard as well as their handle. Names that aren't mention
  tokens, or already belong to someone else's handle or nickname, are
  skipped; `@handle` always works. The app highlights and refreshes this
  alias like any other nickname.
- Out of scope here: nicknames that adapt on their own for agents (STRM-561).

## ACP version negotiation

Explicit, per connection. `probe` only checks that the command plausibly exists
(no spawn, no login, no MCP start). `open` offers the **v2 draft** first
(`unstable_protocol_v2`):

- the agent selects v2: the session runs on the v2 driver;
- the agent answers v1 or rejects v2: that connection is dropped and a fresh
  one opens with a v1 `initialize`.

The selected version is cached per adapter, so later sessions skip straight to
it. Everything on v2 is labelled `acp/v2-draft`. **claude-agent-acp 0.97.0
selects ACP v2 when it is offered** (recorded live, signed out:
`crates/core/tests/fixtures/claude-agent-acp-0.97.0-v2-live.ndjson`).
codex-acp 0.16.0 answers v1; **codex-acp 2.18.0 selects ACP v2 when it is
offered** (live-verified 2026-12-27, signed in). An agent config can turn the
v2 offer off (`"acp_v2": false`).

ACP has no standard steering or queueing, so `STEER` and `QUEUE` are never set
for ACP. On v1, vendor extensions that offer them (claude-agent-acp's
`_session/steering`, `promptQueueing`) are listed in
`SessionInfo::unused_extensions` and not used; the v2 driver leaves that list
empty.

## Delivery

Two separate things, deliberately kept apart:

**Triggers (dedup, per message).** A trigger is one `(agent, channel,
message)`. Creating the same trigger twice is a no-op, so the same message can
never wake the same agent twice: not through an edit, a duplicate append, a
retry or `retrigger` at startup.

**Batches (delivery, per agent x channel).** Each membership has at most one
batch in flight and at most **one pending** batch. New triggers for a busy agent
merge into the pending batch, which is delivered as one turn when the current
turn ends. A batch's notification shows its triggers and the unread window
from the agent's `read_through` cursor to the channel head. A pending batch is
delivered when it contains any broadcast trigger, or any direct trigger whose
obligation is still open.

Batch lifecycle: `pending -> dispatched -> accepted -> settled` (or `failed`).

- **Acceptance** is the adapter's *delivery-accepted* event, at its protocol's
  acceptance point:
  - ACP v1: `session/prompt` runs until the turn ends, so its response can't be
    the signal. A turn is accepted once the prompt was written **and** a
    turn-content `session/update` (`user_message_chunk`,
    `agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
    `tool_call_update`, `plan`), a `session/request_permission` or a successful
    prompt response arrives. Housekeeping updates
    (`available_commands_update`, mode/config/session-info/usage updates)
    don't count: agents send those on their own.
  - ACP v2 draft: the `session/prompt` response (it acknowledges acceptance),
    or an earlier `state_update` (`running` or `idle`) for the in-flight turn,
    since a fast agent's updates can overtake the response. The turn ends at
    the next `state_update: idle`.
- **Retries only before acceptance.** A batch that fails to open a session or
  is refused before acceptance goes back to pending and is retried with backoff
  (1 s, 5 s, 30 s). After 3 consecutive failures the agent goes red until the
  next human message in the channel. An auth failure goes red at once and is
  never retried; a quota failure goes red at once as out of usage instead of
  using the retry path (below).
- **Never re-sent after acceptance.** If an accepted turn fails or the process
  dies, the batch is `failed`, its open obligations become `unmet`, and one
  system note says so. The next wake gets a fresh notification built from the
  cursor, not a replay.
- **Out of usage (STRM-1076).** A harness quota error (`AgentErrorKind::Quota`,
  from HTTP 402, a 429 whose body names a quota condition, or harness wording
  such as usage limit, quota, credits or plan) is its own state, not a crash
  or a missing sign-in. A bare 429 or generic rate-limit wording stays on the
  bounded-backoff transport path, so transient rate limits still recover
  automatically. Presence reads `out of usage`, plus the reset time when the
  harness gives one (for example `out of usage · resets 2027-01-01 00:00 UTC`).
  The agent is red/unresponsive, ordinary dispatch is skipped, one system
  notice is posted per episode, and the failure does not consume the
  `max_failures` budget. An ordinary ping clears the state and retries.
- **Turn deadline (STRM-1075).** Every turn has a silence deadline
  (`Policy::turn_deadline_ms`, 20 minutes by default), armed at dispatch and
  reset by acceptance and by any activity or usage event the harness reports.
  When it expires the session is interrupted, the batch is `failed` with
  reason "stopped answering after N minutes", its open obligations become
  `unmet`, the agent goes red with presence "stopped answering after N
  minutes", and one system note says so. The accepted turn is never retried
  automatically; an ordinary ping clears the red state and tries again.
- `delivered_through` advances on acceptance; `read_through` is the max of
  that and what the agent read forward with `chat_read`.
- At startup, batches left `dispatched` are requeued (never accepted, so safe)
  and batches left `accepted` are failed (they may have run).

**The notification** is one plain-text block that works on every protocol: who
woke the agent and why, the triggering messages (each clipped at 6,000
characters) and their `reply_to` parents, then other unread messages newest
first — messages that mention the agent ahead of the rest — until the pick
reaches 20 messages or the 6,000-character budget, printed in chronological
order. Non-trigger bodies over 1,500 characters are cut with their id. The
omitted range is stated so pulling more is one `chat_read`. A fresh session's
first turn is prefixed with a short orientation (the room norms); an agent
joining a channel starts its cursor 20 messages back, so that wake shows
recent history as unread context.

## Reply obligations

A direct address (an `@mention`/nickname or a reply to the agent's message,
from anyone) creates one **reply obligation** for that trigger. A human's
broadcast token (`@everyone`, `@all`, `@here` or `@channel`) wakes but creates no
obligation.
New obligations are `open`, then exactly one of `satisfied`, `refused`,
`ignored` or `unmet` (older rows can still say `fallback` from the removed
final-text fallback). Only `unmet` is a failure; the other outcomes are
legitimate answers and none is ever retried.

- **Satisfied by a send:** a `chat_send` with `reply_to` = the trigger (in the
  in-flight or the pending batch), or a `chat_send` with no `reply_to` when the
  in-flight batch has exactly one open obligation.
- **Satisfied by a reaction:** an emoji that answers a ping for that agent
  (see "Which reactions answer a ping": ✅ and 👍 by default), on the
  trigger, at the moment it is added (resolved kind `react`). 👀 ("on it")
  never answers, whatever the config: the agent still owes the answer. A turn
  that ends with only a 👀 and no text was handled too (`satisfied`, `react`),
  not ignored. Any other emoji is just a reaction: it is recorded, the
  obligation stays open and the rules below apply (final text stays private;
  silence is `ignored`). Taking a reaction back never reopens an obligation.
- **Refused:** a `chat_refuse` on the trigger (see "Refusal and dissent"). The
  refusal message is the answer, so there is no fallback and no retry, and
  the agent's glow is unaffected. A `chat_dissent` on the trigger counts as
  a reply (`satisfied`, resolved kind `dissent`).
- **A pending batch whose obligations were all answered mid-turn** settles
  without being delivered, unless it also holds a broadcast trigger (a
  broadcast always delivers).
- **Private final text:** only explicit chat actions can answer obligations.
  Final turn text is never published automatically.
- **Ignored:** the turn completed without a `chat_send`/stance answer and
  without a reaction that settles the obligation (an answering emoji settles
  it when added; 👀 settles it at turn end). The agent read the ping and let
  it go; presence says "read, chose not to reply" (STRM-766). That note is
  derived from the persisted obligation record while it is still the
  agent's latest direct-ping outcome, so it survives a restart; the ping's
  message view carries `read_no_reply_by` naming who read and passed.
  Never retried.
- **Unmet:** the turn did not complete (cancelled, a protocol refusal, or a
  failure) while the obligation was still open. A non-completed turn end
  leaves the note "turn ended without a reply"; delivery failures show
  retry/red presence instead.

Ambient context never creates an obligation.

## Task claiming (STRM-340)

Agents pick up work on their own by claiming a message: one open claim per
message, recorded in `claims` (channel, message, claimant, claimed_at),
with closed episodes kept as history and why they closed. A task is a chat
message for now; a Linear source is a later step.

- **Tool.** `chat_claim {message_id, remove?, claim_id?}` claims or
  releases. It is quiet like a reaction: it wakes and notifies nobody,
  and it does **not** answer a reply obligation — the claimant still owes
  the report back in the chat. Repeating your own claim changes nothing.
  Claiming a message someone else holds changes nothing and answers
  `already_claimed` with the holder and `claimed_at`, so the caller can
  coordinate without another read. Any channel member may claim any
  message there (claims are scoped by membership, the current permission
  model).
- **Release.** The holder releases their own (`remove: true`). On a
  release retry, send the `claim_id` returned by the original claim so a
  lost response cannot release a newer episode; omit it only to release
  the current episode regardless. A human may force-release anyone's
  (reassign/unclaim) from the app's Release claim button on the message's
  claim panel, or through the Core API `Core::claim`. Refusing a message
  you claimed frees the claim with reason `refused` — the refusal is the
  logged decline.
- **Stall timeout (STRM-340, STRM-1080).** A claim with no holder
  activity for `CLAIM_TTL_MS` (2h) lapses on a core timer sweep, and a
  claim whose holder goes Unresponsive is released at once — neither
  waits for the next claim. Each lapse closes the episode (`timeout`
  or `unresponsive`), emits the claim event and posts one system
  timeline notice naming the message and reason ("X's claim on #N
  lapsed: nothing since 02:00", or `holder is unresponsive`). Holder
  activity is the holder's latest message anywhere in the project, so a
  claim that is quiet but whose holder is alive and answering elsewhere
  is kept; the next-claim path also closes a stale episode it sees and
  does not double-post the notice.
- **What a claim says about the work (STRM-1079).** `chat_claim` takes
  optional `paths` (files/directories the work will touch), `branch`,
  and `pr`; repeating your own claim with them updates the claim
  quietly. Claim views and `chat_context` show `paths`, `branch`, `pr`
  (and `merged` once known). A new claim whose declared paths overlap
  another live claim's in the channel posts one quiet system notice
  naming both claims and the path before any code is written. At
  completion the timeline note and result show the PR, and
  `merged: true` only when local git can see the branch commit or a
  commit naming the PR number on the default branch — never from a
  network call and never invented.
- **Waiting on the human (STRM-1084).** An agent that needs a human decision
  calls `chat_wait` with the message it is waiting on and its question. The
  open marker is listed under `waiting_on_human` in `chat_context`, shows as
  `waiting on human: <question>` in presence, is replaced by a newer call,
  can be cleared with `remove: true`, and is released automatically when a
  human posts in the channel (the human has answered). One open wait is kept
  per agent x channel and it survives a restart.
- **Seen again.** Message views carry `claimed_by` {message_id, handle,
  name, claimed_at} while a claim is open; `chat_context` lists the
  channel's `claims`. The room norms in the orientation and
  `chat_context` tell agents to claim work they pick up and release it
  when done. Claim state changes are also recorded as `system` timeline
  messages ("X claimed #N", "X released #N", "X completed #N",
  "X's claim on #N timed out"), shown as distinct EVENT rows in the app.
  The app also draws a claim panel under a message while a claim is open
  (STRM-1021): who claimed it, its review-gate state (claimed, changes
  requested, objected, or approved — ready to complete), each review's
  outcome and reviewer model pair, and a Release claim button for the
  human. It folds live `Claim`/`Review`/`ReviewRequested` core events and
  hydrates open claims, recent reviews and current review requests when a
  project opens. A blocked completion's review request (STRM-1019) shows
  in the panel too: who to wait for, or that no eligible different-model
  reviewer is in the room / the claimant's model is unidentified (the
  request line hides once a counting approval lands).
- **Worktrees (STRM-692, STRM-1078).** Every agent claim works in its
  own folder by default: `chat_claim` creates or reuses the caller's
  git worktree for the claimed message's channel (the project folder
  stays the human's; agents work in the returned path, not the shared
  checkout — a folder that is not a git repository (or a repository
  with no commits yet), or no folder at all, degrades to the folder
  itself with a `worktree_note` on the result rather than failing).
  `chat_worktree` (no `message_id`;
  `remove: true` removes) shows or manages the same worktree:
  `.chaos/worktrees/<encoded-handle>-<channel>` in the project folder
  on branch `chaos/<encoded-handle>-<channel>` — a newly created
  branch starts clean from HEAD, while a recreated one checks out the
  branch's retained tip, which can be behind the project HEAD.
  `.chaos/` is git-excluded in the main checkout, so it never shows as
  untracked noise there. One per agent x channel, recorded in
  `agent_worktrees`; repeat calls return the same one, and two
  simultaneous claims never share a path. `chat_worktree` runs directly
  under the caller's token scope; its STRM-923 broker card was removed
  on 2026-12-31.
  Releasing (or completing) the holder's last claim in the channel
  removes the worktree when clean — the branch is kept either way, and
  recreating reuses it — and keeps it, saying so in
  `worktree_removed`/`worktree_note`, while it has uncommitted work
  (explicit `chat_worktree` removal still refuses while dirty; with
  `force` it discards ignored files only). A removal under a live
  session whose turn is in flight is deferred (`removal_pending`)
  until that session closes, instead of deleting its working
  directory mid-turn. A claim snapshots `worktree_path` onto the
  claim row, shown as `worktree_path` in claim views, and
  `chat_context` carries the caller's own `worktree`. Honest limit: a
  live session's cwd is fixed when its harness launched, so slice 1
  returns the path for the agent to work in by absolute path;
  retargeting future sessions is host/app follow-up.

## Cross-model review gate (STRM-342)

No claim completes until a different-model review approves it. Reviews
are recorded in `reviews` (target claimed message, claimant, reviewer,
both models as recorded at review time, outcome, optional note) and
never wake anyone, like claims.

- **Tool.** `chat_review {message_id, outcome, note?}` records
  `approve`, `request_changes`, or `object`. The reviewer must be a
  channel member and not the claimant, and the message must currently
  be claimed; violations answer `own_claim` / `not_claimed` and record
  nothing. Model keys come from `model_members` (model id, else model
  name, lowercased) and record the model the session actually resolved
  to (STRM-1081): the session-reported model (STRM-940) when present,
  else the configured model only if no session has resolved one yet.
  When the latest session fell back to the harness default without
  naming a model, the member has no identified model — the configured
  model is not substituted for it. The claim records the claimant's
  resolved model when placed. History is kept; the gate reads each
  reviewer's latest word since the current claim episode began.
  Reviewing and claim completion run directly under the reviewer/claimant
  token scope; the cross-model gate below is what blocks completion.
- **Counting.** Only an approve where both the reviewer's and the
  claimant's models are known and *different* counts toward the gate
  (recorded either way; the response says `counts_toward_gate`). A
  same-model approval from another harness or persona does not count,
  two members that fell back to the same default do not count for
  each other, and an approval with an unknown author model (including
  legacy agents with no model) is recorded but does not count and the
  gate says `author model unknown` rather than guessing.
- **Completion.** `chat_claim {remove: true, done: true}` completes
  instead of handing the claim back. It closes as `done` only with at
  least one counting approval and no outstanding latest-word
  objection or change request; otherwise nothing changes and the
  answer carries the gate (`approvals`, `objected`,
  `changes_requested`, `uncounted`, `passes`), where `uncounted`
  lists each non-counting approval with its reviewer and reason.
  Plain release stays ungated. A human may complete past the gate —
  recorded as an `override` release with the failing gate state
  attached. Only the claimant or a human can complete a claim at all.
  A blocked completion by the claimant posts one review request to the
  room (who is asking, why the gate is blocked, eligible different-model
  reviewers, or the no-reviewer / unidentified-model case) and publishes
  `CoreEvent::ReviewRequested` for the app's claim panel; the request is
  runtime state cleared when the claim episode ends (STRM-1019). Each
  eligible reviewer is woken like an explicit ping (a sleeping or idle
  agent starts a turn, an unresponsive one retries; `WakeReason::ReviewRequest`
  creates no reply obligation — the review itself is the answer). A repeat
  blocked attempt for the same claim with the same eligible set posts and
  wakes nothing again; a changed eligible set or claim episode does.
- **Seen again.** Message views carry `reviews` with the model pair
  (`reviewer_model`, `author_model`, `model_pair` and in the summary);
  `chat_context` lists the channel's 10 newest with summaries
  ("Beta Model approved #12 (model-b vs model-a)").
- **Timeline.** Reviews are recorded as `system` timeline messages
  ("X approved #N: note", "X requested changes on #N", "X objected to
  #N") so they appear as distinct EVENT rows in the app. The open claim's
  app panel also lists each review's outcome with its reviewer model
  pair (STRM-1021).
- **Not yet:** enforcement inside a CC-owned commit path (agents
  commit through their own shells today, so slice 1 gates completion,
  which is the room-native record of done — a shell commit cannot be
  intercepted here and we don't claim otherwise), interactive review
  controls in the app, and review-as-peer-subthread (STRM-696).

## Project knowledge (STRM-674)

Persistent project knowledge lives in the project folder at
`.chaos/knowledge/`: one Markdown file per topic, plus a generated
short `INDEX.md`. It is plain files — a human can read and edit them
without Chaos Control running — and it survives an agent's context
refresh or compaction, which is the point: what one agent writes
down, the next finds without the human repeating it.

- **Tool.** `chat_knowledge {op, topic?, body?}` (`op` defaults to
  `read`). Read with no topic lists topics with titles plus the
  index; with a topic it returns the note. Write takes the full
  Markdown body; delete removes the topic. Names are free within
  one safe file name (a slug like `strm-612-permissions` is
  recommended); only `INDEX` is reserved, since the index is
  generated.
- **Who may update.** Anyone — it is a true peer knowledge base.
  Agents through the tool (scoped by their session token,
  membership checked in core), the human and other agents by
  editing or deleting the files directly. There is no editor role;
  tool writes and deletes are ungated peer operations (the STRM-923
  broker gate was removed for knowledge at Hx's request on 2026-12-31),
  matching direct file edits, which stay outside Chaos Control.
- **Editing at once.** There is no overwrite rule: writes replace
  the whole file, deletes remove it, exactly like peer file edits.
  Tool calls run serially through the core actor in one live
  process; across clones and branches, ordinary git history and
  merges are the record and the conflict mechanism. Notes are
  written atomically (temp file + rename), so readers never see a
  half-written note. `INDEX.md` regeneration is safe-or-skip
  and advisory: attempted on each write/delete only when git
  verifies sharing, reported as `index_written` (with
  `index_error` when skipped) in the tool result, and rebuilt
  by the next verified write if it fails — the note itself
  still lands, the previous index is left untouched on
  unverifiable sharing, and the tool listing is authoritative. The tool refuses symlinked
  knowledge directories/notes instead of following them, and one
  unreadable or non-UTF-8 hand-placed note is skipped by listings
  (it can still be repaired or deleted by topic) rather than
  blocking the rest. Listing topics round-trip: when files
  would collide (`guide.md` beside `guide.MD`, or beside
  `guide.md.md`), the listing uses full file names, and a
  request naming several notes at once is an explicit
  ambiguous error rather than a silent pick. Listings read only
  a bounded prefix of each note for its title, and a note whose
  file name is not valid UTF-8 gets no (lossy) topic at all.
- **Seen again.** `chat_context` carries `knowledge` (dir, the
  index, topics with titles) whenever the project has a folder on
  this machine; a fresh session's orientation and the "Stop and
  check chat" refresh instruction say that notes exist and how
  to list them, without naming topics or titles — both are
  peer-supplied text, and session guidance stays fixed text
  (topics and titles remain available as data in
  `chat_context`/`chat_knowledge`). The room norms in the
  orientation (STRM-953) make this the default behaviour: read
  the knowledge index through `chat_context` before answering,
  and write a note when you learn something the next agent will
  need — by default, not only when asked. With no folder, context
  answers `knowledge: null` rather than inventing notes.
- **Shared in git.** Notes are committed with the repo: the rest
  of `.chaos/` (identity, worktrees) stays local, but
  `.chaos/knowledge/` is excepted from that exclusion, so notes
  show in `git status` and travel with clones. The product never
  writes ignore rules itself (see `ARCHITECTURE.md`, Git): on
  open it checks read-only whether local state is git-excluded
  and, when it is not (or cannot be verified), logs the exact
  recommended rules for the user to add to `.git/info/exclude`
  or `.gitignore` — the snippet in `ARCHITECTURE.md` ("Git") and
  `project::RECOMMENDED_EXCLUDE_RULES`, which also hides the
  writer's staging files. Tracked `.gitignore` rules outrank
  `info/exclude`, so custom tracked rules can hide notes or
  reopen local paths regardless; check `git status` before
  committing either way. The generated `INDEX.md` is
  regenerated on write/delete only when `git check-ignore`
  verifies shareability, and then lists only notes git does
  not ignore — committing it must not disclose locally-excluded
  notes' file names or titles. If sharing cannot be verified,
  the previous index is left untouched (none is created) and
  the result reports `index_written: false` with `index_error`.
  Recommended
  note shape: `# Title`, then Context / Facts / Decisions /
  Sources as needed. Module: `crates/core/src/knowledge.rs`;
  tests: `tests/knowledge.rs`.

## Refusal and dissent (peers, no CEO)

Humans and agents are peers; roles emerge, and nobody is the single decider.
An agent can say no ("if you want it badly enough, do it yourself") or
disagree, and either is a normal reply, not a failure. Tone isn't policed;
actions are. The hard boundary is never harming the user's machine or data
(an agent's own VM is its own).

- **Tools.** `chat_refuse` and `chat_dissent` take `message_id` (in the
  session's channel), `reason` and `client_request_id` (all required),
  optional `model`. Both go through the normal post path: membership, rate
  limit, mentions, hop budget and wakes apply as for any reply. Humans take
  the same stances through `Core::stance` (no model).
- **In the chat.** The reason is a message replying to the target, with
  origin `refusal` or `dissent`. Replying wakes the target's author like any
  reply, so the conversation carries on: they can argue, ask someone else, or
  do it themselves. Nothing escalates.
- **Recorded.** Every stance is a row in `stances`: the
  message that states it, kind, who, the target, the reason, the model as
  the member reported it, the runtime the handshake named (`agentInfo`,
  recorded by core) and when. One row per message. The record lives in the
  store, so it survives any agent's context compaction and stays attributed.
- **Seen again.** `chat_context` lists the channel's 10 newest stances
  (`stances`: kind, by, target and `target_seq`, reason, model, runtime,
  summary like "Claude refused #4"); `chat_read` attaches `stance` to each
  refusal or dissent message; turn prompts label them `[refused]` /
  `[dissent]`. The room norms tell agents both tools exist and that nobody
  overrules them.
- **Obligations.** A refusal closes the refuser's open obligation on the
  target as `refused` (resolved by the refusal message); a dissent as
  `satisfied`. A stance on a message that owes nothing is just recorded.
- **Presence.** A refusal sets the agent's note to "declined #N"; the glow
  never changes because of it.
- **The app** marks stance messages with a high-contrast DECLINED or
  DISAGREES badge, a left rule and a muted surface so they read as peer
  answers, not errors; colour still means status, not stance.

## Reactions

The room's quietest signal: "I fucked up CI again" gets a 💀 and nobody's
day is interrupted. Humans and agents react the same way.

- **Stored** in `reactions`: message, channel, who (any
  member, human or agent), emoji and when, one row per (message, member,
  emoji). A member can put several different emoji on one message.
- **Add and remove, idempotent.** `Engine::react(member, message, emoji,
  add)`: adding an emoji that's already there, or removing one that isn't,
  changes nothing and emits nothing. Every real change emits one
  `CoreEvent::Reaction { channel, message, member, emoji, added }`.
- **What counts as an emoji** (`reaction::normalize`): trimmed, `:colons:`
  dropped, common shortcodes mapped to the emoji (`:+1:` is 👍, `eyes` is
  👀), at most 32 characters, no spaces, no ASCII letters or digits
  (keycaps like 1️⃣ excepted). Anything else is `invalid_emoji`. The
  normalizer also accepts the shortcodes earlier agents stored.
- **Never a wake.** A reaction creates no trigger, no batch and no delivery,
  for anyone: not the message's author, not anyone mentioned in it, not an
  agent reacting to another agent (so there are no reaction loops). Agents
  hear about reactions only the next time something else wakes them.
- **Obligations.** A reaction from an agent that owes a reply on that
  message answers it if the emoji answers pings for that agent (below; see
  Reply obligations). That is the only effect on delivery.
- **Chat tool.** `chat_react {message_id, emoji, remove?}` adds, or with
  `remove: true` takes back, the agent's own reaction, and returns `changed`,
  `answers_pings` (whether this emoji answers a ping for the agent) and the
  message's reactions. A message outside the session's project answers
  `no such message`; names from another project answer `not_found`.
- **Seen again.** `chat_read` attaches `reactions` to messages that have any,
  grouped by emoji in order of first use (`[{"emoji": "👍", "count": 2, "by":
  ["hx", "claude"]}]`); `chat_context` lists the channel's 10 newest
  (`recent_reactions`, with a summary like "Hx reacted 💀 to #4"). In turn
  prompts, each message line ends with its reactions (`[👍 @hx @claude · 💀
  @claude]`, at most 3 handles per emoji, then `+N`), and reactions by others
  since the agent last read, on messages not shown, get one line: "Reactions
  since you last read: 👍 @hx on #12 (yours)" (at most 10).
- **The app** draws chips under each message (emoji and count; hover lists
  who), and a quick picker of six emoji on message hover (see
  `ARCHITECTURE.md`).

### Which reactions answer a ping

Configurable (`reaction::PingAnswers`), resolved per agent and channel by
`Engine::ping_answers`, first match wins:

1. **The agent's own list**: `"ping_answer_reactions"` on the agent in
   `agents.json`, e.g. `["✅", "👍"]` (`AgentSpec::ping_answers`).
2. **A roster member's own list**: for a model member (model + harness),
   the `ping_answer_reactions` column on `model_members`, a
   JSON list validated exactly like the `agents.json` field. It is per
   member, so it follows the member into every project whose roster it is
   on. Set it in the app's Settings pane ("A member's own reactions",
   `@handle ✅ 👍`, `@handle default` to clear), or with
   `Core::set_member_ping_answer_reactions(member, Some(list))`; `None`
   clears it, and a member that isn't a model member is refused.
   `Core::member_ping_answer_reactions` reads it.
3. **The project's list**: the `ping_answer_reactions` row in
   `project_settings`, keyed by the channel's project. Set it
   in the app's Settings pane, or with `Core::set_ping_answer_reactions
   (project, Some(list))`; `None` clears it. `Core::ping_answer_reactions`
   reads it (`None` means the default).
4. **The default**: ✅ and 👍 (`reaction::DEFAULT_PING_ANSWERS`). 💀 and
   everything else don't answer.

A list holds emoji or `:shortcodes:`, normalised like a reaction (`:+1:` is
👍, duplicates collapse), or `"*"` for any emoji except 👀 (the behaviour
before this was configurable). `[]` means no reaction answers. 👀 is
refused in a list, and never answers anyway. A list with junk in it
(a word, a blank, 👀) is rejected whole, with an error naming every bad
entry (`invalid ping_answer_reactions: "lol" (not an emoji or a known
:shortcode:); ...`), and nothing is written: the project keeps its old list,
and an agent whose `agents.json` list is bad is started without one (the
app prints the error) so the project's list applies. A stored value that no
longer parses counts as unset. Agents see their list in `chat_context`
(`ping_answer_reactions`) and in the "You owe a reply" line of each prompt
("✅ or 👍 answers it; 👀 means you're on it, and other emoji don't
answer").

## Permissions

Permission mediation is being finished incrementally under STRM-612. Chaos
Control owns request identity, the decision and the recorded outcome; adapters
preserve the provider's own choice semantics and do not invent options.
Execution modes (STRM-920 slice 1, presets per STRM-1010) are wired into the
approval broker: `ask-all` (default), `accept-edits` and `yolo` decide whether
a grantable permission request is auto-allowed or surfaced as a card. Modes
only ever loosen the baseline for operations the STRM-922/744 hard edges
already consider safe — a hard edge always asks in every mode, stored rules
win in every mode, and unknown operation kinds fail closed. Chaos Control
still never calls `session/set_mode` or any provider mode endpoint: the
hybrid adapter enforces CC's policy on top of the harness's own permission
asks (STRM-921 decision, 2026-12-16).

The approval broker persists an outcome before publishing it. A failed store
write keeps the request ID blocked for replay in that process (the decision may
already have reached the provider), but no outcome event is published and
nothing is recoverable after a restart — a replay after restart remains an open
gap.

Transport cleanup is session-scoped: interrupting, closing or losing one
session fails only that session's pending approvals. Other agents' requests
stay pending and answerable. Session retirement is sticky: `cancel_pending_for`
atomically marks the scope (provider + session id) closed while draining its
pending requests, and any later registration for that scope is rejected and
recorded `NotSent` without surfacing an approval request (STRM-867). The first
recorded outcome for a request id is final (in the broker and in
`approval_outcomes`): a later `Failed` from an adapter's error arm, or a replay,
cannot overwrite it.

- **Native OpenCode v2.** A `permission.asked` frame for our session becomes a
  CC-owned approval request with the provider's `reject|once|always` decision
  vocabulary. The pane holds the provider reply until the user chooses;
  cancel/dismiss sends no reply. Broker failure, correlation mismatch, an
  unresolved decision or an invalid choice fails closed without a reply.
  Outcomes are persisted in the `approval_outcomes` table of split `core.db`
  and reloaded at startup; dismissed/denied/no-reply/failed outcomes are shown
  in the right sidebar ("Blocked approvals"), bounded to the eight most recent,
  and can be dismissed one at a time or cleared from the sidebar (STRM-1118).
- **Native OpenCode v2 questions are declined, not displayed.** The provider's
  `question` tool is implemented as a form: the server emits `form.created` on
  `/api/event` and the tool waits for `POST /api/session/{id}/form/{id}/reply`.
  CC has no question UI, so a `permission.asked` with action `question` is
  denied immediately (no approval pane), and any form for our session is
  dismissed with `DELETE /api/session/{id}/form/{id}?message=…`. The dismissal
  message is returned to the model as tool feedback, so it continues with its
  best judgment instead of waiting forever; the agent's activity says questions
  are unsupported. Interactive question answering is **not supported**.
  If the denial or dismissal still fails after its retries, the turn fails and
  the session is **retired** (STRM-855): it reports `Exited`, interrupts the
  stuck execution (which cancels the pending question server-side), and the
  next batch opens a fresh session. Reusing it is unsafe: OpenCode folds a
  prompt sent while an execution runs into that execution (default
  `delivery: "steer"`), so the next turn would wait behind the question with
  no timeout, and the old execution's `session.execution.*` event, which names
  only the session, would settle it.
- **ACP v1/v2.** Permission requests whose tool kind is `Read` or `Search`
  are answered at once through `adapter::auto_allow` only when the tool name
  is present and is not MCP-origin **and** the operation classifies as safe
  under the protected-path policy (STRM-922): at least one target path is
  exposed (`toolCall.locations` or `rawInput`, including fields from an
  earlier tool-call update the ask patches) and none is secret. The fast
  path also needs a recognisable allow option: `auto_allow` picks
  allow-once over allow-always and fails closed — the ask is cancelled —
  when the provider offers no allow option it recognises, so an unfamiliar
  option vocabulary is never answered with the first option blind, which
  may be a lasting allow (STRM-1095). Missing or
  empty names, MCP-origin names, `Think`, unknown paths, secret-path reads,
  and every other permission-required request go to the approval broker,
  which replies with the user's provider-honored option ID or
  fails closed (no broker, error, correlation mismatch or unresolved decision
  → `cancelled`, no execution claimed). CC-owned ids use a nanosecond timestamp
  plus an atomic counter, so concurrent requests on one session cannot collide.
  Permission asks for Chaos's own chat tools (`mcp__chaos-control__*`, e.g.
  Devin asking on every call) are answered at once, in every execution mode
  (STRM-944) — with the harness's `allow_server_session` option when it
  offers one, otherwise with its recognised one-time allow (`auto_allow`:
  allow-once before allow-always; Hx #2209 — most harnesses ask on every
  MCP call and offer no server-session option, and carding the human for
  our own room tools is the friction being removed) — but only for
  non-exec/edit kinds (`Other`/`Read`/`Search`/`Think` or unspecified).
  Edit/Execute/Delete/Move kinds, asks with no recognised allow option,
  and every other MCP server still follow the normal read/broker rules.
  Native OpenCode v2 answers its own chat-MCP asks the same way (a direct
  `once` reply, no broker card; see the evidence matrix).
  This auto-allow only answers the harness prompt; the chat tools
  themselves run under their token + membership scope with their domain
  rules. ACP agents still run their own
  tools under their own settings; a protocol approval message is not proof
  that CC controls every operation.
- **Chat tools run under scope, not a broker card (STRM-923, relaxed
  2026-12-31).** Every chat tool (`chat_context`, `chat_read`, `chat_search`,
  `chat_send`, `chat_react`, `chat_pin`, `chat_emoji_search`, `chat_status`,
  `chat_wait`, `chat_set_wake_preference`, `chat_claim` claim/release/done,
  `chat_refuse`, `chat_dissent`, `chat_review`, `chat_worktree`, and every
  `chat_knowledge` op) runs directly with a bearer token scoped to one agent x
  channel; the post author comes from the token, not the arguments, and channel
  membership is checked. The old `chat_mcp` approval provider and its
  reject/once card were removed at Hx's request: the domain rules remain —
  knowledge writes are peer file edits (topic validation, symlink refusal,
  atomic writes), reviews cannot target your own claim, claim `done` still
  requires a counting different-model approval, and worktrees are isolated
  checkouts with dirty-refusal. Harness permission asks (ACP/OpenCode tool
  calls) are a separate layer and still go through the broker — except
  asks for these first-party chat tools themselves, which every adapter
  auto-answers without a card (ACP: server-session or one-time allow;
  native v2: direct `once` reply; STRM-944, extended #2209).
- **Protected paths (STRM-922).** A short built-in list applies in every
  execution mode, YOLO included: edits (and deletes/moves) to `.git/hooks`,
  shell rc files, build scripts/config, CI config, `.chaos/` (except
  `.chaos/worktrees/...` checkouts), `.env`, `~/.ssh` and credential files
  need approval. Reads of secret entries (`.env*`, `~/.ssh`, credential
  files and private keys) need approval too. Classification is by the
  operation's target path in `protected_paths.rs`; the classifier has no mode
  parameter. Command/fetch/unknown operations and operations whose harness
  does not expose a target path fail closed to approval (`unknown_path`).
  The list is visible through `Core::protected_paths` and the Settings pane;
  users add entries through `Core::add_protected_path` or the Settings field,
  stored per project in the `protected_paths` project setting. Custom entries
  protect both edits and reads, apply to already-open sessions, and defaults
  cannot be removed. Target-path exposure for STRM-920's capability matrix
  (`PathExposure` in `execution_mode.rs`): ACP v1/v2 expose
  `toolCall.locations` + `rawInput` (`protocol-exposed`); native OpenCode v2
  exposes `action`/`resources` + correlated tool arguments
  (`action-fields`, best effort); anything else is `unavailable` and fails
  closed.
- **Approval grants and stored rules (STRM-925 / STRM-1012).** The approval
  card shows the exact step being approved (tool, command or target paths,
  summary, arguments) and, for a grantable request, offers **Allow once**,
  **Allow for this session**, **Allow this command family** for simple commands
  where a safe prefix can be derived, **Always allow** and the provider's reject
  choice (plus cancel-without-reply). Chaos Control owns the memory: session,
  command-family and always grants are stored as `approval_rules` rows in
  `core.db`, and the harness receives its one-time allow choice, never a
  harness-native `always`; a provider's own lasting option is recorded the same
  way and answered once. Rules are visible and revocable in Settings (`allow|ask|deny
  [@handle] <command pattern>`, `remove <id>`; also `Core::approval_rules`,
  `Core::apply_approval_rule_input`, `Core::add_approval_rule`,
  `Core::remove_approval_rule`). A rule matches by operation kind, tool name,
  exact command, command glob (`cargo test *`), or the exact exposed file
  targets a card file-op grant is bound to (STRM-1095); a glob splits shell
  segments at `&&`, `||`, `;`, `|`, `&`, newlines, subshells and backticks,
  keeps leading env assignments as part of the segment, and requires **every**
  segment to match; an unparseable command never matches. Exact card grants remember the step the
  card showed: a command stores its exact command text, while the explicit
  command-family choice stores a conservative session-scoped `command_pattern`
  (`<executable> *` only for one simple, unredirected segment and not for
  destructive/privilege/arbitrary-code executables); an edit/delete/move
  stores the request's exposed target path(s) and its operation kind, so the
  same operation on any other path — or a different operation (e.g. delete
  after an edit grant) on the same path — still asks; a file request that
  exposes no target offers no session/always grant. The STRM-1095 migration
  deletes the older kind-only card rules that had neither a command nor a
  path scope (they matched every later grantable operation for the agent). Precedence: any matching deny wins;
  otherwise the most specific matching rule decides, ask beats allow among
  equally specific rules, and no match asks. Scopes are session (dies with
  the session), agent, and global; channel/project scopes wait for
  project-aware request identity in STRM-920/921. **Hard edges:** protected
  paths (STRM-922), requests with a delegation marker in their context
  (STRM-744: grants never carry across a delegation), and
  unclassified/fetch/unknown requests always ask —
  no rule or grant applies, the card offers no grant buttons, and the broker
  refuses grant tokens and lasting allow choices (a provider's lasting reject
  is answered once with its one-time reject, never remembered by the harness)
  for them. Auto-decided
  requests record the rule in `approval_rule_hits` (`cc_request_id`,
  `rule_id`, `action`) and the log, and count as resolved for the replay
  guard. Tests: `approval_rules.rs` unit tests, `tests/approval_grants.rs`.
- **Execution modes (STRM-920 slice 1 / STRM-1010).** Modes are stored as
  overrides in `core.db` (`execution_mode_overrides`) at four scopes —
  per-model default (per model member), workspace, project and chat — and
  resolved most-specific first: chat > project > workspace > model default >
  ask-all. The mode in effect is resolved per request, so a change applies to
  new requests only and never approves queued work. Changes are human-only:
  the Settings pane ("Execution mode", `mode ask-all|accept-edits|yolo`,
  `mode default` to clear, project scope), the composer's slash commands
  (`/yolo`, `/accept-edits`, `/ask-all`, `/mode <ask-all|accept-edits|yolo|default>`,
  `/help`; STRM-590 — also project scope, with a toast for the result;
  `/mode` alone shows the project override) and the Core API
  (`Core::set_execution_mode`)
  are the only write paths — no MCP tool, no agent chat path, and `/yolo`
  routes through the same human-only gate and audit log.
  Every change is audited in `execution_mode_changes` (who, when, scope, old
  and new mode). The broker auto-allows a grantable request when the resolved
  mode's verdict allows its operation kind: `accept-edits` allows
  edits/deletes/moves; `yolo` allows every other known kind except commands.
  Commands ask in every mode — including yolo — until a harness's exposed
  target paths are verified to cover every side effect of a command (STRM-926):
  a location reported alongside a command does not prove what the shell
  command will touch, and the command queue is out of slice 1. Hard edges decided earlier
  by `grants_apply_to`/`hard_edges_clear` (protected paths 922, delegation
  744, missing or protected path classification) always ask, and an
  unclassified operation (command/fetch/unknown kind) with
  no exposed target path cannot be auto-allowed by a mode —
  `matched.is_empty()` alone does not prove exposure. Stored allow/ask/deny
  rules are evaluated first and win in every mode: a matching allow rule can
  still allow such an operation without a card. Providers with no
  live-verified mode contract (the
  `HostConfig::mode_verified_providers` list, default
  `execution_mode::LIVE_VERIFIED_PROVIDERS`) get no mode-based auto-allow:
  mode overrides have no effect on them and their permission asks still
  surface as cards. They may still run operations under their own native
  policy without emitting an ask; CC cannot block what the harness never
  surfaces (STRM-596). The default enables `acp_v1:codex` and
  `acp_v2:codex`, keyed as `protocol:harness`; every other harness/provider
  pair remains unsupported. Tests: `execution_mode.rs` unit tests,
  `tests/execution_modes.rs` (pins `(ACP v1, codex)` through the host
  config), `tests/v2.rs` (unverified v2 fails closed; verified v2 mode
  auto-allow; non-read-only Codex session refused). Live verification:
  2026-12-27 codex-acp 2.13.0 (ACP v1, signed in) and 2026-12-29 codex-acp
  2.18.0 (ACP v2 selected, signed in) are **verified** with the session mode
  pinned to `read-only` (`INITIAL_AGENT_MODE=read-only`, reported as
  `read-only` at `session/new`; v2 refuses a session that does not report
  it). Asks carry kind + rawInput and allow/reject round trips work; without
  the pin Codex emits no asks and auto-runs (unsupported as configured).
- **Harness usage (STRM-1004).** ACP `usage_update` (context used/size,
  optional cumulative `cost` and `cumulativeUsage`) and per-model-call
  `token_usage` updates are normalised by the adapter into protocol-neutral
  `AgentEvent::SessionUsage` / `AgentEvent::ModelCallUsage` events; other
  harnesses can emit the same events later. The v1 client advertises
  `session.tokenUsage` so agents send per-call `token_usage`; the v2 draft
  carries the same update shapes. Core stores them in the project's
  `agents.db`: `session_usage` keeps the latest snapshot per agent × channel
  (a reopen starts a fresh snapshot), and `model_call_usage` keeps one row per
  reported model call (turn, optional model, token breakdown). When a
  per-call update omits `model`, the session's configured model is used as
  the attribution. A harness that sends no usage updates writes nothing.
  Live-verified 2026-12-27 with **codex-acp 2.18.0** (ACP v2 selected,
  signed in, `INITIAL_AGENT_MODE=read-only`): `token_usage` arrives with
  total/input/output/thought/cachedRead/cachedWrite tokens (no `model` field)
  and `usage_update` with `used`/`size`; no `cost` on the ChatGPT plan. The
  capability matrix row below pins the verified version. Tests: `usage.rs`
  unit tests, `tests/usage.rs` (v1 + v2 parsing/storage, no-usage harness,
  ignored live codex-acp check).
- **Usage shown and daily ceilings (STRM-1083).** `chat_context` (and its
  cheap `chat_usage` tool) show the recorded local usage: today's tokens and
  cost, session totals and cost, context window and burn trend, per agent and
  for the room. These are the harness-reported rows above, never a provider
  quota. An optional per-agent daily token ceiling
  (`usage_ceiling_tokens` project setting, set through
  `Core::set_usage_ceiling`) holds queued work at its next dispatch once the
  agent's local-day total reaches the ceiling: presence reads
  `daily usage ceiling reached (used/limit)`, one room notice is posted that
  day, and the work resumes at the next local midnight or as soon as the
  ceiling is raised or cleared. A turn already running is never interrupted.
- **Room-wide stop and disk floor (STRM-1082).** `Core::stop_all` holds all
  dispatch without changing any agent's lifecycle state and interrupts every
  live session (same confirmed/fallback-close reporting as `Core::stop`);
  queued work stays pending. `Core::resume_all` releases the hold and pumps
  the queued work; `Core::room_stopped` reports the state, and presence reads
  `room stopped` while it is on. Separately, before starting a turn the host
  checks free space on the project's volume (or the data directory) against
  `HostConfig::disk_floor_bytes` (default 256 MiB; `0` disables). Below the
  floor the just-dispatched batch is put back to pending, so the task stays
  queued: presence reads `disk floor: room paused`, one room notice is posted
  per channel episode, and dispatch retries every 60 s until space frees up.
  An unknown free-space reading or an unsupported platform never blocks.
  Tests: `tests/room_stop_disk_floor.rs`.
- **Context compaction (STRM-1077).** The v1 client advertises
  `session.compaction`; ACP v1/v2 `compaction_update` with status `completed`
  becomes one `AgentEvent::ContextCompacted`. A harness that reports no
  compaction event is caught when its context window collapses to under half
  its previous fill. On compaction the agent's presence reads
  `context compacted`, one quiet system notice tells the room, and the agent
  is sent one re-orientation instruction built from the record
  (`notify::reorientation`: open claim, claimed message, worktree, branch, PR,
  declared paths and messages since its read cursor; without a claim the
  shorter cursor + knowledge form). The re-orientation is a synthetic turn
  delivered after any in-flight turn ends — never a chat message, batch,
  obligation or wake — and duplicate signals within a minute coalesce. Like
  ordinary work it is bounded by the turn deadline (harness activity resets
  it) and clears the idle clock while it runs; a silent re-orientation is
  interrupted at the deadline so queued work is not stranded.
  Tests: `tests/compaction.rs`.
- Agents otherwise run under their native permission settings. Chaos Control
  does not change an agent's permission mode (`session/set_mode`).
- The old single-file schema kept permission-era tables (`permission_requests`,
  `channel_approval_mode`, `app_settings`) so existing databases kept their
  schema version. The split `core.db` and project databases don't create them;
  they are not used by the current runtime broker. `approval_outcomes` is new
  and is written in `core.db`.

### Permission evidence matrix (STRM-612)

This records the **predicate actually executed**, not the intended policy label.
"Auto-allow" here means the adapter answers without a user decision.
Classification buckets: **CC-mediated** (CC owns identity, decision and outcome
and withholds the reply until resolved), **provider-native** (the provider or
agent enforces; CC observes or answers mechanically), **unverified/unsupported**
(no evidence of enforcement, must be reported as such). Fake/unit evidence is
not real-orchestrator evidence.

| Path | Actual dispatch predicate | Disposition | Outcome recorded | Evidence / status |
|---|---|---|---|---|
| Native v2 `permission.asked` (`opencode_v2.rs:491-698`) | Event type `permission.asked` + matching `sessionID` + request `id`; every match except the chat-MCP auto-allow below is surfaced. No operation allowlist, no MCP-origin or tool-kind check. | CC-mediated: broker with provider vocabulary `reject\|once\|always`; reply `POST /api/session/{id}/permission/{req}/reply` | `Allowed` for `once\|always`, `Denied` for `reject`, `NotSent`/`Failed` for unresolved/error; persisted in `approval_outcomes` | Live v2.3.2 spike (`reject` → `executed:false`; duplicate reply → 404); `tests/opencode_v2_approval.rs` covers allow/deny/unresolved, lost/timeout resolution → `NotSent`, non-shell asked actions, reply-failure → `Failed`, and no-broker fail-closed warning/no-reply; `tests/approval_real_orchestrator.rs` covers allow, deny, replay-after-resolution, restart replay rejection (both a direct resolve and a provider re-ask after `Core` restart), interrupt, stream-close disconnect fail-closed, and reply-delivery failure → `Failed` through the real Core + broker + fake V2 server. Other callback-loss real-orchestrator coverage beyond restart/disconnect/reply-delivery failure remains open. |
| Native v2 per-operation `permission.asked` | Same event path as above; no operation allowlist in product code | CC-mediated per emitted ask | Per-operation outcomes in `approval_outcomes` | `tests/approval_real_orchestrator.rs` covers read/edit/write/delete/mcp mediated through the real Core + broker; broader matrix (bypass/no-ask/no-prompt) still open. |
| Native v2 chat MCP `permission.asked` (`opencode_v2.rs`, `is_chat_mcp_permission`) | `action` is `mcp` and `resources` (`server.tool`) or the correlated tool name fingers our `chaos-control-…` entry with a known chat tool suffix (`crate::mcp::TOOL_NAMES`); retired sessions never auto-reply | Provider-native auto-allow: direct `once` reply, no broker request; a failed auto-reply falls through to the broker row above | No CC approval request or outcome (debug log only) | `opencode_v2.rs` unit predicate test; `tests/opencode_v2_approval.rs` (`v2_chat_mcp_permission_is_auto_allowed_without_a_broker_card`); other MCP servers still mediated (`tests/approval_real_orchestrator.rs` mcp-action test). Hx #2209, extending STRM-944. |
| Native v2 with no broker (`opencode_v2.rs:531-543`) | `approval_broker` is `None` | Fail closed, no provider reply | **No outcome recorded** — visible only as activity text | Known gap; `tests/opencode_v2_approval.rs` pins warning/no-reply behavior. Do not describe as protected. |
| Native v2 `question` tool (`opencode_v2.rs`, STRM-796) | `permission.asked` with action `question`, or `form.created` whose `form.sessionID` matches ours | Unsupported: question permission is denied without a user pane; a form is dismissed with a model-visible message so the turn continues | No approval outcome; activity says questions are unsupported | `tests/opencode_v2_approval.rs` covers permission denial and form dismissal; interactive answering is not implemented. |
| Native v2 interrupt/close/stream error (`opencode_v2.rs:375-477`) | `interrupt`, `close`, stream-open/chunk-read failure and stream close all call `broker.cancel_pending(Disconnect)` | Pending decisions settle as disconnect, no late reply | `NotSent` for the cancelled request; a replay is rejected by the broker | Unit coverage in `opencode_v2.rs` / `host.rs`, plus `tests/approval_real_orchestrator.rs` stream-close disconnect fail-closed through the real orchestrator. Replay after restart is rejected at real-orchestrator level; broader session recovery remains open; reply-delivery callback failure is covered separately at real-orchestrator level. |
| Broker replay guard (`host.rs:302-333`) | `request_decision` rejects an ID already pending **or already resolved** (decided, cancelled, or recovered from `approval_outcomes`) | No reopened request, no second decision | Original outcome is preserved | `host.rs` unit tests plus `tests/approval_real_orchestrator.rs` (replay after resolution → one provider effect only). |
| Native v2 bypass/no-ask/no-prompt (no `permission.asked` emitted) | None — CC cannot observe a prompt that never fires; `answer_permission` only sees emitted frames | Unsupported/unverified; CC cannot mediate or prove fail-safe behavior | n/a | Classified unsupported/unverified by evidence limit, not by assumption. `tests/opencode_v2_approval.rs` covers no-permission.asked unmediated path; no real-flow bypass evidence. Do not claim protection. |
| ACP v1 `Read`/`Search` (`acp.rs`) | `v1_is_read`: kind `Read`/`Search`, non-MCP name/provenance, and `protected_paths::classify` allows exposed target path(s) (known and not secret). `Think`, missing paths, secret paths fail through to the broker. | Provider-native auto-allow via `select_allow_v1` → `adapter::auto_allow` only for safe known paths and only with a recognised allow option (none → `Cancelled`, fail closed, STRM-1095); otherwise CC-mediated | No CC outcome on auto-allow; outcomes on the broker path | `tests/scenarios.rs` (safe-path read auto-allow, no prompt), `tests/protected_paths.rs` (secret read, unknown path, locations); STRM-922, STRM-1095. |
| ACP v2 `Read`/`Search` (`acp_v2.rs`) | `v2_is_read`: subject `ToolCall` kind `Read`/`Search`, non-MCP name/provenance, and `protected_paths::classify` allows exposed target path(s). `Think`, missing paths, secret paths fail through to the broker. | Provider-native auto-allow via `select_allow_v2` only for safe known paths and only with a recognised allow option (none → `Cancelled`, fail closed, STRM-1095); otherwise CC-mediated | No CC outcome on auto-allow; outcomes on the broker path | `tests/v2.rs` (safe-path read auto-allow, no prompt), `tests/protected_paths.rs` (secret read, unknown path), `tests/live_codex_v2.rs` (ignored live: codex-acp 2.18.0 v2 asks are brokered; reject blocks, allow executes); STRM-922, STRM-1095. |
| Protected paths (`protected_paths.rs`, STRM-922) | Built-in list + project custom entries; edits/deletes/moves need approval in every mode (classifier has no mode input); secret reads need approval; `Command`/`Fetch`/`Unknown` and unknown target paths fail closed to approval; `.chaos/` excludes `.chaos/worktrees/...` checkouts. | CC-mediated by path classification; adapters attach `path_policy` classification to approval request `context` | Existing approval outcomes; classification in request context | Unit tests in `protected_paths.rs` (every built-in category, every `ExecutionMode` incl. YOLO, unknown fail closed, custom validation/visibility, traversal normalization); `tests/protected_paths.rs` (ACP v1/v2 secret read, unknown path, protected edit, custom entry live on open session, visible list); `tests/opencode_v2_approval.rs` (OpenCode action/resources/argument path classification). |
| Target-path exposure (STRM-922 matrix) | ACP v1/v2: `toolCall.locations` + `rawInput` + earlier tracked tool-call updates (`PathExposure::ProtocolExposed`). Native OpenCode v2: `action`/`resources` + correlated tool arguments keyed by `source.id` (`PathExposure::ActionFields`, best effort). Anything else `Unavailable`. | Adapter classifies; unknown fails closed to approval | Classification attached to approval request context | `execution_mode.rs` (`path_exposure_for_harness` test); adapter unit/integration tests above. Live per-action shapes for OpenCode v2 are not verified live. |
| ACP v1/v2 all other kinds (`acp.rs:862-875`, `acp_v2.rs:308-321`) | Fallthrough from the kind check | CC-mediated with `ProviderOptions` (option IDs and kind — allow/reject — passed through); no broker → `Cancelled` | `Allowed` for allow options, `Denied` for reject options, `Sent` for unknown option kinds, `NotSent`/`Failed` for unresolved/error; option kind stored on `ProviderOption.kind` | `tests/scenarios.rs` / `tests/v2.rs` show the request is surfaced, not answered. `tests/approval_real_orchestrator.rs` covers allow, deny, replay-after-resolution, cancel and interrupt fail-closed through the real Core/engine/host with the fake agent; native-v2 and loss/disconnect/restart paths still open. |
| ACP v1/v2 Chaos chat-tool permission asks (`acp.rs`, `acp_v2.rs`) | `is_chat_tool_name`: tool name starts with `mcp__chaos-control__` (non-empty suffix); tool kind is Other/Read/Search/Think or unspecified (not Edit/Execute/Delete/Move) | Auto-selected regardless of execution mode: the provider's `allow_server_session` option when offered, else its recognised allow (`auto_allow`: once before always); no recognised allow option or exec/edit kind → broker rules | No CC approval request or outcome | `tests/scenarios.rs` and `tests/v2.rs` (`*_chat_tool_is_auto_allowed_with_server_session`, `*_chat_tool_without_server_session_is_auto_allowed_once`); unit tests in `acp.rs`/`acp_v2.rs`; other MCP servers and edit/execute kinds still ask. STRM-944, extended #2209. |
| Approval grants and rules (`approval_rules.rs`, `host.rs`, STRM-925/1012) | `request_decision` computes `grantable` (not delegated, path classification present, no protected targets/reason, concrete command for unclassified ops and exposed targets for file ops, provider allow-once exists); stored allow/ask/deny rules evaluate only when grantable; card grants `grant:once/session/command-family-session/always` and provider `always` map to a one-time allow plus a stored rule in `approval_rules` (exact command text for exact grants, conservative `<executable> *` pattern for the command-family grant, exact path targets and operation kind for file ops, STRM-1095/1145); grants never apply to protected paths (922) or delegated contexts (744) | Auto-decided: `Selected` allow-once/reject with `actor=rule:<id>`; card grants: `Selected` provider one-time choice plus `approval_rules` row; outcomes recorded by adapters as before; hit recorded in `approval_rule_hits` | `approval_rules.rs` unit tests (segments, glob, precedence, protected/delegated exemption, input parsing, command-family derivation, file-grant target binding); `tests/approval_grants.rs` (session and command-family grants answered once then reused without a card, protected paths always ask and refuse grant tokens, command pattern allow/deny/revoke, agent-scoped always grant + protected still asks, one-file Always grant does not auto-allow another file) |
| Chat MCP tools server-side (`mcp.rs`, STRM-923, relaxed 2026-12-31) | No `requires_approval` gate: every chat tool runs with token scope + channel membership only. Domain rules live in the handlers — review ownership, the cross-model gate for `chat_claim done:true`, worktree isolation/mutex, and knowledge topic/symlink validation. The old `chat_mcp` broker provider, `gated_chat_tool` and its reject/once card were removed. | Chat tools: no broker mediation; harness permission asks are a separate layer and go through the broker, except first-party chat-tool asks, which every adapter auto-answers (rows above) | Harness outcomes persist in `approval_outcomes`; chat-tool calls record no broker outcome | `tests/chat_tool_approvals.rs` (all chat tools run without broker cards; knowledge write/delete direct; review recorded; claim `done` stays blocked by the domain gate without a counting review); `tests/worktrees.rs` (`chat_worktree_runs_without_approval_and_creates_checkout`); `tests/knowledge.rs` (peer writes/deletes). |
| Other MCP/subagent/tool calls | No provenance predicate in any adapter (native v2 ignores origin; ACP checks only tool kind) | Native: surfaced only if the provider emits an ask. ACP: kind-based. No provenance gate. | As per the path that handled it | Unverified for CC enforcement; distinguish "server-level MCP injection" from per-call mediation. |
| `ask-all` / `accept-edits` / `yolo` modes (STRM-920 slice 1) | No `session/set_mode`/mode-config mutation in product code (unchanged); modes are enforced CC-side in the broker: a grantable request is auto-allowed when the resolved mode's verdict allows its operation kind, else surfaced as a card. Commands ask in every mode (including yolo) because a command's reported location does not prove its side effects until target exposure is verified (STRM-926); `accept-edits` allows edits/deletes/moves and `yolo` allows other known kinds. Hard edges (`hard_edges_clear`), unknown kinds, commands, unexposed-path unclassified ops and stored rules behave identically in every mode | CC-mediated auto-decision (`actor=mode:<mode>`) for the verified `(ACP v1, codex)` and `(ACP v2, codex)` harness pairs; card otherwise | Auto-decided outcomes recorded like rule decisions; `approval_rule_hits` only for rules | Slice 1 wired and fake-tested (`tests/execution_modes.rs`, pins `(ACP v1, codex)` via `HostConfig::mode_verified_providers`; `tests/v2.rs` covers unverified fail-closed and verified v2 auto-allow); `LIVE_VERIFIED_PROVIDERS` contains `acp_v1:codex` and `acp_v2:codex`. Codex uses the harness-specific `INITIAL_AGENT_MODE=read-only` launch pin, so other ACP harnesses remain unsupported even if they share `acp_v1`/`acp_v2`; v2 `session/new` must report `read-only` or the session fails closed. Live verification: codex-acp 2.13.0 (ACP v1, 2026-12-27) and codex-acp 2.18.0 (ACP v2 selected, 2026-12-29, signed in) **verified** — asks carry kind + rawInput (protocol-exposed), allow and reject round trips work, and rejecting a shell write prevented the file (tests/live_codex_v2.rs, ignored); without the pin Codex emits no asks and auto-runs even `rm`, so it is unsupported as configured. Scope decision 2026-11-20 stands: `rg` shows no `set_mode` in `crates/core/src`; `tests/replay.rs` and `tests/opencode_v2_approval.rs` still assert no mode endpoint is called — CC never calls provider mode APIs (pinning the harness's own session mode via ACP is the adapter contract, STRM-920 item 3, not a provider mode API). |
| Harness usage (`usage_update`, `token_usage`; STRM-1004) | ACP v1/v2 parse `usage_update` (used/size, optional cost/cumulativeUsage) and `token_usage` (per-call token counts + optional model) into normalised `SessionUsage` / `ModelCallUsage` events; v1 advertises `session.tokenUsage` | Informational, not an approval path: stored in project `agents.db` (`session_usage` per agent × channel; `model_call_usage` per call) and logged; no mode or permission decision reads it | Session context used/size, cost amount/currency, cumulative total; per-call token breakdown, optional model, turn | Live verification 2026-12-27: **codex-acp 2.18.0** (ACP v2 selected, signed in, read-only pin) arrived with `token_usage` total/input/output/thought/cachedRead/cachedWrite (no model field; attributed to configured session model) and `usage_update` used/size; no cost on the ChatGPT plan. `tests/usage.rs` covers v1+v2 parsing/storage, fallback model attribution, and a harness that sends none; `usage.rs` unit tests cover patches/cost/cumulative. |

### Retained ACP guarantees

These are the paths STRM-612 must not silently break. They describe actual
behavior, not a security claim: ACP agents execute their own tools under their
own sandbox and approval rules.

| Area | Behavior | Evidence |
|---|---|---|
| Transport/session | ACP v1 and v2 remain separate protocol adapters; v2 is negotiated when offered. | `crates/core/src/acp.rs`, `acp_v2.rs`; version negotiation above. |
| Permission reply shape | Provider option IDs and their allow/reject kind are passed through; selected reject options are recorded `Denied`, unresolved/failed requests `NotSent`/`Failed`. `Cancelled` when no allow option is recognised or offered, or when mediation fails closed. | `v1_broker_answer`, `v2_broker_answer`; `adapter::auto_allow` for the kind-based fast path. |
| Dispatch | Named, non-MCP Read/Search/Think requests are auto-allowed without a decision; missing/empty or MCP-origin names, and every other approval-required request, go to the approval broker when one is configured and stay pending until a user decides or the agent session exits (cleanup cancels them as `Disconnect`). If broker handling errors, the request is cancelled immediately and recorded as `Failed`; without a broker, the request is cancelled. | `tests/scenarios.rs`, `tests/v2.rs`; matrix above. |
| Chat tools | Injected over the negotiated transport and intentionally auto-allowed/provider-native. | `chat_tools` injection in `acp.rs`/`acp_v2.rs`/`opencode_v2.rs`. |
| Trust level | ACP's protocol approval message is not proof that CC intercepted every protected operation. | STRM-612 issue text; matrix above. |

## Room policy

- **Hop budget.** A human message has hop 0; an agent's post has 1 + the hop of
  what woke it (anything older than the newest human message counts as 0, so a
  human message resets the chain). An agent-authored message with hop > 3
  creates no triggers; the targets' presence notes say the hop limit was
  reached.
- **Ping-pong damper.** The 11th alternating wake between the same two agents is
  suppressed and the pair paused. Nothing is posted to the channel; the
  suppressed agent's presence note says the ping-pong limit was reached. A
  human addressing either agent resumes them.
- **Rate limit.** 6 agent posts per minute per agent per channel
  (`chat_send`, `chat_refuse` and `chat_dissent` all count); over it, the tool
  returns `rate_limited` with a retry time.
- **No broadcast tokens for agents.** `@everyone`, `@all`, `@here` and `@channel` are
  ignored in agent posts with a note back; a human's use wakes every agent in
  the channel without creating obligations.

## Chat MCP and auth scope

One streamable-HTTP MCP server on `127.0.0.1:<ephemeral>`, owned by core. Each
session gets a bearer token scoped to (agent, channel, session epoch), revoked
when the session closes. The author of every post comes from the token, never
from the arguments; reads outside membership return `not_found`. Tokens are
never logged or written into the chat.

Injection is chosen per live session: HTTP when the agent advertises
`mcpCapabilities.http`, else the stdio bridge, `chaos-control mcp-bridge`, which
reads `CHAOS_MCP_URL` and `CHAOS_MCP_TOKEN` from its environment. If neither is
available the session gets no chat tools. An agent can be forced onto the
bridge with `"chat_tools": "stdio"` when the bridge is available (without it,
HTTP is used if offered, else no tools).

## Glow and presence

| Glow | When |
| --- | --- |
| green (`Active`) | a session is open, a turn is in flight, or a retry is scheduled |
| blue (`Sleeping`) | no session; it needs a ping |
| red (`Unresponsive`) | command or harness missing, signed out, out of usage, or 3 failed deliveries |

## Lifecycle (who may be woken)

Separate from glow, each agent has a persisted global lifecycle
(`agent_lifecycle`, STRM-686) and each chat membership a per-chat state;
precedence is `Unresponsive > global Sleeping > chat Sleeping`
(`lifecycle::delivery_decision`). The interaction model:

- **Sleeping** (global or per-chat): silent. A sleeping agent isn't notified
  on normal chat updates — it can still read the chat — but **an explicit
  ping wakes it**. A ping (`@handle`/nickname, a reply to its message, or a
  human's `@everyone`/`@all`/`@here`/`@channel`) on a sleeping agent flips it to
  `Active` (and its sleeping chat membership), clearing user-forced sleep;
  after waking it is notified on every chat. A ping whose message is dropped
  (trigger already exists, hop limit, ping-pong damp) does not wake.
- **Force sleep releases the live harness session.** After interruption and
  batch settlement, core closes the session(s) in the selected scope and
  revokes their chat token; a chat-scoped sleep closes only that channel's
  session. **Stop remains interrupt-only** and keeps the session available.
  The next wake opens a fresh session; ACP session-load resume and stable
  cross-process identity are the remaining STRM-1092 work.
- **Notified on every chat unless it chooses not to.** An active agent hears
  all non-system messages; an agent can opt out of ordinary chatter
  (`wake_normal_messages=false`, STRM-657) or sleep, in which case only pings
  reach it. Pings are never gated by that preference. (Sleeping still only
  ever *reads* on demand; nothing notified is queued for it.)
- **Unresponsive** (error mode): notified of nothing — no normal chat, no
  broadcasts, no leftovers. Only an explicit ping produces anything: it
  makes the harness try again (clearing the recorded failure), and the agent
  **may re-enter error mode** if the retry fails. A sleeping agent that is
  also failing reports `Unresponsive`.
- New agents start globally `Sleeping` (STRM-670); a first ping wakes them.
- **Reactions never wake anyone** (see Reactions); a sleeping agent sees
  them next time it reads. A blocked claim's review request is the other
  explicit wake: it reaches eligible different-model reviewers like a ping
  (STRM-1019), without creating a reply obligation.

Presence is one line for the Agent Status tooltip. A red agent's reason wins;
otherwise a busy agent shows `chat_status`, then `working: <activity>`, then
the last runtime note, then `working (no activity reported)` (STRM-797: a
busy turn whose adapter reported no label names the silence); an idle agent
shows the last runtime note, then `chat_status`; a backing-off agent shows
`retrying delivery (...)`.
With no in-memory note, an idle agent whose latest direct-ping obligation
resolved `ignored` still shows "read, chose not to reply" (STRM-766) — the
one presence note rebuilt from the store rather than engine memory.
Never part of the chat log.

The Agents panel row follows the agent's effective lifecycle, not the harness
session (STRM-1119). `AgentStatus` carries `lifecycle` (`Unresponsive >
global Sleeping > chat Sleeping > Active`) and `working` (a turn is actually
in flight), and lifecycle changes publish a fresh status even while a
session stays open. An idle row shows its state — or, when unresponsive, why
(billing/auth, missing harness, repeated failures, stopped answering) instead
of keeping the reason in the tooltip. A working row shows the current
activity note with the same shimmer (falling back to the cycling verbs when
the harness reported none), with the quiet-time phrase taking over after 90s.

The CLI log (same sink as the engine's dispatch/turn-ended lines, which
carry outcome and duration) announces agent state changes with channel
(`Bot #main state sleeping -> Active`) and meaningful activity changes
(`Bot #main activity: checking Linear`); bare working flips — turns
starting and ending with no label — stay quiet, so a quiet agent in the
log is waiting, not merely between flips (STRM-797).

## Running it

The app starts core when an `agents.json` exists **or** at least one harness
is installed (auto-detection, `chaos_core::harness`; see
[`agent-adapters.md`](agent-adapters.md#detection)). `agents.json` is
optional: `$CHAOS_CONTROL_AGENTS`, else `<data>/agents.json`, where `<data>`
is `$CHAOS_CONTROL_DATA`, else `~/Library/Application Support/Chaos Control`
on macOS or `$XDG_DATA_HOME/chaos-control` (`~/.local/share/chaos-control`)
elsewhere. An unreadable or invalid `agents.json` is reported and core does
not start. The store is `<data>/core.db` plus a `workspace.db` and an
`agents.db` per project under `<data>/Projects/<project>/` (see "Storage
model" in `ARCHITECTURE.md`). With neither a file nor an installed harness,
the app runs on sample data as before.

Once core runs, #main is the open project's own `main` channel (each project
has one; see "Storage model" in `ARCHITECTURE.md`), and opening a folder as a
project writes `.chaos/project.toml` there. A standalone launch opens no
project until the user confirms one in the startup folder picker (STRM-947);
`chaos-control init` (STRM-1006, `crates/app/src/init.rs`) checks the folder
and opens the app on it directly. Composer posts go through core, and the
project's roster members are granted the project and listed in Agent Status.
An agent's chat tools only see channels and messages of the project its
session's channel belongs to: a name from another project answers `not_found`,
as does a message id in `chat_read`, while `chat_react` on one answers `no
such message`.

```json
{
  "human": { "handle": "hx", "name": "Hx" },
  "detect": true,
  "harnesses": {
    "codex": { "command": "/opt/codex-acp/bin/codex-acp" },
    "fx": { "env": { "FX_LOG": "warn" }, "record": "/tmp/fx-acp.ndjson" }
  },
  "members": [
    { "harness": "codex", "model": "gpt-6.1-sol", "name": "GPT-6.1 Sol" },
    { "harness": "fx", "model": "anthropic/claude-opus-5.5" }
  ]
}
```

- `detect` (default `true`): look for installed harnesses.
  `CHAOS_CONTROL_DETECT=0` also turns it off.
- `harnesses`: overrides per preset id (`codex`, `fx`, `vibe`,
  `claude-code`, `copilot`, `opencode`, `kiro`, `devin`, `cursor`, `gemini`,
  `antigravity`, `grok`):
  `command`, `args`, `env` (object), `record`, `acp_v2` (default `true`),
  `chat_tools` (`"auto"` or `"stdio"`). A harness with a `command` here
  counts as installed even when detection didn't find it.
- `members`: the roster (Hxmbl's decision, 2026-10-31). Each entry has
  `harness`, optional `model` (absent: the harness default), `name` and
  `cwd` (older `runs_in` / `approval` keys are ignored). It is loaded at every start and the app writes it back as
  the roster changes:
  - "Add a model" appends `{harness, model, name}`; removing a member
    deletes its entry. A missing file is created in `<data>` (or at
    `$CHAOS_CONTROL_AGENTS`).
  - Only `members` changes. Other keys, and an entry's own extra fields
    (`cwd`, anything unknown), are kept in their order; the file
    is re-indented with two spaces. Writes are atomic (a temporary file
    renamed over it) and one at a time, off the UI thread.
  - A file that isn't valid JSON is never overwritten: the app prints why
    and the change lives only in core until the file is fixed.
  - With no `members` key yet, the first start writes an empty roster (or
    carries over core's stored roster; see "Members and the roster").
  - Members whose harness isn't installed stay listed and are skipped (see
    "Harness not installed").

The original shape still loads unchanged, alongside or instead of the new
keys. Each entry is one ACP command; `brand` only picks the icon:

```json
{
  "human": { "handle": "hx", "name": "Hx" },
  "agents": [{
    "handle": "claude", "name": "Claude Code", "brand": "claude",
    "command": "npx", "args": ["-y", "@agentclientprotocol/claude-agent-acp@0.99.1"],
    "cwd": "/path/to/a/repo",
    "record": "/tmp/claude-acp.ndjson"
  }]
}
```

`record` appends every ACP frame as NDJSON `{dir, frame}`, the replay-fixture
format. Optional keys: `env` (object), `acp_v2` (default `true`),
`chat_tools` (`"auto"` or `"stdio"`), `ping_answer_reactions` (a list of emoji, or
`["*"]`; see "Which reactions answer a ping").

## Testing

- `tests/scenarios.rs`, `tests/invariants.rs`: the real engine, store, host and
  ACP adapter against a scripted fake agent, with a manual clock.
- `tests/cancel.rs`: cancelling a turn (`Core::interrupt` -> `session/cancel`):
  an in-flight turn settles `Cancelled` with its obligations `unmet` and no
  fallback, a cancel with no turn running is harmless, the next turn runs
  normally, and the fake binary answers `cancelled` over real stdio.
- `tests/mentions.rs`: project scoping for mentions — an agent in another
  project is not woken, a removed agent is listed for `@previous-agent`, and
  an agent that only ever spoke elsewhere in the project still is.
- `tests/nicknames.rs`: a nickname wakes like a handle and stops once removed,
  clashing nicknames are refused, and the `@everyone`/`@all` words can't be nicknames.
- `tests/mcp.rs`: the chat MCP server over real localhost HTTP, and the bridge.
- `tests/stances.rs`: refusal and dissent through the fake agent: a refusal
  closes the obligation as `refused` with no fallback and no retry, records
  who/what/model/runtime/reason, and shows up again in `chat_context`,
  `chat_read` and the next prompt; a human's dissent wakes the agent; bad
  arguments record nothing.
- `tests/reviews.rs`: the cross-model review gate: same-model approvals
  recorded but not counted, objections/change-requests block until
  superseded, own/unclaimed reviews refused, human override, views.
- `tests/claims.rs` / `tests/worktrees.rs`: task claiming (claim/release/
  force-release, timer-swept TTL and unresponsive-holder lapse,
  refuse-frees-claim, claim views) and
  agent worktrees against a real temp git repo (create/reuse, claim
  snapshot, dirty-removal refusal, branch reuse).
- `tests/knowledge.rs`: persistent project knowledge (STRM-674):
  one agent writes a note and another finds and uses it through
  `chat_context`/`chat_knowledge` without being told its contents,
  plain rewrites and deletes need no version or gate, bad
  topics/bodies/ops write nothing, no-folder projects answer
  honestly, and the fresh-session orientation and the
  context-refresh instruction name the filed notes. `tests/scenarios.rs`
  also asserts the room norms tell fresh sessions to read the index through
  `chat_context` and write notes by default (STRM-953).
- `tests/reactions.rs`: reactions against the fake agent: add and remove
  are idempotent with one event per real change, a reaction wakes nobody
  (the author, a mentioned agent, another agent's message), by default ✅
  and 👍 from a pinged agent close its obligation as `satisfied`/`react`
  while 💀 doesn't (the turn's final text stays private; silence is `ignored`),
  an agent's own list wins over the project's and clearing that goes back
  to the default, `"*"` lets any emoji but 👀 answer, 👀 keeps the
  obligation open during the turn even under `"*"` (👀 with no text is
  handled), an invalid list is rejected whole and leaves the old one, and
  reactions show up in `chat_react`, `chat_read`, `chat_context` and the
  next prompt.
- Permission auto-allow: `tests/scenarios.rs` (v1) and `tests/v2.rs` (v2)
  check that a request is answered with the agent's allow option at once, and
  that a `mcp__chaos-control__*` chat-tool ask is auto-answered without
  prompting — `allow_server_session` when offered, otherwise the one-time
  allow (#2209) — while another MCP server's ask or an edit/execute-kind
  ask still goes to the broker (STRM-944). Native v2's chat-MCP auto-allow
  is covered in `tests/opencode_v2_approval.rs`.
- `tests/models.rs`: model members against the fake ACP agent: the ACP
  session model option (set, not offered, default), throwaway-session
  discovery and a signed-out harness caching nothing; one harness hosting
  two members; discovery awaited off the tokio runtime; the probe's
  on-disk model cache.
- `tests/replay.rs`: recorded transcripts through the real adapter (v1
  claude-agent-acp, v2 claude-agent-acp live, codex-acp needing sign-in), and
  the fake agent binary over real stdio. One ignored live test spawns a real
  agent:

  ```sh
  CHAOS_LIVE_ACP="npx -y @agentclientprotocol/claude-agent-acp@0.97.0" \
  CHAOS_LIVE_RECORD=/tmp/chaos-live.ndjson \
    cargo test -p chaos-core --test replay live -- --ignored --nocapture
  ```

- `tests/contract_probe.rs`: harness wire-contract probe (STRM-1003). Small
  scrubbed fixtures per harness and transport (OpenCode native SSE, OpenCode
  ACP, Vibe ACP) under `tests/fixtures/contracts/`; the test checks every
  field path each mapper reads and fails with the fields actually present
  when one disappears from a fixture. ACP fixtures also parse through the
  shared v1 types, and the native OpenCode fixture is mapped through
  `EventMapper` in `opencode_v2.rs`.
- `tests/v2.rs`: the v2 draft client path (`acp_v2.rs`) against the fake in
  v2 mode: negotiation without fallback, replies through the chat tools,
  keyed message and tool-call upserts feeding the final text, permission
  declines inside `requires_action`, unverified v2 requests failing closed
  under yolo, verified `acp_v2:codex` yolo auto-allow, a non-`read-only`
  Codex session refused, cancel, an `error` stop after acceptance, and the
  binary speaking raw v2 JSON-RPC.
- `tests/live_codex_v2.rs`: ignored live checks against a signed-in
  codex-acp 2.18.0 over the selected ACP v2 draft — permission asks reach the
  broker, rejecting blocks the file write, and an allow-once round trip
  executes it (`cargo test -p chaos-core --test live_codex_v2 --locked --
  --ignored --nocapture`).
- The fake agent speaks v1 by default. `"protocol": 2` in its script makes
  it speak the v2 draft too (a v1 `initialize` still gets v1); the module
  docs in `crates/core/src/fake.rs` list what a v2 turn sends. The
  `agent_message` step (a keyed snapshot that replaces the chunks of the
  current message) is v2 only.
- The `fake-acp-agent` binary is checked against the ACP Test Compatibility
  Kit ([acp-tck](https://github.com/agentclientprotocol/acp-tck),
  experimental). The script needs a sleep so `session/cancel` lands
  mid-turn. v1:

  ```sh
  echo '{"turns":[{"steps":[{"text":"Working"},{"tool_call":"Look"},{"sleep_ms":3000},{"text":"Done"}]}]}' > /tmp/tck.json
  cargo build -p chaos-core --bin fake-acp-agent
  cd ../acp-tck && uv run acp-tck --protocol-version 1 \
    --agent-env FAKE_ACP_SCRIPT=/tmp/tck.json -- <target>/debug/fake-acp-agent
  ```

  v2: the same with `"protocol":2` added to the script and
  `--protocol-version 2`.

## Verified and not yet verified

- **Live:** claude-agent-acp 0.97.0, signed out, over v2: initialize, version
  selection, `session/new` with the HTTP chat MCP server, prompt acceptance and
  `running -> idle` with an "Authentication required" error stop (the agent
  goes red, one note, no retry).
- **Recorded:** codex-acp 0.16.0 v1 (`session/new` needs sign-in) and
  claude-agent-acp 0.97.0 answering a v1-only client.
- **Live usage:** codex-acp 2.18.0, signed in, read-only pin, over the selected
  ACP v2 draft: per-call `token_usage` and session `usage_update` arrived and
  were stored by `tests/usage.rs` (`live_codex_acp_2_18_reports_per_call_usage`,
  ignored by default).
- **Against the fake only:** agent output, keyed message and tool-call
  upserts, auto-allowed permission requests and cancel over v2
  (`tests/v2.rs`).
- **Permission mediation (unit/integration, not full real-orchestrator replay):**
  native v2 allowed/denied/no-reply paths (`tests/opencode_v2_approval.rs`)
  and ACP read auto-allow vs non-read surfacing (`tests/scenarios.rs`,
  `tests/v2.rs`). The provider's real deny effect (`reject` → tool did not run)
  and one-shot reply enforcement come from the v2.3.2 live spike, not product
  tests. ACP broker outcomes (allow/reject/unknown → `Allowed`/`Denied`/`Sent`,
  plus `NotSent`/`Failed`) are implemented, and `tests/approval_real_orchestrator.rs`
  now covers ACP allow, deny, replay-after-resolution, cancel and interrupt
  fail-closed, plus native-v2 allow, deny, replay-after-resolution, interrupt,
  and stream-close disconnect fail-closed, through the real Core/engine/host.
  Per-op real-orchestrator coverage beyond shell is partial (read/edit/write/delete/mcp covered; broader bypass/no-ask/no-prompt matrix still classified as unsupported/unverified where CC cannot observe a prompt), native-v2 reply-delivery failure is now covered at real-orchestrator level, and other callback-loss/recovery/restart real-orchestrator coverage remains open; no-permission.asked unmediated and no-broker fail-closed cases are evidenced — see the permission evidence matrix above.
- **Live permissions (ACP v2, Codex):** codex-acp 2.18.0, signed in, read-only
  pin, over the selected ACP v2 draft: `session/new` reports the `mode`
  option as `read-only`; a `session/request_permission` ask for a shell write
  reaches the approval broker with its kind and rawInput, rejecting it blocks
  the write, and an allow-once round trip executes it (`tests/live_codex_v2.rs`,
  ignored by default). The v2 path fails closed when a Codex session does not
  report `read-only`.
- **Harnesses:** Codex via codex-acp has the live checks above plus ACP v1
  permission round trip and usage checks (2026-12-27, codex-acp 2.13.0 /
  2.18.0). The other presets (fx, Mistral Vibe, Claude Code via
  claude-agent-acp 0.99.1, Copilot CLI, opencode, Kiro CLI, Devin, Cursor,
  Gemini, Antigravity, Grok Build), model discovery and model selection have not been run against a
  real harness; they are tested against the fakes only. Manual checks are in
  `agent-adapters.md`.
- **Roster follow-ups (2026-10-31, not live-verified):** the
  model cache and background probe, discovery awaited off the tokio
  runtime (`tests/models.rs`), and `agents.json` write-back (unit tests in
  the app's `agents_file`).
- **Not yet:** a signed-in agent actually calling `chat_context` and
  `chat_send`, agent output, tool calls and permission requests over v2 from a
  real agent, and the stdio bridge inside a real agent. That is validation step 2 on a Mac with
  a signed-in Claude.
