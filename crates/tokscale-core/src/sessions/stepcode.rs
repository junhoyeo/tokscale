//! Step Code v3 session transcripts written by its desktop and CLI session
//! manager. Billing follows Step's `usage-totals.ts` and `activity-engine.ts`
//! rather than Pi-family defaults.

use super::utils::{
    back_anchor_timestamp, for_each_json_line_with_bytes, parse_json_line, parse_timestamp_value,
};
use super::{
    normalize_workspace_key, workspace_label_from_key, BillingIdentityOrigin, UnifiedMessage,
};
use crate::provider_identity::inferred_provider_from_model;
use crate::TokenBreakdown;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::Path;

const CLIENT: &str = "stepcode";
const AUXILIARY_MODEL: &str = "tools/summaries";
const SUPPORTED_SESSION_VERSION: u64 = 3;
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionHeader {
    #[serde(rename = "type")]
    kind: String,
    version: u64,
    id: String,
    cwd: Option<String>,
    parent_session_id: Option<String>,
}

// Typed structs skip multi-MB `message.content`, `summary`, and unknown
// `custom.data` fields via serde's `IgnoredAny`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEntry {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    timestamp: Option<Value>,
    name: Option<String>,
    custom_type: Option<String>,
    imported: Option<Value>,
    usage: Option<RawUsage>,
    message: Option<RawMessage>,
    data: Option<RawData>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMessage {
    role: Option<String>,
    api: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    response_model: Option<String>,
    response_id: Option<String>,
    timestamp: Option<Value>,
    duration_ms: Option<i64>,
    usage: Option<RawUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawData {
    session_id: Option<String>,
    parent_cwd: Option<String>,
    // `step.usage_lineage` uses integer `1`; `step-auto-clm-usage` uses `"1.0"`.
    version: Option<Value>,
    origins: Option<HashMap<String, Value>>,
    started_at: Option<Value>,
    usage: Option<RawUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawUsage {
    input: Option<i64>,
    output: Option<i64>,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
    cache_write_1h: Option<i64>,
}

fn nonblank(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

fn parse_usage(u: Option<&RawUsage>) -> Option<TokenBreakdown> {
    let u = u?;
    let (input, output, cache_read, cache_write) =
        (u.input?, u.output?, u.cache_read?, u.cache_write?);
    if input < 0 || output < 0 || cache_read < 0 || cache_write < 0 {
        return None;
    }
    let total = input
        .checked_add(output)?
        .checked_add(cache_read)?
        .checked_add(cache_write)?;
    if total == 0 || total > MAX_SAFE_INTEGER {
        return None;
    }
    // `cacheWrite1h` is a subset of `cacheWrite`; `reasoning` is a subset of `output`.
    Some(TokenBreakdown {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: u
            .cache_write_1h
            .filter(|&n| n > 0)
            .unwrap_or(0)
            .min(cache_write),
        reasoning: 0,
    })
}

struct PendingRow {
    entry_id: Option<String>,
    maintenance_session: Option<String>,
    message: UnifiedMessage,
}

/// Parse one Step Code v3 session JSONL transcript into deduplicable messages.
pub fn parse_stepcode_file(path: &Path) -> Vec<UnifiedMessage> {
    let (mut owner, mut header_cwd, mut parent_session_id) = (None, None, None);
    let (mut title, mut parent_cwd, mut seen_owned_cap) = (None, None, false);
    let mut origins: HashMap<String, (String, Option<String>)> = HashMap::new();
    let mut rows = Vec::new();
    let (mut buffer, mut pending_turn) = (Vec::with_capacity(4096), false);

    for_each_json_line_with_bytes(path, &mut |line| {
        if !line.valid_utf8 {
            return if owner.is_none() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            };
        }
        if owner.is_none() {
            let Some(hdr) =
                parse_json_line::<SessionHeader>(line.trimmed, &mut buffer).filter(|h| {
                    h.kind == "session"
                        && h.version == SUPPORTED_SESSION_VERSION
                        && nonblank(Some(&h.id)).is_some()
                })
            else {
                return ControlFlow::Break(());
            };
            owner = nonblank(Some(&hdr.id)).map(str::to_owned);
            header_cwd = nonblank(hdr.cwd.as_deref()).map(str::to_owned);
            parent_session_id = nonblank(hdr.parent_session_id.as_deref()).map(str::to_owned);
            return ControlFlow::Continue(());
        }

        let Some(entry) = parse_json_line::<RawEntry>(line.trimmed, &mut buffer) else {
            return ControlFlow::Continue(());
        };
        let session_owner = owner.as_deref().unwrap();
        let kind = entry.kind.as_str();
        let msg = entry.message.as_ref();
        let data = entry.data.as_ref();
        let custom_type = entry.custom_type.as_deref();

        let imported = msg.and_then(|m| m.api.as_deref()) == Some("imported")
            || entry.imported.as_ref().is_some_and(|m| {
                ["source", "sessionId", "itemId"]
                    .into_iter()
                    .all(|k| nonblank(m.get(k).and_then(Value::as_str)).is_some())
            });
        if imported {
            return ControlFlow::Continue(());
        }

        if kind == "session_info" {
            if let Some(name) = entry.name.as_deref() {
                title = nonblank(Some(name)).map(str::to_owned);
            }
            return ControlFlow::Continue(());
        }

        if let Some(d) =
            data.filter(|d| kind == "custom" && d.session_id.as_deref() == Some(session_owner))
        {
            match custom_type {
                Some("step.activity_capabilities") if !seen_owned_cap => {
                    seen_owned_cap = true;
                    parent_cwd = nonblank(d.parent_cwd.as_deref()).map(str::to_owned);
                }
                Some("step.usage_lineage")
                    if d.version.as_ref().and_then(Value::as_u64) == Some(1) =>
                {
                    for (id, o) in d.origins.iter().flatten() {
                        if let (Some(key), Some(sid), Some(cwd), Some("user" | "subagent")) = (
                            nonblank(Some(id)),
                            nonblank(o["sessionId"].as_str()),
                            o["cwd"].as_str(),
                            o["role"].as_str(),
                        ) {
                            origins.insert(
                                key.to_owned(),
                                (sid.to_owned(), nonblank(Some(cwd)).map(str::to_owned)),
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        let role = msg.and_then(|m| m.role.as_deref());
        if kind == "message" && role == Some("user") {
            pending_turn = true;
            return ControlFlow::Continue(());
        }

        let assistant = kind == "message" && role == Some("assistant");
        let auto_clm = kind == "custom" && custom_type == Some("step-auto-clm-usage");
        let usage = match (kind, role) {
            ("message", Some("assistant" | "toolResult")) => msg.and_then(|m| m.usage.as_ref()),
            ("compaction" | "branch_summary", _) => entry.usage.as_ref(),
            _ if auto_clm => data.and_then(|d| d.usage.as_ref()),
            _ => return ControlFlow::Continue(()),
        };
        let duration_ms = assistant
            .then(|| msg.and_then(|m| m.duration_ms))
            .flatten()
            .filter(|&d| d > 0);
        let base_ts = [
            auto_clm
                .then(|| data.and_then(|d| d.started_at.as_ref()))
                .flatten(),
            entry.timestamp.as_ref(),
            msg.and_then(|m| m.timestamp.as_ref()),
        ]
        .into_iter()
        .flatten()
        .find(|v| !v.is_null())
        .and_then(parse_timestamp_value);
        // Match `pi.rs`: anchor timed assistant spans at request start so
        // `sessionize` does not project `[end, end + duration_ms]` forward.
        let timestamp = match duration_ms {
            Some(dur) => msg
                .and_then(|m| m.timestamp.as_ref())
                .and_then(parse_timestamp_value)
                .or_else(|| base_ts.map(|end| back_anchor_timestamp(end, dur))),
            None => base_ts,
        };
        let (Some(tokens), Some(timestamp)) = (parse_usage(usage), timestamp) else {
            return ControlFlow::Continue(());
        };

        let recorded_provider = assistant
            .then(|| msg.and_then(|m| nonblank(m.provider.as_deref())))
            .flatten()
            .filter(|p| !p.eq_ignore_ascii_case("unknown"));
        let model = if assistant {
            msg.and_then(|m| {
                nonblank(m.response_model.as_deref()).or_else(|| nonblank(m.model.as_deref()))
            })
            .unwrap_or("unknown")
        } else {
            AUXILIARY_MODEL
        };
        // Mark auxiliary rows `unpriced` so pricing lookup never strips
        // `"tools/"` and fuzzy-matches `"summaries"`.
        let provider = if assistant {
            recorded_provider
                .or_else(|| inferred_provider_from_model(model))
                .unwrap_or("unknown")
        } else {
            "unpriced"
        };

        let entry_id = nonblank(entry.id.as_deref());
        // Follow `pi.rs` fork-dedup keys: prefer `responseId`, else a
        // content-anchored composite key so copied fork records collapse
        // across files whether or not a lineage manifest is present.
        let dedup_key = assistant
            .then(|| msg.and_then(|m| nonblank(m.response_id.as_deref())))
            .flatten()
            .map(|rid| format!("{CLIENT}:response:{rid}"))
            .or_else(|| {
                let rk = if auto_clm {
                    "step-auto-clm-usage"
                } else if role == Some("toolResult") {
                    "toolResult"
                } else {
                    kind
                };
                entry_id.map(|id| {
                    format!(
                        "{CLIENT}:{rk}:{id}:{timestamp}:{provider}:{model}:{}:{}:{}:{}",
                        tokens.input, tokens.output, tokens.cache_read, tokens.cache_write
                    )
                })
            });

        // Never trust Step's `usage.cost.total` as provider-reported.
        let mut unified = UnifiedMessage::new_with_dedup(
            CLIENT,
            model,
            provider,
            session_owner,
            timestamp,
            tokens,
            0.0,
            dedup_key,
        )
        .with_billing(recorded_provider, BillingIdentityOrigin::ExplicitRecord);
        if assistant {
            unified.is_turn_start = std::mem::take(&mut pending_turn);
            unified.duration_ms = duration_ms;
        }

        rows.push(PendingRow {
            entry_id: entry_id.map(str::to_owned),
            maintenance_session: auto_clm
                .then(|| data.and_then(|d| d.session_id.clone()).unwrap_or_default()),
            message: unified,
        });
        ControlFlow::Continue(())
    });

    let Some(owner) = owner else {
        return Vec::new();
    };
    let effective_cwd = parent_cwd.or(header_cwd);
    let mut seen = HashSet::new();

    rows.into_iter()
        .filter_map(|row| {
            let origin = row.entry_id.as_deref().and_then(|id| origins.get(id));
            let identity = origin.map_or(owner.as_str(), |(sid, _)| sid.as_str());
            let cwd = origin.map_or(effective_cwd.as_deref(), |(_, cwd)| cwd.as_deref());
            if row
                .maintenance_session
                .as_deref()
                .is_some_and(|id| id != identity)
            {
                return None;
            }
            let mut msg = row.message;
            if let Some(key) = msg.dedup_key.as_ref() {
                if !seen.insert(key.clone()) {
                    return None;
                }
            }
            msg.session_id = identity.into();
            let workspace = cwd.and_then(normalize_workspace_key);
            let label = workspace.as_deref().and_then(workspace_label_from_key);
            msg.set_workspace(workspace, label);
            if identity == owner {
                msg.session_title = title.as_deref().map(Into::into);
                msg.parent_session_id = parent_session_id.as_deref().map(Into::into);
            }
            Some(msg)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CostSource;
    use std::io::Write;

    fn parse_bytes(content: &[u8]) -> Vec<UnifiedMessage> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(content).unwrap();
        parse_stepcode_file(file.path())
    }

    #[test]
    fn accounting_contract_and_imports() {
        let rows = parse_bytes(
            br#"{"type":"session","version":3,"id":"s1","cwd":"/work/app"}
{"type":"message","id":"u1","timestamp":"2026-12-30T10:00:00Z","message":{"role":"user","usage":{"input":99,"output":99,"cacheRead":0,"cacheWrite":0}}}
{"type":"message","id":"imp1","timestamp":"2026-12-30T10:00:10Z","imported":{"source":"codex","sessionId":"ext","itemId":"1"},"message":{"role":"assistant","model":"gpt-5","usage":{"input":10,"output":20,"cacheRead":0,"cacheWrite":0}}}
{"type":"message","id":"imp2","timestamp":"2026-12-30T10:00:20Z","message":{"role":"assistant","api":"imported","model":"gpt-5","usage":{"input":10,"output":20,"cacheRead":0,"cacheWrite":0}}}
{"type":"message","id":"a1","timestamp":"2026-12-30T10:01:00Z","imported":false,"message":{"role":"assistant","provider":"openrouter","model":"auto","responseModel":"step-3.5-flash","durationMs":1234,"content":"ignored","usage":{"input":100,"output":60,"cacheRead":30,"cacheWrite":10,"cacheWrite1h":15,"reasoning":20,"totalTokens":999,"cost":{"total":0.01}}}}
{"type":"message","id":"bad1","timestamp":"2026-12-30T10:01:01Z","message":{"role":"assistant","model":"m","usage":{"input":-1,"output":1,"cacheRead":0,"cacheWrite":0}}}
{"type":"message","id":"bad2","timestamp":"2026-12-30T10:01:02Z","message":{"role":"assistant","model":"m","usage":{"input":1,"output":1,"cacheRead":0}}}
{"type":"message","id":"bad3","timestamp":"2026-12-30T10:01:03Z","message":{"role":"assistant","model":"m","usage":{"input":9007199254740991,"output":1,"cacheRead":0,"cacheWrite":0}}}
{"type":"message","id":"zero","timestamp":"2026-12-30T10:01:05Z","message":{"role":"assistant","model":"m","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.05}}}}
{"type":"custom","customType":"step-auto-clm-usage","id":"bad-ts","timestamp":"2026-12-30T10:01:06Z","data":{"sessionId":"s1","startedAt":"","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0}}}
not json
{"type":"message","id":"t0","timestamp":"2026-12-30T10:01:30Z","message":{"role":"toolResult"}}
{"type":"message","id":"t1","timestamp":1767088920000,"message":{"role":"toolResult","usage":{"input":5,"output":2,"cacheRead":0,"cacheWrite":0}}}
{"type":"compaction","id":"c1","timestamp":"2026-12-30T10:03:00Z","usage":{"input":20,"output":3,"cacheRead":0,"cacheWrite":0}}
{"type":"branch_summary","id":"b1","timestamp":"2026-12-30T10:04:00Z","usage":{"input":10,"output":1,"cacheRead":0,"cacheWrite":0}}
{"type":"custom","customType":"step-auto-clm-usage","id":"m-ok","timestamp":"2026-12-31T00:00:05Z","data":{"version":"1.0","sessionId":"s1","startedAt":"2026-12-30T23:59:50Z","usage":{"input":30,"output":5,"cacheRead":0,"cacheWrite":0}}}
{"type":"custom","customType":"step-auto-clm-usage","id":"m-bad","timestamp":"2026-12-30T10:06:00Z","data":{"sessionId":"other","usage":{"input":99,"output":99,"cacheRead":0,"cacheWrite":0}}}
{"type":"usage","id":"pi-gen","timestamp":"2026-12-30T10:07:00Z","usage":{"input":1,"output":2,"cacheRead":3,"cacheWrite":4}}
{"type":"session_info","id":"si1","name":"My Session"}
{"type":"session_info","id":"si2"}
{"type":"session_info","id":"si3","imported":{"source":"codex","sessionId":"ext","itemId":"2"},"name":"Imported Title"}"#,
        );
        let totals: Vec<i64> = rows.iter().map(|r| r.tokens.total()).collect();
        assert_eq!(totals, vec![200, 7, 23, 11, 35]);
        assert_eq!(rows.iter().map(|r| r.message_count).sum::<i32>(), 5);
        assert_eq!(rows.iter().filter(|r| r.is_turn_start).count(), 1);
        assert_eq!(
            (
                rows[0].model_id.as_str(),
                rows[0].provider_id.as_str(),
                rows[0].billing_identity.id(),
                rows[0].tokens.cache_write_1h,
                rows[0].tokens.reasoning,
                rows[0].duration_ms,
                rows[0].cost,
                rows[0].cost_source,
                rows[0].session_title.as_deref(),
            ),
            (
                "step-3.5-flash",
                "openrouter",
                Some("openrouter"),
                10,
                0,
                Some(1234),
                0.0,
                CostSource::Unknown,
                Some("My Session"),
            )
        );
        // Timed assistant without `message.timestamp` is back-anchored by `duration_ms`.
        assert_eq!(
            rows[0].timestamp,
            chrono::DateTime::parse_from_rfc3339("2026-12-30T10:01:00Z")
                .unwrap()
                .timestamp_millis()
                - 1234
        );
        assert!(rows[1..].iter().all(|r| r.model_id == AUXILIARY_MODEL
            && r.provider_id == "unpriced"
            && r.message_count == 1
            && !r.is_turn_start));
        assert_eq!(rows[1].timestamp, 1767088920000);
        assert_eq!(
            rows[4].timestamp,
            chrono::DateTime::parse_from_rfc3339("2026-12-30T23:59:50Z")
                .unwrap()
                .timestamp_millis()
        );

        // `message.timestamp` fallback, blank id -> None key, cleared title, mid-file invalid UTF-8, non-v3 rejection.
        let fallback = parse_bytes(
            b"{\"type\":\"session\",\"version\":3,\"id\":\"s2\"}\n\xff\xfe\n{\"type\":\"message\",\"id\":\"  \",\"message\":{\"role\":\"assistant\",\"provider\":\"unknown\",\"model\":\"claude-sonnet-4\",\"timestamp\":1767088800000,\"usage\":{\"input\":1,\"output\":1,\"cacheRead\":0,\"cacheWrite\":0}}}\n{\"type\":\"session_info\",\"id\":\"si1\",\"name\":\"Old\"}\n{\"type\":\"session_info\",\"id\":\"si2\",\"name\":\"\"}\n",
        );
        assert_eq!(
            (
                fallback.len(),
                fallback[0].provider_id.as_str(),
                fallback[0].timestamp,
                fallback[0].dedup_key.as_deref(),
                fallback[0].session_title.as_deref(),
            ),
            (1, "anthropic", 1767088800000, None, None)
        );
        assert!(parse_bytes(b"{\"type\":\"session\",\"version\":2,\"id\":\"v2\"}\n{\"type\":\"message\",\"id\":\"x\",\"timestamp\":\"2026-12-30T10:00:00Z\",\"message\":{\"role\":\"assistant\",\"model\":\"m\",\"usage\":{\"input\":1,\"output\":1,\"cacheRead\":0,\"cacheWrite\":0}}}").is_empty());
    }

    #[test]
    fn lineage_subagent_and_dedup_keys() {
        let m1 = r#"{"type":"message","id":"e1","timestamp":"2026-12-30T10:01:00Z","message":{"role":"assistant","model":"m","usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0}}}"#;
        let m1_resp = r#"{"type":"message","id":"e1","timestamp":"2026-12-30T10:01:00Z","message":{"role":"assistant","model":"m","responseId":"resp-9","usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0}}}"#;
        let t_resp = r#"{"type":"message","id":"e1","timestamp":"2026-12-30T10:01:00Z","message":{"role":"toolResult","responseId":"resp-9","usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0}}}"#;
        let clm_parent = r#"{"type":"custom","customType":"step-auto-clm-usage","id":"clm1","timestamp":"2026-12-30T10:01:30Z","data":{"sessionId":"gp","usage":{"input":4,"output":1,"cacheRead":0,"cacheWrite":0}}}"#;
        let m2 = r#"{"type":"message","id":"e2","timestamp":"2026-12-30T10:02:00Z","message":{"role":"assistant","model":"m","responseId":"   ","usage":{"input":20,"output":5,"cacheRead":0,"cacheWrite":0}}}"#;

        let parent = parse_bytes(
            [
                r#"{"type":"session","version":3,"id":"gp","cwd":"/gp"}"#,
                m1,
            ]
            .join("\n")
            .as_bytes(),
        );
        let fork = parse_bytes(
            [
                r#"{"type":"session","version":3,"id":"mfork","cwd":"/fork"}"#,
                m1,
                clm_parent,
                m2,
                r#"{"type":"session_info","id":"si","name":"Fork Title"}"#,
                r#"{"type":"custom","customType":"step.usage_lineage","id":"bad-owner","data":{"version":1,"sessionId":"other","origins":{"e2":{"sessionId":"gp","cwd":"/gp","role":"user"}}}}"#,
                r#"{"type":"custom","customType":"step.usage_lineage","id":"l0","data":{"version":1,"sessionId":"mfork","origins":{"bad":null,"e1":{"sessionId":"gp","cwd":"","role":"user"},"clm1":{"sessionId":"gp","cwd":"/gp","role":"user"},"e2":{"sessionId":"gp","cwd":"/gp","role":"invalid"}}}}"#,
            ]
            .join("\n")
            .as_bytes(),
        );
        let keys = parse_bytes(
            [
                r#"{"type":"session","version":3,"id":"k1"}"#,
                m1_resp,
                t_resp,
            ]
            .join("\n")
            .as_bytes(),
        );
        let sub = parse_bytes(
            [
                r#"{"type":"session","version":3,"id":"sub-1","parentSessionId":"gp","cwd":"/sub"}"#,
                m2,
                r#"{"type":"custom","customType":"step.activity_capabilities","id":"c0","data":{"sessionId":"other","parentCwd":"/wrong"}}"#,
                r#"{"type":"custom","customType":"step.activity_capabilities","id":"c1","data":{"sessionId":"sub-1","parentCwd":"/parent-proj"}}"#,
                r#"{"type":"custom","customType":"step.activity_capabilities","id":"c2","data":{"sessionId":"sub-1","parentCwd":"/later-ignored"}}"#,
            ]
            .join("\n")
            .as_bytes(),
        );

        assert_eq!(parent[0].dedup_key, fork[0].dedup_key);
        assert_eq!(
            keys[0].dedup_key.as_deref(),
            Some("stepcode:response:resp-9")
        );
        assert!(keys[1]
            .dedup_key
            .as_deref()
            .unwrap()
            .starts_with("stepcode:toolResult:e1:"));
        assert_eq!(fork.len(), 3);
        assert_eq!(
            (
                fork[0].session_id.as_str(),
                fork[0].workspace_key.as_deref(),
                fork[0].session_title.as_deref(),
                fork[1].session_id.as_str(),
                fork[2].session_id.as_str(),
                fork[2].session_title.as_deref(),
            ),
            ("gp", None, None, "gp", "mfork", Some("Fork Title"))
        );
        assert_eq!(
            (
                sub[0].workspace_key.as_deref(),
                sub[0].parent_session_id.as_deref(),
            ),
            (Some("/parent-proj"), Some("gp"))
        );
    }
}
