//! The one socket, two modes.
//!
//! Every frame is a 4-byte big-endian length followed by the body. The first
//! frame on a connection decides what the connection is:
//!
//! * `{"call": "...", "args": [...]}` — the family JSON API (same shape as
//!   forn and hexe). Replies are `{"ok":true,"n":N,"result":[...]}` or
//!   `{"ok":false,"error":"..."}`, and the connection stays open.
//! * `{"attach": Hello}` — an interactive client. After the hello every frame
//!   is a `postcard`-encoded [`ClientMsg`] / [`ServerMsg`]. Both ends are the
//!   same binary; the version in the hello is checked.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::keys::{KeyEvent, Mods};

pub const PROTOCOL_VERSION: u32 = 2;

/// Upper bound for any single frame (attach output frames can be a full redraw).
pub const MAX_FRAME: usize = 16 * 1024 * 1024;
/// Upper bound for an API request body.
pub const MAX_API_REQUEST: usize = 64 * 1024;
/// A connection's first frame may carry a whole environment.
pub const MAX_FIRST_FRAME: usize = 8 * 1024 * 1024;
/// Upper bound for an API response body.
pub const MAX_API_RESPONSE: usize = 4 * 1024 * 1024;
/// Maximum nesting depth of JSON values crossing the socket.
pub const MAX_JSON_DEPTH: usize = 24;

pub fn encode_frame(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

pub fn write_frame(w: &mut impl Write, body: &[u8]) -> io::Result<()> {
    w.write_all(&encode_frame(body))?;
    w.flush()
}

pub fn read_frame(r: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut head = [0u8; 4];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes(head) as usize;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes exceeds limit {max}"),
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(body)
}

/// Incremental frame decoder for non-blocking sockets.
#[derive(Default)]
pub struct FrameBuf {
    buf: Vec<u8>,
}

impl FrameBuf {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Next complete frame, `Ok(None)` when more bytes are needed, or an error
    /// when the peer announced a frame larger than `max`.
    pub fn next(&mut self, max: usize) -> Result<Option<Vec<u8>>, String> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if len > max {
            return Err(format!("frame of {len} bytes exceeds limit {max}"));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let body = self.buf[4..4 + len].to_vec();
        self.buf.drain(..4 + len);
        Ok(Some(body))
    }
}

/// What an attaching client asks for.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum AttachTarget {
    /// Attach to the named session; fail if it does not exist.
    Existing(String),
    /// Attach to the most recently used session.
    Recent,
    /// Create a new session (name auto-picked when `None`). With
    /// `attach_existing`, attach instead when the name already exists.
    New {
        name: Option<String>,
        cwd: Option<String>,
        command: Option<Vec<String>>,
        attach_existing: bool,
        /// Attach to the session that was started in `cwd`, whatever its name
        /// is. When there is none, start one, named after the directory.
        #[serde(default)]
        by_dir: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub target: AttachTarget,
    pub cols: u16,
    pub rows: u16,
    /// Cell size in pixels, when the terminal reports one (0 = unknown).
    #[serde(default)]
    pub cell_w: u16,
    #[serde(default)]
    pub cell_h: u16,
    /// The terminal answered the kitty graphics query.
    #[serde(default)]
    pub graphics: bool,
    /// The terminal's own colours, as far as it answered OSC 10/11/4.
    #[serde(default)]
    pub colors: HostColors,
    /// The environment krax was run in: what new panes get from now on.
    #[serde(default)]
    pub env: Vec<(String, String)>,
}

/// The outer terminal's default foreground, background and first sixteen
/// palette entries; `None` where it would not say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostColors {
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
    pub palette: [Option<[u8; 3]>; 16],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseKind {
    Down,
    Up,
    Drag,
    Moved,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub button: MouseButton,
    pub col: u16,
    pub row: u16,
    pub mods: Mods,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientMsg {
    Key(KeyEvent),
    Paste(String),
    Mouse(MouseEvent),
    /// New size; `cell_w`/`cell_h` are 0 when the terminal does not report pixels.
    Resize {
        cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
    },
    Focus(bool),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ServerMsg {
    /// Sent once, right after a successful hello.
    Attached { session: String, mouse: bool },
    /// Raw bytes for the outer terminal.
    Output(Vec<u8>),
    /// Turn mouse capture on or off (config reload).
    Mouse(bool),
    /// The client should restore the terminal, print `message` and exit.
    Exit { message: String, code: i32 },
}

pub fn encode_msg<T: Serialize>(msg: &T) -> Vec<u8> {
    postcard::to_stdvec(msg).expect("postcard encoding of krax messages cannot fail")
}

pub fn decode_msg<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, String> {
    postcard::from_bytes(bytes).map_err(|e| e.to_string())
}

/// Reject JSON nested deeper than [`MAX_JSON_DEPTH`].
pub fn check_json_depth(v: &serde_json::Value, depth: usize) -> Result<(), String> {
    if depth > MAX_JSON_DEPTH {
        return Err("value nested too deeply".into());
    }
    match v {
        serde_json::Value::Array(items) => items
            .iter()
            .try_for_each(|i| check_json_depth(i, depth + 1)),
        serde_json::Value::Object(map) => map
            .values()
            .try_for_each(|i| check_json_depth(i, depth + 1)),
        _ => Ok(()),
    }
}

/// `{"ok":true,"n":N,"result":[...]}` — a list of return values, always.
pub fn api_ok(values: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({ "ok": true, "n": values.len(), "result": values })
}

pub fn api_err(message: impl Into<String>) -> serde_json::Value {
    serde_json::json!({ "ok": false, "error": message.into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_incrementally() {
        let a = encode_frame(b"hello");
        let b = encode_frame(b"world!");
        let mut fb = FrameBuf::default();
        fb.push(&a[..3]);
        assert_eq!(fb.next(100).unwrap(), None);
        fb.push(&a[3..]);
        fb.push(&b);
        assert_eq!(fb.next(100).unwrap().unwrap(), b"hello");
        assert_eq!(fb.next(100).unwrap().unwrap(), b"world!");
        assert_eq!(fb.next(100).unwrap(), None);
    }

    #[test]
    fn oversized_frames_are_refused() {
        let mut fb = FrameBuf::default();
        fb.push(&encode_frame(&[0u8; 64]));
        assert!(fb.next(10).is_err());
    }

    #[test]
    fn reply_shape_is_a_list_with_a_count() {
        let ok = api_ok(vec![serde_json::json!("x")]);
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["n"], 1);
        assert_eq!(ok["result"][0], "x");
        let none = api_ok(vec![]);
        assert_eq!(none["n"], 0);
        assert!(none["result"].as_array().unwrap().is_empty());
    }

    #[test]
    fn messages_round_trip() {
        let msg = ClientMsg::Key(KeyEvent::press(crate::keys::KeyCode::Char('h'), Mods::ALT));
        let bytes = encode_msg(&msg);
        let back: ClientMsg = decode_msg(&bytes).unwrap();
        assert!(matches!(back, ClientMsg::Key(k) if k.code == crate::keys::KeyCode::Char('h')));
    }

    #[test]
    fn deep_json_is_rejected() {
        let mut v = serde_json::json!(1);
        for _ in 0..30 {
            v = serde_json::json!([v]);
        }
        assert!(check_json_depth(&v, 0).is_err());
    }
}
