//! How floats come and go (`krax.animations`), and the `dissolve` style.
//!
//! Two styles share one clock (`Anim`): `rain` (the default, in `rain.rs`),
//! where Matrix rain falls down the float uncovering or wiping it, and
//! `dissolve`, where the float breaks into pieces that lift off, shimmer
//! into Matrix glyphs, fade and leave short trails — and opening plays the
//! same thing backwards, so the pieces fall into place.
//!
//! The dissolve is krax's own port of buff's upward Matrix clear: every cell
//! lifts off at a moment set by its column (smoothed with its neighbours, so
//! columns peel away in ribbons) and its row, accelerates upward, and fades
//! toward the background of whatever it is passing over. A frame is a pure
//! function of progress `t` (0 = the whole float, 1 = gone), so opening is
//! simply `1 − t`, and turning round half-way carries on from the same frame.
//!
//! Each cell's timing comes from a hash of the seed and its position, not
//! from what it holds, so a float whose program is still drawing while it
//! opens keeps the same choreography.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use compact_str::CompactString;

use super::color::{self, Rgb};
use super::grid::{Cell, Color, Grid, Style, attr};
use super::images;
use super::layout::Rect;
use super::rain::{self, Rain};
use crate::config::AnimStyle;
use crate::proto::HostColors;

/// What a piece shimmers into while it is in the air.
const GLYPHS: [char; 41] = [
    'ｱ', 'ｲ', 'ｳ', 'ｴ', 'ｵ', 'ｶ', 'ｷ', 'ｸ', 'ｹ', 'ｺ', 'ｻ', 'ｼ', 'ｽ', 'ｾ', 'ｿ', 'ﾀ', 'ﾁ', 'ﾂ', 'ﾃ',
    'ﾄ', 'ﾅ', 'ﾆ', 'ﾇ', 'ﾈ', 'ﾉ', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'B', 'C',
    'D', 'E', 'F',
];
/// The last stage of a piece before it is gone.
const FADE: [char; 4] = ['▓', '▒', '░', '·'];
/// Rows of trail below a lifting piece.
const TRAIL_LENGTH: u8 = 3;
/// How far a piece's colour moves toward the tint.
const TINT_STRENGTH: f32 = 0.72;
/// Colours closer than this (squared) count as the same.
const SAME: u32 = 18;

/// Which way an animation runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    /// Opening: the pieces fall into place.
    In,
    /// Hiding or closing: the float breaks apart.
    Out,
}

/// A float's animation: which way, since when, for how long, and which run
/// (each falls a little differently).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anim {
    pub dir: Dir,
    pub start: Instant,
    pub ms: u32,
    pub seed: u64,
}

/// A new seed for every run, so no two fall alike.
fn next_seed() -> u64 {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let n = RUNS.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    mix64(n.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ nanos)
}

impl Anim {
    /// Start one that runs `dir`. If `prev` was still running the other way,
    /// carry on from the frame it was showing (in the same run) instead of
    /// starting over.
    pub fn begin(dir: Dir, ms: u32, prev: Option<Anim>, now: Instant) -> Anim {
        let ms = ms.max(1);
        let mut start = now;
        let mut seed = None;
        if let Some(p) = prev.filter(|p| !p.done(now)) {
            seed = Some(p.seed);
            // The frame drawn is `t = p` going out and `1 − p` coming in, so
            // the same frame the other way is at progress `1 − p` either way.
            let p_new = if p.dir == dir {
                p.progress(now)
            } else {
                1.0 - p.progress(now)
            };
            start = now
                .checked_sub(std::time::Duration::from_secs_f32(
                    p_new.clamp(0.0, 1.0) * ms as f32 / 1000.0,
                ))
                .unwrap_or(now);
        }
        Anim {
            dir,
            start,
            ms,
            seed: seed.unwrap_or_else(next_seed),
        }
    }

    /// How far along it is, 0..=1.
    pub fn progress(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.start).as_secs_f32() * 1000.0;
        (elapsed / self.ms.max(1) as f32).clamp(0.0, 1.0)
    }

    pub fn done(&self, now: Instant) -> bool {
        self.progress(now) >= 1.0
    }

    /// The dissolve's `t` for this moment: 0 = whole, 1 = gone.
    pub fn t(&self, now: Instant) -> f32 {
        match self.dir {
            Dir::Out => self.progress(now),
            Dir::In => 1.0 - self.progress(now),
        }
    }

    /// The rain at this moment, on the curves 0xin and hexe use: quick then
    /// settling as it opens, slow-quick-slow as it closes.
    pub fn rain(&self, now: Instant) -> Rain {
        let p = self.progress(now);
        let showing = self.dir == Dir::In;
        let eased = if showing {
            1.0 - (1.0 - p) * (1.0 - p)
        } else if p < 0.5 {
            2.0 * p * p
        } else {
            1.0 - (-2.0 * p + 2.0).powi(2) / 2.0
        };
        let elapsed = now.saturating_duration_since(self.start).as_millis();
        Rain {
            showing,
            p: eased,
            seed: (self.seed ^ (self.seed >> 32)) as u32,
            elapsed_ms: elapsed.min(u32::MAX as u128) as u32,
        }
    }
}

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
    anim: &Anim,
    now: Instant,
    style: AnimStyle,
    fx: &Fx<'_>,
) {
    match style {
        AnimStyle::Rain => rain::apply(frame, source, x0, y0, &anim.rain(now), fx),
        AnimStyle::Dissolve => apply(frame, source, x0, y0, anim.t(now), anim.seed, fx),
    }
}

/// When and how one cell moves.
struct Schedule {
    start: f32,
    life: f32,
    travel: f32,
    seed: u64,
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
    let tick = (t * 18.0) as u64;
    let tint = fx.colors.first().copied().unwrap_or([0, 255, 102]);
    let head = color::lerp(tint, [255, 255, 255], 0.45);

    // Column ribbons: each column's own delay, blended with its neighbours'.
    let cols = source.cols as usize;
    let raw: Vec<f32> = (0..cols).map(|c| unit(seed, c as u64, 0, 1)).collect();
    let speed: Vec<f32> = (0..cols)
        .map(|c| 0.85 + unit(seed, c as u64, 0, 2) * 0.60)
        .collect();
    let delay: Vec<f32> = (0..cols)
        .map(|c| {
            let l = raw[c.saturating_sub(1)];
            let r = raw[(c + 1).min(cols - 1)];
            (raw[c] * 0.65 + (l + r) * 0.175) * 0.28
        })
        .collect();
    let rows_f = source.rows.max(1) as f32;
    // How high above the clip's top a piece starts, for how far it travels.
    let top = y0.saturating_sub(fx.clip.y) as f32;

    for row in 0..source.rows {
        for col in 0..source.cols {
            let Some(cell) = source.get(col, row) else {
                continue;
            };
            if cell.width == 0 {
                continue;
            }
            let (x, y) = ((x0 + col) as i32, (y0 + row) as i32);
            let s = schedule(seed, col, row, rows_f, top, &delay, &speed);
            if t <= 0.0001 || t <= s.start {
                // Still in place, exactly as the float shows it.
                overlay.place(x, y, cell.clone(), 2);
                continue;
            }
            let p = ((t - s.start) / s.life).clamp(0.0, 1.0);
            if p >= 1.0 || is_blank(cell) {
                // Gone — and blanks (and image cells) never take off.
                continue;
            }
            let lift = p.powf(1.85) * s.travel;
            let cy = (y as f32 - lift).round() as i32;
            let (fg0, bg0) = cell_rgb(cell, fx.host);

            if let Some(under) = under_bg(frame, x, cy, fx.host) {
                let mut fg = color::lerp(fg0, tint, (p * 2.4).min(1.0) * TINT_STRENGTH);
                if p < 0.18 {
                    let flash = (1.0 - p / 0.18) * 0.45 * TINT_STRENGTH;
                    fg = color::lerp(fg, head, flash);
                }
                let fade = ((p - 0.10) / 0.90).clamp(0.0, 1.0);
                fg = color::lerp(fg, under.0, 1.0 - (1.0 - fade).powi(2));
                // Background badges dissolve a little faster than text.
                let badge = bg0
                    .map(|b| color::lerp(b, under.0, (p * 1.35).clamp(0.0, 1.0)))
                    .filter(|b| color::dist_sq(*b, under.0) > SAME);
                if color::dist_sq(fg, under.0) > SAME || badge.is_some() {
                    let (text, width) = glyph(cell, s.seed, p, tick);
                    let mut attrs = cell.style.attrs & attr::ITALIC;
                    if cell.style.attrs & attr::BOLD != 0 && p < 0.35 {
                        attrs |= attr::BOLD;
                    }
                    let style = Style {
                        fg: rgb(fg),
                        bg: badge.map(rgb).unwrap_or(under.1),
                        ul: Color::Default,
                        attrs,
                    };
                    overlay.place(x, cy, Cell { text, width, style }, 2);
                }
            }

            // A short wake of glyphs below the piece.
            if lift >= 0.65 && cell.text.trim() != "" {
                let trail_tint = tint;
                for k in 1..=(lift.floor() as u8).min(TRAIL_LENGTH) {
                    let ty = cy + k as i32;
                    if ty > y {
                        continue;
                    }
                    let decay = (1.0 - p) * (0.62 / (k as f32 + 0.35));
                    if decay <= 0.05 {
                        continue;
                    }
                    let Some(under) = under_bg(frame, x, ty, fx.host) else {
                        continue;
                    };
                    let base = color::lerp(trail_tint, under.0, 0.35);
                    let fg = color::lerp(under.0, base, decay);
                    if color::dist_sq(fg, under.0) <= SAME {
                        continue;
                    }
                    let ch = trail_char(s.seed, ty as u64, k, tick);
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
    }

    for (i, slot) in overlay.slots.into_iter().enumerate() {
        if let Some(slot) = slot {
            let x = fx.clip.x + (i % fx.clip.w as usize) as u16;
            let y = fx.clip.y + (i / fx.clip.w as usize) as u16;
            frame.set(x, y, slot.cell);
        }
    }
}

fn schedule(
    seed: u64,
    col: u16,
    row: u16,
    rows: f32,
    top: f32,
    delay: &[f32],
    speed: &[f32],
) -> Schedule {
    let (c, r) = (col as u64, row as u64);
    let jitter = unit(seed, c, r, 3) * 0.08;
    // Upper rows catch the pull a little earlier, peeling top to bottom.
    let start = (delay[col as usize] + (row as f32 / rows) * 0.14 + jitter).clamp(0.0, 0.44);
    let remaining = (0.98 - start).max(0.32);
    let life = (remaining * (0.78 + unit(seed, c, r, 4) * 0.22)).min(remaining);
    let travel = ((top + row as f32 + 5.0) * 0.70).max(8.0) * speed[col as usize];
    Schedule {
        start,
        life,
        travel,
        seed: mix64(seed ^ (c << 32) ^ (r << 8) ^ 5),
    }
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

/// What a piece shows `p` of the way through its flight.
fn glyph(cell: &Cell, seed: u64, p: f32, tick: u64) -> (CompactString, u8) {
    let h = mix64(seed ^ tick.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    if p > 0.74 {
        let i = (((p - 0.74) / 0.26) * FADE.len() as f32).floor() as usize;
        return one(FADE[i.min(FADE.len() - 1)]);
    }
    // Wide characters break into single-width glyphs once they are up.
    if cell.width == 2 && p > 0.22 {
        return one(GLYPHS[h as usize % GLYPHS.len()]);
    }
    let chance = ((p - 0.08) * 1.15).clamp(0.0, 0.85);
    let roll = ((h >> 16) & 0xffff) as f32 / 65535.0;
    if roll < chance {
        one(GLYPHS[h as usize % GLYPHS.len()])
    } else {
        (cell.text.clone(), cell.width.max(1))
    }
}

fn trail_char(seed: u64, row: u64, k: u8, tick: u64) -> char {
    let h = mix64(seed ^ row.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ (tick >> 1));
    if k >= TRAIL_LENGTH || h & 3 == 0 {
        FADE[(k as usize + 1).min(FADE.len() - 1)]
    } else {
        GLYPHS[h as usize % GLYPHS.len()]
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
    }
}

fn rgb(c: Rgb) -> Color {
    Color::Rgb(c[0], c[1], c[2])
}

/// A number in 0..1 from the seed and a position.
fn unit(seed: u64, a: u64, b: u64, salt: u64) -> f32 {
    let h = mix64(seed ^ mix64((a << 32) ^ (b << 4) ^ salt));
    (h >> 40) as f32 / (1u64 << 24) as f32
}

fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
                    c.text
                        .chars()
                        .next()
                        .is_some_and(|ch| GLYPHS.contains(&ch) || FADE.contains(&ch))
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
    fn turning_round_carries_on_from_the_same_frame() {
        let t0 = Instant::now();
        let out = Anim {
            dir: Dir::Out,
            start: t0,
            ms: 400,
            seed: 42,
        };
        let now = t0 + Duration::from_millis(100);
        let back = Anim::begin(Dir::In, 400, Some(out), now);
        assert!((back.t(now) - out.t(now)).abs() < 0.01);
        assert_eq!(back.seed, 42, "the same run turns round");
        let quicker = Anim::begin(Dir::In, 200, Some(out), now);
        assert!((quicker.t(now) - out.t(now)).abs() < 0.01);
        // A finished one starts from scratch.
        let late = t0 + Duration::from_millis(500);
        let fresh = Anim::begin(Dir::In, 400, Some(out), late);
        assert_eq!(fresh.t(late), 1.0);
        assert_ne!(fresh.seed, 42, "a new run falls differently");
        assert_ne!(fresh.seed, Anim::begin(Dir::In, 400, None, late).seed);
        assert!(fresh.done(late + Duration::from_millis(400)));
    }
}
