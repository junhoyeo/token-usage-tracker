mod agents;
mod bar_chart;
mod click_areas;
mod daily;
pub mod dialog;
mod footer;
mod header;
/// Test-only header-budget assertions, shared by every table module.
#[cfg(test)]
pub(crate) mod header_budget;
mod hourly;
mod hourly_profile;
mod minutely;
mod model_trend;
mod models;
mod monthly;
mod overview;
mod projects;
mod sessions;
pub mod spinner;
mod stats;
mod usage;
pub(crate) mod widgets;

use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::tui::app::{App, Tab};

pub fn render(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    app.clear_click_areas();
    app.handle_resize(area.width, area.height);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(5),
        ])
        .split(area);

    header::render(frame, app, chunks[0]);

    if (app.data.loading && !app.background_loading)
        || (app.waiting_for_first_report()
            && app.current_tab != Tab::Usage
            && app.data.error.is_none())
    {
        render_loading(frame, app, chunks[1]);
    } else if let Some(ref error) = app.data.error {
        render_error(frame, app, chunks[1], error);
    } else {
        match app.current_tab {
            Tab::Overview => overview::render(frame, app, chunks[1]),
            Tab::Models => models::render(frame, app, chunks[1]),
            Tab::Agents => agents::render(frame, app, chunks[1]),
            Tab::Daily => daily::render(frame, app, chunks[1]),
            Tab::Hourly => hourly::render(frame, app, chunks[1]),
            Tab::Minutely => minutely::render(frame, app, chunks[1]),
            Tab::Monthly => monthly::render(frame, app, chunks[1]),
            Tab::Sessions => sessions::render(frame, app, chunks[1]),
            Tab::Projects => projects::render(frame, app, chunks[1]),
            Tab::Stats => stats::render(frame, app, chunks[1]),
            Tab::Usage => usage::render(frame, app, chunks[1]),
        }
    }

    footer::render(frame, app, chunks[2]);

    if app.dialog_stack.is_active() {
        app.dialog_stack.render(frame, area, app.glyphs);
    }
}

fn render_loading(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(app.glyphs.border)
        .border_style(Style::default().fg(app.theme.border))
        .style(Style::default().bg(app.theme.background));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let center = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Length(3),
            Constraint::Percentage(40),
        ])
        .split(inner)[1];

    let lang = app.settings.tui_language;
    let mut spans = spinner::get_scanner_spans(app.spinner_frame, &app.theme, app.glyphs);
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        spinner::get_phase_message("parsing-sources", lang),
        Style::default().fg(app.theme.muted),
    ));

    let line = Line::from(spans);
    let paragraph = Paragraph::new(line).alignment(Alignment::Center);

    frame.render_widget(paragraph, center);
}

fn render_error(frame: &mut Frame, app: &App, area: Rect, error: &str) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(app.glyphs.border)
        .border_style(Style::default().fg(app.theme.border))
        .style(Style::default().bg(app.theme.background));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let center = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Length(3),
            Constraint::Percentage(40),
        ])
        .split(inner)[1];

    let lang = app.settings.tui_language;
    let text = format!(
        "{}: {}",
        crate::tui::i18n::tr(lang, crate::tui::i18n::MessageKey::LabelError),
        error
    );
    let paragraph = Paragraph::new(text)
        .style(Style::default().fg(Color::Red))
        .alignment(Alignment::Center);

    frame.render_widget(paragraph, center);
}

#[cfg(test)]
mod tests {
    use ratatui::{backend::TestBackend, Terminal};
    use unicode_width::UnicodeWidthStr;

    use super::*;
    use crate::tui::{App, Tab, TuiConfig};
    use crate::ui_glyphs::Glyphs;

    #[test]
    fn cold_load_renders_progress_on_retry_and_keeps_usage_available() {
        let mut app = App::new_with_cached_data(TuiConfig::default(), None).unwrap();
        app.current_tab = Tab::Daily;
        app.settings.tui_language = crate::tui::i18n::TuiLanguage::En;
        let loading = spinner::get_phase_message("parsing-sources", app.settings.tui_language);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let mut body = |app: &mut App| {
            terminal.draw(|frame| render(frame, app)).unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(120)
                .skip(3)
                .take(22)
                .flatten()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };

        app.set_background_loading(true);
        assert!(body(&mut app).contains(loading));
        app.current_tab = Tab::Usage;
        assert!(!body(&mut app).contains(loading));
        app.current_tab = Tab::Daily;
        app.set_background_loading(false);
        app.set_error(Some("old failure".into()));
        assert!(body(&mut app).contains("old failure"));

        app.set_background_loading(true);
        let retry = body(&mut app);
        assert!(retry.contains(loading));
        assert!(!retry.contains("old failure"));
        app.set_error(Some("new failure".into()));
        assert!(body(&mut app).contains("new failure"));
    }

    #[test]
    fn every_tab_renders_with_both_glyph_sets() {
        for glyphs in [Glyphs::unicode(), Glyphs::ascii_safe()] {
            for &tab in Tab::all() {
                let mut app = App::new_with_cached_data(TuiConfig::default(), None).unwrap();
                app.current_tab = tab;
                if tab == Tab::Usage {
                    // Exercise the localized empty state independently of the user's settings.
                    app.settings.tui_language = crate::tui::i18n::TuiLanguage::ZhCn;
                }
                app.glyphs = glyphs;
                app.terminal_width = 120;
                app.terminal_height = 40;

                let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
                terminal.draw(|frame| render(frame, &mut app)).unwrap();

                let rows = terminal.backend().buffer().content().chunks(120);
                for row in rows {
                    let rendered = row.iter().map(|cell| cell.symbol()).collect::<String>();
                    if glyphs.border.top_left == "+" {
                        assert_eq!(
                            UnicodeWidthStr::width(rendered.as_str()),
                            UnicodeWidthStr::width_cjk(rendered.as_str()),
                            "{tab:?} safe row changed width: {rendered:?}"
                        );
                    }
                }
                let top_left = terminal.backend().buffer()[(0, 0)].symbol();
                assert_eq!(top_left, glyphs.border.top_left, "{tab:?}");
            }
        }
    }
}
