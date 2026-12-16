//! Turning cell colours into RGB, for effects that blend them (the float
//! animations). Palette entries and the default colours come from the outer
//! terminal when it answered OSC 10/11/4 at attach, else from fallbacks.
//! Blending, distance and X11 parsing are kine's, shared with the family.

use super::grid::Color;
use crate::proto::HostColors;

pub use kine::color::Rgb8 as Rgb;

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

    /// The outer terminal's colour replies parse with kine's X11 parser.
    #[test]
    fn colour_replies_parse() {
        use kine::color::parse_x11;
        assert_eq!(parse_x11("rgb:ffff/0000/8080"), Some([255, 0, 128]));
        assert_eq!(parse_x11("rgb:ff/00/80"), Some([255, 0, 128]));
        assert_eq!(parse_x11("rgb:f/0/8"), Some([255, 0, 136]));
        assert_eq!(parse_x11("#1e1e2e"), Some([0x1e, 0x1e, 0x2e]));
        assert_eq!(parse_x11("rgb:ff/00"), None);
        assert_eq!(parse_x11("nope"), None);
    }
}
