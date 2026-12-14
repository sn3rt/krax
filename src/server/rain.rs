//! The rain floats open and close with (`krax.animations.style = "rain"`,
//! the default), the same as 0xin's windows (and hexe's floats): Matrix
//! rain falls down the float column by column, uncovering it as it opens and
//! wiping it away as it closes.
//!
//! Each column has its own head falling from the top, starting a little
//! later or sooner than its neighbours (a slow wave across the columns plus
//! jitter) and falling a little faster or slower, with a trail of glyphs
//! behind it. Opening, the float shows above the head and the trail tints
//! it with the rain; closing, it shows below the head and the trail falls
//! over whatever is beneath. The head is the brightest glyph, the trail
//! fades out behind it with gaps so it reads as rain, and now and then a
//! glyph changes.
//!
//! Terminal cells are the rain's cells, so the layout is 0xin's cell for
//! cell; only the drawing differs (glyphs in cells instead of a texture).

use compact_str::CompactString;

use super::color::{self, Rgb};
use super::dissolve::Fx;
use super::grid::{Cell, Color, Grid, Style, attr};
use super::images;

/// What the rain falls in: half-width katakana, digits and a few marks.
const GLYPHS: [char; 60] = [
    'ｱ', 'ｲ', 'ｳ', 'ｴ', 'ｵ', 'ｶ', 'ｷ', 'ｸ', 'ｹ', 'ｺ', 'ｻ', 'ｼ', 'ｽ', 'ｾ', 'ｿ', 'ﾀ', 'ﾁ', 'ﾂ', 'ﾃ',
    'ﾄ', 'ﾅ', 'ﾆ', 'ﾇ', 'ﾈ', 'ﾉ', 'ﾊ', 'ﾋ', 'ﾌ', 'ﾍ', 'ﾎ', 'ﾏ', 'ﾐ', 'ﾑ', 'ﾒ', 'ﾓ', 'ﾔ', 'ﾕ', 'ﾖ',
    'ﾗ', 'ﾘ', 'ﾙ', 'ﾚ', 'ﾛ', 'ﾜ', 'ﾝ', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', ':', '.',
    '+', '*', '=',
];

/// How often a flickering glyph changes, and how many glyphs flicker (one
/// in this many).
const FLICKER_MS: u32 = 95;
const FLICKER_ONE_IN: u32 = 16;

/// How strongly the trail tints the float it uncovers, at the head's end.
const TINT: f32 = 0.45;

/// The rain over one float, at one moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rain {
    /// Uncovering the float (opening), or wiping it away (closing).
    pub showing: bool,
    /// How far along, eased: 0 at the start, 1 at the end.
    pub p: f32,
    /// Which rain: every run falls a little differently.
    pub seed: u32,
    /// Since it started, for the glyphs that flicker.
    pub elapsed_ms: u32,
}

/// One column of the rain: when its head starts falling (as a part of the
/// whole run), how fast, how long its trail is, which colour it falls in.
struct Column {
    delay: f32,
    speed: f32,
    trail: i32,
    color: usize,
}

impl Rain {
    fn column(&self, i: i32, colors: usize) -> Column {
        // A slow wave across the columns, plus jitter.
        let phase = unit(self.seed, -1, 0) * std::f32::consts::TAU;
        let wave = 0.08 * (0.5 + 0.5 * (i as f32 * 0.45 + phase).sin());
        let jitter = unit(self.seed, i, 0) * 0.16;
        Column {
            delay: (jitter + wave + 0.06).clamp(0.0, 0.3),
            speed: 1.0 + unit(self.seed, i, 1) * 0.38,
            trail: 6 + (unit(self.seed, i, 2) * 8.0) as i32,
            color: ((unit(self.seed, i, 3) * colors as f32) as usize).min(colors.max(1) - 1),
        }
    }

    /// The row column `c`'s head is in: -1 before it starts, `rows + trail`
    /// once it and its trail have fallen past the bottom.
    fn head(&self, c: &Column, rows: i32) -> i32 {
        let q = ((self.p - c.delay) / (1.0 - c.delay) * c.speed).clamp(0.0, 1.0);
        (q * (rows + c.trail + 1) as f32).floor() as i32 - 1
    }

    /// The rows of column `i` that still show the float: those above the
    /// head as it opens, below it as it closes.
    pub fn shown(&self, i: i32, rows: i32) -> std::ops::Range<i32> {
        let head = self.head(&self.column(i, 1), rows);
        if self.showing {
            0..head.clamp(0, rows)
        } else {
            (head + 1).clamp(0, rows)..rows
        }
    }

    /// The glyph in column `i`, row `row`: fixed for the run, but one in
    /// `FLICKER_ONE_IN` changes every `FLICKER_MS`.
    fn glyph(&self, i: i32, row: i32) -> char {
        let at = hash(self.seed ^ hash(((i as u32) << 16) ^ row as u32));
        let tick = if at.is_multiple_of(FLICKER_ONE_IN) {
            self.elapsed_ms / FLICKER_MS
        } else {
            0
        };
        GLYPHS[hash(at ^ tick.wrapping_mul(0x9e37_79b9)) as usize % GLYPHS.len()]
    }
}

/// Draw `source` — the whole float, its top-left at (`x0`, `y0`) — into
/// `frame` under `rain`. `frame` must already hold everything beneath the
/// float: what the float does not cover yet (or any more) shows it, and the
/// rain's glyphs fade into its colours. Nothing is drawn outside the float.
pub fn apply(frame: &mut Grid, source: &Grid, x0: u16, y0: u16, rain: &Rain, fx: &Fx<'_>) {
    let (cols, rows) = (source.cols as i32, source.rows as i32);
    if cols == 0 || rows == 0 {
        return;
    }
    let fallback = [[0, 255, 102]];
    let colors = if fx.colors.is_empty() {
        &fallback[..]
    } else {
        fx.colors
    };
    let shown: Vec<std::ops::Range<i32>> = (0..cols).map(|i| rain.shown(i, rows)).collect();
    let is_shown = |i: i32, row: i32| (0..cols).contains(&i) && shown[i as usize].contains(&row);

    // What of the float shows.
    for i in 0..cols {
        for row in shown[i as usize].clone() {
            let Some(cell) = source.get(i as u16, row as u16) else {
                continue;
            };
            let (x, y) = (x0 + i as u16, y0 + row as u16);
            match cell.width {
                // The right half of a wide character goes with its left.
                0 => {}
                // Half of it shown: a blank in its colours, not half a glyph.
                2 if !is_shown(i + 1, row) => frame.set(x, y, Cell::blank(cell.style)),
                _ => frame.set(x, y, cell.clone()),
            }
        }
    }

    // The rain over it.
    for i in 0..cols {
        let c = rain.column(i, colors.len());
        let head = rain.head(&c, rows);
        let tone = colors[c.color];
        for d in 0..=c.trail {
            let row = head - d;
            if row < 0 {
                break;
            }
            if row >= rows {
                continue;
            }
            let (x, y) = (x0 + i as u16, y0 + row as u16);
            // How much of the trail is left behind this cell: 1 at the
            // head, towards 0 at its end.
            let left = 1.0 - d as f32 / (c.trail + 1) as f32;
            if rain.showing && d > 0 {
                tint(frame, x, y, tone, TINT * left, fx);
            }
            // Gaps in the trail, so it reads as rain, not a bar.
            if d > 0 && hash(rain.seed ^ hash((i * 7919 + row) as u32)).is_multiple_of(4) {
                continue;
            }
            let (glow, alpha, bold) = match d {
                // The head: much of the way to white.
                0 => (color::lerp([255, 255, 255], tone, 0.55), 1.0, true),
                1 | 2 => (tone, 1.0, false),
                _ => (tone, (left * 1.15).clamp(0.15, 1.0), false),
            };
            let Some((under, bg)) = background(frame, x, y, fx) else {
                continue;
            };
            let mut text = CompactString::const_new("");
            text.push(rain.glyph(i, row));
            let style = Style {
                fg: rgb(color::lerp(under, glow, alpha)),
                bg,
                ul: Color::Default,
                attrs: if bold { attr::BOLD } else { 0 },
            };
            frame.set(
                x,
                y,
                Cell {
                    text,
                    width: 1,
                    style,
                },
            );
        }
    }
}

/// Wash the cell at (`x`, `y`) `amount` of the way toward `tone`. Image
/// cells are left alone: their colours say which image they show.
fn tint(frame: &mut Grid, x: u16, y: u16, tone: Rgb, amount: f32, fx: &Fx<'_>) {
    let Some(cell) = frame.get(x, y) else { return };
    if cell.width == 0 || images::parse_placeholder(&cell.text).is_some() {
        return;
    }
    let mut cell = cell.clone();
    let st = cell.style;
    let (fg, bg) = if st.attrs & attr::INVERSE != 0 {
        (fx.host.resolve(st.bg, true), fx.host.resolve(st.fg, false))
    } else {
        (fx.host.resolve(st.fg, false), fx.host.resolve(st.bg, true))
    };
    cell.style.fg = rgb(color::lerp(fg, tone, amount));
    cell.style.bg = rgb(color::lerp(bg, tone, amount));
    cell.style.attrs &= !attr::INVERSE;
    frame.set(x, y, cell);
}

/// The background at (`x`, `y`) in RGB, and as the colour to keep drawing
/// there.
fn background(frame: &Grid, x: u16, y: u16, fx: &Fx<'_>) -> Option<(Rgb, Color)> {
    let st = frame.get(x, y)?.style;
    if st.attrs & attr::INVERSE != 0 {
        let c = fx.host.resolve(st.fg, false);
        Some((c, rgb(c)))
    } else {
        Some((fx.host.resolve(st.bg, true), st.bg))
    }
}

fn rgb(c: Rgb) -> Color {
    Color::Rgb(c[0], c[1], c[2])
}

/// A well-mixed 32-bit hash (lowbias32).
fn hash(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x
}

/// A number in 0..1 for column `i`'s `salt`.
fn unit(seed: u32, i: i32, salt: u32) -> f32 {
    let h = hash(seed ^ hash((i as u32).wrapping_mul(4).wrapping_add(salt)));
    (h >> 8) as f32 / (1u32 << 24) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::HostColors;
    use crate::server::layout::Rect;

    fn rain(showing: bool, p: f32) -> Rain {
        Rain {
            showing,
            p,
            seed: 7,
            elapsed_ms: 0,
        }
    }

    /// A 30 × 12 float full of `#`, with a wide character on row 5.
    fn float() -> Grid {
        let mut g = Grid::new(30, 12);
        let hash = Cell {
            text: CompactString::const_new("#"),
            width: 1,
            style: Style::fg(Color::Idx(7)),
        };
        g.fill(0, 0, 30, 12, &hash);
        g.put_str(10, 5, "漢", Style::default(), 30);
        g
    }

    /// What is beneath: a 40 × 16 screen of dots.
    fn beneath() -> Grid {
        let mut g = Grid::new(40, 16);
        let dot = Cell {
            text: CompactString::const_new("."),
            width: 1,
            style: Style::fg(Color::Idx(8)),
        };
        g.fill(0, 0, 40, 16, &dot);
        g
    }

    const GREEN: [Rgb; 1] = [[0, 255, 0]];

    fn drawn_with(r: &Rain, colors: &[Rgb]) -> Grid {
        let host = HostColors::default();
        let fx = Fx {
            host: &host,
            colors,
            clip: Rect::new(0, 0, 40, 16),
        };
        let mut frame = beneath();
        apply(&mut frame, &float(), 5, 2, r, &fx);
        frame
    }

    fn drawn(r: &Rain) -> Grid {
        drawn_with(r, &GREEN)
    }

    /// The float drawn plainly over what is beneath.
    fn whole() -> Grid {
        let mut frame = beneath();
        let f = float();
        for y in 0..f.rows {
            for x in 0..f.cols {
                let c = f.get(x, y).unwrap();
                if c.width != 0 {
                    frame.set(5 + x, 2 + y, c.clone());
                }
            }
        }
        frame
    }

    fn glyphs(g: &Grid) -> usize {
        g.cells
            .iter()
            .filter(|c| c.text.chars().next().is_some_and(|ch| GLYPHS.contains(&ch)))
            .count()
    }

    fn total_shown(r: &Rain) -> i32 {
        (0..30).map(|i| r.shown(i, 12).len() as i32).sum()
    }

    #[test]
    fn opening_starts_with_nothing_and_ends_with_the_whole_float() {
        assert_eq!(drawn(&rain(true, 0.0)), beneath());
        assert_eq!(drawn(&rain(true, 1.0)), whole());
    }

    #[test]
    fn closing_is_the_other_way_round() {
        assert_eq!(drawn(&rain(false, 0.0)), whole());
        assert_eq!(drawn(&rain(false, 1.0)), beneath());
    }

    #[test]
    fn mid_way_part_shows_and_glyphs_fall() {
        for showing in [true, false] {
            let r = rain(showing, 0.5);
            let shown = total_shown(&r);
            assert!(shown > 0 && shown < 30 * 12, "{showing}: {shown}");
            assert!(glyphs(&drawn(&r)) > 10, "{showing}: rain falls");
        }
    }

    #[test]
    fn opening_shows_the_top_first_and_closing_keeps_the_bottom_last() {
        for i in 0..30 {
            let open = rain(true, 0.5).shown(i, 12);
            assert!(open.is_empty() || open.start == 0, "opening: {open:?}");
            let close = rain(false, 0.5).shown(i, 12);
            assert!(close.is_empty() || close.end == 12, "closing: {close:?}");
        }
    }

    #[test]
    fn what_shows_only_grows_as_it_opens_and_shrinks_as_it_closes() {
        let (mut opening, mut closing) = (0, 30 * 12);
        for step in 0..=40 {
            let p = step as f32 / 40.0;
            let o = total_shown(&rain(true, p));
            let c = total_shown(&rain(false, p));
            assert!(o >= opening, "step {step}: {o} < {opening}");
            assert!(c <= closing, "step {step}: {c} > {closing}");
            (opening, closing) = (o, c);
        }
    }

    #[test]
    fn everything_stays_inside_the_float() {
        let below = beneath();
        for step in 0..=20 {
            let r = rain(step % 2 == 0, step as f32 / 20.0);
            let f = drawn(&r);
            for y in 0..16 {
                for x in 0..40 {
                    let inside = (5..35).contains(&x) && (2..14).contains(&y);
                    if !inside {
                        assert_eq!(f.get(x, y), below.get(x, y), "step {step} ({x},{y})");
                    }
                }
            }
        }
    }

    #[test]
    fn columns_fall_differently_but_the_same_rain_falls_the_same() {
        let r = rain(true, 0.4);
        assert_eq!(drawn(&r), drawn(&r));
        let heights: std::collections::HashSet<usize> =
            (0..30).map(|i| r.shown(i, 12).len()).collect();
        assert!(heights.len() > 3, "the columns are staggered: {heights:?}");
        let other = Rain { seed: 8, ..r };
        assert_ne!(drawn(&r), drawn(&other));
    }

    #[test]
    fn each_column_takes_one_of_the_colours() {
        let colors = [[255, 0, 0], [0, 0, 255]];
        let f = drawn_with(&rain(false, 0.5), &colors);
        // Trail glyphs right behind a head are drawn in the column's colour.
        let used: std::collections::HashSet<Color> = f
            .cells
            .iter()
            .filter(|c| c.text.chars().next().is_some_and(|ch| GLYPHS.contains(&ch)))
            .map(|c| c.style.fg)
            .filter(|fg| matches!(fg, Color::Rgb(255, 0, 0) | Color::Rgb(0, 0, 255)))
            .collect();
        assert_eq!(used.len(), 2, "both colours fall: {used:?}");
    }

    #[test]
    fn a_few_glyphs_flicker_and_the_rest_hold() {
        let r = rain(false, 0.5);
        let later = Rain {
            elapsed_ms: 1000,
            ..r
        };
        let (a, b) = (drawn(&r), drawn(&later));
        let changed = a.cells.iter().zip(&b.cells).filter(|(x, y)| x != y).count();
        assert!(changed > 0, "some flicker");
        assert!(
            changed * 4 < glyphs(&a),
            "most hold: {changed} of {}",
            glyphs(&a)
        );
    }

    #[test]
    fn a_wide_character_is_never_cut_in_half() {
        for step in 0..=40 {
            let f = drawn(&rain(step % 2 == 0, step as f32 / 40.0));
            for y in 0..16 {
                for x in 0..40u16 {
                    if f.get(x, y).unwrap().width == 2 {
                        assert_eq!(f.get(x + 1, y).unwrap().width, 0, "step {step}");
                    }
                }
            }
        }
    }
}
