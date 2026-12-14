//! Kitty graphics through the multiplexer.
//!
//! Programs in panes send images with the kitty graphics protocol and each
//! pane's libghostty terminal keeps them. The outer terminal never sees a
//! program's own commands: krax sends every visible image again under a
//! server-wide id and draws it with *unicode placeholders*, ordinary cells
//! holding U+10EEEE plus row/column diacritics with the image id in the
//! foreground colour. Because they are cells, images clip to their pane, hide
//! under floats and scroll with the text with no extra work.
//!
//! Virtual placements (what fex and other ratatui-image programs send) already
//! come as placeholder cells: those are re-numbered. Direct placements (`kitten
//! icat`, most image viewers) are turned into placeholder cells here.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use compact_str::CompactString;

use super::grid::Color;
use super::layout::PaneId;
use super::term::ImagePixels;

pub const PLACEHOLDER: char = '\u{10EEEE}';

/// Placement ids krax makes for direct placements, kept apart from the ids
/// programs give their own virtual placements.
const DIRECT_PLACEMENT_BIT: u32 = 1 << 23;
const MAX_ID: u32 = 0x00FF_FFFF;
/// Payload bytes per kitty graphics chunk (the protocol allows 4096).
const CHUNK: usize = 4096;
/// Images a client may hold before unused ones are dropped from it.
const CLIENT_IMAGE_CAP: usize = 256;

/// Row/column diacritics, from kitty's `rowcolumn-diacritics.txt`
/// (<https://sw.kovidgoyal.net/kitty/graphics-protocol/#unicode-placeholders>).
static DIACRITICS: [char; 297] = [
    '\u{305}',
    '\u{30D}',
    '\u{30E}',
    '\u{310}',
    '\u{312}',
    '\u{33D}',
    '\u{33E}',
    '\u{33F}',
    '\u{346}',
    '\u{34A}',
    '\u{34B}',
    '\u{34C}',
    '\u{350}',
    '\u{351}',
    '\u{352}',
    '\u{357}',
    '\u{35B}',
    '\u{363}',
    '\u{364}',
    '\u{365}',
    '\u{366}',
    '\u{367}',
    '\u{368}',
    '\u{369}',
    '\u{36A}',
    '\u{36B}',
    '\u{36C}',
    '\u{36D}',
    '\u{36E}',
    '\u{36F}',
    '\u{483}',
    '\u{484}',
    '\u{485}',
    '\u{486}',
    '\u{487}',
    '\u{592}',
    '\u{593}',
    '\u{594}',
    '\u{595}',
    '\u{597}',
    '\u{598}',
    '\u{599}',
    '\u{59C}',
    '\u{59D}',
    '\u{59E}',
    '\u{59F}',
    '\u{5A0}',
    '\u{5A1}',
    '\u{5A8}',
    '\u{5A9}',
    '\u{5AB}',
    '\u{5AC}',
    '\u{5AF}',
    '\u{5C4}',
    '\u{610}',
    '\u{611}',
    '\u{612}',
    '\u{613}',
    '\u{614}',
    '\u{615}',
    '\u{616}',
    '\u{617}',
    '\u{657}',
    '\u{658}',
    '\u{659}',
    '\u{65A}',
    '\u{65B}',
    '\u{65D}',
    '\u{65E}',
    '\u{6D6}',
    '\u{6D7}',
    '\u{6D8}',
    '\u{6D9}',
    '\u{6DA}',
    '\u{6DB}',
    '\u{6DC}',
    '\u{6DF}',
    '\u{6E0}',
    '\u{6E1}',
    '\u{6E2}',
    '\u{6E4}',
    '\u{6E7}',
    '\u{6E8}',
    '\u{6EB}',
    '\u{6EC}',
    '\u{730}',
    '\u{732}',
    '\u{733}',
    '\u{735}',
    '\u{736}',
    '\u{73A}',
    '\u{73D}',
    '\u{73F}',
    '\u{740}',
    '\u{741}',
    '\u{743}',
    '\u{745}',
    '\u{747}',
    '\u{749}',
    '\u{74A}',
    '\u{7EB}',
    '\u{7EC}',
    '\u{7ED}',
    '\u{7EE}',
    '\u{7EF}',
    '\u{7F0}',
    '\u{7F1}',
    '\u{7F3}',
    '\u{816}',
    '\u{817}',
    '\u{818}',
    '\u{819}',
    '\u{81B}',
    '\u{81C}',
    '\u{81D}',
    '\u{81E}',
    '\u{81F}',
    '\u{820}',
    '\u{821}',
    '\u{822}',
    '\u{823}',
    '\u{825}',
    '\u{826}',
    '\u{827}',
    '\u{829}',
    '\u{82A}',
    '\u{82B}',
    '\u{82C}',
    '\u{82D}',
    '\u{951}',
    '\u{953}',
    '\u{954}',
    '\u{F82}',
    '\u{F83}',
    '\u{F86}',
    '\u{F87}',
    '\u{135D}',
    '\u{135E}',
    '\u{135F}',
    '\u{17DD}',
    '\u{193A}',
    '\u{1A17}',
    '\u{1A75}',
    '\u{1A76}',
    '\u{1A77}',
    '\u{1A78}',
    '\u{1A79}',
    '\u{1A7A}',
    '\u{1A7B}',
    '\u{1A7C}',
    '\u{1B6B}',
    '\u{1B6D}',
    '\u{1B6E}',
    '\u{1B6F}',
    '\u{1B70}',
    '\u{1B71}',
    '\u{1B72}',
    '\u{1B73}',
    '\u{1CD0}',
    '\u{1CD1}',
    '\u{1CD2}',
    '\u{1CDA}',
    '\u{1CDB}',
    '\u{1CE0}',
    '\u{1DC0}',
    '\u{1DC1}',
    '\u{1DC3}',
    '\u{1DC4}',
    '\u{1DC5}',
    '\u{1DC6}',
    '\u{1DC7}',
    '\u{1DC8}',
    '\u{1DC9}',
    '\u{1DCB}',
    '\u{1DCC}',
    '\u{1DD1}',
    '\u{1DD2}',
    '\u{1DD3}',
    '\u{1DD4}',
    '\u{1DD5}',
    '\u{1DD6}',
    '\u{1DD7}',
    '\u{1DD8}',
    '\u{1DD9}',
    '\u{1DDA}',
    '\u{1DDB}',
    '\u{1DDC}',
    '\u{1DDD}',
    '\u{1DDE}',
    '\u{1DDF}',
    '\u{1DE0}',
    '\u{1DE1}',
    '\u{1DE2}',
    '\u{1DE3}',
    '\u{1DE4}',
    '\u{1DE5}',
    '\u{1DE6}',
    '\u{1DFE}',
    '\u{20D0}',
    '\u{20D1}',
    '\u{20D4}',
    '\u{20D5}',
    '\u{20D6}',
    '\u{20D7}',
    '\u{20DB}',
    '\u{20DC}',
    '\u{20E1}',
    '\u{20E7}',
    '\u{20E9}',
    '\u{20F0}',
    '\u{2CEF}',
    '\u{2CF0}',
    '\u{2CF1}',
    '\u{2DE0}',
    '\u{2DE1}',
    '\u{2DE2}',
    '\u{2DE3}',
    '\u{2DE4}',
    '\u{2DE5}',
    '\u{2DE6}',
    '\u{2DE7}',
    '\u{2DE8}',
    '\u{2DE9}',
    '\u{2DEA}',
    '\u{2DEB}',
    '\u{2DEC}',
    '\u{2DED}',
    '\u{2DEE}',
    '\u{2DEF}',
    '\u{2DF0}',
    '\u{2DF1}',
    '\u{2DF2}',
    '\u{2DF3}',
    '\u{2DF4}',
    '\u{2DF5}',
    '\u{2DF6}',
    '\u{2DF7}',
    '\u{2DF8}',
    '\u{2DF9}',
    '\u{2DFA}',
    '\u{2DFB}',
    '\u{2DFC}',
    '\u{2DFD}',
    '\u{2DFE}',
    '\u{2DFF}',
    '\u{A66F}',
    '\u{A67C}',
    '\u{A67D}',
    '\u{A6F0}',
    '\u{A6F1}',
    '\u{A8E0}',
    '\u{A8E1}',
    '\u{A8E2}',
    '\u{A8E3}',
    '\u{A8E4}',
    '\u{A8E5}',
    '\u{A8E6}',
    '\u{A8E7}',
    '\u{A8E8}',
    '\u{A8E9}',
    '\u{A8EA}',
    '\u{A8EB}',
    '\u{A8EC}',
    '\u{A8ED}',
    '\u{A8EE}',
    '\u{A8EF}',
    '\u{A8F0}',
    '\u{A8F1}',
    '\u{AAB0}',
    '\u{AAB2}',
    '\u{AAB3}',
    '\u{AAB7}',
    '\u{AAB8}',
    '\u{AABE}',
    '\u{AABF}',
    '\u{AAC1}',
    '\u{FE20}',
    '\u{FE21}',
    '\u{FE22}',
    '\u{FE23}',
    '\u{FE24}',
    '\u{FE25}',
    '\u{FE26}',
    '\u{10A0F}',
    '\u{10A38}',
    '\u{1D185}',
    '\u{1D186}',
    '\u{1D187}',
    '\u{1D188}',
    '\u{1D189}',
    '\u{1D1AA}',
    '\u{1D1AB}',
    '\u{1D1AC}',
    '\u{1D1AD}',
    '\u{1D242}',
    '\u{1D243}',
    '\u{1D244}',
];

pub fn diacritic(i: u32) -> Option<char> {
    DIACRITICS.get(i as usize).copied()
}

pub fn diacritic_index(c: char) -> Option<u32> {
    DIACRITICS.binary_search(&c).ok().map(|i| i as u32)
}

/// The diacritics of one placeholder cell; missing ones are inferred from
/// the cell to the left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placeholder {
    pub row: Option<u32>,
    pub col: Option<u32>,
    pub msb: Option<u32>,
}

pub fn parse_placeholder(text: &str) -> Option<Placeholder> {
    let mut chars = text.chars();
    if chars.next()? != PLACEHOLDER {
        return None;
    }
    let mut d = chars.map(diacritic_index);
    Some(Placeholder {
        row: d.next().flatten(),
        col: d.next().flatten(),
        msb: d.next().flatten(),
    })
}

/// A placeholder cell with explicit row and column (never relying on the
/// neighbour, which may be a float border in the composed frame).
pub fn placeholder_text(row: u32, col: u32) -> Option<CompactString> {
    let mut s = CompactString::default();
    s.push(PLACEHOLDER);
    s.push(diacritic(row)?);
    s.push(diacritic(col)?);
    Some(s)
}

/// The 24-bit id a colour encodes (image id in the foreground, placement id
/// in the underline colour).
pub fn color_id(c: Color) -> u32 {
    match c {
        Color::Default => 0,
        Color::Idx(i) => i as u32,
        Color::Rgb(r, g, b) => (r as u32) << 16 | (g as u32) << 8 | b as u32,
    }
}

pub fn id_color(id: u32) -> Color {
    if id == 0 {
        Color::Default
    } else {
        Color::Rgb((id >> 16) as u8, (id >> 8) as u8, id as u8)
    }
}

/// The placement id krax uses on the outer terminal for a pane placement.
pub fn outer_placement_id(placement_id: u32, is_virtual: bool) -> u32 {
    if is_virtual {
        placement_id & (DIRECT_PLACEMENT_BIT - 1)
    } else {
        DIRECT_PLACEMENT_BIT | (placement_id & (DIRECT_PLACEMENT_BIT - 1))
    }
}

/// Server-wide image ids: one per (pane, image the pane's program sent).
#[derive(Default)]
pub struct ImageIds {
    ids: HashMap<(PaneId, u32), u32>,
    sources: HashMap<u32, (PaneId, u32)>,
    next: u32,
}

impl ImageIds {
    pub fn get(&self, pane: PaneId, image: u32) -> Option<u32> {
        self.ids.get(&(pane, image)).copied()
    }

    pub fn get_or_assign(&mut self, pane: PaneId, image: u32) -> u32 {
        if let Some(id) = self.get(pane, image) {
            return id;
        }
        loop {
            self.next = if self.next >= MAX_ID {
                1
            } else {
                self.next + 1
            };
            if !self.sources.contains_key(&self.next) {
                break;
            }
        }
        self.ids.insert((pane, image), self.next);
        self.sources.insert(self.next, (pane, image));
        self.next
    }

    pub fn source(&self, id: u32) -> Option<(PaneId, u32)> {
        self.sources.get(&id).copied()
    }

    pub fn forget(&mut self, id: u32) {
        if let Some(src) = self.sources.remove(&id) {
            self.ids.remove(&src);
        }
    }

    /// Every id with the (pane, image) it stands for.
    pub fn all(&self) -> impl Iterator<Item = (u32, (PaneId, u32))> + '_ {
        self.sources.iter().map(|(id, src)| (*id, *src))
    }
}

/// An image a frame shows: which outer placement it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageUse {
    pub pane: PaneId,
    pub image: u32,
    pub id: u32,
    pub placement: u32,
    pub cols: u32,
    pub rows: u32,
}

/// What one client's outer terminal holds.
#[derive(Default)]
pub struct ClientImages {
    /// Image id → generation of the pixels it has.
    pub sent: HashMap<u32, u64>,
    /// `(image id, placement id, cols, rows)` virtual placements it has.
    pub placed: HashSet<(u32, u32, u32, u32)>,
}

impl ClientImages {
    pub fn forget(&mut self, id: u32, out: &mut Vec<u8>) {
        if self.sent.remove(&id).is_some() {
            delete(id, out);
        }
        self.placed.retain(|p| p.0 != id);
    }

    pub fn over_cap(&self) -> bool {
        self.sent.len() > CLIENT_IMAGE_CAP
    }
}

/// Send an image's pixels (zlib-compressed RGBA, in chunks) as `id`.
pub fn transmit(id: u32, px: &ImagePixels, out: &mut Vec<u8>) {
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&px.rgba, 4);
    let encoded = base64(&compressed);
    let mut chunks = encoded.as_bytes().chunks(CHUNK).peekable();
    let mut first = true;
    if chunks.peek().is_none() {
        return;
    }
    while let Some(chunk) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        out.extend_from_slice(b"\x1b_G");
        if first {
            let _ = write!(
                Bytes(out),
                "a=t,q=2,f=32,o=z,s={},v={},i={id},m={more}",
                px.width,
                px.height
            );
            first = false;
        } else {
            let _ = write!(Bytes(out), "q=2,m={more}");
        }
        out.push(b';');
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
}

/// Create the virtual placement the placeholder cells refer to.
pub fn place(id: u32, placement: u32, cols: u32, rows: u32, out: &mut Vec<u8>) {
    let _ = write!(
        Bytes(out),
        "\x1b_Ga=p,U=1,q=2,i={id},p={placement},c={cols},r={rows}\x1b\\"
    );
}

/// Free an image (and its placements) on the outer terminal.
pub fn delete(id: u32, out: &mut Vec<u8>) {
    let _ = write!(Bytes(out), "\x1b_Ga=d,d=I,q=2,i={id}\x1b\\");
}

/// Free every image on the outer terminal's current screen.
pub const DELETE_ALL: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\";

struct Bytes<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for Bytes<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_round_trip_and_unknown_diacritics_are_ignored() {
        let t = placeholder_text(3, 41).unwrap();
        assert_eq!(
            parse_placeholder(&t),
            Some(Placeholder {
                row: Some(3),
                col: Some(41),
                msb: None
            })
        );
        assert_eq!(parse_placeholder("x"), None);
        let bare = PLACEHOLDER.to_string();
        assert_eq!(parse_placeholder(&bare).unwrap().row, None);
        assert!(
            placeholder_text(297, 0).is_none(),
            "past the table cannot be encoded"
        );
    }

    #[test]
    fn colours_carry_ids() {
        assert_eq!(color_id(id_color(0x12_3456)), 0x12_3456);
        assert_eq!(color_id(Color::Idx(42)), 42);
        assert_eq!(id_color(0), Color::Default);
    }

    #[test]
    fn ids_are_per_pane_and_image_and_reusable() {
        let mut ids = ImageIds::default();
        let a = ids.get_or_assign(1, 7);
        let b = ids.get_or_assign(2, 7);
        assert_ne!(a, b);
        assert_eq!(ids.get_or_assign(1, 7), a);
        assert_eq!(ids.source(b), Some((2, 7)));
        ids.forget(a);
        assert_eq!(ids.get(1, 7), None);
    }

    #[test]
    fn transmission_is_chunked_compressed_rgba() {
        let px = ImagePixels {
            width: 64,
            height: 64,
            // Noise, so the compressed payload still needs several chunks.
            rgba: {
                let mut x = 0x9E37_79B9_7F4A_7C15u64;
                (0..64 * 64 * 4)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x as u8
                    })
                    .collect()
            },
        };
        let mut out = Vec::new();
        transmit(9, &px, &mut out);
        let s = String::from_utf8(out).unwrap();
        let frames: Vec<&str> = s.split("\x1b\\").filter(|f| !f.is_empty()).collect();
        assert!(frames.len() > 1);
        assert!(frames[0].starts_with("\x1b_Ga=t,q=2,f=32,o=z,s=64,v=64,i=9,m=1;"));
        assert!(frames.last().unwrap().starts_with("\x1b_Gq=2,m=0;"));
        assert!(frames.iter().all(|f| f.len() <= CHUNK + 64));
    }
}
