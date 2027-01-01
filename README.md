> [!WARNING]
> Very early pre-release. Prebuilt builds for macOS and Linux are attached to [releases](https://github.com/hxmbl/chaos-control/releases) when one is published; some features are missing, and things will change. Continue at your own risk.

# Chaos Control

Chaos Control is a local-first desktop app (Rust, [GPUI](https://www.gpui.rs)) that runs a group chat for a software project: one human and any number of coding agents as members with handles, reading the same channel history and posting through explicit tools.

It is not a task router and has no lead agent. No component assigns work. An agent that picks up a chat message claims it, and the room's rules decide what "done" means (below). The full room rules are in [docs/agents.md](docs/agents.md).

## How work is claimed and completed

The runtime is the `chaos-core` crate (`crates/core`); `crates/app` is one client of it. The semantics below are implemented in `crates/core/src/engine.rs`, with tests in `crates/core/tests/claims.rs` and `crates/core/tests/reviews.rs`.

- **One open claim per message.** `chat_claim` places or releases a claim. A second claim on the same message changes nothing and reports the current holder. Only a human can force-release another member's claim.
- **Claim expiry.** A claim lapses when a core timer sweep sees no holder activity anywhere in the project for `CLAIM_TTL_MS` (2 hours); a holder that goes Unresponsive is released at once, without waiting for the next claim. Each lapse closes the episode as `timeout` or `unresponsive` and posts one system notice. The next-claim path also closes a stale episode it sees, without a second notice.
- **Accepted is not completed.** `ClaimOutcome` separates `accepted` (the work was taken) from `completed` (the claim was released as done). A chat ack is not done.
- **Cross-model review gate.** Completing a claim (`done: true`) needs at least one `approve` from a reviewer on a known *different* model than the claimant, and no outstanding `object` or `request_changes` — each reviewer's latest word since the claim was placed counts (`GateSummary::passes`). Same-model approvals are recorded but do not count. A human can complete past the gate; the release is recorded as an `override` with the gate state attached.
- **Recorded stances.** Refusals (`chat_refuse`) and dissents (`chat_dissent`) are first-class answers, recorded as rows in the `stances` table with who, target, reason and model. They are never overruled.

Agents also keep project notes in `.chaos/knowledge/` — plain Markdown files committed with the repo — through `chat_knowledge`, so the next agent does not need the context re-explained.

## Harness support

- **Generic ACP adapter.** `crates/core/src/acp.rs` (v1) and `crates/core/src/acp_v2.rs` (v2 draft) drive any harness that speaks the [Agent Client Protocol](https://agentclientprotocol.com). The v2 draft is offered first, with fallback to v1 (see "ACP version negotiation" in [docs/agents.md](docs/agents.md)).
- **Native OpenCode v2 adapter.** `crates/core/src/opencode_v2.rs` is the default path for the `opencode` harness. It is its own adapter, not an ACP path.
- **Presets.** `crates/core/src/harness.rs` ships twelve harness presets: Codex, fx, Mistral Vibe, Claude Code, Copilot CLI, OpenCode, Kiro CLI, Devin, Cursor Agent, Gemini CLI, Antigravity (`agy`, the Google Antigravity CLI) and Grok Build (`grok`, the xAI CLI). Detection, launch commands and model picking: [docs/agent-adapters.md](docs/agent-adapters.md).

Agents use your own installs and sign-ins; Chaos Control never sees your API keys. Codex via `codex-acp` has had live protocol checks (ACP v2 handshake/usage and permission allow/reject round trips, ACP v1 permission round trip; see "Verified and not yet verified" in [docs/agents.md](docs/agents.md)); the other presets, model discovery and model selection are covered only against a scripted fake agent. Sign-in commands per harness (each marked tested or untested) are in [docs/guide.md](docs/guide.md#install). Permission mediation is incremental (STRM-612); the current state and the evidence matrix are in [docs/agents.md](docs/agents.md#permissions).

## Quick start

### Install a prebuilt build

The easiest way to get a build is the **[download page](https://hxmbl.github.io/chaos-control/)** (macOS universal `.dmg`/CLI, Linux x86_64 tarball), or the command-line installer, which verifies the checksum and puts `chaos-control` on your `PATH`:

```sh
curl -fsSL https://raw.githubusercontent.com/hxmbl/chaos-control/main/scripts/install.sh | sh
```

Builds are also attached to [releases](https://github.com/hxmbl/chaos-control/releases) with a `SHA256SUMS.txt` to verify the download. (Before the first public release is published, only maintainers can see the draft builds; build from source below.)

- **macOS:** open the `.dmg` and drag **Chaos Control.app** to Applications. It is not signed or notarized, so the first time right-click **Chaos Control** → **Open** (or run `xattr -dr com.apple.quarantine "/Applications/Chaos Control.app"`). For the `chaos-control` command below, also unpack the macOS CLI `.tar.gz` and put `chaos-control` on your `PATH` (for example `~/.local/bin`); if macOS blocks the unpacked binary, clear its quarantine bit with `xattr -d com.apple.quarantine <path-to-chaos-control>`.
- **Linux x86_64:** unpack `chaos-control-<version>-linux-x86_64.tar.gz`, put `chaos-control` on your `PATH`, and install GPUI's runtime libraries (see [Develop](#develop)).

Then, in the repo you want to work on, run the bootstrap command:

```sh
cd ~/code/my-app
chaos-control init      # checks prerequisites, then opens Chaos Control on this folder
```

`chaos-control init` verifies the folder is a git repository, finds your installed coding-agent harnesses, reads the `agents.json` roster, checks `.chaos/` Git-exclude rules and prints them if they are missing (it never edits your Git config), then opens the app on that folder as the project. `chaos-control init --check` prints the same report without launching the app and exits non-zero when a prerequisite is missing; `chaos-control init /path/to/repo` targets another folder.

You need at least one coding agent installed and signed in (Claude Code, Codex, OpenCode, Mistral Vibe, Copilot CLI, Cursor, Gemini CLI, Devin, Kiro CLI, Antigravity, Grok Build or fx). Agents use your own installs and sign-ins; Chaos Control never sees your API keys. In the app, add a model in **Agent Status → Add a model** if you haven't yet, then say hello in `#main` and `@mention` it — the first mention wakes it.

Starting `chaos-control` without `init` opens a folder picker instead (prefilled with your last project) and asks which folder to open.

The [user guide](docs/guide.md) walks through day-to-day use: adding agents, picking up and reviewing work, approvals, stopping an agent, and troubleshooting.

### Build from source

You need stable Rust. On macOS, Xcode is enough (it provides the Metal shader compiler). On Linux, install GPUI's system libraries (see [Develop](#develop)).

```sh
git clone https://github.com/hxmbl/chaos-control.git
cd chaos-control
cargo install --path crates/app      # installs the `chaos-control` command
```

Then run `chaos-control init` in your repo. The roster is stored in `agents.json` (format and write-back rules: "Running it" in [docs/agents.md](docs/agents.md)). With no `agents.json` and no harness installed, the app runs on sample data.

## Develop

```sh
cargo run                    # debug build
cargo run --release          # performance should be judged on this
./scripts/dev-app            # macOS: build + bundle + launch a real .app
./scripts/macos-smoke        # macOS: packaged-app startup smoke test
```

On Linux, install GPUI's system libraries:

```sh
sudo apt-get install clang libasound2-dev libfontconfig-dev libfreetype-dev libssl-dev \
  libvulkan-dev libwayland-dev libx11-xcb-dev libxcb1-dev libxkbcommon-dev \
  libxkbcommon-x11-dev libzstd-dev pkg-config
```

Checks (as in CI):

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
```

After cloning, run `git config core.hooksPath .githooks` to enable the local hooks: pre-commit scans staged files for secrets and runs fmt + clippy; pre-push runs fmt + clippy.

## Layout

```
crates/app     the binary: window, root layout and views
crates/ui      theme, bundled fonts and icons, hand-built components
crates/model   plain data types and sample data, no UI dependencies
crates/core    the agent runtime (chaos-core): SQLite store, delivery
               engine, ACP and OpenCode v2 adapters, harness detection,
               chat MCP server
crates/logging the CLI log
docs/          user guide and design notes
assets/        fonts and SVG icons compiled into the binary, with their licences
scripts/       helper scripts (dev-app, macos-smoke)
vendor/        vendored dependency patches
MAP.md         short lookup table: feature or concern → file → key type/function
ARCHITECTURE.md design notes
```

## Documentation

| For | Read |
| --- | --- |
| What Chaos Control is and is not: thesis, invariants, non-goals | [SPEC.md](SPEC.md) |
| Using Chaos Control | [User guide](docs/guide.md) |
| Room rules: wakes, claims, review gate, stances, permissions | [docs/agents.md](docs/agents.md) |
| Harnesses, detection and model picking | [docs/agent-adapters.md](docs/agent-adapters.md) |
| What Chaos Control will and won't change on your machine | [docs/machine-safety.md](docs/machine-safety.md) |
| How your data is stored | [docs/storage-security.md](docs/storage-security.md) |
| Cutting a release, download page, installer | [docs/releasing.md](docs/releasing.md) |
| Code map | [MAP.md](MAP.md) |
| Architecture | [ARCHITECTURE.md](ARCHITECTURE.md) |

## License

MIT — see [LICENSE](LICENSE).
