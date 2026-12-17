use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

/// Codex rollouts whose activity the missing-usage diagnostic flags for the
/// two locally observable reasons: activity with no usage event at all, and
/// a `token_count` event whose `info` carries no supported counters.
fn write_rollout(home: &Path, id: &str, usage_event: bool) {
    let header = json!({
        "timestamp": "2026-01-02T12:00:00Z",
        "type": "session_meta",
        "payload": {"id": format!("{id}_meta"), "source": "chat", "cwd": "/work"}
    });
    let activity = json!({
        "timestamp": "2026-01-02T12:00:01Z",
        "type": "event_msg",
        "payload": {"type": "agent_message", "message": "hello"}
    });
    let mut lines = vec![header.to_string(), activity.to_string()];
    if usage_event {
        lines.push(
            json!({
                "timestamp": "2026-01-02T12:00:02Z",
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {}}
            })
            .to_string(),
        );
    }
    let path = home.join(format!(".codex/sessions/{id}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
}

fn fixture() -> TempDir {
    let temp = TempDir::new().unwrap();
    for id in ["rollout-a", "rollout-b", "rollout-c"] {
        write_rollout(temp.path(), id, false);
    }
    write_rollout(temp.path(), "rollout-counters", true);
    temp
}

fn run(home: &Path, debug: bool) -> (Value, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tokscale"));
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("TZ", "UTC")
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("TOKSCALE_CONFIG_DIR", home.join(".config/tokscale"))
        .env("TOKSCALE_API_URL", "http://127.0.0.1:9")
        .args(["--offline", "--no-spinner", "--home"])
        .arg(home);
    if debug {
        command.arg("--debug");
    }
    let output = command.args(["clients", "--json"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "clients --json failed: {stderr}");
    let report = serde_json::from_slice(&output.stdout).unwrap();
    (report, stderr)
}

#[test]
fn codex_usage_gap_paths_are_debug_opt_in_and_bounded() {
    let temp = fixture();
    let home = temp.path();

    // Without --debug the warning keeps its aggregate wording: no reason
    // line, no file paths, and nothing on the stdout JSON surface.
    let (report, stderr) = run(home, false);
    assert!(
        stderr.contains("contain Codex activity but no supported usage records"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("without a recognized usage event"),
        "{stderr}"
    );
    assert!(!stderr.contains("rollout-"), "{stderr}");
    assert!(!report.to_string().contains("rollout-"), "{report}");

    // With --debug the same scan names counts plus at most two escaped
    // paths per reason; the third no-event file stays bounded out, and the
    // stdout JSON surface stays path-free.
    let (report, stderr) = run(home, true);
    assert!(
        stderr.contains(
            "Codex missing usage: 3 without a recognized usage event, 1 with a usage event but no supported counters, 0 could not be confirmed on reinspection."
        ),
        "{stderr}"
    );
    let no_event_line = stderr
        .lines()
        .find(|line| line.contains("files without a recognized usage event, examples of 3"))
        .expect("no-event file examples");
    assert!(no_event_line.contains("rollout-a.jsonl"), "{stderr}");
    assert!(no_event_line.contains("rollout-b.jsonl"), "{stderr}");
    assert!(!stderr.contains("rollout-c.jsonl"), "{stderr}");
    let counters_line = stderr
        .lines()
        .find(|line| {
            line.contains("files with a usage event but no supported counters, example of 1")
        })
        .expect("missing counter file example");
    assert!(counters_line.contains("rollout-counters.jsonl"), "{stderr}");
    assert!(!report.to_string().contains("rollout-"), "{report}");
}
