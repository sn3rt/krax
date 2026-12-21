//! Key events shared by the client (which parses the outer terminal's input)
//! and the server (which matches chords and re-encodes keys for panes).

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyCode {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Esc,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    F(u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Mods(pub u8);

impl Mods {
    pub const NONE: Mods = Mods(0);
    pub const SHIFT: Mods = Mods(1);
    pub const ALT: Mods = Mods(2);
    pub const CTRL: Mods = Mods(4);
    pub const SUPER: Mods = Mods(8);

    pub fn contains(self, other: Mods) -> bool {
        self.0 & other.0 == other.0
    }
    pub fn insert(&mut self, other: Mods) {
        self.0 |= other.0;
    }
    pub fn remove(&mut self, other: Mods) {
        self.0 &= !other.0;
    }
    pub fn shift(self) -> bool {
        self.contains(Mods::SHIFT)
    }
    pub fn alt(self) -> bool {
        self.contains(Mods::ALT)
    }
    pub fn ctrl(self) -> bool {
        self.contains(Mods::CTRL)
    }
    pub fn sup(self) -> bool {
        self.contains(Mods::SUPER)
    }
}

impl std::ops::BitOr for Mods {
    type Output = Mods;
    fn bitor(self, rhs: Mods) -> Mods {
        Mods(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyKind {
    Press,
    Repeat,
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub mods: Mods,
    pub kind: KeyKind,
}

impl KeyEvent {
    pub fn press(code: KeyCode, mods: Mods) -> Self {
        Self {
            code,
            mods,
            kind: KeyKind::Press,
        }
    }

    /// The text this key produces when typed, ignoring Ctrl/Alt/Super.
    pub fn text(&self) -> Option<String> {
        match self.code {
            KeyCode::Char(c) => {
                if self.mods.shift() && c.is_ascii_lowercase() {
                    Some(c.to_ascii_uppercase().to_string())
                } else {
                    Some(c.to_string())
                }
            }
            _ => None,
        }
    }
}

/// A normalized key chord used as a keymap key: `alt+H` and `alt+shift+h`
/// are the same chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    pub code: KeyCode,
    pub mods: Mods,
}

impl Chord {
    pub fn from_event(ev: &KeyEvent) -> Self {
        normalize(ev.code, ev.mods)
    }

    /// Parse `"alt+shift+h"`, `"alt+enter"`, `"ctrl+alt+left"`, `"alt+1"`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err("empty key chord".into());
        }
        let mut mods = Mods::NONE;
        let parts: Vec<&str> = split_chord(spec);
        let (key_part, mod_parts) = parts.split_last().ok_or("empty key chord")?;
        for m in mod_parts {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "c" => mods.insert(Mods::CTRL),
                "alt" | "meta" | "m" | "opt" | "option" => mods.insert(Mods::ALT),
                "shift" | "s" => mods.insert(Mods::SHIFT),
                "super" | "cmd" | "win" | "logo" => mods.insert(Mods::SUPER),
                other => return Err(format!("unknown modifier '{other}' in '{spec}'")),
            }
        }
        let code = parse_key_name(key_part)
            .ok_or_else(|| format!("unknown key '{key_part}' in '{spec}'"))?;
        Ok(normalize(code, mods))
    }
}

/// Split on '+' but keep a trailing literal '+' (e.g. `"alt++"`).
fn split_chord(spec: &str) -> Vec<&str> {
    if let Some(stripped) = spec.strip_suffix("++") {
        let mut v: Vec<&str> = if stripped.is_empty() {
            Vec::new()
        } else {
            stripped.split('+').collect()
        };
        v.push("+");
        return v;
    }
    spec.split('+').collect()
}

fn normalize(code: KeyCode, mut mods: Mods) -> Chord {
    let code = match code {
        KeyCode::Char(c) if c.is_ascii_uppercase() => {
            mods.insert(Mods::SHIFT);
            KeyCode::Char(c.to_ascii_lowercase())
        }
        KeyCode::Char(c) if c.is_ascii_lowercase() => KeyCode::Char(c),
        KeyCode::Char(c) => {
            // A shifted symbol already carries the shift in its character.
            if c != ' ' {
                mods.remove(Mods::SHIFT);
            }
            KeyCode::Char(c)
        }
        other => other,
    };
    Chord { code, mods }
}

fn parse_key_name(name: &str) -> Option<KeyCode> {
    let lower = name.to_ascii_lowercase();
    let code = match lower.as_str() {
        "enter" | "return" | "cr" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backspace" | "bs" => KeyCode::Backspace,
        "esc" | "escape" => KeyCode::Esc,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" | "pgdown" => KeyCode::PageDown,
        "insert" | "ins" => KeyCode::Insert,
        "delete" | "del" => KeyCode::Delete,
        "space" => KeyCode::Char(' '),
        "minus" => KeyCode::Char('-'),
        "plus" => KeyCode::Char('+'),
        "equal" | "equals" => KeyCode::Char('='),
        "comma" => KeyCode::Char(','),
        "period" | "dot" => KeyCode::Char('.'),
        "slash" => KeyCode::Char('/'),
        "backslash" => KeyCode::Char('\\'),
        "semicolon" => KeyCode::Char(';'),
        "quote" | "apostrophe" => KeyCode::Char('\''),
        "backquote" | "grave" | "backtick" => KeyCode::Char('`'),
        "bracketleft" | "lbracket" => KeyCode::Char('['),
        "bracketright" | "rbracket" => KeyCode::Char(']'),
        _ => {
            if let Some(n) = lower.strip_prefix('f')
                && let Ok(n) = n.parse::<u8>()
                && (1..=24).contains(&n)
            {
                return Some(KeyCode::F(n));
            }
            let mut chars = name.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            KeyCode::Char(c)
        }
    };
    Some(code)
}

impl Chord {
    /// The modifiers as written before the key: `"alt+shift+"`, or `""`.
    pub fn mods_label(&self) -> String {
        let mut s = String::new();
        for (on, name) in [
            (self.mods.ctrl(), "ctrl+"),
            (self.mods.alt(), "alt+"),
            (self.mods.shift(), "shift+"),
            (self.mods.sup(), "super+"),
        ] {
            if on {
                s.push_str(name);
            }
        }
        s
    }

    /// The key without its modifiers: `"h"`, `"left"`, `"f5"`.
    pub fn key_label(&self) -> String {
        match self.code {
            KeyCode::Char(' ') => "space".into(),
            KeyCode::Char('+') => "plus".into(),
            KeyCode::Char(c) => c.to_string(),
            KeyCode::Enter => "enter".into(),
            KeyCode::Tab => "tab".into(),
            KeyCode::Backspace => "backspace".into(),
            KeyCode::Esc => "esc".into(),
            KeyCode::Left => "left".into(),
            KeyCode::Right => "right".into(),
            KeyCode::Up => "up".into(),
            KeyCode::Down => "down".into(),
            KeyCode::Home => "home".into(),
            KeyCode::End => "end".into(),
            KeyCode::PageUp => "pageup".into(),
            KeyCode::PageDown => "pagedown".into(),
            KeyCode::Insert => "insert".into(),
            KeyCode::Delete => "delete".into(),
            KeyCode::F(n) => format!("f{n}"),
        }
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.mods_label(), self.key_label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uppercase_and_shift_normalize_to_the_same_chord() {
        assert_eq!(
            Chord::parse("alt+H").unwrap(),
            Chord::parse("alt+shift+h").unwrap()
        );
        let ev = KeyEvent::press(KeyCode::Char('H'), Mods::ALT);
        assert_eq!(Chord::from_event(&ev), Chord::parse("alt+shift+h").unwrap());
        let ev = KeyEvent::press(KeyCode::Char('H'), Mods::ALT | Mods::SHIFT);
        assert_eq!(Chord::from_event(&ev), Chord::parse("alt+shift+h").unwrap());
    }

    #[test]
    fn parses_named_keys_and_symbols() {
        assert_eq!(Chord::parse("alt+enter").unwrap().code, KeyCode::Enter);
        assert_eq!(Chord::parse("alt+1").unwrap().code, KeyCode::Char('1'));
        assert_eq!(Chord::parse("alt+space").unwrap().code, KeyCode::Char(' '));
        assert_eq!(Chord::parse("alt++").unwrap().code, KeyCode::Char('+'));
        assert_eq!(Chord::parse("ctrl+alt+f5").unwrap().code, KeyCode::F(5));
        assert!(Chord::parse("hyper+x").is_err());
        assert!(Chord::parse("alt+nosuchkey").is_err());
    }

    #[test]
    fn shifted_symbols_drop_the_shift() {
        let ev = KeyEvent::press(KeyCode::Char('!'), Mods::ALT | Mods::SHIFT);
        assert_eq!(Chord::from_event(&ev), Chord::parse("alt+!").unwrap());
    }

    #[test]
    fn displays_canonical_form() {
        assert_eq!(
            Chord::parse("shift+alt+H").unwrap().to_string(),
            "alt+shift+h"
        );
        assert_eq!(Chord::parse("alt+space").unwrap().to_string(), "alt+space");
    }
}
