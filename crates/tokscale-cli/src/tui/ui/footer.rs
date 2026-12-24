use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Paragraph};

use super::spinner::{get_phase_message, get_scanner_spans};
use super::widgets::{format_cost, format_tokens};
use crate::tui::app::{App, ClickAction, HourlyViewMode, SortField, Tab};
use crate::tui::i18n::{format_count, tr, tr_with_glyphs, MessageKey, TuiLanguage};

pub fn render(frame: &mut Frame, app: &mut App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(app.glyphs.border)
        .border_style(Style::default().fg(app.theme.border))
        .style(Style::default().bg(app.theme.background));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Split into 3 rows: sources+sort, help text, status
    let row_constraints = if inner.height >= 3 {
        vec![
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ]
    } else if inner.height >= 2 {
        vec![Constraint::Length(1), Constraint::Length(1)]
    } else {
        vec![Constraint::Length(1)]
    };

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(row_constraints)
        .split(inner);

    render_main_row(frame, app, rows[0]);

    if rows.len() >= 2 {
        render_help_row(frame, app, rows[1]);
    }

    if rows.len() >= 3 {
        render_status_row(frame, app, rows[2]);
    }
}

fn render_main_row(frame: &mut Frame, app: &mut App, area: Rect) {
    let lang = app.settings.tui_language;
    let is_very_narrow = app.is_very_narrow();

    // Split into left (sort buttons) and right (totals)
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(area);

    // Left side: sort buttons
    if !is_very_narrow {
        let mut spans: Vec<Span> = Vec::new();
        let mut x_offset = chunks[0].x;

        let sort_label = tr(lang, MessageKey::SortLabel);
        spans.push(Span::styled(
            sort_label,
            Style::default().fg(app.theme.muted),
        ));
        x_offset += unicode_width::UnicodeWidthStr::width(sort_label) as u16;

        let sort_buttons = [
            (SortField::Date, tr(lang, MessageKey::SortDate)),
            (SortField::Cost, tr(lang, MessageKey::SortCost)),
            (SortField::Tokens, tr(lang, MessageKey::SortTokens)),
        ];

        for (field, label) in sort_buttons {
            let is_active = app.sort_field == field;
            let style = if is_active {
                Style::default()
                    .fg(app.theme.foreground)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(app.theme.muted)
            };

            spans.push(Span::styled(label, style));
            spans.push(Span::raw(" "));

            let btn_width = unicode_width::UnicodeWidthStr::width(label) as u16;
            app.add_click_area(
                Rect::new(x_offset, chunks[0].y, btn_width, 1),
                ClickAction::Sort(field),
            );
            x_offset += btn_width + 1;
        }

        let line = Line::from(spans);
        let paragraph = Paragraph::new(line);
        frame.render_widget(paragraph, chunks[0]);
    }

    // Right side: scroll info | tokens | cost
    let mut right_spans: Vec<Span> = Vec::new();

    // Scroll position indicator for Overview tab
    if app.current_tab == Tab::Overview {
        let total_models = app.data.models.len();
        if total_models > app.max_visible_items && app.max_visible_items > 0 {
            let start = app.scroll_offset + 1;
            let end = (app.scroll_offset + app.max_visible_items).min(total_models);
            if !is_very_narrow {
                let scroll_text = match lang {
                    TuiLanguage::Ko => {
                        format!(
                            "{} {}-{} (총 {}개) ",
                            app.glyphs.range_down, start, end, total_models
                        )
                    }
                    TuiLanguage::Ja => {
                        format!(
                            "{} {}-{} (全{}件) ",
                            app.glyphs.range_down, start, end, total_models
                        )
                    }
                    TuiLanguage::ZhCn => {
                        format!(
                            "{} {}-{} (共{}项) ",
                            app.glyphs.range_down, start, end, total_models
                        )
                    }
                    TuiLanguage::Fr => {
                        format!(
                            "{} {}-{} sur {} ",
                            app.glyphs.range_down, start, end, total_models
                        )
                    }
                    TuiLanguage::En => {
                        format!(
                            "{} {}-{} of {} ",
                            app.glyphs.range_down, start, end, total_models
                        )
                    }
                };
                right_spans.push(Span::styled(
                    scroll_text,
                    Style::default().fg(app.theme.muted),
                ));
                right_spans.push(Span::styled(
                    format!("{} ", app.glyphs.axis_vertical),
                    Style::default().fg(app.theme.muted),
                ));
            }
        }
    }

    // Total tokens
    let stats = (app.current_tab == Tab::Stats).then(|| app.stats.scope(&app.data));
    let project_scope = (app.current_tab == Tab::Projects && app.is_project_search_filtered())
        .then(|| {
            let filtered = app.get_filtered_projects();
            let count = filtered.len();
            let (tokens, cost) =
                filtered
                    .into_iter()
                    .fold((0u64, 0.0f64), |(tokens, cost), (_, project)| {
                        (
                            tokens.saturating_add(project.tokens.total()),
                            cost + project.cost,
                        )
                    });
            (count, tokens, cost)
        });
    let (total_tokens, total_cost) = if let Some(scope) = stats.as_ref() {
        (scope.tokens.total(), scope.cost)
    } else if let Some((_, tokens, cost)) = project_scope {
        (tokens, cost)
    } else {
        (app.data.total_tokens, app.data.total_cost)
    };
    right_spans.push(Span::styled(
        format_tokens(total_tokens),
        app.theme.count_style(),
    ));
    if !is_very_narrow {
        right_spans.push(Span::styled(
            tr(lang, MessageKey::FooterTokens),
            Style::default().fg(app.theme.muted),
        ));
    }

    let undated_position = right_spans.len();

    right_spans.push(Span::styled(
        app.glyphs.tab_divider,
        Style::default().fg(app.theme.muted),
    ));

    // Total cost
    right_spans.push(Span::styled(
        format_cost(total_cost),
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
    ));

    // Current list count
    if !is_very_narrow {
        let count_label =
            current_count_label_with_project_count(app, project_scope.map(|(count, _, _)| count));
        right_spans.push(Span::styled(
            count_label,
            Style::default().fg(app.theme.muted),
        ));
    }

    if stats.is_none() && project_scope.is_none() && !is_very_narrow && app.data.undated_tokens > 0
    {
        let annotation = Span::styled(
            format!(
                " ({} {})",
                format_tokens(app.data.undated_tokens),
                tr(lang, MessageKey::FooterUndated)
            ),
            Style::default().fg(Color::Yellow),
        );
        let required_width =
            right_spans.iter().map(Span::width).sum::<usize>() + annotation.width();
        if required_width <= usize::from(chunks[1].width) {
            right_spans.insert(undated_position, annotation);
        }
    }

    let right_line = Line::from(right_spans);
    let right_para = Paragraph::new(right_line).alignment(Alignment::Right);
    frame.render_widget(right_para, chunks[1]);
}

#[cfg(test)]
fn current_count_label(app: &App) -> String {
    current_count_label_with_project_count(app, None)
}

fn current_count_label_with_project_count(
    app: &App,
    filtered_projects_count: Option<usize>,
) -> String {
    let lang = app.settings.tui_language;
    match app.current_tab {
        Tab::Models if app.is_model_trend_active() => format_count(
            lang,
            app.get_sorted_model_trend_rows().len(),
            MessageKey::CountDays,
        ),
        Tab::Overview | Tab::Models => {
            format_count(lang, app.data.models.len(), MessageKey::CountModels)
        }
        Tab::Agents => format_count(lang, app.data.agents.len(), MessageKey::CountAgents),
        Tab::Daily => format_count(lang, app.data.daily.len(), MessageKey::CountDays),
        Tab::Hourly => format_count(lang, app.data.hourly.len(), MessageKey::CountHours),
        Tab::Minutely => format_count(lang, app.data.minutely.len(), MessageKey::CountMinutes),
        Tab::Monthly if app.is_monthly_detail_active() => format_count(
            lang,
            app.get_sorted_monthly_detail_days().len(),
            MessageKey::CountDays,
        ),
        Tab::Monthly => format_count(lang, app.data.monthly.len(), MessageKey::CountMonths),
        Tab::Sessions => format_count(lang, app.active_sessions().len(), MessageKey::CountSessions),
        Tab::Projects if app.is_project_search_filtered() => {
            crate::tui::i18n::format_filtered_count(
                lang,
                filtered_projects_count.unwrap_or_else(|| app.get_filtered_projects().len()),
                app.data.projects.len(),
                MessageKey::CountProjects,
            )
        }
        Tab::Projects => format_count(lang, app.data.projects.len(), MessageKey::CountProjects),
        Tab::Stats | Tab::Usage => String::new(),
    }
}

/// The key a help label names, e.g. `esc` or `R`. Anything else in the row
/// (separators, navigation arrows) is not a shortcut.
fn shortcut_key(name: &str) -> Option<KeyEvent> {
    let mut chars = name.chars();
    let code = match (name, chars.next(), chars.next()) {
        ("enter" | "↵", _, _) => KeyCode::Enter,
        ("esc", _, _) => KeyCode::Esc,
        (_, Some(c), None) if "/%Rbcdegijkpqrstvw".contains(c) => KeyCode::Char(c),
        _ => return None,
    };
    let modifiers = if name == "R" {
        KeyModifiers::SHIFT
    } else {
        KeyModifiers::NONE
    };
    Some(KeyEvent::new(code, modifiers))
}

/// Clickable parts of a help label as `(offset, width, key)`, most specific
/// first. `[s:sources]` is one button; `v/↵` is one per key.
fn shortcuts(label: &str) -> Vec<(u16, u16, KeyEvent)> {
    let width = |text: &str| unicode_width::UnicodeWidthStr::width(text) as u16;
    let (bracket, body) = match label.strip_prefix('[') {
        Some(rest) => (1, rest.trim_end_matches(']')),
        None => (0, label),
    };
    let names = body.split_once(':').map_or(body, |(names, _)| names);
    let names: Vec<&str> = if names == "/" {
        vec![names]
    } else {
        names.split('/').collect()
    };

    let mut offset = bracket;
    let mut parts = Vec::new();
    for name in &names {
        let Some(key) = shortcut_key(name) else {
            return Vec::new();
        };
        parts.push((offset, width(name), key));
        offset += width(name) + 1;
    }
    // The rest of the label presses its first key, except on the sort label,
    // whose three keys are three different sorts.
    if names != ["d", "t", "c"] {
        parts.push((0, width(label), parts[0].2));
    }
    parts
}

fn register_help_click_areas(app: &mut App, spans: &[Span], area: Rect) {
    let mut x = area.x;
    for span in spans {
        for (offset, width, key) in shortcuts(&span.content) {
            let rect = Rect::new(x + offset, area.y, width, 1).intersection(area);
            app.add_click_area(rect, ClickAction::Key(key));
        }
        x = x.saturating_add(span.width() as u16);
    }
}

fn render_help_row(frame: &mut Frame, app: &mut App, area: Rect) {
    let is_very_narrow = app.is_very_narrow();
    let hint_style = app.theme.hint_key_style();
    let count_style = app.theme.count_style();

    let shows_cache_metric = match app.current_tab {
        Tab::Models => !app.is_model_trend_active(),
        Tab::Hourly => app.hourly_view_mode == HourlyViewMode::Table,
        Tab::Daily | Tab::Minutely | Tab::Monthly | Tab::Sessions | Tab::Projects => true,
        _ => false,
    };

    let compact_spans = |bracket_keys: bool| {
        let shortcuts = if bracket_keys {
            ["[s]", "[k]", "[g]", "[p]", "[r]"]
        } else {
            ["s", "k", "g", "p", "r"]
        };
        let mut spans = vec![
            Span::styled(
                app.glyphs.vertical_navigation,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled(
                app.glyphs.horizontal_navigation,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled("d/t/c", Style::default().fg(Color::Blue)),
            Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled(shortcuts[0], count_style),
            Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled(shortcuts[1], count_style),
            Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled(shortcuts[2], count_style),
            Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled(shortcuts[3], Style::default().fg(Color::Magenta)),
            Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled(shortcuts[4], hint_style),
            Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ),
            Span::styled("q", Style::default().fg(app.theme.muted)),
        ];
        if app.current_tab == Tab::Daily {
            spans.push(Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ));
            let key = if app.expanded_day.is_some() {
                "esc"
            } else {
                "↵"
            };
            spans.push(Span::styled(key, hint_style));
            spans.push(Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ));
            spans.push(Span::styled("j", hint_style));
        }
        if app.current_tab == Tab::Monthly {
            spans.push(Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ));
            if app.is_monthly_detail_active() {
                spans.push(Span::styled("esc", hint_style));
            } else {
                spans.push(Span::styled("↵", hint_style));
            }
        }
        if app.current_tab == Tab::Models {
            spans.push(Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ));
            if app.is_model_trend_active() {
                spans.push(Span::styled("esc", hint_style));
            } else {
                spans.push(Span::styled("↵", hint_style));
            }
        }
        if app.current_tab == Tab::Hourly {
            spans.push(Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ));
            let keys = if app.hourly_view_mode == HourlyViewMode::Table {
                "v/↵"
            } else {
                "v"
            };
            spans.push(Span::styled(keys, hint_style));
        }
        if app.current_tab == Tab::Projects {
            spans.push(Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ));
            spans.push(Span::styled("/", hint_style));
        }
        if app.current_tab == Tab::Sessions {
            spans.push(Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ));
            spans.push(Span::styled("↵/i", hint_style));
            spans.push(Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ));
            spans.push(Span::styled("b", hint_style));
        }
        if shows_cache_metric {
            spans.push(Span::styled(
                app.glyphs.compact_separator,
                Style::default().fg(app.theme.muted),
            ));
            spans.push(Span::styled(
                if bracket_keys { "[%]" } else { "%" },
                hint_style,
            ));
        }
        spans
    };
    let fitting_compact_spans = || {
        let spans = compact_spans(true);
        if spans.iter().map(Span::width).sum::<usize>() <= usize::from(area.width) {
            spans
        } else {
            compact_spans(false)
        }
    };

    let labeled_spans = |dense: bool| {
        let lang = app.settings.tui_language;
        let separator = if dense {
            app.glyphs.compact_separator
        } else {
            app.glyphs.spaced_separator
        };
        let inline_gap = if dense {
            app.glyphs.compact_separator
        } else {
            " "
        };
        let mut spans = if dense {
            vec![
                Span::styled(
                    app.glyphs.vertical_navigation,
                    Style::default().fg(app.theme.muted),
                ),
                Span::styled(separator, Style::default().fg(app.theme.muted)),
                Span::styled(
                    app.glyphs.horizontal_navigation,
                    Style::default().fg(app.theme.muted),
                ),
                Span::styled(separator, Style::default().fg(app.theme.muted)),
                Span::styled(
                    tr(lang, MessageKey::HelpSort),
                    Style::default().fg(Color::Blue),
                ),
                Span::styled(separator, Style::default().fg(app.theme.muted)),
            ]
        } else {
            vec![
                Span::styled(
                    format!(
                        "{} {} ",
                        tr_with_glyphs(lang, MessageKey::HelpScroll, app.glyphs),
                        app.glyphs.compact_separator,
                    ),
                    Style::default().fg(app.theme.muted),
                ),
                Span::styled(
                    tr(lang, MessageKey::HelpSort),
                    Style::default().fg(Color::Blue),
                ),
                Span::styled(separator, Style::default().fg(app.theme.muted)),
            ]
        };
        if app.current_tab == Tab::Daily {
            let action = if app.expanded_day.is_some() {
                MessageKey::HelpBack
            } else {
                MessageKey::HelpDetails
            };
            spans.push(Span::styled(tr(lang, action), hint_style));
            spans.push(Span::styled(inline_gap, Style::default()));
            spans.push(Span::styled(tr(lang, MessageKey::HelpToday), hint_style));
            spans.push(Span::styled(
                separator,
                Style::default().fg(app.theme.muted),
            ));
        }
        if app.current_tab == Tab::Monthly {
            if app.is_monthly_detail_active() {
                spans.push(Span::styled(tr(lang, MessageKey::HelpBack), hint_style));
            } else {
                spans.push(Span::styled(tr(lang, MessageKey::HelpDetails), hint_style));
            }
            spans.push(Span::styled(
                separator,
                Style::default().fg(app.theme.muted),
            ));
        }
        if app.current_tab == Tab::Models {
            if app.is_model_trend_active() {
                spans.push(Span::styled(tr(lang, MessageKey::HelpBack), hint_style));
            } else {
                spans.push(Span::styled(tr(lang, MessageKey::HelpDetails), hint_style));
            }
            spans.push(Span::styled(
                separator,
                Style::default().fg(app.theme.muted),
            ));
        }
        if shows_cache_metric {
            spans.push(Span::styled(
                format!("[%:{}]", app.settings.cache_metric.label(lang)),
                hint_style,
            ));
            spans.push(Span::styled(
                separator,
                Style::default().fg(app.theme.muted),
            ));
        }
        if app.current_tab == Tab::Hourly {
            spans.push(Span::styled(tr(lang, MessageKey::HelpProfile), hint_style));
            spans.push(Span::styled(
                separator,
                Style::default().fg(app.theme.muted),
            ));
            if app.hourly_view_mode == HourlyViewMode::Table {
                spans.push(Span::styled(tr(lang, MessageKey::HelpDetails), hint_style));
                spans.push(Span::styled(
                    separator,
                    Style::default().fg(app.theme.muted),
                ));
            }
        }
        if app.current_tab == Tab::Projects {
            spans.push(Span::styled(tr(lang, MessageKey::HelpSearch), hint_style));
            spans.push(Span::styled(
                separator,
                Style::default().fg(app.theme.muted),
            ));
        }
        if app.current_tab == Tab::Sessions {
            spans.push(Span::styled(
                tr(lang, MessageKey::HelpSessionDetails),
                hint_style,
            ));
            spans.push(Span::styled(inline_gap, Style::default()));
            spans.push(Span::styled(
                if app.roll_up_subagents {
                    tr(lang, MessageKey::HelpRollupOn)
                } else {
                    tr(lang, MessageKey::HelpRollupOff)
                },
                count_style,
            ));
            spans.push(Span::styled(
                separator,
                Style::default().fg(app.theme.muted),
            ));
        }
        spans.push(Span::styled(tr(lang, MessageKey::HelpSources), count_style));
        spans.push(Span::styled(inline_gap, Style::default()));
        spans.push(Span::styled(
            tr(lang, MessageKey::HelpLanguage),
            count_style,
        ));
        spans.push(Span::styled(inline_gap, Style::default()));
        spans.push(Span::styled(
            format!("[g:{}]", app.group_by.borrow()),
            count_style,
        ));
        // `w` only does anything under workspace grouping, so only advertise it there.
        if *app.group_by.borrow() == tokscale_core::GroupBy::WorkspaceModel {
            spans.push(Span::styled(inline_gap, Style::default()));
            spans.push(Span::styled(
                match app.worktree_rollup {
                    tokscale_core::WorktreeRollup::MergeIntoRepo => "[w:repos]",
                    tokscale_core::WorktreeRollup::Separate => "[w:worktrees]",
                },
                count_style,
            ));
        }
        spans.push(Span::styled(
            separator,
            Style::default().fg(app.theme.muted),
        ));
        spans.push(Span::styled(
            format!("[p:{}]", app.theme.name.as_str()),
            Style::default().fg(Color::Magenta),
        ));
        spans.push(Span::styled(inline_gap, Style::default()));
        spans.push(Span::styled(
            if app.auto_refresh {
                format!("[R:auto {}s]", app.auto_refresh_interval.as_secs())
            } else {
                "[R:auto off]".to_string()
            },
            Style::default().fg(if app.auto_refresh {
                Color::Green
            } else {
                app.theme.muted
            }),
        ));
        spans.push(Span::styled(
            separator,
            Style::default().fg(app.theme.muted),
        ));
        spans.push(Span::styled(tr(lang, MessageKey::HelpRefresh), hint_style));
        for part in [separator, "e", separator] {
            spans.push(Span::styled(part, Style::default().fg(app.theme.muted)));
        }
        spans.push(Span::styled(
            tr(lang, MessageKey::HelpQuit),
            Style::default().fg(app.theme.muted),
        ));
        spans
    };

    let spans = if is_very_narrow {
        fitting_compact_spans()
    } else {
        let full_spans = labeled_spans(false);
        if full_spans.iter().map(Span::width).sum::<usize>() <= usize::from(area.width) {
            full_spans
        } else {
            let dense_spans = labeled_spans(true);
            if dense_spans.iter().map(Span::width).sum::<usize>() <= usize::from(area.width) {
                dense_spans
            } else {
                fitting_compact_spans()
            }
        }
    };

    register_help_click_areas(app, &spans, area);
    let line = Line::from(spans);
    let paragraph = Paragraph::new(line);
    frame.render_widget(paragraph, area);
}

/// Data-source indicator label (#699): "local" when only this machine's
/// data is on screen, or "local+remote (N devices)" when server-side
/// aggregated stats are available for cross-checking.
fn data_source_label(app: &App) -> String {
    let lang = app.settings.tui_language;
    match app.remote_stats {
        Some(ref remote) => {
            let devices = if remote.device_count == 1 {
                tr(lang, MessageKey::StatusDevice).to_string()
            } else {
                match lang {
                    TuiLanguage::Ko => format!("{}대 기기", remote.device_count),
                    TuiLanguage::Ja => format!("{}台のデバイス", remote.device_count),
                    TuiLanguage::ZhCn => format!("{}台设备", remote.device_count),
                    TuiLanguage::Fr => format!("{} appareils", remote.device_count),
                    TuiLanguage::En => format!("{} devices", remote.device_count),
                }
            };
            match lang {
                TuiLanguage::Ko => format!("로컬+원격 ({})", devices),
                TuiLanguage::Ja => format!("ローカル+リモート ({})", devices),
                TuiLanguage::ZhCn => format!("本地+远程 ({})", devices),
                TuiLanguage::Fr => format!("local+distant ({})", devices),
                TuiLanguage::En => format!("local+remote ({})", devices),
            }
        }
        None => tr(lang, MessageKey::StatusLocal).to_string(),
    }
}

fn render_status_row(frame: &mut Frame, app: &App, area: Rect) {
    let lang = app.settings.tui_language;
    let mut spans: Vec<Span> = Vec::new();

    // Always-visible data-source indicator, so it is clear whether the
    // numbers on screen are local-only or backed by server-side aggregates.
    spans.push(Span::styled(
        data_source_label(app),
        Style::default()
            .fg(app.theme.accent)
            .add_modifier(Modifier::BOLD),
    ));
    if let Some(ref remote) = app.remote_stats {
        spans.push(Span::styled(
            format!(
                "{}{} {} {}",
                tr(lang, MessageKey::StatusAllDevices),
                format_tokens(remote.total_tokens),
                app.glyphs.compact_separator,
                format_cost(remote.total_cost)
            ),
            Style::default().fg(app.theme.muted),
        ));
    }
    spans.push(Span::styled(
        app.glyphs.spaced_separator,
        Style::default().fg(app.theme.muted),
    ));

    if app.data.loading {
        let scanner_spans = get_scanner_spans(app.spinner_frame, &app.theme, app.glyphs);
        spans.extend(scanner_spans);
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            get_phase_message("parsing-sources", lang),
            Style::default().fg(app.theme.muted),
        ));
    } else if app.background_loading {
        if app.has_visible_data() {
            spans.push(Span::styled(
                tr(lang, MessageKey::StatusRefreshingBackground),
                Style::default().fg(app.theme.muted),
            ));
        } else {
            let scanner_spans = get_scanner_spans(app.spinner_frame, &app.theme, app.glyphs);
            spans.extend(scanner_spans);
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                get_phase_message("parsing-sources", lang),
                Style::default().fg(app.theme.muted),
            ));
        }
    } else if app.source_cache_persisting {
        spans.push(Span::styled(
            tr(lang, MessageKey::StatusSavingSourceCache),
            Style::default().fg(app.theme.muted),
        ));
    } else if let Some(ref msg) = app.status_message {
        spans.push(Span::styled(
            msg.clone(),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        let elapsed = app.last_refresh.elapsed();
        let ago = if elapsed.as_secs() < 60 {
            match lang {
                TuiLanguage::Ko => format!("{}초 전", elapsed.as_secs()),
                TuiLanguage::Ja => format!("{}秒前", elapsed.as_secs()),
                TuiLanguage::ZhCn => format!("{}秒前", elapsed.as_secs()),
                TuiLanguage::Fr => format!("il y a {}s", elapsed.as_secs()),
                TuiLanguage::En => format!("{}s ago", elapsed.as_secs()),
            }
        } else if elapsed.as_secs() < 3600 {
            match lang {
                TuiLanguage::Ko => format!("{}분 전", elapsed.as_secs() / 60),
                TuiLanguage::Ja => format!("{}分前", elapsed.as_secs() / 60),
                TuiLanguage::ZhCn => format!("{}分钟前", elapsed.as_secs() / 60),
                TuiLanguage::Fr => format!("il y a {}m", elapsed.as_secs() / 60),
                TuiLanguage::En => format!("{}m ago", elapsed.as_secs() / 60),
            }
        } else {
            match lang {
                TuiLanguage::Ko => format!("{}시간 전", elapsed.as_secs() / 3600),
                TuiLanguage::Ja => format!("{}時間前", elapsed.as_secs() / 3600),
                TuiLanguage::ZhCn => format!("{}小时前", elapsed.as_secs() / 3600),
                TuiLanguage::Fr => format!("il y a {}h", elapsed.as_secs() / 3600),
                TuiLanguage::En => format!("{}h ago", elapsed.as_secs() / 3600),
            }
        };
        spans.push(Span::styled(
            format!("{}{}", tr(lang, MessageKey::StatusLastUpdated), ago),
            Style::default().fg(app.theme.muted),
        ));

        if app.auto_refresh {
            spans.push(Span::styled(
                format!(
                    " {} Auto: {}s",
                    app.glyphs.compact_separator,
                    app.auto_refresh_interval.as_secs()
                ),
                Style::default().fg(app.theme.muted),
            ));
        }
    }

    let line = Line::from(spans);
    let paragraph = Paragraph::new(line);
    frame.render_widget(paragraph, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::TuiConfig;
    use crate::tui::data::UsageData;

    fn make_app_on(tab: Tab) -> App {
        let config = TuiConfig {
            theme: "blue".to_string(),
            refresh: 0,
            sessions_path: None,
            clients: None,
            since: None,
            until: None,
            year: None,
            initial_tab: Some(tab),
            ..Default::default()
        };
        let mut app = App::new_with_cached_data(config, Some(UsageData::default())).unwrap();
        app.settings.tui_language = crate::tui::i18n::TuiLanguage::En;
        app
    }

    fn rendered_help_text(app: &mut App, terminal_width: u16, backend_width: u16) -> String {
        app.terminal_width = terminal_width;
        let backend = ratatui::backend::TestBackend::new(backend_width, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, app, frame.area()))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        let mut x = 1;
        while x < backend_width - 1 {
            let symbol = buffer[(x, 2)].symbol();
            text.push_str(symbol);
            x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
        }
        text.trim_end().to_string()
    }

    #[test]
    fn every_shortcut_label_names_a_key_in_every_language() {
        use MessageKey::*;
        let labels = [
            (HelpBack, vec!["esc"]),
            (HelpDetails, vec!["enter"]),
            (HelpToday, vec!["j"]),
            (HelpProfile, vec!["v"]),
            (HelpSources, vec!["s"]),
            (HelpLanguage, vec!["k"]),
            (HelpRefresh, vec!["r"]),
            (HelpQuit, vec!["q"]),
            (HelpRollupOn, vec!["b"]),
            (HelpRollupOff, vec!["b"]),
            (HelpSessionDetails, vec!["enter", "i"]),
            (HelpSearch, vec!["/"]),
            (HelpSort, vec!["d", "t", "c"]),
        ];
        for lang in TuiLanguage::ALL {
            for (label, names) in &labels {
                let text = tr(lang, *label);
                let mut expected: Vec<_> = names
                    .iter()
                    .map(|name| shortcut_key(name).unwrap())
                    .collect();
                if *label != HelpSort {
                    expected.push(expected[0]);
                }
                let keys: Vec<_> = shortcuts(text).into_iter().map(|part| part.2).collect();
                assert_eq!(keys, expected, "{lang:?} {text}");
            }
        }
        for text in ["↑↓", "◂▸", "·", " • ", "∙", " ", ""] {
            assert!(shortcuts(text).is_empty(), "{text:?} is not a shortcut");
        }
    }

    #[test]
    fn help_row_clicks_land_on_the_key_they_press() {
        for tab in Tab::all() {
            for width in [50, 100, 126, 220] {
                let mut app = make_app_on(*tab);
                app.terminal_width = width;
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 5)).unwrap();
                terminal
                    .draw(|frame| render(frame, &mut app, frame.area()))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let mut keys = Vec::new();
                for area in &app.click_areas {
                    let ClickAction::Key(key) = &area.action else {
                        continue;
                    };
                    let text: String = (area.rect.left()..area.rect.right())
                        .map(|x| buffer[(x, area.rect.y)].symbol())
                        .collect();
                    let pressed = match key.code {
                        KeyCode::Char(c) => text.contains(c),
                        KeyCode::Enter => text.contains("enter") || text.contains('↵'),
                        KeyCode::Esc => text.contains("esc"),
                        _ => false,
                    };
                    assert!(pressed, "{tab:?} width={width}: {key:?} under {text:?}");
                    keys.push(key.code);
                }
                for c in "dtcskgprq".chars() {
                    assert!(
                        keys.contains(&KeyCode::Char(c)),
                        "{tab:?} width={width}: {c} is not clickable"
                    );
                }
            }
        }
    }

    #[test]
    fn daily_footer_tracks_expansion_in_both_layouts() {
        let mut app = make_app_on(Tab::Daily);
        for (width, open, back) in [(80, "↵", "esc"), (200, "[enter:details]", "[esc:back]")] {
            app.expanded_day = None;
            let closed = rendered_help_text(&mut app, width, width);
            assert!(closed.contains(open) && !closed.contains(back), "{closed}");
            app.expanded_day = Some(chrono::NaiveDate::default());
            let expanded = rendered_help_text(&mut app, width, width);
            assert!(
                expanded.contains(back) && !expanded.contains(open),
                "{expanded}"
            );
        }
    }

    #[test]
    fn hourly_footer_advertises_cache_metric_in_full_and_compact_tables() {
        let mut app = make_app_on(Tab::Hourly);
        app.settings.cache_metric = crate::tui::settings::CacheMetric::HitRate;
        let full = rendered_help_text(&mut app, 200, 200);
        assert!(
            full.contains(&format!(
                "[%:Cache%]{}[v:profile]",
                app.glyphs.spaced_separator
            )),
            "{full}"
        );
        let compact = rendered_help_text(&mut app, 80, 80);
        assert!(compact.contains("[%]"), "{compact}");
        assert!(compact.contains("v/↵"), "{compact}");
        app.hourly_view_mode = HourlyViewMode::Profile;
        assert!(!rendered_help_text(&mut app, 80, 80).contains('↵'));
        let profile = rendered_help_text(&mut app, 200, 200);
        assert!(!profile.contains("[%:"), "{profile}");
    }

    fn assert_help_row_fits(app: &mut App, context: &str) {
        let full = rendered_help_text(app, 1026, 1026);
        let compact = rendered_help_text(app, 59, 1026);
        let quit_hint = tr(app.settings.tui_language, MessageKey::HelpQuit);
        assert!(full.ends_with(quit_hint), "{context}: {full}");
        assert!(compact.contains(quit_hint), "{context}: {compact}");
        assert!(compact.contains("[k]"), "{context}: {compact}");
        let full_width = unicode_width::UnicodeWidthStr::width(full.as_str());

        for terminal_width in 60..=200 {
            let actual = rendered_help_text(app, terminal_width, terminal_width);
            let available_width = usize::from(terminal_width - 2);
            let actual_width = unicode_width::UnicodeWidthStr::width(actual.as_str());
            assert!(
                actual_width <= available_width,
                "{context}, terminal_width={terminal_width}: {actual}"
            );
            if full_width <= available_width {
                assert_eq!(
                    actual, full,
                    "{context}, terminal_width={terminal_width}, full_width={full_width}"
                );
            } else if actual != compact {
                assert!(
                    actual.contains(tr(app.settings.tui_language, MessageKey::HelpSort)),
                    "{context}, terminal_width={terminal_width}: {actual}"
                );
                assert!(
                    actual.contains(tr(app.settings.tui_language, MessageKey::HelpSources)),
                    "{context}, terminal_width={terminal_width}: {actual}"
                );
                assert!(
                    actual.contains(tr(app.settings.tui_language, MessageKey::HelpLanguage)),
                    "{context}, terminal_width={terminal_width}: {actual}"
                );
                assert!(
                    actual.contains("[g:") && actual.contains("[p:") && actual.contains("[R:"),
                    "{context}, terminal_width={terminal_width}: {actual}"
                );
                assert!(
                    actual.ends_with(quit_hint),
                    "{context}, terminal_width={terminal_width}: {actual}"
                );
            }
        }
    }

    #[test]
    fn help_row_falls_back_without_clipping_hints() {
        use std::time::Duration;

        use tokscale_core::{GroupBy, WorktreeRollup};

        use crate::tui::themes::{Theme, ThemeName};

        for &tab in Tab::all() {
            let active_states: &[bool] =
                if matches!(tab, Tab::Models | Tab::Daily | Tab::Monthly | Tab::Sessions) {
                    &[false, true]
                } else {
                    &[false]
                };

            for &active in active_states {
                for lang in TuiLanguage::ALL {
                    let mut app = make_app_on(tab);
                    app.settings.tui_language = lang;
                    app.theme = Theme::from_name_for_current_terminal(ThemeName::Gruvbox);
                    app.auto_refresh = true;
                    app.auto_refresh_interval = Duration::from_secs(30);
                    *app.group_by.borrow_mut() = GroupBy::ClientProviderModel;
                    app.selected_model_trend = active.then(|| "model".to_string());
                    app.expanded_day = active.then_some(chrono::NaiveDate::default());
                    app.selected_monthly_detail_month = active.then(|| "2026-10".to_string());
                    app.roll_up_subagents = active;

                    assert_help_row_fits(
                        &mut app,
                        &format!("tab={tab:?}, active={active}, lang={lang:?}"),
                    );
                }
            }
        }

        for &theme in ThemeName::all() {
            let mut app = make_app_on(Tab::Overview);
            app.theme = Theme::from_name_for_current_terminal(theme);
            app.auto_refresh = true;
            app.auto_refresh_interval = Duration::from_secs(30);
            *app.group_by.borrow_mut() = GroupBy::ClientProviderModel;
            assert_help_row_fits(&mut app, &format!("theme={}", theme.as_str()));
        }

        let group_variants = [
            (GroupBy::Model, WorktreeRollup::MergeIntoRepo),
            (GroupBy::ClientModel, WorktreeRollup::MergeIntoRepo),
            (GroupBy::ClientProviderModel, WorktreeRollup::MergeIntoRepo),
            (GroupBy::WorkspaceModel, WorktreeRollup::MergeIntoRepo),
            (GroupBy::WorkspaceModel, WorktreeRollup::Separate),
            (GroupBy::Session, WorktreeRollup::MergeIntoRepo),
            (GroupBy::ClientSession, WorktreeRollup::MergeIntoRepo),
            (GroupBy::MachineModel, WorktreeRollup::MergeIntoRepo),
        ];
        for (group_by, worktree_rollup) in group_variants {
            let mut app = make_app_on(Tab::Sessions);
            app.theme = Theme::from_name_for_current_terminal(ThemeName::GruvboxMaterial);
            app.auto_refresh = true;
            app.auto_refresh_interval = Duration::from_secs(300);
            *app.group_by.borrow_mut() = group_by.clone();
            app.worktree_rollup = worktree_rollup;
            assert_help_row_fits(
                &mut app,
                &format!("group_by={group_by}, worktree_rollup={worktree_rollup:?}"),
            );
        }

        for (auto_refresh, refresh_secs) in [(false, 0), (true, 1), (true, 30), (true, 3600)] {
            let mut app = make_app_on(Tab::Overview);
            app.auto_refresh = auto_refresh;
            app.auto_refresh_interval = Duration::from_secs(refresh_secs);
            assert_help_row_fits(
                &mut app,
                &format!("auto_refresh={auto_refresh}, refresh_secs={refresh_secs}"),
            );
        }
    }

    #[test]
    fn cache_metric_help_has_separators_on_both_sides() {
        use crate::tui::settings::CacheMetric;

        for tab in [
            Tab::Models,
            Tab::Daily,
            Tab::Hourly,
            Tab::Minutely,
            Tab::Monthly,
            Tab::Sessions,
            Tab::Projects,
        ] {
            let mut app = make_app_on(tab);
            app.current_tab = tab;
            for cache_metric in [CacheMetric::Multiplier, CacheMetric::HitRate] {
                app.settings.cache_metric = cache_metric;
                let help = rendered_help_text(&mut app, 1026, 1026);
                let separator = app.glyphs.spaced_separator;
                let hint = format!("[%:{}]", cache_metric.label(TuiLanguage::En));
                assert!(
                    help.contains(&format!("{separator}{hint}{separator}")),
                    "{tab:?}: {help}"
                );
                assert!(
                    !help.contains(&format!("{separator}{separator}{hint}")),
                    "{tab:?}: {help}"
                );
            }
        }
    }

    #[test]
    fn help_row_uses_labeled_compaction_before_keys_only() {
        use std::time::Duration;

        use tokscale_core::GroupBy;

        use crate::tui::themes::{Theme, ThemeName};

        let mut app = make_app_on(Tab::Overview);
        app.theme = Theme::from_name_for_current_terminal(ThemeName::GruvboxMaterial);
        app.auto_refresh = true;
        app.auto_refresh_interval = Duration::from_secs(300);
        *app.group_by.borrow_mut() = GroupBy::ClientProviderModel;

        let full = rendered_help_text(&mut app, 1026, 1026);
        let compact = rendered_help_text(&mut app, 59, 1026);
        let labeled = (60..=200)
            .map(|width| rendered_help_text(&mut app, width, width))
            .find(|text| text != &full && text != &compact)
            .expect("a labeled compact width should exist between full and keys-only modes");

        assert!(labeled.contains(tr(TuiLanguage::En, MessageKey::HelpSort)));
        assert!(labeled.contains(tr(TuiLanguage::En, MessageKey::HelpSources)));
        assert!(labeled.contains(tr(TuiLanguage::En, MessageKey::HelpLanguage)));
        assert!(labeled.contains(&format!("[g:{}]", app.group_by.borrow())));
        assert!(labeled.contains(&format!("[p:{}]", app.theme.name.as_str())));
        assert!(labeled.contains("[R:auto 300s]"));
        assert!(labeled.contains(tr(TuiLanguage::En, MessageKey::HelpRefresh)));
        assert!(labeled.ends_with(tr(TuiLanguage::En, MessageKey::HelpQuit)));
    }

    #[test]
    fn very_narrow_sessions_footer_preserves_all_compact_hints() {
        let mut app = make_app_on(Tab::Sessions);
        let actual = rendered_help_text(&mut app, 40, 40);
        assert_eq!(actual, "▴▾∙◂▸∙d/t/c∙s∙k∙g∙p∙r∙q∙↵/i∙b∙%");
    }

    #[test]
    fn source_cache_persisting_uses_distinct_non_expiring_text_in_every_language() {
        const WIDTH: u16 = 120;
        for lang in TuiLanguage::ALL {
            let mut app = make_app_on(Tab::Models);
            app.settings.tui_language = lang;
            app.status_message = None;
            app.status_message_time = None;
            app.source_cache_persisting = true;
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(WIDTH, 1)).unwrap();
            terminal
                .draw(|frame| render_status_row(frame, &app, frame.area()))
                .unwrap();
            let text: String = (0..WIDTH)
                .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
                .collect();
            let persistence_text = tr(lang, MessageKey::StatusSavingSourceCache);
            // Wide glyphs occupy a continuation cell whose symbol is a space in
            // TestBackend. Compare without whitespace so the assertion follows
            // the rendered glyph sequence rather than the backing cell padding.
            let compact_text: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
            let compact_persistence: String = persistence_text
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            assert!(
                compact_text.contains(&compact_persistence),
                "{lang:?}: {text}"
            );
            assert_ne!(
                persistence_text,
                tr(lang, MessageKey::StatusRefreshingBackground),
                "{lang:?} must distinguish post-data persistence from pre-data refresh"
            );
            let natural_width =
                unicode_width::UnicodeWidthStr::width(data_source_label(&app).as_str())
                    + unicode_width::UnicodeWidthStr::width(app.glyphs.spaced_separator)
                    + unicode_width::UnicodeWidthStr::width(persistence_text);
            assert!(
                natural_width <= usize::from(WIDTH),
                "{lang:?} footer needs {natural_width} cells, budget is {WIDTH}: {persistence_text}"
            );
        }
        assert_eq!(
            tr(TuiLanguage::En, MessageKey::StatusSavingSourceCache),
            "Saving source cache in background..."
        );
    }

    #[test]
    fn desktop_undated_tokens_are_visible_in_rendered_footer() {
        let mut app = make_app_on(Tab::Models);
        app.terminal_width = 194;
        app.data.total_tokens = 2000;
        app.data.undated_tokens = 1000;
        let backend = ratatui::backend::TestBackend::new(194, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, &mut app, frame.area()))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("undated"), "{text}");
    }

    #[test]
    fn desktop_undated_annotation_preserves_totals_in_narrow_localized_footers() {
        for lang in [
            TuiLanguage::En,
            TuiLanguage::Ko,
            TuiLanguage::Ja,
            TuiLanguage::ZhCn,
            TuiLanguage::Fr,
        ] {
            for width in [40, 59, 60, 79, 100, 194] {
                let mut app = make_app_on(Tab::Models);
                app.settings.tui_language = lang;
                app.terminal_width = width;
                app.data.total_tokens = 14_700_000_000;
                app.data.undated_tokens = 8_900_000_000;
                app.data.total_cost = 9876.54;
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
                terminal
                    .draw(|frame| render_main_row(frame, &mut app, frame.area()))
                    .unwrap();
                // Wide characters occupy a second buffer cell; that cell is
                // not an extra space in the rendered Korean/Japanese/Chinese text.
                let mut text = String::new();
                let mut x = 0;
                while x < width {
                    let symbol = terminal.backend().buffer()[(x, 0)].symbol();
                    text.push_str(symbol);
                    x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
                }
                assert!(
                    text.contains(&format_tokens(app.data.total_tokens)),
                    "{lang:?} {width}: {text}"
                );
                assert!(
                    text.contains(&format_cost(app.data.total_cost)),
                    "{lang:?} {width}: {text}"
                );
                if width < 60 {
                    assert!(
                        !text.contains(tr(lang, MessageKey::FooterUndated)),
                        "{text}"
                    );
                } else if width == 194 {
                    assert!(text.contains(tr(lang, MessageKey::FooterUndated)), "{text}");
                }
            }
        }
    }

    #[test]
    fn test_current_count_label_matches_active_tab() {
        assert_eq!(
            current_count_label(&make_app_on(Tab::Models)),
            " (0 models)"
        );
        assert_eq!(
            current_count_label(&make_app_on(Tab::Agents)),
            " (0 agents)"
        );
        assert_eq!(current_count_label(&make_app_on(Tab::Daily)), " (0 days)");
        assert_eq!(current_count_label(&make_app_on(Tab::Hourly)), " (0 hours)");
        assert_eq!(
            current_count_label(&make_app_on(Tab::Monthly)),
            " (0 months)"
        );
        assert_eq!(
            current_count_label(&make_app_on(Tab::Sessions)),
            " (0 sessions)"
        );
        assert_eq!(current_count_label(&make_app_on(Tab::Stats)), "");
    }

    #[test]
    fn test_current_count_label_minutely_when_flag_enabled() {
        let mut app = make_app_on(Tab::Models);
        app.settings.minutely_tab_enabled = true;
        app.current_tab = Tab::Minutely;
        assert_eq!(current_count_label(&app), " (0 minutes)");
    }

    #[test]
    fn test_data_source_label_local_without_remote_stats() {
        let app = make_app_on(Tab::Models);
        assert_eq!(data_source_label(&app), "local");
    }

    #[test]
    fn test_data_source_label_with_remote_stats() {
        let mut app = make_app_on(Tab::Models);
        app.remote_stats = Some(crate::tui::remote::RemoteStats {
            schema_version: 1,
            total_tokens: 1250,
            total_cost: 1.75,
            device_count: 2,
            last_submitted_at: None,
            days: Vec::new(),
            devices: Vec::new(),
            fetched_at_secs: 0,
            cached_for_user: "alice".to_string(),
            cached_for_api_url: "https://tokscale.ai".to_string(),
        });
        assert_eq!(data_source_label(&app), "local+remote (2 devices)");

        app.remote_stats.as_mut().unwrap().device_count = 1;
        assert_eq!(data_source_label(&app), "local+remote (1 device)");
    }

    #[test]
    fn footer_rows_have_the_same_width_in_cjk_locales() {
        for lang in TuiLanguage::ALL {
            for width in [59, 194] {
                let mut app = make_app_on(Tab::Daily);
                app.glyphs = crate::ui_glyphs::Glyphs::ascii_safe();
                app.settings.tui_language = lang;
                app.terminal_width = width;
                app.auto_refresh = true;
                let backend = ratatui::backend::TestBackend::new(width, 5);
                let mut terminal = ratatui::Terminal::new(backend).unwrap();
                terminal
                    .draw(|frame| render(frame, &mut app, frame.area()))
                    .unwrap();

                for row in terminal.backend().buffer().content().chunks(width as usize) {
                    let rendered = row.iter().map(|cell| cell.symbol()).collect::<String>();
                    assert_eq!(
                        unicode_width::UnicodeWidthStr::width(rendered.as_str()),
                        unicode_width::UnicodeWidthStr::width_cjk(rendered.as_str()),
                        "footer width changed in a CJK locale for {lang:?} at {width} columns:                          {rendered:?}"
                    );
                }
            }
        }
    }

    fn make_project(label: &str, input: u64, cost: f64) -> crate::tui::data::ProjectUsage {
        crate::tui::data::ProjectUsage {
            group_key: label.to_string(),
            workspace_key: Some(label.to_string()),
            label: label.to_string(),
            path: None,
            clients: vec!["opencode".to_string()],
            models: Vec::new(),
            tokens: crate::tui::data::TokenBreakdown {
                input,
                output: 0,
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

    fn render_footer_text(app: &mut App, width: u16) -> String {
        app.terminal_width = width;
        let backend = ratatui::backend::TestBackend::new(width, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, app, frame.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| {
                let mut line = String::new();
                let mut x = 0usize;
                while x < row.len() {
                    let symbol = row[x].symbol();
                    line.push_str(symbol);
                    x += unicode_width::UnicodeWidthStr::width(symbol).max(1);
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn footer_projects_filtered_shows_subtotal_and_ratio_count() {
        let mut app = make_app_on(Tab::Projects);
        app.data.projects = vec![
            make_project("alpha-threejs", 100, 1.50),
            make_project("beta-other", 900, 9.00),
            make_project("gamma-threejs", 200, 2.50),
        ];
        app.data.total_tokens = 1_200;
        app.data.total_cost = 13.00;
        app.data.undated_tokens = 50;
        app.project_search_query = "threejs".to_string();

        let text = render_footer_text(&mut app, 140);
        assert!(text.contains("300"));
        assert!(text.contains("$4.00"));
        assert!(text.contains("(2/3 projects)"));
        assert!(!text.contains("undated"));
    }

    #[test]
    fn footer_projects_zero_matches_shows_zero_subtotal() {
        let mut app = make_app_on(Tab::Projects);
        app.data.projects = vec![
            make_project("alpha", 100, 1.50),
            make_project("beta", 200, 2.50),
            make_project("gamma", 300, 3.50),
        ];
        app.data.total_tokens = 600;
        app.data.total_cost = 7.50;
        app.project_search_query = "zzzz".to_string();

        let text = render_footer_text(&mut app, 140);
        assert!(text.contains("0 tokens"));
        assert!(text.contains("$0.00"));
        assert!(text.contains("(0/3 projects)"));
    }

    #[test]
    fn footer_projects_help_row_shows_search_hint() {
        let mut app = make_app_on(Tab::Projects);
        let text = render_footer_text(&mut app, 140);
        assert!(text.contains("[/:search]"));
    }

    #[test]
    fn footer_projects_filtered_cjk_count_omits_space() {
        for (lang, expected) in [
            (TuiLanguage::Ko, "(1/2개 프로젝트)"),
            (TuiLanguage::Ja, "(1/2プロジェクト)"),
            (TuiLanguage::ZhCn, "(1/2个项目)"),
        ] {
            let mut app = make_app_on(Tab::Projects);
            app.settings.tui_language = lang;
            app.data.projects = vec![
                make_project("alpha-threejs", 100, 1.50),
                make_project("beta-other", 200, 2.50),
            ];
            app.project_search_query = "threejs".to_string();

            let text = render_footer_text(&mut app, 140);
            assert!(
                text.contains(expected),
                "expected {expected:?} for {lang:?} in: {text}"
            );
        }
    }
}
