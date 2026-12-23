//! Stands in for `agy acp` in tests: replays a recording from `tests/fixtures` to whatever
//! asks what was asked then. It's this test executable, run again for the one test below.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::acp::Acp;

const RECORDING: &str = "ARMADA_MOCK_AGY";

/// A client whose first process replays the first of `recordings`, the next the second, and so
/// on. One marked with a `!` dies as it's prompted.
pub(crate) fn acp(recordings: &'static [&'static str]) -> Acp {
    let started = AtomicUsize::new(0);
    Acp::new(move || {
        let n = started.fetch_add(1, Ordering::Relaxed);
        command(recordings[n.min(recordings.len() - 1)])
    })
}

pub(crate) fn command(recording: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["mock_agy::serve", "--exact", "--ignored", "--nocapture"])
        .env(RECORDING, recording);
    command
}

#[derive(Deserialize)]
struct Row {
    dir: String,
    msg: Value,
}

impl Row {
    fn sent(&self) -> bool {
        self.dir == "out"
    }

    fn method(&self) -> Option<&str> {
        self.msg.get("method")?.as_str()
    }
}

const SET_OPTION: &str = "session/set_config_option";

#[test]
#[ignore = "run by the other tests, as their `agy`"]
fn serve() {
    let Ok(recording) = std::env::var(RECORDING) else {
        return;
    };
    let dies = recording.ends_with('!');
    let path = format!(
        "{}/tests/fixtures/agy-acp-{}.jsonl",
        env!("CARGO_MANIFEST_DIR"),
        recording.trim_end_matches('!')
    );
    let rows: Vec<Row> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let say = |message: &Value| {
        let mut out = std::io::stdout();
        writeln!(out, "{message}").unwrap();
        out.flush().unwrap();
    };
    // After what the test harness prints.
    say(&Value::Null);
    let mut ids: HashMap<u64, Value> = HashMap::new();
    let mut options = Value::Null;
    let mut at = 0;
    for line in std::io::stdin().lock().lines() {
        let asked: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let id = asked.get("id").cloned().unwrap_or_default();
        let method = asked.get("method").and_then(Value::as_str);
        // What tells two requests of a kind apart: a prompt's texts, or a fork's point.
        let key = |msg: &Value| {
            let blocks = msg.pointer("/params/prompt").and_then(Value::as_array);
            let texts = blocks.into_iter().flatten().filter_map(|b| b.get("text"));
            let point = msg.pointer("/params/_meta/jetbrains");
            texts.chain(point).cloned().collect::<Vec<_>>()
        };
        let found = match method {
            Some(SET_OPTION) => {
                let params = &asked["params"];
                for option in options.as_array_mut().unwrap() {
                    if option["id"] == params["configId"] {
                        option["currentValue"] = params["value"].clone();
                    }
                }
                say(&json!({"id": id, "result": {"configOptions": options}}));
                continue;
            }
            Some("session/close") => {
                say(&json!({"id": id, "result": {}}));
                continue;
            }
            Some("session/prompt") if dies => {
                eprintln!("out of kettles");
                std::process::exit(3);
            }
            // The next one like it, as the same prompt can come twice, or else any.
            Some(method) => (at..rows.len()).chain(0..at).find(|&n| {
                let row = &rows[n];
                row.sent() && row.method() == Some(method) && key(&row.msg) == key(&asked)
            }),
            // An answer to a request of `agy`'s: the one it got then.
            None => (at..rows.len())
                .find(|&n| rows[n].sent() && rows[n].method().is_none())
                .filter(|&n| rows[n].msg["result"] == asked["result"]),
        };
        at = found.unwrap_or_else(|| panic!("not in the recording: {asked}")) + 1;
        if let Some(was) = rows[at - 1].msg["id"].as_u64() {
            ids.insert(was, id);
        }
        let mut skipped = Vec::new();
        for row in &rows[at..] {
            if row.sent() {
                if row.method() == Some(SET_OPTION) {
                    skipped.push(&row.msg["id"]);
                    continue;
                }
                break;
            }
            let mut message = row.msg.clone();
            if row.method().is_none() {
                if skipped.contains(&&row.msg["id"]) {
                    continue;
                }
                message["id"] = row.msg["id"]
                    .as_u64()
                    .and_then(|was| ids.get(&was).cloned())
                    .unwrap_or_default();
                if let Some(now) = message.pointer("/result/configOptions") {
                    options = now.clone();
                }
            }
            say(&message);
        }
    }
}
