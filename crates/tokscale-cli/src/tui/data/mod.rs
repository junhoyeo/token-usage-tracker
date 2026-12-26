use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, Timelike};
use tokio::runtime::{Handle, Runtime};

use tokscale_core::sessions::UnifiedMessage;
use tokscale_core::{
    model_name_for_grouping, normalize_model_for_grouping, parse_local_unified_messages_deferred,
    parse_local_unified_messages_with_factory_session, sessions, ClientId, GroupBy,
    LocalParseOptions, ModelPerformance, PendingSourceCacheSave, WorktreeRollup,
};

/// Returns the scanner settings that `DataLoader` should use when building
/// `LocalParseOptions`. Under `#[cfg(test)]` this intentionally ignores
/// `~/.config/tokscale/settings.json` so data-loader unit tests stay
/// hermetic across developer machines; production builds still honor
/// user-configured paths.
#[cfg(not(test))]
fn data_loader_scanner_settings() -> tokscale_core::scanner::ScannerSettings {
    crate::tui::settings::load_scanner_settings()
}

#[cfg(test)]
fn data_loader_scanner_settings() -> tokscale_core::scanner::ScannerSettings {
    tokscale_core::scanner::ScannerSettings::default()
}

#[derive(Debug, Clone, Default)]
pub struct TokenBreakdown {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    pub cache_hit_rate_incomplete: bool,
}

impl TokenBreakdown {
    fn add_message(&mut self, message: &UnifiedMessage) {
        self.merge(&Self::from_message(message));
    }

    fn from_message(message: &UnifiedMessage) -> Self {
        let tokens = &message.tokens;
        Self {
            input: tokens.input.max(0) as u64,
            output: tokens.output.max(0) as u64,
            cache_read: tokens.cache_read.max(0) as u64,
            cache_write: tokens.cache_write.max(0) as u64,
            reasoning: tokens.reasoning.max(0) as u64,
            cache_hit_rate_incomplete: message.cache_hit_rate_incomplete,
        }
    }

    pub(super) fn merge(&mut self, other: &Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
        self.cache_hit_rate_incomplete |= other.cache_hit_rate_incomplete;
    }

    pub fn cache_hit_rate(&self) -> Option<f64> {
        let read = u128::from(self.cache_read);
        let input = read + u128::from(self.input) + u128::from(self.cache_write);
        (input > 0 && !self.cache_hit_rate_incomplete).then(|| read as f64 / input as f64)
    }

    pub fn total(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.reasoning)
    }
}

#[derive(Debug, Clone)]
pub struct ModelUsage {
    pub model: String,
    pub color_key: String,
    pub provider: String,
    pub client: String,
    pub workspace_key: Option<String>,
    pub workspace_label: Option<String>,
    /// Machine label of the row; set only for `GroupBy::MachineModel`.
    pub machine: Option<String>,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub performance: ModelPerformance,
    pub session_count: u32,
    /// The aggregation key this row was grouped under. Unlike the display
    /// fields it is unique per row under every `GroupBy`, including the
    /// session groupings, so it can identify a row across refreshes.
    pub group_key: String,
    /// This row's usage split by day, oldest first. Recomputed on every load
    /// and not round-tripped through the TUI cache, like sessions.
    pub daily: Vec<ModelDayUsage>,
}

/// One day of one Models-tab row, for the per-model daily trend view.
#[derive(Debug, Clone)]
pub struct ModelDayUsage {
    pub date: NaiveDate,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub messages: u64,
    pub performance: ModelPerformance,
}

#[derive(Debug, Clone)]
pub struct AgentUsage {
    pub agent: String,
    pub clients: String,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub message_count: u32,
}

#[derive(Debug, Clone)]
pub struct DailyModelInfo {
    /// API provider identifier (e.g. "anthropic", "openai").
    ///
    /// **Caveat**: For `GroupBy::Model`, `GroupBy::ClientModel`, and
    /// `GroupBy::WorkspaceModel`, multiple providers may be merged into a
    /// single daily model entry.  In that case this field retains whichever
    /// provider was seen first and is **not** authoritative.  Only treat it
    /// as exact when `group_by == GroupBy::ClientProviderModel`.
    pub provider: String,
    pub display_name: String,
    pub color_key: String,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub messages: u64,
    /// Generation speed for this model on this day, accumulated the same way
    /// as [`ModelUsage::performance`] so the two views agree.
    pub performance: ModelPerformance,
}

#[derive(Debug, Clone)]
pub struct DailySourceInfo {
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub models: BTreeMap<String, DailyModelInfo>,
}

#[derive(Debug, Clone)]
pub struct DailyUsage {
    pub date: NaiveDate,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    /// Keyed by client, or by machine label for `GroupBy::MachineModel`.
    pub source_breakdown: BTreeMap<String, DailySourceInfo>,
    pub message_count: u32,
    pub turn_count: u32,
}

#[derive(Debug, Clone)]
pub struct HourlyModelInfo {
    pub provider: String,
    pub display_name: String,
    pub color_key: String,
    pub tokens: TokenBreakdown,
    pub cost: f64,
}

#[derive(Debug, Clone, Default)]
pub struct HourlySourceUsage {
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub message_count: u32,
    pub turn_count: u32,
}

#[derive(Debug, Clone)]
pub struct HourlyUsage {
    pub datetime: NaiveDateTime,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    /// Clients seen, or machine labels for `GroupBy::MachineModel`.
    pub clients: BTreeSet<String>,
    pub models: BTreeMap<String, HourlyModelInfo>,
    /// Same client or machine keys as `clients`.
    pub source_breakdown: BTreeMap<String, HourlySourceUsage>,
    /// Stats filters always use the original client and normalized model.
    pub client_model_tokens: BTreeMap<String, BTreeMap<String, u64>>,
    pub message_count: u32,
    pub turn_count: u32,
}

#[derive(Debug, Clone)]
pub struct MinutelyUsage {
    pub datetime: NaiveDateTime,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    /// Clients seen, or machine labels for `GroupBy::MachineModel`.
    pub clients: BTreeSet<String>,
    pub models: BTreeMap<String, HourlyModelInfo>,
    pub message_count: u32,
    pub turn_count: u32,
}

#[derive(Debug, Clone)]
pub struct MonthlyUsage {
    pub month: String,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub message_count: u32,
    pub turn_count: u32,
}

/// Per-session usage rollup. One row per `(client, session_id)` pair so the
/// Sessions tab can show cost/tokens broken down by individual conversation
/// alongside how long the session was active and when it last saw activity.
#[derive(Debug, Clone)]
pub struct SessionUsage {
    pub session_id: String,
    pub client: String,
    /// Human-readable session title when the source client stores one
    /// (e.g. OpenCode's `session.title` column). `None` for clients that
    /// don't record a title.
    pub title: Option<String>,
    /// Canonical workspace / project directory path where the session ran.
    pub workspace_key: Option<String>,
    /// Friendly workspace / project name when available.
    pub workspace_label: Option<String>,
    /// Projects tab bucket for the message that supplied `workspace_key`.
    pub(crate) project_group_key: Option<String>,
    /// Distinct agent roles observed in this session in first-seen order.
    pub agents: Vec<String>,
    /// Distinct models used across messages in this session, in first-seen
    /// order. Most sessions use a single model; a few switch mid-conversation.
    pub models: Vec<SessionModel>,
    /// Models with a dated message in the Stats window, on flat session rows only.
    pub stats_models: Vec<String>,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub message_count: u32,
    pub turn_count: u32,
    /// Unix-ms timestamp of the first message observed in this session.
    /// `0` when every message lacked a usable timestamp.
    pub first_active_ms: i64,
    /// Unix-ms timestamp of the most recent message observed in this session.
    /// `0` when every message lacked a usable timestamp.
    pub last_active_ms: i64,
    /// Number of subagent sessions rolled into this entry. Only nonzero in
    /// `UsageData::sessions_rolled`; the flat `sessions` view leaves it 0.
    pub subagent_count: u32,
}

impl SessionUsage {
    pub(crate) fn new(client: &str, session_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            client: client.to_string(),
            title: None,
            workspace_key: None,
            workspace_label: None,
            project_group_key: None,
            agents: Vec::new(),
            models: Vec::new(),
            stats_models: Vec::new(),
            tokens: TokenBreakdown::default(),
            cost: 0.0,
            message_count: 0,
            turn_count: 0,
            first_active_ms: 0,
            last_active_ms: 0,
            subagent_count: 0,
        }
    }

    /// Merge a rolled-up subagent branch into this root entry: usage sums,
    /// the activity window extends across both, and this entry's own title
    /// (the root session's) takes precedence over the branch's. Used to fold
    /// sub-sub-agent chains into the root session. `subagent_count` is
    /// assigned from the merged child sets afterwards, not here.
    fn merge_subagent_branch(&mut self, branch: &SessionUsage) {
        self.tokens.merge(&branch.tokens);
        self.cost += branch.cost;
        self.message_count = self.message_count.saturating_add(branch.message_count);
        self.turn_count = self.turn_count.saturating_add(branch.turn_count);
        if branch.first_active_ms != 0
            && (self.first_active_ms == 0 || branch.first_active_ms < self.first_active_ms)
        {
            self.first_active_ms = branch.first_active_ms;
        }
        self.last_active_ms = self.last_active_ms.max(branch.last_active_ms);
        if self.title.is_none() {
            self.title = branch.title.clone();
        }
        if self.workspace_key.is_none() {
            self.workspace_key = branch.workspace_key.clone();
            self.project_group_key = branch.project_group_key.clone();
        }
        if self.workspace_label.is_none() {
            self.workspace_label = branch.workspace_label.clone();
        }
        for agent in &branch.agents {
            if !self.agents.contains(agent) {
                self.agents.push(agent.clone());
            }
        }
        for model in &branch.models {
            if !self
                .models
                .iter()
                .any(|m| m.display_name == model.display_name)
            {
                self.models.push(model.clone());
            }
        }
    }
}

/// Accumulate one message into a session bucket: tokens, cost, counts,
/// activity window, title adoption, and the distinct-models list. Shared by
/// the flat and subagent-rolled session aggregations. `owner_msg` is true
/// when the message belongs to the bucket's own session (vs a rolled-in
/// subagent): among owner messages the most recent title wins, so a
/// mid-session rename surfaces the latest title, while a subagent title only
/// fills an empty slot.
fn accumulate_session_entry(
    entry: &mut SessionUsage,
    msg: &UnifiedMessage,
    msg_cost: f64,
    normalized_model: &str,
    model_key: &str,
    owner_msg: bool,
    project_group_key: Option<&str>,
) {
    entry.tokens.add_message(msg);
    entry.cost += msg_cost;
    entry.message_count = entry
        .message_count
        .saturating_add(msg.message_count.max(0) as u32);
    if msg.is_turn_start {
        entry.turn_count += 1;
    }

    let ts = message_timestamp_ms(msg);
    if ts > 0 {
        if entry.first_active_ms == 0 || ts < entry.first_active_ms {
            entry.first_active_ms = ts;
        }
        if ts > entry.last_active_ms {
            entry.last_active_ms = ts;
        }
    }

    // Adopt the most recent non-empty session_title from the bucket's own
    // messages (last-wins, so a mid-session rename surfaces the latest
    // title); a subagent's title only fills the slot when the owner
    // contributed none. Parsers that don't populate the field leave it
    // `None` and the Sessions tab falls back to the ID.
    if let Some(ref title) = msg.session_title {
        let trimmed = title.trim();
        if !trimmed.is_empty() && (owner_msg || entry.title.is_none()) {
            entry.title = Some(trimmed.to_string());
        }
    }

    if let Some(ref wk) = msg.workspace_key {
        let trimmed = wk.trim();
        if !trimmed.is_empty() && (owner_msg || entry.workspace_key.is_none()) {
            entry.workspace_key = Some(trimmed.to_string());
            if entry.project_group_key.as_deref() != project_group_key {
                entry.project_group_key = project_group_key.map(str::to_string);
            }
        }
    }
    if let Some(ref wl) = msg.workspace_label {
        let trimmed = wl.trim();
        if !trimmed.is_empty() && (owner_msg || entry.workspace_label.is_none()) {
            entry.workspace_label = Some(trimmed.to_string());
        }
    }
    if let Some(ref agent) = msg.agent {
        let normalized = if msg.client == "opencode" {
            sessions::normalize_opencode_agent_name(agent)
        } else if msg.client == "copilot" {
            sessions::normalize_copilot_agent_name(agent)
        } else {
            sessions::normalize_agent_name(agent)
        };
        let trimmed = normalized.trim();
        if !trimmed.is_empty() && !entry.agents.iter().any(|a| a == trimmed) {
            entry.agents.push(trimmed.to_string());
        }
    }

    // Track distinct models in first-seen order, retaining provider and
    // color_key for correct shade-map lookups.
    if !entry
        .models
        .iter()
        .any(|m| m.display_name == normalized_model)
    {
        entry.models.push(SessionModel {
            display_name: normalized_model.to_string(),
            provider: msg.provider_id.to_string(),
            color_key: model_key.to_string(),
        });
    }
}

/// A model entry within a session, retaining the provider and color_key
/// needed for correct family-shade color lookup alongside the display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModel {
    pub display_name: String,
    pub provider: String,
    pub color_key: String,
}

/// Per-project (workspace) usage rollup. One row per workspace grouping key
/// so the Projects tab can show cost/tokens rolled up per project regardless
/// of the global `GroupBy` the Models tab is using.
#[derive(Debug, Clone)]
pub struct ProjectUsage {
    /// Stable workspace/repo identity, or a synthetic category for Codex chats.
    pub group_key: String,
    pub workspace_key: Option<String>,
    /// Display label after the `workspace_label_overrides` disambiguation pass.
    pub label: String,
    /// Real filesystem path the key resolves to, when it names one.
    pub path: Option<String>,
    /// Distinct clients seen in this project, in first-seen order.
    pub clients: Vec<String>,
    /// Distinct models used in this project, in first-seen order.
    pub models: Vec<SessionModel>,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub message_count: u32,
    pub session_count: u32,
    /// Unix-ms timestamp of the first message observed in this project.
    /// `0` when every message lacked a usable timestamp.
    pub first_active_ms: i64,
    /// Unix-ms timestamp of the most recent message observed in this project.
    /// `0` when every message lacked a usable timestamp.
    pub last_active_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ContributionDay {
    pub date: NaiveDate,
    pub tokens: u64,
    pub cost: f64,
    pub intensity: f64,
}

#[derive(Debug, Clone)]
pub struct GraphData {
    pub weeks: Vec<Vec<Option<ContributionDay>>>,
}

/// The rolling calendar includes today and the preceding 363 local dates.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StatsWindow {
    pub end: NaiveDate,
}

impl Default for StatsWindow {
    fn default() -> Self {
        Self {
            end: Local::now().date_naive(),
        }
    }
}

impl StatsWindow {
    pub const DAYS: u32 = 52 * 7;

    fn start(self) -> NaiveDate {
        self.end - chrono::Duration::days(i64::from(Self::DAYS - 1))
    }

    pub(super) fn streaks(self, daily: &[DailyUsage]) -> (u32, u32) {
        calculate_streaks_for_today(self.slice(daily, |day| day.date), self.end)
    }

    fn contains(self, date: NaiveDate) -> bool {
        (self.start()..=self.end).contains(&date)
    }

    // Daily and hourly aggregates are both stored newest first.
    fn slice<T>(self, rows: &[T], date: impl Fn(&T) -> NaiveDate) -> &[T] {
        let start = self.start();
        &rows[rows.partition_point(|row| date(row) > self.end)
            ..rows.partition_point(|row| date(row) >= start)]
    }
}

#[derive(Debug, Clone, Default)]
pub struct UsageData {
    pub models: Vec<ModelUsage>,
    pub agents: Vec<AgentUsage>,
    pub daily: Vec<DailyUsage>,
    /// Stats needs the client and normalized model even when the active
    /// grouping replaces either one with a machine, workspace or provider.
    pub stats_daily: Option<Vec<DailyUsage>>,
    pub(crate) stats_window: StatsWindow,
    pub hourly: Vec<HourlyUsage>,
    pub minutely: Vec<MinutelyUsage>,
    pub monthly: Vec<MonthlyUsage>,
    pub sessions: Vec<SessionUsage>,
    pub projects: Vec<ProjectUsage>,
    /// Sessions view with subagent sessions (messages carrying
    /// `parent_session_id`) rolled into their parent session's row.
    /// Recomputed alongside `sessions` on every aggregation.
    pub sessions_rolled: Vec<SessionUsage>,
    pub graph: Option<GraphData>,
    pub total_tokens: u64,
    pub undated_tokens: u64,
    pub total_cost: f64,
    pub loading: bool,
    pub error: Option<String>,
    pub current_streak: u32,
    pub longest_streak: u32,
}

pub(super) fn stats_needs_separate_daily(group_by: &GroupBy) -> bool {
    matches!(
        group_by,
        GroupBy::MachineModel | GroupBy::WorkspaceModel | GroupBy::ClientProviderModel
    )
}

impl UsageData {
    pub fn stats_days(&self) -> &[DailyUsage] {
        self.stats_window
            .slice(self.stats_daily.as_deref().unwrap_or(&self.daily), |day| {
                day.date
            })
    }

    pub(super) fn stats_hours(&self) -> &[HourlyUsage] {
        self.stats_window
            .slice(&self.hourly, |hour| hour.datetime.date())
    }
}

pub struct DataLoader {
    _sessions_path: Option<PathBuf>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub year: Option<String>,
    pub minutely_enabled: bool,
    pub projects_enabled: bool,
    pub worktree_rollup: WorktreeRollup,
}

#[cfg(test)]
const UNKNOWN_WORKSPACE_LABEL: &str = "Unknown workspace";

const CODEX_CHAT_GROUP_KEY: &str = "\0codex-chat";
const CODEX_CHAT_LABEL: &str = "Codex Chat";

// Workspace bucketing lives in tokscale_core::workspace_bucket so this
// aggregation and the CLI report agree on worktree rollup and on labeling
// Claude Code's dash-mangled keys.

fn is_codex_chat_workspace(key: &str) -> bool {
    // Codex Desktop gives projectless chats a dated directory under Documents.
    // Match the complete date/slug layout, including historical directories
    // that no longer exist. Ordinary folders under Documents/Codex stay separate.
    let Some((_, relative)) = key.rsplit_once("/Documents/Codex/") else {
        return false;
    };
    let Some((date, slug)) = relative.split_once('/') else {
        return false;
    };
    if date.len() != 10
        || NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err()
        || slug.is_empty()
        || matches!(slug, "." | "..")
        || slug.contains('/')
    {
        return false;
    }

    // A chat directory can become a real repository or a git worktree.
    !Path::new(key).join(".git").exists()
}

fn positive_unified_token_total(tokens: &tokscale_core::TokenBreakdown) -> i64 {
    // saturating_add (mirrors tokscale_core::TokenBreakdown::total) so a
    // clamped (i64::MAX) bucket from a corrupt source can't overflow the
    // per-message sum.
    tokens
        .input
        .max(0)
        .saturating_add(tokens.output.max(0))
        .saturating_add(tokens.cache_read.max(0))
        .saturating_add(tokens.cache_write.max(0))
        .saturating_add(tokens.reasoning.max(0))
}

fn workspace_model_display_label(workspace_label: &str, model: &str) -> String {
    format!("{workspace_label} / {model}")
}

fn workspace_model_daily_key(workspace_group_key: &str, model: &str) -> String {
    format!(
        "{}:{workspace_group_key}:{model}",
        workspace_group_key.len()
    )
}

fn daily_source_model_key(
    group_by: &GroupBy,
    workspace_group_key: &str,
    provider_id: &str,
    model: &str,
) -> String {
    match group_by {
        GroupBy::WorkspaceModel => workspace_model_daily_key(workspace_group_key, model),
        GroupBy::ClientProviderModel => format!("{provider_id}:{model}"),
        GroupBy::Model
        | GroupBy::ClientModel
        | GroupBy::Session
        | GroupBy::ClientSession
        | GroupBy::MachineModel => model.to_string(),
    }
}

fn daily_source_model_display_name(
    group_by: &GroupBy,
    workspace_label: &str,
    provider_id: &str,
    model: &str,
) -> String {
    match group_by {
        GroupBy::WorkspaceModel => workspace_model_display_label(workspace_label, model),
        GroupBy::ClientProviderModel => format!("{provider_id} / {model}"),
        GroupBy::Model
        | GroupBy::ClientModel
        | GroupBy::Session
        | GroupBy::ClientSession
        | GroupBy::MachineModel => model.to_string(),
    }
}

fn model_color_key(group_by: &GroupBy, _provider_id: &str, model: &str) -> String {
    match group_by {
        GroupBy::ClientProviderModel => model.to_string(),
        GroupBy::Model
        | GroupBy::ClientModel
        | GroupBy::WorkspaceModel
        | GroupBy::Session
        | GroupBy::ClientSession
        | GroupBy::MachineModel => model.to_string(),
    }
}

fn hourly_model_key(group_by: &GroupBy, provider_id: &str, model: &str) -> String {
    match group_by {
        GroupBy::ClientProviderModel => format!("{provider_id}:{model}"),
        GroupBy::Model
        | GroupBy::ClientModel
        | GroupBy::WorkspaceModel
        | GroupBy::Session
        | GroupBy::ClientSession
        | GroupBy::MachineModel => model.to_string(),
    }
}

fn hourly_model_display_name(group_by: &GroupBy, provider_id: &str, model: &str) -> String {
    match group_by {
        GroupBy::ClientProviderModel => format!("{provider_id} / {model}"),
        GroupBy::Model
        | GroupBy::ClientModel
        | GroupBy::WorkspaceModel
        | GroupBy::Session
        | GroupBy::ClientSession
        | GroupBy::MachineModel => model.to_string(),
    }
}

impl DataLoader {
    pub fn new(sessions_path: Option<PathBuf>) -> Self {
        Self {
            _sessions_path: sessions_path,
            since: None,
            until: None,
            year: None,
            minutely_enabled: false,
            projects_enabled: false,
            worktree_rollup: WorktreeRollup::default(),
        }
    }

    pub fn with_filters(
        sessions_path: Option<PathBuf>,
        since: Option<String>,
        until: Option<String>,
        year: Option<String>,
    ) -> Self {
        Self {
            _sessions_path: sessions_path,
            since,
            until,
            year,
            minutely_enabled: false,
            projects_enabled: false,
            worktree_rollup: WorktreeRollup::default(),
        }
    }

    pub fn with_minutely_enabled(mut self, enabled: bool) -> Self {
        self.minutely_enabled = enabled;
        self
    }

    pub fn with_projects_enabled(mut self, enabled: bool) -> Self {
        self.projects_enabled = enabled;
        self
    }

    pub fn with_worktree_rollup(mut self, rollup: WorktreeRollup) -> Self {
        self.worktree_rollup = rollup;
        self
    }

    pub fn load(
        &self,
        enabled_clients: &[ClientId],
        group_by: &GroupBy,
        include_synthetic: bool,
    ) -> Result<UsageData> {
        let mut sources: Vec<String> = enabled_clients
            .iter()
            .map(|client| client.as_str().to_string())
            .collect();
        if include_synthetic {
            sources.push("synthetic".to_string());
        }
        self.load_for_sources(sources, group_by, None)
    }

    /// Keep filter IDs verbatim: `9router` shares a parser with `gjc` but
    /// intentionally matches a narrower set of messages.
    pub(crate) fn load_for_sources(
        &self,
        sources: Vec<String>,
        group_by: &GroupBy,
        verified_factory_session: Option<&str>,
    ) -> Result<UsageData> {
        let home = crate::paths::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not find home directory"))?
            .to_string_lossy()
            .to_string();

        let opts = LocalParseOptions {
            home_dir: Some(home),
            use_env_roots: true,
            clients: Some(sources),
            since: self.since.clone(),
            until: self.until.clone(),
            year: self.year.clone(),
            scanner_settings: data_loader_scanner_settings(),
        };

        let messages = if Handle::try_current().is_ok() {
            std::thread::scope(|s| {
                s.spawn(|| {
                    // `tokscale serve` loads this way for as long as it runs. See
                    // `serve_runtime` for why it must not start worker threads.
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| e.to_string())?;
                    rt.block_on(parse_local_unified_messages_with_factory_session(
                        opts,
                        verified_factory_session,
                    ))
                })
                .join()
                .unwrap_or_else(|_| Err("data loader thread panicked".to_string()))
            })
        } else {
            Runtime::new()?.block_on(parse_local_unified_messages_with_factory_session(
                opts,
                verified_factory_session,
            ))
        }
        .map_err(anyhow::Error::msg)?;

        self.aggregate_messages(messages, group_by)
    }

    /// Build complete TUI data while leaving only the durable source-cache
    /// write pending. The caller owns that write and must persist it on the
    /// same background loader thread after publishing the aggregate data.
    pub fn load_deferred(
        &self,
        enabled_clients: &[ClientId],
        group_by: &GroupBy,
        include_synthetic: bool,
    ) -> Result<(UsageData, PendingSourceCacheSave)> {
        let home = crate::paths::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not find home directory"))?
            .to_string_lossy()
            .to_string();

        let mut sources: Vec<String> = enabled_clients
            .iter()
            .map(|client| client.as_str().to_string())
            .collect();
        if include_synthetic {
            sources.push("synthetic".to_string());
        }

        let opts = LocalParseOptions {
            home_dir: Some(home),
            use_env_roots: true,
            clients: Some(sources),
            since: self.since.clone(),
            until: self.until.clone(),
            year: self.year.clone(),
            scanner_settings: data_loader_scanner_settings(),
        };

        let (messages, pending_save) = if Handle::try_current().is_ok() {
            std::thread::scope(|s| {
                s.spawn(|| {
                    let rt = Runtime::new().map_err(|e| e.to_string())?;
                    rt.block_on(parse_local_unified_messages_deferred(opts))
                })
                .join()
                .unwrap_or_else(|_| Err("data loader thread panicked".to_string()))
            })
        } else {
            Runtime::new()?.block_on(parse_local_unified_messages_deferred(opts))
        }
        .map_err(anyhow::Error::msg)?;

        match self.aggregate_messages(messages, group_by) {
            Ok(data) => Ok((data, pending_save)),
            Err(error) => {
                // Parsing has already mutated the owned source cache. Do not
                // throw that work away merely because TUI aggregation failed.
                pending_save.persist();
                Err(error)
            }
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn load_with_pricing(
        &self,
        enabled_clients: &[ClientId],
        group_by: &GroupBy,
        include_synthetic: bool,
        pricing: &tokscale_core::pricing::PricingService,
    ) -> Result<UsageData> {
        let home = crate::paths::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not find home directory"))?
            .to_string_lossy()
            .to_string();

        let mut sources: Vec<String> = enabled_clients
            .iter()
            .map(|client| client.as_str().to_string())
            .collect();
        if include_synthetic {
            sources.push("synthetic".to_string());
        }

        let opts = LocalParseOptions {
            home_dir: Some(home),
            clients: Some(sources),
            since: self.since.clone(),
            until: self.until.clone(),
            year: self.year.clone(),
            use_env_roots: false,
            scanner_settings: data_loader_scanner_settings(),
        };

        let messages = if Handle::try_current().is_ok() {
            std::thread::scope(|s| {
                s.spawn(|| {
                    let rt = Runtime::new().map_err(|e| e.to_string())?;
                    rt.block_on(tokscale_core::parse_local_unified_messages_with_pricing(
                        opts,
                        Some(pricing),
                    ))
                })
                .join()
                .unwrap_or_else(|_| Err("data loader thread panicked".to_string()))
            })
        } else {
            Runtime::new()?.block_on(tokscale_core::parse_local_unified_messages_with_pricing(
                opts,
                Some(pricing),
            ))
        }
        .map_err(anyhow::Error::msg)?;

        self.aggregate_messages(messages, group_by)
    }

    fn aggregate_messages(
        &self,
        messages: Vec<UnifiedMessage>,
        group_by: &GroupBy,
    ) -> Result<UsageData> {
        self.aggregate_messages_in_window(messages, group_by, StatsWindow::default())
    }

    fn aggregate_messages_in_window(
        &self,
        messages: Vec<UnifiedMessage>,
        group_by: &GroupBy,
        stats_window: StatsWindow,
    ) -> Result<UsageData> {
        let mut model_map: HashMap<String, ModelUsage> = HashMap::new();
        let mut agent_map: HashMap<String, AgentUsage> = HashMap::new();
        let mut agent_clients: HashMap<String, BTreeSet<tokscale_core::SharedStr>> = HashMap::new();
        let mut daily_map: HashMap<NaiveDate, DailyUsage> = HashMap::new();
        let mut stats_daily_map = stats_needs_separate_daily(group_by).then(HashMap::new);
        let mut hourly_map: HashMap<NaiveDateTime, HourlyUsage> = HashMap::new();
        let mut minutely_map: HashMap<NaiveDateTime, MinutelyUsage> = HashMap::new();
        let mut model_session_ids: HashMap<String, HashSet<String>> = HashMap::new();
        let mut model_days: HashMap<String, BTreeMap<NaiveDate, ModelDayUsage>> = HashMap::new();
        let mut session_map: HashMap<String, SessionUsage> = HashMap::new();
        let mut openclaw_titles: HashMap<&str, (Option<&str>, bool)> = HashMap::new();
        let mut project_map: HashMap<String, ProjectUsage> = HashMap::new();
        let mut project_session_ids: HashMap<String, HashSet<String>> = HashMap::new();
        // Memoizes the filesystem probes that resolve a workspace key to a label.
        let mut workspace_labeler = tokscale_core::WorkspaceLabeler::default();
        // Labels are basenames, so two different directories that share one paint
        // the same row text. Resolve the whole set up front so collisions can be
        // qualified before the first row -- and use the same core helper the CLI
        // report does, because a label that differs between the two views is a
        // bug report waiting to happen.
        let workspace_label_overrides = if *group_by == GroupBy::WorkspaceModel {
            tokscale_core::workspace_label_overrides(
                &messages,
                self.worktree_rollup,
                &mut workspace_labeler,
            )
        } else {
            HashMap::new()
        };
        // Inspect each distinct Codex path once, rather than probing .git for
        // every usage event. Keep the raw workspace metadata for other views.
        let mut codex_chat_workspaces: HashSet<&str> = if self.projects_enabled {
            messages
                .iter()
                .filter(|msg| msg.client == "codex")
                .filter_map(|msg| msg.workspace_key.as_deref())
                .collect()
        } else {
            HashSet::new()
        };
        codex_chat_workspaces.retain(|key| is_codex_chat_workspace(key));
        let is_codex_chat = |msg: &UnifiedMessage| {
            msg.client == "codex"
                && msg
                    .workspace_key
                    .as_deref()
                    .is_some_and(|key| codex_chat_workspaces.contains(key))
        };

        // Projects otherwise group by repo identity (MergeIntoRepo): Claude Code's
        // dash-mangled slugs and the real paths other clients record must land
        // in one row. Overrides are keyed by group key, so this needs its own
        // pass whenever the Models grouping above uses different semantics.
        let mut projects_label_overrides = if self.projects_enabled {
            tokscale_core::workspace_label_overrides(
                messages.iter().filter(|msg| !is_codex_chat(msg)),
                WorktreeRollup::MergeIntoRepo,
                &mut workspace_labeler,
            )
        } else {
            HashMap::new()
        };
        if !codex_chat_workspaces.is_empty() {
            // Reserve the category label; a real project with the same name
            // keeps its own identity and is shown with its path instead.
            for (key, label) in &mut projects_label_overrides {
                if label == CODEX_CHAT_LABEL {
                    *label = key.clone();
                }
            }
        }
        let mut session_rolled_map: HashMap<String, SessionUsage> = HashMap::new();
        // Distinct subagent session ids rolled into each bucket, so the
        // "(+N)" marker counts sessions, not messages.
        let mut rolled_child_sessions: HashMap<String, HashSet<tokscale_core::SharedStr>> =
            HashMap::new();
        // Immediate-parent edge per subagent session (child key -> parent
        // key), recorded once per link. Messages name only their immediate
        // parent, so sub-sub-agent chains are resolved to the root session
        // from these edges after the pass.
        // With --since/--until, an intermediate session may have no surviving
        // usage and therefore no edge: its descendants roll up under their
        // immediate parent instead of the root. Totals are preserved.
        let mut rolled_parent_of: HashMap<String, String> = HashMap::new();

        for msg in &messages {
            // Recovered daily-floor rows are day-level aggregates with a
            // synthetic session/agent identity; they must not appear as fake
            // sessions in the Sessions tab or fake agents in the Agents tab.
            // Their tokens and cost still count toward the model, daily and
            // project aggregates below (hourly and minutely skip them, since a
            // day-level fill has no intra-day shape), so this is filtered per
            // aggregation rather than by dropping the message from the loop.
            // Their synthetic session id is also kept out of session counts.
            let is_recovery_floor = tokscale_core::recovery::is_daily(msg);
            let normalized_model =
                model_name_for_grouping(&msg.client, &msg.provider_id, &msg.model_id);
            let model_key = normalize_model_for_grouping(&msg.model_id);
            // Resolving a workspace label reads the filesystem, and groupings
            // other than WorkspaceModel throw it away — the TUI defaults to
            // ClientModel and auto-refreshes, so it is only paid when the
            // workspace grouping or the Projects tab actually consumes it.
            let (workspace_group_key, workspace_key, workspace_label) =
                if *group_by == GroupBy::WorkspaceModel {
                    let (group_key, key, label) = tokscale_core::workspace_bucket(
                        msg,
                        self.worktree_rollup,
                        &mut workspace_labeler,
                    );
                    let label = workspace_label_overrides
                        .get(&group_key)
                        .cloned()
                        .unwrap_or(label);
                    (group_key, key, label)
                } else {
                    (String::new(), None, String::new())
                };
            let (project_group_key, project_key, project_label) = if self.projects_enabled {
                if is_codex_chat(msg) {
                    (
                        CODEX_CHAT_GROUP_KEY.to_string(),
                        None,
                        CODEX_CHAT_LABEL.to_string(),
                    )
                } else {
                    let (group_key, key, label) = tokscale_core::workspace_bucket(
                        msg,
                        WorktreeRollup::MergeIntoRepo,
                        &mut workspace_labeler,
                    );
                    let label = projects_label_overrides
                        .get(&group_key)
                        .cloned()
                        .unwrap_or(label);
                    (group_key, key, label)
                }
            } else {
                (String::new(), None, String::new())
            };
            let key = match group_by {
                GroupBy::Model => normalized_model.clone(),
                GroupBy::ClientModel => format!("{}:{}", msg.client, normalized_model),
                GroupBy::ClientProviderModel => {
                    format!("{}:{}:{}", msg.client, msg.provider_id, normalized_model)
                }
                GroupBy::WorkspaceModel => {
                    format!("{}:{}", workspace_group_key, normalized_model)
                }
                GroupBy::Session => format!("{}:{}", msg.session_id, normalized_model),
                GroupBy::ClientSession => {
                    format!("{}:{}:{}", msg.client, msg.session_id, normalized_model)
                }
                GroupBy::MachineModel => {
                    let machine = tokscale_core::message_machine_label(msg);
                    format!("{}:{}:{}", machine.len(), machine, normalized_model)
                }
            };
            let merge_clients = matches!(
                group_by,
                GroupBy::Model | GroupBy::WorkspaceModel | GroupBy::MachineModel
            );
            // What the time-period views' Source column lists: the machine for
            // `machine,model`, the client otherwise.
            let period_source = if *group_by == GroupBy::MachineModel {
                tokscale_core::message_machine_label(msg)
            } else {
                msg.client.as_str()
            };

            let model_entry = model_map.entry(key.clone()).or_insert_with(|| ModelUsage {
                model: normalized_model.clone(),
                color_key: model_key.clone(),
                provider: msg.provider_id.to_string(),
                client: msg.client.to_string(),
                workspace_key: if *group_by == GroupBy::WorkspaceModel {
                    workspace_key.clone()
                } else {
                    None
                },
                workspace_label: if *group_by == GroupBy::WorkspaceModel {
                    Some(workspace_label.clone())
                } else {
                    None
                },
                machine: if *group_by == GroupBy::MachineModel {
                    Some(tokscale_core::message_machine_label(msg).to_string())
                } else {
                    None
                },
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                performance: ModelPerformance::default(),
                session_count: 0,
                group_key: key.clone(),
                daily: Vec::new(),
            });

            if merge_clients && !model_entry.client.split(", ").any(|s| s == msg.client) {
                model_entry.client = format!("{}, {}", model_entry.client, msg.client);
            }

            if *group_by != GroupBy::ClientProviderModel
                && !model_entry
                    .provider
                    .split(", ")
                    .any(|p| p == msg.provider_id)
            {
                model_entry.provider = format!("{}, {}", model_entry.provider, msg.provider_id);
            }

            model_entry.tokens.add_message(msg);
            let msg_cost = if msg.cost.is_finite() && msg.cost >= 0.0 {
                msg.cost
            } else {
                0.0
            };
            model_entry.cost += msg_cost;
            model_entry
                .performance
                .record_message(positive_unified_token_total(&msg.tokens), msg.duration_ms);

            let message_date = parse_date(&msg.date);
            if let Some(date) = message_date {
                let model_day = model_days
                    .entry(key.clone())
                    .or_default()
                    .entry(date)
                    .or_insert_with(|| ModelDayUsage {
                        date,
                        tokens: TokenBreakdown::default(),
                        cost: 0.0,
                        messages: 0,
                        performance: ModelPerformance::default(),
                    });
                model_day.tokens.add_message(msg);
                model_day.cost += msg_cost;
                model_day.messages = model_day
                    .messages
                    .saturating_add(msg.message_count.max(0) as u64);
                model_day
                    .performance
                    .record_message(positive_unified_token_total(&msg.tokens), msg.duration_ms);
            }

            // A recovered daily floor has a synthetic session id; it adds usage
            // but is not a session, so it must not raise session counts.
            if !is_recovery_floor {
                let session_key = format!("{}:{}", msg.client, msg.session_id);
                let model_sessions = model_session_ids.entry(key).or_default();
                if model_sessions.insert(session_key) {
                    model_entry.session_count += 1;
                }
            }

            if !is_recovery_floor {
                if let Some(agent) = msg.agent.as_ref() {
                    let normalized_agent = if msg.client == "opencode" {
                        sessions::normalize_opencode_agent_name(agent)
                    } else if msg.client == "copilot" {
                        sessions::normalize_copilot_agent_name(agent)
                    } else {
                        sessions::normalize_agent_name(agent)
                    };
                    let agent_entry =
                        agent_map
                            .entry(normalized_agent.clone())
                            .or_insert_with(|| AgentUsage {
                                agent: normalized_agent.clone(),
                                clients: String::new(),
                                tokens: TokenBreakdown::default(),
                                cost: 0.0,
                                message_count: 0,
                            });

                    agent_entry.tokens.add_message(msg);
                    agent_entry.cost += msg_cost;
                    agent_entry.message_count = agent_entry
                        .message_count
                        .saturating_add(msg.message_count.max(0) as u32);

                    agent_clients
                        .entry(normalized_agent)
                        .or_default()
                        .insert(msg.client.clone());
                }
            }

            if let Some(date) = message_date {
                daily_entry(&mut daily_map, date).record(
                    msg,
                    msg_cost,
                    period_source,
                    daily_source_model_key(
                        group_by,
                        &workspace_group_key,
                        &msg.provider_id,
                        &normalized_model,
                    ),
                    || {
                        daily_source_model_display_name(
                            group_by,
                            &workspace_label,
                            &msg.provider_id,
                            &normalized_model,
                        )
                    },
                    || model_color_key(group_by, &msg.provider_id, &model_key),
                );

                if let Some(stats_days) = &mut stats_daily_map {
                    daily_entry(stats_days, date).record(
                        msg,
                        msg_cost,
                        &msg.client,
                        normalized_model.clone(),
                        || normalized_model.clone(),
                        || model_key.clone(),
                    );
                }
            }

            // Hourly aggregation: derive hour from timestamp (Unix ms),
            // falling back to msg.date 00:00 when timestamp is missing/zero
            // so we don't silently drop messages (matches CLI bucketing).
            if let Some(hour_dt) = hour_bucket_with_fallback(msg.timestamp, &msg.date)
                .filter(|_| !tokscale_core::recovery::is_daily(msg))
            {
                let hourly_entry = hourly_map.entry(hour_dt).or_insert_with(|| HourlyUsage {
                    datetime: hour_dt,
                    tokens: TokenBreakdown::default(),
                    cost: 0.0,
                    clients: BTreeSet::new(),
                    models: BTreeMap::new(),
                    client_model_tokens: BTreeMap::new(),
                    source_breakdown: BTreeMap::new(),
                    message_count: 0,
                    turn_count: 0,
                });

                let tokens = TokenBreakdown::from_message(msg);
                hourly_entry.tokens.merge(&tokens);
                let model_total = hourly_entry
                    .client_model_tokens
                    .entry(msg.client.to_string())
                    .or_default()
                    .entry(normalized_model.clone())
                    .or_default();
                *model_total = model_total.saturating_add(tokens.total());
                let h_cost = if msg.cost.is_finite() && msg.cost >= 0.0 {
                    msg.cost
                } else {
                    0.0
                };
                hourly_entry.cost += h_cost;
                hourly_entry.message_count += msg.message_count.max(0) as u32;
                if msg.is_turn_start {
                    hourly_entry.turn_count += 1;
                }
                hourly_entry.clients.insert(period_source.to_string());
                let source = hourly_entry
                    .source_breakdown
                    .entry(period_source.to_string())
                    .or_default();
                source.tokens.merge(&tokens);
                source.cost += h_cost;
                source.message_count = source
                    .message_count
                    .saturating_add(msg.message_count.max(0) as u32);
                source.turn_count = source
                    .turn_count
                    .saturating_add(u32::from(msg.is_turn_start));

                let hourly_model_key =
                    hourly_model_key(group_by, &msg.provider_id, &normalized_model);
                let h_model = hourly_entry
                    .models
                    .entry(hourly_model_key)
                    .or_insert_with(|| HourlyModelInfo {
                        provider: msg.provider_id.to_string(),
                        display_name: hourly_model_display_name(
                            group_by,
                            &msg.provider_id,
                            &normalized_model,
                        ),
                        color_key: model_color_key(group_by, &msg.provider_id, &model_key),
                        tokens: TokenBreakdown::default(),
                        cost: 0.0,
                    });
                h_model.tokens.merge(&tokens);
                h_model.cost += h_cost;
            }

            // Minute aggregation: same fallback semantics as hourly, but
            // truncated to the minute. Used by the Minutely tab. Gated
            // on `Settings::minutely_tab_enabled` so users who never open
            // the tab do not pay the per-minute bucketing cost.
            let minute_bucket = if self.minutely_enabled {
                minute_bucket_with_fallback(msg.timestamp, &msg.date)
                    .filter(|_| !tokscale_core::recovery::is_daily(msg))
            } else {
                None
            };
            if let Some(minute_dt) = minute_bucket {
                let minutely_entry =
                    minutely_map
                        .entry(minute_dt)
                        .or_insert_with(|| MinutelyUsage {
                            datetime: minute_dt,
                            tokens: TokenBreakdown::default(),
                            cost: 0.0,
                            clients: BTreeSet::new(),
                            models: BTreeMap::new(),
                            message_count: 0,
                            turn_count: 0,
                        });

                minutely_entry.tokens.add_message(msg);
                let m_cost = if msg.cost.is_finite() && msg.cost >= 0.0 {
                    msg.cost
                } else {
                    0.0
                };
                minutely_entry.cost += m_cost;
                minutely_entry.message_count += msg.message_count.max(0) as u32;
                if msg.is_turn_start {
                    minutely_entry.turn_count += 1;
                }
                minutely_entry.clients.insert(period_source.to_string());

                let m_model_key = hourly_model_key(group_by, &msg.provider_id, &normalized_model);
                let m_model =
                    minutely_entry
                        .models
                        .entry(m_model_key)
                        .or_insert_with(|| HourlyModelInfo {
                            provider: msg.provider_id.to_string(),
                            display_name: hourly_model_display_name(
                                group_by,
                                &msg.provider_id,
                                &normalized_model,
                            ),
                            color_key: model_color_key(group_by, &msg.provider_id, &model_key),
                            tokens: TokenBreakdown::default(),
                            cost: 0.0,
                        });
                m_model.tokens.add_message(msg);
                m_model.cost += m_cost;
            }

            // Session aggregation: one bucket per (client, session_id) so the
            // Sessions tab can show cost/tokens per individual conversation.
            // Skips messages with an empty session_id (some legacy/scanner
            // records lack one) rather than lumping them into a single bogus
            // "no-session" row.
            //
            // A second, parallel aggregation rolls subagent sessions (OMP
            // transcripts carrying `parent_session_id`) into their parent's
            // bucket so the Sessions tab can show the full cost of a session
            // including its subagents. Sub-sub-agent chains land one level
            // down here and fold into the root session after the pass. Both
            // views are built in the same pass because messages are dropped
            // after aggregation.
            if !is_recovery_floor && !msg.session_id.is_empty() {
                if msg.client == "openclaw" {
                    // An OpenClaw ID can belong to more than one agent. Each
                    // agent resolves its own current title before aggregation.
                    let title = msg.session_title.as_deref();
                    let (first_title, conflicted) = openclaw_titles
                        .entry(msg.session_id.as_str())
                        .or_insert((title, false));
                    *conflicted |= *first_title != title;
                }
                let session_project_key =
                    self.projects_enabled.then_some(project_group_key.as_str());
                let session_key = format!("{}:{}", msg.client, msg.session_id);
                let session_entry = session_map
                    .entry(session_key)
                    .or_insert_with(|| SessionUsage::new(&msg.client, &msg.session_id));
                if message_date.is_some_and(|date| stats_window.contains(date))
                    && !session_entry.stats_models.contains(&normalized_model)
                {
                    session_entry.stats_models.push(normalized_model.clone());
                }
                accumulate_session_entry(
                    session_entry,
                    msg,
                    msg_cost,
                    &normalized_model,
                    &model_key,
                    true,
                    session_project_key,
                );

                let (rolled_session_id, is_subagent_msg) = match msg.parent_session_id.as_deref() {
                    Some(parent) if !parent.is_empty() && parent != msg.session_id => {
                        (parent, true)
                    }
                    _ => (msg.session_id.as_str(), false),
                };
                let rolled_key = format!("{}:{}", msg.client, rolled_session_id);
                let rolled_entry = session_rolled_map
                    .entry(rolled_key.clone())
                    .or_insert_with(|| SessionUsage::new(&msg.client, rolled_session_id));
                if is_subagent_msg
                    && rolled_child_sessions
                        .entry(rolled_key.clone())
                        .or_default()
                        .insert(msg.session_id.clone())
                {
                    // First sight of this link: remember the edge so the
                    // chain fold below can resolve it to the root.
                    rolled_parent_of
                        .insert(format!("{}:{}", msg.client, msg.session_id), rolled_key);
                }
                accumulate_session_entry(
                    rolled_entry,
                    msg,
                    msg_cost,
                    &normalized_model,
                    &model_key,
                    !is_subagent_msg,
                    session_project_key,
                );
            }

            // Project aggregation: one bucket per repo identity so the Projects
            // tab rolls up per project no matter which global grouping the
            // Models tab is using. Gated on `projects_enabled` because the
            // workspace resolution above is only paid when this or the
            // WorkspaceModel grouping consumes it.
            if self.projects_enabled {
                let project_entry =
                    project_map
                        .entry(project_group_key.clone())
                        .or_insert_with(|| ProjectUsage {
                            group_key: project_group_key.clone(),
                            workspace_key: project_key.clone(),
                            label: project_label.clone(),
                            path: None,
                            clients: Vec::new(),
                            models: Vec::new(),
                            tokens: TokenBreakdown::default(),
                            cost: 0.0,
                            message_count: 0,
                            session_count: 0,
                            first_active_ms: 0,
                            last_active_ms: 0,
                        });

                project_entry.tokens.add_message(msg);
                project_entry.cost += msg_cost;
                project_entry.message_count = project_entry
                    .message_count
                    .saturating_add(msg.message_count.max(0) as u32);

                let ts = message_timestamp_ms(msg);
                if ts > 0 {
                    if project_entry.first_active_ms == 0 || ts < project_entry.first_active_ms {
                        project_entry.first_active_ms = ts;
                    }
                    if ts > project_entry.last_active_ms {
                        project_entry.last_active_ms = ts;
                    }
                }

                if !project_entry.clients.iter().any(|c| c == &msg.client) {
                    project_entry.clients.push(msg.client.to_string());
                }

                if !project_entry
                    .models
                    .iter()
                    .any(|m| m.display_name == normalized_model)
                {
                    project_entry.models.push(SessionModel {
                        display_name: normalized_model.clone(),
                        provider: msg.provider_id.to_string(),
                        color_key: model_key.clone(),
                    });
                }

                if !is_recovery_floor && !msg.session_id.is_empty() {
                    let session_key = format!("{}:{}", msg.client, msg.session_id);
                    let project_sessions = project_session_ids
                        .entry(project_group_key.clone())
                        .or_default();
                    if project_sessions.insert(session_key) {
                        project_entry.session_count += 1;
                    }
                }
            }
        }

        let mut models: Vec<ModelUsage> = model_map
            .into_values()
            .map(|mut model| {
                model
                    .performance
                    .finalize(i64::try_from(model.tokens.total()).unwrap_or(i64::MAX));
                model.daily = model_days
                    .remove(&model.group_key)
                    .unwrap_or_default()
                    .into_values()
                    .map(|mut day| {
                        day.performance
                            .finalize(i64::try_from(day.tokens.total()).unwrap_or(i64::MAX));
                        day
                    })
                    .collect();
                model
            })
            .collect();
        models.sort_by(|a, b| {
            b.cost
                .total_cmp(&a.cost)
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| a.provider.cmp(&b.provider))
        });

        for (agent, clients) in agent_clients {
            if let Some(agent_entry) = agent_map.get_mut(&agent) {
                agent_entry.clients = clients.into_iter().collect::<Vec<_>>().join(", ");
            }
        }

        let mut agents: Vec<AgentUsage> = agent_map.into_values().collect();
        agents.sort_by(|a, b| {
            b.cost
                .total_cmp(&a.cost)
                .then_with(|| b.tokens.total().cmp(&a.tokens.total()))
                .then_with(|| a.agent.cmp(&b.agent))
        });

        let daily = finish_daily(daily_map);
        let stats_daily = stats_daily_map.map(finish_daily);

        let mut hourly: Vec<HourlyUsage> = hourly_map.into_values().collect();
        hourly.sort_by_key(|b| std::cmp::Reverse(b.datetime));

        let mut minutely: Vec<MinutelyUsage> = minutely_map.into_values().collect();
        minutely.sort_by_key(|b| std::cmp::Reverse(b.datetime));

        let monthly = aggregate_monthly_from_daily(&daily);

        // Fold sub-sub-agent chains into the root session: a message names
        // only its immediate parent, so an intermediate subagent would
        // otherwise surface as a rolled row holding only its own children.
        // Cyclic links (corrupt data) stay as direct-parent roll-ups.
        for child_key in rolled_parent_of.keys() {
            let root_key = {
                let mut root = child_key.clone();
                let mut seen = HashSet::new();
                while seen.insert(root.clone()) {
                    match rolled_parent_of.get(&root) {
                        Some(parent) => root = parent.clone(),
                        None => break,
                    }
                }
                root
            };
            if child_key == &root_key {
                continue;
            }
            let Some(child_entry) = session_rolled_map.remove(child_key) else {
                continue;
            };
            let Some(root_entry) = session_rolled_map.get_mut(&root_key) else {
                // A chain whose intermediate session contributed no surviving
                // message (a date filter cut its rows, or it emitted no usage)
                // has no edge to its own parent, so the root cannot be
                // resolved. Keep the child's row rather than drop its usage.
                session_rolled_map.insert(child_key.clone(), child_entry);
                continue;
            };
            root_entry.merge_subagent_branch(&child_entry);
            if let Some(children) = rolled_child_sessions.remove(child_key) {
                rolled_child_sessions
                    .entry(root_key)
                    .or_default()
                    .extend(children);
            }
        }

        for (key, children) in rolled_child_sessions {
            if let Some(entry) = session_rolled_map.get_mut(&key) {
                entry.subagent_count = children.len() as u32;
            }
        }

        for entry in session_map
            .values_mut()
            .chain(session_rolled_map.values_mut())
        {
            if entry.client == "openclaw"
                && openclaw_titles
                    .get(entry.session_id.as_str())
                    .is_some_and(|(_, conflicted)| *conflicted)
            {
                entry.title = None;
            }
        }

        let sort_sessions = |sessions: &mut Vec<SessionUsage>| {
            sessions.sort_by(|a, b| {
                b.cost
                    .total_cmp(&a.cost)
                    .then_with(|| b.last_active_ms.cmp(&a.last_active_ms))
                    .then_with(|| a.client.cmp(&b.client))
                    .then_with(|| a.session_id.cmp(&b.session_id))
            });
        };
        let mut sessions: Vec<SessionUsage> = session_map.into_values().collect();
        sort_sessions(&mut sessions);
        let mut sessions_rolled: Vec<SessionUsage> = session_rolled_map.into_values().collect();
        sort_sessions(&mut sessions_rolled);

        let mut projects: Vec<ProjectUsage> = project_map.into_values().collect();
        // Path resolution is deferred to here so it runs once per distinct
        // project (memoized in the labeler), not once per message.
        for project in &mut projects {
            project.path = workspace_labeler.path(&project.group_key);
        }
        projects.sort_by(|a, b| {
            b.cost
                .total_cmp(&a.cost)
                .then_with(|| b.last_active_ms.cmp(&a.last_active_ms))
                .then_with(|| a.label.cmp(&b.label))
                .then_with(|| a.group_key.cmp(&b.group_key))
        });

        // Plain `.sum()` panics (debug) / wraps (release) on overflow across
        // many models; a single corrupt/huge bucket must not poison the
        // whole total, so fold with saturating_add like `TokenBreakdown::total`.
        let total_tokens: u64 = models
            .iter()
            .map(|m| m.tokens.total())
            .fold(0u64, u64::saturating_add);
        let total_cost: f64 = models
            .iter()
            .map(|m| if m.cost.is_finite() { m.cost } else { 0.0 })
            .sum();

        let graph = build_contribution_graph_for_today(&daily, stats_window.end);
        let (current_streak, longest_streak) = stats_window.streaks(&daily);

        Ok(UsageData {
            models,
            agents,
            daily,
            stats_daily,
            stats_window,
            hourly,
            minutely,
            monthly,
            sessions,
            projects,
            sessions_rolled,
            graph: Some(graph),
            total_tokens,
            undated_tokens: messages
                .iter()
                .filter(|m| tokscale_core::claude_desktop::is_undated_balance(m))
                .fold(0u64, |total, m| {
                    total.saturating_add(m.tokens.total().max(0) as u64)
                }),
            total_cost,
            loading: false,
            error: None,
            current_streak,
            longest_streak,
        })
    }
}

fn daily_entry(days: &mut HashMap<NaiveDate, DailyUsage>, date: NaiveDate) -> &mut DailyUsage {
    days.entry(date).or_insert_with(|| DailyUsage {
        date,
        tokens: TokenBreakdown::default(),
        cost: 0.0,
        source_breakdown: BTreeMap::new(),
        message_count: 0,
        turn_count: 0,
    })
}

impl DailyUsage {
    fn record(
        &mut self,
        msg: &UnifiedMessage,
        cost: f64,
        source: &str,
        model_key: String,
        display_name: impl FnOnce() -> String,
        color_key: impl FnOnce() -> String,
    ) {
        self.tokens.add_message(msg);
        self.cost += cost;
        self.message_count = self
            .message_count
            .saturating_add(msg.message_count.max(0) as u32);
        self.turn_count = self.turn_count.saturating_add(u32::from(msg.is_turn_start));

        let source = self
            .source_breakdown
            .entry(source.to_string())
            .or_insert_with(|| DailySourceInfo {
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                models: BTreeMap::new(),
            });
        source.tokens.add_message(msg);
        source.cost += cost;

        let model = source
            .models
            .entry(model_key)
            .or_insert_with(|| DailyModelInfo {
                provider: msg.provider_id.to_string(),
                display_name: display_name(),
                color_key: color_key(),
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                messages: 0,
                performance: ModelPerformance::default(),
            });
        model.tokens.add_message(msg);
        model.cost += cost;
        model.messages = model
            .messages
            .saturating_add(msg.message_count.max(0) as u64);
        model
            .performance
            .record_message(positive_unified_token_total(&msg.tokens), msg.duration_ms);
    }
}

fn finish_daily(days: HashMap<NaiveDate, DailyUsage>) -> Vec<DailyUsage> {
    let mut daily: Vec<_> = days.into_values().collect();
    for day in &mut daily {
        for model in day
            .source_breakdown
            .values_mut()
            .flat_map(|source| source.models.values_mut())
        {
            model
                .performance
                .finalize(i64::try_from(model.tokens.total()).unwrap_or(i64::MAX));
        }
    }
    daily.sort_by_key(|day| std::cmp::Reverse(day.date));
    daily
}

fn parse_date(date_str: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()
}

/// Resolve a message to a Unix-ms timestamp, falling back to the `date`
/// string's midnight when `timestamp` is missing/zero. Local midnight is
/// preferred so the date renders on the same calendar day in the user's
/// timezone. DST edge cases are handled explicitly:
/// - Fall-back overlap (two valid midnights): take the earliest so the date
///   stays on the correct day.
/// - Spring-forward gap (midnight doesn't exist): fall back to UTC midnight
///   rather than silently returning 0 and losing the session boundary.
fn message_timestamp_ms(msg: &UnifiedMessage) -> i64 {
    if msg.timestamp > 0 {
        return msg.timestamp;
    }
    use chrono::TimeZone;
    parse_date(&msg.date)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| match Local.from_local_datetime(&dt) {
            chrono::LocalResult::Single(local) => local.timestamp_millis(),
            chrono::LocalResult::Ambiguous(earliest, _) => earliest.timestamp_millis(),
            chrono::LocalResult::None => dt.and_utc().timestamp_millis(),
        })
        .unwrap_or(0)
}

/// Convert Unix ms timestamp to a NaiveDateTime truncated to the hour (local tz).
fn timestamp_to_hour(timestamp_ms: i64) -> Option<NaiveDateTime> {
    use chrono::TimeZone;
    if timestamp_ms <= 0 {
        return None;
    }
    let ts_secs = timestamp_ms / 1000;
    match Local.timestamp_opt(ts_secs, 0) {
        chrono::LocalResult::Single(dt) => {
            let naive = dt.naive_local();
            Some(
                naive
                    .date()
                    .and_hms_opt(naive.hour(), 0, 0)
                    .unwrap_or(naive),
            )
        }
        _ => None,
    }
}

/// Derive an hour-truncated NaiveDateTime from `msg.timestamp` when present,
/// otherwise fall back to `msg.date`'s 00:00 bucket so messages with missing
/// timestamps are not silently dropped from hourly aggregation. Mirrors the
/// CLI hourly bucketing behavior in `tokscale-core::lib::get_hourly_report`.
fn hour_bucket_with_fallback(timestamp_ms: i64, date_str: &str) -> Option<NaiveDateTime> {
    if let Some(dt) = timestamp_to_hour(timestamp_ms) {
        return Some(dt);
    }
    parse_date(date_str).and_then(|d| d.and_hms_opt(0, 0, 0))
}

/// Convert Unix ms timestamp to a NaiveDateTime truncated to the minute (local tz).
fn timestamp_to_minute(timestamp_ms: i64) -> Option<NaiveDateTime> {
    use chrono::TimeZone;
    if timestamp_ms <= 0 {
        return None;
    }
    let ts_secs = timestamp_ms / 1000;
    match Local.timestamp_opt(ts_secs, 0) {
        chrono::LocalResult::Single(dt) => {
            let naive = dt.naive_local();
            Some(
                naive
                    .date()
                    .and_hms_opt(naive.hour(), naive.minute(), 0)
                    .unwrap_or(naive),
            )
        }
        _ => None,
    }
}

/// Derive a minute-truncated NaiveDateTime from `msg.timestamp` when present,
/// otherwise fall back to `msg.date`'s 00:00 bucket so messages with missing
/// timestamps are not silently dropped from minutely aggregation.
fn minute_bucket_with_fallback(timestamp_ms: i64, date_str: &str) -> Option<NaiveDateTime> {
    if let Some(dt) = timestamp_to_minute(timestamp_ms) {
        return Some(dt);
    }
    parse_date(date_str).and_then(|d| d.and_hms_opt(0, 0, 0))
}

pub(super) fn build_contribution_graph_for_today(
    daily: &[DailyUsage],
    today: NaiveDate,
) -> GraphData {
    let window = StatsWindow { end: today };
    let start_date = window.start();
    let end_date = today;
    let daily = window.slice(daily, |day| day.date);

    let daily_map: HashMap<NaiveDate, &DailyUsage> = daily.iter().map(|d| (d.date, d)).collect();

    let max_cost = daily.iter().map(|d| d.cost).fold(0.0_f64, |a, b| a.max(b));

    let mut weeks: Vec<Vec<Option<ContributionDay>>> = Vec::new();
    let mut current_week = vec![None; start_date.weekday().num_days_from_sunday() as usize];

    let mut current_date = start_date;
    while current_date <= end_date {
        let day = if let Some(usage) = daily_map.get(&current_date) {
            let raw_intensity = if max_cost > 0.0 {
                usage.cost / max_cost
            } else {
                0.0
            };
            let intensity = if raw_intensity.is_finite() {
                raw_intensity.clamp(0.0, 1.0)
            } else {
                0.0
            };
            Some(ContributionDay {
                date: current_date,
                tokens: usage.tokens.total(),
                cost: usage.cost,
                intensity,
            })
        } else {
            Some(ContributionDay {
                date: current_date,
                tokens: 0,
                cost: 0.0,
                intensity: 0.0,
            })
        };

        current_week.push(day);

        if current_date.weekday() == chrono::Weekday::Sat || current_date == end_date {
            weeks.push(current_week);
            current_week = Vec::new();
        }

        current_date += chrono::Duration::days(1);
    }

    GraphData { weeks }
}

pub fn aggregate_monthly_from_daily(daily: &[DailyUsage]) -> Vec<MonthlyUsage> {
    let mut monthly_map: HashMap<String, MonthlyUsage> = HashMap::new();

    for day in daily {
        let month = day.date.format("%Y-%m").to_string();
        let entry = monthly_map
            .entry(month.clone())
            .or_insert_with(|| MonthlyUsage {
                month,
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                message_count: 0,
                turn_count: 0,
            });

        entry.tokens.merge(&day.tokens);
        entry.cost += day.cost;
        entry.message_count = entry.message_count.saturating_add(day.message_count);
        entry.turn_count = entry.turn_count.saturating_add(day.turn_count);
    }

    let mut monthly: Vec<MonthlyUsage> = monthly_map.into_values().collect();
    monthly.sort_by(|a, b| b.month.cmp(&a.month));
    monthly
}

pub(super) fn calculate_streaks_for_today(daily: &[DailyUsage], today: NaiveDate) -> (u32, u32) {
    if daily.is_empty() {
        return (0, 0);
    }

    let dates: HashSet<NaiveDate> = daily.iter().map(|d| d.date).collect();

    let mut current_streak = 0u32;
    let mut check_date = today;

    while dates.contains(&check_date) {
        current_streak += 1;
        check_date -= chrono::Duration::days(1);
    }

    if current_streak == 0 {
        let yesterday = today - chrono::Duration::days(1);
        check_date = yesterday;
        while dates.contains(&check_date) {
            current_streak += 1;
            check_date -= chrono::Duration::days(1);
        }
    }

    let mut longest_streak = 0u32;
    let mut sorted_dates: Vec<NaiveDate> = dates.into_iter().collect();
    sorted_dates.sort();

    let mut streak = 0u32;
    let mut prev_date: Option<NaiveDate> = None;

    for date in sorted_dates {
        if let Some(prev) = prev_date {
            if date == prev + chrono::Duration::days(1) {
                streak += 1;
            } else {
                longest_streak = longest_streak.max(streak);
                streak = 1;
            }
        } else {
            streak = 1;
        }
        prev_date = Some(date);
    }
    longest_streak = longest_streak.max(streak);

    (current_streak, longest_streak)
}

/// Time-of-day period bucket for profile view
#[derive(Debug, Clone)]
pub struct PeriodBucket {
    pub label: &'static str,
    pub hour_range: &'static str,
    pub total_tokens: u64,
}

/// Weekday bucket for profile view
#[derive(Debug, Clone)]
pub struct WeekdayBucket {
    pub day: &'static str,
    pub total_tokens: u64,
}

/// Aggregate hourly data into time-of-day periods
pub fn aggregate_by_period(hourly: &[HourlyUsage]) -> Vec<PeriodBucket> {
    let periods: [(&str, &str, Vec<usize>); 4] = [
        ("Morning", "05:00-11:59", (5..=11).collect()),
        ("Daytime", "12:00-16:59", (12..=16).collect()),
        ("Evening", "17:00-21:59", (17..=21).collect()),
        ("Night", "22:00-04:59", vec![22, 23, 0, 1, 2, 3, 4]),
    ];

    periods
        .iter()
        .map(|(label, hour_range, hours)| {
            let mut total_tokens = 0u64;

            for entry in hourly {
                let hour = entry.datetime.hour() as usize;
                if hours.contains(&hour) {
                    total_tokens = total_tokens.saturating_add(entry.tokens.total());
                }
            }

            PeriodBucket {
                label,
                hour_range,
                total_tokens,
            }
        })
        .collect()
}

/// Aggregate hourly data by weekday
pub fn aggregate_by_weekday(hourly: &[HourlyUsage]) -> Vec<WeekdayBucket> {
    use chrono::Datelike;

    let weekdays = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    let mut buckets: Vec<u64> = vec![0; 7];

    for entry in hourly {
        let weekday = entry.datetime.weekday().num_days_from_monday() as usize;
        buckets[weekday] = buckets[weekday].saturating_add(entry.tokens.total());
    }

    weekdays
        .iter()
        .enumerate()
        .map(|(i, day)| WeekdayBucket {
            day,
            total_tokens: buckets[i],
        })
        .collect()
}

/// Find peak hour across all hourly data
pub fn find_peak_hour(hourly: &[HourlyUsage]) -> Option<(u32, u64, f64)> {
    use std::collections::HashMap;

    let mut hour_totals: HashMap<u32, (u64, f64)> = HashMap::new();

    for entry in hourly {
        let hour = entry.datetime.hour();
        let entry_totals = hour_totals.entry(hour).or_insert((0, 0.0));
        entry_totals.0 = entry_totals.0.saturating_add(entry.tokens.total());
        entry_totals.1 += entry.cost;
    }

    // HashMap iteration order is random, so a tokens-only max can pick a
    // different tied hour on each call. Break ties by the earliest hour so
    // Stats and Hourly Profile agree.
    hour_totals
        .into_iter()
        .max_by(|(hour_a, (tokens_a, _)), (hour_b, (tokens_b, _))| {
            tokens_a.cmp(tokens_b).then(hour_b.cmp(hour_a))
        })
        .map(|(hour, (tokens, cost))| (hour, tokens, cost))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::env;
    use std::fs;
    use tempfile::TempDir;
    use tokio::runtime::{Handle, Runtime};
    use tokscale_core::parse_local_unified_messages_with_pricing;
    use tokscale_core::pricing::{ModelPricing, PricingService};
    use tokscale_core::TokenBreakdown as CoreTokenBreakdown;

    #[test]
    fn accumulate_session_entry_normalizes_and_deduplicates_agents() {
        let mut entry = SessionUsage::new("opencode", "sess-test");
        let mut msg = UnifiedMessage {
            client: "opencode".to_string().into(),
            model_id: "test-model".to_string().into(),
            provider_id: "test-provider".to_string().into(),
            session_id: "sess-test".to_string().into(),
            workspace_key: Some("/path/to/project".to_string().into()),
            workspace_label: Some("project".to_string().into()),
            timestamp: 1_700_000_000,
            date: "2023-11-14".to_string().into(),
            tokens: tokscale_core::TokenBreakdown::default(),
            cost: 0.0,
            cost_source: tokscale_core::sessions::CostSource::default(),
            service_tier: None,
            duration_ms: None,
            message_count: 1,
            agent: Some("hephaestus".to_string().into()),
            dedup_key: None,
            session_title: None,
            parent_session_id: None,
            is_turn_start: false,
            model_attribution_conflicted: false,
            billing_identity: tokscale_core::sessions::BillingIdentity::Unknown,
            pricing_model_id: None,
            estimate_status: tokscale_core::sessions::EstimateStatus::Unpriced,
            copilot_context: None,
            copilot_request: None,
            claude_entry_uuid: Default::default(),
            codex_response_id: None,
            grok_snapshot_updated_at: None,
            gemini_stats_aggregate: false,
            cache_hit_rate_incomplete: false,
            machine_label: None,
        };

        accumulate_session_entry(
            &mut entry,
            &msg,
            0.0,
            "test-model",
            "test-model",
            true,
            None,
        );
        assert_eq!(entry.agents, vec!["Hephaestus".to_string()]);

        // Duplicate with variant formatting doesn't add duplicate
        msg.agent = Some(" Hephaestus ".to_string().into());
        accumulate_session_entry(
            &mut entry,
            &msg,
            0.0,
            "test-model",
            "test-model",
            true,
            None,
        );
        assert_eq!(entry.agents, vec!["Hephaestus".to_string()]);
    }

    #[test]
    fn find_peak_hour_breaks_token_ties_by_earliest_hour() {
        let date = NaiveDate::from_ymd_opt(2026, 5, 29).unwrap();
        let hour = |h: u32, tokens: u64| HourlyUsage {
            datetime: date.and_hms_opt(h, 0, 0).unwrap(),
            tokens: TokenBreakdown {
                input: tokens,
                ..TokenBreakdown::default()
            },
            cost: 1.0,
            clients: BTreeSet::new(),
            models: BTreeMap::new(),
            client_model_tokens: BTreeMap::new(),
            source_breakdown: BTreeMap::new(),
            message_count: 1,
            turn_count: 1,
        };

        let early_first = vec![hour(3, 50), hour(18, 50), hour(9, 10)];
        let late_first = vec![hour(18, 50), hour(3, 50), hour(9, 10)];
        assert_eq!(find_peak_hour(&early_first).map(|peak| peak.0), Some(3));
        assert_eq!(find_peak_hour(&late_first).map(|peak| peak.0), Some(3));
        assert_eq!(
            find_peak_hour(&[hour(18, 50), hour(3, 80)]).map(|peak| peak.0),
            Some(3)
        );
    }

    #[test]
    fn desktop_undated_balances_appear_in_models_but_not_calendar() {
        let mut message = UnifiedMessage::new(
            "claude",
            "claude-future",
            "anthropic",
            "s",
            0,
            CoreTokenBreakdown {
                input: 100,
                ..Default::default()
            },
            0.0,
        );
        message.date = tokscale_core::claude_desktop::UNKNOWN_DATE.into();
        message.message_count = 0;
        let loader = DataLoader::new(None).with_minutely_enabled(true);
        let data = loader
            .aggregate_messages(vec![message], &GroupBy::Model)
            .unwrap();
        assert_eq!(data.total_tokens, 100);
        assert_eq!(data.undated_tokens, 100);
        assert_eq!(data.models.len(), 1);
        assert!(data.daily.is_empty());
        assert!(data.hourly.is_empty());
        assert!(data.minutely.is_empty());
        assert!(data.monthly.is_empty());
    }

    #[test]
    fn positive_unified_token_total_saturates_instead_of_overflowing() {
        // tokscale-core clamps corrupt per-field token buckets to i64::MAX; a
        // plain `+` fold over two clamped buckets would panic in debug builds.
        let tokens = CoreTokenBreakdown {
            input: i64::MAX,
            output: 0,
            cache_read: i64::MAX,
            cache_write: -5,
            cache_write_1h: 0,
            reasoning: 0,
        };
        assert_eq!(positive_unified_token_total(&tokens), i64::MAX);
    }

    fn test_pricing_service() -> PricingService {
        let mut litellm = HashMap::new();
        litellm.insert(
            "claude-sonnet-4".into(),
            ModelPricing {
                input_cost_per_token: Some(0.00001),
                output_cost_per_token: Some(0.00002),
                cache_read_input_token_cost: Some(0.000003),
                ..Default::default()
            },
        );
        litellm.insert(
            "claude-haiku-4".into(),
            ModelPricing {
                input_cost_per_token: Some(0.000004),
                output_cost_per_token: Some(0.000006),
                cache_read_input_token_cost: Some(0.000001),
                ..Default::default()
            },
        );
        litellm.insert(
            "accounts/fireworks/models/deepseek-v3-0324".into(),
            ModelPricing {
                input_cost_per_token: Some(0.01),
                output_cost_per_token: Some(0.03),
                ..Default::default()
            },
        );

        PricingService::new(litellm, HashMap::new())
    }

    fn load_with_pricing(
        loader: &DataLoader,
        enabled_clients: &[ClientId],
        group_by: &GroupBy,
        include_synthetic: bool,
        pricing: Option<&PricingService>,
    ) -> Result<UsageData> {
        let home = crate::paths::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not find home directory"))?
            .to_string_lossy()
            .to_string();

        let mut sources: Vec<String> = enabled_clients
            .iter()
            .map(|client| client.as_str().to_string())
            .collect();
        if include_synthetic {
            sources.push("synthetic".to_string());
        }

        let opts = LocalParseOptions {
            home_dir: Some(home),
            use_env_roots: true,
            clients: Some(sources),
            since: loader.since.clone(),
            until: loader.until.clone(),
            year: loader.year.clone(),
            scanner_settings: data_loader_scanner_settings(),
        };

        let messages = if Handle::try_current().is_ok() {
            std::thread::scope(|s| {
                s.spawn(|| {
                    let rt = Runtime::new().map_err(|e| e.to_string())?;
                    rt.block_on(parse_local_unified_messages_with_pricing(opts, pricing))
                })
                .join()
                .unwrap_or_else(|_| Err("data loader thread panicked".to_string()))
            })
        } else {
            Runtime::new()?.block_on(parse_local_unified_messages_with_pricing(opts, pricing))
        }
        .map_err(anyhow::Error::msg)?;

        loader.aggregate_messages(messages, group_by)
    }

    fn expected_message_cost(
        pricing: &PricingService,
        model_id: &str,
        provider_id: &str,
        tokens: CoreTokenBreakdown,
    ) -> f64 {
        pricing.calculate_cost_with_provider(model_id, Some(provider_id), &tokens)
    }

    fn assert_cost_matches(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected cost {expected}, got {actual}"
        );
    }

    fn make_workspace_message(
        client: &str,
        model_id: &str,
        provider_id: &str,
        session_id: &str,
        cost: f64,
        workspace_key: Option<&str>,
        workspace_label: Option<&str>,
    ) -> UnifiedMessage {
        let mut msg = UnifiedMessage::new(
            client,
            model_id,
            provider_id,
            session_id,
            1_735_689_600_000,
            tokscale_core::TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            cost,
        );
        msg.set_workspace(
            workspace_key.map(str::to_string),
            workspace_label.map(str::to_string),
        );
        msg
    }

    #[test]
    fn test_client_all() {
        let clients = ClientId::ALL;
        assert_eq!(clients.len(), ClientId::COUNT);
        assert_eq!(clients[0], ClientId::OpenCode);
        assert_eq!(clients[1], ClientId::Claude);
        assert_eq!(clients[2], ClientId::Codex);
        assert_eq!(clients[3], ClientId::Cursor);
        assert_eq!(clients[4], ClientId::Gemini);
        assert_eq!(clients[5], ClientId::Amp);
        assert_eq!(clients[6], ClientId::Droid);
        assert_eq!(clients[7], ClientId::OpenClaw);
        assert_eq!(clients[8], ClientId::Pi);
        assert_eq!(clients[9], ClientId::Kimi);
        assert_eq!(clients[10], ClientId::Qwen);
        assert_eq!(clients[11], ClientId::RooCode);
        assert_eq!(clients[12], ClientId::KiloCode);
        assert_eq!(clients[13], ClientId::Mux);
        assert_eq!(clients[14], ClientId::Kilo);
        assert_eq!(clients[15], ClientId::Crush);
        assert_eq!(clients[16], ClientId::Hermes);
        assert_eq!(clients[17], ClientId::Copilot);
        assert_eq!(clients[18], ClientId::Goose);
        assert_eq!(clients[19], ClientId::Codebuff);
        assert_eq!(clients[20], ClientId::Antigravity);
        assert_eq!(clients[21], ClientId::Zed);
        assert_eq!(clients[22], ClientId::Kiro);
        assert_eq!(clients[23], ClientId::Trae);
        assert_eq!(clients[24], ClientId::Warp);
        assert_eq!(clients[25], ClientId::Cline);
        assert_eq!(clients[26], ClientId::Gjc);
        assert_eq!(clients[27], ClientId::Grok);
        assert_eq!(clients[28], ClientId::Jcode);
        assert_eq!(clients[29], ClientId::CommandCode);
        assert_eq!(clients[30], ClientId::MiMoCode);
        assert_eq!(clients[31], ClientId::AntigravityCli);
        assert_eq!(clients[32], ClientId::Junie);
        assert_eq!(clients[33], ClientId::Zcode);
        assert_eq!(clients[34], ClientId::OpenCodeReview);
        assert_eq!(clients[35], ClientId::CodeBuddy);
        assert_eq!(clients[36], ClientId::WorkBuddy);
        assert_eq!(clients[37], ClientId::DevinCli);
        assert_eq!(clients[38], ClientId::DevinDesktop);
        assert_eq!(clients[39], ClientId::Senpi);
        assert_eq!(clients[40], ClientId::Augment);
        assert_eq!(clients[41], ClientId::Kimchi);
        assert_eq!(clients[42], ClientId::Reasonix);
        assert_eq!(clients[43], ClientId::PrimeAgent);
        assert_eq!(clients[44], ClientId::Freebuff);
        assert_eq!(clients[45], ClientId::CherryStudio);
        assert_eq!(clients[46], ClientId::Dsh);
        assert_eq!(clients[47], ClientId::Mcode);
        assert_eq!(clients[48], ClientId::Fx);
        assert_eq!(clients[49], ClientId::Omp);
        assert_eq!(clients[50], ClientId::LmStudio);
        assert_eq!(clients[51], ClientId::Unsloth);
        assert_eq!(clients[52], ClientId::Hindsight);
        assert_eq!(clients[53], ClientId::MiMoDesktop);
        assert_eq!(clients[54], ClientId::Muse);
        assert_eq!(clients[55], ClientId::AntigravityExtension);
        assert_eq!(clients[56], ClientId::Aside);
        assert_eq!(clients[57], ClientId::Vibe);
        assert_eq!(clients[58], ClientId::Proma);
        assert_eq!(clients[59], ClientId::Bb);
        assert_eq!(clients[60], ClientId::Qoder);
        assert_eq!(clients[61], ClientId::Capy);
        assert_eq!(clients[62], ClientId::Raven);
        assert_eq!(clients[63], ClientId::Empryo);
        assert_eq!(clients[64], ClientId::DevinCloud);
        assert_eq!(clients[65], ClientId::FactoryCloud);
        assert_eq!(clients[66], ClientId::Sable);
    }

    #[test]
    fn test_client_display_names_match_canonical_registry() {
        let expected = [
            "OpenCode",
            "Claude Code",
            "Codex CLI",
            "Cursor IDE",
            "Gemini CLI",
            "Amp",
            "Droid",
            "OpenClaw",
            "Pi",
            "Kimi CLI",
            "Qwen CLI",
            "Roo Code",
            "Kilo Code",
            "Mux",
            "Kilo CLI",
            "Crush",
            "Hermes Agent",
            "Copilot CLI",
            "Goose",
            "Codebuff",
            "Antigravity",
            "Zed Agent",
            "Kiro",
            "Trae",
            "Warp",
            "Cline",
            "Gajae-Code",
            "Grok Build",
            "Jcode",
            "Command Code",
            "MiMo Code",
            "Antigravity CLI",
            "Junie",
            "ZCode",
            "OpenCodeReview",
            "CodeBuddy",
            "WorkBuddy",
            "Devin CLI",
            "Devin Desktop",
            "Senpi (OmO Native)",
            "Augment Code",
            "Kimchi",
            "Reasonix",
            "Prime Agent",
            "Freebuff",
            "Cherry Studio",
            "DeepSeek Harness",
            "MiniMax Code",
            "Fx",
            "Oh My Pi",
            "LM Studio",
            "Unsloth",
            "Hindsight",
            "Xiaomi MiMo AI",
            "Muse Code",
            "Antigravity IDE Extension",
            "Aside",
            "Mistral Vibe",
            "Proma",
            "BB",
            "Qoder",
            "Capy",
            "Raven",
            "Empryo",
            "Devin Cloud",
            "Factory Cloud",
            "Sable",
        ];

        assert_eq!(expected.len(), ClientId::COUNT);
        for (client, expected_name) in ClientId::iter().zip(expected) {
            assert_eq!(crate::tui::client_ui::display_name(client), expected_name);
        }
    }

    #[test]
    fn test_client_key() {
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::OpenCode), '1');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Claude), '2');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Codex), '3');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Copilot), 'c');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Cursor), '4');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Gemini), '5');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Amp), '6');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Droid), '7');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::OpenClaw), '8');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Pi), '9');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Kimi), '0');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Qwen), 'w');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::RooCode), 'r');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::KiloCode), 'k');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Mux), 'x');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Kilo), 'l');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Crush), 'h');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Hermes), 'e');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Codebuff), 'b');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Antigravity), 'a');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Zed), 'z');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Kiro), 'i');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Trae), 'y');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Cline), 'n');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Gjc), 'g');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Grok), 'u');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Jcode), 'j');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::AntigravityCli), 'f');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Junie), 'p');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::CodeBuddy), 'C');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::WorkBuddy), 'B');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Augment), 'A');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Kimchi), 'K');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::PrimeAgent), 'P');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Mcode), 'M');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Fx), 'X');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Omp), 'Y');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::LmStudio), 'L');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Unsloth), 'U');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Hindsight), 'H');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::MiMoDesktop), 'W');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Muse), 'N');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Aside), 'V');
        assert_eq!(
            crate::tui::client_ui::hotkey(ClientId::AntigravityExtension),
            'I'
        );
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Vibe), 'T');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Proma), 'J');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Bb), 'Z');
        assert_eq!(crate::tui::client_ui::hotkey(ClientId::Qoder), 'Q');
    }

    #[test]
    fn test_client_from_key() {
        assert_eq!(
            crate::tui::client_ui::from_hotkey('V'),
            Some(ClientId::Aside)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('1'),
            Some(ClientId::OpenCode)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('2'),
            Some(ClientId::Claude)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('3'),
            Some(ClientId::Codex)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('c'),
            Some(ClientId::Copilot)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('4'),
            Some(ClientId::Cursor)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('5'),
            Some(ClientId::Gemini)
        );
        assert_eq!(crate::tui::client_ui::from_hotkey('6'), Some(ClientId::Amp));
        assert_eq!(
            crate::tui::client_ui::from_hotkey('7'),
            Some(ClientId::Droid)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('8'),
            Some(ClientId::OpenClaw)
        );
        assert_eq!(crate::tui::client_ui::from_hotkey('9'), Some(ClientId::Pi));
        assert_eq!(
            crate::tui::client_ui::from_hotkey('0'),
            Some(ClientId::Kimi)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('w'),
            Some(ClientId::Qwen)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('r'),
            Some(ClientId::RooCode)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('k'),
            Some(ClientId::KiloCode)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('l'),
            Some(ClientId::Kilo)
        );
        assert_eq!(crate::tui::client_ui::from_hotkey('x'), Some(ClientId::Mux));
        assert_eq!(
            crate::tui::client_ui::from_hotkey('h'),
            Some(ClientId::Crush)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('e'),
            Some(ClientId::Hermes)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('b'),
            Some(ClientId::Codebuff)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('a'),
            Some(ClientId::Antigravity)
        );
        assert_eq!(crate::tui::client_ui::from_hotkey('z'), Some(ClientId::Zed));
        assert_eq!(
            crate::tui::client_ui::from_hotkey('i'),
            Some(ClientId::Kiro)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('y'),
            Some(ClientId::Trae)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('u'),
            Some(ClientId::Grok)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('j'),
            Some(ClientId::Jcode)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('f'),
            Some(ClientId::AntigravityCli)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('p'),
            Some(ClientId::Junie)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('C'),
            Some(ClientId::CodeBuddy)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('B'),
            Some(ClientId::WorkBuddy)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('A'),
            Some(ClientId::Augment)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('K'),
            Some(ClientId::Kimchi)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('P'),
            Some(ClientId::PrimeAgent)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('T'),
            Some(ClientId::Vibe)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('J'),
            Some(ClientId::Proma)
        );
        assert_eq!(crate::tui::client_ui::from_hotkey('Z'), Some(ClientId::Bb));
        assert_eq!(
            crate::tui::client_ui::from_hotkey('Q'),
            Some(ClientId::Qoder)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('!'),
            Some(ClientId::Capy)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('"'),
            Some(ClientId::Empryo)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('#'),
            Some(ClientId::DevinCloud)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('$'),
            Some(ClientId::FactoryCloud)
        );
        assert_eq!(
            crate::tui::client_ui::from_hotkey('%'),
            Some(ClientId::Sable)
        );
    }

    #[test]
    fn test_token_breakdown_total() {
        let breakdown = TokenBreakdown {
            input: 100,
            output: 200,
            cache_read: 50,
            cache_write: 25,
            reasoning: 10,
            cache_hit_rate_incomplete: false,
        };
        assert_eq!(breakdown.total(), 385);
    }

    #[test]
    fn test_token_breakdown_total_with_overflow() {
        let breakdown = TokenBreakdown {
            input: u64::MAX,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
            cache_hit_rate_incomplete: false,
        };
        // saturating_add should prevent overflow
        assert_eq!(breakdown.total(), u64::MAX);
    }

    #[test]
    fn test_token_breakdown_default() {
        let breakdown = TokenBreakdown::default();
        assert_eq!(breakdown.input, 0);
        assert_eq!(breakdown.output, 0);
        assert_eq!(breakdown.cache_read, 0);
        assert_eq!(breakdown.cache_write, 0);
        assert_eq!(breakdown.reasoning, 0);
        assert_eq!(breakdown.total(), 0);
    }

    #[test]
    fn test_data_loader_new() {
        let loader = DataLoader::new(None);
        assert!(loader._sessions_path.is_none());
        assert!(loader.since.is_none());
        assert!(loader.until.is_none());
        assert!(loader.year.is_none());
    }

    #[test]
    fn test_data_loader_scanner_settings_is_hermetic_under_cfg_test() {
        // Regression guard: the `#[cfg(test)]` branch of
        // `data_loader_scanner_settings` must not read
        // `~/.config/tokscale/settings.json`. Otherwise every DataLoader
        // unit test becomes machine-dependent as soon as a developer
        // pins extra OpenCode dbs in their real settings.json.
        //
        // This test cannot sandbox HOME (many of the sibling tests in
        // this module would race against each other if it did), so
        // instead it asserts the cfg(test) helper returns a default
        // ScannerSettings regardless of what the real settings file
        // contains on the developer's machine.
        let settings = super::data_loader_scanner_settings();
        assert!(
            settings.opencode_db_paths.is_empty(),
            "under #[cfg(test)] data_loader_scanner_settings must return \
             ScannerSettings::default() so unit tests stay hermetic, but \
             got {:?}",
            settings.opencode_db_paths
        );
    }

    #[test]
    fn test_data_loader_with_filters() {
        let loader = DataLoader::with_filters(
            Some(PathBuf::from("/tmp/sessions")),
            Some("2024-01-01".to_string()),
            Some("2024-12-31".to_string()),
            Some("2024".to_string()),
        );

        assert_eq!(loader._sessions_path, Some(PathBuf::from("/tmp/sessions")));
        assert_eq!(loader.since, Some("2024-01-01".to_string()));
        assert_eq!(loader.until, Some("2024-12-31".to_string()));
        assert_eq!(loader.year, Some("2024".to_string()));
    }

    #[test]
    fn test_parse_date() {
        assert_eq!(
            parse_date("2024-01-15"),
            Some(NaiveDate::from_ymd_opt(2024, 1, 15).unwrap())
        );
        assert_eq!(
            parse_date("2024-12-31"),
            Some(NaiveDate::from_ymd_opt(2024, 12, 31).unwrap())
        );
        assert_eq!(parse_date("invalid"), None);
        assert_eq!(parse_date("2024-13-01"), None);
        assert_eq!(parse_date(""), None);
    }

    #[test]
    fn test_build_contribution_graph_uses_provided_today() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
        let graph = build_contribution_graph_for_today(&[], today);
        let dates: Vec<_> = graph
            .weeks
            .iter()
            .flatten()
            .flatten()
            .map(|day| day.date)
            .collect();
        assert_eq!(dates.len(), 364);
        assert_eq!(dates[0], today - chrono::Duration::days(363));
        assert_eq!(dates.last(), Some(&today));
        for week in &graph.weeks {
            for (weekday, day) in week.iter().enumerate() {
                if let Some(day) = day {
                    assert_eq!(day.date.weekday().num_days_from_sunday() as usize, weekday);
                }
            }
        }

        let daily = vec![DailyUsage {
            date: NaiveDate::from_ymd_opt(2026, 3, 2).unwrap(),
            tokens: TokenBreakdown::default(),
            cost: 0.0,
            source_breakdown: BTreeMap::new(),
            message_count: 0,
            turn_count: 0,
        }];
        let graph = build_contribution_graph_for_today(&daily, today);
        let last_day = graph
            .weeks
            .last()
            .and_then(|week| week.last())
            .and_then(|day| day.as_ref())
            .map(|day| day.date);
        assert_eq!(last_day, Some(today));
    }

    #[test]
    fn test_aggregate_messages_builds_agent_usage() {
        let loader = DataLoader::new(None);
        let messages = vec![
            UnifiedMessage::new_with_agent(
                "opencode",
                "claude-sonnet-4",
                "anthropic",
                "session-1",
                1_735_689_600_000,
                tokscale_core::TokenBreakdown {
                    input: 10,
                    output: 5,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                1.25,
                Some("builder"),
            ),
            UnifiedMessage::new_with_agent(
                "roocode",
                "claude-sonnet-4",
                "anthropic",
                "session-2",
                1_735_689_700_000,
                tokscale_core::TokenBreakdown {
                    input: 20,
                    output: 10,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                2.75,
                Some("builder"),
            ),
        ];

        let usage = loader
            .aggregate_messages(messages, &GroupBy::Model)
            .unwrap();

        assert_eq!(usage.agents.len(), 1);
        assert_eq!(usage.agents[0].agent, "Builder");
        assert_eq!(usage.agents[0].clients, "opencode, roocode");
        assert_eq!(usage.agents[0].message_count, 2);
        assert!((usage.agents[0].cost - 4.0).abs() < f64::EPSILON);
        assert_eq!(usage.agents[0].tokens.total(), 45);
    }

    #[test]
    fn incomplete_cache_metrics_propagate_to_mixed_usage_rows() {
        use crate::tui::settings::CacheMetric;
        use crate::ui_glyphs::Glyphs;

        let message = |input, cache_read, incomplete| {
            let mut message = make_workspace_message(
                "copilot",
                "model",
                "github",
                "session",
                1.0,
                Some("/workspace"),
                Some("workspace"),
            );
            message.tokens.input = input;
            message.tokens.cache_read = cache_read;
            message.cache_hit_rate_incomplete = incomplete;
            message
        };
        let complete = message(100, 0, false);
        let incomplete = message(0, 50, true);
        let loader = DataLoader::new(None)
            .with_minutely_enabled(true)
            .with_projects_enabled(true);
        let glyphs = Glyphs::ascii_safe();
        let known = loader
            .aggregate_messages(vec![complete.clone()], &GroupBy::Model)
            .unwrap();
        assert_eq!(
            CacheMetric::HitRate.format(&known.models[0].tokens, glyphs),
            "0.00%"
        );

        let data = loader
            .aggregate_messages(vec![incomplete, complete], &GroupBy::Model)
            .unwrap();
        for tokens in [
            &data.models[0].tokens,
            &data.daily[0].tokens,
            &data.daily[0].source_breakdown["copilot"].tokens,
            &data.hourly[0].tokens,
            &data.minutely[0].tokens,
            &data.monthly[0].tokens,
            &data.projects[0].tokens,
            &data.sessions[0].tokens,
            &data.sessions_rolled[0].tokens,
        ] {
            assert_eq!(CacheMetric::HitRate.format(tokens, glyphs), "-");
            assert_eq!(CacheMetric::Multiplier.format(tokens, glyphs), "0.5x");
        }
    }

    #[test]
    fn total_tokens_saturates_across_corrupt_model_buckets() {
        let loader = DataLoader::new(None);
        // Three distinct models each carrying i64::MAX input tokens: no
        // single model bucket overflows (TokenBreakdown::total saturates
        // internally), but summing three of them plainly overflows u64.
        let messages: Vec<UnifiedMessage> = (0..3)
            .map(|i| {
                UnifiedMessage::new(
                    "claude",
                    format!("model-{i}"),
                    "anthropic",
                    format!("session-{i}"),
                    1_735_689_600_000,
                    tokscale_core::TokenBreakdown {
                        input: i64::MAX,
                        output: 0,
                        cache_read: 0,
                        cache_write: 0,
                        cache_write_1h: 0,
                        reasoning: 0,
                    },
                    0.0,
                )
            })
            .collect();

        let usage = loader
            .aggregate_messages(messages, &GroupBy::Model)
            .unwrap();

        assert_eq!(usage.models.len(), 3);
        assert_eq!(usage.total_tokens, u64::MAX);
    }

    #[test]
    fn test_aggregate_messages_groups_by_workspace_and_model() {
        let loader = DataLoader::new(None);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        1.25,
                        Some("/repo-a"),
                        Some("repo-a"),
                    ),
                    make_workspace_message(
                        "qwen",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-2",
                        2.75,
                        Some("/repo-a"),
                        Some("repo-a"),
                    ),
                ],
                &GroupBy::WorkspaceModel,
            )
            .unwrap();

        assert_eq!(usage.models.len(), 1);
        assert_eq!(usage.models[0].workspace_key.as_deref(), Some("/repo-a"));
        assert_eq!(usage.models[0].workspace_label.as_deref(), Some("repo-a"));
        assert_eq!(usage.models[0].model, "claude-sonnet-4-5");
        assert_eq!(usage.models[0].client, "claude, qwen");
        assert_eq!(usage.models[0].session_count, 2);
        assert_eq!(usage.models[0].cost, 4.0);
    }

    #[test]
    fn test_aggregate_messages_machine_model_splits_rows_by_machine() {
        let labeled = |client: &str, session: &str, machine: &str, cost: f64| {
            let mut msg = make_workspace_message(
                client,
                "claude-sonnet-4-5-20250929",
                "anthropic",
                session,
                cost,
                None,
                None,
            );
            msg.machine_label = Some(machine.to_string().into());
            msg
        };
        let loader = DataLoader::new(None);
        let usage = loader
            .aggregate_messages(
                vec![
                    labeled("claude", "session-1", "local", 1.0),
                    labeled("qwen", "session-2", "local", 2.0),
                    labeled("claude", "session-3", "steven", 4.0),
                ],
                &GroupBy::MachineModel,
            )
            .unwrap();

        let mut models = usage.models;
        models.sort_by(|a, b| a.machine.cmp(&b.machine));
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].machine.as_deref(), Some("local"));
        assert_eq!(models[0].client, "claude, qwen");
        assert_eq!(models[0].cost, 3.0);
        assert_eq!(models[1].machine.as_deref(), Some("steven"));
        assert_eq!(models[1].cost, 4.0);
        assert_ne!(models[0].group_key, models[1].group_key);
        assert_eq!(models[0].workspace_label, None);
    }

    /// Two messages in the same hour from two machines, one of them unlabeled.
    fn two_machine_messages() -> Vec<UnifiedMessage> {
        let local = make_workspace_message(
            "claude",
            "claude-sonnet-4-5-20250929",
            "anthropic",
            "session-1",
            1.0,
            None,
            None,
        );
        let mut steven = make_workspace_message(
            "pi",
            "claude-sonnet-4-5-20250929",
            "anthropic",
            "session-2",
            2.0,
            None,
            None,
        );
        steven.machine_label = Some("steven".to_string().into());
        vec![local, steven]
    }

    #[test]
    fn stats_window_limits_options_totals_sessions_streaks_and_peak_hour() {
        use crate::tui::stats::StatsState;
        use chrono::TimeZone;

        let end = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let window = StatsWindow { end };
        let make = |offset: i64, hour, client, model, id, input| {
            let date = end - chrono::Duration::days(offset);
            let mut m = make_workspace_message(client, model, "test", id, input as f64, None, None);
            m.date = date.to_string().into();
            m.timestamp = Local
                .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                .earliest()
                .unwrap()
                .timestamp_millis();
            m.tokens.input = input;
            m.tokens.output = 0;
            m
        };
        let messages = vec![
            make(364, 2, "pi", "old", "shared", 1_000),
            make(364, 2, "codex", "inside", "outside-only", 2_000),
            make(363, 3, "pi", "inside", "shared", 10),
            make(362, 3, "pi", "inside", "shared", 20),
            make(0, 4, "claude", "today", "shared", 5),
            make(-1, 1, "codex", "future", "future-only", 3_000),
        ];
        let usage = DataLoader::new(None)
            .aggregate_messages_in_window(messages, &GroupBy::ClientProviderModel, window)
            .unwrap();
        let mut stats = StatsState::default();
        assert_eq!(
            stats.harness_options(&usage),
            ["pi".into(), "claude".into()].into()
        );
        assert_eq!(stats.model_options(&usage), ["inside", "today"]);
        let scope = stats.scope(&usage);
        assert_eq!(scope.tokens.total(), 35);
        assert_eq!(scope.cost, 35.0);
        assert_eq!(scope.active_days, 3);
        assert_eq!(scope.max_tokens, 20);
        assert_eq!(scope.max_cost, 20.0);
        assert_eq!(
            scope.favorite_model.as_ref().unwrap().display_name,
            "inside"
        );
        assert_eq!(scope.streaks, (1, 2));
        assert_eq!(scope.sessions, Some(2));
        assert_eq!(scope.peak_hour, Some(3));
        assert_eq!(usage.total_tokens, 6035);
        stats
            .selection
            .borrow_mut()
            .filters
            .models
            .insert("inside".into());
        assert_eq!(stats.scope(&usage).sessions, Some(1));
        assert_eq!(stats.scope(&usage).peak_hour, Some(3));
        stats.selection.borrow_mut().filters.models = ["old".into()].into();
        let scope = stats.scope(&usage);
        assert_eq!(scope.tokens.total(), 0);
        assert_eq!(scope.sessions, Some(0));
        assert!(scope.favorite_model.is_none());
        assert_eq!(scope.peak_hour, None);
    }

    #[test]
    fn stats_keeps_harness_and_model_under_each_grouping() {
        let loader = DataLoader::new(None);
        for group_by in [
            GroupBy::Model,
            GroupBy::MachineModel,
            GroupBy::WorkspaceModel,
            GroupBy::ClientProviderModel,
        ] {
            let usage = loader
                .aggregate_messages_in_window(
                    two_machine_messages(),
                    &group_by,
                    StatsWindow {
                        end: NaiveDate::from_ymd_opt(2025, 1, 2).unwrap(),
                    },
                )
                .unwrap();
            assert_eq!(
                usage.hourly[0].client_model_tokens["claude"]["claude-sonnet-4-5"],
                15
            );
            assert_eq!(
                usage.hourly[0].client_model_tokens["pi"]["claude-sonnet-4-5"],
                15
            );
            let stats = &usage.stats_days()[0];
            assert_eq!(
                stats
                    .source_breakdown
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["claude", "pi"]
            );
            assert_eq!(
                stats.source_breakdown["claude"].models["claude-sonnet-4-5"].cost,
                1.0
            );
            assert_eq!(
                stats.source_breakdown["pi"].models["claude-sonnet-4-5"].cost,
                2.0
            );
        }
    }

    #[test]
    fn test_period_breakdowns_list_machines_for_machine_model() {
        let loader = DataLoader::new(None).with_minutely_enabled(true);
        let usage = loader
            .aggregate_messages(two_machine_messages(), &GroupBy::MachineModel)
            .unwrap();

        assert_eq!(usage.daily.len(), 1);
        let sources: Vec<&str> = usage.daily[0]
            .source_breakdown
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(sources, vec!["local", "steven"]);
        assert_eq!(usage.daily[0].source_breakdown["local"].cost, 1.0);
        assert_eq!(usage.daily[0].source_breakdown["steven"].cost, 2.0);

        assert_eq!(usage.hourly.len(), 1);
        let hourly: Vec<&str> = usage.hourly[0].clients.iter().map(String::as_str).collect();
        assert_eq!(hourly, vec!["local", "steven"]);
        assert_eq!(usage.minutely.len(), 1);
        let minutely: Vec<&str> = usage.minutely[0]
            .clients
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(minutely, vec!["local", "steven"]);
    }

    #[test]
    fn test_period_breakdowns_list_clients_for_client_model() {
        let loader = DataLoader::new(None).with_minutely_enabled(true);
        let usage = loader
            .aggregate_messages(two_machine_messages(), &GroupBy::ClientModel)
            .unwrap();

        let sources: Vec<&str> = usage.daily[0]
            .source_breakdown
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(sources, vec!["claude", "pi"]);
        let hourly: Vec<&str> = usage.hourly[0].clients.iter().map(String::as_str).collect();
        assert_eq!(hourly, vec!["claude", "pi"]);
        let hourly = &usage.hourly[0];
        assert_eq!(hourly.source_breakdown["claude"].cost, 1.0);
        assert_eq!(hourly.source_breakdown["pi"].cost, 2.0);
        let attributed_tokens: u64 = hourly
            .source_breakdown
            .values()
            .map(|row| row.tokens.total())
            .sum();
        assert_eq!(attributed_tokens, hourly.tokens.total());
        let minutely: Vec<&str> = usage.minutely[0]
            .clients
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(minutely, vec!["claude", "pi"]);
    }

    #[test]
    fn test_aggregate_messages_tracks_speed_per_day_per_model() {
        let timed = |date: &str, session: &str, duration_ms: Option<i64>| {
            let mut msg = make_workspace_message(
                "claude",
                "claude-sonnet-4-5-20250929",
                "anthropic",
                session,
                1.0,
                None,
                None,
            );
            msg.date = date.to_string().into();
            msg.duration_ms = duration_ms;
            msg
        };
        // 15 tokens per message: 30ms on day one is 2000ms/1K, 15ms on day
        // two is 1000ms/1K. The untimed message adds tokens but no timing.
        let usage = DataLoader::new(None)
            .aggregate_messages(
                vec![
                    timed("2025-01-01", "session-1", Some(30)),
                    timed("2025-01-01", "session-2", None),
                    timed("2025-01-02", "session-3", Some(15)),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        let speed_on = |date: &str| {
            let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap();
            let day = usage.daily.iter().find(|day| day.date == date).unwrap();
            let model = day.source_breakdown["claude"]
                .models
                .values()
                .next()
                .unwrap();
            model.performance.clone()
        };

        let day_one = speed_on("2025-01-01");
        assert_eq!(day_one.ms_per_1k_tokens, Some(2000.0));
        assert_eq!(day_one.sample_count, 1);
        assert!((day_one.token_coverage - 0.5).abs() < 1e-9);
        assert_eq!(speed_on("2025-01-02").ms_per_1k_tokens, Some(1000.0));

        // The Models tab sees the same messages across both days, and its
        // per-day trend matches the Daily tab day for day.
        let model = &usage.models[0];
        assert_eq!(model.performance.timed_tokens, 30);
        assert_eq!(model.performance.total_duration_ms, 45);
        let trend: Vec<(String, Option<f64>, u64)> = model
            .daily
            .iter()
            .map(|day| {
                (
                    day.date.to_string(),
                    day.performance.ms_per_1k_tokens,
                    day.tokens.total(),
                )
            })
            .collect();
        assert_eq!(
            trend,
            [
                ("2025-01-01".to_string(), Some(2000.0), 30),
                ("2025-01-02".to_string(), Some(1000.0), 15),
            ]
        );
    }

    #[test]
    fn test_aggregate_messages_keeps_session_rows_trends_apart() {
        // Session grouping yields two Models rows with identical display
        // fields; the group key keeps their trends from merging.
        let usage = DataLoader::new(None)
            .aggregate_messages(
                vec![
                    make_workspace_message("claude", "kimi-k2", "moonshot", "s1", 1.0, None, None),
                    make_workspace_message("claude", "kimi-k2", "moonshot", "s2", 2.0, None, None),
                ],
                &GroupBy::Session,
            )
            .unwrap();

        assert_eq!(usage.models.len(), 2);
        assert_ne!(usage.models[0].group_key, usage.models[1].group_key);
        for model in &usage.models {
            assert_eq!(model.daily.len(), 1);
            assert_eq!(model.daily[0].cost, model.cost);
        }
    }

    #[test]
    fn test_aggregate_messages_projects_roll_up_by_workspace_under_any_grouping() {
        let loader = DataLoader::new(None).with_projects_enabled(true);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        1.25,
                        Some("/repo-a"),
                        Some("repo-a"),
                    ),
                    make_workspace_message(
                        "qwen",
                        "kimi-k2",
                        "moonshot",
                        "session-2",
                        2.75,
                        Some("/repo-a"),
                        Some("repo-a"),
                    ),
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-3",
                        5.0,
                        Some("/repo-b"),
                        Some("repo-b"),
                    ),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        assert_eq!(usage.projects.len(), 2);
        // Default order is cost descending.
        let first = &usage.projects[0];
        assert_eq!(first.group_key, "/repo-b");
        assert_eq!(first.label, "repo-b");
        assert_eq!(first.workspace_key.as_deref(), Some("/repo-b"));
        assert_eq!(first.cost, 5.0);
        assert_eq!(first.session_count, 1);
        assert_eq!(first.clients, vec!["claude".to_string()]);

        let second = &usage.projects[1];
        assert_eq!(second.group_key, "/repo-a");
        assert_eq!(second.cost, 4.0);
        assert_eq!(second.session_count, 2);
        // Clients and models track first-seen order across sources.
        assert_eq!(
            second.clients,
            vec!["claude".to_string(), "qwen".to_string()]
        );
        let model_names: Vec<_> = second
            .models
            .iter()
            .map(|m| m.display_name.as_str())
            .collect();
        assert_eq!(model_names, vec!["claude-sonnet-4-5", "kimi-k2"]);
        assert_eq!(second.tokens.total(), 30);
        assert_eq!(second.message_count, 2);
        assert!(second.first_active_ms > 0);
        assert_eq!(second.first_active_ms, second.last_active_ms);
    }

    #[test]
    fn codex_chat_workspace_requires_the_dated_chat_layout() {
        for key in [
            "/Users/alice/Documents/Codex/2026-09-05/ni-shi",
            "/home/alice/Documents/Codex/2026-09-06/new-chat",
            "C:/Users/alice/Documents/Codex/2026-09-06/chat",
        ] {
            assert!(is_codex_chat_workspace(key), "{key}");
        }
        for key in [
            "/Users/alice/Projects/Codex/2026-09-05/chat",
            "/Users/alice/Documents/Codex/my-project",
            "/Users/alice/Documents/Codex/2026-09-05",
            "/Users/alice/Documents/Codex/2026-09-05/",
            "/Users/alice/Documents/Codex/2026-02-30/chat",
            "/Users/alice/Documents/Codex/2026-9-05/chat",
            "/Users/alice/Documents/Codex/2026-09-05/..",
            "/Users/alice/Documents/Codex/2026-09-05/chat/nested-project",
        ] {
            assert!(!is_codex_chat_workspace(key), "{key}");
        }

        let dir = TempDir::new().unwrap();
        for (name, is_worktree) in [("repo", false), ("worktree", true)] {
            let path = dir.path().join("Documents/Codex/2026-09-05").join(name);
            std::fs::create_dir_all(&path).unwrap();
            if is_worktree {
                std::fs::write(path.join(".git"), "gitdir: /repo/.git/worktrees/chat").unwrap();
            } else {
                std::fs::create_dir(path.join(".git")).unwrap();
            }
            let key = sessions::normalize_workspace_key(&path.to_string_lossy()).unwrap();
            assert!(!is_codex_chat_workspace(&key), "{key}");
        }
    }

    #[test]
    fn test_aggregate_messages_projects_merge_codex_chats_without_changing_usage() {
        let chat_a = "/Users/alice/Documents/Codex/2026-09-05/ni-shi";
        let chat_b = "/Users/alice/Documents/Codex/2026-09-06/new-chat";
        let mut messages: Vec<_> = [
            ("codex", "gpt-5.5", "chat-1", 1.0, Some(chat_a)),
            ("codex", "gpt-5.5", "chat-1", 2.0, Some(chat_a)),
            ("codex", "gpt-6-astra", "chat-2", 4.0, Some(chat_b)),
            ("codex", "gpt-5.5", "repo", 8.0, Some("/repo")),
            (
                "claude",
                "claude-opus-5",
                "other-client",
                16.0,
                Some(chat_a),
            ),
            ("codex", "gpt-5.5", "unknown", 32.0, None),
            (
                "codex",
                "gpt-5.5",
                "same-name",
                64.0,
                Some("/real/Codex Chat"),
            ),
        ]
        .into_iter()
        .map(|(client, model, session, cost, workspace)| {
            make_workspace_message(client, model, "openai", session, cost, workspace, None)
        })
        .collect();
        messages[0].tokens.cache_read = 20;
        messages[0].tokens.cache_write = 2;
        messages[0].tokens.reasoning = 1;
        messages[2].timestamp += 60_000;

        for grouping in [
            GroupBy::Model,
            GroupBy::ClientModel,
            GroupBy::WorkspaceModel,
        ] {
            let baseline = DataLoader::new(None)
                .aggregate_messages(messages.clone(), &grouping)
                .unwrap();
            let usage = DataLoader::new(None)
                .with_projects_enabled(true)
                .aggregate_messages(messages.clone(), &grouping)
                .unwrap();

            assert_eq!(usage.projects.len(), 5);
            let chat = usage
                .projects
                .iter()
                .find(|p| p.label == CODEX_CHAT_LABEL)
                .unwrap();
            assert_eq!(chat.group_key, CODEX_CHAT_GROUP_KEY);
            assert_eq!(chat.workspace_key, None);
            assert_eq!(chat.path, None);
            assert_eq!(chat.session_count, 2);
            assert_eq!(chat.message_count, 3);
            assert_eq!(chat.clients, ["codex"]);
            assert_eq!(chat.models.len(), 2);
            assert_eq!(chat.cost, 7.0);
            assert_eq!(chat.tokens.input, 30);
            assert_eq!(chat.tokens.output, 15);
            assert_eq!(chat.tokens.cache_read, 20);
            assert_eq!(chat.tokens.cache_write, 2);
            assert_eq!(chat.tokens.reasoning, 1);
            assert_eq!(chat.first_active_ms, messages[0].timestamp);
            assert_eq!(chat.last_active_ms, messages[2].timestamp);

            let same_name = usage
                .projects
                .iter()
                .find(|p| p.group_key == "/real/Codex Chat")
                .unwrap();
            assert_eq!(same_name.label, "/real/Codex Chat");
            assert_eq!(same_name.cost, 64.0);
            let other_client = usage
                .projects
                .iter()
                .find(|p| p.group_key == chat_a)
                .unwrap();
            assert_eq!(other_client.label, "ni-shi");
            assert_eq!(other_client.clients, ["claude"]);
            assert_eq!(other_client.cost, 16.0);
            assert!(usage
                .projects
                .iter()
                .any(|p| p.label == UNKNOWN_WORKSPACE_LABEL));

            assert_eq!(usage.total_tokens, baseline.total_tokens);
            assert_eq!(usage.total_cost, baseline.total_cost);
            assert_eq!(usage.sessions.len(), baseline.sessions.len());
            assert_eq!(usage.models.len(), baseline.models.len());
            assert_eq!(
                usage.projects.iter().map(|p| p.tokens.total()).sum::<u64>(),
                usage.total_tokens
            );
            assert_eq!(
                usage.projects.iter().map(|p| p.cost).sum::<f64>(),
                usage.total_cost
            );
            if grouping == GroupBy::WorkspaceModel {
                assert!(usage
                    .models
                    .iter()
                    .any(|m| m.workspace_key.as_deref() == Some(chat_b)));
            }
        }
    }

    #[test]
    fn test_aggregate_messages_projects_empty_unless_enabled() {
        let loader = DataLoader::new(None);
        let usage = loader
            .aggregate_messages(
                vec![make_workspace_message(
                    "claude",
                    "claude-sonnet-4-5-20250929",
                    "anthropic",
                    "session-1",
                    1.0,
                    Some("/repo-a"),
                    Some("repo-a"),
                )],
                &GroupBy::Model,
            )
            .unwrap();

        assert!(usage.projects.is_empty());
    }

    #[test]
    fn test_aggregate_messages_projects_keeps_unknown_workspace_bucket() {
        let loader = DataLoader::new(None).with_projects_enabled(true);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        1.0,
                        None,
                        None,
                    ),
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-2",
                        2.0,
                        Some("/repo-a"),
                        Some("repo-a"),
                    ),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        assert_eq!(usage.projects.len(), 2);
        assert!(usage.projects.iter().any(|project| {
            project.workspace_key.is_none()
                && project.label == UNKNOWN_WORKSPACE_LABEL
                && (project.cost - 1.0).abs() < f64::EPSILON
        }));
        assert!(usage.projects.iter().any(|project| {
            project.workspace_key.as_deref() == Some("/repo-a")
                && project.label == "repo-a"
                && (project.cost - 2.0).abs() < f64::EPSILON
        }));
    }

    #[test]
    fn test_aggregate_messages_projects_merge_path_and_claude_slug() {
        // Codex records the real path; Claude Code records the dash-mangled
        // slug. Both describe the same directory, so the Projects tab (repo
        // identity) must land them in one row.
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("my-proj");
        std::fs::create_dir(&project).unwrap();
        let canonical = std::fs::canonicalize(&project).unwrap();
        // Windows canonical paths have a verbatim prefix that is not part of
        // Claude Code's drive-rooted workspace slug.
        let canonical = canonical.to_string_lossy();
        let canonical = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
        let real_key = tokscale_core::sessions::normalize_workspace_key(canonical).unwrap();
        let slug: String = real_key
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();

        let loader = DataLoader::new(None).with_projects_enabled(true);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "codex",
                        "gpt-5.5",
                        "openai",
                        "session-1",
                        1.0,
                        Some(&real_key),
                        None,
                    ),
                    make_workspace_message(
                        "claude",
                        "claude-opus-5",
                        "anthropic",
                        "session-2",
                        2.0,
                        Some(&slug),
                        None,
                    ),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        assert_eq!(usage.projects.len(), 1);
        let project = &usage.projects[0];
        assert_eq!(project.group_key, real_key);
        assert_eq!(project.label, "my-proj");
        assert_eq!(project.cost, 3.0);
        assert_eq!(project.session_count, 2);
        assert_eq!(
            project.clients,
            vec!["codex".to_string(), "claude".to_string()]
        );
    }

    #[test]
    fn test_aggregate_messages_projects_keep_an_ambiguous_claude_slug_separate() {
        // `a-b` and `a.b` encode to the same Claude Code slug, so with both on
        // disk the slug is evidence for neither. Merging it into whichever one
        // the decoder prefers moves that usage onto a project it may never have
        // touched, and every total still reconciles, so nothing else catches it.
        let dir = TempDir::new().unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        let canonical = canonical.to_string_lossy();
        let canonical = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
        let root = tokscale_core::sessions::normalize_workspace_key(canonical).unwrap();
        let dashed = format!("{root}/a-b");
        let dotted = format!("{root}/a.b");
        std::fs::create_dir(&dashed).unwrap();
        std::fs::create_dir(&dotted).unwrap();
        let slug_of = |key: &str| -> String {
            key.chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect()
        };
        let slug = slug_of(&dotted);
        assert_eq!(slug, slug_of(&dashed));

        let loader = DataLoader::new(None).with_projects_enabled(true);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "codex",
                        "gpt-5.5",
                        "openai",
                        "session-1",
                        1.0,
                        Some(&dashed),
                        None,
                    ),
                    make_workspace_message(
                        "codex",
                        "gpt-5.5",
                        "openai",
                        "session-2",
                        2.0,
                        Some(&dotted),
                        None,
                    ),
                    make_workspace_message(
                        "claude",
                        "claude-opus-5",
                        "anthropic",
                        "session-3",
                        10.0,
                        Some(&slug),
                        None,
                    ),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        assert_eq!(usage.projects.len(), 3);
        let by_key = |key: &str| {
            usage
                .projects
                .iter()
                .find(|p| p.group_key == key)
                .unwrap_or_else(|| panic!("no project row for {key}"))
        };
        assert_eq!(by_key(&dashed).cost, 1.0);
        assert_eq!(by_key(&dashed).clients, ["codex"]);
        assert_eq!(by_key(&dotted).cost, 2.0);
        assert_eq!(by_key(&dotted).clients, ["codex"]);
        // The slug keeps its own row, and does not claim a path it cannot prove.
        let ambiguous = by_key(&slug);
        assert_eq!(ambiguous.cost, 10.0);
        assert_eq!(ambiguous.clients, ["claude"]);
        assert_eq!(ambiguous.path, None);
        assert_eq!(
            usage.projects.iter().map(|p| p.cost).sum::<f64>(),
            usage.total_cost
        );
    }

    #[test]
    fn test_aggregate_messages_projects_keep_a_nested_ambiguous_claude_slug_separate() {
        // The sibling case above is the shallow shape. Here `a-b/c`, `a/b-c` and
        // `a/b.c` share one slug, and the tie is found a level below `a`, after
        // `a-b/c` has already completed. The decoder used to report that deeper
        // tie as a dead end, so the slug decoded to `a-b/c` and the Claude Code
        // usage merged into it: 3 rows, `a-b/c` at $11, and every total still
        // reconciled.
        let dir = TempDir::new().unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        let canonical = canonical.to_string_lossy();
        let canonical = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
        let root = tokscale_core::sessions::normalize_workspace_key(canonical).unwrap();
        let outer = format!("{root}/a-b/c");
        let dashed = format!("{root}/a/b-c");
        let dotted = format!("{root}/a/b.c");
        for path in [&outer, &dashed, &dotted] {
            std::fs::create_dir_all(path).unwrap();
        }
        let slug_of = |key: &str| -> String {
            key.chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect()
        };
        let slug = slug_of(&dotted);
        assert_eq!(slug, slug_of(&dashed));
        assert_eq!(slug, slug_of(&outer));

        let loader = DataLoader::new(None).with_projects_enabled(true);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "codex",
                        "gpt-5.5",
                        "openai",
                        "session-1",
                        1.0,
                        Some(&outer),
                        None,
                    ),
                    make_workspace_message(
                        "codex",
                        "gpt-5.5",
                        "openai",
                        "session-2",
                        2.0,
                        Some(&dashed),
                        None,
                    ),
                    make_workspace_message(
                        "codex",
                        "gpt-5.5",
                        "openai",
                        "session-3",
                        4.0,
                        Some(&dotted),
                        None,
                    ),
                    make_workspace_message(
                        "claude",
                        "claude-opus-5",
                        "anthropic",
                        "session-4",
                        10.0,
                        Some(&slug),
                        None,
                    ),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        assert_eq!(usage.projects.len(), 4);
        let by_key = |key: &str| {
            usage
                .projects
                .iter()
                .find(|p| p.group_key == key)
                .unwrap_or_else(|| panic!("no project row for {key}"))
        };
        assert_eq!(by_key(&outer).cost, 1.0);
        assert_eq!(by_key(&outer).clients, ["codex"]);
        assert_eq!(by_key(&dashed).cost, 2.0);
        assert_eq!(by_key(&dashed).clients, ["codex"]);
        assert_eq!(by_key(&dotted).cost, 4.0);
        assert_eq!(by_key(&dotted).clients, ["codex"]);
        let ambiguous = by_key(&slug);
        assert_eq!(ambiguous.cost, 10.0);
        assert_eq!(ambiguous.clients, ["claude"]);
        assert_eq!(ambiguous.path, None);
        assert_eq!(
            usage.projects.iter().map(|p| p.cost).sum::<f64>(),
            usage.total_cost
        );
    }

    #[test]
    fn test_aggregate_messages_workspace_grouping_keeps_unknown_bucket_visible() {
        let loader = DataLoader::new(None);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        1.0,
                        None,
                        None,
                    ),
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-2",
                        2.0,
                        None,
                        None,
                    ),
                ],
                &GroupBy::WorkspaceModel,
            )
            .unwrap();

        assert_eq!(usage.models.len(), 1);
        assert_eq!(usage.models[0].workspace_key, None);
        assert_eq!(
            usage.models[0].workspace_label.as_deref(),
            Some(UNKNOWN_WORKSPACE_LABEL)
        );
        assert_eq!(usage.models[0].session_count, 2);
        assert_eq!(usage.models[0].cost, 3.0);
    }

    #[test]
    fn test_aggregate_messages_workspace_grouping_keeps_real_unknown_workspace_separate() {
        let loader = DataLoader::new(None);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        1.0,
                        Some("unknown-workspace"),
                        Some("unknown-workspace"),
                    ),
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-2",
                        2.0,
                        None,
                        None,
                    ),
                ],
                &GroupBy::WorkspaceModel,
            )
            .unwrap();

        assert_eq!(usage.models.len(), 2);
        assert!(usage.models.iter().any(|model| {
            model.workspace_key.as_deref() == Some("unknown-workspace")
                && model.workspace_label.as_deref() == Some("unknown-workspace")
                && (model.cost - 1.0).abs() < f64::EPSILON
        }));
        assert!(usage.models.iter().any(|model| {
            model.workspace_key.is_none()
                && model.workspace_label.as_deref() == Some(UNKNOWN_WORKSPACE_LABEL)
                && (model.cost - 2.0).abs() < f64::EPSILON
        }));
    }

    #[test]
    fn test_aggregate_messages_workspace_grouping_splits_daily_models_by_workspace() {
        let loader = DataLoader::new(None);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        1.0,
                        Some("/repo-a"),
                        Some("repo-a"),
                    ),
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-2",
                        2.0,
                        Some("/repo-b"),
                        Some("repo-b"),
                    ),
                ],
                &GroupBy::WorkspaceModel,
            )
            .unwrap();

        assert_eq!(usage.daily.len(), 1);
        let claude = usage.daily[0].source_breakdown.get("claude").unwrap();
        let daily_keys: Vec<_> = claude.models.keys().cloned().collect();
        assert_eq!(daily_keys.len(), 2);
        assert_ne!(daily_keys[0], daily_keys[1]);
        let daily_display_names: Vec<_> = claude
            .models
            .values()
            .map(|info| info.display_name.clone())
            .collect();
        assert_eq!(
            daily_display_names,
            vec![
                "repo-a / claude-sonnet-4-5".to_string(),
                "repo-b / claude-sonnet-4-5".to_string()
            ]
        );
    }

    #[test]
    fn test_aggregate_messages_workspace_grouping_disambiguates_identical_labels() {
        let loader = DataLoader::new(None);
        let usage = loader
            .aggregate_messages(
                vec![
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        1.0,
                        Some("/srv/team-a/demo"),
                        Some("demo"),
                    ),
                    make_workspace_message(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-2",
                        2.0,
                        Some("/srv/team-b/demo"),
                        Some("demo"),
                    ),
                ],
                &GroupBy::WorkspaceModel,
            )
            .unwrap();

        assert_eq!(usage.daily.len(), 1);
        let claude = usage.daily[0].source_breakdown.get("claude").unwrap();
        assert_eq!(claude.models.len(), 2);

        // Keys must differ...
        let daily_keys: Vec<_> = claude.models.keys().cloned().collect();
        assert_eq!(daily_keys.len(), 2);
        assert_ne!(daily_keys[0], daily_keys[1]);

        // ...and so must the names, or the chart legend has two entries the
        // reader cannot tell apart. Both directories are named `demo`, so the
        // qualifier has to come from their parents.
        let mut display_names: Vec<_> = claude
            .models
            .values()
            .map(|info| info.display_name.clone())
            .collect();
        display_names.sort();
        assert_eq!(
            display_names,
            vec![
                "team-a/demo / claude-sonnet-4-5".to_string(),
                "team-b/demo / claude-sonnet-4-5".to_string()
            ]
        );

        let mut workspace_labels: Vec<_> = usage
            .models
            .iter()
            .filter_map(|model| model.workspace_label.clone())
            .collect();
        workspace_labels.sort();
        assert_eq!(
            workspace_labels,
            vec!["team-a/demo".to_string(), "team-b/demo".to_string()]
        );
        // The grouping identity is still the raw key.
        let mut workspace_keys: Vec<_> = usage
            .models
            .iter()
            .filter_map(|model| model.workspace_key.clone())
            .collect();
        workspace_keys.sort();
        assert_eq!(
            workspace_keys,
            vec![
                "/srv/team-a/demo".to_string(),
                "/srv/team-b/demo".to_string()
            ]
        );
    }

    #[test]
    fn test_aggregate_messages_client_provider_model_splits_providers_in_daily_breakdown() {
        let loader = DataLoader::new(None);
        let usage = loader
            .aggregate_messages(
                vec![
                    UnifiedMessage::new(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        1_735_689_600_000,
                        tokscale_core::TokenBreakdown {
                            input: 10,
                            output: 5,
                            cache_read: 0,
                            cache_write: 0,
                            cache_write_1h: 0,
                            reasoning: 0,
                        },
                        1.0,
                    ),
                    UnifiedMessage::new(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "github-copilot",
                        "session-2",
                        1_735_689_600_000,
                        tokscale_core::TokenBreakdown {
                            input: 20,
                            output: 10,
                            cache_read: 0,
                            cache_write: 0,
                            cache_write_1h: 0,
                            reasoning: 0,
                        },
                        2.0,
                    ),
                ],
                &GroupBy::ClientProviderModel,
            )
            .unwrap();

        assert_eq!(usage.daily.len(), 1);
        let claude = usage.daily[0].source_breakdown.get("claude").unwrap();
        assert_eq!(claude.models.len(), 2);

        let anthropic_key = "anthropic:claude-sonnet-4-5";
        let copilot_key = "github-copilot:claude-sonnet-4-5";
        let anthropic_model = claude.models.get(anthropic_key).unwrap();
        assert_eq!(
            anthropic_model.display_name,
            "anthropic / claude-sonnet-4-5"
        );
        assert_eq!(anthropic_model.provider, "anthropic");
        assert_eq!(anthropic_model.tokens.total(), 15);
        assert_eq!(anthropic_model.messages, 1);

        let copilot_model = claude.models.get(copilot_key).unwrap();
        assert_eq!(
            copilot_model.display_name,
            "github-copilot / claude-sonnet-4-5"
        );
        assert_eq!(copilot_model.provider, "github-copilot");
        assert_eq!(copilot_model.tokens.total(), 30);
        assert_eq!(copilot_model.messages, 1);
    }

    #[test]
    fn test_aggregate_messages_keeps_same_model_split_across_sources_in_daily_breakdown() {
        let loader = DataLoader::new(None);
        let usage = loader
            .aggregate_messages(
                vec![
                    UnifiedMessage::new(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        1_735_689_600_000,
                        tokscale_core::TokenBreakdown {
                            input: 10,
                            output: 5,
                            cache_read: 0,
                            cache_write: 0,
                            cache_write_1h: 0,
                            reasoning: 0,
                        },
                        1.0,
                    ),
                    UnifiedMessage::new(
                        "cursor",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-2",
                        1_735_689_600_000,
                        tokscale_core::TokenBreakdown {
                            input: 20,
                            output: 10,
                            cache_read: 0,
                            cache_write: 0,
                            cache_write_1h: 0,
                            reasoning: 0,
                        },
                        2.0,
                    ),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        assert_eq!(usage.daily.len(), 1);
        assert_eq!(usage.daily[0].source_breakdown.len(), 2);

        let claude = usage.daily[0].source_breakdown.get("claude").unwrap();
        assert_eq!(claude.cost, 1.0);
        assert_eq!(claude.models.len(), 1);
        let claude_model = claude.models.get("claude-sonnet-4-5").unwrap();
        assert_eq!(claude_model.display_name, "claude-sonnet-4-5");
        assert_eq!(claude_model.tokens.total(), 15);

        let cursor = usage.daily[0].source_breakdown.get("cursor").unwrap();
        assert_eq!(cursor.cost, 2.0);
        assert_eq!(cursor.models.len(), 1);
        let cursor_model = cursor.models.get("claude-sonnet-4-5").unwrap();
        assert_eq!(cursor_model.display_name, "claude-sonnet-4-5");
        assert_eq!(cursor_model.tokens.total(), 30);
    }

    #[test]
    fn test_aggregate_messages_merges_oh_my_opencode_agent_variants() {
        let loader = DataLoader::new(None);
        let messages = vec![
            UnifiedMessage::new_with_agent(
                "opencode",
                "claude-opus-4-6",
                "anthropic",
                "session-1",
                1_735_689_600_000,
                tokscale_core::TokenBreakdown {
                    input: 10,
                    output: 5,
                    cache_read: 100,
                    cache_write: 20,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                1.5,
                Some("Sisyphus"),
            ),
            UnifiedMessage::new_with_agent(
                "opencode",
                "claude-opus-4-6",
                "anthropic",
                "session-2",
                1_735_689_700_000,
                tokscale_core::TokenBreakdown {
                    input: 20,
                    output: 10,
                    cache_read: 200,
                    cache_write: 40,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                2.5,
                Some("Sisyphus (Ultraworker)"),
            ),
        ];

        let usage = loader
            .aggregate_messages(messages, &GroupBy::Model)
            .unwrap();

        assert_eq!(usage.agents.len(), 1);
        assert_eq!(usage.agents[0].agent, "Sisyphus");
        assert_eq!(usage.agents[0].clients, "opencode");
        assert_eq!(usage.agents[0].message_count, 2);
        assert!((usage.agents[0].cost - 4.0).abs() < f64::EPSILON);
        assert_eq!(usage.agents[0].tokens.total(), 405);
    }

    #[test]
    fn test_aggregate_messages_merges_opencode_agent_case_variants() {
        let loader = DataLoader::new(None);
        let messages = vec![
            UnifiedMessage::new_with_agent(
                "opencode",
                "claude-opus-4-6",
                "anthropic",
                "session-1",
                1_735_689_600_000,
                tokscale_core::TokenBreakdown {
                    input: 10,
                    output: 5,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                1.5,
                Some("Hephaestus"),
            ),
            UnifiedMessage::new_with_agent(
                "opencode",
                "claude-opus-4-6",
                "anthropic",
                "session-2",
                1_735_689_700_000,
                tokscale_core::TokenBreakdown {
                    input: 20,
                    output: 10,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                2.5,
                Some("hephaestus"),
            ),
        ];

        let usage = loader
            .aggregate_messages(messages, &GroupBy::Model)
            .unwrap();

        assert_eq!(usage.agents.len(), 1);
        assert_eq!(usage.agents[0].agent, "Hephaestus");
        assert_eq!(usage.agents[0].clients, "opencode");
        assert_eq!(usage.agents[0].message_count, 2);
        assert!((usage.agents[0].cost - 4.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_aggregate_messages_does_not_merge_omo_variants_for_non_opencode_clients() {
        let loader = DataLoader::new(None);
        let messages = vec![
            UnifiedMessage::new_with_agent(
                "claude",
                "claude-opus-4-6",
                "anthropic",
                "session-1",
                1_735_689_600_000,
                tokscale_core::TokenBreakdown {
                    input: 10,
                    output: 5,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                1.5,
                Some("Sisyphus"),
            ),
            UnifiedMessage::new_with_agent(
                "claude",
                "claude-opus-4-6",
                "anthropic",
                "session-2",
                1_735_689_700_000,
                tokscale_core::TokenBreakdown {
                    input: 20,
                    output: 10,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                2.5,
                Some("Sisyphus (Ultraworker)"),
            ),
        ];

        let usage = loader
            .aggregate_messages(messages, &GroupBy::Model)
            .unwrap();

        assert_eq!(usage.agents.len(), 2);
        assert!(usage.agents.iter().any(|agent| agent.agent == "Sisyphus"));
        assert!(usage
            .agents
            .iter()
            .any(|agent| agent.agent == "Sisyphus (Ultraworker)"));
    }

    #[test]
    #[serial]
    fn test_data_loader_loads_agent_usage_from_roocode_files() {
        let temp_dir = TempDir::new().unwrap();
        let previous_home = env::var_os("HOME");
        let task_root = temp_dir
            .path()
            .join(".config/Code/User/globalStorage/rooveterinaryinc.roo-cline/tasks");

        let architect_dir = task_root.join("task-architect");
        fs::create_dir_all(&architect_dir).unwrap();
        fs::write(
            architect_dir.join("ui_messages.json"),
            r#"[
  {
    "type": "say",
    "say": "api_req_started",
    "ts": "2026-03-07T16:00:00Z",
    "text": "{\"cost\":8.4,\"tokensIn\":420000,\"tokensOut\":120000,\"cacheReads\":32000,\"cacheWrites\":0,\"apiProtocol\":\"anthropic\"}"
  },
  {
    "type": "say",
    "say": "api_req_started",
    "ts": "2026-03-07T16:05:00Z",
    "text": "{\"cost\":3.1,\"tokensIn\":90000,\"tokensOut\":60000,\"cacheReads\":12000,\"cacheWrites\":0,\"apiProtocol\":\"anthropic\"}"
  }
]"#,
        )
        .unwrap();
        fs::write(
            architect_dir.join("api_conversation_history.json"),
            r#"before
<environment_details>
<model>claude-sonnet-4</model>
<slug>architect</slug>
<name>Architect</name>
</environment_details>
after"#,
        )
        .unwrap();

        let reviewer_dir = task_root.join("task-reviewer");
        fs::create_dir_all(&reviewer_dir).unwrap();
        fs::write(
            reviewer_dir.join("ui_messages.json"),
            r#"[
  {
    "type": "say",
    "say": "api_req_started",
    "ts": "2026-03-07T17:00:00Z",
    "text": "{\"cost\":1.8,\"tokensIn\":70000,\"tokensOut\":26000,\"cacheReads\":8000,\"cacheWrites\":0,\"apiProtocol\":\"anthropic\"}"
  },
  {
    "type": "say",
    "say": "api_req_started",
    "ts": "2026-03-07T17:09:00Z",
    "text": "{\"cost\":0.9,\"tokensIn\":22000,\"tokensOut\":18000,\"cacheReads\":3000,\"cacheWrites\":0,\"apiProtocol\":\"anthropic\"}"
  }
]"#,
        )
        .unwrap();
        fs::write(
            reviewer_dir.join("api_conversation_history.json"),
            r#"before
<environment_details>
<model>claude-haiku-4</model>
<slug>reviewer</slug>
<name>Reviewer</name>
</environment_details>
after"#,
        )
        .unwrap();

        unsafe {
            env::set_var("HOME", temp_dir.path());
        }

        let pricing = test_pricing_service();
        let loader = DataLoader::new(None);
        let usage = load_with_pricing(
            &loader,
            &[ClientId::RooCode],
            &GroupBy::Model,
            false,
            Some(&pricing),
        )
        .unwrap();

        // The task log records a positive per-request `cost`, which is now
        // kept as the client's own charge instead of being re-estimated, so
        // the agent total is the sum of the logged values. `tokensIn` is gross
        // of cache on these rows, so input is the residual and the cache
        // buckets are counted once: (420k-32k)+120k+32k + (90k-12k)+60k+12k.
        let architect_expected = 8.4 + 3.1;
        let reviewer_expected = 1.8 + 0.9;

        assert_eq!(usage.agents.len(), 2);
        assert_eq!(usage.agents[0].agent, "Architect");
        assert_eq!(usage.agents[0].clients, "roocode");
        assert_eq!(usage.agents[0].message_count, 2);
        assert_cost_matches(usage.agents[0].cost, architect_expected);
        assert_eq!(usage.agents[0].tokens.total(), 690_000);

        assert_eq!(usage.agents[1].agent, "Reviewer");
        assert_eq!(usage.agents[1].message_count, 2);
        assert_cost_matches(usage.agents[1].cost, reviewer_expected);
        assert_eq!(usage.agents[1].tokens.total(), 136_000);

        match previous_home {
            Some(home) => unsafe { env::set_var("HOME", home) },
            None => unsafe { env::remove_var("HOME") },
        }
    }

    #[test]
    #[serial]
    fn test_data_loader_keeps_synthetic_gateway_messages_under_original_client() {
        let temp_dir = TempDir::new().unwrap();
        let previous_home = env::var_os("HOME");
        let previous_xdg_data_home = env::var_os("XDG_DATA_HOME");
        let message_dir = temp_dir
            .path()
            .join(".local/share/opencode/storage/message/project-1");
        fs::create_dir_all(&message_dir).unwrap();
        fs::write(
            message_dir.join("msg_001.json"),
            r#"{"id":"msg-1","sessionID":"session-1","role":"assistant","modelID":"accounts/fireworks/models/deepseek-v3-0324","providerID":"fireworks","cost":0.25,"tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1733011200000}}"#,
        )
        .unwrap();

        unsafe {
            env::set_var("HOME", temp_dir.path());
            env::remove_var("XDG_DATA_HOME");
        }

        let pricing = test_pricing_service();
        let loader = DataLoader::new(None);
        let usage = load_with_pricing(
            &loader,
            &[ClientId::OpenCode],
            &GroupBy::ClientProviderModel,
            true,
            Some(&pricing),
        )
        .unwrap();

        let expected_cost = expected_message_cost(
            &pricing,
            "accounts/fireworks/models/deepseek-v3-0324",
            "fireworks_ai",
            CoreTokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
        );

        assert_eq!(usage.models.len(), 1);
        assert_eq!(usage.models[0].client, "opencode");
        // opencode now canonicalizes the provider (fireworks -> fireworks_ai),
        // matching every other session parser.
        assert_eq!(usage.models[0].provider, "fireworks_ai");
        assert_eq!(usage.models[0].model, "deepseek-v3-0324");
        assert_eq!(usage.models[0].tokens.total(), 15);
        assert_cost_matches(usage.models[0].cost, expected_cost);

        match previous_home {
            Some(home) => unsafe { env::set_var("HOME", home) },
            None => unsafe { env::remove_var("HOME") },
        }
        match previous_xdg_data_home {
            Some(path) => unsafe { env::set_var("XDG_DATA_HOME", path) },
            None => unsafe { env::remove_var("XDG_DATA_HOME") },
        }
    }

    #[test]
    fn test_calculate_streaks_uses_provided_today() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 3).unwrap();
        let daily = vec![
            DailyUsage {
                date: NaiveDate::from_ymd_opt(2026, 3, 2).unwrap(),
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                source_breakdown: BTreeMap::new(),
                message_count: 0,
                turn_count: 0,
            },
            DailyUsage {
                date: NaiveDate::from_ymd_opt(2026, 3, 3).unwrap(),
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                source_breakdown: BTreeMap::new(),
                message_count: 0,
                turn_count: 0,
            },
        ];
        let (current, longest) = calculate_streaks_for_today(&daily, today);
        assert_eq!(current, 2);
        assert_eq!(longest, 2);
    }

    fn make_msg(timestamp_ms: i64, input: i64, output: i64, cost: f64) -> UnifiedMessage {
        UnifiedMessage::new(
            "claude",
            "claude-sonnet-4-5-20250929",
            "anthropic",
            format!("session-{timestamp_ms}"),
            timestamp_ms,
            tokscale_core::TokenBreakdown {
                input,
                output,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            cost,
        )
    }

    /// The Sessions tab's Model column reads `SessionUsage.models`. Each entry
    /// keeps the provider and color key its family-shade lookup needs, and the
    /// list is deduped by display name so a model reached under two spellings
    /// (here a dated id and its normalized form) lands once, in first-seen order.
    ///
    /// The dedup below relies on `model_name_for_grouping` ignoring `provider_id`
    /// for this input: it consults the provider only when `client == "opencode"`
    /// (to apply an OpenCode-configured label), and every other client falls
    /// through to `normalize_model_for_grouping`, which is a pure function of the
    /// model id. That is why the third message can carry a different provider
    /// (`github-copilot` vs `anthropic`) and still collapse onto the same display
    /// name. If that scoping ever widens beyond OpenCode, this assertion is the
    /// one that should start failing.
    #[test]
    fn test_session_models_dedup_by_display_name_and_retain_provider() {
        let loader = DataLoader::new(None);
        let base_ms = 1_735_689_600_000_i64;
        let tokens = || tokscale_core::TokenBreakdown {
            input: 10,
            output: 5,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };
        let usage = loader
            .aggregate_messages(
                vec![
                    UnifiedMessage::new(
                        "claude",
                        "claude-sonnet-4-5-20250929",
                        "anthropic",
                        "session-1",
                        base_ms,
                        tokens(),
                        1.0,
                    ),
                    UnifiedMessage::new(
                        "claude",
                        "gpt-5",
                        "openai",
                        "session-1",
                        base_ms + 1_000,
                        tokens(),
                        1.0,
                    ),
                    // Same model as the first message, spelled without the date
                    // and served through a gateway: must not add a second entry.
                    UnifiedMessage::new(
                        "claude",
                        "claude-sonnet-4-5",
                        "github-copilot",
                        "session-1",
                        base_ms + 2_000,
                        tokens(),
                        1.0,
                    ),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        assert_eq!(usage.sessions.len(), 1, "expected a single session bucket");
        assert_eq!(
            usage.sessions[0].models,
            vec![
                SessionModel {
                    display_name: "claude-sonnet-4-5".to_string(),
                    provider: "anthropic".to_string(),
                    color_key: "claude-sonnet-4-5".to_string(),
                },
                SessionModel {
                    display_name: "gpt-5".to_string(),
                    provider: "openai".to_string(),
                    color_key: "gpt-5".to_string(),
                },
            ]
        );
    }

    #[test]
    fn test_aggregate_messages_rolls_subagent_sessions_into_parent() {
        let loader = DataLoader::new(None);
        let base_ms = 1_735_689_600_000_i64;
        let mk = |session_id: &str,
                  title: Option<&str>,
                  parent: Option<&str>,
                  ms: i64,
                  input: i64,
                  cost: f64| {
            let mut msg = UnifiedMessage::new(
                "pi",
                "gpt-5",
                "openai",
                session_id,
                ms,
                tokscale_core::TokenBreakdown {
                    input,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                cost,
            );
            msg.session_title = title.map(tokscale_core::SharedStr::from);
            msg.parent_session_id = parent.map(tokscale_core::SharedStr::from);
            msg
        };

        // Child messages come FIRST so the rolled bucket is created by a
        // subagent: the parent's own title must still win when it arrives.
        let usage = loader
            .aggregate_messages(
                vec![
                    mk(
                        "child-1",
                        Some("[Sub]: scout work"),
                        Some("parent-1"),
                        base_ms + 2000,
                        50,
                        0.5,
                    ),
                    // Second message from the SAME subagent session: the
                    // roll-up marker counts sessions, not messages.
                    mk(
                        "child-1",
                        Some("[Sub]: scout work"),
                        Some("parent-1"),
                        base_ms + 2500,
                        10,
                        0.1,
                    ),
                    mk(
                        "child-2",
                        Some("[Sub]: orphan work"),
                        Some("parent-missing"),
                        base_ms + 3000,
                        25,
                        0.25,
                    ),
                    mk("parent-1", Some("Parent session"), None, base_ms, 100, 1.0),
                    mk(
                        "parent-1",
                        Some("Parent session"),
                        None,
                        base_ms + 1000,
                        100,
                        1.0,
                    ),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        // Flat view: one row per session, no roll-up markers.
        assert_eq!(usage.sessions.len(), 3);
        assert!(usage.sessions.iter().all(|s| s.subagent_count == 0));

        // Rolled view: child-1 merged into parent-1; child-2 rolls under the
        // (message-less) parent id instead of vanishing.
        assert_eq!(usage.sessions_rolled.len(), 2);
        let parent = usage
            .sessions_rolled
            .iter()
            .find(|s| s.session_id == "parent-1")
            .expect("parent row");
        assert_eq!(parent.subagent_count, 1, "two messages, ONE subagent");
        assert_eq!(parent.tokens.input, 260);
        assert!((parent.cost - 2.6).abs() < 1e-9);
        assert_eq!(parent.message_count, 4);
        assert_eq!(parent.title.as_deref(), Some("Parent session"));
        assert_eq!(parent.first_active_ms, base_ms);
        assert_eq!(parent.last_active_ms, base_ms + 2500);

        let orphan = usage
            .sessions_rolled
            .iter()
            .find(|s| s.session_id == "parent-missing")
            .expect("orphan parent row");
        assert_eq!(orphan.subagent_count, 1);
        assert_eq!(orphan.tokens.input, 25);
        assert_eq!(orphan.title.as_deref(), Some("[Sub]: orphan work"));
    }

    #[test]
    fn test_session_title_adoption_is_last_wins_on_rename() {
        let loader = DataLoader::new(None);
        let base_ms = 1_735_689_600_000_i64;
        let mk = |title: Option<&str>, ms: i64| {
            let mut msg = UnifiedMessage::new(
                "pi",
                "gpt-5",
                "openai",
                "session-1",
                ms,
                tokscale_core::TokenBreakdown {
                    input: 10,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                0.1,
            );
            msg.session_title = title.map(tokscale_core::SharedStr::from);
            msg
        };

        // Parsers emit titles point-in-time (see sessions::pi docs), so a
        // mid-session rename arrives as later messages carrying the new
        // title. The row must show the latest, not the first.
        let usage = loader
            .aggregate_messages(
                vec![
                    mk(Some("Old name"), base_ms),
                    mk(Some("New name"), base_ms + 1000),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        assert_eq!(
            usage.sessions[0].title.as_deref(),
            Some("New name"),
            "a rename must surface the latest owner title"
        );
        assert_eq!(usage.sessions_rolled[0].title.as_deref(), Some("New name"));
    }

    #[test]
    fn test_aggregate_messages_folds_sub_sub_agent_chains_into_root() {
        let loader = DataLoader::new(None);
        let base_ms = 1_735_689_600_000_i64;
        let mk = |session_id: &str, parent: Option<&str>, ms: i64, input: i64| {
            let mut msg = UnifiedMessage::new(
                "pi",
                "gpt-5",
                "openai",
                session_id,
                ms,
                tokscale_core::TokenBreakdown {
                    input,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                input as f64 / 100.0,
            );
            msg.parent_session_id = parent.map(tokscale_core::SharedStr::from);
            msg
        };

        // leaf -> mid -> root: a message names only its immediate parent, so
        // without the chain fold the root row would miss the leaf and "mid"
        // would surface as a rolled row holding only the leaf's usage.
        let usage = loader
            .aggregate_messages(
                vec![
                    mk("root", None, base_ms, 100),
                    mk("mid", Some("root"), base_ms + 1000, 50),
                    mk("leaf", Some("mid"), base_ms + 2000, 25),
                ],
                &GroupBy::Model,
            )
            .unwrap();

        // Flat view still shows every session as its own row.
        assert_eq!(usage.sessions.len(), 3);
        assert!(usage.sessions.iter().all(|s| s.subagent_count == 0));

        // Rolled view: the whole chain folds into the root session.
        assert_eq!(usage.sessions_rolled.len(), 1);
        let root = &usage.sessions_rolled[0];
        assert_eq!(root.session_id, "root");
        assert_eq!(root.subagent_count, 2, "mid and leaf both rolled in");
        assert_eq!(root.tokens.input, 175);
        assert!((root.cost - 1.75).abs() < 1e-9);
        assert_eq!(root.message_count, 3);
        assert_eq!(root.first_active_ms, base_ms);
        assert_eq!(root.last_active_ms, base_ms + 2000);
    }

    #[test]
    fn test_minutely_aggregation_skipped_when_flag_disabled() {
        let loader = DataLoader::new(None);
        assert!(!loader.minutely_enabled);
        let usage = loader
            .aggregate_messages(
                vec![make_msg(1_735_689_600_000, 10, 5, 1.0)],
                &GroupBy::Model,
            )
            .unwrap();
        assert!(
            usage.minutely.is_empty(),
            "minutely aggregation should be skipped when flag is off"
        );
        assert_eq!(usage.hourly.len(), 1, "hourly should still aggregate");
    }

    #[test]
    fn test_minutely_aggregation_runs_when_flag_enabled() {
        let loader = DataLoader::new(None).with_minutely_enabled(true);
        assert!(loader.minutely_enabled);
        let usage = loader
            .aggregate_messages(
                vec![make_msg(1_735_689_600_000, 10, 5, 1.0)],
                &GroupBy::Model,
            )
            .unwrap();
        assert_eq!(usage.minutely.len(), 1);
        let bucket = &usage.minutely[0];
        assert_eq!(bucket.tokens.input, 10);
        assert_eq!(bucket.tokens.output, 5);
        assert_eq!(bucket.cost, 1.0);
        assert_eq!(bucket.message_count, 1);
    }

    #[test]
    fn test_minutely_aggregation_groups_same_minute_messages() {
        let loader = DataLoader::new(None).with_minutely_enabled(true);
        let base_ms = 1_735_689_600_000_i64;
        let usage = loader
            .aggregate_messages(
                vec![
                    make_msg(base_ms, 10, 5, 1.0),
                    make_msg(base_ms + 30_000, 20, 10, 2.0),
                ],
                &GroupBy::Model,
            )
            .unwrap();
        assert_eq!(
            usage.minutely.len(),
            1,
            "two messages within the same minute should share a bucket"
        );
        let bucket = &usage.minutely[0];
        assert_eq!(bucket.tokens.input, 30);
        assert_eq!(bucket.tokens.output, 15);
        assert_eq!(bucket.cost, 3.0);
        assert_eq!(bucket.message_count, 2);
    }

    #[test]
    fn test_minutely_aggregation_splits_adjacent_minutes() {
        let loader = DataLoader::new(None).with_minutely_enabled(true);
        let base_ms = 1_735_689_600_000_i64;
        let usage = loader
            .aggregate_messages(
                vec![
                    make_msg(base_ms, 10, 5, 1.0),
                    make_msg(base_ms + 60_000, 20, 10, 2.0),
                ],
                &GroupBy::Model,
            )
            .unwrap();
        assert_eq!(
            usage.minutely.len(),
            2,
            "messages one minute apart should land in distinct buckets"
        );
    }

    #[test]
    fn test_minutely_aggregation_clamps_negative_tokens_and_cost() {
        let loader = DataLoader::new(None).with_minutely_enabled(true);
        let usage = loader
            .aggregate_messages(
                vec![make_msg(1_735_689_600_000, -50, -50, -10.0)],
                &GroupBy::Model,
            )
            .unwrap();
        assert_eq!(usage.minutely.len(), 1);
        let bucket = &usage.minutely[0];
        assert_eq!(bucket.tokens.input, 0);
        assert_eq!(bucket.tokens.output, 0);
        assert_eq!(bucket.cost, 0.0);
    }

    fn daily_usage(
        date: NaiveDate,
        input: u64,
        output: u64,
        cost: f64,
        message_count: u32,
    ) -> DailyUsage {
        DailyUsage {
            date,
            tokens: TokenBreakdown {
                input,
                output,
                ..TokenBreakdown::default()
            },
            cost,
            source_breakdown: BTreeMap::new(),
            message_count,
            turn_count: 0,
        }
    }

    #[test]
    fn test_aggregate_monthly_from_daily_groups_by_month() {
        let daily = vec![
            daily_usage(
                NaiveDate::from_ymd_opt(2026, 5, 10).unwrap(),
                100,
                50,
                1.0,
                2,
            ),
            daily_usage(
                NaiveDate::from_ymd_opt(2026, 5, 20).unwrap(),
                200,
                100,
                2.0,
                3,
            ),
            daily_usage(
                NaiveDate::from_ymd_opt(2026, 6, 1).unwrap(),
                300,
                150,
                3.0,
                4,
            ),
        ];

        let monthly = aggregate_monthly_from_daily(&daily);
        assert_eq!(monthly.len(), 2);

        let may = monthly.iter().find(|m| m.month == "2026-05").unwrap();
        assert_eq!(may.tokens.input, 300);
        assert_eq!(may.tokens.output, 150);
        assert_eq!(may.tokens.total(), 450);
        assert_eq!(may.cost, 3.0);
        assert_eq!(may.message_count, 5);

        let june = monthly.iter().find(|m| m.month == "2026-06").unwrap();
        assert_eq!(june.tokens.input, 300);
        assert_eq!(june.tokens.output, 150);
        assert_eq!(june.tokens.total(), 450);
        assert_eq!(june.cost, 3.0);
        assert_eq!(june.message_count, 4);
    }

    #[test]
    fn test_aggregate_messages_populates_monthly() {
        let loader = DataLoader::new(None);
        let base_ms = 1_736_899_200_000_i64; // mid-January 2025 in UTC
        let usage = loader
            .aggregate_messages(
                vec![
                    make_msg(base_ms, 100, 50, 1.0),
                    make_msg(base_ms + 86_400_000, 200, 100, 2.0), // +1 day
                ],
                &GroupBy::Model,
            )
            .unwrap();

        assert_eq!(usage.monthly.len(), 1);
        assert_eq!(usage.monthly[0].month, "2025-01");
        assert_eq!(usage.monthly[0].tokens.input, 300);
        assert_eq!(usage.monthly[0].cost, 3.0);
    }

    /// A recovered daily floor keeps its tokens in every day-level view (Daily,
    /// Monthly, Models, Projects) so rollups agree, but it is not a session or
    /// an agent and has no intra-day shape.
    #[test]
    fn test_recovery_floor_counts_toward_day_views_but_not_sessions_agents_or_hours() {
        let mut loader = DataLoader::new(None);
        loader.minutely_enabled = true;
        loader.projects_enabled = true;
        let base_ms = 1_736_899_200_000_i64; // 2025-01-15 00:00 UTC
        let mut native = make_msg(base_ms + 3_600_000, 100, 50, 1.0);
        native.agent = Some("build".into());
        let mut floor = make_msg(0, 400, 200, 4.0);
        let floor_key = "local-recovery:daily:claude:2025-01-15".to_string();
        floor.session_id = floor_key.clone().into();
        floor.dedup_key = Some(floor_key);
        floor.date = native.date.clone();
        floor.agent = Some("Recovered daily aggregate (component split estimated)".into());
        assert!(tokscale_core::recovery::is_daily(&floor));

        let usage = loader
            .aggregate_messages(vec![native, floor], &GroupBy::Model)
            .unwrap();

        let daily_input: u64 = usage.daily.iter().map(|d| d.tokens.input).sum();
        assert_eq!(daily_input, 500, "Daily must include the floor");
        assert_eq!(
            usage.monthly[0].tokens.input, 500,
            "Monthly derives from Daily"
        );
        let model_input: u64 = usage.models.iter().map(|m| m.tokens.input).sum();
        assert_eq!(model_input, 500, "Models must agree with Daily");
        let project_input: u64 = usage.projects.iter().map(|p| p.tokens.input).sum();
        assert_eq!(project_input, 500, "Projects must agree with Daily");
        assert_eq!(usage.models.iter().map(|m| m.session_count).sum::<u32>(), 1);
        assert_eq!(
            usage.projects.iter().map(|p| p.session_count).sum::<u32>(),
            1
        );

        assert_eq!(usage.sessions.len(), 1, "the floor is not a session");
        assert_eq!(usage.agents.len(), 1, "the floor is not an agent");
        assert_eq!(usage.agents[0].agent, "Build");
        let hourly_input: u64 = usage.hourly.iter().map(|h| h.tokens.input).sum();
        assert_eq!(hourly_input, 100, "a day-level fill has no hour");
        let minutely_input: u64 = usage.minutely.iter().map(|m| m.tokens.input).sum();
        assert_eq!(minutely_input, 100, "a day-level fill has no minute");
    }

    #[test]
    fn test_aggregate_monthly_sorts_descending() {
        let daily = vec![
            daily_usage(
                NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(),
                100,
                50,
                1.0,
                1,
            ),
            daily_usage(
                NaiveDate::from_ymd_opt(2026, 5, 1).unwrap(),
                200,
                100,
                2.0,
                1,
            ),
        ];

        let monthly = aggregate_monthly_from_daily(&daily);
        assert_eq!(monthly[0].month, "2026-05");
        assert_eq!(monthly[1].month, "2026-03");
    }
}

#[cfg(test)]
mod subagent_rollup_tests {
    use super::*;

    fn session_message(id: &str, parent: Option<&str>, n: i64) -> UnifiedMessage {
        let mut m = UnifiedMessage::new(
            "omp",
            "gpt-5",
            "openai",
            id,
            1_735_689_600_000 + n * 1000,
            tokscale_core::TokenBreakdown {
                input: n,
                output: n * 2,
                cache_read: n * 3,
                cache_write: n * 4,
                cache_write_1h: n,
                reasoning: n * 5,
            },
            n as f64 * 0.25,
        );
        m.parent_session_id = parent.map(tokscale_core::SharedStr::from);
        m.is_turn_start = true;
        m
    }

    fn assert_rollup_usage_conserved(u: &UsageData) {
        for field in [0, 1, 2, 3, 4] {
            let sum = |rows: &[SessionUsage]| -> u64 {
                rows.iter()
                    .map(|r| match field {
                        0 => r.tokens.input,
                        1 => r.tokens.output,
                        2 => r.tokens.cache_read,
                        3 => r.tokens.cache_write,
                        _ => r.tokens.reasoning,
                    })
                    .sum()
            };
            assert_eq!(
                sum(&u.sessions),
                sum(&u.sessions_rolled),
                "token bucket {field} must be conserved"
            );
        }
        let cost = |rows: &[SessionUsage]| rows.iter().map(|s| s.cost).sum::<f64>();
        assert_eq!(cost(&u.sessions), cost(&u.sessions_rolled));
        assert_eq!(
            u.sessions.iter().map(|s| s.message_count).sum::<u32>(),
            u.sessions_rolled
                .iter()
                .map(|s| s.message_count)
                .sum::<u32>()
        );
        assert_eq!(
            u.sessions.iter().map(|s| s.turn_count).sum::<u32>(),
            u.sessions_rolled.iter().map(|s| s.turn_count).sum::<u32>()
        );
    }

    #[test]
    fn rollup_conserves_all_buckets_across_deep_chains_and_message_order() {
        for offset in 0..100 {
            let mut messages = vec![
                session_message("root", None, 1),
                session_message("mid", Some("root"), 2),
                session_message("leaf", Some("mid"), 3),
                session_message("twig", Some("leaf"), 4),
                session_message("sibling", Some("root"), 5),
                session_message("other", None, 6),
            ];
            messages[0].session_title = Some("Owner".into());
            messages[1].session_title = Some("Child".into());
            messages.rotate_left(offset % 6);
            let u = DataLoader::new(None)
                .aggregate_messages(messages, &GroupBy::Model)
                .unwrap();
            assert_rollup_usage_conserved(&u);
            assert_eq!(u.sessions_rolled.len(), 2);
            let root = u
                .sessions_rolled
                .iter()
                .find(|s| s.session_id == "root")
                .unwrap();
            assert_eq!(root.subagent_count, 4);
            assert_eq!(root.title.as_deref(), Some("Owner"));
        }
    }

    #[test]
    fn rollup_preserves_usage_for_cyclic_and_self_parent_links() {
        for _ in 0..100 {
            let u = DataLoader::new(None)
                .aggregate_messages(
                    vec![
                        session_message("a", Some("b"), 1),
                        session_message("b", Some("a"), 2),
                        session_message("leaf", Some("a"), 3),
                        session_message("self", Some("self"), 4),
                    ],
                    &GroupBy::Model,
                )
                .unwrap();
            assert_rollup_usage_conserved(&u);
        }
    }
}
