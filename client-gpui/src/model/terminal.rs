use deskpane_i18n as tr;
use std::num::NonZeroU16;

use deskpane_protocol::ErrorCode;

const SCROLLBACK_ROWS: usize = 5_000;

pub const DEFAULT_FG: u32 = 0xD4D4D8;
pub const DEFAULT_BG: u32 = 0x09090B;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalModifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub platform: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellStyle {
    pub fg: u32,
    /// None is the terminal background.
    pub bg: Option<u32>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

/// Adjacent cells painted as one piece of text, placed by column rather than
/// by the width of the glyphs before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellRun {
    pub col: u16,
    pub width: u16,
    pub text: String,
    pub style: CellStyle,
}

/// A cell position as (row, column) on the visible grid.
pub type CellPosition = (u16, u16);

/// Answers the status queries programs use to detect a terminal. Without a
/// reply some of them wait for a timeout before drawing anything.
#[derive(Default)]
struct Queries {
    replies: Vec<u8>,
}

impl vt100::Callbacks for Queries {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params
            .first()
            .and_then(|param| param.first())
            .copied()
            .unwrap_or(0);
        let reply = match (i1, i2, c, first) {
            (None, None, 'c', 0) => "\x1b[?62;22c".to_string(),
            (Some(b'>'), None, 'c', 0) => "\x1b[>0;10;1c".to_string(),
            (None, None, 'n', 5) => "\x1b[0n".to_string(),
            (None | Some(b'?'), None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                let private = if i1.is_some() { "?" } else { "" };
                format!("\x1b[{private}{};{}R", row + 1, col + 1)
            }
            _ => return,
        };
        self.replies.extend_from_slice(reply.as_bytes());
    }
}

/// Grid state for one terminal tab. The parser owns alternate-screen and
/// full-screen application state; networking only supplies decoded bytes.
pub struct TerminalEmulator {
    parser: vt100::Parser<Queries>,
    cols: u16,
    rows: u16,
}

fn at_least_one(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value).unwrap_or(NonZeroU16::MIN)
}

impl TerminalEmulator {
    pub fn new(cols: u16, rows: u16) -> Self {
        let (cols, rows) = (cols.max(1), rows.max(1));
        Self {
            parser: vt100::Parser::new_with_callbacks(
                at_least_one(rows),
                at_least_one(cols),
                SCROLLBACK_ROWS,
                Queries::default(),
            ),
            cols,
            rows,
        }
    }

    /// Returns what the terminal itself has to answer, usually nothing.
    pub fn process(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.parser.process(bytes);
        std::mem::take(&mut self.parser.callbacks_mut().replies)
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.cols, self.rows);
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.cols = cols.max(1);
        self.rows = rows.max(1);
        self.parser
            .set_size(at_least_one(self.rows), at_least_one(self.cols));
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    pub fn row_text(&self, row: u16) -> String {
        self.parser
            .screen()
            .rows(0, self.cols)
            .nth(row as usize)
            .unwrap_or_default()
            .trim_end()
            .to_string()
    }

    pub fn row_runs(&self, row: u16) -> Vec<CellRun> {
        let screen = self.parser.screen();
        let mut runs: Vec<CellRun> = Vec::new();
        // Whether the next cell may continue the last run. Glyphs outside
        // ASCII can come from a fallback font with a different advance.
        let mut open = false;
        for col in 0..self.cols {
            let Some(cell) = screen.cell(row, col) else {
                break;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let style = cell_style(cell);
            let text = if cell.has_contents() {
                cell.contents()
            } else {
                " "
            };
            if text == " " && style.bg.is_none() && !style.underline {
                // Keep words of a sentence together, but never start with or
                // end on cells that paint nothing.
                if let Some(last) = runs.last_mut().filter(|last| open && last.style == style) {
                    last.text.push(' ');
                    last.width += 1;
                } else {
                    open = false;
                }
                continue;
            }
            let ascii = text.is_ascii();
            match runs.last_mut() {
                Some(last) if open && ascii && last.style == style => {
                    last.text.push_str(text);
                    last.width += 1;
                }
                _ => runs.push(CellRun {
                    col,
                    width: if cell.is_wide() { 2 } else { 1 },
                    text: text.to_string(),
                    style,
                }),
            }
            open = ascii;
        }
        for run in &mut runs {
            if run.style.bg.is_none() && !run.style.underline {
                let trimmed = run.text.trim_end_matches(' ').len();
                run.width -= (run.text.len() - trimmed) as u16;
                run.text.truncate(trimmed);
            }
        }
        runs
    }

    /// None while hidden by the program or scrolled out of view.
    pub fn cursor(&self) -> Option<CellPosition> {
        let screen = self.parser.screen();
        if screen.hide_cursor() || screen.scrollback() != 0 {
            return None;
        }
        Some(self.cursor_position())
    }

    /// Where typed text lands, also when the cursor is not drawn.
    pub fn cursor_position(&self) -> CellPosition {
        let (row, col) = self.parser.screen().cursor_position();
        // After writing the last column the cursor is one past the edge.
        (row.min(self.rows - 1), col.min(self.cols - 1))
    }

    pub fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    pub fn application_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
    }

    pub fn alternate_screen(&self) -> bool {
        self.parser.screen().alternate_screen()
    }

    /// Positive scrolls back in history. Full-screen programs have none.
    pub fn scroll(&mut self, rows: i32) {
        let screen = self.parser.screen_mut();
        let target = screen.scrollback() as i64 + i64::from(rows);
        screen.set_scrollback(target.max(0) as usize);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.parser.screen_mut().set_scrollback(0);
    }

    /// Text from `start` through `end`, both included.
    pub fn selection_text(&self, start: CellPosition, end: CellPosition) -> String {
        let last_row = self.rows - 1;
        self.parser.screen().contents_between(
            start.0.min(last_row),
            start.1.min(self.cols - 1),
            end.0.min(last_row),
            end.1.saturating_add(1).min(self.cols),
        )
    }

    pub fn visible_text(&self) -> String {
        (0..self.rows)
            .map(|row| self.row_text(row))
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_string()
    }
}

fn cell_style(cell: &vt100::Cell) -> CellStyle {
    let mut fg = color(cell.fgcolor());
    let mut bg = color(cell.bgcolor());
    if cell.inverse() {
        (fg, bg) = (
            Some(bg.unwrap_or(DEFAULT_BG)),
            Some(fg.unwrap_or(DEFAULT_FG)),
        );
    }
    let mut fg = fg.unwrap_or(DEFAULT_FG);
    if cell.dim() {
        fg = blend(fg, bg.unwrap_or(DEFAULT_BG));
    }
    CellStyle {
        fg,
        bg,
        bold: cell.bold(),
        italic: cell.italic(),
        underline: cell.underline(),
    }
}

fn blend(fg: u32, bg: u32) -> u32 {
    [16, 8, 0].into_iter().fold(0, |out, shift| {
        let channel = (3 * ((fg >> shift) & 0xFF) + 2 * ((bg >> shift) & 0xFF)) / 5;
        out | channel << shift
    })
}

fn color(color: vt100::Color) -> Option<u32> {
    const ANSI: [u32; 16] = [
        0x27272A, 0xEF4444, 0x22C55E, 0xEAB308, 0x3B82F6, 0xD946EF, 0x06B6D4, 0xD4D4D8, 0x71717A,
        0xF87171, 0x4ADE80, 0xFDE047, 0x60A5FA, 0xE879F9, 0x22D3EE, 0xFAFAFA,
    ];
    match color {
        vt100::Color::Default => None,
        vt100::Color::Rgb(r, g, b) => Some(u32::from_be_bytes([0, r, g, b])),
        vt100::Color::Idx(i @ 0..=15) => Some(ANSI[usize::from(i)]),
        vt100::Color::Idx(i @ 16..=231) => {
            let level = |step: u8| if step == 0 { 0 } else { 55 + 40 * step };
            let i = i - 16;
            Some(u32::from_be_bytes([
                0,
                level(i / 36),
                level(i / 6 % 6),
                level(i % 6),
            ]))
        }
        vt100::Color::Idx(i) => {
            let gray = 8 + 10 * (i - 232);
            Some(u32::from_be_bytes([0, gray, gray, gray]))
        }
    }
}

/// Encodes a non-text key for the remote PTY. Plain text deliberately returns
/// `None`: GPUI's IME input handler commits it once, avoiding duplicate and
/// Chinese IME composition input.
pub fn encode_terminal_key(
    key: &str,
    modifiers: TerminalModifiers,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    let TerminalModifiers {
        control,
        alt,
        shift,
        platform,
    } = modifiers;
    if platform {
        return None;
    }
    let meta = |bytes: &[u8]| -> Vec<u8> {
        let prefix: &[u8] = if alt { b"\x1b" } else { b"" };
        [prefix, bytes].concat()
    };
    let code = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(control);
    // CSI <letter>, or SS3 <letter> in application cursor mode.
    let cursor = |letter: char| match code {
        1 if application_cursor => format!("\x1bO{letter}"),
        1 => format!("\x1b[{letter}"),
        _ => format!("\x1b[1;{code}{letter}"),
    };
    let function = |letter: char| match code {
        1 => format!("\x1bO{letter}"),
        _ => format!("\x1b[1;{code}{letter}"),
    };
    let tilde = |number: u8| match code {
        1 => format!("\x1b[{number}~"),
        _ => format!("\x1b[{number};{code}~"),
    };
    let text = match key {
        "enter" => return Some(meta(b"\r")),
        "backspace" if control => return Some(meta(b"\x08")),
        "backspace" => return Some(meta(b"\x7f")),
        "tab" if shift => "\x1b[Z".to_string(),
        "tab" => return Some(meta(b"\t")),
        "escape" => return Some(meta(b"\x1b")),
        "up" => cursor('A'),
        "down" => cursor('B'),
        "right" => cursor('C'),
        "left" => cursor('D'),
        "home" => cursor('H'),
        "end" => cursor('F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => function('P'),
        "f2" => function('Q'),
        "f3" => function('R'),
        "f4" => function('S'),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        _ if control => return control_byte(key).map(|byte| meta(&[byte])),
        // Option is Meta. `key` is the unmodified key, not the symbol macOS
        // composes for it, such as "å" for Option+A.
        "space" if alt => return Some(meta(b" ")),
        _ if alt && key.len() == 1 => {
            let key = if shift {
                key.to_ascii_uppercase()
            } else {
                key.to_string()
            };
            return Some(meta(key.as_bytes()));
        }
        _ => return None,
    };
    Some(text.into_bytes())
}

fn control_byte(key: &str) -> Option<u8> {
    if key == "space" {
        return Some(0);
    }
    let &[byte] = key.as_bytes() else {
        return None;
    };
    match byte {
        b'a'..=b'z' => Some(byte - b'a' + 1),
        b'A'..=b'Z' => Some(byte - b'A' + 1),
        b'[' => Some(0x1b),
        b'\\' => Some(0x1c),
        b']' => Some(0x1d),
        b'^' => Some(0x1e),
        b'_' | b'/' => Some(0x1f),
        b'?' => Some(0x7f),
        b'@' | b' ' => Some(0x00),
        _ => None,
    }
}

/// Pasted text is data. Control characters other than tabs and line ends are
/// removed, so it cannot end a bracketed paste early or press keys.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized: String = text
        .replace("\r\n", "\r")
        .chars()
        .map(|c| if c == '\n' { '\r' } else { c })
        .filter(|c| !c.is_control() || matches!(c, '\r' | '\t'))
        .collect();
    if normalized.is_empty() {
        return Vec::new();
    }
    if bracketed {
        format!("\x1b[200~{normalized}\x1b[201~").into_bytes()
    } else {
        normalized.into_bytes()
    }
}

/// What a refusal means and what to do about it.
pub fn describe_refusal(code: ErrorCode, message: &str) -> String {
    let message = tr::peer_message(message);
    match code {
        ErrorCode::Unauthorized => tr::terminal_unauthorized().into(),
        ErrorCode::TerminalPermissionDenied => {
            tr::terminal_not_permitted().into()
        }
        ErrorCode::ControlDisabled => tr::terminal_control_paused().into(),
        ErrorCode::TerminalSessionNotFound | ErrorCode::TerminalSessionExpired => {
            tr::terminal_expired().into()
        }
        ErrorCode::TerminalClosed => tr::terminal_taken_over().into(),
        ErrorCode::TerminalUnavailable => tr::terminal_refused_or_failed(message),
        _ => tr::terminal_refused(message),
    }
}

/// The refusal also means that the previous shell cannot be resumed.
pub fn refusal_ends_shell(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::Unauthorized
            | ErrorCode::TerminalPermissionDenied
            | ErrorCode::ControlDisabled
            | ErrorCode::TerminalSessionNotFound
            | ErrorCode::TerminalSessionExpired
            | ErrorCode::TerminalClosed
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: TerminalModifiers = TerminalModifiers {
        control: false,
        alt: false,
        shift: false,
        platform: false,
    };
    const CTRL: TerminalModifiers = TerminalModifiers {
        control: true,
        ..PLAIN
    };
    const ALT: TerminalModifiers = TerminalModifiers { alt: true, ..PLAIN };

    fn key(key: &str, modifiers: TerminalModifiers) -> Option<Vec<u8>> {
        encode_terminal_key(key, modifiers, false)
    }

    #[test]
    fn terminal_refusal_identifies_the_grant_without_assuming_a_platform() {
        let reason = describe_refusal(ErrorCode::TerminalPermissionDenied, "");
        assert_eq!(reason, tr::terminal_not_permitted());
        assert!(!reason.contains("Windows"));
    }

    #[test]
    fn parses_utf8_ansi_and_alternate_screen() {
        let mut terminal = TerminalEmulator::new(40, 10);
        // A character split between two network chunks.
        terminal.process(&"你好".as_bytes()[..4]);
        terminal.process(&"你好".as_bytes()[4..]);
        terminal.process(b"\r\n\x1b[31mRED\x1b[0m");
        assert_eq!(terminal.row_text(0), "你好");
        assert!(terminal.visible_text().contains("RED"));

        terminal.process(b"\x1b[?1049h\x1b[2J\x1b[1;1HTOP");
        assert_eq!(terminal.row_text(0), "TOP");
        assert!(terminal.alternate_screen());
        terminal.process(b"\x1b[?1049l");
        assert_eq!(terminal.row_text(0), "你好");
    }

    #[test]
    fn runs_keep_styles_and_column_positions() {
        let mut terminal = TerminalEmulator::new(20, 3);
        terminal.process("ab 你c\x1b[1;31mX\x1b[0m\x1b[7m \x1b[0m".as_bytes());
        let runs = terminal.row_runs(0);
        let layout: Vec<_> = runs
            .iter()
            .map(|run| (run.col, run.width, run.text.as_str()))
            .collect();
        assert_eq!(
            layout,
            [
                (0, 2, "ab"),
                (3, 2, "你"),
                (5, 1, "c"),
                (6, 1, "X"),
                (7, 1, " ")
            ]
        );
        assert!(runs[3].style.bold);
        assert_ne!(runs[3].style.fg, DEFAULT_FG);
        assert_eq!(runs[4].style.bg, Some(DEFAULT_FG));
        assert!(terminal.row_runs(1).is_empty());
    }

    #[test]
    fn palette_covers_cube_gray_and_true_color() {
        assert_eq!(color(vt100::Color::Idx(16)), Some(0));
        assert_eq!(color(vt100::Color::Idx(196)), Some(0xFF0000));
        assert_eq!(color(vt100::Color::Idx(231)), Some(0xFFFFFF));
        assert_eq!(color(vt100::Color::Idx(255)), Some(0xEEEEEE));
        assert_eq!(color(vt100::Color::Rgb(1, 2, 3)), Some(0x010203));
    }

    #[test]
    fn answers_terminal_queries_once() {
        let mut terminal = TerminalEmulator::new(40, 10);
        assert_eq!(terminal.process(b"ab\x1b[6n"), b"\x1b[1;3R");
        assert_eq!(terminal.process(b"\x1b[c"), b"\x1b[?62;22c");
        assert_eq!(terminal.process(b"\x1b[5n"), b"\x1b[0n");
        assert!(terminal.process(b"plain").is_empty());
    }

    #[test]
    fn resize_scrollback_and_cursor() {
        let mut terminal = TerminalEmulator::new(10, 3);
        terminal.process(b"1\r\n2\r\n3\r\n4\r\n5");
        assert_eq!(terminal.row_text(0), "3");
        assert_eq!(terminal.cursor(), Some((2, 1)));
        terminal.scroll(2);
        assert_eq!(terminal.row_text(0), "1");
        assert_eq!(terminal.cursor(), None);
        terminal.scroll(-100);
        assert_eq!(terminal.row_text(0), "3");
        terminal.resize(100, 30);
        assert_eq!(terminal.size(), (100, 30));
        terminal.process(b"\x1b[?25l");
        assert_eq!(terminal.cursor(), None);
    }

    #[test]
    fn selection_includes_both_ends_and_the_last_column() {
        let mut terminal = TerminalEmulator::new(5, 3);
        terminal.process(b"abcde\x1b[2;1H12345");
        assert_eq!(terminal.selection_text((0, 1), (0, 4)), "bcde");
        assert!(terminal.selection_text((0, 4), (1, 0)).starts_with('e'));
        assert!(terminal.selection_text((0, 4), (1, 0)).ends_with('1'));
    }

    #[test]
    fn control_and_navigation_keys_are_encoded() {
        assert_eq!(key("c", CTRL), Some(vec![3]));
        assert_eq!(key("space", CTRL), Some(vec![0]));
        assert_eq!(key("up", PLAIN), Some(b"\x1b[A".to_vec()));
        assert_eq!(
            encode_terminal_key("up", PLAIN, true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(key("left", CTRL), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(key("delete", CTRL), Some(b"\x1b[3;5~".to_vec()));
        assert_eq!(key("f5", PLAIN), Some(b"\x1b[15~".to_vec()));
        assert_eq!(key("b", ALT), Some(b"\x1bb".to_vec()));
        assert_eq!(key("backspace", ALT), Some(b"\x1b\x7f".to_vec()));
    }

    #[test]
    fn plain_text_and_app_shortcuts_are_left_to_the_window() {
        let platform = TerminalModifiers {
            platform: true,
            ..PLAIN
        };
        assert_eq!(key("c", platform), None);
        assert_eq!(key("c", PLAIN), None);
        assert_eq!(key("space", PLAIN), None);
        assert_eq!(key("你", ALT), None);
    }

    #[test]
    fn paste_is_normalized_and_cannot_escape_its_brackets() {
        assert_eq!(encode_paste("a\r\nb\nc", false), b"a\rb\rc");
        assert_eq!(
            encode_paste("中文\t", true),
            "\x1b[200~中文\t\x1b[201~".as_bytes()
        );
        assert_eq!(
            encode_paste("x\x1b[201~\x03rm", true),
            b"\x1b[200~x[201~rm\x1b[201~"
        );
        assert!(encode_paste("\x03", true).is_empty());
    }
}
