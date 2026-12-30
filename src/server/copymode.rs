//! Moving and searching through a pane's text in scroll mode. A line is
//! handled as one character per column, so an index is a column.

use unicode_width::UnicodeWidthStr;

use super::grid::graphemes;

/// A place in a pane's history: line (0 is the oldest), column.
pub type Pos = (usize, u16);

/// A line's text by column. A wide character fills both of its columns.
pub fn columns(text: &str) -> Vec<char> {
    graphemes(text)
        .flat_map(|g| {
            let c = g.chars().next().unwrap_or(' ');
            std::iter::repeat_n(c, UnicodeWidthStr::width(g).clamp(1, 2))
        })
        .collect()
}

/// Where `query` occurs in a line, as inclusive column ranges. Upper case in
/// the query makes the search case-sensitive.
pub fn find(line: &[char], query: &str) -> Vec<(u16, u16)> {
    let exact = query.chars().any(char::is_uppercase);
    let fold = |c: char| {
        if exact {
            c
        } else {
            c.to_lowercase().next().unwrap_or(c)
        }
    };
    let want: Vec<char> = columns(query).into_iter().map(fold).collect();
    if want.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut x = 0;
    while x + want.len() <= line.len() {
        if line[x..].iter().zip(&want).all(|(&a, &b)| fold(a) == b) {
            out.push((x as u16, (x + want.len() - 1) as u16));
            x += want.len();
        } else {
            x += 1;
        }
    }
    out
}

/// The next match after `from` (or before it), going round at the end.
/// The flag says whether it did.
pub fn search(lines: &[String], query: &str, from: Pos, backward: bool) -> Option<(Pos, bool)> {
    let n = lines.len();
    if n == 0 {
        return None;
    }
    let start = from.0.min(n - 1);
    // The starting line comes up twice: first the part ahead of the cursor,
    // and at the very end the part behind it.
    for step in 0..=n {
        let i = if backward {
            (start + n - step % n) % n
        } else {
            (start + step) % n
        };
        let hits = find(&columns(&lines[i]), query);
        let ahead = |x: u16| step > 0 || if backward { x < from.1 } else { x > from.1 };
        let hit = if backward {
            hits.iter().rev().find(|h| ahead(h.0))
        } else {
            hits.iter().find(|h| ahead(h.0))
        };
        if let Some(&(x, _)) = hit {
            let wrapped = step == n || if backward { i > start } else { i < start };
            return Some(((i, x), wrapped));
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    /// `w`: the start of the next word.
    Next,
    /// `b`: the start of this word, or the one before.
    Back,
    /// `e`: the end of this word, or the next.
    End,
}

fn class(c: char) -> u8 {
    match c {
        c if c.is_whitespace() => 0,
        c if c.is_alphanumeric() || c == '_' => 1,
        _ => 2,
    }
}

/// Move by a word as vi does. `line` reads one of the `total` lines. Stays
/// put when there is no further word.
pub fn word(from: Pos, total: usize, motion: Word, line: impl Fn(usize) -> Vec<char>) -> Pos {
    let (mut y, x) = from;
    let mut text = line(y);
    // Exclusive bound on where to look in the current line.
    let mut x = x as usize;
    let starts =
        |t: &[char], i: usize| class(t[i]) != 0 && (i == 0 || class(t[i - 1]) != class(t[i]));
    let ends = |t: &[char], i: usize| {
        class(t[i]) != 0 && (i + 1 == t.len() || class(t[i + 1]) != class(t[i]))
    };
    let mut first = true;
    loop {
        let hit = match motion {
            Word::Next => (if first { x + 1 } else { 0 }..text.len()).find(|&i| starts(&text, i)),
            Word::End => (if first { x + 1 } else { 0 }..text.len()).find(|&i| ends(&text, i)),
            Word::Back => (0..x.min(text.len())).rev().find(|&i| starts(&text, i)),
        };
        if let Some(i) = hit {
            return (y, i as u16);
        }
        match motion {
            Word::Back if y == 0 => return from,
            Word::Back => y -= 1,
            _ if y + 1 >= total => return from,
            _ => y += 1,
        }
        first = false;
        text = line(y);
        x = text.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_gives_columns_and_is_smart_about_case() {
        let l = columns("日本 Error: error");
        assert_eq!(find(&l, "error"), [(5, 9), (12, 16)]);
        assert_eq!(find(&l, "Error"), [(5, 9)]);
        assert_eq!(find(&l, "本"), [(2, 3)]);
        assert_eq!(find(&l, ""), []);
        assert_eq!(find(&columns("aaa"), "aa"), [(0, 1)]);
    }

    #[test]
    fn search_goes_both_ways_and_round_the_end() {
        let lines: Vec<String> = ["x one x", "two", "x"].map(String::from).to_vec();
        let go = |from, back| search(&lines, "x", from, back);
        assert_eq!(go((0, 0), false), Some(((0, 6), false)));
        assert_eq!(go((0, 6), false), Some(((2, 0), false)));
        assert_eq!(go((2, 0), false), Some(((0, 0), true)));
        assert_eq!(go((2, 0), true), Some(((0, 6), false)));
        assert_eq!(go((0, 0), true), Some(((2, 0), true)));
        // The only match is the one the cursor is on: found by going round.
        assert_eq!(search(&lines, "two", (1, 0), false), Some(((1, 0), true)));
        assert_eq!(search(&lines, "two", (1, 0), true), Some(((1, 0), true)));
        assert_eq!(search(&lines, "nope", (1, 0), false), None);
    }

    #[test]
    fn words_are_walked_as_in_vi() {
        let lines = ["foo.bar  baz", "", "  end"];
        let go = |from, m| word(from, lines.len(), m, |y| columns(lines[y]));
        assert_eq!(go((0, 0), Word::Next), (0, 3));
        assert_eq!(go((0, 4), Word::Next), (0, 9));
        assert_eq!(go((0, 9), Word::Next), (2, 2), "over the blank line");
        assert_eq!(go((2, 2), Word::Next), (2, 2), "nowhere left to go");
        assert_eq!(go((0, 0), Word::End), (0, 2));
        assert_eq!(go((0, 11), Word::End), (2, 4));
        assert_eq!(go((2, 4), Word::Back), (2, 2));
        assert_eq!(go((2, 2), Word::Back), (0, 9));
        assert_eq!(go((0, 0), Word::Back), (0, 0));
    }
}
