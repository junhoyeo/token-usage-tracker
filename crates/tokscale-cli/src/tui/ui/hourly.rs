use chrono::{Local, NaiveDate, Timelike};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};

use tokscale_core::GroupBy;

use super::click_areas;
use super::hourly_profile;
use super::widgets::{
    display_width, format_cost, format_cost_per_million, format_tokens, period_source_header,
    prefix_to_width, total_tokens_cell, truncate_to_width, viewport_scrollbar_state,
};
use crate::tui::app::{App, ClickAction, HourlyRow, HourlyViewMode, SortDirection, SortField};
use crate::tui::i18n::{tr, MessageKey, TuiLanguage};
use crate::tui::settings::CacheMetric;

/// The Hourly table's header labels for a layout, in display order.
///
/// A function rather than an inline `vec!` so
/// `every_language_renders_its_full_header_once_the_layout_fits` asserts against
/// the labels the renderer actually writes. A test that restates the label set
/// passes while the renderer uses a different one, which is how the Korean
/// `메시지` clip in `sessions.rs` survived a header test that already existed.
fn header_labels(
    lang: TuiLanguage,
    cache_metric: CacheMetric,
    group_by: &GroupBy,
    is_narrow: bool,
    is_very_narrow: bool,
    has_turn_data: bool,
) -> Vec<&'static str> {
    if is_very_narrow {
        return vec![tr(lang, MessageKey::ColHour), tr(lang, MessageKey::ColCost)];
    }

    let mut labels = vec![
        tr(lang, MessageKey::ColHour),
        period_source_header(lang, group_by),
    ];
    if has_turn_data {
        labels.push(tr(lang, MessageKey::ColTurn));
    }
    labels.push(tr(lang, MessageKey::ColMessages));
    if is_narrow {
        labels.extend([
            tr(lang, MessageKey::ColTokens),
            tr(lang, MessageKey::ColCost),
        ]);
        return labels;
    }
    labels.extend([
        tr(lang, MessageKey::ColInput),
        tr(lang, MessageKey::ColOutput),
        tr(lang, MessageKey::ColCacheRead),
        tr(lang, MessageKey::ColCacheWrite),
        cache_metric.label(lang),
        tr(lang, MessageKey::ColTotal),
        tr(lang, MessageKey::ColCost),
        tr(lang, MessageKey::ColCostPer1M),
    ]);
    labels
}

/// The Hourly table's column widths, index-aligned with [`header_labels`].
///
/// A function rather than an inline `vec!` so
/// `no_header_overflows_its_budget_in_any_language` checks the widths the
/// renderer actually lays out with, not a copy of them. The narrow layouts are
/// percentage-based and have no declared budget; the wide ones are `Length`, so
/// a header longer than its `Length` is a clip the arithmetic can name.
fn header_widths(is_narrow: bool, is_very_narrow: bool, has_turn_data: bool) -> Vec<Constraint> {
    if is_very_narrow {
        return vec![Constraint::Percentage(60), Constraint::Percentage(40)];
    }
    if is_narrow {
        return if has_turn_data {
            vec![
                Constraint::Percentage(25),
                Constraint::Percentage(20),
                Constraint::Percentage(12),
                Constraint::Percentage(13),
                Constraint::Percentage(15),
                Constraint::Percentage(15),
            ]
        } else {
            vec![
                Constraint::Percentage(30),
                Constraint::Percentage(25),
                Constraint::Percentage(15),
                Constraint::Percentage(15),
                Constraint::Percentage(15),
            ]
        };
    }
    let mut widths = vec![Constraint::Length(7), Constraint::Length(14)];
    if has_turn_data {
        widths.push(Constraint::Length(6));
    }
    widths.extend([
        Constraint::Length(6),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(8),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
    ]);
    widths
}

fn source_label<'a>(source: &'a str, group_by: &GroupBy) -> &'a str {
    if *group_by == GroupBy::MachineModel {
        return source;
    }
    match source {
        "antigravity" => "AGY",
        "antigravity-cli" => "AGY-cli",
        "antigravity-extension" => "AGY-ext",
        _ => source,
    }
}

fn fit_sources<'a>(sources: impl Iterator<Item = &'a str>, width: usize) -> String {
    let labels: Vec<_> = sources.collect();
    let full = labels.join(", ");
    if display_width(&full) <= width {
        return full;
    }
    if labels.len() == 1 {
        return truncate_to_width(labels[0], width);
    }

    // Keep the largest fitting prefix of complete names and reserve the suffix
    // for all remaining sources, including the separator width.
    for shown in (1..labels.len()).rev() {
        let prefix = labels[..shown].join(", ");
        let suffix = format!("...+{}", labels.len() - shown);
        if display_width(&prefix) + suffix.len() <= width {
            return prefix + &suffix;
        }
    }

    let suffix = format!("...+{}", labels.len() - 1);
    let first = prefix_to_width(labels[0], width.saturating_sub(suffix.len()));
    if !first.is_empty() {
        return format!("{first}{suffix}");
    }
    let hidden = format!("+{}", labels.len());
    if hidden.len() <= width {
        hidden
    } else {
        ".".repeat(width)
    }
}

pub fn render(frame: &mut Frame, app: &mut App, area: Rect) {
    match app.hourly_view_mode {
        HourlyViewMode::Table => render_table(frame, app, area),
        HourlyViewMode::Profile => hourly_profile::render(frame, app, area),
    }
}

/// Return the first row that does not fit, using the same separator rules as
/// the table renderer. The final separator may be dropped to show a data row.
fn visible_end(rows: &[HourlyRow<'_>], start: usize, height: usize) -> usize {
    let mut lines = 0;
    let mut previous_date = None;
    let mut end = start;
    while end < rows.len() && lines < height {
        let date = rows[end].hour.datetime.date();
        if previous_date != Some(date) && lines + 1 < height {
            lines += 1;
        }
        previous_date = Some(date);
        lines += 1;
        end += 1;
    }
    end
}

/// Sorting (or resizing) can change the number of date separators in the
/// window. Keep the selection visible, and backfill a short final page.
fn window_start(rows: &[HourlyRow<'_>], start: usize, selected: usize, height: usize) -> usize {
    if height == 0 || rows.is_empty() {
        return 0;
    }
    let selected = selected.min(rows.len() - 1);
    let mut start = start.min(selected).max(selected.saturating_sub(height - 1));
    // When an expanded parent is highlighted, keep its first source in view
    // too, as long as the parent and its date separator still fit.
    let first_child = rows[selected].source.is_none()
        && rows
            .get(selected + 1)
            .is_some_and(|row| row.source.is_some());
    let last_to_show = selected + usize::from(first_child);
    while start < selected && visible_end(rows, start, height) <= last_to_show {
        start += 1;
    }
    if visible_end(rows, start, height) == rows.len() {
        while start > 0 && visible_end(rows, start - 1, height) == rows.len() {
            start -= 1;
        }
    }
    start
}

fn render_table(frame: &mut Frame, app: &mut App, area: Rect) {
    let lang = app.settings.tui_language;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(app.glyphs.border)
        .border_style(Style::default().fg(app.theme.border))
        .title(Span::styled(
            tr(lang, MessageKey::TitleHourlyUsage),
            Style::default()
                .fg(app.theme.accent)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(app.theme.background));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible_height = inner.height.saturating_sub(1) as usize;
    // NB: unlike the other tabs we do NOT seed max_visible_items with
    // visible_height here. Separators make the effective page smaller than the
    // raw height, so the real page size is set at the end of the render loop
    // (data rows actually shown). Clamping with visible_height up front would
    // over-restrict scroll and make the last rows unreachable. Normalize the
    // starting row using the actual line budget before rendering the table.

    let hourly = app.get_hourly_rows();
    if hourly.is_empty() {
        let empty_msg = Paragraph::new(tr(lang, MessageKey::EmptyNoHourlyData))
            .style(Style::default().fg(app.theme.muted))
            .alignment(Alignment::Center);
        frame.render_widget(empty_msg, inner);
        return;
    }

    let is_narrow = app.is_narrow();
    let is_very_narrow = app.is_very_narrow();
    let has_turn_data = app.data.hourly.iter().any(|h| h.turn_count > 0);
    let sort_field = app.sort_field;
    let sort_direction = app.sort_direction;
    let selected_index = app.selected_index.min(hourly.len() - 1);
    let scroll_offset = window_start(&hourly, app.scroll_offset, selected_index, visible_height);
    let theme_accent = app.theme.accent;
    let selection_style = app.theme.selection_style();
    let metric_input_style = app.theme.metric_input_style();
    let metric_output_style = app.theme.metric_output_style();
    let metric_cache_read_style = app.theme.metric_cache_read_style();
    let metric_cache_write_style = app.theme.metric_cache_write_style();
    let current_row_style = app.theme.current_row_style();
    let striped_row_style = app.theme.striped_row_style();
    let now = Local::now().naive_local();
    let current_hour = now.date().and_hms_opt(now.hour(), 0, 0).unwrap_or(now);

    let lang = app.settings.tui_language;
    let group_by = app.group_by.borrow().clone();
    let header_cells = header_labels(
        lang,
        app.settings.cache_metric,
        &group_by,
        is_narrow,
        is_very_narrow,
        has_turn_data,
    );
    let mut widths = header_widths(is_narrow, is_very_narrow, has_turn_data);
    if !is_narrow {
        let spacing = widths.len().saturating_sub(1) as u16;
        let base = widths
            .iter()
            .filter_map(|constraint| match constraint {
                Constraint::Length(width) => Some(*width),
                _ => None,
            })
            .sum::<u16>()
            + spacing;
        widths[1] = Constraint::Length(14 + inner.width.saturating_sub(base).min(10));
    }
    let columns = Layout::horizontal(widths.iter().copied())
        .spacing(1)
        .split(inner);
    let source_column = usize::from(columns[usize::from(!is_very_narrow)].width);
    let cache_width =
        app.settings
            .cache_metric
            .table_column_width(lang, &header_cells, &widths, inner.width);

    let sort_indicator = |field: SortField| -> &'static str {
        if sort_field == field {
            match sort_direction {
                SortDirection::Ascending => app.glyphs.sort_up,
                SortDirection::Descending => app.glyphs.sort_down,
            }
        } else {
            ""
        }
    };

    let sort_column = |i: usize| match (i, is_narrow, is_very_narrow) {
        (0, _, _) => Some(SortField::Date),
        (9, false, false) if has_turn_data => Some(SortField::Tokens),
        (8, false, false) if !has_turn_data => Some(SortField::Tokens),
        (4, true, false) if has_turn_data => Some(SortField::Tokens),
        (3, true, false) if !has_turn_data => Some(SortField::Tokens),
        (10, false, false) if has_turn_data => Some(SortField::Cost),
        (9, false, false) if !has_turn_data => Some(SortField::Cost),
        (5, true, false) if has_turn_data => Some(SortField::Cost),
        (4, true, false) if !has_turn_data => Some(SortField::Cost),
        (1, _, true) => Some(SortField::Cost),
        _ => None,
    };
    let header = Row::new(
        header_cells
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let indicator = sort_column(i).map_or("", sort_indicator);
                Cell::from(format!("{}{}", h, indicator))
            })
            .collect::<Vec<_>>(),
    )
    .style(
        Style::default()
            .fg(theme_accent)
            .add_modifier(Modifier::BOLD),
    )
    .height(1);

    // Day-boundary separators factor the date out of every data row: rows show
    // only the hour bucket ("%H:00"), and a muted separator row carrying the
    // "%m/%d" date is emitted at the top of the window and at each day change.
    // This keeps the time column ~5 wide instead of repeating "2026-05-29 " on
    // every line (which ratatui was compressing down to "2026-0").
    //
    // Separators consume vertical space and ratatui clips rows that overflow
    // the area (`get_row_bounds`), so we budget by *rendered lines* (data rows
    // + separators) rather than slicing a fixed data-row count, then report the
    // actual data rows shown via `max_visible_items` so paging/scroll stay in
    // sync.
    let hourly_len = hourly.len();
    let start = scroll_offset.min(hourly_len);
    if start >= hourly_len {
        return;
    }

    let sep_style = Style::default()
        .fg(theme_accent)
        .add_modifier(Modifier::BOLD);
    let sep_style = if app.theme.uses_terminal_background() {
        sep_style
    } else {
        sep_style.bg(Color::Rgb(24, 28, 36))
    };

    // Turn count → display string ("—" when the hour has no turn data).
    let turn_cell = |count: u32| -> String {
        if count > 0 {
            count.to_string()
        } else {
            app.glyphs.missing.to_string()
        }
    };

    let mut rows: Vec<Row> = Vec::with_capacity(visible_height + 1);
    let mut click_rows = Vec::new();
    let mut lines_used = 0usize;
    let mut prev_date: Option<NaiveDate> = None;
    let mut data_idx = start;

    while data_idx < hourly_len && lines_used < visible_height {
        let row = &hourly[data_idx];
        let hour = row.hour;
        let row_date = hour.datetime.date();

        // Separator at the window top (prev_date == None) and at each day
        // change. When only one line remains it cannot share the line budget
        // with its data row, so we DROP THE SEPARATOR but still render the data
        // row. This keeps the selected row visible even when it is the first
        // row of a new day in a one-line viewport: skipping the data row here
        // (the old behaviour) made the highlight disappear because
        // `max_visible_items` is driven by data rows actually rendered, so the
        // nav/scroll clamp would not advance the window to reveal it.
        if prev_date != Some(row_date) && lines_used + 1 < visible_height {
            rows.push(
                Row::new(vec![
                    Cell::from(row_date.format("%m/%d").to_string()).style(sep_style)
                ])
                .height(1),
            );
            lines_used += 1;
        }
        prev_date = Some(row_date);

        let idx = data_idx;
        let is_selected = idx == selected_index;
        let is_striped = idx % 2 == 1;
        let is_current = hour.datetime == current_hour;

        let (tokens, cost, messages, turns) = row.source.map_or(
            (&hour.tokens, hour.cost, hour.message_count, hour.turn_count),
            |(_, usage)| {
                (
                    &usage.tokens,
                    usage.cost,
                    usage.message_count,
                    usage.turn_count,
                )
            },
        );
        let clients = if let Some((source, _)) = row.source {
            truncate_to_width(source_label(source, &group_by), source_column)
        } else if is_very_narrow {
            String::new()
        } else {
            // The BTreeSet keeps the original canonical-ID sort order.
            fit_sources(
                hour.clients
                    .iter()
                    .map(|source| source_label(source, &group_by)),
                source_column,
            )
        };
        let time_str = if row.source.is_some() {
            if is_very_narrow {
                clients.clone()
            } else {
                "  >".to_string()
            }
        } else {
            let time = hour.datetime.format("%H:00");
            if hour.source_breakdown.is_empty() {
                time.to_string()
            } else {
                let marker = if app.expanded_hour == Some(hour.datetime) {
                    app.glyphs.scrollbar_down
                } else {
                    ">"
                };
                if columns[0].width >= 7 {
                    format!("{marker} {time}")
                } else {
                    format!("{marker}{time}")
                }
            }
        };
        let time_style = if is_current {
            app.theme.hint_key_style().add_modifier(Modifier::BOLD)
        } else if !is_narrow && !is_very_narrow {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };

        let cells: Vec<Cell> = if is_very_narrow {
            vec![
                Cell::from(time_str).style(time_style),
                Cell::from(format_cost(cost)).style(Style::default().fg(Color::Green)),
            ]
        } else if is_narrow {
            let mut cells = vec![Cell::from(time_str).style(time_style), Cell::from(clients)];
            if has_turn_data {
                cells.push(Cell::from(turn_cell(turns)));
            }
            cells.extend([
                Cell::from(messages.to_string()),
                total_tokens_cell(tokens.total(), &app.theme),
                Cell::from(format_cost(cost)).style(Style::default().fg(Color::Green)),
            ]);
            cells
        } else {
            let mut cells = vec![Cell::from(time_str).style(time_style), Cell::from(clients)];
            if has_turn_data {
                cells.push(Cell::from(turn_cell(turns)));
            }
            cells.extend([
                Cell::from(messages.to_string()),
                Cell::from(format_tokens(tokens.input)).style(metric_input_style),
                Cell::from(format_tokens(tokens.output)).style(metric_output_style),
                Cell::from(format_tokens(tokens.cache_read)).style(metric_cache_read_style),
                Cell::from(format_tokens(tokens.cache_write)).style(metric_cache_write_style),
                Cell::from(app.settings.cache_metric.format_for_width(
                    tokens,
                    app.glyphs,
                    cache_width,
                ))
                .style(app.theme.count_style()),
                total_tokens_cell(tokens.total(), &app.theme),
                Cell::from(format_cost(cost)).style(Style::default().fg(Color::Green)),
                Cell::from(format_cost_per_million(cost, tokens.total(), app.glyphs))
                    .style(Style::default().fg(Color::Rgb(150, 200, 150))),
            ]);
            cells
        };

        let row_style = if is_selected {
            selection_style
        } else if is_current {
            current_row_style
        } else if is_striped {
            striped_row_style
        } else {
            Style::default()
        };

        click_rows.push((
            Rect::new(inner.x, inner.y + 1 + lines_used as u16, inner.width, 1),
            row.key(),
        ));
        rows.push(Row::new(cells).style(row_style).height(1));
        lines_used += 1;
        data_idx += 1;
    }

    // Effective data rows shown (separators excluded) drives paging & scroll on
    // the next frame. `hourly` is no longer borrowed past this point, so the
    // mutable field write is sound.
    let data_rows_shown = data_idx - start;
    app.selected_index = selected_index;
    app.scroll_offset = scroll_offset;
    app.set_max_visible_items(data_rows_shown.max(1));
    for (rect, row) in click_rows {
        app.add_click_area(rect, ClickAction::HourlyRow(row));
    }

    let table = Table::new(rows, widths.iter().copied())
        .header(header)
        .row_highlight_style(selection_style);

    frame.render_widget(table, inner);
    app.click_areas
        .extend(click_areas::sort_headers(inner, &widths, sort_column));

    if start > 0 || data_idx < hourly_len {
        let scrollbar = app.glyphs.scrollbar();

        let mut scrollbar_state =
            viewport_scrollbar_state(hourly_len, scroll_offset, data_rows_shown);

        let scrollbar_area = area.inner(Margin {
            horizontal: 0,
            vertical: 1,
        });
        frame.render_stateful_widget(scrollbar, scrollbar_area, &mut scrollbar_state);
        app.click_areas
            .extend(click_areas::scrollbar(scrollbar_area));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{Tab, TuiConfig};
    use crate::tui::data::{HourlyUsage, TokenBreakdown};
    use crate::tui::ui::header_budget::{
        assert_header_layout_fits, assert_headers_render_in_full, fixed_layout_width,
    };
    use chrono::NaiveDate;
    use ratatui::{backend::TestBackend, Terminal};
    use std::collections::{BTreeMap, BTreeSet};

    /// A grouping whose Source column lists clients, and the one that lists
    /// machines instead.
    const GROUPINGS: [GroupBy; 2] = [GroupBy::ClientModel, GroupBy::MachineModel];

    fn hour(date: NaiveDate, h: u32) -> HourlyUsage {
        let mut clients = BTreeSet::new();
        clients.insert("claude".to_string());
        HourlyUsage {
            datetime: date.and_hms_opt(h, 0, 0).unwrap(),
            tokens: TokenBreakdown::default(),
            cost: 1.0,
            clients,
            models: BTreeMap::new(),
            client_model_tokens: BTreeMap::new(),
            source_breakdown: BTreeMap::new(),
            message_count: 5,
            turn_count: 2,
        }
    }

    /// App with two days of hourly data (3 hours on 05-29, 2 on 05-28),
    /// sorted newest-first like the live default.
    fn make_app(width: u16) -> App {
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
        app.settings.tui_language = crate::tui::i18n::TuiLanguage::En;
        app.terminal_width = width;
        app.current_tab = Tab::Hourly;
        app.sort_field = SortField::Date;
        app.sort_direction = SortDirection::Descending;
        let d1 = NaiveDate::from_ymd_opt(2026, 5, 29).unwrap();
        let d0 = NaiveDate::from_ymd_opt(2026, 5, 28).unwrap();
        app.data.hourly = vec![
            hour(d1, 14),
            hour(d1, 13),
            hour(d1, 12),
            hour(d0, 23),
            hour(d0, 22),
        ];
        app
    }

    fn render_lines(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, app, Rect::new(0, 0, width, height)))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| {
                row.iter()
                    .map(|c| c.symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn source_labels_reserve_the_hidden_count_and_keep_original_order() {
        let fit = |names: &[&str], width| fit_sources(names.iter().copied(), width);
        assert_eq!(fit(&["AGY-cli", "codex", "pi"], 18), "AGY-cli, codex, pi");
        assert_eq!(
            fit(&["AGY-cli", "codex", "claude code"], 19),
            "AGY-cli, codex...+1"
        );
        assert_eq!(fit(&["AGY-cli", "codex", "pi"], 14), "AGY-cli...+2");
        assert_eq!(fit(&["deepseek-harness"], 14), "deepseek-ha...");
        assert_eq!(fit(&["同一台测试用主机", "codex"], 10), "同一...+1");
        assert_eq!(fit(&["AGY-cli", "codex"], 3), "+2");

        let mut app = make_app(200);
        app.data.hourly[0].clients = BTreeSet::from([
            "pi".to_string(),
            "codex".to_string(),
            "antigravity-cli".to_string(),
        ]);
        assert!(render_lines(&mut app, 200, 12)
            .join("\n")
            .contains("AGY-cli, codex, pi"));
        app.terminal_width = 80;
        let compact = render_lines(&mut app, 80, 12).join("\n");
        assert!(compact.contains("+3"), "{compact}");
        app.terminal_width = 79;
        let narrow = render_lines(&mut app, 79, 12).join("\n");
        assert!(narrow.contains("AGY-cli...+2"), "{narrow}");
    }

    #[test]
    fn hourly_rows_expand_by_mouse_or_keyboard_and_restore_after_tab_switch() {
        use crate::tui::data::{HourlySourceUsage, UsageData};
        use crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };

        let mut app = make_app(140);
        app.data.hourly.truncate(2);
        for hour in &mut app.data.hourly {
            hour.clients = BTreeSet::from(["codex".to_string(), "antigravity-cli".to_string()]);
            hour.source_breakdown = BTreeMap::from([
                (
                    "antigravity-cli".to_string(),
                    HourlySourceUsage {
                        tokens: TokenBreakdown {
                            input: 111,
                            ..TokenBreakdown::default()
                        },
                        cost: 0.12,
                        ..HourlySourceUsage::default()
                    },
                ),
                (
                    "codex".to_string(),
                    HourlySourceUsage {
                        tokens: TokenBreakdown {
                            input: 789,
                            ..TokenBreakdown::default()
                        },
                        cost: 0.34,
                        ..HourlySourceUsage::default()
                    },
                ),
            ]);
        }
        let first_hour = app.data.hourly[0].datetime;
        let second_hour = app.data.hourly[1].datetime;
        let draw = |app: &mut App| {
            app.clear_click_areas();
            render_lines(app, 140, 14).join("\n")
        };
        let click = |app: &mut App, index| {
            let rect = app
                .click_areas
                .iter()
                .filter(|area| matches!(area.action, ClickAction::HourlyRow(_)))
                .nth(index)
                .unwrap()
                .rect;
            app.handle_mouse_event(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x + 1,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            });
        };
        let key = |app: &mut App, code| {
            app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
        };

        draw(&mut app);
        click(&mut app, 1);
        assert_eq!(app.selected_index, 1);
        assert_eq!(app.expanded_hour, None);
        click(&mut app, 1);
        assert_eq!(app.expanded_hour, Some(second_hour));
        let expanded = draw(&mut app);
        assert!(expanded.contains("789"), "{expanded}");
        assert!(expanded.contains("0.34"), "{expanded}");

        click(&mut app, 0);
        assert_eq!(app.expanded_hour, Some(second_hour));
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.expanded_hour, Some(first_hour));
        assert_eq!(app.selected_index, 0);

        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Left);
        assert_eq!(app.current_tab, Tab::Hourly);
        assert_eq!(app.expanded_hour, Some(first_hour));
        assert_eq!(
            app.get_hourly_rows()[app.selected_index].hour.datetime,
            first_hour
        );
        key(&mut app, KeyCode::Char('d'));
        assert_eq!(
            app.get_hourly_rows()[app.selected_index].hour.datetime,
            first_hour
        );

        let remaining = app.data.hourly[1].clone();
        app.update_data(UsageData {
            hourly: vec![remaining],
            ..UsageData::default()
        });
        assert_eq!(app.expanded_hour, None);
    }

    #[test]
    fn cache_percentage_keeps_its_suffix_when_the_table_shrinks() {
        let mut app = make_app(200);
        app.settings.cache_metric = CacheMetric::HitRate;
        app.data.hourly.truncate(1);
        let hour = &mut app.data.hourly[0];
        hour.turn_count = 0;
        hour.tokens.cache_read = 50;

        for (width, expected) in [(200, "100.00%"), (85, "100.0%"), (80, "100.0%")] {
            app.terminal_width = width;
            let body = render_lines(&mut app, width, 10).join("\n");
            assert!(body.contains(expected), "{width} columns\n{body}");
        }
    }

    #[test]
    fn scrollbar_accounts_for_day_separators() {
        let mut app = make_app(120);
        let up = app.glyphs.scrollbar_up;
        let top = render_lines(&mut app, 120, 8);
        assert!(top[1].ends_with(up));
        assert!(!top.join("\n").contains("22:00"));
        app.scroll_offset = 2;
        app.selected_index = 4;
        let bottom = render_lines(&mut app, 120, 8);
        assert!(bottom[1].ends_with(up));
        assert!(bottom.join("\n").contains("22:00"));
        app.scroll_offset = 0;
        assert!(!render_lines(&mut app, 120, 12)[1].ends_with(up));
    }

    #[test]
    fn compact_time_with_day_separators() {
        let mut app = make_app(120);
        let body = render_lines(&mut app, 120, 20).join("\n");

        // Hour buckets are compact "%H:00", not the old per-row timestamp.
        assert!(body.contains("14:00"), "expected HH:00 bucket\n{body}");
        assert!(
            !body.contains("2026-05-29 14"),
            "the full date must not repeat on every row\n{body}"
        );
        // The date lives on muted day-boundary separator rows as "%m/%d".
        assert!(body.contains("05/29"), "expected 05/29 separator\n{body}");
        assert!(body.contains("05/28"), "expected 05/28 separator\n{body}");
    }

    #[test]
    fn selected_row_visible_in_single_line_viewport() {
        // Regression guard for the day-boundary separator bug both cubic and
        // Codex flagged: when the selected row is the FIRST row of a new day and
        // the viewport has room for only one line, the separator and the data
        // row cannot share the budget. The fix drops the separator but still
        // renders the data row, so the selected row never disappears. The old
        // `break` form skipped the data row, leaving the highlight invisible
        // until another keypress (max_visible_items is driven by data rows
        // actually rendered, so the nav/scroll clamp would not advance).
        //
        // Data is newest-first: index 3 == 05/28 23:00 is the first row of the
        // older day (it needs a separator). Pin the window to it.
        let mut app = make_app(120);
        app.scroll_offset = 3;
        app.selected_index = 3;

        // height 4 → inner height 2 → visible_height = 2 - 1 = 1 (single line):
        // the separator and the data row cannot both fit on the one line left.
        let body = render_lines(&mut app, 120, 4).join("\n");

        // The old `break` form bailed here and rendered nothing, so the selected
        // hour was invisible until another keypress. The fix drops the separator
        // but still renders the data row.
        assert!(
            body.contains("23:00"),
            "selected row (05/28 23:00) must stay visible in a one-line viewport\n{body}"
        );
    }

    #[test]
    fn expanding_the_last_visible_hour_shows_its_first_source_across_a_day_boundary() {
        use crate::tui::data::HourlySourceUsage;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = make_app(120);
        app.data.hourly.remove(2); // Two hours on each side of the date boundary.
        let parent = &mut app.data.hourly[2];
        parent.source_breakdown.insert(
            "claude".to_string(),
            HourlySourceUsage {
                cost: parent.cost,
                ..HourlySourceUsage::default()
            },
        );
        let date = parent.datetime;
        let key = |app: &mut App, key| {
            app.handle_key_event(KeyEvent::new(key, KeyModifiers::NONE));
        };
        render_lines(&mut app, 120, 7);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.selected_index, 2);
        key(&mut app, KeyCode::Enter);
        let lines = render_lines(&mut app, 120, 7);
        assert_eq!(app.expanded_hour, Some(date));
        assert_eq!(app.selected_index, 2);
        assert!(lines.iter().any(|line| line.contains("23:00")));
        assert!(lines
            .iter()
            .any(|line| line.contains("  >") && line.contains("claude")));

        // Only one data row fits here, so keep the selected parent visible.
        assert!(render_lines(&mut app, 120, 4)
            .iter()
            .any(|line| line.contains("23:00")));
    }

    #[test]
    fn reversing_hourly_sort_keeps_selection_and_fills_the_last_page() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = make_app(120);
        let selected_hour = app.data.hourly[0].datetime;
        render_lines(&mut app, 120, 20);
        assert_eq!(app.max_visible_items, 5);

        app.handle_key_event(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        let body = render_lines(&mut app, 120, 20).join("\n");
        assert_eq!(app.selected_index, 4);
        assert_eq!(app.scroll_offset, 0);
        assert_eq!(app.max_visible_items, 5);
        assert_eq!(
            app.get_hourly_rows()[app.selected_index].hour.datetime,
            selected_hour
        );
        for hour in ["22:00", "23:00", "12:00", "13:00", "14:00"] {
            assert!(body.contains(hour), "{body}");
        }

        // The selected last row must also remain visible in a shorter window.
        let body = render_lines(&mut app, 120, 6).join("\n");
        assert!(body.contains("14:00"), "{body}");
        assert!(app.max_visible_items > 1, "{body}");
    }

    #[test]
    fn window_never_overflows_height_and_reports_data_rows() {
        let mut app = make_app(120);
        // Tight height forces the line budget to bite (separators + data rows).
        let height = 6u16;
        let lines = render_lines(&mut app, 120, height);

        // Buffer is exactly `height` rows — nothing rendered past the area.
        assert_eq!(lines.len(), height as usize);
        // max_visible_items counts DATA rows shown (separators excluded), and
        // can never exceed the rows area (height - borders - header).
        assert!(app.max_visible_items >= 1);
        assert!(app.max_visible_items <= (height as usize).saturating_sub(3));
    }

    /// The rendered header row of the Hourly table.
    fn header_for(
        lang: TuiLanguage,
        cache_metric: CacheMetric,
        group_by: &GroupBy,
        width: u16,
        has_turn: bool,
    ) -> String {
        let mut app = make_app(width);
        app.settings.tui_language = lang;
        app.settings.cache_metric = cache_metric;
        *app.group_by.borrow_mut() = group_by.clone();
        for hour in &mut app.data.hourly {
            hour.turn_count = if has_turn { 2 } else { 0 };
        }
        render_lines(&mut app, width, 12)
            .into_iter()
            .nth(1)
            .unwrap_or_default()
    }

    /// Which wide-layout columns carry a sort arrow, index-aligned with
    /// `header_labels`. Read straight off the `sort_indicator` match in
    /// `render_table`: `(0, _, _) => Date` always, then Tokens and Cost at
    /// `(9, 10)` when the Turn column is present and at `(8, 9)` when it is not —
    /// i.e. the Total and Cost columns, whichever indices they land on. Cost/1M
    /// carries none.
    fn sortable_flags(has_turn: bool) -> Vec<bool> {
        // Hour, Source
        let mut flags = vec![true, false];
        if has_turn {
            flags.push(false); // Turn
        }
        // Msgs, Input, Output, Cache R, Cache W, Cache✕
        flags.extend([false; 6]);
        // Total, Cost, Cost/1M
        flags.extend([true, true, false]);
        flags
    }

    /// No header label exceeds the `Constraint::Length` its own layout declares,
    /// in any language.
    ///
    /// #1367 translated every header without re-checking the budgets these
    /// layouts were solved against, and in `sessions.rs` that shipped Korean
    /// `메시지` clipped to `메시` — a truncated word with no ellipsis, in the one
    /// column whose job is saying how many messages a row has. Nothing here
    /// overflows today; this test is what keeps it that way when the next
    /// language or the next relabelling lands.
    ///
    /// Labels and widths both come from the renderer's own helpers, never
    /// restated here: a test that keeps its own copy of either passes while the
    /// renderer uses something else.
    #[test]
    fn no_header_overflows_its_budget_in_any_language() {
        for cache_metric in [CacheMetric::Multiplier, CacheMetric::HitRate] {
            check_header_budgets(cache_metric);
        }
    }

    fn check_header_budgets(cache_metric: CacheMetric) {
        for lang in TuiLanguage::ALL {
            for group_by in &GROUPINGS {
                for has_turn in [true, false] {
                    assert_header_layout_fits(
                        &format!("hourly/wide(turn={has_turn},group={group_by:?})"),
                        lang,
                        &header_labels(lang, cache_metric, group_by, false, false, has_turn),
                        &header_widths(false, false, has_turn),
                        &sortable_flags(has_turn),
                    );
                }
            }
        }
    }

    /// At and above the width its own `Length`s add up to, the wide layout gets
    /// every cell it asked for, so every header must render in full — in every
    /// language. Below that ratatui shrinks every column and clips English
    /// headers too, which is the pre-existing #964-class over-ask this tab never
    /// solved, not a localization defect.
    #[test]
    fn every_language_renders_its_full_header_once_the_layout_fits() {
        for cache_metric in [CacheMetric::Multiplier, CacheMetric::HitRate] {
            check_rendered_headers(cache_metric);
        }
    }

    fn check_rendered_headers(cache_metric: CacheMetric) {
        for has_turn in [true, false] {
            let widths = header_widths(false, false, has_turn);
            let needed = fixed_layout_width(&widths, 1).expect("wide layout is all Length");
            // +2 for the block borders the table draws inside.
            for width in [needed + 2, needed + 22, 200] {
                for lang in TuiLanguage::ALL {
                    for group_by in &GROUPINGS {
                        assert_headers_render_in_full(
                            &format!("hourly(width={width},turn={has_turn},group={group_by:?})"),
                            lang,
                            &header_for(lang, cache_metric, group_by, width, has_turn),
                            &header_labels(lang, cache_metric, group_by, false, false, has_turn),
                        );
                    }
                }
            }
        }
    }
}
