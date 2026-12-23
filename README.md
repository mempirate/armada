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

[Nanocode]: https://github.com/nanocodexyz/nanocode
[Rune]: https://github.com/anomalyco/rune
