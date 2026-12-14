//! Turning cell colours into RGB, for effects that blend them (the float
//! dissolve). Palette entries and the default colours come from the outer
//! terminal when it answered OSC 10/11/4 at attach, else from fallbacks.

use super::grid::Color;
use crate::proto::HostColors;

pub type Rgb = [u8; 3];

/// Used when the terminal would not say.
pub const FALLBACK_FG: Rgb = [0xdc, 0xdf, 0xe4];
pub const FALLBACK_BG: Rgb = [0x12, 0x12, 0x18];

/// The xterm defaults for palette entries 0–15.
const BASE16: [Rgb; 16] = [
    [0x00, 0x00, 0x00],
    [0xcd, 0x00, 0x00],
    [0x00, 0xcd, 0x00],
    [0xcd, 0xcd, 0x00],
    [0x00, 0x00, 0xee],
    [0xcd, 0x00, 0xcd],
    [0x00, 0xcd, 0xcd],
    [0xe5, 0xe5, 0xe5],
    [0x7f, 0x7f, 0x7f],
    [0xff, 0x00, 0x00],
    [0x00, 0xff, 0x00],
    [0xff, 0xff, 0x00],
    [0x5c, 0x5c, 0xff],
    [0xff, 0x00, 0xff],
    [0x00, 0xff, 0xff],
    [0xff, 0xff, 0xff],
];

impl HostColors {
    pub fn fg(&self) -> Rgb {
        self.fg.unwrap_or(FALLBACK_FG)
    }

    pub fn bg(&self) -> Rgb {
        self.bg.unwrap_or(FALLBACK_BG)
    }

    /// Palette entry `i` as the terminal shows it.
    pub fn palette_rgb(&self, i: u8) -> Rgb {
        match i {
            0..=15 => self.palette[i as usize].unwrap_or(BASE16[i as usize]),
            16..=231 => {
                const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let n = i - 16;
                [
                    LEVELS[(n / 36) as usize],
                    LEVELS[((n / 6) % 6) as usize],
                    LEVELS[(n % 6) as usize],
                ]
            }
            _ => {
                let v = 8 + 10 * (i - 232);
                [v, v, v]
            }
        }
    }

    /// `c` in RGB; `Default` is the default background when `bg`, else the
    /// default foreground.
    pub fn resolve(&self, c: Color, bg: bool) -> Rgb {
        match c {
            Color::Default if bg => self.bg(),
            Color::Default => self.fg(),
            Color::Idx(i) => self.palette_rgb(i),
            Color::Rgb(r, g, b) => [r, g, b],
        }
    }
}

/// `a` moved `t` (0..=1) of the way to `b`.
pub fn lerp(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

/// Squared distance, to tell when a colour has faded into another.
pub fn dist_sq(a: Rgb, b: Rgb) -> u32 {
    let d = |x: u8, y: u8| (x as i32 - y as i32).pow(2) as u32;
    d(a[0], b[0]) + d(a[1], b[1]) + d(a[2], b[2])
}

/// Parse an X11 colour reply value: `rgb:R/G/B` with 1–4 hex digits per
/// component, or `#rrggbb`.
pub fn parse_x11(spec: &str) -> Option<Rgb> {
    if let Some(rest) = spec.strip_prefix("rgb:") {
        let mut out = [0u8; 3];
        let mut parts = rest.split('/');
        for slot in &mut out {
            let p = parts.next()?;
            if p.is_empty() || p.len() > 4 {
                return None;
            }
            let v = u32::from_str_radix(p, 16).ok()?;
            let max = (1u32 << (4 * p.len())) - 1;
            *slot = ((v * 255 + max / 2) / max) as u8;
        }
        return parts.next().is_none().then_some(out);
    }
    let hex = spec.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let v = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([v(0)?, v(2)?, v(4)?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_indexes_resolve_like_xterm() {
        let host = HostColors::default();
        assert_eq!(host.palette_rgb(1), [0xcd, 0, 0]);
        assert_eq!(host.palette_rgb(16), [0, 0, 0]);
        assert_eq!(host.palette_rgb(21), [0, 0, 255]);
        assert_eq!(host.palette_rgb(196), [255, 0, 0]);
        assert_eq!(host.palette_rgb(232), [8, 8, 8]);
        assert_eq!(host.palette_rgb(255), [238, 238, 238]);
        let mut probed = HostColors::default();
        probed.palette[1] = Some([1, 2, 3]);
        probed.bg = Some([9, 9, 9]);
        assert_eq!(probed.resolve(Color::Idx(1), false), [1, 2, 3]);
        assert_eq!(probed.resolve(Color::Default, true), [9, 9, 9]);
        assert_eq!(probed.resolve(Color::Default, false), FALLBACK_FG);
        assert_eq!(probed.resolve(Color::Rgb(4, 5, 6), true), [4, 5, 6]);
    }

    #[test]
    fn colours_blend_and_parse() {
        assert_eq!(lerp([0, 0, 0], [200, 100, 50], 0.5), [100, 50, 25]);
        assert_eq!(lerp([10, 10, 10], [0, 0, 0], 2.0), [0, 0, 0]);
        assert_eq!(dist_sq([0, 0, 0], [3, 4, 0]), 25);
        assert_eq!(parse_x11("rgb:ffff/0000/8080"), Some([255, 0, 128]));
        assert_eq!(parse_x11("rgb:ff/00/80"), Some([255, 0, 128]));
        assert_eq!(parse_x11("rgb:f/0/8"), Some([255, 0, 136]));
        assert_eq!(parse_x11("#1e1e2e"), Some([0x1e, 0x1e, 0x2e]));
        assert_eq!(parse_x11("rgb:ff/00"), None);
        assert_eq!(parse_x11("nope"), None);
    }
}
