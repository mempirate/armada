//! Durable Markdown artifact store under `$ARMADA_HOME/artifacts/<id>/`.
//!
//! Each artifact keeps its metadata (`meta.json`: ownership, storage mode, revision, content
//! hash, task counts, comments) and either its canonical `body.md` (`Global`) or a cached copy
//! alongside `<workspace>/<path>` (`Repo`). Every write re-hashes disk first, writes through a
//! unique temp file preserving symlinks and permissions, and refuses to recreate missing repo
//! files implicitly.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use armada_proto::links::artifact_link;
use armada_proto::{
    ARTIFACT_TITLE_LIMIT, ArtifactSnapshot, ArtifactStorage, ArtifactSummary, CommentAnchor,
    CommentAuthor, CommentMessage, CommentThread, MAX_ARTIFACT_BYTES, MAX_COMMENT_BYTES,
    SourceSegment, TaskCounts, TaskState, is_id, is_markdown_path, new_id, unix_now,
};
use rune_markdown::{Event, Options, Parser, Tag};
use serde::{Deserialize, Serialize};

/// Error returned only by revision-guarded mutations (`update` and `toggle_task`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpdateError {
    /// Stale `base_revision` or mismatched task marker; carries the latest snapshot so the
    /// client can show a non-destructive conflict banner.
    Conflict {
        snapshot: Box<ArtifactSnapshot>,
        message: String,
    },
    /// Validation, missing file, or filesystem failure.
    Failed(String),
}

impl From<String> for UpdateError {
    fn from(msg: String) -> Self {
        Self::Failed(msg)
    }
}

/// On-disk metadata persisted in `$ARMADA_HOME/artifacts/<id>/meta.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ArtifactMeta {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
    workspace: String,
    title: String,
    storage: ArtifactStorage,
    revision: u64,
    content_hash: String,
    #[serde(default)]
    tasks: TaskCounts,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    comments: Vec<CommentThread>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    share_token: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    share_include_comments: bool,
    created_at: u64,
    updated_at: u64,
}

impl ArtifactMeta {
    fn summary(&self) -> ArtifactSummary {
        self.summary_with_queued(&std::collections::HashSet::new(), false)
    }

    fn summary_with_queued(
        &self,
        pending_in_queue: &std::collections::HashSet<String>,
        agent_visible_only: bool,
    ) -> ArtifactSummary {
        let mut open_comments = 0u32;
        let mut unsent_messages = 0u32;
        let mut queued_messages = 0u32;
        for thread in &self.comments {
            if thread.resolved {
                continue;
            }
            if !agent_visible_only || thread.messages.iter().any(|m| !m.is_unsent()) {
                open_comments += 1;
            }
            for msg in thread.messages.iter().filter(|m| m.is_unsent()) {
                if pending_in_queue.contains(&msg.id) {
                    queued_messages += 1;
                } else {
                    unsent_messages += 1;
                }
            }
        }
        ArtifactSummary {
            id: self.id.clone(),
            thread_id: self.thread_id.clone(),
            workspace: self.workspace.clone(),
            title: self.title.clone(),
            storage: self.storage.clone(),
            revision: self.revision,
            tasks: self.tasks,
            open_comments,
            unsent_messages,
            queued_messages,
            shared: self.share_token.is_some(),
            updated_at: self.updated_at,
        }
    }

    fn snapshot(&self, content: String, missing_on_disk: bool) -> ArtifactSnapshot {
        ArtifactSnapshot {
            summary: self.summary(),
            content,
            missing_on_disk,
            comments: self.comments.clone(),
            share_url: None,
            share_error: None,
            share_include_comments: self.share_include_comments,
        }
    }
}

struct Entry {
    meta: ArtifactMeta,
    missing_on_disk: bool,
    /// Canonical file identity for `Repo` artifacts, kept so index removal stays exact even
    /// if the file or symlink is later removed.
    repo_key: Option<PathBuf>,
}

/// One unsent comment message selected for dispatch to a thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DispatchItem {
    pub(crate) comment_id: String,
    pub(crate) message_id: String,
    pub(crate) excerpt: Option<String>,
    pub(crate) body: String,
}

/// Manages all Markdown artifacts stored under `$ARMADA_HOME/artifacts`.
pub(crate) struct ArtifactStore {
    dir: PathBuf,
    entries: BTreeMap<String, Entry>,
    /// Maps canonical file path -> artifact id, enforcing one artifact per physical file
    /// (covering symlinks and case-insensitive filesystems like macOS APFS).
    repo_index: HashMap<PathBuf, String>,
}

impl ArtifactStore {
    /// Loads existing artifacts from `dir`; a missing directory starts empty.
    pub(crate) fn load(dir: PathBuf) -> Self {
        let mut store = Self {
            dir,
            entries: BTreeMap::new(),
            repo_index: HashMap::new(),
        };
        let Ok(read_dir) = std::fs::read_dir(&store.dir) else {
            return store;
        };
        for item in read_dir.flatten() {
            let meta_path = item.path().join("meta.json");
            let Ok(bytes) = std::fs::read(&meta_path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_slice::<ArtifactMeta>(&bytes) else {
                eprintln!(
                    "armadad: skipping corrupt artifact metadata {}",
                    meta_path.display()
                );
                continue;
            };
            if !is_id(&meta.id) {
                continue;
            }
            let repo_key = match &meta.storage {
                ArtifactStorage::Global => None,
                ArtifactStorage::Repo { path } => {
                    let ws = canonical_workspace(Path::new(&meta.workspace));
                    let key = canonical_file_key(&ws.join(path));
                    store.repo_index.insert(key.clone(), meta.id.clone());
                    Some(key)
                }
            };
            store.entries.insert(
                meta.id.clone(),
                Entry {
                    meta,
                    missing_on_disk: false,
                    repo_key,
                },
            );
        }
        store
    }

    /// Lightweight summaries of all known artifacts, ordered by UUIDv7 creation time.
    pub(crate) fn summaries_with_queued(
        &self,
        pending_in_queue: &std::collections::HashSet<String>,
    ) -> Vec<ArtifactSummary> {
        self.entries
            .values()
            .map(|e| e.meta.summary_with_queued(pending_in_queue, false))
            .collect()
    }

    /// Summaries for agent tools (`list_artifacts`): `open_comments` counts only unresolved
    /// threads that contain at least one non-unsent message visible to the agent.
    pub(crate) fn agent_summaries(&self) -> Vec<ArtifactSummary> {
        let empty = std::collections::HashSet::new();
        self.entries
            .values()
            .map(|e| e.meta.summary_with_queued(&empty, true))
            .collect()
    }

    /// Current summary of `id`, subtracting messages currently queued for delivery.
    pub(crate) fn summary_with_queued(
        &self,
        id: &str,
        pending_in_queue: &std::collections::HashSet<String>,
    ) -> Option<ArtifactSummary> {
        self.entries
            .get(id)
            .map(|e| e.meta.summary_with_queued(pending_in_queue, false))
    }

    #[cfg(test)]
    pub(crate) fn summaries(&self) -> Vec<ArtifactSummary> {
        self.entries.values().map(|e| e.meta.summary()).collect()
    }

    #[cfg(test)]
    pub(crate) fn summary(&self, id: &str) -> Option<ArtifactSummary> {
        self.entries.get(id).map(|e| e.meta.summary())
    }

    /// Looks up a tracked repo artifact by canonical physical file path (covering symlinks
    /// and case-insensitive filesystems).
    pub(crate) fn find_by_canonical_path(&self, path: &Path) -> Option<String> {
        let key = canonical_file_key(path);
        self.repo_index.get(&key).cloned()
    }

    /// Looks up a repo-backed artifact by workspace-relative `path`.
    pub(crate) fn find_by_path(&self, workspace: &Path, rel_path: &str) -> Result<Option<String>, String> {
        let ws = canonical_workspace(workspace);
        let (_, full) = validate_repo_path(&ws, rel_path)?;
        let key = canonical_file_key(&full);
        Ok(self.repo_index.get(&key).cloned())
    }

    /// Owning thread of `id`, if any.
    pub(crate) fn owner_thread(&self, id: &str) -> Option<&str> {
        self.entries
            .get(id)
            .and_then(|e| e.meta.thread_id.as_deref())
    }

    /// Active share token of `id`, if read-only sharing is enabled.
    pub(crate) fn share_token(&self, id: &str) -> Option<&str> {
        self.entries
            .get(id)
            .and_then(|e| e.meta.share_token.as_deref())
    }

    /// Validates `id`, revalidates disk, clones metadata, applies `f`, persists to disk FIRST,
    /// and only then commits the updated metadata in memory. Prevents partial in-memory mutations
    /// when a disk save fails.
    fn mutate_meta<R>(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut ArtifactMeta, &str) -> Result<R, String>,
    ) -> Result<(ArtifactSnapshot, R), String> {
        validate_id(id, "artifact_id")?;
        let (doc_body, _) = self.revalidate(id)?;
        let (mut next_meta, missing) = {
            let entry = self
                .entries
                .get(id)
                .ok_or_else(|| "Artifact not found".to_owned())?;
            (entry.meta.clone(), entry.missing_on_disk)
        };
        let out = f(&mut next_meta, &doc_body)?;
        self.persist_meta(&next_meta)?;
        let snapshot = next_meta.snapshot(doc_body, missing);
        if let Some(entry) = self.entries.get_mut(id) {
            entry.meta = next_meta;
        }
        Ok((snapshot, out))
    }

    /// Enables, updates, or revokes read-only sharing on `id`. Returns
    /// `(snapshot, revoked_token, active_token)`.
    ///
    /// When revoking (`enabled == false`), clears the share token from memory FIRST (without
    /// needing to read `body.md`) so even if disk persistence fails, a revoked token can never
    /// be republished by a later edit.
    pub(crate) fn set_sharing(
        &mut self,
        id: &str,
        enabled: bool,
        include_comments: bool,
    ) -> Result<(ArtifactSnapshot, Option<String>, Option<String>), String> {
        if !enabled {
            validate_id(id, "artifact_id")?;
            let (revoked, meta, missing) = {
                let entry = self
                    .entries
                    .get_mut(id)
                    .ok_or_else(|| "Artifact not found".to_owned())?;
                let old = entry.meta.share_token.take();
                entry.meta.share_include_comments = false;
                entry.meta.updated_at = unix_now();
                (old, entry.meta.clone(), entry.missing_on_disk)
            };
            self.persist_meta(&meta)?;
            let body = std::fs::read_to_string(self.cache_body_path(id)).unwrap_or_default();
            return Ok((meta.snapshot(body, missing), revoked, None));
        }
        let (snapshot, active) = self.mutate_meta(id, |meta, _| {
            let token = meta.share_token.clone().unwrap_or_else(|| {
                format!(
                    "{}{}",
                    armada_proto::new_id().replace('-', ""),
                    armada_proto::new_id().replace('-', "")
                )
            });
            meta.share_token = Some(token.clone());
            meta.share_include_comments = include_comments;
            meta.updated_at = unix_now();
            Ok(Some(token))
        })?;
        Ok((snapshot, None, active))
    }

    /// Returns `(token, snapshot, include_comments)` for every currently shared artifact, so
    /// `ShareHub` can warm its HTTP cache on daemon startup.
    pub(crate) fn shared_snapshots(&mut self) -> Vec<(String, ArtifactSnapshot, bool)> {
        let shared_ids: Vec<(String, String, bool)> = self
            .entries
            .iter()
            .filter_map(|(id, e)| {
                let tok = e.meta.share_token.clone()?;
                Some((id.clone(), tok, e.meta.share_include_comments))
            })
            .collect();
        let mut out = Vec::with_capacity(shared_ids.len());
        for (id, tok, include_comments) in shared_ids {
            if let Ok((snap, _)) = self.get(&id) {
                out.push((tok, snap, include_comments));
            }
        }
        out
    }

    /// Revalidates `id` against disk and returns `(snapshot, changed)`.
    pub(crate) fn get(&mut self, id: &str) -> Result<(ArtifactSnapshot, bool), String> {
        validate_id(id, "artifact_id")?;
        let (content, changed) = self.revalidate(id)?;
        let entry = self
            .entries
            .get(id)
            .ok_or_else(|| "Artifact not found".to_owned())?;
        Ok((entry.meta.snapshot(content, entry.missing_on_disk), changed))
    }

    /// Revalidates every `Repo` artifact belonging to `workspace`; returns snapshots for those
    /// that changed on disk (or transitioned missing/present).
    pub(crate) fn refresh_workspace(&mut self, workspace: &Path) -> Vec<ArtifactSnapshot> {
        let ws = canonical_workspace(workspace);
        let ids: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| {
                matches!(e.meta.storage, ArtifactStorage::Repo { .. })
                    && canonical_workspace(Path::new(&e.meta.workspace)) == ws
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut updated = Vec::new();
        for id in ids {
            if let Ok((snapshot, true)) = self.get(&id) {
                updated.push(snapshot);
            }
        }
        updated
    }

    /// Creates a new artifact bound to `thread_id` in `workspace`.
    ///
    /// For `ArtifactStorage::Repo { path }`, if the file already exists on disk, `attach_existing`
    /// must be true to track it without overwriting; otherwise creation fails.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create(
        &mut self,
        id: String,
        thread_id: String,
        workspace: &Path,
        title: &str,
        content: String,
        storage: ArtifactStorage,
        attach_existing: bool,
    ) -> Result<ArtifactSnapshot, String> {
        validate_id(&id, "artifact id")?;
        if self.entries.contains_key(&id) {
            return Err(format!("Artifact {id} already exists"));
        }
        let title = normalize_artifact_title(title)?;
        let ws_canon = canonical_workspace(workspace);
        let ws_str = ws_canon.display().to_string();

        let (storage, body, repo_key) = match storage {
            ArtifactStorage::Global => {
                validate_body(&content)?;
                (ArtifactStorage::Global, content, None)
            }
            ArtifactStorage::Repo { path } => {
                let (norm, full) = validate_repo_path(&ws_canon, &path)?;
                let key = canonical_file_key(&full);
                if let Some(existing) = self.repo_index.get(&key) {
                    return Err(format!("{norm} is already tracked by artifact {existing}"));
                }
                let body = if full.exists() {
                    if !attach_existing {
                        return Err(format!(
                            "{norm} already exists; attach to it or pick a new path"
                        ));
                    }
                    read_utf8_file(&full, &norm)?
                } else {
                    if attach_existing {
                        return Err(format!(
                            "{norm} does not exist; pass `content` without `attach: true` to create a new file"
                        ));
                    }
                    validate_body(&content)?;
                    write_repo_file(&full, &content)?;
                    content
                };
                // Recompute canonical key after creating the file so case/symlink identity is exact.
                let key = canonical_file_key(&full);
                (ArtifactStorage::Repo { path: norm }, body, Some(key))
            }
        };

        let now = unix_now();
        let meta = ArtifactMeta {
            id: id.clone(),
            thread_id: Some(thread_id),
            workspace: ws_str,
            title,
            storage,
            revision: 1,
            content_hash: content_hash(body.as_bytes()),
            tasks: count_tasks(&body),
            comments: Vec::new(),
            share_token: None,
            share_include_comments: false,
            created_at: now,
            updated_at: now,
        };
        self.persist_meta_and_cache(&meta, &body)?;
        if let Some(key) = &repo_key {
            self.repo_index.insert(key.clone(), id.clone());
        }
        let snapshot = meta.snapshot(body, false);
        self.entries.insert(
            id,
            Entry {
                meta,
                missing_on_disk: false,
                repo_key,
            },
        );
        Ok(snapshot)
    }

    /// Shared pre-write check for `update` and `toggle_task`: validates ID, revalidates disk,
    /// refuses writes while `missing_on_disk`, and enforces `base_revision`.
    fn prepare_write(&mut self, id: &str, base_revision: u64) -> Result<String, UpdateError> {
        validate_id(id, "artifact_id")?;
        let (body, _) = self.revalidate(id)?;
        let entry = self
            .entries
            .get(id)
            .ok_or_else(|| UpdateError::Failed("Artifact not found".into()))?;
        if entry.missing_on_disk {
            return Err(UpdateError::Failed(
                "Repo file is missing on the current branch; recreate it or detach to global first"
                    .into(),
            ));
        }
        if entry.meta.revision != base_revision {
            return Err(UpdateError::Conflict {
                snapshot: Box::new(entry.meta.snapshot(body, false)),
                message: format!(
                    "Artifact changed (expected revision {base_revision}, current is {})",
                    entry.meta.revision
                ),
            });
        }
        Ok(body)
    }

    /// Replaces `id`'s body (and optionally title), revalidating disk first and guarding on
    /// `base_revision`. Refuses writes while a `Repo` artifact's file is missing on disk.
    pub(crate) fn update(
        &mut self,
        id: &str,
        base_revision: u64,
        title: Option<&str>,
        content: String,
    ) -> Result<ArtifactSnapshot, UpdateError> {
        validate_body(&content)?;
        let new_title = match title {
            Some(t) => Some(normalize_artifact_title(t)?),
            None => None,
        };
        let _ = self.prepare_write(id, base_revision)?;
        self.write_body_and_bump(id, new_title, content)
            .map_err(UpdateError::Failed)
    }

    /// Atomically toggles one GFM task checkbox at `marker_offset`, verifying `base_revision`
    /// and that the 3 bytes at `marker_offset` match `expected`. Refuses while `missing_on_disk`.
    pub(crate) fn toggle_task(
        &mut self,
        id: &str,
        base_revision: u64,
        marker_offset: usize,
        expected: TaskState,
        next: TaskState,
    ) -> Result<ArtifactSnapshot, UpdateError> {
        let mut body = self.prepare_write(id, base_revision)?;
        let end = marker_offset.saturating_add(3);
        let found = body
            .get(marker_offset..end)
            .and_then(TaskState::from_marker);
        if found != Some(expected) {
            let entry = self
                .entries
                .get(id)
                .ok_or_else(|| UpdateError::Failed("Artifact not found".into()))?;
            return Err(UpdateError::Conflict {
                snapshot: Box::new(entry.meta.snapshot(body, false)),
                message: "Task checkbox no longer matches expected state at that offset".into(),
            });
        }
        body.replace_range(marker_offset..end, next.marker());
        self.write_body_and_bump(id, None, body)
            .map_err(UpdateError::Failed)
    }

    /// Explicitly recreates a missing `Repo` artifact file on disk from its last cached body.
    pub(crate) fn recreate_file(&mut self, id: &str) -> Result<ArtifactSnapshot, String> {
        validate_id(id, "artifact_id")?;
        let (body, _) = self.revalidate(id)?;
        let (ws_canon, path, missing) = {
            let entry = self
                .entries
                .get(id)
                .ok_or_else(|| "Artifact not found".to_owned())?;
            let ArtifactStorage::Repo { path } = &entry.meta.storage else {
                return Err("Only repo-backed artifacts can be recreated on disk".into());
            };
            (
                canonical_workspace(Path::new(&entry.meta.workspace)),
                path.clone(),
                entry.missing_on_disk,
            )
        };
        if !missing {
            let entry = self.entries.get(id).expect("checked");
            return Ok(entry.meta.snapshot(body, false));
        }
        let (_, full) = validate_repo_path(&ws_canon, &path)?;
        write_repo_file(&full, &body)?;
        let new_key = canonical_file_key(&full);
        let mut next_meta = self.entries.get(id).expect("checked").meta.clone();
        next_meta.updated_at = unix_now();
        self.persist_meta(&next_meta)?;
        let entry = self.entries.get_mut(id).expect("checked");
        if let Some(old_key) = entry.repo_key.replace(new_key.clone()) {
            self.repo_index.remove(&old_key);
        }
        self.repo_index.insert(new_key, id.to_owned());
        entry.missing_on_disk = false;
        entry.meta = next_meta.clone();
        Ok(next_meta.snapshot(body, false))
    }

    /// Moves `id` between `Global` and `Repo { path }` without changing its ID or comments.
    pub(crate) fn set_storage(
        &mut self,
        id: &str,
        storage: ArtifactStorage,
        overwrite: bool,
    ) -> Result<ArtifactSnapshot, String> {
        validate_id(id, "artifact_id")?;
        let (body, _) = self.revalidate(id)?;
        let (ws_canon, old_storage, old_key, mut next_meta) = {
            let entry = self
                .entries
                .get(id)
                .ok_or_else(|| "Artifact not found".to_owned())?;
            (
                canonical_workspace(Path::new(&entry.meta.workspace)),
                entry.meta.storage.clone(),
                entry.repo_key.clone(),
                entry.meta.clone(),
            )
        };
        if old_storage == storage {
            let entry = self.entries.get(id).expect("checked");
            return Ok(entry.meta.snapshot(body, entry.missing_on_disk));
        }

        let (new_storage, new_key) = match storage {
            ArtifactStorage::Global => (ArtifactStorage::Global, None),
            ArtifactStorage::Repo { path } => {
                let (norm, full) = validate_repo_path(&ws_canon, &path)?;
                let key = canonical_file_key(&full);
                if let Some(existing) = self.repo_index.get(&key)
                    && existing != id
                {
                    return Err(format!("{norm} is already tracked by artifact {existing}"));
                }
                if full.exists() && !overwrite {
                    return Err(format!(
                        "{norm} already exists on disk (set overwrite to replace it)"
                    ));
                }
                write_repo_file(&full, &body)?;
                let key = canonical_file_key(&full);
                (ArtifactStorage::Repo { path: norm }, Some(key))
            }
        };

        next_meta.storage = new_storage;
        next_meta.updated_at = unix_now();
        self.persist_meta_and_cache(&next_meta, &body)?;

        if let Some(old_key) = old_key {
            self.repo_index.remove(&old_key);
        }
        if let Some(key) = &new_key {
            self.repo_index.insert(key.clone(), id.to_owned());
        }
        let entry = self.entries.get_mut(id).expect("checked");
        entry.meta = next_meta.clone();
        entry.missing_on_disk = false;
        entry.repo_key = new_key;
        Ok(next_meta.snapshot(body, false))
    }

    /// Deletes an artifact's metadata (and global body) on disk BEFORE mutating in-memory state.
    /// For `Repo` artifacts, removes the git file only when `delete_file` is explicitly true.
    pub(crate) fn delete(&mut self, id: &str, delete_file: bool) -> Result<(), String> {
        validate_id(id, "artifact_id")?;
        let (storage, workspace) = {
            let entry = self
                .entries
                .get(id)
                .ok_or_else(|| "Artifact not found".to_owned())?;
            (entry.meta.storage.clone(), entry.meta.workspace.clone())
        };

        // Remove disk state first so a filesystem failure never leaves memory out of sync.
        if delete_file && let ArtifactStorage::Repo { path } = &storage {
            let ws = canonical_workspace(Path::new(&workspace));
            let (_, full) = validate_repo_path(&ws, path)?;
            if let Err(err) = std::fs::remove_file(&full)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!("Deleting {}: {err}", full.display()));
            }
        }
        let dir = self.artifact_dir(id);
        if let Err(err) = std::fs::remove_dir_all(&dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("Deleting artifact data: {err}"));
        }

        if let Some(entry) = self.entries.remove(id)
            && let Some(key) = entry.repo_key
        {
            self.repo_index.remove(&key);
        }
        Ok(())
    }

    /// Detaches all artifacts owned by `thread_id` (setting `thread_id = None`) when that thread
    /// closes. Returns the updated summaries for broadcasting.
    pub(crate) fn detach_thread(&mut self, thread_id: &str) -> Vec<ArtifactSummary> {
        let ids: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| e.meta.thread_id.as_deref() == Some(thread_id))
            .map(|(id, _)| id.clone())
            .collect();
        let mut updated = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(mut next_meta) = self.entries.get(&id).map(|e| e.meta.clone()) else {
                continue;
            };
            next_meta.thread_id = None;
            if self.persist_meta(&next_meta).is_ok() {
                if let Some(entry) = self.entries.get_mut(&id) {
                    entry.meta = next_meta.clone();
                }
                updated.push(next_meta.summary());
            }
        }
        updated
    }

    /// Adds a new comment thread with client-chosen `comment_id` and `message_id`.
    pub(crate) fn add_comment(
        &mut self,
        artifact_id: &str,
        comment_id: String,
        message_id: String,
        author: CommentAuthor,
        mut anchor: CommentAnchor,
        body: String,
    ) -> Result<ArtifactSnapshot, String> {
        validate_id(&comment_id, "comment_id")?;
        validate_id(&message_id, "message_id")?;
        validate_comment_body(&body)?;
        self.mutate_meta(artifact_id, |meta, doc_body| {
            if meta.comments.iter().any(|c| c.id == comment_id) {
                return Err(format!("Comment {comment_id} already exists"));
            }
            reanchor_one(&mut anchor, doc_body);
            let now = unix_now();
            let dispatched_at = matches!(author, CommentAuthor::Agent { .. }).then_some(now);
            meta.comments.push(CommentThread {
                id: comment_id,
                anchor,
                resolved: false,
                messages: vec![CommentMessage {
                    id: message_id,
                    author,
                    body,
                    created_at: now,
                    dispatched_at,
                }],
                created_at: now,
            });
            meta.updated_at = now;
            Ok(())
        })
        .map(|(snap, ())| snap)
    }

    /// Atomically appends a reply and optionally marks the comment thread resolved in one
    /// `mutate_meta` transaction. When `resolve && reject_if_unsent` and the thread has unsent
    /// user drafts, fails BEFORE mutating or saving so retries never post duplicate replies.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reply_comment_with_resolve(
        &mut self,
        artifact_id: &str,
        comment_id: &str,
        message_id: String,
        author: CommentAuthor,
        body: String,
        resolve: bool,
        reject_if_unsent: bool,
    ) -> Result<ArtifactSnapshot, String> {
        validate_id(comment_id, "comment_id")?;
        validate_id(&message_id, "message_id")?;
        validate_comment_body(&body)?;
        self.mutate_meta(artifact_id, |meta, _| {
            let Some(thread) = meta.comments.iter_mut().find(|c| c.id == comment_id) else {
                return Err("Comment thread not found".into());
            };
            if thread.messages.iter().any(|m| m.id == message_id) {
                return Err(format!("Comment message {message_id} already exists"));
            }
            if resolve
                && reject_if_unsent
                && thread.messages.iter().any(CommentMessage::is_unsent)
            {
                return Err(
                    "Cannot resolve comment thread while it has unsent user drafts; reply with \
                     `resolve: false` or wait for the user to send their drafts"
                        .into(),
                );
            }
            let now = unix_now();
            let dispatched_at = matches!(author, CommentAuthor::Agent { .. }).then_some(now);
            thread.messages.push(CommentMessage {
                id: message_id,
                author,
                body,
                created_at: now,
                dispatched_at,
            });
            if resolve {
                thread.resolved = true;
            } else if thread.resolved {
                thread.resolved = false;
            }
            meta.updated_at = now;
            Ok(())
        })
        .map(|(snap, ())| snap)
    }

    /// Appends a reply message to an existing comment thread.
    pub(crate) fn reply_comment(
        &mut self,
        artifact_id: &str,
        comment_id: &str,
        message_id: String,
        author: CommentAuthor,
        body: String,
    ) -> Result<ArtifactSnapshot, String> {
        self.reply_comment_with_resolve(
            artifact_id,
            comment_id,
            message_id,
            author,
            body,
            false,
            false,
        )
    }

    /// Marks a comment thread resolved or reopened. When `reject_if_unsent` is true (used by
    /// agent tools), refuses to resolve a thread that still contains unsent user drafts.
    pub(crate) fn resolve_comment(
        &mut self,
        artifact_id: &str,
        comment_id: &str,
        resolved: bool,
        reject_if_unsent: bool,
    ) -> Result<ArtifactSnapshot, String> {
        validate_id(comment_id, "comment_id")?;
        self.mutate_meta(artifact_id, |meta, _| {
            let Some(thread) = meta.comments.iter_mut().find(|c| c.id == comment_id) else {
                return Err("Comment thread not found".into());
            };
            if resolved && reject_if_unsent && thread.messages.iter().any(CommentMessage::is_unsent)
            {
                return Err(
                    "Cannot resolve comment thread while it has unsent user drafts; wait for the \
                     user to send them or resolve the thread"
                        .into(),
                );
            }
            thread.resolved = resolved;
            meta.updated_at = unix_now();
            Ok(())
        })
        .map(|(snap, ())| snap)
    }

    /// Collects unsent user messages to dispatch (`message_ids` empty = all unsent user messages
    /// in unresolved threads), skipping any message IDs already waiting in `pending_in_queue`.
    pub(crate) fn collect_dispatch(
        &self,
        artifact_id: &str,
        message_ids: &[String],
        pending_in_queue: &std::collections::HashSet<String>,
    ) -> Result<(String, Vec<DispatchItem>), String> {
        validate_id(artifact_id, "artifact_id")?;
        for mid in message_ids {
            validate_id(mid, "message_id")?;
        }
        let entry = self
            .entries
            .get(artifact_id)
            .ok_or_else(|| "Artifact not found".to_owned())?;
        let mut items = Vec::new();
        for thread in &entry.meta.comments {
            if thread.resolved && message_ids.is_empty() {
                continue;
            }
            let excerpt = match &thread.anchor {
                CommentAnchor::Document => None,
                CommentAnchor::Quote { display_quote, .. } => Some(display_quote.clone()),
            };
            for msg in &thread.messages {
                if !msg.is_unsent() || pending_in_queue.contains(&msg.id) {
                    continue;
                }
                let wanted = message_ids.is_empty() || message_ids.iter().any(|id| id == &msg.id);
                if wanted {
                    items.push(DispatchItem {
                        comment_id: thread.id.clone(),
                        message_id: msg.id.clone(),
                        excerpt: excerpt.clone(),
                        body: msg.body.clone(),
                    });
                }
            }
        }
        if items.is_empty() {
            return Err("No unsent comments to send".into());
        }
        Ok((entry.meta.title.clone(), items))
    }

    /// Marks `message_ids` as dispatched (call ONLY once a turn actually starts or a steer is
    /// actually read by the agent).
    pub(crate) fn mark_dispatched(
        &mut self,
        artifact_id: &str,
        message_ids: &[String],
    ) -> Result<ArtifactSnapshot, String> {
        let now = unix_now();
        self.mutate_meta(artifact_id, |meta, _| {
            for thread in &mut meta.comments {
                for msg in &mut thread.messages {
                    if matches!(msg.author, CommentAuthor::User)
                        && message_ids.iter().any(|id| id == &msg.id)
                    {
                        msg.dispatched_at = Some(now);
                    }
                }
            }
            Ok(())
        })
        .map(|(snap, ())| snap)
    }

    /// Formats a clear prompt dispatching `items` on `artifact_id` to an agent thread.
    pub(crate) fn format_dispatch_prompt(
        artifact_id: &str,
        title: &str,
        items: &[DispatchItem],
    ) -> String {
        let link = artifact_link(artifact_id, title);
        let plural = if items.len() == 1 {
            "comment"
        } else {
            "comments"
        };
        let mut out = format!(
            "Please address {} on {link}:\n",
            match items.len() {
                1 => "this comment".to_owned(),
                n => format!("these {n} {plural}"),
            }
        );
        for (i, item) in items.iter().enumerate() {
            let _ = write!(out, "\n{}. [comment:{}]", i + 1, item.comment_id);
            if let Some(excerpt) = &item.excerpt
                && !excerpt.trim().is_empty()
            {
                let snippet: String = excerpt.trim().chars().take(120).collect();
                let _ = write!(out, " On \"{snippet}\":");
            } else {
                out.push_str(" (Document comment):");
            }
            let _ = writeln!(out, "\n   {}", item.body.trim());
        }
        out
    }

    // ---- internal helpers ----

    fn artifact_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.artifact_dir(id).join("meta.json")
    }

    fn cache_body_path(&self, id: &str) -> PathBuf {
        self.artifact_dir(id).join("body.md")
    }

    fn persist_meta(&self, meta: &ArtifactMeta) -> Result<(), String> {
        let dir = self.artifact_dir(&meta.id);
        std::fs::create_dir_all(&dir).map_err(|err| format!("Creating artifact dir: {err}"))?;
        let bytes = serde_json::to_vec_pretty(meta)
            .map_err(|err| format!("Encoding artifact metadata: {err}"))?;
        write_unique_atomic(&self.meta_path(&meta.id), &bytes)
            .map_err(|err| format!("Saving artifact metadata: {err}"))
    }

    fn persist_meta_and_cache(&self, meta: &ArtifactMeta, body: &str) -> Result<(), String> {
        let dir = self.artifact_dir(&meta.id);
        std::fs::create_dir_all(&dir).map_err(|err| format!("Creating artifact dir: {err}"))?;
        write_unique_atomic(&self.cache_body_path(&meta.id), body.as_bytes())
            .map_err(|err| format!("Saving artifact body: {err}"))?;
        self.persist_meta(meta)
    }

    /// Reads the latest body for `id` and verifies its content hash for BOTH `Global` (repairing
    /// a crash between `body.md` and `meta.json`) and `Repo` (detecting external edits or missing
    /// files on branch switches).
    fn revalidate(&mut self, id: &str) -> Result<(String, bool), String> {
        let (storage, workspace, old_hash, was_missing) = {
            let entry = self
                .entries
                .get(id)
                .ok_or_else(|| "Artifact not found".to_owned())?;
            (
                entry.meta.storage.clone(),
                entry.meta.workspace.clone(),
                entry.meta.content_hash.clone(),
                entry.missing_on_disk,
            )
        };
        let cached_path = self.cache_body_path(id);
        let (disk_body, is_repo) = match storage {
            ArtifactStorage::Global => (read_utf8_file(&cached_path, "body.md")?, false),
            ArtifactStorage::Repo { path } => {
                let ws = canonical_workspace(Path::new(&workspace));
                let (_, full) = validate_repo_path(&ws, &path)?;
                if !full.exists() {
                    let cached = std::fs::read_to_string(&cached_path).unwrap_or_default();
                    let entry = self.entries.get_mut(id).expect("checked");
                    entry.missing_on_disk = true;
                    return Ok((cached, !was_missing));
                }
                (read_utf8_file(&full, &path)?, true)
            }
        };

        let new_hash = content_hash(disk_body.as_bytes());
        if new_hash == old_hash && !was_missing {
            return Ok((disk_body, false));
        }

        let meta = {
            let entry = self.entries.get_mut(id).expect("checked");
            entry.missing_on_disk = false;
            if new_hash != old_hash {
                entry.meta.revision += 1;
                entry.meta.content_hash = new_hash;
                entry.meta.tasks = count_tasks(&disk_body);
                entry.meta.updated_at = unix_now();
                reanchor_all(&mut entry.meta.comments, &disk_body);
            }
            entry.meta.clone()
        };
        if is_repo {
            self.persist_meta_and_cache(&meta, &disk_body)?;
        } else {
            self.persist_meta(&meta)?;
        }
        Ok((disk_body, true))
    }

    fn write_body_and_bump(
        &mut self,
        id: &str,
        new_title: Option<String>,
        body: String,
    ) -> Result<ArtifactSnapshot, String> {
        let (storage, workspace, mut next_meta) = {
            let entry = self
                .entries
                .get(id)
                .ok_or_else(|| "Artifact not found".to_owned())?;
            (
                entry.meta.storage.clone(),
                entry.meta.workspace.clone(),
                entry.meta.clone(),
            )
        };
        if let ArtifactStorage::Repo { path } = &storage {
            let ws = canonical_workspace(Path::new(&workspace));
            let (_, full) = validate_repo_path(&ws, path)?;
            write_repo_file(&full, &body)?;
        }
        if let Some(t) = new_title {
            next_meta.title = t;
        }
        next_meta.revision += 1;
        next_meta.content_hash = content_hash(body.as_bytes());
        next_meta.tasks = count_tasks(&body);
        next_meta.updated_at = unix_now();
        reanchor_all(&mut next_meta.comments, &body);
        self.persist_meta_and_cache(&next_meta, &body)?;
        if let Some(entry) = self.entries.get_mut(id) {
            entry.meta = next_meta.clone();
            entry.missing_on_disk = false;
        }
        Ok(next_meta.snapshot(body, false))
    }
}

// ---- Validation, safe file writes, hashing, task counting & re-anchoring ----

fn validate_id(id: &str, label: &str) -> Result<(), String> {
    if !is_id(id) {
        return Err(format!("{label} must be a valid UUIDv7"));
    }
    Ok(())
}

fn normalize_artifact_title(raw: &str) -> Result<String, String> {
    let line: String = raw
        .split_whitespace()
        .map(|w| w.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.is_empty() {
        return Err("Artifact title cannot be empty".into());
    }
    Ok(line.chars().take(ARTIFACT_TITLE_LIMIT).collect())
}

fn validate_body(body: &str) -> Result<(), String> {
    if body.len() > MAX_ARTIFACT_BYTES {
        let kib = MAX_ARTIFACT_BYTES / 1024;
        return Err(format!("Artifact body exceeds {kib} KiB"));
    }
    Ok(())
}

fn validate_comment_body(body: &str) -> Result<(), String> {
    if body.trim().is_empty() {
        return Err("Comment cannot be empty".into());
    }
    if body.len() > MAX_COMMENT_BYTES {
        let kib = MAX_COMMENT_BYTES / 1024;
        return Err(format!("Comment exceeds {kib} KiB"));
    }
    Ok(())
}

fn canonical_workspace(workspace: &Path) -> PathBuf {
    std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf())
}

/// Canonical physical identity of a file path: resolves symlinks and macOS case-insensitivity
/// when the file exists, or canonicalizes its nearest existing ancestor plus remaining segments.
fn canonical_file_key(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let mut missing = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in missing.into_iter().rev() {
        base.push(part);
    }
    base
}

/// Validates a workspace-relative Markdown path, preventing `..` traversal and symlink escapes.
/// Returns `(normalized_unix_rel_path, resolved_full_path)`.
pub(crate) fn validate_repo_path(
    canonical_ws: &Path,
    raw: &str,
) -> Result<(String, PathBuf), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("Repo path cannot be empty".into());
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err("Repo artifact path must be relative to the workspace".into());
    }
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("Repo artifact path cannot escape the workspace".into());
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("Repo path cannot be empty".into());
    }
    if !is_markdown_path(&clean) {
        return Err("Repo artifact path must end in .md, .markdown, or .mdx".into());
    }
    let full = canonical_ws.join(&clean);
    let mut ancestor = full.as_path();
    while !ancestor.exists() {
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent;
    }
    let real_ancestor = std::fs::canonicalize(ancestor)
        .map_err(|err| format!("Checking workspace path: {err}"))?;
    if !real_ancestor.starts_with(canonical_ws) {
        return Err("Repo artifact path resolves outside the workspace".into());
    }
    let norm = clean
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok((norm, full))
}

fn read_utf8_file(path: &Path, label: &str) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|err| format!("{label}: {err}"))?;
    if !meta.is_file() {
        return Err(format!("{label} isn't a file"));
    }
    if meta.len() > MAX_ARTIFACT_BYTES as u64 {
        let kib = MAX_ARTIFACT_BYTES / 1024;
        return Err(format!("{label} is larger than {kib} KiB"));
    }
    let bytes = std::fs::read(path).map_err(|err| format!("{label}: {err}"))?;
    String::from_utf8(bytes).map_err(|_| format!("{label} isn't valid UTF-8 text"))
}

/// Atomically writes `bytes` to `target` using a uniquely named sibling temp file (never
/// colliding with user `*.tmp` files), preserving existing file permissions when present.
fn write_unique_atomic(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let existing_perms = std::fs::metadata(target).ok().map(|m| m.permissions());
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".armada-tmp-{}", new_id()));
    std::fs::write(&tmp, bytes)?;
    if let Some(perms) = existing_perms
        && let Err(err) = std::fs::set_permissions(&tmp, perms)
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Writes `body` to a repo file without breaking symlinks, clobbering sibling `.tmp` files, or
/// resetting file permissions.
fn write_repo_file(path: &Path, body: &str) -> Result<(), String> {
    let target = if path.exists() {
        std::fs::canonicalize(path)
            .map_err(|err| format!("Resolving {}: {err}", path.display()))?
    } else {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("Creating directory: {err}"))?;
        }
        path.to_path_buf()
    };
    write_unique_atomic(&target, body.as_bytes())
        .map_err(|err| format!("Writing {}: {err}", target.display()))
}

/// Fast, deterministic 128-bit FNV-1a + length fingerprint for disk change detection.
pub(crate) fn content_hash(bytes: &[u8]) -> String {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= u128::from(b);
        h = h.wrapping_mul(PRIME);
    }
    format!("{}:{h:032x}", bytes.len())
}

/// Counts GFM tasklist items (`[ ]`, `[~]`, `[x]`/`[X]`) using `rune_markdown::Parser` so
/// counts agree with Rune's rendered checkboxes (including blockquoted tasks and excluding
/// fenced/indented code blocks).
pub(crate) fn count_tasks(src: &str) -> TaskCounts {
    let mut counts = TaskCounts::default();
    for (event, range) in Parser::new_ext(src, Options::ENABLE_TASKLISTS).into_offset_iter() {
        match event {
            Event::TaskListMarker(done) => {
                counts.total += 1;
                if done {
                    counts.done += 1;
                }
            }
            Event::Start(Tag::Item) if has_active_task_box(src, range.start) => {
                counts.total += 1;
                counts.active += 1;
            }
            _ => {}
        }
    }
    counts
}

/// Mirrors `rune-kit-core/src/markdown/task.rs::active_box` for `- [~] text` items.
fn has_active_task_box(src: &str, at: usize) -> bool {
    let blanks = |s: &str| s.len() - s.trim_start_matches([' ', '\t']).len();
    let Some(rest) = src.get(at..) else {
        return false;
    };
    let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
    let lead = blanks(line);
    let Some(after) = line[lead..].strip_prefix(['-', '*', '+']) else {
        return false;
    };
    let gap = blanks(after);
    if gap == 0 || gap > 4 {
        return false;
    }
    let Some(tail) = after[gap..].strip_prefix("[~]") else {
        return false;
    };
    let space = blanks(tail);
    space > 0 && !tail[space..].trim_end().is_empty()
}

fn reanchor_all(comments: &mut [CommentThread], content: &str) {
    for thread in comments {
        reanchor_one(&mut thread.anchor, content);
    }
}

/// Refreshes stored `source_prefix` / `source_suffix` (up to 32 chars each) from `content`
/// around the currently anchored segments so sequential edits before and after a quote don't
/// detach it.
fn refresh_anchor_context(
    content: &str,
    segments: &[SourceSegment],
    source_prefix: &mut String,
    source_suffix: &mut String,
) {
    const CTX: usize = 32;
    let (Some(first), Some(last)) = (segments.first(), segments.last()) else {
        return;
    };
    if let Some(before) = content.get(..first.range.start) {
        let chars: Vec<char> = before.chars().collect();
        let start = chars.len().saturating_sub(CTX);
        *source_prefix = chars[start..].iter().collect();
    }
    if let Some(after) = content.get(last.range.end..) {
        *source_suffix = after.chars().take(CTX).collect();
    }
}

/// Re-anchors a single `CommentAnchor::Quote` against raw Markdown `content`.
///
/// Each [`SourceSegment`] carries its own raw `text`, so partial re-anchoring stays accurate
/// across repeated edits. Requires strong surrounding context for short quotes (preventing
/// deleted words from jumping to unrelated occurrences), accepts unique matches for long quotes,
/// and refreshes prefix/suffix context after every successful match.
pub(crate) fn reanchor_one(anchor: &mut CommentAnchor, content: &str) {
    let CommentAnchor::Quote {
        segments,
        source_prefix,
        source_suffix,
        detached,
        ..
    } = anchor
    else {
        return;
    };
    if segments.is_empty() || segments.iter().all(|s| s.text.is_empty()) {
        *detached = true;
        return;
    }

    // 1. Fast path: every segment still matches its stored range verbatim.
    if segments
        .iter()
        .all(|seg| content.get(seg.range.clone()) == Some(seg.text.as_str()))
    {
        refresh_anchor_context(content, segments, source_prefix, source_suffix);
        *detached = false;
        return;
    }

    let prev_start = segments[0].range.start;

    // 2. Single-segment (or contiguous) context-verified match.
    if segments.len() == 1 {
        let exact = &segments[0].text;
        if let Some(new_start) =
            find_with_context(content, exact, source_prefix, source_suffix, prev_start)
        {
            segments[0].range = new_start..(new_start + exact.len());
            refresh_anchor_context(content, segments, source_prefix, source_suffix);
            *detached = false;
            return;
        }
        *detached = true;
        return;
    }

    // 3. Multi-segment: first try relocating all segments together if they shift by one delta
    //    around a context-verified first segment.
    let first = &segments[0];
    if let Some(first_pos) =
        find_with_context(content, &first.text, source_prefix, "", prev_start)
    {
        let mut all_fit = true;
        let mut shifted = Vec::with_capacity(segments.len());
        for seg in segments.iter() {
            let rel = seg.range.start.saturating_sub(prev_start);
            let start = first_pos + rel;
            let end = start + seg.text.len();
            if content.get(start..end) == Some(seg.text.as_str()) {
                shifted.push(SourceSegment {
                    range: start..end,
                    text: seg.text.clone(),
                });
            } else {
                all_fit = false;
                break;
            }
        }
        if all_fit {
            *segments = shifted;
            refresh_anchor_context(content, segments, source_prefix, source_suffix);
            *detached = false;
            return;
        }
    }

    // 4. Multi-segment partial fallback: re-anchor each surviving segment using nearest
    //    in-order match (and checking boundary context on first/last segments). Each surviving
    //    segment keeps its own `text`, so subsequent edits remain consistent.
    let mut cursor = 0usize;
    let mut recovered = Vec::new();
    let last_idx = segments.len() - 1;
    for (idx, seg) in segments.iter().enumerate() {
        if seg.text.trim().is_empty() {
            continue;
        }
        let prefix = if idx == 0 {
            source_prefix.as_str()
        } else {
            ""
        };
        let suffix = if idx == last_idx {
            source_suffix.as_str()
        } else {
            ""
        };
        let found = nearest_segment_match(content, cursor, &seg.text, prefix, suffix, seg.range.start);
        if let Some(start) = found {
            let end = start + seg.text.len();
            recovered.push(SourceSegment {
                range: start..end,
                text: seg.text.clone(),
            });
            cursor = end;
        }
    }
    if !recovered.is_empty() {
        *segments = recovered;
        refresh_anchor_context(content, segments, source_prefix, source_suffix);
        *detached = false;
    } else {
        *detached = true;
    }
}

/// Finds the best occurrence of `exact` in `content` that respects surrounding context.
/// - Long unique quotes (`>= 24` chars) match uniquely even if both neighbors were edited.
/// - Short quotes (`< 16` chars) require strong context agreement on both sides (when stored)
///   so common words like `"tokens"` don't jump onto `"the tokens"` elsewhere after deletion.
fn find_with_context(
    content: &str,
    exact: &str,
    prefix: &str,
    suffix: &str,
    prev_start: usize,
) -> Option<usize> {
    if !prefix.is_empty() || !suffix.is_empty() {
        let needle = format!("{prefix}{exact}{suffix}");
        if let Some(pos) = content.find(&needle) {
            return Some(pos + prefix.len());
        }
    }
    let matches: Vec<usize> = content.match_indices(exact).map(|(p, _)| p).collect();
    if matches.is_empty() {
        return None;
    }
    let exact_chars = exact.chars().count();
    if prefix.is_empty() && suffix.is_empty() {
        return (matches.len() == 1).then_some(matches[0]);
    }
    let p_avail = prefix.chars().count();
    let s_avail = suffix.chars().count();
    let best = matches
        .iter()
        .copied()
        .filter_map(|pos| {
            let p = common_suffix_chars(&content[..pos], prefix);
            let s = common_prefix_chars(&content[pos + exact.len()..], suffix);
            let score = p + s;
            let ok = if exact_chars < 16 {
                // Short quotes need strong context: either both sides match (>=4 chars each, or
                // all available chars when near a boundary), or one side matches >= 8 chars.
                let need_p = p_avail.min(4);
                let need_s = s_avail.min(4);
                (p_avail > 0 && s_avail > 0 && p >= need_p && s >= need_s && score >= 8)
                    || (p_avail == 0 && s >= s_avail.min(8))
                    || (s_avail == 0 && p >= p_avail.min(8))
                    || p >= 8
                    || s >= 8
            } else {
                let min_ctx = (p_avail + s_avail).min(6);
                score >= min_ctx || p >= 4 || s >= 4
            };
            ok.then_some((pos, score))
        })
        .max_by_key(|&(pos, score)| (score, std::cmp::Reverse(pos.abs_diff(prev_start))))
        .map(|(pos, _)| pos);
    if best.is_some() {
        return best;
    }
    // A long phrase that appears only once in the document still re-anchors uniquely.
    (matches.len() == 1 && exact_chars >= 24).then_some(matches[0])
}

/// Finds the nearest occurrence of `exact` at or after `min_pos` to `prev_start`, preferring
/// context overlap when boundary `prefix`/`suffix` are provided.
fn nearest_segment_match(
    content: &str,
    min_pos: usize,
    exact: &str,
    prefix: &str,
    suffix: &str,
    prev_start: usize,
) -> Option<usize> {
    let tail = content.get(min_pos..)?;
    let matches: Vec<usize> = tail
        .match_indices(exact)
        .map(|(rel, _)| min_pos + rel)
        .collect();
    if matches.is_empty() {
        return None;
    }
    if !prefix.is_empty() || !suffix.is_empty() {
        let min_ctx = (prefix.chars().count() + suffix.chars().count()).min(3);
        let ctx_best = matches
            .iter()
            .copied()
            .filter_map(|pos| {
                let p = common_suffix_chars(&content[..pos], prefix);
                let s = common_prefix_chars(&content[pos + exact.len()..], suffix);
                let score = p + s;
                (score >= min_ctx).then_some((pos, score))
            })
            .max_by_key(|&(pos, score)| (score, std::cmp::Reverse(pos.abs_diff(prev_start))))
            .map(|(pos, _)| pos);
        if ctx_best.is_some() {
            return ctx_best;
        }
        // Without context match, only allow a multi-word slice (>= 8 bytes) so short common
        // words don't hijack unrelated paragraphs.
        if exact.len() < 8 {
            return None;
        }
    }
    matches
        .into_iter()
        .min_by_key(|&pos| pos.abs_diff(prev_start))
}

fn common_suffix_chars(a: &str, b: &str) -> usize {
    a.chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

fn common_prefix_chars(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(x, y)| x == y)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dirs() -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("armadad-artifacts-{}", new_id()));
        let store_dir = root.join("artifacts");
        let ws = root.join("repo");
        std::fs::create_dir_all(&ws).unwrap();
        (root, store_dir, ws)
    }

    #[test]
    fn task_counting_matches_gfm_parser_and_rune_active_boxes() {
        let md = "\
# Tasks

- [ ] open
- [~] active
- [x] done
> - [ ] quoted task

    - [ ] indented code block is not a task

```
- [ ] fenced code is not a task
```

```inline``` not a fence
- [x] after inline backticks
";
        assert_eq!(
            count_tasks(md),
            TaskCounts {
                total: 5,
                done: 2,
                active: 1,
            }
        );
    }

    #[test]
    fn global_lifecycle_task_toggle_crash_repair_and_persistence() {
        let (root, store_dir, ws) = temp_dirs();
        let mut store = ArtifactStore::load(store_dir.clone());
        let id = new_id();
        let tid = new_id();
        let body = "# Plan\n\n- [ ] Step 1\n- [~] Step 2\n- [x] Step 3\n";
        let snap = store
            .create(
                id.clone(),
                tid.clone(),
                &ws,
                "  Launch\nPlan ",
                body.into(),
                ArtifactStorage::Global,
                false,
            )
            .unwrap();
        assert_eq!(snap.summary.title, "Launch Plan");
        assert_eq!(snap.summary.revision, 1);
        assert_eq!(
            snap.summary.tasks,
            TaskCounts {
                total: 3,
                done: 1,
                active: 1
            }
        );

        // Toggle `- [ ] Step 1` -> `[x]`.
        let offset = body.find("[ ]").unwrap();
        let toggled = store
            .toggle_task(&id, 1, offset, TaskState::Open, TaskState::Done)
            .unwrap();
        assert_eq!(toggled.summary.revision, 2);
        assert_eq!(toggled.summary.tasks.done, 2);

        // Stale base_revision or wrong expected state yields Conflict with latest snapshot.
        let err = store
            .toggle_task(&id, 1, offset, TaskState::Open, TaskState::Done)
            .unwrap_err();
        assert!(matches!(err, UpdateError::Conflict { snapshot, .. } if snapshot.summary.revision == 2));
        let err = store
            .toggle_task(&id, 2, offset, TaskState::Open, TaskState::Done)
            .unwrap_err();
        assert!(matches!(err, UpdateError::Conflict { .. }));

        // Simulate crash where global body.md updated without meta.json: revalidate repairs it.
        std::fs::write(
            store_dir.join(&id).join("body.md"),
            "# Plan\n\n- [x] Step 1\n- [x] Step 2\n- [x] Step 3\n",
        )
        .unwrap();
        let mut reloaded = ArtifactStore::load(store_dir);
        let (repaired, changed) = reloaded.get(&id).unwrap();
        assert!(changed);
        assert_eq!(repaired.summary.revision, 3);
        assert_eq!(repaired.summary.tasks.done, 3);

        // Detaching a closed thread preserves the artifact at workspace level.
        let detached = reloaded.detach_thread(&tid);
        assert_eq!(detached.len(), 1);
        assert_eq!(detached[0].thread_id, None);
        assert_eq!(reloaded.owner_thread(&id), None);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn repo_writes_preserve_symlinks_permissions_and_sibling_tmp_files() {
        let (root, store_dir, ws) = temp_dirs();
        let mut store = ArtifactStore::load(store_dir);
        let tid = new_id();

        let target = ws.join("AGENTS.md");
        std::fs::write(&target, "- [ ] one\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::os::unix::fs::symlink(&target, ws.join("CLAUDE.md")).unwrap();
        }
        // User's own sibling .tmp file must survive untouched.
        let user_tmp = ws.join("AGENTS.tmp");
        std::fs::write(&user_tmp, "keep me").unwrap();

        let id = new_id();
        store
            .create(
                id.clone(),
                tid.clone(),
                &ws,
                "Claude",
                String::new(),
                ArtifactStorage::Repo {
                    path: "CLAUDE.md".into(),
                },
                true,
            )
            .unwrap();

        // Duplicate attachment via symlink target (AGENTS.md) must be rejected.
        assert!(
            store
                .create(
                    new_id(),
                    tid.clone(),
                    &ws,
                    "Agents",
                    String::new(),
                    ArtifactStorage::Repo {
                        path: "AGENTS.md".into(),
                    },
                    true,
                )
                .is_err()
        );

        let offset = "- [ ] one\n".find("[ ]").unwrap();
        store
            .toggle_task(&id, 1, offset, TaskState::Open, TaskState::Done)
            .unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "- [x] one\n");
        assert_eq!(std::fs::read_to_string(&user_tmp).unwrap(), "keep me");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(
                std::fs::symlink_metadata(ws.join("CLAUDE.md"))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlink must stay a symlink"
            );
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o600,
                "permissions must be preserved"
            );
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn repo_missing_file_blocks_writes_until_explicit_recreate_or_detach() {
        let (root, store_dir, ws) = temp_dirs();
        let mut store = ArtifactStore::load(store_dir);
        let id = new_id();
        let tid = new_id();

        store
            .create(
                id.clone(),
                tid,
                &ws,
                "Branch Plan",
                "- [ ] item\n".into(),
                ArtifactStorage::Repo {
                    path: "plans/BRANCH.md".into(),
                },
                false,
            )
            .unwrap();
        let repo_file = ws.join("plans/BRANCH.md");
        std::fs::remove_file(&repo_file).unwrap();

        // Neither toggle_task nor update may silently recreate the file on the wrong branch.
        assert!(matches!(
            store.toggle_task(&id, 1, 2, TaskState::Open, TaskState::Done),
            Err(UpdateError::Failed(_))
        ));
        assert!(matches!(
            store.update(&id, 1, None, "- [x] item\n".into()),
            Err(UpdateError::Failed(_))
        ));
        assert!(!repo_file.exists());

        // Explicit recreate restores the file and allows edits again.
        let restored = store.recreate_file(&id).unwrap();
        assert!(!restored.missing_on_disk);
        assert!(repo_file.is_file());
        let toggled = store
            .toggle_task(&id, 1, 2, TaskState::Open, TaskState::Done)
            .unwrap();
        assert_eq!(toggled.summary.revision, 2);

        // Default delete removes metadata but preserves repo file.
        store.delete(&id, false).unwrap();
        assert!(repo_file.is_file());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn reanchor_handles_partial_multiblock_edits_and_refuses_contextless_jumps() {
        let (root, store_dir, ws) = temp_dirs();
        let mut store = ArtifactStore::load(store_dir);
        let id = new_id();
        let tid = new_id();

        let body = "Rotate the tokens daily.\n\nLLM tokens cost money.\n\nalpha one.\n\nmiddle.\n\nomega three.\n";
        store
            .create(
                id.clone(),
                tid,
                &ws,
                "Anchors",
                body.into(),
                ArtifactStorage::Global,
                false,
            )
            .unwrap();

        // Comment 1 on "tokens" inside "Rotate the tokens daily."
        let tok_at = body.find("tokens").unwrap();
        let c1 = new_id();
        store
            .add_comment(
                &id,
                c1.clone(),
                new_id(),
                CommentAuthor::User,
                CommentAnchor::Quote {
                    display_quote: "tokens".into(),
                    segments: vec![SourceSegment {
                        range: tok_at..(tok_at + 6),
                        text: "tokens".into(),
                    }],
                    source_prefix: "Rotate the ".into(),
                    source_suffix: " daily.".into(),
                    detached: false,
                },
                "How often?".into(),
            )
            .unwrap();

        // Comment 2 spanning two segments: "alpha one." and "omega three."
        let a_at = body.find("alpha one.").unwrap();
        let o_at = body.find("omega three.").unwrap();
        let c2 = new_id();
        store
            .add_comment(
                &id,
                c2.clone(),
                new_id(),
                CommentAuthor::User,
                CommentAnchor::Quote {
                    display_quote: "alpha one. omega three.".into(),
                    segments: vec![
                        SourceSegment {
                            range: a_at..(a_at + 10),
                            text: "alpha one.".into(),
                        },
                        SourceSegment {
                            range: o_at..(o_at + 12),
                            text: "omega three.".into(),
                        },
                    ],
                    source_prefix: "cost money.\n\n".into(),
                    source_suffix: "\n".into(),
                    detached: false,
                },
                "Combine these".into(),
            )
            .unwrap();

        // Edit 1: delete "Rotate the tokens daily." and change "middle." -> "changed middle."
        let body2 = "LLM tokens cost money.\n\nalpha one.\n\nchanged middle.\n\nomega three.\n";
        let s2 = store.update(&id, 1, None, body2.into()).unwrap();
        // Comment 1 MUST detach rather than jumping onto "LLM tokens cost money."
        assert!(matches!(
            s2.comments[0].anchor,
            CommentAnchor::Quote { detached: true, .. }
        ));
        // Comment 2 keeps both segments accurately.
        match &s2.comments[1].anchor {
            CommentAnchor::Quote {
                segments, detached, ..
            } => {
                assert!(!detached);
                assert_eq!(segments.len(), 2);
                assert_eq!(&body2[segments[0].range.clone()], "alpha one.");
                assert_eq!(&body2[segments[1].range.clone()], "omega three.");
            }
            CommentAnchor::Document => panic!("expected Quote"),
        }

        // Edit 2 & 3: append and prepend title — both segments MUST stay intact and attached.
        let body3 = format!("{body2}\nTrailing note.\n");
        let _ = store.update(&id, 2, None, body3.clone()).unwrap();
        let body4 = format!("# Added Title\n\n{body3}");
        let s4 = store.update(&id, 3, None, body4.clone()).unwrap();
        match &s4.comments[1].anchor {
            CommentAnchor::Quote {
                segments, detached, ..
            } => {
                assert!(!detached);
                assert_eq!(segments.len(), 2);
                assert_eq!(&body4[segments[0].range.clone()], "alpha one.");
                assert_eq!(&body4[segments[1].range.clone()], "omega three.");
            }
            CommentAnchor::Document => panic!("expected Quote"),
        }

        // Short word "tokens" must NOT jump onto "Billing: the tokens cost money." via " the ".
        let mut short_anchor = CommentAnchor::Quote {
            display_quote: "tokens".into(),
            segments: vec![SourceSegment {
                range: 11..17,
                text: "tokens".into(),
            }],
            source_prefix: "Rotate the ".into(),
            source_suffix: " daily.".into(),
            detached: false,
        };
        reanchor_one(&mut short_anchor, "Billing: the tokens cost money.\n");
        assert!(matches!(
            short_anchor,
            CommentAnchor::Quote { detached: true, .. }
        ));

        // Long unique phrase survives sequential edits before AND after it because context refreshes.
        let phrase = "collaborative markdown plans bound to threads";
        let doc_a = format!("Intro before.\n\nKeep {phrase} clean.\n\nOutro after.\n");
        let start_a = doc_a.find(phrase).unwrap();
        let mut long_anchor = CommentAnchor::Quote {
            display_quote: phrase.into(),
            segments: vec![SourceSegment {
                range: start_a..(start_a + phrase.len()),
                text: phrase.into(),
            }],
            source_prefix: "Intro before.\n\nKeep ".into(),
            source_suffix: " clean.\n\nOutro after.\n".into(),
            detached: false,
        };
        let doc_b = format!("Brand new prefix text {phrase} clean.\n\nOutro after.\n");
        reanchor_one(&mut long_anchor, &doc_b);
        assert!(matches!(
            long_anchor,
            CommentAnchor::Quote { detached: false, .. }
        ));
        let doc_c = format!("Brand new prefix text {phrase} with totally different ending!\n");
        reanchor_one(&mut long_anchor, &doc_c);
        assert!(matches!(
            long_anchor,
            CommentAnchor::Quote { detached: false, .. }
        ));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn collect_dispatch_never_resends_sent_pending_or_agent_messages() {
        let (root, store_dir, ws) = temp_dirs();
        let mut store = ArtifactStore::load(store_dir);
        let id = new_id();
        let tid = new_id();
        store
            .create(
                id.clone(),
                tid.clone(),
                &ws,
                "Spec",
                "Body".into(),
                ArtifactStorage::Global,
                false,
            )
            .unwrap();
        let c1 = new_id();
        let m1 = new_id();
        store
            .add_comment(
                &id,
                c1.clone(),
                m1.clone(),
                CommentAuthor::User,
                CommentAnchor::Document,
                "First".into(),
            )
            .unwrap();
        let empty = std::collections::HashSet::new();

        // While m1 is pending in a thread's queue, collect_dispatch skips it without marking it sent.
        let pending = std::collections::HashSet::from([m1.clone()]);
        assert!(store.collect_dispatch(&id, &[], &pending).is_err());
        // Dropping from the queue immediately makes it sendable again with zero rollback I/O.
        let (_, items) = store
            .collect_dispatch(&id, std::slice::from_ref(&m1), &empty)
            .unwrap();
        assert_eq!(items.len(), 1);

        // Agent cannot resolve a comment thread while it has unsent user drafts.
        assert!(store.resolve_comment(&id, &c1, true, true).is_err());

        store.mark_dispatched(&id, std::slice::from_ref(&m1)).unwrap();
        let m_agent = new_id();
        store
            .reply_comment(
                &id,
                &c1,
                m_agent.clone(),
                CommentAuthor::Agent { thread_id: tid },
                "Addressed".into(),
            )
            .unwrap();

        // Even with explicit message_ids, neither sent user nor agent messages may be dispatched.
        assert!(
            store
                .collect_dispatch(&id, std::slice::from_ref(&m1), &empty)
                .is_err()
        );
        assert!(store.collect_dispatch(&id, &[m_agent], &empty).is_err());

        // Now that m1 is sent, agent resolve succeeds.
        assert!(store.resolve_comment(&id, &c1, true, true).is_ok());

        let _ = std::fs::remove_dir_all(root);
    }
}
