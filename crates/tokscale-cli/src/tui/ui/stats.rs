use ratatui::layout::Flex;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Paragraph};

use super::click_areas;
use super::widgets::{
    allocate_segment_cells, display_width, format_cost, format_tokens, get_client_color,
    get_client_display_name, truncate_ellipsis_to_width_with_marker, viewport_scrollbar_state,
};
use crate::tui::app::{App, ClickAction};
use crate::tui::data::{ContributionDay, StatsWindow};
use crate::tui::i18n::{tr, MessageKey, TuiLanguage};
use crate::tui::settings::CacheMetric;
use crate::tui::stats::{GraphMetric, Outlier, StatsPicker, StatsScope};
use crate::ui_glyphs::ChartFill;

const CELL_WIDTH: u16 = 2;
fn day_labels(lang: TuiLanguage) -> &'static [&'static str] {
    match lang {
        TuiLanguage::En => &["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
        TuiLanguage::Ko => &["일", "월", "화", "수", "목", "금", "토"],
        TuiLanguage::Ja => &["日", "月", "火", "水", "木", "金", "土"],
        TuiLanguage::ZhCn => &["日", "一", "二", "三", "四", "五", "六"],
        TuiLanguage::Fr => &["dim", "lun", "mar", "mer", "jeu", "ven", "sam"],
    }
}

fn month_labels(lang: TuiLanguage) -> &'static [&'static str] {
    match lang {
        TuiLanguage::En => &[
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ],
        TuiLanguage::Ko => &[
            "1월", "2월", "3월", "4월", "5월", "6월", "7월", "8월", "9월", "10월", "11월", "12월",
        ],
        TuiLanguage::Ja => &[
            "1月", "2月", "3月", "4月", "5月", "6月", "7月", "8月", "9月", "10月", "11月", "12月",
        ],
        TuiLanguage::ZhCn => &[
            "1月", "2月", "3月", "4月", "5月", "6月", "7月", "8月", "9月", "10月", "11月", "12月",
        ],
        TuiLanguage::Fr => &[
            "jan", "fév", "mar", "avr", "mai", "jui", "jul", "aoû", "sep", "oct", "nov", "déc",
        ],
    }
}

fn contribution_cell(app: &App, color: Color, selected: bool, empty: bool) -> (String, Style) {
    match app.glyphs.chart_fill {
        ChartFill::Foreground => {
            if selected {
                (
                    app.glyphs.heat_selected.to_string(),
                    app.theme.graph_cell_selected_style(color),
                )
            } else if empty {
                (
                    app.glyphs.heat_empty.to_string(),
                    app.theme.subtle_text_style(),
                )
            } else {
                (app.glyphs.heat_cell.to_string(), Style::default().fg(color))
            }
        }
        ChartFill::Background => {
            if selected {
                (
                    app.glyphs.heat_selected.to_string(),
                    app.theme.graph_cell_selected_style(color),
                )
            } else if empty {
                (
                    app.glyphs.heat_empty.to_string(),
                    app.theme.subtle_text_style(),
                )
            } else {
                (
                    app.glyphs.heat_cell.to_string(),
                    Style::default().bg(app.theme.graph_cell_background(color)),
                )
            }
        }
    }
}

pub fn render(frame: &mut Frame, app: &mut App, area: Rect) {
    let scope = app.stats.scope(&app.data);
    let has_selected_cell = app.selected_graph_cell.is_some();
    let stats_compact_h: u16 = 8;
    let min_breakdown_h: u16 = 6;
    let min_graph_h: u16 = 12;
    let sufficient_for_both = area.height >= min_graph_h + stats_compact_h + min_breakdown_h;

    if has_selected_cell && sufficient_for_both {
        // Three-zone layout: graph + compact stats + breakdown
        let non_stats = area.height.saturating_sub(stats_compact_h);
        let surplus = non_stats.saturating_sub(min_graph_h + min_breakdown_h);
        let graph_h = min_graph_h + (surplus * 3 / 5); // 60% of surplus to graph
        let breakdown_h = non_stats.saturating_sub(graph_h); // 40% to breakdown

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(graph_h),
                Constraint::Length(stats_compact_h),
                Constraint::Length(breakdown_h),
            ])
            .split(area);

        render_graph(frame, app, chunks[0], &scope, false);
        render_stats_panel(frame, app, chunks[1], &scope);
        render_breakdown_panel(frame, app, chunks[2], &scope);
    } else if has_selected_cell {
        // Not enough room for both: graph + breakdown only
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(12), Constraint::Length(12)])
            .split(area);

        render_graph(frame, app, chunks[0], &scope, true);
        render_breakdown_panel(frame, app, chunks[1], &scope);
    } else {
        // No cell selected: graph + full stats
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(12), Constraint::Length(12)])
            .split(area);

        render_graph(frame, app, chunks[0], &scope, false);
        render_stats_panel(frame, app, chunks[1], &scope);
    }
}

fn render_graph(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    scope: &StatsScope,
    show_period_cache_rate: bool,
) {
    let theme_border = app.theme.border;
    let theme_accent = app.theme.accent;
    let theme_background = app.theme.background;
    let theme_muted = app.theme.muted;
    let metric = app.stats.selection.borrow().metric;
    let selected_cell = app.selected_graph_cell;
    let is_narrow = app.is_narrow();

    let lang = app.settings.tui_language;
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_set(app.glyphs.border)
        .border_style(Style::default().fg(theme_border))
        .title(Span::styled(
            tr(lang, MessageKey::TitleContributionGraph),
            Style::default()
                .fg(theme_accent)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(theme_background));
    if show_period_cache_rate && metric == GraphMetric::CacheHitRate {
        let label = tr(lang, MessageKey::StatsPeriodCacheHitRate);
        let rate = CacheMetric::HitRate.format(&scope.tokens, app.glyphs);
        block = block.title_bottom(Line::from(vec![
            Span::styled(format!(" {label} "), app.theme.secondary_text_style()),
            Span::styled(format!("{rate} "), app.theme.count_style()),
        ]));
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);

    render_controls(
        frame,
        app,
        Rect::new(inner.x, inner.y, inner.width, inner.height.min(1)),
    );
    let graph = match &app.data.graph {
        Some(g) => g,
        None => return,
    };

    let label_width = if is_narrow { 2u16 } else { 4u16 };
    let graph_start_x = inner.x + label_width;
    let graph_start_y = inner.y + 2;

    let day_labels = day_labels(lang);
    for (day_idx, label) in day_labels.iter().enumerate() {
        if day_idx % 2 == 1 {
            let y = graph_start_y + day_idx as u16;
            if y < inner.y + inner.height {
                let display_label = if is_narrow { "" } else { *label };
                let text = Paragraph::new(display_label).style(Style::default().fg(theme_muted));
                frame.render_widget(text, Rect::new(inner.x, y, label_width, 1));
            }
        }
    }

    let max_weeks = (inner.width.saturating_sub(label_width) / CELL_WIDTH) as usize;
    let weeks_to_show = graph.weeks.len().min(max_weeks);
    let start_week = graph.weeks.len().saturating_sub(weeks_to_show);

    let mut click_areas_to_add: Vec<(Rect, usize, usize)> = Vec::new();

    for (week_idx, week) in graph.weeks.iter().skip(start_week).enumerate() {
        let x = graph_start_x + (week_idx as u16 * CELL_WIDTH);

        for (day_idx, day_opt) in week.iter().enumerate() {
            let y = graph_start_y + day_idx as u16;

            if x >= inner.x + inner.width || y >= inner.y + inner.height {
                continue;
            }

            let actual_week_idx = week_idx + start_week;
            let is_selected = selected_cell == Some((actual_week_idx, day_idx));

            let (cell_str, style) = graph_cell(app, scope, metric, day_opt.as_ref(), is_selected);

            let cell = Paragraph::new(cell_str).style(style);
            frame.render_widget(cell, Rect::new(x, y, CELL_WIDTH, 1));

            if day_opt.is_some() {
                click_areas_to_add.push((Rect::new(x, y, CELL_WIDTH, 1), actual_week_idx, day_idx));
            }
        }
    }

    let month_y = inner.y.saturating_add(1);
    let mut current_month: Option<usize> = None;
    let month_labels = month_labels(lang);

    for (week_idx, week) in graph.weeks.iter().skip(start_week).enumerate() {
        if month_y >= inner.bottom() {
            break;
        }
        if let Some(day) = week.iter().flatten().next() {
            let month = day
                .date
                .format("%m")
                .to_string()
                .parse::<usize>()
                .unwrap_or(1)
                - 1;
            if current_month != Some(month) {
                current_month = Some(month);
                let x = graph_start_x + (week_idx as u16 * CELL_WIDTH);
                if month < month_labels.len() {
                    let label_text = month_labels[month];
                    let label_w = unicode_width::UnicodeWidthStr::width(label_text) as u16;
                    if x + label_w <= inner.x + inner.width {
                        let label =
                            Paragraph::new(label_text).style(Style::default().fg(theme_muted));
                        frame.render_widget(label, Rect::new(x, month_y, label_w, 1));
                    }
                }
            }
        }
    }
    for (rect, week, day) in click_areas_to_add {
        app.add_click_area(rect, ClickAction::GraphCell { week, day });
    }

    let legend_y = graph_start_y.saturating_add(7);
    if metric == GraphMetric::CacheHitRate && legend_y < inner.bottom() {
        render_cache_legend(
            frame,
            app,
            Rect::new(inner.x, legend_y, inner.width, 1),
            scope,
        );
    }
}

fn render_controls(frame: &mut Frame, app: &mut App, area: Rect) {
    if area.is_empty() {
        return;
    }
    let lang = app.settings.tui_language;
    let selection = app.stats.selection.borrow();
    let all = tr(lang, MessageKey::StatsAll);
    let selected_label =
        |choices: &std::collections::BTreeSet<String>, is_harness| match choices.len() {
            0 => all.to_string(),
            1 if is_harness => get_client_display_name(choices.first().unwrap()),
            1 => choices.first().unwrap().clone(),
            count => count.to_string(),
        };
    let buttons = [
        (
            StatsPicker::Metric,
            tr(lang, selection.metric.label()).to_string(),
        ),
        (
            StatsPicker::Harness,
            format!(
                "{}: {}",
                tr(lang, MessageKey::StatsHarness),
                selected_label(&selection.filters.harnesses, true)
            ),
        ),
        (
            StatsPicker::Model,
            format!(
                "{}: {}",
                tr(lang, MessageKey::ColModel),
                selected_label(&selection.filters.models, false)
            ),
        ),
    ];
    drop(selection);

    let arrow = app.glyphs.scrollbar_down;
    let suffix = 1 + display_width(arrow);
    let widths = buttons
        .each_ref()
        .map(|(_, label)| display_width(label) + suffix);
    // Reserve two cells between controls before trimming long filter values.
    let available = usize::from(area.width);
    let gaps = available.saturating_sub(buttons.len()).min(4);
    let budgets = allocate_segment_cells(&widths, available - gaps);
    let controls: Vec<_> = buttons
        .into_iter()
        .zip(budgets)
        .filter_map(|((picker, label), width)| {
            if width == 0 {
                return None;
            }
            let label = truncate_ellipsis_to_width_with_marker(
                &label,
                width.saturating_sub(suffix),
                app.glyphs.ellipsis,
            );
            let text = if label.is_empty() {
                arrow.to_string()
            } else {
                format!("{label} {arrow}")
            };
            Some((picker, text))
        })
        .collect();
    let lengths = controls.iter().map(|(_, text)| display_width(text) as u16);
    let free = area.width - lengths.clone().sum::<u16>();
    let flex = if free >= 8 {
        Flex::SpaceAround
    } else {
        Flex::SpaceBetween
    };
    let rects = Layout::horizontal(lengths.map(Constraint::Length))
        .flex(flex)
        .split(area);
    let style = Style::default().fg(app.theme.accent).bold();
    for ((picker, text), &rect) in controls.into_iter().zip(rects.iter()) {
        frame.render_widget(Paragraph::new(text).style(style), rect);
        app.add_click_area(
            rect,
            ClickAction::StatsPicker {
                picker,
                anchor: rect,
            },
        );
    }
}

fn graph_cell(
    app: &App,
    scope: &StatsScope,
    metric: GraphMetric,
    day: Option<&ContributionDay>,
    selected: bool,
) -> (String, Style) {
    let colors = app.theme.colors;
    let Some(day) = day else {
        return contribution_cell(app, colors[0], selected, true);
    };
    let daily = scope.day(&app.data, day.date);
    let intensity = match metric {
        GraphMetric::Cost => {
            let cost = if scope.is_filtered() {
                let Some(daily) = daily else {
                    return contribution_cell(app, colors[0], selected, true);
                };
                daily.cost
            } else {
                day.cost
            };
            if cost <= 0.0 || scope.max_cost <= 0.0 {
                return contribution_cell(app, colors[0], selected, daily.is_none());
            }
            cost / scope.max_cost
        }
        GraphMetric::Tokens => {
            let tokens = if scope.is_filtered() {
                daily.map_or(0, |daily| daily.tokens.total())
            } else {
                day.tokens
            };
            if tokens == 0 || scope.max_tokens == 0 {
                return contribution_cell(app, colors[0], selected, true);
            }
            tokens as f64 / scope.max_tokens as f64
        }
        GraphMetric::CacheHitRate => {
            let Some(daily) = daily else {
                return contribution_cell(app, colors[0], selected, true);
            };
            let Some(rate) = daily.tokens.cache_hit_rate() else {
                return marked_cell(app, app.glyphs.missing, colors[0], selected);
            };
            let Some(scale) = scope.cache_scale else {
                return marked_cell(app, app.glyphs.missing, colors[0], selected);
            };
            match scale.outlier(rate) {
                Some(Outlier::Low) => {
                    return marked_cell(app, app.glyphs.scrollbar_down, colors[1], selected);
                }
                Some(Outlier::High) => {
                    return marked_cell(app, app.glyphs.scrollbar_up, colors[4], selected);
                }
                None => scale.intensity(rate),
            }
        }
    };
    let index = match intensity {
        n if !n.is_finite() || n <= 0.0 => usize::from(metric == GraphMetric::CacheHitRate),
        n if n < 0.25 => 1,
        n if n < 0.50 => 2,
        n if n < 0.75 => 3,
        _ => 4,
    };
    contribution_cell(app, colors[index], selected, false)
}

fn marked_cell(app: &App, marker: &str, color: Color, selected: bool) -> (String, Style) {
    let style = if selected {
        app.theme
            .accent_control_style()
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else if marker == app.glyphs.missing {
        app.theme.secondary_text_style()
    } else {
        Style::default().fg(color).add_modifier(Modifier::BOLD)
    };
    (marker.to_string(), style)
}

fn render_cache_legend(frame: &mut Frame, app: &App, area: Rect, scope: &StatsScope) {
    let Some(scale) = scope.cache_scale else {
        return;
    };
    let percent = |rate: f64| format!("{:.1}%", rate * 100.0);
    let mut spans = vec![Span::styled(
        percent(scale.low),
        app.theme.secondary_text_style(),
    )];
    for &color in app.theme.colors.iter().skip(1) {
        let (label, style) = contribution_cell(app, color, false, false);
        spans.push(Span::styled(label, style));
    }
    spans.push(Span::styled(
        percent(scale.high),
        app.theme.secondary_text_style(),
    ));

    if scale.min < scale.low || scale.max > scale.high {
        let observed = tr(app.settings.tui_language, MessageKey::StatsObservedRange);
        spans.push(Span::styled(
            format!("  {observed} "),
            app.theme.secondary_text_style(),
        ));
        spans.push(Span::styled(
            format!("{}-{}", percent(scale.min), percent(scale.max)),
            app.theme.secondary_text_style(),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_stats_panel(frame: &mut Frame, app: &App, area: Rect, scope: &StatsScope) {
    let lang = app.settings.tui_language;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(app.glyphs.border)
        .border_style(Style::default().fg(app.theme.border))
        .title(Span::styled(
            format!(" {} ", tr(lang, MessageKey::TabStats)),
            Style::default()
                .fg(app.theme.accent)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(app.theme.background));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let is_narrow = app.is_narrow();
    let total_tokens = scope.tokens.total();
    let total_cost = scope.cost;
    let active_days = scope.active_days;
    let total_days = StatsWindow::DAYS;
    let (favorite_model_name, model_color) = scope.favorite_model.as_ref().map_or_else(
        || ("N/A", app.model_color("N/A")),
        |model| {
            (
                model.display_name.as_str(),
                app.model_color_for(&model.provider, &model.color_key),
            )
        },
    );
    let sessions = scope
        .sessions
        .map_or_else(|| app.glyphs.missing.to_string(), |count| count.to_string());
    let peak_hour = scope.peak_hour.map_or_else(
        || {
            if scope.is_filtered() {
                app.glyphs.missing
            } else {
                "N/A"
            }
            .to_string()
        },
        |hour| format!("{hour:02}:00"),
    );

    let col1_width = inner.width.min(if is_narrow { 36 } else { 60 });
    let col2_x = inner.x + col1_width;
    let y_max = inner.y + inner.height;

    let mut y = inner.y;

    let cache_rate = |width: u16| {
        let width = usize::from(width);
        let metric = CacheMetric::HitRate;
        let value = metric.format_for_width(&scope.tokens, app.glyphs, width);
        let label = [tr(lang, MessageKey::StatsCacheHitRate), metric.label(lang)]
            .into_iter()
            .find(|label| display_width(label) + 1 + display_width(&value) <= width);
        let mut spans = Vec::new();
        if let Some(label) = label {
            spans.push(Span::styled(label, Style::default().fg(app.theme.muted)));
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(value, app.theme.count_style()));
        Line::from(spans)
    };
    // The normal cache row is fifth. Keep the selected metric visible in short panels.
    let row1 =
        if inner.height < 5 && app.stats.selection.borrow().metric == GraphMetric::CacheHitRate {
            cache_rate(col1_width)
        } else {
            let row1_label = if is_narrow {
                tr(lang, MessageKey::StatsFavoriteModelShort)
            } else {
                tr(lang, MessageKey::StatsFavoriteModel)
            };
            Line::from(vec![
                Span::styled(row1_label, Style::default().fg(app.theme.muted)),
                Span::raw(" "),
                Span::styled(
                    truncate_model_name(
                        favorite_model_name,
                        if is_narrow { 15 } else { 30 },
                        app.glyphs.ellipsis,
                    ),
                    Style::default().fg(model_color),
                ),
            ])
        };
    frame.render_widget(Paragraph::new(row1), Rect::new(inner.x, y, col1_width, 1));

    let tokens_label = if is_narrow {
        tr(lang, MessageKey::StatsTokensShort)
    } else {
        tr(lang, MessageKey::StatsTotalTokens)
    };
    let row1_col2 = Line::from(vec![
        Span::styled(tokens_label, Style::default().fg(app.theme.muted)),
        Span::raw(" "),
        Span::styled(format_tokens(total_tokens), app.theme.count_style()),
    ]);
    frame.render_widget(
        Paragraph::new(row1_col2),
        Rect::new(col2_x, y, inner.width.saturating_sub(col1_width), 1),
    );

    y += 1;
    if y >= y_max {
        return;
    }

    let row2 = Line::from(vec![
        Span::styled(
            tr(lang, MessageKey::StatsSessions),
            Style::default().fg(app.theme.muted),
        ),
        Span::raw(" "),
        Span::styled(sessions.to_string(), app.theme.count_style()),
    ]);
    frame.render_widget(Paragraph::new(row2), Rect::new(inner.x, y, col1_width, 1));

    let cost_label = if is_narrow {
        tr(lang, MessageKey::StatsCostShort)
    } else {
        tr(lang, MessageKey::StatsTotalCost)
    };
    let row2_col2 = Line::from(vec![
        Span::styled(cost_label, Style::default().fg(app.theme.muted)),
        Span::raw(" "),
        Span::styled(format_cost(total_cost), Style::default().fg(Color::Green)),
    ]);
    frame.render_widget(
        Paragraph::new(row2_col2),
        Rect::new(col2_x, y, inner.width.saturating_sub(col1_width), 1),
    );

    y += 1;
    if y >= y_max {
        return;
    }

    // Row 3: Current streak / Longest streak
    let streak_label = if is_narrow {
        tr(lang, MessageKey::StatsStreakShort)
    } else {
        tr(lang, MessageKey::StatsCurrentStreak)
    };
    let format_streak = |streak: u32| -> String {
        let day_key = if streak == 1 {
            MessageKey::CountDay
        } else {
            MessageKey::CountDays
        };
        match lang {
            TuiLanguage::Ko | TuiLanguage::Ja | TuiLanguage::ZhCn => {
                format!("{}{}", streak, tr(lang, day_key))
            }
            TuiLanguage::En | TuiLanguage::Fr => {
                format!("{} {}", streak, tr(lang, day_key))
            }
        }
    };
    let row3 = Line::from(vec![
        Span::styled(streak_label, Style::default().fg(app.theme.muted)),
        Span::raw(" "),
        Span::styled(format_streak(scope.streaks.0), app.theme.count_style()),
    ]);
    frame.render_widget(Paragraph::new(row3), Rect::new(inner.x, y, col1_width, 1));

    let longest_label = if is_narrow {
        tr(lang, MessageKey::StatsLongestStreakShort)
    } else {
        tr(lang, MessageKey::StatsLongestStreak)
    };
    let row3_col2 = Line::from(vec![
        Span::styled(longest_label, Style::default().fg(app.theme.muted)),
        Span::raw(" "),
        Span::styled(format_streak(scope.streaks.1), app.theme.count_style()),
    ]);
    frame.render_widget(
        Paragraph::new(row3_col2),
        Rect::new(col2_x, y, inner.width.saturating_sub(col1_width), 1),
    );

    y += 1;
    if y >= y_max {
        return;
    }

    let active_label = if is_narrow {
        tr(lang, MessageKey::StatsActiveShort)
    } else {
        tr(lang, MessageKey::StatsActiveDays)
    };
    let active_days_line = Line::from(vec![
        Span::styled(active_label, Style::default().fg(app.theme.muted)),
        Span::raw(" "),
        Span::styled(
            format!("{}/{}", active_days, total_days),
            app.theme.count_style(),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(active_days_line),
        Rect::new(inner.x, y, col1_width, 1),
    );

    let peak_label = if is_narrow {
        tr(lang, MessageKey::StatsPeakHourShort)
    } else {
        tr(lang, MessageKey::StatsPeakHour)
    };
    let peak_hour_line = Line::from(vec![
        Span::styled(peak_label, Style::default().fg(app.theme.muted)),
        Span::raw(" "),
        Span::styled(peak_hour, app.theme.count_style()),
    ]);
    frame.render_widget(
        Paragraph::new(peak_hour_line),
        Rect::new(col2_x, y, inner.width.saturating_sub(col1_width), 1),
    );

    y += 1;
    if y >= y_max {
        return;
    }
    frame.render_widget(
        Paragraph::new(cache_rate(inner.width)),
        Rect::new(inner.x, y, inner.width, 1),
    );

    y += 2;
    if y >= y_max || app.stats.selection.borrow().metric == GraphMetric::CacheHitRate {
        return;
    }

    let legend_spans = vec![
        Span::styled(
            format!("{} ", tr(lang, MessageKey::StatsLess)),
            Style::default().fg(app.theme.muted),
        ),
        {
            let (text, style) = contribution_cell(app, app.theme.colors[0], false, true);
            Span::styled(text, style)
        },
        {
            let (text, style) = contribution_cell(app, app.theme.colors[1], false, false);
            Span::styled(text, style)
        },
        Span::raw(" "),
        {
            let (text, style) = contribution_cell(app, app.theme.colors[2], false, false);
            Span::styled(text, style)
        },
        Span::raw(" "),
        {
            let (text, style) = contribution_cell(app, app.theme.colors[3], false, false);
            Span::styled(text, style)
        },
        Span::raw(" "),
        {
            let (text, style) = contribution_cell(app, app.theme.colors[4], false, false);
            Span::styled(text, style)
        },
        Span::styled(
            format!(" {}", tr(lang, MessageKey::StatsMore)),
            Style::default().fg(app.theme.muted),
        ),
    ];
    let legend_line = Line::from(legend_spans);
    frame.render_widget(
        Paragraph::new(legend_line),
        Rect::new(inner.x, y, inner.width, 1),
    );

    y += 2;
    if y >= y_max {
        return;
    }

    if !is_narrow {
        let footer_text = match lang {
            TuiLanguage::Ko => {
                format!("AI 코딩 어시스턴트에 총 ${:.2}를 지출했습니다!", total_cost)
            }
            TuiLanguage::Ja => format!(
                "AIコーディングアシスタントに合計${:.2}を使用しました！",
                total_cost
            ),
            TuiLanguage::ZhCn => format!("您在AI编程助手上共花费了 ${:.2}！", total_cost),
            TuiLanguage::Fr => format!(
                "Votre dépense totale pour les assistants IA est de ${:.2} !",
                total_cost
            ),
            TuiLanguage::En => format!(
                "Your total spending is ${:.2} on AI coding assistants!",
                total_cost
            ),
        };
        let footer = Line::from(Span::styled(
            footer_text,
            Style::default()
                .fg(app.theme.hint_key_color())
                .add_modifier(Modifier::ITALIC),
        ));
        frame.render_widget(
            Paragraph::new(footer),
            Rect::new(inner.x, y, inner.width, 1),
        );
    }
}

fn format_localized_date(date: chrono::NaiveDate, lang: TuiLanguage) -> String {
    use chrono::Datelike;
    let year = date.year();
    let month = date.month() as usize;
    let day = date.day();
    let weekday = date.weekday();

    match lang {
        TuiLanguage::En => {
            let months = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            let weekdays = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
            let w_idx = weekday.num_days_from_monday() as usize;
            let m_str = months.get(month.saturating_sub(1)).unwrap_or(&"Jan");
            let w_str = weekdays.get(w_idx).unwrap_or(&"Mon");
            format!("{}, {} {:02}, {}", w_str, m_str, day, year)
        }
        TuiLanguage::Ko => {
            let weekdays = ["월", "화", "수", "목", "금", "토", "일"];
            let w_idx = weekday.num_days_from_monday() as usize;
            let w_str = weekdays.get(w_idx).unwrap_or(&"월");
            format!("{}년 {}월 {}일 ({})", year, month, day, w_str)
        }
        TuiLanguage::Ja => {
            let weekdays = ["月", "火", "水", "木", "金", "土", "日"];
            let w_idx = weekday.num_days_from_monday() as usize;
            let w_str = weekdays.get(w_idx).unwrap_or(&"月");
            format!("{}年{}月{}日 ({})", year, month, day, w_str)
        }
        TuiLanguage::ZhCn => {
            let weekdays = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
            let w_idx = weekday.num_days_from_monday() as usize;
            let w_str = weekdays.get(w_idx).unwrap_or(&"周一");
            format!("{}年{}月{}日 {}", year, month, day, w_str)
        }
        TuiLanguage::Fr => {
            let months = [
                "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.",
                "nov.", "déc.",
            ];
            let weekdays = ["lun.", "mar.", "mer.", "jeu.", "ven.", "sam.", "dim."];
            let w_idx = weekday.num_days_from_monday() as usize;
            let m_str = months.get(month.saturating_sub(1)).unwrap_or(&"janv.");
            let w_str = weekdays.get(w_idx).unwrap_or(&"lun.");
            format!("{} {} {} {}", w_str, day, m_str, year)
        }
    }
}

fn render_breakdown_panel(frame: &mut Frame, app: &mut App, area: Rect, scope: &StatsScope) {
    let lang = app.settings.tui_language;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(app.glyphs.border)
        .border_style(Style::default().fg(app.theme.border))
        .title(Span::styled(
            tr(lang, MessageKey::TitleDayBreakdown),
            Style::default()
                .fg(app.theme.accent)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(app.theme.background));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let (week_idx, day_idx) = match app.selected_graph_cell {
        Some(cell) => cell,
        None => return,
    };

    let graph = match &app.data.graph {
        Some(g) => g,
        None => {
            app.stats_breakdown_total_lines = 0;
            return;
        }
    };

    let day = match graph
        .weeks
        .get(week_idx)
        .and_then(|w| w.get(day_idx))
        .and_then(|d| d.as_ref())
    {
        Some(d) => d,
        None => {
            app.stats_breakdown_total_lines = 0;
            let no_data = Paragraph::new(tr(lang, MessageKey::EmptyNoDataForDay))
                .style(Style::default().fg(app.theme.muted))
                .alignment(Alignment::Center);
            frame.render_widget(no_data, inner);
            return;
        }
    };

    let daily_usage = scope.day(&app.data, day.date);
    let (tokens, cost) = daily_usage.map_or((0, 0.0), |daily| (daily.tokens.total(), daily.cost));
    let cache_rate = daily_usage.map_or_else(
        || app.glyphs.missing.to_string(),
        |daily| CacheMetric::HitRate.format(&daily.tokens, app.glyphs),
    );

    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format_localized_date(day.date, lang),
                Style::default()
                    .fg(app.theme.foreground)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(format_tokens(tokens), app.theme.count_style()),
            Span::raw("  "),
            Span::styled(
                format_cost(cost),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                tr(lang, MessageKey::StatsCacheHitRate),
                app.theme.secondary_text_style(),
            ),
            Span::raw(" "),
            Span::styled(cache_rate, app.theme.count_style()),
        ]),
        Line::from(""),
    ];

    if let Some(daily) = daily_usage {
        if daily.source_breakdown.is_empty() {
            lines.push(Line::from(Span::styled(
                tr(lang, MessageKey::EmptyNoBreakdownAvailable),
                Style::default().fg(app.theme.muted),
            )));
        } else {
            for (client, source_info) in &daily.source_breakdown {
                let mut models: Vec<_> = source_info.models.values().collect();
                models.sort_by(|a, b| {
                    b.tokens
                        .total()
                        .cmp(&a.tokens.total())
                        .then_with(|| a.display_name.cmp(&b.display_name))
                });

                let client_color = app.theme.color(get_client_color(client));
                let client_name = get_client_display_name(client);
                let model_count = models.len();
                let plural = if model_count > 1 { "s" } else { "" };

                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{} {}", app.glyphs.legend_dot, client_name),
                        Style::default()
                            .fg(client_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" ({} model{})", model_count, plural),
                        Style::default().fg(app.theme.muted),
                    ),
                    Span::raw("  "),
                    Span::styled(
                        format_cost(source_info.cost),
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));

                for model_info in models {
                    let model_color =
                        app.model_color_for(&model_info.provider, &model_info.color_key);
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(app.glyphs.legend_dot, Style::default().fg(model_color)),
                        Span::styled(
                            format!(
                                " {}",
                                truncate_model_name(
                                    &model_info.display_name,
                                    25,
                                    app.glyphs.ellipsis
                                )
                            ),
                            Style::default().fg(app.theme.foreground),
                        ),
                    ]));

                    let is_narrow = app.is_narrow();
                    if is_narrow {
                        let secondary_text_style = app.theme.secondary_text_style();
                        let subtle_text_style = app.theme.subtle_text_style();
                        lines.push(Line::from(vec![
                            Span::styled("    ", Style::default()),
                            Span::styled(
                                format_tokens(model_info.tokens.input),
                                secondary_text_style,
                            ),
                            Span::styled("/", subtle_text_style),
                            Span::styled(
                                format_tokens(model_info.tokens.output),
                                secondary_text_style,
                            ),
                            Span::styled("/", subtle_text_style),
                            Span::styled(
                                format_tokens(model_info.tokens.cache_read),
                                secondary_text_style,
                            ),
                            Span::styled("/", subtle_text_style),
                            Span::styled(
                                format_tokens(model_info.tokens.cache_write),
                                secondary_text_style,
                            ),
                        ]));
                    } else {
                        let secondary_text_style = app.theme.secondary_text_style();
                        let subtle_text_style = app.theme.subtle_text_style();
                        lines.push(Line::from(vec![
                            Span::styled("    In: ", subtle_text_style),
                            Span::styled(
                                format_tokens(model_info.tokens.input),
                                secondary_text_style,
                            ),
                            Span::styled(
                                format!(" {} Out: ", app.glyphs.compact_separator),
                                subtle_text_style,
                            ),
                            Span::styled(
                                format_tokens(model_info.tokens.output),
                                secondary_text_style,
                            ),
                            Span::styled(
                                format!(" {} CR: ", app.glyphs.compact_separator),
                                subtle_text_style,
                            ),
                            Span::styled(
                                format_tokens(model_info.tokens.cache_read),
                                secondary_text_style,
                            ),
                            Span::styled(
                                format!(" {} CW: ", app.glyphs.compact_separator),
                                subtle_text_style,
                            ),
                            Span::styled(
                                format_tokens(model_info.tokens.cache_write),
                                secondary_text_style,
                            ),
                        ]));
                    }
                }
            }
        }
    } else {
        lines.push(Line::from(Span::styled(
            tr(lang, MessageKey::EmptyNoBreakdownAvailable),
            Style::default().fg(app.theme.muted),
        )));
    }

    let visible_height = inner.height.max(1) as usize;
    app.max_visible_items = visible_height;
    app.stats_breakdown_total_lines = lines.len();

    if lines.is_empty() {
        app.selected_index = 0;
        app.scroll_offset = 0;
    } else {
        app.selected_index = app.selected_index.min(lines.len() - 1);
        let max_scroll = lines.len().saturating_sub(visible_height);
        app.scroll_offset = app.scroll_offset.min(max_scroll);
    }

    let paragraph = Paragraph::new(lines).scroll((app.scroll_offset as u16, 0));
    frame.render_widget(paragraph, inner);

    if app.stats_breakdown_total_lines > visible_height {
        let scrollbar = app.glyphs.scrollbar();

        let mut scrollbar_state = viewport_scrollbar_state(
            app.stats_breakdown_total_lines,
            app.scroll_offset,
            visible_height,
        );

        let scrollbar_area = area.inner(Margin {
            horizontal: 0,
            vertical: 1,
        });
        frame.render_stateful_widget(scrollbar, scrollbar_area, &mut scrollbar_state);
        app.click_areas
            .extend(click_areas::scrollbar(scrollbar_area));
    }
}

fn truncate_model_name(s: &str, max_chars: usize, marker: &str) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let char_count = s.chars().count();
    if char_count <= max_chars {
        s.to_string()
    } else if max_chars == 1 {
        marker.to_string()
    } else {
        let head: String = s.chars().take(max_chars - 1).collect();
        format!("{head}{marker}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::TuiConfig;
    use crate::tui::data::{DailyUsage, TokenBreakdown};
    use chrono::NaiveDate;
    use ratatui::{backend::TestBackend, Terminal};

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

    #[test]
    fn graph_controls_share_space_and_keep_the_graph_background() {
        use crate::tui::themes::{TerminalColorMode, Theme, ThemeName};
        let mut app = make_app();
        app.theme =
            Theme::from_name_with_color_mode_light(ThemeName::Blue, TerminalColorMode::FullColor);
        app.settings.tui_language = TuiLanguage::ZhCn;
        app.stats.selection.borrow_mut().metric = GraphMetric::CacheHitRate;
        for width in [120, 43, 32, 16, 7, 3, 1] {
            if width == 32 {
                app.stats
                    .selection
                    .borrow_mut()
                    .filters
                    .models
                    .insert("a-very-long-model-name-with-中文".into());
            }
            app.clear_click_areas();
            let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    frame.render_widget(Block::default().bg(app.theme.background), area);
                    render_controls(frame, &mut app, area);
                })
                .unwrap();
            let cells = terminal.backend().buffer().content();
            let text: String = cells.iter().map(|cell| cell.symbol()).collect();
            assert!(!text.contains('%'));
            // Ratatui resets the continuation cell of each wide glyph.
            assert!(cells
                .iter()
                .filter(|cell| cell.symbol() != " ")
                .all(|cell| cell.bg == app.theme.background));
            assert_eq!(app.click_areas.len(), usize::min(width as usize, 3));
            for click in &app.click_areas {
                assert!(
                    matches!(click.action, ClickAction::StatsPicker {anchor, ..} if anchor == click.rect)
                );
                assert_eq!(cells[click.rect.x as usize].fg, app.theme.accent);
                assert_eq!(
                    cells[click.rect.right() as usize - 1].symbol(),
                    app.glyphs.scrollbar_down
                );
            }
            if width >= 7 {
                let gaps: Vec<_> = app
                    .click_areas
                    .windows(2)
                    .map(|pair| pair[1].rect.x - pair[0].rect.right())
                    .collect();
                assert!(
                    gaps[0].abs_diff(gaps[1]) <= 1 && gaps.iter().all(|g| *g >= 2),
                    "{width} {text:?}"
                );
            }
            if width == 120 {
                assert!(app.click_areas[0].rect.x > 0);
                assert_eq!(
                    app.click_areas[0].rect.width as usize,
                    display_width("缓存命中率") + 2
                );
            }
        }
    }

    #[test]
    fn short_selected_day_layout_shows_period_and_day_cache_rates() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut app = make_app();
        app.current_tab = crate::tui::app::Tab::Stats;
        app.stats.selection.borrow_mut().metric = GraphMetric::CacheHitRate;
        let date = NaiveDate::from_ymd_opt(2026, 5, 29).unwrap();
        app.data.stats_window = StatsWindow { end: date };
        app.data.daily = [(date.pred_opt().unwrap(), 100, 0), (date, 0, 100)]
            .into_iter()
            .map(|(date, input, cache_read)| DailyUsage {
                date,
                tokens: TokenBreakdown {
                    input,
                    cache_read,
                    ..Default::default()
                },
                cost: 0.0,
                source_breakdown: Default::default(),
                message_count: 1,
                turn_count: 0,
            })
            .collect();
        app.data.graph = Some(crate::tui::data::GraphData {
            weeks: vec![app
                .data
                .daily
                .iter()
                .map(|day| {
                    Some(ContributionDay {
                        date: day.date,
                        tokens: day.tokens.total(),
                        cost: day.cost,
                        intensity: 1.0,
                    })
                })
                .collect()],
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
            terminal
                .draw(|frame| crate::tui::ui::render(frame, app))
                .unwrap();
        };
        draw(&mut terminal, &mut app);
        let target = app
            .click_areas
            .iter()
            .find(|area| matches!(area.action, ClickAction::GraphCell { week: 0, day: 1 }))
            .unwrap()
            .rect;
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: target.x,
            row: target.y,
            modifiers: KeyModifiers::NONE,
        });
        draw(&mut terminal, &mut app);
        let body: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(body.contains("Period cache hit rate 50.00%"), "{body}");
        assert!(body.contains("Cache hit rate 100.00%"), "{body}");
    }

    #[test]
    fn saturated_daily_tokens_render_without_overflowing_total() {
        let mut app = make_app();
        let today = app.data.stats_window.end;
        app.data.daily = (0..3)
            .map(|n| DailyUsage {
                date: today - chrono::Duration::days(n),
                tokens: TokenBreakdown {
                    input: u64::MAX,
                    ..Default::default()
                },
                cost: 0.0,
                source_breakdown: Default::default(),
                message_count: 1,
                turn_count: 0,
            })
            .collect();
        let scope = app.stats.scope(&app.data);
        assert_eq!(scope.tokens.total(), u64::MAX);
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render_stats_panel(frame, &app, Rect::new(0, 0, 80, 20), &scope))
            .unwrap();

        let body = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect::<String>();
        assert!(!body.trim().is_empty());
        assert!(body.contains("Peak hour: N/A"), "{body}");
    }

    #[test]
    fn stats_panel_shows_peak_hour() {
        use crate::tui::data::{HourlyUsage, TokenBreakdown};
        use std::collections::{BTreeMap, BTreeSet};

        let mut app = make_app();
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
        app.data.stats_window = StatsWindow { end: date };
        app.data.hourly = vec![hour(21, 40), hour(14, 500), hour(9, 10)];

        let scope = app.stats.scope(&app.data);
        let backend = TestBackend::new(100, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render_stats_panel(frame, &app, Rect::new(0, 0, 100, 16), &scope))
            .unwrap();

        let body = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect::<String>();
        assert!(body.contains("Peak hour: 14:00"), "{body}");
    }

    #[test]
    fn format_localized_date_supports_all_languages() {
        let date = NaiveDate::from_ymd_opt(2026, 9, 24).unwrap(); // Thursday
        assert_eq!(
            format_localized_date(date, TuiLanguage::En),
            "Thu, Sep 24, 2026"
        );
        assert_eq!(
            format_localized_date(date, TuiLanguage::Ko),
            "2026년 9월 24일 (목)"
        );
        assert_eq!(
            format_localized_date(date, TuiLanguage::Ja),
            "2026年9月24日 (木)"
        );
        assert_eq!(
            format_localized_date(date, TuiLanguage::ZhCn),
            "2026年9月24日 周四"
        );
        assert_eq!(
            format_localized_date(date, TuiLanguage::Fr),
            "jeu. 24 sept. 2026"
        );
    }

    #[test]
    fn day_and_month_labels_have_twelve_and_seven_items() {
        for lang in [
            TuiLanguage::En,
            TuiLanguage::Ko,
            TuiLanguage::Ja,
            TuiLanguage::ZhCn,
            TuiLanguage::Fr,
        ] {
            assert_eq!(day_labels(lang).len(), 7);
            assert_eq!(month_labels(lang).len(), 12);
        }
    }
}
