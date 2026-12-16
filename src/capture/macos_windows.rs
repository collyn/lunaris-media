//! macOS application windows: listed and handled through the Accessibility
//! API (AX, the agent's Accessibility permission), each streamed with
//! ScreenCaptureKit (`MacWindowCapture` in capture/macos.rs).
//!
//! ```text
//!   CGWindowListCopyWindowInfo ─▶ the processes with a window (layer 0)
//!   AXUIElementCreateApplication(pid).AXWindows ─▶ each window:
//!     _AXUIElementGetWindow ─▶ its CGWindowID (the handle, `window:<id>`)
//!     AXTitle, AXPosition/AXSize (points), AXMinimized, AXFullScreen,
//!     AXSubrole (AXStandardWindow; AXDialog/AXFloatingWindow: a dialog)
//!   actions: AXRaise + AXFrontmost, AXMinimized, AXPosition/AXSize,
//!            AXCloseButton.AXPress
//! ```
//!
//! CGWindowList alone lists many windows nobody sees (menu bar stand-ins of
//! 1920x24, 500x500 service windows at layer 0, measured on macOS 15): the
//! windows are AX's. `_AXUIElementGetWindow` is Apple's private call that
//! AltTab, Rectangle and yabai use (since 10.5); without it a window is
//! matched by its process and frame.
//!
//! The same shape as linux_windows (`DesktopWindow`, [`state`]): the agent's
//! application windows use either.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFRelease, CFRetain, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

/// Window state flags, as linux_kwin's.
pub mod state {
    pub const ACTIVE: u32 = 0x1;
    pub const MINIMIZED: u32 = 0x2;
    pub const MAXIMIZED: u32 = 0x4;
    pub const FULLSCREEN: u32 = 0x8;
    pub const SKIP_TASKBAR: u32 = 0x1000;
    pub const MOVING: u32 = 0x80000;
}

/// A window of the desktop (linux_kwin's `KwinWindow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopWindow {
    /// Its CGWindowID (`window:<handle>`).
    pub handle: isize,
    pub uuid: String,
    pub title: String,
    /// The application's bundle (`/System/Applications/TextEdit.app`), or
    /// its program when it has none.
    pub app_id: String,
    pub pid: u32,
    /// Its frame on the desktop, in points (Quartz global coordinates: the
    /// main screen's top left corner is 0,0).
    pub geometry: (i32, i32, u32, u32),
    /// The part under the title bar (a standard window's), else `geometry`.
    pub client_geometry: (i32, i32, u32, u32),
    pub state: u32,
    /// A dialog's window: the application's main window.
    pub parent: Option<isize>,
}

type AxRef = *const c_void;
type AxError = i32;

const AX_OK: AxError = 0;
const AX_VALUE_POINT: u32 = 1;
const AX_VALUE_SIZE: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Point {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Size {
    width: f64,
    height: f64,
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> AxRef;
    fn AXUIElementCreateSystemWide() -> AxRef;
    fn AXUIElementCopyAttributeValue(e: AxRef, attr: CFStringRef, value: *mut CFTypeRef) -> AxError;
    fn AXUIElementSetAttributeValue(e: AxRef, attr: CFStringRef, value: CFTypeRef) -> AxError;
    fn AXUIElementPerformAction(e: AxRef, action: CFStringRef) -> AxError;
    fn AXUIElementSetMessagingTimeout(e: AxRef, seconds: f32) -> AxError;
    fn AXUIElementGetPid(e: AxRef, pid: *mut i32) -> AxError;
    fn AXValueCreate(kind: u32, value: *const c_void) -> CFTypeRef;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> u8;
}

/// Apple's private `_AXUIElementGetWindow`, looked up at run time (as
/// OpenUU does): a macOS without it only loses the exact match.
fn get_window_fn() -> Option<unsafe extern "C" fn(AxRef, *mut u32) -> AxError> {
    static FN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let f = *FN.get_or_init(|| {
        let name = c"_AXUIElementGetWindow";
        // SAFETY: a lookup of a symbol by name among the loaded images.
        unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) as usize }
    });
    // SAFETY: the symbol's C signature (AXUIElementRef, CGWindowID *) -> AXError.
    (f != 0).then(|| unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(AxRef, *mut u32) -> AxError>(f) })
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> CFArrayRef;
}

const LIST_ALL: u32 = 0;
const EXCLUDE_DESKTOP: u32 = 1 << 4;

/// An AX element, released on drop.
struct Ax(AxRef);

// SAFETY: AXUIElementRefs are CF objects usable from any thread.
unsafe impl Send for Ax {}

impl Drop for Ax {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

impl Ax {
    fn app(pid: i32) -> Ax {
        let app = Ax(unsafe { AXUIElementCreateApplication(pid) });
        // An application that does not answer (busy, hung) holds the list
        // up for 6 s by default.
        unsafe { AXUIElementSetMessagingTimeout(app.0, 0.25) };
        app
    }

    fn copy(&self, name: &str) -> Option<CFType> {
        let name = CFString::new(name);
        let mut v: CFTypeRef = std::ptr::null();
        let r = unsafe { AXUIElementCopyAttributeValue(self.0, name.as_concrete_TypeRef(), &mut v) };
        (r == AX_OK && !v.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(v) })
    }

    fn string(&self, name: &str) -> Option<String> {
        self.copy(name)?.downcast::<CFString>().map(|s| s.to_string())
    }

    fn bool(&self, name: &str) -> Option<bool> {
        self.copy(name)?.downcast::<CFBoolean>().map(bool::from)
    }

    fn element(&self, name: &str) -> Option<Ax> {
        let v = self.copy(name)?;
        let r = v.as_CFTypeRef();
        unsafe { CFRetain(r) };
        Some(Ax(r))
    }

    fn elements(&self, name: &str) -> Vec<Ax> {
        let Some(v) = self.copy(name) else { return Vec::new() };
        let Some(array) = v.downcast::<CFArray>() else { return Vec::new() };
        // SAFETY: an array of CF objects (get rule: the array is held).
        let array: CFArray<CFType> = unsafe { CFArray::wrap_under_get_rule(array.as_concrete_TypeRef()) };
        array
            .iter()
            .map(|e| {
                let r = e.as_CFTypeRef();
                unsafe { CFRetain(r) };
                Ax(r)
            })
            .collect()
    }

    fn point(&self) -> Option<Point> {
        let v = self.copy("AXPosition")?;
        let mut p = Point::default();
        (unsafe { AXValueGetValue(v.as_CFTypeRef(), AX_VALUE_POINT, &mut p as *mut Point as *mut c_void) } != 0).then_some(p)
    }

    fn size(&self) -> Option<Size> {
        let v = self.copy("AXSize")?;
        let mut s = Size::default();
        (unsafe { AXValueGetValue(v.as_CFTypeRef(), AX_VALUE_SIZE, &mut s as *mut Size as *mut c_void) } != 0).then_some(s)
    }

    fn frame(&self) -> Option<(i32, i32, u32, u32)> {
        let (p, s) = (self.point()?, self.size()?);
        Some((p.x.round() as i32, p.y.round() as i32, s.width.round().max(0.0) as u32, s.height.round().max(0.0) as u32))
    }

    fn set(&self, name: &str, value: CFTypeRef) -> AxError {
        let name = CFString::new(name);
        unsafe { AXUIElementSetAttributeValue(self.0, name.as_concrete_TypeRef(), value) }
    }

    fn set_bool(&self, name: &str, on: bool) -> AxError {
        let v = if on { CFBoolean::true_value() } else { CFBoolean::false_value() };
        self.set(name, v.as_CFTypeRef())
    }

    fn set_point(&self, x: f64, y: f64) -> AxError {
        let p = Point { x, y };
        let v = unsafe { AXValueCreate(AX_VALUE_POINT, &p as *const Point as *const c_void) };
        if v.is_null() {
            return -1;
        }
        let v = unsafe { CFType::wrap_under_create_rule(v) };
        self.set("AXPosition", v.as_CFTypeRef())
    }

    fn set_size(&self, width: f64, height: f64) -> AxError {
        let s = Size { width, height };
        let v = unsafe { AXValueCreate(AX_VALUE_SIZE, &s as *const Size as *const c_void) };
        if v.is_null() {
            return -1;
        }
        let v = unsafe { CFType::wrap_under_create_rule(v) };
        self.set("AXSize", v.as_CFTypeRef())
    }

    fn action(&self, name: &str) -> AxError {
        let name = CFString::new(name);
        unsafe { AXUIElementPerformAction(self.0, name.as_concrete_TypeRef()) }
    }

    fn window_id(&self) -> Option<u32> {
        let f = get_window_fn()?;
        let mut id = 0u32;
        (unsafe { f(self.0, &mut id) } == AX_OK && id != 0).then_some(id)
    }

    fn pid(&self) -> Option<i32> {
        let mut pid = 0;
        (unsafe { AXUIElementGetPid(self.0, &mut pid) } == AX_OK).then_some(pid)
    }
}

/// Whether the agent may use the Accessibility API (System Settings >
/// Privacy & Security > Accessibility): without it no window is listed.
pub fn trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// A line of CGWindowList: its id, process, layer, frame and whether shown.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CgWindow {
    pub id: u32,
    pub pid: i32,
    pub layer: i32,
    pub frame: (i32, i32, u32, u32),
    pub on_screen: bool,
}

/// All windows, front to back (CGWindowList's order).
pub(crate) fn cg_windows() -> Vec<CgWindow> {
    let list = unsafe { CGWindowListCopyWindowInfo(LIST_ALL | EXCLUDE_DESKTOP, 0) };
    if list.is_null() {
        return Vec::new();
    }
    let list: CFArray<CFDictionary<CFString, CFType>> = unsafe { CFArray::wrap_under_create_rule(list) };
    let key = |k: &str| CFString::new(k);
    let number = |d: &CFDictionary<CFString, CFType>, k: &str| d.find(key(k)).and_then(|v| v.downcast::<CFNumber>()).and_then(|n| n.to_f64());
    list.iter()
        .filter_map(|d| {
            let bounds = d.find(key("kCGWindowBounds"))?.downcast::<CFDictionary>()?;
            let bounds: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_get_rule(bounds.as_concrete_TypeRef()) };
            let b = |k: &str| number(&bounds, k).unwrap_or(0.0);
            Some(CgWindow {
                id: number(&d, "kCGWindowNumber")? as u32,
                pid: number(&d, "kCGWindowOwnerPID")? as i32,
                layer: number(&d, "kCGWindowLayer").unwrap_or(0.0) as i32,
                frame: (b("X").round() as i32, b("Y").round() as i32, b("Width").round().max(0.0) as u32, b("Height").round().max(0.0) as u32),
                on_screen: d.find(key("kCGWindowIsOnscreen")).and_then(|v| v.downcast::<CFBoolean>()).is_some_and(bool::from),
            })
        })
        .collect()
}

/// The program of process `pid`.
fn program_of(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

/// The application bundle a program is in (`…/TextEdit.app`), the
/// outermost one (a helper inside another app's bundle is that app's).
pub fn bundle_of(program: &str) -> Option<String> {
    let end = program.find(".app/")?;
    Some(program[..end + 4].to_string())
}

/// The application whose window is focused (the front one), by process.
fn front_pid() -> Option<i32> {
    let system = Ax(unsafe { AXUIElementCreateSystemWide() });
    system.element("AXFocusedApplication")?.pid()
}

/// The title bar's height of a standard window (points): what is above its
/// content (the stream shows it; the viewer's window has none).
const TITLE_BAR: u32 = 28;

/// The windows as AX last said, and when.
struct Listing {
    at: Option<Instant>,
    windows: Vec<DesktopWindow>,
}

static LISTING: Mutex<Listing> = Mutex::new(Listing { at: None, windows: Vec::new() });

/// How long a listing is used again (the capture looks at its window's
/// place every 200 ms; the agent lists often).
const LIST_FRESH: Duration = Duration::from_millis(150);

fn list_now() -> Vec<DesktopWindow> {
    if !trusted() {
        return Vec::new();
    }
    let own = std::process::id() as i32;
    let cg = cg_windows();
    let mut pids: Vec<i32> = cg.iter().filter(|w| w.layer == 0 && w.pid != own).map(|w| w.pid).collect();
    pids.sort_unstable();
    pids.dedup();
    let front = front_pid();
    let mut out = Vec::new();
    for pid in pids {
        let app = Ax::app(pid);
        let windows = app.elements("AXWindows");
        if windows.is_empty() {
            continue;
        }
        let program = program_of(pid).unwrap_or_default();
        let app_id = bundle_of(&program).unwrap_or_else(|| program.clone());
        let focused = app.element("AXFocusedWindow").and_then(|w| w.window_id());
        let main = app.element("AXMainWindow").and_then(|w| w.window_id());
        for w in &windows {
            if w.string("AXRole").as_deref() != Some("AXWindow") {
                continue;
            }
            let Some(frame) = w.frame() else { continue };
            // Its id: Apple's private call, else the process's window at
            // that place.
            let Some(id) = w.window_id().or_else(|| {
                cg.iter().find(|c| c.pid == pid && c.layer == 0 && c.frame == frame).map(|c| c.id)
            }) else {
                continue;
            };
            let subrole = w.string("AXSubrole").unwrap_or_default();
            let dialog = matches!(subrole.as_str(), "AXDialog" | "AXSystemDialog" | "AXFloatingWindow" | "AXSystemFloatingWindow");
            let mut st = 0;
            if front == Some(pid) && focused == Some(id) {
                st |= state::ACTIVE;
            }
            if w.bool("AXMinimized").unwrap_or(false) {
                st |= state::MINIMIZED;
            }
            if w.bool("AXFullScreen").unwrap_or(false) {
                st |= state::FULLSCREEN;
            }
            if zoomed(frame) || zoomed_to_viewer(id as isize, frame) {
                st |= state::MAXIMIZED;
            }
            let client = if subrole == "AXStandardWindow" && frame.3 > TITLE_BAR {
                (frame.0, frame.1 + TITLE_BAR as i32, frame.2, frame.3 - TITLE_BAR)
            } else {
                frame
            };
            out.push(DesktopWindow {
                handle: id as isize,
                uuid: id.to_string(),
                title: w.string("AXTitle").unwrap_or_default(),
                app_id: app_id.clone(),
                pid: pid as u32,
                geometry: frame,
                client_geometry: client,
                state: st,
                parent: if dialog { main.filter(|m| *m != id).map(|m| m as isize) } else { None },
            });
        }
    }
    out
}

/// The windows of the desktop's applications (none without the
/// Accessibility permission).
pub fn windows() -> Vec<DesktopWindow> {
    let mut l = LISTING.lock().unwrap_or_else(|e| e.into_inner());
    if !l.at.is_some_and(|at| at.elapsed() < LIST_FRESH) {
        l.windows = list_now();
        l.at = Some(Instant::now());
    }
    l.windows.clone()
}

pub fn window(handle: isize) -> Option<DesktopWindow> {
    windows().into_iter().find(|w| w.handle == handle)
}

/// Whether window `handle` still exists (the Window Server's list: AX may
/// miss a window of a busy application for a moment).
pub fn exists(handle: isize) -> bool {
    window(handle).is_some() || cg_windows().iter().any(|w| w.id as isize == handle)
}

/// A change is seen by the next listing at once.
fn changed() {
    if let Ok(mut l) = LISTING.lock() {
        l.at = None;
    }
}

pub fn available() -> bool {
    trusted()
}

/// Window `handle`'s AX element (and its application's).
fn ax_window(handle: isize) -> Option<(Ax, Ax)> {
    let pid = cg_windows().into_iter().find(|w| w.id as isize == handle)?.pid;
    let app = Ax::app(pid);
    let frame = cg_windows().into_iter().find(|w| w.id as isize == handle).map(|w| w.frame);
    let windows = app.elements("AXWindows");
    let index = windows
        .iter()
        .position(|w| w.window_id().map(|id| id as isize) == Some(handle))
        .or_else(|| windows.iter().position(|w| w.frame() == frame))?;
    let w = windows.into_iter().nth(index)?;
    Some((w, app))
}

/// The screens (points, Quartz coordinates).
pub fn screens() -> Vec<(i32, i32, u32, u32)> {
    use core_graphics::display::CGDisplay;
    CGDisplay::active_displays()
        .unwrap_or_default()
        .into_iter()
        .map(|id| {
            let b = CGDisplay::new(id).bounds();
            (b.origin.x as i32, b.origin.y as i32, b.size.width as u32, b.size.height as u32)
        })
        .collect()
}

/// The screens' usable areas (points, Quartz coordinates): each screen
/// without the menu bar and the Dock.
pub fn usable_areas() -> Vec<(i32, i32, u32, u32)> {
    let screens = screens();
    let cg = cg_windows();
    // The menu bar (the Window Server's "Menubar", layer 24) of each screen.
    let bars: Vec<(i32, i32, u32, u32)> = cg.iter().filter(|w| w.layer == 24 && w.on_screen && w.frame.3 < 60).map(|w| w.frame).collect();
    let dock = dock_frame();
    screens
        .into_iter()
        .map(|s| {
            let (mut x0, mut y0, mut x1, mut y1) = (s.0, s.1, s.0 + s.2 as i32, s.1 + s.3 as i32);
            if let Some(bar) = bars.iter().find(|b| b.0 == s.0 && b.1 == s.1) {
                y0 += bar.3 as i32;
            }
            if let Some((dx, dy, dw, dh)) = dock {
                let (dx1, dy1) = (dx + dw as i32, dy + dh as i32);
                let inside = dx >= x0 && dx1 <= x1 && dy >= y0 && dy1 <= y1;
                // Its icons float a little off the screen's edge: which edge
                // is told by where its middle is.
                if inside {
                    let (cx, cy) = (dx + dw as i32 / 2, dy + dh as i32 / 2);
                    if dw >= dh && cy > (y0 + y1) / 2 {
                        y1 = dy;
                    } else if dh > dw && cx < (x0 + x1) / 2 {
                        x0 = dx1;
                    } else if dh > dw {
                        x1 = dx;
                    }
                }
            }
            (x0, y0, (x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32)
        })
        .collect()
}

/// The Dock's icons (its AX list), when it is shown.
fn dock_frame() -> Option<(i32, i32, u32, u32)> {
    let pid = cg_windows().into_iter().find(|w| w.layer == 20 && program_of(w.pid).is_some_and(|p| p.ends_with("/Dock.app/Contents/MacOS/Dock")))?.pid;
    let dock = Ax::app(pid);
    dock.elements("AXChildren").into_iter().find(|e| e.string("AXRole").as_deref() == Some("AXList"))?.frame().filter(|f| f.2 > 0 && f.3 > 0)
}

/// The usable area of the screen showing most of `frame`.
fn usable_area_of(frame: (i32, i32, u32, u32)) -> Option<(i32, i32, u32, u32)> {
    let overlap = |a: (i32, i32, u32, u32)| {
        let w = (a.0 + a.2 as i32).min(frame.0 + frame.2 as i32) - a.0.max(frame.0);
        let h = (a.1 + a.3 as i32).min(frame.1 + frame.3 as i32) - a.1.max(frame.1);
        w.max(0) as i64 * h.max(0) as i64
    };
    usable_areas().into_iter().max_by_key(|a| overlap(*a)).filter(|a| overlap(*a) > 0)
}

/// Covers its screen's usable area (macOS has no "maximised": the zoom
/// button gives the size the application likes; Lunaris gives the area).
fn zoomed(frame: (i32, i32, u32, u32)) -> bool {
    static AREAS: Mutex<Option<(Instant, Vec<(i32, i32, u32, u32)>)>> = Mutex::new(None);
    let areas = {
        let mut a = AREAS.lock().unwrap_or_else(|e| e.into_inner());
        if !a.as_ref().is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(2)) {
            *a = Some((Instant::now(), usable_areas()));
        }
        a.as_ref().map(|(_, v)| v.clone()).unwrap_or_default()
    };
    areas.iter().any(|a| covers(*a, frame))
}

/// `frame` is `area`, give or take a few points.
pub(crate) fn covers(area: (i32, i32, u32, u32), frame: (i32, i32, u32, u32)) -> bool {
    (area.0 - frame.0).abs() <= 4
        && (area.1 - frame.1).abs() <= 4
        && (area.2 as i32 - frame.2 as i32).abs() <= 8
        && (area.3 as i32 - frame.3 as i32).abs() <= 8
}

/// The frames windows had before Lunaris zoomed them (put back when the
/// viewer's window is restored).
static BEFORE_ZOOM: Mutex<Vec<(isize, (i32, i32, u32, u32))>> = Mutex::new(Vec::new());

/// Windows zoomed to their viewer's maximised window (`zoom_to`), and the
/// frame given: maximised while they keep it.
static ZOOMED_TO: Mutex<Vec<(isize, (i32, i32, u32, u32))>> = Mutex::new(Vec::new());

fn zoomed_to_viewer(handle: isize, frame: (i32, i32, u32, u32)) -> bool {
    ZOOMED_TO.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(h, f)| *h == handle && covers(*f, frame))
}

/// The frame of a window zoomed to a viewer's maximised window of
/// `width`x`height` (points): at the top left of the usable `area`, that
/// size, over the Dock if it has to be, never past the `screen`'s edges (the
/// menu bar is kept).
fn zoom_frame(area: (i32, i32, u32, u32), screen: (i32, i32, u32, u32), width: u32, height: u32) -> (i32, i32, u32, u32) {
    let right = screen.0 + screen.2 as i32;
    let bottom = screen.1 + screen.3 as i32;
    let x = if width > area.2 { screen.0.max(right - width as i32) } else { area.0 };
    (x, area.1, width.min((right - x).max(0) as u32), height.min((bottom - area.1).max(0) as u32))
}

/// Zooms window `handle` to its viewer's maximised window: the size of that
/// window (`width`x`height`, points: one a stream pixel), so the picture
/// fills it, not its screen's usable area (a viewer's screen is often
/// taller: the Dock's height was left as bars).
pub fn zoom_to(handle: isize, width: u32, height: u32) {
    let Some((w, _)) = ax_window(handle) else { return };
    let Some(frame) = w.frame() else { return };
    let Some(area) = usable_area_of(frame) else { return };
    let inside = |s: &(i32, i32, u32, u32)| area.0 >= s.0 && area.1 >= s.1 && area.0 < s.0 + s.2 as i32 && area.1 < s.1 + s.3 as i32;
    let Some(screen) = screens().into_iter().find(inside) else { return };
    let target = zoom_frame(area, screen, width, height);
    if covers(target, frame) {
        return;
    }
    {
        let mut before = BEFORE_ZOOM.lock().unwrap_or_else(|e| e.into_inner());
        if !before.iter().any(|(h, _)| *h == handle) {
            before.push((handle, frame));
        }
    }
    {
        let mut zoomed = ZOOMED_TO.lock().unwrap_or_else(|e| e.into_inner());
        zoomed.retain(|(h, _)| *h != handle);
        zoomed.push((handle, target));
    }
    set_frame(&w, handle, target);
    changed();
}

pub fn set_state(handle: isize, flags: u32, on: bool) {
    let Some((w, app)) = ax_window(handle) else { return };
    if flags & state::MINIMIZED != 0 {
        log_ax(handle, "AXMinimized", w.set_bool("AXMinimized", on));
    }
    if flags & state::ACTIVE != 0 && on {
        log_ax(handle, "AXFrontmost", app.set_bool("AXFrontmost", true));
        log_ax(handle, "AXRaise", w.action("AXRaise"));
    }
    if flags & state::FULLSCREEN != 0 {
        log_ax(handle, "AXFullScreen", w.set_bool("AXFullScreen", on));
    }
    if flags & state::MAXIMIZED != 0 {
        let Some(frame) = w.frame() else { return };
        let mut before = BEFORE_ZOOM.lock().unwrap_or_else(|e| e.into_inner());
        if on {
            let Some(area) = usable_area_of(frame) else { return };
            if !covers(area, frame) {
                before.retain(|(h, _)| *h != handle);
                before.push((handle, frame));
                set_frame(&w, handle, area);
            }
        } else {
            ZOOMED_TO.lock().unwrap_or_else(|e| e.into_inner()).retain(|(h, _)| *h != handle);
            if let Some(i) = before.iter().position(|(h, _)| *h == handle) {
                let (_, old) = before.remove(i);
                set_frame(&w, handle, old);
            }
        }
    }
    changed();
}

fn set_frame(w: &Ax, handle: isize, (x, y, width, height): (i32, i32, u32, u32)) {
    // Moved first: a size that does not fit where the window is is cut.
    log_ax(handle, "AXPosition", w.set_point(x as f64, y as f64));
    log_ax(handle, "AXSize", w.set_size(width as f64, height as f64));
    log_ax(handle, "AXPosition", w.set_point(x as f64, y as f64));
}

fn log_ax(handle: isize, what: &str, r: AxError) {
    if r != AX_OK {
        log::warn!("Window {handle}: {what}: AX error {r}");
    }
}

/// Closes window `handle` as its close button would.
pub fn close(handle: isize) {
    let Some((w, _)) = ax_window(handle) else { return };
    match w.element("AXCloseButton") {
        Some(button) => log_ax(handle, "AXCloseButton", button.action("AXPress")),
        None => log::warn!("Window {handle}: no close button"),
    }
    changed();
}

/// Gives window `handle` the size `width`x`height` (points, its title bar
/// included), kept inside its screen's usable area.
pub fn resize(handle: isize, width: u32, height: u32) {
    let Some((w, _)) = ax_window(handle) else { return };
    let Some(frame) = w.frame() else { return };
    let (mut x, mut y) = (frame.0, frame.1);
    let (mut width, mut height) = (width, height);
    if let Some(a) = usable_area_of(frame) {
        width = width.min(a.2);
        height = height.min(a.3);
        x = x.clamp(a.0, a.0 + a.2 as i32 - width as i32);
        y = y.clamp(a.1, a.1 + a.3 as i32 - height as i32);
    }
    set_frame(&w, handle, (x, y, width, height));
    changed();
}

/// Moves window `handle`'s top left corner to `x`, `y` (points).
pub fn move_to(handle: isize, x: i32, y: i32) {
    let Some((w, _)) = ax_window(handle) else { return };
    log_ax(handle, "AXPosition", w.set_point(x as f64, y as f64));
    changed();
}

/// Window `handle`'s sheets (attached dialogs: Save, Print), their frames.
pub fn sheets_of(handle: isize) -> Vec<(i32, i32, u32, u32)> {
    let Some((w, _)) = ax_window(handle) else { return Vec::new() };
    w.elements("AXChildren")
        .into_iter()
        .filter(|c| c.string("AXRole").as_deref() == Some("AXSheet"))
        .filter_map(|c| c.frame())
        .collect()
}

/// The handle in a `window:<handle>` display id.
pub fn parse_window_id(display_id: &str) -> Option<isize> {
    display_id.strip_prefix("window:")?.parse().ok()
}

/// Whether the screen is locked (the login window is in front).
pub fn screen_locked() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGSessionCopyCurrentDictionary() -> core_foundation::dictionary::CFDictionaryRef;
    }
    let d = unsafe { CGSessionCopyCurrentDictionary() };
    if d.is_null() {
        return false;
    }
    let d: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_create_rule(d) };
    d.find(CFString::new("CGSSessionScreenIsLocked")).and_then(|v| v.downcast::<CFBoolean>()).is_some_and(bool::from)
}

/// The union of `a` and `b`.
pub(crate) fn union(a: (i32, i32, u32, u32), b: (i32, i32, u32, u32)) -> (i32, i32, u32, u32) {
    let (x0, y0) = (a.0.min(b.0), a.1.min(b.1));
    let x1 = (a.0 + a.2 as i32).max(b.0 + b.2 as i32);
    let y1 = (a.1 + a.3 as i32).max(b.1 + b.3 as i32);
    (x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bundle_is_found_in_a_program_path() {
        assert_eq!(bundle_of("/System/Applications/TextEdit.app/Contents/MacOS/TextEdit").as_deref(), Some("/System/Applications/TextEdit.app"));
        assert_eq!(
            bundle_of("/Applications/Google Chrome.app/Contents/Frameworks/x.framework/Helpers/Google Chrome Helper.app/Contents/MacOS/h").as_deref(),
            Some("/Applications/Google Chrome.app")
        );
        assert_eq!(bundle_of("/usr/bin/python3"), None);
    }

    #[test]
    fn a_window_covering_the_usable_area_is_zoomed() {
        let area = (0, 25, 1920, 996);
        assert!(covers(area, (0, 25, 1920, 996)));
        assert!(covers(area, (1, 25, 1918, 997)));
        assert!(!covers(area, (213, 75, 646, 418)));
    }

    #[test]
    fn a_sheet_wider_than_its_window_widens_the_region() {
        assert_eq!(union((213, 75, 646, 418), (148, 103, 776, 624)), (148, 75, 776, 652));
    }

    #[test]
    fn a_sheet_inside_its_window_changes_nothing() {
        assert_eq!(union((213, 75, 646, 418), (300, 103, 300, 200)), (213, 75, 646, 418));
    }

    #[test]
    fn only_window_ids_are_windows() {
        assert_eq!(parse_window_id("window:273"), Some(273));
        assert_eq!(parse_window_id("window:"), None);
        assert_eq!(parse_window_id("window:abc"), None);
        assert_eq!(parse_window_id("window:-1"), Some(-1));
        assert_eq!(parse_window_id("273"), None, "a display's id");
        assert_eq!(parse_window_id("screen:0"), None);
    }

    #[test]
    fn a_window_zoomed_to_a_taller_viewer_goes_over_the_dock() {
        // 1920x1080, menu bar 25, Dock 62: the viewer's maximised window is
        // 1920x1036 (a KDE panel of 44).
        let screen = (0, 0, 1920, 1080);
        let area = (0, 25, 1920, 993);
        assert_eq!(zoom_frame(area, screen, 1920, 1036), (0, 25, 1920, 1036));
        assert_eq!(zoom_frame(area, screen, 1920, 1200), (0, 25, 1920, 1055), "never past the screen");
        assert_eq!(zoom_frame(area, screen, 1366, 728), (0, 25, 1366, 728), "a smaller viewer: its size");
        // A Dock on the left: the usable area starts after it.
        assert_eq!(zoom_frame((80, 25, 1840, 1055), screen, 1920, 1000), (0, 25, 1920, 1000));
        // A second screen to the right.
        assert_eq!(zoom_frame((1920, 25, 2560, 1415), (1920, 0, 2560, 1440), 1920, 1036), (1920, 25, 1920, 1036));
    }

    #[test]
    fn a_window_short_of_the_usable_area_is_not_zoomed() {
        let area = (0, 25, 1920, 996);
        assert!(!covers(area, (0, 25, 1900, 996)), "20 points narrower");
        assert!(!covers(area, (40, 25, 1920, 996)), "moved");
        assert!(covers(area, (2, 27, 1916, 992)), "rounding of a few points");
    }
}
