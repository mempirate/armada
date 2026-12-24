//! Turns Nanocode agent events into the structured parts of an assistant message.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use armada_proto::{
    CallUse, ChatMessage, HarnessKind, MessagePart, MessageRole, ServerEvent, ToolKind, ToolPart,
    ToolState, is_id,
};
use nanocode::agent::events::{
    AgentEvent, AgentEventData, AgentEventKind, AssistantMessage, ModelCallTiming, RunEvent,
    ToolCall, ToolStatus,
};
use nanocode::agent::session::ToolOutcome;
use nanocode::durability::TranscriptItem;
use serde::Deserialize;
use serde_json::Value;

use crate::artifact_tools;
use crate::threads;

/// How much tool output a part keeps: the tail, where results and errors usually are.
const OUTPUT_LIMIT: usize = 8 * 1024;
/// Longest tool subject, in chars.
const SUBJECT_LIMIT: usize = 160;
/// Longest argument the fallback subject of an unknown tool shows, in chars.
const SHORT_ARG: usize = 60;

/// A change to a turn's assistant message, decoded from one agent event.
#[derive(Debug)]
pub(crate) enum TurnEvent {
    Text(String),
    Reasoning {
        text: String,
        /// It starts a thought of its own, rather than going on with the one before.
        new: bool,
    },
    /// Full edit targets travel separately from the truncated, human-readable subject.
    ToolCall(ToolPart, Vec<String>),
    /// This call, which may be new, waits for the user's approval.
    Asked(ToolPart, Vec<String>),
    ToolResult {
        call_id: String,
        state: ToolState,
        duration_ms: Option<u64>,
        output: Option<String>,
    },
    Error(String),
    /// How many tokens the context holds, from a harness that tells no more than that.
    Context(u64),
    /// A model call ended: what it used, how long it took (unless it was replayed from the
    /// session), and the id of its response.
    Call {
        call: CallUse,
        time: Option<CallTime>,
        response: Option<String>,
    },
    /// The agent read the steer with this id: its prompt belongs in the transcript here.
    Steered(String),
    /// Work in the background finished, and the agent was told of it here.
    Background(Vec<String>),
}

/// One turn's edit calls, including any subagent calls observed during that turn.
/// A tool may ask for permission before it runs. Only a successful result confirms it.
#[derive(Default)]
pub(crate) struct Edits {
    pending: HashMap<(Option<u64>, String), Vec<String>>,
    pub(crate) completed: HashSet<String>,
}

impl Edits {
    pub(crate) fn observe(&mut self, agent: Option<u64>, event: &TurnEvent) {
        match event {
            TurnEvent::ToolCall(tool, paths) | TurnEvent::Asked(tool, paths)
                if !paths.is_empty() =>
            {
                self.pending
                    .insert((agent, tool.call_id.clone()), paths.clone());
            }
            TurnEvent::ToolResult { call_id, state, .. } if !self.pending.is_empty() => {
                if let Some(paths) = self.pending.remove(&(agent, call_id.clone()))
                    && *state == ToolState::Completed
                {
                    self.completed.extend(paths);
                }
            }
            _ => {}
        }
    }
}

/// How long a model call took, and how long until its first token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CallTime {
    pub(crate) took_ms: u64,
    pub(crate) first_ms: Option<u64>,
}

/// The part of a `model_call.completed` payload that sizes the context and times the call.
/// `input_tokens` counts cached input too: Nanocode adds Claude's cache reads and writes back
/// in.
#[derive(Deserialize)]
struct ModelCallPayload {
    #[serde(default)]
    response_id: Option<String>,
    usage: Option<ModelCallUsage>,
    #[serde(default)]
    duration_ns: u64,
    #[serde(default)]
    timing: ModelCallTiming,
}

#[derive(Deserialize)]
struct ModelCallUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    input_tokens_details: Option<ModelCallCache>,
    #[serde(default)]
    output_tokens: u64,
}

#[derive(Default, Deserialize)]
struct ModelCallCache {
    #[serde(default)]
    cached_tokens: u64,
    #[serde(default)]
    cache_write_tokens: u64,
}

/// A `tool.result` payload, decoded leniently because backends differ: Claude sends
/// `result` as `{"text": …}` or `{"content_blocks": […]}` (which Nanocode's
/// `ToolResultEvent` rejects), and code-mode nested results may omit `duration_ns` and
/// `structured_result`.
#[derive(Deserialize)]
struct ToolResultPayload {
    call_id: String,
    status: ToolStatus,
    #[serde(default)]
    duration_ns: Option<u64>,
    #[serde(default)]
    result: Value,
}

fn item_key(item_id: Option<&str>, model_call_index: u32) -> Cow<'_, str> {
    item_id.map_or_else(
        || Cow::Owned(format!("call-{model_call_index}")),
        Cow::Borrowed,
    )
}

/// Decodes the events a transcript shows; other kinds are skipped without decoding.
/// `streamed_items` keeps complete assistant messages from repeating streamed deltas, and
/// tells thoughts apart.
pub(crate) fn decode_event(
    event: &AgentEvent,
    streamed_items: &mut HashSet<String>,
) -> Option<TurnEvent> {
    match event.kind {
        AgentEventKind::AssistantDelta => {
            let delta = event.text_delta()?.ok()?;
            if delta.text.is_empty() {
                return None;
            }
            let key = item_key(delta.item_id.as_deref(), delta.model_call_index);
            if !streamed_items.contains(key.as_ref()) {
                streamed_items.insert(key.into_owned());
            }
            Some(TurnEvent::Text(delta.text.into_owned()))
        }
        // A complete message only adds text for items that were not streamed as deltas.
        AgentEventKind::AssistantMessage => {
            let msg = event.decode_payload::<AssistantMessage>().ok()?;
            let key = item_key(msg.item_id.as_deref(), msg.model_call_index).into_owned();
            (!msg.text.is_empty() && streamed_items.insert(key))
                .then_some(TurnEvent::Text(msg.text))
        }
        AgentEventKind::ReasoningSummaryDelta => {
            let delta = event.text_delta()?.ok()?;
            if delta.text.is_empty() {
                return None;
            }
            // Only Claude names its thoughts; the others' go by model call.
            let key = match &delta.item_id {
                Some(id) => id.clone().into_owned(),
                None => format!("thoughts-{}", delta.model_call_index),
            };
            Some(TurnEvent::Reasoning {
                text: delta.text.into_owned(),
                new: streamed_items.insert(key),
            })
        }
        AgentEventKind::ToolCall => {
            let call = event.decode_payload::<ToolCall>().ok()?;
            let args = call.decode_arguments().unwrap_or(Value::Null);
            let part = tool_part(call.call_id, call.tool, &args);
            let paths = edit_paths(&part, &args);
            Some(TurnEvent::ToolCall(part, paths))
        }
        AgentEventKind::ToolResult => {
            let result = event.decode_payload::<ToolResultPayload>().ok()?;
            let state = match result.status {
                ToolStatus::Completed => ToolState::Completed,
                ToolStatus::Failed => ToolState::Failed,
                _ => ToolState::Stopped,
            };
            let output = output_text(result.result);
            Some(TurnEvent::ToolResult {
                call_id: result.call_id,
                state,
                duration_ms: result.duration_ns.map(|ns| ns / 1_000_000),
                output: (!output.trim().is_empty()).then(|| truncate_output(&output)),
            })
        }
        AgentEventKind::ModelCallCompleted => {
            let payload = event.decode_payload::<ModelCallPayload>().ok()?;
            let usage = payload.usage?;
            let cache = usage.input_tokens_details.unwrap_or_default();
            let call = CallUse {
                input: usage.input_tokens,
                cached: cache.cached_tokens,
                written: cache.cache_write_tokens,
                output: usage.output_tokens,
            };
            let time = (!payload.timing.replayed).then(|| CallTime {
                took_ms: payload.duration_ns / 1_000_000,
                first_ms: payload.timing.first_output_ns.map(|ns| ns / 1_000_000),
            });
            (call.input + call.output > 0).then_some(TurnEvent::Call {
                call,
                time,
                response: payload.response_id,
            })
        }
        AgentEventKind::RunSteered => match event.data().ok()? {
            AgentEventData::Run(RunEvent::Steered(steered)) => {
                steered.message_id.map(TurnEvent::Steered)
            }
            _ => None,
        },
        // Observational notices share this kind; only real run errors become parts.
        AgentEventKind::RunError => match event.data().ok()? {
            AgentEventData::Run(RunEvent::Error(error)) => Some(TurnEvent::Error(error.message)),
            _ => None,
        },
        _ => None,
    }
}

/// Applies `event` to a turn's assistant message and returns the event that lets clients
/// make the same change, or `None` when nothing changed.
pub(crate) fn apply_event(
    msg: &mut ChatMessage,
    thread_id: &str,
    event: TurnEvent,
) -> Option<ServerEvent> {
    let (thread_id, message_id) = (thread_id.to_owned(), msg.id.clone());
    let index = match event {
        // The thread keeps the context size, not the message (see `DaemonState`).
        TurnEvent::Context(_) | TurnEvent::Call { .. } => return None,
        // The daemon moves a read steer (or a notice) into the transcript itself.
        TurnEvent::Steered(_) | TurnEvent::Background(_) => return None,
        TurnEvent::Text(text) => {
            msg.push_text(&text);
            return Some(ServerEvent::Delta {
                thread_id,
                message_id,
                text,
            });
        }
        TurnEvent::Reasoning { mut text, new } => {
            // Thoughts in a row share a part, as paragraphs.
            if new && matches!(msg.parts.last(), Some(MessagePart::Reasoning { .. })) {
                text.insert_str(0, "\n\n");
            }
            msg.push_reasoning(&text);
            return Some(ServerEvent::ReasoningDelta {
                thread_id,
                message_id,
                text,
            });
        }
        TurnEvent::ToolCall(part, _) => {
            msg.parts.push(MessagePart::Tool(part));
            msg.parts.len() - 1
        }
        TurnEvent::Asked(asked, _) => match tool_mut(msg, &asked.call_id) {
            Some((index, tool)) => {
                tool.state = asked.state;
                tool.approval = asked.approval;
                index
            }
            None => {
                msg.parts.push(MessagePart::Tool(asked));
                msg.parts.len() - 1
            }
        },
        TurnEvent::ToolResult {
            call_id,
            state,
            duration_ms,
            output,
        } => {
            let (index, tool) = tool_mut(msg, &call_id)?;
            let keep_output = state == ToolState::Failed
                || matches!(
                    tool.kind,
                    ToolKind::Shell | ToolKind::Fetch | ToolKind::Subagent | ToolKind::Other
                );
            tool.state = state;
            tool.duration_ms = duration_ms;
            tool.approval = None;
            // `create_artifact` learns its artifact id from the completed tool result.
            if tool.kind == ToolKind::Artifact
                && tool.artifact_id.is_none()
                && state == ToolState::Completed
            {
                tool.artifact_id = output
                    .as_deref()
                    .and_then(artifact_tools::created_artifact_id);
            }
            // A message to a thread shows what it said, not that it was delivered.
            if tool.tool != threads::MESSAGE || state == ToolState::Failed {
                tool.output = output.filter(|_| keep_output);
            }
            index
        }
        TurnEvent::Error(message) => {
            let part = MessagePart::Error { message };
            if msg.parts.contains(&part) {
                return None;
            }
            msg.parts.push(part);
            msg.parts.len() - 1
        }
    };
    Some(ServerEvent::PartUpdated {
        thread_id,
        message_id,
        index,
        part: msg.parts[index].clone(),
    })
}

/// Tool call `call_id` of `msg`, and which part it is.
pub(crate) fn tool_mut<'a>(
    msg: &'a mut ChatMessage,
    call_id: &str,
) -> Option<(usize, &'a mut ToolPart)> {
    let mut parts = msg.parts.iter_mut().enumerate();
    parts.find_map(|(index, part)| match part {
        MessagePart::Tool(tool) if tool.call_id == call_id => Some((index, tool)),
        _ => None,
    })
}

/// Completes a turn's assistant message: stops unfinished tool calls, records the turn's
/// duration and adds its outcome (the final text when none streamed, or the error).
pub(crate) fn finish_message(
    msg: &mut ChatMessage,
    outcome: Result<String, String>,
    duration_ms: Option<u64>,
) {
    msg.streaming = false;
    msg.duration_ms = duration_ms;
    for part in &mut msg.parts {
        if let MessagePart::Tool(tool) = part
            && matches!(tool.state, ToolState::Running | ToolState::Waiting)
        {
            tool.state = ToolState::Stopped;
            tool.approval = None;
        }
    }
    match outcome {
        Ok(text) if msg.content.is_empty() && !text.is_empty() => msg.push_text(&text),
        Ok(_) => {}
        // A run error already reported this failure.
        Err(_)
            if msg
                .parts
                .iter()
                .any(|p| matches!(p, MessagePart::Error { .. })) => {}
        Err(message) => msg.parts.push(MessagePart::Error { message }),
    }
}

/// Tool call `call_id` as it starts.
pub(crate) fn tool_part(call_id: String, tool: String, args: &Value) -> ToolPart {
    let (kind, title, subject) = classify_tool(&tool, args);
    let message = (tool == threads::MESSAGE)
        .then(|| args.get("message")?.as_str().map(str::to_owned))
        .flatten();
    let artifact_id = (kind == ToolKind::Artifact)
        .then(|| {
            args.get("artifact_id")?
                .as_str()
                .filter(|id| is_id(id))
                .map(str::to_owned)
        })
        .flatten();
    ToolPart {
        call_id,
        tool,
        kind,
        title,
        subject,
        state: ToolState::Running,
        duration_ms: None,
        output: message,
        approval: None,
        artifact_id,
    }
}

/// Summarises a tool call as its kind, a short title and a one-line subject, from the raw
/// tool name and arguments of the Claude, Codex, Pi and Antigravity harnesses and
/// Nanocode's own tools.
pub(crate) fn classify_tool(tool: &str, args: &Value) -> (ToolKind, String, String) {
    let str_at = |pointer: &str| args.pointer(pointer).and_then(Value::as_str);
    let arg = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| args.get(key)?.as_str())
            .unwrap_or_default()
    };
    let path = || arg(&["file_path", "path", "Path"]).into();
    let (kind, title, subject): (_, &str, Cow<str>) = match tool {
        "Read" | "read" | "read_file" | "view_image" => (ToolKind::Read, "Read", path()),
        "Edit" | "edit" | "edit_file" => (ToolKind::Edit, "Edit", path()),
        "Write" | "write" | "write_file" => (ToolKind::Edit, "Write", path()),
        // Freeform calls carry the patch as the whole input.
        "apply_patch" => {
            let files = patch_files(args).collect::<Vec<_>>().join(", ");
            (ToolKind::Edit, "Edit", files.into())
        }
        "Bash" | "bash" | "Monitor" | "exec_command" | "run_command" => (
            ToolKind::Shell,
            "Shell",
            arg(&["command", "cmd", "CommandLine"]).into(),
        ),
        "Grep" | "Glob" => {
            let (pattern, dir) = (arg(&["pattern"]), arg(&["path"]));
            let subject = if dir.is_empty() {
                pattern.into()
            } else {
                format!("{pattern} in {dir}").into()
            };
            (ToolKind::Search, "Search", subject)
        }
        "WebSearch" | "search_web" | "tool_search" => {
            (ToolKind::Search, "Search", arg(&["query"]).into())
        }
        "WebFetch" => (ToolKind::Fetch, "Fetch", arg(&["url"]).into()),
        // `web_search` is Codex's `web__run` under the name Armada gives it (web_search.rs).
        "web__run" | crate::web_search::NAME => {
            let target = str_at("/search_query/0/q").or_else(|| str_at("/open/0/ref_id"));
            (ToolKind::Fetch, "Fetch", target.unwrap_or_default().into())
        }
        "update_plan" => {
            let steps = args.get("plan").and_then(Value::as_array);
            let current = steps.and_then(|steps| {
                steps
                    .iter()
                    .find(|step| step.get("status").and_then(Value::as_str) == Some("in_progress"))
                    .or(steps.first())
            });
            let step = current.and_then(|step| step.get("step")?.as_str());
            (ToolKind::Todo, "Todo", step.unwrap_or_default().into())
        }
        "TaskCreate" | "TaskUpdate" | "TaskGet" | "TaskList" => {
            (ToolKind::Todo, "Todo", arg(&["subject", "taskId"]).into())
        }
        "spawn_agent" => (
            ToolKind::Subagent,
            non_empty(arg(&["role"])).unwrap_or("Subagent"),
            arg(&["task"]).into(),
        ),
        "invoke_subagent" => (
            ToolKind::Subagent,
            non_empty(arg(&["Role"])).unwrap_or("Subagent"),
            arg(&["Prompt"]).into(),
        ),
        "Agent" | "Task" => (
            ToolKind::Subagent,
            non_empty(arg(&["subagent_type"])).unwrap_or("Subagent"),
            non_empty(arg(&["description"]))
                .unwrap_or_else(|| arg(&["prompt"]))
                .into(),
        ),
        "send_agent_message" => (ToolKind::Subagent, "Subagent", arg(&["message"]).into()),
        // The daemon puts the thread's title in place of its id.
        threads::LIST => (ToolKind::Thread, "Listed threads", "".into()),
        threads::READ => (ToolKind::Thread, "Read thread", arg(&["thread_id"]).into()),
        threads::MESSAGE => (ToolKind::Thread, "Messaged", arg(&["thread_id"]).into()),
        artifact_tools::CREATE => (
            ToolKind::Artifact,
            "Created artifact",
            arg(&["title"]).into(),
        ),
        artifact_tools::READ => (
            ToolKind::Artifact,
            "Read artifact",
            arg(&["artifact_id", "path"]).into(),
        ),
        artifact_tools::UPDATE => (
            ToolKind::Artifact,
            "Updated artifact",
            arg(&["title", "artifact_id"]).into(),
        ),
        artifact_tools::LIST => (
            ToolKind::Artifact,
            "Listed artifacts",
            arg(&["scope"]).into(),
        ),
        artifact_tools::REPLY_COMMENT => (
            ToolKind::Artifact,
            "Replied to comment",
            arg(&["artifact_id"]).into(),
        ),
        _ => (ToolKind::Other, tool, short_args(args).into()),
    };
    (kind, title.to_owned(), one_line(&subject))
}

fn non_empty(text: &str) -> Option<&str> {
    Some(text).filter(|text| !text.is_empty())
}

/// Only take structured edit targets. A shell command or a display label isn't evidence
/// that any particular file was written.
pub(crate) fn edit_paths(part: &ToolPart, args: &Value) -> Vec<String> {
    if part.kind != ToolKind::Edit {
        return Vec::new();
    }
    if part.tool == "apply_patch" {
        return patch_files(args).map(str::to_owned).collect();
    }
    ["file_path", "path", "Path"]
        .iter()
        .find_map(|key| args.get(key)?.as_str().and_then(non_empty))
        .map(str::to_owned)
        .into_iter()
        .collect()
}

/// A move changes both the source and destination paths.
fn patch_files(args: &Value) -> impl Iterator<Item = &str> {
    let patch = args.as_str().or_else(|| args.get("input")?.as_str());
    patch
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            [
                "*** Update File: ",
                "*** Add File: ",
                "*** Delete File: ",
                "*** Move to: ",
            ]
            .iter()
            .find_map(|marker| line.strip_prefix(marker))
        })
        .map(str::trim)
        .filter(|path| !path.is_empty())
}

/// Up to three short scalar arguments, or the first line of a freeform input.
fn short_args(args: &Value) -> String {
    match args {
        Value::String(input) => input.clone(),
        Value::Object(fields) => fields
            .values()
            .filter_map(|value| match value {
                Value::String(text) if !text.is_empty() && !text.contains('\n') => {
                    Some(text.clone())
                }
                Value::Number(number) => Some(number.to_string()),
                Value::Bool(flag) => Some(flag.to_string()),
                _ => None,
            })
            .filter(|text| text.chars().count() <= SHORT_ARG)
            .take(3)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// The first non-blank line, trimmed and capped at [`SUBJECT_LIMIT`] chars.
pub(crate) fn one_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    match line.char_indices().nth(SUBJECT_LIMIT) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    }
}

/// The text of a tool result: a plain string, the text items of rich content, or either
/// wrapped as `{"text": …}` / `{"content_blocks": […]}`.
fn output_text(result: Value) -> String {
    match result {
        Value::String(text) => text,
        Value::Object(mut fields) if fields.len() == 1 => {
            match fields
                .remove("text")
                .or_else(|| fields.remove("content_blocks"))
            {
                Some(inner) => output_text(inner),
                None => Value::Object(fields).to_string(),
            }
        }
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.get("text")?.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The last [`OUTPUT_LIMIT`] bytes of `text` (from a char boundary), marked when cut.
pub(crate) fn truncate_output(text: &str) -> String {
    let Some(mut start) = text.len().checked_sub(OUTPUT_LIMIT).filter(|&s| s > 0) else {
        return text.to_owned();
    };
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

/// The id of the `n`th message replayed from a session: a UUIDv7 derived from both, so a
/// thread's stored messages keep their ids across daemon restarts. Its time is the
/// session's own (when the session id is a UUIDv7) plus `n` milliseconds, so a session's
/// messages sort in order; the rest is a hash of the two.
pub(crate) fn replay_id(session_id: &str, n: usize) -> String {
    let start = uuid::Uuid::try_parse(session_id)
        .ok()
        .and_then(|id| id.get_timestamp())
        .map_or(0, |time| {
            let (secs, nanos) = time.to_unix();
            secs * 1000 + u64::from(nanos) / 1_000_000
        });
    let name = format!("armada:{session_id}:{n}");
    let hash = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes());
    let random = hash.as_bytes()[..10]
        .try_into()
        .expect("a UUID has 16 bytes");
    uuid::Builder::from_unix_timestamp_millis(start + n as u64, &random)
        .into_uuid()
        .to_string()
}

/// Gives each message that repeats an earlier one's id its own. armadad used to number a
/// session's replayed messages from 1 again after a compaction, and may have kept those.
pub(crate) fn distinct_ids(messages: &mut [ChatMessage], session_id: &str) {
    let mut seen = HashSet::new();
    for (at, message) in messages.iter_mut().enumerate() {
        if !seen.insert(message.id.clone()) {
            // No message before it has a number this high (see [`replay_steered`]).
            message.id = replay_id(session_id, at + 1);
            seen.insert(message.id.clone());
        }
    }
}

/// Whether a transcript's user item is a prompt someone typed, rather than a note
/// Nanocode injected (a cancelled turn, or background tasks or subagents finishing).
pub(crate) fn is_prompt(text: &str) -> bool {
    !text.trim_start().starts_with("<turn_aborted>") && background_notices(text).is_none()
}

const TASK_NOTIFICATION: &str = "<task-notification>";

/// [`replay_steered`] for a thread without steers.
#[cfg(test)]
pub(crate) fn replay_transcript(
    items: Vec<TranscriptItem>,
    harness: HarnessKind,
    model: &str,
    session_id: &str,
) -> Vec<ChatMessage> {
    replay_steered(items, harness, model, session_id, &BTreeMap::new(), &[])
}

/// Rebuilds a thread's messages from one of its stored sessions' transcripts, like the
/// CLI's session replay: each prompt starts a turn, and everything up to the next prompt
/// becomes that turn's assistant message, built with the same part rules as a live turn.
/// The transcript keeps no times or durations, so neither do the messages. `steers` are
/// the thread's (see [`ThreadEntry::steers`]), and `before` what it showed before these.
///
/// A message's id comes from its place in the thread: part of a session may be in `before`
/// already, with ids of its own, when it was compacted.
///
/// [`ThreadEntry::steers`]: crate::registry::ThreadEntry::steers
pub(crate) fn replay_steered(
    items: Vec<TranscriptItem>,
    harness: HarnessKind,
    model: &str,
    session_id: &str,
    steers: &BTreeMap<usize, String>,
    before: &[ChatMessage],
) -> Vec<ChatMessage> {
    let mut n = before.len();
    let mut next_id = || {
        n += 1;
        replay_id(session_id, n)
    };
    let mut messages = Vec::new();
    let mut turn: Option<ChatMessage> = None;
    // User messages so far in the thread, to tell its steers by their place.
    let mut prompts = before
        .iter()
        .filter(|m| m.role == MessageRole::User)
        .count();
    let finish = |turn: &mut Option<ChatMessage>, messages: &mut Vec<ChatMessage>| {
        if let Some(mut msg) = turn.take() {
            finish_message(&mut msg, Ok(String::new()), None);
            messages.push(msg);
        }
    };
    for item in items {
        let event =
            match item {
                // Nanocode records a cancelled turn as a note to the model.
                TranscriptItem::User(text) if text.trim_start().starts_with("<turn_aborted>") => {
                    TurnEvent::Error("Turn interrupted".to_owned())
                }
                TranscriptItem::User(text) => {
                    finish(&mut turn, &mut messages);
                    match background_notices(&text) {
                        Some(notices) => messages.extend(notices.into_iter().map(|content| {
                            ChatMessage::new(next_id(), MessageRole::System, content)
                        })),
                        None => {
                            let (from, text) = match threads::received(&text) {
                                Some((from, said)) => (Some(from), said.to_owned()),
                                None => (None, text),
                            };
                            let steered = steers.get(&prompts) == Some(&text);
                            prompts += 1;
                            messages.push(ChatMessage {
                                from,
                                steered,
                                ..ChatMessage::new(next_id(), MessageRole::User, text)
                            });
                        }
                    }
                    continue;
                }
                TranscriptItem::Assistant(text) if text.is_empty() => continue,
                TranscriptItem::Assistant(text) => TurnEvent::Text(text),
                TranscriptItem::Reasoning(text) if text.trim().is_empty() => continue,
                TranscriptItem::Reasoning(text) => TurnEvent::Reasoning { text, new: true },
                TranscriptItem::Tool {
                    call_id,
                    name,
                    arguments,
                    ..
                } => TurnEvent::ToolCall(
                    tool_part(call_id, name, &stored_arguments(arguments)),
                    vec![],
                ),
                TranscriptItem::ToolResult {
                    call_id,
                    output,
                    outcome,
                } => {
                    let output = stored_output(output);
                    TurnEvent::ToolResult {
                        call_id,
                        state: match outcome {
                            ToolOutcome::Completed => ToolState::Completed,
                            ToolOutcome::Failed => ToolState::Failed,
                            ToolOutcome::Unknown => ToolState::Stopped,
                        },
                        duration_ms: None,
                        output: (!output.trim().is_empty()).then(|| truncate_output(&output)),
                    }
                }
            };
        let msg = turn.get_or_insert_with(|| ChatMessage {
            harness: Some(harness),
            model: Some(model.to_owned()),
            streaming: true,
            ..ChatMessage::new(next_id(), MessageRole::Assistant, String::new())
        });
        apply_event(msg, "", event);
    }
    finish(&mut turn, &mut messages);
    messages
}

/// The arguments of a tool call as a transcript stores them: as they are, or in the whole call
/// as the provider's API has it (Claude's `tool_use`, Codex's `function_call`).
fn stored_arguments(stored: String) -> Value {
    // Freeform tools (e.g. `apply_patch`) take their input as a bare string.
    let parse = |text: String| serde_json::from_str(&text).unwrap_or(Value::String(text));
    let mut args = parse(stored);
    let field = match args.get("type").and_then(Value::as_str) {
        Some("tool_use" | "server_tool_use" | "mcp_tool_use" | "custom_tool_call") => "input",
        Some("function_call") => "arguments",
        _ => return args,
    };
    match args.get_mut(field).map(Value::take) {
        Some(Value::String(inner)) => parse(inner),
        Some(inner) => inner,
        None => args,
    }
}

/// The text of a tool's output as a transcript stores it: as it is, as rich content, or either
/// in Nanocode's `ToolOutput`.
fn stored_output(stored: String) -> String {
    match serde_json::from_str::<Value>(&stored) {
        Ok(Value::Object(mut fields))
            if fields.contains_key("success") && fields.contains_key("output") =>
        {
            output_text(fields.remove("output").unwrap_or_default())
        }
        Ok(value @ (Value::Object(_) | Value::Array(_))) => output_text(value),
        _ => stored,
    }
}

/// What a prompt Nanocode injects when subagents finish says to the user: `None` for any
/// other prompt. The agent gets their results in it, which its reply is about.
fn subagent_notice(text: &str) -> Option<String> {
    let (body, mark) = text.trim_end().rsplit_once('\n')?;
    if !mark.starts_with("<subagent_completion agent_id=") {
        return None;
    }
    let first = body.lines().next()?;
    if let Some(count) = first.strip_suffix(" subagents finished:") {
        return Some(format!("{count} subagents finished"));
    }
    let (id, what) = first.strip_prefix("Subagent ")?.split_once(' ')?;
    Some(if what.starts_with("completed") {
        format!("Subagent {id} finished")
    } else if what.starts_with("was interrupted") {
        format!("Subagent {id} was interrupted")
    } else {
        first.to_owned()
    })
}

/// The summaries of the background tasks and subagents that a prompt Nanocode injects says
/// finished, as the CLI shows them; `None` for a real prompt.
pub(crate) fn background_notices(text: &str) -> Option<Vec<String>> {
    if let Some(notice) = subagent_notice(text) {
        return Some(vec![notice]);
    }
    const OPEN: &str = TASK_NOTIFICATION;
    let rest = text.trim_start().strip_prefix(OPEN)?;
    let tag = |notification: &str, name: &str| {
        notification
            .split_once(&format!("<{name}>"))
            .and_then(|(_, rest)| rest.split_once(&format!("</{name}>")))
            .map(|(value, _)| {
                value
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&amp;", "&")
            })
    };
    Some(
        rest.split(OPEN)
            .map(|notification| {
                tag(notification, "summary").unwrap_or_else(|| {
                    tag(notification, "task-id").map_or_else(
                        || "Background task finished".to_owned(),
                        |id| format!("Background task {id} finished"),
                    )
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use armada_proto::MessageRole;
    use serde_json::json;

    #[test]
    fn finished_subagents_replay_as_notices() {
        let done = |first: &str, status: &str| {
            format!(
                "{first}\n\nContinue the current task.\n\n\
                 <subagent_completion agent_id=\"2\" status=\"{status}\" />"
            )
        };
        let items = vec![
            TranscriptItem::User("Spawn two".into()),
            TranscriptItem::Assistant("Spawned".into()),
            TranscriptItem::User(done(
                "Subagent 2 completed with this structured result:\n\"MANGO\"",
                "completed",
            )),
            TranscriptItem::Assistant("It said MANGO".into()),
            TranscriptItem::User(done("Subagent 2 failed: no disk", "failed")),
            TranscriptItem::User(done(
                "Subagent 2 was interrupted before finishing. Continue",
                "interrupted",
            )),
            TranscriptItem::User(done(
                "2 subagents finished:\nSubagent 1 completed: a\nSubagent 2 completed: b",
                "completed",
            )),
            TranscriptItem::User("What is <subagent_completion agent_id=?".into()),
        ];
        let steers = BTreeMap::from([(1, "What is <subagent_completion agent_id=?".to_owned())]);
        let messages = replay_steered(items, HarnessKind::Claude, "m", "s", &steers, &[]);
        let shown: Vec<_> = messages
            .iter()
            .map(|m| (m.role, m.content.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                (MessageRole::User, "Spawn two"),
                (MessageRole::Assistant, "Spawned"),
                (MessageRole::System, "Subagent 2 finished"),
                (MessageRole::Assistant, "It said MANGO"),
                (MessageRole::System, "Subagent 2 failed: no disk"),
                (MessageRole::System, "Subagent 2 was interrupted"),
                (MessageRole::System, "2 subagents finished"),
                (MessageRole::User, "What is <subagent_completion agent_id=?"),
            ]
        );
        assert!(messages.last().unwrap().steered, "notices don't count");
    }

    #[test]
    fn classifies_harness_tools() {
        let cases = [
            (
                "Read",
                json!({"file_path": "src/lib.rs", "limit": 10}),
                ToolKind::Read,
                "Read",
                "src/lib.rs",
            ),
            (
                "read",
                json!({"path": "a.rs"}),
                ToolKind::Read,
                "Read",
                "a.rs",
            ),
            (
                "read_file",
                json!({"Path": "/x/b.rs", "StartLine": 1}),
                ToolKind::Read,
                "Read",
                "/x/b.rs",
            ),
            (
                "view_image",
                json!({"path": "shot.png"}),
                ToolKind::Read,
                "Read",
                "shot.png",
            ),
            (
                "Edit",
                json!({"file_path": "c.rs", "old_string": "a", "new_string": "b"}),
                ToolKind::Edit,
                "Edit",
                "c.rs",
            ),
            (
                "edit",
                json!({"path": "c.rs", "edits": []}),
                ToolKind::Edit,
                "Edit",
                "c.rs",
            ),
            (
                "edit_file",
                json!({"Path": "c.rs", "Target": "a"}),
                ToolKind::Edit,
                "Edit",
                "c.rs",
            ),
            (
                "Write",
                json!({"file_path": "d.rs", "content": "x"}),
                ToolKind::Edit,
                "Write",
                "d.rs",
            ),
            (
                "write_file",
                json!({"Path": "d.rs", "Content": "x"}),
                ToolKind::Edit,
                "Write",
                "d.rs",
            ),
            (
                "apply_patch",
                json!(
                    "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** Add File: b.rs\n+z\n*** End Patch"
                ),
                ToolKind::Edit,
                "Edit",
                "a.rs, b.rs",
            ),
            (
                "apply_patch",
                json!({"input": "*** Delete File: old.rs\n"}),
                ToolKind::Edit,
                "Edit",
                "old.rs",
            ),
            (
                "Bash",
                json!({"command": "cargo test\necho done", "description": "Run tests"}),
                ToolKind::Shell,
                "Shell",
                "cargo test",
            ),
            (
                "bash",
                json!({"command": "ls"}),
                ToolKind::Shell,
                "Shell",
                "ls",
            ),
            (
                "exec_command",
                json!({"cmd": "rg foo", "workdir": "/x"}),
                ToolKind::Shell,
                "Shell",
                "rg foo",
            ),
            (
                "run_command",
                json!({"CommandLine": "make", "IsDaemon": false}),
                ToolKind::Shell,
                "Shell",
                "make",
            ),
            (
                "Grep",
                json!({"pattern": "fn main", "path": "src"}),
                ToolKind::Search,
                "Search",
                "fn main in src",
            ),
            (
                "Glob",
                json!({"pattern": "**/*.rs"}),
                ToolKind::Search,
                "Search",
                "**/*.rs",
            ),
            (
                "WebSearch",
                json!({"query": "rust 2024"}),
                ToolKind::Search,
                "Search",
                "rust 2024",
            ),
            (
                "search_web",
                json!({"query": "rune ui"}),
                ToolKind::Search,
                "Search",
                "rune ui",
            ),
            (
                "WebFetch",
                json!({"url": "https://a.dev", "prompt": "x"}),
                ToolKind::Fetch,
                "Fetch",
                "https://a.dev",
            ),
            (
                "web__run",
                json!({"search_query": [{"q": "nanocode"}]}),
                ToolKind::Fetch,
                "Fetch",
                "nanocode",
            ),
            (
                "web__run",
                json!({"open": [{"ref_id": "https://b.dev"}]}),
                ToolKind::Fetch,
                "Fetch",
                "https://b.dev",
            ),
            (
                "web_search",
                json!({"search_query": [{"q": "rust"}], "response_length": "short"}),
                ToolKind::Fetch,
                "Fetch",
                "rust",
            ),
            (
                "update_plan",
                json!({"plan": [{"step": "Read", "status": "completed"}, {"step": "Write", "status": "in_progress"}]}),
                ToolKind::Todo,
                "Todo",
                "Write",
            ),
            (
                "TaskCreate",
                json!({"subject": "Fix bug", "description": "x"}),
                ToolKind::Todo,
                "Todo",
                "Fix bug",
            ),
            (
                "TaskUpdate",
                json!({"taskId": "3", "status": "completed"}),
                ToolKind::Todo,
                "Todo",
                "3",
            ),
            (
                "spawn_agent",
                json!({"role": "reviewer", "task": "Review the diff\nCarefully"}),
                ToolKind::Subagent,
                "reviewer",
                "Review the diff",
            ),
            (
                "Agent",
                json!({"subagent_type": "Explore", "description": "Find tests", "prompt": "..."}),
                ToolKind::Subagent,
                "Explore",
                "Find tests",
            ),
            (
                "Task",
                json!({"prompt": "Do it"}),
                ToolKind::Subagent,
                "Subagent",
                "Do it",
            ),
            (
                "send_agent_message",
                json!({"agent_id": 2, "message": "status?"}),
                ToolKind::Subagent,
                "Subagent",
                "status?",
            ),
            (
                "exec",
                json!("const r = await tools.Bash({});\ntext(r)"),
                ToolKind::Other,
                "exec",
                "const r = await tools.Bash({});",
            ),
            (
                "mcp__x__y",
                json!({"a": "short", "b": 2, "c": "multi\nline", "d": true, "e": "x"}),
                ToolKind::Other,
                "mcp__x__y",
                "short 2 true",
            ),
        ];
        for (tool, args, kind, title, subject) in cases {
            assert_eq!(
                classify_tool(tool, &args),
                (kind, title.to_owned(), subject.to_owned()),
                "{tool}"
            );
        }
    }

    #[test]
    fn caps_subjects_and_keeps_the_output_tail() {
        let (_, _, subject) = classify_tool("Bash", &json!({"command": "é".repeat(200)}));
        assert_eq!(subject, format!("{}…", "é".repeat(SUBJECT_LIMIT)));

        assert_eq!(truncate_output("short"), "short");
        let long = format!("{}{}", "é".repeat(OUTPUT_LIMIT), "tail");
        let cut = truncate_output(&long);
        assert!(cut.starts_with('…') && cut.ends_with("tail"));
        assert!(cut.len() <= OUTPUT_LIMIT + '…'.len_utf8());
    }

    fn event(seq: u64, kind: &str, payload: Value) -> AgentEvent {
        serde_json::from_value(json!({
            "protocol_version": 1,
            "request_id": "req",
            "seq": seq,
            "type": kind,
            "payload": payload,
        }))
        .unwrap()
    }

    #[test]
    fn edits_require_a_successful_result_from_the_same_agent() {
        let call = |tool: &str, arguments: Value| {
            let payload = json!({
                "model_call_index": 0, "call_id": "c", "tool": tool, "arguments": arguments
            });
            decode_event(&event(1, "tool.call", payload), &mut HashSet::new()).unwrap()
        };
        let finish = |state| TurnEvent::ToolResult {
            call_id: "c".into(),
            state,
            duration_ms: None,
            output: None,
        };
        let mut edits = Edits::default();
        for state in [ToolState::Failed, ToolState::Stopped, ToolState::Declined] {
            edits.observe(None, &call("Edit", json!({"file_path": "blocked"})));
            edits.observe(None, &finish(state));
        }
        for tool in ["Read", "exec_command"] {
            edits.observe(None, &call(tool, json!({"path":"f","cmd":"cat f"})));
            edits.observe(None, &finish(ToolState::Completed));
        }
        assert!(edits.completed.is_empty());

        let long = "x".repeat(SUBJECT_LIMIT + 10);
        let patch = format!(
            "*** Begin Patch\n*** Update File: {long}\n*** Move to: new, name\n@@\n-a\n+b\n\
             *** Add File: more\n+hello\n*** Delete File: old\n*** End Patch"
        );
        edits.observe(None, &call("apply_patch", json!(patch)));
        edits.observe(Some(1), &call("Write", json!({"file_path": "child"})));
        edits.observe(Some(2), &finish(ToolState::Completed));
        assert!(edits.completed.is_empty());
        edits.observe(Some(1), &finish(ToolState::Completed));
        assert_eq!(edits.completed, ["child".to_owned()].into());
        edits.observe(None, &finish(ToolState::Completed));
        assert_eq!(
            edits.completed,
            [
                long,
                "new, name".into(),
                "more".into(),
                "old".into(),
                "child".into()
            ]
            .into()
        );
    }

    #[test]
    fn model_calls_report_the_context_size() {
        let mut streamed = HashSet::new();
        let timed = |usage: Value, replayed: bool| {
            let payload = json!({
                "call_index": 2, "model": "claude-opus-5-5", "attempt": 1,
                "connection_generation": 0, "status": "end_turn", "duration_ns": 2_500_000_000_u64,
                "time_to_first_event_ns": 1, "tool_calls": 0, "usage": usage,
                "timing": {"replayed": replayed, "first_output_ns": 700_000_000_u64},
            });
            event(1, "model.call.completed", payload)
        };
        let call = |usage: Value| timed(usage, false);
        // Cached input counts: the whole context was sent, cache hit or not.
        let usage = json!({
            "input_tokens": 41_000,
            "input_tokens_details": {"cached_tokens": 40_000, "cache_write_tokens": 500},
            "output_tokens": 1_200,
            "total_tokens": 42_200,
        });
        assert!(matches!(
            decode_event(&call(usage.clone()), &mut streamed),
            Some(TurnEvent::Call {
                call: CallUse {
                    input: 41_000,
                    cached: 40_000,
                    written: 500,
                    output: 1_200,
                },
                time: Some(CallTime {
                    took_ms: 2_500,
                    first_ms: Some(700),
                }),
                ..
            })
        ));
        // It took no time to read back from the session, which says nothing of the model.
        assert!(matches!(
            decode_event(&timed(usage, true), &mut streamed),
            Some(TurnEvent::Call { time: None, .. })
        ));
        assert!(decode_event(&call(Value::Null), &mut streamed).is_none());
    }

    fn message() -> ChatMessage {
        ChatMessage {
            streaming: true,
            ..ChatMessage::new("msg-2".into(), MessageRole::Assistant, String::new())
        }
    }

    fn tool(tool: &str, call_id: &str, kind: ToolKind, title: &str, subject: &str) -> ToolPart {
        ToolPart {
            call_id: call_id.into(),
            tool: tool.into(),
            kind,
            title: title.into(),
            subject: subject.into(),
            state: ToolState::Running,
            duration_ms: None,
            output: None,
            approval: None,
            artifact_id: None,
        }
    }

    #[test]
    fn forwarded_events_build_parts_that_clients_mirror() {
        let events = [
            event(
                1,
                "reasoning.summary.delta",
                json!({"model_call_index": 0, "text": "Look"}),
            ),
            event(
                2,
                "reasoning.summary.delta",
                json!({"model_call_index": 0, "text": "ing"}),
            ),
            event(
                3,
                "assistant.delta",
                json!({"model_call_index": 0, "item_id": "a", "text": "Hi "}),
            ),
            event(
                4,
                "assistant.message",
                json!({"model_call_index": 0, "item_id": "a", "text": "Hi "}),
            ),
            event(
                5,
                "tool.input.delta",
                json!({"call_id": "c1", "tool": "Read", "delta": "{"}),
            ),
            event(
                6,
                "tool.call",
                json!({"call_id": "c1", "tool": "Read", "arguments": {"file_path": "a.rs"}, "model_call_index": 0}),
            ),
            event(
                7,
                "tool.call",
                json!({"call_id": "c2", "tool": "Bash", "arguments": {"command": "ls"}, "model_call_index": 0}),
            ),
            event(
                8,
                "tool.call",
                json!({"call_id": "c3", "tool": "Bash", "arguments": {"command": "sleep 9"}, "model_call_index": 0}),
            ),
            event(
                9,
                "tool.result",
                json!({"call_id": "c1", "tool": "Read", "status": "completed", "duration_ns": 2_000_000, "started_after_ns": null, "result": {"text": "file body"}, "structured_result": null, "metadata": null, "turn_id": "t"}),
            ),
            event(
                10,
                "tool.result",
                json!({"call_id": "c2", "tool": "Bash", "status": "failed", "duration_ns": 5_000_000, "result": {"text": "no such dir"}, "metadata": null, "parent_call_id": "p", "turn_id": "t"}),
            ),
            event(
                11,
                "assistant.message",
                json!({"model_call_index": 1, "item_id": "b", "text": "Done"}),
            ),
            event(
                12,
                "run.error",
                json!({"error": "heads up", "source": "antigravity", "observational": true}),
            ),
            event(13, "run.error", json!({"message": "model overloaded"})),
            event(14, "run.error", json!({"message": "model overloaded"})),
        ];
        let mut msg = message();
        let mut mirror = message();
        let mut streamed = HashSet::new();
        for event in &events {
            let Some(update) = decode_event(event, &mut streamed) else {
                continue;
            };
            match apply_event(&mut msg, "t", update) {
                Some(ServerEvent::Delta { text, .. }) => mirror.push_text(&text),
                Some(ServerEvent::ReasoningDelta { text, .. }) => mirror.push_reasoning(&text),
                Some(ServerEvent::PartUpdated { index, part, .. }) => {
                    assert!(mirror.set_part(index, part));
                }
                Some(other) => panic!("unexpected {other:?}"),
                None => {}
            }
        }
        assert_eq!(msg, mirror);

        finish_message(&mut msg, Err("Nanocode turn failed".into()), Some(42));
        let read = ToolPart {
            state: ToolState::Completed,
            duration_ms: Some(2),
            ..tool("Read", "c1", ToolKind::Read, "Read", "a.rs")
        };
        let failed = ToolPart {
            state: ToolState::Failed,
            duration_ms: Some(5),
            output: Some("no such dir".into()),
            ..tool("Bash", "c2", ToolKind::Shell, "Shell", "ls")
        };
        let stopped = ToolPart {
            state: ToolState::Stopped,
            ..tool("Bash", "c3", ToolKind::Shell, "Shell", "sleep 9")
        };
        assert_eq!(
            msg.parts,
            [
                MessagePart::Reasoning {
                    text: "Looking".into()
                },
                MessagePart::Text { text: "Hi ".into() },
                MessagePart::Tool(read),
                MessagePart::Tool(failed),
                MessagePart::Tool(stopped),
                MessagePart::Text {
                    text: "Done".into()
                },
                MessagePart::Error {
                    message: "model overloaded".into()
                },
            ]
        );
        assert_eq!(msg.content, "Hi Done");
        assert_eq!((msg.streaming, msg.duration_ms), (false, Some(42)));
    }

    #[test]
    fn finishing_adds_the_outcome_once() {
        let mut ok = message();
        finish_message(&mut ok, Ok("final".into()), None);
        assert_eq!(
            ok.parts,
            [MessagePart::Text {
                text: "final".into()
            }]
        );

        let mut failed = message();
        finish_message(&mut failed, Err("boom".into()), Some(1));
        assert_eq!(
            failed.parts,
            [MessagePart::Error {
                message: "boom".into()
            }]
        );
        assert_eq!(failed.content, "");
    }
    #[test]
    fn stored_calls_and_outputs_are_unwrapped() {
        let subject = |tool: &str, stored: &str| {
            let (_, _, subject) = classify_tool(tool, &stored_arguments(stored.to_owned()));
            subject
        };
        let claude = r#"{"type":"tool_use","id":"t","name":"Read","input":{"file_path":"a.rs"},"caller":{"type":"direct"}}"#;
        assert_eq!(subject("Read", claude), "a.rs");
        assert_eq!(subject("Read", r#"{"file_path":"a.rs"}"#), "a.rs");
        let codex = r#"{"type":"function_call","call_id":"c","name":"exec_command","arguments":"{\"cmd\":\"ls\"}"}"#;
        assert_eq!(subject("exec_command", codex), "ls");
        let patch =
            r#"{"type":"custom_tool_call","name":"apply_patch","input":"*** Update File: b.rs\n"}"#;
        assert_eq!(subject("apply_patch", patch), "b.rs");
        assert_eq!(subject("apply_patch", "*** Update File: b.rs\n"), "b.rs");

        let output = |stored: &str| stored_output(stored.to_owned());
        let wrapped = r#"{"output":"hi\n","success":true,"metadata":null,"process_trace":null}"#;
        assert_eq!(output(wrapped), "hi\n");
        let rich = r#"{"output":[{"type":"input_text","text":"hi"}],"success":true}"#;
        assert_eq!(output(rich), "hi");
        assert_eq!(output("plain"), "plain");
        assert_eq!(output(r#"{"a":1,"b":2}"#), r#"{"a":1,"b":2}"#);
    }

    #[test]
    fn a_replay_tells_other_threads_messages_from_prompts() {
        let from = armada_proto::ThreadRef {
            id: "t-1".into(),
            title: "Asker".into(),
            workspace: Some("/tmp/armada".into()),
        };
        let items = vec![
            TranscriptItem::User("Hello".into()),
            TranscriptItem::User(threads::delivered(&from, "Done?")),
            TranscriptItem::Tool {
                call_id: "c".into(),
                name: threads::MESSAGE.into(),
                arguments: r#"{"thread_id":"t-1","message":"Yes,\nall done"}"#.into(),
                parent_call_id: None,
            },
            TranscriptItem::ToolResult {
                call_id: "c".into(),
                output: "Delivered".into(),
                outcome: ToolOutcome::Completed,
            },
        ];
        let steers = BTreeMap::from([(1, "Done?".to_owned())]);
        let messages = replay_steered(items, HarnessKind::Claude, "m", "s", &steers, &[]);
        assert_eq!(messages[0].from, None);
        let received = &messages[1];
        assert_eq!(received.from.as_ref(), Some(&from));
        assert_eq!(
            (received.content.as_str(), received.steered),
            ("Done?", true)
        );
        let MessagePart::Tool(sent) = &messages[2].parts[0] else {
            panic!("a tool call");
        };
        assert_eq!(
            (sent.kind, sent.subject.as_str()),
            (ToolKind::Thread, "t-1")
        );
        assert_eq!(sent.output.as_deref(), Some("Yes,\nall done"));
    }

    #[test]
    fn messages_from_before_and_after_a_compaction_have_ids_of_their_own() {
        let session = armada_proto::new_id();
        let turns = |texts: &[&str]| -> Vec<_> {
            let turn = |text: &&str| {
                let answer = TranscriptItem::Assistant(format!("{text}, done"));
                [TranscriptItem::User((*text).to_owned()), answer]
            };
            texts.iter().flat_map(turn).collect()
        };
        let replay = |texts: &[&str], before: &[ChatMessage]| {
            let none = BTreeMap::new();
            replay_steered(
                turns(texts),
                HarnessKind::Claude,
                "m",
                &session,
                &none,
                before,
            )
        };
        let ids = |messages: &[ChatMessage]| -> Vec<String> {
            messages.iter().map(|m| m.id.clone()).collect()
        };
        let distinct = |ids: &[String]| ids.iter().collect::<HashSet<_>>().len() == ids.len();

        // Replayed after a restart, kept by a compaction, then restarted again.
        let kept = replay(&["one", "two"], &[]);
        let mut shown = kept.clone();
        shown.extend(replay(&["three", "four", "five"], &kept));
        assert!(distinct(&ids(&shown)));
        assert!(ids(&shown).is_sorted());
        let mut again = kept.clone();
        again.extend(replay(&["three", "four", "five"], &kept));
        assert_eq!(ids(&again), ids(&shown), "the same after another restart");

        // What armadad kept while it numbered them from 1 again.
        let mut mixed = kept.clone();
        mixed.extend(replay(&["three", "four", "five"], &[]));
        assert!(!distinct(&ids(&mixed)));
        distinct_ids(&mut mixed, &session);
        assert!(distinct(&ids(&mixed)));
        assert_eq!(ids(&mixed[..4]), ids(&kept), "the first ones keep theirs");
    }

    #[test]
    fn a_replay_marks_the_threads_steers_by_their_place() {
        let user = |text: &str| TranscriptItem::User(text.into());
        let answer = |text: &str| TranscriptItem::Assistant(text.into());
        let notification = "<task-notification><summary>Built</summary></task-notification>";
        let items = vec![
            user("Run it"),
            answer("Running it."),
            user("Also say hi"),
            user(notification),
            user("And bye"),
            answer("hi, bye"),
            // The same text as a steer, sent as a prompt of its own.
            user("Also say hi"),
            answer("hi"),
        ];
        // Earlier sessions showed three user messages; notices don't count as any.
        let steers = BTreeMap::from([(4, "Also say hi".to_owned()), (5, "And bye".to_owned())]);
        let before = [
            MessageRole::User,
            MessageRole::User,
            MessageRole::System,
            MessageRole::User,
        ]
        .map(|role| ChatMessage::new(armada_proto::new_id(), role, "earlier".into()));
        let prompts: Vec<_> =
            replay_steered(items, HarnessKind::Claude, "m", "s", &steers, &before)
                .into_iter()
                .filter(|m| m.role == MessageRole::User)
                .map(|m| (m.content, m.steered))
                .collect();
        let prompt = |text: &str, steered| (text.to_owned(), steered);
        assert_eq!(
            prompts,
            [
                prompt("Run it", false),
                prompt("Also say hi", true),
                prompt("And bye", true),
                prompt("Also say hi", false),
            ]
        );
    }

    #[test]
    fn thoughts_in_a_row_stay_apart() {
        let delta = |n, id: &str, text: &str| {
            let payload = json!({"model_call_index": 1, "item_id": id, "text": text});
            event(n, "reasoning.summary.delta", payload)
        };
        let events = [
            delta(1, "m:thinking:0", "One"),
            delta(2, "m:thinking:0", " thought."),
            delta(3, "m:thinking:1", "Another."),
        ];
        let (mut msg, mut mirror) = (message(), message());
        let mut streamed = HashSet::new();
        for event in &events {
            let update = decode_event(event, &mut streamed).unwrap();
            match apply_event(&mut msg, "t", update) {
                Some(ServerEvent::ReasoningDelta { text, .. }) => mirror.push_reasoning(&text),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(msg, mirror);
        let expected = [MessagePart::Reasoning {
            text: "One thought.\n\nAnother.".into(),
        }];
        assert_eq!(msg.parts, expected);

        let stored = vec![
            TranscriptItem::Reasoning("One thought.".into()),
            TranscriptItem::Reasoning("Another.".into()),
        ];
        let replayed = replay_transcript(stored, HarnessKind::Claude, "claude-opus-5-5", "s");
        assert_eq!(replayed[0].parts, expected);
    }

    #[test]
    fn a_stored_transcript_replays_like_live_turns() {
        let tool = |call_id: &str, name: &str, arguments: &str| TranscriptItem::Tool {
            call_id: call_id.into(),
            name: name.into(),
            arguments: arguments.into(),
            parent_call_id: None,
        };
        let result = |call_id: &str, output: &str, outcome| TranscriptItem::ToolResult {
            call_id: call_id.into(),
            output: output.into(),
            outcome,
        };
        let items = vec![
            TranscriptItem::User("Run the tests".into()),
            TranscriptItem::Reasoning("Use cargo.".into()),
            tool("c1", "Bash", r#"{"command":"cargo test"}"#),
            result("c1", "test result: ok", ToolOutcome::Completed),
            tool("c2", "Read", r#"{"file_path":"src/lib.rs"}"#),
            result("c2", "fn main() {}", ToolOutcome::Completed),
            tool("c3", "apply_patch", "*** Begin Patch"),
            result("c3", "patch rejected", ToolOutcome::Failed),
            TranscriptItem::Assistant("All green.".into()),
            TranscriptItem::User(
                "<task-notification><summary>Build finished</summary></task-notification>".into(),
            ),
            TranscriptItem::User("Again".into()),
            tool("c4", "Bash", r#"{"command":"sleep 99"}"#),
            TranscriptItem::User("<turn_aborted>interrupted</turn_aborted>".into()),
        ];
        let messages =
            replay_transcript(items.clone(), HarnessKind::Claude, "claude-opus-5-5", "s1");
        let shape: Vec<_> = messages
            .iter()
            .map(|m| (m.role, m.content.as_str()))
            .collect();
        assert_eq!(
            shape,
            [
                (MessageRole::User, "Run the tests"),
                (MessageRole::Assistant, "All green."),
                (MessageRole::System, "Build finished"),
                (MessageRole::User, "Again"),
                (MessageRole::Assistant, ""),
            ]
        );
        assert!(messages.iter().all(|m| !m.streaming));
        assert_eq!(messages[1].harness, Some(HarnessKind::Claude));
        assert_eq!(messages[1].model.as_deref(), Some("claude-opus-5-5"));
        // Ids are UUIDs that a replay of the same session repeats, and another doesn't.
        assert!(messages.iter().all(|m| armada_proto::is_id(&m.id)));
        let again = replay_transcript(items.clone(), HarnessKind::Claude, "claude-opus-5-5", "s1");
        assert_eq!(messages[3].id, again[3].id);
        let other = replay_transcript(items, HarnessKind::Claude, "claude-opus-5-5", "s2");
        assert_ne!(messages[3].id, other[3].id);
        // A UUIDv7 session's replayed ids carry its time and sort in message order.
        let session = armada_proto::new_id();
        let ids: Vec<_> = (0..20).map(|n| replay_id(&session, n)).collect();
        assert!(ids.is_sorted());
        assert_eq!(ids[0][..13], session[..13], "same millisecond");
        let tools: Vec<_> = messages[1]
            .parts
            .iter()
            .filter_map(|part| match part {
                MessagePart::Tool(t) => {
                    Some((t.kind, t.subject.as_str(), t.state, t.output.as_deref()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            tools,
            [
                (
                    ToolKind::Shell,
                    "cargo test",
                    ToolState::Completed,
                    Some("test result: ok")
                ),
                // Like a live turn, a read keeps no output, but a failure does.
                (ToolKind::Read, "src/lib.rs", ToolState::Completed, None),
                (
                    ToolKind::Edit,
                    tools[2].1,
                    ToolState::Failed,
                    Some("patch rejected")
                ),
            ]
        );
        assert!(
            matches!(&messages[1].parts[0], MessagePart::Reasoning { text } if text == "Use cargo.")
        );
        assert!(
            matches!(messages[1].parts.last(), Some(MessagePart::Text { text }) if text == "All green.")
        );
        // The interrupted turn's unfinished call stops, and the interruption shows.
        assert!(
            matches!(&messages[4].parts[0], MessagePart::Tool(t) if t.state == ToolState::Stopped)
        );
        assert!(
            matches!(&messages[4].parts[1], MessagePart::Error { message } if message == "Turn interrupted")
        );
    }

    #[test]
    fn artifact_tool_calls_classify_and_backfill_artifact_id() {
        let mut msg = ChatMessage::new(armada_proto::new_id(), MessageRole::Assistant, String::new());
        let id = armada_proto::new_id();

        // create_artifact learns its artifact_id from the completed ToolResult.
        let create = tool_part(
            "c1".into(),
            artifact_tools::CREATE.into(),
            &json!({"title": "Rollout plan", "content": "# Plan"}),
        );
        assert_eq!(create.kind, ToolKind::Artifact);
        assert_eq!(create.title, "Created artifact");
        assert_eq!(create.subject, "Rollout plan");
        assert_eq!(create.artifact_id, None);
        apply_event(&mut msg, "t1", TurnEvent::ToolCall(create, vec![]));
        apply_event(
            &mut msg,
            "t1",
            TurnEvent::ToolResult {
                call_id: "c1".into(),
                state: ToolState::Completed,
                duration_ms: Some(12),
                output: Some(format!("Created artifact {id} \"Rollout plan\" (rev 1, global, 0/0 tasks).")),
            },
        );
        let MessagePart::Tool(t0) = &msg.parts[0] else {
            panic!("expected tool part");
        };
        assert_eq!(t0.artifact_id.as_deref(), Some(id.as_str()));
        assert_eq!(t0.output, None);

        // update_artifact populates artifact_id immediately from call arguments.
        let update = tool_part(
            "c2".into(),
            artifact_tools::UPDATE.into(),
            &json!({"artifact_id": id, "base_revision": 1, "content": "# Updated"}),
        );
        assert_eq!(update.kind, ToolKind::Artifact);
        assert_eq!(update.artifact_id.as_deref(), Some(id.as_str()));
        assert_eq!(update.subject, id);
    }
}
