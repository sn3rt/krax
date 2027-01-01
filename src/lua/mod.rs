//! The embedded Lua 5.4 host.
//!
//! Registration style (see the `lua-config-api` conventions shared with forn):
//! - `package.loaded.krax` is parked before `init.lua` runs;
//! - settings are assigned onto `krax.*`, a missing key means "unset";
//! - behaviour is registered: keyed `krax.keys[chord]`, `krax.floats[name]`,
//!   repeatable `krax.on.<event>(fn)`;
//! - `init.lua` returns nothing; a raise while loading it is fatal and names
//!   file and line; plugin and handler raises are reported and survived;
//! - plugins come from a neovim-style runtimepath, loaded as text only.

pub mod runtimepath;

use std::cell::RefCell;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use mlua::chunk::ChunkMode;
use mlua::{Function, Lua, LuaSerdeExt, MultiValue, Table, UserData, UserDataMethods, Value};
use serde_json::Value as Json;

use crate::config::{
    Action, AnimStyle, Animations, Binding, Config, FloatCwd, FloatSpec, PickerConfig, Segment,
    SelectionConfig, StatusBorder, StatusConfig, StatusItem, StatusPosition, StatusPreset,
    StatusWidget, TakeDrag,
};
use crate::keys::Chord;
use crate::server::api::REMOTE_VERBS;
use crate::server::grid::{Color, Style, attr};
use crate::server::state::{ClientId, State, StatusSnapshot};
use runtimepath::{RuntimePath, default_builtin_runtime, default_config_dir};

const PRELUDE: &str = include_str!("prelude.lua");

/// Top-level keys a config may set on `krax` (anything else draws a warning).
const KNOWN_KEYS: &[&str] = &[
    "shell",
    "term",
    "scrollback",
    "mouse",
    "confirm_close",
    "images",
    "animations",
    "selection",
    "border",
    "status",
    "picker",
    "keys",
    "floats",
    "on",
    "action",
    "live",
    "fs",
    "stream",
];

pub struct LuaHost {
    lua: Lua,
    state: Rc<RefCell<State>>,
    pub config_path: Option<PathBuf>,
    pub no_plugins: bool,
    /// Non-fatal problems found while loading (bad chords, unknown keys).
    pub warnings: Vec<String>,
}

fn lua_err(e: mlua::Error) -> String {
    e.to_string()
}

impl LuaHost {
    /// Load `explicit` (or `~/.config/krax/init.lua` when present) plus
    /// runtimepath plugins, and resolve the result into a [`Config`].
    pub fn load(
        state: Rc<RefCell<State>>,
        explicit: Option<&Path>,
        no_plugins: bool,
        socket_path: Option<&Path>,
    ) -> Result<(LuaHost, Config), String> {
        let (config_dir, config_path) = match explicit {
            Some(p) => {
                let dir = p
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(default_config_dir);
                (dir, Some(p.to_path_buf()))
            }
            None => {
                let dir = default_config_dir();
                let init = dir.join("init.lua");
                let path = init.is_file().then_some(init);
                (dir, path)
            }
        };

        let config_dir = std::path::absolute(&config_dir).unwrap_or(config_dir);
        let lua = Lua::new();
        let rtp = RuntimePath::discover(&config_dir, default_builtin_runtime().as_deref());
        // Lua also looks in the current directory by default, which can be any
        // project krax happens to be started in: only absolute places stay.
        let package: Table = lua.globals().get("package").map_err(lua_err)?;
        for (key, ours) in [("path", rtp.lua_package_path()), ("cpath", String::new())] {
            let current: String = package.get(key).unwrap_or_default();
            let places: Vec<&str> = ours
                .split(';')
                .chain(current.split(';'))
                .filter(|p| p.starts_with('/'))
                .collect();
            package.set(key, places.join(";")).map_err(lua_err)?;
        }

        build_module(&lua, &state, socket_path).map_err(lua_err)?;

        if let Some(path) = &config_path {
            let src = fs::read_to_string(path)
                .map_err(|e| format!("cannot read config '{}': {e}", path.display()))?;
            lua.load(&src)
                .set_name(format!("@{}", path.display()))
                .set_mode(ChunkMode::Text)
                .exec()
                .map_err(|e| format!("config error in {}:\n{e}", path.display()))?;
        }

        let mut warnings = Vec::new();
        if !no_plugins {
            for plugin in rtp.plugin_files() {
                let result = fs::read_to_string(&plugin)
                    .map_err(|e| e.to_string())
                    .and_then(|src| {
                        lua.load(&src)
                            .set_name(format!("@{}", plugin.display()))
                            .set_mode(ChunkMode::Text)
                            .exec()
                            .map_err(lua_err)
                    });
                if let Err(e) = result {
                    warnings.push(format!("plugin {} failed: {e}", plugin.display()));
                }
            }
        }

        let config = read_config(&lua, &mut warnings).map_err(|e| format!("config error: {e}"))?;
        for w in &warnings {
            eprintln!("krax: {w}");
        }
        Ok((
            LuaHost {
                lua,
                state,
                config_path,
                no_plugins,
                warnings,
            },
            config,
        ))
    }

    /// Build a fresh VM from the same files (reload never doubles handlers).
    pub fn reload(&self, socket_path: Option<&Path>) -> Result<(LuaHost, Config), String> {
        LuaHost::load(
            Rc::clone(&self.state),
            self.config_path.as_deref(),
            self.no_plugins,
            socket_path,
        )
    }

    fn krax(&self) -> mlua::Result<Table> {
        let package: Table = self.lua.globals().get("package")?;
        let loaded: Table = package.get("loaded")?;
        loaded.get("krax")
    }

    fn live(&self) -> mlua::Result<Table> {
        self.krax()?.get("live")
    }

    fn with_client<R>(&self, cid: Option<ClientId>, f: impl FnOnce() -> R) -> R {
        if let Ok(mut st) = self.state.try_borrow_mut() {
            st.ctx_client = cid;
        }
        let r = f();
        if let Ok(mut st) = self.state.try_borrow_mut() {
            st.ctx_client = None;
        }
        r
    }

    /// Run the Lua function bound to a key for `client`.
    pub fn run_key(&self, client: ClientId, index: usize) {
        let result = self.with_client(Some(client), || -> mlua::Result<()> {
            let callbacks: Table = self.krax()?.get("_callbacks")?;
            let f: Function = callbacks.get(index)?;
            f.call::<()>(self.live()?)
        });
        if let Err(e) = result
            && let Ok(mut st) = self.state.try_borrow_mut()
        {
            st.set_message(client, format!("lua: {}", first_line(&e.to_string())));
        }
    }

    /// Call every handler registered for `event`, in order; a raise is
    /// reported and the rest still run.
    pub fn fire(&self, event: &str, payload: &Json) {
        let handlers: Option<Table> = self
            .krax()
            .and_then(|k| k.get::<Table>("_handlers"))
            .and_then(|h| h.get::<Option<Table>>(event))
            .ok()
            .flatten();
        let Some(handlers) = handlers else { return };
        if handlers.raw_len() == 0 {
            return;
        }
        let Ok(ev) = self.lua.to_value(payload) else {
            return;
        };
        for (i, f) in handlers.sequence_values::<Function>().flatten().enumerate() {
            if let Err(e) = f.call::<()>(ev.clone()) {
                eprintln!("krax: on.{event} handler #{} failed: {e}", i + 1);
            }
        }
    }

    /// Evaluate all Lua status callbacks (`left`/`center`/`right` functions,
    /// `tab_format`, `session_format`) for a client.
    pub fn render_status(&self, client: ClientId) -> StatusSnapshot {
        let (base, fn_count, has_tab_fmt, has_session_fmt, sig, session_info, tabs_info) = {
            let Ok(st) = self.state.try_borrow() else {
                return StatusSnapshot::default();
            };
            let sc = &st.config.status;
            let sig = st.status_sig(client);
            let s = st.clients.get(&client).and_then(|c| st.session(c.session));
            let session_info = s.map(|s| (s.name.clone(), s.tabs.len(), s.active));
            let tabs_info = s.map(|s| {
                s.tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        (
                            i,
                            t.name.clone(),
                            i == s.active,
                            t.zoomed,
                            t.root.panes().len(),
                        )
                    })
                    .collect::<Vec<_>>()
            });
            (
                sc.style,
                sc.lua_fn_count,
                sc.has_tab_format,
                sc.has_session_format,
                sig,
                session_info,
                tabs_info,
            )
        };

        self.with_client(Some(client), || {
            let mut snap = StatusSnapshot {
                items: Vec::with_capacity(fn_count),
                tabs: None,
                session: None,
                sig,
            };
            let Ok(krax) = self.krax() else {
                return snap;
            };
            let Ok(live) = self.live() else {
                return snap;
            };

            if fn_count > 0
                && let Ok(fns) = krax.get::<Table>("_status_fns")
            {
                for idx in 1..=fn_count {
                    let segs = match fns.get::<Function>(idx) {
                        Ok(f) => match f.call::<Value>(live.clone()) {
                            Ok(v) => segments(v, base),
                            Err(e) => vec![Segment::new(
                                format!(" status: {} ", first_line(&e.to_string())),
                                base,
                            )],
                        },
                        Err(_) => Vec::new(),
                    };
                    snap.items.push(segs);
                }
            }

            if has_tab_fmt
                && let Ok(status) = krax.get::<Table>("status")
                && let Ok(f) = status.get::<Function>("tab_format")
                && let Some(tabs) = tabs_info
            {
                let mut out = Vec::with_capacity(tabs.len());
                for (i, name, active, zoomed, panes) in tabs {
                    let Ok(tbl) = self.lua.create_table() else {
                        out.push(Vec::new());
                        continue;
                    };
                    let _ = tbl.set("index", i + 1);
                    let _ = tbl.set("name", name);
                    let _ = tbl.set("active", active);
                    let _ = tbl.set("zoomed", zoomed);
                    let _ = tbl.set("panes", panes);
                    let mut segs = match f.call::<Value>((tbl, live.clone())) {
                        Ok(v) => segments(v, base),
                        Err(e) => vec![Segment::new(
                            format!(" tab_format: {} ", first_line(&e.to_string())),
                            base,
                        )],
                    };
                    for seg in &mut segs {
                        if seg.tab.is_none() {
                            seg.tab = Some(i);
                        }
                    }
                    out.push(segs);
                }
                snap.tabs = Some(out);
            }

            if has_session_fmt
                && let Ok(status) = krax.get::<Table>("status")
                && let Ok(f) = status.get::<Function>("session_format")
                && let Some((name, tab_count, active)) = session_info
                && let Ok(tbl) = self.lua.create_table()
            {
                let _ = tbl.set("name", name);
                let _ = tbl.set("tabs", tab_count);
                let _ = tbl.set("active", active + 1);
                snap.session = Some(match f.call::<Value>((tbl, live)) {
                    Ok(v) => segments(v, base),
                    Err(e) => vec![Segment::new(
                        format!(" session_format: {} ", first_line(&e.to_string())),
                        base,
                    )],
                });
            }

            snap
        })
    }

    /// Dispatch a socket API call into `krax.live[verb]`.
    pub fn call_live(&self, verb: &str, args: &[Json]) -> Result<Vec<Json>, String> {
        let live = self.live().map_err(lua_err)?;
        let f: Function = match live.get::<Value>(verb).map_err(lua_err)? {
            Value::Function(f) => f,
            _ => return Err(format!("no such call: {verb}")),
        };
        let mut lua_args = MultiValue::new();
        for a in args {
            // An argument left out: nil, where serde's null is userdata.
            lua_args.push_back(match a {
                Json::Null => Value::Nil,
                a => self.lua.to_value(a).map_err(lua_err)?,
            });
        }
        let out: MultiValue = f.call(lua_args).map_err(|e| first_line(&e.to_string()))?;
        out.into_iter()
            .map(|v| lua_to_json(&self.lua, v))
            .collect::<Result<Vec<_>, _>>()
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").to_string()
}

fn lua_to_json(lua: &Lua, v: Value) -> Result<Json, String> {
    match v {
        Value::Nil => Ok(Json::Null),
        Value::Function(_) | Value::Thread(_) | Value::UserData(_) | Value::LightUserData(_) => {
            Err("cannot send a function or userdata".into())
        }
        other => {
            let j: Json = lua.from_value(other).map_err(lua_err)?;
            crate::proto::check_json_depth(&j, 0)?;
            Ok(j)
        }
    }
}

/// A status render function returns a string, a single `{ text = ... }`
/// segment table, or a list of strings / `{ text = "...", fg = "...",
/// bg = "...", bold = true, tab = 1 }` segments.
fn segments(v: Value, base: Style) -> Vec<Segment> {
    match v {
        Value::String(s) => vec![Segment::new(s.to_string_lossy(), base)],
        Value::Table(t) => {
            if let Ok(Some(_)) = t.get::<Option<String>>("text") {
                return vec![segment_from_table(&t, base)];
            }
            t.sequence_values::<Value>()
                .flatten()
                .flat_map(|item| match item {
                    Value::String(s) => vec![Segment::new(s.to_string_lossy(), base)],
                    Value::Table(seg) => vec![segment_from_table(&seg, base)],
                    _ => Vec::new(),
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

fn segment_from_table(seg: &Table, base: Style) -> Segment {
    let text: String = seg.get("text").unwrap_or_default();
    let style = style_from_table(seg, base);
    let tab = seg
        .get::<Option<i64>>("tab")
        .ok()
        .flatten()
        .and_then(|n| (n >= 1).then_some((n - 1) as usize));
    Segment { text, style, tab }
}

fn style_from_table(t: &Table, base: Style) -> Style {
    let mut st = base;
    if let Ok(Some(fg)) = t.get::<Option<String>>("fg")
        && let Some(c) = Color::parse(&fg)
    {
        st.fg = c;
    }
    if let Ok(Some(bg)) = t.get::<Option<String>>("bg")
        && let Some(c) = Color::parse(&bg)
    {
        st.bg = c;
    }
    let flag = |name: &str, bit: u16, st: &mut Style| match t.get::<Option<bool>>(name) {
        Ok(Some(true)) => st.attrs |= bit,
        Ok(Some(false)) => st.attrs &= !bit,
        _ => {}
    };
    flag("bold", attr::BOLD, &mut st);
    flag("italic", attr::ITALIC, &mut st);
    flag("dim", attr::FAINT, &mut st);
    flag("reverse", attr::INVERSE, &mut st);
    if let Ok(Some(true)) = t.get::<Option<bool>>("underline") {
        st.attrs |= 1 << attr::UNDERLINE_SHIFT;
    }
    st
}

/// `socket_path` is the server's own socket when this VM runs inside the
/// server: the client stub refuses to dial it from the event loop.
fn build_module(
    lua: &Lua,
    state: &Rc<RefCell<State>>,
    socket_path: Option<&Path>,
) -> mlua::Result<()> {
    let krax = lua.create_table()?;
    let native = lua.create_table()?;
    native.set("verbs", REMOTE_VERBS.to_vec())?;
    let st = Rc::clone(state);
    native.set(
        "call",
        lua.create_function(move |lua, (verb, rest): (String, MultiValue)| {
            let mut args = Vec::new();
            for v in rest {
                args.push(lua_to_json(lua, v).map_err(mlua::Error::runtime)?);
            }
            let result = {
                let mut s = st
                    .try_borrow_mut()
                    .map_err(|_| mlua::Error::runtime("krax state is busy (re-entrant call)"))?;
                s.live(&verb, &args)
            };
            match result {
                Ok(values) => {
                    let mut out = MultiValue::new();
                    for v in values {
                        out.push_back(lua.to_value(&v)?);
                    }
                    Ok(out)
                }
                Err(e) => Err(mlua::Error::runtime(e)),
            }
        })?,
    )?;

    lua.load(PRELUDE)
        .set_name("@krax/prelude.lua")
        .set_mode(ChunkMode::Text)
        .call::<()>((krax.clone(), native))?;

    krax.set("stream", build_stream_table(lua)?)?;
    krax.set("fs", build_fs_table(lua)?)?;
    if let Some(p) = socket_path {
        krax.set("_socket_path", p.to_string_lossy().as_ref())?;
    }
    krax.set("_VERSION", env!("CARGO_PKG_VERSION"))?;

    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    loaded.set("krax", krax.clone())?;
    // A global too, so the plain-Lua client stub finds its host primitives.
    lua.globals().set("krax", krax)?;
    Ok(())
}

/// Resolve settings and registrations off the module table.
fn read_config(lua: &Lua, warnings: &mut Vec<String>) -> Result<Config, String> {
    let package: Table = lua.globals().get("package").map_err(lua_err)?;
    let loaded: Table = package.get("loaded").map_err(lua_err)?;
    let krax: Table = loaded.get("krax").map_err(lua_err)?;
    let mut cfg = Config::default();

    for pair in krax.pairs::<Value, Value>() {
        let Ok((Value::String(k), v)) = pair else {
            continue;
        };
        let k = k.to_string_lossy();
        if !k.starts_with('_')
            && !KNOWN_KEYS.contains(&k.as_str())
            && !matches!(v, Value::Function(_))
        {
            warnings.push(format!("unknown setting krax.{k} (ignored)"));
        }
    }

    if let Some(sh) = krax.get::<Option<String>>("shell").map_err(lua_err)? {
        cfg.shell = Some(sh);
    }
    if let Some(term) = krax.get::<Option<String>>("term").map_err(lua_err)? {
        cfg.term = term;
    }
    if let Some(n) = krax.get::<Option<i64>>("scrollback").map_err(lua_err)? {
        cfg.scrollback = n.clamp(0, 1_000_000) as usize;
    }
    if let Some(m) = krax.get::<Option<bool>>("mouse").map_err(lua_err)? {
        cfg.mouse = m;
    }
    match krax.get::<Value>("confirm_close").map_err(lua_err)? {
        Value::Nil => {}
        Value::Boolean(on) => cfg.confirm_close = on,
        other => warnings.push(format!(
            "krax.confirm_close: expected true or false, got {}",
            other.type_name()
        )),
    }
    if let Some(i) = krax.get::<Option<bool>>("images").map_err(lua_err)? {
        cfg.images = i;
    }
    match krax.get::<Value>("animations").map_err(lua_err)? {
        Value::Nil => {}
        Value::Boolean(on) => cfg.animations = Animations::all(on),
        Value::Table(t) => read_animations(&t, &mut cfg.animations, warnings),
        other => warnings.push(format!(
            "krax.animations: expected a table, true or false, got {}",
            other.type_name()
        )),
    }

    match krax.get::<Value>("selection").map_err(lua_err)? {
        Value::Nil => {}
        Value::Table(t) => read_selection(&t, &mut cfg.selection, warnings),
        other => warnings.push(format!(
            "krax.selection: expected a table, got {}",
            other.type_name()
        )),
    }

    if let Some(border) = krax.get::<Option<Table>>("border").map_err(lua_err)? {
        let b = &mut cfg.border;
        for key in table_keys(&border) {
            if !["active", "inactive", "float", "float_inactive"].contains(&key.as_str()) {
                warnings.push(format!(
                    "krax.border.{key} is not a setting; it takes active, inactive, float and float_inactive"
                ));
                continue;
            }
            let Some(c) = color_field(&border, &key, warnings) else {
                continue;
            };
            match key.as_str() {
                "active" => b.active = c,
                "inactive" => b.inactive = c,
                "float" => b.float = Some(c),
                _ => b.float_inactive = Some(c),
            }
        }
    }

    match krax.get::<Value>("picker").map_err(lua_err)? {
        Value::Nil => {}
        Value::Table(t) => read_picker(&t, &mut cfg.picker, warnings),
        other => warnings.push(format!(
            "krax.picker: expected a table, got {}",
            other.type_name()
        )),
    }

    let status_fns: Table = krax.get("_status_fns").map_err(lua_err)?;
    if let Some(status) = krax.get::<Option<Table>>("status").map_err(lua_err)? {
        read_status(
            &status,
            &status_fns,
            &mut cfg.status,
            cfg.border.inactive,
            warnings,
        )?;
    }

    // Keys: keyed registration over the defaults.
    let callbacks: Table = krax.get("_callbacks").map_err(lua_err)?;
    if let Some(keys) = krax.get::<Option<Table>>("keys").map_err(lua_err)? {
        let mut entries: Vec<(String, Value)> = Vec::new();
        for pair in keys.pairs::<String, Value>() {
            match pair {
                Ok(kv) => entries.push(kv),
                Err(e) => warnings.push(format!("krax.keys: {e}")),
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (spec, v) in entries {
            let chord = match Chord::parse(&spec) {
                Ok(c) => c,
                Err(e) => {
                    warnings.push(format!("krax.keys[\"{spec}\"]: {e}"));
                    continue;
                }
            };
            // `{ <action or function>, desc = "…" }` names the binding in the
            // key menu, as `desc` does in neovim's keymaps.
            let (v, desc) = match v {
                Value::Table(t) if t.contains_key("desc").unwrap_or(false) => {
                    match t.get::<Value>("desc").map_err(lua_err)? {
                        Value::String(d) => {
                            // An action table may carry its own `desc` too.
                            let inner = match t.get::<Value>(1).map_err(lua_err)? {
                                Value::Nil if t.contains_key("__krax_action").unwrap_or(false) => {
                                    Value::Table(t.clone())
                                }
                                inner => inner,
                            };
                            (inner, Some(d.to_string_lossy()))
                        }
                        other => {
                            warnings.push(format!(
                                "krax.keys[\"{spec}\"]: desc must be a string, got {}",
                                other.type_name()
                            ));
                            continue;
                        }
                    }
                }
                v => (v, None),
            };
            cfg.key_desc.remove(&chord);
            match v {
                Value::Boolean(false) | Value::Nil if desc.is_none() => {
                    cfg.keys.remove(&chord);
                }
                Value::Function(f) => {
                    let desc = desc.unwrap_or_else(|| defined_at(&f));
                    callbacks.push(f).map_err(lua_err)?;
                    cfg.keys.insert(chord, Binding::Lua(callbacks.raw_len()));
                    cfg.key_desc.insert(chord, desc);
                }
                Value::Table(t) => match action_from_table(&t) {
                    Ok(a) => {
                        cfg.keys.insert(chord, Binding::Action(a));
                        if let Some(d) = desc {
                            cfg.key_desc.insert(chord, d);
                        }
                    }
                    Err(e) => warnings.push(format!("krax.keys[\"{spec}\"]: {e}")),
                },
                other => warnings.push(format!(
                    "krax.keys[\"{spec}\"]: expected an action, a function or false{}, got {}",
                    if desc.is_some() { " before desc" } else { "" },
                    other.type_name()
                )),
            }
        }
    }

    // Floats: keyed by name over the defaults.
    if let Some(floats) = krax.get::<Option<Table>>("floats").map_err(lua_err)? {
        for pair in floats.pairs::<String, Value>() {
            let Ok((name, v)) = pair else { continue };
            match v {
                Value::Boolean(false) | Value::Nil => {
                    cfg.floats.remove(&name);
                }
                Value::Table(t) => match float_from_table(&t) {
                    Ok(spec) => {
                        cfg.floats.insert(name, spec);
                    }
                    Err(e) => warnings.push(format!("krax.floats.{name}: {e}")),
                },
                other => warnings.push(format!(
                    "krax.floats.{name}: expected a table, got {}",
                    other.type_name()
                )),
            }
        }
    }
    Ok(cfg)
}

fn color_field(t: &Table, key: &str, warnings: &mut Vec<String>) -> Option<Color> {
    let v: Option<String> = t.get(key).ok().flatten();
    let s = v?;
    match Color::parse(&s) {
        Some(c) => Some(c),
        None => {
            warnings.push(format!("bad color '{s}' for {key}"));
            None
        }
    }
}

/// Where a function bound without a `desc` comes from, so the key menu can
/// still point at it: `function, init.lua:29`.
fn defined_at(f: &Function) -> String {
    let info = f.info();
    let file = info
        .source
        .as_deref()
        .and_then(|s| s.strip_prefix('@'))
        .and_then(|p| std::path::Path::new(p).file_name())
        .map(|n| n.to_string_lossy().into_owned());
    match (file, info.line_defined) {
        (Some(file), Some(line)) => format!("function, {file}:{line}"),
        (Some(file), None) => format!("function, {file}"),
        _ => "function".to_string(),
    }
}

fn action_from_table(t: &Table) -> Result<Action, String> {
    let name: String = t
        .get::<Option<String>>("__krax_action")
        .ok()
        .flatten()
        .ok_or("not an action (use krax.action.*)")?;
    let arg = ["dir", "name", "text"]
        .iter()
        .find_map(|k| t.get::<Option<String>>(*k).ok().flatten());
    let num = ["amount", "index"]
        .iter()
        .find_map(|k| t.get::<Option<i64>>(*k).ok().flatten());
    Action::from_parts(&name, arg.as_deref(), num)
}

fn float_from_table(t: &Table) -> Result<FloatSpec, String> {
    let mut spec = FloatSpec::default();
    match t.get::<Value>("command").map_err(lua_err)? {
        Value::Nil => {}
        Value::String(s) => {
            spec.command = Some(vec!["/bin/sh".into(), "-c".into(), s.to_string_lossy()]);
        }
        Value::Table(list) => {
            let argv: Vec<String> = list
                .sequence_values::<String>()
                .collect::<Result<_, _>>()
                .map_err(lua_err)?;
            if argv.is_empty() {
                return Err("command list is empty".into());
            }
            spec.command = Some(argv);
        }
        other => {
            return Err(format!(
                "command must be a string or a list, got {}",
                other.type_name()
            ));
        }
    }
    if let Some(cwd) = t.get::<Option<String>>("cwd").map_err(lua_err)? {
        spec.cwd = match cwd.as_str() {
            "pane" => FloatCwd::Pane,
            "session" => FloatCwd::Session,
            path => FloatCwd::Path(path.to_string()),
        };
    }
    let pct = |key: &str| -> Result<Option<u16>, String> {
        Ok(t.get::<Option<f64>>(key)
            .map_err(lua_err)?
            .map(|v| v.clamp(0.0, 100.0) as u16))
    };
    if let Some(w) = pct("width")? {
        spec.width = w.max(10);
    }
    if let Some(h) = pct("height")? {
        spec.height = h.max(10);
    }
    spec.x = pct("x")?;
    spec.y = pct("y")?;
    spec.title = t.get::<Option<String>>("title").map_err(lua_err)?;
    if let Some(p) = t.get::<Option<bool>>("per_cwd").map_err(lua_err)? {
        spec.per_cwd = p;
    }
    if let Some(p) = t.get::<Option<bool>>("per_git").map_err(lua_err)? {
        spec.per_git = p;
    }
    if let Some(env) = t.get::<Option<Table>>("env").map_err(lua_err)? {
        for pair in env.pairs::<Value, Value>() {
            let (k, v) = pair.map_err(lua_err)?;
            let Value::String(k) = k else {
                return Err("env is keyed by variable name, like { NO_COLOR = \"1\" }".into());
            };
            let k = k.to_string_lossy();
            let v = match v {
                Value::String(s) => s.to_string_lossy(),
                Value::Integer(n) => n.to_string(),
                other => {
                    return Err(format!(
                        "env.{k} must be a string, got {}",
                        other.type_name()
                    ));
                }
            };
            crate::config::check_env_name(&k)?;
            spec.env.insert(k, v);
        }
    }
    if let Some(c) = t.get::<Option<bool>>("close_on_exit").map_err(lua_err)? {
        spec.close_on_exit = c;
    }
    match t.get::<Value>("animate").map_err(lua_err)? {
        Value::Nil => {}
        Value::Boolean(a) => spec.animate = a,
        other => {
            return Err(format!(
                "animate must be true or false, got {}",
                other.type_name()
            ));
        }
    }
    Ok(spec)
}

/// `krax.animations = { show = ms, hide = ms, style = "rain", colors = {…} }`;
/// anything it does not name keeps its default.
/// The string keys of a table, sorted so warnings come out in a stable order.
fn table_keys(t: &Table) -> Vec<String> {
    let mut keys: Vec<String> = t
        .pairs::<Value, Value>()
        .filter_map(|p| match p {
            Ok((Value::String(s), _)) => Some(s.to_string_lossy()),
            _ => None,
        })
        .collect();
    keys.sort();
    keys
}

fn read_picker(t: &Table, picker: &mut PickerConfig, warnings: &mut Vec<String>) {
    for key in table_keys(t) {
        let style = |slot: &mut Style, warnings: &mut Vec<String>| {
            match t.get::<Value>(key.as_str()) {
            Ok(Value::Table(st)) => *slot = style_from_table(&st, *slot),
            Ok(other) => warnings.push(format!(
                "krax.picker.{key}: expected a style like {{ fg = \"#c0caf5\", bold = true }}, got {}",
                other.type_name()
            )),
            Err(e) => warnings.push(format!("krax.picker.{key}: {e}")),
        }
        };
        match key.as_str() {
            "border" => {
                if let Some(c) = color_field(t, "border", warnings) {
                    picker.border = Some(c);
                }
            }
            "session" => style(&mut picker.session_style, warnings),
            "tab" => style(&mut picker.tab_style, warnings),
            "hint" => style(&mut picker.hint_style, warnings),
            "selected" => {
                let mut s = picker.selected_style.unwrap_or_default();
                style(&mut s, warnings);
                picker.selected_style = Some(s);
            }
            other => warnings.push(format!(
                "krax.picker.{other} is not a setting; it takes border, session, tab, selected and hint"
            )),
        }
    }
}

fn read_selection(t: &Table, sel: &mut SelectionConfig, warnings: &mut Vec<String>) {
    for pair in t.pairs::<Value, Value>() {
        let Ok((k, v)) = pair else { continue };
        let key = match &k {
            Value::String(s) => s.to_string_lossy(),
            other => {
                warnings.push(format!(
                    "krax.selection: keys are names, got {}",
                    other.type_name()
                ));
                continue;
            }
        };
        let colour = |v: &Value, warnings: &mut Vec<String>| match v {
            Value::String(s) => {
                let s = s.to_string_lossy();
                let c = Color::parse(&s);
                if c.is_none() {
                    warnings.push(format!("krax.selection.{key}: bad color '{s}'"));
                }
                c
            }
            other => {
                warnings.push(format!(
                    "krax.selection.{key}: expected a color like \"#33467c\", got {}",
                    other.type_name()
                ));
                None
            }
        };
        match key.as_str() {
            "copy_on_select" => match v {
                Value::Boolean(b) => sel.copy_on_select = b,
                other => warnings.push(format!(
                    "krax.selection.copy_on_select: expected true or false, got {}",
                    other.type_name()
                )),
            },
            "bg" => {
                if let Some(c) = colour(&v, warnings) {
                    sel.bg = c;
                }
            }
            "fg" => {
                if let Some(c) = colour(&v, warnings) {
                    sel.fg = Some(c);
                }
            }
            "take_drag" => {
                let names = match &v {
                    Value::Table(list) => list
                        .sequence_values::<String>()
                        .collect::<Result<Vec<_>, _>>()
                        .ok()
                        .filter(|n| !n.is_empty()),
                    _ => None,
                };
                match (v, names) {
                    (Value::Boolean(true), _) => sel.take_drag = TakeDrag::Always,
                    (Value::Boolean(false), _) => sel.take_drag = TakeDrag::Never,
                    (_, Some(names)) => sel.take_drag = TakeDrag::In(names),
                    _ => warnings.push(
                        "krax.selection.take_drag: expected true, false or a list of program names like { \"claude\" }".into(),
                    ),
                }
            }
            other => warnings.push(format!(
                "krax.selection.{other} is not a setting; it takes copy_on_select, take_drag, bg and fg"
            )),
        }
    }
}

fn read_animations(t: &Table, anims: &mut Animations, warnings: &mut Vec<String>) {
    for pair in t.pairs::<Value, Value>() {
        let Ok((k, v)) = pair else { continue };
        let key = match &k {
            Value::String(s) => s.to_string_lossy(),
            other => {
                warnings.push(format!(
                    "krax.animations: keys are names, got {}",
                    other.type_name()
                ));
                continue;
            }
        };
        let slot = match key.as_str() {
            "show" => &mut anims.show,
            "hide" => &mut anims.hide,
            "style" => {
                let name = match &v {
                    Value::String(s) => s.to_string_lossy(),
                    other => other.type_name().to_string(),
                };
                match AnimStyle::from_name(&name) {
                    Some(style) if crate::config::terminal_style(style) => anims.style = style,
                    Some(style) => warnings.push(format!(
                        "krax.animations.style: '{}' is a pulse effect, not an open/close transition; use rain, dissolve, fade, suction, crt, origami, ember or vortex",
                        style.as_name()
                    )),
                    None => warnings.push(format!(
                        "krax.animations.style: '{name}' is not a style; use rain, dissolve, fade, suction, crt, origami, ember or vortex"
                    )),
                }
                continue;
            }
            "colors" => {
                let names: Vec<String> = match &v {
                    Value::String(s) => vec![s.to_string_lossy()],
                    Value::Table(list) => list
                        .sequence_values::<Value>()
                        .filter_map(Result::ok)
                        .map(|c| match c {
                            Value::String(s) => s.to_string_lossy(),
                            other => other.type_name().to_string(),
                        })
                        .collect(),
                    other => {
                        warnings.push(format!(
                            "krax.animations.colors: expected a color or a list of them, got {}",
                            other.type_name()
                        ));
                        continue;
                    }
                };
                let mut colors = Vec::new();
                for name in names {
                    match Color::parse(&name) {
                        Some(c) => colors.push(c),
                        None => {
                            warnings.push(format!("krax.animations.colors: bad color '{name}'"))
                        }
                    }
                }
                anims.colors = colors;
                continue;
            }
            other => {
                warnings.push(format!(
                    "krax.animations has no '{other}'; it takes show, hide, style and colors"
                ));
                continue;
            }
        };
        match v {
            Value::Integer(ms) if (0..=Animations::MAX_MS as i64).contains(&ms) => {
                *slot = ms as u32
            }
            Value::Number(ms) if (0.0..=Animations::MAX_MS as f64).contains(&ms) => {
                *slot = ms as u32
            }
            Value::Integer(_) | Value::Number(_) => warnings.push(format!(
                "krax.animations.{key}: must be between 0 (instant) and {} milliseconds",
                Animations::MAX_MS
            )),
            other => warnings.push(format!(
                "krax.animations.{key}: expected milliseconds, got {}",
                other.type_name()
            )),
        }
    }
}

const STATUS_KEYS: &[&str] = &[
    "enabled",
    "position",
    "preset",
    "interval_ms",
    "padding",
    "fill",
    "fill_style",
    "border",
    "separator",
    "tab_separator",
    "style",
    "session",
    "tab",
    "active_tab",
    "mode",
    "left",
    "center",
    "right",
    "tab_format",
    "session_format",
    "show_mode",
    "show_message",
];

fn read_status(
    status: &Table,
    status_fns: &Table,
    sc: &mut StatusConfig,
    border_inactive: Color,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    for pair in status.pairs::<Value, Value>() {
        if let Ok((Value::String(k), _)) = pair {
            let name = k.to_string_lossy();
            if !STATUS_KEYS.contains(&name.as_str()) {
                warnings.push(format!("krax.status: unknown setting '{name}'"));
            }
        }
    }

    // Apply preset first so every explicit assignment overrides it cleanly.
    match status.get::<Value>("preset").map_err(lua_err)? {
        Value::Nil => {}
        Value::String(s) => {
            let name = s.to_string_lossy();
            match StatusPreset::from_name(&name) {
                Some(p) => *sc = StatusConfig::from_preset(p),
                None => warnings.push(format!(
                    "krax.status.preset: unknown preset '{name}' (use default, pills, powerline or minimal)"
                )),
            }
        }
        other => warnings.push(format!(
            "krax.status.preset: expected string, got {}",
            other.type_name()
        )),
    }

    if let Ok(Some(e)) = status.get::<Option<bool>>("enabled") {
        sc.enabled = e;
    }
    match status.get::<Option<String>>("position") {
        Ok(Some(p)) if p == "top" => sc.position = StatusPosition::Top,
        Ok(Some(p)) if p == "bottom" => sc.position = StatusPosition::Bottom,
        Ok(Some(p)) => warnings.push(format!(
            "status.position must be 'top' or 'bottom', not '{p}'"
        )),
        _ => {}
    }
    if let Ok(Some(ms)) = status.get::<Option<u64>>("interval_ms") {
        sc.interval_ms = ms.clamp(100, 60_000);
    }
    match status.get::<Value>("padding").map_err(lua_err)? {
        Value::Nil => {}
        Value::Integer(n) if (0..=16).contains(&n) => sc.padding = n as u16,
        Value::Number(n) if (0.0..=16.0).contains(&n) => sc.padding = n as u16,
        Value::Integer(_) | Value::Number(_) => {
            warnings.push("krax.status.padding: must be between 0 and 16".into());
        }
        other => warnings.push(format!(
            "krax.status.padding: expected integer, got {}",
            other.type_name()
        )),
    }
    if let Ok(Some(v)) = status.get::<Option<bool>>("show_mode") {
        sc.show_mode = v;
    }
    if let Ok(Some(v)) = status.get::<Option<bool>>("show_message") {
        sc.show_message = v;
    }

    // Base style first, so separators and fill inherit its background.
    if let Ok(Some(t)) = status.get::<Option<Table>>("style") {
        sc.style = style_from_table(&t, sc.style);
        sc.separator.style = sc.style;
        sc.tab_separator.style = sc.style;
        if let Some(fs) = &mut sc.fill_style {
            fs.bg = sc.style.bg;
        }
    }
    for (key, slot) in [
        ("session", &mut sc.session_style),
        ("tab", &mut sc.tab_style),
        ("active_tab", &mut sc.active_tab_style),
        ("mode", &mut sc.mode_style),
    ] {
        if let Ok(Some(t)) = status.get::<Option<Table>>(key) {
            *slot = style_from_table(&t, *slot);
        }
    }

    match status.get::<Value>("fill").map_err(lua_err)? {
        Value::Nil => {}
        Value::String(s) => {
            let text = s.to_string_lossy();
            if let Some(ch) = text.chars().next() {
                sc.fill = ch.to_string();
            } else {
                sc.fill = " ".into();
            }
        }
        other => warnings.push(format!(
            "krax.status.fill: expected string, got {}",
            other.type_name()
        )),
    }
    if let Ok(Some(t)) = status.get::<Option<Table>>("fill_style") {
        let base = sc.fill_style.unwrap_or(sc.style);
        sc.fill_style = Some(style_from_table(&t, base));
    }

    read_status_separator(status, "separator", &mut sc.separator, sc.style, warnings)?;
    read_status_separator(
        status,
        "tab_separator",
        &mut sc.tab_separator,
        sc.style,
        warnings,
    )?;
    read_status_border(status, sc, border_inactive, warnings)?;

    let mut left_legacy_fn = false;
    let mut right_legacy_fn = false;
    let mut next_fn_idx = 0usize;

    for (key, is_left, is_right) in [
        ("left", true, false),
        ("center", false, false),
        ("right", false, true),
    ] {
        let val = status.get::<Value>(key).map_err(lua_err)?;
        if matches!(val, Value::Nil) {
            continue;
        }
        let mut was_single_fn = false;
        let items = read_status_zone(
            key,
            val,
            status_fns,
            &mut next_fn_idx,
            sc.style,
            &mut was_single_fn,
            warnings,
        )?;
        if is_left {
            sc.left = items;
            left_legacy_fn = was_single_fn;
        } else if is_right {
            sc.right = items;
            right_legacy_fn = was_single_fn;
        } else {
            sc.center = items;
        }
    }

    // Backwards compatibility: existing configs that assign only a single
    // function `krax.status.left = fn` keep tabs right after it unless the
    // user placed `"tabs"` somewhere else explicitly.
    if left_legacy_fn && !sc.has_widget(StatusWidget::Tabs) {
        sc.left.push(StatusItem::Widget(StatusWidget::Tabs));
    }
    // Same for `krax.status.right = fn`: keep mode/message unless placed.
    if right_legacy_fn {
        if sc.show_mode && !sc.has_widget(StatusWidget::Mode) {
            sc.right.insert(0, StatusItem::Widget(StatusWidget::Mode));
        }
        if sc.show_message && !sc.has_widget(StatusWidget::Message) {
            sc.right
                .insert(0, StatusItem::Widget(StatusWidget::Message));
        }
    }

    sc.lua_fn_count = next_fn_idx;

    match status.get::<Value>("tab_format").map_err(lua_err)? {
        Value::Nil | Value::Boolean(false) => sc.has_tab_format = false,
        Value::Function(_) => sc.has_tab_format = true,
        other => warnings.push(format!(
            "krax.status.tab_format: expected function or false, got {}",
            other.type_name()
        )),
    }
    match status.get::<Value>("session_format").map_err(lua_err)? {
        Value::Nil | Value::Boolean(false) => sc.has_session_format = false,
        Value::Function(_) => sc.has_session_format = true,
        other => warnings.push(format!(
            "krax.status.session_format: expected function or false, got {}",
            other.type_name()
        )),
    }

    Ok(())
}

fn read_status_separator(
    status: &Table,
    key: &str,
    slot: &mut Segment,
    base: Style,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    match status.get::<Value>(key).map_err(lua_err)? {
        Value::Nil => {}
        Value::Boolean(false) => *slot = Segment::new("", base),
        Value::String(s) => *slot = Segment::new(s.to_string_lossy(), base),
        Value::Table(t) => *slot = segment_from_table(&t, base),
        other => warnings.push(format!(
            "krax.status.{key}: expected string, table or false, got {}",
            other.type_name()
        )),
    }
    Ok(())
}

fn read_status_border(
    status: &Table,
    sc: &mut StatusConfig,
    border_inactive: Color,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let default_style = Style::fg(border_inactive).with_bg(sc.style.bg);
    match status.get::<Value>("border").map_err(lua_err)? {
        Value::Nil => {}
        Value::Boolean(false) => sc.border = None,
        Value::Boolean(true) => {
            sc.border = Some(StatusBorder {
                ch: "─".into(),
                style: default_style,
            });
        }
        Value::String(s) => {
            let text = s.to_string_lossy();
            let ch = text.chars().next().map_or("─".into(), |c| c.to_string());
            sc.border = Some(StatusBorder {
                ch,
                style: default_style,
            });
        }
        Value::Table(t) => {
            let ch = t
                .get::<Option<String>>("char")
                .ok()
                .flatten()
                .and_then(|s| s.chars().next().map(|c| c.to_string()))
                .unwrap_or_else(|| "─".into());
            let style = style_from_table(&t, default_style);
            sc.border = Some(StatusBorder { ch, style });
        }
        other => warnings.push(format!(
            "krax.status.border: expected boolean, string or table, got {}",
            other.type_name()
        )),
    }
    Ok(())
}

fn read_status_zone(
    zone: &str,
    val: Value,
    status_fns: &Table,
    next_fn_idx: &mut usize,
    base: Style,
    was_single_fn: &mut bool,
    warnings: &mut Vec<String>,
) -> Result<Vec<StatusItem>, String> {
    let mut register_fn = |f: Function| -> Result<StatusItem, String> {
        let idx = *next_fn_idx;
        *next_fn_idx += 1;
        status_fns.set(idx + 1, f).map_err(lua_err)?;
        Ok(StatusItem::Lua(idx))
    };

    match val {
        Value::Boolean(false) => Ok(Vec::new()),
        Value::Function(f) => {
            *was_single_fn = true;
            Ok(vec![register_fn(f)?])
        }
        Value::String(s) => Ok(vec![parse_status_str(&s.to_string_lossy(), base)]),
        Value::Table(t) => {
            if let Ok(Some(_)) = t.get::<Option<String>>("text") {
                return Ok(vec![StatusItem::Literal(segment_from_table(&t, base))]);
            }
            let mut items = Vec::new();
            for entry in t.sequence_values::<Value>() {
                match entry.map_err(lua_err)? {
                    Value::String(s) => items.push(parse_status_str(&s.to_string_lossy(), base)),
                    Value::Function(f) => items.push(register_fn(f)?),
                    Value::Table(seg) => {
                        items.push(StatusItem::Literal(segment_from_table(&seg, base)));
                    }
                    other => warnings.push(format!(
                        "krax.status.{zone}: items must be widget names, tables or functions, got {}",
                        other.type_name()
                    )),
                }
            }
            Ok(items)
        }
        other => {
            warnings.push(format!(
                "krax.status.{zone}: expected function, table, string or false, got {}",
                other.type_name()
            ));
            Ok(Vec::new())
        }
    }
}

fn parse_status_str(s: &str, base: Style) -> StatusItem {
    match StatusWidget::from_name(s) {
        Some(w) => StatusItem::Widget(w),
        None => StatusItem::Literal(Segment::new(s, base)),
    }
}

// ------------------------------------------------------- host primitives

struct StreamHandle(RefCell<Option<UnixStream>>);

impl UserData for StreamHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("send", |_, this, bytes: mlua::LuaString| {
            let mut guard = this.0.borrow_mut();
            let Some(stream) = guard.as_mut() else {
                return Ok((false, Some("stream closed".to_string())));
            };
            match stream
                .write_all(&bytes.as_bytes())
                .and_then(|_| stream.flush())
            {
                Ok(()) => Ok((true, None)),
                Err(e) => Ok((false, Some(e.to_string()))),
            }
        });
        methods.add_method("recv", |lua, this, n: usize| {
            let mut guard = this.0.borrow_mut();
            let Some(stream) = guard.as_mut() else {
                return Ok((Value::Nil, Some("stream closed".to_string())));
            };
            let mut buf = vec![0u8; n.clamp(1, 1024 * 1024)];
            match stream.read(&mut buf) {
                Ok(read) => Ok((Value::String(lua.create_string(&buf[..read])?), None)),
                Err(e) => Ok((Value::Nil, Some(e.to_string()))),
            }
        });
        methods.add_method("close", |_, this, ()| {
            *this.0.borrow_mut() = None;
            Ok(true)
        });
    }
}

fn build_stream_table(lua: &Lua) -> mlua::Result<Table> {
    let stream = lua.create_table()?;
    stream.set(
        "connect",
        lua.create_function(|lua, (path, timeout_ms): (String, Option<u64>)| {
            let timeout = Duration::from_millis(timeout_ms.unwrap_or(1000).clamp(10, 30_000));
            match UnixStream::connect(&path) {
                Ok(s) => {
                    let _ = s.set_read_timeout(Some(timeout));
                    let _ = s.set_write_timeout(Some(timeout));
                    let ud = lua.create_userdata(StreamHandle(RefCell::new(Some(s))))?;
                    Ok((Value::UserData(ud), Value::Nil))
                }
                Err(e) => Ok((Value::Nil, Value::String(lua.create_string(e.to_string())?))),
            }
        })?,
    )?;
    Ok(stream)
}

fn build_fs_table(lua: &Lua) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    tbl.set(
        "ls",
        lua.create_function(|lua, dir: String| {
            let out = lua.create_table()?;
            if let Ok(rd) = fs::read_dir(dir) {
                let mut names: Vec<String> = rd
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                for (i, name) in names.into_iter().enumerate() {
                    out.raw_set(i + 1, name)?;
                }
            }
            Ok(out)
        })?,
    )?;
    tbl.set(
        "read",
        lua.create_function(|lua, path: String| match fs::read_to_string(path) {
            Ok(s) => Ok(Value::String(lua.create_string(s)?)),
            Err(_) => Ok(Value::Nil),
        })?,
    )?;
    Ok(tbl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Chord;
    use crate::server::layout::Dir;

    fn host_with(src: &str) -> Result<(LuaHost, Config), String> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "krax-lua-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("init.lua");
        fs::write(&path, src).unwrap();
        let state = Rc::new(RefCell::new(State::new(
            Config::default(),
            "test".into(),
            PathBuf::from("/nonexistent.sock"),
        )));
        let r = LuaHost::load(state, Some(&path), true, None);
        let _ = fs::remove_dir_all(&dir);
        r
    }

    #[test]
    fn unmentioned_settings_keep_their_defaults() {
        let (_, cfg) = host_with("local krax = require('krax')\nkrax.mouse = false").unwrap();
        assert!(!cfg.mouse);
        assert_eq!(cfg.scrollback, Config::default().scrollback);
        assert_eq!(cfg.term, "xterm-256color");
    }

    #[test]
    fn animations_are_a_table_true_or_false() {
        let (_, cfg) = host_with("require('krax').animations.hide = 250").unwrap();
        assert_eq!(cfg.animations.hide, 250);
        assert_eq!(cfg.animations.show, Animations::default().show);

        let (_, cfg) = host_with(
            "local krax = require('krax')\nkrax.animations = { show = 0, style = 'dissolve', colors = { '#00ff66', 'blue' } }",
        )
        .unwrap();
        assert_eq!(cfg.animations.show, 0);
        assert_eq!(cfg.animations.hide, Animations::default().hide);
        assert_eq!(cfg.animations.style, AnimStyle::Dissolve);
        assert_eq!(
            cfg.animations.colors,
            [Color::Rgb(0, 255, 102), Color::Idx(4)]
        );
        let (_, cfg) = host_with("require('krax').animations.colors = '#ff0000'").unwrap();
        assert_eq!(cfg.animations.colors, [Color::Rgb(255, 0, 0)]);
        assert_eq!(cfg.animations.style, AnimStyle::Rain);

        let (_, cfg) = host_with("require('krax').animations = false").unwrap();
        assert_eq!(cfg.animations, Animations::all(false));
        let (_, cfg) = host_with("require('krax').animations = true").unwrap();
        assert_eq!(cfg.animations, Animations::default());
    }

    #[test]
    fn bad_animation_settings_are_reported_and_keep_the_default() {
        let (host, cfg) = host_with(
            "local krax = require('krax')\nkrax.animations = { show = 99999, hide = 'slow', fade = 1, style = 'snow' }",
        )
        .unwrap();
        assert_eq!(cfg.animations, Animations::default());
        let w = host.warnings.join("\n");
        assert!(w.contains("krax.animations.show: must be between 0"), "{w}");
        assert!(
            w.contains("krax.animations.hide: expected milliseconds"),
            "{w}"
        );
        assert!(w.contains("krax.animations has no 'fade'"), "{w}");
        assert!(w.contains("'snow' is not a style"), "{w}");
    }

    #[test]
    fn all_kine_transition_styles_are_accepted_and_pulse_styles_warn() {
        for style in AnimStyle::TRANSITIONS {
            let name = style.as_name();
            let (host, cfg) = host_with(&format!(
                "require('krax').animations = {{ style = '{name}' }}"
            ))
            .unwrap();
            assert!(host.warnings.is_empty(), "{name}: {:?}", host.warnings);
            assert_eq!(cfg.animations.style, style);
        }

        let (host, cfg) = host_with("require('krax').animations = { style = 'Dissolve' }").unwrap();
        assert!(host.warnings.is_empty(), "{:?}", host.warnings);
        assert_eq!(cfg.animations.style, AnimStyle::Dissolve);

        let (host, cfg) =
            host_with("require('krax').animations = { style = 'shockwave' }").unwrap();
        assert_eq!(cfg.animations.style, AnimStyle::Rain, "keeps the default");
        let w = host.warnings.join("\n");
        assert!(w.contains("'shockwave' is a pulse effect"), "{w}");
    }

    #[test]
    fn status_presets_zones_chrome_and_formatters_work() {
        let (host, cfg) = host_with(
            r##"
            local krax = require("krax")
            krax.status.preset = "pills"
            krax.status.position = "top"
            krax.status.padding = 2
            krax.status.fill = "─"
            krax.status.fill_style = { fg = "#414868" }
            krax.status.border = { char = "━", fg = "#7aa2f7" }
            krax.status.separator = { text = " │ ", fg = "#565f89" }
            krax.status.tab_separator = " "
            krax.status.left = { "session", { text = "●", fg = "#9ece6a" }, function(ctx) return "ok" end }
            krax.status.center = { "tabs" }
            krax.status.right = { "cwd", "pane", "clock" }
            krax.status.tab_format = function(tab)
                return { { text = " " .. tab.index .. ":" .. tab.name .. " ", bold = tab.active } }
            end
            krax.status.session_format = function(s)
                return " " .. s.name .. " (" .. s.tabs .. ") "
            end
            "##,
        )
        .unwrap();
        assert!(host.warnings.is_empty(), "{:?}", host.warnings);
        let s = &cfg.status;
        assert_eq!(s.preset, StatusPreset::Pills);
        assert_eq!(s.position, StatusPosition::Top);
        assert_eq!(s.padding, 2);
        assert_eq!(s.fill, "─");
        assert_eq!(s.border.as_ref().map(|b| b.ch.as_str()), Some("━"));
        assert_eq!(s.separator.text, " │ ");
        assert_eq!(s.tab_separator.text, " ");
        assert_eq!(s.left.len(), 3);
        assert_eq!(s.left[0], StatusItem::Widget(StatusWidget::Session));
        assert!(matches!(s.left[1], StatusItem::Literal(_)));
        assert_eq!(s.left[2], StatusItem::Lua(0));
        assert_eq!(s.center, [StatusItem::Widget(StatusWidget::Tabs)]);
        assert_eq!(
            s.right,
            [
                StatusItem::Widget(StatusWidget::Cwd),
                StatusItem::Widget(StatusWidget::Pane),
                StatusItem::Widget(StatusWidget::Clock),
            ]
        );
        assert_eq!(s.lua_fn_count, 1);
        assert!(s.has_tab_format);
        assert!(s.has_session_format);
        assert!(s.has_lua_fns());
    }

    #[test]
    fn legacy_status_functions_preserve_tabs_and_mode_without_duplicating() {
        let (host, cfg) = host_with(
            r##"
            local krax = require("krax")
            krax.status.left = function() return " L " end
            krax.status.right = function() return " R " end
            "##,
        )
        .unwrap();
        assert!(host.warnings.is_empty(), "{:?}", host.warnings);
        assert_eq!(
            cfg.status.left,
            [StatusItem::Lua(0), StatusItem::Widget(StatusWidget::Tabs)]
        );
        assert_eq!(
            cfg.status.right,
            [
                StatusItem::Widget(StatusWidget::Message),
                StatusItem::Widget(StatusWidget::Mode),
                StatusItem::Lua(1),
            ]
        );

        // Placing tabs in center avoids duplicating tabs after a legacy left fn.
        let (host, cfg) = host_with(
            r##"
            local krax = require("krax")
            krax.status.left = function() return " L " end
            krax.status.center = { "tabs" }
            "##,
        )
        .unwrap();
        assert!(host.warnings.is_empty(), "{:?}", host.warnings);
        assert_eq!(cfg.status.left, [StatusItem::Lua(0)]);
        assert_eq!(cfg.status.center, [StatusItem::Widget(StatusWidget::Tabs)]);

        // `false` clears a zone cleanly.
        let (host, cfg) = host_with(
            r##"
            local krax = require("krax")
            krax.status.left = false
            krax.status.right = false
            "##,
        )
        .unwrap();
        assert!(host.warnings.is_empty(), "{:?}", host.warnings);
        assert!(cfg.status.left.is_empty());
        assert!(cfg.status.right.is_empty());
    }

    #[test]
    fn bad_status_settings_warn_and_keep_defaults() {
        let (host, cfg) = host_with(
            r##"
            local krax = require("krax")
            krax.status.preset = "neon"
            krax.status.padding = 99
            krax.status.bogus = true
            "##,
        )
        .unwrap();
        assert_eq!(cfg.status.preset, StatusPreset::Default);
        assert_eq!(cfg.status.padding, 0);
        let w = host.warnings.join("\n");
        assert!(w.contains("unknown preset 'neon'"), "{w}");
        assert!(w.contains("padding: must be between 0 and 16"), "{w}");
        assert!(w.contains("unknown setting 'bogus'"), "{w}");
    }

    #[test]
    fn selection_settings_are_read_and_checked() {
        let (_, cfg) = host_with("-- selection defaults").unwrap();
        assert_eq!(cfg.selection, SelectionConfig::default());
        assert!(cfg.selection.copy_on_select);

        let (host, cfg) = host_with(
            "local krax = require('krax')\nkrax.selection.copy_on_select = false\nkrax.selection.bg = '#112233'\nkrax.selection.fg = 'white'",
        )
        .unwrap();
        assert!(host.warnings.is_empty(), "{:?}", host.warnings);
        assert!(!cfg.selection.copy_on_select);
        assert_eq!(cfg.selection.bg, Color::Rgb(0x11, 0x22, 0x33));
        assert_eq!(cfg.selection.fg, Color::parse("white"));

        let (host, cfg) = host_with(
            "require('krax').selection = { copy_on_select = 'yes', bg = 'nope', colour = 1 }",
        )
        .unwrap();
        assert_eq!(cfg.selection, SelectionConfig::default());
        let w = host.warnings.join("\n");
        assert!(w.contains("copy_on_select: expected true or false"), "{w}");
        assert!(w.contains("krax.selection.bg: bad color 'nope'"), "{w}");
        assert!(w.contains("krax.selection.colour is not a setting"), "{w}");
    }

    #[test]
    fn taking_drags_and_confirming_are_settings() {
        let (_, cfg) = host_with("").unwrap();
        assert!(!cfg.confirm_close);
        assert!(!cfg.selection.take_drag.applies("claude"));
        let src = r#"local krax = require("krax")
            krax.confirm_close = true
            krax.selection = { take_drag = { "claude", "codex" } }"#;
        let (host, cfg) = host_with(src).unwrap();
        assert!(host.warnings.is_empty(), "{:?}", host.warnings);
        assert!(cfg.confirm_close);
        assert!(cfg.selection.take_drag.applies("codex"));
        assert!(!cfg.selection.take_drag.applies("nvim"));
        let src = r#"local krax = require("krax")
            krax.confirm_close = "yes"
            krax.selection = { take_drag = "claude" }"#;
        let (host, cfg) = host_with(src).unwrap();
        assert_eq!(host.warnings.len(), 2, "{:?}", host.warnings);
        assert_eq!(cfg.selection.take_drag, TakeDrag::Never);
    }

    #[test]
    fn floats_get_their_own_border_colours_falling_back_to_the_panes() {
        let (_, cfg) =
            host_with("require('krax').border = { active = '#7aa2f7', inactive = '#414868' }")
                .unwrap();
        let b = &cfg.border;
        assert_eq!(b.float_color(true), Color::Rgb(0x7a, 0xa2, 0xf7));
        assert_eq!(b.float_color(false), Color::Rgb(0x41, 0x48, 0x68));

        let (host, cfg) = host_with(
            "local krax = require('krax')\nkrax.border.float = '#bb9af7'\nkrax.border.float_inactive = '#565f89'",
        )
        .unwrap();
        assert!(host.warnings.is_empty(), "{:?}", host.warnings);
        let b = &cfg.border;
        assert_eq!(b.active, Color::Idx(4), "panes keep theirs");
        assert_eq!(b.float_color(true), Color::Rgb(0xbb, 0x9a, 0xf7));
        assert_eq!(b.float_color(false), Color::Rgb(0x56, 0x5f, 0x89));

        let (host, cfg) =
            host_with("require('krax').border = { floats = 'red', float = 'nope' }").unwrap();
        assert_eq!(cfg.border, crate::config::BorderConfig::default());
        let w = host.warnings.join("\n");
        assert!(w.contains("krax.border.floats is not a setting"), "{w}");
        assert!(w.contains("bad color 'nope' for float"), "{w}");
    }

    #[test]
    fn the_picker_takes_its_own_colours() {
        let (host, cfg) = host_with(
            r##"local krax = require("krax")
krax.picker = {
  border = "#bb9af7",
  session = { fg = "#c0caf5" },
  tab = { fg = "#565f89" },
  selected = { fg = "#1a1b26", bg = "#bb9af7", bold = true },
  hint = { fg = "#414868", italic = true },
}"##,
        )
        .unwrap();
        assert!(host.warnings.is_empty(), "{:?}", host.warnings);
        let p = &cfg.picker;
        assert_eq!(p.border, Some(Color::Rgb(0xbb, 0x9a, 0xf7)));
        assert_eq!(p.session_style.fg, Color::Rgb(0xc0, 0xca, 0xf5));
        assert!(
            p.session_style.attrs & attr::BOLD != 0,
            "keeps its default bold"
        );
        assert_eq!(p.tab_style.fg, Color::Rgb(0x56, 0x5f, 0x89));
        let sel = p.selected_style.unwrap();
        assert_eq!(sel.bg, Color::Rgb(0xbb, 0x9a, 0xf7));
        assert!(sel.attrs & attr::BOLD != 0);
        assert!(p.hint_style.attrs & attr::ITALIC != 0);

        let (host, cfg) =
            host_with("require('krax').picker = { hint = 'grey', colour = 1 }").unwrap();
        assert_eq!(cfg.picker, PickerConfig::default());
        let w = host.warnings.join("\n");
        assert!(w.contains("krax.picker.hint: expected a style"), "{w}");
        assert!(w.contains("krax.picker.colour is not a setting"), "{w}");
    }

    #[test]
    fn copy_is_an_action() {
        let (_, cfg) = host_with(
            "local krax = require('krax')\nkrax.keys['alt+shift+y'] = krax.action.copy()",
        )
        .unwrap();
        let chord = Chord::parse("alt+shift+y").unwrap();
        assert!(matches!(
            cfg.keys.get(&chord),
            Some(Binding::Action(Action::Copy))
        ));
    }

    #[test]
    fn a_float_can_opt_out_of_animating() {
        let (host, cfg) = host_with(
            r#"
            local krax = require("krax")
            krax.floats.picker = { command = "fzf", animate = false }
            krax.floats.bad = { command = "x", animate = "no" }
            "#,
        )
        .unwrap();
        assert!(!cfg.floats["picker"].animate);
        assert!(cfg.floats["scratch"].animate);
        assert!(!cfg.floats.contains_key("bad"));
        assert!(
            host.warnings
                .iter()
                .any(|w| w.contains("krax.floats.bad: animate must be true or false"))
        );
    }

    #[test]
    fn keys_are_keyed_and_false_unbinds_a_default() {
        let (_, cfg) = host_with(
            r#"
            local krax = require("krax")
            krax.keys["alt+d"] = false
            krax.keys["alt+H"] = krax.action.focus("right")
            krax.keys["alt+p"] = function(ctx) end
            "#,
        )
        .unwrap();
        assert!(!cfg.keys.contains_key(&Chord::parse("alt+d").unwrap()));
        assert_eq!(
            cfg.keys.get(&Chord::parse("alt+shift+h").unwrap()),
            Some(&Binding::Action(Action::Focus(Dir::Right)))
        );
        assert_eq!(
            cfg.keys.get(&Chord::parse("alt+p").unwrap()),
            Some(&Binding::Lua(1))
        );
    }

    /// `desc` names a binding in the key menu, as in neovim's keymaps; a
    /// function without one is pointed at instead.
    #[test]
    fn a_binding_may_say_what_it_does() {
        let (host, cfg) = host_with(
            r#"local krax = require("krax")
krax.keys["alt+p"] = { function(ctx) end, desc = "show pane info" }
krax.keys["alt+y"] = { krax.action.float.toggle("fex"), desc = "files" }
local z = krax.action.zoom()
z.desc = "big"
krax.keys["alt+z"] = z

krax.keys["alt+o"] = function(ctx) end
krax.keys["alt+b"] = { krax.action.zoom(), desc = 3 }
"#,
        )
        .unwrap();
        let c = |s: &str| Chord::parse(s).unwrap();
        let desc = |s: &str| cfg.key_desc.get(&c(s)).map(String::as_str);
        assert!(matches!(cfg.keys.get(&c("alt+p")), Some(Binding::Lua(_))));
        assert_eq!(desc("alt+p"), Some("show pane info"));
        assert_eq!(
            cfg.keys.get(&c("alt+y")),
            Some(&Binding::Action(Action::FloatToggle("fex".into())))
        );
        assert_eq!(desc("alt+y"), Some("files"));
        assert_eq!(
            cfg.keys.get(&c("alt+z")),
            Some(&Binding::Action(Action::Zoom))
        );
        assert_eq!(desc("alt+z"), Some("big"));
        assert_eq!(desc("alt+o"), Some("function, init.lua:8"));
        assert_eq!(desc("alt+f"), None, "built-ins describe themselves");
        assert!(!cfg.keys.contains_key(&c("alt+b")));
        assert!(
            host.warnings
                .iter()
                .any(|w| w.contains("krax.keys[\"alt+b\"]: desc must be a string")),
            "{:?}",
            host.warnings
        );
    }

    #[test]
    fn a_load_time_raise_is_fatal_and_names_file_and_line() {
        let err = match host_with("local krax = require('krax')\n\nerror('boom')") {
            Err(e) => e,
            Ok(_) => panic!("expected an error"),
        };
        assert!(err.contains("init.lua:3"), "{err}");
        assert!(err.contains("boom"));
    }

    #[test]
    fn unknown_events_raise_at_load() {
        let err = match host_with("require('krax').on.nope(function() end)") {
            Err(e) => e,
            Ok(_) => panic!("expected an error"),
        };
        assert!(err.contains("unknown event 'nope'"), "{err}");
    }

    #[test]
    fn a_raising_handler_does_not_stop_the_others() {
        let (host, _) = host_with(
            r#"
            local krax = require("krax")
            ran = {}
            krax.on.bell(function() error("first fails") end)
            krax.on.bell(function(ev) table.insert(ran, ev.pane) end)
            "#,
        )
        .unwrap();
        host.fire("bell", &serde_json::json!({ "pane": 7 }));
        let ran: Table = host.lua.globals().get("ran").unwrap();
        assert_eq!(ran.get::<i64>(1).unwrap(), 7);
    }

    #[test]
    fn floats_take_a_git_scope_and_variables() {
        let src = r#"local krax = require("krax")
            krax.floats.agent = { command = "claude", per_git = true, env = { NO_COLOR = 1, MODE = "x y" } }
            krax.floats.bad = { env = { ["A=B"] = "1" } }
            krax.floats.ours = { env = { KRAX_PANE = "1" } }"#;
        let (host, cfg) = host_with(src).unwrap();
        let f = &cfg.floats["agent"];
        assert!(f.per_git && !f.per_cwd);
        assert_eq!(f.env["NO_COLOR"], "1");
        assert_eq!(f.env["MODE"], "x y");
        assert_eq!(host.warnings.len(), 2, "{:?}", host.warnings);
        assert!(!cfg.floats.contains_key("bad"));
    }

    #[test]
    fn floats_parse_and_can_be_removed() {
        let (_, cfg) = host_with(
            r#"
            local krax = require("krax")
            krax.floats.yazi = { command = "yazi", per_cwd = true, width = 90, height = 85 }
            krax.floats.scratch = false
            "#,
        )
        .unwrap();
        let y = &cfg.floats["yazi"];
        assert!(y.per_cwd);
        assert_eq!(y.width, 90);
        assert_eq!(y.command.as_ref().unwrap().last().unwrap(), "yazi");
        assert!(!cfg.floats.contains_key("scratch"));
    }

    #[test]
    fn bad_chords_and_unknown_settings_are_warnings() {
        let (host, _) = host_with(
            r#"
            local krax = require("krax")
            krax.keys["hyper+x"] = krax.action.zoom()
            krax.thmee = "dark"
            "#,
        )
        .unwrap();
        assert!(host.warnings.iter().any(|w| w.contains("hyper")));
        assert!(host.warnings.iter().any(|w| w.contains("krax.thmee")));
    }

    #[test]
    fn live_calls_reach_the_server_state() {
        let (host, _) = host_with("").unwrap();
        let verbs = host.call_live("verbs", &[]).unwrap();
        assert!(
            verbs[0]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "screen_text")
        );
        let sessions = host.call_live("sessions", &[]).unwrap();
        assert_eq!(sessions[0], serde_json::json!([]));
        assert!(
            host.call_live("nope", &[])
                .unwrap_err()
                .contains("no such call")
        );
    }
}
