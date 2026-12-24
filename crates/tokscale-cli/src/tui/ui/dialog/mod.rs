pub mod confirm;
pub mod group_by_picker;
pub mod language_picker;
pub mod overlay;
pub mod session_detail;
pub mod source_picker;
pub mod stack;
mod stats_picker;

use std::rc::Rc;

use crossterm::event::{KeyCode, MouseEvent};
use ratatui::{
    layout::{Constraint, Layout, Position, Rect},
    Frame,
};

use crate::tui::themes::Theme;
use crate::ui_glyphs::Glyphs;

pub use confirm::ConfirmDialog;
pub use group_by_picker::GroupByPickerDialog;
pub use language_picker::LanguagePickerDialog;
pub use session_detail::SessionDetailDialog;
pub use source_picker::ClientPickerDialog;
pub use stack::DialogStack;
pub(crate) use stats_picker::StatsPickerDialog;

/// Keep the cursor in the middle until the viewport reaches either end.
fn centered_scroll_start(selected: usize, total: usize, rows: usize) -> usize {
    selected
        .saturating_sub(rows.saturating_sub(1) / 2)
        .min(total.saturating_sub(rows))
}

/// Header, divider, option list and hint rows of a bordered picker.
fn picker_sections(area: Rect, header_height: u16) -> Rc<[Rect]> {
    Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .split(ratatui::widgets::Block::bordered().inner(area))
}

/// The line of `list` under the pointer.
fn line_at(list: Rect, event: MouseEvent) -> Option<usize> {
    list.contains(Position::new(event.column, event.row))
        .then(|| usize::from(event.row - list.y))
}

/// Result of handling a dialog event
pub enum DialogResult {
    /// No action, continue showing dialog
    None,
    /// Close the current dialog
    Close,
    /// Persist the display preference selected in the session inspector.
    SetCacheMetric(crate::tui::settings::CacheMetric),
    /// Replace the current dialog with a new one
    #[allow(dead_code)]
    Replace(Box<dyn DialogContent>),
}

/// Trait for dialog content that can be rendered and handle events
pub trait DialogContent {
    /// Anchor an inline picker to the control that opened it.
    fn anchor(&self) -> Option<Rect> {
        None
    }

    /// Return the desired (width, height) for the dialog
    fn desired_size(&self, viewport: Rect) -> (u16, u16);

    /// Render the dialog content within the given area
    fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme, glyphs: Glyphs);

    /// Handle a key event, return the result
    fn handle_key(&mut self, _key: KeyCode) -> DialogResult {
        DialogResult::None
    }

    /// Close the dialog by default, or leave its active input mode first.
    fn handle_escape(&mut self) -> DialogResult {
        DialogResult::Close
    }

    /// Handle a mouse event, return the result
    fn handle_mouse(&mut self, _event: MouseEvent, _area: Rect) -> DialogResult {
        DialogResult::None
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::rc::Rc;

    use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
    use ratatui::{backend::TestBackend, Terminal};
    use tokscale_core::GroupBy;
    use unicode_width::UnicodeWidthStr;

    use super::*;
    use crate::tui::i18n::TuiLanguage;
    use crate::tui::themes::{Theme, ThemeName};
    use crate::ClientFilter;

    /// Draw `dialog` and return where `needle` appears, as a left click.
    pub(super) fn click_on(dialog: &dyn DialogContent, area: Rect, needle: &str) -> MouseEvent {
        let theme = Theme::from_name_for_current_terminal(ThemeName::Blue);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        terminal
            .draw(|frame| dialog.render(frame, area, &theme, Glyphs::unicode()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        for row in area.top()..area.bottom() {
            for column in area.left()..area.right() {
                let text: String = (column..area.right())
                    .map(|x| buffer[(x, row)].symbol())
                    .collect();
                if text.starts_with(needle) {
                    return MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column,
                        row,
                        modifiers: KeyModifiers::NONE,
                    };
                }
            }
        }
        panic!("{needle:?} is not on screen");
    }

    fn assert_chrome_rows_are_width_stable(name: &str, dialog: &dyn DialogContent) {
        let width = 60;
        let height = 20;
        let theme = Theme::from_name_for_current_terminal(ThemeName::Blue);
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| dialog.render(frame, frame.area(), &theme, Glyphs::ascii_safe()))
            .unwrap();

        let mut checked_rows = 0;
        for row in terminal.backend().buffer().content().chunks(width as usize) {
            let rendered = row.iter().map(|cell| cell.symbol()).collect::<String>();
            if rendered.chars().any(|ch| "●↑↓•*▴▾◂▸∙".contains(ch)) {
                checked_rows += 1;
                assert_eq!(
                    UnicodeWidthStr::width(rendered.as_str()),
                    UnicodeWidthStr::width_cjk(rendered.as_str()),
                    "{name} chrome width changed in a CJK locale: {rendered:?}"
                );
            }
        }
        assert!(
            checked_rows >= 2,
            "{name} did not render its marker and hint"
        );
    }

    fn assert_unicode_dialog_restores_chrome(name: &str, dialog: &dyn DialogContent) {
        let width = 60;
        let theme = Theme::from_name_for_current_terminal(ThemeName::Blue);
        let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
        terminal
            .draw(|frame| dialog.render(frame, frame.area(), &theme, Glyphs::unicode()))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("┌"), "{name}: {rendered}");
        assert!(rendered.contains("●"), "{name}: {rendered}");
        assert!(rendered.contains("↑↓"), "{name}: {rendered}");
        assert!(rendered.contains("•"), "{name}: {rendered}");
    }

    #[test]
    fn picker_chrome_has_the_same_width_in_cjk_locales() {
        for lang in TuiLanguage::ALL {
            let language = LanguagePickerDialog::new(
                Rc::new(RefCell::new(lang)),
                Rc::new(RefCell::new(false)),
            );
            assert_chrome_rows_are_width_stable(
                &format!("language picker ({})", lang.code()),
                &language,
            );
            assert_unicode_dialog_restores_chrome(
                &format!("language picker ({})", lang.code()),
                &language,
            );

            let group_by = GroupByPickerDialog::new(
                Rc::new(RefCell::new(GroupBy::ClientModel)),
                Rc::new(RefCell::new(false)),
                lang,
            );
            assert_chrome_rows_are_width_stable(
                &format!("group-by picker ({})", lang.code()),
                &group_by,
            );
            assert_unicode_dialog_restores_chrome(
                &format!("group-by picker ({})", lang.code()),
                &group_by,
            );

            let clients = ClientPickerDialog::new(
                Rc::new(RefCell::new(HashSet::from([ClientFilter::Claude]))),
                Rc::new(RefCell::new(false)),
                lang,
            );
            assert_chrome_rows_are_width_stable(
                &format!("client picker ({})", lang.code()),
                &clients,
            );
            assert_unicode_dialog_restores_chrome(
                &format!("client picker ({})", lang.code()),
                &clients,
            );
        }
    }
}
