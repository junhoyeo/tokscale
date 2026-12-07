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
        anyhow::bail!(rejected_credential_error(credentials, status));
    }
    if !status.is_success() {
        anyhow::bail!("Factory billing limits request failed (HTTP {status})");
    }
    response
        .json::<Value>()
        .await
        .context("Factory billing limits returned invalid JSON")
}

/// Names which credential Factory rejected (env var name or the legacy
/// `~/.factory/auth.json` path) with a remediation hint, following the Devin
/// provider. `FactoryCredentials.source` is a label, never the secret itself.
fn rejected_credential_error(
    credentials: &FactoryCredentials,
    status: reqwest::StatusCode,
) -> String {
    format!(
        "Factory rejected the credential from {} (HTTP {status}); refresh FACTORY_API_KEY or FACTORY_BEARER_TOKEN, or remove a stale ~/.factory/auth.json fallback",
        credentials.source
    )
}

fn parse_limits(limits: &Value, credential_source: &str) -> Result<UsageOutput> {
    let metrics = limits
        .get("limits")
        .map(metrics_from_limits)
        .unwrap_or_default();
    if metrics.is_empty() {
        anyhow::bail!("Factory returned no active subscription rate-limit windows");
    }
    Ok(UsageOutput {
        provider: "Factory".to_string(),
        account: None,
        credential_source: Some(credential_source.to_string()),
        plan: limits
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

pub fn fetch() -> Result<UsageOutput> {
    let credentials = credentials()
        .context("No Factory credential found. Set FACTORY_API_KEY or FACTORY_BEARER_TOKEN.")?;
    let runtime = tokio::runtime::Runtime::new()?;
    let body = runtime.block_on(fetch_limits(&credentials))?;
    parse_limits(&body, credentials.source)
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

    #[test]
    fn rejected_credential_error_names_source_and_remediation_without_secrets() {
        let credentials = FactoryCredentials {
            token: "factory_synthetic_secret_token".to_string(),
            source: "~/.factory/auth.json",
        };
        let message = rejected_credential_error(&credentials, reqwest::StatusCode::UNAUTHORIZED);
        assert!(
            message.contains("~/.factory/auth.json"),
            "names the source: {message}"
        );
        assert!(
            message.contains("refresh"),
            "includes remediation: {message}"
        );
        assert!(
            !message.contains("factory_synthetic_secret_token"),
            "must not echo the token: {message}"
        );
    }

    #[test]
    fn empty_limits_are_reported_as_no_active_windows() {
        let body = serde_json::json!({"limits": {}, "hasActiveSubscription": true});
        let error = parse_limits(&body, "FACTORY_API_KEY").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("no active subscription rate-limit windows"));
    }

    #[test]
    fn missing_limits_object_is_treated_as_empty() {
        let body = serde_json::json!({"hasActiveSubscription": false});
        assert!(parse_limits(&body, "FACTORY_API_KEY").is_err());
    }

    #[test]
    fn parse_limits_names_the_credential_source() {
        let body = serde_json::json!({
            "hasActiveSubscription": true,
            "limits": {"standard": {"weekly": {"usedPercent": 22, "windowEnd": "2026-12-10T08:00:00Z"}}}
        });
        let output = parse_limits(&body, "FACTORY_BEARER_TOKEN").unwrap();
        assert_eq!(
            output.credential_source.as_deref(),
            Some("FACTORY_BEARER_TOKEN")
        );
        assert_eq!(output.plan.as_deref(), Some("Paid subscription"));
        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "Standard Weekly");
    }

    /// Process-global env restore for the credential-resolution tests, mirroring
    /// the Devin usage tests.
    struct EnvVarGuard {
        vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self {
                vars: vec![(key, previous)],
            }
        }

        fn set_path(key: &'static str, value: &std::path::Path) -> Self {
            Self::set(key, &value.to_string_lossy())
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::remove_var(key);
            }
            Self {
                vars: vec![(key, previous)],
            }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            unsafe {
                for (key, previous) in self.vars.drain(..).rev() {
                    match previous {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    fn write_legacy_auth_json(home: &std::path::Path, token: &str) {
        let factory_dir = home.join(".factory");
        std::fs::create_dir_all(&factory_dir).unwrap();
        // Legacy Droid writes a snake_case `access_token` (verified against a
        // real ~/.factory/auth.json), not camelCase.
        std::fs::write(
            factory_dir.join("auth.json"),
            format!(r#"{{"access_token":"{token}"}}"#),
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn api_key_env_takes_precedence_over_bearer_and_legacy_auth() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::set("FACTORY_API_KEY", "api_key_synthetic");
        let _bearer = EnvVarGuard::set("FACTORY_BEARER_TOKEN", "bearer_synthetic");

        let credentials = credentials().unwrap();
        assert_eq!(credentials.token, "api_key_synthetic");
        assert_eq!(credentials.source, "FACTORY_API_KEY");
    }

    #[test]
    #[serial_test::serial]
    fn bearer_token_env_takes_precedence_over_legacy_auth() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::remove("FACTORY_API_KEY");
        let _bearer = EnvVarGuard::set("FACTORY_BEARER_TOKEN", "bearer_synthetic");

        let credentials = credentials().unwrap();
        assert_eq!(credentials.token, "bearer_synthetic");
        assert_eq!(credentials.source, "FACTORY_BEARER_TOKEN");
    }

    #[test]
    #[serial_test::serial]
    fn legacy_auth_json_is_used_without_env_vars() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::remove("FACTORY_API_KEY");
        let _bearer = EnvVarGuard::remove("FACTORY_BEARER_TOKEN");

        let credentials = credentials().unwrap();
        assert_eq!(credentials.token, "legacy_synthetic");
        assert_eq!(credentials.source, "~/.factory/auth.json");
    }

    #[test]
    #[serial_test::serial]
    fn blank_env_values_fall_through_to_legacy_auth() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::set("FACTORY_API_KEY", "   ");
        let _bearer = EnvVarGuard::set("FACTORY_BEARER_TOKEN", "");

        let credentials = credentials().unwrap();
        assert_eq!(credentials.token, "legacy_synthetic");
        assert_eq!(credentials.source, "~/.factory/auth.json");
    }
}
