//! The gate-log decoder Armada's runtimes share.

use std::borrow::Cow;
use std::sync::Arc;

use nanocode::gates::log::{Block, Status};
use nanocode::gates::{
    ClaudeExtract, CodexExtract, Decided, Extract, Extracted, Intended, Summarized, Used,
};
use nanocode::tools::ToolOutput;
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

/// Reads both Claude's and Codex's records, telling them apart by their shape.
///
/// Nanocode binds each session it opens to its own backend's decoder, but reads the
/// sessions of a thread and its subagents with the runtime's default one. A runtime here
/// runs both harnesses, and with either's own decoder as the default, the other's subagents
/// fail as they finish ("a model response has no content array").
pub(crate) struct AnyExtract {
    claude: ClaudeExtract,
    codex: CodexExtract,
}

impl AnyExtract {
    pub(crate) fn shared() -> Arc<dyn Extract> {
        Arc::new(Self {
            claude: ClaudeExtract::new(Vec::new()),
            codex: CodexExtract::new(false, Vec::new()),
        })
    }

    /// The decoder that made `blocks`: a Codex response starts with its response id, a
    /// Claude one with its envelope.
    fn of(&self, blocks: &[Block]) -> &dyn Extract {
        match blocks.first() {
            Some(Block::Retrieve(_)) => &self.codex,
            _ => &self.claude,
        }
    }
}

impl Extract for AnyExtract {
    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        /// Codex answers with `output` items, Claude with `content` blocks.
        #[derive(Deserialize)]
        struct Shape<'a> {
            #[serde(borrow)]
            output: Option<&'a RawValue>,
        }
        match serde_json::from_str(response.get()) {
            Ok(Shape { output: Some(_) }) => self.codex.blocks(response),
            _ => self.claude.blocks(response),
        }
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        self.of(blocks).response(blocks)
    }

    fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended> {
        self.of(blocks).intended(blocks, block)
    }

    fn native(&self, blocks: &[Block], block: usize) -> Option<Used> {
        self.of(blocks).native(blocks, block)
    }

    fn unlisted_arguments(&self, native: &[u8]) -> Result<Vec<u8>, String> {
        #[derive(Deserialize)]
        struct Kind<'a> {
            #[serde(rename = "type", borrow)]
            kind: Cow<'a, str>,
        }
        match serde_json::from_slice::<Kind>(native) {
            Ok(Kind { kind }) if kind != "tool_use" => self.codex.unlisted_arguments(native),
            _ => self.claude.unlisted_arguments(native),
        }
    }

    // Codex's reads a plain text block as Claude's does, and Codex's own messages too.
    fn text(&self, block: &Block) -> Option<String> {
        self.codex.text(block)
    }

    // The rest only matters to a session's own backend, whose decoder it is bound to.

    fn tools(&self) -> Option<&[String]> {
        self.claude.tools()
    }

    fn arguments(&self, input: &[u8]) -> Result<Vec<u8>, String> {
        self.claude.arguments(input)
    }

    fn unlisted(&self, id: &str, tool: &str, input: &[u8]) -> Result<Block, String> {
        self.claude.unlisted(id, tool, input)
    }

    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        self.claude.result(output)
    }

    fn result_bytes<'a>(&self, output: &'a RawValue) -> Result<(Status, Cow<'a, [u8]>), String> {
        self.claude.result_bytes(output)
    }

    fn content(&self, output: &RawValue) -> Option<(Status, Vec<u8>)> {
        self.claude.content(output)
    }

    fn contained(&self, status: Status, bytes: &[u8]) -> Result<Box<RawValue>, String> {
        self.claude.contained(status, bytes)
    }

    fn recovered(&self, output: &ToolOutput) -> Option<Box<RawValue>> {
        self.claude.recovered(output)
    }

    fn failed(&self, text: &str) -> Result<Box<RawValue>, String> {
        self.claude.failed(text)
    }

    fn decided(&self, decision: &RawValue) -> Decided {
        self.claude.decided(decision)
    }

    fn settled_call(&self, decision: &RawValue) -> Option<String> {
        self.claude.settled_call(decision)
    }

    fn clears_round(&self, decision: &RawValue) -> bool {
        self.claude.clears_round(decision)
    }

    fn spliced(&self, decision: &RawValue) -> Vec<Value> {
        self.claude.spliced(decision)
    }

    fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
        self.claude.compaction(decision, response)
    }

    fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
        self.claude.summary(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanocode::gates::used;
    use serde_json::json;

    #[test]
    fn reads_the_tool_calls_of_both_harnesses() {
        let claude = json!({
            "id": "msg_1", "model": "claude", "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "a", "name": "spawn_agent",
                "input": {"task": "claude's"}}],
            "usage": {"input_tokens": 1, "output_tokens": 1},
        });
        let codex = json!({
            "id": "resp_1", "status": "completed",
            "output": [{"type": "function_call", "call_id": "b", "name": "spawn_agent",
                "arguments": "{\"task\":\"codex's\"}"}],
        });
        let extract = AnyExtract::shared();
        for (response, id, task) in [(claude, "a", "claude's"), (codex, "b", "codex's")] {
            let raw = serde_json::value::to_raw_value(&response).unwrap();
            let blocks = extract.blocks(&raw).unwrap().blocks;
            let calls: Vec<_> = (0..blocks.len())
                .filter_map(|at| {
                    let call = used(&*extract, &blocks, at)?;
                    let Block::Native(native) = &blocks[at] else {
                        return None;
                    };
                    let input = extract.unlisted_arguments(native).unwrap();
                    let input: Value = serde_json::from_slice(&input).unwrap();
                    Some((call.id, call.tool, input))
                })
                .collect();
            assert_eq!(
                calls,
                [(id.into(), "spawn_agent".into(), json!({"task": task}))]
            );
        }
    }
}
