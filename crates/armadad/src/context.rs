//! What fills a thread's context, for `InspectContext`: Claude's requests are weighed as they
//! are sent, and the parts scaled to the tokens the provider then reports. Requests have
//! everything an agent read, so only the names and sizes of their parts are kept.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use armada_proto::{
    CallUse, ContextItem, ContextKind, ContextPart, ContextReport, MAX_REPORTED_CALLS,
};
use nanocode::http::{BoxFuture, Error, Event, EventHook, Layer, Next, Request, RequestBody};
use serde_json::Value;

use crate::agents::SURFACE_PREFIX;
use crate::skills;

/// How many weighed requests wait for their call to finish: subagents' and titles' never do.
const MAX_WAITING: usize = 64;
/// About what an image takes, in bytes of text: some 1,500 tokens, whatever its file's size.
const IMAGE_WEIGHT: u64 = 6_000;

/// The size of a request's parts, in bytes, by what they are and their name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Weights(BTreeMap<(ContextKind, String), u64>);

impl Weights {
    fn add(&mut self, kind: ContextKind, name: impl Into<String>, bytes: u64) {
        if bytes > 0 {
            *self.0.entry((kind, name.into())).or_default() += bytes;
        }
    }

    /// Weighs a request to Claude's Messages API.
    fn of(request: &Value) -> Self {
        let mut weights = Self::default();
        for text in texts(&request["system"]) {
            let (kind, name) = system_part(text);
            weights.add(kind, name, text.len() as u64);
        }
        for tool in list(&request["tools"]) {
            let name = tool["name"].as_str().unwrap_or("Other");
            let (kind, name) = match name.strip_prefix("mcp__").and_then(|n| n.split_once("__")) {
                Some((server, _)) => (ContextKind::Mcp, server),
                None => (ContextKind::Tools, name),
            };
            weights.add(kind, name, size(tool));
        }
        // What each tool call was, for the result that comes after it.
        let mut calls = HashMap::new();
        for message in list(&request["messages"]) {
            let role = message["role"].as_str().unwrap_or_default();
            if let Some(text) = message["content"].as_str() {
                weights.text(role, text);
            }
            for block in list(&message["content"]) {
                weights.block(role, block, &mut calls);
            }
        }
        weights
    }

    fn text(&mut self, role: &str, text: &str) {
        let (kind, name) = match role {
            "assistant" => (ContextKind::Replies, "Text"),
            "system" => system_part(text),
            _ if let Some(notice) = text.trim_start().strip_prefix("<system-reminder>") => {
                match system_part(notice) {
                    (kind, "Harness") => (kind, "Reminders"),
                    part => part,
                }
            }
            // How Claude's harness starts what a compaction left.
            _ if text.starts_with("This session is being continued from a previous") => {
                (ContextKind::Summary, "Summary")
            }
            _ => (ContextKind::Prompts, "Text"),
        };
        self.add(kind, name, text.len() as u64);
    }

    fn block<'a>(
        &mut self,
        role: &str,
        block: &'a Value,
        calls: &mut HashMap<&'a str, (ContextKind, String)>,
    ) {
        match block["type"].as_str().unwrap_or_default() {
            "text" => self.text(role, block["text"].as_str().unwrap_or_default()),
            "image" => self.add(ContextKind::Prompts, "Images", IMAGE_WEIGHT),
            "document" => self.add(ContextKind::Prompts, "Files", size(block)),
            // The text is a summary; the encrypted signature grows with the whole thought.
            "thinking" | "redacted_thinking" => {
                let sealed = block["signature"].as_str().or(block["data"].as_str());
                let sealed = sealed.map_or(0, |s| s.len() as u64 / 4 * 3);
                let shown = block["thinking"].as_str().map_or(0, |s| s.len() as u64);
                self.add(ContextKind::Replies, "Thinking", sealed.max(shown));
            }
            "tool_use" | "server_tool_use" => {
                let name = block["name"].as_str().unwrap_or("Other");
                if let Some(id) = block["id"].as_str() {
                    let result = match skill_read(&block["input"]) {
                        Some(skill) => (ContextKind::Skills, skill.to_owned()),
                        None => (ContextKind::ToolResults, name.to_owned()),
                    };
                    calls.insert(id, result);
                }
                self.add(ContextKind::Replies, "Tool calls", size(&block["input"]));
            }
            "compaction" => self.add(ContextKind::Summary, "Summary", size(block)),
            _ => {
                let Some(call) = block["tool_use_id"].as_str() else {
                    return self.add(ContextKind::System, "Other", size(block));
                };
                let (kind, name) = calls
                    .get(call)
                    .cloned()
                    .unwrap_or((ContextKind::ToolResults, "Other".into()));
                let content = &block["content"];
                let bytes = match content.as_str() {
                    Some(text) => text.len() as u64,
                    None => list(content).iter().map(result_size).sum(),
                };
                self.add(kind, name, bytes);
            }
        }
    }

    /// The parts, in tokens that add up to `call`'s input and output.
    pub(crate) fn scaled(&self, call: CallUse) -> Vec<ContextPart> {
        let all: u64 = self.0.values().sum();
        if all == 0 {
            return Vec::new();
        }
        let mut parts: BTreeMap<ContextKind, Vec<ContextItem>> = BTreeMap::new();
        // Rounded so that nothing is lost: each item ends where the next one starts.
        let place = |bytes: u64| {
            let tokens = u128::from(bytes) * u128::from(call.input) / u128::from(all);
            u64::try_from(tokens).unwrap_or(u64::MAX)
        };
        let mut before = 0;
        for ((kind, name), bytes) in &self.0 {
            let tokens = place(before + bytes) - place(before);
            before += bytes;
            let name = name.clone();
            parts
                .entry(*kind)
                .or_default()
                .push(ContextItem { name, tokens });
        }
        if call.output > 0 {
            parts
                .entry(ContextKind::Replies)
                .or_default()
                .push(ContextItem {
                    name: "Latest reply".into(),
                    tokens: call.output,
                });
        }
        parts
            .into_iter()
            .map(|(kind, mut items)| {
                items.sort_by_key(|item| std::cmp::Reverse(item.tokens));
                ContextPart {
                    kind,
                    tokens: items.iter().map(|item| item.tokens).sum(),
                    items,
                }
            })
            .collect()
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// The texts of a system prompt: one, or a list of blocks.
fn texts(value: &Value) -> Vec<&str> {
    match value.as_str() {
        Some(text) => vec![text],
        None => list(value)
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect(),
    }
}

/// How long `value` is as JSON.
fn size(value: &Value) -> u64 {
    match value {
        Value::Null => 0,
        value => value.to_string().len() as u64,
    }
}

/// The size of one block of a tool's result.
fn result_size(block: &Value) -> u64 {
    match block["type"].as_str() {
        Some("image") => IMAGE_WEIGHT,
        Some("text") => block["text"].as_str().map_or(0, |text| text.len() as u64),
        _ => size(block),
    }
}

/// What a text of the harness's is.
fn system_part(text: &str) -> (ContextKind, &'static str) {
    let text = text.trim_start();
    if text.starts_with("# AGENTS.md instructions") {
        (ContextKind::Instructions, "AGENTS.md")
    } else if text.starts_with(SURFACE_PREFIX) {
        (ContextKind::System, "Armada")
    } else if text.starts_with(skills::PREFIX) {
        (ContextKind::System, "Skills list")
    } else if text.starts_with(crate::artifact_tools::NOTICE_PREFIX) {
        (ContextKind::System, "Artifact updates")
    } else if text.starts_with("# Environment") {
        (ContextKind::System, "Environment")
    } else {
        (ContextKind::System, "Harness")
    }
}

/// The skill whose `SKILL.md` a tool call with `input` reads, if that's all it does.
fn skill_read(input: &Value) -> Option<&str> {
    let path = match (input["file_path"].as_str(), input["command"].as_str()) {
        (Some(path), _) => path,
        (None, Some(command)) if !command.contains([';', '&', '|', '\n']) => command,
        _ => return None,
    };
    let dir = path
        .trim_end_matches(['"', '\''])
        .strip_suffix("/SKILL.md")?;
    dir.rsplit(['/', ' '])
        .next()
        .filter(|name| !name.is_empty())
}

/// The weights of requests whose model call hasn't finished, by the id of its response.
#[derive(Clone, Default)]
pub(crate) struct Requests(Arc<Mutex<VecDeque<(String, Weights)>>>);

impl Requests {
    fn insert(&self, response: String, weights: Weights) {
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if waiting.len() == MAX_WAITING {
            waiting.pop_front();
        }
        waiting.push_back((response, weights));
    }

    /// The weights of the request that got `response`.
    pub(crate) fn take(&self, response: &str) -> Option<Weights> {
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let at = waiting.iter().position(|(id, _)| id == response)?;
        waiting.remove(at).map(|(_, weights)| weights)
    }
}

/// Weighs what Claude's client sends. The requests themselves go on untouched.
impl Layer for Requests {
    fn send<'a>(
        &'a self,
        request: Request,
        next: Next<'a>,
    ) -> BoxFuture<'a, Result<nanocode::http::Response, Error>> {
        let weigher = Weigher {
            body: Some(request.body.clone()),
            requests: self.clone(),
        };
        Box::pin(async move { Ok(next.send(request).await?.with_events(weigher)) })
    }
}

/// Weighs a request once its response starts, which is when it gets an id.
struct Weigher {
    body: Option<RequestBody>,
    requests: Requests,
}

impl EventHook for Weigher {
    fn event(&mut self, event: Event<'_>) -> Option<BoxFuture<'static, Result<(), Error>>> {
        let body = self.body.take()?;
        let started: Option<Value> = serde_json::from_str(event.data).ok();
        let id = started.as_ref().and_then(|e| e["message"]["id"].as_str());
        let Some(id) = id.map(str::to_owned) else {
            self.body = Some(body);
            return None;
        };
        let requests = self.requests.clone();
        nanocode_executor::spawn(async move {
            let Ok(bytes) = body.collect().await else {
                return;
            };
            nanocode_executor::spawn_blocking(move || {
                if let Ok(request) = serde_json::from_slice(&bytes) {
                    requests.insert(id, Weights::of(&request));
                }
            });
        });
        None
    }
}

/// What a thread's model calls said about its context.
#[derive(Default)]
pub(crate) struct ContextLog {
    parts: Vec<ContextPart>,
    calls: VecDeque<CallUse>,
    pub(crate) total: CallUse,
    pub(crate) total_calls: u64,
}

impl ContextLog {
    /// Adds a finished call, whose request weighed `weights`, if that's known.
    pub(crate) fn add(&mut self, call: CallUse, weights: Option<&Weights>) {
        self.parts = weights.map_or_else(Vec::new, |weights| weights.scaled(call));
        if self.calls.len() == MAX_REPORTED_CALLS {
            self.calls.pop_front();
        }
        self.calls.push_back(call);
        self.total += call;
        self.total_calls += 1;
    }

    /// The context isn't what the latest call read any more: it was compacted, say.
    pub(crate) fn changed(&mut self) {
        self.parts.clear();
    }

    pub(crate) fn report(&self) -> ContextReport {
        ContextReport {
            parts: self.parts.clone(),
            calls: self.calls.iter().copied().collect(),
            total: self.total,
            total_calls: self.total_calls,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> Value {
        let read = |id: &str, path: &str| json!({"type": "tool_use", "id": id, "name": "Read", "input": {"file_path": path}});
        let result = |id: &str, content: Value| json!({"type": "tool_result", "tool_use_id": id, "content": content});
        json!({
            "system": [
                {"type": "text", "text": "You are a Claude agent."},
                {"type": "text", "text": "# AGENTS.md instructions for /src\nBe kind."},
            ],
            "tools": [
                {"name": "Read", "description": "Read a file"},
                {"name": "mcp__github__list", "description": "List"},
                {"name": "mcp__github__get", "description": "Get"},
            ],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "<system-reminder>git</system-reminder>"},
                    {"type": "text", "text": "<system-reminder>\n# Where your replies show\nIn Armada.\n</system-reminder>"},
                    {"type": "text", "text": "Read it"},
                    {"type": "image", "source": {"data": "A".repeat(90_000)}},
                ]},
                {"role": "system", "content": "# Environment\nmacOS"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "", "signature": "x".repeat(400)},
                    {"type": "text", "text": "Reading."},
                    read("a", "/src/.agents/skills/rune-ui/SKILL.md"),
                    read("b", "/src/main.rs"),
                ]},
                {"role": "user", "content": [
                    result("a", json!("s".repeat(200))),
                    result("b", json!([{"type": "text", "text": "m".repeat(1_000)}])),
                ]},
            ],
        })
    }

    #[test]
    fn a_request_is_told_apart_into_its_parts() {
        let weights = Weights::of(&request());
        let weight = |kind, name: &str| weights.0.get(&(kind, name.to_owned())).copied();
        assert_eq!(weight(ContextKind::Skills, "rune-ui"), Some(200));
        assert_eq!(weight(ContextKind::ToolResults, "Read"), Some(1_000));
        assert_eq!(weight(ContextKind::Replies, "Thinking"), Some(300));
        assert_eq!(weight(ContextKind::Replies, "Text"), Some(8));
        assert_eq!(weight(ContextKind::Prompts, "Text"), Some(7));
        // By about what it costs, not by how long its data is.
        assert_eq!(weight(ContextKind::Prompts, "Images"), Some(IMAGE_WEIGHT));
        for (kind, name) in [
            (ContextKind::System, "Harness"),
            (ContextKind::System, "Armada"),
            (ContextKind::System, "Environment"),
            (ContextKind::System, "Reminders"),
            (ContextKind::Instructions, "AGENTS.md"),
            (ContextKind::Tools, "Read"),
            (ContextKind::Mcp, "github"),
        ] {
            assert!(weight(kind, name).is_some(), "{kind:?} {name}");
        }
        assert_eq!(weight(ContextKind::Tools, "mcp__github__get"), None);
    }

    #[test]
    fn parts_add_up_to_what_the_provider_counted() {
        let call = CallUse {
            input: 41_003,
            cached: 40_000,
            written: 500,
            output: 1_200,
        };
        let parts = Weights::of(&request()).scaled(call);
        assert_eq!(parts.iter().map(|p| p.tokens).sum::<u64>(), 42_203);
        for part in &parts {
            let items = part.items.iter().map(|item| item.tokens);
            assert_eq!(items.clone().sum::<u64>(), part.tokens);
            assert!(items.is_sorted_by(|a, b| a >= b), "largest first");
        }
        assert!(parts.is_sorted_by_key(|p| p.kind));
        assert!(Weights::default().scaled(call).is_empty());
    }

    #[test]
    fn a_skill_is_only_a_skill_when_its_file_is_all_thats_read() {
        let command = |c: &str| skill_read(&json!({"command": c})).map(str::to_owned);
        assert_eq!(
            command("cat .agents/skills/a/SKILL.md").as_deref(),
            Some("a")
        );
        assert_eq!(command("cat 'skills/a/SKILL.md'").as_deref(), Some("a"));
        assert_eq!(command("ls; cat skills/a/SKILL.md"), None);
        assert_eq!(command("cat README.md"), None);
        assert_eq!(skill_read(&json!({"file_path": "SKILL.md"})), None);
    }

    #[test]
    fn the_log_adds_calls_up_and_keeps_the_latest() {
        let call = CallUse {
            input: 10,
            cached: 8,
            written: 1,
            output: 2,
        };
        let mut log = ContextLog::default();
        for _ in 0..MAX_REPORTED_CALLS + 5 {
            log.add(call, Some(&Weights::of(&request())));
        }
        let report = log.report();
        assert_eq!(report.calls.len(), MAX_REPORTED_CALLS);
        assert_eq!(report.total_calls, MAX_REPORTED_CALLS as u64 + 5);
        assert_eq!(report.total.cached, report.total_calls * 8);
        assert!(!report.parts.is_empty());
        log.changed();
        assert!(log.report().parts.is_empty(), "until the next call");
        assert_eq!(log.report().total, report.total);
    }
}
