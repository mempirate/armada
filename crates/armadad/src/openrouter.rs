//! Models OpenRouter serves, as `openrouter.json` in Armada's home lists them. They run in the
//! Codex harness, each through a client of its own that asks OpenRouter to route the way the
//! model's entry says. OpenRouter's own list tells their names, context windows and efforts.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use armada_proto::{EffortLevel, HarnessKind, ModelEntry, ModelProvider, UsageLimits, UsageWindow};
use nanocode::codex::transport::anthropic::is_anthropic_model;
use nanocode::codex::{OpenAiAuth, transport::ResponsesGateway};
use nanocode::http::{BoxFuture, Error, Layer, Next, Request, RequestBody};
use nanocode::{Model, OpenAi};
use nanocode_http::types::header::{AUTHORIZATION, CONTENT_LENGTH, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value};

const FILE: &str = "openrouter.json";
const KEY: &str = "OPENROUTER_API_KEY";

/// Where an unlisted model's requests go: nowhere.
const NOWHERE: &str = "http://127.0.0.1:0";

/// `openrouter.json`. A misspelled field is an error: it could be a filter.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default = "default_base_url")]
    base_url: String,
    models: Vec<Listed>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listed {
    id: String,
    /// OpenRouter's provider preferences, sent as they are
    /// (<https://openrouter.ai/docs/guides/routing/provider-selection>).
    #[serde(default)]
    provider: Map<String, Value>,
}

fn default_base_url() -> String {
    "https://openrouter.ai/api/v1".to_owned()
}

/// Whether `model`, a Codex harness model, is OpenRouter's: its ids name a vendor first.
pub(crate) fn serves(model: &str) -> bool {
    model.contains('/') && Model::known(model).is_none()
}

/// The listed models and their clients; none unless OpenRouter is set up.
#[derive(Clone, Default)]
pub(crate) struct OpenRouter {
    base_url: Arc<str>,
    key: Arc<str>,
    models: Arc<[(String, OpenAi)]>,
    /// How many tokens each model takes, once fetched.
    windows: Arc<Mutex<HashMap<String, u64>>>,
}

impl OpenRouter {
    /// Reads `openrouter.json` in `home`, if there is one.
    pub(crate) fn load(home: &Path) -> Self {
        let path = home.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(err) => Err(err.to_string()),
        };
        let key = std::env::var(KEY).unwrap_or_default();
        text.and_then(|text| Self::new(&text, key.trim()))
            .unwrap_or_else(|err| {
                eprintln!("armadad: no OpenRouter models: {}: {err}", path.display());
                Self::default()
            })
    }

    pub(crate) fn new(config: &str, key: &str) -> Result<Self, String> {
        let config: Config = serde_json::from_str(config).map_err(|err| err.to_string())?;
        if key.is_empty() {
            return Err(format!("{KEY} is not set"));
        }
        let base_url = config.base_url.trim_end_matches('/');
        let mut models: Vec<(String, OpenAi)> = Vec::new();
        for Listed { id, provider } in config.models {
            if !serves(&id) {
                return Err(format!(
                    "`{id}` is not an OpenRouter id, like `vendor/model`"
                ));
            }
            if models.iter().any(|(listed, _)| *listed == id) {
                return Err(format!("`{id}` is listed twice"));
            }
            let client =
                client(base_url, key, &id, provider).map_err(|err| format!("`{id}`: {err}"))?;
            models.push((id, client));
        }
        Ok(Self {
            base_url: base_url.into(),
            key: key.into(),
            models: models.into(),
            windows: Arc::default(),
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    fn listed(&self, model: &str) -> Option<&OpenAi> {
        let mut models = self.models.iter();
        models.find(|(id, _)| id == model).map(|(_, client)| client)
    }

    /// Refuses a model of OpenRouter's that isn't listed (any more): how to route it isn't known.
    pub(crate) fn check(&self, model: &str) -> Result<(), String> {
        if !serves(model) || self.listed(model).is_some() {
            return Ok(());
        }
        Err(format!(
            "`{model}` runs on OpenRouter, which isn't set up for it. List it in {FILE} in \
             Armada's home, and start armadad with {KEY} set."
        ))
    }

    /// The client for `model`, when it's OpenRouter's. An unlisted one gets a client that
    /// reaches nothing: its stored sessions still open, to move on to another model, but it
    /// never goes to OpenAI or past the filters it had.
    pub(crate) fn client(&self, model: &str) -> Option<OpenAi> {
        serves(model).then(|| {
            self.listed(model).cloned().unwrap_or_else(|| {
                client(NOWHERE, "none", model, Map::new()).expect("a client that reaches nothing")
            })
        })
    }

    /// How many tokens `model` takes, if OpenRouter told.
    pub(crate) fn context_window(&self, model: &str) -> Option<u64> {
        let windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        windows.get(model).copied()
    }

    /// The listed models as OpenRouter describes them.
    pub(crate) async fn fetch(&self) -> Result<Vec<ModelEntry>, String> {
        let url = format!("{}/models", self.base_url);
        let list = crate::usage::get(nanocode_http::client().get(url)).await?;
        let list: List = serde_json::from_value(list).map_err(|err| err.to_string())?;
        Ok(self.describe(list.data))
    }

    /// The API key's active budget or spend cap from `/key`.
    pub(crate) async fn fetch_usage(&self) -> Result<UsageLimits, String> {
        let url = format!("{}/key", self.base_url);
        let request = nanocode_http::client()
            .get(url)
            .bearer_auth(self.key.as_ref());
        let body = crate::usage::get(request).await?;
        Ok(parse_key_usage(&body, armada_proto::unix_now()))
    }

    /// The listed models before OpenRouter described them.
    pub(crate) fn undescribed(&self) -> Vec<ModelEntry> {
        self.models.iter().map(|(id, _)| entry(id, None)).collect()
    }

    /// The listed models, described by `offered`. One it leaves out may still be served (e.g.
    /// to this key alone), so it stays.
    fn describe(&self, offered: Vec<Offered>) -> Vec<ModelEntry> {
        let offered: HashMap<&str, &Offered> = offered.iter().map(|m| (m.id.as_str(), m)).collect();
        let models = self.models.iter();
        let entries: Vec<_> = models
            .map(|(id, _)| entry(id, offered.get(id.as_str()).copied()))
            .collect();
        let told = entries.iter().filter(|m| m.context_window > 0);
        *self.windows.lock().unwrap_or_else(PoisonError::into_inner) = told
            .map(|m| (m.id.clone(), m.context_window as u64))
            .collect();
        entries
    }
}

fn client(
    base_url: &str,
    key: &str,
    id: &str,
    provider: Map<String, Value>,
) -> Result<OpenAi, String> {
    let mut gateway = ResponsesGateway::openrouter().base_url(base_url);
    if !provider.is_empty() {
        gateway = gateway.provider_routing(Value::Object(provider.clone()));
    }
    let mut builder = OpenAi::builder(OpenAiAuth::api_key(key)).responses_gateway(gateway);
    if is_anthropic_model(id) {
        // Nanocode's Codex HTTP transport diverts `anthropic/claude-*` models to Anthropic's
        // Messages API, stripping the `anthropic/` prefix, sending `x-api-key` instead of
        // Bearer auth, dropping `provider` routing, and adding first-party beta/context headers
        // that OpenRouter rejects on non-Anthropic endpoints (such as Vertex EU).
        builder = builder.http_layer(AnthropicMessagesLayer::new(base_url, key, id, provider)?);
    }
    builder.build().map_err(|err| err.to_string())
}

/// Adapts Nanocode's translated Anthropic Messages requests to OpenRouter's `/messages` endpoint.
#[derive(Clone)]
struct AnthropicMessagesLayer {
    endpoint: Arc<str>,
    authorization: HeaderValue,
    model: Arc<str>,
    provider: Arc<Map<String, Value>>,
}

impl AnthropicMessagesLayer {
    fn new(
        base_url: &str,
        key: &str,
        model: &str,
        provider: Map<String, Value>,
    ) -> Result<Self, String> {
        let authorization = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| format!("{KEY} is not valid in an HTTP header"))?;
        Ok(Self {
            endpoint: format!("{}/messages", base_url.trim_end_matches('/')).into(),
            authorization,
            model: model.into(),
            provider: Arc::new(provider),
        })
    }
}

impl Layer for AnthropicMessagesLayer {
    fn send<'a>(
        &'a self,
        mut request: Request,
        next: Next<'a>,
    ) -> BoxFuture<'a, Result<nanocode::http::Response, Error>> {
        Box::pin(async move {
            request.url = self.endpoint.to_string();
            request.headers.remove("x-api-key");
            request.headers.remove("anthropic-beta");
            request.headers.remove(CONTENT_LENGTH);
            request
                .headers
                .insert(AUTHORIZATION, self.authorization.clone());
            let bytes = request.body.collect().await?;
            let mut body: Value = serde_json::from_slice(&bytes)
                .map_err(|err| Error::new(format!("OpenRouter Messages body: {err}")))?;
            if let Some(obj) = body.as_object_mut() {
                obj.insert("model".to_owned(), Value::String(self.model.to_string()));
                obj.remove("context_management");
                if !self.provider.is_empty() {
                    obj.insert(
                        "provider".to_owned(),
                        Value::Object((*self.provider).clone()),
                    );
                }
            }
            let encoded = serde_json::to_vec(&body)
                .map_err(|err| Error::new(format!("OpenRouter Messages body: {err}")))?;
            request.body = RequestBody::from(encoded);
            next.send(request).await
        })
    }
}

/// OpenRouter's `/key` reply: the strictest enforced budget if present, else the key's own
/// spend cap, or no windows when the key is unlimited.
pub(crate) fn parse_key_usage(body: &Value, now: u64) -> UsageLimits {
    let data = body.get("data").unwrap_or(body);
    let window = parse_budget(data.get("effective_budget")).or_else(|| parse_key_limit(data));
    UsageLimits {
        harness: HarnessKind::Codex,
        provider: ModelProvider::OpenRouter,
        plan: None,
        windows: window.into_iter().collect(),
        fetched_at: now,
    }
}

fn parse_budget(budget: Option<&Value>) -> Option<UsageWindow> {
    let budget = budget?.as_object()?;
    let limit = budget.get("limit_usd").and_then(Value::as_f64)?;
    let spend = budget.get("spend_usd").and_then(Value::as_f64);
    let remaining = budget.get("remaining_usd").and_then(Value::as_f64);
    let used_percent = used_percent_from(limit, spend, remaining)?;
    let (label, name) = cadence(budget.get("reset_interval").and_then(Value::as_str));
    let resets_at = budget.get("resets_at").and_then(crate::usage::timestamp);
    Some(UsageWindow {
        label: label.into(),
        name: name.into(),
        used_percent,
        resets_at,
        group: None,
    })
}

fn parse_key_limit(data: &Value) -> Option<UsageWindow> {
    let limit = data.get("limit").and_then(Value::as_f64)?;
    let reset = data.get("limit_reset").and_then(Value::as_str);
    let remaining = data.get("limit_remaining").and_then(Value::as_f64);
    let spend = if remaining.is_some() {
        None
    } else {
        let field = match reset.map(str::to_ascii_lowercase).as_deref() {
            Some("daily") => "usage_daily",
            Some("weekly") => "usage_weekly",
            Some("monthly") => "usage_monthly",
            _ => "usage",
        };
        data.get(field).and_then(Value::as_f64)
    };
    let used_percent = used_percent_from(limit, spend, remaining)?;
    let (label, name) = cadence(reset);
    let resets_at = data
        .get("resets_at")
        .or_else(|| data.get("limit_reset_at"))
        .and_then(crate::usage::timestamp);
    Some(UsageWindow {
        label: label.into(),
        name: name.into(),
        used_percent,
        resets_at,
        group: None,
    })
}

fn used_percent_from(limit: f64, spend: Option<f64>, remaining: Option<f64>) -> Option<u8> {
    if !limit.is_finite() || limit < 0.0 {
        return None;
    }
    if limit == 0.0 {
        return Some(if remaining.is_some_and(|r| r.is_finite() && r > 0.0) {
            0
        } else {
            100
        });
    }
    if let Some(spend) = spend.filter(|s| s.is_finite()) {
        Some(crate::usage::percent((spend / limit) * 100.0))
    } else if let Some(remaining) = remaining.filter(|r| r.is_finite()) {
        Some(crate::usage::percent(((limit - remaining) / limit) * 100.0))
    } else {
        None
    }
}

fn cadence(reset: Option<&str>) -> (&'static str, &'static str) {
    match reset.map(str::to_ascii_lowercase).as_deref() {
        Some("daily") => ("Day", "Daily key limit"),
        Some("weekly") => ("Week", "Weekly key limit"),
        Some("monthly") => ("Month", "Monthly key limit"),
        _ => ("Key", "Key limit"),
    }
}

/// OpenRouter's reply to `/models`.
#[derive(Deserialize)]
struct List {
    data: Vec<Offered>,
}

#[derive(Deserialize)]
struct Offered {
    id: String,
    name: Option<String>,
    context_length: Option<usize>,
    reasoning: Option<Reasoning>,
}

#[derive(Deserialize)]
struct Reasoning {
    supported_efforts: Option<Vec<String>>,
    default_effort: Option<String>,
}

fn entry(id: &str, offered: Option<&Offered>) -> ModelEntry {
    use EffortLevel::{High, Low, Max, Medium, None as Off, Xhigh};
    let reasoning = offered.and_then(|m| m.reasoning.as_ref());
    let told = reasoning.and_then(|r| r.supported_efforts.as_ref());
    let efforts: Vec<EffortLevel> = match told {
        Some(told) if !told.is_empty() => EffortLevel::ALL
            .into_iter()
            .filter(|effort| told.iter().any(|id| id == effort.id()))
            .collect(),
        // It doesn't reason.
        None if offered.is_some() && reasoning.is_none() => vec![Off],
        _ => vec![Off, Low, Medium, High, Xhigh, Max],
    };
    let default = reasoning
        .and_then(|r| EffortLevel::from_id(r.default_effort.as_deref()?))
        .unwrap_or(Medium);
    let default_effort = if efforts.contains(&default) {
        default
    } else {
        efforts.first().copied().unwrap_or(Off)
    };
    let mut detail = "OpenRouter".to_owned();
    if efforts.len() > 1 {
        let ids: Vec<_> = efforts.iter().map(|e| e.id()).collect();
        detail = format!("{detail} · thinking {}", ids.join("/"));
    }
    // "DeepSeek: DeepSeek V4.1 Flash"
    let name = offered.and_then(|m| m.name.as_deref()).unwrap_or(id);
    let name = name.split_once(": ").map_or(name, |(_, name)| name);
    ModelEntry {
        harness: HarnessKind::Codex,
        provider: ModelProvider::OpenRouter,
        id: id.to_owned(),
        name: name.to_owned(),
        detail,
        context_window: offered.and_then(|m| m.context_length).unwrap_or(0),
        efforts: if efforts.is_empty() {
            vec![Off]
        } else {
            efforts
        },
        default_effort,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use nanocode::codex::ResponsesTransport;
    use nanocode::{Agent, ClaudeClient, Codex, Nanocode, PromptRequest, Thinking, gates};
    use serde_json::json;

    use super::*;
    use crate::models::model_selection;

    const DEEPSEEK: &str = "deepseek/deepseek-v4.1-flash-1214";

    fn config(base_url: &str) -> String {
        json!({
            "base_url": base_url,
            "models": [
                { "id": DEEPSEEK, "provider": { "only": ["acme-eu"], "allow_fallbacks": false } },
                { "id": "acme/private" },
            ],
        })
        .to_string()
    }

    #[test]
    fn a_config_that_could_lose_a_filter_is_refused() {
        let err = |config: &str, key| OpenRouter::new(config, key).err().expect("refused");
        assert!(err(&config("https://eu.openrouter.ai/api/v1"), "").contains(KEY));
        let model = |model: &str| format!(r#"{{"models":[{model}]}}"#);
        let typo = r#"{"id":"a/b","providers":{"only":["x"]}}"#;
        assert!(err(&model(typo), "k").contains("providers"));
        let listed = r#"{"id":"a/b","provider":["x"]}"#;
        assert!(OpenRouter::new(&model(listed), "k").is_err());
        assert!(err(&model(r#"{"id":"a/b"},{"id":"a/b"}"#), "k").contains("twice"));
        assert!(err(&model(r#"{"id":"gpt-6-luna"}"#), "k").contains("vendor/model"));
        assert!(OpenRouter::new(&model(r#"{"id":"a/b"}"#), "k").is_ok());
    }

    #[test]
    fn models_are_described_by_openrouters_list() {
        use EffortLevel::{High, Low, Max, None as Off};
        let openrouter = OpenRouter::new(&config("https://eu.openrouter.ai/api/v1"), "k").unwrap();
        let list: List = serde_json::from_value(json!({ "data": [
            { "id": "other/model", "name": "Other", "context_length": 1 },
            {
                "id": DEEPSEEK,
                "name": "DeepSeek: DeepSeek V4.1 Flash 1214",
                "context_length": 1_048_576,
                "reasoning": {
                    "supported_efforts": ["max", "high", "low", "none"],
                    "default_effort": "high",
                },
            },
        ] }))
        .unwrap();
        assert_eq!(openrouter.context_window(DEEPSEEK), None);
        let models = openrouter.describe(list.data);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].provider, ModelProvider::OpenRouter);
        assert_eq!(models[0].name, "DeepSeek V4.1 Flash 1214");
        assert_eq!(models[0].efforts, [Off, Low, High, Max]);
        assert_eq!(models[0].default_effort, High);
        assert_eq!(openrouter.context_window(DEEPSEEK), Some(1_048_576));
        // Not on the list, but still offered.
        assert_eq!(models[1], openrouter.undescribed()[1]);
        assert_eq!(models[1].provider, ModelProvider::OpenRouter);
        assert_eq!(openrouter.context_window("acme/private"), None);
    }

    #[test]
    fn key_usage_parses_budgets_caps_and_unlimited_keys() {
        let unlimited = parse_key_usage(
            &json!({ "data": { "limit": null, "limit_remaining": null, "usage": 12.5 } }),
            100,
        );
        assert_eq!(unlimited.harness, HarnessKind::Codex);
        assert_eq!(unlimited.provider, ModelProvider::OpenRouter);
        assert!(unlimited.windows.is_empty());

        let all_time = parse_key_usage(
            &json!({ "data": { "limit": 100.0, "limit_remaining": 25.0, "limit_reset": null } }),
            100,
        );
        assert_eq!(all_time.windows.len(), 1);
        assert_eq!(all_time.windows[0].label, "Key");
        assert_eq!(all_time.windows[0].name, "Key limit");
        assert_eq!(all_time.windows[0].used_percent, 75);
        assert_eq!(all_time.windows[0].resets_at, None);

        for (reset, label, name) in [
            ("daily", "Day", "Daily key limit"),
            ("weekly", "Week", "Weekly key limit"),
            ("monthly", "Month", "Monthly key limit"),
        ] {
            let capped = parse_key_usage(
                &json!({ "data": { "limit": 20.0, "limit_remaining": 15.0, "limit_reset": reset } }),
                100,
            );
            assert_eq!(capped.windows[0].label, label);
            assert_eq!(capped.windows[0].name, name);
            assert_eq!(capped.windows[0].used_percent, 25);
            assert_eq!(capped.windows[0].resets_at, None);
        }

        // `effective_budget` wins over the key's own cap, shown once with its reset timestamp.
        let budgeted = parse_key_usage(
            &json!({
                "data": {
                    "limit": 100.0,
                    "limit_remaining": 90.0,
                    "limit_reset": "monthly",
                    "effective_budget": {
                        "limit_usd": 50.0,
                        "spend_usd": 32.5,
                        "remaining_usd": 17.5,
                        "reset_interval": "weekly",
                        "resets_at": "2026-12-31T00:00:00Z",
                        "scope": "member",
                    }
                }
            }),
            100,
        );
        assert_eq!(budgeted.windows.len(), 1);
        assert_eq!(budgeted.windows[0].label, "Week");
        assert_eq!(budgeted.windows[0].name, "Weekly key limit");
        assert_eq!(budgeted.windows[0].used_percent, 65);
        assert_eq!(budgeted.windows[0].resets_at, Some(1_798_675_200));

        // Missing `limit_remaining` falls back to matching `usage_*`; without any usage it omits.
        let fallback = parse_key_usage(
            &json!({ "data": { "limit": 10.0, "limit_reset": "daily", "usage_daily": 4.0 } }),
            100,
        );
        assert_eq!(fallback.windows[0].used_percent, 40);
        let no_usage = parse_key_usage(
            &json!({ "data": { "limit": 10.0, "limit_reset": "daily" } }),
            100,
        );
        assert!(no_usage.windows.is_empty());

        // Zero cap with nothing remaining counts as full.
        let zero = parse_key_usage(
            &json!({ "data": { "limit": 0.0, "limit_remaining": 0.0 } }),
            100,
        );
        assert_eq!(zero.windows[0].used_percent, 100);
    }

    #[test]
    fn only_listed_models_run() {
        let openrouter = OpenRouter::new(&config("https://eu.openrouter.ai/api/v1"), "k").unwrap();
        for (openrouter, model, runs) in [
            (&openrouter, DEEPSEEK, true),
            (&openrouter, "gpt-6-luna", true),
            (&openrouter, "gone/model", false),
            (&OpenRouter::default(), DEEPSEEK, false),
        ] {
            assert_eq!(openrouter.check(model).is_ok(), runs, "{model}");
            // Never `None` for OpenRouter's, which would mean OpenAI's client.
            assert_eq!(openrouter.client(model).is_some(), serves(model), "{model}");
        }
    }

    /// The path, lowercased headers, and body of each request.
    type Sent = Arc<Mutex<Vec<(String, HashMap<String, String>, Value)>>>;

    /// A server that replies "ok" to Responses and Anthropic Messages requests.
    fn stand_in(sent: Sent) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut headers, mut length) = (Vec::new(), HashMap::new(), 0);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    let line = line.trim().to_owned();
                    if let Some((name, value)) = line.split_once(':') {
                        let key = name.trim().to_ascii_lowercase();
                        let val = value.trim().to_owned();
                        if key == "content-length" {
                            length = val.parse().unwrap();
                        }
                        headers.insert(key, val);
                    }
                    head.push(line);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let path = head[0].split(' ').nth(1).unwrap().to_owned();
                let body = serde_json::from_slice(&body).unwrap_or_default();
                let is_messages = path.ends_with("/messages");
                sent.lock().unwrap().push((path, headers, body));
                let events: String = if is_messages {
                    [
                        (
                            "message_start",
                            json!({
                                "type": "message_start",
                                "message": {
                                    "id": "msg_1",
                                    "type": "message",
                                    "role": "assistant",
                                    "model": "anthropic/claude-opus-5.6",
                                    "content": [],
                                    "stop_reason": null,
                                    "usage": { "input_tokens": 10, "output_tokens": 1 }
                                }
                            }),
                        ),
                        (
                            "content_block_start",
                            json!({
                                "type": "content_block_start",
                                "index": 0,
                                "content_block": { "type": "text", "text": "" }
                            }),
                        ),
                        (
                            "content_block_delta",
                            json!({
                                "type": "content_block_delta",
                                "index": 0,
                                "delta": { "type": "text_delta", "text": "ok" }
                            }),
                        ),
                        (
                            "content_block_stop",
                            json!({ "type": "content_block_stop", "index": 0 }),
                        ),
                        (
                            "message_delta",
                            json!({
                                "type": "message_delta",
                                "delta": { "stop_reason": "end_turn" },
                                "usage": { "output_tokens": 2 }
                            }),
                        ),
                        ("message_stop", json!({ "type": "message_stop" })),
                    ]
                    .iter()
                    .map(|(kind, event)| format!("event: {kind}\ndata: {event}\n\n"))
                    .collect()
                } else {
                    let item = json!({ "type": "message", "id": "msg_1", "role": "assistant",
                        "status": "completed",
                        "content": [{ "type": "output_text", "text": "ok", "annotations": [] }] });
                    [
                        json!({ "type": "response.created",
                            "response": { "id": "resp_1", "status": "in_progress" } }),
                        json!({ "type": "response.output_item.done", "output_index": 0, "item": item }),
                        json!({ "type": "response.completed", "response": {
                            "id": "resp_1", "status": "completed", "output": [item],
                            "usage": { "input_tokens": 10, "output_tokens": 2, "total_tokens": 12 } } }),
                    ]
                    .iter()
                    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
                    .collect()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{events}",
                    events.len()
                );
            }
        });
        url
    }

    #[test]
    fn a_thread_moves_from_openai_to_openrouter_with_its_history_and_filters() {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        exec.block_on(async {
            let dir =
                std::env::temp_dir().join(format!("armada-openrouter-{}", armada_proto::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            let sent = Sent::default();
            let url = stand_in(Arc::clone(&sent));
            let openai = OpenAi::builder(OpenAiAuth::api_key("sk-test"))
                .api_base_url(format!("{url}/openai"))
                .transport(ResponsesTransport::Https)
                .build()
                .unwrap();
            let openrouter = OpenRouter::new(&config(&format!("{url}/openrouter")), "k").unwrap();
            let claude = ClaudeClient::with_api_key("http://127.0.0.1:0", "sk-test");
            let (codex, _) =
                crate::agents::harnesses(openai, claude, &openrouter, &"In Armada.".into());
            let gate_store = gates::home_gates(&dir).await.unwrap();
            let (store, logs) =
                gates::gate_sessions(gate_store, Arc::new(gates::ClaudeExtract::new(Vec::new())));
            let runtime = Nanocode::builder()
                .workspace(&dir)
                .openai(codex)
                .without_cua()
                .runner_management(false)
                .durability(nanocode::session_store(store).unwrap())
                .gate_turns(Arc::clone(logs.facts()))
                .build_async()
                .await
                .unwrap();
            async fn ask(agent: &Agent, text: &str) {
                let turn = agent.prompt(PromptRequest::new(text)).await.unwrap();
                turn.result().await.unwrap();
            }

            let spawn = runtime.spawn().backend::<Codex>();
            let (agent, _events) = spawn.model(Model::Luna).build().await.unwrap();
            ask(&agent, "first prompt").await;
            let deepseek = model_selection(HarnessKind::Codex, DEEPSEEK).unwrap();
            // Codex can't change a session's model, so the thread gets a new agent.
            assert!(agent.set_harness_model(deepseek.clone()).await.is_err());
            let (moved, _events) = runtime
                .switch(&agent, deepseek, Some(Thinking::Max))
                .await
                .unwrap();
            ask(&moved, "second prompt").await;

            let sent = sent.lock().unwrap().clone();
            let (path, _, body) = &sent[0];
            assert!(path.starts_with("/openai/"), "{path}");
            assert_eq!(body.get("provider"), None);
            let (path, _, body) = sent.last().unwrap();
            assert_eq!(path, "/openrouter/responses");
            assert_eq!(body["model"], DEEPSEEK);
            assert_eq!(body["reasoning"]["effort"], "max");
            assert_eq!(
                body["provider"],
                json!({ "only": ["acme-eu"], "allow_fallbacks": false })
            );
            let input = body["input"].to_string();
            assert!(input.contains("first prompt") && input.contains("second prompt"));
            runtime.shutdown().await.unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn frontier_openrouter_models_including_claude_send_valid_requests() {
        const NEON: &str = "google/gemini-4-neon";
        const OPUS: &str = "anthropic/claude-opus-5.6";
        const ASTRA: &str = "openai/gpt-6.3-astra";
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        exec.block_on(async {
            let dir = std::env::temp_dir()
                .join(format!("armada-openrouter-frontier-{}", armada_proto::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            let sent = Sent::default();
            let url = stand_in(Arc::clone(&sent));
            let openai = OpenAi::builder(OpenAiAuth::api_key("sk-test"))
                .api_base_url(format!("{url}/openai"))
                .transport(ResponsesTransport::Https)
                .build()
                .unwrap();
            let cfg = json!({
                "base_url": format!("{url}/openrouter"),
                "models": [
                    { "id": NEON },
                    { "id": OPUS, "provider": { "only": ["google-vertex"], "allow_fallbacks": false } },
                    { "id": ASTRA },
                ],
            })
            .to_string();
            let openrouter = OpenRouter::new(&cfg, "or-secret").unwrap();
            let claude = ClaudeClient::with_api_key("http://127.0.0.1:0", "sk-test");
            let (codex, _) =
                crate::agents::harnesses(openai, claude, &openrouter, &"In Armada.".into());
            let gate_store = gates::home_gates(&dir).await.unwrap();
            let (store, logs) = gates::gate_sessions(
                gate_store,
                Arc::new(gates::ClaudeExtract::new(Vec::new())),
            );
            let runtime = Nanocode::builder()
                .workspace(&dir)
                .openai(codex)
                .without_cua()
                .runner_management(false)
                .durability(nanocode::session_store(store).unwrap())
                .gate_turns(Arc::clone(logs.facts()))
                .build_async()
                .await
                .unwrap();

            for (id, effort) in [
                (NEON, Thinking::Xhigh),
                (OPUS, Thinking::Max),
                (ASTRA, Thinking::High),
            ] {
                let model = model_selection(HarnessKind::Codex, id)
                    .unwrap()
                    .as_codex()
                    .unwrap();
                let (agent, _events) = runtime
                    .spawn()
                    .backend::<Codex>()
                    .model(model)
                    .thinking(effort)
                    .build()
                    .await
                    .unwrap();
                let turn = agent.prompt(PromptRequest::new("hello")).await.unwrap();
                turn.result().await.unwrap();
            }

            let sent = sent.lock().unwrap().clone();
            assert_eq!(sent.len(), 3);

            // Gemini 4 Neon via Responses API.
            assert_eq!(sent[0].0, "/openrouter/responses");
            assert_eq!(sent[0].1.get("authorization").map(String::as_str), Some("Bearer or-secret"));
            assert_eq!(sent[0].2["model"], NEON);
            assert_eq!(sent[0].2["reasoning"]["effort"], "xhigh");

            // Claude Opus 5.6 via OpenRouter's Anthropic Messages endpoint, adapted cleanly.
            assert_eq!(sent[1].0, "/openrouter/messages");
            assert_eq!(sent[1].1.get("authorization").map(String::as_str), Some("Bearer or-secret"));
            assert_eq!(sent[1].1.get("x-api-key"), None);
            assert_eq!(sent[1].1.get("anthropic-beta"), None);
            assert_eq!(sent[1].2["model"], OPUS);
            assert_eq!(sent[1].2.get("context_management"), None);
            assert_eq!(sent[1].2["output_config"]["effort"], "max");
            assert_eq!(
                sent[1].2["provider"],
                json!({ "only": ["google-vertex"], "allow_fallbacks": false })
            );

            // GPT-6.3 Astra via Responses API.
            assert_eq!(sent[2].0, "/openrouter/responses");
            assert_eq!(sent[2].1.get("authorization").map(String::as_str), Some("Bearer or-secret"));
            assert_eq!(sent[2].2["model"], ASTRA);
            assert_eq!(sent[2].2["reasoning"]["effort"], "high");

            runtime.shutdown().await.unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
