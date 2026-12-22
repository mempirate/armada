//! Nanocode agents bound to threads, and the tasks that use them off the main loop: turns
//! and forks. A task owns its thread's agent while it runs, and reports back through
//! [`TaskUpdate`]s, handing the agent back when it finishes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jarvis_proto::{EffortLevel, HarnessKind};
use nanocode::{
    Agent, AgentEvents, ClaudeClient, ClaudeHarness, CodexHarness, ForkRequest, ModelSelection,
    Nanocode, OpenAi, PromptRequest, SessionTitle, Thinking, TurnResult, gates,
};
use nanocode_sync::mpsc::UnboundedReceiver;
use nanocode_sync::{OnceCell, oneshot};

use crate::forks::ForkStore;
use crate::models::{effort_from_thinking, thinking_from_effort};
use crate::parts::{TurnEvent, decode_event};
use crate::sessions::harness_of;
use crate::web_search::WebSearch;

/// A Nanocode agent bound to a thread, with the settings last applied to it.
pub(crate) struct BoundAgent {
    pub(crate) harness: HarnessKind,
    pub(crate) model: String,
    pub(crate) effort: EffortLevel,
    pub(crate) agent: Agent,
    pub(crate) events: AgentEvents,
}

/// One Nanocode runtime per workspace, built on first use; all share the daemon's gate
/// store, so one session catalog sees every workspace's sessions.
pub(crate) struct Runtimes {
    gates: gates::SharedGates,
    forks: ForkStore,
    /// What agents learn about the app their replies show in ([`surface_instructions`]).
    instructions: Arc<str>,
    cells: HashMap<PathBuf, Arc<OnceCell<Nanocode>>>,
}

impl Runtimes {
    /// Runtimes whose agents keep images they show in `shown`.
    pub(crate) fn new(gates: gates::SharedGates, forks: ForkStore, shown: &Path) -> Self {
        Self {
            gates,
            forks,
            instructions: surface_instructions(shown).into(),
            cells: HashMap::new(),
        }
    }

    pub(crate) fn for_workspace(&mut self, workspace: &Path) -> RuntimeHandle {
        RuntimeHandle {
            gates: Arc::clone(&self.gates),
            forks: self.forks.clone(),
            instructions: Arc::clone(&self.instructions),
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
    workspace: PathBuf,
    cell: Arc<OnceCell<Nanocode>>,
}

impl RuntimeHandle {
    pub(crate) async fn get(&self) -> Result<Nanocode, String> {
        self.cell
            .get_or_try_init(|| build_runtime(&self.workspace, &self.gates, &self.instructions))
            .await
            .cloned()
            .map_err(|err| {
                format!(
                    "Could not start Nanocode in {}: {err}",
                    self.workspace.display()
                )
            })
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

/// What every agent learns about where its replies show, after its harness's own system
/// prompt (Claude Code's says "in a terminal"). Nanocode adds it to Claude's system prompt
/// and sends it to Codex as a developer message; reopened sessions get it as it is now.
/// `shown` is where images that don't belong to a project last.
pub(crate) fn surface_instructions(shown: &Path) -> String {
    format!(
        "\
# Where your replies show
Your replies show in JARVIS, a desktop app, not a terminal. It renders GitHub-flavored Markdown.
- `@path` in the user's message names a file, or a folder when it ends in `/`, relative to your \
working directory (`@\"a path\"` if it has spaces). Its contents aren't included: read it when the \
request depends on them.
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
one diagram for each part that needs detail, each with a sentence on what it shows.",
        shown.display()
    )
}

async fn build_runtime(
    workspace: &Path,
    gate_store: &gates::SharedGates,
    instructions: &Arc<str>,
) -> crate::Result<Nanocode> {
    let (store, logs) = gates::gate_sessions(
        Arc::clone(gate_store),
        Arc::new(gates::ClaudeExtract::new(Vec::new())),
    );
    let store = nanocode::session_store(store)?;
    // Native tools rather than code mode: the models call their harness's own tools
    // directly, in parallel, instead of wrapping each call in an `exec` script. Direct
    // mode drops the subagent tools unless they're asked for. See plans/NATIVE-TOOLS.md.
    //
    // Nanocode leaves its web search out of Codex's direct mode, so JARVIS adds its own (see
    // `web_search.rs`).
    let openai = OpenAi::default();
    let codex_tools = nanocode::Tools::builder()
        .tool(WebSearch::new(&openai))
        .build()?;
    Ok(Nanocode::builder()
        .workspace(workspace)
        .openai(
            CodexHarness::from(openai)
                .tools(codex_tools)
                .direct_tools_for(|_| true)
                .direct_subagents(true),
        )
        .claude(
            ClaudeHarness::from(ClaudeClient::default())
                .direct_tools_for(|_| true)
                .direct_subagents(true),
        )
        .without_cua()
        .runner_management(false)
        .durability(store)
        .gate_turns(Arc::clone(logs.facts()))
        .thinking(Thinking::Low)
        .instructions(Arc::clone(instructions))
        .build_async()
        .await?)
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
    /// `outcome` is the turn's final message, or an error ready to show. `interrupted` when
    /// the user stopped the turn (`outcome` is then what it had said). `checkpoint` is the
    /// turn's result when the session can fork from right after it.
    TurnFinished {
        bound: Option<Box<BoundAgent>>,
        outcome: Result<String, String>,
        interrupted: bool,
        checkpoint: Option<Box<TurnResult>>,
    },
    /// `source` is the forked thread's agent, handed back.
    ForkFinished {
        source: Option<Box<BoundAgent>>,
        fork: Result<Box<BoundAgent>, String>,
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
            Self::TurnFinished { bound: agent, .. } => agent.iter().map(|b| bound(b)).collect(),
            Self::ForkFinished { source, fork } => source
                .iter()
                .chain(fork.as_ref().ok())
                .map(|b| bound(b))
                .collect(),
            Self::Starting(session) => vec![session.clone()],
            Self::Event(_)
            | Self::Notice(_)
            | Self::SteerRefused(_)
            | Self::SteerWithdrawn { .. } => Vec::new(),
        }
    }

    /// Whether this is a task's last update.
    pub(crate) const fn is_final(&self) -> bool {
        matches!(self, Self::TurnFinished { .. } | Self::ForkFinished { .. })
    }

    /// Shuts down the agents an update hands back, for a task whose thread is gone.
    pub(crate) fn release(self) {
        let agents = match self {
            Self::TurnFinished { bound, .. } => vec![bound],
            Self::ForkFinished { source, fork } => vec![source, fork.ok()],
            Self::Event(_)
            | Self::Notice(_)
            | Self::Starting(_)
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

/// What the daemon tells a running turn about the prompts the user steers it with.
pub(crate) enum SteerCommand {
    /// Adds prompt `id` to the turn; the agent reads it at its next step.
    Send {
        id: String,
        prompt: nanocode::backend::Prompt,
    },
    /// Takes steer `id` back, if the agent hasn't read it yet.
    Withdraw(String),
}

/// One Nanocode turn, run as its own task so a long turn never blocks the main loop.
pub(crate) struct TurnJob {
    pub(crate) runtime: RuntimeHandle,
    pub(crate) plan: AgentPlan,
    pub(crate) bound: Option<BoundAgent>,
    pub(crate) target: Target,
    pub(crate) prompt: nanocode::backend::Prompt,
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
            title,
            mut cancel,
            mut steers,
        } = self;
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

        // A request id and an acknowledged prompt, as the Nanocode CLI sends them: with them,
        // the turn after an interrupted one settles the stopped tool calls (as of unknown
        // outcome) instead of failing with "TurnGate may not move from executing to gated".
        // See https://github.com/nanocodexyz/nanocode/issues/1597.
        let request = PromptRequest::new(prompt).request_id(jarvis_proto::new_id());
        let turn = match bound.agent.prompt(request).await {
            Ok(turn) => turn,
            Err(err) => return finish(Some(bound), Err(format!("Prompt rejected: {err}"))),
        };
        if let Err(err) = bound.agent.acknowledge().await {
            send(TaskUpdate::Notice(format!(
                "Could not save the prompt before the turn: {err}"
            )));
        }

        let mut streamed_items = HashSet::new();
        let session = bound.agent.session_id().to_owned();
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
                    if let Some(update) = turn_update(&event, &session, &mut streamed_items) {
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
            if let Some(update) = turn_update(&event, &session, &mut streamed_items) {
                send(update);
            }
        }
        let _ = bound.agent.flush().await;
        let (outcome, checkpoint) = match outcome {
            Err(_) if interrupted => (Ok(String::new()), None),
            Ok(result) => {
                handle.forks.started(bound.agent.session_id());
                // Only a turn with a boundary can be forked from, as in the Nanocode CLI.
                let checkpoint = result
                    .boundary()
                    .is_some()
                    .then(|| Box::new(result.clone()));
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
    }
}

/// The update an event of a turn in `session` makes. Only the session's own model calls
/// size the thread's context: a subagent's run in its own session, with its own context.
/// (An event's `request_id` is the id of the session it comes from.)
fn turn_update(
    event: &nanocode::agent::events::AgentEvent,
    session: &str,
    streamed_items: &mut HashSet<String>,
) -> Option<TaskUpdate> {
    match decode_event(event, streamed_items)? {
        TurnEvent::Context(_) if &*event.request_id != session => None,
        update => Some(TaskUpdate::Event(update)),
    }
}

/// Forks a thread's session into a new one, as its own task.
pub(crate) struct ForkJob {
    pub(crate) runtime: RuntimeHandle,
    /// The thread's live agent, or `None` to reopen `session`.
    pub(crate) bound: Option<BoundAgent>,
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
        let runtime = match self.runtime.get().await {
            Ok(runtime) => runtime,
            Err(err) => return finish(self.bound, Err(err)),
        };
        let source = match self.bound {
            Some(bound) => bound,
            None => match open_agent(&self.runtime, &runtime, &self.session).await {
                Ok(bound) => {
                    send(TaskUpdate::Session {
                        agent: bound.agent.clone(),
                        change: SessionChange::Reopened,
                    });
                    bound
                }
                Err(err) => {
                    return finish(
                        None,
                        Err(format!("Could not reopen the session to fork it: {err}")),
                    );
                }
            },
        };
        let fork = match source.agent.fork(self.point).await {
            Ok((fork, _)) => self.runtime.forks.keep(&runtime, fork).await,
            Err(err) => Err(err.to_string()),
        };
        let fork = fork
            .map(|(agent, events)| {
                Box::new(BoundAgent {
                    harness: source.harness,
                    model: source.model.clone(),
                    effort: source.effort,
                    agent,
                    events,
                })
            })
            .map_err(|err| format!("Could not fork the Nanocode session: {err}"));
        finish(Some(source), fork);
    }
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
        (None, AgentPlan::Reopen(stored)) => match open_agent(handle, runtime, &stored).await {
            Ok(bound) => {
                send(TaskUpdate::Session {
                    agent: bound.agent.clone(),
                    change: SessionChange::Reopened,
                });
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
                let bound = BoundAgent {
                    harness: target.harness,
                    model: target.model.clone(),
                    effort: target.effort,
                    agent,
                    events,
                };
                return Ok((bound, true));
            }
            Err(err) => restart = Some(format!("Could not move the thread to {label} ({err})")),
        }
    }
    // The thread's first session takes the thread's id; a restarted one, a fresh id the
    // daemon hears of before the session exists.
    let session_id = session_id.unwrap_or_else(jarvis_proto::new_id);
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
    let bound = BoundAgent {
        harness: target.harness,
        model: target.model.clone(),
        effort: target.effort,
        agent,
        events,
    };
    Ok((bound, true))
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

/// Reopens a stored session, as the CLI resumes one, with the settings it was left with.
async fn open_agent(
    handle: &RuntimeHandle,
    runtime: &Nanocode,
    session_id: &str,
) -> Result<BoundAgent, String> {
    let (agent, events) = handle.open_session(runtime, session_id).await?;
    let settings = match harness_of(&agent.harness_family()) {
        Some(harness) => agent
            .settings()
            .await
            .map(|(model, thinking, _)| (harness, model, thinking))
            .map_err(|err| err.to_string()),
        None => Err(format!("JARVIS has no {} harness", agent.harness_family())),
    };
    match settings {
        Ok((harness, model, thinking)) => Ok(BoundAgent {
            harness,
            model: model.as_str().to_owned(),
            effort: effort_from_thinking(thinking),
            agent,
            events,
        }),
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
