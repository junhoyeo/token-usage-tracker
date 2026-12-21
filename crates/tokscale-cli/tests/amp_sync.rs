#![cfg(unix)]

use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct FakeAmp {
    home: TempDir,
}

impl FakeAmp {
    fn new(ids: &[&str]) -> Self {
        let home = TempDir::new().unwrap();
        let bin = home.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let script = bin.join("amp");
        fs::write(
            &script,
            r#"#!/bin/sh
hold() {
    printf '%s\n' "$$" > "$HOME/$1.pid"
    /bin/sleep 30 &
    descendant=$!
    printf '%s\n' "$descendant" > "$HOME/$1-descendant.pid"
    if [ "$1" != T-timeout ] && [ "$1" != list ]; then wait "$descendant"; fi
}
case "$1:$2:$3" in
    threads:list:*)
        if [ -f "$HOME/hold-list" ]; then hold list
        elif [ -f "$HOME/hold-list-running" ]; then hold list-running
        else exec /bin/cat "$HOME/list.json"; fi ;;
    threads:export:T-timeout|threads:export:T-interrupt-*)
        printf '{"id":"%s","messages":[{"content":"synthetic partial output' "$3"
        hold "$3" ;;
    usage::) hold usage ;;
    threads:export:T-closed-pipes)
        /bin/sleep 30 >/dev/null 2>&1 &
        printf '%s\n' "$!" > "$HOME/T-closed-pipes-descendant.pid"
        printf '{"id":"T-closed-pipes","messages":[]}\n' ;;
    threads:export:T-stderr) exec /bin/cat "$HOME/T-stderr.json" >&2 ;;
    threads:export:T-auth) printf 'synthetic not logged in\n' >&2; exit 1 ;;
    threads:export:*) exec /bin/cat "$HOME/$3.json" ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let list: Vec<_> = ids
            .iter()
            .map(|id| json!({"id": id, "updated": "synthetic"}))
            .collect();
        fs::write(
            home.path().join("list.json"),
            serde_json::to_vec(&list).unwrap(),
        )
        .unwrap();
        Self { home }
    }

    fn export(&self, id: &str) -> PathBuf {
        self.home.path().join(format!("{id}.json"))
    }

    fn cache(&self) -> PathBuf {
        self.home.path().join("config/amp-cache")
    }

    fn command(&self) -> Command {
        let home = self.home.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_tokscale"));
        command
            .env_clear()
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("PATH", home.join("bin"))
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env("TOKSCALE_CONFIG_DIR", home.join("config"))
            .env("TOKSCALE_API_URL", "http://127.0.0.1:9")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .arg("--no-spinner");
        command
    }

    fn sync(&self, timeout: Option<&str>) -> (bool, Value) {
        let mut command = self.command();
        command.args(["amp", "sync", "--json"]);
        if let Some(timeout) = timeout {
            command.args(["--timeout", timeout]);
        }
        let output = command.output().unwrap();
        let result = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!("{error}: {}", String::from_utf8_lossy(&output.stderr));
        });
        (output.status.success(), result)
    }
}

fn fill(file: &mut File, bytes: usize) {
    let chunk = [b'x'; 8192];
    for _ in 0..bytes / chunk.len() {
        file.write_all(&chunk).unwrap();
    }
    file.write_all(&chunk[..bytes % chunk.len()]).unwrap();
}

fn write_large_export(path: &Path, id: &str, bytes: usize) {
    let prefix = r#"{"title":"synthetic title","messages":[{"role":"user","usage":null,"content":[{"text":"synthetic prompt 🧪\ud83e\uddea\"["#;
    // The assistant usage follows a large single JSON string, not a series of
    // small values that a parser could buffer individually.
    let suffix = concat!(
        r#""}]},{"role":"assistant","messageId":2,"usage":{"model":"claude-sonnet-4-0","inputTokens":13,"outputTokens":5,"unneeded":"synthetic usage data"},"content":["synthetic answer"],"unused":{"toolOutput":"synthetic output"}}],"#,
        r#""id":"THREAD_ID","created":1791882483264,"usageLedger":{"unneeded":"synthetic ledger data","events":[{"model":"claude-sonnet-4-0","timestamp":"2026-04-04T12:00:00Z","tokens":{"input":13,"output":5},"toMessageId":2}]}}"#,
    )
    .replace("THREAD_ID", id);
    let mut file = File::create(path).unwrap();
    file.write_all(prefix.as_bytes()).unwrap();
    fill(&mut file, bytes - prefix.len() - suffix.len());
    file.write_all(suffix.as_bytes()).unwrap();
    assert_eq!(file.metadata().unwrap().len(), bytes as u64);
}

#[test]
fn large_thread_exports_complete_with_default_and_explicit_timeouts() {
    let ids = ["T-over-limit", "T-reported-size"];
    for timeout in [None, Some("600")] {
        let amp = FakeAmp::new(&ids);
        for (id, bytes) in ids.into_iter().zip([16 * 1024 * 1024 + 1, 25_276_516]) {
            write_large_export(&amp.export(id), id, bytes);
        }

        let (success, result) = amp.sync(timeout);
        assert!(success, "{result}");
        assert_eq!(result["complete"], true);
        assert_eq!(result["exported"], 2);
        assert_eq!(result["failed"], 0);
        for id in ids {
            let path = amp.cache().join("threads").join(format!("{id}.json"));
            let cached = fs::read_to_string(&path).unwrap();
            assert!(!cached.contains("synthetic"), "{cached}");
            assert!(cached.len() < 1000);
            let usage = tokscale_core::sessions::amp::parse_amp_file(&path);
            assert_eq!(usage.len(), 1);
            assert_eq!(usage[0].tokens.input, 13);
            assert_eq!(usage[0].tokens.output, 5);
        }
        let (success, retry) = amp.sync(timeout);
        assert!(success, "{retry}");
        assert_eq!(retry["complete"], true);
        assert_eq!(retry["unchanged"], 2);
    }
}

#[test]
fn invalid_exports_are_not_cached() {
    let fixtures: &[(&str, &[u8], &str)] = &[
        (
            "T-mismatch",
            br#"{"id":"T-other","messages":[]}"#,
            "unexpected id",
        ),
        (
            "T-trailing",
            br#"{"id":"T-trailing","messages":[]}null"#,
            "invalid syntax",
        ),
        (
            "T-malformed",
            br#"{"id":"T-malformed","messages":[{"content":"bad\q"}]}"#,
            "invalid syntax",
        ),
        (
            "T-invalid-utf8",
            b"{\"id\":\"T-invalid-utf8\",\"title\":\"\xff\"}",
            "not valid UTF-8",
        ),
        (
            "T-unpaired",
            br#"{"id":"T-unpaired","title":"\ud83e"}"#,
            "unpaired surrogate",
        ),
        (
            "T-redacted",
            br#"{"id":"T-redacted","created":"synthetic diagnostic secret"}"#,
            "unexpected field type or shape",
        ),
    ];
    // Execute each alone because the sync reports only the first error.
    for (id, bytes, error) in fixtures {
        let amp = FakeAmp::new(&[id]);
        fs::write(amp.export(id), bytes).unwrap();
        let (success, result) = amp.sync(None);
        assert!(!success, "{result}");
        assert_eq!(result["failed"], 1);
        assert_eq!(result["complete"], false);
        assert!(
            result["error"].as_str().unwrap().contains(error),
            "{result}"
        );
        assert!(!result.to_string().contains("synthetic diagnostic secret"));
        assert!(!amp.cache().join(format!("threads/{id}.json")).exists());
    }
}

#[test]
fn streamed_export_preserves_timeout_and_stderr_handling() {
    let amp = FakeAmp::new(&["T-auth"]);
    let (success, result) = amp.sync(None);
    assert!(!success, "{result}");
    assert!(result["error"]
        .as_str()
        .unwrap()
        .contains("synthetic not logged in"));

    let amp = FakeAmp::new(&["T-stderr"]);
    fill(
        &mut File::create(amp.export("T-stderr")).unwrap(),
        16 * 1024 * 1024 + 1,
    );
    let (success, result) = amp.sync(None);
    assert!(!success, "{result}");
    assert!(result["error"]
        .as_str()
        .unwrap()
        .contains("subprocess output exceeded"));

    let amp = FakeAmp::new(&["T-timeout"]);
    let start = Instant::now();
    let (success, result) = amp.sync(Some("5"));
    assert!(!success, "{result}");
    assert_eq!(result["remaining"], 1, "{result}");
    assert_eq!(result["complete"], false, "{result}");
    assert!(start.elapsed() < Duration::from_secs(15));
    assert!(!amp.cache().join("threads/T-timeout.json").exists());
    assert_processes_stopped(&amp, &["T-timeout"]);
}

fn read_pid(amp: &FakeAmp, name: &str) -> Option<libc::pid_t> {
    fs::read_to_string(amp.home.path().join(format!("{name}.pid")))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn assert_processes_stopped(amp: &FakeAmp, stems: &[&str]) {
    // An orphaned child killed with its wrapper may take a moment to be
    // reaped by the system.
    for stem in stems {
        for name in [stem.to_string(), format!("{stem}-descendant")] {
            assert_process_stopped(amp, &name);
        }
    }
}

fn assert_process_stopped(amp: &FakeAmp, name: &str) {
    let pid = read_pid(amp, name).unwrap_or_else(|| panic!("missing PID for {name}"));
    let until = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(pid, 0) } == 0 {
        if Instant::now() >= until {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            panic!("{name} still running");
        }
        std::thread::park_timeout(Duration::from_millis(10));
    }
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[test]
fn successful_export_stops_same_group_descendant_after_both_pipes_close() {
    let amp = FakeAmp::new(&["T-closed-pipes"]);
    let (success, result) = amp.sync(None);
    assert!(success, "{result}");
    assert_eq!(result["exported"], 1, "{result}");
    assert_process_stopped(&amp, "T-closed-pipes-descendant");
}

#[test]
fn timed_out_listing_stops_pipe_holding_descendants() {
    let amp = FakeAmp::new(&[]);
    File::create(amp.home.path().join("hold-list")).unwrap();
    let (success, result) = amp.sync(Some("3"));
    assert!(!success, "{result}");
    assert_eq!(result["synced"], false, "{result}");
    assert!(result["error"].as_str().unwrap().contains("timed out"));
    assert_processes_stopped(&amp, &["list"]);
}

#[test]
fn foreground_interrupt_stops_concurrent_export_process_groups() {
    let ids = ["T-interrupt-a", "T-interrupt-b"];
    let amp = FakeAmp::new(&ids);
    let mut command = amp.command();
    command.args(["amp", "sync", "--json", "--timeout", "10"]);
    assert_signal_stops_processes(&amp, command, &ids, libc::SIGINT);
    for id in ids {
        assert!(!amp.cache().join(format!("threads/{id}.json")).exists());
    }
}

#[test]
fn foreground_termination_stops_listing_process_group() {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let amp = FakeAmp::new(&[]);
        File::create(amp.home.path().join("hold-list-running")).unwrap();
        let mut command = amp.command();
        command.args(["amp", "sync", "--json", "--timeout", "10"]);
        assert_signal_stops_processes(&amp, command, &["list-running"], signal);
    }
}

#[test]
fn foreground_termination_stops_usage_process_group() {
    let amp = FakeAmp::new(&[]);
    // Detect Amp without supplying a key that could enable the API fallback.
    let secrets_dir = amp.home.path().join(".local/share/amp");
    fs::create_dir_all(&secrets_dir).unwrap();
    fs::write(secrets_dir.join("secrets.json"), b"{}").unwrap();
    let config = amp.home.path().join("config");
    fs::create_dir(&config).unwrap();
    fs::write(
        config.join("settings.json"),
        serde_json::to_vec(&json!({"usage": {"disabledProviders": [
            "claude", "codex", "zai", "antigravity", "copilot", "cursor", "devin", "factory",
            "grok-bot", "grok", "kimi", "minimax", "minimax-token-plan", "warp", "sakana",
            "opencode-go"
        ]}}))
        .unwrap(),
    )
    .unwrap();
    let mut command = amp.command();
    command.args(["usage", "--json"]);
    assert_signal_stops_processes(&amp, command, &["usage"], libc::SIGTERM);
}

fn assert_signal_stops_processes(
    amp: &FakeAmp,
    mut command: Command,
    stems: &[&str],
    signal: libc::c_int,
) {
    let mut child = command
        .process_group(0)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    while stems
        .iter()
        .any(|stem| read_pid(amp, &format!("{stem}-descendant")).is_none())
    {
        assert!(
            child.try_wait().unwrap().is_none(),
            "tokscale exited before starting Amp"
        );
        if Instant::now() >= until {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("Amp fixture did not start");
        }
        std::thread::park_timeout(Duration::from_millis(10));
    }
    // The terminal (or a shell's job control) signals the foreground group.
    // Give the test child its own foreground-equivalent group.
    assert_eq!(
        unsafe { libc::killpg(child.id() as libc::pid_t, signal) },
        0
    );
    let start = Instant::now();
    let status = child.wait().unwrap();
    assert_processes_stopped(amp, stems);
    assert_eq!(status.signal(), Some(signal));
    assert!(start.elapsed() < Duration::from_secs(5));
}
