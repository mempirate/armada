//! `armadad`: a runner that owns Nanocode agents for any number of workspaces and serves
//! their threads to clients over JSON lines. One main loop owns all state; everything that
//! waits (turns, forks, Nanocode's store, the disk) runs as a task that reports back to it.

// Proving `Send` for a spawned turn task walks Nanocode's deeply nested spawn future.
#![recursion_limit = "256"]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use antigravity::{AntigravityCompact, AntigravityFork, AntigravityTurn, Conversation, Setup};
use armada_proto::{
    ArtifactSnapshot, ArtifactStorage, Attachment, ChatMessage, ClientRequest, CommentAuthor,
    EffortLevel, HarnessKind, ImageSource, MAX_MARKDOWN_FILE_BYTES, MAX_SHOWN_IMAGE_BYTES,
    MessagePart, MessageRole, ModelEntry, ModelProvider, QueuedPrompt, ServerEvent, SkillSummary,
    ThreadRef, ThreadSnapshot, ThreadStatus, ToolKind, ToolState, TurnChanges, TurnSpeed,
    Unstaged, UsageLimits, WorkspaceSummary, b64, image_mime, is_id, is_markdown_path, new_id,
    normalize_title, prompt_title, unix_now, workspace_name,
};
use artifacts::{ArtifactStore, UpdateError};
use attachments::AttachmentStore;
use nanocode::durability::{SessionRecord, SessionSummary, TranscriptItem};
use nanocode::{Agent, ForkRequest, SessionTitle, gates};
use nanocode_sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use nanocode_sync::oneshot;

use acp::Acp;
use agents::{
    AgentPlan, BoundAgent, CompactJob, ForkJob, Forked, IdleAgent, Point, RuntimeHandle, Runtimes,
    SessionChange, SteerCommand, Target, TaskUpdate, TurnJob, close_agent, surface_instructions,
};
use clients::{Client, ClientId, Clients, spawn_client_io};
use context::ContextLog;
use files::FileIndex;
use forks::{ForkStore, Keep};
use mcp::ThreadServer;
use models::{default_model, model_entry, model_name, model_selection};
use openrouter::OpenRouter;
use parts::{
    CallTime, TurnEvent, apply_event, distinct_ids, finish_message, replay_id, replay_steered,
    tool_mut,
};
use registry::{Registry, RegistryWriter, ThreadEntry, ThreadSettings};
use sessions::{SessionCatalog, StoredSession, antigravity_threads, group_threads, new_items};

mod acp;
mod agents;
mod agy;
mod antigravity;
mod artifact_share;
mod artifact_tools;
mod artifacts;
mod attachments;
mod clients;
mod context;
mod files;
mod forks;
mod git;
mod mcp;
#[cfg(test)]
mod mock_agy;
mod models;
mod openrouter;
mod parts;
mod registry;
mod sessions;
mod skills;
mod subagents;
mod threads;
mod usage;
mod web_search;

pub use mcp::{serve_artifact_tools, serve_thread_tools};
pub use models::build_model_catalog;
pub use skills::discover_skills;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, BoxError>;

/// Where the daemon keeps its state, `$ARMADA_HOME` or `~/.armada`: Nanocode's gate store
/// (`gates.sqlite`) and Armada's thread registry (`threads.json`).
pub fn default_home() -> PathBuf {
    armada_proto::armada_home()
}

/// The linked git worktree name (omitted for the main checkout) and current git branch
/// checked out in `workspace`, read directly from `.git` / `HEAD`.
pub fn discover_git_info(workspace: &Path) -> (Option<String>, Option<String>) {
    let Some((git_dir, linked_worktree)) = workspace.ancestors().find_map(|dir| {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some((dot_git, None));
        }
        if dot_git.is_file() {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let target = text
                .lines()
                .find_map(|line| line.trim().strip_prefix("gitdir:"))?
                .trim();
            if target.is_empty() {
                return None;
            }
            let path = Path::new(target);
            let git_dir = if path.is_absolute() {
                path.to_path_buf()
            } else {
                dir.join(path)
            };
            let worktree = (git_dir.parent().and_then(Path::file_name)
                == Some(std::ffi::OsStr::new("worktrees")))
            .then(|| {
                git_dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty() && *name != "main")
                    .map(str::to_owned)
            })
            .flatten();
            return Some((git_dir, worktree));
        }
        None
    }) else {
        return (None, None);
    };
    let branch = std::fs::read_to_string(git_dir.join("HEAD"))
        .ok()
        .and_then(|head| {
            let head = head.trim();
            head.strip_prefix("ref: refs/heads/")
                .filter(|branch| !branch.is_empty())
                .map(str::to_owned)
        });
    (linked_worktree, branch)
}

/// Replaces the file at `path` with `bytes` in one step, so it's never half written.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// `~/x` as `$HOME/x`, made absolute and checked to be a directory.
fn resolve_workspace(path: &str) -> std::result::Result<PathBuf, String> {
    let path = path.trim();
    let expanded = match path.strip_prefix("~") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
            PathBuf::from(home).join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    };
    let canonical = expanded
        .canonicalize()
        .map_err(|err| format!("Can't open {}: {err}", expanded.display()))?;
    if canonical.is_dir() {
        Ok(canonical)
    } else {
        Err(format!("{} is not a directory", canonical.display()))
    }
}

/// Everything the main loop reacts to. Only the main loop touches `DaemonState`.
pub(crate) enum Inbox {
    Connected(ClientId, Client),
    Disconnected(ClientId),
    Request(ClientId, ClientRequest),
    /// A client's `OpenWorkspace` for the path it sent, resolved off the main loop.
    WorkspaceOpened(ClientId, String, std::result::Result<PathBuf, String>),
    /// The answer to a client's request, found off the main loop.
    Answer(ClientId, ServerEvent),
    /// How a client's `SwitchBranch` of this workspace went.
    Switched(ClientId, PathBuf, std::result::Result<(), String>),
    /// How a client's `PullBranch` of this workspace went.
    Pulled(ClientId, PathBuf, std::result::Result<String, String>),
    /// A workspace's skills and git branch, rescanned.
    WorkspaceScanned(PathBuf, WorkspaceState),
    /// What the turn that ended with this message changed.
    Counted {
        thread_id: String,
        message_id: String,
        changes: TurnChanges,
    },
    /// An update from the task with this id.
    Task(u64, TaskUpdate),
    /// Nanocode started a turn in this session, whose agent was idle.
    Woke(String),
    /// News of a subagent of some thread's agent.
    Subagent(subagents::Report),
    /// A thread's agent lists, reads or messages other threads.
    Threads(threads::Request),
    /// A thread's agent creates, reads, updates, lists or replies to comments on artifacts.
    Artifacts(artifact_tools::Request),
    /// Tailscale Serve finished configuring `/a` for artifact sharing off the main loop.
    TailscaleShareReady {
        seq: u64,
        result: std::result::Result<String, String>,
    },
    /// A fresh listing of Nanocode's sessions.
    Sessions(Vec<SessionSummary>),
    /// A restored thread's history, read from its sessions' transcripts.
    History {
        thread_id: String,
        messages: std::result::Result<Vec<ChatMessage>, String>,
        /// The turns to go back to (see [`forks::Kept::points`]).
        points: BTreeMap<String, String>,
    },
    Notice {
        thread_id: String,
        text: String,
    },
    /// The models Antigravity offers, fetched (or not) off the main loop.
    AntigravityModels(std::result::Result<Vec<ModelEntry>, String>),
    /// OpenRouter's models that Armada lists, described (or not) off the main loop.
    OpenRouterModels(std::result::Result<Vec<ModelEntry>, String>),
    /// A harness/provider's usage limits, fetched (or not) off the main loop.
    Usage(
        HarnessKind,
        ModelProvider,
        std::result::Result<UsageLimits, String>,
    ),
    /// Time to refresh usage limits that have gone stale.
    UsageTick,
    /// Ctrl-C or SIGTERM: stop the running turns, then exit (see [`DaemonState::shut_down`]).
    Shutdown,
    /// The running turns took too long to stop: exit without them.
    ShutdownDeadline,
}

/// How long a shutdown waits for running turns to stop.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// How often connected clients see usage limits refreshed while nothing else prompts it.
const USAGE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// The least time between two fetches of one harness's usage limits.
const USAGE_MIN_AGE: Duration = Duration::from_secs(20);

/// The least time between two looks at workspaces' files while turns run.
const TOOL_RESCAN: Duration = Duration::from_secs(2);

/// The least time between two fetches of Antigravity's or OpenRouter's models, checked as
/// clients connect.
const MODELS_MIN_AGE: Duration = Duration::from_secs(60 * 60);

/// Something fetched off the main loop now and then, like one harness's usage limits.
#[derive(Default)]
struct Fetch {
    last: Option<Instant>,
    in_flight: bool,
    /// The last error, logged only when it changes.
    error: Option<String>,
}

impl Fetch {
    /// Whether to fetch now, which is then on its way: not when it is already, or when what
    /// there is is fresher than `min_age`.
    fn begin(&mut self, min_age: Duration) -> bool {
        let fresh = self.last.is_some_and(|at| at.elapsed() < min_age);
        if self.in_flight || fresh {
            return false;
        }
        self.in_flight = true;
        true
    }

    /// Takes what fetching `what` gave; `None` when it failed.
    fn end<T>(&mut self, what: &str, fetched: std::result::Result<T, String>) -> Option<T> {
        self.in_flight = false;
        self.last = Some(Instant::now());
        match fetched {
            Ok(fetched) => {
                self.error = None;
                Some(fetched)
            }
            Err(err) => {
                if self.error.as_ref() != Some(&err) {
                    eprintln!("armadad: {what} unavailable: {err}");
                    self.error = Some(err);
                }
                None
            }
        }
    }
}

/// What a thread's title is, which decides whether its first prompt names it and how
/// Nanocode records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleKind {
    /// "New thread": the first prompt names the thread.
    Placeholder,
    /// Taken from the first prompt or a session.
    Generated,
    /// Typed by the user.
    Chosen,
}

struct ThreadRecord {
    snapshot: ThreadSnapshot,
    /// The thread's Nanocode sessions, oldest first; it continues the last one. A thread
    /// moves to a new session when it switches harness.
    sessions: Vec<String>,
    /// The thread's session in Antigravity, which has it instead of a Nanocode one. A thread
    /// moves between the two with the first turn after its harness changed.
    antigravity: Option<String>,
    /// The idle agent; a running task owns it until it finishes.
    agent: Option<IdleAgent>,
    /// The thread's live agent, kept while a task owns it (e.g. to save a title mid-turn).
    handle: Option<Agent>,
    task: Option<RunningTask>,
    /// A session the running task is starting and hasn't reported yet.
    starting: Option<String>,
    title: TitleKind,
    /// How many messages between threads, each prompted by the last, led to what the thread
    /// works on; 0 once the user prompts it.
    hops: u32,
    /// The point right after each turn the thread can fork or roll back to, by the turn's
    /// assistant message's id: turns in the current conversation, and with Nanocode only those
    /// run since armadad started.
    turns: HashMap<String, Point>,
    /// Sessions the thread left behind by rolling back (see [`ThreadEntry::dropped`]).
    dropped: Vec<String>,
    /// A restored thread's prompt images (see [`ThreadEntry::attachments`]), until its
    /// history arrives to show them on.
    restored_attachments: Option<BTreeMap<usize, Vec<Attachment>>>,
    /// A restored thread's steers (see [`ThreadEntry::steers`]), until its history arrives.
    restored_steers: Option<BTreeMap<usize, String>>,
    /// What a restored thread's turns changed (see [`ThreadEntry::changes`]), until its history
    /// arrives.
    restored_changes: Option<BTreeMap<usize, TurnChanges>>,
    /// A restored thread's history hasn't arrived yet: keeping what the thread shows would
    /// replace it, and actions that need the transcript wait for it.
    history_pending: bool,
    /// The running task's session was compacted: how much of its transcript the thread's
    /// messages cover once the task ends (see [`TaskUpdate::Covered`]).
    covered: Option<usize>,
    context: ContextLog,
    /// Queued prompts that carry pending artifact comment messages (`prompt_id -> (artifact_id,
    /// message_ids)`). Messages are marked dispatched ONLY when a turn actually starts or a steer
    /// is read, so removing/interrupting/shutting down never loses comments.
    queued_dispatches: HashMap<String, (String, Vec<String>)>,
    /// Last revision of each artifact this thread's agent has seen or been notified of.
    seen_artifacts: HashMap<String, u64>,
}

impl ThreadRecord {
    fn new(snapshot: ThreadSnapshot, title: TitleKind) -> Self {
        Self {
            snapshot,
            sessions: Vec::new(),
            antigravity: None,
            agent: None,
            handle: None,
            task: None,
            starting: None,
            title,
            hops: 0,
            turns: HashMap::new(),
            dropped: Vec::new(),
            restored_attachments: None,
            restored_steers: None,
            restored_changes: None,
            history_pending: false,
            covered: None,
            context: ContextLog::default(),
            queued_dispatches: HashMap::new(),
            seen_artifacts: HashMap::new(),
        }
    }

    /// The images of the thread's prompts, by the prompt's place among its user messages.
    fn prompt_attachments(&self) -> BTreeMap<usize, Vec<Attachment>> {
        if let Some(restored) = &self.restored_attachments {
            return restored.clone();
        }
        self.snapshot
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .enumerate()
            .filter(|(_, m)| !m.attachments.is_empty())
            .map(|(n, m)| (n, m.attachments.clone()))
            .collect()
    }

    /// The thread's steers by their place among its user messages, with their text.
    fn steer_prompts(&self) -> BTreeMap<usize, String> {
        if let Some(restored) = &self.restored_steers {
            return restored.clone();
        }
        self.snapshot
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .enumerate()
            .filter(|(_, m)| m.steered)
            .map(|(n, m)| (n, m.content.clone()))
            .collect()
    }

    /// What the thread's turns changed, by how many user messages came before their end.
    fn turn_changes(&self) -> BTreeMap<usize, TurnChanges> {
        if let Some(restored) = &self.restored_changes {
            return restored.clone();
        }
        let mut prompts = 0;
        let mut all: BTreeMap<_, TurnChanges> = BTreeMap::new();
        for message in &self.snapshot.messages {
            prompts += usize::from(message.role == MessageRole::User);
            if let Some(changes) = &message.changes {
                *all.entry(prompts).or_default() += changes;
            }
        }
        all
    }

    /// The ids of every image the thread shows or will send.
    fn attachment_ids(&self) -> impl Iterator<Item = &str> {
        let messages = self.snapshot.messages.iter().flat_map(|m| &m.attachments);
        let queued = self.snapshot.queued.iter().flat_map(|p| &p.attachments);
        let restored = self
            .restored_attachments
            .iter()
            .flat_map(|r| r.values().flatten());
        messages
            .chain(queued)
            .chain(restored)
            .map(|a| a.id.as_str())
    }

    fn workspace(&self) -> PathBuf {
        PathBuf::from(&self.snapshot.workspace)
    }

    fn edits(&mut self) -> Option<&mut parts::Edits> {
        Some(&mut self.task.as_mut()?.counter.as_mut()?.edits)
    }

    fn record_artifact_write(&mut self, snapshot: &ArtifactSnapshot) {
        if let ArtifactStorage::Repo { path } = &snapshot.summary.storage
            && snapshot.summary.workspace == self.snapshot.workspace
            && let Some(edits) = self.edits()
        {
            edits.completed.insert(path.clone());
        }
    }

    fn plan(&self) -> AgentPlan {
        match (&self.agent, self.sessions.last()) {
            (Some(_), _) => AgentPlan::Reuse,
            (None, Some(session)) => AgentPlan::Reopen(session.clone()),
            // The first session takes the thread's id, unless an edit dropped it.
            (None, None) if self.dropped.contains(&self.snapshot.id) => AgentPlan::Spawn(new_id()),
            (None, None) => AgentPlan::Spawn(self.snapshot.id.clone()),
        }
    }

    /// The title to save to the thread's sessions; a placeholder isn't saved.
    fn session_title(&self) -> Option<SessionTitle> {
        let title = self.snapshot.title.clone();
        match self.title {
            TitleKind::Placeholder => None,
            TitleKind::Generated => Some(SessionTitle::Generated(title)),
            TitleKind::Chosen => Some(SessionTitle::Chosen(title)),
        }
    }

    fn registry_entry(&self) -> ThreadEntry {
        ThreadEntry {
            workspace: self.workspace(),
            sessions: self.sessions.clone(),
            antigravity: self.antigravity.clone(),
            title: (self.title != TitleKind::Placeholder).then(|| self.snapshot.title.clone()),
            title_chosen: self.title == TitleKind::Chosen,
            closed: false,
            dropped: self.dropped.clone(),
            settings: Some(ThreadSettings {
                harness: self.snapshot.harness,
                model: self.snapshot.model.clone(),
                effort: self.snapshot.effort,
            }),
            archived: self.snapshot.archived,
            seen_at: self.snapshot.seen_at,
            attachments: self.prompt_attachments(),
            steers: self.steer_prompts(),
            changes: self.turn_changes(),
            parent: self.snapshot.parent.clone(),
            context_tokens: self.snapshot.context_tokens,
            used: self.context.total,
            calls: self.context.total_calls,
        }
    }

    /// The index of the assistant message that ends message `message_id`'s turn: the
    /// message itself, or a prompt's reply.
    fn turn_end(&self, message_id: &str) -> std::result::Result<usize, &'static str> {
        let messages = &self.snapshot.messages;
        let at = messages
            .iter()
            .position(|m| m.id == message_id)
            .ok_or("Message not found")?;
        let end = match messages[at].role {
            MessageRole::Assistant => Some(at),
            MessageRole::User => (at + 1..messages.len())
                .find(|&i| messages[i].role != MessageRole::System)
                .filter(|&i| messages[i].role == MessageRole::Assistant),
            MessageRole::System | MessageRole::Tool => None,
        };
        end.filter(|&i| !messages[i].streaming)
            .ok_or("That message has no finished turn to go back to")
    }

    /// Where to fork from right after the turn ending at message `end`.
    fn rewind_point(&self, end: usize) -> std::result::Result<Point, &'static str> {
        let point = self.turns.get(&self.snapshot.messages[end].id).cloned();
        point.ok_or(if self.antigravity.is_some() {
            "Antigravity can only go back to turns that said something, and not to before a \
             switch to it"
        } else {
            UNAVAILABLE_POINT
        })
    }

    /// Whether the thread has a conversation, which its next turn goes on with.
    fn started(&self) -> bool {
        self.antigravity.is_some() || !self.sessions.is_empty()
    }

    /// Leaves the thread's conversation, for a new one that starts without it. Returns the
    /// sessions it was in.
    fn leave(&mut self) -> Vec<String> {
        if let Some(bound) = self.agent.take() {
            nanocode_executor::spawn(close_agent(bound.agent));
        }
        self.handle = None;
        self.forget_turns();
        self.snapshot.nanocode_session_id = None;
        self.snapshot.context_tokens = None;
        self.context.changed();
        self.snapshot.subagents.clear();
        self.seen_artifacts.clear();
        let mut left = std::mem::take(&mut self.sessions);
        self.dropped.extend(left.iter().cloned());
        left.extend(self.antigravity.take());
        left
    }

    /// Makes the turns so far, which the thread's new conversation doesn't have, none to go
    /// back to.
    fn forget_turns(&mut self) {
        self.turns.clear();
        for msg in &mut self.snapshot.messages {
            msg.rewind_point = false;
        }
    }

    /// Adds the message the running turn's reply streams into.
    fn begin_reply(&mut self) {
        let snap = &mut self.snapshot;
        snap.messages.push(ChatMessage {
            harness: Some(snap.harness),
            model: Some(snap.model.clone()),
            streaming: true,
            sent_at: Some(unix_now()),
            ..ChatMessage::new(new_id(), MessageRole::Assistant, String::new())
        });
    }

    /// Ends the running turn's reply so far (dropping it if it said nothing yet) with
    /// `messages`: the rest of the turn streams into a new one after them.
    fn split_reply(&mut self, messages: impl IntoIterator<Item = ChatMessage>) {
        let now = Instant::now();
        let started = self.task.as_mut().map(|task| {
            task.showed = true;
            std::mem::replace(&mut task.started, now)
        });
        let shown = &mut self.snapshot.messages;
        let mut waiting = Vec::new();
        if let Some(msg) = shown.last_mut().filter(|m| m.streaming) {
            // What a subagent asks for stays open, and goes along.
            waiting = msg.waiting().cloned().map(MessagePart::Tool).collect();
            msg.parts.retain(|part| !waiting.contains(part));
            if msg.content.is_empty() && msg.parts.is_empty() {
                shown.pop();
            } else {
                let duration_ms =
                    started.map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
                finish_message(msg, Ok(String::new()), duration_ms);
            }
        }
        shown.extend(messages);
        self.begin_reply();
        if let Some(reply) = self.snapshot.messages.last_mut() {
            reply.parts = waiting;
        }
    }

    /// The running turn's reply, which is always the last message.
    fn reply(&mut self) -> Option<&mut ChatMessage> {
        let last = self.snapshot.messages.last_mut();
        last.filter(|m| m.streaming && m.role == MessageRole::Assistant)
    }

    /// Times the first thing the running turn shows, and returns what tells clients.
    fn time_first(&mut self) -> Option<ServerEvent> {
        let task = self.task.as_mut().filter(|task| !task.showed)?;
        task.showed = true;
        let first_ms = u64::try_from(task.started.elapsed().as_millis()).ok();
        self.time(|speed| speed.first_ms = first_ms)
    }

    /// Adds a model call that wrote `output` tokens in `time` to the running turn's speed, and
    /// returns what tells clients.
    fn time_call(&mut self, output: u64, time: CallTime) -> Option<ServerEvent> {
        self.time(|speed| {
            speed.calls += 1;
            speed.output += output;
            speed.model_ms += time.took_ms;
            if let Some(first_ms) = time.first_ms {
                speed.timed_calls += 1;
                speed.waits_ms += first_ms;
            }
        })
    }

    fn time(&mut self, add: impl FnOnce(&mut TurnSpeed)) -> Option<ServerEvent> {
        let thread_id = self.snapshot.id.clone();
        let reply = self.reply()?;
        let speed = reply.speed.get_or_insert_default();
        add(speed);
        Some(ServerEvent::TurnTimed {
            thread_id,
            speed: *speed,
            message_id: reply.id.clone(),
        })
    }

    /// Drops the messages after index `keep` (and the fork points of those).
    fn truncate_after(&mut self, keep: usize) {
        self.snapshot.messages.truncate(keep + 1);
        let kept: HashSet<&str> = self
            .snapshot
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        self.turns.retain(|id, _| kept.contains(id.as_str()));
    }
}

/// Why a turn can't be forked or rolled back to.
const UNAVAILABLE_POINT: &str = "Armada can only go back to turns it ran since armadad started, \
     and not to before a switch to another harness";

struct RunningTask {
    id: u64,
    started: Instant,
    kind: TaskKind,
    /// Sending on this interrupts a turn (`InterruptTurn`), which then finishes as usual;
    /// dropping it (e.g. by closing the thread) shuts the turn down.
    cancel: Option<oneshot::Sender<()>>,
    steering: Steering,
    /// Counts what a turn changes.
    counter: Option<git::Counter>,
    /// Another thread's turn ran in the same workspace meanwhile.
    shared: bool,
    /// The turn showed something, or `started` moved on without it.
    showed: bool,
}

impl RunningTask {
    /// Task `id`, with the task's end of its interrupt.
    fn new(id: u64, kind: TaskKind) -> (Self, oneshot::Receiver<()>) {
        let (cancel_tx, cancel) = oneshot::channel();
        let task = Self {
            id,
            started: Instant::now(),
            kind,
            cancel: Some(cancel_tx),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        };
        (task, cancel)
    }

    /// Task `id`, running a turn, with the turn's ends of its interrupt and its steers.
    fn turn(id: u64) -> (Self, oneshot::Receiver<()>, UnboundedReceiver<SteerCommand>) {
        let (mut task, cancel) = Self::new(id, TaskKind::Turn);
        let (steer_tx, steers) = unbounded_channel();
        task.steering.tx = Some(steer_tx);
        (task, cancel, steers)
    }
}

/// Antigravity, as the user's own `agy` runs it.
struct Antigravity {
    acp: Acp,
    setup: Setup,
    /// Where its models are kept between runs.
    cache: PathBuf,
    fetch: Fetch,
}

/// The prompts a running turn is steered with.
#[derive(Default)]
struct Steering {
    /// To the turn; `None` for tasks that aren't turns.
    tx: Option<UnboundedSender<SteerCommand>>,
    /// The steers sent to the turn that the agent hasn't read yet, by id.
    sent: HashMap<String, UserPrompt>,
    /// The steers the user took back that the turn hasn't answered for yet.
    withdrawing: HashSet<String>,
}

/// Why a thread restored just now can't be forked, compacted or read yet.
const LOADING: &str = "Its history is still loading: try again in a moment";

/// What the message that stands for a compaction says while it runs, and after.
const COMPACTING: &str = "Compacting the conversation…";
const COMPACTED: &str = "Compacted the conversation";

enum TaskKind {
    Turn,
    /// Forking the thread into a new one with this id, from right after the message with
    /// id `upto` (else its latest turn).
    Fork {
        new_thread_id: String,
        title: Option<String>,
        upto: Option<String>,
    },
    /// Rolling the thread back, in place, to right after the message with id `upto`, then
    /// running `prompt` there (an edit) if any.
    Rewind {
        upto: String,
        prompt: Option<UserPrompt>,
    },
    /// Compacting the thread's session, shown by its last message.
    Compact,
}

/// A prompt as the user (or thread `from`) sent it: its text, images, and optional pending
/// artifact comment dispatch metadata (marked dispatched only when a turn actually starts).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct UserPrompt {
    text: String,
    attachments: Vec<Attachment>,
    from: Option<ThreadRef>,
    dispatch: Option<(String, Vec<String>)>,
}

impl UserPrompt {
    /// The text its agent gets.
    fn agent_text(&self) -> std::borrow::Cow<'_, str> {
        match &self.from {
            Some(from) => threads::delivered(from, &self.text).into(),
            None => self.text.as_str().into(),
        }
    }
}

impl UserPrompt {
    /// The prompt waiting in a thread's queue, under `id`.
    fn queued(self, id: String) -> QueuedPrompt {
        QueuedPrompt {
            id,
            text: self.text,
            attachments: self.attachments,
            from: self.from,
            steering: false,
        }
    }
}

impl From<QueuedPrompt> for UserPrompt {
    fn from(queued: QueuedPrompt) -> Self {
        Self {
            text: queued.text,
            attachments: queued.attachments,
            from: queued.from,
            dispatch: None,
        }
    }
}

impl From<&str> for UserPrompt {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            attachments: Vec::new(),
            from: None,
            dispatch: None,
        }
    }
}

/// The image a reply shows at `link` (`![…](link)`): a file, absolute or relative to
/// `workspace`. Images on the web aren't fetched: a reply that names one would tell its
/// server what the agent put in the address.
fn read_shown_image(
    workspace: &Path,
    link: &str,
) -> std::result::Result<(&'static str, Vec<u8>), String> {
    let link = link.trim();
    let link = link.strip_prefix("file://").unwrap_or(link);
    if link.contains("://") || link.starts_with("data:") {
        return Err("Images on the web aren't loaded".into());
    }
    let link = link
        .split(['#', '?'])
        .next()
        .unwrap_or_default()
        .replace("%20", " ");
    let path = workspace.join(&link);
    let meta = std::fs::metadata(&path).map_err(|err| format!("{link}: {err}"))?;
    if !meta.is_file() {
        return Err(format!("{link} isn't a file"));
    }
    if meta.len() > MAX_SHOWN_IMAGE_BYTES as u64 {
        return Err(format!("{link} is too large to show"));
    }
    let bytes = std::fs::read(&path).map_err(|err| format!("{link}: {err}"))?;
    let svg = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
    match image_mime(&bytes) {
        Some(mime) => Ok((mime, bytes)),
        None if svg => Ok(("image/svg+xml", bytes)),
        None => Err(format!("{link} isn't an image")),
    }
}

/// Reads a local Markdown file (`.md`, `.markdown`, `.mdx`) for the in-app viewer: `file://`,
/// absolute, or relative to `base`, stripping `#fragment`, `?query`, and trailing `:line` /
/// `:line:col`. Returns `(resolved_path, utf8_content)`.
fn read_markdown_file(
    base: Option<&Path>,
    link: &str,
) -> std::result::Result<(String, String), String> {
    let raw = link.trim();
    let Some(candidates) = armada_proto::links::local_link_candidates(raw) else {
        return Err("Web addresses aren't read as local Markdown files".into());
    };
    let path = candidates
        .iter()
        .find_map(|candidate| {
            let p = Path::new(candidate);
            let full = if p.is_absolute() {
                p.to_path_buf()
            } else {
                base?.join(p)
            };
            full.exists().then_some(full)
        })
        .ok_or_else(|| format!("{raw}: file not found"))?;
    if !is_markdown_path(&path) {
        return Err(format!("{raw} isn't a Markdown file"));
    }
    let meta = std::fs::metadata(&path).map_err(|err| format!("{raw}: {err}"))?;
    if !meta.is_file() {
        return Err(format!("{raw} isn't a file"));
    }
    if meta.len() > MAX_MARKDOWN_FILE_BYTES as u64 {
        let kib = MAX_MARKDOWN_FILE_BYTES / 1024;
        return Err(format!("{raw} is larger than {kib} KiB"));
    }
    let bytes = std::fs::read(&path).map_err(|err| format!("{raw}: {err}"))?;
    let content =
        String::from_utf8(bytes).map_err(|_| format!("{raw} isn't valid UTF-8 text"))?;
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    Ok((canonical.display().to_string(), content))
}

/// The notice a thread shows where it moved to `label` from a harness whose sessions it can't
/// continue.
fn recap_notice(label: &str) -> String {
    format!(
        "Switched to {label}. The new session starts with a recap of this thread's latest \
         messages, without what tools returned."
    )
}

/// The notice a thread shows where it moved to a session of another harness or model.
fn switch_notice(label: &str) -> String {
    format!("Switched to {label}. The new session continues with this thread's history.")
}

/// The Nanocode pieces the daemon runs threads with; absent when the store failed to open.
struct Backend {
    runtimes: std::result::Result<Runtimes, String>,
    /// Where Markdown artifacts and their comments are kept.
    artifacts: ArtifactStore,
    /// Where the images sent with prompts are kept.
    attachments: AttachmentStore,
    forks: ForkStore,
    catalog: Option<SessionCatalog>,
    /// `None` in tests.
    antigravity: Option<Antigravity>,
    openrouter: OpenRouter,
    /// Whether to fetch subscription usage limits from the providers.
    fetch_usage: bool,
    /// Whether Tailscale Serve sharing CLI/listener operations are enabled (`false` in tests).
    allow_tailscale: bool,
    /// Where the runtimes weigh Claude's requests.
    requests: context::Requests,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceState {
    skills: Vec<SkillSummary>,
    worktree: Option<String>,
    branch: Option<String>,
    unstaged: Option<Unstaged>,
}

struct DaemonState {
    models: Vec<ModelEntry>,
    /// Workspaces with threads or opened by a client, and their skills and git branch.
    workspaces: BTreeMap<PathBuf, WorkspaceState>,
    /// The files of the workspace searched last: only one is kept, to bound the memory.
    files: Option<(PathBuf, std::sync::Arc<FileIndex>)>,
    /// When a workspace was last rescanned for a tool call.
    scanned: Instant,
    runtimes: std::result::Result<Runtimes, String>,
    /// Reads threads back from Nanocode's session store.
    catalog: Option<SessionCatalog>,
    antigravity: Option<Antigravity>,
    openrouter: OpenRouter,
    openrouter_fetch: Fetch,
    fetch_usage: bool,
    requests: context::Requests,
    /// The usage limits last fetched, by harness and provider.
    usage: BTreeMap<(&'static str, ModelProvider), UsageLimits>,
    usage_fetches: HashMap<(HarnessKind, ModelProvider), Fetch>,
    registry: Registry,
    writer: RegistryWriter,
    artifacts: ArtifactStore,
    share: artifact_share::ShareHub,
    attachments: AttachmentStore,
    /// What forked sessions start with, which Nanocode doesn't keep.
    forks: ForkStore,
    threads: Vec<ThreadRecord>,
    next_task_id: u64,
    /// Tasks still running for threads that were closed, with their thread ids: the
    /// sessions they report join the closed thread's registry entry.
    closed_tasks: HashMap<u64, String>,
    clients: Clients,
    inbox: UnboundedSender<Inbox>,
    shutdown: Shutdown,
}

/// Where the daemon is in shutting down.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shutdown {
    Running,
    /// Waiting for the interrupted turns to finish.
    Stopping,
    /// Done waiting: the daemon exits.
    Done,
}

impl DaemonState {
    /// The daemon's state, with the threads of the stored sessions in `sessions`.
    fn new(
        backend: Backend,
        registry: Registry,
        writer: RegistryWriter,
        sessions: Vec<SessionSummary>,
        inbox: UnboundedSender<Inbox>,
    ) -> Self {
        let mut state = Self {
            models: build_model_catalog(),
            workspaces: BTreeMap::new(),
            files: None,
            scanned: Instant::now(),
            runtimes: backend.runtimes,
            catalog: backend.catalog,
            antigravity: backend.antigravity,
            openrouter: backend.openrouter,
            openrouter_fetch: Fetch::default(),
            fetch_usage: backend.fetch_usage,
            requests: backend.requests,
            usage: BTreeMap::new(),
            usage_fetches: HashMap::new(),
            registry,
            writer,
            artifacts: backend.artifacts,
            share: artifact_share::ShareHub::new(backend.allow_tailscale, inbox.clone()),
            attachments: backend.attachments,
            forks: backend.forks,
            threads: Vec::new(),
            next_task_id: 1,
            closed_tasks: HashMap::new(),
            clients: Clients::default(),
            inbox,
            shutdown: Shutdown::Running,
        };
        for workspace in state.registry.workspaces.clone() {
            state.add_workspace(workspace);
        }
        // First: a restored thread's effort is one its model takes.
        if let Some(antigravity) = &state.antigravity {
            let kept = agy::load_models(&antigravity.cache);
            state.models.extend(kept);
        }
        state.models.extend(state.openrouter.undescribed());
        state.add_sessions(sessions);
        // Pre-warm the read-only share cache for any artifacts persisted as shared.
        let persisted_shares = state.artifacts.shared_snapshots();
        if !persisted_shares.is_empty() {
            for (token, snap, include_comments) in persisted_shares {
                state.share.put(&token, &snap, include_comments);
            }
            if let Err(err) = state.start_share_setup() {
                eprintln!("armadad: could not restore artifact sharing on startup: {err}");
            }
        }
        state
    }

    fn snapshot_event(&self) -> ServerEvent {
        let pending = self.pending_dispatch_ids();
        ServerEvent::StateSnapshot {
            threads: self.threads.iter().map(|t| t.snapshot.clone()).collect(),
            workspaces: self
                .workspaces
                .iter()
                .map(|(path, state)| workspace_summary(path, state))
                .collect(),
            models: self.models.clone(),
            usage: self.usage.values().cloned().collect(),
            artifacts: self.artifacts.summaries_with_queued(&pending),
        }
    }

    fn enrich_artifact(&self, snapshot: &mut ArtifactSnapshot) {
        let pending = self.pending_dispatch_ids();
        if let Some(summary) = self
            .artifacts
            .summary_with_queued(&snapshot.summary.id, &pending)
        {
            snapshot.summary = summary;
        }
        let shared = self.artifacts.share_token(&snapshot.summary.id);
        snapshot.share_url = shared.and_then(|tok| self.share.url_for(tok));
        snapshot.share_error = shared
            .filter(|_| snapshot.share_url.is_none())
            .and_then(|_| self.share.last_error().map(str::to_owned));
    }

    /// Starts the loopback share HTTP listener (aborting if the port is already occupied so we
    /// never expose another process) and queues a numbered Tailscale Serve enable.
    fn start_share_setup(&mut self) -> std::result::Result<(), String> {
        if !self.share.tailscale_enabled() {
            return Ok(());
        }
        if let Err(err) = self.share.ensure_listener() {
            self.share.set_error(Some(err.clone()));
            return Err(err);
        }
        if !self.share.serve_active() {
            self.share.request_enable();
        }
        Ok(())
    }

    /// Tears down Tailscale Serve `/a` once no shared artifacts remain (even if an earlier enable
    /// was still in flight, so revoking mid-enable always issues `off`).
    fn stop_share_if_unused(&mut self) {
        if self.share.active_count() == 0 {
            self.share.request_disable();
        }
    }

    fn publish_artifact(&mut self, snapshot: &ArtifactSnapshot) {
        let mut enriched = snapshot.clone();
        self.enrich_artifact(&mut enriched);
        if let Some(tok) = self.artifacts.share_token(&enriched.summary.id) {
            self.share
                .put(tok, &enriched, enriched.share_include_comments);
        }
        self.clients.broadcast(&ServerEvent::ArtifactSummaryUpdated {
            summary: enriched.summary.clone(),
        });
        self.clients.send_artifact_update(&enriched);
    }

    /// Rebroadcasts updated summary/queued counts for any artifacts whose queued comment state changed.
    fn republish_artifact_ids(&mut self, ids: impl IntoIterator<Item = String>) {
        let unique: HashSet<String> = ids.into_iter().collect();
        for id in unique {
            if let Ok((snap, _)) = self.artifacts.get(&id) {
                self.publish_artifact(&snap);
            }
        }
    }

    fn refresh_workspace_artifacts(&mut self, workspace: &Path) {
        for snapshot in self.artifacts.refresh_workspace(workspace) {
            self.publish_artifact(&snapshot);
        }
    }

    fn handle_artifact_result(
        &mut self,
        client: ClientId,
        result: std::result::Result<ArtifactSnapshot, String>,
    ) -> Option<ArtifactSnapshot> {
        match result {
            Ok(snapshot) => {
                self.publish_artifact(&snapshot);
                Some(snapshot)
            }
            Err(message) => {
                self.reply_error(client, None, message);
                None
            }
        }
    }

    fn handle_artifact_update(
        &mut self,
        client: ClientId,
        result: std::result::Result<ArtifactSnapshot, UpdateError>,
    ) -> Option<ArtifactSnapshot> {
        match result {
            Ok(snapshot) => {
                self.publish_artifact(&snapshot);
                Some(snapshot)
            }
            Err(UpdateError::Conflict { snapshot, message }) => {
                self.publish_artifact(&snapshot);
                self.clients.send(
                    client,
                    &ServerEvent::ArtifactConflict {
                        artifact: *snapshot,
                        message,
                    },
                );
                None
            }
            Err(UpdateError::Failed(message)) => {
                self.reply_error(client, None, message);
                None
            }
        }
    }

    /// Marks comment messages as dispatched once a turn actually starts or a steer is read.
    fn commit_comment_dispatch(&mut self, dispatch: Option<(String, Vec<String>)>) {
        let Some((artifact_id, message_ids)) = dispatch else {
            return;
        };
        if let Ok(snapshot) = self.artifacts.mark_dispatched(&artifact_id, &message_ids) {
            self.publish_artifact(&snapshot);
        }
    }

    /// Message IDs currently waiting in any thread's queued prompts (skipped by `collect_dispatch`
    /// so double-clicking Send never queues duplicates).
    fn pending_dispatch_ids(&self) -> HashSet<String> {
        self.threads
            .iter()
            .flat_map(|t| t.queued_dispatches.values())
            .flat_map(|(_, ids)| ids.iter().cloned())
            .collect()
    }

    /// Dispatches selected (or all unsent) user comment messages on `artifact_id` to its owning
    /// thread (or `target_thread_id`). Comments are marked dispatched ONLY when a turn actually
    /// starts or a steer is read, never at queue time.
    fn dispatch_artifact_comments(
        &mut self,
        client: ClientId,
        artifact_id: &str,
        message_ids: &[String],
        target_thread_id: Option<&str>,
    ) {
        let Some(target_id) = target_thread_id
            .map(str::to_owned)
            .or_else(|| self.artifacts.owner_thread(artifact_id).map(str::to_owned))
        else {
            return self.reply_error(
                client,
                None,
                "This artifact's thread was closed; pick another thread to send comments to",
            );
        };
        let Some(idx) = self.thread_index(&target_id) else {
            return self.reply_error(client, Some(target_id), "Target thread not found");
        };
        if self.threads[idx].history_pending {
            return self.reply_error(client, Some(target_id), LOADING);
        }
        let pending = self.pending_dispatch_ids();
        let (title, items) = match self
            .artifacts
            .collect_dispatch(artifact_id, message_ids, &pending)
        {
            Ok(collected) => collected,
            Err(msg) => return self.reply_error(client, None, msg),
        };
        let dispatched_ids: Vec<String> = items.iter().map(|i| i.message_id.clone()).collect();
        let text = ArtifactStore::format_dispatch_prompt(artifact_id, &title, &items);
        let prompt = UserPrompt {
            text,
            attachments: Vec::new(),
            from: None,
            dispatch: Some((artifact_id.to_owned(), dispatched_ids.clone())),
        };
        self.unarchive(idx);
        self.threads[idx].hops = 0;
        // Idle starts immediately (and marks dispatched only if turn start succeeds); busy queues
        // without marking dispatched until the prompt is actually taken by an agent.
        if let Some(queued_id) = self.deliver(idx, prompt, false) {
            self.threads[idx]
                .queued_dispatches
                .insert(queued_id, (artifact_id.to_owned(), dispatched_ids));
            self.republish_artifact_ids([artifact_id.to_owned()]);
        }
    }

    /// The provider of `(harness, model)`, from the catalog or by OpenRouter id convention.
    fn model_provider(&self, harness: HarnessKind, model: &str) -> ModelProvider {
        if let Some(entry) = self
            .models
            .iter()
            .find(|m| m.harness == harness && m.id == model)
        {
            return entry.provider;
        }
        if harness == HarnessKind::Codex && openrouter::serves(model) {
            ModelProvider::OpenRouter
        } else {
            ModelProvider::Native
        }
    }

    /// Fetches `(harness, provider)`'s usage limits off the main loop, unless they're fresher
    /// than `min_age` or already on their way.
    fn refresh_usage(
        &mut self,
        harness: HarnessKind,
        provider: ModelProvider,
        min_age: Duration,
    ) {
        if !self.fetch_usage {
            return;
        }
        match provider {
            ModelProvider::OpenRouter => {
                if self.openrouter.is_empty() {
                    return;
                }
                if !self
                    .usage_fetches
                    .entry((HarnessKind::Codex, ModelProvider::OpenRouter))
                    .or_default()
                    .begin(min_age)
                {
                    return;
                }
                let (inbox, openrouter) = (self.inbox.clone(), self.openrouter.clone());
                nanocode_executor::spawn(async move {
                    let fetched = openrouter.fetch_usage().await;
                    let _ = inbox.send(Inbox::Usage(
                        HarnessKind::Codex,
                        ModelProvider::OpenRouter,
                        fetched,
                    ));
                });
            }
            ModelProvider::Native => {
                if !usage::tracked(harness) {
                    return;
                }
                // Without `agy` there's nothing to ask.
                if harness == HarnessKind::Antigravity
                    && self.antigravity_models().next().is_none()
                {
                    return;
                }
                if !self
                    .usage_fetches
                    .entry((harness, ModelProvider::Native))
                    .or_default()
                    .begin(min_age)
                {
                    return;
                }
                let inbox = self.inbox.clone();
                nanocode_executor::spawn(async move {
                    let fetched = usage::fetch(harness).await;
                    let _ = inbox.send(Inbox::Usage(harness, ModelProvider::Native, fetched));
                });
            }
        }
    }

    fn refresh_all_usage(&mut self, min_age: Duration) {
        for harness in usage::HARNESSES {
            self.refresh_usage(harness, ModelProvider::Native, min_age);
        }
        self.refresh_usage(HarnessKind::Codex, ModelProvider::OpenRouter, min_age);
    }

    /// Fetches the models Antigravity offers off the main loop, unless they're fresh or
    /// already on their way.
    fn refresh_antigravity_models(&mut self) {
        let Some(Antigravity { fetch, .. }) = &mut self.antigravity else {
            return;
        };
        if !fetch.begin(MODELS_MIN_AGE) {
            return;
        }
        let inbox = self.inbox.clone();
        nanocode_executor::spawn_blocking(move || {
            let _ = inbox.send(Inbox::AntigravityModels(agy::fetch_models()));
        });
    }

    fn record_antigravity_models(&mut self, fetched: std::result::Result<Vec<ModelEntry>, String>) {
        let Some(Antigravity { fetch, .. }) = &mut self.antigravity else {
            return;
        };
        let Some(mut offered) = fetch.end("Antigravity's models", fetched) else {
            return;
        };
        // `agy models` leaves out the context windows, which its sessions told.
        for model in &mut offered {
            let told = self.antigravity_models().find(|m| m.id == model.id);
            model.context_window = told.map_or(0, |m| m.context_window);
        }
        if self.antigravity_models().eq(&offered) {
            return;
        }
        self.models
            .retain(|m| m.harness != HarnessKind::Antigravity);
        self.models.extend(offered);
        self.antigravity_models_changed();
        // On the very first start, nothing was known to ask about before.
        self.refresh_usage(
            HarnessKind::Antigravity,
            ModelProvider::Native,
            USAGE_INTERVAL / 5,
        );
    }

    /// Fetches how OpenRouter describes its models off the main loop, unless that's fresh or
    /// already on its way.
    fn refresh_openrouter_models(&mut self) {
        if self.openrouter.is_empty() || !self.openrouter_fetch.begin(MODELS_MIN_AGE) {
            return;
        }
        let (inbox, openrouter) = (self.inbox.clone(), self.openrouter.clone());
        nanocode_executor::spawn(async move {
            let _ = inbox.send(Inbox::OpenRouterModels(openrouter.fetch().await));
        });
    }

    fn record_openrouter_models(&mut self, fetched: std::result::Result<Vec<ModelEntry>, String>) {
        let what = "OpenRouter's model list";
        if let Some(described) = self.openrouter_fetch.end(what, fetched) {
            self.models.retain(|m| !openrouter::serves(&m.id));
            self.models.extend(described);
            self.clients.broadcast(&ServerEvent::ModelsUpdated {
                models: self.models.clone(),
            });
        }
    }

    fn antigravity_models(&self) -> impl Iterator<Item = &ModelEntry> {
        let models = self.models.iter();
        models.filter(|m| m.harness == HarnessKind::Antigravity)
    }

    /// Keeps Antigravity's models for the next start, and tells the clients.
    fn antigravity_models_changed(&mut self) {
        let offered: Vec<_> = self.antigravity_models().cloned().collect();
        if let Some(Antigravity { cache, .. }) = &self.antigravity
            && let Err(err) = agy::save_models(cache, &offered)
        {
            eprintln!("armadad: saving {}: {err}", cache.display());
        }
        self.clients.broadcast(&ServerEvent::ModelsUpdated {
            models: self.models.clone(),
        });
    }

    /// Records that Antigravity's `model` takes `tokens`.
    fn record_context_window(&mut self, model: &str, tokens: usize) {
        let of = |m: &&mut ModelEntry| m.harness == HarnessKind::Antigravity && m.id == model;
        if let Some(entry) = self.models.iter_mut().find(of)
            && entry.context_window != tokens
        {
            entry.context_window = tokens;
            self.antigravity_models_changed();
        }
    }

    fn record_usage(
        &mut self,
        harness: HarnessKind,
        provider: ModelProvider,
        fetched: std::result::Result<UsageLimits, String>,
    ) {
        // Failing is expected without a subscription login.
        let label = match provider {
            ModelProvider::OpenRouter => "OpenRouter",
            ModelProvider::Native => harness.label(),
        };
        let what = format!("{label} usage limits");
        let fetch = self.usage_fetches.entry((harness, provider)).or_default();
        if let Some(limits) = fetch.end(&what, fetched)
            && self.usage.get(&(harness.id(), provider)) != Some(&limits)
        {
            self.usage.insert((harness.id(), provider), limits.clone());
            self.clients
                .broadcast(&ServerEvent::UsageUpdated { usage: limits });
        }
    }

    fn thread_index(&self, id: &str) -> Option<usize> {
        self.threads.iter().position(|t| t.snapshot.id == id)
    }

    /// Why `id` can't name a new thread, if it can't.
    fn new_thread_id_error(&self, id: &str) -> Option<String> {
        if !is_id(id) {
            Some(format!(
                "`{id}` can't be a thread's id: it must be a UUIDv7"
            ))
        } else if self.thread_index(id).is_some() {
            Some(format!("A thread with the id `{id}` exists already"))
        } else {
            None
        }
    }

    /// The id of a new task, and what it reports its updates with.
    fn new_task(&mut self) -> (u64, impl Fn(TaskUpdate) + Send + 'static + use<>) {
        let id = self.next_task_id;
        self.next_task_id += 1;
        let inbox = self.inbox.clone();
        (id, move |update| drop(inbox.send(Inbox::Task(id, update))))
    }

    /// Tells only `client` that its request failed.
    fn reply_error(
        &mut self,
        client: ClientId,
        thread_id: Option<String>,
        message: impl Into<String>,
    ) {
        let event = ServerEvent::Error {
            thread_id,
            message: message.into(),
        };
        self.clients.send(client, &event);
    }

    fn broadcast_thread(&mut self, idx: usize) {
        let event = ServerEvent::ThreadUpdated {
            thread: self.threads[idx].snapshot.clone(),
        };
        self.clients.broadcast(&event);
    }

    fn broadcast_queue(&mut self, idx: usize) {
        let snap = &self.threads[idx].snapshot;
        let event = ServerEvent::QueueUpdated {
            thread_id: snap.id.clone(),
            queued: snap.queued.clone(),
        };
        self.clients.broadcast(&event);
    }

    fn notice(&mut self, thread_id: String, text: String) {
        self.clients.broadcast(&ServerEvent::Notice {
            thread_id: Some(thread_id),
            text,
        });
    }

    /// Saves and broadcasts a change to whether thread `idx` is archived, or when it was seen.
    fn mark_thread(&mut self, idx: usize) {
        let snap = &self.threads[idx].snapshot;
        let event = ServerEvent::ThreadMarked {
            thread_id: snap.id.clone(),
            archived: snap.archived,
            seen_at: snap.seen_at,
        };
        self.clients.broadcast(&event);
        self.save_thread(idx);
    }

    /// Records the thread's sessions and title in the registry, once it has a session.
    fn save_thread(&mut self, idx: usize) {
        let thread = &self.threads[idx];
        // One that's saved may have lost its session, to an edit of its first prompt.
        if thread.sessions.is_empty()
            && thread.dropped.is_empty()
            && thread.antigravity.is_none()
            && !self.registry.threads.contains_key(&thread.snapshot.id)
        {
            return;
        }
        let entry = thread.registry_entry();
        self.registry
            .threads
            .insert(thread.snapshot.id.clone(), entry);
        self.writer.save(&self.registry);
    }

    /// Saves the thread's title to its live session, off the main loop.
    fn mirror_title(&self, idx: usize) {
        let thread = &self.threads[idx];
        let (Some(agent), Some(title)) = (thread.handle.clone(), thread.session_title()) else {
            return;
        };
        let (inbox, thread_id) = (self.inbox.clone(), thread.snapshot.id.clone());
        nanocode_executor::spawn(async move {
            if let Err(text) = agents::save_title(&agent, title).await {
                let _ = inbox.send(Inbox::Notice { thread_id, text });
            }
        });
    }

    /// Adds a workspace (if new), announces it, and rescans its skills and git state off
    /// the main loop.
    fn add_workspace(&mut self, path: PathBuf) {
        let state = self.workspaces.entry(path.clone()).or_default().clone();
        self.clients.broadcast(&ServerEvent::WorkspaceUpdated {
            workspace: workspace_summary(&path, &state),
        });
        self.rescan_workspace(path);
    }

    fn rescan_workspace(&self, path: PathBuf) {
        let inbox = self.inbox.clone();
        nanocode_executor::spawn_blocking(move || {
            let (worktree, branch) = discover_git_info(&path);
            let state = WorkspaceState {
                skills: discover_skills(&path),
                worktree,
                branch,
                unstaged: git::unstaged(&path),
            };
            let _ = inbox.send(Inbox::WorkspaceScanned(path, state));
        });
    }

    fn handle(&mut self, msg: Inbox) {
        match msg {
            Inbox::Connected(id, client) => {
                self.clients.insert(id, client);
                let snapshot = self.snapshot_event();
                self.clients.send(id, &snapshot);
                self.refresh_all_usage(USAGE_INTERVAL / 5);
                self.refresh_antigravity_models();
                self.refresh_openrouter_models();
            }
            Inbox::Disconnected(client) => self.clients.remove(client),
            Inbox::Request(client, req) => self.handle_request(client, req),
            Inbox::WorkspaceOpened(client, requested, opened) => {
                let path = match opened {
                    Ok(path) => {
                        if self.registry.workspaces.insert(path.clone()) {
                            self.writer.save(&self.registry);
                        }
                        self.add_workspace(path.clone());
                        Some(path.display().to_string())
                    }
                    Err(message) => {
                        self.reply_error(client, None, message);
                        None
                    }
                };
                let answer = ServerEvent::WorkspaceOpened { requested, path };
                self.clients.send(client, &answer);
            }
            Inbox::Answer(client, mut answer) => {
                if let ServerEvent::MarkdownFileLoaded {
                    path: Some(resolved),
                    artifact_id,
                    ..
                } = &mut answer
                {
                    *artifact_id = self.artifacts.find_by_canonical_path(Path::new(resolved));
                }
                self.clients.send(client, &answer);
            }
            Inbox::Switched(client, path, switched) => {
                if let Err(message) = switched {
                    self.reply_error(client, None, message);
                }
                self.rescan_workspace(path);
            }
            Inbox::Pulled(client, path, pulled) => {
                match pulled {
                    Ok(text) => self.clients.send(
                        client,
                        &ServerEvent::Notice {
                            thread_id: None,
                            text,
                        },
                    ),
                    Err(message) => self.reply_error(client, None, message),
                }
                self.rescan_workspace(path);
            }
            Inbox::WorkspaceScanned(path, scanned) => {
                if let Some(known) = self.workspaces.get_mut(&path)
                    && *known != scanned
                {
                    *known = scanned;
                    self.clients.broadcast(&ServerEvent::WorkspaceUpdated {
                        workspace: workspace_summary(&path, known),
                    });
                }
            }
            Inbox::Counted {
                thread_id,
                message_id,
                changes,
            } => self.counted(thread_id, message_id, changes),
            Inbox::Task(task_id, update) => {
                self.handle_task_update(task_id, update);
            }
            Inbox::Woke(session) => self.follow_turn(&session),
            Inbox::Subagent(report) => self.subagent_news(report),
            Inbox::Threads(request) => {
                let answer = self.thread_call(&request.caller, request.call);
                let _ = request.reply.send(answer);
            }
            Inbox::Artifacts(request) => {
                let answer = self.artifact_call(&request.caller, request.call);
                let _ = request.reply.send(answer);
            }
            Inbox::TailscaleShareReady { seq, result } => {
                if self.share.apply_ready(seq, result) {
                    if let Some(err) = self.share.last_error() {
                        eprintln!("armadad: Tailscale Serve setup failed: {err}");
                    }
                    let pending = self.pending_dispatch_ids();
                    let ids: Vec<String> = self
                        .artifacts
                        .summaries_with_queued(&pending)
                        .into_iter()
                        .filter(|s| s.shared)
                        .map(|s| s.id)
                        .collect();
                    self.republish_artifact_ids(ids);
                }
            }
            Inbox::Sessions(sessions) => self.add_sessions(sessions),
            Inbox::History {
                thread_id,
                messages,
                points,
            } => self.show_history(&thread_id, messages, points),
            Inbox::Notice { thread_id, text } => self.notice(thread_id, text),
            Inbox::AntigravityModels(fetched) => self.record_antigravity_models(fetched),
            Inbox::OpenRouterModels(fetched) => self.record_openrouter_models(fetched),
            Inbox::Usage(harness, provider, fetched) => {
                self.record_usage(harness, provider, fetched)
            }
            Inbox::UsageTick => {
                if !self.clients.is_empty() {
                    // A little under the interval, so every tick refreshes.
                    self.refresh_all_usage(USAGE_INTERVAL - USAGE_MIN_AGE);
                }
            }
            Inbox::Shutdown => self.shut_down(),
            Inbox::ShutdownDeadline => {
                let left = self.threads.iter().filter(|t| t.task.is_some()).count();
                eprintln!("armadad: exiting with {left} task(s) still running");
                self.shutdown = Shutdown::Done;
            }
        }
        if self.shutdown == Shutdown::Stopping
            && self.closed_tasks.is_empty()
            && self.threads.iter().all(|t| t.task.is_none())
        {
            self.shutdown = Shutdown::Done;
        }
    }

    /// Whether the daemon is done and should exit.
    fn exiting(&self) -> bool {
        self.shutdown == Shutdown::Done
    }

    /// Stops every running turn so its session records how it ended, instead of dying with
    /// the process. A turn killed mid-turn leaves its session to crash recovery, which
    /// carries the turn on when the session is next prompted: Claude runs the command it was
    /// stopped in again. Queued prompts are dropped and new requests refused; forks and
    /// rewinds are left to finish.
    fn shut_down(&mut self) {
        if self.shutdown != Shutdown::Running {
            return;
        }
        self.shutdown = Shutdown::Stopping;
        for idx in 0..self.threads.len() {
            self.threads[idx].queued_dispatches.clear();
            if !self.threads[idx].snapshot.queued.is_empty() {
                self.threads[idx].snapshot.queued.clear();
                self.broadcast_queue(idx);
            }
            if let Some(task) = &mut self.threads[idx].task
                && matches!(task.kind, TaskKind::Turn | TaskKind::Compact)
                && let Some(cancel) = task.cancel.take()
            {
                let _ = cancel.send(());
            }
        }
        let stopping = self.threads.iter().filter(|t| t.task.is_some()).count();
        if stopping > 0 {
            eprintln!("armadad: stopping {stopping} running task(s) before exiting");
            let inbox = self.inbox.clone();
            nanocode_executor::spawn(async move {
                nanocode_executor::sleep(SHUTDOWN_GRACE).await;
                let _ = inbox.send(Inbox::ShutdownDeadline);
            });
        }
    }

    fn handle_request(&mut self, client: ClientId, req: ClientRequest) {
        if self.shutdown != Shutdown::Running {
            return self.reply_error(client, None, "armadad is shutting down");
        }
        match req {
            ClientRequest::Ping { seq } => {
                self.clients.send(client, &ServerEvent::Pong { seq });
            }
            ClientRequest::ListState => {
                let snapshot = self.snapshot_event();
                self.clients.send(client, &snapshot);
                for path in self.workspaces.keys().cloned().collect::<Vec<_>>() {
                    self.rescan_workspace(path);
                }
                // Pick up sessions started elsewhere (e.g. by the `nanocode` CLI) since.
                if let Some(catalog) = self.catalog.clone() {
                    let inbox = self.inbox.clone();
                    nanocode_executor::spawn(async move {
                        match catalog.list().await {
                            Ok(sessions) => drop(inbox.send(Inbox::Sessions(sessions))),
                            Err(err) => eprintln!("armadad: listing Nanocode sessions: {err}"),
                        }
                    });
                }
            }
            ClientRequest::OpenWorkspace { path } => {
                let inbox = self.inbox.clone();
                nanocode_executor::spawn_blocking(move || {
                    let opened = resolve_workspace(&path);
                    let _ = inbox.send(Inbox::WorkspaceOpened(client, path, opened));
                });
            }
            ClientRequest::ListBranches { workspace } => {
                let inbox = self.inbox.clone();
                nanocode_executor::spawn_blocking(move || {
                    let branches = git::branches(Path::new(&workspace)).unwrap_or_default();
                    let listed = ServerEvent::BranchesListed {
                        workspace,
                        branches,
                    };
                    let _ = inbox.send(Inbox::Answer(client, listed));
                });
            }
            ClientRequest::SwitchBranch {
                workspace,
                branch,
                create,
            } => {
                // One of them may be a folder in the other.
                let path = PathBuf::from(&workspace);
                let here = |t: &&ThreadRecord| {
                    let other = t.workspace();
                    other.starts_with(&path) || path.starts_with(&other)
                };
                if let Some(busy) = self.threads.iter().filter(here).find(|t| t.task.is_some()) {
                    let message = format!(
                        "\"{}\" is working in this folder: switch once it's done, or use a worktree",
                        busy.snapshot.title
                    );
                    return self.reply_error(client, None, message);
                }
                let inbox = self.inbox.clone();
                nanocode_executor::spawn_blocking(move || {
                    let switched = git::switch(&path, &branch, create);
                    let ok = switched.is_ok();
                    let _ = inbox.send(Inbox::Switched(client, path.clone(), switched));
                    if ok {
                        let text = git::switch_status(&path, &branch, create);
                        let notice = ServerEvent::Notice {
                            thread_id: None,
                            text,
                        };
                        let _ = inbox.send(Inbox::Answer(client, notice));
                    }
                });
            }
            ClientRequest::PullBranch { workspace } => {
                let path = PathBuf::from(&workspace);
                let here = |t: &&ThreadRecord| {
                    let other = t.workspace();
                    other.starts_with(&path) || path.starts_with(&other)
                };
                if let Some(busy) = self.threads.iter().filter(here).find(|t| t.task.is_some()) {
                    let message = format!(
                        "\"{}\" is working in this folder: pull once it's done",
                        busy.snapshot.title
                    );
                    return self.reply_error(client, None, message);
                }
                let inbox = self.inbox.clone();
                nanocode_executor::spawn_blocking(move || {
                    let pulled = git::pull(&path);
                    let _ = inbox.send(Inbox::Pulled(client, path, pulled));
                });
            }
            ClientRequest::AddWorktree {
                workspace,
                branch,
                create,
            } => {
                let inbox = self.inbox.clone();
                nanocode_executor::spawn_blocking(move || {
                    let worktrees = armada_proto::armada_home().join("worktrees");
                    let added =
                        git::add_worktree(Path::new(&workspace), &branch, create, &worktrees);
                    let _ = inbox.send(Inbox::WorkspaceOpened(client, branch, added));
                });
            }
            ClientRequest::RefreshWorkspace { path } => {
                let path = PathBuf::from(path);
                if self.workspaces.contains_key(&path) {
                    self.refresh_workspace_artifacts(&path);
                    self.rescan_workspace(path);
                }
            }
            ClientRequest::CreateThread {
                id,
                workspace,
                title,
                harness,
                model,
                effort,
            } => self.create_thread(client, id, workspace, title, harness, model, effort),
            ClientRequest::SetModel {
                thread_id,
                harness,
                model,
            } => {
                let Some(entry) = model_entry(&self.models, harness, &model)
                    .filter(|m| m.harness.is_enabled())
                    .cloned()
                else {
                    let message = format!("{} has no model `{model}`", harness.label());
                    return self.reply_error(client, Some(thread_id), message);
                };
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                let thread = &self.threads[idx];
                let crosses = (harness == HarnessKind::Antigravity)
                    != (thread.snapshot.harness == HarnessKind::Antigravity);
                // The next turn takes a recap of what the thread shows with it.
                let refused = if !crosses {
                    None
                } else if thread.task.is_some() {
                    Some("Wait for the running turn to finish before switching to that harness")
                } else if thread.history_pending {
                    Some(LOADING)
                } else {
                    None
                };
                if let Some(message) = refused {
                    self.reply_error(client, Some(thread_id), message);
                    // The client shows the model it asked for already.
                    return self.broadcast_thread(idx);
                }
                // The thread's agent picks up the new model at its next turn.
                let snap = &mut self.threads[idx].snapshot;
                snap.effort = entry.normalize_effort(snap.effort);
                snap.harness = harness;
                snap.model = model;
                self.broadcast_thread(idx);
                self.save_thread(idx);
            }
            ClientRequest::SetEffort { thread_id, effort } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                let models = &self.models;
                let snap = &mut self.threads[idx].snapshot;
                snap.effort = model_entry(models, snap.harness, &snap.model)
                    .map_or(effort, |m| m.normalize_effort(effort));
                self.broadcast_thread(idx);
                self.save_thread(idx);
            }
            ClientRequest::SendPrompt {
                thread_id,
                text,
                replaces,
                attachments,
                steer,
            } => {
                let text = text.trim();
                if text.is_empty() && attachments.is_empty() {
                    return;
                }
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                let attachments = match self.attachments.accept(attachments) {
                    Ok(attachments) => attachments,
                    Err(message) => return self.reply_error(client, Some(thread_id), message),
                };
                let prompt = UserPrompt {
                    text: text.to_owned(),
                    attachments,
                    from: None,
                    dispatch: None,
                };
                self.unarchive(idx);
                self.threads[idx].hops = 0;
                if let Some(replaces) = replaces {
                    if let Err(message) = self.edit_prompt(idx, &replaces, prompt) {
                        self.reply_error(client, Some(thread_id), message);
                    }
                    return;
                }
                self.deliver(idx, prompt, steer);
            }
            ClientRequest::RemoveQueued {
                thread_id,
                prompt_id,
            } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                // A steer the agent may have read already: the turn says whether it got it
                // back (`SteerWithdrawn`).
                let thread = &mut self.threads[idx];
                if thread
                    .snapshot
                    .queued
                    .iter()
                    .any(|p| p.id == prompt_id && p.steering)
                    && let Some(task) = &mut thread.task
                    && let Some(tx) = &task.steering.tx
                    && tx.send(SteerCommand::Withdraw(prompt_id.clone())).is_ok()
                {
                    task.steering.withdrawing.insert(prompt_id);
                    return;
                }
                let queued = &mut self.threads[idx].snapshot.queued;
                let before = queued.len();
                queued.retain(|p| p.id != prompt_id);
                // A prompt that already started is no longer queued; that's not an error.
                if queued.len() != before {
                    let removed = self.threads[idx].queued_dispatches.remove(&prompt_id);
                    self.broadcast_queue(idx);
                    if let Some((aid, _)) = removed {
                        self.republish_artifact_ids([aid]);
                    }
                }
            }
            ClientRequest::SteerQueued {
                thread_id,
                prompt_id,
            } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                if self.steer(idx, &prompt_id) {
                    self.broadcast_queue(idx);
                }
            }
            ClientRequest::InterruptTurn { thread_id } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                // Queued prompts would start in the stopped turn's place: the client keeps the
                // user's own. Keep steering entries until `steered` resolves or the turn ends.
                let queued = std::mem::take(&mut self.threads[idx].snapshot.queued);
                let steering_ids: HashSet<String> = queued
                    .iter()
                    .filter(|p| p.steering)
                    .map(|p| p.id.clone())
                    .collect();
                let mut dropped_artifacts = Vec::new();
                self.threads[idx].queued_dispatches.retain(|id, (aid, _)| {
                    let keep = steering_ids.contains(id);
                    if !keep {
                        dropped_artifacts.push(aid.clone());
                    }
                    keep
                });
                if !queued.is_empty() {
                    self.broadcast_queue(idx);
                }
                if !dropped_artifacts.is_empty() {
                    self.republish_artifact_ids(dropped_artifacts);
                }
                for from in queued.into_iter().filter_map(|prompt| prompt.from) {
                    let text = format!("Dropped a waiting message from \"{}\"", from.title);
                    self.notice(thread_id.clone(), text);
                }
                // A fork can't be interrupted, and a turn that already ended has nothing to stop.
                if let Some(task) = &mut self.threads[idx].task
                    && matches!(task.kind, TaskKind::Turn | TaskKind::Compact)
                    && let Some(cancel) = task.cancel.take()
                {
                    let _ = cancel.send(());
                }
            }
            ClientRequest::RespondPermission {
                thread_id,
                call_id,
                allow,
            } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                if !self.permit(idx, call_id, allow) {
                    let text = "That call no longer waits for your approval";
                    self.reply_error(client, Some(thread_id), text);
                }
            }
            ClientRequest::ForkThread {
                source_thread_id,
                new_thread_id,
                title,
                at_message,
            } => self.fork_thread(client, source_thread_id, new_thread_id, title, at_message),
            ClientRequest::CompactThread {
                thread_id,
                instructions,
            } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                if let Err(message) = self.compact_thread(idx, instructions) {
                    self.reply_error(client, Some(thread_id), message);
                }
            }
            ClientRequest::RollbackThread {
                thread_id,
                message_id,
            } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                if let Err(message) = self.rollback(idx, &message_id) {
                    self.reply_error(client, Some(thread_id), message);
                }
            }
            ClientRequest::RenameThread { thread_id, title } => {
                let Some(title) = normalize_title(&title) else {
                    let message = "A thread title needs at least one visible character";
                    return self.reply_error(client, Some(thread_id), message);
                };
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                let thread = &mut self.threads[idx];
                thread.snapshot.title = title;
                thread.title = TitleKind::Chosen;
                self.broadcast_thread(idx);
                self.save_thread(idx);
                self.mirror_title(idx);
            }
            ClientRequest::MarkSeen { thread_id } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                self.threads[idx].snapshot.seen_at = Some(unix_now());
                self.mark_thread(idx);
            }
            ClientRequest::SearchFiles { workspace, query } => {
                let path = PathBuf::from(&workspace);
                if !self.workspaces.contains_key(&path) {
                    let message = format!("{workspace} isn't an open workspace");
                    return self.reply_error(client, None, message);
                }
                if self.files.as_ref().is_none_or(|(of, _)| *of != path) {
                    self.files = Some((path.clone(), Default::default()));
                }
                let Some((_, index)) = self.files.clone() else {
                    return;
                };
                let inbox = self.inbox.clone();
                nanocode_executor::spawn_blocking(move || {
                    let files = index.search(&path, &query);
                    let found = ServerEvent::FilesFound {
                        workspace,
                        query,
                        files,
                    };
                    let _ = inbox.send(Inbox::Answer(client, found));
                });
            }
            ClientRequest::FetchImage { thread_id, source } => {
                let workspace = self
                    .thread_index(&thread_id)
                    .map(|i| self.threads[i].workspace());
                let loaded = match (&source, workspace) {
                    (ImageSource::Attachment { id }, _) => self.attachments.read(id),
                    (ImageSource::File { path }, Some(workspace)) => {
                        read_shown_image(&workspace, path)
                    }
                    (ImageSource::File { .. }, None) => Err("Thread not found".into()),
                };
                let (mime, data, error) = match loaded {
                    Ok((mime, bytes)) => (Some(mime.to_owned()), Some(b64::encode(&bytes)), None),
                    Err(error) => (None, None, Some(error)),
                };
                let answer = ServerEvent::ImageLoaded {
                    thread_id,
                    source,
                    mime,
                    data,
                    error,
                };
                self.clients.send(client, &answer);
            }
            ClientRequest::InspectContext { thread_id } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                let report = self.threads[idx].context.report();
                let answer = ServerEvent::ContextInspected { thread_id, report };
                self.clients.send(client, &answer);
            }
            ClientRequest::ReadMarkdownFile { base, path } => {
                let inbox = self.inbox.clone();
                nanocode_executor::spawn_blocking(move || {
                    let loaded = read_markdown_file(base.as_deref().map(Path::new), &path);
                    let (resolved, content, error) = match loaded {
                        Ok((resolved, content)) => (Some(resolved), Some(content), None),
                        Err(error) => (None, None, Some(error)),
                    };
                    let answer = ServerEvent::MarkdownFileLoaded {
                        requested: path,
                        path: resolved,
                        artifact_id: None,
                        content,
                        error,
                    };
                    let _ = inbox.send(Inbox::Answer(client, answer));
                });
            }
            ClientRequest::GetArtifact { artifact_id } => match self.artifacts.get(&artifact_id) {
                Ok((mut snapshot, changed)) => {
                    self.enrich_artifact(&mut snapshot);
                    self.clients.subscribe_artifact(client, artifact_id.clone());
                    self.clients.send(
                        client,
                        &ServerEvent::ArtifactLoaded {
                            artifact_id,
                            artifact: Some(snapshot.clone()),
                            error: None,
                        },
                    );
                    if changed {
                        self.publish_artifact(&snapshot);
                    }
                }
                Err(error) => {
                    self.clients.send(
                        client,
                        &ServerEvent::ArtifactLoaded {
                            artifact_id,
                            artifact: None,
                            error: Some(error),
                        },
                    );
                }
            },
            ClientRequest::CloseArtifact { artifact_id } => {
                self.clients.unsubscribe_artifact(client, &artifact_id);
            }
            ClientRequest::CreateArtifact {
                id,
                thread_id,
                title,
                content,
                storage,
                attach,
            } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                let workspace = self.threads[idx].workspace();
                let res = self.artifacts.create(
                    id.clone(),
                    thread_id,
                    &workspace,
                    &title,
                    content,
                    storage,
                    attach,
                );
                if self.handle_artifact_result(client, res).is_some() {
                    self.clients.subscribe_artifact(client, id);
                }
            }
            ClientRequest::RecreateArtifactFile { artifact_id } => {
                let res = self.artifacts.recreate_file(&artifact_id);
                self.handle_artifact_result(client, res);
            }
            ClientRequest::UpdateArtifact {
                artifact_id,
                base_revision,
                title,
                content,
            } => {
                let res = self
                    .artifacts
                    .update(&artifact_id, base_revision, title.as_deref(), content);
                self.handle_artifact_update(client, res);
            }
            ClientRequest::ToggleArtifactTask {
                artifact_id,
                base_revision,
                marker_offset,
                expected,
                next,
            } => {
                let res = self.artifacts.toggle_task(
                    &artifact_id,
                    base_revision,
                    marker_offset,
                    expected,
                    next,
                );
                self.handle_artifact_update(client, res);
            }
            ClientRequest::SetArtifactStorage {
                artifact_id,
                storage,
                overwrite,
            } => {
                let res = self
                    .artifacts
                    .set_storage(&artifact_id, storage, overwrite);
                self.handle_artifact_result(client, res);
            }
            ClientRequest::DeleteArtifact {
                artifact_id,
                delete_file,
            } => {
                let old_token = self.artifacts.share_token(&artifact_id).map(str::to_owned);
                match self.artifacts.delete(&artifact_id, delete_file) {
                    Ok(()) => {
                        if let Some(tok) = old_token {
                            self.share.remove(&tok);
                            self.stop_share_if_unused();
                        }
                        self.clients
                            .broadcast(&ServerEvent::ArtifactDeleted { artifact_id });
                    }
                    Err(msg) => self.reply_error(client, None, msg),
                }
            }
            ClientRequest::AddArtifactComment {
                artifact_id,
                comment_id,
                message_id,
                anchor,
                body,
                send_now,
                target_thread_id,
            } => {
                let res = self.artifacts.add_comment(
                    &artifact_id,
                    comment_id,
                    message_id.clone(),
                    CommentAuthor::User,
                    anchor,
                    body,
                );
                if self.handle_artifact_result(client, res).is_some() && send_now {
                    self.dispatch_artifact_comments(
                        client,
                        &artifact_id,
                        &[message_id],
                        target_thread_id.as_deref(),
                    );
                }
            }
            ClientRequest::ReplyArtifactComment {
                artifact_id,
                comment_id,
                message_id,
                body,
                send_now,
                target_thread_id,
            } => {
                let res = self.artifacts.reply_comment(
                    &artifact_id,
                    &comment_id,
                    message_id.clone(),
                    CommentAuthor::User,
                    body,
                );
                if self.handle_artifact_result(client, res).is_some() && send_now {
                    self.dispatch_artifact_comments(
                        client,
                        &artifact_id,
                        &[message_id],
                        target_thread_id.as_deref(),
                    );
                }
            }
            ClientRequest::ResolveArtifactComment {
                artifact_id,
                comment_id,
                resolved,
            } => {
                let res = self
                    .artifacts
                    .resolve_comment(&artifact_id, &comment_id, resolved, false);
                self.handle_artifact_result(client, res);
            }
            ClientRequest::SendArtifactComments {
                artifact_id,
                message_ids,
                target_thread_id,
            } => {
                self.dispatch_artifact_comments(
                    client,
                    &artifact_id,
                    &message_ids,
                    target_thread_id.as_deref(),
                );
            }
            ClientRequest::SetArtifactSharing {
                artifact_id,
                enabled,
                include_comments,
            } => {
                if enabled {
                    // Verify we own the loopback listener first (never exposing another process),
                    // then persist sharing BEFORE requesting Tailscale Serve so unknown/invalid
                    // artifact IDs never touch Tailscale configuration.
                    if self.share.tailscale_enabled()
                        && let Err(err) = self.share.ensure_listener()
                    {
                        self.share.set_error(Some(err.clone()));
                        return self.reply_error(client, None, err);
                    }
                    match self
                        .artifacts
                        .set_sharing(&artifact_id, true, include_comments)
                    {
                        Ok((snapshot, _, Some(tok))) => {
                            self.share.put(&tok, &snapshot, include_comments);
                            if self.share.tailscale_enabled() && !self.share.serve_active() {
                                self.share.request_enable();
                            }
                            self.publish_artifact(&snapshot);
                        }
                        Ok((snapshot, _, None)) => self.publish_artifact(&snapshot),
                        Err(msg) => self.reply_error(client, None, msg),
                    }
                } else {
                    // Take the page down immediately before saving metadata; `set_sharing` also
                    // clears the token in memory first so even a save error cannot republish it.
                    if let Some(tok) = self.artifacts.share_token(&artifact_id).map(str::to_owned) {
                        self.share.remove(&tok);
                    }
                    match self.artifacts.set_sharing(&artifact_id, false, false) {
                        Ok((snapshot, _, _)) => {
                            self.stop_share_if_unused();
                            self.publish_artifact(&snapshot);
                        }
                        Err(msg) => {
                            self.stop_share_if_unused();
                            self.reply_error(client, None, msg);
                        }
                    }
                }
            }
            ClientRequest::ArchiveThreads {
                thread_ids,
                archived,
            } => {
                for thread_id in thread_ids {
                    let Some(idx) = self.thread_index(&thread_id) else {
                        self.reply_error(client, Some(thread_id), "Thread not found");
                        continue;
                    };
                    if self.threads[idx].snapshot.archived != archived {
                        self.threads[idx].snapshot.archived = archived;
                        self.mark_thread(idx);
                    }
                }
            }
            ClientRequest::CloseThread { thread_id } => {
                let Some(idx) = self.thread_index(&thread_id) else {
                    return self.reply_error(client, Some(thread_id), "Thread not found");
                };
                // Dropping the record drops its task's cancel sender, which stops a turn; the
                // task then shuts its agent down, and any update it already sent is ignored.
                let thread = self.threads.remove(idx);
                // Saved even without sessions: a turn or fork still starting may make some,
                // and they must not come back as threads.
                let entry = ThreadEntry {
                    closed: true,
                    ..thread.registry_entry()
                };
                self.registry.threads.insert(thread_id.clone(), entry);
                self.writer.save(&self.registry);
                if let Some(task) = &thread.task {
                    self.closed_tasks.insert(task.id, thread_id.clone());
                }
                self.forget_images(&thread);
                self.forget_sessions(thread.sessions.iter().chain(&thread.antigravity));
                if let Some(bound) = thread.agent {
                    nanocode_executor::spawn(close_agent(bound.agent));
                }
                // Its forks hang under what it was forked from itself.
                for idx in 0..self.threads.len() {
                    let snap = &mut self.threads[idx].snapshot;
                    if snap.parent.as_ref() == Some(&thread_id) {
                        snap.parent.clone_from(&thread.snapshot.parent);
                        self.save_thread(idx);
                        self.broadcast_thread(idx);
                    }
                }
                for summary in self.artifacts.detach_thread(&thread_id) {
                    self.clients
                        .broadcast(&ServerEvent::ArtifactSummaryUpdated { summary });
                }
                self.clients
                    .broadcast(&ServerEvent::ThreadClosed { thread_id });
            }
        }
    }

    /// Closes `sessions`, which no thread is in any more, and what was kept for them.
    /// Nanocode's are closed with their agents.
    fn forget_sessions<'a>(&self, sessions: impl IntoIterator<Item = &'a String>) {
        for session in sessions {
            self.forks.remove([session]);
            if let Some(antigravity) = &self.antigravity {
                antigravity.acp.close(session);
            }
        }
    }

    /// Brings thread `idx` back if it's archived, as anything sent to it does.
    fn unarchive(&mut self, idx: usize) {
        if self.threads[idx].snapshot.archived {
            self.threads[idx].snapshot.archived = false;
            self.mark_thread(idx);
        }
    }

    /// Runs `prompt` in thread `idx` now, or while it's busy sends it into the running turn
    /// (`steer`) or queues it for after.
    /// Starts a turn if the thread is free, or queues `prompt` (returning its queued id).
    fn deliver(&mut self, idx: usize, prompt: UserPrompt, steer: bool) -> Option<String> {
        if self.threads[idx].task.is_none() {
            self.start_turn(idx, prompt);
            return None;
        }
        let id = new_id();
        let queued = prompt.queued(id.clone());
        self.threads[idx].snapshot.queued.push(queued);
        if steer {
            self.steer(idx, &id);
        }
        self.broadcast_queue(idx);
        Some(id)
    }

    /// Answers a call the agent of the thread `caller` names (see [`threads::Request`]) made to
    /// list, read or message other threads across workspaces.
    fn thread_call(
        &mut self,
        caller: &str,
        call: threads::Call,
    ) -> std::result::Result<String, String> {
        let caller = self
            .threads
            .iter()
            .position(|t| t.snapshot.id == caller || t.sessions.iter().any(|s| s == caller))
            .ok_or("This thread was closed")?;
        let from = &self.threads[caller].snapshot;
        let (id, call) = match call {
            threads::Call::List => {
                let others = self
                    .threads
                    .iter()
                    .map(|t| &t.snapshot)
                    .filter(|t| t.id != from.id && !t.archived);
                return Ok(threads::list(from, others, unix_now()));
            }
            threads::Call::Read { id, before } => (id, Ok(before)),
            threads::Call::Message { id, text } => (id, Err(text)),
        };
        if id == from.id {
            return Err("That is this thread".to_owned());
        }
        let idx = self
            .thread_index(&id)
            .ok_or_else(|| format!("No thread has the id `{id}`: see {}", threads::LIST))?;
        let text = match call {
            Ok(before) => {
                let thread = &self.threads[idx];
                if thread.history_pending {
                    return Err(LOADING.to_owned());
                }
                return Ok(threads::read(&thread.snapshot, before));
            }
            Err(text) => text,
        };
        if let Some(error) = threads::message_error(&text) {
            return Err(error);
        }
        if self.shutdown != Shutdown::Running {
            return Err(threads::STOPPING.to_owned());
        }
        let hops = self.threads[caller].hops + 1;
        if hops > threads::MAX_HOPS {
            return Err(format!(
                "Not sent: threads have passed on {} messages in a row without the user. Tell \
                 the user where things stand and ask how to go on.",
                threads::MAX_HOPS
            ));
        }
        let prompt = UserPrompt {
            text: text.trim().to_owned(),
            attachments: Vec::new(),
            from: Some(ThreadRef {
                id: from.id.clone(),
                title: from.title.clone(),
                workspace: Some(from.workspace.clone()),
            }),
            dispatch: None,
        };
        self.unarchive(idx);
        let thread = &mut self.threads[idx];
        let busy = thread.task.is_some();
        // An idle thread's last work is over: only this message leads to what it does next.
        thread.hops = if busy { thread.hops.max(hops) } else { hops };
        let title = thread.snapshot.title.clone();
        self.deliver(idx, prompt, true);
        if self.threads[idx].task.is_none() {
            return Err(format!(
                "\"{title}\" has the message, but its agent couldn't start"
            ));
        }
        let how = if busy {
            "its agent is busy and reads it at its next step"
        } else {
            "its agent started working on it"
        };
        Ok(format!("Delivered to \"{title}\": {how}."))
    }

    /// Answers a call the agent of `caller` made to create, read, update, list, or comment on
    /// Armada Markdown artifacts.
    fn artifact_call(
        &mut self,
        caller: &str,
        call: artifact_tools::Call,
    ) -> std::result::Result<String, String> {
        let caller_idx = self
            .threads
            .iter()
            .position(|t| t.snapshot.id == caller || t.sessions.iter().any(|s| s == caller))
            .ok_or("This thread was closed")?;
        let thread_id = self.threads[caller_idx].snapshot.id.clone();
        let workspace = self.threads[caller_idx].snapshot.workspace.clone();

        match call {
            artifact_tools::Call::Create(args) => {
                if args.path.is_none() && (args.attach || args.content.is_none()) {
                    return Err(
                        "Provide `content` for a global artifact, or a workspace-relative `path` \
                         to attach an existing repo file"
                            .into(),
                    );
                }
                if args.attach && args.content.is_some() {
                    return Err(
                        "Cannot pass both `attach: true` and `content`; omit `content` to attach \
                         an existing repo file, or set `attach: false` to create a new file"
                            .into(),
                    );
                }
                let attach_existing = args.attach || args.content.is_none();
                let storage = match args.path {
                    Some(path) => ArtifactStorage::Repo { path },
                    None => ArtifactStorage::Global,
                };
                let snapshot = self.artifacts.create(
                    new_id(),
                    thread_id,
                    Path::new(&workspace),
                    &args.title,
                    args.content.unwrap_or_default(),
                    storage,
                    attach_existing,
                )?;
                if !attach_existing {
                    self.threads[caller_idx].record_artifact_write(&snapshot);
                }
                self.publish_artifact(&snapshot);
                self.threads[caller_idx]
                    .seen_artifacts
                    .insert(snapshot.summary.id.clone(), snapshot.summary.revision);
                Ok(artifact_tools::format_created(&snapshot))
            }
            artifact_tools::Call::Read(args) => {
                let id = match (args.artifact_id, args.path) {
                    (Some(id), _) => id,
                    (None, Some(rel)) => self
                        .artifacts
                        .find_by_path(Path::new(&workspace), &rel)?
                        .ok_or_else(|| format!("No tracked artifact at `{rel}` in this workspace"))?,
                    (None, None) => return Err("Provide either `artifact_id` or `path`".into()),
                };
                let (snapshot, changed) = self.artifacts.get(&id)?;
                if changed {
                    self.publish_artifact(&snapshot);
                }
                // Refuse mid-pagination reads when the artifact changed since the agent started
                // reading page 0, so a stitched full-body rewrite can never silently drop edits.
                if args.offset > 0
                    && let Some(&seen_rev) = self.threads[caller_idx].seen_artifacts.get(&id)
                    && seen_rev != snapshot.summary.revision
                {
                    return Err(format!(
                        "Artifact changed from rev {seen_rev} to rev {} while you were reading \
                         pages; call `read_artifact` with `offset: 0` to re-read from the start.",
                        snapshot.summary.revision
                    ));
                }
                self.threads[caller_idx]
                    .seen_artifacts
                    .insert(snapshot.summary.id.clone(), snapshot.summary.revision);
                Ok(artifact_tools::format_read(
                    &snapshot,
                    args.include_comments,
                    args.offset,
                ))
            }
            artifact_tools::Call::Update(args) => {
                if args.content.is_some() && args.edits.is_some() {
                    return Err("Pass either `content` or `edits`, not both".into());
                }
                if args.content.is_none() && args.edits.is_none() && args.title.is_none() {
                    return Err("Provide `title`, `content`, or `edits` to update".into());
                }
                let next_content = match (args.content, args.edits) {
                    (Some(body), None) => body,
                    (None, edits) => {
                        let (current, changed) = self.artifacts.get(&args.artifact_id)?;
                        if changed {
                            self.publish_artifact(&current);
                        }
                        if current.missing_on_disk {
                            return Err(
                                "The repo file is missing on disk; ask the user to recreate it or \
                                 move the artifact to global storage before editing"
                                    .into(),
                            );
                        }
                        if current.summary.revision != args.base_revision {
                            self.threads[caller_idx]
                                .seen_artifacts
                                .insert(current.summary.id.clone(), current.summary.revision);
                            let msg = format!(
                                "Artifact is at revision {}, not {}",
                                current.summary.revision, args.base_revision
                            );
                            return Err(artifact_tools::format_conflict(&current, &msg));
                        }
                        match edits {
                            Some(edits) => artifact_tools::apply_edits(&current.content, &edits)?,
                            None => current.content,
                        }
                    }
                    (Some(_), Some(_)) => unreachable!(),
                };
                match self.artifacts.update(
                    &args.artifact_id,
                    args.base_revision,
                    args.title.as_deref(),
                    next_content,
                ) {
                    Ok(snapshot) => {
                        self.threads[caller_idx].record_artifact_write(&snapshot);
                        self.publish_artifact(&snapshot);
                        self.threads[caller_idx]
                            .seen_artifacts
                            .insert(snapshot.summary.id.clone(), snapshot.summary.revision);
                        Ok(artifact_tools::format_updated(&snapshot))
                    }
                    Err(UpdateError::Conflict { snapshot, message }) => {
                        self.publish_artifact(&snapshot);
                        self.threads[caller_idx]
                            .seen_artifacts
                            .insert(snapshot.summary.id.clone(), snapshot.summary.revision);
                        Err(artifact_tools::format_conflict(&snapshot, &message))
                    }
                    Err(UpdateError::Failed(message)) => Err(message),
                }
            }
            artifact_tools::Call::List(args) => {
                self.refresh_workspace_artifacts(Path::new(&workspace));
                Ok(artifact_tools::format_list(
                    &thread_id,
                    &workspace,
                    args.scope,
                    &self.artifacts.agent_summaries(),
                ))
            }
            artifact_tools::Call::ReplyComment(args) => {
                let snapshot = self.artifacts.reply_comment_with_resolve(
                    &args.artifact_id,
                    &args.comment_id,
                    new_id(),
                    CommentAuthor::Agent { thread_id },
                    args.body,
                    args.resolve,
                    true,
                )?;
                self.publish_artifact(&snapshot);
                // Do not advance `seen_artifacts` here: replying doesn't read the artifact body.
                Ok(if args.resolve {
                    format!(
                        "Replied to comment {} and marked it resolved.",
                        args.comment_id
                    )
                } else {
                    format!("Replied to comment {}.", args.comment_id)
                })
            }
        }
    }

    /// Builds a compact passive notice when artifacts previously seen by thread `idx` changed
    /// before its next turn, and advances `seen_artifacts` so the same revision change isn't
    /// repeated on subsequent turns.
    fn artifact_revision_notice(&mut self, idx: usize) -> Option<String> {
        if self.threads[idx].seen_artifacts.is_empty() {
            return None;
        }
        let workspace = self.threads[idx].workspace();
        self.refresh_workspace_artifacts(&workspace);
        let mut changed = Vec::new();
        let pending = self.pending_dispatch_ids();
        for (id, seen_rev) in &mut self.threads[idx].seen_artifacts {
            if let Some(summary) = self.artifacts.summary_with_queued(id, &pending)
                && summary.revision > *seen_rev
            {
                let prev = *seen_rev;
                *seen_rev = summary.revision;
                changed.push((summary, prev));
            }
        }
        changed.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        artifact_tools::revision_notice(&changed)
    }

    /// Puts the titles of threads or artifacts `part` names in place of their ids, prefixing a
    /// thread's title with its workspace name when it lives in another workspace.
    fn name_thread(&self, caller_workspace: &str, part: &mut MessagePart) {
        if let MessagePart::Tool(tool) = part {
            if matches!(tool.tool.as_str(), threads::READ | threads::MESSAGE)
                && let Some(idx) = self.thread_index(&tool.subject)
            {
                let target = &self.threads[idx].snapshot;
                if target.workspace == caller_workspace {
                    tool.subject.clone_from(&target.title);
                } else {
                    tool.subject =
                        format!("{} / {}", workspace_name(&target.workspace), target.title);
                }
            } else if tool.kind == ToolKind::Artifact
                && let Some(id) = tool.artifact_id.as_deref()
                && (tool.subject.is_empty() || tool.subject == id)
                && let Some(summary) = self.artifacts.summary_with_queued(id, &HashSet::new())
            {
                tool.subject = summary.title;
            }
        }
    }

    /// Deletes the image files of closed thread `thread` that no other thread shows (a fork
    /// shares its source's).
    fn forget_images(&self, thread: &ThreadRecord) {
        let open = self.threads.iter().flat_map(ThreadRecord::attachment_ids);
        let saved = self
            .registry
            .threads
            .values()
            .filter(|entry| !entry.closed)
            .flat_map(|entry| entry.attachments.values().flatten())
            .map(|a| a.id.as_str());
        let used: HashSet<&str> = open.chain(saved).collect();
        self.attachments
            .remove_unused(thread.attachment_ids(), &used);
    }

    #[allow(clippy::too_many_arguments)]
    fn create_thread(
        &mut self,
        client: ClientId,
        id: String,
        workspace: String,
        title: Option<String>,
        harness: Option<armada_proto::HarnessKind>,
        model: Option<String>,
        effort: Option<EffortLevel>,
    ) {
        if let Some(message) = self.new_thread_id_error(&id) {
            return self.reply_error(client, None, message);
        }
        if !self.workspaces.contains_key(Path::new(&workspace)) {
            let message = format!("Open {workspace} as a workspace before starting threads in it");
            return self.reply_error(client, None, message);
        }
        let entry = match (harness, model.as_deref()) {
            (Some(harness), Some(model)) => model_entry(&self.models, harness, model),
            (harness, None) => default_model(&self.models, harness),
            (None, Some(model)) => self.models.iter().find(|m| m.id == model),
        };
        let Some(entry) = entry.filter(|m| m.harness.is_enabled()).cloned() else {
            return self.reply_error(client, None, "No such model is available");
        };
        let (title, kind) = match title.as_deref().and_then(normalize_title) {
            Some(title) => (title, TitleKind::Chosen),
            None => ("New thread".to_owned(), TitleKind::Placeholder),
        };
        let snapshot = ThreadSnapshot {
            id,
            title,
            workspace,
            harness: entry.harness,
            effort: effort.map_or(entry.default_effort, |e| entry.normalize_effort(e)),
            model: entry.id,
            nanocode_session_id: None,
            status: ThreadStatus::Idle,
            messages: Vec::new(),
            queued: Vec::new(),
            created_at: Some(unix_now()),
            context_tokens: None,
            archived: false,
            seen_at: Some(unix_now()),
            subagents: Vec::new(),
            parent: None,
        };
        self.threads.insert(0, ThreadRecord::new(snapshot, kind));
        self.broadcast_thread(0);
    }

    fn fork_thread(
        &mut self,
        client: ClientId,
        source_thread_id: String,
        new_thread_id: String,
        title: Option<String>,
        at_message: Option<String>,
    ) {
        if let Some(message) = self.new_thread_id_error(&new_thread_id) {
            return self.reply_error(client, Some(source_thread_id), message);
        }
        let Some(idx) = self.thread_index(&source_thread_id) else {
            return self.reply_error(client, Some(source_thread_id), "Source thread not found");
        };
        if self.threads[idx].task.is_some() {
            let message = "Wait for the running turn to finish before forking";
            return self.reply_error(client, Some(source_thread_id), message);
        }
        if self.threads[idx].history_pending {
            return self.reply_error(client, Some(source_thread_id), LOADING);
        }
        // From right after an earlier turn, or the latest one.
        let (point, upto) = match &at_message {
            Some(message_id) => {
                let thread = &self.threads[idx];
                let point = thread
                    .turn_end(message_id)
                    .and_then(|end| Ok((thread.rewind_point(end)?, end)));
                match point {
                    Ok((point, end)) => {
                        let upto = thread.snapshot.messages[end].id.clone();
                        (Some(point), Some(upto))
                    }
                    Err(message) => {
                        return self.reply_error(client, Some(source_thread_id), message);
                    }
                }
            }
            None => (None, None),
        };
        // A thread that never ran a turn has no session to fork: copy what it shows.
        if !self.threads[idx].started() {
            return self.add_fork(idx, new_thread_id, title, None, upto.as_deref());
        }
        let kind = TaskKind::Fork {
            new_thread_id,
            title,
            upto,
        };
        if let Err(message) = self.spawn_fork(idx, point, kind) {
            self.reply_error(client, Some(source_thread_id), message);
        }
    }

    /// Starts forking thread `idx`'s session at `point`, or as it is now, as a task of `kind`.
    fn spawn_fork(
        &mut self,
        idx: usize,
        point: Option<Point>,
        kind: TaskKind,
    ) -> std::result::Result<(), String> {
        let (id, send) = self.new_task();
        if self.threads[idx].antigravity.is_some() {
            let after = match point {
                Some(Point::Antigravity(message)) => Some(message),
                None => None,
                Some(Point::Nanocode(_)) => return Err(UNAVAILABLE_POINT.into()),
            };
            let mut conversation = self.conversation(idx)?;
            if let TaskKind::Fork { new_thread_id, .. } = &kind {
                conversation.thread.clone_from(new_thread_id);
            }
            let job = AntigravityFork {
                conversation,
                after,
            };
            nanocode_executor::spawn(job.run(send));
        } else {
            let point = match point {
                Some(Point::Nanocode(point)) => *point,
                None => ForkRequest::latest(),
                Some(Point::Antigravity(_)) => return Err(UNAVAILABLE_POINT.into()),
            };
            let session = self.threads[idx].sessions.last().cloned();
            let job = ForkJob {
                runtime: self.runtime_for(idx)?,
                session: session.ok_or(UNAVAILABLE_POINT)?,
                bound: self.threads[idx].agent.take(),
                point,
            };
            nanocode_executor::spawn(job.run(send));
        }
        self.threads[idx].task = Some(RunningTask::new(id, kind).0);
        Ok(())
    }

    /// Thread `idx`'s conversation in Antigravity, which may be still to start.
    fn conversation(&self, idx: usize) -> std::result::Result<Conversation, String> {
        let Some(Antigravity { acp, setup, .. }) = &self.antigravity else {
            return Err("Antigravity isn't available".to_owned());
        };
        let thread = &self.threads[idx];
        let snap = &thread.snapshot;
        // Switched to another harness since, whose models it doesn't have: its own default
        // does for what comes before the next turn.
        let ours = snap.harness == HarnessKind::Antigravity;
        let (model, effort) = match default_model(&self.models, Some(HarnessKind::Antigravity)) {
            Some(default) if !ours => (default.id.clone(), default.default_effort),
            _ => (snap.model.clone(), snap.effort),
        };
        Ok(Conversation {
            acp: acp.clone(),
            setup: setup.clone(),
            thread: snap.id.clone(),
            session: thread.antigravity.clone(),
            workspace: thread.workspace(),
            model,
            effort,
        })
    }

    /// Compacts thread `idx`'s session, with the user's `instructions` for the summary.
    fn compact_thread(
        &mut self,
        idx: usize,
        instructions: Option<String>,
    ) -> std::result::Result<(), String> {
        let thread = &self.threads[idx];
        if thread.task.is_some() {
            return Err(
                "Wait for the running turn to finish (or interrupt it) before compacting".into(),
            );
        }
        if !thread.started() {
            return Err("There's nothing to compact yet".into());
        }
        // What it shows is kept once it's done, so it must be there.
        if thread.history_pending {
            return Err(LOADING.into());
        }
        self.openrouter.check(&thread.snapshot.model)?;
        let instructions = instructions
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        let text = match &instructions {
            Some(asked) => format!("{COMPACTING}\nInstructions: {asked}"),
            None => COMPACTING.to_owned(),
        };
        let (id, send) = self.new_task();
        let (task, cancel) = RunningTask::new(id, TaskKind::Compact);
        if self.threads[idx].antigravity.is_some() {
            let job = AntigravityCompact {
                conversation: self.conversation(idx)?,
                instructions,
                cancel,
            };
            nanocode_executor::spawn(job.run(send));
        } else {
            let session = self.threads[idx].sessions.last().cloned();
            let job = CompactJob {
                runtime: self.runtime_for(idx)?,
                bound: self.threads[idx].agent.take(),
                session: session.unwrap_or_default(),
                instructions,
                cancel,
            };
            nanocode_executor::spawn(job.run(send));
        }
        let thread = &mut self.threads[idx];
        thread.task = Some(task);
        thread.snapshot.status = ThreadStatus::Busy;
        thread.snapshot.messages.push(ChatMessage {
            sent_at: Some(unix_now()),
            streaming: true,
            ..ChatMessage::new(new_id(), MessageRole::System, text)
        });
        self.broadcast_thread(idx);
        Ok(())
    }

    /// After a turn or a compaction, keeps what thread `idx` shows if its session's transcript
    /// won't tell: it starts over once it's compacted, and Antigravity's can't be read.
    fn keep_shown(&mut self, idx: usize) {
        let thread = &mut self.threads[idx];
        let covered = thread.covered.take();
        if let Some(covers) = covered.or(thread.antigravity.is_some().then_some(0)) {
            self.keep_messages(idx, covers);
        }
    }

    /// Thread `idx`'s context holds `tokens` now.
    fn record_context(&mut self, idx: usize, tokens: u64) {
        let snap = &mut self.threads[idx].snapshot;
        snap.context_tokens = Some(tokens);
        let thread_id = snap.id.clone();
        self.clients
            .broadcast(&ServerEvent::ContextUpdated { thread_id, tokens });
    }

    /// Shows how thread `idx`'s compaction went, in the message that stood for it.
    fn compacted(
        &mut self,
        idx: usize,
        outcome: std::result::Result<Option<(u64, u64)>, Option<String>>,
    ) {
        let snap = &mut self.threads[idx].snapshot;
        snap.status = ThreadStatus::Idle;
        if let Some(message) = snap.messages.last_mut().filter(|m| m.streaming) {
            message.streaming = false;
            message.content = match &outcome {
                Ok(_) => message.content.replacen(COMPACTING, COMPACTED, 1),
                Err(Some(err)) => format!("Could not compact the conversation: {err}"),
                Err(None) => "Stopped compacting: the conversation is as it was".to_owned(),
            };
        }
        if let Ok(Some((before, after))) = outcome {
            // Until the next model call tells. What it told last also has the system prompt
            // and the tools.
            let rest = snap.context_tokens.unwrap_or(0).saturating_sub(before);
            snap.context_tokens = Some(rest + after).filter(|&tokens| tokens > 0);
        }
        if outcome.is_ok() {
            self.threads[idx].context.changed();
        }
        self.broadcast_thread(idx);
    }

    /// Rolls thread `idx` back to right after message `message_id`'s turn.
    fn rollback(&mut self, idx: usize, message_id: &str) -> std::result::Result<(), String> {
        let thread = &self.threads[idx];
        if thread.task.is_some() {
            return Err(
                "Wait for the running turn to finish (or interrupt it) before rolling back".into(),
            );
        }
        let end = thread.turn_end(message_id)?;
        // Already the latest turn: nothing to drop.
        if end + 1 == thread.snapshot.messages.len() {
            return Ok(());
        }
        let point = thread.rewind_point(end)?;
        let upto = thread.snapshot.messages[end].id.clone();
        let kind = TaskKind::Rewind { upto, prompt: None };
        self.spawn_fork(idx, Some(point), kind)
    }

    /// Edits prompt `replaces` of thread `idx`: rolls back to just before it, then runs
    /// `prompt` there. Before the first prompt, that's a fresh session.
    fn edit_prompt(
        &mut self,
        idx: usize,
        replaces: &str,
        prompt: UserPrompt,
    ) -> std::result::Result<(), String> {
        let thread = &self.threads[idx];
        if thread.task.is_some() {
            return Err(
                "Wait for the running turn to finish (or interrupt it) before editing".into(),
            );
        }
        let messages = &thread.snapshot.messages;
        let at = messages
            .iter()
            .position(|m| m.id == replaces)
            .ok_or("Message not found")?;
        if messages[at].role != MessageRole::User || messages[at].from.is_some() {
            return Err("Only your own messages can be edited".into());
        }
        let before = messages[..at]
            .iter()
            .rposition(|m| m.role == MessageRole::Assistant);
        let Some(end) = before else {
            if messages[..at].iter().any(|m| m.role == MessageRole::User) {
                return Err(UNAVAILABLE_POINT.into());
            }
            self.restart_thread(idx);
            self.start_turn(idx, prompt);
            return Ok(());
        };
        let point = thread.rewind_point(end)?;
        let upto = messages[end].id.clone();
        let prompt = Some(prompt);
        let kind = TaskKind::Rewind { upto, prompt };
        self.spawn_fork(idx, Some(point), kind)
    }

    /// Moves thread `idx` onto its rewound session `fork` (dropping the one it was in, and
    /// the messages after `upto`), then runs the edited `prompt`, if any.
    fn finish_rewind(
        &mut self,
        idx: usize,
        source: Option<Box<BoundAgent>>,
        fork: std::result::Result<Forked, String>,
        upto: &str,
        prompt: Option<UserPrompt>,
    ) {
        let thread = &mut self.threads[idx];
        let fork = match fork {
            Ok(fork) => fork,
            Err(message) => {
                let thread_id = thread.snapshot.id.clone();
                self.keep_agent(idx, source.map(|b| *b));
                self.clients.broadcast(&ServerEvent::Error {
                    thread_id: Some(thread_id),
                    message,
                });
                return self.run_queued(idx);
            }
        };
        if let Some(source) = source {
            nanocode_executor::spawn(close_agent(source.agent));
        }
        let mut agent = None;
        let (left, covered) = match fork {
            Forked::Nanocode { bound, covered } => {
                let session = bound.agent.session_id().to_owned();
                let left = thread.sessions.pop();
                thread.dropped.extend(left.clone());
                thread.sessions.push(session.clone());
                thread.snapshot.nanocode_session_id = Some(session);
                agent = Some(*bound);
                (left, covered)
            }
            Forked::Antigravity(session) => (thread.antigravity.replace(session), 0),
        };
        thread.snapshot.context_tokens = None;
        thread.context.changed();
        thread.snapshot.subagents.clear();
        if let Some(end) = thread.snapshot.messages.iter().position(|m| m.id == upto) {
            thread.truncate_after(end);
        }
        thread.snapshot.status = ThreadStatus::Idle;
        self.keep_agent(idx, agent);
        self.keep_messages(idx, covered);
        self.save_thread(idx);
        self.forget_sessions(&left);
        self.broadcast_thread(idx);
        if let Some(prompt) = prompt {
            self.start_turn(idx, prompt);
        }
        self.run_queued(idx);
    }

    /// Starts thread `idx` over in a fresh session, for an edit of its first prompt: its
    /// sessions are dropped and its messages cleared.
    fn restart_thread(&mut self, idx: usize) {
        let left = self.threads[idx].leave();
        self.threads[idx].snapshot.messages.clear();
        self.forget_sessions(&left);
        self.save_thread(idx);
        self.broadcast_thread(idx);
    }

    /// Keeps what thread `idx` shows, for after a restart: its session's transcript has none
    /// of it but its first `covers` items.
    fn keep_messages(&mut self, idx: usize, covers: usize) {
        self.keep_first(idx, self.threads[idx].snapshot.messages.len(), covers);
    }

    /// Keeps the first `count` messages of thread `idx` (see [`Self::keep_messages`]).
    fn keep_first(&mut self, idx: usize, count: usize, covers: usize) {
        let thread = &self.threads[idx];
        if thread.history_pending {
            return;
        }
        let snap = &thread.snapshot;
        let points = thread.turns.iter().filter_map(|(id, point)| match point {
            Point::Antigravity(message) => Some((id.as_str(), message.as_str())),
            Point::Nanocode(_) => None,
        });
        let kept = Keep {
            messages: &snap.messages[..count],
            covers,
            points: points.collect(),
        };
        let session = thread.antigravity.as_ref();
        if let Some(session) = session.or(snap.nanocode_session_id.as_ref())
            && let Err(err) = self.forks.save_messages(session, &kept)
        {
            let text = format!(
                "Could not save the messages so far, which won't show after armadad restarts: {err}"
            );
            self.notice(snap.id.clone(), text);
        }
    }

    /// The forks threads are in that Nanocode's store doesn't have yet, described like the
    /// sessions `listed` that it does.
    fn unstarted_forks(&self, listed: &[SessionSummary]) -> Vec<SessionSummary> {
        let listed: HashSet<&str> = listed
            .iter()
            .map(|summary| summary.record.session_id.as_str())
            .collect();
        let open = self.registry.threads.values().filter(|entry| !entry.closed);
        open.filter_map(|entry| {
            let session = entry.sessions.last()?;
            if listed.contains(session.as_str()) {
                return None;
            }
            let since = self.forks.unstarted_since(session)?;
            let settings = entry.settings.as_ref()?;
            let model = model_selection(settings.harness, &settings.model).ok()?;
            let workspace = Some(entry.workspace.clone());
            let mut record = SessionRecord::root(session.clone(), model, workspace);
            record.created_at_ms = since;
            record.updated_at_ms = since;
            Some(SessionSummary {
                record,
                preview: None,
            })
        })
        .collect()
    }

    fn runtime_for(&mut self, idx: usize) -> std::result::Result<RuntimeHandle, String> {
        let workspace = self.threads[idx].workspace();
        match &mut self.runtimes {
            Ok(runtimes) => Ok(runtimes.for_workspace(&workspace)),
            Err(err) => Err(err.clone()),
        }
    }

    /// Adds the fork of thread `src_idx` (with its forked agent, if any) as a new thread,
    /// showing a copy of the source's messages up to the one with id `upto` (or all).
    fn add_fork(
        &mut self,
        src_idx: usize,
        id: String,
        title: Option<String>,
        fork: Option<Forked>,
        upto: Option<&str>,
    ) {
        let source = &self.threads[src_idx];
        let src = &source.snapshot;
        let shown = upto
            .and_then(|upto| src.messages.iter().position(|m| m.id == upto))
            .map_or(src.messages.len(), |at| at + 1);
        // The fork shares the source's conversation, so the turns it copies stay points
        // to go back to, under the copies' new ids.
        let mut turns = HashMap::new();
        let mut messages: Vec<ChatMessage> = src.messages[..shown]
            .iter()
            .map(|m| {
                let copy = ChatMessage {
                    id: new_id(),
                    ..m.clone()
                };
                if let Some(result) = source.turns.get(&m.id) {
                    turns.insert(copy.id.clone(), result.clone());
                }
                copy
            })
            .collect();
        messages.push(ChatMessage {
            sent_at: Some(unix_now()),
            ..ChatMessage::new(
                new_id(),
                MessageRole::System,
                format!("Forked from `{}`", src.title),
            )
        });
        let (title, kind) = match title.as_deref().and_then(normalize_title) {
            Some(title) => (title, TitleKind::Chosen),
            None => {
                let derived = normalize_title(&format!("{} (fork)", src.title));
                (derived.unwrap_or_default(), TitleKind::Generated)
            }
        };
        let (bound, antigravity, covered) = match fork {
            Some(Forked::Nanocode { bound, covered }) => (Some(*bound), None, covered),
            Some(Forked::Antigravity(session)) => (None, Some(session), 0),
            None => (None, None, 0),
        };
        let session = bound.as_ref().map(|b| b.agent.session_id().to_owned());
        let snapshot = ThreadSnapshot {
            id,
            title,
            workspace: src.workspace.clone(),
            harness: src.harness,
            model: src.model.clone(),
            effort: src.effort,
            nanocode_session_id: session.clone(),
            status: ThreadStatus::Idle,
            messages,
            queued: Vec::new(),
            created_at: Some(unix_now()),
            // A fork from an earlier turn holds less, but not known how much.
            context_tokens: src.context_tokens.filter(|_| upto.is_none()),
            archived: false,
            seen_at: Some(unix_now()),
            subagents: Vec::new(),
            parent: Some(src.id.clone()),
        };
        let mut record = ThreadRecord::new(snapshot, kind);
        record.sessions.extend(session);
        record.antigravity = antigravity;
        record.turns = turns;
        self.threads.insert(0, record);
        self.keep_agent(0, bound);
        // Keep what the thread shows before the fork, skipping any history Nanocode seeded
        // into the fork's transcript.
        self.keep_messages(0, covered);
        self.broadcast_thread(0);
        self.save_thread(0);
        self.mirror_title(0);
    }

    /// Adds a thread for each group of listed sessions that no thread shows yet, newest
    /// first, and starts reading their histories.
    fn add_sessions(&mut self, mut listed: Vec<SessionSummary>) {
        listed.extend(self.unstarted_forks(&listed));
        let shown: HashSet<&str> = self
            .threads
            .iter()
            .flat_map(|t| t.sessions.iter().chain(&t.starting).map(String::as_str))
            .collect();
        // A running task may have just created a session (switching or forking) that it
        // hasn't reported yet; it is the child of the session the thread is in.
        let busy: HashSet<&str> = self
            .threads
            .iter()
            .filter(|t| t.task.is_some())
            .filter_map(|t| t.sessions.last().map(String::as_str))
            .collect();
        let skip = |record: &SessionRecord| {
            shown.contains(record.session_id.as_str())
                || record
                    .lineage
                    .parent_session_id
                    .as_deref()
                    .is_some_and(|parent| busy.contains(parent))
        };
        let stored = group_threads(&listed, &self.registry, &self.models, skip);
        let antigravity = antigravity_threads(&self.registry, &self.models, |session| {
            self.forks.kept_at(session)
        });
        let mut stored: Vec<_> = stored
            .into_iter()
            .chain(antigravity)
            .filter(|t| self.thread_index(&t.id).is_none())
            .collect();
        stored.sort_by_key(|thread| std::cmp::Reverse(thread.updated_at_ms));
        if stored.is_empty() {
            return;
        }
        let mut added = Vec::new();
        let mut histories = Vec::new();
        for thread in stored {
            let kind = match self.registry.threads.get(&thread.id) {
                Some(entry) if entry.title_chosen => TitleKind::Chosen,
                _ => TitleKind::Generated,
            };
            if !self.workspaces.contains_key(&thread.workspace) {
                self.add_workspace(thread.workspace.clone());
            }
            let snapshot = ThreadSnapshot {
                id: thread.id.clone(),
                title: thread.title,
                workspace: thread.workspace.display().to_string(),
                harness: thread.harness,
                model: thread.model,
                effort: thread.effort,
                nanocode_session_id: thread.session_ids.last().cloned(),
                status: ThreadStatus::Idle,
                messages: Vec::new(),
                queued: Vec::new(),
                created_at: Some(thread.created_at),
                context_tokens: None,
                archived: false,
                // Until it's viewed, what a thread said before armadad tracked it is read.
                seen_at: Some(unix_now()),
                subagents: Vec::new(),
                parent: None,
            };
            let mut record = ThreadRecord::new(snapshot, kind);
            record.sessions = thread.session_ids;
            if let Some(entry) = self.registry.threads.get(&record.snapshot.id) {
                record.dropped.clone_from(&entry.dropped);
                record.antigravity.clone_from(&entry.antigravity);
                record.snapshot.archived = entry.archived;
                record.snapshot.parent.clone_from(&entry.parent);
                record.snapshot.context_tokens = entry.context_tokens;
                record.context.total = entry.used;
                record.context.total_calls = entry.calls;
                if entry.seen_at.is_some() {
                    record.snapshot.seen_at = entry.seen_at;
                }
                if !entry.attachments.is_empty() {
                    record.restored_attachments = Some(entry.attachments.clone());
                }
                if !entry.changes.is_empty() {
                    record.restored_changes = Some(entry.changes.clone());
                }
                if !entry.steers.is_empty() {
                    record.restored_steers = Some(entry.steers.clone());
                }
            }
            record.history_pending = record.antigravity.is_some()
                || (!thread.sessions.is_empty() && self.catalog.is_some());
            let steers = record.restored_steers.clone().unwrap_or_default();
            histories.push((
                thread.id,
                thread.sessions,
                record.antigravity.clone(),
                steers,
            ));
            added.push(record);
        }
        // Clients put a new thread first, so the newest goes last.
        for thread in added.iter().rev() {
            self.clients.broadcast(&ServerEvent::ThreadUpdated {
                thread: thread.snapshot.clone(),
            });
        }
        self.threads.splice(0..0, added);
        for (thread_id, sessions, antigravity, steers) in histories {
            match antigravity {
                Some(session) => self.load_antigravity_history(thread_id, session),
                None if !sessions.is_empty() => self.load_history(thread_id, sessions, steers),
                None => {}
            }
        }
    }

    /// Reads what a restored Antigravity thread showed, off the main loop; it arrives as
    /// `Inbox::History`.
    fn load_antigravity_history(&self, thread_id: String, session: String) {
        let (forks, inbox) = (self.forks.clone(), self.inbox.clone());
        nanocode_executor::spawn_blocking(move || {
            let (messages, points) = forks.messages(&session).map_or_else(
                || {
                    let text = "Armada's copy of this thread's messages is missing. \
                                Antigravity still has the conversation.";
                    let (id, role) = (replay_id(&session, 0), MessageRole::System);
                    let message = ChatMessage::new(id, role, text.to_owned());
                    (vec![message], BTreeMap::new())
                },
                |kept| (kept.messages, kept.points),
            );
            let _ = inbox.send(Inbox::History {
                thread_id,
                messages: Ok(messages),
                points,
            });
        });
    }

    /// Reads a restored thread's history from its sessions' transcripts, off the main loop;
    /// it arrives as `Inbox::History`.
    /// `steers` are the thread's (see [`ThreadEntry::steers`]).
    fn load_history(
        &self,
        thread_id: String,
        sessions: Vec<StoredSession>,
        steers: BTreeMap<usize, String>,
    ) {
        let Some(catalog) = self.catalog.clone() else {
            return;
        };
        let inbox = self.inbox.clone();
        let forks = self.forks.clone();
        nanocode_executor::spawn(async move {
            let mut transcripts = Vec::with_capacity(sessions.len());
            for session in &sessions {
                let items = match catalog.transcript(&session.id, &session.family).await {
                    Ok(items) => Ok(items),
                    // A fork without a turn yet: there are only the messages before it.
                    Err(_) if forks.unstarted_since(&session.id).is_some() => Ok(Vec::new()),
                    Err(err) => Err(err.to_string()),
                };
                transcripts.push(items);
            }
            let messages = replay_history(&thread_id, &sessions, transcripts, &steers, &forks);
            let _ = inbox.send(Inbox::History {
                thread_id,
                messages: Ok(messages),
                points: BTreeMap::new(),
            });
        });
    }

    /// Shows a restored thread's history, before anything the thread gained since.
    fn show_history(
        &mut self,
        thread_id: &str,
        messages: std::result::Result<Vec<ChatMessage>, String>,
        points: BTreeMap<String, String>,
    ) {
        let Some(idx) = self.thread_index(thread_id) else {
            return;
        };
        match messages {
            Ok(mut messages) => {
                let thread = &mut self.threads[idx];
                let images = thread.restored_attachments.take().unwrap_or_default();
                // The replay marked the steers.
                thread.restored_steers = None;
                show_changes(&mut messages, thread.restored_changes.take().as_ref());
                let prompts = messages.iter_mut().filter(|m| m.role == MessageRole::User);
                for (n, prompt) in prompts.enumerate() {
                    if let Some(images) = images.get(&n) {
                        prompt.attachments.clone_from(images);
                    }
                }
                let workspace = self.threads[idx].snapshot.workspace.as_str();
                for part in messages.iter_mut().flat_map(|m| &mut m.parts) {
                    self.name_thread(workspace, part);
                }
                let thread = &mut self.threads[idx];
                let points = points.into_iter();
                let points = points.map(|(id, message)| (id, Point::Antigravity(message)));
                thread.turns.extend(points);
                let gained = !thread.snapshot.messages.is_empty();
                thread.snapshot.messages.splice(0..0, messages);
                let was_pending = std::mem::take(&mut thread.history_pending);
                if was_pending && gained && thread.antigravity.is_some() {
                    self.keep_messages(idx, 0);
                }
                self.broadcast_thread(idx);
            }
            Err(err) => {
                eprintln!("armadad: could not read history for thread {thread_id}: {err}");
                let thread = &mut self.threads[idx];
                thread.history_pending = false;
                let text = format!("Could not read this thread's history from Nanocode: {err}");
                let id = thread
                    .sessions
                    .last()
                    .map(|session| replay_id(session, thread.snapshot.messages.len() + 1))
                    .unwrap_or_else(new_id);
                thread
                    .snapshot
                    .messages
                    .push(ChatMessage::new(id, MessageRole::System, text.clone()));
                self.broadcast_thread(idx);
                self.notice(thread_id.to_owned(), text);
            }
        }
    }

    fn start_turn(&mut self, idx: usize, prompt: UserPrompt) {
        let thread = &mut self.threads[idx];
        let snap = &mut thread.snapshot;
        if thread.title == TitleKind::Placeholder
            && thread.sessions.is_empty()
            && thread.antigravity.is_none()
            && let Some(title) = prompt_title(&prompt.text)
        {
            snap.title = title;
            thread.title = TitleKind::Generated;
        }
        let now = Some(unix_now());
        snap.messages.push(ChatMessage {
            sent_at: now,
            attachments: prompt.attachments.clone(),
            from: prompt.from.clone(),
            ..ChatMessage::new(new_id(), MessageRole::User, prompt.text.clone())
        });
        snap.status = ThreadStatus::Busy;
        // The ones that finished were the last prompt's.
        snap.subagents.retain(|s| s.state.is_active());
        let harness = snap.harness;
        thread.begin_reply();
        self.broadcast_thread(idx);
        // The registry keeps the prompt's images: Nanocode's transcript won't.
        if !prompt.attachments.is_empty() {
            self.save_thread(idx);
        }

        if harness == armada_proto::HarnessKind::LocalEcho {
            let echo = format!(
                "**Local Echo** (`{}`)\n\n> {}\n\nPick a **Claude** or **Codex** model with `⌘K` to run live Nanocode turns.",
                self.threads[idx].snapshot.workspace, prompt.text,
            );
            self.commit_comment_dispatch(prompt.dispatch);
            return self.settle(idx, Ok(echo), None);
        }
        if harness == HarnessKind::Antigravity {
            return self.spawn_antigravity_turn(idx, prompt);
        }
        self.spawn_turn(idx, prompt);
    }

    /// Runs an Antigravity turn as its own task, which reports back like a Nanocode one.
    fn spawn_antigravity_turn(&mut self, idx: usize, prompt: UserPrompt) {
        let conversation = match self.conversation(idx) {
            Ok(conversation) => conversation,
            Err(err) => return self.settle(idx, Err(err), None),
        };
        let dispatch = prompt.dispatch.clone();
        let text = prompt.agent_text();
        let harness = HarnessKind::Antigravity;
        let prompt = self.attachments.prompt(&text, &prompt.attachments, harness);
        let (id, send) = self.new_task();
        let (task, cancel, steers) = self.turn_task(id, idx);
        let recap = self.recap(idx);
        let artifact_notice = self.artifact_revision_notice(idx);
        let thread = &mut self.threads[idx];
        let turn = AntigravityTurn {
            conversation,
            prompt,
            recap,
            artifact_notice,
            steers,
            cancel,
        };
        thread.task = Some(task);
        // With the prompt, should armadad not see the turn's end.
        if thread.antigravity.is_some() {
            self.keep_messages(idx, 0);
        }
        nanocode_executor::spawn(turn.run(send));
        self.commit_comment_dispatch(dispatch);
    }

    /// What thread `idx` said before the prompt and the reply that its turn starts with, for a
    /// session that doesn't have it. `None` when it's the thread's first conversation.
    fn recap(&self, idx: usize) -> Option<String> {
        let thread = &self.threads[idx];
        let (before, _) = thread.snapshot.messages.split_last_chunk::<2>()?;
        threads::recap(before).filter(|_| thread.started())
    }

    /// Keeps thread `idx`'s agent between tasks, watched for turns Nanocode starts itself.
    fn keep_agent(&mut self, idx: usize, bound: Option<BoundAgent>) {
        let inbox = self.inbox.clone();
        let thread = &mut self.threads[idx];
        thread.handle = bound.as_ref().map(|b| b.agent.clone());
        thread.agent = bound.map(|bound| {
            let session = bound.agent.session_id().to_owned();
            IdleAgent::watch(bound, move || drop(inbox.send(Inbox::Woke(session))))
        });
    }

    /// Updates the subagents of the thread whose agent they belong to.
    fn subagent_news(&mut self, report: subagents::Report) {
        let thread = self
            .threads
            .iter_mut()
            .find(|t| t.sessions.contains(&report.root));
        // None once the thread is closed, or went back to before its agent started them.
        let Some(thread) = thread else {
            return;
        };
        if let Some(edits) = thread.edits() {
            report.observe_edits(edits);
        }
        let Some(changed) = subagents::apply(&mut thread.snapshot.subagents, report) else {
            return;
        };
        let event = ServerEvent::SubagentUpdated {
            thread_id: thread.snapshot.id.clone(),
            subagent: changed.clone(),
        };
        self.clients.broadcast(&event);
    }

    /// Shows the turn Nanocode started in `session` when a subagent finished, as its own
    /// task. A thread that got busy since shows it itself: the task has the agent.
    fn follow_turn(&mut self, session: &str) {
        let idle = |t: &ThreadRecord| {
            let agent = t.agent.as_ref();
            t.task.is_none() && agent.is_some_and(|idle| idle.agent.session_id() == session)
        };
        let Some(idx) = self.threads.iter().position(idle) else {
            return;
        };
        let Ok(runtime) = self.runtime_for(idx) else {
            return;
        };
        let (id, send) = self.new_task();
        let (task, cancel, steers) = self.turn_task(id, idx);
        let thread = &mut self.threads[idx];
        let Some(idle) = thread.agent.take() else {
            return;
        };
        thread.task = Some(task);
        thread.snapshot.status = ThreadStatus::Busy;
        thread.begin_reply();
        self.broadcast_thread(idx);
        nanocode_executor::spawn(async move {
            match idle.take().await {
                Some(bound) => agents::follow(&runtime, bound, cancel, steers, send).await,
                None => send(TaskUpdate::TurnFinished {
                    bound: None,
                    outcome: Err("Lost the thread's agent".to_owned()),
                    interrupted: false,
                    checkpoint: None,
                }),
            }
        });
    }

    /// The prompt thread `idx`'s task was to run came just after Nanocode started a turn: the
    /// task shows that one instead, steered with the prompt (or, if it can't be, followed by
    /// it), as a prompt sent a moment later would be.
    fn yielded(&mut self, idx: usize) {
        let messages = &mut self.threads[idx].snapshot.messages;
        let reply = messages.pop_if(|m| m.streaming);
        let prompt = messages.pop_if(|m| m.role == MessageRole::User);
        messages.extend(reply);
        let Some(prompt) = prompt else {
            return;
        };
        let id = new_id();
        let prompt = UserPrompt {
            text: prompt.content,
            attachments: prompt.attachments,
            from: prompt.from,
            dispatch: None,
        };
        let queued = prompt.queued(id.clone());
        self.threads[idx].snapshot.queued.insert(0, queued);
        self.steer(idx, &id);
        self.broadcast_thread(idx);
        self.broadcast_queue(idx);
    }

    /// Task `id`, running a turn of thread `idx` whose changes are counted.
    fn turn_task(
        &mut self,
        id: u64,
        idx: usize,
    ) -> (
        RunningTask,
        oneshot::Receiver<()>,
        UnboundedReceiver<SteerCommand>,
    ) {
        let (mut task, cancel, steers) = RunningTask::turn(id);
        let workspace = self.threads[idx].snapshot.workspace.clone();
        let beside = |t: &&mut ThreadRecord| t.snapshot.workspace == workspace;
        for thread in self.threads.iter_mut().filter(beside) {
            if let Some(other) = thread.task.as_mut().filter(|t| t.counter.is_some()) {
                other.shared = true;
                task.shared = true;
            }
        }
        task.counter = Some(git::Counter::start(workspace.into()));
        (task, cancel, steers)
    }

    /// Counts what the turn that `message_id` ended changed, off the main loop.
    fn count_turn(&self, idx: usize, message_id: String, counter: git::Counter, shared: bool) {
        let thread_id = self.threads[idx].snapshot.id.clone();
        let inbox = self.inbox.clone();
        std::thread::spawn(move || {
            if let Some(mut changes) = counter.finish() {
                changes.shared = shared;
                let _ = inbox.send(Inbox::Counted {
                    thread_id,
                    message_id,
                    changes,
                });
            }
        });
    }

    /// Shows and saves what a turn changed.
    fn counted(&mut self, thread_id: String, message_id: String, changes: TurnChanges) {
        let Some(idx) = self.thread_index(&thread_id) else {
            return;
        };
        let messages = &mut self.threads[idx].snapshot.messages;
        let Some(message) = messages.iter_mut().find(|m| m.id == message_id) else {
            return; // rolled back meanwhile
        };
        message.changes = Some(changes.clone());
        self.save_thread(idx);
        self.clients.broadcast(&ServerEvent::TurnCounted {
            thread_id,
            message_id,
            changes,
        });
    }

    /// Runs a Nanocode turn as its own task, which reports back through `Inbox::Task`.
    fn spawn_turn(&mut self, idx: usize, prompt: UserPrompt) {
        let snap = &self.threads[idx].snapshot;
        let (harness, model, effort) = (snap.harness, snap.model.clone(), snap.effort);
        let dispatch = prompt.dispatch.clone();
        let prompt = self
            .attachments
            .prompt(&prompt.agent_text(), &prompt.attachments, harness);
        let checked = self.openrouter.check(&model);
        let selection = match checked.and_then(|()| model_selection(harness, &model)) {
            Ok(selection) => selection,
            Err(err) => return self.settle(idx, Err(err), None),
        };
        let runtime = match self.runtime_for(idx) {
            Ok(runtime) => runtime,
            Err(err) => return self.settle(idx, Err(err), None),
        };
        let (id, send) = self.new_task();
        let (task, cancel, steers) = self.turn_task(id, idx);
        // Nanocode carries its own conversations on.
        let moves = self.threads[idx].antigravity.is_some();
        let recap = if moves { self.recap(idx) } else { None };
        let artifact_notice = self.artifact_revision_notice(idx);
        let thread = &mut self.threads[idx];
        let job = TurnJob {
            runtime,
            plan: thread.plan(),
            bound: thread.agent.take(),
            target: Target {
                harness,
                model,
                effort,
                selection,
            },
            prompt,
            recap,
            artifact_notice,
            title: thread.session_title(),
            cancel,
            steers,
        };
        thread.task = Some(task);
        nanocode_executor::spawn(job.run(send));
        self.commit_comment_dispatch(dispatch);
    }

    fn handle_task_update(&mut self, task_id: u64, update: TaskUpdate) {
        let Some(idx) = self
            .threads
            .iter()
            .position(|t| t.task.as_ref().is_some_and(|task| task.id == task_id))
        else {
            // The thread was closed mid-task: drop the update, but release its agents.
            self.claim_for_closed(task_id, &update);
            self.forks.remove(&update.sessions());
            return update.release();
        };
        match update {
            TaskUpdate::Event(TurnEvent::Steered(id)) => self.steered(idx, &id),
            TaskUpdate::Event(TurnEvent::Background(notices)) => {
                let now = Some(unix_now());
                let notices = notices.into_iter().map(|text| ChatMessage {
                    sent_at: now,
                    ..ChatMessage::new(new_id(), MessageRole::System, text)
                });
                self.threads[idx].split_reply(notices);
                self.broadcast_thread(idx);
            }
            TaskUpdate::Antigravity(session) => self.record_antigravity_session(idx, session),
            TaskUpdate::ContextWindow { model, tokens } => {
                self.record_context_window(&model, tokens);
            }
            TaskUpdate::Yielded => self.yielded(idx),
            TaskUpdate::SteerRefused(id) => {
                let thread = &mut self.threads[idx];
                if let Some(task) = &mut thread.task {
                    task.steering.sent.remove(&id);
                }
                if let Some(prompt) = thread.snapshot.queued.iter_mut().find(|p| p.id == id) {
                    prompt.steering = false;
                    self.broadcast_queue(idx);
                }
            }
            TaskUpdate::SteerWithdrawn { id, withdrawn } => {
                let thread = &mut self.threads[idx];
                if let Some(task) = &mut thread.task {
                    task.steering.withdrawing.remove(&id);
                    if withdrawn {
                        task.steering.sent.remove(&id);
                    }
                }
                if withdrawn {
                    thread.snapshot.queued.retain(|p| p.id != id);
                    let removed = thread.queued_dispatches.remove(&id);
                    if let Some((aid, _)) = removed {
                        self.republish_artifact_ids([aid]);
                    }
                } else {
                    let thread_id = thread.snapshot.id.clone();
                    let text = "Too late to take that back: the agent has it".to_owned();
                    self.notice(thread_id, text);
                }
                // The client dropped it already: this puts it back if it stays.
                self.broadcast_queue(idx);
            }
            TaskUpdate::Event(TurnEvent::Context(tokens)) => self.record_context(idx, tokens),
            TaskUpdate::Event(TurnEvent::Call {
                call,
                time,
                response,
            }) => {
                let weights = response.and_then(|id| self.requests.take(&id));
                let thread = &mut self.threads[idx];
                thread.context.add(call, weights.as_ref());
                if let Some(timed) = time.and_then(|time| thread.time_call(call.output, time)) {
                    self.clients.broadcast(&timed);
                }
                self.record_context(idx, call.input + call.output);
            }
            TaskUpdate::Event(mut event) => {
                // It may have changed files: the last one's rescan waits for the turn's end.
                if matches!(event, TurnEvent::ToolResult { .. })
                    && self.scanned.elapsed() > TOOL_RESCAN
                {
                    self.scanned = Instant::now();
                    self.rescan_workspace(self.threads[idx].workspace());
                }
                if let Some(edits) = self.threads[idx].edits() {
                    edits.observe(None, &event);
                }
                if let TurnEvent::ToolCall(tool, paths) = event {
                    let mut part = MessagePart::Tool(tool);
                    self.name_thread(&self.threads[idx].snapshot.workspace, &mut part);
                    let MessagePart::Tool(tool) = part else {
                        return;
                    };
                    event = TurnEvent::ToolCall(tool, paths);
                }
                if matches!(
                    event,
                    TurnEvent::Text(_) | TurnEvent::Reasoning { .. } | TurnEvent::ToolCall(..)
                ) && let Some(timed) = self.threads[idx].time_first()
                {
                    self.clients.broadcast(&timed);
                }
                // The streaming assistant message is always the last one during a turn.
                let snap = &mut self.threads[idx].snapshot;
                let Some(msg) = snap.messages.last_mut().filter(|m| m.streaming) else {
                    return;
                };
                if let Some(event) = apply_event(msg, &snap.id, event) {
                    self.clients.broadcast(&event);
                }
            }
            TaskUpdate::Notice(text) => {
                let thread_id = self.threads[idx].snapshot.id.clone();
                self.notice(thread_id, text);
            }
            TaskUpdate::Covered(items) => self.threads[idx].covered = Some(items),
            TaskUpdate::Starting(session) => self.threads[idx].starting = Some(session),
            TaskUpdate::Session { agent, change } => {
                let session = agent.session_id().to_owned();
                self.threads[idx].starting = None;
                self.threads[idx].handle = Some(agent);
                self.record_session(idx, session, change);
            }
            TaskUpdate::TurnFinished {
                bound,
                outcome,
                interrupted,
                checkpoint,
            } => {
                let thread = &mut self.threads[idx];
                thread.starting = None;
                if let Some(msg) = thread.snapshot.messages.last_mut().filter(|m| m.streaming) {
                    msg.interrupted = interrupted;
                    if let Some(point) = checkpoint {
                        msg.rewind_point = true;
                        thread.turns.insert(msg.id.clone(), point);
                    }
                }
                let mut task = thread.task.take();
                let started = task.as_ref().map(|task| task.started);
                let ended = thread.snapshot.messages.last().map(|m| m.id.clone());
                let counted = task
                    .as_mut()
                    .and_then(|t| Some((t.counter.take()?, t.shared)));
                // Steers the turn didn't read run after it, but not ones the user took back.
                if let Some(task) = task
                    && thread.snapshot.queued.iter().any(|p| p.steering)
                {
                    let withdrawing = task.steering.withdrawing;
                    thread
                        .snapshot
                        .queued
                        .retain(|p| !withdrawing.contains(&p.id));
                    for prompt in &mut thread.snapshot.queued {
                        prompt.steering = false;
                    }
                }
                // Drop any leftover queued_dispatches entries whose prompts left the queue (e.g.
                // a steered prompt that was interrupted before being read) so those comments never
                // stay stuck as "queued" forever.
                let still_queued: HashSet<String> = thread
                    .snapshot
                    .queued
                    .iter()
                    .map(|p| p.id.clone())
                    .collect();
                let mut orphaned_artifacts = Vec::new();
                thread.queued_dispatches.retain(|pid, (aid, _)| {
                    let keep = still_queued.contains(pid);
                    if !keep {
                        orphaned_artifacts.push(aid.clone());
                    }
                    keep
                });
                let harness = thread.snapshot.harness;
                let model = thread.snapshot.model.clone();
                // Antigravity's turns leave alone the agent the thread may still have.
                if self.threads[idx].agent.is_none() {
                    self.keep_agent(idx, bound.map(|b| *b));
                }
                let workspace = self.threads[idx].workspace();
                // A turn spends the subscription's allowance: show what's left.
                self.settle(idx, outcome, started);
                // With the size of its context now.
                self.save_thread(idx);
                if let Some((message_id, (counter, shared))) = ended.zip(counted) {
                    self.count_turn(idx, message_id, counter, shared);
                }
                if !orphaned_artifacts.is_empty() {
                    self.republish_artifact_ids(orphaned_artifacts);
                }
                self.refresh_workspace_artifacts(&workspace);
                self.rescan_workspace(workspace);
                let provider = self.model_provider(harness, &model);
                self.refresh_usage(harness, provider, USAGE_MIN_AGE);
                self.run_queued(idx);
            }
            TaskUpdate::CompactFinished { bound, outcome } => {
                self.threads[idx].task = None;
                self.keep_agent(idx, bound.map(|b| *b));
                self.compacted(idx, outcome);
                self.keep_shown(idx);
                self.save_thread(idx);
                self.run_queued(idx);
            }
            TaskUpdate::ForkFinished { source, fork } => {
                let thread = &mut self.threads[idx];
                let Some(task) = thread.task.take() else {
                    return;
                };
                let (new_thread_id, title, upto) = match task.kind {
                    TaskKind::Fork {
                        new_thread_id,
                        title,
                        upto,
                    } => (new_thread_id, title, upto),
                    TaskKind::Rewind { upto, prompt } => {
                        return self.finish_rewind(idx, source, fork, &upto, prompt);
                    }
                    TaskKind::Turn | TaskKind::Compact => return,
                };
                let source_id = thread.snapshot.id.clone();
                self.keep_agent(idx, source.map(|b| *b));
                // The fork copies the source's messages before prompts queued during the
                // fork start there: the fork's session never saw them.
                match fork {
                    Ok(fork) => {
                        self.add_fork(idx, new_thread_id, title, Some(fork), upto.as_deref());
                    }
                    Err(message) => self.clients.broadcast(&ServerEvent::Error {
                        thread_id: Some(source_id.clone()),
                        message,
                    }),
                }
                // Adding the fork moved the source down the list.
                if let Some(idx) = self.thread_index(&source_id) {
                    self.run_queued(idx);
                }
            }
        }
    }

    /// Adds the sessions a closed thread's task reports to its registry entry, so they
    /// don't come back as threads.
    fn claim_for_closed(&mut self, task_id: u64, update: &TaskUpdate) {
        let Some(thread_id) = self.closed_tasks.get(&task_id) else {
            return;
        };
        if let Some(entry) = self.registry.threads.get_mut(thread_id) {
            let new: Vec<_> = update
                .sessions()
                .into_iter()
                .filter(|session| !entry.sessions.contains(session))
                .collect();
            if !new.is_empty() {
                entry.sessions.extend(new);
                self.writer.save(&self.registry);
            }
        }
        if update.is_final() {
            self.closed_tasks.remove(&task_id);
        }
    }

    /// Records that thread `idx` is in `session` now. A new session joins the thread's
    /// sessions (and the registry), with a notice where the thread changed sessions.
    fn record_session(&mut self, idx: usize, session: String, change: SessionChange) {
        let thread = &mut self.threads[idx];
        if change == SessionChange::Reopened || thread.sessions.last() == Some(&session) {
            return;
        }
        thread.sessions.push(session.clone());
        let left = thread.antigravity.take();
        // A new conversation (another harness, or a restart without the old context) can't
        // fork from the old one's turns.
        if left.is_some()
            || matches!(
                change,
                SessionChange::Switched | SessionChange::Restarted(_)
            )
        {
            thread.forget_turns();
            thread.context.changed();
        }
        let snap = &mut thread.snapshot;
        if left.is_some() {
            snap.context_tokens = None;
        }
        snap.nanocode_session_id = Some(session);
        let label = model_label(&self.models, snap);
        let note = match change {
            SessionChange::Switched => Some(switch_notice(&label)),
            SessionChange::Restarted(reason) => Some(format!(
                "{reason}. This turn starts a new {label} session without the earlier context."
            )),
            SessionChange::Spawned if left.is_some() => Some(recap_notice(&label)),
            SessionChange::Spawned | SessionChange::Reopened => None,
        };
        if let Some(note) = note {
            // The new session answers the running turn.
            self.note_before_turn(idx, note);
        }
        self.save_thread(idx);
        if left.is_some() {
            // The new session's transcript starts with the running turn.
            let before = self.threads[idx].snapshot.messages.len().saturating_sub(2);
            self.keep_first(idx, before, 0);
            self.forget_sessions(&left);
        }
    }

    /// Records that thread `idx` is in `session` of Antigravity's now, with a notice if it had
    /// another conversation: one that's gone, or a Nanocode one.
    fn record_antigravity_session(&mut self, idx: usize, session: String) {
        let thread = &mut self.threads[idx];
        let note = if thread.antigravity.is_some() {
            Some(
                "Antigravity doesn't have this conversation any more. This turn starts a new \
                 one, with a recap of this thread's latest messages."
                    .to_owned(),
            )
        } else if thread.started() {
            Some(recap_notice(&model_label(&self.models, &thread.snapshot)))
        } else {
            None
        };
        let left = thread.leave();
        thread.antigravity = Some(session);
        if let Some(note) = note {
            self.note_before_turn(idx, note);
        }
        self.save_thread(idx);
        self.keep_messages(idx, 0);
        // Only now that its messages are kept with the new session.
        self.forget_sessions(&left);
    }

    /// Shows `note` before the running turn's prompt and reply.
    fn note_before_turn(&mut self, idx: usize, note: String) {
        let snap = &mut self.threads[idx].snapshot;
        let at = snap.messages.len().saturating_sub(2);
        let message = ChatMessage {
            sent_at: Some(unix_now()),
            ..ChatMessage::new(new_id(), MessageRole::System, note)
        };
        snap.messages.insert(at, message);
        self.broadcast_thread(idx);
    }

    /// Sends queued prompt `prompt_id` into the thread's running turn, which the agent
    /// reads at its next step. Returns whether it did: a thread that runs no turn (or a
    /// fork) keeps it queued.
    fn steer(&mut self, idx: usize, prompt_id: &str) -> bool {
        let thread = &mut self.threads[idx];
        let harness = thread.snapshot.harness;
        let Some(task) = &mut thread.task else {
            return false;
        };
        let Some(tx) = &task.steering.tx else {
            return false;
        };
        let Some(queued) = thread
            .snapshot
            .queued
            .iter_mut()
            .find(|p| p.id == prompt_id && !p.steering)
        else {
            return false;
        };
        let user = UserPrompt::from(queued.clone());
        let prompt = self
            .attachments
            .prompt(&user.agent_text(), &user.attachments, harness);
        let id = prompt_id.to_owned();
        if tx.send(SteerCommand::Send { id, prompt }).is_err() {
            return false;
        }
        queued.steering = true;
        task.steering.sent.insert(prompt_id.to_owned(), user);
        true
    }

    /// Passes on that the user allows, or declines, tool call `call_id`. Returns whether it
    /// waited for that: another client may have answered, or its turn ended.
    fn permit(&mut self, idx: usize, call_id: String, allow: bool) -> bool {
        let thread = &mut self.threads[idx];
        let snap = &mut thread.snapshot;
        let reply = snap.messages.last_mut().filter(|m| m.streaming);
        let Some((reply, tx)) =
            reply.zip(thread.task.as_ref().and_then(|t| t.steering.tx.as_ref()))
        else {
            return false;
        };
        let message_id = reply.id.clone();
        let Some((index, tool)) =
            tool_mut(reply, &call_id).filter(|(_, tool)| tool.state == ToolState::Waiting)
        else {
            return false;
        };
        if tx.send(SteerCommand::Permit { call_id, allow }).is_err() {
            return false;
        }
        tool.state = if allow {
            ToolState::Running
        } else {
            ToolState::Declined
        };
        tool.approval = None;
        let part = MessagePart::Tool(tool.clone());
        self.clients.broadcast(&ServerEvent::PartUpdated {
            thread_id: snap.id.clone(),
            message_id,
            index,
            part,
        });
        true
    }

    /// The agent read steer `id`: it leaves the queue for the transcript, where it ends the
    /// reply so far; the rest of the turn streams into a new one after it.
    fn steered(&mut self, idx: usize, id: &str) {
        let thread = &mut self.threads[idx];
        let Some(task) = &mut thread.task else {
            return;
        };
        // An interrupt may have taken it out of the queue: the transcript still gets it.
        let Some(prompt) = task.steering.sent.remove(id) else {
            return;
        };
        task.steering.withdrawing.remove(id);
        let dispatch = thread.queued_dispatches.remove(id);
        thread.snapshot.queued.retain(|p| p.id != id);
        thread.split_reply([ChatMessage {
            sent_at: Some(unix_now()),
            attachments: prompt.attachments,
            from: prompt.from,
            steered: true,
            ..ChatMessage::new(new_id(), MessageRole::User, prompt.text)
        }]);
        self.broadcast_thread(idx);
        self.broadcast_queue(idx);
        // The registry keeps which prompts were steers: the transcript lists them twice.
        self.save_thread(idx);
        self.commit_comment_dispatch(dispatch);
    }

    /// Starts the thread's queued prompts while it is free.
    fn run_queued(&mut self, idx: usize) {
        // A turn that settles at once (e.g. no runtime) must not strand the rest.
        while self.threads[idx].task.is_none() && !self.threads[idx].snapshot.queued.is_empty() {
            let next = self.threads[idx].snapshot.queued.remove(0);
            let dispatch = self.threads[idx].queued_dispatches.remove(&next.id);
            self.broadcast_queue(idx);
            let mut prompt: UserPrompt = next.into();
            prompt.dispatch = dispatch;
            self.start_turn(idx, prompt);
        }
    }

    /// Completes the thread's streaming assistant message and broadcasts the thread.
    /// `started` is when the turn task started, for turns that ran one.
    fn settle(
        &mut self,
        idx: usize,
        outcome: std::result::Result<String, String>,
        started: Option<Instant>,
    ) {
        let snap = &mut self.threads[idx].snapshot;
        snap.status = if outcome.is_ok() {
            ThreadStatus::Idle
        } else {
            ThreadStatus::Error
        };
        if let Some(msg) = snap.messages.last_mut().filter(|m| m.streaming) {
            let duration_ms =
                started.map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
            finish_message(msg, outcome, duration_ms);
        }
        self.keep_shown(idx);
        self.broadcast_thread(idx);
    }
}

/// The harness and model `thread` is set to, as its notices name them.
fn model_label(models: &[ModelEntry], thread: &ThreadSnapshot) -> String {
    let model = model_name(models, thread.harness, &thread.model);
    format!("{} · {model}", thread.harness.label())
}

/// Rebuilds a restored thread's messages from each session's transcript (or load error) and
/// any messages kept in `forks` before a fork or compaction.
fn replay_history(
    thread_id: &str,
    sessions: &[StoredSession],
    transcripts: Vec<std::result::Result<Vec<TranscriptItem>, String>>,
    steers: &BTreeMap<usize, String>,
    forks: &ForkStore,
) -> Vec<ChatMessage> {
    let mut messages: Vec<ChatMessage> = Vec::new();
    for (n, (session, transcript)) in sessions.iter().zip(transcripts).enumerate() {
        let kept = forks.messages(&session.id);
        let items = match transcript {
            Ok(items) => items,
            Err(err) => {
                if let Some(kept) = kept {
                    messages = kept.messages;
                    distinct_ids(&mut messages, &session.id);
                }
                eprintln!(
                    "armadad: could not read history for thread {thread_id} (session {}): {err}",
                    session.id
                );
                let note = if messages.is_empty() {
                    format!("Could not read this thread's history from Nanocode: {err}")
                } else {
                    format!("Could not read later messages from Nanocode: {err}")
                };
                messages.push(ChatMessage::new(
                    replay_id(&session.id, messages.len() + 1),
                    MessageRole::System,
                    note,
                ));
                continue;
            }
        };
        let whole = kept.is_some();
        let items = if let Some(kept) = kept {
            // Everything the thread showed, over what its other sessions tell.
            messages = kept.messages;
            distinct_ids(&mut messages, &session.id);
            items.into_iter().skip(kept.covers).collect()
        } else {
            let shown: Vec<&str> = messages
                .iter()
                .filter(|m| m.role == MessageRole::User)
                .map(|m| m.content.as_str())
                .collect();
            new_items(&shown, items)
        };
        if n > 0 && !whole {
            messages.push(ChatMessage::new(
                replay_id(&session.id, 0),
                MessageRole::System,
                switch_notice(&session.label),
            ));
        }
        let start = messages.len();
        messages.extend(replay_steered(
            items,
            session.harness,
            &session.model,
            &session.id,
            steers,
            &messages,
        ));
        // A transcript has no times. Its last reply ended about when the session last
        // changed, which dates the thread's latest activity and its unread reply.
        if let Some(reply) = messages[start..]
            .iter_mut()
            .rev()
            .find(|m| m.role == MessageRole::Assistant && m.sent_at.is_none())
        {
            reply.sent_at = Some(session.updated_at);
        }
    }
    messages
}

/// Puts what a thread's turns changed back on the replies that ended them (see
/// [`ThreadEntry::changes`]).
fn show_changes(messages: &mut [ChatMessage], changes: Option<&BTreeMap<usize, TurnChanges>>) {
    let Some(changes) = changes else {
        return;
    };
    let users = messages.iter().filter(|m| m.role == MessageRole::User);
    let mut prompts = users.count();
    let mut shown = HashSet::new();
    for message in messages.iter_mut().rev() {
        message.changes = None;
        match message.role {
            MessageRole::User => prompts -= 1,
            MessageRole::Assistant if shown.insert(prompts) => {
                message.changes = changes.get(&prompts).cloned();
            }
            _ => {}
        }
    }
}

fn workspace_summary(path: &Path, state: &WorkspaceState) -> WorkspaceSummary {
    WorkspaceSummary {
        path: path.display().to_string(),
        skills: state.skills.clone(),
        worktree: state.worktree.clone(),
        branch: state.branch.clone(),
        unstaged: state.unstaged.clone(),
    }
}

/// Runs the daemon on `addr`, keeping its state in `home` (see [`default_home`]).
pub fn run_daemon(addr: &str, home: PathBuf) -> Result<()> {
    std::fs::create_dir_all(&home)?;
    // Before anything can save over it: a registry that can't be read stops the daemon.
    let registry_path = home.join("threads.json");
    let registry = Registry::load(&registry_path)?;
    let listener = TcpListener::bind(addr)?;
    eprintln!("armadad listening on {addr} (home: {})", home.display());

    let (inbox_tx, mut inbox) = unbounded_channel::<Inbox>();

    let accept_inbox = inbox_tx.clone();
    std::thread::spawn(move || {
        let mut next_id: ClientId = 1;
        for incoming in listener.incoming() {
            match incoming {
                Ok(stream) => {
                    spawn_client_io(stream, next_id, accept_inbox.clone());
                    next_id += 1;
                }
                Err(err) => {
                    // E.g. out of file descriptors: back off rather than spin.
                    eprintln!("armadad: accepting a client: {err}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    });

    let exec = nanocode_executor::Builder::new_current_thread()
        .enable_all()
        .build()?;

    exec.block_on(async move {
        let forks = ForkStore::new(home.join("forks"));
        let (subagent_inbox, thread_inbox, artifact_inbox) =
            (inbox_tx.clone(), inbox_tx.clone(), inbox_tx.clone());
        let shown = home.join("shown");
        let thread_calls: threads::Requests = std::sync::Arc::new(move |call| {
            drop(thread_inbox.send(Inbox::Threads(call)));
        });
        let artifact_calls: artifact_tools::Requests = std::sync::Arc::new(move |call| {
            drop(artifact_inbox.send(Inbox::Artifacts(call)));
        });
        let thread_server = ThreadServer::start(
            std::sync::Arc::clone(&thread_calls),
            std::sync::Arc::clone(&artifact_calls),
        )
        .inspect_err(|err| eprintln!("armadad: Antigravity gets no Armada tools: {err}"));
        let acp = agy::client();
        let antigravity = Some(Antigravity {
            acp: acp.clone(),
            setup: Setup {
                instructions: surface_instructions(&shown).into(),
                threads: thread_server.ok(),
            },
            cache: home.join("antigravity.json"),
            fetch: Fetch::default(),
        });
        let openrouter = OpenRouter::load(&home);
        let (backend, sessions) = match gates::home_gates(&home).await {
            Ok(gate_store) => {
                let catalog = SessionCatalog::new(std::sync::Arc::clone(&gate_store));
                let sessions = catalog.list().await.unwrap_or_else(|err| {
                    eprintln!("armadad: listing Nanocode sessions: {err}");
                    Vec::new()
                });
                let requests = context::Requests::default();
                let backend = Backend {
                    artifacts: ArtifactStore::load(home.join("artifacts")),
                    attachments: AttachmentStore::new(home.join("attachments")),
                    requests: requests.clone(),
                    runtimes: Ok(Runtimes::new(
                        gate_store,
                        forks.clone(),
                        &shown,
                        std::sync::Arc::new(move |news| {
                            drop(subagent_inbox.send(Inbox::Subagent(news)));
                        }),
                        thread_calls,
                        artifact_calls,
                        requests.clone(),
                        openrouter.clone(),
                    )),
                    forks,
                    catalog: Some(catalog),
                    antigravity,
                    openrouter,
                    fetch_usage: true,
                    allow_tailscale: true,
                };
                (backend, sessions)
            }
            Err(err) => {
                eprintln!("armadad: opening Nanocode's session store: {err}");
                let backend = Backend {
                    artifacts: ArtifactStore::load(home.join("artifacts")),
                    attachments: AttachmentStore::new(home.join("attachments")),
                    forks,
                    runtimes: Err(format!("Nanocode's session store failed to open: {err}")),
                    catalog: None,
                    antigravity,
                    openrouter,
                    fetch_usage: true,
                    allow_tailscale: true,
                    requests: context::Requests::default(),
                };
                (backend, Vec::new())
            }
        };

        let tick_inbox = inbox_tx.clone();
        nanocode_executor::spawn(async move {
            loop {
                nanocode_executor::sleep(USAGE_INTERVAL).await;
                if tick_inbox.send(Inbox::UsageTick).is_err() {
                    break;
                }
            }
        });

        nanocode_executor::spawn(forward_shutdown_signals(inbox_tx.clone()));

        let writer = RegistryWriter::spawn(registry_path);
        let mut state = DaemonState::new(backend, registry, writer, sessions, inbox_tx);
        // Before a client connects: a thread's agent keeps the context window it starts with.
        state.refresh_openrouter_models();
        while let Some(msg) = inbox.recv().await {
            state.handle(msg);
            if state.exiting() {
                break;
            }
        }
        state.share.shut_down();
        state.writer.finish();
        acp.shut_down();
    });

    Ok(())
}

/// Turns the first Ctrl-C or SIGTERM into [`Inbox::Shutdown`]; a second one exits at once.
#[cfg(unix)]
async fn forward_shutdown_signals(inbox: UnboundedSender<Inbox>) {
    use nanocode_executor::signal::unix::{SignalKind, signal};
    let (Ok(mut interrupt), Ok(mut terminate)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        eprintln!("armadad: can't listen for Ctrl-C: turns running at exit won't stop cleanly");
        return;
    };
    let mut first = true;
    loop {
        nanocode_sync::select! {
            Some(()) = interrupt.recv() => {}
            Some(()) = terminate.recv() => {}
            else => return,
        }
        if !first {
            eprintln!("armadad: exiting now");
            std::process::exit(130);
        }
        first = false;
        eprintln!("armadad: shutting down (Ctrl-C again to exit at once)");
        if inbox.send(Inbox::Shutdown).is_err() {
            std::process::exit(130);
        }
    }
}

#[cfg(not(unix))]
async fn forward_shutdown_signals(inbox: UnboundedSender<Inbox>) {
    if nanocode_executor::signal::ctrl_c().await.is_ok() {
        let _ = inbox.send(Inbox::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use armada_proto::HarnessKind;
    use nanocode::ModelSelection;
    use nanocode::durability::TranscriptItem;

    const WORKSPACE: &str = "/src/armada";

    fn exec() -> nanocode_executor::Runtime {
        nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A daemon without Nanocode, with [`WORKSPACE`] open.
    fn daemon(registry: Registry, sessions: Vec<SessionSummary>) -> DaemonState {
        let (inbox, _rx) = unbounded_channel();
        let backend = Backend {
            artifacts: ArtifactStore::load(
                std::env::temp_dir().join(format!("armadad-artifacts-{}", new_id())),
            ),
            attachments: AttachmentStore::new(
                std::env::temp_dir().join(format!("armadad-attachments-{}", new_id())),
            ),
            forks: ForkStore::new(std::env::temp_dir().join(format!("armadad-forks-{}", new_id()))),
            runtimes: Err("no runtime in tests".into()),
            catalog: None,
            antigravity: None,
            openrouter: OpenRouter::default(),
            fetch_usage: false,
            allow_tailscale: false,
            requests: context::Requests::default(),
        };
        let mut state = DaemonState::new(
            backend,
            registry,
            RegistryWriter::disabled(),
            sessions,
            inbox,
        );
        state.workspaces.entry(WORKSPACE.into()).or_default();
        state
    }

    fn create(state: &mut DaemonState, model: Option<&str>) -> String {
        let id = new_id();
        state.handle_request(
            0,
            ClientRequest::CreateThread {
                id: id.clone(),
                workspace: WORKSPACE.into(),
                title: None,
                harness: model.map(|_| HarnessKind::Claude),
                model: model.map(str::to_owned),
                effort: None,
            },
        );
        id
    }

    fn prompt(state: &mut DaemonState, thread_id: &str, text: &str) {
        state.handle_request(
            0,
            ClientRequest::SendPrompt {
                thread_id: thread_id.into(),
                text: text.into(),
                replaces: None,
                attachments: Vec::new(),
                steer: false,
            },
        );
    }

    fn stored(id: &str, model: ModelSelection, updated: u64) -> SessionSummary {
        let mut record =
            nanocode::durability::SessionRecord::root(id, model, Some(PathBuf::from(WORKSPACE)));
        record.created_at_ms = updated - 1_000;
        record.updated_at_ms = updated;
        record.initial = Some(nanocode::durability::InitialSettings {
            thinking: nanocode::Thinking::High,
            service_tier: Default::default(),
        });
        SessionSummary {
            record,
            preview: Some("Fix the flaky build\nand more".into()),
        }
    }

    #[test]
    fn discovers_project_local_skills() {
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .to_path_buf();
        let skills = discover_skills(&workspace);
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"rune-ui"),
            "expected rune-ui skill in {names:?}"
        );
    }

    #[test]
    fn threads_need_a_known_workspace_a_fresh_id_and_a_real_model() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        let thread = &state.threads[0].snapshot;
        assert_eq!(thread.id, id);
        assert_ne!(
            thread.harness,
            HarnessKind::LocalEcho,
            "the default model is a live one"
        );
        assert!(!thread.model.is_empty());

        let mut bad = |id: String, workspace: &str, model: Option<&str>| {
            state.handle_request(
                0,
                ClientRequest::CreateThread {
                    id,
                    workspace: workspace.into(),
                    title: None,
                    harness: Some(HarnessKind::Claude),
                    model: model.map(str::to_owned),
                    effort: None,
                },
            );
        };
        bad(id, WORKSPACE, None);
        bad("thread-1".into(), WORKSPACE, None);
        bad(
            "67e55044-10b1-426f-9247-bb680e5fe0c8".into(),
            WORKSPACE,
            None,
        ); // a UUIDv4
        bad(new_id(), "/elsewhere", None);
        bad(new_id(), WORKSPACE, Some("claude-nonexistent-9"));
        assert_eq!(state.threads.len(), 1);
    }

    #[test]
    fn a_renamed_thread_keeps_its_title_past_the_first_prompt() {
        let mut state = daemon(Registry::default(), Vec::new());
        let rename = |thread_id: &str, title: &str| ClientRequest::RenameThread {
            thread_id: thread_id.to_owned(),
            title: title.to_owned(),
        };
        let named = create(&mut state, None);
        state.handle_request(0, rename(&named, "  Release\nprep  "));
        assert_eq!(state.threads[0].snapshot.title, "Release prep");
        state.handle_request(0, rename(&named, " \n "));
        assert_eq!(state.threads[0].snapshot.title, "Release prep");

        // With no runtime the turn fails at once, after the prompt would have named it.
        prompt(&mut state, &named, "Summarise the open plans");
        assert_eq!(state.threads[0].snapshot.messages.len(), 2);
        assert_eq!(state.threads[0].snapshot.title, "Release prep");
        assert_eq!(state.threads[0].snapshot.status, ThreadStatus::Error);

        // A thread nobody renamed is named by its first prompt's first line.
        let unnamed = create(&mut state, None);
        prompt(
            &mut state,
            &unnamed,
            "\nSummarise the open plans\nin detail",
        );
        assert_eq!(state.threads[0].snapshot.title, "Summarise the open plans");
        // Messages carry fresh UUIDs and the model that answered.
        let messages = &state.threads[0].snapshot.messages;
        assert!(messages.iter().all(|m| is_id(&m.id)));
        assert_eq!(
            messages[1].model.as_deref(),
            Some(state.threads[0].snapshot.model.as_str())
        );
    }

    #[test]
    fn harnesses_without_a_backend_fail_the_turn() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        state.threads[0].snapshot.harness = HarnessKind::Pi;
        state.threads[0].snapshot.model = "pi".into();
        prompt(&mut state, &id, "hello");
        let thread = &state.threads[0].snapshot;
        assert_eq!(thread.status, ThreadStatus::Error);
        assert!(matches!(
            thread.messages[1].parts.last(),
            Some(armada_proto::MessagePart::Error { message }) if message.contains("Pi")
        ));
    }

    /// `state` with a model of Antigravity's, and an `agy` that isn't there.
    fn with_antigravity(state: &mut DaemonState) {
        let offered = ModelEntry {
            harness: HarnessKind::Antigravity,
            id: "gemini-4-neon".into(),
            ..state.models[0].clone()
        };
        state.models.push(offered);
        state.antigravity = Some(Antigravity {
            acp: Acp::new(|| std::process::Command::new("/nonexistent/agy")),
            setup: Setup {
                instructions: "".into(),
                threads: None,
            },
            cache: state.forks.dir().join("antigravity.json"),
            fetch: Fetch::default(),
        });
    }

    fn pick(state: &mut DaemonState, harness: HarnessKind, model: &str) -> HarnessKind {
        let request = ClientRequest::SetModel {
            thread_id: state.threads[0].snapshot.id.clone(),
            harness,
            model: model.into(),
        };
        state.handle_request(0, request);
        state.threads[0].snapshot.harness
    }

    /// Prompts thread 0, whose turn becomes task `task` without running.
    fn start(state: &mut DaemonState, task: u64, text: &str) {
        let user = ChatMessage::new(new_id(), MessageRole::User, text.into());
        let thread = &mut state.threads[0];
        thread.snapshot.messages.push(user);
        thread.begin_reply();
        thread.task = Some(RunningTask::turn(task).0);
    }

    fn end(state: &mut DaemonState, task: u64, said: &str) {
        let finished = TaskUpdate::TurnFinished {
            bound: None,
            outcome: Ok(said.into()),
            interrupted: false,
            checkpoint: None,
        };
        state.handle_task_update(task, finished);
    }

    #[test]
    fn a_thread_moves_to_antigravity_with_a_recap() {
        let mut state = daemon(Registry::default(), Vec::new());
        let (id, _) = two_turns(&mut state);
        with_antigravity(&mut state);
        let (claude, agy) = (HarnessKind::Claude, HarnessKind::Antigravity);
        // Picking it alone changes nothing yet, but not during a turn.
        assert_eq!(pick(&mut state, agy, "gemini-4-neon"), agy);
        assert_eq!(pick(&mut state, claude, "claude-opus-5-5"), claude);
        assert_eq!(state.threads[0].sessions, ["s1"]);
        state.threads[0].task = Some(RunningTask::turn(6).0);
        assert_eq!(pick(&mut state, agy, "gemini-4-neon"), claude);
        state.threads[0].task = None;
        assert_eq!(pick(&mut state, agy, "gemini-4-neon"), agy);

        // A new session that doesn't start leaves the old one as it was.
        start(&mut state, 6, "third");
        let failed = TaskUpdate::TurnFinished {
            bound: None,
            outcome: Err("`agy` isn't there".into()),
            interrupted: false,
            checkpoint: None,
        };
        state.handle_task_update(6, failed);
        let thread = &mut state.threads[0];
        assert_eq!((thread.antigravity.as_ref(), thread.turns.len()), (None, 2));
        assert_eq!(thread.sessions, ["s1"]);
        thread.snapshot.messages.truncate(4);

        start(&mut state, 7, "third");
        let recap = state.recap(0).unwrap();
        assert!(recap.contains("first") && recap.contains("two"), "{recap}");
        assert!(!recap.contains("third"), "the prompt itself: {recap}");
        state.handle_task_update(7, TaskUpdate::Antigravity("agy-1".into()));
        end(&mut state, 7, "three");
        let thread = &state.threads[0];
        assert_eq!(thread.antigravity.as_deref(), Some("agy-1"));
        assert!(thread.sessions.is_empty() && thread.turns.is_empty());
        assert_eq!(thread.dropped, ["s1"], "it isn't a thread of its own now");
        assert!(!thread.snapshot.messages[1].rewind_point);
        let notice = &thread.snapshot.messages[4];
        assert!(
            notice.content.contains("starts with a recap"),
            "{}",
            notice.content
        );
        let entry = &state.registry.threads[&id];
        assert_eq!(entry.antigravity.as_deref(), Some("agy-1"));
        assert_eq!(state.forks.messages("agy-1").unwrap().messages.len(), 7);
        let _ = std::fs::remove_dir_all(state.forks.dir());
    }

    #[test]
    fn a_thread_that_leaves_antigravity_keeps_what_it_showed() {
        let mut state = daemon(Registry::default(), Vec::new());
        let _id = antigravity_turn(&mut state);
        end(&mut state, 7, "It's full.");
        with_antigravity(&mut state);
        assert_eq!(
            pick(&mut state, HarnessKind::Claude, "claude-opus-5-5"),
            HarnessKind::Claude
        );
        start(&mut state, 8, "Boil it");
        assert!(state.recap(0).unwrap().contains("It's full."));
        assert!(matches!(state.threads[0].plan(), AgentPlan::Spawn(_)));
        state.record_session(0, "s-1".into(), SessionChange::Spawned);
        let thread = &state.threads[0];
        assert_eq!(
            (thread.antigravity.as_ref(), &thread.sessions[..]),
            (None, &["s-1".into()][..])
        );
        // Nanocode's transcript has the rest.
        let kept = state.forks.messages("s-1").unwrap();
        assert_eq!((kept.messages.len(), kept.covers), (3, 0));
        assert!(kept.messages[2].content.contains("recap"));
        assert_eq!(thread.snapshot.messages.len(), 5);
        assert_eq!(state.forks.messages("agy-1"), None);
        assert_eq!(
            state.registry.threads[&thread.snapshot.id].antigravity,
            None
        );
        let _ = std::fs::remove_dir_all(state.forks.dir());
    }

    #[test]
    fn antigravity_threads_fork_and_go_back() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = antigravity_turn(&mut state);
        let finish = |state: &mut DaemonState, task, at: Option<&str>| {
            let finished = TaskUpdate::TurnFinished {
                bound: None,
                outcome: Ok("Done".into()),
                interrupted: false,
                checkpoint: at.map(|at| Point::Antigravity(at.into())),
            };
            state.handle_task_update(task, finished);
        };
        finish(&mut state, 7, Some("step-1"));
        for (task, at) in [(8, Some("step-3")), (9, None)] {
            start(&mut state, task, "More");
            finish(&mut state, task, at);
        }
        let ids: Vec<_> = state.threads[0]
            .snapshot
            .messages
            .iter()
            .map(|m| m.id.clone())
            .collect();
        let error = state.threads[0].rewind_point(5).err().unwrap();
        assert!(error.contains("said something"), "{error}");
        let forked = |session: &str| TaskUpdate::ForkFinished {
            source: None,
            fork: Ok(Forked::Antigravity(session.into())),
        };

        let task = |state: &mut DaemonState, kind| {
            state.threads[0].task = Some(RunningTask {
                kind,
                ..RunningTask::turn(10).0
            });
        };
        let kind = TaskKind::Fork {
            new_thread_id: "fork".into(),
            title: None,
            upto: Some(ids[3].clone()),
        };
        task(&mut state, kind);
        state.handle_task_update(10, forked("agy-2"));
        let fork = &state.threads[0];
        assert_eq!(fork.antigravity.as_deref(), Some("agy-2"));
        assert_eq!(fork.snapshot.messages.len(), 5, "two turns and the notice");
        assert_eq!(state.forks.messages("agy-2").unwrap().points.len(), 2);
        assert!(matches!(fork.rewind_point(1), Ok(Point::Antigravity(at)) if at == "step-1"));

        // Back in the source, which goes on in a fork of its own conversation.
        state.threads.swap(0, 1);
        assert_eq!(state.threads[0].snapshot.id, id);
        let kind = TaskKind::Rewind {
            upto: ids[1].clone(),
            prompt: None,
        };
        task(&mut state, kind);
        state.handle_task_update(10, forked("agy-3"));
        let thread = &state.threads[0];
        assert_eq!(thread.antigravity.as_deref(), Some("agy-3"));
        assert_eq!(thread.snapshot.messages.len(), 2);
        assert!(thread.rewind_point(1).is_ok());
        assert_eq!(state.forks.messages("agy-1"), None);
        assert_eq!(state.forks.messages("agy-3").unwrap().points.len(), 1);
        assert_eq!(
            state.registry.threads[&id].antigravity.as_deref(),
            Some("agy-3")
        );
        let _ = std::fs::remove_dir_all(state.forks.dir());
    }

    /// A thread in Antigravity whose first turn runs as task 7, in session "agy-1".
    fn antigravity_turn(state: &mut DaemonState) -> String {
        let id = create(state, None);
        let thread = &mut state.threads[0];
        let snap = &mut thread.snapshot;
        snap.harness = HarnessKind::Antigravity;
        snap.model = "gemini-4-neon".into();
        snap.title = "Kettle".into();
        thread.title = TitleKind::Generated;
        let user = ChatMessage::new("p1".into(), MessageRole::User, "Fill the kettle".into());
        thread.snapshot.messages.push(user);
        thread.begin_reply();
        let (task, _cancel, _) = RunningTask::turn(7);
        thread.task = Some(task);
        state.handle_task_update(7, TaskUpdate::Antigravity("agy-1".into()));
        id
    }

    /// The daemon as it starts again after `state`, with the same files.
    fn restarted(state: &DaemonState) -> DaemonState {
        let mut again = daemon(Registry::default(), Vec::new());
        again.registry = state.registry.clone();
        again.forks = state.forks.clone();
        again.add_sessions(Vec::new());
        again
    }

    #[test]
    fn antigravity_threads_come_back_after_a_restart() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = antigravity_turn(&mut state);

        // armadad dies during the turn: the prompt is there, with a reply that says so.
        let again = restarted(&state);
        let thread = &again.threads[0];
        assert_eq!(thread.snapshot.id, id);
        assert_eq!(thread.snapshot.title, "Kettle");
        assert_eq!(thread.snapshot.harness, HarnessKind::Antigravity);
        assert_eq!(thread.antigravity.as_deref(), Some("agy-1"));
        assert!(thread.snapshot.created_at.unwrap() + 60 > unix_now());
        let shown = again.forks.messages("agy-1").unwrap().messages;
        assert_eq!(shown[0].content, "Fill the kettle");
        assert!(!shown[1].streaming);
        assert!(matches!(&shown[1].parts[..], [MessagePart::Error { .. }]));

        let text = TurnEvent::Text("It's full.".into());
        state.handle_task_update(7, TaskUpdate::Event(text));
        let finished = TaskUpdate::TurnFinished {
            bound: None,
            outcome: Ok(String::new()),
            interrupted: false,
            checkpoint: Some(Point::Antigravity("step-1".into())),
        };
        state.handle_task_update(7, finished);
        let mut again = restarted(&state);
        let history = |state: &DaemonState| state.forks.messages("agy-1").unwrap().messages;
        assert_eq!(history(&again)[1].content, "It's full.");

        // A turn that starts before the history arrives doesn't replace it.
        prompt(&mut again, &id, "Now boil it");
        assert_eq!(history(&again).len(), 2);
        let kept = again.forks.messages("agy-1").unwrap();
        again.show_history(&id, Ok(kept.messages), kept.points);
        let said: Vec<_> = history(&again).into_iter().map(|m| m.content).collect();
        assert_eq!(said, ["Fill the kettle", "It's full.", "Now boil it", ""]);
        // Its turns can still be gone back to.
        let reply = &again.threads[0].snapshot.messages[1];
        assert!(reply.rewind_point);
        assert!(matches!(
            again.threads[0].rewind_point(1),
            Ok(Point::Antigravity(at)) if at == "step-1"
        ));

        // Its conversation turned out to be deleted.
        let (task, _cancel, _) = RunningTask::turn(8);
        again.threads[0].task = Some(task);
        again.handle_task_update(8, TaskUpdate::Antigravity("agy-2".into()));
        let messages = &again.threads[0].snapshot.messages;
        assert_eq!(messages[2].role, MessageRole::System);
        assert!(messages[2].content.contains("with a recap"));
        assert!(!messages[1].rewind_point, "the new one doesn't have it");
        assert!(again.threads[0].rewind_point(1).is_err());
        assert_eq!(again.forks.messages("agy-1"), None);
        assert_eq!(again.forks.messages("agy-2").unwrap().messages.len(), 5);

        again.handle_request(0, ClientRequest::CloseThread { thread_id: id });
        assert_eq!(again.forks.messages("agy-2"), None);
        assert!(
            restarted(&again).threads.is_empty(),
            "closed threads stay closed"
        );
        let _ = std::fs::remove_dir_all(again.forks.dir());
    }

    #[test]
    fn antigravity_models_are_kept_and_replaced_as_a_whole() {
        let home = std::env::temp_dir().join(format!("armadad-agy-{}", new_id()));
        std::fs::create_dir_all(&home).unwrap();
        let mut state = daemon(Registry::default(), Vec::new());
        let others = state.models.clone();
        state.antigravity = Some(Antigravity {
            acp: mock_agy::acp(&["config"]),
            setup: Setup {
                instructions: "".into(),
                threads: None,
            },
            cache: home.join("antigravity.json"),
            fetch: Fetch::default(),
        });
        let model = |id: &str| ModelEntry {
            harness: HarnessKind::Antigravity,
            id: id.into(),
            context_window: 0,
            ..others[0].clone()
        };
        let ids = |state: &DaemonState| -> Vec<String> {
            let extra = state.models[others.len()..].iter();
            extra.map(|m| m.id.clone()).collect()
        };
        state.record_antigravity_models(Ok(vec![model("a"), model("b")]));
        assert_eq!(ids(&state), ["a", "b"]);
        state.record_antigravity_models(Err("offline".into()));
        assert_eq!(ids(&state), ["a", "b"]);

        // A session told how much one takes, which the list doesn't.
        let told = ModelEntry {
            context_window: 1_048_576,
            ..model("b")
        };
        state.record_context_window("b", 1_048_576);
        state.record_context_window("gone", 1);
        assert_eq!(state.models[others.len()..], [model("a"), told.clone()]);
        state.record_antigravity_models(Ok(vec![model("b")]));
        assert_eq!(ids(&state), ["b"]);
        assert_eq!(state.models[..others.len()], others[..]);
        assert_eq!(agy::load_models(&home.join("antigravity.json")), [told]);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn prompts_queued_during_a_fork_start_on_the_source_when_it_ends() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        create(&mut state, None); // the source isn't first in the list
        let (cancel, _) = oneshot::channel();
        state.threads[1].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Fork {
                new_thread_id: new_id(),
                title: None,
                upto: None,
            },
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        prompt(&mut state, &id, "while forking");
        state.handle_task_update(
            7,
            TaskUpdate::ForkFinished {
                source: None,
                fork: Err("fork failed".into()),
            },
        );
        let source = &state.threads[state.thread_index(&id).unwrap()].snapshot;
        assert!(source.queued.is_empty());
        assert_eq!(source.messages[0].content, "while forking");
    }

    /// A turn result to go back to (without a real session behind it).
    fn point() -> Point {
        let result = nanocode::TurnResult::from_backend(None, String::new(), None, None);
        Point::Nanocode(Box::new(ForkRequest::at_turn(&result)))
    }

    /// A thread with two finished turns armadad ran: `[first, one, second, two]`, both
    /// answers points to go back to, in session `s1`.
    fn two_turns(state: &mut DaemonState) -> (String, Vec<String>) {
        let id = create(state, None);
        let thread = &mut state.threads[0];
        thread.sessions.push("s1".into());
        let mut ids = Vec::new();
        for (role, text) in [
            (MessageRole::User, "first"),
            (MessageRole::Assistant, "one"),
            (MessageRole::User, "second"),
            (MessageRole::Assistant, "two"),
        ] {
            let mut msg = ChatMessage::new(new_id(), role, text.into());
            if role == MessageRole::Assistant {
                msg.rewind_point = true;
                thread.turns.insert(msg.id.clone(), point());
            }
            ids.push(msg.id.clone());
            thread.snapshot.messages.push(msg);
        }
        (id, ids)
    }

    #[test]
    fn a_finished_turn_is_a_point_to_go_back_to_until_the_harness_switches() {
        let mut state = daemon(Registry::default(), Vec::new());
        create(&mut state, None);
        let (cancel, _) = oneshot::channel();
        state.threads[0].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Turn,
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        let mut answer = ChatMessage::new("answer".into(), MessageRole::Assistant, String::new());
        answer.streaming = true;
        state.threads[0].snapshot.messages.push(answer);
        state.handle_task_update(
            7,
            TaskUpdate::TurnFinished {
                bound: None,
                outcome: Ok("done".into()),
                interrupted: false,
                checkpoint: Some(point()),
            },
        );
        let thread = &state.threads[0];
        assert!(thread.snapshot.messages[0].rewind_point);
        assert!(thread.turns.contains_key("answer"));

        state.record_session(0, "s2".into(), agents::SessionChange::Switched);
        let thread = &state.threads[0];
        assert!(
            thread.turns.is_empty(),
            "the new harness can't fork the old conversation"
        );
        assert!(!thread.snapshot.messages.iter().any(|m| m.rewind_point));
    }

    #[test]
    fn going_back_needs_an_idle_thread_and_a_turn_armadad_ran() {
        let mut state = daemon(Registry::default(), Vec::new());
        let (_, ids) = two_turns(&mut state);
        let thread = &state.threads[0];
        assert_eq!(
            thread.turn_end(&ids[2]),
            Ok(3),
            "a prompt's turn ends with its reply"
        );
        assert_eq!(thread.turn_end(&ids[1]), Ok(1));
        assert!(thread.turn_end("nope").is_err());

        // The latest turn: nothing to drop, nothing to do.
        assert_eq!(state.rollback(0, &ids[3]), Ok(()));
        assert!(state.threads[0].task.is_none());
        assert_eq!(state.threads[0].snapshot.messages.len(), 4);

        // A turn from before a restart (no result kept) can't be gone back to.
        state.threads[0].turns.remove(&ids[1]);
        assert_eq!(state.rollback(0, &ids[0]), Err(UNAVAILABLE_POINT.into()));
        assert_eq!(
            state.edit_prompt(0, &ids[2], "x".into()),
            Err(UNAVAILABLE_POINT.into())
        );
        assert!(
            state.edit_prompt(0, &ids[1], "x".into()).is_err(),
            "answers aren't edited"
        );

        let (cancel, _) = oneshot::channel();
        state.threads[0].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Turn,
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        assert!(state.rollback(0, &ids[0]).is_err(), "not while a turn runs");
        assert!(state.edit_prompt(0, &ids[0], "x".into()).is_err());
    }

    #[test]
    fn editing_the_first_prompt_starts_over_in_a_fresh_session() {
        let mut state = daemon(Registry::default(), Vec::new());
        let (id, ids) = two_turns(&mut state);
        state.threads[0].sessions = vec![id.clone()];
        assert_eq!(state.edit_prompt(0, &ids[0], "again".into()), Ok(()));
        let thread = &state.threads[0];
        assert_eq!(
            thread.dropped,
            std::slice::from_ref(&id),
            "the old session stays out of the thread"
        );
        assert!(thread.sessions.is_empty() && thread.turns.is_empty());
        assert_eq!(thread.snapshot.messages[0].content, "again");
        assert!(
            !thread
                .snapshot
                .messages
                .iter()
                .any(|m| m.content == "second")
        );
        // The new session can't take the thread's id: the dropped one has it.
        assert!(matches!(thread.plan(), AgentPlan::Spawn(session) if session != id));
        assert_eq!(thread.registry_entry().dropped, [id]);
    }

    #[test]
    fn a_fork_from_an_earlier_turn_copies_up_to_it_and_keeps_its_points() {
        let mut state = daemon(Registry::default(), Vec::new());
        let (source, ids) = two_turns(&mut state);
        // Without a session there's nothing to fork in Nanocode: the copy is all there is.
        state.threads[0].sessions.clear();
        let fork = new_id();
        state.handle_request(
            0,
            ClientRequest::ForkThread {
                source_thread_id: source,
                new_thread_id: fork.clone(),
                title: None,
                at_message: Some(ids[0].clone()),
            },
        );
        let forked = &state.threads[0];
        assert_eq!(forked.snapshot.id, fork);
        let shown: Vec<_> = forked
            .snapshot
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(shown[..2], ["first", "one"], "{shown:?}");
        assert_eq!(forked.snapshot.messages.len(), 3, "then the fork notice");
        let answer = &forked.snapshot.messages[1];
        assert!(answer.rewind_point && forked.turns.contains_key(&answer.id));
        assert_eq!(
            state.threads[1].snapshot.messages.len(),
            4,
            "the source keeps everything"
        );
    }

    #[test]
    fn a_rewind_that_fails_leaves_the_thread_as_it_was() {
        let mut state = daemon(Registry::default(), Vec::new());
        let (_, ids) = two_turns(&mut state);
        let (cancel, _) = oneshot::channel();
        state.threads[0].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Rewind {
                upto: ids[1].clone(),
                prompt: Some("edited".into()),
            },
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        state.handle_task_update(
            7,
            TaskUpdate::ForkFinished {
                source: None,
                fork: Err("fork failed".into()),
            },
        );
        let thread = &state.threads[0];
        assert!(thread.task.is_none());
        assert_eq!(thread.snapshot.messages.len(), 4);
        assert_eq!(thread.sessions, ["s1"]);
        assert!(thread.dropped.is_empty());
    }

    #[test]
    fn a_fork_without_a_turn_comes_back_after_a_restart() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, Some("claude-opus-5-6"));
        let thread = &mut state.threads[0];
        thread.sessions = vec!["old".into(), "fork".into()];
        thread.snapshot.nanocode_session_id = Some("fork".into());
        let mut reply = ChatMessage::new("a".into(), MessageRole::Assistant, "Done".into());
        reply.rewind_point = true;
        thread.snapshot.messages = vec![reply];
        state.save_thread(0);
        state.keep_messages(0, 0);
        let registry = state.registry.clone();

        // Nanocode lists neither session: without a checkpoint there's nothing to continue.
        let mut again = daemon(registry.clone(), Vec::new());
        assert!(again.threads.is_empty());
        let forks = state.forks.clone();
        std::fs::write(forks.dir().join("fork.checkpoint.json"), "{}").unwrap();
        again.forks = forks.clone();
        again.add_sessions(Vec::new());
        assert_eq!(again.threads[0].snapshot.id, id);
        assert_eq!(again.threads[0].plan(), AgentPlan::Reopen("fork".into()));
        let before = forks.messages("fork").unwrap().messages;
        assert_eq!(before[0].content, "Done");
        assert!(!before[0].rewind_point, "its turn isn't known any more");

        // Once it has a turn, Nanocode's listing is what tells.
        forks.started("fork");
        assert_eq!(forks.unstarted_since("fork"), None);
        again.handle_request(0, ClientRequest::CloseThread { thread_id: id });
        assert_eq!(forks.messages("fork"), None);
        let _ = std::fs::remove_dir_all(forks.dir());
    }

    #[test]
    fn forks_know_their_parent_and_move_up_when_it_goes() {
        let mut state = daemon(Registry::default(), Vec::new());
        let first = create(&mut state, Some("claude-opus-5-6"));
        let mut fork = |of: &str| {
            let id = new_id();
            state.handle_request(
                0,
                ClientRequest::ForkThread {
                    source_thread_id: of.to_owned(),
                    new_thread_id: id.clone(),
                    title: None,
                    at_message: None,
                },
            );
            id
        };
        let second = fork(&first);
        let third = fork(&second);
        let parent = |state: &DaemonState, id: &str| {
            let idx = state.thread_index(id).unwrap();
            state.threads[idx].registry_entry().parent
        };
        assert_eq!(parent(&state, &first), None);
        assert_eq!(parent(&state, &second), Some(first.clone()));
        assert_eq!(parent(&state, &third), Some(second.clone()));
        state.handle_request(0, ClientRequest::CloseThread { thread_id: second });
        assert_eq!(parent(&state, &third), Some(first.clone()));
        state.handle_request(0, ClientRequest::CloseThread { thread_id: first });
        assert_eq!(parent(&state, &third), None);
    }

    /// A thread whose task 7 compacts it, in session "s", having shown a prompt and a reply.
    fn compacting(state: &mut DaemonState) -> oneshot::Receiver<()> {
        create(state, Some("claude-opus-5-6"));
        let (cancel, stopped) = oneshot::channel();
        let thread = &mut state.threads[0];
        thread.sessions = vec!["s".into()];
        thread.snapshot.nanocode_session_id = Some("s".into());
        thread.snapshot.context_tokens = Some(90_000);
        thread.snapshot.status = ThreadStatus::Busy;
        let message = |role, text: &str| ChatMessage::new(new_id(), role, text.into());
        thread.snapshot.messages = vec![
            message(MessageRole::User, "Check it"),
            message(MessageRole::Assistant, "Done"),
            ChatMessage {
                streaming: true,
                ..message(MessageRole::System, COMPACTING)
            },
        ];
        thread.task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Compact,
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        stopped
    }

    #[test]
    fn a_completed_edit_counts_even_when_a_notice_split_the_reply() {
        let mut state = daemon(Registry::default(), Vec::new());
        let _steers = running(&mut state, "Editing");
        let thread = &mut state.threads[0];
        thread.task.as_mut().unwrap().counter = Some(git::Counter::start(thread.workspace()));
        let args = serde_json::json!({"file_path": "README.md"});
        let tool = parts::tool_part("edit".into(), "Edit".into(), &args);
        let paths = parts::edit_paths(&tool, &args);
        state.handle_task_update(7, TaskUpdate::Event(TurnEvent::ToolCall(tool, paths)));
        state.handle_task_update(
            7,
            TaskUpdate::Event(TurnEvent::Background(vec!["News".into()])),
        );
        assert!(state.threads[0].edits().unwrap().completed.is_empty());
        let result = TurnEvent::ToolResult {
            call_id: "edit".into(),
            state: ToolState::Completed,
            duration_ms: None,
            output: None,
        };
        state.handle_task_update(7, TaskUpdate::Event(result));
        assert_eq!(
            state.threads[0].edits().unwrap().completed,
            ["README.md".into()].into()
        );
    }

    #[test]
    fn what_turns_changed_is_shown_and_survives_a_restart() {
        let mut state = daemon(Registry::default(), Vec::new());
        let events = clients::test_client(&mut state.clients, 1);
        let id = create(&mut state, None);
        let said = |role| ChatMessage::new(new_id(), role, "text".into());
        let history = || {
            use MessageRole::{Assistant, System, User};
            // The second turn was steered, and the third woken by a notice.
            [
                User, Assistant, User, Assistant, User, Assistant, System, Assistant,
            ]
            .map(said)
        };
        state.threads[0].sessions = vec![id.clone()];
        state.threads[0].snapshot.messages = history().into();
        while events.try_recv().is_ok() {}
        use armada_proto::LineChanges;
        let changes = |added, shared| TurnChanges {
            lines: LineChanges { added, removed: 1 },
            shared,
            paths: [format!("file-{added}")].into(),
        };
        for (at, changes) in [(1, changes(5, false)), (7, changes(2, true))] {
            state.handle(Inbox::Counted {
                thread_id: id.clone(),
                message_id: state.threads[0].snapshot.messages[at].id.clone(),
                changes,
            });
        }
        let event = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
        assert!(
            matches!(event, ServerEvent::TurnCounted { changes: c, .. } if c == changes(5, false))
        );
        let total = LineChanges {
            added: 5,
            removed: 1,
        };
        assert_eq!(state.threads[0].snapshot.attributed_lines(), total);

        let claude = model_selection(HarnessKind::Claude, "claude-opus-5-5").unwrap();
        let listed = vec![stored(&id, claude, 1_000_000)];
        let mut restarted = daemon(state.registry.clone(), listed);
        // Saving before the history is here loses nothing.
        restarted.save_thread(0);
        restarted.show_history(&id, Ok(history().into()), BTreeMap::new());
        let messages = &restarted.threads[0].snapshot.messages;
        assert_eq!(restarted.threads[0].snapshot.attributed_lines(), total);
        let shown: Vec<_> = messages.iter().map(|m| m.changes.clone()).collect();
        assert_eq!(shown[1], Some(changes(5, false)));
        assert_eq!(shown[7], Some(changes(2, true)));
        assert_eq!(shown.iter().flatten().count(), 2);
        assert_eq!(restarted.threads[0].registry_entry().changes.len(), 2);
    }

    #[test]
    fn a_branch_stays_put_under_a_running_turn() {
        let mut state = daemon(Registry::default(), Vec::new());
        let events = clients::test_client(&mut state.clients, 1);
        create(&mut state, None);
        let (task, ..) = state.turn_task(7, 0);
        state.threads[0].task = Some(task);
        while events.try_recv().is_ok() {}
        let inside = format!("{WORKSPACE}/crates");
        for workspace in [WORKSPACE, &inside] {
            state.handle_request(
                1,
                ClientRequest::SwitchBranch {
                    workspace: workspace.into(),
                    branch: "other".into(),
                    create: false,
                },
            );
            let refused = events.try_recv().unwrap();
            assert!(refused.contains("is working in this folder"), "{refused}");
            state.handle_request(
                1,
                ClientRequest::PullBranch {
                    workspace: workspace.into(),
                },
            );
            let refused = events.try_recv().unwrap();
            assert!(refused.contains("is working in this folder"), "{refused}");
        }
    }

    #[test]
    fn turns_side_by_side_in_a_workspace_know_it() {
        let mut state = daemon(Registry::default(), Vec::new());
        for _ in 0..3 {
            create(&mut state, None);
        }
        state.threads[2].snapshot.workspace = "/elsewhere".into();
        for (idx, shared) in [(0, false), (2, false), (1, true)] {
            let (task, ..) = state.turn_task(idx as u64, idx);
            assert_eq!(task.shared, shared, "{idx}");
            state.threads[idx].task = Some(task);
        }
        let shared = |idx: usize| state.threads[idx].task.as_ref().unwrap().shared;
        assert_eq!([0, 1, 2].map(shared), [true, true, false]);
    }

    #[test]
    fn a_reply_tells_how_fast_the_model_was() {
        let mut state = daemon(Registry::default(), Vec::new());
        create(&mut state, Some("claude-opus-5-5"));
        let events = clients::test_client(&mut state.clients, 1);
        let ago = |secs| {
            Instant::now()
                .checked_sub(Duration::from_secs(secs))
                .unwrap()
        };
        state.threads[0].task = Some(RunningTask {
            started: ago(2),
            ..RunningTask::turn(7).0
        });
        state.threads[0].begin_reply();
        let send = |state: &mut DaemonState, event| {
            state.handle_task_update(7, TaskUpdate::Event(event));
        };
        let call = |output, time: Option<(u64, u64)>| TurnEvent::Call {
            call: armada_proto::CallUse {
                output,
                ..Default::default()
            },
            time: time.map(|(first_ms, took_ms)| CallTime {
                took_ms,
                first_ms: Some(first_ms),
            }),
            response: None,
        };
        send(&mut state, TurnEvent::Text("Looking".into()));
        // Only the first thing shown is timed.
        state.threads[0].task.as_mut().unwrap().started = ago(60);
        send(&mut state, TurnEvent::Text(" into it".into()));
        send(&mut state, call(100, Some((600, 1_000))));
        send(&mut state, call(500, Some((900, 3_000))));
        // Replayed from the session: it says nothing of the model.
        send(&mut state, call(9_000, None));
        let speed = state.threads[0].snapshot.messages[0].speed.expect("timed");
        let first = speed.first_ms.expect("showed something");
        assert!((2_000..10_000).contains(&first), "{first}");
        assert_eq!((speed.calls, speed.output, speed.model_ms), (2, 600, 4_000));
        assert_eq!(speed.tokens_per_second(), Some(150.0));
        // Clients follow along: the first thing shown, then each call.
        let told: Vec<_> = events
            .try_iter()
            .filter_map(|line| match serde_json::from_str(&line).unwrap() {
                ServerEvent::TurnTimed { speed, .. } => Some(speed),
                _ => None,
            })
            .collect();
        assert_eq!(told.iter().map(|s| s.calls).collect::<Vec<_>>(), [0, 1, 2]);
        // The turn's first wait stands in until a call finishes, then it's theirs on average.
        let waits: Vec<_> = told.iter().map(|s| s.first_token_ms()).collect();
        assert_eq!(waits, [Some(first), Some(600), Some(750)]);
        assert_eq!(told[2], speed);

        // A steer splits the reply: what follows counts its own calls.
        state.threads[0].split_reply([ChatMessage::new(
            new_id(),
            MessageRole::User,
            "And this".into(),
        )]);
        send(&mut state, TurnEvent::Text("Sure".into()));
        send(&mut state, call(50, Some((400, 500))));
        let messages = &state.threads[0].snapshot.messages;
        assert_eq!(messages[0].speed, Some(speed));
        let rest = messages[2].speed.expect("timed");
        assert_eq!((rest.first_ms, rest.calls, rest.output), (None, 1, 50));
        assert_eq!(rest.first_token_ms(), Some(400));
    }

    #[test]
    fn a_threads_calls_add_up_across_restarts_and_compactions() {
        let mut state = daemon(Registry::default(), Vec::new());
        let events = clients::test_client(&mut state.clients, 1);
        let _stopped = compacting(&mut state);
        let id = state.threads[0].snapshot.id.clone();
        let call = armada_proto::CallUse {
            input: 90_000,
            cached: 80_000,
            written: 9_000,
            output: 1_000,
        };
        for _ in 0..2 {
            let response = None;
            let event = TurnEvent::Call {
                call,
                time: None,
                response,
            };
            state.handle_task_update(7, TaskUpdate::Event(event));
        }
        assert_eq!(state.threads[0].snapshot.context_tokens, Some(91_000));
        let (bound, outcome) = (None, Ok(None));
        state.handle_task_update(7, TaskUpdate::CompactFinished { bound, outcome });

        let ask = |state: &mut DaemonState, events: &std::sync::mpsc::Receiver<_>| {
            while events.try_recv().is_ok() {}
            let thread_id = id.clone();
            state.handle_request(1, ClientRequest::InspectContext { thread_id });
            let line: std::sync::Arc<str> = events.try_recv().unwrap();
            match serde_json::from_str(&line).unwrap() {
                ServerEvent::ContextInspected { thread_id, report } if thread_id == id => report,
                other => panic!("{other:?}"),
            }
        };
        let report = ask(&mut state, &events);
        assert_eq!((report.total_calls, report.total.cached), (2, 160_000));
        assert_eq!(report.calls, [call, call]);

        // The totals are saved with the thread; the calls themselves aren't.
        let claude = model_selection(HarnessKind::Claude, "claude-opus-5-5").unwrap();
        let mut restarted = daemon(state.registry.clone(), vec![stored("s", claude, 1_000_000)]);
        let events = clients::test_client(&mut restarted.clients, 1);
        let report = ask(&mut restarted, &events);
        assert_eq!((report.total_calls, report.total.cached), (2, 160_000));
        assert!(report.calls.is_empty() && report.parts.is_empty());
    }

    #[test]
    fn a_compacted_thread_keeps_what_it_showed() {
        let mut state = daemon(Registry::default(), Vec::new());
        let _stopped = compacting(&mut state);
        state.handle_task_update(7, TaskUpdate::Covered(2));
        let outcome = Ok(Some((70_000, 5_000)));
        let bound = None;
        state.handle_task_update(7, TaskUpdate::CompactFinished { bound, outcome });
        let thread = &state.threads[0];
        assert!(thread.task.is_none() && thread.covered.is_none());
        // Saved, so a restart shows it too.
        let saved = &state.registry.threads[&thread.snapshot.id];
        assert_eq!(saved.context_tokens, Some(25_000));
        assert_eq!(thread.snapshot.status, ThreadStatus::Idle);
        assert_eq!(thread.snapshot.context_tokens, Some(25_000));
        let last = thread.snapshot.messages.last().unwrap();
        assert_eq!((last.content.as_str(), last.streaming), (COMPACTED, false));
        // Its session's transcript starts with two items they cover.
        let kept = state.forks.messages("s").unwrap();
        assert_eq!(kept.covers, 2);
        assert_eq!(kept.messages, thread.snapshot.messages);
        // What forks kept before there were compactions is a plain list.
        let list = serde_json::to_vec(&kept.messages).unwrap();
        std::fs::write(state.forks.dir().join("old.json"), list).unwrap();
        let old = state.forks.messages("old").unwrap();
        assert_eq!((old.covers, old.messages), (0, kept.messages));
        let _ = std::fs::remove_dir_all(state.forks.dir());
    }

    #[test]
    fn a_compaction_can_be_stopped_and_can_fail() {
        for (outcome, says) in [
            (None, "Stopped compacting: the conversation is as it was"),
            (Some("no"), "Could not compact the conversation: no"),
        ] {
            let mut state = daemon(Registry::default(), Vec::new());
            let mut stopped = compacting(&mut state);
            let thread_id = state.threads[0].snapshot.id.clone();
            state.handle_request(0, ClientRequest::InterruptTurn { thread_id });
            assert!(stopped.try_recv().is_ok());
            let outcome = Err(outcome.map(str::to_owned));
            let bound = None;
            state.handle_task_update(7, TaskUpdate::CompactFinished { bound, outcome });
            let snap = &state.threads[0].snapshot;
            assert_eq!(snap.messages.last().unwrap().content, says);
            assert_eq!(snap.context_tokens, Some(90_000));
            assert_eq!(snap.status, ThreadStatus::Idle);
            assert_eq!(state.forks.messages("s"), None);
        }
    }

    #[test]
    fn only_an_idle_thread_with_a_session_compacts() {
        let mut state = daemon(Registry::default(), Vec::new());
        let _stopped = compacting(&mut state);
        assert!(state.compact_thread(0, None).unwrap_err().contains("Wait"));
        state.threads[0].task = None;
        state.threads[0].sessions.clear();
        let nothing = state.compact_thread(0, None).unwrap_err();
        assert!(nothing.contains("nothing to compact"), "{nothing}");
        state.threads[0].sessions.push("s".into());
        state.threads[0].snapshot.messages.clear();
        state.threads[0].history_pending = true;
        let loading = state.compact_thread(0, None).unwrap_err();
        assert!(loading.contains("loading"), "{loading}");
    }

    /// A thread whose task 7 runs a turn, having shown a prompt and the start of its reply.
    fn running(state: &mut DaemonState, reply: &str) -> UnboundedReceiver<SteerCommand> {
        create(state, None);
        let (task, _cancel, steers) = RunningTask::turn(7);
        let thread = &mut state.threads[0];
        thread.task = Some(task);
        let prompt = ChatMessage::new("prompt".into(), MessageRole::User, "Check it".into());
        thread.snapshot.messages = vec![prompt];
        thread.begin_reply();
        if !reply.is_empty() {
            thread.snapshot.messages[1].push_text(reply);
        }
        steers
    }

    fn shape(state: &DaemonState) -> Vec<(MessageRole, &str, bool)> {
        let messages = &state.threads[0].snapshot.messages;
        messages
            .iter()
            .map(|m| (m.role, m.content.as_str(), m.streaming))
            .collect()
    }

    /// The running turn asks for approval of call `id`.
    fn ask(state: &mut DaemonState, id: &str) {
        let args = serde_json::json!({"CommandLine": "ls"});
        let mut call = parts::tool_part(id.into(), "run_command".into(), &args);
        call.state = ToolState::Waiting;
        call.approval = Some("ls".into());
        state.handle_task_update(7, TaskUpdate::Event(TurnEvent::Asked(call, vec![])));
    }

    #[test]
    fn the_first_answer_to_a_request_counts() {
        let mut state = daemon(Registry::default(), Vec::new());
        let mut turn = running(&mut state, "");
        ask(&mut state, "a");
        ask(&mut state, "b");
        assert!(state.threads[0].snapshot.awaits_approval());
        let respond = |state: &mut DaemonState, call_id: &str, allow| {
            let request = ClientRequest::RespondPermission {
                thread_id: state.threads[0].snapshot.id.clone(),
                call_id: call_id.to_owned(),
                allow,
            };
            state.handle_request(0, request);
        };
        respond(&mut state, "a", true);
        respond(&mut state, "a", false);
        respond(&mut state, "b", false);
        respond(&mut state, "c", true);
        let mut sent = Vec::new();
        while let Ok(SteerCommand::Permit { call_id, allow }) = turn.try_recv() {
            sent.push((call_id, allow));
        }
        assert_eq!(sent, [("a".to_owned(), true), ("b".to_owned(), false)]);
        let snap = &state.threads[0].snapshot;
        let states: Vec<_> = snap.messages[1]
            .parts
            .iter()
            .map(|part| match part {
                MessagePart::Tool(tool) => (tool.state, tool.approval.is_some()),
                _ => panic!("not a tool"),
            })
            .collect();
        assert_eq!(
            states,
            [(ToolState::Running, false), (ToolState::Declined, false)]
        );
        assert!(!snap.awaits_approval());
    }

    #[test]
    fn an_open_request_goes_along_when_a_steer_splits_the_reply() {
        let mut state = daemon(Registry::default(), Vec::new());
        let _turn = running(&mut state, "Started a subagent");
        ask(&mut state, "a");
        state.threads[0].split_reply([ChatMessage::new(
            "steer".into(),
            MessageRole::User,
            "Hurry".into(),
        )]);
        let snap = &state.threads[0].snapshot;
        assert_eq!(
            shape(&state),
            [
                (MessageRole::User, "Check it", false),
                (MessageRole::Assistant, "Started a subagent", false),
                (MessageRole::User, "Hurry", false),
                (MessageRole::Assistant, "", true),
            ]
        );
        assert_eq!(snap.messages[1].waiting().count(), 0);
        assert!(snap.awaits_approval());
    }

    #[test]
    fn finished_subagents_show_where_the_agent_was_told() {
        let mut state = daemon(Registry::default(), Vec::new());
        let _steers = running(&mut state, "Spawned");
        let told = |state: &mut DaemonState, text: &str| {
            let event = TurnEvent::Background(vec![text.to_owned()]);
            state.handle_task_update(7, TaskUpdate::Event(event));
        };
        told(&mut state, "Subagent 1 finished");
        // Told again before it said anything: no empty reply in between.
        told(&mut state, "Subagent 2 finished");
        assert_eq!(
            shape(&state),
            [
                (MessageRole::User, "Check it", false),
                (MessageRole::Assistant, "Spawned", false),
                (MessageRole::System, "Subagent 1 finished", false),
                (MessageRole::System, "Subagent 2 finished", false),
                (MessageRole::Assistant, "", true),
            ]
        );
    }

    #[test]
    fn a_prompt_that_met_a_turn_nanocode_started_steers_it() {
        let mut state = daemon(Registry::default(), Vec::new());
        let mut steers = running(&mut state, "");
        state.handle_task_update(7, TaskUpdate::Yielded);
        let event = TurnEvent::Background(vec!["Subagent 1 finished".to_owned()]);
        state.handle_task_update(7, TaskUpdate::Event(event));
        let queued = state.threads[0].snapshot.queued.clone();
        assert_eq!(
            (queued[0].text.as_str(), queued[0].steering),
            ("Check it", true)
        );
        let Ok(SteerCommand::Send { id, .. }) = steers.try_recv() else {
            panic!("the prompt steers the turn");
        };
        assert_eq!(id, queued[0].id);
        assert_eq!(
            shape(&state),
            [
                (MessageRole::System, "Subagent 1 finished", false),
                (MessageRole::Assistant, "", true),
            ]
        );
        state.handle_task_update(7, TaskUpdate::Event(TurnEvent::Steered(id)));
        assert_eq!(
            shape(&state),
            [
                (MessageRole::System, "Subagent 1 finished", false),
                (MessageRole::User, "Check it", false),
                (MessageRole::Assistant, "", true),
            ]
        );
        assert!(state.threads[0].snapshot.queued.is_empty());
    }

    #[test]
    fn steers_go_into_the_running_turn_and_show_where_the_agent_read_them() {
        let mut state = daemon(Registry::default(), Vec::new());
        let thread_id = create(&mut state, None);
        let (cancel, _stopped) = oneshot::channel();
        let (tx, mut turn) = unbounded_channel();
        state.threads[0].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Turn,
            cancel: Some(cancel),
            steering: Steering {
                tx: Some(tx),
                ..Steering::default()
            },
            counter: None,
            shared: false,
            showed: false,
        });
        let mut answer = ChatMessage::new("answer".into(), MessageRole::Assistant, String::new());
        answer.streaming = true;
        answer.push_text("Looking");
        state.threads[0].snapshot.messages.push(answer);
        let send = |state: &mut DaemonState, text: &str, steer: bool| {
            state.handle_request(
                0,
                ClientRequest::SendPrompt {
                    thread_id: thread_id.clone(),
                    text: text.into(),
                    replaces: None,
                    attachments: Vec::new(),
                    steer,
                },
            );
            state.threads[0].snapshot.queued.last().unwrap().id.clone()
        };
        let queue = |state: &DaemonState| -> Vec<(String, bool)> {
            let queued = &state.threads[0].snapshot.queued;
            queued
                .iter()
                .map(|p| (p.text.clone(), p.steering))
                .collect()
        };
        let mut sent = || match turn.try_recv() {
            Ok(SteerCommand::Send { id, .. }) => format!("send {id}"),
            Ok(SteerCommand::Withdraw(id)) => format!("withdraw {id}"),
            Ok(SteerCommand::Permit { call_id, allow }) => format!("permit {call_id} {allow}"),
            Err(_) => "nothing".to_owned(),
        };

        // Enter steers; Tab queues, and a queued prompt can be sent into the turn later.
        let docs = send(&mut state, "Also check the docs", true);
        let later = send(&mut state, "Then the README", false);
        assert_eq!(sent(), format!("send {docs}"));
        assert_eq!(sent(), "nothing", "a queued prompt waits for the turn");
        state.handle_request(
            0,
            ClientRequest::SteerQueued {
                thread_id: thread_id.clone(),
                prompt_id: later.clone(),
            },
        );
        assert_eq!(sent(), format!("send {later}"));
        assert_eq!(
            queue(&state),
            [
                ("Also check the docs".into(), true),
                ("Then the README".into(), true)
            ]
        );

        // Read: it ends the reply so far, and the rest of the turn answers after it.
        state.handle_task_update(7, TaskUpdate::Event(TurnEvent::Steered(docs)));
        let shape: Vec<_> = state.threads[0]
            .snapshot
            .messages
            .iter()
            .map(|m| (m.role, m.content.as_str(), m.streaming))
            .collect();
        assert_eq!(
            shape[shape.len() - 3..],
            [
                (MessageRole::Assistant, "Looking", false),
                (MessageRole::User, "Also check the docs", false),
                (MessageRole::Assistant, "", true),
            ]
        );
        // Refused (the turn was ending): it runs after the turn.
        state.handle_task_update(7, TaskUpdate::SteerRefused(later));
        assert_eq!(queue(&state), [("Then the README".into(), false)]);

        // Taking a steer back asks the turn, which may say the agent has it already.
        let oops = send(&mut state, "Never mind", true);
        let kept = send(&mut state, "Keep this", true);
        let (_, _) = (sent(), sent());
        for id in [&oops, &kept] {
            state.handle_request(
                0,
                ClientRequest::RemoveQueued {
                    thread_id: thread_id.clone(),
                    prompt_id: id.clone(),
                },
            );
            assert_eq!(sent(), format!("withdraw {id}"));
        }
        assert_eq!(queue(&state).len(), 3, "until the turn answers");
        let withdrawn = |id: &str, withdrawn| TaskUpdate::SteerWithdrawn {
            id: id.into(),
            withdrawn,
        };
        state.handle_task_update(7, withdrawn(&oops, true));
        state.handle_task_update(7, withdrawn(&kept, false));
        assert_eq!(
            queue(&state),
            [
                ("Then the README".into(), false),
                ("Keep this".into(), true)
            ]
        );

        // A steer the turn ended without reading runs after it, as a queued prompt does.
        state.handle_task_update(
            7,
            TaskUpdate::TurnFinished {
                bound: None,
                outcome: Ok(String::new()),
                interrupted: false,
                checkpoint: None,
            },
        );
        let users: Vec<_> = state.threads[0]
            .snapshot
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            users[users.len() - 3..],
            ["Also check the docs", "Then the README", "Keep this"]
        );
        assert!(state.threads[0].snapshot.queued.is_empty());
    }

    #[test]
    fn threads_reach_other_threads_across_workspaces() {
        let mut state = daemon(Registry::default(), Vec::new());
        let _steers = running(&mut state, "Working");
        let asker = create(&mut state, None);
        let asker_at = state.thread_index(&asker).unwrap();
        let busy_at = 1 - asker_at;
        state.threads[asker_at].sessions.push("asker".into());
        state.threads[asker_at].snapshot.title = "Asker".into();
        state.threads[busy_at].snapshot.title = "Busy one".into();
        let busy = state.threads[busy_at].snapshot.id.clone();
        let asker_workspace = state.threads[asker_at].snapshot.workspace.clone();

        let list = state.thread_call("asker", threads::Call::List).unwrap();
        assert!(list.contains(&format!("- {busy} \"Busy one\"")), "{list}");
        assert!(
            !list.contains("Threads in other workspaces:"),
            "same-workspace list omits the cross-workspace section: {list}"
        );
        assert!(
            list.contains(&format!("This thread is {asker} \"Asker\"")),
            "{list}"
        );
        let read = |id: &str| threads::Call::Read {
            id: id.to_owned(),
            before: None,
        };
        let text = state.thread_call("asker", read(&busy)).unwrap();
        assert!(text.contains("#1 User:\nCheck it"), "{text}");
        assert!(
            text.contains("#2 Agent (still working):\nWorking"),
            "{text}"
        );
        let message = |id: &str| threads::Call::Message {
            id: id.to_owned(),
            text: "Done?".to_owned(),
        };
        assert!(state.thread_call("asker", message(&asker)).is_err());
        // Antigravity's agents call by their thread's id.
        assert_eq!(state.thread_call(&asker, threads::Call::List), Ok(list));
        assert!(state.thread_call("nobody", threads::Call::List).is_err());

        // A busy thread gets it as a steer from the asker, whose agent sees who sent it.
        state.thread_call("asker", message(&busy)).unwrap();
        let queued = &state.threads[busy_at].snapshot.queued[0];
        assert_eq!((queued.text.as_str(), queued.steering), ("Done?", true));
        assert_eq!(queued.from.as_ref().unwrap().id, asker);
        assert_eq!(
            queued.from.as_ref().unwrap().workspace.as_deref(),
            Some(asker_workspace.as_str())
        );
        assert_eq!(state.threads[busy_at].hops, 1);

        // Esc drops it, and says so.
        let interrupt = ClientRequest::InterruptTurn {
            thread_id: busy.clone(),
        };
        state.handle_request(0, interrupt);
        assert!(state.threads[busy_at].snapshot.queued.is_empty());

        // Threads pass on only so many messages without the user.
        state.threads[asker_at].hops = threads::MAX_HOPS;
        assert!(state.thread_call("asker", message(&busy)).is_err());
        prompt(&mut state, &asker, "Go on");
        state.thread_call("asker", message(&busy)).unwrap();

        // Moving the target to another workspace keeps list/read/message working and surfaces its workspace.
        state.threads[busy_at].snapshot.workspace = "/tmp/elsewhere".into();
        let cross_list = state.thread_call("asker", threads::Call::List).unwrap();
        assert!(
            cross_list.contains("Threads in other workspaces:"),
            "{cross_list}"
        );
        assert!(
            cross_list.contains(&format!(
                "- {busy} \"Busy one\" [workspace: elsewhere (/tmp/elsewhere)]"
            )),
            "{cross_list}"
        );
        let cross_read = state.thread_call("asker", read(&busy)).unwrap();
        assert!(
            cross_read.contains("Thread \"Busy one\" (workspace: elsewhere (/tmp/elsewhere))"),
            "{cross_read}"
        );
        state.thread_call("asker", message(&busy)).unwrap();
        let cross_queued = state.threads[busy_at].snapshot.queued.last().unwrap();
        assert_eq!(
            cross_queued.from.as_ref().unwrap().workspace.as_deref(),
            Some(asker_workspace.as_str())
        );

        let mut part = MessagePart::Tool(armada_proto::ToolPart {
            call_id: "c".into(),
            tool: threads::MESSAGE.into(),
            kind: armada_proto::ToolKind::Thread,
            title: "Messaged".into(),
            subject: busy.clone(),
            state: ToolState::Completed,
            duration_ms: None,
            output: None,
            approval: None,
            artifact_id: None,
        });
        state.name_thread(&asker_workspace, &mut part);
        let MessagePart::Tool(tool) = part else {
            panic!("expected tool part");
        };
        assert_eq!(tool.subject, "elsewhere / Busy one");
    }

    #[test]
    fn interrupting_stops_the_turn_keeps_its_answer_and_drops_the_queue() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        let (cancel, mut stopped) = oneshot::channel();
        state.threads[0].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Turn,
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        let mut answer = ChatMessage::new("answer".into(), MessageRole::Assistant, String::new());
        answer.streaming = true;
        answer.push_text("Half an ans");
        state.threads[0].snapshot.messages.push(answer);
        prompt(&mut state, &id, "next");

        let interrupt = || ClientRequest::InterruptTurn {
            thread_id: id.clone(),
        };
        state.handle_request(0, interrupt());
        assert_eq!(stopped.try_recv(), Ok(()), "the turn is told to stop");
        assert!(
            state.threads[0].snapshot.queued.is_empty(),
            "nothing starts in its place"
        );
        // A second press before the turn ends has nothing left to send.
        state.handle_request(0, interrupt());

        state.handle_task_update(
            7,
            TaskUpdate::TurnFinished {
                bound: None,
                outcome: Ok(String::new()),
                interrupted: true,
                checkpoint: None,
            },
        );
        let thread = &state.threads[0].snapshot;
        assert_eq!(thread.status, ThreadStatus::Idle, "a stop isn't an error");
        let answer = thread.messages.last().unwrap();
        assert!(answer.interrupted && !answer.streaming);
        assert_eq!(answer.content, "Half an ans");
        assert!(state.threads[0].task.is_none());
    }

    #[test]
    fn shutting_down_stops_running_turns_then_exits() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        let (cancel, mut stopped) = oneshot::channel();
        state.threads[0].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Turn,
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        let mut answer = ChatMessage::new("answer".into(), MessageRole::Assistant, String::new());
        answer.streaming = true;
        state.threads[0].snapshot.messages.push(answer);
        let sleep = armada_proto::ToolPart {
            call_id: "call-1".into(),
            tool: "Bash".into(),
            kind: armada_proto::ToolKind::Shell,
            title: "Shell".into(),
            subject: "sleep 30".into(),
            state: ToolState::Running,
            duration_ms: None,
            output: None,
            approval: None,
            artifact_id: None,
        };
        state.handle(Inbox::Task(
            7,
            TaskUpdate::Event(TurnEvent::ToolCall(sleep, vec![])),
        ));
        prompt(&mut state, &id, "next");

        // The timer that bounds the wait needs an executor.
        exec().block_on(async { state.handle(Inbox::Shutdown) });
        assert_eq!(stopped.try_recv(), Ok(()), "stopped even mid-tool");
        assert!(state.threads[0].snapshot.queued.is_empty());
        prompt(&mut state, &id, "too late");
        assert!(
            state.threads[0].snapshot.queued.is_empty(),
            "new requests are refused"
        );
        assert!(!state.exiting(), "the turn hasn't ended yet");

        let finished = TaskUpdate::TurnFinished {
            bound: None,
            outcome: Ok(String::new()),
            interrupted: true,
            checkpoint: None,
        };
        state.handle(Inbox::Task(7, finished));
        assert!(state.exiting());
    }

    #[test]
    fn prompts_queue_while_a_task_runs_and_start_in_order() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        let (cancel, _) = oneshot::channel();
        state.threads[0].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Turn,
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        prompt(&mut state, &id, "first");
        prompt(&mut state, &id, "second");
        prompt(&mut state, &id, "third");
        let queued = &state.threads[0].snapshot.queued;
        assert_eq!(
            queued.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
        assert!(state.threads[0].snapshot.messages.is_empty());

        let second = queued[1].id.clone();
        state.handle_request(
            0,
            ClientRequest::RemoveQueued {
                thread_id: id.clone(),
                prompt_id: second,
            },
        );
        assert_eq!(state.threads[0].snapshot.queued.len(), 2);

        // The task finishing starts the rest; without a runtime each fails at once.
        state.handle_task_update(
            7,
            TaskUpdate::TurnFinished {
                bound: None,
                outcome: Ok(String::new()),
                interrupted: false,
                checkpoint: None,
            },
        );
        let thread = &state.threads[0].snapshot;
        assert!(thread.queued.is_empty());
        let prompts: Vec<_> = thread
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(prompts, ["first", "third"]);
    }

    #[test]
    fn a_thread_keeps_every_session_it_moved_through() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        prompt(&mut state, &id, "hello");
        let thread = &mut state.threads[0];
        thread.snapshot.messages.clear();
        thread
            .snapshot
            .messages
            .push(ChatMessage::new(new_id(), MessageRole::User, "next".into()));
        thread.snapshot.messages.push(ChatMessage::new(
            new_id(),
            MessageRole::Assistant,
            String::new(),
        ));

        state.record_session(0, id.clone(), SessionChange::Spawned);
        state.record_session(0, id.clone(), SessionChange::Spawned);
        state.record_session(0, "s2".into(), SessionChange::Switched);
        state.record_session(0, "s2".into(), SessionChange::Reopened);
        state.record_session(
            0,
            "s3".into(),
            SessionChange::Restarted("Could not reopen".into()),
        );

        let thread = &state.threads[0];
        assert_eq!(thread.sessions, [id.as_str(), "s2", "s3"]);
        assert_eq!(thread.snapshot.nanocode_session_id.as_deref(), Some("s3"));
        let roles: Vec<_> = thread.snapshot.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            [
                MessageRole::System,
                MessageRole::System,
                MessageRole::User,
                MessageRole::Assistant
            ],
            "notices go before the turn that moved sessions"
        );
        let entry = &state.registry.threads[&id];
        assert_eq!(entry.sessions, thread.sessions);
        assert_eq!(entry.title.as_deref(), Some("hello"));

        // A restart groups the sessions back into the one thread, unless it was closed.
        let claude = |n| model_selection(HarnessKind::Claude, "claude-opus-5-5").map(|m| (n, m));
        let listed: Vec<_> = [(id.as_str(), 1), ("s2", 2), ("s3", 3)]
            .into_iter()
            .map(|(session, n)| stored(session, claude(n).unwrap().1, 1_000_000 * n))
            .collect();
        let restored = daemon(state.registry.clone(), listed.clone());
        assert_eq!(restored.threads.len(), 1);
        assert_eq!(restored.threads[0].snapshot.id, id);
        assert_eq!(restored.threads[0].snapshot.title, "hello");
        assert_eq!(restored.threads[0].plan(), AgentPlan::Reopen("s3".into()));

        state.handle_request(
            0,
            ClientRequest::CloseThread {
                thread_id: id.clone(),
            },
        );
        assert!(state.registry.threads[&id].closed);
        assert!(daemon(state.registry.clone(), listed).threads.is_empty());
    }

    #[test]
    fn a_thread_comes_back_with_the_model_and_effort_it_was_last_set_to() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, Some("claude-opus-5-5"));
        state.threads[0].sessions.push(id.clone());
        // Another model, then an effort the session didn't start with (it started on High).
        let codex = state
            .models
            .iter()
            .find(|m| m.harness == HarnessKind::Codex)
            .expect("a Codex model")
            .clone();
        state.handle_request(
            0,
            ClientRequest::SetModel {
                thread_id: id.clone(),
                harness: codex.harness,
                model: codex.id.clone(),
            },
        );
        state.handle_request(
            0,
            ClientRequest::SetEffort {
                thread_id: id.clone(),
                effort: EffortLevel::Low,
            },
        );
        let chosen = state.threads[0].snapshot.effort;
        assert_ne!(chosen, EffortLevel::High);
        let saved = state.registry.threads[&id].settings.clone().expect("saved");
        assert_eq!(
            (saved.harness, saved.model.as_str()),
            (codex.harness, codex.id.as_str())
        );
        assert_eq!(saved.effort, chosen);

        // The session's record still says Opus on High; the thread comes back as chosen.
        let opus = model_selection(HarnessKind::Claude, "claude-opus-5-5").unwrap();
        let restored = daemon(state.registry.clone(), vec![stored(&id, opus, 1_000_000)]);
        let thread = &restored.threads[0].snapshot;
        assert_eq!(
            (thread.harness, thread.model.as_str()),
            (codex.harness, codex.id.as_str())
        );
        assert_eq!(thread.effort, chosen);
    }

    #[test]
    fn a_session_being_started_is_not_listed_as_its_own_thread() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        let (cancel, _) = oneshot::channel();
        state.threads[0].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Turn,
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        // A restart's fresh session, listed before the task reports it as the thread's.
        let restarted = new_id();
        state.handle_task_update(7, TaskUpdate::Starting(restarted.clone()));
        let claude = model_selection(HarnessKind::Claude, "claude-opus-5-5").unwrap();
        state.add_sessions(vec![stored(&restarted, claude, 1_000_000)]);
        assert_eq!(state.threads.len(), 1);
        assert_eq!(state.threads[0].snapshot.id, id);
    }

    #[test]
    fn archiving_and_reading_a_thread_last_across_restarts() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        // Its first session takes the thread's id.
        state.threads[0].sessions = vec![id.clone()];
        state.threads[0].snapshot.seen_at = Some(1_000);
        state.handle_request(
            0,
            ClientRequest::MarkSeen {
                thread_id: id.clone(),
            },
        );
        let seen = state.threads[0].snapshot.seen_at.unwrap();
        assert!(seen >= unix_now() - 5, "viewing reads its replies");
        state.handle_request(
            0,
            ClientRequest::ArchiveThreads {
                thread_ids: vec![id.clone()],
                archived: true,
            },
        );
        let entry = &state.registry.threads[&id];
        assert!(entry.archived);
        assert_eq!(entry.seen_at, Some(seen));

        let claude = model_selection(HarnessKind::Claude, "claude-opus-5-5").unwrap();
        let listed = vec![stored(&id, claude, 1_000_000)];
        let restarted = daemon(state.registry.clone(), listed);
        let thread = &restarted.threads[0].snapshot;
        assert!(thread.archived, "an archived thread stays archived");
        assert_eq!(thread.seen_at, Some(seen));

        // A prompt brings it back.
        prompt(&mut state, &id, "one more thing");
        assert!(!state.threads[0].snapshot.archived);
        assert!(!state.registry.threads[&id].archived);
    }

    #[test]
    fn prompt_images_are_kept_shown_after_a_restart_and_deleted_with_their_thread() {
        const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        let mut state = daemon(Registry::default(), Vec::new());
        let events = clients::test_client(&mut state.clients, 1);
        let id = create(&mut state, None);
        state.threads[0].sessions = vec![id.clone()];
        let image = new_id();
        let send = |state: &mut DaemonState, text: &str, attachments| {
            state.handle_request(
                1,
                ClientRequest::SendPrompt {
                    thread_id: id.clone(),
                    text: text.into(),
                    replaces: None,
                    attachments,
                    steer: false,
                },
            );
        };
        send(&mut state, "first", Vec::new());
        // Images alone make a prompt.
        let upload = armada_proto::NewAttachment::Upload {
            id: image.clone(),
            name: "/Users/me/Desktop/shot.png".into(),
            data: b64::encode(PNG),
        };
        send(&mut state, "", vec![upload]);
        let prompts: Vec<_> = state.threads[0]
            .snapshot
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .cloned()
            .collect();
        assert_eq!(prompts.len(), 2);
        let sent = Attachment {
            id: image.clone(),
            name: "shot.png".into(),
            mime: "image/png".into(),
        };
        assert_eq!(prompts[1].attachments, std::slice::from_ref(&sent));
        assert_eq!(
            state.registry.threads[&id].attachments,
            BTreeMap::from([(1, vec![sent.clone()])])
        );

        // A non-image is refused, and nothing is sent.
        let pdf = armada_proto::NewAttachment::Upload {
            id: new_id(),
            name: "doc.pdf".into(),
            data: b64::encode(b"%PDF-1.7"),
        };
        send(&mut state, "read this", vec![pdf]);
        let user_messages = |state: &DaemonState| {
            state.threads[0]
                .snapshot
                .messages
                .iter()
                .filter(|m| m.role == MessageRole::User)
                .count()
        };
        assert_eq!(user_messages(&state), 2);

        // A client fetches it to show it.
        while events.try_recv().is_ok() {}
        state.handle_request(
            1,
            ClientRequest::FetchImage {
                thread_id: id.clone(),
                source: ImageSource::Attachment { id: image.clone() },
            },
        );
        let line = events.try_recv().unwrap();
        let ServerEvent::ImageLoaded { mime, data, .. } = serde_json::from_str(&line).unwrap()
        else {
            panic!("{line}");
        };
        assert_eq!(mime.as_deref(), Some("image/png"));
        assert_eq!(data.and_then(|d| b64::decode(&d)).as_deref(), Some(PNG));

        // After a restart, the history (text only, from Nanocode) gets its images back.
        let claude = model_selection(HarnessKind::Claude, "claude-opus-5-5").unwrap();
        let listed = vec![stored(&id, claude, 1_000_000)];
        let mut restarted = daemon(state.registry.clone(), listed);
        restarted.attachments = state.attachments.clone();
        let said = |role, text: &str| ChatMessage::new(new_id(), role, text.into());
        let history = vec![
            said(MessageRole::User, "first"),
            said(MessageRole::Assistant, "ok"),
            said(MessageRole::User, ""),
            said(MessageRole::Assistant, "a red square"),
        ];
        restarted.show_history(&id, Ok(history), BTreeMap::new());
        let messages = &restarted.threads[0].snapshot.messages;
        assert!(messages[0].attachments.is_empty());
        assert_eq!(messages[2].attachments, std::slice::from_ref(&sent));

        // Closing the thread deletes the image no other thread shows.
        let path = state.attachments.path(&sent);
        assert!(path.exists());
        state.handle_request(1, ClientRequest::CloseThread { thread_id: id });
        assert!(!path.exists());
    }

    #[test]
    fn replies_show_images_from_the_workspace_but_not_the_web() {
        let workspace = std::env::temp_dir().join(format!("armadad-shown-{}", new_id()));
        std::fs::create_dir_all(workspace.join("docs")).unwrap();
        std::fs::write(workspace.join("docs/plot.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        std::fs::write(workspace.join("notes.txt"), "text").unwrap();
        std::fs::write(workspace.join("d.svg"), "<svg/>").unwrap();
        let (mime, _) = read_shown_image(&workspace, "docs/plot.png").unwrap();
        assert_eq!(mime, "image/png");
        let absolute = format!("file://{}#x", workspace.join("docs/plot.png").display());
        assert!(read_shown_image(Path::new("/"), &absolute).is_ok());
        assert_eq!(
            read_shown_image(&workspace, "d.svg").unwrap().0,
            "image/svg+xml"
        );
        assert!(read_shown_image(&workspace, "notes.txt").is_err());
        assert!(read_shown_image(&workspace, "missing.png").is_err());
        let web = read_shown_image(&workspace, "https://example.com/a.png").unwrap_err();
        assert!(web.contains("web"), "{web}");
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn a_thread_closed_while_starting_stays_closed() {
        let mut state = daemon(Registry::default(), Vec::new());
        let id = create(&mut state, None);
        let (cancel, _) = oneshot::channel();
        state.threads[0].task = Some(RunningTask {
            id: 7,
            started: Instant::now(),
            kind: TaskKind::Turn,
            cancel: Some(cancel),
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });
        state.handle_request(
            0,
            ClientRequest::CloseThread {
                thread_id: id.clone(),
            },
        );
        // Its first session (named after the thread) was made, but never reported.
        assert!(state.registry.threads[&id].closed);
        let claude = model_selection(HarnessKind::Claude, "claude-opus-5-5").unwrap();
        let listed = vec![stored(&id, claude, 1_000_000)];
        state.add_sessions(listed.clone());
        assert!(state.threads.is_empty());
        assert!(daemon(state.registry.clone(), listed).threads.is_empty());
        // The task's last update ends the watch for its sessions.
        state.handle_task_update(
            7,
            TaskUpdate::TurnFinished {
                bound: None,
                outcome: Ok(String::new()),
                interrupted: false,
                checkpoint: None,
            },
        );
        assert!(state.closed_tasks.is_empty());
    }

    #[test]
    fn stored_sessions_become_threads_in_their_workspaces() {
        let claude = model_selection(HarnessKind::Claude, "claude-opus-5-5").unwrap();
        let codex = model_selection(HarnessKind::Codex, "gpt-6.2-astra").unwrap();
        let sessions = vec![
            stored("0190a8b0-0000-7000-8000-000000000002", codex, 3_000_000),
            stored("0190a8b0-0000-7000-8000-000000000001", claude, 2_000_000),
        ];
        let state = exec().block_on(async { daemon(Registry::default(), sessions) });
        let threads: Vec<_> = state.threads.iter().map(|t| &t.snapshot).collect();
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0].harness, HarnessKind::Codex);
        assert_eq!(threads[0].title, "Fix the flaky build");
        assert_eq!(threads[0].workspace, WORKSPACE);
        assert_eq!(threads[0].created_at, Some(2_999));
        assert_eq!(threads[1].effort, EffortLevel::High);
        assert!(state.workspaces.contains_key(Path::new(WORKSPACE)));
    }

    #[test]
    fn a_stored_history_fills_its_thread_before_newer_messages() {
        let id = "0190a8b0-0000-7000-8000-000000000003";
        let claude = model_selection(HarnessKind::Claude, "claude-opus-5-5").unwrap();
        let mut state = exec()
            .block_on(async { daemon(Registry::default(), vec![stored(id, claude, 2_000_000)]) });
        state.threads[0].snapshot.messages.push(ChatMessage::new(
            "newer".into(),
            MessageRole::User,
            "newer".into(),
        ));
        let history = parts::replay_transcript(
            vec![
                TranscriptItem::User("hello".into()),
                TranscriptItem::Assistant("hi".into()),
            ],
            HarnessKind::Claude,
            "claude-opus-5-5",
            id,
        );
        state.show_history(id, Ok(history), BTreeMap::new());
        let contents: Vec<_> = state.threads[0]
            .snapshot
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(contents, ["hello", "hi", "newer"]);
    }

    #[test]
    fn forking_an_unprompted_thread_copies_it_with_fresh_ids() {
        let mut state = daemon(Registry::default(), Vec::new());
        let source = create(&mut state, None);
        state.threads[0].snapshot.messages.push(ChatMessage::new(
            new_id(),
            MessageRole::User,
            "draft".into(),
        ));
        let fork = new_id();
        state.handle_request(
            0,
            ClientRequest::ForkThread {
                source_thread_id: source.clone(),
                new_thread_id: fork.clone(),
                title: None,
                at_message: None,
            },
        );
        let (forked, original) = (&state.threads[0].snapshot, &state.threads[1].snapshot);
        assert_eq!(forked.id, fork);
        assert_eq!(forked.title, "New thread (fork)");
        assert_ne!(forked.messages[0].id, original.messages[0].id);
        assert_eq!(forked.messages[0].content, "draft");
        assert_eq!(forked.messages.last().unwrap().role, MessageRole::System);
    }

    /// Opens a real gate store as the daemon does; an empty one lists nothing, and reading a
    /// session it lacks fails (so its thread shows a notice) rather than hanging.
    #[test]
    fn lists_sessions_from_a_gate_store() {
        let dir = std::env::temp_dir().join(format!("armadad-sessions-{}", new_id()));
        exec().block_on(async {
            let catalog = SessionCatalog::new(gates::home_gates(&dir).await.unwrap());
            assert!(catalog.list().await.unwrap().is_empty());
            for family in [
                nanocode::HarnessFamily::Claude,
                nanocode::HarnessFamily::Codex,
            ] {
                assert!(
                    catalog
                        .transcript("0190a8b0-0000-7000-8000-000000000009", &family)
                        .await
                        .is_err()
                );
            }
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn workspaces_resolve_to_directories() {
        let here = env!("CARGO_MANIFEST_DIR");
        assert_eq!(
            resolve_workspace(here).unwrap(),
            PathBuf::from(here).canonicalize().unwrap()
        );
        assert!(resolve_workspace(&format!("{here}/Cargo.toml")).is_err());
        assert!(resolve_workspace("/definitely/not/here").is_err());
    }

    #[test]
    fn discovers_git_info_for_repos_worktrees_and_detached_heads() {
        let root = std::env::temp_dir().join(format!("armada-git-info-{}", new_id()));
        let repo = root.join("repo");
        let nested = repo.join("crates/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/git-ui\n").unwrap();
        assert_eq!(
            discover_git_info(&nested),
            (None, Some("feat/git-ui".to_owned()))
        );

        // Detached HEAD has no branch.
        std::fs::write(
            repo.join(".git/HEAD"),
            "892728b1234567890abcdef1234567890abcdef1\n",
        )
        .unwrap();
        assert_eq!(discover_git_info(&repo), (None, None));

        // Linked git worktree where `.git` points to `.../.git/worktrees/<name>`.
        let wt_git = repo.join(".git/worktrees/feat-auth");
        let wt = root.join("wt");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/auth-fix\n").unwrap();
        std::fs::write(
            wt.join(".git"),
            "gitdir: ../repo/.git/worktrees/feat-auth\n",
        )
        .unwrap();
        assert_eq!(
            discover_git_info(&wt),
            (Some("feat-auth".to_owned()), Some("auth-fix".to_owned()))
        );

        // Linked git worktree named `main` omits the worktree name.
        let wt_main_git = repo.join(".git/worktrees/main");
        let wt_main = root.join("wt-main");
        std::fs::create_dir_all(&wt_main_git).unwrap();
        std::fs::create_dir_all(&wt_main).unwrap();
        std::fs::write(wt_main_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            wt_main.join(".git"),
            "gitdir: ../repo/.git/worktrees/main\n",
        )
        .unwrap();
        assert_eq!(discover_git_info(&wt_main), (None, Some("main".to_owned())));

        // Non-git directory returns (None, None).
        let plain = root.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(discover_git_info(&plain), (None, None));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ping_replies_with_matching_pong_to_sender_only() {
        let mut state = daemon(Registry::default(), Vec::new());
        let first = crate::clients::test_client(&mut state.clients, 1);
        let second = crate::clients::test_client(&mut state.clients, 2);

        state.handle_request(1, ClientRequest::Ping { seq: 42 });

        let line = first.try_recv().expect("sender should receive Pong");
        let event: ServerEvent = serde_json::from_str(&line).unwrap();
        assert_eq!(event, ServerEvent::Pong { seq: 42 });
        assert!(second.try_recv().is_err(), "Pong must not be broadcast");
    }

    #[test]
    fn failed_transcript_load_keeps_saved_fork_messages_and_clears_loading() {
        let dir = std::env::temp_dir().join(format!("armada-failed-history-{}", new_id()));
        let forks = ForkStore::new(dir.clone());
        let sid = "01a2a333-133b-7000-bad7-f36035d896b2";
        let kept_messages = vec![
            ChatMessage::new("u1".into(), MessageRole::User, "Before the fork".into()),
            ChatMessage::new("a1".into(), MessageRole::Assistant, "Kept answer".into()),
        ];
        forks
            .save_messages(
                sid,
                &Keep {
                    messages: &kept_messages,
                    covers: 0,
                    points: BTreeMap::new(),
                },
            )
            .unwrap();

        let session = StoredSession {
            id: sid.to_owned(),
            family: nanocode::HarnessFamily::Claude,
            harness: HarnessKind::Claude,
            model: "claude-opus-5-6".into(),
            label: "Claude · Opus 5.6".into(),
            updated_at: 1_700_000_000,
        };

        // With kept pre-fork messages, those survive and a system note explains what failed.
        let messages = replay_history(
            "t1",
            std::slice::from_ref(&session),
            vec![Err("delta gate 3 does not decode".into())],
            &BTreeMap::new(),
            &forks,
        );
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].content, "Before the fork");
        assert_eq!(messages[1].content, "Kept answer");
        assert_eq!(messages[2].role, MessageRole::System);
        assert!(
            messages[2]
                .content
                .contains("Could not read later messages from Nanocode: delta gate 3 does not decode")
        );

        // Without kept messages, a system note still explains why the transcript is missing.
        let other = StoredSession {
            id: "01a2a333-133b-7000-bad7-f36035d896b3".into(),
            ..session
        };
        let missing = replay_history(
            "t2",
            &[other],
            vec![Err("corrupt gate".into())],
            &BTreeMap::new(),
            &forks,
        );
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].role, MessageRole::System);
        assert!(
            missing[0]
                .content
                .contains("Could not read this thread's history from Nanocode: corrupt gate")
        );

        // While history_pending is true, actions wait; once show_history finishes (even with Err),
        // history_pending clears so the thread is never stuck on LOADING.
        let mut state = daemon(Registry::default(), Vec::new());
        let caller = create(&mut state, Some("claude-opus-5-6"));
        let target = create(&mut state, Some("claude-opus-5-6"));
        let idx = state.thread_index(&target).unwrap();
        state.threads[idx].sessions = vec![sid.to_owned()];
        state.threads[idx].history_pending = true;

        assert_eq!(
            state.thread_call(
                &caller,
                threads::Call::Read {
                    id: target.clone(),
                    before: None,
                },
            ),
            Err(LOADING.to_owned())
        );
        assert_eq!(state.compact_thread(idx, None), Err(LOADING.to_owned()));

        state.show_history(&target, Err("delta gate 3 does not decode".into()), BTreeMap::new());
        assert!(!state.threads[idx].history_pending);
        assert_eq!(state.threads[idx].snapshot.messages.len(), 1);
        assert_eq!(
            state.threads[idx].snapshot.messages[0].role,
            MessageRole::System
        );
        let read = state.thread_call(
            &caller,
            threads::Call::Read {
                id: target,
                before: None,
            },
        );
        assert!(read.is_ok(), "read_thread should succeed after failed history load: {read:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_markdown_file_resolves_links_and_enforces_limits() {
        let dir = std::env::temp_dir().join(format!("armadad-md-{}", new_id()));
        let docs = dir.join("plans");
        std::fs::create_dir_all(&docs).unwrap();

        let md = docs.join("my plan.md");
        std::fs::write(&md, "# Plan\n\n- [ ] Step 1\n").unwrap();
        let canonical = std::fs::canonicalize(&md).unwrap().display().to_string();

        // Relative, URL-encoded spaces, fragment, and trailing :line:col all resolve.
        assert_eq!(
            read_markdown_file(Some(&dir), "plans/my%20plan.md#step-1"),
            Ok((canonical.clone(), "# Plan\n\n- [ ] Step 1\n".into()))
        );
        assert_eq!(
            read_markdown_file(Some(&dir), &format!("file://{}:12:4", md.display())),
            Ok((canonical.clone(), "# Plan\n\n- [ ] Step 1\n".into()))
        );

        // Non-Markdown files, web URLs, invalid UTF-8, oversized files, and missing files fail cleanly.
        let rs = dir.join("main.rs");
        std::fs::write(&rs, "fn main() {}\n").unwrap();
        assert!(read_markdown_file(Some(&dir), "main.rs").is_err());
        assert!(read_markdown_file(Some(&dir), "https://example.com/a.md").is_err());
        assert!(read_markdown_file(Some(&dir), "plans/missing.md").is_err());

        let bad_utf8 = docs.join("bad.md");
        std::fs::write(&bad_utf8, [0xff, 0xfe, 0x00]).unwrap();
        assert!(read_markdown_file(Some(&dir), "plans/bad.md").is_err());

        let huge = docs.join("huge.md");
        std::fs::write(&huge, vec![b'a'; MAX_MARKDOWN_FILE_BYTES + 1]).unwrap();
        assert!(read_markdown_file(Some(&dir), "plans/huge.md").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_artifacts_batch_dispatch_queue_on_busy_and_detach_on_close() {
        let mut state = daemon(Registry::default(), Vec::new());
        let t1 = create(&mut state, None);
        let t2 = create(&mut state, None);
        let aid = new_id();

        state.handle_request(
            0,
            ClientRequest::CreateArtifact {
                id: aid.clone(),
                thread_id: t1.clone(),
                title: "Rollout Plan".into(),
                content: "# Rollout\n\n- [ ] Ship Phase 1a\n".into(),
                storage: armada_proto::ArtifactStorage::Global,
                attach: false,
            },
        );
        assert_eq!(state.artifacts.summaries().len(), 1);
        assert_eq!(state.artifacts.owner_thread(&aid), Some(t1.as_str()));

        // Make t1 busy so dispatched comments queue (steering = false) instead of steering.
        let t1_idx = state.thread_index(&t1).unwrap();
        state.threads[t1_idx].task = Some(RunningTask {
            id: 42,
            started: Instant::now(),
            kind: TaskKind::Turn,
            cancel: None,
            steering: Steering::default(),
            counter: None,
            shared: false,
            showed: false,
        });

        let c1 = new_id();
        let m1 = new_id();
        state.handle_request(
            0,
            ClientRequest::AddArtifactComment {
                artifact_id: aid.clone(),
                comment_id: c1.clone(),
                message_id: m1.clone(),
                anchor: armada_proto::CommentAnchor::Document,
                body: "Add rollback section".into(),
                send_now: false,
                target_thread_id: None,
            },
        );
        assert_eq!(state.artifacts.summary(&aid).unwrap().unsent_messages, 1);
        assert!(state.threads[t1_idx].snapshot.queued.is_empty());

        // Sending the batch queues a non-steering prompt on busy t1 WITHOUT marking m1 dispatched
        // until an agent actually takes it; a duplicate Send skips pending m1 cleanly.
        state.handle_request(
            0,
            ClientRequest::SendArtifactComments {
                artifact_id: aid.clone(),
                message_ids: Vec::new(),
                target_thread_id: None,
            },
        );
        assert_eq!(state.threads[t1_idx].snapshot.queued.len(), 1);
        let queued_id = state.threads[t1_idx].snapshot.queued[0].id.clone();
        let queued = &state.threads[t1_idx].snapshot.queued[0];
        assert!(!queued.steering);
        assert!(queued.text.contains(&format!("[@Rollout Plan](artifact:{aid})")));
        assert!(queued.text.contains("Add rollback section"));
        assert_eq!(state.artifacts.summary(&aid).unwrap().unsent_messages, 1);
        // Duplicate Send while m1 is already queued does NOT queue a second prompt.
        state.handle_request(
            0,
            ClientRequest::SendArtifactComments {
                artifact_id: aid.clone(),
                message_ids: Vec::new(),
                target_thread_id: None,
            },
        );
        assert_eq!(state.threads[t1_idx].snapshot.queued.len(), 1);

        // Removing the queued prompt before it runs leaves m1 sendable again.
        state.handle_request(
            0,
            ClientRequest::RemoveQueued {
                thread_id: t1.clone(),
                prompt_id: queued_id,
            },
        );
        assert!(state.threads[t1_idx].snapshot.queued.is_empty());
        assert_eq!(state.artifacts.summary(&aid).unwrap().unsent_messages, 1);

        // Re-sending the batch queues m1 again.
        state.handle_request(
            0,
            ClientRequest::SendArtifactComments {
                artifact_id: aid.clone(),
                message_ids: Vec::new(),
                target_thread_id: None,
            },
        );
        assert_eq!(state.threads[t1_idx].snapshot.queued.len(), 1);

        // Sending a reply to an archived thread unarchives it automatically.
        state.threads[t1_idx].snapshot.archived = true;
        let m2 = new_id();
        state.handle_request(
            0,
            ClientRequest::ReplyArtifactComment {
                artifact_id: aid.clone(),
                comment_id: c1.clone(),
                message_id: m2.clone(),
                body: "Keep it brief".into(),
                send_now: true,
                target_thread_id: None,
            },
        );
        assert!(!state.threads[t1_idx].snapshot.archived);
        assert_eq!(state.threads[t1_idx].snapshot.queued.len(), 2);

        // Closing t1 detaches the artifact instead of deleting it; queued comments stay unsent.
        state.handle_request(
            0,
            ClientRequest::CloseThread {
                thread_id: t1.clone(),
            },
        );
        assert_eq!(state.artifacts.owner_thread(&aid), None);
        assert_eq!(state.artifacts.summary(&aid).unwrap().unsent_messages, 2);

        // An unsent reply on a detached artifact stays unsent when no target_thread_id is given,
        // and when sent to an idle LocalEcho thread (t2) it starts immediately and marks sent.
        let m3 = new_id();
        state.handle_request(
            0,
            ClientRequest::ReplyArtifactComment {
                artifact_id: aid.clone(),
                comment_id: c1,
                message_id: m3.clone(),
                body: "Follow up on another thread".into(),
                send_now: true,
                target_thread_id: None,
            },
        );
        assert_eq!(state.artifacts.summary(&aid).unwrap().unsent_messages, 3);

        let t2_idx = state.thread_index(&t2).unwrap();
        state.threads[t2_idx].snapshot.harness = HarnessKind::LocalEcho;
        state.handle_request(
            0,
            ClientRequest::SendArtifactComments {
                artifact_id: aid.clone(),
                message_ids: Vec::new(),
                target_thread_id: Some(t2),
            },
        );
        assert_eq!(
            state.artifacts.summary(&aid).unwrap().unsent_messages,
            0,
            "once a turn actually starts, dispatched comments are marked sent"
        );
    }

    #[test]
    fn daemon_artifact_tools_lifecycle_edits_conflicts_and_notices() {
        let ws = std::env::temp_dir().join(format!("armada-art-tools-ws-{}", new_id()));
        std::fs::create_dir_all(&ws).unwrap();
        let existing = ws.join("EXISTING.md");
        std::fs::write(&existing, "# Existing\n- [ ] task\n").unwrap();
        let ws_str = ws.display().to_string();

        let mut state = daemon(Registry::default(), Vec::new());
        state.workspaces.entry(ws.clone()).or_default();
        let t1 = new_id();
        state.handle_request(
            0,
            ClientRequest::CreateThread {
                id: t1.clone(),
                workspace: ws_str.clone(),
                title: Some("Planner".into()),
                harness: None,
                model: None,
                effort: None,
            },
        );
        let t1_idx = state.thread_index(&t1).unwrap();

        // 1. Create global artifact via tool.
        let created = state
            .artifact_call(
                &t1,
                artifact_tools::Call::Create(artifact_tools::CreateArgs {
                    title: "API Migration".into(),
                    content: Some("# API\n- [ ] Step 1\n- [ ] Step 2\n".into()),
                    path: None,
                    attach: false,
                }),
            )
            .unwrap();
        let gid = artifact_tools::created_artifact_id(&created).expect("global artifact id");

        // Attaching a non-existent path returns an error instead of creating an empty file.
        assert!(
            state
                .artifact_call(
                    &t1,
                    artifact_tools::Call::Create(artifact_tools::CreateArgs {
                        title: "Typo".into(),
                        content: None,
                        path: Some("DOES_NOT_EXIST.md".into()),
                        attach: false,
                    }),
                )
                .is_err()
        );
        assert!(!ws.join("DOES_NOT_EXIST.md").exists());

        // Passing both attach=true and content returns an error instead of dropping content.
        assert!(
            state
                .artifact_call(
                    &t1,
                    artifact_tools::Call::Create(artifact_tools::CreateArgs {
                        title: "Existing Doc".into(),
                        content: Some("would be dropped".into()),
                        path: Some("EXISTING.md".into()),
                        attach: true,
                    }),
                )
                .is_err()
        );

        // 2. Attach existing repo file via tool (without overwriting).
        let attached = state
            .artifact_call(
                &t1,
                artifact_tools::Call::Create(artifact_tools::CreateArgs {
                    title: "Existing Doc".into(),
                    content: None,
                    path: Some("EXISTING.md".into()),
                    attach: true,
                }),
            )
            .unwrap();
        let rid = artifact_tools::created_artifact_id(&attached).expect("repo artifact id");
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "# Existing\n- [ ] task\n"
        );

        // 3. Read by path resolves the attached repo artifact.
        let read_by_path = state
            .artifact_call(
                &t1,
                artifact_tools::Call::Read(artifact_tools::ReadArgs {
                    artifact_id: None,
                    path: Some("EXISTING.md".into()),
                    include_comments: true,
                    offset: 0,
                }),
            )
            .unwrap();
        assert!(read_by_path.contains(&rid));
        assert!(read_by_path.contains("- [ ] task"));

        // 4. Targeted edit succeeds on matching revision and advances revision to 2.
        let updated = state
            .artifact_call(
                &t1,
                artifact_tools::Call::Update(artifact_tools::UpdateArgs {
                    artifact_id: gid.clone(),
                    base_revision: 1,
                    title: None,
                    content: None,
                    edits: Some(vec![artifact_tools::TextEdit {
                        old_text: "- [ ] Step 1".into(),
                        new_text: "- [x] Step 1".into(),
                    }]),
                }),
            )
            .unwrap();
        assert!(updated.contains("to rev 2"));

        // 5. Stale base_revision returns a conflict message containing the latest revision/body.
        let conflict = state
            .artifact_call(
                &t1,
                artifact_tools::Call::Update(artifact_tools::UpdateArgs {
                    artifact_id: gid.clone(),
                    base_revision: 1,
                    title: None,
                    content: Some("overwrite".into()),
                    edits: None,
                }),
            )
            .unwrap_err();
        assert!(conflict.contains("base_revision=2"), "{conflict}");
        assert!(conflict.contains("- [x] Step 1"), "{conflict}");

        // 6. User toggles a task (rev 2 -> 3): passive revision notice fires once before next turn.
        let snap = state.artifacts.get(&gid).unwrap().0;
        let offset = snap.content.find("[ ]").unwrap();
        state.handle_request(
            0,
            ClientRequest::ToggleArtifactTask {
                artifact_id: gid.clone(),
                base_revision: 2,
                marker_offset: offset,
                expected: armada_proto::TaskState::Open,
                next: armada_proto::TaskState::Done,
            },
        );
        let notice = state
            .artifact_revision_notice(t1_idx)
            .expect("revision notice after user task toggle");
        assert!(notice.starts_with(artifact_tools::NOTICE_PREFIX));
        assert!(notice.contains("rev 2 -> 3"), "{notice}");
        // Not repeated when no further change happened.
        assert_eq!(state.artifact_revision_notice(t1_idx), None);

        // 7. Reply to a user comment: agent cannot resolve while m1 is unsent; succeeds once sent.
        let c1 = new_id();
        let m1 = new_id();
        state.handle_request(
            0,
            ClientRequest::AddArtifactComment {
                artifact_id: gid.clone(),
                comment_id: c1.clone(),
                message_id: m1.clone(),
                anchor: armada_proto::CommentAnchor::Document,
                body: "Add rollback notes".into(),
                send_now: false,
                target_thread_id: None,
            },
        );
        assert!(
            state
                .artifact_call(
                    &t1,
                    artifact_tools::Call::ReplyComment(artifact_tools::ReplyArgs {
                        artifact_id: gid.clone(),
                        comment_id: c1.clone(),
                        body: "Trying early resolve".into(),
                        resolve: true,
                    }),
                )
                .is_err()
        );
        state.artifacts.mark_dispatched(&gid, &[m1]).unwrap();
        let replied = state
            .artifact_call(
                &t1,
                artifact_tools::Call::ReplyComment(artifact_tools::ReplyArgs {
                    artifact_id: gid.clone(),
                    comment_id: c1,
                    body: "Added rollback section.".into(),
                    resolve: true,
                }),
            )
            .unwrap();
        assert!(replied.contains("resolved"));
        assert_eq!(state.artifacts.summary(&gid).unwrap().open_comments, 0);

        // 8. List returns both artifacts in this thread.
        let listed = state
            .artifact_call(
                &t1,
                artifact_tools::Call::List(artifact_tools::ListArgs {
                    scope: artifact_tools::ListScope::Thread,
                }),
            )
            .unwrap();
        assert!(listed.contains("API Migration"));
        assert!(listed.contains("Existing Doc"));

        // 9. name_thread replaces raw artifact_id subjects with the artifact title.
        let mut part = MessagePart::Tool(parts::tool_part(
            "call-1".into(),
            artifact_tools::READ.into(),
            &serde_json::json!({"artifact_id": gid}),
        ));
        state.name_thread(&ws_str, &mut part);
        let MessagePart::Tool(tool) = part else {
            panic!("expected tool");
        };
        assert_eq!(tool.subject, "API Migration");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn daemon_artifact_sharing_caches_updates_and_revokes() {
        let mut state = daemon(Registry::default(), Vec::new());
        let t1 = create(&mut state, None);
        let aid = new_id();
        state.handle_request(
            0,
            ClientRequest::CreateArtifact {
                id: aid.clone(),
                thread_id: t1,
                title: "Shared Spec".into(),
                content: "# Shared Spec\n\n```mermaid\nflowchart TD\nA-->B\n```\n".into(),
                storage: ArtifactStorage::Global,
                attach: false,
            },
        );

        // Enable sharing -> token minted and cached in ShareHub; share_url stays None until
        // Tailscale confirms the route and hostname.
        state.handle_request(
            0,
            ClientRequest::SetArtifactSharing {
                artifact_id: aid.clone(),
                enabled: true,
                include_comments: false,
            },
        );
        let empty = HashSet::new();
        assert!(state.artifacts.summary_with_queued(&aid, &empty).unwrap().shared);
        assert_eq!(state.share.active_count(), 1);
        let token = state.artifacts.share_token(&aid).unwrap().to_owned();
        assert_eq!(state.share.url_for(&token), None);

        // Stale seq result is ignored; error sets share_error; matching Ok confirms HTTPS URL.
        state.handle(Inbox::TailscaleShareReady {
            seq: 999,
            result: Ok("wrong.tail99.ts.net".into()),
        });
        assert_eq!(state.share.url_for(&token), None);
        state.handle(Inbox::TailscaleShareReady {
            seq: 0,
            result: Err("Serve disabled on tailnet".into()),
        });
        assert_eq!(state.share.last_error(), Some("Serve disabled on tailnet"));
        state.handle(Inbox::TailscaleShareReady {
            seq: 0,
            result: Ok("box.tail99.ts.net".into()),
        });
        assert_eq!(state.share.last_error(), None);
        assert_eq!(
            state.share.url_for(&token).as_deref(),
            Some(format!("https://box.tail99.ts.net/a/{token}").as_str())
        );

        // Revoking removes the token immediately from the cache.
        state.handle_request(
            0,
            ClientRequest::SetArtifactSharing {
                artifact_id: aid.clone(),
                enabled: false,
                include_comments: false,
            },
        );
        assert!(!state.artifacts.summary_with_queued(&aid, &empty).unwrap().shared);
        assert_eq!(state.artifacts.share_token(&aid), None);
        assert_eq!(state.share.active_count(), 0);
    }

    #[test]
    fn daemon_artifact_atomic_reply_resolve_and_mid_pagination_edit_guard() {
        let mut state = daemon(Registry::default(), Vec::new());
        let t1 = create(&mut state, None);
        let aid = new_id();
        let cid = new_id();
        let m1 = new_id();
        state.handle_request(
            0,
            ClientRequest::CreateArtifact {
                id: aid.clone(),
                thread_id: t1.clone(),
                title: "Spec".into(),
                content: "# Spec\n\nBody.\n".into(),
                storage: ArtifactStorage::Global,
                attach: false,
            },
        );
        state.handle_request(
            0,
            ClientRequest::AddArtifactComment {
                artifact_id: aid.clone(),
                comment_id: cid.clone(),
                message_id: m1,
                anchor: armada_proto::CommentAnchor::Document,
                body: "Unsent user draft".into(),
                send_now: false,
                target_thread_id: None,
            },
        );

        // Agent `list_artifacts` omits threads containing only unsent user drafts from open_comments.
        let listed = state
            .artifact_call(
                &t1,
                artifact_tools::Call::List(artifact_tools::ListArgs {
                    scope: artifact_tools::ListScope::Workspace,
                }),
            )
            .unwrap();
        assert!(listed.contains("0 open comments"), "{listed}");

        // Agent `reply_artifact_comment` with `resolve: true` while unsent draft exists fails
        // atomically WITHOUT posting a duplicate reply message.
        let err = state
            .artifact_call(
                &t1,
                artifact_tools::Call::ReplyComment(artifact_tools::ReplyArgs {
                    artifact_id: aid.clone(),
                    comment_id: cid.clone(),
                    body: "Done!".into(),
                    resolve: true,
                }),
            )
            .unwrap_err();
        assert!(err.contains("unsent user drafts"), "{err}");
        let (snap, _) = state.artifacts.get(&aid).unwrap();
        assert_eq!(snap.comments[0].messages.len(), 1, "no duplicate reply saved");
        assert!(!snap.comments[0].resolved);

        // Read page 0 at rev 1, then user edits to rev 2; reading page 2 (`offset > 0`) errors.
        state
            .artifact_call(
                &t1,
                artifact_tools::Call::Read(artifact_tools::ReadArgs {
                    artifact_id: Some(aid.clone()),
                    path: None,
                    include_comments: true,
                    offset: 0,
                }),
            )
            .unwrap();
        state.handle_request(
            0,
            ClientRequest::UpdateArtifact {
                artifact_id: aid.clone(),
                base_revision: 1,
                title: None,
                content: "# Spec\n\nUser edited.\n".into(),
            },
        );
        let page_err = state
            .artifact_call(
                &t1,
                artifact_tools::Call::Read(artifact_tools::ReadArgs {
                    artifact_id: Some(aid),
                    path: None,
                    include_comments: false,
                    offset: 10,
                }),
            )
            .unwrap_err();
        assert!(page_err.contains("offset: 0"), "{page_err}");
    }

    #[test]
    fn openrouter_usage_routes_separately_and_empty_limits_clear_a_stale_cap() {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        exec.block_on(async {
            let mut state = daemon(Registry::default(), Vec::new());
            state.openrouter = OpenRouter::new(
                r#"{"base_url":"http://127.0.0.1:0","models":[{"id":"openai/gpt-6.3-astra"}]}"#,
                "k",
            )
            .unwrap();
            state.models.extend(state.openrouter.undescribed());
            state.fetch_usage = true;

            assert_eq!(
                state.model_provider(HarnessKind::Codex, "openai/gpt-6.3-astra"),
                ModelProvider::OpenRouter
            );
            assert_eq!(
                state.model_provider(HarnessKind::Codex, "gpt-6.3-astra"),
                ModelProvider::Native
            );

            // An OpenRouter refresh only begins the OpenRouter fetch, never native Codex.
            state.refresh_usage(HarnessKind::Codex, ModelProvider::OpenRouter, Duration::ZERO);
            assert!(
                state
                    .usage_fetches
                    .contains_key(&(HarnessKind::Codex, ModelProvider::OpenRouter))
            );
            assert!(
                !state
                    .usage_fetches
                    .contains_key(&(HarnessKind::Codex, ModelProvider::Native))
            );

            // Recording a cap stores it under OpenRouter, and a later unlimited reply replaces it.
            let capped = UsageLimits {
                harness: HarnessKind::Codex,
                provider: ModelProvider::OpenRouter,
                plan: None,
                windows: vec![armada_proto::UsageWindow {
                    label: "Day".into(),
                    name: "Daily key limit".into(),
                    used_percent: 40,
                    resets_at: None,
                    group: None,
                }],
                fetched_at: 10,
            };
            state.record_usage(
                HarnessKind::Codex,
                ModelProvider::OpenRouter,
                Ok(capped.clone()),
            );
            assert_eq!(
                state.usage.get(&("codex", ModelProvider::OpenRouter)),
                Some(&capped)
            );
            assert!(!state.usage.contains_key(&("codex", ModelProvider::Native)));
            assert!(matches!(
                state.snapshot_event(),
                ServerEvent::StateSnapshot { usage, .. } if usage == vec![capped.clone()]
            ));

            let unlimited = UsageLimits {
                windows: Vec::new(),
                fetched_at: 20,
                ..capped
            };
            state.record_usage(
                HarnessKind::Codex,
                ModelProvider::OpenRouter,
                Ok(unlimited.clone()),
            );
            assert_eq!(
                state.usage.get(&("codex", ModelProvider::OpenRouter)),
                Some(&unlimited)
            );
            assert!(matches!(
                state.snapshot_event(),
                ServerEvent::StateSnapshot { usage, .. } if usage == vec![unlimited.clone()]
            ));
        });
    }
}
