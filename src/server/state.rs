//! Everything the server knows: sessions, tabs, panes, floats and attached
//! clients. All of it is owned here and changed only through `State`
//! methods, so the Lua host (`krax.live`) and the socket API act on the same
//! data the keybindings do.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};

use super::copymode::Pos;
use super::dissolve::{Dir, Timeline};
use super::grid::{CursorState, Grid};
use super::images::{ClientImages, ImageIds};
use super::layout::{Node, PaneId, Rect, Sep, auto_axis, can_split};
use super::pty::{CellPx, DEFAULT_CELL, Env, PaneEnv, Pty, SpawnSpec};
use super::term::{Term, TermEffect};
use crate::config::{Animations, Config, FloatCwd, FloatSpec, StatusPosition, TabTarget};
use crate::keys::Mods;
use crate::proto::{HostColors, ServerMsg};

pub type SessionId = u32;
pub type TabId = u32;
pub type FloatId = u32;
pub type ClientId = u32;
pub type ConnId = u64;

pub struct Pane {
    pub pty: Pty,
    pub term: Term,
    /// Working directory reported by the shell (OSC 7), if any.
    pub osc_cwd: Option<String>,
    /// Where the pane was when its session's folder changed. Until it goes
    /// somewhere else, what is opened from it starts in the session's folder.
    pub left_behind: Option<PathBuf>,
    pub process: String,
    /// Exit code once the child has gone (for floats that stay open).
    pub exited: Option<i32>,
    /// When the PTY closed, while the child's exit status is still to come.
    pub hung_up: Option<Instant>,
}

impl Pane {
    pub fn cwd(&self) -> Option<PathBuf> {
        if let Some(c) = &self.osc_cwd {
            let path = c
                .strip_prefix("file://")
                .map(|rest| rest.find('/').map_or(rest, |i| &rest[i..]))
                .unwrap_or(c);
            let decoded = percent_decode(path);
            if Path::new(&decoded).is_dir() {
                return Some(PathBuf::from(decoded));
            }
        }
        self.pty.child_cwd()
    }
}

pub struct Tab {
    pub id: TabId,
    pub name: String,
    /// Follow the focused pane's process name until renamed.
    pub auto_name: bool,
    pub root: Node,
    pub focused: PaneId,
    pub last_focused: Option<PaneId>,
    pub zoomed: bool,
}

impl Tab {
    /// Take a pane out of the layout, handing focus on. False when it is the
    /// tab's only pane: the caller then drops the tab.
    pub fn take_pane(&mut self, id: PaneId) -> bool {
        if !self.root.remove(id) {
            return false;
        }
        if self.focused == id {
            self.focused = self
                .last_focused
                .filter(|p| self.root.contains(*p))
                .unwrap_or_else(|| self.root.panes()[0]);
        }
        self.last_focused = None;
        self.zoomed = false;
        true
    }
}

pub struct Float {
    pub id: FloatId,
    /// Config name (`krax.floats[name]`) or `float-<id>` for ad-hoc floats.
    pub name: String,
    /// Instance key: the working directory for `per_cwd` floats, else "".
    pub key: String,
    pub pane: PaneId,
    pub visible: bool,
    pub spec: FloatSpec,
    pub title: String,
    /// An API connection waiting for this float to exit (`krax float --wait`).
    pub waiter: Option<ConnId>,
    /// Dissolving in or out. A hidden float is still drawn while it
    /// dissolves out.
    pub anim: Option<Timeline>,
}

impl Float {
    /// Drawn this frame: shown, or still dissolving out.
    pub fn drawn(&self) -> bool {
        self.visible || self.anim.is_some_and(|a| a.dir == Dir::Out)
    }
}

/// A float that has closed, still dissolving: what it last showed.
pub struct Ghost {
    /// The session area it was taken in; a resize drops it.
    pub area: Rect,
    /// Where it was, in session coordinates.
    pub rect: Rect,
    pub cells: Grid,
    pub anim: Timeline,
}

pub struct Session {
    pub id: SessionId,
    pub name: String,
    pub cwd: PathBuf,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub last_tab: Option<usize>,
    /// Z-ordered: the last one is on top.
    pub floats: Vec<Float>,
    /// Focus is on this float (when visible) instead of the tiled layout.
    pub float_focus: Option<FloatId>,
    /// Closed floats still dissolving, drawn above the others.
    pub ghosts: Vec<Ghost>,
    pub created: u64,
    pub last_used: u64,
    /// Size of the pane area (excluding the status bar).
    pub cols: u16,
    pub rows: u16,
    /// What new panes inherit: the environment of the client that attached
    /// last. `None` falls back to the server's own.
    pub env: Option<Env>,
}

/// Variables that say how a client is connected rather than what it is
/// working on. A client that switches session brings these along.
const CONNECTION_VARS: [&str; 9] = [
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "SSH_TTY",
    "DBUS_SESSION_BUS_ADDRESS",
];

impl Session {
    /// Take over how `client` is connected, keeping the rest (PATH, a
    /// project's own variables).
    fn adopt_connection(&mut self, client: &Env) {
        let Some(env) = &self.env else {
            self.env = Some(client.clone());
            return;
        };
        let moves = |k: &str| CONNECTION_VARS.contains(&k);
        let kept = env.iter().filter(|(k, _)| !moves(k));
        let brought = client.iter().filter(|(k, _)| moves(k));
        self.env = Some(Env::new(kept.chain(brought).cloned().collect()));
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }
    pub fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }
    pub fn area(&self) -> Rect {
        Rect::new(0, 0, self.cols, self.rows)
    }
    pub fn focused_float(&self) -> Option<&Float> {
        let id = self.float_focus?;
        self.floats.iter().find(|f| f.id == id && f.visible)
    }
    pub fn focused_pane(&self) -> PaneId {
        match self.focused_float() {
            Some(f) => f.pane,
            None => self.tab().focused,
        }
    }

    /// Show or hide float `i`. Everything that reads `visible` — focus,
    /// input, the API — sees the change at once; the float then dissolves
    /// in or out, turning round from where it is if it was already going.
    pub fn set_float_visible(&mut self, i: usize, on: bool, anims: &Animations) {
        let Some(f) = self.floats.get_mut(i) else {
            return;
        };
        if f.visible == on {
            return;
        }
        f.visible = on;
        let (dir, ms) = if on {
            (Dir::In, anims.show)
        } else {
            (Dir::Out, anims.hide)
        };
        f.anim =
            (ms > 0 && f.spec.animate).then(|| Timeline::begin(dir, ms, f.anim, Instant::now()));
    }

    /// Hide every shown float except `keep`, so going from one float to
    /// another hides the one that was up. Returns the names of those hidden.
    pub fn hide_floats_except(&mut self, keep: Option<FloatId>, anims: &Animations) -> Vec<String> {
        let mut hidden = Vec::new();
        for i in 0..self.floats.len() {
            if self.floats[i].visible && Some(self.floats[i].id) != keep {
                self.set_float_visible(i, false, anims);
                hidden.push(self.floats[i].name.clone());
            }
        }
        if self.float_focus.is_some() && self.float_focus != keep {
            self.float_focus = None;
        }
        hidden
    }

    /// Whether anything in the session is dissolving.
    pub fn animating(&self) -> bool {
        !self.ghosts.is_empty() || self.floats.iter().any(|f| f.anim.is_some())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScrollState {
    pub pane: PaneId,
    /// Cursor position inside the pane viewport.
    pub row: u16,
    pub col: u16,
    /// Where a selection started, if there is one.
    pub anchor: Option<Pos>,
    /// Select whole lines.
    pub lines: bool,
    /// What was last searched for, and which way.
    pub query: Option<String>,
    pub backward: bool,
}

#[derive(Clone, Debug)]
pub enum PickerEntry {
    Session(SessionId),
    Tab(SessionId, usize),
}

#[derive(Clone, Debug)]
pub struct PickerState {
    pub entries: Vec<PickerEntry>,
    pub selected: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PromptKind {
    RenameTab,
    RenameSession(SessionId),
    /// A new folder for the session; relative ones start from this one.
    SessionCd(SessionId, PathBuf),
    NewSession,
    KillSession(SessionId),
    /// y closes the pane (or the float it is in).
    ClosePane(PaneId),
    CloseTab(TabId),
    /// Typing a search in scroll mode, which goes on afterwards.
    Search(ScrollState),
}

#[derive(Clone, Debug)]
pub struct PromptState {
    pub kind: PromptKind,
    pub label: String,
    pub input: String,
    /// Where to go back to when the prompt closes.
    pub back_to_picker: bool,
}

#[derive(Clone, Debug)]
pub enum Mode {
    Normal,
    Locked,
    Scroll(ScrollState),
    Picker(PickerState),
    Prompt(PromptState),
    /// The key menu (alt+?).
    Help(super::help::HelpState),
}

impl Mode {
    /// Scroll mode, also while a search is being typed in it, and the text
    /// searched for so far.
    pub fn scroll(&self) -> Option<(&ScrollState, Option<&str>)> {
        match self {
            Mode::Scroll(st) => Some((st, st.query.as_deref())),
            Mode::Prompt(PromptState {
                kind: PromptKind::Search(st),
                input,
                ..
            }) => Some((st, Some(input))),
            _ => None,
        }
    }
}

pub use crate::config::Segment;

/// Cached output of a client's Lua status callbacks (`left`/`center`/`right`
/// functions, `tab_format`, `session_format`).
#[derive(Clone, Debug, Default)]
pub struct StatusSnapshot {
    /// One entry per `StatusItem::Lua(idx)` registered in `krax._status_fns`.
    pub items: Vec<Vec<Segment>>,
    /// Per-tab formatted segments when `krax.status.tab_format` is set.
    pub tabs: Option<Vec<Vec<Segment>>>,
    /// Formatted session badge when `krax.status.session_format` is set.
    pub session: Option<Vec<Segment>>,
    /// Session/tab fingerprint when this snapshot was computed, so tab/zoom
    /// changes re-evaluate immediately without waiting for `STATUS_EVAL`.
    pub sig: u64,
}

pub struct Client {
    pub id: ClientId,
    pub conn: ConnId,
    pub session: SessionId,
    pub cols: u16,
    pub rows: u16,
    pub mode: Mode,
    pub prev: Option<Grid>,
    pub prev_cursor: Option<CursorState>,
    pub message: Option<(String, Instant)>,
    pub last_used: u64,
    pub title: String,
    /// Bytes to pass straight through before the next frame (OSC 52, bell…).
    pub passthrough: Vec<u8>,
    pub status: StatusSnapshot,
    /// Pane that received the last mouse press (drags go there too).
    pub mouse_pane: Option<PaneId>,
    pub mouse_buttons: u8,
    /// The pane a left-button selection is being dragged in.
    pub selecting: Option<PaneId>,
    /// A left press kept from its program until it's clear whether it is a
    /// click (then the program gets it) or a drag: the pane, and where.
    pub held_press: Option<(PaneId, u16, u16, Mods)>,
    /// The pane holding this client's selection, if any.
    pub selection: Option<PaneId>,
    /// The last left click — when, where, and how many in a row — for
    /// double and triple clicks.
    pub clicks: Option<(Instant, PaneId, u8)>,
    /// Status bar tab hit regions from the last frame: `(x0, x1, tab index)`.
    pub tab_hits: Vec<(u16, u16, usize)>,
    /// The client's terminal shows kitty graphics.
    pub graphics: bool,
    /// Its terminal's colours, for effects that blend them.
    pub colors: HostColors,
    /// Images its terminal holds.
    pub images: ClientImages,
    /// The environment it attached from.
    pub env: Option<Env>,
}

/// Work the Lua host has to do once the state is no longer borrowed.
#[derive(Clone, Debug)]
pub enum Job {
    Key { client: ClientId, index: usize },
    Event { name: &'static str, payload: Value },
    Reload { client: Option<ClientId> },
}

pub struct State {
    pub config: Config,
    pub server_name: String,
    pub socket_path: PathBuf,
    pub sessions: Vec<Session>,
    pub panes: HashMap<PaneId, Pane>,
    pub clients: BTreeMap<ClientId, Client>,
    next_id: u32,
    clock: u64,
    /// Attach-protocol messages for connections.
    pub outbox: Vec<(ConnId, ServerMsg)>,
    /// Delayed API replies (`float_open` with `wait`).
    pub api_replies: Vec<(ConnId, Value)>,
    pub jobs: Vec<Job>,
    /// Something visible changed; clients need a new frame.
    pub dirty: bool,
    /// Context for `krax.live` calls: the client a keybinding ran for.
    pub ctx_client: Option<ClientId>,
    /// Context for API calls made from inside a pane.
    pub ctx_session: Option<SessionId>,
    pub quit: bool,
    pub had_session: bool,
    /// Cell size in pixels that panes report to their programs: the most
    /// recently active client's.
    pub cell_px: CellPx,
    /// Server-wide ids for the images programs send.
    pub image_ids: ImageIds,
    /// The most recently attached client's terminal colours, which panes
    /// report to their programs (OSC 10/11/4).
    pub host_colors: Option<HostColors>,
    /// The text last copied in krax, for middle-click paste (krax can
    /// write the outer clipboard but not read it back).
    pub last_copy: Option<String>,
}

impl State {
    pub fn new(config: Config, server_name: String, socket_path: PathBuf) -> Self {
        State {
            config,
            server_name,
            socket_path,
            sessions: Vec::new(),
            panes: HashMap::new(),
            clients: BTreeMap::new(),
            next_id: 1,
            clock: 0,
            outbox: Vec::new(),
            api_replies: Vec::new(),
            jobs: Vec::new(),
            dirty: true,
            ctx_client: None,
            ctx_session: None,
            quit: false,
            had_session: false,
            cell_px: DEFAULT_CELL,
            image_ids: ImageIds::default(),
            host_colors: None,
            last_copy: None,
        }
    }

    /// Adopt a client's terminal colours, so programs asking for the
    /// background (buff, fex, editors) get the real one.
    pub fn set_host_colors(&mut self, colors: HostColors) {
        if colors == HostColors::default() || self.host_colors == Some(colors) {
            return;
        }
        self.host_colors = Some(colors);
        for p in self.panes.values_mut() {
            p.term.set_colors(&colors);
        }
    }

    /// Whether any float is dissolving.
    pub fn animating(&self) -> bool {
        self.sessions.iter().any(Session::animating)
    }

    /// Retire animations that have finished. Returns whether any are still
    /// running; one ending asks for a last, clean frame.
    pub fn tick_animations(&mut self, now: Instant) -> bool {
        let mut ended = false;
        let mut running = false;
        for s in &mut self.sessions {
            let area = s.area();
            let before = s.ghosts.len();
            s.ghosts
                .retain(|g| !g.anim.is_finished(now) && g.area == area);
            ended |= s.ghosts.len() != before;
            for f in &mut s.floats {
                if f.anim.is_some_and(|a| a.is_finished(now)) {
                    f.anim = None;
                    ended = true;
                }
            }
            running |= s.animating();
        }
        if ended {
            self.dirty = true;
        }
        running
    }

    /// Adopt a client's cell size; every pane is told so programs size
    /// images (and `CSI 16 t` answers) for the terminal actually showing them.
    pub fn set_cell_px(&mut self, w: u16, h: u16) {
        if w == 0 || h == 0 {
            return;
        }
        let cell = CellPx { w, h };
        if cell == self.cell_px {
            return;
        }
        self.cell_px = cell;
        for p in self.panes.values_mut() {
            let (cols, rows) = (p.term.cols(), p.term.rows());
            p.term.resize(cols, rows, cell);
            p.pty.resize(cols, rows, cell);
        }
        self.dirty = true;
    }

    pub fn next_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    // ------------------------------------------------------------ lookups

    pub fn session(&self, id: SessionId) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    pub fn session_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    pub fn session_by_name(&self, name: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.name == name)
    }

    /// The session whose folder is `dir`: the one named after it if there
    /// are more, else the one used last.
    pub fn session_in_dir(&self, dir: &Path) -> Option<SessionId> {
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let dir = real(dir);
        let name = crate::paths::session_name_for_dir(&dir);
        self.sessions
            .iter()
            .filter(|s| real(&s.cwd) == dir)
            .max_by_key(|s| (s.name == name, s.last_used))
            .map(|s| s.id)
    }

    /// Most recently used session, optionally skipping one.
    pub fn recent_session(&self, except: Option<SessionId>) -> Option<SessionId> {
        self.sessions
            .iter()
            .filter(|s| Some(s.id) != except)
            .max_by_key(|s| s.last_used)
            .map(|s| s.id)
    }

    /// Where a pane lives: its session, and the tab index or float id.
    pub fn locate(&self, pane: PaneId) -> Option<(SessionId, Loc)> {
        for s in &self.sessions {
            for (i, t) in s.tabs.iter().enumerate() {
                if t.root.contains(pane) {
                    return Some((s.id, Loc::Tab(i)));
                }
            }
            for f in &s.floats {
                if f.pane == pane {
                    return Some((s.id, Loc::Float(f.id)));
                }
            }
        }
        None
    }

    pub fn clients_of(&self, sid: SessionId) -> Vec<ClientId> {
        self.clients
            .values()
            .filter(|c| c.session == sid)
            .map(|c| c.id)
            .collect()
    }

    /// The session a `krax.live` / API call without an explicit selector
    /// means: the calling client's, the calling pane's, or the most recent.
    pub fn ctx_session_id(&self) -> Option<SessionId> {
        if let Some(c) = self.ctx_client.and_then(|c| self.clients.get(&c)) {
            return Some(c.session);
        }
        if let Some(s) = self.ctx_session.filter(|s| self.session(*s).is_some()) {
            return Some(s);
        }
        // The most recently active client's session, else the newest session.
        if let Some(c) = self.clients.values().max_by_key(|c| c.last_used) {
            return Some(c.session);
        }
        self.recent_session(None)
    }

    pub fn status_rows(&self) -> u16 {
        if !self.config.status.enabled {
            0
        } else if self.config.status.border.is_some() {
            2
        } else {
            1
        }
    }

    /// Row where the status bar itself is drawn, if enabled.
    pub fn status_row(&self, rows: u16) -> Option<u16> {
        if !self.config.status.enabled || rows == 0 {
            return None;
        }
        Some(if self.config.status.position == StatusPosition::Top {
            0
        } else {
            rows - 1
        })
    }

    /// Row where the optional status divider border is drawn.
    pub fn status_border_row(&self, rows: u16) -> Option<u16> {
        if !self.config.status.enabled || self.config.status.border.is_none() || rows < 3 {
            return None;
        }
        Some(if self.config.status.position == StatusPosition::Top {
            1
        } else {
            rows - 2
        })
    }

    /// Row where the pane area starts inside a client frame.
    pub fn area_y(&self) -> u16 {
        if self.config.status.enabled && self.config.status.position == StatusPosition::Top {
            self.status_rows()
        } else {
            0
        }
    }

    /// Lightweight fingerprint of a client's session/tabs state, so Lua
    /// `tab_format` / `session_format` re-evaluate immediately on switch/zoom.
    pub fn status_sig(&self, cid: ClientId) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        let Some(c) = self.clients.get(&cid) else {
            return 0;
        };
        c.session.hash(&mut h);
        if let Some(s) = self.session(c.session) {
            s.name.hash(&mut h);
            s.active.hash(&mut h);
            s.tabs.len().hash(&mut h);
            for t in &s.tabs {
                t.name.hash(&mut h);
                t.zoomed.hash(&mut h);
                t.root.panes().len().hash(&mut h);
            }
        }
        h.finish()
    }

    // ------------------------------------------------------------- panes

    pub fn spawn_pane(
        &mut self,
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        session_name: &str,
        cols: u16,
        rows: u16,
        pane_env: PaneEnv,
    ) -> Result<PaneId, String> {
        let id = self.next_id();
        let cols = cols.max(2);
        let rows = rows.max(1);
        let socket = self.socket_path.to_string_lossy().into_owned();
        let mut env = vec![
            ("TERM".to_string(), self.config.term.clone()),
            ("COLORTERM".to_string(), "truecolor".to_string()),
            ("TERM_PROGRAM".to_string(), "krax".to_string()),
            (
                "TERM_PROGRAM_VERSION".to_string(),
                env!("CARGO_PKG_VERSION").to_string(),
            ),
            (
                "KRAX".to_string(),
                format!("{socket},{}", std::process::id()),
            ),
            ("KRAX_SOCKET".to_string(), socket),
            ("KRAX_SERVER".to_string(), self.server_name.clone()),
            ("KRAX_SESSION".to_string(), session_name.to_string()),
            ("KRAX_PANE".to_string(), id.to_string()),
        ];
        env.retain(|(k, _)| !pane_env.vars.contains_key(k));
        env.extend(pane_env.vars);
        let cwd = cwd.filter(|p| p.is_dir());
        let spec = SpawnSpec {
            argv,
            cwd,
            env,
            base_env: pane_env.base,
        };
        let pty = Pty::spawn(&spec, cols, rows, self.cell_px)
            .map_err(|e| format!("spawn failed: {e}"))?;
        let mut term = Term::new(
            cols,
            rows,
            self.config.scrollback,
            self.cell_px,
            self.config.images,
        )?;
        if let Some(colors) = &self.host_colors {
            term.set_colors(colors);
        }
        let process = spec.argv[0].rsplit('/').next().unwrap_or("").to_string();
        self.panes.insert(
            id,
            Pane {
                pty,
                term,
                osc_cwd: None,
                left_behind: None,
                process,
                exited: None,
                hung_up: None,
            },
        );
        Ok(id)
    }

    fn resize_pane(&mut self, id: PaneId, cols: u16, rows: u16) {
        if let Some(p) = self.panes.get_mut(&id) {
            let cols = cols.max(2);
            let rows = rows.max(1);
            if p.term.cols() != cols || p.term.rows() != rows {
                p.term.resize(cols, rows, self.cell_px);
                p.pty.resize(cols, rows, self.cell_px);
            }
        }
    }

    /// Feed bytes read from a pane's PTY into its terminal.
    pub fn pane_output(&mut self, id: PaneId, bytes: &[u8]) {
        let effects = {
            let Some(p) = self.panes.get_mut(&id) else {
                return;
            };
            p.term.write(bytes);
            p.term.drain_effects()
        };
        let mut events = Vec::new();
        for e in effects {
            match e {
                TermEffect::PtyWrite(b) => {
                    if let Some(p) = self.panes.get_mut(&id) {
                        p.pty.write(&b);
                    }
                }
                TermEffect::Title(t) => events.push(("title", json!({ "pane": id, "title": t }))),
                TermEffect::Pwd(c) => {
                    if let Some(p) = self.panes.get_mut(&id) {
                        p.osc_cwd = Some(c.clone());
                    }
                    events.push(("cwd", json!({ "pane": id, "cwd": c })));
                }
                TermEffect::Bell => {
                    self.passthrough_for_pane(id, b"\x07");
                    events.push(("bell", json!({ "pane": id })));
                }
                TermEffect::Clipboard(text) => {
                    let seq = format!("\x1b]52;c;{}\x07", base64(text.as_bytes()));
                    self.passthrough_for_pane(id, seq.as_bytes());
                }
                TermEffect::Notify { title, body } => {
                    let seq = format!(
                        "\x1b]777;notify;{};{}\x07",
                        strip_osc(&title),
                        strip_osc(&body)
                    );
                    self.passthrough_for_pane(id, seq.as_bytes());
                    let msg = if title.is_empty() {
                        body
                    } else {
                        format!("{title}: {body}")
                    };
                    self.notify_pane_session(id, msg);
                }
            }
        }
        for (name, payload) in events {
            self.jobs.push(Job::Event { name, payload });
        }
        self.dirty = true;
    }

    fn passthrough_for_pane(&mut self, pane: PaneId, bytes: &[u8]) {
        let Some((sid, _)) = self.locate(pane) else {
            return;
        };
        for c in self.clients.values_mut() {
            if c.session == sid {
                c.passthrough.extend_from_slice(bytes);
            }
        }
        self.dirty = true;
    }

    fn notify_pane_session(&mut self, pane: PaneId, msg: String) {
        if let Some((sid, _)) = self.locate(pane) {
            for cid in self.clients_of(sid) {
                self.set_message(cid, msg.clone());
            }
        }
    }

    pub fn set_message(&mut self, client: ClientId, msg: impl Into<String>) {
        if let Some(c) = self.clients.get_mut(&client) {
            c.message = Some((msg.into(), Instant::now()));
            self.dirty = true;
        }
    }

    /// A pane's child exited or its PTY closed.
    pub fn pane_exited(&mut self, id: PaneId, code: i32) {
        let Some((sid, loc)) = self.locate(id) else {
            self.panes.remove(&id);
            return;
        };
        self.jobs.push(Job::Event {
            name: "pane_exit",
            payload: json!({ "pane": id, "code": code }),
        });
        match loc {
            Loc::Float(fid) => {
                let keep_open = self
                    .session(sid)
                    .and_then(|s| s.floats.iter().find(|f| f.id == fid))
                    .is_some_and(|f| !f.spec.close_on_exit && f.waiter.is_none());
                if keep_open {
                    if let Some(p) = self.panes.get_mut(&id) {
                        p.exited = Some(code);
                        p.hung_up = None;
                        p.pty.mark_reaped();
                    }
                    self.dirty = true;
                    return;
                }
                self.remove_float(sid, fid, Some(code));
            }
            Loc::Tab(ti) => {
                self.panes.remove(&id);
                let Some(s) = self.session_mut(sid) else {
                    return;
                };
                if s.tabs[ti].take_pane(id) {
                    self.relayout(sid);
                } else {
                    // Last pane of the tab.
                    self.remove_tab(sid, ti);
                }
            }
        }
        self.dirty = true;
    }

    pub fn remove_float(&mut self, sid: SessionId, fid: FloatId, code: Option<i32>) {
        let Some(s) = self.session_mut(sid) else {
            return;
        };
        let Some(i) = s.floats.iter().position(|f| f.id == fid) else {
            return;
        };
        let anims = self.config.animations.clone();
        let ghost = self.ghost_of(sid, i, &anims);
        let Some(s) = self.session_mut(sid) else {
            return;
        };
        let f = s.floats.remove(i);
        if s.float_focus == Some(fid) {
            s.float_focus = None;
        }
        s.ghosts.extend(ghost);
        self.panes.remove(&f.pane);
        if let Some(conn) = f.waiter {
            self.api_replies
                .push((conn, crate::proto::api_ok(vec![json!(code.unwrap_or(0))])));
        }
        self.dirty = true;
    }

    pub fn remove_tab(&mut self, sid: SessionId, ti: usize) {
        let Some(s) = self.session_mut(sid) else {
            return;
        };
        if ti >= s.tabs.len() {
            return;
        }
        let tab = s.tabs.remove(ti);
        let panes = tab.root.panes();
        if s.tabs.is_empty() {
            for p in panes {
                self.panes.remove(&p);
            }
            self.remove_session(sid);
            return;
        }
        if s.active >= ti && s.active > 0 {
            s.active -= 1;
        }
        s.last_tab = None;
        s.active = s.active.min(s.tabs.len() - 1);
        for p in panes {
            self.panes.remove(&p);
        }
        self.dirty = true;
    }

    /// Remove a session and everything in it. Its clients leave krax rather
    /// than land in some other session: closing the last shell means "I'm
    /// done", the way it does in a plain terminal.
    pub fn remove_session(&mut self, sid: SessionId) {
        let Some(i) = self.sessions.iter().position(|s| s.id == sid) else {
            return;
        };
        let s = self.sessions.remove(i);
        for t in &s.tabs {
            for p in t.root.panes() {
                self.panes.remove(&p);
            }
        }
        for f in &s.floats {
            self.panes.remove(&f.pane);
            if let Some(conn) = f.waiter {
                self.api_replies
                    .push((conn, crate::proto::api_ok(vec![json!(129)])));
            }
        }
        self.jobs.push(Job::Event {
            name: "session_closed",
            payload: json!({ "session": s.name }),
        });
        for cid in self.clients_of(sid) {
            if let Some(c) = self.clients.remove(&cid) {
                self.outbox.push((
                    c.conn,
                    ServerMsg::Exit {
                        message: format!("[exited from session {}]", s.name),
                        code: 0,
                    },
                ));
            }
        }
        self.dirty = true;
    }

    // ---------------------------------------------------------- sessions

    pub fn unique_session_name(&self, base: &str) -> String {
        if self.session_by_name(base).is_none() {
            return base.to_string();
        }
        (2..)
            .map(|n| format!("{base}-{n}"))
            .find(|n| self.session_by_name(n).is_none())
            .expect("an unused name exists")
    }

    pub fn new_session(
        &mut self,
        name: Option<String>,
        cwd: Option<PathBuf>,
        command: Option<Vec<String>>,
        cols: u16,
        rows: u16,
        env: Option<Env>,
    ) -> Result<SessionId, String> {
        let cwd = cwd
            .filter(|p| p.is_dir())
            .or_else(|| std::env::var("HOME").ok().map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("/"));
        let name = match name {
            Some(n) => {
                let n = crate::paths::sanitize_name(&n);
                if self.session_by_name(&n).is_some() {
                    return Err(format!("duplicate session: {n}"));
                }
                n
            }
            None => self.unique_session_name(&crate::paths::session_name_for_dir(&cwd)),
        };
        let rows = rows.saturating_sub(self.status_rows()).max(1);
        let argv = command
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| self.config.shell_argv());
        let pane = self.spawn_pane(
            argv,
            Some(cwd.clone()),
            &name,
            cols,
            rows,
            env.clone().into(),
        )?;
        let id = self.next_id();
        let tab_id = self.next_id();
        let now = self.tick();
        let process = self.panes[&pane].process.clone();
        self.sessions.push(Session {
            id,
            name: name.clone(),
            cwd,
            tabs: vec![Tab {
                id: tab_id,
                name: process,
                auto_name: true,
                root: Node::Leaf(pane),
                focused: pane,
                last_focused: None,
                zoomed: false,
            }],
            active: 0,
            last_tab: None,
            floats: Vec::new(),
            float_focus: None,
            ghosts: Vec::new(),
            created: unix_now(),
            last_used: now,
            cols: cols.max(2),
            rows,
            env,
        });
        self.had_session = true;
        self.jobs.push(Job::Event {
            name: "session_created",
            payload: json!({ "session": name }),
        });
        self.dirty = true;
        Ok(id)
    }

    pub fn rename_session(&mut self, sid: SessionId, name: &str) -> Result<String, String> {
        let name = crate::paths::sanitize_name(name);
        if self.sessions.iter().any(|s| s.name == name && s.id != sid) {
            return Err(format!("duplicate session: {name}"));
        }
        let s = self.session_mut(sid).ok_or("no such session")?;
        s.name = name.clone();
        self.dirty = true;
        Ok(name)
    }

    /// Make `dir` the session's folder. Running programs stay where they are;
    /// what is opened from now on starts there, also from a pane that is
    /// still in an old folder.
    pub fn chdir_session(&mut self, sid: SessionId, dir: &Path) -> Result<PathBuf, String> {
        if !dir.is_absolute() {
            return Err(format!("{} is not an absolute path", dir.display()));
        }
        let dir = dir
            .canonicalize()
            .map_err(|e| format!("cannot open {}: {e}", dir.display()))?;
        if !dir.is_dir() {
            return Err(format!("{} is not a folder", dir.display()));
        }
        let s = self.session_mut(sid).ok_or("no such session")?;
        s.cwd = dir.clone();
        let mut panes: Vec<PaneId> = s.tabs.iter().flat_map(|t| t.root.panes()).collect();
        panes.extend(s.floats.iter().map(|f| f.pane));
        for id in panes {
            if let Some(p) = self.panes.get_mut(&id) {
                p.left_behind = p.cwd();
            }
        }
        self.dirty = true;
        Ok(dir)
    }

    /// Where something opened from `pane` starts: the pane's own directory,
    /// or the session's if the pane was left behind when that changed.
    pub fn start_dir(&self, sid: SessionId, pane: PaneId) -> Option<PathBuf> {
        let s = self.session(sid)?;
        self.panes
            .get(&pane)
            .and_then(|p| p.cwd().filter(|c| p.left_behind.as_ref() != Some(c)))
            .or_else(|| Some(s.cwd.clone()))
    }

    pub fn new_tab(&mut self, sid: SessionId, cwd: Option<PathBuf>) -> Result<(), String> {
        let (name, cols, rows, scwd, env) = {
            let s = self.session(sid).ok_or("no such session")?;
            (s.name.clone(), s.cols, s.rows, s.cwd.clone(), s.env.clone())
        };
        let argv = self.config.shell_argv();
        let pane = self.spawn_pane(argv, cwd.or(Some(scwd)), &name, cols, rows, env.into())?;
        let tab_id = self.next_id();
        let process = self.panes[&pane].process.clone();
        let s = self.session_mut(sid).ok_or("no such session")?;
        s.tabs.insert(
            s.active + 1,
            Tab {
                id: tab_id,
                name: process,
                auto_name: true,
                root: Node::Leaf(pane),
                focused: pane,
                last_focused: None,
                zoomed: false,
            },
        );
        s.last_tab = Some(s.active);
        s.active += 1;
        s.float_focus = None;
        self.dirty = true;
        Ok(())
    }

    /// Move the focused pane to another tab of its session and follow it
    /// there. Its program never notices more than a resize. A tab left empty
    /// goes away.
    pub fn move_pane_to_tab(&mut self, sid: SessionId, to: TabTarget) -> Result<(), String> {
        let tab_id = self.next_id();
        let s = self.session_mut(sid).ok_or("no such session")?;
        if s.focused_float().is_some() {
            return Err("a float has focus".into());
        }
        let (from, n, area) = (s.active, s.tabs.len(), s.area());
        let pane = s.tab().focused;
        let alone = s.tab().root == Node::Leaf(pane);
        let to = match to {
            TabTarget::New if alone => return Err("already in a tab of its own".into()),
            TabTarget::New => None,
            TabTarget::Index(i) if i > n => return Err(format!("no tab {i}")),
            TabTarget::Index(i) => Some(i - 1),
            TabTarget::Prev => Some((from + n - 1) % n),
            TabTarget::Next => Some((from + 1) % n),
        };
        if to == Some(from) {
            return Err(if n == 1 {
                "no other tab"
            } else {
                "already there"
            }
            .into());
        }
        // Check for room before touching anything.
        let split = match to {
            Some(i) => {
                let t = &s.tabs[i];
                let (rects, _) = tab_rects(t, area, false);
                let r = rects
                    .iter()
                    .find(|(id, _)| *id == t.focused)
                    .map(|(_, r)| *r)
                    .ok_or("focused pane has no place")?;
                let axis = auto_axis(r);
                if !can_split(r, axis) {
                    return Err("no room in that tab".into());
                }
                Some((i, axis))
            }
            None => None,
        };
        let left_empty = !s.tabs[from].take_pane(pane);
        match split {
            Some((i, axis)) => {
                let t = &mut s.tabs[i];
                let target = t.focused;
                t.root.split(target, pane, axis);
                t.last_focused = Some(target);
                t.focused = pane;
                t.zoomed = false;
                s.active = i;
                s.last_tab = Some(from);
                if left_empty {
                    s.tabs.remove(from);
                    s.last_tab = None;
                    if i > from {
                        s.active -= 1;
                    }
                }
            }
            None => {
                s.tabs.insert(
                    from + 1,
                    Tab {
                        id: tab_id,
                        name: String::new(),
                        auto_name: true,
                        root: Node::Leaf(pane),
                        focused: pane,
                        last_focused: None,
                        zoomed: false,
                    },
                );
                s.active = from + 1;
                s.last_tab = Some(from);
            }
        }
        self.refresh_names();
        self.relayout(sid);
        Ok(())
    }

    pub fn select_tab(&mut self, sid: SessionId, index: usize) -> bool {
        let Some(s) = self.session_mut(sid) else {
            return false;
        };
        if index >= s.tabs.len() {
            return false;
        }
        if index != s.active {
            s.last_tab = Some(s.active);
            s.active = index;
        }
        s.float_focus = None;
        self.dirty = true;
        true
    }

    /// Move a client to another session.
    pub fn switch_client(&mut self, cid: ClientId, sid: SessionId) {
        let now = self.tick();
        let (old, env) = match self.clients.get_mut(&cid) {
            Some(c) => {
                let old = c.session;
                c.session = sid;
                c.mode = Mode::Normal;
                c.last_used = now;
                (old, c.env.clone())
            }
            None => return,
        };
        if let Some(s) = self.session_mut(sid) {
            s.last_used = now;
            if let Some(env) = env {
                s.adopt_connection(&env);
            }
        }
        self.resize_session(old);
        self.resize_session(sid);
        self.dirty = true;
    }

    // ------------------------------------------------------------ layout

    /// Recompute a session's size from its attached clients and relayout.
    pub fn resize_session(&mut self, sid: SessionId) {
        let status = self.status_rows();
        let sizes: Vec<(u16, u16)> = self
            .clients
            .values()
            .filter(|c| c.session == sid)
            .map(|c| (c.cols, c.rows.saturating_sub(status)))
            .collect();
        if let Some(s) = self.session_mut(sid)
            && !sizes.is_empty()
        {
            s.cols = sizes.iter().map(|z| z.0).min().unwrap_or(80).max(2);
            s.rows = sizes.iter().map(|z| z.1).min().unwrap_or(24).max(1);
        }
        self.relayout(sid);
    }

    /// Resize every pane of a session to its current rectangle.
    pub fn relayout(&mut self, sid: SessionId) {
        let Some(s) = self.session(sid) else { return };
        let area = s.area();
        let mut sizes: Vec<(PaneId, u16, u16)> = Vec::new();
        for t in &s.tabs {
            if t.zoomed {
                sizes.push((t.focused, area.w, area.h));
                for p in t.root.panes() {
                    if p != t.focused {
                        // Keep hidden panes at their unzoomed size.
                        let (rects, _) = tab_rects(t, area, false);
                        if let Some((_, r)) = rects.iter().find(|(id, _)| *id == p) {
                            sizes.push((p, r.w, r.h));
                        }
                    }
                }
            } else {
                let (rects, _) = tab_rects(t, area, false);
                sizes.extend(rects.iter().map(|(id, r)| (*id, r.w, r.h)));
            }
        }
        for f in &s.floats {
            let r = float_rect(&f.spec, area);
            sizes.push((f.pane, r.w.saturating_sub(2), r.h.saturating_sub(2)));
        }
        for (id, w, h) in sizes {
            self.resize_pane(id, w, h);
        }
        self.dirty = true;
    }

    // ------------------------------------------------------------ floats

    /// Show, focus, hide or spawn a named float according to toggle rules.
    pub fn float_toggle(
        &mut self,
        sid: SessionId,
        name: &str,
        mode: FloatOp,
    ) -> Result<bool, String> {
        let spec = match self.config.floats.get(name) {
            Some(spec) => spec.clone(),
            None => {
                // Ad-hoc floats can be toggled by name too.
                let s = self.session(sid).ok_or("no such session")?;
                match s.floats.iter().find(|f| f.name == name) {
                    Some(f) => f.spec.clone(),
                    None => return Err(format!("no float named '{name}'")),
                }
            }
        };
        let mut cwd = self.float_cwd(sid, &spec);
        if spec.per_git {
            cwd = cwd.map(|dir| git_root(&dir).unwrap_or(dir));
        }
        let key = if spec.per_cwd || spec.per_git {
            cwd.as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let anims = self.config.animations.clone();
        let s = self.session_mut(sid).ok_or("no such session")?;
        let found = s.floats.iter().position(|f| f.name == name && f.key == key);
        let mut hidden = Vec::new();
        match found {
            Some(i) => {
                let id = s.floats[i].id;
                let visible = s.floats[i].visible;
                let focused = s.float_focus == Some(id);
                match mode {
                    FloatOp::Hide => {
                        s.set_float_visible(i, false, &anims);
                        if focused {
                            s.float_focus = None;
                        }
                    }
                    FloatOp::Toggle if visible && focused => {
                        s.set_float_visible(i, false, &anims);
                        s.float_focus = None;
                    }
                    FloatOp::Toggle | FloatOp::Show => {
                        // One float at a time: the one that was up goes.
                        hidden = s.hide_floats_except(Some(id), &anims);
                        let f = s.floats.remove(i);
                        s.floats.push(f);
                        let top = s.floats.len() - 1;
                        s.set_float_visible(top, true, &anims);
                        s.float_focus = Some(id);
                    }
                }
                let shown = s.floats.iter().any(|f| f.id == id && f.visible);
                self.float_hide_events(hidden);
                self.jobs.push(Job::Event {
                    name: if shown { "float_show" } else { "float_hide" },
                    payload: json!({ "float": name }),
                });
                self.dirty = true;
                Ok(shown)
            }
            None => {
                if mode == FloatOp::Hide {
                    return Ok(false);
                }
                hidden = s.hide_floats_except(None, &anims);
                self.float_hide_events(hidden);
                self.open_float(sid, name.to_string(), key, spec, cwd, None)?;
                Ok(true)
            }
        }
    }

    /// Tell the config about floats that were hidden to make way.
    pub fn float_hide_events(&mut self, names: Vec<String>) {
        for name in names {
            self.jobs.push(Job::Event {
                name: "float_hide",
                payload: json!({ "float": name }),
            });
        }
    }

    pub fn float_cwd(&self, sid: SessionId, spec: &FloatSpec) -> Option<PathBuf> {
        let s = self.session(sid)?;
        match &spec.cwd {
            FloatCwd::Pane => {
                // The tiled pane's directory, even when a float has focus.
                self.start_dir(sid, s.tab().focused)
            }
            FloatCwd::Session => Some(s.cwd.clone()),
            FloatCwd::Path(p) => Some(PathBuf::from(expand_home(p))),
        }
    }

    pub fn open_float(
        &mut self,
        sid: SessionId,
        name: String,
        key: String,
        spec: FloatSpec,
        cwd: Option<PathBuf>,
        waiter: Option<ConnId>,
    ) -> Result<FloatId, String> {
        let (sname, area, env) = {
            let s = self.session(sid).ok_or("no such session")?;
            (s.name.clone(), s.area(), s.env.clone())
        };
        let r = float_rect(&spec, area);
        let argv = spec
            .command
            .clone()
            .unwrap_or_else(|| self.config.shell_argv());
        let pane = self.spawn_pane(
            argv,
            cwd,
            &sname,
            r.w.saturating_sub(2),
            r.h.saturating_sub(2),
            PaneEnv {
                base: env,
                vars: spec.env.clone(),
            },
        )?;
        let id = self.next_id();
        let title = spec.title.clone().unwrap_or_else(|| name.clone());
        let anims = self.config.animations.clone();
        let s = self.session_mut(sid).ok_or("no such session")?;
        for j in 0..s.floats.len() {
            if s.floats[j].name == name {
                s.set_float_visible(j, false, &anims);
            }
        }
        s.floats.push(Float {
            id,
            name: name.clone(),
            key,
            pane,
            visible: false,
            spec,
            title,
            waiter,
            anim: None,
        });
        let top = s.floats.len() - 1;
        s.set_float_visible(top, true, &anims);
        s.float_focus = Some(id);
        self.jobs.push(Job::Event {
            name: "float_show",
            payload: json!({ "float": name }),
        });
        self.dirty = true;
        Ok(id)
    }

    pub fn hide_all_floats(&mut self, sid: SessionId) {
        let anims = self.config.animations.clone();
        if let Some(s) = self.session_mut(sid) {
            for i in 0..s.floats.len() {
                s.set_float_visible(i, false, &anims);
            }
            s.float_focus = None;
        }
        self.dirty = true;
    }

    /// Refresh tab auto-names and process names (status tick).
    pub fn refresh_names(&mut self) {
        let mut changed = false;
        for p in self.panes.values_mut() {
            if let Some(name) = p.pty.foreground_name()
                && name != p.process
            {
                p.process = name;
                changed = true;
            }
            // It went somewhere: from now on its own folder counts, also if
            // it comes back.
            if p.left_behind.is_some() && p.cwd() != p.left_behind {
                p.left_behind = None;
            }
        }
        for s in self.sessions.iter_mut() {
            for t in s.tabs.iter_mut() {
                if t.auto_name
                    && let Some(p) = self.panes.get(&t.focused)
                    && t.name != p.process
                {
                    t.name = p.process.clone();
                    changed = true;
                }
            }
        }
        if changed {
            self.dirty = true;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loc {
    Tab(usize),
    Float(FloatId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatOp {
    Toggle,
    Show,
    Hide,
}

/// Pane rectangles and separators for a tab (zoom shows only the focused pane).
pub fn tab_rects(t: &Tab, area: Rect, honour_zoom: bool) -> (Vec<(PaneId, Rect)>, Vec<Sep>) {
    if honour_zoom && t.zoomed {
        return (vec![(t.focused, area)], Vec::new());
    }
    let mut panes = Vec::new();
    let mut seps = Vec::new();
    t.root.layout(area, &mut panes, &mut seps);
    (panes, seps)
}

/// A float's outer rectangle (border included) inside the session area.
pub fn float_rect(spec: &FloatSpec, area: Rect) -> Rect {
    let w = ((area.w as u32 * spec.width.clamp(10, 100) as u32) / 100) as u16;
    let h = ((area.h as u32 * spec.height.clamp(10, 100) as u32) / 100) as u16;
    let w = w.clamp(area.w.min(8), area.w);
    let h = h.clamp(area.h.min(4), area.h);
    let free_x = area.w - w;
    let free_y = area.h - h;
    let x = match spec.x {
        Some(p) => (free_x as u32 * p.min(100) as u32 / 100) as u16,
        None => free_x / 2,
    };
    let y = match spec.y {
        Some(p) => (free_y as u32 * p.min(100) as u32 / 100) as u16,
        None => free_y / 2,
    };
    Rect::new(area.x + x, area.y + y, w, h)
}

/// The working tree a directory is in: the nearest one up that has a `.git`.
/// That is a file in a worktree or submodule, which count as their own.
fn git_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|d| d.join(".git").exists())
        .map(Path::to_path_buf)
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn expand_home(p: &str) -> String {
    if p == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return home;
    }
    if let Some(rest) = p.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}/{rest}");
    }
    p.to_string()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn strip_osc(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && *c != ';').collect()
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"hello world"), "aGVsbG8gd29ybGQ=");
    }

    #[test]
    fn float_rect_is_centered_and_clamped() {
        let spec = FloatSpec {
            width: 50,
            height: 50,
            ..Default::default()
        };
        let r = float_rect(&spec, Rect::new(0, 0, 100, 40));
        assert_eq!(r, Rect::new(25, 10, 50, 20));
        let spec = FloatSpec {
            width: 100,
            height: 100,
            x: Some(0),
            y: Some(100),
            ..Default::default()
        };
        let r = float_rect(&spec, Rect::new(0, 0, 10, 5));
        assert_eq!(r, Rect::new(0, 0, 10, 5));
    }

    #[test]
    fn osc7_cwd_is_decoded() {
        assert_eq!(percent_decode("/tmp/a%20b"), "/tmp/a b");
    }
}
