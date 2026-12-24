use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{Datelike, NaiveDate, NaiveDateTime};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use tokscale_core::ClientId;
use unicode_segmentation::UnicodeSegmentation;

use crate::commands::usage::{UsageAccount, UsageFetchReport, UsageOutput};
use crate::ClientFilter;

use ratatui::style::Color;

use super::codex_login::{
    cancel_codex_login_child, run_codex_login_worker, CodexLoginChildSlot, CodexLoginEvent,
    CodexLoginOutcome,
};
use super::data::{
    AgentUsage, DailyUsage, DataLoader, HourlySourceUsage, HourlyUsage, MinutelyUsage,
    ModelDayUsage, ModelUsage, MonthlyUsage, ProjectUsage, SessionUsage, TokenBreakdown, UsageData,
};
use super::glyph_probe::AmbientWidth;
use super::i18n::{format_count, tr, MessageKey, TuiLanguage};
use super::privacy::looks_like_email;
use super::settings::{CacheMetric, Settings};
use super::stats::{StatsPicker, StatsState};
use super::themes::{terminal_prefers_light, Theme, ThemeName};
use super::ui::dialog::{
    ClientPickerDialog, ConfirmDialog, DialogStack, LanguagePickerDialog, StatsPickerDialog,
};
use super::ui::widgets::{
    get_client_display_name, get_model_color, get_provider_from_model, get_provider_shade,
};
use crate::ui_glyphs::Glyphs;

/// Configuration for TUI initialization
#[derive(Default)]
pub struct TuiConfig {
    pub theme: String,
    pub refresh: u64,
    pub sessions_path: Option<String>,
    pub clients: Option<Vec<String>>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub year: Option<String>,
    pub initial_tab: Option<Tab>,
    /// Initial worktree rollup, so `--merge-worktrees` survives into an
    /// interactive launch instead of being dropped. `w` toggles it from here.
    pub worktree_rollup: tokscale_core::WorktreeRollup,
}

#[cfg(not(test))]
fn default_usage_fetcher() -> UsageFetchReport {
    crate::commands::usage::fetch_all_report_with_intent(
        crate::commands::usage::UsageFetchIntent::TuiSurface,
    )
}

#[cfg(test)]
fn test_usage_fetcher() -> UsageFetchReport {
    UsageFetchReport::default()
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum Tab {
    Overview,
    Usage,
    Models,
    Daily,
    Hourly,
    Minutely,
    Monthly,
    Sessions,
    Projects,
    Stats,
    Agents,
}

impl Tab {
    pub fn all() -> &'static [Tab] {
        &[
            Tab::Overview,
            Tab::Usage,
            Tab::Models,
            Tab::Daily,
            Tab::Hourly,
            Tab::Minutely,
            Tab::Monthly,
            Tab::Sessions,
            Tab::Projects,
            Tab::Stats,
            Tab::Agents,
        ]
    }

    #[allow(dead_code)]
    pub fn as_str(&self) -> &'static str {
        self.localized_name(TuiLanguage::En)
    }

    pub fn localized_name(&self, lang: TuiLanguage) -> &'static str {
        let key = match self {
            Tab::Overview => MessageKey::TabOverview,
            Tab::Usage => MessageKey::TabUsage,
            Tab::Models => MessageKey::TabModels,
            Tab::Daily => MessageKey::TabDaily,
            Tab::Hourly => MessageKey::TabHourly,
            Tab::Minutely => MessageKey::TabMinutely,
            Tab::Monthly => MessageKey::TabMonthly,
            Tab::Sessions => MessageKey::TabSessions,
            Tab::Projects => MessageKey::TabProjects,
            Tab::Stats => MessageKey::TabStats,
            Tab::Agents => MessageKey::TabAgents,
        };
        tr(lang, key)
    }

    #[allow(dead_code)]
    pub fn short_name(&self) -> &'static str {
        self.localized_short_name(TuiLanguage::En)
    }

    pub fn localized_short_name(&self, lang: TuiLanguage) -> &'static str {
        let key = match self {
            Tab::Overview => MessageKey::TabOverviewShort,
            Tab::Usage => MessageKey::TabUsageShort,
            Tab::Models => MessageKey::TabModelsShort,
            Tab::Daily => MessageKey::TabDailyShort,
            Tab::Hourly => MessageKey::TabHourlyShort,
            Tab::Minutely => MessageKey::TabMinutelyShort,
            Tab::Monthly => MessageKey::TabMonthlyShort,
            Tab::Sessions => MessageKey::TabSessionsShort,
            Tab::Projects => MessageKey::TabProjectsShort,
            Tab::Stats => MessageKey::TabStatsShort,
            Tab::Agents => MessageKey::TabAgentsShort,
        };
        tr(lang, key)
    }

    pub fn next(self) -> Tab {
        match self {
            Tab::Overview => Tab::Usage,
            Tab::Usage => Tab::Models,
            Tab::Models => Tab::Daily,
            Tab::Daily => Tab::Hourly,
            Tab::Hourly => Tab::Minutely,
            Tab::Minutely => Tab::Monthly,
            Tab::Monthly => Tab::Sessions,
            Tab::Sessions => Tab::Projects,
            Tab::Projects => Tab::Stats,
            Tab::Stats => Tab::Agents,
            Tab::Agents => Tab::Overview,
        }
    }

    pub fn prev(self) -> Tab {
        match self {
            Tab::Overview => Tab::Agents,
            Tab::Usage => Tab::Overview,
            Tab::Models => Tab::Usage,
            Tab::Daily => Tab::Models,
            Tab::Hourly => Tab::Daily,
            Tab::Minutely => Tab::Hourly,
            Tab::Monthly => Tab::Minutely,
            Tab::Sessions => Tab::Monthly,
            Tab::Projects => Tab::Sessions,
            Tab::Stats => Tab::Projects,
            Tab::Agents => Tab::Stats,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChartGranularity {
    #[default]
    Daily,
    Hourly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SortField {
    Cost,
    Tokens,
    Date,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HourlyViewMode {
    #[default]
    Table,
    Profile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SortDirection {
    Ascending,
    Descending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DailySelection {
    date: NaiveDate,
    model: Option<(String, String)>,
}

impl DailySelection {
    pub(crate) fn new(date: NaiveDate, detail: Option<DailyDetailRow<'_>>) -> Self {
        Self {
            date,
            model: detail.map(|row| (row.source.to_owned(), row.model_key.to_owned())),
        }
    }

    fn matches(&self, date: NaiveDate, detail: Option<DailyDetailRow<'_>>) -> bool {
        self.date == date
            && self
                .model
                .as_ref()
                .map(|(source, model)| (source.as_str(), model.as_str()))
                == detail.map(|row| (row.source, row.model_key))
    }
}

pub struct ClickArea {
    pub rect: Rect,
    pub action: ClickAction,
}

#[derive(Debug, Clone, Copy)]
pub struct DailyDetailRow<'a> {
    pub model_key: &'a str,
    pub source: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub color_key: &'a str,
    pub tokens: &'a TokenBreakdown,
    pub cost: f64,
    pub messages: u64,
    pub ms_per_1k_tokens: Option<f64>,
}

#[derive(Debug, Clone)]
pub enum ClickAction {
    Tab(Tab),
    Sort(SortField),
    GraphCell {
        week: usize,
        day: usize,
    },
    HourlyRow(HourlyRowKey),
    DailyRow(DailySelection),
    /// A row of the current tab's list, by its position in that list.
    Row(usize),
    /// Scroll the list by this many rows (the scrollbar's arrows).
    ScrollBy(isize),
    /// Grab the scrollbar track that fills this area.
    ScrollTrack(Rect),
    /// A shortcut shown on screen; clicking it presses the key.
    Key(KeyEvent),
    OpenRepository,
    StatsPicker {
        picker: StatsPicker,
        anchor: Rect,
    },
    UsageRefresh,
    CodexStartLogin,
    CodexDismissLogin,
    UsageSelect {
        index: usize,
    },
    UsageToggleEmailPrivacy,
    CodexUseAccount {
        account_id: String,
    },
    CodexRemoveAccount {
        account_id: String,
    },
    CodexResetAccount {
        account_id: String,
    },
}

fn codex_reset_outcome_label(
    result: &crate::commands::usage::codex::RateLimitResetConsumeResult,
) -> String {
    match result.code.as_str() {
        "reset" => match result.windows_reset {
            Some(1) => "reset 1 window".to_string(),
            Some(count) => format!("reset {count} windows"),
            None => "reset complete".to_string(),
        },
        "already_redeemed" => "credit already redeemed".to_string(),
        "nothing_to_reset" => "nothing to reset".to_string(),
        "no_credit" => "no credit available".to_string(),
        "" => "unknown response".to_string(),
        other => other.to_string(),
    }
}

fn short_account_id(account_id: &str) -> String {
    let id = account_id.trim();
    if id.is_empty() {
        return "Account unknown".to_string();
    }

    let char_count = id.chars().count();
    if char_count <= 12 {
        return format!("Account {id}");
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
    format!("Account {head}...{tail}")
}

fn compare_codex_usage_outputs(a: &UsageOutput, b: &UsageOutput) -> std::cmp::Ordering {
    let active_order = codex_usage_is_active(b).cmp(&codex_usage_is_active(a));
    if active_order != std::cmp::Ordering::Equal {
        return active_order;
    }

    codex_usage_sort_key(a)
        .cmp(&codex_usage_sort_key(b))
        .then_with(|| codex_usage_account_id(a).cmp(codex_usage_account_id(b)))
}

fn codex_usage_is_active(output: &UsageOutput) -> bool {
    output
        .account
        .as_ref()
        .is_some_and(|account| account.is_active)
}

fn codex_usage_sort_key(output: &UsageOutput) -> String {
    output
        .account
        .as_ref()
        .map(|account| {
            account
                .label_name()
                .unwrap_or(account.id.as_str())
                .to_lowercase()
        })
        .unwrap_or_else(|| output.display_name().to_lowercase())
}

fn codex_usage_account_id(output: &UsageOutput) -> &str {
    output
        .account
        .as_ref()
        .map(|account| account.id.as_str())
        .unwrap_or_default()
}

struct MinutelySortCache {
    sort_field: SortField,
    sort_direction: SortDirection,
    data_version: u64,
    data_len: usize,
    indices: Vec<usize>,
}

struct ProjectFilterCache {
    sort_field: SortField,
    sort_direction: SortDirection,
    data_version: u64,
    data_len: usize,
    query: String,
    entries: Vec<(usize, usize)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HourlyRowKey {
    hour: NaiveDateTime,
    source: Option<String>,
}

pub(crate) struct HourlyRow<'a> {
    pub hour: &'a HourlyUsage,
    pub source: Option<(&'a str, &'a HourlySourceUsage)>,
}

impl HourlyRow<'_> {
    pub fn key(&self) -> HourlyRowKey {
        HourlyRowKey {
            hour: self.hour.datetime,
            source: self.source.map(|(source, _)| source.to_string()),
        }
    }

    fn matches(&self, key: &HourlyRowKey) -> bool {
        self.hour.datetime == key.hour && self.source.map(|(name, _)| name) == key.source.as_deref()
    }
}

#[derive(Default)]
struct HourlyViewport {
    selected: Option<HourlyRowKey>,
    top: Option<HourlyRowKey>,
    visible_rows: usize,
}

const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(400);
const REPOSITORY_URL: &str = "https://github.com/junhoyeo/tokscale";

pub struct App {
    pub should_quit: bool,
    pub current_tab: Tab,
    pub theme: Theme,
    pub settings: Settings,
    /// Resolved once at startup so every widget uses one coherent symbol set.
    pub glyphs: Glyphs,
    pub data: UsageData,
    pub data_loader: DataLoader,

    /// Set of clients currently selected in the source picker. The
    /// `Synthetic` variant is part of the same set so dialog code can
    /// uniformly toggle/inspect every option without a separate boolean.
    /// Code that talks to `tokscale_core` (which still expects a
    /// `Vec<ClientId>` plus a `bool include_synthetic`) projects this set
    /// at the boundary via `App::scan_clients` and `App::include_synthetic`.
    pub enabled_clients: Rc<RefCell<HashSet<ClientFilter>>>,
    pub group_by: Rc<RefCell<tokscale_core::GroupBy>>,
    /// Whether workspace rows fold git worktrees into their parent repo. Toggled
    /// with `w`; only observable under `GroupBy::WorkspaceModel`.
    pub worktree_rollup: tokscale_core::WorktreeRollup,
    pub sort_field: SortField,
    pub sort_direction: SortDirection,
    pending_sort: Option<Tab>,
    pub chart_granularity: ChartGranularity,

    pub scroll_offset: usize,
    pub selected_index: usize,
    pub max_visible_items: usize,
    pub project_search_query: String,
    pub project_search_active: bool,
    pub expanded_day: Option<NaiveDate>,
    last_day_click: Option<(NaiveDate, Instant)>,

    pub selected_monthly_detail_month: Option<String>,
    monthly_list_selected_index: usize,
    monthly_list_scroll_offset: usize,

    /// `ModelUsage::group_key` of the Models row whose daily trend is open.
    pub selected_model_trend: Option<String>,
    models_list_selected_index: usize,
    models_list_scroll_offset: usize,
    models_list_sort: (SortField, SortDirection),

    pub selected_graph_cell: Option<(usize, usize)>,
    pub stats_breakdown_total_lines: usize,
    pub(crate) stats: StatsState,

    pub auto_refresh: bool,
    pub auto_refresh_interval: Duration,
    pub last_auto_refresh: Instant,
    pub last_refresh: Instant,

    pub status_message: Option<String>,
    pub status_message_time: Option<Instant>,

    pub terminal_width: u16,
    pub terminal_height: u16,

    pub click_areas: Vec<ClickArea>,

    pub spinner_frame: usize,

    pub background_loading: bool,
    /// Complete aggregate data is visible while the same owned loader thread
    /// finishes durable source-message cache persistence.
    pub source_cache_persisting: bool,

    pub needs_reload: bool,
    /// Invalidate the previous frame without clearing the physical display.
    pub needs_redraw: bool,

    pub dialog_stack: DialogStack,

    pub dialog_needs_reload: Rc<RefCell<bool>>,
    pub dialog_language_selected: Rc<RefCell<TuiLanguage>>,
    pub dialog_needs_save_language: Rc<RefCell<bool>>,

    pub hourly_view_mode: HourlyViewMode,
    pub(crate) expanded_hour: Option<NaiveDateTime>,
    saved_hourly_viewport: HourlyViewport,
    last_hour_click: Option<(NaiveDateTime, Instant)>,
    last_row_click: Option<(usize, Instant)>,
    /// The scrollbar track being dragged.
    scrollbar_drag: Option<Rect>,

    /// When true, the Sessions tab shows subagent sessions rolled into their
    /// parent session (combined tokens/cost) instead of as separate rows.
    pub roll_up_subagents: bool,

    pub model_shade_map: HashMap<String, Color>,

    pub subscription_usage: Vec<crate::commands::usage::UsageOutput>,
    pub usage_fetch_diagnostics: Vec<crate::commands::usage::UsageFetchDiagnostic>,
    confirmed_codex_use_account_id: Rc<RefCell<Option<String>>>,
    confirmed_codex_remove_account_id: Rc<RefCell<Option<String>>>,
    confirmed_codex_reset_account_id: Rc<RefCell<Option<String>>>,
    pub hide_usage_emails: bool,
    pub codex_login_lines: Vec<String>,
    pub(crate) codex_login_outcome: Option<CodexLoginOutcome>,

    pub usage_fetch_attempted: bool,
    usage_rx: Option<std::sync::mpsc::Receiver<UsageFetchReport>>,
    usage_fetch_preserve_status: bool,
    usage_fetcher: fn() -> UsageFetchReport,
    codex_reset_rx: Option<
        std::sync::mpsc::Receiver<
            Result<crate::commands::usage::codex::RateLimitResetConsumeResult, String>,
        >,
    >,
    codex_login_rx: Option<std::sync::mpsc::Receiver<CodexLoginEvent>>,
    codex_login_child: Option<CodexLoginChildSlot>,

    /// Server-side stats aggregated across all of the user's devices
    /// (`GET /api/me/stats`). `None` means local-only: logged out, offline,
    /// or the fetch has not completed yet.
    pub remote_stats: Option<crate::tui::remote::RemoteStats>,
    remote_stats_rx: Option<std::sync::mpsc::Receiver<crate::tui::remote::RemoteStats>>,
    /// Throttles background refresh attempts so a failing fetch (offline,
    /// expired token) is not retried on every tick.
    remote_stats_last_attempt: Option<std::time::Instant>,

    data_version: u64,
    minutely_sort_cache: RefCell<Option<MinutelySortCache>>,
    project_filter_cache: RefCell<Option<ProjectFilterCache>>,
}

impl App {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new_with_cached_data(config: TuiConfig, cached_data: Option<UsageData>) -> Result<Self> {
        // This constructor is used by deterministic render tests; the real startup
        // always calls the explicit overload with its probe result.
        Self::new_with_cached_data_and_ambient_width(config, cached_data, AmbientWidth::Wide)
    }

    pub(crate) fn new_with_cached_data_and_ambient_width(
        config: TuiConfig,
        cached_data: Option<UsageData>,
        ambient_width: AmbientWidth,
    ) -> Result<Self> {
        let settings = Settings::load();
        let glyphs = Glyphs::resolve(settings.glyphs, ambient_width);
        let theme_name: ThemeName = if config.theme.is_empty() {
            settings.theme_name()
        } else {
            config
                .theme
                .parse()
                .unwrap_or_else(|_| settings.theme_name())
        };
        let light_mode = settings
            .tui_light_mode
            .unwrap_or_else(|| terminal_prefers_light(std::env::vars()));
        let theme = if light_mode {
            Theme::from_name_for_current_terminal_light(theme_name)
        } else {
            Theme::from_name_for_current_terminal(theme_name)
        };

        let enabled_clients: HashSet<ClientFilter> = if let Some(ref cli_clients) = config.clients {
            // CLI-provided filter list. Each entry is the canonical
            // lowercase id (`opencode`, `claude`, ..., `synthetic`).
            // Unknown ids are dropped silently; the CLI parser already
            // validated against `ClientFilter` so this lookup should be
            // total in practice.
            cli_clients
                .iter()
                .filter_map(|s| ClientFilter::from_filter_str(&s.to_lowercase()))
                .collect()
        } else {
            // No filter → use the canonical default set (every real
            // client, Synthetic opt-in only). MUST stay in sync with
            // `run_warm_tui_cache()` so a fresh cache warm produces a
            // fresh hit on the next no-filter launch.
            ClientFilter::default_set()
        };

        let auto_refresh_interval = if config.refresh > 0 {
            Duration::from_secs(config.refresh)
        } else if let Some(interval) = settings.get_auto_refresh_interval() {
            interval
        } else {
            Duration::from_secs(30)
        };

        let auto_refresh = config.refresh > 0 || settings.auto_refresh_enabled;

        let data_loader = DataLoader::with_filters(
            config.sessions_path.map(std::path::PathBuf::from),
            config.since,
            config.until,
            config.year,
        )
        .with_minutely_enabled(settings.minutely_tab_enabled);

        let data = cached_data.unwrap_or_default();
        let has_data = !data.models.is_empty();
        let dialog_stack = DialogStack::new(theme.clone());
        let dialog_needs_reload = Rc::new(RefCell::new(false));
        let dialog_language_selected = Rc::new(RefCell::new(settings.tui_language));
        let dialog_needs_save_language = Rc::new(RefCell::new(false));
        let confirmed_codex_use_account_id = Rc::new(RefCell::new(None));
        let confirmed_codex_remove_account_id = Rc::new(RefCell::new(None));
        let confirmed_codex_reset_account_id = Rc::new(RefCell::new(None));
        let requested_tab = config.initial_tab.unwrap_or(Tab::Overview);
        let current_tab = if Self::tab_visible(&settings, requested_tab) {
            requested_tab
        } else {
            Tab::Overview
        };
        let (sort_field, sort_direction) = settings
            .tui_sort
            .get(&current_tab)
            .copied()
            .unwrap_or_else(|| Self::default_sort_for_tab(current_tab));

        let mut app = Self {
            should_quit: false,
            current_tab,
            theme,
            settings,
            glyphs,
            data,
            data_loader,
            enabled_clients: Rc::new(RefCell::new(enabled_clients)),
            group_by: Rc::new(RefCell::new(super::cache::TUI_DEFAULT_GROUP_BY)),
            worktree_rollup: config.worktree_rollup,
            sort_field,
            sort_direction,
            pending_sort: None,
            chart_granularity: ChartGranularity::default(),
            scroll_offset: 0,
            selected_index: 0,
            max_visible_items: 20,
            project_search_query: String::new(),
            project_search_active: false,
            expanded_day: None,
            last_day_click: None,
            selected_monthly_detail_month: None,
            monthly_list_selected_index: 0,
            monthly_list_scroll_offset: 0,
            selected_model_trend: None,
            models_list_selected_index: 0,
            models_list_scroll_offset: 0,
            models_list_sort: (SortField::Cost, SortDirection::Descending),
            selected_graph_cell: None,
            stats_breakdown_total_lines: 0,
            stats: StatsState::default(),
            auto_refresh,
            auto_refresh_interval,
            last_auto_refresh: Instant::now(),
            last_refresh: Instant::now(),
            status_message: if has_data {
                Some("Loaded from cache".to_string())
            } else {
                None
            },
            status_message_time: if has_data { Some(Instant::now()) } else { None },
            terminal_width: 80,
            terminal_height: 24,
            click_areas: Vec::new(),
            spinner_frame: 0,
            background_loading: false,
            source_cache_persisting: false,
            needs_reload: false,
            needs_redraw: false,
            dialog_stack,
            dialog_needs_reload,
            dialog_language_selected,
            dialog_needs_save_language,
            hourly_view_mode: HourlyViewMode::default(),
            expanded_hour: None,
            saved_hourly_viewport: HourlyViewport::default(),
            last_hour_click: None,
            last_row_click: None,
            scrollbar_drag: None,
            roll_up_subagents: false,
            model_shade_map: HashMap::new(),
            subscription_usage: {
                #[cfg(not(test))]
                {
                    crate::commands::usage::load_cache().unwrap_or_default()
                }
                #[cfg(test)]
                {
                    Vec::new()
                }
            },
            usage_fetch_diagnostics: Vec::new(),
            confirmed_codex_use_account_id,
            confirmed_codex_remove_account_id,
            confirmed_codex_reset_account_id,
            hide_usage_emails: true,
            codex_login_lines: Vec::new(),
            codex_login_outcome: None,
            usage_fetch_attempted: false,
            usage_rx: None,
            usage_fetch_preserve_status: false,
            usage_fetcher: {
                #[cfg(test)]
                {
                    test_usage_fetcher
                }
                #[cfg(not(test))]
                {
                    default_usage_fetcher
                }
            },
            codex_reset_rx: None,
            codex_login_rx: None,
            codex_login_child: None,
            remote_stats: None,
            remote_stats_rx: None,
            remote_stats_last_attempt: None,
            data_version: 0,
            minutely_sort_cache: RefCell::new(None),
            project_filter_cache: RefCell::new(None),
        };
        app.build_model_shade_map();
        app.maybe_fetch_usage_on_entry();
        Ok(app)
    }

    pub fn set_background_loading(&mut self, loading: bool) {
        self.background_loading = loading;
        if self.waiting_for_first_report() {
            // A new attempt supersedes the previous cold-load error.
            self.data.error = None;
        }
        // Don't set data.loading - let cached data remain visible during background refresh
    }

    pub fn update_data(&mut self, data: UsageData) {
        let daily_selection = self.expanded_day.and_then(|_| self.daily_selection());
        let hourly_viewport = self.is_hourly_table().then(|| self.hourly_viewport());
        self.data = data;
        // Positions from the last frame may name other rows in the new data.
        self.last_row_click = None;
        self.click_areas
            .retain(|area| !matches!(area.action, ClickAction::Row(_)));
        if self.expanded_hour.is_some_and(|expanded| {
            !self
                .data
                .hourly
                .iter()
                .any(|hour| hour.datetime == expanded && !hour.source_breakdown.is_empty())
        }) {
            self.expanded_hour = None;
        }
        if let Some(viewport) = hourly_viewport {
            self.restore_hourly_viewport(&viewport);
        }
        self.stats.invalidate();
        self.data_version = self.data_version.saturating_add(1);
        self.last_refresh = Instant::now();
        self.needs_redraw = true;
        self.build_model_shade_map();
        self.minutely_sort_cache.borrow_mut().take();
        self.project_filter_cache.borrow_mut().take();

        if self.expanded_day.is_some() && self.daily_child_count() == 0 {
            self.expanded_day = None;
        }
        if let Some(key) = daily_selection {
            self.restore_daily_selection(key);
        }

        // Same for the model trend: exit if its Models row disappeared, e.g.
        // after a source or grouping change.
        if let Some(ref key) = self.selected_model_trend {
            if !self.data.models.iter().any(|m| &m.group_key == key) {
                self.selected_model_trend = None;
                (self.sort_field, self.sort_direction) = self.models_list_sort;
                self.selected_index = self.models_list_selected_index;
                self.scroll_offset = self.models_list_scroll_offset;
            }
        }

        // Same for Monthly-detail mode: exit if the month disappeared.
        if let Some(ref month) = self.selected_monthly_detail_month {
            if !self.data.monthly.iter().any(|m| &m.month == month) {
                self.selected_monthly_detail_month = None;
                self.selected_index = self.monthly_list_selected_index;
                self.scroll_offset = self.monthly_list_scroll_offset;
            }
        }

        self.clamp_selection();
    }

    pub fn build_model_shade_map(&mut self) {
        self.model_shade_map = super::colors::build_model_shade_map(&self.data.models);
    }

    pub fn model_color_for(&self, provider: &str, model: &str) -> Color {
        // Same key derivation as `build_model_shade_map`, so gateway providers
        // (e.g. `github-copilot`) resolve to the model's own vendor ramp and the
        // lookup never misses into the fallback for a model we've ranked.
        let provider = super::colors::provider_color_key(provider, model);
        let lookup_key = super::colors::model_shade_key(provider, model);
        let color = self
            .model_shade_map
            .get(&lookup_key)
            .copied()
            .unwrap_or_else(|| get_provider_shade(provider, 0));
        self.theme.color(color)
    }

    pub fn model_color(&self, model: &str) -> Color {
        let provider = get_provider_from_model(model);
        let lookup_key = super::colors::model_shade_key(provider, model);
        let color = self
            .model_shade_map
            .get(&lookup_key)
            .copied()
            .unwrap_or_else(|| get_model_color(model));
        self.theme.color(color)
    }

    pub fn waiting_for_first_report(&self) -> bool {
        self.background_loading && self.data_version == 0 && !self.has_visible_data()
    }

    pub fn has_visible_data(&self) -> bool {
        !self.data.models.is_empty()
            || !self.data.daily.is_empty()
            || !self.data.agents.is_empty()
            || self.data.graph.is_some()
            || self.data.total_tokens > 0
            || self.data.total_cost > 0.0
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.data.error = error;
    }

    pub fn on_tick(&mut self) {
        self.spinner_frame = (self.spinner_frame + 1) % 20;

        if let Some(status_time) = self.status_message_time {
            if status_time.elapsed() > Duration::from_secs(3) {
                self.status_message = None;
                self.status_message_time = None;
            }
        }

        if self.auto_refresh && self.last_auto_refresh.elapsed() >= self.auto_refresh_interval {
            if self.current_tab == Tab::Usage {
                self.last_auto_refresh = Instant::now();
                // Auto-refresh is a silent background poll, not a user action,
                // so it must not overwrite the current status message (e.g. a
                // Codex reset result) with "Fetching usage data...".
                self.fetch_subscription_usage_preserving_status();
            } else if !self.background_loading {
                self.last_auto_refresh = Instant::now();
                self.needs_reload = true;
            }
        }

        if *self.dialog_needs_reload.borrow() {
            *self.dialog_needs_reload.borrow_mut() = false;
            self.needs_reload = true;
        }

        self.apply_pending_language_change();

        // Poll background usage fetch
        if let Some(ref rx) = self.usage_rx {
            match rx.try_recv() {
                Ok(report) => {
                    let preserve_status = self.usage_fetch_preserve_status;
                    self.usage_fetch_preserve_status = false;
                    self.usage_rx = None;
                    self.needs_redraw = true;
                    self.subscription_usage = report.outputs;
                    self.usage_fetch_diagnostics = report.diagnostics;
                    if !self.subscription_usage.is_empty() {
                        crate::commands::usage::save_cache(&self.subscription_usage);
                        if !preserve_status {
                            self.status_message = Some(self.usage_loaded_status());
                        }
                    } else {
                        crate::commands::usage::clear_cache();
                        if !preserve_status {
                            self.status_message = Some(self.usage_empty_status());
                        }
                    }
                    if !preserve_status {
                        self.status_message_time = Some(std::time::Instant::now());
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let preserve_status = self.usage_fetch_preserve_status;
                    self.usage_fetch_preserve_status = false;
                    self.usage_rx = None;
                    self.needs_redraw = true;
                    if !preserve_status {
                        self.status_message = Some("Usage fetch failed".into());
                        self.status_message_time = Some(std::time::Instant::now());
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(ref rx) = self.codex_reset_rx {
            match rx.try_recv() {
                Ok(Ok(result)) => {
                    self.codex_reset_rx = None;
                    self.status_message = Some(format!(
                        "Codex reset credit: {}",
                        codex_reset_outcome_label(&result)
                    ));
                    self.status_message_time = Some(std::time::Instant::now());
                    self.fetch_subscription_usage_preserving_status();
                }
                Ok(Err(error)) => {
                    self.codex_reset_rx = None;
                    self.status_message = Some(format!("Codex reset failed: {error}"));
                    self.status_message_time = Some(std::time::Instant::now());
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.codex_reset_rx = None;
                    self.status_message = Some("Codex reset failed".into());
                    self.status_message_time = Some(std::time::Instant::now());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        self.poll_remote_stats();
        self.maybe_refresh_remote_stats();

        self.poll_codex_login();
    }

    fn poll_codex_login(&mut self) {
        let mut events = Vec::new();
        let mut disconnected = false;

        if let Some(rx) = &self.codex_login_rx {
            loop {
                match rx.try_recv() {
                    Ok(event) => events.push(event),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        let mut finished = false;
        for event in events {
            match event {
                CodexLoginEvent::Output(line) => {
                    self.codex_login_lines.push(line);
                    const MAX_LOGIN_LINES: usize = 12;
                    if self.codex_login_lines.len() > MAX_LOGIN_LINES {
                        let drain_count = self.codex_login_lines.len() - MAX_LOGIN_LINES;
                        self.codex_login_lines.drain(0..drain_count);
                    }
                }
                CodexLoginEvent::Finished(outcome) => {
                    finished = true;
                    match &outcome {
                        CodexLoginOutcome::Imported(info) => {
                            let display = info.label.as_deref().unwrap_or(&info.id);
                            self.set_status(&format!("Imported Codex account: {display}"));
                        }
                        CodexLoginOutcome::Failed(error) => {
                            self.set_status(&format!("Codex login failed: {error}"));
                        }
                    }
                    self.codex_login_outcome = Some(outcome);
                }
            }
        }

        if disconnected && !finished && self.codex_login_outcome.is_none() {
            self.codex_login_outcome = Some(CodexLoginOutcome::Failed(
                "login worker stopped".to_string(),
            ));
            self.set_status("Codex login failed: login worker stopped");
            finished = true;
        }

        if finished {
            self.codex_login_rx = None;
            self.codex_login_child = None;
            if matches!(
                self.codex_login_outcome,
                Some(CodexLoginOutcome::Imported(_))
            ) {
                self.codex_login_lines.clear();
                self.codex_login_outcome = None;
                self.refresh_usage();
            }
        }
    }

    pub fn apply_pending_language_change(&mut self) {
        if *self.dialog_needs_save_language.borrow() {
            *self.dialog_needs_save_language.borrow_mut() = false;
            let new_lang = *self.dialog_language_selected.borrow();
            self.settings.tui_language = new_lang;
            if let Err(e) = Settings::update_and_save("tuiLanguage", new_lang.code()) {
                self.set_status(&format!(
                    "{} {}",
                    tr(new_lang, MessageKey::StatusLanguageSaveFailed),
                    e
                ));
            } else {
                self.set_status(&format!(
                    "{} {}",
                    tr(new_lang, MessageKey::StatusLanguageChanged),
                    new_lang.native_name()
                ));
            }
        }
    }

    pub fn handle_key_event(&mut self, key: KeyEvent) -> bool {
        self.last_hour_click = None;
        self.last_day_click = None;
        self.last_row_click = None;
        // Remap the produced character to its US-QWERTY physical position so
        // single-letter hotkeys keep working under non-Latin layouts (Russian,
        // Greek, …). Modifiers and non-char keys are unaffected. Dialogs still
        // receive the raw `key.code` and normalize per-field, since some of
        // them (e.g. the picker filter) accept literal text input.
        let code = crate::tui::keymap::normalize_hotkey(key.code);
        let searching_projects = self.current_tab == Tab::Projects && self.project_search_active;
        let control_shortcut = key.modifiers.contains(KeyModifiers::CONTROL)
            && !(searching_projects && key.modifiers.contains(KeyModifiers::ALT));

        if code == KeyCode::Char('c') && control_shortcut {
            self.apply_pending_language_change();
            self.should_quit = true;
            return true;
        }

        if matches!(code, KeyCode::Char('l') | KeyCode::Char('L')) && control_shortcut {
            self.needs_redraw = true;
            return false;
        }

        if self.dialog_stack.is_active() {
            if let Some(metric) = self.dialog_stack.handle_key(key.code) {
                self.set_cache_metric(metric);
            }
            self.consume_confirmed_codex_account_action();
            self.apply_pending_language_change();
            return false;
        }

        if searching_projects {
            match key.code {
                KeyCode::Esc => {
                    self.project_search_active = false;
                    self.clear_project_search();
                }
                KeyCode::Enter => {
                    self.project_search_active = false;
                }
                KeyCode::Backspace => {
                    if let Some((idx, _)) =
                        self.project_search_query.grapheme_indices(true).next_back()
                    {
                        self.project_search_query.truncate(idx);
                    }
                    self.selected_index = 0;
                    self.scroll_offset = 0;
                }
                KeyCode::Up => self.move_selection_up(),
                KeyCode::Down => self.move_selection_down(),
                KeyCode::PageUp => self.move_page_up(),
                KeyCode::PageDown => self.move_page_down(),
                KeyCode::Tab => {
                    let next = self.next_visible_tab();
                    self.navigate_to_tab(next);
                }
                KeyCode::BackTab => {
                    let prev = self.prev_visible_tab();
                    self.navigate_to_tab(prev);
                }
                KeyCode::Char(c) if !control_shortcut => {
                    self.project_search_query.push(c);
                    self.selected_index = 0;
                    self.scroll_offset = 0;
                }
                _ => {}
            }
            return false;
        }

        if code == KeyCode::Esc
            && self.current_tab == Tab::Usage
            && self.should_show_codex_login_panel()
        {
            self.dismiss_codex_login();
            return false;
        }

        match code {
            KeyCode::Char('q') => {
                self.apply_pending_language_change();
                self.should_quit = true;
                return true;
            }
            KeyCode::Tab => {
                let next = self.next_visible_tab();
                self.navigate_to_tab(next);
            }
            KeyCode::BackTab => {
                let prev = self.prev_visible_tab();
                self.navigate_to_tab(prev);
            }
            KeyCode::Left => {
                let prev = self.prev_visible_tab();
                self.navigate_to_tab(prev);
            }
            KeyCode::Right => {
                let next = self.next_visible_tab();
                self.navigate_to_tab(next);
            }
            KeyCode::Up => {
                self.move_selection_up();
            }
            KeyCode::Down => {
                self.move_selection_down();
            }
            KeyCode::PageUp => {
                self.move_page_up();
            }
            KeyCode::PageDown => {
                self.move_page_down();
            }
            KeyCode::Home => {
                self.move_to_top();
            }
            KeyCode::End => {
                self.move_to_bottom();
            }
            KeyCode::Char('c') => {
                self.set_sort(SortField::Cost);
            }
            KeyCode::Char('t') => {
                self.set_sort(SortField::Tokens);
            }
            KeyCode::Char('d') => {
                self.set_sort(SortField::Date);
            }
            KeyCode::Char('j') => {
                self.jump_to_today();
            }
            KeyCode::Char('%') => {
                self.set_cache_metric(self.settings.cache_metric.toggled());
            }
            KeyCode::Char('p') => {
                self.cycle_theme();
            }
            KeyCode::Char('l') | KeyCode::Char('L')
                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.toggle_light_mode();
            }
            KeyCode::Char('r') => {
                self.last_auto_refresh = Instant::now();
                self.needs_redraw = true;
                if self.current_tab == Tab::Usage {
                    self.refresh_usage();
                } else if self.background_loading || self.source_cache_persisting {
                    // Coalesce repeated refreshes into one load after the owned
                    // loader finishes persistence; never start a second worker.
                    self.needs_reload = true;
                    self.set_status("Refresh already in progress");
                } else {
                    self.needs_reload = true;
                }
            }
            KeyCode::Char('R') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.toggle_auto_refresh();
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                self.increase_refresh_interval();
            }
            KeyCode::Char('-') => {
                self.decrease_refresh_interval();
            }
            KeyCode::Char('y') => {
                self.copy_selected_to_clipboard();
            }
            KeyCode::Char('e') => {
                self.export_to_json();
            }
            KeyCode::Char('s') => {
                self.open_client_picker();
            }
            KeyCode::Char('h') if self.current_tab == Tab::Overview => {
                self.chart_granularity = match self.chart_granularity {
                    ChartGranularity::Daily => ChartGranularity::Hourly,
                    ChartGranularity::Hourly => ChartGranularity::Daily,
                };
            }
            KeyCode::Char('v') if self.current_tab == Tab::Hourly => {
                if self.is_hourly_table() {
                    self.saved_hourly_viewport = self.hourly_viewport();
                }
                self.hourly_view_mode = match self.hourly_view_mode {
                    HourlyViewMode::Table => HourlyViewMode::Profile,
                    HourlyViewMode::Profile => HourlyViewMode::Table,
                };
                self.reset_selection();
                self.restore_saved_hourly_viewport();
            }
            KeyCode::Char('g') => {
                self.open_group_by_picker();
            }
            KeyCode::Char('k') => {
                self.open_language_picker();
            }
            // Only meaningful while workspace rows are on screen; leaving `w`
            // inert elsewhere keeps it free for other tabs later.
            KeyCode::Char('w')
                if *self.group_by.borrow() == tokscale_core::GroupBy::WorkspaceModel =>
            {
                self.worktree_rollup = match self.worktree_rollup {
                    tokscale_core::WorktreeRollup::Separate => {
                        tokscale_core::WorktreeRollup::MergeIntoRepo
                    }
                    tokscale_core::WorktreeRollup::MergeIntoRepo => {
                        tokscale_core::WorktreeRollup::Separate
                    }
                };
                // Rollup changes the grouping key, so rows must be rebuilt.
                self.needs_reload = true;
                self.reset_selection();
            }
            KeyCode::Char('b') if self.current_tab == Tab::Sessions => {
                self.roll_up_subagents = !self.roll_up_subagents;
                self.reset_selection();
                let lang = self.settings.tui_language;
                let count = self.active_sessions().len();
                let state = tr(
                    lang,
                    if self.roll_up_subagents {
                        MessageKey::StatusSubagentRollupOn
                    } else {
                        MessageKey::StatusSubagentRollupOff
                    },
                );
                self.set_status(&format!(
                    "{state}{}",
                    format_count(lang, count, MessageKey::CountSessions)
                ));
            }
            KeyCode::Char('a') if self.current_tab == Tab::Usage => {
                self.start_codex_login();
            }
            KeyCode::Char('m') if self.current_tab == Tab::Stats => {
                self.open_stats_picker(StatsPicker::Metric, None);
            }
            KeyCode::Char('f') if self.current_tab == Tab::Stats => {
                self.open_stats_picker(StatsPicker::Harness, None);
            }
            KeyCode::Char('M') if self.current_tab == Tab::Stats => {
                self.open_stats_picker(StatsPicker::Model, None);
            }
            KeyCode::Char('m') if self.current_tab == Tab::Usage => {
                self.toggle_usage_email_privacy();
            }
            KeyCode::Char('x') if self.current_tab == Tab::Usage => {
                self.confirm_selected_codex_rate_limit_reset();
            }
            KeyCode::Enter if self.current_tab == Tab::Daily => {
                self.toggle_selected_day();
            }
            KeyCode::Enter if self.current_tab == Tab::Monthly => {
                self.open_selected_monthly_detail();
            }
            KeyCode::Enter if self.current_tab == Tab::Models => {
                self.open_selected_model_trend();
            }
            KeyCode::Enter if self.current_tab == Tab::Sessions => {
                self.open_selected_session_detail();
            }
            KeyCode::Char('i') | KeyCode::Char('I') if self.current_tab == Tab::Sessions => {
                self.open_selected_session_detail();
            }
            KeyCode::Enter if self.is_hourly_table() => {
                self.toggle_selected_hour();
            }
            KeyCode::Esc if self.is_hourly_table() && self.expanded_hour.is_some() => {
                self.set_expanded_hour(None);
            }
            KeyCode::Enter if self.current_tab == Tab::Stats => {
                self.handle_graph_selection();
            }
            KeyCode::Esc | KeyCode::Backspace
                if self.current_tab == Tab::Daily && self.expanded_day.is_some() =>
            {
                self.set_expanded_day(None);
            }
            KeyCode::Esc | KeyCode::Backspace
                if self.current_tab == Tab::Monthly && self.is_monthly_detail_active() =>
            {
                self.close_monthly_detail();
            }
            KeyCode::Esc | KeyCode::Backspace
                if self.current_tab == Tab::Models && self.is_model_trend_active() =>
            {
                self.close_model_trend();
            }
            KeyCode::Char('/') if self.current_tab == Tab::Projects => {
                self.project_search_active = true;
            }
            KeyCode::Esc
                if self.current_tab == Tab::Projects && self.is_project_search_filtered() =>
            {
                self.clear_project_search();
            }
            KeyCode::Esc if self.selected_graph_cell.is_some() => {
                self.selected_graph_cell = None;
                self.stats_breakdown_total_lines = 0;
                self.selected_index = 0;
                self.scroll_offset = 0;
            }
            _ => {}
        }
        false
    }

    pub fn fetch_subscription_usage(&mut self) {
        self.fetch_subscription_usage_with_status(false);
    }

    fn fetch_subscription_usage_preserving_status(&mut self) {
        self.fetch_subscription_usage_with_status(true);
    }

    fn fetch_subscription_usage_with_status(&mut self, preserve_status: bool) {
        if tokscale_core::network::is_offline() {
            self.usage_fetch_attempted = true;
            self.set_status("Offline: showing cached usage; refresh requires online mode");
            return;
        }
        if self.usage_rx.is_some() {
            if preserve_status {
                self.usage_fetch_preserve_status = true;
            }
            return; // already fetching
        }
        self.usage_fetch_attempted = true;
        self.usage_fetch_preserve_status = preserve_status;
        self.usage_fetch_diagnostics.clear();
        if !preserve_status {
            self.status_message = Some("Fetching usage data...".into());
            self.status_message_time = Some(std::time::Instant::now());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.usage_rx = Some(rx);
        let fetcher = self.usage_fetcher;
        std::thread::spawn(move || {
            let report = fetcher();
            let _ = tx.send(report);
        });
    }

    pub fn refresh_usage(&mut self) {
        if self.usage_rx.is_some() {
            self.set_status("Refresh already in progress");
        } else {
            self.fetch_subscription_usage();
        }
    }

    pub(crate) fn maybe_fetch_usage_on_entry(&mut self) {
        if self.current_tab == Tab::Usage && !self.usage_fetch_attempted && self.usage_rx.is_none()
        {
            self.fetch_subscription_usage();
        }
    }

    pub fn is_fetching_usage(&self) -> bool {
        self.usage_rx.is_some()
    }

    pub(super) fn usage_issue_count(&self) -> usize {
        self.usage_fetch_diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.is_issue())
            .count()
    }

    fn usage_loaded_status(&self) -> String {
        match self.usage_issue_count() {
            0 => "Usage data loaded".to_string(),
            1 => "Usage data loaded with 1 issue".to_string(),
            count => format!("Usage data loaded with {count} issues"),
        }
    }

    fn usage_empty_status(&self) -> String {
        if self.usage_issue_count() == 0 {
            "No usage data available".to_string()
        } else {
            format!("Usage fetch failed: {}", self.usage_diagnostic_summary())
        }
    }

    fn usage_diagnostic_summary(&self) -> String {
        let mut names = self
            .usage_fetch_diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.is_issue())
            .map(|diagnostic| diagnostic.display_name())
            .collect::<Vec<_>>();
        names.sort();
        names.dedup();
        let visible = names.iter().take(2).cloned().collect::<Vec<_>>();
        let hidden = names.len().saturating_sub(visible.len());
        if hidden == 0 {
            visible.join(", ")
        } else {
            format!("{} +{hidden}", visible.join(", "))
        }
    }

    /// Cache-first load of server-side aggregated multi-device stats.
    /// Called once at TUI startup; the background refresh for a stale or
    /// missing cache is driven by `on_tick` via `maybe_refresh_remote_stats`.
    /// Silent on every failure path — the TUI stays local-only.
    pub fn init_remote_stats(&mut self) {
        #[cfg(not(test))]
        {
            let Some(auth) = crate::auth::resolve_api_token() else {
                return;
            };
            // Env-provided tokens carry no username, so their responses are
            // never trusted from cache (cache entries are scoped per account).
            let username = auth.username.unwrap_or_default();
            let api_url = crate::auth::get_api_base_url();
            if let Some(stats) = crate::tui::remote::load_cached_remote_stats(&username, &api_url) {
                self.remote_stats = Some(stats);
            }
        }
    }

    /// Spawn a background `GET /api/me/stats` fetch when the current remote
    /// stats are missing or older than the cache TTL. Attempts are throttled
    /// so an offline machine or expired token does not retry on every tick.
    fn maybe_refresh_remote_stats(&mut self) {
        if tokscale_core::network::is_offline() {
            return;
        }
        const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

        if self.remote_stats_rx.is_some() {
            return;
        }
        let stale = self
            .remote_stats
            .as_ref()
            .is_none_or(crate::tui::remote::RemoteStats::is_stale);
        if !stale {
            return;
        }
        if self
            .remote_stats_last_attempt
            .is_some_and(|at| at.elapsed() < RETRY_INTERVAL)
        {
            return;
        }
        self.remote_stats_last_attempt = Some(std::time::Instant::now());

        // Tests must not read real credentials or hit the network.
        #[cfg(not(test))]
        {
            let Some(auth) = crate::auth::resolve_api_token() else {
                return;
            };
            let token = auth.token;
            let username = auth.username.unwrap_or_default();
            let api_url = crate::auth::get_api_base_url();

            let (tx, rx) = std::sync::mpsc::channel();
            self.remote_stats_rx = Some(rx);
            std::thread::spawn(move || {
                if let Ok(stats) =
                    crate::tui::remote::fetch_remote_stats(&token, &username, &api_url)
                {
                    let _ = tx.send(stats);
                }
            });
        }
    }

    /// Poll the background remote stats fetch. Errors are silent: the sender
    /// is simply dropped without a payload and the TUI stays local-only.
    fn poll_remote_stats(&mut self) {
        if let Some(ref rx) = self.remote_stats_rx {
            match rx.try_recv() {
                Ok(stats) => {
                    self.remote_stats_rx = None;
                    self.remote_stats = Some(stats);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.remote_stats_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn handle_click_action(&mut self, action: ClickAction, at: Instant) {
        match action {
            ClickAction::Tab(tab) => self.navigate_to_tab(tab),
            ClickAction::DailyRow(key) => self.click_daily_row(&key, at),
            ClickAction::HourlyRow(key) => self.click_hourly_row(&key, at),
            ClickAction::Row(index) => self.click_row(index, at),
            ClickAction::ScrollBy(rows) => {
                self.scroll_to(self.scroll_offset.saturating_add_signed(rows));
            }
            ClickAction::ScrollTrack(track) => self.scrollbar_drag = Some(track),
            ClickAction::Key(key) => {
                // The click is a shortcut, not text for an open project search.
                self.project_search_active = false;
                self.handle_key_event(key);
            }
            ClickAction::OpenRepository => {
                if !crate::auth::open_browser(REPOSITORY_URL) {
                    self.set_status(REPOSITORY_URL);
                }
            }
            ClickAction::Sort(field) => {
                self.set_sort(field);
            }
            ClickAction::GraphCell { week, day } => {
                self.selected_graph_cell = Some((week, day));
                self.stats_breakdown_total_lines = 0;
                self.selected_index = 0;
                self.scroll_offset = 0;
            }
            ClickAction::StatsPicker { picker, anchor } => {
                self.open_stats_picker(picker, Some(anchor));
            }
            ClickAction::UsageRefresh => {
                self.last_auto_refresh = Instant::now();
                self.refresh_usage();
            }
            ClickAction::CodexStartLogin => {
                self.start_codex_login();
            }
            ClickAction::CodexDismissLogin => {
                self.dismiss_codex_login();
            }
            ClickAction::UsageSelect { index } => {
                self.selected_index = index;
                self.clamp_selection();
            }
            ClickAction::UsageToggleEmailPrivacy => {
                self.toggle_usage_email_privacy();
            }
            ClickAction::CodexUseAccount { account_id } => {
                self.confirm_codex_account_switch(&account_id);
            }
            ClickAction::CodexRemoveAccount { account_id } => {
                self.confirm_codex_account_removal(&account_id);
            }
            ClickAction::CodexResetAccount { account_id } => {
                self.confirm_codex_rate_limit_reset(&account_id);
            }
        }
    }

    pub fn is_codex_login_running(&self) -> bool {
        self.codex_login_rx.is_some()
    }

    pub fn should_show_codex_login_panel(&self) -> bool {
        self.is_codex_login_running()
            || self.codex_login_outcome.is_some()
            || !self.codex_login_lines.is_empty()
    }

    fn start_codex_login(&mut self) {
        if tokscale_core::network::is_offline() {
            self.set_status("Codex login is unavailable in offline mode");
            return;
        }
        if self.codex_login_rx.is_some() {
            self.set_status("Codex login already in progress");
            return;
        }

        self.codex_login_lines.clear();
        self.codex_login_outcome = None;

        let (tx, rx) = std::sync::mpsc::channel();
        self.codex_login_rx = Some(rx);
        let child_slot = CodexLoginChildSlot::default();
        self.codex_login_child = Some(std::sync::Arc::clone(&child_slot));
        self.set_status("Starting Codex login...");
        std::thread::spawn(move || run_codex_login_worker(tx, child_slot));
    }

    fn dismiss_codex_login(&mut self) {
        if self.codex_login_rx.is_some() {
            self.kill_codex_login_child();
            self.codex_login_rx = None;
            self.codex_login_lines.clear();
            self.codex_login_outcome = None;
            self.set_status("Codex login cancelled");
            return;
        }

        self.codex_login_lines.clear();
        self.codex_login_outcome = None;
        self.set_status("Codex login panel dismissed");
    }

    /// Kills any in-flight `codex login` child process. Called on dismiss and
    /// on TUI exit so a dangling login can't keep holding the OAuth port.
    pub fn kill_codex_login_child(&mut self) {
        let Some(slot) = self.codex_login_child.take() else {
            return;
        };
        cancel_codex_login_child(&slot);
    }

    fn confirm_codex_account_switch(&mut self, account_id: &str) {
        let Some(account) = self.saved_codex_account(account_id) else {
            self.set_status("Codex account not found");
            return;
        };
        if account.is_active {
            self.set_status("Codex account already active");
            return;
        }

        let account_label = self.codex_account_label(account_id);
        let dialog = ConfirmDialog::codex_switch(
            account_id.to_string(),
            account_label,
            self.confirmed_codex_use_account_id.clone(),
        );
        self.dialog_stack.show(Box::new(dialog));
        self.set_status("Confirm Codex account switch");
    }

    fn confirm_codex_account_removal(&mut self, account_id: &str) {
        let Some(account) = self.saved_codex_account(account_id) else {
            self.set_status("Codex account not found");
            return;
        };
        if account.is_active {
            self.set_status("Switch Codex accounts before removing the current account");
            return;
        }

        let account_label = self.codex_account_label(account_id);
        let dialog = ConfirmDialog::codex_remove(
            account_id.to_string(),
            account_label,
            self.confirmed_codex_remove_account_id.clone(),
        );
        self.dialog_stack.show(Box::new(dialog));
        self.set_status("Confirm Codex account removal");
    }

    fn consume_confirmed_codex_account_action(&mut self) {
        let account_id = self.confirmed_codex_use_account_id.borrow_mut().take();
        if let Some(account_id) = account_id {
            self.use_codex_account(&account_id);
            return;
        }

        let account_id = self.confirmed_codex_remove_account_id.borrow_mut().take();
        if let Some(account_id) = account_id {
            self.remove_codex_account(&account_id);
            return;
        }

        let account_id = self.confirmed_codex_reset_account_id.borrow_mut().take();
        if let Some(account_id) = account_id {
            self.reset_codex_rate_limits(&account_id);
        }
    }

    /// Only Codex cards carry saved Codex identities; other providers reuse
    /// the account slot for things the Codex store does not own.
    fn saved_codex_account(&self, account_id: &str) -> Option<&UsageAccount> {
        self.subscription_usage
            .iter()
            .filter(|usage| usage.provider == "Codex")
            .filter_map(|usage| usage.account.as_ref())
            .find(|account| account.id == account_id)
    }

    fn codex_account_label(&self, account_id: &str) -> String {
        self.subscription_usage
            .iter()
            .find_map(|usage| {
                let account = usage.account.as_ref()?;
                if account.id != account_id {
                    return None;
                }

                let label = usage
                    .account_display_name()
                    .unwrap_or_else(|| account.display_name());
                if self.hide_usage_emails && looks_like_email(&label) {
                    Some(format!("Account {}", account.short_id()))
                } else {
                    Some(label)
                }
            })
            .unwrap_or_else(|| short_account_id(account_id))
    }

    fn use_codex_account(&mut self, account_id: &str) {
        match crate::commands::usage::codex::switch_active_account(account_id) {
            Ok(info) => {
                self.mark_active_codex_account(&info.id);
                self.sort_codex_subscription_usage();
                if let Some(index) = self.subscription_usage.iter().position(|usage| {
                    usage
                        .account
                        .as_ref()
                        .is_some_and(|account| account.id == info.id)
                }) {
                    self.selected_index = index;
                    if self.selected_index < self.scroll_offset {
                        self.scroll_offset = self.selected_index;
                    } else if self.selected_index >= self.scroll_offset + self.max_visible_items {
                        self.scroll_offset = self
                            .selected_index
                            .saturating_sub(self.max_visible_items.saturating_sub(1));
                    }
                }
                self.persist_subscription_usage_cache();
                let display = info.label.as_deref().unwrap_or(&info.id);
                self.set_status(&format!("Active Codex account: {display}"));
            }
            Err(e) => {
                self.set_status(&format!("Codex account switch failed: {e}"));
            }
        }
    }

    fn toggle_usage_email_privacy(&mut self) {
        self.hide_usage_emails = !self.hide_usage_emails;
        if self.hide_usage_emails {
            self.set_status("Usage emails hidden");
        } else {
            self.set_status("Usage emails shown");
        }
    }

    fn confirm_selected_codex_rate_limit_reset(&mut self) {
        let Some(output) = self.subscription_usage.get(self.selected_index) else {
            self.set_status("No usage account selected");
            return;
        };

        if output.provider != "Codex" {
            self.set_status("Codex reset only supports Codex accounts");
            return;
        }

        let Some(account_id) = output.account.as_ref().map(|account| account.id.clone()) else {
            self.set_status("Select a saved Codex account to reset");
            return;
        };

        self.confirm_codex_rate_limit_reset(&account_id);
    }

    fn confirm_codex_rate_limit_reset(&mut self, account_id: &str) {
        if self.codex_reset_rx.is_some() {
            self.set_status("Codex reset already in progress");
            return;
        }

        let Some(output) = self.subscription_usage.iter().find(|usage| {
            usage.provider == "Codex"
                && usage
                    .account
                    .as_ref()
                    .is_some_and(|account| account.id == account_id)
        }) else {
            self.set_status("Codex account not found");
            return;
        };

        let available = output
            .reset_credits
            .as_ref()
            .map(|credits| credits.available_count)
            .unwrap_or(0);
        if available == 0 {
            self.set_status("No Codex reset credits available");
            return;
        }

        let mut account_label = self.codex_account_label(account_id);
        account_label.push_str(&format!(" - {available} reset"));
        if available != 1 {
            account_label.push('s');
        }
        if let Some(expiry) = output.reset_credits.as_ref().and_then(|credits| {
            credits
                .credits
                .iter()
                .find_map(|credit| credit.expires_at.as_ref())
        }) {
            account_label.push_str(&format!(
                " - {}",
                crate::commands::usage::helpers::format_reset_time(expiry)
                    .replace("resets", "expires")
            ));
        }

        let dialog = ConfirmDialog::codex_reset(
            account_id.to_string(),
            account_label,
            self.confirmed_codex_reset_account_id.clone(),
        );
        self.dialog_stack.show(Box::new(dialog));
        self.set_status("Confirm Codex reset credit use");
    }

    fn reset_codex_rate_limits(&mut self, account_id: &str) {
        if tokscale_core::network::is_offline() {
            self.set_status("Codex reset is unavailable in offline mode");
            return;
        }
        if self.codex_reset_rx.is_some() {
            self.set_status("Codex reset already in progress");
            return;
        }

        let account_id = account_id.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        self.codex_reset_rx = Some(rx);
        self.set_status("Resetting Codex limits...");
        std::thread::spawn(move || {
            let result =
                crate::commands::usage::codex::consume_rate_limit_reset_credit(&account_id)
                    .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn remove_codex_account(&mut self, account_id: &str) {
        match crate::commands::usage::codex::remove_account(account_id) {
            Ok(info) => {
                self.subscription_usage.retain(|usage| {
                    usage.account.as_ref().map(|account| account.id.as_str())
                        != Some(info.id.as_str())
                });
                self.clamp_selection();
                if let Some(active) = crate::commands::usage::codex::list_accounts()
                    .into_iter()
                    .find(|account| account.is_active)
                {
                    self.mark_active_codex_account(&active.id);
                    self.sort_codex_subscription_usage();
                } else {
                    self.clear_active_codex_accounts();
                }
                self.persist_subscription_usage_cache();
                let display = info.label.as_deref().unwrap_or(&info.id);
                self.set_status(&format!(
                    "Stopped tracking Codex account: {display} (codex CLI login unchanged)"
                ));
            }
            Err(e) => {
                self.set_status(&format!("Codex account removal failed: {e}"));
            }
        }
    }

    fn persist_subscription_usage_cache(&self) {
        if self.subscription_usage.is_empty() {
            crate::commands::usage::clear_cache();
        } else {
            crate::commands::usage::save_cache(&self.subscription_usage);
        }
    }

    fn mark_active_codex_account(&mut self, active_account_id: &str) {
        for usage in &mut self.subscription_usage {
            if usage.provider == "Codex" {
                if let Some(account) = &mut usage.account {
                    account.is_active = account.id == active_account_id;
                }
            }
        }
    }

    fn clear_active_codex_accounts(&mut self) {
        for usage in &mut self.subscription_usage {
            if usage.provider == "Codex" {
                if let Some(account) = &mut usage.account {
                    account.is_active = false;
                }
            }
        }
    }

    fn sort_codex_subscription_usage(&mut self) {
        let mut codex_outputs = self
            .subscription_usage
            .iter()
            .filter(|usage| usage.provider == "Codex")
            .cloned()
            .collect::<Vec<_>>();
        if codex_outputs.len() < 2 {
            return;
        }

        codex_outputs.sort_by(compare_codex_usage_outputs);
        let mut sorted = codex_outputs.into_iter();
        for usage in &mut self.subscription_usage {
            if usage.provider == "Codex" {
                if let Some(next) = sorted.next() {
                    *usage = next;
                }
            }
        }
    }

    #[cfg(test)]
    pub fn handle_mouse_event(&mut self, event: MouseEvent) {
        self.handle_mouse_event_at(event, Instant::now());
    }

    /// Handle a mouse event that arrived at `at`.
    pub fn handle_mouse_event_at(&mut self, event: MouseEvent, at: Instant) {
        if self.dialog_stack.is_active() {
            self.dialog_stack.handle_mouse(event);
            self.consume_confirmed_codex_account_action();
            return;
        }

        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let x = event.column;
                let y = event.row;

                let action = self
                    .click_areas
                    .iter()
                    .find(|area| {
                        x >= area.rect.x
                            && x < area.rect.x + area.rect.width
                            && y >= area.rect.y
                            && y < area.rect.y + area.rect.height
                    })
                    .map(|area| area.action.clone());

                if !matches!(&action, Some(ClickAction::HourlyRow(_))) {
                    self.last_hour_click = None;
                }
                if !matches!(&action, Some(ClickAction::DailyRow(_))) {
                    self.last_day_click = None;
                }
                if !matches!(&action, Some(ClickAction::Row(_))) {
                    self.last_row_click = None;
                }
                self.scrollbar_drag = None;
                if let Some(action) = action {
                    self.handle_click_action(action, at);
                }
                self.drag_scrollbar(y);
            }
            MouseEventKind::Drag(MouseButton::Left) => self.drag_scrollbar(event.row),
            MouseEventKind::Up(MouseButton::Left) => self.scrollbar_drag = None,
            MouseEventKind::ScrollUp => {
                self.last_hour_click = None;
                self.last_day_click = None;
                self.last_row_click = None;
                self.move_selection_up();
            }
            MouseEventKind::ScrollDown => {
                self.last_hour_click = None;
                self.last_day_click = None;
                self.last_row_click = None;
                self.move_selection_down();
            }
            _ => {}
        }
    }

    /// Cache the latest terminal dimensions. `max_visible_items` is
    /// intentionally not updated here: each tab's renderer owns its own
    /// visible-item capacity and pushes the rendered count via
    /// [`Self::set_max_visible_items`] (which clamps selection and scroll
    /// state). Between resize and the next render, scroll math runs
    /// against the previous tab's capacity for one frame and self-corrects.
    pub fn handle_resize(&mut self, width: u16, height: u16) {
        self.terminal_width = width;
        self.terminal_height = height;
    }

    pub(crate) fn set_max_visible_items(&mut self, max_visible_items: usize) {
        self.max_visible_items = max_visible_items.max(1);
        self.clamp_selection();
    }

    /// Clamp selection and scroll offset to valid bounds after data/resize changes.
    /// Stats breakdown is skipped here because `render_breakdown_panel` clamps
    /// with the actual panel height (not the full-terminal `max_visible_items`).
    fn clamp_selection(&mut self) {
        if self.current_tab == Tab::Stats && self.selected_graph_cell.is_some() {
            return;
        }
        let len = self.get_current_list_len();
        if len == 0 {
            self.selected_index = 0;
            self.scroll_offset = 0;
            return;
        }
        self.selected_index = self.selected_index.min(len.saturating_sub(1));
        let max_scroll = len.saturating_sub(self.max_visible_items);
        self.scroll_offset = self.scroll_offset.min(max_scroll);
    }

    /// Scroll to where the pointer holds the scrollbar track, if it does.
    fn drag_scrollbar(&mut self, pointer_row: u16) {
        let Some(track) = self.scrollbar_drag else {
            return;
        };
        let last = usize::from(track.height.saturating_sub(1));
        let position = usize::from(pointer_row.saturating_sub(track.y)).min(last);
        // The ends select the first and last row, like Home and End: Hourly's
        // day separators make its page size vary, so an offset computed from
        // the current page can stop short of the last rows.
        if position == 0 {
            self.move_to_top();
        } else if position == last {
            self.move_to_bottom();
        } else {
            let max_offset = self
                .get_current_list_len()
                .saturating_sub(self.max_visible_items);
            self.scroll_to((position * max_offset + last / 2) / last);
        }
    }

    /// Put row `offset` at the top of the list, keeping the selection visible.
    fn scroll_to(&mut self, offset: usize) {
        let len = self.get_current_list_len();
        if len == 0 {
            return;
        }
        let visible = self.max_visible_items.max(1);
        self.scroll_offset = offset.min(len.saturating_sub(visible));
        let last_visible = (self.scroll_offset + visible).min(len) - 1;
        self.selected_index = self.selected_index.clamp(self.scroll_offset, last_visible);
    }

    /// Select a clicked row. A second click opens its details, as Enter does.
    fn click_row(&mut self, index: usize, now: Instant) {
        self.selected_index = index;
        self.clamp_selection();
        let previous = self.last_row_click.take();
        if previous.is_some_and(|(row, first)| {
            row == index && now.duration_since(first) <= DOUBLE_CLICK_INTERVAL
        }) {
            match self.current_tab {
                Tab::Models => self.open_selected_model_trend(),
                Tab::Monthly => self.open_selected_monthly_detail(),
                Tab::Sessions => self.open_selected_session_detail(),
                _ => {}
            }
        } else {
            self.last_row_click = Some((index, now));
        }
    }

    pub fn clear_click_areas(&mut self) {
        self.click_areas.clear();
    }

    pub fn add_click_area(&mut self, rect: Rect, action: ClickAction) {
        self.click_areas.push(ClickArea { rect, action });
    }

    fn reset_selection(&mut self) {
        // Leaving an open trend must hand the Models list back its own sort,
        // not the trend's Date sort.
        if self.current_tab == Tab::Models && self.is_model_trend_active() {
            (self.sort_field, self.sort_direction) = self.models_list_sort;
        }
        self.scroll_offset = 0;
        self.selected_index = 0;
        self.expanded_day = None;
        self.last_day_click = None;
        self.selected_monthly_detail_month = None;
        self.monthly_list_selected_index = 0;
        self.monthly_list_scroll_offset = 0;
        self.selected_model_trend = None;
        self.models_list_selected_index = 0;
        self.models_list_scroll_offset = 0;
        self.selected_graph_cell = None;
        self.stats_breakdown_total_lines = 0;
    }

    fn navigate_to_tab(&mut self, target: Tab) {
        if self.current_tab == Tab::Projects && target != Tab::Projects {
            self.project_search_active = false;
        }
        if self.is_hourly_table() {
            self.saved_hourly_viewport = self.hourly_viewport();
        }
        self.switch_tab(target);
        self.reset_selection();
        self.restore_saved_hourly_viewport();
    }

    fn is_hourly_table(&self) -> bool {
        self.current_tab == Tab::Hourly && self.hourly_view_mode == HourlyViewMode::Table
    }

    fn hourly_viewport(&self) -> HourlyViewport {
        let rows = self.get_hourly_rows();
        HourlyViewport {
            selected: rows.get(self.selected_index).map(HourlyRow::key),
            top: rows.get(self.scroll_offset).map(HourlyRow::key),
            visible_rows: self.max_visible_items,
        }
    }

    fn restore_saved_hourly_viewport(&mut self) {
        if self.is_hourly_table() {
            let viewport = std::mem::take(&mut self.saved_hourly_viewport);
            if viewport.visible_rows > 0 {
                self.max_visible_items = viewport.visible_rows;
            }
            self.restore_hourly_viewport(&viewport);
        }
    }

    fn restore_hourly_viewport(&mut self, viewport: &HourlyViewport) {
        let rows = self.get_hourly_rows();
        let find = |key: &HourlyRowKey| {
            rows.iter().position(|row| row.matches(key)).or_else(|| {
                rows.iter()
                    .position(|row| row.hour.datetime == key.hour && row.source.is_none())
            })
        };
        let selected = viewport.selected.as_ref().and_then(find).unwrap_or(0);
        let top = viewport.top.as_ref().and_then(find).unwrap_or(selected);
        let max_scroll = rows.len().saturating_sub(self.max_visible_items.max(1));
        self.selected_index = selected;
        self.scroll_offset = top.min(selected).min(max_scroll);
        if selected >= self.scroll_offset + self.max_visible_items.max(1) {
            self.scroll_offset = selected.saturating_sub(self.max_visible_items.saturating_sub(1));
        }
    }

    fn toggle_selected_hour(&mut self) {
        let Some(hour) = self
            .get_hourly_rows()
            .get(self.selected_index)
            .map(|row| row.hour)
            .filter(|hour| !hour.source_breakdown.is_empty())
        else {
            return;
        };
        let date = hour.datetime;
        let expanded = (self.expanded_hour != Some(date)).then_some(date);
        self.set_expanded_hour(expanded);
    }

    fn set_expanded_hour(&mut self, expanded: Option<NaiveDateTime>) {
        let viewport = self.hourly_viewport();
        self.expanded_hour = expanded;
        self.restore_hourly_viewport(&viewport);
    }

    fn click_hourly_row(&mut self, key: &HourlyRowKey, now: Instant) {
        let Some(index) = self
            .get_hourly_rows()
            .iter()
            .position(|row| row.matches(key))
        else {
            return;
        };
        self.selected_index = index;
        let previous = self.last_hour_click.take();
        if key.source.is_none() {
            if previous.is_some_and(|(hour, first)| {
                hour == key.hour && now.duration_since(first) <= DOUBLE_CLICK_INTERVAL
            }) {
                self.toggle_selected_hour();
            } else {
                self.last_hour_click = Some((key.hour, now));
            }
        }
    }

    fn switch_tab(&mut self, target: Tab) {
        // `persist_current_sort` skips the trend's borrowed sort; save the
        // Models list's own sort instead so returning to the tab restores it.
        if self.current_tab == Tab::Models && self.is_model_trend_active() && target != Tab::Models
        {
            self.settings
                .tui_sort
                .insert(Tab::Models, self.models_list_sort);
        }
        self.persist_current_sort();

        self.current_tab = target;
        if target != Tab::Daily {
            self.expanded_day = None;
        }
        if target != Tab::Monthly {
            self.selected_monthly_detail_month = None;
        }
        if target != Tab::Models {
            self.selected_model_trend = None;
        }

        let (field, dir) = self
            .settings
            .tui_sort
            .get(&target)
            .copied()
            .unwrap_or_else(|| Self::default_sort_for_tab(target));
        self.sort_field = field;
        self.sort_direction = dir;

        self.maybe_fetch_usage_on_entry();
    }

    fn default_sort_for_tab(tab: Tab) -> (SortField, SortDirection) {
        if matches!(
            tab,
            Tab::Hourly | Tab::Minutely | Tab::Monthly | Tab::Sessions
        ) {
            (SortField::Date, SortDirection::Descending)
        } else {
            (SortField::Cost, SortDirection::Descending)
        }
    }

    pub(crate) fn tab_visible(settings: &Settings, tab: Tab) -> bool {
        match tab {
            Tab::Minutely => settings.minutely_tab_enabled,
            _ => true,
        }
    }

    pub(crate) fn is_tab_visible(&self, tab: Tab) -> bool {
        Self::tab_visible(&self.settings, tab)
    }

    fn next_visible_tab(&self) -> Tab {
        let mut candidate = self.current_tab.next();
        while !self.is_tab_visible(candidate) && candidate != self.current_tab {
            candidate = candidate.next();
        }
        candidate
    }

    fn prev_visible_tab(&self) -> Tab {
        let mut candidate = self.current_tab.prev();
        while !self.is_tab_visible(candidate) && candidate != self.current_tab {
            candidate = candidate.prev();
        }
        candidate
    }

    fn persist_current_sort(&mut self) {
        // The model trend borrows the Models tab's sort fields; its own sort
        // is not the Models list's, so it is never saved as that tab's.
        if self.current_tab == Tab::Models && self.is_model_trend_active() {
            return;
        }
        self.settings
            .tui_sort
            .insert(self.current_tab, (self.sort_field, self.sort_direction));
    }

    fn move_selection_up(&mut self) {
        if self.current_tab == Tab::Stats && self.selected_graph_cell.is_some() {
            let len = self.get_current_list_len();
            if len == 0 {
                return;
            }

            if self.selected_index > 0 {
                self.selected_index -= 1;
                if self.selected_index < self.scroll_offset {
                    self.scroll_offset = self.selected_index;
                }
            }
            return;
        }

        let len = self.get_current_list_len();
        if len == 0 {
            return;
        }
        if self.selected_index == 0 {
            self.selected_index = len - 1;
            self.scroll_offset = len.saturating_sub(self.max_visible_items);
        } else {
            self.selected_index -= 1;
            if self.selected_index < self.scroll_offset {
                self.scroll_offset = self.selected_index;
            }
        }
    }

    fn move_selection_down(&mut self) {
        if self.current_tab == Tab::Stats && self.selected_graph_cell.is_some() {
            let len = self.get_current_list_len();
            if len == 0 {
                return;
            }

            let max_index = len - 1;
            if self.selected_index < max_index {
                self.selected_index += 1;
                if self.selected_index >= self.scroll_offset + self.max_visible_items {
                    self.scroll_offset = self.selected_index - self.max_visible_items + 1;
                }
            }
            return;
        }

        let len = self.get_current_list_len();
        if len == 0 {
            return;
        }
        let max_index = len - 1;
        if self.selected_index >= max_index {
            self.selected_index = 0;
            self.scroll_offset = 0;
        } else {
            self.selected_index += 1;
            if self.selected_index >= self.scroll_offset + self.max_visible_items {
                self.scroll_offset = self.selected_index - self.max_visible_items + 1;
            }
        }
    }

    fn move_page_up(&mut self) {
        let len = self.get_current_list_len();
        if len == 0 {
            return;
        }
        let jump = (self.max_visible_items / 2).max(1);
        self.selected_index = self.selected_index.saturating_sub(jump);
        if self.selected_index < self.scroll_offset {
            self.scroll_offset = self.selected_index;
        }
    }

    fn move_page_down(&mut self) {
        let len = self.get_current_list_len();
        if len == 0 {
            return;
        }
        let jump = (self.max_visible_items / 2).max(1);
        let max_index = len - 1;
        self.selected_index = (self.selected_index + jump).min(max_index);
        if self.selected_index >= self.scroll_offset + self.max_visible_items {
            self.scroll_offset = self.selected_index - self.max_visible_items + 1;
        }
    }

    fn move_to_top(&mut self) {
        let len = self.get_current_list_len();
        if len == 0 {
            return;
        }
        self.selected_index = 0;
        self.scroll_offset = 0;
    }

    fn move_to_bottom(&mut self) {
        let len = self.get_current_list_len();
        if len == 0 {
            return;
        }
        self.selected_index = len - 1;
        self.scroll_offset = len.saturating_sub(self.max_visible_items);
    }

    fn get_current_list_len(&self) -> usize {
        match self.current_tab {
            Tab::Models if self.is_model_trend_active() => self.get_sorted_model_trend_rows().len(),
            Tab::Overview | Tab::Models => self.data.models.len(),
            Tab::Agents => self.data.agents.len(),
            Tab::Daily => self.data.daily.len() + self.daily_child_count(),
            Tab::Hourly => {
                let child_count = if self.is_hourly_table() {
                    self.expanded_hour
                        .and_then(|expanded| {
                            self.data
                                .hourly
                                .iter()
                                .find(|hour| hour.datetime == expanded)
                        })
                        .map_or(0, |hour| hour.source_breakdown.len())
                } else {
                    0
                };
                self.data.hourly.len() + child_count
            }
            Tab::Minutely => self.data.minutely.len(),
            Tab::Monthly if self.is_monthly_detail_active() => {
                self.get_sorted_monthly_detail_days().len()
            }
            Tab::Monthly => self.data.monthly.len(),
            Tab::Sessions => self.active_sessions().len(),
            Tab::Projects => self.get_filtered_projects().len(),
            Tab::Stats => {
                if self.selected_graph_cell.is_some() {
                    self.stats_breakdown_total_lines
                } else {
                    0
                }
            }
            Tab::Usage => self
                .subscription_usage
                .iter()
                .map(|u| u.metrics.len())
                .sum(),
        }
    }

    pub(super) fn save_pending_sort(&mut self) {
        if let Some(tab) = self.pending_sort.take() {
            if let Err(error) = Settings::save_tab_sort(tab, self.settings.tui_sort[&tab]) {
                self.set_status(&format!("Failed to save sort: {error}"));
            }
        }
    }

    fn set_sort(&mut self, field: SortField) {
        let daily_selection = self.expanded_day.and_then(|_| self.daily_selection());
        let hourly_viewport = self.is_hourly_table().then(|| self.hourly_viewport());
        if self.sort_field == field {
            self.sort_direction = match self.sort_direction {
                SortDirection::Ascending => SortDirection::Descending,
                SortDirection::Descending => SortDirection::Ascending,
            };
        } else {
            self.sort_field = field;
            self.sort_direction = SortDirection::Descending;
        }
        self.persist_current_sort();
        if !self.is_model_trend_active() {
            self.pending_sort = Some(self.current_tab);
        }
        if let Some(viewport) = hourly_viewport {
            self.restore_hourly_viewport(&viewport);
        } else if let Some(key) = daily_selection {
            self.restore_daily_selection(key);
        } else if (self.current_tab == Tab::Monthly && self.is_monthly_detail_active())
            || (self.current_tab == Tab::Models && self.is_model_trend_active())
        {
            self.selected_index = 0;
            self.scroll_offset = 0;
        } else {
            self.reset_selection();
        }
        self.set_status(&format!(
            "Sorted by {:?} {:?}",
            self.sort_field, self.sort_direction
        ));
    }

    fn jump_to_today(&mut self) {
        if self.current_tab != Tab::Daily {
            return;
        }
        self.expanded_day = None;

        let today = chrono::Local::now().date_naive();
        let (today_index, total_len) = {
            let sorted_daily = self.get_sorted_daily();
            (
                sorted_daily.iter().position(|d| d.date == today),
                sorted_daily.len(),
            )
        };

        if let Some(index) = today_index {
            self.selected_index = index;

            if self.max_visible_items > 0 {
                let max_scroll = total_len.saturating_sub(self.max_visible_items);
                self.scroll_offset = index
                    .saturating_sub(self.max_visible_items / 2)
                    .min(max_scroll);
            } else {
                self.scroll_offset = 0;
            }

            self.selected_graph_cell = None;
            self.set_status("Jumped to today's usage");
        } else {
            self.set_status("No usage recorded for today");
        }
    }

    fn cycle_theme(&mut self) {
        let new_theme = self.theme.name.next();
        self.theme = if self.theme.is_light() {
            Theme::from_name_for_current_terminal_light(new_theme)
        } else {
            Theme::from_name_for_current_terminal(new_theme)
        };
        self.dialog_stack.set_theme(self.theme.clone());
        self.settings.set_theme(new_theme);
        if let Err(e) = Settings::update_and_save("colorPalette", new_theme.as_str()) {
            self.set_status(&format!(
                "Theme: {} (save failed: {})",
                new_theme.as_str(),
                e
            ));
        } else {
            self.set_status(&format!("Theme: {}", new_theme.as_str()));
        }
    }

    fn set_cache_metric(&mut self, metric: CacheMetric) {
        self.settings.cache_metric = metric;
        let label = metric.label(self.settings.tui_language);
        if let Err(e) = Settings::update_and_save("cacheMetric", metric) {
            self.set_status(&format!("{label} (save failed: {e})"));
        } else {
            self.set_status(label);
        }
    }

    fn toggle_light_mode(&mut self) {
        let light_mode = !self.theme.is_light();
        self.settings.tui_light_mode = Some(light_mode);
        let name = self.theme.name;
        self.theme = if light_mode {
            Theme::from_name_for_current_terminal_light(name)
        } else {
            Theme::from_name_for_current_terminal(name)
        };
        self.dialog_stack.set_theme(self.theme.clone());
        let state = if light_mode { "on" } else { "off" };
        if let Err(e) = Settings::update_and_save("tuiLightMode", light_mode) {
            self.set_status(&format!("Light mode: {} (save failed: {})", state, e));
        } else {
            self.set_status(&format!("Light mode: {}", state));
        }
    }

    fn open_stats_picker(&mut self, picker: StatsPicker, anchor: Option<Rect>) {
        let values = match picker {
            StatsPicker::Metric => Vec::new(),
            StatsPicker::Harness => self
                .stats
                .harness_options(&self.data)
                .into_iter()
                .map(|id| {
                    let label = get_client_display_name(&id);
                    (id, label)
                })
                .collect(),
            StatsPicker::Model => self
                .stats
                .model_options(&self.data)
                .into_iter()
                .map(|model| (model.clone(), model))
                .collect(),
        };

        self.dialog_stack.show(Box::new(StatsPickerDialog::new(
            picker,
            Rc::clone(&self.stats.selection),
            anchor,
            self.settings.tui_language,
            values,
        )));
    }

    fn open_client_picker(&mut self) {
        let dialog = ClientPickerDialog::new(
            self.enabled_clients.clone(),
            self.dialog_needs_reload.clone(),
            self.settings.tui_language,
        );
        self.dialog_stack.show(Box::new(dialog));
    }

    /// Project the unified `HashSet<ClientFilter>` into the
    /// `Vec<ClientId>` shape that `tokscale_core` scanners still consume.
    /// `ClientFilter::Synthetic` does not have a `ClientId` and is
    /// excluded from this projection — use [`Self::include_synthetic`]
    /// for that signal.
    pub fn scan_clients(&self) -> Vec<ClientId> {
        let mut out: Vec<ClientId> = self
            .enabled_clients
            .borrow()
            .iter()
            .filter_map(|f| f.to_client_id())
            .collect();
        // Stable order for downstream cache key + log output. Sort by the
        // declaration index in ClientId::ALL so the projection mirrors
        // the canonical ordering used elsewhere.
        out.sort_by_key(|c| *c as usize);
        out
    }

    /// Whether the user has Synthetic enabled. Boundary helper for code
    /// paths that still take a separate `bool include_synthetic` argument.
    pub fn include_synthetic(&self) -> bool {
        self.enabled_clients
            .borrow()
            .contains(&ClientFilter::Synthetic)
    }

    fn open_group_by_picker(&mut self) {
        use super::ui::dialog::GroupByPickerDialog;
        let dialog = GroupByPickerDialog::new(
            self.group_by.clone(),
            self.dialog_needs_reload.clone(),
            self.settings.tui_language,
        );
        self.dialog_stack.show(Box::new(dialog));
    }

    pub fn open_language_picker(&mut self) {
        *self.dialog_language_selected.borrow_mut() = self.settings.tui_language;
        let dialog = LanguagePickerDialog::new(
            self.dialog_language_selected.clone(),
            self.dialog_needs_save_language.clone(),
        );
        self.dialog_stack.show(Box::new(dialog));
    }

    fn daily_child_count(&self) -> usize {
        self.expanded_day
            .and_then(|date| self.data.daily.iter().find(|day| day.date == date))
            .map_or(0, |day| {
                day.source_breakdown
                    .values()
                    .map(|source| source.models.len())
                    .sum()
            })
    }

    pub(crate) fn daily_rows(&self) -> Vec<(&DailyUsage, Option<DailyDetailRow<'_>>)> {
        let mut rows = Vec::with_capacity(self.data.daily.len() + self.daily_child_count());
        for day in self.get_sorted_daily() {
            rows.push((day, None));
            if Some(day.date) == self.expanded_day {
                rows.extend(
                    self.get_sorted_daily_detail_rows()
                        .into_iter()
                        .map(|detail| (day, Some(detail))),
                );
            }
        }
        rows
    }

    fn daily_selection(&self) -> Option<DailySelection> {
        if self.current_tab != Tab::Daily {
            return None;
        }
        self.daily_rows()
            .get(self.selected_index)
            .map(|(day, detail)| DailySelection::new(day.date, *detail))
    }

    fn restore_daily_selection(&mut self, key: DailySelection) {
        let rows = self.daily_rows();
        let Some(parent) = rows.iter().position(|(day, _)| day.date == key.date) else {
            self.clamp_selection();
            return;
        };
        let index = rows[parent..]
            .iter()
            .take_while(|(day, _)| day.date == key.date)
            .position(|(day, detail)| key.matches(day.date, *detail))
            .map_or(parent, |index| parent + index);
        let offset = self.selected_index.saturating_sub(self.scroll_offset);
        self.selected_index = index;
        if index < self.scroll_offset || index >= self.scroll_offset + self.max_visible_items.max(1)
        {
            self.scroll_offset = index.saturating_sub(offset);
        }
        self.clamp_selection();
    }

    fn set_expanded_day(&mut self, date: Option<NaiveDate>) {
        let selected = self.daily_selection();
        self.expanded_day = date;
        if let Some(key) = selected {
            self.restore_daily_selection(key);
        }
    }

    fn toggle_selected_day(&mut self) {
        let rows = self.daily_rows();
        let Some((day, _)) = rows.get(self.selected_index) else {
            return;
        };
        if day
            .source_breakdown
            .values()
            .any(|source| !source.models.is_empty())
        {
            self.set_expanded_day((self.expanded_day != Some(day.date)).then_some(day.date));
            if self.expanded_day.is_some() {
                // Show the first child alongside its parent, including at the bottom edge.
                self.scroll_offset = self.scroll_offset.max(
                    self.selected_index
                        .saturating_sub(self.max_visible_items.saturating_sub(3)),
                );
            }
        }
    }

    fn click_daily_row(&mut self, key: &DailySelection, now: Instant) {
        let previous = self.last_day_click.take();
        let Some(index) = self
            .daily_rows()
            .iter()
            .position(|(day, detail)| key.matches(day.date, *detail))
        else {
            return;
        };
        let date = key.date;
        self.selected_index = index;
        if key.model.is_none() {
            if previous.is_some_and(|(first, time)| {
                date == first && now.duration_since(time) <= DOUBLE_CLICK_INTERVAL
            }) {
                self.toggle_selected_day();
            } else {
                self.last_day_click = Some((date, now));
            }
        }
    }

    fn open_selected_monthly_detail(&mut self) {
        if self.is_monthly_detail_active() {
            return;
        }

        let selected_month = {
            let monthly = self.get_sorted_monthly();
            monthly.get(self.selected_index).map(|m| m.month.clone())
        };

        if let Some(month) = selected_month {
            self.monthly_list_selected_index = self.selected_index;
            self.monthly_list_scroll_offset = self.scroll_offset;
            self.selected_monthly_detail_month = Some(month.clone());
            self.selected_index = 0;
            self.scroll_offset = 0;
            self.set_status(&format!("Viewing daily breakdown for {}", month));
            self.clamp_selection();
        }
    }

    fn close_monthly_detail(&mut self) {
        let Some(ref detail_month) = self.selected_monthly_detail_month else {
            return;
        };
        let detail_month = detail_month.clone();

        self.selected_monthly_detail_month = None;

        let restored_index = self
            .get_sorted_monthly()
            .iter()
            .position(|m| m.month == detail_month)
            .unwrap_or(self.monthly_list_selected_index);

        self.selected_index = restored_index;

        let max_visible = self.max_visible_items.max(1);
        let viewport_still_holds = restored_index >= self.monthly_list_scroll_offset
            && restored_index < self.monthly_list_scroll_offset + max_visible;
        self.scroll_offset = if viewport_still_holds {
            self.monthly_list_scroll_offset
        } else {
            restored_index.saturating_sub(max_visible / 2)
        };

        self.set_status("Returned to monthly usage");
        self.clamp_selection();
    }

    fn open_selected_model_trend(&mut self) {
        if self.is_model_trend_active() {
            return;
        }

        let selected = self
            .get_sorted_models()
            .get(self.selected_index)
            .map(|m| (m.group_key.clone(), m.model.clone(), m.daily.is_empty()));

        // Rows painted from the TUI cache carry no daily series, and a cache
        // written before `groupKey` existed gives every row the same empty
        // key. Opening a trend from either would show a blank or a wrong
        // model, so wait for the background refresh to deliver real rows.
        if matches!(&selected, Some((key, _, no_daily)) if key.is_empty() || *no_daily) {
            self.set_status("Daily trend is still loading; try again after the refresh");
            return;
        }

        if let Some((key, model, _)) = selected {
            self.models_list_selected_index = self.selected_index;
            self.models_list_scroll_offset = self.scroll_offset;
            self.models_list_sort = (self.sort_field, self.sort_direction);
            self.selected_model_trend = Some(key);
            // A trend reads oldest-to-newest top-down as newest first, like the
            // Daily tab; the Models sort is restored on the way out.
            self.sort_field = SortField::Date;
            self.sort_direction = SortDirection::Descending;
            self.selected_index = 0;
            self.scroll_offset = 0;
            self.set_status(&format!("Viewing daily trend for {}", model));
            self.clamp_selection();
        }
    }

    fn close_model_trend(&mut self) {
        let Some(key) = self.selected_model_trend.take() else {
            return;
        };

        (self.sort_field, self.sort_direction) = self.models_list_sort;

        let restored_index = self
            .get_sorted_models()
            .iter()
            .position(|m| m.group_key == key)
            .unwrap_or(self.models_list_selected_index);

        self.selected_index = restored_index;

        let max_visible = self.max_visible_items.max(1);
        let viewport_still_holds = restored_index >= self.models_list_scroll_offset
            && restored_index < self.models_list_scroll_offset + max_visible;
        self.scroll_offset = if viewport_still_holds {
            self.models_list_scroll_offset
        } else {
            restored_index.saturating_sub(max_visible / 2)
        };

        self.set_status("Returned to models");
        self.clamp_selection();
    }

    pub fn open_selected_session_detail(&mut self) {
        use super::ui::dialog::SessionDetailDialog;
        let selected_session = {
            let sessions = self.get_sorted_sessions();
            sessions.get(self.selected_index).copied().cloned()
        };

        if let Some(session) = selected_session {
            let dialog = SessionDetailDialog::new(
                session,
                self.settings.tui_language,
                self.settings.cache_metric,
            );
            self.dialog_stack.show(Box::new(dialog));
        }
    }

    fn toggle_auto_refresh(&mut self) {
        self.auto_refresh = !self.auto_refresh;
        if self.auto_refresh {
            self.last_auto_refresh = Instant::now();
        }
        self.settings.auto_refresh_enabled = self.auto_refresh;
        let save_result = Settings::update_and_save("autoRefreshEnabled", self.auto_refresh);
        let msg = if self.auto_refresh {
            format!(
                "Auto-refresh ON ({}s)",
                self.auto_refresh_interval.as_secs()
            )
        } else {
            "Auto-refresh OFF".to_string()
        };
        if let Err(e) = save_result {
            self.set_status(&format!("{} (save failed: {})", msg, e));
        } else {
            self.set_status(&msg);
        }
    }

    fn increase_refresh_interval(&mut self) {
        let ms = self.auto_refresh_interval.as_millis() as u64;
        let new_ms = ms.saturating_add(10_000).min(300_000);
        self.auto_refresh_interval = Duration::from_millis(new_ms);
        self.settings.auto_refresh_ms = new_ms;
        let save_result = Settings::update_and_save("autoRefreshMs", new_ms);
        let msg = format!("Refresh interval: {}s", new_ms / 1000);
        if let Err(e) = save_result {
            self.set_status(&format!("{} (save failed: {})", msg, e));
        } else {
            self.set_status(&msg);
        }
    }

    fn decrease_refresh_interval(&mut self) {
        let ms = self.auto_refresh_interval.as_millis() as u64;
        let new_ms = ms.saturating_sub(10_000).max(30_000);
        self.auto_refresh_interval = Duration::from_millis(new_ms);
        self.settings.auto_refresh_ms = new_ms;
        let save_result = Settings::update_and_save("autoRefreshMs", new_ms);
        let msg = format!("Refresh interval: {}s", new_ms / 1000);
        if let Err(e) = save_result {
            self.set_status(&format!("{} (save failed: {})", msg, e));
        } else {
            self.set_status(&msg);
        }
    }

    fn selected_copy_text(&self) -> Option<String> {
        match self.current_tab {
            Tab::Models if self.is_model_trend_active() => self
                .get_sorted_model_trend_rows()
                .get(self.selected_index)
                .map(|d| format!("{}: {} tokens, ${:.4}", d.date, d.tokens.total(), d.cost)),
            Tab::Overview | Tab::Models => self
                .get_sorted_models()
                .get(self.selected_index)
                .map(|m| format!("{}: {} tokens, ${:.4}", m.model, m.tokens.total(), m.cost)),
            Tab::Agents => self
                .get_sorted_agents()
                .get(self.selected_index)
                .map(|a| format!("{}: {} tokens, ${:.4}", a.agent, a.tokens.total(), a.cost)),
            Tab::Daily => self
                .daily_rows()
                .get(self.selected_index)
                .map(|(day, detail)| match detail {
                    Some(row) => format!(
                        "{} / {} / {}: {} tokens, ${:.4}",
                        day.date,
                        row.source,
                        row.model,
                        row.tokens.total(),
                        row.cost
                    ),
                    None => format!(
                        "{}: {} tokens, ${:.4}",
                        day.date,
                        day.tokens.total(),
                        day.cost
                    ),
                }),
            Tab::Hourly if self.is_hourly_table() => {
                self.get_hourly_rows().get(self.selected_index).map(|row| {
                    let (label, tokens, cost) = row.source.map_or_else(
                        || (String::new(), &row.hour.tokens, row.hour.cost),
                        |(source, usage)| (format!(" / {source}"), &usage.tokens, usage.cost),
                    );
                    format!(
                        "{}{label}: {} tokens, ${cost:.4}",
                        row.hour.datetime.format("%Y-%m-%d %H:%M"),
                        tokens.total()
                    )
                })
            }
            Tab::Hourly => self.get_sorted_hourly().get(self.selected_index).map(|h| {
                format!(
                    "{}: {} tokens, ${:.4}",
                    h.datetime.format("%Y-%m-%d %H:%M"),
                    h.tokens.total(),
                    h.cost
                )
            }),
            Tab::Minutely => self
                .get_sorted_minutely()
                .get(self.selected_index)
                .map(|m| {
                    format!(
                        "{}: {} tokens, ${:.4}",
                        m.datetime.format("%Y-%m-%d %H:%M"),
                        m.tokens.total(),
                        m.cost
                    )
                }),
            Tab::Monthly if self.is_monthly_detail_active() => self
                .get_sorted_monthly_detail_days()
                .get(self.selected_index)
                .map(|d| format!("{}: {} tokens, ${:.4}", d.date, d.tokens.total(), d.cost)),
            Tab::Monthly => self
                .get_sorted_monthly()
                .get(self.selected_index)
                .map(|m| format!("{}: {} tokens, ${:.4}", m.month, m.tokens.total(), m.cost)),
            Tab::Sessions => self
                .get_sorted_sessions()
                .get(self.selected_index)
                .map(|s| {
                    let label = s
                        .title
                        .as_deref()
                        .filter(|t| !t.is_empty())
                        .unwrap_or(&s.session_id);
                    format!(
                        "{} / {}: {} tokens, ${:.4}",
                        s.client,
                        label,
                        s.tokens.total(),
                        s.cost
                    )
                }),
            Tab::Stats | Tab::Usage => None,
            Tab::Projects => self
                .get_filtered_projects()
                .get(self.selected_index)
                .map(|(_, p)| format!("{}: {} tokens, ${:.4}", p.label, p.tokens.total(), p.cost)),
        }
    }

    fn copy_selected_to_clipboard(&mut self) {
        if let Some(text) = self.selected_copy_text() {
            #[cfg(not(target_os = "android"))]
            match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(&text)) {
                Ok(_) => self.set_status("Copied to clipboard"),
                Err(_) => self.set_status("Failed to copy"),
            }
            #[cfg(target_os = "android")]
            let _ = text; // arboard has no Android backend; the yank key is a no-op here.
            #[cfg(target_os = "android")]
            self.set_status("Clipboard not supported on Android");
        }
    }

    fn export_to_json(&mut self) {
        let filename = format!(
            "tokscale-export-{}.json",
            chrono::Utc::now().format("%Y%m%d-%H%M%S")
        );

        match super::export::build_export_json(&self.data) {
            Ok(json) => match std::fs::write(&filename, json) {
                Ok(_) => self.set_status(&format!("Exported to {}", filename)),
                Err(e) => self.set_status(&format!("Export failed: {}", e)),
            },
            Err(e) => self.set_status(&format!("Export failed: {}", e)),
        }
    }

    fn handle_graph_selection(&mut self) {
        if self.current_tab == Tab::Stats && self.selected_graph_cell.is_some() {
            self.set_status("Press ESC to deselect");
        }
    }

    pub fn set_status(&mut self, message: &str) {
        self.status_message = Some(message.to_string());
        self.status_message_time = Some(Instant::now());
    }

    pub fn get_sorted_models(&self) -> Vec<&ModelUsage> {
        let mut models: Vec<&ModelUsage> = self.data.models.iter().collect();

        let tie_breaker = |a: &&ModelUsage, b: &&ModelUsage| {
            a.model
                .cmp(&b.model)
                .then_with(|| a.workspace_label.cmp(&b.workspace_label))
                .then_with(|| a.workspace_key.cmp(&b.workspace_key))
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.client.cmp(&b.client))
        };

        match (self.sort_field, self.sort_direction) {
            (SortField::Cost, SortDirection::Descending) => {
                models.sort_by(|a, b| b.cost.total_cmp(&a.cost).then_with(|| tie_breaker(a, b)))
            }
            (SortField::Cost, SortDirection::Ascending) => {
                models.sort_by(|a, b| a.cost.total_cmp(&b.cost).then_with(|| tie_breaker(a, b)))
            }
            (SortField::Tokens, SortDirection::Descending) => models.sort_by(|a, b| {
                b.tokens
                    .total()
                    .cmp(&a.tokens.total())
                    .then_with(|| tie_breaker(a, b))
            }),
            (SortField::Tokens, SortDirection::Ascending) => models.sort_by(|a, b| {
                a.tokens
                    .total()
                    .cmp(&b.tokens.total())
                    .then_with(|| tie_breaker(a, b))
            }),
            (SortField::Date, _) => {
                models.sort_by(|a, b| tie_breaker(a, b));
            }
        }

        models
    }

    pub fn get_sorted_agents(&self) -> Vec<&AgentUsage> {
        let mut agents: Vec<&AgentUsage> = self.data.agents.iter().collect();

        let tie_breaker = |a: &&AgentUsage, b: &&AgentUsage| {
            a.agent
                .cmp(&b.agent)
                .then_with(|| a.clients.cmp(&b.clients))
        };

        match (self.sort_field, self.sort_direction) {
            (SortField::Cost, SortDirection::Descending) => {
                agents.sort_by(|a, b| b.cost.total_cmp(&a.cost).then_with(|| tie_breaker(a, b)))
            }
            (SortField::Cost, SortDirection::Ascending) => {
                agents.sort_by(|a, b| a.cost.total_cmp(&b.cost).then_with(|| tie_breaker(a, b)))
            }
            (SortField::Tokens, SortDirection::Descending) => agents.sort_by(|a, b| {
                b.tokens
                    .total()
                    .cmp(&a.tokens.total())
                    .then_with(|| tie_breaker(a, b))
            }),
            (SortField::Tokens, SortDirection::Ascending) => agents.sort_by(|a, b| {
                a.tokens
                    .total()
                    .cmp(&b.tokens.total())
                    .then_with(|| tie_breaker(a, b))
            }),
            (SortField::Date, _) => {
                agents.sort_by(|a, b| tie_breaker(a, b));
            }
        }

        agents
    }

    pub fn get_sorted_daily(&self) -> Vec<&DailyUsage> {
        let mut daily: Vec<&DailyUsage> = self.data.daily.iter().collect();

        match (self.sort_field, self.sort_direction) {
            (SortField::Cost, SortDirection::Descending) => {
                daily.sort_by(|a, b| b.cost.total_cmp(&a.cost).then_with(|| a.date.cmp(&b.date)))
            }
            (SortField::Cost, SortDirection::Ascending) => {
                daily.sort_by(|a, b| a.cost.total_cmp(&b.cost).then_with(|| a.date.cmp(&b.date)))
            }
            (SortField::Tokens, SortDirection::Descending) => daily.sort_by(|a, b| {
                b.tokens
                    .total()
                    .cmp(&a.tokens.total())
                    .then_with(|| a.date.cmp(&b.date))
            }),
            (SortField::Tokens, SortDirection::Ascending) => daily.sort_by(|a, b| {
                a.tokens
                    .total()
                    .cmp(&b.tokens.total())
                    .then_with(|| a.date.cmp(&b.date))
            }),
            (SortField::Date, SortDirection::Descending) => {
                daily.sort_by_key(|b| std::cmp::Reverse(b.date))
            }
            (SortField::Date, SortDirection::Ascending) => daily.sort_by_key(|a| a.date),
        }

        daily
    }

    pub fn is_model_trend_active(&self) -> bool {
        self.selected_model_trend.is_some()
    }

    /// The Models row whose daily trend is open, if it is still loaded.
    pub fn model_trend_model(&self) -> Option<&ModelUsage> {
        let key = self.selected_model_trend.as_ref()?;
        self.data.models.iter().find(|m| &m.group_key == key)
    }

    /// The open trend's days, ordered by the current sort. Date sorts are
    /// chronological; cost and token sorts fall back to newest first.
    pub fn get_sorted_model_trend_rows(&self) -> Vec<&ModelDayUsage> {
        let Some(model) = self.model_trend_model() else {
            return Vec::new();
        };
        let mut days: Vec<&ModelDayUsage> = model.daily.iter().collect();
        let newest_first = |a: &&ModelDayUsage, b: &&ModelDayUsage| b.date.cmp(&a.date);

        match (self.sort_field, self.sort_direction) {
            (SortField::Cost, SortDirection::Descending) => {
                days.sort_by(|a, b| b.cost.total_cmp(&a.cost).then_with(|| newest_first(a, b)))
            }
            (SortField::Cost, SortDirection::Ascending) => {
                days.sort_by(|a, b| a.cost.total_cmp(&b.cost).then_with(|| newest_first(a, b)))
            }
            (SortField::Tokens, SortDirection::Descending) => days.sort_by(|a, b| {
                b.tokens
                    .total()
                    .cmp(&a.tokens.total())
                    .then_with(|| newest_first(a, b))
            }),
            (SortField::Tokens, SortDirection::Ascending) => days.sort_by(|a, b| {
                a.tokens
                    .total()
                    .cmp(&b.tokens.total())
                    .then_with(|| newest_first(a, b))
            }),
            (SortField::Date, SortDirection::Descending) => days.sort_by(newest_first),
            (SortField::Date, SortDirection::Ascending) => days.sort_by_key(|d| d.date),
        }

        days
    }

    pub fn is_monthly_detail_active(&self) -> bool {
        self.selected_monthly_detail_month.is_some()
    }

    pub fn monthly_detail_month(&self) -> Option<&str> {
        self.selected_monthly_detail_month.as_deref()
    }

    pub fn get_sorted_monthly_detail_days(&self) -> Vec<&DailyUsage> {
        let Some(month) = self.selected_monthly_detail_month.as_ref() else {
            return Vec::new();
        };
        let Some((year, month)) = month.split_once('-').and_then(|(year, month)| {
            Some((year.parse::<i32>().ok()?, month.parse::<u32>().ok()?))
        }) else {
            return Vec::new();
        };

        self.get_sorted_daily()
            .into_iter()
            .filter(|day| day.date.year() == year && day.date.month() == month)
            .collect()
    }

    pub fn get_sorted_daily_detail_rows(&self) -> Vec<DailyDetailRow<'_>> {
        let Some(date) = self.expanded_day else {
            return Vec::new();
        };
        let Some(day) = self.data.daily.iter().find(|day| day.date == date) else {
            return Vec::new();
        };

        let mut rows: Vec<DailyDetailRow<'_>> = day
            .source_breakdown
            .iter()
            .flat_map(|(source, source_info)| {
                source_info
                    .models
                    .iter()
                    .map(move |(model_key, model_info)| DailyDetailRow {
                        model_key,
                        source,
                        provider: &model_info.provider,
                        model: &model_info.display_name,
                        color_key: &model_info.color_key,
                        tokens: &model_info.tokens,
                        cost: model_info.cost,
                        messages: model_info.messages,
                        ms_per_1k_tokens: model_info.performance.ms_per_1k_tokens,
                    })
            })
            .collect();

        let tie_breaker = |a: &DailyDetailRow<'_>, b: &DailyDetailRow<'_>| {
            a.source
                .cmp(b.source)
                .then_with(|| a.model.cmp(b.model))
                .then_with(|| a.provider.cmp(b.provider))
        };

        match (self.sort_field, self.sort_direction) {
            (SortField::Cost, SortDirection::Descending) => {
                rows.sort_by(|a, b| b.cost.total_cmp(&a.cost).then_with(|| tie_breaker(a, b)))
            }
            (SortField::Cost, SortDirection::Ascending) => {
                rows.sort_by(|a, b| a.cost.total_cmp(&b.cost).then_with(|| tie_breaker(a, b)))
            }
            (SortField::Tokens, SortDirection::Descending) => rows.sort_by(|a, b| {
                b.tokens
                    .total()
                    .cmp(&a.tokens.total())
                    .then_with(|| tie_breaker(a, b))
            }),
            (SortField::Tokens, SortDirection::Ascending) => rows.sort_by(|a, b| {
                a.tokens
                    .total()
                    .cmp(&b.tokens.total())
                    .then_with(|| tie_breaker(a, b))
            }),
            (SortField::Date, _) => rows.sort_by(tie_breaker),
        }

        rows
    }

    pub(crate) fn get_hourly_rows(&self) -> Vec<HourlyRow<'_>> {
        let hours = self.get_sorted_hourly();
        let mut rows = Vec::with_capacity(hours.len());
        for hour in hours {
            rows.push(HourlyRow { hour, source: None });
            if self.expanded_hour == Some(hour.datetime) {
                rows.extend(hour.source_breakdown.iter().map(|(name, usage)| HourlyRow {
                    hour,
                    source: Some((name.as_str(), usage)),
                }));
            }
        }
        rows
    }

    pub fn get_sorted_hourly(&self) -> Vec<&HourlyUsage> {
        let mut hourly: Vec<&HourlyUsage> = self.data.hourly.iter().collect();

        match (self.sort_field, self.sort_direction) {
            (SortField::Cost, SortDirection::Descending) => hourly.sort_by(|a, b| {
                b.cost
                    .total_cmp(&a.cost)
                    .then_with(|| a.datetime.cmp(&b.datetime))
            }),
            (SortField::Cost, SortDirection::Ascending) => hourly.sort_by(|a, b| {
                a.cost
                    .total_cmp(&b.cost)
                    .then_with(|| a.datetime.cmp(&b.datetime))
            }),
            (SortField::Tokens, SortDirection::Descending) => hourly.sort_by(|a, b| {
                b.tokens
                    .total()
                    .cmp(&a.tokens.total())
                    .then_with(|| a.datetime.cmp(&b.datetime))
            }),
            (SortField::Tokens, SortDirection::Ascending) => hourly.sort_by(|a, b| {
                a.tokens
                    .total()
                    .cmp(&b.tokens.total())
                    .then_with(|| a.datetime.cmp(&b.datetime))
            }),
            (SortField::Date, SortDirection::Descending) => {
                hourly.sort_by_key(|b| std::cmp::Reverse(b.datetime))
            }
            (SortField::Date, SortDirection::Ascending) => hourly.sort_by_key(|a| a.datetime),
        }

        hourly
    }

    pub fn get_sorted_minutely(&self) -> Vec<&MinutelyUsage> {
        let sort_field = self.sort_field;
        let sort_direction = self.sort_direction;
        let data_version = self.data_version;
        let data_len = self.data.minutely.len();

        let cached_indices = {
            let cache = self.minutely_sort_cache.borrow();
            cache
                .as_ref()
                .filter(|cache| {
                    cache.sort_field == sort_field
                        && cache.sort_direction == sort_direction
                        && cache.data_version == data_version
                        && cache.data_len == data_len
                })
                .map(|cache| cache.indices.clone())
        };

        let indices = if let Some(indices) = cached_indices {
            indices
        } else {
            let mut indices: Vec<usize> = (0..data_len).collect();

            match (sort_field, sort_direction) {
                (SortField::Cost, SortDirection::Descending) => indices.sort_by(|a, b| {
                    let a = &self.data.minutely[*a];
                    let b = &self.data.minutely[*b];
                    b.cost
                        .total_cmp(&a.cost)
                        .then_with(|| a.datetime.cmp(&b.datetime))
                }),
                (SortField::Cost, SortDirection::Ascending) => indices.sort_by(|a, b| {
                    let a = &self.data.minutely[*a];
                    let b = &self.data.minutely[*b];
                    a.cost
                        .total_cmp(&b.cost)
                        .then_with(|| a.datetime.cmp(&b.datetime))
                }),
                (SortField::Tokens, SortDirection::Descending) => indices.sort_by(|a, b| {
                    let a = &self.data.minutely[*a];
                    let b = &self.data.minutely[*b];
                    b.tokens
                        .total()
                        .cmp(&a.tokens.total())
                        .then_with(|| a.datetime.cmp(&b.datetime))
                }),
                (SortField::Tokens, SortDirection::Ascending) => indices.sort_by(|a, b| {
                    let a = &self.data.minutely[*a];
                    let b = &self.data.minutely[*b];
                    a.tokens
                        .total()
                        .cmp(&b.tokens.total())
                        .then_with(|| a.datetime.cmp(&b.datetime))
                }),
                (SortField::Date, SortDirection::Descending) => indices
                    .sort_by_key(|index| std::cmp::Reverse(self.data.minutely[*index].datetime)),
                (SortField::Date, SortDirection::Ascending) => {
                    indices.sort_by_key(|index| self.data.minutely[*index].datetime)
                }
            }

            *self.minutely_sort_cache.borrow_mut() = Some(MinutelySortCache {
                sort_field,
                sort_direction,
                data_version,
                data_len,
                indices: indices.clone(),
            });

            indices
        };

        indices
            .into_iter()
            .map(|index| &self.data.minutely[index])
            .collect()
    }

    pub fn get_sorted_monthly(&self) -> Vec<&MonthlyUsage> {
        let mut monthly: Vec<&MonthlyUsage> = self.data.monthly.iter().collect();

        match (self.sort_field, self.sort_direction) {
            (SortField::Cost, SortDirection::Descending) => monthly.sort_by(|a, b| {
                b.cost
                    .total_cmp(&a.cost)
                    .then_with(|| b.month.cmp(&a.month))
            }),
            (SortField::Cost, SortDirection::Ascending) => monthly.sort_by(|a, b| {
                a.cost
                    .total_cmp(&b.cost)
                    .then_with(|| a.month.cmp(&b.month))
            }),
            (SortField::Tokens, SortDirection::Descending) => monthly.sort_by(|a, b| {
                b.tokens
                    .total()
                    .cmp(&a.tokens.total())
                    .then_with(|| b.month.cmp(&a.month))
            }),
            (SortField::Tokens, SortDirection::Ascending) => monthly.sort_by(|a, b| {
                a.tokens
                    .total()
                    .cmp(&b.tokens.total())
                    .then_with(|| a.month.cmp(&b.month))
            }),
            (SortField::Date, SortDirection::Descending) => {
                monthly.sort_by(|a, b| b.month.cmp(&a.month))
            }
            (SortField::Date, SortDirection::Ascending) => {
                monthly.sort_by(|a, b| a.month.cmp(&b.month))
            }
        }

        monthly
    }

    pub fn is_narrow(&self) -> bool {
        self.terminal_width < 80
    }

    pub fn is_very_narrow(&self) -> bool {
        self.terminal_width < 60
    }

    /// The session list backing the Sessions tab: the flat per-session view,
    /// or the view with subagent sessions rolled into their parents when the
    /// user toggled roll-up on.
    pub fn active_sessions(&self) -> &[SessionUsage] {
        if self.roll_up_subagents {
            &self.data.sessions_rolled
        } else {
            &self.data.sessions
        }
    }

    pub fn get_sorted_sessions(&self) -> Vec<&SessionUsage> {
        let mut sessions: Vec<&SessionUsage> = self.active_sessions().iter().collect();
        sort_usage_rows(
            &mut sessions,
            self.sort_field,
            self.sort_direction,
            |a, b| {
                a.client
                    .cmp(&b.client)
                    .then_with(|| a.session_id.cmp(&b.session_id))
            },
        );
        sessions
    }

    fn clear_project_search(&mut self) {
        self.project_search_query.clear();
        self.selected_index = 0;
        self.scroll_offset = 0;
    }

    pub fn is_project_search_filtered(&self) -> bool {
        !self.project_search_query.trim().is_empty()
    }

    pub fn get_filtered_projects(&self) -> Vec<(usize, &ProjectUsage)> {
        let sort_field = self.sort_field;
        let sort_direction = self.sort_direction;
        let data_version = self.data_version;
        let data_len = self.data.projects.len();

        let cached_entries = {
            let cache = self.project_filter_cache.borrow();
            cache
                .as_ref()
                .filter(|cache| {
                    cache.sort_field == sort_field
                        && cache.sort_direction == sort_direction
                        && cache.data_version == data_version
                        && cache.data_len == data_len
                        && cache.query == self.project_search_query
                })
                .map(|cache| cache.entries.clone())
        };

        let entries = if let Some(entries) = cached_entries {
            entries
        } else {
            struct IndexedProject<'a>(usize, &'a ProjectUsage);
            impl SortableUsage for IndexedProject<'_> {
                fn cost(&self) -> f64 {
                    self.1.cost
                }
                fn token_total(&self) -> u64 {
                    self.1.tokens.total()
                }
                fn last_active_ms(&self) -> i64 {
                    self.1.last_active_ms
                }
            }

            let indexed: Vec<IndexedProject<'_>> = self
                .data
                .projects
                .iter()
                .enumerate()
                .map(|(idx, project)| IndexedProject(idx, project))
                .collect();
            let mut sorted: Vec<&IndexedProject<'_>> = indexed.iter().collect();
            sort_usage_rows(&mut sorted, sort_field, sort_direction, |a, b| {
                a.1.label
                    .cmp(&b.1.label)
                    .then_with(|| a.1.workspace_key.cmp(&b.1.workspace_key))
                    .then_with(|| a.1.group_key.cmp(&b.1.group_key))
            });

            let tokens = crate::tui::fuzzy::prepare_tokens(&self.project_search_query);
            let entries: Vec<(usize, usize)> = if tokens.is_empty() {
                sorted
                    .into_iter()
                    .enumerate()
                    .map(|(idx, item)| (idx + 1, item.0))
                    .collect()
            } else {
                sorted
                    .into_iter()
                    .enumerate()
                    .filter_map(|(idx, item)| {
                        let matched = match item.1.path.as_deref() {
                            Some(path) => crate::tui::fuzzy::fuzzy_match_prepared(
                                &tokens,
                                &[item.1.label.as_str(), path],
                            ),
                            None => crate::tui::fuzzy::fuzzy_match_prepared(
                                &tokens,
                                &[item.1.label.as_str()],
                            ),
                        };
                        matched.then_some((idx + 1, item.0))
                    })
                    .collect()
            };

            *self.project_filter_cache.borrow_mut() = Some(ProjectFilterCache {
                sort_field,
                sort_direction,
                data_version,
                data_len,
                query: self.project_search_query.clone(),
                entries: entries.clone(),
            });
            entries
        };

        entries
            .into_iter()
            .map(|(rank, idx)| (rank, &self.data.projects[idx]))
            .collect()
    }
}

/// The columns the Sessions and Projects tabs sort on. Both tabs order rows
/// the same way -- the chosen metric, then most recent activity, then a
/// tab-specific tie-breaker that names the row -- so the ordering lives in
/// [`sort_usage_rows`] and each tab supplies only its tie-breaker.
trait SortableUsage {
    fn cost(&self) -> f64;
    fn token_total(&self) -> u64;
    fn last_active_ms(&self) -> i64;
}

impl SortableUsage for SessionUsage {
    fn cost(&self) -> f64 {
        self.cost
    }
    fn token_total(&self) -> u64 {
        self.tokens.total()
    }
    fn last_active_ms(&self) -> i64 {
        self.last_active_ms
    }
}

impl SortableUsage for ProjectUsage {
    fn cost(&self) -> f64 {
        self.cost
    }
    fn token_total(&self) -> u64 {
        self.tokens.total()
    }
    fn last_active_ms(&self) -> i64 {
        self.last_active_ms
    }
}

/// Sort `rows` by `field` in `direction`, then by most recent activity, then
/// by `tie_breaker`. "Date" is last activity itself: most recently active
/// first when descending, oldest first when ascending.
fn sort_usage_rows<T: SortableUsage>(
    rows: &mut [&T],
    field: SortField,
    direction: SortDirection,
    tie_breaker: impl Fn(&T, &T) -> std::cmp::Ordering,
) {
    let metric = |a: &T, b: &T| match field {
        SortField::Cost => a.cost().total_cmp(&b.cost()),
        SortField::Tokens => a.token_total().cmp(&b.token_total()),
        SortField::Date => a.last_active_ms().cmp(&b.last_active_ms()),
    };
    rows.sort_by(|a, b| {
        let primary = match direction {
            SortDirection::Descending => metric(b, a),
            SortDirection::Ascending => metric(a, b),
        };
        primary
            .then_with(|| b.last_active_ms().cmp(&a.last_active_ms()))
            .then_with(|| tie_breaker(a, b))
    })
}

#[cfg(test)]
mod tests {
    use super::super::ui::widgets::get_provider_shade;
    use super::*;
    use crate::commands::usage::{
        UsageAccount, UsageFetchDiagnostic, UsageFetchReport, UsageMetric, UsageOutput,
    };
    use crate::tui::data::{DailyModelInfo, DailySourceInfo, ModelUsage, TokenBreakdown};
    use chrono::{NaiveDate, NaiveDateTime};
    use std::collections::{BTreeMap, BTreeSet};
    use std::{env, fs};

    #[test]
    fn test_tab_all() {
        let tabs = Tab::all();
        assert_eq!(tabs.len(), 11);
        assert_eq!(tabs[0], Tab::Overview);
        assert_eq!(tabs[1], Tab::Usage);
        assert_eq!(tabs[2], Tab::Models);
        assert_eq!(tabs[3], Tab::Daily);
        assert_eq!(tabs[4], Tab::Hourly);
        assert_eq!(tabs[5], Tab::Minutely);
        assert_eq!(tabs[6], Tab::Monthly);
        assert_eq!(tabs[7], Tab::Sessions);
        assert_eq!(tabs[8], Tab::Projects);
        assert_eq!(tabs[9], Tab::Stats);
        assert_eq!(tabs[10], Tab::Agents);
    }

    #[test]
    fn test_tab_next() {
        assert_eq!(Tab::Overview.next(), Tab::Usage);
        assert_eq!(Tab::Usage.next(), Tab::Models);
        assert_eq!(Tab::Models.next(), Tab::Daily);
        assert_eq!(Tab::Daily.next(), Tab::Hourly);
        assert_eq!(Tab::Hourly.next(), Tab::Minutely);
        assert_eq!(Tab::Minutely.next(), Tab::Monthly);
        assert_eq!(Tab::Monthly.next(), Tab::Sessions);
        assert_eq!(Tab::Sessions.next(), Tab::Projects);
        assert_eq!(Tab::Projects.next(), Tab::Stats);
        assert_eq!(Tab::Stats.next(), Tab::Agents);
        assert_eq!(Tab::Agents.next(), Tab::Overview);
    }

    #[test]
    fn test_tab_prev() {
        assert_eq!(Tab::Overview.prev(), Tab::Agents);
        assert_eq!(Tab::Usage.prev(), Tab::Overview);
        assert_eq!(Tab::Models.prev(), Tab::Usage);
        assert_eq!(Tab::Daily.prev(), Tab::Models);
        assert_eq!(Tab::Hourly.prev(), Tab::Daily);
        assert_eq!(Tab::Minutely.prev(), Tab::Hourly);
        assert_eq!(Tab::Monthly.prev(), Tab::Minutely);
        assert_eq!(Tab::Sessions.prev(), Tab::Monthly);
        assert_eq!(Tab::Projects.prev(), Tab::Sessions);
        assert_eq!(Tab::Stats.prev(), Tab::Projects);
        assert_eq!(Tab::Agents.prev(), Tab::Stats);
    }

    #[test]
    fn test_tab_as_str() {
        assert_eq!(Tab::Overview.as_str(), "Overview");
        assert_eq!(Tab::Models.as_str(), "Models");
        assert_eq!(Tab::Agents.as_str(), "Agents");
        assert_eq!(Tab::Daily.as_str(), "Daily");
        assert_eq!(Tab::Hourly.as_str(), "Hourly");
        assert_eq!(Tab::Minutely.as_str(), "Minutely");
        assert_eq!(Tab::Monthly.as_str(), "Monthly");
        assert_eq!(Tab::Sessions.as_str(), "Sessions");
        assert_eq!(Tab::Projects.as_str(), "Projects");
        assert_eq!(Tab::Stats.as_str(), "Stats");
    }

    #[test]
    fn test_tab_short_name() {
        assert_eq!(Tab::Overview.short_name(), "Ovw");
        assert_eq!(Tab::Models.short_name(), "Mod");
        assert_eq!(Tab::Agents.short_name(), "Agt");
        assert_eq!(Tab::Daily.short_name(), "Day");
        assert_eq!(Tab::Hourly.short_name(), "Hr");
        assert_eq!(Tab::Minutely.short_name(), "Min");
        assert_eq!(Tab::Monthly.short_name(), "Mon");
        assert_eq!(Tab::Sessions.short_name(), "Ses");
        assert_eq!(Tab::Projects.short_name(), "Prj");
        assert_eq!(Tab::Stats.short_name(), "Sta");
    }

    /// `--merge-worktrees` has to survive into an interactive launch.
    ///
    /// The rollup used to be hardcoded to the default here, so the flag parsed
    /// fine, changed `--light`/`--json` output, and was then silently dropped when
    /// the same command opened the TUI — the user saw unmerged rows with no
    /// indication their flag had been ignored.
    #[test]
    fn tui_config_seeds_the_initial_worktree_rollup() {
        let merged = App::new_with_cached_data(
            TuiConfig {
                worktree_rollup: tokscale_core::WorktreeRollup::MergeIntoRepo,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(
            merged.worktree_rollup,
            tokscale_core::WorktreeRollup::MergeIntoRepo
        );

        // And the default stays per-worktree when the flag is absent.
        let plain = App::new_with_cached_data(TuiConfig::default(), None).unwrap();
        assert_eq!(
            plain.worktree_rollup,
            tokscale_core::WorktreeRollup::Separate
        );
    }

    #[test]
    fn test_reset_selection() {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: None,
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(config, None).unwrap();

        app.selected_index = 5;
        app.scroll_offset = 3;
        app.selected_graph_cell = Some((2, 4));

        app.reset_selection();

        assert_eq!(app.selected_index, 0);
        assert_eq!(app.scroll_offset, 0);
        assert_eq!(app.selected_graph_cell, None);
    }

    #[test]
    fn test_move_selection_up() {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: None,
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(config, None).unwrap();

        // Add some mock data
        app.data.models = vec![
            ModelUsage {
                model: "model1".to_string(),
                color_key: "model1".to_string(),
                provider: "provider1".to_string(),
                client: "opencode".to_string(),
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                performance: Default::default(),
                session_count: 1,
                workspace_key: None,
                workspace_label: None,
                machine: None,
                group_key: String::new(),
                daily: Vec::new(),
            },
            ModelUsage {
                model: "model2".to_string(),
                color_key: "model2".to_string(),
                provider: "provider2".to_string(),
                client: "opencode".to_string(),
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                performance: Default::default(),
                session_count: 1,
                workspace_key: None,
                workspace_label: None,
                machine: None,
                group_key: String::new(),
                daily: Vec::new(),
            },
        ];

        app.selected_index = 1;
        app.move_selection_up();
        assert_eq!(app.selected_index, 0);

        // At top boundary - wraps to last item (index 1)
        app.move_selection_up();
        assert_eq!(app.selected_index, 1);
    }

    #[test]
    fn test_move_selection_down() {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: None,
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(config, None).unwrap();

        // Add some mock data
        app.data.models = vec![
            ModelUsage {
                model: "model1".to_string(),
                color_key: "model1".to_string(),
                provider: "provider1".to_string(),
                client: "opencode".to_string(),
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                performance: Default::default(),
                session_count: 1,
                workspace_key: None,
                workspace_label: None,
                machine: None,
                group_key: String::new(),
                daily: Vec::new(),
            },
            ModelUsage {
                model: "model2".to_string(),
                color_key: "model2".to_string(),
                provider: "provider2".to_string(),
                client: "opencode".to_string(),
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                performance: Default::default(),
                session_count: 1,
                workspace_key: None,
                workspace_label: None,
                machine: None,
                group_key: String::new(),
                daily: Vec::new(),
            },
        ];

        app.selected_index = 0;
        app.move_selection_down();
        assert_eq!(app.selected_index, 1);

        // At bottom boundary - wraps to first item (index 0)
        app.move_selection_down();
        assert_eq!(app.selected_index, 0);
    }

    #[test]
    fn test_clamp_selection() {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: None,
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(config, None).unwrap();

        // Add some mock data
        app.data.models = vec![ModelUsage {
            model: "model1".to_string(),
            color_key: "model1".to_string(),
            provider: "provider1".to_string(),
            client: "opencode".to_string(),
            tokens: TokenBreakdown::default(),
            cost: 0.0,
            performance: Default::default(),
            session_count: 1,
            workspace_key: None,
            workspace_label: None,
            machine: None,
            group_key: String::new(),
            daily: Vec::new(),
        }];

        // Set selection beyond bounds
        app.selected_index = 10;
        app.clamp_selection();
        assert_eq!(app.selected_index, 0);

        // Empty data
        app.data.models.clear();
        app.selected_index = 5;
        app.clamp_selection();
        assert_eq!(app.selected_index, 0);
        assert_eq!(app.scroll_offset, 0);
    }

    #[test]
    fn test_set_sort() {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: None,
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(config, None).unwrap();

        // Initial state
        assert_eq!(app.sort_field, SortField::Cost);
        assert_eq!(app.sort_direction, SortDirection::Descending);

        // Change to different field
        app.set_sort(SortField::Tokens);
        assert_eq!(app.sort_field, SortField::Tokens);
        assert_eq!(app.sort_direction, SortDirection::Descending);

        // Toggle same field
        app.set_sort(SortField::Tokens);
        assert_eq!(app.sort_field, SortField::Tokens);
        assert_eq!(app.sort_direction, SortDirection::Ascending);

        // Toggle again
        app.set_sort(SortField::Tokens);
        assert_eq!(app.sort_field, SortField::Tokens);
        assert_eq!(app.sort_direction, SortDirection::Descending);
    }

    #[test]
    fn test_should_quit() {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: None,
            ..Default::default()
        };
        let app = App::new_with_cached_data(config, None).unwrap();

        assert!(!app.should_quit);
    }

    #[test]
    #[serial_test::serial]
    fn app_uses_saved_theme_when_cli_theme_is_absent() {
        let temp = tempfile::TempDir::new().unwrap();
        let previous_config_dir = env::var_os("TOKSCALE_CONFIG_DIR");
        unsafe {
            env::set_var("TOKSCALE_CONFIG_DIR", temp.path());
        }
        fs::write(
            temp.path().join("settings.json"),
            r#"{"colorPalette":"halloween"}"#,
        )
        .unwrap();

        let config = TuiConfig {
            theme: String::new(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: None,
            ..Default::default()
        };
        let app = App::new_with_cached_data(config, None).unwrap();

        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("TOKSCALE_CONFIG_DIR", value),
                None => env::remove_var("TOKSCALE_CONFIG_DIR"),
            }
        }
        assert_eq!(app.theme.name, ThemeName::Halloween);
    }

    #[test]
    #[serial_test::serial]
    fn app_explicit_cli_theme_overrides_saved_theme() {
        let temp = tempfile::TempDir::new().unwrap();
        let previous_config_dir = env::var_os("TOKSCALE_CONFIG_DIR");
        unsafe {
            env::set_var("TOKSCALE_CONFIG_DIR", temp.path());
        }
        fs::write(
            temp.path().join("settings.json"),
            r#"{"colorPalette":"halloween"}"#,
        )
        .unwrap();

        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: None,
            ..Default::default()
        };
        let app = App::new_with_cached_data(config, None).unwrap();

        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("TOKSCALE_CONFIG_DIR", value),
                None => env::remove_var("TOKSCALE_CONFIG_DIR"),
            }
        }
        assert_eq!(app.theme.name, ThemeName::Blue);
    }

    // ── Helper ──────────────────────────────────────────────────────

    fn make_app() -> App {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: None,
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(config, None).unwrap();
        app.settings.tui_language = TuiLanguage::En;
        app
    }

    fn usage_output(provider: &str, account: Option<UsageAccount>) -> UsageOutput {
        UsageOutput {
            freshness: None,
            provider: provider.to_string(),
            account,
            credential_source: None,
            plan: Some("Pro".to_string()),
            email: None,
            metrics: vec![UsageMetric {
                label: "Session".to_string(),
                used_percent: 20.0,
                remaining_percent: 80.0,
                remaining_label: Some("80% left".to_string()),
                resets_at: None,
            }],
            reset_credits: None,
            credit_status: None,
            spend_control: None,
        }
    }

    fn sample_subscription_usage() -> Vec<UsageOutput> {
        vec![usage_output(
            "Codex",
            Some(UsageAccount {
                id: "acct_work".to_string(),
                label: Some("work".to_string()),
                is_active: true,
            }),
        )]
    }

    fn sample_usage_fetcher() -> UsageFetchReport {
        UsageFetchReport {
            outputs: sample_subscription_usage(),
            diagnostics: Vec::new(),
        }
    }

    fn failing_usage_fetcher() -> UsageFetchReport {
        UsageFetchReport {
            outputs: Vec::new(),
            diagnostics: vec![UsageFetchDiagnostic::new(
                "Codex",
                None,
                "token refresh failed",
            )],
        }
    }

    fn partial_usage_fetcher() -> UsageFetchReport {
        UsageFetchReport {
            outputs: sample_subscription_usage(),
            diagnostics: vec![UsageFetchDiagnostic::new(
                "Codex",
                Some(UsageAccount {
                    id: "acct_personal".to_string(),
                    label: Some("personal".to_string()),
                    is_active: false,
                }),
                "usage endpoint rejected credentials",
            )],
        }
    }

    fn drain_usage_fetch(app: &mut App) {
        for _ in 0..20 {
            app.on_tick();
            if !app.is_fetching_usage() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn test_codex_usage_sort_moves_active_account_to_first_codex_row() {
        let mut app = make_app();
        app.subscription_usage = vec![
            usage_output("Claude", None),
            usage_output(
                "Codex",
                Some(UsageAccount {
                    id: "acct_work".to_string(),
                    label: Some("work".to_string()),
                    is_active: true,
                }),
            ),
            usage_output("Warp/Oz", None),
            usage_output(
                "Codex",
                Some(UsageAccount {
                    id: "acct_personal".to_string(),
                    label: Some("personal".to_string()),
                    is_active: false,
                }),
            ),
        ];

        app.mark_active_codex_account("acct_personal");
        app.sort_codex_subscription_usage();

        assert_eq!(app.subscription_usage[0].provider, "Claude");
        assert_eq!(app.subscription_usage[2].provider, "Warp/Oz");
        let codex_ids = app
            .subscription_usage
            .iter()
            .filter(|usage| usage.provider == "Codex")
            .filter_map(|usage| usage.account.as_ref().map(|account| account.id.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(codex_ids, vec!["acct_personal", "acct_work"]);
        assert!(app.subscription_usage[1]
            .account
            .as_ref()
            .is_some_and(|account| account.is_active));
    }

    #[test]
    fn test_app_no_filter_default_matches_default_set() {
        // Regression for an Oracle-flagged HIGH bug: the no-filter TUI
        // default and the `submit` warm-cache filter set drifted apart,
        // making every TUI launch after submit a stale-cache reuse
        // instead of a fresh hit. Both paths now go through
        // `ClientFilter::default_set()`; assert it stays that way.
        let app = make_app();
        let actual = app.enabled_clients.borrow().clone();
        let expected = ClientFilter::default_set();
        assert_eq!(
            actual, expected,
            "no-filter App default drifted from ClientFilter::default_set() — \
             warm cache and TUI launch will mismatch"
        );
        assert!(
            !actual.contains(&ClientFilter::Synthetic),
            "no-filter default must not include Synthetic (opt-in only)"
        );
    }

    fn make_app_with_models(n: usize) -> App {
        let mut app = make_app();
        app.data.models = (0..n)
            .map(|i| ModelUsage {
                model: format!("model{}", i),
                color_key: format!("model{}", i),
                provider: "provider".to_string(),
                client: "opencode".to_string(),
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                performance: Default::default(),
                session_count: 1,
                workspace_key: None,
                workspace_label: None,
                machine: None,
                group_key: String::new(),
                daily: Vec::new(),
            })
            .collect();
        app
    }

    fn daily_usage(date: &str, cost: f64, models: Vec<(&str, &str, f64)>) -> DailyUsage {
        let mut model_breakdown = BTreeMap::new();
        let mut total_tokens = TokenBreakdown::default();
        let mut total_cost = 0.0;

        for (model, provider, model_cost) in models {
            let tokens = TokenBreakdown {
                input: (model_cost * 100.0) as u64,
                output: 10,
                cache_read: 5,
                cache_write: 0,
                reasoning: 0,
                cache_hit_rate_incomplete: false,
            };
            total_tokens.input = total_tokens.input.saturating_add(tokens.input);
            total_tokens.output = total_tokens.output.saturating_add(tokens.output);
            total_tokens.cache_read = total_tokens.cache_read.saturating_add(tokens.cache_read);
            total_cost += model_cost;

            model_breakdown.insert(
                model.to_string(),
                DailyModelInfo {
                    provider: provider.to_string(),
                    display_name: model.to_string(),
                    color_key: model.to_string(),
                    tokens,
                    cost: model_cost,
                    messages: 1,
                    performance: Default::default(),
                },
            );
        }

        let mut source_breakdown = BTreeMap::new();
        source_breakdown.insert(
            "claude".to_string(),
            DailySourceInfo {
                tokens: total_tokens.clone(),
                cost: total_cost,
                models: model_breakdown,
            },
        );

        DailyUsage {
            date: NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
            tokens: total_tokens,
            cost: if cost > 0.0 { cost } else { total_cost },
            source_breakdown,
            message_count: 1,
            turn_count: 1,
        }
    }

    fn minutely_usage(datetime: &str, input_tokens: u64, cost: f64) -> MinutelyUsage {
        MinutelyUsage {
            datetime: NaiveDateTime::parse_from_str(datetime, "%Y-%m-%d %H:%M:%S").unwrap(),
            tokens: TokenBreakdown {
                input: input_tokens,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
                cache_hit_rate_incomplete: false,
            },
            cost,
            clients: BTreeSet::new(),
            models: BTreeMap::new(),
            message_count: 1,
            turn_count: 1,
        }
    }

    #[test]
    fn test_get_sorted_minutely_reuses_cached_order_for_same_sort() {
        let mut app = make_app();
        app.data.minutely = vec![
            minutely_usage("2026-05-20 10:00:00", 10, 1.0),
            minutely_usage("2026-05-20 10:01:00", 20, 9.0),
        ];

        let first = app
            .get_sorted_minutely()
            .iter()
            .map(|entry| entry.datetime)
            .collect::<Vec<_>>();
        assert_eq!(
            first,
            vec![
                NaiveDateTime::parse_from_str("2026-05-20 10:01:00", "%Y-%m-%d %H:%M:%S").unwrap(),
                NaiveDateTime::parse_from_str("2026-05-20 10:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
            ]
        );

        app.data.minutely.swap(0, 1);

        let second = app
            .get_sorted_minutely()
            .iter()
            .map(|entry| entry.datetime)
            .collect::<Vec<_>>();
        assert_eq!(
            second,
            vec![
                NaiveDateTime::parse_from_str("2026-05-20 10:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
                NaiveDateTime::parse_from_str("2026-05-20 10:01:00", "%Y-%m-%d %H:%M:%S").unwrap(),
            ],
            "unchanged data should reuse the cached sorted index order"
        );
    }

    #[test]
    fn test_get_sorted_minutely_invalidates_cache_when_sort_changes() {
        let mut app = make_app();
        app.data.minutely = vec![
            minutely_usage("2026-05-20 10:00:00", 10, 1.0),
            minutely_usage("2026-05-20 10:01:00", 20, 9.0),
        ];
        let _ = app.get_sorted_minutely();

        app.data.minutely.swap(0, 1);
        app.set_sort(SortField::Date);

        let sorted = app
            .get_sorted_minutely()
            .iter()
            .map(|entry| entry.datetime)
            .collect::<Vec<_>>();
        assert_eq!(
            sorted,
            vec![
                NaiveDateTime::parse_from_str("2026-05-20 10:01:00", "%Y-%m-%d %H:%M:%S").unwrap(),
                NaiveDateTime::parse_from_str("2026-05-20 10:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
            ],
            "changing sort key should rebuild the minutely sorted cache"
        );
    }

    #[test]
    fn test_get_sorted_minutely_invalidates_cache_when_data_updates() {
        let mut app = make_app();
        app.data.minutely = vec![
            minutely_usage("2026-05-20 10:00:00", 10, 1.0),
            minutely_usage("2026-05-20 10:01:00", 20, 9.0),
        ];
        let _ = app.get_sorted_minutely();

        let refreshed = UsageData {
            minutely: vec![
                minutely_usage("2026-05-20 10:02:00", 30, 2.0),
                minutely_usage("2026-05-20 10:03:00", 40, 12.0),
            ],
            ..Default::default()
        };
        app.update_data(refreshed);

        let sorted = app
            .get_sorted_minutely()
            .iter()
            .map(|entry| entry.datetime)
            .collect::<Vec<_>>();
        assert_eq!(
            sorted,
            vec![
                NaiveDateTime::parse_from_str("2026-05-20 10:03:00", "%Y-%m-%d %H:%M:%S").unwrap(),
                NaiveDateTime::parse_from_str("2026-05-20 10:02:00", "%Y-%m-%d %H:%M:%S").unwrap(),
            ],
            "update_data should clear stale minutely sorted cache entries"
        );
    }

    fn monthly_usage(month: &str, input_tokens: u64, cost: f64) -> MonthlyUsage {
        MonthlyUsage {
            month: month.to_string(),
            tokens: TokenBreakdown {
                input: input_tokens,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
                cache_hit_rate_incomplete: false,
            },
            cost,
            message_count: 1,
            turn_count: 1,
        }
    }

    #[test]
    fn test_get_sorted_monthly_defaults_to_date_descending() {
        let mut app = make_app();
        app.switch_tab(Tab::Monthly);
        app.data.monthly = vec![
            monthly_usage("2026-03", 100, 1.0),
            monthly_usage("2026-05", 200, 2.0),
            monthly_usage("2026-04", 300, 3.0),
        ];

        let sorted = app
            .get_sorted_monthly()
            .iter()
            .map(|m| m.month.as_str())
            .collect::<Vec<_>>();
        assert_eq!(sorted, vec!["2026-05", "2026-04", "2026-03"]);
    }

    #[test]
    fn test_get_sorted_monthly_by_cost() {
        let mut app = make_app();
        app.current_tab = Tab::Monthly;
        app.sort_field = SortField::Cost;
        app.sort_direction = SortDirection::Ascending;
        app.data.monthly = vec![
            monthly_usage("2026-05", 100, 3.0),
            monthly_usage("2026-04", 100, 1.0),
            monthly_usage("2026-06", 100, 2.0),
        ];

        let sorted = app
            .get_sorted_monthly()
            .iter()
            .map(|m| m.month.as_str())
            .collect::<Vec<_>>();
        assert_eq!(sorted, vec!["2026-04", "2026-06", "2026-05"]);
    }

    #[test]
    fn test_get_sorted_monthly_detail_days_filters_by_month() {
        let mut app = make_app();
        app.current_tab = Tab::Monthly;
        app.selected_monthly_detail_month = Some("2026-05".to_string());
        app.data.daily = vec![
            daily_usage("2026-05-10", 1.0, vec![("model-a", "openai", 1.0)]),
            daily_usage("2026-05-20", 2.0, vec![("model-b", "anthropic", 2.0)]),
            daily_usage("2026-06-01", 3.0, vec![("model-c", "google", 3.0)]),
        ];

        let days = app.get_sorted_monthly_detail_days();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].date.to_string(), "2026-05-20");
        assert_eq!(days[1].date.to_string(), "2026-05-10");
    }

    #[test]
    fn test_open_monthly_detail_shows_daily_breakdown() {
        let mut app = make_app();
        app.switch_tab(Tab::Monthly);
        app.data.monthly = vec![
            monthly_usage("2026-05", 100, 1.0),
            monthly_usage("2026-04", 200, 2.0),
        ];
        app.data.daily = vec![
            daily_usage("2026-05-10", 1.0, vec![("model-a", "openai", 1.0)]),
            daily_usage("2026-04-05", 2.0, vec![("model-b", "anthropic", 2.0)]),
        ];

        app.handle_key_event(key(KeyCode::Enter));

        assert!(app.is_monthly_detail_active());
        assert_eq!(app.monthly_detail_month(), Some("2026-05"));
        assert_eq!(app.get_sorted_monthly_detail_days().len(), 1);
        assert_eq!(app.selected_index, 0);
    }

    #[test]
    fn test_esc_closes_monthly_detail_and_restores_selection() {
        let mut app = make_app();
        app.switch_tab(Tab::Monthly);
        app.data.monthly = vec![
            monthly_usage("2026-05", 100, 1.0),
            monthly_usage("2026-04", 200, 2.0),
        ];
        app.data.daily = vec![
            daily_usage("2026-05-10", 1.0, vec![("model-a", "openai", 1.0)]),
            daily_usage("2026-04-05", 2.0, vec![("model-b", "anthropic", 2.0)]),
        ];

        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.is_monthly_detail_active());

        app.handle_key_event(key(KeyCode::Esc));

        assert!(!app.is_monthly_detail_active());
        assert_eq!(app.monthly_detail_month(), None);
        assert_eq!(app.current_tab, Tab::Monthly);
    }

    #[test]
    fn test_close_monthly_detail_restores_saved_viewport() {
        let mut app = make_app();
        app.switch_tab(Tab::Monthly);
        app.data.monthly = (1..=10)
            .map(|month| monthly_usage(&format!("2026-{month:02}"), 100, 1.0))
            .collect();
        app.data.daily = vec![daily_usage(
            "2026-03-10",
            1.0,
            vec![("model-a", "openai", 1.0)],
        )];
        app.max_visible_items = 4;
        app.selected_index = 7;
        app.scroll_offset = 6;

        app.open_selected_monthly_detail();
        assert_eq!(app.monthly_detail_month(), Some("2026-03"));
        assert_eq!(app.scroll_offset, 0);

        app.close_monthly_detail();

        assert_eq!(app.selected_index, 7);
        assert_eq!(app.scroll_offset, 6);
    }

    #[test]
    fn test_switch_tab_clears_monthly_detail() {
        let mut app = make_app();
        app.switch_tab(Tab::Monthly);
        app.data.monthly = vec![monthly_usage("2026-05", 100, 1.0)];
        app.data.daily = vec![daily_usage(
            "2026-05-10",
            1.0,
            vec![("model-a", "openai", 1.0)],
        )];

        app.open_selected_monthly_detail();
        assert!(app.is_monthly_detail_active());

        app.switch_tab(Tab::Daily);

        assert!(!app.is_monthly_detail_active());
    }

    #[test]
    fn test_update_data_exits_monthly_detail_when_month_disappears() {
        let mut app = make_app();
        app.switch_tab(Tab::Monthly);
        app.data.monthly = vec![monthly_usage("2026-05", 100, 1.0)];
        app.data.daily = vec![daily_usage(
            "2026-05-10",
            1.0,
            vec![("model-a", "openai", 1.0)],
        )];

        app.open_selected_monthly_detail();
        assert!(app.is_monthly_detail_active());

        app.update_data(UsageData {
            monthly: vec![monthly_usage("2026-04", 200, 2.0)],
            daily: vec![daily_usage(
                "2026-04-05",
                2.0,
                vec![("model-b", "anthropic", 2.0)],
            )],
            ..Default::default()
        });

        assert!(!app.is_monthly_detail_active());
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn key_with_mod(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    // ── handle_key_event: quit ──────────────────────────────────────

    #[test]
    fn test_handle_key_quit_q() {
        let mut app = make_app();
        let quit = app.handle_key_event(key(KeyCode::Char('q')));
        assert!(quit);
        assert!(app.should_quit);
    }

    #[test]
    fn test_handle_key_quit_ctrl_c() {
        let mut app = make_app();
        let quit = app.handle_key_event(key_with_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(quit);
        assert!(app.should_quit);
    }

    #[test]
    fn test_handle_key_quit_q_russian_layout() {
        // Physical `Q` on a Russian layout produces 'й'; it must still quit.
        let mut app = make_app();
        let quit = app.handle_key_event(key(KeyCode::Char('й')));
        assert!(quit);
        assert!(app.should_quit);
    }

    #[test]
    fn test_handle_key_quit_ctrl_c_russian_layout() {
        // Physical `C` on a Russian layout produces 'с'; Ctrl+С must still quit.
        let mut app = make_app();
        let quit = app.handle_key_event(key_with_mod(KeyCode::Char('с'), KeyModifiers::CONTROL));
        assert!(quit);
        assert!(app.should_quit);
    }

    // ── handle_key_event: tab switching ─────────────────────────────

    #[test]
    fn test_handle_key_tab_switch() {
        let mut app = make_app();
        assert_eq!(app.current_tab, Tab::Overview);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Usage);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Models);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Daily);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Hourly);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Monthly);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Sessions);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Projects);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Stats);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Agents);

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.current_tab, Tab::Overview);
    }

    #[test]
    fn test_handle_key_backtab_switch() {
        let mut app = make_app();
        assert_eq!(app.current_tab, Tab::Overview);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Agents);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Stats);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Projects);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Sessions);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Monthly);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Hourly);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Daily);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Models);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Usage);

        app.handle_key_event(key(KeyCode::BackTab));
        assert_eq!(app.current_tab, Tab::Overview);
    }

    #[test]
    fn test_handle_key_tab_switch_with_minutely_enabled_includes_minutely() {
        let mut app = make_app();
        app.settings.minutely_tab_enabled = true;
        assert_eq!(app.current_tab, Tab::Overview);

        for expected in [
            Tab::Usage,
            Tab::Models,
            Tab::Daily,
            Tab::Hourly,
            Tab::Minutely,
            Tab::Monthly,
            Tab::Sessions,
            Tab::Projects,
            Tab::Stats,
            Tab::Agents,
            Tab::Overview,
        ] {
            app.handle_key_event(key(KeyCode::Tab));
            assert_eq!(app.current_tab, expected);
        }
    }

    #[test]
    fn test_initial_minutely_tab_clamps_to_overview_when_flag_off() {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: Some(Tab::Minutely),
            ..Default::default()
        };
        let app = App::new_with_cached_data(config, Some(UsageData::default())).unwrap();
        assert_eq!(app.current_tab, Tab::Overview);
    }

    #[test]
    fn test_get_sorted_agents_by_cost_desc() {
        let mut app = make_app();
        app.data.agents = vec![
            AgentUsage {
                agent: "builder".to_string(),
                clients: "opencode".to_string(),
                tokens: TokenBreakdown {
                    input: 10,
                    output: 5,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                    cache_hit_rate_incomplete: false,
                },
                cost: 3.0,
                message_count: 1,
            },
            AgentUsage {
                agent: "reviewer".to_string(),
                clients: "roocode".to_string(),
                tokens: TokenBreakdown {
                    input: 50,
                    output: 20,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                    cache_hit_rate_incomplete: false,
                },
                cost: 7.0,
                message_count: 2,
            },
        ];

        let agents = app.get_sorted_agents();
        assert_eq!(agents[0].agent, "reviewer");
        assert_eq!(agents[1].agent, "builder");
    }

    #[test]
    fn test_get_sorted_agents_by_tokens_asc() {
        let mut app = make_app();
        app.sort_field = SortField::Tokens;
        app.sort_direction = SortDirection::Ascending;
        app.data.agents = vec![
            AgentUsage {
                agent: "builder".to_string(),
                clients: "opencode".to_string(),
                tokens: TokenBreakdown {
                    input: 100,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                    cache_hit_rate_incomplete: false,
                },
                cost: 1.0,
                message_count: 1,
            },
            AgentUsage {
                agent: "reviewer".to_string(),
                clients: "roocode".to_string(),
                tokens: TokenBreakdown {
                    input: 20,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                    cache_hit_rate_incomplete: false,
                },
                cost: 5.0,
                message_count: 1,
            },
        ];

        let agents = app.get_sorted_agents();
        assert_eq!(agents[0].agent, "reviewer");
        assert_eq!(agents[1].agent, "builder");
    }

    #[test]
    fn test_handle_key_left_right_switch() {
        let mut app = make_app();
        app.handle_key_event(key(KeyCode::Right));
        assert_eq!(app.current_tab, Tab::Usage);

        app.handle_key_event(key(KeyCode::Right));
        assert_eq!(app.current_tab, Tab::Models);

        app.handle_key_event(key(KeyCode::Left));
        assert_eq!(app.current_tab, Tab::Usage);
    }

    #[test]
    fn test_handle_key_tab_resets_selection() {
        let mut app = make_app_with_models(5);
        app.selected_index = 3;
        app.scroll_offset = 1;
        app.selected_graph_cell = Some((2, 4));

        app.handle_key_event(key(KeyCode::Tab));
        assert_eq!(app.selected_index, 0);
        assert_eq!(app.scroll_offset, 0);
        assert_eq!(app.selected_graph_cell, None);
    }

    #[test]
    fn test_enter_on_daily_opens_selected_day_detail_rows() {
        let mut app = make_app();
        app.current_tab = Tab::Daily;
        app.sort_field = SortField::Date;
        app.sort_direction = SortDirection::Descending;
        app.data.daily = vec![
            daily_usage("2026-05-10", 1.0, vec![("old-model", "anthropic", 1.0)]),
            daily_usage(
                "2026-05-17",
                7.0,
                vec![("target-a", "openai", 5.0), ("target-b", "anthropic", 2.0)],
            ),
            daily_usage("2026-05-18", 3.0, vec![("other-model", "google", 3.0)]),
        ];

        app.selected_index = 0;
        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Enter));

        assert_eq!(app.get_current_list_len(), 5);
        assert_eq!(app.selected_index, 1);
        assert_eq!(app.daily_rows()[2].1.unwrap().model, "target-a");
        app.handle_key_event(key(KeyCode::Enter));
        assert_eq!(app.get_current_list_len(), 3);
    }

    #[test]
    fn daily_double_click_and_refresh_track_model_identity() {
        let mut app = make_app();
        app.current_tab = Tab::Daily;
        app.data.daily = vec![daily_usage(
            "2026-05-10",
            3.0,
            vec![("alpha", "openai", 2.0), ("beta", "openai", 1.0)],
        )];
        let now = Instant::now();
        let day = app.daily_selection().unwrap();
        app.click_daily_row(&day, now);
        assert!(app.expanded_day.is_none());
        app.click_daily_row(&day, now + Duration::from_millis(100));
        let (day, detail) = app.daily_rows()[1];
        app.click_daily_row(&DailySelection::new(day.date, detail), now);
        assert_eq!(app.daily_rows()[1].1.unwrap().model, "alpha");
        app.update_data(UsageData {
            daily: vec![daily_usage(
                "2026-05-10",
                4.0,
                vec![("alpha", "openai", 1.0), ("beta", "openai", 3.0)],
            )],
            ..Default::default()
        });
        assert_eq!(app.selected_index, 2);
        app.update_data(UsageData {
            daily: vec![daily_usage(
                "2026-05-10",
                3.0,
                vec![("beta", "openai", 3.0)],
            )],
            ..Default::default()
        });
        assert_eq!(app.selected_index, 0);
        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Enter));
        assert_eq!(app.selected_index, 0);
        assert!(app.expanded_day.is_none());
    }

    #[test]
    fn test_esc_from_daily_detail_restores_daily_selection() {
        let mut app = make_app();
        app.current_tab = Tab::Daily;
        app.sort_field = SortField::Date;
        app.sort_direction = SortDirection::Descending;
        app.data.daily = vec![
            daily_usage("2026-05-10", 1.0, vec![("old-model", "anthropic", 1.0)]),
            daily_usage(
                "2026-05-17",
                7.0,
                vec![("target-a", "openai", 5.0), ("target-b", "anthropic", 2.0)],
            ),
            daily_usage("2026-05-18", 3.0, vec![("other-model", "google", 3.0)]),
        ];

        app.max_visible_items = 2;
        app.selected_index = 1;
        app.scroll_offset = 1;
        app.handle_key_event(key(KeyCode::Enter));
        app.handle_key_event(key(KeyCode::Down));
        assert_eq!(app.selected_index, 2);
        assert_eq!(app.get_current_list_len(), 5);

        app.handle_key_event(key(KeyCode::Esc));

        assert_eq!(app.current_tab, Tab::Daily);
        assert_eq!(app.selected_index, 1);
        assert_eq!(app.scroll_offset, 1);
        assert_eq!(app.get_current_list_len(), 3);
    }

    fn trend_model(name: &str, cost: f64, days: &[&str]) -> ModelUsage {
        ModelUsage {
            model: name.to_string(),
            color_key: name.to_string(),
            provider: "anthropic".to_string(),
            client: "claude".to_string(),
            workspace_key: None,
            workspace_label: None,
            machine: None,
            tokens: TokenBreakdown::default(),
            cost,
            performance: Default::default(),
            session_count: 1,
            group_key: format!("key:{name}"),
            daily: days
                .iter()
                .map(|date| ModelDayUsage {
                    date: NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
                    tokens: TokenBreakdown::default(),
                    cost: 1.0,
                    messages: 1,
                    performance: Default::default(),
                })
                .collect(),
        }
    }

    fn models_app() -> App {
        let mut app = make_app();
        app.current_tab = Tab::Models;
        app.sort_field = SortField::Cost;
        app.sort_direction = SortDirection::Descending;
        app.data.models = vec![
            trend_model("cheap", 1.0, &["2026-05-01"]),
            trend_model("target", 5.0, &["2026-05-01", "2026-05-03", "2026-05-02"]),
            trend_model("pricey", 9.0, &["2026-05-02"]),
        ];
        app
    }

    #[test]
    fn test_enter_on_models_opens_trend_newest_first_and_esc_restores_list() {
        let mut app = models_app();
        app.selected_index = 1; // "target" under cost-descending

        app.handle_key_event(key(KeyCode::Enter));

        assert!(app.is_model_trend_active());
        assert_eq!(app.model_trend_model().unwrap().model, "target");
        let dates: Vec<String> = app
            .get_sorted_model_trend_rows()
            .iter()
            .map(|day| day.date.to_string())
            .collect();
        assert_eq!(dates, ["2026-05-03", "2026-05-02", "2026-05-01"]);
        assert_eq!(app.get_current_list_len(), 3);

        app.handle_key_event(key(KeyCode::Esc));

        assert!(!app.is_model_trend_active());
        assert_eq!(app.sort_field, SortField::Cost);
        assert_eq!(app.sort_direction, SortDirection::Descending);
        assert_eq!(app.selected_index, 1);
        assert_eq!(app.get_current_list_len(), 3);
    }

    #[test]
    fn test_sorting_inside_trend_does_not_change_models_sort() {
        let mut app = models_app();
        app.selected_index = 1;
        app.handle_key_event(key(KeyCode::Enter));
        app.handle_key_event(key(KeyCode::Char('t')));
        assert_eq!(app.sort_field, SortField::Tokens);

        app.switch_tab(Tab::Daily);
        app.switch_tab(Tab::Models);

        assert!(!app.is_model_trend_active());
        assert_eq!(app.sort_field, SortField::Cost);
    }

    #[test]
    fn test_update_data_exits_trend_when_its_model_disappears() {
        let mut app = models_app();
        app.selected_index = 1;
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.is_model_trend_active());

        app.update_data(UsageData {
            models: vec![trend_model("cheap", 1.0, &["2026-05-01"])],
            ..Default::default()
        });

        assert!(!app.is_model_trend_active());
        assert_eq!(app.sort_field, SortField::Cost);
    }

    #[test]
    fn test_enter_does_not_open_a_trend_for_rows_painted_from_cache() {
        // Cache hits rebuild rows without a daily series; a cache from before
        // `groupKey` also gives every row the same empty key. Neither may open
        // a trend until the background refresh delivers real rows.
        let mut cached = models_app();
        for model in &mut cached.data.models {
            model.daily.clear();
        }
        cached.selected_index = 1;
        cached.handle_key_event(key(KeyCode::Enter));
        assert!(!cached.is_model_trend_active());
        assert_eq!(cached.sort_field, SortField::Cost);

        let mut legacy = models_app();
        for model in &mut legacy.data.models {
            model.group_key.clear();
        }
        legacy.selected_index = 1;
        legacy.handle_key_event(key(KeyCode::Enter));
        assert!(!legacy.is_model_trend_active());
    }

    #[test]
    fn test_reset_selection_inside_a_trend_restores_the_models_list_sort() {
        let mut app = models_app();
        app.selected_index = 1;
        app.handle_key_event(key(KeyCode::Enter));
        assert_eq!(app.sort_field, SortField::Date);

        app.reset_selection();

        assert!(!app.is_model_trend_active());
        assert_eq!(app.sort_field, SortField::Cost);
        assert_eq!(app.sort_direction, SortDirection::Descending);
    }

    #[test]
    fn test_switching_tabs_from_a_trend_keeps_a_custom_models_list_sort() {
        let mut app = models_app();
        app.handle_key_event(key(KeyCode::Char('t')));
        let list_sort = (app.sort_field, app.sort_direction);
        assert_eq!(list_sort.0, SortField::Tokens);
        app.selected_index = 1;
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.is_model_trend_active());

        app.switch_tab(Tab::Daily);
        app.switch_tab(Tab::Models);

        assert!(!app.is_model_trend_active());
        assert_eq!((app.sort_field, app.sort_direction), list_sort);
    }

    #[test]
    fn test_close_daily_detail_reanchors_selection_by_date_after_sort_change() {
        let mut app = make_app();
        app.current_tab = Tab::Daily;
        app.sort_field = SortField::Date;
        app.sort_direction = SortDirection::Descending;
        app.data.daily = vec![
            daily_usage("2026-05-10", 1.0, vec![("old-model", "anthropic", 1.0)]),
            daily_usage(
                "2026-05-17",
                7.0,
                vec![("target-a", "openai", 5.0), ("target-b", "anthropic", 2.0)],
            ),
            daily_usage("2026-05-18", 3.0, vec![("other-model", "google", 3.0)]),
        ];

        app.selected_index = 1;
        let target_date = app.get_sorted_daily()[app.selected_index].date;

        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.expanded_day.is_some());
        assert_eq!(app.expanded_day, Some(target_date));

        app.handle_key_event(key(KeyCode::Char('c')));
        assert_eq!(app.sort_field, SortField::Cost);

        app.handle_key_event(key(KeyCode::Esc));

        assert!(app.expanded_day.is_none());
        let restored_index = app.selected_index;
        let restored_date = app.get_sorted_daily()[restored_index].date;
        assert_eq!(
            restored_date, target_date,
            "Closing detail after sort change should re-anchor on the original date"
        );
    }

    #[test]
    fn test_update_data_exits_daily_detail_when_date_disappears() {
        let mut app = make_app();
        app.current_tab = Tab::Daily;
        app.sort_field = SortField::Date;
        app.sort_direction = SortDirection::Descending;
        app.data.daily = vec![
            daily_usage("2026-05-10", 1.0, vec![("old-model", "anthropic", 1.0)]),
            daily_usage(
                "2026-05-17",
                7.0,
                vec![("target-a", "openai", 5.0), ("target-b", "anthropic", 2.0)],
            ),
            daily_usage("2026-05-18", 3.0, vec![("other-model", "google", 3.0)]),
        ];

        app.selected_index = 1;
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.expanded_day.is_some());

        let refreshed = UsageData {
            daily: vec![
                daily_usage("2026-05-10", 1.0, vec![("old-model", "anthropic", 1.0)]),
                daily_usage("2026-05-18", 3.0, vec![("other-model", "google", 3.0)]),
            ],
            ..Default::default()
        };
        app.update_data(refreshed);

        assert!(
            app.expanded_day.is_none(),
            "update_data should drop detail mode when the selected date is gone"
        );
        assert_eq!(app.expanded_day, None);
        assert!(app.get_sorted_daily_detail_rows().is_empty());
    }

    #[test]
    fn test_update_data_keeps_daily_detail_when_date_still_present() {
        let mut app = make_app();
        app.current_tab = Tab::Daily;
        app.sort_field = SortField::Date;
        app.sort_direction = SortDirection::Descending;
        app.data.daily = vec![
            daily_usage("2026-05-10", 1.0, vec![("old-model", "anthropic", 1.0)]),
            daily_usage(
                "2026-05-17",
                7.0,
                vec![("target-a", "openai", 5.0), ("target-b", "anthropic", 2.0)],
            ),
        ];

        app.selected_index = 1;
        let target_date = app.get_sorted_daily()[app.selected_index].date;
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.expanded_day.is_some());

        let refreshed = UsageData {
            daily: vec![
                daily_usage("2026-05-10", 1.0, vec![("old-model", "anthropic", 1.0)]),
                daily_usage(
                    "2026-05-17",
                    9.0,
                    vec![("target-a", "openai", 7.0), ("target-b", "anthropic", 2.0)],
                ),
            ],
            ..Default::default()
        };
        app.update_data(refreshed);

        assert!(app.expanded_day.is_some());
        assert_eq!(app.expanded_day, Some(target_date));
    }

    // ── handle_key_event: sort ──────────────────────────────────────

    #[test]
    fn test_handle_key_sort_cost() {
        let mut app = make_app();
        app.handle_key_event(key(KeyCode::Char('c')));
        assert_eq!(app.sort_field, SortField::Cost);
        assert_eq!(app.sort_direction, SortDirection::Ascending);
    }

    #[test]
    fn test_handle_key_sort_tokens() {
        let mut app = make_app();
        app.handle_key_event(key(KeyCode::Char('t')));
        assert_eq!(app.sort_field, SortField::Tokens);
        assert_eq!(app.sort_direction, SortDirection::Descending);
    }

    #[test]
    fn test_handle_key_sort_date() {
        let mut app = make_app();
        app.handle_key_event(key(KeyCode::Char('d')));
        assert_eq!(app.sort_field, SortField::Date);
        assert_eq!(app.sort_direction, SortDirection::Descending);
    }

    #[test]
    fn test_handle_key_sort_toggle_direction() {
        let mut app = make_app();
        app.handle_key_event(key(KeyCode::Char('t')));
        assert_eq!(app.sort_direction, SortDirection::Descending);

        app.handle_key_event(key(KeyCode::Char('t')));
        assert_eq!(app.sort_direction, SortDirection::Ascending);

        app.handle_key_event(key(KeyCode::Char('t')));
        assert_eq!(app.sort_direction, SortDirection::Descending);
    }

    #[test]
    fn test_switch_tab_restores_hourly_date_default() {
        let mut app = make_app();
        assert_eq!(app.sort_field, SortField::Cost);

        app.switch_tab(Tab::Hourly);
        assert_eq!(app.sort_field, SortField::Date);
        assert_eq!(app.sort_direction, SortDirection::Descending);

        app.switch_tab(Tab::Models);
        assert_eq!(app.sort_field, SortField::Cost);
        assert_eq!(app.sort_direction, SortDirection::Descending);
    }

    #[test]
    fn test_initial_hourly_tab_uses_hourly_sort_default() {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: Some(Tab::Hourly),
            ..Default::default()
        };

        let app = App::new_with_cached_data(config, None).unwrap();

        assert_eq!(app.current_tab, Tab::Hourly);
        assert_eq!(app.sort_field, SortField::Date);
        assert_eq!(app.sort_direction, SortDirection::Descending);
    }

    #[test]
    fn test_switch_tab_preserves_user_sort() {
        let mut app = make_app();
        app.switch_tab(Tab::Models);

        app.set_sort(SortField::Tokens);
        assert_eq!(app.sort_field, SortField::Tokens);
        assert_eq!(app.sort_direction, SortDirection::Descending);

        app.switch_tab(Tab::Daily);
        assert_eq!(app.sort_field, SortField::Cost);

        app.switch_tab(Tab::Models);
        assert_eq!(app.sort_field, SortField::Tokens);
        assert_eq!(app.sort_direction, SortDirection::Descending);
    }

    #[test]
    fn test_switch_tab_preserves_daily_sort_after_hourly_roundtrip() {
        let mut app = make_app();

        app.switch_tab(Tab::Daily);
        app.set_sort(SortField::Date);
        assert_eq!(app.sort_field, SortField::Date);
        assert_eq!(app.sort_direction, SortDirection::Descending);

        app.switch_tab(Tab::Hourly);
        assert_eq!(app.sort_field, SortField::Date);
        assert_eq!(app.sort_direction, SortDirection::Descending);

        app.switch_tab(Tab::Daily);
        assert_eq!(app.sort_field, SortField::Date);
        assert_eq!(app.sort_direction, SortDirection::Descending);
    }

    // ── handle_key_event: navigation ────────────────────────────────

    #[test]
    fn test_handle_key_navigation_up_down() {
        let mut app = make_app_with_models(5);
        assert_eq!(app.selected_index, 0);

        app.handle_key_event(key(KeyCode::Down));
        assert_eq!(app.selected_index, 1);

        app.handle_key_event(key(KeyCode::Down));
        assert_eq!(app.selected_index, 2);

        app.handle_key_event(key(KeyCode::Up));
        assert_eq!(app.selected_index, 1);

        app.handle_key_event(key(KeyCode::Up));
        assert_eq!(app.selected_index, 0);

        // At top boundary - wraps to last item (index 4, 5 models)
        app.handle_key_event(key(KeyCode::Up));
        assert_eq!(app.selected_index, 4);
    }

    #[test]
    fn test_handle_key_navigation_boundary() {
        let mut app = make_app_with_models(3);
        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Down));
        assert_eq!(app.selected_index, 2);

        // At bottom boundary - wraps to first item (index 0)
        app.handle_key_event(key(KeyCode::Down));
        assert_eq!(app.selected_index, 0);
    }

    // ── wrap-around navigation ──────────────────────────────────────

    #[test]
    fn test_move_selection_up_wraps_to_last() {
        let mut app = make_app_with_models(3);
        app.max_visible_items = 10;
        app.selected_index = 0;
        app.move_selection_up();
        assert_eq!(app.selected_index, 2);
    }

    #[test]
    fn test_move_selection_down_wraps_to_first() {
        let mut app = make_app_with_models(3);
        app.max_visible_items = 10;
        app.selected_index = 2;
        app.move_selection_down();
        assert_eq!(app.selected_index, 0);
        assert_eq!(app.scroll_offset, 0);
    }

    #[test]
    fn test_move_selection_up_empty_list_noop() {
        let mut app = make_app();
        app.data.models.clear();
        app.selected_index = 0;
        app.move_selection_up();
        assert_eq!(app.selected_index, 0);
    }

    #[test]
    fn test_move_selection_down_empty_list_noop() {
        let mut app = make_app();
        app.data.models.clear();
        app.selected_index = 0;
        app.move_selection_down();
        assert_eq!(app.selected_index, 0);
    }

    #[test]
    fn test_move_selection_up_wrap_scroll_offset() {
        let mut app = make_app_with_models(10);
        app.max_visible_items = 3;
        app.selected_index = 0;
        app.move_selection_up();
        // Should wrap to index 9 and scroll so last item is visible
        assert_eq!(app.selected_index, 9);
        assert_eq!(app.scroll_offset, 7); // 10 - 3 = 7
    }

    #[test]
    fn test_move_selection_down_wrap_resets_scroll() {
        let mut app = make_app_with_models(10);
        app.max_visible_items = 3;
        app.selected_index = 9;
        app.scroll_offset = 7;
        app.move_selection_down();
        assert_eq!(app.selected_index, 0);
        assert_eq!(app.scroll_offset, 0);
    }

    #[test]
    fn test_overview_scroll_keeps_rendered_capacity_after_resize() {
        let mut app = make_app_with_models(33);
        app.current_tab = Tab::Overview;
        app.set_max_visible_items(9);

        for _ in 0..32 {
            app.move_selection_down();
            app.handle_resize(120, 40);
            app.set_max_visible_items(9);
        }

        assert_eq!(app.selected_index, 32);
        assert_eq!(app.scroll_offset, 24);
    }

    // ── handle_key_event: theme ─────────────────────────────────────

    #[test]
    fn test_handle_key_theme_cycle() {
        let mut app = make_app();
        let initial_theme = app.theme.name;

        app.handle_key_event(key(KeyCode::Char('p')));
        assert_ne!(app.theme.name, initial_theme);

        for _ in 1..ThemeName::all().len() {
            app.handle_key_event(key(KeyCode::Char('p')));
        }
        assert_eq!(app.theme.name, initial_theme);
    }

    // Other app tests also save settings without taking the serial-test lock.
    // Give these disk-backed tests their own process instead of changing the
    // config directory underneath those tests.
    fn settings_test_runs_in_child(test_name: &str) -> bool {
        const MARKER: &str = "TOKSCALE_TUI_SETTINGS_TEST";
        if env::var(MARKER).as_deref() == Ok(test_name) {
            return true;
        }

        let temp = tempfile::TempDir::new().unwrap();
        let output = std::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("tui::app::tests::{test_name}"),
                "--nocapture",
            ])
            .env(MARKER, test_name)
            .env("TOKSCALE_CONFIG_DIR", temp.path())
            .env_remove("COLORFGBG")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        false
    }

    #[test]
    fn tui_follows_terminal_background_without_saved_light_mode() {
        if !settings_test_runs_in_child("tui_follows_terminal_background_without_saved_light_mode")
        {
            return;
        }

        let path = crate::paths::get_config_dir().join("settings.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // SAFETY: this body runs alone in a dedicated child test process.
        unsafe { env::set_var("COLORFGBG", "0;15") };

        fs::write(&path, b"{}").unwrap();
        assert!(make_app().theme.is_light());

        fs::write(&path, br#"{"tuiLightMode":false}"#).unwrap();
        assert!(!make_app().theme.is_light());

        unsafe { env::set_var("COLORFGBG", "15;0") };
        fs::write(&path, b"{}").unwrap();
        assert!(!make_app().theme.is_light());

        fs::write(&path, br#"{"tuiLightMode":true}"#).unwrap();
        assert!(make_app().theme.is_light());
    }

    #[test]
    fn offline_tui_blocks_background_and_interactive_network_actions() {
        if !settings_test_runs_in_child(
            "offline_tui_blocks_background_and_interactive_network_actions",
        ) {
            return;
        }
        tokscale_core::network::go_offline();
        let mut app = make_app();
        app.usage_fetcher = || panic!("offline usage must not start a fetcher");
        app.start_codex_login();
        assert!(!app.is_codex_login_running());
        app.reset_codex_rate_limits("offline-test-account");
        assert!(app.codex_reset_rx.is_none());
        app.maybe_refresh_remote_stats();
        assert!(app.remote_stats_rx.is_none());
        assert!(app.remote_stats_last_attempt.is_none());
        app.current_tab = Tab::Usage;
        app.refresh_usage();
        assert!(app.usage_rx.is_none());
        assert!(app.usage_fetch_attempted);
        assert!(!crate::should_auto_sync_cursor_for_local_report(
            &None, &None
        ));
        assert!(crate::amp::auto_sync_status().warning.is_none());
        assert!(
            crate::tui::remote::fetch_remote_stats("fixture", "fixture", "http://127.0.0.1:9")
                .unwrap_err()
                .to_string()
                .contains("offline")
        );

        app.background_loading = false;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| crate::tui::ui::render(frame, &mut app))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            rendered.contains("Offline: showing cached usage"),
            "{rendered}"
        );
    }

    #[test]
    fn tui_settings_changes_preserve_external_edits() {
        if !settings_test_runs_in_child("tui_settings_changes_preserve_external_edits") {
            return;
        }

        let path = crate::paths::get_config_dir().join("settings.json");
        let initial = Settings {
            auto_refresh_enabled: true,
            ..Settings::default()
        };
        let cases = [
            (
                key(KeyCode::Char('%')),
                "cacheMetric",
                serde_json::json!("hitRate"),
            ),
            (
                key(KeyCode::Char('p')),
                "colorPalette",
                serde_json::json!(initial.theme_name().next().as_str()),
            ),
            (
                key(KeyCode::Char('L')),
                "tuiLightMode",
                serde_json::json!(true),
            ),
            (
                key_with_mod(KeyCode::Char('R'), KeyModifiers::SHIFT),
                "autoRefreshEnabled",
                serde_json::json!(false),
            ),
            (
                key(KeyCode::Char('+')),
                "autoRefreshMs",
                serde_json::json!(70_000),
            ),
            (
                key(KeyCode::Char('-')),
                "autoRefreshMs",
                serde_json::json!(50_000),
            ),
        ];

        for (event, field, value) in cases {
            fs::write(&path, serde_json::to_vec(&initial).unwrap()).unwrap();
            let mut app = make_app();
            assert!(app.settings.usage.disabled_providers.is_empty());

            let mut expected = serde_json::to_value(&initial).unwrap();
            expected["usage"]["disabledProviders"] = serde_json::json!(["copilot"]);
            expected["colorPalette"] = serde_json::json!("halloween");
            expected["tuiLightMode"] = serde_json::json!(true);
            expected["autoRefreshEnabled"] = serde_json::json!(false);
            expected["autoRefreshMs"] = serde_json::json!(120_000);
            expected["defaultClients"] = serde_json::json!(["claude"]);
            expected["autosubmit"]["enabled"] = serde_json::json!(true);
            expected["futurePreference"] = serde_json::json!({"enabled": true});
            expected["usage"]["futureProviderOption"] = serde_json::json!(["keep", 7]);
            expected["scanner"]["futureScanOption"] = serde_json::json!("keep");
            expected["nativeTimeoutMs"] = serde_json::json!(1);
            expected[field] = serde_json::to_value(&initial).unwrap()[field].clone();
            fs::write(&path, serde_json::to_vec(&expected).unwrap()).unwrap();

            app.handle_key_event(event);

            expected[field] = value.clone();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved, expected, "unexpected settings after {event:?}");
            assert_eq!(serde_json::to_value(&app.settings).unwrap()[field], value);
            assert!(!app
                .status_message
                .as_deref()
                .unwrap()
                .contains("save failed"));
        }
    }

    #[test]
    fn tui_settings_changes_preserve_unknown_number_precision() {
        if !settings_test_runs_in_child("tui_settings_changes_preserve_unknown_number_precision") {
            return;
        }

        let path = crate::paths::get_config_dir().join("settings.json");
        let mut app = make_app();
        for number in [
            "18446744073709551617",
            "0.12345678901234567890123456789",
            "1e400",
        ] {
            let nested = format!(r#"{{ "values" : [ {number} ] }}"#);
            fs::write(
                &path,
                format!(r#"{{"futureNumber":{number},"futureObject":{nested}}}"#),
            )
            .unwrap();
            app.handle_key_event(key(KeyCode::Char('p')));
            let saved = fs::read_to_string(&path).unwrap();
            assert!(saved.contains(number), "number changed in {saved}");
            assert!(saved.contains(&nested), "nested JSON changed in {saved}");
            assert!(saved.contains(app.theme.name.as_str()));
            assert!(!app
                .status_message
                .as_deref()
                .unwrap()
                .contains("save failed"));
        }
    }

    #[test]
    fn daily_sort_survives_restart_per_tab() {
        if !settings_test_runs_in_child("daily_sort_survives_restart_per_tab") {
            return;
        }
        let path = crate::paths::get_config_dir().join("settings.json");
        fs::write(
            &path,
            r#"{"tuiSort":{"daily":["bad","ascending"],"models":["tokens","ascending"],"unknown":["date","descending"]},"other":42}"#,
        )
        .unwrap();
        let mut app = make_app();
        assert_eq!(
            app.settings.tui_sort.get(&Tab::Models),
            Some(&(SortField::Tokens, SortDirection::Ascending))
        );
        app.switch_tab(Tab::Daily);
        assert_eq!(app.sort_field, SortField::Cost);
        app.handle_key_event(key(KeyCode::Char('d')));
        app.save_pending_sort();
        app.handle_key_event(key(KeyCode::Char('d')));
        app.save_pending_sort();
        app.switch_tab(Tab::Hourly);
        app.handle_click_action(ClickAction::Sort(SortField::Tokens), Instant::now());
        app.save_pending_sort();
        let config = TuiConfig {
            initial_tab: Some(Tab::Daily),
            ..Default::default()
        };
        let mut restored = App::new_with_cached_data(config, None).unwrap();
        assert_eq!(
            (restored.sort_field, restored.sort_direction),
            (SortField::Date, SortDirection::Ascending)
        );
        restored.switch_tab(Tab::Hourly);
        assert_eq!(
            (restored.sort_field, restored.sort_direction),
            (SortField::Tokens, SortDirection::Descending)
        );
        restored.switch_tab(Tab::Models);
        assert_eq!(
            (restored.sort_field, restored.sort_direction),
            (SortField::Tokens, SortDirection::Ascending)
        );
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["other"], 42);
        fs::write(&path, "{").unwrap();
        restored.set_sort(SortField::Cost);
        restored.save_pending_sort();
        assert!(restored
            .status_message
            .unwrap()
            .contains("Failed to save sort"));
        assert_eq!(fs::read_to_string(path).unwrap(), "{");
    }

    #[test]
    fn percent_switches_cache_metric_in_tables_and_session_details() {
        if !settings_test_runs_in_child(
            "percent_switches_cache_metric_in_tables_and_session_details",
        ) {
            return;
        }
        let mut app = make_app();
        app.current_tab = Tab::Sessions;
        app.data
            .sessions
            .push(SessionUsage::new("codex", "cached-session"));
        app.handle_key_event(key_with_mod(KeyCode::Char('%'), KeyModifiers::SHIFT));
        assert_eq!(make_app().settings.cache_metric, CacheMetric::HitRate);

        app.handle_key_event(key(KeyCode::Char('s')));
        app.handle_key_event(key(KeyCode::Char('%')));
        assert_eq!(app.settings.cache_metric, CacheMetric::HitRate);
        app.handle_key_event(key(KeyCode::Esc));

        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.dialog_stack.is_active());
        app.handle_key_event(key(KeyCode::Char('%')));
        assert!(app.dialog_stack.is_active());
        assert_eq!(app.settings.cache_metric, CacheMetric::Multiplier);
        assert_eq!(make_app().settings.cache_metric, CacheMetric::Multiplier);
    }

    #[test]
    fn tui_settings_changes_preserve_sparse_external_edits() {
        if !settings_test_runs_in_child("tui_settings_changes_preserve_sparse_external_edits") {
            return;
        }

        let path = crate::paths::get_config_dir().join("settings.json");
        let mut app = make_app();
        app.handle_key_event(key(KeyCode::Char('L')));
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({"tuiLightMode": true}));

        let mut external = serde_json::json!({
            "futurePreference": {"enabled": true},
            "usage": {"disabledProviders": ["copilot"], "futureProviderOption": "keep"}
        });
        fs::write(&path, serde_json::to_vec(&external).unwrap()).unwrap();
        app.handle_key_event(key(KeyCode::Char('p')));
        external["colorPalette"] = app.theme.name.as_str().into();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, external);
    }

    #[test]
    fn tui_settings_changes_preserve_malformed_external_edits() {
        if !settings_test_runs_in_child("tui_settings_changes_preserve_malformed_external_edits") {
            return;
        }

        let path = crate::paths::get_config_dir().join("settings.json");
        for malformed in [r#"{"usage":{"disabledProviders":{"copilot":true}}}"#, "[]"] {
            for event in [key(KeyCode::Char('p')), key(KeyCode::Char('L'))] {
                fs::write(&path, b"{}").unwrap();
                let mut app = make_app();
                fs::write(&path, malformed).unwrap();

                app.handle_key_event(event);

                assert_eq!(fs::read_to_string(&path).unwrap(), malformed);
                assert!(app
                    .status_message
                    .as_deref()
                    .unwrap()
                    .contains("save failed"));
                if event.code == KeyCode::Char('p') {
                    assert_eq!(app.theme.name, ThemeName::Blue.next());
                } else {
                    assert_eq!(app.settings.tui_light_mode, Some(true));
                }
            }
        }
    }

    // ── handle_key_event: subagent roll-up ─────────────────────────

    #[test]
    fn test_sessions_tab_b_toggles_subagent_rollup() {
        let mut app = make_app();
        app.current_tab = Tab::Sessions;
        assert!(!app.roll_up_subagents);

        app.handle_key_event(key(KeyCode::Char('b')));
        assert!(app.roll_up_subagents);

        app.handle_key_event(key(KeyCode::Char('b')));
        assert!(!app.roll_up_subagents);
    }

    #[test]
    fn test_rollup_toggle_updates_list_length() {
        // given: three flat sessions; the rolled view collapses two
        // subagents into the parent row
        let mut app = make_app();
        app.current_tab = Tab::Sessions;
        let mk = |session_id: &str| {
            let mut s = SessionUsage::new("pi", session_id);
            s.cost = 1.0;
            s.message_count = 1;
            s
        };
        app.data.sessions = vec![mk("parent"), mk("child-1"), mk("child-2")];
        app.data.sessions_rolled = vec![mk("parent")];

        // when: toggled, selection/paging bounds must follow the rendered list
        assert_eq!(app.get_current_list_len(), 3);
        app.handle_key_event(key(KeyCode::Char('b')));
        assert_eq!(app.get_current_list_len(), 1);
    }

    #[test]
    fn test_b_ignored_outside_sessions_tab() {
        let mut app = make_app();
        app.current_tab = Tab::Overview;
        app.handle_key_event(key(KeyCode::Char('b')));
        assert!(!app.roll_up_subagents);
    }

    #[test]
    fn test_active_sessions_follows_rollup_toggle() {
        let mut app = make_app();
        let mut child = SessionUsage::new("pi", "child");
        child.cost = 0.5;
        child.message_count = 1;
        let mut parent = SessionUsage::new("pi", "parent");
        parent.cost = 1.5;
        parent.message_count = 3;
        parent.subagent_count = 1;
        app.data.sessions = vec![child];
        app.data.sessions_rolled = vec![parent];

        assert_eq!(app.active_sessions()[0].session_id, "child");
        app.roll_up_subagents = true;
        assert_eq!(app.active_sessions()[0].session_id, "parent");
    }

    // ── handle_key_event: export ────────────────────────────────────

    #[test]
    fn test_handle_key_export() {
        let mut app = make_app();
        app.handle_key_event(key(KeyCode::Char('e')));
        assert!(app.status_message.is_some());
        let msg = app.status_message.as_ref().unwrap();
        assert!(
            msg.contains("Exported to") || msg.contains("Export failed"),
            "unexpected status: {}",
            msg
        );
    }

    // ── handle_key_event: refresh ───────────────────────────────────

    #[test]
    #[ignore] // triggers load_data() which requires network + filesystem I/O
    fn test_handle_key_refresh() {
        let mut app = make_app();
        std::thread::sleep(Duration::from_millis(5));
        app.handle_key_event(key(KeyCode::Char('r')));
        assert!(app.needs_reload);
    }

    #[test]
    fn test_handle_key_refresh_while_loading_queues_one_reload() {
        let mut app = make_app();
        app.background_loading = true;

        app.handle_key_event(key(KeyCode::Char('r')));

        assert!(app.needs_reload);
        assert!(!app.is_fetching_usage());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Refresh already in progress")
        );
    }

    #[test]
    fn test_handle_key_refresh_while_source_cache_persists_queues_one_reload() {
        let mut app = make_app();
        app.source_cache_persisting = true;

        app.handle_key_event(key(KeyCode::Char('r')));

        assert!(app.needs_reload);
        assert_eq!(
            app.status_message.as_deref(),
            Some("Refresh already in progress")
        );
    }

    #[test]
    fn test_handle_key_refresh_usage_tab_fetches_usage() {
        let mut app = make_app();
        app.usage_fetcher = sample_usage_fetcher;
        app.current_tab = Tab::Usage;

        app.handle_key_event(key(KeyCode::Char('r')));

        assert!(!app.needs_reload);
        assert!(app.is_fetching_usage());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Fetching usage data...")
        );

        drain_usage_fetch(&mut app);

        assert_eq!(app.subscription_usage.len(), 1);
        assert_eq!(app.subscription_usage[0].provider, "Codex");
        assert_eq!(app.status_message.as_deref(), Some("Usage data loaded"));
    }

    #[test]
    fn test_usage_initial_tab_schedules_background_load() {
        let app = App::new_with_cached_data(
            TuiConfig {
                initial_tab: Some(Tab::Usage),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(app.current_tab, Tab::Usage);
        assert!(app.usage_fetch_attempted);
        assert!(app.is_fetching_usage());
    }

    #[test]
    fn test_pending_usage_load_keeps_quit_responsive_without_another_fetch() {
        let mut app = make_app();
        app.current_tab = Tab::Usage;
        let (_sender, receiver) = std::sync::mpsc::channel();
        app.usage_rx = Some(receiver);
        app.usage_fetcher = || panic!("a pending Usage load must not create another fetch");
        app.refresh_usage();
        assert!(app.is_fetching_usage());
        assert!(app.handle_key_event(key(KeyCode::Char('q'))));
        assert!(app.should_quit);
    }

    #[test]
    fn test_handle_key_refresh_usage_tab_reports_fetch_failure_diagnostic() {
        let mut app = make_app();
        app.usage_fetcher = failing_usage_fetcher;
        app.current_tab = Tab::Usage;

        app.handle_key_event(key(KeyCode::Char('r')));
        drain_usage_fetch(&mut app);

        assert!(app.subscription_usage.is_empty());
        assert_eq!(app.usage_fetch_diagnostics.len(), 1);
        assert_eq!(
            app.status_message.as_deref(),
            Some("Usage fetch failed: Codex")
        );
    }

    #[test]
    fn test_handle_key_refresh_usage_tab_keeps_partial_fetch_diagnostic() {
        let mut app = make_app();
        app.usage_fetcher = partial_usage_fetcher;
        app.current_tab = Tab::Usage;

        app.handle_key_event(key(KeyCode::Char('r')));
        drain_usage_fetch(&mut app);

        assert_eq!(app.subscription_usage.len(), 1);
        assert_eq!(app.usage_fetch_diagnostics.len(), 1);
        assert_eq!(
            app.status_message.as_deref(),
            Some("Usage data loaded with 1 issue")
        );
    }

    #[test]
    fn usage_partial_coverage_stays_in_details_without_counting_as_an_issue() {
        use crate::commands::usage::{UsageFetchDiagnosticKind, UsageFetchDiagnosticSeverity};

        let mut app = make_app();
        app.usage_fetch_diagnostics
            .push(UsageFetchDiagnostic::with_kind(
                "Copilot",
                None,
                UsageFetchDiagnosticKind::PartialUsage,
                UsageFetchDiagnosticSeverity::Info,
                "AI Credits are unavailable.",
            ));
        assert_eq!(app.usage_loaded_status(), "Usage data loaded");
        assert_eq!(app.usage_empty_status(), "No usage data available");

        app.usage_fetch_diagnostics
            .push(UsageFetchDiagnostic::new("Codex", None, "fetch failed"));
        assert_eq!(app.usage_loaded_status(), "Usage data loaded with 1 issue");
        assert_eq!(app.usage_empty_status(), "Usage fetch failed: Codex");
        assert_eq!(app.usage_fetch_diagnostics.len(), 2);
    }

    #[test]
    fn test_handle_key_refresh_usage_tab_clears_stale_diagnostics() {
        let mut app = make_app();
        app.current_tab = Tab::Usage;
        app.usage_fetch_diagnostics = vec![UsageFetchDiagnostic::new("Codex", None, "stale issue")];

        app.handle_key_event(key(KeyCode::Char('r')));

        assert!(app.is_fetching_usage());
        assert!(app.usage_fetch_diagnostics.is_empty());
    }

    #[test]
    fn test_handle_key_u_on_usage_is_unassigned() {
        let mut app = make_app();
        app.current_tab = Tab::Usage;

        app.handle_key_event(key(KeyCode::Char('u')));

        assert!(!app.needs_reload);
        assert!(!app.is_fetching_usage());
        assert!(!app.usage_fetch_attempted);
    }

    #[test]
    fn test_auto_refresh_on_usage_refreshes_usage_only() {
        let mut app = make_app();
        app.current_tab = Tab::Usage;
        app.auto_refresh = true;
        app.auto_refresh_interval = Duration::from_millis(1);
        app.last_auto_refresh = Instant::now() - Duration::from_secs(1);

        app.on_tick();

        assert!(!app.needs_reload);
        assert!(app.usage_fetch_attempted);
    }

    #[test]
    fn test_auto_refresh_on_usage_while_fetching_preserves_status() {
        let mut app = make_app();
        app.current_tab = Tab::Usage;
        app.auto_refresh = true;
        app.auto_refresh_interval = Duration::from_millis(1);
        app.last_auto_refresh = Instant::now() - Duration::from_secs(1);
        let (_tx, rx) = std::sync::mpsc::channel();
        app.usage_rx = Some(rx);
        app.status_message = Some("Existing status".into());

        app.on_tick();

        assert_eq!(app.status_message.as_deref(), Some("Existing status"));
        assert!(!app.needs_reload);
    }

    #[test]
    fn test_auto_refresh_on_usage_when_idle_preserves_status() {
        // The while-fetching case above hits the early return in
        // fetch_subscription_usage_with_status. This covers the idle case
        // (no fetch in flight), where a non-preserving fetch would overwrite
        // the status with "Fetching usage data...". Auto-refresh must keep the
        // existing message and start a silent background fetch.
        let mut app = make_app();
        app.current_tab = Tab::Usage;
        app.auto_refresh = true;
        app.auto_refresh_interval = Duration::from_millis(1);
        app.last_auto_refresh = Instant::now() - Duration::from_secs(1);
        app.status_message = Some("Existing status".into());
        assert!(app.usage_rx.is_none());

        app.on_tick();

        assert_eq!(app.status_message.as_deref(), Some("Existing status"));
        assert!(app.usage_fetch_attempted);
        assert!(!app.needs_reload);
    }

    #[test]
    fn test_auto_refresh_on_overview_refreshes_token_data_only() {
        let mut app = make_app();
        app.current_tab = Tab::Overview;
        app.auto_refresh = true;
        app.auto_refresh_interval = Duration::from_millis(1);
        app.last_auto_refresh = Instant::now() - Duration::from_secs(1);

        app.on_tick();

        assert!(app.needs_reload);
        assert!(!app.usage_fetch_attempted);
        assert!(!app.is_fetching_usage());
    }

    #[test]
    fn test_codex_reset_success_status_survives_follow_up_usage_refresh() {
        let mut app = make_app();
        let (tx, rx) = std::sync::mpsc::channel();
        app.codex_reset_rx = Some(rx);
        tx.send(Ok(
            crate::commands::usage::codex::RateLimitResetConsumeResult {
                code: "reset".to_string(),
                windows_reset: Some(1),
            },
        ))
        .unwrap();
        drop(tx);

        app.on_tick();

        assert_eq!(
            app.status_message.as_deref(),
            Some("Codex reset credit: reset 1 window")
        );
        assert!(app.is_fetching_usage());

        for _ in 0..20 {
            app.on_tick();
            if !app.is_fetching_usage() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }

        assert!(!app.is_fetching_usage());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Codex reset credit: reset 1 window")
        );
    }

    // ── handle_key_event: misc keys ─────────────────────────────────

    #[test]
    fn test_handle_key_esc_clears_graph_selection() {
        let mut app = make_app();
        app.selected_graph_cell = Some((1, 2));

        app.handle_key_event(key(KeyCode::Esc));
        assert_eq!(app.selected_graph_cell, None);
    }

    #[test]
    fn test_handle_key_enter_on_stats() {
        let mut app = make_app();
        app.current_tab = Tab::Stats;
        app.selected_graph_cell = Some((1, 2));

        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.status_message.is_some());
    }

    #[test]
    fn test_handle_key_unrecognized_returns_false() {
        let mut app = make_app();
        let result = app.handle_key_event(key(KeyCode::F(12)));
        assert!(!result);
        assert!(!app.should_quit);
    }

    #[test]
    fn test_handle_key_auto_refresh_toggle() {
        let mut app = make_app();
        let initial = app.auto_refresh;
        app.handle_key_event(key_with_mod(KeyCode::Char('R'), KeyModifiers::SHIFT));
        assert_ne!(app.auto_refresh, initial);
    }

    #[test]
    fn test_enabling_auto_refresh_waits_for_next_interval() {
        let mut app = make_app();
        app.auto_refresh = false;
        app.auto_refresh_interval = Duration::from_secs(60);
        app.last_auto_refresh = Instant::now() - Duration::from_secs(120);

        app.handle_key_event(key_with_mod(KeyCode::Char('R'), KeyModifiers::SHIFT));
        app.on_tick();

        assert!(app.auto_refresh);
        assert!(!app.needs_reload);
        assert!(!app.usage_fetch_attempted);
    }

    #[test]
    fn test_handle_key_increase_decrease_refresh() {
        let mut app = make_app();
        let initial_interval = app.auto_refresh_interval;

        app.handle_key_event(key(KeyCode::Char('+')));
        assert!(app.auto_refresh_interval > initial_interval);

        let after_increase = app.auto_refresh_interval;
        app.handle_key_event(key(KeyCode::Char('-')));
        assert!(app.auto_refresh_interval < after_increase);
    }

    // ── handle_mouse_event ──────────────────────────────────────────

    #[test]
    fn test_handle_mouse_left_click() {
        let mut app = make_app();
        app.add_click_area(Rect::new(0, 0, 10, 2), ClickAction::Tab(Tab::Models));

        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse_event(event);
        assert_eq!(app.current_tab, Tab::Models);
    }

    #[test]
    fn test_handle_mouse_click_sort() {
        let mut app = make_app();
        app.add_click_area(Rect::new(0, 0, 10, 2), ClickAction::Sort(SortField::Tokens));

        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse_event(event);
        assert_eq!(app.sort_field, SortField::Tokens);
    }

    #[test]
    fn test_handle_mouse_click_graph_cell() {
        let mut app = make_app();
        app.add_click_area(
            Rect::new(10, 5, 3, 3),
            ClickAction::GraphCell { week: 2, day: 3 },
        );

        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 11,
            row: 6,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse_event(event);
        assert_eq!(app.selected_graph_cell, Some((2, 3)));
    }

    #[test]
    fn test_handle_mouse_click_usage_refresh_uses_refresh_path() {
        let mut app = make_app();
        app.background_loading = true;
        app.add_click_area(Rect::new(0, 0, 10, 2), ClickAction::UsageRefresh);

        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse_event(event);

        assert!(!app.needs_reload);
        assert!(app.is_fetching_usage());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Fetching usage data...")
        );
    }

    #[test]
    fn test_handle_mouse_click_codex_remove_opens_confirmation_dialog() {
        let mut app = make_app();
        app.subscription_usage = vec![usage_output(
            "Codex",
            Some(UsageAccount {
                id: "acct_personal".to_string(),
                label: Some("personal".to_string()),
                is_active: false,
            }),
        )];
        app.add_click_area(
            Rect::new(0, 0, 10, 2),
            ClickAction::CodexRemoveAccount {
                account_id: "acct_personal".to_string(),
            },
        );

        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse_event(event);

        assert!(app.dialog_stack.is_active());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Confirm Codex account removal")
        );
    }

    #[test]
    fn test_handle_mouse_click_codex_remove_refuses_active_account() {
        let mut app = make_app();
        app.subscription_usage = sample_subscription_usage();
        app.add_click_area(
            Rect::new(0, 0, 10, 2),
            ClickAction::CodexRemoveAccount {
                account_id: "acct_work".to_string(),
            },
        );

        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse_event(event);

        assert!(!app.dialog_stack.is_active());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Switch Codex accounts before removing the current account")
        );
    }

    /// Antigravity model groups and MiniMax Token Plan sites reuse the account
    /// slot. A Use/Remove click carrying one of their ids, whether or not it is
    /// marked active, must be refused before any Codex dialog opens; the same
    /// id on a Codex card is accepted (positive control).
    #[test]
    fn test_codex_account_actions_refuse_ids_from_non_codex_cards() {
        let click = |app: &mut App, action: ClickAction| {
            app.click_areas.clear();
            app.add_click_area(Rect::new(0, 0, 10, 2), action);
            app.handle_mouse_event(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 1,
                modifiers: KeyModifiers::NONE,
            });
        };

        for provider in ["Antigravity", "MiniMax Token Plan"] {
            for is_active in [false, true] {
                for remove in [false, true] {
                    let mut app = make_app();
                    app.subscription_usage = vec![usage_output(
                        provider,
                        Some(UsageAccount {
                            id: "external_account".to_string(),
                            label: None,
                            is_active,
                        }),
                    )];
                    let account_id = "external_account".to_string();
                    let action = if remove {
                        ClickAction::CodexRemoveAccount { account_id }
                    } else {
                        ClickAction::CodexUseAccount { account_id }
                    };

                    click(&mut app, action);

                    assert!(
                        !app.dialog_stack.is_active(),
                        "{provider} active={is_active} remove={remove}"
                    );
                    assert_eq!(
                        app.status_message.as_deref(),
                        Some("Codex account not found"),
                        "{provider} active={is_active} remove={remove}"
                    );
                }
            }
        }

        for remove in [false, true] {
            let mut app = make_app();
            app.subscription_usage = vec![usage_output(
                "Codex",
                Some(UsageAccount {
                    id: "external_account".to_string(),
                    label: None,
                    is_active: false,
                }),
            )];
            let account_id = "external_account".to_string();
            let action = if remove {
                ClickAction::CodexRemoveAccount { account_id }
            } else {
                ClickAction::CodexUseAccount { account_id }
            };

            click(&mut app, action);

            assert!(app.dialog_stack.is_active(), "remove={remove}");
        }
    }

    #[test]
    fn test_handle_mouse_click_outside_areas() {
        let mut app = make_app();
        app.add_click_area(Rect::new(0, 0, 5, 5), ClickAction::Tab(Tab::Stats));

        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 50,
            row: 50,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse_event(event);
        assert_eq!(app.current_tab, Tab::Overview);
    }

    #[test]
    fn test_handle_mouse_scroll_up() {
        let mut app = make_app_with_models(5);
        app.selected_index = 2;

        let event = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse_event(event);
        assert_eq!(app.selected_index, 1);
    }

    #[test]
    fn test_handle_mouse_scroll_down() {
        let mut app = make_app_with_models(5);
        app.selected_index = 2;

        let event = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse_event(event);
        assert_eq!(app.selected_index, 3);
    }

    // ── handle_resize ───────────────────────────────────────────────

    #[test]
    fn test_handle_resize() {
        let mut app = make_app();
        assert_eq!(app.terminal_width, 80);
        assert_eq!(app.terminal_height, 24);

        app.handle_resize(120, 40);
        assert_eq!(app.terminal_width, 120);
        assert_eq!(app.terminal_height, 40);
        assert_eq!(app.max_visible_items, 20);
    }

    #[test]
    fn test_handle_resize_small_terminal() {
        let mut app = make_app();
        app.handle_resize(40, 12);
        assert_eq!(app.terminal_width, 40);
        assert_eq!(app.terminal_height, 12);
        assert_eq!(app.max_visible_items, 20);
    }

    #[test]
    fn test_handle_resize_preserves_rendered_capacity() {
        let mut app = make_app_with_models(5);
        app.selected_index = 4;
        app.scroll_offset = 2;
        app.max_visible_items = 3;

        app.handle_resize(80, 24);

        assert_eq!(app.max_visible_items, 3);
        assert_eq!(app.selected_index, 4);
        assert_eq!(app.scroll_offset, 2);
    }

    #[test]
    fn test_set_max_visible_items_clamps_scroll_offset() {
        let mut app = make_app_with_models(10);
        app.selected_index = 9;
        app.scroll_offset = 9;

        app.set_max_visible_items(3);

        assert_eq!(app.max_visible_items, 3);
        assert_eq!(app.selected_index, 9);
        assert_eq!(app.scroll_offset, 7);
    }

    // ── on_tick ─────────────────────────────────────────────────────

    #[test]
    fn test_on_tick_increments_frame() {
        let mut app = make_app();
        assert_eq!(app.spinner_frame, 0);

        app.on_tick();
        assert_eq!(app.spinner_frame, 1);

        app.on_tick();
        assert_eq!(app.spinner_frame, 2);
    }

    #[test]
    fn test_on_tick_wraps_spinner_frame() {
        let mut app = make_app();
        app.spinner_frame = 19;
        app.on_tick();
        assert_eq!(app.spinner_frame, 0);
    }

    #[test]
    fn test_on_tick_clears_expired_status() {
        let mut app = make_app();
        app.set_status("test message");
        assert!(app.status_message.is_some());

        app.status_message_time = Some(Instant::now() - Duration::from_secs(5));
        app.auto_refresh = false;

        app.on_tick();
        assert!(app.status_message.is_none());
        assert!(app.status_message_time.is_none());
    }

    #[test]
    fn test_on_tick_keeps_fresh_status() {
        let mut app = make_app();
        app.auto_refresh = false;
        app.set_status("fresh message");

        app.on_tick();
        assert!(app.status_message.is_some());
        assert_eq!(app.status_message.as_ref().unwrap(), "fresh message");
    }

    #[test]
    fn test_on_tick_collects_codex_login_events() {
        let mut app = make_app();
        let (tx, rx) = std::sync::mpsc::channel();
        app.codex_login_rx = Some(rx);
        tx.send(CodexLoginEvent::Output(
            "Open https://example.com/device".to_string(),
        ))
        .unwrap();
        tx.send(CodexLoginEvent::Finished(CodexLoginOutcome::Failed(
            "expired".to_string(),
        )))
        .unwrap();
        drop(tx);

        app.on_tick();

        assert!(app.codex_login_rx.is_none());
        assert_eq!(
            app.codex_login_lines.last().map(String::as_str),
            Some("Open https://example.com/device")
        );
        assert!(matches!(
            app.codex_login_outcome,
            Some(CodexLoginOutcome::Failed(ref error)) if error == "expired"
        ));
        assert_eq!(
            app.status_message.as_deref(),
            Some("Codex login failed: expired")
        );
    }

    #[test]
    fn test_on_tick_clears_codex_login_panel_after_import() {
        let mut app = make_app();
        app.background_loading = true;
        let (tx, rx) = std::sync::mpsc::channel();
        app.codex_login_rx = Some(rx);
        tx.send(CodexLoginEvent::Output(
            "Starting Codex browser login".to_string(),
        ))
        .unwrap();
        tx.send(CodexLoginEvent::Finished(CodexLoginOutcome::Imported(
            crate::commands::usage::codex::CodexAccountInfo {
                id: "acct_work".to_string(),
                label: Some("work".to_string()),
                account_id: Some("acct_work".to_string()),
                created_at: "2026-06-09T00:00:00Z".to_string(),
                is_active: true,
            },
        )))
        .unwrap();
        drop(tx);

        app.on_tick();

        assert!(app.codex_login_rx.is_none());
        assert!(app.codex_login_lines.is_empty());
        assert!(app.codex_login_outcome.is_none());
        assert!(!app.should_show_codex_login_panel());
    }

    #[cfg(unix)]
    #[test]
    fn test_dismiss_codex_login_while_running_kills_child() {
        let mut app = make_app();
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let (_tx, rx) = std::sync::mpsc::channel();
        app.codex_login_rx = Some(rx);
        app.codex_login_lines.push("waiting".to_string());
        let slot = CodexLoginChildSlot::default();
        crate::tui::codex_login::put_codex_login_child_for_test(&slot, child).unwrap();
        app.codex_login_child = Some(std::sync::Arc::clone(&slot));

        app.dismiss_codex_login();

        assert!(app.codex_login_rx.is_none());
        assert!(app.codex_login_child.is_none());
        assert!(app.codex_login_lines.is_empty());
        assert!(app.codex_login_outcome.is_none());
        assert!(crate::tui::codex_login::codex_login_slot_child_is_none_for_test(&slot));
        assert_eq!(app.status_message.as_deref(), Some("Codex login cancelled"));
    }

    #[test]
    fn test_dismiss_codex_login_when_idle_clears_panel() {
        let mut app = make_app();
        app.codex_login_lines.push("stale".to_string());
        app.codex_login_outcome = Some(CodexLoginOutcome::Failed("expired".to_string()));

        app.dismiss_codex_login();

        assert!(app.codex_login_lines.is_empty());
        assert!(app.codex_login_outcome.is_none());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Codex login panel dismissed")
        );
    }

    // ── click area management ───────────────────────────────────────

    #[test]
    fn test_clear_click_areas() {
        let mut app = make_app();
        app.add_click_area(Rect::new(0, 0, 10, 10), ClickAction::Tab(Tab::Models));
        app.add_click_area(Rect::new(10, 0, 10, 10), ClickAction::Tab(Tab::Daily));
        assert_eq!(app.click_areas.len(), 2);

        app.clear_click_areas();
        assert_eq!(app.click_areas.len(), 0);
    }

    // ── narrow detection ────────────────────────────────────────────

    #[test]
    fn test_is_narrow() {
        let mut app = make_app();
        app.terminal_width = 79;
        assert!(app.is_narrow());

        app.terminal_width = 80;
        assert!(!app.is_narrow());
    }

    #[test]
    fn test_is_very_narrow() {
        let mut app = make_app();
        app.terminal_width = 59;
        assert!(app.is_very_narrow());

        app.terminal_width = 60;
        assert!(!app.is_very_narrow());
    }

    // ── HourlyViewMode tests ─────────────────────────────────────────

    #[test]
    fn test_hourly_view_mode_default() {
        let mode = HourlyViewMode::default();
        assert_eq!(mode, HourlyViewMode::Table);
    }

    #[test]
    fn test_hourly_view_mode_toggle() {
        let mut app = make_app();
        assert_eq!(app.hourly_view_mode, HourlyViewMode::Table);

        // Toggle to Profile when on Hourly tab
        app.current_tab = Tab::Hourly;
        app.handle_key_event(key(KeyCode::Char('v')));
        assert_eq!(app.hourly_view_mode, HourlyViewMode::Profile);

        // Toggle back to Table
        app.handle_key_event(key(KeyCode::Char('v')));
        assert_eq!(app.hourly_view_mode, HourlyViewMode::Table);
    }

    #[test]
    fn test_hourly_view_mode_no_toggle_on_other_tabs() {
        let mut app = make_app();
        assert_eq!(app.hourly_view_mode, HourlyViewMode::Table);

        // 'v' should not toggle when not on Hourly tab
        app.current_tab = Tab::Overview;
        app.handle_key_event(key(KeyCode::Char('v')));
        assert_eq!(app.hourly_view_mode, HourlyViewMode::Table);

        app.current_tab = Tab::Daily;
        app.handle_key_event(key(KeyCode::Char('v')));
        assert_eq!(app.hourly_view_mode, HourlyViewMode::Table);
    }

    // ── build_model_shade_map ───────────────────────────────────────

    fn model_usage(name: &str, cost: f64, workspace: Option<&str>) -> ModelUsage {
        ModelUsage {
            model: name.to_string(),
            color_key: name.to_string(),
            provider: "anthropic".to_string(),
            client: "claude".to_string(),
            workspace_key: workspace.map(String::from),
            workspace_label: workspace.map(String::from),
            machine: None,
            tokens: TokenBreakdown::default(),
            cost,
            performance: Default::default(),
            session_count: 1,
            group_key: String::new(),
            daily: Vec::new(),
        }
    }

    fn shade_key(provider: &str, model: &str) -> String {
        super::super::colors::model_shade_key(provider, model)
    }

    #[test]
    fn test_shade_map_ranks_by_family_hierarchy() {
        let mut app = make_app();
        app.data.models = vec![
            model_usage("claude-haiku-4-5", 10.0, None),
            model_usage("claude-opus-4-5", 100.0, None),
            model_usage("claude-sonnet-4-5", 50.0, None),
        ];
        app.build_model_shade_map();

        let opus = app
            .model_shade_map
            .get(&shade_key("anthropic", "claude-opus-4-5"))
            .copied()
            .unwrap();
        let sonnet = app
            .model_shade_map
            .get(&shade_key("anthropic", "claude-sonnet-4-5"))
            .copied()
            .unwrap();
        let haiku = app
            .model_shade_map
            .get(&shade_key("anthropic", "claude-haiku-4-5"))
            .copied()
            .unwrap();

        // Rank 0 is the base Anthropic coral; ranks below lighten toward white.
        assert_eq!(opus, get_provider_shade("anthropic", 0));
        assert_eq!(sonnet, get_provider_shade("anthropic", 1));
        assert_eq!(haiku, get_provider_shade("anthropic", 2));
    }

    #[test]
    fn test_shade_map_dedupes_same_model_across_workspaces() {
        // Same model appearing N times in different workspaces (as happens
        // under GroupBy::WorkspaceModel) must not inflate the rank count.
        let mut app = make_app();
        app.data.models = vec![
            model_usage("claude-sonnet-4-5", 20.0, Some("ws-a")),
            model_usage("claude-sonnet-4-5", 20.0, Some("ws-b")),
            model_usage("claude-sonnet-4-5", 20.0, Some("ws-c")),
            model_usage("claude-haiku-4-5", 5.0, None),
        ];
        app.build_model_shade_map();

        // Only two distinct model names should be in the map; sonnet takes
        // rank 0 (aggregate cost 60 > haiku cost 5).
        assert_eq!(app.model_shade_map.len(), 2);
        assert_eq!(
            app.model_shade_map
                .get(&shade_key("anthropic", "claude-sonnet-4-5"))
                .copied(),
            Some(get_provider_shade("anthropic", 0))
        );
        assert_eq!(
            app.model_shade_map
                .get(&shade_key("anthropic", "claude-haiku-4-5"))
                .copied(),
            Some(get_provider_shade("anthropic", 1))
        );
    }

    #[test]
    fn test_shade_map_is_deterministic_on_cost_ties() {
        // All-zero costs (fresh data) must produce a stable shade assignment
        // across refreshes so the chart doesn't flicker.
        let ranks = |app: &App| {
            let a = app
                .model_shade_map
                .get(&shade_key("anthropic", "claude-alpha"))
                .copied();
            let b = app
                .model_shade_map
                .get(&shade_key("anthropic", "claude-beta"))
                .copied();
            let c = app
                .model_shade_map
                .get(&shade_key("anthropic", "claude-gamma"))
                .copied();
            (a, b, c)
        };

        let mut app1 = make_app();
        app1.data.models = vec![
            model_usage("claude-gamma", 0.0, None),
            model_usage("claude-alpha", 0.0, None),
            model_usage("claude-beta", 0.0, None),
        ];
        app1.build_model_shade_map();

        let mut app2 = make_app();
        app2.data.models = vec![
            model_usage("claude-beta", 0.0, None),
            model_usage("claude-gamma", 0.0, None),
            model_usage("claude-alpha", 0.0, None),
        ];
        app2.build_model_shade_map();

        assert_eq!(ranks(&app1), ranks(&app2));
        // alpha sorts first by name so it gets rank 0 on ties.
        assert_eq!(
            app1.model_shade_map
                .get(&shade_key("anthropic", "claude-alpha"))
                .copied(),
            Some(get_provider_shade("anthropic", 0))
        );
    }

    #[test]
    fn test_shade_map_handles_nan_cost() {
        // NaN costs must not propagate into total_cmp ordering surprises or
        // crash the builder.
        let mut app = make_app();
        app.data.models = vec![
            model_usage("claude-nan", f64::NAN, None),
            model_usage("claude-normal", 1.0, None),
        ];
        app.build_model_shade_map();

        assert_eq!(app.model_shade_map.len(), 2);
        // Normal model outranks NaN (which is coerced to 0).
        assert_eq!(
            app.model_shade_map
                .get(&shade_key("anthropic", "claude-normal"))
                .copied(),
            Some(get_provider_shade("anthropic", 0))
        );
    }

    #[test]
    fn test_shade_map_separates_providers() {
        let mut app = make_app();
        app.data.models = vec![
            ModelUsage {
                model: "claude-opus-4-5".to_string(),
                color_key: "claude-opus-4-5".to_string(),
                provider: "anthropic".to_string(),
                client: "claude".to_string(),
                workspace_key: None,
                workspace_label: None,
                machine: None,
                tokens: TokenBreakdown::default(),
                cost: 10.0,
                performance: Default::default(),
                session_count: 1,
                group_key: String::new(),
                daily: Vec::new(),
            },
            ModelUsage {
                model: "gpt-5".to_string(),
                color_key: "gpt-5".to_string(),
                provider: "openai".to_string(),
                client: "codex".to_string(),
                workspace_key: None,
                workspace_label: None,
                machine: None,
                tokens: TokenBreakdown::default(),
                cost: 1.0,
                performance: Default::default(),
                session_count: 1,
                group_key: String::new(),
                daily: Vec::new(),
            },
        ];
        app.build_model_shade_map();

        // Each provider ranks independently — both get rank-0 shades.
        assert_eq!(
            app.model_shade_map
                .get(&shade_key("anthropic", "claude-opus-4-5"))
                .copied(),
            Some(get_provider_shade("anthropic", 0))
        );
        assert_eq!(
            app.model_shade_map
                .get(&shade_key("openai", "gpt-5"))
                .copied(),
            Some(get_provider_shade("openai", 0))
        );
    }

    #[test]
    fn test_shade_map_rebuilds_on_update_data() {
        let mut app = make_app();
        app.data.models = vec![model_usage("claude-opus-4-5", 10.0, None)];
        app.build_model_shade_map();
        assert!(app
            .model_shade_map
            .contains_key(&shade_key("anthropic", "claude-opus-4-5")));

        let fresh = UsageData {
            models: vec![model_usage("claude-sonnet-4-5", 5.0, None)],
            ..UsageData::default()
        };
        app.update_data(fresh);

        assert!(!app
            .model_shade_map
            .contains_key(&shade_key("anthropic", "claude-opus-4-5")));
        assert!(app
            .model_shade_map
            .contains_key(&shade_key("anthropic", "claude-sonnet-4-5")));
    }

    #[test]
    fn test_same_model_name_keeps_distinct_provider_colors() {
        let mut app = make_app();
        app.data.models = vec![
            ModelUsage {
                model: "sonnet-shared".to_string(),
                color_key: "sonnet-shared".to_string(),
                provider: "anthropic".to_string(),
                client: "claude".to_string(),
                workspace_key: None,
                workspace_label: None,
                machine: None,
                tokens: TokenBreakdown::default(),
                cost: 10.0,
                performance: Default::default(),
                session_count: 1,
                group_key: String::new(),
                daily: Vec::new(),
            },
            ModelUsage {
                model: "sonnet-shared".to_string(),
                color_key: "sonnet-shared".to_string(),
                provider: "openai".to_string(),
                client: "codex".to_string(),
                workspace_key: None,
                workspace_label: None,
                machine: None,
                tokens: TokenBreakdown::default(),
                cost: 5.0,
                performance: Default::default(),
                session_count: 1,
                group_key: String::new(),
                daily: Vec::new(),
            },
        ];
        app.build_model_shade_map();

        assert_eq!(
            app.model_color_for("anthropic", "sonnet-shared"),
            app.theme.color(get_provider_shade("anthropic", 0))
        );
        assert_eq!(
            app.model_color_for("openai", "sonnet-shared"),
            app.theme.color(get_provider_shade("openai", 0))
        );
        assert_ne!(
            app.model_color_for("anthropic", "sonnet-shared"),
            app.model_color_for("openai", "sonnet-shared")
        );
    }

    #[test]
    fn test_gateway_provider_model_uses_model_vendor_color() {
        // Regression: a Claude model served through the github-copilot gateway
        // must render in the Anthropic ramp, not the neutral "unknown" gray.
        // The gateway has no vendor palette of its own, so the model's own
        // vendor decides the color.
        let mut app = make_app();
        let copilot_fable = ModelUsage {
            model: "claude-fable-5".to_string(),
            color_key: "claude-fable-5".to_string(),
            provider: "github-copilot".to_string(),
            client: "opencode".to_string(),
            workspace_key: None,
            workspace_label: None,
            machine: None,
            tokens: TokenBreakdown::default(),
            cost: 3.0,
            performance: Default::default(),
            session_count: 1,
            group_key: String::new(),
            daily: Vec::new(),
        };
        app.data.models = vec![
            ModelUsage {
                model: "claude-fable-5".to_string(),
                color_key: "claude-fable-5".to_string(),
                provider: "anthropic".to_string(),
                cost: 5.0,
                ..copilot_fable.clone()
            },
            copilot_fable,
        ];
        app.build_model_shade_map();

        // Fable is the flagship tier -> base Anthropic shade.
        let anthropic_base = app.theme.color(get_provider_shade("anthropic", 0));
        assert_eq!(
            app.model_color_for("github-copilot", "claude-fable-5"),
            anthropic_base,
            "copilot-served Claude must use the Anthropic ramp, not unknown gray"
        );
        // Identical to the natively-served model.
        assert_eq!(
            app.model_color_for("anthropic", "claude-fable-5"),
            app.model_color_for("github-copilot", "claude-fable-5")
        );
        // And definitively not the neutral gray a raw github-copilot key yields.
        assert_ne!(
            app.model_color_for("github-copilot", "claude-fable-5"),
            app.theme.color(get_provider_shade("github-copilot", 0))
        );
    }

    #[test]
    fn test_language_picker_hotkey_and_change() {
        if !settings_test_runs_in_child("test_language_picker_hotkey_and_change") {
            return;
        }

        let mut app = make_app();
        assert_eq!(app.settings.tui_language, TuiLanguage::En);
        assert!(!app.dialog_stack.is_active());

        // Press 'k' to open language picker
        app.handle_key_event(key(KeyCode::Char('k')));
        assert!(app.dialog_stack.is_active());

        // Down arrow to Korean (2nd option), Enter to select
        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Enter));
        assert!(!app.dialog_stack.is_active());

        // Process tick to apply language change
        app.on_tick();
        assert_eq!(app.settings.tui_language, TuiLanguage::Ko);

        // Header tab names should reflect Korean
        assert_eq!(
            Tab::Overview.localized_name(app.settings.tui_language),
            "개요"
        );
        assert_eq!(Tab::Daily.localized_name(app.settings.tui_language), "일별");
    }

    #[test]
    fn test_sessions_hotkey_opens_and_closes_detail_dialog() {
        let mut app = make_app();
        app.current_tab = Tab::Sessions;

        let mut session = SessionUsage::new("opencode", "sess-test-42");
        session.workspace_key = Some("/path/to/project".to_string());
        session.workspace_label = Some("project".to_string());
        session.cost = 0.50;
        app.data.sessions.push(session);

        assert!(!app.dialog_stack.is_active());

        // On Tab::Overview, 'i' does not open dialog
        app.current_tab = Tab::Overview;
        app.handle_key_event(key(KeyCode::Char('i')));
        assert!(!app.dialog_stack.is_active());

        // Switch to Sessions tab
        app.current_tab = Tab::Sessions;

        // Press 'i' to open session detail dialog
        app.handle_key_event(key(KeyCode::Char('i')));
        assert!(app.dialog_stack.is_active());

        // Press 'q' to close it
        app.handle_key_event(key(KeyCode::Char('q')));
        assert!(!app.dialog_stack.is_active());

        // Press Enter to open it
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.dialog_stack.is_active());

        // Press Esc to close it
        app.handle_key_event(key(KeyCode::Esc));
        assert!(!app.dialog_stack.is_active());

        // Press uppercase 'I' to open it
        app.handle_key_event(key(KeyCode::Char('I')));
        assert!(app.dialog_stack.is_active());

        // Press 'i' to close it (hotkey dismiss)
        app.handle_key_event(key(KeyCode::Char('i')));
        assert!(!app.dialog_stack.is_active());
    }

    #[test]
    fn test_ctrl_l_requests_full_redraw_without_toggling_light_mode() {
        let mut app = make_app();
        let initial_light_mode = app.theme.is_light();
        assert!(!app.needs_redraw);

        let quit = app.handle_key_event(key_with_mod(KeyCode::Char('l'), KeyModifiers::CONTROL));
        assert!(!quit);
        assert!(app.needs_redraw);
        assert_eq!(app.theme.is_light(), initial_light_mode);

        // Works even while a dialog is open
        app.needs_redraw = false;
        app.handle_key_event(key(KeyCode::Char('k')));
        assert!(app.dialog_stack.is_active());
        app.handle_key_event(key_with_mod(KeyCode::Char('L'), KeyModifiers::CONTROL));
        assert!(app.needs_redraw);
        assert!(app.dialog_stack.is_active());
    }

    #[test]
    fn cold_load_waits_for_a_report_but_refresh_keeps_the_previous_result() {
        let mut app = make_app();
        app.set_background_loading(true);
        assert!(app.waiting_for_first_report());
        app.data.total_tokens = 1;
        assert!(!app.waiting_for_first_report());
        app.set_background_loading(false);
        app.update_data(UsageData::default());
        app.set_background_loading(true);
        assert!(!app.waiting_for_first_report());
    }

    #[test]
    fn test_background_and_manual_refresh_request_repaint() {
        let mut app = make_app();
        assert!(!app.needs_redraw);

        app.update_data(UsageData::default());
        assert!(app.needs_redraw);

        app.needs_redraw = false;
        app.handle_key_event(key(KeyCode::Char('r')));
        assert!(app.needs_redraw);
    }

    #[test]
    fn test_usage_background_fetch_requests_repaint() {
        let mut app = make_app();
        app.needs_redraw = false;
        let (tx, rx) = std::sync::mpsc::channel();
        app.usage_rx = Some(rx);
        tx.send(crate::commands::usage::UsageFetchReport::default())
            .unwrap();

        app.on_tick();
        assert!(app.needs_redraw);
        assert!(app.usage_rx.is_none());
    }

    fn make_project_usage(label: &str, path: Option<&str>, cost: f64) -> ProjectUsage {
        ProjectUsage {
            group_key: label.to_string(),
            workspace_key: Some(label.to_string()),
            label: label.to_string(),
            path: path.map(str::to_string),
            clients: vec!["opencode".to_string()],
            models: Vec::new(),
            tokens: TokenBreakdown {
                input: 100,
                output: 50,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
                cache_hit_rate_incomplete: false,
            },
            cost,
            message_count: 1,
            session_count: 1,
            first_active_ms: 1_000,
            last_active_ms: 2_000,
        }
    }

    #[test]
    fn test_projects_search_filters_and_preserves_global_rank() {
        let mut app = make_app();
        app.current_tab = Tab::Projects;
        app.sort_field = SortField::Cost;
        app.sort_direction = SortDirection::Descending;
        app.data.projects = vec![
            make_project_usage("a-threejs", Some("/work/a-threejs"), 30.0),
            make_project_usage("b-other", Some("/work/b-other"), 20.0),
            make_project_usage("c-threejs", Some("/work/c-threejs"), 10.0),
        ];

        app.project_search_query = "threejs".to_string();
        let filtered = app.get_filtered_projects();
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].0, 1);
        assert_eq!(filtered[0].1.label, "a-threejs");
        assert_eq!(filtered[1].0, 3);
        assert_eq!(filtered[1].1.label, "c-threejs");
    }

    #[test]
    fn test_projects_search_key_handling_and_non_latin_input() {
        let mut app = make_app();
        app.current_tab = Tab::Projects;
        app.data.projects = vec![
            make_project_usage("alpha", None, 10.0),
            make_project_usage("beta", None, 5.0),
        ];

        app.handle_key_event(key(KeyCode::Char('/')));
        assert!(app.project_search_active);

        // Cyrillic 'й' maps to QWERTY 'q' in normalize_hotkey; must append 'й' and not quit.
        app.handle_key_event(key(KeyCode::Char('й')));
        assert_eq!(app.project_search_query, "й");
        assert!(!app.should_quit);

        app.handle_key_event(key(KeyCode::Backspace));
        assert_eq!(app.project_search_query, "");

        app.handle_key_event(key(KeyCode::Char('a')));
        app.handle_key_event(key(KeyCode::Enter));
        assert!(!app.project_search_active);
        assert_eq!(app.project_search_query, "a");

        app.selected_index = 1;
        app.scroll_offset = 1;
        app.handle_key_event(key(KeyCode::Esc));
        assert_eq!(app.project_search_query, "");
        assert_eq!(app.selected_index, 0);
        assert_eq!(app.scroll_offset, 0);
    }

    #[test]
    fn test_projects_search_esc_while_active_clears_and_exits() {
        let mut app = make_app();
        app.current_tab = Tab::Projects;

        app.handle_key_event(key(KeyCode::Char('/')));
        app.handle_key_event(key(KeyCode::Char('t')));
        assert!(app.project_search_active);
        assert_eq!(app.project_search_query, "t");

        app.handle_key_event(key(KeyCode::Esc));
        assert!(!app.project_search_active);
        assert!(app.project_search_query.is_empty());
    }

    #[test]
    fn test_projects_search_tab_switch_exits_input_and_preserves_query() {
        let mut app = make_app();
        app.current_tab = Tab::Projects;

        app.handle_key_event(key(KeyCode::Char('/')));
        app.handle_key_event(key(KeyCode::Char('t')));
        app.handle_key_event(key(KeyCode::Tab));

        assert_ne!(app.current_tab, Tab::Projects);
        assert!(!app.project_search_active);
        assert_eq!(app.project_search_query, "t");
    }

    #[test]
    fn test_projects_search_zero_matches_safe_navigation_and_refresh_clamp() {
        let mut app = make_app();
        app.current_tab = Tab::Projects;
        app.sort_field = SortField::Cost;
        app.sort_direction = SortDirection::Descending;
        app.data.projects = vec![
            make_project_usage("threejs-1", None, 30.0),
            make_project_usage("threejs-2", None, 20.0),
            make_project_usage("other", None, 10.0),
        ];

        app.project_search_query = "zzz-nomatch".to_string();
        assert_eq!(app.get_current_list_len(), 0);
        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Up));
        assert_eq!(app.selected_index, 0);

        app.project_search_query = "threejs".to_string();
        app.selected_index = 1;
        app.update_data(UsageData {
            projects: vec![make_project_usage("threejs-1", None, 30.0)],
            ..Default::default()
        });

        assert_eq!(app.project_search_query, "threejs");
        assert_eq!(app.get_current_list_len(), 1);
        assert_eq!(app.selected_index, 0);
    }

    #[test]
    fn test_projects_search_ctrl_c_quits_even_while_active() {
        let mut app = make_app();
        app.current_tab = Tab::Projects;
        app.handle_key_event(key(KeyCode::Char('/')));
        assert!(app.project_search_active);

        let quit = app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(quit);
        assert!(app.should_quit);
    }

    #[test]
    fn test_projects_search_copy_text_uses_filtered_row() {
        let mut app = make_app();
        app.current_tab = Tab::Projects;
        app.sort_field = SortField::Cost;
        app.sort_direction = SortDirection::Descending;
        app.data.projects = vec![
            make_project_usage("a-threejs", None, 30.0),
            make_project_usage("b-other", None, 20.0),
            make_project_usage("c-threejs", None, 10.0),
        ];
        app.project_search_query = "threejs".to_string();
        app.selected_index = 1;

        assert_eq!(
            app.selected_copy_text().as_deref(),
            Some("c-threejs: 150 tokens, $10.0000")
        );
    }

    #[test]
    fn test_projects_search_accepts_altgr_and_removes_full_grapheme() {
        let mut app = make_app();
        app.current_tab = Tab::Projects;
        app.handle_key_event(key(KeyCode::Char('/')));

        // Windows AltGr (CONTROL | ALT) should insert characters, while plain CONTROL is ignored.
        app.handle_key_event(KeyEvent::new(
            KeyCode::Char('\\'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        app.handle_key_event(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.project_search_query, "\\");
        app.handle_key_event(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(app.project_search_query, "\\c");
        assert!(!app.should_quit);

        // Backspace should remove a decomposed grapheme cluster (e + combining acute) as one unit.
        app.project_search_query = "cafe\u{301}".to_string();
        app.handle_key_event(key(KeyCode::Backspace));
        assert_eq!(app.project_search_query, "caf");
    }
}
