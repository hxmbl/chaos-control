# Test the UI without touching an active workspace

The running app locks its data directory and listens on a private control socket: a second launch with the same data directory attaches to the running host (shows or reopens its window) instead of starting another process. Closing the window leaves the host running in the background; use Quit (or stop the process) to shut it down. Use a fresh directory to keep the development build away from your persisted rooms and agent roster. Also point `CHAOS_CONTROL_AGENTS` at a missing file in that directory, because an existing shell override can otherwise load your usual roster.

The app normally writes logs to its platform log directory, so the command also puts the log in the scratch directory. Once you've installed the [platform dependencies](../../README.md#develop), run this from the repository root:

```sh
scratch=$(mktemp -d)
CHAOS_CONTROL_DATA="$scratch" CHAOS_CONTROL_AGENTS="$scratch/agents.json" cargo run --locked -- --log-file "$scratch/chaos-control.log"
```

A missing roster does not disable harness discovery. If the app detects a harness and offers a folder picker, do not select a real project for this check. Use `CHAOS_DEMO_MESSAGES=100000` on the launch command to seed synthetic history for a large-channel scroll check, and change `cargo run --locked` to `cargo run --release --locked`, keeping the scratch settings and log argument. `CHAOS_DEMO_CHANNELS=12` gives the sidebar more channels to work with. Judge performance in release mode, then use the [pane notes](../pane-performance.md) to pick cases that exercise the part you changed.

On macOS, use `scripts/dev-app --no-launch` to check the development bundle without opening it. Notification and Dock behavior need the actual `.app`: an unbundled `cargo run` process lacks the bundle identity those native surfaces use. The default `scripts/dev-app` launch uses `open -n` without setting scratch paths for the app. Do not use it as an isolated smoke test.
