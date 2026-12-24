//! Click areas shared by the list tabs: sortable headers, rows and scrollbars.

use std::ops::Range;

use ratatui::prelude::*;

use crate::tui::app::{ClickAction, ClickArea, SortField};

/// Header cells that sort their column, for a table drawn in `table` with
/// `widths` and ratatui's default one-cell column spacing.
///
/// `sort_column` is the same lookup that places the sort arrow, so a header is
/// clickable exactly when it can carry the arrow.
pub(super) fn sort_headers(
    table: Rect,
    widths: &[Constraint],
    sort_column: impl Fn(usize) -> Option<SortField>,
) -> Vec<ClickArea> {
    // Match Table's local layout before translating to screen coordinates. A
    // second solve at a different origin can shrink different columns when tight.
    Layout::horizontal(widths.iter().copied())
        .spacing(1)
        .split(Rect::new(0, 0, table.width, 1))
        .iter()
        .enumerate()
        .filter_map(|(index, column)| {
            sort_column(index).map(|field| ClickArea {
                rect: Rect::new(
                    table.x.saturating_add(column.x),
                    table.y,
                    column.width,
                    table.height.min(1),
                ),
                action: ClickAction::Sort(field),
            })
        })
        .collect()
}

/// One-line rows below the header of a table drawn in `table`.
pub(super) fn rows(table: Rect, visible: Range<usize>) -> impl Iterator<Item = ClickArea> {
    (table.y.saturating_add(1)..table.bottom())
        .zip(visible)
        .map(move |(y, index)| ClickArea {
            rect: Rect::new(table.x, y, table.width, 1),
            action: ClickAction::Row(index),
        })
}

/// The arrows and track of a right-hand scrollbar drawn in `area`.
pub(super) fn scrollbar(area: Rect) -> Vec<ClickArea> {
    if area.width == 0 || area.height < 3 {
        return Vec::new();
    }
    let x = area.right() - 1;
    let track = Rect::new(x, area.y + 1, 1, area.height - 2);
    vec![
        ClickArea {
            rect: Rect::new(x, area.y, 1, 1),
            action: ClickAction::ScrollBy(-1),
        },
        ClickArea {
            rect: track,
            action: ClickAction::ScrollTrack(track),
        },
        ClickArea {
            rect: Rect::new(x, area.bottom() - 1, 1, 1),
            action: ClickAction::ScrollBy(1),
        },
    ]
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, NaiveDate};
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{backend::TestBackend, buffer::Buffer, Terminal};

    use super::*;
    use crate::tui::app::{App, SortDirection, Tab, TuiConfig};
    use crate::tui::data::{
        AgentUsage, DailyUsage, HourlyUsage, MinutelyUsage, ModelDayUsage, ModelUsage,
        MonthlyUsage, ProjectUsage, SessionUsage, TokenBreakdown, UsageData,
    };
    use crate::tui::i18n::TuiLanguage;
    use crate::ui_glyphs::Glyphs;

    const ROWS: usize = 60;
    const HEIGHT: u16 = 30;
    const TABLE_TABS: [Tab; 8] = [
        Tab::Models,
        Tab::Agents,
        Tab::Daily,
        Tab::Hourly,
        Tab::Minutely,
        Tab::Monthly,
        Tab::Sessions,
        Tab::Projects,
    ];

    /// `ROWS` entries per list, with cost and tokens rising with the index.
    fn data(turn_count: u32) -> UsageData {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let tokens = |i: usize| TokenBreakdown {
            input: i as u64 + 1,
            ..Default::default()
        };
        let mut data = UsageData::default();
        for i in 0..ROWS {
            let date = start + Duration::days(i as i64);
            // Five entries per day, so Hourly draws day separators.
            let datetime = start.and_hms_opt(0, 0, 0).unwrap() + Duration::hours(5 * i as i64);
            let (tokens, cost) = (tokens(i), i as f64 + 1.0);
            data.models.push(ModelUsage {
                model: format!("model-{i}"),
                color_key: format!("model-{i}"),
                provider: "openai".into(),
                client: "codex".into(),
                workspace_key: None,
                workspace_label: None,
                machine: None,
                tokens: tokens.clone(),
                cost,
                performance: Default::default(),
                session_count: 1,
                group_key: format!("model-{i}"),
                daily: (0..ROWS)
                    .map(|day| ModelDayUsage {
                        date: start + Duration::days(day as i64),
                        tokens: tokens.clone(),
                        cost,
                        messages: 1,
                        performance: Default::default(),
                    })
                    .collect(),
            });
            data.agents.push(AgentUsage {
                agent: format!("agent-{i}"),
                clients: "codex".into(),
                tokens: tokens.clone(),
                cost,
                message_count: 1,
            });
            data.daily.push(DailyUsage {
                date,
                tokens: tokens.clone(),
                cost,
                source_breakdown: Default::default(),
                message_count: 1,
                turn_count,
            });
            data.hourly.push(HourlyUsage {
                datetime,
                tokens: tokens.clone(),
                cost,
                clients: Default::default(),
                models: Default::default(),
                source_breakdown: Default::default(),
                client_model_tokens: Default::default(),
                message_count: 1,
                turn_count,
            });
            data.minutely.push(MinutelyUsage {
                datetime,
                tokens: tokens.clone(),
                cost,
                clients: Default::default(),
                models: Default::default(),
                message_count: 1,
                turn_count,
            });
            data.monthly.push(MonthlyUsage {
                month: format!("{}-{:02}", 2020 + i / 12, i % 12 + 1),
                tokens: tokens.clone(),
                cost,
                message_count: 1,
                turn_count,
            });
            data.sessions.push(SessionUsage {
                session_id: format!("session-{i}"),
                client: "codex".into(),
                title: None,
                workspace_key: None,
                workspace_label: None,
                project_group_key: None,
                agents: Vec::new(),
                models: Vec::new(),
                stats_models: Vec::new(),
                tokens: tokens.clone(),
                cost,
                message_count: 1,
                turn_count,
                first_active_ms: 0,
                last_active_ms: datetime.and_utc().timestamp_millis(),
                subagent_count: 0,
            });
            data.projects.push(ProjectUsage {
                group_key: format!("project-{i}"),
                workspace_key: None,
                label: format!("project-{i}"),
                path: None,
                clients: vec!["codex".into()],
                models: Vec::new(),
                tokens,
                cost,
                message_count: 1,
                session_count: 1,
                first_active_ms: 0,
                last_active_ms: datetime.and_utc().timestamp_millis(),
            });
        }
        data
    }

    fn app_on(tab: Tab, turn_count: u32) -> App {
        let config = TuiConfig {
            initial_tab: Some(tab),
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(config, Some(data(turn_count))).unwrap();
        // Minutely is opt-in; without this the app opens another tab instead.
        app.settings.minutely_tab_enabled = true;
        app.current_tab = tab;
        app.settings.tui_language = TuiLanguage::En;
        app.glyphs = Glyphs::unicode();
        app.sort_field = SortField::Cost;
        app.sort_direction = SortDirection::Descending;
        app
    }

    fn draw(app: &mut App, width: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, HEIGHT)).unwrap();
        terminal
            .draw(|frame| crate::tui::ui::render(frame, app))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        app.handle_mouse_event(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn click(app: &mut App, column: u16, row: u16) {
        mouse(app, MouseEventKind::Down(MouseButton::Left), column, row);
        mouse(app, MouseEventKind::Up(MouseButton::Left), column, row);
    }

    /// First screen row whose text contains `needle`, and its column.
    fn find(buffer: &Buffer, needle: &str) -> (u16, u16) {
        let width = buffer.area.width;
        for y in 0..buffer.area.height {
            for x in 0..width {
                let text: String = (x..width).map(|x| buffer[(x, y)].symbol()).collect();
                if text.starts_with(needle) {
                    return (x, y);
                }
            }
        }
        panic!("{needle:?} is not on screen");
    }

    fn row_area(app: &App, index: usize) -> Rect {
        app.click_areas
            .iter()
            .find(|area| matches!(area.action, ClickAction::Row(row) if row == index))
            .unwrap_or_else(|| panic!("row {index} is not clickable"))
            .rect
    }

    /// The arrow is what the user sees, so it is the oracle for the click area:
    /// ratatui places it, not the code under test.
    #[test]
    fn sort_arrow_and_click_area_share_a_column_in_every_table() {
        for tab in TABLE_TABS {
            for turn_count in [0, 1] {
                let mut app = app_on(tab, turn_count);
                let mut sortable = 0;
                for width in [180, 126, 100, 70, 50] {
                    for field in [SortField::Date, SortField::Tokens, SortField::Cost] {
                        app.sort_field = field;
                        let buffer = draw(&mut app, width);
                        let case = format!("{tab:?} {field:?} width={width} turns={turn_count}");
                        let header_y = if tab == Tab::Projects { 5 } else { 4 };
                        // The last column is the scrollbar, whose ends are arrows too.
                        let arrow = (1..width - 1).find(|&x| buffer[(x, header_y)].symbol() == "▼");
                        let area = app.click_areas.iter().find(|area| {
                            area.rect.y == header_y
                                && matches!(area.action, ClickAction::Sort(f) if f == field)
                        });
                        match (arrow, area) {
                            (Some(x), Some(area)) => {
                                assert!(
                                    (area.rect.left()..area.rect.right()).contains(&x),
                                    "{case}"
                                );
                                sortable += 1;
                            }
                            // A squeezed column has no room for " ▼" after its label.
                            (None, Some(area)) => {
                                let label: String = (area.rect.left()..area.rect.right())
                                    .map(|x| buffer[(x, header_y)].symbol())
                                    .collect();
                                let label = label.trim_end();
                                assert!(!label.is_empty(), "{case}");
                                assert!(label.len() + 2 > area.rect.width.into(), "{case}");
                            }
                            (Some(_), None) => panic!("{case}: arrow is not clickable"),
                            (None, None) => {}
                        }
                    }
                }
                assert!(sortable >= 7, "{tab:?}: only {sortable} sortable headers");
            }
        }
    }

    #[test]
    fn clicking_the_date_header_sorts_and_then_reverses() {
        let mut app = app_on(Tab::Daily, 1);
        let (x, y) = find(&draw(&mut app, 126), "Date");
        click(&mut app, x, y);
        assert_eq!(
            (app.sort_field, app.sort_direction),
            (SortField::Date, SortDirection::Descending)
        );
        let newest = app.data.daily.last().unwrap().date;
        assert_eq!(app.get_sorted_daily()[0].date, newest);

        draw(&mut app, 126);
        click(&mut app, x, y);
        assert_eq!(app.sort_direction, SortDirection::Ascending);
        assert_eq!(app.get_sorted_daily().last().unwrap().date, newest);
    }

    #[test]
    fn one_click_selects_a_row_and_two_open_its_details() {
        for tab in TABLE_TABS.into_iter().chain([Tab::Overview]) {
            if matches!(tab, Tab::Daily | Tab::Hourly) {
                continue; // Their rows expand in place and are tested there.
            }
            let mut app = app_on(tab, 1);
            draw(&mut app, 126);
            let area = row_area(&app, 2);
            click(&mut app, area.x, area.y);
            assert_eq!(app.selected_index, 2, "{tab:?}");
            assert!(!app.dialog_stack.is_active(), "{tab:?}");

            draw(&mut app, 126);
            click(&mut app, area.x, area.y);
            assert_eq!(app.is_model_trend_active(), tab == Tab::Models);
            assert_eq!(app.is_monthly_detail_active(), tab == Tab::Monthly);
            assert_eq!(app.dialog_stack.is_active(), tab == Tab::Sessions);
        }
    }

    #[test]
    fn clicks_on_two_rows_are_not_a_double_click() {
        let mut app = app_on(Tab::Models, 1);
        draw(&mut app, 126);
        for index in [2, 3, 2] {
            let area = row_area(&app, index);
            click(&mut app, area.x, area.y);
            draw(&mut app, 126);
        }
        assert_eq!(app.selected_index, 2);
        assert!(!app.is_model_trend_active());
    }

    #[test]
    fn a_slow_frame_between_clicks_does_not_break_a_double_click() {
        use std::time::{Duration, Instant};

        for (gap, opens) in [(300, true), (500, false)] {
            let mut app = app_on(Tab::Models, 1);
            draw(&mut app, 126);
            let area = row_area(&app, 2);
            let press = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: area.x,
                row: area.y,
                modifiers: KeyModifiers::NONE,
            };
            // Both presses arrived long before they are handled.
            let first = Instant::now() - Duration::from_secs(5);
            app.handle_mouse_event_at(press, first);
            draw(&mut app, 126);
            app.handle_mouse_event_at(press, first + Duration::from_millis(gap));
            assert_eq!(app.is_model_trend_active(), opens, "{gap} ms apart");
        }
    }

    #[test]
    fn a_refresh_between_clicks_cannot_open_another_row() {
        let mut app = app_on(Tab::Models, 1);
        draw(&mut app, 126);
        let area = row_area(&app, 2);
        click(&mut app, area.x, area.y);
        app.update_data(data(1));
        // Not redrawn yet: the old positions must no longer be clickable.
        click(&mut app, area.x, area.y);
        assert!(!app.is_model_trend_active());
        draw(&mut app, 126);
        click(&mut app, area.x, area.y);
        assert!(!app.is_model_trend_active());
    }

    #[test]
    fn scrollbar_reaches_both_ends_of_every_list() {
        for tab in TABLE_TABS.into_iter().chain([Tab::Overview]) {
            let mut app = app_on(tab, 1);
            draw(&mut app, 126);
            let track = app
                .click_areas
                .iter()
                .find_map(|area| match area.action {
                    ClickAction::ScrollTrack(track) => Some(track),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{tab:?} has no scrollbar"));

            // The arrow scrolls the view itself, not just the selection.
            click(&mut app, track.x, track.bottom());
            assert_eq!(app.scroll_offset, 1, "{tab:?}");
            draw(&mut app, 126);
            click(&mut app, track.x, track.y - 1);
            assert_eq!(app.scroll_offset, 0, "{tab:?}");
            draw(&mut app, 126);

            let drag = MouseEventKind::Drag(MouseButton::Left);
            mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                track.x,
                track.y,
            );
            mouse(&mut app, drag, track.x, track.y + track.height / 2);
            draw(&mut app, 126);
            assert!((10..50).contains(&app.scroll_offset), "{tab:?}");

            // The pointer may leave the one-cell track while dragging.
            mouse(&mut app, drag, 0, HEIGHT - 1);
            draw(&mut app, 126);
            assert_eq!(app.selected_index, ROWS - 1, "{tab:?}");
            if !matches!(tab, Tab::Daily | Tab::Hourly) {
                row_area(&app, ROWS - 1);
            }

            mouse(&mut app, drag, 0, 0);
            draw(&mut app, 126);
            assert_eq!((app.scroll_offset, app.selected_index), (0, 0), "{tab:?}");

            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 0, 0);
            mouse(&mut app, drag, track.x, track.bottom());
            assert_eq!(app.scroll_offset, 0, "{tab:?}: released scrollbar moved");
        }
    }

    #[test]
    fn repository_link_is_clickable_exactly_on_its_label() {
        let mut app = app_on(Tab::Daily, 1);
        let (x, y) = find(&draw(&mut app, 126), "GitHub");
        let link = |app: &App| {
            app.click_areas
                .iter()
                .find(|area| matches!(area.action, ClickAction::OpenRepository))
                .map(|area| area.rect)
        };
        assert_eq!(link(&app), Some(Rect::new(x, y, 6, 1)));
        draw(&mut app, 70);
        assert_eq!(link(&app), None, "the label is hidden on narrow screens");
    }

    #[test]
    fn search_bar_and_shortcuts_work_together() {
        let mut app = app_on(Tab::Projects, 1);
        let (x, y) = find(&draw(&mut app, 126), "[/]");
        click(&mut app, x, y);
        assert!(app.project_search_active);

        // A shortcut clicked while typing runs; it is not typed into the query.
        app.project_search_query.push_str("project");
        let (x, y) = find(&draw(&mut app, 126), "[s:");
        click(&mut app, x, y);
        assert!(app.dialog_stack.is_active());
        assert_eq!(app.project_search_query, "project");
    }
}
