use std::path::Path;
use tempfile::TempDir;
use tokscale_core::{
    parse_local_clients, parse_local_unified_messages_with_pricing_uncached,
    scanner::{scan_all_clients_with_scanner_settings, ScannerSettings},
    ClientId, LocalParseOptions,
};

fn qoder_options(home: &Path) -> LocalParseOptions {
    LocalParseOptions {
        home_dir: Some(home.to_str().unwrap().to_string()),
        use_env_roots: false,
        clients: Some(vec!["qoder".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    }
}

#[tokio::test]
async fn test_qoder_and_qoder_cn_scanning_and_fork_dedup() {
    let dir = TempDir::new().unwrap();
    let home = dir.path();

    let qoder_proj = home.join(".qoder/projects/app-intl");
    let qoder_cn_proj = home.join(".qoder-cn/projects/app-cn");
    std::fs::create_dir_all(&qoder_proj).unwrap();
    std::fs::create_dir_all(&qoder_cn_proj).unwrap();

    // Parent session in ~/.qoder
    std::fs::write(
        qoder_proj.join("sess-intl-1.jsonl"),
        concat!(
            r#"{"type":"user","uuid":"u-1","sessionId":"sess-intl-1","cwd":"/work/app-intl","timestamp":"2026-11-07T10:00:00.000Z","message":{"role":"user","content":"Hello Qoder"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a-1","sessionId":"sess-intl-1","cwd":"/work/app-intl","timestamp":"2026-11-07T10:00:02.000Z","message":{"id":"msg_intl_1","role":"assistant","model":"qwen3.8-max","stop_reason":"end_turn","content":[{"type":"text","text":"Hi!"}],"usage":{"input_tokens":500,"output_tokens":120,"cache_read_input_tokens":300,"cache_creation_input_tokens":50}}}"#,
            "\n"
        ),
    )
    .unwrap();

    // Forked session in ~/.qoder replaying msg_intl_1 plus a new turn msg_intl_2
    std::fs::write(
        qoder_proj.join("sess-intl-fork.jsonl"),
        concat!(
            r#"{"type":"assistant","uuid":"a-1","sessionId":"sess-intl-fork","cwd":"/work/app-intl","timestamp":"2026-11-07T10:00:02.000Z","message":{"id":"msg_intl_1","role":"assistant","model":"qwen3.8-max","stop_reason":"end_turn","content":[{"type":"text","text":"Hi!"}],"usage":{"input_tokens":500,"output_tokens":120,"cache_read_input_tokens":300,"cache_creation_input_tokens":50}}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a-2","sessionId":"sess-intl-fork","cwd":"/work/app-intl","timestamp":"2026-11-07T10:01:00.000Z","message":{"id":"msg_intl_2","role":"assistant","model":"qwen3.8-max","stop_reason":"end_turn","content":[{"type":"text","text":"Fork reply"}],"usage":{"input_tokens":600,"output_tokens":80,"cache_read_input_tokens":400,"cache_creation_input_tokens":0}}}"#,
            "\n"
        ),
    )
    .unwrap();

    // Qoder CN session in ~/.qoder-cn with scrubbed managed-model usage
    let cn_prompt = "x".repeat(400); // ~100 input tokens
    let cn_reply = "y".repeat(200); // ~50 output tokens
    std::fs::write(
        qoder_cn_proj.join("sess-cn-1.jsonl"),
        format!(
            concat!(
                r#"{{"type":"user","uuid":"u-cn-1","sessionId":"sess-cn-1","cwd":"/work/app-cn","timestamp":"2026-11-07T11:00:00.000Z","message":{{"role":"user","content":"{cn_prompt}"}}}}"#,
                "\n",
                r#"{{"type":"assistant","uuid":"a-cn-1","sessionId":"sess-cn-1","cwd":"/work/app-cn","timestamp":"2026-11-07T11:00:03.000Z","message":{{"id":"msg_cn_1","role":"assistant","model":"qwen3.8-max","stop_reason":"end_turn","content":[{{"type":"text","text":"{cn_reply}"}}],"usage":{{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"credits":0.5,"billable":true}}}}}}"#,
                "\n"
            ),
            cn_prompt = cn_prompt,
            cn_reply = cn_reply,
        ),
    )
    .unwrap();

    let scan = scan_all_clients_with_scanner_settings(
        home.to_str().unwrap(),
        &["qoder".to_string()],
        false,
        &ScannerSettings::default(),
    );
    assert_eq!(scan.get(ClientId::Qoder).len(), 3);

    let parsed = parse_local_clients(qoder_options(home)).unwrap();
    // 2 unique messages from ~/.qoder (msg_intl_1 deduplicated across fork + msg_intl_2)
    // + 1 message from ~/.qoder-cn (msg_cn_1) = 3 total messages
    assert_eq!(parsed.counts.get(ClientId::Qoder), 3);
    assert_eq!(parsed.messages.len(), 3);

    let uncached = parse_local_unified_messages_with_pricing_uncached(qoder_options(home), None)
        .await
        .unwrap();
    assert_eq!(uncached.len(), 3);
}

#[tokio::test]
async fn test_qoder_gist_representative_schema_periods() {
    let dir = TempDir::new().unwrap();
    let home = dir.path();
    let qoder_cn_proj = home.join(".qoder-cn/projects/sample-periods");
    std::fs::create_dir_all(&qoder_cn_proj).unwrap();

    // 1. Period 01 (v1.1.5): assistant message has NO usage field at all.
    // Also contains lines without `version` field (workspace-directories, runtime-config, ai-title).
    // Prompt = 400 'a's (~100 tokens), thinking = 200 'b's (~50 tokens), reply = 600 'c's (~150 tokens).
    let p1_prompt = "a".repeat(400);
    let p1_thinking = "b".repeat(200);
    let p1_reply = "c".repeat(600);
    std::fs::write(
        qoder_cn_proj.join("01_v115_no_usage.jsonl"),
        format!(
            concat!(
                r#"{{"type":"workspace-directories","sessionId":"sess-01","directories":["C:\\Users\\user\\work"]}}"#, "\n",
                r#"{{"type":"runtime-config","sessionId":"sess-01","model":"qmodel_preview","timestamp":1784988512000}}"#, "\n",
                r#"{{"type":"user","uuid":"u-01","sessionId":"sess-01","version":"1.1.5","timestamp":"2026-07-25T14:10:00.000Z","message":{{"role":"user","content":"{p1_prompt}"}}}}"#, "\n",
                r#"{{"type":"ai-title","sessionId":"sess-01","aiTitle":"Test 01"}}"#, "\n",
                r#"{{"type":"assistant","uuid":"a-01-0","sessionId":"sess-01","version":"1.1.5","timestamp":"2026-07-25T14:12:05.000Z","message":{{"id":"msg_01","type":"message","role":"assistant","model":"qmodel_preview","content":[{{"type":"thinking","thinking":"{p1_thinking}"}}]}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"a-01-1","sessionId":"sess-01","version":"1.1.5","timestamp":"2026-07-25T14:12:05.000Z","message":{{"id":"msg_01","type":"message","role":"assistant","model":"qmodel_preview","content":[{{"type":"text","text":"{p1_reply}"}}]}}}}"#, "\n"
            ),
            p1_prompt = p1_prompt,
            p1_thinking = p1_thinking,
            p1_reply = p1_reply,
        ),
    )
    .unwrap();

    // 2. Period 02 (v1.1.28): usage present but all token fields are zeroed (credits & billable present).
    let p2_prompt = "d".repeat(800); // ~200 tokens
    let p2_reply = "e".repeat(400); // ~100 tokens
    std::fs::write(
        qoder_cn_proj.join("02_v1128_zero_usage.jsonl"),
        format!(
            concat!(
                r#"{{"type":"workspace-directories","sessionId":"sess-02","directories":["C:\\Users\\user\\work"]}}"#, "\n",
                r#"{{"type":"runtime-config","sessionId":"sess-02","model":"qmodel_38max","timestamp":1787384131000}}"#, "\n",
                r#"{{"type":"user","uuid":"u-02","sessionId":"sess-02","version":"1.1.28","timestamp":"2026-08-22T06:35:31.000Z","message":{{"role":"user","content":"{p2_prompt}"}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"a-02","sessionId":"sess-02","version":"1.1.28","timestamp":"2026-08-22T06:35:40.000Z","message":{{"id":"msg_02","type":"message","role":"assistant","model":"qmodel_38max","content":[{{"type":"text","text":"{p2_reply}"}}],"usage":{{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"credits":8.229,"billable":true,"context_usage_ratio":0.135}}}}}}"#, "\n"
            ),
            p2_prompt = p2_prompt,
            p2_reply = p2_reply,
        ),
    )
    .unwrap();

    // 3. Period 05 (v1.1.76): authoritative non-zero usage with token exposure enabled.
    std::fs::write(
        qoder_cn_proj.join("05_v1176_nonzero_tokens.jsonl"),
        concat!(
            r#"{"type":"workspace-directories","sessionId":"sess-05","directories":["C:\\Users\\user\\work"]}"#, "\n",
            r#"{"type":"runtime-config","sessionId":"sess-05","model":"qfmodel","timestamp":1792658910000}"#, "\n",
            r#"{"type":"user","uuid":"u-05","sessionId":"sess-05","version":"1.1.76","businessModelKey":"qfmodel","timestamp":"2026-10-22T08:48:30.000Z","message":{"role":"user","content":"Optimize build"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a-05","sessionId":"sess-05","version":"1.1.76","timestamp":"2026-10-22T08:48:35.000Z","message":{"id":"msg_05","type":"message","role":"assistant","model":"qfmodel","content":[{"type":"text","text":"Done"}],"usage":{"input_tokens":4304,"output_tokens":16,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"credits":0.1204,"billable":false}}}"#, "\n"
        ),
    )
    .unwrap();

    // 4. Period 07 (v1.1.84): model is generic "auto", resolved via user.businessModelKey and runtime-config.model.
    std::fs::write(
        qoder_cn_proj.join("07_v1184_model_auto.jsonl"),
        concat!(
            r#"{"type":"workspace-directories","sessionId":"sess-07","directories":["C:\\Users\\user\\work"]}"#, "\n",
            r#"{"type":"runtime-config","sessionId":"sess-07","model":"gfmodel","timestamp":1794041573000}"#, "\n",
            r#"{"type":"user","uuid":"u-07-1","sessionId":"sess-07","version":"1.1.84","businessModelKey":"gfmodel","timestamp":"2026-11-07T08:56:16.000Z","message":{"role":"user","content":"First turn"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a-07-1","sessionId":"sess-07","version":"1.1.84","timestamp":"2026-11-07T08:56:28.000Z","message":{"id":"msg_07_1","type":"message","role":"assistant","model":"auto","content":[{"type":"text","text":"Turn 1 reply"}],"usage":{"input_tokens":28067,"output_tokens":272,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#, "\n",
            r#"{"type":"user","uuid":"u-07-2","sessionId":"sess-07","version":"1.1.84","timestamp":"2026-11-07T08:56:33.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":"tool output"}]}}"#, "\n",
            r#"{"type":"assistant","uuid":"a-07-2","sessionId":"sess-07","version":"1.1.84","timestamp":"2026-11-07T08:56:44.000Z","message":{"id":"msg_07_2","type":"message","role":"assistant","model":"auto","content":[{"type":"text","text":"Turn 2 reply"}],"usage":{"input_tokens":32057,"output_tokens":295,"cache_read_input_tokens":9856,"cache_creation_input_tokens":0}}}"#, "\n"
        ),
    )
    .unwrap();

    // 5. Fallback session: model: "auto", no user businessModelKey -> fallback to runtime-config.model = "dfmodel"
    std::fs::write(
        qoder_cn_proj.join("07_fallback_runtime_config.jsonl"),
        concat!(
            r#"{"type":"runtime-config","sessionId":"sess-df","model":"dfmodel","timestamp":1794050000000}"#, "\n",
            r#"{"type":"user","uuid":"u-df","sessionId":"sess-df","version":"1.1.84","timestamp":"2026-11-07T12:00:00.000Z","message":{"role":"user","content":"Prompt without key"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a-df","sessionId":"sess-df","version":"1.1.84","timestamp":"2026-11-07T12:00:05.000Z","message":{"id":"msg_df","type":"message","role":"assistant","model":"auto","content":[{"type":"text","text":"DF reply"}],"usage":{"input_tokens":15000,"output_tokens":120,"cache_read_input_tokens":5000,"cache_creation_input_tokens":0}}}"#, "\n"
        ),
    )
    .unwrap();

    // 6. Dynamic runtime-config switch: session starts with gfmodel, runtime-config changes to dfmodel,
    // subsequent turn without businessModelKey resolves to dfmodel (deepseek-v3 / deepseek).
    std::fs::write(
        qoder_cn_proj.join("08_dynamic_runtime_config.jsonl"),
        concat!(
            r#"{"type":"runtime-config","sessionId":"sess-dyn","model":"gfmodel","timestamp":1794050000000}"#, "\n",
            r#"{"type":"user","uuid":"u-dyn-1","sessionId":"sess-dyn","version":"1.1.84","businessModelKey":"gfmodel","timestamp":"2026-11-07T13:00:00.000Z","message":{"role":"user","content":"Initial prompt"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a-dyn-1","sessionId":"sess-dyn","version":"1.1.84","timestamp":"2026-11-07T13:00:05.000Z","message":{"id":"msg_dyn_1","type":"message","role":"assistant","model":"auto","content":[{"type":"text","text":"GF reply"}],"usage":{"input_tokens":10000,"output_tokens":80,"cache_read_input_tokens":2000,"cache_creation_input_tokens":0}}}"#, "\n",
            r#"{"type":"runtime-config","sessionId":"sess-dyn","model":"dfmodel","timestamp":1794050010000}"#, "\n",
            r#"{"type":"user","uuid":"u-dyn-2","sessionId":"sess-dyn","version":"1.1.84","timestamp":"2026-11-07T13:01:00.000Z","message":{"role":"user","content":"Followup without key"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a-dyn-2","sessionId":"sess-dyn","version":"1.1.84","timestamp":"2026-11-07T13:01:05.000Z","message":{"id":"msg_dyn_2","type":"message","role":"assistant","model":"auto","content":[{"type":"text","text":"DF dynamic reply"}],"usage":{"input_tokens":12000,"output_tokens":90,"cache_read_input_tokens":3000,"cache_creation_input_tokens":0}}}"#, "\n"
        ),
    )
    .unwrap();

    let scan = scan_all_clients_with_scanner_settings(
        home.to_str().unwrap(),
        &["qoder".to_string()],
        false,
        &ScannerSettings::default(),
    );
    assert_eq!(scan.get(ClientId::Qoder).len(), 6);

    let parsed = parse_local_clients(qoder_options(home)).unwrap();
    // 1 (p1) + 1 (p2) + 1 (p5) + 2 (p7 turns 1 & 2) + 1 (fallback) + 2 (dynamic) = 8 messages
    assert_eq!(parsed.counts.get(ClientId::Qoder), 8);
    assert_eq!(parsed.messages.len(), 8);

    // Check Period 01: absent usage -> estimated tokens
    let m01 = parsed
        .messages
        .iter()
        .find(|m| m.session_id.as_ref() == "sess-01")
        .expect("sess-01");
    assert_eq!(m01.model_id.as_ref(), "qmodel_preview");
    assert_eq!(m01.provider_id.as_ref(), "qwen");
    assert_eq!(m01.pricing_model_id.as_deref(), None);
    assert_eq!(m01.input, 100);
    assert_eq!(m01.output, 150);
    assert_eq!(m01.reasoning, 50);

    // Check Period 02: zeroed usage -> estimated tokens
    let m02 = parsed
        .messages
        .iter()
        .find(|m| m.session_id.as_ref() == "sess-02")
        .expect("sess-02");
    assert_eq!(m02.model_id.as_ref(), "qmodel_38max");
    assert_eq!(m02.provider_id.as_ref(), "qwen");
    assert_eq!(m02.pricing_model_id.as_deref(), None);
    assert_eq!(m02.input, 200);
    assert_eq!(m02.output, 100);

    // Check Period 05: authoritative non-zero usage
    let m05 = parsed
        .messages
        .iter()
        .find(|m| m.session_id.as_ref() == "sess-05")
        .expect("sess-05");
    assert_eq!(m05.model_id.as_ref(), "qfmodel");
    assert_eq!(m05.provider_id.as_ref(), "qwen");
    assert_eq!(m05.pricing_model_id.as_deref(), None);
    assert_eq!(m05.input, 4304);
    assert_eq!(m05.output, 16);

    // Check Period 07: model "auto" resolved via businessModelKey gfmodel -> zai
    let mut sess_07_msgs: Vec<_> = parsed
        .messages
        .iter()
        .filter(|m| m.session_id.as_ref() == "sess-07")
        .collect();
    sess_07_msgs.sort_by_key(|m| m.timestamp);
    assert_eq!(sess_07_msgs.len(), 2);

    let m07_1 = sess_07_msgs[0];
    assert_eq!(m07_1.model_id.as_ref(), "gfmodel");
    assert_eq!(m07_1.provider_id.as_ref(), "zai");
    assert_eq!(m07_1.pricing_model_id.as_deref(), None);
    assert_eq!(m07_1.input, 28067);
    assert_eq!(m07_1.output, 272);

    let m07_2 = sess_07_msgs[1];
    assert_eq!(m07_2.model_id.as_ref(), "gfmodel");
    assert_eq!(m07_2.provider_id.as_ref(), "zai");
    assert_eq!(m07_2.pricing_model_id.as_deref(), None);
    assert_eq!(m07_2.input, 32057);
    assert_eq!(m07_2.output, 295);
    assert_eq!(m07_2.cache_read, 9856);

    // Check Fallback: model "auto" resolved via runtime-config dfmodel -> deepseek
    let m_df = parsed
        .messages
        .iter()
        .find(|m| m.session_id.as_ref() == "sess-df")
        .expect("sess-df");
    assert_eq!(m_df.model_id.as_ref(), "dfmodel");
    assert_eq!(m_df.provider_id.as_ref(), "deepseek");
    assert_eq!(m_df.pricing_model_id.as_deref(), None);
    assert_eq!(m_df.input, 15000);
    assert_eq!(m_df.output, 120);
    assert_eq!(m_df.cache_read, 5000);

    // Check Dynamic runtime-config change: Turn 1 gfmodel, Turn 2 dfmodel
    let mut sess_dyn_msgs: Vec<_> = parsed
        .messages
        .iter()
        .filter(|m| m.session_id.as_ref() == "sess-dyn")
        .collect();
    sess_dyn_msgs.sort_by_key(|m| m.timestamp);
    assert_eq!(sess_dyn_msgs.len(), 2);

    let mdyn_1 = sess_dyn_msgs[0];
    assert_eq!(mdyn_1.model_id.as_ref(), "gfmodel");
    assert_eq!(mdyn_1.provider_id.as_ref(), "zai");
    assert_eq!(mdyn_1.pricing_model_id.as_deref(), None);
    assert_eq!(mdyn_1.input, 10000);
    assert_eq!(mdyn_1.output, 80);
    assert_eq!(mdyn_1.cache_read, 2000);

    let mdyn_2 = sess_dyn_msgs[1];
    assert_eq!(mdyn_2.model_id.as_ref(), "dfmodel");
    assert_eq!(mdyn_2.provider_id.as_ref(), "deepseek");
    assert_eq!(mdyn_2.pricing_model_id.as_deref(), None);
    assert_eq!(mdyn_2.input, 12000);
    assert_eq!(mdyn_2.output, 90);
    assert_eq!(mdyn_2.cache_read, 3000);

    let uncached = parse_local_unified_messages_with_pricing_uncached(qoder_options(home), None)
        .await
        .unwrap();
    assert_eq!(uncached.len(), 8);
}

fn create_migration_ledger(db_path: &Path) -> rusqlite::Connection {
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE migration_ledger (
            source_product TEXT NOT NULL,
            source_ref TEXT NOT NULL,
            target_session_id TEXT NOT NULL,
            target_jsonl_path TEXT NOT NULL,
            imported_at INTEGER NOT NULL,
            status TEXT NOT NULL,
            emitted_line_count INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (source_product, source_ref)
        );
        "#,
    )
    .unwrap();
    conn
}

#[tokio::test]
async fn test_qoder_imported_codex_history_not_double_counted_and_keeps_native_tail() {
    let dir = TempDir::new().unwrap();
    let home = dir.path();

    // 1. Original Codex rollout with authoritative token usage.
    let codex_dir = home.join(".codex/sessions/2026/11/20");
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(
        codex_dir.join("rollout-2026-11-20T10-00-00-codex-thread-1.jsonl"),
        concat!(
            r#"{"timestamp":"2026-11-20T10:00:00.000Z","type":"session_meta","payload":{"id":"codex-thread-1","cwd":"/work/demo"}}"#, "\n",
            r#"{"timestamp":"2026-11-20T10:00:00.500Z","type":"turn_context","payload":{"model":"gpt-5.3-codex"}}"#, "\n",
            r#"{"timestamp":"2026-11-20T10:00:02.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1500,"cached_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":0,"total_tokens":1700},"last_token_usage":{"input_tokens":1500,"cached_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":0,"total_tokens":1700}}}}"#, "\n"
        ),
    )
    .unwrap();

    let qoder_proj = home.join(".qoder/projects/demo");
    std::fs::create_dir_all(&qoder_proj).unwrap();

    let big_prompt = "x".repeat(4000);
    let imported_at_ms: i64 = 1_795_564_800_000; // 2026-11-25T00:00:00Z

    // 2. Pure imported Codex session: 2 header lines + 3 emitted message lines + active-leaf footer.
    // Physical line numbers (4, 5) exceed emitted_line_count (3). The trailing imported assistant
    // intentionally omits `timestamp` and uses a unique message id so that counting physical lines
    // instead of emitted message lines would fail this test rather than being masked by timestamp.
    let pure_import_path = qoder_proj.join("qoder-imported-pure.jsonl");
    std::fs::write(
        &pure_import_path,
        format!(
            concat!(
                r#"{{"type":"workspace-directories","sessionId":"qoder-imported-pure","directories":["/work/demo"]}}"#, "\n",
                r#"{{"type":"runtime-config","sessionId":"qoder-imported-pure","model":"auto","reasoningEffort":null,"contextWindow":null,"timestamp":1795082400000}}"#, "\n",
                r#"{{"type":"user","uuid":"imp-u1","sessionId":"qoder-imported-pure","cwd":"/work/demo","entrypoint":"cli","timestamp":"2026-11-20T10:00:00.000Z","message":{{"role":"user","content":"{big_prompt}"}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"imp-a1","parentUuid":"imp-u1","sessionId":"qoder-imported-pure","cwd":"/work/demo","entrypoint":"cli","timestamp":"2026-11-20T10:00:01.000Z","message":{{"id":"msg_imp_a1","type":"message","role":"assistant","model":"auto","content":[{{"type":"text","text":"done 1"}}]}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"imp-a2","parentUuid":"imp-a1","sessionId":"qoder-imported-pure","cwd":"/work/demo","entrypoint":"cli","message":{{"id":"msg_imp_a2","type":"message","role":"assistant","model":"auto","content":[{{"type":"text","text":"done 2"}}]}}}}"#, "\n",
                r#"{{"type":"active-leaf","leafUuid":"imp-a2","explicit":false,"sessionId":"qoder-imported-pure"}}"#, "\n"
            ),
            big_prompt = big_prompt,
        ),
    )
    .unwrap();

    // 3. Imported Codex session (2 headers + 4 emitted message lines = physical lines 3..6)
    // followed by two native Qoder turns (one authoritative, one managed-model missing usage)
    // AND a native subagent spawned later.
    let continued_path = qoder_proj.join("qoder-imported-continued.jsonl");
    let native_prompt = "n".repeat(400);
    let native_reply = "r".repeat(200);
    std::fs::write(
        &continued_path,
        format!(
            concat!(
                r#"{{"type":"workspace-directories","sessionId":"qoder-imported-continued","directories":["/work/demo"]}}"#, "\n",
                r#"{{"type":"runtime-config","sessionId":"qoder-imported-continued","model":"auto","timestamp":1795082400000}}"#, "\n",
                r#"{{"type":"user","uuid":"c-u1","sessionId":"qoder-imported-continued","entrypoint":"cli","timestamp":"2026-11-20T10:00:00.000Z","message":{{"role":"user","content":"{big_prompt}"}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"c-a1","sessionId":"qoder-imported-continued","entrypoint":"cli","timestamp":"2026-11-20T10:00:01.000Z","message":{{"id":"msg_c_a1","role":"assistant","model":"auto","content":[{{"type":"text","text":"old 1"}}]}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"c-a2","sessionId":"qoder-imported-continued","entrypoint":"cli","timestamp":"2026-11-20T10:00:03.000Z","message":{{"id":"msg_c_a2","role":"assistant","model":"auto","content":[{{"type":"text","text":"old 2 beyond emitted_line_count"}}]}}}}"#, "\n",
                r#"{{"type":"user","uuid":"c-u2","sessionId":"qoder-imported-continued","entrypoint":"cli","timestamp":"2026-11-20T10:00:04.000Z","message":{{"role":"user","content":"dangling imported prompt"}}}}"#, "\n",
                r#"{{"type":"active-leaf","leafUuid":"c-u2","explicit":false,"sessionId":"qoder-imported-continued"}}"#, "\n",
                r#"{{"type":"user","uuid":"nat-u1","sessionId":"qoder-imported-continued","businessModelKey":"qwen3.8-max","timestamp":"2026-11-25T10:05:00.000Z","message":{{"role":"user","content":"continue in qoder"}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"nat-a1","sessionId":"qoder-imported-continued","timestamp":"2026-11-25T10:05:05.000Z","message":{{"id":"msg_nat_1","role":"assistant","model":"auto","content":[{{"type":"text","text":"native authoritative"}}],"usage":{{"input_tokens":320,"output_tokens":45,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#, "\n",
                r#"{{"type":"user","uuid":"nat-u2","sessionId":"qoder-imported-continued","businessModelKey":"qmodel_preview","timestamp":"2026-11-25T10:06:00.000Z","message":{{"role":"user","content":"{native_prompt}"}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"nat-a2","sessionId":"qoder-imported-continued","timestamp":"2026-11-25T10:06:04.000Z","message":{{"id":"msg_nat_2","role":"assistant","model":"auto","content":[{{"type":"text","text":"{native_reply}"}}]}}}}"#, "\n"
            ),
            big_prompt = big_prompt,
            native_prompt = native_prompt,
            native_reply = native_reply,
        ),
    )
    .unwrap();

    // Native subagent created after continuing the imported session must NOT be suppressed.
    let subagent_dir = qoder_proj.join("qoder-imported-continued/subagents");
    std::fs::create_dir_all(&subagent_dir).unwrap();
    std::fs::write(
        subagent_dir.join("agent-sub1.jsonl"),
        concat!(
            r#"{"type":"user","uuid":"sub-u1","sessionId":"qoder-imported-continued","isSidechain":true,"agentId":"sub1","timestamp":"2026-11-25T10:07:00.000Z","message":{"role":"user","content":"check tests"}}"#, "\n",
            r#"{"type":"assistant","uuid":"sub-a1","sessionId":"qoder-imported-continued","isSidechain":true,"agentId":"sub1","timestamp":"2026-11-25T10:07:03.000Z","message":{"id":"msg_sub_1","role":"assistant","model":"qwen3.8-max","content":[{"type":"text","text":"subagent ok"}],"usage":{"input_tokens":90,"output_tokens":20}}}"#, "\n"
        ),
    )
    .unwrap();

    // 4. Qoder IDE Quest migration (same product family, not an external client): keep estimating.
    let quest_path = qoder_proj.join("qoder-quest-migrated.jsonl");
    std::fs::write(
        &quest_path,
        format!(
            concat!(
                r#"{{"type":"user","uuid":"q-u1","sessionId":"qoder-quest-migrated","timestamp":"2026-11-20T09:00:00.000Z","message":{{"role":"user","content":"{native_prompt}"}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"q-a1","sessionId":"qoder-quest-migrated","timestamp":"2026-11-20T09:00:02.000Z","message":{{"id":"msg_quest_1","role":"assistant","model":"auto","content":[{{"type":"text","text":"{native_reply}"}}]}}}}"#, "\n"
            ),
            native_prompt = native_prompt,
            native_reply = native_reply,
        ),
    )
    .unwrap();

    // 5. Ordinary native Qoder session with missing usage (no ledger entry): keep estimating.
    let ordinary_path = qoder_proj.join("qoder-ordinary-no-usage.jsonl");
    std::fs::write(
        &ordinary_path,
        format!(
            concat!(
                r#"{{"type":"user","uuid":"o-u1","sessionId":"qoder-ordinary-no-usage","timestamp":"2026-11-21T08:00:00.000Z","message":{{"role":"user","content":"{native_prompt}"}}}}"#, "\n",
                r#"{{"type":"assistant","uuid":"o-a1","sessionId":"qoder-ordinary-no-usage","timestamp":"2026-11-21T08:00:03.000Z","message":{{"id":"msg_ord_1","role":"assistant","model":"auto","content":[{{"type":"text","text":"{native_reply}"}}]}}}}"#, "\n"
            ),
            native_prompt = native_prompt,
            native_reply = native_reply,
        ),
    )
    .unwrap();

    // Populate Windows-style AppData/Roaming migration ledger inside the temp home.
    let ledger_db = home.join("AppData/Roaming/com.qoder.app.stable/sessionMigration.sqlite");
    let conn = create_migration_ledger(&ledger_db);
    conn.execute(
        "INSERT INTO migration_ledger (source_product, source_ref, target_session_id, target_jsonl_path, imported_at, status, emitted_line_count)
         VALUES (?1, ?2, ?3, ?4, ?5, 'imported', ?6)",
        rusqlite::params![
            "codex",
            "codex-thread-1",
            "qoder-imported-pure",
            pure_import_path.to_string_lossy().as_ref(),
            imported_at_ms,
            3_i64,
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO migration_ledger (source_product, source_ref, target_session_id, target_jsonl_path, imported_at, status, emitted_line_count)
         VALUES (?1, ?2, ?3, ?4, ?5, 'imported', ?6)",
        rusqlite::params![
            "codex",
            "codex-thread-2",
            "qoder-imported-continued",
            continued_path.to_string_lossy().as_ref(),
            imported_at_ms,
            4_i64,
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO migration_ledger (source_product, source_ref, target_session_id, target_jsonl_path, imported_at, status, emitted_line_count)
         VALUES (?1, ?2, ?3, ?4, ?5, 'imported', ?6)",
        rusqlite::params![
            "quest",
            "quest-thread-1",
            "qoder-quest-migrated",
            quest_path.to_string_lossy().as_ref(),
            imported_at_ms,
            2_i64,
        ],
    )
    .unwrap();
    drop(conn);

    // Combined Codex + Qoder report: Codex counted once, Qoder excludes imported Codex prefixes
    // while keeping native tail turns, subagents, quest migration, and ordinary estimated sessions.
    let combined_opts = LocalParseOptions {
        home_dir: Some(home.to_str().unwrap().to_string()),
        use_env_roots: false,
        clients: Some(vec!["codex".to_string(), "qoder".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    };
    let parsed_combined = parse_local_clients(combined_opts.clone()).unwrap();
    assert_eq!(parsed_combined.counts.get(ClientId::Codex), 1);
    assert_eq!(parsed_combined.counts.get(ClientId::Qoder), 5);

    let uncached_combined = parse_local_unified_messages_with_pricing_uncached(combined_opts, None)
        .await
        .unwrap();
    let codex_msgs: Vec<_> = uncached_combined
        .iter()
        .filter(|m| m.client.as_ref() == "codex")
        .collect();
    assert_eq!(codex_msgs.len(), 1);
    assert_eq!(codex_msgs[0].tokens.input, 1500);
    assert_eq!(codex_msgs[0].tokens.output, 200);

    let qoder_msgs: Vec<_> = uncached_combined
        .iter()
        .filter(|m| m.client.as_ref() == "qoder")
        .collect();
    assert_eq!(qoder_msgs.len(), 5);
    assert!(
        qoder_msgs
            .iter()
            .all(|m| m.session_id.as_ref() != "qoder-imported-pure"),
        "pure Codex import must not produce estimated Qoder messages: {qoder_msgs:?}"
    );
    let mut continued_main: Vec<_> = qoder_msgs
        .iter()
        .filter(|m| m.session_id.as_ref() == "qoder-imported-continued")
        .collect();
    continued_main.sort_by_key(|m| m.timestamp);
    assert_eq!(continued_main.len(), 2);
    assert_eq!(continued_main[0].tokens.input, 320);
    assert_eq!(continued_main[0].tokens.output, 45);
    assert_eq!(continued_main[0].duration_ms, Some(5000));
    assert_eq!(continued_main[1].model_id.as_ref(), "qmodel_preview");
    assert_eq!(continued_main[1].tokens.output, 50);
    assert!(
        qoder_msgs
            .iter()
            .any(|m| m.session_id.as_ref() == "qoder-imported-continued:agent:sub1"),
        "native subagent under an imported session must remain counted"
    );
    assert!(
        qoder_msgs
            .iter()
            .any(|m| m.session_id.as_ref() == "qoder-quest-migrated"),
        "Qoder Quest migration should still be counted"
    );
    assert!(
        qoder_msgs
            .iter()
            .any(|m| m.session_id.as_ref() == "qoder-ordinary-no-usage"),
        "ordinary Qoder session with missing usage should still be estimated"
    );

    // Qoder-only report must also exclude imported Codex history.
    let qoder_only = parse_local_clients(qoder_options(home)).unwrap();
    assert_eq!(qoder_only.counts.get(ClientId::Qoder), 5);
}

#[tokio::test]
async fn test_qoder_migration_ledger_macos_layout_external_sources_and_minimal_schema() {
    let dir = TempDir::new().unwrap();
    let home = dir.path();

    let qoder_proj = home.join(".qoder/projects/automation-demo");
    std::fs::create_dir_all(&qoder_proj).unwrap();

    let imported_at_ms: i64 = 1_795_478_400_000;

    // Imported Codex automation session with manifest + automation-run metadata lines
    // (none of which are counted in emitted_line_count).
    let auto_path = qoder_proj.join("qoder-auto-import.jsonl");
    std::fs::write(
        &auto_path,
        concat!(
            r#"{"type":"migration-automation-manifest","version":1}"#, "\n",
            r#"{"type":"workspace-directories","sessionId":"qoder-auto-import","directories":["/work/auto"]}"#, "\n",
            r#"{"type":"runtime-config","sessionId":"qoder-auto-import","model":"auto","timestamp":1795082400000}"#, "\n",
            r#"{"type":"migration-automation-run","runId":"r1","targetMessageId":"u1"}"#, "\n",
            r#"{"type":"user","uuid":"u1","sessionId":"qoder-auto-import","entrypoint":"cli","timestamp":"2026-11-20T10:00:00.000Z","message":{"role":"user","content":"run nightly check"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a1","sessionId":"qoder-auto-import","entrypoint":"cli","timestamp":"2026-11-20T10:00:05.000Z","message":{"id":"msg_auto_1","role":"assistant","model":"auto","content":[{"type":"text","text":"all green"}]}}"#, "\n",
            r#"{"type":"active-leaf","leafUuid":"a1","explicit":false,"sessionId":"qoder-auto-import"}"#, "\n"
        ),
    )
    .unwrap();

    // Imported Cursor session matched via target_session_id even when target_jsonl_path
    // points to another host path.
    let cursor_path = qoder_proj.join("qoder-cursor-import.jsonl");
    std::fs::write(
        &cursor_path,
        concat!(
            r#"{"type":"user","uuid":"cu1","sessionId":"qoder-cursor-import","entrypoint":"cli","timestamp":"2026-11-19T12:00:00.000Z","message":{"role":"user","content":"refactor auth"}}"#, "\n",
            r#"{"type":"assistant","uuid":"ca1","sessionId":"qoder-cursor-import","entrypoint":"cli","timestamp":"2026-11-19T12:00:05.000Z","message":{"id":"msg_cur_1","role":"assistant","model":"auto","content":[{"type":"text","text":"done"}]}}"#, "\n"
        ),
    )
    .unwrap();

    // Minimal schema ledger under macOS Application Support (no status or emitted_line_count cols).
    let macos_db =
        home.join("Library/Application Support/com.qoder.app.stable/sessionMigration.sqlite");
    std::fs::create_dir_all(macos_db.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&macos_db).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE migration_ledger (
            source_product TEXT NOT NULL,
            source_ref TEXT NOT NULL,
            target_session_id TEXT NOT NULL,
            target_jsonl_path TEXT NOT NULL,
            imported_at INTEGER NOT NULL
        );
        "#,
    )
    .unwrap();
    conn.execute(
        "INSERT INTO migration_ledger VALUES ('codex', '[\"automationContext\",\"a\",\"b\"]', 'qoder-auto-import', ?1, ?2)",
        rusqlite::params![auto_path.to_string_lossy().as_ref(), imported_at_ms],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO migration_ledger VALUES ('cursor', 'cursor-1', 'qoder-cursor-import', 'C:\\Users\\other\\.qoder\\projects\\p\\qoder-cursor-import.jsonl', ?1)",
        rusqlite::params![imported_at_ms],
    )
    .unwrap();
    drop(conn);

    let parsed = parse_local_clients(qoder_options(home)).unwrap();
    assert_eq!(parsed.counts.get(ClientId::Qoder), 0);
    assert!(parsed.messages.is_empty());

    let uncached = parse_local_unified_messages_with_pricing_uncached(qoder_options(home), None)
        .await
        .unwrap();
    assert!(uncached.is_empty());
}
