//! What a terminal shows after the output of a program that draws: the text a person would be left looking at, not the
//! codes that put it there. It knows what programs in an `xterm` use to move, erase and scroll, answers their
//! questions to the terminal, and keeps what scrolled off the top.

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar;

pub const ROWS: usize = 40;
pub const COLS: usize = 120;
/// No code is longer; past this it is dropped, so that a stray byte cannot swallow the rest.
const LONGEST_CODE: usize = 4096;

#[derive(Clone, Default, PartialEq)]
struct Cell {
    /// Zero for the right half of a wide character, a space for nothing.
    ch: char,
    /// Accents that go on the character.
    more: Option<Box<str>>,
    /// Light and dark swapped, which is how many menus mark the choice.
    reverse: bool,
}

#[derive(Clone)]
struct Row {
    cells: Vec<Cell>,
    /// It goes on in the next row, because the line was longer than the screen is wide.
    wrapped: bool,
}

impl Row {
    fn blank() -> Self {
        let cell = Cell {
            ch: ' ',
            ..Default::default()
        };
        Self {
            cells: vec![cell; COLS],
            wrapped: false,
        }
    }

    fn text(&self, marks: bool) -> String {
        let mut out = String::with_capacity(COLS);
        let mut on = false;
        let last = self.cells.iter().rposition(|c| c.ch != ' ').map_or(0, |i| i + 1);
        for cell in &self.cells[..last] {
            if marks && cell.reverse != on && cell.ch != '\0' {
                on = cell.reverse;
                out.push(if on { '⟦' } else { '⟧' });
            }
            if cell.ch != '\0' {
                out.push(cell.ch);
                out.push_str(cell.more.as_deref().unwrap_or(""));
            }
        }
        if on {
            out.push('⟧');
        }
        if self.wrapped {
            out.extend(std::iter::repeat_n(' ', COLS - last));
        }
        out
    }
}

/// A screen as it is written down for whoever asks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    /// The rows of the ordinary screen; a long line is one line again.
    pub text: String,
    /// The rows a full-screen program draws, while one does. Swapped colours are in ⟦ ⟧.
    pub full: Option<Vec<String>>,
    /// Row and column of the cursor, from 1.
    pub cursor: (usize, usize),
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    row: usize,
    col: usize,
    /// The last column was written, and the next character goes to a new row.
    full: bool,
    reverse: bool,
    /// Letters stand for lines and corners.
    drawing: bool,
}

#[derive(Default)]
enum Code {
    #[default]
    None,
    Escape,
    /// `ESC (` and the like: one more byte says what.
    Charset(u8),
    Csi(Vec<u8>),
    /// A title or a colour, up to its end mark. The flag: an `ESC` came, which may begin that mark.
    Text(Vec<u8>, bool),
}

pub struct Screen {
    rows: Vec<Row>,
    at: Cursor,
    saved: Cursor,
    /// The ordinary screen, while a full-screen program has the other one.
    under: Option<(Vec<Row>, Cursor)>,
    top: usize,
    bottom: usize,
    wrap: bool,
    insert: bool,
    code: Code,
    /// Bytes of a character that is not whole yet.
    part: Vec<u8>,
    scrolled: String,
    replies: Vec<u8>,
    /// The program wants arrow keys in their other form, and pasted text marked.
    pub app_keys: bool,
    pub paste_marks: bool,
    pub changed: bool,
}

impl Default for Screen {
    fn default() -> Self {
        Self {
            rows: vec![Row::blank(); ROWS],
            at: Cursor::default(),
            saved: Cursor::default(),
            under: None,
            top: 0,
            bottom: ROWS - 1,
            wrap: true,
            insert: false,
            code: Code::None,
            part: Vec::new(),
            scrolled: String::new(),
            replies: Vec::new(),
            app_keys: false,
            paste_marks: false,
            changed: true,
        }
    }
}

impl Screen {
    pub fn feed(&mut self, bytes: &[u8]) {
        self.changed = true;
        bytes.iter().for_each(|b| self.byte(*b));
    }

    /// The lines that left at the top since this was last asked.
    pub fn take_scrolled(&mut self) -> String {
        std::mem::take(&mut self.scrolled)
    }

    /// What a terminal would answer the program.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }

    pub fn shown(&self) -> Shown {
        let rows = self.under.as_ref().map_or(&self.rows, |(rows, _)| rows);
        let last = rows
            .iter()
            .rposition(|r| !r.text(false).is_empty())
            .map_or(0, |i| i + 1);
        let mut text = String::new();
        for (i, row) in rows[..last].iter().enumerate() {
            text.push_str(&row.text(false));
            if i + 1 < last && !row.wrapped {
                text.push('\n');
            }
        }
        let full = self.under.as_ref().map(|_| {
            let mut all: Vec<String> = self.rows.iter().map(|r| r.text(true).trim_end().to_string()).collect();
            while all.last().is_some_and(String::is_empty) {
                all.pop();
            }
            all
        });
        Shown {
            text,
            full,
            cursor: (self.at.row + 1, self.at.col + 1),
        }
    }

    fn byte(&mut self, b: u8) {
        match std::mem::take(&mut self.code) {
            Code::None => self.plain(b),
            Code::Escape => self.escape(b),
            Code::Charset(which) => {
                if which == b'(' {
                    self.at.drawing = b == b'0';
                }
            }
            Code::Csi(mut code) => match b {
                0x40..=0x7e => self.csi(&code, b),
                0x1b => self.code = Code::Escape,
                0x18 | 0x1a => {}
                // a line may end within a code, and does
                0..0x20 => {
                    self.plain(b);
                    self.code = Code::Csi(code);
                }
                _ if code.len() < LONGEST_CODE => {
                    code.push(b);
                    self.code = Code::Csi(code);
                }
                _ => {}
            },
            Code::Text(text, true) if b == b'\\' => self.told(&text),
            Code::Text(_, true) => self.escape(b),
            Code::Text(text, false) => match b {
                0x07 => self.told(&text),
                0x1b => self.code = Code::Text(text, true),
                0x18 | 0x1a => {}
                _ if text.len() < LONGEST_CODE => {
                    let mut text = text;
                    text.push(b);
                    self.code = Code::Text(text, false);
                }
                // a picture or the clipboard: nothing to read, but its end is still to be found
                _ => self.code = Code::Text(text, false),
            },
        }
    }

    fn plain(&mut self, b: u8) {
        if !self.part.is_empty() && !(0x80..0xc0).contains(&b) {
            self.part.clear();
            self.put('\u{fffd}');
        }
        match b {
            0x1b => self.code = Code::Escape,
            b'\n' | 0x0b | 0x0c => self.line_feed(),
            b'\r' => (self.at.col, self.at.full) = (0, false),
            0x08 => (self.at.col, self.at.full) = (self.at.col.saturating_sub(1), false),
            b'\t' => (self.at.col, self.at.full) = ((self.at.col / 8 * 8 + 8).min(COLS - 1), false),
            0..0x20 | 0x7f => {}
            0x20..0x7f => self.put(b as char),
            _ => {
                self.part.push(b);
                match std::str::from_utf8(&self.part) {
                    Ok(c) => {
                        let c = c.chars().next();
                        self.part.clear();
                        c.into_iter().for_each(|c| self.put(c));
                    }
                    Err(e) if e.error_len().is_some() => {
                        self.part.clear();
                        self.put('\u{fffd}');
                    }
                    Err(_) => {}
                }
            }
        }
    }

    fn put(&mut self, c: char) {
        let c = match (self.at.drawing, c) {
            (true, 'j') => '┘',
            (true, 'k') => '┐',
            (true, 'l') => '┌',
            (true, 'm') => '└',
            (true, 'n') => '┼',
            (true, 'q') => '─',
            (true, 't') => '├',
            (true, 'u') => '┤',
            (true, 'v') => '┴',
            (true, 'w') => '┬',
            (true, 'x') => '│',
            (true, 'a') => '▒',
            (true, '~') => '·',
            _ => c,
        };
        let width = c.width().unwrap_or(0);
        if width == 0 {
            let col = if self.at.full {
                self.at.col
            } else {
                self.at.col.saturating_sub(1)
            };
            let cells = &mut self.rows[self.at.row].cells;
            let col = if cells[col].ch == '\0' {
                col.saturating_sub(1)
            } else {
                col
            };
            let more = cells[col].more.take().unwrap_or_default();
            if more.len() < 32 {
                cells[col].more = Some(format!("{more}{c}").into());
            }
            return;
        }
        if self.wrap && (self.at.full || self.at.col + width > COLS) {
            self.rows[self.at.row].wrapped = true;
            self.line_feed();
            self.at.col = 0;
        }
        let col = self.at.col.min(COLS - width);
        let cells = &mut self.rows[self.at.row].cells;
        if self.insert {
            cells.splice(col..col, vec![Cell::default(); width]);
            cells.truncate(COLS);
        }
        // the other half of a wide character that is written over goes too
        if cells[col].ch == '\0' && col > 0 {
            cells[col - 1].ch = ' ';
        }
        if col + width < COLS && cells[col + width].ch == '\0' {
            cells[col + width].ch = ' ';
        }
        for i in 0..width {
            cells[col + i] = Cell {
                ch: if i == 0 { c } else { '\0' },
                more: None,
                reverse: self.at.reverse,
            };
        }
        self.at.full = col + width >= COLS;
        self.at.col = (col + width).min(COLS - 1);
    }

    fn line_feed(&mut self) {
        self.at.full = false;
        match self.at.row {
            row if row == self.bottom => self.scroll_up(1),
            row => self.at.row = (row + 1).min(ROWS - 1),
        }
    }

    fn scroll_up(&mut self, n: usize) {
        for _ in 0..n.min(self.bottom - self.top + 1) {
            let row = self.rows.remove(self.top);
            if self.top == 0 && self.under.is_none() {
                self.keep(&row);
            }
            self.rows.insert(self.bottom, Row::blank());
        }
    }

    fn scroll_down(&mut self, n: usize) {
        for _ in 0..n.min(self.bottom - self.top + 1) {
            self.rows.remove(self.bottom);
            self.rows.insert(self.top, Row::blank());
        }
    }

    fn keep(&mut self, row: &Row) {
        self.scrolled.push_str(&row.text(false));
        if !row.wrapped {
            self.scrolled.push('\n');
        }
    }

    /// The whole screen goes. What stood on it was output too, so it is kept like what scrolls off.
    fn wipe(&mut self) {
        if self.under.is_none()
            && let Some(last) = self.rows.iter().rposition(|r| !r.text(false).is_empty())
        {
            let rows = std::mem::take(&mut self.rows);
            rows[..=last].iter().for_each(|row| self.keep(row));
        }
        self.rows = vec![Row::blank(); ROWS];
    }

    fn escape(&mut self, b: u8) {
        match b {
            b'[' => self.code = Code::Csi(Vec::new()),
            b']' | b'P' | b'X' | b'^' | b'_' => self.code = Code::Text(vec![b], false),
            b'(' | b')' | b'*' | b'+' | b'#' | b'%' | b' ' => self.code = Code::Charset(b),
            b'7' => self.saved = self.at,
            b'8' => self.at = self.saved,
            b'D' => self.line_feed(),
            b'E' => {
                self.line_feed();
                self.at.col = 0;
            }
            b'M' if self.at.row == self.top => self.scroll_down(1),
            b'M' => self.at.row = self.at.row.saturating_sub(1),
            b'c' => {
                self.alternate(false);
                self.wipe();
                let fresh = Self::default();
                let (scrolled, replies) = (self.take_scrolled(), self.take_replies());
                *self = Self {
                    scrolled,
                    replies,
                    ..fresh
                };
            }
            0x1b => self.code = Code::Escape,
            _ => {}
        }
    }

    /// The end of a title or a question about a colour, which is answered as a dark terminal would.
    fn told(&mut self, text: &[u8]) {
        let colour = match text {
            b"]10;?" => "10;rgb:e0e0/e0e0/e0e0",
            b"]11;?" => "11;rgb:1010/1010/1010",
            _ => return,
        };
        self.replies.extend(format!("\x1b]{colour}\x1b\\").bytes());
    }

    fn alternate(&mut self, on: bool) {
        match (on, self.under.take()) {
            (true, None) => {
                let rows = std::mem::replace(&mut self.rows, vec![Row::blank(); ROWS]);
                self.under = Some((rows, self.at));
            }
            (false, Some((rows, at))) => {
                (self.rows, self.at) = (rows, at);
                (self.top, self.bottom) = (0, ROWS - 1);
            }
            (_, under) => self.under = under,
        }
    }

    fn mode(&mut self, private: bool, n: usize, on: bool) {
        match (private, n) {
            (true, 1) => self.app_keys = on,
            (true, 7) => self.wrap = on,
            (true, 47 | 1047 | 1049) => self.alternate(on),
            (true, 1048) if on => self.saved = self.at,
            (true, 1048) => self.at = self.saved,
            (true, 2004) => self.paste_marks = on,
            (false, 4) => self.insert = on,
            _ => {}
        }
    }

    fn csi(&mut self, code: &[u8], end: u8) {
        let text = String::from_utf8_lossy(code);
        let private = text.starts_with(['?', '>', '=', '<']);
        let body = text.trim_start_matches(['?', '>', '=', '<']);
        let digits = body.trim_end_matches(|c: char| (' '..='/').contains(&c));
        let between = &body[digits.len()..];
        let all: Vec<Option<usize>> = digits.split(';').map(|p| p.split(':').next()?.parse().ok()).collect();
        // a count that is not given, or 0, is 1
        let nth = |i: usize| all.get(i).copied().flatten().unwrap_or(0).min(10_000);
        let n = nth(0).max(1);
        let Cursor { row, col, .. } = self.at;
        if !between.is_empty() {
            match (between, end) {
                // "is this mode there?" is best answered at once, even with no
                ("$", b'p') => {
                    let mark = if private { "?" } else { "" };
                    self.replies.extend(format!("\x1b[{mark}{};0$y", nth(0)).bytes());
                }
                ("!", b'p') => {
                    (self.top, self.bottom, self.insert, self.wrap) = (0, ROWS - 1, false, true);
                    (self.at.reverse, self.at.drawing) = (false, false);
                }
                _ => {}
            }
            return;
        }
        if private && !matches!(end, b'h' | b'l' | b'c' | b'n' | b'J' | b'K') {
            return;
        }
        if !matches!(end, b'm' | b'h' | b'l' | b'n' | b'c') {
            self.at.full = false;
        }
        match end {
            b'A' => self.at.row = row.saturating_sub(n).max(if row >= self.top { self.top } else { 0 }),
            b'B' | b'e' => self.at.row = (row + n).min(if row <= self.bottom { self.bottom } else { ROWS - 1 }),
            b'C' | b'a' => self.at.col = (col + n).min(COLS - 1),
            b'D' => self.at.col = col.saturating_sub(n),
            b'E' => (self.at.row, self.at.col) = ((row + n).min(ROWS - 1), 0),
            b'F' => (self.at.row, self.at.col) = (row.saturating_sub(n), 0),
            b'G' | b'`' => self.at.col = (n - 1).min(COLS - 1),
            b'd' => self.at.row = (n - 1).min(ROWS - 1),
            b'H' | b'f' => {
                (self.at.row, self.at.col) = ((n - 1).min(ROWS - 1), (nth(1).max(1) - 1).min(COLS - 1));
            }
            b'J' => match nth(0) {
                0 if (row, col) == (0, 0) => self.wipe(),
                0 => {
                    self.erase(row, col, COLS);
                    (row + 1..ROWS).for_each(|r| self.rows[r] = Row::blank());
                }
                1 => {
                    (0..row).for_each(|r| self.rows[r] = Row::blank());
                    self.erase(row, 0, col + 1);
                }
                2 => self.wipe(),
                _ => {}
            },
            b'K' => match nth(0) {
                0 => self.erase(row, col, COLS),
                1 => self.erase(row, 0, col + 1),
                _ => self.erase(row, 0, COLS),
            },
            b'X' => self.erase(row, col, (col + n).min(COLS)),
            b'P' => {
                let cells = &mut self.rows[row].cells;
                cells.drain(col..(col + n).min(COLS));
                cells.resize(COLS, Row::blank().cells[0].clone());
            }
            b'@' => {
                let blank = Row::blank().cells[0].clone();
                let cells = &mut self.rows[row].cells;
                cells.splice(col..col, vec![blank; n.min(COLS)]);
                cells.truncate(COLS);
            }
            b'L' | b'M' if (self.top..=self.bottom).contains(&row) => {
                // the rows from here on move, and none of them is output that scrolls off
                let top = std::mem::replace(&mut self.top, row);
                let under = self.under.take();
                self.under = under.or(Some((Vec::new(), Cursor::default())));
                match end {
                    b'L' => self.scroll_down(n),
                    _ => self.scroll_up(n),
                }
                self.under = self.under.take().filter(|(rows, _)| !rows.is_empty());
                self.top = top;
                self.at.col = 0;
            }
            b'S' => self.scroll_up(n),
            b'T' => self.scroll_down(n),
            b'r' => {
                let bottom = if nth(1) == 0 { ROWS } else { nth(1).min(ROWS) };
                if n < bottom {
                    (self.top, self.bottom) = (n - 1, bottom - 1);
                    (self.at.row, self.at.col) = (0, 0);
                }
            }
            b'h' | b'l' => all.iter().flatten().for_each(|n| self.mode(private, *n, end == b'h')),
            b's' => self.saved = self.at,
            b'u' => self.at = self.saved,
            b'm' => self.colours(digits),
            b'n' => match nth(0) {
                5 => self.replies.extend(b"\x1b[0n"),
                6 => {
                    let mark = if private { "?" } else { "" };
                    self.replies
                        .extend(format!("\x1b[{mark}{};{}R", row + 1, col + 1).bytes());
                }
                _ => {}
            },
            b'c' if text.starts_with('>') => self.replies.extend(b"\x1b[>0;10;1c"),
            b'c' if !text.starts_with('=') && nth(0) == 0 => self.replies.extend(b"\x1b[?62;22c"),
            b't' if nth(0) == 18 => self.replies.extend(format!("\x1b[8;{ROWS};{COLS}t").bytes()),
            _ => {}
        }
    }

    fn erase(&mut self, row: usize, from: usize, to: usize) {
        let row = &mut self.rows[row];
        row.cells[from..to].fill(Row::blank().cells[0].clone());
        row.wrapped &= to < COLS;
    }

    /// Of all colours only their swap says something without a screen to see it on.
    fn colours(&mut self, all: &str) {
        let mut parts = all
            .split(';')
            .map(|p| p.split(':').next().unwrap_or("").parse::<u32>().unwrap_or(0));
        while let Some(n) = parts.next() {
            match n {
                0 | 27 => self.at.reverse = false,
                7 => self.at.reverse = true,
                // `38;5;7` is a colour, and `38:5:7` is one part
                38 | 48 | 58 if !all.contains(':') => match parts.next() {
                    Some(5) => drop(parts.next()),
                    Some(2) => drop(parts.by_ref().take(3).count()),
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(text: &str) -> Screen {
        let mut s = Screen::default();
        s.feed(text.as_bytes());
        s
    }

    #[test]
    fn what_is_drawn_over_is_gone_and_the_text_is_what_one_sees() {
        let seen = |text: &str| after(text).shown().text;
        assert_eq!(seen("one\r\ntwo\r\n"), "one\ntwo");
        assert_eq!(seen("10%\r50%\r\x1b[K100%\r\n"), "100%");
        assert_eq!(seen("abc\x08\x08X"), "aXc");
        assert_eq!(seen("\x1b[1;31mred\x1b[0m plain\x1b]0;title\x07!"), "red plain!");
        // a list that is drawn again further up
        assert_eq!(
            seen("? pick\r\n> a\r\n  b\r\n\x1b[2A\x1b[J  a\r\n> b\r\n"),
            "? pick\n  a\n> b"
        );
        assert_eq!(seen("\x1b(0lqk\x1b(B ok"), "┌─┐ ok");
        assert_eq!(seen("a\tb"), "a       b");
        assert_eq!(seen("ab\x1b[1D\x1b[@-"), "a-b");
        assert_eq!(seen("abcd\x1b[3D\x1b[2Pe"), "ae");
        // accents, wide characters, and one that comes in two pieces
        assert_eq!(seen("cafe\u{301} 日本 \u{1f600}!"), "cafe\u{301} 日本 \u{1f600}!");
        let mut s = Screen::default();
        s.feed(&"é".as_bytes()[..1]);
        s.feed(&"é".as_bytes()[1..]);
        s.feed(b"\xff.");
        assert_eq!(s.shown().text, "é\u{fffd}.");
    }

    #[test]
    fn a_long_line_is_one_line_and_what_scrolls_off_is_kept() {
        let long = "x".repeat(COLS * 2 + 5);
        assert_eq!(after(&format!("{long}\r\nnext")).shown().text, format!("{long}\nnext"));
        let mut s = Screen::default();
        let lines: String = (0..100).map(|i| format!("line {i}\r\n")).collect();
        s.feed(lines.as_bytes());
        let all = s.take_scrolled() + &s.shown().text;
        assert_eq!(all, lines.replace("\r\n", "\n").trim_end());
        // a screen that is cleared was output as well
        s.feed(b"\x1b[H\x1b[2J\x1b[3Jnew");
        assert!(s.take_scrolled().ends_with("line 99\n"));
        assert_eq!(s.shown().text, "new");
        // a bar at the bottom stays, and what scrolls above it is kept
        let mut s = after("\x1b[1;39r");
        s.feed(b"\x1b[40;1Hbar\x1b[39;1H");
        s.feed(lines.as_bytes());
        assert!(s.take_scrolled().contains("line 40\n") && s.shown().text.ends_with("bar"));
    }

    #[test]
    fn a_full_screen_program_is_seen_as_it_draws_and_leaves_what_was_there() {
        let mut s = after("$ menu\r\n\x1b[?1049h\x1b[2J\x1b[H one \r\n\x1b[7m two \x1b[27m\r\n\x1b[38;5;7m three");
        let shown = s.shown();
        assert_eq!(shown.text, "$ menu");
        assert_eq!(shown.full.unwrap(), [" one", "⟦ two⟧", " three"]);
        assert_eq!(shown.cursor, (3, 7));
        s.feed(b"\x1b[2;1H\x1b[M\x1b[?1049ldone");
        assert_eq!((s.shown().text.as_str(), s.shown().full), ("$ menu\ndone", None));
        assert_eq!(s.take_scrolled(), "");
    }

    #[test]
    fn questions_to_the_terminal_are_answered() {
        let mut s = after("ab\x1b[6n\x1b[c\x1b[5n\x1b]11;?\x07");
        let said = String::from_utf8(s.take_replies()).unwrap();
        assert_eq!(said, "\x1b[1;3R\x1b[?62;22c\x1b[0n\x1b]11;rgb:1010/1010/1010\x1b\\");
        s.feed(b"\x1b[?1h\x1b[?2004h");
        assert!(s.app_keys && s.paste_marks && s.take_replies().is_empty());
    }

    #[test]
    fn no_output_can_break_it() {
        // every code with odd numbers, at every edge of the screen
        let mut s = Screen::default();
        for end in 0x40..0x7f_u8 {
            for code in [
                "",
                "0",
                "1",
                "99999999999999999999",
                "5;2",
                "40;120",
                "3;1",
                "?1049",
                ">",
                "1;;1",
                "$",
                "!",
            ] {
                for place in ["\x1b[H", "\x1b[40;120H", "\x1b[20;60H", "\x1b[5;10r"] {
                    s.feed(format!("{place}\x1b[{code}{}日x\n", end as char).as_bytes());
                }
            }
            s.feed(&[0x1b, end, b'a', 0x1b]);
        }
        let mut noise = 7u32;
        for _ in 0..200_000 {
            noise = noise.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            s.feed(&[(noise >> 16) as u8]);
        }
        s.shown();
    }
}
