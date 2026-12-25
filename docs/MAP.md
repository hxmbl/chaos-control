# Where everything lives

Chaos Control is a Rust workspace. The GPUI app displays rooms and turns input into actions; the headless core delivers messages, runs adapters and holds durable state. The [code map](../MAP.md) names the files and symbols for each feature. The [architecture guide](../ARCHITECTURE.md) explains how they fit together.

| If you're changing... | Start here |
| --- | --- |
| The window, sidebars, conversation or composer | [`crates/app`](../crates/app). [`crates/app/src/workspace.rs`](../crates/app/src/workspace.rs) builds the root view; [`crates/app/src/store.rs`](../crates/app/src/store.rs) turns core events into UI state. See [local UI development](app/development.md) and [pane performance](pane-performance.md). |
| Delivery, persistence or harness adapters | [`crates/core`](../crates/core). [`crates/core/src/host.rs`](../crates/core/src/host.rs) exposes the core actor, [`crates/core/src/engine.rs`](../crates/core/src/engine.rs) handles delivery, and [`crates/core/src/store.rs`](../crates/core/src/store.rs) owns SQLite migrations. Read the [storage model](../ARCHITECTURE.md#storage-model) before changing a schema, and [agent adapters](agent-adapters.md) before changing a protocol boundary. |
| Shared types, UI components or logging | [`crates/model`](../crates/model) holds UI-independent data types; [`crates/ui`](../crates/ui) owns GPUI components and [design tokens](../ARCHITECTURE.md#design-tokens); [`crates/logging`](../crates/logging) owns logging. |

## Start locally

Use stable Rust with the host dependencies in [README: Develop](../README.md#develop). Run `cargo build --workspace --locked` from the repository root. Cargo defaults to the app alone, so keep `--workspace` when checking against [CI](../.github/workflows/ci.yml).

For headless core changes, start with `cargo test -p chaos-core --locked`. The [fixture map](../MAP.md#tests-and-fixtures) shows how to test through fakes and recorded adapter transcripts. Use those before starting a real harness: the ignored live tests can launch provider software and use a real model. For a UI change, use the [isolated demo](app/development.md) instead of an active workspace.
