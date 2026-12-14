//! TUI data caching for instant startup.
//!
//! This module provides disk-based caching for TUI data to enable instant UI display
//! while fresh data loads in the background (matching TypeScript implementation behavior).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokscale_core::{sessions, GroupBy, ModelPerformance};

use crate::ClientFilter;

use super::data::{
    aggregate_monthly_from_daily, build_contribution_graph_for_today, stats_needs_separate_daily,
    AgentUsage, ContributionDay, DailyModelInfo, DailySourceInfo, DailyUsage, GraphData,
    HourlyModelInfo, HourlySourceUsage, HourlyUsage, ModelUsage, StatsWindow, TokenBreakdown,
    UsageData,
};

/// Cache staleness threshold: 5 minutes (matches TS implementation)
const CACHE_STALE_THRESHOLD_MS: u64 = 5 * 60 * 1000;
const CACHE_SCHEMA_VERSION: u32 = 12;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheReportScope {
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub until: Option<String>,
    #[serde(default)]
    pub year: Option<String>,
}

impl CacheReportScope {
    pub fn new(since: Option<String>, until: Option<String>, year: Option<String>) -> Self {
        Self { since, until, year }
    }
}

/// Single source of truth for the `group_by` value used to key the TUI
/// cache. The cache file's `groupBy` field is compared verbatim against
/// this on load (`cache.rs::load_cache`), so any code path that writes
/// the cache — most importantly the detached `warm-tui-cache` subprocess
/// fired after `tokscale submit` — must use this exact value, NOT
/// `GroupBy::default()`.
///
/// Historical bug: the warm-tui-cache writer keyed on `GroupBy::default()`
/// (= `ClientModel`) while the TUI loaded with the hard-coded
/// `GroupBy::Model`, so every submit silently invalidated the next TUI
/// launch's cache and the "show cached data while refreshing" contract
/// never triggered. Anchoring both ends on this constant prevents the
/// two from drifting again — change here ⇒ change everywhere.
///
/// The value matches the TUI's runtime default (`App.group_by` in
/// `app.rs`) so swapping `GroupBy::Model` → `TUI_DEFAULT_GROUP_BY` is
/// purely a refactor with no user-visible presentation change.
pub const TUI_DEFAULT_GROUP_BY: GroupBy = GroupBy::Model;

/// Get the cache directory path
/// Uses `~/.cache/tokscale/` to match TypeScript implementation for cache sharing
fn cache_dir() -> Option<PathBuf> {
    Some(crate::paths::get_cache_dir())
}

/// Get the cache file path
fn cache_file() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("tui-data-cache.json"))
}

fn legacy_cache_files() -> Vec<PathBuf> {
    if crate::paths::is_config_dir_overridden() {
        return Vec::new();
    }

    crate::paths::legacy_dot_cache_tokscale_dir()
        .map(|dir| vec![dir.join("tui-data-cache.json")])
        .unwrap_or_default()
}

/// Cached TUI data structure (serializable)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedTUIData {
    #[serde(default)]
    schema_version: u32,
    /// `parser_generation()` at write time.
    ///
    /// `schema_version` covers the shape of this file; this covers the shape of
    /// the *numbers inside it*. A parser fix changes totals without changing
    /// either the file layout or any of the keys below, so without this a
    /// pre-fix aggregate is indistinguishable from a current one.
    ///
    /// Defaults to 0 for files written before this field existed, which never
    /// matches a real generation, so those are rebuilt once.
    #[serde(default)]
    parser_generation: u64,
    /// Exact non-parser input that can change Codex archive results while the
    /// parser implementation stays the same. Zero makes pre-field caches miss.
    #[serde(default)]
    codex_max_decoded_bytes: u64,
    /// Credential/cache scope used for Capy totals. `None` when Capy was not
    /// enabled for this aggregate.
    #[serde(default)]
    capy_scope_identity: Option<String>,
    /// Credential/cache scope used for Devin Cloud totals. `None` when Devin
    /// Cloud was not enabled for this aggregate.
    #[serde(default)]
    devin_cloud_scope_identity: Option<String>,
    /// Credential/cache scope used for Factory Cloud totals. `None` when Factory
    /// Cloud was not enabled for this aggregate.
    #[serde(default)]
    factory_cloud_scope_identity: Option<String>,
    timestamp: u64,
    enabled_clients: Vec<String>,
    #[serde(default)]
    include_synthetic: bool,
    #[serde(default)]
    group_by: Option<String>,
    #[serde(default)]
    report_scope: CacheReportScope,
    data: CachedUsageData,
}

/// Serializable version of UsageData
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedUsageData {
    models: Vec<CachedModelUsage>,
    #[serde(default)]
    agents: Vec<CachedAgentUsage>,
    daily: Vec<CachedDailyUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stats_daily: Option<Vec<CachedDailyUsage>>,
    #[serde(default)]
    hourly: Vec<CachedHourlyUsage>,
    graph: Option<CachedGraphData>,
    total_tokens: u64,
    #[serde(default)]
    undated_tokens: u64,
    total_cost: f64,
    current_streak: u32,
    longest_streak: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedTokenBreakdown {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    reasoning: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cache_hit_rate_incomplete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedModelUsage {
    model: String,
    #[serde(default)]
    color_key: String,
    provider: String,
    client: String,
    #[serde(default)]
    workspace_key: Option<String>,
    #[serde(default)]
    workspace_label: Option<String>,
    #[serde(default)]
    machine: Option<String>,
    tokens: CachedTokenBreakdown,
    cost: f64,
    #[serde(default)]
    performance: ModelPerformance,
    session_count: u32,
    #[serde(default)]
    group_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedAgentUsage {
    agent: String,
    clients: String,
    tokens: CachedTokenBreakdown,
    cost: f64,
    message_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedDailyModelInfo {
    #[serde(default)]
    client: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    color_key: String,
    tokens: CachedTokenBreakdown,
    cost: f64,
    #[serde(default)]
    messages: u64,
    #[serde(default)]
    performance: ModelPerformance,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedDailySourceInfo {
    tokens: CachedTokenBreakdown,
    cost: f64,
    models: Vec<(String, CachedDailyModelInfo)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedDailyUsage {
    date: String, // NaiveDate serialized as string
    tokens: CachedTokenBreakdown,
    cost: f64,
    #[serde(default)]
    models: Vec<(String, CachedDailyModelInfo)>,
    #[serde(default)]
    source_breakdown: Vec<(String, CachedDailySourceInfo)>,
    #[serde(default)]
    message_count: u32,
    #[serde(default)]
    turn_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedHourlyModelInfo {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    color_key: String,
    tokens: CachedTokenBreakdown,
    cost: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedHourlySourceUsage {
    tokens: CachedTokenBreakdown,
    cost: f64,
    message_count: u32,
    turn_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedHourlyUsage {
    datetime: String, // NaiveDateTime as "YYYY-MM-DD HH:MM:SS"
    tokens: CachedTokenBreakdown,
    cost: f64,
    clients: Vec<String>,
    models: Vec<(String, CachedHourlyModelInfo)>,
    // Both fields are required. Older hourly rows cannot populate the
    // expanded table or answer client/model filters until the next scan.
    source_breakdown: BTreeMap<String, CachedHourlySourceUsage>,
    client_model_tokens: BTreeMap<String, BTreeMap<String, u64>>,
    #[serde(default)]
    message_count: u32,
    #[serde(default)]
    turn_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedContributionDay {
    date: String,
    tokens: u64,
    cost: f64,
    intensity: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedGraphData {
    weeks: Vec<Vec<Option<CachedContributionDay>>>,
}

// Conversion implementations

impl From<&TokenBreakdown> for CachedTokenBreakdown {
    fn from(t: &TokenBreakdown) -> Self {
        Self {
            input: t.input,
            output: t.output,
            cache_read: t.cache_read,
            cache_write: t.cache_write,
            reasoning: t.reasoning,
            cache_hit_rate_incomplete: t.cache_hit_rate_incomplete,
        }
    }
}

impl From<CachedTokenBreakdown> for TokenBreakdown {
    fn from(t: CachedTokenBreakdown) -> Self {
        Self {
            input: t.input,
            output: t.output,
            cache_read: t.cache_read,
            cache_write: t.cache_write,
            reasoning: t.reasoning,
            cache_hit_rate_incomplete: t.cache_hit_rate_incomplete,
        }
    }
}

impl From<&ModelUsage> for CachedModelUsage {
    fn from(m: &ModelUsage) -> Self {
        Self {
            model: m.model.clone(),
            color_key: m.color_key.clone(),
            provider: m.provider.clone(),
            client: m.client.clone(),
            workspace_key: m.workspace_key.clone(),
            workspace_label: m.workspace_label.clone(),
            machine: m.machine.clone(),
            tokens: (&m.tokens).into(),
            cost: m.cost,
            performance: m.performance.clone(),
            session_count: m.session_count,
            group_key: m.group_key.clone(),
        }
    }
}

impl From<CachedModelUsage> for ModelUsage {
    fn from(m: CachedModelUsage) -> Self {
        let color_key = if m.color_key.is_empty() {
            m.model.clone()
        } else {
            m.color_key
        };
        Self {
            model: m.model,
            color_key,
            provider: m.provider,
            client: m.client,
            workspace_key: m.workspace_key,
            workspace_label: m.workspace_label,
            machine: m.machine,
            tokens: m.tokens.into(),
            cost: m.cost,
            performance: m.performance,
            session_count: m.session_count,
            group_key: m.group_key,
            daily: Vec::new(),
        }
    }
}

impl From<&AgentUsage> for CachedAgentUsage {
    fn from(a: &AgentUsage) -> Self {
        Self {
            agent: a.agent.clone(),
            clients: a.clients.clone(),
            tokens: (&a.tokens).into(),
            cost: a.cost,
            message_count: a.message_count,
        }
    }
}

impl From<CachedAgentUsage> for AgentUsage {
    fn from(a: CachedAgentUsage) -> Self {
        Self {
            agent: a.agent,
            clients: a.clients,
            tokens: a.tokens.into(),
            cost: a.cost,
            message_count: a.message_count,
        }
    }
}

impl From<&DailyModelInfo> for CachedDailyModelInfo {
    fn from(d: &DailyModelInfo) -> Self {
        Self {
            client: String::new(),
            provider: d.provider.clone(),
            display_name: d.display_name.clone(),
            color_key: d.color_key.clone(),
            tokens: (&d.tokens).into(),
            cost: d.cost,
            messages: d.messages,
            performance: d.performance.clone(),
        }
    }
}

fn daily_model_info_from_cached(key: &str, value: CachedDailyModelInfo) -> DailyModelInfo {
    let display_name = if value.display_name.is_empty() {
        key.to_string()
    } else {
        value.display_name
    };
    let color_key = if value.color_key.is_empty() {
        display_name
            .rsplit_once(" / ")
            .map(|(_, base_model)| base_model.to_string())
            .unwrap_or_else(|| display_name.clone())
    } else {
        value.color_key
    };

    DailyModelInfo {
        provider: value.provider,
        display_name,
        color_key,
        tokens: value.tokens.into(),
        cost: value.cost,
        messages: value.messages,
        performance: value.performance,
    }
}

impl From<&DailySourceInfo> for CachedDailySourceInfo {
    fn from(source: &DailySourceInfo) -> Self {
        Self {
            tokens: (&source.tokens).into(),
            cost: source.cost,
            models: source
                .models
                .iter()
                .map(|(key, value)| (key.clone(), value.into()))
                .collect(),
        }
    }
}

impl From<CachedDailySourceInfo> for DailySourceInfo {
    fn from(source: CachedDailySourceInfo) -> Self {
        Self {
            tokens: source.tokens.into(),
            cost: source.cost,
            models: source
                .models
                .into_iter()
                .map(|(key, value)| {
                    let model_info = daily_model_info_from_cached(&key, value);
                    (key, model_info)
                })
                .collect(),
        }
    }
}

impl From<&HourlyModelInfo> for CachedHourlyModelInfo {
    fn from(h: &HourlyModelInfo) -> Self {
        Self {
            provider: h.provider.clone(),
            display_name: h.display_name.clone(),
            color_key: h.color_key.clone(),
            tokens: (&h.tokens).into(),
            cost: h.cost,
        }
    }
}

fn hourly_model_info_from_cached(key: &str, value: CachedHourlyModelInfo) -> HourlyModelInfo {
    let display_name = if value.display_name.is_empty() {
        key.to_string()
    } else {
        value.display_name
    };
    let color_key = if value.color_key.is_empty() {
        display_name
            .rsplit_once(" / ")
            .map(|(_, base_model)| base_model.to_string())
            .unwrap_or_else(|| display_name.clone())
    } else {
        value.color_key
    };

    HourlyModelInfo {
        provider: value.provider,
        display_name,
        color_key,
        tokens: value.tokens.into(),
        cost: value.cost,
    }
}

impl From<&HourlyUsage> for CachedHourlyUsage {
    fn from(h: &HourlyUsage) -> Self {
        Self {
            datetime: h.datetime.format("%Y-%m-%d %H:%M:%S").to_string(),
            tokens: (&h.tokens).into(),
            cost: h.cost,
            clients: h.clients.iter().cloned().collect(),
            models: h
                .models
                .iter()
                .map(|(k, v)| (k.clone(), v.into()))
                .collect(),
            source_breakdown: h
                .source_breakdown
                .iter()
                .map(|(name, source)| {
                    (
                        name.clone(),
                        CachedHourlySourceUsage {
                            tokens: (&source.tokens).into(),
                            cost: source.cost,
                            message_count: source.message_count,
                            turn_count: source.turn_count,
                        },
                    )
                })
                .collect(),
            client_model_tokens: h.client_model_tokens.clone(),
            message_count: h.message_count,
            turn_count: h.turn_count,
        }
    }
}

impl TryFrom<CachedHourlyUsage> for HourlyUsage {
    type Error = chrono::ParseError;

    fn try_from(h: CachedHourlyUsage) -> Result<Self, Self::Error> {
        use chrono::NaiveDateTime;
        Ok(Self {
            datetime: NaiveDateTime::parse_from_str(&h.datetime, "%Y-%m-%d %H:%M:%S")?,
            tokens: h.tokens.into(),
            cost: h.cost,
            clients: h.clients.into_iter().collect(),
            models: h
                .models
                .into_iter()
                .map(|(key, value)| {
                    let model_info = hourly_model_info_from_cached(&key, value);
                    (key, model_info)
                })
                .collect(),
            source_breakdown: h
                .source_breakdown
                .into_iter()
                .map(|(name, source)| {
                    (
                        name,
                        HourlySourceUsage {
                            tokens: source.tokens.into(),
                            cost: source.cost,
                            message_count: source.message_count,
                            turn_count: source.turn_count,
                        },
                    )
                })
                .collect(),
            client_model_tokens: h.client_model_tokens,
            message_count: h.message_count,
            turn_count: h.turn_count,
        })
    }
}

impl From<&DailyUsage> for CachedDailyUsage {
    fn from(d: &DailyUsage) -> Self {
        Self {
            date: d.date.to_string(),
            tokens: (&d.tokens).into(),
            cost: d.cost,
            models: Vec::new(),
            source_breakdown: d
                .source_breakdown
                .iter()
                .map(|(key, value)| (key.clone(), value.into()))
                .collect(),
            message_count: d.message_count,
            turn_count: d.turn_count,
        }
    }
}

impl TryFrom<CachedDailyUsage> for DailyUsage {
    type Error = chrono::ParseError;

    fn try_from(d: CachedDailyUsage) -> Result<Self, Self::Error> {
        use chrono::NaiveDate;

        let source_breakdown = if d.source_breakdown.is_empty() {
            let mut legacy_sources: BTreeMap<String, DailySourceInfo> = BTreeMap::new();
            for (key, value) in d.models {
                let client = if value.client.is_empty() {
                    "unknown".to_string()
                } else {
                    value.client.clone()
                };
                let model_info = daily_model_info_from_cached(&key, value);
                let source = legacy_sources
                    .entry(client)
                    .or_insert_with(|| DailySourceInfo {
                        tokens: TokenBreakdown::default(),
                        cost: 0.0,
                        models: BTreeMap::new(),
                    });
                source.tokens.merge(&model_info.tokens);
                source.cost += model_info.cost;
                source.models.insert(key, model_info);
            }
            legacy_sources
        } else {
            d.source_breakdown
                .into_iter()
                .map(|(key, value)| (key, value.into()))
                .collect()
        };

        Ok(Self {
            date: NaiveDate::parse_from_str(&d.date, "%Y-%m-%d")?,
            tokens: d.tokens.into(),
            cost: d.cost,
            source_breakdown,
            message_count: d.message_count,
            turn_count: d.turn_count,
        })
    }
}

impl From<&ContributionDay> for CachedContributionDay {
    fn from(c: &ContributionDay) -> Self {
        Self {
            date: c.date.to_string(),
            tokens: c.tokens,
            cost: c.cost,
            intensity: c.intensity,
        }
    }
}

impl From<&GraphData> for CachedGraphData {
    fn from(g: &GraphData) -> Self {
        Self {
            weeks: g
                .weeks
                .iter()
                .map(|week| {
                    week.iter()
                        .map(|day| day.as_ref().map(|d| d.into()))
                        .collect()
                })
                .collect(),
        }
    }
}

impl From<&UsageData> for CachedUsageData {
    fn from(u: &UsageData) -> Self {
        Self {
            models: u.models.iter().map(|m| m.into()).collect(),
            agents: u.agents.iter().map(|a| a.into()).collect(),
            daily: u.daily.iter().map(|d| d.into()).collect(),
            stats_daily: u
                .stats_daily
                .as_ref()
                .map(|days| days.iter().map(Into::into).collect()),
            hourly: u.hourly.iter().map(|h| h.into()).collect(),
            graph: u.graph.as_ref().map(|g| g.into()),
            total_tokens: u.total_tokens,
            undated_tokens: u.undated_tokens,
            total_cost: u.total_cost,
            current_streak: u.current_streak,
            longest_streak: u.longest_streak,
        }
    }
}

impl TryFrom<CachedUsageData> for UsageData {
    type Error = chrono::ParseError;

    fn try_from(u: CachedUsageData) -> Result<Self, Self::Error> {
        let daily: Result<Vec<DailyUsage>, _> = u.daily.into_iter().map(|d| d.try_into()).collect();
        let hourly: Result<Vec<HourlyUsage>, _> =
            u.hourly.into_iter().map(|h| h.try_into()).collect();
        let daily = daily?;
        // The persisted calendar may come from yesterday or from the older,
        // Sunday-extended window. Rebuild it from the cached daily aggregates.
        let stats_window = StatsWindow::default();
        let graph = (u.graph.is_some() || !daily.is_empty())
            .then(|| build_contribution_graph_for_today(&daily, stats_window.end));
        let (current_streak, longest_streak) = stats_window.streaks(&daily);
        let monthly = aggregate_monthly_from_daily(&daily);

        Ok(Self {
            factory_subscription_owner: None,
            models: u.models.into_iter().map(|m| m.into()).collect(),
            agents: normalize_cached_agents(u.agents),
            daily,
            stats_daily: u
                .stats_daily
                .map(|days| {
                    days.into_iter()
                        .map(TryInto::try_into)
                        .collect::<Result<_, _>>()
                })
                .transpose()?,
            hourly: hourly?,
            // Minutely data is recomputed on each load (high cardinality,
            // not worth round-tripping through the on-disk cache); the
            // first foreground refresh after cache hit will populate it.
            minutely: Vec::new(),
            monthly,
            // Sessions are recomputed on each load (high cardinality, not
            // worth round-tripping through the on-disk cache); the first
            // foreground refresh after cache hit will populate it. The
            // subagent-rolled variant is derived in the same aggregation
            // pass, so it is excluded here too.
            sessions: Vec::new(),
            // Projects follow the sessions/minutely precedent: recomputed on
            // each load so the cache schema does not need a version bump; the
            // first background refresh after cache hit will populate them.
            projects: Vec::new(),
            sessions_rolled: Vec::new(),
            graph,
            stats_window,
            total_tokens: u.total_tokens,
            undated_tokens: u.undated_tokens,
            total_cost: u.total_cost,
            loading: false,
            error: None,
            current_streak,
            longest_streak,
        })
    }
}

fn normalize_cached_agents(agents: Vec<CachedAgentUsage>) -> Vec<AgentUsage> {
    let mut merged: BTreeMap<String, AgentUsage> = BTreeMap::new();
    let mut clients_by_agent: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for cached in agents {
        let normalized_agent = normalize_cached_agent_name(&cached.agent, &cached.clients);
        let entry = merged
            .entry(normalized_agent.clone())
            .or_insert_with(|| AgentUsage {
                agent: normalized_agent.clone(),
                clients: String::new(),
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                message_count: 0,
            });

        let tokens: TokenBreakdown = cached.tokens.into();
        entry.tokens.merge(&tokens);
        entry.cost += cached.cost;
        entry.message_count = entry.message_count.saturating_add(cached.message_count);

        let client_set = clients_by_agent.entry(normalized_agent).or_default();
        for client in cached
            .clients
            .split(", ")
            .filter(|client| !client.is_empty())
        {
            client_set.insert(client.to_string());
        }
    }

    let mut agents = merged.into_values().collect::<Vec<_>>();
    for agent in &mut agents {
        if let Some(clients) = clients_by_agent.get(&agent.agent) {
            agent.clients = clients.iter().cloned().collect::<Vec<_>>().join(", ");
        }
    }
    agents
}

fn normalize_cached_agent_name(agent: &str, clients: &str) -> String {
    // Mirror the per-client normalization in `tui::data` (see the `msg.agent`
    // branch there): copilot and opencode agent ids use bespoke normalizers,
    // everything else falls back to the generic one. Keep these two in sync.
    let has_client = |name: &str| clients.split(", ").any(|client| client == name);
    if has_client("opencode") {
        sessions::normalize_opencode_agent_name(agent)
    } else if has_client("copilot") {
        sessions::normalize_copilot_agent_name(agent)
    } else {
        sessions::normalize_agent_name(agent)
    }
}

/// Result of loading the TUI cache — combines staleness check with data loading
/// to avoid double file I/O (previously is_cache_stale + load_cached_data both parsed the file).
pub enum CacheResult {
    /// Cache exists, is fresh (within TTL), and clients match exactly
    Fresh(UsageData),
    /// Cache exists and clients match (exact or subset), but needs background refresh
    Stale(UsageData),
    /// Cache missing, unreadable, unparseable, or clients don't match
    Miss,
}

/// How the cached client set relates to the currently enabled client set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientMatch {
    /// Cached clients are exactly the currently enabled clients
    Exact,
    /// Cached clients are a strict subset of the currently enabled clients.
    /// The cached data is still valid — it just doesn't cover the new clients yet.
    Subset,
    /// No usable overlap (superset, disjoint, or synthetic flag mismatch)
    Mismatch,
}
fn capy_scope_identity(enabled_clients: &HashSet<ClientFilter>) -> Option<String> {
    enabled_clients.contains(&ClientFilter::Capy).then(|| {
        let usage = crate::capy::get_capy_cache_dir().join("usage.json");
        tokscale_core::sessions::capy::report_scope_identity(&usage)
    })
}

fn devin_cloud_scope_identity(enabled_clients: &HashSet<ClientFilter>) -> Option<String> {
    enabled_clients
        .contains(&ClientFilter::DevinCloud)
        .then(|| {
            let usage = crate::devin_cloud::get_devin_cloud_cache_dir().join("usage.json");
            tokscale_core::sessions::devin_cloud::report_scope_identity(&usage)
        })
}

fn factory_cloud_scope_identity(enabled_clients: &HashSet<ClientFilter>) -> Option<String> {
    enabled_clients
        .contains(&ClientFilter::FactoryCloud)
        .then(|| {
            let usage = crate::factory_cloud::get_factory_cloud_cache_dir().join("usage.json");
            // Older snapshots may have been relabeled after scanning. This
            // namespace contains only aggregates without subscription rows.
            format!(
                "analytics-only:{}",
                sessions::factory_cloud::report_scope_identity(&usage)
            )
        })
}

/// Load cached TUI data from disk with a single read/parse.
/// Returns Fresh/Stale/Miss so the caller can decide whether to
/// display cached data immediately and/or trigger a background refresh.
///
/// `enabled_clients` is the unified `HashSet<ClientFilter>` (Synthetic
/// included as a set member). The on-disk format keeps the legacy
/// `(enabled_clients: Vec<String>, include_synthetic: bool)` shape so
/// existing user caches keep working across upgrades — projection
/// happens here.
pub fn load_cache(
    enabled_clients: &HashSet<ClientFilter>,
    group_by: &GroupBy,
    report_scope: &CacheReportScope,
) -> CacheResult {
    let Some(cache_path) = cache_file() else {
        return CacheResult::Miss;
    };
    let Some(cached) = read_cached_payload(&cache_path, &legacy_cache_files()) else {
        return CacheResult::Miss;
    };
    classify_cached_payload(cached, enabled_clients, group_by, report_scope)
}

/// Decide whether a payload that was already read off disk is usable, and how
/// stale it is. Besides the current clock, Capy-enabled classification reads
/// the active credential environment and the bounded identity prefix on disk;
/// tests redirect those process-global inputs.
fn classify_cached_payload(
    cached: CachedTUIData,
    enabled_clients: &HashSet<ClientFilter>,
    group_by: &GroupBy,
    report_scope: &CacheReportScope,
) -> CacheResult {
    if cached.schema_version > CACHE_SCHEMA_VERSION {
        return CacheResult::Miss;
    }
    // Miss, not Stale. Everything below can still hand back `Stale`, and
    // `decide_initial_data` paints `Stale` exactly like `Fresh` -- so treating a
    // parser change as merely stale would show the pre-fix totals anyway, which
    // is the whole thing this guards against.
    if cached.parser_generation != tokscale_core::parser_generation()
        || cached.codex_max_decoded_bytes
            != tokscale_core::sessions::codex::max_codex_archive_bytes()
        || cached.capy_scope_identity != capy_scope_identity(enabled_clients)
        || cached.devin_cloud_scope_identity != devin_cloud_scope_identity(enabled_clients)
        || cached.factory_cloud_scope_identity != factory_cloud_scope_identity(enabled_clients)
    {
        return CacheResult::Miss;
    }
    let schema_outdated = cached.schema_version < CACHE_SCHEMA_VERSION;
    let cached_group_by = cached
        .group_by
        .as_deref()
        .and_then(|value: &str| value.parse::<GroupBy>().ok());
    if schema_outdated && cached_group_by.is_none() {
        return CacheResult::Miss;
    }

    if cached_group_by.as_ref() != Some(group_by) {
        return CacheResult::Miss;
    }

    // Older caches still contain exact Stats rows for the default grouping.
    // Other groupings need a fresh load before they can offer harness filters.
    if stats_needs_separate_daily(group_by) && cached.data.stats_daily.is_none() {
        return CacheResult::Miss;
    }

    if &cached.report_scope != report_scope {
        return CacheResult::Miss;
    }

    // Check how cached clients relate to enabled clients
    let client_match = check_client_match(
        enabled_clients,
        &cached.enabled_clients,
        cached.include_synthetic,
    );

    if client_match == ClientMatch::Mismatch {
        return CacheResult::Miss;
    }
    // Convert cached data to UsageData
    let data = match cached.data.try_into() {
        Ok(d) => d,
        Err(_) => return CacheResult::Miss,
    };

    if schema_outdated || client_match == ClientMatch::Subset {
        return CacheResult::Stale(data);
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let cache_age = now.saturating_sub(cached.timestamp);
    if cache_age > CACHE_STALE_THRESHOLD_MS {
        CacheResult::Stale(data)
    } else {
        CacheResult::Fresh(data)
    }
}

/// Read the cache payload, preferring the canonical path and falling back to
/// the pre-#470 locations only when the canonical file does not exist.
///
/// Split out of [`load_cache`] because the canonical path is not redirectable
/// in a test: on Windows `get_config_dir()` resolves through
/// `dirs::config_dir()` (`%APPDATA%`), which no environment variable can move,
/// while `legacy_dot_cache_tokscale_dir()` follows `$HOME`. A test that drove
/// this precedence through the environment therefore depended on whatever the
/// rest of the suite had left in the real `%APPDATA%\tokscale\cache`. Taking
/// both paths as arguments makes the ordering testable directly.
///
/// A canonical file that exists but fails to parse is NOT a reason to read a
/// legacy file: only `NotFound` opens the fallback.
fn read_cached_payload(primary: &Path, legacy: &[PathBuf]) -> Option<CachedTUIData> {
    match File::open(primary) {
        Ok(file) => serde_json::from_reader(BufReader::new(file)).ok(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => legacy.iter().find_map(|path| {
            let file = File::open(path).ok()?;
            serde_json::from_reader(BufReader::new(file)).ok()
        }),
        Err(_) => None,
    }
}

/// Determine how the cached client set relates to the currently enabled set.
///
/// - `Exact`    — same clients, same synthetic flag
/// - `Subset`   — cached clients ⊆ enabled clients (e.g. update added a new client),
///   and cached doesn't carry data the user doesn't want
/// - `Mismatch` — anything else (superset, disjoint, unwanted synthetic data)
///
/// Cached side stays in the legacy `(Vec<String>, bool)` shape so we can
/// read pre-refactor cache files without a migration step. Enabled side
/// is the new unified `HashSet<ClientFilter>`.
fn check_client_match(
    enabled_clients: &HashSet<ClientFilter>,
    cached_clients: &[String],
    cached_include_synthetic: bool,
) -> ClientMatch {
    let include_synthetic = enabled_clients.contains(&ClientFilter::Synthetic);

    // If cache has synthetic data but user doesn't want it → mismatch
    // (showing unwanted data is worse than a cache miss)
    if cached_include_synthetic && !include_synthetic {
        return ClientMatch::Mismatch;
    }

    // Every cached client must exist in the enabled set. Compare on the
    // canonical lowercase id so we don't have to round-trip through
    // ClientId for clients that map 1:1.
    for cached_client_str in cached_clients {
        let in_enabled = enabled_clients
            .iter()
            .any(|f| f.as_filter_str() == cached_client_str);
        if !in_enabled {
            return ClientMatch::Mismatch;
        }
    }

    // Exact match requires same set membership on BOTH sides:
    //   |enabled non-synthetic| == |cached_clients|  AND
    //   include_synthetic == cached_include_synthetic
    let enabled_non_synthetic = enabled_clients.len() - usize::from(include_synthetic);
    let same_size = enabled_non_synthetic == cached_clients.len();
    let same_synthetic = include_synthetic == cached_include_synthetic;

    if same_size && same_synthetic {
        ClientMatch::Exact
    } else {
        ClientMatch::Subset
    }
}

/// Save TUI data to disk cache.
///
/// On-disk schema keeps the legacy `(Vec<String> enabled_clients, bool
/// include_synthetic)` pair so caches written by older releases remain
/// readable across upgrades. We project the unified
/// `HashSet<ClientFilter>` here.
pub fn save_cached_data(
    data: &UsageData,
    enabled_clients: &HashSet<ClientFilter>,
    group_by: &GroupBy,
    report_scope: &CacheReportScope,
) {
    // The raw Factory cache retains owner evidence; the aggregated TUI cache
    // does not. Never restamp an in-flight subscription snapshot at save time.
    if data.factory_subscription_owner.is_some() {
        return;
    }
    let Some(cache_path) = cache_file() else {
        return;
    };

    // Ensure cache directory exists
    if let Some(dir) = cache_path.parent() {
        if fs::create_dir_all(dir).is_err() {
            return;
        }
    }

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    // Project unified set into the legacy on-disk shape.
    let include_synthetic = enabled_clients.contains(&ClientFilter::Synthetic);
    let mut clients_vec: Vec<String> = enabled_clients
        .iter()
        .filter(|f| !matches!(f, ClientFilter::Synthetic))
        .map(|f| f.as_filter_str().to_string())
        .collect();
    // Sort so the cache key is deterministic across runs / HashSet
    // iteration order — otherwise unrelated runs would invalidate each
    // other's caches just because the JSON ordering shuffled.
    clients_vec.sort();

    let cached = CachedTUIData {
        schema_version: CACHE_SCHEMA_VERSION,
        parser_generation: tokscale_core::parser_generation(),
        codex_max_decoded_bytes: tokscale_core::sessions::codex::max_codex_archive_bytes(),
        capy_scope_identity: capy_scope_identity(enabled_clients),
        devin_cloud_scope_identity: devin_cloud_scope_identity(enabled_clients),
        factory_cloud_scope_identity: factory_cloud_scope_identity(enabled_clients),
        timestamp,
        enabled_clients: clients_vec,
        include_synthetic,
        group_by: Some(group_by.to_string()),
        report_scope: report_scope.clone(),
        data: data.into(),
    };

    // INVARIANT: All cache writes use atomic temp-file rename. NEVER delete
    // the canonical cache file before writing — a partial save or process
    // crash between delete and rename would lose the cache. The temp-file
    // pattern makes corruption-on-crash impossible.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let temp_path = cache_path.with_file_name(format!(
        ".{}.{}.{:x}.tmp",
        cache_path
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("tui-data-cache.json"),
        std::process::id(),
        nanos
    ));
    let file = match File::create(&temp_path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let writer = BufWriter::new(file);

    if serde_json::to_writer(writer, &cached).is_ok() {
        let _ = tokscale_core::fs_atomic::replace_file(&temp_path, &cache_path);
    } else {
        let _ = fs::remove_file(&temp_path);
    }
}

#[cfg(test)]
mod tests {

    /// Stamps the current parser generation into a hand-written cache fixture.
    ///
    /// The fixtures below are raw JSON on purpose -- they pin legacy on-disk
    /// shapes that no current writer produces. `parserGeneration` is the one
    /// field that cannot be pinned: it is computed from every client's
    /// `parser_version`, so hardcoding it would make each of these files need
    /// editing on every parser bump. Tests that are about generation
    /// mismatch set it themselves instead of going through this.
    fn with_current_generation(json: &str) -> String {
        let mut value: serde_json::Value =
            serde_json::from_str(json).expect("fixture is valid JSON");
        value["parserGeneration"] = serde_json::json!(tokscale_core::parser_generation());
        value["codexMaxDecodedBytes"] =
            serde_json::json!(tokscale_core::sessions::codex::max_codex_archive_bytes());
        value.to_string()
    }
    use super::*;
    use serial_test::serial;
    use std::ffi::OsString;
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::{env, fs};
    use tempfile::TempDir;

    #[test]
    fn warm_start_rebuilds_the_calendar_and_streaks_from_dated_usage() {
        let window = StatsWindow::default();
        let day = DailyUsage {
            date: window.end,
            tokens: TokenBreakdown {
                input: 10,
                ..Default::default()
            },
            cost: 1.0,
            source_breakdown: Default::default(),
            message_count: 1,
            turn_count: 0,
        };
        let previously = window.end - chrono::Duration::days(364);
        let data = UsageData {
            graph: Some(build_contribution_graph_for_today(&[], previously)),
            daily: vec![
                day.clone(),
                DailyUsage {
                    date: previously,
                    ..day
                },
            ],
            current_streak: 90,
            longest_streak: 90,
            ..Default::default()
        };
        let restored: UsageData = CachedUsageData::from(&data).try_into().unwrap();
        assert_eq!(restored.stats_days().len(), 1);
        assert_eq!((restored.current_streak, restored.longest_streak), (1, 1));
        let cells: Vec<_> = restored
            .graph
            .as_ref()
            .unwrap()
            .weeks
            .iter()
            .flatten()
            .flatten()
            .collect();
        assert_eq!(cells.len(), 364);
        assert_eq!(cells.last().unwrap().date, restored.stats_window.end);
        assert_eq!(cells.iter().map(|day| day.tokens).sum::<u64>(), 10);
    }

    /// Redirect `$HOME` **and** the canonical cache dir at a scratch root.
    ///
    /// `$HOME` alone is not enough. `legacy_dot_cache_tokscale_dir()` follows
    /// `$HOME` on every platform, but `get_config_dir()` only does so on
    /// macOS/Linux; on Windows it resolves through `dirs::config_dir()`
    /// (`%APPDATA%`), which no environment variable can move. Every test here
    /// that writes `cache_file()` was therefore writing the runner's real
    /// `%APPDATA%\tokscale\cache\tui-data-cache.json` and leaking it into
    /// whichever test ran next. `TOKSCALE_CONFIG_DIR` is the one knob that
    /// moves the canonical path on all three platforms.
    ///
    /// Restoring on `Drop` rather than at the end of the test body matters for
    /// the same reason it does in `tokscale_core::paths::test_env`: a failing
    /// assertion panics before a manual restore runs and leaves `$HOME`
    /// pointing at a deleted `TempDir` for every later test in the process.
    /// That helper is `#[cfg(test)] pub(crate)` inside tokscale-core and is not
    /// reachable from this crate, hence the local copy.
    struct CacheEnv {
        home: Option<OsString>,
        config_dir: Option<OsString>,
        capy_api_key: Option<OsString>,
        devin_api_key: Option<OsString>,
        factory_api_key: Option<OsString>,
    }

    impl CacheEnv {
        fn capture() -> Self {
            Self {
                home: env::var_os("HOME"),
                config_dir: env::var_os("TOKSCALE_CONFIG_DIR"),
                capy_api_key: env::var_os("CAPY_API_KEY"),
                devin_api_key: env::var_os("DEVIN_API_KEY"),
                factory_api_key: env::var_os("FACTORY_API_KEY"),
            }
        }

        fn redirect(root: &Path) -> Self {
            let saved = Self::capture();
            unsafe {
                env::set_var("HOME", root);
                env::set_var("TOKSCALE_CONFIG_DIR", root.join("config"));
                env::remove_var("CAPY_API_KEY");
                env::remove_var("DEVIN_API_KEY");
                env::remove_var("FACTORY_API_KEY");
            }
            saved
        }
    }

    impl Drop for CacheEnv {
        fn drop(&mut self) {
            unsafe {
                match &self.home {
                    Some(value) => env::set_var("HOME", value),
                    None => env::remove_var("HOME"),
                }
                match &self.config_dir {
                    Some(value) => env::set_var("TOKSCALE_CONFIG_DIR", value),
                    None => env::remove_var("TOKSCALE_CONFIG_DIR"),
                }
                match &self.capy_api_key {
                    Some(value) => env::set_var("CAPY_API_KEY", value),
                    None => env::remove_var("CAPY_API_KEY"),
                }
                match &self.devin_api_key {
                    Some(value) => env::set_var("DEVIN_API_KEY", value),
                    None => env::remove_var("DEVIN_API_KEY"),
                }
                match &self.factory_api_key {
                    Some(value) => env::set_var("FACTORY_API_KEY", value),
                    None => env::remove_var("FACTORY_API_KEY"),
                }
            }
        }
    }

    /// Build a unified filter set. Pass `synthetic=true` to include
    /// `ClientFilter::Synthetic` as a set member (the new way to express
    /// "user has synthetic enabled").
    fn make_filters(filters: &[ClientFilter], synthetic: bool) -> HashSet<ClientFilter> {
        let mut set: HashSet<ClientFilter> = filters.iter().copied().collect();
        if synthetic {
            set.insert(ClientFilter::Synthetic);
        }
        set
    }

    fn cached_agent(agent: &str, clients: &str, total_seed: u64) -> CachedAgentUsage {
        CachedAgentUsage {
            agent: agent.to_string(),
            clients: clients.to_string(),
            tokens: CachedTokenBreakdown {
                input: total_seed,
                output: 1,
                cache_read: 2,
                cache_write: 3,
                reasoning: 4,
                cache_hit_rate_incomplete: false,
            },
            cost: total_seed as f64,
            message_count: 1,
        }
    }

    #[test]
    fn incomplete_cache_rate_survives_tui_cache_round_trip() {
        let tokens = TokenBreakdown {
            input: 100,
            cache_hit_rate_incomplete: true,
            ..TokenBreakdown::default()
        };
        let json = serde_json::to_string(&CachedTokenBreakdown::from(&tokens)).unwrap();
        let restored: CachedTokenBreakdown = serde_json::from_str(&json).unwrap();
        assert!(TokenBreakdown::from(restored).cache_hit_rate_incomplete);
    }

    #[test]
    fn test_normalize_cached_agents_merges_opencode_display_variants() {
        let agents = normalize_cached_agents(vec![
            cached_agent("Sisyphus", "opencode", 10),
            cached_agent("\u{200B} Sisyphus   -   Ultraworker", "opencode", 20),
            cached_agent(
                "\u{200B}\u{200B}\u{200B} Prometheus    Plan Builder",
                "opencode",
                30,
            ),
        ]);

        assert_eq!(agents.len(), 2);
        let sisyphus = agents
            .iter()
            .find(|agent| agent.agent == "Sisyphus")
            .unwrap();
        assert_eq!(sisyphus.clients, "opencode");
        assert_eq!(sisyphus.message_count, 2);
        assert_eq!(sisyphus.tokens.input, 30);
        assert!((sisyphus.cost - 30.0).abs() < f64::EPSILON);

        let prometheus = agents
            .iter()
            .find(|agent| agent.agent == "Prometheus")
            .unwrap();
        assert_eq!(prometheus.message_count, 1);
    }

    #[test]
    fn test_normalize_cached_agents_merges_copilot_display_variants() {
        // Copilot cached agent ids must go through normalize_copilot_agent_name
        // (mirroring tui::data). Without the copilot branch in
        // normalize_cached_agent_name, the raw "github.copilot.default" id would
        // be left untouched (generic normalizer titlecases it differently) and
        // would NOT merge with the "GitHub Copilot" display name.
        let agents = normalize_cached_agents(vec![
            cached_agent("github.copilot.default", "copilot", 10),
            cached_agent("GITHUB.COPILOT.DEFAULT", "copilot", 20),
        ]);

        assert_eq!(agents.len(), 1);
        let copilot = agents
            .iter()
            .find(|agent| agent.agent == "GitHub Copilot")
            .unwrap();
        assert_eq!(copilot.clients, "copilot");
        assert_eq!(copilot.message_count, 2);
        assert_eq!(copilot.tokens.input, 30);
    }

    // ── check_client_match ──────────────────────────────────────────

    #[test]
    fn test_exact_match() {
        let enabled = make_filters(&[ClientFilter::Claude, ClientFilter::Opencode], false);
        let cached = vec!["claude".to_string(), "opencode".to_string()];
        assert_eq!(
            check_client_match(&enabled, &cached, false),
            ClientMatch::Exact,
        );
    }

    #[test]
    fn test_subset_new_client_added() {
        // Simulates: update added Qwen, cache only has Claude + OpenCode
        let enabled = make_filters(
            &[
                ClientFilter::Claude,
                ClientFilter::Opencode,
                ClientFilter::Qwen,
            ],
            false,
        );
        let cached = vec!["claude".to_string(), "opencode".to_string()];
        assert_eq!(
            check_client_match(&enabled, &cached, false),
            ClientMatch::Subset,
        );
    }

    #[test]
    fn test_subset_synthetic_added() {
        // Cache was saved without synthetic, now user enables it
        let enabled = make_filters(&[ClientFilter::Claude], true);
        let cached = vec!["claude".to_string()];
        assert_eq!(
            check_client_match(&enabled, &cached, false),
            ClientMatch::Subset,
        );
    }

    #[test]
    fn test_mismatch_superset() {
        // Cache has more clients than enabled (user narrowed filter)
        let enabled = make_filters(&[ClientFilter::Claude], false);
        let cached = vec!["claude".to_string(), "opencode".to_string()];
        assert_eq!(
            check_client_match(&enabled, &cached, false),
            ClientMatch::Mismatch,
        );
    }

    #[test]
    fn test_mismatch_disjoint() {
        let enabled = make_filters(&[ClientFilter::Claude], false);
        let cached = vec!["opencode".to_string()];
        assert_eq!(
            check_client_match(&enabled, &cached, false),
            ClientMatch::Mismatch,
        );
    }

    #[test]
    fn test_mismatch_unwanted_synthetic() {
        // Cache has synthetic data but user doesn't want it
        let enabled = make_filters(&[ClientFilter::Claude], false);
        let cached = vec!["claude".to_string()];
        assert_eq!(
            check_client_match(&enabled, &cached, true),
            ClientMatch::Mismatch,
        );
    }

    #[test]
    fn test_exact_with_synthetic() {
        let enabled = make_filters(&[ClientFilter::Claude], true);
        let cached = vec!["claude".to_string()];
        assert_eq!(
            check_client_match(&enabled, &cached, true),
            ClientMatch::Exact,
        );
    }

    #[test]
    fn test_subset_both_new_client_and_synthetic() {
        // Update added new client AND user also enabled synthetic
        let enabled = make_filters(&[ClientFilter::Claude, ClientFilter::Qwen], true);
        let cached = vec!["claude".to_string()];
        assert_eq!(
            check_client_match(&enabled, &cached, false),
            ClientMatch::Subset,
        );
    }

    #[test]
    fn test_empty_cache_is_subset() {
        let enabled = make_filters(&[ClientFilter::Claude], false);
        let cached: Vec<String> = vec![];
        assert_eq!(
            check_client_match(&enabled, &cached, false),
            ClientMatch::Subset,
        );
    }

    #[test]
    fn a_cache_from_a_different_parser_generation_misses() {
        // The point of the field. A parser fix changes the totals without
        // changing the file layout, the group_by, the scope or the client set,
        // so every other check here passes and the pre-fix numbers get handed
        // back. Same payload as the fresh case, only the generation differs.
        let mut value: serde_json::Value =
            serde_json::from_str(&with_current_generation(LEGACY_FALLBACK_PAYLOAD)).unwrap();
        value["parserGeneration"] =
            serde_json::json!(tokscale_core::parser_generation().wrapping_add(1));

        let payload: CachedTUIData = serde_json::from_value(value).unwrap();
        let clients = make_filters(&[ClientFilter::Claude], false);
        let result = classify_cached_payload(
            payload,
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );
        assert!(
            matches!(result, CacheResult::Miss),
            "a stale parser generation must Miss, not Stale -- Stale is painted just like Fresh; got {}",
            other_variant_name(&result)
        );
    }

    #[test]
    #[serial]
    fn a_cache_from_another_capy_scope_misses() {
        let temp = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp.path());
        let capy_dir = crate::capy::get_capy_cache_dir();
        fs::create_dir_all(&capy_dir).unwrap();
        fs::write(
            capy_dir.join("usage.json"),
            r#"{"identity":"6b04be6a8213d6b1","items":[]}"#,
        )
        .unwrap();
        unsafe {
            env::set_var("CAPY_API_KEY", "capy_scope_a_synthetic");
        }

        let clients = make_filters(&[ClientFilter::Capy], false);
        let mut value: serde_json::Value =
            serde_json::from_str(&with_current_generation(LEGACY_FALLBACK_PAYLOAD)).unwrap();
        value["enabledClients"] = serde_json::json!(["capy"]);
        value["capyScopeIdentity"] = serde_json::json!(capy_scope_identity(&clients));
        let payload: CachedTUIData = serde_json::from_value(value).unwrap();
        let matching = classify_cached_payload(
            payload.clone(),
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );
        assert!(matches!(
            matching,
            CacheResult::Fresh(_) | CacheResult::Stale(_)
        ));

        unsafe {
            env::set_var("CAPY_API_KEY", "capy_scope_b_synthetic");
        }
        let result = classify_cached_payload(
            payload,
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );
        assert!(matches!(result, CacheResult::Miss));
    }

    #[test]
    #[serial]
    fn a_cache_from_another_devin_cloud_scope_misses() {
        let temp = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp.path());
        let devin_cloud_dir = crate::devin_cloud::get_devin_cloud_cache_dir();
        fs::create_dir_all(&devin_cloud_dir).unwrap();
        fs::write(
            devin_cloud_dir.join("usage.json"),
            r#"{"identity":"stale-devin-cloud-scope","items":[]}"#,
        )
        .unwrap();
        unsafe {
            env::set_var("DEVIN_API_KEY", "devin_cloud_scope_a_synthetic");
        }

        let clients = make_filters(&[ClientFilter::DevinCloud], false);
        let mut value: serde_json::Value =
            serde_json::from_str(&with_current_generation(LEGACY_FALLBACK_PAYLOAD)).unwrap();
        value["enabledClients"] = serde_json::json!(["devin-cloud"]);
        value["devinCloudScopeIdentity"] = serde_json::json!(devin_cloud_scope_identity(&clients));
        let payload: CachedTUIData = serde_json::from_value(value).unwrap();
        let matching = classify_cached_payload(
            payload.clone(),
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );
        assert!(matches!(
            matching,
            CacheResult::Fresh(_) | CacheResult::Stale(_)
        ));

        unsafe {
            env::set_var("DEVIN_API_KEY", "devin_cloud_scope_b_synthetic");
        }
        let result = classify_cached_payload(
            payload,
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );
        assert!(matches!(result, CacheResult::Miss));
    }

    #[test]
    #[serial]
    fn cache_env_restores_synthetic_devin_api_key() {
        // Regression: CacheEnv must save and restore DEVIN_API_KEY too, or a
        // scope test's synthetic B credential leaks into later tests.
        let previous = env::var_os("DEVIN_API_KEY");
        unsafe {
            env::set_var("DEVIN_API_KEY", "devin_api_key_sentinel");
        }
        {
            let temp = TempDir::new().unwrap();
            let _env = CacheEnv::redirect(temp.path());
            unsafe {
                env::set_var("DEVIN_API_KEY", "devin_cloud_scope_b_synthetic");
            }
            assert_eq!(
                env::var_os("DEVIN_API_KEY").as_deref(),
                Some(std::ffi::OsStr::new("devin_cloud_scope_b_synthetic"))
            );
        }
        assert_eq!(
            env::var_os("DEVIN_API_KEY").as_deref(),
            Some(std::ffi::OsStr::new("devin_api_key_sentinel")),
            "CacheEnv must restore the pre-test DEVIN_API_KEY"
        );
        unsafe {
            match &previous {
                Some(value) => env::set_var("DEVIN_API_KEY", value),
                None => env::remove_var("DEVIN_API_KEY"),
            }
        }
    }

    #[test]
    #[serial]
    fn factory_subscription_snapshot_is_not_cached_or_published_after_a_switch() {
        use sessions::factory_cloud::{parse_factory_cloud_file, subscription_owner_hash};

        let tmp = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(tmp.path());
        let dir = crate::factory_cloud::get_factory_cloud_cache_dir();
        fs::create_dir_all(&dir).unwrap();
        let usage = dir.join("usage.json");
        fs::write(&usage, r#"{"identity":"user:first","items":[],"subscriptionItems":[{"date":"2026-11-01","billable_tokens":8}]}"#).unwrap();
        fs::write(dir.join("active-identity"), "user:first").unwrap();
        let mut rows = parse_factory_cloud_file(&usage);
        assert_eq!(rows.len(), 1);
        let owner = super::super::data::retain_current_factory_subscription(&mut rows, || {
            Some("user:first".into())
        });
        assert_eq!(owner, Some(subscription_owner_hash("user:first")));
        let data = UsageData {
            total_tokens: 8,
            factory_subscription_owner: owner,
            ..Default::default()
        };
        let enabled = make_filters(&[ClientFilter::FactoryCloud], false);
        let scope = CacheReportScope::default();
        assert!(super::super::factory_subscription_still_current(&data));

        fs::write(dir.join("active-identity"), "user:second").unwrap();
        assert!(!super::super::factory_subscription_still_current(&data));
        let active = super::super::data::retain_current_factory_subscription(&mut rows, || {
            Some("user:second".into())
        });
        assert!(active.is_none() && rows.is_empty());
        save_cached_data(&data, &enabled, &GroupBy::Model, &scope);
        assert!(matches!(
            load_cache(&enabled, &GroupBy::Model, &scope),
            CacheResult::Miss
        ));
        save_cached_data(&UsageData::default(), &enabled, &GroupBy::Model, &scope);
        assert!(matches!(
            load_cache(&enabled, &GroupBy::Model, &scope),
            CacheResult::Fresh(_)
        ));
    }

    #[test]
    #[serial]
    fn a_cache_from_another_factory_cloud_scope_misses() {
        let temp = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp.path());
        let factory_cloud_dir = crate::factory_cloud::get_factory_cloud_cache_dir();
        fs::create_dir_all(&factory_cloud_dir).unwrap();
        fs::write(
            factory_cloud_dir.join("usage.json"),
            r#"{"identity":"stale-factory-cloud-scope","items":[]}"#,
        )
        .unwrap();
        unsafe {
            env::set_var("FACTORY_API_KEY", "factory_cloud_scope_a_synthetic");
        }

        let clients = make_filters(&[ClientFilter::FactoryCloud], false);
        let mut value: serde_json::Value =
            serde_json::from_str(&with_current_generation(LEGACY_FALLBACK_PAYLOAD)).unwrap();
        value["enabledClients"] = serde_json::json!(["factory-cloud"]);
        value["factoryCloudScopeIdentity"] =
            serde_json::json!(factory_cloud_scope_identity(&clients));
        let payload: CachedTUIData = serde_json::from_value(value).unwrap();
        let matching = classify_cached_payload(
            payload.clone(),
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );
        assert!(matches!(
            matching,
            CacheResult::Fresh(_) | CacheResult::Stale(_)
        ));

        unsafe {
            env::set_var("FACTORY_API_KEY", "factory_cloud_scope_b_synthetic");
        }
        let result = classify_cached_payload(
            payload,
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );
        assert!(matches!(result, CacheResult::Miss));
    }

    #[test]
    fn a_cache_from_a_different_codex_archive_limit_misses() {
        let mut value: serde_json::Value =
            serde_json::from_str(&with_current_generation(LEGACY_FALLBACK_PAYLOAD)).unwrap();
        let current = tokscale_core::sessions::codex::max_codex_archive_bytes();
        value["codexMaxDecodedBytes"] = serde_json::json!(current.wrapping_sub(1));

        let payload: CachedTUIData = serde_json::from_value(value).unwrap();
        let clients = make_filters(&[ClientFilter::Claude], false);
        let result = classify_cached_payload(
            payload,
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );
        assert!(
            matches!(result, CacheResult::Miss),
            "a cache built under a different Codex archive limit must miss; got {}",
            other_variant_name(&result)
        );
    }

    #[test]
    fn a_cache_from_the_previous_claude_desktop_generation_misses() {
        // Fixed value emitted by the first Desktop implementation (b161de41),
        // before fdf7e4d0 changed its suffix from 1 to 2 to preserve full
        // request identities. Deriving this from the current generation would
        // let the test pass even if that invalidation bump were removed.
        const PREVIOUS_DESKTOP_GENERATION: u64 = 3_619_169_160_637_170_511;
        let mut value: serde_json::Value = serde_json::from_str(LEGACY_FALLBACK_PAYLOAD).unwrap();
        value["parserGeneration"] = serde_json::json!(PREVIOUS_DESKTOP_GENERATION);
        value["codexMaxDecodedBytes"] =
            serde_json::json!(tokscale_core::sessions::codex::max_codex_archive_bytes());
        let clients = make_filters(&[ClientFilter::Claude], false);
        let scope = CacheReportScope::default();

        let previous: CachedTUIData = serde_json::from_value(value.clone()).unwrap();
        let result = classify_cached_payload(previous, &clients, &GroupBy::Model, &scope);
        assert!(
            matches!(result, CacheResult::Miss),
            "the pre-fix Desktop aggregate must rebuild, not paint old totals; got {}",
            other_variant_name(&result)
        );

        // The same payload is otherwise valid: changing only its generation
        // to the current value must admit it. This prevents an unrelated
        // schema, scope or client mismatch from making the regression pass.
        value["parserGeneration"] = serde_json::json!(tokscale_core::parser_generation());
        let current: CachedTUIData = serde_json::from_value(value).unwrap();
        let result = classify_cached_payload(current, &clients, &GroupBy::Model, &scope);
        assert!(
            matches!(result, CacheResult::Fresh(_)),
            "the generation-only control must be Fresh; got {}",
            other_variant_name(&result)
        );
    }

    /// An otherwise matching warm aggregate from before model-prefix folding
    /// must not paint the old split rows. The core generation fixture separately
    /// freezes the parser roster so unrelated bumps cannot mask a removed fold
    /// byte; this test exercises the actual persisted-cache admission path.
    #[test]
    #[serial]
    fn model_prefix_folding_rejects_pre_fold_warm_cache() {
        // Measured at main 4b5581bf; also pinned with its complete parser
        // roster by message_cache::tests::model_prefix_folding_generation_fixture.
        const PRE_FOLD_GENERATION: u64 = 13_118_109_051_034_715_285;
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());
        let clients = make_filters(&[ClientFilter::Claude], false);
        let scope = CacheReportScope::default();
        let data = UsageData {
            models: ["anthropic/claude-sonnet-4", "claude-sonnet-4"]
                .into_iter()
                .map(|model| ModelUsage {
                    model: model.to_string(),
                    color_key: model.to_string(),
                    provider: "anthropic".to_string(),
                    client: "claude".to_string(),
                    workspace_key: None,
                    workspace_label: None,
                    machine: None,
                    tokens: TokenBreakdown {
                        input: 10,
                        ..TokenBreakdown::default()
                    },
                    cost: 0.0,
                    performance: ModelPerformance::default(),
                    session_count: 1,
                    group_key: model.to_string(),
                    daily: Vec::new(),
                })
                .collect(),
            total_tokens: 20,
            ..UsageData::default()
        };
        save_cached_data(&data, &clients, &TUI_DEFAULT_GROUP_BY, &scope);
        let path = cache_file().unwrap();
        let mut saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let current_generation = saved["parserGeneration"].clone();
        assert_eq!(
            current_generation,
            serde_json::json!(tokscale_core::parser_generation())
        );

        // Preserve the real writer's schema, timestamp, scope, clients and
        // archive limit. Only the historical generation differs.
        saved["parserGeneration"] = serde_json::json!(PRE_FOLD_GENERATION);
        fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let result = load_cache(&clients, &TUI_DEFAULT_GROUP_BY, &scope);
        assert!(
            matches!(result, CacheResult::Miss),
            "pre-fold split rows must Miss, not Stale; got {}",
            other_variant_name(&result)
        );

        // A generation-only control proves no other load gate caused the miss.
        saved["parserGeneration"] = current_generation;
        fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        match load_cache(&clients, &TUI_DEFAULT_GROUP_BY, &scope) {
            CacheResult::Fresh(restored) => {
                assert_eq!(restored.total_tokens, 20);
                assert_eq!(restored.models.len(), 2);
                assert_eq!(restored.models[0].model, "anthropic/claude-sonnet-4");
                assert_eq!(restored.models[1].model, "claude-sonnet-4");
            }
            other => panic!(
                "current generation must be Fresh, got {}",
                other_variant_name(&other)
            ),
        }
    }

    #[test]
    fn a_cache_written_before_the_generation_field_misses() {
        // Migration path. Files written before the field existed deserialize to
        // 0, which no real generation equals, so they rebuild once on their own
        // -- no schema bump needed to evict them.
        let payload: CachedTUIData = serde_json::from_str(LEGACY_FALLBACK_PAYLOAD).unwrap();
        assert_eq!(payload.parser_generation, 0, "pre-field files default to 0");

        let clients = make_filters(&[ClientFilter::Claude], false);
        let result = classify_cached_payload(
            payload,
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );
        assert!(
            matches!(result, CacheResult::Miss),
            "a cache predating the field must rebuild; got {}",
            other_variant_name(&result)
        );
    }

    #[test]
    fn parser_generation_is_stable_and_non_zero() {
        // The value is persisted, so it must not vary between calls. This
        // deliberately does not pin a literal: that would need editing on every
        // parser bump, which is the maintenance burden the field removes.
        assert_eq!(
            tokscale_core::parser_generation(),
            tokscale_core::parser_generation()
        );
        // 0 is the serde default for pre-field files, so a real generation must
        // never collide with it.
        assert_ne!(tokscale_core::parser_generation(), 0);
    }

    #[test]
    #[serial]
    fn load_cache_misses_when_report_scope_differs() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let cache_path = cache_file().unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(
            &cache_path,
            with_current_generation(
                r#"{
  "schemaVersion": 12,
  "timestamp": 9999999999999,
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "groupBy": "model",
  "reportScope": {
    "since": "2026-05-01",
    "until": "2026-05-07",
    "year": null
  },
  "data": {
    "models": [],
    "agents": [],
    "daily": [],
    "hourly": [],
    "graph": null,
    "totalTokens": 0,
    "totalCost": 0.0,
    "currentStreak": 0,
    "longestStreak": 0
  }
}"#,
            ),
        )
        .unwrap();

        let clients = make_filters(&[ClientFilter::Claude], false);
        let unfiltered_scope = CacheReportScope::default();
        assert!(matches!(
            load_cache(&clients, &GroupBy::Model, &unfiltered_scope),
            CacheResult::Miss
        ));

        let filtered_scope = CacheReportScope::new(
            Some("2026-05-01".to_string()),
            Some("2026-05-07".to_string()),
            None,
        );
        assert!(matches!(
            load_cache(&clients, &GroupBy::Model, &filtered_scope),
            CacheResult::Fresh(_)
        ));
    }

    #[test]
    #[serial]
    fn save_cached_data_writes_report_scope() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let clients = make_filters(&[ClientFilter::Claude], false);
        let scope = CacheReportScope::new(
            Some("2026-05-01".to_string()),
            Some("2026-05-07".to_string()),
            Some("2026".to_string()),
        );

        save_cached_data(&UsageData::default(), &clients, &GroupBy::Model, &scope);

        let cache_path = cache_file().unwrap();
        let saved: CachedTUIData = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert_eq!(saved.report_scope, scope);
        assert!(matches!(
            load_cache(&clients, &GroupBy::Model, &scope),
            CacheResult::Fresh(_)
        ));
        assert!(matches!(
            load_cache(&clients, &GroupBy::Model, &CacheReportScope::default()),
            CacheResult::Miss
        ));
    }

    #[test]
    #[serial]
    fn old_cache_without_report_scope_is_stale_for_unfiltered_scope() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let cache_path = cache_file().unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(
            &cache_path,
            with_current_generation(
                r#"{
  "schemaVersion": 8,
  "timestamp": 9999999999999,
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "groupBy": "model",
  "data": {
    "models": [],
    "agents": [],
    "daily": [],
    "hourly": [],
    "graph": null,
    "totalTokens": 0,
    "totalCost": 0.0,
    "currentStreak": 0,
    "longestStreak": 0
  }
}"#,
            ),
        )
        .unwrap();

        let clients = make_filters(&[ClientFilter::Claude], false);
        assert!(matches!(
            load_cache(&clients, &GroupBy::Model, &CacheReportScope::default()),
            CacheResult::Stale(_)
        ));

        let filtered_scope = CacheReportScope::new(Some("2026-05-01".to_string()), None, None);
        assert!(matches!(
            load_cache(&clients, &GroupBy::Model, &filtered_scope),
            CacheResult::Miss
        ));
    }

    #[test]
    #[serial]
    fn test_load_cache_misses_for_legacy_schema_without_group_by() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let cache_path = cache_file().unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(
            &cache_path,
            with_current_generation(
                r#"{
  "timestamp": 9999999999999,
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "data": {
    "models": [],
    "daily": [],
    "graph": null,
    "totalTokens": 0,
    "totalCost": 0.0,
    "currentStreak": 0,
    "longestStreak": 0
  }
}"#,
            ),
        )
        .unwrap();

        let clients = make_filters(&[ClientFilter::Claude], false);
        assert!(matches!(
            load_cache(&clients, &GroupBy::Model, &CacheReportScope::default()),
            CacheResult::Miss
        ));
    }

    #[test]
    #[serial]
    fn test_load_cache_misses_when_group_by_differs() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let cache_path = cache_file().unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(
            &cache_path,
            with_current_generation(
                r#"{
  "schemaVersion": 4,
  "timestamp": 9999999999999,
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "groupBy": "model",
  "data": {
    "models": [],
    "daily": [],
    "graph": null,
    "totalTokens": 0,
    "totalCost": 0.0,
    "currentStreak": 0,
    "longestStreak": 0
  }
}"#,
            ),
        )
        .unwrap();

        let clients = make_filters(&[ClientFilter::Claude], false);
        assert!(matches!(
            load_cache(
                &clients,
                &GroupBy::WorkspaceModel,
                &CacheReportScope::default()
            ),
            CacheResult::Miss
        ));
    }

    #[test]
    #[serial]
    fn test_load_cache_stale_legacy_daily_models_without_display_fields() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let cache_path = cache_file().unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(
            &cache_path,
            with_current_generation(
                r#"{
  "schemaVersion": 3,
  "timestamp": 9999999999999,
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "groupBy": "model",
  "data": {
    "models": [],
    "agents": [],
    "daily": [{
      "date": "2026-03-18",
      "tokens": {
        "input": 10,
        "output": 5,
        "cacheRead": 0,
        "cacheWrite": 0,
        "reasoning": 0
      },
      "cost": 1.25,
      "models": [[
        "claude-sonnet-4-5",
        {
          "client": "claude",
          "tokens": {
            "input": 10,
            "output": 5,
            "cacheRead": 0,
            "cacheWrite": 0,
            "reasoning": 0
          },
          "cost": 1.25
        }
      ]]
    }],
    "graph": null,
    "totalTokens": 15,
    "totalCost": 1.25,
    "currentStreak": 1,
    "longestStreak": 1
  }
}"#,
            ),
        )
        .unwrap();

        let clients = make_filters(&[ClientFilter::Claude], false);
        match load_cache(&clients, &GroupBy::Model, &CacheReportScope::default()) {
            CacheResult::Stale(data) => {
                let source = data.daily[0].source_breakdown.get("claude").unwrap();
                let daily_model = source.models.get("claude-sonnet-4-5").unwrap();
                assert_eq!(daily_model.display_name, "claude-sonnet-4-5");
                assert_eq!(daily_model.color_key, "claude-sonnet-4-5");
            }
            other => panic!(
                "expected stale legacy cache, got {:?}",
                other_variant_name(&other)
            ),
        }
    }

    #[test]
    #[serial]
    fn test_load_cache_reads_source_breakdown_from_current_schema() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let cache_path = cache_file().unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(
            &cache_path,
            with_current_generation(
                r#"{
  "schemaVersion": 12,
  "timestamp": 9999999999999,
  "enabledClients": ["claude", "cursor"],
  "includeSynthetic": false,
  "groupBy": "model",
  "data": {
    "models": [],
    "agents": [],
    "daily": [{
      "date": "2026-03-18",
      "tokens": {
        "input": 30,
        "output": 15,
        "cacheRead": 0,
        "cacheWrite": 0,
        "reasoning": 0
      },
      "cost": 3.25,
      "sourceBreakdown": [[
        "claude",
        {
          "tokens": {
            "input": 10,
            "output": 5,
            "cacheRead": 0,
            "cacheWrite": 0,
            "reasoning": 0
          },
          "cost": 1.25,
          "models": [[
            "claude-sonnet-4-5",
            {
              "provider": "anthropic",
              "displayName": "claude-sonnet-4-5",
              "colorKey": "claude-sonnet-4-5",
              "tokens": {
                "input": 10,
                "output": 5,
                "cacheRead": 0,
                "cacheWrite": 0,
                "reasoning": 0
              },
              "cost": 1.25
            }
          ]]
        }
      ], [
        "cursor",
        {
          "tokens": {
            "input": 20,
            "output": 10,
            "cacheRead": 0,
            "cacheWrite": 0,
            "reasoning": 0
          },
          "cost": 2.0,
          "models": [[
            "claude-sonnet-4-5",
            {
              "provider": "anthropic",
              "displayName": "claude-sonnet-4-5",
              "colorKey": "claude-sonnet-4-5",
              "tokens": {
                "input": 20,
                "output": 10,
                "cacheRead": 0,
                "cacheWrite": 0,
                "reasoning": 0
              },
              "cost": 2.0
            }
          ]]
        }
      ]]
    }],
    "graph": null,
    "totalTokens": 45,
    "totalCost": 3.25,
    "currentStreak": 1,
    "longestStreak": 1
  }
}"#,
            ),
        )
        .unwrap();

        let clients = make_filters(&[ClientFilter::Claude, ClientFilter::Cursor], false);
        match load_cache(&clients, &GroupBy::Model, &CacheReportScope::default()) {
            CacheResult::Fresh(data) => {
                assert_eq!(data.daily[0].source_breakdown.len(), 2);
                let cursor = data.daily[0].source_breakdown.get("cursor").unwrap();
                let model = cursor.models.get("claude-sonnet-4-5").unwrap();
                assert_eq!(model.provider, "anthropic");
                assert_eq!(model.tokens.total(), 30);
            }
            other => panic!(
                "expected fresh current-schema cache, got {:?}",
                other_variant_name(&other)
            ),
        }
    }

    #[test]
    #[serial]
    fn hourly_cache_requires_source_and_model_totals_for_warm_start() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let cache_path = cache_file().unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(
            &cache_path,
            with_current_generation(
                r#"{
  "schemaVersion": 12,
  "timestamp": 9999999999999,
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "groupBy": "model",
  "data": {
    "models": [],
    "agents": [],
    "daily": [],
    "hourly": [{
      "datetime": "2026-03-18 10:00:00",
      "tokens": {
        "input": 10,
        "output": 5,
        "cacheRead": 0,
        "cacheWrite": 0,
        "reasoning": 0
      },
      "cost": 1.25,
      "clients": ["claude"],
      "clientModelTokens": {"claude": {"claude-sonnet-4-5": 15}},
      "sourceBreakdown": {"claude": {
        "tokens": {"input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0, "reasoning": 0},
        "cost": 1.25, "messageCount": 1, "turnCount": 1
      }},
      "models": [[
        "claude-sonnet-4-5",
        {
          "tokens": {
            "input": 10,
            "output": 5,
            "cacheRead": 0,
            "cacheWrite": 0,
            "reasoning": 0
          },
          "cost": 1.25
        }
      ]],
      "messageCount": 1,
      "turnCount": 1
    }],
    "graph": null,
    "totalTokens": 15,
    "totalCost": 1.25,
    "currentStreak": 1,
    "longestStreak": 1
  }
}"#,
            ),
        )
        .unwrap();

        let clients = make_filters(&[ClientFilter::Claude], false);
        match load_cache(&clients, &GroupBy::Model, &CacheReportScope::default()) {
            CacheResult::Fresh(data) => {
                assert_eq!(data.hourly[0].source_breakdown["claude"].tokens.total(), 15);
                assert_eq!(
                    data.hourly[0].client_model_tokens["claude"]["claude-sonnet-4-5"],
                    15
                );
                let hourly_model = data.hourly[0].models.get("claude-sonnet-4-5").unwrap();
                assert_eq!(hourly_model.display_name, "claude-sonnet-4-5");
                assert_eq!(hourly_model.color_key, "claude-sonnet-4-5");
            }
            other => panic!("expected cache data, got {:?}", other_variant_name(&other)),
        }
        let complete: serde_json::Value =
            serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        for field in ["sourceBreakdown", "clientModelTokens"] {
            let mut incomplete = complete.clone();
            incomplete["data"]["hourly"][0]
                .as_object_mut()
                .unwrap()
                .remove(field)
                .unwrap();
            fs::write(&cache_path, incomplete.to_string()).unwrap();
            assert!(matches!(
                load_cache(&clients, &GroupBy::Model, &CacheReportScope::default()),
                CacheResult::Miss
            ));
        }
    }

    #[test]
    #[serial]
    fn test_load_cache_legacy_empty_client_falls_back_to_unknown() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let cache_path = cache_file().unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(
            &cache_path,
            with_current_generation(
                r#"{
  "schemaVersion": 3,
  "timestamp": 9999999999999,
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "groupBy": "model",
  "data": {
    "models": [],
    "agents": [],
    "daily": [{
      "date": "2026-03-18",
      "tokens": {
        "input": 10,
        "output": 5,
        "cacheRead": 0,
        "cacheWrite": 0,
        "reasoning": 0
      },
      "cost": 1.25,
      "models": [[
        "claude-sonnet-4-5",
        {
          "client": "",
          "tokens": {
            "input": 10,
            "output": 5,
            "cacheRead": 0,
            "cacheWrite": 0,
            "reasoning": 0
          },
          "cost": 1.25
        }
      ]]
    }],
    "graph": null,
    "totalTokens": 15,
    "totalCost": 1.25,
    "currentStreak": 1,
    "longestStreak": 1
  }
}"#,
            ),
        )
        .unwrap();

        let clients = make_filters(&[ClientFilter::Claude], false);
        match load_cache(&clients, &GroupBy::Model, &CacheReportScope::default()) {
            CacheResult::Stale(data) => {
                assert!(
                    data.daily[0].source_breakdown.contains_key("unknown"),
                    "empty client should fall back to 'unknown'"
                );
                let unknown = data.daily[0].source_breakdown.get("unknown").unwrap();
                assert_eq!(unknown.models.len(), 1);
                let model = unknown.models.get("claude-sonnet-4-5").unwrap();
                assert_eq!(model.tokens.total(), 15);
            }
            other => panic!(
                "expected stale legacy cache, got {:?}",
                other_variant_name(&other)
            ),
        }
    }

    const LEGACY_FALLBACK_PAYLOAD: &str = r#"{
  "schemaVersion": 12,
  "timestamp": 9999999999999,
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "groupBy": "model",
  "data": {
    "models": [],
    "agents": [],
    "daily": [],
    "hourly": [],
    "graph": null,
    "totalTokens": 0,
    "totalCost": 0.0,
    "currentStreak": 0,
    "longestStreak": 0
  }
}"#;

    /// The canonical cache path and the legacy `~/.cache/tokscale` path are
    /// asserted separately on purpose.
    ///
    /// Driving this contract through `load_cache` was order-dependent on
    /// Windows and flaked in CI (run 31772032073). `HOME` moves
    /// `legacy_dot_cache_tokscale_dir()` on every platform, but it does not
    /// move `get_config_dir()` on Windows, where it resolves through
    /// `dirs::config_dir()` (`%APPDATA%`) and no environment variable can
    /// redirect it. Every sibling test that writes `cache_file()` therefore
    /// wrote the same real `%APPDATA%\tokscale\cache\tui-data-cache.json`,
    /// and this test only reached the legacy probe when it happened to run
    /// before all of them: `load_cache` reads a legacy file only when the
    /// canonical one is `NotFound`. That precedence is correct and stays
    /// unchanged — the test was the broken part.
    #[test]
    fn read_cached_payload_reads_legacy_only_when_canonical_is_absent() {
        let temp_dir = TempDir::new().unwrap();
        let canonical = temp_dir.path().join("canonical/tui-data-cache.json");
        let legacy = temp_dir.path().join(".cache/tokscale/tui-data-cache.json");
        fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, with_current_generation(LEGACY_FALLBACK_PAYLOAD)).unwrap();

        let clients = make_filters(&[ClientFilter::Claude], false);
        let scope = CacheReportScope::default();

        let fallback = read_cached_payload(&canonical, std::slice::from_ref(&legacy))
            .expect("legacy file must be read when the canonical file is absent");
        let result = classify_cached_payload(fallback, &clients, &GroupBy::Model, &scope);
        assert!(
            matches!(result, CacheResult::Fresh(_)),
            "legacy fallback must classify as Fresh, got {}",
            other_variant_name(&result)
        );

        // Canonical present: the legacy file must not be consulted at all,
        // even though it is the newer/valid one here.
        fs::write(
            &canonical,
            LEGACY_FALLBACK_PAYLOAD
                .replace(r#""groupBy": "model""#, r#""groupBy": "client,model""#),
        )
        .unwrap();
        let preferred = read_cached_payload(&canonical, std::slice::from_ref(&legacy))
            .expect("canonical file must be read when present");
        assert_eq!(preferred.group_by.as_deref(), Some("client,model"));

        // Canonical present but unparseable is a miss, not a legacy read:
        // falling back would resurrect data the canonical write superseded.
        fs::write(&canonical, "{ not json").unwrap();
        assert!(read_cached_payload(&canonical, std::slice::from_ref(&legacy)).is_none());
    }

    /// Pins the other half of the fallback: the legacy candidate list itself.
    /// `home_dir()` honors `$HOME` on Windows too (#997), so this assertion is
    /// deterministic on every platform.
    #[test]
    #[serial]
    fn legacy_cache_files_resolve_under_home_and_vanish_when_overridden() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::capture();
        unsafe {
            env::set_var("HOME", temp_dir.path());
            env::remove_var("TOKSCALE_CONFIG_DIR");
        }

        assert_eq!(
            legacy_cache_files(),
            vec![temp_dir.path().join(".cache/tokscale/tui-data-cache.json")]
        );

        unsafe {
            env::set_var("TOKSCALE_CONFIG_DIR", temp_dir.path().join("explicit"));
        }
        assert!(
            legacy_cache_files().is_empty(),
            "an explicit config dir must stay hermetic"
        );
    }

    #[test]
    #[serial]
    fn load_cache_skips_legacy_when_overridden() {
        let temp_dir = TempDir::new().unwrap();
        let override_dir = TempDir::new().unwrap();
        let _env = CacheEnv::capture();
        unsafe {
            env::set_var("HOME", temp_dir.path());
            env::set_var("TOKSCALE_CONFIG_DIR", override_dir.path());
        }

        let legacy_path = temp_dir.path().join(".cache/tokscale/tui-data-cache.json");
        fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        fs::write(
            &legacy_path,
            r#"{
  "schemaVersion": 6,
  "timestamp": 9999999999999,
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "groupBy": "model",
  "data": {
    "models": [],
    "agents": [],
    "daily": [],
    "hourly": [],
    "graph": null,
    "totalTokens": 0,
    "totalCost": 0.0,
    "currentStreak": 0,
    "longestStreak": 0
  }
}"#,
        )
        .unwrap();

        let clients = make_filters(&[ClientFilter::Claude], false);
        assert!(matches!(
            load_cache(&clients, &GroupBy::Model, &CacheReportScope::default()),
            CacheResult::Miss
        ));
    }

    #[test]
    #[serial]
    fn save_cached_data_does_not_delete_destination() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let cache_path = cache_file().unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        let old_timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        fs::write(
            &cache_path,
            format!(
                r#"{{
  "schemaVersion": 6,
  "timestamp": {old_timestamp},
  "enabledClients": ["claude"],
  "includeSynthetic": false,
  "groupBy": "model",
  "data": {{
    "models": [],
    "agents": [],
    "daily": [],
    "hourly": [],
    "graph": null,
    "totalTokens": 0,
    "totalCost": 0.0,
    "currentStreak": 0,
    "longestStreak": 0
  }}
}}"#
            ),
        )
        .unwrap();
        assert!(fs::metadata(&cache_path).is_ok());

        let clients = make_filters(&[ClientFilter::Claude], false);
        save_cached_data(
            &UsageData::default(),
            &clients,
            &GroupBy::Model,
            &CacheReportScope::default(),
        );

        let metadata = fs::metadata(&cache_path).unwrap();
        assert!(metadata.is_file());
        let saved: CachedTUIData = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert!(saved.timestamp >= old_timestamp);
    }

    fn other_variant_name(result: &CacheResult) -> &'static str {
        match result {
            CacheResult::Fresh(_) => "Fresh",
            CacheResult::Stale(_) => "Stale",
            CacheResult::Miss => "Miss",
        }
    }

    /// Regression test for the TUI cache `group_by` mismatch bug.
    ///
    /// Symptom: `npx tokscale@latest` (TUI launch) silently dropped the
    /// on-disk cache and showed an empty dashboard until the background
    /// scan finished, even though `~/.config/tokscale/cache/tui-data-cache.json`
    /// existed and was well-formed.
    ///
    /// Root cause: the warm-tui-cache writer (`run_warm_tui_cache` in
    /// `main.rs`, spawned as a detached subprocess after every successful
    /// `tokscale submit`) saved the cache with `GroupBy::default()`
    /// (= `ClientModel`, serialized as `"client,model"`), while the TUI
    /// reader (`tui::run`) loaded with the hard-coded `GroupBy::Model`
    /// (serialized as `"model"`). `cache.rs::load_cache` does a strict
    /// inequality check on the cached vs. requested `group_by`, so the
    /// two never matched and every submit silently invalidated the next
    /// TUI launch's cache.
    ///
    /// Fix: anchor both ends on `TUI_DEFAULT_GROUP_BY`. This test pins
    /// the contract — round-tripping a save→load under the canonical key
    /// must return `Fresh`, never `Miss`.
    #[test]
    #[serial]
    fn warm_cache_round_trip_under_canonical_key_is_fresh() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let enabled = ClientFilter::default_set();
        let scope = CacheReportScope::default();

        // Write with the canonical key (mirrors what `run_warm_tui_cache`
        // does after the fix).
        save_cached_data(
            &UsageData::default(),
            &enabled,
            &TUI_DEFAULT_GROUP_BY,
            &scope,
        );

        // Read with the canonical key (mirrors what `tui::run` does on
        // launch). The bug would have returned `Miss` here because the
        // historical writer used `GroupBy::default()` (= ClientModel)
        // while the reader used `GroupBy::Model`.
        let result = load_cache(&enabled, &TUI_DEFAULT_GROUP_BY, &scope);
        assert!(
            matches!(result, CacheResult::Fresh(_)),
            "expected Fresh after writing with TUI_DEFAULT_GROUP_BY, got {}",
            other_variant_name(&result)
        );
    }

    /// Documents the historical bug as a frozen regression: writing with
    /// `GroupBy::default()` (the pre-fix `run_warm_tui_cache` behavior)
    /// and reading with `TUI_DEFAULT_GROUP_BY` returns `Miss`. If
    /// anyone re-introduces `GroupBy::default()` at any TUI cache write
    /// site, this assertion proves the cache breaks.
    #[test]
    #[serial]
    fn pre_fix_writer_key_misses_under_canonical_reader_key() {
        let temp_dir = TempDir::new().unwrap();
        let _env = CacheEnv::redirect(temp_dir.path());

        let enabled = ClientFilter::default_set();
        let scope = CacheReportScope::default();

        // Pre-fix: writer used `GroupBy::default()`.
        save_cached_data(&UsageData::default(), &enabled, &GroupBy::default(), &scope);

        // Reader uses the canonical key. If `GroupBy::default()` and
        // `TUI_DEFAULT_GROUP_BY` ever coincide (e.g. someone changes
        // `impl Default for GroupBy` to return `Model`), this assertion
        // will start failing — at which point the divergent-write site
        // in `run_warm_tui_cache` is no longer dangerous and the test
        // should be updated accordingly.
        let result = load_cache(&enabled, &TUI_DEFAULT_GROUP_BY, &scope);
        assert!(
            matches!(result, CacheResult::Miss),
            "expected Miss when reader uses TUI_DEFAULT_GROUP_BY and writer used GroupBy::default(), got {}",
            other_variant_name(&result)
        );
    }

    #[test]
    fn daily_model_performance_survives_cache_round_trip() {
        let original = DailyModelInfo {
            provider: "anthropic".to_string(),
            display_name: "claude-sonnet-4-5".to_string(),
            color_key: "claude-sonnet-4-5".to_string(),
            tokens: TokenBreakdown {
                input: 100,
                output: 50,
                ..TokenBreakdown::default()
            },
            cost: 1.5,
            messages: 2,
            performance: ModelPerformance::from_totals(300, 150, 2),
        };

        let json = serde_json::to_string(&CachedDailyModelInfo::from(&original)).unwrap();
        let restored =
            daily_model_info_from_cached("claude-sonnet-4-5", serde_json::from_str(&json).unwrap());

        assert_eq!(restored.performance, original.performance);
        assert_eq!(restored.performance.ms_per_1k_tokens, Some(2000.0));
    }
}
