//! Attribute Codex and OMP response-scoped usage to the model reported by Magpie.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::opencodex::{read_bounded_line, BoundedLine};
use super::{CostSource, SharedStr, UnifiedMessage};

#[derive(Deserialize)]
struct LedgerRow {
    agent: Option<String>,
    // Keep non-string metadata from discarding an otherwise readable
    // response ID. It still participates in duplicate detection.
    native_session: Option<serde_json::Value>,
    session: Option<serde_json::Value>,
    response_id: Option<String>,
    provider: Option<String>,
    served: Option<String>,
    req: Option<String>,
    #[serde(rename = "in")]
    input: Option<i64>,
    out: Option<i64>,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
    reasoning: Option<i64>,
    status: Option<i32>,
    err: Option<String>,
    source: Option<String>,
    computer: Option<String>,
    via: Option<String>,
    rejected: Option<bool>,
    handed_on: Option<bool>,
    tier_served: Option<String>,
}

fn codex_response_id(message: &UnifiedMessage) -> Option<&str> {
    if message.client != "codex"
        || message.message_count != 1
        || message.model_attribution_conflicted
    {
        return None;
    }
    if let Some(id) = message.codex_response_id.as_deref() {
        return Some(id);
    }
    let key = message
        .dedup_key
        .as_deref()?
        .strip_prefix("codex:usage-record:")?;
    let (scope, id) = key.split_once(':')?;
    (!scope.is_empty() && !id.is_empty() && !id.contains(':')).then_some(id)
}

fn omp_response_id(message: &UnifiedMessage) -> Option<&str> {
    if message.client != "omp" || message.message_count != 1 || message.model_attribution_conflicted
    {
        return None;
    }
    let key = message
        .dedup_key
        .as_deref()?
        .strip_prefix("omp:response:")?;
    let trimmed = key.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn ledger_path(home: &str, use_env_roots: bool) -> PathBuf {
    if use_env_roots {
        if let Some(root) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
            if root.is_absolute() {
                return root.join("magpie/usage.jsonl");
            }
        }
    }
    PathBuf::from(home).join(".config/magpie/usage.jsonl")
}

// Magpie rotates usage.jsonl to usage-NNNNNN.jsonl and compresses it
// later. During packing the plain part still owns that sequence number.
fn ledger_parts(current: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let parent = current.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if !parent.symlink_metadata()?.is_dir() {
        return Ok(paths);
    }
    match current.symlink_metadata() {
        Ok(meta) if meta.is_file() => paths.push(current.to_owned()),
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let dir = current.with_file_name("usage-archive");
    match dir.symlink_metadata() {
        Ok(meta) if !meta.is_dir() => return Ok(paths),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(paths),
        Err(err) => return Err(err),
        Ok(_) => {}
    }

    let mut parts = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let plain = name.strip_suffix(".gz").unwrap_or(name);
        let Some(seq) = plain
            .strip_prefix("usage-")
            .and_then(|s| s.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if seq.len() != 6
            || seq == "000000"
            || !seq.bytes().all(|b| b.is_ascii_digit())
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        if plain == name {
            parts.insert(seq.to_owned(), entry.path());
        } else {
            parts.entry(seq.to_owned()).or_insert_with(|| entry.path());
        }
    }
    paths.extend(parts.into_values());
    Ok(paths)
}

fn matching_rows(
    current: &Path,
    wanted: &HashMap<String, Option<usize>>,
) -> io::Result<HashMap<String, Option<LedgerRow>>> {
    let parts = ledger_parts(current)?;
    read_parts(current, &parts, wanted)
}

fn read_parts(
    current: &Path,
    parts: &[PathBuf],
    wanted: &HashMap<String, Option<usize>>,
) -> io::Result<HashMap<String, Option<LedgerRow>>> {
    let mut rows = HashMap::new();
    let mut line = Vec::new();
    // Finish each gzip stream (including its checksum) before using any
    // matches. A later part can invalidate an otherwise unique response ID.
    for path in parts {
        let mut options = File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(path)?;
        // Rotation normally happens around 32 MiB. Bound expansion and
        // discard the entire overlay if a part cannot be read to its end.
        const MAX_PART_BYTES: u64 = 1024 * 1024 * 1024;
        let archived = path != current;
        let source: Box<dyn Read> = if path.extension().is_some_and(|ext| ext == "gz") {
            Box::new(flate2::read::MultiGzDecoder::new(file))
        } else {
            Box::new(file)
        };
        let limit = if archived {
            MAX_PART_BYTES + 1
        } else {
            u64::MAX
        };
        let mut reader = BufReader::new(source.take(limit));
        loop {
            let result = read_bounded_line(&mut reader, &mut line)?;
            if reader.get_ref().limit() == 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            match result {
                BoundedLine::Eof => break,
                BoundedLine::Oversized => continue,
                BoundedLine::Line => {}
            }
            let Ok(row) = simd_json::serde::from_slice::<LedgerRow>(&mut line) else {
                continue;
            };
            let Some(id) = row
                .response_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if wanted.contains_key(id) {
                rows.entry(id.to_string())
                    .and_modify(|existing| *existing = None)
                    .or_insert(Some(row));
            }
        }
    }
    // A rotation can replace usage.jsonl with an empty file between
    // listing and opening it. A missed part could hide a duplicate ID.
    if ledger_parts(current)? != parts {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(rows)
}

fn agent_matches(row: &LedgerRow, agent: &str, message: &UnifiedMessage) -> bool {
    if row.agent.as_deref() == Some(agent) {
        return true;
    }
    // T3 owns the gateway request. Require the native Codex thread as
    // well as the response ID, requested model and counters checked below.
    if agent != "codex"
        || row.agent.as_deref() != Some("t3code")
        || message.codex_response_id.is_none()
    {
        return false;
    }
    let Some(thread) = row.native_session.as_ref().and_then(|id| id.as_str()) else {
        return false;
    };
    let stem = Path::new(message.session_id.as_str());
    row.session
        .as_ref()
        .is_none_or(|id| id.as_str() == Some(thread))
        && super::codex::thread_id_from_rollout_path(stem).as_deref() == Some(thread)
        && super::codex::has_thread_scope(message, thread)
}

fn attribute_client_responses<F>(
    home: &str,
    use_env_roots: bool,
    messages: &mut [UnifiedMessage],
    already_attributed: &HashSet<usize>,
    agent: &str,
    extract_response_id: F,
) -> usize
where
    F: Fn(&UnifiedMessage) -> Option<&str>,
{
    let mut wanted = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        // A claimed row still makes a second use of the same ID ambiguous.
        if let Some(id) = extract_response_id(message) {
            wanted
                .entry(id.to_string())
                .and_modify(|slot| *slot = None)
                .or_insert_with(|| (!already_attributed.contains(&index)).then_some(index));
        }
    }
    if wanted.values().all(Option::is_none) {
        return 0;
    }

    let Ok(mut rows) = matching_rows(&ledger_path(home, use_env_roots), &wanted) else {
        return 0;
    };

    let mut attributed = 0;
    for (id, index) in wanted {
        let (Some(index), Some(Some(row))) = (index, rows.remove(&id)) else {
            continue;
        };
        let message = &mut messages[index];
        let (Some(provider), Some(served), Some(input), Some(output)) = (
            row.provider.as_deref(),
            row.served.as_deref(),
            row.input,
            row.out,
        ) else {
            continue;
        };
        let served = served.trim();
        let lower = served.to_ascii_lowercase();
        let gateway_input = input
            .checked_add(row.cache_read.unwrap_or(0))
            .and_then(|n| n.checked_add(row.cache_write.unwrap_or(0)));
        let recorded_input = message
            .tokens
            .input
            .checked_add(message.tokens.cache_read)
            .and_then(|n| n.checked_add(message.tokens.cache_write));
        let recorded_output = message.tokens.output.checked_add(message.tokens.reasoning);
        if !agent_matches(&row, agent, message)
            || (message.codex_response_id.is_some()
                && row.req.as_deref().is_none_or(|req| req.trim().is_empty()))
            || !row
                .status
                .is_some_and(|status| (200..300).contains(&status))
            || row.err.as_deref().is_some_and(|err| !err.is_empty())
            || row.source.as_deref() == Some("reported")
            || row
                .computer
                .as_deref()
                .is_some_and(|computer| !computer.is_empty())
            || row.via.as_deref().is_some_and(|via| !via.is_empty())
            || row.rejected == Some(true)
            || row.handed_on == Some(true)
            || provider.trim().is_empty()
            || served.is_empty()
            || lower == "auto"
            || lower == "agent_review"
            || crate::pricing::lookup::is_routing_label(served)
            || lower.starts_with("group/")
            || lower.contains("/group/")
            || lower.ends_with("/auto")
            || row
                .req
                .as_deref()
                .is_some_and(|req| req.eq_ignore_ascii_case(served))
            || row.req.as_deref().is_some_and(|req| {
                !req.trim().is_empty() && !req.trim().eq_ignore_ascii_case(message.model_id.trim())
            })
            || input < 0
            || output < 0
            || row.cache_read.unwrap_or(0) < 0
            || row.cache_write.unwrap_or(0) < 0
            || row.reasoning.unwrap_or(0) < 0
            || row
                .cache_read
                .is_some_and(|tokens| tokens != message.tokens.cache_read)
            || row
                .cache_write
                .is_some_and(|tokens| tokens != message.tokens.cache_write)
            || (agent == "codex"
                && row
                    .reasoning
                    .is_some_and(|tokens| tokens != message.tokens.reasoning))
            || (agent == "omp"
                && (row.reasoning.is_some_and(|r| r > output)
                    || (message.tokens.reasoning > 0
                        && row
                            .reasoning
                            .is_some_and(|tokens| tokens != message.tokens.reasoning))))
            || gateway_input.is_none()
            || gateway_input != recorded_input
            || Some(output) != recorded_output
        {
            continue;
        }
        let changed_model = message.model_id != served;
        let changed_tier = row
            .tier_served
            .as_ref()
            .is_some_and(|tier| message.service_tier.as_deref() != Some(tier.as_str()));
        if !changed_model && message.provider_id == provider && !changed_tier {
            continue;
        }
        message.model_id = served.into();
        message.provider_id = provider.into();
        message.pricing_model_id = None;
        if changed_model || row.tier_served.is_some() {
            message.service_tier = row.tier_served.map(SharedStr::from);
        }
        if !message.has_authoritative_cost() {
            message.cost = 0.0;
            message.cost_source = CostSource::Unknown;
        }
        attributed += 1;
    }
    attributed
}

/// Use a unique, completed local gateway response only when its counters agree
/// with the Codex response record. The ledger never supplies additional usage.
pub(crate) fn attribute_codex_responses(
    home: &str,
    use_env_roots: bool,
    messages: &mut [UnifiedMessage],
    already_attributed: &HashSet<usize>,
) -> usize {
    attribute_client_responses(
        home,
        use_env_roots,
        messages,
        already_attributed,
        "codex",
        codex_response_id,
    )
}

/// Use a unique, completed local gateway response only when its counters agree
/// with the confirmed OMP response record. The ledger never supplies additional usage.
pub(crate) fn attribute_omp_responses(
    home: &str,
    use_env_roots: bool,
    messages: &mut [UnifiedMessage],
) -> usize {
    let already_attributed = HashSet::new();
    attribute_client_responses(
        home,
        use_env_roots,
        messages,
        &already_attributed,
        "omp",
        omp_response_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TokenBreakdown;

    const GATEWAY_ROW: &str = r#"{"agent":"codex","response_id":"response-a","provider":"openai","req":"group/auto","served":"gpt-fixture","in":100,"out":20,"status":200}"#;

    fn archive(home: &str, text: &str) -> PathBuf {
        use std::io::Write;
        let dir = ledger_path(home, false).with_file_name("usage-archive");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage-000001.jsonl.gz");
        let mut gz = flate2::write::GzEncoder::new(
            File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        writeln!(gz, "{text}").unwrap();
        gz.finish().unwrap();
        path
    }

    fn check_model(home: &str, expected: &str) {
        let mut row = UnifiedMessage::new(
            "codex",
            "group/auto",
            "openai",
            "session",
            1,
            TokenBreakdown {
                input: 100,
                output: 20,
                ..Default::default()
            },
            0.0,
        );
        row.codex_response_id = Some("response-a".into());
        let count =
            attribute_codex_responses(home, false, std::slice::from_mut(&mut row), &HashSet::new());
        assert_eq!(row.model_id, expected);
        assert_eq!(count, usize::from(expected != "group/auto"));
        assert_eq!(row.tokens.total(), 120);
    }

    #[test]
    fn rotated_magpie_ledger_retains_attribution_and_rejects_duplicate_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap();
        let current = ledger_path(home, false);
        archive(home, GATEWAY_ROW);
        check_model(home, "gpt-fixture");
        std::fs::write(&current, "").unwrap();
        check_model(home, "gpt-fixture");
        std::fs::write(&current, GATEWAY_ROW.replace("response-a", "response-b")).unwrap();
        check_model(home, "gpt-fixture");
        for replacement in ["gpt-fixture", "another-model"] {
            std::fs::write(&current, GATEWAY_ROW.replace("gpt-fixture", replacement)).unwrap();
            check_model(home, "group/auto");
        }
    }

    #[test]
    fn unrelated_session_metadata_cannot_hide_a_duplicate_id() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap();
        let mut duplicate: serde_json::Value = serde_json::from_str(GATEWAY_ROW).unwrap();
        duplicate["session"] = serde_json::json!(42);
        archive(home, &duplicate.to_string());
        fs::write(ledger_path(home, false), GATEWAY_ROW).unwrap();
        check_model(home, "group/auto");
    }

    #[test]
    fn read_each_numbered_part_once_during_rotation() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap();
        let gz = archive(home, GATEWAY_ROW);
        let plain = gz.with_extension("");
        fs::write(&plain, GATEWAY_ROW).unwrap();
        fs::write(gz.with_file_name("usage-temp.jsonl.gz"), b"partial").unwrap();
        fs::write(gz.with_file_name("usage-000000.jsonl"), GATEWAY_ROW).unwrap();
        check_model(home, "gpt-fixture");
        fs::remove_file(gz).unwrap();
        check_model(home, "gpt-fixture");
        fs::write(plain.with_file_name("usage-000002.jsonl"), GATEWAY_ROW).unwrap();
        check_model(home, "group/auto");
    }

    #[test]
    fn rotation_between_discovery_and_open_cannot_make_a_duplicate_unique() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap();
        let current = ledger_path(home, false);
        let first = archive(home, GATEWAY_ROW);
        fs::write(&current, GATEWAY_ROW).unwrap();
        let parts = ledger_parts(&current).unwrap();
        fs::rename(&current, first.with_file_name("usage-000002.jsonl")).unwrap();
        fs::write(&current, "").unwrap();

        let wanted = HashMap::from([("response-a".to_string(), Some(0))]);
        assert!(read_parts(&current, &parts, &wanted).is_err());
        check_model(home, "group/auto");
    }

    #[test]
    fn archived_rows_require_valid_counters_and_an_intact_stream() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap();
        archive(home, &GATEWAY_ROW.replace("100", "99"));
        check_model(home, "group/auto");

        let path = archive(home, GATEWAY_ROW);
        let mut data = std::fs::read(&path).unwrap();
        data.pop();
        std::fs::write(&path, data).unwrap();
        check_model(home, "group/auto");

        // A damaged archive might hide a conflicting ID in a later row.
        std::fs::write(ledger_path(home, false), GATEWAY_ROW).unwrap();
        std::fs::write(&path, b"not gzip").unwrap();
        check_model(home, "group/auto");
    }

    #[cfg(unix)]
    #[test]
    fn skip_symlinked_ledgers_and_archive_directories() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap();
        let current = ledger_path(home, false);
        let path = archive(home, GATEWAY_ROW);
        let original = tmp.path().join("original.gz");
        std::fs::rename(&path, &original).unwrap();
        symlink(&original, &path).unwrap();
        check_model(home, "group/auto");
        std::fs::remove_file(&path).unwrap();
        let raw = tmp.path().join("original.jsonl");
        std::fs::write(&raw, GATEWAY_ROW).unwrap();
        symlink(&raw, &current).unwrap();
        check_model(home, "group/auto");
        std::fs::remove_file(&current).unwrap();

        std::fs::rename(original, &path).unwrap();
        let archive_dir = path.parent().unwrap();
        let moved = tmp.path().join("other");
        std::fs::rename(archive_dir, &moved).unwrap();
        symlink(&moved, archive_dir).unwrap();
        check_model(home, "group/auto");
        std::fs::write(&current, GATEWAY_ROW).unwrap();
        check_model(home, "gpt-fixture");
    }

    #[test]
    fn archived_omp_response_preserves_direct_model_without_a_match() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap();
        let mut message = UnifiedMessage::new(
            "omp",
            "channel/fixture",
            "gateway",
            "session",
            1,
            TokenBreakdown {
                input: 100,
                output: 20,
                ..Default::default()
            },
            0.0,
        );
        message.dedup_key = Some("omp:response:response-a".into());
        let mut messages = [message];
        assert_eq!(attribute_omp_responses(home, false, &mut messages), 0);
        assert_eq!(messages[0].model_id, "channel/fixture");
        archive(
            home,
            &GATEWAY_ROW
                .replace("codex", "omp")
                .replace("group/auto", "channel/fixture"),
        );
        assert_eq!(attribute_omp_responses(home, false, &mut messages), 1);
        assert_eq!(messages[0].model_id, "gpt-fixture");
        assert_eq!(messages[0].tokens.total(), 120);
    }

    #[test]
    fn t3_codex_requires_same_response_native_session_and_counts() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().to_str().unwrap();
        let path = ledger_path(root, false);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let thread = "00000000-0000-7000-8000-000000000001";
        let rollout = home
            .path()
            .join(format!("rollout-2026-01-02T14-00-01-{thread}.jsonl"));
        let parse = |id: &str| {
            let rows = [
                serde_json::json!({"type":"session_meta","payload":{"id":id}}),
                serde_json::json!({"type":"turn_context","payload":{"turn_id":"t","model":"group/auto"}}),
                serde_json::json!({"type":"token_usage_record","payload":{"thread_id":id,"turn_id":"t","response_id":"resp-1","usage":{"input_tokens":100,"output_tokens":20}}}),
                serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":20}}}}),
            ];
            let text = rows.map(|row| row.to_string()).join("\n");
            fs::write(&rollout, format!("{text}\n")).unwrap();
            let items = crate::sessions::codex::parse_codex_file(&rollout);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].codex_response_id.as_deref(), Some("resp-1"));
            items
        };
        let original = parse(thread);
        let row = serde_json::json!({"agent":"t3code","native_session":thread,
            "response_id":"resp-1","provider":"gateway","served":"served-model",
            "req":"group/auto","in":100,"out":20,"status":200});
        for (field, value, expected) in [
            ("native_session", serde_json::json!(thread), 1),
            (
                "native_session",
                serde_json::json!("00000000-0000-7000-8000-000000000002"),
                0,
            ),
            ("native_session", serde_json::Value::Null, 0),
            ("response_id", serde_json::json!("unrelated"), 0),
            ("out", serde_json::json!(21), 0),
            ("session", serde_json::json!("conflict"), 0),
            ("agent", serde_json::json!("other"), 0),
        ] {
            let mut record = row.clone();
            record[field] = value;
            std::fs::write(&path, record.to_string()).unwrap();
            let mut data = original.clone();
            assert_eq!(
                attribute_codex_responses(root, false, &mut data, &HashSet::new()),
                expected
            );
            assert_eq!(data[0].model_id == "served-model", expected == 1);
            assert_eq!(data[0].tokens.total(), 120);
        }
        fs::write(&path, row.to_string()).unwrap();
        let mut conflicting = parse("00000000-0000-7000-8000-000000000002");
        assert_eq!(
            attribute_codex_responses(root, false, &mut conflicting, &HashSet::new()),
            0
        );
        assert_eq!(conflicting[0].model_id, "group/auto");
    }

    #[test]
    fn fallback_usage_key_does_not_supply_a_response_id() {
        let mut message = UnifiedMessage::new(
            "codex",
            "group/auto",
            "openai",
            "session",
            1,
            TokenBreakdown::default(),
            0.0,
        );
        message.dedup_key = Some("codex:usage-record:session:123:500:40:200:10".into());
        assert_eq!(codex_response_id(&message), None);
        message.dedup_key = Some("codex:usage-record:session:resp-123".into());
        assert_eq!(codex_response_id(&message), Some("resp-123"));
    }

    #[test]
    fn codex_duplicate_response_stays_ambiguous_when_opencodex_claims_one_copy() {
        let home = tempfile::tempdir().unwrap();
        let path = ledger_path(home.path().to_str().unwrap(), false);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, r#"{"agent":"codex","response_id":"id","provider":"openai","req":"group/auto","served":"gpt-fixture","in":100,"out":20,"status":200}"#).unwrap();
        let mut row = UnifiedMessage::new(
            "codex",
            "group/auto",
            "openai",
            "session",
            1,
            TokenBreakdown {
                input: 100,
                output: 20,
                ..Default::default()
            },
            0.0,
        );
        row.codex_response_id = Some("id".into());
        for claims in [HashSet::new(), HashSet::from([0]), HashSet::from([1])] {
            let mut rows = vec![row.clone(), row.clone()];
            assert_eq!(
                attribute_codex_responses(home.path().to_str().unwrap(), false, &mut rows, &claims),
                0
            );
            assert!(rows.iter().all(|row| row.model_id == "group/auto"));
        }
    }

    #[test]
    fn omp_response_id_extraction() {
        let mut message = UnifiedMessage::new(
            "omp",
            "auto",
            "omp",
            "session",
            1,
            TokenBreakdown::default(),
            0.0,
        );
        message.dedup_key = Some("omp:response:resp-omp-42".into());
        assert_eq!(omp_response_id(&message), Some("resp-omp-42"));

        message.dedup_key = Some("omp:message:b2:12345:omp:auto:10:20:0:0".into());
        assert_eq!(omp_response_id(&message), None);

        message.client = "codex".into();
        message.dedup_key = Some("omp:response:resp-omp-42".into());
        assert_eq!(omp_response_id(&message), None);

        message.client = "omp".into();
        message.model_attribution_conflicted = true;
        assert_eq!(omp_response_id(&message), None);
    }

    #[test]
    fn duplicate_omp_client_candidates_are_rejected() {
        let temp_home = tempfile::TempDir::new().unwrap();
        let ledger_dir = temp_home.path().join(".config/magpie");
        std::fs::create_dir_all(&ledger_dir).unwrap();
        std::fs::write(
            ledger_dir.join("usage.jsonl"),
            r#"{"agent":"omp","response_id":"dup-resp","provider":"anthropic","served":"claude-sonnet-4-5","req":"group/auto","in":100,"out":50,"status":200}"#
        ).unwrap();

        let mut msg1 = UnifiedMessage::new(
            "omp",
            "group/auto",
            "omp",
            "session-1",
            1,
            TokenBreakdown {
                input: 100,
                output: 50,
                ..Default::default()
            },
            0.0,
        );
        msg1.dedup_key = Some("omp:response:dup-resp".into());

        let mut msg2 = UnifiedMessage::new(
            "omp",
            "group/auto",
            "omp",
            "session-2",
            1,
            TokenBreakdown {
                input: 100,
                output: 50,
                ..Default::default()
            },
            0.0,
        );
        msg2.dedup_key = Some("omp:response:dup-resp".into());

        let mut messages = vec![msg1, msg2];
        let count =
            attribute_omp_responses(temp_home.path().to_str().unwrap(), false, &mut messages);
        assert_eq!(
            count, 0,
            "duplicate client candidates must not be attributed"
        );
        assert_eq!(messages[0].model_id, "group/auto");
        assert_eq!(messages[1].model_id, "group/auto");
    }
}
