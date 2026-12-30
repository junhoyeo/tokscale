use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokscale_core::opencode_model_name::parse_json_with_comments;
use tokscale_core::ClientId;

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticPath {
    pub label: &'static str,
    pub path: String,
    pub exists: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientDiagnostic {
    pub code: &'static str,
    pub severity: &'static str,
    pub message: Cow<'static, str>,
    pub help: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<DiagnosticPath>,
}

#[derive(Debug, serde::Serialize, PartialEq)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ThreadIndexCoverage {
    Available {
        indexed: usize,
        matched: usize,
        unconfirmed: usize,
    },
    Unavailable,
}

impl std::fmt::Display for ThreadIndexCoverage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Codex thread index (local rollout coverage): ")?;
        match self {
            Self::Available { indexed, matched, unconfirmed } => write!(f,
                "{indexed} indexed, {matched} matched, {unconfirmed} unconfirmed. Unconfirmed threads do not establish Desktop origin or missing usage."),
            Self::Unavailable => write!(f, "unavailable"),
        }
    }
}

pub fn codex_thread_index(
    home_dir: &Path,
    use_env_roots: bool,
    rollout_ids: &HashSet<String>,
) -> ThreadIndexCoverage {
    let codex_home = PathBuf::from(
        ClientId::Codex
            .data()
            .root
            .resolve_with_env_strategy(&home_dir.to_string_lossy(), use_env_roots),
    );
    // An explicit --home must not follow overrides outside that home.
    let sqlite_home = if use_env_roots {
        codex_sqlite_home(home_dir, &codex_home).unwrap_or(codex_home)
    } else {
        codex_home
    };
    let db = sqlite_home.join("state_5.sqlite");
    read_thread_index(&db, rollout_ids).unwrap_or(ThreadIndexCoverage::Unavailable)
}

fn codex_sqlite_home(home_dir: &Path, codex_home: &Path) -> Option<PathBuf> {
    #[derive(serde::Deserialize)]
    struct Config {
        sqlite_home: Option<PathBuf>,
    }

    let configured = std::fs::read_to_string(codex_home.join("config.toml"))
        .ok()
        .and_then(|contents| toml::from_str::<Config>(&contents).ok())
        .and_then(|config| config.sqlite_home);
    // Relative config paths start at CODEX_HOME; relative env paths start at cwd.
    let (dir, base) = if let Some(dir) = configured {
        (dir, codex_home)
    } else {
        let value = std::env::var("CODEX_SQLITE_HOME").ok()?;
        let value = value.trim();
        if value.is_empty() {
            return None;
        }
        (PathBuf::from(value), Path::new("."))
    };
    Some(match dir.strip_prefix("~") {
        Ok(relative) => home_dir.join(relative),
        Err(_) => base.join(dir),
    })
}

fn read_thread_index(
    db: &Path,
    rollout_ids: &HashSet<String>,
) -> rusqlite::Result<ThreadIndexCoverage> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::ZERO)?;
    // The index is shared across Codex entry points, including subagents.
    // Only the primary key is needed, regardless of the optional thread_source.
    let mut statement = conn.prepare("SELECT id FROM threads")?;
    let mut rows = statement.query([])?;
    let mut indexed = 0;
    let mut matched = 0;
    while let Some(row) = rows.next()? {
        indexed += 1;
        if rollout_ids.contains(row.get_ref(0)?.as_str()?) {
            matched += 1;
        }
    }
    Ok(ThreadIndexCoverage::Available {
        indexed,
        matched,
        unconfirmed: indexed - matched,
    })
}

const CLAUDE_DESKTOP_MESSAGE: &str =
    "Claude Desktop app data was detected. Local transcripts and available conversation-cache counters are included; the cache is not a complete account history.";

const CLAUDE_DESKTOP_HELP: &str = "All model IDs with recorded usage are accepted. Undated cumulative balances appear only in all-time local totals; truncated trees, counter resets and chats without usage can leave gaps. Dates and tokens are never inferred from chat text.";

/// Terminal color for a diagnostic headline. Informational notes are dimmed so
/// static coverage notes do not look like setup problems; warnings and any
/// other severity stay yellow.
pub fn severity_color(severity: &str) -> colored::Color {
    match severity {
        "info" => colored::Color::BrightBlack,
        _ => colored::Color::Yellow,
    }
}

pub fn diagnostics_for_clients_row(
    client: ClientId,
    home_dir: &Path,
    use_env_roots: bool,
    message_count: i32,
) -> Vec<ClientDiagnostic> {
    match client {
        ClientId::Claude => {
            let mut diagnostics = claude_diagnostics(home_dir, use_env_roots, true);
            let claude_root = resolved_claude_root(home_dir, use_env_roots);
            if uses_short_claude_retention(&claude_root) {
                diagnostics.push(ClientDiagnostic {
                    code: "claude_default_session_retention",
                    severity: "info",
                    message: "Claude Code's cleanup period (30 days by default) can remove local session history that Tokscale reads.".into(),
                    help: "See Session Data Retention in the Tokscale README to set a longer cleanupPeriodDays in Claude Code.",
                    paths: Vec::new(),
                });
            }
            diagnostics.push(ClientDiagnostic {
                code: "claude_cloud_history_not_synced",
                severity: "info",
                message: "Claude Code cloud sessions are not fetched automatically.".into(),
                help: "Only locally available transcripts and retained Claude Desktop cache entries with recorded usage can be counted. Retained history may be incomplete; missing tokens are not inferred from conversation text.",
                paths: Vec::new(),
            });
            diagnostics
        }
        ClientId::Gemini if message_count > 0 => gemini_retention_diagnostic(home_dir, use_env_roots)
            .into_iter()
            .collect(),
        ClientId::Codex => vec![ClientDiagnostic {
            code: "codex_cloud_history_not_synced",
            severity: "info",
            message: "Codex cloud task history is not fetched automatically.".into(),
            help: "Run tokscale codex activity for a separate account snapshot. Its token accounting may differ from local rollouts, so account-minus-local is not a cloud usage total.",
            paths: Vec::new(),
        }],
        _ => Vec::new(),
    }
}

fn gemini_retention_diagnostic(home_dir: &Path, use_env_roots: bool) -> Option<ClientDiagnostic> {
    // Legacy session discovery can fall back to $GEMINI_CLI_HOME/tmp, but settings never do.
    let override_home = std::env::var("GEMINI_CLI_HOME")
        .ok()
        .filter(|value| use_env_roots && !value.trim().is_empty());
    let home = override_home.as_deref().map(Path::new).unwrap_or(home_dir);
    let settings = match std::fs::read_to_string(home.join(".gemini/settings.json")) {
        Ok(contents) => parse_json_with_comments(&contents)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(_) => return None,
    };
    let retention = gemini_retention_label(&settings)?;
    Some(ClientDiagnostic {
        code: "gemini_session_retention",
        severity: "info",
        message: format!("Gemini CLI automatic cleanup ({retention}) can delete local sessions, removing older usage from Tokscale reports.").into(),
        help: "To keep local history, see Session Data Retention in the Tokscale README: https://github.com/junhoyeo/tokscale#session-data-retention",
        paths: Vec::new(),
    })
}

const HOURS_PER_DAY: u128 = 24;

fn gemini_retention_label(settings: &serde_json::Value) -> Option<String> {
    let mut policy = settings.as_object()?;
    for key in ["general", "sessionRetention"] {
        policy = match policy.get(key) {
            Some(value) => value.as_object()?,
            None => return Some("v0.74.1 defaults to 30 days".into()),
        };
    }
    if policy.get("enabled").is_some_and(|enabled| enabled != true)
        || policy
            .get("maxCount")
            .is_some_and(|count| count.as_u64().is_none_or(|n| n == 0))
    {
        return None;
    }
    let Some(age) = policy.get("maxAge") else {
        return Some("configured retention policy".into());
    };
    let age = age.as_str()?;
    let max_age = gemini_retention_hours(age)?;
    let min_retention = policy
        .get("minRetention")
        .and_then(serde_json::Value::as_str)
        .and_then(gemini_retention_hours)
        .unwrap_or(HOURS_PER_DAY);
    (max_age >= min_retention).then(|| format!("configured maxAge: {age}"))
}

fn gemini_retention_hours(period: &str) -> Option<u128> {
    let (index, unit) = period.char_indices().next_back()?;
    let hours_per_unit = match unit {
        'h' => 1,
        'd' => HOURS_PER_DAY,
        'w' => 7 * HOURS_PER_DAY,
        'm' => 30 * HOURS_PER_DAY,
        _ => return None,
    };
    let amount = &period[..index];
    if !amount.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let amount = amount.parse::<u64>().ok()?;
    (amount > 0).then_some(u128::from(amount) * hours_per_unit)
}

pub fn diagnostics_for_empty_explicit_report(
    home_dir: &Path,
    use_env_roots: bool,
    clients: &Option<Vec<String>>,
    _claude_message_count: i32,
) -> Vec<ClientDiagnostic> {
    if clients.as_ref().is_some_and(|ids| !ids.is_empty()) && !explicitly_requests_claude(clients) {
        return Vec::new();
    }

    claude_diagnostics(home_dir, use_env_roots, false)
}

fn explicitly_requests_claude(clients: &Option<Vec<String>>) -> bool {
    clients
        .as_ref()
        .is_some_and(|ids| ids.iter().any(|id| id == "claude"))
}

fn claude_diagnostics(
    home_dir: &Path,
    use_env_roots: bool,
    include_info: bool,
) -> Vec<ClientDiagnostic> {
    let mut diagnostics = Vec::new();
    let claude_root = resolved_claude_root(home_dir, use_env_roots);

    let desktop_paths: Vec<PathBuf> = claude_desktop_storage_paths(home_dir)
        .into_iter()
        .filter(|path| path.exists())
        .collect();

    if !desktop_paths.is_empty() {
        diagnostics.push(ClientDiagnostic {
            code: "claude_desktop_partial_history",
            severity: "warning",
            message: CLAUDE_DESKTOP_MESSAGE.into(),
            help: CLAUDE_DESKTOP_HELP,
            paths: diagnostic_paths(&claude_root, desktop_paths),
        });
    }

    let stats_cache = claude_root.join("stats-cache.json");
    if include_info && stats_cache.exists() {
        diagnostics.push(ClientDiagnostic {
            code: "claude_stats_cache_not_imported",
            severity: "info",
            message: "Claude Code stats-cache.json was detected, but Tokscale does not import aggregate cache totals as session usage.".into(),
            help: "stats-cache.json contains aggregate /usage data without stable per-message/session attribution, so importing it would risk double counting or fabricated model/session totals.",
            paths: vec![DiagnosticPath {
                label: "statsCache",
                path: stats_cache.to_string_lossy().to_string(),
                exists: true,
            }],
        });
    }

    diagnostics
}

fn claude_desktop_storage_paths(home_dir: &Path) -> Vec<PathBuf> {
    vec![
        home_dir
            .join("Library")
            .join("Application Support")
            .join("Claude"),
        home_dir.join("AppData").join("Roaming").join("Claude"),
        home_dir.join(".config").join("Claude"),
    ]
}

fn resolved_claude_root(home_dir: &Path, use_env_roots: bool) -> PathBuf {
    PathBuf::from(
        tokscale_core::ClientId::Claude
            .data()
            .root
            .resolve_with_env_strategy(&home_dir.to_string_lossy(), use_env_roots),
    )
}

fn uses_short_claude_retention(root: &Path) -> bool {
    if !root.is_dir() {
        return false;
    }
    match std::fs::read(root.join("settings.json")) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes)
            .is_ok_and(|settings| {
                settings
                    .get("cleanupPeriodDays")
                    .is_none_or(|days| days.as_f64().is_some_and(|days| days <= 30.0))
            }),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn diagnostic_paths(claude_root: &Path, desktop_paths: Vec<PathBuf>) -> Vec<DiagnosticPath> {
    let mut paths: Vec<DiagnosticPath> = desktop_paths
        .into_iter()
        .map(|path| DiagnosticPath {
            label: "desktopStorage",
            path: path.to_string_lossy().to_string(),
            exists: true,
        })
        .collect();

    for (label, path) in [
        ("claudeCodeProjects", claude_root.join("projects")),
        ("claudeCodeTranscripts", claude_root.join("transcripts")),
    ] {
        let exists = path.exists();
        paths.push(DiagnosticPath {
            label,
            path: path.to_string_lossy().to_string(),
            exists,
        });
    }

    paths
}

#[cfg(test)]
mod tests {
    use super::{diagnostics_for_clients_row, gemini_retention_label, severity_color};
    use colored::Color;
    use tokscale_core::ClientId;

    #[test]
    fn codex_index_distinguishes_unavailable_from_empty() {
        use super::ThreadIndexCoverage::{Available, Unavailable};
        let dir = tempfile::tempdir().unwrap();
        let codex_home = dir.path().join(".codex");
        std::fs::create_dir(&codex_home).unwrap();
        let db = codex_home.join("state_5.sqlite");
        let coverage = || super::codex_thread_index(dir.path(), false, &Default::default());
        assert_eq!(coverage(), Unavailable);
        assert!(!db.exists());

        let conn = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(coverage(), Unavailable);
        conn.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, source TEXT); BEGIN EXCLUSIVE",
        )
        .unwrap();
        assert_eq!(coverage(), Unavailable);
        conn.execute_batch("ROLLBACK").unwrap();
        assert_eq!(
            coverage(),
            Available {
                indexed: 0,
                matched: 0,
                unconfirmed: 0
            }
        );
    }

    #[test]
    fn claude_retention_hint_only_for_short_retention() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join(".claude");
        let has_hint = || {
            diagnostics_for_clients_row(ClientId::Claude, dir.path(), false, 0)
                .iter()
                .any(|row| row.code == "claude_default_session_retention")
        };
        assert!(!has_hint());
        std::fs::create_dir(&claude).unwrap();
        assert!(has_hint());
        let settings = claude.join("settings.json");
        for (contents, expected) in [
            (r#"{"unrelated":"setting"}"#, true),
            (r#"{"cleanupPeriodDays":30}"#, true),
            (r#"{"cleanupPeriodDays":30.0}"#, true),
            (r#"{"cleanupPeriodDays":7}"#, true),
            (r#"{"cleanupPeriodDays":90}"#, false),
            (r#"{"cleanupPeriodDays":"30"}"#, false),
            ("{", false),
        ] {
            std::fs::write(&settings, contents).unwrap();
            assert_eq!(has_hint(), expected, "{contents}");
            assert_eq!(std::fs::read_to_string(&settings).unwrap(), contents);
        }
    }

    #[test]
    fn gemini_retention_skips_disabled_or_broken_settings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".gemini");
        std::fs::create_dir(&root).unwrap();
        let settings = root.join("settings.json");
        let diagnostics = || diagnostics_for_clients_row(ClientId::Gemini, dir.path(), false, 1);
        assert!(diagnostics()[0]
            .message
            .contains("v0.74.1 defaults to 30 days"));
        assert!(!settings.exists());
        for contents in [
            r#"{"general":{"sessionRetention":{"enabled":false}}}"#,
            r#"{"general":{"sessionRetention":{"enabled":true, /* trailing comma */}}}"#,
            r#"{"general":{"sessionRetention":{"enabled":tr/* invalid */ue}}}"#,
            "{",
        ] {
            std::fs::write(&settings, contents).unwrap();
            assert!(diagnostics().is_empty(), "{contents}");
        }
    }

    #[test]
    fn gemini_retention_requires_max_age_at_least_the_effective_minimum() {
        for (max_age, min_retention, expected) in [
            ("1h", Some("1d"), false),
            ("1h", None, false),
            ("24h", None, true),
            ("1h", Some("1h"), true),
            ("1h", Some("invalid"), false),
            ("1d", Some("invalid"), true),
            ("4w", Some("1m"), false),
            ("1m", Some("4w"), true),
        ] {
            let mut policy = serde_json::json!({"enabled": true, "maxAge": max_age});
            if let Some(min_retention) = min_retention {
                policy["minRetention"] = min_retention.into();
            }
            let settings = serde_json::json!({"general": {"sessionRetention": policy}});
            assert_eq!(
                gemini_retention_label(&settings).is_some(),
                expected,
                "maxAge: {max_age}, minRetention: {min_retention:?}"
            );
        }
    }

    #[test]
    fn severity_color_dims_info_and_keeps_warning_yellow() {
        assert_eq!(severity_color("info"), Color::BrightBlack);
        assert_eq!(severity_color("warning"), Color::Yellow);
        assert_eq!(severity_color("error"), Color::Yellow);
        assert_eq!(severity_color(""), Color::Yellow);
    }
}
