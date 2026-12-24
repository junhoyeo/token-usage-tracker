use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

fn write(home: &Path, relative_path: &str, contents: &str) {
    let path = home.join(relative_path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn write_codex(home: &Path, id: &str, cwd: &str, second: u8) {
    let header = json!({"type":"session_meta","payload":{"id":id,"source":"chat","cwd":cwd}});
    let model = json!({"type":"turn_context","payload":{"model":"gpt-5.4"}});
    let usage = json!({
        "timestamp":format!("2026-01-02T12:00:{second:02}Z"),"type":"event_msg","payload":{
            "type":"token_count","info":{"last_token_usage":{
                "input_tokens":120,"cached_input_tokens":20,"output_tokens":30
            }}
        }
    });
    write(
        home,
        &format!(".codex/sessions/{id}.jsonl"),
        &format!("{header}\n{model}\n{usage}\n"),
    );
}

fn fixture() -> TempDir {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    for (id, stamp, cost) in [("native", None, 3), ("bridge", Some("9router"), 7)] {
        let mut message = json!({
            "role":"assistant","model":"cl-fixture-model","provider":"fixture",
            "timestamp":1767225601000_i64,"usage":{"input":100,"output":5,"cost":{"total":cost}}
        });
        if let Some(stamp) = stamp {
            message["source"] = json!(stamp);
        }
        let header = json!({"type":"session","id":id,"cwd":"/work/gjc"});
        let message = json!({"type":"message","id":format!("msg_{id}"),"message":message});
        write(
            home,
            &format!(".gjc/agent/sessions/fixture/{id}.jsonl"),
            &format!("{header}\n{message}\n"),
        );
    }
    write(home, ".config/tokscale/warp-cache/usage.json", &json!({
        "syncedAt":"2026-01-03T12:00:00Z","workspaces":[{
            "id":"60eb5503-74cb-4b88-8ba3-4acf84e4b485","name":"Research","requestsUsed":8,"spendCents":50
        }]
    }).to_string());
    temp
}

fn sessions_cmd(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tokscale"));
    cmd.env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("TZ", "UTC")
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("TOKSCALE_CONFIG_DIR", home.join(".config/tokscale"))
        .env("TOKSCALE_API_URL", "http://127.0.0.1:9")
        .args(["--offline", "sessions", "--json", "--no-spinner"]);
    cmd
}

fn run(home: &Path, args: &[&str]) -> Value {
    let result = sessions_cmd(home).args(args).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

fn assert_only_bridge(report: &Value) {
    let sessions = report["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{report}");
    assert_eq!(sessions[0]["client"], "9router");
    assert_eq!(report["totalCost"], 7.0);
}

#[test]
fn explicit_9router_filter_excludes_native_gjc() {
    let temp = fixture();
    assert_only_bridge(&run(temp.path(), &["-c", "9router"]));
}

#[test]
fn openclaw_sessions_report_refreshes_legacy_titles_without_transcript_changes() {
    let temp = TempDir::new().unwrap();
    let source = temp.path();
    let index = ".openclaw/agents/main/sessions/sessions.json";
    write(
        source,
        ".openclaw/agents/main/sessions/session-1.jsonl",
        r#"{"type":"message","id":"one","message":{"role":"assistant","provider":"openai","model":"gpt-5.2","timestamp":1767225601000,"usage":{"input":80,"output":20}}}"#,
    );
    let cases = [
        (
            json!({"title": 12, "label": " First title ", "displayName": "Generated"}),
            json!("First title"),
        ),
        (
            json!({"label": " ", "displayName": "Generated"}),
            json!("Generated"),
        ),
        (json!({}), Value::Null),
    ];
    for (mut entry, title) in cases {
        entry["sessionId"] = json!("session-1");
        write(
            source,
            index,
            &json!({"agent:main:main": entry}).to_string(),
        );
        let report = run(source, &["-c", "openclaw"]);
        let sessions = report["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{report}");
        assert_eq!(sessions[0].get("title"), Some(&title));
        assert_eq!(sessions[0]["input"], 80);
        assert_eq!(sessions[0]["output"], 20);
    }
}

#[test]
fn openclaw_sessions_report_hides_conflicting_titles_for_a_shared_id() {
    let temp = TempDir::new().unwrap();
    for (agent, input) in [("main", 80), ("other", 100)] {
        let event = json!({
            "type":"message","id":agent,"message":{
                "role":"assistant","provider":"openai","model":"gpt-5.2",
                "timestamp":1767225601000_i64,"usage":{"input":input,"output":20}
            }
        });
        write(
            temp.path(),
            &format!(".openclaw/agents/{agent}/sessions/shared.jsonl"),
            &event.to_string(),
        );
    }
    write(
        temp.path(),
        ".openclaw/agents/other/sessions/sessions.json",
        r#"{"agent:other:main":{"sessionId":"shared","label":"Other agent title"}}"#,
    );
    for (main_title, expected) in [
        (" ", Value::Null),
        ("Main agent title", Value::Null),
        ("Other agent title", json!("Other agent title")),
    ] {
        write(
            temp.path(),
            ".openclaw/agents/main/sessions/sessions.json",
            &json!({"agent:main:main":{"sessionId":"shared","label":main_title}}).to_string(),
        );
        let report = run(temp.path(), &["-c", "openclaw"]);
        let sessions = report["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{report}");
        assert_eq!(sessions[0].get("title"), Some(&expected));
        assert_eq!(sessions[0]["input"], 180);
        assert_eq!(sessions[0]["output"], 40);
    }
}

#[test]
fn saved_9router_filter_excludes_native_gjc_but_explicit_gjc_includes_both() {
    let temp = fixture();
    write(
        temp.path(),
        ".config/tokscale/settings.json",
        r#"{"defaultClients":["9router"]}"#,
    );
    assert_only_bridge(&run(temp.path(), &[]));
    let gjc = run(temp.path(), &["-c", "gjc"]);
    let sessions = gjc["sessions"].as_array().unwrap();
    let clients: Vec<_> = sessions
        .iter()
        .map(|s| s["client"].as_str().unwrap())
        .collect();
    assert_eq!(clients, ["9router", "gjc"]);
    assert_eq!(gjc["totalCost"], 10.0);
}

#[test]
fn factory_cloud_sessions_refresh_only_for_selected_real_home() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let sidecar = ".config/tokscale/factory-cloud-cache/active-identity";
    let former = "user:former:org:former-org";
    write(home, sidecar, former);
    write(
        home,
        ".config/tokscale/factory-cloud-cache/usage.json",
        &json!({
            "subscriptionIdentity": former,
            "items": [{"date":"2026-01-02", "group_key":"claude-sonnet-4-5", "input_tokens":12, "output_tokens":3}],
            "subscriptionItems": [{"date":"2026-01-02", "billable_tokens":90}]
        })
        .to_string(),
    );

    // An unrelated selection must not look at or rewrite Factory state.
    assert_eq!(run(home, &["-c", "codex"])["sessions"], json!([]));
    assert_eq!(fs::read_to_string(home.join(sidecar)).unwrap(), former);

    // The unsupported --home override must not refresh this machine's cache.
    let override_home = TempDir::new().unwrap();
    let rejected = sessions_cmd(home)
        .args(["-c", "factory-cloud", "--home"])
        .arg(override_home.path())
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert_eq!(fs::read_to_string(home.join(sidecar)).unwrap(), former);

    // No auth material is present in the synthetic HOME, and the command is
    // offline. Local scope still refreshes, preserving independent analytics.
    let report = run(home, &["-c", "factory-cloud"]);
    let sessions = report["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{report}");
    assert_eq!(sessions[0]["client"], "factory-cloud");
    assert_eq!(sessions[0]["input"], 12);
    assert_eq!(sessions[0]["output"], 3);
    assert_eq!(fs::read_to_string(home.join(sidecar)).unwrap(), "");
}

#[test]
fn warp_workspace_keeps_its_name_but_has_no_path() {
    let temp = fixture();
    let report = run(temp.path(), &["-c", "warp"]);
    let row = &report["sessions"][0];
    assert_eq!(row["client"], "warp");
    assert_eq!(
        (&row["workspace"], &row["workspacePath"]),
        (&json!("Research"), &Value::Null)
    );
}

#[test]
fn projectless_codex_chat_does_not_relabel_claude_in_the_same_directory() {
    let temp = fixture();
    let chat_dir = temp.path().join("Documents/Codex/2026-01-02/ni-shi");
    fs::create_dir_all(&chat_dir).unwrap();
    let canonical = chat_dir.canonicalize().unwrap();
    let path = canonical.to_str().unwrap();
    let cwd = path
        .strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/");
    let slug: String = cwd
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    write_codex(temp.path(), "codex-chat", &cwd, 0);
    write(temp.path(), &format!(".claude/projects/{slug}/claude-chat.jsonl"), &json!({
        "type":"assistant","timestamp":"2026-01-02T12:00:01Z","sessionId":"claude-chat",
        "requestId":"req-1","message":{
            "id":"msg-1","model":"claude-sonnet-4-20250514","usage":{"input_tokens":42,"output_tokens":5}
        }
    }).to_string());

    let report = run(temp.path(), &["-c", "codex,claude"]);
    let sessions = report["sessions"].as_array().unwrap();
    let codex = sessions
        .iter()
        .find(|s| s["client"] == "codex")
        .expect("missing Codex session");
    let claude = sessions
        .iter()
        .find(|s| s["client"] == "claude")
        .expect("missing Claude session");
    assert_eq!(codex["workspace"], "Codex Chat");
    assert!(codex["workspacePath"].is_null());
    assert_eq!(claude["workspace"], "ni-shi");
    assert_eq!(claude["workspacePath"], cwd);
}

#[test]
fn same_basename_projects_get_distinct_labels_and_keep_their_paths() {
    let temp = fixture();
    for (parent, second) in [("work", 0), ("oss", 1)] {
        let cwd = format!("/Users/alice/{parent}/api");
        write_codex(temp.path(), parent, &cwd, second);
    }
    let report = run(temp.path(), &["-c", "codex"]);
    let sessions = report["sessions"].as_array().unwrap();
    for parent in ["work", "oss"] {
        let path = format!("/Users/alice/{parent}/api");
        let row = sessions
            .iter()
            .find(|s| s["workspacePath"] == path)
            .expect("missing project path");
        assert_eq!(row["workspace"], format!("{parent}/api"));
    }
}

#[test]
fn sessions_json_is_newest_first_and_honors_date_filters() {
    let temp = fixture();
    write_codex(temp.path(), "latest-codex", "/work/codex", 0);
    let report = run(temp.path(), &["-c", "gjc,warp,codex"]);
    let sessions = report["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 4, "{report}");
    assert_eq!(sessions[0]["client"], "warp");
    assert_eq!(sessions[1]["client"], "codex");
    assert!(sessions
        .windows(2)
        .all(|w| w[0]["lastActiveMs"].as_i64() >= w[1]["lastActiveMs"].as_i64()));

    let report = run(
        temp.path(),
        &[
            "-c",
            "gjc,warp,codex",
            "--since",
            "2026-01-02",
            "--until",
            "2026-01-02",
        ],
    );
    let sessions = report["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["client"], "codex");
    let empty = run(temp.path(), &["-c", "gjc", "--year", "2025"]);
    assert_eq!(empty["sessions"], json!([]));
    assert_eq!(empty["totalCost"].as_f64(), Some(0.0));
}
