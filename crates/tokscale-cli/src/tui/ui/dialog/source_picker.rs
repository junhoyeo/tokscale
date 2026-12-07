use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use clap::ValueEnum;
use crossterm::event::KeyCode;
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame,
};

use crate::tui::client_ui;
use crate::tui::themes::Theme;
use crate::ui_glyphs::Glyphs;
use crate::ClientFilter;

use super::{DialogContent, DialogResult};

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
            lang,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.filtered_indices.is_empty() {
            self.selected = 0;
            return;
        }
        let max = self.filtered_indices.len() as isize;
        let mut next = self.selected as isize + delta;
        if next < 0 {
            next = max - 1;
        } else if next >= max {
            next = 0;
        }
        self.selected = next as usize;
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
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2),
                Constraint::Length(1),
                Constraint::Min(3),
                Constraint::Length(1),
            ])
            .split(inner);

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
        let scroll = if self.selected >= visible_height && visible_height > 0 {
            self.selected.saturating_sub(visible_height - 1)
        } else {
            0
        };

        let mut items: Vec<ListItem> = Vec::new();
        for (flat_idx, &idx) in self.filtered_indices.iter().enumerate() {
            if flat_idx < scroll {
                continue;
            }
            if items.len() >= visible_height {
                break;
            }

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
            tr(self.lang, MessageKey::HelpBack).to_string()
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
                self.filter.pop();
                self.rebuild_filter();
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
}
