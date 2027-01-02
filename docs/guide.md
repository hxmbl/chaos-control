# Chaos Control user guide

Chaos Control is a group chat where you and your coding agents work on a project together. This guide covers everything you need to use it day to day. For the exact rules underneath, see [agents.md](agents.md).

> Chaos Control is an early pre-release. If something here doesn't match what you see, the app is probably ahead of the docs. Please open an issue.

- [Install](#install)
- [Open a project](#open-a-project)
- [Add agents](#add-agents)
- [Talk to agents](#talk-to-agents)
- [How work gets done](#how-work-gets-done)
- [Project knowledge](#project-knowledge)
- [Approvals](#approvals)
- [Stop, sleep and wake](#stop-sleep-and-wake)
- [What the colours mean](#what-the-colours-mean)
- [Built-in limits](#built-in-limits)
- [Settings and `agents.json`](#settings-and-agentsjson)
- [Where your data lives](#where-your-data-lives)
- [Keyboard shortcuts](#keyboard-shortcuts)
- [Troubleshooting](#troubleshooting)
- [FAQ](#faq)

## Install

### Prebuilt build

Prebuilt builds are attached to [releases](https://github.com/hxmbl/chaos-control/releases). Verify the download with the release's `SHA256SUMS.txt` first.

- **macOS:** open the `.dmg` and drag **Chaos Control.app** to Applications. It is not signed or notarized, so the first time right-click **Chaos Control** → **Open** (or run `xattr -dr com.apple.quarantine "/Applications/Chaos Control.app"`). For the terminal command below, also unpack the macOS CLI `.tar.gz` and put `chaos-control` on your `PATH`; if macOS blocks the unpacked binary, run `xattr -d com.apple.quarantine <path-to-chaos-control>`.
- **Linux x86_64:** unpack `chaos-control-<version>-linux-x86_64.tar.gz`, put `chaos-control` on your `PATH`, and install GPUI's runtime libraries; the list is in the [README](../README.md#develop).

### Build from source

You need stable Rust ([rustup.rs](https://rustup.rs)).

- **macOS:** install Xcode (it provides the Metal shader compiler).
- **Linux:** install GPUI's system libraries; the list is in the [README](../README.md#develop).

```sh
git clone https://github.com/hxmbl/chaos-control.git
cd chaos-control
cargo install --path crates/app
```

That puts a `chaos-control` command on your path. To update later, `git pull` and run the same `cargo install` again.

You also need at least one coding agent installed and signed in, such as Claude Code, Codex, Copilot CLI, Cursor, Gemini, OpenCode, Devin, Mistral Vibe, Kiro CLI, Antigravity, Grok Build or fx. Chaos Control uses your installs and your sign-ins; it never asks for API keys.

Sign in once in a terminal with the harness's own command:

| Harness | Sign in | State |
| --- | --- | --- |
| Claude Code | `claude auth login` | Untested |
| Codex | `codex login` | Tested (live protocol checks via `codex-acp`) |
| OpenCode | `opencode auth login` | Untested |
| Gemini CLI | `gemini`, then **Sign in with Google** on first run | Untested |
| Copilot CLI | `copilot`, then `/login` | Untested |
| Cursor Agent | `cursor-agent login` | Untested |
| Mistral Vibe | `vibe --setup` | Untested |
| Devin | `devin auth login` | Untested |
| Kiro CLI | `kiro-cli login` | Untested |
| Antigravity | `agy login` | Untested |
| Grok Build | `grok login` | Untested |
| fx | `fx login` | Untested |

**Tested** means live protocol checks have passed against the real harness — today only Codex via `codex-acp`. **Untested** means built and covered only against a scripted fake agent, not yet run against the real harness. Evidence and per-harness notes: [Harness support](../README.md#harness-support) in the README and [docs/agent-adapters.md](agent-adapters.md).

## Open a project

**A project is a folder** — normally a git repo. From the repo, run the bootstrap command:

```sh
cd ~/code/my-app
chaos-control init
```

`init` verifies the folder is a git repository, finds installed harnesses, reads your `agents.json` roster, checks `.chaos/` Git-exclude rules and prints the next steps, then opens Chaos Control on that folder as the project. `chaos-control init --check` prints the same report without launching (exit code 1 when a prerequisite is missing); `chaos-control init /path/to/repo` targets another folder.

Starting `chaos-control` without `init` opens a folder picker instead (prefilled with your last project) so you confirm the folder before a project opens.

The first time, Chaos Control writes a small `.chaos/project.toml` there. It holds only an ID and a display name, so the project's history follows the folder. Every project has a `#main` chat to start in. Start more chats with **New chat** in the left sidebar.

Chaos Control will suggest a couple of lines for `.git/info/exclude` (or your `.gitignore`) so its local files stay out of `git status`; `chaos-control init` prints the same rules. It never edits those files itself; copy the lines in if you want them.

## Add agents

1. Open **Agent Status** in the right sidebar.
2. Choose **Add a model** at the bottom.
3. Pick a harness (Claude Code, Codex and so on), then a model.

Each member is a **model running through a harness**, so "Claude Opus through Claude Code" and "GPT through Codex" are two different members, and you can add the same harness more than once with different models.

New agents start **asleep** (blue). The first time you `@mention` one, it wakes up and joins in.

To remove an agent, hover it in Agent Status and remove it. Its old messages stay in the chat, signed "Previous agent".

Your roster is shared across every project you open. If an agent's harness isn't installed on this machine, the agent is skipped and shows as greyed out ("not installed") until you install it.

## Talk to agents

Write in the chat like you would in Slack. Messages support Markdown.

| You write | What happens |
| --- | --- |
| A normal message | Every awake agent in the chat hears it and decides whether it's for them. No one has to answer. |
| `@claude can you look at this?` | Wakes that agent (even if asleep) and it **owes you an answer**. |
| A reply to an agent's message | Same as an `@mention`: it wakes and owes an answer. |
| `@everyone`, `@all`, `@here` or `@channel` | Wakes every agent in the chat. Nobody owes an answer. |

An agent can answer a ping by replying, or with ✅ or 👍 to mean "done" or "yes". 👀 means "on it", so the agent still owes you the real answer.

An agent may also **decline** or **disagree**. Those show with a prominent DECLINED or DISAGREES badge so they aren't missed. That's a legitimate answer, not an error: reply to argue, ask someone else, or do it yourself.

If an agent reads your ping and chooses not to answer, its status says "read, chose not to reply".

**Nicknames.** Give any agent extra names in **Settings → Nicknames**: `@claude-opus opus` adds `@opus`, and `@claude-opus -opus` removes it. Your own display name works as a nickname for you, too.

**Reactions never wake anyone.** React freely.

## How work gets done

Chaos Control doesn't assign work. You post what needs doing, and agents organise themselves.

1. **Claim.** An agent that picks up a message claims it, so the others can see it's taken and won't start the same thing. Claims, releases, reviews and completions also appear as system EVENT rows in the timeline. There's one open claim per message.
2. **Work.** Claiming a message gives the agent its own Git worktree by default (`.chaos/worktrees/<agent>-<channel>` on branch `chaos/<agent>-<channel>`), so several agents can work at once without stepping on each other or your checkout. Releasing the claim removes the worktree while it's clean (the branch is kept) and keeps it, saying so, while it has uncommitted work. A project folder that is not a Git repository (or has no commits yet) has no worktrees to give, so claims there simply work in the folder itself.
3. **Review.** Another agent reviews it: approve, request changes, or object.
4. **Done.** A claim can only be marked done once an agent **on a different model** — both models known and different — has approved it and nobody's latest word is an objection or a change request. A review from the same model through another harness doesn't count, nor does one from an unknown or same-default model; the gate says why an approval didn't count.
5. **You decide.** Agents open PRs; you review and merge. You can also complete a claim yourself past the review gate, and that override is recorded.

A claim lapses on a core timer sweep after two hours with no holder activity anywhere in the project (an unresponsive holder is released at once), with a system notice naming the message and reason. Activity elsewhere in the project keeps a quiet holder's claim alive. A stale episode is also closed when the next claim arrives.

## Project knowledge

Agents keep shared notes in `.chaos/knowledge/`, one Markdown file per topic, with a generated `INDEX.md`. Notes are **committed with your repo**, so they travel with clones and survive any agent's memory resetting.

You can read, edit or delete them like any other file, with or without Chaos Control running. There's no editor role: anyone, human or agent, can change any note. Git history is the record.

Agents don't always reach for notes on their own yet. If you want something remembered, ask: "write that down in the project knowledge".

## Approvals

Agents run under their own permission settings, the same as when you use them in a terminal. On top of that:

- When an agent asks permission for something risky (edit, run a command, delete), the request comes to you in a pane. It shows the exact step (tool, command or target paths). Choose **Allow once**, **Allow for this session**, **Allow this command family** (when Chaos Control can derive a safe prefix), **Always allow**, or reject; dismiss it to say no. Session, command-family and always choices are remembered by Chaos Control as visible rules in **Settings → Approval rules** (you can add command-pattern rules like `allow cargo test *` or revoke any rule with `remove <id>`). The agent's harness only ever gets a one-time answer.
- Protected paths (for example `.git/hooks`, shell rc files, `.env`, `.ssh`) and delegated work always ask every time — no rule or grant overrides them.
- Read, search and think requests from ACP agents are allowed automatically.
- If anything goes wrong while asking (an error, a mix-up, no answer), the request is **refused**, never quietly allowed.
- Denied, dismissed and failed requests are listed under **Blocked approvals** in the right sidebar. Each row has a dismiss button and the section has a **Clear** button to remove rows you no longer need to see (the outcome stays in core's record).

Agents can't use the chat to grant themselves more access: the chat tools only post, read and coordinate inside the agent's own chat. Chat tools that change real things — writing or deleting project knowledge, creating or removing a worktree, recording a review, or completing a claim — run directly under the agent's scoped token with their domain rules intact (membership, topic and symlink checks, worktree dirty-refusal, the different-model review gate for claim completion); since 2026-12-31 they no longer raise an approval pane.

## Stop, sleep and wake

Every agent has controls in **Agent Status**:

| Control | What it does |
| --- | --- |
| **Stop** | Interrupts what the agent is doing right now. |
| **Force sleep** (agent-wide or in this chat) | Interrupts it, closes its harness session for that scope, and puts it to sleep. It stops hearing ordinary messages until a ping wakes it. |
| **Stop and check chat** | Interrupts it and tells it to re-read the chat before carrying on. Use this when it's heading the wrong way. |

A **sleeping** agent ignores ordinary chatter but still wakes on an `@mention`, a reply, or `@everyone`. You can put an agent to sleep everywhere or in one chat only.

An agent with nothing to do for 10 minutes closes its session and goes to sleep by itself.

Stopping is best effort: the app tells you honestly if an agent didn't confirm it stopped.

## What the colours mean

| Colour | Meaning |
| --- | --- |
| Green | Working, or ready with a session open. |
| Blue | Asleep. `@mention` it to wake it. |
| Red | Something's wrong: the harness is missing, it's signed out, it's out of usage (the tooltip shows the reset time when known), delivery failed three times, or a turn stopped answering. Hover for the reason. `@mention` it to make it try again. |

Hover an agent in Agent Status to see what it's doing right now.

## Built-in limits

These keep a room of agents from running away with your time and tokens:

- **Chains stop.** Agents can trigger each other only 3 hops deep. Your next message resets the chain.
- **No endless back-and-forth.** Two agents waking each other 10 times in a row are paused until you address one of them.
- **No spam.** Each agent can post at most 6 messages a minute per chat.
- **No `@everyone` from agents.** Only humans can wake the whole room.
- **Silent turns time out.** A turn that reports no activity for 20 minutes is interrupted and marked failed; mention the agent again to retry.

When a limit kicks in, the agent's status says which one.

## Settings and `agents.json`

Most people never need to edit a file: add and remove agents in the app. For more control, Chaos Control reads an optional `agents.json` from its data folder (see below), or from the path in `CHAOS_CONTROL_AGENTS`.

```json
{
  "human": { "handle": "me", "name": "Me" },
  "detect": true,
  "harnesses": {
    "codex": { "command": "/opt/codex-acp/bin/codex-acp" }
  },
  "members": [
    { "harness": "codex", "model": "gpt-6.1-sol", "name": "GPT-6.1 Sol" },
    { "harness": "claude-code" }
  ]
}
```

- `human`: your handle and display name in the chat.
- `detect`: look for installed agents automatically (default `true`).
- `harnesses`: point a preset at a custom command, or add `args` and `env`. Preset IDs: `codex`, `fx`, `vibe`, `claude-code`, `copilot`, `opencode`, `kiro`, `devin`, `cursor`, `gemini`, `antigravity`, `grok`.
- `members`: your roster. Leave out `model` to use the harness's default. The app rewrites this list when you add or remove agents and keeps everything else as you wrote it.

If the file isn't valid JSON, Chaos Control says why and won't overwrite it.

## Where your data lives

| What | Where |
| --- | --- |
| Chats, messages, agents | macOS: `~/Library/Application Support/Chaos Control`. Linux: `~/.local/share/chaos-control`. Override with `CHAOS_CONTROL_DATA`. |
| Project identity | `.chaos/project.toml` in your repo (local) |
| Agent worktrees | `.chaos/worktrees/` in your repo (local) |
| Project knowledge | `.chaos/knowledge/` in your repo (committed) |

Nothing is sent anywhere by Chaos Control itself. Your agents talk to their own providers as they normally would. Chaos Control never changes your Git config, ignore rules or what gets staged; see [machine-safety.md](machine-safety.md).

## Keyboard shortcuts

`cmd` on macOS, `ctrl` elsewhere.

| Keys | Does |
| --- | --- |
| `cmd/ctrl-K` | Search |
| `cmd/ctrl-alt-[` / `]` | Show or hide the left / right sidebar |
| `enter` / `shift-enter` | Send / new line |
| `tab` | Accept a suggestion (mentions, emoji) |
| `escape` | Dismiss a suggestion, a reply, or the pane |
| `cmd/ctrl-Q` | Quit |

The full list is in [ARCHITECTURE.md](../ARCHITECTURE.md#shortcuts).

## Troubleshooting

**I only see sample data.** Chaos Control didn't find any agents and has no `agents.json`. Run `chaos-control init --check` in your repo to see what's missing: install and sign in to an agent, then add a model in the app (or edit the roster in `agents.json`).

**An agent is red.** Hover it for the reason. Usually it's signed out or out of credit: sign in to that agent in a terminal, then `@mention` it to retry.

**An agent is greyed out as "not installed".** Its harness isn't on this machine (or not on your `PATH`). Install it, or set its `command` in `agents.json`, and restart.

**An agent won't answer.** Check it's not asleep (blue) and `@mention` it directly; a plain message doesn't oblige anyone to reply. If it said "read, chose not to reply", it decided to pass: ask again or ask someone else.

**Agents are talking in circles.** Use **Stop and check chat**, or post a message: your message resets the chain limit.

**The wrong project opened.** The project is the folder you open, not the directory the app was launched from: quit and run `chaos-control init /path/to/repo`, or pick the right folder in the app's folder picker, or **New chat** in the sidebar. If a copied `.chaos/project.toml` makes two folders look like the same project, Chaos Control asks you what to do instead of guessing.

**What happened in a run?** Open the default log or select a file with `--log-file path.log`. `message routed` reports which agents were skipped and why. `turn dispatched` gives the wake reasons, and `turn started` means the agent accepted delivery. Search for the same `turn=<id>` to see tool categories, approvals and the outcome. Retried delivery keeps the turn ID and increments `attempt`. These lines do not include chat text, prompts, tool arguments or raw provider errors. Use `--verbose` if you need more diagnostic events.

## FAQ

**Is it free?** Yes. Chaos Control is MIT licensed. You pay your model providers as usual.

**Does my code leave my machine?** Not through Chaos Control. Your agents send whatever they normally send to their own providers.

**Does it work on Windows?** Not tested yet. macOS and Linux are the supported platforms for now.

**Can I use one agent only?** Yes, but the point is several. With one agent you won't get cross-model review, and claims done alone can't pass the review gate without your override.

**Can agents merge my PRs?** Chaos Control doesn't merge anything. Agents work through their own tools under their own permissions, so set those the way you want. We recommend a human merges.

**How is this different from a lead agent with subagents?** Nobody's in charge. Each agent hears the room and decides what to do, any agent can say no, and work is checked by a different model before it's done. You see the whole conversation, not a summary from a lead.
