//! A cell grid for one client frame, and the diff that turns two frames into
//! the bytes the outer terminal needs.

use std::hash::{Hash, Hasher};
use std::io::Write;
use std::rc::Rc;

use compact_str::CompactString;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Color {
    #[default]
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

impl Color {
    /// Parse `"#rrggbb"`, `"#rgb"`, a palette index `"5"`/`5`, or `"default"`.
    pub fn parse(s: &str) -> Option<Color> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("default") || s.eq_ignore_ascii_case("none") {
            return Some(Color::Default);
        }
        if let Some(hex) = s.strip_prefix('#') {
            let v = |i: usize, len: usize| u8::from_str_radix(&hex[i..i + len], 16).ok();
            return match hex.len() {
                6 => Some(Color::Rgb(v(0, 2)?, v(2, 2)?, v(4, 2)?)),
                3 => Some(Color::Rgb(v(0, 1)? * 17, v(1, 1)? * 17, v(2, 1)? * 17)),
                _ => None,
            };
        }
        let named = match s.to_ascii_lowercase().as_str() {
            "black" => Some(0),
            "red" => Some(1),
            "green" => Some(2),
            "yellow" => Some(3),
            "blue" => Some(4),
            "magenta" => Some(5),
            "cyan" => Some(6),
            "white" => Some(7),
            "brightblack" | "gray" | "grey" => Some(8),
            "brightred" => Some(9),
            "brightgreen" => Some(10),
            "brightyellow" => Some(11),
            "brightblue" => Some(12),
            "brightmagenta" => Some(13),
            "brightcyan" => Some(14),
            "brightwhite" => Some(15),
            _ => None,
        };
        if let Some(i) = named {
            return Some(Color::Idx(i));
        }
        s.parse::<u8>().ok().map(Color::Idx)
    }
}

pub mod attr {
    pub const BOLD: u16 = 1;
    pub const FAINT: u16 = 2;
    pub const ITALIC: u16 = 4;
    pub const BLINK: u16 = 8;
    pub const INVERSE: u16 = 16;
    pub const INVISIBLE: u16 = 32;
    pub const STRIKE: u16 = 64;
    pub const OVERLINE: u16 = 128;
    /// Underline kind lives in bits 8..11 (0 = none, 1 single, 2 double,
    /// 3 curly, 4 dotted, 5 dashed).
    pub const UNDERLINE_SHIFT: u16 = 8;
    pub const UNDERLINE_MASK: u16 = 0b111 << UNDERLINE_SHIFT;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub ul: Color,
    pub attrs: u16,
}

impl Style {
    pub fn fg(fg: Color) -> Self {
        Style {
            fg,
            ..Default::default()
        }
    }
    pub fn with_bg(mut self, bg: Color) -> Self {
        self.bg = bg;
        self
    }
    pub fn bold(mut self) -> Self {
        self.attrs |= attr::BOLD;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub text: CompactString,
    /// 1 for a normal cell, 2 for the head of a wide character, 0 for the
    /// column a wide character spills into (never printed).
    pub width: u8,
    pub style: Style,
    /// Where a hyperlink (OSC 8) on this cell leads.
    pub link: Option<Rc<str>>,
}

impl Default for Cell {
    fn default() -> Self {
        Cell {
            text: CompactString::const_new(" "),
            width: 1,
            style: Style::default(),
            link: None,
        }
    }
}

impl Cell {
    pub fn blank(style: Style) -> Self {
        Cell {
            text: CompactString::const_new(" "),
            width: 1,
            style,
            link: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grid {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
}

impl Grid {
    pub fn new(cols: u16, rows: u16) -> Self {
        Grid {
            cols,
            rows,
            cells: vec![Cell::default(); cols as usize * rows as usize],
        }
    }

    #[inline]
    fn idx(&self, x: u16, y: u16) -> usize {
        y as usize * self.cols as usize + x as usize
    }

    pub fn get(&self, x: u16, y: u16) -> Option<&Cell> {
        (x < self.cols && y < self.rows).then(|| &self.cells[self.idx(x, y)])
    }

    /// Place one cell, repairing any wide character it overlaps.
    ///
    /// Everything shown comes through here, names of files and processes
    /// included, and `diff` sends it to the terminal as it is. So this is
    /// where control characters stop.
    pub fn set(&mut self, x: u16, y: u16, mut cell: Cell) {
        if x >= self.cols || y >= self.rows {
            return;
        }
        if cell.text.chars().any(char::is_control) {
            cell.text = CompactString::const_new(crate::text::REPLACEMENT);
        }
        // Overwriting the tail of a wide char: blank its head.
        let i = self.idx(x, y);
        if self.cells[i].width == 0 && x > 0 {
            let h = self.idx(x - 1, y);
            let st = self.cells[h].style;
            self.cells[h] = Cell::blank(st);
        }
        // Overwriting the head of a wide char: blank its tail.
        if self.cells[i].width == 2 && x + 1 < self.cols {
            let t = self.idx(x + 1, y);
            let st = self.cells[t].style;
            self.cells[t] = Cell::blank(st);
        }
        if cell.width == 2 {
            if x + 1 >= self.cols {
                // No room for the wide char: show a blank instead.
                self.cells[i] = Cell::blank(cell.style);
                return;
            }
            let t = self.idx(x + 1, y);
            if self.cells[t].width == 2 && x + 2 < self.cols {
                let tt = self.idx(x + 2, y);
                let st = self.cells[tt].style;
                self.cells[tt] = Cell::blank(st);
            }
            self.cells[t] = Cell {
                text: CompactString::const_new(""),
                width: 0,
                style: cell.style,
                link: cell.link.clone(),
            };
        }
        self.cells[i] = cell;
    }

    pub fn fill(&mut self, x: u16, y: u16, w: u16, h: u16, cell: &Cell) {
        for yy in y..y.saturating_add(h).min(self.rows) {
            for xx in x..x.saturating_add(w).min(self.cols) {
                self.set(xx, yy, cell.clone());
            }
        }
    }

    /// Write a string starting at (x, y), clipped at `max_x` (exclusive).
    /// Returns the column after the last written cell.
    pub fn put_str(&mut self, x: u16, y: u16, s: &str, style: Style, max_x: u16) -> u16 {
        let mut cx = x;
        let max_x = max_x.min(self.cols);
        for g in graphemes(s) {
            let w = UnicodeWidthStr::width(g).clamp(1, 2) as u16;
            if cx + w > max_x {
                break;
            }
            self.set(
                cx,
                y,
                Cell {
                    text: CompactString::new(g),
                    width: w as u8,
                    style,
                    link: None,
                },
            );
            cx += w;
        }
        cx
    }
}

/// Very small grapheme splitter: a base char plus following combining marks,
/// ZWJ sequences and variation selectors.
pub fn graphemes(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = s;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut end = 0;
        let mut join_next = false;
        for (i, c) in rest.char_indices() {
            if i == 0 {
                end = c.len_utf8();
                continue;
            }
            let extend = join_next
                || c == '\u{200d}'
                || ('\u{fe00}'..='\u{fe0f}').contains(&c)
                || ('\u{0300}'..='\u{036f}').contains(&c)
                || ('\u{1f3fb}'..='\u{1f3ff}').contains(&c);
            if !extend {
                break;
            }
            join_next = c == '\u{200d}';
            end = i + c.len_utf8();
        }
        let (g, r) = rest.split_at(end);
        rest = r;
        Some(g)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    Underline,
    Bar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorState {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    pub shape: CursorShape,
    pub blink: bool,
}

/// Emit the bytes that turn `prev` into `next` on a terminal that currently
/// shows `prev` (or anything, when `prev` is `None`). Wrapped in synchronized
/// output so the outer terminal never shows a half-drawn frame.
pub fn diff(
    prev: Option<&Grid>,
    next: &Grid,
    cursor: CursorState,
    prev_cursor: Option<CursorState>,
    out: &mut Vec<u8>,
) {
    let full = match prev {
        Some(p) => p.cols != next.cols || p.rows != next.rows,
        None => true,
    };
    let cursor_moved = prev_cursor != Some(cursor);
    // The character under a cursor that moved is sent again. Some terminals
    // (forn) only draw when text was written, so a bare move would stay
    // invisible until the next key.
    let under_cursor = (cursor_moved && cursor.x < next.cols && cursor.y < next.rows).then(|| {
        let i = next.idx(cursor.x, cursor.y);
        // On the second half of a wide character: its first half.
        i - usize::from(next.cells[i].width == 0 && cursor.x > 0)
    });
    let start_len = out.len();
    out.extend_from_slice(b"\x1b[?2026h\x1b[?25l");
    let body_start = out.len();
    if full {
        out.extend_from_slice(b"\x1b[0m\x1b[H\x1b[2J");
    }

    let mut cur_style: Option<Style> = if full { Some(Style::default()) } else { None };
    // Every frame ends with no link open.
    let mut cur_link: Option<&Rc<str>> = None;
    // Where the terminal cursor is, when we are sure.
    let mut pos: Option<(u16, u16)> = None;

    for y in 0..next.rows {
        let mut x = 0u16;
        while x < next.cols {
            let i = next.idx(x, y);
            let cell = &next.cells[i];
            let changed = full || prev.is_none_or(|p| p.cells[i] != *cell);
            // A wide head whose tail changed still needs reprinting.
            let tail_changed = cell.width == 2
                && x + 1 < next.cols
                && prev.is_some_and(|p| p.cells[i + 1] != next.cells[i + 1]);
            if cell.width == 0 || !(changed || tail_changed || under_cursor == Some(i)) {
                x += 1;
                continue;
            }
            if full && cell.width == 1 && *cell == Cell::default() && under_cursor != Some(i) {
                // Already cleared by ED 2.
                x += 1;
                continue;
            }
            if pos != Some((x, y)) {
                let _ = write!(out, "\x1b[{};{}H", y + 1, x + 1);
            }
            if cur_style != Some(cell.style) {
                write_sgr(out, cell.style);
                cur_style = Some(cell.style);
            }
            if cur_link != cell.link.as_ref() {
                write_link(out, cell.link.as_deref());
                cur_link = cell.link.as_ref();
            }
            if cell.text.is_empty() {
                out.push(b' ');
            } else {
                out.extend_from_slice(cell.text.as_bytes());
            }
            let w = cell.width.max(1) as u16;
            // Only trust our idea of the cursor after plain ASCII; anything
            // else may be measured differently by the outer terminal.
            pos = if cell.text.is_ascii() && x + w < next.cols {
                Some((x + w, y))
            } else {
                None
            };
            x += w;
        }
    }

    if cur_link.is_some() {
        write_link(out, None);
    }
    if out.len() == body_start && !cursor_moved {
        // Nothing changed at all.
        out.truncate(start_len);
        return;
    }
    out.extend_from_slice(b"\x1b[0m");
    let _ = write!(out, "\x1b[{};{}H", cursor.y + 1, cursor.x + 1);
    let shape = match (cursor.shape, cursor.blink) {
        (CursorShape::Block, true) => 1,
        (CursorShape::Block, false) => 2,
        (CursorShape::Underline, true) => 3,
        (CursorShape::Underline, false) => 4,
        (CursorShape::Bar, true) => 5,
        (CursorShape::Bar, false) => 6,
    };
    let _ = write!(out, "\x1b[{shape} q");
    if cursor.visible {
        out.extend_from_slice(b"\x1b[?25h");
    }
    out.extend_from_slice(b"\x1b[?2026l");
}

/// Open a hyperlink, or close the open one. The id ties the pieces of a link
/// together: a wrapped one, or one repainted bit by bit.
fn write_link(out: &mut Vec<u8>, uri: Option<&str>) {
    match uri {
        Some(uri) => {
            let mut h = std::hash::DefaultHasher::new();
            uri.hash(&mut h);
            let _ = write!(out, "\x1b]8;id=krax-{:x};{uri}\x1b\\", h.finish());
        }
        None => out.extend_from_slice(b"\x1b]8;;\x1b\\"),
    }
}

fn write_sgr(out: &mut Vec<u8>, s: Style) {
    out.extend_from_slice(b"\x1b[0");
    let a = s.attrs;
    if a & attr::BOLD != 0 {
        out.extend_from_slice(b";1");
    }
    if a & attr::FAINT != 0 {
        out.extend_from_slice(b";2");
    }
    if a & attr::ITALIC != 0 {
        out.extend_from_slice(b";3");
    }
    match (a & attr::UNDERLINE_MASK) >> attr::UNDERLINE_SHIFT {
        0 => {}
        1 => out.extend_from_slice(b";4"),
        2 => out.extend_from_slice(b";4:2"),
        3 => out.extend_from_slice(b";4:3"),
        4 => out.extend_from_slice(b";4:4"),
        _ => out.extend_from_slice(b";4:5"),
    }
    if a & attr::BLINK != 0 {
        out.extend_from_slice(b";5");
    }
    if a & attr::INVERSE != 0 {
        out.extend_from_slice(b";7");
    }
    if a & attr::INVISIBLE != 0 {
        out.extend_from_slice(b";8");
    }
    if a & attr::STRIKE != 0 {
        out.extend_from_slice(b";9");
    }
    if a & attr::OVERLINE != 0 {
        out.extend_from_slice(b";53");
    }
    match s.fg {
        Color::Default => {}
        Color::Idx(i) if i < 8 => {
            let _ = write!(out, ";{}", 30 + i);
        }
        Color::Idx(i) if i < 16 => {
            let _ = write!(out, ";{}", 90 + i - 8);
        }
        Color::Idx(i) => {
            let _ = write!(out, ";38;5;{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";38;2;{r};{g};{b}");
        }
    }
    match s.bg {
        Color::Default => {}
        Color::Idx(i) if i < 8 => {
            let _ = write!(out, ";{}", 40 + i);
        }
        Color::Idx(i) if i < 16 => {
            let _ = write!(out, ";{}", 100 + i - 8);
        }
        Color::Idx(i) => {
            let _ = write!(out, ";48;5;{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";48;2;{r};{g};{b}");
        }
    }
    match s.ul {
        Color::Default => {}
        Color::Idx(i) => {
            let _ = write!(out, ";58;5;{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";58;2;{r};{g};{b}");
        }
    }
    out.push(b'm');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor() -> CursorState {
        CursorState {
            x: 0,
            y: 0,
            visible: true,
            shape: CursorShape::Block,
            blink: false,
        }
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let mut g = Grid::new(40, 1);
        let name = "x\x1b]52;c;QQ==\x07y\u{9b}31mz\x7f";
        g.put_str(0, 0, name, Style::default(), 40);
        let mut out = Vec::new();
        diff(
            Some(&Grid::new(40, 1)),
            &g,
            cursor(),
            Some(cursor()),
            &mut out,
        );
        let s = String::from_utf8(out).unwrap();
        assert!(!s.contains("\x1b]"), "{s:?}");
        assert!(!s.contains(['\x07', '\u{9b}', '\x7f']), "{s:?}");
        assert!(s.contains("52;c;QQ=="), "the rest is shown: {s:?}");
    }

    #[test]
    fn a_moved_cursor_gets_drawn() {
        use libghostty_vt::render::{Dirty, RenderState};
        let mut g = Grid::new(10, 2);
        g.put_str(0, 1, "ab日c", Style::default(), 10);
        let at = |x| CursorState {
            x,
            y: 1,
            ..cursor()
        };
        let mut term = libghostty_vt::Terminal::new(10, 2).unwrap();
        let mut state = RenderState::new().unwrap();
        let mut out = Vec::new();
        diff(None, &g, at(6), None, &mut out);
        term.vt_write(&out);
        let _ = state.update(&term).unwrap().clean();
        // Back over the text, both halves of the wide character included.
        for x in (0..6).rev() {
            let mut out = Vec::new();
            diff(Some(&g), &g, at(x), Some(at(x + 1)), &mut out);
            term.vt_write(&out);
            let s = state.update(&term).unwrap();
            assert!(!matches!(s.dirty().unwrap(), Dirty::Clean), "column {x}");
            assert_eq!(s.cursor().unwrap().viewport.map(|v| v.x), Some(x));
            let _ = s.clean();
        }
        let mut out = Vec::new();
        diff(Some(&g), &g, at(1), Some(at(2)), &mut out);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("b") && !s.contains(['a', 'c', '日']), "{s:?}");
    }

    #[test]
    fn identical_frames_emit_nothing() {
        let g = Grid::new(10, 3);
        let mut out = Vec::new();
        diff(Some(&g), &g, cursor(), Some(cursor()), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn a_single_changed_cell_is_a_small_update() {
        let a = Grid::new(10, 3);
        let mut b = a.clone();
        b.put_str(4, 1, "x", Style::default(), 10);
        let mut out = Vec::new();
        diff(Some(&a), &b, cursor(), Some(cursor()), &mut out);
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains("\x1b[2;5H"), "{s:?}");
        assert!(s.contains('x'));
        assert!(!s.contains("\x1b[2J"));
    }

    #[test]
    fn links_open_and_close_around_their_cells() {
        let a = Grid::new(10, 1);
        let mut b = a.clone();
        b.put_str(0, 0, "abcd", Style::default(), 10);
        let uri: Rc<str> = "https://krax.test/".into();
        for x in [1, 2] {
            b.cells[x].link = Some(uri.clone());
        }
        let mut out = Vec::new();
        diff(Some(&a), &b, cursor(), Some(cursor()), &mut out);
        let s = String::from_utf8(out).unwrap();
        let open = s.find("https://krax.test/\x1b\\bc\x1b]8;;\x1b\\d");
        assert!(open.is_some(), "{s:?}");
        assert_eq!(s.matches("\x1b]8;").count(), 2);
        // A link that runs to the last changed cell is closed all the same.
        let mut c = b.clone();
        c.cells[3].link = Some(uri);
        let mut out = Vec::new();
        diff(Some(&b), &c, cursor(), Some(cursor()), &mut out);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("\x1b\\d\x1b]8;;\x1b\\"), "{s:?}");
    }

    #[test]
    fn wide_chars_occupy_two_columns() {
        let mut g = Grid::new(6, 1);
        let end = g.put_str(0, 0, "日本", Style::default(), 6);
        assert_eq!(end, 4);
        assert_eq!(g.get(1, 0).unwrap().width, 0);
        // Overwriting the tail blanks the head.
        g.set(1, 0, Cell::default());
        assert_eq!(g.get(0, 0).unwrap().text, " ");
    }

    #[test]
    fn parses_colors() {
        assert_eq!(Color::parse("#7aa2f7"), Some(Color::Rgb(0x7a, 0xa2, 0xf7)));
        assert_eq!(Color::parse("#fff"), Some(Color::Rgb(255, 255, 255)));
        assert_eq!(Color::parse("4"), Some(Color::Idx(4)));
        assert_eq!(Color::parse("blue"), Some(Color::Idx(4)));
        assert_eq!(Color::parse("nope"), None);
    }

    #[test]
    fn grapheme_splitter_keeps_clusters() {
        let g: Vec<&str> = graphemes("a👍🏽b").collect();
        assert_eq!(g, vec!["a", "👍🏽", "b"]);
    }
}
