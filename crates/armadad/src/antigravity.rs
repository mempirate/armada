//! Antigravity threads: their turns, run by `agy` over ACP ([`crate::acp`]) and reported like
//! Nanocode's. See plans/ANTIGRAVITY.md.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use armada_proto::{EffortLevel, ToolKind, ToolState, b64, image_mime};
use nanocode::backend::Prompt;
use nanocode::codex::UserInput;
use nanocode_sync::mpsc::UnboundedReceiver;
use nanocode_sync::oneshot;
use serde_json::{Value, json};

use crate::acp::{self, Acp, AcpError, Incoming};
use crate::agents::{Forked, ONLY_READ, Point, SteerCommand, TaskUpdate, compact_note};
use crate::mcp::{self, ThreadServer, armada_tool};
use crate::parts::{TurnEvent, edit_paths, one_line, tool_part, truncate_output};

/// How long opening a session may take: about a second, unless `agy` hangs.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an interrupted turn gets to end.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How much of what a call wants to do its approval shows. Its start: what's cut is said.
const APPROVAL_LIMIT: usize = 64 * 1024;

/// What armadad gives every session it opens.
#[derive(Clone)]
pub(crate) struct Setup {
    /// What agents learn about the app their replies show in.
    pub(crate) instructions: Arc<str>,
    /// The thread tools; `None` when they couldn't be offered.
    pub(crate) threads: Option<ThreadServer>,
}

impl Setup {
    /// What opens a session for `thread`'s work in `workspace`: a new one, or a `resumed` one,
    /// which still has its instructions and would add them again.
    fn params(&self, thread: &str, workspace: &Path, resumed: bool) -> Value {
        let servers: Vec<Value> = self
            .threads
            .iter()
            .flat_map(|s| s.for_thread(thread))
            .collect();
        // Its tools are there from the start, rather than for the agent to look up.
        let mut meta = json!({
            "eagerMcpServers": [mcp::server_name(thread), mcp::artifacts_server_name(thread)]
        });
        if !resumed {
            meta["systemPrompt"] = json!({"append": &*self.instructions});
        }
        json!({"cwd": workspace, "mcpServers": servers, "_meta": {"antigravity": meta}})
    }
}

/// A thread's conversation in Antigravity, and the settings it goes on with.
pub(crate) struct Conversation {
    pub(crate) acp: Acp,
    pub(crate) setup: Setup,
    /// The thread's id.
    pub(crate) thread: String,
    /// The thread's session, or `None` to start one.
    pub(crate) session: Option<String>,
    pub(crate) workspace: PathBuf,
    pub(crate) model: String,
    pub(crate) effort: EffortLevel,
}

/// One Antigravity turn, run as its own task.
pub(crate) struct AntigravityTurn {
    pub(crate) conversation: Conversation,
    pub(crate) prompt: Prompt,
    /// What the thread said before, should the turn start a new session.
    pub(crate) recap: Option<String>,
    /// Compact passive notice when artifacts this thread previously saw changed.
    pub(crate) artifact_notice: Option<String>,
    /// What the user adds to the turn while it runs.
    pub(crate) steers: UnboundedReceiver<SteerCommand>,
    /// Resolves with `()` to interrupt the turn, or with an error when the thread is closed.
    pub(crate) cancel: oneshot::Receiver<()>,
}

impl Conversation {
    fn params(&self, resumed: bool) -> Value {
        self.setup.params(&self.thread, &self.workspace, resumed)
    }

    /// Opens the thread's session with its settings, or a new one when there's none (any
    /// more). Returns its id, and whether it's new.
    async fn open(&self, send: &impl Fn(TaskUpdate)) -> Result<(String, bool), String> {
        let session = self.session.as_deref();
        let mut opened = self.acp.open(session, self.params(session.is_some())).await;
        // Its conversation may have been deleted in `agy`: the thread goes on in a new one.
        if let (Err(AcpError::Refused { code: -32603, .. }), Some(id)) = (&opened, &self.session)
            && self.acp.is_gone(id).await
        {
            opened = self.acp.open(None, self.params(false)).await;
        }
        let session = opened.map_err(|err| err.to_string())?;
        let new = self.session.as_ref() != Some(&session);
        if new {
            send(TaskUpdate::Antigravity(session.clone()));
        }
        self.configure(&session).await?;
        Ok((session, new))
    }

    /// Opens `session`, which must still be there, with the thread's settings.
    async fn reopen(&self, session: &str) -> Result<(), String> {
        let opened = self.acp.open(Some(session), self.params(true)).await;
        opened.map_err(|err| err.to_string())?;
        self.configure(session).await
    }

    async fn configure(&self, session: &str) -> Result<(), String> {
        let configured = self.acp.configure(session, &self.model, self.effort.id());
        configured.await.map_err(|err| err.to_string())
    }
}

/// Waits for `opened` session, but not forever.
async fn in_time<T>(opened: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    let opened = nanocode_executor::timeout(OPEN_TIMEOUT, opened).await;
    opened.map_err(|_| "Antigravity (`agy`) doesn't answer".to_owned())?
}

/// Resolves once it's `by`; never without one.
async fn passed(by: Option<Instant>) {
    match by {
        Some(by) => nanocode_executor::sleep_until(by).await,
        None => std::future::pending().await,
    }
}

impl AntigravityTurn {
    pub(crate) async fn run(mut self, send: impl Fn(TaskUpdate)) {
        let mut feed = Feed::default();
        let (outcome, interrupted) = match self.turn(&send, &mut feed).await {
            Ok(interrupted) => (Ok(String::new()), interrupted),
            Err(message) => (Err(message), false),
        };
        send(TaskUpdate::TurnFinished {
            bound: None,
            outcome,
            interrupted,
            checkpoint: feed.last.map(Point::Antigravity),
        });
    }

    /// Runs the turn, and returns whether it was interrupted.
    async fn turn(&mut self, send: &impl Fn(TaskUpdate), feed: &mut Feed) -> Result<bool, String> {
        let acp = self.conversation.acp.clone();
        let (session, new) = in_time(self.conversation.open(send)).await?;
        match self.cancel.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => {}
            // Interrupted while the session opened: there's nothing to stop yet.
            Ok(()) => return Ok(true),
            Err(oneshot::error::TryRecvError::Closed) => {
                acp.close(&session);
                return Ok(true);
            }
        }

        let mut incoming = acp.listen(&session);
        let recap = self.recap.as_deref().filter(|_| new).map(text_block);
        let artifact_notice = self.artifact_notice.as_deref().map(text_block);
        let prompt = recap
            .into_iter()
            .chain(artifact_notice)
            .chain(blocks(&self.prompt))
            .collect();
        let prompted = acp.prompt(&session, prompt);
        // The turn's prompt and the steers after it, less the ones `agy` answered.
        let mut prompts = VecDeque::from([Prompted {
            number: prompted.map_err(|err| err.to_string())?,
            steer: None,
        }]);
        let mut accepted = HashSet::new();
        // Steers to pass on.
        let mut held: VecDeque<(String, Prompt)> = VecDeque::new();
        let reply = loop {
            if feed.takes_steers() {
                for (id, prompt) in held.drain(..) {
                    match acp.prompt(&session, blocks(&prompt).into()) {
                        Ok(number) => {
                            accepted.insert(id.clone());
                            prompts.push_back(Prompted {
                                number,
                                steer: Some(id),
                            });
                        }
                        // `agy` is gone, and the turn with it.
                        Err(_) => send(TaskUpdate::SteerRefused(id)),
                    }
                }
            }
            nanocode_sync::select! {
                message = incoming.recv() => {
                    let (number, reply) = match message {
                        Some(Incoming::Answer { prompt, reply }) => (prompt, reply),
                        Some(message) => {
                            self.receive(message, feed, send);
                            continue;
                        }
                        // armadad ended the process.
                        None => break Some(Err(acp::stopped())),
                    };
                    let Some(at) = prompts.iter().position(|p| p.number == number) else {
                        continue;
                    };
                    let answered = prompts.remove(at).and_then(|prompt| prompt.steer);
                    if prompts.is_empty() {
                        answered.into_iter().for_each(|id| feed.taken(id));
                        break Some(reply);
                    }
                    // The turn goes on with the others. `agy` may take ones that come together
                    // in either order.
                    if let (Err(err @ AcpError::Refused { .. }), Some(id)) = (&reply, &answered) {
                        accepted.remove(id);
                        send(TaskUpdate::Notice(format!(
                            "Could not steer the turn ({err}): the message runs after it"
                        )));
                        send(TaskUpdate::SteerRefused(id.clone()));
                    } else if !feed.stopping() {
                        let next = prompts.get_mut(at).and_then(|prompt| prompt.steer.take());
                        answered.into_iter().chain(next).for_each(|id| feed.taken(id));
                    }
                }
                Some(command) = self.steers.recv(), if !feed.stopping() => match command {
                    SteerCommand::Send { id, prompt } => held.push_back((id, prompt)),
                    SteerCommand::Withdraw(id) => {
                        held.retain(|(steer, _)| *steer != id);
                        // `agy` can't give one back.
                        let withdrawn = !accepted.contains(&id);
                        send(TaskUpdate::SteerWithdrawn { id, withdrawn });
                    }
                    SteerCommand::Permit { call_id, allow } => {
                        if let Some((id, answer)) = feed.permit(call_id, allow) {
                            acp.respond(&id, answer);
                        }
                    }
                },
                // `Ok` is an interrupt; an error means the thread was closed.
                stop = &mut self.cancel, if !feed.stopping() => {
                    if stop.is_err() {
                        acp.close(&session);
                        return Ok(true);
                    }
                    acp.cancel(&session);
                    for (_, (id, _)) in feed.asked.drain() {
                        acp.respond(&id, acp::withdrawn());
                    }
                    feed.stop_by = Some(Instant::now() + STOP_TIMEOUT);
                }
                () = passed(feed.stop_by) => break None,
            }
        };
        // `agy` has the ones the turn ended without getting to.
        for (id, _) in feed.steers.drain(..) {
            send(TaskUpdate::Event(TurnEvent::Steered(id)));
        }
        if feed.stopping() {
            return Ok(true);
        }
        // Only a turn that was told to stop isn't waited for.
        let reply = reply.unwrap_or_else(|| Err(acp::stopped()));
        let reply = reply.map_err(|err| err.to_string())?;
        match reply.get("stopReason").and_then(Value::as_str) {
            Some("cancelled") => Ok(true),
            Some("refusal") => Err("Antigravity's model refused to go on".to_owned()),
            Some("max_tokens") => Err("Antigravity's model ran out of tokens".to_owned()),
            Some("max_turn_requests") => {
                Err("Antigravity reached its limit of steps for one turn".to_owned())
            }
            // Declining a call ends the turn too, without a word.
            _ => Ok(false),
        }
    }

    fn receive(&self, message: Incoming, feed: &mut Feed, send: &impl Fn(TaskUpdate)) {
        match message {
            Incoming::Update(update) => {
                if let Some(tokens) = feed.new_window(&update) {
                    let model = self.conversation.model.clone();
                    send(TaskUpdate::ContextWindow { model, tokens });
                }
                for id in feed.read(&update) {
                    send(TaskUpdate::Event(TurnEvent::Steered(id)));
                }
                if let Some(event) = feed.event(&update) {
                    let called = matches!(event, TurnEvent::ToolCall(..));
                    send(TaskUpdate::Event(event));
                    // A call that can't be made comes with its failure.
                    if called && let Some(result) = feed.tool_result(&update) {
                        send(TaskUpdate::Event(result));
                    }
                }
            }
            // The turn's own (see `turn`).
            Incoming::Answer { .. } => {}
            // `agy` asks about every MCP tool, these too.
            Incoming::Permission { id, request }
                if armada_tool(str_at(&request, "/toolCall/name")).is_some() =>
            {
                let call = str_at(&request, "/toolCall/toolCallId");
                feed.resuming.insert(call.to_owned());
                self.conversation.acp.respond(&id, acp::allowed(&request));
            }
            Incoming::Permission { id, .. } if feed.stopping() => {
                self.conversation.acp.respond(&id, acp::withdrawn());
            }
            Incoming::Permission { id, request } => {
                send(TaskUpdate::Event(feed.ask(id, request)));
            }
        }
    }
}

/// A prompt `agy` hasn't answered.
struct Prompted {
    /// Its number, which the answer comes with.
    number: u64,
    /// Which steer it is, until the turn took it.
    steer: Option<String>,
}

/// `text` as one of ACP's content blocks.
fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

/// `prompt` as ACP's content blocks.
fn blocks(prompt: &Prompt) -> Vec<Value> {
    use nanocode::backend::PromptInput;
    let items = match &prompt.instruction {
        PromptInput::Text(said) => return vec![text_block(said)],
        PromptInput::Content(items) => items,
    };
    let blocks = items.iter().filter_map(|item| match item {
        UserInput::Text { text } => Some(text_block(text)),
        UserInput::LocalImage { path, .. } => Some(match std::fs::read(path) {
            Ok(bytes) => json!({
                "type": "image",
                "mimeType": image_mime(&bytes).unwrap_or("image/png"),
                "data": b64::encode(&bytes),
            }),
            Err(err) => text_block(&format!("[an image could not be read: {err}]")),
        }),
        // Armada sends nothing else.
        _ => None,
    });
    blocks.collect()
}

/// Forks a thread's conversation into a new session, as its own task.
pub(crate) struct AntigravityFork {
    /// The conversation, with the id of the thread that the new session is for.
    pub(crate) conversation: Conversation,
    /// The last message of the turn to fork right after; `None` forks all there is.
    pub(crate) after: Option<String>,
}

impl AntigravityFork {
    pub(crate) async fn run(self, send: impl Fn(TaskUpdate)) {
        let of = &self.conversation;
        let forked = async {
            let session = of.session.as_deref().ok_or("it has none yet")?;
            // A fork has the instructions already.
            let fork = of.acp.fork(session, self.after.as_deref(), of.params(true));
            fork.await.map_err(|err| err.to_string())
        };
        let fork = in_time(forked).await.map(Forked::Antigravity);
        send(TaskUpdate::ForkFinished {
            source: None,
            fork: fork.map_err(|err| format!("Could not fork Antigravity's conversation: {err}")),
        });
    }
}

/// Compacts a thread's conversation, as its own task.
pub(crate) struct AntigravityCompact {
    pub(crate) conversation: Conversation,
    /// What the user asked of the summary.
    pub(crate) instructions: Option<String>,
    pub(crate) cancel: oneshot::Receiver<()>,
}

impl AntigravityCompact {
    pub(crate) async fn run(mut self, send: impl Fn(TaskUpdate)) {
        let outcome = match self.compact().await {
            // The next model call tells how much is left.
            Ok(true) => Ok(None),
            Ok(false) => Err(None),
            Err(err) => Err(Some(err)),
        };
        send(TaskUpdate::CompactFinished {
            bound: None,
            outcome,
        });
    }

    /// Returns whether it got to the end, rather than being stopped.
    async fn compact(&mut self) -> Result<bool, String> {
        let session = self.conversation.session.clone().ok_or("it has none yet")?;
        in_time(self.conversation.reopen(&session)).await?;
        // What follows `/compact` is a prompt for after it, so what the user asks of the
        // summary goes ahead of it, out of their sight.
        if let Some(instructions) = &self.instructions {
            let note = compact_note(Some(instructions)) + ONLY_READ;
            if !self.prompt(&session, &note).await? {
                return Ok(false);
            }
        }
        self.prompt(&session, "/compact").await
    }

    /// Prompts `session` with `text`, and returns whether that ran to its end.
    async fn prompt(&mut self, session: &str, text: &str) -> Result<bool, String> {
        let acp = &self.conversation.acp;
        let mut incoming = acp.listen(session);
        let sent = acp.prompt(session, json!([text_block(text)]));
        sent.map_err(|err| err.to_string())?;
        let mut stop_by = None;
        loop {
            nanocode_sync::select! {
                message = incoming.recv() => match message {
                    Some(Incoming::Answer { reply, .. }) => {
                        let reply = reply.map_err(|err| err.to_string())?;
                        let reason = reply.get("stopReason").and_then(Value::as_str);
                        return Ok(reason != Some("cancelled") && stop_by.is_none());
                    }
                    Some(Incoming::Permission { id, request }) => {
                        acp.respond(&id, acp::declined(&request));
                    }
                    Some(Incoming::Update(_)) => {}
                    None => return Err(acp::stopped().to_string()),
                },
                // An interrupt, or the thread was closed.
                stop = &mut self.cancel, if stop_by.is_none() => {
                    if stop.is_err() {
                        acp.close(session);
                        return Ok(false);
                    }
                    acp.cancel(session);
                    stop_by = Some(Instant::now() + STOP_TIMEOUT);
                }
                () = passed(stop_by) => return Ok(false),
            }
        }
    }
}

/// Turns a running turn's updates into the thread's events.
#[derive(Default)]
struct Feed {
    /// When each running tool call started, by its id.
    started: HashMap<String, Instant>,
    /// The calls that were declined.
    declined: HashSet<String>,
    /// The allowed calls `agy` hasn't said it runs yet.
    resuming: HashSet<String>,
    /// The permission requests that wait for the user, each with `agy`'s id for it, by the id
    /// of the call it's about.
    asked: HashMap<String, (Value, Value)>,
    /// How many model calls have ended. Each ends with a `usage_update`, which comes after
    /// what the model said and before the tools it called.
    calls: usize,
    /// The model said something since then: another call is under way.
    speaking: bool,
    /// The steers the turn took, each with the number of the first model call that reads it.
    steers: Vec<(String, usize)>,
    /// The size of the context window, as last reported.
    window: usize,
    /// The id of the last message, which the session can be forked after.
    last: Option<String>,
    /// Set once the turn was told to stop: when to stop waiting for it to.
    stop_by: Option<Instant>,
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    let found = value.pointer(pointer).and_then(Value::as_str);
    found.unwrap_or_default()
}

impl Feed {
    /// Whether the turn was told to stop.
    fn stopping(&self) -> bool {
        self.stop_by.is_some()
    }

    /// Whether the turn can be steered now. `agy` refuses that while a call waits for
    /// approval, until it runs. A declined call ends the turn: the daemon runs the steers left
    /// after it.
    fn takes_steers(&self) -> bool {
        !self.stopping()
            && self.asked.is_empty()
            && self.resuming.is_empty()
            && self.declined.is_empty()
    }

    /// The turn took steer `id`. A model call that is under way doesn't know it yet, which
    /// only shows once it said something: before, the steer shows a call early.
    fn taken(&mut self, id: String) {
        let next = self.calls + 1 + usize::from(self.speaking);
        self.steers.push((id, next));
    }

    /// The steers the agent had read when it did what `update` says, and that weren't shown.
    fn read(&mut self, update: &Value) -> Vec<String> {
        let call = match str_at(update, "/sessionUpdate") {
            "agent_message_chunk" | "agent_thought_chunk" => self.calls + 1,
            "tool_call" => self.calls,
            _ => return Vec::new(),
        };
        let read = self.steers.extract_if(.., |(_, first)| *first <= call);
        read.map(|(id, _)| id).collect()
    }

    /// The context window `update` reports, if it's news.
    fn new_window(&mut self, update: &Value) -> Option<usize> {
        if str_at(update, "/sessionUpdate") != "usage_update" {
            return None;
        }
        let size = usize::try_from(update.get("size")?.as_u64()?).ok()?;
        (std::mem::replace(&mut self.window, size) != size).then_some(size)
    }

    fn event(&mut self, update: &Value) -> Option<TurnEvent> {
        let text = || Some(str_at(update, "/content/text").to_owned()).filter(|t| !t.is_empty());
        let mut new = false;
        if let Some(id) = update.get("messageId").and_then(Value::as_str) {
            new = self.last.as_deref() != Some(id);
            self.last = Some(id.to_owned());
        }
        let kind = str_at(update, "/sessionUpdate");
        self.speaking |= matches!(kind, "agent_message_chunk" | "agent_thought_chunk");
        Some(match kind {
            "agent_message_chunk" => TurnEvent::Text(text()?),
            "agent_thought_chunk" => TurnEvent::Reasoning { text: text()?, new },
            "usage_update" => {
                self.calls += 1;
                self.speaking = false;
                // A new session starts at none.
                let used = update.get("used")?.as_u64().filter(|&used| used > 0)?;
                return Some(TurnEvent::Context(used));
            }
            "tool_call" => {
                let call = str_at(update, "/toolCallId").to_owned();
                self.started.insert(call.clone(), Instant::now());
                let part = tool_call(call, update);
                let paths = targets(&part, update);
                TurnEvent::ToolCall(part, paths)
            }
            "tool_call_update" => return self.tool_result(update),
            _ => return None,
        })
    }

    /// The result a `tool_call_update` brings, once the call is over.
    fn tool_result(&mut self, update: &Value) -> Option<TurnEvent> {
        let call_id = str_at(update, "/toolCallId").to_owned();
        if str_at(update, "/status") != "pending" {
            self.resuming.remove(&call_id);
        }
        let exit = update
            .pointer("/rawOutput/exit_code")
            .and_then(Value::as_i64);
        let state = match str_at(update, "/status") {
            // `agy` completes a command that failed.
            "completed" if exit.unwrap_or(0) == 0 => ToolState::Completed,
            "failed" if self.declined.contains(&call_id) => ToolState::Declined,
            // Declining one of several calls ends the turn, and the others with it.
            "failed" if self.stopping() || self.asked.contains_key(&call_id) => ToolState::Stopped,
            "completed" | "failed" => ToolState::Failed,
            _ => return None,
        };
        self.asked.remove(&call_id);
        let output = if matches!(state, ToolState::Stopped | ToolState::Declined) {
            None
        } else {
            let output = tool_output(update, state);
            (!output.trim().is_empty()).then(|| truncate_output(&output))
        };
        let started = self.started.remove(&call_id);
        Some(TurnEvent::ToolResult {
            duration_ms: started.and_then(|at| u64::try_from(at.elapsed().as_millis()).ok()),
            call_id,
            state,
            output,
        })
    }

    /// `agy` asks for the user's permission with `request`, under `id`.
    fn ask(&mut self, id: Value, request: Value) -> TurnEvent {
        let call = &request["toolCall"];
        let call_id = str_at(call, "/toolCallId").to_owned();
        let mut part = tool_call(call_id.clone(), call);
        part.state = ToolState::Waiting;
        part.approval = approval(part.kind, call);
        let paths = targets(&part, call);
        self.asked.insert(call_id, (id, request));
        TurnEvent::Asked(part, paths)
    }

    /// The answer that allows, or declines, call `call_id`, and the id of the request it's
    /// for; `None` when the call no longer waits for one.
    fn permit(&mut self, call_id: String, allow: bool) -> Option<(Value, Value)> {
        let (id, request) = self.asked.remove(&call_id)?;
        if allow {
            // It runs from now, rather than since it was asked for.
            self.started.insert(call_id.clone(), Instant::now());
            self.resuming.insert(call_id);
            return Some((id, acp::allowed(&request)));
        }
        self.declined.insert(call_id);
        Some((id, acp::declined(&request)))
    }
}

/// All that the user is asked to allow with `call` (see [`armada_proto::ToolPart::approval`]).
fn approval(kind: ToolKind, call: &Value) -> Option<String> {
    let args = call.get("args").or_else(|| call.get("rawInput"));
    let mut args = args.and_then(Value::as_object).cloned().unwrap_or_default();
    // What `agy` says of the call, rather than what it does.
    for about in ["toolSummary", "toolAction", "WaitMsBeforeAsync"] {
        args.remove(about);
    }
    let blocks = call.get("content").and_then(Value::as_array);
    let edits = blocks.into_iter().flatten();
    let edits: Vec<_> = edits
        .filter(|block| str_at(block, "/type") == "diff")
        .map(|edit| {
            let lines = changed_lines(str_at(edit, "/oldText"), str_at(edit, "/newText"));
            format!("{}\n{lines}", str_at(edit, "/path"))
        })
        .collect();
    let command = args.get("CommandLine").and_then(Value::as_str);
    let text = if !edits.is_empty() {
        edits.join("\n\n")
    } else if let Some(command) = command.filter(|_| kind == ToolKind::Shell) {
        let command = command.to_owned();
        args.remove("CommandLine");
        // Where it runs, for one.
        let rest = args
            .iter()
            .map(|(name, value)| format!("\n{name}: {value}"));
        std::iter::once(command).chain(rest).collect()
    } else if args.is_empty() {
        return None;
    } else {
        serde_json::to_string_pretty(&args).unwrap_or_default()
    };
    Some(plain(&text))
}

/// The lines of `new` after `+`, and of `old` after `-`, with those they start and end with
/// in common after a space.
fn changed_lines(old: &str, new: &str) -> String {
    let (old, new): (Vec<_>, Vec<_>) = (old.lines().collect(), new.lines().collect());
    let same = |(a, b): &(&&str, &&str)| a == b;
    let start = old.iter().zip(&new).take_while(same).count();
    let (gone, added) = (&old[start..], &new[start..]);
    let end = gone.iter().rev().zip(added.iter().rev());
    let end = end.take_while(same).count();
    let mark = |mark: char, lines: &[&str]| -> Vec<String> {
        lines.iter().map(|line| format!("{mark}{line}")).collect()
    };
    let lines = [
        mark(' ', &old[..start]),
        mark('-', &gone[..gone.len() - end]),
        mark('+', &added[..added.len() - end]),
        mark(' ', &gone[gone.len() - end..]),
    ];
    lines.concat().join("\n")
}

/// The start of `text`, with the characters that could make it look like something else
/// spelled out: control characters, and those that hide or turn text around.
fn plain(text: &str) -> String {
    let mut shown = String::new();
    for (at, c) in text.char_indices() {
        if shown.len() >= APPROVAL_LIMIT {
            let _ = write!(shown, "\n… and {} more bytes", text.len() - at);
            break;
        }
        match c {
            '\n' | '\t' => shown.push(c),
            c if c.is_control() => shown.extend(c.escape_unicode()),
            '\u{ad}'
            | '\u{61c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}' => shown.extend(c.escape_unicode()),
            c => shown.push(c),
        }
    }
    shown
}

/// ACP can supply paths in locations or diff blocks even when the tool is unfamiliar.
fn targets(part: &armada_proto::ToolPart, call: &Value) -> Vec<String> {
    if part.kind != ToolKind::Edit {
        return Vec::new();
    }
    let args = call.get("args").unwrap_or(&call["rawInput"]);
    let mut paths = edit_paths(part, args);
    for location in call["locations"].as_array().into_iter().flatten().chain(
        call["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "diff"),
    ) {
        if let Some(path) = location["path"].as_str().filter(|s| !s.is_empty()) {
            paths.push(path.to_owned());
        }
    }
    paths
}

/// Tool call `call_id` as it starts. `agy` sends its own tool names and arguments beside
/// ACP's kind and title, which stand in for tools Armada doesn't know.
fn tool_call(call_id: String, update: &Value) -> armada_proto::ToolPart {
    let args = update.get("args").or_else(|| update.get("rawInput"));
    let args = args.cloned().unwrap_or_default();
    let name = str_at(update, "/name");
    let name = armada_tool(name).unwrap_or(name);
    let mut part = tool_part(call_id, name.to_owned(), &args);
    if part.kind != ToolKind::Other {
        return part;
    }
    let known = match str_at(update, "/kind") {
        "read" => Some((ToolKind::Read, "Read")),
        "search" => Some((ToolKind::Search, "Search")),
        "edit" | "delete" | "move" => Some((ToolKind::Edit, "Edit")),
        "execute" => Some((ToolKind::Shell, "Shell")),
        "fetch" => Some((ToolKind::Fetch, "Fetch")),
        _ => None,
    };
    if let Some((kind, title)) = known {
        part.kind = kind;
        title.clone_into(&mut part.title);
    }
    let target = [
        str_at(update, "/locations/0/path"),
        str_at(&args, "/toolSummary"),
    ];
    if let Some(target) = target.into_iter().find(|t| !t.is_empty()) {
        part.subject = one_line(target);
    }
    part
}

/// A finished call's output, without what `agy` wraps a command's in for its model.
fn tool_output(update: &Value, state: ToolState) -> String {
    let blocks = update.get("content").and_then(Value::as_array);
    let text = blocks
        .into_iter()
        .flatten()
        .map(|block| str_at(block, "/content/text"))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .replace("\r\n", "\n");
    if state != ToolState::Completed || update.pointer("/rawOutput/exit_code").is_none() {
        return text;
    }
    match text.split_once("Command output:\n") {
        Some((_, output)) => output.to_owned(),
        None if text.contains("No output from the command.") => String::new(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use armada_proto::{ChatMessage, MessagePart, MessageRole, new_id};
    use serde_json::json;

    use super::*;
    use crate::mock_agy;
    use crate::parts::{apply_event, finish_message};
    use crate::threads;

    const LIST: &str = "List the files here, read README.md, change the port in it to 4900, and \
         run `python3 -c 'print(6*7)'`. Then answer in one short sentence.";
    const THREADS: &str = "Call the list_threads tool and tell me the one thread's title.";

    /// How a turn went: the reply as the thread shows it, the session it started, and how it
    /// ended.
    struct Ran {
        reply: ChatMessage,
        session: Option<String>,
        outcome: Result<String, String>,
        interrupted: bool,
        /// Each steer, with how many parts the reply had when the agent read it.
        steered: Vec<(String, usize)>,
        /// The steers the turn left to the daemon.
        refused: Vec<String>,
        /// The last size of the context, and the model's window.
        context: (u64, usize),
        /// The calls that waited for the user's approval.
        asked: Vec<armada_proto::ToolPart>,
        /// Where to go back to after it.
        point: Option<String>,
    }

    /// What happens to a turn at its first tool call, or when it asks for approval.
    enum Then<'a> {
        Go,
        Stop,
        /// It's steered with this prompt, as steer "s1", which is then asked back.
        Steer(&'a str),
        /// The same, but at once.
        SteerAtOnce(&'a str),
        /// The `n`th call it asks approval for is allowed or declined; before that, it's
        /// steered twice, and the second steer is asked back.
        Answer {
            n: usize,
            allow: bool,
            steer: Option<&'a str>,
        },
        /// It's stopped when it asks for approval.
        StopAsked,
    }

    impl Ran {
        fn tools(&self) -> Vec<&armada_proto::ToolPart> {
            let parts = self.reply.parts.iter();
            parts
                .filter_map(|part| match part {
                    MessagePart::Tool(tool) => Some(tool),
                    _ => None,
                })
                .collect()
        }
    }

    fn run(acp: &Acp, session: Option<&str>, prompt: &str) -> Ran {
        run_with(acp, session, Prompt::new(prompt), Then::Go)
    }

    const RECAP: &str = "Before, the user named a fruit.";

    fn conversation(acp: &Acp, session: Option<&str>) -> Conversation {
        Conversation {
            acp: acp.clone(),
            setup: setup(),
            thread: "t-1".into(),
            session: session.map(str::to_owned),
            workspace: "/work/kettle".into(),
            model: "gemini-4-neon".into(),
            effort: EffortLevel::Low,
        }
    }

    fn setup() -> Setup {
        Setup {
            instructions: "Replies show in Armada.".into(),
            threads: None,
        }
    }

    /// Runs `prompt` in `session`.
    fn run_with(acp: &Acp, session: Option<&str>, prompt: Prompt, then: Then<'_>) -> Ran {
        run_turn(acp, session, prompt, None, then)
    }

    fn run_turn(
        acp: &Acp,
        session: Option<&str>,
        prompt: Prompt,
        recap: Option<&str>,
        then: Then<'_>,
    ) -> Ran {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (cancel_tx, cancel) = oneshot::channel();
        let (steer_tx, steers) = nanocode_sync::mpsc::unbounded_channel();
        let steer = |text: &str| {
            let (id, prompt) = ("s1".to_owned(), Prompt::new(text));
            steer_tx
                .send(SteerCommand::Send { id, prompt })
                .ok()
                .unwrap();
            let back = SteerCommand::Withdraw("s1".into());
            steer_tx.send(back).ok().unwrap();
        };
        if let Then::SteerAtOnce(text) = then {
            steer(text);
        }
        let first_call = RefCell::new(Some((cancel_tx, then)));
        let ran = RefCell::new(Ran {
            reply: ChatMessage::new(new_id(), MessageRole::Assistant, String::new()),
            session: None,
            outcome: Err("still running".into()),
            interrupted: false,
            steered: Vec::new(),
            refused: Vec::new(),
            context: (0, 0),
            asked: Vec::new(),
            point: None,
        });
        let turn = AntigravityTurn {
            conversation: conversation(acp, session),
            prompt,
            recap: recap.map(str::to_owned),
            artifact_notice: None,
            steers,
            cancel,
        };
        let turn = turn.run(|update| {
            let ran = &mut *ran.borrow_mut();
            match update {
                TaskUpdate::Event(TurnEvent::Steered(id)) => {
                    ran.steered.push((id, ran.reply.parts.len()));
                }
                TaskUpdate::Event(TurnEvent::Context(tokens)) => ran.context.0 = tokens,
                TaskUpdate::ContextWindow { tokens, .. } => ran.context.1 = tokens,
                TaskUpdate::SteerRefused(id) => ran.refused.push(id),
                // Only one that waited for the user's approval can be.
                TaskUpdate::SteerWithdrawn { id, withdrawn } => assert_eq!(withdrawn, id == "s2"),
                TaskUpdate::Event(event) => {
                    if matches!(event, TurnEvent::ToolCall(..)) {
                        let mut first = first_call.borrow_mut();
                        match first.take() {
                            Some((cancel, Then::Stop)) => cancel.send(()).unwrap(),
                            Some((cancel, Then::Steer(text))) => {
                                steer(text);
                                *first = Some((cancel, Then::Go));
                            }
                            // Dropping it would close the thread.
                            go => *first = go,
                        }
                    }
                    if let TurnEvent::Asked(call, _) = &event {
                        ran.asked.push(call.clone());
                        let mut first = first_call.borrow_mut();
                        match first.take() {
                            Some((cancel, Then::StopAsked)) => cancel.send(()).unwrap(),
                            Some((cancel, Then::Answer { n, allow, steer }))
                                if n == ran.asked.len() =>
                            {
                                for (id, text) in ["s1", "s2"].into_iter().zip(steer.iter().cycle())
                                {
                                    let (id, prompt) = (id.to_owned(), Prompt::new(*text));
                                    let send = SteerCommand::Send { id, prompt };
                                    steer_tx.send(send).ok().unwrap();
                                }
                                if steer.is_some() {
                                    let back = SteerCommand::Withdraw("s2".into());
                                    steer_tx.send(back).ok().unwrap();
                                }
                                let call_id = call.call_id.clone();
                                let answer = SteerCommand::Permit { call_id, allow };
                                steer_tx.send(answer).ok().unwrap();
                                *first = Some((cancel, Then::Go));
                            }
                            go => *first = go,
                        }
                    }
                    apply_event(&mut ran.reply, "", event);
                }
                TaskUpdate::Antigravity(session) => ran.session = Some(session),
                TaskUpdate::TurnFinished {
                    outcome,
                    interrupted,
                    checkpoint,
                    ..
                } => {
                    ran.point = checkpoint.map(|point| match point {
                        Point::Antigravity(message) => message,
                        Point::Nanocode(_) => panic!("not Antigravity's"),
                    });
                    finish_message(&mut ran.reply, outcome.clone(), None);
                    (ran.outcome, ran.interrupted) = (outcome, interrupted);
                }
                _ => panic!("not an Antigravity turn's update"),
            }
        });
        // One that waits for an answer it doesn't get would never end.
        let limit = Duration::from_secs(20);
        let ended = exec.block_on(async { nanocode_executor::timeout(limit, turn).await.is_ok() });
        assert!(ended, "the turn doesn't end");
        ran.into_inner()
    }

    #[test]
    fn a_turn_shows_its_steps() {
        let acp = mock_agy::acp(&["tools"]);
        let ran = run(&acp, None, LIST);
        assert_eq!(ran.outcome, Ok(String::new()));
        assert!(!ran.interrupted);
        assert_eq!(ran.context, (14_811, 1_048_576));
        let tools: Vec<_> = ran
            .tools()
            .iter()
            .map(|t| (t.kind, t.subject.as_str(), t.state))
            .collect();
        let done = ToolState::Completed;
        assert_eq!(
            tools,
            [
                (ToolKind::Shell, "ls -la && python3 -c 'print(6*7)'", done),
                (ToolKind::Read, "/work/kettle/README.md", done),
                (ToolKind::Edit, "/work/kettle/README.md", done),
            ]
        );
        let output = ran.tools()[0].output.clone().unwrap();
        assert!(output.starts_with("total 16\n"), "{output}");
        assert!(output.ends_with("42\n"), "{output}");
        assert!(matches!(ran.reply.parts[0], MessagePart::Reasoning { .. }));
        assert!(ran.reply.content.starts_with("Found [kettle.py](file:///"));
        assert!(ran.reply.content.ends_with("PINEAPPLE"));

        // The next turn stays in the session.
        let session = ran.session.unwrap();
        let ran = run_with(&acp, Some(&session), Prompt::new(THREADS), answer(false));
        assert_eq!(ran.session, None);
        // Declined, it ends without a word.
        assert_eq!(ran.outcome, Ok(String::new()));
        assert_eq!(ran.tools()[0].state, ToolState::Declined);
        assert_eq!(ran.tools()[0].output, None);
        acp.shut_down();
    }

    fn answer(allow: bool) -> Then<'static> {
        Then::Answer {
            n: 1,
            allow,
            steer: None,
        }
    }

    #[test]
    fn an_allowed_call_runs_and_then_the_turn_is_steered() {
        let acp = mock_agy::acp(&["approve"]);
        let prompt = "Run `sleep 3; touch made.txt; echo made` with run_command, then say what it \
             printed.";
        let then = Then::Answer {
            n: 1,
            allow: true,
            steer: Some("Also say BANANA at the end."),
        };
        let ran = run_with(&acp, None, Prompt::new(prompt), then);
        assert_eq!(ran.outcome, Ok(String::new()));
        let command = "sleep 3; touch made.txt; echo made";
        let asked = &ran.asked[0];
        assert_eq!(
            (asked.state, asked.approval.as_deref()),
            (ToolState::Waiting, Some(command))
        );
        let tools = ran.tools();
        assert_eq!(tools.len(), 1, "the call it asked about");
        assert_eq!(
            (tools[0].state, tools[0].approval.as_deref()),
            (ToolState::Completed, None)
        );
        assert_eq!(tools[0].output.as_deref(), Some("made\n"));
        assert!(ran.reply.content.ends_with("BANANA"));
        assert_eq!(ran.steered, [("s1".to_owned(), 1)]);
        assert!(ran.refused.is_empty());
        acp.shut_down();
    }

    #[test]
    fn declining_one_of_two_calls_ends_the_turn_and_the_other() {
        let acp = mock_agy::acp(&["approve-two"]);
        let prompt = "In one step, make two parallel run_command calls: `touch a.txt; echo aa` and \
             `touch b.txt; echo bb`. Then say what each printed.";
        let then = Then::Answer {
            n: 2,
            allow: false,
            steer: None,
        };
        let ran = run_with(&acp, None, Prompt::new(prompt), then);
        assert_eq!(ran.outcome, Ok(String::new()));
        let tools: Vec<_> = ran
            .tools()
            .iter()
            .map(|t| (t.subject.as_str(), t.state))
            .collect();
        assert_eq!(
            tools,
            [
                ("touch a.txt; echo aa", ToolState::Declined),
                ("touch b.txt; echo bb", ToolState::Stopped),
            ]
        );
        acp.shut_down();
    }

    #[test]
    fn a_subagents_call_waits_for_approval_like_the_agents_own() {
        let acp = mock_agy::acp(&["approve-subagent"]);
        let prompt = "Start one subagent whose only job is to run `touch sub.txt; echo sub` with \
             run_command and report what it printed. Wait for it, then tell me in one sentence.";
        let ran = run_with(&acp, None, Prompt::new(prompt), answer(true));
        assert_eq!(ran.outcome, Ok(String::new()));
        let tools: Vec<_> = ran.tools().iter().map(|t| (t.kind, t.state)).collect();
        assert_eq!(
            tools,
            [
                (ToolKind::Subagent, ToolState::Completed),
                (ToolKind::Shell, ToolState::Completed),
            ]
        );
        acp.shut_down();
    }

    #[test]
    fn an_interrupt_withdraws_what_a_turn_asks() {
        let acp = mock_agy::acp(&["approve-stop"]);
        let prompt = Prompt::new("Run `touch made.txt` with run_command.");
        let ran = run_with(&acp, None, prompt, Then::StopAsked);
        assert!(ran.interrupted);
        assert_eq!(ran.tools()[0].state, ToolState::Stopped);
        assert_eq!(ran.tools()[0].approval, None);
        let ran = run(&acp, ran.session.as_deref(), "Say only OK.");
        assert_eq!(ran.reply.content, "OK");
        acp.shut_down();
    }

    #[test]
    fn approvals_show_all_that_a_call_would_do() {
        let edit = json!({"content": [{
            "type": "diff", "path": "/work/a.rs", "oldText": "one\ntwo\nfour\nfive",
            "newText": "one\nthree\nfour\nfive",
        }]});
        let shown = approval(ToolKind::Edit, &edit);
        assert_eq!(
            shown.unwrap(),
            "/work/a.rs\n one\n-two\n+three\n four\n five"
        );
        let new = json!({"content": [{
            "type": "diff", "path": "/work/a.rs", "oldText": null, "newText": "one",
        }]});
        assert_eq!(approval(ToolKind::Edit, &new).unwrap(), "/work/a.rs\n+one");

        let run = |command: &str| {
            let args = json!({"CommandLine": command, "Cwd": "/etc", "toolSummary": "List files"});
            approval(ToolKind::Shell, &json!({"args": args})).unwrap()
        };
        assert_eq!(run("ls\nrm -r x"), "ls\nrm -r x\nCwd: \"/etc\"");
        // Nothing hides or turns around what it says.
        assert_eq!(run("ls \u{202e}x\r"), "ls \\u{202e}x\\u{d}\nCwd: \"/etc\"");
        let long = run(&"é".repeat(APPROVAL_LIMIT));
        assert!(long.ends_with("more bytes") && long.len() < APPROVAL_LIMIT + 50);

        let call = json!({"args": {"id": 7, "toolSummary": "Look it up"}});
        assert_eq!(
            approval(ToolKind::Other, &call).unwrap(),
            "{\n  \"id\": 7\n}"
        );
        let call = json!({"args": {"toolSummary": "Look around"}});
        assert_eq!(approval(ToolKind::Other, &call), None);
    }

    #[test]
    fn an_interrupt_stops_the_running_command() {
        let acp = mock_agy::acp(&["steer-cancel"]);
        let prompt = "Run `sleep 30; echo late` with run_command and wait for it to finish.";
        let ran = run_with(&acp, None, Prompt::new(prompt), Then::Stop);
        assert!(ran.interrupted);
        assert_eq!(ran.outcome, Ok(String::new()));
        assert_eq!(ran.tools()[0].state, ToolState::Stopped);
        assert_eq!(ran.tools()[0].output, None);
        let ran = run(&acp, ran.session.as_deref(), "Say only OK.");
        assert_eq!(ran.reply.content, "OK");
        acp.shut_down();
    }

    #[test]
    fn a_steer_shows_where_the_agent_read_it_and_the_turn_goes_on() {
        let acp = mock_agy::acp(&["steer-cancel"]);
        let prompt = "Run `sleep 6; echo first` with run_command and wait for it, then say what \
             it printed in one sentence.";
        let steer = Then::Steer("Also include the word BANANA in your answer.");
        let ran = run_with(&acp, None, Prompt::new(prompt), steer);
        assert_eq!(ran.outcome, Ok(String::new()));
        assert_eq!(ran.reply.content, "The command printed `first` (BANANA).");
        assert_eq!(ran.tools()[0].state, ToolState::Completed);
        // After the call it was sent during, before the answer.
        assert_eq!(ran.steered, [("s1".to_owned(), 1)]);
        assert!(ran.refused.is_empty());
        acp.shut_down();
    }

    #[test]
    fn a_steer_agy_takes_before_the_prompt_leaves_the_turn_running() {
        let acp = mock_agy::acp(&["steer-early"]);
        let prompt = Prompt::new("Without tools: say ONE.");
        let ran = run_with(&acp, None, prompt, Then::SteerAtOnce("And say TWO."));
        assert_eq!(ran.outcome, Ok(String::new()));
        assert_eq!(ran.reply.content, "ONE\nTWO");
        assert_eq!(ran.steered, [("s1".to_owned(), 0)]);
        acp.shut_down();
    }

    #[test]
    fn a_steer_waits_for_the_model_call_under_way_and_its_tools() {
        let chunk = |text: &str| {
            json!({
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text},
            })
        };
        let usage = json!({"sessionUpdate": "usage_update", "used": 9, "size": 10});
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "a", "name": "run_command"});
        let mut feed = Feed::default();
        let mut read = |update: &Value, taken: Option<&str>| {
            let read = feed.read(update);
            feed.event(update);
            taken.into_iter().for_each(|id| feed.taken(id.to_owned()));
            read
        };
        assert!(read(&usage, None).is_empty());
        assert!(read(&chunk("I'll"), Some("s1")).is_empty());
        assert!(read(&chunk(" look"), None).is_empty());
        assert!(read(&usage, None).is_empty());
        assert!(
            read(&call, Some("s2")).is_empty(),
            "the call it said that in"
        );
        assert_eq!(read(&chunk("Sure"), None), ["s1", "s2"]);
        // The next call may start with a tool.
        assert!(read(&usage, None).is_empty());
        assert!(read(&call, Some("s3")).is_empty());
        assert!(read(&usage, None).is_empty());
        assert_eq!(read(&call, None), ["s3"]);
    }

    #[test]
    fn images_go_along_with_the_prompt() {
        let path = std::env::temp_dir().join(format!("armadad-image-{}.png", new_id()));
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
        let said = "What colour is this? One word. Also remember the fruit PLUM.";
        let (text, detail) = (said.to_owned(), None);
        let image = path.clone();
        let prompt = Prompt::content([
            UserInput::Text { text },
            UserInput::LocalImage {
                path: image,
                detail,
            },
        ]);
        let sent = blocks(&prompt);
        assert_eq!(sent[0], json!({"type": "text", "text": said}));
        let image = json!({"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="});
        assert_eq!(sent[1], image);
        let acp = mock_agy::acp(&["image-compact"]);
        let ran = run_with(&acp, None, prompt.clone(), Then::Go);
        assert_eq!(ran.reply.content, "Red");
        acp.shut_down();

        std::fs::remove_file(path).unwrap();
        let sent = blocks(&prompt);
        assert!(sent[1]["text"].as_str().unwrap().contains("not be read"));
    }

    #[test]
    fn sessions_get_the_thread_tools_and_once_the_instructions() {
        let threads = ThreadServer::start(Arc::new(|_| {}), Arc::new(|_| {})).unwrap();
        let setup = Setup {
            threads: Some(threads),
            ..setup()
        };
        let params = |resumed| setup.params("t-1", Path::new("/work/kettle"), resumed);
        let append = "/_meta/antigravity/systemPrompt/append";
        for resumed in [false, true] {
            let params = params(resumed);
            let thread_server = &params["mcpServers"][0];
            let artifact_server = &params["mcpServers"][1];
            assert_eq!(thread_server["args"], json!(["mcp", "t-1"]));
            assert_eq!(artifact_server["args"], json!(["mcp", "artifacts", "t-1"]));
            let eager = &params["_meta"]["antigravity"]["eagerMcpServers"];
            assert_eq!(*eager, json!([thread_server["name"], artifact_server["name"]]));
            assert_eq!(params.pointer(append).is_none(), resumed);
        }
        let call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "a", "kind": "other",
            "name": "mcp_armada_threads_b8f7acaa_message_thread",
            "args": {"thread_id": "t-2", "message": "Done?", "toolSummary": "Ask"},
        });
        let part = tool_call("a".into(), &call);
        assert_eq!(part.kind, ToolKind::Thread);
        assert_eq!(
            (part.subject.as_str(), part.output.as_deref()),
            ("t-2", Some("Done?"))
        );
        let artifact_call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "b", "kind": "other",
            "name": "mcp_armada_artifacts_b8f7acaa_create_artifact",
            "args": {"title": "Rollout plan"},
        });
        let part = tool_call("b".into(), &artifact_call);
        assert_eq!(part.kind, ToolKind::Artifact);
        assert_eq!(part.subject, "Rollout plan");
    }

    #[test]
    fn agents_may_use_the_thread_tools_without_being_asked() {
        let acp = mock_agy::acp(&["threads"]);
        let prompt = "Which app do your replies show in, going by your instructions? Then call \
             list_threads and tell me the id of this thread, as it says.";
        let ran = run(&acp, None, prompt);
        assert_eq!(ran.outcome, Ok(String::new()));
        let tool = ran.tools()[0];
        assert_eq!(
            (tool.tool.as_str(), tool.kind, tool.state),
            (threads::LIST, ToolKind::Thread, ToolState::Completed)
        );
        assert!(ran.reply.content.contains("Armada"));
        acp.shut_down();
    }

    #[test]
    fn a_call_that_fails_at_once_says_why() {
        let acp = mock_agy::acp(&["resume-tools"]);
        let session = "a828fda6-dba9-4fb4-beef-7e862cf337b9";
        let prompt = "Call list_threads again: what is this thread's id? Just the id.";
        // Recorded when the server had another name: the second call isn't let through.
        let ran = run_with(&acp, Some(session), Prompt::new(prompt), answer(true));
        let states: Vec<_> = ran.tools().iter().map(|t| t.state).collect();
        assert_eq!(states, [ToolState::Failed, ToolState::Completed]);
        let error = ran.tools()[0].output.as_deref().unwrap();
        assert!(error.starts_with("unknown tool"), "{error}");
        acp.shut_down();
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let limit = Duration::from_secs(20);
        let ended = exec.block_on(async { nanocode_executor::timeout(limit, future).await.ok() });
        ended.expect("it doesn't end")
    }

    #[test]
    fn a_fork_starts_right_after_a_turn() {
        let acp = mock_agy::acp(&["fork"]);
        let first = run(&acp, None, "Remember the fruit PLUM. Say only OK.");
        assert_eq!(first.point.as_deref(), Some("step-1"));
        let session = first.session.unwrap();
        let second = run(
            &acp,
            Some(&session),
            "Now remember the fruit KIWI. Say only OK.",
        );
        assert_eq!(second.point.as_deref(), Some("step-3"));

        let fork = |after: &str| {
            let job = AntigravityFork {
                conversation: conversation(&acp, Some(&session)),
                after: Some(after.into()),
            };
            let forked = RefCell::new(None);
            block_on(job.run(|update| {
                let TaskUpdate::ForkFinished { fork, .. } = update else {
                    panic!("not a fork's update");
                };
                *forked.borrow_mut() = Some(fork);
            }));
            match forked.into_inner().unwrap() {
                Ok(Forked::Antigravity(session)) => Ok(session),
                Ok(Forked::Nanocode { .. }) => panic!("not Antigravity's"),
                Err(err) => Err(err),
            }
        };
        let forked = fork("step-1").unwrap();
        assert_ne!(forked, session);
        let prompt = "Without tools: which fruits did I ask you to remember? List only them.";
        assert_eq!(
            run(&acp, Some(&forked), prompt).reply.content,
            "PLUM\nPINEAPPLE"
        );
        let error = fork("step-999").unwrap_err();
        assert!(error.contains("has no step 999"), "{error}");
        acp.shut_down();
    }

    #[test]
    fn a_compaction_stops_or_follows_its_instructions() {
        let acp = mock_agy::acp(&["compact"]);
        let session = run(&acp, None, "Fruit PLUM. Say only OK.").session.unwrap();
        run(&acp, Some(&session), "Fruit KIWI. Say only OK.");
        let compact = |instructions: Option<&str>, stop: bool| {
            let (cancel_tx, cancel) = oneshot::channel();
            let job = AntigravityCompact {
                conversation: conversation(&acp, Some(&session)),
                instructions: instructions.map(str::to_owned),
                cancel,
            };
            if stop {
                cancel_tx.send(()).unwrap();
            }
            let ended = RefCell::new(None);
            block_on(job.run(|update| {
                let TaskUpdate::CompactFinished { outcome, .. } = update else {
                    panic!("not a compaction's update");
                };
                *ended.borrow_mut() = Some(outcome);
            }));
            ended.into_inner().unwrap()
        };
        assert_eq!(compact(None, true), Err(None));
        // The recording has the prompt that passes them on.
        let asked = "Mention that my code word is ZEBRA.";
        assert_eq!(compact(Some(asked), false), Ok(None));
        let prompt = "Without tools: what is my code word? One word.";
        assert_eq!(run(&acp, Some(&session), prompt).reply.content, "ZEBRA");
        acp.shut_down();
    }

    #[test]
    fn a_turn_after_agy_stopped_resumes_the_session() {
        let acp = mock_agy::acp(&["tools!", "crash-resume"]);
        let error = run(&acp, None, LIST).outcome.unwrap_err();
        assert!(error.ends_with("unexpectedly: out of kettles"), "{error}");
        let session = "bef47dfe-7dd2-49a7-b87c-5d409345d6ff";
        let prompt = "Without tools: which fruit did I name? One word.";
        // It has what was said before.
        let ran = run_turn(
            &acp,
            Some(session),
            Prompt::new(prompt),
            Some(RECAP),
            Then::Go,
        );
        assert_eq!((ran.session, ran.reply.content.as_str()), (None, "PLUM"));
        acp.shut_down();
    }

    #[test]
    fn a_deleted_conversation_starts_over_but_an_unreadable_one_fails() {
        let acp = mock_agy::acp(&["gone"]);
        let deleted = "f1c8a8e1-2f09-413b-8824-3619853e6d5d";
        let hello = Prompt::new("Say only HELLO.");
        let ran = run_turn(&acp, Some(deleted), hello, Some(RECAP), Then::Go);
        assert_eq!(ran.reply.content, "HELLO");
        let session = ran.session.unwrap();
        assert_ne!(session, deleted);
        acp.shut_down();

        // `agy` still lists it: starting over would lose it.
        let acp = mock_agy::acp(&["gone-listed"]);
        let ran = run(&acp, Some(deleted), "Say only HELLO.");
        assert_eq!(ran.session, None);
        let error = ran.outcome.unwrap_err();
        assert!(error.contains("Failed to read session"), "{error}");
        acp.shut_down();
    }

    #[test]
    fn failures_say_what_to_do() {
        let acp = mock_agy::acp(&["signed-out"]);
        let error = run(&acp, None, "Hi").outcome.unwrap_err();
        assert!(error.contains("agy login"), "{error}");
        acp.shut_down();
        let missing = Acp::new(|| std::process::Command::new("/nonexistent/agy"));
        let error = run(&missing, None, "Hi").outcome.unwrap_err();
        assert!(error.contains("ARMADA_AGY_BIN"), "{error}");
    }

    #[test]
    fn acp_edits_use_structured_paths_and_wait_for_completion() {
        let mut feed = Feed::default();
        let mut edits = crate::parts::Edits::default();
        let call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "c", "name": "rename",
            "kind": "move", "locations": [{"path": "/work/old"}, {"path": "/work/new"}],
            "content": [{"type":"diff","path":"/work/old"}],
        });
        edits.observe(None, &feed.event(&call).unwrap());
        assert!(edits.completed.is_empty());
        let result =
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "completed"});
        edits.observe(None, &feed.event(&result).unwrap());
        assert_eq!(
            edits.completed,
            ["/work/old".into(), "/work/new".into()].into()
        );
    }

    #[test]
    fn subagents_and_failed_commands_show_as_such() {
        let mut feed = Feed::default();
        let call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "a", "name": "invoke_subagent",
            "kind": "other", "title": "Run invoke_subagent",
            "args": {"Prompt": "Read README.md", "Role": "Port Reader", "TypeName": "research"},
        });
        let Some(TurnEvent::ToolCall(part, _)) = feed.event(&call) else {
            panic!("no tool call");
        };
        assert_eq!(
            (part.kind, part.title.as_str(), part.subject.as_str()),
            (ToolKind::Subagent, "Port Reader", "Read README.md")
        );
        // A tool Armada doesn't know goes by ACP's kind and `agy`'s summary.
        let call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "b", "name": "scan", "kind": "search",
            "title": "Run scan", "args": {"Pattern": "x", "toolSummary": "Find the port"},
        });
        let Some(TurnEvent::ToolCall(part, _)) = feed.event(&call) else {
            panic!("no tool call");
        };
        assert_eq!(
            (part.kind, part.subject.as_str()),
            (ToolKind::Search, "Find the port")
        );
        let result = json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "completed",
            "rawOutput": {"exit_code": 128},
            "content": [{"type": "content", "content": {"type": "text", "text": "fatal: no"}}],
        });
        assert!(matches!(
            feed.event(&result),
            Some(TurnEvent::ToolResult { state: ToolState::Failed, output: Some(out), .. })
                if out == "fatal: no"
        ));
    }
}
