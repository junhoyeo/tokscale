//! Factory Cloud usage, read from the cache `tokscale factory-cloud sync` writes.
//!
//! Factory's Analytics API exposes raw model tokens only for usage on
//! organization-owned provider keys (BYOK). Managed-inference usage is reported
//! as Factory Standard Credits, which are billing units rather than tokens, so
//! credit-only rows are retained in the cache but never converted into token
//! history. The API aggregates rows by UTC day and model rather than by session.

use super::UnifiedMessage;
use crate::{provider_identity::inferred_provider_from_model_delimited, TokenBreakdown};
use chrono::{NaiveDate, NaiveTime};
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer as _, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

pub const CLIENT_ID: &str = "factory-cloud";
const FACTORY_API_KEY_ENV: &str = "FACTORY_API_KEY";
const IDENTITY_SCAN_LIMIT: u64 = 64 * 1024;
const IDENTITY_READER_CAPACITY: usize = 4 * 1024;
const DAY_BUCKET_MIDPOINT_MS: i64 = 12 * 60 * 60 * 1000;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FactoryCloudCredentials {
    pub api_key: String,
    #[serde(default)]
    pub user_ids: Vec<String>,
    pub created_at: String,
}

impl std::fmt::Debug for FactoryCloudCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FactoryCloudCredentials")
            .field("api_key", &"[REDACTED]")
            .field("user_ids", &self.user_ids)
            .field("created_at", &self.created_at)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FactoryCloudUsageCache {
    #[serde(default)]
    items: Vec<FactoryCloudUsageRow>,
    #[serde(default)]
    subscription_items: Vec<FactoryCloudSubscriptionRow>,
}

/// Daily subscription consumption written from Factory's agent-effectiveness
/// usage endpoint. `billable_tokens` is the same metered unit the
/// subscription allowance is measured in — cache reads included at their
/// discounted billing weight — so it is deliberately smaller than raw model
/// tokens and must never be price-multiplied.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct FactoryCloudSubscriptionRow {
    date: Option<String>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    billable_tokens: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct FactoryCloudUsageRow {
    date: Option<String>,
    group_key: Option<String>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    input_tokens: Option<i64>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    cache_read_tokens: Option<i64>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    cache_write_tokens: Option<i64>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    output_tokens: Option<i64>,
}

fn lenient_optional_count<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Number(number) => number
            .as_i64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(|value| value.round() as i64)
            })
            .map(|count| count.max(0)),
        _ => None,
    })
}

pub fn load_credentials(cache_dir: &Path) -> Option<(FactoryCloudCredentials, &'static str)> {
    let saved = std::fs::read_to_string(cache_dir.join("credentials.json"))
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok());
    if let Some(credentials) = saved {
        return Some((credentials, "saved"));
    }
    std::env::var(FACTORY_API_KEY_ENV)
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .map(|api_key| {
            (
                FactoryCloudCredentials {
                    api_key,
                    user_ids: Vec::new(),
                    created_at: String::new(),
                },
                "env",
            )
        })
}

pub fn credentials_identity(credentials: &FactoryCloudCredentials) -> String {
    let mut user_ids = credentials.user_ids.clone();
    user_ids.sort();
    let mut hasher = Sha256::new();
    hasher.update(credentials.api_key.trim().as_bytes());
    for user_id in user_ids {
        hasher.update([0]);
        hasher.update(user_id.as_bytes());
    }
    let digest = hasher.finalize();
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct FactoryCloudUsageIdentityVisitor<'a> {
    identity: &'a mut Option<String>,
}

impl<'de> Visitor<'de> for FactoryCloudUsageIdentityVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Factory Cloud usage cache object with identity before items")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "identity" => {
                    *self.identity = map
                        .next_value::<Option<String>>()?
                        .filter(|identity| !identity.trim().is_empty());
                    return Err(serde::de::Error::custom("Factory Cloud identity captured"));
                }
                "items" => {
                    return Err(serde::de::Error::custom(
                        "Factory Cloud items reached before identity",
                    ));
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

fn usage_cache_identity_from_reader<R: Read>(reader: R) -> Option<String> {
    let limited = reader.take(IDENTITY_SCAN_LIMIT);
    let buffered = BufReader::with_capacity(IDENTITY_READER_CAPACITY, limited);
    let mut deserializer = serde_json::Deserializer::from_reader(buffered);
    let mut identity = None;
    let _ = deserializer.deserialize_map(FactoryCloudUsageIdentityVisitor {
        identity: &mut identity,
    });
    identity
}

pub fn usage_cache_identity(path: &Path) -> Option<String> {
    usage_cache_identity_from_reader(File::open(path).ok()?)
}

pub fn cache_identity_is_eligible(
    cache_identity: Option<&str>,
    credentials: Option<&FactoryCloudCredentials>,
) -> bool {
    credentials.is_none_or(|credentials| {
        cache_identity == Some(credentials_identity(credentials).as_str())
    })
}

/// Identity the CLI last resolved for the active Factory session, written to
/// `active-identity` next to the cache at the start of every report. The core
/// cannot decrypt auth.v2 itself, so this sidecar is the only way to learn
/// which user (and organization) is signed in right now.
fn active_identity_sidecar(cache_dir: &Path) -> Option<String> {
    let content = std::fs::read_to_string(cache_dir.join("active-identity")).ok()?;
    Some(content.trim().to_string())
}

pub fn usage_cache_is_eligible(path: &Path) -> bool {
    let Some(cache_dir) = path.parent() else {
        return false;
    };
    if let Some((credentials, _)) = load_credentials(cache_dir) {
        return cache_identity_is_eligible(usage_cache_identity(path).as_deref(), Some(&credentials));
    }
    // Session-scoped caches are written under a `user:` identity. Without an
    // analytics key the credentials comparison has nothing to check against,
    // so a cache synced by one Factory account would otherwise keep counting
    // after the user signs into a different account — or signs out entirely.
    // Only the CLI's active-identity sidecar can confirm the cache still
    // belongs to the session using this machine.
    let cache_identity = usage_cache_identity(path);
    if cache_identity.as_deref().is_some_and(|id| id.starts_with("user:")) {
        return match active_identity_sidecar(cache_dir) {
            Some(active) => !active.is_empty() && cache_identity.as_deref() == Some(active.as_str()),
            None => false,
        };
    }
    true
}

pub fn report_scope_identity(path: &Path) -> String {
    let active = path
        .parent()
        .and_then(load_credentials)
        .map(|(credentials, _)| credentials_identity(&credentials));
    let cached = usage_cache_identity(path);
    match active {
        Some(active) if cached.as_deref() == Some(active.as_str()) => {
            format!("active:{active}:eligible")
        }
        Some(active) => format!("active:{active}:ineligible"),
        None => match cached {
            Some(cached) => {
                let digest = Sha256::digest(cached.as_bytes());
                format!(
                    "retained:{:02x}{:02x}{:02x}{:02x}",
                    digest[0], digest[1], digest[2], digest[3]
                )
            }
            None => "retained:unscoped".to_string(),
        },
    }
}

pub fn parse_factory_cloud_file(path: &Path) -> Vec<UnifiedMessage> {
    if !usage_cache_is_eligible(path) {
        return Vec::new();
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(cache) = serde_json::from_str::<FactoryCloudUsageCache>(&content) else {
        return Vec::new();
    };
    cache
        .items
        .iter()
        .filter_map(row_to_message)
        .chain(
            cache
                .subscription_items
                .iter()
                .filter_map(subscription_row_to_message),
        )
        .collect()
}

fn row_to_message(row: &FactoryCloudUsageRow) -> Option<UnifiedMessage> {
    // Factory's documented group_by=model schema carries raw BYOK usage as
    // input_tokens/output_tokens; cache_read_tokens/cache_write_tokens are
    // absent or null on those rows (unreported usage, not known zero).
    // Tokscale's breakdown cannot represent "unreported", so they import as 0
    // and rows with neither raw field are treated as credits-only.
    let (input, output) = match (row.input_tokens, row.output_tokens) {
        (Some(input), Some(output)) => (input, output),
        _ => return None,
    };
    let cache_read = row.cache_read_tokens.unwrap_or(0);
    let cache_write = row.cache_write_tokens.unwrap_or(0);
    let breakdown = TokenBreakdown {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: 0,
        reasoning: 0,
    };
    if breakdown.total() <= 0 {
        return None;
    }

    let date = row.date.as_deref()?.trim();
    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let midnight = date.and_time(NaiveTime::MIN).and_utc().timestamp_millis();
    let timestamp = midnight + DAY_BUCKET_MIDPOINT_MS;

    let model = row
        .group_key
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())?;
    let provider = inferred_provider_from_model_delimited(model)
        .unwrap_or(CLIENT_ID)
        .to_string();
    let session_id = format!("factory-cloud-{date}-{model}");

    let mut message = UnifiedMessage::new(
        CLIENT_ID, model, provider, session_id, timestamp, breakdown, 0.0,
    );
    let interval_key =
        serde_json::to_string(&(date, model)).expect("Factory Cloud dedup tuple is serializable");
    message.dedup_key = Some(format!("factory-cloud:{interval_key}"));
    Some(message)
}

/// Model label for subscription rows. It matches no pricing entry on purpose:
/// billable tokens are already Factory's money-normalized metering, so a
/// cost lookup must never re-price them.
pub const SUBSCRIPTION_MODEL: &str = "factory-subscription";

fn subscription_row_to_message(row: &FactoryCloudSubscriptionRow) -> Option<UnifiedMessage> {
    let tokens = row.billable_tokens?;
    if tokens <= 0 {
        return None;
    }
    let date = row.date.as_deref()?.trim();
    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let midnight = date.and_time(NaiveTime::MIN).and_utc().timestamp_millis();
    let timestamp = midnight + DAY_BUCKET_MIDPOINT_MS;
    // There is no honest input/output split for a metered aggregate; input
    // carries the total so breakdown sums stay correct, and the row-level
    // documentation explains the unit.
    let breakdown = TokenBreakdown {
        input: tokens,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        cache_write_1h: 0,
        reasoning: 0,
    };
    let session_id = format!("factory-cloud-subscription-{date}");
    let mut message = UnifiedMessage::new(
        CLIENT_ID,
        SUBSCRIPTION_MODEL,
        CLIENT_ID,
        session_id,
        timestamp,
        breakdown,
        0.0,
    );
    let interval_key = serde_json::to_string(&("subscription", date))
        .expect("Factory Cloud subscription dedup tuple is serializable");
    message.dedup_key = Some(format!("factory-cloud:{interval_key}"));
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn parse_json(json: &str) -> Vec<UnifiedMessage> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(json.as_bytes()).unwrap();
        parse_factory_cloud_file(file.path())
    }

    #[test]
    fn subscription_rows_become_daily_messages() {
        let json = r#"{
            "version": 1, "syncedAt": "x", "identity": null, "items": [],
            "subscriptionItems": [
                {"date": "2026-12-06", "billable_tokens": 633297, "sessions": 3, "billing_events": 54}
            ]
        }"#;
        let messages = parse_json(json);
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(&*message.model_id, "factory-subscription");
        assert_eq!(message.tokens.input, 633297);
        assert_eq!(message.tokens.total(), 633297);
        assert_eq!(message.tokens.output, 0);
        assert_eq!(
            &*message.session_id,
            "factory-cloud-subscription-2026-12-06"
        );
        // Dedup keys must not collide with BYOK rows of the same day.
        assert!(message
            .dedup_key
            .as_deref()
            .is_some_and(|key| key.contains("subscription")));
    }

    #[test]
    fn subscription_rows_skip_zero_and_missing_counts() {
        let json = r#"{
            "version": 1, "syncedAt": "x", "identity": null, "items": [],
            "subscriptionItems": [
                {"date": "2026-12-06", "billable_tokens": 0},
                {"date": "2026-12-05"},
                {"date": "not-a-date", "billable_tokens": 100},
                {"date": "2026-12-04", "billable_tokens": 100}
            ]
        }"#;
        let messages = parse_json(json);
        assert_eq!(messages.len(), 1);
        assert_eq!(message_date(messages), 100);
    }

    fn message_date(messages: Vec<UnifiedMessage>) -> i64 {
        messages[0].tokens.input
    }

    #[test]
    fn subscription_and_byok_rows_coexist() {
        let json = r#"{
            "version": 1, "syncedAt": "x", "identity": null,
            "items": [
                {"date": "2026-12-06", "group_key": "claude-opus-4-5", "input_tokens": 10, "output_tokens": 5}
            ],
            "subscriptionItems": [
                {"date": "2026-12-06", "billable_tokens": 633297}
            ]
        }"#;
        let messages = parse_json(json);
        assert_eq!(messages.len(), 2);
        assert_ne!(messages[0].dedup_key, messages[1].dedup_key);
    }

    #[test]
    fn byok_rows_become_daily_model_messages() {
        let messages = parse_json(
            r#"{"version":1,"items":[{
                "date":"2026-11-14","group_key":"claude-opus-4-6","billable_tokens":900000,
                "input_tokens":100,"cache_read_tokens":700,"cache_write_tokens":80,"output_tokens":20
            }]}"#,
        );
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.client.as_ref(), CLIENT_ID);
        assert_eq!(
            message.session_id.as_ref(),
            "factory-cloud-2026-11-14-claude-opus-4-6"
        );
        assert_eq!(message.model_id.as_ref(), "claude-opus-4-6");
        assert_eq!(message.tokens.input, 100);
        assert_eq!(message.tokens.cache_read, 700);
        assert_eq!(message.tokens.cache_write, 80);
        assert_eq!(message.tokens.output, 20);
        assert!(message.dedup_key.is_some());
    }

    #[test]
    fn documented_grouped_rows_with_unreported_cache_fields_import() {
        // docs.factory.com/api-reference/analytics: group_by=model rows carry
        // group_key + billable_tokens + input_tokens/output_tokens when the
        // group has BYOK usage; cache_read_tokens/cache_write_tokens are not
        // part of the grouped schema. Such rows must import with cache
        // breakdowns at zero instead of being dropped as incomplete.
        let messages = parse_json(
            r#"{"items":[
                {"date":"2026-11-02","group_key":"claude-opus-5-5","billable_tokens":900000},
                {"date":"2026-11-02","group_key":"acme-gateway-model","billable_tokens":250000,
                 "input_tokens":2400000,"output_tokens":36000}
            ]}"#,
        );
        assert_eq!(messages.len(), 1, "documented BYOK row must not be dropped");
        assert_eq!(messages[0].model_id.as_ref(), "acme-gateway-model");
        assert_eq!(messages[0].tokens.input, 2400000);
        assert_eq!(messages[0].tokens.output, 36000);
        assert_eq!(messages[0].tokens.cache_read, 0);
        assert_eq!(messages[0].tokens.cache_write, 0);
    }

    #[test]
    fn credit_only_zero_incomplete_and_dimensionless_rows_are_skipped() {
        let messages = parse_json(
            r#"{"items":[
                {"date":"2026-11-14","group_key":"claude-opus-4-6","billable_tokens":900000},
                {"date":"2026-11-14","group_key":"gpt-5","input_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":0},
                {"date":"2026-11-14","input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":1},
                {"date":"2026-11-14","group_key":"gpt-5","input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0}
            ]}"#,
        );
        assert_eq!(messages.len(), 0);
    }

    #[test]
    fn null_cache_counts_with_raw_tokens_import_as_zero() {
        let messages = parse_json(
            r#"{"items":[
                {"date":"2026-11-14","group_key":"gpt-5","input_tokens":1,"cache_read_tokens":null,"cache_write_tokens":null,"output_tokens":2},
                {"date":"2026-11-14","group_key":"gpt-5","input_tokens":3,"output_tokens":4}
            ]}"#,
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tokens.input, 1);
        assert_eq!(messages[0].tokens.output, 2);
        assert_eq!(messages[0].tokens.cache_read, 0);
        assert_eq!(messages[0].tokens.cache_write, 0);
        assert_eq!(messages[1].tokens.input, 3);
        assert_eq!(messages[1].tokens.output, 4);
    }

    #[test]
    fn unprefixed_provider_inference_respects_family_boundaries() {
        for model in ["megpt-1", "groker-1"] {
            let messages = parse_json(&format!(
                r#"{{"items":[{{"date":"2026-11-14","group_key":"{model}",
                    "input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":1}}]}}"#
            ));
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].provider_id.as_ref(), CLIENT_ID, "{model}");
        }
        let messages = parse_json(
            r#"{"items":[{"date":"2026-11-14","group_key":"gpt-5.5",
                "input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":1}]}"#,
        );
        assert_eq!(messages[0].provider_id.as_ref(), "openai");
    }
}
