//! The model catalog clients pick from, built from Nanocode's own, and the mapping from a
//! thread's harness and model to a Nanocode model selection.

use armada_proto::{EffortLevel, HarnessKind, ModelEntry, ModelProvider};
use nanocode::{
    ClaudeModel, CustomModel, HarnessFamily, Model, ModelSelection, ModelTransport, Thinking,
    model_catalog,
};

// `Thinking` and `EffortLevel` share the same snake_case ids.
pub(crate) fn effort_from_thinking(thinking: Thinking) -> EffortLevel {
    EffortLevel::from_id(thinking.as_str()).unwrap_or_default()
}

pub(crate) fn thinking_from_effort(effort: EffortLevel) -> Thinking {
    effort.id().parse().unwrap_or(Thinking::Medium)
}

pub(crate) fn model_entry<'a>(
    models: &'a [ModelEntry],
    harness: HarnessKind,
    model: &str,
) -> Option<&'a ModelEntry> {
    models
        .iter()
        .find(|m| m.harness == harness && m.id == model)
}

/// A model's display name, or its id when the catalog doesn't list it.
pub(crate) fn model_name<'a>(
    models: &'a [ModelEntry],
    harness: HarnessKind,
    model: &'a str,
) -> &'a str {
    model_entry(models, harness, model).map_or(model, |m| m.name.as_str())
}

/// The model a new thread gets when its client names none: the first listed for
/// `harness`, or the first listed for any harness that runs live turns.
pub(crate) fn default_model(
    models: &[ModelEntry],
    harness: Option<HarnessKind>,
) -> Option<&ModelEntry> {
    match harness {
        Some(harness) => models.iter().find(|m| m.harness == harness),
        None => models
            .iter()
            .find(|m| m.harness != HarnessKind::LocalEcho)
            .or(models.first()),
    }
}

/// The Nanocode selection for a model of a harness with a Nanocode backend. An unknown
/// Claude model is an error rather than a silent fallback to another model.
pub(crate) fn model_selection(harness: HarnessKind, model: &str) -> Result<ModelSelection, String> {
    match harness {
        HarnessKind::Claude => model
            .parse::<ClaudeModel>()
            .map(Into::into)
            .map_err(|_| format!("Nanocode doesn't know the Claude model `{model}`")),
        HarnessKind::Codex => Ok(Model::known(model)
            .unwrap_or_else(|| Model::Custom(CustomModel::new(model)))
            .into()),
        HarnessKind::Antigravity | HarnessKind::Pi | HarnessKind::LocalEcho => Err(format!(
            "The {} harness isn't available in Armada yet; pick another model with ⌘K.",
            harness.label()
        )),
    }
}

/// Nanocode's Claude and Codex models, plus the offline Local Echo stub in debug builds.
/// Antigravity's come from `agy` (see [`crate::agy::fetch_models`]), and OpenRouter's from its
/// own list (see [`crate::openrouter`]).
pub fn build_model_catalog() -> Vec<ModelEntry> {
    let mut entries: Vec<ModelEntry> = model_catalog(ModelTransport::Native)
        .filter_map(|info| {
            // Report the window Nanocode uses by default for the native backend.
            let (harness, context_window) = if info.harness == HarnessFamily::Claude {
                (
                    HarnessKind::Claude,
                    nanocode::claude::default_context_window_tokens(&info.id),
                )
            } else if info.harness == HarnessFamily::Codex {
                (
                    HarnessKind::Codex,
                    Model::known(&info.id).map_or(0, Model::default_context_window_tokens),
                )
            } else {
                return None;
            };
            let default_effort = effort_from_thinking(info.effort);
            let mut efforts: Vec<EffortLevel> = info
                .efforts
                .iter()
                .copied()
                .map(effort_from_thinking)
                .collect();
            let mut detail = Vec::new();
            if !info.efforts.is_empty() {
                let ids: Vec<_> = info.efforts.iter().map(|e| e.as_str()).collect();
                detail.push(format!("thinking {}", ids.join("/")));
            }
            if info.fast {
                detail.push("fast".to_owned());
            }
            if efforts.is_empty() {
                efforts.push(default_effort);
            }
            Some(ModelEntry {
                harness,
                provider: ModelProvider::Native,
                id: info.id,
                name: info
                    .name
                    .strip_prefix("Claude ")
                    .unwrap_or(info.name)
                    .to_owned(),
                detail: detail.join(" · "),
                context_window: usize::try_from(context_window).unwrap_or_default(),
                efforts,
                default_effort,
            })
        })
        .collect();
    if HarnessKind::LocalEcho.is_enabled() {
        use EffortLevel::{High, Low, Medium, None};
        entries.push(ModelEntry {
            harness: HarnessKind::LocalEcho,
            provider: ModelProvider::Native,
            id: "local-echo".into(),
            name: "Local Echo".into(),
            detail: "Debug only · offline stub".into(),
            context_window: 128_000,
            efforts: vec![None, Low, Medium, High],
            default_effort: Medium,
        });
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_lists_nanocode_claude_and_codex_models() {
        let models = build_model_catalog();
        assert!(models.iter().any(|m| m.id == "claude-opus-5-5"));
        assert!(models.iter().any(|m| m.harness == HarnessKind::Codex));
        assert!(
            !models
                .iter()
                .any(|m| matches!(m.harness, HarnessKind::Antigravity | HarnessKind::Pi)),
            "harnesses Nanocode doesn't run here list no models"
        );
        assert_eq!(
            models.iter().any(|m| m.harness == HarnessKind::LocalEcho),
            cfg!(debug_assertions)
        );
        let first = default_model(&models, None).unwrap();
        assert_ne!(first.harness, HarnessKind::LocalEcho);
    }

    #[test]
    fn catalog_reports_native_context_windows() {
        let models = build_model_catalog();
        let opus = model_entry(&models, HarnessKind::Claude, ClaudeModel::Opus55.as_str()).unwrap();
        let haiku =
            model_entry(&models, HarnessKind::Claude, ClaudeModel::Haiku45.as_str()).unwrap();
        let sol = model_entry(&models, HarnessKind::Codex, Model::Sol62.as_str()).unwrap();
        let luna = model_entry(&models, HarnessKind::Codex, Model::Luna.as_str()).unwrap();

        assert_eq!(
            opus.context_window as u64,
            nanocode::claude::default_context_window_tokens(&opus.id)
        );
        assert_eq!(
            haiku.context_window as u64,
            nanocode::claude::default_context_window_tokens(&haiku.id)
        );
        assert_eq!(
            sol.context_window as u64,
            Model::Sol62.default_context_window_tokens()
        );
        assert_eq!(
            luna.context_window as u64,
            Model::Luna.default_context_window_tokens()
        );
    }

    #[test]
    fn thinking_and_effort_round_trip() {
        for thinking in Thinking::ALL {
            let effort = effort_from_thinking(thinking);
            assert_eq!(effort.id(), thinking.as_str());
            assert_eq!(thinking_from_effort(effort), thinking);
        }
    }

    #[test]
    fn unknown_claude_models_are_errors_not_opus() {
        assert!(model_selection(HarnessKind::Claude, "claude-opus-5-5").is_ok());
        assert!(model_selection(HarnessKind::Claude, "claude-nonexistent-9").is_err());
        assert!(model_selection(HarnessKind::Antigravity, "gemini-4-neon").is_err());
    }
}
