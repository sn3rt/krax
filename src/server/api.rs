//! The verbs behind `krax.live` (in-process Lua and the socket API share
//! them) and the CLI-only control verbs.

use std::path::Path;

use serde_json::{Value, json};

use super::layout::PaneId;
use super::pty::Env;
use super::state::{ConnId, FloatOp, Loc, SessionId, State, expand_home};
use super::term::ScreenFormat;
use crate::config::{Action, FloatCwd, FloatSpec};

/// The plain-Lua client stub siblings load (`krax lua-api`, `client` verb).
pub const CLIENT_LUA_SRC: &str = include_str!("../lua/krax.lua");

/// What `krax.live` answers — the surface other programs may reach. Nothing
/// here runs a command the caller supplies.
pub const REMOTE_VERBS: &[&str] = &[
    "sessions",
    "session",
    "tabs",
    "panes",
    "pane",
    "floats",
    "screen_text",
    "images",
    "cwd",
    "focus",
    "float_show",
    "float_hide",
    "float_toggle",
    "select_tab",
    "rename",
    "chdir",
    "notify",
    "act",
    "verbs",
    "client",
];

/// Spawn-shaped verbs used by the `krax` CLI. They give a caller what a shell
/// running as the same user already has; they are not part of `krax.live`.
pub const CONTROL_VERBS: &[&str] = &[
    "new_session",
    "kill_session",
    "float_open",
    "send",
    "kill_server",
];

const SCREEN_TEXT_MAX: usize = 2 * 1024 * 1024;

impl State {
    /// Run a `krax.live` verb.
    pub fn live(&mut self, verb: &str, args: &[Value]) -> Result<Vec<Value>, String> {
        let arg = |i: usize| args.get(i).filter(|v| !v.is_null());
        Ok(match verb {
            "verbs" => vec![json!(REMOTE_VERBS)],
            "client" => vec![json!(CLIENT_LUA_SRC)],
            "sessions" => {
                let list: Vec<Value> = self
                    .sessions
                    .iter()
                    .map(|s| self.session_record(s.id))
                    .collect();
                vec![Value::Array(list)]
            }
            "session" => {
                let sid = self.resolve_session(arg(0))?;
                vec![self.session_record(sid)]
            }
            "tabs" => {
                let sid = self.resolve_session(arg(0))?;
                let s = self.session(sid).ok_or("no such session")?;
                let list: Vec<Value> = s
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        json!({
                            "index": i + 1,
                            "id": t.id,
                            "name": t.name,
                            "active": i == s.active,
                            "panes": t.root.panes().len(),
                            "zoomed": t.zoomed,
                        })
                    })
                    .collect();
                vec![Value::Array(list)]
            }
            "panes" => {
                let sid = self.resolve_session(arg(0))?;
                let s = self.session(sid).ok_or("no such session")?;
                let mut ids: Vec<PaneId> = s.tabs.iter().flat_map(|t| t.root.panes()).collect();
                ids.extend(s.floats.iter().map(|f| f.pane));
                let list: Vec<Value> = ids.into_iter().map(|p| self.pane_record(p)).collect();
                vec![Value::Array(list)]
            }
            "pane" => {
                let pid = self.resolve_pane(arg(0))?;
                vec![self.pane_record(pid)]
            }
            "floats" => {
                let sid = self.resolve_session(arg(0))?;
                let s = self.session(sid).ok_or("no such session")?;
                let list: Vec<Value> = s
                    .floats
                    .iter()
                    .map(|f| {
                        json!({
                            "id": f.id,
                            "name": f.name,
                            "key": f.key,
                            "visible": f.visible,
                            "focused": s.float_focus == Some(f.id) && f.visible,
                            "pane": f.pane,
                            "title": f.title,
                        })
                    })
                    .collect();
                vec![Value::Array(list)]
            }
            "screen_text" => {
                // Accepts (pane?, {format = "vt"|"plain"}) in either order.
                let mut pane_sel = None;
                let mut format = ScreenFormat::Plain;
                for a in args {
                    match a {
                        Value::Object(o) => {
                            if o.get("format").and_then(Value::as_str) == Some("vt") {
                                format = ScreenFormat::Vt;
                            }
                        }
                        Value::Null => {}
                        other => pane_sel = Some(other),
                    }
                }
                let pid = self.resolve_pane(pane_sel)?;
                let p = self.panes.get(&pid).ok_or("no such pane")?;
                vec![json!(p.term.screen_text(format, SCREEN_TEXT_MAX))]
            }
            "images" => {
                let pid = self.resolve_pane(arg(0))?;
                let p = self.panes.get(&pid).ok_or("no such pane")?;
                let list: Vec<Value> = p
                    .term
                    .placements()
                    .iter()
                    .map(|pl| {
                        let size = p
                            .term
                            .image_pixels(pl.image_id)
                            .map(|(px, _)| (px.width, px.height));
                        json!({
                            "image": pl.image_id,
                            "placement": pl.placement_id,
                            "virtual": pl.is_virtual,
                            "col": pl.col,
                            "row": pl.row,
                            "cols": pl.cols,
                            "rows": pl.rows,
                            "width": size.map(|s| s.0),
                            "height": size.map(|s| s.1),
                        })
                    })
                    .collect();
                let drawn: Vec<Value> = p
                    .term
                    .drawn_images()
                    .iter()
                    .map(|d| json!({ "image": d.image_id, "col": d.col, "row": d.row, "cols": d.cols, "rows": d.rows }))
                    .collect();
                vec![json!({ "placements": list, "drawn": drawn })]
            }
            "cwd" => {
                let pid = self.resolve_pane(arg(0))?;
                let p = self.panes.get(&pid).ok_or("no such pane")?;
                vec![json!(p.cwd().map(|c| c.to_string_lossy().into_owned()))]
            }
            "focus" => {
                let pid = self.resolve_pane(arg(0))?;
                let (sid, loc) = self.locate(pid).ok_or("no such pane")?;
                let anims = self.config.animations.clone();
                let s = self.session_mut(sid).ok_or("no such session")?;
                match loc {
                    Loc::Tab(ti) => {
                        s.active = ti;
                        s.float_focus = None;
                        let t = s.tab_mut();
                        if t.focused != pid {
                            t.last_focused = Some(t.focused);
                            t.focused = pid;
                        }
                    }
                    Loc::Float(fid) => {
                        let hidden = s.hide_floats_except(Some(fid), &anims);
                        if let Some(i) = s.floats.iter().position(|f| f.id == fid) {
                            let f = s.floats.remove(i);
                            s.floats.push(f);
                            let top = s.floats.len() - 1;
                            s.set_float_visible(top, true, &anims);
                        }
                        s.float_focus = Some(fid);
                        self.float_hide_events(hidden);
                    }
                }
                self.dirty = true;
                vec![json!(true)]
            }
            "float_show" | "float_hide" | "float_toggle" => {
                let name = arg(0)
                    .and_then(Value::as_str)
                    .ok_or("needs a float name")?
                    .to_string();
                let sid = self.resolve_session(arg(1))?;
                let op = match verb {
                    "float_show" => FloatOp::Show,
                    "float_hide" => FloatOp::Hide,
                    _ => FloatOp::Toggle,
                };
                vec![json!(self.float_toggle(sid, &name, op)?)]
            }
            "select_tab" => {
                let sid = self.resolve_session(arg(1))?;
                let index = match arg(0) {
                    Some(Value::Number(n)) => n.as_u64().unwrap_or(1).max(1) as usize - 1,
                    Some(Value::String(name)) => self
                        .session(sid)
                        .and_then(|s| s.tabs.iter().position(|t| &t.name == name))
                        .ok_or_else(|| format!("no tab named '{name}'"))?,
                    _ => return Err("select_tab needs an index or a name".into()),
                };
                vec![json!(self.select_tab(sid, index))]
            }
            "rename" => {
                let name = arg(0)
                    .and_then(Value::as_str)
                    .ok_or("rename needs a new name")?
                    .to_string();
                let sid = self.resolve_session(arg(1))?;
                vec![json!(self.rename_session(sid, &name)?)]
            }
            "chdir" => {
                let dir = arg(0)
                    .and_then(Value::as_str)
                    .ok_or("chdir needs a folder")?
                    .to_string();
                let sid = self.resolve_session(arg(1))?;
                let dir = self.chdir_session(sid, Path::new(&expand_home(&dir)))?;
                vec![json!(dir.to_string_lossy())]
            }
            "notify" => {
                let text = match arg(0) {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => v.to_string(),
                    None => return Err("notify needs text".into()),
                };
                let targets: Vec<_> = match self.ctx_client {
                    Some(c) => vec![c],
                    None => match self.ctx_session_id() {
                        Some(sid) => self.clients_of(sid),
                        None => Vec::new(),
                    },
                };
                for c in &targets {
                    self.set_message(*c, text.clone());
                }
                vec![json!(!targets.is_empty())]
            }
            "act" => {
                let spec = arg(0).ok_or("act needs an action table")?;
                let action = action_from_json(spec)?;
                let cid = self
                    .act_client()
                    .ok_or("no client attached to run the action for")?;
                self.do_action(cid, action);
                vec![json!(true)]
            }
            other => return Err(format!("no such call: {other}")),
        })
    }

    /// The client an action without a client context runs for.
    fn act_client(&self) -> Option<super::state::ClientId> {
        if let Some(c) = self.ctx_client.filter(|c| self.clients.contains_key(c)) {
            return Some(c);
        }
        let sid = self.ctx_session_id()?;
        self.clients
            .values()
            .filter(|c| c.session == sid)
            .max_by_key(|c| c.last_used)
            .map(|c| c.id)
    }

    /// Run a CLI control verb. `Ok(None)` means the reply comes later.
    pub fn control(
        &mut self,
        verb: &str,
        args: &[Value],
        conn: ConnId,
    ) -> Result<Option<Vec<Value>>, String> {
        let arg = |i: usize| args.get(i).filter(|v| !v.is_null());
        match verb {
            "new_session" => {
                let o = arg(0).cloned().unwrap_or(json!({}));
                let name = o.get("name").and_then(Value::as_str).map(str::to_string);
                let cwd = o.get("cwd").and_then(Value::as_str).map(Into::into);
                let command = string_list(o.get("command"));
                let cols = o.get("cols").and_then(Value::as_u64).unwrap_or(80) as u16;
                let rows = o.get("rows").and_then(Value::as_u64).unwrap_or(24) as u16;
                if o.get("attach_existing").and_then(Value::as_bool) == Some(true)
                    && let Some(n) = &name
                    && let Some(s) = self.session_by_name(&crate::paths::sanitize_name(n))
                {
                    return Ok(Some(vec![json!(s.name)]));
                }
                let env = o
                    .get("env")
                    .cloned()
                    .and_then(|e| serde_json::from_value::<Vec<(String, String)>>(e).ok())
                    .filter(|e| !e.is_empty())
                    .map(Env::new);
                let sid = self.new_session(name, cwd, command, cols, rows, env)?;
                let name = self
                    .session(sid)
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                Ok(Some(vec![json!(name)]))
            }
            "kill_session" => {
                let sid = self.resolve_session(arg(0))?;
                self.remove_session(sid);
                Ok(Some(vec![json!(true)]))
            }
            "kill_server" => {
                for cid in self.clients.keys().copied().collect::<Vec<_>>() {
                    self.detach_client(cid, "server exited");
                }
                self.quit = true;
                Ok(Some(vec![json!(true)]))
            }
            "send" => {
                let pid = self.resolve_pane(arg(0))?;
                let text = arg(1).and_then(Value::as_str).ok_or("send needs text")?;
                let p = self.panes.get_mut(&pid).ok_or("no such pane")?;
                p.term.scroll_bottom();
                p.pty.write(text.as_bytes());
                Ok(Some(vec![json!(true)]))
            }
            "float_open" => {
                let o = arg(0).cloned().unwrap_or(json!({}));
                let sid = self.resolve_session(o.get("session"))?;
                let command = string_list(o.get("command"));
                let mut spec = FloatSpec {
                    command,
                    ..FloatSpec::default()
                };
                if let Some(w) = o.get("width").and_then(Value::as_u64) {
                    spec.width = w.clamp(10, 100) as u16;
                }
                if let Some(h) = o.get("height").and_then(Value::as_u64) {
                    spec.height = h.clamp(10, 100) as u16;
                }
                if let Some(t) = o.get("title").and_then(Value::as_str) {
                    spec.title = Some(t.to_string());
                }
                if let Some(c) = o.get("close_on_exit").and_then(Value::as_bool) {
                    spec.close_on_exit = c;
                }
                if let Some(a) = o.get("animate").and_then(Value::as_bool) {
                    spec.animate = a;
                }
                if let Some(env) = o.get("env").and_then(Value::as_object) {
                    for (k, v) in env {
                        crate::config::check_env_name(k)?;
                        let v = v
                            .as_str()
                            .ok_or_else(|| format!("env.{k} must be a string"))?;
                        spec.env.insert(k.clone(), v.to_string());
                    }
                }
                let cwd = match o.get("cwd").and_then(Value::as_str) {
                    Some(c) => {
                        spec.cwd = FloatCwd::Path(c.to_string());
                        Some(c.into())
                    }
                    None => self.float_cwd(sid, &spec),
                };
                let wait = o.get("wait").and_then(Value::as_bool) == Some(true);
                let id = self.next_id();
                let name = o
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("float-{id}"));
                let fid = self.open_float(
                    sid,
                    name.clone(),
                    String::new(),
                    spec,
                    cwd,
                    wait.then_some(conn),
                )?;
                if wait {
                    Ok(None)
                } else {
                    Ok(Some(vec![json!({ "id": fid, "name": name })]))
                }
            }
            other => Err(format!("no such call: {other}")),
        }
    }

    pub fn session_record(&self, sid: SessionId) -> Value {
        let Some(s) = self.session(sid) else {
            return Value::Null;
        };
        let attached = self.clients.values().filter(|c| c.session == sid).count();
        json!({
            "id": s.id,
            "name": s.name,
            "cwd": s.cwd.to_string_lossy(),
            "tabs": s.tabs.len(),
            "active_tab": s.active + 1,
            "floats": s.floats.len(),
            "attached": attached,
            "created": s.created,
            "current": self.ctx_session_id() == Some(sid),
            "cols": s.cols,
            "rows": s.rows,
        })
    }

    pub fn pane_record(&self, pid: PaneId) -> Value {
        let Some(p) = self.panes.get(&pid) else {
            return Value::Null;
        };
        let loc = self.locate(pid);
        let session = loc.and_then(|(sid, _)| self.session(sid));
        let (tab, float) = match loc {
            Some((_, Loc::Tab(i))) => (json!(i + 1), Value::Null),
            Some((sid, Loc::Float(fid))) => (
                Value::Null,
                self.session(sid)
                    .and_then(|s| s.floats.iter().find(|f| f.id == fid))
                    .map(|f| json!(f.name))
                    .unwrap_or(Value::Null),
            ),
            None => (Value::Null, Value::Null),
        };
        json!({
            "id": pid,
            "session": session.map(|s| s.name.clone()),
            "tab": tab,
            "float": float,
            "cols": p.term.cols(),
            "rows": p.term.rows(),
            "title": p.term.title(),
            "cwd": p.cwd().map(|c| c.to_string_lossy().into_owned()),
            "process": p.process,
            "pid": p.pty.pid(),
            "focused": session.is_some_and(|s| s.focused_pane() == pid),
            "exited": p.exited,
        })
    }

    pub fn resolve_session(&self, sel: Option<&Value>) -> Result<SessionId, String> {
        match sel {
            None | Some(Value::Null) => self
                .ctx_session_id()
                .ok_or_else(|| "no sessions".to_string()),
            Some(Value::String(s)) if s == "current" => {
                self.ctx_session_id().ok_or_else(|| "no sessions".into())
            }
            Some(Value::String(s)) => self
                .find_session(s)
                .ok_or_else(|| format!("no session '{s}'")),
            Some(Value::Number(n)) => {
                let id = n.as_u64().unwrap_or(0) as SessionId;
                self.session(id)
                    .map(|s| s.id)
                    .ok_or_else(|| format!("no session {id}"))
            }
            Some(other) => Err(format!("bad session selector: {other}")),
        }
    }

    pub fn resolve_pane(&self, sel: Option<&Value>) -> Result<PaneId, String> {
        let focused = || -> Result<PaneId, String> {
            let sid = self.ctx_session_id().ok_or("no sessions")?;
            Ok(self.session(sid).ok_or("no such session")?.focused_pane())
        };
        match sel {
            None | Some(Value::Null) => focused(),
            Some(Value::String(s)) if s == "focused" || s == "current" => focused(),
            Some(Value::String(s)) => {
                let id: PaneId = s
                    .trim_start_matches('%')
                    .parse()
                    .map_err(|_| format!("bad pane selector '{s}'"))?;
                self.panes
                    .contains_key(&id)
                    .then_some(id)
                    .ok_or_else(|| format!("no pane {id}"))
            }
            Some(Value::Number(n)) => {
                let id = n.as_u64().unwrap_or(0) as PaneId;
                self.panes
                    .contains_key(&id)
                    .then_some(id)
                    .ok_or_else(|| format!("no pane {id}"))
            }
            Some(other) => Err(format!("bad pane selector: {other}")),
        }
    }
}

fn string_list(v: Option<&Value>) -> Option<Vec<String>> {
    match v? {
        Value::String(s) => Some(vec!["/bin/sh".into(), "-c".into(), s.clone()]),
        Value::Array(items) => {
            let list: Vec<String> = items
                .iter()
                .filter_map(|i| i.as_str().map(str::to_string))
                .collect();
            (!list.is_empty()).then_some(list)
        }
        _ => None,
    }
}

/// `{"__krax_action": "focus", "dir": "left"}` (what `krax.action.*` builds).
pub fn action_from_json(v: &Value) -> Result<Action, String> {
    let name = v
        .get("__krax_action")
        .or_else(|| v.get("action"))
        .and_then(Value::as_str)
        .ok_or("not an action table")?;
    let arg = ["dir", "name", "text", "kind"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str));
    let num = ["amount", "index"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_i64));
    Action::from_parts(name, arg, num)
}
