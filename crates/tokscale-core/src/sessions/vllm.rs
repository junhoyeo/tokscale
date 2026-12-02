//! Usage-only receipts from a self-hosted vLLM Chat Completions endpoint.

use super::utils::for_each_json_line;
use super::UnifiedMessage;
use crate::TokenBreakdown;
use serde::Deserialize;
use std::path::Path;

#[derive(Deserialize)]
struct Receipt {
    id: String,
    model: String,
    created: i64,
    usage: Usage,
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    prompt_tokens_details: Option<PromptDetails>,
    completion_tokens_details: Option<CompletionDetails>,
}

#[derive(Deserialize)]
struct PromptDetails {
    cached_tokens: Option<i64>,
}

#[derive(Deserialize)]
struct CompletionDetails {
    reasoning_tokens: Option<i64>,
}

impl Receipt {
    fn into_message(self) -> Option<UnifiedMessage> {
        let id = self.id.trim();
        let model = self.model.trim();
        // Require the original API identity, timestamp, and internally
        // consistent counters. Never infer historical dates from file times.
        let timestamp = chrono::DateTime::from_timestamp(self.created, 0)?.timestamp_millis();
        let usage = self.usage;
        let prompt = usage.prompt_tokens;
        let completion = usage.completion_tokens;
        if id.is_empty()
            || model.is_empty()
            || timestamp <= 0
            || prompt < 0
            || completion < 0
            || usage.total_tokens <= 0
            || prompt.checked_add(completion)? != usage.total_tokens
        {
            return None;
        }

        let cached = usage
            .prompt_tokens_details
            .and_then(|d| d.cached_tokens)
            .unwrap_or(0);
        let reasoning = usage
            .completion_tokens_details
            .and_then(|d| d.reasoning_tokens)
            .unwrap_or(0);
        if !(0..=prompt).contains(&cached) || !(0..=completion).contains(&reasoning) {
            return None;
        }

        let mut message = UnifiedMessage::new_with_dedup(
            "vllm",
            model,
            "vllm",
            id,
            timestamp,
            TokenBreakdown {
                input: prompt - cached,
                output: completion - reasoning,
                cache_read: cached,
                reasoning,
                ..Default::default()
            },
            0.0,
            Some(format!("vllm:{id}")),
        );
        // Self-hosted API calls have no per-token provider fee. This is
        // not an estimate of electricity, hardware, or cloud-hosting costs.
        message.mark_provider_reported_cost();
        message.is_turn_start = true;
        Some(message)
    }
}

pub fn parse_vllm_file(path: &Path) -> Vec<UnifiedMessage> {
    let mut messages = Vec::new();
    for_each_json_line(path, &mut |_, line| {
        if let Some(message) = serde_json::from_str::<Receipt>(line)
            .ok()
            .and_then(Receipt::into_message)
        {
            messages.push(message);
        }
    });
    messages
}
