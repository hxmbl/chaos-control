# STRM-612 permission mediation

## Context

What Chaos Control actually does about agent permission requests. This is
the short version agents find after a refresh; `docs/agents.md`
("Permissions" and its evidence matrix) is the source.

## Facts

- Chaos Control owns request identity, the decision, and the recorded
  outcome. The approval broker persists an outcome before publishing it. A
  failed store write keeps the request ID blocked for replay in that
  process only; replay after a restart is a known open gap.
- Native OpenCode v2: every `permission.asked` for our session is surfaced
  to the user with the provider vocabulary `reject|once|always`; no broker
  means fail closed with no reply. The provider `question` tool has no UI:
  it is denied/dismissed immediately, and a session that cannot dismiss it
  is retired (STRM-796, STRM-855).
- ACP v1/v2: only `Read`/`Search`/`Think` tool kinds are auto-allowed
  (allow-once, else allow-always, else the first option) — the
  predicate is kind-based and does not check MCP origin. Everything
  else goes to the broker or is cancelled fail-closed.
- Chat MCP tools (`chat_*`) are deliberately not gated: one bearer token
  per agent×channel session, author taken from the token. Product decision
  (2026-11-20), not a gap.
- There is no permission-mode API and CC never calls `session/set_mode`:
  `ask-all`/`accept-edits` are unsupported/unverified. Do not describe a
  path CC cannot observe (no `permission.asked` emitted, subagent/other
  MCP calls) as protected.

## Sources

- `docs/agents.md` — "Permissions" and the STRM-612 evidence matrix
- `crates/core/src/approval.rs`, `opencode_v2.rs`, `acp.rs`, `acp_v2.rs`
