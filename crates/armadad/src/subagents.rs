//! What the subagents of a thread's agent are doing, for clients to show.
//!
//! Each Nanocode runtime reports on all its subagents over one channel. [`read`] keeps what
//! clients show of that, and [`apply`] keeps a thread's [`Subagent`]s up to date with it.

use std::collections::HashSet;

use armada_proto::{
    HarnessKind, MessagePart, Subagent, SubagentState, TokenUse, ToolState, unix_now,
};
use nanocode::agent::events::{AgentEvent, AgentEventKind};
use nanocode::subagents::{AgentId, AgentStatus, AgentUpdate, ScopedAgentUpdate};
use serde::Deserialize;
use serde_json::Value;

use crate::parts::{TurnEvent, decode_event};
use crate::sessions::harness_of;

/// How many of a subagent's latest steps are kept.
const MAX_STEPS: usize = 40;
/// How much of a subagent's messages and of its answer is kept, in chars.
const TEXT_LIMIT: usize = 1_000;
/// The tool a subagent hands its answer in with: not a step of its work.
const SUBMIT_TOOL: &str = "submit_result";

/// News of subagent `number` of the agent in session `root`.
#[derive(Debug)]
pub(crate) struct Report {
    pub(crate) root: String,
    number: u64,
    news: News,
}

impl Report {
    /// Track edits before the bounded list of visible steps drops older calls.
    pub(crate) fn observe_edits(&self, edits: &mut crate::parts::Edits) {
        if let News::Step(event) = &self.news {
            edits.observe(Some(self.number), event);
        }
    }
}

#[derive(Debug)]
enum News {
    /// It was started, or given another task.
    Task {
        parent: Option<u64>,
        role: String,
        task: String,
        harness: Option<HarnessKind>,
        model: Option<String>,
    },
    /// Its state, and its answer or error if it ended.
    State(SubagentState, Option<String>),
    /// It was shut down, whether or not it had finished.
    Closed,
    Step(TurnEvent),
    /// A model call of its used this much.
    Tokens(TokenUse),
}

/// Reads what clients show out of `update`; most updates (streamed text, say) hold nothing.
pub(crate) fn read(update: ScopedAgentUpdate) -> Option<Report> {
    let (id, news) = match update.update {
        AgentUpdate::Added(agent) => {
            let model = agent.model.as_ref();
            let news = News::Task {
                parent: agent.parent.map(number),
                role: agent.role,
                task: agent.task,
                harness: model.and_then(|model| harness_of(&model.family())),
                model: model.map(|model| model.model.to_string()),
            };
            (agent.id, news)
        }
        AgentUpdate::Status { id, status } | AgentUpdate::Completion { id, status, .. } => {
            (id, state(status)?)
        }
        AgentUpdate::Event { id, event, .. } => (id, step(&event)?),
        AgentUpdate::Message(_) => return None,
    };
    Some(Report {
        root: update.root_session_id,
        number: number(id),
        news,
    })
}

fn number(id: AgentId) -> u64 {
    id.to_string().parse().unwrap_or_default()
}

fn state(status: AgentStatus) -> Option<News> {
    Some(match status {
        AgentStatus::Pending => News::State(SubagentState::Waiting, None),
        AgentStatus::Running => News::State(SubagentState::Working, None),
        AgentStatus::Completed { output } => {
            let answer = match output {
                Value::String(text) => text,
                Value::Null => String::new(),
                other => other.to_string(),
            };
            News::State(SubagentState::Finished, Some(answer))
        }
        AgentStatus::Interrupted => News::State(SubagentState::Stopped, None),
        AgentStatus::Failed { error } => News::State(SubagentState::Failed, Some(error)),
        AgentStatus::Closed => News::Closed,
        AgentStatus::Closing => return None,
    })
}

fn step(event: &AgentEvent) -> Option<News> {
    match event.kind {
        AgentEventKind::ModelCallCompleted | AgentEventKind::ModelCompactionCompleted => {
            tokens(event).map(News::Tokens)
        }
        // Whole messages, not their streamed pieces: a step at a time is enough here.
        AgentEventKind::AssistantMessage
        | AgentEventKind::ToolCall
        | AgentEventKind::ToolResult
        | AgentEventKind::RunError => decode_event(event, &mut HashSet::new()).map(News::Step),
        _ => None,
    }
}

/// What a model call used. Its `input_tokens` count what it read from the cache too.
fn tokens(event: &AgentEvent) -> Option<TokenUse> {
    #[derive(Deserialize)]
    struct Call {
        usage: Option<Usage>,
    }
    #[derive(Deserialize)]
    struct Usage {
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        input_tokens_details: Option<InputDetails>,
        #[serde(default)]
        output_tokens: u64,
    }
    #[derive(Deserialize)]
    struct InputDetails {
        #[serde(default)]
        cached_tokens: u64,
    }
    let usage = event.decode_payload::<Call>().ok()?.usage?;
    let cached = usage.input_tokens_details.map_or(0, |d| d.cached_tokens);
    Some(TokenUse {
        input: usage.input_tokens.saturating_sub(cached),
        cached,
        output: usage.output_tokens,
    })
}

/// Updates `subagents` with `report`, and returns the one that changed, if one did.
pub(crate) fn apply(subagents: &mut Vec<Subagent>, report: Report) -> Option<&Subagent> {
    let Report { root, number, news } = report;
    // Numbers start over in each session, and a thread can move between sessions.
    let id = format!("{root}-{number}");
    let at = subagents.iter().position(|s| s.id == id);
    if let News::Task {
        parent,
        role,
        task,
        harness,
        model,
    } = news
    {
        let at = at.unwrap_or_else(|| {
            subagents.push(Subagent {
                id,
                number,
                ..Subagent::default()
            });
            subagents.len() - 1
        });
        let subagent = &mut subagents[at];
        if subagent.task != task {
            subagent.steps.clear();
            subagent.answer = None;
        }
        subagent.parent = parent;
        subagent.role = role;
        subagent.task = task;
        subagent.harness = harness;
        subagent.model = model;
        return Some(subagent);
    }
    let subagent = &mut subagents[at?];
    let changed = match news {
        News::Task { .. } => false, // above
        News::State(state, answer) => set_state(subagent, state, answer),
        News::Closed => {
            subagent.state.is_active() && set_state(subagent, SubagentState::Stopped, None)
        }
        News::Tokens(used) => {
            subagent.tokens.input += used.input;
            subagent.tokens.cached += used.cached;
            subagent.tokens.output += used.output;
            true
        }
        News::Step(event) => add_step(subagent, event),
    };
    changed.then_some(subagent)
}

fn set_state(subagent: &mut Subagent, state: SubagentState, answer: Option<String>) -> bool {
    if subagent.state == state {
        return false;
    }
    if state == SubagentState::Working {
        subagent.started_at = Some(unix_now());
        subagent.answer = None;
    } else if let Some(started) = subagent.started_at.take() {
        subagent.worked_secs += unix_now().saturating_sub(started);
    }
    if !state.is_active() {
        for step in &mut subagent.steps {
            if let MessagePart::Tool(tool) = step
                && tool.state == ToolState::Running
            {
                tool.state = ToolState::Stopped;
            }
        }
        subagent.answer = answer
            .filter(|text| !text.trim().is_empty())
            .map(|text| cut(&text));
    }
    subagent.state = state;
    true
}

fn add_step(subagent: &mut Subagent, event: TurnEvent) -> bool {
    let step = match event {
        TurnEvent::ToolCall(tool, _) if tool.tool == SUBMIT_TOOL => return false,
        TurnEvent::ToolCall(tool, _) => {
            subagent.tool_calls += 1;
            MessagePart::Tool(tool)
        }
        TurnEvent::ToolResult {
            call_id,
            state,
            duration_ms,
            ..
        } => {
            let called = subagent.steps.iter_mut().find_map(|step| match step {
                MessagePart::Tool(tool) if tool.call_id == call_id => Some(tool),
                _ => None,
            });
            let Some(tool) = called else {
                return false;
            };
            tool.state = state;
            tool.duration_ms = duration_ms;
            return true;
        }
        TurnEvent::Text(text) if !text.trim().is_empty() => MessagePart::Text { text: cut(&text) },
        TurnEvent::Error(message) => MessagePart::Error {
            message: cut(&message),
        },
        _ => return false,
    };
    subagent.steps.push(step);
    let extra = subagent.steps.len().saturating_sub(MAX_STEPS);
    subagent.steps.drain(..extra);
    true
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(TEXT_LIMIT) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use armada_proto::{ToolKind, ToolPart};

    fn report(news: News) -> Report {
        Report {
            root: "s".into(),
            number: 1,
            news,
        }
    }

    fn task(task: &str) -> Report {
        report(News::Task {
            parent: None,
            role: "Explore".into(),
            task: task.into(),
            harness: Some(HarnessKind::Claude),
            model: Some("claude-sonnet-5-5".into()),
        })
    }

    fn call(tool: &str, id: &str) -> Report {
        report(News::Step(TurnEvent::ToolCall(
            ToolPart {
                call_id: id.into(),
                tool: tool.into(),
                kind: ToolKind::Shell,
                title: "Shell".into(),
                subject: "ls".into(),
                state: ToolState::Running,
                duration_ms: None,
                output: None,
                approval: None,
                artifact_id: None,
            },
            vec![],
        )))
    }

    #[test]
    fn a_subagent_adds_up_its_time_and_tokens_over_its_tasks() {
        let mut all = Vec::new();
        // Nothing is known of it before it's added.
        assert!(apply(&mut all, call("Bash", "early")).is_none());
        let added = apply(&mut all, task("Read the docs")).unwrap();
        assert_eq!(added.state, SubagentState::Waiting);

        apply(&mut all, report(News::State(SubagentState::Working, None)));
        assert!(all[0].started_at.is_some());
        all[0].started_at = Some(unix_now() - 30);
        apply(&mut all, call("Bash", "a"));
        assert!(apply(&mut all, call(SUBMIT_TOOL, "b")).is_none());
        let used = TokenUse {
            input: 1_500,
            cached: 9_000,
            output: 100,
        };
        apply(&mut all, report(News::Tokens(used)));
        let finished = || News::State(SubagentState::Finished, Some("42".into()));
        assert!(apply(&mut all, report(finished())).is_some());
        // A status and a completion both say it finished.
        assert!(apply(&mut all, report(finished())).is_none());
        // Shutting down a finished one changes nothing.
        assert!(apply(&mut all, report(News::Closed)).is_none());
        assert_eq!(all[0].started_at, None);
        assert!((30..=31).contains(&all[0].worked_secs));
        assert_eq!(all[0].answer.as_deref(), Some("42"));
        assert_eq!(all[0].tool_calls, 1);
        assert!(matches!(&all[0].steps[..], [MessagePart::Tool(t)]
            if t.state == ToolState::Stopped));

        // Another task starts its steps over, but not its totals.
        apply(&mut all, task("Read the code"));
        apply(&mut all, report(News::State(SubagentState::Working, None)));
        apply(&mut all, report(News::Tokens(used)));
        assert_eq!(all.len(), 1);
        assert!(all[0].steps.is_empty() && all[0].answer.is_none());
        assert_eq!(all[0].tokens.used(), 3_200);
        assert_eq!(all[0].tokens.cached, 18_000);
        apply(&mut all, report(News::Closed));
        assert_eq!(all[0].state, SubagentState::Stopped);
    }

    #[test]
    fn only_the_latest_steps_are_kept() {
        let mut all = Vec::new();
        apply(&mut all, task("Read the docs"));
        for n in 0..MAX_STEPS + 5 {
            apply(&mut all, call("Bash", &n.to_string()));
        }
        assert_eq!(all[0].steps.len(), MAX_STEPS);
        assert_eq!(all[0].tool_calls as usize, MAX_STEPS + 5);
        assert!(matches!(&all[0].steps[0], MessagePart::Tool(t) if t.call_id == "5"));
    }
}
