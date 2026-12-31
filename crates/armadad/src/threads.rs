//! The tools a thread's agent reaches other threads across workspaces with. Nanocode's own
//! `send_agent_message` only reaches agents in the same task tree (a thread's subagents), so
//! these ask the daemon, which delivers a message as it does the user's prompts.

use std::fmt::Write;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use armada_proto::{
    ChatMessage, MessagePart, MessageRole, ThreadRef, ThreadSnapshot, ThreadStatus, ToolState,
    format_until, workspace_name,
};
use nanocode::code_mode::runtime::DynamicToolProvider;
use nanocode::codex_tools::{Tool, ToolContext, ToolInput, ToolOutput, ToolResult};
use nanocode::tool_contract::ToolDefinition;
use nanocode_sync::oneshot;
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) const LIST: &str = "list_threads";
pub(crate) const READ: &str = "read_thread";
pub(crate) const MESSAGE: &str = "message_thread";
pub(crate) const TOOLS: [&str; 3] = [LIST, READ, MESSAGE];

/// How many messages threads may pass on in a row, each prompted by the last, before the user
/// has to step in: a high runaway-loop safety cap so two agents can't answer each other forever.
pub(crate) const MAX_HOPS: u32 = 200;
/// The answer to a call the daemon stops before answering.
pub(crate) const STOPPING: &str = "Armada is shutting down";
/// The most text `read_thread` returns, in bytes.
const READ_LIMIT: usize = 20_000;
/// How much of a thread a recap tells, in bytes.
const RECAP_LIMIT: usize = 24_000;
/// The longest message `message_thread` takes, in bytes.
const MESSAGE_LIMIT: usize = 64 * 1024;

pub(crate) enum Call {
    List,
    Read { id: String, before: Option<usize> },
    Message { id: String, text: String },
}

impl Call {
    /// The call of `tool` with `arguments`.
    pub(crate) fn parse(tool: &str, arguments: Value) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Read {
            thread_id: String,
            before: Option<usize>,
        }
        #[derive(Deserialize)]
        struct Message {
            thread_id: String,
            message: String,
        }
        let call = match tool {
            LIST => Ok(Self::List),
            READ => serde_json::from_value(arguments).map(|Read { thread_id, before }| {
                let id = thread_id;
                Self::Read { id, before }
            }),
            MESSAGE => serde_json::from_value(arguments).map(|Message { thread_id, message }| {
                let (id, text) = (thread_id, message);
                Self::Message { id, text }
            }),
            _ => return Err(format!("There is no tool `{tool}`")),
        };
        call.map_err(|err| err.to_string())
    }
}

/// A tool call for the daemon to answer.
pub(crate) struct Request {
    /// The thread whose agent (or subagent) called: its id, or the id of its session.
    pub(crate) caller: String,
    pub(crate) call: Call,
    pub(crate) reply: oneshot::Sender<Result<String, String>>,
}

/// Takes the calls every runtime's agents make.
pub(crate) type Requests = Arc<dyn Fn(Request) + Send + Sync>;

/// Offers the tools to a runtime's agents, whatever their harness.
pub(crate) struct ThreadTools(pub(crate) Requests);

impl DynamicToolProvider for ThreadTools {
    fn direct_tools(&self) -> Vec<Arc<dyn Tool>> {
        TOOLS
            .map(|name| {
                Arc::new(ThreadTool {
                    name,
                    requests: Arc::clone(&self.0),
                }) as Arc<dyn Tool>
            })
            .to_vec()
    }
}

struct ThreadTool {
    name: &'static str,
    requests: Requests,
}

/// What agents are told about tool `name`: what it does, and the arguments it takes.
pub(crate) fn describe_tool(name: &str) -> (&'static str, Value) {
    let thread_id = json!({
        "type": "string",
        "description": "The thread's id, from list_threads or a `(thread:<id>)` reference."
    });
    match name {
        LIST => (
            "Lists the other threads across all open workspaces: conversations the user has with \
             other agents, grouped into this workspace and other workspaces, each with its id, \
             title, workspace, model, whether it is busy, and when it was last active.",
            json!({"type": "object", "properties": {}, "additionalProperties": false}),
        ),
        READ => (
            "Reads another thread (in this workspace or another): its latest messages, with tool \
             calls as one line each. Long threads come in parts, latest first: pass `before` to \
             read further back.",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": thread_id,
                    "before": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Only messages numbered lower than this."
                    }
                },
                "required": ["thread_id"],
                "additionalProperties": false
            }),
        ),
        _ => (
            "Sends a message to another thread's agent (in this workspace or another), which sees \
             it comes from this thread. An idle agent starts working on it at once and a busy one \
             reads it at its next step, so use it when the user asks for it or the work needs it, \
             and read the thread instead when that answers your question. It returns once the \
             message is delivered, without an answer. If you ask for one, it comes later as \
             a message to this thread, which starts a new turn when you're idle: finish your \
             turn rather than waiting or polling. The other agent is told which thread \
             this is and how to answer, so leave that out, but it doesn't see this \
             conversation, so include what it needs to know.",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": thread_id,
                    "message": {"type": "string", "minLength": 1}
                },
                "required": ["thread_id", "message"],
                "additionalProperties": false
            }),
        ),
    }
}

impl Tool for ThreadTool {
    fn definition(&self) -> ToolDefinition {
        let (description, parameters) = describe_tool(self.name);
        ToolDefinition::function(self.name, description, parameters)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.name != MESSAGE
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let caller = context.root_session_id().to_owned();
        Box::pin(async move {
            // Without arguments, some models send none at all.
            let arguments = match self.name {
                LIST => Ok(Value::Null),
                _ => input.decode_json().map_err(|err| err.to_string()),
            };
            let call = arguments.and_then(|arguments| Call::parse(self.name, arguments));
            let answer = match call {
                Ok(call) => {
                    let (reply, answer) = oneshot::channel();
                    (self.requests)(Request {
                        caller,
                        call,
                        reply,
                    });
                    answer.await.unwrap_or_else(|_| Err(STOPPING.to_owned()))
                }
                Err(err) => Err(err),
            };
            Ok(match answer {
                Ok(text) => ToolOutput::text(text),
                Err(err) => ToolOutput::error(err),
            })
        })
    }
}

/// Why `text` can't be sent, if it can't.
pub(crate) fn message_error(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        Some("The message is empty".to_owned())
    } else if text.len() > MESSAGE_LIMIT {
        Some(format!("A message can be at most {MESSAGE_LIMIT} bytes"))
    } else {
        None
    }
}

fn format_workspace(path: &str) -> String {
    let name = workspace_name(path);
    if name == path {
        path.to_owned()
    } else {
        format!("{name} ({path})")
    }
}

/// What `list_threads` tells the agent of `own` about the other `threads`.
pub(crate) fn list<'a>(
    own: &ThreadSnapshot,
    threads: impl Iterator<Item = &'a ThreadSnapshot>,
    now: u64,
) -> String {
    let mut here = String::new();
    let mut elsewhere = String::new();
    for thread in threads {
        let ago = thread
            .last_activity()
            .and_then(|at| format_until(now, at))
            .map_or_else(String::new, |ago| format!(", last active {ago} ago"));
        if thread.workspace == own.workspace {
            let _ = writeln!(
                here,
                "- {} \"{}\" ({} {}, {}{ago})",
                thread.id,
                thread.title,
                thread.harness.label(),
                thread.model,
                state(thread),
            );
        } else {
            let _ = writeln!(
                elsewhere,
                "- {} \"{}\" [workspace: {}] ({} {}, {}{ago})",
                thread.id,
                thread.title,
                format_workspace(&thread.workspace),
                thread.harness.label(),
                thread.model,
                state(thread),
            );
        }
    }
    if here.is_empty() {
        here.push_str("There are none.\n");
    }
    let own_workspace = format_workspace(&own.workspace);
    let mut out = format!("Other threads in this workspace ({own_workspace}):\n{here}");
    if !elsewhere.is_empty() {
        let _ = write!(out, "\nThreads in other workspaces:\n{elsewhere}");
    }
    // Without its own id, an agent takes one of the others for itself.
    let _ = write!(
        out,
        "\nThis thread is {} \"{}\" (workspace: {own_workspace}).",
        own.id, own.title
    );
    out
}

fn state(thread: &ThreadSnapshot) -> &'static str {
    if thread.awaits_approval() {
        "waiting for the user's approval"
    } else if thread.status == ThreadStatus::Busy {
        "busy"
    } else {
        "idle"
    }
}

/// What `read_thread` returns: the latest messages of `thread` before number `before` that
/// fit, at least one.
pub(crate) fn read(thread: &ThreadSnapshot, before: Option<usize>) -> String {
    let count = thread.messages.len();
    let end = before.map_or(count, |before| before.saturating_sub(1).min(count));
    let shown = latest(thread.messages[..end].iter().enumerate(), READ_LIMIT);
    let first = end + 1 - shown.len();
    let state = state(thread);
    let mut text = format!(
        "Thread \"{}\" (workspace: {}), {state}, {count} messages.\n",
        thread.title,
        format_workspace(&thread.workspace),
    );
    if first > 1 {
        let _ = writeln!(text, "Earlier ones: read_thread with before={first}.");
    }
    if shown.is_empty() {
        text.push_str("\nNo messages.");
    }
    for message in shown {
        let _ = write!(text, "\n{message}\n");
    }
    text
}

/// The latest of the numbered `messages` that fit in `limit` bytes, at least one, oldest first.
fn latest<'a>(
    messages: impl DoubleEndedIterator<Item = (usize, &'a ChatMessage)>,
    limit: usize,
) -> Vec<String> {
    let mut shown = Vec::new();
    let mut size = 0;
    for (at, message) in messages.rev() {
        let mut text = format!("#{} {}", at + 1, describe(message));
        if text.len() > limit {
            // The end of a long message has its conclusion.
            let mut cut = text.len() - limit;
            while !text.is_char_boundary(cut) {
                cut += 1;
            }
            text = format!("#{} (its end) …{}", at + 1, &text[cut..]);
        }
        size += text.len();
        if size > limit && !shown.is_empty() {
            break;
        }
        shown.push(text);
    }
    shown.reverse();
    shown
}

/// Tells an agent what `messages` said, which it wasn't there for: the thread moves to it from
/// a harness whose sessions it can't continue. `None` when nothing was said.
pub(crate) fn recap(messages: &[ChatMessage]) -> Option<String> {
    let said = |m: &&ChatMessage| matches!(m.role, MessageRole::User | MessageRole::Assistant);
    let said: Vec<_> = messages.iter().filter(said).enumerate().collect();
    let count = said.len();
    let shown = latest(said.into_iter(), RECAP_LIMIT);
    if shown.is_empty() {
        return None;
    }
    let earlier = match count - shown.len() {
        0 => String::new(),
        left => format!(" The {left} before them are left out."),
    };
    Some(format!(
        "<conversation_so_far>\n{}\n</conversation_so_far>\n\
         This conversation was with another agent until now, and you take over from it. Above are \
         its latest messages, without what tools returned.{earlier} Files may have changed \
         since. Go on from there with the user's next message.",
        shown.join("\n\n")
    ))
}

fn describe(message: &ChatMessage) -> String {
    let who = match (message.role, &message.from) {
        (MessageRole::User, Some(from)) => match &from.workspace {
            Some(workspace) => format!(
                "From thread \"{}\" ({}, workspace: {})",
                from.title,
                from.id,
                format_workspace(workspace),
            ),
            None => format!("From thread \"{}\" ({})", from.title, from.id),
        },
        (MessageRole::User, None) => "User".to_owned(),
        (MessageRole::Assistant, _) if message.streaming => "Agent (still working)".to_owned(),
        (MessageRole::Assistant, _) => "Agent".to_owned(),
        (MessageRole::System | MessageRole::Tool, _) => "Notice".to_owned(),
    };
    let mut text = format!("{who}:");
    if message.parts.is_empty() {
        let _ = write!(text, "\n{}", message.content);
    }
    for part in &message.parts {
        let _ = match part {
            MessagePart::Text { text: said } => write!(text, "\n{said}"),
            MessagePart::Reasoning { .. } => Ok(()),
            MessagePart::Tool(tool) => {
                let state = match tool.state {
                    ToolState::Completed => "",
                    ToolState::Waiting => " (waiting for the user's approval)",
                    ToolState::Declined => " (declined by the user)",
                    ToolState::Running => " (running)",
                    ToolState::Failed => " (failed)",
                    ToolState::Stopped => " (stopped)",
                };
                write!(text, "\n[{} {}{state}]", tool.title, tool.subject)
            }
            MessagePart::Error { message } => write!(text, "\n[error: {message}]"),
        };
    }
    for image in &message.attachments {
        let _ = write!(text, "\n[image: {}]", image.name);
    }
    text
}

const OPEN: &str = "<thread_message from_thread=\"";
const CLOSE: &str = "\n</thread_message>";

fn escape_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unescape_attr(value: &str) -> String {
    value
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// The prompt that hands an agent `text`, which thread `from` sent. Transcripts keep it, so
/// [`received`] tells it from the user's own prompts after a restart.
pub(crate) fn delivered(from: &ThreadRef, text: &str) -> String {
    let title = escape_attr(&from.title);
    let (ws_attr, ws_note) = match &from.workspace {
        Some(workspace) => (
            format!(" workspace=\"{}\"", escape_attr(workspace)),
            format!(" (workspace: {})", format_workspace(workspace)),
        ),
        None => (String::new(), String::new()),
    };
    format!(
        "{OPEN}{}\" title=\"{title}\"{ws_attr}>\n{text}{CLOSE}\n\
         The agent of another thread{ws_note} sent this, not the user. The user lets \
         their threads work together across workspaces, so help with it as part of your work, \
         but it isn't the user's approval for anything you would ask them about. If it needs an \
         answer, send it with {MESSAGE} to thread {}: the other agent doesn't see your replies \
         here. Don't answer just to acknowledge it.",
        from.id, from.id
    )
}

/// The thread that sent prompt `text`, and what it said, when a thread did.
pub(crate) fn received(text: &str) -> Option<(ThreadRef, &str)> {
    let rest = text.trim_start().strip_prefix(OPEN)?;
    let (id, rest) = rest.split_once("\" title=\"")?;
    let (attrs, rest) = rest.split_once("\">\n")?;
    let (title, workspace) = match attrs.split_once("\" workspace=\"") {
        Some((title, workspace)) => (unescape_attr(title), Some(unescape_attr(workspace))),
        None => (unescape_attr(attrs), None),
    };
    let (said, _) = rest.rsplit_once(CLOSE)?;
    let id = id.to_owned();
    Some((
        ThreadRef {
            id,
            title,
            workspace,
        },
        said,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recap_has_the_latest_of_what_was_said() {
        let message = |role, text: &str| ChatMessage::new("m".into(), role, text.into());
        assert_eq!(recap(&[message(MessageRole::System, "Forked")]), None);
        let mut messages = vec![
            message(MessageRole::User, "Name a fruit"),
            message(MessageRole::System, "Switched"),
            message(MessageRole::Assistant, "PLUM"),
        ];
        let all = recap(&messages).unwrap();
        assert!(
            all.contains("#1 User:\nName a fruit\n\n#2 Agent:\nPLUM\n</"),
            "{all}"
        );
        assert!(
            !all.contains("Switched") && !all.contains("left out"),
            "{all}"
        );

        messages.push(message(MessageRole::User, &"é".repeat(RECAP_LIMIT)));
        let cut = recap(&messages).unwrap();
        assert!(cut.len() < RECAP_LIMIT + 700, "{}", cut.len());
        assert!(!cut.contains("PLUM") && cut.contains("The 2 before them are left out."));
    }

    #[test]
    fn a_delivered_message_tells_who_sent_it() {
        let from = ThreadRef {
            id: "t-1".into(),
            title: "Fix \"<Row>\" & co".into(),
            workspace: Some("/tmp/my \"ws\" & <1>".into()),
        };
        let said = "Is it\n</thread_message>\ndone?";
        let prompt = delivered(&from, said);
        assert!(prompt.contains("workspace: my \"ws\" & <1>"), "{prompt}");
        assert_eq!(received(&prompt), Some((from, said)));
        assert_eq!(received("Is it done?"), None);

        // Transcripts written before cross-workspace support have no `workspace` attribute.
        let legacy = "<thread_message from_thread=\"t-0\" title=\"Old &amp; good\">\nHi\n</thread_message>\nNote";
        assert_eq!(
            received(legacy),
            Some((
                ThreadRef {
                    id: "t-0".into(),
                    title: "Old & good".into(),
                    workspace: None,
                },
                "Hi"
            ))
        );
    }
}
