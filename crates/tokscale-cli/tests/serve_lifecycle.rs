//! Replacing the access token while other `tokscale serve` processes run.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::Path,
    process::{Child, ChildStdout, Command, Output, Stdio},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(30);

fn serve(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tokscale"));
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("TOKSCALE_CONFIG_DIR", home.join("config"))
        .env("TOKSCALE_API_URL", "http://127.0.0.1:9")
        // The background commands do not take `--offline`, so nothing is downloaded this way.
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env_remove("NO_PROXY")
        .arg("serve")
        .stdin(Stdio::null());
    command
}

/// A foreground server, stopped when it goes out of scope.
struct Foreground {
    child: Child,
    _output: BufReader<ChildStdout>,
}

impl Foreground {
    fn start(home: &Path, args: &[&str]) -> Self {
        let mut child = serve(home)
            .args(["--bind", "127.0.0.1:0"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("http://127.0.0.1:") {
            line.clear();
            assert_ne!(output.read_line(&mut line).unwrap(), 0, "did not start");
        }
        Self {
            child,
            _output: output,
        }
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn token(home: &Path) -> String {
    let stored = fs::read(home.join("config/serve-token.json")).unwrap();
    let stored: Value = serde_json::from_slice(&stored).unwrap();
    stored["token"].as_str().unwrap().to_owned()
}

fn refused(output: Output, reason: &str) {
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(error.contains(reason), "{error}");
}

fn wait_for<T>(what: &str, find: impl Fn() -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(found) = find() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_foreground_server_keeps_its_token_until_it_stops() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    let server = Foreground::start(home, &[]);
    let first = token(home);

    let reset = serve(home)
        .args(["--bind", "127.0.0.1:0", "--reset-token"])
        .output()
        .unwrap();
    refused(reset, "running in another terminal");
    assert_eq!(token(home), first);
    // Without a reset, both share the token.
    drop(Foreground::start(home, &[]));
    assert_eq!(token(home), first);

    drop(server);
    drop(Foreground::start(home, &["--reset-token"]));
    assert_ne!(token(home), first);
}

#[test]
fn a_background_server_reports_its_port_and_keeps_its_token_until_it_stops() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    let state = home.join("config/serve/background.json");
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    // What `enable` saves, without adding this test to the computer's sign-in.
    let background = json!({
        "id": "test", "version": "test", "bind": ["127.0.0.1:0"], "url": null,
        "intervalSeconds": 60, "clients": [], "titles": false
    });
    fs::write(&state, background.to_string()).unwrap();
    let mut server = serve(home)
        .arg("run")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let address = wait_for("the address", || {
        let listening = fs::read(home.join("config/serve/listening.json")).ok()?;
        let listening: Value = serde_json::from_slice(&listening).ok()?;
        Some(listening["addresses"][0].as_str()?.to_owned())
    });
    let mut connection = TcpStream::connect(&address).unwrap();
    write!(
        connection,
        "GET /v1/health HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut health = String::new();
    connection.read_to_string(&mut health).unwrap();
    assert!(health.contains("schemaVersion"), "{health}");
    let status = serve(home).args(["status", "--json"]).output().unwrap();
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["addresses"], json!([address]));

    let first = token(home);
    let reset = serve(home)
        .args(["--bind", "127.0.0.1:0", "--reset-token"])
        .output()
        .unwrap();
    refused(reset, "Background sharing is on");
    assert_eq!(token(home), first);

    // What `disable` does to stop it.
    fs::remove_file(&state).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while server.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            server.kill().unwrap();
            panic!("background sharing did not stop");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(Foreground::start(home, &["--reset-token"]));
    assert_ne!(token(home), first);
}
