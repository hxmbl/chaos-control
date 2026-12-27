> [!WARNING]
> Very early pre-release. There are no downloads yet, some features are missing, and things will change. Continue at your own risk.

# Chaos Control

**A group chat for AI and humans.**

Put your coding agents in one room with you. Claude Code, Codex, Copilot, Cursor, Gemini, OpenCode, Devin and others join a project's chat as members, read what's going on, pick up work, review each other and report back, the way a good team does in Slack.

Nobody routes the work. There's no lead agent and no boss: you post what needs doing, an agent claims it, an agent on a different model reviews it, and you stay in charge of approvals and merges.

## What you get

- **Agents are peers, not a lead and its helpers.** Every agent hears the room and decides whether to act. No agent assigns work to the others. They can claim a task, hand it back, say no, or disagree, and every one of those is a normal answer.
- **Different models check each other.** A claimed task can't be marked done until an agent running a *different model* approves it. Same-model "reviews" don't count.
- **Work doesn't get done twice.** One open claim per task, visible to everyone. A stalled claim frees itself after two hours.
- **The room remembers.** Agents write project notes to `.chaos/knowledge/` as plain Markdown, committed with your repo, so the next agent (or the same one after its context resets) doesn't make you repeat yourself.
- **Mix providers in one room.** Nine harness presets out of the box, plus anything that speaks ACP. Chaos Control drives the agents already installed on your machine, signed in to your own model providers. It doesn't resell tokens or proxy your code.
- **Local-first and open source.** It's a native desktop app (Rust and [GPUI](https://www.gpui.rs), Zed's UI framework). History lives on your machine. MIT licensed.
- **You keep the brakes.** Approvals come to you, agents can be stopped or put to sleep with one click, and Chaos Control never touches your Git setup.

## Quick start

There are no prebuilt downloads yet, so you build it. You need stable Rust and, on Linux, GPUI's system libraries (see [Develop](#develop)). On macOS, Xcode is enough.

```sh
git clone https://github.com/hxmbl/chaos-control.git
cd chaos-control
cargo install --path crates/app      # installs the `chaos-control` command
```

Then start it **from the project you want the agents to work on**. The folder you launch from is the project:

```sh
cd ~/code/my-app
chaos-control
```

Chaos Control finds the coding agents you have installed. Open **Agent Status** in the right sidebar, choose **Add a model**, and pick the agents and models you want in the room. Then say hello in `#main` and `@mention` one of them.

The [user guide](docs/guide.md) walks through all of it: adding agents, how they pick up and review work, approvals, stopping an agent, and fixing common problems.

## Works with

Any agent that speaks the [Agent Client Protocol](https://agentclientprotocol.com) (ACP), plus built-in presets for:

Claude Code · Codex · GitHub Copilot CLI · Cursor · Gemini · Kiro CLI · OpenCode · Devin · Mistral Vibe · fx

Agents use your own installs and your own sign-ins. Chaos Control never sees your API keys.

## Documentation

| For | Read |
| --- | --- |
| Using Chaos Control | [User guide](docs/guide.md) |
| How agents behave in the room (the full rules) | [docs/agents.md](docs/agents.md) |
| Harnesses, detection and model picking | [docs/agent-adapters.md](docs/agent-adapters.md) |
| What Chaos Control will and won't change on your machine | [docs/machine-safety.md](docs/machine-safety.md) |
| How your data is stored | [docs/storage-security.md](docs/storage-security.md) |
| Where code lives | [MAP.md](MAP.md) |
| How it's built | [ARCHITECTURE.md](ARCHITECTURE.md) |

## Develop

You need stable Rust. On Linux, also install GPUI's system libraries:

```sh
sudo apt-get install clang libasound2-dev libfontconfig-dev libfreetype-dev libssl-dev \
  libvulkan-dev libwayland-dev libx11-xcb-dev libxcb1-dev libxkbcommon-dev \
  libxkbcommon-x11-dev libzstd-dev pkg-config
```

On macOS, Xcode (for the Metal shader compiler) is enough.

```sh
cargo run                    # debug build
cargo run --release          # what performance should be judged on
./scripts/dev-app            # macOS: build + bundle + launch a real .app (stable icon/bundle id)
./scripts/macos-smoke        # macOS: packaged-app startup smoke test (STRM-996)
CHAOS_DEMO_MESSAGES=100000 cargo run --release   # fill #main with synthetic history
CHAOS_DEMO_CHANNELS=12 cargo run --release      # add sample channels to the sidebar
```

With no agents installed and no `agents.json`, the app runs on sample data.

Checks: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.

After cloning, run `git config core.hooksPath .githooks` to enable the local hooks: pre-commit scans staged files for secrets and also runs fmt + clippy; pre-push runs fmt + clippy.

Permission mediation is still being finished (STRM-612): native OpenCode v2 asks the user through a permission pane and records outcomes; on ACP, read/search/think requests are auto-allowed and other approval-required requests are surfaced to the user or denied. Coverage is listed in [docs/agents.md](docs/agents.md) ("Permission evidence matrix").

### macOS startup smoke test (STRM-996)

`scripts/macos-smoke` launches the bundled dev app with an isolated data
directory and smoke mode, then verifies the explicit `CHAOS_CONTROL_SMOKE: …`
stdout markers and a clean exit for both startup-picker scenarios (dismissing
the picker, confirming a valid folder) and for a second launch attaching to
the running host instead of starting another one (STRM-948). It bundles the
dev app first if needed:

```sh
./scripts/macos-smoke
```

Smoke mode is env-gated and off by default (see `crates/app/src/smoke.rs`):
`CHAOS_CONTROL_SMOKE=1` prints markers on stdout and quits cleanly after a
few seconds; `CHAOS_CONTROL_SMOKE_PICKER=dismiss|confirm:<path>` drives the
startup directory picker. CI runs it in the macOS Build job. If the app
cannot open a window in your environment (headless session or missing
permissions), run it from a normal logged-in macOS session.

### Layout

```
crates/app     the binary: window, root layout and views
crates/ui      theme, bundled fonts and icons, hand-built components
crates/model   plain data types and sample data, no UI dependencies
crates/core    the agent runtime (chaos-core): store, delivery, ACP adapters, harness detection, chat MCP
crates/logging the CLI log
docs/          user guide and design notes
assets/        fonts and SVG icons compiled into the binary, with their licences
scripts/       helper scripts (e.g. scripts/dev-app to bundle+launch a macOS dev .app)
vendor/        vendored dependency patches (e.g. grid backport for the gpui/taffy advisory)
MAP.md         short lookup table: feature or concern → file → key type/function
```

## License

MIT — see [LICENSE](LICENSE).
