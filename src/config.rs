//! What the Lua config resolves to, and the defaults used for anything it
//! does not mention.

use std::collections::{BTreeMap, HashMap};

use crate::keys::Chord;
use crate::server::grid::{Color, Style};
use crate::server::layout::Dir;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitKind {
    Right,
    Down,
    Auto,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Focus(Dir),
    Resize(Dir, u16),
    Split(SplitKind),
    ClosePane,
    Zoom,
    Equalize,
    TabNew,
    TabNext,
    TabPrev,
    TabLast,
    TabSelect(usize),
    TabRename,
    TabClose,
    /// Copy the focused pane's mouse selection to the clipboard.
    Copy,
    FloatToggle(String),
    FloatShow(String),
    FloatHide(String),
    FloatHideAll,
    SessionPicker,
    SessionNext,
    SessionPrev,
    SessionNew,
    SessionRename,
    Detach,
    Lock,
    Scroll,
    Reload,
    Send(String),
}

impl Action {
    /// The action's name as written in `krax.action.*` tables.
    pub fn name(&self) -> &'static str {
        match self {
            Action::Focus(_) => "focus",
            Action::Resize(..) => "resize",
            Action::Split(_) => "split",
            Action::ClosePane => "close",
            Action::Zoom => "zoom",
            Action::Equalize => "equalize",
            Action::TabNew => "tab.new",
            Action::TabNext => "tab.next",
            Action::TabPrev => "tab.prev",
            Action::TabLast => "tab.last",
            Action::TabSelect(_) => "tab.select",
            Action::TabRename => "tab.rename",
            Action::TabClose => "tab.close",
            Action::Copy => "copy",
            Action::FloatToggle(_) => "float.toggle",
            Action::FloatShow(_) => "float.show",
            Action::FloatHide(_) => "float.hide",
            Action::FloatHideAll => "float.hide_all",
            Action::SessionPicker => "session.picker",
            Action::SessionNext => "session.next",
            Action::SessionPrev => "session.prev",
            Action::SessionNew => "session.new",
            Action::SessionRename => "session.rename",
            Action::Detach => "detach",
            Action::Lock => "lock",
            Action::Scroll => "scroll",
            Action::Reload => "reload",
            Action::Send(_) => "send",
        }
    }

    /// Build from a name plus the string/number arguments carried in the
    /// action table (`dir`, `amount`, `name`, `index`, `text`).
    pub fn from_parts(name: &str, arg: Option<&str>, num: Option<i64>) -> Result<Action, String> {
        let dir = || -> Result<Dir, String> {
            let d = arg.ok_or_else(|| format!("{name} needs a direction"))?;
            Dir::parse(d).ok_or_else(|| format!("{name}: unknown direction '{d}'"))
        };
        let named = || -> Result<String, String> {
            arg.map(str::to_string)
                .ok_or_else(|| format!("{name} needs a float name"))
        };
        Ok(match name {
            "focus" => Action::Focus(dir()?),
            "resize" => Action::Resize(dir()?, num.unwrap_or(2).clamp(1, 500) as u16),
            "split" => Action::Split(match arg.unwrap_or("auto") {
                "right" | "h" | "horizontal" => SplitKind::Right,
                "down" | "v" | "vertical" => SplitKind::Down,
                "auto" => SplitKind::Auto,
                other => return Err(format!("split: unknown direction '{other}'")),
            }),
            "close" => Action::ClosePane,
            "zoom" => Action::Zoom,
            "equalize" => Action::Equalize,
            "tab.new" => Action::TabNew,
            "tab.next" => Action::TabNext,
            "tab.prev" => Action::TabPrev,
            "tab.last" => Action::TabLast,
            "tab.select" => {
                Action::TabSelect(num.ok_or("tab.select needs an index")?.max(1) as usize)
            }
            "tab.rename" => Action::TabRename,
            "tab.close" => Action::TabClose,
            "float.toggle" => Action::FloatToggle(named()?),
            "float.show" => Action::FloatShow(named()?),
            "float.hide" => Action::FloatHide(named()?),
            "float.hide_all" => Action::FloatHideAll,
            "session.picker" => Action::SessionPicker,
            "session.next" => Action::SessionNext,
            "session.prev" => Action::SessionPrev,
            "session.new" => Action::SessionNew,
            "session.rename" => Action::SessionRename,
            "detach" => Action::Detach,
            "lock" => Action::Lock,
            "scroll" => Action::Scroll,
            "copy" => Action::Copy,
            "reload" => Action::Reload,
            "send" => Action::Send(arg.ok_or("send needs text")?.to_string()),
            other => return Err(format!("unknown action '{other}'")),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Binding {
    Action(Action),
    /// Index into the Lua host's callback list.
    Lua(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FloatCwd {
    /// The focused pane's working directory.
    Pane,
    /// The session's root directory.
    Session,
    Path(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FloatSpec {
    /// `None` runs the default shell.
    pub command: Option<Vec<String>>,
    pub cwd: FloatCwd,
    /// Size in percent of the session area.
    pub width: u16,
    pub height: u16,
    /// Position in percent (0 = left/top, 100 = right/bottom); centered when unset.
    pub x: Option<u16>,
    pub y: Option<u16>,
    pub title: Option<String>,
    /// One instance per working directory instead of one per session.
    pub per_cwd: bool,
    pub close_on_exit: bool,
    /// Dissolve in and out (`krax.animations`) rather than appear at once.
    pub animate: bool,
}

impl Default for FloatSpec {
    fn default() -> Self {
        FloatSpec {
            command: None,
            cwd: FloatCwd::Pane,
            width: 80,
            height: 80,
            x: None,
            y: None,
            title: None,
            per_cwd: false,
            close_on_exit: true,
            animate: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusPosition {
    Top,
    Bottom,
}

#[derive(Clone, Debug)]
pub struct StatusConfig {
    pub enabled: bool,
    pub position: StatusPosition,
    pub style: Style,
    pub session_style: Style,
    pub tab_style: Style,
    pub active_tab_style: Style,
    pub mode_style: Style,
    /// Whether `krax.status.left` / `right` render functions are set.
    pub has_left: bool,
    pub has_right: bool,
    pub interval_ms: u64,
}

impl Default for StatusConfig {
    fn default() -> Self {
        StatusConfig {
            enabled: true,
            position: StatusPosition::Bottom,
            style: Style::fg(Color::Idx(7)).with_bg(Color::Default),
            session_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(4)).bold(),
            tab_style: Style::fg(Color::Idx(8)),
            active_tab_style: Style::fg(Color::Idx(4)).bold(),
            mode_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(3)).bold(),
            has_left: false,
            has_right: false,
            interval_ms: 1000,
        }
    }
}

/// Selecting text with the mouse (`krax.selection`), as forn does it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionConfig {
    /// Copy to the clipboard as soon as the mouse button comes up.
    pub copy_on_select: bool,
    /// The background selected text gets.
    pub bg: Color,
    /// The colour selected text gets; `None` keeps its own.
    pub fg: Option<Color>,
}

impl Default for SelectionConfig {
    fn default() -> Self {
        // forn's own selection colours.
        SelectionConfig {
            copy_on_select: true,
            bg: Color::Rgb(0x33, 0x46, 0x7c),
            fg: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BorderConfig {
    /// The separators around the focused pane.
    pub active: Color,
    /// The other separators.
    pub inactive: Color,
    /// A focused float's border and title; `None` uses `active`.
    pub float: Option<Color>,
    /// A float that is up but not focused; `None` uses `inactive`.
    pub float_inactive: Option<Color>,
}

impl Default for BorderConfig {
    fn default() -> Self {
        BorderConfig {
            active: Color::Idx(4),
            inactive: Color::Idx(8),
            float: None,
            float_inactive: None,
        }
    }
}

impl BorderConfig {
    /// The colour of a float's border and title.
    pub fn float_color(&self, focused: bool) -> Color {
        if focused {
            self.float.unwrap_or(self.active)
        } else {
            self.float_inactive.unwrap_or(self.inactive)
        }
    }
}

/// The session picker's colours (`krax.picker`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerConfig {
    /// Its box; `None` uses the focused float's border colour.
    pub border: Option<Color>,
    /// A session's row.
    pub session_style: Style,
    /// A tab's row under its session.
    pub tab_style: Style,
    /// The highlighted row; `None` shows the row's own style inverted.
    pub selected_style: Option<Style>,
    /// The key hints along the bottom.
    pub hint_style: Style,
}

impl Default for PickerConfig {
    fn default() -> Self {
        PickerConfig {
            border: None,
            session_style: Style::default().bold(),
            tab_style: Style::fg(Color::Idx(7)),
            selected_style: None,
            hint_style: Style::fg(Color::Idx(8)),
        }
    }
}

/// How a float comes and goes (`krax.animations.style`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimStyle {
    /// Matrix rain falls down it, uncovering it as it opens and wiping it
    /// away as it closes, as 0xin's windows do (`rain`).
    Rain,
    /// It breaks into pieces that lift off and fade, as buff clears a
    /// screen, and opening plays that backwards (`dissolve`).
    Dissolve,
}

impl AnimStyle {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "rain" => Some(AnimStyle::Rain),
            "dissolve" => Some(AnimStyle::Dissolve),
            _ => None,
        }
    }
}

/// How floats come and go (`krax.animations`): how long each way takes in
/// milliseconds (0 makes that direction instant), in what style, and in
/// which colours.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Animations {
    /// Opening or showing.
    pub show: u32,
    /// Hiding or closing.
    pub hide: u32,
    pub style: AnimStyle,
    /// The colours the rain falls in, one per column; the focused float's
    /// border colour when empty.
    pub colors: Vec<Color>,
}

impl Animations {
    /// The longest either may take, so a typo can't hold the screen.
    pub const MAX_MS: u32 = 5000;

    /// `krax.animations = true / false`: the defaults, or none at all.
    pub fn all(on: bool) -> Self {
        if on {
            Self::default()
        } else {
            Animations {
                show: 0,
                hide: 0,
                ..Self::default()
            }
        }
    }
}

impl Default for Animations {
    fn default() -> Self {
        // 0xin's timings: long enough to see the rain fall.
        Animations {
            show: 360,
            hide: 380,
            style: AnimStyle::Rain,
            colors: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub shell: Option<String>,
    pub term: String,
    pub scrollback: usize,
    pub mouse: bool,
    /// Accept kitty-graphics images from programs and show them (in
    /// terminals that support kitty graphics).
    pub images: bool,
    pub animations: Animations,
    pub selection: SelectionConfig,
    pub border: BorderConfig,
    pub status: StatusConfig,
    pub picker: PickerConfig,
    pub keys: HashMap<Chord, Binding>,
    pub floats: BTreeMap<String, FloatSpec>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            shell: None,
            term: "xterm-256color".into(),
            scrollback: 10_000,
            mouse: true,
            images: true,
            animations: Animations::default(),
            selection: SelectionConfig::default(),
            border: BorderConfig::default(),
            status: StatusConfig::default(),
            picker: PickerConfig::default(),
            keys: default_keys(),
            floats: default_floats(),
        }
    }
}

impl Config {
    /// The shell to run in new panes.
    pub fn shell_argv(&self) -> Vec<String> {
        if let Some(sh) = &self.shell {
            return vec![sh.clone()];
        }
        match std::env::var("SHELL") {
            Ok(sh) if !sh.is_empty() => vec![sh],
            _ => vec!["/bin/sh".into()],
        }
    }

    /// Chords that still work while the session is locked.
    pub fn lock_chords(&self) -> Vec<Chord> {
        self.keys
            .iter()
            .filter(|(_, b)| matches!(b, Binding::Action(Action::Lock)))
            .map(|(c, _)| *c)
            .collect()
    }
}

fn bind(map: &mut HashMap<Chord, Binding>, chord: &str, action: Action) {
    let c = Chord::parse(chord).expect("default chord parses");
    map.insert(c, Binding::Action(action));
}

/// The built-in keymap. Every entry can be replaced or removed (`= false`)
/// from `init.lua`.
pub fn default_keys() -> HashMap<Chord, Binding> {
    use Action::*;
    let mut m = HashMap::new();
    for (k, d) in [
        ("h", Dir::Left),
        ("j", Dir::Down),
        ("k", Dir::Up),
        ("l", Dir::Right),
    ] {
        bind(&mut m, &format!("alt+{k}"), Focus(d));
        bind(&mut m, &format!("alt+shift+{k}"), Resize(d, 2));
    }
    for (k, d) in [
        ("left", Dir::Left),
        ("down", Dir::Down),
        ("up", Dir::Up),
        ("right", Dir::Right),
    ] {
        bind(&mut m, &format!("alt+{k}"), Focus(d));
        bind(&mut m, &format!("alt+shift+{k}"), Resize(d, 2));
    }
    bind(&mut m, "alt+n", Split(SplitKind::Auto));
    bind(&mut m, "alt+v", Split(SplitKind::Right));
    bind(&mut m, "alt+s", Split(SplitKind::Down));
    bind(&mut m, "alt+x", ClosePane);
    bind(&mut m, "alt+z", Zoom);
    bind(&mut m, "alt+=", Equalize);
    bind(&mut m, "alt+t", TabNew);
    bind(&mut m, "alt+i", TabPrev);
    bind(&mut m, "alt+o", TabNext);
    bind(&mut m, "alt+tab", TabLast);
    bind(&mut m, "alt+r", TabRename);
    for i in 1..=9 {
        bind(&mut m, &format!("alt+{i}"), TabSelect(i));
    }
    bind(&mut m, "alt+f", FloatToggle("scratch".into()));
    bind(&mut m, "alt+shift+f", FloatHideAll);
    bind(&mut m, "alt+w", SessionPicker);
    bind(&mut m, "alt+shift+r", SessionRename);
    bind(&mut m, "alt+(", SessionPrev);
    bind(&mut m, "alt+)", SessionNext);
    bind(&mut m, "alt+u", Scroll);
    bind(&mut m, "alt+g", Lock);
    bind(&mut m, "alt+q", Detach);
    m
}

pub fn default_floats() -> BTreeMap<String, FloatSpec> {
    let mut m = BTreeMap::new();
    m.insert(
        "scratch".to_string(),
        FloatSpec {
            title: Some("scratch".into()),
            ..FloatSpec::default()
        },
    );
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_keys_cover_the_documented_chords() {
        let k = default_keys();
        let get = |s: &str| k.get(&Chord::parse(s).unwrap()).cloned();
        assert_eq!(
            get("alt+h"),
            Some(Binding::Action(Action::Focus(Dir::Left)))
        );
        assert_eq!(
            get("alt+H"),
            Some(Binding::Action(Action::Resize(Dir::Left, 2)))
        );
        assert_eq!(
            get("alt+f"),
            Some(Binding::Action(Action::FloatToggle("scratch".into())))
        );
        assert_eq!(get("alt+q"), Some(Binding::Action(Action::Detach)));
        assert_eq!(get("alt+3"), Some(Binding::Action(Action::TabSelect(3))));
    }

    #[test]
    fn actions_parse_from_parts() {
        assert_eq!(
            Action::from_parts("focus", Some("left"), None),
            Ok(Action::Focus(Dir::Left))
        );
        assert_eq!(
            Action::from_parts("tab.select", None, Some(4)),
            Ok(Action::TabSelect(4))
        );
        assert!(Action::from_parts("focus", Some("sideways"), None).is_err());
        assert!(Action::from_parts("explode", None, None).is_err());
    }
}
