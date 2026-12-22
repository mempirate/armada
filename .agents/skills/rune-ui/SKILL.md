---
name: rune-ui
description: >-
  Guide for building and headlessly verifying JARVIS's native GPU UI with
  anomalyco/rune and rune-kit. Activate whenever creating or editing Rune views,
  components, layout, state, keyboard shortcuts, or running headless PNG/tree checks.
---

# Rune UI Skill (`anomalyco/rune`)

Pinned revision: `0d3b016b85bc78ebecd6634d0bed019a9b364b83` (`https://github.com/anomalyco/rune`).
Requires Rust/Cargo >= 1.99 (`default-features = false` workspace inheritance); see `rust-toolchain.toml`.
Rune requires **zero `[patch.crates-io]` entries**; keep the exact same git URL and `rev` on every Rune dependency (`rune`, `rune-kit`, etc.).

## Core View & State Model

- **Plain Rust views:** `fn view(s: &S, cx: &mut Cx<S>) -> El` builds retained element trees using `col()`, `row()`, `el()`, `text()`, and `rune_kit::*`.
- **Keys:** Put explicit `.key("...")` on interactive, animated, or list elements so retained identity persists across commits.
- **Queued handlers:** `.on_press(|s: &mut S| ...)`, `.on_press(|s: &mut S, tx: &mut Tx| ...)`, `.on_edit(|s: &mut S| &mut s.field)`, `.on_submit(|s: &mut S, tx: &mut Tx| ...)`.
- **Background work & waking the UI:**
  - Never run blocking network or file I/O on the UI thread during `view`, input, or animation passes.
  - Wire `AppSpec.setup` (captures `Waker`) + `AppSpec.poll` (returns `true` **only** when visible state changed; idle windows must draw nothing), or push updates from background threads via `AppHandle::update` / `AppHandle::update_if`.
  - Defer non-visual startup work (daemon connection, loading history) to `App::on_ready`; use `tx.instant()` for initial post-launch hydration so frame 1 stays still.
  - Call `rune::prewarm_gpu()` at the start of `main()` on macOS for fast window startup.

## Layout & Alignment Traps

- Every element defaults to `display: flex`, `position: relative`, `flex-shrink: 0`, `box-sizing: border-box` (`col()` is column; `row()` / `el()` / `text()` are row).
- **Scrolling inside flex columns:** `.grow(1.0)` sets `flex-basis: 0`. Bound an ancestor's height (`.h_full()` or `.h(...)`) and put `.min_h(0.0)` on every intermediate flex column above a `.scroll(...)` viewport.
- **Flex shrink is OFF by default:** add `.shrink()`, `.grow(..)`, or `.truncate()` on items that should fit inside narrow rows/columns.
- **Text wrapping:** `text(...)` stays single-line until `.wrap()` is set.
- **Centering:** `.items_center()` / `.center_y()` maps to CSS `align-items: center` (cross axis — vertical in `row()`, **horizontal** in `col()`). Use `.justify_center()` for main axis or `.center()` for both.
- **Borders** paint inside the box with `0 pt` layout width unless `.border_layout()` is set.

## Key `rune-kit` Primitives Used by JARVIS

- **Theme / tokens:** `let k = Kit::neutral(cx.system_dark());` (or `Kit::from_palette(PaletteSeed { bg, fg, accent })`).
- **Overlays:** Pass `&mut layer: Vec<El>` to overlay builders (`Select`, `Popover`, `Menu`, `Dialog`) via `.build(&k, &mut layer)` and wrap the root view in `rune_kit::root(body, layer)`.
- **App shell (`rune_kit::shell`):** `SplitView`, `Sidebar`, `SidebarRow` (`RowStatus::Busy | Attention | Unread`), `SidebarToggle`, `SidebarPeek`, `Toolbar`, `Page`, `PaneState`.
- **Chat & content:**
  - `TextArea` wraps `rune::TextEdit` and defaults to **submit on plain Return** (`Shift+Return` inserts `\n`)—ideal for chat composers. Document editors opt in with `.return_inserts_newline(true)`.
  - `Markdown::new` (feature `markdown`) renders streaming-friendly CommonMark + GFM tables + syntax highlighting (`syntax`) + Mermaid diagrams (`mermaid`).
  - `DiffView` (`rune_kit::diff`) renders unified/split diffs with inline annotations.
  - `rune-kit-core` also provides `node-graph` and `zoom-pan` features for canvas views.

## Live Reload (`rune dev`)

`crates/jarvis-ui` is set up for Rune's guarded hot patching: `[features] hot = ["rune/hot"]` in its `Cargo.toml` and `rune.toml` (`[dev] patch = ["src/**/*.rs"]`). Keep both when editing those files.

One-time setup (match `--rev` to the pinned Rune revision above; `dx` must be exactly `0.7.10`):

```sh
cargo install --locked --git https://github.com/anomalyco/rune --rev <pinned rev> rune-cli
cargo binstall -y --root ~/.local/share/rune-dx dioxus-cli@0.7.10
```

Run from `crates/jarvis-ui`:

```sh
RUNE_DX=~/.local/share/rune-dx/bin/dx rune dev --mode hot
```

- Function-body edits (`view` code, text, styling, handlers) patch into the running window and keep app state.
- Changes to types, state structs, function signatures, statics, imports, or startup code trigger an automatic rebuild and relaunch (state is lost); the log prints `restart needed: <file> (...)`.
- `rune doctor` checks the toolchain, `dx`, the `hot` feature, and pins. Without `dx`, `rune dev` falls back to watch-and-restart (`--mode restart`).
- Only one `rune dev` can run at a time: it binds devserver port `18745`. Stop any earlier session first (or pass `--port`).
- `rune dev` is for interactive work; agents should still verify with the headless loop below.

## Headless Verification Loop (Always Use After UI Changes)

Every debug Rune binary automatically supports headless rendering and tree inspection with no display server:

```sh
# 1. Render a PNG snapshot at 2x scale after settling springs
# (`--scene demo` loads the demo threads; without a scene the app waits for jarvisd)
target/debug/jarvis-ui --snap /tmp/jarvis-ui.png --settle --size 1120x720 --scale 2 --scene demo

# 2. Dump layout rects, styles, and accessibility tree
target/debug/jarvis-ui --tree /tmp/jarvis-ui-tree.json --settle --size 1120x720 --scene demo

# 3. Replay scripted input (always focus before `type` via `tap` or `focus_key`)
target/debug/jarvis-ui --script scripts/demo.json --snap /tmp/after.png --settle

# 4. In-process headless unit tests via `rune::Runtime`
cargo test -p jarvis-ui
```

After rendering a `--snap` PNG, inspect it with `read_file` to verify spacing, alignment, text contrast, truncation, and scrollbounds visually.
