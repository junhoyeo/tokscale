//! Horon Agent session event log parser.
//!
//! [Horon Agent](https://github.com/horon-ai/agent) persists one append-only
//! JSONL event log per session under `~/.horon/sessions/<session_id>/events.jsonl`
//! (`$HORON_HOME/sessions/<session_id>/events.jsonl` when `HORON_HOME` is set).
//!
//! # Event Kinds and Token Semantics
//!
//! - **`session_created` / `metadata_changed`**: carry the complete session
//!   metadata snapshot (`model`, `provider_key`, `working_dir`, `custom_title`,
//!   `title`, `parent_id`). Tracking them in stream order keeps mid-session
//!   model/provider switches accurate for subsequent messages.
//! - **`message_appended`**: assistant replies carry `token_usage`
//!   (`prompt_tokens`, `input_tokens`, `output_tokens`,
//!   `cache_read_input_tokens`, `cache_creation_input_tokens`). Horon resolves
//!   `prompt_tokens` per request as the full prompt size across both
//!   cache-inclusive (OpenAI, Codex, Gemini, OpenAI-compatible gateways) and
//!   cache-exclusive (Anthropic) providers, so subtracting
//!   `cache_read + cache_write` from `prompt_tokens` yields exclusive uncached
//!   input tokens for every provider shape without double-counting cached reads.
//!   Older rows without `prompt_tokens` fall back to Horon's own provider cache
//!   accounting heuristic. Imported external transcripts store
//!   `token_usage: None` and are skipped naturally.
//! - **`compacted`**: records the separate LLM summary completion call
//!   (`input_tokens`, `output_tokens`, `provider`, `model`) when positive
//!   tokens were spent. Tokenless or emergency compactions are skipped.
//! - **Externalized blobs (`payload_ref`)**: payloads exceeding Horon's 8 MiB
//!   inline limit omit `payload` and point to a blob file; in practice these
//!   are oversized user tool outputs without `token_usage`, so rows without an
//!   inline `payload` are skipped safely.
//!
//! # Deduplication
//!
//! Horon's event store can replay existing messages under new `event_id`s
//! during in-session branch rewrites or when a forked session inherits parent
//! history (`inherit_history_before`), while preserving the original stable
//! `message.id`. Keying assistant rows on `horon:msg:<message_id>` (falling
//! back to `horon:event:<event_id>`) and compaction calls on
//! `horon:compacted:<event_id>` collapses both intra-session replays and
//! cross-session forks first-wins while keeping the original timestamp.

use super::utils::{
    back_anchor_timestamp, file_modified_timestamp_ms, lossy_lines, parse_timestamp_str,
};
use super::{
    normalize_workspace_key, workspace_label_from_key, BillingIdentity, BillingIdentityOrigin,
    SharedStr, UnifiedMessage,
};
use crate::{provider_identity, TokenBreakdown};
use serde::Deserialize;
use std::collections::HashSet;
use std::io::BufReader;
use std::path::Path;

#[derive(Debug, Deserialize)]
struct HoronEventEnvelope {
    #[serde(default)]
    schema_version: Option<u64>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    event_id: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
    kind: String,
    #[serde(default)]
    payload: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct HoronSessionCreatedPayload {
    #[serde(default)]
    branch_root: bool,
    #[serde(default)]
    metadata: Option<HoronSessionMetadata>,
}

#[derive(Debug, Deserialize)]
struct HoronMetadataChangedPayload {
    #[serde(default)]
    metadata: Option<HoronSessionMetadata>,
}

#[derive(Debug, Default, Deserialize)]
struct HoronSessionMetadata {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    provider_key: Option<String>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    custom_title: Option<String>,
    #[serde(default)]
    parent_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HoronMessageAppendedPayload {
    message: HoronStoredMessage,
}

#[derive(Debug, Deserialize)]
struct HoronStoredMessage {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    content: Vec<HoronContentBlock>,
    #[serde(default)]
    display_role: Option<serde_json::Value>,
    #[serde(default)]
    turn_start: bool,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    tool_duration_ms: Option<i64>,
    #[serde(default)]
    token_usage: Option<HoronTokenUsage>,
}

#[derive(Debug, Deserialize)]
struct HoronContentBlock {
    #[serde(rename = "type", default)]
    block_type: String,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct HoronTokenUsage {
    #[serde(default)]
    prompt_tokens: Option<i64>,
    #[serde(default)]
    input_tokens: Option<i64>,
    #[serde(default)]
    output_tokens: Option<i64>,
    #[serde(default)]
    cache_read_input_tokens: Option<i64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<i64>,
    #[serde(default)]
    reasoning_tokens: Option<i64>,
    #[serde(default)]
    reasoning_output_tokens: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct HoronCompactedPayload {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    input_tokens: Option<i64>,
    #[serde(default)]
    output_tokens: Option<i64>,
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

fn resolve_provider_id(raw_provider_key: Option<&str>, model: &str) -> String {
    if let Some(raw) = non_empty_trimmed(raw_provider_key) {
        let lower = raw.to_ascii_lowercase();
        if lower != "unknown" {
            return match lower.as_str() {
                "claude" => "anthropic".to_string(),
                "codex" => "openai".to_string(),
                _ => provider_identity::canonical_provider(raw).unwrap_or_else(|| raw.to_string()),
            };
        }
    }

    provider_identity::inferred_provider_from_model(model)
        .unwrap_or("horon")
        .to_string()
}

/// Mirror Horon's own `effective_context_tokens_from_usage_with` heuristic for
/// legacy records that predate `prompt_tokens`.
fn uses_split_cache_accounting(
    raw_provider_key: Option<&str>,
    reported_input: i64,
    cache_read: i64,
    cache_write: i64,
) -> bool {
    const SUBSET_PROVIDERS: &[&str] = &[
        "openai",
        "codex",
        "deepseek",
        "xai",
        "grok",
        "kimi",
        "qwen",
        "openrouter",
        "command-code",
        "nous",
        "github-copilot",
        "copilot",
        "gemini",
        "google",
        "magpie",
    ];

    let provider_lower = raw_provider_key
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if SUBSET_PROVIDERS
        .iter()
        .any(|needle| provider_lower.contains(needle))
    {
        return false;
    }

    provider_lower.contains("anthropic")
        || provider_lower.contains("claude")
        || cache_write > 0
        || cache_read > reported_input
}

fn normalize_message_tokens(
    usage: &HoronTokenUsage,
    raw_provider_key: Option<&str>,
) -> TokenBreakdown {
    let cache_read = usage.cache_read_input_tokens.unwrap_or(0).max(0);
    let cache_write = usage.cache_creation_input_tokens.unwrap_or(0).max(0);
    let cache_total = cache_read.saturating_add(cache_write);
    let reported_input = usage.input_tokens.unwrap_or(0).max(0);
    let output = usage.output_tokens.unwrap_or(0).max(0);
    let reasoning = usage
        .reasoning_tokens
        .or(usage.reasoning_output_tokens)
        .unwrap_or(0)
        .max(0);

    let input = if let Some(prompt_tokens) = usage.prompt_tokens.filter(|value| *value >= 0) {
        // `prompt_tokens` is always the full prompt size resolved per request,
        // whether the upstream wire reported cache-inclusive or split input.
        prompt_tokens.saturating_sub(cache_total)
    } else if uses_split_cache_accounting(raw_provider_key, reported_input, cache_read, cache_write)
    {
        reported_input
    } else {
        reported_input.saturating_sub(cache_total)
    };

    TokenBreakdown {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: 0,
        reasoning,
    }
}

/// Whether a user `StoredMessage` starts a user interaction turn rather than
/// carrying only tool results or injected system reminders.
fn carries_user_turn_intent(message: &HoronStoredMessage) -> bool {
    if message.turn_start {
        return true;
    }
    if message.display_role.is_some() {
        return false;
    }

    let mut first_text = true;
    let mut has_media = false;
    let mut has_tool_result = false;
    for block in &message.content {
        match block.block_type.as_str() {
            "text" => {
                let text = block.text.as_deref().unwrap_or("");
                let trimmed = text.trim_start();
                if first_text && trimmed.starts_with("<system-reminder>") {
                    return false;
                }
                first_text = false;
                if !text.is_empty()
                    && !trimmed
                        .starts_with("[Attached image associated with the preceding tool result:")
                {
                    return true;
                }
            }
            "image" | "audio" => has_media = true,
            "tool_result" => has_tool_result = true,
            _ => {}
        }
    }

    has_media && !has_tool_result
}

struct HoronSessionState {
    session_id: String,
    model: Option<String>,
    raw_provider_key: Option<String>,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    session_title: Option<SharedStr>,
    parent_session_id: Option<SharedStr>,
    pending_turn_start: bool,
    seen_user_ids: HashSet<String>,
    seen_dedup_keys: HashSet<String>,
}

impl HoronSessionState {
    fn new(path: &Path) -> Self {
        let fallback_session_id = path
            .parent()
            .and_then(|dir| dir.file_name())
            .and_then(|name| name.to_str())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("horon-session")
            .to_string();

        Self {
            session_id: fallback_session_id,
            model: None,
            raw_provider_key: None,
            workspace_key: None,
            workspace_label: None,
            session_title: None,
            parent_session_id: None,
            pending_turn_start: false,
            seen_user_ids: HashSet::new(),
            seen_dedup_keys: HashSet::new(),
        }
    }

    fn apply_metadata(&mut self, metadata: HoronSessionMetadata) {
        if let Some(model) = non_empty_trimmed(metadata.model.as_deref()) {
            self.model = Some(model.to_string());
        }
        if let Some(provider_key) = non_empty_trimmed(metadata.provider_key.as_deref()) {
            self.raw_provider_key = Some(provider_key.to_string());
        }
        if let Some(working_dir) = non_empty_trimmed(metadata.working_dir.as_deref()) {
            self.workspace_key = normalize_workspace_key(working_dir);
            self.workspace_label = self
                .workspace_key
                .as_deref()
                .and_then(workspace_label_from_key);
        }
        // Prefer user-assigned `custom_title` over auto-generated `title`.
        if let Some(title) = non_empty_trimmed(metadata.custom_title.as_deref())
            .or_else(|| non_empty_trimmed(metadata.title.as_deref()))
        {
            self.session_title = Some(SharedStr::from(title));
        }
        if let Some(parent_id) = non_empty_trimmed(metadata.parent_id.as_deref()) {
            self.parent_session_id = Some(SharedStr::from(parent_id));
        }
    }

    fn apply_common_fields(&self, message: &mut UnifiedMessage) {
        message.session_title = self.session_title.clone();
        message.parent_session_id = self.parent_session_id.clone();
        message.set_workspace(self.workspace_key.clone(), self.workspace_label.clone());
    }
}

/// Parse one Horon Agent session event log (`events.jsonl`).
///
/// Malformed lines, unknown future schema versions (`schema_version > 1`),
/// externalized `payload_ref` rows without inline payloads, zero-token rows,
/// and duplicate message replays are skipped defensively without failing the
/// file.
pub fn parse_horon_file(path: &Path) -> Vec<UnifiedMessage> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };

    let fallback_timestamp = file_modified_timestamp_ms(path);
    let mut state = HoronSessionState::new(path);
    let mut messages = Vec::new();

    for line in lossy_lines(BufReader::new(file)) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(envelope) = serde_json::from_str::<HoronEventEnvelope>(trimmed) else {
            continue;
        };
        if envelope.schema_version.is_some_and(|version| version > 1) {
            continue;
        }
        if let Some(session_id) = non_empty_trimmed(envelope.session_id.as_deref()) {
            if state.session_id != session_id {
                state.session_id = session_id.to_string();
            }
        }
        let Some(payload) = envelope.payload else {
            // Externalized `payload_ref` blob (> 8 MiB); skip without extra I/O.
            continue;
        };

        match envelope.kind.as_str() {
            "session_created" => {
                if let Ok(created) = serde_json::from_value::<HoronSessionCreatedPayload>(payload) {
                    if created.branch_root {
                        state.pending_turn_start = false;
                    }
                    if let Some(metadata) = created.metadata {
                        state.apply_metadata(metadata);
                    }
                }
            }
            "metadata_changed" => {
                if let Ok(changed) = serde_json::from_value::<HoronMetadataChangedPayload>(payload)
                {
                    if let Some(metadata) = changed.metadata {
                        state.apply_metadata(metadata);
                    }
                }
            }
            "message_appended" => {
                let Ok(appended) = serde_json::from_value::<HoronMessageAppendedPayload>(payload)
                else {
                    continue;
                };
                let stored = appended.message;
                let role = stored.role.as_deref().unwrap_or("");
                let msg_id = non_empty_trimmed(stored.id.as_deref());
                let event_id = non_empty_trimmed(envelope.event_id.as_deref());

                if role == "user" {
                    let user_key = msg_id
                        .map(|id| format!("msg:{id}"))
                        .or_else(|| event_id.map(|id| format!("event:{id}")));
                    let is_new_user = user_key
                        .map(|key| state.seen_user_ids.insert(key))
                        .unwrap_or(true);
                    if is_new_user && carries_user_turn_intent(&stored) {
                        state.pending_turn_start = true;
                    }
                }

                let Some(usage) = stored.token_usage.as_ref() else {
                    continue;
                };
                let tokens = normalize_message_tokens(usage, state.raw_provider_key.as_deref());
                if tokens.total() <= 0 {
                    continue;
                }

                let dedup_key = msg_id
                    .map(|id| format!("horon:msg:{id}"))
                    .or_else(|| event_id.map(|id| format!("horon:event:{id}")));
                if let Some(ref key) = dedup_key {
                    if !state.seen_dedup_keys.insert(key.clone()) {
                        continue;
                    }
                }

                let model = state.model.as_deref().unwrap_or("unknown");
                let provider = resolve_provider_id(state.raw_provider_key.as_deref(), model);

                let msg_timestamp = stored.timestamp.as_deref().and_then(parse_timestamp_str);
                let envelope_timestamp =
                    envelope.timestamp.as_deref().and_then(parse_timestamp_str);
                let duration_ms = stored.tool_duration_ms.filter(|duration| *duration > 0);
                let timestamp = match (msg_timestamp, duration_ms) {
                    (Some(end), Some(duration)) => back_anchor_timestamp(end, duration),
                    (Some(ts), None) => ts,
                    (None, _) => envelope_timestamp.unwrap_or(fallback_timestamp),
                };

                let mut unified = UnifiedMessage::new_with_dedup(
                    "horon",
                    model,
                    provider.as_str(),
                    state.session_id.as_str(),
                    timestamp,
                    tokens,
                    0.0,
                    dedup_key,
                );
                unified.billing_identity = BillingIdentity::from_explicit(
                    state.raw_provider_key.as_deref(),
                    BillingIdentityOrigin::ExplicitSession,
                );
                unified.duration_ms = duration_ms;
                if role != "user" && state.pending_turn_start {
                    unified.is_turn_start = true;
                    state.pending_turn_start = false;
                }
                state.apply_common_fields(&mut unified);
                messages.push(unified);
            }
            "compacted" => {
                let Ok(compacted) = serde_json::from_value::<HoronCompactedPayload>(payload) else {
                    continue;
                };
                let input = compacted.input_tokens.unwrap_or(0).max(0);
                let output = compacted.output_tokens.unwrap_or(0).max(0);
                let tokens = TokenBreakdown {
                    input,
                    output,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                };
                if tokens.total() <= 0 {
                    continue;
                }

                let event_id = non_empty_trimmed(envelope.event_id.as_deref());
                let dedup_key = event_id.map(|id| format!("horon:compacted:{id}"));
                if let Some(ref key) = dedup_key {
                    if !state.seen_dedup_keys.insert(key.clone()) {
                        continue;
                    }
                }

                let model = non_empty_trimmed(compacted.model.as_deref())
                    .or(state.model.as_deref())
                    .unwrap_or("unknown");
                let record_provider = non_empty_trimmed(compacted.provider.as_deref());
                let (raw_provider, billing_origin) = match record_provider {
                    Some(provider) => (Some(provider), BillingIdentityOrigin::ExplicitRecord),
                    None => (
                        state.raw_provider_key.as_deref(),
                        BillingIdentityOrigin::ExplicitSession,
                    ),
                };
                let provider = resolve_provider_id(raw_provider, model);
                let timestamp = envelope
                    .timestamp
                    .as_deref()
                    .and_then(parse_timestamp_str)
                    .unwrap_or(fallback_timestamp);

                let mut unified = UnifiedMessage::new_with_dedup(
                    "horon",
                    model,
                    provider.as_str(),
                    state.session_id.as_str(),
                    timestamp,
                    tokens,
                    0.0,
                    dedup_key,
                );
                unified.billing_identity =
                    BillingIdentity::from_explicit(raw_provider, billing_origin);
                state.apply_common_fields(&mut unified);
                messages.push(unified);
            }
            _ => {}
        }
    }

    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_session_log(session_id: &str, contents: &str) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join(session_id);
        std::fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("events.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        file.flush().unwrap();
        (dir, path)
    }

    #[test]
    fn parses_inclusive_and_exclusive_prompt_tokens_without_double_counting_cache() {
        let log = concat!(
            r#"{"schema_version":1,"session_id":"sess_alpha","event_id":"e1","timestamp":"2026-12-10T10:00:00.000000000Z","kind":"session_created","payload":{"branch_root":false,"metadata":{"model":"codex/gpt-5.4","provider_key":"openai","working_dir":"/tmp/work/demo","title":"auto title","custom_title":"Pinned Title","parent_id":"sess_parent"}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_alpha","event_id":"e2","timestamp":"2026-12-10T10:00:01.000000000Z","kind":"message_appended","payload":{"message":{"id":"msg_u1","role":"user","turn_start":true,"content":[{"type":"text","text":"Explain this"}]}}}"#,
            "\n",
            // Cache-inclusive OpenAI-style row: prompt_tokens == input_tokens == 24210, cache_read == 21760 -> uncached input 2450
            r#"{"schema_version":1,"session_id":"sess_alpha","event_id":"e3","timestamp":"2026-12-10T10:00:05.500000000Z","kind":"message_appended","payload":{"message":{"id":"msg_a1","role":"assistant","timestamp":"2026-12-10T10:00:05.000000Z","content":[{"type":"text","text":"ok"}],"token_usage":{"prompt_tokens":24210,"input_tokens":24210,"output_tokens":657,"cache_read_input_tokens":21760}}}}"#,
            "\n",
            // Tool result user message must not arm a new user turn
            r#"{"schema_version":1,"session_id":"sess_alpha","event_id":"e4","timestamp":"2026-12-10T10:00:06.000000000Z","kind":"message_appended","payload":{"message":{"id":"msg_tr1","role":"user","content":[{"type":"tool_result","content":"ok"}]}}}"#,
            "\n",
            // Switch to Anthropic direct (split accounting): prompt_tokens == 1200 + 8000 + 500 == 9700 -> uncached input 1200
            r#"{"schema_version":1,"session_id":"sess_alpha","event_id":"e5","timestamp":"2026-12-10T10:00:07.000000000Z","kind":"metadata_changed","payload":{"metadata":{"model":"claude-sonnet-4-5","provider_key":"claude","working_dir":"/tmp/work/demo","title":"auto title","custom_title":"Pinned Title","parent_id":"sess_parent"}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_alpha","event_id":"e6","timestamp":"2026-12-10T10:00:10.000000000Z","kind":"message_appended","payload":{"message":{"id":"msg_a2","role":"assistant","timestamp":"2026-12-10T10:00:10.000000Z","content":[{"type":"text","text":"done"}],"token_usage":{"prompt_tokens":9700,"input_tokens":1200,"output_tokens":340,"cache_read_input_tokens":8000,"cache_creation_input_tokens":500}}}}"#,
        );
        let (_dir, path) = write_session_log("sess_alpha", log);
        let messages = parse_horon_file(&path);
        assert_eq!(messages.len(), 2);

        let first = &messages[0];
        assert_eq!(first.client, "horon");
        assert_eq!(first.session_id, "sess_alpha");
        assert_eq!(first.model_id, "codex/gpt-5.4");
        assert_eq!(first.provider_id, "openai");
        assert_eq!(first.billing_identity.id(), Some("openai"));
        assert_eq!(first.tokens.input, 2450);
        assert_eq!(first.tokens.output, 657);
        assert_eq!(first.tokens.cache_read, 21760);
        assert_eq!(first.tokens.cache_write, 0);
        assert_eq!(first.tokens.total(), 24867);
        assert!(first.is_turn_start);
        assert_eq!(first.session_title.as_deref(), Some("Pinned Title"));
        assert_eq!(first.parent_session_id.as_deref(), Some("sess_parent"));
        assert_eq!(first.workspace_key.as_deref(), Some("/tmp/work/demo"));
        assert_eq!(first.workspace_label.as_deref(), Some("demo"));
        assert_eq!(first.dedup_key.as_deref(), Some("horon:msg:msg_a1"));

        let second = &messages[1];
        assert_eq!(second.model_id, "claude-sonnet-4-5");
        assert_eq!(second.provider_id, "anthropic");
        assert_eq!(second.billing_identity.id(), Some("claude"));
        assert_eq!(second.tokens.input, 1200);
        assert_eq!(second.tokens.output, 340);
        assert_eq!(second.tokens.cache_read, 8000);
        assert_eq!(second.tokens.cache_write, 500);
        assert_eq!(second.tokens.total(), 10040);
        assert!(!second.is_turn_start);
    }

    #[test]
    fn normalizes_legacy_records_without_prompt_tokens_by_provider_accounting() {
        let log = concat!(
            r#"{"schema_version":1,"session_id":"sess_legacy","event_id":"e1","timestamp":"2026-12-01T08:00:00Z","kind":"session_created","payload":{"metadata":{"model":"claude-opus-4-5","provider_key":"claude"}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_legacy","event_id":"e2","timestamp":"2026-12-01T08:00:05Z","kind":"message_appended","payload":{"message":{"id":"m1","role":"assistant","timestamp":"2026-12-01T08:00:05Z","content":[],"token_usage":{"input_tokens":500,"output_tokens":100,"cache_read_input_tokens":4000}}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_legacy","event_id":"e3","timestamp":"2026-12-01T08:01:00Z","kind":"metadata_changed","payload":{"metadata":{"model":"gpt-5.4","provider_key":"openai"}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_legacy","event_id":"e4","timestamp":"2026-12-01T08:01:05Z","kind":"message_appended","payload":{"message":{"id":"m2","role":"assistant","timestamp":"2026-12-01T08:01:05Z","content":[],"token_usage":{"input_tokens":5000,"output_tokens":200,"cache_read_input_tokens":4000}}}}"#,
        );
        let (_dir, path) = write_session_log("sess_legacy", log);
        let messages = parse_horon_file(&path);
        assert_eq!(messages.len(), 2);

        // Anthropic split: input stays 500
        assert_eq!(messages[0].tokens.input, 500);
        assert_eq!(messages[0].tokens.cache_read, 4000);
        assert_eq!(messages[0].tokens.total(), 4600);

        // OpenAI subset: 5000 - 4000 = 1000 uncached
        assert_eq!(messages[1].tokens.input, 1000);
        assert_eq!(messages[1].tokens.cache_read, 4000);
        assert_eq!(messages[1].tokens.total(), 5200);
    }

    #[test]
    fn deduplicates_replayed_branch_messages_and_preserves_first_timestamp() {
        let log = concat!(
            r#"{"schema_version":1,"session_id":"sess_dag","event_id":"e1","timestamp":"2026-12-14T19:35:00Z","kind":"session_created","payload":{"metadata":{"model":"claude/claude-opus-5-5","provider_key":"magpie"}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_dag","event_id":"e2","timestamp":"2026-12-14T19:47:04Z","kind":"message_appended","payload":{"message":{"id":"message_dup_1","role":"assistant","timestamp":"2026-12-14T19:47:04Z","content":[],"token_usage":{"prompt_tokens":1000,"input_tokens":1000,"output_tokens":200,"cache_read_input_tokens":800}}}}"#,
            "\n",
            // Replayed on a rewritten branch with a new event_id and later envelope timestamp
            r#"{"schema_version":1,"session_id":"sess_dag","event_id":"e99","timestamp":"2026-12-14T20:21:21Z","kind":"message_appended","payload":{"message":{"id":"message_dup_1","role":"assistant","timestamp":"2026-12-14T19:47:04Z","content":[],"token_usage":{"prompt_tokens":1000,"input_tokens":1000,"output_tokens":200,"cache_read_input_tokens":800}}}}"#,
        );
        let (_dir, path) = write_session_log("sess_dag", log);
        let messages = parse_horon_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 200);
        assert_eq!(messages[0].tokens.cache_read, 800);
        assert_eq!(messages[0].tokens.output, 200);
        // 2026-12-14T19:47:04Z
        assert_eq!(messages[0].timestamp, 1797277624000);
    }

    #[test]
    fn counts_compacted_summary_usage_and_skips_tokenless_compactions() {
        let log = concat!(
            r#"{"schema_version":1,"session_id":"sess_cmp","event_id":"e1","timestamp":"2026-12-14T18:00:00Z","kind":"session_created","payload":{"metadata":{"model":"gpt-5.4","provider_key":"openai","working_dir":"/tmp/repo"}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_cmp","event_id":"e2","timestamp":"2026-12-14T18:15:12Z","kind":"compacted","payload":{"provider":"codex","model":"gpt-5.4","outcome":"summary","input_tokens":120000,"output_tokens":4500}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_cmp","event_id":"e3","timestamp":"2026-12-14T18:20:00Z","kind":"compacted","payload":{"provider":"codex","model":"gpt-5.4","outcome":"lossy_emergency","input_tokens":null,"output_tokens":null}}"#,
        );
        let (_dir, path) = write_session_log("sess_cmp", log);
        let messages = parse_horon_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "gpt-5.4");
        assert_eq!(messages[0].provider_id, "openai");
        assert_eq!(messages[0].billing_identity.id(), Some("codex"));
        assert_eq!(messages[0].tokens.input, 120000);
        assert_eq!(messages[0].tokens.output, 4500);
        assert_eq!(messages[0].dedup_key.as_deref(), Some("horon:compacted:e2"));
        assert_eq!(messages[0].workspace_key.as_deref(), Some("/tmp/repo"));
    }

    #[test]
    fn skips_malformed_future_schema_payload_ref_and_zero_token_rows() {
        let log = concat!(
            "not json\n\n",
            r#"{"schema_version":2,"session_id":"sess_guard","event_id":"e_v2","timestamp":"2026-12-15T00:00:00Z","kind":"message_appended","payload":{"message":{"id":"m_v2","role":"assistant","content":[],"token_usage":{"prompt_tokens":50,"input_tokens":50,"output_tokens":10}}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_guard","event_id":"e_blob","timestamp":"2026-12-15T00:00:01Z","kind":"message_appended","payload_ref":{"encoding":"canonical-json","sha256":"0000000000000000000000000000000000000000000000000000000000000000","size":9000000}}"#,
            "\n",
            // Imported message without token_usage
            r#"{"schema_version":1,"session_id":"sess_guard","event_id":"e_imp","timestamp":"2026-12-15T00:00:02Z","kind":"message_appended","payload":{"message":{"id":"m_imp","role":"assistant","content":[{"type":"text","text":"imported"}]}}}"#,
            "\n",
            // Zero-token assistant message
            r#"{"schema_version":1,"session_id":"sess_guard","event_id":"e_zero","timestamp":"2026-12-15T00:00:03Z","kind":"message_appended","payload":{"message":{"id":"m_zero","role":"assistant","content":[],"token_usage":{"prompt_tokens":0,"input_tokens":0,"output_tokens":0}}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_guard","event_id":"e_ok","timestamp":"2026-12-15T00:00:04Z","kind":"message_appended","payload":{"message":{"id":"m_ok","role":"assistant","timestamp":"2026-12-15T00:00:04Z","content":[],"token_usage":{"prompt_tokens":100,"input_tokens":100,"output_tokens":25}}}}"#,
            "\n",
            r#"{"schema_version":1,"session_id":"sess_guard","kind":"message_appended","payload":{"truncated"#,
        );
        let (_dir, path) = write_session_log("sess_guard", log);
        let messages = parse_horon_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].tokens.output, 25);
        assert_eq!(messages[0].provider_id, "horon");

        let missing = parse_horon_file(&path.with_file_name("missing.jsonl"));
        assert!(missing.is_empty());
    }
}
