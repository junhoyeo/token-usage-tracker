use std::cell::RefCell;
use std::rc::Rc;

use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Alignment, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::tui::i18n::{tr, tr_with_glyphs, MessageKey, TuiLanguage};
use crate::tui::themes::Theme;
use crate::ui_glyphs::Glyphs;

use super::{line_at, picker_sections, DialogContent, DialogResult};

const HEADER_HEIGHT: u16 = 1;

pub struct LanguagePickerDialog {
    options: Vec<TuiLanguage>,
    selected: Rc<RefCell<TuiLanguage>>,
    needs_save: Rc<RefCell<bool>>,
    cursor: usize,
}

impl LanguagePickerDialog {
    pub fn new(selected: Rc<RefCell<TuiLanguage>>, needs_save: Rc<RefCell<bool>>) -> Self {
        let initial = *selected.borrow();
        let options = TuiLanguage::ALL.to_vec();
        let cursor = options.iter().position(|l| *l == initial).unwrap_or(0);

        Self {
            options,
            selected,
            needs_save,
            cursor,
        }
    }

    fn scroll_start(&self, list: Rect) -> usize {
        let visible = usize::from(list.height);
        super::centered_scroll_start(self.cursor, self.options.len(), visible)
    }

    fn select_current(&mut self) {
        let new_val = self.options[self.cursor];
        *self.selected.borrow_mut() = new_val;
        *self.needs_save.borrow_mut() = true;
    }
}

impl DialogContent for LanguagePickerDialog {
    fn desired_size(&self, viewport: Rect) -> (u16, u16) {
        let width = 48u16.min(viewport.width.saturating_sub(4));
        let height = 15u16.min(viewport.height.saturating_sub(4));
        (width, height)
    }

    fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme, glyphs: Glyphs) {
        let current_lang = *self.selected.borrow();
        let title = tr(current_lang, MessageKey::LanguageDialogTitle);
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_set(glyphs.border)
            .border_style(Style::default().fg(theme.accent));
        frame.render_widget(block, area);

        let rows = picker_sections(area, HEADER_HEIGHT);

        let header = Paragraph::new(Line::from(vec![
            Span::styled(
                tr(current_lang, MessageKey::DialogCurrentLabel),
                Style::default().fg(theme.muted),
            ),
            Span::styled(
                format!("{} ({})", current_lang.native_name(), current_lang.code()),
                Style::default().fg(theme.accent),
            ),
        ]));
        frame.render_widget(header, rows[0]);

        let divider = Paragraph::new("-".repeat(rows[1].width as usize))
            .style(Style::default().fg(theme.border));
        frame.render_widget(divider, rows[1]);

        let list_area = rows[2];
        let mut items: Vec<ListItem> = Vec::new();

        for (i, &lang) in self
            .options
            .iter()
            .enumerate()
            .skip(self.scroll_start(list_area))
        {
            let is_cursor = i == self.cursor;
            let is_active = current_lang == lang;

            let radio = if is_active {
                glyphs.selected_radio
            } else {
                "( )"
            };
            let left = format!("{} {} [{}]", radio, lang.native_name(), lang.code());
            let usable = list_area.width.saturating_sub(4) as usize;

            let base_style = if is_cursor {
                theme.accent_control_style().add_modifier(Modifier::BOLD)
            } else if is_active {
                Style::default().fg(theme.foreground)
            } else {
                Style::default().fg(theme.muted)
            };

            let str_width = UnicodeWidthStr::width(left.as_str());
            let padding = usable.saturating_sub(str_width);

            items.push(ListItem::new(Line::from(vec![
                Span::styled(format!("  {}", left), base_style),
                Span::styled(" ".repeat(padding), base_style),
            ])));
        }

        frame.render_widget(List::new(items), list_area);

        let hint_text = tr_with_glyphs(current_lang, MessageKey::LanguageDialogHint, glyphs);
        let hint = Paragraph::new(hint_text)
            .alignment(Alignment::Center)
            .style(Style::default().fg(theme.muted));
        frame.render_widget(hint, rows[3]);
    }

    // Esc cancellation is handled directly by `DialogStack::handle_key`,
    // which closes the dialog without invoking select_current().
    fn handle_key(&mut self, key: KeyCode) -> DialogResult {
        match key {
            KeyCode::Up => {
                if self.cursor == 0 {
                    self.cursor = self.options.len() - 1;
                } else {
                    self.cursor -= 1;
                }
                DialogResult::None
            }
            KeyCode::Down => {
                self.cursor = (self.cursor + 1) % self.options.len();
                DialogResult::None
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                self.select_current();
                DialogResult::Close
            }
            _ => DialogResult::None,
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent, area: Rect) -> DialogResult {
        match event.kind {
            MouseEventKind::ScrollUp => self.handle_key(KeyCode::Up),
            MouseEventKind::ScrollDown => self.handle_key(KeyCode::Down),
            MouseEventKind::Down(MouseButton::Left) => {
                let list = picker_sections(area, HEADER_HEIGHT)[2];
                match line_at(list, event).map(|line| self.scroll_start(list) + line) {
                    Some(option) if option < self.options.len() => {
                        self.cursor = option;
                        self.select_current();
                        DialogResult::Close
                    }
                    _ => DialogResult::None,
                }
            }
            _ => DialogResult::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_scroll_reveals_clickable_languages_in_short_terminals() {
        let area = Rect::new(0, 0, 48, 8);
        let selected = Rc::new(RefCell::new(TuiLanguage::En));
        let mut dialog = LanguagePickerDialog::new(selected.clone(), Rc::new(RefCell::new(false)));
        let mut wheel = super::super::tests::click_on(&dialog, area, "---");
        wheel.kind = MouseEventKind::ScrollUp;
        dialog.handle_mouse(wheel, area);
        let click = super::super::tests::click_on(&dialog, area, TuiLanguage::Fr.native_name());
        dialog.handle_mouse(click, area);
        assert_eq!(*selected.borrow(), TuiLanguage::Fr);
    }

    #[test]
    fn clicking_a_language_chooses_it() {
        let area = Rect::new(0, 0, 48, 15);
        let selected = Rc::new(RefCell::new(TuiLanguage::En));
        let needs_save = Rc::new(RefCell::new(false));
        let mut dialog = LanguagePickerDialog::new(selected.clone(), needs_save.clone());
        let click = super::super::tests::click_on(&dialog, area, TuiLanguage::Fr.native_name());
        assert!(matches!(
            dialog.handle_mouse(click, area),
            DialogResult::Close
        ));
        assert_eq!(*selected.borrow(), TuiLanguage::Fr);
        assert!(*needs_save.borrow());
    }
}
