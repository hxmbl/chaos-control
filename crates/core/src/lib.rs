//! Chaos Control's agent runtime. No GPUI: the app is one client of this crate.
//!
//! - [`store`]: SQLite (messages, members, cursors, triggers, batches, obligations).
//! - [`engine`]: the delivery and wake engine (sync, clock-driven).
//! - [`policy`]: room dampers (hop budget, ping-pong, rate limit).
//! - [`reaction`]: emoji reactions (what counts as one, grouping).
//! - [`adapter`]: the `AgentAdapter`/`AgentSession` boundary and `AgentEvent`.
//! - [`acp`]: the generic ACP adapter (v1, plus the v2 draft).
//! - [`devin`]: Devin-only setup (per-folder workspace trust).
//! - [`mcp`]: the chat MCP server and the stdio bridge.
//! - [`approval`]: CC-owned permission requests and decisions. Native OpenCode
//!   v2 uses the runtime/UI broker; ACP auto-allows only Read/Search/Think
//!   requests and brokers other approval-required requests (STRM-612).
//! - [`approval_rules`]: CC-owned approval grants and stored rules (STRM-925).
//! - [`knowledge`]: persistent project knowledge, one Markdown file per
//!   topic under `.chaos/knowledge/` (STRM-674).
//! - [`usage`]: harness-reported token usage and cost, normalised across
//!   protocols and stored per session and per model call (STRM-1004).
//! - [`host`]: the in-process runtime behind the [`host::Core`] handle.
//! - [`fake`]: a scripted ACP agent for tests.
//!
//! The rules are written up in `docs/agents.md`.

pub mod acp;
mod acp_v2;
pub mod adapter;
pub mod approval;
pub mod approval_rules;
pub mod devin;
pub mod emoji;
pub mod engine;
pub mod execution_mode;
pub mod fake;
pub mod harness;
pub mod host;
pub mod knowledge;
pub mod lifecycle;
pub mod mcp;
pub mod model_cache;
pub mod notify;
pub mod opencode_v2;
pub mod permissions;
pub mod policy;
pub mod protected_paths;
mod proxy_env;
pub mod reaction;
pub mod roster;
pub mod store;
pub mod types;
pub mod usage;
pub mod worktree;
