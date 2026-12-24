# Armada

Armada is a customizable, multi-harness agent workspace built in Rust on top of `nanocode` (`nanocodexyz/nanocode`) with a native GPU UI built on `rune` (`anomalyco/rune`).

## Workspace Layout

- `crates/armada-proto`: Shared wire protocol types between `armadad` and clients (`armada-ui`, future ACP/Tailscale/web clients).
- `crates/armadad`: Headless agent runner, not tied to one workspace: owns a Nanocode runtime per workspace, the SQLite GateLog (`$ARMADA_HOME/gates.sqlite`), the thread registry (`$ARMADA_HOME/threads.json`), and a JSON-lines TCP API. OpenRouter models come from `$ARMADA_HOME/openrouter.json` (see the README). `ARMADA_HOME` defaults to `~/.armada`; set `ARMADA_HOME=.armada` to keep sessions from a per-repo store.
- `crates/armada-ui`: Native GPU desktop app built on `rune` + `rune-kit`. It only shows what `armadad` sends and never makes up threads or replies; without armadad it says so and keeps the draft. Its own settings (the accent color) are in `$ARMADA_HOME/ui.json`. It opens its first argument, `$ARMADA_WORKSPACE`, or its working directory as a workspace on connect. Demo data exists only for headless scenes (`--scene demo`) and tests.

## Local Skills

Read the project skills before touching the corresponding subsystem:
- `.agents/skills/rune-ui/SKILL.md` — Rune layout rules, `rune-kit` patterns, `rune dev` live reload, and headless `--snap`/`--tree` verification.
- `.agents/skills/nanocode-sdk/SKILL.md` — Nanocode runtime builders, GateLog durability, multi-harness backends, and event streaming. Look up Nanocode's API with `.agents/skills/nanocode-sdk/scripts/nanocode-docs search|show …` (docs of the pinned revision, rebuilt when it changes) before grepping its source.

## Commands

- `cargo check --workspace`
- `cargo test --workspace`
- Live-reloading UI (setup in the `rune-ui` skill), from `crates/armada-ui`:
  `RUNE_DX=~/.local/share/rune-dx/bin/dx rune dev --mode hot`
- Headless UI verification:
  `cargo run -p armada-ui -- --snap /tmp/armada-ui.png --settle --size 1120x720 --scale 2 --scene demo`
  `cargo run -p armada-ui -- --tree /tmp/armada-ui-tree.json --settle --size 1120x720 --scene demo`
  Without `--scene` the app shows its "Connecting to armadad…" state; `--list-scenes` lists the others (`streaming`, `workspace`, `models`, …).

## Git

- When asked to commit, commit straight to `main`. Don't create a branch unless asked to.
