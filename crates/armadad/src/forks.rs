//! Keeps what a thread shows that Nanocode's store doesn't have on its own.
//!
//! A session [`Agent::fork`] makes stores its own turns in the gate log, but two things are
//! still kept in files under `$ARMADA_HOME/forks`:
//! - Codex forks write nothing before their first turn, and both harnesses still reject manual
//!   compaction until a first turn finishes (#1619): `<session>.checkpoint.json` is what to
//!   resume an unpersisted fork from if armadad restarts before then ([`ForkStore::save_checkpoint`])
//!   and marks a fork as unstarted.
//! - `<session>.json` holds the messages shown before the fork (with `covers` skipping any
//!   inherited items Nanocode already seeded into the fork's transcript, such as Claude forks).
//!
//! A session's transcript also starts over when it's compacted, by the user or by itself:
//! `<session>.json` then holds what the thread showed by then ([`Kept`]).
//!
//! Antigravity's sessions aren't in Nanocode's store at all: `<session>.json` holds all their
//! thread shows, written as each turn starts and ends.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use armada_proto::ChatMessage;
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
    /// compaction left in it, or inherited history Nanocode seeded into a fork (e.g. Claude).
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

    /// Saves a checkpoint of the just forked `fork`, so it comes back if armadad restarts
    /// before its first turn.
    pub(crate) async fn save_checkpoint(&self, fork: &Agent) -> Result<(), String> {
        let checkpoint = fork
            .checkpoint()
            .await
            .and_then(|checkpoint| checkpoint.to_json())
            .map_err(|err| err.to_string())?;
        self.write(
            self.checkpoint_path(fork.session_id()),
            checkpoint.as_bytes(),
        )
        .map_err(|err| format!("saving the fork: {err}"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use armada_proto::{ContextKind, HarnessKind, new_id};
    use nanocode::claude::transport::{
        HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport,
    };
    use nanocode::codex::transport::host::{
        ConnectedHost, HostConnectRequest, HostConnectionMetadata, HostError, HostFuture,
        HostHttpBody, HostHttpResponse, HostTransport,
    };
    use nanocode::codex::{OpenAiAuth, ResponsesTransport};
    use nanocode::{
        Claude, ClaudeClient, ClaudeModel, Codex, ForkRequest, Model, OpenAi, PromptRequest,
        Thinking, gates,
    };
    use nanocode_http::types::{HeaderMap, StatusCode};

    use crate::agents::{brief, harnesses};
    use crate::context::Requests;
    use crate::openrouter::OpenRouter;
    use crate::parts::{TurnEvent, decode_event};

    /// What the stand-ins were sent, oldest first.
    type Sent = Arc<Mutex<Vec<String>>>;

    struct FakeClaude(AtomicUsize, Sent);
    impl HttpTransport for FakeClaude {
        fn post(&self, req: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
            self.1.lock().unwrap().push(req.body);
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            let sse = format!(
                concat!(
                    "event: message_start\n",
                    "data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_{n}\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-5-5\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{{\"input_tokens\":10,\"output_tokens\":1}}}}}}\n\n",
                    "event: content_block_start\n",
                    "data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
                    "event: content_block_delta\n",
                    "data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"reply {n}\"}}}}\n\n",
                    "event: content_block_stop\n",
                    "data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
                    "event: message_delta\n",
                    "data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":2}}}}\n\n",
                    "event: message_stop\n",
                    "data: {{\"type\":\"message_stop\"}}\n\n"
                ),
                n = n
            );
            let mut headers = HeaderMap::new();
            headers.insert("content-type", "text/event-stream".parse().unwrap());
            let body = Box::pin(nanocode_sync::stream::once(
                async move { Ok(sse.into_bytes()) },
            ));
            Box::pin(async move { Ok(HttpResponse::new(StatusCode::OK, headers, body)) })
        }
    }

    struct OnceBody(Option<Vec<u8>>);
    impl HostHttpBody for OnceBody {
        fn next(&mut self) -> HostFuture<'_, Result<Option<Vec<u8>>, HostError>> {
            let bytes = self.0.take();
            Box::pin(async move { Ok(bytes) })
        }
    }

    struct FakeCodex(AtomicUsize, Sent);
    impl HostTransport for FakeCodex {
        fn connect<'a>(
            &'a self,
            _request: HostConnectRequest<'a>,
        ) -> HostFuture<'a, Result<ConnectedHost, HostError>> {
            Box::pin(async { Err(HostError::new("ws disabled")) })
        }
        fn http<'a>(
            &'a self,
            _request: HostConnectRequest<'a>,
            body: &'a str,
        ) -> HostFuture<'a, Result<HostHttpResponse, HostError>> {
            self.1.lock().unwrap().push(body.to_owned());
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            let sse = format!(
                concat!(
                    "event: response.created\n",
                    "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_{n}\",\"object\":\"response\",\"status\":\"in_progress\",\"output\":[]}}}}\n\n",
                    "event: response.output_item.added\n",
                    "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"id\":\"item_{n}\",\"type\":\"message\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}}}\n\n",
                    "event: response.output_text.delta\n",
                    "data: {{\"type\":\"response.output_text.delta\",\"item_id\":\"item_{n}\",\"output_index\":0,\"content_index\":0,\"delta\":\"reply {n}\"}}\n\n",
                    "event: response.output_item.done\n",
                    "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"id\":\"item_{n}\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"reply {n}\",\"annotations\":[]}}]}}}}\n\n",
                    "event: response.completed\n",
                    "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_{n}\",\"object\":\"response\",\"status\":\"completed\",\"output\":[{{\"id\":\"item_{n}\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"reply {n}\",\"annotations\":[]}}]}}],\"usage\":{{\"input_tokens\":10,\"output_tokens\":2,\"total_tokens\":12}}}}}}\n\n"
                ),
                n = n
            );
            Box::pin(async move {
                Ok(HostHttpResponse {
                    body: Box::new(OnceBody(Some(sse.into_bytes()))),
                    metadata: HostConnectionMetadata::new(200),
                })
            })
        }
        fn sleep<'a>(&'a self, _session_id: &'a str, _duration: Duration) -> HostFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    async fn test_runtime(
        dir: &std::path::Path,
        gate_store: gates::SharedGates,
        requests: Requests,
        sent: Sent,
    ) -> (
        Nanocode,
        nanocode::durability::SessionStore,
        gates::GateLogs,
    ) {
        let (store, logs) = gates::gate_sessions(
            gate_store,
            Arc::new(gates::ClaudeExtract::new(Vec::new())),
        );
        let store = nanocode::session_store(store).unwrap();
        let claude = ClaudeClient::with_api_key("https://example.invalid/v1/messages", "sk-test")
            .with_transport(FakeClaude(AtomicUsize::new(0), Arc::clone(&sent)))
            .with_http_layer(requests);
        let openai = OpenAi::builder(OpenAiAuth::api_key("sk-test"))
            .api_base_url("https://example.invalid/v1")
            .transport(ResponsesTransport::Https)
            .host_transport(FakeCodex(AtomicUsize::new(0), sent))
            .build()
            .unwrap();
        let (codex, claude) = harnesses(openai, claude, &OpenRouter::default(), &SURFACE.into());
        let runtime = Nanocode::builder()
            .workspace(dir)
            .claude(claude)
            .openai(codex)
            .without_cua()
            .runner_management(false)
            .durability(store.clone())
            .gate_turns(Arc::clone(logs.facts()))
            .thinking(Thinking::Low)
            .build_async()
            .await
            .unwrap();
        (runtime, store, logs)
    }

    const SURFACE: &str = "# Where your replies show\nIn Armada.";

    #[test]
    fn agents_keep_their_own_system_prompt_and_learn_the_rest_once() {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        exec.block_on(async {
            for harness in [HarnessKind::Claude, HarnessKind::Codex] {
                let name = harness.id();
                let dir =
                    std::env::temp_dir().join(format!("armada-brief-test-{name}-{}", new_id()));
                std::fs::create_dir_all(&dir).unwrap();
                let gate_store = gates::home_gates(&dir).await.unwrap();
                let sent = Sent::default();
                let runtime = test_runtime(&dir, gate_store, Requests::default(), sent.clone());
                let (rt, _store, _logs) = runtime.await;
                let (agent, _events) = if harness == HarnessKind::Claude {
                    let spawn = rt.spawn().backend::<Claude>();
                    spawn.model(ClaudeModel::Sonnet55).build().await.unwrap()
                } else {
                    let spawn = rt.spawn().backend::<Codex>();
                    spawn.model(Model::Luna).build().await.unwrap()
                };
                let old = "## Skills\n- old";
                for (prompt, skills) in [
                    ("prompt-1", Some(old)),
                    ("prompt-2", Some(old)),
                    ("prompt-3", Some("## Skills\n- new")),
                    ("prompt-4", None),
                ] {
                    brief(&agent, harness, SURFACE, skills, None).await.unwrap();
                    let turn = agent.prompt(PromptRequest::new(prompt)).await.unwrap();
                    turn.result().await.unwrap();
                }
                let sent = sent.lock().unwrap().clone();
                let last = sent.last().expect("a request");
                assert!(last.contains("prompt-4"), "{name}");
                // Each list once, where it was news: what came before stays as it was sent.
                let at = |text: &str| {
                    assert_eq!(last.matches(text).count(), 1, "{name}: {text}");
                    last.find(text)
                };
                assert!(
                    at("- old") < at("prompt-2") && at("prompt-2") < at("- new"),
                    "{name}"
                );
                assert_eq!(last.matches("Where your replies show").count(), 1, "{name}");
                let own = match harness {
                    HarnessKind::Claude => "You are an agent working with the user",
                    _ => "You are Codex",
                };
                assert!(last.contains(own), "{name} keeps its own prompt");
                rt.shutdown().await.unwrap();
                let _ = std::fs::remove_dir_all(&dir);
            }
        });
    }

    #[test]
    fn claudes_requests_are_weighed_for_the_call_that_sent_them() {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        exec.block_on(async {
            let dir = std::env::temp_dir().join(format!("armada-weigh-test-{}", new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            let gate_store = gates::home_gates(&dir).await.unwrap();
            let requests = Requests::default();
            let (rt, _store, _logs) =
                test_runtime(&dir, gate_store, requests.clone(), Sent::default()).await;
            let (agent, mut events) = rt
                .spawn()
                .backend::<Claude>()
                .model(ClaudeModel::Sonnet55)
                .build()
                .await
                .unwrap();
            let turn = agent.prompt(PromptRequest::new("hello")).await.unwrap();
            turn.result().await.unwrap();
            let (call, response) = loop {
                let event = events.recv().await.expect("the call's event");
                if let Some(TurnEvent::Call { call, response, .. }) =
                    decode_event(&event, &mut Default::default())
                {
                    break (call, response.expect("the response's id"));
                }
            };
            let mut weights = None;
            for _ in 0..200 {
                weights = requests.take(&response);
                if weights.is_some() {
                    break;
                }
                nanocode_executor::sleep(Duration::from_millis(10)).await;
            }
            let parts = weights.expect("the request's weights").scaled(call);
            let kinds: Vec<_> = parts.iter().map(|part| part.kind).collect();
            for kind in [
                ContextKind::System,
                ContextKind::Tools,
                ContextKind::Prompts,
            ] {
                assert!(kinds.contains(&kind), "{kinds:?}");
            }
            assert_eq!(parts.iter().map(|p| p.tokens).sum::<u64>(), 12);
            rt.shutdown().await.unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn forks_persist_directly_and_unstarted_forks_reopen_from_checkpoint() {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        exec.block_on(async {
            for is_claude in [true, false] {
                let name = if is_claude { "claude" } else { "codex" };
                let dir =
                    std::env::temp_dir().join(format!("armada-fork-test-{name}-{}", new_id()));
                std::fs::create_dir_all(&dir).unwrap();
                let forks = ForkStore::new(dir.join("forks"));
                let gate_store = gates::home_gates(&dir).await.unwrap();

                // 1) A forked agent stores its own turns directly without close+resume.
                let (rt, store, logs) = test_runtime(
                    &dir,
                    Arc::clone(&gate_store),
                    Requests::default(),
                    Sent::default(),
                )
                .await;
                let (parent, _ev) = if is_claude {
                    rt.spawn()
                        .backend::<Claude>()
                        .model(ClaudeModel::Sonnet55)
                        .build()
                        .await
                        .unwrap()
                } else {
                    rt.spawn()
                        .backend::<Codex>()
                        .model(Model::Luna)
                        .build()
                        .await
                        .unwrap()
                };
                let t1 = parent
                    .prompt(PromptRequest::new("hello parent").request_id(new_id()))
                    .await
                    .unwrap();
                parent.acknowledge().await.unwrap();
                let res1 = t1.result().await.unwrap();
                parent.flush().await.unwrap();

                let (fork, _fev) = parent.fork(ForkRequest::at_turn(&res1)).await.unwrap();
                let fork_id = fork.session_id().to_owned();
                forks.save_checkpoint(&fork).await.unwrap();
                assert!(forks.unstarted_since(&fork_id).is_some());
                // Manual compaction before a first turn is rejected without losing the fork.
                assert!(fork.compact().await.is_err());

                let t2 = fork
                    .prompt(PromptRequest::new("hello fork").request_id(new_id()))
                    .await
                    .unwrap();
                fork.acknowledge().await.unwrap();
                t2.result().await.unwrap();
                fork.flush().await.unwrap();
                forks.started(&fork_id);
                assert!(logs.holds(&fork_id).await.unwrap());
                assert!(forks.unstarted_since(&fork_id).is_none());

                // 2) An unstarted fork survives a restart under its own id: Claude persists
                // inherited history directly into the gate log (#1688), while Codex still
                // needs `ForkStore::reopen` from its saved checkpoint until its first turn.
                let (unstarted, _uev) = parent.fork(ForkRequest::latest()).await.unwrap();
                let unstarted_id = unstarted.session_id().to_owned();
                let family = unstarted.harness_family();
                forks.save_checkpoint(&unstarted).await.unwrap();
                unstarted.flush().await.unwrap();
                let catalog = crate::SessionCatalog::new(Arc::clone(&gate_store));
                let covered = catalog
                    .transcript(&unstarted_id, &family)
                    .await
                    .map(|items| items.len())
                    .unwrap_or(0);
                rt.shutdown().await.unwrap();
                drop((rt, store, logs));

                let (rt2, store2, _logs2) = test_runtime(
                    &dir,
                    Arc::clone(&gate_store),
                    Requests::default(),
                    Sent::default(),
                )
                .await;
                let listed = store2.list().await.unwrap();
                assert!(listed.iter().any(|s| s.record.session_id == fork_id));
                let (reopened_fork, _) = rt2.open_session(&fork_id).await.unwrap();
                assert_eq!(reopened_fork.session_id(), fork_id);

                let tip = gate_store
                    .tip(&gates::log::Session::new(&unstarted_id))
                    .await
                    .unwrap();
                let (resumed, _) = if is_claude {
                    assert!(
                        listed.iter().any(|s| s.record.session_id == unstarted_id),
                        "claude unstarted fork persists directly"
                    );
                    assert!(tip.is_some(), "claude unstarted fork has a gate tip");
                    assert!(covered > 0, "claude fork seeds inherited transcript items");
                    rt2.open_session(&unstarted_id).await.unwrap()
                } else {
                    assert!(
                        !listed.iter().any(|s| s.record.session_id == unstarted_id),
                        "codex unstarted fork is not listed before its first turn"
                    );
                    assert!(tip.is_none(), "codex unstarted fork has no gate tip yet");
                    assert_eq!(covered, 0, "codex fork has no transcript items before first turn");
                    forks.reopen(&rt2, &unstarted_id).await.unwrap().unwrap()
                };
                assert_eq!(resumed.session_id(), unstarted_id);
                let t3 = resumed
                    .prompt(PromptRequest::new("after restart").request_id(new_id()))
                    .await
                    .unwrap();
                resumed.acknowledge().await.unwrap();
                t3.result().await.unwrap();
                resumed.flush().await.unwrap();
                forks.started(&unstarted_id);
                rt2.shutdown().await.unwrap();
                drop((rt2, store2));

                // After that turn, the fork is stored, opens normally, and skipping `covered`
                // replays only the post-restart turn without duplicating inherited messages.
                let (rt3, store3, _logs3) = test_runtime(
                    &dir,
                    Arc::clone(&gate_store),
                    Requests::default(),
                    Sent::default(),
                )
                .await;
                assert!(
                    store3
                        .list()
                        .await
                        .unwrap()
                        .iter()
                        .any(|s| s.record.session_id == unstarted_id)
                );
                assert!(rt3.open_session(&unstarted_id).await.is_ok());
                let after_items = catalog.transcript(&unstarted_id, &family).await.unwrap();
                let new_items = &after_items[covered..];
                assert!(
                    !new_items.is_empty(),
                    "{name}: post-restart turn appears after skipping {covered} covered items"
                );
                assert!(
                    !format!("{new_items:?}").contains("hello parent"),
                    "{name}: pre-fork prompt must not duplicate after skipping {covered} covered items"
                );
                assert!(
                    format!("{new_items:?}").contains("after restart"),
                    "{name}: post-restart prompt appears in replayed items"
                );
                rt3.shutdown().await.unwrap();

                let _ = std::fs::remove_dir_all(&dir);
            }
        });
    }

    #[test]
    fn manual_compaction_forwards_instructions_and_cross_harness_switch_reopens() {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        exec.block_on(async {
            for is_claude in [true, false] {
                let name = if is_claude { "claude" } else { "codex" };
                let dir =
                    std::env::temp_dir().join(format!("armada-compact-test-{name}-{}", new_id()));
                std::fs::create_dir_all(&dir).unwrap();
                let gate_store = gates::home_gates(&dir).await.unwrap();
                let sent = Sent::default();
                let (rt, _store, _logs) = test_runtime(
                    &dir,
                    Arc::clone(&gate_store),
                    Requests::default(),
                    Arc::clone(&sent),
                )
                .await;
                let (agent, _ev) = if is_claude {
                    rt.spawn()
                        .backend::<Claude>()
                        .model(ClaudeModel::Sonnet55)
                        .build()
                        .await
                        .unwrap()
                } else {
                    rt.spawn()
                        .backend::<Codex>()
                        .model(Model::Luna)
                        .build()
                        .await
                        .unwrap()
                };
                let turn = agent
                    .prompt(PromptRequest::new("hello").request_id(new_id()))
                    .await
                    .unwrap();
                agent.acknowledge().await.unwrap();
                turn.result().await.unwrap();
                let before = sent.lock().unwrap().len();
                agent.compact_with("keep ZEBRA").await.unwrap();
                agent.flush().await.unwrap();
                let after = sent.lock().unwrap().clone();
                let compaction = &after[before..];
                assert!(!compaction.is_empty(), "{name}: sent compaction request");
                assert!(
                    compaction.iter().all(|req| req.contains("keep ZEBRA")),
                    "{name}: instructions forwarded to every compaction request"
                );

                // Cross-harness switch works without a custom combined extractor.
                let next_model: nanocode::ModelSelection = if is_claude {
                    Model::Luna.into()
                } else {
                    ClaudeModel::Sonnet55.into()
                };
                let (switched, _sev) = rt
                    .switch(&agent, next_model, Some(Thinking::Low))
                    .await
                    .unwrap();
                let switched_id = switched.session_id().to_owned();
                let turn2 = switched
                    .prompt(PromptRequest::new("after switch").request_id(new_id()))
                    .await
                    .unwrap();
                switched.acknowledge().await.unwrap();
                turn2.result().await.unwrap();
                switched.flush().await.unwrap();
                rt.shutdown().await.unwrap();

                let (rt2, _store2, _logs2) = test_runtime(
                    &dir,
                    Arc::clone(&gate_store),
                    Requests::default(),
                    Sent::default(),
                )
                .await;
                assert!(rt2.open_session(&switched_id).await.is_ok(), "{name}");
                rt2.shutdown().await.unwrap();
                let _ = std::fs::remove_dir_all(&dir);
            }
        });
    }
}
