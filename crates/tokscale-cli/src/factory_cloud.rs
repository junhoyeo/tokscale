//! Factory Cloud usage integration.
//!
//! `tokscale factory-cloud sync` reads Factory's Analytics API and stores daily
//! per-model rows under `factory-cloud-cache/`. Only raw BYOK token fields become
//! token history; Factory Standard Credits and managed-inference usage do not.

use anyhow::{Context, Result};
use chrono::{Duration, NaiveDate};
use colored::Colorize;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tokscale_core::sessions::factory_cloud::{credentials_identity, FactoryCloudCredentials};

const API_BASE: &str = "https://api.factory.ai/api/v1/analytics/tokens";
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const FACTORY_API_KEY_ENV: &str = "FACTORY_API_KEY";
const REFRESH_WINDOW_DAYS: i64 = 89;
/// `--full` fetches the whole available history: the /tokens endpoint puts no
/// cap on the date range (docs.factory.com/api-reference/analytics), so start
/// before any possible organization existed and let the API return what it
/// has.
const FULL_SYNC_START_DATE: &str = "2015-01-01";
pub const AUTO_SYNC_FRESHNESS: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FactoryCloudUsageCache {
    version: i32,
    synced_at: String,
    /// Fingerprint of the API key whose team produced `items`.
    identity: Option<String>,
    #[serde(default)]
    user_ids: Vec<String>,
    #[serde(default)]
    billing_strategy: Option<String>,
    items: Vec<Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncFactoryCloudResult {
    pub synced: bool,
    pub rows: usize,
    pub token_rows: usize,
    pub billing_strategy: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FactoryCloudStatus {
    cache_dir: String,
    credentials_path: String,
    usage_path: String,
    has_credentials: bool,
    credentials_source: Option<&'static str>,
    user_ids: Vec<String>,
    has_cache: bool,
    cache_eligible: Option<bool>,
    synced_at: Option<String>,
    rows: usize,
    token_rows: usize,
    billing_strategy: Option<String>,
    diagnostics: Vec<String>,
}

pub fn get_factory_cloud_cache_dir() -> PathBuf {
    crate::paths::get_config_dir().join("factory-cloud-cache")
}

fn credentials_path() -> PathBuf {
    get_factory_cloud_cache_dir().join("credentials.json")
}

fn usage_path() -> PathBuf {
    get_factory_cloud_cache_dir().join("usage.json")
}

fn ensure_cache_dir() -> Result<()> {
    let dir = get_factory_cloud_cache_dir();
    if !dir.exists() {
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn write_secret_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    ensure_cache_dir()?;
    let json = serde_json::to_vec_pretty(value)?;
    crate::commands::usage::helpers::atomic_write_secret(path, &json)?;
    Ok(())
}

fn lock_usage_cache() -> Result<fs::File> {
    ensure_cache_dir()?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(get_factory_cloud_cache_dir().join("usage.lock"))
        .context("Failed to open Factory Cloud cache lock")?;
    lock.lock_exclusive()
        .context("Failed to lock Factory Cloud cache")?;
    Ok(lock)
}

/// After a failed sync, reports skip the automatic refresh for this long so
/// a failing endpoint does not add a 30-second stall to every report.
const SYNC_RETRY_COOLDOWN_MINUTES: i64 = 30;

fn sync_failure_marker_path() -> PathBuf {
    get_factory_cloud_cache_dir().join("sync-failed-at")
}

fn record_sync_failure(now: chrono::DateTime<chrono::Utc>, identity: &str) {
    if ensure_cache_dir().is_ok() {
        let _ = fs::write(
            sync_failure_marker_path(),
            format!("{identity}\n{}", now.to_rfc3339()),
        );
    }
}

fn clear_sync_failure() {
    let _ = fs::remove_file(sync_failure_marker_path());
}

/// `Some` while the last failure recorded BY THIS CREDENTIAL is inside the
/// retry cooldown; a marker from another API key must not block a new key.
fn recent_sync_failure(now: chrono::DateTime<chrono::Utc>, identity: &str) -> Option<String> {
    let content = fs::read_to_string(sync_failure_marker_path()).ok()?;
    let (marker_identity, timestamp) = content.split_once('\n')?;
    if marker_identity.trim() != identity {
        return None;
    }
    let failure = chrono::DateTime::parse_from_rfc3339(timestamp.trim()).ok()?;
    let elapsed = now.signed_duration_since(failure);
    (elapsed < chrono::Duration::minutes(SYNC_RETRY_COOLDOWN_MINUTES)).then(|| failure.to_rfc3339())
}

fn env_api_key() -> Option<String> {
    std::env::var(FACTORY_API_KEY_ENV)
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

fn load_credentials() -> Option<(FactoryCloudCredentials, &'static str)> {
    tokscale_core::sessions::factory_cloud::load_credentials(&get_factory_cloud_cache_dir())
}

pub fn has_credentials() -> bool {
    load_credentials().is_some()
}

pub fn has_usage_cache() -> bool {
    usage_path().is_file()
}

pub fn has_reportable_usage_cache() -> bool {
    has_usage_cache()
        && tokscale_core::sessions::factory_cloud::usage_cache_is_eligible(&usage_path())
}

fn load_usage_cache() -> Option<FactoryCloudUsageCache> {
    let content = fs::read_to_string(usage_path()).ok()?;
    serde_json::from_str(&content).ok()
}

fn usage_cache_age() -> Option<std::time::Duration> {
    fs::metadata(usage_path())
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
}

fn cache_is_current(
    cache_identity: Option<&str>,
    age: Option<std::time::Duration>,
    credentials: &FactoryCloudCredentials,
) -> bool {
    cache_identity == Some(credentials_identity(credentials).as_str())
        && age.is_some_and(|age| age < AUTO_SYNC_FRESHNESS)
}

fn http_client() -> Result<reqwest::Client> {
    tokscale_core::http::client_builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("Failed to build Factory Cloud HTTP client")
}

fn row_token_count(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|count| count.is_finite())
                .map(|count| count.round() as i64)
        })
        .map(|count| count.max(0))
}

/// Raw-token total for a row under Factory's documented grouped schema:
/// input_tokens/output_tokens must both be present (BYOK usage); cache
/// fields are unreported on those rows and count as zero. `None` when the
/// row is credits-only or lacks a raw field.
fn row_token_total(row: &Value) -> Option<i64> {
    // Mirror row_to_message: a row only imports with a valid date and a
    // non-empty group_key, so the summary never counts rows the parser drops.
    row_date(row)?;
    let model = row.get("group_key")?.as_str()?.trim();
    if model.is_empty() {
        return None;
    }
    let input = row.get("input_tokens").and_then(row_token_count)?;
    let output = row.get("output_tokens").and_then(row_token_count)?;
    let cache_read = row
        .get("cache_read_tokens")
        .and_then(row_token_count)
        .unwrap_or(0);
    let cache_write = row
        .get("cache_write_tokens")
        .and_then(row_token_count)
        .unwrap_or(0);
    Some(
        input
            .saturating_add(output)
            .saturating_add(cache_read)
            .saturating_add(cache_write),
    )
}

fn cache_token_rows(items: &[Value]) -> usize {
    items
        .iter()
        .filter(|row| row_token_total(row).is_some_and(|total| total > 0))
        .count()
}

async fn fetch_rows(
    client: &reqwest::Client,
    api_key: &str,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<Value>> {
    let response = client
        .get(API_BASE)
        .bearer_auth(api_key)
        .header("Accept", "application/json")
        .query(&[
            ("startDate", start.to_string()),
            ("endDate", end.to_string()),
            ("group_by", "model".to_string()),
        ])
        .send()
        .await
        .context("Factory Cloud token analytics request failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        anyhow::bail!(
            "Factory Cloud rejected the API key, or the caller is not an Enterprise Manager/Owner with Analytics access ({status})"
        );
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        anyhow::bail!("Factory Cloud Analytics API rate limit exceeded; retry later");
    }
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(300).collect();
        anyhow::bail!("Factory Cloud Analytics API returned {status}: {snippet}");
    }
    let page = response
        .json::<Value>()
        .await
        .context("Factory Cloud Analytics API returned invalid JSON")?;
    let rows = page
        .get("data")
        .and_then(Value::as_array)
        .context("Factory Cloud token analytics response has no `data` array")?;
    Ok(rows.clone())
}

fn row_date(row: &Value) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(row.get("date")?.as_str()?.trim(), "%Y-%m-%d").ok()
}

fn row_key(row: &Value) -> Option<String> {
    let date = row.get("date")?.as_str()?;
    let model = row.get("group_key").and_then(Value::as_str).unwrap_or("");
    serde_json::to_string(&(date, model)).ok()
}

fn merge_rows(previous: &[Value], mut fresh: Vec<Value>, refresh_start: NaiveDate) -> Vec<Value> {
    let mut merged: Vec<Value> = previous
        .iter()
        .filter(|row| row_date(row).is_some_and(|date| date < refresh_start))
        .cloned()
        .collect();
    merged.append(&mut fresh);
    let mut by_key = HashMap::new();
    for row in merged {
        if let Some(key) = row_key(&row) {
            by_key.insert(key, row);
        }
    }
    let mut rows: Vec<Value> = by_key.into_values().collect();
    rows.sort_by_key(row_key);
    rows
}

/// Start date for a sync: the rolling refresh window for incremental syncs,
/// or a fixed pre-Factory date for `--full` (the API caps neither).
fn sync_window_start(full: bool, end: NaiveDate) -> NaiveDate {
    if full {
        NaiveDate::parse_from_str(FULL_SYNC_START_DATE, "%Y-%m-%d")
            .expect("FULL_SYNC_START_DATE is a valid date")
    } else {
        end - Duration::days(REFRESH_WINDOW_DAYS)
    }
}

async fn fetch_usage(
    credentials: &FactoryCloudCredentials,
    full: bool,
) -> Result<(FactoryCloudUsageCache, NaiveDate)> {
    let client = http_client()?;
    let end = chrono::Utc::now().date_naive();
    let identity = credentials_identity(credentials);
    let start = sync_window_start(full, end);
    let fresh = fetch_rows(&client, &credentials.api_key, start, end).await?;
    let billing_strategy = Some("byok_only".to_string());
    Ok((
        FactoryCloudUsageCache {
            version: 1,
            synced_at: chrono::Utc::now().to_rfc3339(),
            identity: Some(identity),
            user_ids: credentials.user_ids.clone(),
            billing_strategy,
            items: fresh,
        },
        start,
    ))
}

pub async fn sync_factory_cloud_cache(full: bool) -> SyncFactoryCloudResult {
    let Some((credentials, _)) = load_credentials() else {
        return SyncFactoryCloudResult {
            synced: false,
            rows: 0,
            token_rows: 0,
            billing_strategy: None,
            error: Some(
                "Not authenticated. Run `tokscale factory-cloud login` (or set FACTORY_API_KEY), then `tokscale factory-cloud sync`."
                    .to_string(),
            ),
        };
    };
    let identity = credentials_identity(&credentials);
    match fetch_usage(&credentials, full).await {
        Ok((mut cache, refresh_start)) => {
            let write_result = lock_usage_cache().and_then(|_lock| {
                let identity = cache.identity.clone();
                let previous = load_usage_cache()
                    .filter(|cache| cache.identity.as_deref() == identity.as_deref());
                cache.items = merge_rows(
                    &previous
                        .as_ref()
                        .map(|cache| cache.items.clone())
                        .unwrap_or_default(),
                    std::mem::take(&mut cache.items),
                    refresh_start,
                );
                write_secret_json(&usage_path(), &cache)
            });
            let rows = cache.items.len();
            let token_rows = cache_token_rows(&cache.items);
            let billing_strategy = cache.billing_strategy.clone();
            if let Err(error) = write_result {
                record_sync_failure(chrono::Utc::now(), &identity);
                return SyncFactoryCloudResult {
                    synced: false,
                    rows,
                    token_rows,
                    billing_strategy,
                    error: Some(format!("Failed to write Factory Cloud cache: {error}")),
                };
            }
            clear_sync_failure();
            SyncFactoryCloudResult {
                synced: true,
                rows,
                token_rows,
                billing_strategy,
                error: None,
            }
        }
        Err(error) => {
            record_sync_failure(chrono::Utc::now(), &identity);
            SyncFactoryCloudResult {
                synced: false,
                rows: 0,
                token_rows: 0,
                billing_strategy: None,
                error: Some(error.to_string()),
            }
        }
    }
}

pub fn sync_failure_warning(error: &str, had_cache: bool) -> String {
    if had_cache {
        format!("  Factory Cloud sync failed; using cached data: {error}")
    } else {
        format!("  Factory Cloud sync failed; Factory Cloud usage is not included: {error}")
    }
}

pub fn auto_sync_for_local_report() -> Option<String> {
    if tokscale_core::network::is_offline() || !has_credentials() {
        return None;
    }
    let (credentials, _) = load_credentials()?;
    let cache_identity =
        tokscale_core::sessions::factory_cloud::usage_cache_identity(&usage_path());
    if cache_is_current(cache_identity.as_deref(), usage_cache_age(), &credentials) {
        return None;
    }
    let identity = credentials_identity(&credentials);
    if recent_sync_failure(chrono::Utc::now(), &identity).is_some() {
        // A failure was recorded moments ago; reports proceed on cached data
        // instead of stalling on the failing endpoint. Explicit
        // `tokscale factory-cloud sync` still retries and clears the marker.
        return None;
    }
    let had_cache = has_reportable_usage_cache();
    let result = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime.block_on(sync_factory_cloud_cache(false)),
        Err(error) => SyncFactoryCloudResult {
            synced: false,
            rows: 0,
            token_rows: 0,
            billing_strategy: None,
            error: Some(format!(
                "Failed to initialize Factory Cloud sync runtime: {error}"
            )),
        },
    };
    if result.synced {
        return None;
    }
    let error = result.error.as_deref().unwrap_or("unknown error");
    Some(sync_failure_warning(error, had_cache))
}

pub fn run_factory_cloud_login() -> Result<()> {
    println!("\n  {}\n", "Factory Cloud - Login".cyan());
    // No CLI key argument on purpose: secret-valued args leak via shell
    // history and process listings. FACTORY_API_KEY or the hidden prompt only.
    let api_key = match env_api_key() {
        Some(key) => key,
        None => {
            println!(
                "{}",
                "  Create a Factory API key for an Enterprise organization where you are a Manager or Owner."
                    .bright_black()
            );
            print!("  Enter Factory API key: ");
            std::io::stdout().flush()?;
            rpassword::read_password().context("Failed to read Factory API key")?
        }
    };
    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        anyhow::bail!("Factory API key must not be empty");
    }

    let runtime = tokio::runtime::Runtime::new()?;
    let client = http_client()?;
    let today = chrono::Utc::now().date_naive();
    runtime.block_on(fetch_rows(&client, &api_key, today, today))?;

    println!(
        "{}",
        "  Factory raw tokens are BYOK-only. Managed-inference usage remains credits-only and is not imported; because the API has no session dimension, avoid counting the same BYOK usage through both `droid` and `factory-cloud`."
            .yellow()
    );
    let credentials = FactoryCloudCredentials {
        api_key,
        user_ids: Vec::new(),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    write_secret_json(&credentials_path(), &credentials)?;
    println!("{}", "  Factory API key saved.".green());
    println!(
        "{}",
        "  Run `tokscale factory-cloud sync` to cache usage (reports also refresh it automatically)."
            .bright_black()
    );
    Ok(())
}

pub fn run_factory_cloud_logout(purge_cache: bool) -> Result<()> {
    let credentials = credentials_path();
    if credentials.exists() {
        fs::remove_file(credentials)?;
    }
    if purge_cache {
        let usage = usage_path();
        if usage.exists() {
            fs::remove_file(usage)?;
        }
    }
    println!("{}", "  Factory Cloud credentials removed.".green());
    Ok(())
}

fn build_status() -> FactoryCloudStatus {
    let credentials = load_credentials();
    let cache = load_usage_cache();
    let cache_eligible = cache.as_ref().map(|cache| {
        tokscale_core::sessions::factory_cloud::cache_identity_is_eligible(
            cache.identity.as_deref(),
            credentials.as_ref().map(|(credentials, _)| credentials),
        )
    });
    let mut diagnostics = Vec::new();
    if credentials.is_none() {
        diagnostics.push("missing API key; run `tokscale factory-cloud login`".to_string());
    }
    match cache_eligible {
        None => diagnostics.push("missing usage cache; run `tokscale factory-cloud sync`".to_string()),
        Some(false) => diagnostics.push(
            "stored usage cache belongs to different credentials; run `tokscale factory-cloud sync` to replace it"
                .to_string(),
        ),
        Some(true) => {}
    }
    diagnostics.push(
        "raw token rows cover BYOK usage only; managed-inference Factory Standard Credits are not tokens"
            .to_string(),
    );
    diagnostics.push(
        "Factory Cloud rows are day/model aggregates without session ids; avoid counting the same BYOK usage through both `droid` and `factory-cloud`"
            .to_string(),
    );
    FactoryCloudStatus {
        cache_dir: get_factory_cloud_cache_dir().to_string_lossy().to_string(),
        credentials_path: credentials_path().to_string_lossy().to_string(),
        usage_path: usage_path().to_string_lossy().to_string(),
        has_credentials: credentials.is_some(),
        credentials_source: credentials.as_ref().map(|(_, source)| *source),
        user_ids: credentials
            .as_ref()
            .map(|(credentials, _)| credentials.user_ids.clone())
            .or_else(|| cache.as_ref().map(|cache| cache.user_ids.clone()))
            .unwrap_or_default(),
        has_cache: cache.is_some(),
        cache_eligible,
        synced_at: cache.as_ref().map(|cache| cache.synced_at.clone()),
        rows: cache.as_ref().map(|cache| cache.items.len()).unwrap_or(0),
        token_rows: cache
            .as_ref()
            .map(|cache| cache_token_rows(&cache.items))
            .unwrap_or(0),
        billing_strategy: cache.and_then(|cache| cache.billing_strategy),
        diagnostics,
    }
}

pub fn run_factory_cloud_status(json: bool) -> Result<()> {
    let status = build_status();
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    println!("\n  {}", "Factory Cloud usage".cyan());
    println!(
        "  {} {}",
        "API key:".bright_black(),
        match status.credentials_source {
            Some("env") => FACTORY_API_KEY_ENV.green(),
            Some(_) => status.credentials_path.green(),
            None => "missing".yellow(),
        }
    );
    if !status.user_ids.is_empty() {
        println!(
            "  {} {}",
            "Users:".bright_black(),
            status.user_ids.join(", ")
        );
    }
    println!(
        "  {} {}",
        "Cache:".bright_black(),
        match status.cache_eligible {
            Some(true) => status.usage_path.green(),
            Some(false) => format!(
                "{} (stored, unavailable for current credentials)",
                status.usage_path
            )
            .yellow(),
            None => status.usage_path.yellow(),
        }
    );
    if let Some(synced_at) = &status.synced_at {
        println!("  {} {}", "Last sync:".bright_black(), synced_at);
    }
    if let Some(strategy) = &status.billing_strategy {
        println!("  {} {}", "Token counts:".bright_black(), strategy);
    }
    println!("  {} {}", "Consumption rows:".bright_black(), status.rows);
    println!("  {} {}", "Token rows:".bright_black(), status.token_rows);
    for diagnostic in &status.diagnostics {
        println!("{}", format!("  Warning: {diagnostic}").yellow());
    }
    println!();
    Ok(())
}

pub fn run_factory_cloud_sync(json: bool, full: bool) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(sync_factory_cloud_cache(full));
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if result.synced {
        println!(
            "{}",
            format!(
                "  Factory Cloud: synced {} consumption rows ({} with exact tokens)",
                result.rows, result.token_rows
            )
            .green()
        );
    }
    if result.synced {
        return Ok(());
    }
    anyhow::bail!(
        "Factory Cloud sync failed: {}",
        result.error.as_deref().unwrap_or("unknown error")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvVarGuard {
        vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvVarGuard {
        fn set_path(key: &'static str, value: &std::path::Path) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value.to_string_lossy().as_ref());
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

    fn token_row(date: &str, model: &str, input: i64) -> Value {
        serde_json::json!({
            "date": date,
            "group_key": model,
            "input_tokens": input,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
            "output_tokens": 1
        })
    }

    #[test]
    #[serial_test::serial]
    fn sync_failure_marker_round_trips_and_expires() {
        let temp = tempfile::TempDir::new().unwrap();
        let _env = EnvVarGuard::set_path("TOKSCALE_CONFIG_DIR", temp.path());
        let now = chrono::Utc::now();

        assert!(recent_sync_failure(now, "identity_a").is_none());

        record_sync_failure(now, "identity_a");
        assert!(recent_sync_failure(now + chrono::Duration::minutes(5), "identity_a").is_some());
        // Cooldown elapsed: reports may retry.
        assert!(recent_sync_failure(now + chrono::Duration::minutes(31), "identity_a").is_none());

        clear_sync_failure();
        assert!(recent_sync_failure(now, "identity_a").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn failure_marker_is_scoped_to_the_recording_credential() {
        let temp = tempfile::TempDir::new().unwrap();
        let _env = EnvVarGuard::set_path("TOKSCALE_CONFIG_DIR", temp.path());
        let now = chrono::Utc::now();

        record_sync_failure(now, "identity_a");
        assert!(recent_sync_failure(now, "identity_a").is_some());
        // A different logged-in key must not inherit the old key's cooldown.
        assert!(recent_sync_failure(now, "identity_b").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn sync_failure_marker_ignores_garbage() {
        let temp = tempfile::TempDir::new().unwrap();
        let _env = EnvVarGuard::set_path("TOKSCALE_CONFIG_DIR", temp.path());
        std::fs::create_dir_all(get_factory_cloud_cache_dir()).unwrap();
        std::fs::write(sync_failure_marker_path(), "not a timestamp").unwrap();
        assert!(recent_sync_failure(chrono::Utc::now(), "identity_a").is_none());
    }

    #[test]
    fn full_sync_requests_the_whole_available_range() {
        // docs.factory.com/api-reference/analytics: /tokens startDate has "No
        // cap on the range", so --full must reach back past any fixed window
        // rather than only the last ~364 days.
        let today = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        let start = sync_window_start(true, today);
        assert!(
            (today - start).num_days() > 400,
            "--full must request more than a 364-day window, got {} days",
            (today - start).num_days()
        );
        let refresh = sync_window_start(false, today);
        assert_eq!((today - refresh).num_days(), REFRESH_WINDOW_DAYS);
    }

    #[test]
    fn full_refresh_merge_preserves_and_deduplicates_overlapping_rows() {
        let refresh_start = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let previous = vec![
            token_row("2025-12-31", "claude-opus-4-6", 10),
            token_row("2026-11-02", "claude-opus-4-6", 20),
        ];
        let fresh = vec![token_row("2026-11-02", "claude-opus-4-6", 30)];

        let merged = merge_rows(&previous, fresh, refresh_start);

        assert_eq!(merged.len(), 2);
        assert!(merged
            .iter()
            .any(|row| { row.get("date").and_then(Value::as_str) == Some("2025-12-31") }));
        let overlap = merged
            .iter()
            .find(|row| row.get("date").and_then(Value::as_str) == Some("2026-11-02"))
            .unwrap();
        assert_eq!(
            overlap.get("input_tokens").and_then(Value::as_i64),
            Some(30)
        );
    }

    #[test]
    fn incomplete_or_null_raw_token_rows_are_not_counted() {
        let complete = token_row("2026-11-14", "claude-opus-4-6", 1);
        assert_eq!(cache_token_rows(&[complete]), 1);

        for row in [
            serde_json::json!({
                "date":"2026-11-14","group_key":"claude-opus-4-6",
                "input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0
            }),
            serde_json::json!({
                "date":"2026-11-14","group_key":"claude-opus-4-6","billable_tokens":900000
            }),
        ] {
            assert_eq!(cache_token_rows(&[row]), 0);
        }
    }

    #[test]
    fn token_rows_summary_matches_the_parser_contract() {
        // row_to_message imports only rows with a valid date AND a non-empty
        // group_key; the sync summary must not count rows the parser rejects.
        let dimensionless = serde_json::json!({
            "date":"2026-11-02","input_tokens":2400000,"output_tokens":36000
        });
        let bad_date = serde_json::json!({
            "date":"not-a-date","group_key":"claude-opus-5-5",
            "input_tokens":5,"output_tokens":3
        });
        let documented = serde_json::json!({
            "date":"2026-11-02","group_key":"acme-gateway-model","billable_tokens":250000,
            "input_tokens":2400000,"output_tokens":36000
        });
        assert_eq!(cache_token_rows(&[dimensionless, bad_date, documented]), 1);
    }

    #[test]
    fn documented_grouped_rows_count_unreported_cache_as_zero() {
        // docs.factory.com/api-reference/analytics grouped example: cache
        // fields absent/null on BYOK rows.
        let documented = serde_json::json!({
            "date":"2026-11-02","group_key":"acme-gateway-model","billable_tokens":250000,
            "input_tokens":2400000,"output_tokens":36000
        });
        assert_eq!(cache_token_rows(&[documented]), 1);
    }
}
