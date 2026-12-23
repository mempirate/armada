//! What Armada keeps beside Nanocode's session store, in `threads.json` in the daemon's
//! home: which sessions make up each thread (a thread moves to a new session when it
//! switches harness), thread titles, closed threads, and the workspaces clients opened.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use armada_proto::{Attachment, CallUse, EffortLevel, HarnessKind, TurnChanges};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Registry {
    #[serde(default)]
    pub(crate) workspaces: BTreeSet<PathBuf>,
    /// By thread id.
    #[serde(default)]
    pub(crate) threads: BTreeMap<String, ThreadEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ThreadEntry {
    pub(crate) workspace: PathBuf,
    /// Oldest first; the thread continues the last one.
    pub(crate) sessions: Vec<String>,
    /// The session of Antigravity's the thread is in instead of one of Nanocode's. What the
    /// thread shows is kept in the [`crate::forks::ForkStore`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) antigravity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    /// Whether the user typed the title, rather than it coming from the first prompt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) title_chosen: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) closed: bool,
    /// Sessions the thread rolled back away from (or past, on an edit): kept in Nanocode's
    /// store, but neither the thread's history nor threads of their own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) dropped: Vec<String>,
    /// The harness, model and effort the thread was last set to. A Nanocode session's
    /// record only keeps the settings it started with, so a restart restores these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) settings: Option<ThreadSettings>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) archived: bool,
    /// When the user last viewed the thread, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) seen_at: Option<u64>,
    /// The images of the thread's prompts, by the prompt's place among the thread's user
    /// messages: Nanocode's transcripts keep only a prompt's text.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) attachments: BTreeMap<usize, Vec<Attachment>>,
    /// The thread's steers (see [`armada_proto::ChatMessage::steered`]) by their place
    /// among its user messages, with their text: Nanocode's transcripts don't tell them
    /// from prompts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) steers: BTreeMap<usize, String>,
    /// What the thread's turns changed (see [`armada_proto::ChatMessage::changes`]), by how
    /// many user messages came before their end.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) changes: BTreeMap<usize, TurnChanges>,
    /// The thread this one was forked from (see [`armada_proto::ThreadSnapshot::parent`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent: Option<String>,
    /// How many tokens the thread's context held (see
    /// [`armada_proto::ThreadSnapshot::context_tokens`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context_tokens: Option<u64>,
    /// What all of the thread's model calls used, and how many they were (see
    /// [`armada_proto::ContextReport::total`]).
    #[serde(default, skip_serializing_if = "is_default")]
    pub(crate) used: CallUse,
    #[serde(default, skip_serializing_if = "is_default")]
    pub(crate) calls: u64,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ThreadSettings {
    pub(crate) harness: HarnessKind,
    pub(crate) model: String,
    pub(crate) effort: EffortLevel,
}

impl Registry {
    /// Reads the registry at `path`; a missing file is an empty registry, and one that
    /// isn't valid JSON is set aside (as `threads.json.corrupt`) for an empty one. A file
    /// that can't be read, or set aside, is an error: starting empty would save over it.
    pub(crate) fn load(path: &Path) -> std::io::Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                let message = format!("reading {}: {err}", path.display());
                return Err(std::io::Error::new(err.kind(), message));
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(registry) => Ok(registry),
            Err(err) => {
                let aside = path.with_extension("json.corrupt");
                std::fs::rename(path, &aside).map_err(|rename| {
                    let message = format!(
                        "{} is not valid JSON ({err}), and moving it to {} failed: {rename}",
                        path.display(),
                        aside.display()
                    );
                    std::io::Error::new(rename.kind(), message)
                })?;
                eprintln!(
                    "armadad: {} is not valid JSON ({err}); moved it to {}",
                    path.display(),
                    aside.display()
                );
                Ok(Self::default())
            }
        }
    }
}

/// Saves registry snapshots on a thread of its own, so the daemon never waits on the disk.
/// Snapshots that queue up while one is written collapse into the newest.
pub(crate) struct RegistryWriter(Option<(mpsc::Sender<Registry>, std::thread::JoinHandle<()>)>);

impl RegistryWriter {
    pub(crate) fn spawn(path: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel::<Registry>();
        let thread = std::thread::spawn(move || {
            while let Ok(mut latest) = rx.recv() {
                latest = rx.try_iter().last().unwrap_or(latest);
                let bytes = serde_json::to_vec_pretty(&latest).map_err(Into::into);
                if let Err(err) = bytes.and_then(|bytes| crate::write_atomic(&path, &bytes)) {
                    eprintln!("armadad: saving {}: {err}", path.display());
                }
            }
        });
        Self(Some((tx, thread)))
    }

    /// Waits for the snapshots sent so far to be saved; later ones are dropped.
    pub(crate) fn finish(&mut self) {
        if let Some((tx, thread)) = self.0.take() {
            drop(tx);
            let _ = thread.join();
        }
    }

    /// A writer that saves nothing.
    #[cfg(test)]
    pub(crate) const fn disabled() -> Self {
        Self(None)
    }

    pub(crate) fn save(&self, registry: &Registry) {
        if let Some((tx, _)) = &self.0 {
            let _ = tx.send(registry.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_loads_and_sets_a_corrupt_file_aside() {
        let dir = std::env::temp_dir().join(format!("armadad-registry-{}", armada_proto::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("threads.json");
        assert_eq!(Registry::load(&path).unwrap(), Registry::default());

        let mut registry = Registry::default();
        registry.workspaces.insert("/src/armada".into());
        registry.threads.insert(
            "t".into(),
            ThreadEntry {
                workspace: "/src/armada".into(),
                sessions: vec!["a".into(), "b".into()],
                antigravity: Some("c".into()),
                title: Some("Release prep".into()),
                title_chosen: true,
                closed: false,
                dropped: Vec::new(),
                settings: None,
                archived: true,
                seen_at: Some(1_797_000_000),
                attachments: BTreeMap::from([(
                    1,
                    vec![Attachment {
                        id: armada_proto::new_id(),
                        name: "shot.png".into(),
                        mime: "image/png".into(),
                    }],
                )]),
                steers: BTreeMap::from([(2, "Also check the docs".into())]),
                changes: BTreeMap::new(),
                parent: Some("t0".into()),
                context_tokens: Some(84_000),
                used: CallUse::default(),
                calls: 0,
            },
        );
        crate::write_atomic(&path, &serde_json::to_vec(&registry).unwrap()).unwrap();
        assert_eq!(Registry::load(&path).unwrap(), registry);

        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(Registry::load(&path).unwrap(), Registry::default());
        assert!(dir.join("threads.json.corrupt").exists());

        // A registry that can't be read is an error, and stays where it is.
        let unreadable = dir.join("unreadable.json");
        std::fs::create_dir(&unreadable).unwrap(); // reading a directory fails
        assert!(Registry::load(&unreadable).is_err());
        assert!(unreadable.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
