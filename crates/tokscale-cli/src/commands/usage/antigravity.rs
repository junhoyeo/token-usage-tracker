//! Antigravity subscription quota.
//!
//! The Antigravity CLI (`agy`) and IDE both run a language server that holds the
//! OAuth token, calls Google Code Assist, caches the answer, and exposes it
//! over a loopback Connect-RPC endpoint. `/usage` inside the CLI reads exactly
//! that:
//!
//! ```text
//! POST http://127.0.0.1:<port>/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary
//! Connect-Protocol-Version: 1
//! {}
//! ```
//!
//! Antigravity language server v1.5.3+ enforces CSRF token validation across
//! Connect-RPC endpoints, including `RetrieveUserQuotaSummary`, via the
//! `X-Codeium-Csrf-Token` header. `agy` injects `ANTIGRAVITY_CSRF_TOKEN` and
//! `ANTIGRAVITY_LS_ADDRESS` into agent shell commands (not into `hooks.json`
//! lifecycle hooks), so Tokscale resolves the token from IDE process metadata,
//! `ANTIGRAVITY_CSRF_TOKEN` / `ANTIGRAVITY_LS_ADDRESS` / `ANTIGRAVITY_LS_PORT`
//! environment variables, or a recorded session file (`active_session.env` /
//! `ANTIGRAVITY_SESSION_FILE`, synced automatically after a verified environment
//! fetch). When a loopback language server rejects requests with HTTP 401
//! Connect-RPC CSRF authentication and no other source succeeds,
//! [`has_credentials`] admits the provider so [`fetch_all`] surfaces an
//! actionable diagnostic instead of hiding Antigravity. Older language server
//! versions that do not require a CSRF token continue to be supported when no
//! token is present. When RPC discovery returns no quota, the official CLI can
//! provide the same model-group data through its structured `/usage` output.
//!
//! When no language server answers and `agy` cannot return quota, the final
//! fallback reads Code Assist directly with the access token `agy` saved.
//! It uses the Antigravity desktop User-Agent, looks up the account project
//! with `loadCodeAssist`, then reads `retrieveUserQuotaSummary` from
//! `daily-cloudcode-pa.googleapis.com`. An earlier `retrieveUserQuota` call
//! identifying as `GEMINI_CLI` was rejected for Antigravity subscriptions.
//! The direct response uses the same `groups` shape without the RPC envelope.
//! Tokscale never refreshes the saved token.
//!
//! Antigravity meters quota **per model group** — Gemini models share one
//! weekly and one five-hour limit, Claude and GPT models share another — so
//! this provider emits one [`UsageOutput`] per group and names the group in
//! the account label. That reuses the existing multi-output path (the same one
//! Codex uses for multiple accounts) and renders as
//! `Antigravity (Gemini Models)`, rather than flattening every bucket into one
//! list where no row can be attributed to a group.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::io::AsyncReadExt;

use super::{UsageAccount, UsageMetric, UsageOutput};

const PROVIDER: &str = "Antigravity";
const RPC_PATH: &str = "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary";

/// Deadline for one round of candidate requests.
///
/// What this replaces was 400ms *per candidate*, applied to a full quota
/// request. It read as a probe bound, but it was also the only gate on
/// availability: [`has_credentials`] reports a language server as present
/// exactly when one answers a quota summary, and `usage/mod.rs` drops a
/// provider from the report before any fetch runs when it does not. A language
/// server on a loaded machine pushes a loopback round trip well past 400ms, so
/// the bound written to abandon *wrong* ports was abandoning the right one
/// (#1280).
///
/// Asking the candidates together is what makes the longer bound affordable. A
/// port nothing is listening on refuses the connection outright, so a machine
/// without Antigravity never approaches this, and a port that accepts and then
/// goes quiet is waited on once for the round rather than once per candidate.
///
/// A *round*, not the whole of discovery. [`discover_quota_outcome`] has two candidate
/// sources and each gets its own round, computed when that round starts, so
/// the requests can cost twice this in total. One instant shared across both
/// was worse than that arithmetic: a first source that spent it handed the
/// second an expired deadline, and `tokio::time::timeout_at` resolves an
/// expired deadline by polling once and dropping the task set, so the second
/// source's requests were abandoned before a socket was opened. Neither round
/// covers [`crate::antigravity::detect_antigravity_connections`], which is
/// synchronous and carries per-socket timeouts of its own.
///
/// Bounded at all because usage providers share a fan-out: whatever this
/// spends is spent by the whole `tokscale usage` report. 10s across both
/// rounds sits well inside the 12s-30s the cloud-backed providers here allow
/// themselves, and leaves a healthy loopback answer -- milliseconds when idle,
/// low seconds on a loaded machine -- several times the room it needs.
///
/// This is also how long a round waits for a *better-ranked* candidate once it
/// holds an answer from a worse one. [`ports_from_cli_log`] yields candidates
/// newest first, because the last port the log names is the current server,
/// and an older entry can still be answered by a stale `agy` left over from a
/// restart or an account switch, whose quota is another account's or nobody's
/// (signed out, which parses fine and reports as "not signed in"). So a round
/// keeps the best-ranked answer it has seen and returns the moment nothing
/// better can still arrive. What it is waiting on until then is the current
/// server -- the server this budget was sized for -- so there is no shorter
/// grace for that wait. An earlier revision cut it at 2s from the first answer,
/// which contradicted the premise above: a current server answering in 2-5s on
/// a loaded machine lost to a stale sibling that answered at once. The cost of
/// a single bound is confined to a newest logged port that accepts and then
/// goes quiet while an older one still answers: that round runs to its
/// deadline before believing the older answer, which is the worst case one
/// stalled candidate already costs.
const DISCOVERY_ROUND_TIMEOUT: Duration = Duration::from_secs(5);
const AGY_QUOTA_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a failed `agy` quota run is reused instead of spawning `agy` again.
/// Matches the TUI's remote-stats retry interval.
const AGY_RETRY_INTERVAL: Duration = Duration::from_secs(300);

// ── Wire format ──

#[derive(Debug, Deserialize)]
struct QuotaSummaryEnvelope {
    response: QuotaSummary,
}

#[derive(Deserialize)]
struct AgyUsageOutput {
    status: String,
    command: AgyUsageCommand,
}

#[derive(Deserialize)]
struct AgyUsageCommand {
    name: String,
    data: QuotaSummary,
}

#[derive(Debug, Deserialize)]
struct QuotaSummary {
    #[serde(default)]
    groups: Vec<QuotaGroup>,
}

#[derive(Debug, Deserialize)]
struct QuotaGroup {
    #[serde(rename = "displayName", alias = "name", default)]
    display_name: String,
    #[serde(default)]
    buckets: Vec<QuotaBucket>,
}

#[derive(Debug, Deserialize)]
struct QuotaBucket {
    #[serde(rename = "displayName", alias = "name", default)]
    display_name: String,
    /// `"weekly"` or `"5h"`.
    #[serde(default)]
    window: Option<String>,
    /// Fraction **remaining**, 0.0 to 1.0 — not the fraction used.
    #[serde(rename = "remainingFraction", alias = "remaining_fraction", default)]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime", alias = "reset_time", default)]
    reset_time: Option<String>,
}

// ── Provider interface ──

/// Admits the provider if `agy` is installed, a loopback RPC server answers
/// (including when it asks for CSRF authentication), or a saved sign-in has
/// an unexpired access token. This gate never sends the token to Code Assist.
pub fn has_credentials() -> bool {
    agy_executable().is_some() || has_rpc_quota() || saved_access_token().is_some()
}

fn has_rpc_quota() -> bool {
    off_caller_runtime(|| {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return false;
        };
        rt.block_on(async {
            matches!(
                discover_quota_outcome().await,
                DiscoveryOutcome::Found(_) | DiscoveryOutcome::CsrfAuthRequired { .. }
            )
        })
    })
    .unwrap_or(false)
}

pub fn fetch_all() -> Result<Vec<UsageOutput>> {
    off_caller_runtime(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;

        rt.block_on(async {
            let outcome = discover_quota_outcome().await;
            let summary =
                quota_with_discovery_fallback(outcome, agy_executable().as_deref(), direct_quota())
                    .await?;

            if summary.groups.is_empty() {
                anyhow::bail!("Antigravity is running but not signed in");
            }

            Ok(summary.groups.into_iter().map(output_for_group).collect())
        })
    })
    .unwrap_or_else(|_| Err(anyhow::anyhow!("Antigravity usage worker thread panicked")))
}

fn agy_executable() -> Option<PathBuf> {
    agy_executable_in(&std::env::var_os("PATH")?)
}

fn agy_executable_in(path: &std::ffi::OsStr) -> Option<PathBuf> {
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|path| {
            let Ok(metadata) = path.metadata() else {
                return false;
            };
            if !metadata.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                true
            }
        })
}
/// Preserve the existing RPC → agy order. Only when discovery finds no server
/// and agy is unavailable or fails may Code Assist use a saved sign-in. A
/// signed-out RPC reply or a CSRF rejection does not authorize switching to
/// a saved sign-in whose account might differ from the running server's.
async fn quota_with_discovery_fallback(
    outcome: DiscoveryOutcome,
    agy: Option<&Path>,
    direct: impl std::future::Future<Output = Result<Option<QuotaSummary>>>,
) -> Result<QuotaSummary> {
    let allow_direct = matches!(outcome, DiscoveryOutcome::NotFound);
    let local = match (outcome, agy) {
        (DiscoveryOutcome::Found(summary), _) if !summary.groups.is_empty() => Ok(summary),
        (outcome, Some(agy)) => fetch_cli_quota_with_backoff(agy).await.map_err(|cli_err| {
            if let DiscoveryOutcome::CsrfAuthRequired { port } = outcome {
                anyhow::anyhow!(csrf_auth_required_message(port))
            } else {
                cli_err
            }
        }),
        (DiscoveryOutcome::Found(summary), None) => Ok(summary),
        (DiscoveryOutcome::CsrfAuthRequired { port }, None) => {
            Err(anyhow::anyhow!(csrf_auth_required_message(port)))
        }
        (DiscoveryOutcome::NotFound, None) => Err(anyhow::anyhow!(
            "Antigravity language server is not running"
        )),
    };
    match local {
        Err(local_error) if allow_direct => direct.await?.ok_or(local_error),
        result => result,
    }
}

type AgyFailures =
    std::sync::Mutex<std::collections::HashMap<PathBuf, (std::time::Instant, String)>>;

/// The last failed `agy` quota run per executable. With `agy` on PATH but no
/// signed-in session, every refresh would otherwise spawn it again.
fn agy_failures() -> &'static AgyFailures {
    static FAILURES: std::sync::OnceLock<AgyFailures> = std::sync::OnceLock::new();
    FAILURES.get_or_init(Default::default)
}

/// Run `agy` for quota unless it failed within [`AGY_RETRY_INTERVAL`], in
/// which case that failure is reported again without spawning it.
async fn fetch_cli_quota_with_backoff(agy: &Path) -> Result<QuotaSummary> {
    let recent_failure = agy_failures()
        .lock()
        .ok()
        .and_then(|failures| failures.get(agy).cloned())
        .filter(|(at, _)| at.elapsed() < AGY_RETRY_INTERVAL);
    if let Some((_, message)) = recent_failure {
        anyhow::bail!(message);
    }

    let result = fetch_cli_quota(agy, AGY_QUOTA_TIMEOUT).await;
    if let Ok(mut failures) = agy_failures().lock() {
        match &result {
            Ok(_) => failures.remove(agy),
            Err(error) => failures.insert(
                agy.to_path_buf(),
                (std::time::Instant::now(), format!("{error:#}")),
            ),
        };
    }
    result
}

async fn fetch_cli_quota(agy: &Path, timeout: Duration) -> Result<QuotaSummary> {
    let log_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut cmd = tokio::process::Command::new(agy);
    cmd.args([
        "-p",
        "/usage",
        "--output-format",
        "json",
        "--log-file",
        log_sink,
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .context("could not start agy for Antigravity quota")?;

    let output = tokio::time::timeout(timeout, async {
        let stdout = child.stdout.take().context("agy stdout is unavailable")?;
        let mut output = Vec::new();
        stdout
            .take(MAX_QUOTA_BODY_BYTES as u64 + 1)
            .read_to_end(&mut output)
            .await
            .context("could not read agy quota output")?;
        anyhow::ensure!(
            output.len() <= MAX_QUOTA_BODY_BYTES,
            "agy quota output is too large"
        );
        let status = child.wait().await.context("could not wait for agy")?;
        anyhow::ensure!(status.success(), "agy quota command failed ({status})");
        Ok::<_, anyhow::Error>(output)
    })
    .await
    .context("agy quota command timed out")??;

    let payload: AgyUsageOutput =
        serde_json::from_slice(&output).context("could not parse agy quota JSON")?;
    anyhow::ensure!(
        payload.status == "SUCCESS" && payload.command.name == "usage",
        "agy did not return a successful quota response"
    );
    Ok(payload.command.data)
}

/// Run `work` on a dedicated OS thread, off whatever runtime the caller is on.
///
/// Both entry points above drive their own current-thread runtime, and
/// `block_on` panics with "Cannot start a runtime from within a runtime" when
/// the calling thread already has a Tokio runtime context entered (#1264). No
/// caller does that today -- `tokscale usage` reaches them from a plain sync
/// `main`, and the TUI usage refresh runs the fetcher on a bare
/// `std::thread::spawn` -- so this is hardening rather than a live crash path:
/// a fresh OS thread never carries a runtime context, which keeps the panic
/// impossible for whatever entry point is added next. The scope joins before
/// returning, so both entry points stay as synchronous as they were.
/// `crate::antigravity::https_rpc_request` isolates its own `block_on` the
/// same way, and that one is reachable today: `detected_ports` walks into it
/// synchronously from inside the runtime `has_credentials` just entered.
fn off_caller_runtime<T: Send>(work: impl FnOnce() -> T + Send) -> std::thread::Result<T> {
    std::thread::scope(|scope| scope.spawn(work).join())
}

fn output_for_group(group: QuotaGroup) -> UsageOutput {
    let name = group.display_name;
    UsageOutput {
        freshness: None,
        provider: PROVIDER.to_string(),
        // The "account" slot carries the model group. Antigravity has a single
        // account but several independently metered groups, and this is the
        // field the renderer already appends in parentheses.
        account: Some(UsageAccount {
            id: slug(&name),
            label: Some(name),
            is_active: true,
        }),
        credential_source: None,
        plan: None,
        email: None,
        metrics: group.buckets.into_iter().filter_map(metric).collect(),
        reset_credits: None,
        credit_status: None,
        spend_control: None,
    }
}

/// Stable identifier for a group, derived from its display name.
fn slug(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// Build a metric for one bucket, or `None` when the server did not say how
/// much is left.
///
/// Defaulting a missing `remainingFraction` to zero renders as "100% used" --
/// a full-exhaustion warning invented out of an absent field. Version skew or a
/// partial response is exactly when that would fire, so a bucket that cannot
/// state its own remainder is dropped instead of being reported as spent. A
/// group whose buckets all drop shows no rows rather than a false alarm.
fn metric(bucket: QuotaBucket) -> Option<UsageMetric> {
    // The wire format reports what is **left**; `UsageMetric` leads with what
    // has been used. Getting this backwards turns "7% left" into "7% used",
    // which is the most dangerous way to be wrong about a quota.
    let remaining = bucket
        .remaining_fraction
        .filter(|fraction| fraction.is_finite())?
        .clamp(0.0, 1.0)
        * 100.0;

    Some(UsageMetric {
        // `displayName` reads "Weekly Limit Remaining", which is too long for a
        // card once the group name is also shown; `window` is the short form.
        label: bucket
            .window
            .filter(|w| !w.is_empty())
            .unwrap_or(bucket.display_name),
        used_percent: 100.0 - remaining,
        remaining_percent: remaining,
        // One decimal keeps "100.0% left" inside the light-mode column.
        remaining_label: Some(format!("{remaining:.1}% left")),
        resets_at: bucket.reset_time,
    })
}

/// Byte ceiling for one quota response.
///
/// [`DISCOVERY_ROUND_TIMEOUT`] bounds how long the language server may take,
/// not how much it may send inside that window, and the body is buffered whole
/// before anything looks at it. Discovery asks candidate ports, so this runs
/// against whatever else happens to be listening on loopback -- a port that
/// answers with an endless stream would otherwise allocate until the timeout,
/// and usage providers share a fan-out, so that takes the whole `tokscale
/// usage` report down rather than one provider.
///
/// A real summary is a handful of bucket objects well under a kilobyte; 1 MiB
/// leaves room for new fields while keeping the worst case bounded.
const MAX_QUOTA_BODY_BYTES: usize = 1024 * 1024;

/// The client every candidate request in a round shares.
///
/// One per round rather than one per request, because `ClientBuilder::build`
/// is synchronous and would otherwise serialise the requests the round exists
/// to overlap. `reqwest::Client` is internally reference counted, so handing a
/// clone to each request is free.
///
/// Built only once a round has a candidate to send to -- see
/// [`race_for_quota_outcome`], which returns before reaching here on an empty list.
///
/// `round` is the budget of the round this client serves,
/// [`DISCOVERY_ROUND_TIMEOUT`] in production. It is handed in rather than read
/// here so that a round run under a budget of its own -- which is how a test
/// proves what the round waits for without riding the production deadline --
/// is not cut short by this client's per-request timeout.
fn quota_client(round: Duration) -> Result<reqwest::Client> {
    // `.no_proxy()` because this only ever targets 127.0.0.1: the default
    // builder honours HTTP_PROXY/system proxy settings, which would send a
    // loopback quota request to a remote host unless the user happens to have
    // a matching NO_PROXY. That both leaks quota metadata and lets the proxy
    // forge the unauthenticated response that port discovery trusts. The IDE
    // RPC client in `crate::antigravity` is built the same way.
    Ok(tokscale_core::http::client_builder()
        .no_proxy()
        // Redirects are refused for the same reason the proxy is: discovery
        // asks ports that may belong to anything, and reqwest follows up to ten
        // redirects by default. A stale or hostile local listener answering 307
        // with an external URL would carry the request off loopback, and the
        // remote answer would then be accepted as a quota summary.
        .redirect(reqwest::redirect::Policy::none())
        // No trust store. Every request this client sends is
        // `http://127.0.0.1:<port>` -- there is no certificate to check, and
        // the redirect that could carry it to https is refused above. Loading
        // the platform roots anyway is neither free nor cached: reqwest
        // 0.12.28 calls `rustls_native_certs::load_native_certs()` inside
        // every `build()`, measured here at 148-221ms per build with the sixth
        // costing as much as the first, against 4-19us with this off. That was
        // latency the whole report paid, because `has_credentials` runs on
        // `usage/mod.rs`'s sequential pre-flight loop rather than in its
        // fan-out.
        .tls_built_in_native_certs(false)
        // The workspace also compiles in the Mozilla webpki roots (#1343),
        // which reqwest extends into the store under its own flag. Cheap next
        // to the native load -- a static-array extend, no disk or keychain --
        // but this client's premise is "no trust store at all", so both
        // built-in sets are switched off, not just the expensive one.
        .tls_built_in_webpki_certs(false)
        // The round is what bounds discovery in practice, since it abandons
        // every request still in flight at its deadline. This is the backstop
        // that keeps a `call_rpc` awaited on its own from being unbounded.
        .timeout(round)
        .build()?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetCsrfToken {
    /// Explicit CSRF token to send via the `X-Codeium-Csrf-Token` header.
    Token(String),
    /// Explicitly unauthenticated: bypasses any environment or session fallback and sends no header.
    Unauthenticated,
    /// Fall back to `ANTIGRAVITY_CSRF_TOKEN` or active session file if available.
    Fallback,
}

impl From<&str> for TargetCsrfToken {
    fn from(s: &str) -> Self {
        TargetCsrfToken::Token(s.to_string())
    }
}

impl From<String> for TargetCsrfToken {
    fn from(s: String) -> Self {
        TargetCsrfToken::Token(s)
    }
}

impl From<Option<&str>> for TargetCsrfToken {
    fn from(opt: Option<&str>) -> Self {
        match opt {
            Some(t) => TargetCsrfToken::Token(t.to_string()),
            None => TargetCsrfToken::Fallback,
        }
    }
}

impl From<Option<String>> for TargetCsrfToken {
    fn from(opt: Option<String>) -> Self {
        match opt {
            Some(t) => TargetCsrfToken::Token(t),
            None => TargetCsrfToken::Fallback,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CandidateTarget {
    pub(crate) port: u16,
    pub(crate) csrf_token: TargetCsrfToken,
    /// The port already answered over TLS (see
    /// [`crate::antigravity::RpcTransport`]), so the quota request goes there
    /// too: plaintext to a TLS-only `agy` port makes it log an error.
    pub(crate) https: bool,
}

impl From<u16> for CandidateTarget {
    fn from(port: u16) -> Self {
        Self {
            port,
            csrf_token: TargetCsrfToken::Fallback,
            https: false,
        }
    }
}

impl From<(u16, Option<String>)> for CandidateTarget {
    fn from((port, csrf_token): (u16, Option<String>)) -> Self {
        Self {
            port,
            csrf_token: csrf_token.into(),
            https: false,
        }
    }
}

impl From<(u16, &str)> for CandidateTarget {
    fn from((port, csrf_token): (u16, &str)) -> Self {
        Self {
            port,
            csrf_token: TargetCsrfToken::Token(csrf_token.to_string()),
            https: false,
        }
    }
}

impl From<(u16, TargetCsrfToken)> for CandidateTarget {
    fn from((port, csrf_token): (u16, TargetCsrfToken)) -> Self {
        Self {
            port,
            csrf_token,
            https: false,
        }
    }
}

const MAX_ERROR_BODY_BYTES: usize = 4096;

#[derive(Debug, Deserialize)]
struct ConnectErrorEnvelope {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

enum RpcOutcome {
    Summary(QuotaSummary),
    CsrfAuthRequired,
    Unavailable,
}

enum RoundOutcome {
    Found(CandidateTarget, QuotaSummary),
    CsrfAuthRequired { port: u16 },
    None,
}

#[derive(Debug)]
enum DiscoveryOutcome {
    Found(QuotaSummary),
    CsrfAuthRequired { port: u16 },
    NotFound,
}

fn is_csrf_auth_error(status: reqwest::StatusCode, body: &str) -> bool {
    if status != reqwest::StatusCode::UNAUTHORIZED {
        return false;
    }
    serde_json::from_str::<ConnectErrorEnvelope>(body)
        .ok()
        .is_some_and(|err| {
            err.code.eq_ignore_ascii_case("unauthenticated")
                && err.message.to_ascii_lowercase().contains("csrf token")
        })
}

fn csrf_auth_required_message(port: u16) -> String {
    format!("Set ANTIGRAVITY_CSRF_TOKEN or run via agy agent (CSRF 401 on port {port})")
}

/// Ask one candidate, over TLS when detection already saw its port answer
/// that way (see [`CandidateTarget::https`]).
async fn probe_target(client: reqwest::Client, target: &CandidateTarget) -> RpcOutcome {
    if target.https {
        return probe_https_rpc(target).await;
    }
    probe_rpc(client, target.port, target.csrf_token.clone()).await
}

/// The quota request over the loopback TLS client the IDE RPC path uses,
/// for a port known to speak only TLS. Detected targets always carry a token.
async fn probe_https_rpc(target: &CandidateTarget) -> RpcOutcome {
    let csrf_token = match &target.csrf_token {
        TargetCsrfToken::Token(token) => token.clone(),
        TargetCsrfToken::Unauthenticated => String::new(),
        TargetCsrfToken::Fallback => resolve_csrf_token(None).unwrap_or_default(),
    };
    let connection = crate::antigravity::AntigravityConnection {
        pid: 0,
        port: target.port,
        csrf_token,
        fingerprint: format!("port:{}", target.port),
    };
    let method = RPC_PATH.rsplit('/').next().unwrap_or_default();
    // `https_rpc_request` blocks on its own runtime thread.
    let response = tokio::task::spawn_blocking(move || {
        crate::antigravity::https_rpc_request(
            &connection,
            method,
            &serde_json::json!({}),
            DISCOVERY_ROUND_TIMEOUT,
        )
    })
    .await;
    match response
        .ok()
        .and_then(Result::ok)
        .and_then(|value| serde_json::from_value::<QuotaSummaryEnvelope>(value).ok())
    {
        Some(envelope) => RpcOutcome::Summary(envelope.response),
        None => RpcOutcome::Unavailable,
    }
}

async fn probe_rpc(client: reqwest::Client, port: u16, csrf_token: TargetCsrfToken) -> RpcOutcome {
    let mut request = client
        .post(format!("http://127.0.0.1:{port}{RPC_PATH}"))
        // Connect-RPC rejects the request without this header.
        .header("Connect-Protocol-Version", "1");

    let token: Option<String> = match csrf_token {
        TargetCsrfToken::Token(t) => Some(t),
        TargetCsrfToken::Unauthenticated => None,
        TargetCsrfToken::Fallback => resolve_csrf_token(None),
    };

    if let Some(token) = token.filter(|t| !t.trim().is_empty()) {
        request = request.header("X-Codeium-Csrf-Token", token);
    }

    let Ok(response) = request.json(&serde_json::json!({})).send().await else {
        return RpcOutcome::Unavailable;
    };
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        let Ok(body) =
            crate::antigravity::read_reqwest_response_with_cap(response, MAX_ERROR_BODY_BYTES)
                .await
        else {
            return RpcOutcome::Unavailable;
        };
        return if is_csrf_auth_error(status, &body) {
            RpcOutcome::CsrfAuthRequired
        } else {
            RpcOutcome::Unavailable
        };
    }
    if !status.is_success() {
        return RpcOutcome::Unavailable;
    }
    let Ok(body) =
        crate::antigravity::read_reqwest_response_with_cap(response, MAX_QUOTA_BODY_BYTES).await
    else {
        return RpcOutcome::Unavailable;
    };
    match serde_json::from_str::<QuotaSummaryEnvelope>(&body) {
        Ok(envelope) => RpcOutcome::Summary(envelope.response),
        Err(_) => RpcOutcome::Unavailable,
    }
}

#[cfg(test)]
async fn call_rpc(
    client: reqwest::Client,
    port: u16,
    csrf_token: TargetCsrfToken,
) -> Result<QuotaSummary> {
    match probe_rpc(client, port, csrf_token).await {
        RpcOutcome::Summary(summary) => Ok(summary),
        RpcOutcome::CsrfAuthRequired => anyhow::bail!("unauthenticated: CSRF token required"),
        RpcOutcome::Unavailable => anyhow::bail!("quota RPC unavailable"),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ParsedSession {
    pub(crate) csrf_token: Option<String>,
    pub(crate) address: Option<String>,
    pub(crate) port: Option<u16>,
}

#[derive(Deserialize)]
struct SessionJson {
    #[serde(default)]
    csrf_token: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    ls_address: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    ls_port: Option<u16>,
}

pub(crate) fn parse_session_content(content: &str) -> ParsedSession {
    let trimmed = content.trim();
    if trimmed.starts_with('{') {
        if let Ok(json) = serde_json::from_str::<SessionJson>(trimmed) {
            let csrf_token = json
                .csrf_token
                .or(json.token)
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            let address = json
                .address
                .or(json.ls_address)
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty());
            let port = json
                .port
                .or(json.ls_port)
                .filter(|&p| p != 0)
                .or_else(|| address.as_deref().and_then(parse_port_from_address));
            return ParsedSession {
                csrf_token,
                address,
                port,
            };
        }
    }

    let mut session = ParsedSession::default();
    for raw_line in trimmed.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_uppercase();
        let val = val.trim().trim_matches(|c| c == '"' || c == '\'');
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "ANTIGRAVITY_CSRF_TOKEN" | "CSRF_TOKEN" | "TOKEN" => {
                session.csrf_token = Some(val.to_string());
            }
            "ANTIGRAVITY_LS_ADDRESS" | "LS_ADDRESS" | "ADDRESS" => {
                session.address = Some(val.to_string());
                if session.port.is_none() {
                    session.port = parse_port_from_address(val);
                }
            }
            "ANTIGRAVITY_LS_PORT" | "LS_PORT" | "PORT" => {
                if let Ok(p) = val.parse::<u16>() {
                    if p != 0 {
                        session.port = Some(p);
                    }
                }
            }
            _ => {}
        }
    }
    session
}

fn session_file_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(override_path) = std::env::var("ANTIGRAVITY_SESSION_FILE") {
        let path = PathBuf::from(override_path);
        if path.is_file() {
            paths.push(path);
        }
    }
    if let Ok(dir) = std::env::var("ANTIGRAVITY_APP_DATA_DIR") {
        let base = PathBuf::from(dir);
        paths.push(base.join("active_session.env"));
        paths.push(base.join("session_env"));
    }
    if let Some(home) = tokscale_core::paths::home_dir() {
        let base = home.join(".gemini").join("antigravity-cli");
        paths.push(base.join("active_session.env"));
        paths.push(base.join("session_env"));
        let cache_base = home.join(".cache").join("tokscale");
        paths.push(cache_base.join("antigravity_session.env"));
    }
    paths.retain(|p| p.is_file());
    paths
}

fn primary_session_file_path() -> Option<PathBuf> {
    if let Ok(override_path) = std::env::var("ANTIGRAVITY_SESSION_FILE") {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(dir) = std::env::var("ANTIGRAVITY_APP_DATA_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("active_session.env"));
        }
    }
    tokscale_core::paths::home_dir().map(|h| {
        h.join(".gemini")
            .join("antigravity-cli")
            .join("active_session.env")
    })
}

fn sync_active_session_file(token: &str, address: &str) {
    let token = token.trim();
    let address = address.trim();
    if token.is_empty() || address.is_empty() {
        return;
    }
    let Some(target) = primary_session_file_path() else {
        return;
    };
    let Some(dir) = target.parent() else {
        return;
    };
    if !dir.is_dir() {
        return;
    }
    let content = format!("ANTIGRAVITY_CSRF_TOKEN={token}\nANTIGRAVITY_LS_ADDRESS={address}\n");
    if let Ok(existing) = std::fs::read_to_string(&target) {
        if existing.trim() == content.trim() {
            return;
        }
    }
    let tmp = target.with_extension(format!("tmp.{}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(content.as_bytes())?;
            file.flush()?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, &content)?;
        }
        tokscale_core::fs_atomic::replace_file(&tmp, &target)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn active_session() -> Option<ParsedSession> {
    for path in session_file_paths() {
        if let Ok(content) = std::fs::read_to_string(&path) {
            let session = parse_session_content(&content);
            if session.csrf_token.is_some() || session.port.is_some() {
                return Some(session);
            }
        }
    }
    None
}

fn resolve_csrf_token(explicit: Option<&str>) -> Option<String> {
    if let Some(token) = explicit.filter(|t| !t.trim().is_empty()) {
        return Some(token.to_string());
    }
    if let Ok(token) = std::env::var("ANTIGRAVITY_CSRF_TOKEN") {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    active_session().and_then(|s| s.csrf_token)
}

// ── Port discovery ──

/// Find a language server that answers `RetrieveUserQuotaSummary`, and keep
/// what it answered.
///
/// Four sources, cheapest first:
///
/// 1. Environment variables (`ANTIGRAVITY_LS_ADDRESS` or `ANTIGRAVITY_LS_PORT`),
///    which immediately supply the server port and CSRF token when tokscale is
///    invoked from an active `agy` session or configured runner.
/// 2. Recorded active session environment file (`active_session.env` or
///    `ANTIGRAVITY_SESSION_FILE`), synced automatically when tokscale fetches
///    with verified environment credentials.
/// 3. The CLI log, which records `listening on random port at NNNN for HTTP`
///    on every start. Reading one file beats enumerating processes.
/// 4. [`crate::antigravity::detect_antigravity_connections`], which finds the
///    IDE's language server. That path extracts `--csrf_token` and the declared
///    or listening port from the running process.
///
/// Candidates are asked rather than trusted: the process listens on both an
/// HTTPS (gRPC) port and an HTTP one, and only the latter speaks plain JSON.
/// The question *is* the quota request, so the summary that proves a port good
/// is the summary returned. `fetch_all` used to throw it away and ask the same
/// port the same question again, which is a second round trip for an answer
/// already in hand.
///
/// When a source reports HTTP 401 Connect-RPC CSRF rejection without a working
/// answer, discovery keeps scanning fallback sources (such as IDE process
/// discovery) and only surfaces `CsrfAuthRequired` if no source succeeds.
async fn discover_quota_outcome() -> DiscoveryOutcome {
    discover_quota_outcome_with_fallback_sources(&[
        &targets_from_session,
        &targets_from_cli_log,
        &detected_targets,
    ])
    .await
}

async fn discover_quota_outcome_with_fallback_sources(
    fallback_sources: &[&dyn Fn() -> Vec<CandidateTarget>],
) -> DiscoveryOutcome {
    let mut auth_required_port = None;
    match race_for_quota_outcome(targets_from_env()).await {
        RoundOutcome::Found(target, summary) => {
            sync_successful_env_target(&target);
            return DiscoveryOutcome::Found(summary);
        }
        RoundOutcome::CsrfAuthRequired { port } => {
            auth_required_port = Some(port);
        }
        RoundOutcome::None => {}
    }

    match discover_quota_outcome_from(fallback_sources).await {
        DiscoveryOutcome::Found(summary) => DiscoveryOutcome::Found(summary),
        DiscoveryOutcome::CsrfAuthRequired { port } => DiscoveryOutcome::CsrfAuthRequired {
            port: auth_required_port.unwrap_or(port),
        },
        DiscoveryOutcome::NotFound => auth_required_port
            .map_or(DiscoveryOutcome::NotFound, |port| {
                DiscoveryOutcome::CsrfAuthRequired { port }
            }),
    }
}

/// Ask each source in turn and stop at the first that answers.
///
/// Separate from [`discover_quota_outcome`] so the sequencing can be tested:
/// source 4 runs `ps` and has no fixture, so the only way to observe that a
/// first source which spent its whole round still leaves the next one asked is
/// to hand discovery sources the test controls.
async fn discover_quota_outcome_from(
    sources: &[&dyn Fn() -> Vec<CandidateTarget>],
) -> DiscoveryOutcome {
    let mut auth_required_port = None;
    for source in sources {
        match race_for_quota_outcome(source()).await {
            RoundOutcome::Found(_, summary) => return DiscoveryOutcome::Found(summary),
            RoundOutcome::CsrfAuthRequired { port } => {
                auth_required_port.get_or_insert(port);
            }
            RoundOutcome::None => {}
        }
    }
    auth_required_port.map_or(DiscoveryOutcome::NotFound, |port| {
        DiscoveryOutcome::CsrfAuthRequired { port }
    })
}

#[cfg(test)]
async fn discover_quota_with_fallback_sources(
    fallback_sources: &[&dyn Fn() -> Vec<CandidateTarget>],
) -> Option<QuotaSummary> {
    match discover_quota_outcome_with_fallback_sources(fallback_sources).await {
        DiscoveryOutcome::Found(summary) => Some(summary),
        DiscoveryOutcome::CsrfAuthRequired { .. } | DiscoveryOutcome::NotFound => None,
    }
}

#[cfg(test)]
async fn discover_quota_from(
    sources: &[&dyn Fn() -> Vec<CandidateTarget>],
) -> Option<QuotaSummary> {
    match discover_quota_outcome_from(sources).await {
        DiscoveryOutcome::Found(summary) => Some(summary),
        DiscoveryOutcome::CsrfAuthRequired { .. } | DiscoveryOutcome::NotFound => None,
    }
}

/// Candidate targets from the environment (`ANTIGRAVITY_LS_ADDRESS` or `ANTIGRAVITY_LS_PORT`).
fn targets_from_env() -> Vec<CandidateTarget> {
    let token = std::env::var("ANTIGRAVITY_CSRF_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty());
    let mut targets = Vec::new();

    if let Ok(addr) = std::env::var("ANTIGRAVITY_LS_ADDRESS") {
        if let Some(port) = parse_port_from_address(&addr) {
            targets.push(CandidateTarget {
                port,
                csrf_token: token.clone().into(),
                https: false,
            });
        }
    }

    if let Ok(port_str) = std::env::var("ANTIGRAVITY_LS_PORT") {
        if let Ok(port) = port_str.trim().parse::<u16>() {
            if port != 0 && !targets.iter().any(|t| t.port == port) {
                targets.push(CandidateTarget {
                    port,
                    csrf_token: token.clone().into(),
                    https: false,
                });
            }
        }
    }

    targets
}

fn sync_successful_env_target(target: &CandidateTarget) {
    let TargetCsrfToken::Token(token) = &target.csrf_token else {
        return;
    };
    if token.trim().is_empty() {
        return;
    }
    let address = std::env::var("ANTIGRAVITY_LS_ADDRESS")
        .ok()
        .filter(|address| parse_port_from_address(address) == Some(target.port))
        .unwrap_or_else(|| format!("localhost:{}", target.port));
    sync_active_session_file(token, &address);
}

/// Candidate targets from a recorded session environment file (`active_session.env`).
fn targets_from_session() -> Vec<CandidateTarget> {
    let Some(session) = active_session() else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    if let Some(port) = session.port {
        targets.push(CandidateTarget {
            port,
            csrf_token: session.csrf_token.into(),
            https: false,
        });
    }
    targets
}

/// Parse a port number from an address string such as `localhost:45015`, `127.0.0.1:45015`,
/// `[::1]:45015`, `:45015`, or `45015`.
fn parse_port_from_address(addr: &str) -> Option<u16> {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if let Some((_, port_str)) = trimmed.rsplit_once(':') {
        port_str.trim_matches(|c: char| !c.is_ascii_digit())
    } else {
        trimmed
    };
    candidate.parse::<u16>().ok().filter(|&p| p != 0)
}

/// Candidate targets from the CLI log (`cli.log`), pairing each logged port with
/// `ANTIGRAVITY_CSRF_TOKEN` if present in the environment or active session file,
/// alongside an unauthenticated probe for language server variants that do not enforce CSRF tokens.
fn targets_from_cli_log() -> Vec<CandidateTarget> {
    let token = resolve_csrf_token(None);
    let mut targets = Vec::new();
    for port in ports_from_cli_log() {
        if let Some(ref token) = token {
            targets.push(CandidateTarget {
                port,
                csrf_token: TargetCsrfToken::Token(token.clone()),
                https: false,
            });
        }
        targets.push(CandidateTarget {
            port,
            csrf_token: TargetCsrfToken::Unauthenticated,
            https: false,
        });
    }
    targets
}

/// Candidate targets of IDE language servers found by scanning processes.
fn detected_targets() -> Vec<CandidateTarget> {
    crate::antigravity::detect_antigravity_connections()
        .map(|connections| connections.into_iter().map(target_for_connection).collect())
        .unwrap_or_default()
}

/// Detection already probed this connection's port, so the transport it
/// answered on is reused for the quota request.
fn target_for_connection(connection: crate::antigravity::AntigravityConnection) -> CandidateTarget {
    CandidateTarget {
        port: connection.port,
        https: crate::antigravity::cached_rpc_transport(connection.pid, connection.port)
            == Some(crate::antigravity::RpcTransport::Https),
        csrf_token: TargetCsrfToken::Token(connection.csrf_token),
    }
}

#[cfg(test)]
fn detected_ports() -> Vec<u16> {
    detected_targets()
        .into_iter()
        .map(|target| target.port)
        .collect()
}

/// Ask every candidate at once and keep the best answer.
///
/// Asking in sequence made each candidate wait out the one before it, which is
/// what forced a budget short enough to be paid several times over. Sent
/// together, a candidate that stalls costs the others nothing, so
/// [`DISCOVERY_ROUND_TIMEOUT`] -- computed here, when this round starts, never
/// inherited from a round that already ran -- is the only bound left. Losing
/// requests are cancelled when the set is dropped.
///
/// "Best" is by position rather than by who finishes first: `targets` arrives
/// newest first and the newest is the one the log calls current. The round
/// returns the moment nothing better can still arrive, and until then waits
/// for a better-ranked candidate exactly as long as it waits for any --
/// [`DISCOVERY_ROUND_TIMEOUT`] says why that is one bound and not two.
///
/// An empty `targets` returns before building anything, which is what keeps a
/// machine with no Antigravity from paying for a client it has nothing to
/// send to.
async fn race_for_quota_outcome(targets: Vec<CandidateTarget>) -> RoundOutcome {
    race_for_quota_outcome_with(targets, DISCOVERY_ROUND_TIMEOUT, &quota_client).await
}

/// [`race_for_quota_outcome`] with the round budget and the client build handed in.
///
/// Separate so a test can observe two things from its own call.
///
/// The builds the call causes: whether an empty round builds a client has no
/// other observable -- the regression it guards was a client built before
/// discovery knew whether it had anywhere to send, and the only symptom was
/// time. A count kept inside `quota_client` instead is fed by every round in
/// the process, on every thread, and puts a `#[cfg(test)]` hook in shipped
/// code.
///
/// How long the round waits for a better-ranked candidate, which is the whole
/// of `round`. Proving that takes a fixture that answers seconds late, and
/// under the production budget that answer landed 2s short of the round's own
/// deadline, on a machine whose load is the premise of this module: the
/// margin was a question of scheduling, not of the code. A budget in the tens
/// of seconds makes the deadline a stall guard again.
///
/// `build_client` is given `round` so the client's per-request timeout -- the
/// backstop for a `probe_rpc` awaited outside a round -- cannot undercut it.
#[cfg(test)]
async fn race_for_quota_with(
    targets: Vec<CandidateTarget>,
    round: Duration,
    build_client: &dyn Fn(Duration) -> Result<reqwest::Client>,
) -> Option<QuotaSummary> {
    match race_for_quota_outcome_with(targets, round, build_client).await {
        RoundOutcome::Found(_, summary) => Some(summary),
        RoundOutcome::CsrfAuthRequired { .. } | RoundOutcome::None => None,
    }
}

async fn race_for_quota_outcome_with(
    targets: Vec<CandidateTarget>,
    round: Duration,
    build_client: &dyn Fn(Duration) -> Result<reqwest::Client>,
) -> RoundOutcome {
    if targets.is_empty() {
        return RoundOutcome::None;
    }

    let Ok(client) = build_client(round) else {
        return RoundOutcome::None;
    };
    let deadline = tokio::time::Instant::now() + round;
    let mut settled = vec![false; targets.len()];
    let mut requests = tokio::task::JoinSet::new();
    for (rank, target) in targets.into_iter().enumerate() {
        let client = client.clone();
        requests.spawn(async move {
            let outcome = probe_target(client, &target).await;
            (rank, target, outcome)
        });
    }

    let mut best: Option<(usize, CandidateTarget, QuotaSummary)> = None;
    let mut best_auth_required: Option<(usize, u16)> = None;

    while let Ok(Some(joined)) = tokio::time::timeout_at(deadline, requests.join_next()).await {
        // A `JoinError` carries no rank, so a panicked request is never
        // marked settled. If it outranked the best answer, the early break
        // below can no longer fire, and the round ends at the earlier of two
        // points: `join_next` draining the set and yielding `None` once every
        // surviving request has finished, or `timeout_at` returning `Err` at
        // the deadline -- which is what happens when a lower-ranked survivor
        // has accepted the connection and gone quiet. `probe_rpc` handles
        // every failure internally, so this is the unreachable arm rather than
        // the failure path.
        let Ok((rank, target, outcome)) = joined else {
            continue;
        };
        settled[rank] = true;
        match outcome {
            RpcOutcome::Summary(summary) => {
                if best.as_ref().is_none_or(|(kept, _, _)| rank < *kept) {
                    best = Some((rank, target, summary));
                }
            }
            RpcOutcome::CsrfAuthRequired => {
                if best_auth_required
                    .as_ref()
                    .is_none_or(|(kept, _)| rank < *kept)
                {
                    best_auth_required = Some((rank, target.port));
                }
            }
            RpcOutcome::Unavailable => {}
        }
        let Some((kept, _, _)) = best.as_ref() else {
            continue;
        };
        if settled[..*kept].iter().all(|done| *done) {
            break;
        }
    }

    if let Some((_, target, summary)) = best {
        RoundOutcome::Found(target, summary)
    } else if let Some((_, port)) = best_auth_required {
        RoundOutcome::CsrfAuthRequired { port }
    } else {
        RoundOutcome::None
    }
}

fn cli_log_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("ANTIGRAVITY_APP_DATA_DIR") {
        let path = PathBuf::from(dir).join("cli.log");
        if path.exists() {
            return Some(path);
        }
    }
    if let Some(home) = tokscale_core::paths::home_dir() {
        let path = home.join(".gemini").join("antigravity-cli").join("cli.log");
        if path.exists() {
            return Some(path);
        }
    }
    Some(
        tokscale_core::paths::home_dir()?
            .join(".gemini")
            .join("antigravity-cli")
            .join("cli.log"),
    )
}

/// Bytes of `cli.log`'s end read when looking for logged ports.
///
/// The log is appended across every CLI run and nothing rotates it, so reading
/// it whole grows without bound on a long-lived install. For an append-style
/// log the most recent entries matter here -- the tail is where the current
/// port is -- so reading the end is both bounded and the answer this function
/// actually wants.
const CLI_LOG_TAIL_BYTES: u64 = 256 * 1024;

/// Bytes of `cli.log`'s start read when looking for logged ports.
///
/// Current `antigravity-cli` (`agy`) gives each session its own log file and
/// symlinks `cli.log` to the newest one, and the server's listening port is
/// logged once, within the first few lines (#1326). A busy session outgrows
/// [`CLI_LOG_TAIL_BYTES`] without the port ever moving, and a tail-only read
/// then misses it entirely, so the head is read as a second window. The two
/// windows are complementary: the head carries a per-session log's startup
/// lines, the tail carries an append-style log's newest lines.
const CLI_LOG_HEAD_BYTES: u64 = 64 * 1024;

/// Read the last `max_bytes` of a file, or the whole file when it is smaller.
///
/// The leading partial line the offset can land in is dropped by the caller's
/// line parse, which requires a whole `listening on random port at NNNN` match.
fn read_tail(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > max_bytes {
        file.seek(SeekFrom::Start(len - max_bytes)).ok()?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    // Lossy because the tail offset can split a multi-byte character, and a
    // replacement char in a line this parse ignores costs nothing.
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Read the first `max_bytes` of a file, or the whole file when it is smaller.
///
/// The trailing line the cap can cut in half is handled the same way
/// [`read_tail`]'s leading partial line is: the port parse requires a whole
/// `listening on random port at NNNN for HTTP` match, and a candidate that
/// fails the probe is dropped in microseconds.
fn read_head(path: &Path, max_bytes: u64) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes).ok()?;
    // Lossy for symmetry with `read_tail`; the parse ignores what it mangles.
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Ports the CLI logged, most recent first.
///
/// Append-style logs state the current port last, per-session logs state
/// theirs once at the top (#1326), so candidates from the tail window come
/// first and the head window's follow -- each window's entries reversed to
/// newest-first. A port number seen in both windows (any log smaller than
/// both ceilings) is kept once.
fn ports_from_cli_log() -> Vec<u16> {
    let Some(path) = cli_log_path() else {
        return Vec::new();
    };
    let mut ports: Vec<u16> = Vec::new();
    for text in [
        read_tail(&path, CLI_LOG_TAIL_BYTES),
        read_head(&path, CLI_LOG_HEAD_BYTES),
    ]
    .into_iter()
    .flatten()
    {
        for port in parse_logged_ports(&text).into_iter().rev() {
            if !ports.contains(&port) {
                ports.push(port);
            }
        }
    }
    ports.truncate(4);
    ports
}

fn parse_logged_ports(text: &str) -> Vec<u16> {
    const MARKER: &str = "listening on random port at ";
    text.lines()
        .filter(|line| line.contains("for HTTP") && !line.contains("for HTTPS"))
        .filter_map(|line| {
            let rest = &line[line.find(MARKER)? + MARKER.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u16>().ok().filter(|p| *p != 0)
        })
        .collect()
}

// ── Direct Code Assist fallback ──

/// Google's Code Assist service, which `agy` itself calls.
const CODE_ASSIST_URL: &str = "https://cloudcode-pa.googleapis.com/v1internal";

/// The Code Assist host that meters a Google-account sign-in. The summary is
/// read only from here: the other host's numbers for such an account can be
/// wrong, and a wrong "spent" reading is worse than none.
const DAILY_CODE_ASSIST_URL: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal";

/// The Antigravity desktop version the `User-Agent` names. Google sends the
/// "Gemini Models" group only to the desktop app's version, not to the CLI's.
const ANTIGRAVITY_DESKTOP_VERSION: &str = "2.31.0";

/// Bound on each Code Assist call, response body included.
const DIRECT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The file `agy` keeps its Google sign-in in, inside its app data folder, on
/// platforms where it does not use a system credential store (Linux without a
/// Secret Service, WSL).
const TOKEN_FILE: &str = "antigravity-oauth-token";

/// A token this close to expiry is treated as expired, so it cannot lapse
/// between the check and the second call.
const TOKEN_EXPIRY_MARGIN_SECS: i64 = 60;

/// No `Debug`, so the access token cannot reach a log through a `{:?}`.
#[derive(Deserialize)]
struct SavedSignIn {
    token: SavedToken,
}

#[derive(Deserialize)]
struct SavedToken {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expiry: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LoadCodeAssistResponse {
    #[serde(rename = "cloudaicompanionProject", default)]
    project: Option<String>,
}

/// The quota from Code Assist itself, for when no language server answered.
///
/// Uses the access token `agy` saved and never refreshes it: tokscale does not
/// hold the CLI's client secret. No usable token leaves this fallback
/// unavailable; a failed request or an empty summary is an error.
async fn direct_quota() -> Result<Option<QuotaSummary>> {
    let Some(access_token) = saved_access_token() else {
        return Ok(None);
    };
    let summary = fetch_direct_quota(CODE_ASSIST_URL, DAILY_CODE_ASSIST_URL, &access_token)
        .await
        .context("Code Assist did not return Antigravity quota")?;
    if summary.groups.is_empty() {
        anyhow::bail!("Code Assist returned no Antigravity quota groups");
    }
    Ok(Some(summary))
}

/// `loadCodeAssist` on `load_base` for the account's project, then
/// `retrieveUserQuotaSummary` for that project on `quota_base`.
///
/// The two bases are parameters only so a test can point them at a loopback
/// server; production always passes the Google hosts above.
async fn fetch_direct_quota(
    load_base: &str,
    quota_base: &str,
    access_token: &str,
) -> Result<QuotaSummary> {
    let client = tokscale_core::http::client_builder()
        .timeout(DIRECT_REQUEST_TIMEOUT)
        .build()?;
    let load: LoadCodeAssistResponse = post_code_assist(
        &client,
        &format!("{load_base}:loadCodeAssist"),
        access_token,
        serde_json::json!({}),
    )
    .await?;
    let project = load
        .project
        .filter(|project| !project.trim().is_empty())
        .context("loadCodeAssist named no project for this account")?;
    post_code_assist(
        &client,
        &format!("{quota_base}:retrieveUserQuotaSummary"),
        access_token,
        serde_json::json!({ "project": project }),
    )
    .await
}

async fn post_code_assist<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    access_token: &str,
    body: serde_json::Value,
) -> Result<T> {
    let response = client
        .post(url)
        .bearer_auth(access_token)
        .header(reqwest::header::USER_AGENT, antigravity_user_agent())
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    let body =
        crate::antigravity::read_reqwest_response_with_cap(response, MAX_QUOTA_BODY_BYTES).await?;
    Ok(serde_json::from_str(&body)?)
}

/// `antigravity/<version> <goos>/<goarch>`, in Go's platform names, the way
/// the desktop app sends it (for example `antigravity/2.31.0 darwin/arm64`).
fn antigravity_user_agent() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    };
    format!("antigravity/{ANTIGRAVITY_DESKTOP_VERSION} {os}/{arch}")
}

/// An explicit app data directory selects a profile. Never fall back to a
/// different profile if that directory has no usable sign-in. Without an
/// override, use the default token file if present, or the macOS Keychain
/// when there is no token file.
fn saved_access_token() -> Option<String> {
    let now = chrono::Utc::now();
    if let Some(dir) = std::env::var_os("ANTIGRAVITY_APP_DATA_DIR") {
        if dir.is_empty() {
            return None;
        }
        let saved = std::fs::read_to_string(PathBuf::from(dir).join(TOKEN_FILE)).ok()?;
        return usable_access_token(&saved, now);
    }

    if let Some(home) = tokscale_core::paths::home_dir() {
        let path = home
            .join(".gemini")
            .join("antigravity-cli")
            .join(TOKEN_FILE);
        match std::fs::read_to_string(path) {
            Ok(saved) => return usable_access_token(&saved, now),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    usable_access_token(&keychain_sign_in()?, now)
}

#[cfg(target_os = "macos")]
fn keychain_sign_in() -> Option<String> {
    use super::helpers::{keychain_lookup_macos, KeychainLookup};

    match keychain_lookup_macos("gemini", Some("antigravity")) {
        KeychainLookup::Found(raw) => decode_go_keyring(&raw),
        KeychainLookup::Missing | KeychainLookup::Unreadable { .. } => None,
    }
}

#[cfg(not(target_os = "macos"))]
fn keychain_sign_in() -> Option<String> {
    None
}

/// `go-keyring` stores a value as `go-keyring-base64:<base64>` on macOS.
#[cfg(any(target_os = "macos", test))]
fn decode_go_keyring(raw: &str) -> Option<String> {
    use base64::Engine;
    match raw.strip_prefix("go-keyring-base64:") {
        Some(encoded) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .ok()?;
            String::from_utf8(bytes).ok()
        }
        None => Some(raw.to_string()),
    }
}

/// The access token in a saved sign-in (`{"token":{"access_token","expiry"}}`),
/// or `None` when it is missing, has no expiry, or expires within
/// [`TOKEN_EXPIRY_MARGIN_SECS`] of `now`.
fn usable_access_token(saved: &str, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
    let token = serde_json::from_str::<SavedSignIn>(saved).ok()?.token;
    let expiry = chrono::DateTime::parse_from_rfc3339(token.expiry.as_deref()?.trim()).ok()?;
    let fresh = expiry > now + chrono::Duration::seconds(TOKEN_EXPIRY_MARGIN_SECS);
    (fresh && !token.access_token.trim().is_empty()).then_some(token.access_token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::usage::test_server::{spawn_server, Seen};
    use crate::commands::usage::{usage_providers, Fetch};
    use serial_test::serial;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    /// RAII restore of the process-global home redirect, mirroring the copy in
    /// `super::copilot`'s tests (`tokscale_core::paths::test_env::EnvGuard` is
    /// `pub(crate)` to the core crate and cannot be imported here). Restoring
    /// on `Drop` rather than at the end of the body matters because a failing
    /// assertion panics first, and the next test would then resolve `HOME` to
    /// a deleted `TempDir`.
    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvGuard {
        fn capture(keys: &[&'static str]) -> Self {
            let captured = keys
                .iter()
                .map(|key| {
                    let prev = std::env::var_os(key);
                    unsafe { std::env::remove_var(key) };
                    (*key, prev)
                })
                .collect();
            Self(captured)
        }

        fn set(&mut self, key: &str, value: impl AsRef<std::ffi::OsStr>) {
            unsafe { std::env::set_var(key, value) };
        }

        fn remove(&mut self, key: &str) {
            unsafe { std::env::remove_var(key) };
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, previous) in self.0.drain(..) {
                unsafe {
                    match previous {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    /// `dirs::home_dir()` falls back to `USERPROFILE` whenever the `HOME`
    /// override is rejected, so both have to point at the fixture or the
    /// Windows leg reads the runner's real `cli.log`. `ANTIGRAVITY_LS_ADDRESS`
    /// and `ANTIGRAVITY_LS_PORT` are also captured to prevent tests from
    /// talking to a real background `agy` instance.
    const HOME_ENV_KEYS: [&str; 7] = [
        "HOME",
        "USERPROFILE",
        "ANTIGRAVITY_LS_ADDRESS",
        "ANTIGRAVITY_LS_PORT",
        "ANTIGRAVITY_CSRF_TOKEN",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_SESSION_FILE",
    ];

    /// Restrict `PATH` to the standard system directories for the guard's
    /// lifetime, so a test that reaches `has_credentials` or `fetch_all` cannot
    /// resolve and run a real `agy`, which would query Google's quota service
    /// from a developer machine. `PATH` is process-wide and other tests run
    /// stub scripts concurrently, so the tools they use (`cat`, `sleep`) must
    /// stay reachable.
    fn without_agy_on_path() -> EnvGuard {
        let system_dirs = if cfg!(windows) {
            "C:\\Windows\\System32"
        } else {
            "/usr/bin:/bin"
        };
        let mut env = EnvGuard::capture(&["PATH"]);
        env.set("PATH", system_dirs);
        assert_eq!(
            agy_executable(),
            None,
            "no agy may be resolved in this test"
        );
        env
    }

    /// One quota group, named distinctly enough that a real language server
    /// running on the machine under test cannot be mistaken for the fixture.
    const FIXTURE_QUOTA: &str = r#"{"response":{"groups":[{"displayName":"Fixture Models","buckets":[{"displayName":"Weekly Limit Remaining","window":"weekly","remainingFraction":0.25}]}]}}"#;

    async fn no_direct_quota() -> Result<Option<QuotaSummary>> {
        panic!("Code Assist must not run when a local source has precedence")
    }

    #[tokio::test]
    async fn a_running_server_without_quota_does_not_trigger_code_assist() {
        let signed_out = quota_with_discovery_fallback(
            DiscoveryOutcome::Found(QuotaSummary { groups: vec![] }),
            None,
            no_direct_quota(),
        )
        .await
        .unwrap();
        assert!(signed_out.groups.is_empty());

        let csrf = quota_with_discovery_fallback(
            DiscoveryOutcome::CsrfAuthRequired { port: 1234 },
            None,
            no_direct_quota(),
        )
        .await
        .unwrap_err();
        assert!(csrf.to_string().contains("Set ANTIGRAVITY_CSRF_TOKEN"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn code_assist_is_used_if_no_rpc_answers_and_agy_fails() {
        let directory = TempDir::new().unwrap();
        let agy = stub_agy(&directory, "exit 3");
        for agy in [None, Some(agy.as_path())] {
            let summary = quota_with_discovery_fallback(DiscoveryOutcome::NotFound, agy, async {
                Ok(Some(serde_json::from_str::<QuotaSummary>(DIRECT_SUMMARY)?))
            })
            .await
            .unwrap();
            assert_eq!(summary.groups[0].display_name, "Gemini Models");
        }
    }

    #[tokio::test]
    async fn rpc_quota_takes_precedence_over_agy() {
        let rpc: QuotaSummaryEnvelope = serde_json::from_str(FIXTURE_QUOTA).unwrap();
        let agy = TempDir::new().unwrap().path().join("missing-agy");
        let summary = quota_with_discovery_fallback(
            DiscoveryOutcome::Found(rpc.response),
            Some(&agy),
            no_direct_quota(),
        )
        .await
        .unwrap();
        assert_eq!(summary.groups[0].display_name, "Fixture Models");
    }

    /// A loopback listener that records whether each connection opened with a
    /// TLS ClientHello (0x16) or with plaintext, then closes it.
    fn first_byte_counter() -> (
        u16,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (plaintext, tls) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (plaintext_seen, tls_seen) = (Arc::clone(&plaintext), Arc::clone(&tls));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut first = [0_u8; 1];
                match std::io::Read::read(&mut stream, &mut first) {
                    Ok(1) if first[0] == 0x16 => tls_seen.fetch_add(1, Ordering::SeqCst),
                    Ok(1) => plaintext_seen.fetch_add(1, Ordering::SeqCst),
                    _ => 0,
                };
            }
        });
        (port, plaintext, tls)
    }

    #[tokio::test]
    async fn quota_request_uses_tls_on_a_detected_port_known_to_speak_tls() {
        use std::sync::atomic::Ordering;
        let (port, plaintext, tls) = first_byte_counter();
        let pid = 4_000_000_000;
        crate::antigravity::remember_rpc_transport(
            pid,
            port,
            crate::antigravity::RpcTransport::Https,
        );
        let target = target_for_connection(crate::antigravity::AntigravityConnection {
            pid,
            port,
            csrf_token: "abcdef0123456789abcdef0123456789".to_string(),
            fingerprint: format!("pid:{pid}:port:{port}"),
        });

        // No TLS server stands behind the counter, so the request fails;
        // what matters is which transport it was sent on.
        let answer = race_for_quota_with(vec![target], Duration::from_secs(2), &quota_client).await;
        assert!(answer.is_none());
        assert_eq!(
            tls.load(Ordering::SeqCst),
            1,
            "the quota request must use TLS"
        );
        assert_eq!(
            plaintext.load(Ordering::SeqCst),
            0,
            "a port known to speak TLS must not be sent plaintext"
        );
    }

    #[cfg(unix)]
    fn stub_agy(directory: &TempDir, script: &str) -> PathBuf {
        stub_executable(directory, "agy", script)
    }

    #[cfg(unix)]
    fn stub_executable(directory: &TempDir, name: &str, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn agy_executable_skips_non_executable_path_entries() {
        use std::os::unix::fs::PermissionsExt;

        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        let non_executable = stub_agy(&first, "exit 0");
        std::fs::set_permissions(&non_executable, std::fs::Permissions::from_mode(0o600)).unwrap();
        let executable = stub_agy(&second, "exit 0");

        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(agy_executable_in(&path), Some(executable));
        let path = std::env::join_paths([first.path()]).unwrap();
        assert_eq!(agy_executable_in(&path), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_quota_fallback_preserves_fraction_and_reset() {
        let directory = TempDir::new().unwrap();
        let agy = stub_agy(
            &directory,
            r#"
test "$*" = "-p /usage --output-format json --log-file /dev/null" || exit 2
cat <<'JSON'
{
  "status": "SUCCESS",
  "response": "Gemini Models\tFive Hour Limit Remaining\t100%",
  "command": {
    "name": "usage",
    "data": {"groups": [
      {"name": "Gemini Models", "buckets": [
        {"name": "Five Hour Limit Remaining", "window": "5h",
         "remaining_fraction": 0.9961, "reset_time": "2026-11-01T12:00:00Z"}
      ]},
      {"name": "Claude and GPT models", "buckets": [
        {"name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 1}
      ]}
    ]}
  }
}
JSON"#,
        );
        let summary = quota_with_discovery_fallback(
            DiscoveryOutcome::NotFound,
            Some(&agy),
            no_direct_quota(),
        )
        .await
        .unwrap();
        let outputs: Vec<_> = summary.groups.into_iter().map(output_for_group).collect();
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].display_name(), "Antigravity (Gemini Models)");
        let metric = &outputs[0].metrics[0];
        assert_eq!(metric.label, "5h");
        assert!((metric.remaining_percent - 99.61).abs() < 1e-6);
        assert_eq!(metric.remaining_label.as_deref(), Some("99.6% left"));
        assert_eq!(metric.resets_at.as_deref(), Some("2026-11-01T12:00:00Z"));
        let full = &outputs[1].metrics[0];
        assert_eq!(full.remaining_percent, 100.0);
        // The widest label still fits the light-mode column untruncated.
        assert_eq!(full.remaining_label.as_deref(), Some("100.0% left"));
        assert!(
            full.remaining_label.as_ref().unwrap().len()
                <= crate::commands::usage::METRIC_REMAINING_WIDTH
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_quota_rejects_failed_or_unstructured_output() {
        let directory = TempDir::new().unwrap();
        let agy = stub_agy(&directory, "exit 3");
        let error = fetch_cli_quota(&agy, AGY_QUOTA_TIMEOUT).await.unwrap_err();
        assert!(error.to_string().contains("agy quota command failed"));

        let agy = stub_agy(&directory, "printf 'Weekly Limit Remaining 100%%'");
        let error = fetch_cli_quota(&agy, AGY_QUOTA_TIMEOUT).await.unwrap_err();
        assert_eq!(error.to_string(), "could not parse agy quota JSON");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_agy_quota_probe_is_not_retried_until_the_interval_passes() {
        let directory = TempDir::new().unwrap();
        let runs = directory.path().join("runs");
        let agy = stub_agy(
            &directory,
            &format!("echo run >> '{}'\nexit 3", runs.display()),
        );
        let run_count = || {
            std::fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count()
        };

        for _ in 0..3 {
            let error =
                quota_with_discovery_fallback(DiscoveryOutcome::NotFound, Some(&agy), async {
                    Ok(None)
                })
                .await
                .unwrap_err();
            assert!(error.to_string().contains("agy quota command failed"));
        }
        assert_eq!(
            run_count(),
            1,
            "a refresh inside the interval must not spawn agy"
        );

        let expired = std::time::Instant::now()
            .checked_sub(AGY_RETRY_INTERVAL + Duration::from_secs(1))
            .unwrap();
        agy_failures()
            .lock()
            .unwrap()
            .get_mut(&agy)
            .expect("the failure is recorded for this agy")
            .0 = expired;
        let _ = quota_with_discovery_fallback(DiscoveryOutcome::NotFound, Some(&agy), async {
            Ok(None)
        })
        .await
        .unwrap_err();
        assert_eq!(
            run_count(),
            2,
            "agy is asked again once the interval has passed"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_quota_times_out() {
        let directory = TempDir::new().unwrap();
        let agy = stub_agy(&directory, "exec sleep 60");
        let error = fetch_cli_quota(&agy, Duration::from_millis(100))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "agy quota command timed out");
    }

    /// Point the home-rooted `cli.log` lookup at a fixture naming `probe_order`.
    ///
    /// Written back to front: the log is appended across runs, so
    /// [`ports_from_cli_log`] treats the *last* entry as the current port and
    /// reverses what it parsed. A call site that wants a port tried last has to
    /// put it first in the file, which is worth hiding here.
    fn redirect_home_to_logged_ports(env: &mut EnvGuard, home: &TempDir, probe_order: &[u16]) {
        let log_dir = home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&log_dir).unwrap();
        let log: String = probe_order
            .iter()
            .rev()
            .map(|port| {
                format!(
                    "I0827 15:07:44 server.go:607] Language server listening on random port at {port} for HTTP\n"
                )
            })
            .collect();
        std::fs::write(log_dir.join("cli.log"), log).unwrap();
        for key in ["HOME", "USERPROFILE"] {
            env.set(key, home.path());
        }
        env.set("ANTIGRAVITY_APP_DATA_DIR", &log_dir);
        env.remove("ANTIGRAVITY_LS_ADDRESS");
        env.remove("ANTIGRAVITY_LS_PORT");
    }

    /// A listener that accepts and then says nothing.
    ///
    /// The case the old per-candidate budget existed for, and the only one
    /// that can hold a round to `DISCOVERY_ROUND_TIMEOUT`: a port with nothing
    /// behind it refuses the connection outright and fails in microseconds.
    fn spawn_black_hole() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind black hole");
        let port = listener.local_addr().expect("black hole addr").port();
        std::thread::spawn(move || {
            // The streams are held rather than dropped: dropping one sends a
            // FIN, which lets the client fail fast -- the opposite of what this
            // fixture is for.
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                held.push(stream);
            }
        });
        port
    }

    fn port_of(base_url: &str) -> u16 {
        base_url
            .rsplit(':')
            .next()
            .and_then(|port| port.parse().ok())
            .expect("the test server reports a port")
    }

    /// The round budget for a test that is not about the deadline.
    ///
    /// Long enough that only a fixture which never answers reaches it, so a
    /// round run under it can be held by a fixture for seconds without the
    /// test's pass margin becoming a question of scheduling. What it bounds is
    /// a hang; what it never bounds is how slow this machine is allowed to be.
    const ROUND_STALL_GUARD: Duration = Duration::from_secs(30);

    /// Two healthy servers whose answers land in a known order.
    ///
    /// The older one answers at once. The newer one does not answer until the
    /// older has been *asked*, and then waits `newer_delay` more -- a
    /// handshake rather than a delay race, so "the older answered first"
    /// holds however loaded the machine is, and the delay is a floor on how
    /// late the newer answer is: load can only push it later. The older's
    /// group is named `Stale Server` so a round that settled for it says so in
    /// the failure. Returned as (older, newer, requests seen by the newer).
    fn spawn_ordered_pair(newer_delay: Duration) -> (String, String, Arc<Mutex<Vec<Seen>>>) {
        const OLDER_QUOTA: &str =
            r#"{"response":{"groups":[{"displayName":"Stale Server","buckets":[]}]}}"#;

        let (asked_older, older_was_asked) = std::sync::mpsc::channel::<()>();
        let (older_base, _older_seen) = spawn_server(move |_path, _calls| {
            let _ = asked_older.send(());
            (200, OLDER_QUOTA.to_string())
        });
        let (newer_base, newer_seen) = spawn_server(move |_path, _calls| {
            // A stall guard, not a budget: it only fires if the older server
            // was never reached, in which case the test has nothing to say and
            // should fail rather than hang.
            let _ = older_was_asked.recv_timeout(ROUND_STALL_GUARD);
            std::thread::sleep(newer_delay);
            (200, FIXTURE_QUOTA.to_string())
        });
        (older_base, newer_base, newer_seen)
    }

    /// The Antigravity entry of the real provider registry.
    ///
    /// Taken from the registry rather than hand-assembled because the gate
    /// under test *is* that tuple's `has`: a provider it rejects never reaches
    /// a fetch. Driving `fetch_all_report_with_codex` instead would fan out to
    /// every other provider and read the developer's real credentials, so these
    /// tests stop at the one entry.
    fn registered_antigravity_provider() -> (fn() -> bool, Fetch) {
        let (_, _, has_credentials, fetch) = usage_providers(Fetch::Multi(fetch_all))
            .into_iter()
            .find(|(_, provider, _, _)| *provider == PROVIDER)
            .expect("Antigravity is a registered usage provider");
        (has_credentials, fetch)
    }

    /// What a failed availability assertion needs in order to be actionable.
    ///
    /// The gate is one `bool` and the ways it reaches `false` are far apart:
    /// the home redirect was lost, the log was not parsed, the request never
    /// went out, or it went out and was abandoned at the round deadline. A
    /// bare `assert!` separates none of them, so a CI failure here arrived
    /// with nothing to act on. `requests` is the sharpest of these -- zero
    /// means discovery never found the port, one means it asked and did not
    /// like the answer.
    fn discovery_state(started: std::time::Instant, seen: &Arc<Mutex<Vec<Seen>>>) -> String {
        let log = cli_log_path();
        format!(
            "elapsed={:?} home={:?} log={:?} log_exists={:?} parsed_ports={:?} requests={:?}",
            started.elapsed(),
            std::env::var_os("HOME"),
            log,
            log.as_ref().map(|path| path.exists()),
            ports_from_cli_log(),
            seen.lock().map(|seen| seen.len()),
        )
    }

    /// Regression for #1280.
    ///
    /// Antigravity only reaches the report if `has_credentials` says so, and
    /// that gate ran a whole quota request under a 400ms budget. A language
    /// server that answers slower than that -- which a loaded machine does
    /// routinely -- was filtered out of the provider list before any fetch
    /// ran, so no budget handed to `fetch_all` could have rescued it.
    ///
    /// The request count is the other half of the fix: discovery validates a
    /// port by asking it for quota, and `fetch_all` used to discard that answer
    /// and ask again.
    ///
    /// Two bounds are in play, not one. The fixture's delay is a floor on how
    /// slow the server is, and load can only push the answer later -- later is
    /// what the assertion wants. But `DISCOVERY_ROUND_TIMEOUT` is production
    /// code on this path and is a ceiling the test has to stay under, and the
    /// delay already spends a fifth of it before anything else happens. The
    /// diagnostics on the assertion exist so a failure says which of the two
    /// was hit.
    #[test]
    #[serial]
    fn a_language_server_slower_than_the_old_probe_budget_still_reports() {
        // Past the old 400ms budget by enough that scheduling noise cannot
        // close the gap, and a fifth of DISCOVERY_ROUND_TIMEOUT.
        const SERVER_DELAY: Duration = Duration::from_secs(1);

        let (base, seen) = spawn_server(|_path, _calls| {
            std::thread::sleep(SERVER_DELAY);
            (200, FIXTURE_QUOTA.to_string())
        });

        let home = TempDir::new().unwrap();
        let _path = without_agy_on_path();
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        redirect_home_to_logged_ports(&mut env, &home, &[port_of(&base)]);

        let (_, fetch) = registered_antigravity_provider();
        let started = std::time::Instant::now();
        assert!(
            has_rpc_quota(),
            "a language server answering in {SERVER_DELAY:?} must not be filtered out of \
             the report -- {}",
            discovery_state(started, &seen)
        );

        let started = std::time::Instant::now();
        let outputs = fetch.call().unwrap_or_else(|error| {
            panic!(
                "the provider the gate admitted must also fetch: {error} -- {}",
                discovery_state(started, &seen)
            )
        });
        assert_eq!(outputs.len(), 1, "one output per quota group");
        assert_eq!(outputs[0].provider, PROVIDER);
        assert_eq!(
            outputs[0].account.as_ref().unwrap().label.as_deref(),
            Some("Fixture Models"),
            "the row must come from the fixture, not from a language server \
             that happens to be running on this machine"
        );
        assert_eq!(outputs[0].metrics.len(), 1);
        assert!((outputs[0].metrics[0].used_percent - 75.0).abs() < 1e-6);

        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "one request for the availability gate and one for the fetch: the \
             fetch must reuse the summary discovery already validated"
        );
    }

    /// A candidate that accepts and then goes quiet must not decide the outcome
    /// for the candidates behind it.
    ///
    /// This is what makes one round deadline affordable where a budget per
    /// candidate was not: the requests are in flight together, so a stalled
    /// port costs a healthy one nothing. Asked in sequence under the same
    /// deadline, the two black holes would hold all of it and the language
    /// server listed behind them would never be reached.
    ///
    /// The server is ranked last on purpose, so each call also pays the whole
    /// `DISCOVERY_ROUND_TIMEOUT` waiting to see whether either stalled
    /// candidate -- both of which outrank it -- turns out to be merely slow.
    /// That wait is the cost of not attributing quota to a stale server, and it
    /// is what makes this test take seconds rather than milliseconds.
    #[test]
    #[serial]
    fn a_stalled_candidate_does_not_hide_the_language_server_behind_it() {
        let (base, seen) = spawn_server(|_path, _calls| (200, FIXTURE_QUOTA.to_string()));

        let home = TempDir::new().unwrap();
        let _path = without_agy_on_path();
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        redirect_home_to_logged_ports(
            &mut env,
            &home,
            &[spawn_black_hole(), spawn_black_hole(), port_of(&base)],
        );

        let (has_credentials, fetch) = registered_antigravity_provider();
        let started = std::time::Instant::now();
        assert!(
            has_credentials(),
            "a stalled candidate must not consume the round the others share -- {}",
            discovery_state(started, &seen)
        );
        let started = std::time::Instant::now();
        let outputs = fetch.call().unwrap_or_else(|error| {
            panic!(
                "the fetch must reach the same server: {error} -- {}",
                discovery_state(started, &seen)
            )
        });
        assert_eq!(
            outputs[0].account.as_ref().unwrap().label.as_deref(),
            Some("Fixture Models")
        );
    }

    /// The newest logged port wins a round it did not finish first.
    ///
    /// [`ports_from_cli_log`] orders candidates newest first on purpose: the
    /// log is appended across runs, so the last entry is the current server
    /// and an earlier one can be a stale `agy` from a restart or an account
    /// switch. Asking them together throws that ordering away if the round
    /// resolves by completion order, which is how a signed-in user drew an
    /// "Antigravity is running but not signed in" error from a signed-out
    /// leftover -- an empty group list parses perfectly well.
    ///
    /// This is the whole path under the production budget: the log parse, the
    /// newest-first ordering, the round and the fetch. [`spawn_ordered_pair`]
    /// fixes the answer order by handshake, so the only clock in play is the
    /// round's own ceiling, and the newer answer sits far inside it. How long
    /// the round keeps waiting for the newer port is a separate property with
    /// a budget of its own, proven by
    /// `a_better_ranked_candidate_is_waited_for_the_whole_round`.
    #[test]
    #[serial]
    fn the_newest_logged_port_wins_even_when_an_older_one_answers_first() {
        // Room for the older answer to land before the newer one, and no more:
        // the newer answer must still arrive well inside
        // DISCOVERY_ROUND_TIMEOUT, which on this path is a ceiling the test
        // cannot move.
        const NEWER_DELAY: Duration = Duration::from_millis(250);

        let (older_base, newer_base, newer_seen) = spawn_ordered_pair(NEWER_DELAY);

        let home = TempDir::new().unwrap();
        let _path = without_agy_on_path();
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        redirect_home_to_logged_ports(
            &mut env,
            &home,
            &[port_of(&newer_base), port_of(&older_base)],
        );

        let (has_credentials, fetch) = registered_antigravity_provider();
        let started = std::time::Instant::now();
        assert!(
            has_credentials(),
            "two healthy candidates must still clear the gate -- {}",
            discovery_state(started, &newer_seen)
        );
        let started = std::time::Instant::now();
        let outputs = fetch.call().unwrap_or_else(|error| {
            panic!(
                "the fetch must reach a server: {error} -- {}",
                discovery_state(started, &newer_seen)
            )
        });
        assert_eq!(
            outputs[0].account.as_ref().unwrap().label.as_deref(),
            Some("Fixture Models"),
            "the round must return the newest logged port, not whichever candidate \
             answered first"
        );
    }

    /// A round waits for a better-ranked candidate for the whole round, not
    /// for a grace after the first answer.
    ///
    /// [`DISCOVERY_ROUND_TIMEOUT`] exists because the current language server
    /// can take seconds on a loaded machine, and the current server is the
    /// best-ranked candidate -- the one a round holding a worse answer is
    /// waiting on. An earlier revision cut that wait at 2s from the first
    /// answer, so a current server answering in 2-5s lost to a stale sibling
    /// that answered at once, and this test reports `Stale Server` against
    /// that code.
    ///
    /// Driven at the round level, under [`ROUND_STALL_GUARD`], because the
    /// delay has to be seconds to beat the grace it guards against, and under
    /// the production budget that put the newer answer 2s from the round's
    /// deadline on a machine whose load is the premise of the whole change.
    /// Here the delay is only a floor: load can push the newer answer later,
    /// which is the direction the assertion wants, and the deadline is a
    /// stall guard 23s away. The provider-path test above covers the same
    /// ordering end to end with a delay that keeps clear of the ceiling.
    ///
    /// The delay sits past [`DISCOVERY_ROUND_TIMEOUT`] itself, not merely
    /// past the old grace. "The whole round" is only proven when the round
    /// that ran is the one this test handed in: a delay inside the production
    /// 5s passed against a round that read the production constant instead
    /// of its `round` parameter, and against any grace between the delay and
    /// 5s. Past 5s, both of those return `Stale Server` here.
    #[test]
    fn a_better_ranked_candidate_is_waited_for_the_whole_round() {
        // Past DISCOVERY_ROUND_TIMEOUT by enough that scheduling noise cannot
        // close the gap: a round that still ends at the production 5s, by a
        // grace or by ignoring its budget, has returned the stale answer
        // before the newer one can land. Checked at compile time because a
        // shorter delay would not fail this test; it would stop it proving
        // anything.
        const NEWER_DELAY: Duration = Duration::from_secs(7);
        const _: () = assert!(NEWER_DELAY.as_millis() > DISCOVERY_ROUND_TIMEOUT.as_millis());

        let (older_base, newer_base, newer_seen) = spawn_ordered_pair(NEWER_DELAY);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let summary = runtime.block_on(race_for_quota_with(
            vec![port_of(&newer_base).into(), port_of(&older_base).into()],
            ROUND_STALL_GUARD,
            &quota_client,
        ));
        let elapsed = started.elapsed();

        let summary = summary.unwrap_or_else(|| {
            panic!(
                "two healthy candidates must yield a summary (elapsed={elapsed:?}, newer \
                 requests={:?})",
                newer_seen.lock().map(|seen| seen.len())
            )
        });
        assert_eq!(
            summary.groups[0].display_name, "Fixture Models",
            "the round must keep waiting for the better-ranked candidate until it answers, \
             not settle for the worse one that answered first (elapsed={elapsed:?})"
        );
        assert!(
            elapsed >= NEWER_DELAY,
            "the newer answer cannot have arrived before its delay (elapsed={elapsed:?}); \
             the fixture no longer exercises a late better-ranked answer"
        );
    }

    /// A source that spends its whole round must not silence the next one.
    ///
    /// Discovery used to compute one deadline and hand it to both sources. A
    /// logged port that accepts and then goes quiet held it to expiry, and
    /// `tokio::time::timeout_at` on an expired deadline polls its inner future
    /// once and then the delay: the task set is dropped before any of its
    /// requests opens a socket. So the second source was enumerated, paid for
    /// and never asked -- another way for Antigravity to vanish from the
    /// report, which is the failure class this change exists to remove.
    ///
    /// The sources are fixtures because the real second source shells out to
    /// `ps`. What is under test is the sequencing, not what `ps` finds.
    #[test]
    fn a_source_that_spends_its_round_still_leaves_the_next_one_asked() {
        let stalled = spawn_black_hole();
        let (base, seen) = spawn_server(|_path, _calls| (200, FIXTURE_QUOTA.to_string()));
        let healthy = port_of(&base);
        let first: &dyn Fn() -> Vec<CandidateTarget> = &|| vec![stalled.into()];
        let second: &dyn Fn() -> Vec<CandidateTarget> = &|| vec![healthy.into()];

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let summary = runtime.block_on(discover_quota_from(&[first, second]));
        let elapsed = started.elapsed();

        assert!(
            summary.is_some(),
            "the second source must still be asked after the first spent its round \
             (elapsed={elapsed:?}, requests={:?})",
            seen.lock().map(|seen| seen.len())
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "the healthy server must have been asked exactly once"
        );
        assert!(
            elapsed >= DISCOVERY_ROUND_TIMEOUT,
            "the first round is meant to have run to its deadline; if it did not, this \
             test no longer exercises a spent round (elapsed={elapsed:?})"
        );
    }

    /// A round with no candidates must not build a client.
    ///
    /// The client build is the expensive half of a round -- see
    /// [`quota_client`] -- and it used to run before discovery knew whether it
    /// had a single port to send to, so a machine without Antigravity paid for
    /// it on every `tokscale usage`, in the sequential pre-flight loop rather
    /// than the fan-out. The second half of this test is what stops the first
    /// half from passing vacuously.
    ///
    /// The count is kept by the builder this test hands in, so it holds exactly
    /// the builds these two calls caused: no other round, on this thread or
    /// any other, can reach it. Nothing here is `#[serial]` and nothing needs
    /// to be. The budget is [`ROUND_STALL_GUARD`] because the deadline is not
    /// what is under test: the one candidate answers at once and the round
    /// returns on that answer, so the budget only ever bounds a hang.
    #[test]
    fn a_round_with_no_candidates_builds_no_client() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let builds = std::cell::Cell::new(0usize);
        let counted_client = |round| {
            builds.set(builds.get() + 1);
            quota_client(round)
        };

        assert!(runtime
            .block_on(race_for_quota_with(
                Vec::new(),
                ROUND_STALL_GUARD,
                &counted_client
            ))
            .is_none());
        assert_eq!(
            builds.get(),
            0,
            "an empty candidate list must return before building anything"
        );

        let (base, _seen) = spawn_server(|_path, _calls| (200, FIXTURE_QUOTA.to_string()));
        assert!(runtime
            .block_on(race_for_quota_with(
                vec![port_of(&base).into()],
                ROUND_STALL_GUARD,
                &counted_client
            ))
            .is_some());
        assert_eq!(
            builds.get(),
            1,
            "one candidate builds exactly one client, which is what makes the count \
             above meaningful"
        );
    }

    /// A port with nothing behind it ends the round on its refusal.
    ///
    /// This is the premise that makes [`DISCOVERY_ROUND_TIMEOUT`] affordable
    /// on a machine without Antigravity: `cli.log` keeps naming the ports of
    /// servers that have since exited, and only a port that accepts and then
    /// goes quiet may hold a round to its deadline. A refused connection is a
    /// failure `call_rpc` reports at once, so the round has nothing left in
    /// flight and returns without a summary.
    ///
    /// The round targets port 0, which nothing can ever serve, so the connect
    /// is refused at once on every platform and no neighbour can change that.
    /// Under [`ROUND_STALL_GUARD`] the deadline is reachable only by treating
    /// the refusal as a request still in flight, which is what the elapsed
    /// check rules out; it bounds a hang, not how fast the refusal arrives.
    #[test]
    fn a_port_that_refuses_ends_the_round_on_the_refusal() {
        // Port 0 is the one port nothing can ever serve: bind(0) asks the
        // kernel to pick a port, so no socket is bound to 0 itself, and a
        // connect to it fails at once on every platform. Any real port is a
        // race -- an ephemeral port released before the round is free for a
        // neighbouring test to bind, and a responder there would hand the
        // round a summary. Holding the port bound-but-not-listening is not a
        // portable refusal either: Linux resets the SYN, macOS drops it and
        // the connect waits out its retransmits.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let summary = runtime.block_on(race_for_quota_with(
            vec![0.into()],
            ROUND_STALL_GUARD,
            &quota_client,
        ));
        let elapsed = started.elapsed();

        assert!(
            summary.is_none(),
            "nothing can serve port 0, so the round cannot yield a summary"
        );
        assert!(
            elapsed < ROUND_STALL_GUARD,
            "a refused connection must end the round on the refusal, not at its deadline \
             (elapsed={elapsed:?})"
        );
    }

    /// The log is appended across every run and never rotated, so the read has
    /// to be bounded -- and the bound has to keep the *end*, because that is
    /// where the port of the currently running server was written.
    #[test]
    fn reads_the_end_of_an_oversized_log() {
        use std::io::Write;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        let filler = "noise from an earlier run\n".repeat(4096);
        write!(file, "{filler}").unwrap();
        writeln!(file, "listening on random port at 41234 for HTTP").unwrap();
        file.flush().unwrap();

        let tail = read_tail(file.path(), 512).expect("the log is readable");
        assert!(
            tail.len() as u64 <= 512,
            "read {} bytes past the 512 byte ceiling",
            tail.len()
        );
        assert_eq!(
            parse_logged_ports(&tail),
            vec![41234],
            "the most recent port must survive the truncation"
        );
    }

    #[test]
    fn reads_a_whole_log_smaller_than_the_ceiling() {
        use std::io::Write;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "listening on random port at 5001 for HTTP").unwrap();
        writeln!(file, "listening on random port at 5002 for HTTP").unwrap();
        file.flush().unwrap();

        let tail = read_tail(file.path(), CLI_LOG_TAIL_BYTES).expect("the log is readable");
        assert_eq!(parse_logged_ports(&tail), vec![5001, 5002]);
    }

    /// `agy` gives each session its own log and states the server's port once,
    /// within the first few lines (#1326). The head window has to keep it when
    /// the session outgrows the tail window.
    #[test]
    fn reads_the_start_of_an_oversized_per_session_log() {
        use std::io::Write;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            file,
            "I0911 13:29:29 server.go:608] Language server listening on random port at 33645 for HTTPS (gRPC)"
        )
        .unwrap();
        writeln!(
            file,
            "I0911 13:29:29 server.go:616] Language server listening on random port at 3417 for HTTP"
        )
        .unwrap();
        let filler = "noise from a long interactive session\n".repeat(20000);
        write!(file, "{filler}").unwrap();
        file.flush().unwrap();

        let head = read_head(file.path(), 512).expect("the log is readable");
        assert!(
            head.len() as u64 <= 512,
            "read {} bytes past the 512 byte ceiling",
            head.len()
        );
        // The HTTPS line is deliberately present: only the HTTP port counts.
        assert_eq!(
            parse_logged_ports(&head),
            vec![3417],
            "the startup port must survive the truncation"
        );
    }

    /// A per-session log whose interactive traffic pushes the startup lines out
    /// of the tail window is the whole of #1326: the port never moves, yet a
    /// tail-only read reported no candidates and quota discovery gave up.
    #[test]
    #[serial]
    fn per_session_log_ports_survive_past_the_tail_window() {
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        let home = TempDir::new().unwrap();
        let log_dir = home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&log_dir).unwrap();
        let head = "I0911 13:29:29.239017 server.go:608] Language server listening on random port at 33645 for HTTPS (gRPC)\n                    I0911 13:29:29.239356 server.go:616] Language server listening on random port at 3417 for HTTP\n";
        // ~432 KiB, past the 256 KiB tail window.
        let filler = "streamed chunk, diff, and tool output from a long session\n".repeat(12000);
        std::fs::write(log_dir.join("cli.log"), format!("{head}{filler}")).unwrap();
        for key in HOME_ENV_KEYS {
            env.set(key, home.path());
        }

        assert_eq!(ports_from_cli_log(), vec![3417]);
    }

    /// When both windows carry port lines -- an append-style log long enough
    /// that the head holds a dead run and the tail holds the current one --
    /// the tail's candidates stay ahead of the head's.
    #[test]
    #[serial]
    fn tail_window_ports_are_tried_before_head_window_ports() {
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        let home = TempDir::new().unwrap();
        let log_dir = home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&log_dir).unwrap();
        let filler = "noise from an earlier run\n".repeat(16384); // ~512 KiB
        std::fs::write(
            log_dir.join("cli.log"),
            format!(
                "listening on random port at 5001 for HTTP\n{filler}listening on random port at 41234 for HTTP\n"
            ),
        )
        .unwrap();
        for key in HOME_ENV_KEYS {
            env.set(key, home.path());
        }

        assert_eq!(ports_from_cli_log(), vec![41234, 5001]);
    }

    #[test]
    fn remaining_fraction_becomes_used_percent() {
        let m = metric(QuotaBucket {
            display_name: "Weekly Limit Remaining".to_string(),
            window: Some("weekly".to_string()),
            remaining_fraction: Some(0.414_529_86),
            reset_time: Some("2026-08-29T03:58:44Z".to_string()),
        })
        .expect("a bucket that states its remainder yields a metric");

        assert_eq!(m.label, "weekly");
        assert!((m.remaining_percent - 41.452_986).abs() < 1e-6);
        assert!((m.used_percent - 58.547_014).abs() < 1e-6);
    }

    #[test]
    fn bucket_without_a_window_falls_back_to_its_display_name() {
        let m = metric(QuotaBucket {
            display_name: "Weekly Limit Remaining".to_string(),
            window: None,
            remaining_fraction: Some(1.0),
            reset_time: None,
        })
        .expect("a bucket that states its remainder yields a metric");
        assert_eq!(m.label, "Weekly Limit Remaining");
    }

    #[test]
    fn out_of_range_fractions_are_clamped() {
        for fraction in [-1.0, 0.0, 1.0, 4.2] {
            let m = metric(QuotaBucket {
                display_name: "x".to_string(),
                window: None,
                remaining_fraction: Some(fraction),
                reset_time: None,
            })
            .expect("a finite fraction yields a metric");
            assert!((0.0..=100.0).contains(&m.remaining_percent));
            assert!((0.0..=100.0).contains(&m.used_percent));
        }
    }

    /// A bucket that does not say how much is left must not be rendered as
    /// fully spent. Defaulting the absent value to zero remaining shows "100%
    /// used" -- an exhaustion warning invented from a missing field, and
    /// version skew or a truncated response is exactly when it would fire.
    #[test]
    fn a_bucket_without_a_usable_remainder_is_dropped_not_reported_as_spent() {
        for fraction in [
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
        ] {
            let dropped = metric(QuotaBucket {
                display_name: "Weekly Limit Remaining".to_string(),
                window: Some("weekly".to_string()),
                remaining_fraction: fraction,
                reset_time: None,
            });
            assert!(
                dropped.is_none(),
                "remaining_fraction={fraction:?} must not render as a quota row"
            );
        }
    }

    /// The drop is per bucket: a group keeps the buckets that are readable.
    #[test]
    fn a_group_keeps_its_readable_buckets_when_one_is_unusable() {
        let output = output_for_group(QuotaGroup {
            display_name: "Gemini Models".to_string(),
            buckets: vec![
                QuotaBucket {
                    display_name: "Weekly".to_string(),
                    window: Some("weekly".to_string()),
                    remaining_fraction: None,
                    reset_time: None,
                },
                QuotaBucket {
                    display_name: "Five Hour".to_string(),
                    window: Some("5h".to_string()),
                    remaining_fraction: Some(0.25),
                    reset_time: None,
                },
            ],
        });

        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "5h");
        assert!((output.metrics[0].used_percent - 75.0).abs() < 1e-6);
    }

    #[test]
    fn log_parsing_takes_the_http_port_and_skips_the_grpc_one() {
        let log = concat!(
            "I0827 15:07:44 server.go:599] Language server listening on random port at 2578 for HTTPS (gRPC)\n",
            "I0827 15:07:44 server.go:607] Language server listening on random port at 2579 for HTTP\n",
        );
        assert_eq!(parse_logged_ports(log), vec![2579]);
    }

    #[test]
    fn log_parsing_skips_malformed_lines() {
        let log = "listening on random port at abc for HTTP\nunrelated line\n";
        assert!(parse_logged_ports(log).is_empty());
    }

    #[test]
    fn quota_summary_parses_a_recorded_response() {
        let raw = r#"{
          "response": {
            "groups": [
              {
                "displayName": "Gemini Models",
                "description": "Models within this group: Gemini Flash, Gemini Pro",
                "buckets": [
                  {
                    "bucketId": "gemini-weekly",
                    "displayName": "Weekly Limit Remaining",
                    "window": "weekly",
                    "remainingFraction": 0.41452986,
                    "resetTime": "2026-08-29T03:58:44Z"
                  },
                  {
                    "bucketId": "gemini-5h",
                    "displayName": "Five Hour Limit Remaining",
                    "window": "5h",
                    "remainingFraction": 1
                  }
                ]
              },
              {
                "displayName": "Claude and GPT models",
                "buckets": [
                  {
                    "bucketId": "3p-weekly",
                    "window": "weekly",
                    "remainingFraction": 0.89853734
                  }
                ]
              }
            ]
          }
        }"#;

        let envelope: QuotaSummaryEnvelope = serde_json::from_str(raw).expect("parses");
        let outputs: Vec<UsageOutput> = envelope
            .response
            .groups
            .into_iter()
            .map(output_for_group)
            .collect();

        assert_eq!(outputs.len(), 2, "one output per model group");

        let gemini = &outputs[0];
        assert_eq!(gemini.provider, "Antigravity");
        assert_eq!(
            gemini.account.as_ref().unwrap().label.as_deref(),
            Some("Gemini Models")
        );
        assert_eq!(gemini.metrics.len(), 2);
        assert!((gemini.metrics[0].remaining_percent - 41.452_986).abs() < 1e-6);
        assert!((gemini.metrics[1].remaining_percent - 100.0).abs() < 1e-9);

        let third_party = &outputs[1];
        assert_eq!(
            third_party.account.as_ref().unwrap().label.as_deref(),
            Some("Claude and GPT models")
        );
        assert_eq!(
            third_party.account.as_ref().unwrap().id,
            "claude-and-gpt-models"
        );
    }

    /// Regression for #1264. Exercise both provider entry points under an
    /// entered caller runtime using only a fixture language server and an
    /// empty app data directory. Do not read a developer's saved sign-in.
    #[test]
    #[serial]
    fn entry_points_tolerate_an_entered_tokio_runtime_context() {
        let (base, seen) = spawn_server(|_path, _calls| (200, FIXTURE_QUOTA.to_string()));
        let home = TempDir::new().unwrap();
        let _path = without_agy_on_path();
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        redirect_home_to_logged_ports(&mut env, &home, &[port_of(&base)]);

        run(async {
            assert!(
                off_caller_runtime(|| tokio::runtime::Handle::try_current().is_err())
                    .expect("the worker must not panic"),
                "the work must run off the caller's runtime"
            );
            assert!(has_credentials());
            let outputs = fetch_all().unwrap();
            assert_eq!(outputs.len(), 1);
            assert_eq!(
                outputs[0].account.as_ref().unwrap().label.as_deref(),
                Some("Fixture Models")
            );
        });
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn group_slugs_are_stable_and_url_safe() {
        assert_eq!(slug("Gemini Models"), "gemini-models");
        assert_eq!(slug("Claude and GPT models"), "claude-and-gpt-models");
        assert_eq!(slug("  spaced  "), "spaced");
    }

    #[test]
    fn parse_port_from_address_handles_valid_and_invalid_formats() {
        assert_eq!(parse_port_from_address("localhost:45015"), Some(45015));
        assert_eq!(parse_port_from_address("127.0.0.1:45015"), Some(45015));
        assert_eq!(parse_port_from_address("[::1]:45015"), Some(45015));
        assert_eq!(parse_port_from_address(":45015"), Some(45015));
        assert_eq!(parse_port_from_address("45015"), Some(45015));
        assert_eq!(parse_port_from_address("  localhost:45015  "), Some(45015));

        assert_eq!(parse_port_from_address(""), None);
        assert_eq!(parse_port_from_address("   "), None);
        assert_eq!(parse_port_from_address("localhost"), None);
        assert_eq!(parse_port_from_address("localhost:abc"), None);
        assert_eq!(parse_port_from_address("localhost:0"), None);
    }

    fn spawn_csrf_verifying_server(expected_token: &'static str) -> (u16, Arc<Mutex<bool>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().unwrap().port();
        let verified = Arc::new(Mutex::new(false));
        let verified_clone = Arc::clone(&verified);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                if text.contains(&format!(
                    "x-codeium-csrf-token: {}",
                    expected_token.to_ascii_lowercase()
                )) {
                    *verified_clone.lock().unwrap() = true;
                }
                let body = FIXTURE_QUOTA;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                break;
            }
        });

        (port, verified)
    }

    #[test]
    #[serial]
    fn call_rpc_sends_csrf_token_header_when_present() {
        let (port, verified) = spawn_csrf_verifying_server("test-csrf-token-1234");
        let client = quota_client(ROUND_STALL_GUARD).unwrap();

        let mut env = EnvGuard::capture(&["ANTIGRAVITY_CSRF_TOKEN"]);
        env.remove("ANTIGRAVITY_CSRF_TOKEN");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let summary = rt
            .block_on(call_rpc(
                client,
                port,
                TargetCsrfToken::Token("test-csrf-token-1234".to_string()),
            ))
            .expect("call_rpc succeeds");

        assert_eq!(summary.groups.len(), 1);
        assert!(
            *verified.lock().unwrap(),
            "request must include X-Codeium-Csrf-Token: test-csrf-token-1234"
        );
    }

    #[test]
    #[serial]
    fn call_rpc_uses_env_csrf_token_fallback() {
        let (port, verified) = spawn_csrf_verifying_server("fallback-env-token-5678");
        let client = quota_client(ROUND_STALL_GUARD).unwrap();

        let mut env = EnvGuard::capture(&["ANTIGRAVITY_CSRF_TOKEN"]);
        env.set("ANTIGRAVITY_CSRF_TOKEN", "fallback-env-token-5678");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let summary = rt
            .block_on(call_rpc(client, port, TargetCsrfToken::Fallback))
            .expect("call_rpc succeeds");

        assert_eq!(summary.groups.len(), 1);
        assert!(
            *verified.lock().unwrap(),
            "request must fall back to ANTIGRAVITY_CSRF_TOKEN: fallback-env-token-5678"
        );
    }

    #[test]
    #[serial]
    fn call_rpc_unauthenticated_bypasses_env_fallback() {
        let (port, verified) = spawn_csrf_verifying_server("env-token-must-not-be-sent");
        let client = quota_client(ROUND_STALL_GUARD).unwrap();

        let mut env = EnvGuard::capture(&["ANTIGRAVITY_CSRF_TOKEN"]);
        env.set("ANTIGRAVITY_CSRF_TOKEN", "env-token-must-not-be-sent");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let summary = rt
            .block_on(call_rpc(client, port, TargetCsrfToken::Unauthenticated))
            .expect("call_rpc succeeds");

        assert_eq!(summary.groups.len(), 1);
        assert!(
            !*verified.lock().unwrap(),
            "unauthenticated call must not send X-Codeium-Csrf-Token even when env token is present"
        );
    }

    #[test]
    #[serial]
    fn targets_from_env_parses_ls_address_and_port() {
        let home = tempfile::tempdir().unwrap();
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        for key in HOME_ENV_KEYS {
            env.remove(key);
        }
        env.set("HOME", home.path().to_str().unwrap());
        env.set("USERPROFILE", home.path().to_str().unwrap());

        env.set("ANTIGRAVITY_LS_ADDRESS", "localhost:45015");
        env.set("ANTIGRAVITY_LS_PORT", "45016");
        env.set("ANTIGRAVITY_CSRF_TOKEN", "mock-token-abc");

        let targets = targets_from_env();
        assert_eq!(targets.len(), 2);
        assert_eq!(
            targets[0],
            CandidateTarget {
                port: 45015,
                csrf_token: TargetCsrfToken::Token("mock-token-abc".to_string()),
                https: false,
            }
        );
        assert_eq!(
            targets[1],
            CandidateTarget {
                port: 45016,
                csrf_token: TargetCsrfToken::Token("mock-token-abc".to_string()),
                https: false,
            }
        );
    }

    #[test]
    #[serial]
    fn failed_env_target_preserves_live_saved_session() {
        let (failed_base, _failed_seen) =
            spawn_server(|_path, _calls| (401, "unauthorized".to_string()));
        let (live_base, live_seen) = spawn_server(|_path, _calls| (200, FIXTURE_QUOTA.to_string()));
        let tmp = tempfile::tempdir().unwrap();
        let session_file = tmp.path().join("active_session.env");
        let expected = format!(
            "ANTIGRAVITY_CSRF_TOKEN=live-token\nANTIGRAVITY_LS_ADDRESS=127.0.0.1:{}\n",
            port_of(&live_base)
        );
        std::fs::write(&session_file, &expected).unwrap();

        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        env.set("HOME", tmp.path());
        env.set("USERPROFILE", tmp.path());
        env.set("ANTIGRAVITY_SESSION_FILE", &session_file);
        env.set("ANTIGRAVITY_CSRF_TOKEN", "stale-token");
        env.set("ANTIGRAVITY_LS_ADDRESS", &failed_base);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let summary = runtime.block_on(discover_quota_with_fallback_sources(&[
            &targets_from_session,
        ]));

        assert_eq!(std::fs::read_to_string(&session_file).unwrap(), expected);
        assert_eq!(
            summary.unwrap().groups[0].display_name,
            "Fixture Models",
            "a rejected environment target must leave the recorded live session available"
        );
        assert_eq!(live_seen.lock().unwrap().len(), 1);
    }

    #[test]
    #[serial]
    fn successful_alternate_env_port_syncs_winning_target() {
        let (failed_base, _failed_seen) =
            spawn_server(|_path, _calls| (401, "unauthorized".to_string()));
        let (successful_port, verified) = spawn_csrf_verifying_server("winning-token");
        let tmp = tempfile::tempdir().unwrap();
        let session_file = tmp.path().join("active_session.env");
        let original = "ANTIGRAVITY_CSRF_TOKEN=old-token\nANTIGRAVITY_LS_ADDRESS=127.0.0.1:1\n";
        std::fs::write(&session_file, original).unwrap();

        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        env.set("HOME", tmp.path());
        env.set("USERPROFILE", tmp.path());
        env.set("ANTIGRAVITY_SESSION_FILE", &session_file);
        env.set("ANTIGRAVITY_CSRF_TOKEN", "winning-token");
        env.set("ANTIGRAVITY_LS_ADDRESS", &failed_base);
        env.set("ANTIGRAVITY_LS_PORT", successful_port.to_string());

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let summary = runtime.block_on(discover_quota_with_fallback_sources(&[]));

        assert!(summary.is_some());
        assert!(*verified.lock().unwrap());
        assert_eq!(
            std::fs::read_to_string(&session_file).unwrap(),
            format!(
                "ANTIGRAVITY_CSRF_TOKEN=winning-token\nANTIGRAVITY_LS_ADDRESS=localhost:{successful_port}\n"
            )
        );
    }

    #[test]
    #[serial]
    fn successful_primary_env_address_syncs_its_exact_record() {
        let (successful_port, verified) = spawn_csrf_verifying_server("primary-token");
        let (alternate_base, _alternate_seen) =
            spawn_server(|_path, _calls| (200, FIXTURE_QUOTA.to_string()));
        let tmp = tempfile::tempdir().unwrap();
        let session_file = tmp.path().join("active_session.env");
        std::fs::write(
            &session_file,
            "ANTIGRAVITY_CSRF_TOKEN=old-token\nANTIGRAVITY_LS_ADDRESS=127.0.0.1:1\n",
        )
        .unwrap();
        let address = format!("127.0.0.1:{successful_port}");

        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        env.set("HOME", tmp.path());
        env.set("USERPROFILE", tmp.path());
        env.set("ANTIGRAVITY_SESSION_FILE", &session_file);
        env.set("ANTIGRAVITY_CSRF_TOKEN", "primary-token");
        env.set("ANTIGRAVITY_LS_ADDRESS", &address);
        env.set("ANTIGRAVITY_LS_PORT", port_of(&alternate_base).to_string());

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let summary = runtime.block_on(discover_quota_with_fallback_sources(&[]));

        assert!(summary.is_some());
        assert!(*verified.lock().unwrap());
        assert_eq!(
            std::fs::read_to_string(&session_file).unwrap(),
            format!("ANTIGRAVITY_CSRF_TOKEN=primary-token\nANTIGRAVITY_LS_ADDRESS={address}\n")
        );
    }

    #[test]
    #[serial]
    fn successful_fallback_env_target_does_not_replace_saved_record() {
        let (successful_port, verified) = spawn_csrf_verifying_server("saved-token");
        let tmp = tempfile::tempdir().unwrap();
        let session_file = tmp.path().join("active_session.env");
        let original = "ANTIGRAVITY_CSRF_TOKEN=saved-token\nANTIGRAVITY_LS_ADDRESS=127.0.0.1:1\n";
        std::fs::write(&session_file, original).unwrap();

        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        env.set("HOME", tmp.path());
        env.set("USERPROFILE", tmp.path());
        env.set("ANTIGRAVITY_SESSION_FILE", &session_file);
        env.set(
            "ANTIGRAVITY_LS_ADDRESS",
            format!("127.0.0.1:{successful_port}"),
        );

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let summary = runtime.block_on(discover_quota_with_fallback_sources(&[]));

        assert!(summary.is_some());
        assert!(*verified.lock().unwrap());
        assert_eq!(std::fs::read_to_string(session_file).unwrap(), original);
    }

    #[test]
    fn parse_session_content_parses_env_format() {
        let content = r#"
            # Active Antigravity session
            export ANTIGRAVITY_CSRF_TOKEN="test-token-uuid-1234"
            export ANTIGRAVITY_LS_ADDRESS="127.0.0.1:45015"
            export ANTIGRAVITY_LS_PORT="45015"
        "#;
        let session = parse_session_content(content);
        assert_eq!(session.csrf_token.as_deref(), Some("test-token-uuid-1234"));
        assert_eq!(session.address.as_deref(), Some("127.0.0.1:45015"));
        assert_eq!(session.port, Some(45015));
    }

    #[test]
    fn parse_session_content_parses_json_format() {
        let content = r#"{
            "csrf_token": "json-uuid-5678",
            "ls_address": "localhost:43210"
        }"#;
        let session = parse_session_content(content);
        assert_eq!(session.csrf_token.as_deref(), Some("json-uuid-5678"));
        assert_eq!(session.port, Some(43210));
    }

    #[test]
    #[serial]
    fn targets_from_session_reads_valid_session_file() {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        writeln!(tmp, "ANTIGRAVITY_CSRF_TOKEN=file-token-9999").unwrap();
        writeln!(tmp, "ANTIGRAVITY_LS_ADDRESS=127.0.0.1:45019").unwrap();
        tmp.flush().unwrap();

        let mut env = EnvGuard::capture(&["ANTIGRAVITY_SESSION_FILE", "ANTIGRAVITY_CSRF_TOKEN"]);
        env.set("ANTIGRAVITY_SESSION_FILE", tmp.path().to_str().unwrap());
        env.remove("ANTIGRAVITY_CSRF_TOKEN");

        let targets = targets_from_session();
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets[0],
            CandidateTarget {
                port: 45019,
                csrf_token: TargetCsrfToken::Token("file-token-9999".to_string()),
                https: false,
            }
        );
    }

    #[test]
    #[serial]
    fn targets_from_cli_log_uses_session_csrf_token_fallback() {
        use std::io::Write;
        let mut session_file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            session_file,
            "ANTIGRAVITY_CSRF_TOKEN=fallback-session-token"
        )
        .unwrap();
        session_file.flush().unwrap();

        let mut env = EnvGuard::capture(&["ANTIGRAVITY_SESSION_FILE", "ANTIGRAVITY_CSRF_TOKEN"]);
        env.set(
            "ANTIGRAVITY_SESSION_FILE",
            session_file.path().to_str().unwrap(),
        );
        env.remove("ANTIGRAVITY_CSRF_TOKEN");

        assert_eq!(
            resolve_csrf_token(None),
            Some("fallback-session-token".to_string())
        );
    }

    #[test]
    #[serial]
    fn targets_from_cli_log_produces_authenticated_and_unauthenticated_targets() {
        let home = tempfile::tempdir().unwrap();
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        for key in HOME_ENV_KEYS {
            env.remove(key);
        }
        env.set("HOME", home.path().to_str().unwrap());
        env.set("USERPROFILE", home.path().to_str().unwrap());
        env.set("ANTIGRAVITY_CSRF_TOKEN", "log-token-123");

        redirect_home_to_logged_ports(&mut env, &home, &[45015]);

        let targets = targets_from_cli_log();
        assert_eq!(targets.len(), 2);
        assert_eq!(
            targets[0],
            CandidateTarget {
                port: 45015,
                csrf_token: TargetCsrfToken::Token("log-token-123".to_string()),
                https: false,
            }
        );
        assert_eq!(
            targets[1],
            CandidateTarget {
                port: 45015,
                csrf_token: TargetCsrfToken::Unauthenticated,
                https: false,
            }
        );
    }

    #[test]
    #[serial]
    fn targets_from_env_does_not_change_session_file() {
        let tmp = tempfile::tempdir().unwrap();
        let session_file = tmp.path().join("active_session.env");
        let original =
            "ANTIGRAVITY_CSRF_TOKEN=saved-token\nANTIGRAVITY_LS_ADDRESS=127.0.0.1:44436\n";
        std::fs::write(&session_file, original).unwrap();

        let mut env = EnvGuard::capture(&[
            "ANTIGRAVITY_SESSION_FILE",
            "ANTIGRAVITY_CSRF_TOKEN",
            "ANTIGRAVITY_LS_ADDRESS",
        ]);
        env.set("ANTIGRAVITY_SESSION_FILE", &session_file);
        env.set("ANTIGRAVITY_CSRF_TOKEN", "candidate-token");
        env.set("ANTIGRAVITY_LS_ADDRESS", "127.0.0.1:44437");

        let targets = targets_from_env();
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets[0],
            CandidateTarget {
                port: 44437,
                csrf_token: TargetCsrfToken::Token("candidate-token".to_string()),
                https: false,
            }
        );
        assert_eq!(std::fs::read_to_string(session_file).unwrap(), original);
    }

    #[test]
    #[serial]
    fn cli_log_path_prioritizes_app_data_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let custom_dir = tmp.path().join("custom_app_data");
        std::fs::create_dir_all(&custom_dir).unwrap();
        let custom_log = custom_dir.join("cli.log");
        std::fs::write(&custom_log, "listening on random port at 4567 for HTTP").unwrap();

        let mut env = EnvGuard::capture(&["ANTIGRAVITY_APP_DATA_DIR"]);
        env.set("ANTIGRAVITY_APP_DATA_DIR", custom_dir.to_str().unwrap());

        assert_eq!(cli_log_path(), Some(custom_log));
    }

    #[test]
    fn csrf_auth_error_classifier_matches_connect_rpc_csrf_401_only() {
        let missing =
            r#"{"code":"unauthenticated","message":"unauthenticated: missing CSRF token"}"#;
        let invalid =
            r#"{"code":"unauthenticated","message":"unauthenticated: invalid CSRF token"}"#;

        assert!(is_csrf_auth_error(
            reqwest::StatusCode::UNAUTHORIZED,
            missing
        ));
        assert!(is_csrf_auth_error(
            reqwest::StatusCode::UNAUTHORIZED,
            invalid
        ));
        assert!(!is_csrf_auth_error(
            reqwest::StatusCode::UNAUTHORIZED,
            "unauthorized"
        ));
        assert!(!is_csrf_auth_error(
            reqwest::StatusCode::UNAUTHORIZED,
            "{not json"
        ));
        assert!(!is_csrf_auth_error(reqwest::StatusCode::FORBIDDEN, missing));
        assert!(!is_csrf_auth_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            missing
        ));
    }

    #[test]
    #[serial]
    fn cli_log_csrf_401_is_admitted_and_surfaces_diagnostic() {
        let (base, seen) = spawn_server(|_path, _calls| {
            (
                401,
                r#"{"code":"unauthenticated","message":"unauthenticated: missing CSRF token"}"#
                    .to_string(),
            )
        });
        let port = port_of(&base);

        let home = TempDir::new().unwrap();
        let _path = without_agy_on_path();
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        redirect_home_to_logged_ports(&mut env, &home, &[port]);

        let (has_credentials, fetch) = registered_antigravity_provider();
        assert!(
            has_credentials(),
            "a loopback server returning Connect-RPC 401 CSRF rejection must be admitted so fetch can surface diagnostics"
        );

        let err = fetch.call().unwrap_err().to_string();
        assert!(
            err.contains("Set ANTIGRAVITY_CSRF_TOKEN or run via agy agent"),
            "{err}"
        );
        assert!(err.contains(&port.to_string()), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    #[serial]
    fn cli_log_generic_401_stays_hidden() {
        let (base, seen) = spawn_server(|_path, _calls| (401, "unauthorized".to_string()));
        let port = port_of(&base);

        let home = TempDir::new().unwrap();
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        redirect_home_to_logged_ports(&mut env, &home, &[port]);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = runtime.block_on(discover_quota_outcome_with_fallback_sources(&[
            &targets_from_session,
            &targets_from_cli_log,
        ]));

        assert!(
            matches!(outcome, DiscoveryOutcome::NotFound),
            "generic non-CSRF 401 must remain NotFound, got {outcome:?}"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    #[serial]
    fn csrf_401_in_earlier_source_still_yields_to_working_fallback() {
        let (csrf_base, _csrf_seen) = spawn_server(|_path, _calls| {
            (
                401,
                r#"{"code":"unauthenticated","message":"unauthenticated: invalid CSRF token"}"#
                    .to_string(),
            )
        });
        let (live_base, live_seen) = spawn_server(|_path, _calls| (200, FIXTURE_QUOTA.to_string()));
        let tmp = TempDir::new().unwrap();
        let session_file = tmp.path().join("active_session.env");
        let original = format!(
            "ANTIGRAVITY_CSRF_TOKEN=live-token\nANTIGRAVITY_LS_ADDRESS=127.0.0.1:{}\n",
            port_of(&live_base)
        );
        std::fs::write(&session_file, &original).unwrap();

        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        env.set("HOME", tmp.path());
        env.set("USERPROFILE", tmp.path());
        env.set("ANTIGRAVITY_SESSION_FILE", &session_file);
        env.set("ANTIGRAVITY_CSRF_TOKEN", "stale-token");
        env.set("ANTIGRAVITY_LS_ADDRESS", &csrf_base);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = runtime.block_on(discover_quota_outcome_with_fallback_sources(&[
            &targets_from_session,
        ]));

        match outcome {
            DiscoveryOutcome::Found(summary) => {
                assert_eq!(summary.groups[0].display_name, "Fixture Models");
            }
            other => panic!("expected working fallback to win, got {other:?}"),
        }
        assert_eq!(live_seen.lock().unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(&session_file).unwrap(), original);
    }

    #[test]
    fn csrf_auth_required_message_fits_remedy_in_narrow_usage_summary() {
        let message = csrf_auth_required_message(32859);
        let remedy = message.split(" (").next().unwrap();
        assert!(
            remedy.chars().count() <= 49,
            "remedy exceeds narrow two-column summary width: {remedy:?}"
        );
        assert!(remedy.contains("ANTIGRAVITY_CSRF_TOKEN"), "{remedy:?}");
    }

    // ── Direct Code Assist fallback ──

    /// A `retrieveUserQuotaSummary` answer as Code Assist sends it: no
    /// `response` envelope, a description per group, and both windows.
    const DIRECT_SUMMARY: &str = r#"{"description":"Quota","groups":[{"displayName":"Gemini Models","description":"Models within this group: Gemini 3.8 Flash","buckets":[{"window":"weekly","displayName":"Weekly Limit Remaining","remainingFraction":0.4,"resetTime":"2026-11-21T22:51:03Z"},{"window":"5h","displayName":"Five Hour Limit Remaining","remainingFraction":1,"resetTime":"2026-11-16T22:39:59Z"}]},{"displayName":"Claude and GPT models","description":"Models within this group: Claude Opus 5.5, GPT-OSS 120B","buckets":[{"window":"weekly","displayName":"Weekly Limit Remaining","remainingFraction":0.25,"resetTime":"2026-11-21T10:40:05Z"}]}]}"#;

    fn now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-11-16T17:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    fn saved_sign_in(access_token: &str, expiry: &str) -> String {
        serde_json::json!({
            "token": {
                "access_token": access_token,
                "token_type": "Bearer",
                "refresh_token": "refresh",
                "expiry": expiry,
            },
            "auth_method": "consumer",
            "id_token_email": "user@example.com",
        })
        .to_string()
    }

    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn saved_token_is_used_only_while_it_has_a_minute_left() {
        let valid = saved_sign_in("access", "2026-11-16T14:30:00.123456-03:00");
        assert_eq!(
            usable_access_token(&valid, now()).as_deref(),
            Some("access")
        );

        let in_margin = saved_sign_in("access", "2026-11-16T17:00:30Z");
        assert_eq!(usable_access_token(&in_margin, now()), None);

        let expired = saved_sign_in("access", "2026-11-16T16:00:00Z");
        assert_eq!(usable_access_token(&expired, now()), None);
    }

    #[test]
    fn a_saved_sign_in_without_a_usable_token_gives_none() {
        let empty = saved_sign_in("", "2026-11-16T18:00:00Z");
        let no_expiry = r#"{"token":{"access_token":"access"}}"#;
        let bad_expiry = saved_sign_in("access", "tomorrow");
        for saved in [
            empty.as_str(),
            no_expiry,
            bad_expiry.as_str(),
            "{}",
            "not json",
            "",
        ] {
            assert_eq!(usable_access_token(saved, now()), None, "{saved}");
        }
    }

    #[test]
    fn go_keyring_values_are_decoded() {
        use base64::Engine;
        let saved = saved_sign_in("access", "2026-11-16T18:00:00Z");
        let encoded = format!(
            "go-keyring-base64:{}",
            base64::engine::general_purpose::STANDARD.encode(&saved)
        );
        assert_eq!(decode_go_keyring(&encoded).as_deref(), Some(saved.as_str()));
        assert_eq!(decode_go_keyring(&saved).as_deref(), Some(saved.as_str()));
        assert_eq!(decode_go_keyring("go-keyring-base64:%%%"), None);
    }

    #[test]
    #[serial]
    fn the_token_file_in_the_app_data_dir_is_read() {
        let dir = TempDir::new().unwrap();
        let expiry = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        std::fs::write(
            dir.path().join(TOKEN_FILE),
            saved_sign_in("from-file", &expiry),
        )
        .unwrap();
        let mut env = EnvGuard::capture(&["ANTIGRAVITY_APP_DATA_DIR"]);
        env.set("ANTIGRAVITY_APP_DATA_DIR", dir.path());

        assert_eq!(saved_access_token().as_deref(), Some("from-file"));
    }

    #[test]
    #[serial]
    fn code_assist_regression_does_not_switch_from_selected_app_data_dir() {
        let home = TempDir::new().unwrap();
        let selected = TempDir::new().unwrap();
        let default = home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&default).unwrap();
        let expiry = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let personal = saved_sign_in("personal", &expiry);
        let work = saved_sign_in("work", "2026-01-01T00:00:00Z")
            .replace("user@example.com", "work@example.com");
        std::fs::write(default.join(TOKEN_FILE), personal).unwrap();
        std::fs::write(selected.path().join(TOKEN_FILE), work).unwrap();
        let mut env = EnvGuard::capture(&HOME_ENV_KEYS);
        env.set("HOME", home.path());
        env.set("USERPROFILE", home.path());
        env.set("ANTIGRAVITY_APP_DATA_DIR", selected.path());

        assert_eq!(saved_access_token(), None);
        std::fs::remove_file(selected.path().join(TOKEN_FILE)).unwrap();
        assert_eq!(saved_access_token(), None);

        env.remove("ANTIGRAVITY_APP_DATA_DIR");
        assert_eq!(saved_access_token().as_deref(), Some("personal"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[serial]
    fn code_assist_regression_keychain_selects_the_antigravity_account() {
        let directory = TempDir::new().unwrap();
        stub_executable(
            &directory,
            "security",
            r#"
if [ "$*" = 'find-generic-password -s gemini -a antigravity -w' ]; then
    printf '%s' 'antigravity token'
elif [ "$*" = 'find-generic-password -s gemini -w' ]; then
    printf '%s' 'another Gemini tool token'
else
    exit 1
fi
"#,
        );
        let mut env = EnvGuard::capture(&["PATH"]);
        env.set("PATH", directory.path());

        assert_eq!(keychain_sign_in().as_deref(), Some("antigravity token"));
    }

    #[test]
    fn the_user_agent_names_the_desktop_app_in_go_platform_names() {
        let agent = antigravity_user_agent();
        let platform = agent
            .strip_prefix(&format!("antigravity/{ANTIGRAVITY_DESKTOP_VERSION} "))
            .expect("the desktop app's name and version come first");
        let (os, arch) = platform.split_once('/').expect("<goos>/<goarch>");
        assert!(!os.is_empty() && !arch.is_empty(), "{agent}");
        assert_ne!(os, "macos", "Go calls macOS darwin");
        assert!(
            !["x86_64", "aarch64"].contains(&arch),
            "Go arch names: {agent}"
        );
    }

    #[test]
    fn direct_quota_reads_the_project_then_the_summary() {
        let (base, seen) = spawn_server(|path, _calls| {
            if path.ends_with(":loadCodeAssist") {
                (
                    200,
                    r#"{"cloudaicompanionProject":"project-1"}"#.to_string(),
                )
            } else {
                (200, DIRECT_SUMMARY.to_string())
            }
        });
        let base = format!("{base}/v1internal");

        let summary = run(fetch_direct_quota(&base, &base, "access")).unwrap();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                Seen {
                    request: "POST /v1internal:loadCodeAssist".to_string(),
                    bearer: Some("access".to_string()),
                },
                Seen {
                    request: "POST /v1internal:retrieveUserQuotaSummary".to_string(),
                    bearer: Some("access".to_string()),
                },
            ]
        );
        let outputs: Vec<UsageOutput> = summary.groups.into_iter().map(output_for_group).collect();
        let labels: Vec<_> = outputs
            .iter()
            .map(|output| output.account.as_ref().unwrap().label.as_deref().unwrap())
            .collect();
        assert_eq!(labels, ["Gemini Models", "Claude and GPT models"]);
        assert_eq!(outputs[0].metrics.len(), 2);
        assert_eq!(outputs[0].metrics[0].label, "weekly");
        assert!((outputs[0].metrics[0].used_percent - 60.0).abs() < 1e-6);
        assert!((outputs[1].metrics[0].used_percent - 75.0).abs() < 1e-6);
    }

    #[test]
    fn direct_quota_without_a_project_never_asks_for_the_summary() {
        let (base, seen) = spawn_server(|_path, _calls| (200, "{}".to_string()));
        let base = format!("{base}/v1internal");

        let error = run(fetch_direct_quota(&base, &base, "access")).unwrap_err();

        assert!(error.to_string().contains("no project"), "{error}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_refused_direct_call_is_an_error_not_a_reading() {
        let (base, seen) = spawn_server(|path, _calls| {
            if path.ends_with(":loadCodeAssist") {
                (
                    200,
                    r#"{"cloudaicompanionProject":"project-1"}"#.to_string(),
                )
            } else {
                (403, r#"{"error":{"code":403}}"#.to_string())
            }
        });
        let base = format!("{base}/v1internal");

        let error = run(fetch_direct_quota(&base, &base, "access")).unwrap_err();

        assert!(error.to_string().contains("403"), "{error}");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }
}
