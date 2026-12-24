//! Right-hand document pane inside `main_pane`: renders both read-only previews of local
//! Markdown files (`.md`, `.markdown`, `.mdx`) and collaborative Armada artifacts with
//! interactive tasklists, raw Markdown editing, conflict resolution, comments, and sharing.
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use armada_proto::links::local_link_candidates;
use armada_proto::{
    ARTIFACT_TITLE_LIMIT, ArtifactSnapshot, ArtifactStorage, ArtifactSummary, ClientRequest,
    CommentAnchor, CommentAuthor, CommentMessage, CommentThread, TaskCounts, TaskState,
    is_markdown_path, new_id, unix_now,
};
use rune::{Cx, El, ScrollSpec, SelectionChange, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, CalloutVariant, ControlSize, CopyButton,
    Divider, IconButton, IconButtonVariant, Kit, Markdown, Placement, Popover, Spinner, Switch,
    TextArea, TextInput,
};

use crate::artifact_comments::{
    self, CommentComposer, CommentTarget, RAIL_MIN_WIDTH, highlight_key, highlight_signature,
    highlights_for_comments, map_selection_to_anchor,
};
use crate::diagrams::{self, DiagramRoom};
use crate::{AppState, Mode, glyph, transcript};

/// Default horizontal split ratio between thread (left) and document pane (right).
pub(crate) const DEFAULT_SPLIT_RATIO: f32 = 0.48;
/// Horizontal padding inside the document pane's scrollable viewport.
const DOC_PAD_X: f32 = 28.0;
/// Width below which secondary artifact controls (Share, Expand, path) tuck into `⋯` so the
/// title stays readable.
const NARROW_HEADER_WIDTH: f32 = 540.0;
/// Key of the document pane root (measured for responsive header and comment rail vs drawer).
const PANE_KEY: &str = "doc-pane";
/// Key of the document pane's scroll viewport (measured for Mermaid diagram widths and pill bounds).
pub(crate) const VIEWPORT_KEY: &str = "doc-viewer";
/// Key of the rendered Markdown wrapper used to convert highlight rects to local coordinates.
const MD_WRAP_KEY: &str = "artifact-md-wrap";
/// Key of the artifact raw Markdown body editor (`TextArea` focuses directly on its root key).
const BODY_EDITOR_KEY: &str = "artifact-body-editor";
/// Synthetic message id for code-block copy checkmarks inside the document viewer.
const DOC_COPY_ID: &str = "__doc_viewer__";

/// Which input area inside the document pane currently holds keyboard focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DocFocus {
    Edit,
    Comment,
    MoreMenu,
}

/// What the right-hand document pane currently displays.
pub(crate) enum OpenDoc {
    MarkdownFile(MarkdownDoc),
    Artifact(Box<ArtifactDoc>),
}

/// Lifecycle phase of an active raw Markdown editing session.
pub(crate) enum EditPhase {
    Idle,
    Saving {
        sent_title: String,
        sent_body: String,
    },
    Conflict {
        latest: Box<ArtifactSnapshot>,
        message: String,
    },
}

/// Self-contained raw Markdown editing session carrying its own `base` snapshot so restored
/// drafts always compare against the revision they were edited from.
pub(crate) struct EditState {
    pub(crate) base: ArtifactSnapshot,
    pub(crate) title: TextEdit,
    pub(crate) body: TextEdit,
    pub(crate) phase: EditPhase,
    /// Last `(normalized_title, body)` sent to the daemon; retained across unrelated errors or
    /// disconnects so our own save arriving later is still recognized cleanly.
    pub(crate) last_sent: Option<(String, String)>,
}

impl EditState {
    fn new(base: ArtifactSnapshot) -> Self {
        let title = TextEdit::new(&base.summary.title);
        let body = TextEdit::new(&base.content).with_return_inserts_newline(true);
        Self {
            base,
            title,
            body,
            phase: EditPhase::Idle,
            last_sent: None,
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        let norm = normalize_title_ui(&self.title.text);
        (!norm.is_empty() && norm != self.base.summary.title) || self.body.text != self.base.content
    }

    fn is_saving(&self) -> bool {
        matches!(self.phase, EditPhase::Saving { .. })
    }

    fn conflict(&self) -> Option<(&ArtifactSnapshot, &str)> {
        match &self.phase {
            EditPhase::Conflict { latest, message } => Some((latest.as_ref(), message.as_str())),
            _ => None,
        }
    }

    /// Whether `snap` matches what this edit session sent in its latest `UpdateArtifact`.
    fn matches_sent(&self, snap: &ArtifactSnapshot) -> Option<(String, String)> {
        let (sent_title, sent_body) = match &self.phase {
            EditPhase::Saving {
                sent_title,
                sent_body,
            } => (sent_title.as_str(), sent_body.as_str()),
            _ => {
                let (t, b) = self.last_sent.as_ref()?;
                (t.as_str(), b.as_str())
            }
        };
        (snap.content == sent_body && snap.summary.title == sent_title)
            .then(|| (sent_title.to_owned(), sent_body.to_owned()))
    }
}

/// Unsaved editor or comment state stashed per artifact ID when closing or switching away.
pub(crate) struct SavedArtifactDraft {
    pub(crate) edit: Option<EditState>,
    pub(crate) composer: Option<CommentComposer>,
}

/// A read-only preview of a local Markdown file opened inside Armada.
pub(crate) struct MarkdownDoc {
    /// The `path` string last sent in `ReadMarkdownFile`, for matching `MarkdownFileLoaded`.
    pub(crate) requested: String,
    /// Base directory sent with `ReadMarkdownFile` (for Reload).
    pub(crate) base: Option<String>,
    /// Resolved path on `armadad`'s machine (or best-known path before the reply arrives).
    pub(crate) path: PathBuf,
    /// Loaded UTF-8 Markdown content, or `None` while loading / on error.
    pub(crate) content: Option<String>,
    /// Existing local file names found in inline code spans, cached once per load so redraws
    /// never hit the disk on the UI thread.
    pub(crate) known_files: Rc<HashSet<String>>,
    /// Globally unique generation counter for `rune::memo` (never resets across reopens).
    pub(crate) load_gen: u64,
    /// Error text when reading or reloading failed.
    pub(crate) error: Option<String>,
    /// True while a `ReadMarkdownFile` request is in flight.
    pub(crate) loading: bool,
    /// Previously viewed files for the Back button when following relative `.md` links.
    pub(crate) history: Vec<PathBuf>,
}

/// A collaborative Markdown artifact open in the right-hand pane.
pub(crate) struct ArtifactDoc {
    pub(crate) id: String,
    pub(crate) snapshot: Option<ArtifactSnapshot>,
    /// Existing local file names found in inline code spans, cached once per body load.
    pub(crate) known_files: Rc<HashSet<String>>,
    /// Globally unique generation counter bumped only when body/missing state changes.
    pub(crate) load_gen: u64,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    /// Active raw Markdown editing session (`None` = preview mode).
    pub(crate) edit: Option<EditState>,
    /// True if the artifact was deleted while the user still had unsaved edits open.
    pub(crate) deleted_while_editing: bool,
    /// Settled selection mapped to source ranges (captured on `!dragging`).
    pub(crate) pending_selection: Option<CommentAnchor>,
    /// Unified composer for either a new comment or an inline reply.
    pub(crate) composer: Option<CommentComposer>,
    /// Highlighted comment thread ID (clicking a card scrolls to its anchor).
    pub(crate) active_comment: Option<String>,
    /// Explicit user override for comments visibility (`None` = auto).
    pub(crate) comments_open: Option<bool>,
    /// Whether resolved comments are shown in the comments panel.
    pub(crate) show_resolved: bool,
    /// Which document-pane input currently has focus (for Esc routing).
    pub(crate) doc_focus: Option<DocFocus>,
    /// Whether the Tailscale Serve share popover is open.
    pub(crate) share_popover_open: bool,
    /// Whether the artifact management (`⋯`) popover is open.
    pub(crate) more_popover_open: bool,
    /// Destination path input for moving a global artifact into the repo.
    pub(crate) move_repo_path: TextEdit,
    /// True while a `SetArtifactStorage` move-to-repo request is in flight.
    pub(crate) move_pending: bool,
    /// Error from the last move-to-repo attempt (keeps popover open with Replace option).
    pub(crate) move_repo_error: Option<String>,
    /// Two-step confirmation state for deleting / unlinking the artifact.
    pub(crate) delete_confirm: bool,
    /// When deleting a repo-backed artifact, whether to also delete the file from disk.
    pub(crate) delete_repo_file: bool,
}

impl ArtifactDoc {
    pub(crate) fn new(
        id: String,
        snapshot: Option<ArtifactSnapshot>,
        loading: bool,
        load_gen: u64,
    ) -> Self {
        let known_files = snapshot
            .as_ref()
            .map(scan_artifact_files)
            .unwrap_or_default();
        let suggested = snapshot
            .as_ref()
            .map(|s| suggest_repo_path(&s.summary.title))
            .unwrap_or_default();
        Self {
            id,
            snapshot,
            known_files: Rc::new(known_files),
            load_gen,
            loading,
            error: None,
            edit: None,
            deleted_while_editing: false,
            pending_selection: None,
            composer: None,
            active_comment: None,
            comments_open: None,
            show_resolved: false,
            doc_focus: None,
            share_popover_open: false,
            more_popover_open: false,
            move_repo_path: TextEdit::new(suggested),
            move_pending: false,
            move_repo_error: None,
            delete_confirm: false,
            delete_repo_file: false,
        }
    }

    fn take_saved_draft(&mut self) -> Option<SavedArtifactDraft> {
        let edit = self.edit.take().filter(|e| e.is_dirty() || e.conflict().is_some());
        let mut composer = self
            .composer
            .take()
            .filter(|c| !c.body.text.trim().is_empty());
        if let Some(c) = &mut composer {
            // Keep stable `message_id` / `comment_id` across close/reopen so retries never duplicate!
            c.sending = false;
        }
        (edit.is_some() || composer.is_some()).then_some(SavedArtifactDraft { edit, composer })
    }

    fn restore_saved_draft(&mut self, saved: SavedArtifactDraft) {
        if let Some(mut edit) = saved.edit {
            if edit.is_saving() {
                edit.phase = EditPhase::Idle;
            }
            self.edit = Some(edit);
        }
        if let Some(c) = saved.composer {
            self.composer = Some(c);
            self.comments_open = Some(true);
        }
    }
}

impl MarkdownDoc {
    pub(crate) fn filename(&self) -> String {
        self.path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .map_or_else(|| self.path.display().to_string(), str::to_owned)
    }

    /// Path shown softly beside the filename: relative to `workspace` when inside it, else the
    /// parent directory (or empty when the path is just a filename).
    pub(crate) fn subtitle(&self, workspace: Option<&str>) -> Option<String> {
        if let Some(rel) = self.workspace_rel(workspace)
            && rel != self.filename()
        {
            return Some(rel);
        }
        let parent = self.path.parent()?.display().to_string();
        (!parent.is_empty()).then_some(parent)
    }

    /// Relative path inside `workspace`, when the file lives under it.
    pub(crate) fn workspace_rel(&self, workspace: Option<&str>) -> Option<String> {
        let ws = workspace?;
        let rel = self.path.strip_prefix(ws).ok()?;
        let s = rel.display().to_string();
        (!s.is_empty()).then_some(s)
    }
}

/// Normalizes an artifact title the same way `armadad` does (collapsing whitespace, capping length).
fn normalize_title_ui(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(ARTIFACT_TITLE_LIMIT)
        .collect()
}

/// Scans backtick inline code spans once on document load and records which ones name existing
/// local files, eliminating per-redraw filesystem `stat()` calls on 500 KB documents.
fn scan_known_code_files(
    content: &str,
    doc_dir: Option<&Path>,
    ws_dir: Option<&Path>,
) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut known = HashSet::new();
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start_ticks = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_len = i - start_ticks;
            // Skip fenced code blocks (3+ backticks).
            if tick_len >= 3 {
                continue;
            }
            let body_start = i;
            let mut found = None;
            while i < bytes.len() {
                if bytes[i] == b'\n' {
                    break;
                }
                if bytes[i] == b'`' {
                    let close_start = i;
                    while i < bytes.len() && bytes[i] == b'`' {
                        i += 1;
                    }
                    if i - close_start == tick_len {
                        found = Some(&content[body_start..close_start]);
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if let Some(code) = found {
                let trimmed = code.trim();
                if !trimmed.is_empty()
                    && trimmed.len() <= 240
                    && seen.insert(trimmed.to_owned())
                    && (transcript::names_file(doc_dir, trimmed)
                        || transcript::names_file(ws_dir, trimmed))
                {
                    known.insert(trimmed.to_owned());
                }
            }
        } else {
            i += 1;
        }
    }
    known
}

fn scan_artifact_files(snap: &ArtifactSnapshot) -> HashSet<String> {
    let ws = Path::new(&snap.summary.workspace);
    let doc_dir = match &snap.summary.storage {
        ArtifactStorage::Repo { path } => ws.join(path).parent().map(Path::to_path_buf),
        ArtifactStorage::Global => None,
    };
    scan_known_code_files(&snap.content, doc_dir.as_deref(), Some(ws))
}

/// Lexically normalizes `.` and `..` path components without touching disk, so links like
/// `../plans/ARTIFACTS.md` match tracked repo artifacts cleanly.
fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Whether `link` names a local Markdown file (`.md`, `.markdown`, `.mdx`).
pub(crate) fn is_markdown_link(link: &str) -> bool {
    local_link_candidates(link).is_some_and(|candidates| {
        candidates
            .iter()
            .any(|candidate| is_markdown_path(Path::new(candidate)))
    })
}

/// Best-effort lexically normalized display path before `armadad` replies.
fn provisional_path(base: Option<&str>, link: &str) -> PathBuf {
    let best = local_link_candidates(link).and_then(|candidates| {
        candidates
            .iter()
            .find(|c| is_markdown_path(Path::new(c)))
            .cloned()
            .or_else(|| candidates.into_iter().next())
    });
    let candidate = best.unwrap_or_else(|| link.trim().to_owned());
    let p = Path::new(&candidate);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(base) = base {
        Path::new(base).join(p)
    } else {
        p.to_path_buf()
    };
    clean_path(&joined)
}

/// Formats `tasks` as `"3/7"` when there is at least one task.
pub(crate) fn format_task_badge(tasks: TaskCounts) -> Option<String> {
    (tasks.total > 0).then(|| format!("{}/{}", tasks.done, tasks.total))
}

/// Finds a tracked repo artifact whose normalized workspace + relative path matches `target`.
fn tracked_artifact_for_path<'a>(
    artifacts: &'a [ArtifactSummary],
    target: &Path,
) -> Option<&'a ArtifactSummary> {
    let norm = clean_path(target);
    artifacts.iter().find(|summary| match &summary.storage {
        ArtifactStorage::Repo { path } => {
            clean_path(&Path::new(&summary.workspace).join(path)) == norm
        }
        ArtifactStorage::Global => false,
    })
}

impl AppState {
    pub(crate) fn open_artifact_doc(&self) -> Option<&ArtifactDoc> {
        match &self.open_doc {
            Some(OpenDoc::Artifact(doc)) => Some(doc),
            _ => None,
        }
    }

    pub(crate) fn open_artifact_doc_mut(&mut self) -> Option<&mut ArtifactDoc> {
        match &mut self.open_doc {
            Some(OpenDoc::Artifact(doc)) => Some(doc),
            _ => None,
        }
    }

    /// Returns a globally monotonic generation number so reopened documents never reuse stale memos.
    pub(crate) fn next_doc_gen(&mut self) -> u64 {
        self.doc_gen = self.doc_gen.wrapping_add(1).max(1);
        self.doc_gen
    }

    /// The currently open artifact's ID, if the document pane is showing an artifact.
    pub(crate) fn open_artifact_id(&self) -> Option<&str> {
        self.open_artifact_doc().map(|doc| doc.id.as_str())
    }

    /// Whether the document pane is currently in raw Markdown edit mode.
    pub(crate) fn editing_artifact(&self) -> bool {
        self.open_artifact_doc().is_some_and(|doc| doc.edit.is_some())
    }

    pub(crate) fn set_doc_focus(&mut self, focus: Option<DocFocus>) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.doc_focus = focus;
        }
    }

    pub(crate) fn clear_doc_focus(&mut self, focus: DocFocus) {
        if let Some(doc) = self.open_artifact_doc_mut()
            && doc.doc_focus == Some(focus)
        {
            doc.doc_focus = None;
        }
    }

    /// Handles `Esc` for open artifact popovers or focused document fields BEFORE thread-level
    /// `Esc` runs, so pressing Esc in the editor, a comment, or a popover never stops a running
    /// agent or closes an expanded document.
    pub(crate) fn escape_doc(&mut self, tx: &mut Tx) -> bool {
        let Some(doc) = self.open_artifact_doc_mut() else {
            return false;
        };
        if doc.share_popover_open {
            doc.share_popover_open = false;
            return true;
        }
        if doc.more_popover_open {
            doc.more_popover_open = false;
            doc.move_pending = false;
            doc.move_repo_error = None;
            doc.delete_confirm = false;
            doc.delete_repo_file = false;
            return true;
        }
        match doc.doc_focus {
            Some(DocFocus::Comment) => {
                doc.composer = None;
                doc.doc_focus = None;
                tx.blur();
                true
            }
            Some(DocFocus::Edit) => {
                let dirty = doc.edit.as_ref().is_some_and(EditState::is_dirty);
                if !dirty {
                    self.cancel_edit_artifact();
                } else {
                    if let Some(d) = self.open_artifact_doc_mut() {
                        d.doc_focus = None;
                    }
                    self.last_notice =
                        Some("Unsaved edits kept — click Cancel to discard or ⌘S to save".into());
                }
                tx.blur();
                true
            }
            Some(DocFocus::MoreMenu) => {
                doc.doc_focus = None;
                tx.blur();
                true
            }
            None => false,
        }
    }

    /// Stashes any unsaved editor or comment drafts from the open artifact and unsubscribes from
    /// `armadad` when leaving `prev`.
    fn leave_open_artifact(&mut self, next_id: Option<&str>) {
        let prev_id = self.open_artifact_id().map(str::to_owned);
        if let Some(prev_id) = prev_id
            && next_id != Some(prev_id.as_str())
        {
            let saved = self
                .open_artifact_doc_mut()
                .and_then(ArtifactDoc::take_saved_draft);
            if let Some(saved) = saved {
                self.artifact_drafts.insert(prev_id.clone(), saved);
            } else {
                self.artifact_drafts.remove(&prev_id);
            }
            if let Some(tx) = &self.cmd_tx {
                let _ = tx.send(ClientRequest::CloseArtifact {
                    artifact_id: prev_id,
                });
            }
        }
    }

    /// Opens artifact `id` in the right-hand document pane, subscribing to live updates and
    /// restoring any stashed unsaved editor or comment draft. If `id` is already open, keeps
    /// the existing document (preserving any restored drafts) and only re-requests if needed.
    pub(crate) fn open_artifact(&mut self, id: &str) {
        if self.open_artifact_id() == Some(id) {
            let need_fetch = self
                .open_artifact_doc()
                .is_some_and(|d| !d.loading && d.snapshot.is_none());
            if need_fetch && let Some(tx) = &self.cmd_tx {
                let _ = tx.send(ClientRequest::GetArtifact {
                    artifact_id: id.to_owned(),
                });
                if let Some(doc) = self.open_artifact_doc_mut() {
                    doc.loading = true;
                    doc.error = None;
                }
            }
            return;
        }
        self.leave_open_artifact(Some(id));
        let rev = self.next_doc_gen();
        let mut doc = if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::GetArtifact {
                artifact_id: id.to_owned(),
            });
            ArtifactDoc::new(id.to_owned(), None, true, rev)
        } else if let Some(demo) = self.demo_artifacts.get(id).cloned() {
            ArtifactDoc::new(id.to_owned(), Some(demo), false, rev)
        } else {
            let mut d = ArtifactDoc::new(id.to_owned(), None, false, rev);
            d.error = Some("Not connected to armadad".into());
            d
        };
        if let Some(saved) = self.artifact_drafts.remove(id) {
            doc.restore_saved_draft(saved);
        }
        self.open_doc = Some(OpenDoc::Artifact(Box::new(doc)));
    }

    /// Selects `id`'s owning thread (if open and different) and opens the artifact pane.
    pub(crate) fn navigate_to_artifact(&mut self, id: &str) {
        let owner = self
            .artifacts
            .iter()
            .find(|a| a.id == id)
            .and_then(|a| a.thread_id.clone());
        if let Some(tid) = owner
            && tid != self.selected_thread
            && self.threads.iter().any(|t| t.id == tid)
        {
            self.select_thread(&tid);
        }
        self.open_artifact(id);
    }

    /// Shared helper that creates/replaces the open [`MarkdownDoc`] and sends `ReadMarkdownFile`.
    fn request_markdown(
        &mut self,
        base: Option<String>,
        requested: String,
        path: PathBuf,
        history: Vec<PathBuf>,
        existing: Option<(String, u64, Rc<HashSet<String>>)>,
    ) {
        self.leave_open_artifact(None);
        let (content, load_gen, known_files) = match existing {
            Some((text, rev, known)) => (Some(text), rev, known),
            None => (None, self.next_doc_gen(), Rc::new(HashSet::new())),
        };
        let (loading, error) = if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::ReadMarkdownFile {
                base: base.clone(),
                path: requested.clone(),
            });
            (true, None)
        } else {
            (false, Some("Not connected to armadad".into()))
        };
        self.open_doc = Some(OpenDoc::MarkdownFile(MarkdownDoc {
            requested,
            base,
            path,
            content,
            known_files,
            load_gen,
            error,
            loading,
            history,
        }));
    }

    /// Opens a local Markdown link in the right-hand document pane. If the resolved file is
    /// already tracked as a repo artifact, opens it directly in Artifact mode.
    pub(crate) fn open_markdown_link(
        &mut self,
        base: Option<String>,
        link: &str,
        push_history: bool,
    ) {
        let path = provisional_path(base.as_deref(), link);
        if let Some(tracked) = tracked_artifact_for_path(&self.artifacts, &path) {
            let id = tracked.id.clone();
            self.open_artifact(&id);
            return;
        }
        let mut history = if push_history {
            self.leave_open_artifact(None);
            match self.open_doc.take() {
                Some(OpenDoc::MarkdownFile(mut prev)) => {
                    if !prev.path.as_os_str().is_empty() {
                        prev.history.push(prev.path);
                    }
                    prev.history
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        if history.last() == Some(&path) {
            history.pop();
        }
        self.request_markdown(base, link.trim().to_owned(), path, history, None);
    }

    /// Promotes the currently open workspace Markdown preview to a tracked repo artifact.
    pub(crate) fn track_open_markdown_as_artifact(&mut self) {
        let Some(workspace) = self.new_thread_workspace() else {
            return;
        };
        let Some(thread_id) = self.current_thread().map(|t| t.id.clone()) else {
            self.last_notice = Some("Start a thread first to track a file as an artifact".into());
            return;
        };
        let (title, rel) = match &self.open_doc {
            Some(OpenDoc::MarkdownFile(doc)) => {
                let Some(rel) = doc.workspace_rel(Some(&workspace)) else {
                    self.last_notice =
                        Some("Only files inside the current workspace can be tracked".into());
                    return;
                };
                let stem = doc
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| doc.filename(), str::to_owned);
                (stem, rel)
            }
            _ => return,
        };
        let id = new_id();
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::CreateArtifact {
                id: id.clone(),
                thread_id,
                title,
                content: String::new(),
                storage: ArtifactStorage::Repo { path: rel },
                attach: true,
            });
            self.open_artifact(&id);
        } else {
            self.last_notice = Some("Not connected to armadad".into());
        }
    }

    /// Re-fetches the currently open Markdown file or artifact from `armadad`.
    pub(crate) fn reload_doc(&mut self) {
        let Some(tx) = self.cmd_tx.clone() else {
            return;
        };
        match self.open_doc.take() {
            Some(OpenDoc::MarkdownFile(doc)) => {
                let path_str = doc.path.display().to_string();
                let existing = doc
                    .content
                    .map(|c| (c, doc.load_gen, Rc::clone(&doc.known_files)));
                self.request_markdown(doc.base, path_str, doc.path, doc.history, existing);
            }
            Some(OpenDoc::Artifact(mut doc)) => {
                if !doc.deleted_while_editing {
                    doc.loading = true;
                    let _ = tx.send(ClientRequest::GetArtifact {
                        artifact_id: doc.id.clone(),
                    });
                }
                self.open_doc = Some(OpenDoc::Artifact(doc));
            }
            None => {}
        }
    }

    /// Clears in-flight loading/saving state when the daemon connection drops, keeping drafts
    /// and stable IDs intact so retries never lose work or post duplicates.
    pub(crate) fn on_disconnect_doc(&mut self) {
        match &mut self.open_doc {
            Some(OpenDoc::MarkdownFile(doc)) if doc.loading => {
                doc.loading = false;
                if doc.content.is_none() {
                    doc.error = Some("Disconnected from armadad (reconnecting…)".into());
                }
            }
            Some(OpenDoc::Artifact(doc)) => {
                doc.loading = false;
                doc.move_pending = false;
                if let Some(edit) = &mut doc.edit
                    && edit.is_saving()
                {
                    edit.phase = EditPhase::Idle;
                }
                if let Some(c) = &mut doc.composer {
                    c.sending = false;
                }
                if doc.snapshot.is_none() {
                    doc.error = Some("Disconnected from armadad (reconnecting…)".into());
                }
            }
            _ => {}
        }
    }

    /// Handles a daemon error without dropping any editor draft, comment ID, or open move menu.
    pub(crate) fn on_daemon_error_doc(&mut self, message: &str) {
        let Some(doc) = self.open_artifact_doc_mut() else {
            return;
        };
        if let Some(edit) = &mut doc.edit
            && edit.is_saving()
        {
            edit.phase = EditPhase::Idle;
        }
        if let Some(c) = &mut doc.composer {
            c.sending = false;
        }
        if doc.move_pending {
            doc.move_pending = false;
            doc.move_repo_error = Some(message.to_owned());
        }
    }

    /// Navigates back to the previously viewed Markdown file in `history`.
    pub(crate) fn doc_back(&mut self) {
        let Some(OpenDoc::MarkdownFile(mut doc)) = self.open_doc.take() else {
            return;
        };
        let Some(prev) = doc.history.pop() else {
            self.open_doc = Some(OpenDoc::MarkdownFile(doc));
            return;
        };
        let base = prev.parent().map(|p| p.display().to_string());
        let path_str = prev.display().to_string();
        self.request_markdown(base, path_str, prev, doc.history, None);
    }

    /// Closes the right-hand document pane, stashing any unsaved draft and unsubscribing.
    pub(crate) fn close_doc(&mut self) {
        self.leave_open_artifact(None);
        self.open_doc = None;
        self.doc_expanded = false;
    }

    /// Toggles between side-by-side split and full-width document viewing (`⌘⇧E`).
    pub(crate) fn toggle_doc_expand(&mut self) -> bool {
        if self.open_doc.is_none() {
            return false;
        }
        self.doc_expanded = !self.doc_expanded;
        true
    }

    /// Handles `ServerEvent::MarkdownFileLoaded`; promotes symlinked tracked repo files directly
    /// into full artifact mode when `artifact_id` is present.
    pub(crate) fn markdown_file_loaded(
        &mut self,
        requested: String,
        path: Option<String>,
        artifact_id: Option<String>,
        content: Option<String>,
        error: Option<String>,
    ) -> bool {
        let matches_open = matches!(
            &self.open_doc,
            Some(OpenDoc::MarkdownFile(doc)) if doc.requested == requested
        );
        if !matches_open {
            return false;
        }
        if let Some(aid) = artifact_id {
            self.open_artifact(&aid);
            return true;
        }
        let next_gen = self.next_doc_gen();
        let workspace = self.new_thread_workspace();
        let Some(OpenDoc::MarkdownFile(doc)) = &mut self.open_doc else {
            return false;
        };
        doc.loading = false;
        if let Some(resolved) = path {
            doc.path = PathBuf::from(resolved);
        }
        if let Some(text) = content {
            if doc.content.as_deref() != Some(text.as_str()) {
                doc.load_gen = next_gen;
                doc.known_files = Rc::new(scan_known_code_files(
                    &text,
                    doc.path.parent(),
                    workspace.as_deref().map(Path::new),
                ));
                doc.content = Some(text);
            }
            doc.error = None;
        } else {
            doc.error = Some(error.unwrap_or_else(|| "Couldn't read Markdown file".into()));
        }
        true
    }

    /// Applies an incoming `ArtifactSummaryUpdated` broadcast to both the sidebar list AND the
    /// open artifact snapshot's summary (so thread closure / queued comment counts stay live).
    pub(crate) fn artifact_summary_updated(&mut self, summary: ArtifactSummary) -> bool {
        self.upsert_artifact_summary(summary.clone());
        if let Some(doc) = self.open_artifact_doc_mut()
            && doc.id == summary.id
            && let Some(snap) = &mut doc.snapshot
        {
            snap.summary = summary;
        }
        true
    }

    /// Single unified state-machine update for `ArtifactLoaded`, `ArtifactUpdated`, and
    /// `ArtifactConflict`.
    fn apply_artifact_snapshot(
        &mut self,
        snap: ArtifactSnapshot,
        conflict_msg: Option<String>,
    ) -> bool {
        self.upsert_artifact_summary(snap.summary.clone());
        let next_gen = self.next_doc_gen();
        let Some(doc) = self.open_artifact_doc_mut() else {
            return true;
        };
        if doc.id != snap.summary.id {
            return true;
        }
        doc.loading = false;
        doc.error = None;

        // Close the move-to-repo popover once the move succeeds.
        if doc.move_pending && matches!(snap.summary.storage, ArtifactStorage::Repo { .. }) {
            doc.move_pending = false;
            doc.move_repo_error = None;
            doc.more_popover_open = false;
        }

        // Clear the comment composer once the daemon echoes its stable message_id.
        if let Some(c) = &doc.composer
            && snap
                .comments
                .iter()
                .any(|t| t.messages.iter().any(|m| m.id == c.message_id))
        {
            doc.active_comment = Some(c.comment_id().to_owned());
            doc.composer = None;
        }

        let body_changed = doc.snapshot.as_ref().is_none_or(|cur| {
            cur.content != snap.content || cur.missing_on_disk != snap.missing_on_disk
        });
        if body_changed {
            doc.load_gen = next_gen;
            doc.known_files = Rc::new(scan_artifact_files(&snap));
        }

        let mut notice = None;
        if let Some(mut edit) = doc.edit.take() {
            if let Some(msg) = conflict_msg {
                edit.phase = EditPhase::Conflict {
                    latest: Box::new(snap.clone()),
                    message: msg,
                };
                doc.edit = Some(edit);
            } else if let Some((sent_title, sent_body)) = edit.matches_sent(&snap) {
                // Our own save landed! Close editor if untouched since sending; otherwise
                // keep the user's newer typing on top of the confirmed snapshot.
                let cur_title = normalize_title_ui(&edit.title.text);
                let title_unchanged = cur_title.is_empty() || cur_title == sent_title;
                if edit.body.text == sent_body && title_unchanged {
                    doc.edit = None;
                } else {
                    edit.base = snap.clone();
                    edit.phase = EditPhase::Idle;
                    edit.last_sent = None;
                    doc.edit = Some(edit);
                }
            } else {
                let server_diverged = snap.summary.revision != edit.base.summary.revision
                    || snap.content != edit.base.content
                    || snap.summary.title != edit.base.summary.title;
                if server_diverged {
                    if edit.is_dirty() {
                        edit.phase = EditPhase::Conflict {
                            latest: Box::new(snap.clone()),
                            message: "This artifact changed while you were editing.".into(),
                        };
                    } else {
                        edit = EditState::new(snap.clone());
                    }
                }
                doc.edit = Some(edit);
            }
        } else {
            notice = conflict_msg;
        }

        doc.snapshot = Some(snap);
        if let Some(msg) = notice {
            self.last_notice = Some(msg);
        }
        true
    }

    /// Handles `ServerEvent::ArtifactLoaded`; returns whether visible state changed.
    pub(crate) fn artifact_loaded(
        &mut self,
        artifact_id: String,
        artifact: Option<ArtifactSnapshot>,
        error: Option<String>,
    ) -> bool {
        match artifact {
            Some(snap) => self.apply_artifact_snapshot(snap, None),
            None => {
                let Some(doc) = self.open_artifact_doc_mut() else {
                    return false;
                };
                if doc.id != artifact_id {
                    return false;
                }
                doc.loading = false;
                doc.error = Some(error.unwrap_or_else(|| "Couldn't load artifact".into()));
                true
            }
        }
    }

    pub(crate) fn artifact_updated(&mut self, artifact: ArtifactSnapshot) -> bool {
        self.apply_artifact_snapshot(artifact, None)
    }

    pub(crate) fn artifact_conflict(
        &mut self,
        artifact: ArtifactSnapshot,
        message: String,
    ) -> bool {
        self.apply_artifact_snapshot(artifact, Some(message))
    }

    /// Handles `ServerEvent::ArtifactDeleted`; preserves any dirty unsaved editor draft so the
    /// user can copy their work before closing.
    pub(crate) fn artifact_deleted(&mut self, artifact_id: &str) -> bool {
        self.artifact_drafts.remove(artifact_id);
        let before = self.artifacts.len();
        self.artifacts.retain(|a| a.id != artifact_id);
        let is_open = self.open_artifact_id() == Some(artifact_id);
        if is_open {
            let has_dirty_edit = self
                .open_artifact_doc()
                .and_then(|d| d.edit.as_ref())
                .is_some_and(EditState::is_dirty);
            if has_dirty_edit {
                if let Some(doc) = self.open_artifact_doc_mut() {
                    doc.deleted_while_editing = true;
                    doc.share_popover_open = false;
                    doc.more_popover_open = false;
                }
                self.last_notice = Some("Artifact was deleted — copy your draft before closing".into());
            } else {
                self.open_doc = None;
                self.doc_expanded = false;
                self.last_notice = Some("Artifact was deleted".into());
            }
            return true;
        }
        self.artifacts.len() != before
    }

    fn upsert_artifact_summary(&mut self, summary: ArtifactSummary) {
        match self.artifacts.iter_mut().find(|a| a.id == summary.id) {
            Some(known) => *known = summary,
            None => self.artifacts.push(summary),
        }
    }

    /// Applies a local mutation ONLY when the open artifact is a local demo fixture (in
    /// `self.demo_artifacts`). Real offline artifacts never pretend writes succeeded.
    fn mutate_demo_artifact(
        &mut self,
        bump_body_gen: bool,
        mutate: impl FnOnce(&mut ArtifactSnapshot),
    ) -> bool {
        let Some(id) = self.open_artifact_id().map(str::to_owned) else {
            return false;
        };
        if !self.demo_artifacts.contains_key(&id) {
            self.last_notice = Some("Not connected to armadad".into());
            return false;
        }
        let next_gen = self.next_doc_gen();
        let Some(doc) = self.open_artifact_doc_mut() else {
            return false;
        };
        let Some(snap) = &mut doc.snapshot else {
            return false;
        };
        mutate(snap);
        if bump_body_gen {
            doc.load_gen = next_gen;
            doc.known_files = Rc::new(scan_artifact_files(snap));
        }
        let updated = snap.clone();
        self.demo_artifacts
            .insert(updated.summary.id.clone(), updated.clone());
        self.upsert_artifact_summary(updated.summary);
        true
    }

    /// Toggles a task checkbox at `marker_offset` inside the open artifact.
    /// Normal click toggles `[ ]` ↔ `[x]` (checking `[~]`); Shift+Click toggles `[~]` in-progress.
    pub(crate) fn toggle_artifact_task(&mut self, marker_offset: usize, checked: bool, shift: bool) {
        let (artifact_id, base_revision, expected, next) = {
            let Some(snap) = self.open_artifact_doc().and_then(|d| d.snapshot.as_ref()) else {
                return;
            };
            if snap.missing_on_disk {
                return;
            }
            let Some(marker) = snap.content.get(marker_offset..marker_offset + 3) else {
                return;
            };
            let Some(expected) = TaskState::from_marker(marker) else {
                return;
            };
            let next = if shift {
                if expected == TaskState::Active {
                    TaskState::Open
                } else {
                    TaskState::Active
                }
            } else if checked {
                TaskState::Done
            } else {
                TaskState::Open
            };
            if expected == next {
                return;
            }
            (snap.summary.id.clone(), snap.summary.revision, expected, next)
        };
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::ToggleArtifactTask {
                artifact_id,
                base_revision,
                marker_offset,
                expected,
                next,
            });
        } else {
            self.mutate_demo_artifact(true, |snap| {
                snap.content
                    .replace_range(marker_offset..marker_offset + 3, next.marker());
                match expected {
                    TaskState::Open => {}
                    TaskState::Active => {
                        snap.summary.tasks.active = snap.summary.tasks.active.saturating_sub(1);
                    }
                    TaskState::Done => {
                        snap.summary.tasks.done = snap.summary.tasks.done.saturating_sub(1);
                    }
                }
                match next {
                    TaskState::Open => {}
                    TaskState::Active => snap.summary.tasks.active += 1,
                    TaskState::Done => snap.summary.tasks.done += 1,
                }
                snap.summary.revision += 1;
            });
        }
    }

    /// Enters raw Markdown editing mode on the open artifact and focuses the body editor.
    pub(crate) fn start_edit_artifact(&mut self, tx: Option<&mut Tx>) {
        let Some(doc) = self.open_artifact_doc_mut() else {
            return;
        };
        let Some(snap) = doc.snapshot.clone() else {
            return;
        };
        if snap.missing_on_disk {
            return;
        }
        doc.share_popover_open = false;
        doc.more_popover_open = false;
        doc.edit = Some(EditState::new(snap));
        self.mode = Mode::Insert;
        if let Some(tx) = tx {
            tx.focus(BODY_EDITOR_KEY, false);
        }
    }

    /// `⌘E`: toggles raw Markdown edit mode on the open artifact without risking unsaved edits.
    pub(crate) fn toggle_edit_artifact(&mut self, tx: &mut Tx) -> bool {
        let state = self.open_artifact_doc().and_then(|doc| {
            let snap = doc.snapshot.as_ref()?;
            (!snap.missing_on_disk).then(|| {
                (
                    doc.edit.is_some(),
                    doc.edit.as_ref().is_some_and(EditState::is_dirty),
                )
            })
        });
        let Some((editing, dirty)) = state else {
            return false;
        };
        if !editing {
            self.start_edit_artifact(Some(tx));
        } else if !dirty {
            self.cancel_edit_artifact();
        } else {
            self.last_notice = Some("Save (⌘S) or cancel unsaved edits first".into());
        }
        true
    }

    /// `⌘⇧M`: opens the comment composer for the current selection, or a document comment if none.
    pub(crate) fn trigger_comment_shortcut(&mut self, tx: &mut Tx) -> bool {
        let has_sel = match self.open_artifact_doc() {
            Some(doc) if doc.edit.is_none() && doc.snapshot.is_some() => {
                doc.pending_selection.is_some()
            }
            _ => return false,
        };
        if has_sel {
            self.begin_selection_comment(tx);
        } else {
            self.begin_document_comment(tx);
        }
        true
    }

    /// Copies the user's editor draft body to the clipboard.
    pub(crate) fn copy_edit_draft(&mut self, tx: &mut Tx) {
        let Some(body) = self
            .open_artifact_doc()
            .and_then(|d| d.edit.as_ref())
            .map(|e| e.body.text.clone())
        else {
            return;
        };
        tx.copy(body);
        self.last_notice = Some("Copied your draft to clipboard".into());
    }

    /// Focuses the comment thread for an inline highlight clicked in the rendered document.
    pub(crate) fn focus_comment_from_highlight(&mut self, comment_id: &str, tx: &mut Tx) {
        let Some(doc) = self.open_artifact_doc_mut() else {
            return;
        };
        if doc.edit.is_some() || doc.pending_selection.is_some() {
            return;
        }
        doc.active_comment = Some(comment_id.to_owned());
        doc.comments_open = Some(true);
        tx.scroll_into_view(format!("artifact-comment-card-{comment_id}"));
    }

    /// Cancels raw Markdown editing and returns to preview mode.
    pub(crate) fn cancel_edit_artifact(&mut self) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.edit = None;
            if doc.doc_focus == Some(DocFocus::Edit) {
                doc.doc_focus = None;
            }
        }
    }

    /// Saves the raw Markdown editor draft. Keeps the editor open in `EditPhase::Saving` until
    /// the daemon confirms the update so conflicts or errors never lose the user's draft.
    pub(crate) fn save_edit_artifact(&mut self, force_latest: bool) {
        let (artifact_id, base_revision, title_param, sent_title, sent_body) = {
            let Some(doc) = self.open_artifact_doc() else {
                return;
            };
            if doc.deleted_while_editing {
                return;
            }
            let Some(edit) = &doc.edit else {
                return;
            };
            if edit.is_saving() || (!force_latest && edit.conflict().is_some()) {
                return;
            }
            let base_snap = if force_latest {
                edit.conflict().map_or(&edit.base, |(latest, _)| latest)
            } else {
                &edit.base
            };
            let norm_title = normalize_title_ui(&edit.title.text);
            let expected_title = if norm_title.is_empty() {
                base_snap.summary.title.clone()
            } else {
                norm_title.clone()
            };
            let title_param =
                (!norm_title.is_empty() && norm_title != base_snap.summary.title).then_some(norm_title);
            (
                doc.id.clone(),
                base_snap.summary.revision,
                title_param,
                expected_title,
                edit.body.text.clone(),
            )
        };
        if let Some(tx) = self.cmd_tx.clone() {
            if let Some(doc) = self.open_artifact_doc_mut()
                && let Some(edit) = &mut doc.edit
            {
                edit.phase = EditPhase::Saving {
                    sent_title: sent_title.clone(),
                    sent_body: sent_body.clone(),
                };
                edit.last_sent = Some((sent_title, sent_body.clone()));
            }
            let _ = tx.send(ClientRequest::UpdateArtifact {
                artifact_id,
                base_revision,
                title: title_param,
                content: sent_body,
            });
        } else if self.mutate_demo_artifact(true, |snap| {
            if let Some(t) = title_param {
                snap.summary.title = t;
            }
            snap.content = sent_body;
            snap.summary.revision += 1;
        }) && let Some(doc) = self.open_artifact_doc_mut()
        {
            doc.edit = None;
        }
    }

    /// Discards local edits in favor of the latest conflicting server snapshot.
    pub(crate) fn accept_conflict_latest(&mut self) {
        let Some(doc) = self.open_artifact_doc_mut() else {
            return;
        };
        if let Some(edit) = &mut doc.edit
            && let Some((latest, _)) = edit.conflict().map(|(l, m)| (l.clone(), m.to_owned()))
        {
            *edit = EditState::new(latest);
        }
    }

    /// Recreates a missing repo-backed artifact file on disk from its cached copy.
    pub(crate) fn recreate_artifact_file(&mut self) {
        let Some(artifact_id) = self.open_artifact_id().map(str::to_owned) else {
            return;
        };
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::RecreateArtifactFile { artifact_id });
        } else {
            self.last_notice = Some("Not connected to armadad".into());
        }
    }

    /// Detaches a repo-backed artifact to global storage.
    pub(crate) fn detach_artifact_to_global(&mut self) {
        let Some(artifact_id) = self.open_artifact_id().map(str::to_owned) else {
            return;
        };
        self.close_more_popover();
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::SetArtifactStorage {
                artifact_id,
                storage: ArtifactStorage::Global,
                overwrite: false,
            });
        } else {
            self.mutate_demo_artifact(false, |snap| {
                snap.summary.storage = ArtifactStorage::Global;
                snap.missing_on_disk = false;
            });
        }
    }

    /// Moves a global artifact into the workspace repository at the path typed in the menu.
    /// Keeps the popover open until `ArtifactUpdated` confirms so overwrite errors can offer
    /// an inline "Replace existing" button without making the user re-open and re-type.
    pub(crate) fn move_artifact_to_repo(&mut self, overwrite: bool) {
        let (artifact_id, path) = match self.open_artifact_doc() {
            Some(doc) => (doc.id.clone(), doc.move_repo_path.text.trim().to_owned()),
            None => return,
        };
        if path.is_empty() {
            if let Some(doc) = self.open_artifact_doc_mut() {
                doc.move_repo_error = Some("Enter a workspace-relative .md path".into());
            }
            return;
        }
        if let Some(tx) = self.cmd_tx.clone() {
            if let Some(doc) = self.open_artifact_doc_mut() {
                doc.move_pending = true;
                doc.move_repo_error = None;
            }
            let _ = tx.send(ClientRequest::SetArtifactStorage {
                artifact_id,
                storage: ArtifactStorage::Repo { path },
                overwrite,
            });
        } else {
            self.close_more_popover();
            self.mutate_demo_artifact(false, |snap| {
                snap.summary.storage = ArtifactStorage::Repo { path };
            });
        }
    }

    /// Deletes or unlinks the open artifact (confirmed inside the `⋯` popover).
    pub(crate) fn delete_open_artifact(&mut self) {
        let (artifact_id, delete_file) = match self.open_artifact_doc() {
            Some(doc) => {
                let is_repo = doc
                    .snapshot
                    .as_ref()
                    .is_some_and(|s| matches!(s.summary.storage, ArtifactStorage::Repo { .. }));
                (doc.id.clone(), is_repo && doc.delete_repo_file)
            }
            None => return,
        };
        self.close_more_popover();
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::DeleteArtifact {
                artifact_id,
                delete_file,
            });
        } else if self.demo_artifacts.remove(&artifact_id).is_some() {
            self.artifact_deleted(&artifact_id);
        } else {
            self.last_notice = Some("Not connected to armadad".into());
        }
    }

    /// Snapshots a settled text selection inside the artifact document into a mapped source anchor.
    pub(crate) fn on_artifact_selection_change(&mut self, change: &SelectionChange) {
        if change.dragging() {
            return;
        }
        let Some(doc) = self.open_artifact_doc_mut() else {
            return;
        };
        if doc.edit.is_some() {
            doc.pending_selection = None;
            return;
        }
        let Some(snap) = &doc.snapshot else {
            doc.pending_selection = None;
            return;
        };
        if let Some(sel) = change.selection() {
            doc.pending_selection = map_selection_to_anchor(&snap.content, sel);
        } else if change.cleared() {
            doc.pending_selection = None;
        }
    }

    fn open_comment_composer(&mut self, target: CommentTarget, tx: &mut Tx) {
        let Some(doc) = self.open_artifact_doc_mut() else {
            return;
        };
        if let Some(existing) = &doc.composer
            && !existing.body.text.trim().is_empty()
        {
            let focus = existing.focus_key();
            doc.comments_open = Some(true);
            self.mode = Mode::Insert;
            tx.focus(focus, false);
            self.last_notice = Some("Finish or cancel the open comment draft first".into());
            return;
        }
        let mut body = TextEdit::new("").with_return_inserts_newline(true);
        body.focused = true;
        let composer = CommentComposer {
            target,
            message_id: new_id(),
            body,
            sending: false,
        };
        let focus = composer.focus_key();
        if let CommentTarget::Reply { comment_id } = &composer.target {
            doc.active_comment = Some(comment_id.clone());
        }
        doc.composer = Some(composer);
        doc.comments_open = Some(true);
        self.mode = Mode::Insert;
        tx.focus(focus, false);
    }

    /// Starts composing an inline comment anchored to the current snapshotted selection.
    pub(crate) fn begin_selection_comment(&mut self, tx: &mut Tx) {
        let anchor = self
            .open_artifact_doc_mut()
            .and_then(|d| d.pending_selection.take());
        if let Some(anchor) = anchor {
            self.open_comment_composer(
                CommentTarget::New {
                    anchor,
                    comment_id: new_id(),
                },
                tx,
            );
        }
    }

    /// Starts composing a document-level comment on the open artifact.
    pub(crate) fn begin_document_comment(&mut self, tx: &mut Tx) {
        self.open_comment_composer(
            CommentTarget::New {
                anchor: CommentAnchor::Document,
                comment_id: new_id(),
            },
            tx,
        );
    }

    pub(crate) fn start_reply_comment(&mut self, comment_id: &str, tx: &mut Tx) {
        self.open_comment_composer(
            CommentTarget::Reply {
                comment_id: comment_id.to_owned(),
            },
            tx,
        );
    }

    pub(crate) fn cancel_comment_composer(&mut self) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.composer = None;
            if doc.doc_focus == Some(DocFocus::Comment) {
                doc.doc_focus = None;
            }
        }
    }

    fn detached_target_thread(&self) -> Option<String> {
        let detached = self
            .open_artifact_doc()
            .and_then(|d| d.snapshot.as_ref())
            .is_some_and(|s| s.summary.thread_id.is_none());
        detached
            .then(|| self.current_thread().map(|t| t.id.clone()))
            .flatten()
    }

    /// Submits the active new-comment or reply composer, reusing its stable `comment_id` and
    /// `message_id` across retries so disconnects or errors can never post duplicates.
    pub(crate) fn submit_comment_composer(&mut self, send_now: bool) {
        let target_thread_id = send_now.then(|| self.detached_target_thread()).flatten();
        let (artifact_id, req_kind, message_id, body) = {
            let Some(doc) = self.open_artifact_doc() else {
                return;
            };
            let Some(c) = &doc.composer else {
                return;
            };
            if c.sending {
                return;
            }
            let body = c.body.text.trim().to_owned();
            if body.is_empty() {
                return;
            }
            let kind = match &c.target {
                CommentTarget::New { anchor, comment_id } => {
                    (comment_id.clone(), Some(anchor.clone()))
                }
                CommentTarget::Reply { comment_id } => (comment_id.clone(), None),
            };
            (doc.id.clone(), kind, c.message_id.clone(), body)
        };
        let (comment_id, maybe_anchor) = req_kind;

        if let Some(tx) = self.cmd_tx.clone() {
            if let Some(doc) = self.open_artifact_doc_mut()
                && let Some(c) = &mut doc.composer
            {
                c.sending = true;
            }
            let req = match maybe_anchor {
                Some(anchor) => ClientRequest::AddArtifactComment {
                    artifact_id,
                    comment_id,
                    message_id,
                    anchor,
                    body,
                    send_now,
                    target_thread_id,
                },
                None => ClientRequest::ReplyArtifactComment {
                    artifact_id,
                    comment_id,
                    message_id,
                    body,
                    send_now,
                    target_thread_id,
                },
            };
            let _ = tx.send(req);
        } else {
            let cid = comment_id.clone();
            if self.mutate_demo_artifact(false, |snap| {
                let now = unix_now();
                let msg = CommentMessage {
                    id: message_id,
                    author: CommentAuthor::User,
                    body,
                    created_at: now,
                    dispatched_at: send_now.then_some(now),
                };
                match maybe_anchor {
                    Some(anchor) => snap.comments.push(CommentThread {
                        id: cid.clone(),
                        anchor,
                        messages: vec![msg],
                        resolved: false,
                        created_at: now,
                    }),
                    None => {
                        if let Some(t) = snap.comments.iter_mut().find(|t| t.id == cid) {
                            t.messages.push(msg);
                            t.resolved = false;
                        }
                    }
                }
                recompute_demo_comment_counts(snap);
            }) && let Some(doc) = self.open_artifact_doc_mut()
            {
                doc.active_comment = Some(comment_id);
                doc.composer = None;
            }
        }
    }

    pub(crate) fn select_artifact_comment(&mut self, comment_id: &str) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.active_comment = Some(comment_id.to_owned());
        }
    }

    pub(crate) fn resolve_artifact_comment(&mut self, comment_id: &str, resolved: bool) {
        let Some(artifact_id) = self.open_artifact_id().map(str::to_owned) else {
            return;
        };
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::ResolveArtifactComment {
                artifact_id,
                comment_id: comment_id.to_owned(),
                resolved,
            });
        } else {
            self.mutate_demo_artifact(false, |snap| {
                if let Some(t) = snap.comments.iter_mut().find(|t| t.id == comment_id) {
                    t.resolved = resolved;
                    recompute_demo_comment_counts(snap);
                }
            });
        }
    }

    /// Dispatches all unsent comment messages on the open artifact in one batch.
    pub(crate) fn send_artifact_comments_batch(&mut self) {
        let Some(artifact_id) = self.open_artifact_id().map(str::to_owned) else {
            return;
        };
        let target_thread_id = self.detached_target_thread();
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::SendArtifactComments {
                artifact_id,
                message_ids: Vec::new(),
                target_thread_id,
            });
        } else {
            self.mutate_demo_artifact(false, |snap| {
                let now = unix_now();
                for t in &mut snap.comments {
                    if t.resolved {
                        continue;
                    }
                    for m in &mut t.messages {
                        if m.is_unsent() {
                            m.dispatched_at = Some(now);
                        }
                    }
                }
                recompute_demo_comment_counts(snap);
            });
        }
    }

    pub(crate) fn toggle_comments_drawer(&mut self, currently_visible: bool) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.comments_open = Some(!currently_visible);
        }
    }

    pub(crate) fn toggle_show_resolved_comments(&mut self) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.show_resolved = !doc.show_resolved;
        }
    }

    pub(crate) fn toggle_share_popover(&mut self) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.share_popover_open = !doc.share_popover_open;
            if doc.share_popover_open {
                doc.more_popover_open = false;
                doc.move_pending = false;
                doc.move_repo_error = None;
                doc.delete_confirm = false;
                doc.delete_repo_file = false;
            }
        }
    }

    pub(crate) fn close_share_popover(&mut self) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.share_popover_open = false;
        }
    }

    pub(crate) fn toggle_more_popover(&mut self) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.more_popover_open = !doc.more_popover_open;
            doc.delete_confirm = false;
            doc.delete_repo_file = false;
            doc.move_repo_error = None;
            if doc.more_popover_open {
                doc.share_popover_open = false;
                if let Some(snap) = &doc.snapshot
                    && doc.move_repo_path.text.trim().is_empty()
                {
                    doc.move_repo_path = TextEdit::new(suggest_repo_path(&snap.summary.title));
                }
            }
        }
    }

    pub(crate) fn close_more_popover(&mut self) {
        if let Some(doc) = self.open_artifact_doc_mut() {
            doc.more_popover_open = false;
            doc.move_pending = false;
            doc.move_repo_error = None;
            doc.delete_confirm = false;
            doc.delete_repo_file = false;
        }
    }

    /// Enables, updates, or revokes Tailscale Serve read-only sharing for the open artifact.
    pub(crate) fn set_artifact_sharing(&mut self, enabled: bool, include_comments: bool) {
        let Some(artifact_id) = self.open_artifact_id().map(str::to_owned) else {
            return;
        };
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::SetArtifactSharing {
                artifact_id,
                enabled,
                include_comments,
            });
        } else {
            self.mutate_demo_artifact(false, |snap| {
                snap.summary.shared = enabled;
                snap.share_include_comments = enabled && include_comments;
                snap.share_error = None;
                snap.share_url = enabled.then(|| {
                    let short: String = snap.summary.id.chars().take(12).collect();
                    format!("https://armada.tailnet.ts.net/a/{short}")
                });
            });
        }
    }

    /// Opens a link clicked inside the document pane: relative `.md` links navigate inside the
    /// viewer (or open tracked repo artifacts); other links resolve against the doc's directory.
    pub(crate) fn open_doc_link(&mut self, url: &str, tx: &mut Tx) {
        let doc_dir = match &self.open_doc {
            Some(OpenDoc::MarkdownFile(doc)) => doc.path.parent().map(|p| p.display().to_string()),
            Some(OpenDoc::Artifact(doc)) => doc.snapshot.as_ref().map(|snap| match &snap.summary.storage {
                ArtifactStorage::Repo { path } => Path::new(&snap.summary.workspace)
                    .join(path)
                    .parent()
                    .map_or_else(|| snap.summary.workspace.clone(), |p| p.display().to_string()),
                ArtifactStorage::Global => snap.summary.workspace.clone(),
            }),
            None => None,
        };
        if is_markdown_link(url) {
            let push = matches!(self.open_doc, Some(OpenDoc::MarkdownFile(_)));
            self.open_markdown_link(doc_dir, url, push);
            return;
        }
        if let Some(dir) = doc_dir.as_deref()
            && let Some(path) = crate::local_link_path(Some(Path::new(dir)), url)
        {
            let full = path.display().to_string();
            self.open_link(&full, tx);
            return;
        }
        self.open_link(url, tx);
    }
}

/// Builds the right-hand document pane.
pub(crate) fn view(s: &AppState, doc: &OpenDoc, cx: &Cx<AppState>, k: &Kit) -> El {
    match doc {
        OpenDoc::MarkdownFile(md) => markdown_view(s, md, cx, k),
        OpenDoc::Artifact(art) => artifact_view(s, art, cx, k),
    }
}

fn recompute_demo_comment_counts(snap: &mut ArtifactSnapshot) {
    snap.summary.open_comments = snap.comments.iter().filter(|c| !c.resolved).count() as u32;
    snap.summary.unsent_messages = snap
        .comments
        .iter()
        .filter(|c| !c.resolved)
        .flat_map(|c| &c.messages)
        .filter(|m| m.is_unsent())
        .count() as u32;
}

fn doc_copied_code(s: &AppState) -> Option<u64> {
    s.copied_code_state
        .is_copied()
        .then_some(s.copied_code.as_ref())
        .flatten()
        .filter(|(id, _)| id == DOC_COPY_ID)
        .map(|(_, block)| *block)
}

fn doc_loading(title: &str, k: &Kit) -> El {
    col()
        .w_full()
        .py(56.0)
        .items_center()
        .gap(10.0)
        .child(Spinner::new().size(14.0).build(k))
        .child(
            text(format!("Loading {title}…"))
                .font(k.ty.small)
                .color(k.c.text_muted),
        )
}

fn doc_error_box(
    key: &'static str,
    title: String,
    description: String,
    reload_key: &'static str,
    extra: Option<El>,
    k: &Kit,
) -> El {
    col()
        .key(key)
        .w_full()
        .max_w(diagrams::COLUMN_MAX_W)
        .gap(10.0)
        .child(
            Callout::new()
                .variant(CalloutVariant::Warning)
                .title(title)
                .description(description)
                .build(k),
        )
        .child(
            row()
                .gap(8.0)
                .child(
                    Button::new("Retry")
                        .control_size(ControlSize::Small)
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut AppState| s.reload_doc())
                        .build(k)
                        .key(reload_key),
                )
                .children(extra),
        )
}

fn missing_file_banner(k: &Kit) -> El {
    col()
        .key("artifact-missing-banner")
        .w_full()
        .gap(8.0)
        .child(
            Callout::new()
                .variant(CalloutVariant::Warning)
                .title("Repo file missing on disk")
                .description(
                    "Showing the last cached copy. Edits and task toggles are paused until the \
                     file is restored or detached.",
                )
                .build(k),
        )
        .child(
            row()
                .gap(8.0)
                .child(
                    Button::new("Recreate file")
                        .control_size(ControlSize::Small)
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut AppState| s.recreate_artifact_file())
                        .build(k)
                        .key("artifact-missing-recreate"),
                )
                .child(
                    Button::new("Detach to global")
                        .control_size(ControlSize::Small)
                        .variant(ButtonVariant::Ghost)
                        .on_press(|s: &mut AppState| s.detach_artifact_to_global())
                        .build(k)
                        .key("artifact-missing-detach"),
                ),
        )
}

fn doc_header(left: El, right: El, k: &Kit) -> El {
    row()
        .key("doc-header")
        .w_full()
        .h(44.0)
        .px(14.0)
        .gap(8.0)
        .center_y()
        .justify_between()
        .fill(k.c.bg_base)
        .child(left)
        .child(right)
}

fn expand_and_close_buttons(expanded: bool, k: &Kit) -> (El, El) {
    let expand = IconButton::new(if expanded {
        glyph::COMPACT
    } else {
        glyph::EXPAND
    })
    .control_size(ControlSize::Small)
    .variant(IconButtonVariant::GhostMuted)
    .label(if expanded {
        "Show thread beside document"
    } else {
        "Expand document"
    })
    .help(if expanded {
        "Split view (⌘⇧E)"
    } else {
        "Full width (⌘⇧E)"
    })
    .on_press(|s: &mut AppState| {
        s.toggle_doc_expand();
    })
    .build(k)
    .key("doc-expand");

    let close = IconButton::new(glyph::CLOSE)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label("Close document")
        .help("Close")
        .on_press(|s: &mut AppState| s.close_doc())
        .build(k)
        .key("doc-close");
    (expand, close)
}

fn pane_shell(header: El, body: El, k: &Kit) -> El {
    col()
        .key(PANE_KEY)
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(k.c.bg_base)
        .child(header)
        .child(el().w_full().h(1.0).fill(k.c.border_weak).a11y_hidden())
        .child(body)
}

fn scroll_viewport(content: El, k: &Kit) -> El {
    let viewport = col()
        .key(VIEWPORT_KEY)
        .w_full()
        .h_full()
        .min_h(0.0)
        .px(DOC_PAD_X)
        .py(24.0)
        .items_center()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(content);
    rune_kit::scroll_bar(k, VIEWPORT_KEY, "doc-viewer-scroll", viewport)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
}

fn markdown_view(s: &AppState, doc: &MarkdownDoc, cx: &Cx<AppState>, k: &Kit) -> El {
    let c = &k.c;
    let workspace = s.new_thread_workspace();
    let title = doc.filename();
    let pane_w = cx.layout_with(PANE_KEY, |r| r[2]).unwrap_or(0.0);
    let subtitle = (pane_w == 0.0 || pane_w >= 480.0)
        .then(|| doc.subtitle(workspace.as_deref()))
        .flatten();
    let can_track = doc.workspace_rel(workspace.as_deref()).is_some()
        && tracked_artifact_for_path(&s.artifacts, &doc.path).is_none();

    let back = (!doc.history.is_empty()).then(|| {
        IconButton::new(glyph::BACK)
            .control_size(ControlSize::Small)
            .variant(IconButtonVariant::GhostMuted)
            .label("Back")
            .help("Back")
            .on_press(|s: &mut AppState| s.doc_back())
            .build(k)
            .key("doc-back")
    });

    let track = can_track.then(|| {
        Button::new("Track")
            .control_size(ControlSize::Small)
            .variant(ButtonVariant::Ghost)
            .help("Track as collaborative artifact")
            .on_press(|s: &mut AppState| s.track_open_markdown_as_artifact())
            .build(k)
            .key("doc-track")
    });

    let reload = IconButton::new(glyph::RESTORE)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label("Reload")
        .help("Reload file")
        .on_press(|s: &mut AppState| s.reload_doc())
        .build(k)
        .key("doc-reload");

    let open_path = doc.path.clone();
    let external = IconButton::new(glyph::EXTERNAL)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label("Open in default app")
        .help("Open in default app")
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            if let Err(err) = tx.open_path(&open_path) {
                s.last_notice = Some(format!("Couldn't open {}: {err}", open_path.display()));
            }
        })
        .build(k)
        .key("doc-external");

    let (expand, close) = expand_and_close_buttons(s.doc_expanded, k);

    let left = row()
        .gap(6.0)
        .center_y()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .children(back)
        .child(icon(glyph::FILE, 14.0).color(c.icon_muted).a11y_hidden())
        .child(
            text(title.clone())
                .font(k.ty.ui_medium)
                .color(c.text_base)
                .truncate_fade()
                .shrink(),
        )
        .children(subtitle.map(|sub| {
            text(sub)
                .font(k.ty.small)
                .color(c.text_faint)
                .truncate_fade()
                .shrink()
                .min_w(0.0)
        }));
    let right = row()
        .gap(4.0)
        .center_y()
        .children(track)
        .child(reload)
        .child(external)
        .child(expand)
        .child(close);
    let header = doc_header(left, right, k);

    let room = DiagramRoom::new(
        cx.layout_with(VIEWPORT_KEY, |r| r[2] - 2.0 * DOC_PAD_X),
        0.0,
    );

    let body_content = match (&doc.content, &doc.error, doc.loading) {
        (Some(content), error, _) => {
            let copied_code = doc_copied_code(s);
            let shown_accent = s.shown_accent();
            let known_files = Rc::clone(&doc.known_files);
            let memo_key = format!("doc-md-{}", doc.path.display());
            let has_math = rune_kit::math::may_have_math(content.as_str());
            let math_ver = has_math.then(|| rune_kit::math::version(&memo_key));
            let version = (doc.load_gen, room, s.dark, shown_accent, copied_code, math_ver);
            let rendered = rune::memo(memo_key.clone(), version, || {
                let build = || {
                    let style = diagrams::markdown_style(k, room);
                    let look = transcript::link_look(k);
                    let mut md = Markdown::new(content.as_str())
                        .style(style.clone())
                        .tasks_read_only()
                        .on_link_tx(|s: &mut AppState, url: &str, tx: &mut Tx| {
                            s.open_doc_link(url, tx)
                        })
                        .link_style(move |_| Some(look.clone()))
                        .code_link(c.text_base, move |code| {
                            known_files.contains(code.trim()).then(|| code.to_owned())
                        });
                    md = transcript::with_code_copy(md, DOC_COPY_ID, 0, copied_code, k);
                    if content.contains("mermaid") {
                        md = diagrams::framed(md, room, &style, k);
                    }
                    md.selectable(true).build(k)
                };
                if has_math {
                    rune_kit::math::collect(&memo_key, build)
                } else {
                    build()
                }
            });

            let reload_banner = error.as_ref().map(|err| {
                doc_error_box(
                    "doc-reload-error",
                    format!("Couldn't reload {title}"),
                    err.clone(),
                    "doc-reload-retry",
                    None,
                    k,
                )
            });

            col()
                .w_full()
                .max_w(diagrams::COLUMN_MAX_W)
                .gap(14.0)
                .children(reload_banner)
                .child(rendered)
        }
        (None, Some(error), false) => {
            let fallback_path = doc.path.clone();
            let open_ext = Button::new("Open externally")
                .control_size(ControlSize::Small)
                .variant(ButtonVariant::Ghost)
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    if let Err(err) = tx.open_path(&fallback_path) {
                        s.last_notice = Some(format!(
                            "Couldn't open {}: {err}",
                            fallback_path.display()
                        ));
                    }
                })
                .build(k)
                .key("doc-error-external");
            doc_error_box(
                "doc-open-error",
                format!("Couldn't open {title}"),
                error.clone(),
                "doc-error-reload",
                Some(open_ext),
                k,
            )
        }
        (None, _, _) => doc_loading(&title, k),
    };

    pane_shell(header, scroll_viewport(body_content, k), k)
}

fn artifact_view(s: &AppState, doc: &ArtifactDoc, cx: &Cx<AppState>, k: &Kit) -> El {
    let c = &k.c;
    let summary = doc
        .snapshot
        .as_ref()
        .map(|snap| &snap.summary)
        .or_else(|| s.artifacts.iter().find(|a| a.id == doc.id));
    let title = summary.map_or_else(|| "Artifact".to_owned(), |a| a.title.clone());
    let pane_w = cx.layout_with(PANE_KEY, |r| r[2]).unwrap_or(0.0);
    let narrow_header = pane_w > 0.0 && pane_w < NARROW_HEADER_WIDTH;
    let storage_label = (!narrow_header && pane_w >= NARROW_HEADER_WIDTH)
        .then(|| {
            summary.map(|a| match &a.storage {
                ArtifactStorage::Global => "Global".to_owned(),
                ArtifactStorage::Repo { path } => path.clone(),
            })
        })
        .flatten();
    let task_badge = summary
        .and_then(|a| format_task_badge(a.tasks))
        .map(|label| {
            Badge::new(label)
                .variant(BadgeVariant::Neutral)
                .build(k)
                .key("artifact-tasks-badge")
        });
    let missing = doc.snapshot.as_ref().is_some_and(|snap| snap.missing_on_disk);

    let (expand, close) = expand_and_close_buttons(s.doc_expanded, k);
    let is_wide = pane_w >= RAIL_MIN_WIDTH;
    let comments_visible = doc.snapshot.as_ref().is_some_and(|snap| {
        doc.composer.is_some()
            || doc
                .comments_open
                .unwrap_or(is_wide && !snap.comments.is_empty())
    });

    let right_controls = if let Some(edit) = &doc.edit {
        let saving = edit.is_saving();
        let blocked = saving || edit.conflict().is_some() || doc.deleted_while_editing || missing;
        row()
            .gap(4.0)
            .center_y()
            .child(
                Button::new("Cancel")
                    .control_size(ControlSize::Small)
                    .variant(ButtonVariant::Ghost)
                    .disabled(saving)
                    .on_press(|s: &mut AppState| s.cancel_edit_artifact())
                    .build(k)
                    .key("artifact-edit-cancel"),
            )
            .child(
                Button::new(if saving { "Saving…" } else { "Save" })
                    .control_size(ControlSize::Small)
                    .variant(ButtonVariant::Contrast)
                    .disabled(blocked)
                    .help("Save changes (⌘S)")
                    .on_press(|s: &mut AppState| s.save_edit_artifact(false))
                    .build(k)
                    .key("artifact-edit-save"),
            )
            .children((!narrow_header).then_some(expand))
            .child(close)
    } else {
        let unsent = summary.map_or(0, |a| a.unsent_messages);
        let queued = summary.map_or(0, |a| a.queued_messages);
        let open_comments = summary.map_or(0, |a| a.open_comments);
        let send_batch = (unsent > 0).then(|| {
            let label = if unsent == 1 {
                "Send 1".to_owned()
            } else {
                format!("Send {unsent}")
            };
            Button::new(label)
                .control_size(ControlSize::Small)
                .variant(ButtonVariant::Contrast)
                .help(format!("Send {unsent} unsent comment(s) to agent"))
                .on_press(|s: &mut AppState| s.send_artifact_comments_batch())
                .build(k)
                .key("artifact-send-comments")
        });
        let queued_badge = (unsent == 0 && queued > 0).then(|| {
            Badge::new(format!("{queued} queued"))
                .variant(BadgeVariant::Subtle)
                .build(k)
                .key("artifact-queued-comments")
        });
        let comments_btn = doc.snapshot.is_some().then(|| {
            let label = if open_comments > 0 {
                format!("{open_comments}")
            } else {
                "Comment".to_owned()
            };
            Button::new(label)
                .control_size(ControlSize::Small)
                .variant(if comments_visible {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::Ghost
                })
                .leading(icon(glyph::PROMPT, 13.0).color(c.icon_muted).a11y_hidden())
                .help("Toggle comments panel")
                .on_press(move |s: &mut AppState| s.toggle_comments_drawer(comments_visible))
                .build(k)
                .key("artifact-comments-toggle")
        });
        let share_btn = (!narrow_header && doc.snapshot.is_some()).then(|| {
            let shared = summary.is_some_and(|a| a.shared);
            IconButton::new(glyph::EXTERNAL)
                .control_size(ControlSize::Small)
                .variant(if shared || doc.share_popover_open {
                    IconButtonVariant::Ghost
                } else {
                    IconButtonVariant::GhostMuted
                })
                .label("Share artifact")
                .help(if shared {
                    "Shared on Tailnet (click to manage)"
                } else {
                    "Share read-only on Tailnet"
                })
                .on_press(|s: &mut AppState| s.toggle_share_popover())
                .build(k)
                .key("artifact-share")
        });
        let edit_btn = (doc.snapshot.is_some() && !missing).then(|| {
            IconButton::new(glyph::RENAME)
                .control_size(ControlSize::Small)
                .variant(IconButtonVariant::GhostMuted)
                .label("Edit Markdown")
                .help("Edit Markdown source (⌘E)")
                .on_press(|s: &mut AppState, tx: &mut Tx| s.start_edit_artifact(Some(tx)))
                .build(k)
                .key("artifact-edit")
        });
        let more_btn = doc.snapshot.is_some().then(|| {
            IconButton::new(glyph::MORE)
                .control_size(ControlSize::Small)
                .variant(if doc.more_popover_open {
                    IconButtonVariant::Ghost
                } else {
                    IconButtonVariant::GhostMuted
                })
                .label("Artifact actions")
                .help("Reload, move storage, share, or delete artifact")
                .on_press(|s: &mut AppState| s.toggle_more_popover())
                .build(k)
                .key("artifact-more")
        });
        row()
            .gap(4.0)
            .center_y()
            .children(send_batch)
            .children(queued_badge)
            .children(comments_btn)
            .children(share_btn)
            .children(edit_btn)
            .children(more_btn)
            .children((!narrow_header).then_some(expand))
            .child(close)
    };

    let left = row()
        .gap(6.0)
        .center_y()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child(icon(glyph::FILE, 14.0).color(c.icon_muted).a11y_hidden())
        .child(
            text(title.clone())
                .font(k.ty.ui_medium)
                .color(c.text_base)
                .truncate_fade()
                .shrink()
                .min_w(0.0),
        )
        .children(task_badge)
        .children(storage_label.map(|sub| {
            text(sub)
                .font(k.ty.small)
                .color(c.text_faint)
                .truncate_fade()
                .shrink()
                .min_w(0.0)
        }));
    let header = doc_header(left, right_controls, k);

    if let Some(edit) = &doc.edit {
        let deleted_banner = doc.deleted_while_editing.then(|| {
            col()
                .key("artifact-deleted-banner")
                .w_full()
                .gap(8.0)
                .child(
                    Callout::new()
                        .variant(CalloutVariant::Warning)
                        .title("Artifact was deleted")
                        .description(
                            "Your unsaved edits are still here. Copy them before closing.",
                        )
                        .build(k),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(
                            Button::new("Copy mine")
                                .control_size(ControlSize::Small)
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut AppState, tx: &mut Tx| s.copy_edit_draft(tx))
                                .build(k)
                                .key("artifact-deleted-copy"),
                        )
                        .child(
                            Button::new("Close")
                                .control_size(ControlSize::Small)
                                .variant(ButtonVariant::Ghost)
                                .on_press(|s: &mut AppState| s.close_doc())
                                .build(k)
                                .key("artifact-deleted-close"),
                        ),
                )
        });
        let missing_banner = (missing && !doc.deleted_while_editing).then(|| missing_file_banner(k));
        let err_banner = doc.error.as_ref().map(|err| {
            Callout::new()
                .variant(CalloutVariant::Warning)
                .title(format!("Couldn't refresh {title}"))
                .description(err.clone())
                .build(k)
                .key("artifact-edit-refresh-error")
        });
        let conflict_banner = edit.conflict().map(|(_, msg)| {
            col()
                .key("artifact-conflict-banner")
                .w_full()
                .gap(8.0)
                .child(
                    Callout::new()
                        .variant(CalloutVariant::Warning)
                        .title("Updated outside your editor")
                        .description(msg.to_owned())
                        .build(k),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(
                            Button::new("Load latest")
                                .control_size(ControlSize::Small)
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut AppState| s.accept_conflict_latest())
                                .build(k)
                                .key("artifact-conflict-load"),
                        )
                        .child(
                            Button::new("Copy mine")
                                .control_size(ControlSize::Small)
                                .variant(ButtonVariant::Ghost)
                                .on_press(|s: &mut AppState, tx: &mut Tx| s.copy_edit_draft(tx))
                                .build(k)
                                .key("artifact-conflict-copy"),
                        )
                        .child(
                            Button::new("Overwrite anyway")
                                .control_size(ControlSize::Small)
                                .variant(ButtonVariant::Danger)
                                .on_press(|s: &mut AppState| s.save_edit_artifact(true))
                                .build(k)
                                .key("artifact-conflict-overwrite"),
                        ),
                )
        });

        let title_input = TextInput::new(&edit.title)
            .label("Artifact title")
            .placeholder("Artifact title")
            .width(None)
            .on_edit(|s: &mut AppState| match &mut s.open_doc {
                Some(OpenDoc::Artifact(doc)) => match &mut doc.edit {
                    Some(e) => &mut e.title,
                    None => &mut s.draft,
                },
                _ => &mut s.draft,
            })
            .build(k)
            .key("artifact-title-input")
            .w_full();

        let body_editor = TextArea::new(&edit.body)
            .label("Artifact Markdown")
            .placeholder("Write Markdown…")
            .width(None)
            .rows(24)
            .return_inserts_newline(true)
            .on_edit(|s: &mut AppState| match &mut s.open_doc {
                Some(OpenDoc::Artifact(doc)) => match &mut doc.edit {
                    Some(e) => &mut e.body,
                    None => &mut s.draft,
                },
                _ => &mut s.draft,
            })
            .on_submit(|s: &mut AppState, _| s.save_edit_artifact(false))
            .build(k)
            .key(BODY_EDITOR_KEY)
            .w_full()
            .grow(1.0);

        let editor_body = col()
            .w_full()
            .max_w(diagrams::COLUMN_MAX_W)
            .gap(12.0)
            .on_focus_within_change(|s: &mut AppState, within, _| {
                if within {
                    s.mode = Mode::Insert;
                    s.set_doc_focus(Some(DocFocus::Edit));
                } else {
                    s.clear_doc_focus(DocFocus::Edit);
                }
            })
            .children(deleted_banner)
            .children(missing_banner)
            .children(err_banner)
            .children(conflict_banner)
            .child(title_input)
            .child(body_editor);

        return pane_shell(header, scroll_viewport(editor_body, k), k);
    }

    let room = DiagramRoom::new(
        cx.layout_with(VIEWPORT_KEY, |r| r[2] - 2.0 * DOC_PAD_X),
        0.0,
    );

    let body_content = match (&doc.snapshot, &doc.error, doc.loading) {
        (Some(snap), error, _) => {
            let copied_code = doc_copied_code(s);
            let shown_accent = s.shown_accent();
            let draft_anchor = doc.composer.as_ref().and_then(CommentComposer::anchor);
            let hl_sig = highlight_signature(&snap.comments, draft_anchor);
            let known_files = Rc::clone(&doc.known_files);
            let memo_key = format!("doc-artifact-{}", snap.summary.id);
            let has_math = rune_kit::math::may_have_math(snap.content.as_str());
            let math_ver = has_math.then(|| rune_kit::math::version(&memo_key));
            let version = (
                doc.load_gen,
                room,
                s.dark,
                shown_accent,
                copied_code,
                snap.missing_on_disk,
                hl_sig,
                math_ver,
            );
            let rendered = rune::memo(memo_key.clone(), version, || {
                let build = || {
                    let style = diagrams::markdown_style(k, room);
                    let look = transcript::link_look(k);
                    let highlights = highlights_for_comments(&snap.comments, draft_anchor, k);
                    let mut md = Markdown::new(snap.content.as_str())
                        .style(style.clone())
                        .highlights(highlights)
                        .on_link_tx(|s: &mut AppState, url: &str, tx: &mut Tx| {
                            s.open_doc_link(url, tx)
                        })
                        .link_style(move |_| Some(look.clone()))
                        .code_link(c.text_base, move |code| {
                            known_files.contains(code.trim()).then(|| code.to_owned())
                        });
                    if snap.missing_on_disk {
                        md = md.tasks_read_only();
                    } else {
                        md = md.on_task_tx(
                            |s: &mut AppState, _, offset: usize, checked: bool, tx: &mut Tx| {
                                s.toggle_artifact_task(offset, checked, tx.mods().shift);
                            },
                        );
                    }
                    md = transcript::with_code_copy(md, DOC_COPY_ID, 0, copied_code, k);
                    if snap.content.contains("mermaid") {
                        md = diagrams::framed(md, room, &style, k);
                    }
                    md.selectable(true)
                        .build(k)
                        .on_selection_change(|s: &mut AppState, ch: &SelectionChange, _| {
                            s.on_artifact_selection_change(ch);
                        })
                };
                if has_math {
                    rune_kit::math::collect(&memo_key, build)
                } else {
                    build()
                }
            });

            // Hit-test clicks on rendered comment highlights in wrapper-local coordinates so
            // scrolling never skews hit rects, picking the smallest-area match for nested quotes.
            let wrap_origin = cx.layout(MD_WRAP_KEY).map(|r| [r[0], r[1]]);
            let local_anchors: Vec<(String, [f32; 4])> = match wrap_origin {
                Some([wx, wy]) => snap
                    .comments
                    .iter()
                    .filter(|t| !t.resolved)
                    .filter_map(|t| {
                        let [hx, hy, hw, hh] = cx.layout(&highlight_key(&t.id))?;
                        Some((t.id.clone(), [hx - wx, hy - wy, hw, hh]))
                    })
                    .collect(),
                None => Vec::new(),
            };
            let mut wrapped = col().key(MD_WRAP_KEY).w_full().child(rendered);
            if !local_anchors.is_empty() {
                wrapped = wrapped.on_background_press(move |s: &mut AppState, tx: &mut Tx| {
                    if let Some(p) = tx.press_point()
                        && let Some((cid, _)) = local_anchors
                            .iter()
                            .filter(|(_, [x, y, w, h])| {
                                p.x >= *x && p.x <= *x + *w && p.y >= *y && p.y <= *y + *h
                            })
                            .min_by(|(_, a), (_, b)| (a[2] * a[3]).total_cmp(&(b[2] * b[3])))
                    {
                        s.focus_comment_from_highlight(cid, tx);
                    }
                });
            }

            let missing_banner = snap.missing_on_disk.then(|| missing_file_banner(k));
            let err_banner = error.as_ref().map(|err| {
                doc_error_box(
                    "artifact-refresh-error",
                    format!("Couldn't refresh {title}"),
                    err.clone(),
                    "artifact-refresh-retry",
                    None,
                    k,
                )
            });

            col()
                .w_full()
                .max_w(diagrams::COLUMN_MAX_W)
                .gap(14.0)
                .children(missing_banner)
                .children(err_banner)
                .child(wrapped)
        }
        (None, Some(error), false) => doc_error_box(
            "artifact-open-error",
            format!("Couldn't open {title}"),
            error.clone(),
            "artifact-error-reload",
            None,
            k,
        ),
        (None, _, _) => doc_loading(&title, k),
    };

    let body = if let Some(snap) = &doc.snapshot
        && comments_visible
    {
        if is_wide {
            row()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(scroll_viewport(body_content, k).min_w(0.0))
                .child(el().w(1.0).h_full().fill(c.border_weak).a11y_hidden())
                .child(artifact_comments::comments_panel(doc, snap, true, k))
        } else {
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(scroll_viewport(body_content, k))
                .child(artifact_comments::comments_panel(doc, snap, false, k))
        }
    } else {
        scroll_viewport(body_content, k)
    };

    pane_shell(header, body, k)
}

/// Renders artifact header popovers (Tailscale Serve sharing + `⋯` actions).
pub(crate) fn build_popovers(s: &AppState, cx: &Cx<AppState>, k: &Kit, layer: &mut Vec<El>) {
    let narrow = cx
        .layout_with(PANE_KEY, |r| r[2] > 0.0 && r[2] < NARROW_HEADER_WIDTH)
        .unwrap_or(false);
    build_share_popover(s, narrow, k, layer);
    build_more_popover(s, narrow, k, layer);
}

fn suggest_repo_path(title: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "plans/artifact.md".to_owned()
    } else {
        format!("plans/{slug}.md")
    }
}

/// Renders the Tailscale Serve share popover (showing error + Retry if setup failed).
fn build_share_popover(s: &AppState, narrow: bool, k: &Kit, layer: &mut Vec<El>) {
    let Some(doc) = s.open_artifact_doc() else {
        return;
    };
    if !doc.share_popover_open {
        return;
    }
    let Some(snap) = &doc.snapshot else {
        return;
    };
    let c = &k.c;
    let shared = snap.summary.shared;
    let include_comments = snap.share_include_comments;
    let share_url = snap.share_url.clone();
    let share_error = snap.share_error.clone();

    let status_row = shared.then(|| {
        if let Some(err) = share_error {
            col()
                .key("artifact-share-error")
                .w_full()
                .gap(6.0)
                .child(
                    Callout::new()
                        .variant(CalloutVariant::Warning)
                        .title("Tailscale Serve unavailable")
                        .description(err)
                        .build(k),
                )
                .child(
                    row().justify_end().child(
                        Button::new("Retry")
                            .control_size(ControlSize::Small)
                            .variant(ButtonVariant::Neutral)
                            .on_press(move |s: &mut AppState| {
                                s.set_artifact_sharing(true, include_comments);
                            })
                            .build(k)
                            .key("artifact-share-retry"),
                    ),
                )
        } else {
            let url_text = share_url
                .clone()
                .unwrap_or_else(|| "Waiting for Tailscale Serve…".to_owned());
            let copy = share_url.map(|u| {
                CopyButton::new(u)
                    .control_size(ControlSize::Small)
                    .help("Copy share link")
                    .build(k)
                    .key("artifact-share-copy")
            });
            col().w_full().child(
                row()
                    .w_full()
                    .px(8.0)
                    .py(6.0)
                    .gap(6.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .fill(c.layer_02)
                    .border(1.0, c.border_weak)
                    .child(
                        text(url_text)
                            .font(k.ty.mono)
                            .color(c.text_base)
                            .truncate()
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0),
                    )
                    .children(copy),
            )
        }
    });

    let body = col()
        .w_full()
        .gap(10.0)
        .child(
            Switch::new(shared)
                .label("Share on Tailnet")
                .description("Serve read-only HTML via Tailscale Serve (/a)")
                .on_toggle(move |s: &mut AppState| {
                    s.set_artifact_sharing(!shared, if shared { false } else { include_comments });
                })
                .build(k)
                .key("artifact-share-toggle"),
        )
        .child(
            Switch::new(include_comments)
                .label("Include comments")
                .description("Only sent comments; unsent drafts stay private")
                .disabled(!shared)
                .on_toggle(move |s: &mut AppState| {
                    s.set_artifact_sharing(true, !include_comments);
                })
                .build(k)
                .key("artifact-share-comments-toggle"),
        )
        .children(status_row);

    let anchor = if narrow { "artifact-more" } else { "artifact-share" };
    let _ = Popover::new("artifact-share-popover")
        .anchor_key(anchor)
        .placement(Placement::BottomEnd)
        .width(310.0)
        .open(true)
        .title("Share artifact")
        .on_close(|s: &mut AppState| s.close_share_popover())
        .child(body)
        .build(k, layer);
}

/// Renders the artifact management (`⋯`) popover: reload, narrow-header actions (Share/Expand),
/// move/detach storage (with overwrite recovery), and two-step delete/unlink.
fn build_more_popover(s: &AppState, narrow: bool, k: &Kit, layer: &mut Vec<El>) {
    let Some(doc) = s.open_artifact_doc() else {
        return;
    };
    if !doc.more_popover_open {
        return;
    }
    let Some(snap) = &doc.snapshot else {
        return;
    };
    let c = &k.c;

    let narrow_actions = narrow.then(|| {
        let shared = snap.summary.shared;
        col()
            .w_full()
            .gap(4.0)
            .child(
                Button::new(if shared {
                    "Manage Tailnet share…"
                } else {
                    "Share on Tailnet…"
                })
                .control_size(ControlSize::Small)
                .variant(ButtonVariant::Ghost)
                .leading(icon(glyph::EXTERNAL, 13.0).color(c.icon_muted).a11y_hidden())
                .on_press(|s: &mut AppState| s.toggle_share_popover())
                .build(k)
                .key("artifact-menu-share")
                .w_full(),
            )
            .child(
                Button::new(if s.doc_expanded {
                    "Split view (⌘⇧E)"
                } else {
                    "Full width (⌘⇧E)"
                })
                .control_size(ControlSize::Small)
                .variant(ButtonVariant::Ghost)
                .leading(
                    icon(
                        if s.doc_expanded {
                            glyph::COMPACT
                        } else {
                            glyph::EXPAND
                        },
                        13.0,
                    )
                    .color(c.icon_muted)
                    .a11y_hidden(),
                )
                .on_press(|s: &mut AppState| {
                    s.close_more_popover();
                    s.toggle_doc_expand();
                })
                .build(k)
                .key("artifact-menu-expand")
                .w_full(),
            )
    });

    let reload_btn = Button::new("Reload from disk")
        .control_size(ControlSize::Small)
        .variant(ButtonVariant::Ghost)
        .leading(icon(glyph::RESTORE, 13.0).color(c.icon_muted).a11y_hidden())
        .on_press(|s: &mut AppState| {
            s.close_more_popover();
            s.reload_doc();
        })
        .build(k)
        .key("artifact-menu-reload")
        .w_full();

    let storage_section = match &snap.summary.storage {
        ArtifactStorage::Global => {
            let empty = doc.move_repo_path.text.trim().is_empty() || doc.move_pending;
            let exists_err = doc
                .move_repo_error
                .as_deref()
                .is_some_and(|e| e.contains("already exists"));
            col()
                .w_full()
                .gap(6.0)
                .child(
                    text("Move into repo")
                        .font(k.ty.small_medium)
                        .color(c.text_muted),
                )
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(
                            TextInput::new(&doc.move_repo_path)
                                .label("Repo path")
                                .placeholder("plans/plan.md")
                                .width(None)
                                .on_edit(|s: &mut AppState| match &mut s.open_doc {
                                    Some(OpenDoc::Artifact(d)) => &mut d.move_repo_path,
                                    _ => &mut s.draft,
                                })
                                .on_submit(|s: &mut AppState, _| s.move_artifact_to_repo(false))
                                .build(k)
                                .key("artifact-menu-move-input")
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(
                            Button::new(if doc.move_pending { "Moving…" } else { "Move" })
                                .control_size(ControlSize::Small)
                                .variant(ButtonVariant::Neutral)
                                .disabled(empty)
                                .on_press(|s: &mut AppState| s.move_artifact_to_repo(false))
                                .build(k)
                                .key("artifact-menu-move-repo"),
                        ),
                )
                .children(doc.move_repo_error.as_ref().map(|err| {
                    col()
                        .key("artifact-menu-move-error")
                        .w_full()
                        .gap(6.0)
                        .child(
                            text(err.clone())
                                .font(k.ty.text_xsmall)
                                .color(c.danger.fg)
                                .wrap()
                                .w_full(),
                        )
                        .children(exists_err.then(|| {
                            row().justify_end().child(
                                Button::new("Replace existing")
                                    .control_size(ControlSize::Small)
                                    .variant(ButtonVariant::Danger)
                                    .on_press(|s: &mut AppState| s.move_artifact_to_repo(true))
                                    .build(k)
                                    .key("artifact-menu-move-overwrite"),
                            )
                        }))
                }))
        }
        ArtifactStorage::Repo { path } => {
            let full = Path::new(&snap.summary.workspace).join(path);
            col()
                .w_full()
                .gap(4.0)
                .child(
                    Button::new("Open in default app")
                        .control_size(ControlSize::Small)
                        .variant(ButtonVariant::Ghost)
                        .leading(icon(glyph::EXTERNAL, 13.0).color(c.icon_muted).a11y_hidden())
                        .on_press(move |s: &mut AppState, tx: &mut Tx| {
                            s.close_more_popover();
                            if let Err(err) = tx.open_path(&full) {
                                s.last_notice =
                                    Some(format!("Couldn't open {}: {err}", full.display()));
                            }
                        })
                        .build(k)
                        .key("artifact-menu-external")
                        .w_full(),
                )
                .child(
                    Button::new("Detach to global")
                        .control_size(ControlSize::Small)
                        .variant(ButtonVariant::Ghost)
                        .help("Stop syncing with the repo file; keep content & comments globally")
                        .on_press(|s: &mut AppState| s.detach_artifact_to_global())
                        .build(k)
                        .key("artifact-menu-detach")
                        .w_full(),
                )
        }
    };

    let delete_section = if doc.delete_confirm {
        let repo_path = match &snap.summary.storage {
            ArtifactStorage::Repo { path } => Some(path.clone()),
            ArtifactStorage::Global => None,
        };
        let delete_file = doc.delete_repo_file;
        let confirm_label = match (&repo_path, delete_file) {
            (Some(_), true) => "Delete file & artifact",
            (Some(_), false) => "Unlink artifact",
            (None, _) => "Delete artifact",
        };
        col()
            .w_full()
            .gap(8.0)
            .child(
                text(if repo_path.is_some() {
                    "Remove Armada metadata and comments?"
                } else {
                    "Permanently delete this artifact and its comments?"
                })
                .font(k.ty.small)
                .color(c.text_muted)
                .wrap()
                .w_full(),
            )
            .children(repo_path.map(|p| {
                Switch::new(delete_file)
                    .label("Also delete repo file")
                    .description(p)
                    .on_toggle(|s: &mut AppState| {
                        if let Some(d) = s.open_artifact_doc_mut() {
                            d.delete_repo_file = !d.delete_repo_file;
                        }
                    })
                    .build(k)
                    .key("artifact-menu-delete-file-toggle")
            }))
            .child(
                row()
                    .w_full()
                    .gap(6.0)
                    .justify_end()
                    .child(
                        Button::new("Cancel")
                            .control_size(ControlSize::Small)
                            .variant(ButtonVariant::Ghost)
                            .on_press(|s: &mut AppState| {
                                if let Some(d) = s.open_artifact_doc_mut() {
                                    d.delete_confirm = false;
                                    d.delete_repo_file = false;
                                }
                            })
                            .build(k)
                            .key("artifact-menu-delete-cancel"),
                    )
                    .child(
                        Button::new(confirm_label)
                            .control_size(ControlSize::Small)
                            .variant(ButtonVariant::Danger)
                            .on_press(|s: &mut AppState| s.delete_open_artifact())
                            .build(k)
                            .key("artifact-menu-delete-confirm"),
                    ),
            )
    } else {
        let label = match snap.summary.storage {
            ArtifactStorage::Repo { .. } => "Unlink / delete artifact…",
            ArtifactStorage::Global => "Delete artifact…",
        };
        col().w_full().child(
            Button::new(label)
                .control_size(ControlSize::Small)
                .variant(ButtonVariant::Ghost)
                .leading(icon(glyph::DELETE, 13.0).color(c.danger.fg).a11y_hidden())
                .on_press(|s: &mut AppState| {
                    if let Some(d) = s.open_artifact_doc_mut() {
                        d.delete_confirm = true;
                        d.delete_repo_file = false;
                    }
                })
                .build(k)
                .key("artifact-menu-delete")
                .w_full(),
        )
    };

    let body = col()
        .w_full()
        .gap(8.0)
        .on_focus_within_change(|s: &mut AppState, within, _| {
            if within {
                s.mode = Mode::Insert;
                s.set_doc_focus(Some(DocFocus::MoreMenu));
            } else {
                s.clear_doc_focus(DocFocus::MoreMenu);
            }
        })
        .children(narrow_actions)
        .child(reload_btn)
        .child(Divider::horizontal().build(k))
        .child(storage_section)
        .child(Divider::horizontal().build(k))
        .child(delete_section);

    let _ = Popover::new("artifact-more-popover")
        .anchor_key("artifact-more")
        .placement(Placement::BottomEnd)
        .width(290.0)
        .open(true)
        .title("Artifact")
        .on_close(|s: &mut AppState| s.close_more_popover())
        .child(body)
        .build(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_local_markdown_links_and_ignores_web_or_other_files() {
        assert!(is_markdown_link("plans/ARTIFACTS.md"));
        assert!(is_markdown_link("/Users/me/README.MD"));
        assert!(is_markdown_link("file:///tmp/notes.markdown#intro"));
        assert!(is_markdown_link("docs/spec.mdx:42:5"));
        assert!(!is_markdown_link("https://example.com/README.md"));
        assert!(!is_markdown_link("www.example.com/README.md"));
        assert!(!is_markdown_link("thread:0192-abc"));
        assert!(!is_markdown_link("crates/armadad/src/lib.rs:10"));
    }

    #[test]
    fn clean_path_normalizes_dot_segments_for_tracked_repo_matching() {
        assert_eq!(
            clean_path(Path::new("/work/armada/docs/../plans/./ARTIFACTS.md")),
            PathBuf::from("/work/armada/plans/ARTIFACTS.md")
        );
    }
}
