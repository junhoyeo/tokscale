//! Read Raven's per-call usage telemetry without opening session transcripts.

use std::{ops::ControlFlow, path::Path};

use serde::Deserialize;

use super::{utils::for_each_json_line_with_bytes, UnifiedMessage};
use crate::{provider_identity::inferred_provider_from_model_delimited, TokenBreakdown};

#[derive(Deserialize)]
struct UsageRow {
    /// Absent on rows written before Raven added it; those use the v2 token buckets.
    #[serde(default)]
    schema_version: Option<u32>,
    ts: String,
    #[serde(rename = "_type")]
    kind: Option<String>,
    model: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::utils::deserialize_optional_string",
        alias = "servedModel"
    )]
    served_model: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::utils::deserialize_optional_string",
        alias = "routedModel"
    )]
    routed_model: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::utils::deserialize_optional_string",
        alias = "responseModel"
    )]
    response_model: Option<String>,
    session_key: Option<String>,
    root_session_key: Option<String>,
    finish_reason: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    cost_usd: Option<f64>,
}

impl UsageRow {
    /// Raven books each delegated sub-agent turn a second time as
    /// `<root>:subagent:<task>` with no finish reason. The call is already
    /// recorded by Raven's own provider row or by the delegated agent's
    /// transcript (Claude Code, Codex), so counting it would double it.
    fn is_delegated_copy(&self) -> bool {
        let Some(root) = self
            .root_session_key
            .as_deref()
            .filter(|key| !key.is_empty())
        else {
            return false;
        };
        self.finish_reason.is_none()
            && self
                .session_key
                .as_deref()
                .and_then(|key| key.strip_prefix(root))
                .is_some_and(|rest| rest.starts_with(":subagent:"))
    }

    fn into_message(self) -> Option<UnifiedMessage> {
        if self.kind.is_some()
            || !matches!(self.schema_version, None | Some(2))
            || self.is_delegated_copy()
        {
            return None;
        }

        let timestamp = chrono::DateTime::parse_from_rfc3339(&self.ts)
            .ok()?
            .timestamp_millis();
        if timestamp <= 0 {
            return None;
        }
        // Raven records reasoning inside output tokens.
        let output = self.output_tokens.unwrap_or(0).max(0);
        let reasoning = self.reasoning_tokens.unwrap_or(0).max(0);
        let reasoning = if self.output_tokens.is_some() {
            reasoning.min(output)
        } else {
            reasoning
        };
        let tokens = TokenBreakdown {
            input: self.input_tokens.unwrap_or(0).max(0),
            output: output.saturating_sub(reasoning).max(0),
            cache_read: self.cache_read_tokens.unwrap_or(0).max(0),
            cache_write: self.cache_write_tokens.unwrap_or(0).max(0),
            reasoning,
            ..Default::default()
        };
        // Rows without a schema version only carry Raven's own estimate, so
        // their cost stays unknown and is priced here.
        let cost = self
            .cost_usd
            .filter(|cost| self.schema_version.is_some() && cost.is_finite() && *cost >= 0.0);
        if tokens.total() == 0 && cost.is_none() {
            return None;
        }

        let model = super::utils::resolve_routed_model_override(
            self.served_model.as_deref(),
            self.routed_model.as_deref(),
            self.response_model.as_deref(),
        )
        .or_else(|| self.model.as_deref().filter(|model| !model.is_empty()))
        .unwrap_or("unknown");
        let provider = inferred_provider_from_model_delimited(model).unwrap_or("unknown");
        let root = self
            .root_session_key
            .as_deref()
            .filter(|key| !key.is_empty());
        let session = self
            .session_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .or(root)
            .unwrap_or("unknown");
        let mut message = UnifiedMessage::new(
            "raven",
            model,
            provider,
            session,
            timestamp,
            tokens,
            cost.unwrap_or(0.0),
        );
        message.parent_session_id = root.filter(|root| *root != session).map(Into::into);
        if cost.is_some() {
            message.mark_provider_reported_cost();
        }
        Some(message)
    }
}

pub fn parse_raven_file(path: &Path) -> Vec<UnifiedMessage> {
    let mut messages = Vec::new();
    for_each_json_line_with_bytes(path, &mut |line| {
        if !line.valid_utf8 {
            return ControlFlow::Continue(());
        }
        if let Some(message) = serde_json::from_str::<UsageRow>(line.trimmed)
            .ok()
            .and_then(UsageRow::into_message)
        {
            messages.push(message);
        }
        ControlFlow::Continue(())
    });
    messages
}
