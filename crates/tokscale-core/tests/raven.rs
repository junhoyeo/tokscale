mod common;

use std::fs;

use tempfile::tempdir;
use tokscale_core::{
    scanner::scan_all_clients_with_env_strategy,
    sessions::{raven::parse_raven_file, CostSource},
    ClientId,
};

#[test]
fn scans_raven_telemetry_and_splits_reasoning_from_output() {
    let home = tempdir().unwrap();
    let raven = home.path().join(".raven");
    let telemetry = raven.join("telemetry");
    fs::create_dir_all(&telemetry).unwrap();
    let row = r#"{"ts":"2026-11-23T23:59:59.999+00:00","schema_version":2,"model":"gpt-5","input_tokens":60,"output_tokens":40,"cache_read_tokens":30,"cache_write_tokens":10,"reasoning_tokens":10,"cost_usd":0,"session_key":"child","root_session_key":"parent"}"#;
    let log = telemetry.join("usage-2026-11-24.jsonl");
    fs::write(
        &log,
        format!(
            "{row}\n{row}\n{}\n{}\n{}\n{{",
            r#"{"ts":"2026-11-23T00:01:00Z","schema_version":1,"model":"gpt-5","input_tokens":7,"output_tokens":5,"reasoning_tokens":2,"cost_usd":0.5,"session_key":"parent"}"#,
            r#"{"ts":"2026-11-23T00:02:00Z","schema_version":2,"_type":"tool_call","name":"example","output_tokens":99,"session_key":"parent"}"#,
            r#"{"ts":"2026-11-23T00:03:00Z","schema_version":3,"input_tokens":99}"#,
        ),
    )
    .unwrap();
    fs::write(raven.join("session.jsonl"), row).unwrap();
    fs::write(telemetry.join("usage-2026-11-24-copy.jsonl"), row).unwrap();

    let scan =
        scan_all_clients_with_env_strategy(home.path().to_str().unwrap(), &["raven".into()], false);
    assert_eq!(scan.get(ClientId::Raven), std::slice::from_ref(&log));

    let messages = parse_raven_file(&log);
    assert_eq!(messages.len(), 2, "identical calls are still separate rows");
    let call = &messages[0];
    assert_eq!(call.timestamp, 1_795_478_399_999);
    assert_eq!(call.tokens.total(), 140);
    assert_eq!(call.tokens.input, 60);
    assert_eq!(call.tokens.output, 30);
    assert_eq!(call.tokens.reasoning, 10);
    assert_eq!(call.tokens.cache_read, 30);
    assert_eq!(call.tokens.cache_write, 10);
    assert_eq!(call.cost, 0.0);
    assert_eq!(call.cost_source, CostSource::ProviderReported);
    assert_eq!(call.session_id.as_ref(), "child");
    assert_eq!(call.parent_session_id.as_deref(), Some("parent"));
    assert_eq!(messages[1].tokens, call.tokens);
}

#[test]
#[serial_test::serial]
fn raven_home_replaces_the_home_default_when_env_roots_are_on() {
    let home = tempdir().unwrap();
    let raven_home = tempdir().unwrap();
    let row = r#"{"ts":"2026-11-24T12:00:00Z","schema_version":2,"model":"gpt-5","input_tokens":60,"output_tokens":40,"cost_usd":0,"session_key":"parent"}"#;
    let default_telemetry = home.path().join(".raven").join("telemetry");
    fs::create_dir_all(&default_telemetry).unwrap();
    fs::write(default_telemetry.join("usage-2026-11-24.jsonl"), row).unwrap();
    let telemetry = raven_home.path().join("telemetry");
    fs::create_dir_all(&telemetry).unwrap();
    let log = telemetry.join("usage-2026-11-24.jsonl");
    fs::write(&log, row).unwrap();

    let _env = common::EnvGuard::set(&[("RAVEN_HOME", raven_home.path().as_os_str())]);
    let scan =
        scan_all_clients_with_env_strategy(home.path().to_str().unwrap(), &["raven".into()], true);
    assert_eq!(scan.get(ClientId::Raven), std::slice::from_ref(&log));
}

#[test]
fn counts_raven_call_with_explicit_zero_cost_and_missing_tokens() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("usage-2026-11-24.jsonl");
    fs::write(
        &log,
        r#"{"ts":"2026-11-24T12:00:00Z","schema_version":2,"model":"gpt-5","input_tokens":null,"output_tokens":null,"cost_usd":0}
{"ts":"2026-11-24T12:00:01Z","schema_version":2,"model":"gpt-5","input_tokens":null,"output_tokens":null,"cost_usd":null}
"#,
    )
    .unwrap();

    let messages = parse_raven_file(&log);
    assert_eq!(messages.len(), 1);
    let call = &messages[0];
    assert_eq!(call.message_count, 1);
    assert_eq!(call.tokens.total(), 0);
    assert_eq!(call.cost, 0.0);
    assert_eq!(call.cost_source, CostSource::ProviderReported);
}

#[test]
fn skips_delegated_rows_that_repeat_another_record() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("usage-2026-12-02.jsonl");
    // Rows Raven 7c31442 wrote for one turn delegated to Claude Code over ACP,
    // a counts-unknown ACP turn, the root agent's own call, and one in-process
    // sub-agent call (written twice: once by the provider hook, once as the
    // delegated row), plus a Raven-to-Raven ACP child that books its own call.
    fs::write(
        &log,
        r#"{"ts": "2026-12-01T17:35:26.260859+00:00", "schema_version": 2, "model": "claude-sonnet-4-5", "input_tokens": 1200, "output_tokens": 34, "cache_read_tokens": 5000, "cache_write_tokens": 100, "reasoning_tokens": 0, "cost_usd": 0.0125, "session_key": "cli:root:subagent:t1", "root_session_key": "cli:root", "finish_reason": null}
{"ts": "2026-12-01T17:35:26.261405+00:00", "schema_version": 2, "model": "gpt-5", "input_tokens": null, "output_tokens": null, "cache_read_tokens": null, "cache_write_tokens": null, "reasoning_tokens": 0, "cost_usd": 0.0, "session_key": "cli:root:subagent:t2", "root_session_key": "cli:root", "finish_reason": null}
{"ts": "2026-12-01T17:35:26.261526+00:00", "schema_version": 2, "model": "gpt-5", "input_tokens": 100, "output_tokens": 40, "cache_read_tokens": null, "cache_write_tokens": null, "reasoning_tokens": 10, "cost_usd": 0.001, "session_key": "cli:root", "root_session_key": "cli:root", "finish_reason": "stop"}
{"ts": "2026-12-01T18:30:14.875302+00:00", "schema_version": 2, "model": "m/x", "input_tokens": 100, "output_tokens": 20, "cache_read_tokens": null, "cache_write_tokens": null, "reasoning_tokens": 0, "cost_usd": 0.01, "session_key": "cli:root", "root_session_key": "cli:root", "finish_reason": "stop"}
{"ts": "2026-12-01T18:30:14.875488+00:00", "schema_version": 2, "model": "m/x", "input_tokens": 100, "output_tokens": 20, "cache_read_tokens": null, "cache_write_tokens": null, "reasoning_tokens": 0, "cost_usd": 0.01, "session_key": "cli:root:subagent:w1", "root_session_key": "cli:root"}
{"ts": "2026-12-01T18:31:00+00:00", "schema_version": 2, "model": "gpt-5", "input_tokens": 50, "output_tokens": 5, "reasoning_tokens": 0, "cost_usd": 0.002, "session_key": "acp:child", "root_session_key": "cli:root", "finish_reason": "stop"}
"#,
    )
    .unwrap();

    let messages = parse_raven_file(&log);
    let kept: Vec<(&str, i64)> = messages
        .iter()
        .map(|message| (message.session_id.as_ref(), message.tokens.input))
        .collect();
    assert_eq!(
        kept,
        [("cli:root", 100), ("cli:root", 100), ("acp:child", 50)]
    );
    assert_eq!(messages[2].parent_session_id.as_deref(), Some("cli:root"));
}

#[test]
fn counts_rows_written_before_schema_version() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("usage-2026-08-20.jsonl");
    fs::write(
        &log,
        r#"{"ts": "2026-08-20T10:00:00+00:00", "model": "anthropic/claude-sonnet-4-5", "input_tokens": 1000, "output_tokens": 200, "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0, "estimated_cost_usd": 0.006, "session_key": "cli:old"}
"#,
    )
    .unwrap();

    let messages = parse_raven_file(&log);
    assert_eq!(messages.len(), 1);
    let call = &messages[0];
    assert_eq!(call.session_id.as_ref(), "cli:old");
    assert_eq!(call.tokens.input, 1000);
    assert_eq!(call.tokens.output, 200);
    assert_eq!(call.tokens.total(), 1200);
    assert_eq!(call.cost, 0.0);
    assert_eq!(call.cost_source, CostSource::Unknown);
}
