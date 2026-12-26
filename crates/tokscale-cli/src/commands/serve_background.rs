//! `tokscale serve enable`: keep sharing without an open terminal.
//!
//! Each system's own sign-in mechanism starts `tokscale serve run` from a copy of
//! this executable, as `tokscale autosubmit` does: a LaunchAgent on macOS, a systemd
//! user service on Linux, and the current user's `Run` key on Windows. None of them
//! needs administrator rights.
//!
//! `background.json` exists while sharing is on. The running server watches it and
//! exits when it is removed or replaced, so no process ever has to be killed.

use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use clap::{Args, Subcommand};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use super::autosubmit::{
    self, capture_command, command_failure, is_lock_contention, systemd_escape_path, xml_escape,
};
use super::serve::{self, Reports, ServeArgs};

const LAUNCHD_JOB: &str = "ai.tokscale.serve";
const SYSTEMD_UNIT: &str = "tokscale-serve.service";
const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const WINDOWS_RUN_VALUE: &str = "TokscaleServe";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXECUTABLE: &str = if cfg!(windows) {
    "tokscale.exe"
} else {
    "tokscale"
};
/// Long enough for a first start, which can include a virus scan of the new copy.
const START_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Subcommand)]
pub enum ServeCommand {
    #[command(about = "Keep sharing in the background, and start again when you sign in")]
    Enable(ServeArgs),
    #[command(about = "Show whether background sharing is on")]
    Status(StatusArgs),
    #[command(about = "Stop background sharing and remove it from sign-in")]
    Disable,
    #[command(about = "Share in the background", hide = true)]
    Run {
        /// Start the server as a separate process without a window, then exit.
        #[arg(long, hide = true)]
        detach: bool,
        /// Stands in for `TOKSCALE_CONFIG_DIR`, which a Windows sign-in entry cannot set.
        #[arg(long, hide = true, requires = "detach")]
        config_dir: Option<PathBuf>,
    },
}

#[derive(Args)]
pub struct StatusArgs {
    #[arg(long, help = "Output as JSON", conflicts_with = "qr")]
    json: bool,
    #[arg(
        long,
        help = "Display the address and access token as text and a QR code"
    )]
    qr: bool,
}

/// What to share, saved while background sharing is on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Background {
    /// Changes on every `enable`, so an earlier server knows it was replaced.
    id: String,
    /// The build behind the managed copy. Upgrading tokscale does not replace it.
    version: String,
    /// Empty follows this computer's Tailscale and private network addresses.
    bind: Vec<SocketAddr>,
    /// The reverse proxy devices connect through, if any.
    url: Option<String>,
    interval_seconds: u64,
    /// Empty uses the default clients at the time of each start.
    clients: Vec<String>,
    titles: bool,
}

/// Where the running server can be reached, written by that server.
#[derive(Serialize, Deserialize)]
struct Listening {
    id: String,
    addresses: Vec<SocketAddr>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusOutput {
    enabled: bool,
    running: bool,
    addresses: Vec<SocketAddr>,
    url: Option<String>,
    version: Option<String>,
    outdated: bool,
    interval_seconds: Option<u64>,
    clients: Vec<String>,
    titles: bool,
}

impl StatusOutput {
    fn pairing_urls(&self) -> Vec<String> {
        serve::pairing_urls(&self.addresses, self.url.as_deref())
    }
}

struct Store {
    dir: PathBuf,
}

impl Store {
    fn open() -> Self {
        Self::within(&config_dir())
    }

    fn within(config_dir: &Path) -> Self {
        Self {
            dir: config_dir.join("serve"),
        }
    }

    fn state_path(&self) -> PathBuf {
        self.dir.join("background.json")
    }

    fn listening_path(&self) -> PathBuf {
        self.dir.join("listening.json")
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join("serve.log")
    }

    fn executable_path(&self) -> PathBuf {
        self.dir.join(EXECUTABLE)
    }

    fn state(&self) -> Result<Option<Background>> {
        read_json(&self.state_path())
    }

    /// The addresses reported by the server that belongs to `state`.
    fn addresses(&self, state: &Background) -> Option<Vec<SocketAddr>> {
        let listening: Listening = read_json(&self.listening_path()).ok()??;
        (listening.id == state.id).then_some(listening.addresses)
    }

    /// Held for as long as a background server runs, so there is only ever one and
    /// the others can tell that it is there.
    fn try_lock(&self) -> Result<Option<File>> {
        fs::create_dir_all(&self.dir)?;
        let path = self.dir.join("serve.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("Could not open {}", path.display()))?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(file)),
            Err(error) if is_lock_contention(&error) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("Could not lock {}", path.display())),
        }
    }

    fn is_running(&self) -> bool {
        self.dir.is_dir() && matches!(self.try_lock(), Ok(None))
    }

    /// Turns sharing off and waits for the server to notice.
    fn stop(&self, unregister: impl FnOnce() -> Result<()>) -> Result<()> {
        remove_file(&self.state_path())?;
        unregister()?;
        if !self.dir.is_dir() {
            return Ok(());
        }
        ensure!(
            wait_for(STOP_TIMEOUT, || !self.is_running()),
            "Background sharing has not stopped yet. Try again in a moment"
        );
        remove_file(&self.listening_path())
    }

    /// Copies the running executable, so that an upgrade, a cleared `npx` cache, or
    /// a file in use does not break the next start.
    fn install_executable(&self) -> Result<PathBuf> {
        let source =
            std::env::current_exe().context("Could not resolve current tokscale executable")?;
        fs::create_dir_all(&self.dir)?;
        let managed = self.executable_path();
        if let (Ok(source), Ok(managed)) = (source.canonicalize(), managed.canonicalize()) {
            if source == managed {
                return Ok(managed);
            }
        }
        // Windows can keep the file of a process that just exited in use briefly.
        let mut result = autosubmit::prepare_managed_scheduler_executable(&source, managed.clone());
        for _ in 0..10 {
            if result.is_ok() {
                break;
            }
            std::thread::sleep(POLL_INTERVAL * 3);
            result = autosubmit::prepare_managed_scheduler_executable(&source, managed.clone());
        }
        result
    }

    fn write_state(&self, state: &Background) -> Result<()> {
        write_json(&self.state_path(), state)
    }

    fn write_addresses(&self, id: &str, addresses: &[SocketAddr]) -> Result<()> {
        write_json(
            &self.listening_path(),
            &Listening {
                id: id.to_owned(),
                addresses: addresses.to_vec(),
            },
        )
    }

    fn status(&self) -> Result<StatusOutput> {
        let state = self.state()?;
        let running = state.is_some() && self.is_running();
        let addresses = state
            .as_ref()
            .filter(|_| running)
            .and_then(|state| self.addresses(state))
            .unwrap_or_default();
        Ok(StatusOutput {
            enabled: state.is_some(),
            running,
            addresses,
            url: state.as_ref().and_then(|state| state.url.clone()),
            outdated: state.as_ref().is_some_and(|state| state.version != VERSION),
            version: state.as_ref().map(|state| state.version.clone()),
            interval_seconds: state.as_ref().map(|state| state.interval_seconds),
            clients: state
                .as_ref()
                .map(|state| state.clients.clone())
                .unwrap_or_default(),
            titles: state.is_some_and(|state| state.titles),
        })
    }
}

/// A program started at sign-in has another working directory, so a relative folder
/// would lead somewhere else.
fn config_dir() -> PathBuf {
    let dir = crate::paths::get_config_dir();
    std::path::absolute(&dir).unwrap_or(dir)
}

/// The configuration directory, when a program started at sign-in would not find it.
fn custom_config_dir() -> Option<PathBuf> {
    let moved = crate::paths::is_config_dir_overridden()
        || (cfg!(target_os = "linux")
            && std::env::var_os("XDG_CONFIG_HOME").is_some_and(|dir| !dir.is_empty()));
    moved.then(config_dir)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("{} is not valid", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to read {}", path.display())),
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::commands::usage::helpers::atomic_write_secret(path, &serde_json::to_vec_pretty(value)?)
        .with_context(|| format!("Failed to write {}", path.display()))
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("Failed to remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn wait_for(timeout: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    true
}

/// Whether a background server holds the port that `tokscale serve` would use.
pub fn is_running() -> bool {
    Store::open().is_running()
}

pub fn enable(args: ServeArgs) -> Result<()> {
    let store = Store::open();
    // Find what can be found before turning off sharing that works.
    if !args.reset_token {
        serve::load_or_create_token(&serve::token_path(), false)?;
    }
    if cfg!(windows) {
        windows_add_command(&store.executable_path(), custom_config_dir().as_deref())?;
    }
    ensure_registered_here(&store)?;
    let reset = args
        .reset_token
        .then(|| serve::lock_token_for_reset(&serve::token_path()))
        .transpose()?;
    store.stop(unregister)?;

    let state = Background {
        id: uuid::Uuid::new_v4().simple().to_string(),
        version: VERSION.to_owned(),
        bind: if args.url.is_some() && args.bind.is_empty() {
            vec![serve::local_address()]
        } else {
            args.bind
        },
        url: args.url,
        interval_seconds: args.interval,
        clients: args
            .clients
            .clients
            .iter()
            .map(|client| client.as_filter_str().to_owned())
            .collect(),
        titles: args.titles,
    };
    let started = (|| {
        let token = serve::load_or_create_token(&serve::token_path(), args.reset_token)?;
        // The background server waits for this before it reads the token.
        drop(reset);
        let executable = store.install_executable()?;
        store.write_state(&state)?;
        register(&executable, &store.log_path())?;
        Ok(token)
    })();
    let token = match started {
        Ok(token) => token,
        Err(error) => {
            let error: anyhow::Error = error;
            // Leave nothing behind that would start sharing at the next sign-in.
            return Err(match store.stop(unregister) {
                Ok(()) => {
                    error.context("Background sharing is off, because it could not be set up")
                }
                Err(cleanup) => error.context(format!("Cleanup also failed: {cleanup:#}")),
            });
        }
    };

    // The server reports an empty list first when it has no usable address yet.
    wait_for(START_TIMEOUT, || {
        store
            .addresses(&state)
            .is_some_and(|addresses| !addresses.is_empty())
    });
    let status = store.status()?;
    println!("\n  Background sharing is on. It starts again when you sign in.\n");
    print_running(&status, &store);
    if args.qr && !status.addresses.is_empty() {
        serve::print_code(&status.pairing_urls(), &token)?;
        println!();
    } else {
        println!("\n  Pair a device: tokscale serve status --qr");
    }
    println!("  Turn it off: tokscale serve disable\n");
    Ok(())
}

pub fn status(args: StatusArgs) -> Result<()> {
    let store = Store::open();
    let status = store.status()?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    if !status.enabled {
        println!("Background sharing is off. Turn it on with: tokscale serve enable --qr");
        return Ok(());
    }
    println!("\n  Background sharing is on.\n");
    print_running(&status, &store);
    if !status.clients.is_empty() {
        println!("  Clients: {}", status.clients.join(", "));
    }
    if status.titles {
        println!("  Session titles are included.");
    }
    if status.outdated {
        println!(
            "  It runs tokscale {}, and this is {VERSION}. Run `tokscale serve enable` again with your options to update it.",
            status.version.as_deref().unwrap_or("unknown")
        );
    }
    if args.qr {
        ensure!(
            !status.addresses.is_empty(),
            "There is no address to pair with yet"
        );
        let token = serve::load_or_create_token(&serve::token_path(), false)?;
        serve::print_code(&status.pairing_urls(), &token)?;
    }
    println!();
    Ok(())
}

fn print_running(status: &StatusOutput, store: &Store) {
    for address in &status.addresses {
        println!("  Sharing usage at http://{address}");
    }
    if let Some(url) = &status.url {
        println!("  Devices connect through {url}");
    }
    if !status.running {
        println!(
            "  It is not running. See {} or run `tokscale serve enable` again.",
            store.log_path().display()
        );
    } else if status.addresses.is_empty() {
        println!(
            "  Waiting for an address. Connect to Tailscale or a private network, and close any other program that shares on the same port."
        );
    }
}

pub fn disable() -> Result<()> {
    let store = Store::open();
    ensure_registered_here(&store)?;
    store.stop(unregister)?;
    // Harmless if Windows still holds it; the next `enable` replaces it.
    let _ = remove_file(&store.executable_path());
    println!("Background sharing is off.");
    Ok(())
}

/// Starts the server as its own process, for the Windows sign-in entry.
pub fn run_detached(config_dir: Option<&Path>) -> Result<()> {
    let store = config_dir.map_or_else(Store::open, Store::within);
    start_detached(&std::env::current_exe()?, &store.log_path(), config_dir)
}

/// Runs the server until sharing is turned off or replaced.
pub fn run(reports: impl FnOnce(&[String], bool) -> Reports) -> Result<()> {
    let store = Store::open();
    // An earlier server may still be stopping.
    let deadline = Instant::now() + STOP_TIMEOUT;
    let _lock = loop {
        if let Some(lock) = store.try_lock()? {
            break lock;
        }
        if Instant::now() >= deadline {
            println!("Background sharing is already running.");
            return Ok(());
        }
        std::thread::sleep(POLL_INTERVAL);
    };
    let Some(state) = store.state()? else {
        println!("Background sharing is off.");
        return Ok(());
    };
    store.write_addresses(&state.id, &[])?;
    let reports = reports(&state.clients, state.titles);
    let id = state.id.clone();
    serve::run_background(
        state.bind,
        Duration::from_secs(state.interval_seconds),
        reports,
        |addresses| {
            if let Err(error) = store.write_addresses(&id, addresses) {
                eprintln!("  Could not save the addresses: {error:#}");
            }
        },
        // A file that cannot be read right now is not a request to stop.
        || {
            store
                .state()
                .is_ok_and(|now| now.is_none_or(|now| now.id != id))
        },
    )
}

/// Starts the server at sign-in from now on, and starts it once right away.
fn register(executable: &Path, log: &Path) -> Result<()> {
    let config_dir = custom_config_dir();
    if cfg!(target_os = "macos") {
        let home = crate::paths::home_dir().context("Could not determine home directory")?;
        let plist = launchd_plist_path()?;
        let path = autosubmit::launchd_path(&home, crate::amp::find_amp_binary().as_deref());
        write_text(
            &plist,
            &launchd_plist(executable, log, &path, config_dir.as_deref()),
        )?;
        autosubmit::activate_launchd_service(
            &autosubmit::active_launchd_service(LAUNCHD_JOB)?,
            &plist,
        )
    } else if cfg!(windows) {
        run_command(
            "reg",
            &windows_add_command(executable, config_dir.as_deref())?,
        )?;
        start_detached(executable, log, None)
    } else {
        write_text(
            &systemd_unit_path()?,
            &systemd_unit(executable, log, config_dir.as_deref()),
        )?;
        systemctl(&["daemon-reload"])
            .and_then(|()| systemctl(&["enable", "--now", SYSTEMD_UNIT]))
            .context(
                "Background sharing on Linux needs a systemd user session. Without one, use `tokscale serve --qr`",
            )
    }
}

/// Windows has one sign-in entry for every configuration directory, and only the state
/// file in the right one stops the server.
fn ensure_registered_here(store: &Store) -> Result<()> {
    if !cfg!(windows) {
        return Ok(());
    }
    let find = |args: &[&str]| -> Result<bool> {
        let args: Vec<_> = ["query", WINDOWS_RUN_KEY]
            .iter()
            .chain(args)
            .map(|arg| (*arg).to_owned())
            .collect();
        Ok(capture_command("reg", &args)?.success())
    };
    let executable = store.executable_path();
    ensure!(
        !find(&["/v", WINDOWS_RUN_VALUE])?
            || find(&["/d", "/f", &executable.to_string_lossy()])?,
        "Background sharing was turned on with another TOKSCALE_CONFIG_DIR. Set the same one and run `tokscale serve disable` first"
    );
    Ok(())
}

/// Undoes [`register`]. Does nothing when it was never called.
fn unregister() -> Result<()> {
    if cfg!(target_os = "macos") {
        let plist = launchd_plist_path()?;
        if !plist.exists() {
            return Ok(());
        }
        let stopped = autosubmit::active_launchd_service(LAUNCHD_JOB)
            .and_then(|service| autosubmit::bootout_launchd_service(&service, capture_command));
        // Even if launchd did not answer, it must not start again at the next sign-in.
        remove_file(&plist)?;
        stopped
    } else if cfg!(windows) {
        let value = [WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE].map(str::to_owned);
        let query = [&["query".to_owned()], &value[..]].concat();
        if !capture_command("reg", &query)?.success() {
            return Ok(());
        }
        let delete = [&["delete".to_owned()], &value[..], &["/f".to_owned()]].concat();
        run_command("reg", &delete)
    } else {
        let unit = systemd_unit_path()?;
        if !unit.exists() {
            return Ok(());
        }
        // Without a user session there is nothing to stop, but the files still go.
        let disabled = systemctl(&["disable", "--now", SYSTEMD_UNIT]);
        remove_file(&unit)?;
        if let Err(error) = disabled.and_then(|()| systemctl(&["daemon-reload"])) {
            eprintln!("  Could not reach systemd: {error:#}");
        }
        Ok(())
    }
}

fn run_command(program: &str, args: &[String]) -> Result<()> {
    let captured = capture_command(program, args)?;
    if !captured.success() {
        return Err(command_failure("background sharing setup", &captured));
    }
    Ok(())
}

fn systemctl(args: &[&str]) -> Result<()> {
    let args: Vec<_> = std::iter::once("--user")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    run_command("systemctl", &args)
}

fn write_text(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content).with_context(|| format!("Failed to write {}", path.display()))
}

fn launchd_plist_path() -> Result<PathBuf> {
    Ok(crate::paths::home_dir()
        .context("Could not determine home directory")?
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_JOB}.plist")))
}

/// `KeepAlive` restarts the server after a failure only: it exits successfully when
/// sharing is turned off.
fn launchd_plist(executable: &Path, log: &Path, path: &str, config_dir: Option<&Path>) -> String {
    let config_dir = config_dir
        .map(|dir| {
            format!(
                "\n    <key>TOKSCALE_CONFIG_DIR</key><string>{}</string>",
                xml_escape(&dir.to_string_lossy())
            )
        })
        .unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "https://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_JOB}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{executable}</string>
    <string>serve</string>
    <string>run</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>{path}</string>{config_dir}
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key><false/>
  </dict>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        executable = xml_escape(&executable.to_string_lossy()),
        path = xml_escape(path),
        log = xml_escape(&log.to_string_lossy()),
    )
}

fn systemd_unit_path() -> Result<PathBuf> {
    Ok(autosubmit::systemd_user_dir()?.join(SYSTEMD_UNIT))
}

/// Command and environment values take C-style escapes. `%` starts a specifier.
fn systemd_value(path: &Path) -> String {
    systemd_escape_path(path).replace('%', "%%")
}

fn systemd_unit(executable: &Path, log: &Path, config_dir: Option<&Path>) -> String {
    let environment = config_dir
        .map(|dir| format!("Environment=TOKSCALE_CONFIG_DIR={}\n", systemd_value(dir)))
        .unwrap_or_default();
    // Unlike the values above, systemd takes this path literally, spaces included.
    let log = log.to_string_lossy().replace('%', "%%");
    format!(
        "[Unit]\nDescription=Tokscale serve\n\n[Service]\n{environment}ExecStart={} serve run\nRestart=on-failure\nRestartSec=10\nStandardOutput=append:{log}\nStandardError=append:{log}\n\n[Install]\nWantedBy=default.target\n",
        systemd_value(executable),
    )
}

fn windows_add_command(executable: &Path, config_dir: Option<&Path>) -> Result<Vec<String>> {
    let mut run = format!(r#""{}" serve run --detach"#, executable.display());
    if let Some(dir) = config_dir {
        let dir = dir.display().to_string();
        // A backslash before the closing quote would escape it.
        let end = &dir[dir.trim_end_matches('\\').len()..];
        run.push_str(&format!(r#" --config-dir "{dir}{end}""#));
    }
    // Windows skips longer entries without saying so.
    ensure!(
        run.encode_utf16().count() <= 260,
        "The configuration directory path is too long for Windows to start sharing at sign-in"
    );
    Ok([
        "add",
        WINDOWS_RUN_KEY,
        "/v",
        WINDOWS_RUN_VALUE,
        "/t",
        "REG_SZ",
        "/d",
        &run,
        "/f",
    ]
    .map(str::to_owned)
    .to_vec())
}

/// Windows opens a console window for a command-line program started at sign-in and
/// closes it when that program ends, so the server runs as a second, windowless one.
fn start_detached(executable: &Path, log: &Path, config_dir: Option<&Path>) -> Result<()> {
    let log = File::create(log).with_context(|| format!("Failed to write {}", log.display()))?;
    let mut command = Command::new(executable);
    command
        .args(["serve", "run"])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if let Some(dir) = config_dir {
        command.env("TOKSCALE_CONFIG_DIR", dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
        keep_own_output();
    }
    command
        .spawn()
        .with_context(|| format!("Could not start {}", executable.display()))?;
    Ok(())
}

/// The server would otherwise hold this command's output open, and a caller that
/// reads it to the end, such as a script, would wait for as long as sharing is on.
#[cfg(windows)]
fn keep_own_output() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};

    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        // SAFETY: the standard handles stay open for the life of the process, and an
        // absent one only makes the call fail.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn background(id: &str) -> Background {
        Background {
            id: id.to_owned(),
            version: VERSION.to_owned(),
            bind: vec!["192.168.1.5:17425".parse().unwrap()],
            url: None,
            interval_seconds: 30,
            clients: vec!["codex".to_owned()],
            titles: false,
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store {
            dir: dir.path().join("serve"),
        };
        (dir, store)
    }

    #[derive(Parser)]
    #[command(args_conflicts_with_subcommands = true)]
    struct Cli {
        #[command(subcommand)]
        command: Option<ServeCommand>,
        #[command(flatten)]
        args: ServeArgs,
    }

    #[test]
    fn serve_keeps_its_options_beside_the_background_commands() {
        let cli = Cli::try_parse_from(["serve", "--qr", "--interval", "60"]).unwrap();
        assert!(cli.command.is_none());
        assert!(cli.args.qr);
        assert_eq!(cli.args.interval, 60);

        let enable = ["serve", "enable", "--qr", "-c", "codex,claude", "--titles"];
        let cli = Cli::try_parse_from(enable).unwrap();
        let Some(ServeCommand::Enable(args)) = cli.command else {
            panic!("expected enable");
        };
        assert!(args.qr && args.titles && args.bind.is_empty());
        assert_eq!(args.clients.clients.len(), 2);

        for invalid in [
            &["serve", "--titles", "enable"][..],
            &["serve", "enable", "--bind", "8.8.8.8:17425"],
            &["serve", "enable", "--interval", "1"],
            &["serve", "status", "--json", "--qr"],
        ] {
            assert!(Cli::try_parse_from(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn status_follows_the_server_that_sharing_was_turned_on_for() {
        let (_dir, store) = store();
        let status = store.status().unwrap();
        assert!(!status.enabled && !status.running);
        assert!(!store.dir.exists(), "status must not create anything");

        let state = background("a");
        store.write_state(&state).unwrap();
        store.write_addresses("a", &state.bind).unwrap();
        let status = store.status().unwrap();
        assert!(status.enabled && !status.running && !status.outdated);
        // Left behind by a server that ended unexpectedly.
        assert!(status.addresses.is_empty());

        let lock = store.try_lock().unwrap().unwrap();
        let status = store.status().unwrap();
        assert!(status.running);
        assert_eq!(status.addresses, state.bind);

        assert_eq!(status.pairing_urls(), ["http://192.168.1.5:17425"]);

        let url = "https://usage.example.com".to_owned();
        let proxied = Background {
            url: Some(url.clone()),
            ..state.clone()
        };
        store.write_state(&proxied).unwrap();
        assert_eq!(store.status().unwrap().pairing_urls(), [url]);
        store.write_state(&state).unwrap();

        store.write_addresses("earlier", &state.bind).unwrap();
        assert!(store.status().unwrap().addresses.is_empty());

        let old = Background {
            version: "0.0.1".to_owned(),
            ..state
        };
        store.write_state(&old).unwrap();
        assert!(store.status().unwrap().outdated);
        drop(lock);
    }

    #[test]
    fn the_first_copy_creates_its_folder_and_later_ones_replace_it() {
        let (_dir, store) = store();
        let source = fs::metadata(std::env::current_exe().unwrap()).unwrap();
        let managed = store.install_executable().unwrap();
        assert_eq!(managed, store.executable_path());
        fs::write(&managed, b"an earlier build").unwrap();
        store.install_executable().unwrap();
        assert_eq!(fs::metadata(&managed).unwrap().len(), source.len());
    }

    #[test]
    fn stopping_waits_for_the_server_and_forgets_it() {
        let (_dir, store) = store();
        store.stop(|| Ok(())).unwrap();
        assert!(!store.dir.exists(), "nothing to stop, nothing to create");

        store.write_state(&background("a")).unwrap();
        store.write_addresses("a", &[]).unwrap();
        let lock = store.try_lock().unwrap().unwrap();
        let state_path = store.state_path();
        let server = std::thread::spawn(move || {
            let noticed = wait_for(Duration::from_secs(5), || !state_path.exists());
            std::thread::sleep(Duration::from_millis(200));
            drop(lock);
            noticed
        });
        store.stop(|| Ok(())).unwrap();
        assert!(!store.is_running());
        assert!(server.join().unwrap());
        assert!(store.state().unwrap().is_none());
        assert!(!store.listening_path().exists());
    }

    #[test]
    fn launchd_restarts_only_after_a_failure() {
        let plist = launchd_plist(
            Path::new("/Users/a&b/tokscale"),
            Path::new("/Users/a&b/serve.log"),
            "/usr/bin:/bin",
            None,
        );
        assert!(plist.contains("<key>Label</key><string>ai.tokscale.serve</string>"));
        assert!(plist.contains(
            "<string>/Users/a&amp;b/tokscale</string>\n    <string>serve</string>\n    <string>run</string>"
        ));
        assert!(plist.contains("<key>RunAtLoad</key><true/>"));
        assert!(plist.contains("<key>SuccessfulExit</key><false/>"));
        assert!(!plist.contains("TOKSCALE_CONFIG_DIR"));

        let plist = launchd_plist(
            Path::new("/t"),
            Path::new("/l"),
            "/usr/bin",
            Some(Path::new("/<config>")),
        );
        assert!(
            plist.contains("<key>TOKSCALE_CONFIG_DIR</key><string>/&lt;config&gt;</string>"),
            "{plist}"
        );
    }

    #[test]
    fn systemd_unit_starts_with_the_session() {
        let unit = systemd_unit(
            Path::new("/home/me/my config/tokscale"),
            Path::new("/home/me/my config/serve.log"),
            Some(Path::new("/home/me/my config")),
        );
        assert!(unit.contains("ExecStart=/home/me/my\\x20config/tokscale serve run\n"));
        assert!(unit.contains("Environment=TOKSCALE_CONFIG_DIR=/home/me/my\\x20config\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
        assert!(unit.contains("StandardOutput=append:/home/me/my config/serve.log\n"));

        let percent = Path::new("/home/me/50%/tokscale");
        let unit = systemd_unit(percent, percent, Some(percent));
        assert_eq!(unit.matches("/50%%/").count(), 4, "{unit}");
        assert!(!systemd_unit(Path::new("/t"), Path::new("/l"), None).contains("Environment"));
    }

    #[test]
    fn windows_starts_a_quoted_path_for_the_current_user() {
        let executable = Path::new(r"C:\Users\a b\tokscale.exe");
        let command = windows_add_command(executable, None).unwrap();
        assert_eq!(command[1], WINDOWS_RUN_KEY);
        assert!(WINDOWS_RUN_KEY.starts_with("HKCU"));
        let run = r#""C:\Users\a b\tokscale.exe" serve run --detach"#;
        assert!(command.iter().any(|part| part == run));

        let command = windows_add_command(executable, Some(Path::new(r"D:\my config"))).unwrap();
        let run = format!(r#"{run} --config-dir "D:\my config""#);
        assert!(command.contains(&run));

        let command = windows_add_command(executable, Some(Path::new("D:\\"))).unwrap();
        assert!(command.iter().any(|part| part.ends_with(r#""D:\\""#)));

        let long = "x".repeat(260);
        assert!(windows_add_command(Path::new(&long), None).is_err());
    }
}
