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
  - [x] Outside it, Enter goes to the composer from anywhere in a thread
  - [x] e edits, f forks, r rolls back to the message under the cursor
  - [x] Go back to turns from before an armadad restart (needs per-turn checkpoints on disk)
- [x] Stop hardcoding context window
- [x] Inspect context (`/context`, or click the context ring): what fills it, and cache hits per model call
  - [ ] What Codex's context is made of (its totals and cache hits work)
- [x] Duplicated skill discovery: the daemon's discover_skills and the UI's discover_local_skills contain the same code.
- [x] Two model lists: the UI shows default_model_catalog() until the daemon's list arrives. The Antigravity entries (Gemini 3 and 2.5) are the outdated placeholders the plan says to replace.
- [x] A running turn shows its messages between its steps (tool calls and thinking); once it ends, only the answer
  - [x] Ctrl+O hides the running turn's steps, or opens a finished turn's
  - [ ] Thinking from Codex (waits for [nanocode#1626](https://github.com/nanocodexyz/nanocode/issues/1626))
- [ ] ⌘+num for thread focusing
- [ ] shift tab to rotate between threads
- [x] Accent color: 20 presets or any hex code (`/accent`)
- [x] Zooming in and out ⌘+ and ⌘-
- [x] Toggling the left and right sidebars with ⌘[ and ⌘]
- [ ] Copy button for code blocks
- [ ] Display nice code blocks for important diffs (like AmpCode)
- [ ] Caffeinate

- [ ] ⌘+w closes & archives thread
- [x] Steering vs. queuing?
- [ ] Better subagent support
- [ ] Quick switcher shows waiting threads first
- [ ] Compaction shows UI feedback (maybe progress? Or just spinner)
