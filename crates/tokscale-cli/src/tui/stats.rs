use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use chrono::{NaiveDate, Timelike};

use super::data::{
    calculate_streaks_for_today, DailySourceInfo, DailyUsage, HourlyUsage, SessionModel,
    TokenBreakdown, UsageData,
};
use super::i18n::MessageKey;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum GraphMetric {
    #[default]
    Cost,
    Tokens,
    CacheHitRate,
}

impl GraphMetric {
    pub const ALL: [Self; 3] = [Self::Cost, Self::Tokens, Self::CacheHitRate];

    pub fn label(self) -> MessageKey {
        match self {
            Self::Cost => MessageKey::ColCost,
            Self::Tokens => MessageKey::ColTokens,
            Self::CacheHitRate => MessageKey::StatsCacheHitRate,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatsPicker {
    Metric,
    Harness,
    Model,
}

impl StatsPicker {
    pub fn label(self) -> MessageKey {
        match self {
            Self::Metric => MessageKey::StatsMetric,
            Self::Harness => MessageKey::StatsHarness,
            Self::Model => MessageKey::ColModel,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StatsFilters {
    pub harnesses: BTreeSet<String>,
    pub models: BTreeSet<String>,
}

impl StatsFilters {
    fn is_active(&self) -> bool {
        !self.harnesses.is_empty() || !self.models.is_empty()
    }

    fn includes_harness(&self, harness: &str) -> bool {
        self.harnesses.is_empty() || self.harnesses.contains(harness)
    }

    fn includes_model(&self, model: &str) -> bool {
        self.models.is_empty() || self.models.contains(model)
    }

    fn peak_hour(&self, hourly: &[HourlyUsage]) -> Option<u32> {
        if !self.is_active() {
            return super::data::find_peak_hour(hourly).map(|(hour, _, _)| hour);
        }

        let mut totals = [None::<u64>; 24];
        for entry in hourly {
            for (client, models) in &entry.client_model_tokens {
                if self.includes_harness(client) {
                    for (model, tokens) in models {
                        if self.includes_model(model) {
                            let total = totals[entry.datetime.hour() as usize].get_or_insert(0);
                            *total = total.saturating_add(*tokens);
                        }
                    }
                }
            }
        }

        totals
            .into_iter()
            .enumerate()
            .filter_map(|(hour, tokens)| tokens.map(|tokens| (tokens, Reverse(hour))))
            .max()
            .map(|(_, Reverse(hour))| hour as u32)
    }
}

#[derive(Default)]
pub(crate) struct StatsSelection {
    pub metric: GraphMetric,
    pub filters: StatsFilters,
}

#[derive(Default)]
pub(crate) struct StatsState {
    pub selection: Rc<RefCell<StatsSelection>>,
    scope: Option<(StatsFilters, Rc<StatsScope>)>,
}

impl StatsState {
    pub fn invalidate(&mut self) {
        self.scope = None;
    }

    pub fn scope(&mut self, data: &UsageData) -> Rc<StatsScope> {
        let selection = self.selection.borrow();
        if let Some((filters, scope)) = &self.scope {
            if *filters == selection.filters {
                return Rc::clone(scope);
            }
        }

        let scope = Rc::new(StatsScope::new(data, &selection.filters));
        self.scope = Some((selection.filters.clone(), Rc::clone(&scope)));
        scope
    }

    pub fn harness_options(&self, data: &UsageData) -> BTreeSet<String> {
        data.stats_days()
            .iter()
            .flat_map(|day| day.source_breakdown.keys().cloned())
            .collect()
    }

    pub fn model_options(&self, data: &UsageData) -> Vec<String> {
        let selection = self.selection.borrow();
        let mut preferred = BTreeSet::new();
        let mut other = BTreeSet::new();
        for day in data.stats_days() {
            for (harness, source) in &day.source_breakdown {
                if selection.filters.includes_harness(harness) {
                    preferred.extend(source.models.keys().cloned());
                } else {
                    other.extend(source.models.keys().cloned());
                }
            }
        }
        preferred
            .iter()
            .cloned()
            .chain(other.difference(&preferred).cloned())
            .collect()
    }
}

pub(crate) struct StatsScope {
    daily: Option<Vec<DailyUsage>>,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub active_days: u32,
    pub max_cost: f64,
    pub max_tokens: u64,
    pub cache_scale: Option<CacheRateScale>,
    pub streaks: (u32, u32),
    pub favorite_model: Option<SessionModel>,
    pub sessions: Option<usize>,
    pub peak_hour: Option<u32>,
}

impl StatsScope {
    fn new(data: &UsageData, filters: &StatsFilters) -> Self {
        let all = data.stats_days();
        let daily = filters.is_active().then(|| filter_days(all, filters));
        let days = daily.as_deref().unwrap_or(all);
        let cache_scale = CacheRateScale::new(
            all.iter().filter_map(|day| day.tokens.cache_hit_rate()),
        )
        .or_else(|| {
            // A source with incomplete counts can invalidate every whole-day
            // rate while still leaving useful, filterable source/model rows.
            CacheRateScale::new(all.iter().flat_map(|day| {
                day.source_breakdown
                    .values()
                    .flat_map(|source| source.models.values())
                    .filter_map(|model| model.tokens.cache_hit_rate())
            }))
        });
        let streaks = if filters.is_active() {
            calculate_streaks_for_today(days, data.stats_window.end)
        } else {
            (data.current_streak, data.longest_streak)
        };
        let mut tokens = TokenBreakdown::default();
        let mut cost = 0.0;
        let mut active_days = 0;
        for day in days {
            tokens.merge(&day.tokens);
            cost += day.cost;
            active_days += u32::from(day.tokens.total() > 0);
        }

        let favorite_model = favorite_model(days);

        // Session rows are only available after the background scan. Model
        // session counts overlap when a conversation switches models, so they
        // cannot be summed to obtain a unique count, even without filters.
        let sessions = (days.is_empty()
            || !data.sessions.is_empty()
            || data.models.iter().all(|model| model.session_count == 0))
        .then(|| {
            data.sessions
                .iter()
                .filter(|session| {
                    filters.includes_harness(&session.client)
                        && session
                            .stats_models
                            .iter()
                            .any(|model| filters.includes_model(model))
                })
                .map(|session| (session.client.as_str(), session.session_id.as_str()))
                .collect::<BTreeSet<_>>()
                .len()
        });

        Self {
            tokens,
            cost,
            active_days,
            // Keep the color scale comparable across all Stats filters.
            max_cost: all.iter().map(|day| day.cost).fold(0.0, f64::max),
            max_tokens: all.iter().map(|day| day.tokens.total()).max().unwrap_or(0),
            daily,
            cache_scale,
            streaks,
            favorite_model,
            sessions,
            peak_hour: filters.peak_hour(data.stats_hours()),
        }
    }

    pub fn is_filtered(&self) -> bool {
        self.daily.is_some()
    }

    pub fn day<'a>(&'a self, data: &'a UsageData, date: NaiveDate) -> Option<&'a DailyUsage> {
        let days = self.daily.as_deref().unwrap_or_else(|| data.stats_days());
        let index = days
            .binary_search_by_key(&Reverse(date), |day| Reverse(day.date))
            .ok()?;
        days.get(index)
    }
}

fn favorite_model(days: &[DailyUsage]) -> Option<SessionModel> {
    let mut totals = BTreeMap::new();
    for day in days {
        for source in day.source_breakdown.values() {
            for (name, model) in &source.models {
                let (cost, _) = totals.entry(name).or_insert((0.0_f64, model));
                *cost += model.cost;
            }
        }
    }

    totals
        .into_iter()
        .max_by(|(name_a, (cost_a, _)), (name_b, (cost_b, _))| {
            cost_a.total_cmp(cost_b).then_with(|| name_b.cmp(name_a))
        })
        .map(|(_, (_, model))| SessionModel {
            display_name: model.display_name.clone(),
            provider: model.provider.clone(),
            color_key: model.color_key.clone(),
        })
}

fn filter_days(days: &[DailyUsage], filters: &StatsFilters) -> Vec<DailyUsage> {
    let mut filtered_days = Vec::new();
    for day in days {
        let mut filtered = DailyUsage {
            date: day.date,
            tokens: TokenBreakdown::default(),
            cost: 0.0,
            source_breakdown: BTreeMap::new(),
            message_count: 0,
            turn_count: 0,
        };

        for (harness, source) in &day.source_breakdown {
            if !filters.includes_harness(harness) {
                continue;
            }

            let mut matched = DailySourceInfo {
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                models: BTreeMap::new(),
            };
            for (model, usage) in &source.models {
                if filters.includes_model(model) {
                    matched.tokens.merge(&usage.tokens);
                    matched.cost += usage.cost;
                    matched.models.insert(model.clone(), usage.clone());
                }
            }
            if !matched.models.is_empty() {
                filtered.tokens.merge(&matched.tokens);
                filtered.cost += matched.cost;
                filtered.source_breakdown.insert(harness.clone(), matched);
            }
        }
        if !filtered.source_breakdown.is_empty() {
            filtered_days.push(filtered);
        }
    }
    filtered_days
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CacheRateScale {
    pub min: f64,
    pub max: f64,
    pub low: f64,
    pub high: f64,
    fences: Option<(f64, f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outlier {
    Low,
    High,
}

impl CacheRateScale {
    fn new(rates: impl Iterator<Item = f64>) -> Option<Self> {
        let mut rates: Vec<f64> = rates.collect();
        rates.sort_by(f64::total_cmp);
        let min = *rates.first()?;
        let max = *rates.last()?;
        if rates.len() < 4 {
            return Some(Self {
                min,
                max,
                low: min,
                high: max,
                fences: None,
            });
        }

        let quartile = |fraction: f64| {
            let index = (rates.len() - 1) as f64 * fraction;
            let floor = index.floor() as usize;
            rates[floor] + (rates[index.ceil() as usize] - rates[floor]) * index.fract()
        };
        let q1 = quartile(0.25);
        let q3 = quartile(0.75);
        let spread = 1.5 * (q3 - q1);
        let fences = (q1 - spread, q3 + spread);
        let low = rates[rates.partition_point(|rate| *rate < fences.0)];
        let high = rates[rates.partition_point(|rate| *rate <= fences.1) - 1];
        Some(Self {
            min,
            max,
            low,
            high,
            fences: Some(fences),
        })
    }

    pub fn outlier(self, rate: f64) -> Option<Outlier> {
        let (low, high) = self.fences?;
        if rate < low {
            Some(Outlier::Low)
        } else if rate > high {
            Some(Outlier::High)
        } else {
            None
        }
    }

    pub fn intensity(self, rate: f64) -> f64 {
        if self.low == self.high {
            return match rate.total_cmp(&self.low) {
                std::cmp::Ordering::Less => 0.0,
                std::cmp::Ordering::Equal => 0.5,
                std::cmp::Ordering::Greater => 1.0,
            };
        }
        ((rate - self.low) / (self.high - self.low)).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::data::DailyModelInfo;

    fn test_window() -> crate::tui::data::StatsWindow {
        crate::tui::data::StatsWindow {
            end: NaiveDate::from_ymd_opt(2026, 12, 7).unwrap(),
        }
    }

    fn sample_day(day: u32, rows: &[(&str, &str, u64, u64, bool)]) -> DailyUsage {
        let mut daily = DailyUsage {
            date: NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
            tokens: TokenBreakdown::default(),
            cost: 0.0,
            source_breakdown: BTreeMap::new(),
            message_count: 0,
            turn_count: 0,
        };
        for &(harness, model, input, cache_read, incomplete) in rows {
            let source = daily
                .source_breakdown
                .entry(harness.to_string())
                .or_insert_with(|| DailySourceInfo {
                    tokens: TokenBreakdown::default(),
                    cost: 0.0,
                    models: BTreeMap::new(),
                });
            let tokens = TokenBreakdown {
                input,
                cache_read,
                cache_hit_rate_incomplete: incomplete,
                ..TokenBreakdown::default()
            };
            let cost = (input + cache_read) as f64;
            source.tokens.merge(&tokens);
            source.cost += cost;
            source.models.insert(
                model.to_string(),
                DailyModelInfo {
                    provider: "test".to_string(),
                    display_name: model.to_string(),
                    color_key: model.to_string(),
                    tokens: tokens.clone(),
                    cost,
                    messages: 1,
                    performance: Default::default(),
                },
            );
            daily.tokens.merge(&tokens);
            daily.cost += cost;
        }
        daily
    }

    #[test]
    fn cache_heatmap_uses_observed_inliers_and_marks_both_outlier_directions() {
        let scale =
            CacheRateScale::new([0.0, 0.70, 0.71, 0.72, 0.73, 0.74, 1.0].into_iter()).unwrap();
        assert_eq!((scale.min, scale.max), (0.0, 1.0));
        assert_eq!((scale.low, scale.high), (0.70, 0.74));
        assert_eq!(scale.outlier(0.0), Some(Outlier::Low));
        assert_eq!(scale.outlier(1.0), Some(Outlier::High));
        assert_eq!(scale.outlier(0.72), None);
        assert_eq!(scale.intensity(0.70), 0.0);
        assert_eq!(scale.intensity(0.74), 1.0);
    }

    #[test]
    fn cache_heatmap_retains_a_real_zero_and_handles_a_flat_or_small_population() {
        let zero = CacheRateScale::new([0.0; 5].into_iter()).unwrap();
        assert_eq!(zero.outlier(0.0), None);
        assert_eq!(zero.intensity(0.0), 0.5);
        let sparse = CacheRateScale::new([0.0, 0.95, 1.0].into_iter()).unwrap();
        assert_eq!(sparse.outlier(0.0), None);
        assert_eq!((sparse.low, sparse.high), (0.0, 1.0));
    }

    #[test]
    fn filters_intersect_without_merging_other_harnesses_or_rebasing_the_scale() {
        let data = UsageData {
            daily: vec![
                sample_day(
                    3,
                    &[
                        ("codex", "gpt", 1, 9, false),
                        ("codex", "other", 10, 0, true),
                        ("pi", "gpt", 60, 30, false),
                        ("claude", "gpt", 5, 5, false),
                    ],
                ),
                sample_day(2, &[("codex", "gpt", 10, 0, false)]),
                sample_day(1, &[("pi", "gpt", 0, 100, false)]),
            ],
            stats_window: test_window(),
            ..UsageData::default()
        };
        let mut stats = StatsState::default();
        let unfiltered = stats.scope(&data);
        let date = data.daily[0].date;
        stats.selection.borrow_mut().filters = StatsFilters {
            harnesses: BTreeSet::from(["codex".to_string(), "pi".to_string()]),
            models: BTreeSet::from(["gpt".to_string()]),
        };
        let scope = stats.scope(&data);
        let day = scope.day(&data, date).unwrap();
        assert_eq!(day.tokens.total(), 100);
        assert_eq!(day.cost, 100.0);
        assert_eq!(day.tokens.cache_hit_rate(), Some(0.39));
        assert_eq!(day.source_breakdown.len(), 2);
        assert_eq!(scope.max_cost, unfiltered.max_cost);
        assert_eq!(scope.max_tokens, unfiltered.max_tokens);
        assert_eq!(
            scope.cache_scale.unwrap().low,
            unfiltered.cache_scale.unwrap().low
        );
        assert_eq!(
            scope.cache_scale.unwrap().high,
            unfiltered.cache_scale.unwrap().high
        );
    }

    #[test]
    fn favorite_model_sums_cost_within_the_harness_and_model_selection() {
        let data = UsageData {
            daily: vec![
                sample_day(
                    2,
                    &[
                        ("codex", "gpt-4o", 6, 0, false),
                        ("codex", "gpt-5", 10, 0, false),
                    ],
                ),
                sample_day(
                    1,
                    &[("pi", "gpt-4o", 6, 0, false), ("pi", "other", 1, 0, false)],
                ),
            ],
            stats_window: test_window(),
            ..UsageData::default()
        };
        let winner = |harnesses: &[&str], models: &[&str]| {
            let filters = StatsFilters {
                harnesses: harnesses.iter().map(|s| s.to_string()).collect(),
                models: models.iter().map(|s| s.to_string()).collect(),
            };
            StatsScope::new(&data, &filters)
                .favorite_model
                .map(|model| model.display_name)
        };

        assert_eq!(winner(&[], &[]).as_deref(), Some("gpt-4o"));
        assert_eq!(winner(&["codex", "pi"], &[]), winner(&[], &[]));
        assert_eq!(
            winner(&["codex", "pi"], &["gpt-5", "gpt-4o"]).as_deref(),
            Some("gpt-4o")
        );
        assert_eq!(
            winner(&["codex"], &["gpt-5", "gpt-4o"]).as_deref(),
            Some("gpt-5")
        );
        assert_eq!(winner(&[], &["other"]).as_deref(), Some("other"));
        assert_eq!(winner(&["codex"], &["other"]), None);
    }

    #[test]
    fn session_count_is_unique_with_or_without_filters() {
        use crate::tui::data::{ModelUsage, SessionModel, SessionUsage};

        let mut session = SessionUsage::new("codex", "shared-id");
        session.models = ["gpt", "other"]
            .into_iter()
            .map(|name| SessionModel {
                display_name: name.to_string(),
                provider: "test".to_string(),
                color_key: name.to_string(),
            })
            .collect();
        session.stats_models = vec!["gpt".into(), "other".into()];
        let models = ["gpt", "other"]
            .into_iter()
            .map(|name| ModelUsage {
                model: name.to_string(),
                color_key: name.to_string(),
                provider: "test".to_string(),
                client: "codex".to_string(),
                workspace_key: None,
                workspace_label: None,
                machine: None,
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                performance: Default::default(),
                session_count: 1,
                group_key: name.to_string(),
                daily: Vec::new(),
            })
            .collect();
        let mut data = UsageData {
            models,
            daily: vec![sample_day(1, &[("codex", "gpt", 10, 0, false)])],
            sessions: vec![session.clone()],
            stats_window: test_window(),
            ..UsageData::default()
        };
        let mut filters = StatsFilters::default();
        assert_eq!(StatsScope::new(&data, &filters).sessions, Some(1));
        filters.harnesses.insert("codex".to_string());
        assert_eq!(StatsScope::new(&data, &filters).sessions, Some(1));
        filters
            .models
            .extend(["gpt".to_string(), "other".to_string()]);
        assert_eq!(StatsScope::new(&data, &filters).sessions, Some(1));

        // Identical IDs in two harnesses are two sessions.
        let mut pi = session.clone();
        pi.client = "pi".into();
        data.sessions.push(pi);
        data.sessions.push(session);
        assert_eq!(
            StatsScope::new(&data, &StatsFilters::default()).sessions,
            Some(2)
        );

        // A cache containing model aggregates but no session rows cannot
        // provide a unique count until the background scan has finished.
        data.sessions.clear();
        assert_eq!(
            StatsScope::new(&data, &StatsFilters::default()).sessions,
            None
        );
        assert_eq!(StatsScope::new(&data, &filters).sessions, None);
    }

    #[test]
    fn filtered_peak_hour_uses_the_client_model_intersection_and_earliest_tie() {
        let hour = |day, h, codex, pi, other| HourlyUsage {
            datetime: NaiveDate::from_ymd_opt(2026, 12, day)
                .unwrap()
                .and_hms_opt(h, 0, 0)
                .unwrap(),
            tokens: TokenBreakdown {
                input: codex + pi + other,
                ..Default::default()
            },
            cost: 0.0,
            clients: BTreeSet::new(),
            models: BTreeMap::new(),
            source_breakdown: BTreeMap::new(),
            client_model_tokens: BTreeMap::from([
                (
                    "codex".into(),
                    BTreeMap::from([("shared".into(), codex), ("other".into(), other)]),
                ),
                ("pi".into(), BTreeMap::from([("shared".into(), pi)])),
            ]),
            message_count: 1,
            turn_count: 1,
        };
        let hourly = [
            hour(1, 14, 10, 0, 0),
            hour(2, 14, 20, 0, 0),
            hour(2, 15, 30, 1000, 0),
            hour(2, 16, 5, 0, 200),
        ];
        let mut filters = StatsFilters::default();
        filters.harnesses.insert("codex".into());
        assert_eq!(filters.peak_hour(&hourly), Some(16));
        filters.models.insert("shared".into());
        assert_eq!(filters.peak_hour(&hourly), Some(14));
        filters.harnesses.clear();
        assert_eq!(filters.peak_hour(&hourly), Some(15));
        filters.harnesses.insert("pi".into());
        filters.models = ["other".into()].into();
        assert_eq!(filters.peak_hour(&hourly), None);
    }

    #[test]
    fn complete_filtered_rows_get_a_scale_even_when_no_global_day_is_complete() {
        let data = UsageData {
            daily: vec![sample_day(
                1,
                &[("pi", "gpt", 10, 0, false), ("codex", "gpt", 10, 0, true)],
            )],
            stats_window: test_window(),
            ..UsageData::default()
        };
        let mut stats = StatsState::default();
        assert_eq!(stats.scope(&data).cache_scale.unwrap().min, 0.0);
        stats
            .selection
            .borrow_mut()
            .filters
            .harnesses
            .insert("pi".to_string());
        let scope = stats.scope(&data);
        let day = scope.day(&data, data.daily[0].date).unwrap();
        assert_eq!(day.tokens.cache_hit_rate(), Some(0.0));
    }
    #[test]
    fn compact_stats_separates_metric_choice_from_filtered_totals() {
        use crate::tui::{
            app::{App, Tab, TuiConfig},
            i18n::TuiLanguage,
            ui,
        };
        use ratatui::{backend::TestBackend, Terminal};
        let data = UsageData {
            daily: vec![sample_day(
                3,
                &[("pi", "gpt", 5, 95, false), ("codex", "gpt", 30, 70, false)],
            )],
            stats_window: test_window(),
            total_tokens: 9999,
            undated_tokens: 777,
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(
            TuiConfig {
                initial_tab: Some(Tab::Stats),
                ..Default::default()
            },
            Some(data),
        )
        .unwrap();
        app.settings.tui_language = TuiLanguage::En;
        {
            let mut selection = app.stats.selection.borrow_mut();
            selection.metric = GraphMetric::CacheHitRate;
            selection.filters.harnesses.insert("pi".into());
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
        let lines: Vec<String> = terminal
            .backend()
            .buffer()
            .content()
            .chunks(80)
            .map(|row| row.iter().map(|c| c.symbol()).collect())
            .collect();
        let controls = lines
            .iter()
            .find(|row| row.contains("Harness: Pi"))
            .unwrap();
        assert!(controls.contains("Cache hit rate"));
        assert!(!controls.contains('%'));
        assert!(
            lines
                .iter()
                .any(|row| row.contains("Cache hit rate 95.00%")),
            "{lines:#?}"
        );
        assert!(lines
            .iter()
            .any(|row| row.contains("100 tokens") && row.contains("$100.00")));
        assert!(!lines.iter().any(|row| row.contains("undated")));
    }

    #[test]
    fn short_stats_panels_keep_the_percent_sign_at_narrow_widths() {
        use crate::tui::{
            app::{App, Tab, TuiConfig},
            i18n::TuiLanguage,
            ui,
        };
        use ratatui::{backend::TestBackend, Terminal};
        let data = UsageData {
            daily: vec![sample_day(1, &[("pi", "gpt", 0, 100, false)])],
            stats_window: test_window(),
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(TuiConfig::default(), Some(data)).unwrap();
        app.current_tab = Tab::Stats;
        app.settings.tui_language = TuiLanguage::En;
        app.stats.selection.borrow_mut().metric = GraphMetric::CacheHitRate;
        for (width, expected) in [(22, "Cache% 100.00%"), (9, "100.00%"), (6, "100%")] {
            app.handle_resize(width, 24);
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
            let rendered: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(rendered.contains(expected), "{width}: {rendered}");
        }
    }

    #[test]
    fn mouse_pickers_filter_the_rendered_day_detail() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};

        use crate::tui::app::{App, ClickAction, Tab, TuiConfig};
        use crate::tui::data::{ContributionDay, GraphData};
        use crate::tui::i18n::TuiLanguage;
        use crate::tui::ui;

        let daily = sample_day(
            3,
            &[
                ("codex", "gpt", 1, 9, false),
                ("pi", "gpt", 60, 30, false),
                ("zed", "gemini", 2, 8, false),
            ],
        );
        let graph_day = ContributionDay {
            date: daily.date,
            tokens: daily.tokens.total(),
            cost: daily.cost,
            intensity: 1.0,
        };
        let data = UsageData {
            daily: vec![daily],
            graph: Some(GraphData {
                weeks: vec![vec![Some(graph_day)]],
            }),
            stats_window: test_window(),
            ..UsageData::default()
        };
        let mut app = App::new_with_cached_data(
            TuiConfig {
                initial_tab: Some(Tab::Stats),
                ..TuiConfig::default()
            },
            Some(data),
        )
        .unwrap();
        app.settings.tui_language = TuiLanguage::En;

        let mut terminal = Terminal::new(TestBackend::new(100, 40)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
            terminal.draw(|frame| ui::render(frame, app)).unwrap();
        };
        let click = |app: &mut App, column, row| {
            app.handle_mouse_event(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
        };
        let button = |app: &App, picker| -> Rect {
            app.click_areas
                .iter()
                .find_map(|area| match area.action {
                    ClickAction::StatsPicker {
                        picker: kind,
                        anchor,
                    } if kind == picker => Some(anchor),
                    _ => None,
                })
                .unwrap()
        };
        draw(&mut terminal, &mut app);
        let metric = button(&app, StatsPicker::Metric);
        click(&mut app, metric.x, metric.y);
        draw(&mut terminal, &mut app);
        click(&mut app, metric.x + 1, metric.bottom() + 3);
        assert_eq!(
            app.stats.selection.borrow().metric,
            GraphMetric::CacheHitRate
        );

        draw(&mut terminal, &mut app);
        let harness = button(&app, StatsPicker::Harness);
        click(&mut app, harness.x, harness.y);
        draw(&mut terminal, &mut app);
        click(&mut app, harness.x + 1, harness.bottom() + 3);
        click(&mut app, harness.x + 1, harness.bottom() + 4);
        assert_eq!(
            app.stats.selection.borrow().filters.harnesses,
            BTreeSet::from(["codex".to_string(), "pi".to_string()]),
        );
        click(&mut app, 0, 0);

        draw(&mut terminal, &mut app);
        let model = button(&app, StatsPicker::Model);
        click(&mut app, model.x, model.y);
        draw(&mut terminal, &mut app);
        click(&mut app, model.x + 1, model.bottom() + 3);
        assert_eq!(
            app.stats.selection.borrow().filters.models,
            BTreeSet::from(["gpt".to_string()])
        );
        click(&mut app, 0, 0);

        draw(&mut terminal, &mut app);
        let cell = app
            .click_areas
            .iter()
            .find(|area| matches!(area.action, ClickAction::GraphCell { .. }))
            .unwrap()
            .rect;
        click(&mut app, cell.x, cell.y);
        draw(&mut terminal, &mut app);
        let render: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(render.contains("Cache hit rate 39.00%"), "{render}");
        assert!(!render.contains("gemini"));
    }
}
