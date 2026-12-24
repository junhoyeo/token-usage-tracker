use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use clap::ValueEnum;
use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Alignment, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame,
};

use crate::tui::client_ui;
use crate::tui::themes::Theme;
use crate::ui_glyphs::Glyphs;
use crate::ClientFilter;

use super::{line_at, picker_sections, DialogContent, DialogResult};

const HEADER_HEIGHT: u16 = 2;

/// Hotkey assigned to the Synthetic option in the dialog.
///
/// `'n'` is reserved here for Synthetic so it does not collide with any
/// real client hotkey in [`crate::tui::client_ui::CLIENT_UI`]. The toggle
/// path checks `client_ui::from_hotkey` first, so any future client that
/// also wants `'n'` would silently shadow Synthetic — keep this value in
/// sync with the client hotkey table.
const SYNTHETIC_HOTKEY: char = 'n';

/// TUI dialog that lets the user toggle which clients (and Synthetic) are
/// included in reports. Backed by the same unified
/// `Rc<RefCell<HashSet<ClientFilter>>>` the rest of the app sees, so
/// toggles propagate without a separate sync step.
pub struct ClientPickerDialog {
    /// Every selectable filter in the same order they appear on screen.
    /// Mirrors `ClientFilter::value_variants()` so the listing order is
    /// the canonical chronological order across the whole CLI/TUI.
    sources: Vec<ClientFilter>,
    enabled: Rc<RefCell<HashSet<ClientFilter>>>,
    needs_reload: Rc<RefCell<bool>>,
    selected: usize,
    filter: String,
    searching: bool,
    /// Indices into `sources` that match the current type-to-filter
    /// substring. `selected` indexes into this vec, not into `sources`.
    filtered_indices: Vec<usize>,
    /// Holds the list still after a click, so clicking again in the same place
    /// hits the same source instead of the one the cursor re-centered under it.
    clicked_scroll_start: Option<usize>,
    lang: crate::tui::i18n::TuiLanguage,
}

impl ClientPickerDialog {
    pub fn new(
        enabled: Rc<RefCell<HashSet<ClientFilter>>>,
        needs_reload: Rc<RefCell<bool>>,
        lang: crate::tui::i18n::TuiLanguage,
    ) -> Self {
        let sources: Vec<ClientFilter> = ClientFilter::value_variants().to_vec();
        let filtered_indices: Vec<usize> = (0..sources.len()).collect();
        Self {
            sources,
            enabled,
            needs_reload,
            selected: 0,
            filter: String::new(),
            searching: false,
            filtered_indices,
            clicked_scroll_start: None,
            lang,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        self.clicked_scroll_start = None;
        let last = self.filtered_indices.len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(delta).min(last);
    }

    fn scroll_start(&self, visible_height: usize) -> usize {
        let len = self.filtered_indices.len();
        match self.clicked_scroll_start {
            Some(start) => start.min(len.saturating_sub(visible_height)),
            None => super::centered_scroll_start(self.selected, len, visible_height),
        }
    }

    /// Toggle the currently highlighted source. Refuses to disable the
    /// last enabled source (downstream code assumes at least one
    /// filter is active when the picker is in use).
    fn toggle_selected(&mut self) {
        if let Some(&idx) = self.filtered_indices.get(self.selected) {
            self.toggle(self.sources[idx]);
        }
    }

    fn toggle(&self, client: ClientFilter) {
        let mut enabled = self.enabled.borrow_mut();
        let total = enabled.len();
        let is_enabled = enabled.contains(&client);

        if is_enabled && total > 1 {
            enabled.remove(&client);
            *self.needs_reload.borrow_mut() = true;
        } else if !is_enabled {
            enabled.insert(client);
            *self.needs_reload.borrow_mut() = true;
        }
        // Refusing to disable the last source is intentional: an empty
        // filter set would mean "scan nothing", which is never what the
        // user wants from this dialog.
    }

    fn rebuild_filter(&mut self) {
        self.clicked_scroll_start = None;
        let needle = self.filter.to_lowercase();
        if needle.is_empty() {
            self.filtered_indices = (0..self.sources.len()).collect();
        } else {
            self.filtered_indices = self
                .sources
                .iter()
                .enumerate()
                .filter(|(_, c)| display_name(**c).to_lowercase().contains(&needle))
                .map(|(i, _)| i)
                .collect();
        }
        if self.selected >= self.filtered_indices.len() {
            self.selected = 0;
        }
    }
}

impl DialogContent for ClientPickerDialog {
    fn desired_size(&self, viewport: Rect) -> (u16, u16) {
        let width = 50u16.min(viewport.width.saturating_sub(4));
        let height = 18u16.min(viewport.height.saturating_sub(4));
        (width, height)
    }

    fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme, glyphs: Glyphs) {
        use crate::tui::i18n::{tr, tr_with_glyphs, MessageKey};
        let block = Block::default()
            .title(tr(self.lang, MessageKey::ClientDialogTitle))
            .borders(Borders::ALL)
            .border_set(glyphs.border)
            .border_style(Style::default().fg(theme.accent));
        frame.render_widget(block, area);

        let rows = picker_sections(area, HEADER_HEIGHT);

        let placeholder = tr(self.lang, MessageKey::DialogFilterPlaceholder);
        let filter_text = if !self.searching {
            Span::styled(
                format!("[/] {placeholder}"),
                Style::default().fg(theme.muted),
            )
        } else if self.filter.is_empty() {
            Span::styled(placeholder, theme.accent_control_style())
        } else {
            Span::styled(&self.filter, theme.accent_control_style())
        };
        let filter_line = Paragraph::new(Line::from(vec![
            Span::styled(
                tr(self.lang, MessageKey::DialogFilterLabel),
                Style::default().fg(theme.accent),
            ),
            filter_text,
        ]));
        frame.render_widget(filter_line, rows[0]);

        let divider = Paragraph::new("-".repeat(rows[1].width as usize))
            .style(Style::default().fg(theme.border));
        frame.render_widget(divider, rows[1]);

        let list_area = rows[2];
        let visible_height = list_area.height as usize;
        let scroll = self.scroll_start(visible_height);
        let mut items: Vec<ListItem> = Vec::new();
        for (flat_idx, &idx) in self
            .filtered_indices
            .iter()
            .enumerate()
            .skip(scroll)
            .take(visible_height)
        {
            let source = self.sources[idx];
            let is_selected = flat_idx == self.selected;
            let is_enabled = self.enabled.borrow().contains(&source);

            let checkbox = if is_enabled {
                glyphs.selected_checkbox
            } else {
                "[ ]"
            };
            let key_hint = format!("[{}]", hotkey(source));
            let name = display_name(source);

            let usable = list_area.width.saturating_sub(4) as usize;
            let left = format!("{} {} {}", checkbox, key_hint, name);
            let padding = usable.saturating_sub(left.chars().count());

            let base_style = if is_selected {
                theme.accent_control_style().add_modifier(Modifier::BOLD)
            } else if is_enabled {
                Style::default().fg(theme.foreground)
            } else {
                Style::default().fg(theme.muted)
            };

            items.push(ListItem::new(Line::from(vec![
                Span::styled(format!("  {}", left), base_style),
                Span::styled(" ".repeat(padding), base_style),
            ])));
        }

        if items.is_empty() {
            items.push(ListItem::new(Line::from(Span::styled(
                format!("  {}", tr(self.lang, MessageKey::DialogNoResults)),
                Style::default().fg(theme.muted),
            ))));
        }

        frame.render_widget(List::new(items), list_area);

        let hint_text = if self.searching {
            let back = tr(self.lang, MessageKey::HelpBack);
            let separator = glyphs.spaced_separator;
            format!(
                "{}{separator}Enter{separator}{back}",
                glyphs.vertical_navigation
            )
        } else {
            tr_with_glyphs(self.lang, MessageKey::ClientDialogHint, glyphs)
        };
        let hint = Paragraph::new(hint_text)
            .alignment(Alignment::Center)
            .style(Style::default().fg(theme.muted));
        frame.render_widget(hint, rows[3]);
    }

    fn handle_key(&mut self, key: KeyCode) -> DialogResult {
        match key {
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Enter => self.toggle_selected(),
            KeyCode::Char('/') if !self.searching => self.searching = true,
            KeyCode::Backspace if self.searching => {
                let previous = self.filtered_indices.get(self.selected).copied();
                self.filter.pop();
                self.rebuild_filter();
                self.selected = previous
                    .and_then(|idx| self.filtered_indices.iter().position(|&item| item == idx))
                    .unwrap_or(0);
            }
            KeyCode::Char(c) if self.searching => {
                self.filter.push(c);
                self.selected = 0;
                self.rebuild_filter();
            }
            KeyCode::Char(' ') => self.toggle_selected(),
            KeyCode::Char(c) => {
                if let Some(client_id) = client_ui::from_hotkey(c) {
                    self.toggle(ClientFilter::from_client_id(client_id));
                } else if c == SYNTHETIC_HOTKEY {
                    self.toggle(ClientFilter::Synthetic);
                }
            }
            _ => {}
        }
        DialogResult::None
    }

    fn handle_mouse(&mut self, event: MouseEvent, area: Rect) -> DialogResult {
        match event.kind {
            MouseEventKind::ScrollUp => self.move_selection(-1),
            MouseEventKind::ScrollDown => self.move_selection(1),
            MouseEventKind::Down(MouseButton::Left) => {
                let sections = picker_sections(area, HEADER_HEIGHT);
                if line_at(sections[0], event).is_some() {
                    self.searching = true;
                } else if let Some(line) = line_at(sections[2], event) {
                    let start = self.scroll_start(usize::from(sections[2].height));
                    if start + line < self.filtered_indices.len() {
                        self.selected = start + line;
                        self.clicked_scroll_start = Some(start);
                        self.toggle_selected();
                    }
                }
            }
            _ => {}
        }
        DialogResult::None
    }

    fn handle_escape(&mut self) -> DialogResult {
        if !self.searching {
            return DialogResult::Close;
        }
        self.searching = false;
        self.selected = self
            .filtered_indices
            .get(self.selected)
            .copied()
            .unwrap_or(0);
        self.filter.clear();
        self.rebuild_filter();
        DialogResult::None
    }
}

/// Display name for a `ClientFilter` row in the picker. Delegates to the
/// existing `client_ui` registry for `ClientId`-backed variants and adds
/// the meta-client label for `Synthetic`.
fn display_name(client: ClientFilter) -> &'static str {
    match client.to_client_id() {
        Some(id) => client_ui::display_name(id),
        None => "Synthetic",
    }
}

/// Hotkey for a `ClientFilter` row. Mirrors `display_name`'s split.
fn hotkey(client: ClientFilter) -> char {
    match client.to_client_id() {
        Some(id) => client_ui::hotkey(id),
        None => SYNTHETIC_HOTKEY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::i18n::TuiLanguage;

    #[test]
    fn clicking_a_source_twice_toggles_that_source_back() {
        let area = Rect::new(0, 0, 50, 18);
        let enabled = Rc::new(RefCell::new(ClientFilter::default_set()));
        let needs_reload = Rc::new(RefCell::new(false));
        let mut picker = ClientPickerDialog::new(
            Rc::clone(&enabled),
            Rc::clone(&needs_reload),
            TuiLanguage::En,
        );
        // Mid-list, where the view follows the cursor.
        picker.move_selection(30);
        let target = picker.sources[34];
        let before = enabled.borrow().clone();
        let click = super::super::tests::click_on(&picker, area, display_name(target));

        picker.handle_mouse(click, area);
        assert!(!enabled.borrow().contains(&target));
        assert!(*needs_reload.borrow());
        picker.handle_mouse(click, area);
        assert_eq!(*enabled.borrow(), before);

        // The wheel moves the cursor and lets the view follow it again.
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            ..click
        };
        picker.handle_mouse(wheel, area);
        assert_eq!(picker.selected, 35);

        let filter = super::super::tests::click_on(&picker, area, "[/]");
        picker.handle_mouse(filter, area);
        assert!(picker.searching);
    }

    #[test]
    fn slash_focuses_search_and_escape_restores_the_original_hotkeys() {
        let command_code = ClientFilter::from_client_id(client_ui::from_hotkey('d').unwrap());
        let deepseek = ClientFilter::from_client_id(tokscale_core::ClientId::Dsh);
        let enabled = Rc::new(RefCell::new(HashSet::from([command_code, deepseek])));
        let needs_reload = Rc::new(RefCell::new(false));
        let mut picker = ClientPickerDialog::new(
            Rc::clone(&enabled),
            Rc::clone(&needs_reload),
            TuiLanguage::En,
        );

        picker.handle_key(KeyCode::Char('/'));
        for c in "deepseek harness".chars() {
            picker.handle_key(KeyCode::Char(c));
        }

        assert_eq!(picker.filter, "deepseek harness");
        assert_eq!(picker.filtered_indices.len(), 1);
        assert_eq!(picker.sources[picker.filtered_indices[0]], deepseek);
        assert!(enabled.borrow().contains(&command_code));
        assert!(!*needs_reload.borrow());

        assert!(matches!(picker.handle_escape(), DialogResult::None));
        assert!(!picker.searching);
        assert!(picker.filter.is_empty());
        assert_eq!(
            picker.sources[picker.filtered_indices[picker.selected]],
            deepseek
        );

        picker.handle_key(KeyCode::Char('d'));
        assert!(!enabled.borrow().contains(&command_code));
        assert!(*needs_reload.borrow());
        assert!(matches!(picker.handle_escape(), DialogResult::Close));
    }
    #[test]
    fn substring_matches_can_be_toggled_with_arrows_and_enter() {
        let claude = ClientFilter::from_client_id(tokscale_core::ClientId::Claude);
        let command = ClientFilter::from_client_id(client_ui::from_hotkey('d').unwrap());
        let codex = ClientFilter::from_client_id(tokscale_core::ClientId::Codex);
        let enabled = Rc::new(RefCell::new(HashSet::from([codex, claude])));
        let mut picker = ClientPickerDialog::new(
            Rc::clone(&enabled),
            Rc::new(RefCell::new(false)),
            TuiLanguage::En,
        );

        picker.handle_key(KeyCode::Char('/'));
        for c in "CoD".chars() {
            picker.handle_key(KeyCode::Char(c));
        }
        let matches: Vec<_> = picker
            .filtered_indices
            .iter()
            .map(|&idx| picker.sources[idx])
            .collect();
        assert!(matches.contains(&claude));
        assert!(matches.contains(&command));
        assert!(matches.contains(&codex));

        for target in [command, claude] {
            let row = matches.iter().position(|&item| item == target).unwrap();
            for _ in picker.selected..row {
                picker.handle_key(KeyCode::Down);
            }
            for _ in row..picker.selected {
                picker.handle_key(KeyCode::Up);
            }
            picker.handle_key(KeyCode::Enter);
        }

        assert_eq!(*enabled.borrow(), HashSet::from([codex, command]));
        assert_eq!(picker.filter, "CoD");
        assert!(picker.searching);
    }

    #[test]
    fn backspace_preserves_the_highlighted_source_when_matches_expand() {
        let enabled = Rc::new(RefCell::new(HashSet::from([ClientFilter::Claude])));
        let mut picker = ClientPickerDialog::new(
            Rc::clone(&enabled),
            Rc::new(RefCell::new(false)),
            TuiLanguage::En,
        );
        picker.handle_key(KeyCode::Char('/'));
        for c in "codex".chars() {
            picker.handle_key(KeyCode::Char(c));
        }
        for _ in 0..5 {
            picker.handle_key(KeyCode::Backspace);
        }
        picker.handle_key(KeyCode::Enter);
        assert_eq!(
            *enabled.borrow(),
            HashSet::from([ClientFilter::Claude, ClientFilter::Codex])
        );
    }

    #[test]
    fn selection_stays_centered_until_the_list_reaches_an_edge() {
        let mut picker = ClientPickerDialog::new(
            Rc::new(RefCell::new(HashSet::new())),
            Rc::new(RefCell::new(false)),
            TuiLanguage::En,
        );
        picker.filtered_indices.truncate(12);

        for (selected, expected_scroll) in
            [0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 7, 7].into_iter().enumerate()
        {
            assert_eq!(picker.selected, selected);
            assert_eq!(picker.scroll_start(5), expected_scroll);
            picker.handle_key(KeyCode::Down);
        }
        assert_eq!(picker.selected, 11);
        assert_eq!(picker.scroll_start(20), 0);
        for _ in 0..13 {
            picker.handle_key(KeyCode::Up);
        }
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.scroll_start(5), 0);
    }
}
