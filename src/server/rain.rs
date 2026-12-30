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
//! Where every column's head is, its trail, gaps and glyphs come from kine,
//! the animation maths the family shares, so 0xin draws the same rain over
//! its windows that krax draws here. Terminal cells are the rain's cells;
//! krax only paints them: glyphs into cells, blended into what is beneath.

use compact_str::CompactString;
use kine::color::lerp_u8;
use kine::effects::rain::RAIN_GLYPHS;
pub use kine::effects::rain::Rain;

use super::color::Rgb;
use super::dissolve::Fx;
use super::grid::{Cell, Color, Grid, Style, attr};
use super::images;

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
    let shown: Vec<std::ops::Range<i32>> = (0..cols).map(|i| rain.visible_rows(i, rows)).collect();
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

    // The rain over it: each column's head, then its trail.
    for i in 0..cols {
        for drop in rain.trail_cells(i, rows, colors.len(), RAIN_GLYPHS.len()) {
            let (x, y) = (x0 + i as u16, y0 + drop.row as u16);
            let tone = colors[drop.color_idx];
            if drop.tint_alpha > 0.0 {
                tint(frame, x, y, tone, drop.tint_alpha, fx);
            }
            // A gap in the trail, so it reads as rain, not a bar.
            let Some(g) = drop.glyph else { continue };
            let Some((under, bg)) = background(frame, x, y, fx) else {
                continue;
            };
            // The head is much of the way to white; the trail is its colour.
            let glow = lerp_u8([255, 255, 255], tone, g.head_mix);
            let mut text = CompactString::const_new("");
            text.push(RAIN_GLYPHS[g.glyph_idx]);
            let style = Style {
                fg: rgb(lerp_u8(under, glow, g.alpha)),
                bg,
                ul: Color::Default,
                attrs: if g.is_head { attr::BOLD } else { 0 },
            };
            frame.set(
                x,
                y,
                Cell {
                    text,
                    width: 1,
                    style,
                    link: None,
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
    cell.style.fg = rgb(lerp_u8(fg, tone, amount));
    cell.style.bg = rgb(lerp_u8(bg, tone, amount));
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
            link: None,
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
            link: None,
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
            .filter(|c| {
                c.text
                    .chars()
                    .next()
                    .is_some_and(|ch| RAIN_GLYPHS.contains(&ch))
            })
            .count()
    }

    fn total_shown(r: &Rain) -> i32 {
        (0..30).map(|i| r.visible_rows(i, 12).len() as i32).sum()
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
            let open = rain(true, 0.5).visible_rows(i, 12);
            assert!(open.is_empty() || open.start == 0, "opening: {open:?}");
            let close = rain(false, 0.5).visible_rows(i, 12);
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
            (0..30).map(|i| r.visible_rows(i, 12).len()).collect();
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
            .filter(|c| {
                c.text
                    .chars()
                    .next()
                    .is_some_and(|ch| RAIN_GLYPHS.contains(&ch))
            })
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
