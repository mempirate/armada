//! Subscription usage limits: how much of each harness's rolling allowance (Claude's 5-hour
//! and weekly limits, ChatGPT's Codex windows) is used, read with the same logins Nanocode
//! runs turns with. Only subscriptions report limits; API keys have none, so a harness
//! without a subscription login simply has no usage to show.

use std::time::Duration;

use jarvis_proto::{HarnessKind, UsageLimits, UsageWindow, unix_now};
use nanocode::ClaudeClient;
use nanocode::claude::ClaudeAuthProvider as _;
use nanocode::claude::subscription::ClaudeSubscription;
use nanocode::codex::OpenAiAuth;
use serde_json::Value;

/// The harnesses whose subscriptions report usage limits.
pub(crate) const HARNESSES: [HarnessKind; 2] = [HarnessKind::Claude, HarnessKind::Codex];

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const TIMEOUT: Duration = Duration::from_secs(20);

/// Whether `harness` has usage limits to fetch.
pub(crate) fn tracked(harness: HarnessKind) -> bool {
    HARNESSES.contains(&harness)
}

/// Fetches `harness`'s current usage limits from its provider.
pub(crate) async fn fetch(harness: HarnessKind) -> Result<UsageLimits, String> {
    match harness {
        HarnessKind::Claude => fetch_claude().await,
        HarnessKind::Codex => fetch_codex().await,
        other => Err(format!("{} has no usage limits", other.label())),
    }
}

async fn fetch_claude() -> Result<UsageLimits, String> {
    let subscription =
        ClaudeSubscription::home().map_err(|err| format!("no Claude login: {err}"))?;
    // The login's bearer token and OAuth beta header, refreshed if it's about to expire.
    let headers = subscription
        .headers()
        .await
        .map_err(|err| err.to_string())?;
    let http = ClaudeClient::http_client();
    let body = get(http.get(CLAUDE_USAGE_URL).headers(headers)).await?;
    Ok(parse_claude(&body, unix_now()))
}

async fn fetch_codex() -> Result<UsageLimits, String> {
    let auth = OpenAiAuth::chatgpt()
        .snapshot()
        .await
        .map_err(|err| format!("no ChatGPT login: {err}"))?;
    let mut request = ClaudeClient::http_client()
        .get(CODEX_USAGE_URL)
        .header("authorization", format!("Bearer {}", auth.bearer()));
    if let Some(account) = auth.account_id() {
        request = request.header("chatgpt-account-id", account);
    }
    let body = get(request).await?;
    Ok(parse_codex(&body, unix_now()))
}

/// Sends `request` and reads its JSON body, failing on any non-2xx status.
async fn get(request: nanocode_http::RequestBuilder) -> Result<Value, String> {
    let response = request
        .header("accept", "application/json")
        .timeout(TIMEOUT)
        .send()
        .await
        .map(nanocode_http::decode_response)
        .map_err(|err| err.without_url().to_string())?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| err.without_url().to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    serde_json::from_str(&text).map_err(|err| format!("unreadable usage reply: {err}"))
}

/// Claude's `/api/oauth/usage` reply: a utilization and reset time per limit window.
fn parse_claude(body: &Value, now: u64) -> UsageLimits {
    const WINDOWS: [(&str, &str, &str); 4] = [
        ("five_hour", "5h", "5-hour limit"),
        ("seven_day", "Week", "Weekly limit"),
        ("seven_day_opus", "Opus", "Weekly Opus limit"),
        ("seven_day_sonnet", "Sonnet", "Weekly Sonnet limit"),
    ];
    let windows = WINDOWS
        .iter()
        .filter_map(|&(field, label, name)| {
            let window = body.get(field).filter(|w| w.is_object())?;
            let used = window.get("utilization").and_then(Value::as_f64)?;
            let locked = window.get("locked_reason").is_some_and(|r| !r.is_null());
            let resets_at = window
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(|at| at.parse::<jiff::Timestamp>().ok())
                .and_then(|at| u64::try_from(at.as_second()).ok());
            Some(UsageWindow {
                label: label.into(),
                name: name.into(),
                used_percent: if locked { 100 } else { percent(used) },
                resets_at,
            })
        })
        .collect();
    UsageLimits {
        harness: HarnessKind::Claude,
        plan: None,
        windows,
        fetched_at: now,
    }
}

/// ChatGPT's `/wham/usage` reply: a primary (5-hour) and secondary (weekly) window.
fn parse_codex(body: &Value, now: u64) -> UsageLimits {
    let limits = body.get("rate_limit").unwrap_or(body);
    let blocked = limits.get("allowed").and_then(Value::as_bool) == Some(false)
        || limits.get("limit_reached").and_then(Value::as_bool) == Some(true);
    let mut windows: Vec<(u64, UsageWindow)> = ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|field| {
            let window = limits.get(field).filter(|w| w.is_object())?;
            let used = window.get("used_percent").and_then(Value::as_f64)?;
            let length = window
                .get("limit_window_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let resets_at = window.get("reset_at").and_then(Value::as_u64).or_else(|| {
                let after = window.get("reset_after_seconds").and_then(Value::as_u64)?;
                Some(now + after)
            });
            let (label, name) = window_names(length);
            Some((
                length,
                UsageWindow {
                    label,
                    name,
                    used_percent: percent(used),
                    resets_at,
                },
            ))
        })
        .collect();
    windows.sort_by_key(|(length, _)| *length);
    let mut windows: Vec<UsageWindow> = windows.into_iter().map(|(_, w)| w).collect();
    // Blocked without a full window (e.g. spend controls): show the tightest one as full.
    if blocked
        && !windows.iter().any(UsageWindow::is_exhausted)
        && let Some(tightest) = windows.iter_mut().max_by_key(|w| w.used_percent)
    {
        tightest.used_percent = 100;
    }
    UsageLimits {
        harness: HarnessKind::Codex,
        plan: body
            .get("plan_type")
            .and_then(Value::as_str)
            .filter(|plan| !plan.is_empty())
            .map(str::to_owned),
        windows,
        fetched_at: now,
    }
}

/// A window's short label and name from its length in seconds.
fn window_names(seconds: u64) -> (String, String) {
    const HOUR: u64 = 3_600;
    const DAY: u64 = 24 * HOUR;
    match seconds {
        s if s == 7 * DAY => ("Week".into(), "Weekly limit".into()),
        s if s >= DAY && s % DAY == 0 => {
            (format!("{}d", s / DAY), format!("{}-day limit", s / DAY))
        }
        s if s >= HOUR => (format!("{}h", s / HOUR), format!("{}-hour limit", s / HOUR)),
        _ => ("Limit".into(), "Usage limit".into()),
    }
}

fn percent(used: f64) -> u8 {
    if used.is_finite() {
        used.round().clamp(0.0, 100.0) as u8
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_windows_come_from_the_oauth_usage_reply() {
        let body = json!({
            "five_hour": {"utilization": 8.6, "resets_at": "2026-12-19T23:20:00+00:00", "locked_reason": null},
            "seven_day": {"utilization": 1.0, "resets_at": "2026-12-26T20:00:00+00:00"},
            "seven_day_opus": null,
            "seven_day_sonnet": {"utilization": 100.0, "resets_at": null, "locked_reason": "limit"},
        });
        let usage = parse_claude(&body, 1);
        assert_eq!(usage.harness, HarnessKind::Claude);
        let windows: Vec<_> = usage
            .windows
            .iter()
            .map(|w| (w.label.as_str(), w.used_percent, w.resets_at))
            .collect();
        assert_eq!(
            windows,
            [
                ("5h", 9, Some(1_797_722_400)),
                ("Week", 1, Some(1_798_315_200)),
                ("Sonnet", 100, None),
            ]
        );
        assert_eq!(usage.tightest().map(|w| w.label.as_str()), Some("Sonnet"));
    }

    #[test]
    fn codex_windows_come_from_the_wham_usage_reply() {
        let body = json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "secondary_window": {"used_percent": 23, "limit_window_seconds": 604800, "reset_after_seconds": 389156, "reset_at": 1798100980},
                "primary_window": {"used_percent": 0, "limit_window_seconds": 18000, "reset_after_seconds": 18000},
            },
        });
        let usage = parse_codex(&body, 1_000);
        assert_eq!(usage.plan.as_deref(), Some("plus"));
        let windows: Vec<_> = usage
            .windows
            .iter()
            .map(|w| {
                (
                    w.label.as_str(),
                    w.name.as_str(),
                    w.used_percent,
                    w.resets_at,
                )
            })
            .collect();
        assert_eq!(
            windows,
            [
                ("5h", "5-hour limit", 0, Some(19_000)),
                ("Week", "Weekly limit", 23, Some(1_798_100_980)),
            ]
        );

        let blocked = json!({"rate_limit": {"allowed": false, "primary_window": {"used_percent": 40, "limit_window_seconds": 18000}}});
        assert_eq!(parse_codex(&blocked, 0).windows[0].used_percent, 100);
    }
}
