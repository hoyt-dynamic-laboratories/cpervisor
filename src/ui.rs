use crate::config::ResolvedProfile;
use crate::display::{sanitize_display, sanitize_display_mapped, DisplayMode};
use crate::ehrso::Hrs;
use crate::engine::ExchangeOutcome;
use crate::logging::{SharedLog, SharedRawLog};
use crate::provider::{EngineEvent, ProviderContextInfo};
use crate::runner::{Runner, RunnerConfig, RunnerEvent, TelemetryDisplay};
use crate::tools::ToolRuntime;
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::{execute, terminal};
use std::cell::RefCell;
use std::{
    cmp,
    io::{self, Write},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
const LOGO: [&str; 5] = [
    "   ______ ____  ___________    ___________ ____  ____",
    "  / ____// __ \\/ ____/ __ \\ |  / /  _/ ___// __ \\/ __ \\",
    " / /    / /_/ / __/ / /_/ / | / // / \\__ \\/ / / / /_/ /",
    "/ /___ / ____/ /___/ _, _/| |/ // / ___/ / /_/ / _, _/",
    "\\____//_/   /_____/_/ |_| |___/___//____/\\____/_/ |_|",
];

#[derive(Clone)]
pub struct UiConfig {
    pub cockpit: bool,
    pub profile: ResolvedProfile,
    pub context_info: ProviderContextInfo,
    pub tool_runtime: Arc<ToolRuntime>,
    pub instructions: Arc<str>,
    pub(crate) hrs: Hrs,
}
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

struct BufferVisualCache {
    width: usize,
    revision: u64,
    layout: Rc<BufferVisualLayout>,
}

struct TextBuffer {
    chars: Vec<char>,
    cursor: usize,
    revision: u64,
    visual_cache: RefCell<Option<BufferVisualCache>>,
}

impl Clone for TextBuffer {
    fn clone(&self) -> Self {
        Self {
            chars: self.chars.clone(),
            cursor: self.cursor,
            revision: self.revision,
            visual_cache: RefCell::new(None),
        }
    }
}

impl Default for TextBuffer {
    fn default() -> Self {
        Self {
            chars: Vec::new(),
            cursor: 0,
            revision: 0,
            visual_cache: RefCell::new(None),
        }
    }
}

impl TextBuffer {
    fn from_text(text: &str) -> Self {
        let normalized = normalize_newlines(text);
        let chars: Vec<char> = normalized.chars().collect();
        let cursor = chars.len();
        Self {
            chars,
            cursor,
            revision: 0,
            visual_cache: RefCell::new(None),
        }
    }

    fn invalidate_visual_cache(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        *self.visual_cache.get_mut() = None;
    }

    fn as_string(&self) -> String {
        self.chars.iter().collect()
    }

    fn is_blank(&self) -> bool {
        self.chars.iter().all(|ch| ch.is_whitespace())
    }

    fn insert_char(&mut self, ch: char) {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
        self.invalidate_visual_cache();
    }

    fn insert_str(&mut self, text: &str) {
        let block: Vec<char> = normalize_newlines(text).chars().collect();
        let end = self.cursor + block.len();
        self.chars.splice(self.cursor..self.cursor, block);
        self.cursor = end;
        self.invalidate_visual_cache();
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
            self.invalidate_visual_cache();
        }
    }

    fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
            self.invalidate_visual_cache();
        }
    }

    fn move_left(&mut self) {
        let next = self.cursor.saturating_sub(1);
        if next != self.cursor {
            self.cursor = next;
            self.invalidate_visual_cache();
        }
    }

    fn move_right(&mut self) {
        let next = cmp::min(self.cursor + 1, self.chars.len());
        if next != self.cursor {
            self.cursor = next;
            self.invalidate_visual_cache();
        }
    }

    fn line_bounds(&self) -> (usize, usize) {
        let start = self.chars[..self.cursor]
            .iter()
            .rposition(|ch| *ch == '\n')
            .map_or(0, |index| index + 1);
        let end = self.chars[self.cursor..]
            .iter()
            .position(|ch| *ch == '\n')
            .map_or(self.chars.len(), |index| self.cursor + index);
        (start, end)
    }

    fn move_home(&mut self) {
        let next = self.line_bounds().0;
        if next != self.cursor {
            self.cursor = next;
            self.invalidate_visual_cache();
        }
    }

    fn move_end(&mut self) {
        let next = self.line_bounds().1;
        if next != self.cursor {
            self.cursor = next;
            self.invalidate_visual_cache();
        }
    }

    fn move_visual_vertical(&mut self, width: usize, up: bool) {
        let layout = self.visual_layout(width);
        let row = layout.cursor_row;
        let col = layout.cursor_col;
        let target_row = if up {
            let Some(row) = row.checked_sub(1) else {
                return;
            };
            row
        } else {
            if row + 1 >= layout.lines.len() {
                return;
            }
            row + 1
        };
        let Some(line) = layout.lines.get(target_row) else {
            return;
        };
        let next = source_index_for_buffer_column(&line.text, &line.display_boundaries, col);
        drop(layout);
        if next != self.cursor {
            self.cursor = next;
            self.invalidate_visual_cache();
        }
    }

    fn handle_edit_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Left => self.move_left(),
            KeyCode::Right => self.move_right(),
            KeyCode::Home => self.move_home(),
            KeyCode::End => self.move_end(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            _ => return false,
        }
        true
    }

    fn build_visual_layout(&self, width: usize) -> BufferVisualLayout {
        let width = width.max(1);
        let raw = self.as_string();
        let display = sanitize_display_mapped(&raw, DisplayMode::Multiline);
        let chars: Vec<char> = display.text.chars().collect();
        let cursor_display = display
            .source_to_display
            .get(self.cursor)
            .copied()
            .unwrap_or(chars.len());
        let mut lines = Vec::new();
        let mut current = String::new();
        let mut current_boundaries = vec![display.display_to_source[0]];
        let mut display_col = 0usize;
        let mut cursor_row = 0usize;
        let mut cursor_col = 0usize;
        let mut cursor_set = false;

        let push_line =
            |lines: &mut Vec<BufferVisualLine>, text: &mut String, boundaries: &mut Vec<usize>| {
                lines.push(BufferVisualLine {
                    text: std::mem::take(text),
                    display_boundaries: std::mem::take(boundaries),
                });
            };

        for (index, ch) in chars.iter().copied().enumerate() {
            if ch == '\n' {
                if cursor_display == index {
                    cursor_row = lines.len();
                    cursor_col = display_col;
                    cursor_set = true;
                }
                push_line(&mut lines, &mut current, &mut current_boundaries);
                current_boundaries = vec![display.display_to_source[index + 1]];
                display_col = 0;
                if cursor_display == index + 1 {
                    cursor_row = lines.len();
                    cursor_col = 0;
                    cursor_set = true;
                }
                continue;
            }

            let char_width = terminal_char_width(ch);
            if char_width > 0 && display_col > 0 && display_col + char_width > width {
                push_line(&mut lines, &mut current, &mut current_boundaries);
                current_boundaries = vec![display.display_to_source[index]];
                display_col = 0;
            }
            if cursor_display == index {
                cursor_row = lines.len();
                cursor_col = display_col;
                cursor_set = true;
            }
            current.push(ch);
            current_boundaries.push(display.display_to_source[index + 1]);
            display_col = display_col.saturating_add(char_width);
            if display_col >= width {
                push_line(&mut lines, &mut current, &mut current_boundaries);
                current_boundaries = vec![display.display_to_source[index + 1]];
                display_col = 0;
                if cursor_display == index + 1 {
                    cursor_row = lines.len();
                    cursor_col = 0;
                    cursor_set = true;
                }
            }
        }

        if !cursor_set && cursor_display == chars.len() {
            cursor_row = lines.len();
            cursor_col = display_col;
        }
        lines.push(BufferVisualLine {
            text: current,
            display_boundaries: current_boundaries,
        });

        BufferVisualLayout {
            lines,
            cursor_row,
            cursor_col,
        }
    }

    fn visual_layout(&self, width: usize) -> Rc<BufferVisualLayout> {
        let width = width.max(1);
        if let Some(cache) = self.visual_cache.borrow().as_ref() {
            if cache.width == width && cache.revision == self.revision {
                return Rc::clone(&cache.layout);
            }
        }

        let layout = Rc::new(self.build_visual_layout(width));
        *self.visual_cache.borrow_mut() = Some(BufferVisualCache {
            width,
            revision: self.revision,
            layout: Rc::clone(&layout),
        });
        layout
    }
}
#[derive(Clone, Debug)]
struct BufferVisualLine {
    text: String,
    display_boundaries: Vec<usize>,
}

#[derive(Clone, Debug)]
struct BufferVisualLayout {
    lines: Vec<BufferVisualLine>,
    cursor_row: usize,
    cursor_col: usize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiExit {
    Normal,
    SigInt,
}

fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
}

fn is_newline_key(key: &KeyEvent) -> bool {
    (key.code == KeyCode::Enter
        && key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT))
        || (matches!(key.code, KeyCode::Char('j') | KeyCode::Char('J'))
            && key.modifiers.contains(KeyModifiers::CONTROL))
}

pub(crate) fn terminal_char_width(ch: char) -> usize {
    let code = ch as u32;
    if code == 0
        || matches!(code, 0x0300..=0x036f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff | 0xfe00..=0xfe0f | 0xfe20..=0xfe2f | 0xe0100..=0xe01ef)
        || matches!(code, 0x200c | 0x200d)
    {
        return 0;
    }
    if matches!(
        code,
        0x1100..=0x115f
            | 0x2329..=0x232a
            | 0x2e80..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe6f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f300..=0x1faff
            | 0x20000..=0x3fffd
    ) && code != 0x303f
    {
        2
    } else {
        1
    }
}

fn source_index_for_buffer_column(
    text: &str,
    display_boundaries: &[usize],
    target_col: usize,
) -> usize {
    let mut display_col = 0usize;
    for (char_index, ch) in text.chars().enumerate() {
        if target_col <= display_col {
            return display_boundaries
                .get(char_index)
                .copied()
                .unwrap_or_else(|| display_boundaries.last().copied().unwrap_or(0));
        }
        let next_col = display_col.saturating_add(terminal_char_width(ch));
        if target_col < next_col {
            return display_boundaries
                .get(char_index + 1)
                .copied()
                .unwrap_or_else(|| display_boundaries.last().copied().unwrap_or(0));
        }
        display_col = next_col;
    }
    display_boundaries.last().copied().unwrap_or(0)
}
fn format_tok_s(rate: Option<f64>) -> String {
    rate.filter(|rate| rate.is_finite() && *rate > 0.0)
        .map(|rate| format!("{rate:.2}"))
        .unwrap_or_else(|| "--".to_string())
}

fn format_run_runtime(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

#[derive(Default)]
struct Predator {
    frame: [u8; 17],
    next: usize,
    deadline: Option<Instant>,
}
impl Predator {
    fn new() -> Self {
        Self {
            frame: [b' '; 17],
            ..Self::default()
        }
    }
    fn start(&mut self) {
        self.deadline = Some(Instant::now() + STEP);
    }
    fn stop(&mut self) {
        self.deadline = None;
    }
    fn tick(&mut self, now: Instant) -> bool {
        if !self.deadline.is_some_and(|deadline| now >= deadline) {
            return false;
        }

        let phase = self.next / PATTERN.len();
        let step = self.next % PATTERN.len();

        match phase {
            0 => self.frame[step] = PATTERN[step], // write left -> right
            1 => self.frame[step] = b' ',          // wipe left -> right
            2 => {
                let pos = PATTERN.len() - 1 - step;
                self.frame[pos] = PATTERN[pos]; // write right -> left
            }
            _ => {
                let pos = PATTERN.len() - 1 - step;
                self.frame[pos] = b' '; // wipe right -> left
            }
        }

        self.next = (self.next + 1) % (PATTERN.len() * 4);
        self.deadline = Some(now + STEP);
        true
    }
    fn text(&self) -> &str {
        std::str::from_utf8(&self.frame).unwrap_or("                 ")
    }
}

const PATTERN: &[u8; 17] = br"|/-\|\-/|/-\|\-/|";
const HEADER_ROWS: usize = 3;
const STEP: Duration = Duration::from_millis(250);
const HELP: &str = "Enter             Send the draft.
Ctrl-J            Insert a newline.
Bracketed paste   Paste into the draft; Enter sends.
Left/Right        Move the cursor.
Home/End          Move to the start/end of the line.
Backspace/Delete  Delete before/at the cursor.
Ctrl-Up/Down      Move by wrapped row.
Up/Down           Recall earlier/later prompts.
Scrollback        Review output using terminal scrollback.
F4                Toggle cockpit and bare terminal.
Esc               Interrupt the active turn.
Ctrl-C            Exit CPERVISOR.
/help             Show this help.
/status           Show the model and endpoint.
/history [page]    Read a page from this session's HRS.
/exit             Quit CPERVISOR.";

// The terminal owns scrollback. Retain only the visible physical body rows
// so the one crossing the top edge can scroll through the primary margin.
struct Terminal {
    body: std::collections::VecDeque<Option<String>>,
    out: io::BufWriter<io::Stdout>,
    size: (u16, u16),
    // Zero-based primary-screen position. col == width means pending wrap.
    row: usize,
    col: usize,
    editor_rows: usize,
    cursor_row: usize,
    cockpit: bool,
    pinned: bool,
    fields: [String; 10],
    run_header: Option<bool>,
    clock_second: Option<u64>,
    run_second: Option<u64>,
    telemetry: Option<TelemetryDisplay>,
    field_moved: bool,
    frame_visible: bool,
    pending_breaks: usize,
}
impl Terminal {
    fn enter(size: (u16, u16), cockpit: bool) -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut term = Self {
            body: Default::default(),
            out: io::BufWriter::new(io::stdout()),
            size,
            row: 0,
            col: 0,
            editor_rows: 0,
            cursor_row: 0,
            cockpit,
            pinned: false,
            fields: Default::default(),
            run_header: None,
            clock_second: None,
            run_second: None,
            telemetry: None,
            field_moved: false,
            frame_visible: false,
            pending_breaks: 0,
        };
        execute!(term.out, EnableBracketedPaste)?;
        term.out.write_all(b"\x1b[r\x1b[2J\x1b[H")?;
        if term.has_cockpit() {
            term.body.resize_with(term.height(), || Some(String::new()));
        }
        term.pin()?;
        Ok(term)
    }
    fn height(&self) -> usize {
        usize::from(self.size.1.max(1))
    }
    fn width(&self) -> usize {
        usize::from(self.size.0.max(1))
    }
    fn locate(&mut self) -> io::Result<()> {
        write!(
            self.out,
            "\x1b[{};{}H",
            self.row + 1,
            (self.col + 1).min(self.width())
        )
    }
    fn has_cockpit(&self) -> bool {
        self.cockpit && self.height() > HEADER_ROWS
    }
    fn pin(&mut self) -> io::Result<()> {
        if self.pinned || !self.has_cockpit() {
            return Ok(());
        }
        // Make room at the bottom with full-screen LF, so outgoing transcript
        // rows enter the emulator's native primary-screen history.
        let bottom = self.height() - 1;
        let below = self.editor_rows.saturating_sub(self.cursor_row + 1);
        let spill = (self.row + below + HEADER_ROWS).saturating_sub(bottom);
        if spill > 0 {
            write!(self.out, "\x1b[{};1H", bottom + 1)?;
            for _ in 0..spill {
                self.out.write_all(b"\n")?;
                self.body.pop_front();
            }
        }
        self.body.truncate(self.height() - HEADER_ROWS);
        self.out.write_all(b"\x1b[H\x1b[3L")?;
        self.row = (self.row + HEADER_ROWS).saturating_sub(spill).min(bottom);
        self.pinned = true;
        self.fields = Default::default();
        self.run_header = None;
        self.clock_second = None;
        self.run_second = None;
        self.telemetry = None;
        self.locate()
    }
    fn unpin(&mut self) -> io::Result<()> {
        if self.pinned {
            self.out
                .write_all(b"\x1b[H\x1b[2K\x1b[2;1H\x1b[2K\x1b[3;1H\x1b[2K\x1b[H\x1b[3M")?;
            self.body.resize_with(self.height(), || Some(String::new()));
            self.row = self.row.saturating_sub(HEADER_ROWS);
            self.pinned = false;
            self.locate()?;
        }
        Ok(())
    }
    fn newline(&mut self) -> io::Result<()> {
        if !self.has_cockpit() {
            self.col = 0;
            return self.out.write_all(b"\r\n");
        }
        let bottom = self.height() - 1;
        if self.row == bottom && self.pinned {
            if let Some(Some(oldest)) = self.body.front() {
                // Move the three cockpit rows down together. Restore the
                // outgoing body row above them, then scroll the *full* screen
                // once. Header cells return to their positions without repaint.
                self.out.write_all(b"\x1b[1;4r\x1b[H\x1b[L\x1b[r")?;
                self.out.write_all(oldest.as_bytes())?;
                write!(self.out, "\x1b[{};1H", bottom + 1)?;
            } else {
                // A reflowed row has no reliable local copy. Let the emulator
                // carry it into history with the cockpit temporarily removed.
                self.unpin()?;
            }
        }
        if self.row == bottom {
            self.body.pop_front();
            self.body.push_back(Some(String::new()));
        }
        self.out.write_all(b"\r\n")?;
        self.row = (self.row + 1).min(bottom);
        self.col = 0;
        Ok(())
    }
    fn span(&mut self, text: &str, style: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let reset = if style.is_empty() { "" } else { "\x1b[0m" };
        write!(self.out, "{style}{text}{reset}")?;
        let index = self
            .row
            .saturating_sub(if self.pinned { HEADER_ROWS } else { 0 });
        if let Some(Some(row)) = self.body.get_mut(index) {
            row.push_str(style);
            row.push_str(text);
            row.push_str(reset);
        }
        Ok(())
    }
    fn text(&mut self, safe: &str, style: &str) -> io::Result<()> {
        if !self.has_cockpit() {
            if safe.is_empty() {
                return Ok(());
            }
            self.out.write_all(style.as_bytes())?;
            for part in safe.split_inclusive('\n') {
                if let Some(line) = part.strip_suffix('\n') {
                    self.out.write_all(line.as_bytes())?;
                    self.out.write_all(b"\r\n")?;
                } else {
                    self.out.write_all(part.as_bytes())?;
                }
            }
            if !style.is_empty() {
                self.out.write_all(b"\x1b[0m")?;
            }
            // Bare transcript needs only a line-boundary flag. The editor
            // manages its own visual cursor and the emulator handles wrapping.
            self.col = usize::from(!safe.ends_with('\n'));
            return Ok(());
        }
        let mut start = 0;
        for (i, ch) in safe.char_indices() {
            let cells = terminal_char_width(ch);
            if ch == '\n' || (cells > 0 && self.col > 0 && self.col + cells > self.width()) {
                self.span(&safe[start..i], style)?;
                self.newline()?;
                start = i;
                if ch == '\n' {
                    start += 1;
                    continue;
                }
            }
            self.col += cells;
        }
        self.span(&safe[start..], style)
    }
    fn styled(&mut self, safe: &str, color: u8) -> io::Result<()> {
        self.text(safe, &format!("\x1b[38;5;{color}m"))
    }
    fn line(&mut self, raw: &str) -> io::Result<()> {
        self.text(&sanitize_display(raw, DisplayMode::Multiline), "")?;
        if self.col > 0 || raw.is_empty() {
            self.newline()?;
        }
        Ok(())
    }
    fn colored_line(&mut self, raw: &str, color: u8) -> io::Result<()> {
        self.styled(
            &sanitize_display(raw.trim_end_matches('\n'), DisplayMode::Multiline),
            color,
        )?;
        self.newline()
    }
    fn stream(&mut self, raw: &str, color: u8) -> io::Result<()> {
        let safe = sanitize_display(raw, DisplayMode::Multiline);
        if !self.has_cockpit() {
            for _ in 0..std::mem::take(&mut self.pending_breaks) {
                self.newline()?;
            }
            return self.styled(&safe, color);
        }
        let body = safe.trim_end_matches('\n');
        if !body.is_empty() {
            for _ in 0..self.pending_breaks {
                self.newline()?;
            }
            self.pending_breaks = 0;
            self.styled(body, color)?;
        }
        self.pending_breaks += safe.len() - body.len();
        Ok(())
    }
    fn gap(&mut self) -> io::Result<()> {
        self.pending_breaks = 0;
        if self.col > 0 {
            self.newline()?;
        }
        self.newline()
    }
    fn clear_frame(&mut self) -> io::Result<()> {
        if self.frame_visible {
            self.out.write_all(b"\r\x1b[2K")?;
            self.frame_visible = false;
        }
        Ok(())
    }
    fn frame(&mut self, frame: &str) -> io::Result<()> {
        self.clear_frame()?;
        if !frame.trim().is_empty() {
            write!(
                self.out,
                "\r \x1b[38;5;196m{}\x1b[0m\r",
                clip(frame, self.width() - 1)
            )?;
            self.frame_visible = true;
        }
        Ok(())
    }
    fn collating(&mut self) -> io::Result<()> {
        write!(
            self.out,
            "\r\x1b[38;5;100m{}\x1b[0m\r",
            clip("COLLATING", self.width())
        )?;
        self.frame_visible = true;
        Ok(())
    }
    fn field(
        &mut self,
        index: usize,
        row: usize,
        x: usize,
        end: usize,
        value: &str,
        color: u8,
        label_len: usize,
    ) -> io::Result<()> {
        let width = end.saturating_sub(x);
        let value = clip(value, width);
        if self.fields[index] == value {
            return Ok(());
        }
        let old = self.fields[index]
            .chars()
            .map(terminal_char_width)
            .sum::<usize>();
        let new = value.chars().map(terminal_char_width).sum::<usize>();
        write!(self.out, "\x1b[{};{}H", row + 1, x + 1)?;
        let (label, tail) = value.split_at(value.len().min(label_len));
        if !label.is_empty() {
            write!(self.out, "\x1b[38;5;214m{label}")?;
        }
        write!(
            self.out,
            "\x1b[38;5;{color}m{tail}\x1b[0m{}",
            " ".repeat(old.min(width).saturating_sub(new))
        )?;
        self.field_moved = true;
        self.fields[index] = value.to_owned();
        Ok(())
    }
    fn header(
        &mut self,
        model: &str,
        elapsed: Option<Duration>,
        stats: TelemetryDisplay,
    ) -> io::Result<()> {
        self.pin()?;
        if !self.pinned {
            return Ok(());
        }
        let w = self.width();
        let [a, b, c] = columns(w);
        let running = elapsed.is_some();
        if self.run_header != Some(running) {
            self.out.write_all(b"\x1b[H\x1b[2K\x1b[2;1H\x1b[2K")?;
            self.fields = Default::default();
            let version = format!("cpervisor v{}", crate::HUMAN_REVISION);
            let end = if running { a } else { w };
            self.field(0, 0, 0, end, &version, 214, 0)?;
            self.field(1, 1, 0, end, model, if running { 70 } else { 214 }, 0)?;
            if !running {
                self.field(
                    2,
                    0,
                    (version.len() + 12).min(w),
                    w,
                    "/help    F4 toggle bare terminal",
                    100,
                    0,
                )?;
            }
            write!(self.out, "\x1b[3;1H\x1b[38;5;214m{}\x1b[0m", "_".repeat(w))?;
            self.field_moved = true;
            self.run_header = Some(running);
        }
        if let Some(elapsed) = elapsed {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if self.clock_second != Some(now) {
                let (tz, time) = crate::clock::local_clock();
                let tz = sanitize_display(&tz, DisplayMode::SingleLine);
                self.field(4, 0, a, b, &format!("{tz} {time}"), 100, tz.len())?;
                self.clock_second = Some(now);
            }
            if self.run_second != Some(elapsed.as_secs()) {
                self.field(
                    5,
                    1,
                    a,
                    b,
                    &format!("Run {}", format_run_runtime(elapsed)),
                    100,
                    3,
                )?;
                self.run_second = Some(elapsed.as_secs());
            }
            let last = self.telemetry;
            if last.map(|v| v.session_average_tokens_per_second)
                != Some(stats.session_average_tokens_per_second)
            {
                self.field(
                    6,
                    0,
                    b,
                    c,
                    &format!(
                        "  Avg {}",
                        format_tok_s(stats.session_average_tokens_per_second)
                    ),
                    100,
                    5,
                )?;
            }
            if last.map(|v| v.generation_tokens_per_second)
                != Some(stats.generation_tokens_per_second)
            {
                self.field(
                    7,
                    1,
                    b,
                    c,
                    &format!("Tok/s {}", format_tok_s(stats.generation_tokens_per_second)),
                    100,
                    5,
                )?;
            }
            if last.is_none() {
                self.field(8, 0, c, w, "Thinking on", 100, 8)?;
            }
            if last.map(|v| (v.context.used, v.context.effective_context))
                != Some((stats.context.used, stats.context.effective_context))
            {
                self.field(
                    9,
                    1,
                    (c + 1).min(w),
                    w,
                    &format!("Context {}", context_text(stats)),
                    100,
                    7,
                )?;
            }
            self.telemetry = Some(stats);
        }
        if self.field_moved {
            self.locate()?;
            self.field_moved = false;
        }
        Ok(())
    }
    fn resize(&mut self, size: (u16, u16), draft: &TextBuffer) -> io::Result<()> {
        if size == self.size {
            return Ok(());
        }
        self.out.flush()?;
        // The emulator has already resized and may have reflowed both the
        // transcript and the draft. Read its cursor before moving anything.
        let old_width = self.width();
        let new_width = usize::from(size.0.max(1));
        let (x, y) = crossterm::cursor::position().unwrap_or((self.col as u16, self.row as u16));
        let mut header_rows = HEADER_ROWS;
        if self.pinned && new_width < old_width {
            header_rows += (old_width - 1) / new_width;
            let [a, b, c] = columns(old_width);
            for indices in [
                &[
                    (0, 0),
                    (2, self.fields[0].len() + 12),
                    (4, a),
                    (6, b),
                    (8, c),
                ][..],
                &[(1, 0), (5, a), (7, b), (9, c + 1)],
            ] {
                let end = indices
                    .iter()
                    .filter(|(i, _)| !self.fields[*i].is_empty())
                    .map(|(i, x)| {
                        x + self.fields[*i]
                            .chars()
                            .map(terminal_char_width)
                            .sum::<usize>()
                    })
                    .max()
                    .unwrap_or(0);
                header_rows += end.saturating_sub(1) / new_width;
            }
        }
        if self.editor_rows > 0 && new_width < old_width {
            let layout = draft.visual_layout(editor_width(self.size));
            let first = layout.cursor_row.saturating_sub(self.cursor_row);
            for line in &layout.lines[first..layout.cursor_row] {
                let cells = line.text.chars().map(terminal_char_width).sum::<usize>() + 2;
                self.cursor_row += cells.saturating_sub(1) / new_width;
            }
            self.cursor_row += self.col.saturating_sub(usize::from(x)) / new_width;
        }
        self.size = size;
        if self.has_cockpit() || self.pinned {
            self.body = vec![None; self.height()].into();
        }
        self.row = usize::from(y).min(self.height() - 1);
        self.col = usize::from(x).min(self.width() - 1);
        self.clear_frame()?;
        // During reflow old cockpit rows may already have entered history.
        // Retire uncertain rows by scrolling them; deleting could lose text.
        let was_pinned = std::mem::replace(&mut self.pinned, false);
        self.clear_editor()?;
        if was_pinned {
            let retire = header_rows.min(self.row);
            write!(self.out, "\x1b[{};1H", self.height())?;
            for _ in 0..retire {
                self.out.write_all(b"\n")?;
            }
            self.row -= retire;
            self.body.drain(..retire);
            self.body.resize_with(self.height(), || Some(String::new()));
            self.locate()?;
        }
        for slot in self.body.iter_mut().skip(self.row + 1) {
            *slot = Some(String::new());
        }
        if !self.has_cockpit() {
            self.body.clear();
        }
        self.pin()
    }
    fn toggle(&mut self) -> io::Result<()> {
        self.clear_editor()?;
        self.clear_frame()?;
        let was_bare = !self.has_cockpit();
        self.unpin()?;
        self.cockpit = !self.cockpit;
        if self.has_cockpit() && was_bare {
            self.out.flush()?;
            let (x, y) = crossterm::cursor::position()?;
            self.row = usize::from(y);
            self.col = usize::from(x);
            self.body = vec![None; self.row + 1].into();
            self.body.resize_with(self.height(), || Some(String::new()));
        } else {
            self.body.clear();
        }
        self.pin()
    }
    fn clear_editor(&mut self) -> io::Result<()> {
        if self.editor_rows == 0 {
            return Ok(());
        }
        if !self.has_cockpit() {
            if self.cursor_row > 0 {
                write!(self.out, "\x1b[{}A", self.cursor_row)?;
                self.row = self.row.saturating_sub(self.cursor_row);
            }
            self.out.write_all(b"\r\x1b[J")?;
            self.editor_rows = 0;
            self.col = 0;
            return Ok(());
        }
        self.row = self
            .row
            .saturating_sub(self.cursor_row)
            .max(if self.pinned { HEADER_ROWS } else { 0 });
        self.col = 0;
        self.locate()?;
        self.out.write_all(b"\x1b[J")?;
        let index = self
            .row
            .saturating_sub(if self.pinned { HEADER_ROWS } else { 0 });
        for slot in self.body.iter_mut().skip(index) {
            *slot = Some(String::new());
        }
        self.editor_rows = 0;
        Ok(())
    }
    fn editor(&mut self, draft: &TextBuffer, size: (u16, u16)) -> io::Result<()> {
        self.clear_editor()?;
        let prefix = if size.0 >= 4 { "> " } else { "" };
        let layout = draft.visual_layout(editor_width(size));
        let height = self.height() - if self.has_cockpit() { HEADER_ROWS } else { 0 };
        let rows = height.min(layout.lines.len());
        let first = layout.cursor_row.saturating_sub(rows - 1);
        let end = (first + rows).min(layout.lines.len());
        for (i, line) in layout.lines[first..end].iter().enumerate() {
            if i > 0 {
                self.newline()?;
            }
            self.styled(
                if first == 0 && i == 0 {
                    prefix
                } else {
                    &"  "[..prefix.len()]
                },
                70,
            )?;
            self.styled(&line.text, 70)?;
        }
        self.row = self.row.saturating_sub(end - 1 - layout.cursor_row);
        self.col = (prefix.len() + layout.cursor_col).min(self.width() - 1);
        self.editor_rows = end - first;
        self.cursor_row = layout.cursor_row - first;
        if !self.has_cockpit() {
            let back = end - 1 - layout.cursor_row;
            if back > 0 {
                write!(self.out, "\x1b[{back}A")?;
            }
            return write!(self.out, "\x1b[{}G", self.col + 1);
        }
        self.locate()
    }
}
fn columns(width: usize) -> [usize; 3] {
    [31, 46, 62].map(|x| width * x / 80)
}
fn clip(s: &str, width: usize) -> &str {
    let mut used = 0;
    for (i, ch) in s.char_indices() {
        used += terminal_char_width(ch);
        if used > width {
            return &s[..i];
        }
    }
    s
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.out.write_all(b"\x1b7\x1b[r\x1b8\x1b[0m");
        let _ = execute!(self.out, crossterm::cursor::Show, DisableBracketedPaste);
        let _ = terminal::disable_raw_mode();
    }
}

fn editor_width(size: (u16, u16)) -> usize {
    usize::from(if size.0 >= 4 {
        size.0 - 2
    } else {
        size.0.max(1)
    })
}

fn context_text(stats: TelemetryDisplay) -> String {
    let used = stats
        .context
        .used
        .map(|x| x.to_string())
        .unwrap_or_else(|| "--".into());
    let cap = stats
        .context
        .effective_context
        .map(|x| {
            if x >= 1000 {
                format!("{}k", x / 1000)
            } else {
                x.to_string()
            }
        })
        .unwrap_or_else(|| "--".into());
    format!("{used}/{cap}")
}
struct Turn {
    start: Instant,
    predator: Predator,
    last_notice: Option<Instant>,
    reasoning: Option<bool>,
}
impl Turn {
    fn new() -> Self {
        let start = Instant::now();
        let mut predator = Predator::new();
        predator.start();
        Self {
            start,
            predator,
            last_notice: None,
            reasoning: None,
        }
    }
    fn stop(&mut self, t: &mut Terminal) -> io::Result<()> {
        self.predator.stop();
        t.clear_frame()
    }
    fn busy_input(&mut self, t: &mut Terminal) -> io::Result<()> {
        let now = Instant::now();
        if self
            .last_notice
            .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(1))
        {
            t.clear_frame()?;
            t.gap()?;
            self.reasoning = None;
            t.colored_line("[terminal busy, press esc to interrupt]", 208)?;
            t.out.flush()?;
            self.last_notice = Some(Instant::now());
        }
        Ok(())
    }
    fn stream(
        &mut self,
        t: &mut Terminal,
        model: &str,
        reasoning: bool,
        text: &str,
    ) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.stop(t)?;
        let color = if reasoning { 100 } else { 70 };
        if self.reasoning != Some(reasoning) {
            t.gap()?;
            let kind = if reasoning { "THINKING" } else { "MODEL" };
            t.colored_line(&format!("{kind} {model}"), color)?;
            self.reasoning = Some(reasoning);
        }
        t.stream(text, color)
    }
    fn finish(
        &mut self,
        t: &mut Terminal,
        outcome: ExchangeOutcome,
        stats: TelemetryDisplay,
        elapsed: Duration,
    ) -> io::Result<()> {
        self.stop(t)?;
        t.gap()?;
        let completed = matches!(&outcome, ExchangeOutcome::Completed);
        match outcome {
            ExchangeOutcome::Completed => {}
            ExchangeOutcome::Cancelled => {
                t.colored_line("INTERRUPTED", 208)?;
                t.gap()?;
            }
            ExchangeOutcome::Failed(e) => {
                t.colored_line(&format!("ERROR {}: {}", e.code, e.message), 196)?;
                t.gap()?;
            }
        }
        t.colored_line(
            &format!(
                "{}    {} tok/s",
                format_run_runtime(elapsed),
                format_tok_s(stats.session_average_tokens_per_second)
            ),
            100,
        )?;
        if completed {
            t.colored_line("READY FOR INQUIRY", 70)?;
        }
        if t.has_cockpit() {
            t.colored_line(&"_".repeat(t.width()), 214)?;
        }
        t.newline()
    }
}
#[derive(Default)]
struct Recall {
    prompts: Vec<String>,
    index: Option<usize>,
    saved: TextBuffer,
}
impl Recall {
    fn step(&mut self, draft: &mut TextBuffer, up: bool) {
        let end = self.prompts.len();
        let old = self.index.unwrap_or(end);
        let new = if up {
            old.saturating_sub(1)
        } else {
            (old + 1).min(end)
        };
        if old == new {
            return;
        }
        if old == end {
            self.saved = draft.clone();
        }
        self.index = (new < end).then_some(new);
        *draft = if new == end {
            std::mem::take(&mut self.saved)
        } else {
            TextBuffer::from_text(&self.prompts[new])
        };
    }
}

fn history(t: &mut Terminal, hrs: &Hrs, page: usize, size: (u16, u16)) -> io::Result<()> {
    let records: serde_json::Value = serde_json::from_str(&hrs.read_current())?;
    let height = usize::from(size.1.saturating_sub(3).max(1));
    let width = usize::from(size.0.max(1));
    let start = page.saturating_sub(1).saturating_mul(height);
    let mut lines = records["records"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|r| {
            let text = format!(
                "{}  {}",
                r["type"].as_str().unwrap_or("?"),
                r["text"].as_str().unwrap_or("")
            );
            TextBuffer::from_text(&text)
                .build_visual_layout(width)
                .lines
        })
        .skip(start)
        .peekable();
    if lines.peek().is_none() {
        return t.colored_line("No records on this page.", 70);
    }
    for row in lines.by_ref().take(height) {
        t.colored_line(&row.text, 70)?;
    }
    if lines.next().is_some() {
        t.colored_line(&format!("More: /history {}", page + 1), 70)?;
    }
    Ok(())
}

fn command(
    cmd: &str,
    t: &mut Terminal,
    hrs: &Hrs,
    status: &str,
    size: (u16, u16),
) -> io::Result<bool> {
    match cmd {
        "/exit" => return Ok(true),
        "/help" => t.colored_line(HELP, 70)?,
        "/status" => t.colored_line(status, 70)?,
        "/new" => t.line("Each submission starts a fresh exchange with session HRS.")?,
        _ if cmd.split_whitespace().next() == Some("/history") => {
            let mut args = cmd.split_whitespace().skip(1);
            if let (Some(page), None) = (
                args.next()
                    .unwrap_or("1")
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0),
                args.next(),
            ) {
                history(t, hrs, page, size)?;
            } else {
                t.colored_line("Usage: /history [page]", 70)?;
            }
        }
        _ => t.line("Unknown command. Use /help.")?,
    }
    Ok(false)
}

pub fn run(cfg: UiConfig, log: SharedLog, raw: Option<SharedRawLog>) -> io::Result<UiExit> {
    let model = &cfg.profile.model;
    let status = format!(
        "CPERVISOR {}\nModel     {}\nEndpoint  {}",
        crate::HUMAN_REVISION,
        sanitize_display(model, DisplayMode::SingleLine),
        sanitize_display(&cfg.profile.endpoint, DisplayMode::SingleLine)
    );
    let mut runner = Runner::new(
        RunnerConfig {
            profile: cfg.profile.clone(),
            context_info: cfg.context_info,
            tool_runtime: cfg.tool_runtime,
            instructions: cfg.instructions,
            hrs: cfg.hrs.clone(),
        },
        log,
        raw,
    );
    let mut stats = TelemetryDisplay::default();
    stats.context.effective_context = cfg.context_info.effective_context;
    let mut size = terminal::size()?;
    let mut t = Terminal::enter(size, cfg.cockpit)?;
    let header_model = sanitize_display(model, DisplayMode::SingleLine);
    let mut elapsed = None;
    t.header(&header_model, elapsed, stats)?;
    if t.has_cockpit() {
        t.newline()?;
        let width = t.width();
        let art = LOGO
            .iter()
            .map(|line| line.len())
            .max()
            .unwrap_or(0)
            .min(width);
        let pattern =
            &std::str::from_utf8(PATTERN).expect("ASCII Predator")[..art.min(PATTERN.len())];
        let left = (art - pattern.len()) / 2;
        let bands = [196, 202, 208, 214, 220, 226];
        for (row, line) in LOGO.iter().enumerate() {
            let line = &line[..line.len().min(width)];
            let mut col = 0;
            while col < line.len() {
                if row == 0 && col == left {
                    t.styled(pattern, 196)?;
                    col += pattern.len();
                } else {
                    let band = ((col + 1) * 6 - 1) / 55;
                    let mut end = ((band + 1) * 55 / 6).min(line.len());
                    if row == 0 && col < left {
                        end = end.min(left);
                    }
                    t.styled(&line[col..end], bands.get(band).copied().unwrap_or(100))?;
                    col = end;
                }
            }
            t.newline()?;
        }
        t.colored_line("cpervisor", 196)?;
        t.newline()?;
        t.colored_line("inference for the rest of us", 196)?;
        t.colored_line(&"_".repeat(width), 214)?;
    } else {
        t.colored_line("cpervisor", 196)?;
        t.colored_line("inference for the rest of us", 196)?;
        t.newline()?;
        t.colored_line(&header_model, 214)?;
        t.colored_line(&format!("cpervisor v{}", crate::HUMAN_REVISION), 214)?;
    }
    t.newline()?;
    let mut draft = TextBuffer::default();
    let mut recall = Recall::default();
    let mut turn: Option<Turn> = None;
    let mut quitting = false;
    let mut paint = true;
    // Initialise the resize signal listener before checking pending SIGINT.
    event::poll(Duration::ZERO)?;
    loop {
        if crate::sigint_requested() && !quitting {
            quitting = true;
            if let Some(active) = turn.as_mut() {
                active.stop(&mut t)?;
            }
            runner.cancel_active("sigint");
        }
        if quitting && turn.is_none() {
            t.clear_editor()?;
            return Ok(UiExit::SigInt);
        }
        if paint {
            t.editor(&draft, size)?;
            paint = false;
        }
        let runtime = turn.as_ref().map(|a| a.start.elapsed()).or(elapsed);
        t.header(&header_model, runtime, stats)?;
        t.out.flush()?;
        let ready = if let Some(active) = turn.as_ref() {
            let poll = Duration::from_millis(25);
            let wait = active
                .predator
                .deadline
                .filter(|_| t.has_cockpit() || !t.frame_visible)
                .map(|at| poll.min(at.saturating_duration_since(Instant::now())))
                .unwrap_or(poll);
            event::poll(wait)?
        } else if t.pinned && elapsed.is_some() {
            event::poll(Duration::from_secs(1))?
        } else {
            true
        };
        if ready {
            // Drain buffered input under the same turn ownership before finishing.
            loop {
                let ev = event::read()?;
                match ev {
                    Event::Resize(w, h) => {
                        t.resize((w, h), &draft)?;
                        size = (w, h);
                        paint = turn.is_none();
                    }
                    Event::Key(k) if k.kind == KeyEventKind::Release => {}
                    Event::Key(k) if k.code == KeyCode::F(4) => {
                        t.toggle()?;
                        paint = turn.is_none();
                    }
                    Event::Key(k) if is_ctrl_c(&k) => {
                        if let Some(active) = turn.as_mut() {
                            active.stop(&mut t)?;
                        }
                        runner.cancel_active("sigint");
                        quitting = true;
                        break;
                    }
                    Event::Key(k)
                        if k.code == KeyCode::Esc && k.modifiers.is_empty() && turn.is_some() =>
                    {
                        if let Some(active) = turn.as_mut() {
                            active.stop(&mut t)?;
                        }
                        runner.cancel_active("escape");
                    }
                    Event::Key(_) | Event::Paste(_) if turn.is_some() => {
                        turn.as_mut().unwrap().busy_input(&mut t)?;
                    }
                    Event::Paste(s) => {
                        draft.insert_str(&s);
                        paint = true;
                    }
                    Event::Key(k) => {
                        if is_newline_key(&k) {
                            draft.insert_char('\n');
                        } else if matches!(k.code, KeyCode::Up | KeyCode::Down) {
                            let up = k.code == KeyCode::Up;
                            if k.modifiers.contains(KeyModifiers::CONTROL) {
                                draft.move_visual_vertical(editor_width(size), up);
                            } else {
                                recall.step(&mut draft, up);
                            }
                        } else if k.code == KeyCode::Enter {
                            if draft.is_blank() {
                                break;
                            }
                            t.clear_editor()?;
                            let prompt = std::mem::take(&mut draft).as_string();
                            t.colored_line("OPERATOR", 202)?;
                            t.colored_line(&prompt, 202)?;
                            recall.index = None;
                            let cmd = prompt.trim();
                            if cmd.starts_with('/') {
                                t.gap()?;
                                if command(cmd, &mut t, &cfg.hrs, &status, size)? {
                                    return Ok(UiExit::Normal);
                                }
                                t.gap()?;
                            } else {
                                recall.prompts.push(prompt.clone());
                                let mut active = Turn::new();
                                match runner.start(prompt) {
                                    Ok(_) => turn = Some(active),
                                    Err(e) => {
                                        let duration = active.start.elapsed();
                                        elapsed = Some(duration);
                                        active.finish(
                                            &mut t,
                                            ExchangeOutcome::Failed(e),
                                            stats,
                                            duration,
                                        )?
                                    }
                                }
                            }
                        } else if !draft.handle_edit_key(k) {
                            if let KeyCode::Char(ch) = k.code {
                                if !k
                                    .modifiers
                                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                                {
                                    draft.insert_char(ch);
                                } else {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                        paint = turn.is_none();
                    }
                    _ => {}
                }
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        if let Some(active) = turn.as_mut() {
            for event in runner.poll() {
                match event {
                    RunnerEvent::Text(s) => active.stream(&mut t, model, false, &s)?,
                    RunnerEvent::Reasoning(s) => active.stream(&mut t, model, true, &s)?,
                    RunnerEvent::Telemetry(update) => stats = update,
                    RunnerEvent::Engine(EngineEvent::ToolCall {
                        ordinal,
                        name,
                        arguments,
                        ..
                    }) => {
                        active.stop(&mut t)?;
                        active.reasoning = None;
                        t.gap()?;
                        t.styled(&format!("TOOL CALL {ordinal}  "), 214)?;
                        t.styled(&sanitize_display(&name, DisplayMode::SingleLine), 202)?;
                        t.newline()?;
                        t.colored_line(&arguments, 100)?;
                    }
                    RunnerEvent::Engine(EngineEvent::ToolResult {
                        ordinal,
                        name,
                        code,
                        is_error,
                        content,
                        ..
                    }) => {
                        active.stop(&mut t)?;
                        active.reasoning = None;
                        let color = if is_error { 196 } else { 70 };
                        t.styled(
                            &format!("TOOL RESULT {ordinal}  "),
                            if is_error { 196 } else { 214 },
                        )?;
                        t.styled(&sanitize_display(&name, DisplayMode::SingleLine), 202)?;
                        t.colored_line(&format!("  {code}"), color)?;
                        t.colored_line(&content, color)?;
                    }
                    RunnerEvent::Engine(
                        EngineEvent::ExchangeFailure { .. } | EngineEvent::Cancellation,
                    ) => active.stop(&mut t)?,
                    RunnerEvent::Engine(_) => {}
                    RunnerEvent::Finished { outcome } => {
                        let duration = active.start.elapsed();
                        elapsed = Some(duration);
                        active.finish(&mut t, outcome, stats, duration)?;
                        break;
                    }
                }
            }
            if runner.is_busy() {
                let now = Instant::now();
                if t.has_cockpit() {
                    if active.predator.tick(now) {
                        t.frame(active.predator.text())?;
                    }
                } else if !t.frame_visible && active.predator.deadline.is_some_and(|at| now >= at) {
                    t.collating()?;
                }
            } else {
                turn = None;
                paint = !quitting;
            }
        }
    }
}
