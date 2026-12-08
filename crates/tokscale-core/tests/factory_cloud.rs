mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serial_test::serial;
use tokscale_core::pricing::{litellm::ModelPricing, PricingService};
use tokscale_core::scanner::ScannerSettings;
use tokscale_core::sessions::factory_cloud::{credentials_identity, FactoryCloudCredentials};
use tokscale_core::{
    parse_local_clients, parse_local_unified_messages_with_pricing_uncached, ClientId,
    LocalParseOptions,
};

fn config_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        home.join("AppData/Roaming/tokscale")
    }
    #[cfg(not(target_os = "windows"))]
    {
        home.join(".config/tokscale")
    }
}

fn write_factory_cloud_cache(home: &Path, json: &str) -> PathBuf {
    let dir = config_dir(home).join("factory-cloud-cache");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("usage.json");
    fs::write(&path, json).unwrap();
    path
}

fn isolate_factory_cloud_environment() -> common::EnvGuard {
    const KEYS: [&str; 1] = ["FACTORY_API_KEY"];
    let guard = common::EnvGuard::capture(&KEYS);
    for key in KEYS {
        std::env::remove_var(key);
    }
    guard
}

fn factory_cloud_options(home: &Path) -> LocalParseOptions {
    LocalParseOptions {
        home_dir: Some(home.to_str().unwrap().to_string()),
        use_env_roots: false,
        clients: Some(vec!["factory-cloud".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    }
}

fn make_pricing_service() -> PricingService {
    let mut litellm_data = HashMap::new();
    litellm_data.insert(
        "claude-opus-4-6".to_string(),
        ModelPricing {
            input_cost_per_token: Some(0.000001),
            output_cost_per_token: Some(0.00001),
            cache_read_input_token_cost: Some(0.0000001),
            cache_creation_input_token_cost: Some(0.000002),
            ..Default::default()
        },
    );
    PricingService::new(litellm_data, HashMap::new())
}

const CACHE: &str = r#"{
    "version": 1,
    "syncedAt": "2026-11-14T12:00:00.000Z",
    "items": [
        {
            "date": "2026-11-14",
            "group_key": "claude-opus-4-6",
            "billable_tokens": 900000,
            "input_tokens": 1000,
            "output_tokens": 100,
            "cache_read_tokens": 6000,
            "cache_write_tokens": 500
        },
        {
            "date": "2026-11-14",
            "group_key": "factory-managed-model",
            "billable_tokens": 250000
        }
    ]
}"#;

#[tokio::test]
#[serial]
async fn factory_cloud_cache_is_discovered_parsed_and_priced() {
    let _guard = isolate_factory_cloud_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();
    write_factory_cloud_cache(home, CACHE);

    let pricing = make_pricing_service();
    let messages = parse_local_unified_messages_with_pricing_uncached(
        factory_cloud_options(home),
        Some(&pricing),
    )
    .await
    .unwrap();

    assert_eq!(messages.len(), 1);
    let message = &messages[0];
    assert_eq!(message.client.as_ref(), "factory-cloud");
    assert_eq!(
        message.session_id.as_ref(),
        "factory-cloud-2026-11-14-claude-opus-4-6"
    );
    assert_eq!(message.model_id.as_ref(), "claude-opus-4-6");
    assert_eq!(message.tokens.input, 1000);
    assert_eq!(message.tokens.output, 100);
    assert_eq!(message.tokens.cache_read, 6000);
    assert_eq!(message.tokens.cache_write, 500);
    let expected = 1000.0 * 0.000001 + 100.0 * 0.00001 + 6000.0 * 0.0000001 + 500.0 * 0.000002;
    assert!(
        (message.cost - expected).abs() < 1e-9,
        "cost {} != {expected}",
        message.cost
    );

    let parsed = parse_local_clients(factory_cloud_options(home)).unwrap();
    assert_eq!(parsed.counts.get(ClientId::FactoryCloud), 1);
}

#[tokio::test]
#[serial]
async fn session_scoped_cache_requires_matching_active_identity() {
    let _guard = isolate_factory_cloud_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();
    let mut cache: serde_json::Value = serde_json::from_str(CACHE).unwrap();
    cache["identity"] = serde_json::json!("user:user-a:org:org-1");
    let cache_path = write_factory_cloud_cache(home, &serde_json::to_string(&cache).unwrap());
    let cache_dir = cache_path.parent().unwrap();

    // No sidecar at all: the session cache must not be trusted.
    let messages =
        parse_local_unified_messages_with_pricing_uncached(factory_cloud_options(home), None)
            .await
            .unwrap();
    assert!(messages.is_empty(), "no sidecar means no active session proof");

    // A sidecar for a different user or org excludes the cache.
    fs::write(cache_dir.join("active-identity"), "user:user-b:org:org-1").unwrap();
    let messages =
        parse_local_unified_messages_with_pricing_uncached(factory_cloud_options(home), None)
            .await
            .unwrap();
    assert!(messages.is_empty(), "another user's cache must not count");
    fs::write(cache_dir.join("active-identity"), "user:user-a:org:org-2").unwrap();
    let messages =
        parse_local_unified_messages_with_pricing_uncached(factory_cloud_options(home), None)
            .await
            .unwrap();
    assert!(messages.is_empty(), "another org's cache must not count");

    // An empty sidecar (signed out) excludes it too.
    fs::write(cache_dir.join("active-identity"), "").unwrap();
    let messages =
        parse_local_unified_messages_with_pricing_uncached(factory_cloud_options(home), None)
            .await
            .unwrap();
    assert!(messages.is_empty(), "signed-out session must not count");

    // The matching identity admits it again.
    fs::write(cache_dir.join("active-identity"), "user:user-a:org:org-1").unwrap();
    let messages =
        parse_local_unified_messages_with_pricing_uncached(factory_cloud_options(home), None)
            .await
            .unwrap();
    assert_eq!(messages.len(), 1);
}

#[tokio::test]
#[serial]
async fn factory_cloud_cache_requires_matching_credential_scope() {
    let _guard = isolate_factory_cloud_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();
    let credentials = FactoryCloudCredentials {
        api_key: "devin_test_key".to_string(),
        user_ids: vec!["devin@example.com".to_string()],
        created_at: "2026-11-14T00:00:00Z".to_string(),
    };
    let mut cache: serde_json::Value = serde_json::from_str(CACHE).unwrap();
    cache["identity"] = serde_json::json!(credentials_identity(&credentials));
    let cache_path = write_factory_cloud_cache(home, &serde_json::to_string(&cache).unwrap());
    let cache_dir = cache_path.parent().unwrap();
    fs::write(
        cache_dir.join("credentials.json"),
        r#"{"apiKey":"devin_test_key","userIds":["devin@example.com"],"createdAt":"2026-11-14T00:00:00Z"}"#,
    )
    .unwrap();

    let messages =
        parse_local_unified_messages_with_pricing_uncached(factory_cloud_options(home), None)
            .await
            .unwrap();
    assert_eq!(messages.len(), 1);

    cache["identity"] = serde_json::json!("other-scope");
    fs::write(&cache_path, serde_json::to_string(&cache).unwrap()).unwrap();
    let messages =
        parse_local_unified_messages_with_pricing_uncached(factory_cloud_options(home), None)
            .await
            .unwrap();
    assert!(messages.is_empty());
}
