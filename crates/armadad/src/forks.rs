//! Keeps forked sessions, which Nanocode doesn't store by itself
//! (https://github.com/nanocodexyz/nanocode/issues/1613).
//!
//! A session [`Agent::fork`] makes is never written to the gate log, though everything about
//! it reports success: it is gone when armadad exits. A session *resumed* from a checkpoint
//! is written, so each fork is resumed from its own ([`ForkStore::keep`]). That still leaves
//! two things out, kept in files under `$ARMADA_HOME/forks`:
//! - Nothing is written before the fork's first turn: `<session>.checkpoint.json` is what to
//!   resume it from until then.
//! - Its transcript starts at the fork: `<session>.json` holds the messages before it.
//!
//! Once a fork is stored like any other session, that part can go.
//!
//! A session's transcript also starts over when it's compacted, by the user or by itself:
//! `<session>.json` then holds what the thread showed by then ([`Kept`]).
//!
//! Antigravity's sessions aren't in Nanocode's store at all: `<session>.json` holds all their
//! thread shows, written as each turn starts and ends.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use armada_proto::{ChatMessage, new_id};
use nanocode::{Agent, AgentEvents, Nanocode, SessionCheckpoint};
use serde::{Deserialize, Serialize};

use crate::parts::finish_message;

#[derive(Clone, Debug)]
pub(crate) struct ForkStore {
    dir: PathBuf,
}

/// What a thread showed that its session's transcript doesn't have.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "Stored")]
pub(crate) struct Kept {
    pub(crate) messages: Vec<ChatMessage>,
    /// How many items the transcript starts with that `messages` cover already: what a
    /// compaction left in it. A fork's has none.
    pub(crate) covers: usize,
    /// Where a session of Antigravity's can be forked from right after a turn, by the id of
    /// the turn's last message. They outlast armadad, unlike Nanocode's.
    pub(crate) points: BTreeMap<String, String>,
}

/// [`Kept`] on its way to be stored: a thread's messages can be many, so not a copy.
#[derive(Serialize)]
pub(crate) struct Keep<'a> {
    pub(crate) messages: &'a [ChatMessage],
    pub(crate) covers: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) points: BTreeMap<&'a str, &'a str>,
}

/// [`Kept`] as stored: at first, only forks were, as a list of messages.
#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Fork(Vec<ChatMessage>),
    Kept {
        messages: Vec<ChatMessage>,
        covers: usize,
        #[serde(default)]
        points: BTreeMap<String, String>,
    },
}

impl From<Stored> for Kept {
    fn from(stored: Stored) -> Self {
        let (messages, covers, points) = match stored {
            Stored::Fork(messages) => (messages, 0, BTreeMap::new()),
            Stored::Kept {
                messages,
                covers,
                points,
            } => (messages, covers, points),
        };
        Self {
            messages,
            covers,
            points,
        }
    }
}

impl ForkStore {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    #[cfg(test)]
    pub(crate) fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    fn messages_path(&self, session: &str) -> PathBuf {
        self.dir.join(format!("{session}.json"))
    }

    fn checkpoint_path(&self, session: &str) -> PathBuf {
        self.dir.join(format!("{session}.checkpoint.json"))
    }

    fn write(&self, path: PathBuf, bytes: &[u8]) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        crate::write_atomic(&path, bytes)
    }

    /// Replaces the just forked `fork` with the same conversation in a session that lasts.
    pub(crate) async fn keep(
        &self,
        runtime: &Nanocode,
        fork: Agent,
    ) -> Result<(Agent, AgentEvents), String> {
        let checkpoint = fork.checkpoint().await;
        let forked = fork.session_id().to_owned();
        crate::agents::close_agent(fork).await;
        let checkpoint = checkpoint
            .and_then(|checkpoint| checkpoint.to_json())
            .map_err(|err| err.to_string())?;
        // Under an id of its own: Nanocode has the fork's log open already, and won't take
        // it up again. The id is new, so nothing in the conversation has it.
        let session = new_id();
        let checkpoint = checkpoint.replace(&forked, &session);
        self.write(self.checkpoint_path(&session), checkpoint.as_bytes())
            .map_err(|err| format!("saving the fork: {err}"))?;
        let resumed = resume(runtime, &checkpoint).await;
        if resumed.is_err() {
            self.started(&session);
        }
        resumed
    }

    /// Resumes the fork `session`, when it was kept and has had no finished turn.
    pub(crate) async fn reopen(
        &self,
        runtime: &Nanocode,
        session: &str,
    ) -> Option<Result<(Agent, AgentEvents), String>> {
        let checkpoint = std::fs::read_to_string(self.checkpoint_path(session)).ok()?;
        Some(resume(runtime, &checkpoint).await)
    }

    /// Whether fork `session` may not be in Nanocode's store yet, and since when, in Unix
    /// milliseconds.
    pub(crate) fn unstarted_since(&self, session: &str) -> Option<u64> {
        written_at(self.checkpoint_path(session))
    }

    /// When what `session`'s thread showed was last kept, in Unix milliseconds.
    pub(crate) fn kept_at(&self, session: &str) -> Option<u64> {
        written_at(self.messages_path(session))
    }

    /// Fork `session` finished a turn: Nanocode's store has it now.
    pub(crate) fn started(&self, session: &str) {
        let _ = std::fs::remove_file(self.checkpoint_path(session));
    }

    /// Keeps what the thread in `session` showed as the session was forked or compacted.
    pub(crate) fn save_messages(&self, session: &str, kept: &Keep<'_>) -> std::io::Result<()> {
        self.write(self.messages_path(session), &serde_json::to_vec(kept)?)
    }

    /// What was kept for `session`: `None` when it's neither a fork nor compacted.
    pub(crate) fn messages(&self, session: &str) -> Option<Kept> {
        let bytes = std::fs::read(self.messages_path(session)).ok()?;
        match serde_json::from_slice::<Kept>(&bytes) {
            Ok(mut kept) => {
                // Else only turns run since armadad started can be gone back to.
                for message in &mut kept.messages {
                    message.rewind_point = kept.points.contains_key(&message.id);
                    if message.streaming {
                        let stopped = "armadad stopped before this turn finished";
                        finish_message(message, Err(stopped.to_owned()), None);
                    }
                }
                Some(kept)
            }
            Err(err) => {
                eprintln!("armadad: reading the messages kept for session {session}: {err}");
                None
            }
        }
    }

    /// Forgets what was kept for `sessions`, which no thread is in any more.
    pub(crate) fn remove<'a>(&self, sessions: impl IntoIterator<Item = &'a String>) {
        for session in sessions {
            self.started(session);
            let _ = std::fs::remove_file(self.messages_path(session));
        }
    }
}

/// When the file at `path` was written, in Unix milliseconds, if there is one.
fn written_at(path: PathBuf) -> Option<u64> {
    let file = std::fs::metadata(path).ok()?;
    let modified = file.modified().unwrap_or_else(|_| SystemTime::now());
    let since = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    Some(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

async fn resume(runtime: &Nanocode, checkpoint: &str) -> Result<(Agent, AgentEvents), String> {
    let checkpoint = SessionCheckpoint::from_json(checkpoint).map_err(|err| err.to_string())?;
    let resumed = runtime.resume(checkpoint).await;
    resumed.map_err(|err| err.to_string())
}
