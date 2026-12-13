//! Windows capture of one application window with Windows.Graphics.Capture.
//!
//! The display id is `window:<hwnd>` (the HWND in decimal). Frames are copied
//! on the GPU into a texture of the window's size on the capture's own D3D11
//! device, which the encoder shares (zero-copy, like the DXGI path).
//!
//! ```text
//!   GraphicsCaptureItem (HWND) → Direct3D11CaptureFramePool (free-threaded)
//!     → FrameArrived wakes next_frame → TryGetNextFrame (latest only)
//!     → CopySubresourceRegion into gpu_texture → GpuBuffer::D3D11Texture
//! ```
//!
//! Static windows send no frames: `next_frame` then repeats the last one
//! once per frame interval, marked as not new.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{IInspectable, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, RECT};

use super::windows_printwindow::{region_hash, region_is_black, PrintWindowGrabber};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, GetWindowTextW, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
};

use crate::capture::gpu_buffer::GpuBuffer;
use crate::capture::windows::DxgiCapture;
use crate::capture::{CapturedFrame, ScreenCapture};
use crate::error::MediaError;
use crate::types::*;

/// Prefix of the display ids of window captures.
pub const WINDOW_ID_PREFIX: &str = "window:";

/// The HWND of a `window:<hwnd>` display id.
pub fn parse_window_id(display_id: &str) -> Option<isize> {
    display_id
        .strip_prefix(WINDOW_ID_PREFIX)?
        .trim()
        .parse::<isize>()
        .ok()
        .filter(|h| *h != 0)
}

/// Whether Windows.Graphics.Capture is usable in this process.
pub fn is_supported() -> bool {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// The window's rectangle on the desktop as DWM draws it (no drop shadow),
/// which is what Windows.Graphics.Capture captures.
pub fn window_frame_rect(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    let mut rect = RECT::default();
    unsafe {
        DwmGetWindowAttribute(
            HWND(hwnd as *mut _),
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .ok()?;
    }
    Some((rect.left, rect.top, rect.right, rect.bottom))
}

/// The window's client area on the desktop (left, top, right, bottom).
pub fn window_client_rect(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    let h = HWND(hwnd as *mut _);
    let mut rc = RECT::default();
    unsafe {
        GetClientRect(h, &mut rc).ok()?;
        let mut origin = POINT { x: 0, y: 0 };
        if !ClientToScreen(h, &mut origin).as_bool() {
            return None;
        }
        (rc.right > 0 && rc.bottom > 0).then_some((origin.x, origin.y, origin.x + rc.right, origin.y + rc.bottom))
    }
}

/// What the viewer sees of the window (left, top, right, bottom on the
/// desktop): all of it as Windows draws it, title bar and borders included
/// (the viewer's window has no frame of its own: applications that draw
/// their own title bar show it once). The window's visible frame, without
/// its shadow.
/// A maximised window reaches past its monitor's work area by its
/// (invisible) resize borders: only the part on the work area is shown.
pub fn window_content_rect(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    let frame = window_frame_rect(hwnd)?;
    if !unsafe { IsZoomed(HWND(hwnd as *mut _)) }.as_bool() {
        return Some(frame);
    }
    let Some(work) = monitor_work_area(hwnd) else { return Some(frame) };
    let clipped = (frame.0.max(work.0), frame.1.max(work.1), frame.2.min(work.2), frame.3.min(work.3));
    Some(if clipped.2 > clipped.0 && clipped.3 > clipped.1 { clipped } else { frame })
}

/// The work area (without the taskbar) of the monitor the window is on.
fn monitor_work_area(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    unsafe {
        let monitor = MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let r = info.rcWork;
        Some((r.left, r.top, r.right, r.bottom))
    }
}

/// The content (`window_content_rect`) within a captured frame of `cw` x
/// `ch` (x, y, w, h); the whole frame when it cannot be told.
fn client_crop(hwnd: isize, cw: u32, ch: u32) -> (u32, u32, u32, u32) {
    let (Some(frame), Some(client)) = (window_frame_rect(hwnd), window_content_rect(hwnd)) else {
        return (0, 0, cw, ch);
    };
    // The capture's picture is the visible frame; for a maximised window
    // it can be the whole window rectangle, borders past the screen
    // included: then its origin is that rectangle's.
    let mut origin = (frame.0, frame.1);
    let mut whole = RECT::default();
    if unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut whole) }.is_ok() {
        let (ww, wh) = ((whole.right - whole.left) as u32, (whole.bottom - whole.top) as u32);
        let (fw, fh) = ((frame.2 - frame.0) as u32, (frame.3 - frame.1) as u32);
        if (cw, ch) == (ww, wh) && (cw, ch) != (fw, fh) {
            origin = (whole.left, whole.top);
        }
    }
    let x = (client.0 - origin.0).clamp(0, cw as i32 - 2) as u32;
    let y = (client.1 - origin.1).clamp(0, ch as i32 - 2) as u32;
    let w = ((client.2 - client.0).max(2) as u32).min(cw - x);
    let h = ((client.3 - client.1).max(2) as u32).min(ch - y);
    (x, y, w, h)
}


fn window_title(hwnd: isize) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(HWND(hwnd as *mut _), &mut buf) };
    String::from_utf16_lossy(&buf[..len.max(0) as usize])
}

/// Signals from the capture's free-threaded callbacks to `next_frame`.
#[derive(Default)]
struct Signals {
    /// Count of FrameArrived callbacks not yet looked at.
    arrived: Mutex<u64>,
    wake: Condvar,
    closed: AtomicBool,
}

impl Signals {
    /// Waits until a frame arrived, the item closed, or `deadline`.
    fn wait(&self, deadline: Instant) -> bool {
        let mut arrived = self.arrived.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if *arrived > 0 || self.closed.load(Ordering::Relaxed) {
                *arrived = 0;
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            arrived = match self.wake.wait_timeout(arrived, deadline - now) {
                Ok((guard, _)) => guard,
                Err(e) => e.into_inner().0,
            };
        }
    }

    fn notify(&self) {
        let mut arrived = self.arrived.lock().unwrap_or_else(|e| e.into_inner());
        *arrived += 1;
        self.wake.notify_one();
    }
}

struct Session {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    winrt_device: IDirect3DDevice,
    pool_size: SizeInt32,
    frame_arrived_token: i64,
    closed_token: i64,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub struct WgcWindowCapture {
    hwnd: isize,
    display_id: String,
    fps: u32,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    session: Option<Session>,
    signals: Arc<Signals>,
    gpu_texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    /// The content size the stream was started with: another size later
    /// means the window was resized (re-initialisation).
    started_size: Option<(u32, u32)>,
    have_frame: bool,
    next_due: Option<Instant>,
    start_time: Option<Instant>,
    last_rect: Option<(i32, i32, i32, i32)>,
    frames_new: u64,
    /// The window's own picture; `gpu_texture` is it with the popups.
    base_texture: Option<ID3D11Texture2D>,
    popups: Vec<Popup>,
    popup_scan_at: Option<Instant>,
    /// A resize goes on at the new size instead of re-initialising (the
    /// helper: its viewer gets new textures).
    follow_size: bool,
    /// PrintWindow pictures (windows_printwindow.rs): the first picture when
    /// the capture gives none, and every picture once `print_mode`.
    print: Option<PrintWindowGrabber>,
    /// Windows.Graphics.Capture failed this window (black pictures while
    /// PrintWindow's are not): PrintWindow takes its pictures.
    print_mode: bool,
    print_last: Option<Instant>,
    /// Hash of the last PrintWindow picture sent.
    print_hash: Option<u64>,
    /// First pictures taken with PrintWindow while the capture gave none
    /// (at 150, 450 and 900 ms), and black checks made (at 0, 1, 2 s).
    first_shots: u8,
    black_checks: u8,
    staging: Option<ID3D11Texture2D>,
    /// When the capture last gave a new picture, and when its session was
    /// last opened again for one (`check_capture`), and after how long next.
    wgc_last_new: Option<Instant>,
    reopened_at: Option<Instant>,
    reopen_after: Duration,
    reopens: u32,
}

/// A device for the capture and the encoder, made ahead (`prewarm`).
struct WarmDevice(ID3D11Device, ID3D11DeviceContext);
// Only moved from the thread that made it to the one that takes it, which
// is the same thread in the helper; D3D11 devices are free-threaded.
unsafe impl Send for WarmDevice {}
static WARM: Mutex<Option<WarmDevice>> = Mutex::new(None);

fn new_device() -> Result<(ID3D11Device, ID3D11DeviceContext), MediaError> {
    let (device, context) = DxgiCapture::create_d3d11_device()?;
    // The capture's worker threads and the encoder use the device.
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok((device, context))
}

/// Made ahead of the first window capture (the window capture helper while
/// it waits to be needed): the WinRT runtime and capture classes loaded and
/// a D3D11 device made, a few hundred ms of a window's start otherwise.
pub fn prewarm() {
    let began = Instant::now();
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let _ = GraphicsCaptureSession::IsSupported();
    match new_device() {
        Ok((d, c)) => {
            *WARM.lock().unwrap() = Some(WarmDevice(d, c));
            log::info!("Window capture made ready in {} ms", began.elapsed().as_millis());
        }
        Err(e) => log::warn!("Window capture: no device made ahead: {e}"),
    }
}

/// A PrintWindow picture: the window's visible frame within it (x, y, w,
/// h), and whether it is black and its hash.
struct PrintShot {
    crop: (u32, u32, u32, u32),
    hash: u64,
    black: bool,
}

/// At most this often once PrintWindow takes every picture (it costs the
/// application's UI thread a message and the CPU a copy).
const PRINT_INTERVAL: Duration = Duration::from_millis(33);
const FIRST_SHOTS_MS: [u64; 3] = [150, 450, 900];
/// Nothing new from the capture for this long: its session is opened again,
/// which gives the window's picture as it is now. A session can stop giving
/// pictures while the window changes (the NVIDIA app, a Chromium window,
/// after it shows another page); a window that keeps still costs one
/// picture each time, less and less often (up to REOPEN_AFTER_MAX).
const REOPEN_AFTER: Duration = Duration::from_secs(1);
const REOPEN_AFTER_MAX: Duration = Duration::from_secs(8);
const BLACK_CHECKS_MS: [u64; 3] = [0, 1000, 2000];

// The COM pointers are only used from the task that owns the capture; the
// pool is free-threaded and its callbacks only touch `Signals`.
unsafe impl Send for WgcWindowCapture {}
unsafe impl Sync for WgcWindowCapture {}

impl WgcWindowCapture {
    pub fn new() -> Result<Self, MediaError> {
        Ok(Self {
            hwnd: 0,
            display_id: String::new(),
            fps: 60,
            device: None,
            context: None,
            session: None,
            signals: Arc::new(Signals::default()),
            gpu_texture: None,
            width: 0,
            height: 0,
            started_size: None,
            have_frame: false,
            next_due: None,
            start_time: None,
            last_rect: None,
            frames_new: 0,
            base_texture: None,
            popups: Vec::new(),
            popup_scan_at: None,
            follow_size: false,
            print: None,
            print_mode: false,
            print_last: None,
            print_hash: None,
            first_shots: 0,
            black_checks: 0,
            staging: None,
            wgc_last_new: None,
            reopened_at: None,
            reopen_after: REOPEN_AFTER,
            reopens: 0,
        })
    }

    /// The captured window.
    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    /// New frames delivered since `start`.
    pub fn new_frames(&self) -> u64 {
        self.frames_new
    }

    fn open_session(&mut self) -> Result<(), MediaError> {
        let device = self.device.as_ref().ok_or(MediaError::CaptureNotStarted)?;
        self.session = Some(open_capture(device, self.hwnd, &self.signals)?);
        Ok(())
    }
}

/// A Windows.Graphics.Capture session of window `hwnd` on `device`, waking
/// `signals` when frames arrive or the window goes.
fn open_capture(device: &ID3D11Device, hwnd: isize, signals: &Arc<Signals>) -> Result<Session, MediaError> {
    {
        let err = |what: &str, e: windows::core::Error| {
            MediaError::CaptureError(format!("Window capture: {what} failed: {e}"))
        };

        let dxgi_device: IDXGIDevice = device.cast().map_err(|e| err("IDXGIDevice", e))?;
        let inspectable: IInspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .map_err(|e| err("CreateDirect3D11DeviceFromDXGIDevice", e))?;
        let winrt_device: IDirect3DDevice =
            inspectable.cast().map_err(|e| err("IDirect3DDevice", e))?;

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| err("IGraphicsCaptureItemInterop", e))?;
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForWindow(HWND(hwnd as *mut _)) }
                .map_err(|e| err("CreateForWindow", e))?;
        let size = item.Size().map_err(|e| err("item size", e))?;

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| err("CreateFreeThreaded", e))?;

        let arrived = signals.clone();
        let frame_arrived_token = pool
            .FrameArrived(&TypedEventHandler::new(move |_, _| {
                arrived.notify();
                Ok(())
            }))
            .map_err(|e| err("FrameArrived", e))?;
        let closing = signals.clone();
        let closed_token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                closing.closed.store(true, Ordering::Relaxed);
                closing.notify();
                Ok(())
            }))
            .map_err(|e| err("Closed", e))?;

        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| err("CreateCaptureSession", e))?;
        // The pointer goes to the viewer separately (host cursor messages).
        if let Err(e) = session.SetIsCursorCaptureEnabled(false) {
            log::debug!("Window capture: IsCursorCaptureEnabled not available: {e}");
        }
        // Windows 11 / Server 2022 and later: no yellow capture border.
        if let Err(e) = session.SetIsBorderRequired(false) {
            log::info!("Window capture: the capture border cannot be turned off here: {e}");
        }
        // Windows 11 24H2: frames as often as the window draws.
        if let Err(e) = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 10_000 }) {
            log::debug!("Window capture: MinUpdateInterval not available: {e}");
        }
        session.StartCapture().map_err(|e| err("StartCapture", e))?;

        Ok(Session {
            item,
            pool,
            session,
            winrt_device,
            pool_size: size,
            frame_arrived_token,
            closed_token,
        })
    }
}

/// A menu, list or tooltip the application opened over its window: a window
/// of its own, drawn into the window's picture where it is on the desktop.
///
/// Windows.Graphics.Capture does not take menu windows (CreateForWindow:
/// E_INVALIDARG), so they are copied from the screen with GDI: they are
/// small, open briefly, and always on top.
struct Popup {
    hwnd: isize,
    texture: Option<ID3D11Texture2D>,
    size: (u32, u32),
    /// Where it was copied from (left, top on the desktop).
    at: (i32, i32),
    /// Its last pixels' hash: copied again with the same pixels, it is not
    /// a new picture.
    pixels_hash: u64,
    /// Copying it from the screen is slow (a large one, a busy desktop):
    /// copied again only after this.
    next_grab: Option<Instant>,
}

/// A popup copied in more than this is copied at most every
/// `SLOW_POPUP_EVERY`.
const SLOW_POPUP_GRAB: Duration = Duration::from_millis(8);
const SLOW_POPUP_EVERY: Duration = Duration::from_millis(100);

/// The pixels of `rect` on the screen (BGRA, top row first).
fn grab_screen(rect: (i32, i32, i32, i32)) -> Option<Vec<u8>> {
    use windows::Win32::Graphics::Gdi::*;
    let (w, h) = (rect.2 - rect.0, rect.3 - rect.1);
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let mem = CreateCompatibleDC(Some(screen));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let result = match CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(dib) if !bits.is_null() => {
                let old = SelectObject(mem, dib.into());
                let ok = BitBlt(mem, 0, 0, w, h, Some(screen), rect.0, rect.1, SRCCOPY).is_ok();
                let data = ok.then(|| std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec());
                SelectObject(mem, old);
                let _ = DeleteObject(dib.into());
                data
            }
            _ => None,
        };
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        result
    }
}

fn is_cloaked(w: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe {
        DwmGetWindowAttribute(w, windows::Win32::Graphics::Dwm::DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4).is_ok()
            && cloaked != 0
    }
}

/// A layered window drawn with no opacity at all.
fn fully_transparent(w: HWND, ex: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetLayeredWindowAttributes, LWA_ALPHA, WS_EX_LAYERED};
    if ex & WS_EX_LAYERED.0 == 0 {
        return false;
    }
    let mut alpha = 255u8;
    let mut flags = Default::default();
    unsafe { GetLayeredWindowAttributes(w, None, Some(&mut alpha), Some(&mut flags)) }.is_ok()
        && flags & LWA_ALPHA == LWA_ALPHA
        && alpha == 0
}

/// A line about a popup for the log: its class, size and styles.
fn describe_window(w: isize) -> String {
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetWindowLongW, GWL_EXSTYLE, GWL_STYLE};
    let h = HWND(w as *mut _);
    let mut class = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut class) };
    let rect = window_frame_rect(w).map(|(l, t, r, b)| format!("{}x{} at {},{}", r - l, b - t, l, t)).unwrap_or_default();
    unsafe {
        format!(
            "{} {} style {:#x} ex {:#x}",
            String::from_utf16_lossy(&class[..n.max(0) as usize]),
            rect,
            GetWindowLongW(h, GWL_STYLE) as u32,
            GetWindowLongW(h, GWL_EXSTYLE) as u32
        )
    }
}

/// The process's visible popup windows (no title bar) over `content`.
fn popups_over(hwnd: isize, content: (i32, i32, i32, i32)) -> Vec<isize> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowLongW, GetWindowThreadProcessId, GWL_EXSTYLE, GWL_STYLE, WS_CAPTION, WS_DISABLED,
        WS_EX_TRANSPARENT, WS_POPUP,
    };
    struct Search {
        pid: u32,
        hwnd: isize,
        content: (i32, i32, i32, i32),
        found: Vec<isize>,
    }
    unsafe extern "system" fn each(w: HWND, lp: LPARAM) -> BOOL {
        let search = &mut *(lp.0 as *mut Search);
        if w.0 as isize == search.hwnd || !IsWindowVisible(w).as_bool() {
            return true.into();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, Some(&mut pid));
        if pid != search.pid {
            return true.into();
        }
        let style = GetWindowLongW(w, GWL_STYLE) as u32;
        if style & WS_POPUP.0 == 0 || style & WS_CAPTION.0 == WS_CAPTION.0 || style & WS_DISABLED.0 != 0 {
            return true.into();
        }
        // Not a menu: a click-through overlay, a window that is not shown
        // (cloaked, or fully see-through).
        let ex = GetWindowLongW(w, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TRANSPARENT.0 != 0 || is_cloaked(w) || fully_transparent(w, ex) {
            return true.into();
        }
        if let Some((l, t, r, b)) = window_frame_rect(w.0 as isize) {
            let c = search.content;
            let area = (r - l) as i64 * (b - t) as i64;
            let content_area = ((c.2 - c.0) as i64 * (c.3 - c.1) as i64).max(1);
            // As large as most of the window: a frame, shadow or overlay of
            // the application, not a menu over it.
            let menu_sized = area * 10 < content_area * 7;
            if r - l >= 4 && b - t >= 4 && menu_sized && l < c.2 && r > c.0 && t < c.3 && b > c.1 {
                search.found.push(w.0 as isize);
            }
        }
        true.into()
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
    if pid == 0 {
        return Vec::new();
    }
    let mut search = Search { pid, hwnd, content, found: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut search as *mut Search as isize));
    }
    // EnumWindows goes from the top: drawn bottom first.
    search.found.reverse();
    search.found
}

impl WgcWindowCapture {
    /// Follows the popups over the window; true when the set changed.
    fn scan_popups(&mut self) -> bool {
        if self.popup_scan_at.is_some_and(|t| t.elapsed() < Duration::from_millis(50)) {
            return false;
        }
        self.popup_scan_at = Some(Instant::now());
        let Some(content) = self.last_rect else { return false };
        let now = popups_over(self.hwnd, content);
        let before = self.popups.len();
        self.popups.retain(|p| now.contains(&p.hwnd));
        let mut changed = self.popups.len() != before;
        for hwnd in now {
            if !self.popups.iter().any(|p| p.hwnd == hwnd) {
                log::debug!("Window capture: popup over the window: {}", describe_window(hwnd));
                self.popups.push(Popup { hwnd, texture: None, size: (0, 0), at: (0, 0), pixels_hash: 0, next_grab: None });
                changed = true;
            }
        }
        changed
    }

    /// Copies the popups from the screen (they change as the pointer moves
    /// over them); true when one looks different (or moved).
    fn take_popup_frames(&mut self) -> bool {
        let (Some(device), Some(context)) = (self.device.clone(), self.context.clone()) else { return false };
        let mut any = false;
        for p in &mut self.popups {
            if p.next_grab.is_some_and(|at| Instant::now() < at) {
                continue;
            }
            let Some(rect) = window_frame_rect(p.hwnd) else { continue };
            let started = Instant::now();
            let Some(pixels) = grab_screen(rect) else { continue };
            let took = started.elapsed();
            if took > SLOW_POPUP_GRAB {
                if p.next_grab.is_none() {
                    log::info!("Window capture: a popup takes {} ms to copy: copied every {} ms", took.as_millis(), SLOW_POPUP_EVERY.as_millis());
                }
                p.next_grab = Some(Instant::now() + SLOW_POPUP_EVERY);
            } else {
                p.next_grab = None;
            }
            let hash = {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                pixels.hash(&mut hasher);
                hasher.finish()
            };
            let (w, h) = ((rect.2 - rect.0) as u32, (rect.3 - rect.1) as u32);
            if p.texture.is_some() && p.size == (w, h) && p.at == (rect.0, rect.1) && p.pixels_hash == hash {
                continue;
            }
            p.pixels_hash = hash;
            if p.texture.is_none() || p.size != (w, h) {
                let d = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut t = None;
                if unsafe { device.CreateTexture2D(&d, None, Some(&mut t)) }.is_err() {
                    continue;
                }
                p.texture = t;
                p.size = (w, h);
            }
            if let Some(tex) = &p.texture {
                unsafe { context.UpdateSubresource(tex, 0, None, pixels.as_ptr() as *const _, w * 4, 0) };
                p.at = (rect.0, rect.1);
                any = true;
            }
        }
        any
    }

    /// The picture sent: the window's, with its popups over it.
    fn compose(&mut self) {
        let (Some(context), Some(out), Some(base)) = (self.context.clone(), self.gpu_texture.clone(), self.base_texture.clone())
        else {
            return;
        };
        let origin = self.last_rect.map_or((0, 0), |r| (r.0, r.1));
        unsafe {
            context.CopyResource(&out, &base);
            for p in &self.popups {
                let Some(tex) = &p.texture else { continue };
                let (l, t) = p.at;
                let (mut x, mut y) = (l - origin.0, t - origin.1);
                let (mut sx, mut sy) = (0i32, 0i32);
                if x < 0 {
                    sx = -x;
                    x = 0;
                }
                if y < 0 {
                    sy = -y;
                    y = 0;
                }
                let w = (p.size.0 as i32 - sx).min(self.width as i32 - x);
                let h = (p.size.1 as i32 - sy).min(self.height as i32 - y);
                if w <= 0 || h <= 0 {
                    continue;
                }
                let b = D3D11_BOX {
                    left: sx as u32,
                    top: sy as u32,
                    front: 0,
                    right: (sx + w) as u32,
                    bottom: (sy + h) as u32,
                    back: 1,
                };
                context.CopySubresourceRegion(&out, 0, x as u32, y as u32, 0, tex, 0, Some(&b));
            }
            context.Flush();
        }
    }

    fn ensure_texture(&mut self, width: u32, height: u32) -> Result<(), MediaError> {
        if self.gpu_texture.is_some() && self.width == width && self.height == height {
            return Ok(());
        }
        let device = self.device.as_ref().ok_or(MediaError::CaptureNotStarted)?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| MediaError::CaptureError(format!("Window capture texture: {e}")))?;
        let mut base = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut base)) }
            .map_err(|e| MediaError::CaptureError(format!("Window capture texture: {e}")))?;
        self.gpu_texture = texture;
        self.base_texture = base;
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Takes the newest frame of the pool, if any, into `gpu_texture`.
    /// `Ok(true)` when a frame was copied.
    fn take_latest(&mut self) -> Result<bool, MediaError> {
        let err = |what: &str, e: windows::core::Error| {
            MediaError::CaptureError(format!("Window capture: {what} failed: {e}"))
        };
        let Some(session) = &self.session else {
            return Err(MediaError::CaptureNotStarted);
        };
        // Drain: only the newest frame is copied.
        let mut latest = None;
        while let Ok(frame) = session.pool.TryGetNextFrame() {
            if let Some(old) = latest.replace(frame) {
                let _ = old.Close();
            }
        }
        let Some(frame) = latest else {
            return Ok(false);
        };

        let content = frame.ContentSize().map_err(|e| err("ContentSize", e))?;
        let (cw, ch) = (content.Width.max(1) as u32, content.Height.max(1) as u32);
        // Only the client area: the viewer's own window frame stands in for
        // the window's title bar and borders.
        let (x, y, w, h) = client_crop(self.hwnd, cw, ch);
        // Encoders want even sizes.
        let (w, h) = ((w & !1).max(2), (h & !1).max(2));

        if content.Width != session.pool_size.Width || content.Height != session.pool_size.Height {
            // The window was resized: the pool follows (next frames come at
            // the new size).
            let device = session.winrt_device.clone();
            session
                .pool
                .Recreate(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, content)
                .map_err(|e| err("Recreate", e))?;
            if let Some(s) = self.session.as_mut() {
                s.pool_size = content;
            }
        }

        if let Err(e) = self.accept_size(w, h) {
            let _ = frame.Close();
            return Err(e);
        }

        self.ensure_texture(w, h)?;
        let surface = frame.Surface().map_err(|e| err("Surface", e))?;
        let access: IDirect3DDxgiInterfaceAccess =
            surface.cast().map_err(|e| err("IDirect3DDxgiInterfaceAccess", e))?;
        let texture: ID3D11Texture2D =
            unsafe { access.GetInterface() }.map_err(|e| err("GetInterface", e))?;
        let context = self.context.as_ref().ok_or(MediaError::CaptureNotStarted)?;
        let dst = self.base_texture.as_ref().ok_or(MediaError::CaptureNotStarted)?;
        let src_box = D3D11_BOX {
            left: x,
            top: y,
            front: 0,
            right: (x + w).min(cw),
            bottom: (y + h).min(ch),
            back: 1,
        };
        unsafe {
            context.CopySubresourceRegion(dst, 0, 0, 0, 0, &texture, 0, Some(&src_box));
            context.Flush();
        }
        let _ = frame.Close();
        Ok(true)
    }

    /// A picture of `w` x `h`: the stream's size, or a resize (followed, or
    /// `CaptureReinit`).
    fn accept_size(&mut self, w: u32, h: u32) -> Result<(), MediaError> {
        if self.follow_size {
            self.started_size = Some((w, h));
        }
        match self.started_size {
            Some(started) if started != (w, h) => {
                log::info!(
                    "Window capture: window resized {}x{} -> {}x{}: re-initialising",
                    started.0,
                    started.1,
                    w,
                    h
                );
                Err(MediaError::CaptureReinit)
            }
            Some(_) => Ok(()),
            None => {
                self.started_size = Some((w, h));
                Ok(())
            }
        }
    }

    /// The window drawn by PrintWindow, cropped as the capture's pictures
    /// are (its visible frame). None: it could not be drawn now.
    fn print_shot(&mut self) -> Option<PrintShot> {
        let frame = window_content_rect(self.hwnd)?;
        let grab = self.print.get_or_insert_with(PrintWindowGrabber::new).grab(self.hwnd)?;
        let (ww, wh) = (grab.window.2 - grab.window.0, grab.window.3 - grab.window.1);
        let x = (frame.0 - grab.window.0).clamp(0, ww - 2) as u32;
        let y = (frame.1 - grab.window.1).clamp(0, wh - 2) as u32;
        let w = (((frame.2 - frame.0).max(2) as u32).min(ww as u32 - x) & !1).max(2);
        let h = (((frame.3 - frame.1).max(2) as u32).min(wh as u32 - y) & !1).max(2);
        Some(PrintShot {
            crop: (x, y, w, h),
            hash: region_hash(grab.bits, grab.stride, x, y, w, h),
            black: region_is_black(grab.bits, grab.stride, x, y, w, h),
        })
    }

    /// The last PrintWindow picture into `base_texture`.
    fn upload_print(&mut self, crop: (u32, u32, u32, u32)) -> Result<(), MediaError> {
        let (x, y, w, h) = crop;
        self.accept_size(w, h)?;
        self.ensure_texture(w, h)?;
        let (Some(context), Some(base), Some((bits, stride))) =
            (self.context.as_ref(), self.base_texture.as_ref(), self.print.as_ref().and_then(|p| p.bits()))
        else {
            return Err(MediaError::CaptureNotStarted);
        };
        let at = y as usize * stride + x as usize * 4;
        if bits.len() < at + (h as usize - 1) * stride + w as usize * 4 {
            return Err(MediaError::CaptureError("PrintWindow picture smaller than its window".into()));
        }
        let dst = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        unsafe {
            context.UpdateSubresource(base, 0, Some(&dst), bits[at..].as_ptr() as *const _, stride as u32, 0);
        }
        Ok(())
    }

    /// Whether the capture's last picture (`base_texture`) is black.
    fn base_is_black(&mut self) -> bool {
        let (Some(device), Some(context), Some(base)) = (self.device.clone(), self.context.clone(), self.base_texture.clone())
        else {
            return false;
        };
        let (w, h) = (self.width, self.height);
        if w < 2 || h < 2 {
            return false;
        }
        let fits = self.staging.as_ref().is_some_and(|s| {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { s.GetDesc(&mut d) };
            (d.Width, d.Height) == (w, h)
        });
        if !fits {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut t = None;
            if unsafe { device.CreateTexture2D(&desc, None, Some(&mut t)) }.is_err() {
                return false;
            }
            self.staging = t;
        }
        let Some(staging) = self.staging.clone() else { return false };
        unsafe {
            context.CopyResource(&staging, &base);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).is_err() || mapped.pData.is_null() {
                return false;
            }
            let pitch = mapped.RowPitch as usize;
            let bits = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * h as usize);
            let black = region_is_black(bits, pitch, 0, 0, w, h);
            context.Unmap(&staging, 0);
            black
        }
    }

    /// From now on PrintWindow takes the window's pictures.
    fn switch_to_print(&mut self, shot: &PrintShot, why: &str) -> Result<(), MediaError> {
        log::info!(
            "Window {} \"{}\": {why}: its pictures are taken with PrintWindow from now on",
            self.hwnd,
            window_title(self.hwnd)
        );
        self.print_mode = true;
        self.print_hash = Some(shot.hash);
        self.print_last = Some(Instant::now());
        self.upload_print(shot.crop)
    }

    /// PrintWindow after the capture: the first picture while it has none
    /// (P2), and the switch when it fails the window (P1). `Ok(true)`: a new
    /// picture is in `base_texture`.
    fn check_capture(&mut self, wgc_new: bool) -> Result<bool, MediaError> {
        let now = Instant::now();
        let since_start = self.start_time.map_or(Duration::ZERO, |t| now - t);
        if self.print_mode {
            if self.print_last.is_some_and(|t| now - t < PRINT_INTERVAL) {
                return Ok(false);
            }
            self.print_last = Some(now);
            let Some(shot) = self.print_shot() else { return Ok(false) };
            if self.print_hash == Some(shot.hash) {
                return Ok(false);
            }
            self.print_hash = Some(shot.hash);
            self.upload_print(shot.crop)?;
            return Ok(true);
        }
        if !self.have_frame && !wgc_new {
            // Nothing from the capture yet: a picture to start with.
            let n = self.first_shots as usize;
            if n < FIRST_SHOTS_MS.len() && since_start >= Duration::from_millis(FIRST_SHOTS_MS[n]) {
                self.first_shots += 1;
                if let Some(shot) = self.print_shot().filter(|s| !s.black) {
                    log::info!("Window {}: no picture from the capture after {} ms: one from PrintWindow", self.hwnd, since_start.as_millis());
                    self.print_hash = Some(shot.hash);
                    self.upload_print(shot.crop)?;
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        // Black pictures in the first seconds while the window is not.
        let n = self.black_checks as usize;
        if wgc_new && n < BLACK_CHECKS_MS.len() && since_start >= Duration::from_millis(BLACK_CHECKS_MS[n]) {
            self.black_checks += 1;
            if self.base_is_black() {
                if let Some(shot) = self.print_shot().filter(|s| !s.black) {
                    self.switch_to_print(&shot, "Windows.Graphics.Capture gives black pictures")?;
                    return Ok(true);
                }
            }
        }
        // Not to PrintWindow when it only gives nothing new: a window that
        // keeps still gets no pictures, and PrintWindow's own may differ on
        // their own (the NVIDIA app: its frame changes, its content stays
        // black). The session is opened again instead.
        if wgc_new {
            // A picture of its own, not the first of a reopened session.
            if self.reopened_at.map_or(true, |t| now - t > Duration::from_millis(300)) {
                self.reopen_after = REOPEN_AFTER;
            }
            self.wgc_last_new = Some(now);
        } else if self.have_frame {
            let since = self.wgc_last_new.or(self.start_time).map_or(Duration::ZERO, |t| now - t);
            let since_reopen = self.reopened_at.map_or(Duration::MAX, |t| now - t);
            if since >= self.reopen_after && since_reopen >= self.reopen_after {
                self.reopens += 1;
                if self.reopens <= 3 || self.reopens % 100 == 0 {
                    log::info!(
                        "Window {}: nothing new from the capture for {} ms: its session opened again ({} times)",
                        self.hwnd,
                        since.as_millis(),
                        self.reopens
                    );
                }
                self.session = None;
                self.open_session()?;
                self.reopened_at = Some(now);
                self.reopen_after = (self.reopen_after * 2).min(REOPEN_AFTER_MAX);
            }
        }
        Ok(false)
    }

    fn frame(&self, is_new_frame: bool) -> CapturedFrame {
        CapturedFrame {
            buffer: GpuBuffer::D3D11Texture {
                texture: self
                    .gpu_texture
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |t| t.as_raw()),
                array_index: 0,
            },
            timestamp_us: self
                .start_time
                .map_or(0, |t| t.elapsed().as_micros() as u64),
            width: self.width,
            height: self.height,
            format: PixelFormat::BGRA,
            is_new_frame,
            cursor: None,
        }
    }

    /// Keeps the input mapping on the window's current rectangle.
    fn follow_window_rect(&mut self) {
        let Some(rect) = window_content_rect(self.hwnd).or_else(|| window_frame_rect(self.hwnd)) else {
            return;
        };
        if self.last_rect != Some(rect) {
            self.last_rect = Some(rect);
            crate::input::note_windows_display_rect(&self.display_id, rect);
        }
    }
}

#[async_trait::async_trait]
impl ScreenCapture for WgcWindowCapture {
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, MediaError> {
        if self.hwnd == 0 {
            return Ok(Vec::new());
        }
        let (l, t, r, b) = window_frame_rect(self.hwnd).unwrap_or_default();
        Ok(vec![DisplayInfo {
            id: self.display_id.clone(),
            name: window_title(self.hwnd),
            width: (r - l).max(0) as u32,
            height: (b - t).max(0) as u32,
            refresh_rate: 60.0,
            is_primary: false,
        }])
    }

    async fn start(&mut self, display_id: &str, config: &StreamConfig) -> Result<(), MediaError> {
        if self.session.is_some() {
            return Err(MediaError::CaptureAlreadyStarted);
        }
        let hwnd = parse_window_id(display_id).ok_or_else(|| {
            MediaError::CaptureError(format!("Not a window capture id: {display_id}"))
        })?;
        if !unsafe { IsWindow(Some(HWND(hwnd as *mut _))) }.as_bool() {
            return Err(MediaError::CaptureError(format!("No window {hwnd}")));
        }
        unsafe {
            // S_FALSE / RPC_E_CHANGED_MODE: already initialised on this thread.
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            // Also the case for SYSTEM (the agent service): CreateForWindow
            // then fails with E_OUTOFMEMORY, impersonating the user does not
            // help. Window capture runs in a helper with the user's token.
            return Err(MediaError::CaptureError(
                "Windows.Graphics.Capture is not supported in this process".into(),
            ));
        }

        self.hwnd = hwnd;
        self.display_id = display_id.to_string();
        self.fps = config.fps.max(1);
        self.signals = Arc::new(Signals::default());

        let began = Instant::now();
        if self.device.is_none() {
            // The one made ahead, unless lost since (a driver update).
            let warm = WARM.lock().unwrap().take().filter(|w| unsafe { w.0.GetDeviceRemovedReason() }.is_ok());
            let (device, context) = match warm {
                Some(WarmDevice(d, c)) => (d, c),
                None => new_device()?,
            };
            self.device = Some(device);
            self.context = Some(context);
        }
        let device_ms = began.elapsed().as_millis();
        self.open_session()?;
        let session_ms = began.elapsed().as_millis();

        self.started_size = None;
        self.have_frame = false;
        self.next_due = None;
        self.start_time = Some(Instant::now());
        self.frames_new = 0;
        // LUNARIS_WINDOW_PRINT=1: PrintWindow from the start (a window the
        // capture fails without it being told, and tests).
        self.print_mode = std::env::var("LUNARIS_WINDOW_PRINT").is_ok_and(|v| v == "1");
        self.print_last = None;
        self.print_hash = None;
        self.first_shots = 0;
        self.black_checks = 0;
        self.wgc_last_new = None;
        self.reopened_at = None;
        self.reopen_after = REOPEN_AFTER;
        self.reopens = 0;
        self.last_rect = None;
        self.follow_window_rect();

        // The first frame decides the stream size: wait for it here so that
        // the encoder is built with the window's size.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let signals = self.signals.clone();
            // Blocks this thread briefly, as the DXGI capture does.
            let woke = signals.wait(Instant::now() + Duration::from_millis(100));
            if woke && self.take_latest()? {
                self.have_frame = true;
                self.compose();
                break;
            }
            if self.signals.closed.load(Ordering::Relaxed) {
                return Err(MediaError::SourceClosed);
            }
            // Slow to give one (a window that does not draw, or one the
            // capture fails): PrintWindow's picture to start with.
            if self.check_capture(false)? {
                self.have_frame = true;
                self.compose();
                break;
            }
        }
        log::info!(
            "Window capture started: hwnd {} \"{}\" {}x{}{} in {} ms (device {} ms, session {} ms)",
            hwnd,
            window_title(hwnd),
            self.width,
            self.height,
            if self.have_frame { "" } else { " (no frame yet)" },
            began.elapsed().as_millis(),
            device_ms,
            session_ms - device_ms,
        );
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        if self.session.is_none() {
            return Err(MediaError::CaptureNotStarted);
        }
        let interval = Duration::from_nanos(1_000_000_000 / self.fps as u64);
        let now = Instant::now();
        let due = self.next_due.unwrap_or(now);
        // A new frame is taken as soon as it arrives, but no earlier than one
        // interval after the previous one; without one, the last frame is
        // repeated at the deadline.
        if due > now {
            tokio::time::sleep(due - now).await;
        }
        let signals = self.signals.clone();
        let wait_until = Instant::now() + interval;
        let woke = signals.wait(wait_until);

        if self.signals.closed.load(Ordering::Relaxed)
            || !unsafe { IsWindow(Some(HWND(self.hwnd as *mut _))) }.as_bool()
        {
            return Err(MediaError::SourceClosed);
        }

        let mut new = if woke && !self.print_mode {
            self.take_latest()?
        } else {
            if woke {
                // PrintWindow takes the pictures: the capture's are let go.
                if let Some(session) = &self.session {
                    while let Ok(frame) = session.pool.TryGetNextFrame() {
                        let _ = frame.Close();
                    }
                }
            }
            false
        };
        new = self.check_capture(new)? || (new && !self.print_mode);
        let now = Instant::now();
        self.next_due = Some((due + interval).max(now));
        self.follow_window_rect();
        // Menus and lists the application opened over the window.
        let popups_changed = self.scan_popups();
        let popup_frames = self.take_popup_frames();
        // A first picture is composed too (one that comes after `start`
        // gave up waiting would otherwise leave the sent texture empty).
        if new || (self.have_frame && (popups_changed || popup_frames)) {
            self.compose();
            new = true;
        }

        if new {
            self.have_frame = true;
            self.frames_new += 1;
        }
        if !self.have_frame {
            // Minimised from the start: nothing to show yet.
            return Ok(CapturedFrame {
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
            });
        }
        Ok(self.frame(new))
    }

    async fn stop(&mut self) -> Result<(), MediaError> {
        self.popups.clear();
        self.session = None;
        self.gpu_texture = None;
        self.base_texture = None;
        self.width = 0;
        self.height = 0;
        Ok(())
    }

    async fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.fps = fps.max(1);
        Ok(())
    }

    fn is_capturing(&self) -> bool {
        self.session.is_some()
    }

    fn paces_frames(&self) -> bool {
        true
    }

    fn stream_size(&self) -> Option<(u32, u32)> {
        (self.width > 0 && self.height > 0).then_some((self.width, self.height))
    }

    fn get_d3d11_device(&self) -> Option<(usize, usize)> {
        match (&self.device, &self.context) {
            (Some(d), Some(c)) => Some((d.as_raw() as usize, c.as_raw() as usize)),
            _ => None,
        }
    }
}

/// A visible, not minimised top-level window, for tests and listings.
pub fn window_is_capturable(hwnd: isize) -> bool {
    let h = HWND(hwnd as *mut _);
    unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() }
}

/// Whether `hwnd` is still a window.
pub fn window_exists(hwnd: isize) -> bool {
    unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() }
}

/// The visible windows of the desktop that takes input, top first, when
/// that is not the user's ("Default"): the secure desktop of a UAC prompt
/// (Winlogon). None on the user's desktop, or when it cannot be opened
/// (only SYSTEM may open Winlogon's).
fn secure_desktop_windows() -> Option<Vec<isize>> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HANDLE, LPARAM};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, EnumDesktopWindows, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_ACCESS_FLAGS,
        DESKTOP_CONTROL_FLAGS, DESKTOP_ENUMERATE, DESKTOP_READOBJECTS, UOI_NAME,
    };
    unsafe extern "system" fn each(w: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            if IsWindowVisible(w).as_bool() {
                (*(lp.0 as *mut Vec<isize>)).push(w.0 as isize);
            }
        }
        true.into()
    }
    unsafe {
        let desk = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_ENUMERATE.0),
        )
        .ok()?;
        let mut name = [0u16; 64];
        let named = GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(name.as_mut_ptr() as *mut _),
            std::mem::size_of_val(&name) as u32,
            None,
        )
        .is_ok();
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        let secure = named && !String::from_utf16_lossy(&name[..len]).eq_ignore_ascii_case("default");
        let mut windows = Vec::new();
        if secure {
            let _ = EnumDesktopWindows(Some(desk), Some(each), LPARAM(&mut windows as *mut Vec<isize> as isize));
        }
        let _ = CloseDesktop(desk);
        secure.then_some(windows)
    }
}

/// A prompt on the secure desktop (UAC's "Do you want to allow this app to
/// make changes"): its dialog, the top visible window smaller than its
/// monitor (behind it is the dimmed picture of the desktop, as large as the
/// monitor). None while the user's desktop takes input.
pub fn secure_desktop_prompt() -> Option<isize> {
    secure_desktop_windows()?.into_iter().find(|&w| {
        let Some((l, t, r, b)) = window_frame_rect(w) else { return false };
        let Some((ml, mt, mr, mb)) = monitor_of(w) else { return false };
        let (width, height) = (r - l, b - t);
        width >= 64 && height >= 64 && (width < mr - ml || height < mb - mt)
    })
}

/// Whether `hwnd` is a window of the secure desktop (a UAC prompt's).
/// Windows.Graphics.Capture and the helper (the user's) cannot see it: it
/// is captured from the screen, in this process (SYSTEM).
pub fn on_secure_desktop(hwnd: isize) -> bool {
    secure_desktop_windows().is_some_and(|w| w.contains(&hwnd))
}

/// The rectangle of the monitor `hwnd` covers when it is fullscreen: it
/// covers the whole monitor and has no caption (F11 in a browser, a
/// borderless or exclusive fullscreen game). A maximised window keeps its
/// caption (and leaves the taskbar), so it is not fullscreen.
pub fn fullscreen_monitor_rect(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GetWindowRect, GWL_STYLE, WS_CAPTION};
    let h = HWND(hwnd as *mut _);
    unsafe {
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return None;
        }
        let style = GetWindowLongW(h, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 == WS_CAPTION.0 {
            return None;
        }
        let mut wr = RECT::default();
        GetWindowRect(h, &mut wr).ok()?;
        let monitor = MonitorFromWindow(h, MONITOR_DEFAULTTONULL);
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let m = info.rcMonitor;
        (wr.left <= m.left && wr.top <= m.top && wr.right >= m.right && wr.bottom >= m.bottom)
            .then_some((m.left, m.top, m.right, m.bottom))
    }
}

// ---------------------------------------------------------------------------
// Windows that Windows.Graphics.Capture refuses.
// ---------------------------------------------------------------------------

/// A window captured on its own, as the capture helper uses it.
pub trait WindowSource: ScreenCapture + Send {
    /// The window's content on the desktop, for input (`window_content_rect`).
    fn input_rect(&self) -> Option<(i32, i32, i32, i32)>;
    /// Resizes are followed in place instead of re-initialising.
    fn set_follow_size(&mut self, on: bool);
}

impl WindowSource for WgcWindowCapture {
    fn input_rect(&self) -> Option<(i32, i32, i32, i32)> {
        self.last_rect
    }
    fn set_follow_size(&mut self, on: bool) {
        self.follow_size = on;
    }
}

/// Starts the capture of window `hwnd`: Windows.Graphics.Capture, or, for a
/// window it refuses (Windows 10 refuses dialogs and menus that another
/// window owns: CreateForWindow E_INVALIDARG), its part of the screen.
pub async fn start_window_source(hwnd: isize, fps: u32) -> Result<Box<dyn WindowSource>, MediaError> {
    let config = StreamConfig { fps, ..StreamConfig::default() };
    let id = format!("{WINDOW_ID_PREFIX}{hwnd}");
    let mut wgc = WgcWindowCapture::new()?;
    wgc.set_follow_size(true);
    match wgc.start(&id, &config).await {
        Ok(()) => Ok(Box::new(wgc)),
        Err(e) if e.to_string().contains("CreateForWindow") => {
            log::info!("Window {hwnd}: {e}; capturing its part of the screen instead");
            let mut region = RegionWindowCapture::new()?;
            region.set_follow_size(true);
            region.start(&id, &config).await?;
            Ok(Box::new(region))
        }
        Err(e) => Err(e),
    }
}

/// The monitor rectangle window `hwnd` is on.
fn monitor_of(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    unsafe {
        let monitor = MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(monitor, &mut info).as_bool().then(|| {
            let r = info.rcMonitor;
            (r.left, r.top, r.right, r.bottom)
        })
    }
}

/// A window's part of its monitor's picture (DXGI desktop duplication). What
/// covers the window is in it too, as are its menus: it is shown in front.
pub struct RegionWindowCapture {
    hwnd: isize,
    dxgi: DxgiCapture,
    monitor: (i32, i32, i32, i32),
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    started_size: Option<(u32, u32)>,
    follow_size: bool,
    last_rect: Option<(i32, i32, i32, i32)>,
    start_time: Option<Instant>,
    hidden_since: Option<Instant>,
}

unsafe impl Send for RegionWindowCapture {}
unsafe impl Sync for RegionWindowCapture {}

impl RegionWindowCapture {
    pub fn new() -> Result<Self, MediaError> {
        Ok(Self {
            hwnd: 0,
            dxgi: DxgiCapture::new()?,
            monitor: (0, 0, 0, 0),
            texture: None,
            width: 0,
            height: 0,
            started_size: None,
            follow_size: false,
            last_rect: None,
            start_time: None,
            hidden_since: None,
        })
    }

    /// Copies the window's part of `source` (the monitor's picture).
    fn copy_region(&mut self, source: *mut std::ffi::c_void) -> Result<bool, MediaError> {
        let Some(rect) = window_content_rect(self.hwnd) else { return Ok(false) };
        let (w, h) = (((rect.2 - rect.0).max(2) as u32) & !1, ((rect.3 - rect.1).max(2) as u32) & !1);
        if monitor_of(self.hwnd) != Some(self.monitor) {
            // Moved to another screen: started again there.
            return Err(MediaError::CaptureReinit);
        }
        if self.follow_size {
            self.started_size = Some((w, h));
        }
        match self.started_size {
            Some(s) if s != (w, h) => return Err(MediaError::CaptureReinit),
            None => self.started_size = Some((w, h)),
            _ => {}
        }
        let Some((dev, ctx)) = self.dxgi.get_d3d11_device() else { return Ok(false) };
        let (device_raw, context_raw) = (dev as *mut std::ffi::c_void, ctx as *mut std::ffi::c_void);
        let (Some(device), Some(context), Some(src)) = (unsafe {
            (
                ID3D11Device::from_raw_borrowed(&device_raw),
                ID3D11DeviceContext::from_raw_borrowed(&context_raw),
                ID3D11Texture2D::from_raw_borrowed(&source),
            )
        }) else {
            return Ok(false);
        };
        if self.texture.is_none() || (self.width, self.height) != (w, h) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut t = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut t)) }
                .map_err(|e| MediaError::CaptureError(format!("Window region texture: {e}")))?;
            self.texture = t;
            self.width = w;
            self.height = h;
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut desc) };
        // The part of the window on its monitor.
        let left = rect.0 - self.monitor.0;
        let top = rect.1 - self.monitor.1;
        let (sx, sy) = (left.max(0), top.max(0));
        let (dx, dy) = ((sx - left) as u32, (sy - top) as u32);
        let right = (left + w as i32).min(desc.Width as i32);
        let bottom = (top + h as i32).min(desc.Height as i32);
        if right > sx && bottom > sy {
            let b = D3D11_BOX { left: sx as u32, top: sy as u32, front: 0, right: right as u32, bottom: bottom as u32, back: 1 };
            if let Some(dst) = &self.texture {
                unsafe { context.CopySubresourceRegion(dst, 0, dx, dy, 0, src, 0, Some(&b)) };
            }
        }
        if self.last_rect != Some(rect) {
            self.last_rect = Some(rect);
        }
        Ok(true)
    }
}

impl WindowSource for RegionWindowCapture {
    fn input_rect(&self) -> Option<(i32, i32, i32, i32)> {
        self.last_rect
    }
    fn set_follow_size(&mut self, on: bool) {
        self.follow_size = on;
    }
}

#[async_trait::async_trait]
impl ScreenCapture for RegionWindowCapture {
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, MediaError> {
        Ok(Vec::new())
    }

    async fn start(&mut self, display_id: &str, config: &StreamConfig) -> Result<(), MediaError> {
        let hwnd = parse_window_id(display_id)
            .ok_or_else(|| MediaError::CaptureError(format!("Not a window capture id: {display_id}")))?;
        self.hwnd = hwnd;
        let monitor = monitor_of(hwnd).ok_or_else(|| MediaError::CaptureError("The window is on no screen".into()))?;
        let output = crate::capture::windows::dxgi_output_for_rect(monitor)
            .ok_or_else(|| MediaError::CaptureError("The window's screen has no DXGI output".into()))?;
        self.monitor = monitor;
        // Frames stay on the GPU (the region is copied there).
        std::env::set_var("LUNARIS_ZERO_COPY", "1");
        let monitor_config = StreamConfig {
            width: (monitor.2 - monitor.0) as u32,
            height: (monitor.3 - monitor.1) as u32,
            ..config.clone()
        };
        self.dxgi.start(&output, &monitor_config).await?;
        self.start_time = Some(Instant::now());
        self.started_size = None;
        // The first picture decides the size.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let frame = self.dxgi.next_frame().await?;
            if let GpuBuffer::D3D11Texture { texture, .. } = frame.buffer {
                if !texture.is_null() && self.copy_region(texture)? {
                    log::info!("Window {hwnd}: its screen region, {}x{}", self.width, self.height);
                    return Ok(());
                }
            }
        }
        Err(MediaError::CaptureError("The window's screen region gave no picture".into()))
    }

    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        if !unsafe { IsWindow(Some(HWND(self.hwnd as *mut _))) }.as_bool() {
            return Err(MediaError::SourceClosed);
        }
        // A dialog is hidden before it goes (and may never be destroyed).
        if unsafe { IsWindowVisible(HWND(self.hwnd as *mut _)) }.as_bool() {
            self.hidden_since = None;
        } else if self.hidden_since.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(500) {
            return Err(MediaError::SourceClosed);
        }
        let frame = self.dxgi.next_frame().await?;
        let mut new = false;
        if let GpuBuffer::D3D11Texture { texture, .. } = frame.buffer {
            if !texture.is_null() && frame.is_new_frame {
                new = self.copy_region(texture)?;
            }
        }
        Ok(CapturedFrame {
            buffer: GpuBuffer::D3D11Texture {
                texture: self.texture.as_ref().map_or(std::ptr::null_mut(), |t| t.as_raw()),
                array_index: 0,
            },
            timestamp_us: self.start_time.map_or(0, |t| t.elapsed().as_micros() as u64),
            width: self.width,
            height: self.height,
            format: PixelFormat::BGRA,
            is_new_frame: new,
            cursor: None,
        })
    }

    async fn stop(&mut self) -> Result<(), MediaError> {
        let _ = self.dxgi.stop().await;
        self.texture = None;
        Ok(())
    }

    async fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.dxgi.set_fps(fps).await
    }

    fn is_capturing(&self) -> bool {
        self.texture.is_some()
    }

    fn paces_frames(&self) -> bool {
        self.dxgi.paces_frames()
    }

    fn get_d3d11_device(&self) -> Option<(usize, usize)> {
        self.dxgi.get_d3d11_device()
    }

    fn stream_size(&self) -> Option<(u32, u32)> {
        (self.width > 0).then_some((self.width, self.height))
    }
}
