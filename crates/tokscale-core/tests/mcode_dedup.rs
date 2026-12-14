use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};

use std::path::Path;
use tokscale_core::{
    parse_local_clients, parse_local_unified_messages_with_pricing, ClientId, LocalParseOptions,
};

mod common;
use common::EnvGuard;

fn options(home: &Path) -> LocalParseOptions {
    LocalParseOptions {
        home_dir: Some(home.to_string_lossy().into_owned()),
        use_env_roots: false,
        clients: Some(vec!["mcode".into()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: Default::default(),
    }
}
fn capture(envelope: bool, turn: &str) -> String {
    let usage = serde_json::json!({"inputTokens":1000,"outputTokens":250,"cacheReadTokens":400,"cacheWriteTokens":50});
    let model = serde_json::json!({"providerId":"minimax","modelId":"MiniMax-M2.7"});
    if envelope {
        serde_json::json!({"type":"exec.completed","sessionId":"session","turnId":turn,"timestampMs":1780000000000i64,"result":{"model":model,"usage":usage}}).to_string()
    } else {
        format!(
            "{}\n{}\n",
            serde_json::json!({"type":"message","message":{"role":"assistant","turnId":turn,"timestamp":1780000000000i64,"usage":usage}}),
            serde_json::json!({"type":"exec.result","sessionId":"session","turnId":turn,"model":model})
        )
    }
}
#[tokio::test]
#[serial_test::serial]
async fn copied_mcode_captures_are_one_turn_in_both_lanes_cold_and_warm() {
    let cache = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set(&[("TOKSCALE_CONFIG_DIR", cache.path().as_os_str())]);
    for envelope in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".config/tokscale/headless/mcode");
        std::fs::create_dir_all(&root).unwrap();
        let contents = capture(envelope, "turn-1");
        std::fs::write(root.join("a.jsonl"), &contents).unwrap();
        std::fs::write(root.join("b.jsonl"), &contents).unwrap();
        // Equal usage in another genuine turn must not collapse.
        std::fs::write(root.join("c.jsonl"), capture(envelope, "turn-2")).unwrap();
        let local = parse_local_clients(options(home.path())).unwrap();
        assert_eq!(local.messages.len(), 2);
        assert_eq!(local.counts.get(ClientId::Mcode), 2);
        assert_eq!(local.messages.iter().map(|m| m.input).sum::<i64>(), 2000);
        for _ in 0..2 {
            let messages = parse_local_unified_messages_with_pricing(options(home.path()), None)
                .await
                .unwrap();
            assert_eq!(messages.len(), 2);
            assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 2000);
            assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 500);
            assert_eq!(
                messages.iter().map(|m| m.tokens.cache_read).sum::<i64>(),
                800
            );
            assert_eq!(
                messages.iter().map(|m| m.tokens.cache_write).sum::<i64>(),
                100
            );
        }
    }
    assert!(cache.path().join("cache").exists());
}

fn runtime(home: &Path, session: &str) -> (PathBuf, LocalParseOptions) {
    let root = home.join(".minimax/v2/sessions");
    let dir = root.join(format!("2026/08/12/10-20-15-123-session_{session}"));
    fs::create_dir_all(dir.join("snapshots")).unwrap();
    fs::write(
        dir.join("manifest.json"),
        json!({
            "source":"local-runtime", "schemaVersion":1,"sessionId":session,
            "layout":"v2-final-dated-session", "paths":{"messages":"/untrusted/path"}
        })
        .to_string(),
    )
    .unwrap();
    let mut opts = options(home);
    opts.scanner_settings
        .extra_scan_paths
        .insert("mcode".into(), vec![root.clone(), root]);
    (dir, opts)
}

fn call(id: &str, turn: &str, model: &str, input: i64) -> Value {
    json!({"message_id":id,"turn_id":turn,"message":{
        "role":"assistant","model":model,"provider":"minimax","timestamp":1789890578370i64,
        "usage":{"input":input,"output":125,"cacheRead":200,"cacheWrite":25,"totalTokens":9999999,"cost":{"total":0}}
    }})
}

fn write_rows(path: &Path, rows: &[Value]) -> String {
    let mut canonical = Value::Array(rows.to_vec());
    canonical.sort_all_objects();
    let body = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(path, body + "\n").unwrap();
    format!("sha256:{:x}", Sha256::digest(canonical.to_string()))
}

fn marker(generation: usize, id: &str, revision: &str) -> Value {
    json!({"schemaVersion":1,"generation":generation+1,"producedBy":"llm_checkpoint",
        "parentSnapshot":{"generation":generation,"compactionId":id,"revision":revision}})
}

#[tokio::test]
#[serial_test::serial]
async fn mcode_explicit_history_reconciles_wrapped_calls_with_per_call_models_and_dates() {
    let cache = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set(&[("TOKSCALE_CONFIG_DIR", cache.path().as_os_str())]);
    let home = tempfile::tempdir().unwrap();
    let (dir, opts) = runtime(home.path(), "session");
    let a = call("msg-a", "turn:1", "MiniMax-M3", 480);
    let mut b = call("msg-b", "turn:1", "MiniMax-M3.1-Flash-Preview", 520);
    b["message"]["timestamp"] = json!(1789890579370i64);
    let c = call("msg-c", "turn:2", "MiniMax-M3", 480);
    write_rows(
        &dir.join("messages.jsonl"),
        &[a.clone(), b.clone(), c.clone()],
    );
    assert!(parse_local_clients(options(home.path()))
        .unwrap()
        .messages
        .is_empty());
    let capture_dir = home.path().join(".config/tokscale/headless/mcode");
    fs::create_dir_all(&capture_dir).unwrap();
    let file = capture_dir.join("capture.jsonl");
    for envelope in [true, false] {
        fs::write(&file, capture(envelope, "turn:1")).unwrap();
        for _ in 0..2 {
            let local = parse_local_clients(opts.clone()).unwrap();
            assert_eq!(local.counts.get(ClientId::Mcode), 3);
            assert_eq!(local.messages.iter().map(|m| m.input).sum::<i64>(), 1480);
            let all = parse_local_unified_messages_with_pricing(opts.clone(), None)
                .await
                .unwrap();
            assert_eq!(all.len(), 3);
            assert_eq!(all.iter().filter(|m| m.is_turn_start).count(), 2);
            assert_eq!(
                all.iter()
                    .filter(|m| m.agent.as_deref() == Some("headless"))
                    .count(),
                2
            );
            let flash = all
                .iter()
                .find(|m| m.model_id == "MiniMax-M3.1-Flash-Preview")
                .unwrap();
            assert_eq!(flash.timestamp, 1789890579370);
            assert_eq!(flash.tokens.total(), 870);
            assert!(!flash.is_turn_start);
        }
    }
    // Equal combined total, but different buckets. Preserve the complete capture.
    b["message"]["usage"]["input"] = json!(519);
    b["message"]["usage"]["output"] = json!(126);
    write_rows(&dir.join("messages.jsonl"), &[a, b, c]);
    let changed = parse_local_unified_messages_with_pricing(opts.clone(), None)
        .await
        .unwrap();
    assert_eq!(changed.len(), 2);
    assert!(changed
        .iter()
        .any(|m| m.model_id == "MiniMax-M2.7" && m.tokens.input == 1000));
    assert_eq!(parse_local_clients(opts.clone()).unwrap().messages.len(), 2);
    fs::remove_file(file).unwrap();
    let unwrapped = parse_local_unified_messages_with_pricing(opts, None)
        .await
        .unwrap();
    assert_eq!(unwrapped.len(), 3);
    assert!(unwrapped.iter().all(|m| m.agent.is_none()));
}

#[tokio::test]
#[serial_test::serial]
async fn mcode_follows_only_reachable_snapshots_and_rechecks_warm_revisions() {
    let cache = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set(&[("TOKSCALE_CONFIG_DIR", cache.path().as_os_str())]);
    let home = tempfile::tempdir().unwrap();
    let (dir, opts) = runtime(home.path(), "original");
    let first = dir.join("snapshots/g000000000000--first.jsonl");
    let second = dir.join("snapshots/g000000000001--second.jsonl");
    let active = dir.join("messages.jsonl");
    let old = call("msg-old", "t0", "MiniMax-M3", 300);
    let kept = call("msg-kept", "t1", "MiniMax-M3", 100);
    let revision = write_rows(&first, &[old.clone(), kept.clone()]);
    let mut note = json!({"message_id":"msg-note","turn_id":"t1","message":{"role":"user","timestamp":1789890578370i64}});
    note["message"]["archonCompaction"] = marker(0, "first", &revision);
    note["message"]["archonCompaction"]["schemaVersion"] = json!(2);
    let next = write_rows(&second, &[note, kept.clone()]);
    let mut last = call("msg-last", "t2", "MiniMax-M3", 100);
    last["history_artifact"] = marker(1, "second", &next);
    write_rows(&active, &[last, kept.clone()]);
    write_rows(
        &dir.join("snapshots/g000000000000--orphan.jsonl"),
        &[call("msg-orphan", "t0", "bad", 8000)],
    );
    for _ in 0..2 {
        let local = parse_local_clients(opts.clone()).unwrap();
        assert_eq!(local.counts.get(ClientId::Mcode), 3);
        let all = parse_local_unified_messages_with_pricing(opts.clone(), None)
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all.iter().map(|m| m.tokens.input).sum::<i64>(), 500);
    }
    // Only the oldest parent changes. A cached active file cannot hide that.
    write_rows(&first, &[call("msg-old", "t0", "MiniMax-M3", 9999)]);
    assert!(
        parse_local_unified_messages_with_pricing(opts.clone(), None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(parse_local_clients(opts.clone())
        .unwrap()
        .messages
        .is_empty());
    write_rows(&first, &[old.clone(), kept.clone()]);
    assert_eq!(
        parse_local_unified_messages_with_pricing(opts.clone(), None)
            .await
            .unwrap()
            .len(),
        3
    );
    // Rewind replaces active history. The old snapshots must become unreachable.
    write_rows(&active, &[kept]);
    assert_eq!(
        parse_local_unified_messages_with_pricing(opts.clone(), None)
            .await
            .unwrap()
            .len(),
        1
    );
    let (fork, _) = runtime(home.path(), "fork");
    write_rows(
        &fork.join("messages.jsonl"),
        &[call("msg-kept", "t1", "MiniMax-M3", 100), old],
    );
    assert_eq!(
        parse_local_unified_messages_with_pricing(opts, None)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[test]
#[serial_test::serial]
fn mcode_legacy_history_ignores_ledger_placeholders_and_ambiguous_overlaps() {
    let home = tempfile::tempdir().unwrap();
    let (dir, opts) = runtime(home.path(), "session");
    let real = call("msg-old", "turn", "MiniMax-M3", 123)["message"].clone();
    let mut placeholder = real.clone();
    placeholder["usage"] = json!({"totalTokens":900});
    let legacy = json!({"schemaVersion":1,"sessionId":"session","deleted":false,
        "watermark":{"sessionId":"session","lastSeq":1},"piHistory":[real,placeholder]});
    fs::write(dir.join("snapshot.json"), legacy.to_string()).unwrap();
    fs::write(dir.join("ledger.jsonl"), capture(true, "turn-1")).unwrap();
    let local = parse_local_clients(opts.clone()).unwrap();
    assert_eq!(local.messages.len(), 1);
    assert_eq!(local.messages[0].input, 123);
    let headless = home.path().join(".config/tokscale/headless/mcode");
    fs::create_dir_all(&headless).unwrap();
    fs::write(headless.join("session.jsonl"), capture(true, "turn-1")).unwrap();
    let local = parse_local_clients(opts.clone()).unwrap();
    assert_eq!(local.messages.len(), 1);
    assert_eq!(local.messages[0].input, 1000);
    write_rows(
        &dir.join("messages.jsonl"),
        &[call("msg-new", "turn-2", "MiniMax-M3", 10)],
    );
    assert_eq!(parse_local_clients(opts).unwrap().messages.len(), 2);
}

#[test]
#[serial_test::serial]
fn mcode_rejects_foreign_manifests_invalid_markers_and_incomplete_generations() {
    let home = tempfile::tempdir().unwrap();
    let (dir, opts) = runtime(home.path(), "session");
    let parent = dir.join("snapshots/g000000000000--checkpoint.jsonl");
    let child = dir.join("messages.jsonl");
    let old = call("msg-old", "old", "MiniMax-M3", 99);
    let revision = write_rows(&parent, &[old]);
    let mut live = call("msg-1", "turn", "MiniMax-M3", 10);
    let count = || {
        parse_local_clients(opts.clone())
            .unwrap()
            .counts
            .get(ClientId::Mcode)
    };
    for link in [
        marker(0, "../checkpoint", &revision),
        marker(0, "a\\b", &revision),
        marker(0, "missing", &revision),
        marker(1, "checkpoint", &revision),
        marker(0, "checkpoint", "sha256:bad"),
        json!({"generation":512,"schemaVersion":44}),
    ] {
        live["history_artifact"] = link;
        write_rows(&child, &[live.clone()]);
        assert_eq!(count(), 0);
    }
    live["history_artifact"] = marker(0, "checkpoint", &revision);
    write_rows(&child, &[live.clone()]);
    assert_eq!(count(), 2);
    fs::write(&child, format!("{live}\n{{\"message_id\":")).unwrap();
    assert_eq!(count(), 0);
    write_rows(&child, &[live]);
    fs::write(
        dir.join("manifest.json"),
        json!({"source":"remote","schemaVersion":1,
        "sessionId":"session","layout":"v2-final-dated-session"})
        .to_string(),
    )
    .unwrap();
    assert_eq!(count(), 0);
}

#[test]
#[serial_test::serial]
fn mcode_preserves_scoped_numeric_ids_and_skips_unattributed_or_invalid_usage() {
    let home = tempfile::tempdir().unwrap();
    let (one, opts) = runtime(home.path(), "a");
    let (two, _) = runtime(home.path(), "b");
    let valid = call("123", "same", "MiniMax-M3", 5);
    let mut missing = call("msg-missing", "same", "", 8);
    missing["message"]["provider"] = Value::Null;
    let mut wrong_role = call("msg-tool", "same", "MiniMax-M3", 9);
    wrong_role["message"]["role"] = json!("tool");
    let mut invalid = call("msg-invalid", "same", "MiniMax-M3", 9);
    invalid["message"]["timestamp"] = json!(0);
    write_rows(
        &one.join("messages.jsonl"),
        &[
            valid.clone(),
            missing,
            wrong_role,
            call("msg-negative", "same", "MiniMax-M3", -1),
            invalid,
        ],
    );
    write_rows(&two.join("messages.jsonl"), &[valid]);
    let local = parse_local_clients(opts).unwrap();
    assert_eq!(local.messages.len(), 2);
    assert_eq!(local.messages.iter().map(|m| m.input).sum::<i64>(), 10);
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn mcode_does_not_follow_session_or_history_symlinks() {
    use std::os::unix::fs::symlink;
    let home = tempfile::tempdir().unwrap();
    let (dir, opts) = runtime(home.path(), "session");
    let outside = home.path().join("elsewhere.jsonl");
    write_rows(&outside, &[call("msg-1", "one", "MiniMax-M3", 4)]);
    symlink(&outside, dir.join("messages.jsonl")).unwrap();
    let hidden = home.path().join("outside");
    fs::create_dir_all(&hidden).unwrap();
    fs::copy(dir.join("manifest.json"), hidden.join("manifest.json")).unwrap();
    fs::copy(&outside, hidden.join("messages.jsonl")).unwrap();
    symlink(
        &hidden,
        dir.parent().unwrap().join("00-00-00-000-session_external"),
    )
    .unwrap();
    assert!(parse_local_clients(opts).unwrap().messages.is_empty());
}

#[tokio::test]
#[serial_test::serial]
async fn mcode_single_owner_for_flat_envelope_and_runtime_copies_of_one_turn() {
    let cache = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set(&[("TOKSCALE_CONFIG_DIR", cache.path().as_os_str())]);
    let home = tempfile::tempdir().unwrap();
    let (dir, opts) = runtime(home.path(), "session");
    let (fork, _) = runtime(home.path(), "earlier-fork");
    let calls = [
        call("msg-a", "turn", "m1", 400),
        call("msg-b", "turn", "m2", 600),
    ];
    for root in [dir, fork] {
        write_rows(&root.join("messages.jsonl"), &calls);
    }
    let captures = home.path().join(".config/tokscale/headless/mcode");
    fs::create_dir_all(&captures).unwrap();
    let mut flat = [400, 600]
        .map(|input| {
            json!({"type":"message","message":{
        "role":"assistant","turnId":"turn","timestamp":1789890578370i64,
        "usage":{"inputTokens":input,"outputTokens":125,"cacheReadTokens":200,"cacheWriteTokens":25}
    }}).to_string()
        })
        .join("\n");
    flat.push('\n');
    flat.push_str(
        &json!({"type":"exec.result","sessionId":"session","turnId":"turn",
        "model":{"providerId":"minimax","modelId":"m2"}})
        .to_string(),
    );
    fs::write(captures.join("flat.jsonl"), flat).unwrap();
    fs::write(captures.join("envelope.jsonl"), capture(true, "turn")).unwrap();
    assert_eq!(parse_local_clients(opts.clone()).unwrap().messages.len(), 2);
    for _ in 0..2 {
        let all = parse_local_unified_messages_with_pricing(opts.clone(), None)
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all.iter().map(|m| m.tokens.total()).sum::<i64>(), 1700);
        assert!(all
            .iter()
            .all(|m| m.session_id == "session" && m.agent.as_deref() == Some("headless")));
        assert!(all.iter().any(|m| m.model_id == "m1"));
    }
}

#[test]
#[serial_test::serial]
fn mcode_active_history_keeps_usage_after_an_oversized_row() {
    use std::io::{Seek, SeekFrom, Write};
    let home = tempfile::tempdir().unwrap();
    let (dir, opts) = runtime(home.path(), "session");
    let mut file = fs::File::create(dir.join("messages.jsonl")).unwrap();
    writeln!(file, "{}", call("msg-a", "turn", "MiniMax-M3", 40)).unwrap();
    // A sparse gap exercises the real row limit without a large test fixture.
    file.seek(SeekFrom::Current(32 * 1024 * 1024 + 100))
        .unwrap();
    writeln!(file, "\n{}", call("msg-b", "turn", "MiniMax-M3", 50)).unwrap();
    drop(file);
    let local = parse_local_clients(opts).unwrap();
    assert_eq!(local.messages.len(), 2);
    assert_eq!(local.messages.iter().map(|m| m.input).sum::<i64>(), 90);
}

#[test]
#[serial_test::serial]
fn mcode_oversized_first_row_cannot_hide_a_parent_snapshot() {
    use std::io::{self, Read, Write};
    let home = tempfile::tempdir().unwrap();
    let (dir, opts) = runtime(home.path(), "session");
    let revision = write_rows(
        &dir.join("snapshots/g000000000000--checkpoint.jsonl"),
        &[call("msg-old", "old", "MiniMax-M3", 99)],
    );
    let active = dir.join("messages.jsonl");
    let mut first = call("msg-first", "turn", "MiniMax-M3", 40);
    first["history_artifact"] = marker(0, "checkpoint", &revision);
    let later = call("msg-later", "turn", "MiniMax-M3", 50);
    write_rows(&active, &[first.clone(), later.clone()]);
    assert_eq!(parse_local_clients(opts.clone()).unwrap().messages.len(), 3);

    // Keep the same valid marker beyond the row limit, then a readable
    // call. Returning only that call would silently drop the prior history.
    let mut file = fs::File::create(active).unwrap();
    io::copy(&mut io::repeat(b' ').take(32 * 1024 * 1024), &mut file).unwrap();
    writeln!(file, "{first}\n{later}").unwrap();
    drop(file);
    assert!(parse_local_clients(opts).unwrap().messages.is_empty());
}
