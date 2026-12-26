#![cfg_attr(test, allow(dead_code))]

mod amp;
pub mod antigravity;
mod claude;
pub mod codex;
mod copilot;
mod cursor;
mod devin;
mod factory;
mod grok;
pub mod helpers;
mod kimi;
mod litellm;
mod minimax;
mod minimax_tokenplan;
mod opencode_go;
mod openrouter;
mod sakana;
#[cfg(test)]
mod test_server;
mod warp;
mod zai;

use anyhow::Result;

// ── Shared types ──

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UsageMetric {
    pub label: String,
    pub used_percent: f64,
    pub remaining_percent: f64,
    pub remaining_label: Option<String>,
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UsageResetCredits {
    pub available_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credits: Vec<UsageResetCredit>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UsageResetCredit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UsageCreditStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_credits: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlimited: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overage_limit_reached: Option<bool>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UsageSpendControl {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub individual_limit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reached: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UsageFreshness {
    pub fetched_at: u64,
    pub stale: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UsageOutput {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<UsageAccount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_source: Option<String>,
    pub plan: Option<String>,
    pub email: Option<String>,
    pub metrics: Vec<UsageMetric>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_credits: Option<UsageResetCredits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_status: Option<UsageCreditStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_control: Option<UsageSpendControl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freshness: Option<UsageFreshness>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UsageAccount {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub is_active: bool,
}

impl UsageAccount {
    pub fn label_name(&self) -> Option<&str> {
        self.label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
    }

    pub fn short_id(&self) -> String {
        let id = self.id.trim();
        if id.is_empty() {
            return "unknown".to_string();
        }

        let char_count = id.chars().count();
        if char_count <= 12 {
            return id.to_string();
        }

        let head: String = id.chars().take(6).collect();
        let tail: String = id
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{head}...{tail}")
    }

    pub fn display_name(&self) -> String {
        self.label_name()
            .map(str::to_string)
            .unwrap_or_else(|| format!("Account {}", self.short_id()))
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UsageFetchDiagnostic {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<UsageAccount>,
    #[serde(default)]
    pub kind: UsageFetchDiagnosticKind,
    #[serde(default)]
    pub severity: UsageFetchDiagnosticSeverity,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageFetchDiagnosticKind {
    #[default]
    FetchFailed,
    ImportCurrentLoginFailed,
    ProviderPanicked,
    PartialUsage,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageFetchDiagnosticSeverity {
    Info,
    Warning,
    #[default]
    Error,
}

impl UsageFetchDiagnostic {
    pub(crate) fn is_issue(&self) -> bool {
        self.kind != UsageFetchDiagnosticKind::PartialUsage
    }

    pub fn new(
        provider: impl Into<String>,
        account: Option<UsageAccount>,
        message: impl Into<String>,
    ) -> Self {
        Self::with_kind(
            provider,
            account,
            UsageFetchDiagnosticKind::FetchFailed,
            UsageFetchDiagnosticSeverity::Error,
            message,
        )
    }

    pub fn with_kind(
        provider: impl Into<String>,
        account: Option<UsageAccount>,
        kind: UsageFetchDiagnosticKind,
        severity: UsageFetchDiagnosticSeverity,
        message: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            account,
            kind,
            severity,
            message: message.into(),
        }
    }

    pub fn display_name(&self) -> String {
        match &self.account {
            Some(account) => format!("{} ({})", self.provider, account.display_name()),
            None => self.provider.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UsageFetchReport {
    pub outputs: Vec<UsageOutput>,
    pub diagnostics: Vec<UsageFetchDiagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageFetchIntent {
    CliReadOnly,
    TuiSurface,
}

impl UsageFetchReport {
    fn from_outputs(outputs: Vec<UsageOutput>) -> Self {
        Self {
            outputs,
            diagnostics: Vec::new(),
        }
    }

    fn from_error(
        provider: &'static str,
        account: Option<UsageAccount>,
        error: anyhow::Error,
    ) -> Self {
        Self {
            outputs: Vec::new(),
            diagnostics: vec![UsageFetchDiagnostic::new(
                provider,
                account,
                error.to_string(),
            )],
        }
    }

    fn extend(&mut self, other: UsageFetchReport) {
        self.outputs.extend(other.outputs);
        self.diagnostics.extend(other.diagnostics);
    }
}

impl UsageOutput {
    pub fn freshness_label(&self) -> Option<String> {
        let freshness = self.freshness.as_ref()?;
        let updated = i64::try_from(freshness.fetched_at)
            .ok()
            .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
            .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| "time unavailable".to_string());
        let state = if freshness.stale { "Cached" } else { "Updated" };
        Some(format!("{state} {updated}"))
    }

    pub fn account_display_name(&self) -> Option<String> {
        let account = self.account.as_ref()?;

        if let Some(label) = account.label_name() {
            return Some(label.to_string());
        }

        if let Some(email) = self
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(email.to_string());
        }

        Some(account.display_name())
    }

    pub fn display_name(&self) -> String {
        match &self.account {
            Some(_) => format!(
                "{} ({})",
                self.provider,
                self.account_display_name().unwrap_or_default()
            ),
            None => self.provider.clone(),
        }
    }
}

// ── Cache ──

const SUBSCRIPTION_CACHE_FILE: &str = "subscription-usage-cache.json";

fn cache_path_in(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    if std::fs::create_dir_all(dir).is_err() {
        return None;
    }
    Some(dir.join(SUBSCRIPTION_CACHE_FILE))
}

#[cfg(not(test))]
fn cache_path() -> Option<std::path::PathBuf> {
    cache_path_in(&crate::paths::get_cache_dir())
}

// Unit-test callers must use the explicit-path helpers below. Making the
// production resolver unavailable prevents an unrelated parallel test from
// reading, writing, or deleting the developer's real subscription cache.
#[cfg(test)]
fn cache_path() -> Option<std::path::PathBuf> {
    None
}

fn save_cache_at(path: &std::path::Path, data: &[UsageOutput]) {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let json = serde_json::json!({
        "timestamp": timestamp,
        "data": data,
    });
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let serialized = serde_json::to_vec(&json).map_err(std::io::Error::other)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        if let Ok(metadata) = std::fs::metadata(path) {
            file.set_permissions(metadata.permissions())?;
        }
        use std::io::Write;
        file.write_all(&serialized)?;
        file.flush()?;
        tokscale_core::fs_atomic::replace_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
}

pub fn save_cache(data: &[UsageOutput]) {
    if let Some(path) = cache_path() {
        save_cache_at(&path, data);
    }
}

fn clear_cache_at(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
}

pub fn clear_cache() {
    if let Some(path) = cache_path() {
        clear_cache_at(&path);
    }
}

fn load_cache_at(path: &std::path::Path) -> Option<Vec<UsageOutput>> {
    let content = std::fs::read_to_string(path).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&content).ok()?;
    let timestamp = doc.get("timestamp")?.as_u64()?;
    let age = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(timestamp);
    // Cache expires after 5 minutes
    if age > 300 {
        return None;
    }
    let mut outputs: Vec<UsageOutput> = serde_json::from_value(doc.get("data")?.clone()).ok()?;
    // Shared cards do not prove which Claude token supplied the observation.
    // Rehydrate Claude only from its current-token state, including its time.
    // Warp's stale flag is computed against its sync time when fetched, so a
    // recached card would keep claiming it is current.
    outputs.retain(|output| {
        !matches!(
            provider_id_for_label(&output.provider),
            Some("claude" | "warp")
        )
    });
    Some(outputs)
}

#[cfg_attr(test, allow(dead_code))]
pub fn load_cache() -> Option<Vec<UsageOutput>> {
    // Constructors may call this on the UI thread. Credential-scoped Claude
    // data is loaded only by the existing background Usage fetcher.
    load_cache_at(&cache_path()?)
        .map(|outputs| filter_disabled_outputs(outputs, &disabled_provider_ids()))
}

// ── Public API ──

#[derive(Clone, Copy)]
enum Fetch {
    Single(fn() -> Result<UsageOutput>),
    Multi(fn() -> Result<Vec<UsageOutput>>),
    Report(fn() -> UsageFetchReport),
}

impl Fetch {
    #[cfg(test)]
    fn call(self) -> Result<Vec<UsageOutput>> {
        match self {
            Fetch::Single(fetch) => fetch().map(|output| vec![output]),
            Fetch::Multi(fetch) => fetch(),
            Fetch::Report(_) => anyhow::bail!("report providers require call_report"),
        }
    }

    fn call_report(self, provider: &'static str) -> UsageFetchReport {
        match self {
            Fetch::Single(fetch) => {
                fetch_provider_report(provider, fetch().map(|output| vec![output]))
            }
            Fetch::Multi(fetch) => fetch_provider_report(provider, fetch()),
            Fetch::Report(fetch) => fetch(),
        }
    }
}

type UsageProvider = (&'static str, &'static str, fn() -> bool, Fetch);

fn usage_providers(codex_fetch: Fetch) -> Vec<UsageProvider> {
    vec![
        (
            "claude",
            "Claude",
            claude::has_credentials,
            Fetch::Report(claude::fetch_report),
        ),
        ("codex", "Codex", codex::has_credentials, codex_fetch),
        (
            "zai",
            "Z.ai",
            zai::has_credentials,
            Fetch::Single(zai::fetch),
        ),
        (
            "amp",
            "Amp",
            amp::has_credentials,
            Fetch::Single(amp::fetch),
        ),
        (
            "antigravity",
            "Antigravity",
            antigravity::has_credentials,
            // One output per model group: Antigravity meters Gemini models and
            // Claude/GPT models against separate limits.
            Fetch::Multi(antigravity::fetch_all),
        ),
        (
            "copilot",
            "Copilot",
            copilot::has_credentials,
            Fetch::Report(copilot::fetch_report),
        ),
        (
            "cursor",
            "Cursor",
            cursor::has_credentials,
            Fetch::Single(cursor::fetch),
        ),
        (
            "devin",
            "Devin",
            devin::has_credentials,
            Fetch::Single(devin::fetch),
        ),
        (
            "factory",
            "Factory",
            factory::has_credentials,
            Fetch::Single(factory::fetch),
        ),
        (
            "grok-bot",
            "Grok Bot",
            cursor::has_grok_bot_credentials,
            Fetch::Multi(cursor::fetch_grok_bot),
        ),
        (
            "grok",
            "Grok",
            grok::has_credentials,
            Fetch::Single(grok::fetch),
        ),
        (
            "kimi",
            "Kimi",
            kimi::has_credentials,
            Fetch::Single(kimi::fetch),
        ),
        (
            "minimax",
            "MiniMax",
            minimax::has_credentials,
            Fetch::Single(minimax::fetch),
        ),
        (
            "minimax-token-plan",
            "MiniMax Token Plan",
            minimax_tokenplan::has_credentials,
            Fetch::Multi(minimax_tokenplan::fetch_all),
        ),
        (
            "warp",
            "Warp/Oz",
            warp::has_credentials,
            Fetch::Report(warp::fetch_report),
        ),
        (
            "sakana",
            "Sakana",
            sakana::has_credentials,
            Fetch::Single(sakana::fetch),
        ),
        (
            "opencode-go",
            "OpenCode Go",
            opencode_go::has_credentials,
            Fetch::Multi(opencode_go::fetch_all),
        ),
        (
            "openrouter",
            "OpenRouter",
            openrouter::has_credentials,
            Fetch::Report(openrouter::fetch_report),
        ),
        (
            "litellm",
            "LiteLLM",
            litellm::has_credentials,
            Fetch::Report(litellm::fetch_report),
        ),
    ]
}

fn disabled_provider_ids() -> std::collections::HashSet<String> {
    crate::tui::settings::Settings::load()
        .usage
        .disabled_providers
        .into_iter()
        .map(|id| normalize_disabled_provider_id(&id))
        .filter(|id| !id.is_empty())
        .collect()
}

fn normalize_disabled_provider_id(id: &str) -> String {
    let id = id.trim().to_ascii_lowercase();
    match id.as_str() {
        "grok build" | "grok-build" | "grok_build" => "grok".to_string(),
        _ => id,
    }
}

fn canonical_provider_label(label: &str) -> &str {
    if ["Grok", "Grok Build", "grok-build", "grok_build"]
        .iter()
        .any(|alias| label.trim().eq_ignore_ascii_case(alias))
    {
        "Grok"
    } else {
        label
    }
}

fn filter_disabled_outputs(
    outputs: impl IntoIterator<Item = UsageOutput>,
    disabled: &std::collections::HashSet<String>,
) -> Vec<UsageOutput> {
    outputs
        .into_iter()
        .map(|mut output| {
            output.provider = canonical_provider_label(&output.provider).to_string();
            output
        })
        .filter(|output| {
            provider_id_for_label(&output.provider).is_none_or(|id| !disabled.contains(id))
        })
        .collect()
}

fn provider_id_for_label(label: &str) -> Option<&'static str> {
    let label = canonical_provider_label(label);
    usage_providers(Fetch::Multi(codex::fetch_all))
        .into_iter()
        .find_map(|(id, provider, _, _)| (provider == label).then_some(id))
}

fn fetch_provider_report(
    provider: &'static str,
    result: Result<Vec<UsageOutput>>,
) -> UsageFetchReport {
    match result {
        Ok(outputs) => UsageFetchReport::from_outputs(outputs),
        Err(error) => UsageFetchReport::from_error(provider, None, error),
    }
}

pub fn fetch_all_report_with_intent(intent: UsageFetchIntent) -> UsageFetchReport {
    let codex_fetch = match intent {
        UsageFetchIntent::CliReadOnly => codex::fetch_all_report,
        UsageFetchIntent::TuiSurface => codex::fetch_all_report_importing_current_auth,
    };
    fetch_all_report_with_codex(codex_fetch)
}

/// Limits for a report that covers only `clients`. A provider that belongs to none of
/// them is not probed or asked. `None` covers every provider.
pub fn fetch_report_for_clients(clients: Option<&[String]>) -> UsageFetchReport {
    fetch_all_report_from_providers(
        providers_for_clients(usage_providers(Fetch::Multi(codex::fetch_all)), clients),
        &disabled_provider_ids(),
        codex::fetch_all_report,
    )
}

fn providers_for_clients(
    mut providers: Vec<UsageProvider>,
    clients: Option<&[String]>,
) -> Vec<UsageProvider> {
    if let Some(clients) = clients {
        providers.retain(|(id, ..)| {
            clients
                .iter()
                .any(|client| provider_id_for_client(client) == Some(*id))
        });
    }
    providers
}

/// The provider whose limits can only be about `client`. Providers that several clients
/// can use, such as Z.ai and OpenRouter, belong to none.
fn provider_id_for_client(client: &str) -> Option<&'static str> {
    Some(match client {
        "claude" => "claude",
        "codex" => "codex",
        "amp" => "amp",
        "antigravity" | "antigravity-cli" | "antigravity-extension" => "antigravity",
        "copilot" => "copilot",
        "cursor" => "cursor",
        "devin-cli" | "devin-desktop" | "devin-cloud" => "devin",
        "droid" | "factory-cloud" => "factory",
        "grok" => "grok",
        "kimi" => "kimi",
        "warp" => "warp",
        _ => return None,
    })
}

fn fetch_all_report_with_codex(codex_fetch: fn() -> UsageFetchReport) -> UsageFetchReport {
    let disabled = disabled_provider_ids();
    fetch_all_report_from_providers(
        usage_providers(Fetch::Multi(codex::fetch_all)),
        &disabled,
        codex_fetch,
    )
}

fn fetch_all_report_from_providers(
    providers: Vec<UsageProvider>,
    disabled: &std::collections::HashSet<String>,
    codex_fetch: fn() -> UsageFetchReport,
) -> UsageFetchReport {
    let mut active: Vec<UsageProvider> = Vec::new();
    // Observability (#947): when a provider is filtered out for lack of
    // credentials, log what was probed so a missing quota card can be traced
    // to credential detection rather than the fetch path.
    for (id, provider, has, fetch) in providers {
        // This check is deliberately before `has()`: probing some providers
        // imports auth state, which users explicitly opted out of touching.
        if disabled.contains(id) {
            continue;
        }
        if has() {
            active.push((id, provider, has, fetch));
        } else {
            tracing::debug!(
                provider,
                probes = ?if provider == "Copilot" {
                    copilot::credential_probe()
                } else {
                    Vec::<String>::new()
                },
                "usage provider filtered out: no credentials detected"
            );
        }
    }

    if active.is_empty() {
        return UsageFetchReport::default();
    }

    std::thread::scope(|scope| {
        let handles = active
            .into_iter()
            .map(|(_, provider, _, fetch)| {
                let handle = if provider == "Codex" {
                    scope.spawn(codex_fetch)
                } else {
                    scope.spawn(move || fetch.call_report(provider))
                };
                (provider, handle)
            })
            .collect::<Vec<_>>();

        let mut report = UsageFetchReport::default();
        for (provider, handle) in handles {
            match handle.join() {
                Ok(provider_report) => report.extend(provider_report),
                Err(_) => report.diagnostics.push(UsageFetchDiagnostic::with_kind(
                    provider,
                    None,
                    UsageFetchDiagnosticKind::ProviderPanicked,
                    UsageFetchDiagnosticSeverity::Error,
                    "usage fetch worker panicked",
                )),
            }
        }
        report.outputs = filter_disabled_outputs(report.outputs, disabled);
        report.diagnostics.retain_mut(|diagnostic| {
            diagnostic.provider = canonical_provider_label(&diagnostic.provider).to_string();
            provider_id_for_label(&diagnostic.provider).is_none_or(|id| !disabled.contains(id))
        });
        report
    })
}

// ── Light-mode rendering ──

const BAR_WIDTH: usize = 12;
const METRIC_LABEL_WIDTH: usize = 14;
const METRIC_REMAINING_WIDTH: usize = 11;
const METRIC_BAR_WIDTH: usize = BAR_WIDTH + 2;
const METRIC_RESET_WIDTH: usize = 24;
const CARD_WIDTH: usize =
    1 + METRIC_LABEL_WIDTH + METRIC_REMAINING_WIDTH + METRIC_BAR_WIDTH + METRIC_RESET_WIDTH;

fn truncate(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max_len - 1).collect();
    format!("{truncated}…")
}

fn render_light(output: &UsageOutput) {
    println!("╭{}╮", "─".repeat(CARD_WIDTH));
    // Provider header
    println!(
        "│ {:<width$}│",
        output.display_name(),
        width = CARD_WIDTH - 1
    );
    for m in &output.metrics {
        let rem = m
            .remaining_label
            .clone()
            .unwrap_or_else(|| format!("{:.0}% left", m.remaining_percent));
        let rem = truncate(&rem, 11);
        let bar = helpers::render_ascii_bar(m.remaining_percent, BAR_WIDTH);
        let reset = m
            .resets_at
            .as_ref()
            .map(|r| helpers::format_reset_time(r))
            .unwrap_or_default();
        let reset = truncate(&reset, METRIC_RESET_WIDTH);
        let label = truncate(&m.label, METRIC_LABEL_WIDTH);
        println!(
            "│ {:<label_width$}{:<remaining_width$}{:<bar_width$}{:<reset_width$}│",
            label,
            rem,
            bar,
            reset,
            label_width = METRIC_LABEL_WIDTH,
            remaining_width = METRIC_REMAINING_WIDTH,
            bar_width = METRIC_BAR_WIDTH,
            reset_width = METRIC_RESET_WIDTH,
        );
    }
    if let Some(ref email) = output.email {
        let email = truncate(email, CARD_WIDTH - 11);
        println!(
            "│ {:<10}{:<width$}│",
            "Account",
            email,
            width = CARD_WIDTH - 11
        );
    }
    if let Some(ref plan) = output.plan {
        let plan = truncate(plan, CARD_WIDTH - 11);
        println!("│ {:<10}{:<width$}│", "Plan", plan, width = CARD_WIDTH - 11);
    }
    if let Some(freshness) = output.freshness_label() {
        println!(
            "│ {:<width$}│",
            truncate(&freshness, CARD_WIDTH - 1),
            width = CARD_WIDTH - 1
        );
    }
    if let Some(ref credits) = output.reset_credits {
        println!(
            "│ {:<10}{:<width$}│",
            "Resets",
            format!("{} available", credits.available_count),
            width = CARD_WIDTH - 11
        );
    }
    println!("╰{}╯", "─".repeat(CARD_WIDTH));
}

fn diagnostic_disposition(
    report: &UsageFetchReport,
    diagnostic: &UsageFetchDiagnostic,
) -> &'static str {
    match report
        .outputs
        .iter()
        .find(|output| output.display_name() == diagnostic.display_name())
    {
        Some(output)
            if output
                .freshness
                .as_ref()
                .is_some_and(|freshness| freshness.stale) =>
        {
            "showing cached usage"
        }
        Some(_) => "usage available",
        None => "skipped",
    }
}

pub fn run(json: bool, _light: bool, debug: bool) -> Result<()> {
    if debug {
        // Log to stderr so `--json` stdout stays pure JSON for downstream
        // consumers (see the note in the json branch below).
        let _ = tracing_subscriber::fmt()
            .with_env_filter("debug")
            .with_writer(std::io::stderr)
            .try_init();
    }
    let report = fetch_all_report_with_intent(UsageFetchIntent::CliReadOnly);
    if json {
        // Keep stdout pure JSON: do NOT emit provider warnings here, since they
        // would corrupt downstream `--json` consumers that read stderr too.
        println!("{}", serde_json::to_string_pretty(&report.outputs)?);
    } else {
        for o in &report.outputs {
            render_light(o);
        }
        // Show partial coverage and fetch failures on stderr.
        for diagnostic in &report.diagnostics {
            if diagnostic.kind == UsageFetchDiagnosticKind::PartialUsage {
                eprintln!("{}: {}", diagnostic.display_name(), diagnostic.message);
                continue;
            }
            let disposition = diagnostic_disposition(&report, diagnostic);
            eprintln!(
                "{}: {} — {}",
                diagnostic.display_name(),
                diagnostic.message,
                disposition
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};
    use tempfile::TempDir;

    #[test]
    fn claude_freshness_survives_json_round_trip_without_changing_the_array_contract() {
        let mut value = serde_json::to_value(sample_output("Claude")).unwrap();
        value["freshness"] = serde_json::json!({"fetched_at": 1000, "stale": true});
        let outputs: Vec<UsageOutput> = serde_json::from_value(serde_json::json!([value])).unwrap();
        let serialized = serde_json::to_value(outputs).unwrap();
        assert!(serialized.is_array());
        assert_eq!(serialized[0]["freshness"]["fetched_at"], 1000);
        assert_eq!(serialized[0]["freshness"]["stale"], true);
        let legacy = serde_json::to_value(sample_output("Codex")).unwrap();
        assert!(legacy.get("freshness").is_none());
    }

    static COUNTERS: OnceLock<Mutex<(usize, usize)>> = OnceLock::new();

    fn counters() -> &'static Mutex<(usize, usize)> {
        COUNTERS.get_or_init(|| Mutex::new((0, 0)))
    }

    fn counted_has_credentials() -> bool {
        counters().lock().unwrap().0 += 1;
        true
    }

    fn counted_fetch() -> Result<UsageOutput> {
        counters().lock().unwrap().1 += 1;
        Ok(sample_output("Copilot"))
    }

    fn empty_codex_fetch() -> UsageFetchReport {
        UsageFetchReport::default()
    }

    fn copilot_report_fetch() -> UsageFetchReport {
        UsageFetchReport {
            outputs: vec![sample_output("Copilot")],
            diagnostics: vec![UsageFetchDiagnostic::new(
                "Copilot",
                None,
                "stale diagnostic",
            )],
        }
    }

    #[test]
    fn subscription_cache_public_helpers_are_noop_in_tests() {
        assert!(cache_path().is_none());
        save_cache(&[sample_output("Codex")]);
        assert!(load_cache().is_none());
        clear_cache();
    }

    #[cfg(unix)]
    #[test]
    fn subscription_cache_save_replaces_the_file_instead_of_rewriting_it() {
        use std::os::unix::fs::MetadataExt;

        let temp = TempDir::new().unwrap();
        let path = cache_path_in(temp.path()).unwrap();
        save_cache_at(&path, &[sample_output("Codex")]);
        let open_file = std::fs::File::open(&path).unwrap();
        let original_inode = open_file.metadata().unwrap().ino();
        let original_permissions = open_file.metadata().unwrap().permissions();

        save_cache_at(&path, &[sample_output("Copilot")]);

        let replacement = std::fs::metadata(&path).unwrap();
        assert_ne!(replacement.ino(), original_inode);
        assert_eq!(replacement.permissions(), original_permissions);
    }

    #[test]
    fn subscription_cache_helpers_use_explicit_path() {
        let temp = TempDir::new().unwrap();
        let expected = cache_path_in(&temp.path().join("cache")).unwrap();
        let data = vec![sample_output("Codex")];

        assert_eq!(
            expected,
            temp.path().join("cache/subscription-usage-cache.json")
        );
        save_cache_at(&expected, &data);
        assert_eq!(load_cache_at(&expected).unwrap().len(), 1);
        assert!(expected.exists());
        clear_cache_at(&expected);
        assert!(!expected.exists());
    }

    #[test]
    fn shared_cache_does_not_rehydrate_warp_freshness() {
        let temp = TempDir::new().unwrap();
        let path = cache_path_in(temp.path()).unwrap();
        let mut warp = sample_output("Warp/Oz");
        warp.freshness = Some(UsageFreshness {
            fetched_at: 1,
            stale: false,
        });
        // Saving again must not let the card back in either.
        for _ in 0..2 {
            save_cache_at(&path, &[warp.clone(), sample_output("Codex")]);
            let cached = load_cache_at(&path).unwrap();
            assert_eq!(cached.len(), 1);
            assert_eq!(cached[0].provider, "Codex");
        }
    }

    #[test]
    fn shared_cache_does_not_authenticate_a_legacy_claude_card() {
        let temp = TempDir::new().unwrap();
        let path = cache_path_in(temp.path()).unwrap();
        save_cache_at(&path, &[sample_output("Claude"), sample_output("Codex")]);
        let cached = load_cache_at(&path).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].provider, "Codex");
    }

    #[test]
    fn shared_cache_does_not_restore_claude_from_freshness_metadata() {
        let temp = TempDir::new().unwrap();
        let path = cache_path_in(temp.path()).unwrap();
        let mut current = sample_output("Claude");
        current.freshness = Some(UsageFreshness {
            fetched_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            stale: false,
        });
        save_cache_at(&path, &[current, sample_output("Codex")]);
        let outputs = load_cache_at(&path).unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].provider, "Codex");
    }

    #[test]
    fn report_provider_keeps_its_cached_output_and_diagnostic_together() {
        let report = fetch_all_report_from_providers(
            vec![(
                "copilot",
                "Copilot",
                || true,
                Fetch::Report(copilot_report_fetch),
            )],
            &Default::default(),
            empty_codex_fetch,
        );
        assert_eq!(report.outputs.len(), 1);
        assert_eq!(report.diagnostics.len(), 1);
        assert_eq!(report.diagnostics[0].message, "stale diagnostic");
    }

    #[test]
    fn freshness_label_keeps_the_original_observation_time() {
        let mut output = sample_output("Claude");
        output.freshness = Some(UsageFreshness {
            fetched_at: 1000,
            stale: true,
        });
        assert_eq!(
            output.freshness_label().as_deref(),
            Some("Cached 1970-01-01 00:16 UTC")
        );
        output.freshness.as_mut().unwrap().stale = false;
        assert_eq!(
            output.freshness_label().as_deref(),
            Some("Updated 1970-01-01 00:16 UTC")
        );
    }

    #[test]
    fn cli_diagnostic_describes_cached_fresh_and_missing_outputs_accurately() {
        let diagnostic = UsageFetchDiagnostic::new("Claude", None, "rate-limited; retry in 60s");
        let mut report = UsageFetchReport::from_outputs(vec![sample_output("Claude")]);
        assert_eq!(
            diagnostic_disposition(&report, &diagnostic),
            "usage available"
        );
        report.outputs[0].freshness = Some(UsageFreshness {
            fetched_at: 1000,
            stale: true,
        });
        assert_eq!(
            diagnostic_disposition(&report, &diagnostic),
            "showing cached usage"
        );
        report.outputs.clear();
        assert_eq!(diagnostic_disposition(&report, &diagnostic), "skipped");
    }

    #[test]
    #[serial_test::serial]
    fn disabled_provider_skips_credential_probe_and_fetch() {
        *counters().lock().unwrap() = (0, 0);
        let disabled = std::collections::HashSet::from(["copilot".to_string()]);

        let report = fetch_all_report_from_providers(
            vec![(
                "copilot",
                "Copilot",
                counted_has_credentials,
                Fetch::Single(counted_fetch),
            )],
            &disabled,
            empty_codex_fetch,
        );

        assert!(report.outputs.is_empty());
        assert!(report.diagnostics.is_empty());
        assert_eq!(*counters().lock().unwrap(), (0, 0));
    }

    #[test]
    #[serial_test::serial]
    fn a_provider_of_an_unselected_client_is_neither_called_nor_returned() {
        fn codex_fetch() -> UsageFetchReport {
            UsageFetchReport::from_outputs(vec![sample_output("Codex")])
        }
        let fetch = |clients: Option<&[&str]>| {
            *counters().lock().unwrap() = (0, 0);
            let clients: Option<Vec<String>> =
                clients.map(|clients| clients.iter().map(|id| id.to_string()).collect());
            // Both are signed in.
            let providers: Vec<UsageProvider> = vec![
                ("codex", "Codex", || true, Fetch::Multi(|| Ok(Vec::new()))),
                (
                    "copilot",
                    "Copilot",
                    counted_has_credentials,
                    Fetch::Single(counted_fetch),
                ),
            ];
            let report = fetch_all_report_from_providers(
                providers_for_clients(providers, clients.as_deref()),
                &std::collections::HashSet::new(),
                codex_fetch,
            );
            assert!(report.diagnostics.is_empty());
            let names: Vec<String> = report.outputs.into_iter().map(|o| o.provider).collect();
            (names, *counters().lock().unwrap())
        };

        assert_eq!(fetch(Some(&["codex"])), (vec!["Codex".to_string()], (0, 0)));
        assert_eq!(
            fetch(Some(&["copilot"])),
            (vec!["Copilot".to_string()], (1, 1))
        );
        // Nothing says whose limits an OpenCode user would see.
        assert_eq!(fetch(Some(&["opencode"])), (Vec::new(), (0, 0)));
        assert_eq!(fetch(None).0, ["Codex", "Copilot"]);
    }

    #[test]
    fn clients_name_only_known_providers() {
        use clap::ValueEnum;

        let known: Vec<_> = usage_providers(Fetch::Multi(codex::fetch_all))
            .into_iter()
            .map(|(id, ..)| id)
            .collect();
        let matched: std::collections::BTreeSet<_> = crate::ClientFilter::value_variants()
            .iter()
            .filter_map(|client| provider_id_for_client(client.as_filter_str()))
            .collect();
        assert_eq!(matched.len(), 11);
        assert!(matched.iter().all(|id| known.contains(id)), "{matched:?}");
    }

    #[test]
    #[serial_test::serial]
    fn enabled_provider_still_probes_and_fetches() {
        *counters().lock().unwrap() = (0, 0);

        let report = fetch_all_report_from_providers(
            vec![(
                "copilot",
                "Copilot",
                counted_has_credentials,
                Fetch::Single(counted_fetch),
            )],
            &std::collections::HashSet::new(),
            empty_codex_fetch,
        );

        assert_eq!(report.outputs.len(), 1);
        assert_eq!(*counters().lock().unwrap(), (1, 1));
    }

    #[test]
    fn disabled_providers_filter_cached_cards() {
        let disabled = std::collections::HashSet::from(["copilot".to_string()]);
        let outputs = filter_disabled_outputs(
            vec![sample_output("Copilot"), sample_output("Codex")],
            &disabled,
        );

        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].provider, "Codex");
    }

    #[test]
    fn disabled_grok_filters_legacy_cached_cards() {
        let disabled = std::collections::HashSet::from(["grok".to_string()]);
        let outputs = filter_disabled_outputs(
            vec![
                sample_output("Grok"),
                sample_output("Grok Build"),
                sample_output("Grok Bot"),
            ],
            &disabled,
        );
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].provider, "Grok Bot");
    }

    #[test]
    fn enabled_legacy_grok_card_uses_registered_label() {
        for alias in ["Grok Build", " grok build ", "grok-build", "grok_build"] {
            let outputs = filter_disabled_outputs(
                vec![sample_output(alias)],
                &std::collections::HashSet::new(),
            );
            assert_eq!(outputs[0].provider, "Grok");
        }
    }

    #[test]
    fn legacy_grok_disabled_ids_are_normalized() {
        for alias in ["grok", " Grok Build ", "GROK-BUILD", "grok_build"] {
            assert_eq!(normalize_disabled_provider_id(alias), "grok");
        }
        assert_eq!(normalize_disabled_provider_id(" GROK-BOT "), "grok-bot");
    }

    #[test]
    fn disabled_providers_filter_fetch_diagnostics() {
        let disabled = std::collections::HashSet::from(["copilot".to_string()]);
        let report = fetch_all_report_from_providers(
            vec![("codex", "Codex", || true, Fetch::Multi(|| Ok(Vec::new())))],
            &disabled,
            copilot_report_fetch,
        );

        assert!(report.outputs.is_empty());
        assert!(report.diagnostics.is_empty());
    }

    #[test]
    fn usage_output_display_name_includes_account_label() {
        let output = UsageOutput {
            freshness: None,
            provider: "Codex".to_string(),
            account: Some(UsageAccount {
                id: "acct_123".to_string(),
                label: Some("work".to_string()),
                is_active: true,
            }),
            credential_source: None,
            plan: None,
            email: None,
            metrics: Vec::new(),
            reset_credits: None,
            credit_status: None,
            spend_control: None,
        };

        assert_eq!(output.display_name(), "Codex (work)");
    }

    #[test]
    fn usage_output_display_name_prefers_email_over_account_id() {
        let output = UsageOutput {
            freshness: None,
            provider: "Codex".to_string(),
            account: Some(UsageAccount {
                id: "acct_123".to_string(),
                label: Some("  ".to_string()),
                is_active: false,
            }),
            credential_source: None,
            plan: None,
            email: Some("user@example.com".to_string()),
            metrics: Vec::new(),
            reset_credits: None,
            credit_status: None,
            spend_control: None,
        };

        assert_eq!(output.display_name(), "Codex (user@example.com)");
    }

    #[test]
    fn usage_output_display_name_masks_long_account_id() {
        let output = UsageOutput {
            freshness: None,
            provider: "Codex".to_string(),
            account: Some(UsageAccount {
                id: "123e4567-e89b-12d3-a456-426614174000".to_string(),
                label: None,
                is_active: false,
            }),
            credential_source: None,
            plan: None,
            email: None,
            metrics: Vec::new(),
            reset_credits: None,
            credit_status: None,
            spend_control: None,
        };

        assert_eq!(output.display_name(), "Codex (Account 123e45...4000)");
    }

    #[test]
    fn usage_output_deserializes_legacy_json_without_account() -> Result<()> {
        let output: UsageOutput = serde_json::from_str(
            r#"{
                "provider": "Codex",
                "plan": null,
                "email": null,
                "metrics": []
            }"#,
        )?;

        assert!(output.account.is_none());
        assert!(output.credential_source.is_none());
        assert_eq!(output.display_name(), "Codex");
        Ok(())
    }

    #[test]
    fn usage_output_round_trips_opencode_credential_source() -> Result<()> {
        let output: UsageOutput = serde_json::from_str(
            r#"{
                "provider": "Codex",
                "credential_source": "opencode",
                "plan": "Plus",
                "email": null,
                "metrics": []
            }"#,
        )?;

        assert_eq!(output.credential_source.as_deref(), Some("opencode"));
        assert_eq!(
            serde_json::to_value(output)?
                .get("credential_source")
                .and_then(serde_json::Value::as_str),
            Some("opencode")
        );
        Ok(())
    }

    fn sample_output(provider: &str) -> UsageOutput {
        UsageOutput {
            freshness: None,
            provider: provider.to_string(),
            account: None,
            credential_source: None,
            plan: None,
            email: None,
            metrics: Vec::new(),
            reset_credits: None,
            credit_status: None,
            spend_control: None,
        }
    }

    /// A provider that has credentials but whose fetch fails must stay visible.
    ///
    /// `has_credentials()` reports such a provider as active, so dropping its
    /// error would make the provider silently vanish from the output instead of
    /// telling the user their session needs refreshing.
    #[test]
    fn fetch_provider_report_surfaces_provider_errors_instead_of_dropping_them() {
        let report = fetch_provider_report(
            "Sakana",
            Err(anyhow::anyhow!(
                "Sakana session expired or invalid. Refresh SAKANA_SESSION_COOKIE."
            )),
        );

        assert!(
            report.outputs.is_empty(),
            "a failed fetch must not produce usage outputs, got: {:?}",
            report.outputs
        );
        assert_eq!(
            report.diagnostics.len(),
            1,
            "expected exactly one diagnostic for the failing provider, got: {:?}",
            report.diagnostics
        );

        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.provider, "Sakana");
        assert_eq!(diagnostic.kind, UsageFetchDiagnosticKind::FetchFailed);
        assert_eq!(diagnostic.severity, UsageFetchDiagnosticSeverity::Error);
        assert!(
            diagnostic.message.contains("SAKANA_SESSION_COOKIE"),
            "expected the auth-refresh guidance to be preserved, got: {}",
            diagnostic.message
        );
        assert_eq!(diagnostic.display_name(), "Sakana");
    }

    #[test]
    fn fetch_provider_report_reports_no_diagnostics_when_fetch_succeeds() {
        let report = fetch_provider_report(
            "Codex",
            Ok(vec![sample_output("Codex"), sample_output("Codex")]),
        );

        assert_eq!(report.outputs.len(), 2);
        assert!(report.outputs.iter().all(|o| o.provider == "Codex"));
        assert!(
            report.diagnostics.is_empty(),
            "a successful fetch must not emit diagnostics, got: {:?}",
            report.diagnostics
        );
    }
}
