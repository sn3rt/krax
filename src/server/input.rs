//! What clients do: keys (per mode), paste, mouse, resize — and the actions
//! keybindings trigger.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;

use super::copymode::{self, Word};
use super::help::HelpState;
use super::layout::{Axis, Dir, PaneId, auto_axis, can_split, neighbour};
use super::render::shorten_home;
use super::state::{
    ClientId, FloatOp, Job, Loc, Mode, Pane, PickerEntry, PickerState, PromptKind, PromptState,
    ScrollState, SessionId, State, base64, expand_home, float_rect, tab_rects,
};
use crate::config::{Action, Binding, SplitKind};
use crate::keys::{Chord, KeyCode, KeyEvent, KeyKind, Mods};
use crate::proto::{ClientMsg, MouseButton, MouseEvent, MouseKind, ServerMsg};

/// Clicks this close together count as a double or triple click (forn's).
const MULTI_CLICK: Duration = Duration::from_millis(350);

impl State {
    pub fn client_msg(&mut self, cid: ClientId, msg: ClientMsg) {
        let now = self.tick();
        let Some(c) = self.clients.get_mut(&cid) else {
            return;
        };
        c.last_used = now;
        let sid = c.session;
        if let Some(s) = self.session_mut(sid) {
            s.last_used = now;
        }
        match msg {
            ClientMsg::Key(ev) => self.handle_key(cid, ev),
            ClientMsg::Paste(text) => self.handle_paste(cid, &text),
            ClientMsg::Mouse(ev) => self.handle_mouse(cid, ev),
            ClientMsg::Resize {
                cols,
                rows,
                cell_w,
                cell_h,
            } => {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.cols = cols.max(10);
                    c.rows = rows.max(3);
                    c.prev = None;
                }
                self.set_cell_px(cell_w, cell_h);
                self.resize_session(sid);
            }
            ClientMsg::Focus(focused) => {
                if let Some(s) = self.session(sid) {
                    let pane = s.focused_pane();
                    if let Some(p) = self.panes.get_mut(&pane) {
                        let bytes = p.term.encode_focus(focused);
                        p.pty.write(&bytes);
                    }
                }
            }
        }
    }

    fn client_session(&self, cid: ClientId) -> Option<SessionId> {
        self.clients.get(&cid).map(|c| c.session)
    }

    // -------------------------------------------------------------- keys

    fn handle_key(&mut self, cid: ClientId, ev: KeyEvent) {
        if ev.kind == KeyKind::Release {
            return;
        }
        let Some(c) = self.clients.get(&cid) else {
            return;
        };
        let mode = c.mode.clone();
        let chord = Chord::from_event(&ev);
        match mode {
            Mode::Normal => {
                if let Some(b) = self.config.keys.get(&chord).cloned() {
                    self.run_binding(cid, b);
                    return;
                }
                self.key_to_pane(cid, &ev);
            }
            Mode::Locked => {
                if self.config.lock_chords().contains(&chord) {
                    self.set_mode(cid, Mode::Normal);
                    self.set_message(cid, "unlocked");
                } else {
                    self.key_to_pane(cid, &ev);
                }
            }
            Mode::Scroll(st) => self.scroll_key(cid, st, &ev, chord),
            Mode::Picker(p) => self.picker_key(cid, p, &ev),
            Mode::Prompt(p) => self.prompt_key(cid, p, &ev),
            Mode::Help(h) => self.help_key(cid, h, &ev, chord),
        }
    }

    fn run_binding(&mut self, cid: ClientId, b: Binding) {
        match b {
            Binding::Action(a @ (Action::ClosePane | Action::TabClose))
                if self.config.confirm_close =>
            {
                self.ask_to_close(cid, &a)
            }
            Binding::Action(a) => self.do_action(cid, a),
            Binding::Lua(index) => self.jobs.push(Job::Key { client: cid, index }),
        }
    }

    /// The key menu: j/k (or the arrows) move, enter runs the highlighted
    /// binding, q or esc closes. An Alt chord does what it always does, so
    /// the menu never stands in the way; alt+? again closes it.
    fn help_key(&mut self, cid: ClientId, mut h: HelpState, ev: &KeyEvent, chord: Chord) {
        if ev.mods.alt() {
            if let Some(b) = self.config.keys.get(&chord).cloned() {
                self.set_mode(cid, Mode::Normal);
                if b != Binding::Action(Action::Help) {
                    self.run_binding(cid, b);
                }
            }
            return;
        }
        let ctrl = ev.mods.ctrl();
        match ev.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.set_mode(cid, Mode::Normal);
                return;
            }
            KeyCode::Enter => {
                if let Some(b) = h.selected_run().cloned() {
                    self.set_mode(cid, Mode::Normal);
                    self.run_binding(cid, b);
                    return;
                }
            }
            KeyCode::Char('j') | KeyCode::Down => h.step(1),
            KeyCode::Char('n') if ctrl => h.step(1),
            KeyCode::Char('k') | KeyCode::Up => h.step(-1),
            KeyCode::Char('p') if ctrl => h.step(-1),
            KeyCode::Char('d') if ctrl => h.step(10),
            KeyCode::PageDown => h.step(10),
            KeyCode::Char('u') if ctrl => h.step(-10),
            KeyCode::PageUp => h.step(-10),
            KeyCode::Char('g') | KeyCode::Home => h.first(),
            KeyCode::Char('G') | KeyCode::End => h.last(),
            _ => {}
        }
        self.set_mode(cid, Mode::Help(h));
    }

    fn set_mode(&mut self, cid: ClientId, mode: Mode) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.mode = mode;
        }
        self.dirty = true;
    }

    fn key_to_pane(&mut self, cid: ClientId, ev: &KeyEvent) {
        let Some(sid) = self.client_session(cid) else {
            return;
        };
        let Some(s) = self.session(sid) else { return };
        let pane = s.focused_pane();
        let float = s.focused_float().map(|f| f.id);
        // A float that stayed open after its program exited closes on any key.
        if let Some(fid) = float
            && self.panes.get(&pane).is_some_and(|p| p.exited.is_some())
        {
            self.remove_float(sid, fid, None);
            return;
        }
        if let Some(p) = self.panes.get_mut(&pane) {
            // Typing drops a mouse selection, as in forn.
            if ev.kind != KeyKind::Release {
                p.term.clear_selection();
            }
            p.term.scroll_bottom();
            let bytes = p.term.encode_key(ev);
            p.pty.write(&bytes);
        }
    }

    fn handle_paste(&mut self, cid: ClientId, text: &str) {
        let Some(c) = self.clients.get_mut(&cid) else {
            return;
        };
        if let Mode::Prompt(p) = &mut c.mode {
            p.input.push_str(&text.replace(['\r', '\n'], " "));
            self.dirty = true;
            return;
        }
        if !matches!(c.mode, Mode::Normal | Mode::Locked) {
            return;
        }
        let sid = c.session;
        let Some(s) = self.session(sid) else { return };
        let pane = s.focused_pane();
        self.paste_into(pane, text);
    }

    fn paste_into(&mut self, pane: PaneId, text: &str) {
        if let Some(p) = self.panes.get_mut(&pane) {
            p.term.clear_selection();
            p.term.scroll_bottom();
            let bytes = p.term.encode_paste(text);
            p.pty.write(&bytes);
        }
    }

    // ----------------------------------------------------------- actions

    pub fn do_action(&mut self, cid: ClientId, action: Action) {
        let Some(sid) = self.client_session(cid) else {
            return;
        };
        let name = action.name();
        let result: Result<(), String> = match action {
            Action::Focus(dir) => {
                self.focus_dir(sid, dir);
                Ok(())
            }
            Action::Resize(dir, n) => {
                self.resize_dir(sid, dir, n);
                Ok(())
            }
            Action::Split(kind) => self.split(sid, kind),
            Action::ClosePane => {
                self.close_focused(sid);
                Ok(())
            }
            Action::Zoom => {
                if let Some(s) = self.session_mut(sid) {
                    s.float_focus = None;
                    let t = s.tab_mut();
                    if t.root.panes().len() > 1 || t.zoomed {
                        t.zoomed = !t.zoomed;
                    }
                }
                self.relayout(sid);
                Ok(())
            }
            Action::Equalize => {
                if let Some(s) = self.session_mut(sid) {
                    s.tab_mut().root.equalize();
                }
                self.relayout(sid);
                Ok(())
            }
            Action::Swap(dir) => self.swap_dir(sid, dir),
            Action::Rotate => {
                if let Some(s) = self.session_mut(sid) {
                    let t = s.tab_mut();
                    t.root.rotate();
                    t.zoomed = false;
                }
                self.relayout(sid);
                Ok(())
            }
            Action::PaneToTab(to) => self.move_pane_to_tab(sid, to),
            Action::TabNew => {
                let cwd = self.focused_tile_cwd(sid);
                self.new_tab(sid, cwd)
            }
            Action::TabNext | Action::TabPrev => {
                if let Some(s) = self.session(sid) {
                    let n = s.tabs.len();
                    let i = if action == Action::TabNext {
                        (s.active + 1) % n
                    } else {
                        (s.active + n - 1) % n
                    };
                    self.select_tab(sid, i);
                }
                Ok(())
            }
            Action::TabLast => {
                if let Some(i) = self.session(sid).and_then(|s| s.last_tab) {
                    self.select_tab(sid, i);
                }
                Ok(())
            }
            Action::TabSelect(n) => {
                self.select_tab(sid, n.saturating_sub(1));
                Ok(())
            }
            Action::TabRename => {
                let current = self
                    .session(sid)
                    .map(|s| s.tab().name.clone())
                    .unwrap_or_default();
                self.open_prompt(cid, PromptKind::RenameTab, "rename tab", current, false);
                Ok(())
            }
            Action::TabClose => {
                if let Some(i) = self.session(sid).map(|s| s.active) {
                    self.remove_tab(sid, i);
                }
                Ok(())
            }
            Action::FloatToggle(name) => self.float_toggle(sid, &name, FloatOp::Toggle).map(|_| ()),
            Action::FloatShow(name) => self.float_toggle(sid, &name, FloatOp::Show).map(|_| ()),
            Action::FloatHide(name) => self.float_toggle(sid, &name, FloatOp::Hide).map(|_| ()),
            Action::FloatHideAll => {
                self.hide_all_floats(sid);
                Ok(())
            }
            Action::SessionPicker => {
                self.open_picker(cid);
                Ok(())
            }
            Action::SessionNext | Action::SessionPrev => {
                let n = self.sessions.len();
                if let Some(i) = self.sessions.iter().position(|s| s.id == sid)
                    && n > 1
                {
                    let j = if action == Action::SessionNext {
                        (i + 1) % n
                    } else {
                        (i + n - 1) % n
                    };
                    let target = self.sessions[j].id;
                    self.switch_client(cid, target);
                }
                Ok(())
            }
            Action::SessionNew => {
                self.open_prompt(
                    cid,
                    PromptKind::NewSession,
                    "new session",
                    String::new(),
                    false,
                );
                Ok(())
            }
            Action::SessionRename => {
                let current = self
                    .session(sid)
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                self.open_prompt(
                    cid,
                    PromptKind::RenameSession(sid),
                    "rename session",
                    current,
                    false,
                );
                Ok(())
            }
            Action::SessionCd => {
                let dir = self
                    .session(sid)
                    .and_then(|s| self.start_dir(sid, s.focused_pane()))
                    .unwrap_or_default();
                let current = shorten_home(&dir.to_string_lossy());
                let kind = PromptKind::SessionCd(sid, dir);
                self.open_prompt(cid, kind, "session folder", current, false);
                Ok(())
            }
            Action::Detach => {
                self.detach_client(cid, "detached");
                Ok(())
            }
            Action::Lock => {
                let locked = matches!(self.clients.get(&cid).map(|c| &c.mode), Some(Mode::Locked));
                self.set_mode(cid, if locked { Mode::Normal } else { Mode::Locked });
                if locked {
                    self.set_message(cid, "unlocked");
                }
                Ok(())
            }
            Action::Scroll => {
                self.enter_scroll(cid);
                Ok(())
            }
            Action::Copy => {
                let pane = self.session(sid).map(|s| s.focused_pane());
                if !pane.is_some_and(|p| self.copy_selection(cid, p)) {
                    self.set_message(cid, "nothing selected");
                }
                Ok(())
            }
            Action::Reload => {
                self.jobs.push(Job::Reload { client: Some(cid) });
                Ok(())
            }
            Action::Help => {
                let h = HelpState::new(&self.config.keys, &self.config.key_desc);
                self.set_mode(cid, Mode::Help(h));
                Ok(())
            }
            Action::Send(text) => {
                if let Some(s) = self.session(sid) {
                    let pane = s.focused_pane();
                    if let Some(p) = self.panes.get_mut(&pane) {
                        p.pty.write(text.as_bytes());
                    }
                }
                Ok(())
            }
        };
        if let Err(e) = result {
            self.set_message(cid, format!("{name}: {e}"));
        }
        self.dirty = true;
    }

    pub fn detach_client(&mut self, cid: ClientId, why: &str) {
        let Some(c) = self.clients.get(&cid) else {
            return;
        };
        let name = self
            .session(c.session)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        self.outbox.push((
            c.conn,
            ServerMsg::Exit {
                message: format!("[{why} (from session {name})]"),
                code: 0,
            },
        ));
        self.client_gone(cid);
    }

    /// The client's connection is gone (or it detached).
    pub fn client_gone(&mut self, cid: ClientId) {
        let Some(c) = self.clients.remove(&cid) else {
            return;
        };
        let name = self
            .session(c.session)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        self.jobs.push(Job::Event {
            name: "detach",
            payload: json!({ "session": name, "client": cid }),
        });
        self.resize_session(c.session);
    }

    pub fn focused_tile_cwd(&self, sid: SessionId) -> Option<PathBuf> {
        self.start_dir(sid, self.session(sid)?.tab().focused)
    }

    fn focus_pane(&mut self, sid: SessionId, pane: PaneId) {
        let Some(s) = self.session(sid) else { return };
        let old = s.focused_pane();
        if old == pane && s.float_focus.is_none() {
            return;
        }
        if let Some(p) = self.panes.get_mut(&old) {
            let b = p.term.encode_focus(false);
            p.pty.write(&b);
        }
        if let Some(p) = self.panes.get_mut(&pane) {
            let b = p.term.encode_focus(true);
            p.pty.write(&b);
        }
        let Some(s) = self.session_mut(sid) else {
            return;
        };
        if let Some(i) = s.floats.iter().position(|f| f.pane == pane) {
            // Raise the float and give it focus.
            let fl = s.floats.remove(i);
            s.float_focus = Some(fl.id);
            s.floats.push(fl);
        } else {
            s.float_focus = None;
            let t = s.tab_mut();
            if t.focused != pane {
                t.last_focused = Some(t.focused);
                t.focused = pane;
            }
        }
        self.dirty = true;
    }

    fn focus_dir(&mut self, sid: SessionId, dir: Dir) {
        let Some(s) = self.session(sid) else { return };
        if s.focused_float().is_some() {
            // Directional focus leaves the float for the tiled layout.
            let pane = s.tab().focused;
            self.focus_pane(sid, pane);
            return;
        }
        let t = s.tab();
        let (rects, _) = tab_rects(t, s.area(), false);
        if let Some(next) = neighbour(&rects, t.focused, dir, t.last_focused) {
            let was_zoomed = t.zoomed;
            self.focus_pane(sid, next);
            if was_zoomed {
                if let Some(s) = self.session_mut(sid) {
                    s.tab_mut().zoomed = false;
                }
                self.relayout(sid);
            }
        }
    }

    /// Trade places with the neighbour in `dir`; focus stays with the pane.
    fn swap_dir(&mut self, sid: SessionId, dir: Dir) -> Result<(), String> {
        let s = self.session_mut(sid).ok_or("no such session")?;
        if s.focused_float().is_some() {
            return Err("a float has focus".into());
        }
        let area = s.area();
        let t = s.tab_mut();
        let (rects, _) = tab_rects(t, area, false);
        if let Some(other) = neighbour(&rects, t.focused, dir, t.last_focused) {
            t.root.swap(t.focused, other);
            t.zoomed = false;
            self.relayout(sid);
        }
        Ok(())
    }

    fn resize_dir(&mut self, sid: SessionId, dir: Dir, cells: u16) {
        let Some(s) = self.session_mut(sid) else {
            return;
        };
        let area = s.area();
        if let Some(fid) = s.focused_float().map(|f| f.id) {
            let f = s
                .floats
                .iter_mut()
                .find(|f| f.id == fid)
                .expect("focused float exists");
            let step = 5;
            match dir {
                Dir::Right => f.spec.width = (f.spec.width + step).min(100),
                Dir::Left => f.spec.width = f.spec.width.saturating_sub(step).max(10),
                Dir::Down => f.spec.height = (f.spec.height + step).min(100),
                Dir::Up => f.spec.height = f.spec.height.saturating_sub(step).max(10),
            }
        } else {
            let t = s.tab_mut();
            let focused = t.focused;
            t.root.resize(focused, dir, cells, area);
        }
        self.relayout(sid);
    }

    fn split(&mut self, sid: SessionId, kind: SplitKind) -> Result<(), String> {
        let cwd = self.focused_tile_cwd(sid);
        let (target, rect, name, env) = {
            let s = self.session(sid).ok_or("no such session")?;
            let t = s.tab();
            let (rects, _) = tab_rects(t, s.area(), false);
            let r = rects
                .iter()
                .find(|(id, _)| *id == t.focused)
                .map(|(_, r)| *r)
                .ok_or("focused pane has no place")?;
            (t.focused, r, s.name.clone(), s.env.clone())
        };
        let axis = match kind {
            SplitKind::Right => Axis::X,
            SplitKind::Down => Axis::Y,
            SplitKind::Auto => auto_axis(rect),
        };
        if !can_split(rect, axis) {
            return Err("pane too small to split".into());
        }
        let (w, h) = match axis {
            Axis::X => ((rect.w - 1) / 2, rect.h),
            Axis::Y => (rect.w, (rect.h - 1) / 2),
        };
        let argv = self.config.shell_argv();
        let pane = self.spawn_pane(argv, cwd, &name, w, h, env.into())?;
        let s = self.session_mut(sid).ok_or("no such session")?;
        s.float_focus = None;
        let t = s.tab_mut();
        t.zoomed = false;
        t.root.split(target, pane, axis);
        t.last_focused = Some(target);
        t.focused = pane;
        self.relayout(sid);
        Ok(())
    }

    /// `krax.confirm_close`: a key that closes something asks first. Closing
    /// from Lua or the API does not come through here.
    fn ask_to_close(&mut self, cid: ClientId, action: &Action) {
        let Some(s) = self.client_session(cid).and_then(|sid| self.session(sid)) else {
            return;
        };
        let (kind, what) = if *action == Action::TabClose {
            (
                PromptKind::CloseTab(s.tab().id),
                format!("tab {}", s.tab().name),
            )
        } else {
            let pane = s.focused_pane();
            let name = match s.focused_float() {
                Some(f) => f.title.clone(),
                None => self
                    .panes
                    .get(&pane)
                    .map(|p| p.process.clone())
                    .unwrap_or_default(),
            };
            (PromptKind::ClosePane(pane), name)
        };
        self.open_prompt(
            cid,
            kind,
            &format!("close {what}? (y/n)"),
            String::new(),
            false,
        );
    }

    /// The answer was yes. What was asked about may be gone by now.
    fn close_confirmed(&mut self, kind: &PromptKind) {
        match *kind {
            PromptKind::ClosePane(pane) => match self.locate(pane) {
                Some((sid, Loc::Float(fid))) => self.remove_float(sid, fid, None),
                Some(_) => self.pane_exited(pane, 0),
                None => {}
            },
            PromptKind::CloseTab(tab) => {
                let at = self.sessions.iter().find_map(|s| {
                    let i = s.tabs.iter().position(|t| t.id == tab)?;
                    Some((s.id, i))
                });
                if let Some((sid, i)) = at {
                    self.remove_tab(sid, i);
                }
            }
            _ => {}
        }
    }

    fn close_focused(&mut self, sid: SessionId) {
        let Some(s) = self.session(sid) else { return };
        if let Some(fid) = s.focused_float().map(|f| f.id) {
            self.remove_float(sid, fid, None);
        } else {
            let pane = s.tab().focused;
            self.pane_exited(pane, 0);
        }
    }

    // ------------------------------------------------------------ scroll

    fn enter_scroll(&mut self, cid: ClientId) {
        let Some(sid) = self.client_session(cid) else {
            return;
        };
        let Some(s) = self.session(sid) else { return };
        let pane = s.focused_pane();
        let Some(p) = self.panes.get_mut(&pane) else {
            return;
        };
        // The cursor is only as fresh as the last frame.
        p.term.refresh();
        // Start where the program's cursor is, if that's in view.
        let cur = p.term.cursor();
        let (row, col) = if p.term.scroll_offset() == 0 {
            (cur.y, cur.x.min(p.term.cols() - 1))
        } else {
            (p.term.rows().saturating_sub(1), 0)
        };
        self.set_mode(
            cid,
            Mode::Scroll(ScrollState {
                pane,
                row,
                col,
                anchor: None,
                lines: false,
                query: None,
                backward: false,
            }),
        );
    }

    fn scroll_key(&mut self, cid: ClientId, mut st: ScrollState, ev: &KeyEvent, chord: Chord) {
        let Some(p) = self.panes.get_mut(&st.pane) else {
            self.set_mode(cid, Mode::Normal);
            return;
        };
        let rows = p.term.rows();
        let half = (rows / 2).max(1) as isize;
        let last_col = p.term.cols() - 1;
        let ctrl = ev.mods.ctrl();
        let exit_chord = self
            .config
            .keys
            .get(&chord)
            .is_some_and(|b| matches!(b, Binding::Action(Action::Scroll)));
        let total = p.term.total_lines();
        let line = p.term.viewport_top() + st.row as usize;
        let columns = |p: &Pane, line: usize| copymode::columns(p.term.line_text(line).trim_end());
        // Where the cursor goes, for keys that move it through the text.
        let mut to = (line, st.col);
        // The chord spells a shifted letter one way whatever the terminal sent.
        let code = match chord.code {
            KeyCode::Char(c) if chord.mods.shift() => KeyCode::Char(c.to_ascii_uppercase()),
            code => code,
        };
        match code {
            KeyCode::Esc => return self.leave_scroll(cid, st.pane),
            KeyCode::Char('q') if !ctrl => return self.leave_scroll(cid, st.pane),
            _ if exit_chord => return self.leave_scroll(cid, st.pane),
            KeyCode::Char('d') if ctrl => p.term.scroll(half),
            KeyCode::Char('u') if ctrl => p.term.scroll(-half),
            KeyCode::Char('f') if ctrl => p.term.scroll(rows as isize),
            KeyCode::Char('b') if ctrl => p.term.scroll(-(rows as isize)),
            KeyCode::PageDown => p.term.scroll(rows as isize),
            KeyCode::PageUp => p.term.scroll(-(rows as isize)),
            KeyCode::Char('[') => p.term.jump_prompt(-1),
            KeyCode::Char(']') => p.term.jump_prompt(1),
            KeyCode::Char('y') | KeyCode::Enter => return self.copy_scroll(cid, &st),
            KeyCode::Char('/') | KeyCode::Char('?') => {
                st.backward = code == KeyCode::Char('?');
                let label = if st.backward { "search up" } else { "search" };
                self.open_prompt(cid, PromptKind::Search(st), label, String::new(), false);
                return;
            }
            KeyCode::Char('n') => return self.search(cid, st, false),
            KeyCode::Char('N') => return self.search(cid, st, true),
            KeyCode::Char('v') | KeyCode::Char(' ') | KeyCode::Char('V') if !ctrl => {
                let lines = code == KeyCode::Char('V');
                if st.anchor.is_none() {
                    st.anchor = Some((line, st.col));
                } else if st.lines == lines {
                    st.anchor = None;
                }
                st.lines = lines;
            }
            KeyCode::Char('j') | KeyCode::Down if !ctrl => to.0 = (line + 1).min(total - 1),
            KeyCode::Char('k') | KeyCode::Up if !ctrl => to.0 = line.saturating_sub(1),
            KeyCode::Char('h') | KeyCode::Left if !ctrl => to.1 = st.col.saturating_sub(1),
            KeyCode::Char('l') | KeyCode::Right if !ctrl => to.1 = (st.col + 1).min(last_col),
            KeyCode::Char('0') => to.1 = 0,
            KeyCode::Char('^') => {
                let text = columns(p, line);
                to.1 = text.iter().position(|c| !c.is_whitespace()).unwrap_or(0) as u16;
            }
            KeyCode::Char('$') => to.1 = columns(p, line).len().saturating_sub(1) as u16,
            KeyCode::Char(c @ ('w' | 'b' | 'e')) if !ctrl => {
                let motion = match c {
                    'w' => Word::Next,
                    'b' => Word::Back,
                    _ => Word::End,
                };
                to = copymode::word(to, total, motion, |y| columns(p, y));
            }
            KeyCode::Char('g') | KeyCode::Home => to.0 = 0,
            KeyCode::Char('G') | KeyCode::End => to.0 = total - 1,
            _ => {}
        }
        if to != (line, st.col) {
            st.row = p.term.reveal(to.0, false);
            st.col = to.1.min(last_col);
        }
        self.set_mode(cid, Mode::Scroll(st));
    }

    fn leave_scroll(&mut self, cid: ClientId, pane: PaneId) {
        if let Some(p) = self.panes.get_mut(&pane) {
            p.term.scroll_bottom();
        }
        self.set_mode(cid, Mode::Normal);
    }

    /// Copy what is marked, or the cursor's line, and leave scroll mode.
    fn copy_scroll(&mut self, cid: ClientId, st: &ScrollState) {
        let Some(p) = self.panes.get(&st.pane) else {
            self.set_mode(cid, Mode::Normal);
            return;
        };
        let cur = (p.term.viewport_top() + st.row as usize, st.col);
        let lines = st.lines || st.anchor.is_none();
        let (mut a, mut b) = (
            cur.min(st.anchor.unwrap_or(cur)),
            cur.max(st.anchor.unwrap_or(cur)),
        );
        if lines {
            a.1 = 0;
            b.1 = p.term.cols() - 1;
        }
        let text = p.term.text_between(a, b).unwrap_or_default();
        self.leave_scroll(cid, st.pane);
        if text.is_empty() {
            self.set_message(cid, "nothing to copy");
            return;
        }
        self.copy_text(cid, text);
        let n = b.0 - a.0 + 1;
        self.set_message(
            cid,
            match (lines, n) {
                (false, _) => "copied".to_string(),
                (true, 1) => "copied 1 line".to_string(),
                (true, n) => format!("copied {n} lines"),
            },
        );
    }

    /// Go to the next match of the last search, or the other way with
    /// `reverse`.
    fn search(&mut self, cid: ClientId, mut st: ScrollState, reverse: bool) {
        if let Some(p) = self.panes.get_mut(&st.pane)
            && let Some(q) = &st.query
        {
            let from = (p.term.viewport_top() + st.row as usize, st.col);
            let hit = copymode::search(&p.term.all_lines(), q, from, st.backward != reverse);
            let note = match hit {
                Some((_, false)) => None,
                Some((_, true)) => Some("search went round".to_string()),
                None => Some(format!("not found: {q}")),
            };
            if let Some(((line, col), _)) = hit {
                st.row = p.term.reveal(line, true);
                st.col = col;
            }
            if let Some(n) = note {
                self.set_message(cid, n);
            }
        }
        self.set_mode(cid, Mode::Scroll(st));
    }

    // ------------------------------------------------------------ picker

    pub fn open_picker(&mut self, cid: ClientId) {
        let current = self.client_session(cid);
        let mut entries = Vec::new();
        let mut selected = 0;
        for s in &self.sessions {
            if Some(s.id) == current {
                selected = entries.len();
            }
            entries.push(PickerEntry::Session(s.id));
            for i in 0..s.tabs.len() {
                entries.push(PickerEntry::Tab(s.id, i));
            }
        }
        self.set_mode(cid, Mode::Picker(PickerState { entries, selected }));
    }

    fn picker_key(&mut self, cid: ClientId, mut p: PickerState, ev: &KeyEvent) {
        let n = p.entries.len();
        if n == 0 {
            self.set_mode(cid, Mode::Normal);
            return;
        }
        let ctrl = ev.mods.ctrl();
        match ev.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.set_mode(cid, Mode::Normal);
                return;
            }
            KeyCode::Char('j') | KeyCode::Down => p.selected = (p.selected + 1) % n,
            KeyCode::Char('n') if ctrl => p.selected = (p.selected + 1) % n,
            KeyCode::Char('k') | KeyCode::Up => p.selected = (p.selected + n - 1) % n,
            KeyCode::Char('p') if ctrl => p.selected = (p.selected + n - 1) % n,
            KeyCode::Char(c @ '1'..='9') => {
                // Jump to the n-th session.
                let want = c as usize - '0' as usize;
                if let Some(i) = p
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| matches!(e, PickerEntry::Session(_)))
                    .nth(want - 1)
                    .map(|(i, _)| i)
                {
                    p.selected = i;
                }
            }
            KeyCode::Enter | KeyCode::Char('l') => {
                let entry = p.entries[p.selected].clone();
                self.set_mode(cid, Mode::Normal);
                match entry {
                    PickerEntry::Session(sid) => self.switch_client(cid, sid),
                    PickerEntry::Tab(sid, ti) => {
                        self.switch_client(cid, sid);
                        self.select_tab(sid, ti);
                    }
                }
                return;
            }
            KeyCode::Char('n') => {
                self.open_prompt(
                    cid,
                    PromptKind::NewSession,
                    "new session",
                    String::new(),
                    true,
                );
                return;
            }
            KeyCode::Char('r') => {
                if let Some(sid) = entry_session(&p.entries[p.selected]) {
                    let name = self
                        .session(sid)
                        .map(|s| s.name.clone())
                        .unwrap_or_default();
                    self.open_prompt(
                        cid,
                        PromptKind::RenameSession(sid),
                        "rename session",
                        name,
                        true,
                    );
                }
                return;
            }
            KeyCode::Char('x') | KeyCode::Char('d') => {
                if let Some(sid) = entry_session(&p.entries[p.selected]) {
                    let name = self
                        .session(sid)
                        .map(|s| s.name.clone())
                        .unwrap_or_default();
                    self.open_prompt(
                        cid,
                        PromptKind::KillSession(sid),
                        &format!("kill session '{name}'? (y/n)"),
                        String::new(),
                        true,
                    );
                }
                return;
            }
            _ => {}
        }
        self.set_mode(cid, Mode::Picker(p));
    }

    // ------------------------------------------------------------ prompt

    fn open_prompt(
        &mut self,
        cid: ClientId,
        kind: PromptKind,
        label: &str,
        input: String,
        back_to_picker: bool,
    ) {
        self.set_mode(
            cid,
            Mode::Prompt(PromptState {
                kind,
                label: label.to_string(),
                input,
                back_to_picker,
            }),
        );
    }

    fn prompt_key(&mut self, cid: ClientId, mut p: PromptState, ev: &KeyEvent) {
        let done = |s: &mut State, back: bool| {
            if back {
                s.open_picker(cid);
            } else {
                s.set_mode(cid, Mode::Normal);
            }
        };
        if let PromptKind::KillSession(sid) = p.kind {
            if matches!(ev.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                // Killing your own session from the picker means you're still
                // choosing one: step to another first rather than leave krax.
                let own = self.clients.get(&cid).map(|c| c.session) == Some(sid);
                if own && let Some(next) = self.recent_session(Some(sid)) {
                    self.switch_client(cid, next);
                }
                self.remove_session(sid);
                if self.clients.contains_key(&cid) {
                    done(self, p.back_to_picker);
                }
            } else {
                done(self, p.back_to_picker);
            }
            return;
        }
        if matches!(p.kind, PromptKind::ClosePane(_) | PromptKind::CloseTab(_)) {
            self.set_mode(cid, Mode::Normal);
            if matches!(ev.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                self.close_confirmed(&p.kind);
            }
            return;
        }
        if let PromptKind::Search(st) = &p.kind {
            match ev.code {
                KeyCode::Esc => {
                    self.set_mode(cid, Mode::Scroll(st.clone()));
                    return;
                }
                KeyCode::Enter => {
                    let mut st = st.clone();
                    // An empty search repeats the last one.
                    if !p.input.is_empty() {
                        st.query = Some(p.input);
                    }
                    self.search(cid, st, false);
                    return;
                }
                _ => {}
            }
        }
        let path = matches!(p.kind, PromptKind::SessionCd(..));
        let max = if path { 4096 } else { 64 };
        match ev.code {
            KeyCode::Esc => {
                done(self, p.back_to_picker);
                return;
            }
            KeyCode::Enter => {
                let input = p.input.trim().to_string();
                let back = p.back_to_picker;
                let result = self.submit_prompt(cid, &p.kind, &input);
                match result {
                    Ok(()) => {
                        if self.clients.contains_key(&cid) {
                            if back && p.kind != PromptKind::NewSession {
                                self.open_picker(cid);
                            } else {
                                self.set_mode(cid, Mode::Normal);
                            }
                        }
                    }
                    Err(e) => {
                        self.set_message(cid, e);
                        done(self, back);
                    }
                }
                return;
            }
            KeyCode::Backspace => {
                p.input.pop();
            }
            KeyCode::Char('u') if ev.mods.ctrl() => p.input.clear(),
            KeyCode::Char('w') if ev.mods.ctrl() => {
                let trimmed = p.input.trim_end().len();
                p.input.truncate(trimmed);
                let cut = if path {
                    p.input.trim_end_matches('/').rfind('/')
                } else {
                    p.input.rfind(' ')
                };
                let cut = cut.map(|i| i + 1).unwrap_or(0);
                p.input.truncate(cut);
            }
            KeyCode::Char(c)
                if !ev.mods.ctrl() && !ev.mods.alt() && p.input.chars().count() < max =>
            {
                p.input.push(if ev.mods.shift() {
                    c.to_ascii_uppercase()
                } else {
                    c
                });
            }
            _ => {}
        }
        self.set_mode(cid, Mode::Prompt(p));
    }

    fn submit_prompt(
        &mut self,
        cid: ClientId,
        kind: &PromptKind,
        input: &str,
    ) -> Result<(), String> {
        let sid = self.client_session(cid).ok_or("client gone")?;
        match kind {
            PromptKind::RenameTab => {
                if let Some(s) = self.session_mut(sid) {
                    let t = s.tab_mut();
                    if input.is_empty() {
                        t.auto_name = true;
                    } else {
                        t.name = input.to_string();
                        t.auto_name = false;
                    }
                }
                self.dirty = true;
                Ok(())
            }
            PromptKind::RenameSession(target) => {
                if input.is_empty() {
                    return Ok(());
                }
                self.rename_session(*target, input).map(|_| ())
            }
            PromptKind::SessionCd(target, from) => {
                if input.is_empty() {
                    return Ok(());
                }
                let dir = from.join(expand_home(input));
                let dir = self.chdir_session(*target, &dir)?;
                let dir = shorten_home(&dir.to_string_lossy());
                self.set_message(cid, format!("session folder: {dir}"));
                Ok(())
            }
            PromptKind::NewSession => {
                let name = (!input.is_empty()).then(|| input.to_string());
                let cwd = self.focused_tile_cwd(sid);
                let (cols, rows) = self
                    .clients
                    .get(&cid)
                    .map(|c| (c.cols, c.rows))
                    .unwrap_or((80, 24));
                let env = self.session(sid).and_then(|s| s.env.clone());
                let new = self.new_session(name, cwd, None, cols, rows, env)?;
                self.switch_client(cid, new);
                Ok(())
            }
            PromptKind::KillSession(_)
            | PromptKind::ClosePane(_)
            | PromptKind::CloseTab(_)
            | PromptKind::Search(_) => Ok(()),
        }
    }

    // ------------------------------------------------------------- mouse

    fn handle_mouse(&mut self, cid: ClientId, ev: MouseEvent) {
        let Some(c) = self.clients.get(&cid) else {
            return;
        };
        if matches!(c.mode, Mode::Picker(_) | Mode::Prompt(_) | Mode::Help(_)) {
            return;
        }
        let sid = c.session;
        let crows = c.rows;
        let area_y = self.area_y();
        // A selection being dragged follows the mouse anywhere, even out of
        // its pane, and ends when the left button comes up.
        if let Some(pane) = c.selecting
            && (ev.kind == MouseKind::Drag
                || ev.kind == MouseKind::Up && ev.button == MouseButton::Left)
        {
            self.drag_selection(cid, sid, pane, ev, area_y);
            return;
        }
        if self.status_row(crows) == Some(ev.row) {
            if ev.kind == MouseKind::Down
                && let Some(i) = self.status_tab_at(cid, ev.col)
            {
                self.select_tab(sid, i);
            }
            return;
        }
        if self.status_border_row(crows) == Some(ev.row) {
            return;
        }
        let Some(row) = ev.row.checked_sub(area_y) else {
            return;
        };
        let col = ev.col;

        // Drags and releases go to the pane that got the press.
        let target = if matches!(ev.kind, MouseKind::Drag | MouseKind::Up) {
            self.clients
                .get(&cid)
                .and_then(|c| c.mouse_pane)
                .and_then(|p| self.pane_origin(sid, p).map(|o| (p, o)))
        } else {
            self.pane_at(sid, col, row)
        };
        let Some((pane, (ox, oy))) = target else {
            return;
        };
        let lx = col.saturating_sub(ox);
        let ly = row.saturating_sub(oy);

        if ev.kind == MouseKind::Down {
            self.focus_pane(sid, pane);
            if let Some(c) = self.clients.get_mut(&cid) {
                c.mouse_pane = Some(pane);
                c.mouse_buttons = c.mouse_buttons.saturating_add(1);
                // Another button in between breaks a double click.
                if ev.button != MouseButton::Left {
                    c.clicks = None;
                }
            }
        }
        if ev.kind == MouseKind::Up
            && let Some(c) = self.clients.get_mut(&cid)
        {
            c.mouse_buttons = c.mouse_buttons.saturating_sub(1);
            if c.mouse_buttons == 0 {
                c.mouse_pane = None;
            }
        }

        if let Some((held, hx, hy, mods)) = self.clients.get_mut(&cid).and_then(|c| {
            // Any other press or the button coming up settles it.
            matches!(ev.kind, MouseKind::Down | MouseKind::Up | MouseKind::Drag)
                .then(|| c.held_press.take())
                .flatten()
        }) {
            if ev.kind == MouseKind::Drag && held == pane {
                // A drag after all: select from where the button went down.
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.clicks = None;
                }
                self.start_selection(cid, pane, hx, hy, mods.alt());
                self.drag_selection(cid, sid, pane, ev, area_y);
                return;
            }
            if let Some(p) = self.panes.get_mut(&held) {
                p.term.clear_selection();
                let left = MouseButton::Left;
                let bytes = p
                    .term
                    .encode_mouse(MouseKind::Down, left, hx, hy, mods, true);
                p.pty.write(&bytes);
                self.dirty = true;
            }
        }

        let Some(p) = self.panes.get_mut(&pane) else {
            return;
        };
        let (pw, ph) = (p.term.cols(), p.term.rows());
        if lx >= pw || ly >= ph {
            return;
        }
        if p.term.mouse_tracking() {
            if ev.kind == MouseKind::Down
                && ev.button == MouseButton::Left
                && self.config.selection.take_drag.applies(&p.process)
            {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.held_press = Some((pane, lx, ly, ev.mods));
                }
                return;
            }
            let pressed = matches!(ev.kind, MouseKind::Drag | MouseKind::Down);
            let bytes = p
                .term
                .encode_mouse(ev.kind, ev.button, lx, ly, ev.mods, pressed);
            p.pty.write(&bytes);
            return;
        }
        match ev.kind {
            MouseKind::Down if ev.button == MouseButton::Left => {
                self.start_selection(cid, pane, lx, ly, ev.mods.alt());
            }
            MouseKind::Down if ev.button == MouseButton::Middle => {
                if let Some(text) = self.last_copy.clone() {
                    self.paste_into(pane, &text);
                }
            }
            MouseKind::ScrollUp | MouseKind::ScrollDown => {
                let up = ev.kind == MouseKind::ScrollUp;
                if p.term.is_alt_screen() {
                    // Alternate scroll: full-screen programs get arrow keys.
                    let key =
                        KeyEvent::press(if up { KeyCode::Up } else { KeyCode::Down }, Mods::NONE);
                    let bytes = p.term.encode_key(&key);
                    for _ in 0..3 {
                        p.pty.write(&bytes);
                    }
                } else {
                    p.term.scroll(if up { -3 } else { 3 });
                }
                self.dirty = true;
            }
            _ => {}
        }
    }

    /// The pane under a point in session coordinates, and its top-left corner.
    fn pane_at(&self, sid: SessionId, col: u16, row: u16) -> Option<(PaneId, (u16, u16))> {
        let s = self.session(sid)?;
        let area = s.area();
        for f in s.floats.iter().rev().filter(|f| f.visible) {
            let r = float_rect(&f.spec, area);
            if r.contains(col, row) {
                return Some((f.pane, (r.x + 1, r.y + 1)));
            }
        }
        let (rects, _) = tab_rects(s.tab(), area, true);
        rects
            .into_iter()
            .find(|(_, r)| r.contains(col, row))
            .map(|(id, r)| (id, (r.x, r.y)))
    }

    /// A left press in a pane with no mouse program: one click starts a
    /// selection, two select the word under it, three the line.
    fn start_selection(&mut self, cid: ClientId, pane: PaneId, x: u16, y: u16, block: bool) {
        let now = Instant::now();
        let Some(c) = self.clients.get_mut(&cid) else {
            return;
        };
        let n = match c.clicks {
            Some((at, p, n)) if p == pane && now.duration_since(at) <= MULTI_CLICK => n % 3 + 1,
            _ => 1,
        };
        c.clicks = Some((now, pane, n));
        c.selecting = Some(pane);
        // One selection per client: starting one drops any in another pane.
        let old = c.selection.replace(pane).filter(|&p| p != pane);
        if let Some(p) = old.and_then(|p| self.panes.get_mut(&p)) {
            p.term.clear_selection();
        }
        if let Some(p) = self.panes.get_mut(&pane) {
            match n {
                1 => p.term.begin_selection(x, y, block),
                2 => p.term.select_word_at(x, y),
                _ => p.term.select_line_at(x, y),
            }
        }
        self.dirty = true;
    }

    /// The mouse moved or came up while selecting: stretch the selection to
    /// it, kept inside the pane, and copy it on release.
    fn drag_selection(
        &mut self,
        cid: ClientId,
        sid: SessionId,
        pane: PaneId,
        ev: MouseEvent,
        area_y: u16,
    ) {
        if ev.kind == MouseKind::Up {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.selecting = None;
                c.mouse_buttons = c.mouse_buttons.saturating_sub(1);
                if c.mouse_buttons == 0 {
                    c.mouse_pane = None;
                }
            }
            if self.config.selection.copy_on_select {
                self.copy_selection(cid, pane);
            }
            return;
        }
        if ev.button != MouseButton::Left {
            return;
        }
        let Some((ox, oy)) = self.pane_origin(sid, pane) else {
            return;
        };
        let Some(p) = self.panes.get_mut(&pane) else {
            return;
        };
        let (pw, ph) = (p.term.cols(), p.term.rows());
        let x = ev.col.saturating_sub(ox).min(pw.saturating_sub(1));
        let y = ev
            .row
            .saturating_sub(area_y)
            .saturating_sub(oy)
            .min(ph.saturating_sub(1));
        p.term.update_selection(x, y);
        self.dirty = true;
    }

    /// Copy `pane`'s selection to the clipboard of `cid`'s terminal (OSC 52).
    /// Whether there was anything to copy.
    pub fn copy_selection(&mut self, cid: ClientId, pane: PaneId) -> bool {
        let Some(text) = self.panes.get(&pane).and_then(|p| p.term.selected_text()) else {
            return false;
        };
        self.copy_text(cid, text);
        self.set_message(cid, "copied");
        true
    }

    /// Put text on the clipboard of `cid`'s terminal (OSC 52) and keep it
    /// for middle-click paste.
    fn copy_text(&mut self, cid: ClientId, text: String) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.passthrough
                .extend_from_slice(format!("\x1b]52;c;{}\x07", base64(text.as_bytes())).as_bytes());
        }
        self.last_copy = Some(text);
    }

    fn pane_origin(&self, sid: SessionId, pane: PaneId) -> Option<(u16, u16)> {
        let s = self.session(sid)?;
        let area = s.area();
        match self.locate(pane)?.1 {
            Loc::Float(fid) => {
                let f = s.floats.iter().find(|f| f.id == fid)?;
                let r = float_rect(&f.spec, area);
                Some((r.x + 1, r.y + 1))
            }
            Loc::Tab(_) => {
                let (rects, _) = tab_rects(s.tab(), area, true);
                rects
                    .into_iter()
                    .find(|(id, _)| *id == pane)
                    .map(|(_, r)| (r.x, r.y))
            }
        }
    }
}

fn entry_session(e: &PickerEntry) -> Option<SessionId> {
    match e {
        PickerEntry::Session(s) | PickerEntry::Tab(s, _) => Some(*s),
    }
}
