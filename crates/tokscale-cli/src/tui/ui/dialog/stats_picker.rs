use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Paragraph};

use super::{DialogContent, DialogResult};
use crate::tui::i18n::{tr, MessageKey, TuiLanguage};
use crate::tui::stats::{GraphMetric, StatsPicker, StatsSelection};
use crate::tui::themes::Theme;
use crate::ui_glyphs::Glyphs;

const MAX_VISIBLE_CHOICES: usize = 10;

enum Choice {
    Metric(GraphMetric),
    All,
    Value(String),
}

pub(crate) struct StatsPickerDialog {
    picker: StatsPicker,
    selection: Rc<RefCell<StatsSelection>>,
    anchor: Option<Rect>,
    lang: TuiLanguage,
    choices: Vec<(String, Choice)>,
    query: String,
    selected: usize,
    visible_rows: Cell<usize>,
    clicked_scroll_start: Cell<Option<usize>>,
}

impl StatsPickerDialog {
    pub fn new(
        picker: StatsPicker,
        selection: Rc<RefCell<StatsSelection>>,
        anchor: Option<Rect>,
        lang: TuiLanguage,
        values: Vec<(String, String)>,
    ) -> Self {
        let choices: Vec<_> = if picker == StatsPicker::Metric {
            GraphMetric::ALL
                .into_iter()
                .map(|metric| (tr(lang, metric.label()).to_string(), Choice::Metric(metric)))
                .collect()
        } else {
            std::iter::once((tr(lang, MessageKey::StatsAll).to_string(), Choice::All))
                .chain(
                    values
                        .into_iter()
                        .map(|(id, label)| (label, Choice::Value(id))),
                )
                .collect()
        };
        let selected = choices.iter().position(|(_, choice)| {
            matches!(choice, Choice::Metric(metric) if *metric == selection.borrow().metric)
        }).unwrap_or(0);
        let visible_rows = Cell::new(choices.len().min(MAX_VISIBLE_CHOICES));
        Self {
            picker,
            selection,
            anchor,
            lang,
            choices,
            query: String::new(),
            selected,
            visible_rows,
            clicked_scroll_start: Cell::new(None),
        }
    }

    fn is_filter(&self) -> bool {
        self.picker != StatsPicker::Metric
    }

    fn filtered_choices(&self) -> impl Iterator<Item = &(String, Choice)> {
        let query = self.query.to_lowercase();
        self.choices.iter().filter(move |(label, choice)| {
            query.is_empty()
                || (!matches!(choice, Choice::All)
                    && (label.to_lowercase().contains(&query)
                        || matches!(choice, Choice::Value(id) if id.to_lowercase().contains(&query))))
        })
    }

    fn scroll_start(&self) -> usize {
        self.clicked_scroll_start.get().unwrap_or_else(|| {
            super::centered_scroll_start(
                self.selected,
                self.filtered_choices().count(),
                self.visible_rows.get(),
            )
        })
    }

    fn move_selection(&mut self, steps: isize) {
        self.clicked_scroll_start.set(None);
        self.selected = self
            .selected
            .saturating_add_signed(steps)
            .min(self.filtered_choices().count().saturating_sub(1));
    }

    fn choose(&self, index: usize) -> DialogResult {
        let Some((_, choice)) = self.filtered_choices().nth(index) else {
            return DialogResult::None;
        };
        let mut selection = self.selection.borrow_mut();
        if let Choice::Metric(metric) = choice {
            selection.metric = *metric;
            return DialogResult::Close;
        }

        let values = match self.picker {
            StatsPicker::Harness => &mut selection.filters.harnesses,
            StatsPicker::Model => &mut selection.filters.models,
            StatsPicker::Metric => unreachable!(),
        };
        match choice {
            Choice::All => values.clear(),
            Choice::Value(id) => {
                if !values.remove(id) {
                    values.insert(id.clone());
                }
            }
            Choice::Metric(_) => unreachable!(),
        }
        DialogResult::None
    }
}

impl DialogContent for StatsPickerDialog {
    fn anchor(&self) -> Option<Rect> {
        self.anchor
    }

    fn desired_size(&self, viewport: Rect) -> (u16, u16) {
        let chrome_rows = 2 + u16::from(self.is_filter());
        let rows = self.choices.len().min(MAX_VISIBLE_CHOICES) as u16;
        (
            viewport.width.min(42),
            viewport.height.min(chrome_rows + rows),
        )
    }

    fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme, glyphs: Glyphs) {
        let block = Block::default()
            .title(tr(self.lang, self.picker.label()))
            .borders(Borders::ALL)
            .border_set(glyphs.border)
            .border_style(Style::default().fg(theme.accent));
        let mut list = block.inner(area);
        frame.render_widget(block, area);

        if self.is_filter() && list.height > 0 {
            let text = if self.query.is_empty() {
                tr(self.lang, MessageKey::DialogFilterPlaceholder)
            } else {
                &self.query
            };
            frame.render_widget(
                Paragraph::new(text).style(theme.secondary_text_style()),
                Rect::new(list.x, list.y, list.width, 1),
            );
            list.y += 1;
            list.height -= 1;
        }

        if self.visible_rows.replace(list.height as usize) != list.height as usize {
            self.clicked_scroll_start.set(None);
        }
        let selection = self.selection.borrow();
        let values = match self.picker {
            StatsPicker::Harness => Some(&selection.filters.harnesses),
            StatsPicker::Model => Some(&selection.filters.models),
            StatsPicker::Metric => None,
        };

        let start = self.scroll_start();
        let mut choices = self.filtered_choices().peekable();
        if list.height > 0 && choices.peek().is_none() {
            frame.render_widget(
                Paragraph::new(tr(self.lang, MessageKey::DialogNoResults))
                    .style(Style::default().fg(theme.muted)),
                list,
            );
        }
        for (index, (label, choice)) in choices.skip(start).take(list.height as usize).enumerate() {
            let check = match choice {
                Choice::Metric(metric) if *metric == selection.metric => glyphs.selected_radio,
                Choice::Metric(_) => "   ",
                Choice::All if values.is_some_and(|values| values.is_empty()) => {
                    glyphs.selected_checkbox
                }
                Choice::Value(id) if values.is_some_and(|values| values.contains(id)) => {
                    glyphs.selected_checkbox
                }
                _ => "[ ]",
            };
            let style = if index + start == self.selected {
                theme.accent_control_style()
            } else {
                Style::default().fg(theme.foreground)
            };
            frame.render_widget(
                Paragraph::new(format!("{check} {label}")).style(style),
                Rect::new(list.x, list.y + index as u16, list.width, 1),
            );
        }
    }

    fn handle_key(&mut self, key: KeyCode) -> DialogResult {
        match key {
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::PageUp => self.move_selection(-(self.visible_rows.get() as isize)),
            KeyCode::PageDown => self.move_selection(self.visible_rows.get() as isize),
            KeyCode::Enter if self.visible_rows.get() > 0 => return self.choose(self.selected),
            KeyCode::Char(c) if self.is_filter() => {
                self.query.push(c);
                self.selected = 0;
                self.clicked_scroll_start.set(None);
            }
            KeyCode::Backspace if self.is_filter() => {
                self.query.pop();
                self.selected = 0;
                self.clicked_scroll_start.set(None);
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
                let start_y = area.y.saturating_add(1 + u16::from(self.is_filter()));
                let inner_x = area.x.saturating_add(1);
                if let Some(row) = event.row.checked_sub(start_y) {
                    if (row as usize) < self.visible_rows.get()
                        && (inner_x..area.right().saturating_sub(1)).contains(&event.column)
                    {
                        let start = self.scroll_start();
                        let index = start + row as usize;
                        if index < self.filtered_choices().count() {
                            self.selected = index;
                            self.clicked_scroll_start.set(Some(start));
                            return self.choose(index);
                        }
                    }
                }
            }
            _ => {}
        }
        DialogResult::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected_values(
        selection: &mut StatsSelection,
        picker: StatsPicker,
    ) -> &mut std::collections::BTreeSet<String> {
        match picker {
            StatsPicker::Harness => &mut selection.filters.harnesses,
            StatsPicker::Model => &mut selection.filters.models,
            StatsPicker::Metric => unreachable!(),
        }
    }

    #[test]
    fn confirming_a_reopened_metric_keeps_the_current_choice() {
        for metric in GraphMetric::ALL {
            let selection = Rc::new(RefCell::new(StatsSelection {
                metric,
                ..Default::default()
            }));
            let mut dialog = StatsPickerDialog::new(
                StatsPicker::Metric,
                Rc::clone(&selection),
                None,
                TuiLanguage::En,
                Vec::new(),
            );
            assert!(matches!(
                dialog.handle_key(KeyCode::Enter),
                DialogResult::Close
            ));
            assert_eq!(selection.borrow().metric, metric);
        }
    }

    #[test]
    fn keyboard_and_wheel_center_filtered_choices_and_clicks_use_the_visible_rows() {
        for kind in [StatsPicker::Model, StatsPicker::Harness] {
            let selection = Rc::new(RefCell::new(StatsSelection::default()));
            let mut picker = StatsPickerDialog::new(
                kind,
                Rc::clone(&selection),
                None,
                TuiLanguage::En,
                (0..20)
                    .map(|i| (i.to_string(), format!("Item {i}")))
                    .collect(),
            );
            let area = Rect::new(3, 4, 24, 8);
            picker.visible_rows.set(5);
            picker.handle_key(KeyCode::Char('i'));
            let mouse = |kind| MouseEvent {
                kind,
                column: 5,
                row: 8,
                modifiers: crossterm::event::KeyModifiers::NONE,
            };
            picker.handle_key(KeyCode::PageDown);
            assert_eq!((picker.selected, picker.scroll_start()), (5, 3));
            picker.handle_mouse(mouse(MouseEventKind::ScrollDown), area);
            assert_eq!((picker.selected, picker.scroll_start()), (6, 4));
            picker.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left)), area);
            assert!(selected_values(&mut selection.borrow_mut(), kind).contains("6"));
            picker.handle_mouse(mouse(MouseEventKind::ScrollUp), area);
            assert_eq!((picker.selected, picker.scroll_start()), (5, 3));
            picker.handle_key(KeyCode::PageUp);
            assert_eq!((picker.selected, picker.scroll_start()), (0, 0));
            for _ in 0..21 {
                picker.handle_key(KeyCode::Down);
            }
            assert_eq!((picker.selected, picker.scroll_start()), (19, 15));
        }
    }

    #[test]
    fn repeated_clicks_keep_the_same_choice_under_the_pointer() {
        use crate::tui::themes::ThemeName;
        use ratatui::{backend::TestBackend, Terminal};

        let selection = Rc::new(RefCell::new(StatsSelection::default()));
        let mut picker = StatsPickerDialog::new(
            StatsPicker::Model,
            Rc::clone(&selection),
            None,
            TuiLanguage::En,
            (1..=15)
                .map(|i| (i.to_string(), format!("Model {i}")))
                .collect(),
        );
        let theme = Theme::from_name_for_current_terminal(ThemeName::Blue);
        let area = Rect::new(0, 0, 42, 13);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>, picker: &StatsPickerDialog| {
            terminal
                .draw(|frame| picker.render(frame, area, &theme, Glyphs::ascii_safe()))
                .unwrap();
        };
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 11,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        draw(&mut terminal, &picker);
        picker.handle_mouse(click, area);
        assert_eq!(selection.borrow().filters.models, ["9".to_string()].into());
        draw(&mut terminal, &picker);
        picker.handle_mouse(click, area);
        assert!(selection.borrow().filters.models.is_empty());
    }

    #[test]
    fn resized_picker_keeps_the_confirmed_choice_visible() {
        use crate::tui::themes::ThemeName;
        use ratatui::{backend::TestBackend, Terminal};

        let selection = Rc::new(RefCell::new(StatsSelection::default()));
        let mut picker = StatsPickerDialog::new(
            StatsPicker::Model,
            Rc::clone(&selection),
            None,
            TuiLanguage::En,
            (1..=15)
                .map(|i| (format!("model-{i}"), format!("Model {i}")))
                .collect(),
        );
        let theme = Theme::from_name_for_current_terminal(ThemeName::Blue);
        let draw = |picker: &StatsPickerDialog, height| {
            let mut terminal = Terminal::new(TestBackend::new(42, height)).unwrap();
            terminal
                .draw(|frame| picker.render(frame, frame.area(), &theme, Glyphs::ascii_safe()))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        draw(&picker, 13);
        for _ in 0..9 {
            picker.handle_key(KeyCode::Down);
        }
        assert!(draw(&picker, 8).contains("Model 9"));
        picker.handle_key(KeyCode::Enter);
        assert_eq!(
            selection.borrow().filters.models,
            ["model-9".to_string()].into()
        );
        picker.handle_key(KeyCode::Char('z'));
        assert!(draw(&picker, 8).contains(tr(TuiLanguage::En, MessageKey::DialogNoResults)));
        picker.handle_key(KeyCode::Enter);
        assert!(selection.borrow().filters.models.contains("model-9"));
        picker.handle_key(KeyCode::Backspace);
        draw(&picker, 3);
        picker.handle_key(KeyCode::Enter);
        assert!(selection.borrow().filters.models.contains("model-9"));
    }

    #[test]
    fn searching_then_enter_toggles_first_match_without_clearing_existing_filters() {
        for picker in [StatsPicker::Harness, StatsPicker::Model] {
            let selection = Rc::new(RefCell::new(StatsSelection::default()));
            // Keep a previously selected value while searching for another.
            selected_values(&mut selection.borrow_mut(), picker).insert("pi".to_string());
            let mut dialog = StatsPickerDialog::new(
                picker,
                Rc::clone(&selection),
                None,
                TuiLanguage::En,
                vec![
                    ("pi".to_string(), "Pi".to_string()),
                    ("codex".to_string(), "Codex".to_string()),
                ],
            );
            for c in "cod".chars() {
                dialog.handle_key(KeyCode::Char(c));
            }
            dialog.handle_key(KeyCode::Enter);
            let expected =
                std::collections::BTreeSet::from(["pi".to_string(), "codex".to_string()]);
            assert_eq!(
                *selected_values(&mut selection.borrow_mut(), picker),
                expected
            );

            dialog.handle_key(KeyCode::Char('z'));
            assert_eq!(dialog.filtered_choices().count(), 0);
            dialog.handle_key(KeyCode::Enter);
            assert_eq!(
                *selected_values(&mut selection.borrow_mut(), picker),
                expected
            );

            for _ in 0..4 {
                dialog.handle_key(KeyCode::Backspace);
            }
            dialog.handle_key(KeyCode::Enter);
            assert!(selected_values(&mut selection.borrow_mut(), picker).is_empty());
        }
    }
}
