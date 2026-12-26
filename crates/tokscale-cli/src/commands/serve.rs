//! `tokscale serve`: share the local graph report with a paired device.
//!
//! The server is read-only and answers `GET` routes only. `/v1/graph` returns the
//! same JSON as `tokscale graph`, so a paired device never needs a second
//! accounting path. `/v1/usage`, `/v1/sessions`, and `/v1/hourly` are built only
//! when a device asks for them. See `docs/serve.md` for the wire contract.
//!
//! The access token is unrelated to the `tt_` account token: that one can
//! submit and delete usage, which a device that only displays it must not hold.

use std::convert::Infallible;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use clap::Args;
use futures::StreamExt;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::autosubmit::is_lock_contention;

const DEFAULT_PORT: u16 = 17425;
const DEFAULT_INTERVAL_SECS: u64 = 10;
/// While sessions are being written, every check scans them, so a shorter interval
/// mostly costs CPU on the machine that is doing the work being measured.
const MIN_INTERVAL_SECS: u64 = 5;
const MAX_INTERVAL_SECS: u64 = 3600;

const SCHEMA_VERSION: u32 = 1;
const TOKEN_FILE: &str = "serve-token.json";
/// In the cache directory, for the parsed sessions of this server only.
const CACHE_NAME: &str = "serve";
const MAX_CONNECTIONS: usize = 32;
const MAX_STREAMS: usize = 8;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Subscription quotas come from each provider, so ask them far less often than
/// the local session files are scanned. Some pause requests for an hour when asked
/// every few minutes.
const QUOTA_INTERVAL: Duration = Duration::from_secs(900);
const SESSIONS_INTERVAL: Duration = Duration::from_secs(60);
const HOURLY_INTERVAL: Duration = Duration::from_secs(300);
/// A report this recent is sent at once while a new scan runs. A scan can take many
/// seconds, and a device that changes networks should not wait for one.
const READY_LIMIT: Duration = Duration::from_secs(600);
/// Scan at least this often even when no source changed, for what the sources do
/// not show, such as prices and synced cloud usage.
const FULL_SCAN_INTERVAL: Duration = Duration::from_secs(300);
/// How often to check while no device is connected, so the next one to open finds
/// recent usage instead of waiting for a scan.
const AHEAD_INTERVAL: Duration = Duration::from_secs(300);
/// `FULL_SCAN_INTERVAL` for those checks. A connecting device starts a scan of its own
/// when the last one is older than that, so an unused computer can be left alone.
const AHEAD_FULL_SCAN_INTERVAL: Duration = Duration::from_secs(3600);
/// After a scan slower than this, rest for at least as long as it took, so a large
/// history keeps the computer busy at most half of the time.
const SLOW_SCAN: Duration = Duration::from_secs(1);
/// The same rest as a multiple of the scan while no device is connected.
const AHEAD_REST_FACTOR: u32 = 4;
const STALE_HEADER: &str = "tokscale-stale";
/// Sent with `Age` when the report is older than `READY_LIMIT` and a check is running.
const CHECKING_HEADER: &str = "tokscale-checking";
const KEEP_ALIVE: Duration = Duration::from_secs(20);
/// How often to look for a network this computer joined after starting.
const ADDRESS_INTERVAL: Duration = Duration::from_secs(15);
/// How soon a background server notices that it was turned off.
const STOP_INTERVAL: Duration = Duration::from_millis(500);

type Body = UnsyncBoxBody<Bytes, Infallible>;

/// One finished report. `revision` identifies the usage it contains and must
/// stay the same when only the generation time differs.
#[derive(Debug, Clone)]
pub struct Report {
    pub revision: String,
    pub body: Vec<u8>,
    /// Nothing could be read, so an earlier report says more than this one.
    pub empty_handed: bool,
}

#[derive(Args)]
pub struct ServeArgs {
    #[arg(
        long,
        value_name = "IP:PORT",
        value_parser = parse_bind,
        help = "Address to listen on. Repeat to add another [default: this computer only, or its Tailscale and private network addresses with --qr or enable]"
    )]
    pub bind: Vec<SocketAddr>,
    #[arg(
        long,
        value_name = "HTTPS_URL",
        value_parser = parse_url,
        help = "Address of your own HTTPS reverse proxy, shown for pairing. Listens on this computer only, unless --bind is given"
    )]
    pub url: Option<String>,
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = DEFAULT_INTERVAL_SECS,
        value_parser = clap::value_parser!(u64).range(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS),
        help = "Seconds between usage checks while a device is connected. Without one, usage is checked every 5 minutes, or less often when this is longer"
    )]
    pub interval: u64,
    #[command(flatten)]
    pub clients: crate::ClientFlags,
    #[arg(
        long,
        help = "Display the address and access token as text and a QR code"
    )]
    pub qr: bool,
    #[arg(long, help = "Include session titles, which can quote your prompts")]
    pub titles: bool,
    #[arg(long, help = "Replace the access token and unpair existing devices")]
    pub reset_token: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    revision: String,
    checked_at: String,
    /// The last check failed, so `revision` is older than `checked_at`.
    stale: bool,
    /// Nothing asked for a while, and a check is running now. Another status follows.
    checking: bool,
}

/// When something was last checked. `Instant` can stop while the computer sleeps and
/// the wall clock can be set back, so the age is the larger of the two.
#[derive(Clone, Copy)]
struct Checked {
    at: Instant,
    wall: SystemTime,
}

impl Checked {
    fn now() -> Self {
        Self {
            at: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    fn age(&self) -> Duration {
        self.wall
            .elapsed()
            .unwrap_or_default()
            .max(self.at.elapsed())
    }
}

#[derive(Clone)]
struct Snapshot {
    status: Status,
    body: Bytes,
    checked: Checked,
    /// The sources just before the scan, when they could be identified.
    sources: Option<String>,
    scanned: Instant,
    took: Duration,
}

type Build = dyn Fn() -> Result<Report> + Send + Sync;
type Sources = dyn Fn() -> Option<String> + Send + Sync;

/// Builders for the reports the server can share.
pub struct Reports {
    pub graph: Arc<Build>,
    /// Changes whenever the files behind `graph` do, or `None` when unknown.
    pub sources: Arc<Sources>,
    pub usage: Arc<Build>,
    pub sessions: Arc<Build>,
    pub hourly: Arc<Build>,
}

async fn run_build(build: &Arc<Build>) -> Result<Report> {
    let build = Arc::clone(build);
    tokio::task::spawn_blocking(move || build())
        .await
        .map_err(anyhow::Error::from)
        .and_then(|report| report)
}

/// Finishes `work` even when the device that asked for it disconnects. A scan cannot be
/// stopped halfway, so dropping it would only make the next request start another.
async fn finish<T: Send + 'static>(
    work: impl Future<Output = Option<T>> + Send + 'static,
) -> Option<T> {
    tokio::spawn(work).await.ok().flatten()
}

/// A report built on request and reused until it is older than its interval.
struct OnDemand {
    name: &'static str,
    build: Arc<Build>,
    interval: Duration,
    latest: Mutex<Attempt>,
}

/// The last report, and when a new one was last tried. A failure counts too, so an
/// expired sign-in is not sent to its provider on every request.
#[derive(Default)]
struct Attempt {
    built: Option<Built>,
    checked: Option<Checked>,
}

#[derive(Clone)]
struct Built {
    revision: String,
    body: Bytes,
    stale: bool,
}

impl OnDemand {
    fn new(name: &'static str, build: Arc<Build>, interval: Duration) -> Arc<Self> {
        Arc::new(Self {
            name,
            build,
            interval,
            latest: Mutex::default(),
        })
    }

    /// Holding the lock while building lets concurrent requests share one result.
    async fn current(&self) -> Option<Built> {
        let mut latest = self.latest.lock().await;
        if latest
            .checked
            .is_some_and(|checked| checked.age() < self.interval)
        {
            return latest.built.clone();
        }
        let report = run_build(&self.build).await;
        latest.checked = Some(Checked::now());
        match (report, &mut latest.built) {
            (Ok(report), Some(built)) if report.empty_handed => built.stale = true,
            (Ok(report), built) => {
                *built = Some(Built {
                    revision: report.revision,
                    body: report.body.into(),
                    stale: false,
                });
            }
            (Err(error), built) => {
                eprintln!("  Could not read {}: {error}", self.name);
                if let Some(built) = built {
                    built.stale = true;
                }
            }
        }
        latest.built.clone()
    }

    async fn respond(self: &Arc<Self>, headers: &HeaderMap) -> Response<Body> {
        let report = Arc::clone(self);
        let Some(built) = finish(async move { report.current().await }).await else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "usage_unavailable");
        };
        let mut response = tagged(headers, &built.revision, built.body);
        if built.stale {
            response
                .headers_mut()
                .insert(STALE_HEADER, HeaderValue::from_static("true"));
        }
        response
    }
}

struct Server {
    build: Arc<Build>,
    sources: Arc<Sources>,
    usage: Arc<OnDemand>,
    sessions: Arc<OnDemand>,
    hourly: Arc<OnDemand>,
    interval: Duration,
    /// The interval while no device is connected.
    ahead: Duration,
    token: String,
    latest: watch::Sender<Option<Snapshot>>,
    refreshing: Mutex<()>,
    streams: Arc<Semaphore>,
}

impl Server {
    fn new(reports: Reports, interval: Duration, token: String) -> Arc<Self> {
        Arc::new(Self {
            build: reports.graph,
            sources: reports.sources,
            usage: OnDemand::new(
                "subscription usage",
                reports.usage,
                interval.max(QUOTA_INTERVAL),
            ),
            sessions: OnDemand::new(
                "sessions",
                reports.sessions,
                interval.max(SESSIONS_INTERVAL),
            ),
            hourly: OnDemand::new(
                "hourly usage",
                reports.hourly,
                interval.max(HOURLY_INTERVAL),
            ),
            interval,
            ahead: interval.max(AHEAD_INTERVAL),
            token,
            latest: watch::Sender::new(None),
            refreshing: Mutex::new(()),
            streams: Arc::new(Semaphore::new(MAX_STREAMS)),
        })
    }

    fn due(&self, snapshot: &Snapshot) -> bool {
        self.due_in(snapshot).is_zero()
    }

    fn due_in(&self, snapshot: &Snapshot) -> Duration {
        let rest = if snapshot.took >= SLOW_SCAN {
            snapshot.took.saturating_sub(snapshot.scanned.elapsed())
        } else {
            Duration::ZERO
        };
        rest.max(self.interval.saturating_sub(snapshot.checked.age()))
    }

    async fn current(&self) -> Option<Snapshot> {
        self.check(FULL_SCAN_INTERVAL).await
    }

    /// Return the newest snapshot, checking first when one is due. Unchanged
    /// sources keep the last report without a scan until it is `full_scan` old.
    /// Concurrent callers wait for one check instead of starting more.
    async fn check(&self, full_scan: Duration) -> Option<Snapshot> {
        let _scan = self.refreshing.lock().await;
        let previous = self.latest.borrow().clone();
        if previous
            .as_ref()
            .is_some_and(|snapshot| !self.due(snapshot) && snapshot.checked.age() < READY_LIMIT)
        {
            return previous;
        }

        // Read before the scan, so a change during it counts as new next time.
        let find = Arc::clone(&self.sources);
        let sources = tokio::task::spawn_blocking(move || find())
            .await
            .unwrap_or_default();
        let checked_at = chrono::Utc::now().to_rfc3339();
        if let Some(snapshot) = &previous {
            if sources.is_some()
                && sources == snapshot.sources
                && !snapshot.status.stale
                && snapshot.scanned.elapsed() < full_scan
            {
                let mut unchanged = snapshot.clone();
                unchanged.status.checked_at = checked_at;
                unchanged.status.checking = false;
                unchanged.checked = Checked::now();
                self.latest.send_replace(Some(unchanged.clone()));
                return Some(unchanged);
            }
        }

        let started = Instant::now();
        let built = run_build(&self.build).await;
        let took = started.elapsed();
        let snapshot = match (built, previous) {
            (Ok(report), _) => Snapshot {
                status: Status {
                    revision: report.revision,
                    checked_at,
                    stale: false,
                    checking: false,
                },
                body: report.body.into(),
                checked: Checked::now(),
                sources,
                scanned: Instant::now(),
                took,
            },
            (Err(error), Some(mut previous)) => {
                eprintln!("  Usage scan failed; sharing the last result: {error}");
                previous.status.checked_at = checked_at;
                previous.status.stale = true;
                previous.status.checking = false;
                previous.checked = Checked::now();
                previous.scanned = Instant::now();
                previous.took = took;
                previous
            }
            (Err(error), None) => {
                eprintln!("  Usage scan failed: {error}");
                return None;
            }
        };
        self.latest.send_replace(Some(snapshot.clone()));
        Some(snapshot)
    }

    /// The snapshot to answer a device with. One younger than `limit` is returned at
    /// once and, when it is due, checked again in the background; the event stream
    /// reports what that finds. Without one, wait for the scan.
    async fn ready(self: &Arc<Self>, limit: Duration) -> Option<Snapshot> {
        self.latest.send_if_modified(|latest| match latest {
            Some(snapshot)
                if snapshot.checked.age() >= READY_LIMIT && !snapshot.status.checking =>
            {
                snapshot.status.checking = true;
                true
            }
            _ => false,
        });
        let latest = self.latest.borrow().clone();
        match latest {
            Some(snapshot) if snapshot.checked.age() < limit => {
                if snapshot.status.checking || self.due(&snapshot) {
                    let server = Arc::clone(self);
                    tokio::spawn(async move { server.current().await });
                }
                Some(snapshot)
            }
            _ => {
                let server = Arc::clone(self);
                finish(async move { server.current().await }).await
            }
        }
    }

    /// Check on the interval while a device is listening, and less often otherwise.
    async fn keep_fresh(self: Arc<Self>) {
        let mut wait = self.interval;
        let mut tried = Checked::now();
        loop {
            // Never longer than the interval while no device is connected, so one that
            // connects or a computer that wakes up does not wait for the rest of it.
            tokio::time::sleep(wait).await;
            wait = self.interval;
            let latest = self.latest.borrow().clone();
            if self.latest.receiver_count() > 0 {
                // A request can have checked since, so wait for what is left.
                let left = latest.map_or(Duration::ZERO, |snapshot| self.due_in(&snapshot));
                if !left.is_zero() {
                    wait = left;
                    continue;
                }
                // As its own task, so a check that panics does not end this loop.
                let server = Arc::clone(&self);
                finish(async move { server.current().await }).await;
            } else {
                let (age, rest) = latest.map_or((tried.age(), Duration::ZERO), |snapshot| {
                    (snapshot.checked.age(), snapshot.took * AHEAD_REST_FACTOR)
                });
                if age < self.ahead.max(rest) {
                    continue;
                }
                let server = Arc::clone(&self);
                finish(async move { server.check(AHEAD_FULL_SCAN_INTERVAL).await }).await;
            }
            tried = Checked::now();
        }
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return false;
        };
        value
            .to_str()
            .ok()
            .and_then(|value| value.split_once(' '))
            .is_some_and(|(scheme, token)| {
                scheme.eq_ignore_ascii_case("bearer")
                    && bool::from(token.as_bytes().ct_eq(self.token.as_bytes()))
            })
    }

    async fn respond<B>(self: Arc<Self>, request: Request<B>) -> Response<Body> {
        let path = request.uri().path();
        if !matches!(
            path,
            "/v1/health" | "/v1/graph" | "/v1/events" | "/v1/usage" | "/v1/sessions" | "/v1/hourly"
        ) {
            return error(StatusCode::NOT_FOUND, "not_found");
        }
        if request.method() != Method::GET {
            let mut response = error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET"));
            return response;
        }
        if path == "/v1/health" {
            return json(
                StatusCode::OK,
                &serde_json::json!({
                    "name": "tokscale",
                    "schemaVersion": SCHEMA_VERSION,
                    "version": env!("CARGO_PKG_VERSION"),
                    "routes": ["graph", "events", "usage", "sessions", "hourly"],
                }),
            );
        }
        if !self.authorized(request.headers()) {
            let mut response = error(StatusCode::UNAUTHORIZED, "unauthorized");
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            return response;
        }
        match path {
            "/v1/graph" => self.graph(request.headers()).await,
            "/v1/usage" => self.usage.respond(request.headers()).await,
            "/v1/sessions" => self.sessions.respond(request.headers()).await,
            "/v1/hourly" => self.hourly.respond(request.headers()).await,
            _ => self.events().await,
        }
    }

    async fn graph(self: Arc<Self>, headers: &HeaderMap) -> Response<Body> {
        let Some(snapshot) = self.ready(accepted_age(headers)).await else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "usage_unavailable");
        };
        let age = snapshot.checked.age().as_secs();
        let mut response = tagged(headers, &snapshot.status.revision, snapshot.body);
        if snapshot.status.checking {
            let headers = response.headers_mut();
            headers.insert(header::AGE, HeaderValue::from(age));
            headers.insert(CHECKING_HEADER, HeaderValue::from_static("true"));
        }
        if snapshot.status.stale {
            response
                .headers_mut()
                .insert(STALE_HEADER, HeaderValue::from_static("true"));
        }
        response
    }

    async fn events(self: Arc<Self>) -> Response<Body> {
        let Ok(permit) = Arc::clone(&self.streams).try_acquire_owned() else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "too_many_streams");
        };
        if self.ready(Duration::MAX).await.is_none() {
            return error(StatusCode::SERVICE_UNAVAILABLE, "usage_unavailable");
        }
        let mut receiver = self.latest.subscribe();
        // Deliver the current status first instead of waiting for a change.
        receiver.mark_changed();
        let mut response = Response::new(event_stream(receiver, permit));
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        // nginx would otherwise hold events back until its buffer is full.
        headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
        response
    }
}

fn event_stream(receiver: watch::Receiver<Option<Snapshot>>, permit: OwnedSemaphorePermit) -> Body {
    let events = futures::stream::unfold((receiver, permit), |(mut receiver, permit)| async move {
        let text = match tokio::time::timeout(KEEP_ALIVE, receiver.changed()).await {
            Err(_) => ": keep-alive\n\n".to_owned(),
            Ok(Err(_)) => return None,
            Ok(Ok(())) => {
                let status = receiver.borrow_and_update().as_ref()?.status.clone();
                let data = serde_json::to_string(&status).ok()?;
                format!("event: status\ndata: {data}\n\n")
            }
        };
        Some((Frame::data(Bytes::from(text)), (receiver, permit)))
    });
    StreamBody::new(events.map(Ok::<_, Infallible>)).boxed_unsync()
}

/// How old a report the device takes instead of waiting for a scan. `max-stale` is the
/// standard way to ask for more than the default.
fn accepted_age(headers: &HeaderMap) -> Duration {
    headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|directive| {
            let (name, seconds) = match directive.split_once('=') {
                Some((name, seconds)) => (name, seconds.trim().parse().ok()),
                None => (directive, Some(u64::MAX)),
            };
            name.trim()
                .eq_ignore_ascii_case("max-stale")
                .then_some(seconds)?
        })
        .map_or(READY_LIMIT, |seconds| {
            Duration::from_secs(seconds).max(READY_LIMIT)
        })
}

/// Send a body with its revision as the `ETag`, or `304` when the device has it.
fn tagged(headers: &HeaderMap, revision: &str, body: Bytes) -> Response<Body> {
    let etag = format!("\"{revision}\"");
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|value| value.as_bytes() == etag.as_bytes());
    let mut response = if unchanged {
        reply(StatusCode::NOT_MODIFIED, Bytes::new())
    } else {
        reply(StatusCode::OK, body)
    };
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response
}

fn reply(status: StatusCode, body: Bytes) -> Response<Body> {
    let mut response = Response::new(Full::new(body).boxed_unsync());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn json(status: StatusCode, value: &serde_json::Value) -> Response<Body> {
    reply(status, value.to_string().into())
}

fn error(status: StatusCode, code: &str) -> Response<Body> {
    json(status, &serde_json::json!({ "error": code }))
}

/// Usage is served over plain HTTP, so only accept addresses that stay on this
/// machine, a private network, or a tailnet. `0.0.0.0` would also expose the
/// port on whatever network the machine joins next.
fn is_private_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback() || ip.is_private() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
    }
}

fn parse_bind(value: &str) -> Result<SocketAddr, String> {
    let address: SocketAddr = value
        .parse()
        .map_err(|_| "expected an IP address and port, such as 127.0.0.1:17425".to_owned())?;
    if !is_private_address(address.ip()) {
        return Err("use a loopback, private network, or Tailscale address".to_owned());
    }
    Ok(address)
}

/// The origin of a reverse proxy. It is only shown for pairing, so a mistake would not
/// appear until a device fails to connect.
fn parse_url(value: &str) -> Result<String, String> {
    reqwest::Url::parse(value)
        .ok()
        .filter(|url| {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .map(|url| url.origin().ascii_serialization())
        .ok_or_else(|| {
            "expected an HTTPS address without a path, such as https://usage.example.com".to_owned()
        })
}

pub(super) fn local_address() -> SocketAddr {
    (Ipv4Addr::LOCALHOST, DEFAULT_PORT).into()
}

/// What a device connects to: the reverse proxy when there is one, or this server.
pub(super) fn pairing_urls(addresses: &[SocketAddr], url: Option<&str>) -> Vec<String> {
    match url {
        Some(url) => vec![url.to_owned()],
        None => addresses
            .iter()
            .map(|address| format!("http://{address}"))
            .collect(),
    }
}

/// The address this computer uses to reach `target`. Connecting a UDP socket only
/// asks the system for a route; it sends nothing.
fn address_towards(target: Ipv4Addr) -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((target, DEFAULT_PORT)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// This computer's Tailscale address, then its private network address. The order
/// matters: a paired device tries them in turn, and Tailscale also works away.
fn shareable_addresses(route: impl Fn(Ipv4Addr) -> Option<IpAddr>) -> Vec<IpAddr> {
    // Tailscale's own resolver, then a documentation address that only the
    // default route can serve (RFC 5737).
    let tailscale = Ipv4Addr::new(100, 100, 100, 100);
    let elsewhere = Ipv4Addr::new(192, 0, 2, 1);
    let is_tailscale = |ip: &IpAddr| matches!(ip, IpAddr::V4(ip) if ip.octets()[0] == 100);
    let mut addresses: Vec<_> = route(tailscale).filter(is_tailscale).into_iter().collect();
    addresses.extend(route(elsewhere));
    addresses.dedup();
    addresses.retain(|ip| is_private_address(*ip) && !ip.is_loopback());
    addresses
}

/// A QR code is for another device, so it needs an address that device can reach.
/// Without one, stay on this computer until `--bind` says otherwise.
fn default_addresses(
    qr: bool,
    route: impl Fn(Ipv4Addr) -> Option<IpAddr>,
) -> Result<Vec<SocketAddr>> {
    if !qr {
        return Ok(vec![local_address()]);
    }
    let addresses = shareable_addresses(route);
    anyhow::ensure!(
        !addresses.is_empty(),
        "No Tailscale or private network address found. Connect to one of them, or pass --bind with an address"
    );
    Ok(addresses
        .into_iter()
        .map(|ip| SocketAddr::new(ip, DEFAULT_PORT))
        .collect())
}

#[derive(Serialize, Deserialize)]
struct StoredToken {
    token: String,
}

pub(super) fn token_path() -> PathBuf {
    crate::paths::get_config_dir().join(TOKEN_FILE)
}

fn open_token_lock(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let path = path.with_extension("lock");
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("Could not open {}", path.display()))
}

/// The token, and a lock that keeps it from being replaced until it is dropped.
fn use_token(path: &Path) -> Result<(String, File)> {
    let lock = open_token_lock(path)?;
    fs2::FileExt::lock_shared(&lock).context("Could not lock the access token")?;
    Ok((load_or_create_token(path, false)?, lock))
}

/// Fails while a server started with `tokscale serve` runs, because it would keep
/// accepting the token it read. No server reads the token until the lock is dropped.
pub(super) fn lock_token_for_reset(path: &Path) -> Result<File> {
    let lock = open_token_lock(path)?;
    match fs2::FileExt::try_lock_exclusive(&lock) {
        Ok(()) => Ok(lock),
        Err(error) if is_lock_contention(&error) => anyhow::bail!(
            "`tokscale serve` is running in another terminal and would keep accepting the current token. Stop it there first, then reset the token"
        ),
        Err(error) => Err(error).context("Could not lock the access token"),
    }
}

/// Like [`lock_token_for_reset`], and also fails while a background server runs. That
/// one takes its own lock before it reads the token, so one that starts meanwhile is
/// seen here or reads the new token.
pub(super) fn lock_unused_token(path: &Path, background: impl Fn() -> bool) -> Result<File> {
    let lock = lock_token_for_reset(path)?;
    anyhow::ensure!(
        !background(),
        "Background sharing is on. Replace its token with `tokscale serve enable --reset-token`"
    );
    Ok(lock)
}

pub(super) fn load_or_create_token(path: &Path, reset: bool) -> Result<String> {
    if !reset {
        match std::fs::read(path) {
            Ok(bytes) => {
                let stored: StoredToken = serde_json::from_slice(&bytes)
                    .ok()
                    .filter(|stored: &StoredToken| {
                        stored.token.len() >= 32
                            && stored.token.bytes().all(|b| b.is_ascii_alphanumeric())
                    })
                    .with_context(|| {
                        format!(
                            "{} is not a valid serve token. Pass --reset-token to replace it",
                            path.display()
                        )
                    })?;
                return Ok(stored.token);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to read {}", path.display()))
            }
        }
    }
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let stored = serde_json::to_vec_pretty(&StoredToken {
        token: token.clone(),
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::commands::usage::helpers::atomic_write_secret(path, &stored)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(token)
}

fn pairing_payload(urls: &[String], token: &str) -> String {
    serde_json::json!({
        "type": "tokscale-serve",
        "schemaVersion": SCHEMA_VERSION,
        "urls": urls,
        "token": token,
    })
    .to_string()
}

fn print_pairing(addresses: &[SocketAddr], url: Option<&str>, token: &str, qr: bool) -> Result<()> {
    use colored::Colorize;

    println!("\n  {}\n", "Tokscale - Serve".cyan());
    for address in addresses {
        println!("  Sharing usage at {}", format!("http://{address}").bold());
    }
    println!(
        "  {}",
        format!("Access token: {}", token_path().display()).bright_black()
    );
    if let Some(url) = url {
        println!("  Devices connect through {}", url.bold());
    } else if addresses.iter().all(|address| address.ip().is_loopback()) {
        println!(
            "  {}",
            "Only this computer can connect. To pair a phone, pass --qr.".bright_black()
        );
    }
    if qr {
        print_code(&pairing_urls(addresses, url), token)?;
    }
    println!("\n  {}\n", "Press Ctrl+C to stop.".bright_black());
    Ok(())
}

/// Shows what a device needs to pair, for scanning and for typing.
pub(super) fn print_code(urls: &[String], token: &str) -> Result<()> {
    use colored::Colorize;
    use qrcode::render::unicode::Dense1x2;

    let code =
        qrcode::QrCode::new(pairing_payload(urls, token)).context("Failed to generate QR code")?;
    let image = code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build();
    println!(
        "\n  {}\n",
        "Anyone with this code or token can read your usage until you pass --reset-token.".yellow()
    );
    for line in image.lines() {
        println!("  {line}");
    }
    println!("\n  Without a camera, enter these on the device:\n");
    for url in urls {
        println!("  Address  {url}");
    }
    println!("  Token    {token}");
    Ok(())
}

async fn accept(listener: TcpListener, server: Arc<Server>, connections: Arc<Semaphore>) {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                // Running out of file descriptors clears up on its own; a tight
                // loop would only make it worse.
                eprintln!("  Could not accept a connection: {error}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        // After accepting: a listener for a network the computer has left waits here
        // forever, and must not hold a place that a connected device needs.
        let Ok(permit) = Arc::clone(&connections).acquire_owned().await else {
            return;
        };
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            let _permit = permit;
            let service = hyper::service::service_fn(move |request| {
                let server = Arc::clone(&server);
                async move { Ok::<_, Infallible>(server.respond(request).await) }
            });
            // A device leaving mid-response is routine, not a server error.
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

/// Adds a listener for each address this computer gains while running, such as
/// after joining Wi-Fi or getting a new address. Earlier listeners stay, so a
/// network that comes back keeps working.
async fn follow_addresses(
    mut known: Vec<SocketAddr>,
    interval: Duration,
    find: impl Fn() -> Vec<SocketAddr>,
    mut added: impl FnMut(Vec<(TcpListener, SocketAddr)>),
) {
    loop {
        let mut listeners = Vec::new();
        for address in find() {
            if known.contains(&address) {
                continue;
            }
            // A new address can take a moment to become usable; the next look tries again.
            if let Ok(listener) = TcpListener::bind(address).await {
                known.push(address);
                // The system chooses the port when `address` asks for port 0.
                let bound = listener.local_addr().unwrap_or(address);
                listeners.push((listener, bound));
            }
        }
        if !listeners.is_empty() {
            added(listeners);
        }
        tokio::time::sleep(interval).await;
    }
}

/// Starts checking usage, so a report is ready before the first device asks.
fn start(reports: Reports, interval: Duration, token: String) -> (Arc<Server>, Arc<Semaphore>) {
    // Before the first scan. An app that bundles another Tokscale version would
    // otherwise discard what this server saves, and the other way around.
    if let Err(error) = tokscale_core::use_own_source_cache(CACHE_NAME) {
        eprintln!("  Using the shared session cache: {error}");
    }
    let server = Server::new(reports, interval, token);
    tokio::spawn(Arc::clone(&server).keep_fresh());
    let first = Arc::clone(&server);
    tokio::spawn(async move { first.current().await });
    (server, Arc::new(Semaphore::new(MAX_CONNECTIONS)))
}

pub fn run(args: ServeArgs, reports: Reports) -> Result<()> {
    if args.reset_token {
        // First, because an address in use would otherwise be the only error shown.
        lock_unused_token(&token_path(), super::serve_background::is_running)?;
    }
    // Only addresses found automatically are followed; `--bind` is an exact choice.
    let shared = args.qr && args.url.is_none();
    let follow = shared && args.bind.is_empty();
    let bind = if args.bind.is_empty() {
        default_addresses(shared, address_towards)?
    } else {
        args.bind
    };
    tokio::runtime::Runtime::new()?.block_on(async move {
        let mut listeners = Vec::with_capacity(bind.len());
        for address in &bind {
            listeners.push(TcpListener::bind(address).await.with_context(|| {
                if super::serve_background::is_running() {
                    format!("Background sharing already uses {address}. Pair a device with `tokscale serve status --qr`")
                } else {
                    format!("Failed to listen on {address}")
                }
            })?);
        }
        let addresses = listeners
            .iter()
            .map(TcpListener::local_addr)
            .collect::<std::io::Result<Vec<_>>>()?;
        // After listening, so a failed start does not replace the token.
        if args.reset_token {
            let _lock =
                lock_unused_token(&token_path(), super::serve_background::is_running)?;
            load_or_create_token(&token_path(), true)?;
        }
        let (token, _in_use) = use_token(&token_path())?;
        print_pairing(&addresses, args.url.as_deref(), &token, args.qr)?;
        let (server, connections) = start(reports, Duration::from_secs(args.interval), token);
        if follow {
            let (server, connections) = (Arc::clone(&server), Arc::clone(&connections));
            tokio::spawn(follow_addresses(
                addresses,
                ADDRESS_INTERVAL,
                || default_addresses(true, address_towards).unwrap_or_default(),
                move |listeners| {
                    for (listener, address) in listeners {
                        println!("  Now also sharing usage at http://{address}");
                        tokio::spawn(accept(
                            listener,
                            Arc::clone(&server),
                            Arc::clone(&connections),
                        ));
                    }
                },
            ));
        }
        futures::future::join_all(
            listeners
                .into_iter()
                .map(|listener| accept(listener, Arc::clone(&server), Arc::clone(&connections))),
        )
        .await;
        Ok(())
    })
}

/// Shares until `stop` returns true. Unlike [`run`], this keeps trying when an address
/// is not available, because it can start before the computer has joined a network.
/// `changed` receives every address in use, after each look that found another.
pub(super) fn run_background(
    bind: Vec<SocketAddr>,
    interval: Duration,
    reports: Reports,
    changed: impl Fn(&[SocketAddr]),
    stop: impl Fn() -> bool,
) -> Result<()> {
    anyhow::ensure!(
        bind.iter().all(|address| is_private_address(address.ip())),
        "Background sharing accepts only loopback, private network, and Tailscale addresses"
    );
    // The caller holds the background lock, which already prevents a reset.
    let (token, _) = use_token(&token_path())?;
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let (server, connections) = start(reports, interval, token);
        let mut shared = Vec::new();
        let sharing = follow_addresses(
            Vec::new(),
            ADDRESS_INTERVAL,
            || {
                if bind.is_empty() {
                    default_addresses(true, address_towards).unwrap_or_default()
                } else {
                    bind.clone()
                }
            },
            |listeners| {
                for (listener, address) in listeners {
                    println!("Sharing usage at http://{address}");
                    shared.push(address);
                    tokio::spawn(accept(
                        listener,
                        Arc::clone(&server),
                        Arc::clone(&connections),
                    ));
                }
                changed(&shared);
            },
        );
        let stopped = async {
            while !stop() {
                tokio::time::sleep(STOP_INTERVAL).await;
            }
        };
        tokio::select! {
            () = sharing => {}
            () = stopped => {}
        }
    });
    // A scan can take many seconds, and nobody is waiting for its result.
    runtime.shutdown_background();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn report(revision: &str) -> Report {
        Report {
            revision: revision.to_owned(),
            body: format!(r#"{{"revision":"{revision}"}}"#).into_bytes(),
            empty_handed: false,
        }
    }

    fn unused(name: &'static str) -> Arc<Build> {
        Arc::new(move || panic!("{name} was not requested"))
    }

    fn graph_server(
        graph: impl Fn() -> Result<Report> + Send + Sync + 'static,
        interval: Duration,
        token: String,
    ) -> Arc<Server> {
        let reports = Reports {
            graph: Arc::new(graph),
            sources: Arc::new(|| None),
            usage: unused("usage"),
            sessions: unused("sessions"),
            hourly: unused("hourly"),
        };
        Server::new(reports, interval, token)
    }

    fn request(method: &str, path: &str, headers: &[(&str, &str)]) -> Request<()> {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.body(()).unwrap()
    }

    fn bearer() -> (&'static str, &'static str) {
        ("authorization", "Bearer 0123456789abcdef0123456789abcdef")
    }

    async fn text(response: Response<Body>) -> String {
        let body = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(body.to_vec()).unwrap()
    }

    async fn next_status(body: &mut Body) -> serde_json::Value {
        let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
        let text = std::str::from_utf8(&frame).unwrap();
        let data = text.strip_prefix("event: status\ndata: ").unwrap();
        serde_json::from_str(data).unwrap()
    }

    #[test]
    fn bind_accepts_only_private_addresses() {
        for address in [
            "127.0.0.1:1",
            "10.0.0.2:1",
            "172.16.4.1:1",
            "192.168.1.9:1",
            "100.64.0.1:1",
            "100.127.255.254:1",
            "[::1]:1",
            "[fd7a:115c:a1e0::1]:1",
        ] {
            assert!(parse_bind(address).is_ok(), "{address}");
        }
        for address in [
            "0.0.0.0:1",
            "8.8.8.8:1",
            "100.63.0.1:1",
            "100.128.0.1:1",
            "172.32.0.1:1",
            "[::]:1",
            "[2001:db8::1]:1",
            "localhost:1",
            "127.0.0.1",
        ] {
            assert!(parse_bind(address).is_err(), "{address}");
        }
    }

    #[test]
    fn a_pairing_code_uses_addresses_another_device_can_reach() {
        let ip = |value: &str| Some(value.parse::<IpAddr>().unwrap());
        let found = |tailscale: Option<IpAddr>, elsewhere: Option<IpAddr>| {
            default_addresses(true, |target| {
                if target.octets()[0] == 100 {
                    tailscale
                } else {
                    elsewhere
                }
            })
            .map(|addresses| {
                let shown: Vec<_> = addresses.iter().map(ToString::to_string).collect();
                shown.join(" ")
            })
        };
        let (tailnet, lan) = (ip("100.101.2.3"), ip("192.168.1.9"));
        assert_eq!(
            found(tailnet, lan).unwrap(),
            "100.101.2.3:17425 192.168.1.9:17425"
        );
        // Without Tailscale, its resolver is reached through the default route.
        assert_eq!(found(lan, lan).unwrap(), "192.168.1.9:17425");
        // A Tailscale exit node carries the default route as well.
        assert_eq!(found(tailnet, tailnet).unwrap(), "100.101.2.3:17425");
        assert_eq!(found(tailnet, None).unwrap(), "100.101.2.3:17425");
        for unusable in [None, ip("203.0.113.7"), ip("127.0.0.1")] {
            assert!(found(None, unusable).is_err());
        }
    }

    #[test]
    fn without_a_pairing_code_only_this_computer_can_connect() {
        let addresses = default_addresses(false, |_| panic!("no route is needed")).unwrap();
        assert_eq!(addresses, ["127.0.0.1:17425".parse().unwrap()]);
    }

    #[tokio::test]
    async fn a_network_joined_later_is_shared_once() {
        // Port 0 stands for an address that is already shared; the spare one appears later.
        let shared: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let spare = std::net::TcpListener::bind(shared).unwrap();
        let joined = spare.local_addr().unwrap();
        drop(spare);
        let looks = AtomicUsize::new(0);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let follow = follow_addresses(
            vec![shared],
            Duration::from_millis(5),
            || match looks.fetch_add(1, Ordering::SeqCst) {
                0 => vec![shared],
                // Losing every network must not drop or repeat a listener.
                2 => vec![],
                _ => vec![shared, joined],
            },
            |listeners| sender.send(listeners).unwrap(),
        );
        let _ = tokio::time::timeout(Duration::from_millis(300), follow).await;
        assert!(looks.load(Ordering::SeqCst) > 3);
        let listeners = receiver.try_recv().unwrap();
        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].1, joined);
        assert!(receiver.try_recv().is_err());
        assert!(tokio::net::TcpStream::connect(joined).await.is_ok());
    }

    #[tokio::test]
    async fn an_address_in_use_is_shared_once_it_is_free() {
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = busy.local_addr().unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let follow = follow_addresses(
            Vec::new(),
            Duration::from_millis(5),
            || vec![address],
            |listeners| sender.send(listeners).unwrap(),
        );
        tokio::pin!(follow);
        let _ = tokio::time::timeout(Duration::from_millis(100), &mut follow).await;
        assert!(receiver.try_recv().is_err());
        drop(busy);
        let _ = tokio::time::timeout(Duration::from_millis(300), &mut follow).await;
        assert_eq!(receiver.try_recv().unwrap()[0].1, address);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn usage_requires_the_exact_token() {
        let scans = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&scans);
        let server = graph_server(
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(report("a"))
            },
            Duration::from_secs(30),
            TOKEN.to_owned(),
        );
        let wrong = ("authorization", "Bearer 0123456789abcdef0123456789abcdeg");
        let basic = ("authorization", "Basic 0123456789abcdef0123456789abcdef");
        for path in [
            "/v1/graph",
            "/v1/events",
            "/v1/usage",
            "/v1/sessions",
            "/v1/hourly",
        ] {
            for headers in [&[][..], &[wrong], &[basic], &[bearer(), bearer()]] {
                let response = Arc::clone(&server)
                    .respond(request("GET", path, headers))
                    .await;
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
                assert_eq!(text(response).await, r#"{"error":"unauthorized"}"#);
            }
        }
        assert_eq!(scans.load(Ordering::SeqCst), 0);

        let response = server
            .respond(request("GET", "/v1/graph", &[bearer()]))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(text(response).await, r#"{"revision":"a"}"#);
    }

    #[tokio::test]
    async fn health_is_public_and_every_route_is_read_only() {
        let server = graph_server(
            || panic!("health must not scan"),
            Duration::from_secs(30),
            TOKEN.to_owned(),
        );
        let health = Arc::clone(&server)
            .respond(request("GET", "/v1/health", &[]))
            .await;
        let health: serde_json::Value = serde_json::from_str(&text(health).await).unwrap();
        assert_eq!(health["name"], "tokscale");
        assert_eq!(health["schemaVersion"], SCHEMA_VERSION);

        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            for path in [
                "/v1/health",
                "/v1/graph",
                "/v1/events",
                "/v1/usage",
                "/v1/sessions",
                "/v1/hourly",
            ] {
                let response = Arc::clone(&server)
                    .respond(request(method, path, &[bearer()]))
                    .await;
                assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            }
        }
        let missing = server
            .respond(request("GET", "/v1/settings", &[bearer()]))
            .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unchanged_usage_is_not_sent_again() {
        let server = graph_server(
            || Ok(report("a")),
            Duration::from_secs(30),
            TOKEN.to_owned(),
        );
        let first = Arc::clone(&server)
            .respond(request("GET", "/v1/graph", &[bearer()]))
            .await;
        let etag = first.headers()[header::ETAG].to_str().unwrap().to_owned();
        let again = server
            .respond(request(
                "GET",
                "/v1/graph",
                &[bearer(), ("if-none-match", &etag)],
            ))
            .await;
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(text(again).await, "");
    }

    #[tokio::test]
    async fn simultaneous_requests_share_one_scan() {
        let scans = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&scans);
        let server = graph_server(
            move || {
                std::thread::sleep(Duration::from_millis(50));
                Ok(report(&counter.fetch_add(1, Ordering::SeqCst).to_string()))
            },
            Duration::from_secs(30),
            TOKEN.to_owned(),
        );
        let (first, second) = tokio::join!(server.current(), server.current());
        assert_eq!(first.unwrap().status.revision, "0");
        assert_eq!(second.unwrap().status.revision, "0");
        assert_eq!(scans.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_reconnecting_device_gets_the_last_usage_without_waiting_for_a_scan() {
        let scans = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&scans);
        let slow = Duration::from_millis(400);
        let server = graph_server(
            move || {
                let scan = counter.fetch_add(1, Ordering::SeqCst);
                if scan > 0 {
                    std::thread::sleep(slow);
                }
                Ok(report(&scan.to_string()))
            },
            Duration::from_millis(10),
            TOKEN.to_owned(),
        );
        server.current().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let asked = Instant::now();
        // The second request arrives while the first one's scan is running.
        for _ in 0..2 {
            let answer = Arc::clone(&server)
                .respond(request("GET", "/v1/graph", &[bearer()]))
                .await;
            assert_eq!(text(answer).await, r#"{"revision":"0"}"#);
        }
        let events = Arc::clone(&server)
            .respond(request("GET", "/v1/events", &[bearer()]))
            .await;
        let mut body = events.into_body();
        assert_eq!(next_status(&mut body).await["revision"], "0");
        assert!(asked.elapsed() < slow / 2);
        assert_eq!(next_status(&mut body).await["revision"], "1");
    }

    #[tokio::test]
    async fn a_device_that_gives_up_does_not_make_the_next_one_scan_again() {
        let scans = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&scans);
        let build = move || {
            counter.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            Ok(report("only"))
        };
        let reports = Reports {
            graph: Arc::new(build.clone()),
            sources: Arc::new(|| None),
            usage: unused("usage"),
            sessions: Arc::new(build),
            hourly: unused("hourly"),
        };
        let server = Server::new(reports, Duration::from_secs(30), TOKEN.to_owned());
        for (path, expected) in [("/v1/graph", 1), ("/v1/sessions", 2)] {
            let ask = || Arc::clone(&server).respond(request("GET", path, &[bearer()]));
            for _ in 0..2 {
                assert!(tokio::time::timeout(Duration::from_millis(50), ask())
                    .await
                    .is_err());
            }
            assert_eq!(text(ask().await).await, r#"{"revision":"only"}"#);
            assert_eq!(scans.load(Ordering::SeqCst), expected, "{path}");
        }
    }

    #[tokio::test]
    async fn a_failed_read_is_not_repeated_on_every_request() {
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let usage = OnDemand::new(
            "usage",
            Arc::new(move || match counter.fetch_add(1, Ordering::SeqCst) {
                0 => anyhow::bail!("signed out"),
                read => Ok(Report {
                    empty_handed: read != 2,
                    ..report(&read.to_string())
                }),
            }),
            Duration::from_secs(900),
        );
        assert!(usage.current().await.is_none());
        assert!(usage.current().await.is_none());
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        // Without an earlier result, one that found nothing is still worth sending.
        for (revision, stale) in [("1", false), ("2", false), ("2", true)] {
            // The computer slept: only the wall clock moved.
            let mut latest = usage.latest.lock().await;
            latest.checked.as_mut().unwrap().wall -= Duration::from_secs(901);
            drop(latest);
            let built = usage.current().await.unwrap();
            assert_eq!((built.revision.as_str(), built.stale), (revision, stale));
        }
        assert_eq!(reads.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn an_idle_listener_leaves_room_for_a_connected_device() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = graph_server(
            || Ok(report("1")),
            Duration::from_secs(30),
            TOKEN.to_owned(),
        );
        let connections = Arc::new(Semaphore::new(1));
        let mut address = None;
        for _ in 0..3 {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            address = Some(listener.local_addr().unwrap());
            tokio::spawn(accept(
                listener,
                Arc::clone(&server),
                Arc::clone(&connections),
            ));
            tokio::task::yield_now().await;
        }
        let mut stream = tokio::net::TcpStream::connect(address.unwrap())
            .await
            .unwrap();
        stream
            .write_all(b"GET /v1/health HTTP/1.1\r\nhost: a\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut answer))
            .await
            .unwrap()
            .unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    }

    #[tokio::test]
    async fn after_a_quiet_spell_a_device_can_have_the_last_usage_first() {
        let scans = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&scans);
        let slow = Duration::from_millis(400);
        let server = graph_server(
            move || {
                let scan = counter.fetch_add(1, Ordering::SeqCst);
                if scan > 0 {
                    std::thread::sleep(slow);
                }
                Ok(report(&scan.to_string()))
            },
            Duration::from_secs(30),
            TOKEN.to_owned(),
        );
        let quiet = || {
            server.latest.send_modify(|latest| {
                latest.as_mut().unwrap().checked.wall -= Duration::from_secs(660);
            });
        };
        let graph = |directive: &'static str| {
            let headers = [bearer(), ("cache-control", directive)];
            Arc::clone(&server).respond(request("GET", "/v1/graph", &headers))
        };
        server.current().await.unwrap();
        quiet();

        let asked = Instant::now();
        let kept = graph("max-stale").await;
        assert_eq!(kept.headers()[CHECKING_HEADER], "true");
        let age = kept.headers()[header::AGE].to_str().unwrap();
        assert!((660..670).contains(&age.parse::<u64>().unwrap()));
        assert_eq!(text(kept).await, r#"{"revision":"0"}"#);
        let events = Arc::clone(&server)
            .respond(request("GET", "/v1/events", &[bearer()]))
            .await;
        let mut body = events.into_body();
        let first = next_status(&mut body).await;
        assert_eq!(
            (&first["revision"], &first["checking"]),
            (&"0".into(), &true.into())
        );
        assert!(asked.elapsed() < slow / 2);
        let next = next_status(&mut body).await;
        assert_eq!(
            (&next["revision"], &next["checking"]),
            (&"1".into(), &false.into())
        );

        // A device that did not ask for it, or takes less, waits for the new scan.
        for (directive, revision) in [("no-cache", "2"), ("max-stale=60", "3")] {
            quiet();
            let fresh = graph(directive).await;
            assert!(fresh.headers().get(CHECKING_HEADER).is_none());
            assert!(fresh.headers().get(header::AGE).is_none());
            assert_eq!(text(fresh).await, format!(r#"{{"revision":"{revision}"}}"#));
        }
    }

    #[tokio::test]
    async fn unchanged_sources_are_checked_without_a_scan() {
        let scans = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(AtomicUsize::new(0));
        let (counter, files) = (Arc::clone(&scans), Arc::clone(&state));
        let reports = Reports {
            graph: Arc::new(move || {
                Ok(report(&counter.fetch_add(1, Ordering::SeqCst).to_string()))
            }),
            sources: Arc::new(move || Some(files.load(Ordering::SeqCst).to_string())),
            usage: unused("usage"),
            sessions: unused("sessions"),
            hourly: unused("hourly"),
        };
        let server = Server::new(reports, Duration::ZERO, TOKEN.to_owned());
        let first = server.current().await.unwrap();
        let again = server.current().await.unwrap();
        assert_eq!(again.status.revision, "0");
        assert!(again.checked.at > first.checked.at);
        assert_eq!(scans.load(Ordering::SeqCst), 1);

        state.store(1, Ordering::SeqCst);
        assert_eq!(server.current().await.unwrap().status.revision, "1");
        // Other things can change usage too, so an old scan is repeated anyway.
        server.latest.send_modify(|latest| {
            latest.as_mut().unwrap().scanned -= FULL_SCAN_INTERVAL;
        });
        assert_eq!(server.current().await.unwrap().status.revision, "2");
    }

    #[tokio::test]
    async fn a_slow_scan_is_followed_by_a_rest_as_long() {
        let server = graph_server(|| Ok(report("a")), Duration::ZERO, TOKEN.to_owned());
        let mut snapshot = server.current().await.unwrap();
        assert!(server.due(&snapshot));
        snapshot.took = Duration::from_secs(10);
        assert!(!server.due(&snapshot));
        assert!(server.due_in(&snapshot) > Duration::from_secs(5));
        snapshot.scanned -= Duration::from_secs(10);
        assert!(server.due(&snapshot));
    }

    #[tokio::test]
    async fn a_failed_scan_keeps_the_last_usage_and_marks_it_stale() {
        let scans = AtomicUsize::new(0);
        let server = graph_server(
            move || match scans.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(report("a")),
                1 => anyhow::bail!("unreadable"),
                2 => panic!("parser bug"),
                _ => Ok(report("b")),
            },
            Duration::ZERO,
            TOKEN.to_owned(),
        );
        assert!(!server.current().await.unwrap().status.stale);
        for _ in 0..2 {
            let kept = server.current().await.unwrap();
            assert!(kept.status.stale);
            assert_eq!(kept.status.revision, "a");
        }
        let recovered = server.current().await.unwrap();
        assert!(!recovered.status.stale);
        assert_eq!(recovered.status.revision, "b");
    }

    #[tokio::test]
    async fn a_first_scan_failure_is_not_reported_as_empty_usage() {
        let server = graph_server(
            || anyhow::bail!("unreadable"),
            Duration::from_secs(30),
            TOKEN.to_owned(),
        );
        for path in ["/v1/graph", "/v1/events"] {
            let response = Arc::clone(&server)
                .respond(request("GET", path, &[bearer()]))
                .await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[tokio::test]
    async fn events_report_each_check_and_checks_slow_down_when_nobody_listens() {
        let scans = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&scans);
        let server = graph_server(
            move || Ok(report(&counter.fetch_add(1, Ordering::SeqCst).to_string())),
            Duration::from_millis(20),
            TOKEN.to_owned(),
        );
        let worker = tokio::spawn(Arc::clone(&server).keep_fresh());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(scans.load(Ordering::SeqCst), 0);

        let response = Arc::clone(&server)
            .respond(request("GET", "/v1/events", &[bearer()]))
            .await;
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let mut body = response.into_body();
        let first = next_status(&mut body).await;
        assert_eq!(first["revision"], "0");
        assert_eq!(first["stale"], false);
        assert_ne!(next_status(&mut body).await["revision"], "0");

        drop(body);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let settled = scans.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(scans.load(Ordering::SeqCst), settled);
        assert_eq!(server.streams.available_permits(), MAX_STREAMS);
        worker.abort();
    }

    #[tokio::test]
    async fn usage_is_counted_ahead_for_the_next_device() {
        let scans = Arc::new(AtomicUsize::new(0));
        let checks = Arc::new(AtomicUsize::new(0));
        let files = Arc::new(AtomicUsize::new(0));
        let (scanned, checked, state) =
            (Arc::clone(&scans), Arc::clone(&checks), Arc::clone(&files));
        let reports = Reports {
            graph: Arc::new(move || {
                Ok(report(&scanned.fetch_add(1, Ordering::SeqCst).to_string()))
            }),
            sources: Arc::new(move || {
                checked.fetch_add(1, Ordering::SeqCst);
                Some(state.load(Ordering::SeqCst).to_string())
            }),
            usage: unused("usage"),
            sessions: unused("sessions"),
            hourly: unused("hourly"),
        };
        let mut server = Server::new(reports, Duration::from_millis(10), TOKEN.to_owned());
        assert_eq!(server.ahead, AHEAD_INTERVAL);
        Arc::get_mut(&mut server).unwrap().ahead = Duration::from_millis(40);
        server.current().await.unwrap();
        // Older than a connected device would accept without another scan.
        server.latest.send_modify(|latest| {
            latest.as_mut().unwrap().scanned -= FULL_SCAN_INTERVAL;
        });

        let worker = tokio::spawn(Arc::clone(&server).keep_fresh());
        let until = |count: &Arc<AtomicUsize>, least: usize| {
            let count = Arc::clone(count);
            async move {
                while count.load(Ordering::SeqCst) < least {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        let limit = Duration::from_secs(5);
        tokio::time::timeout(limit, until(&checks, 3))
            .await
            .unwrap();
        assert_eq!(scans.load(Ordering::SeqCst), 1);

        files.store(1, Ordering::SeqCst);
        tokio::time::timeout(limit, until(&scans, 2)).await.unwrap();
        worker.abort();
    }

    #[tokio::test]
    async fn event_streams_are_limited() {
        let server = graph_server(
            || Ok(report("a")),
            Duration::from_secs(30),
            TOKEN.to_owned(),
        );
        let mut open = Vec::new();
        for _ in 0..MAX_STREAMS {
            open.push(
                Arc::clone(&server)
                    .respond(request("GET", "/v1/events", &[bearer()]))
                    .await,
            );
        }
        let refused = Arc::clone(&server)
            .respond(request("GET", "/v1/events", &[bearer()]))
            .await;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        open.pop();
        let accepted = server
            .respond(request("GET", "/v1/events", &[bearer()]))
            .await;
        assert_eq!(accepted.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn other_reports_are_built_only_when_asked_and_survive_a_failure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let mut server = Server::new(
            Reports {
                graph: unused("graph"),
                sources: Arc::new(|| None),
                usage: Arc::new(move || match counter.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(report("limits")),
                    _ => anyhow::bail!("provider is offline"),
                }),
                sessions: Arc::new(|| anyhow::bail!("unreadable")),
                hourly: Arc::new(|| Ok(report("hours"))),
            },
            Duration::from_secs(30),
            TOKEN.to_owned(),
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let get = |server: &Arc<Server>, path: &'static str| {
            Arc::clone(server).respond(request("GET", path, &[bearer()]))
        };

        let (first, second) = tokio::join!(get(&server, "/v1/usage"), get(&server, "/v1/usage"));
        assert!(first.headers().get(STALE_HEADER).is_none());
        assert_eq!(text(first).await, text(second).await);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let usage = &mut Arc::get_mut(&mut server).unwrap().usage;
        Arc::get_mut(usage).unwrap().interval = Duration::ZERO;
        let kept = get(&server, "/v1/usage").await;
        assert_eq!(kept.headers()[STALE_HEADER], "true");
        assert_eq!(text(kept).await, r#"{"revision":"limits"}"#);

        let failed = get(&server, "/v1/sessions").await;
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        let hours = get(&server, "/v1/hourly").await;
        assert_eq!(text(hours).await, r#"{"revision":"hours"}"#);
    }

    #[test]
    fn token_is_reused_until_reset_and_never_silently_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join(TOKEN_FILE);
        let first = load_or_create_token(&path, false).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(load_or_create_token(&path, false).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        std::fs::write(&path, "{}").unwrap();
        assert!(load_or_create_token(&path, false).is_err());
        let replaced = load_or_create_token(&path, true).unwrap();
        assert_ne!(replaced, first);
        assert_eq!(load_or_create_token(&path, false).unwrap(), replaced);
    }

    #[test]
    fn a_token_in_use_is_not_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join(TOKEN_FILE);
        let (token, first) = use_token(&path).unwrap();
        let (same, second) = use_token(&path).unwrap();
        assert_eq!(same, token);

        for server in [first, second] {
            let refused = lock_token_for_reset(&path).unwrap_err().to_string();
            assert!(refused.contains("another terminal"), "{refused}");
            drop(server);
        }
        let refused = lock_unused_token(&path, || true).unwrap_err().to_string();
        assert!(refused.contains("Background sharing is on"), "{refused}");

        let lock = lock_unused_token(&path, || false).unwrap();
        let replaced = load_or_create_token(&path, true).unwrap();
        // A server that starts during the reset waits, then reads the new token.
        let starting = {
            let path = path.clone();
            std::thread::spawn(move || use_token(&path).unwrap().0)
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!starting.is_finished());
        drop(lock);
        assert_eq!(starting.join().unwrap(), replaced);
        assert_ne!(replaced, token);
    }

    #[tokio::test]
    async fn a_port_chosen_by_the_system_is_reported() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let follow = follow_addresses(
            Vec::new(),
            Duration::from_millis(5),
            || vec!["127.0.0.1:0".parse().unwrap()],
            |listeners| sender.send(listeners).unwrap(),
        );
        let _ = tokio::time::timeout(Duration::from_millis(100), follow).await;
        let listeners = receiver.try_recv().unwrap();
        let (listener, address) = &listeners[0];
        assert_ne!(address.port(), 0);
        assert_eq!(listener.local_addr().unwrap(), *address);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn pairing_code_carries_every_address_and_the_serve_token() {
        let addresses = ["100.64.0.1:17425", "192.168.1.9:17425"].map(|a| a.parse().unwrap());
        let payload = pairing_payload(&pairing_urls(&addresses, None), TOKEN);
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["type"], "tokscale-serve");
        assert_eq!(
            payload["urls"],
            serde_json::json!(["http://100.64.0.1:17425", "http://192.168.1.9:17425"])
        );
        assert_eq!(payload["token"], TOKEN);

        let proxy = "https://usage.example.com";
        assert_eq!(pairing_urls(&addresses, Some(proxy)), [proxy]);
    }

    #[test]
    fn a_proxy_address_is_an_https_origin() {
        for (typed, origin) in [
            ("https://usage.example.com", "https://usage.example.com"),
            (
                "https://Usage.Example.com:443/",
                "https://usage.example.com",
            ),
            (
                "https://pc.tail1234.ts.net:8443",
                "https://pc.tail1234.ts.net:8443",
            ),
        ] {
            assert_eq!(parse_url(typed).as_deref(), Ok(origin));
        }
        for refused in [
            "usage.example.com",
            "http://usage.example.com",
            "https://me:secret@usage.example.com",
            "https://usage.example.com/tokscale",
            "https://usage.example.com/?a=1",
            "https://",
        ] {
            assert!(parse_url(refused).is_err(), "{refused}");
        }
    }
}
