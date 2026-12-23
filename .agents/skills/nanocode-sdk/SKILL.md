---
name: nanocode-sdk
description: >-
  Guide for embedding nanocodexyz/nanocode in Rust (armadad / armada-core):
  runtime builders, multi-harness backends (Claude, Codex, Antigravity, Pi),
  GateLog SQLite durability, streaming AgentEvents, custom #[nanocode::tool]
  tools, Code Mode, MCP, Hands, and skill/AGENTS.md discovery.
---

# Nanocode SDK Skill (`nanocodexyz/nanocode`)

Pinned revision: `a6962dbb97247153f2f9ee490d364783ecc4a866` (`https://github.com/nanocodexyz/nanocode`).

## Look Up the API Before Reading Source

`scripts/nanocode-docs` answers "what does Nanocode offer for X, and how do I import it" from the API docs of the exact revision `Cargo.lock` pins. Use it before grepping `~/.cargo/git/checkouts/nanocode-*`: one query replaces a dozen greps and returns a few hundred lines at most.

```sh
S=.agents/skills/nanocode-sdk/scripts/nanocode-docs   # from the repo root; it works from any directory
$S search claude subscription          # items whose name, path or docs match every term
$S search snapshot --kind method --crate codex
$S show ClaudeSubscription             # signature, import path, source line, fields, methods, traits
$S show nanocode::claude               # a module: everything in it
$S show nanocode::codex::OpenAiAuth --full
```

- **`use:`** lines are paths through the `nanocode` facade, the crate `armadad` depends on. Prefer them. An item without one isn't reachable from `nanocode`, so using it means adding that `nanocode-*` crate as a dependency at the same `rev`.
- **`[hidden]`** marks public items Nanocode tags `#[doc(hidden)]` (e.g. `OpenAiAuthSnapshot::bearer`). They compile and work, but aren't promised as stable API.
- **`source:`** gives file and line in the pinned checkout. Read only that function or type there when you need behaviour, not just the signature. Nanocode has few doc comments, so signatures are often the whole answer.
- **Always current.** Every command first checks a stamp over `Cargo.lock`, every `Cargo.toml` (features change the API) and the toolchain. When one changes, the command rebuilds the docs before answering: about 30s the first time, a few seconds after. To build them ahead of time, run `$S build`.
- **Coverage:** public items, hidden ones included, from every Nanocode library crate in Armada's dependency graph on this platform, with Armada's features. Private code, and crates Armada doesn't build (e.g. `nanocode-computer`), aren't indexed. A search that finds nothing prints the checkout path to grep instead.
- **How it works:** `cargo doc --no-deps` with rustdoc's JSON output (`RUSTC_BOOTSTRAP=1`, so stable toolchains work too) for those crates, into `target/nanocode-docs/` (gitignored, separate from the main build). An index then follows every `pub use` and glob re-export, which records each item's import paths.

## Crate Composition

- **`nanocode`** (public facade): re-exports `Nanocode`, `NanocodeBuilder`, `Agent`, `AgentEvents`, `Tools`, `#[nanocode::tool]`, `Claude`, `ClaudeClient`, `ClaudeHarness`, `ClaudeModel`, `Codex`, `CodexHarness`, `OpenAi`, `Model`, `ModelSelection`, `HarnessFamily`, `Thinking`, `PromptRequest`, `ForkPoint`, `ForkRequest`, `Lineage`, `gates`, `durability`, `hand`, `mcp_events`, `subagents`, `pi`, `antigravity`.
- **`nanocode-home`**: `AgentHome`, `ProjectHome`, `resolve_skills`, `SkillSet`, `global_instructions`, `project_instructions_cached` (discovers `~/.nanocode/skills`, `~/.agents/skills`, and project `.agents/skills/*/SKILL.md` + `AGENTS.md`).
- **`nanocode-executor`**: async executor utilities used by Nanocode examples; note Nanocode works cleanly inside a standard Tokio runtime as well.

## Building a Multi-Harness Runtime

```rust
use nanocode::{
    Claude, ClaudeClient, ClaudeHarness, ClaudeModel, Codex, CodexHarness,
    Model, Nanocode, OpenAi, Thinking, Tools, gates,
};
use std::{path::Path, sync::Arc};

// Durable SQLite GateLog store under a directory (creates gates.sqlite)
let (store, logs) = gates::gate_sessions(
    gates::home_gates(Path::new("./.armada-data")).await?,
    // The default decoder must read every harness the runtime runs, or the others' subagents
    // fail (nanocode #1614): armadad uses `AnyExtract` (`extract.rs`).
    Arc::new(gates::ClaudeExtract::new(Vec::new())),
);
let store = nanocode::session_store(store)?;

// Custom Rust tools via #[nanocode::tool]
let tools = Tools::builder()
    .without_defaults() // omit to keep built-in workspace tools
    .tool(my_tool)
    .build()?;

let runtime = Nanocode::builder()
    .openai(CodexHarness::from(OpenAi::default()))
    .claude(ClaudeHarness::from(ClaudeClient::default()))
    .tools(tools)
    .without_cua()
    .runner_management(false)
    .durability(store.clone())
    .gate_turns(Arc::clone(logs.facts()))
    .thinking(Thinking::Low)
    .build_async()
    .await?;
```

### Custom Tools (`#[nanocode::tool]`)

```rust
#[nanocode::tool(description = "Send a message to another Armada thread")]
async fn send_to_thread(thread_id: String, message: String) -> std::io::Result<String> {
    Ok(format!("delivered to {thread_id}: {message}"))
}
```

## Tool Modes (Code Mode vs Native Tools)

- **Code mode** (default): Claude gets only `exec` + `wait`, and calls `Bash`/`Read`/`Edit`/`Write` from JavaScript inside `exec`. The system prompt gets `prompts/code_mode.md` ("Only exec and wait are top-level tools…").
- **Native**: `ClaudeHarness::direct_tools_for(|_| true)` (and `CodexHarness::direct_tools_for`) gives Claude Code-style top-level tools and no `exec`.
- **Mixed**: `Nanocode::builder().direct_code_tools([...])` keeps `exec` and also lists the named tools top-level. At the pinned revision this mode leans hard toward `exec`. The exec description still says "only `exec` and `wait` are top-level entrypoints" (`crates/runtime/tool-host/src/embedded/runtime.rs`, where `exec_spec_with` is passed `code_mode_only: true`). `exec` comes first and documents the same tools in full. Each top-level copy ends in an "exec tool declaration".
- `RuntimeBuilder::instructions` and `model_instructions` **replace** the whole system prompt, of Claude and of Codex, so they can't add a note to it. Armada adds to Codex's with `CodexHarness::configure(|b| Ok(b.additional_instructions(…)))`, and tells Claude in a developer notice before the prompt (`WeakAgent::append_developer_notice`, which skips what the last notice with that prefix said): `harnesses` and `brief` in `agents.rs`. A session keeps the system prompt it started with when it's reopened.
- To see exactly what a mode sends, run `cargo run -p armadad --example tool_contract -- <mode> /tmp/tc`. It captures the first Messages request (system blocks and tools in order) against a local stand-in server.

## Spawning, Resuming, and Streaming Turns

```rust
// Spawn a new durable session on a chosen backend/model
let (agent, mut events) = runtime
    .spawn()
    .backend::<Claude>()
    .model(ClaudeModel::Haiku55)
    .build()
    .await?;

// Or reopen an existing durable session by ID
let (agent, mut events) = runtime.open_session(&session_id).await?;

// Send a prompt with optional idempotent request_id
let turn = agent.prompt(PromptRequest::new(text).request_id(req_id)).await?;
let mut result = std::pin::pin!(turn.result());

// Drain AgentEvents concurrently until turn completes
// Key AgentEventKind variants:
//   - AssistantDelta (payload["text"], payload["item_id"], payload["model_call_index"])
//   - AssistantMessage (final message if not streamed)
//   - ReasoningSummaryDelta (payload["text"])
//   - ToolCall (payload["tool"]), ToolResult, ToolNotification, ToolInputDelta
//   - RunStarted, RunCompleted, RunFailed, RunError, RunSteered
// Always call `agent.flush().await?` after turns and `runtime.shutdown().await?` on exit.
```

## Durability & Architectural Notes

- **GateLog is linear append-only:** Each session is a single append-only log with periodic snapshots (no in-place tree branching). Implement **fork/handoff** by creating a new session seeded from a checkpoint/snapshot or handoff summary (`ForkRequest` / `ForkPoint` / `Lineage`).
- **`Agent::fork` stores its own turns** (nanocode #1613 fixed in #1616), so the forked `Agent` can be used directly; nothing is written until its first turn, so `ForkStore::save_checkpoint` keeps a checkpoint for restarts before then (`forks.rs`).
- **Credentials:** `OpenAi::default()` and `ClaudeClient::default()` use Nanocode's standard SDK credential discovery (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or saved Nanocode auth). Support a clean local/demo fallback in Armada when no API key is configured so the prototype runs immediately out of the box.
- **Hands & Tailscale:** `nanocode::hand` (`Hand::connect`, `Hand::listen`) and `HandTailscale` / `RemoteCodeModeHost` connect remote execution environments to the brain over WebSocket without requiring open inbound ports.
