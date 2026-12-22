//! Antigravity threads: their turns, run by `agy` over ACP ([`crate::acp`]) and reported like
//! Nanocode's, and the models `agy` offers. See plans/ANTIGRAVITY.md.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use jarvis_proto::{EffortLevel, HarnessKind, ModelEntry, ToolKind, ToolState};
use nanocode_sync::oneshot;
use serde_json::Value;

use crate::acp::{self, Acp, AcpError, Incoming};
use crate::agents::TaskUpdate;
use crate::parts::{TurnEvent, one_line, tool_part, truncate_output};

/// How long opening a session may take: about a second, unless `agy` hangs.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an interrupted turn gets to end.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `agy models` may take: about two seconds, unless the network hangs.
const MODELS_TIMEOUT: Duration = Duration::from_secs(20);

/// What a declined tool call shows: `agy` says the user denied it, who was never asked.
const DECLINED: &str = "Declined: Antigravity asked for approval, which JARVIS can't show yet.";

/// The `agy` to run: `$JARVIS_AGY_BIN`, or the one on the `PATH`.
fn program() -> OsString {
    std::env::var_os("JARVIS_AGY_BIN").unwrap_or_else(|| "agy".into())
}

/// A client for the user's own `agy`.
pub(crate) fn client() -> Acp {
    Acp::new(|| {
        let mut command = Command::new(program());
        command.args(["acp", "--stdio"]);
        command
    })
}

/// One Antigravity turn, run as its own task.
pub(crate) struct AntigravityTurn {
    pub(crate) acp: Acp,
    /// The thread's session, or `None` to start one.
    pub(crate) session: Option<String>,
    pub(crate) workspace: PathBuf,
    pub(crate) model: String,
    pub(crate) effort: EffortLevel,
    pub(crate) prompt: String,
    /// Whether images came with the prompt.
    pub(crate) images: bool,
    /// Resolves with `()` to interrupt the turn, or with an error when the thread is closed.
    pub(crate) cancel: oneshot::Receiver<()>,
}

impl AntigravityTurn {
    pub(crate) async fn run(mut self, send: impl Fn(TaskUpdate)) {
        let (outcome, interrupted) = match self.turn(&send).await {
            Ok(interrupted) => (Ok(String::new()), interrupted),
            Err(message) => (Err(message), false),
        };
        send(TaskUpdate::TurnFinished {
            bound: None,
            outcome,
            interrupted,
            checkpoint: None,
        });
    }

    /// Runs the turn, and returns whether it was interrupted.
    async fn turn(&mut self, send: &impl Fn(TaskUpdate)) -> Result<bool, String> {
        if self.images {
            return Err("JARVIS can't send images to Antigravity yet".to_owned());
        }
        let opening = nanocode_executor::timeout(OPEN_TIMEOUT, self.open(send)).await;
        let session = opening.map_err(|_| "Antigravity (`agy`) doesn't answer".to_owned())??;
        match self.cancel.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => {}
            // Interrupted while the session opened: there's nothing to stop yet.
            Ok(()) => return Ok(true),
            Err(oneshot::error::TryRecvError::Closed) => {
                self.acp.close(&session);
                return Ok(true);
            }
        }

        let mut incoming = self.acp.listen(&session);
        let mut feed = Feed::default();
        let prompted = self.acp.prompt(&session, &self.prompt);
        let mut reply = prompted.map_err(|err| err.to_string())?;
        let reply = loop {
            nanocode_sync::select! {
                Some(message) = incoming.recv() => self.receive(message, &mut feed, send),
                reply = &mut reply => break Some(reply),
                // `Ok` is an interrupt; an error means the thread was closed.
                stop = &mut self.cancel, if !feed.stopping => {
                    feed.stopping = true;
                    if stop.is_err() {
                        self.acp.close(&session);
                        return Ok(true);
                    }
                    self.acp.cancel(&session);
                    feed.stop_by = Some(Box::pin(nanocode_executor::sleep(STOP_TIMEOUT)));
                }
                () = async {
                    match &mut feed.stop_by {
                        Some(by) => by.await,
                        None => std::future::pending().await,
                    }
                } => break None,
            }
        };
        // What the turn sent before it ended.
        while let Ok(message) = incoming.try_recv() {
            self.receive(message, &mut feed, send);
        }
        if feed.stopping {
            return Ok(true);
        }
        let reply = match reply {
            Some(Ok(reply)) => reply.map_err(|err| err.to_string())?,
            _ => return Err("Antigravity (`agy`) stopped".to_owned()),
        };
        match reply.get("stopReason").and_then(Value::as_str) {
            Some("cancelled") => Ok(true),
            Some("refusal") => Err("Antigravity's model refused to go on".to_owned()),
            Some("max_tokens") => Err("Antigravity's model ran out of tokens".to_owned()),
            Some("max_turn_requests") => {
                Err("Antigravity reached its limit of steps for one turn".to_owned())
            }
            // Declining a call ends the turn, without a word.
            _ => match feed.ended_by {
                Some(call) => Err(format!(
                    "Antigravity stopped: it asked for approval to run `{call}`, and JARVIS \
                     declines what it can't show you yet. Tell it how to go on without that."
                )),
                None => Ok(false),
            },
        }
    }

    /// Opens the thread's session with the turn's settings.
    async fn open(&self, send: &impl Fn(TaskUpdate)) -> Result<String, String> {
        let mut opened = self
            .acp
            .open(self.session.as_deref(), &self.workspace)
            .await;
        // Its conversation may have been deleted in `agy`: the thread goes on in a new one.
        if let (Err(AcpError::Refused { code: -32603, .. }), Some(id)) = (&opened, &self.session)
            && self.acp.is_gone(id).await
        {
            opened = self.acp.open(None, &self.workspace).await;
        }
        let session = opened.map_err(|err| err.to_string())?;
        if self.session.as_ref() != Some(&session) {
            send(TaskUpdate::Antigravity(session.clone()));
        }
        let configured = self.acp.configure(&session, &self.model, self.effort.id());
        configured.await.map_err(|err| err.to_string())?;
        Ok(session)
    }

    fn receive(&self, message: Incoming, feed: &mut Feed, send: &impl Fn(TaskUpdate)) {
        match message {
            Incoming::Update(update) => {
                if let Some(event) = feed.event(&update) {
                    send(TaskUpdate::Event(event));
                }
            }
            Incoming::Permission { id, request } => {
                self.acp.respond(&id, acp::declined(&request));
                feed.declined(&request);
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
    /// The declined call the turn ended with, unless it goes on after all.
    ended_by: Option<String>,
    /// The turn was told to stop.
    stopping: bool,
    /// When to stop waiting for it to.
    stop_by: Option<std::pin::Pin<Box<nanocode_executor::Sleep>>>,
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    let found = value.pointer(pointer).and_then(Value::as_str);
    found.unwrap_or_default()
}

impl Feed {
    fn event(&mut self, update: &Value) -> Option<TurnEvent> {
        let text = || Some(str_at(update, "/content/text").to_owned()).filter(|t| !t.is_empty());
        let event = match str_at(update, "/sessionUpdate") {
            "agent_message_chunk" => TurnEvent::Text(text()?),
            "agent_thought_chunk" => TurnEvent::Reasoning(text()?),
            "tool_call" => {
                let call = str_at(update, "/toolCallId").to_owned();
                self.started.insert(call.clone(), Instant::now());
                TurnEvent::ToolCall(tool_call(call, update))
            }
            "tool_call_update" => return self.tool_result(update),
            _ => return None,
        };
        self.ended_by = None;
        Some(event)
    }

    /// The result a `tool_call_update` brings, once the call is over.
    fn tool_result(&mut self, update: &Value) -> Option<TurnEvent> {
        let call_id = str_at(update, "/toolCallId").to_owned();
        let exit = update
            .pointer("/rawOutput/exit_code")
            .and_then(Value::as_i64);
        let state = match str_at(update, "/status") {
            // `agy` completes a command that failed.
            "completed" if exit.unwrap_or(0) == 0 => ToolState::Completed,
            "failed" if self.stopping => ToolState::Stopped,
            "completed" | "failed" => ToolState::Failed,
            _ => return None,
        };
        let output = if self.declined.contains(&call_id) {
            Some(DECLINED.to_owned())
        } else if state == ToolState::Stopped {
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

    /// The call permission request `request` is about was declined.
    fn declined(&mut self, request: &Value) {
        let title = one_line(str_at(request, "/toolCall/title"));
        self.ended_by = Some(title);
        let call = str_at(request, "/toolCall/toolCallId");
        self.declined.insert(call.to_owned());
    }
}

/// Tool call `call_id` as it starts. `agy` sends its own tool names and arguments beside
/// ACP's kind and title, which stand in for tools JARVIS doesn't know.
fn tool_call(call_id: String, update: &Value) -> jarvis_proto::ToolPart {
    let args = update.get("args").or_else(|| update.get("rawInput"));
    let args = args.cloned().unwrap_or_default();
    let mut part = tool_part(call_id, str_at(update, "/name").to_owned(), &args);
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

/// The models `agy` offers, as `agy models` lists them; none when it isn't installed. Waits
/// for the network: about two seconds.
pub(crate) fn fetch_models() -> Result<Vec<ModelEntry>, String> {
    let mut command = Command::new(program());
    command
        .arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(acp::not_started(&err)),
    };
    let deadline = Instant::now() + MODELS_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("`agy models` doesn't answer".to_owned());
            }
        }
    };
    // Far less than a pipe holds, so `agy` never waited for it to be read.
    let read = |pipe: Option<&mut dyn Read>| {
        let mut text = String::new();
        if let Some(pipe) = pipe {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    };
    let listed = read(child.stdout.as_mut().map(|pipe| pipe as &mut dyn Read));
    let models = parse_models(&listed);
    if status.success() && !models.is_empty() {
        return Ok(models);
    }
    let errors = read(child.stderr.as_mut().map(|pipe| pipe as &mut dyn Read));
    let said = listed.lines().chain(errors.lines());
    let last = said.rev().find(|line| !line.trim().is_empty());
    Err(last.unwrap_or("`agy models` lists none").trim().to_owned())
}

/// Reads `agy models`: a line per model and effort, `gemini-4-neon-high<TAB>Gemini Neon (High)`.
fn parse_models(listed: &str) -> Vec<ModelEntry> {
    let mut models: Vec<ModelEntry> = Vec::new();
    for (id, name) in listed.lines().filter_map(|line| line.split_once('\t')) {
        let (id, name) = (id.trim(), name.trim());
        let split = id.rsplit_once('-').and_then(|(model, effort)| {
            let effort = EffortLevel::from_id(effort)?;
            let name = name.rsplit_once(" (").map_or(name, |(name, _)| name);
            Some((model, name, Some(effort)))
        });
        let (id, name, effort) = split.unwrap_or((id, name, None));
        let at = models.iter().position(|m| m.id == id).unwrap_or_else(|| {
            models.push(ModelEntry {
                harness: HarnessKind::Antigravity,
                id: id.to_owned(),
                name: name.to_owned(),
                detail: String::new(),
                // `agy` only tells once a session runs.
                context_window: 0,
                efforts: Vec::new(),
                default_effort: EffortLevel::Medium,
            });
            models.len() - 1
        });
        models[at].efforts.extend(effort);
    }
    for model in &mut models {
        model
            .efforts
            .sort_by_key(|e| EffortLevel::ALL.iter().position(|all| all == e));
        if model.efforts.is_empty() {
            "fixed thinking".clone_into(&mut model.detail);
            model.efforts.push(model.default_effort);
            continue;
        }
        let ids: Vec<_> = model.efforts.iter().map(|e| e.id()).collect();
        model.detail = format!("thinking {}", ids.join("/"));
        // `agy`'s own defaults.
        let default = if model.id.starts_with("claude") {
            EffortLevel::Medium
        } else {
            EffortLevel::High
        };
        model.default_effort = if model.efforts.contains(&default) {
            default
        } else {
            model.efforts[0]
        };
    }
    models
}

/// The models kept at `path` by [`save_models`]; none if there are none to read.
pub(crate) fn load_models(path: &Path) -> Vec<ModelEntry> {
    let bytes = std::fs::read(path).unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// Keeps `models` at `path`, to show at once the next time jarvisd starts.
pub(crate) fn save_models(path: &Path, models: &[ModelEntry]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(models)?)?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use jarvis_proto::{ChatMessage, MessagePart, MessageRole, new_id};
    use serde_json::json;

    use super::*;
    use crate::mock_agy;
    use crate::parts::{apply_event, finish_message};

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
    }

    impl Ran {
        fn tools(&self) -> Vec<&jarvis_proto::ToolPart> {
            let parts = self.reply.parts.iter();
            parts
                .filter_map(|part| match part {
                    MessagePart::Tool(tool) => Some(tool),
                    _ => None,
                })
                .collect()
        }
    }

    /// Runs `prompt` in `session`, interrupting it at its first tool call if `stop`.
    fn run(acp: &Acp, session: Option<&str>, prompt: &str, stop: bool) -> Ran {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (cancel_tx, cancel) = oneshot::channel();
        let cancel_tx = RefCell::new(Some(cancel_tx));
        let ran = RefCell::new(Ran {
            reply: ChatMessage::new(new_id(), MessageRole::Assistant, String::new()),
            session: None,
            outcome: Err("still running".into()),
            interrupted: false,
        });
        let turn = AntigravityTurn {
            acp: acp.clone(),
            session: session.map(str::to_owned),
            workspace: "/work/kettle".into(),
            model: "gemini-4-neon".into(),
            effort: EffortLevel::Low,
            prompt: prompt.into(),
            images: false,
            cancel,
        };
        exec.block_on(turn.run(|update| {
            let ran = &mut *ran.borrow_mut();
            match update {
                TaskUpdate::Event(event) => {
                    if stop
                        && matches!(event, TurnEvent::ToolCall(_))
                        && let Some(cancel) = cancel_tx.borrow_mut().take()
                    {
                        cancel.send(()).unwrap();
                    }
                    apply_event(&mut ran.reply, "", event);
                }
                TaskUpdate::Antigravity(session) => ran.session = Some(session),
                TaskUpdate::TurnFinished {
                    outcome,
                    interrupted,
                    ..
                } => {
                    finish_message(&mut ran.reply, outcome.clone(), None);
                    (ran.outcome, ran.interrupted) = (outcome, interrupted);
                }
                _ => panic!("not an Antigravity turn's update"),
            }
        }));
        ran.into_inner()
    }

    #[test]
    fn a_turn_shows_its_steps_and_a_declined_call_says_why_it_ended() {
        let acp = mock_agy::acp(&["tools"]);
        let ran = run(&acp, None, LIST, false);
        assert_eq!(ran.outcome, Ok(String::new()));
        assert!(!ran.interrupted);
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
        let ran = run(&acp, Some(&session), THREADS, false);
        assert_eq!(ran.session, None);
        assert_eq!(ran.tools()[0].state, ToolState::Failed);
        assert_eq!(ran.tools()[0].output.as_deref(), Some(DECLINED));
        let error = ran.outcome.unwrap_err();
        assert!(error.contains("`Run mcp_jarvis_list_threads`"), "{error}");
        acp.shut_down();
    }

    #[test]
    fn an_interrupt_stops_the_running_command() {
        let acp = mock_agy::acp(&["steer-cancel"]);
        let prompt = "Run `sleep 30; echo late` with run_command and wait for it to finish.";
        let ran = run(&acp, None, prompt, true);
        assert!(ran.interrupted);
        assert_eq!(ran.outcome, Ok(String::new()));
        assert_eq!(ran.tools()[0].state, ToolState::Stopped);
        assert_eq!(ran.tools()[0].output, None);
        let ran = run(&acp, ran.session.as_deref(), "Say only OK.", false);
        assert_eq!(ran.reply.content, "OK");
        acp.shut_down();
    }

    #[test]
    fn a_turn_after_agy_stopped_resumes_the_session() {
        let acp = mock_agy::acp(&["tools!", "crash-resume"]);
        let error = run(&acp, None, LIST, false).outcome.unwrap_err();
        assert!(error.ends_with("unexpectedly: out of kettles"), "{error}");
        let session = "bef47dfe-7dd2-49a7-b87c-5d409345d6ff";
        let prompt = "Without tools: which fruit did I name? One word.";
        let ran = run(&acp, Some(session), prompt, false);
        assert_eq!((ran.session, ran.reply.content.as_str()), (None, "PLUM"));
        acp.shut_down();
    }

    #[test]
    fn a_deleted_conversation_starts_over_but_an_unreadable_one_fails() {
        let acp = mock_agy::acp(&["gone"]);
        let deleted = "f1c8a8e1-2f09-413b-8824-3619853e6d5d";
        let ran = run(&acp, Some(deleted), "Say only HELLO.", false);
        assert_eq!(ran.reply.content, "HELLO");
        let session = ran.session.unwrap();
        assert_ne!(session, deleted);
        acp.shut_down();

        // `agy` still lists it: starting over would lose it.
        let acp = mock_agy::acp(&["gone-listed"]);
        let ran = run(&acp, Some(deleted), "Say only HELLO.", false);
        assert_eq!(ran.session, None);
        let error = ran.outcome.unwrap_err();
        assert!(error.contains("Failed to read session"), "{error}");
        acp.shut_down();
    }

    #[test]
    fn failures_say_what_to_do() {
        let acp = mock_agy::acp(&["signed-out"]);
        let error = run(&acp, None, "Hi", false).outcome.unwrap_err();
        assert!(error.contains("agy login"), "{error}");
        acp.shut_down();
        let missing = Acp::new(|| Command::new("/nonexistent/agy"));
        let error = run(&missing, None, "Hi", false).outcome.unwrap_err();
        assert!(error.contains("JARVIS_AGY_BIN"), "{error}");
    }

    #[test]
    fn subagents_and_failed_commands_show_as_such() {
        let mut feed = Feed::default();
        let call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "a", "name": "invoke_subagent",
            "kind": "other", "title": "Run invoke_subagent",
            "args": {"Prompt": "Read README.md", "Role": "Port Reader", "TypeName": "research"},
        });
        let Some(TurnEvent::ToolCall(part)) = feed.event(&call) else {
            panic!("no tool call");
        };
        assert_eq!(
            (part.kind, part.title.as_str(), part.subject.as_str()),
            (ToolKind::Subagent, "Port Reader", "Read README.md")
        );
        // A tool JARVIS doesn't know goes by ACP's kind and `agy`'s summary.
        let call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "b", "name": "scan", "kind": "search",
            "title": "Run scan", "args": {"Pattern": "x", "toolSummary": "Find the port"},
        });
        let Some(TurnEvent::ToolCall(part)) = feed.event(&call) else {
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

    #[test]
    fn models_come_with_their_efforts() {
        let listed = "Fetching available models...\n\
            gemini-4-neon-high\tGemini Neon (High)\n\
            gemini-4-neon-xhigh\tGemini Neon (XHigh)\n\
            gemini-4-neon-low\tGemini Neon (Low)\n\
            gemini-pro-orchestrator-neon\tOrchestrator (Neon)\n\
            claude-opus-5-5-low\tClaude Opus 5.5 (Low)\n\
            claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)\n";
        use EffortLevel::{High, Low, Medium, Xhigh};
        let models = parse_models(listed);
        let shown: Vec<_> = models
            .iter()
            .map(|m| {
                (
                    m.id.as_str(),
                    m.name.as_str(),
                    m.efforts.as_slice(),
                    m.default_effort,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "gemini-4-neon",
                    "Gemini Neon",
                    &[Low, High, Xhigh][..],
                    High
                ),
                (
                    "gemini-pro-orchestrator-neon",
                    "Orchestrator (Neon)",
                    &[Medium][..],
                    Medium
                ),
                (
                    "claude-opus-5-5",
                    "Claude Opus 5.5",
                    &[Low, Medium][..],
                    Medium
                ),
            ]
        );
        let path = std::env::temp_dir().join(format!("jarvisd-models-{}.json", new_id()));
        assert!(load_models(&path).is_empty());
        save_models(&path, &models).unwrap();
        assert_eq!(load_models(&path), models);
        std::fs::remove_file(path).unwrap();
    }
}
