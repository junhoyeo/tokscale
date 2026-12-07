//! Factory subscription quota card.
//!
//! Factory's organization API exposes the same rate-limit windows as its web
//! dashboard. The response is a percentage of each token allowance rather than
//! raw token totals, so it belongs in subscription usage and never enters
//! token-history aggregation.

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

use super::{UsageMetric, UsageOutput};

const LIMITS_URL: &str = "https://api.factory.ai/api/billing/limits";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
struct FactoryCredentials {
    token: String,
    source: &'static str,
}

#[derive(Debug, Deserialize)]
struct LegacyAuth {
    access_token: Option<String>,
}

fn factory_home() -> Option<PathBuf> {
    crate::paths::home_dir().map(|home| home.join(".factory"))
}

fn env_credential() -> Option<FactoryCredentials> {
    for (name, source) in [
        ("FACTORY_API_KEY", "FACTORY_API_KEY"),
        ("FACTORY_BEARER_TOKEN", "FACTORY_BEARER_TOKEN"),
    ] {
        if let Some(token) = std::env::var(name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            return Some(FactoryCredentials { token, source });
        }
    }
    None
}

fn legacy_auth_credential() -> Option<FactoryCredentials> {
    let path = factory_home()?.join("auth.json");
    let content = std::fs::read_to_string(path).ok()?;
    let auth: LegacyAuth = serde_json::from_str(&content).ok()?;
    auth.access_token
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .map(|token| FactoryCredentials {
            token,
            source: "~/.factory/auth.json",
        })
}

fn credentials() -> Option<FactoryCredentials> {
    env_credential().or_else(legacy_auth_credential)
}

pub fn has_credentials() -> bool {
    credentials().is_some()
}

fn clamp_finite_percent(percent: f64) -> Option<f64> {
    percent.is_finite().then_some(percent.clamp(0.0, 100.0))
}

fn window_metric(prefix: &str, label: &str, window: Option<&Value>) -> Option<UsageMetric> {
    let window = window?;
    let used_percent = window
        .get("usedPercent")?
        .as_f64()
        .and_then(clamp_finite_percent)?;
    let unlimited = window.get("unlimited").and_then(Value::as_bool) == Some(true);
    let remaining_percent = if unlimited {
        100.0
    } else {
        100.0 - used_percent
    };
    Some(UsageMetric {
        label: format!("{prefix} {label}"),
        used_percent: if unlimited { 0.0 } else { used_percent },
        remaining_percent,
        remaining_label: unlimited.then(|| "Unlimited".to_string()),
        resets_at: window
            .get("windowEnd")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn metrics_from_limits(limits: &Value) -> Vec<UsageMetric> {
    let mut metrics = Vec::new();
    for (key, prefix) in [("standard", "Standard"), ("core", "Core")] {
        let group = limits.get(key);
        for (window, label) in [
            ("fiveHour", "5h"),
            ("weekly", "Weekly"),
            ("monthly", "Monthly"),
        ] {
            if let Some(metric) =
                window_metric(prefix, label, group.and_then(|group| group.get(window)))
            {
                metrics.push(metric);
            }
        }
    }
    metrics
}

async fn fetch_limits(credentials: &FactoryCredentials) -> Result<Value> {
    let client = tokscale_core::http::client_builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("failed to build Factory HTTP client")?;
    let response = client
        .get(LIMITS_URL)
        .bearer_auth(&credentials.token)
        .header("Accept", "application/json")
        .send()
        .await
        .context("Factory billing limits request failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        anyhow::bail!("Factory billing limits rejected the credential (HTTP {status})");
    }
    if !status.is_success() {
        anyhow::bail!("Factory billing limits request failed (HTTP {status})");
    }
    response
        .json::<Value>()
        .await
        .context("Factory billing limits returned invalid JSON")
}

pub fn fetch() -> Result<UsageOutput> {
    let credentials = credentials()
        .context("No Factory credential found. Set FACTORY_API_KEY or FACTORY_BEARER_TOKEN.")?;
    let runtime = tokio::runtime::Runtime::new()?;
    let body = runtime.block_on(fetch_limits(&credentials))?;
    let metrics = body
        .get("limits")
        .map(metrics_from_limits)
        .unwrap_or_default();
    if metrics.is_empty() {
        anyhow::bail!("Factory returned no active subscription rate-limit windows");
    }
    Ok(UsageOutput {
        provider: "Factory".to_string(),
        account: None,
        credential_source: Some(credentials.source.to_string()),
        plan: body
            .get("hasActiveSubscription")
            .and_then(Value::as_bool)
            .and_then(|active| active.then(|| "Paid subscription".to_string())),
        email: None,
        metrics,
        reset_credits: None,
        credit_status: None,
        spend_control: None,
        freshness: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_factory_rate_limit_windows() {
        let limits = serde_json::json!({
            "standard": {
                "fiveHour": {"usedPercent": 3, "windowEnd": "2026-12-06T08:00:00Z", "secondsRemaining": 60},
                "weekly": {"usedPercent": 22, "windowEnd": "2026-12-10T08:00:00Z", "secondsRemaining": 60},
                "monthly": {"usedPercent": 11, "windowEnd": "2027-01-01T08:00:00Z", "secondsRemaining": 60}
            },
            "core": {
                "weekly": {"usedPercent": 0, "windowEnd": null, "secondsRemaining": null, "unlimited": true}
            }
        });
        let metrics = metrics_from_limits(&limits);
        assert_eq!(metrics.len(), 4);
        assert_eq!(metrics[0].label, "Standard 5h");
        assert_eq!(metrics[0].used_percent, 3.0);
        assert_eq!(metrics[1].remaining_percent, 78.0);
        assert_eq!(metrics[3].label, "Core Weekly");
        assert_eq!(metrics[3].remaining_label.as_deref(), Some("Unlimited"));
    }
    #[test]
    fn rejects_non_finite_used_percent() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(clamp_finite_percent(value), None);
        }
    }
}
