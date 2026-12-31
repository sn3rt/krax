//! A pane's terminal state: libghostty-vt plus the bits a multiplexer needs
//! (effects, encoders for keys/paste/mouse/focus, a cell cache for rendering,
//! and the kitty-graphics placements the compositor re-emits).
//! Adapted from forn's `term.rs` without the GPU paths.

use std::cell::{Cell as StdCell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use libghostty_vt::{
    Terminal,
    color::{Palette, Rgb as GhosttyRgb},
    effect,
    fmt::{Format, Formatter},
    focus, key,
    kitty::graphics::{ImageFormat, PlacementIterator},
    mode::Mode,
    mouse,
    point::{Coordinate, Point},
    render::{CellIterator, Dirty, ImageIterator, ImageProtocol, RenderState, RowIterator},
    report::SizeReportSize,
    screen::{CellContentTag, CellWide},
    selection::Selection,
    style::{StyleColor, Underline},
    terminal::{CursorStyle, ScrollViewport},
};

use super::copymode::Pos;
use super::grid::{self, Cell, CursorShape, attr};
use super::pty::CellPx;
use crate::keys::{KeyCode, KeyEvent, KeyKind, Mods};
use crate::proto::{MouseButton, MouseKind};

/// Side effects raised while feeding output into the terminal.
#[derive(Debug, Clone)]
pub enum TermEffect {
    /// Bytes the terminal wants written back to the program (query replies).
    PtyWrite(Vec<u8>),
    Title(String),
    Pwd(String),
    Bell,
    Clipboard(String),
    Notify {
        title: String,
        body: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenFormat {
    Vt,
    Plain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneCursor {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    pub shape: CursorShape,
    pub blink: bool,
}

/// Where one kitty-graphics image shows in a pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePlacement {
    pub image_id: u32,
    pub placement_id: u32,
    /// A virtual placement (`U=1`): the pane's own placeholder cells say
    /// where it shows, so `col`/`row` are unused.
    pub is_virtual: bool,
    /// Top-left cell in the viewport; may be negative when partly scrolled off.
    pub col: i32,
    pub row: i32,
    pub cols: u32,
    pub rows: u32,
    /// Below the text (`z < 0`): only blank cells show the image.
    pub below_text: bool,
}

/// Where the render state draws an image: what a libghostty-based terminal
/// such as forn puts on screen (virtual placements resolved from their
/// placeholder cells included).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawnImage {
    pub image_id: u32,
    pub col: i32,
    pub row: i32,
    pub cols: u32,
    pub rows: u32,
}

/// Decoded pixels of one image, ready to send on.
pub struct ImagePixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Bytes one pane may keep in kitty images.
const IMAGE_STORAGE_LIMIT: u64 = 64 * 1024 * 1024;

fn ensure_sys_initialized() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = libghostty_vt::sys::PNG_DECODER
            .install_with(|| Box::leak(Box::new(libghostty_vt::sys::RustPngDecoder::new())));
    });
}

struct Collector {
    queue: Rc<RefCell<Vec<TermEffect>>>,
    size: Rc<StdCell<(u16, u16)>>,
    cell: Rc<StdCell<CellPx>>,
}

impl effect::OnPtyWrite for Collector {
    fn on_pty_write(&mut self, _t: &Terminal<'_>, data: &[u8]) {
        self.queue
            .borrow_mut()
            .push(TermEffect::PtyWrite(data.to_vec()));
    }
}

impl effect::OnBell for Collector {
    fn on_bell(&mut self, _t: &Terminal<'_>) {
        self.queue.borrow_mut().push(TermEffect::Bell);
    }
}

impl effect::OnTitleChanged for Collector {
    fn on_title_changed(&mut self, t: &Terminal<'_>) {
        if let Ok(bytes) = t.title() {
            self.queue.borrow_mut().push(TermEffect::Title(
                String::from_utf8_lossy(bytes).into_owned(),
            ));
        }
    }
}

impl effect::OnPwdChanged for Collector {
    fn on_pwd_changed(&mut self, t: &Terminal<'_>) {
        if let Ok(bytes) = t.pwd() {
            self.queue
                .borrow_mut()
                .push(TermEffect::Pwd(String::from_utf8_lossy(bytes).into_owned()));
        }
    }
}

impl effect::OnSize for Collector {
    fn on_size(&mut self, _t: &Terminal<'_>) -> Option<SizeReportSize> {
        let (cols, rows) = self.size.get();
        let cell = self.cell.get();
        Some(SizeReportSize {
            rows,
            columns: cols,
            cell_width: cell.w as u32,
            cell_height: cell.h as u32,
        })
    }
}

impl effect::OnDeviceAttributes for Collector {
    fn on_device_attributes(&mut self, _t: &Terminal<'_>) -> Option<effect::DeviceAttributes> {
        const FEATURES: [effect::DeviceAttributeFeature; 2] = [
            effect::DeviceAttributeFeature::ANSI_COLOR,
            effect::DeviceAttributeFeature::CLIPBOARD,
        ];
        Some(effect::DeviceAttributes {
            primary: effect::PrimaryDeviceAttributes::new(
                effect::ConformanceLevel::VT220,
                &FEATURES,
            ),
            secondary: effect::SecondaryDeviceAttributes {
                device_type: effect::DeviceType::VT220,
                firmware_version: 0,
                rom_cartridge: 0,
            },
            tertiary: effect::TertiaryDeviceAttributes::default(),
        })
    }
}

impl effect::OnXtversion for Collector {
    fn on_xtversion<'t>(&mut self, _t: &'t Terminal<'_>) -> Option<&'t [u8]> {
        Some(concat!("krax ", env!("CARGO_PKG_VERSION")).as_bytes())
    }
}

impl effect::OnDesktopNotification for Collector {
    fn on_desktop_notification(&mut self, _t: &Terminal<'_>, n: effect::DesktopNotification<'_>) {
        self.queue.borrow_mut().push(TermEffect::Notify {
            title: String::from_utf8_lossy(n.title()).into_owned(),
            body: String::from_utf8_lossy(n.body()).into_owned(),
        });
    }
}

impl effect::OnClipboardWrite for Collector {
    fn on_clipboard_write<'t>(
        &mut self,
        _t: &'t Terminal<'_>,
        write: effect::ClipboardWrite<'t>,
    ) -> effect::Replied {
        for item in write.contents() {
            if item.mime.is_empty() || item.mime.starts_with(b"text/plain") {
                self.queue.borrow_mut().push(TermEffect::Clipboard(
                    String::from_utf8_lossy(item.data).into_owned(),
                ));
                break;
            }
        }
        write.reply(Ok(())).finish()
    }
}

/// How a program starts a batched redraw.
const HOLD_START: &[u8] = b"\x1b[?2026h";
/// The longest one is waited for, as in other terminals.
const HOLD_LIMIT: Duration = Duration::from_secs(1);

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub struct Term {
    terminal: Terminal<'static>,
    render_state: RenderState<'static>,
    row_iter: RowIterator<'static>,
    cell_iter: CellIterator<'static>,
    key_encoder: key::Encoder<'static>,
    mouse_encoder: mouse::Encoder<'static>,
    effects: Rc<RefCell<Vec<TermEffect>>>,
    size: Rc<StdCell<(u16, u16)>>,
    cell: Rc<StdCell<CellPx>>,
    kitty_iter: PlacementIterator<'static>,
    image_iter: ImageIterator<'static>,
    placements: Vec<ImagePlacement>,
    drawn: Vec<DrawnImage>,
    placements_gen: u64,
    cols: u16,
    rows: u16,
    cache: Vec<Cell>,
    cursor: PaneCursor,
    force: bool,
    /// When the batched redraw we are in the middle of began.
    held_since: Option<Instant>,
    /// Where a mouse selection started (viewport column, row), while dragging.
    sel_anchor: Option<(u16, u16)>,
    sel_rect: bool,
    /// The selected columns of each viewport row (inclusive), as of the last
    /// [`Term::refresh`].
    sel_rows: Vec<Option<(u16, u16)>>,
    /// Bumped whenever the cached cells or cursor change.
    pub generation: u64,
}

impl Term {
    pub fn new(
        cols: u16,
        rows: u16,
        scrollback: usize,
        cell: CellPx,
        images: bool,
    ) -> Result<Self, String> {
        ensure_sys_initialized();
        let cols = cols.max(2);
        let rows = rows.max(1);
        let err = |e: libghostty_vt::error::Error| format!("libghostty-vt: {e:?}");
        let mut terminal = Terminal::new(cols, rows).map_err(err)?;
        terminal
            .resize(cols, rows, cell.w as u32, cell.h as u32)
            .map_err(err)?;
        terminal
            .set_scrollback_max_lines(Some(scrollback))
            .map_err(err)?;
        // A limit of 0 refuses every image, so programs fall back to text.
        terminal
            .set_kitty_image_storage_limit(Some(if images { IMAGE_STORAGE_LIMIT } else { 0 }))
            .map_err(err)?;

        let effects = Rc::new(RefCell::new(Vec::new()));
        let size = Rc::new(StdCell::new((cols, rows)));
        let cell = Rc::new(StdCell::new(cell));
        terminal
            .register_effects(Collector {
                queue: Rc::clone(&effects),
                size: Rc::clone(&size),
                cell: Rc::clone(&cell),
            })
            .map_err(err)?
            .with_on_pty_write()
            .map_err(err)?
            .with_on_bell()
            .map_err(err)?
            .with_on_title_changed()
            .map_err(err)?
            .with_on_pwd_changed()
            .map_err(err)?
            .with_on_size()
            .map_err(err)?
            .with_on_device_attributes()
            .map_err(err)?
            .with_on_xtversion()
            .map_err(err)?
            .with_on_desktop_notification()
            .map_err(err)?
            .with_on_clipboard_write()
            .map_err(err)?;

        Ok(Self {
            terminal,
            render_state: RenderState::new().map_err(err)?,
            row_iter: RowIterator::new().map_err(err)?,
            cell_iter: CellIterator::new().map_err(err)?,
            key_encoder: key::Encoder::new().map_err(err)?,
            mouse_encoder: mouse::Encoder::new().map_err(err)?,
            effects,
            size,
            cell,
            kitty_iter: PlacementIterator::new().map_err(err)?,
            image_iter: ImageIterator::new().map_err(err)?,
            placements: Vec::new(),
            drawn: Vec::new(),
            placements_gen: 0,
            cols,
            rows,
            cache: vec![Cell::default(); cols as usize * rows as usize],
            cursor: PaneCursor {
                x: 0,
                y: 0,
                visible: true,
                shape: CursorShape::Block,
                blink: false,
            },
            force: true,
            held_since: None,
            sel_anchor: None,
            sel_rect: false,
            sel_rows: vec![None; rows as usize],
            generation: 0,
        })
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn write(&mut self, mut bytes: &[u8]) {
        // A batched redraw may start right behind the end of the last one.
        // Keep what is finished before going into it, or a program that
        // redraws without a pause would never be seen to change.
        while let Some(at) = find(bytes, HOLD_START) {
            let (done, rest) = bytes.split_at(at);
            self.terminal.vt_write(done);
            if !self.mode(Mode::SYNC_OUTPUT) {
                self.held_since = None;
                self.refresh();
            }
            self.terminal.vt_write(HOLD_START);
            self.held_since.get_or_insert_with(Instant::now);
            bytes = &rest[HOLD_START.len()..];
        }
        self.terminal.vt_write(bytes);
        if !self.mode(Mode::SYNC_OUTPUT) {
            self.held_since = None;
        } else {
            self.held_since.get_or_insert_with(Instant::now);
        }
    }

    /// While the program is in the middle of a batched redraw (synchronized
    /// output, mode 2026): how long until we show it regardless.
    pub fn hold_left(&self) -> Option<Duration> {
        self.held_since
            .map(|at| HOLD_LIMIT.saturating_sub(at.elapsed()))
    }

    /// Report the outer terminal's colours as this terminal's defaults, so
    /// OSC 10/11/4 queries from the program get the real ones.
    pub fn set_colors(&mut self, colors: &crate::proto::HostColors) {
        let rgb = |c: [u8; 3]| GhosttyRgb {
            r: c[0],
            g: c[1],
            b: c[2],
        };
        let _ = self.terminal.set_default_fg_color(colors.fg.map(rgb));
        let _ = self.terminal.set_default_bg_color(colors.bg.map(rgb));
        if colors.palette.iter().any(Option::is_some) {
            let mut palette = Palette::default();
            for (i, c) in colors.palette.iter().enumerate() {
                if let Some(c) = c {
                    palette.0[i] = rgb(*c);
                }
            }
            let _ = self.terminal.set_default_color_palette(Some(palette));
        }
    }

    pub fn drain_effects(&mut self) -> Vec<TermEffect> {
        std::mem::take(&mut *self.effects.borrow_mut())
    }

    pub fn resize(&mut self, cols: u16, rows: u16, cell: CellPx) {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows && cell == self.cell.get() {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let _ = self
            .terminal
            .resize(cols, rows, cell.w as u32, cell.h as u32);
        self.size.set((cols, rows));
        self.cell.set(cell);
        self.cache = vec![Cell::default(); cols as usize * rows as usize];
        self.sel_rows = vec![None; rows as usize];
        self.force = true;
    }

    pub fn title(&self) -> String {
        self.terminal
            .title()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default()
    }

    pub fn mode(&self, mode: Mode) -> bool {
        self.terminal.mode(mode).unwrap_or(false)
    }

    pub fn is_alt_screen(&self) -> bool {
        self.mode(Mode::ALT_SCREEN_SAVE)
            || self.mode(Mode::ALT_SCREEN)
            || self.mode(Mode::ALT_SCREEN_LEGACY)
    }

    pub fn mouse_tracking(&self) -> bool {
        self.terminal.is_mouse_tracking().unwrap_or(false)
    }

    /// Lines the viewport is scrolled up from the bottom.
    pub fn scroll_offset(&self) -> usize {
        match self.terminal.scrollbar() {
            Ok(sb) => sb.total.saturating_sub(sb.offset + sb.len) as usize,
            Err(_) => 0,
        }
    }

    pub fn scrollback_len(&self) -> usize {
        match self.terminal.scrollbar() {
            Ok(sb) => sb.total.saturating_sub(sb.len) as usize,
            Err(_) => 0,
        }
    }

    pub fn scroll(&mut self, delta: isize) {
        let _ = self.terminal.scroll_viewport(ScrollViewport::Delta(delta));
        self.force = true;
    }

    pub fn scroll_bottom(&mut self) {
        if self.scroll_offset() > 0 {
            let _ = self.terminal.scroll_viewport(ScrollViewport::Bottom);
            self.force = true;
        }
    }

    /// Every line there is: scrollback plus screen.
    pub fn total_lines(&self) -> usize {
        self.scrollback_len() + self.rows as usize
    }

    /// The line at the top of the viewport.
    pub fn viewport_top(&self) -> usize {
        self.scrollback_len().saturating_sub(self.scroll_offset())
    }

    /// Scroll just far enough to show `line` (or, if it was out of sight and
    /// `center` is set, to the middle). Returns its row.
    pub fn reveal(&mut self, line: usize, center: bool) -> u16 {
        let (top, rows) = (self.viewport_top(), self.rows as usize);
        if !(top..top + rows).contains(&line) {
            let to = if center {
                line.saturating_sub(rows / 2)
            } else if line < top {
                line
            } else {
                line + 1 - rows
            };
            self.scroll(to.min(self.scrollback_len()) as isize - top as isize);
        }
        line.saturating_sub(self.viewport_top()).min(rows - 1) as u16
    }

    pub fn jump_prompt(&mut self, delta: isize) {
        let _ = self
            .terminal
            .scroll_viewport(ScrollViewport::DeltaPrompt(delta));
        self.force = true;
    }

    // ------------------------------------------------------------ selection
    // Mouse selection, as forn does it: libghostty keeps the selection and
    // reads it out; krax only says where it starts and ends.

    fn viewport_ref(&self, col: u16, row: u16) -> Option<libghostty_vt::grid_ref::GridRef<'_>> {
        self.terminal
            .grid_ref(Point::Viewport(Coordinate {
                x: col.min(self.cols - 1),
                y: row.min(self.rows - 1) as u32,
            }))
            .ok()
    }

    /// Start a selection at a cell; `rect` selects a block of columns.
    pub fn begin_selection(&mut self, col: u16, row: u16, rect: bool) {
        self.sel_anchor = Some((col, row));
        self.sel_rect = rect;
        let _ = self.terminal.set_selection(None);
        self.force = true;
    }

    /// Stretch the selection started by [`Term::begin_selection`] to a cell.
    pub fn update_selection(&mut self, col: u16, row: u16) {
        let Some((ax, ay)) = self.sel_anchor else {
            return;
        };
        if let (Some(start), Some(end)) = (self.viewport_ref(ax, ay), self.viewport_ref(col, row)) {
            let sel = self.terminal.select(start, end, self.sel_rect);
            let _ = self.terminal.set_selection(Some(sel));
            self.force = true;
        }
    }

    /// Select the word under a cell (a double click).
    pub fn select_word_at(&mut self, col: u16, row: u16) {
        self.sel_anchor = None;
        if let Some(gr) = self.viewport_ref(col, row)
            && let Ok(Some(sel)) = self.terminal.select_word(gr).finish()
        {
            let _ = self.terminal.set_selection(Some(sel));
            self.force = true;
        }
    }

    /// Select the line under a cell, stopping at a shell prompt (a triple click).
    pub fn select_line_at(&mut self, col: u16, row: u16) {
        self.sel_anchor = None;
        if let Some(gr) = self.viewport_ref(col, row)
            && let Ok(Some(sel)) = self
                .terminal
                .select_line(gr)
                .with_semantic_prompt_boundary(true)
                .finish()
        {
            let _ = self.terminal.set_selection(Some(sel));
            self.force = true;
        }
    }

    pub fn has_selection(&self) -> bool {
        self.terminal.selection().ok().flatten().is_some()
    }

    /// Drop the selection. Does nothing (and forces no redraw) without one.
    pub fn clear_selection(&mut self) {
        let had = self.sel_anchor.take().is_some() || self.has_selection();
        if had {
            let _ = self.terminal.set_selection(None);
            self.force = true;
        }
    }

    /// The selected text, as plain UTF-8 with soft wraps joined.
    pub fn selected_text(&self) -> Option<String> {
        self.text_of(self.terminal.selection().ok()??)
    }

    /// The text from one place to another, both included.
    pub fn text_between(&self, from: Pos, to: Pos) -> Option<String> {
        let at = |(line, col): Pos| {
            self.terminal
                .grid_ref(Point::Screen(Coordinate {
                    x: col.min(self.cols - 1),
                    y: line as u32,
                }))
                .ok()
        };
        self.text_of(self.terminal.select(at(from)?, at(to)?, false))
    }

    /// One line of the history or screen.
    pub fn line_text(&self, line: usize) -> String {
        self.text_between((line, 0), (line, self.cols - 1))
            .unwrap_or_default()
    }

    /// Row `y` of the viewport by column, as of the last [`Term::refresh`].
    pub fn viewport_columns(&self, y: u16) -> Vec<char> {
        let mut last = ' ';
        (0..self.cols)
            .map(|x| {
                // The second half of a wide character has no text.
                last = self.cell(x, y).text.chars().next().unwrap_or(last);
                last
            })
            .collect()
    }

    fn text_of(&self, sel: Selection<'_>) -> Option<String> {
        let mut f = Formatter::new(&self.terminal).ok()?;
        f.set_format(Format::Plain)
            .ok()?
            .set_unwrap(true)
            .ok()?
            .set_trim(true)
            .ok()?
            .set_selection(Some(sel))
            .ok()?;
        let bytes = f.format_alloc(None).ok()?;
        (!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The selected columns of viewport row `y` (inclusive), as of the last
    /// [`Term::refresh`].
    pub fn selected_in(&self, y: u16) -> Option<(u16, u16)> {
        self.sel_rows.get(y as usize).copied().flatten()
    }

    /// Pull the latest screen into the cell cache. Returns whether anything changed.
    ///
    /// During a batched redraw the last finished picture stays: half of the
    /// next one would have the cursor jump about and parts blink.
    pub fn refresh(&mut self) -> bool {
        if let Some(left) = self.hold_left()
            && self.mode(Mode::SYNC_OUTPUT)
        {
            if !left.is_zero() {
                return false;
            }
            // It takes too long, or the program died halfway: carry on.
            let _ = self.terminal.set_mode(Mode::SYNC_OUTPUT, false);
        }
        self.held_since = None;
        let Ok(snapshot) = self.render_state.update(&self.terminal) else {
            return false;
        };
        let dirty = snapshot.dirty().unwrap_or(Dirty::Full);

        let cursor = match snapshot.cursor() {
            Ok(c) => {
                let (x, y) = c.viewport.map(|v| (v.x, v.y)).unwrap_or((0, 0));
                PaneCursor {
                    x,
                    y,
                    visible: c.visible && c.viewport.is_some(),
                    shape: match c.visual_style {
                        CursorStyle::Bar => CursorShape::Bar,
                        CursorStyle::Underline => CursorShape::Underline,
                        _ => CursorShape::Block,
                    },
                    blink: c.blinking,
                }
            }
            Err(_) => self.cursor,
        };
        let cursor_changed = cursor != self.cursor;
        self.cursor = cursor;

        // Direct placements can appear or move without touching a cell.
        let images_gen = snapshot.image_placements_generation().unwrap_or(0);
        let images_changed = images_gen != self.placements_gen || self.force;
        if images_changed {
            self.placements_gen = images_gen;
        }

        if !self.force && matches!(dirty, Dirty::Clean) {
            if images_changed {
                self.drawn = collect_drawn(&mut self.image_iter, &snapshot);
                self.collect_placements();
            }
            if cursor_changed || images_changed {
                self.generation += 1;
            }
            return cursor_changed || images_changed;
        }

        let full = self.force || matches!(dirty, Dirty::Full);
        let cols = self.cols as usize;
        let Ok(mut rows) = self.row_iter.update(&snapshot) else {
            return false;
        };
        let mut y = 0usize;
        let mut text = String::new();
        let mut link: Option<Rc<str>> = None;
        while let Some(row) = rows.next() {
            if y >= self.rows as usize {
                break;
            }
            // The selection is pinned to the text, so it moves with output
            // and scrolling: read it for every row, dirty or not.
            self.sel_rows[y] = row.selection().ok().flatten().map(|r| (r.start_x, r.end_x));
            if full || row.dirty().unwrap_or(true) {
                let base = y * cols;
                for c in &mut self.cache[base..base + cols] {
                    *c = Cell::default();
                }
                if let Ok(mut cells) = self.cell_iter.update(row) {
                    let mut x = 0usize;
                    while let Some(cell) = cells.next() {
                        if x >= cols {
                            break;
                        }
                        let mut out = convert_cell(cell, &mut text);
                        if cell
                            .raw_cell()
                            .and_then(|c| c.has_hyperlink())
                            .unwrap_or(false)
                        {
                            // Neighbours mostly share one link: keep one copy.
                            if let Some(uri) = link_at(&self.terminal, x as u16, y as u32)
                                && link.as_deref() != Some(uri.as_str())
                            {
                                link = Some(uri.into());
                            }
                            out.link = link.clone();
                        }
                        self.cache[base + x] = out;
                        x += 1;
                    }
                }
                let _ = row.set_dirty(false);
            }
            y += 1;
        }
        self.drawn = collect_drawn(&mut self.image_iter, &snapshot);
        let _ = snapshot.clean();
        self.force = false;
        self.collect_placements();
        self.generation += 1;
        true
    }

    /// Re-read where the pane's kitty images are.
    fn collect_placements(&mut self) {
        self.placements.clear();
        let Ok(graphics) = self.terminal.kitty_graphics() else {
            return;
        };
        let Ok(mut it) = self.kitty_iter.update(&graphics) else {
            return;
        };
        while let Some(p) = it.next() {
            let Ok(image_id) = p.image_id() else { continue };
            let Some(image) = graphics.image(image_id) else {
                continue;
            };
            let Ok(size) = p.grid_size(&image, &self.terminal) else {
                continue;
            };
            let is_virtual = p.is_virtual().unwrap_or(false);
            let (col, row) = if is_virtual {
                (0, 0)
            } else {
                match p.viewport_pos(&image, &self.terminal) {
                    Ok(Some(pos)) => (pos.col, pos.row),
                    _ => continue, // off screen
                }
            };
            if size.cols == 0 || size.rows == 0 {
                continue;
            }
            self.placements.push(ImagePlacement {
                image_id,
                placement_id: p.placement_id().unwrap_or(0),
                is_virtual,
                col,
                row,
                cols: size.cols,
                rows: size.rows,
                below_text: p.z().unwrap_or(0) < 0,
            });
        }
    }

    /// Where images are drawn, as of the last [`Term::refresh`].
    pub fn drawn_images(&self) -> &[DrawnImage] {
        &self.drawn
    }

    /// The pane's image placements as of the last [`Term::refresh`].
    pub fn placements(&self) -> &[ImagePlacement] {
        &self.placements
    }

    /// Whether the pane still holds image `id`.
    pub fn has_image(&self, id: u32) -> bool {
        self.terminal
            .kitty_graphics()
            .is_ok_and(|g| g.image(id).is_some())
    }

    /// The pixels of image `id` as RGBA, plus its content generation.
    pub fn image_pixels(&self, id: u32) -> Option<(ImagePixels, u64)> {
        let graphics = self.terminal.kitty_graphics().ok()?;
        let img = graphics.image(id)?;
        let (width, height) = (img.width().ok()?, img.height().ok()?);
        let data = img.data().ok()??;
        if width == 0 || height == 0 {
            return None;
        }
        let px = (width * height) as usize;
        let rgba = match img.format().ok()? {
            ImageFormat::Rgba => data.to_vec(),
            ImageFormat::Rgb => data
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[r, g, b]| [r, g, b, 255])
                .collect(),
            ImageFormat::GrayAlpha => data
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|&[g, a]| [g, g, g, a])
                .collect(),
            ImageFormat::Gray => data.iter().flat_map(|&g| [g, g, g, 255]).collect(),
            _ => return None,
        };
        if rgba.len() < px * 4 {
            return None;
        }
        Some((
            ImagePixels {
                width,
                height,
                rgba,
            },
            img.generation().unwrap_or(0),
        ))
    }

    /// The image generation, to tell whether pixels need sending again.
    pub fn image_generation(&self, id: u32) -> Option<u64> {
        let graphics = self.terminal.kitty_graphics().ok()?;
        graphics.image(id)?.generation().ok()
    }

    pub fn cell(&self, x: u16, y: u16) -> &Cell {
        &self.cache[y as usize * self.cols as usize + x as usize]
    }

    pub fn cursor(&self) -> PaneCursor {
        self.cursor
    }

    /// Encode a key for the program, honouring its modes (kitty keyboard
    /// protocol, cursor-key mode, modifyOtherKeys, ...).
    pub fn encode_key(&mut self, ev: &KeyEvent) -> Vec<u8> {
        let Some(vt_key) = vt_key(ev.code) else {
            return Vec::new();
        };
        self.key_encoder
            .set_options_from_terminal(&self.terminal)
            .set_alt_esc_prefix(true);
        let Ok(mut kev) = key::Event::new() else {
            return Vec::new();
        };
        let action = match ev.kind {
            KeyKind::Press => key::Action::Press,
            KeyKind::Repeat => key::Action::Repeat,
            KeyKind::Release => key::Action::Release,
        };
        kev.set_action(action)
            .set_key(vt_key)
            .set_mods(vt_mods(ev.mods));
        if let KeyCode::Char(c) = ev.code {
            let unshifted = c.to_ascii_lowercase();
            kev.set_unshifted_codepoint(unshifted);
            if !ev.mods.ctrl() {
                let text = ev.text().unwrap_or_default();
                if !text.is_empty() {
                    kev.set_utf8(Some(text));
                    if ev.mods.shift() && !ev.mods.alt() && !ev.mods.sup() {
                        kev.set_consumed_mods(key::Mods::SHIFT);
                    }
                }
            }
        }
        let mut out = Vec::with_capacity(16);
        if self.key_encoder.encode_to_vec(&kev, &mut out).is_ok() {
            out
        } else {
            Vec::new()
        }
    }

    /// Pasted text may come from anywhere, so it loses its control characters
    /// but for tabs and line ends: without an ESC nothing in it can end the
    /// paste early and have the rest taken for typing.
    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        let sanitized: String = text
            .replace("\r\n", "\r")
            .replace('\n', "\r")
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\t' | '\r'))
            .collect();
        if self.mode(Mode::BRACKETED_PASTE) {
            let mut out = Vec::with_capacity(sanitized.len() + 12);
            out.extend_from_slice(b"\x1b[200~");
            out.extend_from_slice(sanitized.as_bytes());
            out.extend_from_slice(b"\x1b[201~");
            out
        } else {
            sanitized.into_bytes()
        }
    }

    pub fn encode_focus(&self, focused: bool) -> Vec<u8> {
        if !self.mode(Mode::FOCUS_EVENT) {
            return Vec::new();
        }
        let ev = if focused {
            focus::Event::Gained
        } else {
            focus::Event::Lost
        };
        let mut buf = [0u8; 8];
        match ev.encode(&mut buf) {
            Ok(n) => buf[..n].to_vec(),
            Err(_) => Vec::new(),
        }
    }

    /// Encode a mouse event at pane-local cell coordinates.
    pub fn encode_mouse(
        &mut self,
        kind: MouseKind,
        button: MouseButton,
        col: u16,
        row: u16,
        mods: Mods,
        any_pressed: bool,
    ) -> Vec<u8> {
        if !self.mouse_tracking() {
            return Vec::new();
        }
        self.mouse_encoder
            .set_options_from_terminal(&self.terminal)
            .set_any_button_pressed(any_pressed);
        let cell = self.cell.get();
        let (cw, ch) = (cell.w as u32, cell.h as u32);
        let _ = self.mouse_encoder.set_size(mouse::EncoderSize {
            screen_width: self.cols as u32 * cw,
            screen_height: self.rows as u32 * ch,
            cell_width: cw,
            cell_height: ch,
            ..Default::default()
        });
        let Ok(mut ev) = mouse::Event::new() else {
            return Vec::new();
        };
        let (action, btn) = match kind {
            MouseKind::Down => (mouse::Action::Press, vt_button(button)),
            MouseKind::Up => (mouse::Action::Release, vt_button(button)),
            MouseKind::Drag => (mouse::Action::Motion, vt_button(button)),
            MouseKind::Moved => (mouse::Action::Motion, None),
            MouseKind::ScrollUp => (mouse::Action::Press, Some(mouse::Button::Four)),
            MouseKind::ScrollDown => (mouse::Action::Press, Some(mouse::Button::Five)),
            MouseKind::ScrollLeft => (mouse::Action::Press, Some(mouse::Button::Six)),
            MouseKind::ScrollRight => (mouse::Action::Press, Some(mouse::Button::Seven)),
        };
        ev.set_action(action)
            .set_button(btn)
            .set_mods(vt_mods(mods))
            .set_position(mouse::Position {
                x: col as f32 * cw as f32 + cw as f32 / 2.0,
                y: row as f32 * ch as f32 + ch as f32 / 2.0,
            });
        let mut out = Vec::with_capacity(16);
        if self.mouse_encoder.encode_to_vec(&ev, &mut out).is_ok() {
            out
        } else {
            Vec::new()
        }
    }

    /// The visible viewport as text, either with VT styling or plain.
    pub fn screen_text(&self, format: ScreenFormat, max_bytes: usize) -> String {
        let Ok(mut formatter) = Formatter::new(&self.terminal) else {
            return String::new();
        };
        let f = match format {
            ScreenFormat::Vt => Format::Vt,
            ScreenFormat::Plain => Format::Plain,
        };
        if formatter
            .set_format(f)
            .and_then(|f| f.set_trim(false))
            .is_err()
        {
            return String::new();
        }
        if let (Ok(start), Ok(end)) = (
            self.terminal
                .grid_ref(Point::Viewport(Coordinate { x: 0, y: 0 })),
            self.terminal.grid_ref(Point::Viewport(Coordinate {
                x: self.cols - 1,
                y: (self.rows - 1) as u32,
            })),
        ) {
            let sel = self.terminal.select(start, end, false);
            let _ = formatter.set_selection(Some(sel));
        }
        let Ok(bytes) = formatter.format_alloc(None) else {
            return String::new();
        };
        let capped = if max_bytes > 0 && bytes.len() > max_bytes {
            &bytes[..max_bytes]
        } else {
            &bytes[..]
        };
        String::from_utf8_lossy(capped).into_owned()
    }

    /// Plain text of the whole scrollback plus screen (copy mode).
    pub fn all_lines(&self) -> Vec<String> {
        let Ok(mut formatter) = Formatter::new(&self.terminal) else {
            return Vec::new();
        };
        if formatter
            .set_format(Format::Plain)
            .and_then(|f| f.set_trim(true))
            .is_err()
        {
            return Vec::new();
        }
        let Ok(bytes) = formatter.format_alloc(None) else {
            return Vec::new();
        };
        String::from_utf8_lossy(&bytes)
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// The hyperlink on a viewport cell. Overlong ones, and any that could break
/// out of the sequence they are sent on in, count as none.
fn link_at(terminal: &Terminal<'_>, x: u16, y: u32) -> Option<String> {
    let at = terminal
        .grid_ref(Point::Viewport(Coordinate { x, y }))
        .ok()?;
    let mut buf = [0u8; 4096];
    let n = at.hyperlink_uri(&mut buf).ok()?;
    let uri = std::str::from_utf8(buf.get(..n)?).ok()?;
    (!uri.is_empty() && !uri.chars().any(char::is_control)).then(|| uri.to_string())
}

fn collect_drawn(
    iter: &mut ImageIterator<'static>,
    snapshot: &libghostty_vt::render::Snapshot<'static, '_>,
) -> Vec<DrawnImage> {
    let mut out = Vec::new();
    let Ok(mut it) = iter.update(snapshot) else {
        return out;
    };
    while let Some(img) = it.next() {
        if !matches!(img.protocol(), Ok(ImageProtocol::Kitty)) {
            continue;
        }
        let (Ok(image_id), Ok(col), Ok(row), Ok(cols), Ok(rows)) = (
            img.image_id(),
            img.viewport_col(),
            img.viewport_row(),
            img.grid_cols(),
            img.grid_rows(),
        ) else {
            continue;
        };
        out.push(DrawnImage {
            image_id,
            col,
            row,
            cols,
            rows,
        });
    }
    out
}

fn convert_cell(cell: &libghostty_vt::render::CellIteration<'_, '_>, text: &mut String) -> Cell {
    let raw = cell.raw_cell().ok();
    let wide = raw.and_then(|r| r.wide().ok()).unwrap_or(CellWide::Narrow);
    let style = cell.style().unwrap_or_default();
    let mut st = grid::Style {
        fg: conv_color(style.fg_color),
        bg: conv_color(style.bg_color),
        ul: conv_color(style.underline_color),
        attrs: 0,
    };
    if let Some(r) = raw {
        match r.content_tag() {
            Ok(CellContentTag::BgColorPalette) => {
                if let Ok(p) = r.bg_color_palette() {
                    st.bg = grid::Color::Idx(p.0);
                }
            }
            Ok(CellContentTag::BgColorRgb) => {
                if let Ok(c) = r.bg_color_rgb() {
                    st.bg = grid::Color::Rgb(c.r, c.g, c.b);
                }
            }
            _ => {}
        }
    }
    let mut a = 0u16;
    if style.bold {
        a |= attr::BOLD;
    }
    if style.faint {
        a |= attr::FAINT;
    }
    if style.italic {
        a |= attr::ITALIC;
    }
    if style.blink {
        a |= attr::BLINK;
    }
    if style.inverse {
        a |= attr::INVERSE;
    }
    if style.invisible {
        a |= attr::INVISIBLE;
    }
    if style.strikethrough {
        a |= attr::STRIKE;
    }
    if style.overline {
        a |= attr::OVERLINE;
    }
    let ul = match style.underline {
        Underline::None => 0,
        Underline::Single => 1,
        Underline::Double => 2,
        Underline::Curly => 3,
        Underline::Dotted => 4,
        Underline::Dashed => 5,
        _ => 1,
    };
    a |= ul << attr::UNDERLINE_SHIFT;
    st.attrs = a;

    match wide {
        CellWide::SpacerTail => {
            return Cell {
                text: CompactString::const_new(""),
                width: 0,
                style: st,
                link: None,
            };
        }
        CellWide::SpacerHead => return Cell::blank(st),
        _ => {}
    }
    let len = cell.graphemes_len().unwrap_or(0);
    let content = if len == 0 {
        CompactString::const_new(" ")
    } else if cell.graphemes_utf8(text).is_ok() && !text.is_empty() {
        // Kitty unicode placeholders are kept: the compositor re-numbers
        // them for the outer terminal (or blanks them if it has no images).
        CompactString::new(text.as_str())
    } else {
        CompactString::const_new(" ")
    };
    Cell {
        text: content,
        width: if matches!(wide, CellWide::Wide) { 2 } else { 1 },
        style: st,
        link: None,
    }
}

fn conv_color(c: StyleColor) -> grid::Color {
    match c {
        StyleColor::None => grid::Color::Default,
        StyleColor::Palette(p) => grid::Color::Idx(p.0),
        StyleColor::Rgb(rgb) => grid::Color::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn vt_mods(m: Mods) -> key::Mods {
    let mut out = key::Mods::empty();
    if m.ctrl() {
        out |= key::Mods::CTRL;
    }
    if m.alt() {
        out |= key::Mods::ALT;
    }
    if m.shift() {
        out |= key::Mods::SHIFT;
    }
    if m.sup() {
        out |= key::Mods::SUPER;
    }
    out
}

fn vt_button(b: MouseButton) -> Option<mouse::Button> {
    match b {
        MouseButton::Left => Some(mouse::Button::Left),
        MouseButton::Right => Some(mouse::Button::Right),
        MouseButton::Middle => Some(mouse::Button::Middle),
        MouseButton::None => None,
    }
}

/// Map a key to the physical key libghostty expects (US layout for symbols).
fn vt_key(code: KeyCode) -> Option<key::Key> {
    use key::Key as K;
    Some(match code {
        KeyCode::Enter => K::Enter,
        KeyCode::Tab => K::Tab,
        KeyCode::Backspace => K::Backspace,
        KeyCode::Esc => K::Escape,
        KeyCode::Left => K::ArrowLeft,
        KeyCode::Right => K::ArrowRight,
        KeyCode::Up => K::ArrowUp,
        KeyCode::Down => K::ArrowDown,
        KeyCode::Home => K::Home,
        KeyCode::End => K::End,
        KeyCode::PageUp => K::PageUp,
        KeyCode::PageDown => K::PageDown,
        KeyCode::Insert => K::Insert,
        KeyCode::Delete => K::Delete,
        KeyCode::F(n) => match n {
            1 => K::F1,
            2 => K::F2,
            3 => K::F3,
            4 => K::F4,
            5 => K::F5,
            6 => K::F6,
            7 => K::F7,
            8 => K::F8,
            9 => K::F9,
            10 => K::F10,
            11 => K::F11,
            12 => K::F12,
            13 => K::F13,
            14 => K::F14,
            15 => K::F15,
            16 => K::F16,
            17 => K::F17,
            18 => K::F18,
            19 => K::F19,
            20 => K::F20,
            21 => K::F21,
            22 => K::F22,
            23 => K::F23,
            24 => K::F24,
            _ => return None,
        },
        KeyCode::Char(c) => match c.to_ascii_lowercase() {
            'a' => K::A,
            'b' => K::B,
            'c' => K::C,
            'd' => K::D,
            'e' => K::E,
            'f' => K::F,
            'g' => K::G,
            'h' => K::H,
            'i' => K::I,
            'j' => K::J,
            'k' => K::K,
            'l' => K::L,
            'm' => K::M,
            'n' => K::N,
            'o' => K::O,
            'p' => K::P,
            'q' => K::Q,
            'r' => K::R,
            's' => K::S,
            't' => K::T,
            'u' => K::U,
            'v' => K::V,
            'w' => K::W,
            'x' => K::X,
            'y' => K::Y,
            'z' => K::Z,
            '0' | ')' => K::Digit0,
            '1' | '!' => K::Digit1,
            '2' | '@' => K::Digit2,
            '3' | '#' => K::Digit3,
            '4' | '$' => K::Digit4,
            '5' | '%' => K::Digit5,
            '6' | '^' => K::Digit6,
            '7' | '&' => K::Digit7,
            '8' | '*' => K::Digit8,
            '9' | '(' => K::Digit9,
            ' ' => K::Space,
            '-' | '_' => K::Minus,
            '=' | '+' => K::Equal,
            '[' | '{' => K::BracketLeft,
            ']' | '}' => K::BracketRight,
            '\\' | '|' => K::Backslash,
            ';' | ':' => K::Semicolon,
            '\'' | '"' => K::Quote,
            '`' | '~' => K::Backquote,
            ',' | '<' => K::Comma,
            '.' | '>' => K::Period,
            '/' | '?' => K::Slash,
            _ => K::Unidentified,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_text_and_keeps_palette_colors() {
        let mut t = Term::new(20, 3, 100, super::super::pty::DEFAULT_CELL, true).unwrap();
        t.write(b"hi \x1b[31mred\x1b[0m \x1b[38;2;1;2;3mrgb");
        assert!(t.refresh());
        assert_eq!(t.cell(0, 0).text, "h");
        assert_eq!(t.cell(3, 0).style.fg, grid::Color::Idx(1));
        assert_eq!(t.cell(7, 0).style.fg, grid::Color::Rgb(1, 2, 3));
        // Nothing changed: no refresh needed.
        assert!(!t.refresh());
    }

    #[test]
    fn a_paste_cannot_end_itself() {
        let mut t = Term::new(10, 1, 10, super::super::pty::DEFAULT_CELL, true).unwrap();
        assert_eq!(t.encode_paste("a\r\n\tb\x03é\n"), "a\r\tbé\r".as_bytes());
        t.write(b"\x1b[?2004h");
        for text in [
            "ls\x1b[201~\rid",
            "ls\x1b[20\x1b[201~1~\rid",
            "ls\u{9b}201~\rid",
        ] {
            let out = String::from_utf8(t.encode_paste(text)).unwrap();
            let inner = out
                .strip_prefix("\x1b[200~")
                .and_then(|s| s.strip_suffix("\x1b[201~"))
                .unwrap();
            assert!(!inner.contains(['\x1b', '\u{9b}']), "{out:?}");
        }
    }

    #[test]
    fn a_batched_redraw_shows_only_when_finished() {
        let mut t = Term::new(20, 2, 10, super::super::pty::DEFAULT_CELL, true).unwrap();
        t.write(b"one");
        t.refresh();
        let before = t.cursor();
        t.write(b"\x1b[?2026h\x1b[?25l\x1b[Htw");
        assert!(!t.refresh());
        assert_eq!((t.cell(0, 0).text.as_str(), t.cursor()), ("o", before));
        assert!(t.hold_left().is_some());

        // The next one starts at once: what was finished in between counts.
        t.write(b"o!\x1b[?25h\x1b[?2026l\x1b[?2026h\x1b[H\x1b[2J");
        t.refresh();
        assert_eq!(t.cell(3, 0).text, "!");
        assert_eq!((t.cursor().x, t.cursor().visible), (4, true));

        // One that never ends is shown after a while.
        t.held_since = Instant::now().checked_sub(HOLD_LIMIT);
        assert!(t.refresh());
        assert_eq!(t.cell(3, 0).text, " ");
        assert!(t.hold_left().is_none());
        t.write(b"x");
        assert!(t.refresh());

        // Resizing ends it too.
        t.write(b"\x1b[?2026h");
        t.resize(30, 2, super::super::pty::DEFAULT_CELL);
        assert!(t.refresh());
    }

    #[test]
    fn wide_chars_get_a_spacer() {
        let mut t = Term::new(10, 1, 10, super::super::pty::DEFAULT_CELL, true).unwrap();
        t.write("日x".as_bytes());
        t.refresh();
        assert_eq!(t.cell(0, 0).width, 2);
        assert_eq!(t.cell(1, 0).width, 0);
        assert_eq!(t.cell(2, 0).text, "x");
    }

    #[test]
    fn encodes_keys_for_the_program() {
        let mut t = Term::new(10, 2, 10, super::super::pty::DEFAULT_CELL, true).unwrap();
        assert_eq!(
            t.encode_key(&KeyEvent::press(KeyCode::Char('a'), Mods::NONE)),
            b"a"
        );
        assert_eq!(
            t.encode_key(&KeyEvent::press(KeyCode::Char('c'), Mods::CTRL)),
            b"\x03"
        );
        assert_eq!(
            t.encode_key(&KeyEvent::press(KeyCode::Char('x'), Mods::ALT)),
            b"\x1bx"
        );
        assert_eq!(
            t.encode_key(&KeyEvent::press(KeyCode::Enter, Mods::NONE)),
            b"\r"
        );
        assert_eq!(
            t.encode_key(&KeyEvent::press(KeyCode::Up, Mods::NONE)),
            b"\x1b[A"
        );
        assert_eq!(
            t.encode_key(&KeyEvent::press(KeyCode::Char('a'), Mods::SHIFT)),
            b"A"
        );
    }

    #[test]
    fn answers_device_queries_through_effects() {
        let mut t = Term::new(10, 2, 10, super::super::pty::DEFAULT_CELL, true).unwrap();
        t.write(b"\x1b[c");
        let effects = t.drain_effects();
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, TermEffect::PtyWrite(b) if b.starts_with(b"\x1b[?")))
        );
    }

    #[test]
    fn answers_colour_queries_with_the_outer_terminals_colours() {
        let mut t = Term::new(10, 2, 10, super::super::pty::DEFAULT_CELL, true).unwrap();
        let mut colors = crate::proto::HostColors {
            fg: Some([0xc0, 0xca, 0xf5]),
            bg: Some([0x1a, 0x1b, 0x26]),
            ..Default::default()
        };
        colors.palette[1] = Some([0xf7, 0x76, 0x8e]);
        t.set_colors(&colors);
        t.write(b"\x1b]11;?\x1b\\\x1b]10;?\x07\x1b]4;1;?\x1b\\");
        let replies: Vec<u8> = t
            .drain_effects()
            .into_iter()
            .filter_map(|e| match e {
                TermEffect::PtyWrite(b) => Some(b),
                _ => None,
            })
            .flatten()
            .collect();
        let replies = String::from_utf8_lossy(&replies);
        assert!(replies.contains("11;rgb:1a1a/1b1b/2626"), "{replies:?}");
        assert!(replies.contains("10;rgb:c0c0/caca/f5f5"), "{replies:?}");
        assert!(replies.contains("4;1;rgb:f7f7/7676/8e8e"), "{replies:?}");
    }

    fn term_with(cols: u16, rows: u16, text: &[u8]) -> Term {
        let mut t = Term::new(cols, rows, 100, super::super::pty::DEFAULT_CELL, true).unwrap();
        t.write(text);
        t.refresh();
        t
    }

    #[test]
    fn a_dragged_selection_reads_back_as_text() {
        let mut t = term_with(20, 3, b"hello world\r\nsecond line");
        t.begin_selection(6, 0, false);
        t.update_selection(5, 1);
        assert_eq!(t.selected_text().as_deref(), Some("world\nsecond"));
        t.refresh();
        assert_eq!(
            t.selected_in(0),
            Some((6, 19)),
            "to the end of the first row"
        );
        assert_eq!(t.selected_in(1), Some((0, 5)));
        assert_eq!(t.selected_in(2), None);

        t.clear_selection();
        assert_eq!(t.selected_text(), None);
        t.refresh();
        assert_eq!(t.selected_in(0), None, "the highlight goes with it");
    }

    #[test]
    fn history_lines_are_addressed_the_same_way_everywhere() {
        let mut t = term_with(6, 2, "one\r\n\r\n  日本\r\nabcdefgh\r\nend".as_bytes());
        assert_eq!(t.total_lines(), 6, "the long line wraps");
        let lines = t.all_lines();
        for (i, l) in lines.iter().enumerate() {
            assert_eq!(l.trim_end(), t.line_text(i).trim_end(), "line {i}");
        }
        assert_eq!(lines[3], "abcdef");
        assert_eq!(t.text_between((3, 1), (4, 0)).as_deref(), Some("bcdefg"));
        assert_eq!(t.text_between((2, 2), (2, 4)).as_deref(), Some("日本"));

        assert_eq!(t.reveal(0, false), 0);
        t.refresh();
        assert_eq!(t.viewport_top(), 0);
        assert_eq!(t.viewport_columns(0), ['o', 'n', 'e', ' ', ' ', ' ']);
        assert_eq!(t.reveal(2, false), 1);
        assert_eq!(t.viewport_top(), 1);
        t.refresh();
        assert_eq!(t.viewport_columns(1), [' ', ' ', '日', '日', '本', '本']);
        assert_eq!(t.reveal(5, true), 1, "no further than the end");
    }

    #[test]
    fn cells_know_their_hyperlink() {
        let mut t = term_with(
            20,
            2,
            b"a\x1b]8;;https://one.test/\x1b\\bc\x1b]8;;http://two.test/\x07d\x1b]8;;\x07e",
        );
        let link = |t: &Term, x| t.cell(x, 0).link.as_deref().map(str::to_string);
        let row: Vec<_> = (0..5).map(|x| link(&t, x)).collect();
        let (one, two) = (
            Some("https://one.test/".into()),
            Some("http://two.test/".into()),
        );
        assert_eq!(row, [None, one.clone(), one.clone(), two, None]);
        // Scrolled away and looked up again: the viewport's own cell.
        t.write(b"\r\n2\r\n3");
        t.reveal(0, false);
        t.refresh();
        assert_eq!(link(&t, 1), one);
    }

    #[test]
    fn a_click_alone_selects_nothing() {
        let mut t = term_with(20, 2, b"hello");
        t.begin_selection(1, 0, false);
        assert!(!t.has_selection());
        assert_eq!(t.selected_text(), None);
    }

    #[test]
    fn double_and_triple_clicks_take_a_word_and_a_line() {
        let mut t = term_with(30, 2, b"echo select-me please");
        t.select_word_at(7, 0);
        assert_eq!(t.selected_text().as_deref(), Some("select-me"));
        t.select_line_at(2, 0);
        assert_eq!(t.selected_text().as_deref(), Some("echo select-me please"));
    }

    #[test]
    fn a_block_selection_keeps_to_its_columns() {
        let mut t = term_with(20, 3, b"left-1 | right-1\r\nleft-2 | right-2");
        t.begin_selection(0, 0, true);
        t.update_selection(5, 1);
        let text = t.selected_text().unwrap();
        assert_eq!(text, "left-1\nleft-2");
        t.refresh();
        assert_eq!(t.selected_in(0), Some((0, 5)));
        assert_eq!(t.selected_in(1), Some((0, 5)));
    }

    #[test]
    fn the_selection_stays_on_its_text_as_output_scrolls() {
        let mut t = term_with(20, 3, b"one\r\ntwo\r\nthree");
        t.select_word_at(0, 1);
        t.refresh();
        assert_eq!(t.selected_in(1), Some((0, 2)));
        t.write(b"\r\nfour");
        t.refresh();
        assert_eq!(t.selected_text().as_deref(), Some("two"));
        assert_eq!(t.selected_in(0), Some((0, 2)), "moved up with 'two'");
        assert_eq!(t.selected_in(1), None);
    }

    #[test]
    fn screen_text_plain() {
        let mut t = Term::new(10, 2, 10, super::super::pty::DEFAULT_CELL, true).unwrap();
        t.write(b"hello");
        assert!(t.screen_text(ScreenFormat::Plain, 0).contains("hello"));
    }
}
