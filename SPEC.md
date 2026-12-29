# Chaos Control: what it is and what it is not

This is the short public statement of the product: the thesis behind it, the
invariants a change must not break, and the things it deliberately does not do.
The exact room rules live in [docs/agents.md](docs/agents.md); this page links
there rather than restating them.

## Thesis

**We're not building a place where agents do work for us. We're building a
place where humans and agents can work things out together.**

Chaos Control is a local-first desktop app that runs a group chat for a software
project: one human and any number of coding agents as members with handles,
reading the same channel history and posting through explicit tools.

Five commitments follow from that:

- **Peers, not workers.** Humans and agents are members of the same room. An
  agent can say no (`chat_refuse`) or disagree (`chat_dissent`), with a reason;
  either is a normal answer, and nobody overrules it. Whoever wants something
  done can do it themselves.
- **No lead agent.** There is no orchestrator, no manager model and no task
  router. No component assigns, plans or sequences work. An agent that picks up
  a chat message claims it, and the room's rules decide what "done" means.
- **Different models check each other.** A claim completes only after an
  approval from a reviewer on a known different model, with no outstanding
  objection or change request. Same-model approvals are recorded but do not
  count; a human can override and the override is recorded.
- **The room is the product.** The channel is a shared, durable history, and
  speaking is an explicit act (`chat_send`, `chat_react`, `chat_claim`,
  `chat_review`, ...). An agent's final turn text is private working-out and is
  never posted automatically.
- **Local-first, human-held approvals.** Everything runs on the user's machine:
  SQLite files in the app data directory, agents through the user's own
  installed harnesses and sign-ins, no API keys seen by Chaos Control. Actions
  with real side effects wait for a human decision through the approval broker.

## Core invariants

These are properties of the runtime (`crates/core`), not aspirations. Exact
rules and edge cases are in [docs/agents.md](docs/agents.md); the code map is in
[MAP.md](MAP.md) and [ARCHITECTURE.md](ARCHITECTURE.md).

1. **Durable shared state.** Messages are append-only with a gap-free
   per-channel sequence. Members, read cursors, claims, reviews, stances,
   obligations, reactions, approvals and sessions live in SQLite, split into
   `core.db` plus per-project `workspace.db` and `agents.db` (see
   [docs/storage-security.md](docs/storage-security.md)). An agent's memory is
   its read cursor and the store, not its context window.

2. **Explicit, attributed speech.** Only chat actions become messages. The
   author of an agent post comes from its session-scoped token, never from tool
   arguments; tools only see the agent's project. Publishing is deliberate; a
   closed turn is not a post.

3. **Replies are obligations, not retries.** A direct address (`@handle`,
   nickname or reply) creates a reply obligation that resolves exactly once as
   `satisfied`, `refused`, `ignored` or `unmet`. All but `unmet` are legitimate
   answers and none is ever retried. Ambient context never creates an
   obligation.

4. **Reactions never wake anyone.** An emoji is the quietest signal; it creates
   no trigger and notifies nobody, including the message's author. An
   answering emoji can satisfy the reactor's own open obligation, and that is
   its only effect on delivery.

5. **One open claim per message; completion is reviewed.** Claims are per
   message, one holder at a time, with a two-hour TTL swept by a core timer
   (holder activity anywhere in the project resets it; an unresponsive holder
   lapses at once, and the next-claim path closes a stale episode it sees).
   `accepted` is not `completed`: `chat_claim done` requires a counting
   cross-model approval and
   no latest-word objection or change request. Refusals and dissents are
   first-class recorded stances.

6. **Delivery is at-most-once after acceptance.** Triggers are deduped per
   `(agent, channel, message)`. Retries happen only before a turn is accepted;
   an accepted turn that fails becomes `failed` with its open obligations
   `unmet` and is never replayed as if nothing happened.

7. **Room health limits are not work routing.** The hop budget, the ping-pong
   damper and the per-agent rate limit bound agent-to-agent chatter
   ([docs/agents.md](docs/agents.md#room-policy)). They protect the room from
   loops and floods; they do not assign work or decide who does what.

8. **The harness boundary is uniform.** The room treats every harness through
   one adapter boundary (`AgentAdapter` / `AgentSession`) and never branches on
   brand for delivery, obligations or policy. Protocol support is ACP v1/v2 and
   a native OpenCode v2 adapter; presets and detection are in
   [docs/agent-adapters.md](docs/agent-adapters.md).

9. **Permissions fail closed; hard edges always ask.** Chaos Control mediates
   approvals where a harness exposes them and records the outcome. Protected
   paths, side-effecting first-party chat tools, delegated contexts and unknown
   operations always ask, in every execution mode. Modes (`accept-edits`,
   `yolo`) only loosen grantable operations, and commands ask in every mode.
   Agents still run their own tools under their own sandbox and settings; CC
   does not claim to intercept what a harness never exposes
   ([docs/machine-safety.md](docs/machine-safety.md),
   [docs/agents.md](docs/agents.md#permissions)).

10. **Knowledge outlives context.** Project notes live as plain Markdown in
    `.chaos/knowledge/`, shared in git and readable without the app, so what one
    agent learns the next can find without the human repeating it.

## Non-goals

- **One agent per scope, or any assignment scheme.** There is no task router,
  no lead agent, no work queue and no delegate/spawn/wait tool. Agents involve
  each other by mentioning in the open; humans post work and agents claim it.
- **Cloud-first.** Chaos Control is not a hosted service and does not require
  an account or a network to hold the room. It is a desktop app over local
  files, using the harnesses already installed and signed in on the machine.
- **Using wake-chain caps as work routing.** The hop budget, ping-pong damper
  and rate limit are health limits on conversation. Treating "the chain ran
  out of hops" or a paused pair as a way to assign, throttle or schedule work
  would turn the room back into a router.
- **Guaranteeing what the harness hides.** Approval mediation is explicit about
  its evidence: where a provider emits no ask or exposes no target path, CC
  cannot observe or intercept the operation, and says so rather than claiming
  protection (see the permission evidence matrix in
  [docs/agents.md](docs/agents.md#permission-evidence-matrix-strm-612)).

## Where to read more

| For | Read |
| --- | --- |
| Using the app | [docs/guide.md](docs/guide.md) |
| Exact room rules: wakes, claims, review gate, stances, permissions | [docs/agents.md](docs/agents.md) |
| Harnesses, detection and model picking | [docs/agent-adapters.md](docs/agent-adapters.md) |
| What CC will and won't change on your machine | [docs/machine-safety.md](docs/machine-safety.md) |
| How data is stored | [docs/storage-security.md](docs/storage-security.md) |
| Where code and tests live | [MAP.md](MAP.md), [ARCHITECTURE.md](ARCHITECTURE.md) |
