//! Right-hand document pane inside `main_pane`: renders both read-only previews of local
//! Markdown files (`.md`, `.markdown`, `.mdx`) and collaborative Armada artifacts with
//! interactive tasklists, raw Markdown editing, conflict resolution, comments, and sharing.
#![forbid(unsafe_code)]

use std::path::{Component, Path, PathBuf};

use armada_proto::links::local_link_candidates;
use armada_proto::{
    ArtifactSnapshot, ArtifactStorage, ArtifactSummary, ClientRequest, CommentAnchor,
    CommentAuthor, CommentMessage, CommentThread, TaskCounts, TaskState, is_markdown_path, new_id,
    unix_now,
};
use rune::{
    Cx, El, Key, KeyEvent, ScrollSpec, SelectionChange, TextEdit, Tx, col, el, icon, row, text,
};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, CalloutVariant, ControlSize, CopyButton,
    IconButton, IconButtonVariant, Kit, Markdown, Placement, Popover, Spinner, Switch, TextArea,
    TextInput,
};

use crate::artifact_comments::{
    self, CommentDraft, NEW_COMMENT_INPUT_KEY, RAIL_MIN_WIDTH, highlight_signature,
    highlights_for_comments, map_selection_to_anchor,
};
use crate::diagrams::{self, DiagramRoom};
use crate::{AppState, Mode, glyph, transcript};

/// Default horizontal split ratio between thread (left) and document pane (right).
pub(crate) const DEFAULT_SPLIT_RATIO: f32 = 0.48;
/// Horizontal padding inside the document pane's scrollable viewport.
const DOC_PAD_X: f32 = 28.0;
/// Key of the document pane root (measured for responsive comment rail vs drawer).
const PANE_KEY: &str = "doc-pane";
/// Key of the document pane's scroll viewport (measured for Mermaid diagram widths and pill bounds).
pub(crate) const VIEWPORT_KEY: &str = "doc-viewer";
/// Key of the artifact raw Markdown body editor input.
const BODY_EDITOR_INPUT_KEY: &str = "artifact-body-editor/input";
/// Synthetic message id for code-block copy checkmarks inside the document viewer.
const DOC_COPY_ID: &str = "__doc_viewer__";

/// What the right-hand document pane currently displays.
pub(crate) enum OpenDoc {
    MarkdownFile(MarkdownDoc),
    Artifact(Box<ArtifactDoc>),
}

/// Unsaved editor or comment drafts stashed per artifact ID when the user closes or switches away.
pub(crate) struct SavedArtifactDraft {
    pub(crate) editing: bool,
    pub(crate) draft_title: TextEdit,
    pub(crate) draft_body: TextEdit,
    pub(crate) composing: Option<CommentDraft>,
    pub(crate) replying_to: Option<String>,
    pub(crate) reply_draft: TextEdit,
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
    /// Globally unique generation counter bumped only when body/missing state changes.
    pub(crate) load_gen: u64,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    /// True when editing raw Markdown source instead of rendered preview.
    pub(crate) editing: bool,
    /// True while an `UpdateArtifact` request is in flight; editor stays open until confirmed.
    pub(crate) saving: bool,
    pub(crate) draft_title: TextEdit,
    pub(crate) draft_body: TextEdit,
    /// Latest server snapshot + reason when a conflict occurred while the editor has unsaved text.
    pub(crate) conflict: Option<(ArtifactSnapshot, String)>,
    /// Settled selection mapped to source ranges (captured on `!dragging`).
    pub(crate) pending_selection: Option<CommentAnchor>,
    /// Active new-comment composer card (quoted selection or document comment).
    pub(crate) composing: Option<CommentDraft>,
    /// Highlighted comment thread ID (clicking a card scrolls to its anchor).
    pub(crate) active_comment: Option<String>,
    /// Comment thread currently showing an inline reply composer.
    pub(crate) replying_to: Option<String>,
    pub(crate) reply_draft: TextEdit,
    /// Set while `ReplyArtifactComment` is in flight; cleared when echoed or on error.
    pub(crate) pending_reply_msg_id: Option<String>,
    /// Explicit user override for comments visibility (`None` = auto).
    pub(crate) comments_open: Option<bool>,
    /// Whether resolved comments are shown in the comments panel.
    pub(crate) show_resolved: bool,
    /// Whether the Tailscale Serve share popover is open.
    pub(crate) share_popover_open: bool,
}

impl ArtifactDoc {
    pub(crate) fn new(
        id: String,
        snapshot: Option<ArtifactSnapshot>,
        loading: bool,
        load_gen: u64,
    ) -> Self {
        let (draft_title, draft_body) = match &snapshot {
            Some(s) => (
                TextEdit::new(&s.summary.title),
                TextEdit::new(&s.content).with_return_inserts_newline(true),
            ),
            None => (
                TextEdit::new(""),
                TextEdit::new("").with_return_inserts_newline(true),
            ),
        };
        Self {
            id,
            snapshot,
            load_gen,
            loading,
            error: None,
            editing: false,
            saving: false,
            draft_title,
            draft_body,
            conflict: None,
            pending_selection: None,
            composing: None,
            active_comment: None,
            replying_to: None,
            reply_draft: TextEdit::new("").with_return_inserts_newline(true),
            pending_reply_msg_id: None,
            comments_open: None,
            show_resolved: false,
            share_popover_open: false,
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        let Some(snap) = &self.snapshot else {
            return !self.draft_body.text.is_empty() || !self.draft_title.text.is_empty();
        };
        self.draft_title.text.trim() != snap.summary.title || self.draft_body.text != snap.content
    }

    fn has_unsaved_work(&self) -> bool {
        (self.editing && self.is_dirty())
            || self
                .composing
                .as_ref()
                .is_some_and(|d| !d.body.text.trim().is_empty())
            || (self.replying_to.is_some() && !self.reply_draft.text.trim().is_empty())
    }

    fn sync_drafts_from(&mut self, snap: &ArtifactSnapshot) {
        self.draft_title = TextEdit::new(&snap.summary.title);
        self.draft_body = TextEdit::new(&snap.content).with_return_inserts_newline(true);
    }

    fn take_saved_draft(&mut self) -> Option<SavedArtifactDraft> {
        if !self.has_unsaved_work() {
            return None;
        }
        let mut composing = self.composing.take().filter(|d| !d.body.text.trim().is_empty());
        if let Some(d) = &mut composing {
            d.pending_comment_id = None;
        }
        let has_reply = self.replying_to.is_some() && !self.reply_draft.text.trim().is_empty();
        Some(SavedArtifactDraft {
            editing: self.editing && self.is_dirty(),
            draft_title: std::mem::replace(&mut self.draft_title, TextEdit::new("")),
            draft_body: std::mem::replace(
                &mut self.draft_body,
                TextEdit::new("").with_return_inserts_newline(true),
            ),
            composing,
            replying_to: has_reply.then(|| self.replying_to.take()).flatten(),
            reply_draft: if has_reply {
                std::mem::replace(
                    &mut self.reply_draft,
                    TextEdit::new("").with_return_inserts_newline(true),
                )
            } else {
                TextEdit::new("").with_return_inserts_newline(true)
            },
        })
    }

    fn restore_saved_draft(&mut self, saved: SavedArtifactDraft) {
        if saved.editing {
            self.editing = true;
            self.draft_title = saved.draft_title;
            self.draft_body = saved.draft_body;
        }
        if let Some(c) = saved.composing {
            self.composing = Some(c);
            self.comments_open = Some(true);
        }
        if let Some(r) = saved.replying_to {
            self.replying_to = Some(r);
            self.reply_draft = saved.reply_draft;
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
    /// Returns a globally monotonic generation number so reopened documents never reuse stale memos.
    pub(crate) fn next_doc_gen(&mut self) -> u64 {
        self.doc_gen = self.doc_gen.wrapping_add(1).max(1);
        self.doc_gen
    }

    /// The currently open artifact's ID, if the document pane is showing an artifact.
    pub(crate) fn open_artifact_id(&self) -> Option<&str> {
        match &self.open_doc {
            Some(OpenDoc::Artifact(doc)) => Some(doc.id.as_str()),
            _ => None,
        }
    }

    /// Whether the document pane is currently in raw Markdown edit mode.
    pub(crate) fn editing_artifact(&self) -> bool {
        matches!(&self.open_doc, Some(OpenDoc::Artifact(doc)) if doc.editing)
    }

    /// Stashes any unsaved editor or comment drafts from the open artifact and unsubscribes from
    /// `armadad` when leaving `prev`.
    fn leave_open_artifact(&mut self, next_id: Option<&str>) {
        if let Some(OpenDoc::Artifact(prev)) = &mut self.open_doc
            && next_id != Some(prev.id.as_str())
        {
            if let Some(saved) = prev.take_saved_draft() {
                self.artifact_drafts.insert(prev.id.clone(), saved);
            } else {
                self.artifact_drafts.remove(&prev.id);
            }
            if let Some(tx) = &self.cmd_tx {
                let _ = tx.send(ClientRequest::CloseArtifact {
                    artifact_id: prev.id.clone(),
                });
            }
        }
    }

    /// Opens artifact `id` in the right-hand document pane, subscribing to live updates and
    /// restoring any stashed unsaved editor or comment draft.
    pub(crate) fn open_artifact(&mut self, id: &str) {
        if let Some(OpenDoc::Artifact(doc)) = &self.open_doc
            && doc.id == id
            && (doc.snapshot.is_some() || doc.loading)
        {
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
        existing: Option<(String, u64)>,
    ) {
        self.leave_open_artifact(None);
        let (content, load_gen) = match existing {
            Some((text, rev)) => (Some(text), rev),
            None => (None, self.next_doc_gen()),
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
                let existing = doc.content.map(|c| (c, doc.load_gen));
                self.request_markdown(doc.base, path_str, doc.path, doc.history, existing);
            }
            Some(OpenDoc::Artifact(mut doc)) => {
                doc.loading = true;
                let _ = tx.send(ClientRequest::GetArtifact {
                    artifact_id: doc.id.clone(),
                });
                self.open_doc = Some(OpenDoc::Artifact(doc));
            }
            None => {}
        }
    }

    /// Clears in-flight loading/saving state when the daemon connection drops, keeping drafts intact.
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
                doc.saving = false;
                if let Some(c) = &mut doc.composing {
                    c.pending_comment_id = None;
                }
                doc.pending_reply_msg_id = None;
                if doc.snapshot.is_none() {
                    doc.error = Some("Disconnected from armadad (reconnecting…)".into());
                }
            }
            _ => {}
        }
    }

    /// Clears in-flight save or comment submission flags on a daemon error without losing drafts.
    pub(crate) fn on_daemon_error_doc(&mut self) {
        if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
            doc.saving = false;
            if let Some(c) = &mut doc.composing {
                c.pending_comment_id = None;
            }
            doc.pending_reply_msg_id = None;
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

    /// Handles `ServerEvent::MarkdownFileLoaded`; returns whether visible state changed.
    pub(crate) fn markdown_file_loaded(
        &mut self,
        requested: String,
        path: Option<String>,
        content: Option<String>,
        error: Option<String>,
    ) -> bool {
        let next_gen = self.next_doc_gen();
        let Some(OpenDoc::MarkdownFile(doc)) = &mut self.open_doc else {
            return false;
        };
        if doc.requested != requested {
            return false;
        }
        doc.loading = false;
        if let Some(resolved) = path {
            doc.path = PathBuf::from(resolved);
        }
        if let Some(text) = content {
            if doc.content.as_deref() != Some(text.as_str()) {
                doc.load_gen = next_gen;
                doc.content = Some(text);
            }
            doc.error = None;
        } else {
            doc.error = Some(error.unwrap_or_else(|| "Couldn't read Markdown file".into()));
        }
        true
    }

    /// Shared handler for `ArtifactLoaded`, `ArtifactUpdated`, and `ArtifactConflict`:
    /// - Never overwrites a dirty editor draft (even when comments or sharing change).
    /// - Closes raw edit mode ONLY when an in-flight `saving` request is confirmed.
    /// - Clears pending comment/reply drafts ONLY once the server echoes their IDs.
    /// - Bumps `load_gen` ONLY when `content` or `missing_on_disk` actually changed.
    fn apply_artifact_snapshot(
        &mut self,
        snap: ArtifactSnapshot,
        conflict_msg: Option<String>,
    ) -> bool {
        self.upsert_artifact_summary(snap.summary.clone());
        let next_gen = self.next_doc_gen();
        let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc else {
            return true;
        };
        if doc.id != snap.summary.id {
            return true;
        }
        doc.loading = false;

        // Clear any pending new-comment or reply draft once the daemon echoes its ID back.
        if let Some(draft) = &doc.composing
            && let Some(cid) = &draft.pending_comment_id
            && snap.comments.iter().any(|c| &c.id == cid)
        {
            doc.active_comment = Some(cid.clone());
            doc.composing = None;
        }
        if let Some(mid) = &doc.pending_reply_msg_id
            && snap
                .comments
                .iter()
                .any(|c| c.messages.iter().any(|m| &m.id == mid))
        {
            doc.replying_to = None;
            doc.reply_draft = TextEdit::new("").with_return_inserts_newline(true);
            doc.pending_reply_msg_id = None;
        }

        let prev_rev = doc.snapshot.as_ref().map(|s| s.summary.revision);
        let body_changed = doc.snapshot.as_ref().is_none_or(|cur| {
            cur.content != snap.content || cur.missing_on_disk != snap.missing_on_disk
        });
        let rev_changed = prev_rev.is_some_and(|r| r != snap.summary.revision);

        // Case 1: Explicit conflict (e.g. stale UpdateArtifact or ToggleArtifactTask).
        if let Some(msg) = conflict_msg {
            doc.saving = false;
            if doc.editing {
                doc.conflict = Some((snap, msg));
            } else {
                if body_changed {
                    doc.load_gen = next_gen;
                }
                doc.sync_drafts_from(&snap);
                doc.snapshot = Some(snap);
                self.last_notice = Some(msg);
            }
            return true;
        }

        // Case 2: In-flight save confirmed by a matching update.
        if doc.saving
            && (snap.content == doc.draft_body.text
                && snap.summary.title == doc.draft_title.text.trim())
        {
            doc.saving = false;
            doc.editing = false;
            doc.conflict = None;
            doc.error = None;
            if body_changed {
                doc.load_gen = next_gen;
            }
            doc.sync_drafts_from(&snap);
            doc.snapshot = Some(snap);
            return true;
        }

        // Case 3: User has unsaved edits in raw mode — NEVER overwrite their draft!
        if doc.editing && doc.is_dirty() {
            if rev_changed {
                doc.saving = false;
                doc.conflict = Some((
                    snap,
                    "This artifact changed while you were editing.".into(),
                ));
            } else {
                // Non-body update (comments, sharing, etc.): keep snapshot fresh without
                // disturbing the dirty title/body editor.
                if body_changed {
                    doc.load_gen = next_gen;
                }
                doc.snapshot = Some(snap);
                doc.error = None;
            }
            return true;
        }

        // Case 4: Preview mode or clean editor.
        if body_changed {
            doc.load_gen = next_gen;
        }
        doc.sync_drafts_from(&snap);
        doc.snapshot = Some(snap);
        doc.error = None;
        doc.conflict = None;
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
                let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc else {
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

    /// Handles `ServerEvent::ArtifactUpdated`; returns whether visible state changed.
    pub(crate) fn artifact_updated(&mut self, artifact: ArtifactSnapshot) -> bool {
        self.apply_artifact_snapshot(artifact, None)
    }

    /// Handles `ServerEvent::ArtifactConflict`; returns whether visible state changed.
    pub(crate) fn artifact_conflict(
        &mut self,
        artifact: ArtifactSnapshot,
        message: String,
    ) -> bool {
        self.apply_artifact_snapshot(artifact, Some(message))
    }

    /// Handles `ServerEvent::ArtifactDeleted`; returns whether visible state changed.
    pub(crate) fn artifact_deleted(&mut self, artifact_id: &str) -> bool {
        self.artifact_drafts.remove(artifact_id);
        let before = self.artifacts.len();
        self.artifacts.retain(|a| a.id != artifact_id);
        let closed = if self.open_artifact_id() == Some(artifact_id) {
            self.open_doc = None;
            self.doc_expanded = false;
            self.last_notice = Some("Artifact was deleted".into());
            true
        } else {
            false
        };
        closed || self.artifacts.len() != before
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
        let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc else {
            return false;
        };
        let Some(snap) = &mut doc.snapshot else {
            return false;
        };
        mutate(snap);
        if bump_body_gen {
            doc.load_gen = next_gen;
        }
        let updated = snap.clone();
        self.demo_artifacts
            .insert(updated.summary.id.clone(), updated.clone());
        self.upsert_artifact_summary(updated.summary);
        true
    }

    /// Toggles a task checkbox at `marker_offset` inside the open artifact.
    pub(crate) fn toggle_artifact_task(&mut self, marker_offset: usize, checked: bool) {
        let (artifact_id, base_revision, expected, next) = {
            let Some(OpenDoc::Artifact(doc)) = &self.open_doc else {
                return;
            };
            let Some(snap) = &doc.snapshot else {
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
            let next = if checked {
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
        let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc else {
            return;
        };
        let Some(snap) = doc.snapshot.clone() else {
            return;
        };
        if snap.missing_on_disk {
            return;
        }
        doc.sync_drafts_from(&snap);
        doc.conflict = None;
        doc.saving = false;
        doc.editing = true;
        self.mode = Mode::Insert;
        if let Some(tx) = tx {
            tx.focus(BODY_EDITOR_INPUT_KEY, false);
        }
    }

    /// Cancels raw Markdown editing and restores preview mode.
    pub(crate) fn cancel_edit_artifact(&mut self) {
        let next_gen = self.next_doc_gen();
        let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc else {
            return;
        };
        if let Some((latest, _)) = doc.conflict.take() {
            doc.sync_drafts_from(&latest);
            doc.snapshot = Some(latest);
            doc.load_gen = next_gen;
        } else if let Some(snap) = doc.snapshot.clone() {
            doc.sync_drafts_from(&snap);
        }
        doc.saving = false;
        doc.editing = false;
    }

    /// Saves the raw Markdown editor draft. Keeps the editor open in `saving` state until the
    /// daemon confirms the update so conflicts or errors never lose the user's draft.
    pub(crate) fn save_edit_artifact(&mut self, force_latest: bool) {
        let (artifact_id, base_revision, title, content) = {
            let Some(OpenDoc::Artifact(doc)) = &self.open_doc else {
                return;
            };
            if doc.saving || (!force_latest && doc.conflict.is_some()) {
                return;
            }
            let Some(snap) = &doc.snapshot else {
                return;
            };
            let base_revision = if force_latest {
                doc.conflict
                    .as_ref()
                    .map_or(snap.summary.revision, |(latest, _)| latest.summary.revision)
            } else {
                snap.summary.revision
            };
            let title_trimmed = doc.draft_title.text.trim().to_owned();
            let title = (!title_trimmed.is_empty() && title_trimmed != snap.summary.title)
                .then_some(title_trimmed);
            (
                snap.summary.id.clone(),
                base_revision,
                title,
                doc.draft_body.text.clone(),
            )
        };

        if let Some(tx) = &self.cmd_tx {
            if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
                doc.saving = true;
                if force_latest {
                    doc.conflict = None;
                }
            }
            let _ = tx.send(ClientRequest::UpdateArtifact {
                artifact_id,
                base_revision,
                title,
                content,
            });
        } else if self.mutate_demo_artifact(true, |snap| {
            if let Some(t) = title {
                snap.summary.title = t;
            }
            snap.content = content;
            snap.summary.revision += 1;
        }) && let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc
        {
            doc.editing = false;
            doc.saving = false;
            doc.conflict = None;
        }
    }

    /// Discards local edits in favor of the latest conflicting server snapshot.
    pub(crate) fn accept_conflict_latest(&mut self) {
        let next_gen = self.next_doc_gen();
        let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc else {
            return;
        };
        if let Some((latest, _)) = doc.conflict.take() {
            doc.sync_drafts_from(&latest);
            doc.snapshot = Some(latest);
            doc.load_gen = next_gen;
            doc.saving = false;
        }
    }

    /// Recreates a missing repo-backed artifact file on disk from its cached copy.
    pub(crate) fn recreate_artifact_file(&mut self) {
        let Some(OpenDoc::Artifact(doc)) = &self.open_doc else {
            return;
        };
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::RecreateArtifactFile {
                artifact_id: doc.id.clone(),
            });
        } else {
            self.last_notice = Some("Not connected to armadad".into());
        }
    }

    /// Detaches a repo-backed artifact to global storage.
    pub(crate) fn detach_artifact_to_global(&mut self) {
        let Some(OpenDoc::Artifact(doc)) = &self.open_doc else {
            return;
        };
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::SetArtifactStorage {
                artifact_id: doc.id.clone(),
                storage: ArtifactStorage::Global,
                overwrite: false,
            });
        } else {
            self.last_notice = Some("Not connected to armadad".into());
        }
    }

    /// Snapshots a settled text selection inside the artifact document into a mapped source anchor.
    pub(crate) fn on_artifact_selection_change(&mut self, change: &SelectionChange) {
        if change.dragging() {
            return;
        }
        let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc else {
            return;
        };
        if doc.editing {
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

    fn begin_comment(&mut self, anchor: CommentAnchor, tx: &mut Tx) {
        let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc else {
            return;
        };
        if let Some(existing) = &doc.composing
            && !existing.body.text.trim().is_empty()
        {
            doc.comments_open = Some(true);
            self.mode = Mode::Insert;
            tx.focus(NEW_COMMENT_INPUT_KEY, false);
            self.last_notice = Some("Finish or cancel the open comment draft first".into());
            return;
        }
        let mut body = TextEdit::new("").with_return_inserts_newline(true);
        body.focused = true;
        doc.composing = Some(CommentDraft {
            anchor,
            body,
            pending_comment_id: None,
        });
        doc.comments_open = Some(true);
        self.mode = Mode::Insert;
        tx.focus(NEW_COMMENT_INPUT_KEY, false);
    }

    /// Starts composing an inline comment anchored to the current snapshotted selection.
    pub(crate) fn begin_selection_comment(&mut self, tx: &mut Tx) {
        let anchor = match &mut self.open_doc {
            Some(OpenDoc::Artifact(doc)) => doc.pending_selection.take(),
            _ => None,
        };
        if let Some(anchor) = anchor {
            self.begin_comment(anchor, tx);
        }
    }

    /// Starts composing a document-level comment on the open artifact.
    pub(crate) fn begin_document_comment(&mut self, tx: &mut Tx) {
        self.begin_comment(CommentAnchor::Document, tx);
    }

    pub(crate) fn cancel_new_comment(&mut self) {
        if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
            doc.composing = None;
        }
    }

    fn detached_target_thread(&self) -> Option<String> {
        let detached = match &self.open_doc {
            Some(OpenDoc::Artifact(doc)) => doc
                .snapshot
                .as_ref()
                .is_some_and(|s| s.summary.thread_id.is_none()),
            _ => false,
        };
        detached
            .then(|| self.current_thread().map(|t| t.id.clone()))
            .flatten()
    }

    /// Saves the active new-comment draft, keeping it in place until the daemon echoes it back
    /// (so a rejected or disconnected submit never loses the user's text).
    pub(crate) fn submit_new_comment(&mut self, send_now: bool) {
        let target_thread_id = send_now
            .then(|| self.detached_target_thread())
            .flatten();
        let (artifact_id, anchor, body) = {
            let Some(OpenDoc::Artifact(doc)) = &self.open_doc else {
                return;
            };
            let Some(draft) = &doc.composing else {
                return;
            };
            if draft.pending_comment_id.is_some() {
                return;
            }
            let body = draft.body.text.trim().to_owned();
            if body.is_empty() {
                return;
            }
            (doc.id.clone(), draft.anchor.clone(), body)
        };
        let comment_id = new_id();
        let message_id = new_id();

        if let Some(tx) = &self.cmd_tx {
            if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc
                && let Some(draft) = &mut doc.composing
            {
                draft.pending_comment_id = Some(comment_id.clone());
            }
            let _ = tx.send(ClientRequest::AddArtifactComment {
                artifact_id,
                comment_id,
                message_id,
                anchor,
                body,
                send_now,
                target_thread_id,
            });
        } else if self.mutate_demo_artifact(false, |snap| {
            let now = unix_now();
            snap.comments.push(CommentThread {
                id: comment_id.clone(),
                anchor,
                messages: vec![CommentMessage {
                    id: message_id,
                    author: CommentAuthor::User,
                    body,
                    created_at: now,
                    dispatched_at: send_now.then_some(now),
                }],
                resolved: false,
                created_at: now,
            });
            recompute_demo_comment_counts(snap);
        }) && let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc
        {
            doc.active_comment = Some(comment_id);
            doc.composing = None;
        }
    }

    pub(crate) fn select_artifact_comment(&mut self, comment_id: &str) {
        if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
            doc.active_comment = Some(comment_id.to_owned());
        }
    }

    pub(crate) fn start_reply_comment(&mut self, comment_id: &str, tx: &mut Tx) {
        let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc else {
            return;
        };
        if let Some(existing_id) = &doc.replying_to
            && existing_id != comment_id
            && !doc.reply_draft.text.trim().is_empty()
        {
            let key = format!("artifact-reply-input-{existing_id}/input");
            self.mode = Mode::Insert;
            tx.focus(key, false);
            self.last_notice = Some("Finish or cancel the open reply draft first".into());
            return;
        }
        doc.replying_to = Some(comment_id.to_owned());
        doc.reply_draft = TextEdit::new("").with_return_inserts_newline(true);
        doc.reply_draft.focused = true;
        doc.pending_reply_msg_id = None;
        doc.active_comment = Some(comment_id.to_owned());
        self.mode = Mode::Insert;
        tx.focus(format!("artifact-reply-input-{comment_id}/input"), false);
    }

    pub(crate) fn cancel_reply_comment(&mut self) {
        if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
            doc.replying_to = None;
            doc.pending_reply_msg_id = None;
            doc.reply_draft = TextEdit::new("").with_return_inserts_newline(true);
        }
    }

    pub(crate) fn submit_reply_comment(&mut self, send_now: bool) {
        let target_thread_id = send_now
            .then(|| self.detached_target_thread())
            .flatten();
        let (artifact_id, comment_id, body) = {
            let Some(OpenDoc::Artifact(doc)) = &self.open_doc else {
                return;
            };
            if doc.pending_reply_msg_id.is_some() {
                return;
            }
            let Some(comment_id) = doc.replying_to.clone() else {
                return;
            };
            let body = doc.reply_draft.text.trim().to_owned();
            if body.is_empty() {
                return;
            }
            (doc.id.clone(), comment_id, body)
        };
        let message_id = new_id();

        if let Some(tx) = &self.cmd_tx {
            if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
                doc.pending_reply_msg_id = Some(message_id.clone());
            }
            let _ = tx.send(ClientRequest::ReplyArtifactComment {
                artifact_id,
                comment_id,
                message_id,
                body,
                send_now,
                target_thread_id,
            });
        } else if self.mutate_demo_artifact(false, |snap| {
            let now = unix_now();
            if let Some(thread) = snap.comments.iter_mut().find(|c| c.id == comment_id) {
                thread.messages.push(CommentMessage {
                    id: message_id,
                    author: CommentAuthor::User,
                    body,
                    created_at: now,
                    dispatched_at: send_now.then_some(now),
                });
            }
            recompute_demo_comment_counts(snap);
        }) && let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc
        {
            doc.replying_to = None;
            doc.reply_draft = TextEdit::new("").with_return_inserts_newline(true);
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
            let cid = comment_id.to_owned();
            self.mutate_demo_artifact(false, |snap| {
                if let Some(thread) = snap.comments.iter_mut().find(|c| c.id == cid) {
                    thread.resolved = resolved;
                }
                recompute_demo_comment_counts(snap);
            });
        }
    }

    /// Dispatches all unsent user comment messages on the open artifact to its owning thread (or
    /// the current thread if detached).
    pub(crate) fn send_artifact_comments_batch(&mut self) {
        let target_thread_id = self.detached_target_thread();
        let Some(artifact_id) = self.open_artifact_id().map(str::to_owned) else {
            return;
        };
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ClientRequest::SendArtifactComments {
                artifact_id,
                message_ids: Vec::new(),
                target_thread_id,
            });
        } else {
            self.mutate_demo_artifact(false, |snap| {
                let now = unix_now();
                for thread in &mut snap.comments {
                    if thread.resolved {
                        continue;
                    }
                    for msg in &mut thread.messages {
                        if msg.is_unsent() {
                            msg.dispatched_at = Some(now);
                        }
                    }
                }
                recompute_demo_comment_counts(snap);
            });
        }
    }

    pub(crate) fn toggle_comments_drawer(&mut self, currently_visible: bool) {
        if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
            doc.comments_open = Some(!currently_visible);
        }
    }

    pub(crate) fn toggle_show_resolved_comments(&mut self) {
        if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
            doc.show_resolved = !doc.show_resolved;
        }
    }

    pub(crate) fn toggle_share_popover(&mut self) {
        if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
            doc.share_popover_open = !doc.share_popover_open;
        }
    }

    pub(crate) fn close_share_popover(&mut self) {
        if let Some(OpenDoc::Artifact(doc)) = &mut self.open_doc {
            doc.share_popover_open = false;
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
        "Show thread"
    } else {
        "Expand full width"
    })
    .help(if expanded {
        "Show thread (⌘⇧E)"
    } else {
        "Expand full width (⌘⇧E)"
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
        .help(if expanded { "Close (Esc)" } else { "Close" })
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
            let memo_key = format!("doc-md-{}", doc.path.display());
            let version = (
                doc.load_gen,
                room,
                s.dark,
                shown_accent,
                copied_code,
                workspace.as_deref(),
            );
            let rendered = rune::memo(memo_key, version, || {
                let doc_dir = doc.path.parent().map(Path::to_path_buf);
                let ws_dir = workspace.clone().map(PathBuf::from);
                let style = diagrams::markdown_style(k, room);
                let look = transcript::link_look(k);
                let mut md = Markdown::new(content.as_str())
                    .style(style.clone())
                    .tasks_read_only()
                    .on_link_tx(|s: &mut AppState, url: &str, tx: &mut Tx| s.open_doc_link(url, tx))
                    .link_style(move |_| Some(look.clone()))
                    .code_link(c.text_base, move |code| {
                        (transcript::names_file(doc_dir.as_deref(), code)
                            || transcript::names_file(ws_dir.as_deref(), code))
                        .then(|| code.to_owned())
                    });
                md = transcript::with_code_copy(md, DOC_COPY_ID, 0, copied_code, k);
                if content.contains("mermaid") {
                    md = diagrams::framed(md, room, &style, k);
                }
                md.selectable(true).build(k)
            });

            let reload_banner = error.as_ref().map(|err| {
                col()
                    .key("doc-reload-error")
                    .w_full()
                    .gap(8.0)
                    .child(
                        Callout::new()
                            .variant(CalloutVariant::Warning)
                            .title(format!("Couldn't reload {title}"))
                            .description(err.clone())
                            .build(k),
                    )
                    .child(
                        row().gap(8.0).child(
                            Button::new("Retry")
                                .control_size(ControlSize::Small)
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut AppState| s.reload_doc())
                                .build(k)
                                .key("doc-reload-retry"),
                        ),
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
            col()
                .w_full()
                .max_w(diagrams::COLUMN_MAX_W)
                .gap(12.0)
                .child(
                    Callout::new()
                        .variant(CalloutVariant::Warning)
                        .title(format!("Couldn't open {title}"))
                        .description(error.clone())
                        .build(k),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(
                            Button::new("Reload")
                                .control_size(ControlSize::Small)
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut AppState| s.reload_doc())
                                .build(k)
                                .key("doc-error-reload"),
                        )
                        .child(
                            Button::new("Open externally")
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
                                .key("doc-error-external"),
                        ),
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
    // Keep the artifact title readable on narrower splits by hiding the path subtitle below 540 pt.
    let storage_label = (pane_w >= 540.0)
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
        doc.composing.is_some()
            || doc
                .comments_open
                .unwrap_or(is_wide && !snap.comments.is_empty())
    });

    let right_controls = if doc.editing {
        row()
            .gap(4.0)
            .center_y()
            .child(
                Button::new("Cancel")
                    .control_size(ControlSize::Small)
                    .variant(ButtonVariant::Ghost)
                    .disabled(doc.saving)
                    .on_press(|s: &mut AppState| s.cancel_edit_artifact())
                    .build(k)
                    .key("artifact-edit-cancel"),
            )
            .child(
                Button::new(if doc.saving { "Saving…" } else { "Save" })
                    .control_size(ControlSize::Small)
                    .variant(ButtonVariant::Contrast)
                    .disabled(doc.saving || doc.conflict.is_some())
                    .help("Save changes (⌘S)")
                    .on_press(|s: &mut AppState| s.save_edit_artifact(false))
                    .build(k)
                    .key("artifact-edit-save"),
            )
            .child(expand)
            .child(close)
    } else {
        let unsent = summary.map_or(0, |a| a.unsent_messages);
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
        let share_btn = doc.snapshot.is_some().then(|| {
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
                .help("Edit Markdown source")
                .on_press(|s: &mut AppState, tx: &mut Tx| s.start_edit_artifact(Some(tx)))
                .build(k)
                .key("artifact-edit")
        });
        row()
            .gap(4.0)
            .center_y()
            .children(send_batch)
            .children(comments_btn)
            .children(share_btn)
            .children(edit_btn)
            .child(expand)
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

    if doc.editing {
        let err_banner = doc.error.as_ref().map(|err| {
            Callout::new()
                .variant(CalloutVariant::Warning)
                .title(format!("Couldn't refresh {title}"))
                .description(err.clone())
                .build(k)
                .key("artifact-edit-refresh-error")
        });
        let conflict_banner = doc.conflict.as_ref().map(|(_, msg)| {
            col()
                .key("artifact-conflict-banner")
                .w_full()
                .gap(8.0)
                .child(
                    Callout::new()
                        .variant(CalloutVariant::Warning)
                        .title("Updated outside your editor")
                        .description(msg.clone())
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
                            Button::new("Overwrite anyway")
                                .control_size(ControlSize::Small)
                                .variant(ButtonVariant::Danger)
                                .on_press(|s: &mut AppState| s.save_edit_artifact(true))
                                .build(k)
                                .key("artifact-conflict-overwrite"),
                        ),
                )
        });

        let title_input = TextInput::new(&doc.draft_title)
            .label("Artifact title")
            .placeholder("Artifact title")
            .width(None)
            .on_edit(|s: &mut AppState| match &mut s.open_doc {
                Some(OpenDoc::Artifact(doc)) => &mut doc.draft_title,
                _ => &mut s.draft,
            })
            .on_key_preview(|s: &mut AppState, ev: &KeyEvent, _| {
                if ev.key == Key::Escape {
                    s.cancel_edit_artifact();
                    return true;
                }
                false
            })
            .build(k)
            .key("artifact-title-input")
            .w_full();

        let body_editor = TextArea::new(&doc.draft_body)
            .label("Artifact Markdown")
            .placeholder("Write Markdown…")
            .width(None)
            .rows(24)
            .return_inserts_newline(true)
            .on_edit(|s: &mut AppState| match &mut s.open_doc {
                Some(OpenDoc::Artifact(doc)) => &mut doc.draft_body,
                _ => &mut s.draft,
            })
            .on_submit(|s: &mut AppState, _| s.save_edit_artifact(false))
            .on_key_preview(|s: &mut AppState, ev: &KeyEvent, _| {
                if ev.key == Key::Escape {
                    s.cancel_edit_artifact();
                    return true;
                }
                false
            })
            .build(k)
            .key("artifact-body-editor")
            .w_full()
            .grow(1.0);

        let editor_body = col()
            .w_full()
            .max_w(diagrams::COLUMN_MAX_W)
            .gap(12.0)
            .on_focus_within_change(|s: &mut AppState, within, _| {
                if within {
                    s.mode = Mode::Insert;
                }
            })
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
            let draft_anchor = doc.composing.as_ref().map(|d| &d.anchor);
            let hl_sig = highlight_signature(
                &snap.comments,
                draft_anchor,
                doc.active_comment.as_deref(),
            );
            let memo_key = format!("doc-artifact-{}", snap.summary.id);
            let version = (
                doc.load_gen,
                room,
                s.dark,
                shown_accent,
                copied_code,
                snap.missing_on_disk,
                hl_sig,
            );
            let rendered = rune::memo(memo_key, version, || {
                let ws_dir = PathBuf::from(&snap.summary.workspace);
                let doc_dir = match &snap.summary.storage {
                    ArtifactStorage::Repo { path } => ws_dir
                        .join(path)
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| ws_dir.clone()),
                    ArtifactStorage::Global => ws_dir.clone(),
                };
                let style = diagrams::markdown_style(k, room);
                let look = transcript::link_look(k);
                let highlights = highlights_for_comments(
                    &snap.comments,
                    draft_anchor,
                    doc.active_comment.as_deref(),
                    k,
                );
                let mut md = Markdown::new(snap.content.as_str())
                    .style(style.clone())
                    .highlights(highlights)
                    .on_link_tx(|s: &mut AppState, url: &str, tx: &mut Tx| s.open_doc_link(url, tx))
                    .link_style(move |_| Some(look.clone()))
                    .code_link(c.text_base, move |code| {
                        (transcript::names_file(Some(doc_dir.as_path()), code)
                            || transcript::names_file(Some(ws_dir.as_path()), code))
                        .then(|| code.to_owned())
                    });
                if snap.missing_on_disk {
                    md = md.tasks_read_only();
                } else {
                    md = md.on_task(|s: &mut AppState, _, offset: usize, checked: bool| {
                        s.toggle_artifact_task(offset, checked);
                    });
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
            });

            let missing_banner = snap.missing_on_disk.then(|| {
                col()
                    .key("artifact-missing-banner")
                    .w_full()
                    .gap(8.0)
                    .child(
                        Callout::new()
                            .variant(CalloutVariant::Warning)
                            .title("Repo file missing on disk")
                            .description(
                                "Showing the last cached copy. Edits and task toggles are paused \
                                 until the file is restored or detached.",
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
            });

            let err_banner = error.as_ref().map(|err| {
                Callout::new()
                    .variant(CalloutVariant::Warning)
                    .title(format!("Couldn't refresh {title}"))
                    .description(err.clone())
                    .build(k)
                    .key("artifact-refresh-error")
            });

            col()
                .w_full()
                .max_w(diagrams::COLUMN_MAX_W)
                .gap(14.0)
                .children(missing_banner)
                .children(err_banner)
                .child(rendered)
        }
        (None, Some(error), false) => col()
            .w_full()
            .max_w(diagrams::COLUMN_MAX_W)
            .gap(12.0)
            .child(
                Callout::new()
                    .variant(CalloutVariant::Warning)
                    .title(format!("Couldn't open {title}"))
                    .description(error.clone())
                    .build(k),
            )
            .child(
                row().gap(8.0).child(
                    Button::new("Reload")
                        .control_size(ControlSize::Small)
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut AppState| s.reload_doc())
                        .build(k)
                        .key("artifact-error-reload"),
                ),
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

/// Renders the Tailscale Serve share popover anchored to the artifact header's Share button.
pub(crate) fn build_share_popover(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let Some(OpenDoc::Artifact(doc)) = &s.open_doc else {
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

    let url_row = shared.then(|| {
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
            .children(copy)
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
        .children(url_row);

    let _ = Popover::new("artifact-share-popover")
        .anchor_key("artifact-share")
        .placement(Placement::BottomEnd)
        .width(310.0)
        .open(true)
        .title("Share artifact")
        .on_close(|s: &mut AppState| s.close_share_popover())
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
