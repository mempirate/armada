//! Threads are Nanocode sessions: this reads them back from Nanocode's durable session
//! store the way the `nanocode` CLI does (`nanocode sessions`), across every workspace, and
//! groups them into threads with the [`Registry`], so a daemon restart keeps every thread.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use armada_proto::{EffortLevel, HarnessKind, ModelEntry};
use nanocode::durability::{SessionRecord, SessionStore, SessionSummary, TranscriptItem};
use nanocode::{HarnessFamily, ModelTransport, Origin, gates};

use crate::models::{effort_from_thinking, model_entry, model_name};
use crate::registry::{Registry, ThreadSettings};

/// Sessions the CLI lists for a user to pick: subagent and side-conversation sessions
/// belong to another session.
const fn user_facing(origin: Origin) -> bool {
    matches!(origin, Origin::Root | Origin::Fork | Origin::Branch)
}

/// The gate-log extract that reads a harness family's sessions, as the CLI picks it.
fn family_extract(family: &HarnessFamily) -> Option<Arc<dyn gates::Extract>> {
    match family.as_str() {
        "codex" => Some(Arc::new(gates::CodexExtract::new(false, Vec::new()))),
        "claude" => Some(Arc::new(gates::ClaudeExtract::new(Vec::new()))),
        "antigravity" => Some(Arc::new(gates::AntigravityExtract::new(Vec::new()))),
        "pi" => Some(Arc::new(gates::PiExtract::new(Vec::new()))),
        _ => None,
    }
}

/// Read-only views of the gate store the runtimes write, one per harness family, like the
/// CLI's `open_gate_listing`. They share the runtimes' gate store (and its SQLite
/// connection) instead of opening another.
#[derive(Clone)]
pub(crate) struct SessionCatalog {
    gates: gates::SharedGates,
}

impl SessionCatalog {
    pub(crate) const fn new(gates: gates::SharedGates) -> Self {
        Self { gates }
    }

    fn listing(&self, family: &HarnessFamily) -> crate::Result<SessionStore> {
        let extract = family_extract(family)
            .ok_or_else(|| format!("Nanocode keeps no gate log for {family} sessions"))?;
        let (store, _) = gates::gate_sessions(Arc::clone(&self.gates), extract);
        Ok(nanocode::session_store(store)?)
    }

    /// Every workspace's user-facing sessions, most recently updated first. All of them:
    /// a thread whose sessions were cut from a capped listing would vanish, or come back
    /// without its early history.
    pub(crate) async fn list(&self) -> crate::Result<Vec<SessionSummary>> {
        let store = self.listing(&HarnessFamily::Claude)?;
        let mut page = store
            .list_page(None, usize::MAX, |record| {
                user_facing(record.lineage.origin)
            })
            .await?;
        page.sort_by_key(|summary| std::cmp::Reverse(summary.record.updated_at_ms));
        Ok(page)
    }

    /// A session's transcript, read with its own family's extract.
    pub(crate) async fn transcript(
        &self,
        session_id: &str,
        family: &HarnessFamily,
    ) -> crate::Result<Vec<TranscriptItem>> {
        let store = self.listing(family)?;
        let transcript = store.load(session_id).await?.into_transcript()?;
        store.flush().await?;
        Ok(transcript)
    }
}

/// The Armada harness that runs a Nanocode harness family, if Armada has one.
pub(crate) fn harness_of(family: &HarnessFamily) -> Option<HarnessKind> {
    match family.as_str() {
        "claude" => Some(HarnessKind::Claude),
        "codex" => Some(HarnessKind::Codex),
        "antigravity" => Some(HarnessKind::Antigravity),
        "pi" => Some(HarnessKind::Pi),
        _ => None,
    }
}

/// One stored session of a thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredSession {
    pub(crate) id: String,
    pub(crate) family: HarnessFamily,
    pub(crate) harness: HarnessKind,
    pub(crate) model: String,
    /// "Codex · GPT-6.2 Astra", for the notice where a thread moved to this session.
    pub(crate) label: String,
    /// When the session last changed, in Unix seconds: about when its last turn ended.
    pub(crate) updated_at: u64,
}

/// A thread rebuilt from the store: its sessions found in a listing, oldest first.
#[derive(Debug)]
pub(crate) struct StoredThread {
    pub(crate) id: String,
    pub(crate) workspace: PathBuf,
    pub(crate) title: String,
    /// Every session the registry lists for the thread, found in the listing or not.
    pub(crate) session_ids: Vec<String>,
    pub(crate) sessions: Vec<StoredSession>,
    pub(crate) harness: HarnessKind,
    pub(crate) model: String,
    pub(crate) effort: EffortLevel,
    pub(crate) created_at: u64,
    pub(crate) updated_at_ms: u64,
}

/// Groups listed sessions into threads: those the registry assigns to a thread join it
/// (closed threads stay out, and [`antigravity_threads`] has the ones in Antigravity), and
/// any other session is a thread of its own. Sessions in `skip` (already shown) and sessions
/// without a workspace or an Armada harness are left out. Newest first.
pub(crate) fn group_threads(
    listed: &[SessionSummary],
    registry: &Registry,
    models: &[ModelEntry],
    skip: impl Fn(&SessionRecord) -> bool,
) -> Vec<StoredThread> {
    let by_id: HashMap<&str, &SessionSummary> = listed
        .iter()
        .map(|summary| (summary.record.session_id.as_str(), summary))
        .collect();
    let mut claimed: HashSet<&str> = HashSet::new();
    let mut threads = Vec::new();
    for (id, entry) in &registry.threads {
        // A thread's first session takes the thread's id, even before it's recorded.
        claimed.insert(id.as_str());
        claimed.extend(entry.sessions.iter().map(String::as_str));
        claimed.extend(entry.dropped.iter().map(String::as_str));
        if entry.closed || entry.antigravity.is_some() {
            continue;
        }
        let found: Vec<_> = entry
            .sessions
            .iter()
            .filter_map(|session| by_id.get(session.as_str()).copied())
            .filter(|summary| !skip(&summary.record))
            .collect();
        if let Some(thread) = stored_thread(id, Some(entry.workspace.clone()), &found, models) {
            // The settings the user last chose, over the ones the last session started with.
            let (harness, model, effort) = match &entry.settings {
                Some(saved) => restored_settings(saved, models),
                None => (thread.harness, thread.model.clone(), thread.effort),
            };
            threads.push(StoredThread {
                title: entry.title.clone().unwrap_or(thread.title),
                session_ids: entry.sessions.clone(),
                harness,
                model,
                effort,
                ..thread
            });
        }
    }
    for summary in listed {
        let id = summary.record.session_id.as_str();
        if claimed.contains(id) || skip(&summary.record) {
            continue;
        }
        threads.extend(stored_thread(id, None, &[summary], models));
    }
    threads.sort_by_key(|thread| std::cmp::Reverse(thread.updated_at_ms));
    threads
}

/// The open threads in a session of Antigravity's, which only the registry knows of.
/// `kept_at` is when what a session's thread showed was last kept, in Unix milliseconds.
pub(crate) fn antigravity_threads(
    registry: &Registry,
    models: &[ModelEntry],
    kept_at: impl Fn(&str) -> Option<u64>,
) -> Vec<StoredThread> {
    let open = registry.threads.iter().filter(|(_, entry)| !entry.closed);
    open.filter_map(|(id, entry)| {
        let session = entry.antigravity.as_deref()?;
        let (harness, model, effort) = restored_settings(entry.settings.as_ref()?, models);
        let created_at = created_at(id).unwrap_or_default();
        Some(StoredThread {
            id: id.clone(),
            workspace: entry.workspace.clone(),
            title: entry.title.clone().unwrap_or_else(|| UNTITLED.into()),
            session_ids: entry.sessions.clone(),
            sessions: Vec::new(),
            harness,
            model,
            effort,
            created_at,
            updated_at_ms: kept_at(session).unwrap_or(created_at * 1000),
        })
    })
    .collect()
}

/// When thread `id`, a UUIDv7, was created, in Unix seconds.
fn created_at(id: &str) -> Option<u64> {
    let created = uuid::Uuid::try_parse(id).ok()?.get_timestamp()?;
    Some(created.to_unix().0)
}

/// The harness, model and effort a thread was last set to, with an effort the model takes.
fn restored_settings(
    saved: &ThreadSettings,
    models: &[ModelEntry],
) -> (HarnessKind, String, EffortLevel) {
    let effort = model_entry(models, saved.harness, &saved.model)
        .map_or(saved.effort, |m| m.normalize_effort(saved.effort));
    (saved.harness, saved.model.clone(), effort)
}

/// The title of a thread nothing names.
const UNTITLED: &str = "(no prompt yet)";

fn stored_thread(
    id: &str,
    workspace: Option<PathBuf>,
    found: &[&SessionSummary],
    models: &[ModelEntry],
) -> Option<StoredThread> {
    let sessions: Vec<StoredSession> = found
        .iter()
        .filter_map(|summary| {
            let record = &summary.record;
            let family = record.model.family();
            let harness = harness_of(&family)?;
            let model = record.model.as_str().to_owned();
            let label = format!(
                "{} · {}",
                harness.label(),
                model_name(models, harness, &model)
            );
            Some(StoredSession {
                id: record.session_id.clone(),
                family,
                harness,
                model,
                label,
                updated_at: record.updated_at_ms / 1000,
            })
        })
        .collect();
    let last = found.last()?;
    let workspace = workspace.or_else(|| last.record.workspace.clone())?;
    let (harness, model, effort) = settings_of(models, &last.record)?;
    Some(StoredThread {
        id: id.to_owned(),
        workspace,
        title: title(found),
        session_ids: sessions.iter().map(|s| s.id.clone()).collect(),
        sessions,
        harness,
        model,
        effort,
        created_at: found.first()?.record.created_at_ms / 1000,
        updated_at_ms: found
            .iter()
            .map(|summary| summary.record.updated_at_ms)
            .max()?,
    })
}

/// The title the CLI shows for a thread's sessions: the newest session's title, else the
/// first prompt's first line.
fn title(found: &[&SessionSummary]) -> String {
    let titled = found.iter().rev().find_map(|summary| {
        summary
            .record
            .title
            .as_deref()
            .and_then(armada_proto::normalize_title)
    });
    titled
        .or_else(|| {
            let preview = found.first()?.preview.as_deref()?;
            armada_proto::prompt_title(preview)
        })
        .unwrap_or_else(|| UNTITLED.into())
}

/// A stored session's harness, model and effort as its thread shows them: the effort is
/// the session's initial thinking level, or the model's default.
pub(crate) fn settings_of(
    models: &[ModelEntry],
    record: &SessionRecord,
) -> Option<(HarnessKind, String, EffortLevel)> {
    let harness = harness_of(&record.model.family())?;
    let model = record.model.as_str().to_owned();
    let entry = model_entry(models, harness, &model);
    let effort = match &record.initial {
        Some(initial) => {
            let effort = effort_from_thinking(initial.thinking);
            entry.map_or(effort, |entry| entry.normalize_effort(effort))
        }
        None => entry.map_or_else(
            || {
                let capabilities = record.model.capabilities(ModelTransport::Native);
                effort_from_thinking(capabilities.default_thinking())
            },
            |entry| entry.default_effort,
        ),
    };
    Some((harness, model, effort))
}

/// The items of a later session of a thread that are new: a session the thread switched
/// to may replay the history it inherited, so when its prompts start with every prompt
/// shown so far (`shown`), the items up to the next new prompt are dropped. Notes
/// Nanocode injected as user items don't count as prompts.
pub(crate) fn new_items(shown: &[&str], items: Vec<TranscriptItem>) -> Vec<TranscriptItem> {
    if shown.is_empty() {
        return items;
    }
    let mut prompts = 0;
    for (at, item) in items.iter().enumerate() {
        let TranscriptItem::User(text) = item else {
            continue;
        };
        if !crate::parts::is_prompt(text) {
            continue;
        }
        if prompts == shown.len() {
            return items.into_iter().skip(at).collect();
        }
        let said = crate::threads::received(text).map_or(text.as_str(), |(_, said)| said);
        if shown[prompts] != said {
            return items;
        }
        prompts += 1;
    }
    // Only the inherited history (or less): nothing new, unless the prompts differed.
    if prompts == shown.len() {
        Vec::new()
    } else {
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ThreadEntry;
    use nanocode::ModelSelection;

    fn stored(
        id: &str,
        model: ModelSelection,
        title: Option<&str>,
        updated: u64,
    ) -> SessionSummary {
        let mut record = nanocode::durability::SessionRecord::root(
            id,
            model,
            Some(PathBuf::from("/src/armada")),
        );
        record.title = title.map(str::to_owned);
        record.created_at_ms = updated - 1_000;
        record.updated_at_ms = updated;
        SessionSummary {
            record,
            preview: Some("Fix the flaky build\nand more".into()),
        }
    }

    fn selection(model: &str) -> ModelSelection {
        crate::models::model_selection(HarnessKind::Codex, model).unwrap()
    }

    #[test]
    fn session_without_catalog_entry_uses_native_default_effort() {
        let session = stored("legacy", selection("custom-model"), None, 2_000);
        let (_, _, effort) = settings_of(&[], &session.record).unwrap();
        assert_eq!(effort, EffortLevel::Low);
    }

    #[test]
    fn sessions_group_into_registry_threads_and_closed_ones_stay_out() {
        let listed = [
            stored("s3", selection("gpt-6.2-astra"), None, 3_000_000),
            stored("s2", selection("gpt-6.2-astra"), None, 2_000_000),
            stored(
                "s1",
                selection("gpt-6.2-astra"),
                Some("Old title"),
                1_000_000,
            ),
            stored("lone", selection("gpt-6.2-astra"), None, 500_000),
            stored("gone", selection("gpt-6.2-astra"), None, 400_000),
        ];
        let mut registry = Registry::default();
        let entry = |sessions: &[&str], title: Option<&str>, closed| ThreadEntry {
            workspace: "/src/armada".into(),
            sessions: sessions.iter().map(|s| (*s).to_owned()).collect(),
            antigravity: None,
            title: title.map(str::to_owned),
            title_chosen: false,
            closed,
            dropped: Vec::new(),
            settings: None,
            archived: false,
            seen_at: None,
            attachments: Default::default(),
            steers: Default::default(),
            changes: std::collections::BTreeMap::new(),
            parent: None,
            context_tokens: None,
            used: armada_proto::CallUse::default(),
            calls: 0,
        };
        registry.threads.insert(
            "t".into(),
            entry(&["s1", "s2", "s3"], Some("Release prep"), false),
        );
        registry
            .threads
            .insert("closed".into(), entry(&["gone"], None, true));
        let threads = group_threads(&listed, &registry, &[], |_| false);
        let shape: Vec<_> = threads
            .iter()
            .map(|t| (t.id.as_str(), t.title.as_str(), t.sessions.len()))
            .collect();
        assert_eq!(
            shape,
            [("t", "Release prep", 3), ("lone", "Fix the flaky build", 1)]
        );
        assert_eq!(threads[0].created_at, 999);
        assert_eq!(threads[0].sessions[0].id, "s1");

        // A session that is already shown stays out of the regrouping.
        let threads = group_threads(&listed, &registry, &[], |r| r.session_id == "lone");
        assert_eq!(threads.len(), 1);

        // A session a thread rolled back away from comes back as neither its history nor
        // a thread of its own.
        let t = registry.threads.get_mut("t").unwrap();
        t.sessions = vec!["s1".into(), "s3".into()];
        t.dropped = vec!["s2".into()];
        let threads = group_threads(&listed, &registry, &[], |_| false);
        let ids: Vec<_> = threads.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["t", "lone"]);
        assert_eq!(threads[0].session_ids, ["s1", "s3"]);

        // The settings the thread was last set to win over its last session's initial ones.
        registry.threads.get_mut("t").unwrap().settings = Some(crate::registry::ThreadSettings {
            harness: HarnessKind::Codex,
            model: "gpt-6.2-astra".into(),
            effort: EffortLevel::Low,
        });
        let threads = group_threads(&listed, &registry, &[], |_| false);
        assert_eq!(threads[0].effort, EffortLevel::Low);
        assert_eq!(threads[0].model, "gpt-6.2-astra");
    }

    #[test]
    fn a_later_session_drops_the_history_it_inherited() {
        let user = |t: &str| TranscriptItem::User(t.into());
        let said = |t: &str| TranscriptItem::Assistant(t.into());
        let inherited = vec![
            user("one"),
            said("1"),
            user("two"),
            said("2"),
            user("three"),
            said("3"),
        ];
        assert_eq!(
            new_items(&["one", "two"], inherited.clone()),
            [user("three"), said("3")]
        );
        // A session without the history keeps everything.
        assert_eq!(new_items(&["zero"], inherited.clone()), inherited);
        assert_eq!(new_items(&[], inherited.clone()), inherited);
        // Nothing past the inherited prompts: nothing new.
        assert!(new_items(&["one", "two", "three"], inherited).is_empty());
    }
}
