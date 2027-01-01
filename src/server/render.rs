//! Composing a client's frame: tiled panes, separators, floats, the status
//! bar and modal overlays — then diffing against what the client shows.

use std::collections::HashSet;
use std::path::Path;

use super::copymode;
use super::dissolve::{self, Dir, Fx, Timeline};
use super::images::{self, ImageIds, ImageUse};
use super::layout::PaneId;
use super::pty::Env;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use serde_json::json;

use super::grid::{Cell, Color, CursorShape, CursorState, Grid, Style, attr};
use super::help::{HelpEntry, HelpState};
use super::layout::{Axis, Rect, Sep};
use super::state::{
    Client, ClientId, Float, Ghost, Job, Mode, PickerEntry, Segment, Session, SessionId, State,
    StatusSnapshot, float_rect, tab_rects,
};
use crate::config::{
    Animations, SelectionConfig, StatusConfig, StatusItem, StatusPreset, StatusWidget,
};
use crate::proto::{AttachTarget, Hello, ServerMsg};
use unicode_width::UnicodeWidthStr;

const MESSAGE_TTL: Duration = Duration::from_secs(3);

/// A clickable tab in the status bar: start column, end column, tab index.
type TabHit = (u16, u16, usize);

impl State {
    /// Register a new interactive client for `conn`.
    pub fn attach(&mut self, conn: super::state::ConnId, hello: Hello) -> Result<ClientId, String> {
        if hello.version != crate::proto::PROTOCOL_VERSION {
            return Err(format!(
                "client speaks protocol {} but this server speaks {}; restart the server (krax kill-server)",
                hello.version,
                crate::proto::PROTOCOL_VERSION
            ));
        }
        // Before any session is made, so its first pane already knows.
        self.set_cell_px(hello.cell_w, hello.cell_h);
        self.set_host_colors(hello.colors);
        let env = (!hello.env.is_empty()).then(|| Env::new(hello.env));
        let sid = match hello.target {
            AttachTarget::Existing(name) => self
                .find_session(&name)
                .ok_or(format!("no session named '{name}'"))?,
            AttachTarget::Recent => self.recent_session(None).ok_or("no sessions")?,
            AttachTarget::New {
                name,
                cwd,
                command,
                attach_existing,
                by_dir,
            } => {
                let (name, existing) = if by_dir {
                    let dir = cwd.as_deref().map(Path::new);
                    (None, dir.and_then(|d| self.session_in_dir(d)))
                } else {
                    let existing = name
                        .as_deref()
                        .map(crate::paths::sanitize_name)
                        .and_then(|n| self.session_by_name(&n).map(|s| s.id));
                    (name, existing)
                };
                match existing {
                    Some(sid) if attach_existing => sid,
                    _ => self.new_session(
                        name,
                        cwd.map(Into::into),
                        command,
                        hello.cols,
                        hello.rows,
                        env.clone(),
                    )?,
                }
            }
        };
        let id = self.next_id();
        let now = self.tick();
        self.clients.insert(
            id,
            Client {
                id,
                conn,
                session: sid,
                cols: hello.cols.max(10),
                rows: hello.rows.max(3),
                mode: super::state::Mode::Normal,
                prev: None,
                prev_cursor: None,
                message: None,
                last_used: now,
                title: String::new(),
                passthrough: Vec::new(),
                status: StatusSnapshot::default(),
                mouse_pane: None,
                mouse_buttons: 0,
                selecting: None,
                held_press: None,
                selection: None,
                clicks: None,
                tab_hits: Vec::new(),
                graphics: hello.graphics,
                colors: hello.colors,
                images: Default::default(),
                env: env.clone(),
            },
        );
        let name = match self.session_mut(sid) {
            Some(s) => {
                // New panes get the environment of whoever attached last.
                if env.is_some() {
                    s.env = env;
                }
                s.last_used = now;
                s.name.clone()
            }
            None => return Err("session vanished".into()),
        };
        self.resize_session(sid);
        self.outbox.push((
            conn,
            ServerMsg::Attached {
                session: name.clone(),
                mouse: self.config.mouse,
            },
        ));
        self.jobs.push(Job::Event {
            name: "attach",
            payload: json!({ "session": name, "client": id }),
        });
        Ok(id)
    }

    /// Session by exact name, numeric id, or unique name prefix.
    pub fn find_session(&self, sel: &str) -> Option<SessionId> {
        if let Some(s) = self.session_by_name(sel) {
            return Some(s.id);
        }
        if let Ok(id) = sel.parse::<u32>()
            && self.session(id).is_some()
        {
            return Some(id);
        }
        let mut hits = self.sessions.iter().filter(|s| s.name.starts_with(sel));
        match (hits.next(), hits.next()) {
            (Some(s), None) => Some(s.id),
            _ => None,
        }
    }

    pub fn status_tab_at(&self, cid: ClientId, col: u16) -> Option<usize> {
        let c = self.clients.get(&cid)?;
        c.tab_hits
            .iter()
            .find(|(x0, x1, _)| col >= *x0 && col < *x1)
            .map(|(_, _, i)| *i)
    }

    /// Until the first pane stuck in a batched redraw is shown regardless.
    pub fn hold_left(&self) -> Option<std::time::Duration> {
        self.panes.values().filter_map(|p| p.term.hold_left()).min()
    }

    /// Pull fresh screen contents from every pane.
    pub fn refresh_panes(&mut self) {
        for p in self.panes.values_mut() {
            p.term.refresh();
        }
        self.gc_images();
    }

    /// Panes a client of session `sid` can see: the active tab's tiles and
    /// the visible floats.
    pub fn visible_panes(&self, sid: SessionId) -> Vec<PaneId> {
        let Some(s) = self.session(sid) else {
            return Vec::new();
        };
        let (rects, _) = tab_rects(s.tab(), s.area(), true);
        let mut out: Vec<PaneId> = rects.into_iter().map(|(p, _)| p).collect();
        out.extend(s.floats.iter().filter(|f| f.drawn()).map(|f| f.pane));
        out
    }

    /// Drop server-wide image ids whose image is gone and no client holds.
    fn gc_images(&mut self) {
        let held: HashSet<u32> = self
            .clients
            .values()
            .flat_map(|c| c.images.sent.keys().copied())
            .collect();
        let dead: Vec<u32> = self
            .image_ids
            .all()
            .filter(|(id, (pane, image))| {
                !held.contains(id)
                    && !self
                        .panes
                        .get(pane)
                        .is_some_and(|p| p.term.has_image(*image))
            })
            .map(|(id, _)| id)
            .collect();
        for id in dead {
            self.image_ids.forget(id);
        }
    }

    /// Build the next frame for a client and return the bytes to send.
    pub fn render_client(&mut self, cid: ClientId) -> Option<Vec<u8>> {
        // Expire old messages.
        if let Some(c) = self.clients.get_mut(&cid)
            && c.message
                .as_ref()
                .is_some_and(|(_, t)| t.elapsed() > MESSAGE_TTL)
        {
            c.message = None;
        }
        // Give every image this frame can show a server-wide id up front, so
        // composing only has to read them.
        let graphics = self.clients.get(&cid)?.graphics;
        if graphics {
            let sid = self.clients.get(&cid)?.session;
            for pid in self.visible_panes(sid) {
                if let Some(p) = self.panes.get(&pid) {
                    for pl in p.term.placements() {
                        self.image_ids.get_or_assign(pid, pl.image_id);
                    }
                }
            }
        }
        let mut uses: HashSet<ImageUse> = HashSet::new();
        let c = self.clients.get(&cid)?;
        let s = self.session(c.session)?;
        let area_y = self.area_y();
        let status_on = self.config.status.enabled;
        let mut grid = Grid::new(c.cols, c.rows);

        // Space the session cannot use (a bigger client than the smallest one).
        let pad = Cell {
            text: CompactString::const_new("·"),
            width: 1,
            style: Style::fg(self.config.border.inactive),
            link: None,
        };
        let usable_rows = c.rows.saturating_sub(self.status_rows());
        if c.cols > s.cols || usable_rows > s.rows {
            grid.fill(0, area_y, c.cols, usable_rows, &pad);
            grid.fill(
                0,
                area_y,
                s.cols.min(c.cols),
                s.rows.min(usable_rows),
                &Cell::default(),
            );
        }

        let area = s.area();
        let tab = s.tab();
        let (rects, seps) = tab_rects(tab, area, true);
        let float_focused = s.focused_float().map(|f| f.id);
        let focused_rect = rects
            .iter()
            .find(|(id, _)| *id == tab.focused)
            .map(|(_, r)| *r);

        for (pid, r) in &rects {
            if let Some(p) = self.panes.get(pid) {
                let img = graphics.then_some((&self.image_ids, *pid));
                let sel = &self.config.selection;
                blit(&mut grid, &p.term, *r, area_y, img, sel, &mut uses);
            }
        }
        let border = &self.config.border;
        let active_sep = if float_focused.is_none() {
            focused_rect
        } else {
            None
        };
        draw_separators(
            &mut grid,
            &seps,
            active_sep,
            area_y,
            border.active,
            border.inactive,
        );

        // Floats, bottom to top; one that is dissolving in or out is drawn
        // on its own first, then broken up over what is beneath it.
        let now = Instant::now();
        let anims = &self.config.animations;
        let colors: Vec<_> = if anims.colors.is_empty() {
            vec![c.colors.resolve(border.float_color(true), false)]
        } else {
            anims
                .colors
                .iter()
                .map(|&k| c.colors.resolve(k, false))
                .collect()
        };
        let fx = Fx {
            host: &c.colors,
            colors: &colors,
            clip: Rect::new(0, area_y, s.cols.min(c.cols), s.rows.min(usable_rows)),
        };
        let mut float_inner: Option<Rect> = None;
        let mut float_arriving = false;
        for f in s.floats.iter().filter(|f| f.drawn()) {
            let r = float_rect(&f.spec, area);
            let focused = Some(f.id) == float_focused;
            match f.anim {
                Some(a) => {
                    let mut alone = Grid::new(r.w, r.h);
                    let at = Rect::new(0, 0, r.w, r.h);
                    self.draw_float(&mut alone, f, at, 0, focused, graphics, &mut uses);
                    let (x, y) = (r.x, r.y + area_y);
                    dissolve::draw(&mut grid, &alone, x, y, &a, now, anims.style, &fx);
                    float_arriving |= focused;
                }
                None => self.draw_float(&mut grid, f, r, area_y, focused, graphics, &mut uses),
            }
            if focused {
                float_inner = Some(inner_rect(r));
            }
        }
        // Floats that have closed, still breaking apart.
        for g in s.ghosts.iter().filter(|g| g.area == area) {
            let (x, y) = (g.rect.x, g.rect.y + area_y);
            dissolve::draw(&mut grid, &g.cells, x, y, &g.anim, now, anims.style, &fx);
        }

        // Where the focused pane is drawn.
        let focus_pane = s.focused_pane();
        let focus_rect = float_inner.or(focused_rect);

        // Scroll position indicators and the scroll-mode cursor line.
        let scroll_overlay = c.mode.scroll();
        let mut scroll_cursor = None;
        let visible_panes: Vec<(u32, Rect)> = rects
            .iter()
            .copied()
            .chain(s.floats.iter().filter(|f| f.visible).map(|f| {
                let r = float_rect(&f.spec, area);
                (
                    f.pane,
                    Rect::new(
                        r.x + 1,
                        r.y + 1,
                        r.w.saturating_sub(2),
                        r.h.saturating_sub(2),
                    ),
                )
            }))
            .collect();
        for (pid, r) in &visible_panes {
            let Some(p) = self.panes.get(pid) else {
                continue;
            };
            let off = p.term.scroll_offset();
            let in_scroll = scroll_overlay.is_some_and(|(st, _)| st.pane == *pid);
            if off > 0 || in_scroll {
                let label = format!("[{}/{}]", off, p.term.scrollback_len());
                let w = label.len() as u16;
                if r.w > w {
                    grid.put_str(
                        r.x + r.w - w,
                        r.y + area_y,
                        &label,
                        self.config.status.mode_style,
                        r.x + r.w,
                    );
                }
            }
            if in_scroll && let Some((st, query)) = scroll_overlay {
                let top = p.term.viewport_top();
                let cur = (top + st.row as usize, st.col);
                let marked = st.anchor.map(|a| (a.min(cur), a.max(cur)));
                let sel = &self.config.selection;
                let found = self.config.status.mode_style;
                let mut paint = |x: u16, y: u16, fg: Option<Color>, bg: Color| {
                    if x < r.w
                        && let Some(mut cell) = grid.get(r.x + x, y).cloned()
                    {
                        cell.style.attrs &= !attr::INVERSE;
                        cell.style.bg = bg;
                        cell.style.fg = fg.unwrap_or(cell.style.fg);
                        grid.set(r.x + x, y, cell);
                    }
                };
                for vy in 0..p.term.rows().min(r.h) {
                    let y = r.y + area_y + vy;
                    // Marked text looks like a mouse selection.
                    if let Some((a, b)) = marked {
                        let line = top + vy as usize;
                        for x in 0..r.w {
                            let inside = if st.lines {
                                (a.0..=b.0).contains(&line)
                            } else {
                                (a..=b).contains(&(line, x))
                            };
                            if inside {
                                paint(x, y, sel.fg, sel.bg);
                            }
                        }
                    }
                    if let Some(q) = query {
                        for (x0, x1) in copymode::find(&p.term.viewport_columns(vy), q) {
                            for x in x0..=x1 {
                                paint(x, y, Some(found.fg), found.bg);
                            }
                        }
                    }
                }
                scroll_cursor = Some((
                    r.x + st.col.min(r.w.saturating_sub(1)),
                    area_y + r.y + st.row.min(r.h.saturating_sub(1)),
                ));
            }
        }

        // Status bar (and optional 1-row divider border).
        let mut tab_hits = Vec::new();
        let mut cursor_override = None;
        if let Some(border_row) = self.status_border_row(c.rows)
            && let Some(b) = &self.config.status.border
        {
            let cell = Cell {
                text: CompactString::from(b.ch.as_str()),
                width: 1,
                style: b.style,
                link: None,
            };
            grid.fill(0, border_row, c.cols, 1, &cell);
        }
        if let Some(status_row) = self.status_row(c.rows) {
            let (hits, prompt_cursor) = self.draw_status(&mut grid, c, status_row);
            tab_hits = hits;
            cursor_override = prompt_cursor;
        }

        // Picker overlay. No cursor while the float it belongs to is still
        // falling into place.
        let mut hide_cursor = float_arriving;
        if let Mode::Picker(p) = &c.mode {
            self.draw_picker(&mut grid, p, c.session);
            hide_cursor = true;
        }
        if let Mode::Help(h) = &c.mode {
            self.draw_help(&mut grid, h);
            hide_cursor = true;
        }
        if !status_on && let Mode::Prompt(p) = &c.mode {
            // No status bar: show the prompt on the last row.
            let text = format!(" {}: {}", p.label, p.input);
            let row = c.rows - 1;
            grid.fill(
                0,
                row,
                c.cols,
                1,
                &Cell::blank(self.config.status.mode_style),
            );
            let end = grid.put_str(0, row, &text, self.config.status.mode_style, c.cols);
            cursor_override = Some((end.min(c.cols - 1), row));
        }

        let cursor = match cursor_override {
            Some((x, y)) => CursorState {
                x,
                y,
                visible: true,
                shape: CursorShape::Bar,
                blink: true,
            },
            None => {
                let mut cs = CursorState {
                    x: 0,
                    y: 0,
                    visible: false,
                    shape: CursorShape::Block,
                    blink: false,
                };
                if let Some((x, y)) = scroll_cursor {
                    (cs.x, cs.y, cs.visible) = (x, y, true);
                } else if let (Some(p), Some(r)) = (self.panes.get(&focus_pane), focus_rect) {
                    let pc = p.term.cursor();
                    cs.x = r.x + pc.x.min(r.w.saturating_sub(1));
                    cs.y = area_y + r.y + pc.y.min(r.h.saturating_sub(1));
                    cs.visible = pc.visible
                        && !hide_cursor
                        && p.term.scroll_offset() == 0
                        && p.exited.is_none();
                    cs.shape = pc.shape;
                    cs.blink = pc.blink;
                }
                cs
            }
        };

        // Window title for the outer terminal.
        let title = {
            let pane_title = self
                .panes
                .get(&focus_pane)
                .map(|p| {
                    let t = p.term.title();
                    if t.is_empty() { p.process.clone() } else { t }
                })
                .unwrap_or_default();
            format!("{} · {}", s.name, pane_title)
        };

        let c = self.clients.get_mut(&cid)?;
        let mut out = std::mem::take(&mut c.passthrough);
        if c.title != title {
            out.extend_from_slice(
                format!("\x1b]2;{}\x07", title.replace(char::is_control, "")).as_bytes(),
            );
            c.title = title;
        }
        if graphics {
            sync_images(c, &uses, &self.panes, &self.image_ids, &mut out);
        }
        super::grid::diff(c.prev.as_ref(), &grid, cursor, c.prev_cursor, &mut out);
        c.prev = Some(grid);
        c.prev_cursor = Some(cursor);
        c.tab_hits = tab_hits;
        (!out.is_empty()).then_some(out)
    }

    /// Draw float `f` — border, title and program — with its box at `r`
    /// (rows offset by `dy`).
    #[allow(clippy::too_many_arguments)]
    fn draw_float(
        &self,
        grid: &mut Grid,
        f: &Float,
        r: Rect,
        dy: u16,
        focused: bool,
        graphics: bool,
        uses: &mut HashSet<ImageUse>,
    ) {
        let color = self.config.border.float_color(focused);
        let exited = self.panes.get(&f.pane).and_then(|p| p.exited);
        let title = match exited {
            Some(code) => format!(" {} — exited {code}, press any key ", f.title),
            None => format!(" {} ", f.title),
        };
        draw_box(grid, r, dy, Style::fg(color), &title, focused);
        if let Some(p) = self.panes.get(&f.pane) {
            let img = graphics.then_some((&self.image_ids, f.pane));
            let sel = &self.config.selection;
            blit(grid, &p.term, inner_rect(r), dy, img, sel, uses);
        }
    }

    /// What float `i` leaves behind to dissolve as it closes: a picture of
    /// it as last shown. None when it is not on screen or does not animate.
    pub fn ghost_of(&self, sid: SessionId, i: usize, anims: &Animations) -> Option<Ghost> {
        let s = self.session(sid)?;
        let f = s.floats.get(i)?;
        if !f.drawn() || anims.hide == 0 || !f.spec.animate {
            return None;
        }
        let area = s.area();
        let r = float_rect(&f.spec, area);
        let mut cells = Grid::new(r.w, r.h);
        let focused = s.float_focus == Some(f.id) && f.visible;
        // No images: the program's go with it.
        let at = Rect::new(0, 0, r.w, r.h);
        self.draw_float(&mut cells, f, at, 0, focused, false, &mut HashSet::new());
        let anim = match f.anim {
            Some(a) if a.dir == Dir::Out => a,
            prev => Timeline::begin(Dir::Out, anims.hide, prev, Instant::now()),
        };
        Some(Ghost {
            area,
            rect: r,
            cells,
            anim,
        })
    }

    /// Returns tab hit regions and, for a prompt, where the cursor goes.
    fn draw_status(
        &self,
        grid: &mut Grid,
        c: &Client,
        row: u16,
    ) -> (Vec<TabHit>, Option<(u16, u16)>) {
        let st = &self.config.status;
        let cols = c.cols;
        let fill_style = st.fill_style.unwrap_or(st.style);
        let fill_cell = Cell {
            text: CompactString::from(st.fill.as_str()),
            width: 1,
            style: fill_style,
            link: None,
        };
        grid.fill(0, row, cols, 1, &fill_cell);
        let Some(s) = self.session(c.session) else {
            return (Vec::new(), None);
        };

        if let Mode::Prompt(p) = &c.mode {
            let pad = st.padding.min(cols / 4);
            let text = format!(" {}: ", p.label);
            let x = grid.put_str(pad, row, &text, st.mode_style, cols);
            let end = grid.put_str(x, row, &p.input, st.style, cols);
            return (Vec::new(), Some((end.min(cols.saturating_sub(1)), row)));
        }

        let mut left = self.build_status_zone(&st.left, c, s, false);
        let mut center = self.build_status_zone(&st.center, c, s, false);
        let mut right_items = st.right.clone();
        // Keep mode & transient notifications visible even if a custom layout
        // omitted them, unless the user explicitly turned them off.
        if st.show_mode && !st.has_widget(StatusWidget::Mode) {
            right_items.insert(0, StatusItem::Widget(StatusWidget::Mode));
        }
        if st.show_message && !st.has_widget(StatusWidget::Message) {
            right_items.insert(0, StatusItem::Widget(StatusWidget::Message));
        }
        let mut right = self.build_status_zone(&right_items, c, s, true);

        if st.preset == StatusPreset::Powerline {
            left = apply_powerline(left, st.style.bg, false);
            center = apply_powerline(center, st.style.bg, false);
            right = apply_powerline(right, st.style.bg, true);
        }

        let pad = st.padding.min(cols / 4);
        let inner_end = cols.saturating_sub(pad);
        let right_w = segments_width(&right);
        let right_x = inner_end.saturating_sub(right_w).max(pad);
        let left_limit = if right_w > 0 {
            right_x.saturating_sub(1).max(pad)
        } else {
            inner_end
        };

        let mut hits: Vec<TabHit> = Vec::new();
        let left_end = paint_segments(grid, row, pad, left_limit, &left, &mut hits);
        if right_w > 0 {
            paint_segments(grid, row, right_x, inner_end, &right, &mut hits);
        }

        let center_w = segments_width(&center);
        if center_w > 0 {
            let min_x = if left_end > pad {
                left_end.saturating_add(1)
            } else {
                pad
            };
            let max_end = if right_w > 0 {
                right_x.saturating_sub(1)
            } else {
                inner_end
            };
            if min_x < max_end {
                let avail = max_end - min_x;
                let ideal = cols.saturating_sub(center_w) / 2;
                let cx = if center_w >= avail {
                    min_x
                } else {
                    ideal.clamp(min_x, max_end - center_w)
                };
                paint_segments(grid, row, cx, max_end, &center, &mut hits);
            }
        }

        (hits, None)
    }

    fn build_status_zone(
        &self,
        items: &[StatusItem],
        c: &Client,
        s: &Session,
        _is_right: bool,
    ) -> Vec<Segment> {
        let st = &self.config.status;
        let mut out: Vec<Segment> = Vec::new();
        let mut has_any = false;

        for item in items {
            let segs = match item {
                StatusItem::Widget(w) => self.expand_status_widget(*w, c, s, st),
                StatusItem::Literal(seg) => {
                    if seg.text.is_empty() {
                        Vec::new()
                    } else {
                        vec![seg.clone()]
                    }
                }
                StatusItem::Lua(idx) => c.status.items.get(*idx).cloned().unwrap_or_default(),
            };
            if segs.iter().all(|seg| seg.text.is_empty()) {
                continue;
            }
            if has_any && !st.separator.text.is_empty() {
                out.push(st.separator.clone());
            }
            out.extend(segs);
            has_any = true;
        }
        out
    }

    fn expand_status_widget(
        &self,
        widget: StatusWidget,
        c: &Client,
        s: &Session,
        st: &StatusConfig,
    ) -> Vec<Segment> {
        let pills = st.preset == StatusPreset::Pills;
        let bar_bg = st.style.bg;
        match widget {
            StatusWidget::Session => {
                if let Some(custom) = &c.status.session {
                    return custom.clone();
                }
                let text = format!(" {} ", s.name);
                if pills {
                    wrap_pill(text, st.session_style, bar_bg, None)
                } else {
                    vec![Segment::new(text, st.session_style)]
                }
            }
            StatusWidget::Tabs => {
                let mut out = Vec::new();
                for (i, t) in s.tabs.iter().enumerate() {
                    let tab_segs = if let Some(custom_tabs) = &c.status.tabs
                        && let Some(segs) = custom_tabs.get(i)
                    {
                        segs.clone()
                    } else {
                        let zoom = if t.zoomed { " [Z]" } else { "" };
                        let label = format!(" {}:{}{} ", i + 1, t.name, zoom);
                        let style = if i == s.active {
                            st.active_tab_style
                        } else {
                            st.tab_style
                        };
                        if pills {
                            wrap_pill(label, style, bar_bg, Some(i))
                        } else {
                            vec![Segment::new(label, style).with_tab(i)]
                        }
                    };
                    if tab_segs.is_empty() {
                        continue;
                    }
                    if !out.is_empty() && !st.tab_separator.text.is_empty() {
                        out.push(st.tab_separator.clone());
                    }
                    out.extend(tab_segs);
                }
                out
            }
            StatusWidget::Mode => {
                let badge = match &c.mode {
                    Mode::Locked => Some(" LOCKED "),
                    Mode::Scroll(_) => Some(" SCROLL "),
                    Mode::Picker(_) => Some(" SESSIONS "),
                    Mode::Help(_) => Some(" KEYS "),
                    _ => None,
                };
                match badge {
                    Some(b) if pills => wrap_pill(b.into(), st.mode_style, bar_bg, None),
                    Some(b) => vec![Segment::new(b, st.mode_style)],
                    None => Vec::new(),
                }
            }
            StatusWidget::Message => match &c.message {
                Some((msg, _)) => {
                    let text = format!(" {msg} ");
                    if pills {
                        wrap_pill(text, st.mode_style, bar_bg, None)
                    } else {
                        vec![Segment::new(text, st.mode_style)]
                    }
                }
                None => Vec::new(),
            },
            StatusWidget::Clock => {
                let text = format!(" {} ", clock());
                if pills {
                    wrap_pill(text, st.tab_style, bar_bg, None)
                } else {
                    vec![Segment::new(text, st.style)]
                }
            }
            StatusWidget::Cwd => {
                let cwd = self
                    .panes
                    .get(&s.focused_pane())
                    .and_then(|p| p.cwd())
                    .map(|p| shorten_home(&p.to_string_lossy()));
                match cwd {
                    Some(dir) if !dir.is_empty() => {
                        let text = format!(" {dir} ");
                        if pills {
                            wrap_pill(text, st.tab_style, bar_bg, None)
                        } else {
                            vec![Segment::new(text, st.style)]
                        }
                    }
                    _ => Vec::new(),
                }
            }
            StatusWidget::Pane => {
                let label = self.panes.get(&s.focused_pane()).and_then(|p| {
                    if !p.process.is_empty() {
                        Some(p.process.clone())
                    } else {
                        let title = p.term.title();
                        (!title.is_empty()).then_some(title)
                    }
                });
                match label {
                    Some(name) => {
                        let text = format!(" {name} ");
                        if pills {
                            wrap_pill(text, st.tab_style, bar_bg, None)
                        } else {
                            vec![Segment::new(text, st.style)]
                        }
                    }
                    None => Vec::new(),
                }
            }
            StatusWidget::Float => {
                let name = s
                    .focused_float()
                    .or_else(|| s.floats.iter().rev().find(|f| f.visible))
                    .map(|f| f.spec.title.as_deref().unwrap_or(&f.name));
                match name {
                    Some(n) => {
                        let text = format!(" [{n}] ");
                        if pills {
                            wrap_pill(text, st.active_tab_style, bar_bg, None)
                        } else {
                            vec![Segment::new(text, st.active_tab_style)]
                        }
                    }
                    None => Vec::new(),
                }
            }
            StatusWidget::Zoom => {
                let zoomed = s.tabs.get(s.active).is_some_and(|t| t.zoomed);
                if zoomed {
                    let text = " [Z] ".to_string();
                    if pills {
                        wrap_pill(text, st.mode_style, bar_bg, None)
                    } else {
                        vec![Segment::new(text, st.mode_style)]
                    }
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn draw_picker(&self, grid: &mut Grid, p: &super::state::PickerState, current: SessionId) {
        let cols = grid.cols;
        let rows = grid.rows;
        let w = cols.saturating_sub(4).min(64).max(20.min(cols));
        let list_h = (p.entries.len() as u16).min(rows.saturating_sub(6)).max(1);
        let h = list_h + 3;
        let x = (cols.saturating_sub(w)) / 2;
        let y = (rows.saturating_sub(h)) / 2;
        let pc = &self.config.picker;
        let border = Style::fg(pc.border.unwrap_or(self.config.border.float_color(true)));
        draw_box(grid, Rect::new(x, y, w, h), 0, border, " sessions ", true);
        let inner_w = w.saturating_sub(2);
        grid.fill(x + 1, y + 1, inner_w, h.saturating_sub(2), &Cell::default());

        // Keep the selection in view.
        let first = (p.selected as u16).saturating_sub(list_h.saturating_sub(1)) as usize;
        for (row, (i, entry)) in p
            .entries
            .iter()
            .enumerate()
            .skip(first)
            .take(list_h as usize)
            .enumerate()
        {
            let line = match entry {
                PickerEntry::Session(sid) => {
                    let Some(s) = self.session(*sid) else {
                        continue;
                    };
                    let attached = self.clients.values().filter(|c| c.session == *sid).count();
                    let mark = if *sid == current { "▸" } else { " " };
                    let att = if attached > 0 {
                        format!(" ({attached} attached)")
                    } else {
                        String::new()
                    };
                    format!(
                        "{mark} {}  {} tab{}{att}",
                        s.name,
                        s.tabs.len(),
                        if s.tabs.len() == 1 { "" } else { "s" }
                    )
                }
                PickerEntry::Tab(sid, ti) => {
                    let Some(t) = self.session(*sid).and_then(|s| s.tabs.get(*ti)) else {
                        continue;
                    };
                    format!("     {}: {}", ti + 1, t.name)
                }
            };
            let mut style = match entry {
                PickerEntry::Session(_) => pc.session_style,
                PickerEntry::Tab(..) => pc.tab_style,
            };
            let yy = y + 1 + row as u16;
            if i == p.selected {
                match pc.selected_style {
                    Some(sel) => style = sel,
                    None => style.attrs |= attr::INVERSE,
                }
                grid.fill(x + 1, yy, inner_w, 1, &Cell::blank(style));
            }
            grid.put_str(x + 1, yy, &line, style, x + 1 + inner_w);
        }
        let hint = " enter switch · n new · r rename · x kill · q close ";
        grid.put_str(x + 1, y + h - 2, hint, pc.hint_style, x + 1 + inner_w);
    }
}

impl State {
    /// The key menu: a box like the picker's (same colours, `krax.picker`),
    /// keys in the border's colour, what they do beside them.
    fn draw_help(&self, grid: &mut Grid, h: &HelpState) {
        let cols = grid.cols;
        let rows = grid.rows;
        let width = |s: &str| UnicodeWidthStr::width(s) as u16;
        let keys_w = h
            .entries
            .iter()
            .map(|e| match e {
                HelpEntry::Key { keys, .. } => width(keys),
                HelpEntry::Heading(t) => width(t).saturating_sub(2),
            })
            .max()
            .unwrap_or(0);
        let desc_w = h
            .entries
            .iter()
            .map(|e| match e {
                HelpEntry::Key { desc, .. } => width(desc),
                HelpEntry::Heading(_) => 0,
            })
            .max()
            .unwrap_or(0);
        let hint = " enter run · j/k move · q close ";
        // Borders, a space either side, two columns apart.
        let want = (2 + 2 + keys_w + 3 + desc_w + 1).max(width(hint) + 2);
        let w = want.min(cols.saturating_sub(4)).max(20.min(cols));
        let list_h = (h.entries.len() as u16).min(rows.saturating_sub(6)).max(1);
        let bh = list_h + 3;
        let x = (cols.saturating_sub(w)) / 2;
        let y = (rows.saturating_sub(bh)) / 2;
        let pc = &self.config.picker;
        let accent = pc.border.unwrap_or(self.config.border.float_color(true));
        draw_box(
            grid,
            Rect::new(x, y, w, bh),
            0,
            Style::fg(accent),
            " keys ",
            true,
        );
        let inner_w = w.saturating_sub(2);
        grid.fill(
            x + 1,
            y + 1,
            inner_w,
            bh.saturating_sub(2),
            &Cell::default(),
        );
        let right = x + 1 + inner_w;

        // Keep the highlight in view, with its heading when it is near the top.
        let first = (h.selected as u16).saturating_sub(list_h.saturating_sub(1)) as usize;
        for (row, (i, entry)) in h
            .entries
            .iter()
            .enumerate()
            .skip(first)
            .take(list_h as usize)
            .enumerate()
        {
            let yy = y + 1 + row as u16;
            match entry {
                HelpEntry::Heading(t) => {
                    grid.put_str(x + 2, yy, t, pc.session_style, right);
                }
                HelpEntry::Key { keys, desc, .. } => {
                    let mut key_style = Style::fg(accent);
                    let mut desc_style = pc.tab_style;
                    if i == h.selected {
                        let sel = pc.selected_style.unwrap_or_else(|| {
                            let mut s = pc.tab_style;
                            s.attrs |= attr::INVERSE;
                            s
                        });
                        grid.fill(x + 1, yy, inner_w, 1, &Cell::blank(sel));
                        key_style = sel;
                        desc_style = sel;
                    }
                    grid.put_str(x + 3, yy, keys, key_style, right);
                    grid.put_str(x + 3 + keys_w + 3, yy, desc, desc_style, right);
                }
            }
        }
        grid.put_str(x + 1, y + bh - 2, hint, pc.hint_style, right);
        // Where the highlight is, when the list runs past the box.
        if h.entries.len() > list_h as usize {
            let keys = h
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| matches!(e, HelpEntry::Key { .. }));
            let total = keys.clone().count();
            let at = keys.take_while(|(i, _)| *i <= h.selected).count();
            let pos = format!("{at}/{total} ");
            let px = right.saturating_sub(width(&pos));
            grid.put_str(px, y + bh - 2, &pos, pc.hint_style, right);
        }
    }
}

/// Copy a pane's cached cells into `r` (shifted down by `dy`).
/// Where a pane's images go: the server-wide ids and the pane they belong
/// to. `None` when the client's terminal shows no images.
type ImageCtx<'a> = Option<(&'a ImageIds, PaneId)>;

/// The placeholder cell to the left, for kitty's inference rules.
#[derive(Clone, Copy)]
struct LeftPlaceholder {
    fg: u32,
    ul: u32,
    row: u32,
    col: u32,
    msb: u32,
}

fn blit(
    grid: &mut Grid,
    term: &super::term::Term,
    r: Rect,
    dy: u16,
    img: ImageCtx<'_>,
    sel: &SelectionConfig,
    uses: &mut HashSet<ImageUse>,
) {
    let w = r.w.min(term.cols());
    let h = r.h.min(term.rows());
    for y in 0..h {
        let selected = term.selected_in(y);
        let mut left: Option<LeftPlaceholder> = None;
        let mut x = 0;
        while x < w {
            let cell = term.cell(x, y);
            if cell.width == 0 {
                x += 1;
                left = None;
                continue;
            }
            if let Some(ph) = images::parse_placeholder(&cell.text) {
                let out = placeholder_cell(cell, ph, &mut left, term, img, uses);
                grid.set(r.x + x, r.y + dy + y, out);
                x += 1;
                continue;
            }
            left = None;
            let mut out = if cell.width == 2 && x + 1 >= w {
                Cell::blank(cell.style)
            } else {
                cell.clone()
            };
            if selected.is_some_and(|(a, b)| (a..=b).contains(&x)) {
                out.style.attrs &= !attr::INVERSE;
                out.style.bg = sel.bg;
                if let Some(fg) = sel.fg {
                    out.style.fg = fg;
                }
            }
            grid.set(r.x + x, r.y + dy + y, out);
            x += cell.width.max(1) as u16;
        }
    }
    if let Some((ids, pane)) = img {
        draw_direct_placements(grid, term, r, dy, w, h, ids, pane, uses);
    }
}

/// Re-number a program's placeholder cell for the outer terminal, with
/// explicit diacritics (its neighbours in the frame may be something else).
fn placeholder_cell(
    cell: &Cell,
    ph: images::Placeholder,
    left: &mut Option<LeftPlaceholder>,
    term: &super::term::Term,
    img: ImageCtx<'_>,
    uses: &mut HashSet<ImageUse>,
) -> Cell {
    let fg = images::color_id(cell.style.fg);
    let ul = images::color_id(cell.style.ul);
    let l = left.filter(|l| l.fg == fg && l.ul == ul);
    let row = ph.row.or(l.map(|l| l.row)).unwrap_or(0);
    let col = ph
        .col
        .or(l.filter(|l| l.row == row).map(|l| l.col + 1))
        .unwrap_or(0);
    let msb = ph
        .msb
        .or(l
            .filter(|l| l.row == row && l.col + 1 == col)
            .map(|l| l.msb))
        .unwrap_or(0);
    *left = Some(LeftPlaceholder {
        fg,
        ul,
        row,
        col,
        msb,
    });
    let blank = Cell::blank(Style {
        bg: cell.style.bg,
        ..Style::default()
    });
    let Some((ids, pane)) = img else {
        return blank;
    };
    let image = (msb & 0xFF) << 24 | fg;
    let Some(id) = ids.get(pane, image) else {
        return blank;
    };
    let Some(text) = images::placeholder_text(row, col) else {
        return blank;
    };
    let mut placement = None;
    for pl in term.placements() {
        if pl.is_virtual && pl.image_id == image {
            let outer = images::outer_placement_id(pl.placement_id, true);
            if ul == 0 || ul == outer {
                placement = Some((outer, pl.cols, pl.rows));
                if ul == outer {
                    break;
                }
            }
        }
    }
    let Some((placement, cols, rows)) = placement else {
        return blank;
    };
    uses.insert(ImageUse {
        pane,
        image,
        id,
        placement,
        cols,
        rows,
    });
    Cell {
        text,
        width: 1,
        style: Style {
            fg: images::id_color(id),
            bg: Color::Default,
            ul: images::id_color(placement),
            attrs: 0,
        },
        link: None,
    }
}

/// Images placed at a position (not with placeholders) become placeholder
/// cells over the pane's own cells; below-text images only fill blank cells.
#[allow(clippy::too_many_arguments)]
fn draw_direct_placements(
    grid: &mut Grid,
    term: &super::term::Term,
    r: Rect,
    dy: u16,
    w: u16,
    h: u16,
    ids: &ImageIds,
    pane: PaneId,
    uses: &mut HashSet<ImageUse>,
) {
    for pl in term.placements().iter().filter(|p| !p.is_virtual) {
        let Some(id) = ids.get(pane, pl.image_id) else {
            continue;
        };
        let placement = images::outer_placement_id(pl.placement_id, false);
        let style = Style {
            fg: images::id_color(id),
            bg: Color::Default,
            ul: images::id_color(placement),
            attrs: 0,
        };
        let mut used = false;
        for i in 0..pl.rows {
            let y = pl.row + i as i32;
            if y < 0 || y >= h as i32 {
                continue;
            }
            for j in 0..pl.cols {
                let x = pl.col + j as i32;
                if x < 0 || x >= w as i32 {
                    continue;
                }
                let under = term.cell(x as u16, y as u16);
                if pl.below_text && under.text.trim() != "" {
                    continue;
                }
                let Some(text) = images::placeholder_text(i, j) else {
                    continue;
                };
                grid.set(
                    r.x + x as u16,
                    r.y + dy + y as u16,
                    Cell {
                        text,
                        width: 1,
                        style,
                        link: None,
                    },
                );
                used = true;
            }
        }
        if used {
            uses.insert(ImageUse {
                pane,
                image: pl.image_id,
                id,
                placement,
                cols: pl.cols,
                rows: pl.rows,
            });
        }
    }
}

/// Bring the client's terminal up to date with the images this frame shows:
/// send new or changed pixels, create placements, free what is gone.
fn sync_images(
    c: &mut Client,
    uses: &HashSet<ImageUse>,
    panes: &std::collections::HashMap<PaneId, super::state::Pane>,
    ids: &ImageIds,
    out: &mut Vec<u8>,
) {
    for u in uses {
        let Some(pane) = panes.get(&u.pane) else {
            continue;
        };
        let generation = pane.term.image_generation(u.image).unwrap_or(0);
        if c.images.sent.get(&u.id) != Some(&generation) {
            let Some((px, generation)) = pane.term.image_pixels(u.image) else {
                continue;
            };
            images::transmit(u.id, &px, out);
            c.images.sent.insert(u.id, generation);
            // A replaced image loses its placements.
            c.images.placed.retain(|p| p.0 != u.id);
        }
        if c.images.placed.insert((u.id, u.placement, u.cols, u.rows)) {
            images::place(u.id, u.placement, u.cols, u.rows, out);
        }
    }
    let shown: HashSet<u32> = uses.iter().map(|u| u.id).collect();
    let alive = |id: u32| {
        ids.source(id)
            .and_then(|(p, image)| panes.get(&p).map(|pane| pane.term.has_image(image)))
            .unwrap_or(false)
    };
    let over_cap = c.images.over_cap();
    let stale: Vec<u32> = c
        .images
        .sent
        .keys()
        .copied()
        .filter(|id| !shown.contains(id) && (over_cap || !alive(*id)))
        .collect();
    for id in stale {
        c.images.forget(id, out);
    }
}

fn draw_separators(
    grid: &mut Grid,
    seps: &[Sep],
    focused: Option<Rect>,
    dy: u16,
    active: Color,
    inactive: Color,
) {
    let mut cells: HashSet<(u16, u16)> = HashSet::new();
    for s in seps {
        for y in s.rect.y..s.rect.bottom() {
            for x in s.rect.x..s.rect.right() {
                cells.insert((x, y));
            }
        }
    }
    let is = |x: i32, y: i32| x >= 0 && y >= 0 && cells.contains(&(x as u16, y as u16));
    for s in seps {
        for y in s.rect.y..s.rect.bottom() {
            for x in s.rect.x..s.rect.right() {
                let (xi, yi) = (x as i32, y as i32);
                let up = is(xi, yi - 1);
                let down = is(xi, yi + 1);
                let left = is(xi - 1, yi);
                let right = is(xi + 1, yi);
                let ch = match (up, down, left, right) {
                    (true, true, true, true) => "┼",
                    (true, true, true, false) => "┤",
                    (true, true, false, true) => "├",
                    (false, true, true, true) => "┬",
                    (true, false, true, true) => "┴",
                    _ => match s.axis {
                        Axis::X => "│",
                        Axis::Y => "─",
                    },
                };
                let near_focus = focused.is_some_and(|f| {
                    f.contains(x.wrapping_sub(1), y)
                        || f.contains(x + 1, y)
                        || f.contains(x, y.wrapping_sub(1))
                        || f.contains(x, y + 1)
                });
                let color = if near_focus { active } else { inactive };
                grid.set(
                    x,
                    y + dy,
                    Cell {
                        text: CompactString::new(ch),
                        width: 1,
                        style: Style::fg(color),
                        link: None,
                    },
                );
            }
        }
    }
}

/// The part of a float's box its program draws in.
fn inner_rect(r: Rect) -> Rect {
    Rect::new(
        r.x + 1,
        r.y + 1,
        r.w.saturating_sub(2),
        r.h.saturating_sub(2),
    )
}

fn draw_box(grid: &mut Grid, r: Rect, dy: u16, style: Style, title: &str, bold_title: bool) {
    if r.w < 2 || r.h < 2 {
        return;
    }
    let y0 = r.y + dy;
    let y1 = y0 + r.h - 1;
    let x1 = r.x + r.w - 1;
    let put = |g: &mut Grid, x: u16, y: u16, ch: &str| {
        g.set(
            x,
            y,
            Cell {
                text: CompactString::new(ch),
                width: 1,
                style,
                link: None,
            },
        );
    };
    put(grid, r.x, y0, "╭");
    put(grid, x1, y0, "╮");
    put(grid, r.x, y1, "╰");
    put(grid, x1, y1, "╯");
    for x in r.x + 1..x1 {
        put(grid, x, y0, "─");
        put(grid, x, y1, "─");
    }
    for y in y0 + 1..y1 {
        put(grid, r.x, y, "│");
        put(grid, x1, y, "│");
    }
    // Clear the inside so tiled content does not show through.
    grid.fill(r.x + 1, y0 + 1, r.w - 2, r.h - 2, &Cell::default());
    if !title.is_empty() && r.w > 4 {
        let mut ts = style;
        if bold_title {
            ts.attrs |= attr::BOLD;
        }
        grid.put_str(r.x + 2, y0, title, ts, x1.saturating_sub(1));
    }
}

/// Local wall-clock time as `HH:MM`.
fn clock() -> String {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&now, &mut tm) };
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

pub(super) fn shorten_home(path: &str) -> String {
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && let Some(rest) = path.strip_prefix(&home)
        && (rest.is_empty() || rest.starts_with('/'))
    {
        return format!("~{rest}");
    }
    path.to_string()
}

fn segments_width(segs: &[Segment]) -> u16 {
    segs.iter()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.text.as_str()) as u16)
        .sum()
}

/// Paint `segs` left-to-right from `start_x` up to `limit`, recording (and
/// merging contiguous) clickable tab hit ranges. Returns the final x column.
fn paint_segments(
    grid: &mut Grid,
    row: u16,
    start_x: u16,
    limit: u16,
    segs: &[Segment],
    hits: &mut Vec<TabHit>,
) -> u16 {
    let mut x = start_x;
    for seg in segs {
        if x >= limit {
            break;
        }
        if seg.text.is_empty() {
            continue;
        }
        let s0 = x;
        x = grid.put_str(x, row, &seg.text, seg.style, limit);
        if let Some(tab) = seg.tab
            && x > s0
        {
            if let Some(last) = hits.last_mut()
                && last.2 == tab
                && last.1 == s0
            {
                last.1 = x;
            } else {
                hits.push((s0, x, tab));
            }
        }
    }
    x
}

/// Wrap `text` in rounded Nerd Font pill caps (`` / ``) when its background
/// differs from the bar's background.
fn wrap_pill(text: String, style: Style, bar_bg: Color, tab: Option<usize>) -> Vec<Segment> {
    if style.bg == Color::Default || style.bg == bar_bg {
        return vec![Segment { text, style, tab }];
    }
    let cap_style = Style::fg(style.bg).with_bg(bar_bg);
    vec![
        Segment {
            text: "".into(),
            style: cap_style,
            tab,
        },
        Segment { text, style, tab },
        Segment {
            text: "".into(),
            style: cap_style,
            tab,
        },
    ]
}

/// Insert Powerline chevron transitions (`` on the left/center, `` on the
/// right) whenever adjacent segments have distinct backgrounds.
fn apply_powerline(segs: Vec<Segment>, bar_bg: Color, right: bool) -> Vec<Segment> {
    if segs.is_empty() {
        return segs;
    }
    let mut out = Vec::with_capacity(segs.len() * 2);
    if right {
        let mut prev_bg = bar_bg;
        for seg in segs {
            let bg = seg.style.bg;
            if bg != prev_bg && bg != Color::Default && bg != bar_bg {
                out.push(Segment {
                    text: "".into(),
                    style: Style::fg(bg).with_bg(prev_bg),
                    tab: seg.tab,
                });
            }
            prev_bg = bg;
            out.push(seg);
        }
    } else {
        for i in 0..segs.len() {
            let cur_bg = segs[i].style.bg;
            let cur_tab = segs[i].tab;
            let next_bg = segs.get(i + 1).map_or(bar_bg, |s| s.style.bg);
            out.push(segs[i].clone());
            if cur_bg != next_bg && cur_bg != Color::Default && cur_bg != bar_bg {
                out.push(Segment {
                    text: "".into(),
                    style: Style::fg(cur_bg).with_bg(next_bg),
                    tab: cur_tab,
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_segments_merges_contiguous_tab_hits_for_pills() {
        let mut grid = Grid::new(30, 1);
        let bar_bg = Color::Rgb(0x1a, 0x1b, 0x26);
        let pill = wrap_pill(
            " 1:zsh ".into(),
            Style::fg(Color::Idx(0)).with_bg(Color::Idx(4)),
            bar_bg,
            Some(0),
        );
        assert_eq!(pill.len(), 3);
        let mut hits = Vec::new();
        let end = paint_segments(&mut grid, 0, 2, 30, &pill, &mut hits);
        assert_eq!(end, 2 + 9); // 1 cap + 7 body + 1 cap
        assert_eq!(hits, vec![(2, 11, 0)]);
    }

    #[test]
    fn powerline_inserts_arrows_between_distinct_backgrounds() {
        let bar_bg = Color::Default;
        let segs = vec![
            Segment::new(" main ", Style::fg(Color::Idx(0)).with_bg(Color::Idx(4))),
            Segment::new(" 1:sh ", Style::fg(Color::Idx(7)).with_bg(Color::Idx(8))).with_tab(0),
        ];
        let left = apply_powerline(segs.clone(), bar_bg, false);
        let arrows: Vec<&str> = left
            .iter()
            .filter(|s| s.text == "")
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(arrows.len(), 2);

        let right = apply_powerline(segs, bar_bg, true);
        let r_arrows: Vec<&str> = right
            .iter()
            .filter(|s| s.text == "")
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(r_arrows.len(), 2);
    }

    #[test]
    fn wrap_pill_skips_caps_when_bg_matches_bar() {
        let bar_bg = Color::Default;
        let plain = wrap_pill(" 1:sh ".into(), Style::fg(Color::Idx(7)), bar_bg, Some(0));
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].text, " 1:sh ");
        assert_eq!(plain[0].tab, Some(0));
    }
}
