#![forbid(unsafe_code)]

use std::cmp::Reverse;

use armada_proto::links::ARTIFACT_SCHEME;
use armada_proto::{
    ArtifactStorage, Branch, ClientRequest, ContextKind, ContextReport, EffortLevel, HarnessKind,
    ModelEntry, ModelProvider, WorkspaceSummary,
};
use rune::{El, Icon, Key, KeyEvent, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::list_nav::{NavAction, NavPolicy, NavStep};
use rune_kit::{Dialog, Keybind, Kit, PopupItem, PopupList, TextInput};

use crate::AppState;
use crate::accent::{AccentColor, PRESETS};
use crate::fuzzy::{fuzzy_match, fuzzy_scan, highlighted_label, query_chars};
use crate::glyph;
use crate::theme::{harness_avatar, provider_icon, provider_label};

static EFFORT_NONE_ICON: Icon = Icon {
    name: "armada-effort-none",
    view: 16.0,
    body: r#"<path d="M3.5 13V10.5M6.5 13V8.2M9.5 13V5.8M12.5 13V3.5" stroke="currentColor" stroke-opacity="0.28" stroke-width="1.6" stroke-linecap="round"/>"#,
};

static EFFORT_LOW_ICON: Icon = Icon {
    name: "armada-effort-low",
    view: 16.0,
    body: r#"<path d="M3.5 13V10.5" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><path d="M6.5 13V8.2M9.5 13V5.8M12.5 13V3.5" stroke="currentColor" stroke-opacity="0.28" stroke-width="1.6" stroke-linecap="round"/>"#,
};

static EFFORT_MEDIUM_ICON: Icon = Icon {
    name: "armada-effort-medium",
    view: 16.0,
    body: r#"<path d="M3.5 13V10.5M6.5 13V8.2" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><path d="M9.5 13V5.8M12.5 13V3.5" stroke="currentColor" stroke-opacity="0.28" stroke-width="1.6" stroke-linecap="round"/>"#,
};

static EFFORT_HIGH_ICON: Icon = Icon {
    name: "armada-effort-high",
    view: 16.0,
    body: r#"<path d="M3.5 13V10.5M6.5 13V8.2M9.5 13V5.8" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><path d="M12.5 13V3.5" stroke="currentColor" stroke-opacity="0.28" stroke-width="1.6" stroke-linecap="round"/>"#,
};

static EFFORT_MAX_ICON: Icon = Icon {
    name: "armada-effort-max",
    view: 16.0,
    body: r#"<path d="M3.5 13V10.5M6.5 13V8.2M9.5 13V5.8M12.5 13V3.5" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>"#,
};

pub fn effort_icon(effort: EffortLevel) -> &'static Icon {
    match effort {
        EffortLevel::None => &EFFORT_NONE_ICON,
        EffortLevel::Low => &EFFORT_LOW_ICON,
        EffortLevel::Medium => &EFFORT_MEDIUM_ICON,
        EffortLevel::High => &EFFORT_HIGH_ICON,
        EffortLevel::Xhigh | EffortLevel::Max | EffortLevel::Ultra | EffortLevel::Persistent => {
            &EFFORT_MAX_ICON
        }
    }
}

pub const COMPOSER_INPUT_KEY: &str = "composer-input/input";
pub const THREAD_PICKER_INPUT_KEY: &str = "thread-picker-input/input";
pub const COMMAND_MENU_INPUT_KEY: &str = "command-menu-input/input";

const HARNESS_ORDER: [HarnessKind; 5] = [
    HarnessKind::Claude,
    HarnessKind::Codex,
    HarnessKind::Antigravity,
    HarnessKind::Pi,
    HarnessKind::LocalEcho,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandMenuMode {
    Root,
    ModelSelect,
    EffortSelect,
    /// Pick the accent; the app shows the active row's while the menu is open.
    Accent,
    /// Open a folder as a workspace, or start a thread in one already open.
    Workspace,
    /// Put the workspace on another branch, or a new one.
    Branch,
    /// Start a thread in a worktree of the repository, or a new one.
    Worktree,
    /// Compact the thread, with what's typed as instructions for the summary.
    Compact,
}

impl CommandMenuMode {
    pub fn title(self) -> &'static str {
        match self {
            CommandMenuMode::Root => "Commands",
            CommandMenuMode::ModelSelect => "Select model",
            CommandMenuMode::EffortSelect => "Change effort",
            CommandMenuMode::Accent => "Change accent color",
            CommandMenuMode::Workspace => "Open workspace",
            CommandMenuMode::Branch => "Switch branch",
            CommandMenuMode::Worktree => "Open worktree",
            CommandMenuMode::Compact => "Compact conversation",
        }
    }
}

/// An empty, focused overlay search query.
pub fn focused_query() -> TextEdit {
    let mut edit = TextEdit::new("");
    edit.focused = true;
    edit
}

pub enum ActiveOverlay {
    None,
    ThreadPicker {
        query: TextEdit,
        active: usize,
    },
    CommandMenu {
        mode: CommandMenuMode,
        query: TextEdit,
        active: usize,
    },
    /// The diagram viewer, showing this Mermaid source.
    Diagram {
        source: String,
    },
    /// The image viewer, showing picture `key` under `title`.
    Image {
        key: crate::images::PictureKey,
        title: String,
    },
    /// The context inspector: armadad's report on a thread, once it's here, and the part
    /// opened.
    Context {
        thread_id: String,
        report: Option<ContextReport>,
        open: Option<ContextKind>,
    },
}

impl ActiveOverlay {
    pub fn command_menu(mode: CommandMenuMode, active: usize) -> Self {
        ActiveOverlay::CommandMenu {
            mode,
            query: focused_query(),
            active,
        }
    }
}

#[derive(Clone, Copy)]
pub struct CommandDef {
    pub id: &'static str,
    pub slash: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub shortcut: &'static [&'static str],
}

pub const COMMANDS: [CommandDef; 11] = [
    CommandDef {
        id: "model",
        slash: "/model",
        title: "Select model",
        description: "Switch active harness and model",
        shortcut: &[],
    },
    CommandDef {
        id: "effort",
        slash: "/effort",
        title: "Change effort",
        description: "Set reasoning effort for the current thread",
        shortcut: &[],
    },
    CommandDef {
        id: "fork",
        slash: "/fork",
        title: "Fork thread",
        description: "Branch conversation into a new thread",
        shortcut: &["⇧", "⌘", "F"],
    },
    CommandDef {
        id: "compact",
        slash: "/compact",
        title: "Compact conversation",
        description: "Summarize what the agent remembers to free up its context",
        shortcut: &[],
    },
    CommandDef {
        id: "context",
        slash: "/context",
        title: "Inspect context",
        description: "See what fills the context and what came from the cache",
        shortcut: &[],
    },
    CommandDef {
        id: "rename",
        slash: "/rename",
        title: "Rename thread",
        description: "Edit the current thread's title in the sidebar",
        shortcut: &[],
    },
    CommandDef {
        id: "workspace",
        slash: "/open",
        title: "Open workspace",
        description: "Start a thread in a folder on armadad's machine",
        shortcut: &["⌘", "O"],
    },
    CommandDef {
        id: "branch",
        slash: "/branch",
        title: "Switch branch",
        description: "Pick a branch for this workspace, or name a new one",
        shortcut: &[],
    },
    CommandDef {
        id: "worktree",
        slash: "/worktree",
        title: "Open worktree",
        description: "Start a thread on a branch in a folder of its own",
        shortcut: &[],
    },
    CommandDef {
        id: "pull",
        slash: "/pull",
        title: "Pull branch",
        description: "Pull the current branch from its remote",
        shortcut: &[],
    },
    CommandDef {
        id: "accent",
        slash: "/accent",
        title: "Change accent color",
        description: "Pick a preset or type a hex code",
        shortcut: &[],
    },
];

pub enum ModelListRow<'a> {
    Header(HarnessKind),
    Entry(&'a ModelEntry, Vec<usize>),
}

/// Keeps the items `score` matches, best first. An empty query matches everything in input order.
fn rank<T>(
    items: impl IntoIterator<Item = T>,
    q: &[char],
    score: impl Fn(&T) -> Option<(i32, Vec<usize>)>,
) -> Vec<(T, Vec<usize>)> {
    let mut ranked: Vec<(i32, T, Vec<usize>)> = items
        .into_iter()
        .filter_map(|item| score(&item).map(|(s, pos)| (s, item, pos)))
        .collect();
    if !q.is_empty() {
        // Stable: equal scores keep input order.
        ranked.sort_by_key(|r| Reverse(r.0));
    }
    ranked
        .into_iter()
        .map(|(_, item, pos)| (item, pos))
        .collect()
}

/// Scores the first `(text, bonus, highlight)` field that matches `q`.
fn first_field(q: &[char], fields: &[(&str, i32, bool)]) -> Option<(i32, Vec<usize>)> {
    fields.iter().find_map(|&(field, bonus, highlight)| {
        let m = fuzzy_match(field, q)?;
        let positions = if highlight {
            m.byte_positions
        } else {
            Vec::new()
        };
        Some((m.score + bonus, positions))
    })
}

/// Scores `q` against `"{first} {second}"` without building that string.
fn split_match(first: &str, second: &str, q: &[char]) -> Option<i32> {
    let (matched, head, _) = fuzzy_scan(first, q);
    let rest = &q[matched..];
    let rest = rest.strip_prefix(&[' ']).unwrap_or(rest);
    fuzzy_match(second, rest).map(|m| head + m.score)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerEntry {
    Thread(usize),
    Artifact(usize),
}

pub fn filtered_picker_entries(s: &AppState, query: &str) -> Vec<(PickerEntry, Vec<usize>)> {
    let q = query_chars(query);
    let entries = (0..s.threads.len())
        .map(PickerEntry::Thread)
        .chain((0..s.artifacts.len()).map(PickerEntry::Artifact));
    rank(entries, &q, |&entry| match entry {
        PickerEntry::Thread(i) => first_field(&q, &[(s.threads[i].title.as_str(), 0, true)]),
        PickerEntry::Artifact(i) => {
            let a = &s.artifacts[i];
            let repo_path = match &a.storage {
                ArtifactStorage::Repo { path } => path.as_str(),
                ArtifactStorage::Global => "",
            };
            first_field(&q, &[(a.title.as_str(), 0, true), (repo_path, -2, false)])
        }
    })
}

pub fn filtered_commands(query: &str) -> Vec<(CommandDef, Vec<usize>)> {
    let typed = query.trim().trim_start_matches('/').to_lowercase();
    let q = query_chars(&typed);
    rank(COMMANDS.iter().copied(), &q, |cmd| {
        let (score, positions) = first_field(
            &q,
            &[
                (cmd.title, 8, true),
                (cmd.slash, 4, false),
                (cmd.description, 0, false),
            ],
        )?;
        // The start of its own name beats a word in another's description.
        let named = cmd.slash[1..].starts_with(&typed);
        Some((if named { score + 1_000 } else { score }, positions))
    })
}

/// A row of the workspace menu.
pub enum WorkspaceChoice<'a> {
    /// Open the folder typed into the query.
    Open(&'a str),
    /// Start a thread in an open workspace.
    Known(&'a WorkspaceSummary, Vec<usize>),
}

impl WorkspaceChoice<'_> {
    fn key(&self) -> String {
        match self {
            WorkspaceChoice::Open(path) => format!("open:{path}"),
            WorkspaceChoice::Known(w, _) => format!("known:{}", w.path),
        }
    }
}

/// The open workspaces matching `query`, and (for a non-empty query) opening it as a path:
/// first when it looks like one, else last.
pub fn workspace_choices<'a>(
    workspaces: &'a [WorkspaceSummary],
    query: &'a str,
) -> Vec<WorkspaceChoice<'a>> {
    let query = query.trim();
    let q = query_chars(query);
    let mut choices: Vec<_> = rank(workspaces, &q, |w| {
        first_field(&q, &[(w.name(), 8, true), (w.path.as_str(), 0, false)])
    })
    .into_iter()
    .map(|(w, positions)| WorkspaceChoice::Known(w, positions))
    .collect();
    if !query.is_empty() {
        let at = if query.contains('/') || query.starts_with('~') {
            0
        } else {
            choices.len()
        };
        choices.insert(at, WorkspaceChoice::Open(query));
    }
    choices
}

/// The branches matching `query`, by their place in `branches`, and `None` for making a branch
/// of that name when there's none. For worktrees, those that have one come first.
pub fn branch_choices(
    branches: &[Branch],
    query: &str,
    worktrees: bool,
) -> Vec<(Option<usize>, Vec<usize>)> {
    let query = query.trim();
    let q = query_chars(query);
    let mut choices = rank(0..branches.len(), &q, |&at| {
        first_field(&q, &[(&branches[at].name, 0, true)])
    });
    if worktrees && q.is_empty() {
        choices.sort_by_key(|&(at, _)| branches[at].checkout.is_none());
    }
    let mut choices: Vec<_> = choices.into_iter().map(|(at, p)| (Some(at), p)).collect();
    if !query.is_empty() && branches.iter().all(|b| b.name != query) {
        choices.push((None, Vec::new()));
    }
    choices
}

pub fn filtered_efforts(efforts: &[EffortLevel], query: &str) -> Vec<(EffortLevel, Vec<usize>)> {
    let q = query_chars(query);
    rank(efforts.iter().copied(), &q, |e| {
        first_field(
            &q,
            &[
                (e.label(), 12, true),
                (e.id(), 8, false),
                (e.description(), 0, false),
            ],
        )
    })
}

/// The accents matching `query`, by name or family. A hex code offers that colour; an empty
/// query lists every preset, after `current` when that's a hex code.
pub fn accent_choices(current: AccentColor, query: &str) -> Vec<(AccentColor, Vec<usize>)> {
    let query = query.trim();
    let custom = match current {
        AccentColor::Custom(_) if query.is_empty() => Some(current),
        _ => AccentColor::from_hex(query),
    };
    let q = query_chars(query);
    let presets = rank(0..PRESETS.len(), &q, |&at| {
        let p = &PRESETS[at];
        first_field(&q, &[(p.name, 8, true), (p.family, 0, false)])
    });
    custom
        .map(|color| (color, Vec::new()))
        .into_iter()
        .chain(
            presets
                .into_iter()
                .map(|(at, positions)| (AccentColor::Preset(at), positions)),
        )
        .collect()
}

pub fn model_list_rows<'a>(models: &'a [ModelEntry], query: &str) -> Vec<ModelListRow<'a>> {
    let q = query_chars(query);
    if q.is_empty() {
        let mut rows = Vec::new();
        for harness in HARNESS_ORDER {
            if !harness.is_enabled() {
                continue;
            }
            let mut group = models.iter().filter(|m| m.harness == harness).peekable();
            if group.peek().is_some() {
                rows.push(ModelListRow::Header(harness));
                for entry in group {
                    rows.push(ModelListRow::Entry(entry, Vec::new()));
                }
            }
        }
        return rows;
    }

    let enabled = models.iter().filter(|m| m.harness.is_enabled());
    rank(enabled, &q, |m| {
        let label = provider_label(m.harness, m.provider);
        first_field(
            &q,
            &[(&m.name, 16, true), (&m.id, 10, false), (label, 6, false)],
        )
        .or_else(|| split_match(label, &m.name, &q).map(|s| (s + 4, Vec::new())))
        .or_else(|| first_field(&q, &[(&m.detail, 0, false)]))
    })
    .into_iter()
    .map(|(m, pos)| ModelListRow::Entry(m, pos))
    .collect()
}

pub fn first_selectable_model(rows: &[ModelListRow<'_>]) -> Option<usize> {
    rows.iter()
        .position(|row| matches!(row, ModelListRow::Entry(..)))
}

pub fn initial_model_index(models: &[ModelEntry], harness: HarnessKind, model_id: &str) -> usize {
    let rows = model_list_rows(models, "");
    rows.iter()
        .position(|row| matches!(row, ModelListRow::Entry(m, _) if m.harness == harness && m.id == model_id))
        .or_else(|| first_selectable_model(&rows))
        .unwrap_or(0)
}

/// Rows Page Up / Page Down jump in the overlay lists.
const NAV_PAGE: usize = 8;

/// Decodes a list step for a search-backed overlay: arrows, Ctrl+N/P, Page Up/Down, Home/End
/// (while the query is empty), and Tab / Shift+Tab.
pub(crate) fn nav_step(ev: &KeyEvent, query_empty: bool) -> Option<NavStep> {
    if ev.key == Key::Tab {
        return Some(if ev.mods.shift {
            NavStep::Up
        } else {
            NavStep::Down
        });
    }
    match NavPolicy::search_list(query_empty).decode(ev, NAV_PAGE)? {
        NavAction::Move { step, .. } => Some(step),
        _ => None,
    }
}

impl AppState {
    pub fn thread_picker(&self) -> ActiveOverlay {
        // An empty query lists threads in order, so the current thread's index is its row.
        let active = self
            .threads
            .iter()
            .position(|t| t.id == self.selected_thread)
            .unwrap_or(0);
        ActiveOverlay::ThreadPicker {
            query: focused_query(),
            active,
        }
    }

    pub fn model_menu(&self) -> ActiveOverlay {
        let active = self
            .current_selection()
            .map_or(0, |(harness, model_id, _)| {
                initial_model_index(&self.models, harness, model_id)
            });
        ActiveOverlay::command_menu(CommandMenuMode::ModelSelect, active)
    }

    pub fn effort_menu(&self) -> ActiveOverlay {
        let active = self.current_selection().map_or(0, |(_, _, effort)| {
            self.current_supported_efforts()
                .iter()
                .position(|&e| e == effort)
                .unwrap_or(0)
        });
        ActiveOverlay::command_menu(CommandMenuMode::EffortSelect, active)
    }

    pub fn accent_menu(&self) -> ActiveOverlay {
        let active = accent_choices(self.accent, "")
            .iter()
            .position(|&(color, _)| color == self.accent)
            .unwrap_or(0);
        ActiveOverlay::command_menu(CommandMenuMode::Accent, active)
    }

    fn branch_choices(
        &self,
        mode: CommandMenuMode,
        query: &str,
    ) -> Vec<(Option<usize>, Vec<usize>)> {
        // Until they're here, a name could be one of them.
        let branches = self.branches.as_deref().filter(|b| !b.is_empty());
        branches.map_or_else(Vec::new, |branches| {
            branch_choices(branches, query, mode == CommandMenuMode::Worktree)
        })
    }

    /// The accent on screen: the active row's while the accent menu is open, else the picked one.
    pub fn shown_accent(&self) -> AccentColor {
        let ActiveOverlay::CommandMenu {
            mode: CommandMenuMode::Accent,
            query,
            active,
        } = &self.overlay
        else {
            return self.accent;
        };
        let choices = accent_choices(self.accent, &query.text);
        choices
            .get((*active).min(choices.len().saturating_sub(1)))
            .map_or(self.accent, |&(color, _)| color)
    }

    /// Whether there's a thread whose model or effort to change; says so when there isn't.
    fn has_thread(&mut self) -> bool {
        let has = self.current_thread().is_some();
        if !has {
            self.last_notice = Some("Start a thread first (⌘N), then pick its model.".into());
        }
        has
    }

    pub fn open_thread_picker(&mut self, tx: &mut Tx) {
        if matches!(self.overlay, ActiveOverlay::ThreadPicker { .. }) {
            self.close_overlay(tx);
            return;
        }
        self.overlay = self.thread_picker();
        tx.focus(THREAD_PICKER_INPUT_KEY, false);
    }

    pub fn open_command_menu(&mut self, tx: &mut Tx) {
        if matches!(
            self.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::Root,
                ..
            }
        ) {
            self.close_overlay(tx);
            return;
        }
        self.overlay = ActiveOverlay::command_menu(CommandMenuMode::Root, 0);
        tx.focus(COMMAND_MENU_INPUT_KEY, false);
    }

    pub fn open_model_menu(&mut self, tx: &mut Tx) {
        if matches!(
            self.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::ModelSelect,
                ..
            }
        ) {
            self.close_overlay(tx);
            return;
        }
        if !self.has_thread() {
            return;
        }
        self.overlay = self.model_menu();
        tx.focus(COMMAND_MENU_INPUT_KEY, false);
    }

    pub fn open_effort_menu(&mut self, tx: &mut Tx) {
        if matches!(
            self.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::EffortSelect,
                ..
            }
        ) {
            self.close_overlay(tx);
            return;
        }
        if !self.has_thread() {
            return;
        }
        self.overlay = self.effort_menu();
        tx.focus(COMMAND_MENU_INPUT_KEY, false);
    }

    pub fn open_accent_menu(&mut self, tx: &mut Tx) {
        self.overlay = self.accent_menu();
        tx.focus(COMMAND_MENU_INPUT_KEY, false);
    }

    /// Picks `color` and keeps it for next time.
    pub fn choose_accent(&mut self, color: AccentColor, tx: &mut Tx) {
        self.accent = color;
        if let Some(save) = &self.save_accent {
            // The saver outlives the window.
            let _ = save.send(color);
        }
        self.close_overlay(tx);
    }

    pub fn open_workspace_menu(&mut self, tx: &mut Tx) {
        if matches!(
            self.overlay,
            ActiveOverlay::CommandMenu {
                mode: CommandMenuMode::Workspace,
                ..
            }
        ) {
            self.close_overlay(tx);
            return;
        }
        self.overlay = ActiveOverlay::command_menu(CommandMenuMode::Workspace, 0);
        tx.focus(COMMAND_MENU_INPUT_KEY, false);
    }

    /// Opens the typed folder, or starts a thread in an open workspace.
    pub fn choose_workspace(&mut self, key: &str, tx: &mut Tx) {
        if let Some(path) = key.strip_prefix("open:") {
            self.open_workspace(path, true);
        } else if let Some(path) = key.strip_prefix("known:") {
            self.active_workspace = Some(path.to_owned());
            self.create_thread_in(path.to_owned());
        }
        self.close_overlay(tx);
    }

    /// Opens the branch menu, or the worktree one, and asks armadad for the branches.
    fn open_branch_menu(&mut self, mode: CommandMenuMode, tx: &mut Tx) {
        self.branches = None;
        if let Some(workspace) = self.new_thread_workspace() {
            self.send(ClientRequest::ListBranches { workspace });
        }
        self.overlay = ActiveOverlay::command_menu(mode, 0);
        tx.focus(COMMAND_MENU_INPUT_KEY, false);
    }

    /// Goes to the branch listed at `at`, or makes the one typed.
    fn choose_branch(&mut self, at: Option<usize>, tx: &mut Tx) {
        let ActiveOverlay::CommandMenu { mode, query, .. } = &self.overlay else {
            return;
        };
        let worktree = *mode == CommandMenuMode::Worktree;
        let known = at.and_then(|at| self.branches.as_ref()?.get(at));
        let (branch, checkout) = match known {
            Some(known) => (known.name.clone(), known.checkout.clone()),
            None => (query.text.trim().to_owned(), None),
        };
        let create = known.is_none();
        self.close_overlay(tx);
        let Some(workspace) = self.new_thread_workspace() else {
            return;
        };
        let current = self.workspaces.iter().find(|w| w.path == workspace);
        let here = current.is_some_and(|w| w.branch.as_ref() == Some(&branch));
        if let Some(checkout) = checkout {
            // Git allows a branch in one checkout at a time: go to the one it's in.
            if worktree || !here {
                self.open_workspace(&checkout, true);
            }
        } else if worktree {
            self.pending_workspace = Some((branch.clone(), true));
            self.send(ClientRequest::AddWorktree {
                workspace,
                branch,
                create,
            });
        } else {
            self.send(ClientRequest::SwitchBranch {
                workspace,
                branch,
                create,
            });
        }
    }

    pub fn close_overlay(&mut self, tx: &mut Tx) {
        self.overlay = ActiveOverlay::None;
        tx.focus(COMPOSER_INPUT_KEY, false);
    }

    pub fn sync_slash_menu(&mut self, tx: &mut Tx) {
        if self.draft.text == "/" && matches!(self.overlay, ActiveOverlay::None) {
            self.draft = TextEdit::new("");
            self.open_command_menu(tx);
        }
    }

    pub fn handle_thread_picker_key(&mut self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        let ActiveOverlay::ThreadPicker { query, active } = &self.overlay else {
            return false;
        };
        let (query_empty, current) = (query.text.is_empty(), *active);
        let matches = filtered_picker_entries(self, &query.text);
        let count = matches.len();

        if let Some(step) = nav_step(ev, query_empty) {
            if let ActiveOverlay::ThreadPicker { active, .. } = &mut self.overlay {
                *active = step.target(Some(current), count, true).unwrap_or(0);
            }
            return true;
        }
        if ev.key == Key::Enter {
            if let Some(&(entry, _)) = matches.get(current.min(count.saturating_sub(1))) {
                match entry {
                    PickerEntry::Thread(thread_idx) => {
                        if let Some(thread) = self.threads.get(thread_idx) {
                            let id = thread.id.clone();
                            self.select_thread(&id, tx);
                        }
                    }
                    PickerEntry::Artifact(art_idx) => {
                        if let Some(artifact) = self.artifacts.get(art_idx) {
                            let id = artifact.id.clone();
                            self.navigate_to_artifact(&id, tx);
                        }
                    }
                }
            }
            self.close_overlay(tx);
            return true;
        }
        if ev.key == Key::Escape {
            self.close_overlay(tx);
            return true;
        }
        false
    }

    pub fn handle_command_menu_key(&mut self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        let (mode, query_text, current) = match &self.overlay {
            ActiveOverlay::CommandMenu {
                mode,
                query,
                active,
            } => (*mode, query.text.clone(), *active),
            _ => return false,
        };

        if let Some(step) = nav_step(ev, query_text.is_empty()) {
            let next_active = match mode {
                CommandMenuMode::Root => {
                    let count = filtered_commands(&query_text).len();
                    step.target(Some(current), count, true)
                }
                CommandMenuMode::ModelSelect => {
                    let rows = model_list_rows(&self.models, &query_text);
                    let selectable: Vec<usize> = rows
                        .iter()
                        .enumerate()
                        .filter_map(|(i, row)| matches!(row, ModelListRow::Entry(..)).then_some(i))
                        .collect();
                    let at = selectable.iter().position(|&i| i == current);
                    step.target(at, selectable.len(), true)
                        .map(|p| selectable[p])
                }
                CommandMenuMode::EffortSelect => {
                    let count =
                        filtered_efforts(self.current_supported_efforts(), &query_text).len();
                    step.target(Some(current), count, true)
                }
                CommandMenuMode::Accent => {
                    let count = accent_choices(self.accent, &query_text).len();
                    step.target(Some(current), count, true)
                }
                CommandMenuMode::Workspace => {
                    let count = workspace_choices(&self.workspaces, &query_text).len();
                    step.target(Some(current), count, true)
                }
                CommandMenuMode::Branch | CommandMenuMode::Worktree => {
                    let count = self.branch_choices(mode, &query_text).len();
                    step.target(Some(current), count, true)
                }
                CommandMenuMode::Compact => Some(0),
            };
            if let ActiveOverlay::CommandMenu { active, .. } = &mut self.overlay {
                *active = next_active.unwrap_or(0);
            }
            return true;
        }
        if ev.key == Key::Escape {
            self.close_overlay(tx);
            return true;
        }
        if ev.key == Key::Backspace && mode != CommandMenuMode::Root && query_text.is_empty() {
            let root_active = COMMANDS
                .iter()
                .position(|cmd| match mode {
                    CommandMenuMode::EffortSelect => cmd.id == "effort",
                    CommandMenuMode::Accent => cmd.id == "accent",
                    CommandMenuMode::Workspace => cmd.id == "workspace",
                    CommandMenuMode::Compact => cmd.id == "compact",
                    CommandMenuMode::Branch => cmd.id == "branch",
                    CommandMenuMode::Worktree => cmd.id == "worktree",
                    _ => cmd.id == "model",
                })
                .unwrap_or(0);
            self.overlay = ActiveOverlay::command_menu(CommandMenuMode::Root, root_active);
            tx.focus(COMMAND_MENU_INPUT_KEY, false);
            return true;
        }
        if ev.key == Key::Enter && !ev.mods.shift {
            match mode {
                CommandMenuMode::Root => {
                    let cmds = filtered_commands(&query_text);
                    if let Some((cmd, _)) = cmds.get(current.min(cmds.len().saturating_sub(1))) {
                        self.execute_command(cmd.id, tx);
                    }
                    return true;
                }
                CommandMenuMode::ModelSelect => {
                    let picked = {
                        let rows = model_list_rows(&self.models, &query_text);
                        rows.get(current)
                            .and_then(|r| match r {
                                ModelListRow::Entry(m, _) => Some((m.harness, m.id.clone())),
                                ModelListRow::Header(_) => None,
                            })
                            .or_else(|| {
                                first_selectable_model(&rows).and_then(|idx| match &rows[idx] {
                                    ModelListRow::Entry(m, _) => Some((m.harness, m.id.clone())),
                                    ModelListRow::Header(_) => None,
                                })
                            })
                    };
                    if let Some((harness, model)) = picked {
                        self.select_model_from_menu(harness, model, tx);
                    }
                    return true;
                }
                CommandMenuMode::EffortSelect => {
                    let filtered = filtered_efforts(self.current_supported_efforts(), &query_text);
                    if let Some(&(effort, _)) =
                        filtered.get(current.min(filtered.len().saturating_sub(1)))
                    {
                        self.select_effort_from_menu(effort, tx);
                    }
                    return true;
                }
                CommandMenuMode::Accent => {
                    let choices = accent_choices(self.accent, &query_text);
                    if let Some(&(color, _)) =
                        choices.get(current.min(choices.len().saturating_sub(1)))
                    {
                        self.choose_accent(color, tx);
                    }
                    return true;
                }
                CommandMenuMode::Workspace => {
                    let choices = workspace_choices(&self.workspaces, &query_text);
                    if let Some(choice) = choices.get(current.min(choices.len().saturating_sub(1)))
                    {
                        let key = choice.key();
                        self.choose_workspace(&key, tx);
                    }
                    return true;
                }
                CommandMenuMode::Branch | CommandMenuMode::Worktree => {
                    let choices = self.branch_choices(mode, &query_text);
                    if let Some(&(at, _)) =
                        choices.get(current.min(choices.len().saturating_sub(1)))
                    {
                        self.choose_branch(at, tx);
                    }
                    return true;
                }
                CommandMenuMode::Compact => {
                    self.compact_from_menu(tx);
                    return true;
                }
            }
        }
        false
    }

    pub fn execute_command(&mut self, id: &str, tx: &mut Tx) {
        match id {
            "model" => self.open_model_menu(tx),
            "effort" => self.open_effort_menu(tx),
            "fork" => {
                self.fork_current_thread();
                self.close_overlay(tx);
            }
            "compact" => self.open_compact_menu(tx),
            "context" => self.open_context(tx),
            "rename" => {
                self.close_overlay(tx);
                let id = self.selected_thread.clone();
                self.start_rename(&id);
            }
            "workspace" => self.open_workspace_menu(tx),
            "accent" => self.open_accent_menu(tx),
            "branch" => self.open_branch_menu(CommandMenuMode::Branch, tx),
            "worktree" => self.open_branch_menu(CommandMenuMode::Worktree, tx),
            "pull" => {
                self.pull_branch();
                self.close_overlay(tx);
            }
            _ => self.close_overlay(tx),
        }
    }

    fn open_compact_menu(&mut self, tx: &mut Tx) {
        self.overlay = ActiveOverlay::command_menu(CommandMenuMode::Compact, 0);
        tx.focus(COMMAND_MENU_INPUT_KEY, false);
    }

    /// Compacts the shown thread, as the menu's typed instructions say.
    fn compact_from_menu(&mut self, tx: &mut Tx) {
        if let ActiveOverlay::CommandMenu { query, .. } = &self.overlay {
            let instructions = query.text.clone();
            self.compact_thread(&instructions);
        }
        self.close_overlay(tx);
    }

    pub fn select_model_from_menu(&mut self, harness: HarnessKind, model: String, tx: &mut Tx) {
        self.set_model(harness, model);
        self.close_overlay(tx);
    }

    pub fn select_effort_from_menu(&mut self, effort: EffortLevel, tx: &mut Tx) {
        self.set_effort(effort);
        self.close_overlay(tx);
    }
}

pub fn build_overlays(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    build_thread_picker(s, k, layer);
    build_command_dialog(s, k, layer);
}

/// Height of a section header row in a search list (the popup list's default).
const SECTION_ROW_H: f32 = 24.0;
/// Space around a search list's rows, as in OpenCode's search list.
const LIST_PAD: f32 = 6.0;
/// The tallest a search list's rows get before they scroll.
const LIST_MAX_H: f32 = 312.0;

/// How tall a search list is with `options` rows and `headers` section headers, up to
/// [`LIST_MAX_H`]. Measured on the unfiltered list, so typing never shrinks the dialog.
fn list_height(options: usize, headers: usize, k: &Kit) -> f32 {
    let row_h = k.metrics.popup_row.map_or(28.0, |m| m.height);
    let rows = options as f32 * row_h + headers as f32 * SECTION_ROW_H;
    rows.clamp(row_h, LIST_MAX_H)
}

/// The search field of a search dialog: a softly filled field with a magnifier, as in
/// OpenCode's search list (no divider, no Esc hint: Esc closes, as everywhere).
fn search_field(input: TextInput, k: &Kit) -> El {
    row().w_full().padding(LIST_PAD).child(
        row()
            .w_full()
            .h(36.0)
            .px(4.0)
            .radius(k.radius.md)
            .fill(k.c.layer_02.alpha(0.6))
            .center_y()
            .child(
                input
                    .leading_icon(k.glyph.search)
                    .plain()
                    .width(None)
                    .build(k)
                    .grow(1.0)
                    .min_w(0.0),
            ),
    )
}

/// A search dialog: the field over the list, 480 points wide, `list_h` tall below the field.
fn search_dialog(
    key: &str,
    title: &str,
    field: El,
    list: El,
    list_h: f32,
    k: &Kit,
    layer: &mut Vec<El>,
) {
    let body = col().w_full().child(field).child(
        col()
            .w_full()
            .min_h(list_h + LIST_PAD + 2.0)
            .px(LIST_PAD)
            .pb(LIST_PAD + 2.0)
            .child(list),
    );
    Dialog::new(key.to_owned(), title.to_owned())
        .header(false)
        .width(480.0)
        .fit()
        .open(true)
        .on_close_tx(|s: &mut AppState, tx: &mut Tx| s.close_overlay(tx))
        .child(body)
        .build(k, layer);
}

/// A check mark for the current choice, in place of a badge.
fn current_mark(k: &Kit) -> El {
    icon(glyph::CURRENT, 16.0)
        .color(k.c.icon_base)
        .a11y_hidden()
}

/// A dot of `color`, as the user's bubble has it in light mode.
fn swatch(color: AccentColor) -> El {
    let shades = color.shades(false);
    el().size(14.0, 14.0)
        .radius(7.0)
        .fill(shades.subtle)
        .border(1.0, shades.border)
        .a11y_hidden()
}

/// A faint note at a row's end (a time, "Default").
fn row_note(note: impl Into<String>, k: &Kit) -> El {
    text(note.into()).font(k.ty.ui).color(k.c.text_faint)
}

fn build_thread_picker(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let (query, active) = match &s.overlay {
        ActiveOverlay::ThreadPicker { query, active } => (query, *active),
        _ => return,
    };

    let matches = filtered_picker_entries(s, &query.text);
    let count = matches.len();
    let clamped_active = (count > 0).then(|| active.min(count - 1));
    let now = armada_proto::unix_now();

    let items = matches.into_iter().map(|(entry, positions)| match entry {
        PickerEntry::Thread(idx) => {
            let thread = &s.threads[idx];
            let is_current = thread.id == s.selected_thread;
            let when = thread
                .last_activity()
                .map(|at| crate::activity_label(at, now).0);
            let trailing = row()
                .gap(8.0)
                .center_y()
                .children(when.map(|w| row_note(w, k)))
                .children(is_current.then(|| current_mark(k)));
            let provider = s.model_provider(thread.harness, &thread.model);
            PopupItem::new(thread.id.clone(), thread.title.clone())
                .label_with(highlighted_label(&thread.title, &positions, k))
                .description(armada_proto::workspace_name(&thread.workspace))
                .leading(harness_avatar(thread.harness, provider, 16.0, k))
                .trailing(trailing)
                .selected(is_current)
        }
        PickerEntry::Artifact(idx) => {
            let artifact = &s.artifacts[idx];
            let is_open = s.open_artifact_id() == Some(artifact.id.as_str());
            let tasks = crate::doc_viewer::format_task_badge(artifact.tasks);
            let desc = match &artifact.storage {
                ArtifactStorage::Repo { path } => {
                    format!("{} · {path}", armada_proto::workspace_name(&artifact.workspace))
                }
                ArtifactStorage::Global => {
                    format!("{} · Artifact", armada_proto::workspace_name(&artifact.workspace))
                }
            };
            let trailing = row()
                .gap(8.0)
                .center_y()
                .children(tasks.map(|t| row_note(t, k)))
                .children(is_open.then(|| current_mark(k)));
            PopupItem::new(
                format!("{ARTIFACT_SCHEME}{}", artifact.id),
                artifact.title.clone(),
            )
            .label_with(highlighted_label(&artifact.title, &positions, k))
            .description(desc)
            .leading(icon(glyph::FILE, 14.0).color(k.c.icon_muted).a11y_hidden())
            .trailing(trailing)
            .selected(is_open)
        }
    });

    let field = search_field(
        TextInput::new(query)
            .label("Search threads and artifacts")
            .placeholder("Search threads and artifacts")
            .on_edit(|s: &mut AppState| match &mut s.overlay {
                ActiveOverlay::ThreadPicker { query, .. } => query,
                _ => &mut s.draft,
            })
            .on_change(|s: &mut AppState, _| {
                if let ActiveOverlay::ThreadPicker { active, .. } = &mut s.overlay {
                    *active = 0;
                }
            })
            .on_key_preview(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
                s.handle_thread_picker_key(ev, tx)
            }),
        k,
    )
    .key("thread-picker-input");

    let list = PopupList::new("thread-picker-list", "")
        .label("Threads and artifacts")
        .max_height(LIST_MAX_H)
        .padding(0.0)
        .empty_message("No matching threads or artifacts")
        .items(items)
        .active(clamped_active)
        .on_active(|s: &mut AppState, i| {
            if let ActiveOverlay::ThreadPicker { active, .. } = &mut s.overlay {
                *active = i;
            }
        })
        .on_choose(|s: &mut AppState, id: &str, tx: &mut Tx| {
            if let Some(artifact_id) = id.strip_prefix(ARTIFACT_SCHEME) {
                s.navigate_to_artifact(artifact_id, tx);
            } else {
                s.select_thread(id, tx);
            }
            s.close_overlay(tx);
        })
        .build_list(k);

    let list_h = list_height(s.threads.len() + s.artifacts.len(), 0, k);
    search_dialog(
        "thread-picker",
        "Switch thread",
        field,
        list,
        list_h,
        k,
        layer,
    );
}

fn build_command_dialog(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let (mode, query_edit, active) = match &s.overlay {
        ActiveOverlay::CommandMenu {
            mode,
            query,
            active,
        } => (*mode, query, *active),
        _ => return,
    };

    let c = &k.c;
    let query_str = query_edit.text.as_str();
    let selection = s.current_selection();
    let current_harness = selection.map(|(harness, ..)| harness);
    let current_model = selection.map_or("", |(_, model, _)| model);
    let current_provider =
        selection.map(|(harness, model, _)| s.model_provider(harness, model));
    let current_effort = selection.map(|(.., effort)| effort);
    let muted = |glyph: &'static Icon| icon(glyph, 14.0).color(c.icon_muted).a11y_hidden();

    // The rows, the active one, the empty-list message, and how tall the unfiltered list is.
    let (items, clamped_active, empty_msg, list_h): (Vec<PopupItem>, Option<usize>, &str, f32) =
        match mode {
            CommandMenuMode::Root => {
                let filtered = filtered_commands(query_str);
                let len = filtered.len();
                let rows = filtered
                    .into_iter()
                    .map(|(cmd, positions)| {
                        let leading = match cmd.id {
                            "model" => current_harness
                                .zip(current_provider)
                                .and_then(|(h, p)| provider_icon(h, p))
                                .map_or_else(|| muted(glyph::MODEL), muted),
                            "effort" => {
                                muted(effort_icon(current_effort.unwrap_or(EffortLevel::Medium)))
                            }
                            "fork" => muted(glyph::FORK),
                            "compact" => muted(glyph::COMPACT),
                            "rename" => muted(glyph::RENAME),
                            "workspace" | "worktree" => muted(glyph::FOLDER),
                            "branch" => muted(glyph::BRANCH),
                            "pull" => muted(glyph::PULL),
                            "accent" => swatch(s.accent),
                            _ => muted(glyph::MODEL),
                        };
                        let mut item = PopupItem::new(cmd.id, cmd.title)
                            .label_with(highlighted_label(cmd.title, &positions, k))
                            .leading(leading);
                        if !cmd.shortcut.is_empty() {
                            item = item.trailing(Keybind::new(cmd.shortcut).build(k));
                        }
                        item
                    })
                    .collect();
                let clamped = (len > 0).then(|| active.min(len - 1));
                (
                    rows,
                    clamped,
                    "No matching commands",
                    list_height(COMMANDS.len(), 0, k),
                )
            }
            CommandMenuMode::ModelSelect => {
                let model_rows = model_list_rows(&s.models, query_str);
                let clamped = if matches!(model_rows.get(active), Some(ModelListRow::Entry(..))) {
                    Some(active)
                } else {
                    first_selectable_model(&model_rows)
                };
                let unfiltered = model_list_rows(&s.models, "");
                let headers = unfiltered
                    .iter()
                    .filter(|r| matches!(r, ModelListRow::Header(..)))
                    .count();
                let list_h = list_height(unfiltered.len() - headers, headers, k);
                let items = model_rows
                    .into_iter()
                    .map(|entry| match entry {
                        ModelListRow::Header(h) => {
                            PopupItem::section_header(format!("section-{}", h.id()), h.label())
                        }
                        ModelListRow::Entry(m, positions) => {
                            let is_current =
                                Some(m.harness) == current_harness && m.id == current_model;
                            let leading = provider_icon(m.harness, m.provider)
                                .map_or_else(|| muted(glyph::MODEL), muted);
                            let mut item = PopupItem::new(m.choice_key(), m.name.clone())
                                .label_with(highlighted_label(&m.name, &positions, k))
                                .leading(leading)
                                .selected(is_current);
                            let openrouter = m.provider == ModelProvider::OpenRouter;
                            if openrouter || is_current {
                                let trailing = row()
                                    .gap(8.0)
                                    .center_y()
                                    .children(openrouter.then(|| row_note("OpenRouter", k)))
                                    .children(is_current.then(|| current_mark(k)));
                                item = item.trailing(trailing);
                            }
                            item
                        }
                    })
                    .collect();
                (items, clamped, "No matching models", list_h)
            }
            CommandMenuMode::EffortSelect => {
                let supported = s.current_supported_efforts();
                let default_effort =
                    current_harness.and_then(|h| s.default_effort(h, current_model));
                let filtered = filtered_efforts(supported, query_str);
                let len = filtered.len();
                let rows = filtered
                    .into_iter()
                    .map(|(effort, positions)| {
                        let is_current = Some(effort) == current_effort;
                        let mut item = PopupItem::new(effort.id(), effort.label())
                            .label_with(highlighted_label(effort.label(), &positions, k))
                            .leading(muted(effort_icon(effort)))
                            .selected(is_current);
                        if is_current {
                            item = item.trailing(current_mark(k));
                        } else if Some(effort) == default_effort {
                            item = item.trailing(row_note("Default", k));
                        }
                        item
                    })
                    .collect();
                let clamped = (len > 0).then(|| active.min(len - 1));
                let list_h = list_height(supported.len(), 0, k);
                (rows, clamped, "No matching effort levels", list_h)
            }
            CommandMenuMode::Accent => {
                let choices = accent_choices(s.accent, query_str);
                let len = choices.len();
                let rows = choices
                    .into_iter()
                    .map(|(color, positions)| {
                        let is_current = color == s.accent;
                        let trailing = row()
                            .gap(8.0)
                            .center_y()
                            .child(row_note(color.family(), k))
                            .children(is_current.then(|| current_mark(k)));
                        PopupItem::new(color.id(), color.name())
                            .label_with(highlighted_label(&color.name(), &positions, k))
                            .leading(swatch(color))
                            .trailing(trailing)
                            .selected(is_current)
                    })
                    .collect();
                let clamped = (len > 0).then(|| active.min(len - 1));
                let list_h = list_height(PRESETS.len(), 0, k);
                (rows, clamped, "No matching colors", list_h)
            }
            CommandMenuMode::Workspace => {
                let choices = workspace_choices(&s.workspaces, query_str);
                let len = choices.len();
                let rows = choices
                    .into_iter()
                    .map(|choice| {
                        let key = choice.key();
                        match choice {
                            WorkspaceChoice::Open(path) => {
                                PopupItem::new(key, format!("Open {path}"))
                                    .leading(muted(glyph::FOLDER))
                            }
                            WorkspaceChoice::Known(w, positions) => {
                                PopupItem::new(key, w.name().to_owned())
                                    .label_with(highlighted_label(w.name(), &positions, k))
                                    .description(w.path.clone())
                                    .leading(muted(glyph::FOLDER))
                            }
                        }
                    })
                    .collect();
                let clamped = (len > 0).then(|| active.min(len - 1));
                let list_h = list_height(s.workspaces.len(), 0, k);
                (rows, clamped, "Type a folder path to open it", list_h)
            }
            CommandMenuMode::Branch | CommandMenuMode::Worktree => {
                let branches = s.branches.as_deref().unwrap_or_default();
                let here = s.new_thread_workspace();
                let here = s.workspaces.iter().find(|w| Some(&w.path) == here.as_ref());
                let here = here.and_then(|w| w.branch.as_ref());
                let choices = s.branch_choices(mode, query_str);
                let len = choices.len();
                let rows = choices
                    .into_iter()
                    .map(|(at, positions)| {
                        let Some(branch) = at.map(|at| &branches[at]) else {
                            let label = format!("Create {}", query_str.trim());
                            return PopupItem::new("new", label).leading(muted(glyph::ADD));
                        };
                        let current = here == Some(&branch.name);
                        let status = branch.upstream.as_ref().map(|u| {
                            let color = if u.gone || u.behind > 0 {
                                k.c.warning.fg
                            } else if u.ahead > 0 {
                                k.c.text_muted
                            } else {
                                k.c.text_faint
                            };
                            text(u.short_status()).font(k.ty.ui).color(color)
                        });
                        let extra = match (&branch.checkout, mode) {
                            _ if current => Some(current_mark(k)),
                            (Some(_), _) => Some(row_note("Has a worktree", k)),
                            (None, CommandMenuMode::Worktree) => Some(row_note("New worktree", k)),
                            (None, _) => None,
                        };
                        let note = row().gap(8.0).center_y().children(status).children(extra);
                        let key = at.map_or_else(String::new, |at| at.to_string());
                        PopupItem::new(key, branch.name.clone())
                            .label_with(highlighted_label(&branch.name, &positions, k))
                            .leading(muted(glyph::BRANCH))
                            .trailing(note)
                            .selected(current)
                    })
                    .collect();
                let clamped = (len > 0).then(|| active.min(len - 1));
                let empty = match &s.branches {
                    None => "Asking armadad…",
                    Some(_) => "No branches: is this a git repository?",
                };
                (
                    rows,
                    clamped,
                    empty,
                    list_height(branches.len().max(3), 0, k),
                )
            }
            CommandMenuMode::Compact => {
                let label = if query_str.trim().is_empty() {
                    "Compact now"
                } else {
                    "Compact with these instructions"
                };
                let item = PopupItem::new("compact", label).leading(muted(glyph::COMPACT));
                (vec![item], Some(0), "", list_height(1, 0, k))
            }
        };

    let placeholder = match mode {
        CommandMenuMode::Root => "Search commands",
        CommandMenuMode::ModelSelect => "Search models",
        CommandMenuMode::EffortSelect => "Reasoning effort",
        CommandMenuMode::Accent => "Search colors or type a hex code",
        CommandMenuMode::Workspace => "Open a folder or search workspaces",
        CommandMenuMode::Branch | CommandMenuMode::Worktree => "Search branches or name a new one",
        // It gets them as a prompt before it writes the summary.
        CommandMenuMode::Compact
            if s.current_thread()
                .is_some_and(|t| t.harness == HarnessKind::Antigravity) =>
        {
            "What should the summary keep? (a hint for Antigravity)"
        }
        CommandMenuMode::Compact => "What should the summary keep? (optional)",
    };

    let field = search_field(
        TextInput::new(query_edit)
            .label(placeholder)
            .placeholder(placeholder)
            .on_edit(|s: &mut AppState| match &mut s.overlay {
                ActiveOverlay::CommandMenu { query, .. } => query,
                _ => &mut s.draft,
            })
            .on_change(|s: &mut AppState, tx: &mut Tx| {
                // "/compact " goes on to its instructions, as if it were chosen.
                if let ActiveOverlay::CommandMenu {
                    mode: CommandMenuMode::Root,
                    query,
                    ..
                } = &s.overlay
                    && query.text.trim_start_matches('/') == "compact "
                {
                    return s.open_compact_menu(tx);
                }
                let next_active = match &s.overlay {
                    ActiveOverlay::CommandMenu {
                        mode: CommandMenuMode::ModelSelect,
                        query,
                        ..
                    } => {
                        let rows = model_list_rows(&s.models, &query.text);
                        first_selectable_model(&rows).unwrap_or(0)
                    }
                    _ => 0,
                };
                if let ActiveOverlay::CommandMenu { active, .. } = &mut s.overlay {
                    *active = next_active;
                }
            })
            .on_key_preview(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
                s.handle_command_menu_key(ev, tx)
            }),
        k,
    )
    .key("command-menu-input");

    let list = PopupList::new("command-menu-list", "")
        .label(mode.title())
        .max_height(LIST_MAX_H)
        .padding(0.0)
        .empty_message(empty_msg)
        .items(items)
        .active(clamped_active)
        .on_active(|s: &mut AppState, i| {
            if let ActiveOverlay::CommandMenu { active, .. } = &mut s.overlay {
                *active = i;
            }
        })
        .on_choose(move |s: &mut AppState, id: &str, tx: &mut Tx| match mode {
            CommandMenuMode::Root => s.execute_command(id, tx),
            CommandMenuMode::ModelSelect => {
                if let Some((harness, model)) = ModelEntry::parse_choice_key(id) {
                    s.select_model_from_menu(harness, model, tx);
                }
            }
            CommandMenuMode::EffortSelect => {
                if let Some(effort) = EffortLevel::from_id(id) {
                    s.select_effort_from_menu(effort, tx);
                }
            }
            CommandMenuMode::Accent => {
                if let Some(color) = AccentColor::from_id(id) {
                    s.choose_accent(color, tx);
                }
            }
            CommandMenuMode::Workspace => s.choose_workspace(id, tx),
            CommandMenuMode::Branch | CommandMenuMode::Worktree => {
                s.choose_branch(id.parse().ok(), tx);
            }
            CommandMenuMode::Compact => s.compact_from_menu(tx),
        })
        .build_list(k);

    // The accent menu previews its colours in the app, so it doesn't dim it.
    let undimmed = (mode == CommandMenuMode::Accent).then(|| {
        let mut k = k.clone();
        k.c.scrim = k.c.scrim.alpha(0.0);
        k
    });
    let k = undimmed.as_ref().unwrap_or(k);
    search_dialog("command-menu", mode.title(), field, list, list_h, k, layer);
}
