//! Demo data for headless snapshots (`--scene demo`) and tests: threads in one workspace,
//! a small model catalog, and a finished and a streaming assistant turn built from parts.
//! The live app starts empty and shows only what armadad sends.

use armada_proto::{
    Branch, BranchUpstream, CallUse, ChatMessage, ContextItem, ContextKind, ContextPart,
    ContextReport, EffortLevel, FileChange, HarnessKind, LineChanges, MessagePart, MessageRole,
    ModelEntry, ModelProvider, QueuedPrompt, SkillSummary, Subagent, SubagentState, ThreadRef,
    ThreadSnapshot, ThreadStatus, TokenUse, ToolKind, ToolPart, ToolState, TurnChanges, TurnSpeed,
    Unstaged, UsageGroup, UsageLimits, UsageWindow, WorkspaceSummary, unix_now,
};

use crate::{ActiveOverlay, AppState, ConnectionState};

pub(crate) const WORKSPACE: &str = "/src/armada";
/// A second workspace, with a thread of its own.
pub(crate) const SCRATCH: &str = "/src/scratch";

/// The app as the `demo` scene and the tests see it: three threads, nothing connected.
pub(crate) fn state() -> AppState {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    let now = unix_now();
    let thread = |id: &str, title: &str, harness, model: &str, effort, messages, created_at| {
        ThreadSnapshot {
            id: id.into(),
            title: title.into(),
            workspace: WORKSPACE.into(),
            harness,
            model: model.into(),
            effort,
            nanocode_session_id: None,
            status: ThreadStatus::Idle,
            messages,
            queued: Vec::new(),
            created_at: Some(created_at),
            context_tokens: None,
            archived: false,
            seen_at: None,
            subagents: Vec::new(),
            parent: None,
        }
    };
    let said = |id: &str, harness, model: &str, at, content: &str| ChatMessage {
        harness: Some(harness),
        model: Some(model.into()),
        sent_at: Some(at),
        ..ChatMessage::new(id.into(), MessageRole::Assistant, content.into())
    };
    let tour = ChatMessage {
        sent_at: Some(now),
        ..ChatMessage::new(
            "msg-1".into(),
            MessageRole::User,
            "Give me a tour of the Armada stack, and fix the stale daemon port in the README \
             while you're at it."
                .into(),
        )
    };
    let threads = vec![
        thread(
            "thread-1",
            "Armada Prototype",
            HarnessKind::Claude,
            "claude-opus-5-5",
            EffortLevel::Medium,
            vec![tour, finished_turn()],
            now - 2 * MINUTE,
        ),
        thread(
            "thread-2",
            "Canvas & ACP Architecture",
            HarnessKind::Codex,
            "gpt-6.2-astra",
            EffortLevel::Medium,
            vec![said(
                "msg-5",
                HarnessKind::Codex,
                "gpt-6.2-astra",
                now - 3 * HOUR,
                concat!(
                    "Next milestones planned on top of this shell:\n\n",
                    "1. **Canvas conversations** via `rune-kit-core` (`node-graph` + `zoom-pan`).\n",
                    "2. **ACP IDE bridge** via the official `agent-client-protocol` Rust crate.\n",
                    "3. **Remote sandboxes & Tailscale** via `armadad` + Nanocode **Hands**."
                ),
            )],
            now - 3 * HOUR,
        ),
        thread(
            "thread-3",
            "Tailscale Remote Hands",
            HarnessKind::Codex,
            "gpt-6.3-astra",
            EffortLevel::High,
            vec![said(
                "msg-6",
                HarnessKind::Codex,
                "gpt-6.3-astra",
                now - 2 * DAY,
                "Pair remote laptops and Orbs-style sandboxes over outbound WebSockets or Tailscale.",
            )],
            now - 2 * DAY,
        ),
        thread(
            "thread-4",
            "Clipboard image paste",
            HarnessKind::Claude,
            "claude-sonnet-5-5",
            EffortLevel::Medium,
            vec![said(
                "msg-7",
                HarnessKind::Claude,
                "claude-sonnet-5-5",
                now - 5 * DAY,
                "Pasting an image now attaches it to the draft as a PNG.",
            )],
            now - 5 * DAY,
        ),
        ThreadSnapshot {
            archived: true,
            ..thread(
                "thread-5",
                "Old onboarding notes",
                HarnessKind::Codex,
                "gpt-6.2-astra",
                EffortLevel::Low,
                vec![said(
                    "msg-8",
                    HarnessKind::Codex,
                    "gpt-6.2-astra",
                    now - 9 * DAY,
                    "The onboarding doc is in `docs/onboarding.md`.",
                )],
                now - 9 * DAY,
            )
        },
        ThreadSnapshot {
            workspace: SCRATCH.into(),
            ..thread(
                "thread-6",
                "GPU text shaping spike",
                HarnessKind::Claude,
                "claude-opus-5-5",
                EffortLevel::High,
                vec![said(
                    "msg-9",
                    HarnessKind::Claude,
                    "claude-opus-5-5",
                    now - 20 * MINUTE,
                    "## Result\n\nShaping 10k glyphs takes **1.8 ms** with the cached atlas.",
                )],
                now - 20 * MINUTE,
            )
        },
    ];
    // Thread 2's reply came after the user last looked: it waits on them.
    let mut threads = threads;
    threads[1].seen_at = Some(now - 4 * HOUR);
    for thread in &mut threads[2..] {
        thread.seen_at = Some(now);
    }
    let skill = |name: &str| SkillSummary {
        name: name.into(),
        scope: "project".into(),
        path: format!(".agents/skills/{name}/SKILL.md"),
    };
    AppState {
        connection: ConnectionState::Demo,
        selected_thread: "thread-1".into(),
        threads,
        models: models(),
        workspaces: vec![
            WorkspaceSummary {
                path: WORKSPACE.into(),
                skills: vec![skill("rune-ui"), skill("nanocode-sdk")],
                worktree: None,
                branch: Some("main".into()),
                unstaged: Some(unstaged()),
            },
            WorkspaceSummary {
                path: SCRATCH.into(),
                skills: Vec::new(),
                worktree: None,
                branch: None,
                unstaged: None,
            },
        ],
        active_workspace: Some(WORKSPACE.into()),
        usage: usage(now),
        ..AppState::new()
    }
}

pub(crate) fn branches() -> Vec<Branch> {
    let branch = |name: &str, checkout: Option<&str>, upstream: Option<BranchUpstream>| Branch {
        name: name.into(),
        checkout: checkout.map(str::to_owned),
        upstream,
    };
    vec![
        branch(
            "main",
            Some(WORKSPACE),
            Some(BranchUpstream {
                name: "origin/main".into(),
                ahead: 0,
                behind: 0,
                gone: false,
            }),
        ),
        branch(
            "feat/git",
            None,
            Some(BranchUpstream {
                name: "origin/feat/git".into(),
                ahead: 0,
                behind: 2,
                gone: false,
            }),
        ),
        branch(
            "fix-login",
            Some("/home/you/.armada/worktrees/armada-fix-login"),
            None,
        ),
    ]
}

fn unstaged() -> Unstaged {
    let file = |path: &str, added, removed, new| FileChange {
        path: path.into(),
        lines: LineChanges { added, removed },
        new,
    };
    Unstaged {
        lines: LineChanges {
            added: 41,
            removed: 6,
        },
        count: 3,
        files: vec![
            file("README.md", 3, 3, false),
            file("crates/armadad/src/lib.rs", 38, 3, false),
            file("crates/armadad/src/git.rs", 0, 0, true),
        ],
    }
}

/// Subscription usage limits as armadad reports them.
fn usage(now: u64) -> Vec<UsageLimits> {
    const HOUR: u64 = 3_600;
    let group = |name: &str, model: &str| {
        Some(UsageGroup {
            name: name.into(),
            models: vec![model.into()],
        })
    };
    let window = |label: &str, name: &str, used_percent, resets_in| UsageWindow {
        label: label.into(),
        name: name.into(),
        used_percent,
        resets_at: Some(now + resets_in),
        group: None,
    };
    let (gemini, claude) = (
        group("Gemini Models", "Gemini Neon"),
        group("Claude and GPT models", "Claude Opus 5.5"),
    );
    vec![
        UsageLimits {
            harness: HarnessKind::Claude,
            provider: ModelProvider::Native,
            plan: None,
            windows: vec![
                window("5h", "5-hour limit", 42, 2 * HOUR + 14 * 60),
                window("Week", "Weekly limit", 78, 3 * 24 * HOUR + 5 * HOUR),
            ],
            fetched_at: now,
        },
        UsageLimits {
            harness: HarnessKind::Codex,
            provider: ModelProvider::Native,
            plan: Some("plus".into()),
            windows: vec![
                window("5h", "5-hour limit", 6, 4 * HOUR),
                window("Week", "Weekly limit", 23, 4 * 24 * HOUR),
            ],
            fetched_at: now,
        },
        UsageLimits {
            harness: HarnessKind::Antigravity,
            provider: ModelProvider::Native,
            plan: None,
            windows: vec![
                UsageWindow {
                    group: gemini.clone(),
                    ..window("5h", "5-hour limit", 3, 3 * HOUR)
                },
                UsageWindow {
                    group: gemini,
                    ..window("Week", "Weekly limit", 13, 44 * HOUR)
                },
                UsageWindow {
                    group: claude,
                    ..window("5h", "5-hour limit", 91, HOUR)
                },
            ],
            fetched_at: now,
        },
    ]
}

/// Prompts waiting behind the `streaming` scene's turn.
pub(crate) fn queued() -> Vec<QueuedPrompt> {
    let prompt = |id: &str, text: &str| QueuedPrompt {
        from: None,
        id: id.into(),
        text: text.into(),
        attachments: Vec::new(),
        steering: false,
    };
    vec![
        prompt("queued-1", "Then update the README with the new commands"),
        prompt("queued-2", "And open a draft PR when it's green"),
    ]
}

/// A prompt sent into the `streaming` scene's turn, which the agent hasn't read yet.
pub(crate) fn steering() -> QueuedPrompt {
    QueuedPrompt {
        from: None,
        id: "steer-1".into(),
        text: "Keep the old flag working too".into(),
        attachments: Vec::new(),
        steering: true,
    }
}

/// A few models of each harness, shaped like armadad's catalog.
pub(crate) fn models() -> Vec<ModelEntry> {
    use EffortLevel::{High, Low, Max, Medium, None, Xhigh};
    let entry =
        |harness, id: &str, name: &str, efforts: &[EffortLevel], default_effort| ModelEntry {
            harness,
            provider: ModelProvider::Native,
            id: id.into(),
            name: name.into(),
            detail: "thinking low/medium/high".into(),
            context_window: 200_000,
            efforts: efforts.to_vec(),
            default_effort,
        };
    let claude = &[Low, Medium, High, Xhigh, Max];
    let codex = &[Low, Medium, High, Xhigh];
    let mut models = vec![
        entry(
            HarnessKind::Claude,
            "claude-opus-5-5",
            "Opus 5.5",
            claude,
            Medium,
        ),
        entry(
            HarnessKind::Claude,
            "claude-sonnet-5-5",
            "Sonnet 5.5",
            claude,
            Medium,
        ),
        entry(
            HarnessKind::Claude,
            "claude-haiku-4-5",
            "Haiku 4.5",
            &[None],
            None,
        ),
        entry(
            HarnessKind::Codex,
            "gpt-6.2-astra",
            "GPT-6.2 Astra",
            codex,
            Medium,
        ),
        entry(
            HarnessKind::Codex,
            "gpt-6.3-astra",
            "GPT-6.3 Astra",
            codex,
            Medium,
        ),
    ];
    for (id, name) in [
        ("gemini-4-neon", "Gemini Neon"),
        ("claude-opus-5-5", "Claude Opus 5.5"),
    ] {
        models.push(entry(HarnessKind::Antigravity, id, name, codex, High));
    }
    if HarnessKind::LocalEcho.is_enabled() {
        models.push(entry(
            HarnessKind::LocalEcho,
            "local-echo",
            "Local Echo",
            &[None, Low, Medium, High],
            Medium,
        ));
    }
    models
}

fn tool(
    kind: ToolKind,
    (tool, title): (&str, &str),
    subject: &str,
    state: ToolState,
    duration_ms: Option<u64>,
    output: &str,
) -> MessagePart {
    MessagePart::Tool(ToolPart {
        call_id: format!("call-{tool}-{}", subject.len()),
        tool: tool.into(),
        kind,
        title: title.into(),
        subject: subject.into(),
        state,
        duration_ms,
        output: (!output.is_empty()).then(|| output.into()),
        approval: None,
        artifact_id: None,
    })
}

fn assistant(
    id: &str,
    parts: Vec<MessagePart>,
    streaming: bool,
    duration_ms: Option<u64>,
) -> ChatMessage {
    let content = parts
        .iter()
        .filter_map(|p| match p {
            MessagePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    ChatMessage {
        harness: Some(HarnessKind::Claude),
        model: Some("claude-opus-5-5".into()),
        streaming,
        sent_at: Some(unix_now()),
        parts,
        duration_ms,
        ..ChatMessage::new(id.into(), MessageRole::Assistant, content)
    }
}

fn text(s: &str) -> MessagePart {
    MessagePart::Text { text: s.into() }
}

fn reasoning(s: &str) -> MessagePart {
    MessagePart::Reasoning { text: s.into() }
}

const READ: (&str, &str) = ("Read", "Read");
const SHELL: (&str, &str) = ("Bash", "Shell");
const OK: ToolState = ToolState::Completed;

/// The prototype thread's answer: exploration, a build, an edit, a subagent and a failed fetch
/// folded around a final Markdown answer.
pub(crate) fn finished_turn() -> ChatMessage {
    let parts = vec![
        reasoning(
            "**Mapping the workspace**\n\nThe user wants a tour of the stack and a README fix. \
             I'll read the manifest and crate entry points, find the daemon's bind address, then \
             make sure everything still builds.",
        ),
        text("Let me look at the workspace layout first."),
        tool(
            ToolKind::Read,
            READ,
            "Cargo.toml",
            OK,
            Some(12),
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"",
        ),
        tool(
            ToolKind::Read,
            READ,
            "crates/armadad/src/main.rs",
            OK,
            Some(9),
            "",
        ),
        tool(
            ToolKind::Read,
            READ,
            "crates/armada-proto/src/lib.rs",
            OK,
            Some(14),
            "",
        ),
        tool(
            ToolKind::Search,
            ("Grep", "Search"),
            "DEFAULT_ADDR in crates/",
            OK,
            Some(41),
            "crates/armadad/src/main.rs:18:const DEFAULT_ADDR: &str = \"127.0.0.1:7878\";\ncrates/armada-ui/src/main.rs:44:const DEFAULT_ADDR: &str = \"127.0.0.1:7878\";",
        ),
        text("The README still says port 4000; the daemon binds 7878. Fixing that, then building."),
        tool(
            ToolKind::Edit,
            ("Edit", "Edit"),
            "README.md",
            OK,
            Some(6),
            "",
        ),
        tool(
            ToolKind::Shell,
            SHELL,
            "cargo check --workspace",
            OK,
            Some(8_400),
            "    Checking armada-proto v0.1.0 (crates/armada-proto)\n    Checking armadad v0.1.0 (crates/armadad)\n    Checking armada-ui v0.1.0 (crates/armada-ui)\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 8.37s",
        ),
        tool(
            ToolKind::Subagent,
            ("Task", "Explore"),
            "Survey how armadad persists threads in SQLite",
            OK,
            Some(21_300),
            "Threads live in the GateLog; armadad rebuilds its registry from it on start.",
        ),
        tool(
            ToolKind::Fetch,
            ("WebFetch", "Fetch"),
            "https://docs.rs/nanocode/latest/nanocode/",
            ToolState::Failed,
            Some(30_000),
            "error sending request: operation timed out after 30s",
        ),
        text(
            "Here's the active **Armada** stack:\n\n\
             - **armada-proto**: wire types shared by the daemon and every client.\n\
             - **armadad**: owns the Nanocode runtimes, persists threads in a SQLite GateLog and \
             streams events over local HTTP/SSE.\n\
             - **armada-ui**: this native Rune app; it renders the daemon's snapshots and deltas.\n\n\
             I also fixed the daemon port in [README.md](README.md) (4000 → `7878`) and the workspace \
             still builds. I couldn't reach [docs.rs](https://docs.rs/nanocode/latest/nanocode/), so \
             the Nanocode links are unchecked.",
        ),
    ];
    ChatMessage {
        speed: Some(TurnSpeed {
            first_ms: Some(1_200),
            calls: 9,
            output: 2_410,
            model_ms: 24_800,
            timed_calls: 9,
            waits_ms: 7_200,
        }),
        changes: Some(TurnChanges {
            lines: LineChanges {
                added: 3,
                removed: 3,
            },
            shared: false,
            paths: ["README.md".into()].into(),
        }),
        ..assistant("msg-2", parts, false, Some(48_200))
    }
}

/// The user prompt and the in-flight answer of the `streaming` scene.
pub(crate) fn streaming_turn() -> [ChatMessage; 2] {
    let prompt = ChatMessage {
        sent_at: Some(unix_now()),
        ..ChatMessage::new(
            "msg-3".into(),
            MessageRole::User,
            "Run the test suite and summarise any failures.".into(),
        )
    };
    let parts = vec![
        reasoning("I'll run the whole workspace's tests and read any failures."),
        tool(ToolKind::Read, READ, "AGENTS.md", OK, Some(8), ""),
        tool(
            ToolKind::Shell,
            SHELL,
            "cargo test --workspace",
            ToolState::Running,
            None,
            "   Compiling armada-proto v0.1.0\n   Compiling armadad v0.1.0",
        ),
    ];
    // Started 14 seconds ago, so the status line's clock shows a running time.
    let answer = ChatMessage {
        sent_at: Some(unix_now() - 14),
        speed: Some(TurnSpeed {
            first_ms: Some(900),
            calls: 2,
            output: 310,
            model_ms: 3_400,
            timed_calls: 2,
            waits_ms: 1_400,
        }),
        ..assistant("msg-4", parts, true, None)
    };
    [prompt, answer]
}

/// The `thinking` and `steps-hidden` scenes: a turn that thinks and says what it does between
/// its tool calls, and read a steer.
pub(crate) fn with_thinking(s: &mut AppState) {
    *s = state();
    let [prompt, mut first] = streaming_turn();
    first.parts = vec![
        reasoning(
            "I'll run the whole workspace's tests and read any failures. `AGENTS.md` may name \
             the command to use, so that comes first.\n\nFailures come with a lot of compiler \
             output, so I'll look at the summary of each crate and only then at single tests.",
        ),
        text("I'll start with the whole suite, then look at each failure."),
        tool(ToolKind::Read, READ, "AGENTS.md", OK, Some(8), ""),
        tool(
            ToolKind::Shell,
            SHELL,
            "cargo test --workspace",
            OK,
            Some(41_000),
            "test result: FAILED. 211 passed; 1 failed",
        ),
    ];
    first.streaming = false;
    let steer = ChatMessage {
        sent_at: Some(unix_now()),
        steered: true,
        ..ChatMessage::new(
            "msg-5".into(),
            MessageRole::User,
            "Keep the old flag working too".into(),
        )
    };
    let parts = vec![
        reasoning(
            "One test fails, in `cli`: it still passes `--port`, which the last change renamed. \
             The user wants the old flag kept, so an alias fixes both.",
        ),
        text("One failure: the CLI test still uses `--port`. I'll keep it as an alias."),
        tool(
            ToolKind::Shell,
            SHELL,
            "cargo test cli",
            ToolState::Running,
            None,
            "   Compiling armadad v0.1.0",
        ),
    ];
    let rest = ChatMessage {
        sent_at: Some(unix_now() - 14),
        ..assistant("msg-6", parts, true, None)
    };
    let thread = &mut s.threads[0];
    thread.messages.extend([prompt, first, steer, rest]);
    thread.status = ThreadStatus::Busy;
}

/// The `approval` scene: a turn that waits for the user to allow a command.
pub(crate) fn with_approval(s: &mut AppState) {
    *s = state();
    let [prompt, mut reply] = streaming_turn();
    reply.harness = Some(HarnessKind::Antigravity);
    let command = "cargo test --workspace && rm -rf target/debug/incremental";
    let part = tool(
        ToolKind::Shell,
        SHELL,
        command,
        ToolState::Waiting,
        None,
        "",
    );
    reply.parts.truncate(2);
    reply.parts.push(asking(part, command));
    let thread = &mut s.threads[0];
    thread.messages.extend([prompt, reply]);
    thread.status = ThreadStatus::Busy;
}

/// The `context` scenes: the inspector on a thread that was compacted once.
pub(crate) fn with_context(s: &mut AppState) {
    *s = state();
    let part = |kind, items: &[(&str, u64)]| ContextPart {
        kind,
        tokens: items.iter().map(|(_, tokens)| tokens).sum(),
        items: items
            .iter()
            .map(|&(name, tokens)| ContextItem {
                name: name.into(),
                tokens,
            })
            .collect(),
    };
    let parts = vec![
        part(
            ContextKind::System,
            &[("Harness", 1_900), ("Armada", 640), ("Environment", 410)],
        ),
        part(ContextKind::Instructions, &[("AGENTS.md", 1_150)]),
        part(
            ContextKind::Tools,
            &[
                ("Bash", 1_100),
                ("spawn_agent", 900),
                ("Read", 520),
                ("Edit", 260),
            ],
        ),
        part(ContextKind::Prompts, &[("Images", 1_500), ("Text", 900)]),
        part(
            ContextKind::Replies,
            &[
                ("Thinking", 9_800),
                ("Tool calls", 7_400),
                ("Text", 3_100),
                ("Latest reply", 600),
            ],
        ),
        part(
            ContextKind::ToolResults,
            &[("Bash", 41_000), ("Read", 17_500), ("WebFetch", 3_300)],
        ),
        part(ContextKind::Skills, &[("rune-ui", 2_100)]),
    ];
    let thread = &mut s.threads[0];
    thread.context_tokens = Some(parts.iter().map(|part| part.tokens).sum());
    let calls: Vec<_> = (0..46_u64)
        .map(|n| {
            // It starts over after a compaction.
            let at = if n < 26 { n } else { n - 24 };
            let input = 14_000 + at * 3_600;
            let new = if n % 26 == 0 {
                input
            } else {
                2_600 + n % 5 * 700
            };
            CallUse {
                input,
                cached: input - new,
                written: new - new / 5,
                output: 700,
            }
        })
        .collect();
    let mut total = CallUse::default();
    for call in &calls {
        total += *call;
    }
    s.overlay = ActiveOverlay::Context {
        thread_id: s.threads[0].id.clone(),
        report: Some(ContextReport {
            parts,
            total_calls: calls.len() as u64,
            calls,
            total,
        }),
        open: Some(ContextKind::ToolResults),
    };
}

/// The `working` scenes: threads at work, waiting for approval, with a new reply, and at rest.
pub(crate) fn with_working(s: &mut AppState) {
    with_approval(s);
    let asks = std::mem::take(&mut s.threads[0].messages);
    with_thinking(s);
    s.threads[5].messages = asks;
    for busy in [2, 5] {
        s.threads[busy].status = ThreadStatus::Busy;
    }
    s.threads[2].title = "Tailscale Remote Hands over WebSockets".into();
    // Recent enough to be listed with the others.
    if let Some(reply) = s.threads[3].messages.last_mut() {
        reply.sent_at = Some(unix_now() - 60 * 60);
    }
}

fn asking(mut part: MessagePart, approval: &str) -> MessagePart {
    if let MessagePart::Tool(tool) = &mut part {
        tool.approval = Some(approval.into());
    }
    part
}

/// The `approval-edit` scene: it asks to edit a file at the same time.
pub(crate) fn ask_for_edit(s: &mut AppState) {
    let (path, kind) = ("/Users/you/.zshrc", ("edit_file", "Edit"));
    let part = tool(ToolKind::Edit, kind, path, ToolState::Waiting, None, "");
    let edit = "/Users/you/.zshrc\n export EDITOR=vim\n-export PORT=4000\n+export PORT=7878";
    if let Some(reply) = s.threads[0].messages.last_mut() {
        reply.parts.push(asking(part, edit));
    }
}

/// The `approval-declined` scene: the user said no, which ended the turn.
pub(crate) fn decline(s: &mut AppState) {
    let thread = &mut s.threads[0];
    thread.status = ThreadStatus::Idle;
    if let Some(reply) = thread.messages.last_mut() {
        reply.streaming = false;
        reply.duration_ms = Some(14_000);
        if let Some(MessagePart::Tool(tool)) = reply.parts.last_mut() {
            tool.state = ToolState::Declined;
            tool.approval = None;
        }
    }
}

/// The `subagents` scene: a turn that ended while its three subagents still work, one done.
pub(crate) fn with_subagents(s: &mut AppState) {
    *s = state();
    let now = unix_now();
    s.now = now;
    let subagent = |number: u64, role: &str, task: &str, secs: u64, tokens| Subagent {
        id: format!("sub-{number}"),
        number,
        role: role.into(),
        task: task.into(),
        harness: Some(HarnessKind::Claude),
        model: Some("claude-opus-5-5".into()),
        state: SubagentState::Working,
        started_at: Some(now - secs),
        tokens,
        ..Subagent::default()
    };
    let tokens = |input, cached, output| TokenUse {
        input,
        cached,
        output,
    };
    s.threads[0].subagents = vec![
        Subagent {
            state: SubagentState::Finished,
            started_at: None,
            worked_secs: 48,
            tool_calls: 5,
            answer: Some("Threads live in the GateLog; the registry only adds titles.".into()),
            ..subagent(
                1,
                "Explore",
                "Survey how armadad persists threads",
                0,
                tokens(9_100, 61_000, 1_300),
            )
        },
        Subagent {
            tool_calls: 14,
            steps: vec![
                text("The parser drops the last frame. Checking who calls it."),
                tool(
                    ToolKind::Search,
                    ("Grep", "Search"),
                    "parse_frame in crates/",
                    OK,
                    Some(38),
                    "",
                ),
                tool(
                    ToolKind::Shell,
                    SHELL,
                    "cargo test -p armada-proto",
                    ToolState::Running,
                    None,
                    "",
                ),
            ],
            ..subagent(
                2,
                "Reviewer",
                "Review the wire protocol for messages a slow client could lose, and say which \
                 tests are missing. Don't change any files.",
                134,
                tokens(38_400, 512_000, 6_200),
            )
        },
        subagent(
            3,
            "Docs",
            "Check that every command in the README still runs",
            21,
            tokens(4_800, 9_000, 240),
        ),
    ];
}

/// The `subagents-done` scene: all of them finished.
pub(crate) fn finish_subagents(s: &mut AppState) {
    let now = s.now;
    for subagent in &mut s.threads[0].subagents {
        subagent.worked_secs = subagent.elapsed(now);
        subagent.started_at = None;
        subagent.state = SubagentState::Finished;
    }
}

/// A `width` × `height` PNG: a diagonal gradient from `from` to `to`.
pub(crate) fn picture(width: u32, height: u32, from: [u8; 3], to: [u8; 3]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let t = (x + y) as f32 / (width + height - 2).max(1) as f32;
            for c in 0..3 {
                let v = f32::from(from[c]) * (1.0 - t) + f32::from(to[c]) * t;
                rgba.push(v.round() as u8);
            }
            rgba.push(255);
        }
    }
    rune::Pixels::from_rgba(width, height, rgba)
        .to_png()
        .expect("encode a demo picture")
}

/// The `images` scene: prompts with images (one, then three), a reply showing a plot from
/// the workspace, and two images waiting in the draft.
pub(crate) fn with_images(s: &mut AppState) {
    use crate::images::{DraftImage, attachment_key};
    use armada_proto::{Attachment, ImageSource};
    *s = state();
    let now = unix_now();
    let image = |s: &mut AppState, id: &str, name: &str, png: Vec<u8>| {
        s.pictures
            .load(attachment_key(id), png.into(), "image/png".into());
        Attachment {
            id: id.into(),
            name: name.into(),
            mime: "image/png".into(),
        }
    };
    let shot = image(
        s,
        "img-1",
        "Screenshot 2026-12-21.png",
        picture(320, 200, [214, 228, 247], [48, 76, 140]),
    );
    let reds = [
        image(
            s,
            "img-2",
            "a.png",
            picture(96, 96, [250, 210, 200], [200, 40, 30]),
        ),
        image(
            s,
            "img-3",
            "b.png",
            picture(160, 90, [220, 245, 220], [40, 120, 60]),
        ),
        image(
            s,
            "img-4",
            "c.png",
            picture(90, 160, [250, 240, 200], [180, 130, 20]),
        ),
    ];
    let plot = picture(480, 240, [245, 245, 240], [90, 60, 160]);
    s.pictures.load(
        (
            "thread-1".into(),
            ImageSource::File {
                path: "out/plot.png".into(),
            },
        ),
        plot.into(),
        "image/png".into(),
    );
    let prompt = |id: &str, text: &str, attachments: Vec<Attachment>| ChatMessage {
        sent_at: Some(now),
        attachments,
        ..ChatMessage::new(id.into(), MessageRole::User, text.into())
    };
    let reply = |id: &str, text: &str| ChatMessage {
        harness: Some(HarnessKind::Claude),
        model: Some("claude-opus-5-5".into()),
        sent_at: Some(now),
        duration_ms: Some(4_200),
        parts: vec![self::text(text)],
        ..ChatMessage::new(id.into(), MessageRole::Assistant, text.into())
    };
    let thread = &mut s.threads[0];
    thread.messages = vec![
        prompt("img-msg-1", "Why does the sidebar clip here?", vec![shot]),
        reply(
            "img-msg-2",
            "The row's subtitle doesn't shrink. Here's the width it gets per row:\n\n\
             ![Row widths](out/plot.png)\n\nGiving it `min_w(0)` fixes the clipping:\n\n\
             ```mermaid\ngraph LR\n  Row --> Title\n  Row --> Subtitle\n  Subtitle -- min_w 0 --> Fits\n```",
        ),
        prompt("img-msg-3", "", reds.to_vec()),
    ];
    let draft = [
        image(
            s,
            "img-5",
            "mockup.png",
            picture(200, 140, [235, 235, 250], [120, 90, 200]),
        ),
        image(
            s,
            "img-6",
            "Pasted image.png",
            picture(140, 200, [240, 230, 220], [150, 80, 40]),
        ),
    ];
    s.draft_images = draft.into_iter().map(DraftImage::kept).collect();
    s.pictures.wait_all();
}

/// A large flowchart (Armada's own architecture): far wider than the reading column.
pub(crate) const BIG_DIAGRAM: &str = include_str!("demo_data/architecture.mmd");

/// The `diagrams` scene: a reply with a small diagram that fits the column, and one with a
/// large diagram that takes the pane's width and shrinks to fit.
pub(crate) fn with_diagrams(s: &mut AppState) {
    *s = state();
    let now = unix_now();
    let prompt = |id: &str, text: &str| ChatMessage {
        sent_at: Some(now),
        ..ChatMessage::new(id.into(), MessageRole::User, text.into())
    };
    let reply = |id: &str, text: String| ChatMessage {
        harness: Some(HarnessKind::Claude),
        model: Some("claude-opus-5-5".into()),
        sent_at: Some(now),
        duration_ms: Some(28_000),
        parts: vec![self::text(&text)],
        ..ChatMessage::new(id.into(), MessageRole::Assistant, text)
    };
    let thread = &mut s.threads[0];
    thread.messages = vec![
        prompt("dia-msg-1", "How does a row fit its subtitle?"),
        reply(
            "dia-msg-2",
            "Giving the subtitle `min_w(0)` lets it shrink:\n\n\
             ```mermaid\ngraph LR\n  Row --> Title\n  Row --> Subtitle\n  Subtitle -- min_w 0 --> Fits\n```"
                .into(),
        ),
        prompt("dia-msg-3", "Generate me a Mermaid diagram of the architecture of this project."),
        reply(
            "dia-msg-4",
            format!(
                "I read the three crates and drew the diagram from the code.\n\n\
                 ```mermaid\n{}\n```\n\nEach crate is a group; arrows are calls and data.",
                BIG_DIAGRAM.trim()
            ),
        ),
    ];
}

/// The `mention` scenes: a draft referencing one file and completing a second, after a prompt
/// that references one.
pub(crate) fn with_mention(s: &mut AppState) {
    *s = state();
    s.workspaces[0].path = REPO.into();
    s.threads[0].workspace = REPO.into();
    s.threads[0].messages.push(ChatMessage {
        sent_at: Some(unix_now()),
        ..ChatMessage::new(
            "mention-msg".into(),
            MessageRole::User,
            "Does @crates/armadad/src/files.rs follow what @AGENTS.md says?".into(),
        )
    });
    s.draft = rune::TextEdit::new("Move the parsing from @crates/armada-ui/src/main.rs to @ma");
    s.draft.set_caret(s.draft.text.len());
    s.draft.focused = true;
    s.sync_mention();
    let files = [
        "Makefile",
        "crates/armadad/src/main.rs",
        "crates/armada-ui/src/main.rs",
        "docs/images/",
        "crates/armada-ui/src/demo_data/a_folder/with_a/very_long/path/to_it/markdown_samples.md",
    ];
    s.files_found(REPO, "ma", files.map(str::to_owned).to_vec());
}

/// The `threads` scenes: a thread that messaged another and got an answer, with one more
/// waiting.
pub(crate) fn with_threads(s: &mut AppState) {
    with_mention(s);
    let other = ThreadRef {
        id: s.threads[1].id.clone(),
        title: s.threads[1].title.clone(),
        workspace: Some(REPO.into()),
    };
    s.open_steps.insert("asked".into());
    s.open_parts.insert("asked".into(), [0].into());
    s.threads[1].workspace = REPO.into();
    s.threads[2].workspace = REPO.into();
    let link = armada_proto::links::thread_link(&other.id, &other.title);
    let now = Some(unix_now());
    let mut asked = ChatMessage {
        sent_at: now,
        harness: Some(HarnessKind::Claude),
        ..ChatMessage::new("asked".into(), MessageRole::Assistant, String::new())
    };
    asked.parts.push(MessagePart::Tool(ToolPart {
        call_id: "ask".into(),
        tool: "message_thread".into(),
        kind: ToolKind::Thread,
        title: "Messaged".into(),
        subject: other.title.clone(),
        state: ToolState::Completed,
        duration_ms: Some(12),
        output: Some("Which files are you changing? I'm about to edit `lib.rs`.".into()),
        approval: None,
        artifact_id: None,
    }));
    asked.push_text("I asked; it will answer here.");
    let messages = &mut s.threads[0].messages;
    messages.clear();
    messages.push(ChatMessage {
        sent_at: now,
        ..ChatMessage::new(
            "ask-it".into(),
            MessageRole::User,
            format!("Ask {link} what it's changing, then update @AGENTS.md"),
        )
    });
    messages.push(asked);
    messages.push(ChatMessage {
        sent_at: now,
        from: Some(other.clone()),
        ..ChatMessage::new(
            "answered".into(),
            MessageRole::User,
            "Only two files:\n\n- `crates/armadad/src/lib.rs`\n- `crates/armadad/src/parts.rs`"
                .into(),
        )
    });
    s.threads[0].queued = vec![QueuedPrompt {
        id: "from-thread".into(),
        text: "I'm done with `lib.rs` now".into(),
        attachments: Vec::new(),
        from: Some(other),
        steering: false,
    }];
    s.draft = rune::TextEdit::new("");
    s.sync_mention();
}

/// The `thread-mention` scene: a draft referencing one thread and completing a second.
pub(crate) fn with_thread_mention(s: &mut AppState) {
    with_threads(s);
    s.open_steps.clear();
    let other = &s.threads[1];
    let link = armada_proto::links::thread_link(&other.id, &other.title);
    let query = s.threads[2].title.chars().take(2).collect::<String>();
    s.draft = crate::mentions::draft_of(&format!("Compare it with {link} and @{query}"));
    s.draft.focused = true;
    s.sync_mention();
    s.files_found(REPO, &query, vec!["Makefile".into(), "docs/images/".into()]);
}

/// This repository, whose files the `mention` scene references.
const REPO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Forks of the shown thread, one of them forked again, while it's being compacted.
pub fn with_forks(s: &mut AppState) {
    *s = state();
    let fork = |id: &str, title: &str, of: &ThreadSnapshot| ThreadSnapshot {
        id: id.into(),
        title: title.into(),
        parent: Some(of.id.clone()),
        ..of.clone()
    };
    let first = fork("fork-1", "Try the port fix in armadad", &s.threads[0]);
    let deeper = fork("fork-2", "Port fix, with a test", &first);
    let second = fork("fork-3", "Rewrite the README", &s.threads[0]);
    s.threads.splice(0..0, [deeper, second, first]);
    let thread = s.current_thread_mut().expect("demo thread");
    thread.status = ThreadStatus::Busy;
    thread.messages.push(ChatMessage {
        streaming: true,
        sent_at: Some(unix_now()),
        ..ChatMessage::new(
            "compacting".into(),
            MessageRole::System,
            "Compacting the conversation…\nInstructions: keep the port numbers".into(),
        )
    });
}

/// The `code` scene: a reply with multi-line code, a one-line command, and a diff block.
pub(crate) fn with_code(s: &mut AppState) {
    *s = state();
    let now = unix_now();
    let content = "\
Here is the helper and the test command:

```rust
pub fn clamp_offset(offset: f32, max_offset: f32) -> f32 {
    offset.clamp(0.0, max_offset.max(0.0))
}
```

Run it with:

```sh
cargo test -p armada-ui -- --nocapture
```

And the patch:

```diff
-let offset = current + delta;
+let offset = clamp_offset(current + delta, max_offset);
```";
    let thread = &mut s.threads[0];
    thread.messages = vec![
        ChatMessage {
            sent_at: Some(now - 20),
            ..ChatMessage::new(
                "code-prompt".into(),
                MessageRole::User,
                "Show me the helper and patch".into(),
            )
        },
        ChatMessage {
            harness: Some(HarnessKind::Claude),
            model: Some("claude-opus-5-5".into()),
            sent_at: Some(now - 5),
            duration_ms: Some(3_100),
            parts: vec![self::text(content)],
            ..ChatMessage::new("code-reply".into(), MessageRole::Assistant, content.into())
        },
    ];
}

/// The `markdown` scene: side-by-side thread and general Markdown document preview.
pub(crate) fn with_markdown(s: &mut AppState) {
    use std::path::PathBuf;

    use crate::doc_viewer::{MarkdownDoc, OpenDoc};

    *s = state();
    let doc = "\
# Artifacts Plan

Collaborative Markdown plans bound to Armada threads, with Notion-style commenting and read-only sharing via Tailscale Serve.

## Architecture

```mermaid
flowchart TD
    UI[armada-ui: SplitPane] <--> D[armadad]
    D --> Store[$ARMADA_HOME/artifacts]
    D --> Repo[Workspace Repo Files]
    D --> Share[Tailscale Serve HTML]
```

## Milestones

- [x] Phase 0 — General Markdown viewer & shared split pane
- [~] Phase 1a — Artifact protocol & storage engine
- [ ] Phase 1b — Agent tools, MCP bridge & turn sync
- [ ] Phase 2 — Sidebar hierarchy & interactive tasklists
- [ ] Phase 3 — Notion-style inline comments & review batching

## Storage Modes

| Mode | Canonical Body | Comments & Meta |
|---|---|---|
| Global | `$ARMADA_HOME/artifacts/<id>/body.md` | `meta.json` |
| Repo | `<workspace>/<path>` | `meta.json` |

```rust
pub enum OpenDoc {
    MarkdownFile(MarkdownDoc),
}
```
";
    let path = PathBuf::from(format!("{WORKSPACE}/plans/ARTIFACTS.md"));
    s.open_doc = Some(OpenDoc::MarkdownFile(MarkdownDoc {
        requested: "plans/ARTIFACTS.md".into(),
        base: Some(WORKSPACE.into()),
        path,
        content: Some(doc.into()),
        known_files: std::rc::Rc::new(std::collections::HashSet::new()),
        load_gen: 1,
        error: None,
        loading: false,
        history: vec![PathBuf::from(format!("{WORKSPACE}/README.md"))],
    }));
}

/// The `artifact` scene: side-by-side thread with an inline artifact card, sidebar child
/// artifacts (including a detached workspace artifact), interactive tasklist, and Mermaid diagram.
pub(crate) fn with_artifact(s: &mut AppState) {
    use armada_proto::{
        ArtifactSnapshot, ArtifactStorage, ArtifactSummary, CommentAnchor, CommentAuthor,
        CommentMessage, CommentThread, SourceSegment, TaskCounts, ToolKind, ToolPart, ToolState,
    };

    *s = state();
    let art_id = "01948b00-0000-7000-8000-000000000001".to_owned();
    let scratch_id = "01948b00-0000-7000-8000-000000000002".to_owned();
    let detached_id = "01948b00-0000-7000-8000-000000000003".to_owned();

    let body = "\
# Rollout Plan: Artifacts v1

Collaborative Markdown plans bound to Armada threads, with interactive tasklists, raw source editing, and Notion-style review comments.

## Architecture

```mermaid
flowchart TD
    UI[armada-ui: SplitPane] <--> D[armadad]
    D --> Store[Global Store]
    D --> Repo[Repo Markdown Files]
    D --> MCP[Agent Tools & MCP]
```

## Checklist

- [x] Phase 0 — General Markdown viewer & shared split pane
- [x] Phase 1a — Artifact protocol & storage engine
- [x] Phase 1b — Agent tools, MCP bridge & revision notices
- [~] Phase 2 — Sidebar hierarchy, `@` mentions & interactive tasks
- [ ] Phase 3 — Notion-style inline comments & review batching
- [ ] Phase 4 — Read-only sharing via Tailscale Serve

## Open Questions

1. Should detached artifacts stay visible under their workspace or in a collapsible section?
2. Default to `include_comments: false` when sharing read-only snapshots.
";

    let summary = ArtifactSummary {
        id: art_id.clone(),
        thread_id: Some("thread-1".into()),
        workspace: WORKSPACE.into(),
        title: "Rollout Plan: Artifacts v1".into(),
        storage: ArtifactStorage::Repo {
            path: "plans/ARTIFACTS.md".into(),
        },
        revision: 4,
        tasks: TaskCounts {
            active: 1,
            done: 3,
            total: 6,
        },
        open_comments: 2,
        unsent_messages: 1,
        queued_messages: 0,
        shared: false,
        updated_at: 1_700_001_200,
    };
    let scratch_summary = ArtifactSummary {
        id: scratch_id.clone(),
        thread_id: Some("thread-1".into()),
        workspace: WORKSPACE.into(),
        title: "Benchmark Notes".into(),
        storage: ArtifactStorage::Global,
        revision: 2,
        tasks: TaskCounts {
            active: 0,
            done: 2,
            total: 3,
        },
        open_comments: 0,
        unsent_messages: 0,
        queued_messages: 0,
        shared: false,
        updated_at: 1_700_000_900,
    };
    let detached_summary = ArtifactSummary {
        id: detached_id.clone(),
        thread_id: None,
        workspace: WORKSPACE.into(),
        title: "Legacy Migration Notes".into(),
        storage: ArtifactStorage::Global,
        revision: 1,
        tasks: TaskCounts::default(),
        open_comments: 0,
        unsent_messages: 0,
        queued_messages: 0,
        shared: false,
        updated_at: 1_699_999_500,
    };

    let quote1 = "Notion-style review comments";
    let q1_start = body.find(quote1).unwrap();
    let quote2 = "Tailscale Serve";
    let q2_start = body.find(quote2).unwrap();
    let comments = vec![
        CommentThread {
            id: "01948b00-0000-7000-8000-000000000101".into(),
            anchor: CommentAnchor::Quote {
                display_quote: quote1.into(),
                segments: vec![SourceSegment {
                    range: q1_start..(q1_start + quote1.len()),
                    text: quote1.into(),
                }],
                source_prefix: "raw source editing, and ".into(),
                source_suffix: ".".into(),
                detached: false,
            },
            messages: vec![
                CommentMessage {
                    id: "01948b00-0000-7000-8000-000000000201".into(),
                    author: CommentAuthor::User,
                    body: "Make sure every composer has both a batch button and Send now.".into(),
                    created_at: 1_700_000_600,
                    dispatched_at: Some(1_700_000_650),
                },
                CommentMessage {
                    id: "01948b00-0000-7000-8000-000000000202".into(),
                    author: CommentAuthor::Agent {
                        thread_id: "thread-1".into(),
                    },
                    body: "Added Comment (⌘↵) and Send now (⇧⌘↵) to both new comments and replies."
                        .into(),
                    created_at: 1_700_000_800,
                    dispatched_at: None,
                },
            ],
            resolved: false,
            created_at: 1_700_000_600,
        },
        CommentThread {
            id: "01948b00-0000-7000-8000-000000000102".into(),
            anchor: CommentAnchor::Quote {
                display_quote: quote2.into(),
                segments: vec![SourceSegment {
                    range: q2_start..(q2_start + quote2.len()),
                    text: quote2.into(),
                }],
                source_prefix: "Read-only sharing via ".into(),
                source_suffix: "\n".into(),
                detached: false,
            },
            messages: vec![CommentMessage {
                id: "01948b00-0000-7000-8000-000000000203".into(),
                author: CommentAuthor::User,
                body: "Double-check that revoking the last share tears down `/a` cleanly.".into(),
                created_at: 1_700_001_100,
                dispatched_at: None,
            }],
            resolved: false,
            created_at: 1_700_001_100,
        },
    ];

    let snap = ArtifactSnapshot {
        summary: summary.clone(),
        content: body.into(),
        comments,
        missing_on_disk: false,
        share_url: None,
        share_error: None,
        share_include_comments: false,
    };
    let scratch_snap = ArtifactSnapshot {
        summary: scratch_summary.clone(),
        content: "# Benchmark Notes\n\n- [x] Measure redraw time\n- [x] Memoize viewer\n- [ ] Profile 500 KB file\n".into(),
        comments: Vec::new(),
        missing_on_disk: false,
        share_url: None,
        share_error: None,
        share_include_comments: false,
    };
    let detached_snap = ArtifactSnapshot {
        summary: detached_summary.clone(),
        content: "# Legacy Migration Notes\n\nRetained after the original thread was closed.\n".into(),
        comments: Vec::new(),
        missing_on_disk: false,
        share_url: None,
        share_error: None,
        share_include_comments: false,
    };

    s.artifacts = vec![summary, scratch_summary, detached_summary];
    s.demo_artifacts.insert(art_id.clone(), snap);
    s.demo_artifacts.insert(scratch_id, scratch_snap);
    s.demo_artifacts.insert(detached_id, detached_snap);

    // Add a `create_artifact` tool call to thread-1's assistant reply so the inline card shows.
    if let Some(thread) = s.threads.iter_mut().find(|t| t.id == "thread-1")
        && let Some(reply) = thread
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.role == MessageRole::Assistant)
    {
        let tool = MessagePart::Tool(ToolPart {
            call_id: "call-artifact-1".into(),
            tool: "create_artifact".into(),
            kind: ToolKind::Artifact,
            title: "Created artifact".into(),
            subject: "Rollout Plan: Artifacts v1".into(),
            state: ToolState::Completed,
            duration_ms: Some(18),
            output: None,
            approval: None,
            artifact_id: Some(art_id.clone()),
        });
        reply.parts.insert(0, tool);
    }

    s.open_artifact(&art_id);
}

/// The `math` scene: side-by-side transcript reply and Markdown document with inline `$…$`,
/// `\(...\)`, display `$$…$$`, and fenced ```` ```math ```` equations, plus currency/shell false
/// positives and broken-TeX fallback.
pub(crate) fn with_math(s: &mut AppState) {
    use std::path::PathBuf;

    use crate::doc_viewer::{MarkdownDoc, OpenDoc};

    *s = state();
    let reply = concat!(
        "For logits $z_i$, softmax is $\\frac{e^{z_i}}{\\sum_j e^{z_j}}$ where $e \\approx 2.71828$, ",
        "and Euclidean norm is \\(\\sqrt{a^2 + b^2}\\). ",
        "Costs stay at $0.60 to $12.50 with $HOME/$USER and `echo $HOME` untouched.\n\n",
        "$$\n",
        "\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}\n",
        "$$\n\n",
        "```math\n",
        "\\sum_{k=1}^{n} k = \\frac{n(n+1)}{2}\n",
        "```\n",
    );
    if let Some(thread) = s.threads.iter_mut().find(|t| t.id == "thread-1") {
        thread.messages = vec![
            ChatMessage {
                sent_at: Some(1_700_001_000),
                ..ChatMessage::new(
                    "math-user".into(),
                    MessageRole::User,
                    "Write out softmax, the Gaussian integral, and the sum of 1..n.".into(),
                )
            },
            ChatMessage {
                harness: Some(HarnessKind::Claude),
                model: Some("claude-opus-4-6".into()),
                sent_at: Some(1_700_001_002),
                duration_ms: Some(1_800),
                parts: vec![MessagePart::Text {
                    text: reply.to_owned(),
                }],
                ..ChatMessage::new(
                    "math-reply".into(),
                    MessageRole::Assistant,
                    reply.to_owned(),
                )
            },
        ];
    }

    let doc = concat!(
        "## Euler's $e^{i\\pi} + 1 = 0$\n\n",
        "- Sub and superscripts: $x_1^2 + x_2^2 = r^2$ and $O(n \\log n)$\n",
        "- Prices and shell stay text: $5.00/$6.00 and `$PATH`\n\n",
        "> A quoted paragraph wraps smoothly around $A = \\pi r^2$, ",
        "$V = \\frac{4}{3}\\pi r^3$, and $\\sum_{n=0}^{\\infty} \\frac{x^n}{n!} = e^x$.\n\n",
        "| Quantity | Formula |\n",
        "|---|---|\n",
        "| Golden ratio | $\\varphi = \\frac{1 + \\sqrt{5}}{2}$ |\n",
        "| Broken TeX | $\\notacommand{x}$ |\n\n",
        "$$\n",
        "\\nabla \\cdot \\mathbf{E} = \\frac{\\rho}{\\varepsilon_0}\n",
        "$$\n",
    );
    let path = PathBuf::from(format!("{WORKSPACE}/docs/math.md"));
    s.open_doc = Some(OpenDoc::MarkdownFile(MarkdownDoc {
        requested: "docs/math.md".into(),
        base: Some(WORKSPACE.into()),
        path,
        content: Some(doc.into()),
        known_files: std::rc::Rc::new(std::collections::HashSet::new()),
        load_gen: 1,
        error: None,
        loading: false,
        history: Vec::new(),
    }));
}

/// Demo scene showcasing OpenRouter frontier models, provider icons, and no-limit footer.
pub(crate) fn with_openrouter(s: &mut AppState) {
    use EffortLevel::{High, Low, Max, Medium, Xhigh};
    *s = state();
    let frontier = [
        (
            "google/gemini-4-neon",
            "Gemini 4 Neon",
            "OpenRouter · thinking low/medium/high/xhigh",
            1_048_576,
            vec![Low, Medium, High, Xhigh],
        ),
        (
            "anthropic/claude-opus-5.6",
            "Claude Opus 5.6",
            "OpenRouter · thinking low/medium/high/xhigh/max",
            1_000_000,
            vec![Low, Medium, High, Xhigh, Max],
        ),
        (
            "openai/gpt-6.3-astra",
            "GPT-6.3 Astra",
            "OpenRouter · thinking low/medium/high/xhigh/max",
            1_050_000,
            vec![Low, Medium, High, Xhigh, Max],
        ),
    ];
    for (id, name, detail, context_window, efforts) in frontier {
        s.models.push(ModelEntry {
            harness: HarnessKind::Codex,
            provider: ModelProvider::OpenRouter,
            id: id.into(),
            name: name.into(),
            detail: detail.into(),
            context_window,
            efforts,
            default_effort: Medium,
        });
    }
    let now = unix_now();
    s.threads.insert(
        0,
        ThreadSnapshot {
            id: "thread-openrouter".into(),
            title: "Route frontier models via OpenRouter".into(),
            workspace: WORKSPACE.into(),
            harness: HarnessKind::Codex,
            model: "anthropic/claude-opus-5.6".into(),
            effort: Medium,
            nanocode_session_id: None,
            status: ThreadStatus::Idle,
            messages: vec![
                ChatMessage {
                    sent_at: Some(now.saturating_sub(180)),
                    ..ChatMessage::new(
                        "or-u1".into(),
                        MessageRole::User,
                        "Compare native Codex with OpenRouter Claude Opus 5.6.".into(),
                    )
                },
                ChatMessage {
                    harness: Some(HarnessKind::Codex),
                    model: Some("gpt-6.3-astra".into()),
                    sent_at: Some(now.saturating_sub(170)),
                    duration_ms: Some(1_100),
                    parts: vec![MessagePart::Text {
                        text: "Native Codex ran this first turn.".into(),
                    }],
                    ..ChatMessage::new(
                        "or-a1".into(),
                        MessageRole::Assistant,
                        "Native Codex ran this first turn.".into(),
                    )
                },
                ChatMessage {
                    sent_at: Some(now.saturating_sub(90)),
                    ..ChatMessage::new(
                        "or-u2".into(),
                        MessageRole::User,
                        "Now switch to Claude Opus 5.6 on OpenRouter.".into(),
                    )
                },
                ChatMessage {
                    harness: Some(HarnessKind::Codex),
                    model: Some("anthropic/claude-opus-5.6".into()),
                    sent_at: Some(now.saturating_sub(80)),
                    duration_ms: Some(1_400),
                    parts: vec![MessagePart::Text {
                        text: "Switched to **Claude Opus 5.6** on OpenRouter: the sidebar, \
                               header, and composer show the OpenRouter mark, and the footer \
                               hides ChatGPT's subscription meters."
                            .into(),
                    }],
                    ..ChatMessage::new(
                        "or-a2".into(),
                        MessageRole::Assistant,
                        "Switched to **Claude Opus 5.6** on OpenRouter.".into(),
                    )
                },
            ],
            queued: Vec::new(),
            created_at: Some(now.saturating_sub(180)),
            context_tokens: Some(18_400),
            archived: false,
            seen_at: Some(now),
            subagents: Vec::new(),
            parent: None,
        },
    );
    s.selected_thread = "thread-openrouter".into();
}
