# Working on Chaos Control

A guide for anyone changing this repo. [Agents in the room](docs/agents.md) describes the agents inside the product.

## Guidelines

- Keep changes focused. Follow local patterns and check the history before changing behavior that looks intentional.
- Match the check to the change. When reporting a bug, name the actual failure and include evidence someone else can check.

## Map

Start at [docs/MAP.md](docs/MAP.md) for the code, design decisions, and local setup.

## Verify

For a docs-only change, check the affected links and examples. For a focused core change, run the matching integration test from the repo root, for example `cargo test -p chaos-core --locked --test reactions`. For UI changes, use the [scratch-data smoke test](docs/app/development.md).

For behavior changes across crates, run the workspace Rust checks from [CI](.github/workflows/ci.yml):

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
```

Be professionally curious: understand why the code is this way before changing it.
