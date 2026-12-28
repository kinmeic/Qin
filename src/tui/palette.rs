use super::*;

pub(super) const COMMANDS: &[(&str, &str)] = &[
    ("/help", "Show keyboard shortcuts"),
    ("/status", "Inspect the current session"),
    ("/new", "Start a new session"),
    ("/exit", "Leave Qin"),
];

#[derive(Default)]
pub(super) struct Palette {
    pub search: Option<String>,
    pub selected: usize,
    dismissed: bool,
}

impl App {
    pub(super) fn choices(&self) -> Vec<&str> {
        if let Some(query) = &self.palette.search {
            let query = query.to_lowercase();
            return self
                .input_history
                .iter()
                .rev()
                .filter(|item| item.to_lowercase().contains(&query))
                .map(String::as_str)
                .collect();
        }
        if self.palette.dismissed || !self.input.starts_with('/') {
            return Vec::new();
        }
        COMMANDS
            .iter()
            .map(|&(name, _)| name)
            .filter(|name| name.starts_with(&self.input))
            .collect()
    }

    pub(super) fn palette_key(&mut self, key: KeyEvent) -> bool {
        let searching = self.palette.search.is_some();
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r') {
            if !searching {
                self.palette = Palette {
                    search: Some(String::new()),
                    ..Palette::default()
                };
                return true;
            }
            self.palette.selected = (self.palette.selected + 1) % self.choices().len().max(1);
            return true;
        }
        let choices = self.choices();
        let len = choices.len();
        if !searching && len == 0 {
            return false;
        }
        let selected = self.palette.selected;
        match key.code {
            KeyCode::Esc => {
                self.palette = Palette {
                    dismissed: true,
                    ..Palette::default()
                }
            }
            KeyCode::Up if len > 0 => self.palette.selected = (selected + len - 1) % len,
            KeyCode::Down if len > 0 => self.palette.selected = (selected + 1) % len,
            KeyCode::Enter
                if !searching
                    && (key.modifiers.contains(KeyModifiers::SHIFT)
                        || choices.contains(&self.input.as_str())) =>
            {
                return false;
            }
            KeyCode::Tab | KeyCode::Enter => {
                if let Some(choice) = choices.get(selected) {
                    let text = (*choice).to_owned();
                    self.set_input(text);
                    self.palette.dismissed = true;
                }
            }
            _ if searching => {
                let query = self.palette.search.as_mut().unwrap();
                match key.code {
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.palette = Palette::default();
                        return false;
                    }
                    KeyCode::Char(c)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
                            && !c.is_control() =>
                    {
                        query.push(c)
                    }
                    KeyCode::Backspace => {
                        let end = query
                            .grapheme_indices(true)
                            .next_back()
                            .map_or(0, |(i, _)| i);
                        query.truncate(end);
                    }
                    _ => {}
                }
                self.palette.selected = 0;
            }
            _ => return false,
        }
        true
    }
}

pub(super) fn render(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let choices = app.choices();
    let query = app.palette.search.as_deref();
    if choices.is_empty() && query.is_none() {
        return;
    }
    let height = area.height.min(1 + choices.len().clamp(1, 5) as u16);
    let panel = Rect::new(area.x, area.bottom() - height, area.width, height);
    let selected = app.palette.selected;
    let count = height.saturating_sub(1) as usize;
    let start = (selected + 1).saturating_sub(count);
    let title = query.map_or_else(
        || "  Commands".to_string(),
        |q| format!("  Search history  ›  {q}▏"),
    );
    let mut rows = vec![Line::styled(title, Style::default().fg(Color::Cyan).bold())];
    if choices.is_empty() {
        rows.push(Line::raw("  No matching prompts"));
    }
    for (i, item) in choices.iter().enumerate().skip(start).take(count) {
        let label = if query.is_some() {
            qin_event::sanitize_terminal(&qin_event::redact(item)).replace(['\n', '\t'], " ")
        } else {
            let detail = COMMANDS.iter().find(|(name, _)| name == item).unwrap().1;
            format!("{item:<10}{detail}")
        };
        let text = ellipsize(&label, area.width.saturating_sub(4) as usize);
        rows.push(if i == selected {
            Line::styled(
                format!("  › {text}"),
                Style::default().fg(Color::Black).bg(Color::Cyan).bold(),
            )
        } else {
            Line::raw(format!("    {text}"))
        });
    }
    frame.render_widget(Clear, panel);
    frame.render_widget(Paragraph::new(rows), panel);
}
