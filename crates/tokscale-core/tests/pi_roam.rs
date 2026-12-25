mod common;

use common::EnvGuard;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tokscale_core::scanner::{scan_all_clients_with_scanner_settings, ScannerSettings};
use tokscale_core::sessions::pi_roam::parse_pi_roam_store;
use tokscale_core::{
    parse_local_clients, parse_local_unified_messages_with_pricing, ClientId, LocalParseOptions,
};

const SESSION: &str = "01a2a8b5-9759-7720-8710-bd6a984e29f6";
/// The kind of ID Pi Roam gives a provider that a person configured.
const PROVIDER_ID: &str = "01a2a8b5-9768-7720-8710-bd7d9f30dd7f";
const START: i64 = 1_798_126_802_886;

fn store_path(home: &Path, pi: &str) -> PathBuf {
    home.join("Library/Application Support/Pi/pis")
        .join(pi)
        .join("workers")
        .join(SESSION)
        .join("store.sqlite")
}

/// Create an empty session store with the tables this parser reads.
fn create_store(path: &Path) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        CREATE TABLE "pi.harness.durable:conversations" (
            "id" INTEGER NOT NULL, "owner_conversation_id" INTEGER NOT NULL,
            "owner_task_id" INTEGER NOT NULL, "record" TEXT NOT NULL,
            "record$v" INTEGER NOT NULL, "$v" INTEGER NOT NULL, PRIMARY KEY ("id")
        ) STRICT;
        CREATE TABLE "pi.harness.durable:entries" (
            "id" INTEGER NOT NULL, "conversation_id" INTEGER NOT NULL,
            "commit_seq" INTEGER NOT NULL, "record" TEXT NOT NULL,
            "record$v" INTEGER NOT NULL, "$v" INTEGER NOT NULL, PRIMARY KEY ("id")
        ) STRICT;
        "#,
    )
    .unwrap();
    conn
}

fn insert_conversation(conn: &Connection, id: i64, owner: i64, record: Value) {
    conn.execute(
        r#"INSERT INTO "pi.harness.durable:conversations" VALUES (?1, ?2, 0, ?3, 1, 1)"#,
        (id, owner, record.to_string()),
    )
    .unwrap();
}

fn insert_entry(conn: &Connection, id: i64, conversation: i64, version: i64, message: Value) {
    let record = json!({"id": id, "conversationId": conversation, "model": [message]});
    conn.execute(
        r#"INSERT INTO "pi.harness.durable:entries" VALUES (?1, ?2, 0, ?3, ?4, 1)"#,
        (id, conversation, record.to_string(), version),
    )
    .unwrap();
}

fn reply(provider: &str, model: &str, timestamp: i64, cost: f64) -> Value {
    json!({
        "role": "assistant",
        "content": [{"type": "text", "text": "Synthetic answer."}],
        "provider": provider,
        "model": model,
        "usage": {
            "input": 100, "output": 5, "cacheRead": 40, "cacheWrite": 3, "totalTokens": 148,
            "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": cost}
        },
        "stopReason": "stop",
        "timestamp": timestamp,
        "durationMs": 1200
    })
}

/// A session with a subagent (23), a subagent forked from the main conversation
/// (51), and every kind of entry that must not add usage of its own.
fn fill_store(conn: &Connection) {
    insert_conversation(conn, 1, 0, json!({"id": 1}));
    insert_conversation(
        conn,
        23,
        1,
        json!({"id": 23, "owner": {"conversationId": 1}}),
    );
    insert_conversation(
        conn,
        51,
        1,
        json!({"id": 51, "parent": {"conversationId": 1, "at": 11}, "owner": {"conversationId": 1}}),
    );

    insert_entry(
        conn,
        7,
        1,
        1,
        json!({"role": "user", "content": "Hello", "timestamp": START - 10}),
    );
    insert_entry(
        conn,
        11,
        1,
        1,
        reply(PROVIDER_ID, "claude-sonnet-4-5", START, 0.25),
    );
    insert_entry(
        conn,
        12,
        1,
        1,
        json!({"role": "toolResult", "toolName": "read", "content": [], "timestamp": START + 1}),
    );
    insert_entry(
        conn,
        13,
        1,
        1,
        json!({
            "role": "toolResult", "toolName": "search", "content": [], "timestamp": START + 2,
            "usage": {"input": 9, "output": 1, "cacheRead": 0, "cacheWrite": 0, "cost": {"total": 0.5}}
        }),
    );
    // A compaction leaves its summary, not what the summary cost.
    insert_entry(
        conn,
        14,
        1,
        1,
        json!({"role": "user", "content": "Synthetic summary", "timestamp": START + 3}),
    );
    insert_entry(
        conn,
        34,
        23,
        1,
        reply("anthropic", "claude-sonnet-4-5", START + 4, 0.25),
    );
    insert_entry(conn, 62, 51, 1, reply("custom", "faux-1", START + 5, 0.25));
    insert_entry(
        conn,
        70,
        1,
        2,
        reply("anthropic", "claude-sonnet-4-5", START + 6, 9.0),
    );
}

fn options(home: &Path) -> LocalParseOptions {
    LocalParseOptions {
        home_dir: Some(home.to_str().unwrap().to_string()),
        use_env_roots: false,
        clients: Some(vec!["pi".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    }
}

#[test]
fn test_parse_pi_roam_store_directly() {
    let dir = TempDir::new().unwrap();
    let path = store_path(dir.path(), "default");
    fill_store(&create_store(&path));

    let messages = parse_pi_roam_store(&path);
    let sub = format!("{SESSION}-23");
    let fork = format!("{SESSION}-51");
    let rows: Vec<_> = messages
        .iter()
        .map(|m| {
            (
                m.session_id.as_ref(),
                m.parent_session_id.as_deref(),
                m.provider_id.as_ref(),
                m.model_id.as_ref(),
                m.cost,
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            (SESSION, None, "anthropic", "claude-sonnet-4-5", 0.25),
            (SESSION, None, "pi", "tools/summaries", 0.5),
            (
                sub.as_str(),
                Some(SESSION),
                "anthropic",
                "claude-sonnet-4-5",
                0.25
            ),
            (fork.as_str(), Some(SESSION), "custom", "faux-1", 0.25),
        ]
    );

    let first = &messages[0];
    assert_eq!(first.client, "pi");
    assert_eq!(first.timestamp, START);
    assert_eq!(first.duration_ms, Some(1200));
    assert_eq!(first.tokens.input, 100);
    assert_eq!(first.tokens.output, 5);
    assert_eq!(first.tokens.cache_read, 40);
    assert_eq!(first.tokens.cache_write, 3);
}

#[test]
fn test_newer_conversation_records_do_not_hide_replies() {
    let dir = TempDir::new().unwrap();
    let path = store_path(dir.path(), "default");
    let conn = create_store(&path);
    fill_store(&conn);
    // Only a conversation's columns are read, not its record.
    conn.execute(
        r#"UPDATE "pi.harness.durable:conversations" SET "record$v" = 2"#,
        [],
    )
    .unwrap();
    assert_eq!(parse_pi_roam_store(&path).len(), 4);
}

#[test]
fn test_pi_roam_store_without_tables_is_empty() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("store.sqlite");
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE chord_meta (last_seq INTEGER);")
        .unwrap();
    assert!(parse_pi_roam_store(&path).is_empty());
}

#[test]
fn test_scanner_lists_only_session_stores() {
    let dir = TempDir::new().unwrap();
    let home = dir.path();
    let store = store_path(home, "default");
    create_store(&store);
    // Copies `pi-roam migrate` keeps repeat the sessions of the Pi they copy.
    create_store(&store_path(home, "default.pre-reset-1798126802886"));
    create_store(&store_path(home, "default.migrating"));
    // The server's store holds credentials.
    let server = home.join("Library/Application Support/Pi/pis/default/server/store.sqlite");
    create_store(&server);

    let scan = scan_all_clients_with_scanner_settings(
        home.to_str().unwrap(),
        &["pi".to_string()],
        false,
        &ScannerSettings::default(),
    );
    assert_eq!(scan.get(ClientId::Pi), &vec![store]);
}

#[cfg(unix)]
#[test]
fn test_scanner_skips_links_to_the_server_store() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new().unwrap();
    let home = dir.path();
    let store = store_path(home, "default");
    create_store(&store);
    let pis = home.join("Library/Application Support/Pi/pis");
    create_store(&pis.join("default/server/store.sqlite"));
    symlink("../server", pis.join("default/workers/linked")).unwrap();
    create_store(&pis.join("other/server/store.sqlite"));
    symlink(".", pis.join("other/workers")).unwrap();

    let scan = scan_all_clients_with_scanner_settings(
        home.to_str().unwrap(),
        &["pi".to_string()],
        false,
        &ScannerSettings::default(),
    );
    assert_eq!(scan.get(ClientId::Pi), &vec![store]);
}

#[test]
fn test_scanner_finds_linux_and_windows_data_dirs() {
    for data_dir in [".local/share/pi", "AppData/Local/Pi"] {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let store = home
            .join(data_dir)
            .join("pis/work/workers")
            .join(SESSION)
            .join("store.sqlite");
        create_store(&store);

        let scan = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["pi".to_string()],
            false,
            &ScannerSettings::default(),
        );
        assert_eq!(scan.get(ClientId::Pi), &vec![store], "{data_dir}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn test_local_parse_pi_roam_beside_pi_cold_and_warm() {
    let cache = TempDir::new().unwrap();
    let _env = EnvGuard::set(&[("TOKSCALE_CONFIG_DIR", cache.path().as_os_str())]);
    let dir = TempDir::new().unwrap();
    let home = dir.path();
    let transcripts = home.join(".pi/agent/sessions/--tmp--");
    fs::create_dir_all(&transcripts).unwrap();
    fs::write(
        transcripts.join("pi.jsonl"),
        r#"{"type":"session","id":"pi_ses_001","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp"}
{"type":"message","id":"msg_001","timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"assistant","model":"claude-3-5-sonnet","provider":"anthropic","usage":{"input":100,"output":50,"cacheRead":10,"cacheWrite":5,"totalTokens":165}}}
"#,
    )
    .unwrap();
    // The connection stays open, as a running Pi Roam's does, so new entries
    // are in the write-ahead log only.
    let conn = create_store(&store_path(home, "default"));
    fill_store(&conn);
    // The same session in a Pi restored from a backup.
    fill_store(&create_store(&store_path(home, "restored")));

    let local = parse_local_clients(options(home)).unwrap();
    assert_eq!(local.counts.get(ClientId::Pi), 5);

    for _ in 0..2 {
        let messages = parse_local_unified_messages_with_pricing(options(home), None)
            .await
            .unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages.iter().map(|m| m.cost).sum::<f64>(), 1.25);
    }

    insert_entry(
        &conn,
        80,
        1,
        1,
        reply("anthropic", "claude-sonnet-4-5", START + 7, 0.25),
    );
    let messages = parse_local_unified_messages_with_pricing(options(home), None)
        .await
        .unwrap();
    assert_eq!(messages.len(), 6);
    assert_eq!(messages.iter().map(|m| m.cost).sum::<f64>(), 1.5);
}
