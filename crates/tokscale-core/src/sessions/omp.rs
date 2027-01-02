//! Oh My Pi (omp) session parser
//!
//! Oh My Pi extends the Pi session JSONL format. The shared parser also reads
//! OMP's `model_usage` records for calls outside the conversation.
//!
//! Layout is one level deeper than Pi's. A top-level session is
//! `~/.omp/agent/sessions/<encoded-cwd>/<timestamp>_<uuid>.jsonl`, and when that
//! session spawns subagents they are written as sibling files inside a directory
//! of the same name: `<timestamp>_<uuid>/<AgentName>.jsonl`, plus advisor runs
//! under `<timestamp>_<uuid>/__advisor.<name>.jsonl`. Every one of those is a
//! complete session file with its own header, so the recursive `*.jsonl` scan
//! picks them up and each is parsed independently — the same way Pi's own
//! subagent files are handled.
//!
//! The scan root is deliberately a plain `~/.omp/agent/sessions` rather than an
//! env-var root. Oh My Pi reads `PI_CODING_AGENT_DIR` for its session directory,
//! but that is the *same* variable Pi itself uses, so honoring it here would make
//! a single override point both clients at one tree and double-count it. Pi is
//! registered with a fixed home-relative root for the same reason.

use super::pi::parse_pi_format_file;
use super::UnifiedMessage;
use std::path::Path;

/// Parse an Oh My Pi JSONL session file.
pub fn parse_omp_file(path: &Path) -> Vec<UnifiedMessage> {
    parse_pi_format_file(path, "omp", "omp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::CostSource;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn create_test_file(content: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file.flush().unwrap();
        file
    }

    #[test]
    fn test_parse_omp_session_with_full_usage_record() {
        // given: the record layout omp writes today — a versioned session header
        // followed by an assistant message carrying the nested usage object.
        let content = r#"{"type":"session","version":3,"id":"01a01fc8-e982-7000-b3c1-4cca8048e34a","timestamp":"2026-08-20T15:27:35.811Z","cwd":"/tmp/workspace"}
{"type":"message","id":"b2","parentId":null,"timestamp":"2026-08-20T15:27:40.000Z","message":{"role":"assistant","model":"z-ai/glm-5.2:free","provider":"openrouter-glm-free-zdr","usage":{"input":17,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":27}}}"#;
        let file = create_test_file(content);

        // when
        let messages = parse_omp_file(file.path());

        // then
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "omp");
        assert_eq!(
            messages[0].session_id,
            "01a01fc8-e982-7000-b3c1-4cca8048e34a"
        );
        assert_eq!(messages[0].model_id, "z-ai/glm-5.2:free");
        assert_eq!(messages[0].tokens.input, 17);
        assert_eq!(messages[0].tokens.output, 10);
        assert_eq!(
            messages[0].workspace_key,
            Some(crate::sessions::SharedStr::from("/tmp/workspace"))
        );
        assert_eq!(
            messages[0].workspace_label,
            Some(crate::sessions::SharedStr::from("workspace"))
        );
    }

    #[test]
    fn model_usage_bills_its_own_model_without_switching_the_conversation() {
        let file = create_test_file(
            r#"{"type":"session","version":3,"id":"mixed","cwd":"/tmp/project"}
{"type":"message","id":"m1","timestamp":"2026-10-16T12:00:00Z","message":{"role":"assistant","provider":"openai","model":"gpt-5","usage":{"input":10,"output":5}}}
{"type":"model_usage","id":"u1","parentId":"m1","timestamp":"2026-10-16T12:01:00Z","purpose":"title","role":"smol","api":"anthropic-messages","provider":"gateway","model":"claude-haiku-4-5","stopReason":"stop","duration":839.75,"usage":{"input":11,"output":2,"reasoning":1,"cacheRead":3,"cacheWrite":4,"totalTokens":20,"cost":{"total":0.01}}}
{"type":"usage","id":"warm","kind":"cache_warm","usage":{"cacheRead":7}}"#,
        );

        let rows = parse_omp_file(file.path());
        assert_eq!(rows.len(), 3);
        let call = &rows[1];
        assert_eq!(call.client, "omp");
        assert_eq!(call.session_id, "mixed");
        assert_eq!(call.provider_id, "gateway");
        assert_eq!(call.model_id, "claude-haiku-4-5");
        assert_eq!(call.timestamp, 1792152060000);
        assert_eq!(call.duration_ms, Some(840));
        assert_eq!(call.tokens.input, 11);
        assert_eq!(call.tokens.output, 2);
        assert_eq!(call.tokens.cache_read, 3);
        assert_eq!(call.tokens.cache_write, 4);
        assert_eq!(call.tokens.total(), 20);
        assert_eq!(call.cost, 0.01);
        assert_eq!(call.cost_source, CostSource::ProviderReported);
        assert_eq!(rows[2].model_id, "gpt-5");
        assert_eq!(rows[2].provider_id, "openai");
        assert_eq!(rows[2].tokens.cache_read, 7);

        let pi = super::super::pi::parse_pi_file(file.path());
        assert_eq!(pi.len(), 2);
        assert_eq!(pi[0].tokens.total(), 15);
        assert_eq!(pi[1].tokens.total(), 7);
    }

    #[test]
    fn malformed_model_usage_does_not_hide_a_billed_failed_attempt() {
        let file = create_test_file(
            r#"{"type":"session","id":"attempts"}
{"type":"model_usage","id":"","api":"test","provider":"p","model":"m","usage":{"input":99}}
{"type":"model_usage","id":"a","provider":"p","model":"m","usage":{"input":99}}
{"type":"model_usage","id":"b","api":"test","provider":"p","model":" ","usage":{"input":99}}
{"type":"model_usage","id":"c","api":"test","model":"m","usage":{"input":99}}
{"type":"model_usage","id":"d","api":"test","provider":"p","model":"m","usage":{"input":"invalid"}}
{"type":"model_usage","id":"e","timestamp":"2026-10-16T12:01:00Z","api":"test","provider":"p","model":"m","stopReason":"error","duration":"840","usage":{"input":6,"output":-1,"cost":{"total":0}}}"#,
        );

        let rows = parse_omp_file(file.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tokens.total(), 6);
        assert_eq!(rows[0].duration_ms, None);
        assert_eq!(rows[0].cost_source, CostSource::ProviderReported);
    }

    #[test]
    fn model_usage_fork_copies_share_a_key_distinct_from_assistant_replies() {
        let records = r#"{"type":"model_usage","id":"same","timestamp":"2026-10-16T12:01:00Z","api":"test","provider":"p","model":"m","usage":{"input":6}}
{"type":"message","id":"same","timestamp":"2026-10-16T12:01:00Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":6}}}"#;
        let make = |session| {
            create_test_file(&format!(
                "{{\"type\":\"session\",\"id\":\"{session}\"}}\n{records}"
            ))
        };
        let original = parse_omp_file(make("original").path());
        let fork = parse_omp_file(make("fork").path());
        let key = original[0].dedup_key.as_deref().unwrap();
        assert_eq!(fork[0].dedup_key.as_deref(), Some(key));
        assert_ne!(original[1].dedup_key.as_deref(), Some(key));
    }

    #[test]
    fn reset_forks_leave_inherited_model_usage_to_the_parent() {
        let records = r#"{"type":"model_usage","id":"old","api":"test","provider":"p","model":"m","usage":{"input":6,"cost":{"total":0}}}
{"type":"message","id":"reply","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":5}}}
{"type":"model_usage","id":"last","api":"test","provider":"p","model":"m","usage":{"input":4,"cost":{"total":0}}}"#;
        let tail = r#"{"type":"model_usage","id":"new","api":"test","provider":"p","model":"m","usage":{"input":3}}"#;
        for (header, boundary, expected) in [
            (
                r#"{"type":"session","id":"fork","inheritedThroughEntryId":"last"}"#,
                "",
                vec![5, 3],
            ),
            (
                r#"{"type":"session","id":"legacy"}"#,
                r#"{"type":"custom","id":"boundary","customType":"tan-fork-boundary"}"#,
                vec![5, 3],
            ),
            (
                r#"{"type":"session","id":"stale","inheritedThroughEntryId":"missing"}"#,
                "",
                vec![6, 5, 4, 3],
            ),
        ] {
            let file = create_test_file(&format!("{header}\n{records}\n{boundary}\n{tail}"));
            let inputs: Vec<_> = parse_omp_file(file.path())
                .iter()
                .map(|row| row.tokens.input)
                .collect();
            assert_eq!(inputs, expected, "{header}");
        }
    }

    #[test]
    fn test_parse_omp_subagent_file_is_a_standalone_session() {
        // given: a subagent transcript from `<session>/<AgentName>.jsonl`. It
        // carries its own session header, so it must parse on its own rather
        // than depending on the parent file being read first.
        let content = r#"{"type":"session","version":3,"id":"01a00742-c3eb-7000-92ab-e3294db5e528-TelegramBrokerMap","timestamp":"2026-08-15T21:10:11.179Z","cwd":"/tmp/proj"}
{"type":"message","id":"s1","parentId":null,"timestamp":"2026-08-15T21:10:20.000Z","message":{"role":"assistant","model":"claude-opus-5","provider":"anthropic","usage":{"input":12,"output":34,"cacheRead":0,"cacheWrite":0,"totalTokens":46}}}"#;
        let file = create_test_file(content);

        // when
        let messages = parse_omp_file(file.path());

        // then
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "omp");
        assert_eq!(messages[0].tokens.output, 34);
    }

    #[test]
    fn test_parse_omp_subagent_takes_agent_from_session_init() {
        // given: OMP names the file after the task label (`SmokePrCritic`) and
        // records the agent definition it runs as only on `session_init`.
        let content = r#"{"type":"session","version":3,"id":"01a06e0e-ace1-7322-ac21-c675bfc664c1","timestamp":"2026-09-04T20:14:10.657Z","cwd":"/tmp/proj"}
{"type":"model_change","id":"a1","parentId":null,"timestamp":"2026-09-04T20:14:10.775Z","model":"anthropic/claude-opus-5-5"}
{"type":"session_init","id":"a2","parentId":"a1","timestamp":"2026-09-04T20:14:10.784Z","systemPrompt":"...","task":"review","tools":["read"],"agent":"pr-critic","modelRole":"default","readOnly":true}
{"type":"message","id":"m1","parentId":"a2","timestamp":"2026-09-04T20:14:20.000Z","message":{"role":"assistant","model":"claude-opus-5-5","provider":"anthropic","usage":{"input":12,"output":34,"cacheRead":0,"cacheWrite":0,"totalTokens":46}}}"#;
        let file = create_test_file(content);

        // when
        let messages = parse_omp_file(file.path());

        // then
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].agent.as_deref(), Some("pr-critic"));
    }

    #[test]
    fn test_parse_omp_session_init_without_agent_leaves_agent_unset() {
        // given: subagents written before OMP recorded `agent` have a
        // `session_init` without it; no agent may be invented.
        let content = r#"{"type":"session","version":3,"id":"old-1","timestamp":"2026-07-12T17:10:13.294Z","cwd":"/tmp/proj"}
{"type":"session_init","id":"a2","parentId":null,"timestamp":"2026-07-12T17:10:13.300Z","task":"old","tools":["read"]}
{"type":"message","id":"m1","parentId":"a2","timestamp":"2026-07-12T17:10:20.000Z","message":{"role":"assistant","model":"claude-opus-5-5","provider":"anthropic","usage":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"totalTokens":3}}}"#;
        let file = create_test_file(content);

        // when
        let messages = parse_omp_file(file.path());

        // then
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].agent, None);
    }

    #[test]
    fn test_parse_omp_falls_back_to_omp_when_provider_unrecoverable() {
        // given: an unrecognizable model with no provider falls back to the omp
        // client id rather than pi's, and the message is still counted.
        let content = r#"{"type":"session","version":3,"id":"omp_ses_fallback","timestamp":"2026-08-20T15:27:35.811Z","cwd":"/tmp"}
{"type":"message","id":"b2","parentId":null,"timestamp":"2026-08-20T15:27:40.000Z","message":{"role":"assistant","model":"totally-unrecognized-model-xyz","usage":{"input":100,"output":50,"cacheRead":0,"cacheWrite":0,"totalTokens":150}}}"#;
        let file = create_test_file(content);

        // when
        let messages = parse_omp_file(file.path());

        // then
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "omp");
    }

    #[test]
    fn test_parse_omp_infers_provider_from_model_before_client_fallback() {
        // given: a provider-less message whose model id names a recognizable
        // family. Inference must win over the `omp` fallback, because pricing
        // keys off the vendor rather than the harness that recorded the turn.
        let content = r#"{"type":"session","version":3,"id":"omp_ses_precedence","timestamp":"2026-08-20T15:27:35.811Z","cwd":"/tmp"}
{"type":"message","id":"b1","parentId":null,"timestamp":"2026-08-20T15:27:40.000Z","message":{"role":"assistant","model":"gpt-5","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2}}}"#;
        let file = create_test_file(content);

        // when
        let messages = parse_omp_file(file.path());

        // then
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "openai");
    }

    #[test]
    fn test_parse_omp_keeps_complete_records_before_truncated_trailing_line() {
        // given: omp appends while a turn is streaming, so the last line of a
        // live session file can be a half-written JSON object. Usage already
        // complete above it must still be counted.
        let content = concat!(
            r#"{"type":"session","version":3,"id":"omp_ses_live","timestamp":"2026-08-20T15:27:35.811Z","cwd":"/tmp"}"#,
            "\n",
            r#"{"type":"message","id":"b2","parentId":null,"timestamp":"2026-08-20T15:27:40.000Z","message":{"role":"assistant","model":"claude-opus-5","provider":"anthropic","usage":{"input":2,"output":3,"cacheRead":0,"cacheWrite":0,"totalTokens":5}}}"#,
            "\n",
            r#"{"type":"message","id":"b3","message":{"role":"assistant""#,
        );
        let file = create_test_file(content);

        // when
        let messages = parse_omp_file(file.path());

        // then
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 2);
        assert_eq!(messages[0].tokens.output, 3);
    }

    #[test]
    fn test_parse_omp_ignores_non_assistant_and_control_entries() {
        // given: user turns carry no usage, and omp interleaves control records
        // between assistant turns. Neither may produce a message.
        let content = r#"{"type":"session","version":3,"id":"omp_ses_control","timestamp":"2026-08-20T15:27:35.811Z","cwd":"/tmp"}
{"type":"message","id":"c2","parentId":null,"timestamp":"2026-08-20T15:27:40.000Z","message":{"role":"user","content":"hi"}}
{"type":"thinking_level_change","id":"c3","parentId":"c2","timestamp":"2026-08-20T15:27:41.000Z","thinkingLevel":"high"}"#;
        let file = create_test_file(content);

        // when
        let messages = parse_omp_file(file.path());

        // then
        assert!(messages.is_empty());
    }

    #[test]
    fn test_parse_omp_empty_and_headerless_files_are_empty() {
        // given
        let empty = create_test_file("");
        let headerless = create_test_file(
            r#"{"type":"message","id":"b2","parentId":null,"timestamp":"2026-08-20T15:27:40.000Z","message":{"role":"assistant","model":"claude-opus-5","provider":"anthropic","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2}}}"#,
        );

        // when / then
        assert!(parse_omp_file(empty.path()).is_empty());
        assert!(parse_omp_file(headerless.path()).is_empty());
    }
}
