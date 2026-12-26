//! End-to-end discovery and parsing of Code AF's `v3/usage.jsonl` log.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use serial_test::serial;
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

fn write_log(dir: &Path) -> PathBuf {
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
    path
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
    // A copy of the same log under a nested directory must not be scanned.
    write_log(&home.join(".codeaf/v3/projects/backup"));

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
