//! Goose session parser
//!
//! Parses session rows from Goose's SQLite sessions database:
//! - Primary: `~/.local/share/goose/sessions/sessions.db`
//! - macOS: `~/Library/Application Support/goose/sessions/sessions.db`
//! - Legacy Block/goose: `~/.local/share/Block/goose/sessions/sessions.db`
//! - Custom: `$GOOSE_PATH_ROOT/data/sessions/sessions.db`
//!
//! When `usage_ledger` exists, dated rows are dated by `created_timestamp`.
//! Carried-forward and other uncovered totals stay on `sessions.created_at`.
//! Both tables are read from one SQLite snapshot.
//!
//! Goose counts cache reads and writes inside `input_tokens`, so they are split
//! out before pricing. Databases from before those columns report no cache.

use super::utils::{
    open_readonly_sqlite_snapshot, resolved_provider, sqlite_for_each_row_on, timestamp_secs_to_ms,
};
use super::UnifiedMessage;
use crate::TokenBreakdown;
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Deserialize)]
struct GooseModelConfig {
    model_name: String,
}

fn parse_model_config(json: &str) -> Option<String> {
    let mut bytes = json.as_bytes().to_vec();
    let config: GooseModelConfig = simd_json::from_slice(&mut bytes).ok()?;
    let name = config.model_name.trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn parse_created_at(s: &str) -> f64 {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return dt.timestamp_millis() as f64;
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return dt.and_utc().timestamp_millis() as f64;
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default()
            .and_utc()
            .timestamp_millis() as f64;
    }
    0.0
}

/// Token counts as Goose stores them: `input` includes both cache counts.
#[derive(Debug, Clone, Copy, Default)]
struct GooseUsage {
    input: i64,
    output: i64,
    total: i64,
    cache_read: i64,
    cache_write: i64,
}

impl GooseUsage {
    fn zip(self, other: Self, combine: fn(i64, i64) -> i64) -> Self {
        Self {
            input: combine(self.input, other.input),
            output: combine(self.output, other.output),
            total: combine(self.total, other.total),
            cache_read: combine(self.cache_read, other.cache_read),
            cache_write: combine(self.cache_write, other.cache_write),
        }
    }

    fn is_empty(self) -> bool {
        self.input == 0 && self.output == 0 && self.total == 0
    }

    /// Map onto Tokscale's disjoint buckets, keeping the lifetime total equal
    /// to what Goose recorded even if a cache count exceeds the input.
    fn into_breakdown(self) -> TokenBreakdown {
        let cache_read = self.cache_read.min(self.input);
        let cache_write = self.cache_write.min(self.input - cache_read);
        TokenBreakdown {
            input: self.input - cache_read - cache_write,
            output: self.output,
            cache_read,
            cache_write,
            cache_write_1h: 0,
            // INFERRED, not a real field: Goose's schema has no reasoning
            // token column. We heuristically attribute any gap between the
            // reported total and (input + output) to reasoning. This is a
            // best-effort estimate, not a measured count.
            reasoning: self
                .total
                .saturating_sub(self.input.saturating_add(self.output))
                .max(0),
        }
    }
}

fn table_columns(conn: &Connection, db_path: &Path, table: &str) -> HashSet<String> {
    let mut columns = HashSet::new();
    sqlite_for_each_row_on(
        conn,
        db_path,
        &format!("PRAGMA table_info({table})"),
        None,
        &mut |row| {
            columns.insert(row.get::<_, String>(1)?);
            Ok(())
        },
    );
    columns
}

/// `column` if this database has it, otherwise `NULL`, because naming a missing
/// column would fail the whole query.
fn optional_column(columns: &HashSet<String>, column: &'static str) -> &'static str {
    if columns.contains(column) {
        column
    } else {
        "NULL"
    }
}

pub fn parse_goose_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    let Some(conn) = open_readonly_sqlite_snapshot(db_path) else {
        return Vec::new();
    };

    let session_columns = table_columns(&conn, db_path, "sessions");
    let ledger_columns = table_columns(&conn, db_path, "usage_ledger");

    let query = format!(
        r#"
        SELECT
            id,
            model_config_json,
            provider_name,
            created_at,
            total_tokens,
            input_tokens,
            output_tokens,
            accumulated_total_tokens,
            accumulated_input_tokens,
            accumulated_output_tokens,
            {}, {}, {}, {}
        FROM sessions
        WHERE model_config_json IS NOT NULL
          AND TRIM(model_config_json) != ''
    "#,
        optional_column(&session_columns, "cache_read_tokens"),
        optional_column(&session_columns, "cache_write_tokens"),
        optional_column(&session_columns, "accumulated_cache_read_tokens"),
        optional_column(&session_columns, "accumulated_cache_write_tokens"),
    );
    let ledger_query = format!(
        r#"
        SELECT l.id, l.session_id, l.created_timestamp, l.model,
               l.input_tokens, l.output_tokens, l.total_tokens,
               s.model_config_json, s.provider_name, l.cost_source,
               {}, {}
        FROM usage_ledger l
        JOIN sessions s ON s.id = l.session_id
        WHERE s.model_config_json IS NOT NULL AND TRIM(s.model_config_json) != ''
          AND (COALESCE(l.input_tokens, 0) != 0
            OR COALESCE(l.output_tokens, 0) != 0
            OR COALESCE(l.total_tokens, 0) != 0)
    "#,
        // The `sessions` table has columns of the same name.
        if ledger_columns.contains("cache_read_tokens") {
            "l.cache_read_tokens"
        } else {
            "NULL"
        },
        if ledger_columns.contains("cache_write_tokens") {
            "l.cache_write_tokens"
        } else {
            "NULL"
        },
    );

    let mut messages = Vec::new();
    let mut ledger_all: HashMap<String, GooseUsage> = HashMap::new();
    let mut ledger_dated: HashMap<String, GooseUsage> = HashMap::new();

    let ledger_scan = sqlite_for_each_row_on(&conn, db_path, &ledger_query, None, &mut |row| {
        let ledger_id: i64 = row.get(0)?;
        let session_id: String = row.get(1)?;
        let created_timestamp: i64 = row.get(2)?;
        let ledger_model: Option<String> = row.get(3)?;
        let count = |index: usize| -> rusqlite::Result<i64> {
            Ok(row.get::<_, Option<i64>>(index)?.unwrap_or(0).max(0))
        };
        let usage = GooseUsage {
            input: count(4)?,
            output: count(5)?,
            total: count(6)?,
            cache_read: count(10)?,
            cache_write: count(11)?,
        };
        let model_config_json: Option<String> = row.get(7)?;
        let provider_name: Option<String> = row.get(8)?;
        let cost_source: Option<String> = row.get(9)?;

        let entry = ledger_all.entry(session_id.clone()).or_default();
        *entry = entry.zip(usage, i64::saturating_add);

        let dated = created_timestamp > 0 && cost_source.as_deref() != Some("carried_forward");
        if !dated {
            return Ok(());
        }

        let Some(model_id) = ledger_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_string)
            .or_else(|| model_config_json.as_deref().and_then(parse_model_config))
        else {
            return Ok(());
        };

        let entry = ledger_dated.entry(session_id.clone()).or_default();
        *entry = entry.zip(usage, i64::saturating_add);

        let billing_provider = provider_name.clone();
        let provider = resolved_provider(provider_name, &model_id, "goose");
        let mut msg = UnifiedMessage::new(
            "goose",
            model_id,
            provider,
            session_id.clone(),
            timestamp_secs_to_ms(created_timestamp as f64),
            usage.into_breakdown(),
            0.0,
        )
        .with_billing(
            billing_provider.as_deref(),
            super::BillingIdentityOrigin::ExplicitRecord,
        );
        msg.dedup_key = Some(format!("goose:{session_id}:{ledger_id}"));
        messages.push(msg);
        Ok(())
    });

    let subtract_ledger = ledger_scan.prepared();

    sqlite_for_each_row_on(&conn, db_path, &query, Some("Goose session"), &mut |row| {
        let session_id: String = row.get(0)?;
        let model_config_json: Option<String> = row.get(1)?;
        let provider_name: Option<String> = row.get(2)?;
        let created_at: String = row.get(3)?;
        let total_tokens: Option<i64> = row.get(4)?;
        let input_tokens: Option<i64> = row.get(5)?;
        let output_tokens: Option<i64> = row.get(6)?;
        let accumulated_total_tokens: Option<i64> = row.get(7)?;
        let accumulated_input_tokens: Option<i64> = row.get(8)?;
        let accumulated_output_tokens: Option<i64> = row.get(9)?;

        let Some(model_config) = model_config_json.as_ref() else {
            return Ok(());
        };
        let Some(model_id) = parse_model_config(model_config) else {
            return Ok(());
        };

        let created_at_ts = parse_created_at(&created_at);

        // Take the cache counts from the same scope as the input they belong to.
        let (cache_read, cache_write) = if accumulated_input_tokens.is_some() {
            (
                row.get::<_, Option<i64>>(12)?,
                row.get::<_, Option<i64>>(13)?,
            )
        } else {
            (
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, Option<i64>>(11)?,
            )
        };
        let count = |value: Option<i64>| value.unwrap_or(0).max(0);
        let mut usage = GooseUsage {
            input: count(accumulated_input_tokens.or(input_tokens)),
            output: count(accumulated_output_tokens.or(output_tokens)),
            total: count(accumulated_total_tokens.or(total_tokens)),
            cache_read: count(cache_read),
            cache_write: count(cache_write),
        };

        if subtract_ledger {
            let all = ledger_all.get(&session_id).copied().unwrap_or_default();
            let dated = ledger_dated.get(&session_id).copied().unwrap_or_default();
            usage = usage
                .zip(all, i64::max)
                .zip(dated, |total, dated| total.saturating_sub(dated).max(0));
        }

        if usage.is_empty() {
            return Ok(());
        }

        let billing_provider = provider_name.clone();
        let provider = resolved_provider(provider_name, &model_id, "goose");
        let mut msg = UnifiedMessage::new(
            "goose",
            model_id,
            provider,
            session_id.clone(),
            timestamp_secs_to_ms(created_at_ts),
            usage.into_breakdown(),
            0.0,
        )
        .with_billing(
            billing_provider.as_deref(),
            super::BillingIdentityOrigin::ExplicitRecord,
        );
        msg.dedup_key = Some(session_id);
        messages.push(msg);
        Ok(())
    });

    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};
    use std::path::Path;

    const MODEL_JSON: &str = r#"{"model_name":"claude-sonnet-4-20250514","context_limit":200000}"#;
    const SESSION_TS: &str = "2026-07-01T12:34:56Z";
    const LEDGER_TS: i64 = 1_782_950_400;

    fn create_sessions_table(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, model_config_json TEXT, provider_name TEXT, created_at TEXT,
                total_tokens INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                accumulated_total_tokens INTEGER, accumulated_input_tokens INTEGER,
                accumulated_output_tokens INTEGER
            );",
        )
        .unwrap();
        conn
    }

    fn create_goose_db(path: &Path) -> Connection {
        let conn = create_sessions_table(path);
        conn.execute_batch(
            "CREATE TABLE usage_ledger (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT, created_timestamp INTEGER, model TEXT,
                input_tokens INTEGER, output_tokens INTEGER, total_tokens INTEGER,
                cost_source TEXT
            );",
        )
        .unwrap();
        conn
    }

    fn insert_session(conn: &Connection, id: &str, input: i64, output: i64, total: i64) {
        conn.execute(
            "INSERT INTO sessions (
                id, model_config_json, provider_name, created_at,
                total_tokens, input_tokens, output_tokens,
                accumulated_total_tokens, accumulated_input_tokens, accumulated_output_tokens
            ) VALUES (?1, ?2, 'anthropic', ?3, ?4, ?5, ?6, ?4, ?5, ?6)",
            params![id, MODEL_JSON, SESSION_TS, total, input, output],
        )
        .unwrap();
    }

    fn insert_ledger(
        conn: &Connection,
        session_id: &str,
        input: i64,
        output: i64,
        total: i64,
        cost_source: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO usage_ledger (
                session_id, created_timestamp, model,
                input_tokens, output_tokens, total_tokens, cost_source
            ) VALUES (?1, ?2, 'claude-sonnet-4-20250514', ?3, ?4, ?5, ?6)",
            params![session_id, LEDGER_TS, input, output, total, cost_source],
        )
        .unwrap();
    }

    fn by_key<'a>(messages: &'a [UnifiedMessage], key: &str) -> &'a UnifiedMessage {
        messages
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some(key))
            .unwrap()
    }

    #[test]
    fn parse_goose_sqlite_returns_empty_for_missing_database() {
        let temp_dir = tempfile::tempdir().unwrap();
        let missing_db = temp_dir.path().join("missing.db");

        assert!(parse_goose_sqlite(&missing_db).is_empty());
    }

    #[test]
    fn ledger_rows_use_their_own_timestamp_and_uncovered_totals_stay_on_created_at() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("sessions.db");
        let conn = create_goose_db(&db_path);
        insert_session(&conn, "session-1", 200, 100, 300);
        insert_ledger(&conn, "session-1", 100, 50, 150, Some("estimated"));
        drop(conn);

        let messages = parse_goose_sqlite(&db_path);
        let dated = by_key(&messages, "goose:session-1:1");
        let residual = by_key(&messages, "session-1");
        assert_eq!(messages.len(), 2);
        assert_eq!(dated.timestamp, 1_782_950_400_000);
        assert_eq!((dated.tokens.input, dated.tokens.output), (100, 50));
        assert_eq!(residual.timestamp, 1_782_909_296_000);
        assert_eq!((residual.tokens.input, residual.tokens.output), (100, 50));
    }

    #[test]
    fn parse_goose_sqlite_without_usage_ledger_table_uses_session_created_at() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("sessions.db");
        let conn = create_sessions_table(&db_path);
        insert_session(&conn, "session-1", 200, 100, 300);
        drop(conn);

        let messages = parse_goose_sqlite(&db_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].dedup_key.as_deref(), Some("session-1"));
        assert_eq!(messages[0].timestamp, 1_782_909_296_000);
        assert_eq!(
            (messages[0].tokens.input, messages[0].tokens.output),
            (200, 100)
        );
    }

    /// A database as Goose writes it since cache tokens were added.
    fn create_goose_cache_db(path: &Path) -> Connection {
        let conn = create_goose_db(path);
        conn.execute_batch(
            "ALTER TABLE sessions ADD COLUMN cache_read_tokens INTEGER;
             ALTER TABLE sessions ADD COLUMN cache_write_tokens INTEGER;
             ALTER TABLE sessions ADD COLUMN accumulated_cache_read_tokens INTEGER;
             ALTER TABLE sessions ADD COLUMN accumulated_cache_write_tokens INTEGER;
             ALTER TABLE usage_ledger ADD COLUMN cache_read_tokens INTEGER;
             ALTER TABLE usage_ledger ADD COLUMN cache_write_tokens INTEGER;",
        )
        .unwrap();
        conn
    }

    fn breakdown(input: i64, output: i64, cache_read: i64, cache_write: i64) -> TokenBreakdown {
        TokenBreakdown {
            input,
            output,
            cache_read,
            cache_write,
            cache_write_1h: 0,
            reasoning: 0,
        }
    }

    #[test]
    fn cache_tokens_are_split_out_of_ledger_and_uncovered_input() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("sessions.db");
        let conn = create_goose_cache_db(&db_path);
        insert_session(&conn, "session-1", 30_000, 300, 30_300);
        conn.execute(
            "UPDATE sessions SET cache_read_tokens = 1, cache_write_tokens = 2,
                accumulated_cache_read_tokens = 24000, accumulated_cache_write_tokens = 3000",
            [],
        )
        .unwrap();
        insert_ledger(&conn, "session-1", 10_000, 100, 10_100, Some("estimated"));
        conn.execute(
            "UPDATE usage_ledger SET cache_read_tokens = 8000, cache_write_tokens = 1500",
            [],
        )
        .unwrap();
        drop(conn);

        let messages = parse_goose_sqlite(&db_path);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            by_key(&messages, "goose:session-1:1").tokens,
            breakdown(500, 100, 8_000, 1_500)
        );
        assert_eq!(
            by_key(&messages, "session-1").tokens,
            breakdown(2_500, 200, 16_000, 1_500)
        );
        let total: i64 = messages.iter().map(|message| message.tokens.total()).sum();
        assert_eq!(total, 30_300);
    }

    #[test]
    fn cache_tokens_come_from_the_same_scope_as_the_session_input() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("sessions.db");
        let conn = create_goose_cache_db(&db_path);
        // Upgraded session: totals predate the cache columns, so only the last
        // call has cache counts and they say nothing about the total.
        insert_session(&conn, "upgraded", 1_000, 10, 1_010);
        conn.execute("UPDATE sessions SET cache_read_tokens = 400", [])
            .unwrap();
        insert_session(&conn, "current-only", 1_000, 10, 1_010);
        conn.execute(
            "UPDATE sessions SET cache_read_tokens = 400, accumulated_total_tokens = NULL,
                accumulated_input_tokens = NULL, accumulated_output_tokens = NULL
             WHERE id = 'current-only'",
            [],
        )
        .unwrap();
        drop(conn);

        let messages = parse_goose_sqlite(&db_path);
        assert_eq!(
            by_key(&messages, "upgraded").tokens,
            breakdown(1_000, 10, 0, 0)
        );
        assert_eq!(
            by_key(&messages, "current-only").tokens,
            breakdown(600, 10, 400, 0)
        );
    }

    #[test]
    fn cache_counts_above_the_input_do_not_change_the_total() {
        let usage = GooseUsage {
            input: 100,
            output: 10,
            total: 110,
            cache_read: 150,
            cache_write: 50,
        };
        assert_eq!(usage.into_breakdown(), breakdown(0, 10, 100, 0));
    }

    #[test]
    fn test_parse_model_config_valid() {
        let json = r#"{"model_name":"claude-sonnet-4-20250514","context_limit":200000}"#;
        assert_eq!(
            parse_model_config(json),
            Some("claude-sonnet-4-20250514".to_string())
        );
    }

    #[test]
    fn test_parse_model_config_empty_name() {
        let json = r#"{"model_name":"  ","context_limit":200000}"#;
        assert_eq!(parse_model_config(json), None);
    }

    #[test]
    fn test_parse_model_config_invalid_json() {
        assert_eq!(parse_model_config("not json"), None);
    }

    #[test]
    fn test_timestamp_secs_to_ms() {
        assert_eq!(timestamp_secs_to_ms(1_700_000_000.0), 1_700_000_000_000);
        assert_eq!(timestamp_secs_to_ms(1_700_000_000_000.0), 1_700_000_000_000);
    }

    #[test]
    fn test_parse_created_at_rfc3339() {
        let ts = parse_created_at("2026-04-14T16:18:53Z");
        assert!(ts > 0.0);
    }

    #[test]
    fn test_parse_created_at_sqlite_timestamp() {
        let ts = parse_created_at("2026-04-14 16:18:53");
        assert!(ts > 0.0);
        let expected =
            chrono::NaiveDateTime::parse_from_str("2026-04-14 16:18:53", "%Y-%m-%d %H:%M:%S")
                .unwrap()
                .and_utc()
                .timestamp_millis() as f64;
        assert_eq!(ts, expected);
    }

    #[test]
    fn test_parse_created_at_date_only() {
        let ts = parse_created_at("2026-04-14");
        assert!(ts > 0.0);
    }

    #[test]
    fn test_parse_created_at_invalid() {
        assert_eq!(parse_created_at("not a date"), 0.0);
    }
}
