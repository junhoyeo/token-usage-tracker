mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serial_test::serial;
use tokscale_core::pricing::{litellm::ModelPricing, PricingService};
use tokscale_core::scanner::ScannerSettings;
use tokscale_core::sessions::devin_cloud::{credentials_identity, DevinCloudCredentials};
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

fn write_devin_cloud_cache(home: &Path, json: &str) -> PathBuf {
    let dir = config_dir(home).join("devin-cloud-cache");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("usage.json");
    fs::write(&path, json).unwrap();
    path
}

fn isolate_devin_cloud_environment() -> common::EnvGuard {
    const KEYS: [&str; 1] = ["DEVIN_API_KEY"];
    let guard = common::EnvGuard::capture(&KEYS);
    for key in KEYS {
        std::env::remove_var(key);
    }
    guard
}

fn devin_cloud_options(home: &Path) -> LocalParseOptions {
    LocalParseOptions {
        home_dir: Some(home.to_str().unwrap().to_string()),
        use_env_roots: false,
        clients: Some(vec!["devin-cloud".to_string()]),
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
            "timestamp": "2026-11-14",
            "session_id": "session-cloud-1",
            "user_id": "user-1",
            "user_email": "devin@example.com",
            "model_uid": "claude-opus-4-6",
            "consumption": {"message_count": 4, "user_message_count": 2},
            "tokens": {"input_tokens": 1000, "output_tokens": 100,
                "cache_read_tokens": 6000, "cache_write_tokens": 500}
        },
        {
            "timestamp": "2026-11-14",
            "session_id": "session-cloud-acu",
            "model_uid": "claude-opus-4-6",
            "consumption": {"billed_acus": 1.5, "message_count": 3}
        }
    ],
    "metadata": {"billing_strategy": "DOLLARS"}
}"#;

#[tokio::test]
#[serial]
async fn devin_cloud_cache_is_discovered_parsed_and_priced() {
    let _guard = isolate_devin_cloud_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();
    write_devin_cloud_cache(home, CACHE);

    let pricing = make_pricing_service();
    let messages = parse_local_unified_messages_with_pricing_uncached(
        devin_cloud_options(home),
        Some(&pricing),
    )
    .await
    .unwrap();

    assert_eq!(messages.len(), 1);
    let message = &messages[0];
    assert_eq!(message.client.as_ref(), "devin-cloud");
    assert_eq!(message.session_id.as_ref(), "session-cloud-1");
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

    let parsed = parse_local_clients(devin_cloud_options(home)).unwrap();
    assert_eq!(parsed.counts.get(ClientId::DevinCloud), 1);
}

#[tokio::test]
#[serial]
async fn devin_cloud_cache_requires_matching_credential_scope() {
    let _guard = isolate_devin_cloud_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();
    let credentials = DevinCloudCredentials {
        api_key: "devin_test_key".to_string(),
        user_ids: vec!["devin@example.com".to_string()],
        created_at: "2026-11-14T00:00:00Z".to_string(),
    };
    let mut cache: serde_json::Value = serde_json::from_str(CACHE).unwrap();
    cache["identity"] = serde_json::json!(credentials_identity(&credentials));
    let cache_path = write_devin_cloud_cache(home, &serde_json::to_string(&cache).unwrap());
    let cache_dir = cache_path.parent().unwrap();
    fs::write(
        cache_dir.join("credentials.json"),
        serde_json::to_string(&credentials).unwrap(),
    )
    .unwrap();

    let messages =
        parse_local_unified_messages_with_pricing_uncached(devin_cloud_options(home), None)
            .await
            .unwrap();
    assert_eq!(messages.len(), 1);

    cache["identity"] = serde_json::json!("other-scope");
    fs::write(&cache_path, serde_json::to_string(&cache).unwrap()).unwrap();
    let messages =
        parse_local_unified_messages_with_pricing_uncached(devin_cloud_options(home), None)
            .await
            .unwrap();
    assert!(messages.is_empty());
}
