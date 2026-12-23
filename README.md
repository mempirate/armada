# Armada

Armada is a native desktop app for working with coding agents. Claude, Codex and Antigravity
threads run side by side in a background daemon, so they carry on when the window closes. You
can steer, fork and roll back a thread, move it to another model, or let threads message each
other.

It's a prototype in Rust, built on [Nanocode] and [Rune], and runs on one machine for now.

## Architecture

```mermaid
flowchart TD
    UI["armada-ui<br/>native GPU app (Rune)"]
    subgraph Daemon["armadad: one daemon, many workspaces"]
        State["Main loop<br/>owns threads, queues, workspaces"]
        NC["Nanocode runtime<br/>one per workspace"]
        ACP["ACP client"]
    end
    Home[("~/.armada<br/>sessions, threads, images")]
    AGY["agy acp<br/>one process"]
    Models(("Claude and<br/>Codex models"))
    Gemini(("Antigravity<br/>models"))
    UI <-->|"armada-proto: JSON lines over TCP"| State
    State --> NC
    State --> ACP
    State --> Home
    NC --> Home
    NC --> Models
    ACP --> AGY
    AGY --> Gemini
```

| Crate | What it does |
|---|---|
| `armada-proto` | The types `armadad` and its clients exchange |
| `armadad` | Runs the agents, and keeps threads and sessions in `$ARMADA_HOME` (default `~/.armada`) |
| `armada-ui` | Shows what `armadad` sends and passes on what you do; it stores no threads itself |

## Running it

```sh
cargo run --release -p armadad               # listens on 127.0.0.1:7742 (ARMADA_ADDR)
cargo run --release -p armada-ui -- ~/my/repo  # opens a workspace; default: this folder
```

Sign in to the agents you want first. Claude and Codex use Nanocode's saved login or
`ANTHROPIC_API_KEY` and `OPENAI_API_KEY`. Antigravity needs its `agy` command on the `PATH`.

[AGENTS.md](AGENTS.md) has the commands for development, tests and UI snapshots.

## Features
- [x] Skills, from the workspace and the home folder
- [ ] MCP and other context additions such as code mode
- [x] Web search
- [x] Cross-model, cross-harness: a thread can move between Claude, Codex and Antigravity
- [x] Threads and inter-thread communication, also across workspaces
- [ ] Canvas conversations
- [x] Fork (handoff) and rollback
- [ ] Remote access over Tailscale
- [ ] Shareable MD artifacts with comment support
- [ ] Remote sandboxes similar to Orbs
- [ ] ACP to connect to IDEs and natively communicate over the code
- [ ] Cron jobs and triggers
- [ ] Keyboard-focused navigation

### Other

- [x] Usage limits stats
- [ ] Code changes stats per turn, per thread, per git
- [ ] Projects and worktrees
  - [x] Show each thread's git branch and worktree
- [x] Interrupt with ESC
- [x] ESC enters navigation mode (j, k) for going up and down messages
  - [x] I enters insert mode
  - [x] e edits, f forks, r rolls back to the message under the cursor
  - [x] Go back to turns from before an armadad restart (needs per-turn checkpoints on disk)
- [x] Stop hardcoding context window
- [x] Duplicated skill discovery: the daemon's discover_skills and the UI's discover_local_skills contain the same code.
- [x] Two model lists: the UI shows default_model_catalog() until the daemon's list arrives. The Antigravity entries (Gemini 3 and 2.5) are the outdated placeholders the plan says to replace.
- [x] A running turn shows its messages between its steps (tool calls and thinking); once it ends, only the answer
  - [x] Ctrl+O hides the running turn's steps, or opens a finished turn's
  - [ ] Thinking from Codex (waits for [nanocode#1626](https://github.com/nanocodexyz/nanocode/issues/1626))
- [ ] ⌘+num for thread focusing
- [ ] shift tab to rotate between threads
- [x] Accent color: 20 presets or any hex code (`/accent`)
- [x] Zooming in and out ⌘+ and ⌘-
- [ ] Copy button for code blocks
- [ ] Display nice code blocks for important diffs (like AmpCode)
- [ ] Caffeinate

- [ ] ⌘+w closes & archives thread
- [x] Steering vs. queuing?
- [ ] Better subagent support
- [ ] Quick switcher shows waiting threads first
- [ ] Compaction shows UI feedback (maybe progress? Or just spinner)

[Nanocode]: https://github.com/nanocodexyz/nanocode
[Rune]: https://github.com/anomalyco/rune
