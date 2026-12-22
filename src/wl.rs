//! Wayland connection, protocol events, buffers and the main loop.

use crate::app::{App, Request};
use crate::keys::{ALT, CTRL, SHIFT, SUPER};
use crate::layout::{PaneId, Rect};
use crate::render::Canvas;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::*;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{self as shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
    zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1},
    zwp_primary_selection_offer_v1::{self, ZwpPrimarySelectionOfferV1},
    zwp_primary_selection_source_v1::{self, ZwpPrimarySelectionSourceV1},
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self as ti, ZwpTextInputV3},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{Mode, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};
use xkbcommon::xkb;

struct Buffer {
    wl: wl_buffer::WlBuffer,
    ptr: *mut u32,
    size: (i32, i32),
    busy: bool,
    /// Frame clock of the content.
    age: u64,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.wl.destroy();
        unsafe { libc::munmap(self.ptr.cast(), (self.size.0 * self.size.1 * 4) as usize) };
    }
}

#[derive(Default)]
struct Keyboard {
    dev: Option<wl_keyboard::WlKeyboard>,
    ctx: Option<xkb::Context>,
    keymap: Option<xkb::Keymap>,
    state: Option<xkb::State>,
    compose: Option<Option<xkb::compose::State>>,
    rate: i32,
    delay: i32,
    held: Option<(u32, Instant)>,
}

#[derive(Default)]
struct Pointer {
    dev: Option<wl_pointer::WlPointer>,
    shape_dev: Option<WpCursorShapeDeviceV1>,
    serial: u32,
    shape: Option<shape::Shape>,
    axis: f64,
    axis120: i32,
}

#[derive(Default)]
struct TextInput {
    dev: Option<ZwpTextInputV3>,
    entered: bool,
    enabled: bool,
    rect: Rect,
    preedit: String,
    commit: String,
}

/// An offer and the best text type it has.
type Offer<T> = (T, Option<String>);

const URI_LIST: &str = "text/uri-list";

/// A drag from another program that is over the window.
struct Dragged {
    offer: wl_data_offer::WlDataOffer,
    mime: Option<String>,
    accepted: bool,
}

struct Reading {
    fd: OwnedFd,
    data: Vec<u8>,
    pane: PaneId,
    drop: Option<Dragged>,
}

#[derive(Default)]
struct Selections {
    device: Option<wl_data_device::WlDataDevice>,
    offers: Vec<Offer<wl_data_offer::WlDataOffer>>,
    /// Offers that contain a list of files.
    uri_offers: Vec<wl_data_offer::WlDataOffer>,
    drop: Option<Dragged>,
    current: Option<Offer<wl_data_offer::WlDataOffer>>,
    pdevice: Option<ZwpPrimarySelectionDeviceV1>,
    poffers: Vec<Offer<ZwpPrimarySelectionOfferV1>>,
    pcurrent: Option<Offer<ZwpPrimarySelectionOfferV1>>,
    text: Rc<Vec<u8>>,
    ptext: Rc<Vec<u8>>,
}

struct Wl {
    app: App,
    qh: QueueHandle<Wl>,
    shm: wl_shm::WlShm,
    surface: wl_surface::WlSurface,
    toplevel: XdgToplevel,
    viewport: Option<WpViewport>,
    fractional: bool,
    compositor: wl_compositor::WlCompositor,
    shape_mgr: Option<WpCursorShapeManagerV1>,
    data_mgr: Option<wl_data_device_manager::WlDataDeviceManager>,
    primary_mgr: Option<ZwpPrimarySelectionDeviceManagerV1>,
    kb: Keyboard,
    ptr: Pointer,
    ime: TextInput,
    sel: Selections,
    serial: u32,
    /// Logical size, and the one proposed by the compositor.
    logical: (i32, i32),
    pending: (i32, i32),
    configured: bool,
    fullscreen: bool,
    frame_pending: bool,
    buffers: Vec<Buffer>,
    title: String,
    reading: Vec<Reading>,
    writing: Vec<(OwnedFd, Rc<Vec<u8>>, usize)>,
}

const TEXT_MIMES: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING", "TEXT"];

fn better_mime(old: &mut Option<String>, new: String) {
    let rank = |m: &str| TEXT_MIMES.iter().position(|t| *t == m).unwrap_or(99);
    if rank(&new) < old.as_deref().map_or(99, rank) {
        *old = Some(new);
    }
}

/// A pipe whose read end does not block.
fn pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut p = [0; 2];
    if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    set_nonblock(p[0]);
    unsafe { Some((OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1]))) }
}

fn set_nonblock(fd: RawFd) {
    unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK) };
}

pub fn run(cfg: PathBuf, dir: Option<String>, cmd: Vec<String>) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("cannot connect to a Wayland compositor: {e}"))?;
    let (globals, mut queue) = registry_queue_init::<Wl>(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let need = |n: &str, e: wayland_client::globals::BindError| format!("the compositor lacks {n}: {e}");
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ()).map_err(|e| need("wl_compositor", e))?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).map_err(|e| need("wl_shm", e))?;
    let wm: XdgWmBase = globals.bind(&qh, 1..=6, ()).map_err(|e| need("xdg_wm_base", e))?;
    let app = App::new(cfg, dir, cmd)?;

    let surface = compositor.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&surface, &qh, ());
    let toplevel = xs.get_toplevel(&qh, ());
    toplevel.set_app_id("gloomyterm".into());
    toplevel.set_title("gloomyterm".into());
    toplevel.set_min_size(120, 80);
    if app.cfg.maximized {
        toplevel.set_maximized();
    }
    if let Ok(d) = globals.bind::<ZxdgDecorationManagerV1, _, _>(&qh, 1..=1, ()) {
        d.get_toplevel_decoration(&toplevel, &qh, ()).set_mode(Mode::ServerSide);
    }
    let viewport = globals.bind::<WpViewporter, _, _>(&qh, 1..=1, ()).ok().map(|v| v.get_viewport(&surface, &qh, ()));
    let fractional = viewport.is_some()
        && match globals.bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ()) {
            Ok(m) => {
                m.get_fractional_scale(&surface, &qh, ());
                true
            }
            Err(_) => false,
        };
    let seat = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 5..=8, ()).ok();
    let data_mgr = globals.bind::<wl_data_device_manager::WlDataDeviceManager, _, _>(&qh, 1..=3, ()).ok();
    let primary_mgr = globals.bind::<ZwpPrimarySelectionDeviceManagerV1, _, _>(&qh, 1..=1, ()).ok();
    let ti_mgr = globals.bind::<ZwpTextInputManagerV3, _, _>(&qh, 1..=1, ()).ok();
    let logical = app.cfg.size;
    let mut w = Wl {
        app,
        shm,
        surface,
        toplevel,
        viewport,
        fractional,
        compositor,
        shape_mgr: globals.bind(&qh, 1..=1, ()).ok(),
        kb: Keyboard { rate: 25, delay: 600, ..Default::default() },
        ptr: Pointer::default(),
        ime: TextInput::default(),
        sel: Selections::default(),
        serial: 0,
        logical,
        pending: (0, 0),
        configured: false,
        fullscreen: false,
        frame_pending: false,
        buffers: Vec::new(),
        title: "gloomyterm".into(),
        reading: Vec::new(),
        writing: Vec::new(),
        data_mgr,
        primary_mgr,
        qh: qh.clone(),
    };
    if let Some(seat) = &seat {
        w.sel.device = w.data_mgr.as_ref().map(|m| m.get_data_device(seat, &qh, ()));
        w.sel.pdevice = w.primary_mgr.as_ref().map(|m| m.get_device(seat, &qh, ()));
        w.ime.dev = ti_mgr.as_ref().map(|m| m.get_text_input(seat, &qh, ()));
    }
    w.surface.commit();

    let mut buf = vec![0u8; 32 * 1024];
    let mut fds: Vec<libc::pollfd> = Vec::new();
    loop {
        queue.dispatch_pending(&mut w).map_err(|e| e.to_string())?;
        let deadline = w.tick();
        if w.app.exit {
            return Ok(());
        }
        let mut wl_events = libc::POLLIN;
        match queue.flush() {
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => wl_events |= libc::POLLOUT,
            Err(e) => return Err(format!("lost the connection to the compositor: {e}")),
            Ok(()) => {}
        }
        let Some(guard) = queue.prepare_read() else { continue };

        fds.clear();
        let mut add = |fd: RawFd, events| fds.push(libc::pollfd { fd, events, revents: 0 });
        add(guard.connection_fd().as_raw_fd(), wl_events);
        for p in &w.app.panes {
            // poll() ignores negative descriptors.
            let out = if p.wbuf.is_empty() { 0 } else { libc::POLLOUT };
            add(if p.eof { -1 } else { p.pty.master.as_raw_fd() }, libc::POLLIN | out);
            add(p.pty.pidfd.as_raw_fd(), libc::POLLIN);
        }
        w.reading.iter().for_each(|r| add(r.fd.as_raw_fd(), libc::POLLIN));
        w.writing.iter().for_each(|r| add(r.0.as_raw_fd(), libc::POLLOUT));

        let ts = deadline.map(|d| {
            let d = d.saturating_duration_since(Instant::now());
            libc::timespec { tv_sec: d.as_secs() as _, tv_nsec: d.subsec_nanos() as _ }
        });
        let tsp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const _);
        let n = unsafe { libc::ppoll(fds.as_mut_ptr(), fds.len() as _, tsp, std::ptr::null()) };
        if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error().to_string());
        }
        if n <= 0 {
            continue;
        }
        if fds[0].revents & !libc::POLLOUT != 0 {
            match guard.read() {
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("lost the connection to the compositor: {e}")),
                Ok(_) => {}
            }
        } else {
            drop(guard);
        }

        let ids: Vec<PaneId> = w.app.panes.iter().map(|p| p.id).collect();
        for (i, id) in ids.iter().enumerate() {
            let (io, child) = (fds[1 + 2 * i].revents, fds[2 + 2 * i].revents);
            if io & libc::POLLOUT != 0 {
                w.app.pane(*id).unwrap().flush();
            }
            if io & !libc::POLLOUT != 0 || child != 0 {
                w.read_pane(*id, &mut buf, child != 0);
            }
            if child != 0 {
                w.app.close_pane(*id);
            }
        }
        let base = 1 + 2 * ids.len();
        let (nr, nw) = (w.reading.len(), w.writing.len());
        let ready = |i: usize| fds[base + i].revents != 0;
        for i in (0..nw).rev().filter(|i| ready(nr + i)) {
            if w.send_some(i) {
                w.writing.remove(i);
            }
        }
        for i in (0..nr).rev().filter(|i| ready(*i)) {
            let r = &mut w.reading[i];
            let n = unsafe { libc::read(r.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                r.data.extend_from_slice(&buf[..n as usize]);
            } else if n == 0 || io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock {
                let r = w.reading.remove(i);
                match r.drop {
                    Some(d) => {
                        if d.mime.as_deref() == Some(URI_LIST) {
                            w.app.paste_uris(r.pane, &r.data);
                        } else {
                            w.app.paste(r.pane, &r.data);
                        }
                        if d.offer.version() >= 3 {
                            d.offer.finish();
                        }
                        d.offer.destroy();
                    }
                    None => w.app.paste(r.pane, &r.data),
                }
            }
        }
    }
}

impl Wl {
    /// Read available output; bounded so that a noisy program cannot starve the UI.
    fn read_pane(&mut self, id: PaneId, buf: &mut [u8], drain: bool) {
        for _ in 0..if drain { 256 } else { 8 } {
            let Some(p) = self.app.pane(id) else { return };
            let n = unsafe { libc::read(p.pty.master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                self.app.feed(id, &buf[..n as usize]);
                continue;
            }
            if n == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EIO) {
                p.eof = true;
            }
            return;
        }
    }

    /// Write clipboard data to another client. Returns true when finished.
    fn send_some(&mut self, i: usize) -> bool {
        let (fd, data, pos) = &mut self.writing[i];
        let rest = &data[*pos..];
        let n = unsafe { libc::write(fd.as_raw_fd(), rest.as_ptr().cast(), rest.len()) };
        if n < 0 {
            return io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock;
        }
        *pos += n as usize;
        *pos >= data.len()
    }

    /// Run due timers and render. Returns when to wake up next without events.
    fn tick(&mut self) -> Option<Instant> {
        let now = Instant::now();
        if let Some((code, at)) = self.kb.held {
            if now >= at {
                let period = Duration::from_micros(1_000_000 / self.kb.rate.max(1) as u64);
                if self.press(code) {
                    self.kb.held = Some((code, (at + period).max(now)));
                } else {
                    self.kb.held = None;
                }
            }
        }
        if self.app.names_at.is_some_and(|t| now >= t) {
            self.app.refresh_names();
        }
        if self.app.autoscroll.is_some_and(|t| now >= t) {
            self.app.autoscroll_tick();
        }
        for r in std::mem::take(&mut self.app.requests) {
            self.request(r);
        }
        let mut wake = [self.kb.held.map(|h| h.1), self.app.names_at, self.app.autoscroll].into_iter().flatten().min();
        let mut at = |t: Instant| wake = Some(wake.map_or(t, |w| w.min(t)));

        self.update_ime();
        let title = self.app.window_title();
        if self.configured && title != self.title {
            self.toplevel.set_title(title.clone());
            self.title = title;
        }
        if self.app.cfg.bar != crate::config::BarPos::None {
            let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
            let left = Duration::from_millis(60_000 - ms % 60_000 + 5);
            if left > Duration::from_millis(59_900) {
                self.app.redraw(); // the minute has just changed
            }
            at(now + left);
        }
        if self.app.dirty && self.configured && !self.frame_pending && !self.app.exit {
            let hold = self.app.render_at.max(self.app.sync_until()).filter(|t| *t > now);
            match hold {
                Some(t) => at(t),
                None => self.render(),
            }
        }
        wake
    }

    fn request(&mut self, r: Request) {
        match r {
            Request::SetClipboard(data, false) => {
                if let (Some(m), Some(d)) = (&self.data_mgr, &self.sel.device) {
                    let src = m.create_data_source(&self.qh, ());
                    TEXT_MIMES.iter().for_each(|t| src.offer(t.to_string()));
                    d.set_selection(Some(&src), self.serial);
                    self.sel.text = Rc::new(data);
                }
            }
            Request::SetClipboard(data, true) => {
                if let (Some(m), Some(d)) = (&self.primary_mgr, &self.sel.pdevice) {
                    let src = m.create_source(&self.qh, ());
                    TEXT_MIMES.iter().for_each(|t| src.offer(t.to_string()));
                    d.set_selection(Some(&src), self.serial);
                    self.sel.ptext = Rc::new(data);
                }
            }
            Request::Paste(id, primary) => {
                let Some((r, w)) = pipe() else { return };
                match (primary, &self.sel.current, &self.sel.pcurrent) {
                    (false, Some((o, Some(m))), _) => o.receive(m.clone(), w.as_fd()),
                    (true, _, Some((o, Some(m)))) => o.receive(m.clone(), w.as_fd()),
                    _ => return,
                }
                self.reading.push(Reading { fd: r, data: Vec::new(), pane: id, drop: None });
            }
            Request::Fullscreen if self.fullscreen => self.toplevel.unset_fullscreen(),
            Request::Fullscreen => self.toplevel.set_fullscreen(None),
        }
    }

    // ---- input ----

    fn mods(&self) -> u8 {
        let Some(s) = &self.kb.state else { return 0 };
        let on = |n: &str, b| if s.mod_name_is_active(n, xkb::STATE_MODS_EFFECTIVE) { b } else { 0 };
        on(xkb::MOD_NAME_SHIFT, SHIFT) | on(xkb::MOD_NAME_ALT, ALT) | on(xkb::MOD_NAME_CTRL, CTRL) | on(xkb::MOD_NAME_LOGO, SUPER)
    }

    fn press(&mut self, code: u32) -> bool {
        let mods = self.mods();
        let (Some(state), Some(map)) = (&self.kb.state, &self.kb.keymap) else { return false };
        let kc = xkb::Keycode::new(code + 8);
        let ks = state.key_get_one_sym(kc);
        let mut text = state.key_get_utf8(kc);
        let base = map.key_get_syms_by_level(kc, state.key_get_layout(kc), 0).first().map_or(0, |s| xkb::keysym_to_utf32(*s));
        // Dead keys and Multi_key; the compose table is loaded on first use to save memory.
        if self.kb.compose.is_none() && matches!(ks.raw(), 0xfe50..=0xfe93 | 0xff20) {
            let locale = ["LC_ALL", "LC_CTYPE", "LANG"].iter().find_map(|v| std::env::var_os(v).filter(|v| !v.is_empty()));
            self.kb.compose = Some(self.kb.ctx.as_ref().and_then(|c| {
                let t = xkb::compose::Table::new_from_locale(c, &locale.unwrap_or("C".into()), xkb::compose::COMPILE_NO_FLAGS).ok()?;
                Some(xkb::compose::State::new(&t, xkb::compose::STATE_NO_FLAGS))
            }));
        }
        if let Some(Some(c)) = &mut self.kb.compose {
            c.feed(ks);
            match c.status() {
                xkb::compose::Status::Composing => return false,
                xkb::compose::Status::Cancelled => {
                    c.reset();
                    return false;
                }
                xkb::compose::Status::Composed => {
                    text = c.utf8().unwrap_or_default();
                    c.reset();
                }
                xkb::compose::Status::Nothing => {}
            }
        }
        let repeat = self.app.key(ks.raw(), &text, base, mods);
        repeat && self.kb.keymap.as_ref().is_some_and(|m| m.key_repeats(kc))
    }

    fn update_shape(&mut self) {
        let want = match self.app.border_under() {
            Some(true) => shape::Shape::ColResize,
            Some(false) => shape::Shape::RowResize,
            None if self.app.over_bar() => shape::Shape::Default,
            None => shape::Shape::Text,
        };
        if self.ptr.shape != Some(want) {
            if let Some(d) = &self.ptr.shape_dev {
                d.set_shape(self.ptr.serial, want);
            }
            self.ptr.shape = Some(want);
        }
    }

    fn update_ime(&mut self) {
        let Some(dev) = &self.ime.dev else { return };
        let want = self.ime.entered && !self.app.wants_raw_keys();
        if want != self.ime.enabled {
            self.ime.enabled = want;
            if want {
                dev.enable();
                dev.set_content_type(ti::ContentHint::None, ti::ContentPurpose::Terminal);
                self.ime.rect = Rect::default();
            } else {
                dev.disable();
                self.app.set_preedit(String::new());
            }
            dev.commit();
        }
        let r = self.app.cursor_rect();
        if self.ime.enabled && r != self.ime.rect && r != Rect::default() {
            self.ime.rect = r;
            let l = |v: i32| (v as f64 / self.app.scale).round() as i32;
            dev.set_cursor_rectangle(l(r.x), l(r.y), l(r.w), l(r.h));
            dev.commit();
        }
    }

    // ---- output ----

    fn resize(&mut self) {
        let s = self.app.scale;
        let px = |v: i32| ((v as f64 * s).round() as i32).max(1);
        self.app.set_size(px(self.logical.0), px(self.logical.1));
        if let Some(v) = &self.viewport {
            v.set_destination(self.logical.0, self.logical.1);
        }
        self.set_opaque();
    }

    fn set_opaque(&self) {
        if self.app.cfg.alpha == 255 {
            let r = self.compositor.create_region(&self.qh, ());
            r.add(0, 0, self.logical.0, self.logical.1);
            self.surface.set_opaque_region(Some(&r));
            r.destroy();
        } else {
            self.surface.set_opaque_region(None);
        }
    }

    fn set_scale(&mut self, scale: f64) {
        if scale > 0.0 && scale != self.app.scale {
            self.app.set_scale(scale);
            if self.configured {
                self.resize();
            }
        }
    }

    fn new_buffer(&self, size: (i32, i32)) -> io::Result<Buffer> {
        let len = (size.0 * size.1 * 4) as usize;
        unsafe {
            let fd = libc::memfd_create(c"gloomyterm".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if libc::ftruncate(fd.as_raw_fd(), len as _) != 0 {
                return Err(io::Error::last_os_error());
            }
            // Promising never to shrink lets the compositor skip SIGBUS handling.
            libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL);
            let p = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0);
            if p == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            let pool = self.shm.create_pool(fd.as_fd(), len as i32, &self.qh, ());
            let wl = pool.create_buffer(0, size.0, size.1, size.0 * 4, wl_shm::Format::Argb8888, &self.qh, ());
            pool.destroy();
            Ok(Buffer { wl, ptr: p.cast(), size, busy: false, age: 0 })
        }
    }

    fn render(&mut self) {
        let size = self.app.size;
        self.buffers.retain(|b| b.size == size);
        // Most compositors copy and release immediately, so one buffer is usually enough.
        let mut free: Option<usize> = None;
        for (i, b) in self.buffers.iter().enumerate().filter(|b| !b.1.busy) {
            if free.is_none_or(|f| b.age > self.buffers[f].age) {
                free = Some(i);
            }
        }
        let i = match free {
            Some(i) => i,
            None if self.buffers.len() < 2 => match self.new_buffer(size) {
                Ok(b) => {
                    self.buffers.push(b);
                    self.buffers.len() - 1
                }
                Err(e) => {
                    eprintln!("gloomyterm: cannot allocate a buffer: {e}");
                    self.app.exit = true;
                    return;
                }
            },
            // wl_buffer.release will wake us up.
            None => return,
        };
        let b = &mut self.buffers[i];
        let px = unsafe { std::slice::from_raw_parts_mut(b.ptr, (size.0 * size.1) as usize) };
        let (damage, age) = self.app.draw(&mut Canvas { px, w: size.0, h: size.1 }, b.age);
        b.age = age;
        self.app.end_frame();
        if damage.is_empty() {
            return;
        }
        b.busy = true;
        self.surface.attach(Some(&b.wl), 0, 0);
        for r in damage {
            self.surface.damage_buffer(r.x, r.y, r.w, r.h);
        }
        self.surface.frame(&self.qh, ());
        self.frame_pending = true;
        self.surface.commit();
    }
}

// ---- protocol events ----

macro_rules! dispatch {
    ($t:ty, |$s:ident, $p:pat_param, $e:ident| $body:expr) => {
        impl Dispatch<$t, ()> for Wl {
            fn event($s: &mut Self, $p: &$t, $e: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                $body
            }
        }
    };
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Wl {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(Wl: wl_compositor::WlCompositor);
delegate_noop!(Wl: wl_shm_pool::WlShmPool);
delegate_noop!(Wl: wl_region::WlRegion);
delegate_noop!(Wl: ignore wl_shm::WlShm);
delegate_noop!(Wl: wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(Wl: ZwpPrimarySelectionDeviceManagerV1);
delegate_noop!(Wl: ZwpTextInputManagerV3);
delegate_noop!(Wl: WpViewporter);
delegate_noop!(Wl: WpViewport);
delegate_noop!(Wl: WpFractionalScaleManagerV1);
delegate_noop!(Wl: WpCursorShapeManagerV1);
delegate_noop!(Wl: WpCursorShapeDeviceV1);
delegate_noop!(Wl: ZxdgDecorationManagerV1);
delegate_noop!(Wl: ignore ZxdgToplevelDecorationV1);

dispatch!(XdgWmBase, |_s, wm, e| if let xdg_wm_base::Event::Ping { serial } = e {
    wm.pong(serial)
});

dispatch!(XdgToplevel, |s, _, e| match e {
    xdg_toplevel::Event::Configure { width, height, states } => {
        s.pending = (width, height);
        let full = xdg_toplevel::State::Fullscreen as u32;
        s.fullscreen = states.chunks_exact(4).any(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) == full);
    }
    xdg_toplevel::Event::Close => s.app.exit = true,
    _ => {}
});

dispatch!(XdgSurface, |s, xs, e| if let xdg_surface::Event::Configure { serial } = e {
    xs.ack_configure(serial);
    if s.pending.0 > 0 && s.pending.1 > 0 {
        s.logical = s.pending;
    }
    s.configured = true;
    s.resize();
    s.app.redraw();
});

dispatch!(wl_surface::WlSurface, |s, surface, e| if let wl_surface::Event::PreferredBufferScale { factor } = e {
    if !s.fractional {
        if s.viewport.is_none() {
            surface.set_buffer_scale(factor);
        }
        s.set_scale(factor as f64);
    }
});

dispatch!(WpFractionalScaleV1, |s, _, e| if let wp_fractional_scale_v1::Event::PreferredScale { scale } = e {
    s.set_scale(scale as f64 / 120.0)
});

dispatch!(wl_callback::WlCallback, |s, _, e| if let wl_callback::Event::Done { .. } = e {
    s.frame_pending = false
});

dispatch!(wl_buffer::WlBuffer, |s, b, e| if let wl_buffer::Event::Release = e {
    if let Some(b) = s.buffers.iter_mut().find(|x| x.wl == *b) {
        b.busy = false;
    }
});

impl Dispatch<wl_seat::WlSeat, ()> for Wl {
    fn event(s: &mut Self, seat: &wl_seat::WlSeat, e: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = e else { return };
        if c.contains(wl_seat::Capability::Keyboard) {
            s.kb.dev.get_or_insert_with(|| seat.get_keyboard(qh, ()));
        } else if let Some(k) = s.kb.dev.take() {
            k.release();
            s.kb.held = None;
        }
        if c.contains(wl_seat::Capability::Pointer) {
            if s.ptr.dev.is_none() {
                let p = seat.get_pointer(qh, ());
                s.ptr.shape_dev = s.shape_mgr.as_ref().map(|m| m.get_pointer(&p, qh, ()));
                s.ptr.dev = Some(p);
            }
        } else if let Some(p) = s.ptr.dev.take() {
            s.ptr.shape_dev.take().inspect(|d| d.destroy());
            p.release();
        }
    }
}

dispatch!(wl_keyboard::WlKeyboard, |s, _, e| match e {
    wl_keyboard::Event::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } => {
        let ctx = s.kb.ctx.get_or_insert_with(|| xkb::Context::new(xkb::CONTEXT_NO_FLAGS));
        let map = unsafe {
            xkb::Keymap::new_from_fd(ctx, fd, size as usize, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS)
        };
        if let Ok(Some(m)) = map {
            s.kb.state = Some(xkb::State::new(&m));
            s.kb.keymap = Some(m);
        }
    }
    wl_keyboard::Event::Enter { serial, .. } => {
        s.serial = serial;
        s.app.set_focused(true);
    }
    wl_keyboard::Event::Leave { .. } => {
        s.kb.held = None;
        s.app.set_focused(false);
    }
    wl_keyboard::Event::Key { serial, key, state: WEnum::Value(st), .. } => {
        s.serial = serial;
        if st == wl_keyboard::KeyState::Pressed {
            s.kb.held = None;
            if s.press(key) && s.kb.rate > 0 {
                s.kb.held = Some((key, Instant::now() + Duration::from_millis(s.kb.delay as u64)));
            }
        } else if s.kb.held.is_some_and(|h| h.0 == key) {
            s.kb.held = None;
        }
    }
    wl_keyboard::Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
        if let Some(st) = &mut s.kb.state {
            st.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
        }
    }
    wl_keyboard::Event::RepeatInfo { rate, delay } => (s.kb.rate, s.kb.delay) = (rate, delay),
    _ => {}
});

impl Wl {
    fn pointer_at(&mut self, x: f64, y: f64) {
        let k = self.app.scale;
        self.app.mouse = ((x * k) as i32, (y * k) as i32);
    }
}

dispatch!(wl_pointer::WlPointer, |s, _, e| match e {
    wl_pointer::Event::Enter { serial, surface_x, surface_y, .. } => {
        s.ptr.serial = serial;
        s.ptr.shape = None;
        s.pointer_at(surface_x, surface_y);
        s.update_shape();
    }
    wl_pointer::Event::Leave { .. } => s.app.pointer_left(),
    wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
        s.pointer_at(surface_x, surface_y);
        let m = s.mods();
        s.app.motion(m);
        s.update_shape();
    }
    wl_pointer::Event::Button { serial, button, state: WEnum::Value(st), .. } => {
        s.serial = serial;
        let m = s.mods();
        s.app.button(button, st == wl_pointer::ButtonState::Pressed, m);
    }
    wl_pointer::Event::Axis { axis: WEnum::Value(wl_pointer::Axis::VerticalScroll), value, .. } => s.ptr.axis += value,
    wl_pointer::Event::AxisValue120 { axis: WEnum::Value(wl_pointer::Axis::VerticalScroll), value120 } => s.ptr.axis120 += value120,
    wl_pointer::Event::AxisDiscrete { axis: WEnum::Value(wl_pointer::Axis::VerticalScroll), discrete } => s.ptr.axis120 += discrete * 120,
    wl_pointer::Event::Frame => {
        let (axis, clicks) = (std::mem::take(&mut s.ptr.axis), std::mem::take(&mut s.ptr.axis120));
        let (m, k) = (s.mods(), s.app.scale);
        if clicks != 0 {
            s.app.wheel(-clicks as f64 / 120.0, false, m);
        } else if axis != 0.0 {
            s.app.wheel(-axis * k, true, m);
        }
    }
    _ => {}
});

dispatch!(ZwpTextInputV3, |s, _, e| match e {
    ti::Event::Enter { .. } => s.ime.entered = true,
    ti::Event::Leave { .. } => {
        s.ime.entered = false;
        s.app.set_preedit(String::new());
    }
    ti::Event::PreeditString { text, .. } => s.ime.preedit = text.unwrap_or_default(),
    ti::Event::CommitString { text } => s.ime.commit = text.unwrap_or_default(),
    ti::Event::Done { .. } => {
        let (commit, preedit) = (std::mem::take(&mut s.ime.commit), std::mem::take(&mut s.ime.preedit));
        if s.ime.enabled {
            if !commit.is_empty() {
                s.app.commit_text(&commit);
            }
            s.app.set_preedit(preedit);
        }
    }
    _ => {}
});

impl Dispatch<wl_data_device::WlDataDevice, ()> for Wl {
    fn event(s: &mut Self, _: &wl_data_device::WlDataDevice, e: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_device::Event::DataOffer { id } => s.sel.offers.push((id, None)),
            wl_data_device::Event::Selection { id } => {
                let new = id.and_then(|id| s.sel.offers.iter().position(|o| o.0 == id).map(|i| s.sel.offers.remove(i)));
                s.sel.uri_offers.clear();
                if let Some(old) = std::mem::replace(&mut s.sel.current, new) {
                    old.0.destroy();
                }
            }
            wl_data_device::Event::Enter { serial, x, y, id: Some(id), .. } => {
                let Some(i) = s.sel.offers.iter().position(|o| o.0 == id) else { return };
                let (offer, text) = s.sel.offers.remove(i);
                let uris = s.sel.uri_offers.contains(&offer);
                s.sel.uri_offers.clear();
                let mime = if uris { Some(URI_LIST.to_string()) } else { text };
                offer.accept(serial, mime.clone());
                let mut accepted = mime.is_some();
                if offer.version() >= 3 {
                    use wl_data_device_manager::DndAction as A;
                    let a = if accepted { A::Copy } else { A::None };
                    offer.set_actions(a, a);
                    accepted = false; // until the compositor confirms an action
                }
                s.pointer_at(x, y);
                s.sel.drop = Some(Dragged { offer, mime, accepted });
            }
            wl_data_device::Event::Motion { x, y, .. } => s.pointer_at(x, y),
            wl_data_device::Event::Leave => {
                if let Some(d) = s.sel.drop.take() {
                    d.offer.destroy();
                }
            }
            wl_data_device::Event::Drop => {
                let Some(d) = s.sel.drop.take() else { return };
                match (&d.mime, d.accepted, s.app.drop_target(), pipe()) {
                    (Some(m), true, Some(pane), Some((r, w))) => {
                        d.offer.receive(m.clone(), w.as_fd());
                        s.reading.push(Reading { fd: r, data: Vec::new(), pane, drop: Some(d) });
                    }
                    _ => d.offer.destroy(),
                }
            }
            _ => {}
        }
    }
    event_created_child!(Wl, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

dispatch!(wl_data_offer::WlDataOffer, |s, o, e| match e {
    wl_data_offer::Event::Offer { mime_type } => {
        if mime_type == URI_LIST {
            s.sel.uri_offers.push(o.clone());
        }
        if let Some(x) = s.sel.offers.iter_mut().find(|x| x.0 == *o) {
            better_mime(&mut x.1, mime_type);
        }
    }
    wl_data_offer::Event::Action { dnd_action } => {
        if let Some(d) = s.sel.drop.as_mut().filter(|d| d.offer == *o) {
            d.accepted = dnd_action == WEnum::Value(wl_data_device_manager::DndAction::Copy);
        }
    }
    _ => {}
});

dispatch!(wl_data_source::WlDataSource, |s, src, e| match e {
    wl_data_source::Event::Send { fd, .. } => {
        set_nonblock(fd.as_raw_fd());
        s.writing.push((fd, s.sel.text.clone(), 0));
    }
    wl_data_source::Event::Cancelled => src.destroy(),
    _ => {}
});

impl Dispatch<ZwpPrimarySelectionDeviceV1, ()> for Wl {
    fn event(s: &mut Self, _: &ZwpPrimarySelectionDeviceV1, e: zwp_primary_selection_device_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            zwp_primary_selection_device_v1::Event::DataOffer { offer } => s.sel.poffers.push((offer, None)),
            zwp_primary_selection_device_v1::Event::Selection { id } => {
                let new = id.and_then(|id| s.sel.poffers.iter().position(|o| o.0 == id).map(|i| s.sel.poffers.remove(i)));
                if let Some(old) = std::mem::replace(&mut s.sel.pcurrent, new) {
                    old.0.destroy();
                }
            }
            _ => {}
        }
    }
    event_created_child!(Wl, ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (ZwpPrimarySelectionOfferV1, ()),
    ]);
}

dispatch!(ZwpPrimarySelectionOfferV1, |s, o, e| if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = e {
    if let Some(x) = s.sel.poffers.iter_mut().find(|x| x.0 == *o) {
        better_mime(&mut x.1, mime_type);
    }
});

dispatch!(ZwpPrimarySelectionSourceV1, |s, src, e| match e {
    zwp_primary_selection_source_v1::Event::Send { fd, .. } => {
        set_nonblock(fd.as_raw_fd());
        s.writing.push((fd, s.sel.ptext.clone(), 0));
    }
    zwp_primary_selection_source_v1::Event::Cancelled => src.destroy(),
    _ => {}
});
