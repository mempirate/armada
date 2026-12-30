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

### Line counts

Each reply shows the net line changes in files that the agent or its subagents edited
successfully. The sidebar adds up the visible counts. Armada hides counts for turns that
overlap another thread in the same workspace. Files changed only by shell commands or
external editors still appear among the unstaged changes in the branch header.

## Running it

```sh
cargo run --release -p armadad               # listens on 127.0.0.1:7742 (ARMADA_ADDR)
cargo run --release -p armada-ui -- ~/my/repo  # opens a workspace; default: this folder
```

Sign in to the agents you want first. Claude and Codex use Nanocode's saved login or
`ANTHROPIC_API_KEY` and `OPENAI_API_KEY`. Antigravity needs its `agy` command on the `PATH`.

### OpenRouter

To run models from [OpenRouter], list them in `$ARMADA_HOME/openrouter.json` and start `armadad`
with `OPENROUTER_API_KEY` set. They show up under Codex with the OpenRouter mark, as they run in
its harness, and display the key's OpenRouter spend cap (when configured) instead of ChatGPT's
subscription limits.

```json
{
  "base_url": "https://eu.openrouter.ai/api/v1",
  "models": [
    {
      "id": "deepseek/deepseek-v4.1-flash-1214",
      "provider": { "sort": "throughput", "quantizations": ["fp8"], "data_collection": "deny" }
    },
    { "id": "google/gemini-4-neon" },
    { "id": "anthropic/claude-opus-5.6" },
    { "id": "openai/gpt-6.3-astra" }
  ]
}
```

- `base_url` defaults to `https://openrouter.ai/api/v1`.
- `provider` is optional, and takes any of OpenRouter's [routing preferences]. Every request for
  the model carries them.
- `armadad` reads the file when it starts.
- Web search in these threads uses your OpenAI login.

[AGENTS.md](AGENTS.md) has the commands for development, tests and UI snapshots.

[Nanocode]: https://github.com/nanocodexyz/nanocode
[Rune]: https://github.com/anomalyco/rune
[OpenRouter]: https://openrouter.ai
[routing preferences]: https://openrouter.ai/docs/guides/routing/provider-selection
