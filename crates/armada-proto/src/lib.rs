use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

pub mod artifacts;
pub mod fuzzy;
mod images;
pub mod links;
pub use artifacts::{
    ARTIFACT_TITLE_LIMIT, ArtifactSnapshot, ArtifactStorage, ArtifactSummary, CommentAnchor,
    CommentAuthor, CommentMessage, CommentThread, MAX_ARTIFACT_BYTES, MAX_COMMENT_BYTES,
    SourceSegment, TaskCounts, TaskState,
};
pub use images::{
    Attachment, ImageSource, MAX_IMAGES, MAX_PROMPT_IMAGE_BYTES, MAX_SHOWN_IMAGE_BYTES,
    NewAttachment, b64, image_extension, image_mime,
};

pub const DEFAULT_DAEMON_ADDR: &str = "127.0.0.1:7742";

/// The most files a `FilesFound` lists.
pub const MAX_FOUND_FILES: usize = 50;

/// Largest Markdown file `ReadMarkdownFile` will read, in bytes (512 KiB).
pub const MAX_MARKDOWN_FILE_BYTES: usize = 512 * 1024;

/// Whether `path` has a Markdown extension (`.md`, `.markdown`, `.mdx`).
pub fn is_markdown_path(path: &std::path::Path) -> bool {
    path.extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("md")
            || ext.eq_ignore_ascii_case("markdown")
            || ext.eq_ignore_ascii_case("mdx")
    })
}

/// Longest thread title, in chars.
pub const TITLE_LIMIT: usize = 80;
/// Longest title a thread takes from its first prompt, in chars.
const PROMPT_TITLE_LIMIT: usize = 48;

/// A fresh id for a thread, message or queued prompt: a UUIDv7, so ids sort by creation.
pub fn new_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// Whether `id` is a UUIDv7, as every id is: Codex rejects any other session id, and a
/// thread's id becomes its first session's.
pub fn is_id(id: &str) -> bool {
    uuid::Uuid::try_parse(id).is_ok_and(|id| id.get_version_num() == 7)
}

/// A title as one line: runs of whitespace (newlines included) become one space, control
/// characters go, and it is capped at [`TITLE_LIMIT`] chars. `None` when nothing is left.
pub fn normalize_title(raw: &str) -> Option<String> {
    let line = raw
        .split_whitespace()
        .map(|word| word.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!line.is_empty()).then(|| line.chars().take(TITLE_LIMIT).collect())
}

/// The title a thread takes from its first prompt: the prompt's first non-blank line,
/// normalized, and cut at a word boundary with an ellipsis when it is long.
pub fn prompt_title(prompt: &str) -> Option<String> {
    let prompt = links::plain_thread_links(prompt);
    let line = prompt.lines().find(|line| !line.trim().is_empty())?;
    let title = normalize_title(line)?;
    if title.chars().count() <= PROMPT_TITLE_LIMIT {
        return Some(title);
    }
    let cut: String = title.chars().take(PROMPT_TITLE_LIMIT).collect();
    let cut = match cut.rfind(' ') {
        // Keep the cut at a word boundary unless that would drop most of the line.
        Some(space) if space >= PROMPT_TITLE_LIMIT / 2 => &cut[..space],
        _ => cut.as_str(),
    };
    Some(format!("{}…", cut.trim_end()))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    #[default]
    Claude,
    Codex,
    Antigravity,
    Pi,
    LocalEcho,
}

/// Which provider serves a model or reports its usage limits: the harness's own native
/// provider (Claude, OpenAI, Google) or OpenRouter.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelProvider {
    #[default]
    Native,
    #[serde(rename = "openrouter")]
    OpenRouter,
}

impl ModelProvider {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::OpenRouter => "openrouter",
        }
    }
}

impl HarnessKind {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Pi => "pi",
            Self::LocalEcho => "local_echo",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Pi => "Pi",
            Self::LocalEcho => "Local Echo",
        }
    }

    /// Local Echo is only available in debug builds and disabled in release mode.
    pub const fn is_enabled(self) -> bool {
        match self {
            Self::LocalEcho => cfg!(debug_assertions),
            Self::Claude | Self::Codex | Self::Antigravity | Self::Pi => true,
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Antigravity),
            "pi" => Some(Self::Pi),
            "local_echo" => Some(Self::LocalEcho),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortLevel {
    None,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
    Persistent,
}

impl EffortLevel {
    pub const ALL: [Self; 8] = [
        Self::None,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
        Self::Ultra,
        Self::Persistent,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::Persistent => "persistent",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Xhigh => "XHigh",
            Self::Max => "Max",
            Self::Ultra => "Ultra",
            Self::Persistent => "Persistent",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::None => "No extended reasoning",
            Self::Low => "Fast, light reasoning",
            Self::Medium => "Balanced speed and depth",
            Self::High => "Thorough multi-step reasoning",
            Self::Xhigh => "Extra-high reasoning budget",
            Self::Max => "Maximum reasoning effort",
            Self::Ultra => "Ultra-deep reasoning budget",
            Self::Persistent => "Persistent extended reasoning",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.id() == id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub harness: HarnessKind,
    #[serde(default)]
    pub provider: ModelProvider,
    pub id: String,
    pub name: String,
    pub detail: String,
    pub context_window: usize,
    pub efforts: Vec<EffortLevel>,
    pub default_effort: EffortLevel,
}

impl ModelEntry {
    /// Stable composite key distinguishing the same model ID across harnesses (e.g. Claude vs Pi).
    pub fn choice_key(&self) -> String {
        format!("{}:{}", self.harness.id(), self.id)
    }

    pub fn parse_choice_key(key: &str) -> Option<(HarnessKind, String)> {
        let (harness_id, model_id) = key.split_once(':')?;
        let harness = HarnessKind::from_id(harness_id)?;
        Some((harness, model_id.to_owned()))
    }

    pub fn normalize_effort(&self, effort: EffortLevel) -> EffortLevel {
        if self.efforts.contains(&effort) {
            effort
        } else {
            self.default_effort
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Idle,
    Busy,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
    System,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub role: MessageRole,
    pub content: String,
    pub harness: Option<HarnessKind>,
    /// The model that wrote an assistant message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub streaming: bool,
    /// When the message was created, in Unix seconds.
    #[serde(default)]
    pub sent_at: Option<u64>,
    /// An assistant turn's steps in order: text, reasoning, tool calls and errors.
    /// `content` stays the concatenation of the text parts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<MessagePart>,
    /// How long the turn took, once it has finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// How fast the model was over the turn, as far as armadad saw it run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<TurnSpeed>,
    /// What the turn that ends here did to the repository's files, once that's counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<TurnChanges>,
    /// The user stopped the turn before it finished (see [`ClientRequest::InterruptTurn`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    /// armadad can fork or roll the thread back to right after this assistant turn. Only
    /// turns armadad ran since it started, in the thread's current conversation (not before
    /// a harness switch), are.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rewind_point: bool,
    /// The images a user message carries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// The thread whose agent sent this user message, when the user didn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<ThreadRef>,
    /// A user message sent into a running turn, which the agent read mid-turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steered: bool,
}

/// How fast a model was over a turn, whose calls to it alternate with tools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnSpeed {
    /// From the turn's start to the first text, thought or tool call it showed: what there is
    /// to go by until a call finishes. A reply that goes on after a steer has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_ms: Option<u64>,
    /// The finished calls, the tokens they wrote, and the time they took together.
    #[serde(default)]
    pub calls: u32,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub model_ms: u64,
    /// How many of the calls told when their first token came, and those waits added up.
    #[serde(default)]
    pub timed_calls: u32,
    #[serde(default)]
    pub waits_ms: u64,
}

impl TurnSpeed {
    /// The time to first token: a call's on average, or the turn's until one finishes.
    pub fn first_token_ms(&self) -> Option<u64> {
        self.waits_ms
            .checked_div(self.timed_calls.into())
            .or(self.first_ms)
    }

    /// The tokens written per second of model calls. The wait for each call's first token
    /// counts: some models write it all at once, after thinking unseen.
    pub fn tokens_per_second(&self) -> Option<f64> {
        (self.output > 0 && self.model_ms > 0)
            .then(|| self.output as f64 * 1_000.0 / self.model_ms as f64)
    }
}

/// A thread, as messages between threads and references name it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadRef {
    pub id: String,
    /// Its title at the time.
    pub title: String,
    /// Its workspace path at the time, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

impl ChatMessage {
    /// Only show counts we can attribute to one thread. This also covers old snapshots
    /// whose shared turns counted every edit in the checkout.
    pub fn attributed_lines(&self) -> Option<LineChanges> {
        let changes = self.changes.as_ref()?;
        (!changes.shared && changes.lines != LineChanges::default()).then_some(changes.lines)
    }

    /// The tool calls that wait for the user to allow or decline them.
    pub fn waiting(&self) -> impl Iterator<Item = &ToolPart> {
        self.parts.iter().filter_map(|part| match part {
            MessagePart::Tool(tool) if tool.state == ToolState::Waiting => Some(tool),
            _ => None,
        })
    }

    /// A finished message with no parts, harness or model.
    pub fn new(id: String, role: MessageRole, content: String) -> Self {
        Self {
            id,
            role,
            content,
            harness: None,
            model: None,
            streaming: false,
            sent_at: None,
            parts: Vec::new(),
            duration_ms: None,
            speed: None,
            changes: None,
            interrupted: false,
            rewind_point: false,
            attachments: Vec::new(),
            from: None,
            steered: false,
        }
    }

    /// Appends streamed answer text, extending the last part when it is text.
    pub fn push_text(&mut self, delta: &str) {
        self.content.push_str(delta);
        match self.parts.last_mut() {
            Some(MessagePart::Text { text }) => text.push_str(delta),
            _ => self.parts.push(MessagePart::Text {
                text: delta.to_owned(),
            }),
        }
    }

    /// Appends streamed reasoning, extending the last part when it is reasoning.
    pub fn push_reasoning(&mut self, delta: &str) {
        match self.parts.last_mut() {
            Some(MessagePart::Reasoning { text }) => text.push_str(delta),
            _ => self.parts.push(MessagePart::Reasoning {
                text: delta.to_owned(),
            }),
        }
    }

    /// Replaces the part at `index`, or appends it when `index` is the next free slot.
    /// Returns false (and changes nothing) for an index past the end.
    pub fn set_part(&mut self, index: usize, part: MessagePart) -> bool {
        match index.cmp(&self.parts.len()) {
            std::cmp::Ordering::Less => self.parts[index] = part,
            std::cmp::Ordering::Equal => self.parts.push(part),
            std::cmp::Ordering::Greater => return false,
        }
        true
    }
}

/// One step of an assistant turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessagePart {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    Tool(ToolPart),
    /// A turn-level failure, e.g. the model call or run failed.
    Error {
        message: String,
    },
}

/// A subagent that a thread's agent started. Its time and tokens add up over every task it
/// was given.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subagent {
    pub id: String,
    /// What the thread's agent knows it by: "Subagent 2".
    pub number: u64,
    /// The number of the subagent that started it, when the thread's own agent didn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    pub role: String,
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: SubagentState,
    /// When it started what it's working on, in Unix seconds; `None` while it isn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// How long it worked before that.
    #[serde(default)]
    pub worked_secs: u64,
    #[serde(default)]
    pub tokens: TokenUse,
    #[serde(default)]
    pub tool_calls: u32,
    /// The latest steps of its current task, oldest first; tool calls come without output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<MessagePart>,
    /// What it answered, or why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

impl Subagent {
    /// How long it has worked as of `now`, in seconds.
    pub fn elapsed(&self, now: u64) -> u64 {
        let current = self.started_at.map_or(0, |at| now.saturating_sub(at));
        self.worked_secs + current
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    /// Started, but not working yet.
    #[default]
    Waiting,
    Working,
    Finished,
    Failed,
    Stopped,
}

impl SubagentState {
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Waiting | Self::Working)
    }
}

/// The tokens model calls used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUse {
    /// Input read for the first time.
    pub input: u64,
    /// Input read again from the provider's cache. Every call reads the whole conversation
    /// again, so this dwarfs the rest while costing little.
    pub cached: u64,
    pub output: u64,
}

/// The tokens one model call read and wrote, or several added up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallUse {
    /// Everything it read, whether from the provider's cache or not.
    pub input: u64,
    /// How much of `input` came from the cache.
    pub cached: u64,
    /// How much of `input` was put in the cache for the next calls.
    pub written: u64,
    pub output: u64,
}

impl std::ops::AddAssign for CallUse {
    fn add_assign(&mut self, call: Self) {
        self.input += call.input;
        self.cached += call.cached;
        self.written += call.written;
        self.output += call.output;
    }
}

/// What a part of a thread's context is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextKind {
    /// What the harness and Armada tell the agent.
    System,
    /// `AGENTS.md`, the user's own and the project's.
    Instructions,
    /// The definitions of the tools it can call.
    Tools,
    /// The same for tools of MCP servers.
    Mcp,
    /// What a compaction left of the conversation before it.
    Summary,
    Prompts,
    /// What the agent wrote: text, thoughts and tool calls.
    Replies,
    ToolResults,
    /// The `SKILL.md` files it read.
    Skills,
}

/// A part of a thread's context. Its tokens are an estimate: providers only count the whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextPart {
    pub kind: ContextKind,
    pub tokens: u64,
    /// What it's made of, largest first.
    pub items: Vec<ContextItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextItem {
    pub name: String,
    pub tokens: u64,
}

/// What a thread's context holds, and what the provider's cache served of it. It has names and
/// sizes only, never what the context says.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextReport {
    /// As of the latest model call, in the order of [`ContextKind`], adding up to
    /// [`ThreadSnapshot::context_tokens`]. Empty when armadad can't tell: not with this
    /// harness, or not until the next call.
    pub parts: Vec<ContextPart>,
    /// The latest calls, oldest first, at most [`MAX_REPORTED_CALLS`] and since armadad
    /// started. Empty when the harness doesn't say what its calls used.
    pub calls: Vec<CallUse>,
    /// All of the thread's calls so far, and how many they were.
    pub total: CallUse,
    pub total_calls: u64,
}

pub const MAX_REPORTED_CALLS: usize = 200;

impl TokenUse {
    /// New input and output, without what came from the cache.
    pub const fn used(&self) -> u64 {
        self.input + self.output
    }
}

/// A tool call, summarised by the daemon so clients need no per-harness knowledge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPart {
    pub call_id: String,
    /// The harness's raw tool name, e.g. `Bash` or `exec_command`.
    pub tool: String,
    pub kind: ToolKind,
    /// A short verb-like label, e.g. "Read", "Shell", or the subagent's name.
    pub title: String,
    /// One line describing the target: a path, command, pattern, URL or subagent task.
    pub subject: String,
    pub state: ToolState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Tool output or error text, truncated by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// All that the user is asked to allow while the call is [`ToolState::Waiting`]: the whole
    /// command, the edit's lines after `-` and `+`, or the arguments. `None` when there's no
    /// more to it than its title and subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<String>,
    /// The artifact created, read, or updated by this tool call (when `kind == ToolKind::Artifact`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Search,
    Edit,
    Shell,
    Fetch,
    Subagent,
    /// Listing, reading or messaging other threads across workspaces. A message's text is
    /// the part's output.
    Thread,
    /// Creating, reading, updating, or commenting on an Armada Markdown artifact.
    Artifact,
    Todo,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolState {
    /// The agent waits for the user to allow or decline the call (see
    /// [`ClientRequest::RespondPermission`]).
    Waiting,
    Running,
    Completed,
    Failed,
    /// The turn ended (or was cancelled) before the call finished.
    Stopped,
    /// The user didn't allow the call.
    Declined,
}

/// Where Armada keeps its state: `$ARMADA_HOME`, or `~/.armada`.
pub fn armada_home() -> std::path::PathBuf {
    use std::env::var_os;
    var_os("ARMADA_HOME")
        .map(Into::into)
        .or_else(|| var_os("HOME").map(|home| std::path::Path::new(&home).join(".armada")))
        .unwrap_or_else(|| ".armada".into())
}

/// The current time in Unix seconds, for [`ChatMessage::sent_at`].
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A prompt sent while its thread was busy, waiting for its turn, or (`steering`) sent
/// into the running turn and waiting for the agent to read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPrompt {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// The thread whose agent sent it, when the user didn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<ThreadRef>,
    /// In the running turn: the agent reads it at its next step (after the tool it's
    /// running), when it leaves the queue for the transcript. A turn that ends first runs it
    /// next, as a queued prompt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steering: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSnapshot {
    pub id: String,
    pub title: String,
    /// The directory the thread's agent works in.
    pub workspace: String,
    pub harness: HarnessKind,
    pub model: String,
    pub effort: EffortLevel,
    /// The Nanocode session the thread's next turn continues, once it has one.
    pub nanocode_session_id: Option<String>,
    pub status: ThreadStatus,
    pub messages: Vec<ChatMessage>,
    /// Prompts waiting for the running turn to finish, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<QueuedPrompt>,
    /// When the thread was created, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    /// How many tokens the thread's context holds, as of its latest model call (that call's
    /// input and output). `None` until a call reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Put away: listed apart until it's restored, or a prompt is sent to it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    /// When the user last viewed the thread, in Unix seconds: a reply that finished after it
    /// is unread. `None` when armadad doesn't track it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_at: Option<u64>,
    /// The agent's subagents: those at work, and those that finished since the last prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<Subagent>,
    /// The thread this one was forked from, or the nearest one before it that's still there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

impl ThreadSnapshot {
    /// Whether any of the thread's subagents is still at work.
    pub fn subagents_active(&self) -> bool {
        self.subagents.iter().any(|s| s.state.is_active())
    }

    /// When the thread's latest reply finished, in Unix seconds; `None` while it streams.
    pub fn replied_at(&self) -> Option<u64> {
        let reply = self
            .messages
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::Assistant)?;
        if reply.streaming {
            return None;
        }
        Some(reply.sent_at? + reply.duration_ms.unwrap_or(0) / 1000)
    }

    /// Whether the thread's agent waits for the user to allow or decline a tool call.
    pub fn awaits_approval(&self) -> bool {
        self.messages
            .last()
            .is_some_and(|reply| reply.waiting().next().is_some())
    }

    /// Whether the thread's latest reply finished after the user last viewed it.
    pub fn unread(&self) -> bool {
        self.status != ThreadStatus::Busy
            && self
                .seen_at
                .zip(self.replied_at())
                .is_some_and(|(seen, replied)| replied > seen)
    }

    /// Sum the same line counts that appear under the thread's replies.
    pub fn attributed_lines(&self) -> LineChanges {
        let mut all = LineChanges::default();
        for lines in self
            .messages
            .iter()
            .filter_map(ChatMessage::attributed_lines)
        {
            all += lines;
        }
        all
    }

    /// When something last happened in the thread, in Unix seconds: it was created, a message
    /// was sent, or a turn finished. `None` when the thread has no timestamps at all.
    pub fn last_activity(&self) -> Option<u64> {
        let messages = self.messages.iter().filter_map(|m| {
            let finished = m.duration_ms.map_or(0, |ms| ms / 1000);
            Some(m.sent_at? + finished)
        });
        self.created_at.into_iter().chain(messages).max()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub name: String,
    pub scope: String,
    pub path: String,
}

/// Lines added and removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineChanges {
    pub added: u64,
    pub removed: u64,
}

impl std::ops::AddAssign for LineChanges {
    fn add_assign(&mut self, more: Self) {
        self.added += more.added;
        self.removed += more.removed;
    }
}

/// Net changes during a turn. Older daemons counted the whole checkout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnChanges {
    #[serde(flatten)]
    pub lines: LineChanges,
    /// Another thread worked in the same workspace meanwhile: some may be its changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    /// Repository-relative paths named by successful edits and present in the diff.
    /// Absent on older counts. Evidence for a future rewind preview, never permission to restore.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub paths: BTreeSet<String>,
}

impl std::ops::AddAssign<&TurnChanges> for TurnChanges {
    fn add_assign(&mut self, more: &Self) {
        self.lines += more.lines;
        self.shared |= more.shared;
        self.paths.extend(more.paths.iter().cloned());
    }
}

/// A changed file, by its path in the repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub lines: LineChanges,
    /// Git doesn't track it yet, so its lines aren't counted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new: bool,
}

/// The changes in a repository that aren't staged.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unstaged {
    pub lines: LineChanges,
    pub count: usize,
    /// The first [`MAX_LISTED_CHANGES`] of the `count` files.
    pub files: Vec<FileChange>,
}

pub const MAX_LISTED_CHANGES: usize = 20;

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// How a local branch compares to its upstream tracking branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchUpstream {
    /// Upstream ref name, e.g. `origin/main`.
    pub name: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ahead: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub behind: u32,
    /// The upstream branch was deleted on the remote.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
}

impl BranchUpstream {
    pub fn is_up_to_date(&self) -> bool {
        !self.gone && self.ahead == 0 && self.behind == 0
    }

    pub fn short_status(&self) -> String {
        if self.gone {
            return "upstream gone".to_owned();
        }
        match (self.ahead, self.behind) {
            (0, 0) => "up to date".to_owned(),
            (a, 0) => format!("{a} ahead"),
            (0, b) => format!("{b} behind"),
            (a, b) => format!("{a} ahead, {b} behind"),
        }
    }
}

/// A local branch of a repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    pub name: String,
    /// The checkout that is on it: the repository's own, or a linked worktree's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<String>,
    /// Upstream tracking status, when the branch tracks a remote branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<BranchUpstream>,
}

/// A directory the daemon runs threads in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSummary {
    /// The canonical path; threads name their workspace by it.
    pub path: String,
    pub skills: Vec<SkillSummary>,
    /// Linked git worktree name, or `None` for a repo's main checkout or non-git directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// The workspace's current git branch, when checked out on one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `None` without any, or outside a repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unstaged: Option<Unstaged>,
}

impl WorkspaceSummary {
    /// The directory's own name, e.g. `armada` for `/src/armada`.
    pub fn name(&self) -> &str {
        workspace_name(&self.path)
    }
}

/// The last component of a workspace path.
pub fn workspace_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
}

/// A subscription's usage limits (e.g. Claude's 5-hour and weekly limits), as its provider
/// last reported them to armadad. Absent for harnesses without a subscription to measure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLimits {
    /// The harness whose subscription these limits belong to.
    pub harness: HarnessKind,
    /// Which provider reported these limits (`native` or `openrouter`).
    #[serde(default)]
    pub provider: ModelProvider,
    /// The plan, e.g. `plus` or `pro`, when the provider names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The limit windows, shortest first.
    pub windows: Vec<UsageWindow>,
    /// When armadad fetched these, in Unix seconds.
    pub fetched_at: u64,
}

impl UsageLimits {
    /// The window closest to its limit.
    pub fn tightest(&self) -> Option<&UsageWindow> {
        self.windows.iter().max_by_key(|w| w.used_percent)
    }

    /// The windows that limit the model called `model`.
    pub fn windows_for(&self, model: &str) -> impl Iterator<Item = &UsageWindow> {
        self.windows.iter().filter(move |window| {
            let group = window.group.as_ref();
            group.is_none_or(|group| group.models.iter().any(|m| m == model))
        })
    }
}

/// One rolling limit window of a subscription.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// A short label for tight spaces, e.g. `5h` or `Week`.
    pub label: String,
    /// What the window is, e.g. "5-hour limit" or "Weekly Opus limit".
    pub name: String,
    /// How much of the window's allowance is used, 0–100.
    pub used_percent: u8,
    /// When the window resets, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    /// The models the window is for, when the subscription limits some apart from others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<UsageGroup>,
}

/// Models that share an allowance, e.g. Antigravity's Gemini models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageGroup {
    pub name: String,
    /// The models' names, as [`ModelEntry::name`] has them.
    pub models: Vec<String>,
}

impl UsageWindow {
    pub fn is_exhausted(&self) -> bool {
        self.used_percent >= 100
    }
}

/// How long until `at` (Unix seconds) from `now`, as a short phrase like `2h 14m` or
/// `3d 4h`. `None` once `at` has passed.
pub fn format_until(at: u64, now: u64) -> Option<String> {
    let secs = at.checked_sub(now).filter(|&s| s > 0)?;
    let (days, hours, mins) = (secs / 86_400, secs % 86_400 / 3_600, secs % 3_600 / 60);
    Some(match (days, hours, mins) {
        (0, 0, 0) => "<1m".to_owned(),
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientRequest {
    ListState,
    /// Measures round-trip latency; the daemon replies with a matching `Pong` for this client
    /// alone.
    Ping {
        seq: u64,
    },
    /// Adds a directory to the daemon's workspaces (it is remembered across restarts).
    OpenWorkspace {
        path: String,
    },
    /// Looks at a workspace's skills and git state again, as its user came back to it. A
    /// `WorkspaceUpdated` tells what changed.
    RefreshWorkspace {
        path: String,
    },
    /// Asks for the branches of a workspace's repository. The answer is a `BranchesListed` for
    /// this client alone.
    ListBranches {
        workspace: String,
    },
    /// Puts `workspace` on `branch`, which `create` starts from where it is now. None of its
    /// threads may run a turn, and git refuses to overwrite changes that aren't committed.
    SwitchBranch {
        workspace: String,
        branch: String,
        create: bool,
    },
    /// Pulls `workspace`'s current branch from its remote. None of its threads may run a turn.
    PullBranch {
        workspace: String,
    },
    /// Checks `branch` out in a new worktree beside `workspace`'s repository and opens that as
    /// a workspace: answered like an `OpenWorkspace` of `branch`.
    AddWorktree {
        workspace: String,
        branch: String,
        create: bool,
    },
    /// Starts an empty thread with the client-chosen id (see [`new_id`]), so the client
    /// knows the thread when it arrives. Without a model, the daemon picks its default.
    CreateThread {
        id: String,
        workspace: String,
        title: Option<String>,
        harness: Option<HarnessKind>,
        model: Option<String>,
        effort: Option<EffortLevel>,
    },
    SetModel {
        thread_id: String,
        harness: HarnessKind,
        model: String,
    },
    SetEffort {
        thread_id: String,
        effort: EffortLevel,
    },
    /// Starts a turn, or queues the prompt while the thread is busy.
    SendPrompt {
        thread_id: String,
        text: String,
        /// Edits an earlier prompt: the thread rolls back to just before user message
        /// `replaces` (dropping it and everything after) and runs `text` there instead. The
        /// thread must be idle, and the assistant turn before it a `rewind_point` (or none,
        /// for the first prompt).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<String>,
        /// Images sent with the prompt, which may then have no text.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<NewAttachment>,
        /// While a turn runs, sends the prompt into it (see [`QueuedPrompt::steering`])
        /// instead of queueing it for after.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        steer: bool,
    },
    /// Sends a queued prompt into the running turn now (see [`QueuedPrompt::steering`]).
    SteerQueued {
        thread_id: String,
        prompt_id: String,
    },
    /// Drops a queued prompt before it runs, or takes a steering one back before the agent
    /// reads it (too late, it stays and a notice says so).
    RemoveQueued {
        thread_id: String,
        prompt_id: String,
    },
    /// Stops the thread's running turn, keeping what it streamed so far, and drops its queued
    /// and steering prompts so none starts in its place (the client takes their text back). Nothing
    /// happens when no turn is running.
    InterruptTurn {
        thread_id: String,
    },
    /// Allows, this once, or declines tool call `call_id`, which is [`ToolState::Waiting`].
    /// The first answer counts.
    RespondPermission {
        thread_id: String,
        call_id: String,
        allow: bool,
    },
    /// Forks a thread into a new one with the client-chosen id `new_thread_id`.
    ForkThread {
        source_thread_id: String,
        new_thread_id: String,
        title: Option<String>,
        /// Forks from right after this message's turn (a user message's turn is its reply,
        /// which must be a `rewind_point`) instead of from the latest one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_message: Option<String>,
    },
    /// Replaces the conversation the idle thread's agent remembers with a summary of it,
    /// written with `instructions` in mind. The thread still shows every message. A
    /// streaming system message stands for it while it runs; `InterruptTurn` stops it.
    CompactThread {
        thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    /// Rolls the thread back, in place, to right after message `message_id`'s turn: the
    /// messages after it go, and the thread continues from there. The turn must be a
    /// `rewind_point` and the thread idle. The dropped session stays in Nanocode's store.
    RollbackThread {
        thread_id: String,
        message_id: String,
    },
    /// Sets a thread's title. The thread keeps it: its first prompt no longer names it.
    RenameThread {
        thread_id: String,
        title: String,
    },
    CloseThread {
        thread_id: String,
    },
    /// The user viewed the thread: its replies so far are read.
    MarkSeen {
        thread_id: String,
    },
    /// Archives the threads, or restores them from the archive.
    ArchiveThreads {
        thread_ids: Vec<String>,
        archived: bool,
    },
    /// Asks for the files and folders of a workspace that best match `query` (all of them for
    /// an empty one). The answer is a `FilesFound` for this client alone.
    SearchFiles {
        workspace: String,
        query: String,
    },
    /// Asks for an image's bytes: one sent with a prompt, or one a reply shows. The answer
    /// is an `ImageLoaded` for this client alone.
    FetchImage {
        thread_id: String,
        source: ImageSource,
    },
    /// Asks what fills the thread's context. The answer is a `ContextInspected` for this
    /// client alone.
    InspectContext {
        thread_id: String,
    },
    /// Asks for the UTF-8 contents of a Markdown file (`.md`, `.markdown`, `.mdx`), up to
    /// [`MAX_MARKDOWN_FILE_BYTES`]. The answer is a `MarkdownFileLoaded` for this client alone.
    ReadMarkdownFile {
        /// Base directory for relative paths (the active workspace or the currently open
        /// document's directory).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        path: String,
    },
    /// Loads full artifact state and subscribes this client to `ArtifactUpdated` for it.
    GetArtifact {
        artifact_id: String,
    },
    /// Unsubscribes this client from full `ArtifactUpdated` events for `artifact_id`.
    CloseArtifact {
        artifact_id: String,
    },
    /// Creates an artifact with the client-chosen UUIDv7 `id`, bound to `thread_id`.
    /// When `storage` is `Repo { path }` and the file already exists on disk, set `attach: true`
    /// to track the existing file without overwriting it.
    CreateArtifact {
        id: String,
        thread_id: String,
        title: String,
        content: String,
        storage: ArtifactStorage,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        attach: bool,
    },
    /// Recreates a missing `Repo` artifact's file on disk from its last cached copy.
    RecreateArtifactFile {
        artifact_id: String,
    },
    /// Replaces an artifact's body (and optionally title), guarded by `base_revision`.
    UpdateArtifact {
        artifact_id: String,
        base_revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        content: String,
    },
    /// Atomically toggles a single GFM task checkbox, verifying `base_revision` and `expected`.
    ToggleArtifactTask {
        artifact_id: String,
        base_revision: u64,
        marker_offset: usize,
        expected: TaskState,
        next: TaskState,
    },
    /// Moves an artifact between `Global` and `Repo { path }` without changing its ID or comments.
    SetArtifactStorage {
        artifact_id: String,
        storage: ArtifactStorage,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        overwrite: bool,
    },
    /// Removes an artifact's metadata; for `Repo` artifacts, leaves the git file untouched unless
    /// `delete_file` is true.
    DeleteArtifact {
        artifact_id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        delete_file: bool,
    },
    /// Creates a new comment thread with client-chosen UUIDv7 `comment_id` and `message_id`.
    AddArtifactComment {
        artifact_id: String,
        comment_id: String,
        message_id: String,
        anchor: CommentAnchor,
        body: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        send_now: bool,
        /// Fallback target thread when `send_now` is true and the artifact is detached.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_thread_id: Option<String>,
    },
    /// Appends a reply with client-chosen UUIDv7 `message_id` to an existing comment thread.
    ReplyArtifactComment {
        artifact_id: String,
        comment_id: String,
        message_id: String,
        body: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        send_now: bool,
        /// Fallback target thread when `send_now` is true and the artifact is detached.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_thread_id: Option<String>,
    },
    /// Marks a comment thread resolved or reopened.
    ResolveArtifactComment {
        artifact_id: String,
        comment_id: String,
        resolved: bool,
    },
    /// Dispatches unsent user comment messages (empty `message_ids` = all unsent on this artifact)
    /// to the owning thread, or `target_thread_id` when detached or explicitly chosen.
    SendArtifactComments {
        artifact_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        message_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_thread_id: Option<String>,
    },
    /// Enables, updates, or revokes read-only Tailscale Serve sharing for `artifact_id`.
    SetArtifactSharing {
        artifact_id: String,
        enabled: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_comments: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    StateSnapshot {
        threads: Vec<ThreadSnapshot>,
        workspaces: Vec<WorkspaceSummary>,
        models: Vec<ModelEntry>,
        /// The usage limits armadad knows, one per harness.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        usage: Vec<UsageLimits>,
        /// Summaries of all known artifacts across workspaces.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        artifacts: Vec<ArtifactSummary>,
    },
    /// The models clients pick from changed.
    ModelsUpdated {
        models: Vec<ModelEntry>,
    },
    /// A harness's subscription usage limits, freshly fetched.
    UsageUpdated {
        usage: UsageLimits,
    },
    /// A workspace was opened, or its skills changed.
    WorkspaceUpdated {
        workspace: WorkspaceSummary,
    },
    /// The answer to this client's `OpenWorkspace`, after the workspace's
    /// `WorkspaceUpdated`: `requested` is the path as sent, and `path` the workspace opened,
    /// or `None` when it couldn't be (an `Error` says why).
    WorkspaceOpened {
        requested: String,
        path: Option<String>,
    },
    ThreadUpdated {
        thread: ThreadSnapshot,
    },
    ThreadClosed {
        thread_id: String,
    },
    /// A thread was archived or restored, or viewed (`MarkSeen`).
    ThreadMarked {
        thread_id: String,
        archived: bool,
        seen_at: Option<u64>,
    },
    /// A thread's model call reported how many tokens its context holds now.
    ContextUpdated {
        thread_id: String,
        tokens: u64,
    },
    /// One of the thread's subagents started or changed.
    SubagentUpdated {
        thread_id: String,
        subagent: Subagent,
    },
    /// A thread's queued prompts changed.
    QueueUpdated {
        thread_id: String,
        queued: Vec<QueuedPrompt>,
    },
    /// A turn's changes were counted, for the message that ended it.
    TurnCounted {
        thread_id: String,
        message_id: String,
        changes: TurnChanges,
    },
    /// How fast the running turn has been so far, for the reply it writes: sent when it first
    /// shows something, and after each model call.
    TurnTimed {
        thread_id: String,
        message_id: String,
        speed: TurnSpeed,
    },
    /// Streamed answer text for a message; apply with [`ChatMessage::push_text`].
    Delta {
        thread_id: String,
        message_id: String,
        text: String,
    },
    /// Streamed reasoning for a message; apply with [`ChatMessage::push_reasoning`].
    ReasoningDelta {
        thread_id: String,
        message_id: String,
        text: String,
    },
    /// A new or changed part (usually a tool call); apply with [`ChatMessage::set_part`].
    PartUpdated {
        thread_id: String,
        message_id: String,
        index: usize,
        part: MessagePart,
    },
    Notice {
        thread_id: Option<String>,
        text: String,
    },
    /// The answer to `SearchFiles`: paths relative to the workspace, best first, at most
    /// [`MAX_FOUND_FILES`]. A folder's ends in `/`.
    FilesFound {
        workspace: String,
        query: String,
        files: Vec<String>,
    },
    /// The answer to `ListBranches`: the latest commit's first.
    BranchesListed {
        workspace: String,
        branches: Vec<Branch>,
    },
    /// The answer to `FetchImage`: the image's type and bytes (base64), or why there are none.
    ImageLoaded {
        thread_id: String,
        source: ImageSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The answer to `InspectContext`.
    ContextInspected {
        thread_id: String,
        report: ContextReport,
    },
    /// The answer to `ReadMarkdownFile`: the resolved path and UTF-8 Markdown content, or why
    /// it couldn't be read.
    MarkdownFileLoaded {
        /// The `path` as sent in `ReadMarkdownFile`, so the client matches it to its open request.
        requested: String,
        /// The resolved path on armadad's machine, once found.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        /// If this canonical file is already tracked as a repo artifact, its artifact ID so
        /// symlinked or case-variant links open directly in full artifact mode.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The answer to `GetArtifact` for the requesting client alone.
    ArtifactLoaded {
        artifact_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact: Option<ArtifactSnapshot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Lightweight summary broadcast to all clients when an artifact is created or changed.
    ArtifactSummaryUpdated {
        summary: ArtifactSummary,
    },
    /// Full snapshot sent only to clients subscribed to this artifact.
    ArtifactUpdated {
        artifact: ArtifactSnapshot,
    },
    /// Sent to the writing client when `base_revision` or task marker state is stale.
    ArtifactConflict {
        artifact: ArtifactSnapshot,
        message: String,
    },
    /// Broadcast to all clients when an artifact is deleted.
    ArtifactDeleted {
        artifact_id: String,
    },
    /// The answer to `Ping`.
    Pong {
        seq: u64,
    },
    Error {
        thread_id: Option<String>,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_turn_counts_keep_their_visibility_without_recorded_paths() {
        let mut msg = ChatMessage::new("m".into(), MessageRole::Assistant, String::new());
        let old = r#"{"added":4198,"removed":1678,"shared":true}"#;
        msg.changes = Some(serde_json::from_str(old).unwrap());
        assert!(msg.changes.as_ref().unwrap().paths.is_empty());
        assert_eq!(msg.attributed_lines(), None);
        msg.changes = Some(serde_json::from_str(r#"{"added":2,"removed":0}"#).unwrap());
        assert_eq!(
            msg.attributed_lines(),
            Some(LineChanges {
                added: 2,
                removed: 0
            })
        );
    }

    #[test]
    fn deltas_extend_matching_parts_and_tools_split_them() {
        let mut msg = ChatMessage::new("m".into(), MessageRole::Assistant, String::new());
        msg.streaming = true;
        msg.push_reasoning("think");
        msg.push_reasoning("ing");
        msg.push_text("Hel");
        msg.push_text("lo");
        let tool = MessagePart::Tool(ToolPart {
            call_id: "c".into(),
            tool: "Bash".into(),
            kind: ToolKind::Shell,
            title: "Shell".into(),
            subject: "ls".into(),
            state: ToolState::Running,
            duration_ms: None,
            output: None,
            approval: None,
            artifact_id: None,
        });
        assert!(msg.set_part(2, tool.clone()));
        assert!(!msg.set_part(4, tool));
        msg.push_text("!");
        assert_eq!(msg.content, "Hello!");
        assert_eq!(msg.parts.len(), 4);
        assert_eq!(
            msg.parts[0],
            MessagePart::Reasoning {
                text: "thinking".into()
            }
        );
        assert_eq!(
            msg.parts[1],
            MessagePart::Text {
                text: "Hello".into()
            }
        );
        assert_eq!(msg.parts[3], MessagePart::Text { text: "!".into() });
    }

    #[test]
    fn last_activity_is_the_latest_creation_message_or_turn_end() {
        let message = |sent_at, duration_ms| ChatMessage {
            sent_at,
            duration_ms,
            ..ChatMessage::new("m".into(), MessageRole::Assistant, String::new())
        };
        let mut thread = ThreadSnapshot {
            id: "t".into(),
            title: "T".into(),
            workspace: "/w".into(),
            harness: HarnessKind::Claude,
            model: String::new(),
            effort: EffortLevel::Medium,
            nanocode_session_id: None,
            status: ThreadStatus::Idle,
            messages: Vec::new(),
            queued: Vec::new(),
            created_at: None,
            context_tokens: None,
            archived: false,
            seen_at: None,
            subagents: Vec::new(),
            parent: None,
        };
        assert_eq!(thread.last_activity(), None);
        thread.created_at = Some(1_000);
        assert_eq!(thread.last_activity(), Some(1_000));
        // A turn that started at 1 100 and ran 45.9 s ended at 1 145.
        thread.messages = vec![
            message(Some(1_050), None),
            message(Some(1_100), Some(45_900)),
        ];
        assert_eq!(thread.last_activity(), Some(1_145));
        thread.messages.push(message(None, None));
        assert_eq!(thread.last_activity(), Some(1_145));
    }

    #[test]
    fn titles_are_one_clean_line() {
        assert_eq!(
            normalize_title("  Release\n\tprep \u{7} "),
            Some("Release prep".into())
        );
        assert_eq!(normalize_title(" \n\t "), None);
        assert_eq!(
            normalize_title(&"x".repeat(200)).unwrap().len(),
            TITLE_LIMIT
        );

        assert_eq!(
            prompt_title("\n  Fix the flaky build\nand more"),
            Some("Fix the flaky build".into())
        );
        let long = prompt_title(
            "Summarise every open plan in the repository and rank them by how risky they are",
        )
        .unwrap();
        assert!(long.ends_with('…') && long.chars().count() <= PROMPT_TITLE_LIMIT + 1);
        assert_eq!(long, "Summarise every open plan in the repository and…");
        assert_eq!(prompt_title("   \n  "), None);
    }

    #[test]
    fn reset_times_read_as_short_durations() {
        assert_eq!(format_until(100, 200), None);
        assert_eq!(format_until(200, 200), None);
        assert_eq!(format_until(230, 200), Some("<1m".into()));
        assert_eq!(format_until(200 + 14 * 60, 200), Some("14m".into()));
        assert_eq!(
            format_until(200 + 2 * 3600 + 14 * 60, 200),
            Some("2h 14m".into())
        );
        assert_eq!(
            format_until(200 + 3 * 86_400 + 4 * 3600 + 59, 200),
            Some("3d 4h".into())
        );
        assert_eq!(format_until(200 + 4 * 3600 + 30, 200), Some("4h".into()));
        assert_eq!(format_until(200 + 4 * 86_400 + 600, 200), Some("4d".into()));
    }

    #[test]
    fn ids_are_uuids_and_workspaces_have_names() {
        let id = new_id();
        assert!(is_id(&id));
        assert_ne!(id, new_id());
        assert!(!is_id("welcome"));
        assert!(!is_id("67e55044-10b1-426f-9247-bb680e5fe0c8"), "a UUIDv4");
        assert_eq!(workspace_name("/src/armada/"), "armada");
        assert_eq!(workspace_name("/"), "/");
    }

    #[test]
    fn model_provider_defaults_to_native_and_round_trips_openrouter() {
        let old_model = r#"{
            "harness": "codex",
            "id": "gpt-6.3-astra",
            "name": "GPT-6.3 Astra",
            "detail": "thinking low/medium/high",
            "context_window": 500000,
            "efforts": ["low", "medium", "high"],
            "default_effort": "medium"
        }"#;
        let parsed: ModelEntry = serde_json::from_str(old_model).unwrap();
        assert_eq!(parsed.provider, ModelProvider::Native);

        let openrouter_model = ModelEntry {
            provider: ModelProvider::OpenRouter,
            id: "openai/gpt-6.3-astra".into(),
            ..parsed
        };
        let encoded = serde_json::to_string(&openrouter_model).unwrap();
        assert!(encoded.contains(r#""provider":"openrouter""#));
        assert_eq!(
            serde_json::from_str::<ModelEntry>(&encoded).unwrap(),
            openrouter_model
        );

        let old_usage = r#"{
            "harness": "codex",
            "windows": [],
            "fetched_at": 123
        }"#;
        let parsed_usage: UsageLimits = serde_json::from_str(old_usage).unwrap();
        assert_eq!(parsed_usage.provider, ModelProvider::Native);

        let openrouter_usage = UsageLimits {
            provider: ModelProvider::OpenRouter,
            ..parsed_usage
        };
        let encoded = serde_json::to_string(&openrouter_usage).unwrap();
        assert!(encoded.contains(r#""provider":"openrouter""#));
        assert_eq!(
            serde_json::from_str::<UsageLimits>(&encoded).unwrap(),
            openrouter_usage
        );
    }
}
