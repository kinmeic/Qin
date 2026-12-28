use std::io::{self, IsTerminal, Stdout};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph, Wrap};
use tokio::sync::watch;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::approval::ApprovalMode;
use crate::event::{self as qin_event, EventSink, TuiEvent};
use crate::state::{StateStore, StoredMessage};
use crate::system_stats::{Sampler, SystemStats};

mod palette;
use palette::Palette;

type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;
const MAX_ENTRY_BYTES: usize = 128 * 1024;
const MAX_TRANSCRIPT_BYTES: usize = 2 * 1024 * 1024;
const DISPLAY_TRUNCATED: &str = "\n[Display truncated]";
const INPUT_BACKGROUND: Color = Color::Rgb(0x31, 0x31, 0x31);
const INPUT_FOREGROUND: Color = Color::Rgb(0xC8, 0xD1, 0xD9);
const INPUT_PLACEHOLDER: Color = Color::Rgb(0x7D, 0x81, 0x85);

enum WorkerRequest {
    Prompt {
        prompt: String,
        approval_mode: watch::Receiver<ApprovalMode>,
        cancellation: watch::Receiver<bool>,
    },
    NewSession,
    Shutdown,
}

fn approval_color(mode: ApprovalMode) -> Color {
    match mode {
        ApprovalMode::Always => Color::Yellow,
        ApprovalMode::OnRisk => Color::Green,
        ApprovalMode::Auto => Color::Yellow,
        ApprovalMode::Yolo => Color::LightRed,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    User,
    Assistant,
    Activity,
}

struct Entry {
    kind: EntryKind,
    text: String,
}

struct PendingApproval {
    message: String,
    allow_all: bool,
    reply: mpsc::SyncSender<String>,
}

#[derive(Clone, Copy)]
enum Confirmation {
    NewSession,
}

struct App {
    entries: Vec<Entry>,
    streaming_index: Option<usize>,
    last_streamed_answer: Option<String>,
    input: String,
    // Byte offset at a grapheme boundary.
    input_cursor: usize,
    input_history: Vec<String>,
    history_index: Option<usize>,
    draft: (String, usize),
    palette: Palette,
    approval_page: usize,
    last_approval_page: std::cell::Cell<usize>,
    directory: String,
    started: Option<std::time::Instant>,
    scroll_from_bottom: usize,
    active_command_output: Option<(String, usize)>,
    busy: bool,
    cancellation: Option<watch::Sender<bool>>,
    approval_updates: Option<watch::Sender<ApprovalMode>>,
    pending_approval: Option<PendingApproval>,
    confirmation: Option<Confirmation>,
    status: String,
    session_id: String,
    backend: String,
    approval_mode: ApprovalMode,
    model_name: String,
    context_window: u64,
    context_tokens: Option<u64>,
    context_estimated: bool,
    input_token_usage: u64,
    output_token_usage: u64,
    token_usage_available: bool,
    token_usage_estimated: bool,
    should_exit: bool,
    terminal_suspended: bool,
    system_stats: SystemStats,
}

impl App {
    fn new(
        session_id: String,
        backend: String,
        model_name: String,
        context_window: u64,
        messages: Vec<StoredMessage>,
        approval_mode: ApprovalMode,
    ) -> Self {
        let mut entries = Vec::new();
        for message in messages {
            match message.role.as_str() {
                "user" => {
                    if let Some(content) = message.content {
                        entries.push(Entry {
                            kind: EntryKind::User,
                            text: qin_event::sanitize_terminal(&qin_event::redact(&content)),
                        });
                    }
                }
                "assistant" => {
                    if let Some(content) = message.content.filter(|content| !content.is_empty()) {
                        entries.push(Entry {
                            kind: EntryKind::Assistant,
                            text: align_markdown_tables(&qin_event::sanitize_terminal(
                                &qin_event::redact(&content),
                            )),
                        });
                    }
                }
                _ => {}
            }
        }
        if entries.len() > 500 {
            entries.drain(..entries.len() - 500);
        }
        let mut app = Self {
            entries,
            streaming_index: None,
            last_streamed_answer: None,
            input: String::new(),
            input_cursor: 0,
            input_history: Vec::new(),
            history_index: None,
            draft: Default::default(),
            palette: Palette::default(),
            approval_page: 0,
            last_approval_page: Default::default(),
            directory: String::new(),
            started: None,
            scroll_from_bottom: 0,
            active_command_output: None,
            busy: false,
            cancellation: None,
            approval_updates: None,
            pending_approval: None,
            confirmation: None,
            status: "Ready".into(),
            session_id,
            backend,
            approval_mode,
            model_name,
            context_window,
            context_tokens: None,
            context_estimated: true,
            input_token_usage: 0,
            output_token_usage: 0,
            token_usage_available: false,
            token_usage_estimated: false,
            system_stats: SystemStats::default(),
            should_exit: false,
            terminal_suspended: false,
        };
        for entry in &mut app.entries {
            truncate_display(&mut entry.text);
        }
        app.prune_entries();
        app
    }

    fn handle_key(&mut self, key: KeyEvent, requests: &Sender<WorkerRequest>) {
        if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && (key.code == KeyCode::BackTab
                || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT)))
        {
            self.approval_mode = self.approval_mode.next();
            if self.busy
                && let Some(updates) = &self.approval_updates
            {
                let _ = updates.send(self.approval_mode);
            }
            self.status = format!("Approval: {}", self.approval_mode.label());
            if self.approval_mode == ApprovalMode::Yolo
                && let Some(approval) = self.pending_approval.take()
            {
                let _ = approval.reply.send("y".into());
                self.status = "Approval granted (YOLO)".into();
            }
            return;
        }

        if let Some(approval) = self.pending_approval.as_ref() {
            if key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
                && !(key.modifiers == KeyModifiers::CONTROL
                    && matches!(key.code, KeyCode::Char('c' | 'C')))
            {
                return;
            }
            let answer = match key.code {
                KeyCode::PageDown | KeyCode::Down => {
                    self.approval_page = self
                        .approval_page
                        .saturating_add(1)
                        .min(self.last_approval_page.get());
                    return;
                }
                KeyCode::PageUp | KeyCode::Up => {
                    self.approval_page = self
                        .approval_page
                        .min(self.last_approval_page.get())
                        .saturating_sub(1);
                    return;
                }
                KeyCode::Home => {
                    self.approval_page = 0;
                    return;
                }
                KeyCode::Char('y' | 'Y') => Some("y"),
                KeyCode::Char('a' | 'A') if approval.allow_all => Some("a"),
                KeyCode::Char('n' | 'N') | KeyCode::Esc => Some("n"),
                KeyCode::Enter => Some("n"),
                KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.request_cancel();
                    Some("cancel")
                }
                _ => None,
            };
            if let Some(answer) = answer {
                if let Some(approval) = self.pending_approval.take() {
                    let _ = approval.reply.send(answer.to_string());
                }
                self.status = if answer == "y" || answer == "a" {
                    "Approval granted".into()
                } else {
                    "Approval declined".into()
                };
            }
            return;
        }

        if self.confirmation.is_some() {
            if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                return;
            }
            match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.confirmation = None;
                    self.start_new_session(requests);
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc | KeyCode::Enter => {
                    self.confirmation = None;
                    self.status = "Cancelled".into();
                }
                _ => {}
            }
            return;
        }

        if self.palette_key(key) {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('a') => {
                    self.input_cursor = self.line_start();
                    return;
                }
                KeyCode::Char('e') => {
                    self.input_cursor = self.line_end();
                    return;
                }
                KeyCode::Char('k') => {
                    let end = self.line_end();
                    self.edit_input(self.input_cursor..end, "");
                    return;
                }
                KeyCode::Char('c') => {
                    if self.busy {
                        self.request_cancel();
                    } else {
                        self.should_exit = true;
                    }
                    return;
                }
                KeyCode::Char('d') if !self.busy && self.input.is_empty() => {
                    self.should_exit = true;
                    return;
                }
                KeyCode::Char('j') => {
                    self.edit_input(self.input_cursor..self.input_cursor, "\n");
                    self.scroll_from_bottom = 0;
                    return;
                }
                KeyCode::Char('n') if !self.busy => {
                    self.begin_new_session(requests);
                    return;
                }
                KeyCode::Char('u') => {
                    self.set_input(String::new());
                    return;
                }
                KeyCode::Char('w') => {
                    let prefix = self.input[..self.input_cursor].trim_end();
                    let start = prefix.trim_end_matches(|c: char| !c.is_whitespace()).len();
                    self.edit_input(start..self.input_cursor, "");
                    return;
                }
                KeyCode::Char('l') => {
                    self.scroll_from_bottom = 0;
                    return;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.edit_input(self.input_cursor..self.input_cursor, "\n");
                self.scroll_from_bottom = 0;
            }
            KeyCode::Enter => self.submit(requests),
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                self.edit_input(
                    self.input_cursor..self.input_cursor,
                    character.encode_utf8(&mut [0; 4]),
                );
                self.scroll_from_bottom = 0;
            }
            KeyCode::Home => self.input_cursor = self.line_start(),
            KeyCode::End => self.input_cursor = self.line_end(),
            KeyCode::Left => self.input_cursor = self.previous_boundary(),
            KeyCode::Right => self.input_cursor = self.next_boundary(),
            KeyCode::Delete => {
                self.edit_input(self.input_cursor..self.next_boundary(), "");
                self.scroll_from_bottom = 0;
            }
            KeyCode::Backspace => {
                self.edit_input(self.previous_boundary()..self.input_cursor, "");
                self.scroll_from_bottom = 0;
            }
            KeyCode::Up if self.line_start() > 0 => self.move_line(false),
            KeyCode::Down if self.line_end() < self.input.len() => self.move_line(true),
            KeyCode::Up if !self.busy => self.previous_prompt(),
            KeyCode::Down if !self.busy && self.history_index.is_some() => self.next_prompt(),
            KeyCode::PageUp => self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(8),
            KeyCode::PageDown => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(8)
            }
            KeyCode::Esc => self.set_input(String::new()),
            _ => {}
        }
    }

    fn line_start(&self) -> usize {
        self.input[..self.input_cursor]
            .rfind('\n')
            .map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.input[self.input_cursor..]
            .find('\n')
            .map_or(self.input.len(), |i| self.input_cursor + i)
    }

    fn move_line(&mut self, down: bool) {
        let column = self.input[self.line_start()..self.input_cursor]
            .graphemes(true)
            .count();
        self.input_cursor = if down {
            self.line_end() + 1
        } else {
            self.line_start() - 1
        };
        let start = self.line_start();
        let end = self.line_end();
        self.input_cursor = self.input[start..end]
            .grapheme_indices(true)
            .nth(column)
            .map_or(end, |(i, _)| start + i);
    }

    fn set_input(&mut self, text: String) {
        self.palette = Palette::default();
        self.history_index = None;
        self.input_cursor = text.len();
        self.input = text;
    }

    fn previous_boundary(&self) -> usize {
        self.input[..self.input_cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self) -> usize {
        self.input_cursor
            + self.input[self.input_cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn edit_input(&mut self, range: std::ops::Range<usize>, text: &str) {
        self.palette = Palette::default();
        let end = range.start + text.len();
        self.input.replace_range(range, text);
        // An edit can join adjacent characters into a single grapheme.
        self.input_cursor = if end == self.input.len() {
            end
        } else {
            self.input
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .find(|&i| i >= end)
                .unwrap_or(self.input.len())
        };
        self.history_index = None;
    }

    fn handle_paste(&mut self, mut text: String) {
        if self.pending_approval.is_some() || self.confirmation.is_some() {
            return;
        }
        text = qin_event::sanitize_terminal(&text.replace("\r\n", "\n").replace('\r', "\n"));
        if let Some(query) = &mut self.palette.search {
            query.push_str(&text.replace(['\n', '\t'], " "));
            self.palette.selected = 0;
            return;
        }
        self.edit_input(self.input_cursor..self.input_cursor, &text);
        self.scroll_from_bottom = 0;
    }

    fn submit(&mut self, requests: &Sender<WorkerRequest>) {
        let prompt = self.input.trim().to_string();
        if prompt.is_empty() {
            return;
        }
        if prompt == "/quit" || palette::COMMANDS.iter().any(|(name, _)| *name == prompt) {
            self.set_input(String::new());
            self.run_slash_command(&prompt, requests);
            return;
        }
        if self.busy {
            self.status = "Wait for the current turn to finish; Ctrl+C cancels it".into();
            return;
        }
        let (cancel_sender, cancel_receiver) = watch::channel(false);
        let (approval_sender, approval_receiver) = watch::channel(self.approval_mode);
        if requests
            .send(WorkerRequest::Prompt {
                prompt: prompt.clone(),
                approval_mode: approval_receiver,
                cancellation: cancel_receiver,
            })
            .is_err()
        {
            self.status = "Agent worker is unavailable".into();
            return;
        }
        self.push_entry(Entry {
            kind: EntryKind::User,
            text: qin_event::sanitize_terminal(&qin_event::redact(&prompt)),
        });
        self.input_history.push(prompt);
        self.draft = Default::default();
        if self.input_history.len() > 100 {
            self.input_history.remove(0);
        }
        self.set_input(String::new());
        self.busy = true;
        self.streaming_index = None;
        self.last_streamed_answer = None;
        self.cancellation = Some(cancel_sender);
        self.approval_updates = Some(approval_sender);
        self.input_token_usage = 0;
        self.output_token_usage = 0;
        self.token_usage_available = false;
        self.token_usage_estimated = false;
        self.context_tokens = None;
        self.context_estimated = true;
        self.started = Some(std::time::Instant::now());
        self.status = "Working…".into();
        self.scroll_from_bottom = 0;
    }

    fn run_slash_command(&mut self, prompt: &str, requests: &Sender<WorkerRequest>) {
        match prompt.trim() {
            "/help" => self.push_activity(concat!(
                "Keyboard shortcuts\n",
                "Enter     Send          Ctrl+J      New line\n",
                "Ctrl+R    Find prompt   ↑ / ↓       Lines or history\n",
                "Ctrl+A/E  Line edges    Ctrl+W/K    Erase word / to end\n",
                "PgUp/Dn   Scroll        Ctrl+L      Latest output\n",
                "Ctrl+C    Cancel / exit Shift+Tab   Change approval mode\n",
                "Approval changes apply immediately. YOLO skips all approvals.\n",
                "/status   Session       /new        New session     /exit   Quit"
            )),
            "/status" => self.push_activity(&format!(
                "Session  {}  ·  {}\nFolder   {}\nModel    {}  ·  {} tokens\nApproval {}",
                self.session_id,
                self.backend,
                self.directory,
                self.model_name,
                self.context_window,
                self.approval_mode.label()
            )),
            "/new" => self.begin_new_session(requests),
            "/exit" | "/quit" => {
                if self.busy {
                    self.status =
                        "Wait for the active turn to finish, or press Ctrl+C to cancel".into();
                } else {
                    self.should_exit = true;
                }
            }
            _ => self.push_activity(&format!("Unknown command: {prompt}. Try /help.")),
        }
    }

    fn begin_new_session(&mut self, requests: &Sender<WorkerRequest>) {
        if self.busy {
            self.status = "Wait for the active turn to finish before starting a new session".into();
        } else if self.backend != "sqlite"
            && self
                .entries
                .iter()
                .any(|entry| entry.kind != EntryKind::Activity)
        {
            self.confirmation = Some(Confirmation::NewSession);
        } else {
            self.start_new_session(requests);
        }
    }

    fn start_new_session(&mut self, requests: &Sender<WorkerRequest>) {
        if requests.send(WorkerRequest::NewSession).is_err() {
            self.status = "Agent worker is unavailable".into();
            return;
        }
        self.confirmation = None;
        self.status = "Starting a new session…".into();
        self.busy = true;
    }

    fn request_cancel(&mut self) {
        if let Some(cancellation) = &self.cancellation {
            let _ = cancellation.send(true);
            self.status = "Cancellation requested…".into();
        }
    }

    fn previous_prompt(&mut self) {
        if self.input_history.is_empty() {
            return;
        }
        let index = self
            .history_index
            .unwrap_or(self.input_history.len())
            .saturating_sub(1);
        if self.history_index.is_none() {
            self.draft = (std::mem::take(&mut self.input), self.input_cursor);
        }
        self.set_input(self.input_history[index].clone());
        self.history_index = Some(index);
    }

    fn next_prompt(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 >= self.input_history.len() {
            let (text, cursor) = std::mem::take(&mut self.draft);
            self.set_input(text);
            self.input_cursor = cursor;
        } else {
            self.set_input(self.input_history[index + 1].clone());
            self.history_index = Some(index + 1);
        }
    }

    fn push_entry(&mut self, mut entry: Entry) {
        truncate_display(&mut entry.text);
        self.entries.push(entry);
        self.prune_entries();
    }

    fn prune_entries(&mut self) {
        let mut bytes: usize = self.entries.iter().map(|entry| entry.text.len()).sum();
        let mut remove = 0;
        while self.entries.len().saturating_sub(remove) > 500 || bytes > MAX_TRANSCRIPT_BYTES {
            let Some(entry) = self.entries.get(remove) else {
                break;
            };
            bytes = bytes.saturating_sub(entry.text.len());
            remove += 1;
        }
        if remove > 0 {
            self.entries.drain(..remove);
            self.streaming_index = self
                .streaming_index
                .and_then(|index| index.checked_sub(remove));
            self.active_command_output =
                self.active_command_output
                    .take()
                    .and_then(|(tool_call_id, index)| {
                        index.checked_sub(remove).map(|index| (tool_call_id, index))
                    });
        }
    }

    fn push_activity(&mut self, message: &str) {
        self.push_entry(Entry {
            kind: EntryKind::Activity,
            text: qin_event::sanitize_terminal(&qin_event::redact(message)),
        });
        self.scroll_from_bottom = 0;
    }

    fn append_command_output(&mut self, message: &str, data: Option<&serde_json::Value>) {
        let Some(tool_call_id) = data
            .and_then(|data| data.get("tool_call_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        else {
            self.push_activity(message);
            return;
        };
        let index = match self.active_command_output.as_ref() {
            Some((active_call_id, index))
                if active_call_id == &tool_call_id && self.entries.get(*index).is_some() =>
            {
                *index
            }
            _ => {
                self.push_entry(Entry {
                    kind: EntryKind::Activity,
                    text: String::new(),
                });
                let index = self.entries.len() - 1;
                self.active_command_output = Some((tool_call_id, index));
                index
            }
        };
        if let Some(entry) = self.entries.get_mut(index)
            && !entry.text.ends_with(DISPLAY_TRUNCATED)
        {
            entry
                .text
                .push_str(&qin_event::sanitize_terminal(&qin_event::redact(message)));
            truncate_display(&mut entry.text);
        }
        self.prune_entries();
        self.scroll_from_bottom = 0;
    }

    fn handle_event(&mut self, event: TuiEvent, screen: &mut ScreenGuard) -> Result<()> {
        let message = event.message;
        match event.event.as_str() {
            "final_answer" => {
                let mut displayed_answer = message.clone();
                truncate_display(&mut displayed_answer);
                if self.last_streamed_answer.as_deref() != Some(displayed_answer.as_str()) {
                    self.push_entry(Entry {
                        kind: EntryKind::Assistant,
                        text: align_markdown_tables(&message),
                    });
                }
                self.streaming_index = None;
                self.last_streamed_answer = None;
                self.status = "Ready".into();
                self.scroll_from_bottom = 0;
            }
            "assistant_stream_start" => {
                self.push_entry(Entry {
                    kind: EntryKind::Assistant,
                    text: String::new(),
                });
                self.streaming_index = Some(self.entries.len() - 1);
                self.last_streamed_answer = None;
                self.scroll_from_bottom = 0;
            }
            "assistant_delta" => {
                if let Some(index) = self.streaming_index {
                    if let Some(entry) = self.entries.get_mut(index)
                        && !entry.text.ends_with(DISPLAY_TRUNCATED)
                    {
                        entry.text.push_str(&message);
                        truncate_display(&mut entry.text);
                    }
                    self.prune_entries();
                    self.scroll_from_bottom = 0;
                }
            }
            "assistant_stream_complete" => {
                if let Some(index) = self.streaming_index.take() {
                    let answer = self.entries[index].text.clone();
                    if answer.is_empty() {
                        self.entries.remove(index);
                    } else {
                        self.entries[index].text = align_markdown_tables(&answer);
                        truncate_display(&mut self.entries[index].text);
                        self.last_streamed_answer = Some(answer);
                    }
                }
            }
            "context_progress" => {
                if let Some(data) = event.data.as_ref() {
                    self.context_tokens =
                        data.get("used_tokens").and_then(serde_json::Value::as_u64);
                    self.context_window = data
                        .get("context_window")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(self.context_window);
                    self.context_estimated = data
                        .get("estimated")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(true);
                }
            }
            "model_usage" => {
                if let Some(data) = event.data.as_ref() {
                    self.input_token_usage = self.input_token_usage.saturating_add(
                        data.get("input_tokens")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                    );
                    self.output_token_usage = self.output_token_usage.saturating_add(
                        data.get("output_tokens")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                    );
                    self.context_tokens =
                        data.get("used_tokens").and_then(serde_json::Value::as_u64);
                    self.context_window = data
                        .get("context_window")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(self.context_window);
                    self.context_estimated = data
                        .get("estimated")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(true);
                    self.token_usage_available = true;
                    self.token_usage_estimated |= data
                        .get("estimated")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(true);
                }
            }
            "approval_required" => {
                let allow_all = event
                    .data
                    .as_ref()
                    .and_then(|data| data.get("allow_all"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if let Some(reply) = event.approval_reply {
                    if self.approval_mode == ApprovalMode::Yolo {
                        let _ = reply.send("y".into());
                        self.status = "Approval granted (YOLO)".into();
                    } else {
                        self.approval_page = 0;
                        self.pending_approval = Some(PendingApproval {
                            message: qin_event::sanitize_terminal(&qin_event::redact(&message)),
                            allow_all,
                            reply,
                        });
                        self.status = "Approval required".into();
                    }
                } else {
                    self.push_activity(&message);
                }
            }
            "terminal_handoff" | "command_started" => {
                self.active_command_output = None;
                if let Some(ack) = event.terminal_ack {
                    let result = screen.suspend().map_err(|error| format!("{error:#}"));
                    if result.is_ok() {
                        self.terminal_suspended = true;
                        self.status = "Shell command has terminal control".into();
                    }
                    let _ = ack.send(result.clone());
                    result.map_err(anyhow::Error::msg)?;
                }
                if !message.is_empty() {
                    self.push_activity(&message);
                }
            }
            "terminal_resume" | "command_finished" | "command_failed" => {
                self.active_command_output = None;
                self.resume_terminal(screen)?;
                if event.event != "terminal_resume" && !message.is_empty() {
                    self.push_activity(&message);
                }
            }
            "turn_finished" => {
                self.pending_approval = None;
                self.resume_terminal(screen)?;
                self.streaming_index = None;
                self.active_command_output = None;
                self.busy = false;
                self.started = None;
                self.cancellation = None;
                self.approval_updates = None;
                if !message.is_empty() {
                    if message.contains("canceled by the user")
                        || message.contains("cancelled by the user")
                    {
                        self.status = "Cancelled".into();
                        self.push_activity("Turn cancelled by the user");
                    } else {
                        self.status = "Turn ended with an error".into();
                        self.push_activity(&message);
                    }
                } else {
                    self.status = "Ready".into();
                }
            }
            "session_changed" => {
                self.session_id = message;
                self.entries.clear();
                self.input_history.clear();
                self.history_index = None;
                self.draft = Default::default();
                self.palette = Palette::default();
                self.streaming_index = None;
                self.last_streamed_answer = None;
                self.active_command_output = None;
                self.status = "New session".into();
                self.scroll_from_bottom = 0;
                self.busy = false;
                self.started = None;
                self.cancellation = None;
                self.approval_updates = None;
                self.input_token_usage = 0;
                self.output_token_usage = 0;
                self.token_usage_available = false;
                self.token_usage_estimated = false;
                self.context_tokens = None;
                self.context_estimated = true;
            }
            "command_output" => self.append_command_output(&message, event.data.as_ref()),
            "tool_failed" => {
                self.active_command_output = None;
                if self.terminal_suspended {
                    self.resume_terminal(screen)?;
                }
                self.push_activity(&message);
            }
            "tool_finished" => {
                if let Some(stats) = diff_stats(event.data.as_ref()) {
                    self.push_activity(&format!("{message}  {stats}"));
                } else {
                    self.push_activity(&message);
                }
            }
            "tool_started" | "command_heartbeat" | "phase" | "warning" | "tool_warning"
            | "success" | "approval_decided" => self.push_activity(&message),
            _ => {
                if !message.is_empty() {
                    self.push_activity(&message);
                }
            }
        }
        Ok(())
    }

    fn resume_terminal(&mut self, screen: &mut ScreenGuard) -> Result<()> {
        if self.terminal_suspended {
            screen.resume()?;
            self.terminal_suspended = false;
            self.status = if self.busy {
                "Working…".into()
            } else {
                "Ready".into()
            };
        }
        Ok(())
    }
}

pub async fn run(
    explicit_config: Option<std::path::PathBuf>,
    assume_yes: bool,
    dry_run: bool,
    quiet: bool,
    verbose: bool,
) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("qin tui requires an interactive terminal on stdin and stdout")
    }

    let startup_events = EventSink::new(quiet, false, verbose);
    let (config, resolver, mut store) = crate::open(&explicit_config, &startup_events)?;
    let cwd = std::env::current_dir()?;
    let session_id = store.ensure_current_session(&cwd)?;
    let initial_messages = store.load_messages(&session_id)?;
    let backend = store.backend_label().to_string();
    let model = config.primary_model()?;
    let model_name = qin_event::sanitize_terminal(&qin_event::redact(&model.model));
    let context_window = model.context_window;
    let approval_mode = ApprovalMode::from_config(&config.permissions.approval, assume_yes);
    let agents_md = crate::load_agents_md(&resolver, &config, &startup_events);

    let (events, event_receiver) = EventSink::new_tui(quiet, verbose || !quiet);
    events.configure(&config.ui);
    let event_sender = events
        .tui_sender()
        .context("Unable to initialize the TUI event channel")?;
    let (request_sender, request_receiver) = mpsc::channel();
    let mut screen = ScreenGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let worker = start_worker(
        config,
        store,
        session_id.clone(),
        agents_md,
        cwd.clone(),
        events,
        event_sender,
        request_receiver,
        dry_run,
    )?;

    let mut app = App::new(
        session_id,
        backend,
        model_name,
        context_window,
        initial_messages,
        approval_mode,
    );
    app.directory = qin_event::sanitize_terminal(&qin_event::redact(&cwd.display().to_string()))
        .replace(['\n', '\t'], " ");
    let result = event_loop(
        &mut terminal,
        &mut screen,
        &mut app,
        &request_sender,
        &event_receiver,
    );

    if let Some(approval) = app.pending_approval.take() {
        let _ = approval.reply.send("n".into());
    }
    if app.busy
        && let Some(cancellation) = &app.cancellation
    {
        let _ = cancellation.send(true);
    }
    let _ = request_sender.send(WorkerRequest::Shutdown);
    // Release queued approval replies and terminal acknowledgments before joining.
    drop(event_receiver);
    drop(terminal);
    drop(screen);
    if worker.join().is_err() && result.is_ok() {
        bail!("The TUI agent worker stopped unexpectedly")
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn start_worker(
    mut config: crate::config::Config,
    mut store: StateStore,
    mut session_id: String,
    agents_md: Option<String>,
    cwd: std::path::PathBuf,
    events: EventSink,
    event_sender: mpsc::SyncSender<TuiEvent>,
    requests: Receiver<WorkerRequest>,
    dry_run: bool,
) -> Result<thread::JoinHandle<()>> {
    Ok(thread::Builder::new()
        .name("qin-agent".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    send_ui_event(
                        &event_sender,
                        "turn_finished",
                        &format!("Unable to start agent runtime: {error}"),
                        None,
                    );
                    return;
                }
            };
            while let Ok(request) = requests.recv() {
                match request {
                    WorkerRequest::Prompt {
                        prompt,
                        approval_mode,
                        cancellation,
                    } => {
                        // Seed the turn from the selected policy, then keep checking
                        // the watch receiver so later UI changes apply immediately.
                        let selected_mode = *approval_mode.borrow();
                        config.permissions.approval = selected_mode.policy().into();
                        config.permissions.yolo = selected_mode == ApprovalMode::Yolo;
                        let result = runtime.block_on(crate::execute_with(
                            &config,
                            &mut store,
                            &session_id,
                            prompt,
                            "tui",
                            None,
                            agents_md.as_deref(),
                            &events,
                            false,
                            dry_run,
                            Some(cancellation),
                            Some(approval_mode),
                        ));
                        let message = result
                            .err()
                            .map(|error| qin_event::redact(&format!("{error:#}")))
                            .unwrap_or_default();
                        send_ui_event(&event_sender, "turn_finished", &message, None);
                    }
                    WorkerRequest::NewSession => {
                        let result = store
                            .new_session(&cwd, Some("New session"))
                            .context("Unable to create a new session");
                        match result {
                            Ok(id) => {
                                session_id = id.clone();
                                send_ui_event(&event_sender, "session_changed", &id, None);
                                if let Some(notice) = store.take_notice() {
                                    send_ui_event(&event_sender, "warning", &notice, None);
                                }
                            }
                            Err(error) => send_ui_event(
                                &event_sender,
                                "turn_finished",
                                &format!("{error:#}"),
                                None,
                            ),
                        }
                    }
                    WorkerRequest::Shutdown => break,
                }
            }
        })?)
}

fn send_ui_event(
    sender: &mpsc::SyncSender<TuiEvent>,
    event: &str,
    message: &str,
    data: Option<serde_json::Value>,
) {
    let _ = sender.send(TuiEvent {
        event: event.into(),
        message: qin_event::sanitize_terminal(&qin_event::redact(message)),
        data,
        approval_reply: None,
        terminal_ack: None,
    });
}

fn event_loop(
    terminal: &mut TuiTerminal,
    screen: &mut ScreenGuard,
    app: &mut App,
    requests: &Sender<WorkerRequest>,
    events: &Receiver<TuiEvent>,
) -> Result<()> {
    let stats = Sampler::start();
    let mut dirty = true;
    while !app.should_exit {
        if let Ok(snapshot) = stats.receiver.try_recv() {
            dirty = true;
            app.system_stats = snapshot;
        }
        // Bound each drain so a busy producer cannot starve keys or redraws.
        for _ in 0..128 {
            match events.try_recv() {
                Ok(event) => {
                    dirty = true;
                    let was_active = screen.active;
                    app.handle_event(event, screen)?;
                    if !was_active && screen.active {
                        terminal.clear()?;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    bail!("The TUI agent event channel has closed")
                }
            }
        }
        if app.should_exit {
            break;
        }

        if screen.active {
            if event::poll(Duration::from_millis(40))? {
                dirty = true;
                match event::read()? {
                    Event::Key(key)
                        if key.kind == crossterm::event::KeyEventKind::Press
                            || (key.kind == crossterm::event::KeyEventKind::Repeat
                                && matches!(
                                    key.code,
                                    KeyCode::Left
                                        | KeyCode::Right
                                        | KeyCode::Backspace
                                        | KeyCode::Delete
                                )) =>
                    {
                        app.handle_key(key, requests);
                    }
                    Event::Paste(text) => app.handle_paste(text),
                    Event::Resize(_, _) => {}
                    _ => {}
                }
            }
            if dirty {
                terminal.draw(|frame| draw(frame, app))?;
                dirty = false;
            }
        } else {
            match events.recv_timeout(Duration::from_millis(40)) {
                Ok(event) => {
                    dirty = true;
                    let was_active = screen.active;
                    app.handle_event(event, screen)?;
                    if !was_active && screen.active {
                        terminal.clear()?;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("The TUI agent event channel has closed")
                }
            }
        }
    }
    Ok(())
}

fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let area = frame.area();
    let (input_lines, cursor_row, cursor_column) = input_layout(
        &app.input,
        app.input_cursor,
        area.width.saturating_sub(3).max(1),
    );
    // One content row by default, plus one blank padding row on each side.
    let input_height = input_lines.len().clamp(1, 7) as u16 + 2;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(4),
            Constraint::Length(input_height),
            Constraint::Length(2),
        ])
        .split(area);

    let header_block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(Color::DarkGray));
    let header_inner = header_block.inner(chunks[0]);
    frame.render_widget(header_block, chunks[0]);
    let version = format!("  v{}  ", env!("CARGO_PKG_VERSION"));
    let title = "Interactive agent";
    let reserved = 5 + version.width() + title.width() + 2;
    let mut stats = app.system_stats.label();
    if stats.width() + reserved > area.width as usize {
        stats.clear();
    }
    let remaining = (area.width as usize).saturating_sub(reserved + stats.width());
    let directory = if remaining >= 12 && !app.directory.is_empty() && !app.entries.is_empty() {
        let name = app.directory.rsplit('/').next().unwrap_or_default();
        let path = if app.directory.width() + 5 <= remaining || name.is_empty() {
            &app.directory
        } else {
            name
        };
        format!("  ·  {}", ellipsize(path, remaining - 5))
    } else {
        String::new()
    };
    let header_columns = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(
            stats
                .width()
                .min(usize::from(header_inner.width.saturating_sub(5))) as u16,
        ),
    ])
    .split(header_inner);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " qin ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(version, Style::default().fg(Color::Cyan)),
            Span::raw(if header_columns[0].width as usize >= reserved - 2 {
                title
            } else {
                ""
            }),
            Span::styled(directory, Style::default().fg(Color::DarkGray)),
        ])),
        header_columns[0],
    );
    frame.render_widget(
        Paragraph::new(stats)
            .style(Style::default().fg(Color::DarkGray))
            .right_aligned(),
        header_columns[1],
    );

    // Put the decision below the transcript so recent output stays readable.
    let approval_height = if area.height < 14 {
        area.height
    } else {
        (area.height / 3).max(9)
    };
    let panel = Rect::new(
        area.x,
        area.bottom() - approval_height,
        area.width,
        approval_height,
    );
    let mut conversation = chunks[1];
    if app.pending_approval.is_some() {
        conversation.height = panel.y.saturating_sub(conversation.y);
    }
    if app.entries.is_empty() {
        if app.palette.search.is_none() && app.choices().is_empty() {
            welcome(frame, app, conversation);
        }
    } else {
        // Wrap from the tail so typing does not reflow the entire session.
        let mut lines = Vec::new();
        let target = app
            .scroll_from_bottom
            .saturating_add(conversation.height as usize);
        for entry in app.entries.iter().rev() {
            let rows = wrapped_lines(conversation_lines(entry), conversation.width);
            lines.extend(rows.into_iter().rev());
            if lines.len() >= target {
                break;
            }
        }
        let skip = app
            .scroll_from_bottom
            .min(lines.len().saturating_sub(conversation.height as usize));
        let visible: Vec<_> = lines
            .into_iter()
            .skip(skip)
            .take(conversation.height as usize)
            .rev()
            .collect();
        frame.render_widget(Paragraph::new(visible), conversation);
    }
    if let Some(approval) = &app.pending_approval {
        draw_approval(frame, app, approval, panel);
        return;
    }
    palette::render(frame, app, conversation);

    let input_style = Style::default().bg(INPUT_BACKGROUND).fg(INPUT_FOREGROUND);
    let input_block = Block::default()
        // Reserve the first two columns for "> ", with right/top/bottom padding.
        .padding(Padding::new(2, 1, 1, 1))
        .style(input_style);
    let input_inner = input_block.inner(chunks[2]);
    let input_scroll = input_lines
        .len()
        .saturating_sub(input_inner.height as usize)
        .min(cursor_row);
    let cursor_y = input_inner
        .y
        .saturating_add((cursor_row - input_scroll) as u16);
    frame.render_widget(input_block, chunks[2]);
    let input = if app.input.is_empty() {
        Paragraph::new("Ask Qin anything, or type / for commands")
            .style(input_style.fg(INPUT_PLACEHOLDER))
    } else {
        Paragraph::new(
            input_lines
                .into_iter()
                .skip(input_scroll)
                .collect::<Vec<_>>(),
        )
        .style(input_style)
    };
    frame.render_widget(input, input_inner);
    if input_inner.height > 0 && chunks[2].width > 0 {
        frame.render_widget(
            Paragraph::new("> ").style(input_style.fg(Color::Cyan).bold()),
            Rect::new(chunks[2].x, input_inner.y, chunks[2].width.min(2), 1),
        );
    }
    if !app.terminal_suspended
        && app.confirmation.is_none()
        && app.palette.search.is_none()
        && input_inner.width > 0
        && input_inner.height > 0
    {
        frame.set_cursor_position(Position::new(
            input_inner.x + cursor_column.min(input_inner.width.saturating_sub(1)),
            cursor_y,
        ));
    }

    let info_rows =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(chunks[3]);
    frame.render_widget(
        Paragraph::new(info_line(app, info_rows[0].width)),
        info_rows[0],
    );
    let hint = if app.palette.search.is_some() {
        "↑↓ select · Enter restore · Esc cancel"
    } else if !app.choices().is_empty() {
        "↑↓ select · Tab complete · Enter confirm · Esc dismiss"
    } else if app.scroll_from_bottom > 0 {
        "Ctrl+L latest · PgUp/PgDn scroll"
    } else if app.busy {
        "Ctrl+C cancel · Shift+Tab approval · PgUp/PgDn scroll"
    } else if area.width < 84 {
        "/ commands · Ctrl+R history · Shift+Tab approval"
    } else {
        "/ commands · Ctrl+R history · Shift+Tab approval · Ctrl+J newline · PgUp/PgDn scroll"
    };
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
        info_rows[1],
    );

    if app.confirmation.is_some() {
        draw_confirmation(frame, area);
    }
}

fn welcome(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let accent = Style::default().fg(Color::Cyan).bold();
    let dim = Style::default().fg(Color::DarkGray);
    let width = area.width.min(62);
    let path = ellipsize(&app.directory, width.saturating_sub(5) as usize);
    let mut rows = vec![
        Line::from(vec![
            Span::styled("  ◆  ", accent),
            Span::styled("What would you like to work on?", Style::default().bold()),
        ]),
        Line::styled(format!("     {path}"), dim),
        Line::raw(""),
    ];
    for (key, action) in [
        ("/", "Browse commands"),
        ("Ctrl+R", "Find a previous prompt"),
        ("Shift+Tab", "Change approval mode"),
    ] {
        rows.push(Line::from(vec![
            Span::styled(format!("     {key:<13}"), accent),
            Span::raw(action),
        ]));
    }
    let x = area.x + (area.width - width) / 2;
    let y = area.y + area.height.saturating_sub(rows.len() as u16) / 3;
    frame.render_widget(
        Paragraph::new(rows),
        Rect::new(x, y, width, area.bottom() - y),
    );
}

fn conversation_lines(entry: &Entry) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let (label, style) = match entry.kind {
        EntryKind::User => (
            "you ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        EntryKind::Assistant => (
            "qin ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        EntryKind::Activity => ("  · ", Style::default().fg(Color::DarkGray)),
    };
    let mut code = false;
    for (index, part) in entry.text.split('\n').enumerate() {
        let prefix = if index == 0 {
            Span::styled(label, style)
        } else {
            Span::raw("    ")
        };
        let content = if entry.kind != EntryKind::Assistant {
            Span::raw(part.to_owned())
        } else if part.trim_start().starts_with("```") {
            code = !code;
            Span::styled(part.to_owned(), Style::default().fg(Color::DarkGray))
        } else if code {
            Span::styled(part.to_owned(), Style::default().fg(Color::LightYellow))
        } else if let Some(heading) = crate::markdown::parse_heading(part) {
            Span::styled(heading.to_owned(), Style::default().fg(Color::Cyan).bold())
        } else {
            Span::raw(part.to_owned())
        };
        lines.push(Line::from(vec![prefix, content]));
    }
    if entry.kind != EntryKind::Activity {
        lines.push(Line::raw(""));
    }
    lines
}

fn truncate_display(text: &mut String) {
    if text.len() <= MAX_ENTRY_BYTES {
        return;
    }
    let mut boundary = MAX_ENTRY_BYTES - DISPLAY_TRUNCATED.len();
    while !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text.truncate(boundary);
    text.push_str(DISPLAY_TRUNCATED);
}

fn align_markdown_tables(text: &str) -> String {
    crate::markdown::align_tables(text)
        .trim_end_matches('\n')
        .to_string()
}

fn wrapped_lines(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
    let width = width.max(1) as usize;
    let mut output = Vec::new();
    for line in lines {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut occupied = 0;
        for grapheme in line.styled_graphemes(Style::default()) {
            if grapheme.symbol == "\t" {
                let tab_width = 8 - occupied % 8;
                for _ in 0..tab_width {
                    if occupied == width {
                        output.push(Line::from(std::mem::take(&mut spans)));
                        occupied = 0;
                    }
                    if let Some(last) = spans.last_mut().filter(|span| span.style == grapheme.style)
                    {
                        last.content.to_mut().push(' ');
                    } else {
                        spans.push(Span::styled(" ".to_string(), grapheme.style));
                    }
                    occupied += 1;
                }
                continue;
            }
            let size = UnicodeWidthStr::width(grapheme.symbol);
            if size > width {
                continue;
            }
            if occupied + size > width {
                output.push(Line::from(std::mem::take(&mut spans)));
                occupied = 0;
            }
            if let Some(last) = spans.last_mut().filter(|span| span.style == grapheme.style) {
                last.content.to_mut().push_str(grapheme.symbol);
            } else {
                spans.push(Span::styled(grapheme.symbol.to_string(), grapheme.style));
            }
            occupied += size;
        }
        output.push(Line::from(spans));
    }
    output
}

fn input_layout(text: &str, cursor: usize, width: u16) -> (Vec<Line<'static>>, usize, u16) {
    let width = width.max(1) as usize;
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut occupied = 0;
    let mut position = None;
    for (offset, grapheme) in text.grapheme_indices(true) {
        let symbol = if grapheme == "\t" { "    " } else { grapheme };
        let size = UnicodeWidthStr::width(symbol);
        let newline = grapheme == "\n";
        if occupied > 0
            && (occupied >= width || occupied + size > width)
            && (!newline || offset == cursor)
        {
            lines.push(Line::raw(std::mem::take(&mut current)));
            occupied = 0;
        }
        if offset == cursor {
            position = Some((lines.len(), occupied));
        }
        if newline {
            lines.push(Line::raw(std::mem::take(&mut current)));
            occupied = 0;
        } else {
            current.push_str(symbol);
            occupied += size;
        }
    }
    if occupied >= width {
        lines.push(Line::raw(std::mem::take(&mut current)));
        occupied = 0;
    }
    let (row, column) = position.unwrap_or((lines.len(), occupied));
    lines.push(Line::raw(current));
    (lines, row, column as u16)
}

fn draw_approval(
    frame: &mut ratatui::Frame<'_>,
    app: &App,
    approval: &PendingApproval,
    modal: Rect,
) {
    frame.render_widget(Clear, modal);
    let block = Block::bordered()
        .title(" Approval required ")
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(modal);
    let mut buttons = vec![Line::from(vec![
        Span::styled(
            "[n/Enter] Deny    ",
            Style::default().fg(Color::Green).bold(),
        ),
        Span::styled("[y] Allow once", Style::default().fg(Color::Yellow)),
    ])];
    if approval.allow_all {
        buttons.push(Line::styled(
            "[a] Allow ordinary shell commands for this task",
            Style::default().fg(Color::Yellow),
        ));
    }
    let buttons = wrapped_lines(buttons, inner.width);
    let height = (inner.height as usize)
        .saturating_sub(buttons.len() + 1)
        .max(1);
    let lines = wrapped_lines(
        approval
            .message
            .split('\n')
            .map(|s| Line::raw(s.to_owned()))
            .collect(),
        inner.width,
    );
    let pages = lines.len().div_ceil(height).max(1);
    app.last_approval_page.set(pages - 1);
    let page = app.approval_page.min(pages - 1);
    let mut rows: Vec<_> = lines.into_iter().skip(page * height).take(height).collect();
    rows.resize(height, Line::raw(""));
    rows.push(if pages > 1 {
        Line::styled(
            format!("{}/{}  ↑↓ review", page + 1, pages),
            Style::default().fg(Color::Cyan),
        )
    } else {
        Line::raw("")
    });
    rows.extend(buttons);
    frame.render_widget(Paragraph::new(rows).block(block), modal);
}

fn draw_confirmation(frame: &mut ratatui::Frame<'_>, area: Rect) {
    let modal = centered_rect(70, 30, area);
    frame.render_widget(Clear, modal);
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw("The active temporary session has no separate history store."),
            Line::raw("Starting a new session replaces its current transcript."),
            Line::raw(""),
            Line::from(vec![
                Span::styled("[y] ", Style::default().fg(Color::Yellow)),
                Span::raw("Continue     "),
                Span::styled("[n] ", Style::default().fg(Color::Green)),
                Span::raw("Keep current session"),
            ]),
        ])
        .block(
            Block::default()
                .title(" Start a new session? ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow)),
        )
        .wrap(Wrap { trim: true }),
        modal,
    );
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn diff_stats(data: Option<&serde_json::Value>) -> Option<String> {
    let stats = data?
        .get("diffs")?
        .as_array()?
        .iter()
        .filter_map(|diff| {
            let path = diff.get("path")?.as_str()?;
            let added = diff.get("added_lines")?.as_u64()?;
            let removed = diff.get("removed_lines")?.as_u64()?;
            Some(format!("{path}  +{added} -{removed}"))
        })
        .collect::<Vec<_>>();
    (!stats.is_empty()).then(|| stats.join("  "))
}

fn format_token_count(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value == 0 {
        "0K".into()
    } else {
        format!("{:.1}K", value as f64 / 1_000.0)
    }
}

fn info_line(app: &App, width: u16) -> Line<'static> {
    let approval = app.approval_mode.label();
    let context = app.context_tokens.map_or_else(
        || "CTX:-- / --%".into(),
        |tokens| {
            let percent =
                (tokens as f64 / app.context_window.max(1) as f64 * 100.0).clamp(0.0, 100.0);
            format!(
                "CTX:{}{} / {percent:.0}%",
                if app.context_estimated { "~" } else { "" },
                format_token_count(tokens)
            )
        },
    );
    let usage = if app.token_usage_available {
        format!(
            "USAGE:{}{}",
            if app.token_usage_estimated { "~" } else { "" },
            format_token_count(app.input_token_usage.saturating_add(app.output_token_usage))
        )
    } else {
        "USAGE:--".into()
    };
    // Keep metrics on one row; long model names and status messages share the
    // remaining space rather than pushing usage or status to another row.
    let fixed = approval.width() + context.width() + usage.width() + 4 * " · ".width();
    let available = usize::from(width).saturating_sub(fixed);
    let model_name = app.model_name.replace(['\n', '\r', '\t'], " ");
    let status_text = if let Some(started) = app.started {
        format!("{}s {}", started.elapsed().as_secs(), app.status)
    } else {
        app.status.clone()
    };
    let status_text = status_text.replace(['\n', '\r', '\t'], " ");
    if available < 14 {
        let status = ellipsize(
            &status_text,
            usize::from(width).saturating_sub(approval.width() + 3),
        );
        return Line::from(vec![
            Span::styled(
                approval,
                Style::default().fg(approval_color(app.approval_mode)),
            ),
            Span::raw(" · "),
            Span::raw(status),
        ]);
    }
    let status_width = status_text.width().min(available / 2);
    let model = ellipsize(&model_name, available.saturating_sub(status_width));
    let status = ellipsize(&status_text, available.saturating_sub(model.width()));
    let divider = || Span::styled(" · ", Style::default().fg(Color::DarkGray));
    Line::from(vec![
        Span::styled(
            approval,
            Style::default().fg(approval_color(app.approval_mode)),
        ),
        divider(),
        Span::styled(model, Style::default().fg(Color::Cyan)),
        divider(),
        Span::styled(context, Style::default().fg(Color::DarkGray)),
        divider(),
        Span::styled(usage, Style::default().fg(Color::DarkGray)),
        divider(),
        Span::styled(
            status,
            Style::default().fg(if app.busy {
                Color::Yellow
            } else {
                Color::Green
            }),
        ),
    ])
}

fn ellipsize(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.into();
    }
    if width == 0 {
        return String::new();
    }
    let line = Line::raw(text);
    let mut result = String::new();
    let mut occupied = 0;
    for grapheme in line.styled_graphemes(Style::default()) {
        let next = occupied + grapheme.symbol.width();
        if next >= width {
            break;
        }
        occupied = next;
        result.push_str(grapheme.symbol);
    }
    result.push('…');
    result
}

struct ScreenGuard {
    active: bool,
}

impl ScreenGuard {
    fn enter() -> Result<Self> {
        let mut guard = Self { active: false };
        enable_raw_mode().context("Unable to enable terminal raw mode")?;
        guard.active = true;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            crossterm::event::EnableBracketedPaste,
            crossterm::cursor::Hide
        )
        .context("Unable to enter the TUI screen")?;
        Ok(guard)
    }

    fn suspend(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        disable_raw_mode().context("Unable to release terminal raw mode")?;
        execute!(
            io::stdout(),
            LeaveAlternateScreen,
            crossterm::event::DisableBracketedPaste,
            crossterm::cursor::Show
        )
        .context("Unable to release the TUI screen")?;
        self.active = false;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if self.active {
            return Ok(());
        }
        enable_raw_mode().context("Unable to restore terminal raw mode")?;
        self.active = true;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            crossterm::event::EnableBracketedPaste,
            crossterm::cursor::Hide
        )
        .context("Unable to restore the TUI screen")?;
        Ok(())
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                LeaveAlternateScreen,
                crossterm::event::DisableBracketedPaste,
                crossterm::cursor::Show
            );
            self.active = false;
        }
    }
}

#[cfg(test)]
mod tests {
    fn ui_event(name: &str, message: &str) -> TuiEvent {
        TuiEvent {
            event: name.into(),
            message: message.into(),
            data: None,
            approval_reply: None,
            terminal_ack: None,
        }
    }

    #[test]
    fn palette_completes_commands_and_keeps_paths_as_text() {
        let mut app = app();
        let (tx, _rx) = mpsc::channel();
        app.handle_paste("/".into());
        app.handle_key(KeyCode::Down.into(), &tx);
        app.handle_key(KeyCode::Tab.into(), &tx);
        assert_eq!(app.input, "/status");
        app.handle_key(KeyCode::Enter.into(), &tx);
        assert!(app.entries[0].text.contains("Session"));
        app.handle_paste("/etc/hosts".into());
        assert!(app.choices().is_empty());
        app.handle_key(KeyCode::Left.into(), &tx);
        assert_eq!(app.input_cursor, "/etc/host".len());
    }

    #[test]
    fn history_search_and_navigation_preserve_draft_and_cursor() {
        let mut app = app();
        let (tx, _rx) = mpsc::channel();
        app.input_history = vec!["Test tests".into(), "check disk".into()];
        app.handle_paste("你好".into());
        app.handle_key(KeyCode::Left.into(), &tx);
        app.handle_key(KeyCode::Up.into(), &tx);
        assert_eq!(app.input, "check disk");
        app.handle_key(KeyCode::Down.into(), &tx);
        assert_eq!(app.input, "你好");
        assert_eq!(app.input_cursor, "你".len());
        let search = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        app.handle_key(search, &tx);
        app.handle_paste("TEST".into());
        assert_eq!(app.choices(), vec!["Test tests"]);
        app.handle_key(KeyCode::Esc.into(), &tx);
        assert_eq!(app.input, "你好");
        app.handle_key(search, &tx);
        app.handle_key(KeyCode::Enter.into(), &tx);
        assert_eq!(app.input, "check disk");
        assert!(!app.busy);
        app.handle_event(
            ui_event("session_changed", "next"),
            &mut ScreenGuard { active: false },
        )
        .unwrap();
        assert!(app.input_history.is_empty());
        assert_eq!(app.draft, (String::new(), 0));
    }

    #[test]
    fn approval_pages_keep_choices_visible_and_ignore_edit_shortcuts() {
        let mut app = app();
        let (tx, _rx) = mpsc::channel();
        let (reply, answers) = mpsc::sync_channel(1);
        app.pending_approval = Some(PendingApproval {
            message: format!("{}last line", "command\n".repeat(20)),
            allow_all: true,
            reply,
        });
        app.handle_paste("y".into());
        assert!(app.input.is_empty());
        for c in ['a', 'y', 'n'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL), &tx);
        }
        assert!(answers.try_recv().is_err());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        assert!(app.last_approval_page.get() > 0);
        for _ in 0..10 {
            app.handle_key(KeyCode::PageDown.into(), &tx);
        }
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("last line") && text.contains("Allow once") && text.contains("Deny"));
        app.handle_key(KeyCode::Enter.into(), &tx);
        assert_eq!(answers.try_recv().unwrap(), "n");
    }

    #[test]
    fn multiline_navigation_and_paste_handle_terminal_line_endings() {
        let mut app = app();
        let (tx, _rx) = mpsc::channel();
        app.handle_paste("一二\r\nab\rc".into());
        assert_eq!(app.input, "一二\nab\nc");
        app.handle_key(KeyCode::Up.into(), &tx);
        app.handle_key(KeyCode::Up.into(), &tx);
        assert_eq!(app.input_cursor, "一".len());
        app.handle_key(KeyCode::End.into(), &tx);
        app.handle_key(KeyCode::Down.into(), &tx);
        app.handle_key(KeyCode::Home.into(), &tx);
        app.handle_key(
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
            &tx,
        );
        assert_eq!(app.input, "一二\n\nc");
    }

    #[test]
    fn completed_turn_dismisses_stale_approval() {
        let mut app = app();
        let mut screen = ScreenGuard { active: false };
        let (reply, _receiver) = mpsc::sync_channel(1);
        app.pending_approval = Some(PendingApproval {
            message: "Allow?".into(),
            allow_all: false,
            reply,
        });
        app.busy = true;
        app.handle_event(ui_event("turn_finished", "runtime limit"), &mut screen)
            .unwrap();
        assert!(app.pending_approval.is_none());
        assert!(!app.busy);
    }

    #[test]
    fn switching_to_yolo_updates_the_live_turn_and_answers_pending_approval() {
        let mut app = app();
        let (requests, _receiver) = mpsc::channel();
        let (updates, mode) = watch::channel(ApprovalMode::OnRisk);
        let (reply, answer) = mpsc::sync_channel(1);
        app.busy = true;
        app.approval_updates = Some(updates);
        app.pending_approval = Some(PendingApproval {
            message: "Modify file?".into(),
            allow_all: false,
            reply,
        });

        for _ in 0..2 {
            app.handle_key(
                KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
                &requests,
            );
        }

        assert_eq!(*mode.borrow(), ApprovalMode::Yolo);
        assert!(app.pending_approval.is_none());
        assert_eq!(answer.try_recv().unwrap(), "y");
    }

    #[test]
    fn yolo_answers_an_approval_event_that_arrives_after_the_switch() {
        let mut app = app();
        let mut screen = ScreenGuard { active: false };
        let (reply, answer) = mpsc::sync_channel(1);
        app.approval_mode = ApprovalMode::Yolo;
        let mut event = ui_event("approval_required", "Modify file?");
        event.approval_reply = Some(reply);

        app.handle_event(event, &mut screen).unwrap();

        assert!(app.pending_approval.is_none());
        assert_eq!(answer.try_recv().unwrap(), "y");
    }

    #[test]
    fn patch_completion_includes_path_and_line_stats() {
        let mut app = app();
        let mut screen = ScreenGuard { active: false };
        let mut event = ui_event("tool_finished", "✓ apply_patch  0.01s  Patch applied");
        event.data = Some(serde_json::json!({
            "diffs": [{
                "path": "/root/NaivePanel/install.sh",
                "added_lines": 1,
                "removed_lines": 2,
                "content_redacted": true
            }]
        }));

        app.handle_event(event, &mut screen).unwrap();

        assert_eq!(
            app.entries[0].text,
            "✓ apply_patch  0.01s  Patch applied  /root/NaivePanel/install.sh  +1 -2"
        );
    }

    #[test]
    fn streamed_large_answers_are_not_duplicated_at_completion() {
        let mut app = app();
        let mut screen = ScreenGuard { active: false };
        let answer = "a".repeat(MAX_ENTRY_BYTES + 100);
        for event in [
            ui_event("assistant_stream_start", ""),
            ui_event("assistant_delta", &answer),
            ui_event("assistant_stream_complete", ""),
            ui_event("final_answer", &answer),
        ] {
            app.handle_event(event, &mut screen).unwrap();
        }
        assert_eq!(app.entries.len(), 1);
        assert!(app.entries[0].text.ends_with(DISPLAY_TRUNCATED));
    }

    #[test]
    fn continued_streamed_answer_is_not_duplicated_at_completion() {
        let mut app = app();
        let mut screen = ScreenGuard { active: false };
        for event in [
            ui_event("assistant_stream_start", ""),
            ui_event("assistant_delta", "Hel"),
            ui_event("assistant_delta", "lo"),
            ui_event("assistant_stream_complete", ""),
            ui_event("final_answer", "Hello"),
        ] {
            app.handle_event(event, &mut screen).unwrap();
        }
        assert_eq!(app.entries.len(), 1);
        assert_eq!(app.entries[0].text, "Hello");
    }

    #[test]
    fn restored_answers_and_chunked_command_output_keep_alignment() {
        let table = "| 名称 | 数量 |\n| --- | --- |\n| 中文 | 2 |";
        let restored = App::new(
            "session".into(),
            "sqlite".into(),
            "test".into(),
            4096,
            vec![StoredMessage {
                role: "assistant".into(),
                content: Some(table.into()),
                tool_calls: None,
                tool_call_id: None,
            }],
            ApprovalMode::OnRisk,
        );
        assert_eq!(restored.entries[0].text, align_markdown_tables(table));
        let mut app = app();
        let data = serde_json::json!({"tool_call_id":"command"});
        app.append_command_output("a  ", Some(&data));
        app.push_activity("heartbeat");
        app.append_command_output("b\n中\t2\n", Some(&data));
        assert_eq!(app.entries[0].text, "a  b\n中\t2\n");
    }
    #[test]
    fn long_transcripts_render_the_latest_text_beyond_u16_scroll_limits() {
        let mut app = app();
        app.push_entry(Entry {
            kind: EntryKind::Assistant,
            text: format!("{}END", "a".repeat(70_000)),
        });
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(3, 25)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("END"), "{text}");
        for _ in 0..30 {
            app.push_activity(&"x".repeat(MAX_ENTRY_BYTES));
        }
        assert!(
            app.entries
                .iter()
                .map(|entry| entry.text.len())
                .sum::<usize>()
                <= MAX_TRANSCRIPT_BYTES
        );
    }

    use super::*;

    fn app() -> App {
        App::new(
            "session".into(),
            "tmpfs-json".into(),
            "test".into(),
            16_384,
            Vec::new(),
            ApprovalMode::OnRisk,
        )
    }

    #[test]
    fn history_retains_the_latest_hundred_prompts() {
        let mut app = app();
        let (sender, _receiver) = mpsc::channel();
        for index in 0..105 {
            app.busy = false;
            app.set_input(format!("prompt {index}"));
            app.submit(&sender);
        }
        assert_eq!(app.input_history.len(), 100);
        assert_eq!(app.input_history[0], "prompt 5");
        app.previous_prompt();
        assert_eq!(app.input, "prompt 104");
    }

    #[test]
    fn pruning_activity_keeps_the_streaming_entry_index_valid() {
        let mut app = app();
        for _ in 0..499 {
            app.push_activity("activity");
        }
        app.push_entry(Entry {
            kind: EntryKind::Assistant,
            text: "hello".into(),
        });
        app.streaming_index = Some(499);
        for _ in 0..20 {
            app.push_activity("more activity");
        }
        assert_eq!(app.entries.len(), 500);
        assert_eq!(app.entries[app.streaming_index.unwrap()].text, "hello");
    }

    #[test]
    fn absolute_path_prompts_are_sent_and_displayed_with_secrets_masked() {
        let mut app = app();
        let (sender, receiver) = mpsc::channel();
        app.set_input("/tmp/config token=secret".into());
        app.submit(&sender);
        match receiver.try_recv().unwrap() {
            WorkerRequest::Prompt { prompt, .. } => assert!(prompt.contains("secret")),
            _ => panic!("Expected a model prompt"),
        }
        assert!(!app.entries[0].text.contains("secret"));
    }

    #[test]
    fn enter_does_not_confirm_temporary_session_replacement() {
        let mut app = app();
        let (sender, receiver) = mpsc::channel();
        app.confirmation = Some(Confirmation::NewSession);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &sender);
        assert!(app.confirmation.is_none());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn arrows_and_edits_respect_grapheme_boundaries() {
        let mut app = app();
        let (requests, _) = mpsc::channel();
        let press = |app: &mut App, code| {
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &requests)
        };
        app.handle_paste("你👩‍💻e\u{301}好".into());
        press(&mut app, KeyCode::Right);
        for _ in 0..3 {
            press(&mut app, KeyCode::Left);
        }
        assert_eq!(app.input_cursor, "你".len());
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Delete);
        press(&mut app, KeyCode::Char('真'));
        app.handle_paste("的".into());
        assert_eq!(app.input, "你真的好");
        app.handle_key(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            &requests,
        );
        press(&mut app, KeyCode::Left);
        assert_eq!(app.input_cursor, 0);
        assert_eq!(app.input, "好");
    }

    #[test]
    fn cursor_follows_wrapped_and_scrolled_text() {
        let (_, row, col) = input_layout("abc你好", 3, 4);
        assert_eq!((row, col), (1, 0));
        let (_, row, col) = input_layout("abc你好", "abc你".len(), 4);
        assert_eq!((row, col), (1, 2));
        let mut app = app();
        let (requests, _) = mpsc::channel();
        app.handle_paste("你\n".repeat(8));
        for _ in 0..15 {
            app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &requests);
        }
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(4, 14)
        );
        assert_eq!(terminal.backend().buffer()[(2, 14)].symbol(), "你");
    }

    #[test]
    fn input_cursor_accounts_for_wrapping_chinese_and_trailing_newlines() {
        let (lines, _, column) = input_layout("你好世界a", "你好世界a".len(), 6);
        assert_eq!(lines.len(), 2);
        assert_eq!(column, 3);
        let (lines, _, column) = input_layout("abcdef\n", "abcdef\n".len(), 6);
        assert_eq!(lines.len(), 2);
        assert_eq!(column, 0);
        let (lines, _, column) = input_layout("abcdef", "abcdef".len(), 6);
        assert_eq!(lines.len(), 2);
        assert_eq!(column, 0);
        let (lines, _, column) = input_layout("a\n\n", "a\n\n".len(), 6);
        assert_eq!(lines.len(), 3);
        assert_eq!(column, 0);
    }

    #[test]
    fn small_terminal_and_input_footer_render_without_panics() {
        use ratatui::backend::TestBackend;
        let mut app = app();
        app.set_input("你好\n".into());
        app.context_tokens = Some(2_000);
        for (width, height) in [(1, 1), (12, 8), (100, 30)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw(frame, &app)).unwrap();
            if width == 100 {
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(!text.contains("Model test"));
                assert!(!text.contains("Conversation"));
                assert!(!text.contains("Message"));
                let row = |y| -> String {
                    (0..width)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect()
                };
                let info = row(height - 2);
                assert!(
                    info.contains("on risk · test · CTX:~2.0K / 12% · USAGE:-- · Ready"),
                    "{info}"
                );
                let shortcuts = row(height - 1);
                assert!(shortcuts.contains("Shift+Tab"));
                assert!(!shortcuts.contains("Ready"));
                // Wide-character continuation cells are reset by Ratatui; check
                // full empty rows plus the leading Chinese glyph and padding.
                assert_eq!(
                    terminal.backend().buffer()[(2, height - 5)].bg,
                    INPUT_BACKGROUND
                );
                assert_eq!(
                    terminal.backend().buffer()[(0, height - 5)].bg,
                    INPUT_BACKGROUND
                );
                for y in [height - 6, height - 4, height - 3] {
                    for x in 0..width {
                        assert_eq!(terminal.backend().buffer()[(x, y)].bg, INPUT_BACKGROUND);
                    }
                }
                assert!(!text.contains('│'));
                assert!(!text.contains('┌'));
            }
        }
    }

    #[test]
    fn long_models_keep_context_usage_and_status_on_one_row() {
        let mut app = app();
        app.model_name = "超长模型名称-very-long-model\nwith-many-parameters".into();
        app.context_tokens = Some(8_192);
        app.context_estimated = false;
        app.token_usage_available = true;
        app.input_token_usage = 1000;
        app.output_token_usage = 500;
        let line = info_line(&app, 80);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.width() <= 80, "{text}");
        assert!(
            text.contains("CTX:8.2K / 50% · USAGE:1.5K · Ready"),
            "{text}"
        );
        assert!(text.contains('…'));
        assert!(!text.contains('\n'));
    }

    #[test]
    fn machine_statistics_are_right_aligned_in_the_title_row() {
        use crate::system_stats::SpaceUsage;
        let mut app = app();
        app.system_stats = SystemStats {
            cpu_percent: Some(100.0),
            memory: Some(SpaceUsage {
                used: 1_500_000_000,
                total: 2_000_000_000,
            }),
            disk: Some(SpaceUsage {
                used: 20_000_000_000,
                total: 40_000_000_000,
            }),
        };
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let row: String = (0..120)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect();
        assert!(row.starts_with(" qin "));
        assert!(row.contains(concat!("v", env!("CARGO_PKG_VERSION"))));
        assert!(!row.contains("session"));
        assert!(
            row.ends_with("CPU:100% MEM:500.0MB / 2.0GB DISK:20.0GB / 40.0GB"),
            "{row}"
        );
    }

    #[test]
    fn prompt_padding_placeholder_and_cursor_follow_single_and_multiline_input() {
        let mut app = app();
        let (requests, _) = mpsc::channel();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        // One content row, with blank background rows above and below.
        let buffer = terminal.backend().buffer();
        for y in [19, 21] {
            for x in 0..80 {
                assert_eq!(buffer[(x, y)].symbol(), " ");
                assert_eq!(buffer[(x, y)].bg, INPUT_BACKGROUND);
            }
        }
        assert_eq!(buffer[(0, 20)].symbol(), ">");
        assert_eq!(buffer[(1, 20)].symbol(), " ");
        assert_eq!(buffer[(2, 20)].symbol(), "A");
        assert_eq!(buffer[(2, 20)].fg, INPUT_PLACEHOLDER);
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(2, 20)
        );

        app.set_input("你好".into());
        app.handle_key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
            &requests,
        );
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 19)].symbol(), ">");
        assert_eq!(buffer[(2, 19)].symbol(), "你");
        assert_eq!(buffer[(2, 19)].fg, INPUT_FOREGROUND);
        assert_eq!(buffer[(2, 19)].bg, INPUT_BACKGROUND);
        assert_eq!(buffer[(2, 20)].symbol(), " ");
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(2, 20)
        );

        app.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            &requests,
        );
        assert_eq!(app.input, "你好\n\n");
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        assert_eq!(terminal.backend().buffer()[(0, 18)].symbol(), ">");
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(2, 20)
        );

        app.set_input(
            (0..12)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        // Seven visible content rows keep the final row/cursor in view.
        assert_eq!(buffer[(0, 14)].symbol(), ">");
        let last: String = (2..9).map(|x| buffer[(x, 20)].symbol()).collect();
        assert_eq!(last, "line 11");
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(9, 20)
        );
    }
}
