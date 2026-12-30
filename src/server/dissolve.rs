//! How floats come and go (`krax.animations`): `rain` (in `rain.rs`),
//! `dissolve` (buff's upward Matrix clear), `fade` (zoom + translucent alpha
//! fade), and every spatial `DeformEffect` transition from kine (`suction`,
//! `crt`, `origami`, `ember`, `vortex`).
//!
//! Every style shares one reversible clock (kine's `Timeline`): a frame is a
//! pure function of progress `t` (0 = the whole float, 1 = gone), so opening
//! plays the transition backwards via `t_out` (and `rain` uncovers from the
//! top down), and turning round half-way carries on from the same frame.
//!
//! All motion and deformation maths come from kine, shared across 0xin, forn,
//! buff and krax. krax only paints the result into terminal cells, keeping
//! wide characters whole and blending cleanly over whatever is beneath.

use std::time::Instant;

use compact_str::CompactString;
use kine::clock::ease_out_cubic;
pub use kine::clock::{Dir, Timeline};
use kine::color::{dist_sq_u8, ember_ramp, lerp_u8, rgbf32_to_u8};
use kine::effects::dissolve::{
    DISSOLVE_GLYPHS, DissolveCell, DissolveConfig, DissolveField, DissolveGlyph, FADE_GLYPHS,
    VISIBILITY_DIST_SQ,
};
use kine::effects::fade::{DEFAULT_MIN_ZOOM, FadeZoom};
use kine::effects::{DeformEffect, DeformField};
use kine::tui::{cell_uv, density_char};

use super::color::Rgb;
use super::grid::{Cell, Color, Grid, Style, attr};
use super::images;
use super::layout::Rect;
use super::rain::{self, Rain};
use crate::config::AnimStyle;
use crate::proto::HostColors;

/// Everything a frame needs besides the float itself.
pub struct Fx<'a> {
    /// The client's terminal colours, to blend with.
    pub host: &'a HostColors,
    /// The colours the rain falls in, one per column (the dissolve glows in
    /// the first). Never empty.
    pub colors: &'a [Rgb],
    /// Where pieces may be drawn, in frame coordinates (the session area).
    pub clip: Rect,
}

/// Draw `source` — the whole float, its top-left at (`x0`, `y0`) — into
/// `frame`, which already holds everything beneath it, as `anim` has it at
/// `now`.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    frame: &mut Grid,
    source: &Grid,
    x0: u16,
    y0: u16,
    anim: &Timeline,
    now: Instant,
    style: AnimStyle,
    fx: &Fx<'_>,
) {
    match style {
        AnimStyle::Rain => rain::apply(frame, source, x0, y0, &Rain::from_timeline(anim, now), fx),
        AnimStyle::Dissolve => apply(frame, source, x0, y0, anim.t_out(now), anim.seed, fx),
        AnimStyle::Fade => apply_fade(frame, source, x0, y0, anim.t_out(now), fx),
        other => {
            if let Some(effect) = DeformEffect::from_style(other, anim.seed32()) {
                apply_deform(frame, source, x0, y0, anim.t_out(now), &effect, other, fx);
            } else {
                rain::apply(frame, source, x0, y0, &Rain::from_timeline(anim, now), fx);
            }
        }
    }
}

/// One cell of the overlay, and how strongly it holds its place.
#[derive(Clone)]
struct Slot {
    cell: Cell,
    /// Pieces and cells still in place (2) win over trails (1).
    priority: u8,
}

/// The pieces of one frame, over the clip area.
struct Overlay {
    clip: Rect,
    slots: Vec<Option<Slot>>,
}

impl Overlay {
    fn new(clip: Rect) -> Self {
        Overlay {
            clip,
            slots: vec![None; clip.w as usize * clip.h as usize],
        }
    }

    fn index(&self, x: i32, y: i32) -> Option<usize> {
        let (cx, cy) = (x - self.clip.x as i32, y - self.clip.y as i32);
        (cx >= 0 && cy >= 0 && cx < self.clip.w as i32 && cy < self.clip.h as i32)
            .then(|| cy as usize * self.clip.w as usize + cx as usize)
    }

    /// Place a cell unless something that holds on harder is already there,
    /// keeping wide characters whole.
    fn place(&mut self, x: i32, y: i32, cell: Cell, priority: u8) {
        let Some(i) = self.index(x, y) else { return };
        let wide = cell.width == 2;
        let right = if wide {
            match self.index(x + 1, y) {
                Some(r) => Some(r),
                None => return,
            }
        } else {
            None
        };
        if self.slots[i]
            .as_ref()
            .is_some_and(|s| s.priority > priority)
        {
            return;
        }
        if x > self.clip.x as i32
            && let Some(l) = self.index(x - 1, y)
            && self.slots[l]
                .as_ref()
                .is_some_and(|s| s.cell.width == 2 && s.priority >= priority)
        {
            return;
        }
        if let Some(r) = right {
            if self.slots[r]
                .as_ref()
                .is_some_and(|s| s.priority > priority)
            {
                return;
            }
            self.slots[r] = None;
        }
        self.slots[i] = Some(Slot { cell, priority });
    }
}

/// Draw `source` — the whole float, its top-left at (`x0`, `y0`) — into
/// `frame` at progress `t`. `frame` must already hold everything beneath
/// the float: cells the float no longer covers show it, and pieces fade
/// toward its colours. At `t >= 1` nothing is drawn.
pub fn apply(frame: &mut Grid, source: &Grid, x0: u16, y0: u16, t: f32, seed: u64, fx: &Fx<'_>) {
    let t = t.clamp(0.0, 1.0);
    if t >= 1.0 || source.cols == 0 || source.rows == 0 || fx.clip.w == 0 || fx.clip.h == 0 {
        return;
    }
    let mut overlay = Overlay::new(fx.clip);
    let tint = fx.colors.first().copied().unwrap_or([0, 255, 102]);
    let head = lerp_u8(tint, [255, 255, 255], 0.45);
    // How high above the clip's top the float starts, for how far pieces
    // travel.
    let top = y0.saturating_sub(fx.clip.y);
    let field = DissolveField::new(
        source.cols,
        source.rows,
        top,
        seed,
        DissolveConfig::default(),
    );

    for row in 0..source.rows {
        for col in 0..source.cols {
            let Some(cell) = source.get(col, row) else {
                continue;
            };
            if cell.width == 0 {
                continue;
            }
            let (x, y) = ((x0 + col) as i32, (y0 + row) as i32);
            let piece = match field.eval_cell(col, row, cell.width, t, DISSOLVE_GLYPHS.len()) {
                // Still in place, exactly as the float shows it.
                DissolveCell::Unchanged => {
                    overlay.place(x, y, cell.clone(), 2);
                    continue;
                }
                DissolveCell::Gone => continue,
                DissolveCell::InFlight(piece) => piece,
            };
            // Blanks (and image cells) never take off.
            if is_blank(cell) {
                continue;
            }
            let cy = (y as f32 - piece.lift_rows).round() as i32;
            let (fg0, bg0) = cell_rgb(cell, fx.host);

            if let Some(under) = under_bg(frame, x, cy, fx.host) {
                let fg = lerp_u8(fg0, tint, piece.tint_mix);
                let fg = lerp_u8(fg, head, piece.flash_mix);
                let fg = lerp_u8(fg, under.0, piece.fg_fade);
                // Background badges dissolve a little faster than text.
                let badge = bg0
                    .map(|b| lerp_u8(b, under.0, piece.bg_fade))
                    .filter(|b| dist_sq_u8(*b, under.0) > VISIBILITY_DIST_SQ);
                if dist_sq_u8(fg, under.0) > VISIBILITY_DIST_SQ || badge.is_some() {
                    let (text, width) = match piece.glyph {
                        DissolveGlyph::Original => (cell.text.clone(), cell.width.max(1)),
                        DissolveGlyph::Matrix(i) => one(DISSOLVE_GLYPHS[i]),
                        DissolveGlyph::Evaporate(i) => one(FADE_GLYPHS[i]),
                    };
                    let mut attrs = cell.style.attrs & attr::ITALIC;
                    if cell.style.attrs & attr::BOLD != 0 && piece.keep_bold {
                        attrs |= attr::BOLD;
                    }
                    let style = Style {
                        fg: rgb(fg),
                        bg: badge.map(rgb).unwrap_or(under.1),
                        ul: Color::Default,
                        attrs,
                    };
                    overlay.place(
                        x,
                        cy,
                        Cell {
                            text,
                            width,
                            style,
                            link: None,
                        },
                        2,
                    );
                }
            }

            // A short wake of glyphs below the piece.
            if cell.text.trim().is_empty() {
                continue;
            }
            for trail in piece.trails {
                let ty = cy + trail.offset_rows as i32;
                let Some(under) = under_bg(frame, x, ty, fx.host) else {
                    continue;
                };
                let base = lerp_u8(tint, under.0, 0.35);
                let fg = lerp_u8(under.0, base, trail.decay);
                if dist_sq_u8(fg, under.0) <= VISIBILITY_DIST_SQ {
                    continue;
                }
                let ch = match trail.glyph {
                    DissolveGlyph::Matrix(i) => DISSOLVE_GLYPHS[i],
                    DissolveGlyph::Evaporate(i) => FADE_GLYPHS[i],
                    DissolveGlyph::Original => continue,
                };
                let style = Style {
                    fg: rgb(fg),
                    bg: under.1,
                    ul: Color::Default,
                    attrs: 0,
                };
                overlay.place(x, ty, char_cell(ch, style), 1);
            }
        }
    }

    overlay.commit(frame);
}

/// Draw `source` fading and gently scaling about its centre (`AnimStyle::Fade`)
/// at progress `t` (`0` = intact, `1` = gone).
pub fn apply_fade(frame: &mut Grid, source: &Grid, x0: u16, y0: u16, t: f32, fx: &Fx<'_>) {
    if !t.is_finite() {
        return;
    }
    let t = t.clamp(0.0, 1.0);
    if t >= 1.0 || source.cols == 0 || source.rows == 0 || fx.clip.w == 0 || fx.clip.h == 0 {
        return;
    }
    let mut overlay = Overlay::new(fx.clip);
    if t <= 0.0001 {
        place_intact(&mut overlay, source, x0, y0);
        overlay.commit(frame);
        return;
    }

    let fz = FadeZoom::close(ease_out_cubic(f64::from(t)), DEFAULT_MIN_ZOOM);
    if fz.alpha <= 0.02 {
        return;
    }
    let alpha = fz.alpha.clamp(0.0, 1.0);
    let zoom = fz.zoom as f32;
    let default_bg = fx.host.resolve(Color::Default, true);

    for row in 0..source.rows {
        for col in 0..source.cols {
            let Some(cell) = source.get(col, row) else {
                continue;
            };
            if cell.width == 0 || images::parse_placeholder(&cell.text).is_some() {
                continue;
            }
            let (u, v) = cell_uv(col, row, source.cols, source.rows);
            let zu = 0.5 + (u - 0.5) * zoom;
            let zv = 0.5 + (v - 0.5) * zoom;
            let Some((ox, oy)) = uv_to_frame(x0, y0, source.cols, source.rows, zu, zv) else {
                continue;
            };
            let Some(under) = under_bg(frame, ox, oy, fx.host) else {
                continue;
            };

            if is_blank(cell) {
                if let Some(dimmed) = dim_beneath(frame, ox, oy, default_bg, alpha, fx.host) {
                    overlay.place(ox, oy, dimmed, 1);
                }
                continue;
            }

            let (fg0, bg0) = cell_rgb(cell, fx.host);
            let fg = lerp_u8(under.0, fg0, alpha);
            let badge = bg0
                .map(|b| lerp_u8(under.0, b, alpha))
                .filter(|b| dist_sq_u8(*b, under.0) > VISIBILITY_DIST_SQ);
            if dist_sq_u8(fg, under.0) <= VISIBILITY_DIST_SQ && badge.is_none() {
                continue;
            }
            let (text, width) = fit_cell_text(cell, ox, fx.clip);
            let mut attrs = cell.style.attrs & attr::ITALIC;
            if cell.style.attrs & attr::BOLD != 0 && alpha > 0.5 {
                attrs |= attr::BOLD;
            }
            let style = Style {
                fg: rgb(fg),
                bg: badge.map(rgb).unwrap_or(under.1),
                ul: Color::Default,
                attrs,
            };
            overlay.place(
                ox,
                oy,
                Cell {
                    text,
                    width,
                    style,
                    link: None,
                },
                2,
            );
        }
    }

    overlay.commit(frame);
}

/// Draw `source` under a kine [`DeformEffect`] (`suction`, `crt`, `origami`,
/// `ember`, `vortex`) at progress `t` (`0` = intact, `1` = gone).
#[allow(clippy::too_many_arguments)]
pub fn apply_deform(
    frame: &mut Grid,
    source: &Grid,
    x0: u16,
    y0: u16,
    t: f32,
    field: &DeformEffect,
    style: AnimStyle,
    fx: &Fx<'_>,
) {
    if !t.is_finite() {
        return;
    }
    let t = t.clamp(0.0, 1.0);
    if t >= 1.0 || source.cols == 0 || source.rows == 0 || fx.clip.w == 0 || fx.clip.h == 0 {
        return;
    }
    let mut overlay = Overlay::new(fx.clip);
    if t <= 0.0001 {
        place_intact(&mut overlay, source, x0, y0);
        overlay.commit(frame);
        return;
    }

    let tint = fx.colors.first().copied().unwrap_or([0, 255, 102]);
    let glow_base = lerp_u8(tint, [255, 255, 255], 0.5);
    let default_bg = fx.host.resolve(Color::Default, true);
    let use_ember = style == AnimStyle::Ember;
    let is_crt = style == AnimStyle::Crt;

    for row in 0..source.rows {
        for col in 0..source.cols {
            let Some(cell) = source.get(col, row) else {
                continue;
            };
            if cell.width == 0 || images::parse_placeholder(&cell.text).is_some() {
                continue;
            }
            let (u, v) = cell_uv(col, row, source.cols, source.rows);
            let s = field.sample(u, v, t);
            if s.alpha <= 0.02 {
                continue;
            }
            let Some((ox, oy)) = uv_to_frame(x0, y0, source.cols, source.rows, s.u, s.v) else {
                continue;
            };
            let Some(under) = under_bg(frame, ox, oy, fx.host) else {
                continue;
            };

            let alpha = s.alpha.clamp(0.0, 1.0);
            let shade = s.shade.clamp(0.0, 1.0);
            let heat = s.heat.clamp(0.0, 1.0);
            let glow_rgb = |h: f32| {
                if use_ember {
                    rgbf32_to_u8(ember_ramp(h))
                } else {
                    glow_base
                }
            };

            if is_blank(cell) {
                if use_ember {
                    if heat > 0.15 {
                        let fg = lerp_u8(
                            under.0,
                            glow_rgb(heat),
                            (heat * alpha.max(0.35)).clamp(0.0, 1.0),
                        );
                        if dist_sq_u8(fg, under.0) > VISIBILITY_DIST_SQ {
                            let st = Style {
                                fg: rgb(fg),
                                bg: under.1,
                                ul: Color::Default,
                                attrs: 0,
                            };
                            overlay.place(ox, oy, char_cell(density_char(heat), st), 1);
                        }
                    } else if alpha >= 0.99 {
                        overlay.place(ox, oy, Cell::blank(Style::default()), 1);
                    }
                } else if is_crt && heat > 0.25 {
                    let fg = lerp_u8(under.0, glow_rgb(heat), (heat * alpha).clamp(0.0, 1.0));
                    if dist_sq_u8(fg, under.0) > VISIBILITY_DIST_SQ {
                        let st = Style {
                            fg: rgb(fg),
                            bg: under.1,
                            ul: Color::Default,
                            attrs: attr::BOLD,
                        };
                        overlay.place(ox, oy, char_cell('─', st), 1);
                    }
                } else if alpha > 0.2 {
                    let shaded = lerp_u8([0, 0, 0], default_bg, shade);
                    let bg_rgb = lerp_u8(under.0, shaded, alpha);
                    if dist_sq_u8(bg_rgb, under.0) > VISIBILITY_DIST_SQ {
                        overlay.place(
                            ox,
                            oy,
                            Cell::blank(Style::default().with_bg(rgb(bg_rgb))),
                            1,
                        );
                    } else if alpha > 0.5 {
                        overlay.place(ox, oy, Cell::blank(Style::default()), 1);
                    }
                }
                continue;
            }

            let (fg0, bg0) = cell_rgb(cell, fx.host);
            let mut fg = lerp_u8([0, 0, 0], fg0, shade);
            if heat > 0.01 {
                fg = lerp_u8(fg, glow_rgb(heat), heat);
            }
            fg = lerp_u8(under.0, fg, alpha);

            let badge = bg0
                .map(|b| lerp_u8(under.0, lerp_u8([0, 0, 0], b, shade), alpha))
                .filter(|b| dist_sq_u8(*b, under.0) > VISIBILITY_DIST_SQ);

            if dist_sq_u8(fg, under.0) <= VISIBILITY_DIST_SQ && badge.is_none() {
                continue;
            }

            let (text, width) = if alpha < 0.35 && !cell.text.trim().is_empty() {
                let idx = (((1.0 - alpha / 0.35) * FADE_GLYPHS.len() as f32).floor() as usize)
                    .min(FADE_GLYPHS.len() - 1);
                one(FADE_GLYPHS[idx])
            } else {
                fit_cell_text(cell, ox, fx.clip)
            };
            let mut attrs = cell.style.attrs & attr::ITALIC;
            if cell.style.attrs & attr::BOLD != 0 && alpha > 0.5 {
                attrs |= attr::BOLD;
            }
            let style = Style {
                fg: rgb(fg),
                bg: badge.map(rgb).unwrap_or(under.1),
                ul: Color::Default,
                attrs,
            };
            overlay.place(
                ox,
                oy,
                Cell {
                    text,
                    width,
                    style,
                    link: None,
                },
                2,
            );
        }
    }

    overlay.commit(frame);
}

impl Overlay {
    fn commit(self, frame: &mut Grid) {
        for (i, slot) in self.slots.into_iter().enumerate() {
            if let Some(slot) = slot {
                let x = self.clip.x + (i % self.clip.w as usize) as u16;
                let y = self.clip.y + (i / self.clip.w as usize) as u16;
                frame.set(x, y, slot.cell);
            }
        }
    }
}

fn place_intact(overlay: &mut Overlay, source: &Grid, x0: u16, y0: u16) {
    for row in 0..source.rows {
        for col in 0..source.cols {
            let Some(cell) = source.get(col, row) else {
                continue;
            };
            if cell.width == 0 {
                continue;
            }
            overlay.place((x0 + col) as i32, (y0 + row) as i32, cell.clone(), 2);
        }
    }
}

/// Map float-local normalized `(u, v)` to frame coordinates `(x, y)`.
fn uv_to_frame(x0: u16, y0: u16, cols: u16, rows: u16, u: f32, v: f32) -> Option<(i32, i32)> {
    if !u.is_finite() || !v.is_finite() || cols == 0 || rows == 0 {
        return None;
    }
    let col = (u * f32::from(cols) - 0.5).round() as i32;
    let row = (v * f32::from(rows) - 0.5).round() as i32;
    Some((i32::from(x0) + col, i32::from(y0) + row))
}

/// Keep a cell's glyph, degrading a wide character that lands on the clip's
/// right edge into a single-width dot so wide characters stay whole.
fn fit_cell_text(cell: &Cell, x: i32, clip: Rect) -> (CompactString, u8) {
    let right_edge = i32::from(clip.x) + i32::from(clip.w) - 1;
    if cell.width == 2 && x >= right_edge {
        one('·')
    } else {
        (cell.text.clone(), cell.width.max(1))
    }
}

/// Blend whatever sits beneath a blank interior cell of a fading float toward
/// `float_bg` by `alpha`, so the float turns smoothly translucent.
fn dim_beneath(
    frame: &Grid,
    x: i32,
    y: i32,
    float_bg: Rgb,
    alpha: f32,
    host: &HostColors,
) -> Option<Cell> {
    if x < 0 || y < 0 {
        return None;
    }
    let under = frame.get(x as u16, y as u16)?;
    if under.width == 0 || images::parse_placeholder(&under.text).is_some() {
        return None;
    }
    if alpha >= 0.98 {
        return Some(Cell::blank(Style::default()));
    }
    let (ufg, ubg) = cell_rgb(under, host);
    let fg = lerp_u8(ufg, float_bg, alpha);
    let bg = ubg
        .map(|b| lerp_u8(b, float_bg, alpha))
        .filter(|b| dist_sq_u8(*b, float_bg) > VISIBILITY_DIST_SQ)
        .map(rgb)
        .unwrap_or(Color::Default);
    let style = Style {
        fg: rgb(fg),
        bg,
        ul: Color::Default,
        attrs: under.style.attrs & (attr::BOLD | attr::ITALIC),
    };
    Some(Cell {
        text: under.text.clone(),
        width: under.width,
        style,
        link: None,
    })
}

/// A cell that shows nothing of its own: a space on the default background,
/// or a piece of an image (which would not survive being moved).
fn is_blank(cell: &Cell) -> bool {
    if images::parse_placeholder(&cell.text).is_some() {
        return true;
    }
    cell.text.trim().is_empty()
        && cell.style.bg == Color::Default
        && cell.style.attrs & attr::INVERSE == 0
}

/// A cell's foreground and (non-default) background in RGB, inverse video
/// applied.
fn cell_rgb(cell: &Cell, host: &HostColors) -> (Rgb, Option<Rgb>) {
    let st = cell.style;
    if st.attrs & attr::INVERSE != 0 {
        (host.resolve(st.bg, true), Some(host.resolve(st.fg, false)))
    } else {
        let bg = (st.bg != Color::Default).then(|| host.resolve(st.bg, true));
        (host.resolve(st.fg, false), bg)
    }
}

/// The background showing at (`x`, `y`) beneath the float, in RGB and as the
/// colour to keep drawing there; `None` outside the frame.
fn under_bg(frame: &Grid, x: i32, y: i32, host: &HostColors) -> Option<(Rgb, Color)> {
    if x < 0 || y < 0 {
        return None;
    }
    let cell = frame.get(x as u16, y as u16)?;
    let st = cell.style;
    if st.attrs & attr::INVERSE != 0 {
        let c = host.resolve(st.fg, false);
        Some((c, rgb(c)))
    } else {
        Some((host.resolve(st.bg, true), st.bg))
    }
}

fn one(c: char) -> (CompactString, u8) {
    let mut s = CompactString::const_new("");
    s.push(c);
    (s, 1)
}

fn char_cell(c: char, style: Style) -> Cell {
    Cell {
        text: one(c).0,
        width: 1,
        style,
        link: None,
    }
}

fn rgb(c: Rgb) -> Color {
    Color::Rgb(c[0], c[1], c[2])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A float-ish source: a border, text, a coloured badge and a wide char.
    fn source() -> Grid {
        let mut g = Grid::new(12, 5);
        let border = Style::fg(Color::Idx(4));
        for x in 0..12 {
            g.put_str(x, 0, "─", border, 12);
            g.put_str(x, 4, "─", border, 12);
        }
        g.put_str(1, 1, "hello", Style::fg(Color::Rgb(200, 200, 200)), 11);
        g.put_str(
            1,
            2,
            " ok ",
            Style::fg(Color::Idx(0)).with_bg(Color::Idx(2)),
            11,
        );
        g.put_str(1, 3, "漢x", Style::default(), 11);
        g
    }

    /// What is beneath: a full screen of dots.
    fn beneath() -> Grid {
        let mut g = Grid::new(20, 10);
        let dot = Cell {
            text: CompactString::const_new("."),
            width: 1,
            style: Style::fg(Color::Idx(8)),
            link: None,
        };
        g.fill(0, 0, 20, 10, &dot);
        g
    }

    const GREEN: [Rgb; 1] = [[0, 255, 102]];

    fn fx(host: &HostColors) -> Fx<'_> {
        Fx {
            host,
            colors: &GREEN,
            clip: Rect::new(0, 1, 20, 8),
        }
    }

    fn drawn(src: &Grid, t: f32) -> Grid {
        let host = HostColors::default();
        let mut frame = beneath();
        apply(&mut frame, src, 4, 3, t, 7, &fx(&host));
        frame
    }

    #[test]
    fn whole_at_zero_and_gone_at_one() {
        let src = source();
        let f0 = drawn(&src, 0.0);
        for row in 0..src.rows {
            for col in 0..src.cols {
                assert_eq!(f0.get(4 + col, 3 + row), src.get(col, row), "({col},{row})");
            }
        }
        assert_eq!(drawn(&src, 1.0), beneath());
    }

    #[test]
    fn mid_way_some_pieces_are_in_the_air() {
        let src = source();
        let mid = drawn(&src, 0.5);
        assert_ne!(mid, beneath());
        assert_ne!(mid, drawn(&src, 0.0));
        let glyphs = |g: &Grid| {
            g.cells
                .iter()
                .filter(|c| {
                    c.text.chars().next().is_some_and(|ch| {
                        DISSOLVE_GLYPHS.contains(&ch) || FADE_GLYPHS.contains(&ch)
                    })
                })
                .count()
        };
        let in_flight: usize = (1..20).map(|i| glyphs(&drawn(&src, i as f32 / 20.0))).sum();
        assert!(in_flight > 0, "pieces shimmer while they lift");
    }

    #[test]
    fn nothing_lands_outside_the_clip_and_wide_glyphs_stay_whole() {
        let src = source();
        let below = beneath();
        for i in 0..=40 {
            let f = drawn(&src, i as f32 / 40.0);
            for x in 0..20 {
                for y in [0u16, 9] {
                    assert_eq!(f.get(x, y), below.get(x, y), "t={i}/40 at ({x},{y})");
                }
            }
            for y in 0..10 {
                for x in 0..20u16 {
                    let c = f.get(x, y).unwrap();
                    if c.width == 2 {
                        assert!(x + 1 < 20);
                        assert_eq!(f.get(x + 1, y).unwrap().width, 0);
                    }
                }
            }
        }
    }

    #[test]
    fn blank_cells_never_take_off() {
        // Only blanks: once each has started, what is beneath shows through,
        // and nothing ever lands anywhere else.
        let src = Grid::new(6, 3);
        let below = beneath();
        for i in 1..=20 {
            let f = drawn(&src, i as f32 / 20.0);
            for y in 0..10 {
                for x in 0..20 {
                    let inside = (4..10).contains(&x) && (3..6).contains(&y);
                    if !inside {
                        assert_eq!(f.get(x, y), below.get(x, y));
                    } else {
                        let c = f.get(x, y).unwrap();
                        assert!(c == below.get(x, y).unwrap() || c == &Cell::default());
                    }
                }
            }
        }
    }

    #[test]
    fn the_schedule_does_not_depend_on_what_the_float_shows() {
        // Change one cell, even from blank to text: every other cell still
        // lifts off at the same moment.
        let a = source();
        let mut b = source();
        b.put_str(9, 1, "Z", Style::default(), 12);
        let in_place = |src: &Grid, t: f32| -> Vec<bool> {
            let f = drawn(src, t);
            let mut v = Vec::new();
            for row in 0..5 {
                for col in 0..12 {
                    v.push(f.get(4 + col, 3 + row) == src.get(col, row));
                }
            }
            v
        };
        for t in [0.05, 0.15, 0.25, 0.35] {
            let (pa, pb) = (in_place(&a, t), in_place(&b, t));
            for (i, (x, y)) in pa.iter().zip(pb.iter()).enumerate() {
                let (col, row) = ((i % 12) as u16, (i / 12) as u16);
                // Its own column is where its piece and trail fly.
                if col != 9 {
                    assert_eq!(x, y, "t={t} cell ({col},{row})");
                }
            }
        }
    }

    #[test]
    fn all_kine_transition_styles_render_endpoints_midway_clip_and_wide_chars() {
        use std::time::Duration;

        let src = source();
        let below = beneath();
        let host = HostColors::default();
        let params = fx(&host);
        let t0 = Instant::now();

        let expected_intact = {
            let mut g = below.clone();
            for row in 0..src.rows {
                for col in 0..src.cols {
                    let c = src.get(col, row).unwrap();
                    if c.width != 0 {
                        g.set(4 + col, 3 + row, c.clone());
                    }
                }
            }
            g
        };

        for style in AnimStyle::TRANSITIONS {
            // Closing: intact at start, active mid-way, clean beneath at end.
            let out = Timeline {
                dir: Dir::Out,
                start: t0,
                ms: 400,
                seed: 42,
            };
            let mut f0 = below.clone();
            draw(&mut f0, &src, 4, 3, &out, t0, style, &params);
            assert_eq!(f0, expected_intact, "{style:?} close start");

            let mut f_end = below.clone();
            draw(
                &mut f_end,
                &src,
                4,
                3,
                &out,
                t0 + Duration::from_millis(400),
                style,
                &params,
            );
            assert_eq!(f_end, below, "{style:?} close end");

            // Opening: clean beneath at start, intact at end.
            let open = Timeline {
                dir: Dir::In,
                start: t0,
                ms: 400,
                seed: 42,
            };
            let mut o0 = below.clone();
            draw(&mut o0, &src, 4, 3, &open, t0, style, &params);
            assert_eq!(o0, below, "{style:?} open start");

            let mut o_end = below.clone();
            draw(
                &mut o_end,
                &src,
                4,
                3,
                &open,
                t0 + Duration::from_millis(400),
                style,
                &params,
            );
            assert_eq!(o_end, expected_intact, "{style:?} open end");

            // Sweep intermediate frames: stays inside clip, wide chars stay paired,
            // and at least one mid-frame differs from both endpoints.
            let mut saw_mid = false;
            for step in 1..20 {
                let now = t0 + Duration::from_millis(step * 20);
                let mut f = below.clone();
                draw(&mut f, &src, 4, 3, &out, now, style, &params);
                if f != below && f != expected_intact {
                    saw_mid = true;
                }
                for x in 0..20 {
                    for y in [0u16, 9] {
                        assert_eq!(
                            f.get(x, y),
                            below.get(x, y),
                            "{style:?} step={step} leaked outside clip at ({x},{y})"
                        );
                    }
                }
                for y in 0..10 {
                    for x in 0..20u16 {
                        let c = f.get(x, y).unwrap();
                        if c.width == 2 {
                            assert!(x + 1 < 20, "{style:?} wide char on right edge");
                            assert_eq!(
                                f.get(x + 1, y).unwrap().width,
                                0,
                                "{style:?} broken wide char at ({x},{y})"
                            );
                        }
                    }
                }
            }
            assert!(saw_mid, "{style:?} produced no intermediate frames");
        }

        // NaN progress is a clean no-op for fade and deform renderers.
        let mut f_nan = below.clone();
        apply_fade(&mut f_nan, &src, 4, 3, f32::NAN, &params);
        assert_eq!(f_nan, below);
        let ember = DeformEffect::from_style(AnimStyle::Ember, 7).unwrap();
        apply_deform(
            &mut f_nan,
            &src,
            4,
            3,
            f32::NAN,
            &ember,
            AnimStyle::Ember,
            &params,
        );
        assert_eq!(f_nan, below);
    }
}
