//! X11 desktops (Cinnamon, MATE, Xfce, KDE Plasma on X11, …): the desktop's
//! application windows, and one of them streamed on its own (a client-qml
//! application window), as `linux_kwin` does for KDE Plasma on Wayland.
//!
//! ```text
//!   windows(): EWMH on the root window
//!     _NET_CLIENT_LIST ─▶ title, pid, app id, state, parent (WM_TRANSIENT_FOR)
//!     geometry: the client window, with the window manager's frame
//!       (_NET_FRAME_EXTENTS) and without GTK's shadow (_GTK_FRAME_EXTENTS)
//!   X11WindowCapture: "window:<xid of the client window>"
//!     XComposite pixmap of its top-level (frame) window ─▶ XShmGetImage
//!       ─▶ BGRA (the window's rectangle cut from it)
//!     window geometry ─▶ input::set_capture_region_for (pointer mapping)
//! ```
//!
//! The composite pixmap holds the window's own picture, also where other
//! windows cover it; a minimised window has none (it is unmapped), so the
//! agent shows it again before streaming it. Menus and tooltips are windows
//! of their own (override-redirect), not in the stream.
//!
//! The window list and the actions go through one connection of this
//! module; each capture opens its own. Every request runs with `X11_MUTEX`
//! held and an [`XErrorTrap`]: a window gone between two requests answers
//! BadWindow, which must not end the process.

use std::os::raw::{c_int, c_long, c_uchar, c_uint, c_ulong};
use std::ptr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use x11::xlib;
use x11::xshm;

use crate::capture::gpu_buffer::GpuBuffer;
use crate::capture::linux_kwin::{state, KwinWindow};
use crate::capture::linux_x11::{copy_image_rows, image_layout, XErrorTrap};
use crate::capture::{CapturedFrame, ScreenCapture};
use crate::error::MediaError;
use crate::types::{DisplayInfo, PixelFormat, StreamConfig};

/// Whether this is an X11 desktop session (not XWayland under a Wayland
/// compositor, whose X server sees only the X clients).
fn x11_session() -> bool {
    let display = std::env::var("DISPLAY").unwrap_or_default();
    let wayland = std::env::var("WAYLAND_DISPLAY").is_ok_and(|w| !w.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
    !display.is_empty() && !wayland
}

struct Atoms {
    client_list: xlib::Atom,
    active: xlib::Atom,
    name: xlib::Atom,
    pid: xlib::Atom,
    wm_state: xlib::Atom,
    hidden: xlib::Atom,
    max_vert: xlib::Atom,
    max_horz: xlib::Atom,
    fullscreen: xlib::Atom,
    skip_taskbar: xlib::Atom,
    window_type: xlib::Atom,
    type_normal: xlib::Atom,
    type_dialog: xlib::Atom,
    frame_extents: xlib::Atom,
    gtk_frame_extents: xlib::Atom,
    close: xlib::Atom,
    moveresize: xlib::Atom,
    gtk_app_id: xlib::Atom,
    kde_desktop_file: xlib::Atom,
    bamf_desktop_file: xlib::Atom,
    wm_check: xlib::Atom,
}

impl Atoms {
    /// Caller holds `X11_MUTEX`.
    unsafe fn intern(dpy: *mut xlib::Display) -> Self {
        let a = |name: &str| {
            let c = std::ffi::CString::new(name).unwrap();
            xlib::XInternAtom(dpy, c.as_ptr(), xlib::False)
        };
        Self {
            client_list: a("_NET_CLIENT_LIST"),
            active: a("_NET_ACTIVE_WINDOW"),
            name: a("_NET_WM_NAME"),
            pid: a("_NET_WM_PID"),
            wm_state: a("_NET_WM_STATE"),
            hidden: a("_NET_WM_STATE_HIDDEN"),
            max_vert: a("_NET_WM_STATE_MAXIMIZED_VERT"),
            max_horz: a("_NET_WM_STATE_MAXIMIZED_HORZ"),
            fullscreen: a("_NET_WM_STATE_FULLSCREEN"),
            skip_taskbar: a("_NET_WM_STATE_SKIP_TASKBAR"),
            window_type: a("_NET_WM_WINDOW_TYPE"),
            type_normal: a("_NET_WM_WINDOW_TYPE_NORMAL"),
            type_dialog: a("_NET_WM_WINDOW_TYPE_DIALOG"),
            frame_extents: a("_NET_FRAME_EXTENTS"),
            gtk_frame_extents: a("_GTK_FRAME_EXTENTS"),
            close: a("_NET_CLOSE_WINDOW"),
            moveresize: a("_NET_MOVERESIZE_WINDOW"),
            gtk_app_id: a("_GTK_APPLICATION_ID"),
            kde_desktop_file: a("_KDE_NET_WM_DESKTOP_FILE"),
            bamf_desktop_file: a("_BAMF_DESKTOP_FILE"),
            wm_check: a("_NET_SUPPORTING_WM_CHECK"),
        }
    }
}

struct Conn {
    dpy: *mut xlib::Display,
    root: xlib::Window,
    atoms: Atoms,
}

// The display is used with `CONN` locked and `X11_MUTEX` held.
unsafe impl Send for Conn {}

/// The connection, `None` until opened; when it was last tried.
static CONN: Mutex<(Option<Conn>, Option<Instant>)> = Mutex::new((None, None));

/// Runs `f` on the module's connection (opened at first use, if this is an
/// X11 session with an EWMH window manager), with `X11_MUTEX` held.
fn with_conn<T>(f: impl FnOnce(&Conn) -> T) -> Option<T> {
    let mut slot = CONN.lock().ok()?;
    if slot.0.is_none() {
        if slot
            .1
            .is_some_and(|at| at.elapsed() < Duration::from_secs(10))
            || !x11_session()
        {
            return None;
        }
        slot.1 = Some(Instant::now());
        slot.0 = open_conn();
    }
    let conn = slot.0.as_ref()?;
    let _x = crate::X11_MUTEX.lock().ok()?;
    Some(f(conn))
}

fn open_conn() -> Option<Conn> {
    unsafe {
        xlib::XInitThreads();
        let _x = crate::X11_MUTEX.lock().ok()?;
        let dpy = xlib::XOpenDisplay(ptr::null());
        if dpy.is_null() {
            log::debug!("X11 windows: cannot open the display");
            return None;
        }
        let root = xlib::XDefaultRootWindow(dpy);
        let atoms = Atoms::intern(dpy);
        let conn = Conn { dpy, root, atoms };
        let _trap = XErrorTrap::install();
        // An EWMH window manager names itself on the root window.
        if prop_longs(dpy, root, conn.atoms.wm_check)
            .first()
            .copied()
            .unwrap_or(0)
            == 0
        {
            log::debug!("X11 windows: no EWMH window manager");
            xlib::XCloseDisplay(dpy);
            return None;
        }
        log::info!("X11 windows: the window manager's client list is used");
        Some(conn)
    }
}

/// Whether the desktop's windows can be listed and streamed here (an X11
/// session with an EWMH window manager).
pub fn available() -> bool {
    with_conn(|_| ()).is_some()
}

/// A property of 32-bit items (Xlib gives them as longs).
unsafe fn prop_longs(dpy: *mut xlib::Display, w: xlib::Window, atom: xlib::Atom) -> Vec<u64> {
    let (format, n, data) = get_prop(dpy, w, atom);
    if data.is_null() {
        return Vec::new();
    }
    let out = if format == 32 {
        std::slice::from_raw_parts(data as *const c_ulong, n)
            .iter()
            .map(|&v| v as u64)
            .collect()
    } else {
        Vec::new()
    };
    xlib::XFree(data as *mut _);
    out
}

/// A property of bytes (a string).
unsafe fn prop_string(
    dpy: *mut xlib::Display,
    w: xlib::Window,
    atom: xlib::Atom,
) -> Option<String> {
    let (format, n, data) = get_prop(dpy, w, atom);
    if data.is_null() {
        return None;
    }
    let out = (format == 8).then(|| {
        let bytes = std::slice::from_raw_parts(data, n);
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    });
    xlib::XFree(data as *mut _);
    out.filter(|s| !s.is_empty())
}

unsafe fn get_prop(
    dpy: *mut xlib::Display,
    w: xlib::Window,
    atom: xlib::Atom,
) -> (c_int, usize, *mut c_uchar) {
    let mut actual_type: xlib::Atom = 0;
    let mut format: c_int = 0;
    let mut n: c_ulong = 0;
    let mut after: c_ulong = 0;
    let mut data: *mut c_uchar = ptr::null_mut();
    let status = xlib::XGetWindowProperty(
        dpy,
        w,
        atom,
        0,
        4096,
        xlib::False,
        xlib::AnyPropertyType as xlib::Atom,
        &mut actual_type,
        &mut format,
        &mut n,
        &mut after,
        &mut data,
    );
    if status != xlib::Success as c_int || data.is_null() {
        if !data.is_null() {
            xlib::XFree(data as *mut _);
        }
        return (0, 0, ptr::null_mut());
    }
    (format, n as usize, data)
}

/// Four extents (left, right, top, bottom) of a property, zero when unset.
unsafe fn extents(
    dpy: *mut xlib::Display,
    w: xlib::Window,
    atom: xlib::Atom,
) -> (i32, i32, i32, i32) {
    match prop_longs(dpy, w, atom).as_slice() {
        [l, r, t, b, ..] => (*l as i32, *r as i32, *t as i32, *b as i32),
        _ => (0, 0, 0, 0),
    }
}

/// Extents: left, right, top, bottom.
type Extents = (i32, i32, i32, i32);

/// A window's [`KwinWindow::geometry`] (with the window manager's frame)
/// and `client_geometry` (without), from its X window's place and size
/// (`x`, `y`, `width`, `height`), the frame's extents and GTK's shadow
/// around it (client-side decorations draw it inside the X window).
fn geometries(
    x: (i32, i32, u32, u32),
    frame: Extents,
    gtk: Extents,
) -> ((i32, i32, u32, u32), (i32, i32, u32, u32)) {
    let (fl, fr, ft, fb) = frame;
    let (gl, gr, gt, gb) = gtk;
    let client = (
        x.0 + gl,
        x.1 + gt,
        (x.2 as i32 - gl - gr).max(1) as u32,
        (x.3 as i32 - gt - gb).max(1) as u32,
    );
    let geometry = (
        client.0 - fl,
        client.1 - ft,
        (client.2 as i32 + fl + fr) as u32,
        (client.3 as i32 + ft + fb) as u32,
    );
    (geometry, client)
}

/// The rectangle [`geometries`] calls the geometry, within the composite
/// pixmap of the top-level window holding it: the X window lies at
/// `client_at` inside the top-level, whose X border is `border` wide (the
/// pixmap holds the border too) and is `size` large.
fn rect_in_top(
    client_at: (i32, i32),
    border: i32,
    size: (i32, i32),
    frame: Extents,
    gtk: Extents,
) -> (i32, i32, i32, i32) {
    let (fl, fr, ft, fb) = frame;
    let (gl, gr, gt, gb) = gtk;
    (
        client_at.0 + border + gl - fl,
        client_at.1 + border + gt - ft,
        size.0 - gl - gr + fl + fr,
        size.1 - gt - gb + ft + fb,
    )
}

/// The size a window of `size` is streamed at: multiples of 16 (the size
/// of a macroblock), which every encoder and decoder takes as it is.
pub(crate) fn stream_size_of(size: (u32, u32)) -> (u32, u32) {
    ((size.0 & !15).max(64), (size.1 & !15).max(64))
}

/// The `.desktop` file id a window names (`org.gnome.Calculator`), from
/// an id or a path (`/usr/share/applications/firefox.desktop`).
fn desktop_id(s: &str) -> String {
    s.rsplit('/')
        .next()
        .unwrap_or(s)
        .trim_end_matches(".desktop")
        .to_string()
}

/// The window's own place and size (with its X border), relative to the
/// root window, and whether it is mapped.
unsafe fn place(
    dpy: *mut xlib::Display,
    root: xlib::Window,
    w: xlib::Window,
) -> Option<(i32, i32, u32, u32, bool)> {
    let mut attrs: xlib::XWindowAttributes = std::mem::zeroed();
    if xlib::XGetWindowAttributes(dpy, w, &mut attrs) == 0 {
        return None;
    }
    let (mut x, mut y) = (0, 0);
    let mut child: xlib::Window = 0;
    if xlib::XTranslateCoordinates(dpy, w, root, 0, 0, &mut x, &mut y, &mut child) == 0 {
        return None;
    }
    Some((
        x,
        y,
        attrs.width.max(0) as u32,
        attrs.height.max(0) as u32,
        attrs.map_state == xlib::IsViewable,
    ))
}

/// Window `w` as `KwinWindow` describes windows (its handle its XID).
/// Caller holds `X11_MUTEX` and a trap.
unsafe fn describe(c: &Conn, w: xlib::Window, active: xlib::Window) -> Option<KwinWindow> {
    let (dpy, a) = (c.dpy, &c.atoms);
    let (x, y, width, height, _) = place(dpy, c.root, w)?;
    let title = prop_string(dpy, w, a.name).or_else(|| {
        let mut name: *mut std::os::raw::c_char = ptr::null_mut();
        (xlib::XFetchName(dpy, w, &mut name) != 0 && !name.is_null()).then(|| {
            let s = std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned();
            xlib::XFree(name as *mut _);
            s
        })
    });
    let pid = prop_longs(dpy, w, a.pid).first().copied().unwrap_or(0) as u32;
    // The `.desktop` file's id when the window names it; else its class.
    let app_id = prop_string(dpy, w, a.gtk_app_id)
        .or_else(|| prop_string(dpy, w, a.kde_desktop_file))
        .or_else(|| prop_string(dpy, w, a.bamf_desktop_file))
        .map(|s| desktop_id(&s))
        .or_else(|| {
            let mut hint: xlib::XClassHint = std::mem::zeroed();
            if xlib::XGetClassHint(dpy, w, &mut hint) == 0 {
                return None;
            }
            let class = (!hint.res_class.is_null()).then(|| {
                std::ffi::CStr::from_ptr(hint.res_class)
                    .to_string_lossy()
                    .into_owned()
            });
            if !hint.res_class.is_null() {
                xlib::XFree(hint.res_class as *mut _);
            }
            if !hint.res_name.is_null() {
                xlib::XFree(hint.res_name as *mut _);
            }
            class
        })
        .unwrap_or_default();
    let states = prop_longs(dpy, w, a.wm_state);
    let has = |atom: xlib::Atom| states.contains(&(atom as u64));
    let mut flags = 0;
    if has(a.hidden) {
        flags |= state::MINIMIZED;
    }
    if has(a.max_vert) && has(a.max_horz) {
        flags |= state::MAXIMIZED;
    }
    if has(a.fullscreen) {
        flags |= state::FULLSCREEN;
    }
    // Docks, the desktop, splash screens: not an application's window.
    let types = prop_longs(dpy, w, a.window_type);
    let ordinary = types.is_empty()
        || types
            .iter()
            .any(|&t| t == a.type_normal as u64 || t == a.type_dialog as u64);
    if has(a.skip_taskbar) || !ordinary {
        flags |= state::SKIP_TASKBAR;
    }
    if w == active {
        flags |= state::ACTIVE;
    }
    let mut owner: xlib::Window = 0;
    let parent = (xlib::XGetTransientForHint(dpy, w, &mut owner) != 0
        && owner != 0
        && owner != c.root
        && owner != w)
        .then_some(owner as isize);
    let (fl, fr, ft, fb) = extents(dpy, w, a.frame_extents);
    let (gl, gr, gt, gb) = extents(dpy, w, a.gtk_frame_extents);
    let (geometry, client) = geometries((x, y, width, height), (fl, fr, ft, fb), (gl, gr, gt, gb));
    Some(KwinWindow {
        handle: w as isize,
        uuid: String::new(),
        title: title.unwrap_or_default(),
        app_id,
        pid,
        geometry,
        client_geometry: client,
        state: flags,
        parent,
    })
}

/// The desktop's application windows (the window manager's client list),
/// looked at most every 30 ms.
pub fn windows() -> Vec<KwinWindow> {
    static LAST: Mutex<Option<(Instant, Vec<KwinWindow>)>> = Mutex::new(None);
    if let Some((at, list)) = LAST.lock().ok().and_then(|l| l.clone()) {
        if at.elapsed() < Duration::from_millis(30) {
            return list;
        }
    }
    let list = with_conn(|c| unsafe {
        let _trap = XErrorTrap::install();
        let active = prop_longs(c.dpy, c.root, c.atoms.active)
            .first()
            .copied()
            .unwrap_or(0) as xlib::Window;
        prop_longs(c.dpy, c.root, c.atoms.client_list)
            .into_iter()
            .filter_map(|w| {
                // One trap each: a window gone half way is left out.
                let trap = XErrorTrap::install();
                let d = describe(c, w as xlib::Window, active);
                if trap.error().is_some() {
                    None
                } else {
                    d
                }
            })
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    if let Ok(mut l) = LAST.lock() {
        *l = Some((Instant::now(), list.clone()));
    }
    list
}

/// Window `handle`, if it is still listed.
pub fn window(handle: isize) -> Option<KwinWindow> {
    windows().into_iter().find(|w| w.handle == handle)
}

/// Sends an EWMH request about window `w` to the window manager (as a pager
/// does: source indication 2).
unsafe fn request(c: &Conn, w: xlib::Window, message: xlib::Atom, data: [c_long; 5]) {
    let mut ev: xlib::XClientMessageEvent = std::mem::zeroed();
    ev.type_ = xlib::ClientMessage;
    ev.window = w;
    ev.message_type = message;
    ev.format = 32;
    for (i, v) in data.iter().enumerate() {
        ev.data.set_long(i, *v);
    }
    let mut event = xlib::XEvent { client_message: ev };
    xlib::XSendEvent(
        c.dpy,
        c.root,
        xlib::False,
        xlib::SubstructureRedirectMask | xlib::SubstructureNotifyMask,
        &mut event,
    );
    xlib::XFlush(c.dpy);
}

/// Sets (`on`) or clears the [`state`] flags `flags` of window `handle`
/// (active, minimised, maximised, full screen).
pub fn set_state(handle: isize, flags: u32, on: bool) {
    let w = handle as xlib::Window;
    with_conn(|c| unsafe {
        let _trap = XErrorTrap::install();
        let a = &c.atoms;
        if flags & state::MINIMIZED != 0 && on {
            xlib::XIconifyWindow(c.dpy, w, xlib::XDefaultScreen(c.dpy));
            xlib::XFlush(c.dpy);
        }
        // Activating a window also shows it again.
        if (flags & state::ACTIVE != 0 && on) || (flags & state::MINIMIZED != 0 && !on) {
            request(c, w, a.active, [2, 0, 0, 0, 0]);
        }
        let action = if on { 1 } else { 0 };
        if flags & state::MAXIMIZED != 0 {
            request(
                c,
                w,
                a.wm_state,
                [action, a.max_vert as c_long, a.max_horz as c_long, 2, 0],
            );
        }
        if flags & state::FULLSCREEN != 0 {
            request(c, w, a.wm_state, [action, a.fullscreen as c_long, 0, 2, 0]);
        }
    });
}

/// Asks window `handle` to close, as its close button does.
pub fn close(handle: isize) {
    with_conn(|c| unsafe {
        let _trap = XErrorTrap::install();
        request(c, handle as xlib::Window, c.atoms.close, [0, 2, 0, 0, 0]);
    });
}

/// Gives window `handle` the size `width`x`height`, its frame included (as
/// [`KwinWindow::geometry`] measures it), its top-left corner kept.
///
/// A window still maximised (restored just before) is resized once the
/// window manager has restored it, on a thread of its own: its frame may
/// not be the same maximised (KWin draws no borders then).
pub fn resize(handle: isize, width: u32, height: u32) {
    let Some(win) = window(handle) else { return };
    if win.state & state::MAXIMIZED != 0 {
        std::thread::spawn(move || {
            let started = Instant::now();
            while started.elapsed() < Duration::from_millis(600) {
                std::thread::sleep(Duration::from_millis(20));
                match window(handle) {
                    Some(w) if w.state & state::MAXIMIZED == 0 => return resize_now(handle, &w, width, height),
                    Some(_) => {}
                    None => return,
                }
            }
        });
        return;
    }
    resize_now(handle, &win, width, height);
}

fn resize_now(handle: isize, win: &KwinWindow, width: u32, height: u32) {
    // The X window is the client area with GTK's shadow around it.
    let (frame_w, frame_h) = (
        win.geometry.2 as i32 - win.client_geometry.2 as i32,
        win.geometry.3 as i32 - win.client_geometry.3 as i32,
    );
    with_conn(|c| unsafe {
        let _trap = XErrorTrap::install();
        let (gl, gr, gt, gb) = extents(c.dpy, handle as xlib::Window, c.atoms.gtk_frame_extents);
        let w = (width as i32 - frame_w + gl + gr).max(1);
        let h = (height as i32 - frame_h + gt + gb).max(1);
        // Gravity 0 (the window's own), width and height given, from a pager.
        let flags = (1 << 10) | (1 << 11) | (2 << 12);
        request(
            c,
            handle as xlib::Window,
            c.atoms.moveresize,
            [flags, 0, 0, w as c_long, h as c_long],
        );
    });
}

/// The top-level window holding `w` (the window manager's frame, or `w`
/// itself without one). Caller holds `X11_MUTEX` and a trap.
unsafe fn top_level(dpy: *mut xlib::Display, w: xlib::Window) -> Option<xlib::Window> {
    let mut current = w;
    for _ in 0..16 {
        let (mut root, mut parent): (xlib::Window, xlib::Window) = (0, 0);
        let mut children: *mut xlib::Window = ptr::null_mut();
        let mut n: c_uint = 0;
        if xlib::XQueryTree(dpy, current, &mut root, &mut parent, &mut children, &mut n) == 0 {
            return None;
        }
        if !children.is_null() {
            xlib::XFree(children as *mut _);
        }
        if parent == root || parent == 0 {
            return Some(current);
        }
        current = parent;
    }
    None
}

type RedirectFn = unsafe extern "C" fn(*mut xlib::Display, xlib::Window, c_int);
type NamePixmapFn = unsafe extern "C" fn(*mut xlib::Display, xlib::Window) -> xlib::Pixmap;

/// libXcomposite, loaded at run time (no build dependency).
struct Composite {
    _lib: libloading::Library,
    redirect: RedirectFn,
    unredirect: RedirectFn,
    name_pixmap: NamePixmapFn,
}

impl Composite {
    fn load() -> Result<Self, MediaError> {
        let lib = unsafe { libloading::Library::new("libXcomposite.so.1") }
            .map_err(|e| MediaError::CaptureError(format!("libXcomposite: {e}")))?;
        unsafe {
            let redirect = *lib
                .get::<RedirectFn>(b"XCompositeRedirectWindow")
                .map_err(|e| MediaError::CaptureError(e.to_string()))?;
            let unredirect = *lib
                .get::<RedirectFn>(b"XCompositeUnredirectWindow")
                .map_err(|e| MediaError::CaptureError(e.to_string()))?;
            let name_pixmap = *lib
                .get::<NamePixmapFn>(b"XCompositeNameWindowPixmap")
                .map_err(|e| MediaError::CaptureError(e.to_string()))?;
            Ok(Self {
                _lib: lib,
                redirect,
                unredirect,
                name_pixmap,
            })
        }
    }
}

/// `CompositeRedirectAutomatic`: the server still draws the window itself.
const REDIRECT_AUTOMATIC: c_int = 0;

/// A shared memory image of one size and depth.
struct ShmImage {
    /// Boxed: the image keeps its address (`obdata`), so it must not move.
    info: Box<xshm::XShmSegmentInfo>,
    image: *mut xlib::XImage,
    size: usize,
    width: u32,
    height: u32,
    depth: c_int,
}

impl ShmImage {
    /// Caller holds `X11_MUTEX`.
    unsafe fn new(
        dpy: *mut xlib::Display,
        visual: *mut xlib::Visual,
        depth: c_int,
        width: u32,
        height: u32,
    ) -> Option<Self> {
        let mut info: Box<xshm::XShmSegmentInfo> = Box::new(std::mem::zeroed());
        let image = xshm::XShmCreateImage(
            dpy,
            visual,
            depth as u32,
            xlib::ZPixmap,
            ptr::null_mut(),
            &mut *info,
            width,
            height,
        );
        if image.is_null() {
            return None;
        }
        let size = (*image).bytes_per_line.max(0) as usize * (*image).height.max(0) as usize;
        // Owner-only: the window's pixels go through it.
        let shmid = libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600);
        if shmid < 0 {
            xlib::XDestroyImage(image);
            return None;
        }
        let addr = libc::shmat(shmid, ptr::null(), 0);
        if addr == (-1isize) as *mut libc::c_void {
            libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
            xlib::XDestroyImage(image);
            return None;
        }
        info.shmid = shmid;
        info.shmaddr = addr as *mut libc::c_char;
        info.readOnly = xlib::False;
        (*image).data = info.shmaddr;
        let trap = XErrorTrap::install();
        let attached = xshm::XShmAttach(dpy, &mut *info) != 0;
        xlib::XSync(dpy, xlib::False);
        let attached = attached && trap.error().is_none();
        drop(trap);
        libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
        if !attached {
            libc::shmdt(addr);
            (*image).data = ptr::null_mut();
            xlib::XDestroyImage(image);
            return None;
        }
        Some(Self {
            info,
            image,
            size,
            width,
            height,
            depth,
        })
    }

    /// Caller holds `X11_MUTEX`.
    unsafe fn free(&mut self, dpy: *mut xlib::Display) {
        let _trap = XErrorTrap::install();
        xshm::XShmDetach(dpy, &mut *self.info);
        xlib::XSync(dpy, xlib::False);
        (*self.image).data = ptr::null_mut();
        xlib::XDestroyImage(self.image);
        libc::shmdt(self.info.shmaddr as *const libc::c_void);
    }
}

fn atom(dpy: *mut xlib::Display, name: &str) -> xlib::Atom {
    let c = std::ffi::CString::new(name).unwrap();
    let _x = crate::X11_MUTEX.lock().unwrap();
    unsafe { xlib::XInternAtom(dpy, c.as_ptr(), xlib::False) }
}

/// How often the window's place is looked at again for the pointer mapping.
const GEOMETRY_EVERY: Duration = Duration::from_millis(200);

/// The capture of one window (`window:<xid>`) on an X11 desktop.
pub struct X11WindowCapture {
    dpy: *mut xlib::Display,
    composite: Option<Composite>,
    handle: isize,
    display_id: String,
    /// The top-level window redirected, its pixmap and that pixmap's size.
    source: xlib::Window,
    pixmap: xlib::Pixmap,
    pixmap_size: (u32, u32),
    shm: Option<ShmImage>,
    bgra: Vec<u8>,
    /// Where the window was last told to the input mapping, and when looked.
    region: Option<(i32, i32, u32, u32)>,
    region_at: Option<Instant>,
    /// The size of the window's pictures (`stream_size`); a new size
    /// re-initialises the encoder (`CaptureReinit`) with `pending` kept.
    size: Option<(u32, u32)>,
    pending: Option<CapturedFrame>,
    reinit: bool,
    capturing: bool,
    frame_extents: xlib::Atom,
    gtk_frame_extents: xlib::Atom,
}

// The display is this capture's own, used with `X11_MUTEX` held.
unsafe impl Send for X11WindowCapture {}
unsafe impl Sync for X11WindowCapture {}

impl X11WindowCapture {
    pub fn new() -> Result<Self, MediaError> {
        let dpy = unsafe {
            xlib::XInitThreads();
            let _x = crate::X11_MUTEX.lock().unwrap();
            xlib::XOpenDisplay(ptr::null())
        };
        if dpy.is_null() {
            return Err(MediaError::CaptureError(
                "cannot open the X11 display".into(),
            ));
        }
        Ok(Self {
            dpy,
            composite: None,
            handle: 0,
            display_id: String::new(),
            source: 0,
            pixmap: 0,
            pixmap_size: (0, 0),
            shm: None,
            bgra: Vec::new(),
            region: None,
            region_at: None,
            size: None,
            pending: None,
            reinit: false,
            capturing: false,
            frame_extents: atom(dpy, "_NET_FRAME_EXTENTS"),
            gtk_frame_extents: atom(dpy, "_GTK_FRAME_EXTENTS"),
        })
    }

    /// Absolute pointer moves of this stream land on the window where it is.
    fn map_input(&mut self, w: &KwinWindow) {
        if self
            .region_at
            .is_some_and(|at| at.elapsed() < GEOMETRY_EVERY)
        {
            return;
        }
        self.region_at = Some(Instant::now());
        if self.region == Some(w.geometry) || w.geometry.2 == 0 || w.geometry.3 == 0 {
            return;
        }
        self.region = Some(w.geometry);
        let (x, y, width, height) = w.geometry;
        crate::input::set_capture_region_for(
            &self.display_id,
            crate::input::ScreenRegion {
                x,
                y,
                width: width as i32,
                height: height as i32,
            },
        );
    }

    /// Lets go of the redirected window, its pixmap and the image.
    fn release(&mut self) {
        let _x = crate::X11_MUTEX.lock().unwrap();
        unsafe {
            let _trap = XErrorTrap::install();
            if self.pixmap != 0 {
                xlib::XFreePixmap(self.dpy, self.pixmap);
                self.pixmap = 0;
            }
            if let Some(mut shm) = self.shm.take() {
                shm.free(self.dpy);
            }
            if self.source != 0 {
                if let Some(c) = &self.composite {
                    (c.unredirect)(self.dpy, self.source, REDIRECT_AUTOMATIC);
                }
                self.source = 0;
            }
            xlib::XSync(self.dpy, xlib::False);
        }
        self.pixmap_size = (0, 0);
    }

    /// One picture of the window: its rectangle (with its frame) cut from its
    /// top-level window's pixmap. `None` when there is none to take now
    /// (minimised, being remapped).
    fn grab(&mut self) -> Result<Option<CapturedFrame>, MediaError> {
        let composite = self
            .composite
            .as_ref()
            .ok_or_else(|| MediaError::CaptureError("XComposite not loaded".into()))?;
        let (redirect, unredirect, name_pixmap) = (
            composite.redirect,
            composite.unredirect,
            composite.name_pixmap,
        );
        let dpy = self.dpy;
        let _x = crate::X11_MUTEX.lock().unwrap();
        let trap = XErrorTrap::install();
        let (width, height) = unsafe {
            let Some(top) = top_level(dpy, self.handle as xlib::Window) else {
                log::debug!("Window {}: no picture: no top-level window", self.handle);
                return Ok(None);
            };
            if top != self.source {
                // Reparented (a new frame): the new top-level is redirected.
                if self.source != 0 {
                    unredirect(dpy, self.source, REDIRECT_AUTOMATIC);
                }
                if self.pixmap != 0 {
                    xlib::XFreePixmap(dpy, self.pixmap);
                    self.pixmap = 0;
                }
                redirect(dpy, top, REDIRECT_AUTOMATIC);
                self.source = top;
            }
            let mut attrs: xlib::XWindowAttributes = std::mem::zeroed();
            if xlib::XGetWindowAttributes(dpy, top, &mut attrs) == 0
                || attrs.map_state != xlib::IsViewable
            {
                {
                    log::debug!(
                        "Window {}: no picture: top-level not viewable (map state {})",
                        self.handle,
                        attrs.map_state
                    );
                    return Ok(None);
                };
            }
            // The window's rectangle within its top-level, all looked at now
            // (not the list's place: a window being moved is somewhere else
            // by now, and the cut came out a few pixels short).
            let handle = self.handle as xlib::Window;
            let mut client: xlib::XWindowAttributes = std::mem::zeroed();
            let (mut cx, mut cy) = (0, 0);
            let mut child: xlib::Window = 0;
            if xlib::XGetWindowAttributes(dpy, handle, &mut client) == 0
                || xlib::XTranslateCoordinates(dpy, handle, top, 0, 0, &mut cx, &mut cy, &mut child)
                    == 0
            {
                {
                    log::debug!(
                        "Window {}: no picture: its X window could not be looked at",
                        self.handle
                    );
                    return Ok(None);
                };
            }
            let (fl, fr, ft, fb) = if top == handle {
                (0, 0, 0, 0)
            } else {
                extents(dpy, handle, self.frame_extents)
            };
            let (gl, gr, gt, gb) = extents(dpy, handle, self.gtk_frame_extents);
            // The pixmap holds the border too: its origin is the outer corner.
            let rect = rect_in_top(
                (cx, cy),
                attrs.border_width,
                (client.width, client.height),
                (fl, fr, ft, fb),
                (gl, gr, gt, gb),
            );
            let full = (
                (attrs.width + 2 * attrs.border_width) as u32,
                (attrs.height + 2 * attrs.border_width) as u32,
            );
            if self.pixmap == 0 || self.pixmap_size != full {
                if self.pixmap != 0 {
                    xlib::XFreePixmap(dpy, self.pixmap);
                }
                // A pixmap stays the size it was named at: named again.
                self.pixmap = name_pixmap(dpy, top);
                xlib::XSync(dpy, xlib::False);
                if trap.error().is_some() {
                    self.pixmap = 0;
                    {
                        log::debug!(
                            "Window {}: no picture: no composite pixmap (X error {:?})",
                            self.handle,
                            trap.error()
                        );
                        return Ok(None);
                    };
                }
                self.pixmap_size = full;
            }
            // The window's rectangle within the pixmap.
            let x0 = rect.0.clamp(0, full.0 as i32);
            let y0 = rect.1.clamp(0, full.1 as i32);
            let width = rect.2.min(full.0 as i32 - x0);
            let height = rect.3.min(full.1 as i32 - y0);
            if width < 2 || height < 2 {
                {
                    log::debug!(
                        "Window {}: no picture: a cut of {}x{} at ({}, {}) in {:?}",
                        self.handle,
                        width,
                        height,
                        x0,
                        y0,
                        full
                    );
                    return Ok(None);
                };
            }
            let (width, height) = (width as u32, height as u32);
            if self
                .shm
                .as_ref()
                .is_none_or(|s| (s.width, s.height, s.depth) != (width, height, attrs.depth))
            {
                if let Some(mut old) = self.shm.take() {
                    old.free(dpy);
                }
                self.shm = ShmImage::new(dpy, attrs.visual, attrs.depth, width, height);
                if self.shm.is_none() {
                    return Err(MediaError::CaptureError(
                        "X11 window capture: no shared memory image".into(),
                    ));
                }
            }
            let shm = self.shm.as_ref().unwrap();
            if xshm::XShmGetImage(
                dpy,
                self.pixmap,
                shm.image,
                x0,
                y0,
                xlib::XAllPlanes() as u32,
            ) == 0
                || trap.error().is_some()
            {
                // Resized since it was named: named again next time.
                xlib::XFreePixmap(dpy, self.pixmap);
                self.pixmap = 0;
                {
                    log::debug!(
                        "Window {}: no picture: XShmGetImage failed (X error {:?})",
                        self.handle,
                        trap.error()
                    );
                    return Ok(None);
                };
            }
            let img = &*shm.image;
            let bytes_per_line = image_layout(
                img.bits_per_pixel,
                img.bytes_per_line,
                img.width,
                img.height,
                width,
                height,
            )?;
            let src = std::slice::from_raw_parts(shm.info.shmaddr as *const u8, shm.size);
            copy_image_rows(
                src,
                bytes_per_line,
                width as usize,
                height as usize,
                &mut self.bgra,
            )?;
            (width, height)
        };
        drop(trap);
        let data = std::mem::take(&mut self.bgra);
        let timestamp_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        Ok(Some(CapturedFrame {
            buffer: GpuBuffer::CpuBuffer {
                data,
                stride: width * 4,
                format: PixelFormat::BGRA,
                width,
                height,
            },
            timestamp_us,
            width,
            height,
            format: PixelFormat::BGRA,
            is_new_frame: true,
            cursor: None,
        }))
    }
}

/// A frame with nothing new (the window cannot be shown now): the encoder
/// sends the last picture again.
fn no_new_frame() -> CapturedFrame {
    CapturedFrame {
        buffer: GpuBuffer::CpuBuffer {
            data: Vec::new(),
            stride: 0,
            format: PixelFormat::BGRA,
            width: 0,
            height: 0,
        },
        timestamp_us: 0,
        width: 0,
        height: 0,
        format: PixelFormat::BGRA,
        is_new_frame: false,
        cursor: None,
    }
}

#[async_trait::async_trait]
impl ScreenCapture for X11WindowCapture {
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, MediaError> {
        Ok(windows()
            .into_iter()
            .map(|w| DisplayInfo {
                id: format!("window:{}", w.handle),
                name: w.title,
                width: w.geometry.2,
                height: w.geometry.3,
                refresh_rate: 60.0,
                is_primary: false,
            })
            .collect())
    }

    async fn start(&mut self, display_id: &str, _config: &StreamConfig) -> Result<(), MediaError> {
        let handle = super::linux_kwin::parse_window_id(display_id)
            .ok_or_else(|| MediaError::CaptureError(format!("not a window id: {display_id}")))?;
        if std::mem::take(&mut self.reinit) && handle == self.handle && self.capturing {
            // A new size: only the encoder is made again.
            return Ok(());
        }
        self.release();
        if self.composite.is_none() {
            self.composite = Some(Composite::load()?);
        }
        self.handle = handle;
        self.display_id = display_id.to_string();
        self.region = None;
        self.region_at = None;
        self.pending = None;
        self.size = None;
        // The first picture gives the size (the window's geometry when it
        // cannot be taken in time: being shown again).
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(1500) {
            let Some(w) = window(handle) else {
                return Err(MediaError::CaptureError(format!("no window {display_id}")));
            };
            self.map_input(&w);
            if let Some(frame) = self.grab()? {
                self.size = Some((frame.width, frame.height));
                self.pending = Some(frame);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if self.size.is_none() {
            self.size = window(handle)
                .map(|w| (w.geometry.2, w.geometry.3))
                .filter(|s| s.0 > 0 && s.1 > 0);
        }
        self.capturing = true;
        log::info!(
            "Window {handle} (X11): {:?} pictures in {} ms",
            self.size,
            started.elapsed().as_millis()
        );
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        let Some(w) = window(self.handle) else {
            // Closed: the pipeline ends.
            return Err(MediaError::SourceClosed);
        };
        self.map_input(&w);
        if super::linux_kwin::screen_locked() {
            // Nothing of the window while the screen is locked; its viewer
            // goes to the lock screen (the agent).
            self.pending = None;
            tokio::time::sleep(Duration::from_millis(100)).await;
            return Ok(no_new_frame());
        }
        // A picture kept from `start` (or a size change) is shown only while
        // it is new: the window may have changed since.
        let now_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        let pending = self
            .pending
            .take()
            .filter(|f| now_us.saturating_sub(f.timestamp_us) < 250_000);
        let frame = match pending {
            Some(frame) => frame,
            None => match self.grab()? {
                Some(frame) => frame,
                None => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    return Ok(no_new_frame());
                }
            },
        };
        if self.size != Some((frame.width, frame.height)) {
            log::info!(
                "Window {}: now {}x{}",
                self.handle,
                frame.width,
                frame.height
            );
            self.size = Some((frame.width, frame.height));
            self.pending = Some(frame);
            self.reinit = true;
            return Err(MediaError::CaptureReinit);
        }
        Ok(frame)
    }

    async fn stop(&mut self) -> Result<(), MediaError> {
        if self.reinit {
            // Only the encoder is made again (see `start`).
            return Ok(());
        }
        self.pending = None;
        self.capturing = false;
        self.release();
        Ok(())
    }

    fn is_capturing(&self) -> bool {
        self.capturing
    }

    fn stream_size(&self) -> Option<(u32, u32)> {
        self.size.map(stream_size_of)
    }
}

impl Drop for X11WindowCapture {
    fn drop(&mut self) {
        self.release();
        let _x = crate::X11_MUTEX.lock().unwrap();
        unsafe {
            xlib::XCloseDisplay(self.dpy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_with_a_window_manager_frame() {
        // A 400x300 X window at (100, 80), a 30 px title bar, 2 px borders.
        let (geometry, client) = geometries((100, 80, 400, 300), (2, 2, 30, 2), (0, 0, 0, 0));
        assert_eq!(client, (100, 80, 400, 300));
        assert_eq!(geometry, (98, 50, 404, 332));
    }

    #[test]
    fn geometry_of_a_gtk_window_drawing_its_own_shadow() {
        // GTK client-side decorations: a 20 px shadow inside the X window,
        // no frame of the window manager.
        let (geometry, client) = geometries((100, 80, 440, 340), (0, 0, 0, 0), (20, 20, 20, 20));
        assert_eq!(client, (120, 100, 400, 300));
        assert_eq!(geometry, client, "the shadow is not part of the window");
    }

    #[test]
    fn geometry_never_goes_negative() {
        let (geometry, client) = geometries((0, 0, 10, 10), (0, 0, 0, 0), (20, 20, 20, 20));
        assert_eq!(client.2, 1);
        assert_eq!(geometry.3, 1);
    }

    #[test]
    fn cut_within_the_top_level() {
        // The X window at (2, 30) in its frame, no X border: the frame's
        // rectangle is the whole top-level.
        assert_eq!(
            rect_in_top((2, 30), 0, (400, 300), (2, 2, 30, 2), (0, 0, 0, 0)),
            (0, 0, 404, 332)
        );
        // A 1 px X border moves everything by one.
        assert_eq!(
            rect_in_top((2, 30), 1, (400, 300), (2, 2, 30, 2), (0, 0, 0, 0)),
            (1, 1, 404, 332)
        );
        // No frame (the window is its own top-level), GTK's shadow cut.
        assert_eq!(
            rect_in_top((0, 0), 0, (440, 340), (0, 0, 0, 0), (20, 20, 20, 20)),
            (20, 20, 400, 300)
        );
    }

    #[test]
    fn cut_matches_geometry_wherever_the_window_is() {
        // The cut does not depend on where the window is on the screen
        // (it came out short while a window was dragged).
        for (x, y) in [(0, 0), (100, 80), (-50, 900), (1919, 1079)] {
            let (geometry, _) = geometries((x, y, 400, 300), (3, 3, 28, 3), (0, 0, 0, 0));
            let rect = rect_in_top((3, 28), 0, (400, 300), (3, 3, 28, 3), (0, 0, 0, 0));
            assert_eq!((rect.2 as u32, rect.3 as u32), (geometry.2, geometry.3));
            assert_eq!((rect.0, rect.1), (0, 0));
        }
    }

    #[test]
    fn stream_sizes_are_multiples_of_16() {
        assert_eq!(stream_size_of((1660, 876)), (1648, 864));
        assert_eq!(stream_size_of((1920, 1040)), (1920, 1040));
        assert_eq!(stream_size_of((1440, 554)), (1440, 544));
        assert_eq!(stream_size_of((30, 20)), (64, 64));
    }

    #[test]
    fn desktop_ids() {
        assert_eq!(desktop_id("org.gnome.Calculator"), "org.gnome.Calculator");
        assert_eq!(
            desktop_id("/usr/share/applications/firefox.desktop"),
            "firefox"
        );
        assert_eq!(desktop_id("org.kde.kate.desktop"), "org.kde.kate");
    }

    #[test]
    fn x11_session_needs_display_and_no_wayland() {
        // Read only: the variables of this process are not changed (tests
        // run in parallel).
        let display = std::env::var("DISPLAY").is_ok_and(|d| !d.is_empty());
        let wayland = std::env::var("WAYLAND_DISPLAY").is_ok_and(|w| !w.is_empty())
            || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
        assert_eq!(x11_session(), display && !wayland);
    }
}

/// Live cases on a real X server and window manager (`DISPLAY`): see
/// `scripts/test-x11-windows.sh`.
#[cfg(test)]
#[path = "linux_x11win_live_tests.rs"]
mod live_tests;
