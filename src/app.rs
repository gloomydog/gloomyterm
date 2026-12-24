//! Window independent application logic: tabs, panes, input handling and drawing.

use crate::config::{Action, BarPos, Config, Key};
use crate::copy::{self, CopyMode, Outcome};
use crate::font::Fonts;
use crate::keys::{self, ALT, CTRL, SHIFT, sym};
use crate::layout::{self, BORDER, Border, Dir, Node, PaneId, Rect};
use crate::pty::{self, Pty};
use crate::render::{Canvas, Hl, RowCtx, premul};
use crate::term::*;
use std::collections::VecDeque;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub struct Pane {
    pub id: PaneId,
    pub term: Term,
    parser: vte::Parser,
    pub pty: Pty,
    pub wbuf: VecDeque<u8>,
    /// The terminal side is gone although the shell is still alive.
    pub eof: bool,
    copy: Option<CopyMode>,
    drawn_cursor: Option<(usize, usize, u8)>,
    used: u64,
}

impl Pane {
    pub fn write(&mut self, data: &[u8]) {
        self.wbuf.extend(data);
        self.flush();
    }

    pub fn flush(&mut self) {
        while !self.wbuf.is_empty() {
            let b = self.wbuf.as_slices().0;
            let n = unsafe { libc::write(self.pty.master.as_raw_fd(), b.as_ptr().cast(), b.len()) };
            if n <= 0 {
                let e = std::io::Error::last_os_error();
                match e.kind() {
                    std::io::ErrorKind::Interrupted => continue,
                    std::io::ErrorKind::WouldBlock => {}
                    _ => self.wbuf.clear(),
                }
                break;
            }
            self.wbuf.drain(..n as usize);
        }
        if self.wbuf.is_empty() && self.wbuf.capacity() > 4096 {
            self.wbuf = VecDeque::new();
        }
    }
}

pub struct Tab {
    root: Node,
    active: PaneId,
    last: Option<PaneId>,
    zoom: bool,
    name: Option<String>,
    command: String,
    bell: bool,
    preset: usize,
}

enum Prompt {
    Rename(String),
    Search(String, bool),
}

/// Labels on every visible link, waiting for one to be typed.
struct UrlMode {
    pane: PaneId,
    items: Vec<(String, u64, usize, String)>,
    typed: String,
}

const LABELS: &[u8] = b"sadfjklewcmpgh";

enum Drag {
    None,
    Border(Border),
    Select { pane: PaneId, origin: Sel, moved: bool },
    App { pane: PaneId, button: u8 },
}

/// Requests for the Wayland side, executed after the current event.
pub enum Request {
    SetClipboard(Vec<u8>, /* primary */ bool),
    Paste(PaneId, /* primary */ bool),
    Fullscreen,
}

pub struct App {
    pub cfg: Config,
    cfg_path: PathBuf,
    command: Vec<String>,
    start_dir: Option<String>,
    fonts: Fonts,
    pub scale: f64,
    zoom_pt: f64,
    /// Window size in buffer pixels.
    pub size: (i32, i32),
    pub panes: Vec<Pane>,
    tabs: Vec<Tab>,
    tab: usize,
    last_tab: Option<usize>,
    next_id: PaneId,
    visible: Vec<(PaneId, Rect)>,
    borders: Vec<Border>,
    content: Rect,
    clock: u64,
    layout_stamp: u64,
    bar_stamp: u64,
    bar_cells: Vec<Cell>,
    bar_tabs: Vec<(usize, usize)>,
    message: Option<String>,
    pub focused: bool,
    pub preedit: String,
    prefix: bool,
    prefix_repeat: Option<Instant>,
    urls: Option<UrlMode>,
    /// Hyperlink under the pointer, shown in the bar.
    hover: Option<String>,
    prompt: Option<Prompt>,
    search: (String, bool),
    pub mouse: (i32, i32),
    drag: Drag,
    clicks: (Instant, (u64, usize), u8),
    hover_cell: Option<(PaneId, usize, usize)>,
    wheel: f64,
    pub autoscroll: Option<Instant>,
    pub dirty: bool,
    pub render_at: Option<Instant>,
    batch_start: Option<Instant>,
    /// Visible output since the last frame, and when that was.
    unseen: usize,
    last_frame: Instant,
    pub names_at: Option<Instant>,
    pub requests: Vec<Request>,
    pub exit: bool,
    scratch: Vec<(u32, u32)>,
}

const MIN_CELLS: i32 = 2;
const REPLY_MAX: usize = 1 << 20;
/// Bytes per frame above which the frame rate is halved.
const FLOOD: usize = 128 << 10;

impl App {
    pub fn new(cfg_path: PathBuf, start_dir: Option<String>, command: Vec<String>) -> Result<App, String> {
        let cfg = Config::load(&cfg_path);
        let fonts = Fonts::new(&cfg.font, &cfg.fallback_font, 1.0, 0.0)?;
        Ok(App {
            cfg,
            cfg_path,
            command,
            start_dir,
            fonts,
            scale: 1.0,
            zoom_pt: 0.0,
            size: (0, 0),
            panes: Vec::new(),
            tabs: Vec::new(),
            tab: 0,
            last_tab: None,
            next_id: 1,
            visible: Vec::new(),
            borders: Vec::new(),
            content: Rect::default(),
            clock: 1,
            layout_stamp: 1,
            bar_stamp: 1,
            bar_cells: Vec::new(),
            bar_tabs: Vec::new(),
            message: None,
            focused: false,
            preedit: String::new(),
            prefix: false,
            prefix_repeat: None,
            urls: None,
            hover: None,
            prompt: None,
            search: (String::new(), true),
            mouse: (0, 0),
            drag: Drag::None,
            clicks: (Instant::now(), (u64::MAX, 0), 0),
            hover_cell: None,
            wheel: 0.0,
            autoscroll: None,
            dirty: true,
            render_at: None,
            batch_start: None,
            unseen: 0,
            last_frame: Instant::now(),
            names_at: None,
            requests: Vec::new(),
            exit: false,
            scratch: Vec::new(),
        })
    }

    // ---- lookup helpers ----

    fn cell(&self) -> (i32, i32) {
        (self.fonts.cell_w as i32, self.fonts.cell_h as i32)
    }
    pub fn pane(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }
    fn active_id(&self) -> PaneId {
        self.tabs[self.tab].active
    }
    fn active(&mut self) -> &mut Pane {
        let id = self.active_id();
        self.panes.iter_mut().find(|p| p.id == id).expect("active pane exists")
    }
    fn rect_of(&self, id: PaneId) -> Option<Rect> {
        self.visible.iter().find(|p| p.0 == id).map(|p| p.1)
    }
    /// The next key goes to a prefix or copy mode command, so input methods must stay out.
    pub fn wants_raw_keys(&self) -> bool {
        let id = self.tabs.get(self.tab).map(|t| t.active);
        self.prompt.is_none()
            && (self.prefix || self.urls.is_some() || self.panes.iter().any(|p| Some(p.id) == id && p.copy.is_some()))
    }

    // ---- redraw scheduling ----

    pub fn redraw(&mut self) {
        self.dirty = true;
        self.render_at = None;
    }

    /// Output usually comes in bursts: wait for a short pause before drawing.
    fn redraw_batched(&mut self) {
        let now = Instant::now();
        if !self.dirty {
            self.dirty = true;
            self.batch_start = Some(now);
        } else if self.render_at.is_none() {
            return;
        }
        let limit = self.batch_start.unwrap_or(now) + Duration::from_millis(4);
        let mut at = limit.min(now + Duration::from_micros(500));
        if self.unseen > FLOOD {
            // Text is rushing by far too fast to read, and drawing holds up its producer.
            at = at.max(self.last_frame + Duration::from_millis(33));
        }
        self.render_at = Some(at);
    }

    /// End of a synchronized update that is holding back rendering, if any.
    pub fn sync_until(&self) -> Option<Instant> {
        let vis = |id| self.visible.iter().any(|v| v.0 == id);
        self.panes.iter().filter(|p| vis(p.id)).filter_map(|p| p.term.sync).min().map(|t| t + Duration::from_millis(150))
    }

    // ---- layout ----

    pub fn set_scale(&mut self, scale: f64) {
        if scale != self.scale {
            self.scale = scale;
            self.update_font();
        }
    }

    fn update_font(&mut self) {
        if let Err(e) = self.fonts.set_size(self.scale, self.zoom_pt) {
            eprintln!("gloomyterm: {e}");
        }
        self.bar_cells.clear();
        self.relayout();
    }

    pub fn set_size(&mut self, w: i32, h: i32) {
        if (w, h) == self.size {
            return;
        }
        self.size = (w, h);
        if self.tabs.is_empty() {
            self.relayout();
            self.new_tab();
        } else {
            self.relayout();
        }
    }

    fn relayout(&mut self) {
        let ch = self.cell().1;
        let bar = if self.cfg.bar == BarPos::None { 0 } else { ch };
        let y = if self.cfg.bar == BarPos::Top { bar } else { 0 };
        self.content = Rect { x: 0, y, w: self.size.0, h: (self.size.1 - bar).max(1) };
        self.layout_stamp = self.clock;
        self.urls = None;
        self.redraw();
        self.visible.clear();
        self.borders.clear();
        let Some(tab) = self.tabs.get(self.tab) else { return };
        if tab.zoom {
            self.visible.push((tab.active, self.content));
        } else {
            tab.root.layout(self.content, &mut self.visible, &mut self.borders);
        }
        for (id, r) in self.visible.clone() {
            let (cols, rows) = self.grid_size(r);
            let cell = (self.fonts.cell_w, self.fonts.cell_h);
            let Some(p) = self.panes.iter_mut().find(|p| p.id == id) else { continue };
            if (cols, rows) != (p.term.cols, p.term.rows) || cell != p.term.cell_px {
                p.term.cell_px = cell;
                p.term.resize(cols, rows);
                p.pty.resize(pty::winsize(cols, rows, cell));
                if let Some(c) = &mut p.copy {
                    c.sync(&mut p.term);
                }
            }
        }
    }

    fn grid_size(&self, r: Rect) -> (usize, usize) {
        let (cw, ch) = self.cell();
        ((r.w / cw).max(2) as usize, (r.h / ch).max(1) as usize)
    }

    // ---- panes and tabs ----

    fn spawn(&mut self, id: PaneId, r: Rect, cwd: Option<String>) -> bool {
        let (cols, rows) = self.grid_size(r);
        let cell = (self.fonts.cell_w, self.fonts.cell_h);
        let first = self.panes.is_empty() && !self.command.is_empty();
        let argv = if first {
            std::mem::take(&mut self.command)
        } else if !self.cfg.shell.is_empty() {
            self.cfg.shell.clone()
        } else {
            vec![std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into())]
        };
        let ws = pty::winsize(cols, rows, cell);
        let pty = match Pty::spawn(&argv, self.cfg.login && !first, &self.cfg.term, cwd.as_deref(), ws) {
            Ok(p) => p,
            Err(e) => {
                self.message = Some(format!("cannot start {}: {e}", argv[0]));
                eprintln!("gloomyterm: cannot start {}: {e}", argv[0]);
                return false;
            }
        };
        let mut term = Term::new(cols, rows, self.cfg.scrollback, self.cfg.pal.clone());
        term.clock = self.clock;
        term.cell_px = cell;
        self.panes.push(Pane {
            id,
            term,
            parser: vte::Parser::new(),
            pty,
            wbuf: VecDeque::new(),
            eof: false,
            copy: None,
            drawn_cursor: None,
            used: 0,
        });
        self.names_at = Some(Instant::now() + Duration::from_millis(100));
        true
    }

    fn new_id(&mut self) -> PaneId {
        self.next_id += 1;
        self.next_id - 1
    }

    /// Working directory for a new pane: the one of the active pane.
    fn current_dir(&mut self) -> Option<String> {
        if self.tabs.is_empty() {
            return self.start_dir.take();
        }
        let p = self.active();
        p.pty.cwd().or_else(|| p.term.cwd.clone())
    }

    fn new_tab(&mut self) {
        let (id, cwd) = (self.new_id(), self.current_dir());
        if !self.spawn(id, self.content, cwd) {
            self.exit = self.tabs.is_empty();
            return;
        }
        self.add_tab(id);
    }

    fn add_tab(&mut self, id: PaneId) {
        self.tabs.push(Tab {
            root: Node::Leaf(id),
            active: id,
            last: None,
            zoom: false,
            name: None,
            command: String::new(),
            bell: false,
            preset: 0,
        });
        if self.tabs.len() == 1 {
            self.tab = 0;
            self.relayout();
            self.set_active(id);
        } else {
            self.select_tab(self.tabs.len() - 1);
        }
        self.refresh_names();
    }

    fn select_tab(&mut self, i: usize) {
        if i >= self.tabs.len() || i == self.tab {
            return;
        }
        self.focus_event(false);
        self.last_tab = Some(self.tab);
        self.tab = i;
        self.tabs[i].bell = false;
        self.relayout();
        self.focus_event(true);
    }

    fn split(&mut self, row: bool) {
        let target = self.active_id();
        if self.tabs[self.tab].zoom {
            self.toggle_zoom();
        }
        let Some(r) = self.rect_of(target) else { return };
        let (cw, ch) = self.cell();
        let too_small = if row { r.w < 2 * MIN_CELLS * cw + BORDER } else { r.h < 2 * ch + BORDER };
        if too_small {
            self.message = Some("no space for a new pane".into());
            return self.redraw();
        }
        let (id, cwd) = (self.new_id(), self.current_dir());
        let half = if row { Rect { w: (r.w - BORDER) / 2, ..r } } else { Rect { h: (r.h - BORDER) / 2, ..r } };
        if self.spawn(id, half, cwd) {
            self.tabs[self.tab].root.split(target, row, id);
            self.relayout();
            self.set_active(id);
        }
    }

    fn focus_event(&mut self, on: bool) {
        if self.focused && !self.tabs.is_empty() {
            let p = self.active();
            if p.term.is(mode::FOCUS) {
                p.write(if on { b"\x1b[I" } else { b"\x1b[O" });
            }
        }
    }

    pub fn set_focused(&mut self, on: bool) {
        if on == self.focused {
            return;
        }
        if on {
            self.focused = true;
            self.focus_event(true);
        } else {
            self.focus_event(false);
            self.focused = false;
            self.preedit.clear();
        }
        self.redraw();
    }

    fn set_active(&mut self, id: PaneId) {
        let old = self.active_id();
        self.close_urls();
        if old != id {
            self.focus_event(false);
            let t = &mut self.tabs[self.tab];
            t.last = Some(old);
            t.active = id;
            self.focus_event(true);
            // The highlighted part of the borders changes.
            self.layout_stamp = self.clock;
        }
        let clock = self.clock;
        self.active().used = clock;
        self.refresh_names();
        self.redraw();
    }

    fn toggle_zoom(&mut self) {
        let t = &mut self.tabs[self.tab];
        t.zoom = !t.zoom && !matches!(t.root, Node::Leaf(_));
        self.relayout();
    }

    fn unzoom(&mut self) {
        if self.tabs[self.tab].zoom {
            self.toggle_zoom();
        }
    }

    pub fn close_pane(&mut self, id: PaneId) {
        let Some(i) = self.panes.iter().position(|p| p.id == id) else { return };
        self.panes.remove(i);
        pty::reap();
        if matches!(self.drag, Drag::Select { pane, .. } | Drag::App { pane, .. } if pane == id) {
            self.drag = Drag::None;
        }
        self.detach(id);
        unsafe { libc::malloc_trim(0) };
    }

    /// Take a pane out of its tab, removing the tab when it was the last one.
    fn detach(&mut self, id: PaneId) {
        let ids = |t: &Tab| {
            let mut v = Vec::new();
            t.root.leaves(&mut v);
            v
        };
        let Some(ti) = self.tabs.iter().position(|t| ids(t).contains(&id)) else { return };
        let t = &mut self.tabs[ti];
        if t.root.remove(id) {
            t.zoom = false;
            if t.last == Some(id) {
                t.last = None;
            }
            if t.active == id {
                let left = ids(t);
                let recent = left.iter().max_by_key(|l| self.panes.iter().find(|p| p.id == **l).map_or(0, |p| p.used));
                t.active = t.last.take().unwrap_or(*recent.expect("a split has other panes"));
            }
        } else {
            self.tabs.remove(ti);
            if self.tabs.is_empty() {
                self.exit = true;
                return;
            }
            let shift = |i: usize| if i > ti { i - 1 } else { i };
            let last = self.last_tab.filter(|l| *l != ti).map(shift);
            if self.tab == ti {
                self.tab = last.unwrap_or(ti.saturating_sub(1)).min(self.tabs.len() - 1);
                self.last_tab = None;
            } else {
                self.tab = shift(self.tab);
                self.last_tab = last;
            }
        }
        if ti == self.tab || self.visible.iter().any(|v| v.0 == id) {
            self.relayout();
            self.focus_event(true);
        }
        self.refresh_names();
        self.redraw();
    }

    /// Update the tab titles from the foreground processes.
    pub fn refresh_names(&mut self) {
        self.names_at = None;
        pty::reap();
        self.panes.iter_mut().for_each(|p| p.term.collect_images());
        for t in &mut self.tabs {
            if let Some(p) = self.panes.iter().find(|p| p.id == t.active) {
                if let Some(n) = p.pty.command_name().filter(|n| *n != t.command) {
                    t.command = n;
                    self.dirty = true;
                }
            }
        }
    }

    pub fn window_title(&self) -> String {
        let Some(t) = self.tabs.get(self.tab) else { return "gloomyterm".into() };
        let title = self.panes.iter().find(|p| p.id == t.active).map(|p| p.term.title.as_str()).unwrap_or("");
        if title.is_empty() { t.command.clone() } else { title.into() }
    }

    // ---- terminal output ----

    pub fn feed(&mut self, id: PaneId, data: &[u8]) {
        let visible = self.visible.iter().any(|v| v.0 == id);
        let Some(p) = self.panes.iter_mut().find(|p| p.id == id) else { return };
        p.term.feed(&mut p.parser, data);
        if !p.term.out.is_empty() {
            let out = std::mem::take(&mut p.term.out);
            // A program that asks but never reads the answers gets no more of them.
            if p.wbuf.len() < REPLY_MAX {
                p.write(&out);
            }
        }
        for e in std::mem::take(&mut p.term.events) {
            match e {
                Event::Title => self.dirty = true,
                Event::ClipboardSet(d) => self.requests.push(Request::SetClipboard(d, false)),
                Event::Bell => {
                    for (i, t) in self.tabs.iter_mut().enumerate() {
                        if i != self.tab && !t.bell && has(&t.root, id) {
                            t.bell = true;
                            self.dirty = true;
                        }
                    }
                }
            }
        }
        if self.names_at.is_none() {
            self.names_at = Some(Instant::now() + Duration::from_millis(300));
        }
        if visible {
            self.unseen += data.len();
            self.redraw_batched();
        }
    }

    // ---- keyboard ----

    /// Handle a key press. Returns whether holding the key may repeat it.
    pub fn key(&mut self, ks: u32, text: &str, base: u32, mods: u8) -> bool {
        if self.tabs.is_empty() || keys::is_modifier(ks) {
            return false;
        }
        if self.message.take().is_some() {
            self.redraw();
        }
        if self.prompt.is_some() {
            self.prompt_key(ks, text, mods);
            return true;
        }
        if self.urls.is_some() {
            self.url_key(ks, text, mods);
            return false;
        }
        let key = Key::new(mods, ks);
        let lookup = |l: &[(Key, Action)]| l.iter().find(|b| b.0 == key).map(|b| b.1);
        if self.prefix {
            self.prefix = false;
            let repeating = self.prefix_repeat.take();
            let a = lookup(&self.cfg.prefix_keys);
            self.redraw();
            match repeating {
                // The repeat window accepts only repeatable commands.
                Some(until) if Instant::now() > until || !a.is_some_and(Action::repeats) => {}
                _ => {
                    let Some(a) = a else { return false };
                    self.run(a);
                    if a.repeats() {
                        self.prefix = true;
                        self.prefix_repeat = Some(Instant::now() + Duration::from_millis(500));
                    }
                    return a.repeats();
                }
            }
        }
        if Some(key) == self.cfg.prefix {
            self.prefix = true;
            self.redraw();
            return false;
        }
        if let Some(a) = lookup(&self.cfg.keys).filter(|a| *a != Action::None) {
            self.run(a);
            return a.repeats();
        }
        if self.active().copy.is_some() {
            self.copy_key(keys::normalize(ks), mods);
            return true;
        }
        let p = self.active();
        let out = keys::encode(&p.term, ks, text, base, mods);
        if !out.is_empty() {
            self.type_bytes(&out);
        }
        true
    }

    fn type_bytes(&mut self, out: &[u8]) {
        let p = self.active();
        if p.term.view > 0 || p.term.sel.is_some() {
            p.term.set_view(0);
            p.term.set_sel(None);
            self.redraw();
        }
        self.active().write(out);
    }

    /// Text committed by an input method.
    pub fn commit_text(&mut self, s: &str) {
        if let Some(Prompt::Rename(t) | Prompt::Search(t, _)) = &mut self.prompt {
            t.push_str(s);
            self.redraw();
        } else if !self.tabs.is_empty() && self.active().copy.is_none() {
            self.type_bytes(s.as_bytes());
        }
    }

    pub fn set_preedit(&mut self, s: String) {
        if s != self.preedit {
            self.preedit = s;
            if !self.tabs.is_empty() {
                let p = self.active();
                p.term.stamp_row(p.term.cursor().0);
            }
            self.redraw();
        }
    }

    pub fn paste(&mut self, id: PaneId, data: &[u8]) {
        if let Some(p) = self.pane(id) {
            let out = keys::paste(&p.term, data);
            p.term.set_view(0);
            p.write(&out);
            self.redraw();
        }
    }

    fn prompt_key(&mut self, ks: u32, text: &str, mods: u8) {
        self.redraw();
        let Some(Prompt::Rename(s) | Prompt::Search(s, _)) = &mut self.prompt else { return };
        match keys::normalize(ks) {
            sym::RETURN => match self.prompt.take() {
                Some(Prompt::Rename(s)) => {
                    let s = s.trim();
                    self.tabs[self.tab].name = (!s.is_empty()).then(|| s.to_string());
                }
                Some(Prompt::Search(s, fwd)) => {
                    if !s.is_empty() {
                        self.search = (s, fwd);
                    }
                    self.search_again(false);
                }
                None => {}
            },
            sym::BACKSPACE => {
                s.pop();
            }
            sym::ESCAPE => self.prompt = None,
            _ if mods & CTRL != 0 => match text {
                "\x15" => s.clear(),
                "\x03" | "\x07" => self.prompt = None,
                _ => {}
            },
            _ if mods & ALT == 0 => s.extend(text.chars().filter(|c| !c.is_control())),
            _ => {}
        }
    }

    fn show_urls(&mut self) {
        let p = self.active();
        let urls = p.term.visible_urls();
        if urls.is_empty() {
            self.message = Some("no links".into());
            return;
        }
        p.term.touch_all();
        let pane = p.id;
        let n = LABELS.len();
        let label = |i: usize| -> String {
            let l = |i: usize| LABELS[i] as char;
            if urls.len() <= n { l(i).into() } else { [l(i / n), l(i % n)].iter().collect() }
        };
        // The bottom links are usually the interesting ones; two letters cover 196 of them.
        let labels: Vec<String> = (0..urls.len().min(n * n)).map(label).collect();
        let items = labels.into_iter().zip(urls.into_iter().rev()).map(|(l, u)| (l, u.0, u.1, u.2)).collect();
        self.urls = Some(UrlMode { pane, items, typed: String::new() });
    }

    fn close_urls(&mut self) {
        if let Some(m) = self.urls.take() {
            if let Some(p) = self.pane(m.pane) {
                p.term.touch_all();
            }
            self.redraw();
        }
    }

    fn url_key(&mut self, ks: u32, text: &str, mods: u8) {
        let Some(m) = &mut self.urls else { return };
        if keys::normalize(ks) == sym::BACKSPACE {
            m.typed.pop();
        } else {
            m.typed.push_str(&text.to_ascii_lowercase());
            let hit = m.items.iter().find(|i| i.0 == m.typed).map(|i| i.3.clone());
            if hit.is_some() || mods & CTRL != 0 || !m.items.iter().any(|i| i.0.starts_with(&m.typed)) {
                self.close_urls();
            }
            match hit {
                Some(u) if mods & SHIFT != 0 => self.set_clipboard(Some(u), true),
                Some(u) => self.open_url(&u),
                None => {}
            }
        }
        if let Some(id) = self.urls.as_ref().map(|m| m.pane) {
            self.pane(id).into_iter().for_each(|p| p.term.touch_all());
        }
        self.redraw();
    }

    fn open_url(&mut self, url: &str) {
        if !may_open(url) {
            self.message = Some(format!("not opening {url}"));
            return self.redraw();
        }
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        spawn_detached(c);
        // The text of a link can claim another target than the real one.
        self.message = Some(format!("opening {url}"));
        self.redraw();
    }

    fn jump_prompt(&mut self, forward: bool) {
        let p = self.active();
        let from = p.copy.as_ref().map_or(p.term.view_line(0), |c| c.line);
        let to = p.term.prompt_near(from, forward);
        match (&mut p.copy, to) {
            (Some(c), Some(l)) => {
                (c.line, c.col) = (l, 0);
                c.sync(&mut p.term);
                p.term.touch_all();
            }
            (None, Some(l)) => p.term.set_view(p.term.screen_line().saturating_sub(l) as usize),
            (None, None) if forward => p.term.set_view(0),
            _ => self.message = Some("no more prompts".into()),
        }
    }

    /// Pane that receives something dropped at the pointer; it also gets the focus.
    pub fn drop_target(&mut self) -> Option<PaneId> {
        if self.tabs.is_empty() {
            return None;
        }
        let id = self.pane_under().unwrap_or(self.active_id());
        if id != self.active_id() {
            self.set_active(id);
        }
        Some(id)
    }

    /// Paste a text/uri-list as shell quoted paths.
    pub fn paste_uris(&mut self, id: PaneId, data: &[u8]) {
        let text = String::from_utf8_lossy(data);
        let items = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
        let out: String = items
            .map(|l| match l.strip_prefix("file://").and_then(|p| p.find('/').map(|i| &p[i..])) {
                Some(p) => shell_quote(&percent_decode(p)) + " ",
                None => shell_quote(l) + " ",
            })
            .collect();
        self.paste(id, out.as_bytes());
    }

    fn enter_copy(&mut self) {
        let p = self.active();
        if p.copy.is_none() {
            p.copy = Some(CopyMode::new(&mut p.term));
            p.term.touch_all();
        }
        self.redraw();
    }

    fn copy_key(&mut self, ks: u32, mods: u8) {
        let p = self.active();
        let Some(c) = &mut p.copy else { return };
        p.term.touch_all();
        match c.key(&mut p.term, ks, mods & CTRL != 0) {
            Outcome::Stay => {}
            Outcome::Yank => {
                let text = p.term.sel_text();
                self.leave_copy();
                self.set_clipboard(text, true);
            }
            Outcome::Exit => self.leave_copy(),
            Outcome::Prompt { forward } => self.prompt = Some(Prompt::Search(String::new(), forward)),
            Outcome::Again { reverse } => self.search_again(reverse),
        }
        self.redraw();
    }

    fn leave_copy(&mut self) {
        let p = self.active();
        p.copy = None;
        CopyMode::leave(&mut p.term);
    }

    fn search_again(&mut self, reverse: bool) {
        let (q, fwd) = self.search.clone();
        let p = self.active();
        if let (Some(c), false) = (&mut p.copy, q.is_empty()) {
            p.term.touch_all();
            if !c.search(&mut p.term, &q, fwd != reverse) {
                self.message = Some(format!("not found: {q}"));
            }
        }
    }

    fn set_clipboard(&mut self, text: Option<String>, both: bool) {
        if let Some(t) = text {
            let t = t.into_bytes();
            if both {
                self.requests.push(Request::SetClipboard(t.clone(), false));
            }
            self.requests.push(Request::SetClipboard(t, true));
        }
    }

    fn run(&mut self, a: Action) {
        use Action::*;
        let n = self.tabs.len();
        self.redraw();
        match a {
            None => {}
            SplitRight => self.split(true),
            SplitDown => self.split(false),
            Focus(d) => {
                self.unzoom();
                let used = |id| self.panes.iter().find(|p| p.id == id).map_or(0, |p| p.used);
                if let Some(id) = layout::neighbour(&self.visible, self.active_id(), d, used) {
                    self.set_active(id);
                }
            }
            Resize(d, cells) => {
                self.unzoom();
                let (cw, ch) = self.cell();
                let id = self.active_id();
                let root = &mut self.tabs[self.tab].root;
                if let Some(b) = root.resize_border(id, d, &self.borders) {
                    let step = cells * if b.row { cw } else { ch };
                    let sign = if matches!(d, Dir::Left | Dir::Up) { -1 } else { 1 };
                    let pos = if b.row { b.rect.x } else { b.rect.y } + sign * step;
                    root.move_border(&b, pos, if b.row { MIN_CELLS * cw } else { ch });
                    self.relayout();
                }
            }
            NextPane | SwapNext | SwapPrev => {
                self.unzoom();
                let (id, mut ids) = (self.active_id(), Vec::new());
                self.tabs[self.tab].root.leaves(&mut ids);
                let i = ids.iter().position(|x| *x == id).unwrap_or(0);
                let j = if a == SwapPrev { i + ids.len() - 1 } else { i + 1 } % ids.len();
                if a == NextPane {
                    self.set_active(ids[j]);
                } else {
                    self.tabs[self.tab].root.swap(id, ids[j]);
                    self.relayout();
                }
            }
            LastPane => {
                self.unzoom();
                if let Some(id) = self.tabs[self.tab].last {
                    self.set_active(id);
                }
            }
            BreakPane => {
                if !matches!(self.tabs[self.tab].root, Node::Leaf(_)) {
                    let id = self.active_id();
                    self.focus_event(false);
                    self.detach(id);
                    self.add_tab(id);
                }
            }
            ClosePane => self.close_pane(self.active_id()),
            Zoom => self.toggle_zoom(),
            NextLayout => {
                let mut ids = Vec::new();
                let t = &mut self.tabs[self.tab];
                t.zoom = false;
                t.root.leaves(&mut ids);
                t.root = layout::preset(&ids, t.preset);
                t.preset = (t.preset + 1) % 5;
                self.relayout();
            }
            NewTab => self.new_tab(),
            CloseTab => {
                let mut ids = Vec::new();
                self.tabs[self.tab].root.leaves(&mut ids);
                ids.into_iter().for_each(|id| self.close_pane(id));
            }
            RenameTab => {
                let t = &self.tabs[self.tab];
                self.prompt = Some(Prompt::Rename(t.name.clone().unwrap_or_else(|| t.command.clone())));
            }
            NextTab => self.select_tab((self.tab + 1) % n),
            PrevTab => self.select_tab((self.tab + n - 1) % n),
            LastTab => {
                if let Some(t) = self.last_tab {
                    self.select_tab(t);
                }
            }
            Tab(i) => self.select_tab(i.wrapping_sub(1)),
            CopyMode => self.enter_copy(),
            Search => {
                self.enter_copy();
                self.prompt = Some(Prompt::Search(String::new(), false));
            }
            Copy => {
                let text = self.active().term.sel_text();
                self.set_clipboard(text, true);
            }
            Paste | PastePrimary => {
                let id = self.active_id();
                self.requests.push(Request::Paste(id, a == PastePrimary));
            }
            PageUp | PageDown => {
                let p = self.active();
                let n = p.term.rows as isize;
                if p.copy.is_some() {
                    self.copy_key(if a == PageUp { sym::PAGE_UP } else { sym::PAGE_DOWN }, 0);
                } else {
                    p.term.scroll_view(if a == PageUp { n } else { -n });
                }
            }
            FontBigger | FontSmaller | FontReset => {
                self.zoom_pt = match a {
                    FontBigger => (self.zoom_pt + 1.0).min(72.0),
                    FontSmaller => (self.zoom_pt - 1.0).max(-60.0),
                    _ => 0.0,
                };
                self.update_font();
            }
            Fullscreen => self.requests.push(Request::Fullscreen),
            NewWindow => {
                let dir = self.current_dir();
                if let Ok(exe) = std::env::current_exe() {
                    let mut c = std::process::Command::new(exe);
                    c.arg("--config").arg(&self.cfg_path);
                    dir.map(|d| c.arg("--working-directory").arg(d));
                    spawn_detached(c);
                }
            }
            ShowUrls => self.show_urls(),
            PromptPrev => self.jump_prompt(false),
            PromptNext => self.jump_prompt(true),
            Reload => self.reload(),
            SendPrefix => {
                if let Some(k) = self.cfg.prefix {
                    let text = match char::from_u32(k.sym) {
                        Some(c) if k.mods & CTRL != 0 => ((c as u8 & 0x1f) as char).to_string(),
                        Some(c) => c.to_string(),
                        Option::None => String::new(),
                    };
                    let out = keys::encode(&self.active().term, k.sym, &text, k.sym, k.mods);
                    self.type_bytes(&out);
                }
            }
        }
    }

    fn reload(&mut self) {
        let cfg = Config::load(&self.cfg_path);
        let font = (&cfg.font, &cfg.fallback_font) != (&self.cfg.font, &self.cfg.fallback_font);
        self.cfg = cfg;
        if font {
            match Fonts::new(&self.cfg.font, &self.cfg.fallback_font, self.scale, self.zoom_pt) {
                Ok(f) => self.fonts = f,
                Err(e) => eprintln!("gloomyterm: {e}"),
            }
        }
        for p in &mut self.panes {
            p.term.set_palette(self.cfg.pal.clone());
            p.term.set_scrollback(self.cfg.scrollback);
        }
        self.message = Some("reloaded".into());
        self.bar_cells.clear();
        self.relayout();
    }

    // ---- mouse ----

    /// Pane under the pointer and the position inside its grid (clamped).
    fn cell_at(&self, id: PaneId) -> Option<(usize, usize)> {
        let r = self.rect_of(id)?;
        let (cols, rows) = self.grid_size(r);
        let (cw, ch) = self.cell();
        let c = ((self.mouse.0 - r.x) / cw).clamp(0, cols as i32 - 1);
        let l = ((self.mouse.1 - r.y) / ch).clamp(0, rows as i32 - 1);
        Some((l as usize, c as usize))
    }
    fn pane_under(&self) -> Option<PaneId> {
        self.visible.iter().find(|v| v.1.contains(self.mouse.0, self.mouse.1)).map(|v| v.0)
    }
    /// Orientation of the border under the pointer.
    pub fn border_under(&self) -> Option<bool> {
        self.borders.iter().find(|b| b.rect.contains(self.mouse.0, self.mouse.1)).map(|b| b.row)
    }
    pub fn over_bar(&self) -> bool {
        !self.content.contains(self.content.x, self.mouse.1)
    }

    pub fn button(&mut self, button: u32, pressed: bool, mods: u8) {
        let b = match button {
            0x110 => 0u8,
            0x111 => 2,
            0x112 => 1,
            _ => return,
        };
        if self.tabs.is_empty() {
            return;
        }
        if !pressed {
            self.autoscroll = None;
            match std::mem::replace(&mut self.drag, Drag::None) {
                Drag::App { pane, button } if button == b => {
                    if let (Some((row, col)), Some(p)) = (self.cell_at(pane), self.pane(pane)) {
                        let out = keys::mouse(&p.term, b, mods, col, row, false);
                        p.write(&out);
                    }
                }
                Drag::Select { pane, moved, .. } if b == 0 => {
                    let both = self.cfg.copy_on_select;
                    if let Some(p) = self.pane(pane).filter(|_| moved) {
                        let text = p.term.sel_text();
                        self.set_clipboard(text, both);
                    }
                }
                Drag::Border(_) if b == 0 => {}
                other => self.drag = other,
            }
            return;
        }
        if self.over_bar() {
            let col = (self.mouse.0 / self.cell().0) as usize;
            if let Some(i) = self.bar_tabs.iter().position(|t| col >= t.0 && col < t.1) {
                self.select_tab(i);
            }
            return;
        }
        if let Some(bd) = self.borders.iter().find(|bd| bd.rect.contains(self.mouse.0, self.mouse.1)) {
            if b == 0 {
                self.drag = Drag::Border(bd.clone());
            }
            return;
        }
        let Some(id) = self.pane_under() else { return };
        if id != self.active_id() {
            self.set_active(id);
        }
        let Some((row, col)) = self.cell_at(id) else { return };
        let Some(p) = self.panes.iter_mut().find(|p| p.id == id) else { return };
        let pos = (p.term.view_line(row), col);
        if p.term.is(mode::MOUSE) && mods & SHIFT == 0 && p.copy.is_none() {
            let out = keys::mouse(&p.term, b, mods, col, row, true);
            p.write(&out);
            self.drag = Drag::App { pane: id, button: b };
            return;
        }
        match b {
            0 if mods & CTRL != 0 => {
                if let Some(u) = p.term.url_at(pos.0, pos.1) {
                    self.open_url(&u);
                }
            }
            0 => {
                let again = self.clicks.0.elapsed() < Duration::from_millis(350) && self.clicks.1 == pos;
                let n = if again { self.clicks.2 % 3 + 1 } else { 1 };
                self.clicks = (Instant::now(), pos, n);
                let origin = match n {
                    2 => p.term.word_at(pos.0, pos.1),
                    3 => Sel { a: pos, b: pos, kind: SelKind::Line },
                    _ => Sel { a: pos, b: pos, kind: if mods & ALT != 0 { SelKind::Block } else { SelKind::Char } },
                };
                p.term.set_sel((n > 1).then_some(origin));
                self.drag = Drag::Select { pane: id, origin, moved: n > 1 };
                self.redraw();
            }
            1 => self.requests.push(Request::Paste(id, true)),
            _ => {}
        }
    }

    fn hovered_link(&self) -> Option<String> {
        let id = self.pane_under()?;
        let (row, col) = self.cell_at(id)?;
        let p = self.panes.iter().find(|p| p.id == id).filter(|p| p.term.has_links())?;
        p.term.hyperlink_at(p.term.view_line(row), col).map(String::from)
    }

    pub fn pointer_left(&mut self) {
        self.mouse = (-1, -1);
        if self.hover.is_some() {
            self.redraw();
        }
    }

    pub fn motion(&mut self, mods: u8) {
        if self.hovered_link() != self.hover {
            self.redraw();
        }
        match &self.drag {
            Drag::Border(b) => {
                let b = b.clone();
                let (cw, ch) = self.cell();
                let (pos, min) = if b.row { (self.mouse.0, MIN_CELLS * cw) } else { (self.mouse.1, ch) };
                self.tabs[self.tab].root.move_border(&b, pos - BORDER / 2, min);
                self.relayout();
            }
            Drag::Select { pane, .. } => {
                let r = self.rect_of(*pane).unwrap_or_default();
                let outside = self.mouse.1 < r.y || self.mouse.1 >= r.y + r.h;
                self.autoscroll = outside.then(|| Instant::now() + Duration::from_millis(40));
                self.drag_select();
            }
            Drag::App { pane, button } => {
                let (id, b) = (*pane, *button);
                self.report_motion(id, b, mode::M_DRAG | mode::M_MOTION, mods);
            }
            Drag::None => {
                if let Some(id) = self.pane_under() {
                    self.report_motion(id, 3, mode::M_MOTION, mods);
                }
            }
        }
    }

    fn report_motion(&mut self, id: PaneId, b: u8, modes: u32, mods: u8) {
        let Some((row, col)) = self.cell_at(id) else { return };
        if self.hover_cell == Some((id, row, col)) {
            return;
        }
        self.hover_cell = Some((id, row, col));
        if let Some(p) = self.pane(id).filter(|p| p.term.is(modes) && p.copy.is_none()) {
            let out = keys::mouse(&p.term, b + 32, mods, col, row, true);
            p.write(&out);
        }
    }

    fn drag_select(&mut self) {
        let Drag::Select { pane, origin, moved } = &self.drag else { return };
        let (id, origin, moved) = (*pane, *origin, *moved);
        let Some((row, col)) = self.cell_at(id) else { return };
        let Some(p) = self.panes.iter_mut().find(|p| p.id == id) else { return };
        let pos = (p.term.view_line(row), col);
        if !moved && pos == origin.a {
            return;
        }
        let mut sel = Sel { b: pos, ..origin };
        if origin.a != origin.b {
            // Extending a double click selection keeps whole words.
            let w = p.term.word_at(pos.0, pos.1);
            sel = if pos < origin.a { Sel { a: origin.b, b: w.a, ..origin } } else { Sel { a: origin.a, b: w.b.max(origin.b), ..origin } };
        }
        p.term.set_sel(Some(sel));
        self.drag = Drag::Select { pane: id, origin, moved: true };
        self.redraw();
    }

    pub fn autoscroll_tick(&mut self) {
        self.autoscroll = None;
        if let Drag::Select { pane, .. } = self.drag {
            let Some(r) = self.rect_of(pane) else { return };
            let up = if self.mouse.1 < r.y { 1 } else { -1 };
            if let Some(p) = self.pane(pane) {
                p.term.scroll_view(up);
            }
            self.drag_select();
            self.autoscroll = Some(Instant::now() + Duration::from_millis(40));
        }
    }

    /// `up` is in wheel clicks (120 units = 1.0) or, for touchpads, in buffer pixels.
    pub fn wheel(&mut self, up: f64, pixels: bool, mods: u8) {
        if self.tabs.is_empty() {
            return;
        }
        let lines = if pixels { up / self.cell().1 as f64 } else { up * self.cfg.wheel_lines as f64 };
        if self.wheel * lines < 0.0 {
            self.wheel = 0.0;
        }
        self.wheel += lines;
        let n = self.wheel.trunc();
        self.wheel -= n;
        let n = n as isize;
        if n == 0 {
            return;
        }
        if self.over_bar() {
            return self.run(if n > 0 { Action::PrevTab } else { Action::NextTab });
        }
        let Some(id) = self.pane_under() else { return };
        let Some((row, col)) = self.cell_at(id) else { return };
        let per_click = self.cfg.wheel_lines.max(1);
        let Some(p) = self.panes.iter_mut().find(|p| p.id == id) else { return };
        if let Some(c) = &mut p.copy {
            p.term.scroll_view(n);
            c.line = c.line.clamp(p.term.view_line(0), p.term.view_line(p.term.rows - 1));
            c.sync(&mut p.term);
            p.term.touch_all();
        } else if p.term.is(mode::MOUSE) && mods & SHIFT == 0 {
            let one = keys::mouse(&p.term, if n > 0 { 64 } else { 65 }, mods, col, row, true);
            p.write(&one.repeat(n.unsigned_abs().div_ceil(per_click)));
        } else if p.term.alt_screen() {
            if p.term.is(mode::ALT_SCROLL) {
                let one = keys::encode(&p.term, if n > 0 { sym::UP } else { sym::DOWN }, "", 0, 0);
                p.write(&one.repeat(n.unsigned_abs()));
            }
        } else {
            p.term.scroll_view(n);
        }
        self.redraw();
    }

    // ---- drawing ----

    fn build_bar(&mut self) -> Vec<Cell> {
        let cols = (self.size.0 / self.cell().0).max(1) as usize;
        let mut cells = Vec::with_capacity(cols);
        let (fg, bg, accent) = (RGB | self.cfg.bar_fg, RGB | self.cfg.bar_bg, RGB | self.cfg.accent);
        let put = |cells: &mut Vec<Cell>, s: &str, fg: u32| {
            for c in s.chars() {
                match unicode_width::UnicodeWidthChar::width(c) {
                    Some(1) => cells.push(Cell { ch: c as u32, fg, bg, link: 0 }),
                    Some(2) => {
                        cells.push(Cell { ch: c as u32 | WIDE, fg, bg, link: 0 });
                        cells.push(Cell { ch: SPACER, fg, bg, link: 0 });
                    }
                    _ => {}
                }
            }
        };
        self.bar_tabs.clear();
        let prompt = match &self.prompt {
            Some(Prompt::Rename(s)) => Some((" rename: ", s)),
            Some(Prompt::Search(s, true)) => Some((" /", s)),
            Some(Prompt::Search(s, false)) => Some((" ?", s)),
            None => None,
        };
        if let Some((label, s)) = prompt {
            put(&mut cells, label, accent | BOLD);
            put(&mut cells, s, fg);
            put(&mut cells, &self.preedit, fg | REVERSE);
            put(&mut cells, "█", accent);
        } else {
            for (i, t) in self.tabs.iter().enumerate() {
                let start = cells.len();
                let name = t.name.as_deref().unwrap_or(&t.command);
                let flags = match (t.zoom, t.bell) {
                    (true, _) => " Z",
                    (_, true) => " !",
                    _ => "",
                };
                let label = format!(" {}:{}{flags} ", i + 1, name.chars().take(24).collect::<String>());
                put(&mut cells, &label, if i == self.tab { accent | BOLD } else if t.bell { accent } else { fg | DIM });
                self.bar_tabs.push((start, cells.len()));
            }
        }
        let mut right = String::new();
        if let Some(m) = &self.message {
            right += &format!(" {m} ");
        }
        if let Some(p) = self.tabs.get(self.tab).and_then(|t| self.panes.iter().find(|p| p.id == t.active)) {
            if p.term.view > 0 || p.copy.is_some() {
                right += &format!(" {}[{}/{}] ", if p.copy.is_some() { "COPY " } else { "" }, p.term.view, p.term.screen_line() - p.term.first_line());
            }
        }
        if self.urls.is_some() {
            right += " URL  Shift:copy ";
        }
        if let Some(u) = &self.hover {
            let max = cols / 2;
            right += &format!(" {}{} ", u.chars().take(max.saturating_sub(18)).collect::<String>(), if u.chars().count() > max.saturating_sub(18) { "…" } else { "" });
        }
        if self.prefix {
            right += " PREFIX ";
        }
        let mark = right.chars().count();
        right += &clock_text();
        let mut tail = Vec::new();
        put(&mut tail, &right, fg);
        tail.iter_mut().take(mark).for_each(|c| c.fg = accent | BOLD);
        // Tabs keep at least half of the bar.
        tail.truncate(cols / 2);
        let blank = Cell { ch: 0, fg, bg, link: 0 };
        cells.truncate(cols - tail.len());
        if let Some(c) = cells.last_mut().filter(|c| c.ch & WIDE != 0) {
            *c = blank;
        }
        cells.resize(cols - tail.len(), blank);
        cells.extend(tail);
        cells
    }

    /// Advance the frame clock: later changes are newer than what was just drawn.
    pub fn end_frame(&mut self) {
        self.clock += 1;
        for p in &mut self.panes {
            p.term.clock = self.clock;
        }
        self.dirty = false;
        self.render_at = None;
        self.batch_start = None;
        self.unseen = 0;
        self.last_frame = Instant::now();
    }

    /// Position of the text cursor in buffer pixels, for input method popups.
    pub fn cursor_rect(&self) -> Rect {
        let (cw, ch) = self.cell();
        let Some(t) = self.tabs.get(self.tab) else { return Rect::default() };
        if self.prompt.is_some() {
            let x = self.bar_cells.iter().rposition(|c| c.ch == '█' as u32).unwrap_or(0) as i32;
            let y = if self.cfg.bar == BarPos::Bottom { self.content.h } else { 0 };
            return Rect { x: x * cw, y, w: cw, h: ch };
        }
        let r = self.rect_of(t.active).unwrap_or_default();
        let (row, col) = self.panes.iter().find(|p| p.id == t.active).map_or((0, 0), |p| p.term.cursor());
        Rect { x: r.x + col as i32 * cw, y: r.y + row as i32 * ch, w: cw, h: ch }
    }

    /// Bring a buffer last drawn at `age` up to date. Returns the changed areas and the
    /// clock value to remember for the buffer.
    pub fn draw(&mut self, cv: &mut Canvas, age: u64) -> (Vec<Rect>, u64) {
        let mut damage = Vec::new();
        let (cw, ch) = self.cell();
        self.hover = self.hovered_link();
        let bar = self.build_bar();
        if bar != self.bar_cells {
            self.bar_cells = bar;
            self.bar_stamp = self.clock;
        }
        let full = self.layout_stamp > age;
        let active = self.tabs.get(self.tab).map(|t| t.active);
        let base = premul(self.cfg.pal.bg, self.cfg.alpha);
        if full {
            cv.fill(Rect { x: 0, y: 0, w: cv.w, h: cv.h }, base);
            damage.push(Rect { x: 0, y: 0, w: cv.w, h: cv.h });
        }
        if self.cfg.bar != BarPos::None && (full || self.bar_stamp > age) {
            let y = if self.cfg.bar == BarPos::Top { 0 } else { self.content.h };
            let clip = Rect { x: 0, y, w: cv.w, h: ch };
            cv.fill(clip, premul(self.cfg.bar_bg, 255));
            let cx = RowCtx {
                pal: &self.cfg.pal,
                ucolors: &[0],
                graphemes: &|_| "",
                images: &Default::default(),
                alpha: 255,
                reverse: false,
                accent: self.cfg.accent,
            };
            let hl = vec![Hl::None; self.bar_cells.len()];
            cv.row(&mut self.fonts, &cx, clip, &self.bar_cells, &hl, &mut self.scratch);
            damage.push(clip);
        }

        let (mut cells, mut hl, mut hits) = (Vec::new(), Vec::new(), Vec::new());
        for &(id, r) in &self.visible {
            let Some(p) = self.panes.iter_mut().find(|p| p.id == id) else { continue };
            let is_active = Some(id) == active;
            let focused = is_active && self.focused;
            let preedit = if is_active && self.prompt.is_none() { self.preedit.as_str() } else { "" };

            // Cursor: 0 hidden, 1 block, 2 underline, 3 beam, 4 hollow.
            let cursor = if let Some(c) = &p.copy {
                let row = (c.line - p.term.view_line(0)) as usize;
                Some((row.min(p.term.rows - 1), c.col, 1))
            } else if p.term.is(mode::CURSOR) && p.term.view < p.term.rows {
                let (row, col) = p.term.cursor();
                let shape = match p.term.cursor_shape {
                    _ if !focused => 4,
                    3 | 4 => 2,
                    5 | 6 => 3,
                    _ => 1,
                };
                (row + p.term.view < p.term.rows).then_some((row + p.term.view, col, shape))
            } else {
                None
            };
            let scrolled = std::mem::take(&mut p.term.scrolled);
            if scrolled && (p.copy.is_some() || self.urls.as_ref().is_some_and(|m| m.pane == id)) {
                p.term.touch_all();
            }
            if scrolled || cursor != p.drawn_cursor {
                // After a scroll the old position is already taken care of.
                for c in [cursor, p.drawn_cursor.filter(|_| !scrolled)].into_iter().flatten() {
                    p.term.stamp_view_row(c.0);
                }
                p.drawn_cursor = cursor;
            }
            p.term.drawn_row = cursor.and_then(|c| c.0.checked_sub(p.term.view));

            let reverse = p.term.is(mode::REVERSE);
            let (cols, rows) = (p.term.cols, p.term.rows);
            if p.term.dirty_all > age || full {
                // Leftover pixels that do not fit a whole cell.
                let bg = if reverse { premul(p.term.pal.fg, 255) } else { premul(p.term.pal.bg, self.cfg.alpha) };
                let (gw, gh) = (cols as i32 * cw, rows as i32 * ch);
                let right = Rect { x: r.x + gw, w: r.w - gw, ..r };
                let below = Rect { y: r.y + gh, h: r.h - gh, ..r };
                for e in [right, below].into_iter().filter(|e| e.w > 0 && e.h > 0) {
                    cv.fill(e, bg);
                    damage.push(e);
                }
            }
            // Rows that only moved are copied within the buffer. They keep their order, so
            // going down for upward moves and up for downward ones never overwrites a source.
            let src = if full { vec![None; rows] } else { p.term.row_sources(age) };
            let from = |row: usize| src[row].filter(|_| p.term.row_stamp(row) <= age);
            let area = |row: usize, n: usize| Rect { x: r.x, y: r.y + row as i32 * ch, w: r.w.min(cols as i32 * cw), h: n as i32 * ch };
            let mut moves: Vec<(usize, usize, usize)> = Vec::new();
            for row in 0..rows {
                let Some(s) = from(row).filter(|s| *s != row) else { continue };
                match moves.last_mut() {
                    Some((s0, d0, n)) if (*s0 + *n, *d0 + *n) == (s, row) => *n += 1,
                    _ => moves.push((s, row, 1)),
                }
            }
            let (up, down): (Vec<_>, Vec<_>) = moves.into_iter().partition(|m| m.0 > m.1);
            for (s, d, n) in up.into_iter().chain(down.into_iter().rev()) {
                cv.shift(area(s, n), area(d, n).y);
                damage.push(area(d, n));
            }
            for row in 0..rows {
                if from(row).is_some() {
                    continue;
                }
                let line = p.term.view_line(row);
                p.term.line_cells(line, &mut cells);
                hl.clear();
                hl.resize(cols, Hl::None);
                if p.copy.is_some() {
                    copy::find(&p.term, &cells, &self.search.0, &mut hits);
                    hits.iter().for_each(|h| hl[h.0..h.1].fill(Hl::Match));
                }
                if let Some(s) = p.term.sel {
                    (0..cols).filter(|c| s.contains(line, *c)).for_each(|c| hl[c] = Hl::Select);
                }
                if let Some(m) = self.urls.as_ref().filter(|m| m.pane == id) {
                    for (label, _, col, _) in m.items.iter().filter(|i| i.1 == line && i.0.starts_with(&m.typed)) {
                        let col = (*col).min(cols - label.len());
                        for (k, b) in label.bytes().enumerate() {
                            cells[col + k] = Cell { ch: b.to_ascii_uppercase() as u32, fg: BOLD, ..Default::default() };
                            hl[col + k] = Hl::Match;
                        }
                        // Do not leave half of a double width character behind.
                        if let Some(c) = cells.get_mut(col + label.len()).filter(|c| c.ch & SPACER != 0) {
                            *c = Cell::default();
                        }
                    }
                }
                let mut bar_cursor = None;
                if let Some((crow, ccol, shape)) = cursor.filter(|c| c.0 == row) {
                    debug_assert_eq!(crow, row);
                    let mut ccol = ccol.min(cols - 1);
                    if cells[ccol].ch & SPACER != 0 && ccol > 0 {
                        ccol -= 1;
                    }
                    let wide = cells[ccol].ch & WIDE != 0;
                    if !preedit.is_empty() {
                        overlay(&mut cells, &mut hl, ccol, preedit);
                    } else if shape == 1 {
                        hl[ccol] = Hl::Cursor;
                        if wide {
                            hl[ccol + 1] = Hl::Cursor;
                        }
                    } else {
                        bar_cursor = Some((ccol, shape, if wide { 2 } else { 1 }));
                    }
                }
                let clip = Rect { x: r.x, y: r.y + row as i32 * ch, w: r.w.min(cols as i32 * cw), h: ch.min(r.h) };
                let term = &p.term;
                let cx = RowCtx {
                    pal: &term.pal,
                    ucolors: &term.ucolors,
                    graphemes: &|c| term.grapheme(c),
                    images: &term.images,
                    alpha: self.cfg.alpha,
                    reverse,
                    accent: self.cfg.accent,
                };
                cv.row(&mut self.fonts, &cx, clip, &cells, &hl, &mut self.scratch);
                if let Some((col, shape, w)) = bar_cursor {
                    let c = premul(term.pal.cursor.unwrap_or(if reverse { term.pal.bg } else { term.pal.fg }), 255);
                    let t = self.fonts.line as i32;
                    let b = Rect { x: r.x + col as i32 * cw, y: clip.y, w: cw * w, h: ch };
                    match shape {
                        2 => cv.fill(Rect { y: b.y + b.h - 2 * t, h: 2 * t, ..b }, c),
                        3 => cv.fill(Rect { w: (2 * t).min(cw / 3).max(1), ..b }, c),
                        _ => cv.outline(b, t, c),
                    }
                }
                damage.push(clip);
            }
        }

        if full {
            let near = active.and_then(|a| self.rect_of(a)).map(|r| {
                let g = BORDER / 2 + 1;
                Rect { x: r.x - g, y: r.y - g, w: r.w + 2 * g, h: r.h + 2 * g }
            });
            for pass in 0..2 {
                for b in &self.borders {
                    // Extend the line so that crossing borders meet.
                    let (h, r) = (BORDER / 2, b.rect);
                    let mut l = if b.row {
                        Rect { x: r.x + h, w: 1, y: (r.y - h).max(self.content.y), h: r.h + 2 * h + 1 }
                    } else {
                        Rect { y: r.y + h, h: 1, x: r.x - h, w: r.w + 2 * h + 1 }
                    };
                    let bottom = self.content.y + self.content.h;
                    l.h = l.h.min(bottom - l.y);
                    if pass == 0 {
                        cv.fill(l, premul(self.cfg.border, 255));
                    } else if let Some(n) = near {
                        let (x, y) = (l.x.max(n.x), l.y.max(n.y));
                        let (w, h) = ((l.x + l.w).min(n.x + n.w) - x, (l.y + l.h).min(n.y + n.h) - y);
                        cv.fill(Rect { x, y, w, h }, premul(self.cfg.border_active, 255));
                    }
                }
            }
        }
        (damage, self.clock)
    }
}

/// Programs choose the target of a hyperlink, so only open harmless kinds.
fn may_open(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    if let Some(rest) = l.strip_prefix("file://") {
        let host = rest.split('/').next().unwrap_or("");
        let mut b = [0u8; 256];
        unsafe { libc::gethostname(b.as_mut_ptr().cast(), 255) };
        let me = String::from_utf8_lossy(b.split(|c| *c == 0).next().unwrap_or(&[])).to_ascii_lowercase();
        if percent_decode(&l).trim_end().ends_with(".desktop") {
            return false; // these start programs
        }
        return host.is_empty() || host == "localhost" || host == me;
    }
    ["https://", "http://", "ftp://", "mailto:"].iter().any(|s| l.starts_with(s))
}

fn shell_quote(s: &str) -> String {
    if s.chars().any(char::is_control) {
        let esc = |c: char| match c {
            '\'' | '\\' => format!("\\{c}"),
            c if c.is_ascii_control() => format!("\\x{:02x}", c as u32),
            c if c.is_control() => format!("\\u{:04x}", c as u32),
            c => c.into(),
        };
        return format!("$'{}'", s.chars().map(esc).collect::<String>());
    }
    if !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "/._-+,:@%=".contains(c)) {
        return s.into();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn has(n: &Node, id: PaneId) -> bool {
    let mut v = Vec::new();
    n.leaves(&mut v);
    v.contains(&id)
}

/// Show input method text at the cursor, shifted left if it would not fit.
fn overlay(cells: &mut [Cell], hl: &mut [Hl], col: usize, text: &str) {
    let mut new = Vec::new();
    let ul = 1 << UL_SHIFT;
    for c in text.chars() {
        match unicode_width::UnicodeWidthChar::width(c) {
            Some(1) => new.push(Cell { ch: c as u32 | ul, ..Default::default() }),
            Some(2) => {
                new.push(Cell { ch: c as u32 | WIDE | ul, ..Default::default() });
                new.push(Cell { ch: SPACER | ul, ..Default::default() });
            }
            _ => {}
        }
    }
    let cols = cells.len();
    let mut skip = new.len().saturating_sub(cols);
    if skip > 0 && new[skip].ch & SPACER != 0 {
        skip += 1;
    }
    let new = &new[skip..];
    let at = col.min(cols - new.len());
    if at > 0 && cells[at].ch & SPACER != 0 {
        cells[at - 1].ch = 0;
    }
    cells[at..at + new.len()].copy_from_slice(new);
    hl[at..at + new.len()].fill(Hl::None);
    if let Some(c) = cells.get_mut(at + new.len()).filter(|c| c.ch & SPACER != 0) {
        c.ch = 0;
    }
}

fn clock_text() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(" {:02}/{:02} {:02}:{:02} ", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
    }
}

fn spawn_detached(mut c: std::process::Command) {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    // Finished children are collected by pty::reap().
    let r = c.process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    if let Err(e) = r {
        eprintln!("gloomyterm: {:?}: {e}", c.get_program());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_and_schemes() {
        assert_eq!(shell_quote("/a/日本.txt"), "/a/日本.txt");
        assert_eq!(shell_quote("/a b/it's $x"), r"'/a b/it'\''s $x'");
        assert_eq!(shell_quote("a\nb'c"), r"$'a\x0ab\'c'");
        assert!(may_open("https://a") && may_open("file:///tmp/x") && may_open("FILE://localhost/x"));
        assert!(!may_open("file://evil.example/x") && !may_open("file:///x/a.%64esktop") && !may_open("javascript:1") && !may_open("ssh://-oProxy"));
    }

    /// Updating an old buffer must give the same pixels as drawing everything again.
    #[test]
    fn incremental_drawing_matches_full() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 8) as usize % n
        };
        let mut a = App::new("/nonexistent".into(), None, vec!["sleep".into(), "1000".into()]).unwrap();
        a.cfg.bar = BarPos::None;
        a.cfg.shell = vec!["sleep".into(), "1000".into()];
        a.cfg.scrollback = 40;
        let (cw, ch) = a.cell();
        let (w, h) = (cw * 25 + 3, ch * 9 + 5);
        a.set_size(w, h);
        a.split(true);
        let mut bufs = [(vec![0u32; (w * h) as usize], 0), (vec![0u32; (w * h) as usize], 0)];
        for step in 0..6000 {
            for _ in 0..rnd(4) {
                let id = a.panes[rnd(2)].id;
                let s = match rnd(20) {
                    0..=6 => format!("{}\r\n", ["", "ab", "日本語", "\x1b[41mred\x1b[m x", "0123456789abcdef"][rnd(5)]),
                    7..=9 => ["x", "\x1b[4mu\x1b[m", "\r"][rnd(3)].into(),
                    10 => format!("\x1b[{};{}r", 1 + rnd(8), 1 + rnd(9)),
                    11 => "\x1b[r".into(),
                    12 | 13 => format!("\x1b[{}{}", 1 + rnd(4), ["S", "T", "L", "M"][rnd(4)]),
                    14 | 15 => format!("\x1b[{};{}H", 1 + rnd(9), 1 + rnd(12)),
                    16 => "\x1bM".into(),
                    17 => ["\x1b[?1049h", "\x1b[?1049l", "\x1b[?25l", "\x1b[?25h", "\x1b[3J", "\x1b[2J"][rnd(6)].into(),
                    18 => "line\r\n".repeat(rnd(60)),
                    _ => ["\x1b[2 q", "\x1b[4 q", "\x1b[6 q"][rnd(3)].into(),
                };
                a.feed(id, s.as_bytes());
            }
            match rnd(30) {
                0..=5 => {
                    let n = rnd(9) as isize - 4;
                    a.panes[rnd(2)].term.scroll_view(n);
                }
                6 => a.panes[rnd(2)].term.set_view(0),
                7 => {
                    // Input methods are switched off in copy mode.
                    a.set_preedit(String::new());
                    a.enter_copy();
                }
                8 | 9 if a.active().copy.is_some() => a.leave_copy(),
                10..=12 if a.active().copy.is_some() => a.copy_key(b"jkGvHL"[rnd(6)] as u32, 0),
                13 => a.set_focused(rnd(2) == 0),
                14 if a.active().copy.is_none() => a.set_preedit(["", "かな"][rnd(2)].into()),
                15 => {
                    let t = &mut a.panes[rnd(2)].term;
                    let l = t.view_line(0);
                    t.set_sel(Some(t.word_at(l + rnd(5) as u64, 1)).filter(|_| rnd(2) == 0));
                }
                _ => {}
            }
            let b = &mut bufs[(rnd(4) == 0) as usize];
            let (_, clock) = a.draw(&mut Canvas { px: &mut b.0, w, h }, b.1);
            b.1 = clock;
            let mut full = vec![0; (w * h) as usize];
            a.draw(&mut Canvas { px: &mut full, w, h }, 0);
            if let Some(i) = (0..full.len()).find(|i| full[*i] != b.0[*i]) {
                panic!("step {step}: pixel {},{} differs (cell {cw}x{ch})", i as i32 % w, i as i32 / w);
            }
            a.end_frame();
        }
    }
}
