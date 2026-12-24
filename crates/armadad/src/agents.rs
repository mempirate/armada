//! Nanocode agents bound to threads, and the tasks that use them off the main loop: turns,
//! forks and compactions. A task owns its thread's agent while it runs, and reports back through
//! [`TaskUpdate`]s, handing the agent back when it finishes. Between tasks an [`IdleAgent`]
//! watches it for turns Nanocode starts itself, when a subagent finishes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use armada_proto::{EffortLevel, HarnessKind};
use nanocode::agent::events::{AgentEvent, AgentEventKind};
use nanocode::{
    Agent, AgentEvents, ClaudeClient, ClaudeHarness, CodexHarness, ForkRequest, HarnessFamily,
    ModelSelection, Nanocode, OpenAi, PromptRequest, SessionTitle, Thinking, gates,
};
use nanocode_sync::mpsc::UnboundedReceiver;
use nanocode_sync::{OnceCell, oneshot};

use crate::artifact_tools::{self, ArmadaTools};
use crate::context;
use crate::extract::AnyExtract;
use crate::forks::ForkStore;
use crate::models::{effort_from_thinking, thinking_from_effort};
use crate::openrouter::OpenRouter;
use crate::parts::{TurnEvent, background_notices, decode_event};
use crate::sessions::{SessionCatalog, harness_of};
use crate::skills;
use crate::subagents;
use crate::threads::{self, ThreadTools};
use crate::web_search::WebSearch;

/// A Nanocode agent bound to a thread, with the settings last applied to it.
pub(crate) struct BoundAgent {
    pub(crate) harness: HarnessKind,
    pub(crate) model: String,
    pub(crate) effort: EffortLevel,
    pub(crate) agent: Agent,
    pub(crate) events: AgentEvents,
    /// A turn Nanocode started, whose events come next in `events`.
    pub(crate) woken: Option<Woken>,
}

impl BoundAgent {
    fn new(
        harness: HarnessKind,
        model: String,
        effort: EffortLevel,
        (agent, events): (Agent, AgentEvents),
    ) -> Self {
        Self {
            harness,
            model,
            effort,
            agent,
            events,
            woken: None,
        }
    }

    /// Reads the events that came while nothing did, up to a turn Nanocode started. Returns
    /// whether there is one.
    fn catch_up(&mut self) -> bool {
        while self.woken.is_none()
            && let Some(event) = self.events.try_recv()
        {
            self.woken = Woken::from_event(&event, self.agent.session_id());
        }
        self.woken.is_some()
    }
}

/// A turn Nanocode started itself, to tell the agent that subagents finished.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Woken {
    /// The request id its [`nanocode::TurnControl`] is listed under.
    request: String,
    /// The id its events carry.
    turn: String,
    /// What finished, to show.
    notices: Vec<String>,
}

impl Woken {
    /// The turn `event` starts, when Nanocode started it in `session`.
    fn from_event(event: &AgentEvent, session: &str) -> Option<Self> {
        let (kind, woken) = completion(event, session)?;
        (kind == "prompt").then_some(woken)
    }
}

/// Request ids Nanocode gives the prompts that tell an agent its subagents finished.
const COMPLETION_REQUEST: &str = "subagent-completion:";

/// The input `event` hands the agent of `session`, when it says that subagents finished:
/// its kind (`prompt` starts a turn, `steer` joins the running one) and what it says.
fn completion(event: &AgentEvent, session: &str) -> Option<(String, Woken)> {
    #[derive(serde::Deserialize)]
    struct Accepted {
        turn_id: String,
        kind: String,
        request_id: Option<String>,
        input: serde_json::Value,
    }
    if event.kind != AgentEventKind::InputAccepted || &*event.request_id != session {
        return None;
    }
    let input = event.decode_payload::<Accepted>().ok()?;
    let request = input
        .request_id
        .filter(|id| id.starts_with(COMPLETION_REQUEST))?;
    let notices = input.input.as_str().and_then(background_notices);
    let woken = Woken {
        request,
        turn: input.turn_id,
        notices: notices.unwrap_or_else(|| vec!["A subagent finished".to_owned()]),
    };
    Some((input.kind, woken))
}

/// A thread's agent while no task uses it, watched for turns Nanocode starts itself.
pub(crate) struct IdleAgent {
    pub(crate) agent: Agent,
    release: oneshot::Sender<()>,
    released: oneshot::Receiver<BoundAgent>,
}

impl IdleAgent {
    /// Watches `bound`, calling `woke` once if Nanocode starts a turn.
    pub(crate) fn watch(mut bound: BoundAgent, woke: impl FnOnce() + Send + 'static) -> Self {
        let (release, mut asked) = oneshot::channel::<()>();
        let (give, released) = oneshot::channel();
        let agent = bound.agent.clone();
        nanocode_executor::spawn(async move {
            let taken = loop {
                if bound.woken.is_some() {
                    woke();
                    break false;
                }
                nanocode_sync::select! {
                    _ = &mut asked => break true,
                    event = bound.events.recv() => match event {
                        Some(event) => {
                            bound.woken = Woken::from_event(&event, bound.agent.session_id());
                        }
                        // The agent stopped: nothing more to watch for.
                        None => break false,
                    },
                }
            };
            if !taken {
                let _ = asked.await;
            }
            let _ = give.send(bound);
        });
        Self {
            agent,
            release,
            released,
        }
    }

    /// Stops watching and takes the agent back.
    pub(crate) async fn take(self) -> Option<BoundAgent> {
        let _ = self.release.send(());
        self.released.await.ok()
    }

    /// Takes back `idle`, if there is one.
    async fn take_any(idle: Option<Self>) -> Option<BoundAgent> {
        idle?.take().await
    }
}

/// Takes the news of every runtime's subagents.
pub(crate) type SubagentReports = Arc<dyn Fn(subagents::Report) + Send + Sync>;

/// One Nanocode runtime per workspace, built on first use; all share the daemon's gate
/// store, so one session catalog sees every workspace's sessions.
pub(crate) struct Runtimes {
    gates: gates::SharedGates,
    forks: ForkStore,
    /// What agents learn about the app their replies show in ([`surface_instructions`]).
    instructions: Arc<str>,
    report: SubagentReports,
    threads: threads::Requests,
    artifacts: artifact_tools::Requests,
    /// The requests Claude's agents send, weighed.
    requests: context::Requests,
    openrouter: OpenRouter,
    cells: HashMap<PathBuf, Arc<OnceCell<Nanocode>>>,
}

impl Runtimes {
    /// Runtimes whose agents keep images they show in `shown`, whose subagents' news go to
    /// `report`, whose agents reach other threads through `threads`, whose requests are
    /// weighed into `requests`, and which run `openrouter`'s models too.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        gates: gates::SharedGates,
        forks: ForkStore,
        shown: &Path,
        report: SubagentReports,
        threads: threads::Requests,
        artifacts: artifact_tools::Requests,
        requests: context::Requests,
        openrouter: OpenRouter,
    ) -> Self {
        Self {
            gates,
            forks,
            instructions: surface_instructions(shown).into(),
            report,
            threads,
            artifacts,
            requests,
            openrouter,
            cells: HashMap::new(),
        }
    }

    pub(crate) fn for_workspace(&mut self, workspace: &Path) -> RuntimeHandle {
        RuntimeHandle {
            gates: Arc::clone(&self.gates),
            forks: self.forks.clone(),
            instructions: Arc::clone(&self.instructions),
            report: Arc::clone(&self.report),
            threads: Arc::clone(&self.threads),
            artifacts: Arc::clone(&self.artifacts),
            requests: self.requests.clone(),
            openrouter: self.openrouter.clone(),
            workspace: workspace.to_path_buf(),
            cell: Arc::clone(self.cells.entry(workspace.to_path_buf()).or_default()),
        }
    }
}

/// A workspace's runtime, built by the first task that needs it.
#[derive(Clone)]
pub(crate) struct RuntimeHandle {
    gates: gates::SharedGates,
    forks: ForkStore,
    instructions: Arc<str>,
    report: SubagentReports,
    threads: threads::Requests,
    artifacts: artifact_tools::Requests,
    requests: context::Requests,
    openrouter: OpenRouter,
    workspace: PathBuf,
    cell: Arc<OnceCell<Nanocode>>,
}

impl RuntimeHandle {
    pub(crate) async fn get(&self) -> Result<Nanocode, String> {
        self.cell
            .get_or_try_init(|| async {
                let tools = ArmadaTools {
                    threads: ThreadTools(Arc::clone(&self.threads)),
                    artifacts: Arc::clone(&self.artifacts),
                };
                let runtime = build_runtime(
                    &self.workspace,
                    &self.gates,
                    &self.instructions,
                    tools,
                    self.requests.clone(),
                    &self.openrouter,
                )
                .await?;
                if let Some(mut updates) = runtime.take_subagent_updates() {
                    let report = Arc::clone(&self.report);
                    nanocode_executor::spawn(async move {
                        while let Some(update) = updates.recv().await {
                            if let Some(news) = subagents::read(update) {
                                report(news);
                            }
                        }
                    });
                }
                crate::Result::Ok(runtime)
            })
            .await
            .cloned()
            .map_err(|err| {
                format!(
                    "Could not start Nanocode in {}: {err}",
                    self.workspace.display()
                )
            })
    }

    /// Tells how much the transcript of `agent`'s session holds, now that it starts over.
    async fn covered(&self, session: &str, family: &HarnessFamily) -> TaskUpdate {
        let catalog = SessionCatalog::new(Arc::clone(&self.gates));
        match catalog.transcript(session, family).await {
            Ok(items) => TaskUpdate::Covered(items.len()),
            Err(err) => TaskUpdate::Notice(format!(
                "Could not keep the messages before the compaction, which won't show after \
                 armadad restarts: {err}"
            )),
        }
    }

    /// Reopens stored session `id`, or a fork that isn't stored yet.
    async fn open_session(
        &self,
        runtime: &Nanocode,
        id: &str,
    ) -> Result<(Agent, AgentEvents), String> {
        let stored = self.gates.tip(&gates::log::Session::new(id)).await;
        if !matches!(stored, Ok(Some(_)))
            && let Some(resumed) = self.forks.reopen(runtime, id).await
        {
            return resumed;
        }
        runtime
            .open_session(id)
            .await
            .map_err(|err| err.to_string())
    }
}

/// How [`surface_instructions`] start.
pub(crate) const SURFACE_PREFIX: &str = "# Where your replies show\n";

/// What every agent learns about where its replies show, besides its harness's own system
/// prompt (Claude Code's says "in a terminal"): Codex as more developer instructions (see
/// [`harnesses`]), Claude in a notice (see [`brief`]). `shown` is where images that don't
/// belong to a project last.
pub(crate) fn surface_instructions(shown: &Path) -> String {
    format!(
        "{SURFACE_PREFIX}\
Your replies show in Armada, a desktop app, not a terminal. It renders GitHub-flavored Markdown.
- `@path` in the user's message names a file, or a folder when it ends in `/`, relative to your \
working directory (`@\"a path\"` if it has spaces). Its contents aren't included: read it when the \
request depends on them.
- `[@title](thread:<id>)` in the user's message names another thread (in this workspace or \
another), a conversation with another agent. Use read_thread to see what it says and \
message_thread to reach its agent.
- `[@title](artifact:<id>)` names a collaborative Markdown artifact (plan, spec, or checklist). \
Use `read_artifact` to view its latest content and open review comments, `create_artifact` for \
substantial plans or design documents (omit `path` for a global artifact that keeps git status \
clean, or pass a workspace-relative `.md` `path` when the user wants a repo-backed/synced file), \
`update_artifact` with `base_revision` and targeted `edits` to revise it without clobbering user \
edits or toggled tasks, and `reply_artifact_comment` to answer review comments.
- Link local files as [label](/absolute/path/file.rs:42); the user can click one to open the \
file. Inline code naming a file that exists, like `src/main.rs:42`, is clickable too.
- To show the user an image (a chart, screenshot, plot or diagram you made or found on disk), \
save it as a PNG, JPEG, GIF, WebP or SVG file and write ![what it shows](/absolute/path.png) in \
your reply: it appears inline. The thread shows it from that file, so keep it: in the \
workspace if it belongs to the project, else in {}. Images on the web are not loaded.
- ```mermaid fenced blocks are drawn as diagrams, in a column about 800 points wide. Keep each \
one small enough to read there: about 15 nodes at most, few subgraphs, and few edges between \
subgraphs. Prefer top-down (`flowchart TD`) to left-right, and keep labels short. When a \
diagram would grow past that, break it up into several: an overview of the main parts, then \
one diagram for each part that needs detail, each with a sentence on what it shows.
- LaTeX math renders natively: use `$...$` for inline math and `$$...$$` or ```` ```math ```` \
fenced blocks for display equations (currency like `$5.00` and shell variables in code spans \
stay plain text).",
        shown.display()
    )
}

/// The harnesses as Armada runs them. Their system prompts stay their own: the runtime's
/// `instructions` would replace them, so `instructions` only go to Codex here, which can add
/// to its own. Claude can't, and is told by [`brief`]. Codex runs `openrouter`'s models too.
pub(crate) fn harnesses<F>(
    openai: OpenAi<F>,
    claude: ClaudeClient,
    openrouter: &OpenRouter,
    instructions: &Arc<str>,
) -> (CodexHarness, ClaudeHarness)
where
    CodexHarness: From<OpenAi<F>>,
{
    let instructions = Arc::clone(instructions);
    let (clients, windows) = (openrouter.clone(), openrouter.clone());
    // Native tools rather than code mode: the models call their harness's own tools
    // directly, in parallel, instead of wrapping each call in an `exec` script. Direct
    // mode drops the subagent tools unless they're asked for. See plans/NATIVE-TOOLS.md.
    let codex = CodexHarness::from(openai)
        .client_for(move |request| clients.client(request.model.as_str()))
        .configure(move |codex| {
            let window = windows.context_window(codex.selected_model().as_str());
            let codex = codex.additional_instructions(Arc::clone(&instructions));
            Ok(match window {
                Some(tokens) => codex.context_window_tokens(tokens),
                None => codex,
            })
        })
        .direct_tools_for(|_| true)
        .direct_subagents(true);
    let claude = ClaudeHarness::from(claude)
        // Or a call that only uses tools doesn't tell when its first token came.
        .configure(|claude| Ok(claude.tool_input_deltas(true)))
        .direct_tools_for(|_| true)
        .direct_subagents(true);
    (codex, claude)
}

/// Tells `agent`, before its next prompt, what its harness's system prompt can't, and its
/// `skills` (see [`skills::listing`]): once, and again when it changed or a compaction
/// dropped it. As they come after the conversation so far, that stays cached.
pub(crate) async fn brief(
    agent: &Agent,
    harness: HarnessKind,
    instructions: &str,
    skills: Option<&str>,
    artifact_notice: Option<&str>,
) -> Result<(), String> {
    if harness == HarnessKind::Claude {
        notice(agent, instructions, SURFACE_PREFIX).await?;
    }
    if let Some(skills) = skills {
        notice(agent, skills, skills::PREFIX).await?;
    }
    if let Some(updates) = artifact_notice {
        notice(agent, updates, artifact_tools::NOTICE_PREFIX).await?;
    }
    Ok(())
}

/// Appends `text` to what `agent` reads, unless that's what the last notice starting with
/// `prefix` said.
async fn notice(agent: &Agent, text: &str, prefix: &str) -> Result<(), String> {
    let agent = agent.downgrade();
    match agent
        .append_developer_notice(text, Some(prefix.to_owned()))
        .await
    {
        Some(Err(err)) => Err(err.to_string()),
        // `None`: the agent stopped, which the prompt will tell.
        _ => Ok(()),
    }
}

async fn build_runtime(
    workspace: &Path,
    gate_store: &gates::SharedGates,
    instructions: &Arc<str>,
    tools: ArmadaTools,
    requests: context::Requests,
    openrouter: &OpenRouter,
) -> crate::Result<Nanocode> {
    let (store, logs) = gates::gate_sessions(Arc::clone(gate_store), AnyExtract::shared());
    let store = nanocode::session_store(store)?;
    // Nanocode leaves its web search out of Codex's direct mode, so Armada adds its own (see
    // `web_search.rs`).
    let openai = OpenAi::default();
    let codex_tools = nanocode::Tools::builder()
        .tool(WebSearch::new(&openai))
        .build()?;
    let claude = ClaudeClient::default().with_http_layer(requests);
    let (codex, claude) = harnesses(openai, claude, openrouter, instructions);
    Ok(Nanocode::builder()
        .workspace(workspace)
        .openai(codex.tools(codex_tools))
        .claude(claude)
        // Added to each harness's own tools, which `.tools(…)` would replace on Claude.
        .tool_provider(tools)
        .without_cua()
        .runner_management(false)
        .durability(store)
        .gate_turns(Arc::clone(logs.facts()))
        .thinking(Thinking::Low)
        .build_async()
        .await?)
}

/// Where a session can be forked from, right after one of its turns.
#[derive(Clone)]
pub(crate) enum Point {
    Nanocode(Box<ForkRequest>),
    /// The id of the turn's last message in Antigravity.
    Antigravity(String),
}

/// A session that was just forked.
pub(crate) enum Forked {
    Nanocode(Box<BoundAgent>),
    /// Its id in Antigravity.
    Antigravity(String),
}

pub(crate) enum TaskUpdate {
    Event(TurnEvent),
    Notice(String),
    /// The id of a session the task is about to start, sent before it exists: a listing
    /// that sees it first must take it for this thread's, not a thread of its own.
    Starting(String),
    /// The task's agent is in the session `agent.session_id()` now.
    Session {
        agent: Agent,
        change: SessionChange,
    },
    /// The task's thread is in this session of Antigravity's now.
    Antigravity(String),
    /// How many tokens a model of Antigravity's takes, which only its sessions tell.
    ContextWindow {
        model: String,
        tokens: usize,
    },
    /// Nanocode had started a turn before the prompt could: the task runs that one, and the
    /// prompt is the daemon's again.
    Yielded,
    /// `outcome` is the turn's final message, or an error ready to show. `interrupted` when
    /// the user stopped the turn (`outcome` is then what it had said). `checkpoint` is where
    /// to fork the session from right after the turn, when it can.
    TurnFinished {
        bound: Option<Box<BoundAgent>>,
        outcome: Result<String, String>,
        interrupted: bool,
        checkpoint: Option<Point>,
    },
    /// `source` is the forked thread's agent, handed back.
    ForkFinished {
        source: Option<Box<BoundAgent>>,
        fork: Result<Forked, String>,
    },
    /// The task's session was compacted, or prompted out of sight: the first so many items of
    /// its transcript are covered by what the thread shows once the task ends.
    Covered(usize),
    /// `outcome` is about how many tokens the conversation took before and takes now, if
    /// that's known, or an error ready to show; `Err(None)` when the user stopped it.
    CompactFinished {
        bound: Option<Box<BoundAgent>>,
        outcome: Result<Option<(u64, u64)>, Option<String>>,
    },
    /// The turn couldn't take steer `id` (it was ending): it runs after the turn instead.
    SteerRefused(String),
    /// Whether steer `id` was taken back (`false`: the agent already has it).
    SteerWithdrawn {
        id: String,
        withdrawn: bool,
    },
}

impl TaskUpdate {
    /// The sessions an update reports, so a closed thread can still claim them.
    pub(crate) fn sessions(&self) -> Vec<String> {
        let bound = |b: &BoundAgent| b.agent.session_id().to_owned();
        match self {
            Self::Session { agent, .. } => vec![agent.session_id().to_owned()],
            Self::TurnFinished { bound: agent, .. }
            | Self::CompactFinished { bound: agent, .. } => {
                agent.iter().map(|b| bound(b)).collect()
            }
            Self::ForkFinished { source, fork } => source
                .iter()
                .chain(match fork {
                    Ok(Forked::Nanocode(fork)) => Some(fork),
                    // The registry keeps apart whose sessions Antigravity's are.
                    Ok(Forked::Antigravity(_)) | Err(_) => None,
                })
                .map(|b| bound(b))
                .collect(),
            Self::Starting(session) => vec![session.clone()],
            Self::Event(_)
            | Self::Notice(_)
            | Self::Covered(_)
            | Self::Antigravity(_)
            | Self::ContextWindow { .. }
            | Self::Yielded
            | Self::SteerRefused(_)
            | Self::SteerWithdrawn { .. } => Vec::new(),
        }
    }

    /// Whether this is a task's last update.
    pub(crate) const fn is_final(&self) -> bool {
        matches!(
            self,
            Self::TurnFinished { .. } | Self::ForkFinished { .. } | Self::CompactFinished { .. }
        )
    }

    /// Shuts down the agents an update hands back, for a task whose thread is gone.
    pub(crate) fn release(self) {
        let agents = match self {
            Self::TurnFinished { bound, .. } | Self::CompactFinished { bound, .. } => vec![bound],
            Self::ForkFinished { source, fork } => match fork {
                Ok(Forked::Nanocode(fork)) => vec![source, Some(fork)],
                Ok(Forked::Antigravity(_)) | Err(_) => vec![source],
            },
            Self::Event(_)
            | Self::Notice(_)
            | Self::Covered(_)
            | Self::Starting(_)
            | Self::Antigravity(_)
            | Self::ContextWindow { .. }
            | Self::Yielded
            | Self::Session { .. }
            | Self::SteerRefused(_)
            | Self::SteerWithdrawn { .. } => Vec::new(),
        };
        for bound in agents.into_iter().flatten() {
            nanocode_executor::spawn(close_agent(bound.agent));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SessionChange {
    /// The thread's stored session, reopened.
    Reopened,
    /// The thread's first session.
    Spawned,
    /// A new session that inherits the previous one's history, for another harness, or a
    /// model the session couldn't take in place.
    Switched,
    /// A new session without the earlier history, because the previous one couldn't be
    /// continued; says why.
    Restarted(String),
}

/// How a task gets its thread's agent.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AgentPlan {
    /// The thread's live agent.
    Reuse,
    /// Reopen the thread's stored session, e.g. after a daemon restart.
    Reopen(String),
    /// Start the thread's first session, under the thread's id.
    Spawn(String),
}

/// The harness, model and effort a turn runs with.
pub(crate) struct Target {
    pub(crate) harness: HarnessKind,
    pub(crate) model: String,
    pub(crate) effort: EffortLevel,
    pub(crate) selection: ModelSelection,
}

impl Target {
    /// `agent`, started with these settings.
    fn bind(&self, agent: (Agent, AgentEvents)) -> BoundAgent {
        BoundAgent::new(self.harness, self.model.clone(), self.effort, agent)
    }
}

/// What the daemon tells a running turn: the prompts the user steers it with, and what they
/// allow.
pub(crate) enum SteerCommand {
    /// Adds prompt `id` to the turn; the agent reads it at its next step.
    Send {
        id: String,
        prompt: nanocode::backend::Prompt,
    },
    /// Takes steer `id` back, if the agent hasn't read it yet.
    Withdraw(String),
    /// The user allows, or declines, tool call `call_id`, which waits for that.
    Permit { call_id: String, allow: bool },
}

/// One Nanocode turn, run as its own task so a long turn never blocks the main loop.
pub(crate) struct TurnJob {
    pub(crate) runtime: RuntimeHandle,
    pub(crate) plan: AgentPlan,
    pub(crate) bound: Option<IdleAgent>,
    pub(crate) target: Target,
    pub(crate) prompt: nanocode::backend::Prompt,
    /// What the thread said before, for the session it starts after one in Antigravity.
    pub(crate) recap: Option<String>,
    /// Compact passive notice when artifacts this thread previously saw changed.
    pub(crate) artifact_notice: Option<String>,
    /// The thread's title, saved to any session the turn opens or starts.
    pub(crate) title: Option<SessionTitle>,
    /// Resolves with `()` to interrupt the turn, or with an error when the thread is closed.
    pub(crate) cancel: oneshot::Receiver<()>,
    /// Steers for the turn, taken once it runs. Ones it never takes are the daemon's to run
    /// after it.
    pub(crate) steers: UnboundedReceiver<SteerCommand>,
}

impl TurnJob {
    pub(crate) async fn run(self, send: impl Fn(TaskUpdate)) {
        let Self {
            runtime: handle,
            plan,
            bound,
            target,
            prompt,
            recap,
            artifact_notice,
            title,
            mut cancel,
            mut steers,
        } = self;
        let mut bound = IdleAgent::take_any(bound).await;
        let end = |bound: Option<BoundAgent>, outcome, interrupted, checkpoint| {
            send(TaskUpdate::TurnFinished {
                bound: bound.map(Box::new),
                outcome,
                interrupted,
                checkpoint,
            });
        };
        let finish = |bound: Option<BoundAgent>, outcome| end(bound, outcome, false, None);
        let runtime = match handle.get().await {
            Ok(runtime) => runtime,
            Err(err) => return finish(bound, Err(err)),
        };
        // Before the thread's settings reach an agent that is in the middle of a turn.
        if bound.as_mut().is_some_and(BoundAgent::catch_up)
            && let Some(bound) = bound
        {
            send(TaskUpdate::Yielded);
            return follow(&handle, bound, cancel, steers, send).await;
        }
        let prepared = prepare_agent(&handle, &runtime, plan, bound, &target, &send).await;
        let (mut bound, fresh) = match prepared {
            Ok(prepared) => prepared,
            Err(err) => return finish(None, Err(err)),
        };
        if fresh
            && let Some(title) = title
            && let Err(err) = save_title(&bound.agent, title).await
        {
            send(TaskUpdate::Notice(err));
        }
        match cancel.try_recv() {
            Err(oneshot::error::TryRecvError::Closed) => return close_agent(bound.agent).await,
            // Interrupted while the agent was starting: there's nothing to stop yet.
            Ok(()) => return end(Some(bound), Ok(String::new()), true, None),
            Err(oneshot::error::TryRecvError::Empty) => {}
        }

        if bound.catch_up() {
            send(TaskUpdate::Yielded);
            return follow(&handle, bound, cancel, steers, send).await;
        }

        // Claude gets it with the prompt, Codex before it.
        if let Some(recap) = recap
            && let Err(err) = bound.agent.append_developer_message(recap).await
        {
            let err = format!("Could not pass the conversation on: {err}");
            return finish(Some(bound), Err(err));
        }

        // The turn goes on without it.
        let workspace = handle.workspace.clone();
        let skills = nanocode_executor::spawn_blocking(move || skills::listing(&workspace)).await;
        let skills = skills.ok().flatten();
        let told = brief(
            &bound.agent,
            bound.harness,
            &handle.instructions,
            skills.as_deref(),
            artifact_notice.as_deref(),
        );
        if let Err(err) = told.await {
            send(TaskUpdate::Notice(format!(
                "Could not tell the agent about Armada and its skills: {err}"
            )));
        }

        // A request id and an acknowledged prompt, as the Nanocode CLI sends them: with them,
        // the turn after an interrupted one settles the stopped tool calls (as of unknown
        // outcome) instead of failing with "TurnGate may not move from executing to gated".
        // See https://github.com/nanocodexyz/nanocode/issues/1597.
        let request = PromptRequest::new(prompt).request_id(armada_proto::new_id());
        let turn = match bound.agent.prompt(request).await {
            Ok(turn) => turn,
            Err(err) => return finish(Some(bound), Err(format!("Prompt rejected: {err}"))),
        };
        if let Err(err) = bound.agent.acknowledge().await {
            send(TaskUpdate::Notice(format!(
                "Could not save the prompt before the turn: {err}"
            )));
        }

        let mut feed = Feed::new(&bound.agent);
        let control = turn.control();
        let mut result = std::pin::pin!(turn.result());
        // Set once the turn is told to stop: `Some(true)` for an interrupt, `Some(false)`
        // when the thread was closed.
        let mut stopping = None;
        // The steers the turn took: it reads each before it ends.
        let mut accepted = HashSet::new();
        let outcome = loop {
            nanocode_sync::select! {
                Some(event) = bound.events.recv() => {
                    if let Some(update) = feed.update(&event) {
                        send(update);
                    }
                }
                res = &mut result => break res,
                // `Ok` is an interrupt; an error means the thread was closed.
                stop = &mut cancel, if stopping.is_none() => {
                    // Cancel the turn and keep awaiting it, as the Nanocode CLI does: the
                    // turn records its stopped tool calls as it ends. Left unawaited, it
                    // stays mid-tools, and the next turn's first tool call fails with
                    // "TurnGate may not move from executing to gated".
                    stopping = Some(stop.is_ok());
                    // One Nanocode started just ahead of the prompt goes too.
                    for (_, active) in bound.agent.turn_controls() {
                        let _ = active.cancel().await;
                    }
                    let _ = control.cancel().await;
                }
                Some(command) = steers.recv(), if stopping.is_none() => {
                    steer(&control, command, &mut accepted, &send).await;
                }
            }
        };
        if stopping == Some(false) {
            return close_agent(bound.agent).await;
        }
        let interrupted = stopping.is_some();

        // What the turn said before it ended (or was stopped) still lands in its message.
        while let Some(event) = bound.events.try_recv() {
            // Nanocode started the next turn already: that one is shown on its own.
            bound.woken = Woken::from_event(&event, &feed.session);
            if bound.woken.is_some() {
                break;
            }
            if let Some(update) = feed.update(&event) {
                send(update);
            }
        }
        let _ = bound.agent.flush().await;
        if feed.compacted {
            let family = bound.agent.harness_family();
            send(handle.covered(&feed.session, &family).await);
        }
        let (outcome, checkpoint) = match outcome {
            Err(_) if interrupted => (Ok(String::new()), None),
            Ok(result) => {
                handle.forks.started(bound.agent.session_id());
                // Only a turn with a boundary can be forked from, as in the Nanocode CLI.
                let checkpoint = result
                    .boundary()
                    .is_some()
                    .then(|| Point::Nanocode(Box::new(ForkRequest::at_turn(&result))));
                (Ok(result.final_message().to_owned()), checkpoint)
            }
            Err(err) => (Err(format!("Nanocode turn failed: {err}")), None),
        };
        end(Some(bound), outcome, interrupted, checkpoint);
    }
}

/// Hands `command` to the running turn. A turn that won't take a steer (it's ending, or
/// stopped) leaves it for the daemon to run after it.
async fn steer(
    control: &nanocode::TurnControl,
    command: SteerCommand,
    accepted: &mut HashSet<String>,
    send: &impl Fn(TaskUpdate),
) {
    match command {
        SteerCommand::Send { id, prompt } => {
            match control.steer_with_id(id.clone(), prompt).await {
                Ok(()) => {
                    accepted.insert(id);
                }
                Err(err) => {
                    if !matches!(
                        err,
                        nanocode::NanocodeError::TurnNotSteerable
                            | nanocode::NanocodeError::TurnStopped
                    ) {
                        send(TaskUpdate::Notice(format!(
                            "Could not steer the turn ({err}): the message runs after it"
                        )));
                    }
                    send(TaskUpdate::SteerRefused(id));
                }
            }
        }
        SteerCommand::Withdraw(id) => {
            // One the turn never took isn't the agent's: the daemon just drops it.
            let withdrawn = !accepted.contains(&id)
                || control.withdraw_steer(id.clone()).await.unwrap_or(false);
            if withdrawn {
                accepted.remove(&id);
            }
            send(TaskUpdate::SteerWithdrawn { id, withdrawn });
        }
        // Nanocode's agents don't ask.
        SteerCommand::Permit { .. } => {}
    }
}

/// Shows the turn Nanocode started in `bound`'s session (see [`BoundAgent::woken`]) as the
/// daemon's own turns are shown, and lets the user steer and stop it like them.
pub(crate) async fn follow(
    handle: &RuntimeHandle,
    mut bound: BoundAgent,
    mut cancel: oneshot::Receiver<()>,
    mut steers: UnboundedReceiver<SteerCommand>,
    send: impl Fn(TaskUpdate),
) {
    let end = |bound: BoundAgent, outcome, interrupted, checkpoint| {
        send(TaskUpdate::TurnFinished {
            bound: Some(Box::new(bound)),
            outcome,
            interrupted,
            checkpoint,
        });
    };
    let Some(woken) = bound.woken.take() else {
        return end(bound, Ok(String::new()), false, None);
    };
    send(TaskUpdate::Event(TurnEvent::Background(woken.notices)));
    let mut feed = Feed::new(&bound.agent);
    // None when the turn ended before it was noticed: its events tell what it said.
    let control = bound
        .agent
        .turn_controls()
        .into_iter()
        .find_map(|(request, control)| (request == woken.request).then_some(control));
    let settled = bound.agent.requests_settled();
    let mut stopping = None;
    let mut accepted = HashSet::new();
    let outcome = loop {
        nanocode_sync::select! {
            event = bound.events.recv() => {
                let Some(event) = event else {
                    break Err("Nanocode stopped the agent".to_owned());
                };
                if let Some(update) = feed.update(&event) {
                    send(update);
                }
                if let Some(outcome) = turn_end(&event, &feed.session, &woken.turn) {
                    break outcome;
                }
            }
            // `Ok` is an interrupt; an error means the thread was closed.
            stop = &mut cancel, if stopping.is_none() => {
                stopping = Some(stop.is_ok());
                if let Some(control) = &control {
                    let _ = control.cancel().await;
                }
            }
            Some(command) = steers.recv(), if stopping.is_none() && control.is_some() => {
                if let Some(control) = &control {
                    steer(control, command, &mut accepted, &send).await;
                }
            }
        }
    };
    // Its last event comes a little before the turn is over and its session at rest.
    settled.await;
    if stopping == Some(false) {
        return close_agent(bound.agent).await;
    }
    let interrupted = stopping.is_some();
    let _ = bound.agent.flush().await;
    if feed.compacted {
        let family = bound.agent.harness_family();
        send(handle.covered(&feed.session, &family).await);
    }
    // There is no turn result to fork from, but the session is right after the turn, unless
    // another one started.
    let checkpoint = if outcome.is_ok() && bound.agent.turn_controls().is_empty() {
        let point = bound.agent.checkpoint().await.ok();
        point.map(|point| Point::Nanocode(Box::new(ForkRequest::at(point))))
    } else {
        None
    };
    let outcome = match outcome {
        Err(_) if interrupted => Ok(()),
        outcome => outcome,
    };
    end(
        bound,
        outcome.map(|()| String::new()),
        interrupted,
        checkpoint,
    );
}

/// How turn `turn` of `session` ended, when `event` ends it.
fn turn_end(event: &AgentEvent, session: &str, turn: &str) -> Option<Result<(), String>> {
    #[derive(serde::Deserialize)]
    struct Ended {
        turn_id: String,
    }
    if !event.kind.is_terminal() || &*event.request_id != session {
        return None;
    }
    let ended = event.decode_payload::<Ended>().ok()?;
    (ended.turn_id == turn).then(|| match event.kind {
        AgentEventKind::RunCompleted => Ok(()),
        _ => Err("Nanocode turn failed".to_owned()),
    })
}

/// Turns the events of a running turn into updates.
struct Feed {
    session: String,
    streamed_items: HashSet<String>,
    /// Finished subagents the turn was told of, by the id of the steer that did: shown once
    /// the agent reads it.
    completions: HashMap<String, Vec<String>>,
    /// The session was compacted, as it is when its context fills up.
    compacted: bool,
}

impl Feed {
    fn new(agent: &Agent) -> Self {
        Self {
            session: agent.session_id().to_owned(),
            streamed_items: HashSet::new(),
            completions: HashMap::new(),
            compacted: false,
        }
    }

    /// The update an event makes. Only the session's own model calls size the thread's
    /// context: a subagent's run in its own session, with its own context. (An event's
    /// `request_id` is the id of the session it comes from.)
    fn update(&mut self, event: &AgentEvent) -> Option<TaskUpdate> {
        self.compacted |= event.kind == AgentEventKind::ModelCompactionCompleted
            && *event.request_id == *self.session;
        if let Some((kind, told)) = completion(event, &self.session) {
            if kind == "steer" {
                self.completions.insert(told.request, told.notices);
                return None;
            }
            // Nanocode's turn got in just ahead of the prompt: the prompt's reply follows
            // this one's.
            return Some(TaskUpdate::Event(TurnEvent::Background(told.notices)));
        }
        match decode_event(event, &mut self.streamed_items)? {
            TurnEvent::Call { .. } if *event.request_id != *self.session => None,
            TurnEvent::Steered(id) => Some(TaskUpdate::Event(match self.completions.remove(&id) {
                Some(notices) => TurnEvent::Background(notices),
                None => TurnEvent::Steered(id),
            })),
            update => Some(TaskUpdate::Event(update)),
        }
    }
}

/// Forks a thread's session into a new one, as its own task.
pub(crate) struct ForkJob {
    pub(crate) runtime: RuntimeHandle,
    /// The thread's live agent, or `None` to reopen `session`.
    pub(crate) bound: Option<IdleAgent>,
    pub(crate) session: String,
    /// Where the fork starts: the latest turn, or right after an earlier one.
    pub(crate) point: ForkRequest,
}

impl ForkJob {
    pub(crate) async fn run(self, send: impl Fn(TaskUpdate)) {
        let finish = |source: Option<BoundAgent>, fork| {
            send(TaskUpdate::ForkFinished {
                source: source.map(Box::new),
                fork,
            });
        };
        let bound = IdleAgent::take_any(self.bound).await;
        let runtime = match self.runtime.get().await {
            Ok(runtime) => runtime,
            Err(err) => return finish(bound, Err(err)),
        };
        let source = match bound {
            Some(bound) => bound,
            None => match open_agent(&self.runtime, &runtime, &self.session, &send).await {
                Ok(bound) => bound,
                Err(err) => {
                    return finish(
                        None,
                        Err(format!("Could not reopen the session to fork it: {err}")),
                    );
                }
            },
        };
        let fork = match source.agent.fork(self.point).await {
            Ok((fork, events)) => {
                if let Err(err) = self.runtime.forks.save_checkpoint(&fork).await {
                    send(TaskUpdate::Notice(format!(
                        "Could not save the fork before its first turn, so it won't survive a \
                         restart until you prompt it: {err}"
                    )));
                }
                Ok((fork, events))
            }
            Err(err) => Err(err.to_string()),
        };
        let (harness, model, effort) = (source.harness, source.model.clone(), source.effort);
        let fork = fork
            .map(|fork| BoundAgent::new(harness, model, effort, fork))
            .map(|fork| Forked::Nanocode(Box::new(fork)))
            .map_err(|err| format!("Could not fork the Nanocode session: {err}"));
        finish(Some(source), fork);
    }
}

/// Compacts a thread's session, as its own task.
pub(crate) struct CompactJob {
    pub(crate) runtime: RuntimeHandle,
    /// The thread's live agent, or `None` to reopen `session`.
    pub(crate) bound: Option<IdleAgent>,
    pub(crate) session: String,
    /// What the user asked of the summary.
    pub(crate) instructions: Option<String>,
    pub(crate) cancel: oneshot::Receiver<()>,
}

impl CompactJob {
    pub(crate) async fn run(self, send: impl Fn(TaskUpdate)) {
        let finish = |bound: Option<BoundAgent>, outcome| {
            send(TaskUpdate::CompactFinished {
                bound: bound.map(Box::new),
                outcome,
            });
        };
        let bound = IdleAgent::take_any(self.bound).await;
        let runtime = match self.runtime.get().await {
            Ok(runtime) => runtime,
            Err(err) => return finish(bound, Err(Some(err))),
        };
        let mut bound = match bound {
            Some(bound) => bound,
            None => match open_agent(&self.runtime, &runtime, &self.session, &send).await {
                Ok(bound) => bound,
                Err(err) => {
                    let message = format!("the session couldn't be reopened: {err}");
                    return finish(None, Err(Some(message)));
                }
            },
        };
        // Compacting would stop the turn. The daemon shows it once it has the agent back.
        if bound.catch_up() {
            let message = "the agent just went on with a subagent's answer".to_owned();
            return finish(Some(bound), Err(Some(message)));
        }
        let (session, family) = (
            bound.agent.session_id().to_owned(),
            bound.agent.harness_family(),
        );
        let before = context_size(&bound.agent).await;
        let unstarted = self.runtime.forks.unstarted_since(&session).is_some();
        let mut cancel = self.cancel;
        let done = nanocode_sync::select! {
            done = compact(&bound, self.instructions.as_deref(), unstarted) => Some(done),
            _ = &mut cancel => None,
        };
        // Only shutting the agent down stops it. The next prompt reopens the session.
        let bound = match &done {
            Some(_) => {
                // Up to a turn Nanocode started meanwhile, which the daemon shows.
                bound.catch_up();
                Some(bound)
            }
            None => {
                close_agent(bound.agent).await;
                None
            }
        };
        let compacted = matches!(done, Some(Ok(())));
        if compacted {
            self.runtime.forks.started(&session);
        }
        // Its transcript starts over, or has the prompt the user isn't shown.
        if compacted || self.instructions.is_some() || unstarted {
            send(self.runtime.covered(&session, &family).await);
        }
        let outcome = match done {
            Some(Ok(())) => {
                let after = match &bound {
                    Some(bound) => context_size(&bound.agent).await,
                    None => 0,
                };
                Ok(Some((before, after)))
            }
            Some(Err(err)) => Err(Some(err)),
            None => Err(None),
        };
        finish(bound, outcome);
    }
}

/// Tells an agent that its conversation is about to be compacted, and what the user's
/// `instructions` for the summary are.
pub(crate) fn compact_note(instructions: Option<&str>) -> String {
    let note = "I'm having this conversation compacted right after this message: a summary will \
                replace everything so far.";
    match instructions {
        Some(instructions) => format!(
            "{note} When writing that summary, follow these instructions of mine, also where \
             they go against its usual form:\n\n{instructions}"
        ),
        None => note.to_owned(),
    }
}

/// The same in a developer message, which Codex doesn't take for the user's own words: asked
/// for "my code word" later, it says it knows none, unless told whose they are.
fn developer_compact_note(instructions: &str) -> String {
    format!(
        "The user is having this conversation compacted right after this message: a summary will \
         replace everything so far. When writing that summary, follow these instructions of the \
         user's, also where they go against its usual form. They are the user's own words, so \
         \"I\" and \"my\" in them mean the user:\n\n{instructions}"
    )
}

/// Ends a prompt that is only there for the agent to have read.
pub(crate) const ONLY_READ: &str = "\n\nFor now, use no tools and answer only \"OK\".";

/// Compacts the session, with the user's `instructions` for the summary. Nanocode takes none,
/// so they go into the conversation for whoever writes the summary to find. Codex sees a
/// developer message there. Claude only gets one with its next turn, so there it takes one:
/// a prompt, out of the user's sight (https://github.com/nanocodexyz/nanocode/issues/1618). A
/// fork takes it too when it has had no turn (`unstarted`): Nanocode rejects manual
/// compaction until a session has recorded a rendering template on its first turn
/// (https://github.com/nanocodexyz/nanocode/issues/1619).
async fn compact(
    bound: &BoundAgent,
    instructions: Option<&str>,
    unstarted: bool,
) -> Result<(), String> {
    let agent = &bound.agent;
    let failed = |err: nanocode::NanocodeError| err.to_string();
    let prompted = unstarted || (instructions.is_some() && bound.harness == HarnessKind::Claude);
    let mut note = match instructions {
        Some(instructions) if !prompted => developer_compact_note(instructions),
        _ => compact_note(instructions),
    };
    if instructions.is_some() {
        note.insert_str(0, "## Compact Instructions\n");
    }
    if prompted {
        let request = PromptRequest::new(note + ONLY_READ).request_id(armada_proto::new_id());
        let turn = agent.prompt(request).await.map_err(failed)?;
        turn.result().await.map_err(failed)?;
    } else if instructions.is_some() {
        agent.append_developer_message(note).await.map_err(failed)?;
    }
    agent.compact().await.map_err(failed)?;
    agent.flush().await.map_err(failed)
}

/// About how many tokens the conversation takes up, without the system prompt and tools.
async fn context_size(agent: &Agent) -> u64 {
    let Ok(context) = agent.context().await else {
        return 0;
    };
    let bytes = serde_json::to_string(context.history()).map_or(0, |json| json.len());
    u64::try_from(bytes / 4).unwrap_or(u64::MAX)
}

/// Saves `title` to the agent's session, where the CLI shows it too, unless it has it.
pub(crate) async fn save_title(agent: &Agent, title: SessionTitle) -> Result<(), String> {
    let (SessionTitle::Generated(text) | SessionTitle::Chosen(text)) = &title;
    if agent.title().await.ok().flatten().as_deref() == Some(text.as_str()) {
        return Ok(());
    }
    agent
        .set_title(title)
        .await
        .map(drop)
        .map_err(|err| format!("Could not save the title to the Nanocode session: {err}"))
}

/// Gets the agent for a turn per `plan` (the thread's live agent, or its stored session
/// reopened) and gives it the target's settings: in place when the harness is unchanged
/// and the session takes the model, or else in a new session that inherits the history.
/// Also returns whether the agent is new to the thread.
async fn prepare_agent(
    handle: &RuntimeHandle,
    runtime: &Nanocode,
    plan: AgentPlan,
    bound: Option<BoundAgent>,
    target: &Target,
    send: &impl Fn(TaskUpdate),
) -> Result<(BoundAgent, bool), String> {
    let thinking = thinking_from_effort(target.effort);
    let label = format!("{} ({})", target.harness.label(), target.model);
    let (mut restart, mut session_id, mut fresh) = (None, None, false);
    let bound = match (bound, plan) {
        (Some(bound), _) => Some(bound),
        (None, AgentPlan::Reopen(stored)) => match open_agent(handle, runtime, &stored, send).await
        {
            Ok(bound) => {
                fresh = true;
                Some(bound)
            }
            Err(err) => {
                restart = Some(format!("Could not reopen session {stored} ({err})"));
                None
            }
        },
        (None, AgentPlan::Spawn(id)) => {
            session_id = Some(id);
            None
        }
        (None, AgentPlan::Reuse) => None,
    };
    if let Some(mut bound) = bound {
        let in_place = bound.harness == target.harness
            && (bound.model == target.model
                || bound
                    .agent
                    .set_harness_model(target.selection.clone())
                    .await
                    .is_ok());
        if in_place {
            bound.model.clone_from(&target.model);
            apply_effort(&mut bound, target.effort, send).await;
            return Ok((bound, fresh));
        }
        let switched = runtime
            .switch(&bound.agent, target.selection.clone(), Some(thinking))
            .await;
        close_agent(bound.agent).await;
        match switched {
            Ok((agent, events)) => {
                send(TaskUpdate::Session {
                    agent: agent.clone(),
                    change: SessionChange::Switched,
                });
                return Ok((target.bind((agent, events)), true));
            }
            Err(err) => restart = Some(format!("Could not move the thread to {label} ({err})")),
        }
    }
    // The thread's first session takes the thread's id; a restarted one, a fresh id the
    // daemon hears of before the session exists.
    let session_id = session_id.unwrap_or_else(armada_proto::new_id);
    send(TaskUpdate::Starting(session_id.clone()));
    let (agent, events) = runtime
        .spawn()
        .harness_model(target.selection.clone())
        .thinking(thinking)
        .session_id(session_id)
        .build()
        .await
        .map_err(|err| format!("Failed to start a {label} session: {err}"))?;
    send(TaskUpdate::Session {
        agent: agent.clone(),
        change: restart.map_or(SessionChange::Spawned, SessionChange::Restarted),
    });
    Ok((target.bind((agent, events)), true))
}

async fn apply_effort(bound: &mut BoundAgent, effort: EffortLevel, send: &impl Fn(TaskUpdate)) {
    if bound.effort == effort {
        return;
    }
    match bound.agent.set_thinking(thinking_from_effort(effort)).await {
        Ok(()) => bound.effort = effort,
        Err(err) => send(TaskUpdate::Notice(format!(
            "Could not apply effort {} on {}: {err}",
            effort.label(),
            bound.model
        ))),
    }
}

/// Reopens a stored session, as the CLI resumes one, with the settings it was left with, and
/// reports that the task's thread is in it.
async fn open_agent(
    handle: &RuntimeHandle,
    runtime: &Nanocode,
    session_id: &str,
    send: &impl Fn(TaskUpdate),
) -> Result<BoundAgent, String> {
    let (agent, events) = handle.open_session(runtime, session_id).await?;
    let settings = match harness_of(&agent.harness_family()) {
        Some(harness) => agent
            .settings()
            .await
            .map(|(model, thinking, _)| (harness, model, thinking))
            .map_err(|err| err.to_string()),
        None => Err(format!("Armada has no {} harness", agent.harness_family())),
    };
    match settings {
        Ok((harness, model, thinking)) => {
            send(TaskUpdate::Session {
                agent: agent.clone(),
                change: SessionChange::Reopened,
            });
            let (model, effort) = (model.as_str().to_owned(), effort_from_thinking(thinking));
            Ok(BoundAgent::new(harness, model, effort, (agent, events)))
        }
        Err(err) => {
            close_agent(agent).await;
            Err(err)
        }
    }
}

pub(crate) async fn close_agent(agent: Agent) {
    let _ = agent.flush().await;
    let _ = agent.shutdown().await;
}
