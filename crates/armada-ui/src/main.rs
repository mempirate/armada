#![forbid(unsafe_code)]

mod accent;
mod artifact_comments;
mod context;
mod demo;
mod diagrams;
mod doc_viewer;
mod fuzzy;
mod glyph;
mod images;
mod mentions;
mod palette;
mod subagents;
mod theme;
mod transcript;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant};

use accent::AccentColor;
use armada_proto::links::{ARTIFACT_SCHEME, THREAD_SCHEME, plain_thread_links};
use armada_proto::{
    ArtifactSnapshot, ArtifactSummary, ChatMessage, ClientRequest, DEFAULT_DAEMON_ADDR, EffortLevel,
    HarnessKind, ImageSource, LineChanges, MessageRole, ModelEntry, ModelProvider, ServerEvent,
    ThreadRef, ThreadSnapshot, ThreadStatus, Unstaged, UsageLimits, UsageWindow, WorkspaceSummary,
    format_until, new_id, normalize_title, unix_now, workspace_name,
};
use images::{DraftImage, Pictures, attachment_key, picture_key};
use palette::{ActiveOverlay, COMPOSER_INPUT_KEY, CommandMenuMode, build_overlays, effort_icon};
use rune::{
    App, AppHandle, AppSpec, Chord, Chrome, Color, ColorScheme, Cx, El, KeyEvent, ScrollSpec,
    Spring, TextEdit, Tx, col, el, icon, row, text,
};
use rune_kit::shell::{
    self, PaneMotion, PaneState, RowStatus, Sidebar, SidebarPeek, SidebarRow, SidebarToggle,
    SplitPane, SplitView, Toolbar,
};
use rune_kit::{
    Badge, BadgeVariant, Callout, CalloutVariant, ControlSize, DescriptionList,
    DescriptionListLayout, Divider, IconButton, IconButtonVariant, Kit, ListRow, Progress,
    ProgressCircle, TextArea, Toast, ToastRegion,
};
use theme::{harness_avatar, kit, provider_icon, provider_label};

/// Figtree (variable, upright and italic), Paper Mono (regular, medium, bold), then the
/// opencode theme's Inter and IBM Plex Mono.
const UI_FONTS: &[&[u8]] = &[
    include_bytes!("../assets/fonts/Figtree.ttf"),
    include_bytes!("../assets/fonts/Figtree-Italic.ttf"),
    include_bytes!("../assets/fonts/PaperMono-Regular.ttf"),
    include_bytes!("../assets/fonts/PaperMono-Medium.ttf"),
    include_bytes!("../assets/fonts/PaperMono-Bold.ttf"),
    rune_theme_opencode::FONTS[0],
    rune_theme_opencode::FONTS[1],
    rune_theme_opencode::FONTS[2],
];

/// (sans, mono). Inter covers what Figtree lacks, such as Greek and Cyrillic.
const UI_FAMILIES: (&str, &str) = ("Figtree, Inter", "Paper Mono, IBM Plex Mono, ui-monospace");

fn daemon_addr() -> String {
    std::env::var("ARMADA_ADDR").unwrap_or_else(|_| DEFAULT_DAEMON_ADDR.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionState {
    /// Showing demo data (`--scene demo` and tests): nothing is sent anywhere.
    Demo,
    /// Not connected to armadad yet.
    Connecting,
    Connected,
    /// Lost armadad: showing what it last sent until it's back.
    Reconnecting,
}

impl ConnectionState {
    fn label(self) -> &'static str {
        match self {
            ConnectionState::Demo => "demo",
            ConnectionState::Connecting => "connecting",
            ConnectionState::Connected => "armadad",
            ConnectionState::Reconnecting => "reconnecting",
        }
    }

    /// The sidebar connection icon's colour: green when connected, amber while connecting or
    /// reconnecting, muted in demo mode.
    fn icon_color(self, k: &Kit) -> Color {
        match self {
            ConnectionState::Connected => k.c.success.icon,
            ConnectionState::Demo => k.c.icon_faint,
            ConnectionState::Connecting | ConnectionState::Reconnecting => k.c.warning.icon,
        }
    }

    fn icon_glyph(self) -> &'static rune::Icon {
        match self {
            ConnectionState::Connected => glyph::CONNECTED,
            ConnectionState::Connecting | ConnectionState::Reconnecting | ConnectionState::Demo => {
                glyph::DISCONNECTED
            }
        }
    }

    fn status_help(self, addr: &str, rtt: Option<Duration>) -> String {
        match self {
            ConnectionState::Connected => match rtt {
                Some(rtt) => format!("Connected to armadad at {addr} ({} RTT)", format_rtt(rtt)),
                None => format!("Connected to armadad at {addr}"),
            },
            ConnectionState::Connecting => format!("Connecting to armadad at {addr}…"),
            ConnectionState::Reconnecting => {
                format!("Disconnected from armadad at {addr} (reconnecting…)")
            }
            ConnectionState::Demo => format!("Demo mode (armadad at {addr})"),
        }
    }

    fn badge(self) -> BadgeVariant {
        match self {
            ConnectionState::Connected => BadgeVariant::Success,
            ConnectionState::Demo => BadgeVariant::Subtle,
            ConnectionState::Connecting | ConnectionState::Reconnecting => BadgeVariant::Warning,
        }
    }
}

/// The client's view of armadad: everything here is what armadad last sent, plus what the
/// user is doing (drafts, overlays, selection). The client never makes up threads, messages
/// or models; it only asks armadad for changes.
/// Whether keys type into the composer or move between the shown thread's messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Typing in the composer.
    Insert,
    /// Moving between messages with j/k (Esc enters, i leaves): the message the cursor is on.
    Navigate(String),
}

/// An earlier prompt being edited in the composer (`e`): sending it replaces that prompt
/// and everything after it.
pub(crate) struct Editing {
    /// The user message the edit replaces.
    message_id: String,
    /// The draft the composer had before, back if the edit is cancelled.
    stashed: TextEdit,
    stashed_images: Vec<DraftImage>,
}

/// Why the cursor's turn can't be forked or rolled back to (matches armadad's reason).
const UNAVAILABLE_POINT: &str = "Armada can only go back to turns it ran since armadad started, \
     and not to before a switch to another harness.";

/// Where message `at`'s turn ends: the message itself for an answer, a prompt's reply
/// (once it has finished).
fn turn_end(messages: &[ChatMessage], at: usize) -> Option<usize> {
    let end = match messages.get(at)?.role {
        MessageRole::Assistant => Some(at),
        MessageRole::User => (at + 1..messages.len())
            .find(|&i| messages[i].role != MessageRole::System)
            .filter(|&i| messages[i].role == MessageRole::Assistant),
        MessageRole::System | MessageRole::Tool => None,
    };
    end.filter(|&i| !messages[i].streaming)
}

/// Key of the transcript's vertical scroll viewport (assigned by `rune_kit::scroll_bar`).
const TRANSCRIPT_SCROLL_KEY: &str = "transcript-scroll";
/// Within this many points of the bottom, a thread counts as pinned to the bottom (matching
/// Rune's `AT_BOTTOM`).
const TRANSCRIPT_AT_BOTTOM: f32 = 1.0;

/// Tracks `"transcript-scroll"`'s geometry and per-thread saved scroll offsets, so keyboard
/// scrolling glides smoothly via Rune's `Tx::scroll_to_with_hand` and switching threads restores
/// each thread's own position.
#[derive(Clone, Debug, Default)]
struct TranscriptScroll {
    offset: f32,
    max: f32,
    viewport_h: f32,
    aim: Option<f32>,
    /// Thread whose transcript the scroll viewport is currently synced to.
    shown_thread: String,
    /// Saved `y` offset (points) per thread scrolled away from the bottom. Absence means the
    /// thread follows the bottom (`stick_bottom`).
    saved: HashMap<String, f32>,
}

impl TranscriptScroll {
    fn observe(&mut self, thread_id: &str, has_messages: bool, pos: rune::ScrollPos) {
        let prev = self.offset;
        self.offset = pos.offset[1];
        self.max = pos.max[1];
        self.viewport_h = pos.viewport[1];
        if let Some(aim) = self.aim {
            let arrived = (self.offset - aim).abs() < 0.5;
            let external = pos.source != rune::ScrollSource::Direct;
            let away = (self.offset - aim).abs() > (prev - aim).abs() + 0.5;
            if arrived || external || away {
                self.aim = None;
            }
        }
        if thread_id.is_empty() || !has_messages {
            return;
        }
        if self.shown_thread.is_empty() {
            self.shown_thread = thread_id.to_owned();
        }
        if self.shown_thread != thread_id {
            return;
        }
        let y = pos
            .target
            .map_or(self.offset, |t| t[1])
            .clamp(0.0, self.max.max(0.0));
        self.record(thread_id, y);
    }

    fn record(&mut self, thread_id: &str, y: f32) {
        if thread_id.is_empty() {
            return;
        }
        let max = self.max.max(0.0);
        let y = y.clamp(0.0, max);
        if y >= max - TRANSCRIPT_AT_BOTTOM {
            self.saved.remove(thread_id);
        } else {
            self.saved.insert(thread_id.to_owned(), y);
        }
    }

    /// Syncs the transcript viewport to `thread_id` whenever the active thread changed, restoring
    /// its saved scroll offset or pinning it to the bottom when none was saved.
    fn sync_thread(&mut self, thread_id: &str, tx: &mut Tx) {
        if self.shown_thread == thread_id {
            return;
        }
        if !self.shown_thread.is_empty()
            && let Some(aim) = self.aim.take()
        {
            let prev = self.shown_thread.clone();
            self.record(&prev, aim);
        } else {
            self.aim = None;
        }
        self.shown_thread = thread_id.to_owned();
        if thread_id.is_empty() {
            return;
        }
        if let Some(&y) = self.saved.get(thread_id) {
            tx.scroll_to_y(TRANSCRIPT_SCROLL_KEY, y);
        } else {
            tx.scroll_to_bottom_instant(TRANSCRIPT_SCROLL_KEY);
        }
    }

    fn forget(&mut self, thread_id: &str) {
        self.saved.remove(thread_id);
        if self.shown_thread == thread_id {
            self.shown_thread.clear();
        }
    }

    fn retain_threads(&mut self, threads: &[ThreadSnapshot]) {
        self.saved
            .retain(|id, _| threads.iter().any(|t| t.id == *id));
    }

    fn page_step(&self) -> f32 {
        (self.viewport_h * 0.9).max(TRANSCRIPT_SCROLL_STEP)
    }

    fn target(&mut self, delta: f32) -> f32 {
        let base = self.aim.unwrap_or(self.offset);
        let next = (base + delta).clamp(0.0, self.max.max(0.0));
        self.aim = ((next - self.offset).abs() >= 0.5).then_some(next);
        next
    }
}

pub(crate) struct AppState {
    dark: bool,
    /// The accent the user picked ([`AppState::shown_accent`] is the one on screen).
    pub(crate) accent: AccentColor,
    /// Saves a picked accent; `None` in demo scenes and tests.
    pub(crate) save_accent: Option<mpsc::Sender<AccentColor>>,
    pub(crate) mode: Mode,
    /// The earlier prompt the composer is editing, if any.
    pub(crate) editing: Option<Editing>,
    /// The message `r` was pressed on once: a second `r` there rolls back to it.
    pub(crate) confirm_rollback: Option<String>,
    /// The UI zoom (⌘+ / ⌘- / ⌘0), one of [`ZOOM_STEPS`].
    zoom: f32,
    sidebar: PaneState,
    inspector: PaneState,
    /// Workspaces whose sidebar section is collapsed, by path.
    collapsed: HashSet<String>,
    /// Whether the sidebar's "Inactive" and "Archived" sections are open (closed at first).
    show_inactive: bool,
    show_archived: bool,
    pub(crate) threads: Vec<ThreadSnapshot>,
    /// armadad's model catalog; empty until it arrives.
    pub(crate) models: Vec<ModelEntry>,
    pub(crate) workspaces: Vec<WorkspaceSummary>,
    /// Subscription usage limits armadad fetched, one per harness that has them.
    pub(crate) usage: Vec<UsageLimits>,
    /// Summaries of known Markdown artifacts across workspaces.
    pub(crate) artifacts: Vec<ArtifactSummary>,
    /// Where a thread starts when none is selected: the workspace last opened.
    pub(crate) active_workspace: Option<String>,
    pub(crate) selected_thread: String,
    pub(crate) draft: TextEdit,
    /// The images the draft sends.
    pub(crate) draft_images: Vec<DraftImage>,
    /// The `@` reference being typed in the draft.
    pub(crate) mention: Option<mentions::Mention>,
    /// Whether files are being dragged over the window, to drop into the draft.
    drop_hover: bool,
    /// The images the transcript shows, as armadad sent them.
    pub(crate) pictures: Pictures,
    /// Sandboxed off-UI-thread LaTeX math client for Markdown equations.
    pub(crate) math: rune_kit::math::Client,
    pub(crate) overlay: ActiveOverlay,
    /// The diagram viewer's zoom and pan (see [`diagrams::build_viewer`]).
    pub(crate) diagram_zoom: rune_kit::ZoomPan,
    /// The in-window image viewer's zoom and pan (see [`images::build_viewer`]).
    pub(crate) image_zoom: rune_kit::ImageZoom,
    /// Which fenced code/diff block currently shows its copied checkmark (`(msg_id, block_id)`).
    pub(crate) copied_code: Option<(String, u64)>,
    pub(crate) copied_code_state: rune_kit::CopyButtonState,
    transcript_scroll: TranscriptScroll,
    /// Parts the user opened in assistant messages, by message id.
    open_parts: HashMap<String, BTreeSet<usize>>,
    /// The assistant messages of finished turns whose steps the user opened, by id.
    open_steps: HashSet<String>,
    /// The running turns whose steps the user hid, by the id of their first message (see
    /// [`running_turn`]).
    hidden_steps: HashSet<String>,
    /// Whether the lines of subagents at work are folded into their summary.
    fold_working_subagents: bool,
    /// Whether finished subagents show a line each, rather than only their summary.
    show_finished_subagents: bool,
    /// The time now, in Unix seconds: the poll keeps it current while a turn or a subagent
    /// runs.
    now: u64,
    /// The thread whose sidebar row is an inline rename field, and the title typed in it.
    pub(crate) renaming: Option<String>,
    rename_edit: TextEdit,
    pub(crate) connection: ConnectionState,
    pub(crate) daemon_rtt: Option<Duration>,
    daemon_addr: String,
    last_notice: Option<String>,
    /// When Esc was pressed once while a turn ran: a second press within [`STOP_WINDOW`]
    /// stops it.
    stop_armed: Option<Instant>,
    cmd_tx: Option<mpsc::Sender<ClientRequest>>,
    /// A thread this client asked armadad to create or fork: selected once it arrives.
    pending_select: Option<String>,
    /// A workspace this client asked armadad to open, and whether to start a thread there
    /// once it's open.
    pending_workspace: Option<(String, bool)>,
    /// The branches the open branch menu lists, once armadad sent them.
    pub(crate) branches: Option<Vec<armada_proto::Branch>>,
    /// The document currently open in the right-hand split pane (Markdown preview or artifact).
    pub(crate) open_doc: Option<doc_viewer::OpenDoc>,
    /// Horizontal split ratio between thread (left) and document pane (right).
    pub(crate) doc_split_ratio: f32,
    /// When true, the open document fills `main_pane` instead of splitting beside the thread.
    pub(crate) doc_expanded: bool,
    /// Full artifact snapshots only populated by `--scene artifact` / tests when offline.
    pub(crate) demo_artifacts: HashMap<String, ArtifactSnapshot>,
    /// Globally monotonic generation counter for document memo keys (never resets across reopens).
    pub(crate) doc_gen: u64,
    /// Unsaved editor and comment drafts preserved per artifact ID across close/switch.
    pub(crate) artifact_drafts: HashMap<String, doc_viewer::SavedArtifactDraft>,
    /// True when `main_pane` is below the `SplitPane::overlay_below(680.0)` threshold.
    main_pane_narrow: std::cell::Cell<bool>,
}

impl AppState {
    pub(crate) fn new() -> Self {
        Self {
            dark: false,
            accent: AccentColor::default(),
            save_accent: None,
            mode: Mode::Insert,
            editing: None,
            confirm_rollback: None,
            zoom: DEFAULT_ZOOM,
            sidebar: PaneState::new(260.0).range(180.0, 420.0),
            inspector: PaneState::new(296.0).range(230.0, 440.0).collapsed(),
            collapsed: HashSet::new(),
            show_inactive: false,
            show_archived: false,
            threads: Vec::new(),
            models: Vec::new(),
            workspaces: Vec::new(),
            usage: Vec::new(),
            artifacts: Vec::new(),
            active_workspace: None,
            selected_thread: String::new(),
            draft: TextEdit::new(""),
            draft_images: Vec::new(),
            mention: None,
            drop_hover: false,
            pictures: Pictures::default(),
            math: rune_kit::math::Client::default(),
            overlay: ActiveOverlay::None,
            diagram_zoom: rune_kit::ZoomPan::new(),
            image_zoom: rune_kit::ImageZoom::new(),
            copied_code: None,
            copied_code_state: rune_kit::CopyButtonState::new(),
            transcript_scroll: TranscriptScroll::default(),
            open_parts: HashMap::new(),
            open_steps: HashSet::new(),
            hidden_steps: HashSet::new(),
            fold_working_subagents: false,
            show_finished_subagents: false,
            now: unix_now(),
            renaming: None,
            rename_edit: TextEdit::new(""),
            connection: ConnectionState::Connecting,
            daemon_rtt: None,
            daemon_addr: daemon_addr(),
            last_notice: None,
            stop_armed: None,
            cmd_tx: None,
            pending_select: None,
            pending_workspace: None,
            branches: None,
            open_doc: None,
            doc_split_ratio: doc_viewer::DEFAULT_SPLIT_RATIO,
            doc_expanded: false,
            demo_artifacts: HashMap::new(),
            doc_gen: 0,
            artifact_drafts: HashMap::new(),
            main_pane_narrow: std::cell::Cell::new(false),
        }
    }

    pub(crate) fn current_thread(&self) -> Option<&ThreadSnapshot> {
        self.threads
            .iter()
            .find(|t| t.id == self.selected_thread)
            .or_else(|| self.threads.first())
    }

    fn current_thread_mut(&mut self) -> Option<&mut ThreadSnapshot> {
        let idx = self
            .threads
            .iter()
            .position(|t| t.id == self.selected_thread)
            .or_else(|| (!self.threads.is_empty()).then_some(0))?;
        Some(&mut self.threads[idx])
    }

    fn thread_mut(&mut self, id: &str) -> Option<&mut ThreadSnapshot> {
        self.threads.iter_mut().find(|t| t.id == id)
    }

    /// The current thread's harness, model and effort; with no thread, those of armadad's
    /// default model (its first live one). `None` until the catalog arrives.
    pub(crate) fn current_selection(&self) -> Option<(HarnessKind, &str, EffortLevel)> {
        if let Some(t) = self.current_thread() {
            return Some((t.harness, t.model.as_str(), t.effort));
        }
        let default = self
            .models
            .iter()
            .find(|m| m.harness != HarnessKind::LocalEcho)
            .or_else(|| self.models.first())?;
        Some((default.harness, default.id.as_str(), default.default_effort))
    }

    /// The workspace's git label (`<worktree>/<branch>`, omitting worktree in the main
    /// checkout and branch when detached/non-git).
    fn workspace_git_label(&self, path: &str) -> Option<String> {
        let w = self.workspaces.iter().find(|w| w.path == path)?;
        let worktree = w
            .worktree
            .as_deref()
            .filter(|wt| !wt.is_empty() && *wt != "main");
        let branch = w.branch.as_deref().filter(|br| !br.is_empty());
        match (worktree, branch) {
            (Some(wt), Some(br)) => Some(format!("{wt}/{br}")),
            (Some(wt), None) => Some(wt.to_owned()),
            (None, Some(br)) => Some(br.to_owned()),
            (None, None) => None,
        }
    }

    /// `(harness, provider)`'s usage limits, when armadad has fetched any.
    pub(crate) fn usage_for(
        &self,
        harness: HarnessKind,
        provider: ModelProvider,
    ) -> Option<&UsageLimits> {
        self.usage
            .iter()
            .find(|u| u.harness == harness && u.provider == provider && !u.windows.is_empty())
    }

    fn model_entry(&self, harness: HarnessKind, model_id: &str) -> Option<&ModelEntry> {
        self.models
            .iter()
            .find(|m| m.harness == harness && m.id == model_id)
    }

    /// A model's provider from the catalog, defaulting to native when missing.
    pub(crate) fn model_provider(&self, harness: HarnessKind, model_id: &str) -> ModelProvider {
        self.model_entry(harness, model_id)
            .map_or(ModelProvider::Native, |m| m.provider)
    }

    /// A model's name in the catalog, or its id while the catalog hasn't arrived.
    pub(crate) fn model_display_name(&self, harness: HarnessKind, model_id: &str) -> String {
        self.model_entry(harness, model_id)
            .map_or(model_id, |m| m.name.as_str())
            .to_owned()
    }

    pub(crate) fn model_context_window(
        &self,
        harness: HarnessKind,
        model_id: &str,
    ) -> Option<usize> {
        self.model_entry(harness, model_id)
            .map(|m| m.context_window)
            .filter(|&n| n > 0)
    }

    pub(crate) fn supported_efforts(&self, harness: HarnessKind, model_id: &str) -> &[EffortLevel] {
        self.model_entry(harness, model_id)
            .map_or(&[], |m| m.efforts.as_slice())
    }

    pub(crate) fn current_supported_efforts(&self) -> &[EffortLevel] {
        self.current_selection()
            .map_or(&[], |(harness, model_id, _)| {
                self.supported_efforts(harness, model_id)
            })
    }

    pub(crate) fn default_effort(
        &self,
        harness: HarnessKind,
        model_id: &str,
    ) -> Option<EffortLevel> {
        self.model_entry(harness, model_id)
            .map(|m| m.default_effort)
    }

    fn normalize_effort(
        &self,
        harness: HarnessKind,
        model_id: &str,
        effort: EffortLevel,
    ) -> EffortLevel {
        self.model_entry(harness, model_id)
            .map_or(effort, |m| m.normalize_effort(effort))
    }

    /// Sends `req` to armadad. Without a connection, says so and returns false: the client
    /// changes nothing on its own, so the user can retry once armadad is back.
    fn send(&mut self, req: ClientRequest) -> bool {
        if self.connection == ConnectionState::Connected
            && self.cmd_tx.as_ref().is_some_and(|tx| tx.send(req).is_ok())
        {
            return true;
        }
        self.last_notice = Some(match self.connection {
            ConnectionState::Demo => {
                "This is demo data: start armadad and Armada to run threads.".into()
            }
            _ => format!(
                "Not connected to armadad at {}, so nothing was sent. Armada reconnects on its own.",
                self.daemon_addr
            ),
        });
        false
    }

    /// The workspace a new thread starts in: the current thread's, else the one last opened.
    pub(crate) fn new_thread_workspace(&self) -> Option<String> {
        self.current_thread()
            .map(|t| t.workspace.clone())
            .or_else(|| self.active_workspace.clone())
            .or_else(|| self.workspaces.first().map(|w| w.path.clone()))
    }

    /// Asks armadad for a new thread; returns its id.
    fn create_thread(&mut self) -> Option<String> {
        let Some(workspace) = self.new_thread_workspace() else {
            self.last_notice = Some("Open a workspace for the thread first (⌘O).".into());
            return None;
        };
        self.create_thread_in(workspace)
    }

    /// Asks armadad for a new thread in `workspace`, with the current thread's model (or
    /// armadad's default); it's selected once it arrives. Returns its id.
    pub(crate) fn create_thread_in(&mut self, workspace: String) -> Option<String> {
        let (harness, model, effort) = match self.current_thread() {
            Some(t) => (Some(t.harness), Some(t.model.clone()), Some(t.effort)),
            None => (None, None, None),
        };
        let id = new_id();
        let sent = self.send(ClientRequest::CreateThread {
            id: id.clone(),
            workspace,
            title: None,
            harness,
            model,
            effort,
        });
        sent.then(|| {
            if self.main_pane_narrow.get() {
                self.close_doc();
            } else {
                self.doc_expanded = false;
            }
            self.pending_select = Some(id.clone());
            id
        })
    }

    pub(crate) fn fork_current_thread(&mut self) {
        let Some(source_thread_id) = self.current_thread().map(|t| t.id.clone()) else {
            return;
        };
        let id = new_id();
        if self.send(ClientRequest::ForkThread {
            source_thread_id,
            new_thread_id: id.clone(),
            title: None,
            at_message: None,
        }) {
            self.pending_select = Some(id);
        }
    }

    /// Compacts the shown thread's conversation, with `instructions` for the summary, if any.
    pub(crate) fn compact_thread(&mut self, instructions: &str) -> bool {
        let Some(thread_id) = self.current_thread().map(|t| t.id.clone()) else {
            return false;
        };
        if self.turn_running() {
            self.last_notice = Some(BUSY_NOTICE.into());
            return false;
        }
        let instructions = instructions.trim();
        let instructions = (!instructions.is_empty()).then(|| instructions.to_owned());
        self.send(ClientRequest::CompactThread {
            thread_id,
            instructions,
        })
    }

    /// Asks armadad to open the folder at `path` (on its machine) as a workspace; once it's
    /// open it becomes the active one, with a new thread in it if `start_thread`.
    pub(crate) fn open_workspace(&mut self, path: &str, start_thread: bool) {
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        if self.send(ClientRequest::OpenWorkspace {
            path: path.to_owned(),
        }) {
            self.pending_workspace = Some((path.to_owned(), start_thread));
        }
    }

    /// Asks armadad to pull the active workspace's current branch from its remote.
    pub(crate) fn pull_branch(&mut self) {
        let Some(workspace) = self.new_thread_workspace() else {
            self.last_notice = Some("Open a workspace before pulling.".into());
            return;
        };
        if self.send(ClientRequest::PullBranch { workspace }) {
            self.last_notice = Some("Pulling…".into());
        }
    }

    /// Turns a thread's sidebar row into a field holding its title, focused with the title
    /// selected, showing the sidebar and its workspace's threads if they're hidden.
    pub(crate) fn start_rename(&mut self, id: &str) {
        let Some(thread) = self.threads.iter().find(|t| t.id == id) else {
            return;
        };
        // A field focused through its model wins over any `Tx::focus` in the same change.
        self.rename_edit = TextEdit::new(thread.title.clone());
        self.rename_edit.anchor = 0;
        self.rename_edit.focused = true;
        self.collapsed.remove(&thread.workspace);
        self.renaming = Some(id.to_owned());
        self.sidebar.set_open(true);
    }

    /// Ends an inline rename: asks armadad for a changed title that has something visible
    /// (shown at once; armadad echoes it back), or discards it.
    fn finish_rename(&mut self, commit: bool) {
        let Some(id) = self.renaming.take() else {
            return;
        };
        let edit = std::mem::replace(&mut self.rename_edit, TextEdit::new(""));
        let Some(title) = normalize_title(&edit.text).filter(|_| commit) else {
            return;
        };
        if self.threads.iter().all(|t| t.id != id || t.title == title) {
            return;
        }
        let req = ClientRequest::RenameThread {
            thread_id: id.clone(),
            title: title.clone(),
        };
        if self.send(req)
            && let Some(thread) = self.thread_mut(&id)
        {
            thread.title = title;
        }
    }

    /// Opens a link in a message: another thread, a web address in the browser, a file the agent named (a path
    /// in the thread's workspace, maybe with `:42` or `#L42` after it) in its default app.
    /// Something that would run when opened (a script, an app) is shown in Finder instead.
    pub(crate) fn open_link(&mut self, url: &str, tx: &mut Tx) {
        let url = url.trim();
        if let Some(id) = url.strip_prefix(THREAD_SCHEME) {
            if self.threads.iter().any(|t| t.id == id) {
                self.select_thread(id, tx);
            } else {
                self.last_notice = Some("That thread was deleted".into());
            }
            return;
        }
        if let Some(id) = url.strip_prefix(ARTIFACT_SCHEME) {
            if self.artifacts.iter().any(|a| a.id == id) || self.demo_artifacts.contains_key(id) {
                self.open_artifact(id);
            } else {
                self.last_notice = Some("That artifact was deleted".into());
            }
            return;
        }
        let lower = url.to_ascii_lowercase();
        let result = if ["http://", "https://", "mailto:"]
            .iter()
            .any(|scheme| lower.starts_with(scheme))
        {
            tx.open_url(url).map_err(|e| e.to_string())
        } else if lower.starts_with("www.") {
            tx.open_url(&format!("https://{url}"))
                .map_err(|e| e.to_string())
        } else if doc_viewer::is_markdown_link(url) {
            let base = self.new_thread_workspace();
            self.open_markdown_link(base, url, false);
            return;
        } else {
            match self.link_path(url) {
                Some(path) if runs_when_opened(&path) => {
                    tx.reveal_path(&path).map_err(|e| e.to_string())
                }
                Some(path) => tx.open_path(&path).map_err(|e| e.to_string()),
                None => Err("it's not a web address or a file on this machine".into()),
            }
        };
        if let Err(err) = result {
            self.last_notice = Some(format!("Couldn't open {url}: {err}"));
        }
    }

    /// The local file a link names: `file://`, absolute, or relative to the shown thread's
    /// workspace, without a `#fragment` or a trailing `:line` or `:line:column`.
    fn link_path(&self, link: &str) -> Option<PathBuf> {
        let workspace = self.current_thread().map(|t| Path::new(&t.workspace));
        local_link_path(workspace, link)
    }

    /// Shows thread `id`, restoring its remembered scroll position (or pinning it to the bottom)
    /// and marking its replies read.
    pub(crate) fn select_thread(&mut self, id: &str, tx: &mut Tx) {
        let before = self.new_thread_workspace();
        id.clone_into(&mut self.selected_thread);
        if self.main_pane_narrow.get() {
            self.close_doc();
        } else {
            self.doc_expanded = false;
        }
        self.sync_thread_scroll(tx);
        self.mark_seen();
        self.fetch_pictures();
        if self.new_thread_workspace() != before {
            self.refresh_workspace();
        }
    }

    /// Syncs the transcript viewport to `self.selected_thread` if it changed since the last sync.
    pub(crate) fn sync_thread_scroll(&mut self, tx: &mut Tx) {
        self.transcript_scroll
            .sync_thread(&self.selected_thread, tx);
    }

    /// Asks armadad to look at the shown workspace's files again.
    fn refresh_workspace(&mut self) {
        if self.connection == ConnectionState::Connected
            && let Some(path) = self.new_thread_workspace()
        {
            self.send(ClientRequest::RefreshWorkspace { path });
        }
    }

    /// Asks armadad for the images the shown thread shows that the UI doesn't have yet:
    /// its prompts' and the ones its replies name.
    pub(crate) fn fetch_pictures(&mut self) {
        let Some(thread) = self.current_thread() else {
            return;
        };
        let mut wanted = Vec::new();
        let sent = thread.messages.iter().flat_map(|m| &m.attachments);
        let queued = thread.queued.iter().flat_map(|p| &p.attachments);
        for attachment in sent.chain(queued) {
            wanted.push(ImageSource::Attachment {
                id: attachment.id.clone(),
            });
        }
        for msg in &thread.messages {
            if msg.role != MessageRole::Assistant || !msg.content.contains("![") {
                continue;
            }
            let texts = msg.parts.iter().filter_map(|part| match part {
                armada_proto::MessagePart::Text { text } => Some(text.as_str()),
                _ => None,
            });
            let texts: Vec<&str> = if msg.parts.is_empty() {
                vec![msg.content.as_str()]
            } else {
                texts.collect()
            };
            for path in texts.into_iter().flat_map(images::markdown_images) {
                wanted.push(ImageSource::File { path });
            }
        }
        let thread_id = thread.id.clone();
        for source in wanted {
            let key = picture_key(&thread_id, &source);
            if self.pictures.contains(&key) {
                continue;
            }
            let req = ClientRequest::FetchImage {
                thread_id: thread_id.clone(),
                source,
            };
            // Without armadad it's asked for again once connected.
            if self.cmd_tx.as_ref().is_some_and(|tx| tx.send(req).is_ok()) {
                self.pictures.fetching(key);
            }
        }
    }

    /// Adds image `bytes` to the draft, within what one prompt carries.
    pub(crate) fn attach_image(&mut self, name: &str, bytes: Vec<u8>) {
        let Some(mime) = armada_proto::image_mime(&bytes) else {
            self.last_notice = Some(format!("{name} isn't a PNG, JPEG, GIF or WebP image"));
            return;
        };
        if self.draft_images.len() >= armada_proto::MAX_IMAGES {
            let max = armada_proto::MAX_IMAGES;
            self.last_notice = Some(format!("A prompt can carry at most {max} images"));
            return;
        }
        let total: usize = self
            .draft_images
            .iter()
            .filter_map(|d| d.upload.as_ref().map(|b| b.len()))
            .sum();
        if total + bytes.len() > armada_proto::MAX_PROMPT_IMAGE_BYTES {
            let mib = armada_proto::MAX_PROMPT_IMAGE_BYTES / (1024 * 1024);
            self.last_notice = Some(format!(
                "A prompt's images can be at most {mib} MiB together"
            ));
            return;
        }
        let bytes: Arc<[u8]> = bytes.into();
        let attachment = armada_proto::Attachment {
            id: new_id(),
            name: name.to_owned(),
            mime: mime.to_owned(),
        };
        self.pictures.load(
            attachment_key(&attachment.id),
            Arc::clone(&bytes),
            mime.to_owned(),
        );
        self.draft_images.push(DraftImage {
            attachment,
            upload: Some(bytes),
        });
    }

    /// Adds the images among `paths` to the draft; returns the other paths.
    pub(crate) fn attach_files<'a>(&mut self, paths: &'a [PathBuf]) -> Vec<&'a Path> {
        let mut rest = Vec::new();
        for path in paths {
            match images::read_image_file(path) {
                Some(Ok(bytes)) => {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("image");
                    self.attach_image(name, bytes);
                }
                Some(Err(why)) => self.last_notice = Some(format!("Couldn't attach {why}")),
                None => rest.push(path.as_path()),
            }
        }
        rest
    }

    /// A paste into the composer: an image (or image files) joins the draft's images, and
    /// other pasted files go in as their paths. Returns whether it took the paste.
    pub(crate) fn paste_into_composer(&mut self, content: &rune::ClipboardContent) -> bool {
        if let Some(image) = content.image() {
            self.attach_image("Pasted image.png", image.png().to_vec());
            return true;
        }
        let files = content.files();
        if files.is_empty() {
            return false;
        }
        let rest = self.attach_files(files);
        if rest.len() == files.len() {
            return false;
        }
        if !rest.is_empty() {
            let paths: Vec<String> = rest.iter().map(|p| p.display().to_string()).collect();
            self.draft.insert(&paths.join(" "));
        }
        true
    }

    /// Files dropped on the window: images join the draft's, and other files go in as paths.
    pub(crate) fn drop_files(&mut self, paths: &[PathBuf], tx: &mut Tx) {
        self.drop_hover = false;
        let rest = self.attach_files(paths);
        if !rest.is_empty() {
            let paths: Vec<String> = rest.iter().map(|p| p.display().to_string()).collect();
            let text = paths.join(" ");
            let draft = mentions::prompt_of(&self.draft);
            let draft = draft.trim_end();
            self.draft = mentions::draft_of(&if draft.is_empty() {
                text
            } else {
                format!("{draft} {text}")
            });
        }
        self.focus_composer(tx);
    }

    /// Takes image `id` out of the draft.
    pub(crate) fn remove_draft_image(&mut self, id: &str) {
        self.draft_images.retain(|d| d.attachment.id != id);
    }

    /// Opens image `src` of a reply in the shown thread inside the in-window viewer.
    pub(crate) fn open_reply_image(&mut self, src: &str, tx: &mut Tx) {
        let Some(thread_id) = self.current_thread().map(|t| t.id.clone()) else {
            return;
        };
        let source = ImageSource::File {
            path: src.to_owned(),
        };
        let title = Path::new(src)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(src)
            .to_owned();
        self.open_picture(picture_key(&thread_id, &source), title, tx);
    }

    /// Expands picture `key` inside the in-window image viewer.
    pub(crate) fn open_picture(&mut self, key: images::PictureKey, title: String, tx: &mut Tx) {
        self.overlay = ActiveOverlay::Image { key, title };
        self.image_zoom.reset();
        tx.focus(rune_kit::image_zoom::KEY, false);
    }

    /// Marks fenced code/diff block `block_id` in `msg_id` as copied so its button shows a
    /// checkmark briefly.
    pub(crate) fn note_code_copied(&mut self, msg_id: String, block_id: u64, tx: &mut Tx) {
        self.copied_code = Some((msg_id, block_id));
        self.copied_code_state
            .trigger_tx(rune_kit::CopyButton::DEFAULT_DURATION, tx);
    }

    /// Tells armadad the shown thread's replies are read, when it has an unread one.
    pub(crate) fn mark_seen(&mut self) {
        let Some(thread) = self.current_thread().filter(|t| t.unread()) else {
            return;
        };
        let seen = thread.replied_at().unwrap_or(0).max(unix_now());
        let thread_id = thread.id.clone();
        if self.send(ClientRequest::MarkSeen {
            thread_id: thread_id.clone(),
        }) && let Some(thread) = self.thread_mut(&thread_id)
        {
            thread.seen_at = Some(seen);
        }
    }

    /// Allows or declines tool call `call_id`, which waits for that.
    pub(crate) fn respond_permission(&mut self, call_id: &str, allow: bool) {
        let asks = |thread: &&ThreadSnapshot| {
            let mut waiting = thread.messages.last().into_iter().flat_map(|m| m.waiting());
            waiting.any(|call| call.call_id == call_id)
        };
        let Some(thread) = self.threads.iter().find(asks) else {
            return;
        };
        let thread_id = thread.id.clone();
        self.send(ClientRequest::RespondPermission {
            thread_id,
            call_id: call_id.to_owned(),
            allow,
        });
    }

    /// Archives the threads `ids`, or restores them.
    fn archive_threads(&mut self, ids: Vec<String>, archived: bool) {
        if ids.is_empty() {
            return;
        }
        let req = ClientRequest::ArchiveThreads {
            thread_ids: ids.clone(),
            archived,
        };
        if self.send(req) {
            for id in &ids {
                if let Some(thread) = self.thread_mut(id) {
                    thread.archived = archived;
                }
            }
        }
    }

    /// Shows the next thread, after the shown one, that waits on the user.
    fn show_next_waiting(&mut self, tx: &mut Tx) {
        let at = self
            .threads
            .iter()
            .position(|t| t.id == self.selected_thread)
            .map_or(0, |i| i + 1);
        let n = self.threads.len();
        let next = (0..n)
            .map(|i| &self.threads[(at + i) % n])
            .find(|t| needs_you(t))
            .map(|t| t.id.clone());
        if let Some(id) = next {
            self.select_thread(&id, tx);
        }
    }

    fn close_thread(&mut self, id: &str, tx: &mut Tx) {
        if self.send(ClientRequest::CloseThread {
            thread_id: id.to_owned(),
        }) {
            self.remove_thread(id);
            self.sync_thread_scroll(tx);
        }
    }

    /// Removes a thread locally, moving the selection off it. Returns whether it was present.
    fn remove_thread(&mut self, id: &str) -> bool {
        let before = self.threads.len();
        self.threads.retain(|t| t.id != id);
        self.transcript_scroll.forget(id);
        if self.renaming.as_deref() == Some(id) {
            self.renaming = None;
        }
        if self.selected_thread == id {
            self.selected_thread = self
                .threads
                .first()
                .map(|t| t.id.clone())
                .unwrap_or_default();
        }
        self.threads.len() != before
    }

    pub(crate) fn set_model(&mut self, harness: HarnessKind, model: String) {
        if !harness.is_enabled() {
            return;
        }
        let Some((thread_id, cur_effort)) = self.current_thread().map(|t| (t.id.clone(), t.effort))
        else {
            return;
        };
        let next_effort = self.normalize_effort(harness, &model, cur_effort);
        let req = ClientRequest::SetModel {
            thread_id,
            harness,
            model: model.clone(),
        };
        if self.send(req)
            && let Some(thread) = self.current_thread_mut()
        {
            thread.harness = harness;
            thread.model = model;
            thread.effort = next_effort;
        }
    }

    pub(crate) fn set_effort(&mut self, effort: EffortLevel) {
        let Some((thread_id, harness, model)) = self
            .current_thread()
            .map(|t| (t.id.clone(), t.harness, t.model.clone()))
        else {
            return;
        };
        let effort = self.normalize_effort(harness, &model, effort);
        if self.send(ClientRequest::SetEffort { thread_id, effort })
            && let Some(thread) = self.current_thread_mut()
        {
            thread.effort = effort;
        }
    }

    /// Enter: sends the draft to the current thread (starting one if there's none). armadad
    /// runs it now, or sends it into the running turn, which the agent reads at its next
    /// step. Without armadad the draft stays put.
    fn submit_prompt(&mut self) {
        self.send_draft(true);
    }

    /// Tab while a turn runs: queues the draft to run after it instead.
    fn queue_prompt(&mut self) -> bool {
        let has_draft = !self.draft.text.trim().is_empty() || !self.draft_images.is_empty();
        if !self.turn_running() || !has_draft || self.editing.is_some() {
            return false;
        }
        self.send_draft(false);
        true
    }

    fn send_draft(&mut self, steer: bool) {
        let text = mentions::prompt_of(&self.draft).trim().to_owned();
        if text.is_empty() && self.draft_images.is_empty() {
            return;
        }
        // Typed out rather than picked from the menu, which opens on a lone "/".
        if let Some(instructions) = text.strip_prefix("/compact")
            && (instructions.is_empty() || instructions.starts_with(char::is_whitespace))
        {
            if self.compact_thread(instructions) {
                self.draft = TextEdit::new("");
                self.draft.focused = true;
                self.last_notice = None;
            }
            return;
        }
        let thread_id = match self.current_thread() {
            Some(thread) => thread.id.clone(),
            // armadad handles a client's requests in order, so the prompt finds the thread.
            None => match self.create_thread() {
                Some(id) => id,
                None => return,
            },
        };
        // An edit of a prompt in this thread replaces it; one left in another thread is moot.
        let replaces = self
            .editing
            .as_ref()
            .map(|e| e.message_id.clone())
            .filter(|id| {
                self.current_thread()
                    .is_some_and(|t| t.messages.iter().any(|m| &m.id == id))
            });
        if replaces.is_some() && self.turn_running() {
            self.last_notice = Some(BUSY_NOTICE.into());
            return;
        }
        let attachments = self
            .draft_images
            .iter()
            .map(|image| match &image.upload {
                Some(bytes) => armada_proto::NewAttachment::Upload {
                    id: image.attachment.id.clone(),
                    name: image.attachment.name.clone(),
                    data: armada_proto::b64::encode(bytes),
                },
                None => armada_proto::NewAttachment::Keep {
                    attachment: image.attachment.clone(),
                },
            })
            .collect();
        if !self.send(ClientRequest::SendPrompt {
            thread_id,
            text,
            replaces,
            attachments,
            steer,
        }) {
            return;
        }
        self.editing = None;
        self.draft = TextEdit::new("");
        self.draft_images.clear();
        self.draft.focused = true;
        // A new turn retires the last notice.
        self.last_notice = None;
    }

    /// Takes a prompt back out of the current thread's queue.
    pub(crate) fn remove_queued(&mut self, thread_id: &str, prompt_id: &str) -> bool {
        let req = ClientRequest::RemoveQueued {
            thread_id: thread_id.to_owned(),
            prompt_id: prompt_id.to_owned(),
        };
        if !self.send(req) {
            return false;
        }
        if let Some(thread) = self.thread_mut(thread_id) {
            thread.queued.retain(|p| p.id != prompt_id);
        }
        true
    }

    /// Sends a queued prompt into the running turn now, as Enter would have.
    pub(crate) fn steer_queued(&mut self, thread_id: &str, prompt_id: &str) {
        let req = ClientRequest::SteerQueued {
            thread_id: thread_id.to_owned(),
            prompt_id: prompt_id.to_owned(),
        };
        self.send(req);
    }

    /// ↑ in an empty composer takes the last queued prompt back into it to edit, as in Amp.
    /// One sent into the running turn stays: the agent may have read it already.
    fn recall_queued(&mut self) -> bool {
        if !self.draft.text.is_empty() || !self.draft_images.is_empty() {
            return false;
        }
        let Some((thread_id, prompt)) = self.current_thread().and_then(|t| {
            let last = t
                .queued
                .iter()
                .rev()
                .find(|p| !p.steering && p.from.is_none())?;
            Some((t.id.clone(), last.clone()))
        }) else {
            return false;
        };
        if self.remove_queued(&thread_id, &prompt.id) {
            self.draft_images = prompt
                .attachments
                .into_iter()
                .map(DraftImage::kept)
                .collect();
            self.draft = mentions::draft_of(&prompt.text);
            self.draft.focused = true;
        }
        true
    }

    /// Applies `update` to a streamed message; returns whether it changed one the view shows.
    fn update_message(
        &mut self,
        thread_id: &str,
        message_id: &str,
        update: impl FnOnce(&mut ChatMessage) -> bool,
    ) -> bool {
        // Only the selected thread shows message content.
        let shown = self.current_thread().is_some_and(|t| t.id == thread_id);
        let msg = self
            .threads
            .iter_mut()
            .find(|t| t.id == thread_id)
            .and_then(|t| t.messages.iter_mut().rev().find(|m| m.id == message_id));
        msg.is_some_and(update) && shown
    }

    /// Esc outside the pickers and the rename field: stops a running turn, else leaves the
    /// composer for the messages, the cursor on the last one (the draft stays). Returns
    /// whether it did anything.
    fn escape(&mut self, tx: &mut Tx) -> bool {
        if !matches!(self.overlay, ActiveOverlay::None) || self.renaming.is_some() {
            return false;
        }
        if self.dismiss_mention() {
            return true;
        }
        if self.escape_doc(tx) {
            return true;
        }
        if self.open_doc.is_some() && self.doc_expanded && !self.editing_artifact() {
            self.close_doc();
            return true;
        }
        if self.turn_running() {
            // One press is easy to make by accident: it takes two to stop the turn.
            if self
                .stop_armed
                .take()
                .is_some_and(|at| at.elapsed() < STOP_WINDOW)
            {
                return self.interrupt();
            }
            self.stop_armed = Some(Instant::now());
            return true;
        }
        self.stop_armed = None;
        if self.editing.is_some() {
            self.cancel_edit();
            return true;
        }
        if matches!(self.mode, Mode::Navigate(_)) {
            self.confirm_rollback = None;
            return true;
        }
        let Some(last) = self.navigable_ids().last().map(|id| id.to_string()) else {
            return false;
        };
        self.navigate_to(last, tx);
        tx.blur();
        true
    }

    /// Stops the shown thread's running turn. Its queued prompts come back into the
    /// composer, after the draft, so nothing runs that the user didn't see start.
    fn interrupt(&mut self) -> bool {
        let Some(thread_id) = self.current_thread().map(|t| t.id.clone()) else {
            return false;
        };
        let req = ClientRequest::InterruptTurn {
            thread_id: thread_id.clone(),
        };
        if !self.send(req) {
            return false;
        }
        // Messages from other threads are dropped; armadad says so.
        let mut queued: Vec<armada_proto::QueuedPrompt> = self
            .thread_mut(&thread_id)
            .map(|t| std::mem::take(&mut t.queued))
            .unwrap_or_default();
        queued.retain(|p| p.from.is_none());
        let images = queued.iter().flat_map(|p| p.attachments.iter().cloned());
        self.draft_images.extend(images.map(DraftImage::kept));
        let queued: Vec<String> = queued.into_iter().map(|p| p.text).collect();
        if !queued.is_empty() {
            let draft = mentions::prompt_of(&self.draft);
            let text = std::iter::once(draft.trim_end())
                .filter(|t| !t.is_empty())
                .chain(queued.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join("\n\n");
            let focused = self.draft.focused;
            self.draft = mentions::draft_of(&text);
            self.draft.focused = focused;
        }
        true
    }

    /// The ids of the shown thread's messages the cursor stops on: the user's and the
    /// assistant's, not notices.
    fn navigable_ids(&self) -> Vec<&str> {
        self.current_thread().map_or_else(Vec::new, |t| {
            t.messages
                .iter()
                .filter(|m| matches!(m.role, MessageRole::User | MessageRole::Assistant))
                .map(|m| m.id.as_str())
                .collect()
        })
    }

    /// Puts the cursor on message `id` and glides it to the middle of the transcript.
    fn navigate_to(&mut self, id: String, tx: &mut Tx) {
        self.transcript_scroll.aim = None;
        tx.scroll_center_in("transcript", turn_key(&id));
        self.mode = Mode::Navigate(id);
    }

    /// Moves typing to the composer, out of navigation.
    fn focus_composer(&mut self, tx: &mut Tx) {
        self.mode = Mode::Insert;
        self.draft.focused = true;
        tx.focus(COMPOSER_INPUT_KEY, false);
    }

    /// A key while navigating; returns whether it was one of the mode's.
    fn navigate_key(&mut self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        let Mode::Navigate(cursor) = &self.mode else {
            return false;
        };
        if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
            return false;
        }
        // A second `r` confirms a rollback; any other key calls it off.
        let confirming = self.confirm_rollback.take();
        let ids = self.navigable_ids();
        let Some(last) = ids.len().checked_sub(1) else {
            return false;
        };
        // A cursor left in another thread (after switching) starts from the end.
        let at = ids.iter().position(|id| id == cursor).unwrap_or(last);
        let to = match &ev.key {
            rune::Key::Down => at.saturating_add(1).min(last),
            rune::Key::Up => at.saturating_sub(1),
            rune::Key::PageUp => {
                self.glide_transcript(-self.transcript_scroll.page_step(), tx);
                return true;
            }
            rune::Key::PageDown => {
                self.glide_transcript(self.transcript_scroll.page_step(), tx);
                return true;
            }
            rune::Key::Text(t) => match t.as_str() {
                "j" => at.saturating_add(1).min(last),
                "k" => at.saturating_sub(1),
                "g" => 0,
                "G" => last,
                "i" => {
                    self.focus_composer(tx);
                    return true;
                }
                "f" => {
                    let id = ids[at].to_owned();
                    self.fork_from(&id, tx);
                    return true;
                }
                "r" => {
                    let id = ids[at].to_owned();
                    self.rollback_to(&id, confirming.as_deref() == Some(id.as_str()));
                    return true;
                }
                "e" => {
                    let id = ids[at].to_owned();
                    self.edit(&id, tx);
                    return true;
                }
                "d" => {
                    let id = ids[at].to_owned();
                    return self.open_message_diagram(&id, tx);
                }
                _ => return false,
            },
            rune::Key::Enter => {
                let id = ids[at].to_owned();
                self.toggle_steps(&id);
                return true;
            }
            _ => return false,
        };
        let id = ids[to].to_owned();
        self.navigate_to(id, tx);
        true
    }

    /// The current thread's messages and where the turn of message `id` ends, if it can be
    /// gone back to (notifying why not otherwise).
    fn rewind_end(&mut self, id: &str) -> Option<(String, usize)> {
        if self.turn_running() {
            self.last_notice = Some(BUSY_NOTICE.into());
            return None;
        }
        let thread = self.current_thread()?;
        let at = thread.messages.iter().position(|m| m.id == id)?;
        let Some(end) = turn_end(&thread.messages, at) else {
            self.last_notice = Some("That message has no finished turn to go back to.".into());
            return None;
        };
        if !thread.messages[end].rewind_point {
            self.last_notice = Some(UNAVAILABLE_POINT.into());
            return None;
        }
        Some((thread.id.clone(), end))
    }

    /// `f`: forks the thread from right after message `id`'s turn into a new thread, which
    /// opens once armadad sends it.
    fn fork_from(&mut self, id: &str, tx: &mut Tx) {
        let Some((thread_id, end)) = self.rewind_end(id) else {
            return;
        };
        let at_message = self.current_thread().map(|t| t.messages[end].id.clone());
        let new_thread_id = new_id();
        if self.send(ClientRequest::ForkThread {
            source_thread_id: thread_id,
            new_thread_id: new_thread_id.clone(),
            title: None,
            at_message,
        }) {
            self.pending_select = Some(new_thread_id);
            self.focus_composer(tx);
        }
    }

    /// `r`: rolls the thread back, in place, to right after message `id`'s turn. The first
    /// press asks (in the status bar); `confirmed` is the second.
    fn rollback_to(&mut self, id: &str, confirmed: bool) {
        let Some((thread_id, end)) = self.rewind_end(id) else {
            return;
        };
        let Some(thread) = self.current_thread() else {
            return;
        };
        if end + 1 == thread.messages.len() {
            self.last_notice = Some("That's already the latest turn.".into());
            return;
        }
        let message_id = thread.messages[end].id.clone();
        if !confirmed {
            self.confirm_rollback = Some(id.to_owned());
            return;
        }
        if self.send(ClientRequest::RollbackThread {
            thread_id,
            message_id: message_id.clone(),
        }) {
            self.mode = Mode::Navigate(message_id);
        }
    }

    /// `e`: puts prompt `id` (or, on an answer, the prompt it answers) in the composer to
    /// edit; sending it replaces that prompt and everything after.
    fn edit(&mut self, id: &str, tx: &mut Tx) {
        if self.turn_running() {
            self.last_notice = Some(BUSY_NOTICE.into());
            return;
        }
        let Some(thread) = self.current_thread() else {
            return;
        };
        let messages = &thread.messages;
        let Some(at) = messages.iter().position(|m| m.id == id) else {
            return;
        };
        let prompt = match messages[at].role {
            MessageRole::User => Some(at),
            _ => messages[..at]
                .iter()
                .rposition(|m| m.role == MessageRole::User),
        };
        let Some(prompt) = prompt else {
            return;
        };
        if messages[prompt].from.is_some() {
            self.last_notice = Some("Another thread sent that, so it can't be edited".into());
            return;
        }
        // It goes back to just before the prompt: the answer before it, or the start.
        let before = messages[..prompt]
            .iter()
            .rposition(|m| m.role == MessageRole::Assistant);
        let reachable = match before {
            Some(end) => messages[end].rewind_point,
            None => !messages[..prompt]
                .iter()
                .any(|m| m.role == MessageRole::User),
        };
        if !reachable {
            self.last_notice = Some(UNAVAILABLE_POINT.into());
            return;
        }
        let (message_id, text, images) = (
            messages[prompt].id.clone(),
            messages[prompt].content.clone(),
            messages[prompt].attachments.clone(),
        );
        let (stashed, stashed_images) = match self.editing.take() {
            // Editing another prompt keeps the draft from before the first edit.
            Some(editing) => (editing.stashed, editing.stashed_images),
            None => (
                std::mem::replace(&mut self.draft, TextEdit::new("")),
                std::mem::take(&mut self.draft_images),
            ),
        };
        self.editing = Some(Editing {
            message_id,
            stashed,
            stashed_images,
        });
        self.draft_images = images.into_iter().map(DraftImage::kept).collect();
        self.draft = mentions::draft_of(&text);
        self.focus_composer(tx);
    }

    /// Esc while editing: the composer gets back the draft it had before.
    fn cancel_edit(&mut self) {
        if let Some(editing) = self.editing.take() {
            let focused = self.draft.focused;
            self.draft = editing.stashed;
            self.draft_images = editing.stashed_images;
            self.draft.focused = focused;
        }
    }

    /// Hides or shows the running turn's steps (Ctrl+O). With no turn running, opens or
    /// folds the latest one's steps. Earlier turns stay, so the transcript above doesn't move.
    fn toggle_latest_steps(&mut self) {
        let latest = self.current_thread().and_then(|t| {
            t.messages
                .iter()
                .rev()
                .find(|m| m.role == MessageRole::Assistant)
        });
        if let Some(id) = latest.map(|m| m.id.clone()) {
            self.toggle_steps(&id);
        }
    }

    /// Opens or folds an assistant message's steps, or hides or shows its whole turn's while
    /// that runs.
    fn toggle_steps(&mut self, message_id: &str) {
        let running = self.current_thread().and_then(|t| {
            let turn = &t.messages[running_turn(&t.messages)?..];
            let of_turn = turn.iter().any(|m| m.id == message_id);
            of_turn.then(|| turn[0].id.clone())
        });
        let (chosen, id) = match running {
            Some(turn) => (&mut self.hidden_steps, turn),
            None => (&mut self.open_steps, message_id.to_owned()),
        };
        if !chosen.remove(&id) {
            chosen.insert(id);
        }
    }

    /// Whether the shown thread has a turn running.
    fn turn_running(&self) -> bool {
        self.current_thread()
            .is_some_and(|t| t.messages.iter().any(|m| m.streaming))
    }

    /// Whether what the shown thread shows includes a running time.
    fn clock_running(&self) -> bool {
        self.turn_running()
            || self
                .current_thread()
                .is_some_and(ThreadSnapshot::subagents_active)
    }

    /// Whether a first Esc is waiting for the second that stops the turn.
    fn stop_hint_shown(&self) -> bool {
        self.turn_running() && self.stop_armed.is_some_and(|at| at.elapsed() < STOP_WINDOW)
    }

    /// Opens or closes a part of an assistant message.
    fn toggle_part(&mut self, message_id: &str, index: usize) {
        if index == transcript::STEPS {
            return self.toggle_steps(message_id);
        }
        let open = self.open_parts.entry(message_id.to_owned()).or_default();
        if !open.remove(&index) {
            open.insert(index);
        }
    }

    /// Applies an armadad event; returns whether anything the view shows changed.
    fn apply_server_event(&mut self, event: ServerEvent) -> bool {
        match event {
            ServerEvent::StateSnapshot {
                threads,
                workspaces,
                models,
                usage,
                artifacts,
            } => {
                self.connection = ConnectionState::Connected;
                self.threads = threads;
                self.workspaces = workspaces;
                self.models = models;
                self.usage = usage;
                self.artifacts = artifacts;
                if let Some(active) = &self.active_workspace
                    && !self.workspaces.iter().any(|w| &w.path == active)
                {
                    self.active_workspace = None;
                }
                if !self.threads.iter().any(|t| t.id == self.selected_thread) {
                    self.selected_thread = self
                        .threads
                        .first()
                        .map(|t| t.id.clone())
                        .unwrap_or_default();
                }
                self.transcript_scroll.retain_threads(&self.threads);
                self.reload_doc();
                true
            }
            ServerEvent::WorkspaceUpdated { workspace } => {
                let path = workspace.path.clone();
                match self.workspaces.iter_mut().find(|w| w.path == path) {
                    Some(known) => *known = workspace,
                    None => {
                        let at = self.workspaces.partition_point(|w| w.path < path);
                        self.workspaces.insert(at, workspace);
                    }
                }
                true
            }
            ServerEvent::WorkspaceOpened { requested, path } => {
                let Some((_, start_thread)) = self
                    .pending_workspace
                    .take_if(|(asked, _)| *asked == requested)
                else {
                    return false;
                };
                let Some(path) = path else {
                    return false; // the `Error` before this says why
                };
                self.active_workspace = Some(path.clone());
                if start_thread {
                    self.selected_thread.clear();
                    self.create_thread_in(path);
                }
                true
            }
            ServerEvent::ThreadUpdated { thread } => {
                if self.pending_select.as_ref() == Some(&thread.id) {
                    self.pending_select = None;
                    self.selected_thread = thread.id.clone();
                }
                match self.threads.iter_mut().find(|t| t.id == thread.id) {
                    Some(slot) => *slot = thread,
                    None => self.threads.insert(0, thread),
                }
                true
            }
            ServerEvent::ModelsUpdated { models } => {
                let changed = self.models != models;
                self.models = models;
                changed
            }
            ServerEvent::UsageUpdated { usage } => {
                match self
                    .usage
                    .iter_mut()
                    .find(|u| u.harness == usage.harness && u.provider == usage.provider)
                {
                    Some(known) if *known == usage => return false,
                    Some(known) => *known = usage,
                    None => self.usage.push(usage),
                }
                true
            }
            ServerEvent::ThreadClosed { thread_id } => self.remove_thread(&thread_id),
            ServerEvent::FilesFound {
                workspace,
                query,
                files,
            } => self.files_found(&workspace, &query, files),
            ServerEvent::ImageLoaded {
                thread_id,
                source,
                mime,
                data,
                error,
            } => {
                let key = picture_key(&thread_id, &source);
                match data.and_then(|data| armada_proto::b64::decode(&data)) {
                    Some(bytes) => {
                        let mime = mime.unwrap_or_else(|| "image/png".into());
                        self.pictures.load(key, bytes.into(), mime);
                    }
                    None => {
                        let why = error.unwrap_or_else(|| "armadad sent no image".into());
                        self.pictures.fail(key, why);
                    }
                }
                true
            }
            ServerEvent::TurnCounted {
                thread_id,
                message_id,
                changes,
            } => {
                let messages = self.thread_mut(&thread_id).map(|t| &mut t.messages);
                let ended = messages.and_then(|m| m.iter_mut().find(|m| m.id == message_id));
                let known = ended.map(|message| message.changes = Some(changes));
                known.is_some()
            }
            ServerEvent::BranchesListed {
                workspace,
                branches,
            } => {
                let shown = self.new_thread_workspace() == Some(workspace);
                if shown {
                    self.branches = Some(branches);
                }
                shown
            }
            ServerEvent::ContextInspected { thread_id, report } => {
                self.context_inspected(&thread_id, report)
            }
            ServerEvent::MarkdownFileLoaded {
                requested,
                path,
                artifact_id,
                content,
                error,
            } => self.markdown_file_loaded(requested, path, artifact_id, content, error),
            ServerEvent::ArtifactSummaryUpdated { summary } => {
                self.artifact_summary_updated(summary)
            }
            ServerEvent::ArtifactDeleted { artifact_id } => self.artifact_deleted(&artifact_id),
            ServerEvent::ArtifactLoaded {
                artifact_id,
                artifact,
                error,
            } => self.artifact_loaded(artifact_id, artifact, error),
            ServerEvent::ArtifactUpdated { artifact } => self.artifact_updated(artifact),
            ServerEvent::ArtifactConflict { artifact, message } => {
                self.artifact_conflict(artifact, message)
            }
            ServerEvent::Pong { .. } => false,
            ServerEvent::ContextUpdated { thread_id, tokens } => {
                self.refresh_context(&thread_id);
                let shown = self.current_thread().is_some_and(|t| t.id == thread_id);
                match self.thread_mut(&thread_id) {
                    Some(thread) if thread.context_tokens != Some(tokens) => {
                        thread.context_tokens = Some(tokens);
                        shown
                    }
                    _ => false,
                }
            }
            ServerEvent::ThreadMarked {
                thread_id,
                archived,
                seen_at,
            } => match self.thread_mut(&thread_id) {
                Some(thread) => {
                    thread.archived = archived;
                    thread.seen_at = seen_at;
                    true
                }
                None => false,
            },
            ServerEvent::SubagentUpdated {
                thread_id,
                subagent,
            } => {
                let shown = self.current_thread().is_some_and(|t| t.id == thread_id);
                let Some(thread) = self.thread_mut(&thread_id) else {
                    return false;
                };
                match thread.subagents.iter_mut().find(|s| s.id == subagent.id) {
                    Some(known) => *known = subagent,
                    None => thread.subagents.push(subagent),
                }
                shown
            }
            ServerEvent::QueueUpdated { thread_id, queued } => {
                let shown = self.current_thread().is_some_and(|t| t.id == thread_id);
                match self.thread_mut(&thread_id) {
                    Some(thread) => {
                        thread.queued = queued;
                        shown
                    }
                    None => false,
                }
            }
            ServerEvent::TurnTimed {
                thread_id,
                message_id,
                speed,
            } => self.update_message(&thread_id, &message_id, |m| {
                m.speed = Some(speed);
                true
            }),
            ServerEvent::Delta {
                thread_id,
                message_id,
                text,
            } => self.update_message(&thread_id, &message_id, |m| {
                m.push_text(&text);
                true
            }),
            ServerEvent::ReasoningDelta {
                thread_id,
                message_id,
                text,
            } => self.update_message(&thread_id, &message_id, |m| {
                m.push_reasoning(&text);
                true
            }),
            ServerEvent::PartUpdated {
                thread_id,
                message_id,
                index,
                part,
            } => self.update_message(&thread_id, &message_id, |m| m.set_part(index, part)),
            ServerEvent::Notice { text, .. } => {
                self.last_notice = Some(text);
                true
            }
            ServerEvent::Error { message, .. } => {
                self.on_daemon_error_doc(&message);
                self.last_notice = Some(format!("Error: {message}"));
                true
            }
        }
    }

    /// Records the latest measured round-trip time to armadad; returns whether the displayed
    /// label changed so idle windows skip redundant redraws.
    fn record_rtt(&mut self, rtt: Duration) -> bool {
        let prev = self.daemon_rtt.map(format_rtt);
        self.daemon_rtt = Some(rtt);
        prev != Some(format_rtt(rtt))
    }
}

/// Formats a daemon ping round-trip time compactly (`<1ms`, `14ms`, `1.2s`).
fn format_rtt(rtt: Duration) -> String {
    if rtt < Duration::from_millis(1) {
        return "<1ms".to_owned();
    }
    let ms = (rtt.as_micros() + 500) / 1000;
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", rtt.as_secs_f64())
    }
}

/// Where in `messages` the turn that runs now starts: at its prompt, or at its first reply when
/// it has none. Steers and notices the agent read since split its reply, so it may span several
/// messages.
fn running_turn(messages: &[ChatMessage]) -> Option<usize> {
    let mut start = messages.len().checked_sub(1)?;
    let reply = &messages[start];
    if !reply.streaming || reply.role != MessageRole::Assistant {
        return None;
    }
    for (i, msg) in messages.iter().enumerate().rev().skip(1) {
        match msg.role {
            MessageRole::User if !msg.steered => return Some(i),
            // An earlier turn's last reply: this one started without a prompt.
            MessageRole::Assistant if msg.rewind_point || msg.interrupted => break,
            MessageRole::Assistant => start = i,
            _ => {}
        }
    }
    Some(start)
}

/// How many tokens the thread's context holds with the draft added, out of `max_tokens`:
/// as its latest model call reported, or else estimated from what it shows.
fn thread_context_usage(
    thread: Option<&ThreadSnapshot>,
    draft: &str,
    max_tokens: usize,
) -> (usize, usize) {
    let draft_tokens = draft.len().div_ceil(4);
    let reported = thread
        .and_then(|t| t.context_tokens)
        .map(|tokens| usize::try_from(tokens).unwrap_or(usize::MAX));
    // Before a call reports, a rough estimate: it misses the system prompt, and what
    // armadad cut from long tool output.
    let thread_tokens = reported.unwrap_or_else(|| {
        let shown = |m: &ChatMessage| {
            let steps = m.parts.iter().map(|part| match part {
                armada_proto::MessagePart::Tool(tool) => {
                    tool.subject.len() + tool.output.as_ref().map_or(0, String::len)
                }
                // `content` has the text, and models don't keep their reasoning for long.
                _ => 0,
            });
            m.content.len() + steps.sum::<usize>()
        };
        let messages = thread.map_or(&[][..], |t| &t.messages);
        messages.iter().map(shown).sum::<usize>().div_ceil(4)
    });
    (thread_tokens.saturating_add(draft_tokens), max_tokens)
}

fn format_tokens(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// What going back (or editing) while a turn runs says.
const BUSY_NOTICE: &str =
    "Wait for the running turn to finish, or press Esc twice to interrupt it.";

/// How long after a first Esc a second one stops the running turn.
const STOP_WINDOW: Duration = Duration::from_secs(2);

/// Keys message `id` in the transcript, around its card, for the navigation cursor.
fn turn_key(id: &str) -> String {
    format!("turn-{id}")
}

/// Keys the sidebar row of thread `id`; its rename field is `"rename"` inside it.
fn thread_row_key(id: &str) -> String {
    format!("thread-row-{id}")
}

/// Keys a workspace's sidebar section (`/` separates a key path's segments, so not in it).
fn workspace_key(path: &str) -> String {
    format!("workspace-{}", path.replace('/', ":"))
}

/// The workspaces the sidebar shows, in order: those armadad sent, then any a thread is in
/// that armadad hasn't announced yet.
fn sidebar_workspaces(s: &AppState) -> Vec<&str> {
    let mut paths: Vec<&str> = s.workspaces.iter().map(|w| w.path.as_str()).collect();
    for thread in &s.threads {
        if !paths.contains(&thread.workspace.as_str()) {
            paths.push(&thread.workspace);
        }
    }
    paths
}

/// The local file `link` names, if it exists: `file://`, absolute, or relative to
/// `workspace`, without a `#fragment` or a trailing `:line` or `:line:column`.
pub(crate) fn local_link_path(workspace: Option<&Path>, link: &str) -> Option<PathBuf> {
    let candidates = armada_proto::links::local_link_candidates(link)?;
    candidates.into_iter().find_map(|candidate| {
        let p = Path::new(&candidate);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            workspace?.join(p)
        };
        full.exists().then_some(full)
    })
}

/// Whether opening `path` in its default app would run something: an executable, an app
/// or another bundle, or a script, installer or disk image.
fn runs_when_opened(path: &Path) -> bool {
    const RUNS: &[&str] = &[
        "app",
        "command",
        "tool",
        "sh",
        "zsh",
        "bash",
        "fish",
        "csh",
        "py",
        "rb",
        "pl",
        "js",
        "scpt",
        "scptd",
        "applescript",
        "workflow",
        "action",
        "terminal",
        "pkg",
        "mpkg",
        "dmg",
        "jar",
        "webloc",
        "inetloc",
        "fileloc",
        "prefpane",
        "saver",
        "kext",
        "plugin",
        "bundle",
        "framework",
        "dylib",
        "so",
        "exe",
        "bat",
        "cmd",
        "ps1",
        "desktop",
        "appimage",
    ];
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if ext.is_some_and(|ext| RUNS.contains(&ext.as_str())) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return true;
        }
    }
    false
}

/// How long a thread goes without activity before the sidebar moves it under "Inactive".
const INACTIVE_AFTER: u64 = 72 * 60 * 60;

/// How many levels of forks the sidebar indents: past that there's no room for titles.
const MAX_INDENT: u8 = 4;

/// Where the sidebar lists a thread.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shelf {
    /// Its workspace's section.
    Workspace,
    /// "Inactive": nothing happened in it for [`INACTIVE_AFTER`].
    Inactive,
    Archived,
}

/// Where each of `threads` is listed. One that threads in use were forked from stays with
/// them, however long ago it was used itself.
fn shelves(threads: &[ThreadSnapshot], now: u64) -> Vec<Shelf> {
    let mut shelves: Vec<Shelf> = threads.iter().map(|t| shelf(t, now)).collect();
    for i in 0..threads.len() {
        if shelves[i] == Shelf::Workspace {
            for above in ancestors(threads, i) {
                if shelves[above] == Shelf::Inactive {
                    shelves[above] = Shelf::Workspace;
                }
            }
        }
    }
    shelves
}

/// The threads thread `i` was forked from, nearest first.
fn ancestors(threads: &[ThreadSnapshot], i: usize) -> impl Iterator<Item = usize> + '_ {
    let parent = |&i: &usize| {
        let parent = threads[i].parent.as_ref()?;
        threads.iter().position(|t| &t.id == parent)
    };
    // Bounded, so that no data can make it go round.
    std::iter::successors(parent(&i), parent).take(threads.len())
}

/// Orders one section's threads (`members`, by index) as a tree: each fork right under the
/// thread it came from, or the nearest one before that in the section, with how deep it is.
/// A family is where its first member was.
fn family_tree(threads: &[ThreadSnapshot], members: &[usize]) -> Vec<(usize, u8)> {
    fn place(
        at: usize,
        depth: u8,
        children: &[(usize, Option<usize>)],
        out: &mut Vec<(usize, u8)>,
    ) {
        out.push((at, depth));
        for (child, _) in children.iter().filter(|(_, parent)| *parent == Some(at)) {
            // Bounded, as in `ancestors`.
            if !out.iter().any(|(placed, _)| placed == child) {
                place(*child, depth.saturating_add(1), children, out);
            }
        }
    }
    let above: Vec<(usize, Option<usize>)> = members
        .iter()
        .map(|&i| (i, ancestors(threads, i).find(|a| members.contains(a))))
        .collect();
    let mut out: Vec<(usize, u8)> = Vec::with_capacity(members.len());
    for &i in members {
        let root = ancestors(threads, i)
            .filter(|a| members.contains(a))
            .last()
            .unwrap_or(i);
        if !out.iter().any(|(placed, _)| *placed == root) {
            place(root, 0, &above, &mut out);
        }
    }
    out
}

/// Whether `thread` waits on the user: it asks for approval, or has a reply they haven't read.
/// Archived ones don't.
fn needs_you(thread: &ThreadSnapshot) -> bool {
    !thread.archived && (thread.unread() || thread.awaits_approval())
}

fn shelf(thread: &ThreadSnapshot, now: u64) -> Shelf {
    if thread.archived {
        return Shelf::Archived;
    }
    let idle = thread.status != ThreadStatus::Busy && !thread.unread();
    let old = thread
        .last_activity()
        .is_some_and(|at| now.saturating_sub(at) > INACTIVE_AFTER);
    if idle && old {
        Shelf::Inactive
    } else {
        Shelf::Workspace
    }
}

/// A thread's second sidebar line: what its turn is doing, or the start of its latest reply.
fn thread_preview(thread: &ThreadSnapshot) -> String {
    let last = thread.messages.last();
    if thread.status == ThreadStatus::Busy {
        let live = last.filter(|m| m.streaming);
        // Only a compaction streams one.
        if live.is_some_and(|m| m.role == MessageRole::System) {
            return "Compacting…".to_owned();
        }
        return transcript::activity(live).to_owned();
    }
    let reply = thread
        .messages
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::Assistant);
    if let Some(reply) = reply {
        // Its answer: the text after its last tool call, rather than what it said on the way.
        let answer = reply.parts.iter().rev().find_map(|p| match p {
            armada_proto::MessagePart::Text { text } => first_line(text),
            _ => None,
        });
        if let Some(line) = answer.or_else(|| first_line(&reply.content)) {
            return line;
        }
        let error = reply.parts.iter().find_map(|p| match p {
            armada_proto::MessagePart::Error { message } => first_line(message),
            _ => None,
        });
        if let Some(error) = error {
            return error;
        }
        if reply.interrupted {
            return "Interrupted".into();
        }
    }
    match thread
        .messages
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::User)
    {
        Some(prompt) => first_line(&plain_thread_links(&prompt.content))
            .or_else(|| images_label(prompt.attachments.len()))
            .unwrap_or_default(),
        None => "No messages yet".into(),
    }
}

/// "Image" or "3 images", for a prompt of images alone; `None` without any.
fn images_label(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("Image".into()),
        n => Some(format!("{n} images")),
    }
}

/// The first line of `text` with words in it, without Markdown's marks; headings are skipped.
fn first_line(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with("```") {
            return None;
        }
        let line = line
            .trim_start_matches('>')
            .trim_start()
            .trim_start_matches(['-', '*', '+'])
            .trim_start();
        let line = line.replace("**", "").replace('`', "");
        (line.chars().any(char::is_alphanumeric)).then_some(line)
    })
}

/// A sidebar section's header: a title, then a hairline to the end, with an optional count
/// and trailing action. Pressing it opens or closes the section.
#[allow(clippy::too_many_arguments)]
fn shelf_header(
    title: &str,
    lead: Option<&'static rune::Icon>,
    count: Option<usize>,
    open: bool,
    action: Option<El>,
    toggle: impl Fn(&mut AppState) + 'static,
    k: &Kit,
) -> El {
    let c = &k.c;
    let mut header = row()
        .key("section-header")
        .label(title.to_owned())
        .w_full()
        .h(k.text_size(30.0))
        .pt(6.0)
        .px(8.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.md);
    if let Some(lead) = lead {
        header = header.child(
            icon(lead, k.text_size(14.0))
                .color(c.icon_faint)
                .a11y_hidden(),
        );
    }
    header = header
        .child(
            text(title.to_owned())
                .font(rune::TextStyle {
                    size: k.text_size(15.0),
                    ..k.ty.ui
                })
                .color(c.text_muted)
                .truncate()
                .shrink()
                .a11y_hidden(),
        )
        .child(
            el().key("rule")
                .h(1.0)
                .min_w(12.0)
                .grow(1.0)
                .fill(c.border_weak)
                .a11y_hidden(),
        );
    if let Some(n) = count {
        let n = text(n.to_string()).font(k.ty.ui).color(c.text_faint);
        header = header.child(n.key("count").a11y_hidden());
    }
    if let Some(action) = action {
        header = header.child(action);
    }
    k.interactive(header)
        .role("button")
        .expanded(open)
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .focusable(false)
        .on_press(toggle)
}

/// A sidebar section: its header pinned at the list's top while its rows scroll past.
fn shelf_section(key: String, title: &str, header: El, rows: Vec<El>, open: bool, k: &Kit) -> El {
    let mut section = col()
        .key(key)
        .role("group")
        .label(title.to_owned())
        .w_full()
        .gap(2.0)
        .motion(k.motion.disclosure)
        .child(header.sticky_top(0.0));
    if open {
        section = section.children(rows);
    }
    section
}

/// The title of a thread at work: a highlight sweeps along it, again and again.
///
/// A window slides over the dimmed title, and the bright copy in it slides back by as much, so
/// the copy stays on the title. Everything is a fraction of the row, whatever its width.
///
/// A long title fades out at the end: with an ellipsis in the bright copy, Rune would repaint
/// the whole window for each step rather than move the highlight.
fn working_title(title: &str, font: rune::TextStyle, selected: bool, k: &Kit) -> El {
    /// The window's share of the row.
    const BAND: f32 = 0.45;
    let c = &k.c;
    let dim = if selected {
        c.text_muted.mix(c.text_faint, 0.6)
    } else {
        c.text_faint
    };
    let copy = |ink| text(title.to_owned()).font(font).color(ink);
    // It goes on under Reduce Motion, where a still one would read as a stalled thread.
    let slide = |from, to| {
        rune::LoopSpec::slide(2.0, [from, 0.0], [to, 0.0])
            .easing(rune::Easing::LINEAR)
            .fps(30.0)
            .essential(true)
    };
    let bright = el()
        .key("bright")
        .absolute(0.0, 0.0)
        .w_frac(1.0 / BAND)
        .h_full()
        .looping(slide(BAND, -1.0))
        .child(copy(c.text_base));
    let fade = k.text_size(36.0);
    let sweep = el()
        .key("sweep")
        .absolute(0.0, 0.0)
        .w_frac(BAND)
        .h_full()
        .clip_fade(fade, 0.0, fade, 0.0)
        .looping(slide(-1.0, 1.0 / BAND))
        .child(bright);
    row()
        .clip_fade_x_edges(0.0, k.text_size(14.0))
        .child(copy(dim).grow(1.0).shrink().min_w(0.0))
        .child(sweep)
}

fn sidebar_view(s: &AppState, cx: &Cx<AppState>, k: &Kit) -> El {
    let now = u64::try_from(cx.unix_ms() / 1000).unwrap_or(0);
    // When the earliest "5m"-style label changes, so the view rebuilds to show it.
    let mut next_change: Option<u64> = None;
    let mut note_change = |t: u64| next_change = Some(next_change.map_or(t, |n| n.min(t)));
    // A thread moves under "Inactive" once it has been idle for long enough.
    let shelves = shelves(&s.threads, now);
    for (thread, shelf) in s.threads.iter().zip(&shelves) {
        if *shelf == Shelf::Workspace
            && thread.status != ThreadStatus::Busy
            && let Some(at) = thread.last_activity()
        {
            note_change(at + INACTIVE_AFTER + 1);
        }
    }
    let mut thread_row = |thread: &ThreadSnapshot, shelf: Shelf, depth: u8| {
        let selected = s.selected_thread == thread.id;
        let model_name = s
            .model_entry(thread.harness, &thread.model)
            .map_or(thread.model.as_str(), |m| m.name.as_str());
        let busy = thread.status == ThreadStatus::Busy;
        let unread = thread.unread();
        let asks = thread.awaits_approval();
        let failed = thread.status == ThreadStatus::Error;
        // A running thread says so instead of when it last changed.
        let when = (!busy).then(|| thread.last_activity()).flatten().map(|at| {
            let (label, changes_at) = activity_label(at, now);
            if let Some(t) = changes_at {
                note_change(t);
            }
            label
        });
        let mut preview = thread_preview(thread);
        if shelf != Shelf::Workspace {
            preview = format!("{} · {preview}", workspace_name(&thread.workspace));
        }
        let git = s.workspace_git_label(&thread.workspace);
        let changes = thread.attributed_lines();
        let renaming = s.renaming.as_deref() == Some(thread.id.as_str());
        // Handlers capture only the id, so a reused row never goes stale.
        let build = || {
            let c = &k.c;
            let id = thread.id.clone();
            let (select_id, rename_id) = (id.clone(), id.clone());
            // Bold while it works, and when it waits for the user.
            let weight = if busy || asks || unread { 650.0 } else { 400.0 };
            let title_style = rune::TextStyle {
                weight,
                ..k.ty.body
            };
            let ink = if selected { c.text_base } else { c.text_muted };
            let lead_side = k.text_size(16.0);
            let mark = if asks {
                Some(transcript::waiting_dot(k))
            } else if unread {
                // A reply waits: in the warning colour when the turn failed.
                let d = k.text_size(7.0);
                let color = if failed { c.warning.icon } else { c.bg_accent };
                Some(el().size(d, d).radius(d / 2.0).fill(color))
            } else {
                None
            };
            let archive_id = id.clone();
            let action = if shelf == Shelf::Archived {
                IconButton::new(glyph::RESTORE)
                    .label("Restore thread")
                    .on_press(move |s: &mut AppState| {
                        s.archive_threads(vec![archive_id.clone()], false);
                    })
            } else {
                IconButton::new(glyph::ARCHIVE)
                    .label("Archive thread")
                    .on_press(move |s: &mut AppState| {
                        s.archive_threads(vec![archive_id.clone()], true);
                    })
            };
            let action = action
                .control_size(ControlSize::Small)
                .variant(IconButtonVariant::GhostMuted)
                .build(k);
            let thread_provider = s.model_provider(thread.harness, &thread.model);
            let avatar = row()
                .key("avatar")
                .size(lead_side, lead_side)
                .center()
                .child(harness_avatar(thread.harness, thread_provider, 16.0, k))
                .a11y_hidden();
            let label = if renaming {
                rune::text_input(&s.rename_edit, title_style)
                    .single_line()
                    .key("rename")
                    .label(thread.title.clone())
                    .focus_selected(true)
                    .focus_return("sidebar-list")
                    .grow(1.0)
                    .shrink()
                    .color(c.text_base)
                    .caret(c.text_base, k.selection())
                    .on_edit(|s: &mut AppState| &mut s.rename_edit)
                    .on_submit(|s: &mut AppState, tx: &mut Tx| {
                        s.finish_rename(true);
                        tx.focus(COMPOSER_INPUT_KEY, false);
                    })
                    .on_input_key(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
                        let esc = ev.key == rune::Key::Escape;
                        if esc {
                            s.finish_rename(false);
                            tx.focus(COMPOSER_INPUT_KEY, false);
                        }
                        esc
                    })
            } else if busy && !asks {
                working_title(&thread.title, title_style, selected, k)
                    .key("label")
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .a11y_hidden()
            } else {
                text(thread.title.clone())
                    .key("label")
                    .font(title_style)
                    .color(ink)
                    .truncate()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .a11y_hidden()
            };
            let timestamp = (!renaming).then_some(when.as_ref()).flatten().map(|when| {
                text(when.clone())
                    .key("when")
                    .font(k.ty.text_xsmall)
                    .color(c.text_faint)
                    .a11y_hidden()
            });
            let mark_el = mark.map(|mark| row().key("mark").center().child(mark).a11y_hidden());
            // As wide as the button that takes its place on hover, so no title runs under that.
            let trailing_meta = (busy || timestamp.is_some() || mark_el.is_some()).then(|| {
                row()
                    .key("trailing-meta")
                    .min_w(k.text_size(22.0))
                    .justify_end()
                    .gap(6.0)
                    .center_y()
                    .group_opacity(1.0, 0.0)
                    .children(timestamp)
                    .children(mark_el)
            });
            let line1 = row()
                .key("line1")
                .w_full()
                .gap(6.0)
                .center_y()
                .child(avatar)
                .child(label)
                .children(trailing_meta);
            let git_el = git.as_ref().map(|git| {
                row()
                    .key("branch")
                    .gap(3.0)
                    .center_y()
                    .shrink()
                    .min_w(0.0)
                    .a11y_hidden()
                    .child(icon(glyph::BRANCH, 11.0).color(c.icon_faint))
                    .child(
                        text(git.clone())
                            .font(k.ty.text_xsmall)
                            .color(c.text_faint)
                            .truncate()
                            .shrink()
                            .min_w(0.0),
                    )
            });
            let changed = (changes != LineChanges::default()).then(|| {
                let changed = line_changes(changes, k).key("changes");
                changed.a11y_hidden()
            });
            // Under the title, past the avatar.
            let under = |key| row().key(key).w_full().pl(lead_side + 6.0).center_y();
            let git_line = (git_el.is_some() || changed.is_some())
                .then(|| under("git").gap(6.0).children(git_el).children(changed));
            let subtitle = (!preview.is_empty()).then(|| {
                under("description").child(
                    text(preview.clone())
                        .key("subtitle")
                        .font(k.ty.text_xsmall)
                        .color(c.text_faint)
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .a11y_hidden(),
                )
            });
            let height = if git_line.is_some() && subtitle.is_some() {
                66.0
            } else {
                48.0
            };
            let delete = (shelf == Shelf::Archived).then(|| {
                // Deleting is for the archive: elsewhere a row only archives.
                let close_id = id.clone();
                IconButton::new(glyph::DELETE)
                    .control_size(ControlSize::Small)
                    .variant(IconButtonVariant::GhostMuted)
                    .label("Delete thread")
                    .on_press(move |s: &mut AppState, tx: &mut Tx| s.close_thread(&close_id, tx))
                    .build(k)
                    .key("delete")
                    .focusable(false)
            });
            // Pointer only, like the kit's close button: the list's arrows step through rows.
            let hover_actions = row()
                .key("hover-actions")
                .gap(2.0)
                .center_y()
                .pin(None, Some(0.0), Some(8.0), Some(0.0))
                .group_opacity(0.0, 1.0)
                .children(delete)
                .child(action.key("action").focusable(false));
            let a11y_name = match (&git, preview.is_empty()) {
                (Some(git), false) => format!("{}, {git} · {preview}", thread.title),
                (Some(git), true) => format!("{}, {git}", thread.title),
                (None, false) => format!("{}, {preview}", thread.title),
                (None, true) => thread.title.clone(),
            };
            let mut r = row()
                .label(a11y_name)
                .description(when.clone().unwrap_or_default())
                .w_full()
                .h(k.text_size(height))
                .pl(8.0 + depth.min(MAX_INDENT) as f32 * 16.0)
                .pr(8.0)
                .center_y()
                .radius(k.radius.md)
                .motion(k.motion.control)
                .hover_group()
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .focusable(!renaming)
                .focus_selected(selected && !renaming);
            r = k.interactive(r);
            if selected {
                // There's nothing left to open: Enter goes to the composer (see `on_key`).
                r = r.fill(c.pressed).no_press_on_return();
            }
            let help = format!("{} · {model_name}", thread.title);
            let row = r
                .child(
                    col()
                        .key("lines")
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .child(line1)
                        .children(git_line)
                        .children(subtitle),
                )
                .child(hover_actions)
                .on_press(move |s: &mut AppState, tx: &mut Tx| s.select_thread(&select_id, tx))
                .on_double_press(move |s: &mut AppState| s.start_rename(&rename_id))
                .role("listitem")
                .key(thread_row_key(&id))
                .help(help);
            if !renaming {
                return row;
            }
            // Clicking away keeps the typed title, as in Finder, and focus where it went.
            row.on_focus_within_change(move |s: &mut AppState, within, _: &mut Tx| {
                if !within && s.renaming.as_deref() == Some(id.as_str()) {
                    s.finish_rename(true);
                }
            })
        };
        if renaming {
            // The field shows the title as it's typed, so this row rebuilds on every edit.
            return build();
        }
        let version = (
            (&thread.title, thread.harness, model_name),
            (thread.status as u8, unread, asks, shelf as u8, depth),
            (
                selected,
                s.dark,
                theme::accent(k).color,
                k.text_size(1.0).to_bits(),
            ),
            (when.clone(), git.clone(), preview.clone(), changes),
        );
        rune::memo(thread_row_key(&thread.id), version, build)
    };
    let artifact_row = |artifact: &ArtifactSummary, depth: u8| {
        let selected = s.open_artifact_id() == Some(artifact.id.as_str());
        let tasks = doc_viewer::format_task_badge(artifact.tasks);
        let open_comments = artifact.open_comments;
        let detached = artifact.thread_id.is_none();
        let version = (
            artifact.title.as_str(),
            tasks.as_deref(),
            open_comments,
            detached,
            depth,
            selected,
            s.dark,
            theme::accent(k).color,
            k.text_size(1.0).to_bits(),
        );
        let key = format!("sidebar-artifact-{}", artifact.id);
        let id = artifact.id.clone();
        let title = artifact.title.clone();
        let tasks_owned = tasks.clone();
        rune::memo(key.clone(), version, move || {
            let c = &k.c;
            let ink = if selected { c.text_base } else { c.text_muted };
            let icon_ink = if selected { c.text_base } else { c.icon_faint };
            let nav_id = id.clone();
            let mut r = row()
                .key(key.clone())
                .role("listitem")
                .label(format!("Artifact: {title}"))
                .w_full()
                .h(k.text_size(30.0))
                .pl(12.0 + depth.min(MAX_INDENT) as f32 * 16.0)
                .pr(8.0)
                .gap(6.0)
                .center_y()
                .radius(k.radius.md)
                .motion(k.motion.control)
                .focusable(true)
                .focus_selected(selected);
            r = k.interactive(r);
            if selected {
                r = r.fill(c.pressed);
            }
            let trailing = (tasks_owned.is_some() || open_comments > 0).then(|| {
                row()
                    .gap(5.0)
                    .center_y()
                    .children(tasks_owned.clone().map(|t| {
                        text(t)
                            .font(k.ty.text_xsmall)
                            .color(c.text_faint)
                            .a11y_hidden()
                    }))
                    .children((open_comments > 0).then(|| {
                        let d = k.text_size(6.0);
                        el().size(d, d)
                            .radius(d / 2.0)
                            .fill(c.bg_accent)
                            .a11y_hidden()
                    }))
            });
            let help = if detached {
                format!("{title} · Detached artifact")
            } else {
                format!("{title} · Artifact")
            };
            r.child(icon(glyph::FILE, 13.0).color(icon_ink).a11y_hidden())
                .child(
                    text(title.clone())
                        .font(k.ty.small)
                        .color(ink)
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .a11y_hidden(),
                )
                .children(trailing)
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    s.navigate_to_artifact(&nav_id, tx)
                })
                .help(help)
        })
    };
    let rows_in = |shelf_kind: Shelf,
                   workspace: Option<&str>,
                   row: &mut dyn FnMut(&ThreadSnapshot, Shelf, u8) -> El| {
        let listed = |&i: &usize| {
            shelves[i] == shelf_kind && workspace.is_none_or(|w| s.threads[i].workspace == w)
        };
        let members: Vec<usize> = (0..s.threads.len()).filter(listed).collect();
        let mut out = Vec::new();
        for (i, depth) in family_tree(&s.threads, &members) {
            let thread = &s.threads[i];
            out.push(row(thread, shelf_kind, depth));
            let mut kids: Vec<&ArtifactSummary> = s
                .artifacts
                .iter()
                .filter(|a| a.thread_id.as_deref() == Some(thread.id.as_str()))
                .collect();
            kids.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
            for kid in kids {
                out.push(artifact_row(kid, (depth + 1).min(MAX_INDENT)));
            }
        }
        if shelf_kind == Shelf::Workspace
            && let Some(ws) = workspace
        {
            let mut detached: Vec<&ArtifactSummary> = s
                .artifacts
                .iter()
                .filter(|a| a.thread_id.is_none() && a.workspace == ws)
                .collect();
            detached.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
            for art in detached {
                out.push(artifact_row(art, 0));
            }
        }
        out
    };

    let mut sections = Vec::new();
    // A section per workspace that has active threads (newest first, as armadad orders them).
    for path in sidebar_workspaces(s) {
        let rows = rows_in(Shelf::Workspace, Some(path), &mut thread_row);
        if rows.is_empty() {
            continue;
        }
        let open = !s.collapsed.contains(path);
        let new_path = path.to_owned();
        let new_thread = IconButton::new(glyph::ADD)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label(format!("New thread in {}", workspace_name(path)))
            .on_press(move |s: &mut AppState| {
                s.create_thread_in(new_path.clone());
            })
            .build(k)
            .key(format!("new-thread-{}", workspace_key(path)));
        let toggle_path = path.to_owned();
        let name = workspace_name(path);
        let header = shelf_header(
            name,
            Some(glyph::FOLDER),
            (!open).then_some(rows.len()),
            open,
            Some(new_thread),
            move |s: &mut AppState| {
                if !s.collapsed.remove(&toggle_path) {
                    s.collapsed.insert(toggle_path.clone());
                }
            },
            k,
        );
        sections.push(shelf_section(
            workspace_key(path),
            name,
            header,
            rows,
            open,
            k,
        ));
    }

    let inactive: Vec<String> = s
        .threads
        .iter()
        .zip(&shelves)
        .filter(|(_, sh)| **sh == Shelf::Inactive)
        .map(|(t, _)| t.id.clone())
        .collect();
    if !inactive.is_empty() {
        let rows = rows_in(Shelf::Inactive, None, &mut thread_row);
        let count = inactive.len();
        let archive_all = IconButton::new(glyph::ARCHIVE)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label(format!("Archive {count} inactive threads"))
            .on_press(move |s: &mut AppState| s.archive_threads(inactive.clone(), true))
            .build(k)
            .key("archive-inactive");
        let title = "Inactive last 72h";
        let header = shelf_header(
            title,
            None,
            Some(count),
            s.show_inactive,
            Some(archive_all),
            |s: &mut AppState| s.show_inactive = !s.show_inactive,
            k,
        );
        sections.push(shelf_section(
            "inactive".into(),
            title,
            header,
            rows,
            s.show_inactive,
            k,
        ));
    }
    let archived = shelves.iter().filter(|sh| **sh == Shelf::Archived).count();
    if archived > 0 {
        let rows = rows_in(Shelf::Archived, None, &mut thread_row);
        let header = shelf_header(
            "Archived",
            None,
            Some(archived),
            s.show_archived,
            None,
            |s: &mut AppState| s.show_archived = !s.show_archived,
            k,
        );
        sections.push(shelf_section(
            "archived".into(),
            "Archived",
            header,
            rows,
            s.show_archived,
            k,
        ));
    }
    if let Some(at) = next_change {
        cx.wake_at_unix(i64::try_from(at.saturating_mul(1000)).unwrap_or(i64::MAX));
    }

    let waiting = s.threads.iter().filter(|t| needs_you(t)).count();
    let need_you = if waiting == 0 {
        SidebarRow::new("Nothing needs you").icon(glyph::INBOX)
    } else {
        let label = format!("{waiting} need{} you", if waiting == 1 { "s" } else { "" });
        SidebarRow::new(label)
            .icon(glyph::INBOX)
            .status(RowStatus::Unread)
    };
    let need_you = need_you
        .height(32.0)
        .on_select(|s: &mut AppState, tx: &mut Tx| s.show_next_waiting(tx))
        .build(k)
        .key("need-you")
        .help("Show the next thread that asks for approval or has a reply you haven't read");

    let mut sidebar = Sidebar::new()
        .label("Threads")
        .inset(0.0)
        .header_gap(2.0)
        .header_padding(0.0, 12.0)
        .row_gap(6.0)
        .header(need_you)
        .header(
            SidebarRow::new("Switch thread")
                .icon(k.glyph.search)
                .height(32.0)
                .on_select(|s: &mut AppState, tx: &mut Tx| s.open_thread_picker(tx))
                .build(k)
                .key("switch-thread")
                .help("Switch thread (⌘P)"),
        )
        .header(
            SidebarRow::new("New thread")
                .icon(glyph::NEW_THREAD)
                .height(32.0)
                .on_select(|s: &mut AppState, _| {
                    s.create_thread();
                })
                .build(k)
                .key("new-thread")
                .help("New thread (⌘N)"),
        )
        .header(
            SidebarRow::new("Open workspace")
                .icon(glyph::FOLDER)
                .height(32.0)
                .on_select(|s: &mut AppState, tx: &mut Tx| s.open_workspace_menu(tx))
                .build(k)
                .key("open-workspace")
                .help("Open workspace (⌘O)"),
        );
    for section in sections {
        sidebar = sidebar.child(section);
    }
    let rtt = (s.connection == ConnectionState::Connected)
        .then_some(s.daemon_rtt)
        .flatten();
    let mut connection = row()
        .key("connection-status")
        .w_full()
        .h(28.0)
        .px(8.0)
        .gap(8.0)
        .center_y()
        .help(s.connection.status_help(&s.daemon_addr, rtt))
        .child(
            icon(s.connection.icon_glyph(), 14.0)
                .color(s.connection.icon_color(k))
                .a11y_hidden(),
        )
        .child(
            text(s.daemon_addr.clone())
                .font(k.ty.small)
                .color(k.c.text_faint)
                .truncate_fade()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        );
    if let Some(rtt) = rtt {
        connection = connection.child(
            text(format_rtt(rtt))
                .key("connection-rtt")
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    }
    sidebar = sidebar.footer(
        col()
            .w_full()
            .gap(6.0)
            .child(el().w_full().h(1.0).fill(k.c.border_weak).a11y_hidden())
            .child(connection),
    );
    sidebar.build(k)
}

/// How long ago `at` was, compactly: `now`, `5m`, `3h`, `2d`, then the date (`Dec 3`, with the
/// year when it isn't this one). Also returns when, in Unix seconds, that label next changes.
pub(crate) fn activity_label(at: u64, now: u64) -> (String, Option<u64>) {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    let ago = now.saturating_sub(at);
    if ago < MINUTE {
        return ("now".into(), Some(at + MINUTE));
    }
    for (unit, limit, suffix) in [(MINUTE, HOUR, "m"), (HOUR, DAY, "h"), (DAY, 7 * DAY, "d")] {
        if ago < limit {
            let n = ago / unit;
            return (format!("{n}{suffix}"), Some(at + (n + 1) * unit));
        }
    }
    let label = (|| {
        let tz = jiff::tz::TimeZone::system();
        let at = jiff::Timestamp::from_second(i64::try_from(at).ok()?)
            .ok()?
            .to_zoned(tz.clone());
        let now = jiff::Timestamp::from_second(i64::try_from(now).ok()?)
            .ok()?
            .to_zoned(tz);
        let format = if at.year() == now.year() {
            "%b %-d"
        } else {
            "%b %-d, %Y"
        };
        Some(at.strftime(format).to_string())
    })();
    (label.unwrap_or_default(), None)
}

/// When a message was sent, in local time: `14:32` today, `Dec 18, 14:32` on other days.
fn sent_at(msg: &ChatMessage) -> Option<String> {
    let at = jiff::Timestamp::from_second(i64::try_from(msg.sent_at?).ok()?).ok()?;
    let tz = jiff::tz::TimeZone::system();
    let at = at.to_zoned(tz.clone());
    let today = jiff::Timestamp::now().to_zoned(tz).date();
    let format = if at.date() == today {
        "%H:%M"
    } else {
        "%b %-d, %H:%M"
    };
    Some(at.strftime(format).to_string())
}

/// The widest a user's message gets: about 70% of the transcript column.
const USER_BUBBLE_MAX_W: f32 = 560.0;

/// The name of the model that wrote `msg`, for its footer: the catalog's name for it, else
/// its id, else (for messages from before Armada kept models) its harness.
fn message_model(s: &AppState, msg: &ChatMessage) -> String {
    let harness = msg.harness.unwrap_or(HarnessKind::Claude);
    match &msg.model {
        Some(model) => s.model_display_name(harness, model),
        None => harness.label().to_owned(),
    }
}

/// The draft's images, over the composer's text: square thumbnails, each with a button to
/// take it out on hover. Pressing one opens it.
fn draft_images(s: &AppState, k: &Kit) -> Option<El> {
    const SIDE: f32 = 56.0;
    const PER_ROW: usize = 10;
    if s.draft_images.is_empty() {
        return None;
    }
    let c = &k.c;
    let chip = |image: &DraftImage| {
        let name = image.attachment.name.clone();
        let key = attachment_key(&image.attachment.id);
        let thumb = images::thumbnail(s.pictures.get(&key), &name, SIDE, images::Fit::Square, k);
        let id = image.attachment.id.clone();
        let remove = row()
            .key("remove")
            .role("button")
            .label(format!("Remove {name}"))
            .size(18.0, 18.0)
            .radius(9.0)
            .center()
            .fill(c.bg_base)
            .border(1.0, c.border_base)
            .pin(None, Some(-6.0), Some(-6.0), None)
            .on_press(move |s: &mut AppState| s.remove_draft_image(&id))
            .child(icon(glyph::REMOVE, 12.0).color(c.icon_muted))
            .group_opacity(0.0, 1.0);
        let title = name.clone();
        el().key(format!("draft-image-{}", image.attachment.id))
            .hover_group()
            .help(name)
            .on_press(move |s: &mut AppState, tx: &mut Tx| {
                s.open_picture(key.clone(), title.clone(), tx)
            })
            .child(thumb)
            .child(remove)
    };
    let rows = s
        .draft_images
        .chunks(PER_ROW)
        .map(|chunk| row().gap(8.0).children(chunk.iter().map(chip)));
    Some(col().key("draft-images").gap(8.0).pb(10.0).children(rows))
}

/// A prompt's images, over its text: one at its own shape, more as rows of squares.
fn message_images(msg: &ChatMessage, pictures: &Pictures, k: &Kit) -> Option<El> {
    if msg.attachments.is_empty() {
        return None;
    }
    let single = msg.attachments.len() == 1;
    let (side, fit) = if single {
        (180.0, images::Fit::Natural)
    } else {
        (96.0, images::Fit::Square)
    };
    let shown = |a: &armada_proto::Attachment| {
        let key = attachment_key(&a.id);
        let thumb = images::thumbnail(pictures.get(&key), &a.name, side, fit, k);
        let title = a.name.clone();
        el().key(format!("image-{}", a.id))
            .help(a.name.clone())
            .on_press(move |s: &mut AppState, tx: &mut Tx| {
                s.open_picture(key.clone(), title.clone(), tx)
            })
            .child(thumb)
    };
    let rows = msg.attachments.chunks(4).map(|chunk| {
        row()
            .gap(6.0)
            .justify_end()
            .children(chunk.iter().map(shown))
    });
    Some(col().gap(6.0).items_end().children(rows))
}

/// A prompt's text; the files and threads it references (`@src/main.rs`) open when pressed.
fn prompt_text(msg: &ChatMessage, reply: &transcript::Reply, k: &Kit) -> El {
    let (mut spans, mut links) = (Vec::new(), Vec::new());
    let (content, targets) = mentions::shown(&msg.content, reply.workspace.as_deref());
    for (at, target) in targets {
        spans.push(rune::Span::new(at.start, at.end).weight(k.ty.ui_medium.weight));
        links.push(rune::Link::new(at, target));
    }
    let shown = text(content)
        .font(k.ty.body)
        .wrap()
        .selectable(true)
        .spans(spans);
    links
        .into_iter()
        .fold(shown, El::link)
        .on_link(|s: &mut AppState, path: &str, tx: &mut Tx| s.open_link(path, tx))
}

/// Who a message from another thread is from; pressing the title opens that thread.
fn from_thread(from: &ThreadRef, current_workspace: Option<&str>, key: String, k: &Kit) -> El {
    let id = from.id.clone();
    let other_workspace = from
        .workspace
        .as_deref()
        .filter(|ws| current_workspace != Some(*ws))
        .map(workspace_name);
    let title = text(from.title.clone())
        .font(k.ty.small_medium)
        .color(k.c.text_base)
        .truncate();
    row()
        .gap(5.0)
        .center_y()
        .min_w(0.0)
        .child(icon(glyph::INBOX, 13.0).color(k.c.icon_muted).a11y_hidden())
        .child(text("From").font(k.ty.small).color(k.c.text_muted))
        .children(other_workspace.map(|ws| {
            row()
                .gap(4.0)
                .center_y()
                .child(text(ws.to_owned()).font(k.ty.small).color(k.c.text_muted))
                .child(text("/").font(k.ty.small).color(k.c.text_faint))
        }))
        .child(
            row()
                .key(key)
                .role("link")
                .label(format!("Open thread {}", from.title))
                .min_w(0.0)
                .shrink()
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    s.open_link(&format!("{THREAD_SCHEME}{id}"), tx);
                })
                .child(title),
        )
}

/// A message another thread's agent sent: on the left and neutral, unlike the user's own.
fn received_card(
    msg: &ChatMessage,
    from: &ThreadRef,
    copied_code: Option<u64>,
    reply: &transcript::Reply,
    k: &Kit,
) -> El {
    let current_workspace = reply.workspace.as_deref().and_then(Path::to_str);
    let mut card = col()
        .max_w(USER_BUBBLE_MAX_W)
        .px(14.0)
        .pt(10.0)
        .pb(6.0)
        .gap(2.0)
        .radius(k.radius.xl)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .child(from_thread(
            from,
            current_workspace,
            format!("from-{}", msg.id),
            k,
        ))
        .child(transcript::answer(
            &msg.content,
            false,
            &msg.id,
            0,
            copied_code,
            reply,
            k,
        ));
    if let Some(at) = sent_at(msg) {
        card = card.help(at);
    }
    col()
        .w_full()
        .pr(48.0)
        .items_start()
        .child(card.shrink().min_w(0.0))
}

/// One message. `header` puts the harness over an assistant turn: only when it changed from
/// the turn before, since the footer already names the model.
#[allow(clippy::too_many_arguments)]
fn message_card(
    msg: &ChatMessage,
    open: Option<&BTreeSet<usize>>,
    model: &str,
    provider: ModelProvider,
    header: bool,
    view: transcript::View,
    pictures: &Pictures,
    reply: &transcript::Reply,
    k: &Kit,
) -> El {
    let c = &k.c;
    if let Some(from) = &msg.from {
        return received_card(msg, from, view.copied_code, reply, k);
    }
    match msg.role {
        // Right-aligned in the accent, as in OpenCode; the time shows on hover.
        MessageRole::User => {
            let accent = theme::accent(k);
            let mut bubble = col()
                .max_w(USER_BUBBLE_MAX_W)
                .px(14.0)
                .py(10.0)
                .radius(k.radius.xl)
                .fill(accent.subtle)
                .border(1.0, accent.border)
                .child(prompt_text(msg, reply, k).color(accent.ink));
            if let Some(at) = sent_at(msg) {
                bubble = bubble.help(at);
            }
            // Its images sit over the bubble; a prompt of images alone has no bubble.
            let bubble =
                (!msg.content.is_empty()).then(|| bubble.key("msg-bubble").shrink().min_w(0.0));
            col()
                .w_full()
                .pl(48.0)
                .gap(6.0)
                .items_end()
                .children(message_images(msg, pictures, k).map(|el| el.key("msg-images")))
                .children(bubble)
        }
        MessageRole::Assistant => {
            let harness = msg.harness.unwrap_or(HarnessKind::Claude);
            let header = header.then(|| {
                row()
                    .key("msg-header")
                    .gap(8.0)
                    .center_y()
                    .child(harness_avatar(harness, provider, 16.0, k))
                    .child(
                        text(provider_label(harness, provider))
                            .font(k.ty.small_medium)
                            .color(c.text_muted),
                    )
            });
            col()
                .w_full()
                .px(REPLY_PAD_X)
                .gap(8.0)
                .children(header)
                .child(
                    transcript::assistant_body(msg, open, model, view, reply, k).key("msg-body"),
                )
        }
        MessageRole::System => Callout::new()
            .variant(CalloutVariant::Neutral)
            .description(msg.content.clone())
            .build(k),
        // Legacy tool notices; tool calls now live in assistant parts.
        MessageRole::Tool => text(msg.content.clone())
            .font(k.ty.ui)
            .color(c.text_faint)
            .px(4.0),
    }
}

fn inspector_view(s: &AppState, k: &Kit) -> El {
    let c = &k.c;
    let thread = s.current_thread();
    let workspace = s.new_thread_workspace();
    let workspace_summary = workspace
        .as_deref()
        .and_then(|path| s.workspaces.iter().find(|w| w.path == path));
    let skills = workspace_summary.map_or(&[][..], |w| w.skills.as_slice());
    let branch = workspace_summary.and_then(|w| w.branch.as_deref());

    let daemon_badge = Badge::new(s.connection.label())
        .variant(s.connection.badge())
        .build(k);
    let daemon_status = match (s.connection, s.daemon_rtt) {
        (ConnectionState::Connected, Some(rtt)) => row()
            .gap(8.0)
            .center_y()
            .child(daemon_badge)
            .child(text(format_rtt(rtt)).font(k.ty.small).color(k.c.text_faint)),
        _ => daemon_badge,
    };

    let mut details = DescriptionList::new()
        .key("session-details")
        .label("Session details")
        .layout(DescriptionListLayout::Stacked)
        .control_size(ControlSize::Small)
        .dividers(true)
        .item_el("Daemon", daemon_status)
        .item_mono("Endpoint", s.daemon_addr.clone())
        .item_mono(
            "Workspace",
            workspace.clone().unwrap_or_else(|| "None open".into()),
        );
    if let Some(branch) = branch {
        details = details.item_mono("Branch", branch);
    }
    let details = details
        .item_mono("Thread ID", thread.map_or("—", |t| t.id.as_str()))
        .item("Harness", thread.map_or("—", |t| t.harness.label()))
        .item_mono("Model", thread.map_or("—", |t| t.model.as_str()))
        .item("Effort", thread.map_or("—", |t| t.effort.label()))
        .item_mono(
            "Nanocode Session",
            thread
                .and_then(|t| t.nanocode_session_id.clone())
                .unwrap_or_else(|| "Not spawned yet".into()),
        )
        .build(k);

    let mut panel = col()
        .key("inspector-panel")
        .w_full()
        .h_full()
        .min_h(0.0)
        .padding(16.0)
        .gap(14.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            text("Workspace Inspector")
                .key("inspector-title")
                .font(k.ty.ui_medium)
                .color(c.text_base),
        )
        .child(details);
    if let Some(usage) = usage_section(s, k) {
        panel = panel
            .child(Divider::horizontal().build(k).key("inspector-usage-divider"))
            .child(usage);
    }
    panel = panel
        .child(
            Divider::horizontal()
                .build(k)
                .key("inspector-skills-divider"),
        )
        .child(
            row()
                .key("inspector-skills-header")
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    text("Discovered Skills")
                        .font(k.ty.ui_medium)
                        .color(c.text_base),
                )
                .child(
                    Badge::new(skills.len().to_string())
                        .variant(BadgeVariant::Subtle)
                        .mono()
                        .build(k),
                ),
        );

    if skills.is_empty() {
        panel = panel.child(
            Callout::new()
                .variant(CalloutVariant::Neutral)
                .description("No SKILL.md files discovered yet.")
                .build(k)
                .key("inspector-skills-empty"),
        );
    } else {
        let mut list = col().key("inspector-skills-list").w_full().gap(4.0);
        for skill in skills {
            let scope_badge = Badge::new(skill.scope.clone())
                .variant(BadgeVariant::Subtle)
                .build(k);
            let skill_path = skill.path.clone();
            let skill_ws = workspace.clone();
            list = list.child(
                ListRow::new(skill.name.clone())
                    .control_size(ControlSize::Small)
                    .description(skill.path.clone())
                    .trailing_accessory(scope_badge)
                    .on_press(move |s: &mut AppState| {
                        s.open_markdown_link(skill_ws.clone(), &skill_path, false);
                    })
                    .build(k)
                    .key(format!("skill-{}", skill.name)),
            );
        }
        panel = panel.child(list);
    }

    panel
}

/// A ring showing roughly how much of the model's context window the thread and draft fill.
fn context_ring(thread: Option<&ThreadSnapshot>, draft: &str, window: usize, k: &Kit) -> El {
    let c = &k.c;
    let (used_tokens, max_tokens) = thread_context_usage(thread, draft, window);
    let raw_ratio = (used_tokens as f32 / max_tokens.max(1) as f32).clamp(0.0, 1.0);
    // Keep a subtle visible sliver whenever the thread has content so the ring reads clearly.
    let display_ratio = if used_tokens > 0 {
        raw_ratio.max(0.08)
    } else {
        0.0
    };
    let pct = (raw_ratio * 100.0).round() as u32;
    let ring_color = if raw_ratio >= 0.85 {
        c.danger.fg
    } else if raw_ratio >= 0.65 {
        c.warning.fg
    } else {
        c.icon_muted
    };
    let usage_label = format!(
        "Context usage: {} / {} tokens ({pct}%)",
        format_tokens(used_tokens),
        format_tokens(max_tokens),
    );
    k.interactive(row().size(28.0, 28.0).center())
        .key("context-usage")
        .radius(k.radius.sm)
        .help(usage_label.clone())
        .on_press(|s: &mut AppState, tx: &mut Tx| s.open_context(tx))
        .child(
            ProgressCircle::new(display_ratio)
                .size(18.0)
                .thickness(2.0)
                .color(ring_color)
                .track_color(c.border_base)
                .label("Context usage")
                .value_text(usage_label)
                .build(k),
        )
}

/// How much of `window` is used as of `now`: once its reset time passes, it starts over.
fn window_used(window: &UsageWindow, now: u64) -> u8 {
    match window.resets_at {
        Some(at) if at <= now => 0,
        _ => window.used_percent.min(100),
    }
}

/// Muted while there's room, amber from 75% and red from 90%.
fn usage_color(used: u8, k: &Kit) -> Color {
    let c = &k.c;
    if used >= 90 {
        c.danger.fg
    } else if used >= 75 {
        c.warning.fg
    } else {
        c.icon_muted
    }
}

/// When `window` resets, e.g. `resets in 2h 14m`; `None` when it doesn't say or has reset.
fn window_reset(window: &UsageWindow, now: u64) -> Option<String> {
    let until = format_until(window.resets_at?, now)?;
    Some(format!("resets in {until}"))
}

/// One line describing a window, e.g. "5-hour limit: 9% used · resets in 2h 14m".
fn window_summary(window: &UsageWindow, now: u64) -> String {
    let used = window_used(window, now);
    match window_reset(window, now) {
        Some(reset) => format!("{}: {used}% used · {reset}", window.name),
        None => format!("{}: {used}% used", window.name),
    }
}

/// How much usage the composer footer has room for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UsageRoom {
    /// A meter per limit window.
    All,
    /// Only the window closest to its limit.
    Tightest,
    /// None: the inspector still shows them.
    None,
}

impl UsageRoom {
    /// What fits in a composer footer `width` points wide, next to the model and effort
    /// pickers, the context ring and the send button.
    fn for_footer(width: f32) -> Self {
        if width >= 600.0 {
            Self::All
        } else if width >= 460.0 {
            Self::Tightest
        } else {
            Self::None
        }
    }
}

/// The width of the composer footer: the thread pane (measured when laid out, else derived from
/// the window minus open side panes and document split), less the composer's margins and padding,
/// capped like the composer.
fn composer_footer_width(s: &AppState, cx: &Cx<AppState>) -> f32 {
    let pane = cx.layout_with("thread-pane", |r| r[2]).unwrap_or_else(|| {
        let side = |pane: &PaneState| if pane.is_open() { pane.width() } else { 0.0 };
        let main = cx.window_size().0 - side(&s.sidebar) - side(&s.inspector) - 16.0;
        if s.open_doc.is_some() && !s.doc_expanded {
            main * s.doc_split_ratio
        } else {
            main
        }
    });
    (pane - 48.0).min(780.0) - 28.0
}

/// The current harness's subscription usage, in the composer footer: a slim bar per window
/// that limits the model called `model` (5-hour, weekly, …), with the details on hover.
fn usage_meters(usage: &UsageLimits, model: &str, room: UsageRoom, k: &Kit) -> Option<El> {
    let c = &k.c;
    let now = unix_now();
    let windows = usage.windows_for(model);
    let windows: Vec<&UsageWindow> = match room {
        UsageRoom::All => windows.collect(),
        UsageRoom::Tightest => windows
            .max_by_key(|w| window_used(w, now))
            .into_iter()
            .collect(),
        UsageRoom::None => return None,
    };
    if windows.is_empty() {
        return None;
    }
    let meters = windows.into_iter().map(|window| {
        let used = window_used(window, now);
        let color = usage_color(used, k);
        let summary = window_summary(window, now);
        let bar = Progress::new(Some(f32::from(used) / 100.0))
            .height(4.0)
            .color(color)
            .track_color(c.border_base)
            .value_text(summary.clone())
            .build(k);
        row()
            .key(format!("usage-meter-{}", window.label))
            .gap(5.0)
            .center_y()
            .help(summary)
            .child(
                text(window.label.clone())
                    .font(k.ty.small)
                    .color(c.text_faint),
            )
            .child(col().w(32.0).child(bar))
            .child(
                text(format!("{used}%"))
                    .font(k.ty.small)
                    .color(if used >= 75 { color } else { c.text_muted }),
            )
    });
    Some(
        row()
            .key("usage-limits")
            .role("group")
            .label(format!(
                "{} usage limits",
                provider_label(usage.harness, usage.provider)
            ))
            .gap(10.0)
            .center_y()
            .children(meters),
    )
}

/// The inspector's usage section: every provider's limits as labelled bars with reset times.
fn usage_section(s: &AppState, k: &Kit) -> Option<El> {
    let c = &k.c;
    let now = unix_now();
    let mut known = s.usage.iter().filter(|u| !u.windows.is_empty()).peekable();
    known.peek()?;
    let groups = known.map(|usage| {
        let provider_key = format!("{}-{}", usage.harness.id(), usage.provider.id());
        let glyph = provider_icon(usage.harness, usage.provider)
            .map(|glyph| icon(glyph, 12.0).color(c.icon_muted).a11y_hidden());
        let name = row().gap(6.0).center_y().children(glyph).child(
            text(provider_label(usage.harness, usage.provider))
                .font(k.ty.small_medium)
                .color(c.text_base),
        );
        let mut header = row().w_full().justify_between().center_y().child(name);
        if let Some(plan) = &usage.plan {
            header = header.child(
                Badge::new(capitalize(plan))
                    .variant(BadgeVariant::Subtle)
                    .build(k),
            );
        }
        let mut group = None;
        let bars = usage.windows.iter().flat_map(|window| {
            let used = window_used(window, now);
            let value = match window_reset(window, now) {
                Some(reset) => format!("{used}% · {reset}"),
                None => format!("{used}%"),
            };
            let name = window.group.as_ref().map(|group| group.name.as_str());
            // Models with an allowance of their own go under their name.
            let heading = name.filter(|_| name != group).map(|name| {
                text(name.to_owned())
                    .font(k.ty.small)
                    .color(c.text_faint)
                    .key(format!("usage-{provider_key}-{name}"))
            });
            group = name;
            let bar = Progress::new(Some(f32::from(used) / 100.0))
                .label(window.name.clone())
                .show_value()
                .value_text(value)
                .height(6.0)
                .color(usage_color(used, k))
                .track_color(c.border_base)
                .build(k)
                .key(format!(
                    "usage-{provider_key}-{}-{}",
                    name.unwrap_or_default(),
                    window.label
                ));
            heading.into_iter().chain([bar])
        });
        col()
            .key(format!("usage-{provider_key}"))
            .w_full()
            .gap(10.0)
            .child(header)
            .children(bars)
    });
    Some(
        col()
            .key("usage-section")
            .w_full()
            .gap(14.0)
            .child(text("Usage Limits").font(k.ty.ui_medium).color(c.text_base))
            .children(groups),
    )
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The thread's queued prompts, stacked above the composer as in Amp and OpenCode: each
/// runs when the turn before it finishes, and can be taken back until then.
/// The prompts waiting above the composer: ones sent into the running turn ("Steering",
/// until the agent reads them) and ones queued for after it, which can be sent in now.
fn queued_stack(thread: &ThreadSnapshot, running: bool, k: &Kit) -> Option<El> {
    if thread.queued.is_empty() {
        return None;
    }
    let c = &k.c;
    let rows = thread.queued.iter().map(|prompt| {
        let (thread_id, prompt_id) = (thread.id.clone(), prompt.id.clone());
        let steer_now = (running && !prompt.steering).then(|| {
            let (thread_id, prompt_id) = (thread_id.clone(), prompt_id.clone());
            IconButton::new(glyph::SEND)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .label("Send to the running agent now")
                .on_press(move |s: &mut AppState| s.steer_queued(&thread_id, &prompt_id))
                .build(k)
                .key(format!("queued-steer-{}", prompt.id))
        });
        let badge = if prompt.steering {
            Badge::new("Steering").variant(BadgeVariant::Neutral)
        } else {
            Badge::new("Queued").variant(BadgeVariant::Subtle)
        };
        let images = images_label(prompt.attachments.len());
        let plain = plain_thread_links(&prompt.text);
        let first_line = plain
            .lines()
            .find(|l| !l.trim().is_empty())
            .or(images.as_deref())
            .unwrap_or("");
        let remove = IconButton::new(glyph::REMOVE)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label("Remove queued prompt")
            .on_press(move |s: &mut AppState| {
                s.remove_queued(&thread_id, &prompt_id);
            })
            .build(k)
            .key(format!("queued-remove-{}", prompt.id));
        row()
            .key(format!("queued-{}", prompt.id))
            .w_full()
            .px(12.0)
            .py(4.0)
            .gap(8.0)
            .center_y()
            .child(badge.build(k))
            .children(prompt.from.as_ref().map(|from| {
                from_thread(
                    from,
                    Some(thread.workspace.as_str()),
                    format!("queued-from-{}", prompt.id),
                    k,
                )
            }))
            .child(
                text(first_line.trim().to_owned())
                    .font(k.ty.ui)
                    .color(c.text_muted)
                    .max_lines(1)
                    .grow(1.0)
                    .min_w(0.0),
            )
            .children(steer_now)
            .child(remove)
    });
    let steering = thread.queued.iter().any(|p| p.steering);
    let queued = thread
        .queued
        .iter()
        .any(|p| !p.steering && p.from.is_none());
    let hint = match (steering, queued) {
        (true, false) => "The agent reads these after its current step",
        (false, true) => "↑ to edit the last one",
        (false, false) => "Waiting for the current turn",
        (true, true) => "Steering: read after the agent's current step · ↑ edits the last queued",
    };
    let hint = text(hint)
        .font(k.ty.small)
        .color(c.text_faint)
        .px(12.0)
        .pb(2.0);
    Some(
        col()
            .key("queued-prompts")
            .role("list")
            .label("Queued prompts")
            .w_full()
            .max_w(740.0)
            .py(6.0)
            .gap(2.0)
            .radius(12.0)
            .fill(c.layer_02)
            .border(1.0, c.border_weak)
            .children(rows)
            .child(hint),
    )
}

/// Over the composer after a first Esc while a turn runs.
fn stop_hint(k: &Kit) -> El {
    let c = &k.c;
    row()
        .key("stop-hint")
        .role("status")
        .w_full()
        .max_w(780.0)
        .px(14.0)
        .pb(6.0)
        .center_y()
        .child(
            text("Press Esc again to stop the turn")
                .font(k.ty.small)
                .color(c.text_muted)
                .max_lines(1),
        )
}

/// Over the composer while it edits an earlier prompt (`e`).
fn editing_banner(k: &Kit) -> El {
    let c = &k.c;
    row()
        .key("editing-banner")
        .role("status")
        .w_full()
        .max_w(780.0)
        .px(14.0)
        .pb(6.0)
        .gap(8.0)
        .center_y()
        .child(icon(glyph::RENAME, 14.0).color(c.icon_muted).a11y_hidden())
        .child(
            text("Editing an earlier message: sending replaces it and everything after")
                .font(k.ty.small)
                .color(c.text_muted)
                .max_lines(1)
                .shrink()
                .min_w(0.0),
        )
        .child(rune::spacer())
        .child(text("Esc cancels").font(k.ty.small).color(c.text_faint))
}

/// What the transcript says when there's nothing in it.
fn empty_state(s: &AppState, model: Option<&str>) -> (String, String) {
    match s.connection {
        ConnectionState::Connecting => (
            "Connecting to armadad…".into(),
            format!(
                "Start it with `cargo run -p armadad` (expected at {}).",
                s.daemon_addr
            ),
        ),
        ConnectionState::Reconnecting => (
            "Lost armadad".into(),
            format!("Reconnecting to {}…", s.daemon_addr),
        ),
        _ if s.workspaces.is_empty() => (
            "Open a workspace".into(),
            "Press ⌘O and type a folder on armadad's machine.".into(),
        ),
        _ => (
            "Start a conversation".into(),
            match model {
                Some(model) => {
                    format!(
                        "Talking to {model} · @ references a file or thread · / or ⌘K for commands"
                    )
                }
                None => "Loading models…".into(),
            },
        ),
    }
}

/// The thin bar shown under the composer while navigating messages (`Esc`).
fn mode_bar(s: &AppState, k: &Kit) -> Option<El> {
    if !matches!(s.mode, Mode::Navigate(_)) {
        return None;
    }
    let c = &k.c;
    let (hint, color) = if s.confirm_rollback.is_some() {
        (
            "r again rolls back to here, dropping what came after · any other key cancels",
            c.warning.fg,
        )
    } else {
        (
            "j/k move · ⏎ steps · e edit · f fork · r roll back · i type",
            c.text_faint,
        )
    };
    Some(
        row()
            .key("mode-hint")
            .w_full()
            .h(28.0)
            .px(24.0)
            .gap(8.0)
            .center()
            .child(text("NAVIGATE").font(k.ty.small_medium).color(c.text_muted))
            .child(text(hint).font(k.ty.small).color(color)),
    )
}

/// "+12 −3", in green and red; a side without lines is left out.
pub(crate) fn line_changes(lines: LineChanges, k: &Kit) -> El {
    let side = |sign, n: u64, color| {
        (n > 0).then(|| text(format!("{sign}{n}")).font(k.ty.small).color(color))
    };
    row()
        .gap(4.0)
        .center_y()
        .children(side('+', lines.added, k.c.success.fg))
        .children(side('−', lines.removed, k.c.danger.fg))
}

/// What isn't staged in the shown workspace: "3 files +41 −6", and which in the tooltip.
fn unstaged_view(unstaged: &Unstaged, k: &Kit) -> El {
    let noun = if unstaged.count == 1 { "file" } else { "files" };
    let mut listed = vec!["Not staged:".to_owned()];
    listed.extend(unstaged.files.iter().map(|file| {
        let LineChanges { added, removed } = file.lines;
        match file.new {
            true => format!("{} (new)", file.path),
            false => format!("{} +{added} −{removed}", file.path),
        }
    }));
    let more = unstaged.count.saturating_sub(unstaged.files.len());
    if more > 0 {
        listed.push(format!("and {more} more"));
    }
    row()
        .key("unstaged")
        .pl(4.0)
        .gap(6.0)
        .center_y()
        .help(listed.join("\n"))
        .child(
            text(format!("{} {noun}", unstaged.count))
                .font(k.ty.small)
                .color(k.c.text_faint),
        )
        .child(line_changes(unstaged.lines, k))
}

fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    cx.zoom(s.zoom);
    let shown_accent = s.shown_accent();
    let kit = kit(s.dark, shown_accent);
    let k = &*kit;
    let c = &k.c;
    let mut layer = Vec::new();

    let active = s.current_thread();
    let title = active.map_or("Armada", |t| t.title.as_str());
    let selection = s.current_selection();
    let current_harness = selection.map(|(harness, ..)| harness);
    let current_provider =
        selection.map(|(harness, model, _)| s.model_provider(harness, model));
    let current_effort = selection.map(|(.., effort)| effort);
    let current_model_name =
        selection.map(|(harness, model, _)| s.model_display_name(harness, model));

    let inspector_btn = IconButton::new(glyph::INSPECTOR)
        .variant(IconButtonVariant::GhostMuted)
        .expanded(s.inspector.is_open())
        .label(if s.inspector.is_open() {
            "Hide inspector"
        } else {
            "Show inspector"
        })
        .help("Inspector (⌘])")
        .on_press(|s: &mut AppState| s.inspector.toggle())
        .build(k)
        .key("inspector-toggle");

    // "workspace / thread" breadcrumb, followed by `<icon> <worktree>/<branch>` in secondary
    // color (omitting worktree when in the main checkout, and branch when detached/non-git).
    let workspace_path = active
        .map(|t| t.workspace.clone())
        .or_else(|| s.new_thread_workspace());
    let git_label = workspace_path
        .as_deref()
        .and_then(|path| s.workspace_git_label(path));
    let workspace = workspace_path
        .as_deref()
        .and_then(|path| s.workspaces.iter().find(|w| w.path == path));
    let unstaged = workspace.and_then(|w| w.unstaged.as_ref());
    let git_context = git_label.map(|label| {
        row()
            .key("workspace-git")
            .pl(6.0)
            .gap(4.0)
            .center_y()
            .child(icon(glyph::BRANCH, 13.0).color(c.icon_muted).a11y_hidden())
            .child(text(label).font(k.ty.small).color(c.text_muted))
            .children(unstaged.map(|unstaged| unstaged_view(unstaged, k)))
    });
    let breadcrumb = row()
        .key("breadcrumb")
        .pl(4.0)
        .gap(6.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .children(workspace_path.as_deref().map(|path| {
            row()
                .gap(6.0)
                .center_y()
                .child(
                    text(workspace_name(path).to_owned())
                        .font(k.ty.ui)
                        .color(c.text_muted),
                )
                .child(text("/").font(k.ty.ui).color(c.text_faint))
        }))
        .child(
            text(title.to_owned())
                .font(k.ty.ui_medium)
                .color(c.text_base)
                .truncate_fade()
                .shrink()
                .min_w(0.0),
        )
        .children(git_context);
    let toolbar = Toolbar::new()
        .label(title)
        .leading(breadcrumb)
        .trailing(inspector_btn);

    let mut transcript_inner = col().w_full().max_w(diagrams::COLUMN_MAX_W).gap(16.0);
    // Diagrams take the pane's width inside its padding, as last laid out.
    let room = diagrams::DiagramRoom::new(
        cx.layout_with("transcript", |r| r[2] - 2.0 * TRANSCRIPT_PAD_X),
        REPLY_PAD_X,
    );

    match active.filter(|t| !t.messages.is_empty()) {
        Some(thread) => {
            // Only a card whose content changed rebuilds (typing in the composer rebuilds none).
            let mut last_sender = None;
            let cursor = match &s.mode {
                Mode::Navigate(id) => Some(id.as_str()),
                Mode::Insert => None,
            };
            let accent = theme::accent(k);
            let cursor_color = accent.border.mix(accent.ink, 0.35);
            let reply = transcript::Reply {
                images: s.pictures.shown_in(&thread.id),
                workspace: Some(Rc::from(Path::new(&thread.workspace))),
                room,
                artifacts: &s.artifacts,
                open_artifact: s.open_artifact_id(),
            };
            let running = running_turn(&thread.messages);
            let turn = running.map_or(&[][..], |start| &thread.messages[start..]);
            let hidden = turn.first().is_some_and(|m| s.hidden_steps.contains(&m.id));
            let parts = turn.iter().flat_map(|m| &m.parts);
            let count = parts.filter(|part| transcript::is_step(part)).count();
            for (i, msg) in thread.messages.iter().enumerate() {
                let harness = msg.harness.unwrap_or(HarnessKind::Claude);
                let provider = msg.model.as_deref().map_or(ModelProvider::Native, |model| {
                    s.model_provider(harness, model)
                });
                let header = msg.role == MessageRole::Assistant && {
                    let sender = (harness, provider);
                    let changed = last_sender.is_some_and(|prev| prev != sender);
                    last_sender = Some(sender);
                    changed
                };
                let open = s.open_parts.get(&msg.id);
                let model = message_model(s, msg);
                let copied_code = s
                    .copied_code_state
                    .is_copied()
                    .then_some(s.copied_code.as_ref())
                    .flatten()
                    .filter(|(id, _)| id == &msg.id)
                    .map(|(_, block)| *block);
                let view = transcript::View {
                    steps: if running.is_some_and(|start| i >= start) {
                        // Only the status line says how many.
                        let count = if msg.streaming { count } else { 0 };
                        transcript::Steps::Live { count, hidden }
                    } else {
                        let open = s.open_steps.contains(&msg.id);
                        transcript::Steps::Settled { open }
                    },
                    // Only a running turn shows the clock, so only it rebuilds as it ticks.
                    now: if msg.streaming { s.now } else { 0 },
                    live_speed: msg.streaming
                        && composer_footer_width(s, cx) >= transcript::LIVE_SPEED_MIN_W,
                    copied_code,
                };
                // A message with images rebuilds as they arrive and decode.
                let shows_images = !msg.attachments.is_empty()
                    || (msg.role == MessageRole::Assistant && msg.content.contains("!["));
                // A message with diagrams rebuilds when the room for them changes.
                let shows_diagrams =
                    msg.role == MessageRole::Assistant && transcript::has_diagram(msg);
                let memo_key = format!("msg-{}", msg.id);
                let shows_math = transcript::has_math(msg);
                let math_ver = shows_math.then(|| rune_kit::math::version(&memo_key));
                let art_ver =
                    transcript::artifact_card_version(msg, &s.artifacts, s.open_artifact_id());
                let card = rune::memo(
                    memo_key.clone(),
                    (
                        transcript::fingerprint(msg),
                        open,
                        &model,
                        provider,
                        header,
                        view,
                        (s.dark, shown_accent),
                        shows_images.then_some(s.pictures.rev),
                        shows_diagrams.then_some(room),
                        math_ver,
                        art_ver,
                    ),
                    || {
                        let build = || {
                            message_card(
                                msg,
                                open,
                                &model,
                                provider,
                                header,
                                view,
                                &s.pictures,
                                &reply,
                                k,
                            )
                        };
                        if shows_math {
                            rune_kit::math::collect(&memo_key, build)
                        } else {
                            build()
                        }
                    },
                );
                // The navigation cursor: a bar in the gutter, outside the cached card.
                let on_cursor = cursor == Some(msg.id.as_str());
                let bar = on_cursor.then(|| {
                    el().w(3.0)
                        .radius(1.5)
                        .fill(cursor_color)
                        .pin(Some(-14.0), Some(0.0), None, Some(0.0))
                        .a11y_hidden()
                });
                transcript_inner = transcript_inner.child(
                    col()
                        .key(turn_key(&msg.id))
                        .w_full()
                        .child(card)
                        .children(bar),
                );
            }
        }
        None => {
            let (headline, hint) = empty_state(s, current_model_name.as_deref());
            transcript_inner = transcript_inner.child(
                col()
                    .key("empty-state")
                    .w_full()
                    .py(56.0)
                    .items_center()
                    .gap(8.0)
                    .child(icon(glyph::PROMPT, 22.0).color(c.icon_muted))
                    .child(text(headline).font(k.ty.body_medium).color(c.text_base))
                    .child(text(hint).font(k.ty.small).color(c.text_muted)),
            );
        }
    }

    let transcript_viewport = col()
        .key("transcript")
        .w_full()
        .h_full()
        .min_h(0.0)
        .px(TRANSCRIPT_PAD_X)
        .py(20.0)
        .items_center()
        .scroll(ScrollSpec { stick_bottom: true })
        .on_scroll_offset_state(|s: &mut AppState, pos, tx| {
            let has_messages = s
                .current_thread()
                .is_some_and(|t| !t.messages.is_empty());
            let id = s.selected_thread.clone();
            s.transcript_scroll.observe(&id, has_messages, pos);
            tx.live_only();
        })
        .child(transcript_inner);

    let transcript = rune_kit::scroll_bar(
        k,
        "transcript",
        TRANSCRIPT_SCROLL_KEY,
        transcript_viewport,
    )
            .w_full()
            .grow(1.0)
            .min_h(0.0);

    let has_draft = !s.draft.text.trim().is_empty() || !s.draft_images.is_empty();
    let accent = theme::accent(k);
    // Grey and quiet while empty, the accent's ink once there's something to send.
    let (send_fill, send_hover, send_arrow) = if has_draft {
        (accent.solid, accent.solid_hover, accent.on_solid)
    } else {
        (c.icon_muted, c.icon_muted, c.bg_base)
    };
    let send_btn = row()
        .key("send-button")
        .role("button")
        .label("Send message")
        .focusable(true)
        .size(32.0, 32.0)
        .radius(16.0)
        .center()
        .fill(send_fill)
        .hover(send_hover)
        .on_press(|s: &mut AppState| s.submit_prompt())
        .child(icon(glyph::SEND, 16.0).color(send_arrow));

    // Without the model's window (e.g. before the catalog arrives) there's nothing to measure.
    let context_ring = selection
        .and_then(|(harness, model, _)| s.model_context_window(harness, model))
        .map(|window| context_ring(active, &s.draft.text, window, k));
    let room = UsageRoom::for_footer(composer_footer_width(s, cx));
    let usage_meters = current_harness
        .zip(current_provider)
        .and_then(|(harness, provider)| s.usage_for(harness, provider))
        .and_then(|usage| {
            let model = current_model_name.as_deref().unwrap_or_default();
            usage_meters(usage, model, room, k)
        });

    let model_glyph = current_harness
        .zip(current_provider)
        .and_then(|(harness, provider)| provider_icon(harness, provider))
        .unwrap_or(glyph::MODEL);
    let model_label = current_model_name.unwrap_or_else(|| "Loading models…".into());
    let model_picker = row()
        .key("model-shower")
        .role("button")
        .label(format!("Model: {model_label}. Click to switch"))
        .focusable(true)
        .px(6.0)
        .py(4.0)
        .radius(k.radius.sm)
        .gap(6.0)
        .center_y()
        .hover(c.hover)
        .on_press(|s: &mut AppState, tx: &mut Tx| s.open_model_menu(tx))
        .child(icon(model_glyph, 14.0).color(c.icon_muted).a11y_hidden())
        .child(text(model_label).font(k.ty.ui_medium).color(c.text_muted));

    let mut left_controls = row().gap(4.0).center_y().child(model_picker);
    if let Some(effort) = current_effort {
        let effort_picker = row()
            .key("effort-shower")
            .role("button")
            .label(format!("Effort: {}. Click to change", effort.label()))
            .focusable(true)
            .px(6.0)
            .py(4.0)
            .radius(k.radius.sm)
            .gap(5.0)
            .center_y()
            .hover(c.hover)
            .on_press(|s: &mut AppState, tx: &mut Tx| s.open_effort_menu(tx))
            .child(
                icon(effort_icon(effort), 13.0)
                    .color(c.icon_muted)
                    .a11y_hidden(),
            )
            .child(
                text(effort.label())
                    .font(k.ty.ui_medium)
                    .color(c.text_muted),
            );
        left_controls = left_controls.child(effort_picker);
    }

    let composer_footer = row()
        .key("composer-footer")
        .w_full()
        .pt(6.0)
        .center_y()
        .justify_between()
        .child(left_controls)
        .child(
            row()
                .gap(8.0)
                .center_y()
                .children(usage_meters)
                .children(context_ring)
                .child(send_btn),
        );

    let composer_box = col()
        .key("composer-box")
        .on_focus_within_change(|s: &mut AppState, within, _: &mut Tx| {
            if within {
                s.mode = Mode::Insert;
            }
        })
        .w_full()
        .max_w(780.0)
        .px(14.0)
        .pt(12.0)
        .pb(10.0)
        .radius(18.0)
        .fill(c.bg_base)
        .border(
            if s.drop_hover { 2.0 } else { 1.0 },
            if s.drop_hover {
                accent.border
            } else {
                c.border_base
            },
        )
        .children(draft_images(s, k))
        .child(
            TextArea::new(&s.draft)
                .label("Message composer")
                .placeholder("")
                .plain()
                .auto_grow(2, 8)
                .width(None)
                .on_edit(|s: &mut AppState| &mut s.draft)
                .spans(mentions::draft_spans(s, k))
                .pill_style(mentions::chip(k))
                .on_change(|s: &mut AppState, tx: &mut Tx| {
                    s.sync_slash_menu(tx);
                    s.sync_mention();
                })
                .on_submit(|s: &mut AppState, _| s.submit_prompt())
                .on_input_paste(|s: &mut AppState, content, _: &mut Tx| {
                    s.paste_into_composer(content)
                })
                .on_key_preview(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
                    if s.mention_key(ev) {
                        return true;
                    }
                    let plain = ev.mods == rune::Mods::default();
                    if plain && ev.key == rune::Key::Backspace && s.draft.text.is_empty() {
                        // Backspace in an empty draft takes back its last image.
                        return s.draft_images.pop().is_some();
                    }
                    if plain && ev.key == rune::Key::Tab && s.queue_prompt() {
                        return true;
                    }
                    if ev.key == rune::Key::Up && plain && s.recall_queued() {
                        return true;
                    }
                    s.current_thread().is_some()
                        && s.scroll_transcript_key(ev, s.draft.text.is_empty(), false, tx)
                })
                .build(k)
                .key("composer-input"),
        )
        .child(composer_footer);

    let nav_mode = mode_bar(s, k);
    let composer_wrap = col()
        .w_full()
        .px(24.0)
        .pb(if nav_mode.is_some() { 4.0 } else { 18.0 })
        .pt(8.0)
        .items_center()
        .children(active.and_then(|t| subagents::card(s, t, k)))
        .children(active.and_then(|t| queued_stack(t, s.turn_running(), k)))
        .children(s.editing.as_ref().map(|_| editing_banner(k)))
        .children(s.stop_hint_shown().then(|| stop_hint(k)))
        .child(composer_box);

    let thread_pane = col()
        .key("thread-pane")
        .w_full()
        .h_full()
        .min_h(0.0)
        .on_drop_files(|s: &mut AppState, paths: &[PathBuf], tx: &mut Tx| s.drop_files(paths, tx))
        .on_drop_hover(|s: &mut AppState, over, _: &mut Tx| s.drop_hover = over)
        .child(transcript)
        .child(composer_wrap)
        .children(nav_mode);

    let main_w = cx.layout_with("doc-split", |r| r[2]).unwrap_or_else(|| {
        let side = |pane: &PaneState| if pane.is_open() { pane.width() } else { 0.0 };
        (cx.window_size().0 - side(&s.sidebar) - side(&s.inspector) - 16.0).max(0.0)
    });
    s.main_pane_narrow.set(main_w > 0.0 && main_w < 680.0);

    let main_pane = match &s.open_doc {
        None => thread_pane,
        Some(doc) if s.doc_expanded => doc_viewer::view(s, doc, cx, k),
        Some(doc) => SplitPane::horizontal(
            s.doc_split_ratio,
            thread_pane,
            doc_viewer::view(s, doc, cx, k),
        )
        .key("doc-split")
        .min_sizes(320.0, 320.0)
        .overlay_below(680.0)
        .overlay_scrim(c.scrim)
        .on_overlay_dismiss(|s: &mut AppState| s.close_doc())
        .label("Resize thread and document panes")
        .on_change(|s: &mut AppState, ratio| s.doc_split_ratio = ratio)
        .on_double_press(|s: &mut AppState| s.doc_split_ratio = doc_viewer::DEFAULT_SPLIT_RATIO)
        .build(k),
    };

    let body = SplitView::new(main_pane)
        .sidebar(
            &s.sidebar,
            |s: &mut AppState| &mut s.sidebar,
            sidebar_view(s, cx, k),
        )
        .inspector(
            &s.inspector,
            |s: &mut AppState| &mut s.inspector,
            inspector_view(s, k),
        )
        .toolbar(toolbar)
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .sidebar_padding(18.0, 10.0)
        .sidebar_toggle(
            SidebarToggle::new()
                .size(ControlSize::Large)
                .shortcut("⌘[")
                .past_lights(16.0)
                .edge(18.0)
                .gap(4.0)
                .in_header(),
        )
        .pane_motion(
            PaneMotion::new()
                .spring(Spring::new(0.28, 0.0))
                .scale_with_width(480.0, 0.15, 0.3)
                .fade_tail(0.15),
        )
        .sidebar_peek(
            SidebarPeek::new()
                .edge(16.0, Duration::from_millis(40))
                .toggle_delay(Duration::from_millis(80))
                .below(56.0)
                .hold(15.0, Duration::from_millis(100))
                .spring(Spring::new(0.18, 0.0)),
        )
        .reduced_motion(cx.is_reduced_motion())
        .build(k);

    mentions::build_list(s, k, &mut layer);
    artifact_comments::build_selection_pill(s, cx, k, &mut layer);
    doc_viewer::build_popovers(s, cx, k, &mut layer);
    build_overlays(s, k, &mut layer);
    diagrams::build_viewer(s, cx, k, &mut layer);
    images::build_viewer(s, cx, k, &mut layer);
    context::build_inspector(s, k, &mut layer);
    if let Some(notice) = &s.last_notice {
        let toast = match notice.strip_prefix("Error: ") {
            Some(message) => Toast::new("notice", "Error").description(message),
            None => Toast::new("notice", notice.clone()).wrap_title(true),
        };
        let toast = toast
            .on_close(|s: &mut AppState| s.last_notice = None)
            .build(k);
        // Top right, clear of the composer.
        let region = ToastRegion::new().pin(None, Some(64.0), Some(24.0), None);
        layer.push(region.toast(toast).build(k));
    }

    // Files may have changed while the user was elsewhere.
    rune_kit::root(body, layer).on_window_focus(|s: &mut AppState, focused, _: &mut Tx| {
        if focused {
            s.refresh_workspace();
            s.reload_doc();
        }
    })
}

/// Space between the transcript pane's sides and what it shows.
const TRANSCRIPT_PAD_X: f32 = 24.0;
/// Space each side of an assistant reply in the reading column.
const REPLY_PAD_X: f32 = 4.0;

/// Ctrl+O, the literal Control key (not ⌘): hides or shows the running turn's steps, or opens
/// or folds the latest turn's.
static TOGGLE_STEPS: LazyLock<Chord> =
    LazyLock::new(|| Chord::parse("ctrl+o").expect("a valid chord"));

/// Ctrl+S, the literal Control key: folds or opens the thread's subagents.
static TOGGLE_SUBAGENTS: LazyLock<Chord> =
    LazyLock::new(|| Chord::parse("ctrl+s").expect("a valid chord"));

/// The zoom levels ⌘+ and ⌘- step through, as in Chromium.
const ZOOM_STEPS: [f32; 11] = [0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];

/// The zoom Armada starts at and ⌘0 goes back to, one of [`ZOOM_STEPS`].
const DEFAULT_ZOOM: f32 = 1.1;

/// The zoom step after `zoom` in direction `dir` (+1 in, -1 out), staying at the ends.
fn next_zoom(zoom: f32, dir: i32) -> f32 {
    let at = ZOOM_STEPS
        .iter()
        .position(|z| (z - zoom).abs() < 1e-3)
        .unwrap_or(5);
    let next = at
        .saturating_add_signed(dir as isize)
        .min(ZOOM_STEPS.len() - 1);
    ZOOM_STEPS[next]
}

/// Distance one Up/Down arrow or `j`/`k` press scrolls the transcript (points).
const TRANSCRIPT_SCROLL_STEP: f32 = 64.0;

impl AppState {
    fn glide_transcript(&mut self, delta: f32, tx: &mut Tx) {
        let target = self.transcript_scroll.target(delta);
        if self
            .current_thread()
            .is_some_and(|t| !t.messages.is_empty())
        {
            self.transcript_scroll.record(&self.selected_thread, target);
        }
        tx.scroll_to_with_hand(
            TRANSCRIPT_SCROLL_KEY,
            0.0,
            target,
            rune::WheelCurve::FAST_START_SPRING,
        );
        tx.live_only();
    }

    /// Smoothly glides the transcript on plain PageUp/PageDown, Up/Down (when `allow_arrows`),
    /// and `j`/`k` (when `allow_vim`).
    fn scroll_transcript_key(
        &mut self,
        ev: &KeyEvent,
        allow_arrows: bool,
        allow_vim: bool,
        tx: &mut Tx,
    ) -> bool {
        if ev.mods != rune::Mods::default() {
            return false;
        }
        let delta = match &ev.key {
            rune::Key::PageUp => -self.transcript_scroll.page_step(),
            rune::Key::PageDown => self.transcript_scroll.page_step(),
            rune::Key::Up if allow_arrows => -TRANSCRIPT_SCROLL_STEP,
            rune::Key::Down if allow_arrows => TRANSCRIPT_SCROLL_STEP,
            rune::Key::Text(t) if allow_vim && t == "k" => -TRANSCRIPT_SCROLL_STEP,
            rune::Key::Text(t) if allow_vim && t == "j" => TRANSCRIPT_SCROLL_STEP,
            _ => return false,
        };
        self.glide_transcript(delta, tx);
        true
    }
}

/// Keys nothing else took: Enter goes to the composer, and arrows / `j` / `k` / Page Up /
/// Page Down scroll the transcript.
fn on_key(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let free = matches!(s.overlay, ActiveOverlay::None)
        && s.renaming.is_none()
        && s.current_thread().is_some();
    if !free {
        return false;
    }
    if ev.key == rune::Key::Enter && ev.mods == rune::Mods::default() {
        s.focus_composer(tx);
        return true;
    }
    s.scroll_transcript_key(ev, true, s.mode == Mode::Insert, tx)
}

fn on_key_capture(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key == rune::Key::Escape && ev.mods == rune::Mods::default() && s.escape(tx) {
        return true;
    }
    if matches!(s.overlay, ActiveOverlay::None) && s.renaming.is_none() && s.navigate_key(ev, tx) {
        return true;
    }
    // ⌘+ arrives as ⌘= (Shift or not) on most layouts. Let the image preview handle its own zoom.
    if !matches!(s.overlay, ActiveOverlay::Image { .. }) {
        if !ev.mods.alt && (ev.is_command('=') || ev.is_command('+')) {
            s.zoom = next_zoom(s.zoom, 1);
            return true;
        }
        if !ev.mods.alt && (ev.is_command('-') || ev.is_command('_')) {
            s.zoom = next_zoom(s.zoom, -1);
            return true;
        }
        if !ev.mods.alt && !ev.mods.shift && ev.is_command('0') {
            s.zoom = DEFAULT_ZOOM;
            return true;
        }
    }
    if TOGGLE_STEPS.matches_tx(ev, tx) {
        s.toggle_latest_steps();
        return true;
    }
    if TOGGLE_SUBAGENTS.matches_tx(ev, tx) {
        s.toggle_subagents();
        return true;
    }
    let no_overlay = matches!(s.overlay, ActiveOverlay::None) && s.renaming.is_none();
    if no_overlay && ev.is_command('s') && !ev.mods.shift && !ev.mods.alt && s.editing_artifact() {
        s.save_edit_artifact(false);
        return true;
    }
    if no_overlay && ev.is_command('e') && !ev.mods.shift && !ev.mods.alt && s.toggle_edit_artifact(tx) {
        return true;
    }
    if no_overlay && ev.is_command('m') && ev.mods.shift && !ev.mods.alt && s.trigger_comment_shortcut(tx) {
        return true;
    }
    if no_overlay && ev.is_command('e') && ev.mods.shift && !ev.mods.alt && s.toggle_doc_expand() {
        return true;
    }
    if ev.is_command('p') && !ev.mods.shift && !ev.mods.alt {
        s.open_thread_picker(tx);
        return true;
    }
    if ev.is_command('k') && !ev.mods.shift && !ev.mods.alt {
        s.open_command_menu(tx);
        return true;
    }
    // ⌘[ and ⌘] toggle the panes on their side.
    let side = |bracket| ev.is_command(bracket) && !ev.mods.shift && !ev.mods.alt && !ev.mods.ctrl;
    if side(']') {
        s.inspector.toggle();
        return true;
    }
    if side('[') || shell::is_sidebar_toggle(ev) {
        s.sidebar.toggle();
        return true;
    }
    if ev.is_command('i') && ev.mods.alt {
        s.inspector.toggle();
        return true;
    }
    if ev.is_command('n') && !ev.mods.shift && !ev.mods.alt {
        s.close_overlay(tx);
        s.create_thread();
        return true;
    }
    if ev.is_command('o') && !ev.mods.shift && !ev.mods.alt {
        s.open_workspace_menu(tx);
        return true;
    }
    if ev.is_command('f') && ev.mods.shift && !ev.mods.alt {
        s.close_overlay(tx);
        s.fork_current_thread();
        return true;
    }
    false
}

/// The workspace to open when Armada starts: its first argument, `$ARMADA_WORKSPACE`, or the
/// directory it started in (unless that's `/`, as when launched from Finder).
fn launch_workspace() -> Option<String> {
    std::env::args()
        .nth(1)
        .filter(|arg| !arg.starts_with('-'))
        .or_else(|| std::env::var("ARMADA_WORKSPACE").ok())
        .or_else(|| {
            let cwd = std::env::current_dir().ok()?;
            (cwd.parent().is_some()).then(|| cwd.display().to_string())
        })
        .filter(|path| !path.trim().is_empty())
}

/// How often the daemon bridge pings armadad to measure round-trip latency.
const PING_INTERVAL: Duration = Duration::from_secs(5);

fn write_request(writer: &mut TcpStream, req: &ClientRequest) -> bool {
    let Ok(mut line) = serde_json::to_string(req) else {
        return true;
    };
    line.push('\n');
    writer.write_all(line.as_bytes()).is_ok() && writer.flush().is_ok()
}

/// Connects to armadad and keeps reconnecting; each connection lists armadad's state,
/// opens `workspace` (if any), and periodically pings armadad to record RTT.
fn start_daemon_bridge(addr: String, workspace: Option<String>, handle: AppHandle<AppState>) {
    std::thread::spawn(move || {
        loop {
            let Ok(stream) = TcpStream::connect(&addr) else {
                std::thread::sleep(Duration::from_millis(1500));
                continue;
            };
            let _ = stream.set_nodelay(true);
            let Ok(mut writer) = stream.try_clone() else {
                std::thread::sleep(Duration::from_millis(1500));
                continue;
            };

            let (cmd_tx, cmd_rx) = mpsc::channel::<ClientRequest>();
            let _ = cmd_tx.send(ClientRequest::ListState);
            if let Some(path) = &workspace {
                let _ = cmd_tx.send(ClientRequest::OpenWorkspace { path: path.clone() });
            }
            let opened = workspace.clone();
            handle.update(move |s, tx| {
                s.cmd_tx = Some(cmd_tx);
                if let Some(path) = opened {
                    s.pending_workspace = Some((path, false));
                }
                tx.instant();
            });

            let inflight_ping: Arc<Mutex<Option<(u64, Instant)>>> = Arc::new(Mutex::new(None));
            let writer_ping = Arc::clone(&inflight_ping);
            std::thread::spawn(move || {
                let mut seq = 1u64;
                let mut next_ping = Instant::now();
                loop {
                    let wait = next_ping.saturating_duration_since(Instant::now());
                    match cmd_rx.recv_timeout(wait) {
                        Ok(req) => {
                            if !write_request(&mut writer, &req) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let ping = ClientRequest::Ping { seq };
                            *writer_ping.lock().unwrap() = Some((seq, Instant::now()));
                            seq += 1;
                            next_ping = Instant::now() + PING_INTERVAL;
                            if !write_request(&mut writer, &ping) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                let _ = writer.shutdown(Shutdown::Both);
            });

            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<ServerEvent>(trimmed) {
                    Ok(ServerEvent::Pong { seq }) => {
                        let rtt = inflight_ping
                            .lock()
                            .unwrap()
                            .take_if(|(id, _)| *id == seq)
                            .map(|(_, sent)| sent.elapsed());
                        if let Some(rtt) = rtt {
                            handle.update_if(move |s, _| s.record_rtt(rtt));
                        }
                    }
                    Ok(event) => {
                        handle.update_if(move |s, tx| {
                            let changed = s.apply_server_event(event);
                            s.sync_thread_scroll(tx);
                            // A reply that finishes, or a thread that arrives, while shown is read.
                            s.mark_seen();
                            s.fetch_pictures();
                            if s.clock_running() {
                                tx.request_poll(); // starts the clock
                            }
                            changed
                        });
                    }
                    Err(err) => {
                        eprintln!("armada-ui: failed to decode armadad event: {err}");
                        handle.update(move |s, _| {
                            s.last_notice = Some(
                                "armadad speaks another protocol version: rebuild and restart it."
                                    .into(),
                            );
                        });
                    }
                }
            }

            // Keep showing what armadad last sent, but send nothing until it's back.
            handle.update(|s, _| {
                if s.connection == ConnectionState::Connected {
                    s.connection = ConnectionState::Reconnecting;
                }
                s.daemon_rtt = None;
                s.cmd_tx = None;
                s.pending_select = None;
                s.pending_workspace = None;
                s.on_disconnect_doc();
            });
            std::thread::sleep(Duration::from_millis(1000));
        }
    });
}

fn build_app() -> App<AppState> {
    let chrome = Chrome {
        full_size_content: true,
        traffic_lights: Some((16.0, 25.0)),
        drag_regions: true,
    };

    // Scenes start from the demo data; `demo` alone shows it as is.
    let spec = AppSpec {
        fonts: UI_FONTS,
        families: UI_FAMILIES,
        scenes: &[
            ("demo", |s: &mut AppState| *s = demo::state()),
            ("inspector", |s: &mut AppState| {
                *s = demo::state();
                s.inspector.toggle();
            }),
            ("connected", |s: &mut AppState| {
                *s = demo::state();
                s.connection = ConnectionState::Connected;
                s.daemon_rtt = Some(Duration::from_millis(12));
                s.inspector.toggle();
            }),
            ("thread-picker", |s: &mut AppState| {
                *s = demo::state();
                let mut q = TextEdit::new("cnv");
                q.focused = true;
                s.overlay = ActiveOverlay::ThreadPicker {
                    query: q,
                    active: 0,
                };
            }),
            ("context", demo::with_context),
            ("context-dark", |s: &mut AppState| {
                demo::with_context(s);
                s.dark = true;
            }),
            ("commands", |s: &mut AppState| {
                *s = demo::state();
                s.overlay = ActiveOverlay::command_menu(CommandMenuMode::Root, 0);
            }),
            ("workspace", |s: &mut AppState| {
                *s = demo::state();
                s.overlay = ActiveOverlay::command_menu(CommandMenuMode::Workspace, 0);
            }),
            ("models", |s: &mut AppState| {
                *s = demo::state();
                s.overlay = s.model_menu();
            }),
            ("openrouter", demo::with_openrouter),
            ("openrouter-models", |s: &mut AppState| {
                demo::with_openrouter(s);
                s.overlay = s.model_menu();
            }),
            ("images", demo::with_images),
            ("code", demo::with_code),
            ("image-viewer", |s: &mut AppState| {
                demo::with_images(s);
                s.overlay = ActiveOverlay::Image {
                    key: (
                        "thread-1".into(),
                        ImageSource::File {
                            path: "out/plot.png".into(),
                        },
                    ),
                    title: "plot.png".into(),
                };
            }),
            ("diagrams", demo::with_diagrams),
            ("diagram-viewer", |s: &mut AppState| {
                demo::with_diagrams(s);
                s.overlay = ActiveOverlay::Diagram {
                    source: demo::BIG_DIAGRAM.into(),
                };
            }),
            ("markdown", demo::with_markdown),
            ("markdown-expanded", |s: &mut AppState| {
                demo::with_markdown(s);
                s.doc_expanded = true;
            }),
            ("markdown-dark", |s: &mut AppState| {
                demo::with_markdown(s);
                s.dark = true;
            }),
            ("math", demo::with_math),
            ("math-dark", |s: &mut AppState| {
                demo::with_math(s);
                s.dark = true;
            }),
            ("artifact", demo::with_artifact),
            ("artifact-expanded", |s: &mut AppState| {
                demo::with_artifact(s);
                s.doc_expanded = true;
            }),
            ("artifact-dark", |s: &mut AppState| {
                demo::with_artifact(s);
                s.dark = true;
            }),
            ("shelves", |s: &mut AppState| {
                *s = demo::state();
                s.show_inactive = true;
                s.show_archived = true;
            }),
            ("effort", |s: &mut AppState| {
                *s = demo::state();
                s.overlay = s.effort_menu();
            }),
            ("branches", |s: &mut AppState| {
                *s = demo::state();
                s.branches = Some(demo::branches());
                s.overlay = ActiveOverlay::command_menu(CommandMenuMode::Worktree, 0);
            }),
            ("accent", |s: &mut AppState| {
                *s = demo::state();
                s.overlay = s.accent_menu();
            }),
            ("accent-dark", |s: &mut AppState| {
                *s = demo::state();
                s.dark = true;
                s.overlay = s.accent_menu();
            }),
            ("streaming", |s: &mut AppState| {
                *s = demo::state();
                let thread = s.current_thread_mut().expect("demo thread");
                thread.messages.extend(demo::streaming_turn());
                thread.status = ThreadStatus::Busy;
                thread.queued = std::iter::once(demo::steering())
                    .chain(demo::queued())
                    .collect();
            }),
            ("thinking", demo::with_thinking),
            ("working", demo::with_working),
            ("working-dark", |s: &mut AppState| {
                demo::with_working(s);
                s.dark = true;
            }),
            ("steps-hidden", |s: &mut AppState| {
                demo::with_thinking(s);
                s.toggle_latest_steps();
            }),
            ("approval", demo::with_approval),
            ("approval-edit", |s: &mut AppState| {
                demo::with_approval(s);
                demo::ask_for_edit(s);
            }),
            ("approval-dark", |s: &mut AppState| {
                demo::with_approval(s);
                s.dark = true;
            }),
            ("approval-declined", |s: &mut AppState| {
                demo::with_approval(s);
                demo::decline(s);
            }),
            ("forks", demo::with_forks),
            ("forks-dark", |s: &mut AppState| {
                demo::with_forks(s);
                s.dark = true;
            }),
            ("compact", |s: &mut AppState| {
                *s = demo::state();
                s.overlay = ActiveOverlay::command_menu(CommandMenuMode::Compact, 0);
            }),
            ("compact-antigravity", |s: &mut AppState| {
                *s = demo::state();
                s.threads[0].harness = HarnessKind::Antigravity;
                s.overlay = ActiveOverlay::command_menu(CommandMenuMode::Compact, 0);
            }),
            ("mention", demo::with_mention),
            ("threads", demo::with_threads),
            ("thread-mention", demo::with_thread_mention),
            ("threads-dark", |s: &mut AppState| {
                demo::with_threads(s);
                s.dark = true;
            }),
            ("mention-dark", |s: &mut AppState| {
                demo::with_mention(s);
                s.dark = true;
            }),
            ("subagents", demo::with_subagents),
            ("subagents-details", |s: &mut AppState| {
                demo::with_subagents(s);
                s.toggle_part("sub-2", 0);
            }),
            ("subagents-done", |s: &mut AppState| {
                demo::with_subagents(s);
                demo::finish_subagents(s);
            }),
            ("expanded", |s: &mut AppState| {
                *s = demo::state();
                s.toggle_steps("msg-2");
                s.toggle_part("msg-2", 8);
            }),
            ("notice", |s: &mut AppState| {
                *s = demo::state();
                s.last_notice = Some("Error: Nanocode runtime exited unexpectedly".into());
            }),
            ("rename", |s: &mut AppState| {
                *s = demo::state();
                let id = s.selected_thread.clone();
                s.start_rename(&id);
            }),
            ("dark", |s: &mut AppState| {
                *s = demo::state();
                s.dark = true;
                s.inspector.toggle();
            }),
        ],
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("Armada", (1120.0, 720.0), AppState::new, view)
    };

    App::new(spec)
        .chrome(chrome)
        .color_scheme(ColorScheme::Light)
        .on_key_capture(on_key_capture)
}

/// Attaches the window's waker to background subsystems managed by `AppState`.
fn setup(s: &mut AppState, wake: rune::Waker) {
    s.math.set_waker(wake);
}

/// Keeps [`AppState::now`] current while the shown thread runs a turn or a subagent, waking
/// at each second so its duration ticks, advances image viewer zoom glides, and repaints once
/// background math renders finish; idle, it asks for nothing.
fn poll(s: &mut AppState, now: f64, tx: &mut Tx) -> bool {
    let mut changed = s.math.changed();
    changed |= s.image_zoom.gliding() && s.image_zoom.poll(now, tx);
    if s.copied_code_state.poll(now) {
        s.copied_code = None;
        changed = true;
    }
    if !s.clock_running() {
        return changed || s.stop_armed.take().is_some();
    }
    // The "Esc again" hint goes once its window has passed.
    let expired = s.stop_armed.is_some() && !s.stop_hint_shown();
    if expired {
        s.stop_armed = None;
    }
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    tx.wake_after(Duration::from_nanos(
        1_000_000_000 - u64::from(wall.subsec_nanos()),
    ));
    changed |= s.now != wall.as_secs();
    s.now = wall.as_secs();
    changed || expired
}

fn main() {
    rune::prewarm_gpu();

    let app = build_app();
    let handle = app.handle();
    let addr = daemon_addr();
    let workspace = launch_workspace();

    // Pictures decode off the UI thread; one that finishes rebuilds what checks readiness.
    let decoded = handle.clone();
    let waker: rune::Waker = Arc::new(move || {
        decoded.update_if(|s: &mut AppState, _| s.pictures.settle());
    });
    // Demo scenes look the same whatever the user picked, and save nothing.
    let stored = (!std::env::args().any(|arg| arg.starts_with("--scene")))
        .then(|| accent::stored(handle.clone()));
    handle.update(move |s, _| {
        s.pictures.set_cache(rune::ImageCache::new(waker));
        if let Some((color, save)) = stored {
            s.accent = color;
            s.save_accent = Some(save);
        }
    });

    app.on_ready(move |_| {
        start_daemon_bridge(addr.clone(), workspace.clone(), handle.clone());
    })
    .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use armada_proto::ContextReport;
    use armada_proto::{MessagePart, QueuedPrompt};
    use rune::{Env, Key, Mods, Runtime};

    /// The app showing the demo data, with nothing connected.
    fn headless() -> Runtime<AppState> {
        let env = Env {
            system_dark: false,
            scale: 2.0,
        };
        let mut rt = build_app().headless_runtime((1120.0, 720.0), env);
        rt.state = demo::state();
        rt.invalidate();
        rt.frame(0.0);
        rt
    }

    /// Shows state changed outside a handler.
    fn redraw(rt: &mut Runtime<AppState>) {
        rt.invalidate();
        rt.frame(1.0 / 60.0);
    }

    /// Connects the app to a stand-in for armadad that receives its requests.
    fn connect(rt: &mut Runtime<AppState>) -> mpsc::Receiver<ClientRequest> {
        let (tx, rx) = mpsc::channel();
        rt.state.cmd_tx = Some(tx);
        rt.state.connection = ConnectionState::Connected;
        rx
    }

    fn cmd_key(ch: char) -> KeyEvent {
        KeyEvent {
            key: Key::Command(ch),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        }
    }

    fn plain_key(key: Key) -> KeyEvent {
        KeyEvent {
            key,
            mods: Mods::default(),
        }
    }

    fn click(rt: &mut Runtime<AppState>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} present"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    fn press(rt: &mut Runtime<AppState>, key: Key) {
        rt.key(plain_key(key));
        rt.frame(1.0 / 60.0);
    }

    fn type_text(rt: &mut Runtime<AppState>, text: &str) {
        rt.key(plain_key(Key::Text(text.into())));
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn the_app_starts_empty_until_armadad_answers() {
        let state = AppState::new();
        assert!(state.threads.is_empty() && state.models.is_empty());
        assert_eq!(state.connection, ConnectionState::Connecting);
        assert_eq!(state.current_selection(), None);
    }

    #[test]
    fn prompts_go_to_armadad_and_stay_in_the_composer_without_it() {
        let mut rt = headless();
        let before = rt.state.current_thread().unwrap().messages.len();
        rt.state.draft = TextEdit::new("Hello from headless Rune test");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "send-button");
        // Nothing connected: nothing is made up, and the draft is kept to retry.
        assert_eq!(rt.state.current_thread().unwrap().messages.len(), before);
        assert_eq!(rt.state.draft.text, "Hello from headless Rune test");
        assert!(rt.state.last_notice.is_some());

        let rx = connect(&mut rt);
        click(&mut rt, "send-button");
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(
                sent.as_slice(),
                [ClientRequest::SendPrompt { thread_id, text, replaces: None, .. }]
                    if thread_id == "thread-1" && text == "Hello from headless Rune test"
            ),
            "{sent:?}"
        );
        assert!(rt.state.draft.text.is_empty());
        // armadad's answer is what shows the prompt.
        assert_eq!(rt.state.current_thread().unwrap().messages.len(), before);
    }

    #[test]
    fn a_prompt_with_no_thread_starts_one_in_the_active_workspace() {
        let mut rt = headless();
        rt.state.threads.clear();
        let rx = connect(&mut rt);
        rt.state.draft = TextEdit::new("First words");
        rt.state.submit_prompt();
        let sent: Vec<_> = rx.try_iter().collect();
        let [
            ClientRequest::CreateThread { id, workspace, .. },
            ClientRequest::SendPrompt { thread_id, .. },
        ] = sent.as_slice()
        else {
            panic!("{sent:?}");
        };
        assert_eq!(workspace, demo::WORKSPACE);
        assert_eq!(id, thread_id);
        assert!(armada_proto::is_id(id));
        assert_eq!(rt.state.pending_select.as_ref(), Some(id));
    }

    #[test]
    fn new_and_fork_ask_armadad_and_select_the_thread_it_sends() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        rt.key(KeyEvent {
            key: Key::Command('f'),
            mods: Mods {
                cmd: true,
                shift: true,
                ..Mods::default()
            },
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "new-thread");
        let sent: Vec<_> = rx.try_iter().collect();
        let [
            ClientRequest::ForkThread {
                source_thread_id,
                new_thread_id,
                ..
            },
            ClientRequest::CreateThread {
                id,
                workspace,
                model,
                ..
            },
        ] = sent.as_slice()
        else {
            panic!("{sent:?}");
        };
        assert_eq!(source_thread_id, "thread-1");
        assert_ne!(new_thread_id, id);
        assert_eq!(workspace, demo::WORKSPACE);
        assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(
            rt.state.threads.len(),
            demo::state().threads.len(),
            "armadad sends the new threads"
        );

        // Another client's thread appears without taking the selection; ours takes it.
        let mut other = rt.state.threads[1].clone();
        other.id = new_id();
        rt.state
            .apply_server_event(ServerEvent::ThreadUpdated { thread: other });
        assert_eq!(rt.state.selected_thread, "thread-1");
        let mut ours = rt.state.threads[1].clone();
        ours.id = id.clone();
        rt.state
            .apply_server_event(ServerEvent::ThreadUpdated { thread: ours });
        assert_eq!(&rt.state.selected_thread, id);
        assert_eq!(rt.state.pending_select, None);
    }

    #[test]
    fn cmd_p_fuzzy_searches_and_switches_threads() {
        let mut rt = headless();
        assert_eq!(rt.state.selected_thread, "thread-1");
        rt.key(cmd_key('p'));
        rt.frame(1.0 / 60.0);
        assert!(matches!(
            rt.state.overlay,
            ActiveOverlay::ThreadPicker { .. }
        ));
        type_text(&mut rt, "cnv");
        press(&mut rt, Key::Enter);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        assert_eq!(rt.state.selected_thread, "thread-2");
    }

    #[test]
    fn cmd_k_command_popover_forks_thread() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        rt.key(cmd_key('k'));
        rt.frame(1.0 / 60.0);
        assert!(matches!(
            rt.state.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::Root,
                ..
            }
        ));
        // Down twice moves from "Select model" (0) -> "Change effort" (1) -> "Fork thread" (2).
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Enter);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.as_slice(), [ClientRequest::ForkThread { .. }]),
            "{sent:?}"
        );
    }

    #[test]
    fn compacting_takes_optional_instructions() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        let sent = || match rx.try_iter().collect::<Vec<_>>().as_slice() {
            [ClientRequest::CompactThread { instructions, .. }] => instructions.clone(),
            other => panic!("{other:?}"),
        };
        click(&mut rt, "composer-input");
        // "/" opens the menu, and "compact " goes on to the instructions.
        type_text(&mut rt, "/");
        for letter in "compact keep the ports".chars() {
            type_text(&mut rt, &letter.to_string());
        }
        press(&mut rt, Key::Enter);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        assert_eq!(sent().as_deref(), Some("keep the ports"));
        // Picked from the menu, without any.
        type_text(&mut rt, "/");
        type_text(&mut rt, "compact");
        press(&mut rt, Key::Enter);
        press(&mut rt, Key::Enter);
        assert_eq!(sent(), None);
        // Pasted whole; a prompt that only starts like it is a prompt.
        rt.state.draft = TextEdit::new("/compact keep the names");
        rt.state.send_draft(true);
        assert_eq!(sent().as_deref(), Some("keep the names"));
        assert!(rt.state.draft.text.is_empty());
        rt.state.draft = TextEdit::new("/compaction is what?");
        rt.state.send_draft(true);
        let prompts: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            prompts.as_slice(),
            [ClientRequest::SendPrompt { .. }]
        ));
    }

    #[test]
    fn a_running_thread_does_not_compact_and_a_compacting_one_stops() {
        let mut rt = headless();
        demo::with_forks(&mut rt.state);
        let rx = connect(&mut rt);
        redraw(&mut rt);
        let row = texts_in(&rt, &thread_row_key("thread-1"));
        assert!(row.iter().any(|t| t.contains("Compacting…")), "{row:?}");
        rt.state.draft = TextEdit::new("/compact");
        rt.state.send_draft(true);
        assert_eq!(rt.state.last_notice.as_deref(), Some(BUSY_NOTICE));
        assert_eq!(rt.state.draft.text, "/compact", "it's still there");
        press(&mut rt, Key::Escape);
        press(&mut rt, Key::Escape);
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.as_slice(), [ClientRequest::InterruptTurn { .. }]),
            "{sent:?}"
        );
    }

    #[test]
    fn forks_are_listed_under_the_thread_they_came_from() {
        let mut state = AppState::new();
        demo::with_forks(&mut state);
        let threads = &mut state.threads;
        let tree = |threads: &[ThreadSnapshot], shelf: Shelf| -> Vec<(String, u8)> {
            let shelves = shelves(threads, armada_proto::unix_now());
            let members: Vec<usize> = (0..threads.len())
                .filter(|&i| shelves[i] == shelf && threads[i].workspace == demo::WORKSPACE)
                .collect();
            family_tree(threads, &members)
                .into_iter()
                .map(|(i, depth)| (threads[i].id.clone(), depth))
                .collect()
        };
        let ids = |tree: &[(String, u8)]| -> Vec<String> {
            tree.iter()
                .map(|(id, depth)| format!("{}{id}", "-".repeat(usize::from(*depth))))
                .collect()
        };
        let family = ["thread-1", "-fork-3", "-fork-1", "--fork-2"];
        assert_eq!(ids(&tree(threads, Shelf::Workspace))[..4], family);

        // A parent nobody used for long stays with a fork in use; its quiet fork goes.
        let old = armada_proto::unix_now() - 2 * INACTIVE_AFTER;
        for id in ["thread-1", "fork-3"] {
            let thread = threads.iter_mut().find(|t| t.id == id).unwrap();
            thread.status = ThreadStatus::Idle;
            thread.created_at = Some(old);
            thread.messages.clear();
        }
        let family = ["thread-1", "-fork-1", "--fork-2"];
        assert_eq!(ids(&tree(threads, Shelf::Workspace))[..3], family);
        let inactive = ids(&tree(threads, Shelf::Inactive));
        assert!(inactive.contains(&"fork-3".to_owned()), "{inactive:?}");

        // Without the thread between them, a fork hangs under the next one up.
        let between = threads.iter_mut().find(|t| t.id == "fork-1").unwrap();
        between.archived = true;
        let family = ["thread-1", "-fork-2"];
        assert_eq!(ids(&tree(threads, Shelf::Workspace))[..2], family);

        // Threads that claim to come from each other don't hang the sidebar.
        for (id, parent) in [("fork-1", "fork-2"), ("fork-2", "fork-1")] {
            let thread = threads.iter_mut().find(|t| t.id == id).unwrap();
            thread.archived = false;
            thread.parent = Some(parent.into());
        }
        tree(threads, Shelf::Workspace);
    }

    #[test]
    fn a_running_turn_shows_how_long_it_has_run() {
        let mut rt = headless();
        let thread = rt.state.current_thread_mut().expect("demo thread");
        thread.messages.extend(demo::streaming_turn());
        rt.state.now = 0; // stale, until the poll sets it
        redraw(&mut rt);
        assert!(
            rt.state.now >= unix_now() - 1,
            "the poll keeps the clock current"
        );
        let elapsed = |rt: &Runtime<AppState>| {
            let at = rt
                .state
                .current_thread()
                .unwrap()
                .messages
                .last()
                .unwrap()
                .sent_at;
            rt.state.now - at.unwrap()
        };
        assert!((14..=16).contains(&elapsed(&rt)));
        // Once the turn settles, the poll stops keeping time.
        let thread = rt.state.current_thread_mut().unwrap();
        thread.messages.last_mut().unwrap().streaming = false;
        rt.state.now = 0;
        redraw(&mut rt);
        assert_eq!(rt.state.now, 0);
    }

    #[test]
    fn a_running_turn_shows_its_speed_as_calls_finish_where_theres_room() {
        for (width, roomy) in [(1120.0, true), (700.0, false)] {
            let env = Env {
                system_dark: false,
                scale: 2.0,
            };
            let mut rt = build_app().headless_runtime((width, 720.0), env);
            rt.state = demo::state();
            let thread = rt.state.current_thread_mut().expect("demo thread");
            thread.messages.extend(demo::streaming_turn());
            let thread_id = thread.id.clone();
            let shows = |rt: &Runtime<AppState>, what: &str| {
                let texts = texts_in(rt, "msg-msg-4");
                texts.iter().any(|text| text.contains(what))
            };
            redraw(&mut rt);
            assert_eq!(shows(&rt, "700ms TTFT · 91 tok/s"), roomy, "{width}");
            let timed = ServerEvent::TurnTimed {
                thread_id,
                message_id: "msg-4".into(),
                speed: armada_proto::TurnSpeed {
                    first_ms: Some(900),
                    calls: 3,
                    output: 600,
                    model_ms: 5_000,
                    timed_calls: 3,
                    waits_ms: 2_550,
                },
            };
            assert!(rt.state.apply_server_event(timed));
            redraw(&mut rt);
            assert_eq!(shows(&rt, "850ms TTFT · 120 tok/s"), roomy, "{width}");
        }
    }

    #[test]
    fn subagents_show_a_line_each_until_theyre_done() {
        let mut rt = headless();
        demo::with_subagents(&mut rt.state);
        rt.state.now = 0; // stale, until the poll sets it
        redraw(&mut rt);
        assert!(!rt.state.turn_running());
        assert!(
            rt.state.now >= unix_now() - 1,
            "the clock runs for subagents alone"
        );
        let shown = texts_in(&rt, "subagents").join("|");
        for part in [
            "2 of 3 subagents working",
            "60.0k tokens",
            "Reviewer",
            "44.6k tokens",
            "48s",
        ] {
            assert!(shown.contains(part), "{part} in {shown}");
        }

        // A line opens to what the subagent is doing.
        assert!(!shown.contains("14 tool calls"));
        rt.state.toggle_part("sub-2", 0);
        redraw(&mut rt);
        let shown = texts_in(&rt, "subagents").join("|");
        assert!(shown.contains("Subagent 2 · Opus 5.5 · 14 tool calls"));
        assert!(shown.contains("cargo test -p armada-proto"));

        // Ctrl+S leaves the summary.
        let ctrl_s = || {
            let mut key = cmd_key('s');
            key.mods = Mods {
                ctrl: true,
                ..Mods::default()
            };
            key
        };
        rt.key(ctrl_s());
        redraw(&mut rt);
        let shown = texts_in(&rt, "subagents").join("|");
        assert!(shown.contains("subagents working") && !shown.contains("Reviewer"));
        rt.key(ctrl_s());
        redraw(&mut rt);
        assert!(texts_in(&rt, "subagents").join("|").contains("Reviewer"));

        // The last ones finish: only the summary stays.
        let thread_id = rt.state.current_thread().unwrap().id.clone();
        for mut subagent in rt.state.current_thread().unwrap().subagents.clone() {
            subagent.state = armada_proto::SubagentState::Finished;
            subagent.started_at = None;
            assert!(rt.state.apply_server_event(ServerEvent::SubagentUpdated {
                thread_id: thread_id.clone(),
                subagent,
            }));
        }
        redraw(&mut rt);
        let shown = texts_in(&rt, "subagents").join("|");
        assert!(
            shown.contains("3 subagents done") && !shown.contains("Reviewer"),
            "{shown}"
        );
        rt.key(ctrl_s());
        redraw(&mut rt);
        assert!(texts_in(&rt, "subagents").join("|").contains("Reviewer"));

        // A single one needs no summary.
        rt.state.current_thread_mut().unwrap().subagents.truncate(1);
        rt.key(ctrl_s());
        redraw(&mut rt);
        let shown = texts_in(&rt, "subagents").join("|");
        assert!(shown.contains("Explore") && !shown.contains("subagents"));
        assert!(shown.contains("the registry only adds titles"));
    }

    #[test]
    fn a_turns_line_count_shows_under_it_and_adds_to_the_threads() {
        let mut rt = headless();
        let row = thread_row_key("thread-1");
        let counts = |rt: &Runtime<AppState>, within: &str| -> Vec<String> {
            let texts = texts_in(rt, within).into_iter();
            texts.filter(|t| t.starts_with(['+', '−'])).collect()
        };
        assert_eq!(counts(&rt, "msg-msg-2"), ["+3", "−3"]);
        assert_eq!(counts(&rt, &row), ["+3", "−3"]);

        // A second turn's count arrives after the reply.
        let messages = &mut rt.state.current_thread_mut().unwrap().messages;
        let mut reply = messages[1].clone();
        (reply.id, reply.changes) = ("again".into(), None);
        messages.push(reply);
        redraw(&mut rt);
        assert!(counts(&rt, "msg-again").is_empty());
        let counted = |message_id: &str, shared| ServerEvent::TurnCounted {
            thread_id: "thread-1".into(),
            message_id: message_id.into(),
            changes: armada_proto::TurnChanges {
                lines: LineChanges {
                    added: 40,
                    removed: 0,
                },
                shared,
                ..Default::default()
            },
        };
        assert!(rt.state.apply_server_event(counted("again", false)));
        assert!(!rt.state.apply_server_event(counted("gone", false)));
        redraw(&mut rt);
        assert_eq!(counts(&rt, "msg-again"), ["+40"], "no lines removed");
        assert_eq!(counts(&rt, &row), ["+43", "−3"]);

        // A shared count has no single owner, even when it arrives after the row is cached.
        assert!(rt.state.apply_server_event(counted("again", true)));
        redraw(&mut rt);
        assert!(counts(&rt, "msg-again").is_empty());
        assert_eq!(counts(&rt, &row), ["+3", "−3"]);
        assert!(rt.state.apply_server_event(counted("msg-2", true)));
        redraw(&mut rt);
        assert!(counts(&rt, "msg-msg-2").is_empty());
        assert!(counts(&rt, &row).is_empty());
        assert_eq!(counts(&rt, "unstaged"), ["+41", "−6"]);
    }

    #[test]
    fn the_context_ring_shows_what_the_latest_model_call_reported() {
        let mut state = demo::state();
        let id = state.current_thread().unwrap().id.clone();
        let estimate = thread_context_usage(state.current_thread(), "", 200_000).0;
        assert!(state.apply_server_event(ServerEvent::ContextUpdated {
            thread_id: id.clone(),
            tokens: 84_000,
        }));
        let thread = state.current_thread();
        assert_ne!(estimate, 84_000);
        assert_eq!(thread_context_usage(thread, "", 200_000), (84_000, 200_000));
        // The draft adds its rough size on top.
        assert_eq!(thread_context_usage(thread, "abcdefgh", 200_000).0, 84_002);
        // The same figure again changes nothing.
        assert!(!state.apply_server_event(ServerEvent::ContextUpdated {
            thread_id: id,
            tokens: 84_000,
        }));
    }

    /// The Control key and `o`, not ⌘O.
    fn ctrl_o(rt: &mut Runtime<AppState>) {
        rt.key(KeyEvent {
            key: Key::Text("o".into()),
            mods: Mods {
                ctrl: true,
                ..Mods::default()
            },
        });
        rt.frame(1.0 / 60.0);
    }

    /// Whether the transcript shows a text that contains `needle`.
    fn reads(rt: &Runtime<AppState>, needle: &str) -> bool {
        let shown = texts_in(rt, "transcript");
        shown.iter().any(|text| text.contains(needle))
    }

    #[test]
    fn a_running_turn_shows_its_messages_and_ctrl_o_hides_its_steps() {
        let mut rt = headless();
        demo::with_thinking(&mut rt.state);
        redraw(&mut rt);
        // The turn's calls before and after the steer it read, and one of an earlier turn.
        let (before, after, earlier) = ("cargo test --workspace", "cargo test cli", "cargo check");
        let messages = |rt: &Runtime<AppState>| {
            reads(rt, "start with the whole suite") && reads(rt, "keep it as an alias")
        };
        let steps = |rt: &Runtime<AppState>| [before, after, "Thought"].map(|step| reads(rt, step));
        assert!(messages(&rt));
        assert_eq!(steps(&rt), [true; 3]);
        assert!(!reads(&rt, earlier));
        // Thoughts stay closed until they're clicked.
        let thought = "Failures come with";
        assert!(!reads(&rt, thought));
        rt.state.toggle_part("msg-4", 0);
        redraw(&mut rt);
        assert!(reads(&rt, thought));

        ctrl_o(&mut rt);
        assert!(messages(&rt), "the messages stay");
        assert_eq!(steps(&rt), [false; 3]);
        assert!(!reads(&rt, thought) && reads(&rt, "Show 5 steps (Ctrl+O)"));
        for _ in 0..120 {
            rt.frame(1.0 / 60.0);
        }
        click(&mut rt, "toggle-steps");
        assert!(messages(&rt));
        assert_eq!(steps(&rt), [true; 3]);

        // Once it's over, only the answer is left, also where the steps were hidden.
        ctrl_o(&mut rt);
        let thread = rt.state.current_thread_mut().unwrap();
        let reply = thread.messages.last_mut().unwrap();
        reply.push_text("Everything passes.");
        reply.streaming = false;
        redraw(&mut rt);
        assert!(reads(&rt, "Everything passes."));
        assert!(!reads(&rt, "start with the whole suite") && !reads(&rt, "keep it as an alias"));
        assert_eq!(steps(&rt), [false; 3]);
        // Then Ctrl+O opens the latest steps, with the messages between them.
        ctrl_o(&mut rt);
        assert!(reads(&rt, "keep it as an alias") && reads(&rt, after) && !reads(&rt, earlier));
    }

    #[test]
    fn a_running_turn_spans_its_steers_but_not_the_turn_before() {
        let message = |id: &str, role| ChatMessage::new(id.into(), role, "x".into());
        let (user, agent) = (MessageRole::User, MessageRole::Assistant);
        let mut messages = vec![message("1", user), message("2", agent)];
        assert_eq!(running_turn(&[]), None);
        assert_eq!(running_turn(&messages), None);
        messages[1].rewind_point = true;
        messages.extend([
            message("3", user),
            message("4", agent),
            message("notice", MessageRole::System),
            message("5", agent),
            message("steer", user),
            message("6", agent),
        ]);
        messages[6].steered = true;
        messages[7].streaming = true;
        assert_eq!(running_turn(&messages), Some(2));
        // A turn that background work started has no prompt.
        messages.remove(2);
        assert_eq!(running_turn(&messages), Some(2));
        assert_eq!(messages[2].id, "4");
    }

    #[test]
    fn ctrl_o_opens_and_folds_the_latest_turns_steps() {
        let mut rt = headless();
        // A step with output inside the demo's settled turn, hidden while its steps fold.
        let step = "msg-2-part-0";
        assert!(rt.find(step).is_none());
        ctrl_o(&mut rt);
        assert!(rt.find(step).is_some());
        assert!(matches!(rt.state.overlay, ActiveOverlay::None), "not ⌘O");
        ctrl_o(&mut rt);
        assert!(rt.find(step).is_none());
        // Ctrl+O flips what the turn shows: opened by hand, the next one folds it.
        rt.state.toggle_part("msg-2", transcript::STEPS);
        redraw(&mut rt);
        assert!(rt.find(step).is_some());
        ctrl_o(&mut rt);
        assert!(rt.find(step).is_none());
        ctrl_o(&mut rt);
        assert!(rt.find(step).is_some());
    }

    #[test]
    fn cmd_o_opens_a_typed_folder_and_starts_a_thread_there() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        rt.key(cmd_key('o'));
        rt.frame(1.0 / 60.0);
        assert!(matches!(
            rt.state.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::Workspace,
                ..
            }
        ));
        type_text(&mut rt, "~/src/website");
        press(&mut rt, Key::Enter);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.as_slice(), [ClientRequest::OpenWorkspace { path }] if path == "~/src/website"),
            "{sent:?}"
        );

        // Another workspace opening (here with the same folder name) changes nothing.
        let opened = |path: &str| ServerEvent::WorkspaceUpdated {
            workspace: WorkspaceSummary {
                path: path.into(),
                skills: Vec::new(),
                worktree: None,
                branch: None,
                unstaged: None,
            },
        };
        rt.state.apply_server_event(opened("/work/website"));
        assert!(rx.try_iter().next().is_none());

        // Once armadad has opened it, it's active and a thread starts in it.
        rt.state.apply_server_event(opened("/Users/me/src/website"));
        rt.state.apply_server_event(ServerEvent::WorkspaceOpened {
            requested: "~/src/website".into(),
            path: Some("/Users/me/src/website".into()),
        });
        redraw(&mut rt);
        assert_eq!(
            rt.state.active_workspace.as_deref(),
            Some("/Users/me/src/website")
        );
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(
                sent.as_slice(),
                [ClientRequest::CreateThread { workspace, .. }]
                    if workspace == "/Users/me/src/website"
            ),
            "{sent:?}"
        );
        // Workspaces with no threads in them are hidden from the sidebar until a thread arrives.
        assert!(rt.find(&workspace_key("/work/website")).is_none());
        assert!(rt.find(&workspace_key("/Users/me/src/website")).is_none());

        rt.state.apply_server_event(ServerEvent::ThreadUpdated {
            thread: ThreadSnapshot {
                id: "website-1".into(),
                title: "New thread".into(),
                workspace: "/Users/me/src/website".into(),
                harness: HarnessKind::Claude,
                model: "claude-opus-4-6".into(),
                effort: EffortLevel::Medium,
                status: ThreadStatus::Idle,
                nanocode_session_id: None,
                parent: None,
                messages: Vec::new(),
                queued: Vec::new(),
                subagents: Vec::new(),
                context_tokens: None,
                created_at: Some(unix_now()),
                seen_at: None,
                archived: false,
            },
        });
        redraw(&mut rt);
        assert!(rt.find(&workspace_key("/Users/me/src/website")).is_some());

        // Closing its only thread removes the empty workspace from the sidebar again.
        rt.state.apply_server_event(ServerEvent::ThreadClosed {
            thread_id: "website-1".into(),
        });
        redraw(&mut rt);
        assert!(rt.find(&workspace_key("/Users/me/src/website")).is_none());
    }

    #[test]
    fn a_workspace_that_fails_to_open_is_no_longer_awaited() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        rt.state.open_workspace("~/src/website", true);
        assert!(rt.state.pending_workspace.is_some());
        rt.state.apply_server_event(ServerEvent::WorkspaceOpened {
            requested: "~/src/website".into(),
            path: None,
        });
        assert!(rt.state.pending_workspace.is_none());
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.as_slice(), [ClientRequest::OpenWorkspace { .. }]),
            "{sent:?}"
        );
    }

    /// The texts shown inside the element keyed `key`.
    fn texts_in(rt: &Runtime<AppState>, key: &str) -> Vec<String> {
        rt.elements()
            .into_iter()
            .filter(|e| !e.exiting && e.path.split('/').any(|segment| segment == key))
            .filter_map(|e| e.text)
            .collect()
    }

    fn open_rename_from_cmd_k(rt: &mut Runtime<AppState>) {
        rt.key(cmd_key('k'));
        rt.frame(1.0 / 60.0);
        type_text(rt, "rename");
        press(rt, Key::Enter);
    }

    #[test]
    fn cmd_k_rename_edits_the_title_in_the_sidebar() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        let id = rt.state.selected_thread.clone();
        open_rename_from_cmd_k(&mut rt);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        assert_eq!(rt.state.renaming.as_deref(), Some(id.as_str()));
        let row = thread_row_key(&id);
        let field = rt
            .elements()
            .into_iter()
            .find(|e| e.role == "textbox" && e.path.split('/').any(|s| s == row));
        let field = field.expect("the row shows a rename field");
        assert!(field.focused, "the rename field takes focus");
        assert_eq!(field.text.as_deref(), Some("Armada Prototype"));

        // The title starts selected, so typing replaces it; it's cleaned to one line.
        type_text(&mut rt, "  Release   prep ");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.renaming, None);
        // Shown at once, before armadad echoes it back.
        assert_eq!(rt.state.current_thread().unwrap().title, "Release prep");
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(
                sent.as_slice(),
                [ClientRequest::RenameThread { thread_id, title }]
                    if *thread_id == id && title == "Release prep"
            ),
            "{sent:?}"
        );
    }

    #[test]
    fn double_clicking_a_row_renames_and_clicking_away_keeps_the_title() {
        let mut rt = headless();
        let _rx = connect(&mut rt);
        let id = rt.state.threads[1].id.clone();
        let (x, y) = rt.find(&thread_row_key(&id)).expect("thread row present");
        for _ in 0..2 {
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
        }
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.renaming.as_deref(), Some(id.as_str()));

        type_text(&mut rt, "Canvas notes");
        click(&mut rt, "composer-input");
        assert_eq!(rt.state.renaming, None);
        let thread = rt.state.threads.iter().find(|t| t.id == id).unwrap();
        assert_eq!(thread.title, "Canvas notes");
    }

    #[test]
    fn cmd_p_during_a_rename_keeps_the_title_and_the_picker_keeps_focus() {
        let mut rt = headless();
        let _rx = connect(&mut rt);
        open_rename_from_cmd_k(&mut rt);
        type_text(&mut rt, "Kept");
        rt.key(cmd_key('p'));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.renaming, None);
        assert_eq!(rt.state.threads[0].title, "Kept");

        // Typing filters the picker rather than landing in the composer.
        type_text(&mut rt, "tail");
        assert!(rt.state.draft.text.is_empty(), "{:?}", rt.state.draft.text);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.selected_thread, "thread-3");
    }

    #[test]
    fn escape_cancels_and_blank_or_disconnected_renames_change_nothing() {
        let mut rt = headless();
        let before = rt.state.current_thread().unwrap().title.clone();
        open_rename_from_cmd_k(&mut rt);
        type_text(&mut rt, "Not sent");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.current_thread().unwrap().title, before);

        let rx = connect(&mut rt);
        open_rename_from_cmd_k(&mut rt);
        type_text(&mut rt, "Never mind");
        press(&mut rt, Key::Escape);
        assert_eq!(rt.state.renaming, None);
        open_rename_from_cmd_k(&mut rt);
        type_text(&mut rt, " \u{7} ");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.current_thread().unwrap().title, before);
        assert_eq!(rx.try_iter().count(), 0);
    }

    #[test]
    fn queued_prompts_show_above_the_composer_and_can_be_taken_back() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        rt.state.apply_server_event(ServerEvent::QueueUpdated {
            thread_id: "thread-1".into(),
            queued: demo::queued(),
        });
        redraw(&mut rt);
        let texts = texts_in(&rt, "queued-prompts");
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with("Then update the README")),
            "{texts:?}"
        );

        // × removes one; ↑ in the empty composer takes the last back to edit.
        let first = demo::queued()[0].id.clone();
        click(&mut rt, &format!("queued-remove-{first}"));
        click(&mut rt, "composer-input");
        press(&mut rt, Key::Up);
        let sent: Vec<_> = rx.try_iter().collect();
        let removed: Vec<_> = sent
            .iter()
            .map(|req| match req {
                ClientRequest::RemoveQueued { prompt_id, .. } => prompt_id.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        let last = demo::queued()[1].clone();
        assert_eq!(removed, [first.as_str(), last.id.as_str()]);
        assert_eq!(rt.state.draft.text, last.text);
        assert!(rt.state.current_thread().unwrap().queued.is_empty());
        assert!(rt.find("queued-prompts").is_none());
    }

    #[test]
    fn enter_steers_the_running_turn_and_tab_queues_for_after() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        let thread = rt.state.current_thread_mut().unwrap();
        thread.messages.extend(demo::streaming_turn());
        thread.queued = vec![demo::steering(), demo::queued()[0].clone()];
        redraw(&mut rt);
        let texts = texts_in(&rt, "queued-prompts");
        assert!(texts.iter().any(|t| t == "Steering"), "{texts:?}");

        click(&mut rt, "composer-input");
        type_text(&mut rt, "use the new API");
        press(&mut rt, Key::Enter);
        type_text(&mut rt, "then tidy up");
        press(&mut rt, Key::Tab);
        // A queued one can still go in now; a steer is in already.
        let queued = demo::queued()[0].id.clone();
        assert!(rt.find("queued-steer-steer-1").is_none());
        click(&mut rt, &format!("queued-steer-{queued}"));
        // ↑ takes back the last queued prompt, never one the agent may have read.
        let mut steering = demo::queued()[0].clone();
        steering.steering = true;
        rt.state.apply_server_event(ServerEvent::QueueUpdated {
            thread_id: "thread-1".into(),
            queued: vec![demo::steering(), steering],
        });
        redraw(&mut rt);
        click(&mut rt, "composer-input");
        press(&mut rt, Key::Up);
        assert_eq!(rt.state.draft.text, "");

        let sent: Vec<String> = rx
            .try_iter()
            .map(|req| match req {
                ClientRequest::SendPrompt { text, steer, .. } => format!("{text} steer={steer}"),
                ClientRequest::RemoveQueued { prompt_id, .. } => format!("remove {prompt_id}"),
                ClientRequest::SteerQueued { prompt_id, .. } => format!("steer {prompt_id}"),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            sent,
            [
                "use the new API steer=true",
                "then tidy up steer=false",
                &format!("steer {queued}"),
            ]
        );

        // Idle, Tab is just Tab: nothing is sent.
        let thread = rt.state.current_thread_mut().unwrap();
        thread.messages.retain(|m| !m.streaming);
        rt.state.draft = TextEdit::new("not yet");
        redraw(&mut rt);
        click(&mut rt, "composer-input");
        press(&mut rt, Key::Tab);
        assert_eq!(rx.try_iter().count(), 0);
    }

    fn cursor(rt: &Runtime<AppState>) -> Option<&str> {
        match &rt.state.mode {
            Mode::Navigate(id) => Some(id.as_str()),
            Mode::Insert => None,
        }
    }

    fn composer_focused(rt: &Runtime<AppState>) -> bool {
        rt.elements()
            .into_iter()
            .any(|e| e.focused && e.path.split('/').any(|seg| seg == "composer-input"))
    }

    #[test]
    fn esc_moves_to_the_messages_and_j_k_walk_them_keeping_the_draft() {
        let mut rt = headless();
        click(&mut rt, "composer-input");
        type_text(&mut rt, "half a thought");
        assert!(composer_focused(&rt));

        press(&mut rt, Key::Escape);
        assert_eq!(
            cursor(&rt),
            Some("msg-2"),
            "the cursor starts on the last message"
        );
        assert!(!composer_focused(&rt), "keys stop typing");
        assert!(rt.find("mode-hint").is_some());
        assert!(rt.find(&turn_key("msg-2")).is_some());

        type_text(&mut rt, "k");
        assert_eq!(cursor(&rt), Some("msg-1"));
        type_text(&mut rt, "k");
        assert_eq!(cursor(&rt), Some("msg-1"), "k stops at the first message");
        type_text(&mut rt, "j");
        assert_eq!(cursor(&rt), Some("msg-2"));
        type_text(&mut rt, "j");
        assert_eq!(cursor(&rt), Some("msg-2"), "j stops at the last");
        press(&mut rt, Key::Up);
        assert_eq!(cursor(&rt), Some("msg-1"), "arrows move too");
        type_text(&mut rt, "G");
        assert_eq!(cursor(&rt), Some("msg-2"));
        type_text(&mut rt, "g");
        assert_eq!(cursor(&rt), Some("msg-1"));
        press(&mut rt, Key::Escape);
        assert_eq!(cursor(&rt), Some("msg-1"), "Esc again stays put");

        type_text(&mut rt, "i");
        assert_eq!(rt.state.mode, Mode::Insert);
        assert!(composer_focused(&rt), "i goes back to the composer");
        assert!(rt.find("mode-hint").is_none());
        assert_eq!(
            rt.state.draft.text, "half a thought",
            "the draft is untouched"
        );
    }

    #[test]
    fn cmd_brackets_toggle_the_panes_on_their_side() {
        let mut rt = headless();
        click(&mut rt, "composer-input");
        type_text(&mut rt, "a draft");
        let open = |rt: &Runtime<AppState>| {
            let s = &rt.state;
            (s.sidebar.is_open(), s.inspector.is_open())
        };
        assert_eq!(open(&rt), (true, false));
        for (key, after) in [
            ('[', (false, false)),
            (']', (false, true)),
            ('[', (true, true)),
            (']', (true, false)),
        ] {
            rt.key(cmd_key(key));
            rt.frame(1.0 / 60.0);
            assert_eq!(open(&rt), after, "after ⌘{key}");
        }
        assert_eq!(rt.state.draft.text, "a draft");
        assert!(composer_focused(&rt), "typing goes on where it was");
    }

    #[test]
    fn enter_outside_the_composer_goes_there() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        click(&mut rt, "composer-input");
        type_text(&mut rt, "half a thought");

        // After picking another thread.
        let other = rt.state.threads[1].id.clone();
        click(&mut rt, &thread_row_key(&other));
        assert_eq!(rt.state.selected_thread, other);
        assert!(!composer_focused(&rt));
        press(&mut rt, Key::Enter);
        assert!(composer_focused(&rt));
        assert_eq!(rt.state.selected_thread, other);

        // After moving to one with the arrows, which open threads as they go.
        for _ in 0..60 {
            rt.frame(1.0 / 60.0); // so that it's no double-click, which renames
        }
        click(&mut rt, &thread_row_key(&other));
        press(&mut rt, Key::Down);
        let next = rt.state.threads[2].id.clone();
        assert_eq!(rt.state.selected_thread, next);
        assert!(!composer_focused(&rt));
        press(&mut rt, Key::Enter);
        assert!(composer_focused(&rt));

        // After clicking in the transcript.
        click(&mut rt, "transcript");
        assert!(!composer_focused(&rt));
        press(&mut rt, Key::Enter);
        assert!(composer_focused(&rt));
        type_text(&mut rt, "!");
        assert_eq!(rt.state.draft.text, "half a thought!");
        let sent = |req| matches!(req, ClientRequest::SendPrompt { .. });
        assert!(!rx.try_iter().any(sent), "only going there sends nothing");

        // While navigating, Enter still opens the message's steps.
        press(&mut rt, Key::Escape);
        press(&mut rt, Key::Enter);
        assert!(matches!(rt.state.mode, Mode::Navigate(_)));
        assert!(!composer_focused(&rt));
    }

    #[test]
    fn the_cursor_glides_to_the_middle_of_the_transcript() {
        let mut rt = headless();
        let thread = rt.state.current_thread_mut().unwrap();
        thread.messages.truncate(1);
        let long = "A line of the answer that wraps across the column. ".repeat(12);
        for n in 0..8 {
            let role = if n % 2 == 0 {
                MessageRole::Assistant
            } else {
                MessageRole::User
            };
            thread
                .messages
                .push(ChatMessage::new(format!("long-{n}"), role, long.clone()));
        }
        redraw(&mut rt);
        press(&mut rt, Key::Escape);
        for _ in 0..4 {
            type_text(&mut rt, "k");
        }
        assert_eq!(cursor(&rt), Some("long-3"));
        for _ in 0..120 {
            rt.frame(1.0 / 60.0);
        }
        let rect = |key: &str| {
            let e = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key));
            e.unwrap_or_else(|| panic!("{key} shown")).rect
        };
        let middle = |[_, y, _, h]: [f32; 4]| y + h / 2.0;
        let (turn, view) = (rect(&turn_key("long-3")), rect("transcript"));
        assert!(
            (middle(turn) - middle(view)).abs() < 2.0,
            "the cursor's message is centred: {turn:?} in {view:?}"
        );
    }

    #[test]
    fn arrows_and_page_keys_scroll_the_transcript() {
        let mut rt = headless();
        let thread = rt.state.current_thread_mut().unwrap();
        thread.messages.truncate(1);
        let long = "A line of the answer that wraps across the column. ".repeat(12);
        for n in 0..8 {
            let role = if n % 2 == 0 {
                MessageRole::Assistant
            } else {
                MessageRole::User
            };
            thread
                .messages
                .push(ChatMessage::new(format!("long-{n}"), role, long.clone()));
        }
        redraw(&mut rt);

        let last_y = |rt: &mut rune::Runtime<AppState>| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(&turn_key("long-7")))
                .expect("last turn")
                .rect[1]
        };
        let settle = |rt: &mut rune::Runtime<AppState>| {
            for _ in 0..90 {
                rt.frame(1.0 / 60.0);
            }
        };

        // 1. Clicking in the transcript (composer unfocused): Up/Down/PageUp/PageDown glide smoothly.
        click(&mut rt, "transcript");
        let at_bottom = last_y(&mut rt);
        press(&mut rt, Key::Up);
        let mid_up = last_y(&mut rt);
        assert!(
            mid_up > at_bottom + 1.0 && mid_up < at_bottom + TRANSCRIPT_SCROLL_STEP - 1.0,
            "Up should glide smoothly instead of jumping in one frame: {at_bottom} -> {mid_up}"
        );
        // Pressing Up again mid-glide accumulates both steps smoothly.
        press(&mut rt, Key::Up);
        settle(&mut rt);
        let after_two_up = last_y(&mut rt);
        assert!(
            (after_two_up - at_bottom - 2.0 * TRANSCRIPT_SCROLL_STEP).abs() < 2.0,
            "Two Up presses should accumulate: {at_bottom} -> {after_two_up}"
        );
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Down);
        settle(&mut rt);
        assert!(
            (last_y(&mut rt) - at_bottom).abs() < 2.0,
            "Down should glide back to the bottom"
        );
        let after_up = at_bottom + TRANSCRIPT_SCROLL_STEP;
        press(&mut rt, Key::PageUp);
        settle(&mut rt);
        let after_pgup = last_y(&mut rt);
        assert!(
            after_pgup > after_up + 100.0,
            "PageUp should glide up by a page: {after_up} -> {after_pgup}"
        );
        press(&mut rt, Key::PageDown);
        settle(&mut rt);
        assert!(
            (last_y(&mut rt) - at_bottom).abs() < 2.0,
            "PageDown should return to the bottom"
        );
        type_text(&mut rt, "k");
        settle(&mut rt);
        assert!(
            (last_y(&mut rt) - after_up).abs() < 2.0,
            "k when unfocused should glide up"
        );
        type_text(&mut rt, "j");
        settle(&mut rt);
        assert!(
            (last_y(&mut rt) - at_bottom).abs() < 2.0,
            "j when unfocused should glide back down"
        );

        // 2. Empty focused composer: Up/Down and PageUp/PageDown glide, j/k type into draft.
        click(&mut rt, "composer-input");
        press(&mut rt, Key::Up);
        settle(&mut rt);
        assert!(
            (last_y(&mut rt) - after_up).abs() < 2.0,
            "Up in empty composer scrolls transcript"
        );
        press(&mut rt, Key::Down);
        settle(&mut rt);
        assert!(
            (last_y(&mut rt) - at_bottom).abs() < 2.0,
            "Down in empty composer scrolls transcript back"
        );
        press(&mut rt, Key::PageUp);
        settle(&mut rt);
        assert!(
            (last_y(&mut rt) - after_pgup).abs() < 2.0,
            "PageUp in empty composer scrolls transcript"
        );
        press(&mut rt, Key::PageDown);
        settle(&mut rt);
        assert!((last_y(&mut rt) - at_bottom).abs() < 2.0);
        type_text(&mut rt, "k");
        type_text(&mut rt, "j");
        assert_eq!(rt.state.draft.text, "kj", "j/k type into focused composer");
        assert!(
            (last_y(&mut rt) - at_bottom).abs() < 2.0,
            "j/k in focused composer must not scroll transcript"
        );

        // 3. Non-empty focused composer: Up/Down stay in the draft, PageUp/PageDown still scroll.
        press(&mut rt, Key::Up);
        settle(&mut rt);
        assert!(
            (last_y(&mut rt) - at_bottom).abs() < 2.0,
            "Up with draft text must not scroll transcript"
        );
        press(&mut rt, Key::PageUp);
        settle(&mut rt);
        assert!(
            (last_y(&mut rt) - after_pgup).abs() < 2.0,
            "PageUp with draft text still pages transcript"
        );
        press(&mut rt, Key::PageDown);
        settle(&mut rt);
        assert!((last_y(&mut rt) - at_bottom).abs() < 2.0);

        // 4. Navigate mode: PageUp/PageDown scroll while Up/Down keep moving the cursor.
        press(&mut rt, Key::Escape);
        assert_eq!(cursor(&rt), Some("long-7"));
        let nav_bottom = last_y(&mut rt);
        press(&mut rt, Key::PageUp);
        settle(&mut rt);
        assert!(
            last_y(&mut rt) > nav_bottom + 100.0,
            "PageUp in navigate mode scrolls transcript"
        );
        press(&mut rt, Key::PageDown);
        settle(&mut rt);
        assert!((last_y(&mut rt) - nav_bottom).abs() < 2.0);
        press(&mut rt, Key::Up);
        assert_eq!(cursor(&rt), Some("long-6"));
    }

    #[test]
    fn switching_threads_remembers_each_threads_scroll_position() {
        let mut rt = headless();
        let long_body = "Line of detailed transcript output to force vertical overflow.\n".repeat(12);
        let fill_long = |thread: &mut ThreadSnapshot, prefix: &str, count: usize| {
            thread.messages.clear();
            for n in 0..count {
                let role = if n % 2 == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Assistant
                };
                thread.messages.push(ChatMessage::new(
                    format!("{prefix}-{n}"),
                    role,
                    format!("{prefix} message {n}\n{long_body}"),
                ));
            }
        };

        // Four threads: three long (thread-1, thread-2, thread-4) and one short (thread-3).
        fill_long(&mut rt.state.threads[0], "t1", 10);
        fill_long(&mut rt.state.threads[1], "t2", 12);
        rt.state.threads[2].messages = vec![ChatMessage::new(
            "t3-0".into(),
            MessageRole::User,
            "Short thread that fits without scrolling.".into(),
        )];
        fill_long(&mut rt.state.threads[3], "t4", 10);
        let id1 = rt.state.threads[0].id.clone();
        let id2 = rt.state.threads[1].id.clone();
        let id3 = rt.state.threads[2].id.clone();
        let id4 = rt.state.threads[3].id.clone();
        redraw(&mut rt);

        let settle = |rt: &mut rune::Runtime<AppState>| {
            for _ in 0..90 {
                rt.frame(1.0 / 60.0);
            }
        };
        let scroll_state = |rt: &rune::Runtime<AppState>| {
            (rt.state.transcript_scroll.offset, rt.state.transcript_scroll.max)
        };

        // 1. Thread 1 starts pinned at the bottom.
        let (off1_bot, max1) = scroll_state(&rt);
        assert!(max1 > 500.0, "thread 1 must overflow: max={max1}");
        assert!(
            (off1_bot - max1).abs() < 1.5,
            "thread 1 starts at bottom: {off1_bot} vs {max1}"
        );

        // Scroll thread 1 up into the middle.
        click(&mut rt, "transcript");
        press(&mut rt, Key::PageUp);
        settle(&mut rt);
        let (off1_mid, _) = scroll_state(&rt);
        assert!(
            off1_mid > 10.0 && off1_mid < max1 - 100.0,
            "thread 1 scrolled into middle: {off1_mid} / {max1}"
        );

        // 2. Switching to unvisited thread 2 starts at thread 2's bottom (not thread 1's offset).
        rt.update(|s, tx| s.select_thread(&id2, tx));
        redraw(&mut rt);
        let (off2_bot, max2) = scroll_state(&rt);
        assert!(max2 > max1, "thread 2 should be taller than thread 1");
        assert!(
            (off2_bot - max2).abs() < 1.5,
            "unvisited thread 2 opens at bottom: {off2_bot} vs {max2}"
        );

        // Scroll thread 2 all the way to the top (offset 0).
        for _ in 0..10 {
            press(&mut rt, Key::PageUp);
            settle(&mut rt);
        }
        let (off2_top, _) = scroll_state(&rt);
        assert!(off2_top < 1.0, "thread 2 scrolled to top: {off2_top}");

        // 3. Switching through short thread 3 (max == 0) to unvisited thread 4 still opens
        // thread 4 at the bottom (never leaking detached offset 0).
        rt.update(|s, tx| s.select_thread(&id3, tx));
        redraw(&mut rt);
        let (off3, max3) = scroll_state(&rt);
        assert!(max3 < 1.0 && off3 < 1.0, "short thread 3 fits: {off3}/{max3}");

        rt.update(|s, tx| s.select_thread(&id4, tx));
        redraw(&mut rt);
        let (off4_bot, max4) = scroll_state(&rt);
        assert!(max4 > 500.0);
        assert!(
            (off4_bot - max4).abs() < 1.5,
            "unvisited thread 4 opens at bottom after short thread: {off4_bot} vs {max4}"
        );

        // 4. Switching back to thread 1 restores its exact middle position and stays unpinned
        // when a new message arrives at the bottom.
        rt.update(|s, tx| s.select_thread(&id1, tx));
        redraw(&mut rt);
        let (off1_restored, _) = scroll_state(&rt);
        assert!(
            (off1_restored - off1_mid).abs() < 2.0,
            "thread 1 restored mid offset: {off1_restored} vs {off1_mid}"
        );
        rt.state.threads[0].messages.push(ChatMessage::new(
            "t1-extra".into(),
            MessageRole::Assistant,
            long_body.clone(),
        ));
        redraw(&mut rt);
        let (off1_after_append, max1_grown) = scroll_state(&rt);
        assert!(max1_grown > max1 + 50.0);
        assert!(
            (off1_after_append - off1_mid).abs() < 2.0,
            "restored scrolled-up thread stays unpinned on append: {off1_after_append} vs {off1_mid}"
        );

        // 5. Switching back to thread 2 restores offset 0 (top) and stays unpinned on append.
        rt.update(|s, tx| s.select_thread(&id2, tx));
        redraw(&mut rt);
        let (off2_restored, _) = scroll_state(&rt);
        assert!(
            off2_restored < 1.0,
            "thread 2 restored top offset: {off2_restored}"
        );
        rt.state.threads[1].messages.push(ChatMessage::new(
            "t2-extra".into(),
            MessageRole::Assistant,
            long_body.clone(),
        ));
        redraw(&mut rt);
        let (off2_after_append, _) = scroll_state(&rt);
        assert!(
            off2_after_append < 1.0,
            "restored top-scrolled thread stays unpinned on append: {off2_after_append}"
        );

        // 6. Scrolling thread 1 back to the bottom re-pins it so future visits open at the new bottom.
        rt.update(|s, tx| s.select_thread(&id1, tx));
        redraw(&mut rt);
        for _ in 0..10 {
            press(&mut rt, Key::PageDown);
            settle(&mut rt);
        }
        let (off1_rebottom, max1_now) = scroll_state(&rt);
        assert!((off1_rebottom - max1_now).abs() < 1.5);
        rt.update(|s, tx| s.select_thread(&id2, tx));
        redraw(&mut rt);
        rt.state.threads[0].messages.push(ChatMessage::new(
            "t1-extra-2".into(),
            MessageRole::Assistant,
            long_body,
        ));
        rt.update(|s, tx| s.select_thread(&id1, tx));
        redraw(&mut rt);
        let (off1_final, max1_final) = scroll_state(&rt);
        assert!(max1_final > max1_now + 50.0);
        assert!(
            (off1_final - max1_final).abs() < 1.5,
            "re-pinned thread follows new bottom on return: {off1_final} vs {max1_final}"
        );
    }

    #[test]
    fn enter_folds_the_steps_under_the_cursor_and_clicking_the_composer_types_again() {
        let mut rt = headless();
        press(&mut rt, Key::Escape);
        assert_eq!(cursor(&rt), Some("msg-2"));
        press(&mut rt, Key::Enter);
        assert!(rt.state.open_steps.contains("msg-2"));

        click(&mut rt, "composer-input");
        assert_eq!(rt.state.mode, Mode::Insert);
        type_text(&mut rt, "j");
        assert_eq!(rt.state.draft.text, "j", "letters type again");
    }

    /// The demo thread with a second finished turn after the first, both points to go
    /// back to: `msg-1`, `msg-2`, `msg-x`, `msg-y`.
    fn two_turns(rt: &mut Runtime<AppState>) {
        let thread = rt.state.current_thread_mut().unwrap();
        thread.messages.truncate(2);
        let prompt = ChatMessage::new("msg-x".into(), MessageRole::User, "Now the docs".into());
        let answer = ChatMessage {
            harness: Some(HarnessKind::Claude),
            ..ChatMessage::new("msg-y".into(), MessageRole::Assistant, "Done.".into())
        };
        thread.messages.extend([prompt, answer]);
        for msg in &mut thread.messages {
            msg.rewind_point = msg.role == MessageRole::Assistant;
        }
        redraw(rt);
    }

    #[test]
    fn f_forks_from_the_turn_under_the_cursor_into_a_new_thread() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        two_turns(&mut rt);
        press(&mut rt, Key::Escape);
        type_text(&mut rt, "g");
        assert_eq!(cursor(&rt), Some("msg-1"));
        type_text(&mut rt, "f");
        let sent: Vec<_> = rx.try_iter().collect();
        let [
            ClientRequest::ForkThread {
                source_thread_id,
                new_thread_id,
                at_message,
                ..
            },
        ] = sent.as_slice()
        else {
            panic!("{sent:?}");
        };
        assert_eq!(source_thread_id, "thread-1");
        assert_eq!(
            at_message.as_deref(),
            Some("msg-2"),
            "a prompt's turn ends with its reply"
        );
        assert_eq!(rt.state.pending_select.as_ref(), Some(new_thread_id));
        assert_eq!(rt.state.mode, Mode::Insert, "the fork opens ready to type");

        // A turn from before armadad restarted can't be gone back to: it says so.
        rt.state.current_thread_mut().unwrap().messages[1].rewind_point = false;
        press(&mut rt, Key::Escape);
        type_text(&mut rt, "g");
        type_text(&mut rt, "f");
        assert!(rx.try_iter().next().is_none());
        assert_eq!(rt.state.last_notice.as_deref(), Some(UNAVAILABLE_POINT));
    }

    #[test]
    fn r_asks_once_then_rolls_back_to_the_turn_under_the_cursor() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        two_turns(&mut rt);
        press(&mut rt, Key::Escape);
        type_text(&mut rt, "r");
        assert!(rx.try_iter().next().is_none());
        assert!(
            rt.state.last_notice.is_some(),
            "the latest turn has nothing to drop"
        );

        type_text(&mut rt, "k");
        type_text(&mut rt, "k");
        assert_eq!(cursor(&rt), Some("msg-2"));
        type_text(&mut rt, "r");
        assert!(rx.try_iter().next().is_none(), "the first r only asks");
        let hint = texts_in(&rt, "mode-hint").join(" ");
        assert!(hint.contains("r again"), "{hint}");
        type_text(&mut rt, "j");
        type_text(&mut rt, "k");
        type_text(&mut rt, "r");
        assert!(rx.try_iter().next().is_none(), "moving away called it off");
        type_text(&mut rt, "r");
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(
                sent.as_slice(),
                [ClientRequest::RollbackThread { thread_id, message_id }]
                    if thread_id == "thread-1" && message_id == "msg-2"
            ),
            "{sent:?}"
        );
        assert_eq!(cursor(&rt), Some("msg-2"));
    }

    #[test]
    fn e_edits_a_prompt_in_the_composer_and_esc_gives_the_draft_back() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        two_turns(&mut rt);
        rt.state.draft = TextEdit::new("unsent idea");
        redraw(&mut rt);
        press(&mut rt, Key::Escape);
        // On an answer, e edits the prompt it answers.
        type_text(&mut rt, "e");
        assert_eq!(rt.state.draft.text, "Now the docs");
        assert_eq!(rt.state.mode, Mode::Insert);
        assert!(composer_focused(&rt));
        assert!(rt.find("editing-banner").is_some());

        press(&mut rt, Key::Escape);
        assert_eq!(
            rt.state.draft.text, "unsent idea",
            "cancelling restores the draft"
        );
        assert!(rt.find("editing-banner").is_none());
        assert_eq!(
            rt.state.mode,
            Mode::Insert,
            "that Esc only cancelled the edit"
        );

        press(&mut rt, Key::Escape);
        type_text(&mut rt, "g");
        type_text(&mut rt, "e");
        type_text(&mut rt, " again");
        press(&mut rt, Key::Enter);
        let sent: Vec<_> = rx.try_iter().collect();
        let [ClientRequest::SendPrompt { text, replaces, .. }] = sent.as_slice() else {
            panic!("{sent:?}");
        };
        assert_eq!(
            text,
            &format!("{} again", demo::state().threads[0].messages[0].content)
        );
        assert_eq!(
            replaces.as_deref(),
            Some("msg-1"),
            "the first prompt starts over"
        );
        assert!(rt.state.editing.is_none());
    }

    #[test]
    fn esc_in_a_picker_or_rename_closes_it_instead() {
        let mut rt = headless();
        rt.key(cmd_key('k'));
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Escape);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        assert_eq!(
            rt.state.mode,
            Mode::Insert,
            "closing the picker isn't leaving the composer"
        );
    }

    #[test]
    fn esc_during_a_turn_interrupts_it_and_brings_the_queue_back() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        let thread = rt.state.current_thread_mut().unwrap();
        thread.messages.extend(demo::streaming_turn());
        thread.queued = demo::queued();
        rt.state.draft = TextEdit::new("also check clippy");
        redraw(&mut rt);

        // One Esc only asks for another: it's easy to press by accident.
        press(&mut rt, Key::Escape);
        assert_eq!(rx.try_iter().count(), 0);
        assert!(rt.find("stop-hint").is_some());
        // One long after doesn't count.
        rt.state.stop_armed = Some(Instant::now() - STOP_WINDOW);
        press(&mut rt, Key::Escape);
        assert_eq!(rx.try_iter().count(), 0, "a stale first press starts over");
        press(&mut rt, Key::Escape);
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.as_slice(), [ClientRequest::InterruptTurn { thread_id }] if thread_id == "thread-1"),
            "{sent:?}"
        );
        assert!(rt.find("stop-hint").is_none());
        assert_eq!(
            rt.state.mode,
            Mode::Insert,
            "the second Esc only interrupts"
        );
        assert!(rt.state.current_thread().unwrap().queued.is_empty());
        assert_eq!(
            rt.state.draft.text,
            "also check clippy\n\nThen update the README with the new commands\n\n\
             And open a draft PR when it's green"
        );

        // Once the turn has stopped, Esc moves to the messages.
        let thread = rt.state.current_thread_mut().unwrap();
        let answer = thread.messages.last_mut().unwrap();
        answer.streaming = false;
        answer.interrupted = true;
        redraw(&mut rt);
        let footer = texts_in(&rt, "msg-msg-4");
        assert!(
            footer.iter().any(|t| t.ends_with("· Interrupted")),
            "{footer:?}"
        );
        press(&mut rt, Key::Escape);
        assert_eq!(cursor(&rt), Some("msg-4"));
    }

    #[test]
    fn cmd_plus_and_minus_zoom_the_ui_and_cmd_0_resets_it() {
        let mut rt = headless();
        let width = |rt: &Runtime<AppState>| {
            let e = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("composer-box"));
            e.expect("composer").rect[2]
        };
        let before = width(&rt);
        rt.key(cmd_key('='));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.zoom, 1.25);
        rt.key(KeyEvent {
            key: Key::Command('='),
            mods: Mods {
                cmd: true,
                shift: true,
                ..Mods::default()
            },
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.zoom, 1.5);
        for _ in 0..20 {
            rt.key(cmd_key('-'));
        }
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.zoom, 0.5, "zooming out stops at the last step");
        rt.key(cmd_key('0'));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.zoom, DEFAULT_ZOOM);
        assert_eq!(width(&rt), before);
        assert_eq!(next_zoom(2.0, 1), 2.0);
    }

    #[test]
    fn an_assistant_turn_names_its_harness_only_when_it_changes() {
        let mut rt = headless();
        let thread = rt.state.current_thread_mut().unwrap();
        let mut codex = thread.messages[1].clone();
        assert_eq!(codex.role, MessageRole::Assistant);
        codex.id = "msg-codex".into();
        codex.harness = Some(HarnessKind::Codex);
        thread.messages.push(codex);
        redraw(&mut rt);
        let first = texts_in(&rt, "msg-msg-2");
        assert!(!first.iter().any(|t| t == "Claude"), "{first:?}");
        let switched = texts_in(&rt, "msg-msg-codex");
        assert!(switched.iter().any(|t| t == "Codex"), "{switched:?}");
    }

    #[test]
    fn sidebar_shows_last_activity_and_working_threads() {
        let mut rt = headless();
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        rt.set_wall_time(now);
        let at = 1_800_000_000 - 5 * 60;
        for thread in &mut rt.state.threads {
            thread.created_at = Some(at);
            thread.messages.clear();
        }
        rt.state.threads[1].status = ThreadStatus::Busy;
        redraw(&mut rt);

        let idle = thread_row_key(&rt.state.threads[0].id);
        let busy = thread_row_key(&rt.state.threads[1].id);
        let idle_texts = texts_in(&rt, &idle);
        let busy_texts = texts_in(&rt, &busy);
        assert!(
            idle_texts.iter().any(|t| t == "5m"),
            "an idle row shows its age: {idle_texts:?}"
        );
        assert!(
            !busy_texts.iter().any(|t| t == "5m"),
            "a running row has no age: {busy_texts:?}"
        );

        // The label ages on its own once the minute turns.
        rt.advance_wall_time(std::time::Duration::from_secs(60));
        rt.frame(1.0 / 60.0);
        let idle_texts = texts_in(&rt, &idle);
        assert!(idle_texts.iter().any(|t| t == "6m"), "{idle_texts:?}");
    }

    #[test]
    fn sidebar_sweeps_working_titles_and_bolds_those_that_wait_too() {
        let mut rt = headless();
        demo::with_working(&mut rt.state);
        redraw(&mut rt);
        // What a row has under `key`, as in its title's `label`.
        let part = |rt: &Runtime<AppState>, thread: usize, key: &str| {
            let row = thread_row_key(&rt.state.threads[thread].id);
            let of_row = |e: &rune::ElementInfo| {
                let mut path = e.path.split('/');
                !e.exiting && path.any(|seg| seg == row) && path.next_back() == Some(key)
            };
            rt.elements().into_iter().find(of_row)
        };
        let [selected, unread, working, idle, asks] = [0, 1, 2, 3, 5];
        for thread in [selected, working] {
            assert!(part(&rt, thread, "sweep").is_some(), "{thread} sweeps");
        }
        for thread in [unread, idle, asks] {
            assert!(part(&rt, thread, "sweep").is_none(), "{thread} rests");
        }

        // The highlight moves, while the bright copy in it stays on the title.
        let label = part(&rt, working, "label").unwrap().rect;
        let mut seen = Vec::new();
        for _ in 0..8 {
            for _ in 0..12 {
                rt.frame(1.0 / 60.0);
            }
            let bright = part(&rt, working, "bright").unwrap().rect;
            assert!(
                (bright[0] - label[0]).abs() < 1.0,
                "{bright:?} on {label:?}"
            );
            assert!(
                (bright[2] - label[2]).abs() < 1.0,
                "{bright:?} on {label:?}"
            );
            seen.push(part(&rt, working, "sweep").unwrap().rect[0]);
        }
        assert!(seen.windows(2).all(|x| x[0] != x[1]), "{seen:?}");

        // Rune can move it without repainting the window, except for a step here and there
        // (when a letter appears, say). Cut off with an ellipsis, it never could.
        let refused = rt.loop_step_checked_headless(1.0 / 30.0).err();
        assert_ne!(refused, Some("a slide over input"));

        let weight = |thread| {
            part(&rt, thread, "label")
                .unwrap()
                .text_style
                .unwrap()
                .weight
        };
        assert_eq!([unread, asks, idle].map(weight), [650.0, 650.0, 400.0]);
    }

    #[test]
    fn coming_back_to_a_workspace_looks_at_its_files_again() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        let refreshed = |rx: &mpsc::Receiver<ClientRequest>| -> Vec<String> {
            let path = |req| match req {
                ClientRequest::RefreshWorkspace { path } => Some(path),
                _ => None,
            };
            rx.try_iter().filter_map(path).collect()
        };
        rt.window_focus(false);
        rt.frame(1.0 / 60.0);
        assert!(refreshed(&rx).is_empty());
        rt.window_focus(true);
        rt.frame(1.0 / 60.0);
        assert_eq!(refreshed(&rx), [demo::WORKSPACE]);
        rt.update(|s, tx| s.select_thread("thread-3", tx));
        assert!(refreshed(&rx).is_empty(), "the same workspace");
        rt.update(|s, tx| s.select_thread("thread-6", tx));
        assert_eq!(refreshed(&rx), [demo::SCRATCH]);
    }

    /// Clicks the element keyed `key` inside the one keyed `within`.
    fn click_in(rt: &mut Runtime<AppState>, within: &str, key: &str) {
        let e = rt
            .elements()
            .into_iter()
            .find(|e| {
                let mut path = e.path.split('/');
                path.any(|seg| seg == within) && e.path.rsplit('/').next() == Some(key)
            })
            .unwrap_or_else(|| panic!("{key} in {within}"));
        let [x, y, w, h] = e.rect;
        let (x, y) = (x + w / 2.0, y + h / 2.0);
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn images_pasted_or_dropped_go_with_the_prompt() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        click(&mut rt, "composer-input");
        assert!(composer_focused(&rt));

        let shot = demo::picture(40, 30, [255, 255, 255], [0, 0, 0]);
        let image = rune::ClipboardImage::from_png(shot.clone()).unwrap();
        rt.paste_content(rune::ClipboardContent::new("").with_image(image));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.draft_images.len(), 1);
        assert_eq!(rt.state.draft.text, "", "the image isn't pasted as text");
        assert!(rt.find("draft-images").is_some());

        // Dropped files: an image joins the draft's, another file goes in as its path.
        let dir = std::env::temp_dir().join(format!("armada-drop-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let photo = dir.join("photo.png");
        std::fs::write(&photo, demo::picture(10, 10, [9, 9, 9], [99, 99, 99])).unwrap();
        let notes = dir.join("notes.txt");
        std::fs::write(&notes, "notes").unwrap();
        let (x, y) = rt.find("transcript").unwrap();
        rt.drop_files(vec![photo, notes.clone()], Some((x, y)));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.draft_images.len(), 2);
        assert_eq!(rt.state.draft.text, notes.display().to_string());
        assert_eq!(rt.state.draft_images[1].attachment.name, "photo.png");

        // Backspace in an empty draft takes back the last image.
        rt.state.draft = TextEdit::new("");
        rt.state.draft.focused = true;
        redraw(&mut rt);
        press(&mut rt, Key::Backspace);
        assert_eq!(rt.state.draft_images.len(), 1);

        // Images alone send.
        press(&mut rt, Key::Enter);
        let sent: Vec<_> = rx.try_iter().collect();
        let [
            ClientRequest::SendPrompt {
                text, attachments, ..
            },
        ] = sent.as_slice()
        else {
            panic!("{sent:?}");
        };
        assert_eq!(text, "");
        let [armada_proto::NewAttachment::Upload { id, name, data }] = attachments.as_slice()
        else {
            panic!("{attachments:?}");
        };
        assert_eq!(name, "Pasted image.png");
        assert_eq!(armada_proto::b64::decode(data), Some(shot));
        assert!(rt.state.draft_images.is_empty());
        // The UI shows what it sent from its own copy, without asking armadad.
        assert!(rt.state.pictures.contains(&attachment_key(id)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn images_load_from_armadad_for_prompts_and_replies() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        let attachment = armada_proto::Attachment {
            id: new_id(),
            name: "shot.png".into(),
            mime: "image/png".into(),
        };
        let thread = rt.state.current_thread_mut().unwrap();
        let thread_id = thread.id.clone();
        thread.messages = vec![
            ChatMessage {
                attachments: vec![attachment.clone()],
                ..ChatMessage::new("p".into(), MessageRole::User, "what's this".into())
            },
            ChatMessage::new(
                "a".into(),
                MessageRole::Assistant,
                "A plot:\n\n![plot](out/plot.png)\n\n![tracker](https://example.com/t.png)".into(),
            ),
        ];
        rt.state.fetch_pictures();
        rt.state.fetch_pictures();
        let asked: Vec<_> = rx
            .try_iter()
            .map(|req| match req {
                ClientRequest::FetchImage { source, .. } => source,
                other => panic!("{other:?}"),
            })
            .collect();
        let plot = ImageSource::File {
            path: "out/plot.png".into(),
        };
        let shot = ImageSource::Attachment {
            id: attachment.id.clone(),
        };
        // Once each, and never the web image.
        assert_eq!(asked, [shot.clone(), plot.clone()]);

        let loaded = |source: ImageSource, png: Vec<u8>| ServerEvent::ImageLoaded {
            thread_id: thread_id.clone(),
            source,
            mime: Some("image/png".into()),
            data: Some(armada_proto::b64::encode(&png)),
            error: None,
        };
        let png = demo::picture(120, 60, [200, 0, 0], [0, 0, 200]);
        assert!(rt.state.apply_server_event(loaded(shot, png.clone())));
        assert!(rt.state.apply_server_event(loaded(plot, png)));
        rt.state.pictures.wait_all();
        redraw(&mut rt);
        let image = |label: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.role == "image" && e.label.as_deref() == Some(label))
                .unwrap_or_else(|| panic!("{label} shown"))
        };
        assert_eq!(
            image("shot.png").rect[3],
            180.0,
            "a single image shows large"
        );
        // The reply's image draws at its own size, not as a broken-image glyph.
        assert_eq!(image("plot").rect[2..], [120.0, 60.0]);
    }

    #[test]
    fn editing_a_prompt_keeps_its_images() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        two_turns(&mut rt);
        let attachment = armada_proto::Attachment {
            id: new_id(),
            name: "shot.png".into(),
            mime: "image/png".into(),
        };
        let thread = rt.state.current_thread_mut().unwrap();
        thread.messages[2].attachments = vec![attachment.clone()];
        redraw(&mut rt);
        press(&mut rt, Key::Escape);
        type_text(&mut rt, "e");
        assert_eq!(rt.state.draft_images.len(), 1);
        type_text(&mut rt, "!");
        press(&mut rt, Key::Enter);
        let sent: Vec<_> = rx.try_iter().collect();
        let [ClientRequest::SendPrompt { attachments, .. }] = sent.as_slice() else {
            panic!("{sent:?}");
        };
        assert_eq!(
            attachments,
            &[armada_proto::NewAttachment::Keep { attachment }],
            "an image armadad keeps isn't uploaded again"
        );
    }

    #[test]
    fn links_in_replies_open_web_pages_and_workspace_files() {
        let workspace = std::env::temp_dir().join(format!("armada-links-{}", new_id()));
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::write(workspace.join("src/notes.txt"), "notes").unwrap();
        std::fs::write(workspace.join("src/guide.md"), "# Guide").unwrap();
        let script = workspace.join("run.sh");
        std::fs::write(&script, "echo hi").unwrap();

        let mut rt = headless();
        let thread = &mut rt.state.threads[0];
        thread.workspace = workspace.display().to_string();
        thread.messages = vec![ChatMessage::new(
            "links".into(),
            MessageRole::Assistant,
            "[the docs](https://example.com/docs)\n\n[notes](src/notes.txt:3)\n\n\
             [guide](src/guide.md)\n\n[script](run.sh)\n\n[gone](src/missing.rs)"
                .into(),
        )];
        redraw(&mut rt);
        let click_text = |rt: &mut Runtime<AppState>, label: &str| {
            let e = rt
                .elements()
                .into_iter()
                .find(|e| e.role == "link" && e.text.as_deref() == Some(label))
                .unwrap_or_else(|| panic!("{label} shown"));
            let [x, y, w, h] = e.rect;
            let (x, y) = (x + w / 2.0, y + h / 2.0);
            rt.pointer_move(x, y);
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };

        click_text(&mut rt, "the docs");
        assert_eq!(rt.take_url_requests(), ["https://example.com/docs"]);

        click_text(&mut rt, "notes");
        click_text(&mut rt, "script");
        let opened: Vec<_> = rt
            .take_path_requests()
            .into_iter()
            .map(|r| (r.action, r.path))
            .collect();
        assert_eq!(
            opened,
            [
                (rune::PathAction::Open, workspace.join("src/notes.txt")),
                // Opening a script would run it: it's shown in Finder instead.
                (rune::PathAction::Reveal, script.clone()),
            ]
        );

        // Local Markdown links open inside Armada's document pane rather than externally.
        click_text(&mut rt, "guide");
        assert!(rt.take_path_requests().is_empty());
        assert!(rt.state.open_doc.is_some());
        rt.update(|s, _| s.close_doc());
        redraw(&mut rt);

        click_text(&mut rt, "gone");
        assert!(rt.take_path_requests().is_empty());
        let notice = rt.state.last_notice.clone().unwrap_or_default();
        assert!(notice.contains("src/missing.rs"), "{notice}");

        // Code that names a file, as Claude Code cites it, is a link to the file; other
        // code stays code.
        let thread = &mut rt.state.threads[0];
        thread.messages = vec![ChatMessage::new(
            "cited".into(),
            MessageRole::Assistant,
            "See `src/notes.txt:3`, not `src/missing.rs:9`, `cargo test` or `v1.2`.".into(),
        )];
        redraw(&mut rt);
        let links: Vec<String> = rt
            .elements()
            .into_iter()
            .filter(|e| e.role == "link")
            .filter_map(|e| e.text)
            .collect();
        assert_eq!(links, ["src/notes.txt:3"]);
        click_text(&mut rt, "src/notes.txt:3");
        let opened: Vec<_> = rt
            .take_path_requests()
            .into_iter()
            .map(|r| r.path)
            .collect();
        assert_eq!(opened, [workspace.join("src/notes.txt")]);
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn links_render_in_primary_ink_with_accent_underline() {
        let close = |a: [f32; 4], b: [f32; 4]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.02);
        let has_underline = |rt: &Runtime<AppState>, rect: [f32; 4], color: rune::Color| {
            let want = color.premul_srgb(1.0);
            rt.instances.iter().any(|i| {
                i.kind() == Some(rune::render::Kind::Rect)
                    && i.rect[3] >= 0.5
                    && i.rect[3] <= 4.5
                    && i.rect[2] > 10.0
                    && i.rect[0] + i.rect[2] > rect[0] - 4.0
                    && i.rect[0] < rect[0] + rect[2] + 4.0
                    && i.rect[1] >= rect[1]
                    && i.rect[1] <= rect[1] + rect[3] + 8.0
                    && close(i.fill, want)
            })
        };
        let glyph_count = |rt: &Runtime<AppState>, rect: [f32; 4], color: rune::Color| {
            let want = color.premul_srgb(1.0);
            rt.instances
                .iter()
                .filter(|i| {
                    i.kind() == Some(rune::render::Kind::Glyph)
                        && i.rect[0] + i.rect[2] * 0.5 >= rect[0] - 4.0
                        && i.rect[0] + i.rect[2] * 0.5 <= rect[0] + rect[2] + 4.0
                        && i.rect[1] + i.rect[3] * 0.5 >= rect[1] - 4.0
                        && i.rect[1] + i.rect[3] * 0.5 <= rect[1] + rect[3] + 4.0
                        && close(i.fill, want)
                })
                .count()
        };

        let mut rt = headless();
        rt.state.zoom = 1.0; // it looks for the underline in points
        rt.state.threads[0].messages = vec![ChatMessage::new(
            "styled-link".into(),
            MessageRole::Assistant,
            "Read [the docs](https://example.com/docs) first.".into(),
        )];
        redraw(&mut rt);

        let k = theme::kit(false, AccentColor::default());
        let accent = theme::accent(&k);
        let link = rt
            .elements()
            .into_iter()
            .find(|e| e.role == "link" && e.text.as_deref() == Some("the docs"))
            .expect("link rendered");
        // `rt.instances` are in physical pixels (`scale = 2.0`), while `link.rect` is in points.
        let px_rect = link.rect.map(|v| v * 2.0);

        assert!(
            glyph_count(&rt, px_rect, k.c.text_base) > 0,
            "link text uses primary ink"
        );
        assert_eq!(
            glyph_count(&rt, px_rect, k.c.text_accent),
            0,
            "link text is not blue"
        );
        assert!(
            has_underline(&rt, px_rect, accent.underline),
            "resting link has the accent underline"
        );

        let [x, y, w, h] = link.rect;
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.frame(1.0 / 60.0);
        assert!(
            has_underline(&rt, px_rect, accent.underline_hover),
            "hovered link switches to the hover underline"
        );
    }

    #[test]
    fn a_reply_waits_on_the_user_until_its_thread_is_shown() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        redraw(&mut rt);
        // Thread 2's reply came after the user last looked at it.
        assert_eq!(texts_in(&rt, "need-you"), ["1 needs you"]);
        let row = thread_row_key("thread-2");
        let marked = |rt: &Runtime<AppState>, row: &str| {
            rt.elements().into_iter().any(|e| {
                !e.exiting && e.path.contains(row) && e.path.rsplit('/').next() == Some("mark")
            })
        };
        assert!(marked(&rt, &row), "its row has a dot");
        assert!(!marked(&rt, &thread_row_key("thread-3")));

        click(&mut rt, "need-you");
        assert_eq!(
            rt.state.selected_thread, "thread-2",
            "it shows the waiting thread"
        );
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.as_slice(), [ClientRequest::MarkSeen { thread_id }] if thread_id == "thread-2"),
            "{sent:?}"
        );
        redraw(&mut rt);
        assert_eq!(texts_in(&rt, "need-you"), ["Nothing needs you"]);
        assert!(!marked(&rt, &row));

        // A reply that finishes in another thread waits there, from armadad's side too.
        let at = rt.state.threads[2].seen_at.unwrap();
        rt.state.apply_server_event(ServerEvent::ThreadMarked {
            thread_id: "thread-3".into(),
            archived: false,
            seen_at: Some(at - 3 * 24 * 3600),
        });
        redraw(&mut rt);
        assert_eq!(texts_in(&rt, "need-you"), ["1 needs you"]);
    }

    #[test]
    fn a_call_waits_until_the_user_allows_or_declines_it() {
        let mut rt = headless();
        demo::with_approval(&mut rt.state);
        demo::ask_for_edit(&mut rt.state);
        let rx = connect(&mut rt);
        redraw(&mut rt);
        assert_eq!(texts_in(&rt, "need-you"), ["2 need you"]);
        let calls: Vec<_> = {
            let reply = rt.state.threads[0].messages.last().unwrap();
            reply.waiting().map(|call| call.call_id.clone()).collect()
        };
        let card = texts_in(&rt, &format!("approval-{}", calls[0]));
        assert!(
            card.contains(&"Antigravity asks to run a command".to_owned()),
            "{card:?}"
        );
        click(&mut rt, &format!("Allow-{}", calls[0]));
        click(&mut rt, &format!("Decline-{}", calls[1]));
        let sent: Vec<_> = rx
            .try_iter()
            .filter_map(|request| match request {
                ClientRequest::RespondPermission {
                    thread_id,
                    call_id,
                    allow,
                } => Some((thread_id, call_id, allow)),
                _ => None,
            })
            .collect();
        let thread = rt.state.threads[0].id.clone();
        assert_eq!(
            sent,
            [
                (thread.clone(), calls[0].clone(), true),
                (thread, calls[1].clone(), false),
            ]
        );
        // armadad says they no longer wait.
        let reply = rt.state.threads[0].messages.last_mut().unwrap();
        for part in &mut reply.parts {
            if let armada_proto::MessagePart::Tool(tool) = part {
                tool.state = armada_proto::ToolState::Declined;
            }
        }
        redraw(&mut rt);
        assert!(texts_in(&rt, &format!("approval-{}", calls[0])).is_empty());
        assert_eq!(texts_in(&rt, "need-you"), ["1 needs you"]);
    }

    #[test]
    fn threads_archive_one_by_one_or_all_inactive_at_once() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        // Thread 4 has been idle for days: it's under "Inactive", not in its workspace.
        let armada = texts_in(&rt, &workspace_key(demo::WORKSPACE));
        assert!(
            armada.iter().any(|t| t == "Tailscale Remote Hands"),
            "{armada:?}"
        );
        assert!(
            !armada.iter().any(|t| t == "Clipboard image paste"),
            "{armada:?}"
        );
        assert!(
            texts_in(&rt, "inactive")
                .iter()
                .any(|t| t == "Inactive last 72h")
        );
        assert!(texts_in(&rt, "archived").iter().any(|t| t == "1"));

        click(&mut rt, "archive-inactive");
        click_in(&mut rt, &thread_row_key("thread-3"), "action");
        let sent: Vec<_> = rx.try_iter().collect();
        let [
            ClientRequest::ArchiveThreads {
                thread_ids: inactive,
                archived: true,
            },
            ClientRequest::ArchiveThreads {
                thread_ids: one,
                archived: true,
            },
        ] = sent.as_slice()
        else {
            panic!("{sent:?}");
        };
        assert_eq!(inactive, &["thread-4"]);
        assert_eq!(one, &["thread-3"]);
        redraw(&mut rt);
        assert!(
            texts_in(&rt, "inactive").is_empty(),
            "nothing is inactive now"
        );
        assert!(texts_in(&rt, "archived").iter().any(|t| t == "3"));

        // Restoring comes back from armadad for every client.
        rt.state.apply_server_event(ServerEvent::ThreadMarked {
            thread_id: "thread-3".into(),
            archived: false,
            seen_at: rt.state.threads[2].seen_at,
        });
        redraw(&mut rt);
        let armada = texts_in(&rt, &workspace_key(demo::WORKSPACE));
        assert!(
            armada.iter().any(|t| t == "Tailscale Remote Hands"),
            "{armada:?}"
        );
    }

    #[test]
    fn activity_label_is_compact_and_says_when_it_changes() {
        let now = 1_800_000_000;
        assert_eq!(
            activity_label(now - 30, now),
            ("now".into(), Some(now + 30))
        );
        assert_eq!(
            activity_label(now - 5 * 60, now),
            ("5m".into(), Some(now + 60))
        );
        assert_eq!(
            activity_label(now - 3 * 3600 - 10, now),
            ("3h".into(), Some(now + 3590))
        );
        assert_eq!(activity_label(now - 2 * 86_400, now).0, "2d");
        let (old, changes) = activity_label(now - 30 * 86_400, now);
        assert!(old.chars().next().is_some_and(char::is_alphabetic), "{old}");
        assert_eq!(changes, None);
        // Clocks that disagree never show a negative age.
        assert_eq!(activity_label(now + 90, now).0, "now");
    }

    #[test]
    fn branches_and_worktrees_are_picked_or_made_from_one_list() {
        use ClientRequest::{AddWorktree, ListBranches, OpenWorkspace, SwitchBranch};
        let workspace = || demo::WORKSPACE.to_owned();
        let elsewhere = "/home/you/.armada/worktrees/armada-fix-login";
        let switch = |branch: &str, create| SwitchBranch {
            workspace: workspace(),
            branch: branch.into(),
            create,
        };
        let add = |branch: &str, create| AddWorktree {
            workspace: workspace(),
            branch: branch.into(),
            create,
        };
        let open = |path: &str| OpenWorkspace { path: path.into() };
        for (command, query, request) in [
            ("/branch", "feat", Some(switch("feat/git", false))),
            ("/branch", "main", None),
            ("/branch", "new-one", Some(switch("new-one", true))),
            // Git won't have it in two places.
            ("/branch", "fix-login", Some(open(elsewhere))),
            ("/worktree", "fix-login", Some(open(elsewhere))),
            ("/worktree", "feat/git", Some(add("feat/git", false))),
            ("/worktree", "new-one", Some(add("new-one", true))),
        ] {
            let mut rt = headless();
            let rx = connect(&mut rt);
            click(&mut rt, "composer-input");
            type_text(&mut rt, "/");
            type_text(&mut rt, &command[1..]);
            press(&mut rt, Key::Enter);
            let asked: Vec<_> = rx.try_iter().collect();
            let list = ListBranches {
                workspace: workspace(),
            };
            assert_eq!(asked, [list]);
            // Nothing to pick, or make, before armadad says what there is.
            type_text(&mut rt, query);
            press(&mut rt, Key::Enter);
            assert!(rx.try_iter().next().is_none());
            rt.state.apply_server_event(ServerEvent::BranchesListed {
                workspace: workspace(),
                branches: demo::branches(),
            });
            redraw(&mut rt);
            press(&mut rt, Key::Enter);
            assert!(matches!(rt.state.overlay, ActiveOverlay::None));
            let sent: Vec<_> = rx.try_iter().collect();
            assert_eq!(
                sent,
                request.into_iter().collect::<Vec<_>>(),
                "{command} {query}"
            );
        }
    }

    #[test]
    fn branch_menu_shows_remote_status_and_pull_command_pulls_workspace() {
        let mut rt = headless();
        let rx = connect(&mut rt);

        // /branch shows upstream status beside branches that track a remote.
        click(&mut rt, "composer-input");
        type_text(&mut rt, "/");
        type_text(&mut rt, "branch");
        press(&mut rt, Key::Enter);
        let _ = rx.try_iter().count();
        rt.state.apply_server_event(ServerEvent::BranchesListed {
            workspace: demo::WORKSPACE.to_owned(),
            branches: demo::branches(),
        });
        redraw(&mut rt);
        let listed: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| !e.exiting)
            .filter_map(|e| e.text)
            .collect();
        assert!(
            listed.iter().any(|t| t == "up to date"),
            "expected 'up to date' in branch menu: {listed:?}"
        );
        assert!(
            listed.iter().any(|t| t == "2 behind"),
            "expected '2 behind' in branch menu: {listed:?}"
        );
        press(&mut rt, Key::Escape);

        // /pull sends PullBranch for the active workspace and shows a notice while running.
        type_text(&mut rt, "/");
        type_text(&mut rt, "pull");
        press(&mut rt, Key::Enter);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        let sent: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            sent,
            vec![ClientRequest::PullBranch {
                workspace: demo::WORKSPACE.to_owned(),
            }]
        );
        assert_eq!(rt.state.last_notice.as_deref(), Some("Pulling…"));
    }

    #[test]
    fn the_accent_menu_previews_keeps_and_saves_the_pick() {
        let mut rt = headless();
        let (tx, saved) = mpsc::channel();
        rt.state.save_accent = Some(tx);
        let bubble = |rt: &Runtime<AppState>| {
            let k = theme::kit(false, rt.state.shown_accent());
            theme::accent(&k).subtle
        };
        let apricot = bubble(&rt);
        let menu = |rt: &mut Runtime<AppState>| {
            rt.key(cmd_key('k'));
            rt.frame(1.0 / 60.0);
            type_text(rt, "accent");
            press(rt, Key::Enter);
        };

        // Moving through the list shows each colour; Escape puts the picked one back.
        menu(&mut rt);
        assert_eq!(rt.state.shown_accent(), rt.state.accent);
        press(&mut rt, Key::Down);
        assert_eq!(rt.state.shown_accent().name(), "Tangerine");
        assert_ne!(bubble(&rt), apricot);
        press(&mut rt, Key::Escape);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        assert_eq!(bubble(&rt), apricot);
        assert!(saved.try_recv().is_err(), "nothing picked, nothing saved");

        // By family, then by hex code.
        menu(&mut rt);
        type_text(&mut rt, "blue");
        assert_eq!(rt.state.shown_accent().family(), "Blue");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.accent.name(), "Aqua");
        assert_eq!(saved.try_recv(), Ok(rt.state.accent));

        menu(&mut rt);
        type_text(&mut rt, "#aabbc");
        assert_eq!(rt.state.shown_accent(), rt.state.accent, "not a colour yet");
        type_text(&mut rt, "c");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.accent, AccentColor::Custom(0xaabbcc));
        assert_eq!(saved.try_recv(), Ok(rt.state.accent));

        // The hex code in use leads the list, checked.
        menu(&mut rt);
        assert_eq!(rt.state.shown_accent(), rt.state.accent);
        rt.find("command-menu-input").expect("the menu shows");
        press(&mut rt, Key::Down);
        assert_eq!(rt.state.shown_accent(), AccentColor::default());
    }

    #[test]
    fn the_context_inspector_asks_shows_and_follows_the_thread() {
        let mut rt = headless();
        let reads = |rt: &Runtime<AppState>, needle: &str| {
            let shown = texts_in(rt, "context-inspector");
            shown.iter().any(|text| text.contains(needle))
        };
        demo::with_context(&mut rt.state);
        let ActiveOverlay::Context {
            thread_id,
            report: Some(report),
            ..
        } = std::mem::replace(&mut rt.state.overlay, ActiveOverlay::None)
        else {
            panic!("the scene shows a report");
        };
        let rx = connect(&mut rt);
        redraw(&mut rt);
        let asked = |rx: &mpsc::Receiver<ClientRequest>| {
            let wanted = ClientRequest::InspectContext {
                thread_id: thread_id.clone(),
            };
            rx.try_iter().filter(|req| *req == wanted).count()
        };

        for cmd in palette::COMMANDS {
            let found = palette::filtered_commands(cmd.slash);
            assert_eq!(found[0].0.id, cmd.id, "its own name finds it first");
        }
        click(&mut rt, "composer-input");
        type_text(&mut rt, "/");
        type_text(&mut rt, "context");
        press(&mut rt, Key::Enter);
        assert_eq!(asked(&rx), 1);
        assert!(reads(&rt, "Asking armadad"));
        let answer = |report: &ContextReport| ServerEvent::ContextInspected {
            thread_id: thread_id.clone(),
            report: report.clone(),
        };
        assert!(rt.state.apply_server_event(answer(&report)));
        redraw(&mut rt);
        assert!(reads(&rt, "Tool results") && reads(&rt, "~61.8k"));
        assert!(reads(&rt, "92% of input") && reads(&rt, "46 model calls"));

        // A part opens to what it's made of; one skill still tells its name.
        for (part, item) in [("ToolResults", "WebFetch"), ("Skills", "rune-ui")] {
            assert!(!reads(&rt, item));
            click_in(&mut rt, &format!("context-{part}"), "line");
            assert!(reads(&rt, item), "{part}");
        }

        // It keeps up with the thread, but not with others.
        let updated = |thread_id: &str| ServerEvent::ContextUpdated {
            thread_id: thread_id.into(),
            tokens: 95_000,
        };
        rt.state.apply_server_event(updated("thread-2"));
        assert_eq!(asked(&rx), 0);
        rt.state.apply_server_event(updated(&thread_id));
        assert_eq!(asked(&rx), 1);

        // Without a split it says why.
        rt.state
            .apply_server_event(answer(&ContextReport::default()));
        redraw(&mut rt);
        assert!(reads(&rt, "after the thread") && !reads(&rt, "Tool results"));

        press(&mut rt, Key::Escape);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        assert!(!rt.state.apply_server_event(answer(&report)), "closed");
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        click(&mut rt, "context-usage");
        assert!(matches!(rt.state.overlay, ActiveOverlay::Context { .. }));
    }

    #[test]
    fn slash_in_composer_opens_commands_and_switches_model() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        click(&mut rt, "composer-input");
        type_text(&mut rt, "/");
        assert!(matches!(
            rt.state.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::Root,
                ..
            }
        ));

        // Enter chooses "Select model" (index 0) and opens model selection.
        press(&mut rt, Key::Enter);
        assert!(matches!(
            rt.state.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::ModelSelect,
                ..
            }
        ));
        assert!(rt.state.draft.text.is_empty());

        type_text(&mut rt, "gpt-6.3");
        press(&mut rt, Key::Enter);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        let thread = rt.state.current_thread().unwrap();
        assert_eq!(thread.harness, HarnessKind::Codex);
        assert_eq!(thread.model, "gpt-6.3-astra");
        assert!(matches!(
            rx.try_iter().collect::<Vec<_>>().as_slice(),
            [ClientRequest::SetModel { model, .. }] if model == "gpt-6.3-astra"
        ));
    }

    #[test]
    fn an_at_sign_completes_a_thread_and_its_messages_look_different() {
        let mut rt = headless();
        let rx = connect(&mut rt);
        let (first, other) = (
            rt.state.threads[0].id.clone(),
            rt.state.threads[1].id.clone(),
        );
        assert_eq!(rt.state.threads[1].title, "Canvas & ACP Architecture");

        // Titles match without their spaces; the threads are there before armadad answers.
        click(&mut rt, "composer-input");
        type_text(&mut rt, "Ask @canvas&");
        redraw(&mut rt);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.draft.text, "Ask @Canvas & ACP Architecture ");
        assert!(rt.find("mention-list-content").is_none());
        type_text(&mut rt, "why");
        press(&mut rt, Key::Enter);
        let link = format!("[@Canvas & ACP Architecture](thread:{other})");
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.last(), Some(ClientRequest::SendPrompt { text, .. })
                if *text == format!("Ask {link} why")),
            "{sent:?}"
        );

        // A message it sends can't be edited, and Esc doesn't put a waiting one in the draft.
        let from = ThreadRef {
            id: other.clone(),
            title: "Canvas & ACP Architecture".into(),
            workspace: Some(demo::WORKSPACE.into()),
        };
        let thread = &mut rt.state.threads[0];
        thread.messages.push(ChatMessage {
            from: Some(from.clone()),
            ..ChatMessage::new("got".into(), MessageRole::User, "Because".into())
        });
        thread.queued.push(armada_proto::QueuedPrompt {
            id: "waiting".into(),
            text: "One more".into(),
            attachments: Vec::new(),
            from: Some(from),
            steering: false,
        });
        redraw(&mut rt);
        assert!(rt.find("queued-from-waiting").is_some());
        assert!(!rt.state.recall_queued());
        rt.state.interrupt();
        assert_eq!(rt.state.draft.text, "");

        redraw(&mut rt);
        click(&mut rt, "from-got");
        assert_eq!(rt.state.selected_thread, other);
        assert_ne!(first, other);

        // Cross-workspace threads also complete on `@` (by title or workspace name) and switch on click.
        let cross = rt
            .state
            .threads
            .iter()
            .find(|t| t.workspace == demo::SCRATCH)
            .expect("demo has a thread in another workspace")
            .clone();
        rt.update(|s, tx| s.select_thread(&first, tx));
        redraw(&mut rt);
        click(&mut rt, "composer-input");
        type_text(&mut rt, "Check @scratchgpu");
        redraw(&mut rt);
        assert!(rt.find("mention-list-content").is_some());
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.draft.text, format!("Check @{} ", cross.title));
        press(&mut rt, Key::Enter);
        let cross_link = format!("[@{}](thread:{})", cross.title, cross.id);
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.last(), Some(ClientRequest::SendPrompt { text, .. })
                if *text == format!("Check {cross_link}")),
            "{sent:?}"
        );

        let cross_from = ThreadRef {
            id: cross.id.clone(),
            title: cross.title.clone(),
            workspace: Some(cross.workspace.clone()),
        };
        rt.state.threads[0].messages.push(ChatMessage {
            from: Some(cross_from),
            ..ChatMessage::new(
                "from-cross".into(),
                MessageRole::User,
                "Hello from scratch".into(),
            )
        });
        redraw(&mut rt);
        click(&mut rt, "from-from-cross");
        assert_eq!(rt.state.selected_thread, cross.id);
    }

    #[test]
    fn an_at_sign_completes_a_file_from_armadad() {
        let mut rt = headless();
        // No other threads to list.
        rt.state.threads.truncate(1);
        let rx = connect(&mut rt);
        let answer = |rt: &mut Runtime<AppState>, query: &str, files: &[&str]| {
            let shown = rt.state.apply_server_event(ServerEvent::FilesFound {
                workspace: demo::WORKSPACE.into(),
                query: query.into(),
                files: files.iter().map(|f| f.to_string()).collect(),
            });
            redraw(rt);
            shown
        };
        click(&mut rt, "composer-input");
        type_text(&mut rt, "Fix @");
        type_text(&mut rt, "s");
        let asked: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(asked.as_slice(), [
                ClientRequest::SearchFiles { query: all, .. },
                ClientRequest::SearchFiles { query, workspace },
            ] if all.is_empty() && query == "s" && workspace == demo::WORKSPACE),
            "{asked:?}"
        );
        assert!(!answer(&mut rt, "", &["old"]), "an answer that came late");
        assert!(rt.find("mention-list-content").is_none());
        assert!(answer(&mut rt, "s", &["src/", "src/main.rs", "my s.md"]));
        assert!(rt.find("mention-list-content").is_some());

        // Tab opens a folder; ↓ and Enter pick a file and send nothing.
        press(&mut rt, Key::Tab);
        assert_eq!(rt.state.draft.text, "Fix @src/");
        answer(&mut rt, "src/", &["src/", "src/main.rs"]);
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.draft.text, "Fix @src/main.rs ");
        assert!(rt.find("mention-list-content").is_none());
        rx.try_iter().for_each(drop);

        // Esc closes the list, and only that; Enter then sends what's typed.
        type_text(&mut rt, "@m");
        answer(&mut rt, "m", &["my s.md"]);
        press(&mut rt, Key::Escape);
        assert!(rt.find("mention-list-content").is_none());
        assert_eq!(rt.state.mode, Mode::Insert);
        press(&mut rt, Key::Enter);
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.last(), Some(ClientRequest::SendPrompt { text, .. })
                if text == "Fix @src/main.rs @m"),
            "{sent:?}"
        );

        // A path with a space is quoted; clicking a row picks it.
        type_text(&mut rt, "@m");
        answer(&mut rt, "m", &["my s.md", "main.rs"]);
        click(&mut rt, "mention-list-option-my s.md");
        assert_eq!(rt.state.draft.text, "@\"my s.md\" ");
    }

    #[test]
    fn the_model_picker_steps_over_headers() {
        let mut rt = headless();
        let _rx = connect(&mut rt);
        click(&mut rt, "model-shower");
        // The thread is on Opus 5.5 (row 1, right below the Claude header at row 0).
        // Down moves to Sonnet 5.5 (row 2), and Enter switches to it.
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Enter);
        let thread = rt.state.current_thread().unwrap();
        assert_eq!(thread.harness, HarnessKind::Claude);
        assert_eq!(thread.model, "claude-sonnet-5-5");
    }

    #[test]
    fn models_wait_for_armadad_and_the_footer_names_each_answers_model() {
        let mut rt = headless();
        let threads = std::mem::take(&mut rt.state.threads);
        rt.state.models.clear();
        redraw(&mut rt);
        let footer = texts_in(&rt, "composer-footer");
        assert!(footer.iter().any(|t| t == "Loading models…"), "{footer:?}");
        assert!(
            rt.find("context-usage").is_none(),
            "no window to measure against"
        );
        assert!(rt.find("effort-shower").is_none());

        rt.state.threads = threads;
        let models = demo::models();
        let update = || ServerEvent::ModelsUpdated {
            models: models.clone(),
        };
        assert!(rt.state.apply_server_event(update()));
        assert!(!rt.state.apply_server_event(update()));
        let thread = rt.state.current_thread_mut().unwrap();
        thread.model = "claude-sonnet-5-5".into();
        redraw(&mut rt);
        assert!(rt.find("context-usage").is_some());
        // The demo answer came from Opus; switching the thread doesn't relabel it.
        let answer = texts_in(&rt, "msg-msg-2");
        assert!(
            answer.iter().any(|t| t.starts_with("Opus 5.5")),
            "{answer:?}"
        );
    }

    #[test]
    fn empty_search_results_in_all_dialogs_do_not_panic() {
        let mut rt = headless();
        rt.key(cmd_key('p'));
        rt.frame(1.0 / 60.0);
        type_text(&mut rt, "zzz");
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Escape);

        rt.key(cmd_key('k'));
        rt.frame(1.0 / 60.0);
        type_text(&mut rt, "zzz");
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Enter);
        press(&mut rt, Key::Escape);

        click(&mut rt, "model-shower");
        type_text(&mut rt, "zzz");
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Enter);
        press(&mut rt, Key::Escape);

        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
    }

    #[test]
    fn effort_button_and_command_change_thread_effort() {
        let mut rt = headless();
        let _rx = connect(&mut rt);
        assert_eq!(
            rt.state.current_thread().unwrap().effort,
            EffortLevel::Medium
        );

        click(&mut rt, "effort-shower");
        assert!(matches!(
            rt.state.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::EffortSelect,
                ..
            }
        ));
        type_text(&mut rt, "max");
        press(&mut rt, Key::Enter);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        assert_eq!(rt.state.current_thread().unwrap().effort, EffortLevel::Max);

        rt.key(cmd_key('k'));
        rt.frame(1.0 / 60.0);
        type_text(&mut rt, "eff");
        press(&mut rt, Key::Enter);
        assert!(matches!(
            rt.state.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::EffortSelect,
                ..
            }
        ));
        type_text(&mut rt, "low");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.current_thread().unwrap().effort, EffortLevel::Low);

        // Haiku 4.5 only supports None, so switching to it normalizes the effort.
        rt.state
            .set_model(HarnessKind::Claude, "claude-haiku-4-5".into());
        assert_eq!(rt.state.current_thread().unwrap().effort, EffortLevel::None);
    }

    #[test]
    fn a_snapshot_replaces_state_and_a_lost_connection_keeps_it_read_only() {
        let mut state = demo::state();
        let threads = state.threads.clone();
        state.apply_server_event(ServerEvent::StateSnapshot {
            threads: threads[1..].to_vec(),
            workspaces: state.workspaces.clone(),
            models: demo::models(),
            usage: Vec::new(),
            artifacts: Vec::new(),
        });
        assert_eq!(state.connection, ConnectionState::Connected);
        assert_eq!(state.threads.len(), threads.len() - 1);
        assert_eq!(
            state.selected_thread, "thread-2",
            "the selection moves off a gone thread"
        );

        state.connection = ConnectionState::Reconnecting;
        state.draft = TextEdit::new("hold on");
        state.submit_prompt();
        state.close_thread("thread-2", &mut rune::Tx::default());
        assert_eq!(state.draft.text, "hold on");
        assert_eq!(state.threads.len(), threads.len() - 1);
    }

    #[test]
    fn the_composer_shows_the_current_harness_usage_limits() {
        let mut rt = headless();
        // The demo thread runs on Claude: its 5-hour and weekly windows, the weekly one amber.
        let meters = texts_in(&rt, "usage-limits");
        assert_eq!(meters, ["5h", "42%", "Week", "78%"]);

        // A Codex thread shows Codex's limits.
        rt.state.selected_thread = "thread-2".into();
        redraw(&mut rt);
        assert_eq!(texts_in(&rt, "usage-limits"), ["5h", "6%", "Week", "23%"]);

        // An Antigravity thread shows the ones its model shares, not the other models'.
        let on = |model: &str| -> Vec<u8> {
            let usage = rt
                .state
                .usage_for(HarnessKind::Antigravity, ModelProvider::Native)
                .unwrap();
            usage.windows_for(model).map(|w| w.used_percent).collect()
        };
        assert_eq!(on("Gemini Neon"), [3, 13]);
        assert_eq!(on("Claude Opus 5.5"), [91]);
        let antigravity = rt
            .state
            .usage_for(HarnessKind::Antigravity, ModelProvider::Native)
            .unwrap();
        let shown = |model| {
            usage_meters(
                antigravity,
                model,
                UsageRoom::All,
                &kit(false, AccentColor::default()),
            )
        };
        assert_eq!(shown("Gemini Neon").unwrap().children.len(), 2);
        assert!(shown("Another").is_none());

        // Fresh numbers from armadad replace the old ones; a repeat changes nothing.
        let mut usage = rt
            .state
            .usage_for(HarnessKind::Codex, ModelProvider::Native)
            .unwrap()
            .clone();
        usage.windows[0].used_percent = 97;
        let event = || ServerEvent::UsageUpdated {
            usage: usage.clone(),
        };
        assert!(rt.state.apply_server_event(event()));
        assert!(!rt.state.apply_server_event(event()));
        redraw(&mut rt);
        assert_eq!(texts_in(&rt, "usage-limits"), ["5h", "97%", "Week", "23%"]);

        // An OpenRouter thread never shows ChatGPT Codex's limits; it only shows OpenRouter's.
        demo::with_openrouter(&mut rt.state);
        redraw(&mut rt);
        assert_eq!(
            rt.state
                .model_provider(HarnessKind::Codex, "anthropic/claude-opus-5.6"),
            ModelProvider::OpenRouter
        );
        assert_eq!(
            rt.state.model_provider(HarnessKind::Codex, "gpt-6.3-astra"),
            ModelProvider::Native
        );
        assert!(
            rt.find("usage-limits").is_none(),
            "unlimited OpenRouter key hides Codex subscription meters"
        );
        assert!(texts_in(&rt, "transcript").iter().any(|t| t == "OpenRouter"));

        // Once OpenRouter reports a key cap, both the composer and inspector show it as OpenRouter.
        assert!(rt.state.apply_server_event(ServerEvent::UsageUpdated {
            usage: UsageLimits {
                harness: HarnessKind::Codex,
                provider: ModelProvider::OpenRouter,
                plan: None,
                windows: vec![UsageWindow {
                    label: "Week".into(),
                    name: "Weekly key limit".into(),
                    used_percent: 65,
                    resets_at: None,
                    group: None,
                }],
                fetched_at: unix_now(),
            },
        }));
        redraw(&mut rt);
        assert_eq!(texts_in(&rt, "usage-limits"), ["Week", "65%"]);
        assert!(
            texts_in(&rt, "usage-codex-openrouter")
                .iter()
                .any(|t| t == "OpenRouter")
        );
        // Searching "openrouter astra" finds the OpenRouter model distinctly from native Codex.
        let hits = palette::model_list_rows(&rt.state.models, "openrouter astra");
        assert_eq!(hits.len(), 1);
        assert!(matches!(
            hits[0],
            palette::ModelListRow::Entry(m, _)
                if m.id == "openai/gpt-6.3-astra" && m.provider == ModelProvider::OpenRouter
        ));

        // Reset back to native Codex thread for the narrow-footer checks below.
        rt.state = demo::state();
        rt.state.selected_thread = "thread-2".into();
        redraw(&mut rt);

        // A narrower composer keeps only the tightest window, then none.
        assert_eq!(UsageRoom::for_footer(520.0), UsageRoom::Tightest);
        let tightest = usage_meters(
            &usage,
            "",
            UsageRoom::Tightest,
            &kit(false, AccentColor::default()),
        )
        .unwrap();
        assert_eq!(tightest.children.len(), 1);
        assert!(
            usage_meters(
                &usage,
                "",
                UsageRoom::None,
                &kit(false, AccentColor::default())
            )
            .is_none()
        );

        // A window past its reset time has started over.
        usage.windows[0].resets_at = Some(unix_now() - 1);
        assert_eq!(window_used(&usage.windows[0], unix_now()), 0);

        // Without limits for the harness (e.g. an API key), the footer has no meters.
        rt.state.usage.clear();
        redraw(&mut rt);
        assert!(rt.find("usage-limits").is_none());
        assert!(rt.find("context-usage").is_some());
    }

    #[test]
    fn events_update_only_what_they_name() {
        let mut state = demo::state();
        state.connection = ConnectionState::Connected;

        // Closing the selected thread moves the selection; a repeat close changes nothing.
        let closed = || ServerEvent::ThreadClosed {
            thread_id: "thread-3".into(),
        };
        state.selected_thread = "thread-3".into();
        assert!(state.apply_server_event(closed()));
        assert_eq!(state.selected_thread, state.threads[0].id);
        assert!(!state.apply_server_event(closed()));

        // Deltas and queues only redraw when they land in the shown thread.
        let delta = |thread_id: &str, message_id: &str| ServerEvent::Delta {
            thread_id: thread_id.into(),
            message_id: message_id.into(),
            text: "x".into(),
        };
        let shown = state.current_thread().unwrap().clone();
        let hidden = state
            .threads
            .iter()
            .find(|t| t.id != shown.id)
            .unwrap()
            .clone();
        assert!(state.apply_server_event(delta(&shown.id, &shown.messages[0].id)));
        assert!(!state.apply_server_event(delta(&hidden.id, &hidden.messages[0].id)));
        assert!(!state.apply_server_event(delta(&shown.id, "missing")));
        let queue = |thread_id: &str| ServerEvent::QueueUpdated {
            thread_id: thread_id.into(),
            queued: vec![QueuedPrompt {
                from: None,
                id: new_id(),
                text: "later".into(),
                attachments: Vec::new(),
                steering: false,
            }],
        };
        assert!(state.apply_server_event(queue(&shown.id)));
        assert!(!state.apply_server_event(queue(&hidden.id)));
        assert_eq!(
            state
                .threads
                .iter()
                .filter(|t| !t.queued.is_empty())
                .count(),
            2
        );

        // Reasoning and part updates apply the same helpers the daemon does.
        let msg_id = shown.messages[0].id.clone();
        assert!(state.apply_server_event(ServerEvent::ReasoningDelta {
            thread_id: shown.id.clone(),
            message_id: msg_id.clone(),
            text: "hm".into(),
        }));
        let part = |index| ServerEvent::PartUpdated {
            thread_id: shown.id.clone(),
            message_id: msg_id.clone(),
            index,
            part: MessagePart::Error {
                message: "boom".into(),
            },
        };
        let parts = state.current_thread().unwrap().messages[0].parts.len();
        assert!(!state.apply_server_event(part(parts + 1)));
        assert!(state.apply_server_event(part(parts)));
        assert_eq!(
            state.current_thread().unwrap().messages[0].parts.last(),
            Some(&MessagePart::Error {
                message: "boom".into()
            })
        );
    }

    /// The app showing the `diagrams` scene at `size`, settled.
    fn diagrams_scene(size: (f32, f32)) -> Runtime<AppState> {
        let env = Env {
            system_dark: false,
            scale: 2.0,
        };
        let mut rt = build_app().headless_runtime(size, env);
        demo::with_diagrams(&mut rt.state);
        rt.invalidate();
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }
        rt
    }

    fn rects_of(rt: &Runtime<AppState>, key: &str) -> Vec<[f32; 4]> {
        rt.elements()
            .into_iter()
            .filter(|e| !e.exiting && e.key.as_deref() == Some(key))
            .map(|e| e.rect)
            .collect()
    }

    #[test]
    fn wide_diagrams_take_the_pane_and_small_ones_keep_the_column() {
        let rt = diagrams_scene((1600.0 * DEFAULT_ZOOM, 1000.0 * DEFAULT_ZOOM));
        let [small, big] = rects_of(&rt, "diagram-0")[..] else {
            panic!("two diagram cards");
        };
        let [pane] = rects_of(&rt, "transcript")[..] else {
            panic!("one transcript");
        };
        let inner = pane[2] - 2.0 * TRANSCRIPT_PAD_X;
        let column = diagrams::COLUMN_MAX_W - 2.0 * REPLY_PAD_X;
        assert!(
            (small[2] - column).abs() < 0.1,
            "{small:?} fills the column"
        );
        assert!(big[2] > small[2] + 400.0, "{big:?} breaks out of {small:?}");
        assert!(big[2] <= inner, "{big:?} stays in the pane {pane:?}");
        let centre = |r: [f32; 4]| r[0] + r[2] / 2.0;
        assert!(
            (centre(big) - centre(small)).abs() < 1.0,
            "centred on the column"
        );
    }

    #[test]
    fn d_opens_the_diagram_under_the_cursor_and_escape_closes_it_without_interrupting() {
        let mut rt = diagrams_scene((1120.0, 720.0));
        let rx = connect(&mut rt);
        press(&mut rt, Key::Escape);
        assert_eq!(rt.state.mode, Mode::Navigate("dia-msg-4".into()));
        type_text(&mut rt, "d");
        assert!(
            matches!(&rt.state.overlay, ActiveOverlay::Diagram { source } if source.trim() == demo::BIG_DIAGRAM.trim())
        );
        assert!(
            !rects_of(&rt, diagrams::VIEWER_CANVAS).is_empty(),
            "the viewer shows"
        );
        let fitted = rt.state.diagram_zoom.scale();
        click(&mut rt, "zoom-in");
        assert!(
            rt.state.diagram_zoom.scale() > fitted * 1.3,
            "zoomed in from {fitted}"
        );
        click(&mut rt, "zoom-fit");
        assert!(
            (rt.state.diagram_zoom.scale() - fitted).abs() < 1e-3,
            "fitted again"
        );
        press(&mut rt, Key::Escape);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
        assert_eq!(rx.try_iter().count(), 0, "nothing was sent to armadad");

        // A message without a diagram has nothing to open.
        rt.state.mode = Mode::Navigate("dia-msg-3".into());
        type_text(&mut rt, "d");
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));
    }

    #[test]
    fn a_diagram_cards_button_opens_it_in_the_viewer() {
        let mut rt = diagrams_scene((1120.0, 720.0));
        // Brings the small diagram into view.
        press(&mut rt, Key::Escape);
        type_text(&mut rt, "k");
        type_text(&mut rt, "k");
        assert_eq!(rt.state.mode, Mode::Navigate("dia-msg-2".into()));
        for _ in 0..120 {
            rt.frame(1.0 / 60.0);
        }
        click(&mut rt, "open-diagram");
        let ActiveOverlay::Diagram { source } = &rt.state.overlay else {
            panic!("the viewer opened");
        };
        assert!(source.starts_with("graph LR"), "{source}");
    }

    #[test]
    fn sidebar_shows_daemon_socket_and_breadcrumb_shows_git_context_after_title() {
        let mut rt = headless();
        // Connection indicator lives in the sidebar footer with the daemon socket address.
        let elements = rt.elements();
        let conn = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("connection-status"))
            .expect("connection status");
        assert!(
            conn.path.contains("sidebar-footer"),
            "expected connection-status in sidebar-footer, got {}",
            conn.path
        );
        assert_eq!(
            texts_in(&rt, "connection-status"),
            vec![rt.state.daemon_addr.clone()]
        );
        // No workspace path or status bar under the composer.
        assert!(rt.find("status-bar").is_none());

        // Main checkout with branch omits worktree and shows `<branch>` after the breadcrumb,
        // and under the thread title in the sidebar with timestamp on the title line.
        assert_eq!(
            texts_in(&rt, "breadcrumb"),
            vec![
                "armada",
                "/",
                "Armada Prototype",
                "main",
                "3 files",
                "+41",
                "−6"
            ]
        );
        let unstaged = rt.elements().into_iter();
        let unstaged = unstaged
            .filter_map(|e| e.help)
            .find(|h| h.contains("git.rs"));
        let listed = "Not staged:\nREADME.md +3 −3\ncrates/armadad/src/lib.rs +38 −3\n\
                      crates/armadad/src/git.rs (new)";
        assert_eq!(unstaged.as_deref(), Some(listed));
        // Without any, only the branch is left.
        rt.state.workspaces[0].unstaged = None;
        redraw(&mut rt);
        assert_eq!(texts_in(&rt, "workspace-git"), vec!["main"]);
        let row_texts = texts_in(&rt, &thread_row_key("thread-1"));
        assert!(
            row_texts.iter().any(|t| t == "main"),
            "expected branch under thread title in sidebar: {row_texts:?}"
        );

        // Linked worktree with branch shows `<worktree>/<branch>`.
        rt.state.workspaces[0].worktree = Some("feat-auth".into());
        rt.state.workspaces[0].branch = Some("auth-fix".into());
        redraw(&mut rt);
        assert_eq!(texts_in(&rt, "workspace-git"), vec!["feat-auth/auth-fix"]);
        let row_texts = texts_in(&rt, &thread_row_key("thread-1"));
        assert!(
            row_texts.iter().any(|t| t == "feat-auth/auth-fix"),
            "expected worktree/branch in sidebar: {row_texts:?}"
        );

        // Linked worktree without branch omits branch and shows `<worktree>`.
        rt.state.workspaces[0].branch = None;
        redraw(&mut rt);
        assert_eq!(texts_in(&rt, "workspace-git"), vec!["feat-auth"]);

        // Switching to a workspace without worktree or branch omits the git indicator.
        rt.update(|s, tx| s.select_thread("thread-6", tx));
        redraw(&mut rt);
        assert!(rt.find("workspace-git").is_none());
        assert_eq!(
            texts_in(&rt, "breadcrumb"),
            vec!["scratch", "/", "GPU text shaping spike"]
        );
        let scratch_texts = texts_in(&rt, &thread_row_key("thread-6"));
        assert!(
            scratch_texts.iter().all(|t| !t.contains("main")),
            "no branch shown for non-git workspace: {scratch_texts:?}"
        );
    }

    #[test]
    fn mermaid_sources_are_read_from_their_fences() {
        let md = "Text\n\n```mermaid\ngraph TD\n  A --> B\n```\n\n```rust\nfn main() {}\n```\n\n~~~~mermaid\npie\n  \"a\" : 1\n~~~~\n";
        assert_eq!(
            diagrams::sources(md),
            vec![
                "graph TD\n  A --> B".to_owned(),
                "pie\n  \"a\" : 1".to_owned()
            ]
        );
        assert!(
            diagrams::sources("```mermaid\ngraph TD\n  A --> B").is_empty(),
            "open fence"
        );
    }

    #[test]
    fn rtt_is_formatted_and_shown_beside_connection_label_when_connected() {
        assert_eq!(format_rtt(Duration::from_micros(0)), "<1ms");
        assert_eq!(format_rtt(Duration::from_micros(999)), "<1ms");
        assert_eq!(format_rtt(Duration::from_millis(1)), "1ms");
        assert_eq!(format_rtt(Duration::from_micros(14_400)), "14ms");
        assert_eq!(format_rtt(Duration::from_micros(14_600)), "15ms");
        assert_eq!(format_rtt(Duration::from_micros(999_400)), "999ms");
        assert_eq!(format_rtt(Duration::from_micros(999_600)), "1.0s");
        assert_eq!(format_rtt(Duration::from_millis(1_240)), "1.2s");

        let mut rt = headless();
        // Demo mode never shows RTT even if recorded.
        assert!(rt.state.record_rtt(Duration::from_micros(400)));
        assert!(!rt.state.record_rtt(Duration::from_micros(700)));
        redraw(&mut rt);
        assert_eq!(
            texts_in(&rt, "connection-status"),
            vec![rt.state.daemon_addr.clone()]
        );

        // Connected shows the formatted RTT beside the daemon address and in its tooltip.
        rt.state.connection = ConnectionState::Connected;
        assert!(rt.state.record_rtt(Duration::from_millis(12)));
        redraw(&mut rt);
        assert_eq!(
            texts_in(&rt, "connection-status"),
            vec![rt.state.daemon_addr.clone(), "12ms".to_owned()]
        );
        let help = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("connection-status"))
            .and_then(|e| e.help)
            .expect("connection tooltip");
        assert!(help.contains("12ms RTT"), "got tooltip: {help}");

        // Inspector shows the RTT beside the daemon badge too.
        rt.state.inspector.toggle();
        redraw(&mut rt);
        assert!(
            texts_in(&rt, "session-details").iter().any(|t| t == "12ms"),
            "expected RTT in inspector details: {:?}",
            texts_in(&rt, "session-details")
        );

        // Reconnecting hides RTT.
        rt.state.connection = ConnectionState::Reconnecting;
        redraw(&mut rt);
        assert_eq!(
            texts_in(&rt, "connection-status"),
            vec![rt.state.daemon_addr.clone()]
        );
    }

    #[test]
    fn clicking_pictures_expands_them_in_window_instead_of_external_viewer() {
        let mut rt = headless();
        demo::with_images(&mut rt.state);
        rt.state.pictures.wait_all();
        redraw(&mut rt);

        // 1. Clicking a draft image thumbnail opens the in-window preview.
        let draft_id = rt.state.draft_images[0].attachment.id.clone();
        let draft_name = rt.state.draft_images[0].attachment.name.clone();
        click(&mut rt, &format!("draft-image-{draft_id}"));
        assert!(
            matches!(
                &rt.state.overlay,
                ActiveOverlay::Image { key, title }
                    if *key == attachment_key(&draft_id) && title == &draft_name
            ),
            "expected draft image overlay"
        );
        assert!(
            !rects_of(&rt, "image-preview-picture").is_empty(),
            "image preview renders inside the window"
        );
        assert_eq!(rt.state.last_notice, None, "no external open error");

        // Zooming in works inside the viewer, and ⌘+ zooms the image rather than app UI text.
        let app_zoom_before = rt.state.zoom;
        let level_before = rt.state.image_zoom.level();
        rt.key(cmd_key('+'));
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.zoom, app_zoom_before, "app UI zoom stays unchanged");
        assert!(
            rt.state.image_zoom.level() > level_before,
            "image zoomed in from {level_before}%"
        );

        // First Escape while zoomed fits back out; second Escape closes the preview.
        press(&mut rt, Key::Escape);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            matches!(rt.state.overlay, ActiveOverlay::Image { .. }),
            "first Escape fits instead of closing when zoomed"
        );
        assert!(!rt.state.image_zoom.zoomed());
        press(&mut rt, Key::Escape);
        assert!(
            matches!(rt.state.overlay, ActiveOverlay::None),
            "second Escape closes the image viewer"
        );

        // 2. Clicking a prompt attachment image opens the viewer, and close button dismisses it.
        click(&mut rt, "image-img-2");
        assert!(matches!(
            &rt.state.overlay,
            ActiveOverlay::Image { key, title }
                if *key == attachment_key("img-2") && title == "a.png"
        ));
        click(&mut rt, rune_kit::image_zoom::CLOSE_KEY);
        assert!(matches!(rt.state.overlay, ActiveOverlay::None));

        // 3. Opening a reply Markdown image opens the viewer with its file name as title.
        rt.update(|s, tx| s.open_reply_image("out/plot.png", tx));
        rt.frame(0.0);
        assert!(matches!(
            &rt.state.overlay,
            ActiveOverlay::Image { key, title }
                if key.0 == "thread-1"
                    && matches!(&key.1, ImageSource::File { path } if path == "out/plot.png")
                    && title == "plot.png"
        ));
        assert!(!rects_of(&rt, "image-preview-picture").is_empty());
    }

    #[test]
    fn code_and_diff_blocks_have_copy_buttons_that_copy_their_source() {
        let mut rt = headless();
        let board = rune::clipboard::memory();
        rt.use_clipboard(&board);
        demo::with_code(&mut rt.state);
        redraw(&mut rt);

        let copy_code_btns: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| e.key.as_deref() == Some("copy-code"))
            .collect();
        assert_eq!(
            copy_code_btns.len(),
            2,
            "both rust and sh blocks get copy buttons"
        );

        let copy_diff_btns: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| e.key.as_deref() == Some("copy-diff"))
            .collect();
        assert_eq!(copy_diff_btns.len(), 1, "diff block gets a copy button");

        // Clicking the first code block's copy button copies its source and shows Copied state.
        let r = copy_code_btns[0].rect;
        rt.pointer_down(r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.pointer_up(r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.copied_code_state.is_copied());
        assert_eq!(
            board.text().as_deref().map(String::as_str),
            Some(
                "pub fn clamp_offset(offset: f32, max_offset: f32) -> f32 {\n    offset.clamp(0.0, max_offset.max(0.0))\n}"
            )
        );
        let first_after = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("copy-code"))
            .expect("first copy-code button");
        assert_eq!(first_after.label.as_deref(), Some("Copied"));

        // After the confirmation window elapses, it reverts to idle.
        rt.frame(rune_kit::CopyButton::DEFAULT_DURATION + 0.1);
        assert!(!rt.state.copied_code_state.is_copied());
        assert_eq!(rt.state.copied_code, None);

        // Clicking the diff block's copy button copies the raw diff lines.
        let diff_r = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("copy-diff"))
            .expect("copy-diff button")
            .rect;
        rt.pointer_down(diff_r[0] + diff_r[2] * 0.5, diff_r[1] + diff_r[3] * 0.5);
        rt.pointer_up(diff_r[0] + diff_r[2] * 0.5, diff_r[1] + diff_r[3] * 0.5);
        rt.frame(1.0 / 60.0);
        assert_eq!(
            board.text().as_deref().map(String::as_str),
            Some(
                "-let offset = current + delta;\n+let offset = clamp_offset(current + delta, max_offset);"
            )
        );

        // Open streaming code blocks don't show a copy button until their closing fence arrives.
        rt.update(|s, _| {
            let thread = &mut s.threads[0];
            let open_src = "```rust\nlet x = 1;";
            thread.messages = vec![ChatMessage {
                streaming: true,
                parts: vec![MessagePart::Text {
                    text: open_src.into(),
                }],
                ..ChatMessage::new("stream-code".into(), MessageRole::Assistant, open_src.into())
            }];
        });
        rt.frame(1.0 / 60.0);
        assert!(
            !rt.elements()
                .into_iter()
                .any(|e| e.key.as_deref() == Some("copy-code")),
            "no copy button while code fence is still streaming"
        );
    }

    #[test]
    fn markdown_viewer_opens_splits_navigates_and_expands() {
        let mut rt = build_app().headless_runtime((1120.0, 720.0), rune::Env::default());
        let (cmd_tx, cmd_rx) = mpsc::channel();
        rt.update(|s, _| {
            *s = demo::state();
            s.connection = ConnectionState::Connected;
            s.cmd_tx = Some(cmd_tx);
        });
        rt.frame(1.0 / 60.0);

        // Clicking a local Markdown link requests it from armadad and opens the split pane.
        rt.update(|s, tx| s.open_link("plans/ARTIFACTS.md", tx));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            ClientRequest::ReadMarkdownFile {
                base: Some(demo::WORKSPACE.into()),
                path: "plans/ARTIFACTS.md".into(),
            }
        );
        let els = rt.elements();
        assert!(els.iter().any(|e| e.key.as_deref() == Some("doc-split")));
        assert!(els.iter().any(|e| e.key.as_deref() == Some("doc-pane")));
        assert!(els.iter().any(|e| e.key.as_deref() == Some("thread-pane")));

        // A stale reply for another file is ignored; the matching reply loads the document.
        rt.update(|s, _| {
            assert!(!s.apply_server_event(ServerEvent::MarkdownFileLoaded {
                requested: "README.md".into(),
                path: Some(format!("{}/README.md", demo::WORKSPACE)),
                artifact_id: None,
                content: Some("# Wrong".into()),
                error: None,
            }));
            assert!(s.apply_server_event(ServerEvent::MarkdownFileLoaded {
                requested: "plans/ARTIFACTS.md".into(),
                path: Some(format!("{}/plans/ARTIFACTS.md", demo::WORKSPACE)),
                artifact_id: None,
                content: Some("# Artifacts Plan\n\nSee [Git](GIT.md).".into()),
                error: None,
            }));
        });
        rt.frame(1.0 / 60.0);

        // Following a relative Markdown link resolves against the current doc's directory and
        // pushes Back history.
        rt.update(|s, tx| s.open_doc_link("GIT.md", tx));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            ClientRequest::ReadMarkdownFile {
                base: Some(format!("{}/plans", demo::WORKSPACE)),
                path: "GIT.md".into(),
            }
        );
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("doc-back")),
            "back button should show after following a relative markdown link"
        );

        // Back navigates to the previous document.
        rt.update(|s, _| s.doc_back());
        let back_path = format!("{}/plans/ARTIFACTS.md", demo::WORKSPACE);
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            ClientRequest::ReadMarkdownFile {
                base: Some(format!("{}/plans", demo::WORKSPACE)),
                path: back_path.clone(),
            }
        );
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::MarkdownFileLoaded {
                requested: back_path.clone(),
                path: Some(back_path),
                artifact_id: None,
                content: Some("# Artifacts Plan\n\nRestored.".into()),
                error: None,
            });
        });
        rt.frame(1.0 / 60.0);

        let split_doc_w = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("doc-pane"))
            .expect("doc-pane in split mode")
            .rect[2];

        // ⌘⇧E expands full-width (hiding the thread pane); Esc closes the expanded document.
        rt.key(KeyEvent {
            key: Key::Command('e'),
            mods: Mods {
                cmd: true,
                shift: true,
                ..Mods::default()
            },
        });
        for _ in 0..32 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.doc_expanded);
        let expanded_doc_w = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("doc-pane"))
            .expect("doc-pane in expanded mode")
            .rect[2];
        assert!(
            expanded_doc_w > split_doc_w + 200.0,
            "expanded doc pane ({expanded_doc_w}) should be much wider than split ({split_doc_w})"
        );
        assert!(
            !rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("thread-pane")),
            "thread pane should hide in full-width expanded mode"
        );

        // Switching threads while expanded leaves expanded mode so the new thread is visible.
        rt.update(|s, tx| s.select_thread("thread-2", tx));
        for _ in 0..32 {
            rt.frame(1.0 / 60.0);
        }
        assert!(!rt.state.doc_expanded);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("thread-pane")),
            "selecting another thread should exit expanded document mode"
        );

        // Failed reload keeps existing content visible and shows the inline reload-error banner.
        rt.update(|s, _| {
            s.reload_doc();
            let req = match &s.open_doc {
                Some(doc_viewer::OpenDoc::MarkdownFile(d)) => d.requested.clone(),
                _ => panic!("expected open Markdown doc"),
            };
            s.apply_server_event(ServerEvent::MarkdownFileLoaded {
                requested: req,
                path: None,
                artifact_id: None,
                content: None,
                error: Some("file removed".into()),
            });
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("doc-reload-error")),
            "failed reload should surface a warning banner over the stale content"
        );

        // Re-expand, then Esc closes the expanded document.
        rt.key(KeyEvent {
            key: Key::Command('e'),
            mods: Mods {
                cmd: true,
                shift: true,
                ..Mods::default()
            },
        });
        for _ in 0..32 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.doc_expanded);

        rt.key(KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.open_doc.is_none());
        assert!(!rt.state.doc_expanded);
    }

    #[test]
    fn artifact_pane_sidebar_picker_mentions_edit_conflict_and_tasks() {
        let (tx, rx) = mpsc::channel();
        let art_id = new_id();
        let summary = ArtifactSummary {
            id: art_id.clone(),
            thread_id: Some("thread-1".into()),
            workspace: demo::WORKSPACE.into(),
            title: "Phase 2 Plan".into(),
            storage: armada_proto::ArtifactStorage::Repo {
                path: "plans/PHASE2.md".into(),
            },
            revision: 1,
            tasks: armada_proto::TaskCounts {
                active: 0,
                done: 1,
                total: 2,
            },
            open_comments: 1,
            unsent_messages: 0,
            queued_messages: 0,
            shared: false,
            updated_at: 200,
        };
        let snap = ArtifactSnapshot {
            summary: summary.clone(),
            content: "# Phase 2\n\n- [x] Done\n- [ ] Next\n".into(),
            comments: Vec::new(),
            missing_on_disk: false,
            share_url: None,
            share_error: None,
            share_include_comments: false,
        };

        let mut rt = build_app().headless_runtime((1120.0, 720.0), rune::Env::default());
        rt.update(|s, _| {
            *s = demo::state();
            s.cmd_tx = Some(tx);
            s.connection = ConnectionState::Connected;
            s.artifacts.push(summary);
        });
        rt.frame(1.0 / 60.0);

        // 1. Sidebar displays the artifact child row under its owning thread.
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some(format!("sidebar-artifact-{art_id}").as_str())),
            "artifact child row should appear in sidebar"
        );

        // 2. Clicking a markdown link matching a tracked repo artifact auto-opens Artifact mode.
        rt.update(|s, _| {
            s.open_markdown_link(Some(demo::WORKSPACE.into()), "plans/PHASE2.md", false);
        });
        assert_eq!(rt.state.open_artifact_id(), Some(art_id.as_str()));
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::GetArtifact { ref artifact_id }) if artifact_id == &art_id
        ));

        // Load snapshot into the open artifact pane.
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::ArtifactLoaded {
                artifact_id: art_id.clone(),
                artifact: Some(snap.clone()),
                error: None,
            });
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("artifact-tasks-badge")),
            "artifact header should display task progress badge"
        );

        // 3. Toggling a task sends ToggleArtifactTask with exact offset, expected, and next.
        let offset = snap.content.find("[ ]").unwrap();
        rt.update(|s, _| s.toggle_artifact_task(offset, true, false));
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::ToggleArtifactTask {
                ref artifact_id,
                base_revision: 1,
                marker_offset,
                expected: armada_proto::TaskState::Open,
                next: armada_proto::TaskState::Done,
            }) if artifact_id == &art_id && marker_offset == offset
        ));

        // 4. Raw edit mode + dirty-buffer conflict preserves user draft and shows conflict banner.
        rt.update(|s, _| {
            s.start_edit_artifact(None);
            if let Some(doc) = s.open_artifact_doc_mut()
                && let Some(edit) = &mut doc.edit
            {
                edit.body.replace_text("# My local edit\n");
            }
            let mut latest = snap.clone();
            latest.summary.revision = 2;
            latest.content = "# Agent edit\n".into();
            s.apply_server_event(ServerEvent::ArtifactUpdated { artifact: latest });
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("artifact-conflict-banner")),
            "dirty editor must show conflict banner instead of overwriting user draft"
        );
        // Overwrite anyway uses latest revision (2), keeping editor open in saving state
        // until daemon confirms.
        rt.update(|s, _| s.save_edit_artifact(true));
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::UpdateArtifact {
                ref artifact_id,
                base_revision: 2,
                ref content,
                ..
            }) if artifact_id == &art_id && content == "# My local edit\n"
        ));
        assert!(rt.state.editing_artifact(), "editor stays open while saving");
        rt.update(|s, _| {
            let mut confirmed = snap.clone();
            confirmed.summary.revision = 3;
            confirmed.content = "# My local edit\n".into();
            s.apply_server_event(ServerEvent::ArtifactUpdated {
                artifact: confirmed,
            });
        });
        assert!(
            !rt.state.editing_artifact(),
            "confirmed save closes editor cleanly"
        );

        // 5. Closing the artifact unsubscribes from armadad.
        rt.update(|s, _| s.close_doc());
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::CloseArtifact { ref artifact_id }) if artifact_id == &art_id
        ));

        // 6. ⌘P picker finds and opens the artifact by title.
        rt.update(|s, tx| s.open_thread_picker(tx));
        rt.update(|s, _| {
            if let ActiveOverlay::ThreadPicker { query, active } = &mut s.overlay {
                query.replace_text("Phase 2");
                *active = 0;
            }
        });
        rt.update(|s, tx| {
            s.handle_thread_picker_key(
                &KeyEvent {
                    key: Key::Enter,
                    mods: Mods::default(),
                },
                tx,
            );
        });
        assert_eq!(rt.state.open_artifact_id(), Some(art_id.as_str()));
        let _ = rx.try_recv(); // GetArtifact

        // 7. Track button on an untracked workspace Markdown preview sends CreateArtifact(attach: true).
        rt.update(|s, _| {
            s.open_markdown_link(Some(demo::WORKSPACE.into()), "README.md", false);
        });
        let _ = rx.try_recv(); // CloseArtifact
        let _ = rx.try_recv(); // ReadMarkdownFile
        rt.update(|s, _| s.track_open_markdown_as_artifact());
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::CreateArtifact {
                attach: true,
                storage: armada_proto::ArtifactStorage::Repo { ref path },
                ..
            }) if path == "README.md"
        ));
    }

    #[test]
    fn artifact_comments_selection_batch_and_responsive_rail() {
        let (tx, rx) = mpsc::channel();
        let mut rt = build_app().headless_runtime((1120.0, 720.0), rune::Env::default());
        rt.update(|s, _| {
            demo::with_artifact(s);
            s.cmd_tx = Some(tx);
            s.connection = ConnectionState::Connected;
        });
        // Settle initial split layout.
        for _ in 0..8 {
            rt.frame(1.0 / 60.0);
        }

        // In default split width (~450 pt < 720 pt), the header shows the Send 1 batch button
        // and comments toggle, while the wide margin rail stays hidden.
        let els = rt.elements();
        assert!(
            els.iter()
                .any(|e| e.key.as_deref() == Some("artifact-send-comments")),
            "unsent comment count should surface Send 1 batch button in header"
        );
        assert!(
            !els.iter()
                .any(|e| e.key.as_deref() == Some("artifact-comments-rail")),
            "wide rail should not mount in narrow split pane"
        );

        // Expanding to full width (>= 720 pt) automatically shows the Notion-style margin rail.
        rt.update(|s, _| {
            s.toggle_doc_expand();
        });
        for _ in 0..8 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("artifact-comments-rail")),
            "expanded artifact pane (>= 720 pt) should display right-hand comment rail"
        );

        // Snapshotting a settled selection (dragging = false) opens an inline comment composer
        // and submits AddArtifactComment(send_now = false) on Comment, or send_now = true on Send now.
        let sel = rune::TextSelection {
            texts: vec![rune::SelectedText {
                path: "doc/t0".into(),
                key: Some("t0".into()),
                range: 0..15,
                len: 15,
                whole: true,
                text: "Tailscale Serve".into(),
                content: "Tailscale Serve".into(),
            }],
            text: "Tailscale Serve".into(),
            backward: false,
            truncated: false,
        };
        let change = rune::SelectionChange {
            selection: Some(std::rc::Rc::new(sel)),
            lazy: None,
            was: false,
            dragging: false,
        };
        rt.update(|s, tx| {
            s.on_artifact_selection_change(&change);
            s.begin_selection_comment(tx);
            if let Some(doc) = s.open_artifact_doc_mut()
                && let Some(c) = &mut doc.composer
            {
                c.body.replace_text("Add CSP headers note.");
            }
            s.submit_comment_composer(false);
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::AddArtifactComment {
                send_now: false,
                ref body,
                anchor: armada_proto::CommentAnchor::Quote { ref display_quote, .. },
                ..
            }) if body == "Add CSP headers note." && display_quote == "Tailscale Serve"
        ));

        // Clicking Send batch dispatches all unsent comments via SendArtifactComments.
        rt.update(|s, _| s.send_artifact_comments_batch());
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::SendArtifactComments {
                ref message_ids,
                ..
            }) if message_ids.is_empty()
        ));

        // Toggling Share opens the share popover and sends SetArtifactSharing.
        rt.update(|s, _| s.toggle_share_popover());
        rt.frame(1.0 / 60.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("artifact-share-toggle")),
            "share popover should render its toggle switch"
        );
        rt.update(|s, _| s.set_artifact_sharing(true, false));
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::SetArtifactSharing {
                enabled: true,
                include_comments: false,
                ..
            })
        ));
    }

    #[test]
    fn artifact_editor_safety_drafts_offline_reopen_and_narrow_pane() {
        let (tx, rx) = mpsc::channel();
        let art_id = new_id();
        let summary = ArtifactSummary {
            id: art_id.clone(),
            thread_id: None, // Detached artifact (Item 12)
            workspace: demo::WORKSPACE.into(),
            title: "Rollout Plan".into(),
            storage: armada_proto::ArtifactStorage::Repo {
                path: "plans/ROLLOUT.md".into(),
            },
            revision: 1,
            tasks: armada_proto::TaskCounts::default(),
            open_comments: 0,
            unsent_messages: 0,
            queued_messages: 0,
            shared: false,
            updated_at: 300,
        };
        let snap = ArtifactSnapshot {
            summary: summary.clone(),
            content: "# Rollout Plan\n\nInitial body.\n".into(),
            comments: Vec::new(),
            missing_on_disk: false,
            share_url: None,
            share_error: None,
            share_include_comments: false,
        };

        let mut rt = build_app().headless_runtime((1120.0, 720.0), rune::Env::default());
        rt.update(|s, _| {
            *s = demo::state();
            s.cmd_tx = Some(tx);
            s.connection = ConnectionState::Connected;
            s.artifacts.push(summary);
        });
        rt.frame(1.0 / 60.0);

        // Item 12: A path with `..` (`sub/../plans/ROLLOUT.md`) matches the tracked repo artifact.
        rt.update(|s, _| {
            s.open_markdown_link(
                Some(demo::WORKSPACE.into()),
                "sub/../plans/ROLLOUT.md",
                false,
            );
        });
        assert_eq!(rt.state.open_artifact_id(), Some(art_id.as_str()));
        let _ = rx.try_recv(); // GetArtifact
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::ArtifactLoaded {
                artifact_id: art_id.clone(),
                artifact: Some(snap.clone()),
                error: None,
            });
        });
        let first_gen = match &rt.state.open_doc {
            Some(doc_viewer::OpenDoc::Artifact(d)) => d.load_gen,
            _ => panic!("expected open artifact"),
        };

        // Item 2: A comment update at the same revision never wipes an unsaved editor draft.
        rt.update(|s, _| {
            s.mode = Mode::Navigate("msg-1".into());
            s.start_edit_artifact(None);
            assert_eq!(s.mode, Mode::Insert, "Item 5: editing switches to Insert mode");
            if let Some(doc) = s.open_artifact_doc_mut()
                && let Some(edit) = &mut doc.edit
            {
                edit.body.replace_text("# Unsaved user draft\n");
            }
            let mut commented = snap.clone();
            commented.summary.open_comments = 1;
            commented.comments.push(armada_proto::CommentThread {
                id: new_id(),
                anchor: armada_proto::CommentAnchor::Document,
                resolved: false,
                created_at: 301,
                messages: vec![armada_proto::CommentMessage {
                    id: new_id(),
                    author: armada_proto::CommentAuthor::Agent {
                        thread_id: "thread-1".into(),
                    },
                    body: "Agent note".into(),
                    created_at: 301,
                    dispatched_at: Some(301),
                }],
            });
            s.apply_server_event(ServerEvent::ArtifactUpdated {
                artifact: commented,
            });
        });
        let edit = rt
            .state
            .open_artifact_doc()
            .and_then(|d| d.edit.as_ref())
            .expect("edit stays open");
        assert_eq!(edit.body.text, "# Unsaved user draft\n");
        assert!(matches!(edit.phase, doc_viewer::EditPhase::Idle));

        // Item 1: Failed save (ServerEvent::Error) keeps editor open and draft intact.
        rt.update(|s, _| s.save_edit_artifact(false));
        let _ = rx.try_recv(); // UpdateArtifact
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::Error {
                thread_id: None,
                message: "disk full".into(),
            });
        });
        let edit = rt
            .state
            .open_artifact_doc()
            .and_then(|d| d.edit.as_ref())
            .expect("edit stays open after error");
        assert!(matches!(edit.phase, doc_viewer::EditPhase::Idle));
        assert_eq!(edit.body.text, "# Unsaved user draft\n");

        // Item 3: Esc outside the editor does not drop the dirty draft; closing & reopening
        // stashes and restores it; Item 1 (review 3): reopening after an agent bumps revision
        // triggers Conflict instead of silently overwriting; Item 6: global doc_gen advances.
        press(&mut rt, Key::Escape);
        assert!(rt.state.editing_artifact(), "Esc outside editor keeps draft");
        rt.update(|s, _| s.close_doc());
        let _ = rx.try_recv(); // CloseArtifact
        rt.update(|s, _| s.open_artifact(&art_id));
        let _ = rx.try_recv(); // GetArtifact
        rt.update(|s, _| {
            let mut newer = snap.clone();
            newer.summary.revision = 2;
            newer.content = "# Agent saved rev 2 while closed\n".into();
            s.apply_server_event(ServerEvent::ArtifactLoaded {
                artifact_id: art_id.clone(),
                artifact: Some(newer),
                error: None,
            });
        });
        let doc = rt.state.open_artifact_doc().expect("open artifact");
        assert!(doc.load_gen > first_gen, "global doc_gen advances");
        let edit = doc.edit.as_ref().expect("restored edit");
        assert_eq!(edit.body.text, "# Unsaved user draft\n");
        assert!(
            matches!(edit.phase, doc_viewer::EditPhase::Conflict { .. }),
            "restored draft against newer server revision must show conflict"
        );
        rt.update(|s, _| s.cancel_edit_artifact());

        // Item 4 & 12: Send now on a detached artifact sends target_thread_id, keeps draft
        // until daemon echoes it back, and reuses the EXACT SAME comment_id/message_id on retry.
        rt.update(|s, tx| {
            s.begin_document_comment(tx);
            if let Some(doc) = s.open_artifact_doc_mut()
                && let Some(c) = &mut doc.composer
            {
                c.body.replace_text("Please check this.");
            }
            s.submit_comment_composer(true);
        });
        let first_ids = match rx.try_recv() {
            Ok(ClientRequest::AddArtifactComment {
                comment_id,
                message_id,
                send_now: true,
                target_thread_id: Some(tid),
                ..
            }) => {
                assert_eq!(tid, "thread-1");
                (comment_id, message_id)
            }
            other => panic!("unexpected req: {other:?}"),
        };
        assert!(
            rt.state
                .open_artifact_doc()
                .is_some_and(|d| d.composer.is_some()),
            "draft stays until daemon echoes it"
        );
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::Error {
                thread_id: None,
                message: "rejected".into(),
            });
            s.submit_comment_composer(true);
        });
        let retry_ids = match rx.try_recv() {
            Ok(ClientRequest::AddArtifactComment {
                comment_id,
                message_id,
                ..
            }) => (comment_id, message_id),
            other => panic!("unexpected retry req: {other:?}"),
        };
        assert_eq!(
            first_ids, retry_ids,
            "retrying a comment must reuse the exact same comment_id and message_id"
        );

        // Disconnecting on a real (non-demo) artifact does not pretend writes succeed.
        rt.update(|s, _| {
            s.on_disconnect_doc();
            s.cmd_tx = None;
            s.connection = ConnectionState::Reconnecting;
            s.submit_comment_composer(false);
        });
        assert_eq!(
            rt.state.last_notice.as_deref(),
            Some("Not connected to armadad")
        );

        // Picking another thread in a narrow window (< 680 pt main pane) closes the
        // overlaid document pane so the newly selected thread is visible.
        rt.state.main_pane_narrow.set(true);
        rt.update(|s, tx| s.select_thread("thread-2", tx));
        assert!(rt.state.open_doc.is_none());
    }

    #[test]
    fn artifact_shortcuts_shift_task_copy_mine_highlight_click_and_more_menu() {
        let (tx, rx) = mpsc::channel();
        let board = rune::clipboard::memory();
        let art_id = new_id();
        let comment_id = new_id();
        let content = "# Rollout Plan\n\nReview the retry backoff policy.\n\n- [ ] Ship v1\n";
        let start = content.find("retry backoff").unwrap();
        let end = start + "retry backoff".len();
        let summary = ArtifactSummary {
            id: art_id.clone(),
            thread_id: Some("thread-1".into()),
            workspace: demo::WORKSPACE.into(),
            title: "Rollout Plan".into(),
            storage: armada_proto::ArtifactStorage::Global,
            revision: 1,
            tasks: armada_proto::TaskCounts {
                total: 1,
                done: 0,
                active: 0,
            },
            open_comments: 1,
            unsent_messages: 0,
            queued_messages: 0,
            shared: false,
            updated_at: 400,
        };
        let snap = ArtifactSnapshot {
            summary: summary.clone(),
            content: content.into(),
            comments: vec![armada_proto::CommentThread {
                id: comment_id.clone(),
                anchor: armada_proto::CommentAnchor::Quote {
                    display_quote: "retry backoff".into(),
                    segments: vec![armada_proto::SourceSegment {
                        range: start..end,
                        text: "retry backoff".into(),
                    }],
                    source_prefix: "Review the ".into(),
                    source_suffix: " policy.".into(),
                    detached: false,
                },
                resolved: false,
                created_at: 400,
                messages: vec![armada_proto::CommentMessage {
                    id: new_id(),
                    author: armada_proto::CommentAuthor::User,
                    body: "Use exponential jitter.".into(),
                    created_at: 400,
                    dispatched_at: Some(400),
                }],
            }],
            missing_on_disk: false,
            share_url: None,
            share_error: None,
            share_include_comments: false,
        };

        let mut rt = build_app().headless_runtime((1120.0, 720.0), rune::Env::default());
        rt.use_clipboard(&board);
        rt.update(|s, _| {
            *s = demo::state();
            s.cmd_tx = Some(tx);
            s.connection = ConnectionState::Connected;
            s.artifacts.push(summary);
            s.open_artifact(&art_id);
        });
        let _ = rx.try_recv(); // GetArtifact
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::ArtifactLoaded {
                artifact_id: art_id.clone(),
                artifact: Some(snap.clone()),
                error: None,
            });
        });
        for _ in 0..8 {
            rt.frame(1.0 / 60.0);
        }

        // 1. Shift+Click toggles a task into `[~]` (Active).
        let offset = content.find("[ ]").unwrap();
        rt.update(|s, _| s.toggle_artifact_task(offset, true, true));
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::ToggleArtifactTask {
                expected: armada_proto::TaskState::Open,
                next: armada_proto::TaskState::Active,
                ..
            })
        ));

        // 2. Clicking an inline highlight focuses its comment card and opens the comments panel.
        let hl_key = artifact_comments::highlight_key(&comment_id);
        let (hx, hy) = rt.find(&hl_key).expect("comment highlight rect");
        rt.pointer_down(hx, hy);
        rt.pointer_up(hx, hy);
        rt.frame(1.0 / 60.0);
        assert!(matches!(
            &rt.state.open_doc,
            Some(doc_viewer::OpenDoc::Artifact(d))
                if d.active_comment.as_deref() == Some(comment_id.as_str())
                    && d.comments_open == Some(true)
        ));

        // 3. ⌘⇧M opens the comment composer directly; gated off when command menu is open (Item 9).
        rt.key(cmd_key('k'));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: Key::Command('m'),
            mods: Mods {
                cmd: true,
                shift: true,
                ..Mods::default()
            },
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state
                .open_artifact_doc()
                .is_some_and(|d| d.composer.is_none()),
            "⌘⇧M must not trigger behind open command menu"
        );
        press(&mut rt, Key::Escape); // close command menu

        rt.key(KeyEvent {
            key: Key::Command('m'),
            mods: Mods {
                cmd: true,
                shift: true,
                ..Mods::default()
            },
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state
                .open_artifact_doc()
                .is_some_and(|d| d.composer.is_some())
        );
        rt.update(|s, _| s.cancel_comment_composer());

        // 4. ⌘E enters edit mode & focuses body editor (Item 7); exits when clean; protects dirty
        // edits + Copy mine copies draft.
        rt.key(cmd_key('e'));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.editing_artifact());
        rt.key(cmd_key('e'));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.editing_artifact(), "clean ⌘E toggles back to preview");

        rt.key(cmd_key('e'));
        rt.frame(1.0 / 60.0);
        rt.update(|s, _| {
            if let Some(doc) = s.open_artifact_doc_mut()
                && let Some(edit) = &mut doc.edit
            {
                edit.body.replace_text("# My conflicting edits\n");
            }
        });
        rt.key(cmd_key('e'));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.editing_artifact(), "dirty ⌘E refuses to discard draft");
        rt.update(|s, _| {
            let mut latest = snap.clone();
            latest.summary.revision = 2;
            latest.content = "# Server update\n".into();
            s.apply_server_event(ServerEvent::ArtifactUpdated { artifact: latest });
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "artifact-conflict-copy");
        assert_eq!(
            board.text().as_deref().map(String::as_str),
            Some("# My conflicting edits\n")
        );
        rt.update(|s, _| s.cancel_edit_artifact());
        rt.frame(1.0 / 60.0);

        // 5. Artifact `⋯` popover: Reload, Move to repo (with overwrite recovery on conflict,
        // Item 10), Detach to global, and two-step Delete.
        click(&mut rt, "artifact-more");
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("artifact-menu-reload"))
        );
        click(&mut rt, "artifact-menu-reload");
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::GetArtifact { ref artifact_id }) if artifact_id == &art_id
        ));

        click(&mut rt, "artifact-more");
        click(&mut rt, "artifact-menu-move-repo");
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::SetArtifactStorage {
                ref artifact_id,
                storage: armada_proto::ArtifactStorage::Repo { ref path },
                overwrite: false,
            }) if artifact_id == &art_id && path == "plans/rollout-plan.md"
        ));
        // If file already exists, popover stays open and offers Replace existing (overwrite: true).
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::Error {
                thread_id: None,
                message: "plans/rollout-plan.md already exists on disk (set overwrite to replace it)".into(),
            });
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("artifact-menu-move-overwrite")),
            "move conflict should keep menu open and offer Replace existing"
        );
        click(&mut rt, "artifact-menu-move-overwrite");
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::SetArtifactStorage {
                ref artifact_id,
                storage: armada_proto::ArtifactStorage::Repo { ref path },
                overwrite: true,
            }) if artifact_id == &art_id && path == "plans/rollout-plan.md"
        ));

        // Update storage to Repo so the menu shows Detach to global & repo unlink options.
        rt.update(|s, _| {
            let mut repo_snap = snap.clone();
            repo_snap.summary.storage = armada_proto::ArtifactStorage::Repo {
                path: "plans/rollout-plan.md".into(),
            };
            s.apply_server_event(ServerEvent::ArtifactUpdated { artifact: repo_snap });
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "artifact-more");
        click(&mut rt, "artifact-menu-detach");
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::SetArtifactStorage {
                ref artifact_id,
                storage: armada_proto::ArtifactStorage::Global,
                overwrite: false,
            }) if artifact_id == &art_id
        ));

        click(&mut rt, "artifact-more");
        click(&mut rt, "artifact-menu-delete");
        click(&mut rt, "artifact-menu-delete-confirm");
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::DeleteArtifact {
                ref artifact_id,
                delete_file: false,
            }) if artifact_id == &art_id
        ));
    }

    #[test]
    fn artifact_review3_own_save_esc_focus_symlink_delete_and_share_error() {
        let (tx, rx) = mpsc::channel();
        let art_id = new_id();
        let summary = ArtifactSummary {
            id: art_id.clone(),
            thread_id: Some("thread-1".into()),
            workspace: demo::WORKSPACE.into(),
            title: "Rollout Plan".into(),
            storage: armada_proto::ArtifactStorage::Global,
            revision: 1,
            tasks: armada_proto::TaskCounts::default(),
            open_comments: 0,
            unsent_messages: 0,
            queued_messages: 0,
            shared: true,
            updated_at: 500,
        };
        let snap = ArtifactSnapshot {
            summary: summary.clone(),
            content: "# Base\n".into(),
            comments: Vec::new(),
            missing_on_disk: false,
            share_url: None,
            share_error: Some("Tailscale Serve is disabled for this tailnet".into()),
            share_include_comments: false,
        };

        let mut rt = build_app().headless_runtime((1120.0, 720.0), rune::Env::default());
        rt.update(|s, _| {
            *s = demo::state();
            s.cmd_tx = Some(tx);
            s.connection = ConnectionState::Connected;
            s.artifacts.push(summary.clone());
            // Start a streaming turn to verify Esc inside doc fields never interrupts it (Item 5).
            s.threads[0].messages.extend(demo::streaming_turn());
            s.threads[0].status = ThreadStatus::Busy;
        });
        rt.frame(1.0 / 60.0);

        // Item 12 (symlink): MarkdownFileLoaded carrying artifact_id auto-opens the artifact.
        rt.update(|s, _| {
            s.open_markdown_link(Some(demo::WORKSPACE.into()), "SYMLINK.md", false);
        });
        let _ = rx.try_recv(); // ReadMarkdownFile
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::MarkdownFileLoaded {
                requested: "SYMLINK.md".into(),
                path: Some(format!("{}/plans/REAL.md", demo::WORKSPACE)),
                artifact_id: Some(art_id.clone()),
                content: None,
                error: None,
            });
        });
        assert_eq!(rt.state.open_artifact_id(), Some(art_id.as_str()));
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::GetArtifact { ref artifact_id }) if artifact_id == &art_id
        ));
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::ArtifactLoaded {
                artifact_id: art_id.clone(),
                artifact: Some(snap.clone()),
                error: None,
            });
        });
        rt.frame(1.0 / 60.0);

        // Item 24: Share popover shows share_error and Retry button instead of spinning forever.
        rt.update(|s, _| s.toggle_share_popover());
        rt.frame(1.0 / 60.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("artifact-share-error"))
        );
        click(&mut rt, "artifact-share-retry");
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::SetArtifactSharing { enabled: true, .. })
        ));
        // Esc closes the open popover without arming turn stop (Item 5).
        press(&mut rt, Key::Escape);
        assert!(
            rt.state
                .open_artifact_doc()
                .is_some_and(|d| !d.share_popover_open)
        );
        assert!(rt.state.stop_armed.is_none());

        // Item 7 & Item 5: ⌘E focuses body editor directly; typing goes into edit.body (not composer),
        // and pressing Esc twice while focused in editor NEVER interrupts the running turn!
        rt.key(cmd_key('e'));
        rt.frame(1.0 / 60.0);
        type_text(&mut rt, "X");
        assert!(rt.state.draft.text.is_empty(), "composer should stay empty");
        assert!(
            rt.state
                .open_artifact_doc()
                .and_then(|d| d.edit.as_ref())
                .is_some_and(|e| e.body.text.contains('X')),
            "typing after ⌘E must land inside artifact body editor"
        );
        press(&mut rt, Key::Escape);
        press(&mut rt, Key::Escape);
        assert!(
            rx.try_recv().is_err(),
            "Esc inside focused editor must never interrupt the running turn"
        );

        // Item 2: Saving with double-spaced title + typing more while saving + unrelated error
        // still recognizes our own save cleanly without reporting a false conflict!
        rt.update(|s, _| {
            if let Some(doc) = s.open_artifact_doc_mut()
                && let Some(edit) = &mut doc.edit
            {
                edit.title.replace_text("Rollout   Plan  v2");
                edit.body.replace_text("# Saved v2\n");
            }
            s.save_edit_artifact(false);
        });
        let _ = rx.try_recv(); // UpdateArtifact
        rt.update(|s, _| {
            // Unrelated daemon error arrives while save is in flight + user keeps typing.
            s.apply_server_event(ServerEvent::Error {
                thread_id: None,
                message: "unrelated warning".into(),
            });
            if let Some(doc) = s.open_artifact_doc_mut()
                && let Some(edit) = &mut doc.edit
            {
                edit.body.replace_text("# Saved v2\n+ extra typing\n");
            }
            // Our own save arrives normalized from armadad.
            let mut confirmed = snap.clone();
            confirmed.summary.revision = 2;
            confirmed.summary.title = "Rollout Plan v2".into();
            confirmed.content = "# Saved v2\n".into();
            s.apply_server_event(ServerEvent::ArtifactUpdated {
                artifact: confirmed,
            });
        });
        let edit = rt
            .state
            .open_artifact_doc()
            .and_then(|d| d.edit.as_ref())
            .expect("editor stays open with newer typing");
        assert!(
            matches!(edit.phase, doc_viewer::EditPhase::Idle),
            "own save must not trigger false conflict"
        );
        assert_eq!(edit.base.summary.revision, 2);
        assert_eq!(edit.body.text, "# Saved v2\n+ extra typing\n");

        // Item 13: ArtifactDeleted while dirty keeps the editor open with Copy mine banner.
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::ArtifactDeleted {
                artifact_id: art_id.clone(),
            });
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("artifact-deleted-banner")),
            "deleting while editing must preserve dirty draft with banner"
        );
        rt.update(|s, _| s.close_doc());
        let _ = rx.try_recv(); // CloseArtifact

        // Item 12: ArtifactSummaryUpdated updates open snapshot's thread_id -> Send now passes target.
        let art2 = new_id();
        let mut s2 = summary;
        s2.id = art2.clone();
        let mut snap2 = snap;
        snap2.summary = s2.clone();
        rt.update(|s, _| {
            s.artifacts.push(s2.clone());
            s.open_artifact(&art2);
        });
        let _ = rx.try_recv(); // GetArtifact
        rt.update(|s, _| {
            s.apply_server_event(ServerEvent::ArtifactLoaded {
                artifact_id: art2.clone(),
                artifact: Some(snap2),
                error: None,
            });
            let mut detached = s2.clone();
            detached.thread_id = None;
            s.apply_server_event(ServerEvent::ArtifactSummaryUpdated { summary: detached });
        });
        rt.update(|s, tx| {
            s.begin_document_comment(tx);
            if let Some(doc) = s.open_artifact_doc_mut()
                && let Some(c) = &mut doc.composer
            {
                c.body.replace_text("After close");
            }
            s.submit_comment_composer(true);
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientRequest::AddArtifactComment {
                send_now: true,
                target_thread_id: Some(ref tid),
                ..
            }) if tid == "thread-1"
        ));
    }

    #[test]
    fn math_scene_renders_and_invalidates_memos_via_client() {
        let env = Env {
            system_dark: false,
            scale: 2.0,
        };
        let mut rt = build_app().headless_runtime((1120.0, 720.0), env);
        // Replicate canonical scene setup and attach a waker to the math client.
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let woken_flag = Arc::clone(&woken);
        demo::with_math(&mut rt.state);
        rt.state.math.set_waker(Arc::new(move || {
            woken_flag.store(true, std::sync::atomic::Ordering::Release);
        }));
        rt.invalidate();
        rt.frame(0.0);

        let reply_key = "msg-math-reply";
        let doc_key = format!("doc-md-{}/docs/math.md", demo::WORKSPACE);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_change = false;
        while Instant::now() < deadline {
            if rt.state.math.changed() {
                saw_change = true;
                rt.invalidate();
                rt.frame(1.0 / 60.0);
                // Keep draining until no more pending renders remain for both panes.
                if rune_kit::math::version(reply_key) > 0 && rune_kit::math::version(&doc_key) > 0 {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_change || woken.load(std::sync::atomic::Ordering::Acquire),
            "background math worker should wake client and advance memo versions"
        );
    }
}
