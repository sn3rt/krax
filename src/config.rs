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

/// Which tab a pane moves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabTarget {
    Prev,
    Next,
    /// A tab of its own.
    New,
    /// 1-based, as shown in the status bar.
    Index(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Focus(Dir),
    Resize(Dir, u16),
    Split(SplitKind),
    ClosePane,
    Zoom,
    Equalize,
    /// Trade places with the neighbour in a direction.
    Swap(Dir),
    /// Turn side-by-side splits into stacked ones and back.
    Rotate,
    /// Move the focused pane to another tab.
    PaneToTab(TabTarget),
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
    /// Ask for a folder and make it the session's.
    SessionCd,
    Detach,
    Lock,
    Scroll,
    Reload,
    Send(String),
    /// The key menu: every binding in effect, to read or run.
    Help,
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
            Action::Swap(_) => "swap",
            Action::Rotate => "rotate",
            Action::PaneToTab(_) => "pane.to_tab",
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
            Action::SessionCd => "session.cd",
            Action::Detach => "detach",
            Action::Lock => "lock",
            Action::Scroll => "scroll",
            Action::Reload => "reload",
            Action::Send(_) => "send",
            Action::Help => "help",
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
            "swap" => Action::Swap(dir()?),
            "rotate" => Action::Rotate,
            "pane.to_tab" => Action::PaneToTab(match (arg, num) {
                (Some("prev"), _) => TabTarget::Prev,
                (Some("next"), _) => TabTarget::Next,
                (Some("new"), _) => TabTarget::New,
                (None, Some(n)) if n >= 1 => TabTarget::Index(n as usize),
                _ => {
                    return Err(
                        "pane.to_tab needs \"prev\", \"next\", \"new\" or a tab number".into(),
                    );
                }
            }),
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
            "session.cd" => Action::SessionCd,
            "detach" => Action::Detach,
            "lock" => Action::Lock,
            "scroll" => Action::Scroll,
            "copy" => Action::Copy,
            "reload" => Action::Reload,
            "send" => Action::Send(arg.ok_or("send needs text")?.to_string()),
            "help" => Action::Help,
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

/// Whether a float may set a variable of this name.
pub fn check_env_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains(['=', '\0']) {
        Err(format!("env: '{name}' is not a variable name"))
    } else if name == "KRAX" || name.starts_with("KRAX_") {
        Err(format!("env: krax sets {name} itself"))
    } else {
        Ok(())
    }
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
    /// One instance per git working tree, started at its root. Outside of
    /// one it is the same as `per_cwd`, which it takes precedence over.
    pub per_git: bool,
    /// Variables set for its program, over what it inherits.
    pub env: BTreeMap<String, String>,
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
            per_git: false,
            env: BTreeMap::new(),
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

/// One styled run of text in the status bar. When `tab` is set, clicking any
/// cell of this segment switches to that (0-based) tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub style: Style,
    pub tab: Option<usize>,
}

impl Segment {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Segment {
            text: text.into(),
            style,
            tab: None,
        }
    }

    pub fn with_tab(mut self, tab: usize) -> Self {
        self.tab = Some(tab);
        self
    }
}

/// Built-in status bar widgets usable by name in `left`, `center` and `right`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusWidget {
    Session,
    Tabs,
    Mode,
    Message,
    Clock,
    Cwd,
    Pane,
    Float,
    Zoom,
}

impl StatusWidget {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "session" => Some(Self::Session),
            "tabs" => Some(Self::Tabs),
            "mode" => Some(Self::Mode),
            "message" => Some(Self::Message),
            "clock" => Some(Self::Clock),
            "cwd" => Some(Self::Cwd),
            "pane" => Some(Self::Pane),
            "float" => Some(Self::Float),
            "zoom" => Some(Self::Zoom),
            _ => None,
        }
    }
}

/// One entry in a status bar zone (`left`, `center`, or `right`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusItem {
    /// A built-in widget (`"session"`, `"tabs"`, `"clock"`, …).
    Widget(StatusWidget),
    /// A static styled segment (literal text or `{ text = ..., fg = ..., ... }`).
    Literal(Segment),
    /// Index into `krax._status_fns` evaluated with `ctx`.
    Lua(usize),
}

/// Optional 1-row divider between the panes and the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusBorder {
    pub ch: String,
    pub style: Style,
}

/// Starting looks for `krax.status.preset`: sets sensible layout, separators
/// and caps that individual fields can still override afterwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StatusPreset {
    #[default]
    Default,
    Pills,
    Powerline,
    Minimal,
}

impl StatusPreset {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "default" => Some(Self::Default),
            "pills" => Some(Self::Pills),
            "powerline" => Some(Self::Powerline),
            "minimal" => Some(Self::Minimal),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct StatusConfig {
    pub enabled: bool,
    pub position: StatusPosition,
    pub preset: StatusPreset,
    pub style: Style,
    pub fill: String,
    pub fill_style: Option<Style>,
    pub padding: u16,
    pub border: Option<StatusBorder>,
    pub separator: Segment,
    pub tab_separator: Segment,
    pub session_style: Style,
    pub tab_style: Style,
    pub active_tab_style: Style,
    pub mode_style: Style,
    pub left: Vec<StatusItem>,
    pub center: Vec<StatusItem>,
    pub right: Vec<StatusItem>,
    /// Number of Lua status item callbacks registered in `krax._status_fns`.
    pub lua_fn_count: usize,
    /// Whether `krax.status.tab_format` is set.
    pub has_tab_format: bool,
    /// Whether `krax.status.session_format` is set.
    pub has_session_format: bool,
    /// Show mode/message automatically in `right` when not placed explicitly.
    pub show_mode: bool,
    pub show_message: bool,
    pub interval_ms: u64,
}

impl StatusConfig {
    pub fn from_preset(preset: StatusPreset) -> Self {
        use StatusItem::Widget as W;
        use StatusWidget::*;

        let base = Style::fg(Color::Idx(7)).with_bg(Color::Default);
        match preset {
            StatusPreset::Default => StatusConfig {
                enabled: true,
                position: StatusPosition::Bottom,
                preset,
                style: base,
                fill: " ".into(),
                fill_style: None,
                padding: 0,
                border: None,
                separator: Segment::new(" ", base),
                tab_separator: Segment::new("", base),
                session_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(4)).bold(),
                tab_style: Style::fg(Color::Idx(8)),
                active_tab_style: Style::fg(Color::Idx(4)).bold(),
                mode_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(3)).bold(),
                left: vec![W(Session), W(Tabs)],
                center: Vec::new(),
                right: vec![W(Message), W(Mode), W(Clock)],
                lua_fn_count: 0,
                has_tab_format: false,
                has_session_format: false,
                show_mode: true,
                show_message: true,
                interval_ms: 1000,
            },
            StatusPreset::Pills => StatusConfig {
                enabled: true,
                position: StatusPosition::Bottom,
                preset,
                style: base,
                fill: " ".into(),
                fill_style: None,
                padding: 1,
                border: None,
                separator: Segment::new(" ", base),
                tab_separator: Segment::new(" ", base),
                session_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(4)).bold(),
                tab_style: Style::fg(Color::Idx(7)).with_bg(Color::Idx(8)),
                active_tab_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(4)).bold(),
                mode_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(3)).bold(),
                left: vec![W(Session), W(Cwd)],
                center: vec![W(Tabs)],
                right: vec![W(Message), W(Mode), W(Clock)],
                lua_fn_count: 0,
                has_tab_format: false,
                has_session_format: false,
                show_mode: true,
                show_message: true,
                interval_ms: 1000,
            },
            StatusPreset::Powerline => StatusConfig {
                enabled: true,
                position: StatusPosition::Bottom,
                preset,
                style: base,
                fill: " ".into(),
                fill_style: None,
                padding: 0,
                border: None,
                separator: Segment::new("", base),
                tab_separator: Segment::new("", base),
                session_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(4)).bold(),
                tab_style: Style::fg(Color::Idx(7)).with_bg(Color::Idx(8)),
                active_tab_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(6)).bold(),
                mode_style: Style::fg(Color::Idx(0)).with_bg(Color::Idx(3)).bold(),
                left: vec![W(Session), W(Tabs)],
                center: Vec::new(),
                right: vec![W(Message), W(Mode), W(Cwd), W(Clock)],
                lua_fn_count: 0,
                has_tab_format: false,
                has_session_format: false,
                show_mode: true,
                show_message: true,
                interval_ms: 1000,
            },
            StatusPreset::Minimal => StatusConfig {
                enabled: true,
                position: StatusPosition::Bottom,
                preset,
                style: base,
                fill: "─".into(),
                fill_style: Some(Style::fg(Color::Idx(8)).with_bg(Color::Default)),
                padding: 1,
                border: None,
                separator: Segment::new("  ", base),
                tab_separator: Segment::new(" ", base),
                session_style: Style::fg(Color::Idx(4)).bold(),
                tab_style: Style::fg(Color::Idx(8)),
                active_tab_style: Style::fg(Color::Idx(7)).bold(),
                mode_style: Style::fg(Color::Idx(3)).bold(),
                left: vec![W(Session)],
                center: vec![W(Tabs)],
                right: vec![W(Message), W(Mode), W(Clock)],
                lua_fn_count: 0,
                has_tab_format: false,
                has_session_format: false,
                show_mode: true,
                show_message: true,
                interval_ms: 1000,
            },
        }
    }

    /// Whether any Lua status callbacks need periodic evaluation.
    pub fn has_lua_fns(&self) -> bool {
        self.lua_fn_count > 0 || self.has_tab_format || self.has_session_format
    }

    /// Whether `widget` appears anywhere in `left`, `center`, or `right`.
    pub fn has_widget(&self, widget: StatusWidget) -> bool {
        self.left
            .iter()
            .chain(&self.center)
            .chain(&self.right)
            .any(|item| matches!(item, StatusItem::Widget(w) if *w == widget))
    }
}

impl Default for StatusConfig {
    fn default() -> Self {
        Self::from_preset(StatusPreset::Default)
    }
}

/// Whether a drag selects text even in a program that asked for the mouse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TakeDrag {
    Never,
    Always,
    /// Only in these programs, by process name.
    In(Vec<String>),
}

impl TakeDrag {
    pub fn applies(&self, process: &str) -> bool {
        match self {
            TakeDrag::Never => false,
            TakeDrag::Always => true,
            TakeDrag::In(names) => names.iter().any(|n| n == process),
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
    /// Drags that would go to a program select text instead; its clicks and
    /// wheel still reach it.
    pub take_drag: TakeDrag,
}

impl Default for SelectionConfig {
    fn default() -> Self {
        // forn's own selection colours.
        SelectionConfig {
            copy_on_select: true,
            bg: Color::Rgb(0x33, 0x46, 0x7c),
            fg: None,
            take_drag: TakeDrag::Never,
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

/// How a float comes and goes (`krax.animations.style`): the family's
/// transition style names, from kine (`rain`, `dissolve`, `fade`, `suction`,
/// `crt`, `origami`, `ember`, `vortex`); see [`terminal_style`].
pub use kine::config::AnimStyle;

/// The styles a float can open and close with: every open/close transition in
/// kine (`AnimStyle::TRANSITIONS`), excluding pulse-only styles (`shockwave`).
pub fn terminal_style(style: AnimStyle) -> bool {
    style.is_transition()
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
        // The family's timings (kine's, as 0xin uses): long enough to see
        // the rain fall.
        let shared = kine::config::AnimConfig::default();
        Animations {
            show: shared.open_ms,
            hide: shared.close_ms,
            style: shared.style,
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
    /// Ask before a key closes a pane, float or tab.
    pub confirm_close: bool,
    /// Accept kitty-graphics images from programs and show them (in
    /// terminals that support kitty graphics).
    pub images: bool,
    pub animations: Animations,
    pub selection: SelectionConfig,
    pub border: BorderConfig,
    pub status: StatusConfig,
    pub picker: PickerConfig,
    pub keys: HashMap<Chord, Binding>,
    /// What a binding does, in words, for the key menu: a config's `desc`,
    /// or where a Lua function is defined. Built-in actions describe
    /// themselves when they have none.
    pub key_desc: HashMap<Chord, String>,
    pub floats: BTreeMap<String, FloatSpec>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            shell: None,
            term: "xterm-256color".into(),
            scrollback: 10_000,
            mouse: true,
            confirm_close: false,
            images: true,
            animations: Animations::default(),
            selection: SelectionConfig::default(),
            border: BorderConfig::default(),
            status: StatusConfig::default(),
            picker: PickerConfig::default(),
            keys: default_keys(),
            key_desc: HashMap::new(),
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
    for (k, d) in [
        ("h", Dir::Left),
        ("j", Dir::Down),
        ("k", Dir::Up),
        ("l", Dir::Right),
        ("left", Dir::Left),
        ("down", Dir::Down),
        ("up", Dir::Up),
        ("right", Dir::Right),
    ] {
        bind(&mut m, &format!("ctrl+alt+shift+{k}"), Swap(d));
    }
    for (k, t) in [
        ("h", TabTarget::Prev),
        ("l", TabTarget::Next),
        ("left", TabTarget::Prev),
        ("right", TabTarget::Next),
        ("n", TabTarget::New),
    ] {
        bind(&mut m, &format!("ctrl+alt+{k}"), PaneToTab(t));
    }
    bind(&mut m, "alt+shift+t", Rotate);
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
    bind(&mut m, "alt+shift+d", SessionCd);
    bind(&mut m, "alt+(", SessionPrev);
    bind(&mut m, "alt+)", SessionNext);
    bind(&mut m, "alt+u", Scroll);
    bind(&mut m, "alt+g", Lock);
    bind(&mut m, "alt+d", Detach);
    bind(&mut m, "alt+?", Help);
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
        assert_eq!(get("alt+d"), Some(Binding::Action(Action::Detach)));
        assert_eq!(get("alt+q"), None, "detach moved to alt+d");
        assert_eq!(get("alt+?"), Some(Binding::Action(Action::Help)));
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
        assert_eq!(
            Action::from_parts("pane.to_tab", Some("new"), None),
            Ok(Action::PaneToTab(TabTarget::New))
        );
        assert_eq!(
            Action::from_parts("pane.to_tab", None, Some(2)),
            Ok(Action::PaneToTab(TabTarget::Index(2)))
        );
        assert!(Action::from_parts("pane.to_tab", None, None).is_err());
        assert!(Action::from_parts("pane.to_tab", None, Some(0)).is_err());
        assert!(Action::from_parts("focus", Some("sideways"), None).is_err());
        assert!(Action::from_parts("explode", None, None).is_err());
    }
}
