//! End-to-end discovery and parsing of Code AF's `v3/usage.jsonl` log.

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serial_test::serial;
use tokscale_core::pricing::{ModelPricing, PricingService};
use tokscale_core::scanner::ScannerSettings;
use tokscale_core::{parse_local_unified_messages_with_pricing_uncached, LocalParseOptions};

fn isolate_codeaf_environment() -> common::EnvGuard {
    const KEYS: [&str; 1] = ["CODEAF_HOME"];
    let guard = common::EnvGuard::capture(&KEYS);
    for key in KEYS {
        std::env::remove_var(key);
    }
    guard
}

fn write_log(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join("usage.jsonl");
    fs::write(
        &path,
        concat!(
            r#"{"at":"2026-12-04T12:56:45Z","day":"2026-12-04","model":"MiniMax-M3.1-Flash","seat":"talk","calls":1,"in":12319,"out":3,"session":"f3ee197a09f287d0","workspace":"/home/u/proj","id":"row-1","provider":"MiniMax"}"#,
            "\n",
            r#"{"at":"2026-12-04T12:56:46Z","day":"2026-12-04","model":"glm-5.3-flash","seat":"talk","calls":1,"in":11942,"out":26,"cache_read":900,"session":"3d77c1c3b94e32fb","id":"row-2"}"#,
            "\n",
            r#"{"at":"2026-12-04T12:56:47Z","day":"2026-12-04","model":"MiniMax-M3.1-Flash","kind":"unbilled-marker","unbilled":true,"seat":"talk"}"#,
            "\n",
        ),
    )
    .unwrap();
    let backup = dir.join("backup");
    fs::create_dir_all(&backup).unwrap();
    // No ID, so deduplication cannot hide accidental discovery.
    fs::write(
        backup.join("usage.jsonl"),
        r#"{"at":"2026-12-01T00:00:00Z","model":"glm-5.3-flash","in":99}"#,
    )
    .unwrap();
}

fn codeaf_options(home: &Path, use_env_roots: bool) -> LocalParseOptions {
    LocalParseOptions {
        home_dir: Some(home.to_str().unwrap().to_string()),
        use_env_roots,
        clients: Some(vec!["codeaf".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn codeaf_v3_log_is_discovered_and_parsed() {
    let _guard = isolate_codeaf_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();
    write_log(&home.join(".codeaf/v3"));

    let messages =
        parse_local_unified_messages_with_pricing_uncached(codeaf_options(home, false), None)
            .await
            .unwrap();
    let codeaf: Vec<_> = messages.iter().filter(|m| m.client == "codeaf").collect();
    assert_eq!(
        codeaf.len(),
        2,
        "unbilled marker and nested copies are skipped"
    );
    assert!(codeaf.iter().all(|m| m.dedup_key.as_deref().is_some()));
    assert_eq!(codeaf[0].tokens.input, 12319);
    assert_eq!(codeaf[1].tokens.cache_read, 900);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn codeaf_home_override_is_honored() {
    let _guard = isolate_codeaf_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();
    let relocated = common::temp_home();
    write_log(&relocated.path().join("v3"));
    // Nothing under the default home path: only the override can be found.
    fs::create_dir_all(home.join(".codeaf/v3")).unwrap();

    std::env::set_var("CODEAF_HOME", relocated.path());
    let messages =
        parse_local_unified_messages_with_pricing_uncached(codeaf_options(home, true), None)
            .await
            .unwrap();
    let count = messages.iter().filter(|m| m.client == "codeaf").count();
    std::env::remove_var("CODEAF_HOME");
    assert_eq!(count, 2);
}

#[tokio::test]
#[serial]
async fn codeaf_prices_two_short_calls_at_base_rates() {
    let home = common::temp_home();
    let dir = home.path().join(".codeaf/v3");
    fs::create_dir_all(&dir).unwrap();
    // Two 120k calls cross the 200k threshold only when summed.
    fs::write(dir.join("usage.jsonl"), concat!(
        r#"{"at":"2026-12-04T12:56:45Z","provider":"xai","model":"grok-4.5","calls":2,"in":240000}"#,
        "\n",
        r#"{"at":"2026-12-04T12:56:46Z","provider":"xai","model":"grok-4.5","calls":1,"in":240000}"#,
    )).unwrap();
    let rates = ModelPricing {
        input_cost_per_token: Some(0.000002),
        input_cost_per_token_above_200k_tokens: Some(0.000004),
        output_cost_per_token: Some(0.000006),
        output_cost_per_token_above_200k_tokens: Some(0.000012),
        cache_read_input_token_cost: Some(0.0000003),
        cache_read_input_token_cost_above_200k_tokens: Some(0.0000006),
        ..Default::default()
    };
    let pricing = PricingService::new(
        HashMap::from([("xai/grok-4.5".into(), rates)]),
        HashMap::new(),
    );
    let messages = parse_local_unified_messages_with_pricing_uncached(
        codeaf_options(home.path(), false),
        Some(&pricing),
    )
    .await
    .unwrap();
    assert_eq!(messages.len(), 2);
    assert!((messages[0].cost - 0.48).abs() < 1e-7);
    assert!((messages[1].cost - 0.96).abs() < 1e-7);
}

#[tokio::test]
#[serial]
async fn codeaf_preserves_confirmed_charges_and_estimates_other_rows() {
    let home = common::temp_home();
    let dir = home.path().join(".codeaf/v3");
    fs::create_dir_all(&dir).unwrap();
    let cases = [
        (r#""price":"provider","usd":0.25"#, 0.25),
        (r#""price":"receipt","usd":0.125"#, 0.125),
        (r#""price":"list","usd":0.25"#, 0.0002),
        (r#""usd":0.25"#, 0.0002),
        (r#""price":"receipt","usd":0"#, 0.0002),
        (r#""price":"provider","usd":-1"#, 0.0002),
        (r#""price":"provider","usd":"invalid""#, 0.0002),
        (r#""price":"receipt""#, 0.0002),
    ];
    let rows = cases.iter().map(|(fields, _)| {
        format!(r#"{{"at":"2026-12-04T12:56:46Z","provider":"xai","model":"grok-4.5","in":100,{fields}}}"#)
    }).collect::<Vec<_>>().join("\n");
    fs::write(dir.join("usage.jsonl"), rows).unwrap();
    let rates = ModelPricing {
        input_cost_per_token: Some(0.000002),
        ..Default::default()
    };
    let pricing = PricingService::new(
        HashMap::from([("xai/grok-4.5".into(), rates)]),
        HashMap::new(),
    );
    let messages = parse_local_unified_messages_with_pricing_uncached(
        codeaf_options(home.path(), false),
        Some(&pricing),
    )
    .await
    .unwrap();
    assert_eq!(messages.len(), cases.len());
    for (message, (fields, expected)) in messages.iter().zip(cases) {
        assert_eq!(message.tokens.input, 100);
        assert!(
            (message.cost - expected).abs() < 1e-9,
            "{fields}: {}",
            message.cost
        );
    }
}
