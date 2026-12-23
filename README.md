# Armada

Armada is a customizable agent harness built on top of Nanocode, with a [Rune] GUI.

## Features
- [ ] Skills, MCP and other context additions such as code mode
- [ ] Web search APIs
- [ ] Cross-model, cross-harness
- [ ] Threads and inter-thread communication
- [ ] Canvas conversations
- [ ] Fork (handoff) and rollback
- [ ] Remote access over Tailscale
- [ ] Shareable MD artifacts with comment support
- [ ] Remote sandboxes similar to Orbs
- [ ] ACP to connect to IDEs and natively communicate over the code
- [ ] Cron jobs and triggers
- [ ] Keyboard-focused navigation


Other:
- [x] Usage limits stats
- [ ] Code changes stats per turn, per thread, per git
- [ ] Projects and worktrees
- [x] Interrupt with ESC
- [x] ESC enters navigation mode (j, k) for going up and down messages
  - [x] I enters insert mode
  - [x] e edits, f forks, r rolls back to the message under the cursor
  - [x] Go back to turns from before an armadad restart (needs per-turn checkpoints on disk)
- [x] Stop hardcoding context window
- [x] Duplicated skill discovery: the daemon's discover_skills and the UI's discover_local_skills contain the same code.
- [x] Two model lists: the UI shows default_model_catalog() until the daemon's list arrives. The Antigravity entries (Gemini 3 and 2.5) are the outdated placeholders the plan says to replace.
- [x] CTRL+O toggle thinking and tool blocks
- [ ] ⌘+num for thread focusing
- [ ] shift tab to rotate between threads
- [x] Zooming in and out ⌘+ and ⌘-
- [ ] Display nice code blocks for important diffs

- [ ] ⌘+w closes & archives thread
- [x] Steering vs. queuing?
- [ ] Better subagent support
