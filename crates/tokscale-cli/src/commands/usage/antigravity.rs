//! Antigravity subscription quota.
//!
//! Tokscale reads Antigravity quota exclusively through the official
//! Antigravity CLI (`agy -p "/usage" --output-format json`). It does not read
//! Antigravity credential files, call Google Code Assist directly with saved
//! OAuth tokens, or call internal language server RPC endpoints.
//!
//! Antigravity meters quota **per model group** — Gemini models share one
//! weekly and one five-hour limit, Claude and GPT models share another — so
//! this provider emits one [`UsageOutput`] per group and names the group in
//! the account label. That reuses the existing multi-output path (the same one
//! Codex uses for multiple accounts) and renders as
//! `Antigravity (Gemini Models)`, rather than flattening every bucket into one
//! list where no row can be attributed to a group.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::io::AsyncReadExt;

use super::{UsageAccount, UsageMetric, UsageOutput};

const PROVIDER: &str = "Antigravity";
/// `agy` is the only quota source, and a run that times out hides Antigravity
/// until [`AGY_RETRY_INTERVAL`] passes. A healthy run was measured at up to
/// 12.8 s (#1921), so allow the same 30 s the HTTP providers get.
const AGY_QUOTA_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a failed `agy` quota run is reused instead of spawning `agy` again.
/// Matches the TUI's remote-stats retry interval.
const AGY_RETRY_INTERVAL: Duration = Duration::from_secs(300);
/// Byte ceiling for one `agy` quota response.
///
/// A real summary is a handful of bucket objects well under a kilobyte; 1 MiB
/// leaves room for new fields while keeping the worst case bounded.
const MAX_QUOTA_BODY_BYTES: usize = 1024 * 1024;

// ── Wire format ──

#[derive(Deserialize)]
struct AgyUsageOutput {
    status: String,
    command: AgyUsageCommand,
}

#[derive(Deserialize)]
struct AgyUsageCommand {
    name: String,
    data: QuotaSummary,
}

#[derive(Debug, Deserialize)]
struct QuotaSummary {
    #[serde(default)]
    groups: Vec<QuotaGroup>,
}

#[derive(Debug, Deserialize)]
struct QuotaGroup {
    #[serde(rename = "displayName", alias = "name", default)]
    display_name: String,
    #[serde(default)]
    buckets: Vec<QuotaBucket>,
}

#[derive(Debug, Deserialize)]
struct QuotaBucket {
    #[serde(rename = "displayName", alias = "name", default)]
    display_name: String,
    /// `"weekly"` or `"5h"`.
    #[serde(default)]
    window: Option<String>,
    /// Fraction **remaining**, 0.0 to 1.0 — not the fraction used.
    #[serde(rename = "remainingFraction", alias = "remaining_fraction", default)]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime", alias = "reset_time", default)]
    reset_time: Option<String>,
}

impl QuotaBucket {
    fn remaining(&self) -> Option<f64> {
        self.remaining_fraction
            .filter(|fraction| fraction.is_finite())
    }
}

// ── Provider interface ──

/// Admits the provider only when the official Antigravity CLI (`agy`) is on `PATH`.
pub fn has_credentials() -> bool {
    agy_executable().is_some()
}

pub fn fetch_all() -> Result<Vec<UsageOutput>> {
    let Some(agy) = agy_executable() else {
        anyhow::bail!(
            "Antigravity CLI (agy) not found on PATH; install it from https://antigravity.google/ and sign in with `agy`"
        );
    };

    off_caller_runtime(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;

        rt.block_on(async {
            let summary = fetch_cli_quota_with_backoff(&agy).await?;

            if summary.groups.is_empty() {
                anyhow::bail!("Antigravity is not signed in; run `agy` to sign in and try again");
            }

            Ok(summary.groups.into_iter().map(output_for_group).collect())
        })
    })
    .unwrap_or_else(|_| Err(anyhow::anyhow!("Antigravity usage worker thread panicked")))
}

fn agy_executable() -> Option<PathBuf> {
    agy_executable_in(&std::env::var_os("PATH")?)
}

fn agy_executable_in(path: &std::ffi::OsStr) -> Option<PathBuf> {
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|path| {
            let Ok(metadata) = path.metadata() else {
                return false;
            };
            if !metadata.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                true
            }
        })
}

type AgyFailures =
    std::sync::Mutex<std::collections::HashMap<PathBuf, (std::time::Instant, String)>>;

/// The last failed `agy` quota run per executable. With `agy` on PATH but no
/// signed-in session, every refresh would otherwise spawn it again.
fn agy_failures() -> &'static AgyFailures {
    static FAILURES: std::sync::OnceLock<AgyFailures> = std::sync::OnceLock::new();
    FAILURES.get_or_init(Default::default)
}

/// Run `agy` for quota unless it failed within [`AGY_RETRY_INTERVAL`], in
/// which case that failure is reported again without spawning it.
async fn fetch_cli_quota_with_backoff(agy: &Path) -> Result<QuotaSummary> {
    let recent_failure = agy_failures()
        .lock()
        .ok()
        .and_then(|failures| failures.get(agy).cloned())
        .filter(|(at, _)| at.elapsed() < AGY_RETRY_INTERVAL);
    if let Some((_, message)) = recent_failure {
        anyhow::bail!(message);
    }

    let result = fetch_cli_quota(agy, AGY_QUOTA_TIMEOUT).await;
    if let Ok(mut failures) = agy_failures().lock() {
        match &result {
            Ok(_) => failures.remove(agy),
            Err(error) => failures.insert(
                agy.to_path_buf(),
                (std::time::Instant::now(), format!("{error:#}")),
            ),
        };
    }
    result
}

async fn fetch_cli_quota(agy: &Path, timeout: Duration) -> Result<QuotaSummary> {
    let log_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut cmd = tokio::process::Command::new(agy);
    cmd.args([
        "-p",
        "/usage",
        "--output-format",
        "json",
        "--log-file",
        log_sink,
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .context("could not start agy for Antigravity quota")?;

    let output = tokio::time::timeout(timeout, async {
        let stdout = child.stdout.take().context("agy stdout is unavailable")?;
        let mut output = Vec::new();
        stdout
            .take(MAX_QUOTA_BODY_BYTES as u64 + 1)
            .read_to_end(&mut output)
            .await
            .context("could not read agy quota output")?;
        anyhow::ensure!(
            output.len() <= MAX_QUOTA_BODY_BYTES,
            "agy quota output is too large"
        );
        let status = child.wait().await.context("could not wait for agy")?;
        anyhow::ensure!(
            status.success(),
            "agy quota command failed ({status}); run `agy` to sign in"
        );
        Ok::<_, anyhow::Error>(output)
    })
    .await
    .context("agy quota command timed out")??;

    let payload: AgyUsageOutput =
        serde_json::from_slice(&output).context("could not parse agy quota JSON")?;
    anyhow::ensure!(
        payload.status == "SUCCESS" && payload.command.name == "usage",
        "agy did not return a successful quota response"
    );
    Ok(payload.command.data)
}

/// Run `work` on a dedicated OS thread, off whatever runtime the caller is on.
///
/// [`fetch_all`] drives its own current-thread runtime, and `block_on` panics
/// with "Cannot start a runtime from within a runtime" when the calling thread
/// already has a Tokio runtime context entered (#1264). A fresh OS thread never
/// carries a runtime context, and the scope joins before returning so the entry
/// point stays synchronous.
fn off_caller_runtime<T: Send>(work: impl FnOnce() -> T + Send) -> std::thread::Result<T> {
    std::thread::scope(|scope| scope.spawn(work).join())
}

fn output_for_group(group: QuotaGroup) -> UsageOutput {
    let name = group.display_name;
    UsageOutput {
        freshness: None,
        provider: PROVIDER.to_string(),
        // The "account" slot carries the model group. Antigravity has a single
        // account but several independently metered groups, and this is the
        // field the renderer already appends in parentheses.
        account: Some(UsageAccount {
            id: slug(&name),
            label: Some(name),
            is_active: true,
        }),
        credential_source: None,
        plan: None,
        email: None,
        metrics: group.buckets.into_iter().filter_map(metric).collect(),
        reset_credits: None,
        credit_status: None,
        spend_control: None,
    }
}

/// Stable identifier for a group, derived from its display name.
fn slug(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// Build a metric for one bucket, or `None` when the CLI did not say how much
/// is left.
///
/// Defaulting a missing `remainingFraction` to zero renders as "100% used" --
/// a full-exhaustion warning invented out of an absent field. Version skew or a
/// partial response is exactly when that would fire, so a bucket that cannot
/// state its own remainder is dropped instead of being reported as spent. A
/// group whose buckets all drop shows no rows rather than a false alarm.
fn metric(bucket: QuotaBucket) -> Option<UsageMetric> {
    // The wire format reports what is **left**; `UsageMetric` leads with what
    // has been used. Getting this backwards turns "7% left" into "7% used",
    // which is the most dangerous way to be wrong about a quota.
    let remaining = bucket.remaining()?.clamp(0.0, 1.0) * 100.0;

    Some(UsageMetric {
        // `displayName` reads "Weekly Limit Remaining", which is too long for a
        // card once the group name is also shown; `window` is the short form.
        label: bucket
            .window
            .filter(|w| !w.is_empty())
            .unwrap_or(bucket.display_name),
        used_percent: 100.0 - remaining,
        remaining_percent: remaining,
        // One decimal keeps "100.0% left" inside the light-mode column.
        remaining_label: Some(format!("{remaining:.1}% left")),
        resets_at: bucket.reset_time,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::usage::test_server::spawn_server;
    use crate::commands::usage::{usage_providers, Fetch};
    use serial_test::serial;
    use tempfile::TempDir;

    /// Scoped environment variable override that restores on `Drop`.
    struct EnvGuard {
        saved: Vec<(String, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn capture(keys: &[&'static str]) -> Self {
            Self {
                saved: keys
                    .iter()
                    .map(|key| ((*key).to_string(), std::env::var_os(key)))
                    .collect(),
            }
        }

        fn set(&mut self, key: &str, value: impl AsRef<std::ffi::OsStr>) {
            std::env::set_var(key, value);
        }

        fn remove(&mut self, key: &str) {
            std::env::remove_var(key);
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..) {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn run<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(future)
    }

    /// Remove any `PATH` directory containing an `agy` executable while keeping
    /// standard system tools available.
    fn without_agy_on_path() -> EnvGuard {
        let mut env = EnvGuard::capture(&["PATH"]);
        let filtered = std::env::var_os("PATH")
            .map(|path| {
                let name = if cfg!(windows) { "agy.exe" } else { "agy" };
                std::env::join_paths(
                    std::env::split_paths(&path).filter(|dir| !dir.join(name).is_file()),
                )
                .unwrap_or_default()
            })
            .unwrap_or_default();
        env.set("PATH", filtered);
        env
    }

    #[cfg(unix)]
    fn stub_agy(directory: &TempDir, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.path().join("agy");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[cfg(unix)]
    fn prepend_to_path(env: &mut EnvGuard, dir: &Path) {
        let mut paths = vec![dir.to_path_buf()];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        env.set("PATH", std::env::join_paths(paths).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn agy_executable_skips_non_executable_path_entries() {
        use std::os::unix::fs::PermissionsExt;

        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        let non_executable = stub_agy(&first, "exit 0");
        std::fs::set_permissions(&non_executable, std::fs::Permissions::from_mode(0o600)).unwrap();
        let executable = stub_agy(&second, "exit 0");

        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(agy_executable_in(&path), Some(executable));
        let path = std::env::join_paths([first.path()]).unwrap();
        assert_eq!(agy_executable_in(&path), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_quota_preserves_fraction_and_reset() {
        let directory = TempDir::new().unwrap();
        let agy = stub_agy(
            &directory,
            r#"
test "$*" = "-p /usage --output-format json --log-file /dev/null" || exit 2
cat <<'JSON'
{
  "status": "SUCCESS",
  "response": "Gemini Models\tFive Hour Limit Remaining\t100%",
  "command": {
    "name": "usage",
    "data": {"groups": [
      {"name": "Gemini Models", "buckets": [
        {"name": "Five Hour Limit Remaining", "window": "5h",
         "remaining_fraction": 0.9961, "reset_time": "2026-11-01T12:00:00Z"}
      ]},
      {"name": "Claude and GPT models", "buckets": [
        {"name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 1}
      ]}
    ]}
  }
}
JSON"#,
        );
        let summary = fetch_cli_quota_with_backoff(&agy).await.unwrap();
        let outputs: Vec<_> = summary.groups.into_iter().map(output_for_group).collect();
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].display_name(), "Antigravity (Gemini Models)");
        let metric = &outputs[0].metrics[0];
        assert_eq!(metric.label, "5h");
        assert!((metric.remaining_percent - 99.61).abs() < 1e-6);
        assert_eq!(metric.remaining_label.as_deref(), Some("99.6% left"));
        assert_eq!(metric.resets_at.as_deref(), Some("2026-11-01T12:00:00Z"));
        let full = &outputs[1].metrics[0];
        assert_eq!(full.remaining_percent, 100.0);
        // The widest label still fits the light-mode column untruncated.
        assert_eq!(full.remaining_label.as_deref(), Some("100.0% left"));
        assert!(
            full.remaining_label.as_ref().unwrap().len()
                <= crate::commands::usage::METRIC_REMAINING_WIDTH
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_quota_rejects_failed_or_unstructured_output() {
        let directory = TempDir::new().unwrap();
        let agy = stub_agy(&directory, "exit 3");
        let error = fetch_cli_quota(&agy, AGY_QUOTA_TIMEOUT).await.unwrap_err();
        assert!(error.to_string().contains("agy quota command failed"));
        assert!(error.to_string().contains("sign in"));

        let agy = stub_agy(&directory, "printf 'Weekly Limit Remaining 100%%'");
        let error = fetch_cli_quota(&agy, AGY_QUOTA_TIMEOUT).await.unwrap_err();
        assert_eq!(error.to_string(), "could not parse agy quota JSON");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_agy_quota_probe_is_not_retried_until_the_interval_passes() {
        let directory = TempDir::new().unwrap();
        let runs = directory.path().join("runs");
        let agy = stub_agy(
            &directory,
            &format!("echo run >> '{}'\nexit 3", runs.display()),
        );
        let run_count = || {
            std::fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count()
        };

        for _ in 0..3 {
            let error = fetch_cli_quota_with_backoff(&agy).await.unwrap_err();
            assert!(error.to_string().contains("agy quota command failed"));
        }
        assert_eq!(
            run_count(),
            1,
            "a refresh inside the interval must not spawn agy"
        );

        let expired = std::time::Instant::now()
            .checked_sub(AGY_RETRY_INTERVAL + Duration::from_secs(1))
            .unwrap();
        agy_failures()
            .lock()
            .unwrap()
            .get_mut(&agy)
            .expect("the failure is recorded for this agy")
            .0 = expired;
        let _ = fetch_cli_quota_with_backoff(&agy).await.unwrap_err();
        assert_eq!(
            run_count(),
            2,
            "agy is asked again once the interval has passed"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_quota_times_out() {
        let directory = TempDir::new().unwrap();
        let agy = stub_agy(&directory, "exec sleep 60");
        let error = fetch_cli_quota(&agy, Duration::from_millis(100))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "agy quota command timed out");
    }

    #[test]
    fn remaining_fraction_becomes_used_percent() {
        let m = metric(QuotaBucket {
            display_name: "Weekly Limit Remaining".to_string(),
            window: Some("weekly".to_string()),
            remaining_fraction: Some(0.414_529_86),
            reset_time: Some("2026-08-29T03:58:44Z".to_string()),
        })
        .expect("a bucket that states its remainder yields a metric");

        assert_eq!(m.label, "weekly");
        assert!((m.remaining_percent - 41.452_986).abs() < 1e-6);
        assert!((m.used_percent - 58.547_014).abs() < 1e-6);
    }

    #[test]
    fn bucket_without_a_window_falls_back_to_its_display_name() {
        let m = metric(QuotaBucket {
            display_name: "Weekly Limit Remaining".to_string(),
            window: None,
            remaining_fraction: Some(1.0),
            reset_time: None,
        })
        .expect("a bucket that states its remainder yields a metric");
        assert_eq!(m.label, "Weekly Limit Remaining");
    }

    #[test]
    fn out_of_range_fractions_are_clamped() {
        for fraction in [-1.0, 0.0, 1.0, 4.2] {
            let m = metric(QuotaBucket {
                display_name: "x".to_string(),
                window: None,
                remaining_fraction: Some(fraction),
                reset_time: None,
            })
            .expect("a finite fraction yields a metric");
            assert!((0.0..=100.0).contains(&m.remaining_percent));
            assert!((0.0..=100.0).contains(&m.used_percent));
        }
    }

    #[test]
    fn a_bucket_without_a_usable_remainder_is_dropped_not_reported_as_spent() {
        for fraction in [
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
        ] {
            let dropped = metric(QuotaBucket {
                display_name: "Weekly Limit Remaining".to_string(),
                window: Some("weekly".to_string()),
                remaining_fraction: fraction,
                reset_time: None,
            });
            assert!(
                dropped.is_none(),
                "remaining_fraction={fraction:?} must not render as a quota row"
            );
        }
    }

    #[test]
    fn a_group_keeps_its_readable_buckets_when_one_is_unusable() {
        let output = output_for_group(QuotaGroup {
            display_name: "Gemini Models".to_string(),
            buckets: vec![
                QuotaBucket {
                    display_name: "Weekly".to_string(),
                    window: Some("weekly".to_string()),
                    remaining_fraction: None,
                    reset_time: None,
                },
                QuotaBucket {
                    display_name: "Five Hour".to_string(),
                    window: Some("5h".to_string()),
                    remaining_fraction: Some(0.25),
                    reset_time: None,
                },
            ],
        });

        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "5h");
        assert!((output.metrics[0].used_percent - 75.0).abs() < 1e-6);
    }

    #[test]
    fn group_slugs_are_stable_and_url_safe() {
        assert_eq!(slug("Gemini Models"), "gemini-models");
        assert_eq!(slug("Claude and GPT models"), "claude-and-gpt-models");
        assert_eq!(slug("  spaced  "), "spaced");
    }

    /// Regression for #1264: both provider entry points work when called inside
    /// an already-entered Tokio runtime context.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn entry_points_tolerate_an_entered_tokio_runtime_context() {
        let directory = TempDir::new().unwrap();
        stub_agy(
            &directory,
            r#"cat <<'JSON'
{
  "status": "SUCCESS",
  "command": {
    "name": "usage",
    "data": {"groups": [
      {"displayName": "Fixture Models", "buckets": [
        {"window": "5h", "remainingFraction": 0.5}
      ]}
    ]}
  }
}
JSON"#,
        );
        let mut env = EnvGuard::capture(&["PATH"]);
        prepend_to_path(&mut env, directory.path());

        run(async {
            assert!(
                off_caller_runtime(|| tokio::runtime::Handle::try_current().is_err())
                    .expect("the worker must not panic"),
                "the work must run off the caller's runtime"
            );
            assert!(has_credentials());
            let outputs = fetch_all().unwrap();
            assert_eq!(outputs.len(), 1);
            assert_eq!(
                outputs[0].account.as_ref().unwrap().label.as_deref(),
                Some("Fixture Models")
            );
        });
    }

    /// Regression for #1900: Antigravity quota only uses `agy` and never falls
    /// back to local language server RPC or saved OAuth tokens.
    #[test]
    #[serial]
    fn quota_only_uses_agy_and_ignores_rpc_and_saved_token() {
        let (base, seen) = spawn_server(|_path, _calls| {
            (
                200,
                r#"{"response":{"groups":[{"displayName":"RPC Models","buckets":[{"window":"5h","remainingFraction":0.5}]}]}}"#
                    .to_string(),
            )
        });
        let port = base
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap();
        let home = TempDir::new().unwrap();
        let app_data = home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&app_data).unwrap();
        std::fs::write(
            app_data.join("cli.log"),
            format!("I0827 15:07:44 server.go:607] Language server listening on random port at {port} for HTTP\n"),
        )
        .unwrap();
        let expiry = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        std::fs::write(
            app_data.join("token.json"),
            format!(r#"{{"token":{{"access_token":"saved-token","expiry":"{expiry}"}}}}"#),
        )
        .unwrap();

        let _path = without_agy_on_path();
        let mut env = EnvGuard::capture(&[
            "HOME",
            "USERPROFILE",
            "ANTIGRAVITY_APP_DATA_DIR",
            "ANTIGRAVITY_LS_ADDRESS",
            "ANTIGRAVITY_LS_PORT",
            "ANTIGRAVITY_CSRF_TOKEN",
        ]);
        env.set("HOME", home.path());
        env.set("USERPROFILE", home.path());
        env.set("ANTIGRAVITY_APP_DATA_DIR", &app_data);
        env.set("ANTIGRAVITY_LS_ADDRESS", format!("127.0.0.1:{port}"));
        env.set("ANTIGRAVITY_LS_PORT", port.to_string());
        env.remove("ANTIGRAVITY_CSRF_TOKEN");

        let (_, _, registered_has_credentials, _) = usage_providers(Fetch::Multi(fetch_all))
            .into_iter()
            .find(|(_, provider, _, _)| *provider == PROVIDER)
            .expect("Antigravity is a registered usage provider");
        assert!(
            !registered_has_credentials(),
            "has_credentials must be false when agy is not on PATH"
        );

        let err = fetch_all().unwrap_err();
        assert!(
            err.to_string().contains("agy") && err.to_string().contains("install"),
            "missing agy error should guide installation and sign-in: {err}"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            0,
            "local language server RPC must not be called"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn fetch_all_reports_sign_in_guidance_when_agy_returns_no_groups() {
        let directory = TempDir::new().unwrap();
        stub_agy(
            &directory,
            r#"cat <<'JSON'
{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}
JSON"#,
        );
        let mut env = EnvGuard::capture(&["PATH"]);
        prepend_to_path(&mut env, directory.path());

        let err = fetch_all().unwrap_err();
        assert!(
            err.to_string().contains("not signed in") && err.to_string().contains("agy"),
            "empty groups should guide signing in with agy: {err}"
        );
    }
}
