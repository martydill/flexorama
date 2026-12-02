use crate::formatter;
use crate::input::InputHistory;
use crate::output::{self, OutputSink};
use crate::security::PermissionPrompt;
use ansi_to_tui::IntoText;
use anyhow::Result;
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    },
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
    ExecutableCommand,
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph},
    Terminal,
};
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

const MIN_OUTPUT_HEIGHT: usize = 3;
const INPUT_PREFIX_MAIN: &str = "> ";
const INPUT_PREFIX_CONT: &str = "... ";
const RENDER_INTERVAL: Duration = Duration::from_millis(50);

pub struct Tui {
    state: Arc<Mutex<TuiState>>,
    screen: Arc<Mutex<TuiScreen>>,
    formatter: Arc<Mutex<formatter::CodeFormatter>>,
}

struct TuiState {
    output: OutputBuffer,
    input: String,
    cursor_pos: usize,
    history: InputHistory,
    reverse_search_mode: bool,
    queued: VecDeque<String>,
    output_dirty: bool,
    last_render: Instant,
    output_scroll: usize,
    // Selection tracking
    selection_start: Option<TextPosition>,
    selection_end: Option<TextPosition>,
    selection_active: bool,
    // Todo tracking
    todos: Vec<crate::tools::create_todo::TodoItem>,
    // Thinking state (shows spinner while waiting for LLM)
    thinking: bool,
    thinking_frame: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextPosition {
    line_idx: usize,
    char_offset: usize,
}

impl TextPosition {
    fn new(line_idx: usize, char_offset: usize) -> Self {
        Self {
            line_idx,
            char_offset,
        }
    }

    fn min_max(self, other: Self) -> (Self, Self) {
        if self.line_idx < other.line_idx
            || (self.line_idx == other.line_idx && self.char_offset <= other.char_offset)
        {
            (self, other)
        } else {
            (other, self)
        }
    }
}

struct OutputBuffer {
    /// Styled output lines. The last one is still open for more text.
    lines: Vec<Line<'static>>,
    /// The raw (ANSI-coloured) text of the last line. It is re-parsed on every
    /// write so escape sequences split across writes still come out right.
    pending: String,
    max_lines: usize,
}

struct TuiScreen {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

pub struct TuiSnapshot {
    output_lines: Vec<Line<'static>>,
    queued: Vec<String>,
    input_display: String,
    input_raw: String,
    cursor_pos: usize,
    output_scroll: usize,
    selection_range: Option<(TextPosition, TextPosition)>,
    todos: Vec<crate::tools::create_todo::TodoItem>,
    thinking: bool,
    thinking_frame: usize,
}

pub enum InputResult {
    Submitted(String),
    Cancelled,
    Exit,
}

/// A selection prompt for choosing from a list of options
#[derive(Debug, Clone)]
pub struct SelectionPrompt {
    pub title: String,
    pub options: Vec<String>,
}

struct TuiOutputSink {
    state: Arc<Mutex<TuiState>>,
    screen: Arc<Mutex<TuiScreen>>,
    formatter: Arc<Mutex<formatter::CodeFormatter>>,
}

impl OutputBuffer {
    fn new(max_lines: usize) -> Self {
        Self {
            lines: vec![Line::default()],
            pending: String::new(),
            max_lines: max_lines.max(1),
        }
    }

    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }

        let normalized = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', TAB_EXPANSION);
        let mut parts = normalized.split('\n');

        if let Some(first) = parts.next() {
            self.pending.push_str(first);
            let parsed = parse_ansi_line(&self.pending);
            match self.lines.last_mut() {
                Some(last) => *last = parsed,
                None => self.lines.push(parsed),
            }
        }

        for part in parts {
            self.pending.clear();
            self.pending.push_str(part);
            self.lines.push(parse_ansi_line(&self.pending));
        }

        if self.lines.len() > self.max_lines {
            let overflow = self.lines.len() - self.max_lines;
            self.lines.drain(0..overflow);
        }
    }
}

impl Tui {
    pub fn new(formatter: &formatter::CodeFormatter) -> Result<Self> {
        let mut stdout = io::stdout();
        terminal::enable_raw_mode()?;
        stdout.execute(EnterAlternateScreen)?;
        stdout.execute(EnableBracketedPaste)?;
        stdout.execute(EnableMouseCapture)?;

        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;
        terminal.clear()?;
        terminal.show_cursor()?;

        let state = Arc::new(Mutex::new(TuiState {
            output: OutputBuffer::new(2000),
            input: String::new(),
            cursor_pos: 0,
            history: InputHistory::new(),
            reverse_search_mode: false,
            queued: VecDeque::new(),
            output_dirty: true,
            last_render: Instant::now(),
            output_scroll: 0,
            selection_start: None,
            selection_end: None,
            selection_active: false,
            todos: Vec::new(),
            thinking: false,
            thinking_frame: 0,
        }));

        let screen = Arc::new(Mutex::new(TuiScreen { terminal }));

        Ok(Self {
            state,
            screen,
            formatter: Arc::new(Mutex::new(formatter.clone())),
        })
    }

    pub fn output_sink(&self) -> Arc<dyn OutputSink> {
        Arc::new(TuiOutputSink {
            state: Arc::clone(&self.state),
            screen: Arc::clone(&self.screen),
            formatter: Arc::clone(&self.formatter),
        })
    }

    pub fn render(&self) -> Result<()> {
        let snapshot = {
            let mut guard = self.state.lock().expect("tui state lock");
            let formatter = self.formatter.lock().expect("tui formatter lock");
            guard.output_dirty = false;
            guard.snapshot(&formatter)
        };
        self.render_snapshot(&snapshot)
    }

    /// Force a full render (useful for thinking indicator updates)
    pub fn force_render(&self) -> Result<()> {
        let snapshot = {
            let guard = self.state.lock().expect("tui state lock");
            let formatter = self.formatter.lock().expect("tui formatter lock");
            guard.snapshot(&formatter)
        };
        self.render_snapshot(&snapshot)
    }

    fn render_snapshot(&self, snapshot: &TuiSnapshot) -> Result<()> {
        let mut screen = self.screen.lock().expect("tui screen lock");
        screen.render_frame(snapshot, None)
    }

    pub fn read_input(&self) -> Result<InputResult> {
        loop {
            // Handle poll errors gracefully - on Windows, rapid clicking can cause transient errors
            let has_event = match event::poll(Duration::from_millis(50)) {
                Ok(ready) => ready,
                Err(_) => continue,
            };

            if has_event {
                // Handle read errors gracefully as well
                let evt = match event::read() {
                    Ok(e) => e,
                    Err(_) => continue,
                };

                match evt {
                    Event::Key(key_event) => {
                        if let Some(result) = self.handle_key_event(key_event)? {
                            return Ok(result);
                        }
                    }
                    Event::Paste(pasted) => {
                        self.handle_paste(&pasted)?;
                    }
                    Event::Mouse(mouse_event) => {
                        // Ignore mouse event errors - they're non-critical
                        let _ = self.handle_mouse_event(mouse_event);
                    }
                    Event::Resize(_, _) => {
                        let mut guard = self.state.lock().expect("tui state lock");
                        guard.output_dirty = true;
                        drop(guard);
                        let _ = self.render();
                    }
                    Event::FocusGained | Event::FocusLost => {
                        // Ignore focus events
                    }
                }
            }
        }
    }

    pub fn set_queue(&self, queued: &VecDeque<String>) -> Result<()> {
        {
            let mut guard = self.state.lock().expect("tui state lock");
            guard.queued = queued.clone();
            guard.output_dirty = true;
        }
        self.render()?;
        Ok(())
    }

    pub fn set_todos(&self, todos: &[crate::tools::create_todo::TodoItem]) -> Result<()> {
        {
            let mut guard = self.state.lock().expect("tui state lock");
            guard.todos = todos.to_vec();
            guard.output_dirty = true;
        }
        self.render()?;
        Ok(())
    }

    pub fn prompt_permission(&self, prompt: &PermissionPrompt) -> Option<usize> {
        let mut selected = 0usize;
        let mut buffer = String::new();

        loop {
            let snapshot = {
                let guard = self.state.lock().expect("tui state lock");
                let formatter = self.formatter.lock().expect("tui formatter lock");
                guard.snapshot(&formatter)
            };

            if let Ok(mut screen) = self.screen.lock() {
                let view = PermissionView {
                    prompt,
                    selected,
                    buffer: &buffer,
                };
                let _ = screen.render_frame(&snapshot, Some(&view));
            }

            let event = event::read().ok()?;
            if let Event::Key(key_event) = event {
                if !matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                    continue;
                }
                match key_event.code {
                    KeyCode::Esc => return None,
                    KeyCode::Char('c') if key_event.modifiers.contains(KeyModifiers::CONTROL) => {
                        return None
                    }
                    KeyCode::Enter => {
                        if buffer.is_empty() {
                            return Some(selected);
                        }
                        if let Ok(value) = buffer.parse::<usize>() {
                            if value >= 1 && value <= prompt.options.len() {
                                return Some(value - 1);
                            }
                        }
                        buffer.clear();
                    }
                    KeyCode::Up => {
                        if selected > 0 {
                            selected -= 1;
                        }
                    }
                    KeyCode::Down => {
                        if selected + 1 < prompt.options.len() {
                            selected += 1;
                        }
                    }
                    KeyCode::Backspace => {
                        buffer.pop();
                    }
                    KeyCode::Char(c) if c.is_ascii_digit() => {
                        buffer.push(c);
                        if prompt.options.len() <= 9 {
                            if let Ok(value) = buffer.parse::<usize>() {
                                if value >= 1 && value <= prompt.options.len() {
                                    return Some(value - 1);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Select from a list of options with arrow key navigation.
    /// Returns the selected index or None if cancelled.
    pub fn select_option(&self, prompt: &SelectionPrompt) -> Option<usize> {
        let mut selected = 0usize;
        let mut scroll_offset = 0usize;

        // Reserve lines for the title, scroll indicators and footer.
        let term_height = self.terminal_height().map(usize::from).unwrap_or(24);
        let max_visible = term_height.saturating_sub(6).max(3);

        let result = loop {
            if let Ok(mut screen) = self.screen.lock() {
                let _ = screen.render_selection(prompt, selected, scroll_offset, max_visible);
            }

            let Ok(Event::Key(key_event)) = event::read() else {
                continue;
            };
            if !matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                continue;
            }
            match key_event.code {
                KeyCode::Esc => break None,
                KeyCode::Char('c') if key_event.modifiers.contains(KeyModifiers::CONTROL) => {
                    break None
                }
                KeyCode::Enter => break Some(selected),
                KeyCode::Up | KeyCode::Char('k') => {
                    if selected > 0 {
                        selected -= 1;
                        if selected < scroll_offset {
                            scroll_offset = selected;
                        }
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if selected + 1 < prompt.options.len() {
                        selected += 1;
                        if selected >= scroll_offset + max_visible {
                            scroll_offset = selected.saturating_sub(max_visible - 1);
                        }
                    }
                }
                KeyCode::PageUp => {
                    selected = selected.saturating_sub(max_visible);
                    scroll_offset = scroll_offset.saturating_sub(max_visible);
                }
                KeyCode::PageDown => {
                    let max_idx = prompt.options.len().saturating_sub(1);
                    selected = (selected + max_visible).min(max_idx);
                    scroll_offset = (scroll_offset + max_visible)
                        .min(max_idx.saturating_sub(max_visible.saturating_sub(1)));
                }
                KeyCode::Home => {
                    selected = 0;
                    scroll_offset = 0;
                }
                KeyCode::End => {
                    selected = prompt.options.len().saturating_sub(1);
                    scroll_offset = prompt.options.len().saturating_sub(max_visible);
                }
                _ => {}
            }
        };

        // Redraw the normal TUI over the picker.
        self.state.lock().expect("tui state lock").output_dirty = true;
        let _ = self.render();

        result
    }

    /// Get the current terminal height
    pub fn terminal_height(&self) -> Option<u16> {
        let screen = self.screen.lock().ok()?;
        let size = screen.terminal.size().ok()?;
        Some(size.height)
    }

    /// Start the thinking indicator (shows while waiting for LLM response)
    pub fn start_thinking(&self) {
        let mut guard = self.state.lock().expect("tui state lock");
        guard.thinking = true;
        guard.thinking_frame = 0;
        guard.output_dirty = true;
        drop(guard);
        // Trigger a full render to show the thinking indicator immediately
        let _ = self.force_render();
    }

    /// Stop the thinking indicator
    pub fn stop_thinking(&self) {
        let mut guard = self.state.lock().expect("tui state lock");
        guard.thinking = false;
        guard.thinking_frame = 0;
        guard.output_dirty = true;
        drop(guard);
        // Trigger a full render to hide the thinking indicator
        let _ = self.force_render();
    }

    /// Update the thinking frame (called periodically for animation)
    pub fn update_thinking_frame(&self) {
        let mut guard = self.state.lock().expect("tui state lock");
        if guard.thinking {
            guard.thinking_frame = (guard.thinking_frame + 1) % 12;
            guard.output_dirty = true;
            drop(guard);
            // Trigger a full render to show the updated animation frame
            let _ = self.force_render();
        }
    }

    fn handle_paste(&self, pasted: &str) -> Result<()> {
        let mut guard = self.state.lock().expect("tui state lock");
        guard.history.reset_navigation();
        let normalized = pasted.replace("\r\n", "\n").replace('\r', "\n");
        let cursor_pos = guard.cursor_pos;
        guard.input.insert_str(cursor_pos, &normalized);
        guard.cursor_pos = cursor_pos + normalized.len();
        drop(guard);
        self.render()?;
        Ok(())
    }

    fn handle_mouse_event(&self, event: crossterm::event::MouseEvent) -> Result<()> {
        use crossterm::event::{MouseButton, MouseEventKind};

        // Read the screen size before locking the state: other paths lock the
        // screen first and then the state, so holding both here could deadlock.
        let area = {
            let screen = self.screen.lock().expect("tui screen lock");
            let size = screen.terminal.size()?;
            Rect::new(0, 0, size.width, size.height)
        };
        let mut guard = self.state.lock().expect("tui state lock");
        let mut changed = false;

        match event.kind {
            MouseEventKind::ScrollUp => {
                guard.output_scroll = guard.output_scroll.saturating_add(3);
                changed = true;
            }
            MouseEventKind::ScrollDown => {
                guard.output_scroll = guard.output_scroll.saturating_sub(3);
                changed = true;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // Start selection at click position
                if let Some(pos) =
                    self.screen_to_text_position(area, event.row, event.column, &guard)
                {
                    guard.selection_start = Some(pos);
                    guard.selection_end = Some(pos);
                    guard.selection_active = true;
                    changed = true;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // Extend selection while dragging
                if guard.selection_active {
                    if let Some(pos) =
                        self.screen_to_text_position(area, event.row, event.column, &guard)
                    {
                        guard.selection_end = Some(pos);
                        changed = true;
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                // End drag but keep selection visible
                guard.selection_active = false;
            }
            MouseEventKind::Down(_) | MouseEventKind::Up(_) => {
                // Clear selection on other mouse buttons
                if guard.selection_start.is_some() {
                    guard.selection_start = None;
                    guard.selection_end = None;
                    guard.selection_active = false;
                    changed = true;
                }
            }
            _ => {}
        }

        if changed {
            guard.output_dirty = true;
            drop(guard);
            self.render()?;
        }
        Ok(())
    }

    fn handle_key_event(&self, key_event: KeyEvent) -> Result<Option<InputResult>> {
        if !matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return Ok(None);
        }
        let mut guard = self.state.lock().expect("tui state lock");

        // Handle Ctrl+C specially - copy selection if present, otherwise exit
        if matches!(
            key_event,
            KeyEvent {
                code: KeyCode::Char('c'),
                modifiers: KeyModifiers::CONTROL,
                ..
            }
        ) {
            if guard.selection_start.is_some() {
                // Copy selected text to clipboard
                if let Some(text) = self.get_selected_text(&guard) {
                    // Try to copy to clipboard
                    match arboard::Clipboard::new() {
                        Ok(mut clipboard) => {
                            let _ = clipboard.set_text(text);
                        }
                        Err(_) => {
                            // Clipboard unavailable, silently ignore
                        }
                    }
                }
                // Clear selection after copying
                guard.selection_start = None;
                guard.selection_end = None;
                guard.selection_active = false;
                guard.output_dirty = true;
                drop(guard);
                self.render()?;
                return Ok(None);
            } else {
                // No selection, exit
                return Ok(Some(InputResult::Exit));
            }
        }

        // Clear selection on any other keyboard input
        if guard.selection_start.is_some() {
            guard.selection_start = None;
            guard.selection_end = None;
            guard.selection_active = false;
            guard.output_dirty = true;
        }

        if guard.reverse_search_mode {
            let result = handle_reverse_search_key(&mut guard, key_event);
            drop(guard);
            self.render()?;
            return Ok(result);
        }

        match key_event {
            KeyEvent {
                code: KeyCode::Char('c'),
                modifiers: KeyModifiers::CONTROL,
                ..
            } => {
                // This case is now handled above, but keep it for safety
                return Ok(Some(InputResult::Exit));
            }
            KeyEvent {
                code: KeyCode::Char('r'),
                modifiers: KeyModifiers::CONTROL,
                ..
            } => {
                guard.reverse_search_mode = true;
                let current_input = guard.input.clone();
                guard.history.start_reverse_search(&current_input);
            }
            KeyEvent {
                code: KeyCode::Enter,
                modifiers,
                ..
            } => {
                if modifiers.contains(KeyModifiers::SHIFT) {
                    let cursor_pos = guard.cursor_pos;
                    guard.input.insert(cursor_pos, '\n');
                    guard.cursor_pos = cursor_pos + 1;
                } else {
                    if let Some(extra) = drain_queued_input_after_enter()? {
                        guard.history.reset_navigation();
                        let extra = extra.replace("\r\n", "\n").replace('\r', "\n");
                        let cursor_pos = guard.cursor_pos;
                        guard.input.insert_str(cursor_pos, &extra);
                        guard.cursor_pos = cursor_pos + extra.len();
                        drop(guard);
                        self.render()?;
                        return Ok(None);
                    }
                    let submitted = guard.input.clone();
                    if !submitted.trim().is_empty() {
                        guard.history.add_entry(submitted.clone());
                    }
                    guard.input.clear();
                    guard.cursor_pos = 0;
                    drop(guard);
                    self.render()?;
                    return Ok(Some(InputResult::Submitted(submitted)));
                }
            }
            KeyEvent {
                code: KeyCode::Tab, ..
            } => {
                if let Some(completion) =
                    crate::autocomplete::handle_tab_completion(&guard.input, guard.cursor_pos)
                {
                    guard.input = completion;
                    guard.cursor_pos = guard.input.len();
                }
            }
            KeyEvent {
                code: KeyCode::Backspace,
                ..
            } => {
                if guard.cursor_pos > 0 {
                    let prev = previous_char_boundary(&guard.input, guard.cursor_pos);
                    let cursor_pos = guard.cursor_pos;
                    guard.input.drain(prev..cursor_pos);
                    guard.cursor_pos = prev;
                    guard.history.reset_navigation();
                }
            }
            KeyEvent {
                code: KeyCode::Left,
                ..
            } => {
                guard.cursor_pos = previous_char_boundary(&guard.input, guard.cursor_pos);
            }
            KeyEvent {
                code: KeyCode::Right,
                ..
            } => {
                guard.cursor_pos = next_char_boundary(&guard.input, guard.cursor_pos);
            }
            KeyEvent {
                code: KeyCode::Up, ..
            } => {
                let current_input = guard.input.clone();
                if let Some(new_input) = guard.history.navigate_up(&current_input) {
                    guard.input = new_input;
                    guard.cursor_pos = guard.input.len();
                }
            }
            KeyEvent {
                code: KeyCode::Down,
                ..
            } => {
                if let Some(new_input) = guard.history.navigate_down() {
                    guard.input = new_input;
                    guard.cursor_pos = guard.input.len();
                }
            }
            KeyEvent {
                code: KeyCode::Esc, ..
            } => {
                guard.input.clear();
                guard.cursor_pos = 0;
                drop(guard);
                self.render()?;
                return Ok(Some(InputResult::Cancelled));
            }
            KeyEvent {
                code: KeyCode::Char(c),
                ..
            } => {
                let cursor_pos = guard.cursor_pos;
                guard.input.insert(cursor_pos, c);
                guard.cursor_pos = cursor_pos + c.len_utf8();
                guard.history.reset_navigation();
            }
            _ => {}
        }

        drop(guard);
        self.render()?;
        Ok(None)
    }

    /// Convert screen coordinates to a position in the output buffer.
    fn screen_to_text_position(
        &self,
        area: Rect,
        screen_row: u16,
        screen_col: u16,
        guard: &TuiState,
    ) -> Option<TextPosition> {
        let snapshot = {
            let formatter = self.formatter.lock().expect("tui formatter lock");
            guard.snapshot(&formatter)
        };
        let layout = compute_frame_layout(&snapshot, area);
        let output = layout.output;
        if screen_row < output.y || screen_row >= output.y + output.height || output.width == 0 {
            return None;
        }

        let rows = wrap_output(&snapshot.output_lines, output.width as usize);
        let first = first_visible_row(rows.len(), output.height as usize, snapshot.output_scroll);
        let row = rows.get(first + (screen_row - output.y) as usize)?;
        let col = screen_col.saturating_sub(output.x) as usize;
        let char_offset = row.char_start + col_to_char_offset(&row.line, col);

        Some(TextPosition::new(
            row.line_idx,
            char_offset.min(row.char_end),
        ))
    }

    /// Extract selected text from the output buffer
    fn get_selected_text(&self, guard: &TuiState) -> Option<String> {
        let (start, end) = guard.selection_start?.min_max(guard.selection_end?);

        let mut parts = Vec::new();
        for line_idx in start.line_idx..=end.line_idx {
            let Some(line) = guard.output.lines.get(line_idx) else {
                break;
            };
            let chars: Vec<char> = line_plain(line).chars().collect();
            let from = if line_idx == start.line_idx {
                start.char_offset.min(chars.len())
            } else {
                0
            };
            let to = if line_idx == end.line_idx {
                (end.char_offset + 1).min(chars.len())
            } else {
                chars.len()
            };
            parts.push(chars[from..to.max(from)].iter().collect::<String>());
        }

        let result = parts.join("\n");
        (!result.is_empty()).then_some(result)
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        output::clear_output_sink();
        let _ = self.screen.lock().map(|mut screen| screen.reset());
        let mut stdout = io::stdout();
        let _ = stdout.execute(DisableBracketedPaste);
        let _ = stdout.execute(DisableMouseCapture);
        let _ = stdout.execute(LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

impl TuiState {
    fn snapshot(&self, formatter: &formatter::CodeFormatter) -> TuiSnapshot {
        let (input_display, input_raw, cursor_pos) = if self.reverse_search_mode {
            let state = self.history.get_reverse_search_state();
            let prompt = format!(
                "(reverse-i-search)`{}`: {}",
                state.search_query,
                state
                    .matched_entry
                    .clone()
                    .unwrap_or_else(|| "".to_string())
            );
            let cursor_pos = prompt.len();
            (prompt.clone(), prompt, cursor_pos)
        } else {
            (
                formatter.format_input_with_file_highlighting(&self.input),
                self.input.clone(),
                self.cursor_pos,
            )
        };

        let selection_range =
            if let (Some(start), Some(end)) = (self.selection_start, self.selection_end) {
                Some(start.min_max(end))
            } else {
                None
            };

        TuiSnapshot {
            output_lines: self.output.lines.clone(),
            queued: self.queued.iter().cloned().collect(),
            input_display,
            input_raw,
            cursor_pos,
            output_scroll: self.output_scroll,
            selection_range,
            todos: self.todos.clone(),
            thinking: self.thinking,
            thinking_frame: self.thinking_frame,
        }
    }
}

/// The permission prompt drawn at the bottom of the output pane while it is open.
struct PermissionView<'a> {
    prompt: &'a PermissionPrompt,
    selected: usize,
    buffer: &'a str,
}

impl TuiScreen {
    fn render_frame(
        &mut self,
        snapshot: &TuiSnapshot,
        permission: Option<&PermissionView<'_>>,
    ) -> Result<()> {
        self.terminal.draw(|frame| {
            let layout = compute_frame_layout(snapshot, frame.area());

            let output_text = match permission {
                Some(view) => build_output_text_with_prompt(snapshot, layout.output, view),
                None => build_output_text(snapshot, layout.output),
            };
            frame.render_widget(Paragraph::new(output_text), layout.output);

            if let Some((rect, lines)) = layout.queue {
                let title = format!("Queued ({})", snapshot.queued.len());
                let para = Paragraph::new(lines).block(Block::default().title(title));
                frame.render_widget(para, rect);
            }

            if let Some((rect, lines)) = layout.todo {
                let title = format!("Todos ({})", snapshot.todos.len());
                let para = Paragraph::new(lines).block(Block::default().title(title));
                frame.render_widget(para, rect);
            }

            let (input_text, cursor_row_offset, cursor_col) =
                build_input_text_with_layout(layout.input, &layout.input_layout);

            let title = if snapshot.thinking {
                let spinner_chars = ["▁", "▃", "▄", "▅", "▆", "▇", "█", "▇", "▆", "▅", "▄", "▃"];
                format!("{} Thinking...", spinner_chars[snapshot.thinking_frame])
            } else {
                String::new()
            };
            let input_block = Block::default()
                .borders(Borders::TOP | Borders::BOTTOM)
                .title(title);
            frame.render_widget(Paragraph::new(input_text).block(input_block), layout.input);

            let cursor_row = layout.input.y + 1 + cursor_row_offset;
            frame.set_cursor_position((layout.input.x + cursor_col, cursor_row));
        })?;

        Ok(())
    }

    fn render_selection(
        &mut self,
        prompt: &SelectionPrompt,
        selected: usize,
        scroll_offset: usize,
        max_visible: usize,
    ) -> Result<()> {
        self.terminal.draw(|frame| {
            let lines = build_selection_lines(prompt, selected, scroll_offset, max_visible);
            frame.render_widget(Paragraph::new(lines), frame.area());
        })?;
        Ok(())
    }

    fn reset(&mut self) {
        let _ = self.terminal.clear();
    }
}

impl OutputSink for TuiOutputSink {
    fn write(&self, text: &str, _is_err: bool) {
        let (snapshot, _should_render) = {
            let mut guard = self.state.lock().expect("tui state lock");
            let formatter = self.formatter.lock().expect("tui formatter lock");
            guard.output.push_text(text);
            guard.output_dirty = true;
            guard.last_render = Instant::now();
            if guard.output_scroll > 0 {
                guard.output_scroll = guard.output_scroll.saturating_add(1);
            }
            let should_render = guard.last_render.elapsed() >= RENDER_INTERVAL;
            if should_render {
                guard.output_dirty = false;
                guard.last_render = Instant::now();
            }
            (guard.snapshot(&formatter), should_render)
        };

        if let Ok(mut screen) = self.screen.lock() {
            let _ = screen.render_frame(&snapshot, None);
        }
    }

    fn flush(&self) {
        if let Ok(mut screen) = self.screen.lock() {
            let snapshot = {
                let mut guard = self.state.lock().expect("tui state lock");
                let formatter = self.formatter.lock().expect("tui formatter lock");
                guard.output_dirty = false;
                guard.last_render = Instant::now();
                guard.snapshot(&formatter)
            };
            let _ = screen.render_frame(&snapshot, None);
        }
    }
}

fn handle_reverse_search_key(guard: &mut TuiState, key_event: KeyEvent) -> Option<InputResult> {
    match key_event {
        KeyEvent {
            code: KeyCode::Enter,
            ..
        } => {
            if let Some(matched_entry) = guard.history.finish_reverse_search() {
                guard.input = matched_entry;
                guard.cursor_pos = guard.input.len();
            }
            guard.reverse_search_mode = false;
            None
        }
        KeyEvent {
            code: KeyCode::Esc, ..
        } => {
            guard.input = guard.history.cancel_reverse_search();
            guard.cursor_pos = guard.input.len();
            guard.reverse_search_mode = false;
            None
        }
        KeyEvent {
            code: KeyCode::Backspace,
            ..
        } => {
            let state = guard.history.get_reverse_search_state();
            let mut query = state.search_query.clone();
            if !query.is_empty() {
                query.pop();
                guard.history.update_reverse_search(&query);
            }
            None
        }
        KeyEvent {
            code: KeyCode::Char('r'),
            modifiers: KeyModifiers::CONTROL,
            ..
        }
        | KeyEvent {
            code: KeyCode::Char('r'),
            ..
        } => {
            guard.history.reverse_search_next();
            None
        }
        KeyEvent {
            code: KeyCode::Up, ..
        } => {
            guard.history.reverse_search_prev();
            None
        }
        KeyEvent {
            code: KeyCode::Down,
            ..
        } => {
            guard.history.reverse_search_next();
            None
        }
        KeyEvent {
            code: KeyCode::Char(c),
            ..
        } => {
            let state = guard.history.get_reverse_search_state();
            let mut query = state.search_query.clone();
            query.push(c);
            guard.history.update_reverse_search(&query);
            None
        }
        _ => None,
    }
}

// =============================================================================
// Styled text helpers
//
// Output arrives as ANSI-coloured strings (from the formatter and tools). It is
// converted to ratatui `Line`s once, in `OutputBuffer::push_text`; everything
// after that point (wrapping, selection, layout) works on styled spans.
// =============================================================================

/// Tabs have no fixed cell width, so they are expanded before measuring.
const TAB_EXPANSION: &str = "    ";

/// Parses one line of ANSI-coloured text (no newlines) into a styled `Line`.
fn parse_ansi_line(raw: &str) -> Line<'static> {
    if !raw.contains('\x1b') {
        return Line::raw(raw.to_string());
    }
    match raw.into_text() {
        Ok(text) => {
            let spans: Vec<Span<'static>> = text
                .lines
                .into_iter()
                .flat_map(|line| {
                    let line_style = line.style;
                    line.spans.into_iter().map(move |span| {
                        let style = line_style.patch(span.style);
                        span.style(style)
                    })
                })
                .collect();
            Line::from(spans)
        }
        Err(_) => Line::raw(raw.replace('\x1b', "")),
    }
}

/// The unstyled text of a line.
fn line_plain(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn char_width(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// Hard-wraps a styled line into rows of at most `width` terminal cells, keeping
/// each span's style. Returns each row with the range of characters of `line` it
/// holds. Always returns at least one row.
fn wrap_line(line: &Line<'_>, width: usize) -> Vec<(Line<'static>, usize, usize)> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut row_width = 0usize;
    let mut row_start = 0usize;
    let mut char_idx = 0usize;

    for span in &line.spans {
        let style = line.style.patch(span.style);
        let mut current = String::new();
        for c in span.content.chars() {
            let w = char_width(c);
            if row_width > 0 && row_width + w > width {
                if !current.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut current), style));
                }
                rows.push((Line::from(std::mem::take(&mut spans)), row_start, char_idx));
                row_start = char_idx;
                row_width = 0;
            }
            current.push(c);
            row_width += w;
            char_idx += 1;
        }
        if !current.is_empty() {
            spans.push(Span::styled(current, style));
        }
    }
    rows.push((Line::from(spans), row_start, char_idx));
    rows
}

/// One screen row of the output pane.
#[derive(Debug, Clone)]
struct WrappedRow {
    line: Line<'static>,
    /// Index of the output line this row belongs to.
    line_idx: usize,
    /// Characters `char_start..char_end` of that output line are on this row.
    char_start: usize,
    char_end: usize,
}

fn wrap_output(lines: &[Line<'static>], width: usize) -> Vec<WrappedRow> {
    let mut rows = Vec::new();
    for (line_idx, line) in lines.iter().enumerate() {
        for (row, char_start, char_end) in wrap_line(line, width) {
            rows.push(WrappedRow {
                line: row,
                line_idx,
                char_start,
                char_end,
            });
        }
    }
    if rows.is_empty() {
        rows.push(WrappedRow {
            line: Line::default(),
            line_idx: 0,
            char_start: 0,
            char_end: 0,
        });
    }
    rows
}

/// Index of the first wrapped row shown when `height` rows fit and the view is
/// scrolled `scroll_from_bottom` rows up from the end.
fn first_visible_row(total_rows: usize, height: usize, scroll_from_bottom: usize) -> usize {
    let max_scroll = total_rows.saturating_sub(height);
    max_scroll - scroll_from_bottom.min(max_scroll)
}

/// Maps a screen column within a row to the index of the character drawn there
/// (or the row's character count when the column is past the end).
fn col_to_char_offset(line: &Line<'_>, col: usize) -> usize {
    let mut cells = 0usize;
    let mut chars = 0usize;
    for c in line.spans.iter().flat_map(|span| span.content.chars()) {
        let w = char_width(c);
        if cells + w > col {
            break;
        }
        cells += w;
        chars += 1;
    }
    chars
}

/// Returns `line` with characters `start..end` shown reversed, keeping their colours.
fn highlight_chars(line: &Line<'static>, start: usize, end: usize) -> Line<'static> {
    if start >= end {
        return line.clone();
    }
    let mut spans = Vec::new();
    let mut idx = 0usize;
    for span in &line.spans {
        let mut before = String::new();
        let mut inside = String::new();
        let mut after = String::new();
        for c in span.content.chars() {
            if idx < start {
                before.push(c);
            } else if idx < end {
                inside.push(c);
            } else {
                after.push(c);
            }
            idx += 1;
        }
        if !before.is_empty() {
            spans.push(Span::styled(before, span.style));
        }
        if !inside.is_empty() {
            spans.push(Span::styled(
                inside,
                span.style.add_modifier(Modifier::REVERSED),
            ));
        }
        if !after.is_empty() {
            spans.push(Span::styled(after, span.style));
        }
    }
    Line::from(spans).style(line.style)
}

/// The part of `row` covered by the (inclusive) selection, relative to the row.
fn selection_in_row(
    row: &WrappedRow,
    sel_start: TextPosition,
    sel_end: TextPosition,
) -> Option<(usize, usize)> {
    if row.line_idx < sel_start.line_idx || row.line_idx > sel_end.line_idx {
        return None;
    }
    let lo = if row.line_idx == sel_start.line_idx {
        sel_start.char_offset
    } else {
        0
    };
    let hi = if row.line_idx == sel_end.line_idx {
        sel_end.char_offset + 1
    } else {
        usize::MAX
    };
    let start = lo.max(row.char_start);
    let end = hi.min(row.char_end);
    (start < end).then(|| (start - row.char_start, end - row.char_start))
}

/// Wraps `line` to fit after `prefix`, putting `prefix` on the first row and
/// matching blank padding on the rest.
fn wrap_with_prefix(prefix: Span<'static>, line: &Line<'_>, width: usize) -> Vec<Line<'static>> {
    let prefix_width = prefix.width();
    let available = width.saturating_sub(prefix_width).max(1);
    let padding = Span::styled(" ".repeat(prefix_width), prefix.style);
    wrap_line(line, available)
        .into_iter()
        .enumerate()
        .map(|(idx, (row, _, _))| {
            let lead = if idx == 0 {
                prefix.clone()
            } else {
                padding.clone()
            };
            let mut spans = Vec::with_capacity(row.spans.len() + 1);
            spans.push(lead);
            spans.extend(row.spans);
            Line::from(spans)
        })
        .collect()
}

// =============================================================================
// Frame layout
// =============================================================================

struct FrameLayout {
    output: Rect,
    queue: Option<(Rect, Vec<Line<'static>>)>,
    todo: Option<(Rect, Vec<Line<'static>>)>,
    input: Rect,
    input_layout: InputLayout,
}

/// Splits the screen into output, queue, todo and input panes. Used both to draw
/// a frame and to map mouse positions back to output text.
fn compute_frame_layout(snapshot: &TuiSnapshot, area: Rect) -> FrameLayout {
    let width = area.width as usize;
    let max_input_height = area.height.saturating_sub(MIN_OUTPUT_HEIGHT as u16).max(2);
    let input_layout = build_input_layout(snapshot, width);
    let input_height = (input_layout.lines.len().max(1) + 2).min(max_input_height as usize) as u16;

    let max_queue_height = area
        .height
        .saturating_sub(MIN_OUTPUT_HEIGHT as u16 + input_height);
    let (queue_height, queue_lines) = build_queue_layout(snapshot, width, max_queue_height);

    let max_todo_height = area
        .height
        .saturating_sub(MIN_OUTPUT_HEIGHT as u16 + input_height + queue_height);
    let (todo_height, todo_lines) = build_todo_layout(snapshot, width, max_todo_height);

    let output_height = area
        .height
        .saturating_sub(input_height + queue_height + todo_height);

    let chunks = Layout::vertical([
        Constraint::Length(output_height),
        Constraint::Length(queue_height),
        Constraint::Length(todo_height),
        Constraint::Length(input_height),
    ])
    .split(area);

    FrameLayout {
        output: chunks[0],
        queue: (queue_height > 0).then(|| (chunks[1], queue_lines)),
        todo: (todo_height > 0).then(|| (chunks[2], todo_lines)),
        input: chunks[3],
        input_layout,
    }
}

// =============================================================================
// Output pane
// =============================================================================

fn build_output_text(snapshot: &TuiSnapshot, rect: Rect) -> Text<'static> {
    if rect.height == 0 || rect.width == 0 {
        return Text::default();
    }

    let height = rect.height as usize;
    let rows = wrap_output(&snapshot.output_lines, rect.width as usize);
    let first = first_visible_row(rows.len(), height, snapshot.output_scroll);

    let lines: Vec<Line<'static>> = rows
        .into_iter()
        .skip(first)
        .take(height)
        .map(|row| match snapshot.selection_range {
            Some((start, end)) => match selection_in_row(&row, start, end) {
                Some((hl_start, hl_end)) => highlight_chars(&row.line, hl_start, hl_end),
                None => row.line,
            },
            None => row.line,
        })
        .collect();

    Text::from(lines)
}

fn build_output_text_with_prompt(
    snapshot: &TuiSnapshot,
    rect: Rect,
    view: &PermissionView<'_>,
) -> Text<'static> {
    if rect.height == 0 || rect.width == 0 {
        return Text::default();
    }

    let width = rect.width as usize;
    let height = rect.height as usize;
    let mut lines: Vec<Line<'static>> = wrap_output(&snapshot.output_lines, width)
        .into_iter()
        .map(|row| row.line)
        .collect();

    lines.push(Line::default());
    lines.extend(build_permission_lines(
        view.prompt,
        view.selected,
        view.buffer,
        width,
    ));

    let start = lines.len().saturating_sub(height);
    Text::from(lines.split_off(start))
}

fn build_permission_lines(
    prompt: &PermissionPrompt,
    selected: usize,
    buffer: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let summary = parse_ansi_line(&prompt.summary).patch_style(Modifier::BOLD);
    lines.extend(
        wrap_line(&summary, width)
            .into_iter()
            .map(|(row, _, _)| row),
    );

    if !prompt.detail.is_empty() {
        lines.push(Line::default());
        for detail in prompt.detail.lines() {
            let detail = parse_ansi_line(&detail.replace('\t', TAB_EXPANSION));
            lines.extend(wrap_line(&detail, width).into_iter().map(|(row, _, _)| row));
        }
    }

    lines.push(Line::default());
    for (idx, option) in prompt.options.iter().enumerate() {
        let is_selected = idx == selected;
        let style = if is_selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        let prefix = Span::styled(if is_selected { "> " } else { "  " }, style);
        let label = Line::styled(format!("{}. {}", idx + 1, option), style);
        lines.extend(wrap_with_prefix(prefix, &label, width));
    }

    if !buffer.is_empty() {
        lines.push(Line::default());
        lines.push(Line::raw(format!("Selection: {}", buffer)));
    }

    lines
}

fn build_selection_lines(
    prompt: &SelectionPrompt,
    selected: usize,
    scroll_offset: usize,
    max_visible: usize,
) -> Vec<Line<'static>> {
    let hint = Style::default().fg(Color::DarkGray);
    let visible_end = (scroll_offset + max_visible).min(prompt.options.len());
    let mut lines = vec![
        Line::styled(
            prompt.title.clone(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Line::default(),
    ];

    if scroll_offset > 0 {
        lines.push(Line::styled(
            format!("  ↑ {} more above", scroll_offset),
            hint,
        ));
    }

    for idx in scroll_offset..visible_end {
        let option = &prompt.options[idx];
        if idx == selected {
            lines.push(Line::styled(
                format!("> {}", option),
                Style::default().add_modifier(Modifier::REVERSED),
            ));
        } else {
            lines.push(Line::raw(format!("  {}", option)));
        }
    }

    let remaining = prompt.options.len().saturating_sub(visible_end);
    if remaining > 0 {
        lines.push(Line::styled(format!("  ↓ {} more below", remaining), hint));
    }

    lines.push(Line::default());
    lines.push(Line::styled(
        format!(
            "({}/{}) ↑/↓ navigate, Enter select, Esc cancel",
            selected + 1,
            prompt.options.len()
        ),
        hint,
    ));
    lines
}

// =============================================================================
// Queue and todo panes
// =============================================================================

fn build_queue_layout(
    snapshot: &TuiSnapshot,
    width: usize,
    max_height: u16,
) -> (u16, Vec<Line<'static>>) {
    if snapshot.queued.is_empty() || max_height < 3 || width == 0 {
        return (0, Vec::new());
    }

    let inner_height = max_height.saturating_sub(2) as usize;
    let queue_lines = build_queue_lines(&snapshot.queued, width, inner_height);
    if queue_lines.is_empty() {
        return (0, Vec::new());
    }

    let height = (queue_lines.len() + 2).min(max_height as usize) as u16;
    (height, queue_lines)
}

fn build_queue_lines(queue: &[String], width: usize, max_lines: usize) -> Vec<Line<'static>> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }

    let mut lines = Vec::new();
    let mut items_rendered = 0usize;
    let mut truncated = false;

    'items: for (idx, item) in queue.iter().enumerate() {
        let prefix = format!("{}) ", idx + 1);
        let padding = " ".repeat(prefix.len());
        for (part_idx, part) in item.split('\n').enumerate() {
            let lead = if part_idx == 0 { &prefix } else { &padding };
            let part = Line::raw(part.replace('\t', TAB_EXPANSION));
            for row in wrap_with_prefix(Span::raw(lead.clone()), &part, width) {
                if lines.len() >= max_lines {
                    truncated = true;
                    break 'items;
                }
                lines.push(row);
            }
        }
        items_rendered += 1;
        if lines.len() >= max_lines {
            break;
        }
    }

    if truncated && !lines.is_empty() {
        let remaining = queue.len().saturating_sub(items_rendered);
        let indicator: String = format!("... ({} more)", remaining.max(1))
            .chars()
            .take(width)
            .collect();
        let last_idx = lines.len() - 1;
        lines[last_idx] = Line::raw(indicator);
    }

    lines
}

fn build_todo_layout(
    snapshot: &TuiSnapshot,
    width: usize,
    max_height: u16,
) -> (u16, Vec<Line<'static>>) {
    if snapshot.todos.is_empty()
        || snapshot.todos.iter().all(|todo| todo.completed)
        || max_height < 3
        || width == 0
    {
        return (0, Vec::new());
    }

    let inner_height = max_height.saturating_sub(2) as usize;
    let todo_lines = build_todo_lines(&snapshot.todos, width, inner_height);
    if todo_lines.is_empty() {
        return (0, Vec::new());
    }

    let height = (todo_lines.len() + 2).min(max_height as usize) as u16;
    (height, todo_lines)
}

fn build_todo_lines(
    todos: &[crate::tools::create_todo::TodoItem],
    width: usize,
    max_lines: usize,
) -> Vec<Line<'static>> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }

    let pending_style = Style::default().add_modifier(Modifier::BOLD);
    let completed_style = pending_style.add_modifier(Modifier::DIM);

    let mut ordered: Vec<_> = todos.iter().filter(|todo| !todo.completed).collect();
    ordered.extend(todos.iter().filter(|todo| todo.completed));
    let item_limit = 10usize.min(ordered.len());

    let mut lines = Vec::new();
    for todo in ordered.iter().take(item_limit) {
        let (style, check_style, check) = if todo.completed {
            (completed_style, completed_style.fg(Color::Green), "✓")
        } else {
            (pending_style, pending_style, " ")
        };
        let description = Line::styled(todo.description.replace('\t', TAB_EXPANSION), style);
        let prefix_width = "  [ ] ".len();
        let available = width.saturating_sub(prefix_width).max(1);

        for (idx, (row, _, _)) in wrap_line(&description, available).into_iter().enumerate() {
            if lines.len() >= max_lines {
                return lines;
            }
            let mut spans = if idx == 0 {
                vec![
                    Span::styled("  [", style),
                    Span::styled(check, check_style),
                    Span::styled("] ", style),
                ]
            } else {
                vec![Span::styled(" ".repeat(prefix_width), style)]
            };
            spans.extend(row.spans);
            lines.push(Line::from(spans));
        }
    }

    let remaining = ordered.len().saturating_sub(item_limit);
    if remaining > 0 {
        let more = Line::styled(format!("...({} more)...", remaining), pending_style);
        for row in wrap_with_prefix(Span::raw("  "), &more, width) {
            if lines.len() >= max_lines {
                break;
            }
            lines.push(row);
        }
    }

    lines
}

// =============================================================================
// Input pane
// =============================================================================

struct InputLayout {
    lines: Vec<Line<'static>>,
    cursor_row: usize,
    cursor_col: usize,
}

fn build_input_text_with_layout(
    rect: Rect,
    input_layout: &InputLayout,
) -> (Text<'static>, u16, u16) {
    if rect.height < 2 || rect.width == 0 {
        return (Text::default(), 0, 0);
    }

    let width = rect.width as usize;
    let inner_height = rect.height.saturating_sub(2) as usize;

    let mut input_scroll = input_layout.lines.len().saturating_sub(inner_height);
    if input_layout.cursor_row >= input_scroll + inner_height {
        input_scroll = input_layout
            .cursor_row
            .saturating_sub(inner_height.saturating_sub(1));
    }
    if input_layout.cursor_row < input_scroll {
        input_scroll = input_layout.cursor_row;
    }

    let visible: Vec<Line<'static>> = input_layout
        .lines
        .iter()
        .skip(input_scroll)
        .take(inner_height)
        .cloned()
        .collect();

    let cursor_row_offset = input_layout
        .cursor_row
        .saturating_sub(input_scroll)
        .min(inner_height.saturating_sub(1)) as u16;
    let cursor_col = input_layout.cursor_col.min(width.saturating_sub(1)) as u16;

    (Text::from(visible), cursor_row_offset, cursor_col)
}

fn build_input_layout(snapshot: &TuiSnapshot, width: usize) -> InputLayout {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut cursor_row = 0usize;
    let mut cursor_col = INPUT_PREFIX_MAIN.len();
    let mut cursor_padding = None;

    let (cursor_line_idx, cursor_char) =
        cursor_position_in_lines(&snapshot.input_raw, snapshot.cursor_pos);

    for (idx, display_line) in snapshot.input_display.split('\n').enumerate() {
        let prefix = if idx == 0 {
            INPUT_PREFIX_MAIN
        } else {
            INPUT_PREFIX_CONT
        };
        let available = width.saturating_sub(prefix.len()).max(1);
        let styled = parse_ansi_line(display_line);
        let rows = wrap_line(&styled, available);

        if idx == cursor_line_idx {
            // The row holding the cursor is the first one that ends after it. A
            // cursor at the end of a full last row goes to the start of a new row.
            let (row_idx, row_start) = rows
                .iter()
                .position(|(_, _, end)| cursor_char < *end)
                .map(|i| (i, rows[i].1))
                .unwrap_or_else(|| {
                    let last = rows.len() - 1;
                    let (row, start, _) = &rows[last];
                    if row.width() >= available && cursor_char > *start {
                        cursor_padding = Some(" ".repeat(prefix.len()));
                        (last + 1, cursor_char)
                    } else {
                        (last, *start)
                    }
                });
            let col_in_row: usize = rows
                .get(row_idx)
                .map(|(row, _, _)| {
                    row.spans
                        .iter()
                        .flat_map(|span| span.content.chars())
                        .take(cursor_char - row_start)
                        .map(char_width)
                        .sum()
                })
                .unwrap_or(0);
            cursor_row = lines.len() + row_idx;
            cursor_col = prefix.len() + col_in_row;
        }

        let padding = " ".repeat(prefix.len());
        for (row_idx, (row, _, _)) in rows.into_iter().enumerate() {
            let lead = if row_idx == 0 {
                prefix
            } else {
                padding.as_str()
            };
            let mut spans = vec![Span::raw(lead.to_string())];
            spans.extend(row.spans);
            lines.push(Line::from(spans));
        }

        if idx == cursor_line_idx {
            if let Some(padding) = cursor_padding.take() {
                lines.push(Line::raw(padding));
            }
        }
    }

    InputLayout {
        lines,
        cursor_row,
        cursor_col,
    }
}

fn cursor_position_in_lines(text: &str, cursor_pos: usize) -> (usize, usize) {
    let mut line_idx = 0usize;
    let mut col = 0usize;
    let bounded = cursor_pos.min(text.len());

    for ch in text[..bounded].chars() {
        if ch == '\n' {
            line_idx += 1;
            col = 0;
        } else {
            col += 1;
        }
    }

    (line_idx, col)
}

/// When bracketed paste is unavailable, a multiline paste arrives as a burst of Key events.
/// If Enter is pressed and more events are queued immediately, treat it as a paste newline.
fn drain_queued_input_after_enter() -> Result<Option<String>> {
    let mut collected = String::from("\n");
    let mut has_non_newline = false;
    let mut seen_paste = false;

    while event::poll(Duration::from_millis(10))? {
        match event::read()? {
            Event::Paste(pasted) => {
                seen_paste = true;
                if pasted.chars().any(|c| c != '\n' && c != '\r') {
                    has_non_newline = true;
                }
                collected.push_str(&pasted.replace('\r', ""));
            }
            Event::Key(KeyEvent {
                code: KeyCode::Char(c),
                kind: KeyEventKind::Press,
                ..
            }) => {
                if seen_paste {
                    continue;
                }
                if c != '\r' {
                    if c != '\n' {
                        has_non_newline = true;
                    }
                    collected.push(c);
                }
            }
            Event::Key(KeyEvent {
                code: KeyCode::Enter,
                kind: KeyEventKind::Press,
                ..
            }) => {
                if seen_paste {
                    continue;
                }
                collected.push('\n');
            }
            _ => {}
        }
    }

    if has_non_newline {
        Ok(Some(collected))
    } else {
        Ok(None)
    }
}

fn normalize_cursor_pos(text: &str, cursor_pos: usize) -> usize {
    if cursor_pos > text.len() {
        return text.len();
    }

    if text.is_char_boundary(cursor_pos) {
        return cursor_pos;
    }

    let mut pos = cursor_pos;
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn previous_char_boundary(text: &str, cursor_pos: usize) -> usize {
    let pos = normalize_cursor_pos(text, cursor_pos);
    if pos == 0 {
        return 0;
    }

    text[..pos]
        .chars()
        .rev()
        .next()
        .map(|c| pos.saturating_sub(c.len_utf8()))
        .unwrap_or(0)
}

fn next_char_boundary(text: &str, cursor_pos: usize) -> usize {
    let pos = normalize_cursor_pos(text, cursor_pos);
    if pos >= text.len() {
        return text.len();
    }

    text[pos..]
        .chars()
        .next()
        .map(|c| pos + c.len_utf8())
        .unwrap_or(pos)
}

pub fn init_tui_output(formatter: &formatter::CodeFormatter) -> Result<Tui> {
    let tui = Tui::new(formatter)?;
    output::set_output_sink(tui.output_sink());
    tui.render()?;
    Ok(tui)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(line: &Line<'_>) -> String {
        line_plain(line)
    }

    fn wrap_plain(line: &str, width: usize) -> Vec<String> {
        wrap_line(&parse_ansi_line(line), width)
            .iter()
            .map(|(row, _, _)| plain(row))
            .collect()
    }

    fn snapshot_with(output: &[&str], input: &str, cursor_pos: usize) -> TuiSnapshot {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text(&output.join("\n"));
        TuiSnapshot {
            output_lines: if output.is_empty() {
                vec![]
            } else {
                buffer.lines
            },
            queued: vec![],
            input_display: input.to_string(),
            input_raw: input.to_string(),
            cursor_pos,
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        }
    }

    // =============================================================================
    // Styled text Tests
    // =============================================================================

    #[test]
    fn test_parse_ansi_line_plain() {
        let line = parse_ansi_line("Hello");
        assert_eq!(plain(&line), "Hello");
        assert_eq!(line.spans.len(), 1);
        assert_eq!(line.spans[0].style, Style::default());
    }

    #[test]
    fn test_parse_ansi_line_colors() {
        let line = parse_ansi_line("\x1b[31mRed\x1b[0m \x1b[1;32mGreen\x1b[0m");
        assert_eq!(plain(&line), "Red Green");
        let red = line.spans.iter().find(|s| s.content == "Red").unwrap();
        assert_eq!(red.style.fg, Some(Color::Red));
        let green = line.spans.iter().find(|s| s.content == "Green").unwrap();
        assert_eq!(green.style.fg, Some(Color::Green));
        assert!(green.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn test_parse_ansi_line_only_escapes() {
        assert_eq!(plain(&parse_ansi_line("\x1b[31m\x1b[0m")), "");
    }

    #[test]
    fn test_output_buffer_keeps_colors() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("\x1b[34mBlue\x1b[0m text\nnext");
        assert_eq!(buffer.lines.len(), 2);
        assert_eq!(plain(&buffer.lines[0]), "Blue text");
        assert_eq!(buffer.lines[0].spans[0].style.fg, Some(Color::Blue));
        assert_eq!(plain(&buffer.lines[1]), "next");
    }

    #[test]
    fn test_output_buffer_escape_split_across_writes() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("\x1b[3");
        buffer.push_text("1mRed\x1b[0m");
        assert_eq!(plain(&buffer.lines[0]), "Red");
        assert_eq!(buffer.lines[0].spans[0].style.fg, Some(Color::Red));
    }

    #[test]
    fn test_output_buffer_style_continues_across_writes() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("\x1b[32mGre");
        buffer.push_text("en\x1b[0m");
        assert_eq!(plain(&buffer.lines[0]), "Green");
        assert!(buffer.lines[0]
            .spans
            .iter()
            .all(|s| s.style.fg == Some(Color::Green)));
    }

    #[test]
    fn test_output_buffer_expands_tabs() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("a\tb");
        assert_eq!(plain(&buffer.lines[0]), "a    b");
    }

    #[test]
    fn test_wrap_line_no_wrap() {
        assert_eq!(wrap_plain("Hello", 10), vec!["Hello"]);
    }

    #[test]
    fn test_wrap_line_exact_width() {
        assert_eq!(wrap_plain("12345", 5), vec!["12345"]);
    }

    #[test]
    fn test_wrap_line_needs_wrap() {
        assert_eq!(wrap_plain("123456", 5), vec!["12345", "6"]);
        assert_eq!(
            wrap_plain("HelloWorldFooBar", 5),
            vec!["Hello", "World", "FooBa", "r"]
        );
    }

    #[test]
    fn test_wrap_line_empty() {
        assert_eq!(wrap_plain("", 10), vec![""]);
    }

    #[test]
    fn test_wrap_line_zero_width_wraps_per_char() {
        assert_eq!(wrap_plain("abc", 0), vec!["a", "b", "c"]);
    }

    #[test]
    fn test_wrap_line_keeps_styles_across_rows() {
        let rows = wrap_line(&parse_ansi_line("\x1b[31mHelloWorld\x1b[0m"), 5);
        // Escape codes take no space, so there is no stray third row.
        assert_eq!(rows.len(), 2);
        for (row, _, _) in &rows {
            assert!(row.spans.iter().all(|s| s.style.fg == Some(Color::Red)));
        }
        assert_eq!((rows[0].1, rows[0].2), (0, 5));
        assert_eq!((rows[1].1, rows[1].2), (5, 10));
    }

    #[test]
    fn test_wrap_line_wide_chars() {
        // Each CJK character takes two cells.
        assert_eq!(wrap_plain("世界你好", 5), vec!["世界", "你好"]);
    }

    #[test]
    fn test_wrap_output_maps_rows_to_lines() {
        let lines = vec![Line::raw("12345678"), Line::raw("AB")];
        let rows = wrap_output(&lines, 4);
        let summary: Vec<_> = rows
            .iter()
            .map(|r| (plain(&r.line), r.line_idx, r.char_start, r.char_end))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("1234".to_string(), 0, 0, 4),
                ("5678".to_string(), 0, 4, 8),
                ("AB".to_string(), 1, 0, 2),
            ]
        );
    }

    #[test]
    fn test_wrap_output_empty() {
        let rows = wrap_output(&[], 20);
        assert_eq!(rows.len(), 1);
        assert_eq!(plain(&rows[0].line), "");
    }

    #[test]
    fn test_wrap_output_long_line() {
        let rows = wrap_output(&[Line::raw("A".repeat(1000))], 10);
        assert_eq!(rows.len(), 100);
    }

    #[test]
    fn test_first_visible_row() {
        assert_eq!(first_visible_row(10, 4, 0), 6);
        assert_eq!(first_visible_row(10, 4, 2), 4);
        assert_eq!(first_visible_row(10, 4, 100), 0);
        assert_eq!(first_visible_row(3, 4, 0), 0);
    }

    #[test]
    fn test_col_to_char_offset() {
        let line = parse_ansi_line("\x1b[31mRed\x1b[0m Text");
        assert_eq!(col_to_char_offset(&line, 0), 0);
        assert_eq!(col_to_char_offset(&line, 4), 4);
        assert_eq!(col_to_char_offset(&line, 100), 8);
    }

    #[test]
    fn test_col_to_char_offset_wide_chars() {
        let line = Line::raw("a世b");
        assert_eq!(col_to_char_offset(&line, 1), 1);
        assert_eq!(col_to_char_offset(&line, 2), 1); // second cell of 世
        assert_eq!(col_to_char_offset(&line, 3), 2);
    }

    #[test]
    fn test_highlight_chars_keeps_colors() {
        let line = parse_ansi_line("\x1b[31mRedText\x1b[0m");
        let highlighted = highlight_chars(&line, 1, 4);
        assert_eq!(plain(&highlighted), "RedText");
        let selected: Vec<_> = highlighted
            .spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .collect();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].content, "edT");
        assert!(highlighted
            .spans
            .iter()
            .all(|s| s.style.fg == Some(Color::Red)));
    }

    #[test]
    fn test_selection_in_row() {
        let row = WrappedRow {
            line: Line::raw("5678"),
            line_idx: 2,
            char_start: 4,
            char_end: 8,
        };
        let pos = TextPosition::new;
        // Selection inside the row (end is inclusive).
        assert_eq!(selection_in_row(&row, pos(2, 5), pos(2, 6)), Some((1, 3)));
        // Starts on an earlier row of the same line.
        assert_eq!(selection_in_row(&row, pos(2, 1), pos(2, 5)), Some((0, 2)));
        // Line fully inside a multi-line selection.
        assert_eq!(selection_in_row(&row, pos(1, 0), pos(3, 0)), Some((0, 4)));
        // Selection on another line, or on another row of this line.
        assert_eq!(selection_in_row(&row, pos(3, 0), pos(3, 2)), None);
        assert_eq!(selection_in_row(&row, pos(2, 0), pos(2, 2)), None);
    }

    #[test]
    fn test_build_output_text_highlights_selection() {
        let mut snapshot = snapshot_with(&["hello", "world"], "", 0);
        snapshot.selection_range = Some((TextPosition::new(0, 3), TextPosition::new(1, 1)));
        let text = build_output_text(&snapshot, Rect::new(0, 0, 20, 5));
        let reversed: Vec<String> = text
            .lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .map(|s| s.content.to_string())
            .collect();
        assert_eq!(reversed, vec!["lo", "wo"]);
    }

    #[test]
    fn test_build_output_text_scrolls_to_bottom() {
        let snapshot = snapshot_with(&["1", "2", "3", "4", "5"], "", 0);
        let text = build_output_text(&snapshot, Rect::new(0, 0, 10, 2));
        let shown: Vec<String> = text.lines.iter().map(|l| plain(l)).collect();
        assert_eq!(shown, vec!["4", "5"]);
    }

    #[test]
    fn test_compute_frame_layout_fills_screen() {
        let snapshot = snapshot_with(&["out"], "hi", 2);
        let layout = compute_frame_layout(&snapshot, Rect::new(0, 0, 40, 20));
        assert!(layout.queue.is_none());
        assert!(layout.todo.is_none());
        assert_eq!(layout.input.height, 3);
        assert_eq!(layout.output.height, 17);
        assert_eq!(layout.input.y, 17);
    }

    #[test]
    fn test_build_input_layout_cursor_after_full_row() {
        // 8 columns minus the "> " prefix leaves 6 for text.
        let snapshot = snapshot_with(&[], "abcdef", 6);
        let layout = build_input_layout(&snapshot, 8);
        assert_eq!(layout.lines.len(), 2);
        assert_eq!(layout.cursor_row, 1);
        assert_eq!(layout.cursor_col, 2);
    }

    #[test]
    fn test_build_input_layout_cursor_wide_chars() {
        let text = "世界";
        let snapshot = snapshot_with(&[], text, text.len());
        let layout = build_input_layout(&snapshot, 80);
        assert_eq!(layout.cursor_col, 2 + 4);
    }

    #[test]
    fn test_build_input_layout_keeps_highlighting() {
        let mut snapshot = snapshot_with(&[], "see @a.rs", 9);
        snapshot.input_display = "see \x1b[36m@a.rs\x1b[0m".to_string();
        let layout = build_input_layout(&snapshot, 80);
        assert_eq!(plain(&layout.lines[0]), "> see @a.rs");
        let file = layout.lines[0]
            .spans
            .iter()
            .find(|s| s.content == "@a.rs")
            .unwrap();
        assert_eq!(file.style.fg, Some(Color::Cyan));
        assert_eq!(layout.cursor_col, 11);
    }

    #[test]
    fn test_build_todo_lines_styles() {
        use crate::tools::create_todo::TodoItem;
        let todos = vec![
            TodoItem {
                id: "1".into(),
                description: "done".into(),
                completed: true,
            },
            TodoItem {
                id: "2".into(),
                description: "open".into(),
                completed: false,
            },
        ];
        let lines = build_todo_lines(&todos, 40, 10);
        assert_eq!(plain(&lines[0]), "  [ ] open");
        assert_eq!(plain(&lines[1]), "  [✓] done");
        let check = lines[1].spans.iter().find(|s| s.content == "✓").unwrap();
        assert_eq!(check.style.fg, Some(Color::Green));
        assert!(lines[1].spans[3].style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn test_build_selection_lines() {
        let prompt = SelectionPrompt {
            title: "Pick".into(),
            options: (1..=5).map(|i| format!("opt {}", i)).collect(),
        };
        let lines = build_selection_lines(&prompt, 2, 1, 2);
        let shown: Vec<String> = lines.iter().map(|l| plain(l)).collect();
        assert_eq!(
            shown,
            vec![
                "Pick",
                "",
                "  ↑ 1 more above",
                "  opt 2",
                "> opt 3",
                "  ↓ 2 more below",
                "",
                "(3/5) ↑/↓ navigate, Enter select, Esc cancel",
            ]
        );
        assert!(lines[4].style.add_modifier.contains(Modifier::REVERSED));
    }

    // =============================================================================
    // TextPosition Tests
    // =============================================================================

    #[test]
    fn test_text_position_new() {
        let pos = TextPosition::new(5, 10);
        assert_eq!(pos.line_idx, 5);
        assert_eq!(pos.char_offset, 10);
    }

    #[test]
    fn test_text_position_min_max_same_line() {
        let pos1 = TextPosition::new(5, 10);
        let pos2 = TextPosition::new(5, 20);
        let (min, max) = pos1.min_max(pos2);
        assert_eq!(min.line_idx, 5);
        assert_eq!(min.char_offset, 10);
        assert_eq!(max.line_idx, 5);
        assert_eq!(max.char_offset, 20);
    }

    #[test]
    fn test_text_position_min_max_different_lines() {
        let pos1 = TextPosition::new(5, 10);
        let pos2 = TextPosition::new(3, 20);
        let (min, max) = pos1.min_max(pos2);
        assert_eq!(min.line_idx, 3);
        assert_eq!(min.char_offset, 20);
        assert_eq!(max.line_idx, 5);
        assert_eq!(max.char_offset, 10);
    }

    #[test]
    fn test_text_position_min_max_equal_positions() {
        let pos1 = TextPosition::new(5, 10);
        let pos2 = TextPosition::new(5, 10);
        let (min, max) = pos1.min_max(pos2);
        assert_eq!(min.line_idx, 5);
        assert_eq!(min.char_offset, 10);
        assert_eq!(max.line_idx, 5);
        assert_eq!(max.char_offset, 10);
    }

    #[test]
    fn test_text_position_min_max_reversed() {
        let pos1 = TextPosition::new(3, 20);
        let pos2 = TextPosition::new(5, 10);
        let (min, max) = pos2.min_max(pos1);
        assert_eq!(min.line_idx, 3);
        assert_eq!(min.char_offset, 20);
        assert_eq!(max.line_idx, 5);
        assert_eq!(max.char_offset, 10);
    }

    // =============================================================================
    // OutputBuffer Tests
    // =============================================================================

    #[test]
    fn test_output_buffer_new() {
        let buffer = OutputBuffer::new(100);
        assert_eq!(buffer.max_lines, 100);
        assert_eq!(buffer.lines.len(), 1);
        assert_eq!(plain(&buffer.lines[0]), "");
    }

    #[test]
    fn test_output_buffer_push_text_simple() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("Hello, World!");
        assert_eq!(buffer.lines.len(), 1);
        assert_eq!(plain(&buffer.lines[0]), "Hello, World!");
    }

    #[test]
    fn test_output_buffer_push_text_empty() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("");
        assert_eq!(buffer.lines.len(), 1);
        assert_eq!(plain(&buffer.lines[0]), "");
    }

    #[test]
    fn test_output_buffer_push_text_with_newline() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("Line 1\nLine 2\nLine 3");
        assert_eq!(buffer.lines.len(), 3);
        assert_eq!(plain(&buffer.lines[0]), "Line 1");
        assert_eq!(plain(&buffer.lines[1]), "Line 2");
        assert_eq!(plain(&buffer.lines[2]), "Line 3");
    }

    #[test]
    fn test_output_buffer_push_text_with_crlf() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("Line 1\r\nLine 2\r\nLine 3");
        assert_eq!(buffer.lines.len(), 3);
        assert_eq!(plain(&buffer.lines[0]), "Line 1");
        assert_eq!(plain(&buffer.lines[1]), "Line 2");
        assert_eq!(plain(&buffer.lines[2]), "Line 3");
    }

    #[test]
    fn test_output_buffer_push_text_with_cr() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("Line 1\rLine 2\rLine 3");
        assert_eq!(buffer.lines.len(), 3);
        assert_eq!(plain(&buffer.lines[0]), "Line 1");
        assert_eq!(plain(&buffer.lines[1]), "Line 2");
        assert_eq!(plain(&buffer.lines[2]), "Line 3");
    }

    #[test]
    fn test_output_buffer_push_text_multiple_calls() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("First");
        buffer.push_text(" Second");
        buffer.push_text("\nThird");
        assert_eq!(buffer.lines.len(), 2);
        assert_eq!(plain(&buffer.lines[0]), "First Second");
        assert_eq!(plain(&buffer.lines[1]), "Third");
    }

    #[test]
    fn test_output_buffer_push_text_max_lines_limit() {
        let mut buffer = OutputBuffer::new(3);
        buffer.push_text("Line 1\nLine 2\nLine 3\nLine 4\nLine 5");
        assert_eq!(buffer.lines.len(), 3);
        assert_eq!(plain(&buffer.lines[0]), "Line 3");
        assert_eq!(plain(&buffer.lines[1]), "Line 4");
        assert_eq!(plain(&buffer.lines[2]), "Line 5");
    }

    #[test]
    fn test_output_buffer_push_text_trailing_newline() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("Line 1\n");
        assert_eq!(buffer.lines.len(), 2);
        assert_eq!(plain(&buffer.lines[0]), "Line 1");
        assert_eq!(plain(&buffer.lines[1]), "");
    }

    #[test]
    fn test_output_buffer_push_text_leading_newline() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("\nLine 1");
        assert_eq!(buffer.lines.len(), 2);
        assert_eq!(plain(&buffer.lines[0]), "");
        assert_eq!(plain(&buffer.lines[1]), "Line 1");
    }

    // =============================================================================
    // normalize_cursor_pos Tests
    // =============================================================================

    #[test]
    fn test_normalize_cursor_pos_valid() {
        let text = "Hello";
        assert_eq!(normalize_cursor_pos(text, 0), 0);
        assert_eq!(normalize_cursor_pos(text, 3), 3);
        assert_eq!(normalize_cursor_pos(text, 5), 5);
    }

    #[test]
    fn test_normalize_cursor_pos_beyond_end() {
        let text = "Hello";
        assert_eq!(normalize_cursor_pos(text, 10), 5);
    }

    #[test]
    fn test_normalize_cursor_pos_utf8() {
        let text = "Hello 世界";
        // Valid positions
        assert_eq!(normalize_cursor_pos(text, 0), 0);
        assert_eq!(normalize_cursor_pos(text, 6), 6);
        // Position on UTF-8 character boundary
        assert_eq!(normalize_cursor_pos(text, 9), 9);
    }

    #[test]
    fn test_normalize_cursor_pos_empty_string() {
        let text = "";
        assert_eq!(normalize_cursor_pos(text, 0), 0);
        assert_eq!(normalize_cursor_pos(text, 5), 0);
    }

    // =============================================================================
    // previous_char_boundary Tests
    // =============================================================================

    #[test]
    fn test_previous_char_boundary_ascii() {
        let text = "Hello";
        assert_eq!(previous_char_boundary(text, 5), 4);
        assert_eq!(previous_char_boundary(text, 3), 2);
        assert_eq!(previous_char_boundary(text, 1), 0);
        assert_eq!(previous_char_boundary(text, 0), 0);
    }

    #[test]
    fn test_previous_char_boundary_utf8() {
        let text = "世界";
        // Each Chinese character is 3 bytes
        assert_eq!(previous_char_boundary(text, 6), 3);
        assert_eq!(previous_char_boundary(text, 3), 0);
        assert_eq!(previous_char_boundary(text, 0), 0);
    }

    #[test]
    fn test_previous_char_boundary_mixed() {
        let text = "Hello世界";
        assert_eq!(previous_char_boundary(text, 11), 8);
        assert_eq!(previous_char_boundary(text, 8), 5);
        assert_eq!(previous_char_boundary(text, 5), 4);
    }

    #[test]
    fn test_previous_char_boundary_empty() {
        let text = "";
        assert_eq!(previous_char_boundary(text, 0), 0);
    }

    // =============================================================================
    // next_char_boundary Tests
    // =============================================================================

    #[test]
    fn test_next_char_boundary_ascii() {
        let text = "Hello";
        assert_eq!(next_char_boundary(text, 0), 1);
        assert_eq!(next_char_boundary(text, 2), 3);
        assert_eq!(next_char_boundary(text, 4), 5);
        assert_eq!(next_char_boundary(text, 5), 5);
    }

    #[test]
    fn test_next_char_boundary_utf8() {
        let text = "世界";
        // Each Chinese character is 3 bytes
        assert_eq!(next_char_boundary(text, 0), 3);
        assert_eq!(next_char_boundary(text, 3), 6);
        assert_eq!(next_char_boundary(text, 6), 6);
    }

    #[test]
    fn test_next_char_boundary_mixed() {
        let text = "Hello世界";
        assert_eq!(next_char_boundary(text, 0), 1);
        assert_eq!(next_char_boundary(text, 4), 5);
        assert_eq!(next_char_boundary(text, 5), 8);
        assert_eq!(next_char_boundary(text, 8), 11);
        assert_eq!(next_char_boundary(text, 11), 11);
    }

    #[test]
    fn test_next_char_boundary_empty() {
        let text = "";
        assert_eq!(next_char_boundary(text, 0), 0);
    }

    // =============================================================================
    // cursor_position_in_lines Tests
    // =============================================================================

    #[test]
    fn test_cursor_position_in_lines_single_line() {
        let text = "Hello, World!";
        assert_eq!(cursor_position_in_lines(text, 0), (0, 0));
        assert_eq!(cursor_position_in_lines(text, 5), (0, 5));
        assert_eq!(cursor_position_in_lines(text, 13), (0, 13));
    }

    #[test]
    fn test_cursor_position_in_lines_multiple_lines() {
        let text = "Line 1\nLine 2\nLine 3";
        assert_eq!(cursor_position_in_lines(text, 0), (0, 0));
        assert_eq!(cursor_position_in_lines(text, 6), (0, 6));
        assert_eq!(cursor_position_in_lines(text, 7), (1, 0));
        assert_eq!(cursor_position_in_lines(text, 13), (1, 6));
        assert_eq!(cursor_position_in_lines(text, 14), (2, 0));
    }

    #[test]
    fn test_cursor_position_in_lines_at_newline() {
        let text = "Line 1\nLine 2";
        assert_eq!(cursor_position_in_lines(text, 6), (0, 6));
        assert_eq!(cursor_position_in_lines(text, 7), (1, 0));
    }

    #[test]
    fn test_cursor_position_in_lines_empty_lines() {
        let text = "\n\n";
        assert_eq!(cursor_position_in_lines(text, 0), (0, 0));
        assert_eq!(cursor_position_in_lines(text, 1), (1, 0));
        assert_eq!(cursor_position_in_lines(text, 2), (2, 0));
    }

    #[test]
    fn test_cursor_position_in_lines_beyond_end() {
        let text = "Hello";
        assert_eq!(cursor_position_in_lines(text, 100), (0, 5));
    }

    #[test]
    fn test_cursor_position_in_lines_empty_string() {
        let text = "";
        assert_eq!(cursor_position_in_lines(text, 0), (0, 0));
        assert_eq!(cursor_position_in_lines(text, 5), (0, 0));
    }

    // =============================================================================
    // build_queue_lines Tests
    // =============================================================================

    #[test]
    fn test_build_queue_lines_simple() {
        let queue = vec!["First".to_string(), "Second".to_string()];
        let result = build_queue_lines(&queue, 20, 10);
        assert_eq!(result.len(), 2);
        assert_eq!(plain(&result[0]), "1) First");
        assert_eq!(plain(&result[1]), "2) Second");
    }

    #[test]
    fn test_build_queue_lines_empty_queue() {
        let queue: Vec<String> = vec![];
        let result = build_queue_lines(&queue, 20, 10);
        assert_eq!(result.len(), 0);
    }

    #[test]
    fn test_build_queue_lines_zero_width() {
        let queue = vec!["First".to_string()];
        let result = build_queue_lines(&queue, 0, 10);
        assert_eq!(result.len(), 0);
    }

    #[test]
    fn test_build_queue_lines_zero_max_lines() {
        let queue = vec!["First".to_string()];
        let result = build_queue_lines(&queue, 20, 0);
        assert_eq!(result.len(), 0);
    }

    #[test]
    fn test_build_queue_lines_with_wrap() {
        let queue = vec!["VeryLongItemThatNeedsWrapping".to_string()];
        let result = build_queue_lines(&queue, 10, 10);
        assert!(result.len() > 1);
        assert!(plain(&result[0]).starts_with("1) "));
    }

    #[test]
    fn test_build_queue_lines_truncation() {
        let queue = vec![
            "Item 1".to_string(),
            "Item 2".to_string(),
            "Item 3".to_string(),
            "Item 4".to_string(),
            "Item 5".to_string(),
        ];
        let result = build_queue_lines(&queue, 20, 3);
        assert_eq!(result.len(), 3);
        // Should render first 3 items without truncation message
        // because truncation only happens when max_lines is hit during wrapping
        assert_eq!(plain(&result[0]), "1) Item 1");
        assert_eq!(plain(&result[1]), "2) Item 2");
        assert_eq!(plain(&result[2]), "3) Item 3");
    }

    #[test]
    fn test_build_queue_lines_double_digit_numbering() {
        let queue: Vec<String> = (1..=15).map(|i| format!("Item {}", i)).collect();
        let result = build_queue_lines(&queue, 30, 20);
        assert!(plain(&result[9]).starts_with("10) "));
        assert!(plain(&result[14]).starts_with("15) "));
    }

    // =============================================================================
    // build_input_layout Tests
    // =============================================================================

    #[test]
    fn test_build_input_layout_empty() {
        let snapshot = TuiSnapshot {
            output_lines: vec![],
            queued: vec![],
            input_display: String::new(),
            input_raw: String::new(),
            cursor_pos: 0,
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        };
        let layout = build_input_layout(&snapshot, 80);
        assert_eq!(layout.lines.len(), 1);
        assert_eq!(plain(&layout.lines[0]), "> ");
        assert_eq!(layout.cursor_row, 0);
        assert_eq!(layout.cursor_col, 2);
    }

    #[test]
    fn test_build_input_layout_simple_input() {
        let snapshot = TuiSnapshot {
            output_lines: vec![],
            queued: vec![],
            input_display: "Hello".to_string(),
            input_raw: "Hello".to_string(),
            cursor_pos: 5,
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        };
        let layout = build_input_layout(&snapshot, 80);
        assert_eq!(layout.lines.len(), 1);
        assert_eq!(plain(&layout.lines[0]), "> Hello");
        assert_eq!(layout.cursor_row, 0);
        assert_eq!(layout.cursor_col, 7);
    }

    #[test]
    fn test_build_input_layout_multiline() {
        let snapshot = TuiSnapshot {
            output_lines: vec![],
            queued: vec![],
            input_display: "Line 1\nLine 2".to_string(),
            input_raw: "Line 1\nLine 2".to_string(),
            cursor_pos: 13,
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        };
        let layout = build_input_layout(&snapshot, 80);
        assert_eq!(layout.lines.len(), 2);
        assert_eq!(plain(&layout.lines[0]), "> Line 1");
        assert_eq!(plain(&layout.lines[1]), "... Line 2");
    }

    #[test]
    fn test_build_input_layout_cursor_beginning() {
        let snapshot = TuiSnapshot {
            output_lines: vec![],
            queued: vec![],
            input_display: "Hello".to_string(),
            input_raw: "Hello".to_string(),
            cursor_pos: 0,
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        };
        let layout = build_input_layout(&snapshot, 80);
        assert_eq!(layout.cursor_row, 0);
        assert_eq!(layout.cursor_col, 2);
    }

    #[test]
    fn test_build_input_layout_cursor_middle() {
        let snapshot = TuiSnapshot {
            output_lines: vec![],
            queued: vec![],
            input_display: "Hello".to_string(),
            input_raw: "Hello".to_string(),
            cursor_pos: 3,
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        };
        let layout = build_input_layout(&snapshot, 80);
        assert_eq!(layout.cursor_row, 0);
        assert_eq!(layout.cursor_col, 5);
    }

    #[test]
    fn test_build_input_layout_with_wrapping() {
        let snapshot = TuiSnapshot {
            output_lines: vec![],
            queued: vec![],
            input_display: "A".repeat(100),
            input_raw: "A".repeat(100),
            cursor_pos: 50,
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        };
        let layout = build_input_layout(&snapshot, 40);
        // Should have multiple lines due to wrapping
        assert!(layout.lines.len() > 1);
    }

    // =============================================================================
    // Integration Tests
    // =============================================================================

    #[test]
    fn test_cursor_navigation_boundaries() {
        let text = "Hello World";
        let mut pos = 11; // End of string

        // Move backward
        pos = previous_char_boundary(text, pos);
        assert_eq!(pos, 10);

        // Move forward
        pos = next_char_boundary(text, pos);
        assert_eq!(pos, 11);

        // Try to move beyond end
        pos = next_char_boundary(text, pos);
        assert_eq!(pos, 11);
    }

    #[test]
    fn test_utf8_handling_comprehensive() {
        let text = "Hello 世界 World";

        // Test normalization
        assert_eq!(normalize_cursor_pos(text, 0), 0);
        assert_eq!(normalize_cursor_pos(text, 100), text.len());

        // Test navigation
        let pos = 6; // Start of first Chinese character
        let next = next_char_boundary(text, pos);
        assert_eq!(next, 9); // Should skip the 3-byte character

        let prev = previous_char_boundary(text, next);
        assert_eq!(prev, 6); // Should go back to start of character
    }

    // =============================================================================
    // Additional Edge Cases and Integration Tests
    // =============================================================================

    #[test]
    fn test_output_buffer_mixed_line_endings() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("Line 1\r\nLine 2\nLine 3\rLine 4");
        assert_eq!(buffer.lines.len(), 4);
        assert_eq!(plain(&buffer.lines[0]), "Line 1");
        assert_eq!(plain(&buffer.lines[1]), "Line 2");
        assert_eq!(plain(&buffer.lines[2]), "Line 3");
        assert_eq!(plain(&buffer.lines[3]), "Line 4");
    }

    #[test]
    fn test_output_buffer_consecutive_newlines() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("Line 1\n\n\nLine 2");
        assert_eq!(buffer.lines.len(), 4);
        assert_eq!(plain(&buffer.lines[0]), "Line 1");
        assert_eq!(plain(&buffer.lines[1]), "");
        assert_eq!(plain(&buffer.lines[2]), "");
        assert_eq!(plain(&buffer.lines[3]), "Line 2");
    }

    #[test]
    fn test_output_buffer_only_newlines() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("\n\n\n");
        assert_eq!(buffer.lines.len(), 4);
        for line in &buffer.lines {
            assert_eq!(plain(line), "");
        }
    }

    #[test]
    fn test_output_buffer_max_lines_exact() {
        let mut buffer = OutputBuffer::new(3);
        buffer.push_text("Line 1\nLine 2\nLine 3");
        assert_eq!(buffer.lines.len(), 3);
        assert_eq!(plain(&buffer.lines[0]), "Line 1");
        assert_eq!(plain(&buffer.lines[1]), "Line 2");
        assert_eq!(plain(&buffer.lines[2]), "Line 3");
    }

    #[test]
    fn test_text_position_equality() {
        let pos1 = TextPosition::new(5, 10);
        let pos2 = TextPosition::new(5, 10);
        assert_eq!(pos1, pos2);
    }

    #[test]
    fn test_text_position_min_max_boundary() {
        let pos1 = TextPosition::new(0, 0);
        let pos2 = TextPosition::new(1000, 1000);
        let (min, max) = pos1.min_max(pos2);
        assert_eq!(min.line_idx, 0);
        assert_eq!(min.char_offset, 0);
        assert_eq!(max.line_idx, 1000);
        assert_eq!(max.char_offset, 1000);
    }

    #[test]
    fn test_normalize_cursor_pos_at_boundary() {
        let text = "Hello";
        assert_eq!(normalize_cursor_pos(text, 5), 5);
        assert_eq!(normalize_cursor_pos(text, 6), 5);
    }

    #[test]
    fn test_previous_char_boundary_at_start() {
        let text = "Hello";
        assert_eq!(previous_char_boundary(text, 0), 0);
    }

    #[test]
    fn test_next_char_boundary_at_end() {
        let text = "Hello";
        assert_eq!(next_char_boundary(text, 5), 5);
    }

    #[test]
    fn test_cursor_position_in_lines_trailing_newline() {
        let text = "Line 1\n";
        assert_eq!(cursor_position_in_lines(text, 6), (0, 6));
        assert_eq!(cursor_position_in_lines(text, 7), (1, 0));
    }

    #[test]
    fn test_build_queue_lines_single_item() {
        let queue = vec!["Single item".to_string()];
        let result = build_queue_lines(&queue, 50, 10);
        assert_eq!(result.len(), 1);
        assert_eq!(plain(&result[0]), "1) Single item");
    }

    #[test]
    fn test_build_queue_lines_with_newlines() {
        let queue = vec!["Item\nwith\nnewlines".to_string()];
        let result = build_queue_lines(&queue, 50, 10);
        assert!(result.len() >= 1);
        assert!(plain(&result[0]).starts_with("1) "));
    }

    #[test]
    fn test_build_input_layout_cursor_at_end() {
        let snapshot = TuiSnapshot {
            output_lines: vec![],
            queued: vec![],
            input_display: "Test".to_string(),
            input_raw: "Test".to_string(),
            cursor_pos: 4,
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        };
        let layout = build_input_layout(&snapshot, 80);
        assert_eq!(layout.cursor_col, 6); // 2 for "> " + 4 for "Test"
    }

    #[test]
    fn test_build_input_layout_with_unicode() {
        let text = "Hello 世界";
        let snapshot = TuiSnapshot {
            output_lines: vec![],
            queued: vec![],
            input_display: text.to_string(),
            input_raw: text.to_string(),
            cursor_pos: text.len(), // Use actual byte length
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        };
        let layout = build_input_layout(&snapshot, 80);
        assert!(layout.lines.len() >= 1);
        assert!(plain(&layout.lines[0]).contains("Hello 世界"));
    }

    #[test]
    fn test_output_buffer_incremental_push() {
        let mut buffer = OutputBuffer::new(100);
        buffer.push_text("First");
        assert_eq!(buffer.lines.len(), 1);
        assert_eq!(plain(&buffer.lines[0]), "First");

        buffer.push_text(" Second");
        assert_eq!(buffer.lines.len(), 1);
        assert_eq!(plain(&buffer.lines[0]), "First Second");

        buffer.push_text("\nThird");
        assert_eq!(buffer.lines.len(), 2);
        assert_eq!(plain(&buffer.lines[1]), "Third");
    }

    #[test]
    fn test_text_position_min_max_same_line_reverse() {
        let pos1 = TextPosition::new(5, 20);
        let pos2 = TextPosition::new(5, 10);
        let (min, max) = pos1.min_max(pos2);
        assert_eq!(min.line_idx, 5);
        assert_eq!(min.char_offset, 10);
        assert_eq!(max.line_idx, 5);
        assert_eq!(max.char_offset, 20);
    }

    #[test]
    fn test_cursor_position_in_lines_only_newlines() {
        let text = "\n\n\n";
        assert_eq!(cursor_position_in_lines(text, 0), (0, 0));
        assert_eq!(cursor_position_in_lines(text, 1), (1, 0));
        assert_eq!(cursor_position_in_lines(text, 2), (2, 0));
        assert_eq!(cursor_position_in_lines(text, 3), (3, 0));
    }

    #[test]
    fn test_normalize_cursor_pos_with_multibyte() {
        let text = "Hello 世界 World";
        // Test various cursor positions
        let pos = normalize_cursor_pos(text, 0);
        assert_eq!(pos, 0);
        let pos = normalize_cursor_pos(text, 6);
        assert_eq!(pos, 6);
        let pos = normalize_cursor_pos(text, text.len());
        assert_eq!(pos, text.len());
        let pos = normalize_cursor_pos(text, text.len() + 100);
        assert_eq!(pos, text.len());
    }

    #[test]
    fn test_build_queue_lines_very_wide_width() {
        let queue = vec!["Item 1".to_string(), "Item 2".to_string()];
        let result = build_queue_lines(&queue, 1000, 10);
        assert_eq!(result.len(), 2);
        assert_eq!(plain(&result[0]), "1) Item 1");
        assert_eq!(plain(&result[1]), "2) Item 2");
    }

    #[test]
    fn test_previous_char_boundary_multibyte_boundary() {
        let text = "世界";
        // Each character is 3 bytes
        assert_eq!(previous_char_boundary(text, 6), 3);
        assert_eq!(previous_char_boundary(text, 3), 0);
        assert_eq!(previous_char_boundary(text, 0), 0);
    }

    #[test]
    fn test_next_char_boundary_multibyte_boundary() {
        let text = "世界";
        // Each character is 3 bytes
        assert_eq!(next_char_boundary(text, 0), 3);
        assert_eq!(next_char_boundary(text, 3), 6);
        assert_eq!(next_char_boundary(text, 6), 6);
    }

    #[test]
    fn test_output_buffer_very_long_line() {
        let mut buffer = OutputBuffer::new(100);
        let long_line = "A".repeat(10000);
        buffer.push_text(&long_line);
        assert_eq!(buffer.lines.len(), 1);
        assert_eq!(plain(&buffer.lines[0]).len(), 10000);
    }

    #[test]
    fn test_cursor_position_single_char() {
        let text = "A";
        assert_eq!(cursor_position_in_lines(text, 0), (0, 0));
        assert_eq!(cursor_position_in_lines(text, 1), (0, 1));
    }

    #[test]
    fn test_build_input_layout_with_very_long_input() {
        let snapshot = TuiSnapshot {
            output_lines: vec![],
            queued: vec![],
            input_display: "A".repeat(500),
            input_raw: "A".repeat(500),
            cursor_pos: 250,
            output_scroll: 0,
            selection_range: None,
            todos: vec![],
            thinking: false,
            thinking_frame: 0,
        };
        let layout = build_input_layout(&snapshot, 80);
        assert!(layout.lines.len() > 1);
    }
}
