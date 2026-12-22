# JARVIS

JARVIS is a customizable, multi-harness agent workspace built in Rust on top of `nanocode` (`nanocodexyz/nanocode`) with a native GPU UI built on `rune` (`anomalyco/rune`).

## Workspace Layout

- `crates/jarvis-proto`: Shared wire protocol types between `jarvisd` and clients (`jarvis-ui`, future ACP/Tailscale/web clients).
- `crates/jarvisd`: Headless agent runner, not tied to one workspace: owns a Nanocode runtime per workspace, the SQLite GateLog (`$JARVIS_HOME/gates.sqlite`), the thread registry (`$JARVIS_HOME/threads.json`), and a JSON-lines TCP API. `JARVIS_HOME` defaults to `~/.jarvis`; set `JARVIS_HOME=.jarvis` to keep sessions from the old per-repo store.
- `crates/jarvis-ui`: Native GPU desktop app built on `rune` + `rune-kit`. It only shows what `jarvisd` sends and never makes up threads or replies; without jarvisd it says so and keeps the draft. It opens its first argument, `$JARVIS_WORKSPACE`, or its working directory as a workspace on connect. Demo data exists only for headless scenes (`--scene demo`) and tests.

## Local Skills

Read the project skills before touching the corresponding subsystem:
- `.agents/skills/rune-ui/SKILL.md` — Rune layout rules, `rune-kit` patterns, `rune dev` live reload, and headless `--snap`/`--tree` verification.
- `.agents/skills/nanocode-sdk/SKILL.md` — Nanocode runtime builders, GateLog durability, multi-harness backends, and event streaming. Look up Nanocode's API with `.agents/skills/nanocode-sdk/scripts/nanocode-docs search|show …` (docs of the pinned revision, rebuilt when it changes) before grepping its source.

## Commands

- `cargo check --workspace`
- `cargo test --workspace`
- Live-reloading UI (setup in the `rune-ui` skill), from `crates/jarvis-ui`:
  `RUNE_DX=~/.local/share/rune-dx/bin/dx rune dev --mode hot`
- Headless UI verification:
  `cargo run -p jarvis-ui -- --snap /tmp/jarvis-ui.png --settle --size 1120x720 --scale 2 --scene demo`
  `cargo run -p jarvis-ui -- --tree /tmp/jarvis-ui-tree.json --settle --size 1120x720 --scene demo`
  Without `--scene` the app shows its "Connecting to jarvisd…" state; `--list-scenes` lists the others (`streaming`, `workspace`, `models`, …).
