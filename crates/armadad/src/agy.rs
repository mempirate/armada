//! Runs the user's own `agy`: its ACP server ([`crate::acp`]), and the commands that tell which
//! models it offers and how much of the subscription is used. See plans/ANTIGRAVITY.md.

use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use armada_proto::{EffortLevel, HarnessKind, ModelEntry, ModelProvider};
use serde_json::Value;

use crate::acp::{self, Acp};

/// How long `agy models` and `agy usage` may take: about two seconds, unless the network hangs.
const ASK_TIMEOUT: Duration = Duration::from_secs(20);

/// The `agy` to run: `$ARMADA_AGY_BIN`, or the one on the `PATH`.
fn program() -> OsString {
    std::env::var_os("ARMADA_AGY_BIN").unwrap_or_else(|| "agy".into())
}

/// A client for the user's own `agy`.
pub(crate) fn client() -> Acp {
    Acp::new(|| {
        let mut command = Command::new(program());
        command.args(["acp", "--stdio"]);
        command
    })
}

/// What `agy` prints when it's asked with `args`, and whether that went well; `None` when it
/// isn't installed. Waits for the network: about two seconds.
fn ask(args: &[&str]) -> Result<Option<(bool, String, String)>, String> {
    let mut command = Command::new(program());
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(acp::not_started(&err)),
    };
    let deadline = Instant::now() + ASK_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("`agy {}` doesn't answer", args[0]));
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
    let said = read(child.stdout.as_mut().map(|pipe| pipe as &mut dyn Read));
    let errors = read(child.stderr.as_mut().map(|pipe| pipe as &mut dyn Read));
    Ok(Some((status.success(), said, errors)))
}

/// The last thing `agy` printed, or `otherwise`: why it failed.
fn last_line(said: &str, errors: &str, otherwise: &str) -> String {
    let mut lines = said.lines().chain(errors.lines()).rev();
    let last = lines.find(|line| !line.trim().is_empty());
    last.unwrap_or(otherwise).trim().to_owned()
}

/// The models `agy` offers, as `agy models` lists them; none when it isn't installed.
pub(crate) fn fetch_models() -> Result<Vec<ModelEntry>, String> {
    let Some((ok, listed, errors)) = ask(&["models"])? else {
        return Ok(Vec::new());
    };
    let models = parse_models(&listed);
    if ok && !models.is_empty() {
        return Ok(models);
    }
    Err(last_line(&listed, &errors, "`agy models` lists none"))
}

/// What `agy usage --json` says about the subscription's limits.
pub(crate) fn fetch_usage() -> Result<Value, String> {
    let Some((ok, said, errors)) = ask(&["usage", "--json"])? else {
        return Err("`agy` isn't installed".to_owned());
    };
    let usage = serde_json::from_str(&said).ok().filter(|_| ok);
    usage.ok_or_else(|| last_line(&said, &errors, "`agy usage` says nothing"))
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
                provider: ModelProvider::Native,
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

/// Keeps `models` at `path`, to show at once the next time armadad starts.
pub(crate) fn save_models(path: &Path, models: &[ModelEntry]) -> std::io::Result<()> {
    crate::write_atomic(path, &serde_json::to_vec(models)?)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let path =
            std::env::temp_dir().join(format!("armadad-models-{}.json", armada_proto::new_id()));
        assert!(load_models(&path).is_empty());
        save_models(&path, &models).unwrap();
        assert_eq!(load_models(&path), models);
        std::fs::remove_file(path).unwrap();
    }
}
