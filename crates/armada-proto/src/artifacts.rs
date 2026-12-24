//! Wire types for Armada Markdown artifacts: storage modes, 3-state tasklists,
//! source-anchored Notion-style comment threads, and per-message review batching.

use std::ops::Range;

use serde::{Deserialize, Serialize};

/// Largest artifact body accepted or read from disk, in bytes (512 KiB).
pub const MAX_ARTIFACT_BYTES: usize = 512 * 1024;
/// Largest single comment message body, in bytes (16 KiB).
pub const MAX_COMMENT_BYTES: usize = 16 * 1024;
/// Longest artifact title, in chars.
pub const ARTIFACT_TITLE_LIMIT: usize = 120;

/// One of the three GFM task checkbox states supported by Rune's Markdown renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// `- [ ]`
    Open,
    /// `- [~]`
    Active,
    /// `- [x]`
    Done,
}

impl TaskState {
    /// The 3-byte Markdown checkbox marker.
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Open => "[ ]",
            Self::Active => "[~]",
            Self::Done => "[x]",
        }
    }

    /// Parses a 3-byte Markdown checkbox marker (`[ ]`, `[~]`, `[x]`, `[X]`).
    pub fn from_marker(marker: &str) -> Option<Self> {
        match marker {
            "[ ]" => Some(Self::Open),
            "[~]" => Some(Self::Active),
            "[x]" | "[X]" => Some(Self::Done),
            _ => None,
        }
    }
}

/// Summary of tasklist items inside an artifact's Markdown body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskCounts {
    pub total: u32,
    pub done: u32,
    pub active: u32,
}

/// Where an artifact's canonical Markdown body lives. Metadata and comments always stay
/// under `$ARMADA_HOME/artifacts/<id>/meta.json`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArtifactStorage {
    /// Stored canonically at `$ARMADA_HOME/artifacts/<id>/body.md`. Keeps `git status` clean.
    Global,
    /// Stored canonically at `<workspace>/<path>`.
    Repo { path: String },
}

/// Lightweight artifact metadata carried in `StateSnapshot` and broadcast updates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSummary {
    pub id: String,
    /// Owning thread, or `None` once that thread has been closed (detached to workspace level).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// Canonical workspace path this artifact belongs to.
    pub workspace: String,
    pub title: String,
    pub storage: ArtifactStorage,
    /// Monotonic revision bumped on every body or external-disk change.
    pub revision: u64,
    #[serde(default)]
    pub tasks: TaskCounts,
    /// Number of unresolved comment threads.
    #[serde(default)]
    pub open_comments: u32,
    /// Number of sendable unsent user comment messages across unresolved threads (excludes
    /// messages already waiting in a queued prompt).
    #[serde(default)]
    pub unsent_messages: u32,
    /// Number of unsent user comment messages currently waiting in a queued/steering prompt.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub queued_messages: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    /// Last modification time, in Unix seconds.
    pub updated_at: u64,
}

/// Full artifact state sent to subscribed viewers (`ArtifactLoaded` / `ArtifactUpdated`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSnapshot {
    pub summary: ArtifactSummary,
    pub content: String,
    /// True for a `Repo` artifact whose file is missing on disk (e.g. after switching branches);
    /// `content` then holds the last cached copy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missing_on_disk: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comments: Vec<CommentThread>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub share_include_comments: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// One raw Markdown slice inside an inline comment anchor. Storing each segment's own text
/// keeps partial re-anchoring self-consistent across repeated edits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSegment {
    pub range: Range<usize>,
    pub text: String,
}

/// Where a comment thread attaches to an artifact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommentAnchor {
    /// Document-level comment not bound to a specific text range.
    Document,
    /// Inline comment anchored in raw Markdown source coordinates so it survives formatting
    /// markers (`**bold**`) and re-anchors cleanly across edits.
    Quote {
        /// Rendered excerpt shown in the comment card and detached fallback.
        display_quote: String,
        /// Ordered, non-overlapping UTF-8 source segments in `body.md`.
        segments: Vec<SourceSegment>,
        /// Up to ~32 chars of raw Markdown immediately before the first segment.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        source_prefix: String,
        /// Up to ~32 chars of raw Markdown immediately after the last segment.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        source_suffix: String,
        /// True when the anchored text was deleted and could not be re-matched.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        detached: bool,
    },
}

/// Who authored a comment message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommentAuthor {
    User,
    Agent { thread_id: String },
}

/// One message inside an artifact comment thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentMessage {
    pub id: String,
    pub author: CommentAuthor,
    pub body: String,
    /// When the message was created, in Unix seconds.
    pub created_at: u64,
    /// When the message was sent to the thread (`None` while held in the review batch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_at: Option<u64>,
}

impl CommentMessage {
    /// Whether this is a user message waiting in the review batch.
    pub fn is_unsent(&self) -> bool {
        matches!(self.author, CommentAuthor::User) && self.dispatched_at.is_none()
    }
}

/// A comment thread attached to an artifact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentThread {
    pub id: String,
    pub anchor: CommentAnchor,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolved: bool,
    pub messages: Vec<CommentMessage>,
    pub created_at: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_markers_round_trip() {
        for state in [TaskState::Open, TaskState::Active, TaskState::Done] {
            assert_eq!(TaskState::from_marker(state.marker()), Some(state));
        }
        assert_eq!(TaskState::from_marker("[X]"), Some(TaskState::Done));
        assert_eq!(TaskState::from_marker("[-]"), None);
    }

    #[test]
    fn unsent_only_counts_undispatched_user_messages() {
        let user_unsent = CommentMessage {
            id: "m1".into(),
            author: CommentAuthor::User,
            body: "tighten this".into(),
            created_at: 10,
            dispatched_at: None,
        };
        let user_sent = CommentMessage {
            dispatched_at: Some(12),
            ..user_unsent.clone()
        };
        let agent = CommentMessage {
            id: "m2".into(),
            author: CommentAuthor::Agent {
                thread_id: "t1".into(),
            },
            body: "done".into(),
            created_at: 15,
            dispatched_at: None,
        };
        assert!(user_unsent.is_unsent());
        assert!(!user_sent.is_unsent());
        assert!(!agent.is_unsent());
    }
}
