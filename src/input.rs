//! Input injection module for Linux (uinput + X11 XTest) and Windows (SendInput).
//! Stubs are provided for other platforms to prevent compile errors.

#[cfg(target_os = "linux")]
use x11::xlib;
#[cfg(target_os = "linux")]
use x11::xtest;

#[cfg(target_os = "linux")]
use evdev::uinput::VirtualDevice;
#[cfg(target_os = "linux")]
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, InputEvent, KeyCode, RelativeAxisCode, UinputAbsSetup,
};

#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::GetLastError;
#[cfg(target_os = "windows")]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_TYPE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};

#[cfg(target_os = "windows")]
/// Direct FFI binding to `IsUserAnAdmin` in shell32.dll. Avoids pulling in the
/// `Win32_UI_Shell` windows-rs feature just for one bool function.
extern "system" {
    fn IsUserAnAdmin() -> i32;
}

/// Absolute axis range of the virtual absolute mouse (same as inputtino,
/// the input library used by Sunshine/Wolf). The compositor maps the full
/// range onto the whole desktop; resolution must be non-zero for libinput.
#[cfg(target_os = "linux")]
const ABS_MAX_WIDTH: i32 = 19200;
#[cfg(target_os = "linux")]
const ABS_MAX_HEIGHT: i32 = 12000;
#[cfg(target_os = "linux")]
const ABS_RESOLUTION: i32 = 28;

/// Mouse buttons exposed by both virtual mice.
#[cfg(target_os = "linux")]
const MOUSE_BUTTONS: [KeyCode; 8] = [
    KeyCode::BTN_LEFT,
    KeyCode::BTN_RIGHT,
    KeyCode::BTN_MIDDLE,
    KeyCode::BTN_SIDE,
    KeyCode::BTN_EXTRA,
    KeyCode::BTN_FORWARD,
    KeyCode::BTN_BACK,
    KeyCode::BTN_TASK,
];

/// Virtual input devices created through `/dev/uinput`, modelled on
/// inputtino (Sunshine): a keyboard, a relative mouse with high-resolution
/// wheels, and an absolute mouse (ABS_X/ABS_Y + buttons — classified by udev
/// as a pointer, not a tablet). Works on every Wayland compositor because the
/// events enter through libinput like a physical device.
#[cfg(target_os = "linux")]
struct UinputInjector {
    out: UinputOut,
    /// Whether the last pointer motion was absolute. Buttons are emitted on
    /// the device that moved last so the compositor clicks where the pointer
    /// actually is (same rule as inputtino).
    last_absolute: std::sync::atomic::AtomicBool,
}

/// Where a [`UinputInjector`]'s events go.
#[cfg(target_os = "linux")]
enum UinputOut {
    /// Devices of this process.
    Local {
        mouse_rel: std::sync::Mutex<VirtualDevice>,
        mouse_abs: std::sync::Mutex<VirtualDevice>,
        keyboard: std::sync::Mutex<VirtualDevice>,
    },
    /// The capture service's devices, for the login screen (this user may
    /// not open `/dev/uinput` while the greeter has the seat).
    Service(crate::capture::drm_service::client::InputClient),
}

#[cfg(target_os = "linux")]
use crate::capture::drm_service::protocol::{InputDevice, WireInputEvent};

#[cfg(target_os = "linux")]
impl UinputInjector {
    /// Events for the login screen, sent to the capture service.
    fn through_service() -> Self {
        Self {
            out: UinputOut::Service(crate::capture::drm_service::client::InputClient::new()),
            last_absolute: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn new() -> Option<Self> {
        let log_err = |what: &str, e: std::io::Error| {
            log::warn!("uinput: {} failed: {} (is /dev/uinput writable? add the user to the 'input' group or install a udev rule)", what, e);
        };

        // 1. Keyboard device
        let mut kbd_keys = AttributeSet::new();
        for code in 1..=255 {
            kbd_keys.insert(KeyCode::new(code));
        }
        let keyboard = VirtualDevice::builder()
            .map_err(|e| log_err("open", e))
            .ok()?
            .name("Lunaris Keyboard passthrough")
            .with_keys(&kbd_keys)
            .ok()?
            .build()
            .map_err(|e| log_err("create keyboard", e))
            .ok()?;

        let mut buttons = AttributeSet::new();
        for b in MOUSE_BUTTONS {
            buttons.insert(b);
        }

        // 2. Relative mouse with high-resolution wheels
        let mut rel_axes = AttributeSet::new();
        rel_axes.insert(RelativeAxisCode::REL_X);
        rel_axes.insert(RelativeAxisCode::REL_Y);
        rel_axes.insert(RelativeAxisCode::REL_WHEEL);
        rel_axes.insert(RelativeAxisCode::REL_HWHEEL);
        rel_axes.insert(RelativeAxisCode::REL_WHEEL_HI_RES);
        rel_axes.insert(RelativeAxisCode::REL_HWHEEL_HI_RES);
        let mouse_rel = VirtualDevice::builder()
            .ok()?
            .name("Lunaris Mouse passthrough")
            .with_keys(&buttons)
            .ok()?
            .with_relative_axes(&rel_axes)
            .ok()?
            .build()
            .map_err(|e| log_err("create relative mouse", e))
            .ok()?;

        // 3. Absolute mouse: buttons + ABS_X/ABS_Y with a real resolution.
        //    No BTN_TOOL_PEN/BTN_TOUCH, otherwise libinput treats it as a
        //    tablet (and rejects it without proper tablet capabilities).
        let abs_x = UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_X,
            AbsInfo::new(0, 0, ABS_MAX_WIDTH, 1, 0, ABS_RESOLUTION),
        );
        let abs_y = UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_Y,
            AbsInfo::new(0, 0, ABS_MAX_HEIGHT, 1, 0, ABS_RESOLUTION),
        );
        let mouse_abs = VirtualDevice::builder()
            .ok()?
            .name("Lunaris Mouse passthrough (absolute)")
            .with_keys(&buttons)
            .ok()?
            .with_absolute_axis(&abs_x)
            .ok()?
            .with_absolute_axis(&abs_y)
            .ok()?
            .build()
            .map_err(|e| log_err("create absolute mouse", e))
            .ok()?;

        log::info!("uinput: created virtual keyboard, relative mouse and absolute mouse");
        Some(Self {
            out: UinputOut::Local {
                keyboard: std::sync::Mutex::new(keyboard),
                mouse_rel: std::sync::Mutex::new(mouse_rel),
                mouse_abs: std::sync::Mutex::new(mouse_abs),
            },
            last_absolute: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Emit `events` on `device`.
    fn send(&self, device: InputDevice, events: &[InputEvent]) {
        match &self.out {
            UinputOut::Local {
                mouse_rel,
                mouse_abs,
                keyboard,
            } => {
                let dev = match device {
                    InputDevice::Keyboard => keyboard,
                    InputDevice::RelativeMouse => mouse_rel,
                    InputDevice::AbsoluteMouse => mouse_abs,
                };
                if let Ok(mut dev) = dev.lock() {
                    if let Err(e) = dev.emit(events) {
                        log::debug!("uinput emit failed: {}", e);
                    }
                }
            }
            UinputOut::Service(client) => {
                let wire: Vec<WireInputEvent> = events
                    .iter()
                    .map(|e| WireInputEvent {
                        device,
                        kind: e.event_type().0,
                        code: e.code(),
                        value: e.value(),
                    })
                    .collect();
                client.send(&wire);
            }
        }
    }

    /// Device that should receive button events.
    fn pointer_device(&self) -> InputDevice {
        if self
            .last_absolute
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            InputDevice::AbsoluteMouse
        } else {
            InputDevice::RelativeMouse
        }
    }

    fn move_absolute(&self, abs_x: i32, abs_y: i32) {
        self.last_absolute
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.send(
            InputDevice::AbsoluteMouse,
            &[
                InputEvent::new(
                    evdev::EventType::ABSOLUTE.0,
                    AbsoluteAxisCode::ABS_X.0,
                    abs_x,
                ),
                InputEvent::new(
                    evdev::EventType::ABSOLUTE.0,
                    AbsoluteAxisCode::ABS_Y.0,
                    abs_y,
                ),
                InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0),
            ],
        );
    }

    /// Scroll by `notches` detents (positive = up/right), emitting both the
    /// high-resolution (120 per detent) and legacy wheel events.
    fn scroll(&self, horizontal: bool, notches: i32) {
        let (lo, hi) = if horizontal {
            (
                RelativeAxisCode::REL_HWHEEL,
                RelativeAxisCode::REL_HWHEEL_HI_RES,
            )
        } else {
            (
                RelativeAxisCode::REL_WHEEL,
                RelativeAxisCode::REL_WHEEL_HI_RES,
            )
        };
        self.send(
            InputDevice::RelativeMouse,
            &[
                InputEvent::new(evdev::EventType::RELATIVE.0, hi.0, notches * 120),
                InputEvent::new(evdev::EventType::RELATIVE.0, lo.0, notches),
                InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0),
            ],
        );
    }
}

/// The capture service's devices for the login screen: events an admitted
/// client sent (already checked, `WireInputEvent::is_valid`) go to a
/// keyboard and two mice of the service's own, like the agent's.
#[cfg(target_os = "linux")]
pub struct LoginScreenInput(UinputInjector);

#[cfg(target_os = "linux")]
impl LoginScreenInput {
    pub fn new() -> Option<Self> {
        UinputInjector::new().map(Self)
    }
}

#[cfg(target_os = "linux")]
impl crate::capture::drm_service::producer::InputSink for LoginScreenInput {
    fn emit(&mut self, events: &[WireInputEvent]) {
        for run in events.chunk_by(|a, b| a.device == b.device) {
            let evs: Vec<InputEvent> = run
                .iter()
                .filter(|e| e.is_valid())
                .map(|e| InputEvent::new(e.kind, e.code, e.value))
                .collect();
            if !evs.is_empty() {
                self.0.send(run[0].device, &evs);
            }
        }
    }
}

/// Where the last relative move put the pointer, and when (macOS, Windows).
/// A moment later the system may still report where it was before (moves
/// come up to 1000 times a second): a move counted from there was lost, and
/// the pointer fell behind the one the viewer draws.
#[cfg(any(target_os = "macos", target_os = "windows"))]
static FOLLOWED: std::sync::Mutex<Option<((f64, f64), std::time::Instant)>> = std::sync::Mutex::new(None);

/// How long a placed position is trusted over the one the system reports.
const FOLLOW_FOR: std::time::Duration = std::time::Duration::from_millis(100);

/// Where a relative move starts: where the last one put the pointer, if
/// that was a moment ago, else where the system says it is (`now`).
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) fn relative_start(now: (f64, f64)) -> (f64, f64) {
    followed_start(*FOLLOWED.lock().unwrap_or_else(|e| e.into_inner()), now, std::time::Instant::now())
}

#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
fn followed_start(
    last: Option<((f64, f64), std::time::Instant)>,
    now: (f64, f64),
    at: std::time::Instant,
) -> (f64, f64) {
    match last {
        Some((p, t)) if at.saturating_duration_since(t) < FOLLOW_FOR => p,
        _ => now,
    }
}

/// A relative move put the pointer at `p` (`None`: an absolute move did).
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) fn relative_placed(p: Option<(f64, f64)>) {
    *FOLLOWED.lock().unwrap_or_else(|e| e.into_inner()) = p.map(|p| (p, std::time::Instant::now()));
}

#[cfg(target_os = "windows")]
fn windows_cursor_shown() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO, CURSOR_SHOWING};
    let mut info = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
    // SAFETY: a CURSORINFO with its size set.
    unsafe { GetCursorInfo(&mut info).is_ok() && (info.flags.0 & CURSOR_SHOWING.0) != 0 }
}

/// How many of the desktop's pixels one stream pixel is, per display id
/// (the id its pipeline runs on, as given to `InputInjector::set_display`).
///
/// A locked pointer's moves come in the stream's pixels. A stream smaller
/// than what is captured (an X11 or Windows screen of 1920x1080 streamed at
/// the 1280x720 a viewer asked for) moved the desktop's pointer by as many
/// of its own pixels: two thirds of the way, and the pointer the viewer
/// draws and the host's drifted apart (2026-12-20). macOS streams the
/// source's own size and is left out.
static RELATIVE_SCALES: std::sync::Mutex<Vec<(String, (f64, f64))>> = std::sync::Mutex::new(Vec::new());
/// What scaled moves left over (less than a pixel), carried to the next one.
static RELATIVE_LEFT: std::sync::Mutex<(f64, f64)> = std::sync::Mutex::new((0.0, 0.0));

/// The pipeline of `display_id` captures `source` pixels and streams them
/// at `stream`; `None` when it ends.
pub fn set_relative_scale(display_id: &str, sizes: Option<((u32, u32), (u32, u32))>) {
    if cfg!(target_os = "macos") {
        return;
    }
    let Ok(mut scales) = RELATIVE_SCALES.lock() else { return };
    scales.retain(|(id, _)| id != display_id);
    if let Some(((sw, sh), (tw, th))) = sizes {
        if sw > 0 && sh > 0 && tw > 0 && th > 0 && (sw, sh) != (tw, th) {
            scales.push((display_id.to_string(), (sw as f64 / tw as f64, sh as f64 / th as f64)));
        }
    }
}

/// A relative move in stream pixels as the desktop's pixels of `display`
/// (or of the only stream running), the part of a pixel left over kept for
/// the next move.
pub fn scale_relative(display: Option<&str>, dx: i32, dy: i32) -> (i32, i32) {
    let scale = RELATIVE_SCALES.lock().ok().and_then(|scales| {
        display
            .and_then(|d| scales.iter().find(|(id, _)| id == d))
            .or_else(|| (scales.len() == 1).then(|| &scales[0]))
            .map(|(_, s)| *s)
    });
    let Some((fx, fy)) = scale else { return (dx, dy) };
    let Ok(mut left) = RELATIVE_LEFT.lock() else { return (dx, dy) };
    let x = dx as f64 * fx + left.0;
    let y = dy as f64 * fy + left.1;
    let (rx, ry) = (x.trunc(), y.trunc());
    *left = (x - rx, y - ry);
    (rx as i32, ry as i32)
}

/// The name KWin and libinput know the relative mouse by.
#[cfg(target_os = "linux")]
const RELATIVE_MOUSE_NAME: &str = "Lunaris Mouse passthrough";

/// A locked pointer's moves were already accelerated on the viewer's
/// computer (they are where its pointer went): KWin gave the relative uinput
/// mouse libinput's adaptive acceleration on top, so fast moves went further
/// and slow ones shorter than on the viewer's screen, and the pointer the
/// viewer draws and the host's drifted apart (2026-12-20, a KDE host). On
/// KDE the device is set to a flat profile without acceleration, one pixel a
/// count (KWin keeps it in kcminputrc for the next device of that name).
/// Mutter has no setting per device.
#[cfg(target_os = "linux")]
fn keep_relative_mouse_flat() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let _ = std::thread::Builder::new().name("lunaris-kwin-mouse".into()).spawn(|| {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
        rt.block_on(async {
            let Ok(conn) = zbus::Connection::session().await else { return };
            // KWin adds a new device a moment after it is made; one made
            // again (a capture service restarted) is a new one.
            let mut done = false;
            for round in 0..240u32 {
                match flatten_relative_mouse(&conn).await {
                    Ok(true) => done = true,
                    Ok(false) => {}
                    // No KWin: another desktop.
                    Err(_) if !done && round > 10 => return,
                    Err(_) => {}
                }
                tokio::time::sleep(std::time::Duration::from_millis(if done { 15_000 } else { 500 })).await;
            }
        });
        STARTED.store(false, std::sync::atomic::Ordering::Relaxed);
    });
}

/// Sets the relative mouse's KWin devices to the flat profile; whether one
/// was there.
#[cfg(target_os = "linux")]
async fn flatten_relative_mouse(conn: &zbus::Connection) -> zbus::Result<bool> {
    async fn proxy<'a>(conn: &zbus::Connection, path: String, interface: &'a str) -> zbus::Result<zbus::Proxy<'a>> {
        zbus::proxy::Builder::<zbus::Proxy<'a>>::new(conn)
            .destination("org.kde.KWin")
            .path(path)
            .interface(interface)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
    }
    let manager = proxy(conn, "/org/kde/KWin/InputDevice".into(), "org.kde.KWin.InputDeviceManager").await?;
    let names: Vec<String> = manager.get_property("devicesSysNames").await?;
    let mut found = false;
    for sys in names {
        let Ok(device) = proxy(conn, format!("/org/kde/KWin/InputDevice/{sys}"), "org.kde.KWin.InputDevice").await else {
            continue;
        };
        if device.get_property::<String>("name").await.ok().as_deref() != Some(RELATIVE_MOUSE_NAME) {
            continue;
        }
        found = true;
        let flat = device.get_property::<bool>("pointerAccelerationProfileFlat").await.unwrap_or(false);
        let accel = device.get_property::<f64>("pointerAcceleration").await.unwrap_or(1.0);
        if !flat || accel.abs() > 1e-6 {
            let a = device.set_property("pointerAccelerationProfileFlat", true).await;
            let b = device.set_property("pointerAcceleration", 0.0f64).await;
            match (a, b) {
                (Ok(()), Ok(())) => log::info!("KWin: {RELATIVE_MOUSE_NAME} ({sys}) set to a flat pointer profile (no acceleration)"),
                (a, b) => log::warn!("KWin: {RELATIVE_MOUSE_NAME} ({sys}): flat profile not set: {a:?} {b:?}"),
            }
        }
    }
    Ok(found)
}

/// A rectangle in desktop (compositor logical) coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenRegion {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl ScreenRegion {
    #[cfg(target_os = "linux")]
    fn union(self, other: ScreenRegion) -> ScreenRegion {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = (self.x + self.width).max(other.x + other.width);
        let y1 = (self.y + self.height).max(other.y + other.height);
        ScreenRegion {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        }
    }
}

/// Region of the desktop being streamed plus the desktop bounding box, used
/// to map client coordinates onto the absolute mouse (which spans the whole
/// desktop). Set by the capture backend once the streamed monitor is known.
#[cfg(target_os = "linux")]
static CAPTURE_MAPPING: std::sync::Mutex<Option<(ScreenRegion, ScreenRegion)>> =
    std::sync::Mutex::new(None);

/// The same, per display id the capture was started with (`"default"`,
/// `"kms:card2:HDMI-A-2"`...), for injectors told which display their
/// viewer watches ([`InputInjector::set_display`]): two viewers of two
/// monitors each move the pointer on their own one.
#[cfg(target_os = "linux")]
static CAPTURE_MAPPINGS: std::sync::Mutex<Vec<(String, (ScreenRegion, ScreenRegion))>> =
    std::sync::Mutex::new(Vec::new());

/// Where the last absolute move put the pointer, as a fraction of the
/// streamed region (0..1 each way), and when; cleared by a relative move.
/// The KMS capture learns the cursor's hotspot from it (the cursor plane
/// only says where the image's corner is: drm_service/client.rs).
#[cfg(target_os = "linux")]
static LAST_ABSOLUTE: std::sync::Mutex<Option<(f64, f64, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// Where the last absolute move put the pointer on the desktop, in pixels
/// (an application window's frame under it: the agent's apps.rs); cleared by
/// a relative move.
#[cfg(target_os = "linux")]
static DESKTOP_POINTER: std::sync::Mutex<Option<(i32, i32)>> = std::sync::Mutex::new(None);

/// The Ctrl, Alt and Shift keys held on the virtual keyboard (left/right
/// each), for `secure_attention`.
#[cfg(target_os = "linux")]
static HELD_MODIFIERS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether key `code` (evdev) pressed now would make Ctrl+Alt+Shift+Esc,
/// which is not sent: systemd-logind (v257+) takes it from every keyboard,
/// the virtual one included, as the secure attention key, and SDDM then
/// shows a new login screen on another VT in front of the desktop and its
/// lock screen: the agent's session turns inactive and loses the GPU (no
/// picture, no input; 2026-12-13, a viewer of a locked KDE desktop). A
/// modifier left down on the host by a viewer's own shortcut makes a plain
/// Esc that combination. Notes the modifiers on the way.
#[cfg(target_os = "linux")]
fn secure_attention(code: u16, is_press: bool) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let bit = match code {
        29 => 1,   // KEY_LEFTCTRL
        97 => 2,   // KEY_RIGHTCTRL
        56 => 4,   // KEY_LEFTALT
        100 => 8,  // KEY_RIGHTALT
        42 => 16,  // KEY_LEFTSHIFT
        54 => 32,  // KEY_RIGHTSHIFT
        _ => 0,
    };
    if bit != 0 {
        if is_press {
            HELD_MODIFIERS.fetch_or(bit, Relaxed);
        } else {
            HELD_MODIFIERS.fetch_and(!bit, Relaxed);
        }
        return false;
    }
    let held = HELD_MODIFIERS.load(Relaxed);
    let ctrl_alt = held & 3 != 0 && held & 12 != 0;
    if is_press && ctrl_alt && code == 1 && held & 48 != 0 {
        log::warn!("Ctrl+Alt+Shift+Esc not sent: logind's secure attention key opens a new login screen in front of the desktop");
        return true;
    }
    // Ctrl+Alt+F1..F12: the compositor switches to another VT (the login
    // screen's): the desktop turns inactive the same way.
    if is_press && ctrl_alt && matches!(code, 59..=68 | 87 | 88) {
        log::warn!("Ctrl+Alt+F{} not sent: it switches the host to another console", if code >= 87 { code - 76 } else { code - 58 });
        return true;
    }
    false
}

/// Whether the left button is held by the viewer now.
#[cfg(target_os = "linux")]
static LEFT_HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The pointer's place on the desktop, in pixels, after the last absolute
/// move of a streamed region whose place is known (`set_capture_region_for`).
#[cfg(target_os = "linux")]
pub fn desktop_pointer() -> Option<(i32, i32)> {
    DESKTOP_POINTER.lock().ok().and_then(|p| *p)
}

/// Whether the viewer holds the left button down now.
#[cfg(target_os = "linux")]
pub fn left_button_held() -> bool {
    LEFT_HELD.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(target_os = "linux")]
pub(crate) fn last_absolute_pointer() -> Option<(f64, f64, std::time::Instant)> {
    LAST_ABSOLUTE.lock().ok().and_then(|p| *p)
}

#[cfg(target_os = "linux")]
fn note_absolute_pointer(position: Option<(f64, f64)>) {
    if let Ok(mut p) = LAST_ABSOLUTE.lock() {
        *p = position.map(|(fx, fy)| (fx, fy, std::time::Instant::now()));
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn note_absolute_pointer_for_tests(position: Option<(f64, f64)>) {
    note_absolute_pointer(position);
}

/// The fraction of the streamed region a client position aims at: the
/// pixel's centre, so the compositor's floor() lands on (x, y).
#[cfg(target_os = "linux")]
fn aimed_fraction(x: i32, y: i32, ref_w: i32, ref_h: i32) -> (f64, f64) {
    (
        ((x as f64 + 0.5) / ref_w as f64).clamp(0.0, 1.0),
        ((y as f64 + 0.5) / ref_h as f64).clamp(0.0, 1.0),
    )
}

/// Tell the input layer which part of the desktop is being streamed (logical
/// coordinates, e.g. the portal stream position/size). Absolute pointer
/// events are then mapped onto that monitor, like Sunshine's touch port.
#[cfg(target_os = "linux")]
pub fn set_capture_region(target: ScreenRegion) {
    set_mapping(None, target, desktop_layout());
}

/// [`set_capture_region`] for the capture of display `display_id` (the id
/// it was started with): also what injectors set to that display use.
#[cfg(target_os = "linux")]
pub fn set_capture_region_for(display_id: &str, target: ScreenRegion) {
    set_mapping(Some(display_id), target, desktop_layout());
}

/// The same on macOS (points): an application window's place.
#[cfg(target_os = "macos")]
pub fn set_capture_region_for(display_id: &str, target: ScreenRegion) {
    log::info!("Input mapping of {display_id}: {target:?}");
    crate::input_macos::set_region_for(display_id, (target.x as f64, target.y as f64, target.width as f64, target.height as f64));
}

/// The pointer's place on the desktop (points).
#[cfg(target_os = "macos")]
pub fn desktop_pointer() -> Option<(i32, i32)> {
    Some(crate::input_macos::desktop_pointer())
}

/// Whether the left button is held down now.
#[cfg(target_os = "macos")]
pub fn left_button_held() -> bool {
    crate::input_macos::left_button_held()
}

#[cfg(target_os = "linux")]
fn set_mapping(display_id: Option<&str>, target: ScreenRegion, outputs: Vec<ScreenRegion>) {
    // The screens' (a window reaching past their edge does not make the
    // desktop larger: the pointer cannot go there); the streamed region when
    // no screen is known.
    let desktop = outputs.into_iter().reduce(|acc, r| acc.union(r)).unwrap_or(target);
    log::info!(
        "Input mapping{}: streamed region {:?} within desktop {:?}",
        display_id.map(|d| format!(" of {}", d)).unwrap_or_default(),
        target,
        desktop
    );
    if let Ok(mut m) = CAPTURE_MAPPING.lock() {
        *m = Some((target, desktop));
    }
    if let (Some(id), Ok(mut all)) = (display_id, CAPTURE_MAPPINGS.lock()) {
        all.retain(|(d, _)| d != id);
        all.push((id.to_string(), (target, desktop)));
    }
}

/// The mapping for an injector set to `display` (else the last capture's).
#[cfg(target_os = "linux")]
fn mapping_for(display: Option<&str>) -> Option<(ScreenRegion, ScreenRegion)> {
    let own = display.and_then(|id| {
        CAPTURE_MAPPINGS
            .lock()
            .ok()
            .and_then(|all| all.iter().find(|(d, _)| d == id).map(|(_, m)| *m))
    });
    own.or_else(|| CAPTURE_MAPPING.lock().ok().and_then(|m| *m))
}

/// Logical geometry of all enabled outputs. KDE's `kscreen-doctor` reports the
/// compositor's logical layout (scale-aware); `xrandr --listmonitors` (via
/// XWayland or X11) is the generic fallback.
#[cfg(target_os = "linux")]
fn desktop_layout() -> Vec<ScreenRegion> {
    // kscreen-doctor is KDE's on Wayland; in another desktop's session (X11,
    // GNOME) it can wait for a KScreen that never answers. GNOME's screens
    // are Mutter's (DisplayConfig); otherwise xrandr.
    let wayland = std::env::var("WAYLAND_DISPLAY").is_ok_and(|w| !w.is_empty());
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_ascii_uppercase();
    let regions = if !wayland {
        None
    } else if desktop.split(':').any(|d| d == "KDE") {
        kscreen_layout()
    } else if desktop.split(':').any(|d| d == "GNOME") {
        crate::capture::linux_gnome::monitors().map(|m| {
            m.into_iter()
                .map(|(x, y, w, h)| ScreenRegion { x, y, width: w as i32, height: h as i32 })
                .collect()
        })
    } else {
        None
    };
    match regions {
        Some(r) if !r.is_empty() => r,
        _ => xrandr_monitors(),
    }
}

#[cfg(target_os = "linux")]
fn kscreen_layout() -> Option<Vec<ScreenRegion>> {
    let out = std::process::Command::new("kscreen-doctor")
        .arg("-j")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // Minimal extraction without a JSON dependency: walk each output object.
    let mut regions = Vec::new();
    let outputs = text.split("\"outputs\"").nth(1)?;
    // Tiny scanner over the top-level `{...}` objects of the outputs array.
    let bytes = outputs.as_bytes();
    let mut depth = 0i32;
    let mut start = None;
    for (i, &c) in bytes.iter().enumerate() {
        match c {
            b'{' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s0) = start.take() {
                        if let Some(r) = parse_kscreen_output(&outputs[s0..=i]) {
                            regions.push(r);
                        }
                    }
                }
                if depth < 0 {
                    break;
                }
            }
            _ => {}
        }
    }
    Some(regions)
}

/// Extract `"<key>": <number>` from a JSON fragment.
#[cfg(target_os = "linux")]
fn json_number(fragment: &str, key: &str) -> Option<f64> {
    let pat = format!("\"{}\"", key);
    let idx = fragment.find(&pat)? + pat.len();
    let rest = fragment[idx..].trim_start().strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

#[cfg(target_os = "linux")]
fn json_object<'a>(fragment: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{}\"", key);
    let idx = fragment.find(&pat)? + pat.len();
    let rest = &fragment[idx..];
    let open = rest.find('{')?;
    let close = rest[open..].find('}')? + open;
    Some(&rest[open..=close])
}

#[cfg(target_os = "linux")]
fn parse_kscreen_output(obj: &str) -> Option<ScreenRegion> {
    if !obj.contains("\"enabled\": true") && !obj.contains("\"enabled\":true") {
        return None;
    }
    // A replicating (mirrored) output shows its source's content; KDE keeps a
    // stale `pos` for it, which would wrongly widen the desktop (e.g. two
    // mirrored 1920x1080 screens reported as 3840x1080).
    if json_number(obj, "replicationSource").is_some_and(|src| src != 0.0) {
        return None;
    }
    let pos = json_object(obj, "pos")?;
    let size = json_object(obj, "size")?;
    let scale = json_number(obj, "scale")
        .filter(|s| *s > 0.0)
        .unwrap_or(1.0);
    let rotation = json_number(obj, "rotation").unwrap_or(1.0) as i32;
    let (mut w, mut h) = (json_number(size, "width")?, json_number(size, "height")?);
    if rotation == 2 || rotation == 8 {
        std::mem::swap(&mut w, &mut h);
    }
    Some(ScreenRegion {
        x: json_number(pos, "x")? as i32,
        y: json_number(pos, "y")? as i32,
        width: (w / scale).round() as i32,
        height: (h / scale).round() as i32,
    })
}

#[cfg(target_os = "linux")]
fn xrandr_monitors() -> Vec<ScreenRegion> {
    let Ok(out) = std::process::Command::new("xrandr")
        .arg("--listmonitors")
        .output()
    else {
        return Vec::new();
    };
    // Lines look like: " 0: +*DP-2 1920/527x1080/296+0+0  DP-2"
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter_map(|line| {
            let geom = line.split_whitespace().nth(2)?;
            let (w, rest) = geom.split_once('/')?;
            let (_, rest) = rest.split_once('x')?;
            let (h, rest) = rest.split_once('/')?;
            let mut parts = rest.split('+').skip(1);
            Some(ScreenRegion {
                x: parts.next()?.parse().ok()?,
                y: parts.next()?.parse().ok()?,
                width: w.parse().ok()?,
                height: h.parse().ok()?,
            })
        })
        .collect()
}

/// Map client coordinates (`x`/`y` within `ref_w`×`ref_h`) to the absolute
/// mouse axis range, honouring the streamed region inside the desktop.
#[cfg(target_os = "linux")]
fn map_to_abs_axes(display: Option<&str>, x: i32, y: i32, ref_w: i32, ref_h: i32) -> (i32, i32) {
    let mapping = mapping_for(display);
    // Not held to the streamed monitor: a viewer dragging past the edge of
    // the picture (a window to another monitor) carries the pointer on into
    // the next one. Held to the desktop below.
    let (fx, fy) = (
        (x as f64 + 0.5) / ref_w as f64,
        (y as f64 + 0.5) / ref_h as f64,
    );
    let (nx, ny) = match mapping {
        Some((target, desktop)) if desktop.width > 0 && desktop.height > 0 => (
            (target.x - desktop.x) as f64 / desktop.width as f64
                + fx * target.width as f64 / desktop.width as f64,
            (target.y - desktop.y) as f64 / desktop.height as f64
                + fy * target.height as f64 / desktop.height as f64,
        ),
        _ => (fx, fy),
    };
    if let Ok(mut p) = DESKTOP_POINTER.lock() {
        *p = mapping.filter(|(_, d)| d.width > 0 && d.height > 0).map(|(_, d)| {
            (
                d.x + (nx.clamp(0.0, 1.0) * d.width as f64) as i32,
                d.y + (ny.clamp(0.0, 1.0) * d.height as f64) as i32,
            )
        });
    }
    (
        (nx.clamp(0.0, 1.0) * ABS_MAX_WIDTH as f64).round() as i32,
        (ny.clamp(0.0, 1.0) * ABS_MAX_HEIGHT as f64).round() as i32,
    )
}

#[cfg(target_os = "linux")]
struct MonitorGeometry {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[cfg(target_os = "linux")]
fn get_primary_monitor_geometry() -> Option<MonitorGeometry> {
    let output = std::process::Command::new("xrandr")
        .arg("--query")
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);

    let mut first_connected = None;

    for line in stdout.lines() {
        if !line.starts_with(' ') && line.contains(" connected") {
            let is_primary = line.contains(" primary");
            let parts: Vec<&str> = line.split_whitespace().collect();
            for part in parts {
                if part.contains('x') && part.contains('+') {
                    let subparts: Vec<&str> = part.split('+').collect();
                    if subparts.len() >= 3 {
                        let mut res_parts = subparts[0].split('x');
                        let w: i32 = res_parts.next()?.parse().ok()?;
                        let h: i32 = res_parts.next()?.parse().ok()?;
                        let x: i32 = subparts[1].parse().ok()?;
                        let y: i32 = subparts[2].parse().ok()?;

                        let geom = MonitorGeometry {
                            x,
                            y,
                            width: w,
                            height: h,
                        };
                        if is_primary {
                            return Some(geom);
                        }
                        if first_connected.is_none() {
                            first_connected = Some(geom);
                        }
                    }
                }
            }
        }
    }
    first_connected
}

#[cfg(target_os = "linux")]
struct X11Backend {
    display: *mut xlib::Display,
    screen: libc::c_int,
    monitor_x: i32,
    monitor_y: i32,
    monitor_width: i32,
    monitor_height: i32,
    /// Keycodes without keysyms, borrowed to type characters the keyboard
    /// layout doesn't have (é, ệ, emoji…), like xdotool does.
    spare_keys: std::sync::Mutex<SpareKeys>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct SpareKeys {
    /// None until looked up.
    codes: Option<Vec<u8>>,
    next: usize,
}

#[cfg(target_os = "linux")]
enum Backend {
    Uinput(UinputInjector),
    X11(X11Backend),
}

/// A lock key whose state [`InputInjector::lock_state`] reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockKey {
    Caps,
    Num,
}

/// The state of a lock key as the keyboards' LEDs under `dir` show it:
/// `None` without such an LED, or when they do not agree.
#[cfg(target_os = "linux")]
fn led_state_from_sysfs(dir: &std::path::Path, lock: LockKey) -> Option<bool> {
    let suffix = match lock {
        LockKey::Caps => "::capslock",
        LockKey::Num => "::numlock",
    };
    let mut state = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        if !entry.file_name().to_string_lossy().ends_with(suffix) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path().join("brightness")) else {
            continue;
        };
        let on = text.trim().parse::<u32>().ok()? > 0;
        match state {
            None => state = Some(on),
            Some(previous) if previous != on => return None,
            Some(_) => {}
        }
    }
    state
}

/// The part of the desktop the running (or last) capture streams, in the
/// compositor's logical coordinates; `None` before any capture said so.
#[cfg(target_os = "linux")]
pub fn capture_region() -> Option<ScreenRegion> {
    CAPTURE_MAPPING
        .lock()
        .ok()
        .and_then(|m| m.map(|(target, _)| target))
}

/// The enabled outputs of the desktop in logical coordinates (KDE's
/// `kscreen-doctor`, else `xrandr`): what there is to know about the
/// monitors where the capture backend cannot list them (Wayland portal).
#[cfg(target_os = "linux")]
pub fn desktop_outputs() -> Vec<ScreenRegion> {
    desktop_layout()
}

/// Logical geometry of the enabled output called `name` (the connector name,
/// e.g. "DP-2"), from `kscreen-doctor -j` or `xrandr --listmonitors`. Used by
/// capture backends that know which output they stream but not where the
/// compositor placed it (KMS).
#[cfg(target_os = "linux")]
pub fn desktop_output_named(name: &str) -> Option<ScreenRegion> {
    if let Ok(out) = std::process::Command::new("kscreen-doctor")
        .arg("-j")
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(region) = kscreen_output_named(&text, name) {
                return Some(region);
            }
        }
    }
    let out = std::process::Command::new("xrandr")
        .arg("--listmonitors")
        .output()
        .ok()?;
    xrandr_monitor_named(&String::from_utf8_lossy(&out.stdout), name)
}

/// Top-level `"<key>": "<string>"` of a JSON object (nested objects/arrays
/// skipped, so a mode's "name" is not mistaken for the output's).
#[cfg(target_os = "linux")]
fn json_top_level_string(obj: &str, key: &str) -> Option<String> {
    let bytes = obj.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    let mut last_string: Option<(usize, usize, i32)> = None;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            b'"' => {
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && bytes[j] != b'"' {
                    if bytes[j] == b'\\' {
                        j += 1;
                    }
                    j += 1;
                }
                if j >= bytes.len() {
                    return None;
                }
                // A value right after `"key":` at depth 1.
                if let Some((ks, ke, kd)) = last_string.take() {
                    if kd == 1 && depth == 1 && &obj[ks..ke] == key {
                        let between = &obj[ke + 1..i];
                        if between.trim() == ":" {
                            return Some(obj[start..j].to_string());
                        }
                    }
                }
                last_string = Some((start, j, depth));
                i = j;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(target_os = "linux")]
fn kscreen_output_named(text: &str, name: &str) -> Option<ScreenRegion> {
    let outputs = text.split("\"outputs\"").nth(1)?;
    let bytes = outputs.as_bytes();
    let (mut depth, mut start) = (0i32, None);
    for (i, &c) in bytes.iter().enumerate() {
        match c {
            b'{' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s0) = start.take() {
                        let obj = &outputs[s0..=i];
                        if json_top_level_string(obj, "name").as_deref() == Some(name) {
                            return parse_kscreen_output(obj);
                        }
                    }
                }
                if depth < 0 {
                    break;
                }
            }
            _ => {}
        }
    }
    None
}

/// `xrandr --listmonitors` line for `name` (" 0: +*DP-2 1920/527x1080/296+0+0  DP-2").
#[cfg(target_os = "linux")]
fn xrandr_monitor_named(text: &str, name: &str) -> Option<ScreenRegion> {
    text.lines().skip(1).find_map(|line| {
        if line.split_whitespace().last()? != name {
            return None;
        }
        let geom = line.split_whitespace().nth(2)?;
        let (w, rest) = geom.split_once('/')?;
        let (_, rest) = rest.split_once('x')?;
        let (h, rest) = rest.split_once('/')?;
        let mut parts = rest.split('+').skip(1);
        Some(ScreenRegion {
            x: parts.next()?.parse().ok()?,
            y: parts.next()?.parse().ok()?,
            width: w.parse().ok()?,
            height: h.parse().ok()?,
        })
    })
}

/// The pixel an absolute `SendInput` coordinate (0..=65535) lands on, along
/// a screen axis starting at `origin` that is `size` pixels long: how Windows
/// maps it. Taken with the same `GetSystemMetrics` values the cursor calls
/// see, the result is in the cursor's own units, whatever the DPI scaling
/// and whichever monitor the move went to.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn absolute_to_pixel(a: i32, origin: i32, size: i32) -> i32 {
    let span = (size as i64 - 1).max(0);
    origin + ((a.clamp(0, 65535) as i64 * span + 32767) / 65535) as i32
}

/// Whether the pointer did not get where a move sent it (more than a pixel
/// away: the 0..65535 scale of `SendInput` rounds).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn missed(now: (i32, i32), target: (i32, i32)) -> bool {
    (now.0 - target.0).abs() > 1 || (now.1 - target.1).abs() > 1
}

#[cfg(target_os = "windows")]
/// Whether the pointer has been placed with `SetCursorPos` since the agent
/// started (logged once).
static PLACED_POINTER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "windows")]
/// Puts the pointer at `target` with `SetCursorPos` when a `SendInput` move
/// did not take it there. Some anti-cheats (Riot Vanguard, in a League of
/// Legends match) let clicks through but drop injected moves: a relative
/// move fails with ERROR_INVALID_PARAMETER and an absolute one is accepted
/// and ignored, while `SetCursorPos` still moves the pointer the game reads
/// (measured on Windows 11, 2026-11-23). Elsewhere the move has landed and
/// nothing more is done.
fn place_pointer_if_missed(target: (i32, i32)) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};
    let mut now = POINT::default();
    // SAFETY: plain user32 calls with a valid out pointer.
    unsafe {
        if GetCursorPos(&mut now).is_err() || !missed((now.x, now.y), target) {
            return;
        }
        if SetCursorPos(target.0, target.1).is_ok() && !PLACED_POINTER.swap(true, Ordering::Relaxed)
        {
            log::info!(
                "A pointer move was dropped (an anti-cheat filters injected moves?): \
                 the pointer is placed with SetCursorPos while that lasts (logged once)"
            );
        }
    }
}

/// A cross-platform input injector helper.
pub struct InputInjector {
    #[cfg(target_os = "linux")]
    backend: Backend,
    /// While the login screen shows: input through the capture service.
    #[cfg(target_os = "linux")]
    login_screen: Option<Backend>,
    /// The display the viewer watches ([`InputInjector::set_display`]).
    #[cfg(target_os = "linux")]
    display: std::sync::Mutex<Option<String>>,
    /// The display the viewer watches ([`InputInjector::set_display`]).
    #[cfg(target_os = "windows")]
    display: std::sync::Mutex<Option<String>>,
    /// Quartz events (input_macos.rs).
    #[cfg(target_os = "macos")]
    mac: crate::input_macos::MacInput,
    /// The display the viewer watches ([`InputInjector::set_display`]).
    #[cfg(target_os = "macos")]
    display: std::sync::Mutex<Option<String>>,
}

/// Where each captured display lies on the Windows desktop (`rcMonitor`,
/// the same coordinates as `SM_XVIRTUALSCREEN`), per display id the capture
/// was started with. Absolute moves without `MOUSEEVENTF_VIRTUALDESK` span
/// only the primary monitor, so a viewer of a second one pointed on the
/// first.
#[cfg(target_os = "windows")]
static WINDOWS_DISPLAY_RECTS: std::sync::Mutex<Vec<(String, (i32, i32, i32, i32))>> =
    std::sync::Mutex::new(Vec::new());

/// Display `id`'s rectangle (left, top, right, bottom) on the desktop, once
/// its capture has started.
#[cfg(target_os = "windows")]
pub(crate) fn windows_display_rect(id: &str) -> Option<(i32, i32, i32, i32)> {
    WINDOWS_DISPLAY_RECTS.lock().ok().and_then(|rects| rects.iter().find(|(known, _)| known == id).map(|(_, r)| *r))
}

/// Records display `id`'s rectangle (left, top, right, bottom) on the desktop.
#[cfg(target_os = "windows")]
pub(crate) fn note_windows_display_rect(id: &str, rect: (i32, i32, i32, i32)) {
    if let Ok(mut rects) = WINDOWS_DISPLAY_RECTS.lock() {
        rects.retain(|(known, _)| known != id);
        rects.push((id.to_string(), rect));
    }
}

/// `MOUSEEVENTF_VIRTUALDESK` coordinates (0..=65535 over the virtual
/// desktop) of client position (x, y) in a `reference` sized picture of the
/// monitor at `rect`. Positions past the picture's edge go on past the
/// monitor's (a drag onto the next monitor), held to the desktop.
#[cfg(any(target_os = "windows", test))]
fn virtual_desk_coords(
    x: i32,
    y: i32,
    reference: (i32, i32),
    rect: (i32, i32, i32, i32),
    desk: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (left, top, right, bottom) = rect;
    let (vx, vy, vw, vh) = desk;
    let px = left as i64 + (x as i64 * (right - left) as i64) / reference.0 as i64;
    let py = top as i64 + (y as i64 * (bottom - top) as i64) / reference.1 as i64;
    let scale = |p: i64, origin: i32, size: i32| -> i32 {
        let span = (size as i64 - 1).max(1);
        let rel = (p - origin as i64).clamp(0, span);
        ((rel * 65535 + span / 2) / span) as i32
    };
    (scale(px, vx, vw), scale(py, vy, vh))
}

#[cfg(target_os = "windows")]
/// Timestamp of last UIPI-access-denied log line (milliseconds since epoch),
/// used to rate-limit the warning to once every ~5 seconds instead of
/// thousands of times per second while an elevated window is in focus.
static LAST_UIPI_WARN_MS: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "windows")]
// Desktop handle value that the last `sync_thread_desktop()` of this thread
// returned. Port of `thread_local HDESK _lastKnownInputDesktop`
// (Sunshine-v0.23.1/input.cpp:33). Each of the input threads has its own, as
// the desktop is attached per thread.
thread_local! {
    static LAST_KNOWN_INPUT_DESKTOP: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(target_os = "windows")]
/// Wrap `SendInput` with error checking and input desktop switching. Returns
/// the same value as `SendInput` (count of successfully inserted events).
///
/// Port of `send_input` (Sunshine-v0.23.1/input.cpp:468-483): when `SendInput`
/// inserts fewer events than given (it does so when the desktop that receives
/// input is not the one of the calling thread: UAC prompt, lock screen), the
/// thread is attached to the input desktop (`sync_thread_desktop`, :476) and,
/// when that desktop is not the one of the last attempt (:477-478), the call is
/// repeated (`goto retry`, :473 and :479). Adaptation: Sunshine sends one `INPUT` per
/// call, here a slice is sent and "failed" means fewer events than given.
///
/// When it still fails, logs a rate-limited diagnostic (Sunshine: "Couldn't
/// send input", :481): with no desktop change to blame it is nearly always UIPI,
/// when a privileged window (Task Manager) has focus and blocks input from a
/// non-admin process.
unsafe fn send_input_checked(inputs: &[INPUT], cb_size: i32) -> u32 {
    let mut ret;
    loop {
        ret = SendInput(inputs, cb_size);
        if ret as usize == inputs.len() {
            break;
        }
        let desk = crate::win_desktop::sync_thread_desktop();
        if LAST_KNOWN_INPUT_DESKTOP.with(|d| d.get()) != desk {
            LAST_KNOWN_INPUT_DESKTOP.with(|d| d.set(desk));
            continue;
        }
        break;
    }
    if ret == 0 {
        let err = GetLastError();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let last = LAST_UIPI_WARN_MS.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last) > 5000 {
            LAST_UIPI_WARN_MS.store(now_ms, Ordering::Relaxed);
            if err.0 == 87 {
                // ERROR_INVALID_PARAMETER for a well-formed event: an
                // anti-cheat refusing injected input (see place_pointer_if_missed).
                log::warn!("SendInput refused the input (Win32 error 87): an anti-cheat filters injected input");
            } else {
                log::warn!(
                    "SendInput blocked (Win32 error {}). This usually means an \
                     elevated window (e.g. Task Manager, UAC) is in focus and \
                     UIPI is preventing non-admin input injection. To fix, \
                     restart the Lunaris agent as Administrator.",
                    err.0
                );
            }
        }
    }
    ret
}

// SAFETY: input injection backends are safe to send between threads when wrapped
// and synchronized (e.g. by using a Mutex in the calling/owning task).
unsafe impl Send for InputInjector {}
unsafe impl Sync for InputInjector {}

/// The capture service's input, when it is installed (see
/// [`InputInjector::active_backend`]).
#[cfg(target_os = "linux")]
fn login_screen_backend() -> Option<Backend> {
    crate::capture::drm_service::socket_path()
        .exists()
        .then(|| Backend::Uinput(UinputInjector::through_service()))
}

impl InputInjector {
    /// Where input goes now: through the capture service while the login
    /// screen (another X server or compositor, which this process cannot
    /// reach) shows, else this session's backend.
    #[cfg(target_os = "linux")]
    fn active_backend(&self) -> &Backend {
        if let Some(login) = &self.login_screen {
            if crate::capture::login_screen_shown() {
                return login;
            }
        }
        &self.backend
    }

    /// Absolute moves go to display `display_id` (the id its capture was
    /// started with) rather than to whichever display was captured last:
    /// each viewer of a different monitor points on its own one.
    pub fn set_display(&self, display_id: &str) {
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        if let Ok(mut d) = self.display.lock() {
            *d = Some(display_id.to_string());
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        let _ = display_id;
    }

    /// The display id given to [`set_display`](Self::set_display).
    pub fn display(&self) -> Option<String> {
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            return self.display.lock().ok().and_then(|d| d.clone());
        }
        #[allow(unreachable_code)]
        None
    }

    /// Creates a new InputInjector.
    pub fn new() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            let is_wayland = std::env::var("XDG_SESSION_TYPE").unwrap_or_default() == "wayland";

            // On Wayland, X11 XTest events go through XWayland and cannot
            // reach native Wayland windows — they silently fail. Prefer
            // uinput (kernel-level evdev injection) which works everywhere.
            // On X11, prefer XTest for lower latency and better compositor
            // integration (uinput devices may be ignored by some WMs).
            if is_wayland {
                if let Some(uinput) = UinputInjector::new() {
                    log::info!("InputInjector: initialized uinput backend (Wayland)");
                    keep_relative_mouse_flat();
                    return Some(Self {
                        backend: Backend::Uinput(uinput),
                        login_screen: login_screen_backend(),
                        display: std::sync::Mutex::new(None),
                    });
                }
                log::warn!("InputInjector: uinput unavailable on Wayland, falling back to X11 XTest (may not reach native Wayland windows)");
            }

            // X11 path (primary for X11 sessions, fallback for Wayland)
            if std::env::var("DISPLAY").is_ok() {
                unsafe {
                    xlib::XInitThreads();
                }
                let display = {
                    let _lock = crate::X11_MUTEX.lock().unwrap();
                    unsafe { xlib::XOpenDisplay(std::ptr::null()) }
                };
                if !display.is_null() {
                    log::info!(
                        "InputInjector: initialized X11 display connection (X11 XTest backend)"
                    );
                    let (screen, screen_width, screen_height) = unsafe {
                        let s = xlib::XDefaultScreen(display);
                        let w = xlib::XDisplayWidth(display, s) as i32;
                        let h = xlib::XDisplayHeight(display, s) as i32;
                        (s, w, h)
                    };

                    let (monitor_x, monitor_y, monitor_width, monitor_height) =
                        if let Some(geom) = get_primary_monitor_geometry() {
                            (geom.x, geom.y, geom.width, geom.height)
                        } else {
                            (0, 0, screen_width, screen_height)
                        };

                    return Some(Self {
                        backend: Backend::X11(X11Backend {
                            display,
                            screen,
                            monitor_x,
                            monitor_y,
                            monitor_width,
                            monitor_height,
                            spare_keys: std::sync::Mutex::new(SpareKeys::default()),
                        }),
                        login_screen: login_screen_backend(),
                        display: std::sync::Mutex::new(None),
                    });
                }
            }

            // uinput fallback for X11 (or headless without DISPLAY)
            if !is_wayland {
                if let Some(uinput) = UinputInjector::new() {
                    log::info!("InputInjector: initialized uinput backend");
                    return Some(Self {
                        backend: Backend::Uinput(uinput),
                        login_screen: login_screen_backend(),
                        display: std::sync::Mutex::new(None),
                    });
                }
            }

            // Started while the login screen has the seat (no /dev/uinput
            // for this user then): the capture service is the way in.
            if let Some(service) = login_screen_backend() {
                log::info!("InputInjector: only the login screen can be reached (through the capture service)");
                return Some(Self {
                    backend: service,
                    login_screen: None,
                    display: std::sync::Mutex::new(None),
                });
            }

            log::error!("InputInjector: failed to initialize both X11 XTest and uinput");
            None
        }
        #[cfg(target_os = "windows")]
        {
            // Warn early if the agent isn't running as Administrator. Without
            // admin elevation, Windows UIPI blocks `SendInput` to any elevated
            // window — most notably Task Manager (Ctrl+Shift+Esc). When that
            // happens all mouse/keyboard injection silently fails and remote
            // input appears frozen.
            unsafe {
                if IsUserAnAdmin() == 0 {
                    log::warn!(
                        "Windows UIPI: agent is NOT running as Administrator. \
                         If the remote mouse/keyboard stops responding when an \
                         elevated window (Task Manager, UAC prompt, …) is in \
                         focus, restart the agent as Administrator."
                    );
                }
            }
            log::info!("InputInjector: initialized Windows SendInput backend");
            Some(Self {
                display: std::sync::Mutex::new(None),
            })
        }
        #[cfg(target_os = "macos")]
        {
            log::info!("InputInjector: Quartz events (macOS)");
            Some(Self {
                mac: crate::input_macos::MacInput::new(),
                display: std::sync::Mutex::new(None),
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            log::info!("InputInjector: stub initialized for this platform");
            Some(Self {})
        }
    }

    /// Windows: the pointer moved by `dx`, `dy` from where it is, as an
    /// absolute move on the virtual desktop (no acceleration); false when
    /// where it is is not known.
    #[cfg(target_os = "windows")]
    unsafe fn move_shown_pointer_by(&self, dx: i32, dy: i32) -> bool {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };
        let mut now = POINT::default();
        if GetCursorPos(&mut now).is_err() {
            return false;
        }
        let desk = (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        );
        if desk.2 <= 0 || desk.3 <= 0 {
            return false;
        }
        let (sx, sy) = relative_start((now.x as f64, now.y as f64));
        let tx = (sx as i32).saturating_add(dx).clamp(desk.0, desk.0 + desk.2 - 1);
        let ty = (sy as i32).saturating_add(dy).clamp(desk.1, desk.1 + desk.3 - 1);
        let (ax, ay) = virtual_desk_coords(
            tx - desk.0,
            ty - desk.1,
            (desk.2, desk.3),
            (desk.0, desk.1, desk.0 + desk.2, desk.1 + desk.3),
            desk,
        );
        let input = INPUT {
            r#type: INPUT_TYPE(0), // INPUT_MOUSE
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        if send_input_checked(&[input], std::mem::size_of::<INPUT>() as i32) == 0 {
            place_pointer_if_missed((tx, ty));
        }
        relative_placed(Some((tx as f64, ty as f64)));
        true
    }

    /// Moves the mouse pointer relatively by `dx` and `dy`.
    pub fn move_mouse_relative(&self, dx: i32, dy: i32) {
        #[cfg(target_os = "macos")]
        return self.mac.move_relative(dx, dy);
        #[cfg(target_os = "linux")]
        match self.active_backend() {
            Backend::Uinput(u) => {
                u.last_absolute
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                note_absolute_pointer(None);
                if let Ok(mut p) = DESKTOP_POINTER.lock() {
                    *p = None;
                }
                let events = [
                    InputEvent::new(evdev::EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, dx),
                    InputEvent::new(evdev::EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, dy),
                    InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0),
                ];
                u.send(InputDevice::RelativeMouse, &events);
            }
            Backend::X11(x11) => {
                let _lock = crate::X11_MUTEX.lock().unwrap();
                unsafe {
                    let mut root_return = 0;
                    let mut child_return = 0;
                    let mut root_x = 0;
                    let mut root_y = 0;
                    let mut win_x = 0;
                    let mut win_y = 0;
                    let mut mask = 0;
                    let root = xlib::XDefaultRootWindow(x11.display);
                    let ok = xlib::XQueryPointer(
                        x11.display,
                        root,
                        &mut root_return,
                        &mut child_return,
                        &mut root_x,
                        &mut root_y,
                        &mut win_x,
                        &mut win_y,
                        &mut mask,
                    );
                    if ok != 0 {
                        let target_x = (root_x + dx)
                            .clamp(x11.monitor_x, x11.monitor_x + x11.monitor_width - 1);
                        let target_y = (root_y + dy)
                            .clamp(x11.monitor_y, x11.monitor_y + x11.monitor_height - 1);
                        xtest::XTestFakeMotionEvent(x11.display, x11.screen, target_x, target_y, 0);
                    } else {
                        // Fallback: if querying pointer fails, use relative event injection
                        let wrong_func: unsafe extern "C" fn(
                            *mut x11::xlib::Display,
                            std::os::raw::c_int,
                            std::os::raw::c_int,
                            std::os::raw::c_int,
                            std::os::raw::c_ulong,
                        )
                            -> std::os::raw::c_int = xtest::XTestFakeRelativeMotionEvent;
                        let correct_func = std::mem::transmute::<
                            _,
                            unsafe extern "C" fn(
                                *mut x11::xlib::Display,
                                std::os::raw::c_int,
                                std::os::raw::c_int,
                                std::os::raw::c_ulong,
                            )
                                -> std::os::raw::c_int,
                        >(wrong_func);
                        correct_func(x11.display, dx, dy, 0);
                    }
                }
            }
        }
        #[cfg(target_os = "windows")]
        unsafe {
            // The pointer shown (the desktop, an application): placed where
            // it was plus the move, as an absolute move. A relative one goes
            // through the pointer's speed and "Enhance pointer precision"
            // (on by default), on top of the acceleration the viewer's
            // computer already gave it: the pointer the viewer draws and
            // this one drifted apart. Hidden (a game holds the mouse), the
            // move stays relative: games read it as raw input, unaccelerated.
            if windows_cursor_shown() && self.move_shown_pointer_by(dx, dy) {
                return;
            }
            let input = INPUT {
                r#type: INPUT_TYPE(0), // INPUT_MOUSE
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: dx,
                        dy: dy,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            // Refused (an anti-cheat): the pointer is moved by as much with
            // SetCursorPos (place_pointer_if_missed). Pointer acceleration
            // does not apply then.
            let mut before = windows::Win32::Foundation::POINT::default();
            let had_position =
                windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut before).is_ok();
            if send_input_checked(&[input], std::mem::size_of::<INPUT>() as i32) == 0
                && had_position
            {
                place_pointer_if_missed((before.x.saturating_add(dx), before.y.saturating_add(dy)));
            }
        }
    }

    /// Moves the mouse pointer absolutely to scaled coordinates.
    pub fn move_mouse_absolute(&self, x: i32, y: i32, reference_width: i32, reference_height: i32) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        relative_placed(None);
        #[cfg(target_os = "macos")]
        {
            let display = self.display.lock().ok().and_then(|d| d.clone());
            return self.mac.move_absolute(
                display.as_deref(),
                x,
                y,
                (reference_width, reference_height),
            );
        }
        #[cfg(target_os = "linux")]
        match self.active_backend() {
            Backend::Uinput(u) => {
                if reference_width > 0 && reference_height > 0 {
                    let display = self.display.lock().ok().and_then(|d| d.clone());
                    let (abs_x, abs_y) = map_to_abs_axes(
                        display.as_deref(),
                        x,
                        y,
                        reference_width,
                        reference_height,
                    );
                    u.move_absolute(abs_x, abs_y);
                    note_absolute_pointer(Some(aimed_fraction(
                        x,
                        y,
                        reference_width,
                        reference_height,
                    )));
                }
            }
            Backend::X11(x11) => {
                // An application window's stream: its pictures are the
                // window's rectangle (`set_capture_region_for`).
                let display = self.display.lock().ok().and_then(|d| d.clone());
                let window = display
                    .as_deref()
                    .filter(|d| d.starts_with("window:"))
                    .and_then(|d| mapping_for(Some(d)))
                    .map(|(target, _)| target);
                let _lock = crate::X11_MUTEX.lock().unwrap();
                unsafe {
                    if reference_width > 0 && reference_height > 0 {
                        let (abs_x, abs_y) = match window {
                            Some(t) => (t.x + (x * t.width) / reference_width, t.y + (y * t.height) / reference_height),
                            None => (
                                x11.monitor_x + (x * x11.monitor_width) / reference_width,
                                x11.monitor_y + (y * x11.monitor_height) / reference_height,
                            ),
                        };
                        if let Ok(mut p) = DESKTOP_POINTER.lock() {
                            *p = window.map(|_| (abs_x, abs_y));
                        }
                        xtest::XTestFakeMotionEvent(x11.display, x11.screen, abs_x, abs_y, 0);
                    }
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            if reference_width > 0 && reference_height > 0 {
                use windows::Win32::UI::WindowsAndMessaging::{
                    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
                    SM_YVIRTUALSCREEN,
                };
                // The watched monitor's place on the desktop, as its capture
                // recorded it ("default" = the primary one).
                let display = self
                    .display
                    .lock()
                    .ok()
                    .and_then(|d| d.clone())
                    .unwrap_or_else(|| "default".into());
                let rect = WINDOWS_DISPLAY_RECTS
                    .lock()
                    .ok()
                    .and_then(|rects| rects.iter().find(|(id, _)| *id == display).map(|(_, r)| *r));
                let desk = unsafe {
                    (
                        GetSystemMetrics(SM_XVIRTUALSCREEN),
                        GetSystemMetrics(SM_YVIRTUALSCREEN),
                        GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        GetSystemMetrics(SM_CYVIRTUALSCREEN),
                    )
                };
                // Where on the screen the move lands, for the check after it
                // (place_pointer_if_missed): the axis the absolute value is
                // mapped onto, (x, y, width, height).
                let (abs_x, abs_y, flags, axes) = match rect {
                    Some(rect) if desk.2 > 0 && desk.3 > 0 => {
                        let (ax, ay) = virtual_desk_coords(
                            x,
                            y,
                            (reference_width, reference_height),
                            rect,
                            desk,
                        );
                        (
                            ax as i64,
                            ay as i64,
                            MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE | MOUSEEVENTF_VIRTUALDESK,
                            desk,
                        )
                    }
                    // Not known (yet): the primary monitor, as before.
                    _ => {
                        use windows::Win32::UI::WindowsAndMessaging::{SM_CXSCREEN, SM_CYSCREEN};
                        let primary = unsafe {
                            (
                                0,
                                0,
                                GetSystemMetrics(SM_CXSCREEN),
                                GetSystemMetrics(SM_CYSCREEN),
                            )
                        };
                        (
                            ((x as i64 * 65535) / reference_width as i64).clamp(0, 65535),
                            ((y as i64 * 65535) / reference_height as i64).clamp(0, 65535),
                            MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE,
                            primary,
                        )
                    }
                };
                unsafe {
                    let input = INPUT {
                        r#type: INPUT_TYPE(0), // INPUT_MOUSE
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: abs_x as i32,
                                dy: abs_y as i32,
                                mouseData: 0,
                                dwFlags: flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    send_input_checked(&[input], std::mem::size_of::<INPUT>() as i32);
                    // Placed on the monitor the move went to, never pulled to
                    // the primary one (each viewer points on its own monitor).
                    place_pointer_if_missed((
                        absolute_to_pixel(abs_x as i32, axes.0, axes.2),
                        absolute_to_pixel(abs_y as i32, axes.1, axes.3),
                    ));
                }
            }
        }
    }

    /// Injects a mouse button press or release.
    pub fn mouse_button(&self, button: u32, is_press: bool) {
        #[cfg(target_os = "macos")]
        return self.mac.button(button, is_press);
        #[cfg(target_os = "linux")]
        if button == 1 {
            LEFT_HELD.store(is_press, std::sync::atomic::Ordering::Relaxed);
        }
        #[cfg(target_os = "linux")]
        match self.active_backend() {
            Backend::Uinput(u) => {
                match button {
                    4 | 5 => {
                        // Scroll Wheel: 4 = Up, 5 = Down
                        if is_press {
                            u.scroll(false, if button == 4 { 1 } else { -1 });
                        }
                    }
                    6 | 7 => {
                        // Horizontal Scroll Wheel: 6 = Left, 7 = Right
                        if is_press {
                            u.scroll(true, if button == 7 { 1 } else { -1 });
                        }
                    }
                    _ => {
                        if let Some(linux_btn) = mouse_button_to_linux_keycode(button) {
                            let events = [
                                InputEvent::new(
                                    evdev::EventType::KEY.0,
                                    linux_btn.0,
                                    if is_press { 1 } else { 0 },
                                ),
                                InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0),
                            ];
                            u.send(u.pointer_device(), &events);
                        }
                    }
                }
            }
            Backend::X11(x11) => {
                let _lock = crate::X11_MUTEX.lock().unwrap();
                unsafe {
                    let press_val = if is_press { 1 } else { 0 };
                    xtest::XTestFakeButtonEvent(x11.display, button, press_val, 0);
                    xlib::XFlush(x11.display);
                }
            }
        }
        #[cfg(target_os = "windows")]
        unsafe {
            let (flags, mouse_data) = match button {
                1 => (
                    if is_press {
                        MOUSEEVENTF_LEFTDOWN
                    } else {
                        MOUSEEVENTF_LEFTUP
                    },
                    0i32,
                ),
                2 => (
                    if is_press {
                        MOUSEEVENTF_MIDDLEDOWN
                    } else {
                        MOUSEEVENTF_MIDDLEUP
                    },
                    0i32,
                ),
                3 => (
                    if is_press {
                        MOUSEEVENTF_RIGHTDOWN
                    } else {
                        MOUSEEVENTF_RIGHTUP
                    },
                    0i32,
                ),
                4 => {
                    if is_press {
                        (MOUSEEVENTF_WHEEL, 120i32)
                    } else {
                        return;
                    }
                }
                5 => {
                    if is_press {
                        (MOUSEEVENTF_WHEEL, -120i32)
                    } else {
                        return;
                    }
                }
                8 => (
                    if is_press {
                        MOUSEEVENTF_XDOWN
                    } else {
                        MOUSEEVENTF_XUP
                    },
                    1i32,
                ), // XBUTTON1
                9 => (
                    if is_press {
                        MOUSEEVENTF_XDOWN
                    } else {
                        MOUSEEVENTF_XUP
                    },
                    2i32,
                ), // XBUTTON2
                _ => return,
            };
            let input = INPUT {
                r#type: INPUT_TYPE(0), // INPUT_MOUSE
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: mouse_data as u32,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            send_input_checked(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    /// Injects a keyboard key press or release.
    pub fn keyboard_key(&self, vk_code: u16, is_press: bool) {
        #[cfg(target_os = "macos")]
        return self.mac.key(vk_code, is_press);
        #[cfg(target_os = "linux")]
        match self.active_backend() {
            Backend::Uinput(u) => {
                if let Some(linux_key) = vk_to_linux_keycode(vk_code) {
                    if secure_attention(linux_key.0, is_press) {
                        return;
                    }
                    let events = [
                        InputEvent::new(
                            evdev::EventType::KEY.0,
                            linux_key.0,
                            if is_press { 1 } else { 0 },
                        ),
                        InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0),
                    ];
                    u.send(InputDevice::Keyboard, &events);
                }
            }
            Backend::X11(x11) => {
                let _lock = crate::X11_MUTEX.lock().unwrap();
                unsafe {
                    if let Some(keysym) = vk_to_keysym(vk_code) {
                        let keycode = xlib::XKeysymToKeycode(x11.display, keysym as xlib::KeySym);
                        // X keycodes are the kernel's plus 8.
                        if keycode > 8 && secure_attention(keycode as u16 - 8, is_press) {
                            return;
                        }
                        if keycode > 0 {
                            let press_val = if is_press { 1 } else { 0 };
                            xtest::XTestFakeKeyEvent(x11.display, keycode as u32, press_val, 0);
                            xlib::XFlush(x11.display);
                        }
                    }
                }
            }
        }
        #[cfg(target_os = "windows")]
        unsafe {
            let vk = VIRTUAL_KEY(vk_code);
            let scan = MapVirtualKeyW(vk_code as u32, MAPVK_VK_TO_VSC) as u16;
            let mut flags = KEYEVENTF_SCANCODE;
            // These keys share their scan code with a numeric-keypad or
            // left-hand key and are told apart by the extended flag; without
            // it an arrow arrived as the keypad's (a digit with Num Lock on)
            // and right Ctrl/Alt as the left ones.
            if vk_is_extended(vk_code) {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !is_press {
                flags |= KEYEVENTF_KEYUP;
            }
            let input = INPUT {
                r#type: INPUT_TYPE(1), // INPUT_KEYBOARD
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: scan,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            send_input_checked(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    /// Presses or releases the key at a physical position, with no layout or
    /// virtual-key translation in between (what a remote client that sends
    /// key positions means). `code` is the platform's own position code:
    /// on Linux the kernel's key code (evdev; the X keycode minus 8), on
    /// Windows the set-1 scan code, with extended keys as `0xE0xx`.
    /// Returns whether the code could be injected.
    pub fn key_position(&self, code: u32, is_press: bool) -> bool {
        #[cfg(target_os = "linux")]
        match self.active_backend() {
            Backend::Uinput(u) => {
                // The virtual keyboard has the keys 1..=255.
                if !(1..=255).contains(&code) {
                    return false;
                }
                if secure_attention(code as u16, is_press) {
                    return true;
                }
                let events = [
                    InputEvent::new(
                        evdev::EventType::KEY.0,
                        code as u16,
                        if is_press { 1 } else { 0 },
                    ),
                    InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0),
                ];
                u.send(InputDevice::Keyboard, &events);
                true
            }
            Backend::X11(x11) => {
                // X keycodes are the kernel's plus 8, up to 255.
                if !(1..=247).contains(&code) {
                    return false;
                }
                if secure_attention(code as u16, is_press) {
                    return true;
                }
                let _lock = crate::X11_MUTEX.lock().unwrap();
                unsafe {
                    xtest::XTestFakeKeyEvent(
                        x11.display,
                        code + 8,
                        if is_press { 1 } else { 0 },
                        0,
                    );
                    xlib::XFlush(x11.display);
                }
                true
            }
        }
        #[cfg(target_os = "windows")]
        unsafe {
            let extended = match code >> 8 {
                0 => false,
                0xE0 => true,
                _ => return false,
            };
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !is_press {
                flags |= KEYEVENTF_KEYUP;
            }
            let input = INPUT {
                r#type: INPUT_TYPE(1), // INPUT_KEYBOARD
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: (code & 0xFF) as u16,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            send_input_checked(&[input], std::mem::size_of::<INPUT>() as i32) == 1
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = (code, is_press);
            false
        }
    }

    /// Whether a lock key is on at this computer, when that can be known.
    ///
    /// Windows: `GetKeyState`. X11: the keyboard's indicator state. The
    /// uinput backend (Wayland) has no way to ask the compositor; the LEDs
    /// of the attached keyboards (`/sys/class/leds/*::capslock`) are read
    /// instead, and the answer is `None` when there is none or they
    /// disagree.
    pub fn lock_state(&self, lock: LockKey) -> Option<bool> {
        #[cfg(target_os = "linux")]
        match self.active_backend() {
            Backend::X11(x11) => {
                let _lock = crate::X11_MUTEX.lock().unwrap();
                let mut state: libc::c_uint = 0;
                // XkbUseCoreKbd; Success is 0.
                let status = unsafe { xlib::XkbGetIndicatorState(x11.display, 0x0100, &mut state) };
                if status != 0 {
                    return None;
                }
                // The first two indicators of the default map: Caps Lock, Num Lock.
                Some(match lock {
                    LockKey::Caps => state & 0x1 != 0,
                    LockKey::Num => state & 0x2 != 0,
                })
            }
            Backend::Uinput(_) => {
                led_state_from_sysfs(std::path::Path::new("/sys/class/leds"), lock)
            }
        }
        #[cfg(target_os = "windows")]
        unsafe {
            let vk = match lock {
                LockKey::Caps => 0x14, // VK_CAPITAL
                LockKey::Num => 0x90,  // VK_NUMLOCK
            };
            Some(GetKeyState(vk) & 0x1 == 0x1)
        }
        #[cfg(target_os = "macos")]
        {
            match lock {
                LockKey::Caps => Some(self.mac.caps_lock()),
                // No Num Lock on a Mac.
                LockKey::Num => None,
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            let _ = lock;
            None
        }
    }

    /// Whether [`type_text`](Self::type_text) can type any Unicode character
    /// by itself. False for the uinput backend, which only has keys: there
    /// ASCII is typed on a US layout and the rest needs another route.
    pub fn types_unicode(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            matches!(self.active_backend(), Backend::X11(_))
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }

    /// Types text as the user would (any Unicode character, independent of
    /// the keyboard layout where the platform allows it). Used for text from
    /// phone keyboards, which send characters rather than keys.
    pub fn type_text(&self, text: &str) {
        #[cfg(target_os = "macos")]
        return self.mac.type_text(text);
        #[cfg(target_os = "linux")]
        match self.active_backend() {
            Backend::X11(x11) => {
                let _lock = crate::X11_MUTEX.lock().unwrap();
                for ch in text.chars() {
                    unsafe { x11_type_char(x11, ch) };
                }
                unsafe { xlib::XFlush(x11.display) };
            }
            Backend::Uinput(u) => {
                for ch in text.chars() {
                    uinput_type_char(u, ch);
                }
            }
        }
        #[cfg(target_os = "windows")]
        unsafe {
            let mut inputs: Vec<INPUT> = Vec::new();
            for ch in text.chars() {
                if ch == '\n' || ch == '\r' {
                    // Enter as a key: some apps ignore a Unicode newline.
                    for up in [false, true] {
                        inputs.push(INPUT {
                            r#type: INPUT_TYPE(1),
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: VIRTUAL_KEY(0x0D),
                                    wScan: 0,
                                    dwFlags: if up {
                                        KEYEVENTF_KEYUP
                                    } else {
                                        Default::default()
                                    },
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        });
                    }
                    continue;
                }
                let mut units = [0u16; 2];
                for &unit in ch.encode_utf16(&mut units).iter() {
                    for up in [false, true] {
                        let mut flags = KEYEVENTF_UNICODE;
                        if up {
                            flags |= KEYEVENTF_KEYUP;
                        }
                        inputs.push(INPUT {
                            r#type: INPUT_TYPE(1),
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: VIRTUAL_KEY(0),
                                    wScan: unit,
                                    dwFlags: flags,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        });
                    }
                }
            }
            if !inputs.is_empty() {
                send_input_checked(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        let _ = text;
    }

    /// Flushes any pending input events to the display server.
    pub fn flush(&self) {
        #[cfg(target_os = "linux")]
        match self.active_backend() {
            Backend::X11(x11) => {
                let _lock = crate::X11_MUTEX.lock().unwrap();
                unsafe {
                    xlib::XFlush(x11.display);
                }
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for InputInjector {
    fn drop(&mut self) {
        match self.active_backend() {
            Backend::X11(x11) => {
                if !x11.display.is_null() {
                    unsafe {
                        xlib::XCloseDisplay(x11.display);
                    }
                    log::info!("InputInjector: closed X11 display connection");
                }
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
fn mouse_button_to_linux_keycode(button: u32) -> Option<KeyCode> {
    let code = match button {
        1 => KeyCode::BTN_LEFT,
        2 => KeyCode::BTN_MIDDLE,
        3 => KeyCode::BTN_RIGHT,
        8 => KeyCode::BTN_SIDE,
        9 => KeyCode::BTN_EXTRA,
        _ => return None,
    };
    Some(code)
}

/// Virtual keys whose scan code carries the E0 prefix on a PC keyboard
/// (Microsoft "Keyboard Input Overview", Extended-Key Flag): the navigation
/// cluster and arrows, Insert/Delete, the Windows and menu keys, keypad
/// divide, Num Lock, and the right-hand Ctrl and Alt.
#[cfg(any(target_os = "windows", test))]
fn vk_is_extended(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5
    )
}

#[cfg(all(test, target_os = "linux"))]
mod lock_state_tests {
    use super::{led_state_from_sysfs, LockKey};

    fn led(dir: &std::path::Path, name: &str, brightness: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("brightness"), brightness).unwrap();
    }

    #[test]
    fn leds_answer_only_when_they_agree() {
        let dir = std::env::temp_dir().join(format!("lunaris-leds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(led_state_from_sysfs(&dir, LockKey::Caps), None);
        led(&dir, "input1::capslock", "0\n");
        led(&dir, "input1::numlock", "1\n");
        led(&dir, "eth0::lan", "1\n");
        assert_eq!(led_state_from_sysfs(&dir, LockKey::Caps), Some(false));
        assert_eq!(led_state_from_sysfs(&dir, LockKey::Num), Some(true));
        led(&dir, "input2::capslock", "0\n");
        led(&dir, "input2::numlock", "0\n");
        assert_eq!(led_state_from_sysfs(&dir, LockKey::Caps), Some(false));
        assert_eq!(led_state_from_sysfs(&dir, LockKey::Num), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod extended_key_tests {
    use super::vk_is_extended;

    #[test]
    fn navigation_and_right_hand_keys_are_extended() {
        // Arrows, Home/End, Page Up/Down, Insert, Delete.
        for vk in [0x25, 0x26, 0x27, 0x28, 0x24, 0x23, 0x21, 0x22, 0x2D, 0x2E] {
            assert!(vk_is_extended(vk), "{:#x}", vk);
        }
        // Windows keys, menu, keypad divide, Num Lock, right Ctrl and Alt.
        for vk in [0x5B, 0x5C, 0x5D, 0x6F, 0x90, 0xA3, 0xA5] {
            assert!(vk_is_extended(vk), "{:#x}", vk);
        }
        // Letters, digits, the keypad digits, left modifiers, Enter, Shift.
        for vk in [
            0x41, 0x30, 0x60, 0x64, 0x69, 0xA0, 0xA1, 0xA2, 0xA4, 0x0D, 0x10, 0x11, 0x12, 0x20,
            0x70,
        ] {
            assert!(!vk_is_extended(vk), "{:#x}", vk);
        }
    }
}

/// X keysym of a character: Latin-1 keysyms equal the code point, the rest
/// are 0x0100_0000 + code point.
#[cfg(target_os = "linux")]
fn char_keysym(ch: char) -> xlib::KeySym {
    match ch {
        '\n' | '\r' => 0xff0d, // Return
        '\t' => 0xff09,        // Tab
        '\u{8}' => 0xff08,     // BackSpace
        c if (c as u32) >= 0x20 && (c as u32) <= 0x7e => c as xlib::KeySym,
        c if (c as u32) >= 0xa0 && (c as u32) <= 0xff => c as xlib::KeySym,
        c => 0x0100_0000 + c as xlib::KeySym,
    }
}

#[cfg(target_os = "linux")]
unsafe fn x11_key(x11: &X11Backend, keycode: u8, shift: bool) {
    let d = x11.display;
    let shift_code = if shift {
        xlib::XKeysymToKeycode(d, 0xffe1 /* Shift_L */)
    } else {
        0
    };
    if shift_code > 0 {
        xtest::XTestFakeKeyEvent(d, shift_code as u32, 1, 0);
    }
    xtest::XTestFakeKeyEvent(d, keycode as u32, 1, 0);
    xtest::XTestFakeKeyEvent(d, keycode as u32, 0, 0);
    if shift_code > 0 {
        xtest::XTestFakeKeyEvent(d, shift_code as u32, 0, 0);
    }
}

/// Types one character with XTest: through the key that has it in the
/// current layout, else by giving a spare keycode that keysym for a moment.
#[cfg(target_os = "linux")]
unsafe fn x11_type_char(x11: &X11Backend, ch: char) {
    let d = x11.display;
    let keysym = char_keysym(ch);
    let keycode = xlib::XKeysymToKeycode(d, keysym);
    if keycode > 0 {
        if xlib::XKeycodeToKeysym(d, keycode, 0) == keysym {
            x11_key(x11, keycode, false);
            return;
        }
        if xlib::XKeycodeToKeysym(d, keycode, 1) == keysym {
            x11_key(x11, keycode, true);
            return;
        }
    }
    let Ok(mut spare) = x11.spare_keys.lock() else {
        return;
    };
    if spare.codes.is_none() {
        spare.codes = Some(x11_spare_keycodes(d));
    }
    let codes = spare.codes.as_ref().unwrap();
    if codes.is_empty() {
        log::warn!("No spare X keycode to type {:?}", ch);
        return;
    }
    // Rotate through the spare keycodes so an app still reading the
    // previous character's mapping isn't given this one's.
    let code = codes[spare.next % codes.len()];
    spare.next = spare.next.wrapping_add(1);
    let mut syms: [libc::c_ulong; 2] = [keysym as libc::c_ulong, keysym as libc::c_ulong];
    xlib::XChangeKeyboardMapping(d, code as i32, 2, syms.as_mut_ptr(), 1);
    xlib::XSync(d, 0);
    x11_key(x11, code, false);
    xlib::XSync(d, 0);
}

/// Keycodes that have no keysym at all (up to 8).
#[cfg(target_os = "linux")]
unsafe fn x11_spare_keycodes(d: *mut xlib::Display) -> Vec<u8> {
    let (mut min, mut max) = (0, 0);
    xlib::XDisplayKeycodes(d, &mut min, &mut max);
    let count = max - min + 1;
    let mut per = 0;
    let map = xlib::XGetKeyboardMapping(d, min as u8, count, &mut per);
    if map.is_null() || per <= 0 {
        return Vec::new();
    }
    let mut spare = Vec::new();
    for i in (0..count).rev() {
        let syms = std::slice::from_raw_parts(map.add((i * per) as usize), per as usize);
        if syms.iter().all(|&s| s == 0) {
            spare.push((min + i) as u8);
            if spare.len() == 8 {
                break;
            }
        }
    }
    xlib::XFree(map as *mut _);
    spare
}

/// A printable ASCII character on a US keyboard: (key, with Shift).
#[cfg(target_os = "linux")]
fn ascii_us_key(ch: char) -> Option<(KeyCode, bool)> {
    const LETTERS: [KeyCode; 26] = [
        KeyCode::KEY_A,
        KeyCode::KEY_B,
        KeyCode::KEY_C,
        KeyCode::KEY_D,
        KeyCode::KEY_E,
        KeyCode::KEY_F,
        KeyCode::KEY_G,
        KeyCode::KEY_H,
        KeyCode::KEY_I,
        KeyCode::KEY_J,
        KeyCode::KEY_K,
        KeyCode::KEY_L,
        KeyCode::KEY_M,
        KeyCode::KEY_N,
        KeyCode::KEY_O,
        KeyCode::KEY_P,
        KeyCode::KEY_Q,
        KeyCode::KEY_R,
        KeyCode::KEY_S,
        KeyCode::KEY_T,
        KeyCode::KEY_U,
        KeyCode::KEY_V,
        KeyCode::KEY_W,
        KeyCode::KEY_X,
        KeyCode::KEY_Y,
        KeyCode::KEY_Z,
    ];
    const DIGITS: [KeyCode; 10] = [
        KeyCode::KEY_0,
        KeyCode::KEY_1,
        KeyCode::KEY_2,
        KeyCode::KEY_3,
        KeyCode::KEY_4,
        KeyCode::KEY_5,
        KeyCode::KEY_6,
        KeyCode::KEY_7,
        KeyCode::KEY_8,
        KeyCode::KEY_9,
    ];
    Some(match ch {
        'a'..='z' => (LETTERS[ch as usize - 'a' as usize], false),
        'A'..='Z' => (LETTERS[ch as usize - 'A' as usize], true),
        '0'..='9' => (DIGITS[ch as usize - '0' as usize], false),
        ' ' => (KeyCode::KEY_SPACE, false),
        '\n' | '\r' => (KeyCode::KEY_ENTER, false),
        '\t' => (KeyCode::KEY_TAB, false),
        '-' => (KeyCode::KEY_MINUS, false),
        '_' => (KeyCode::KEY_MINUS, true),
        '=' => (KeyCode::KEY_EQUAL, false),
        '+' => (KeyCode::KEY_EQUAL, true),
        '[' => (KeyCode::KEY_LEFTBRACE, false),
        '{' => (KeyCode::KEY_LEFTBRACE, true),
        ']' => (KeyCode::KEY_RIGHTBRACE, false),
        '}' => (KeyCode::KEY_RIGHTBRACE, true),
        '\\' => (KeyCode::KEY_BACKSLASH, false),
        '|' => (KeyCode::KEY_BACKSLASH, true),
        ';' => (KeyCode::KEY_SEMICOLON, false),
        ':' => (KeyCode::KEY_SEMICOLON, true),
        '\'' => (KeyCode::KEY_APOSTROPHE, false),
        '"' => (KeyCode::KEY_APOSTROPHE, true),
        '`' => (KeyCode::KEY_GRAVE, false),
        '~' => (KeyCode::KEY_GRAVE, true),
        ',' => (KeyCode::KEY_COMMA, false),
        '<' => (KeyCode::KEY_COMMA, true),
        '.' => (KeyCode::KEY_DOT, false),
        '>' => (KeyCode::KEY_DOT, true),
        '/' => (KeyCode::KEY_SLASH, false),
        '?' => (KeyCode::KEY_SLASH, true),
        '!' => (KeyCode::KEY_1, true),
        '@' => (KeyCode::KEY_2, true),
        '#' => (KeyCode::KEY_3, true),
        '$' => (KeyCode::KEY_4, true),
        '%' => (KeyCode::KEY_5, true),
        '^' => (KeyCode::KEY_6, true),
        '&' => (KeyCode::KEY_7, true),
        '*' => (KeyCode::KEY_8, true),
        '(' => (KeyCode::KEY_9, true),
        ')' => (KeyCode::KEY_0, true),
        _ => return None,
    })
}

#[cfg(target_os = "linux")]
fn uinput_tap(u: &UinputInjector, key: KeyCode, shift: bool) {
    let mut events = Vec::new();
    if shift {
        events.push(InputEvent::new(
            evdev::EventType::KEY.0,
            KeyCode::KEY_LEFTSHIFT.0,
            1,
        ));
    }
    events.push(InputEvent::new(evdev::EventType::KEY.0, key.0, 1));
    events.push(InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0));
    events.push(InputEvent::new(evdev::EventType::KEY.0, key.0, 0));
    if shift {
        events.push(InputEvent::new(
            evdev::EventType::KEY.0,
            KeyCode::KEY_LEFTSHIFT.0,
            0,
        ));
    }
    events.push(InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0));
    u.send(InputDevice::Keyboard, &events);
}

/// uinput only has keys: ASCII is typed on a US layout; other characters
/// through Ctrl+Shift+U <hex> Space (GTK and IBus/Fcitx apps).
#[cfg(target_os = "linux")]
fn uinput_type_char(u: &UinputInjector, ch: char) {
    if let Some((key, shift)) = ascii_us_key(ch) {
        uinput_tap(u, key, shift);
        return;
    }
    let mut events = vec![
        InputEvent::new(evdev::EventType::KEY.0, KeyCode::KEY_LEFTCTRL.0, 1),
        InputEvent::new(evdev::EventType::KEY.0, KeyCode::KEY_LEFTSHIFT.0, 1),
        InputEvent::new(evdev::EventType::KEY.0, KeyCode::KEY_U.0, 1),
        InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0),
        InputEvent::new(evdev::EventType::KEY.0, KeyCode::KEY_U.0, 0),
        InputEvent::new(evdev::EventType::KEY.0, KeyCode::KEY_LEFTSHIFT.0, 0),
        InputEvent::new(evdev::EventType::KEY.0, KeyCode::KEY_LEFTCTRL.0, 0),
        InputEvent::new(evdev::EventType::SYNCHRONIZATION.0, 0, 0),
    ];
    u.send(InputDevice::Keyboard, &events);
    events.clear();
    for digit in format!("{:x}", ch as u32).chars() {
        if let Some((key, shift)) = ascii_us_key(digit) {
            uinput_tap(u, key, shift);
        }
    }
    uinput_tap(u, KeyCode::KEY_SPACE, false);
}

#[cfg(all(test, target_os = "linux"))]
mod type_text_tests {
    use super::*;

    #[test]
    fn keysyms_follow_x11_rules() {
        assert_eq!(char_keysym('a'), 0x61);
        assert_eq!(char_keysym('é'), 0xe9);
        assert_eq!(char_keysym('ệ'), 0x0100_0000 + 0x1ec7);
        assert_eq!(char_keysym('\n'), 0xff0d);
    }

    #[test]
    fn ascii_on_a_us_keyboard() {
        assert_eq!(ascii_us_key('a'), Some((KeyCode::KEY_A, false)));
        assert_eq!(ascii_us_key('Z'), Some((KeyCode::KEY_Z, true)));
        assert_eq!(ascii_us_key('?'), Some((KeyCode::KEY_SLASH, true)));
        assert_eq!(ascii_us_key('@'), Some((KeyCode::KEY_2, true)));
        assert_eq!(ascii_us_key('ệ'), None);
    }
}

#[cfg(target_os = "linux")]
fn vk_to_linux_keycode(vk: u16) -> Option<KeyCode> {
    let code = match vk {
        0x08 => KeyCode::KEY_BACKSPACE,
        0x09 => KeyCode::KEY_TAB,
        0x0D => KeyCode::KEY_ENTER,
        0x1B => KeyCode::KEY_ESC,
        0x20 => KeyCode::KEY_SPACE,
        0x21 => KeyCode::KEY_PAGEUP,
        0x22 => KeyCode::KEY_PAGEDOWN,
        0x23 => KeyCode::KEY_END,
        0x24 => KeyCode::KEY_HOME,
        0x25 => KeyCode::KEY_LEFT,
        0x26 => KeyCode::KEY_UP,
        0x27 => KeyCode::KEY_RIGHT,
        0x28 => KeyCode::KEY_DOWN,
        0x2D => KeyCode::KEY_INSERT,
        0x2E => KeyCode::KEY_DELETE,
        // Numbers 0-9
        0x30 => KeyCode::KEY_0,
        0x31 => KeyCode::KEY_1,
        0x32 => KeyCode::KEY_2,
        0x33 => KeyCode::KEY_3,
        0x34 => KeyCode::KEY_4,
        0x35 => KeyCode::KEY_5,
        0x36 => KeyCode::KEY_6,
        0x37 => KeyCode::KEY_7,
        0x38 => KeyCode::KEY_8,
        0x39 => KeyCode::KEY_9,
        // Letters A-Z
        0x41 => KeyCode::KEY_A,
        0x42 => KeyCode::KEY_B,
        0x43 => KeyCode::KEY_C,
        0x44 => KeyCode::KEY_D,
        0x45 => KeyCode::KEY_E,
        0x46 => KeyCode::KEY_F,
        0x47 => KeyCode::KEY_G,
        0x48 => KeyCode::KEY_H,
        0x49 => KeyCode::KEY_I,
        0x4A => KeyCode::KEY_J,
        0x4B => KeyCode::KEY_K,
        0x4C => KeyCode::KEY_L,
        0x4D => KeyCode::KEY_M,
        0x4E => KeyCode::KEY_N,
        0x4F => KeyCode::KEY_O,
        0x50 => KeyCode::KEY_P,
        0x51 => KeyCode::KEY_Q,
        0x52 => KeyCode::KEY_R,
        0x53 => KeyCode::KEY_S,
        0x54 => KeyCode::KEY_T,
        0x55 => KeyCode::KEY_U,
        0x56 => KeyCode::KEY_V,
        0x57 => KeyCode::KEY_W,
        0x58 => KeyCode::KEY_X,
        0x59 => KeyCode::KEY_Y,
        0x5A => KeyCode::KEY_Z,
        // Win/Super
        0x5B => KeyCode::KEY_LEFTMETA,
        0x5C => KeyCode::KEY_RIGHTMETA,
        // Numpad
        0x60 => KeyCode::KEY_KP0,
        0x61 => KeyCode::KEY_KP1,
        0x62 => KeyCode::KEY_KP2,
        0x63 => KeyCode::KEY_KP3,
        0x64 => KeyCode::KEY_KP4,
        0x65 => KeyCode::KEY_KP5,
        0x66 => KeyCode::KEY_KP6,
        0x67 => KeyCode::KEY_KP7,
        0x68 => KeyCode::KEY_KP8,
        0x69 => KeyCode::KEY_KP9,
        0x6A => KeyCode::KEY_KPASTERISK,
        0x6B => KeyCode::KEY_KPPLUS,
        0x6D => KeyCode::KEY_KPMINUS,
        0x6E => KeyCode::KEY_KPDOT,
        0x6F => KeyCode::KEY_KPSLASH,
        // F1-F12
        0x70 => KeyCode::KEY_F1,
        0x71 => KeyCode::KEY_F2,
        0x72 => KeyCode::KEY_F3,
        0x73 => KeyCode::KEY_F4,
        0x74 => KeyCode::KEY_F5,
        0x75 => KeyCode::KEY_F6,
        0x76 => KeyCode::KEY_F7,
        0x77 => KeyCode::KEY_F8,
        0x78 => KeyCode::KEY_F9,
        0x79 => KeyCode::KEY_F10,
        0x7A => KeyCode::KEY_F11,
        0x7B => KeyCode::KEY_F12,
        0x90 => KeyCode::KEY_NUMLOCK,
        0x91 => KeyCode::KEY_SCROLLLOCK,
        // Modifiers
        0x10 | 0xA0 => KeyCode::KEY_LEFTSHIFT,
        0xA1 => KeyCode::KEY_RIGHTSHIFT,
        0x11 | 0xA2 => KeyCode::KEY_LEFTCTRL,
        0xA3 => KeyCode::KEY_RIGHTCTRL,
        0x12 | 0xA4 => KeyCode::KEY_LEFTALT,
        0xA5 => KeyCode::KEY_RIGHTALT,
        // Punctuation keys
        0xBA => KeyCode::KEY_SEMICOLON,
        0xBB => KeyCode::KEY_EQUAL,
        0xBC => KeyCode::KEY_COMMA,
        0xBD => KeyCode::KEY_MINUS,
        0xBE => KeyCode::KEY_DOT,
        0xBF => KeyCode::KEY_SLASH,
        0xC0 => KeyCode::KEY_GRAVE,
        0xDB => KeyCode::KEY_LEFTBRACE,
        0xDC => KeyCode::KEY_BACKSLASH,
        0xDD => KeyCode::KEY_RIGHTBRACE,
        0xDE => KeyCode::KEY_APOSTROPHE,
        _ => return None,
    };
    Some(code)
}

#[cfg(target_os = "linux")]
fn vk_to_keysym(vk: u16) -> Option<u32> {
    use x11::keysym::*;
    let sym = match vk {
        0x08 => XK_BackSpace,
        0x09 => XK_Tab,
        0x0D => XK_Return,
        0x1B => XK_Escape,
        0x20 => XK_space,
        0x21 => XK_Prior, // Page Up
        0x22 => XK_Next,  // Page Down
        0x23 => XK_End,
        0x24 => XK_Home,
        0x25 => XK_Left,
        0x26 => XK_Up,
        0x27 => XK_Right,
        0x28 => XK_Down,
        0x2D => XK_Insert,
        0x2E => XK_Delete,
        // Numbers 0-9
        0x30..=0x39 => XK_0 + (vk - 0x30) as u32,
        // Letters A-Z
        0x41..=0x5A => XK_a + (vk - 0x41) as u32,
        // Win/Super
        0x5B => XK_Super_L,
        0x5C => XK_Super_R,
        // Numpad
        0x60 => XK_KP_0,
        0x61 => XK_KP_1,
        0x62 => XK_KP_2,
        0x63 => XK_KP_3,
        0x64 => XK_KP_4,
        0x65 => XK_KP_5,
        0x66 => XK_KP_6,
        0x67 => XK_KP_7,
        0x68 => XK_KP_8,
        0x69 => XK_KP_9,
        0x6A => XK_KP_Multiply,
        0x6B => XK_KP_Add,
        0x6D => XK_KP_Subtract,
        0x6E => XK_KP_Decimal,
        0x6F => XK_KP_Divide,
        // F1-F12
        0x70..=0x7B => XK_F1 + (vk - 0x70) as u32,
        0x90 => XK_Num_Lock,
        0x91 => XK_Scroll_Lock,
        // Modifiers
        0xA0 | 0x10 => XK_Shift_L,
        0xA1 => XK_Shift_R,
        0xA2 | 0x11 => XK_Control_L,
        0xA3 => XK_Control_R,
        0xA4 | 0x12 => XK_Alt_L,
        0xA5 => XK_Alt_R,

        // Punctuation keys
        0xBA => XK_semicolon,
        0xBB => XK_equal,
        0xBC => XK_comma,
        0xBD => XK_minus,
        0xBE => XK_period,
        0xBF => XK_slash,
        0xC0 => XK_grave,
        0xDB => XK_bracketleft,
        0xDC => XK_backslash,
        0xDD => XK_bracketright,
        0xDE => XK_apostrophe,

        _ => return None,
    };
    Some(sym)
}

#[cfg(all(test, target_os = "linux"))]
mod named_output_tests {
    use super::{kscreen_output_named, xrandr_monitor_named, ScreenRegion};

    #[test]
    fn kscreen_output_found_by_connector_name() {
        // Abridged `kscreen-doctor -j`: modes (with their own "name") come
        // before the output's name, as in the real output.
        let text = r#"{"outputs": [
            {"enabled": true, "id": 1, "modes": [{"id": "1", "name": "1920x1080@60", "size": {"height": 1080, "width": 1920}}],
             "name": "HDMI-A-2", "pos": {"x": 1920, "y": 0}, "rotation": 1, "scale": 1, "size": {"height": 1080, "width": 1920}},
            {"enabled": true, "id": 2, "modes": [{"id": "1", "name": "DP-2", "size": {"height": 1, "width": 1}}],
             "name": "DP-2", "pos": {"x": 0, "y": 0}, "rotation": 1, "scale": 1, "size": {"height": 1080, "width": 1920}}
        ]}"#;
        assert_eq!(
            kscreen_output_named(text, "HDMI-A-2"),
            Some(ScreenRegion {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
        assert_eq!(kscreen_output_named(text, "DP-2").map(|r| r.x), Some(0));
        assert_eq!(kscreen_output_named(text, "1920x1080@60"), None);
        assert_eq!(kscreen_output_named(text, "eDP-1"), None);
    }

    #[test]
    fn xrandr_monitor_found_by_name() {
        let text = "Monitors: 2\n 0: +*DP-2 1920/527x1080/296+0+0  DP-2\n 1: +HDMI-A-2 1920/600x1080/340+1920+0  HDMI-A-2\n";
        assert_eq!(
            xrandr_monitor_named(text, "HDMI-A-2"),
            Some(ScreenRegion {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
        assert_eq!(xrandr_monitor_named(text, "DP-1"), None);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod layout_tests {
    use super::{parse_kscreen_output, ScreenRegion};

    const DP2: &str = r#"{"enabled": true, "id": 2, "name": "DP-2", "pos": {"x": 0, "y": 0}, "replicationSource": 0, "rotation": 1, "scale": 1, "size": {"height": 1080, "width": 1920}}"#;

    #[test]
    fn mirrored_output_is_ignored() {
        let hdmi = r#"{"enabled": true, "id": 1, "name": "HDMI-A-2", "pos": {"x": 1920, "y": 0}, "replicationSource": 2, "rotation": 1, "scale": 1, "size": {"height": 1080, "width": 1920}}"#;
        assert_eq!(parse_kscreen_output(hdmi), None);
        assert_eq!(
            parse_kscreen_output(DP2),
            Some(ScreenRegion {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
    }

    #[test]
    fn extended_and_scaled_outputs() {
        let side = r#"{"enabled": true, "pos": {"x": 1920, "y": 0}, "replicationSource": 0, "rotation": 1, "scale": 2, "size": {"height": 2160, "width": 3840}}"#;
        assert_eq!(
            parse_kscreen_output(side),
            Some(ScreenRegion {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
        let rotated = r#"{"enabled": true, "pos": {"x": 0, "y": 0}, "rotation": 2, "scale": 1, "size": {"height": 1080, "width": 1920}}"#;
        assert_eq!(
            parse_kscreen_output(rotated),
            Some(ScreenRegion {
                x: 0,
                y: 0,
                width: 1080,
                height: 1920
            })
        );
        let disabled = r#"{"enabled": false, "pos": {"x": 0, "y": 0}, "scale": 1, "size": {"height": 1080, "width": 1920}}"#;
        assert_eq!(parse_kscreen_output(disabled), None);
    }
}

#[cfg(test)]
mod virtual_desk_tests {
    use super::virtual_desk_coords;

    // Primary 1920x1080 at (0,0), second 2560x1440 to its left at (-2560,0):
    // virtual desktop (-2560, 0) 4480x1440.
    const DESK: (i32, i32, i32, i32) = (-2560, 0, 4480, 1440);

    #[test]
    fn a_second_monitor_maps_onto_itself() {
        let second = (-2560, 0, 0, 1440);
        assert_eq!(virtual_desk_coords(0, 0, (1280, 720), second, DESK), (0, 0));
        let (cx, cy) = virtual_desk_coords(640, 360, (1280, 720), second, DESK);
        // Its centre: x = -1280 → 1280 of 4479.
        assert!((cx - 1280 * 65535 / 4479).abs() <= 1, "{cx}");
        assert!((cy - 720 * 65535 / 1439).abs() <= 1, "{cy}");
    }

    #[test]
    fn the_primary_monitor_and_past_its_edge() {
        let primary = (0, 0, 1920, 1080);
        let (x0, _) = virtual_desk_coords(0, 0, (1920, 1080), primary, DESK);
        assert!((x0 - 2560 * 65535 / 4479).abs() <= 1, "{x0}");
        // Left past the picture's edge: onto the second monitor.
        let (xl, _) = virtual_desk_coords(-100, 10, (1920, 1080), primary, DESK);
        assert!(xl < x0);
        // Far past the desktop: held to its edge.
        assert_eq!(
            virtual_desk_coords(99999, 99999, (1920, 1080), primary, DESK),
            (65535, 65535)
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod display_mapping_tests {
    use super::*;

    fn r(x: i32, w: i32) -> ScreenRegion {
        ScreenRegion {
            x,
            y: 0,
            width: w,
            height: 1080,
        }
    }

    #[test]
    fn each_display_keeps_its_own_mapping() {
        let outputs = vec![r(0, 1920), r(1920, 1920)];
        set_mapping(Some("test:DP-2"), r(0, 1920), outputs.clone());
        set_mapping(Some("test:HDMI-A-2"), r(1920, 1920), outputs);
        // The left edge of each picture lands on its own monitor.
        let (dp, _) = map_to_abs_axes(Some("test:DP-2"), 0, 540, 1920, 1080);
        let (hdmi, _) = map_to_abs_axes(Some("test:HDMI-A-2"), 0, 540, 1920, 1080);
        assert!(dp < ABS_MAX_WIDTH / 100, "{}", dp);
        assert!(
            (hdmi - ABS_MAX_WIDTH / 2).abs() < ABS_MAX_WIDTH / 100,
            "{}",
            hdmi
        );
        // Not told a display (or an unknown one): the last capture's.
        let (last, _) = map_to_abs_axes(None, 0, 540, 1920, 1080);
        assert_eq!(last, hdmi);
        let (unknown, _) = map_to_abs_axes(Some("test:nope"), 0, 540, 1920, 1080);
        assert_eq!(unknown, hdmi);
        // Past the right edge of the left monitor's picture: on into the
        // right one; past the desktop's edge: held there.
        let (past, _) = map_to_abs_axes(Some("test:DP-2"), 1920 + 960, 540, 1920, 1080);
        assert!(
            (past - ABS_MAX_WIDTH * 3 / 4).abs() < ABS_MAX_WIDTH / 100,
            "{}",
            past
        );
        let (beyond, _) = map_to_abs_axes(Some("test:HDMI-A-2"), 5000, 540, 1920, 1080);
        assert_eq!(beyond, ABS_MAX_WIDTH);
        let (left, _) = map_to_abs_axes(Some("test:DP-2"), -500, 540, 1920, 1080);
        assert_eq!(left, 0);
    }
}

#[cfg(test)]
mod pointer_placing_tests {
    use super::{absolute_to_pixel, missed, virtual_desk_coords};

    #[test]
    fn an_absolute_value_lands_on_its_pixel() {
        // The primary screen, 1920 wide.
        assert_eq!(absolute_to_pixel(0, 0, 1920), 0);
        assert_eq!(absolute_to_pixel(65535, 0, 1920), 1919);
        assert_eq!(absolute_to_pixel(32768, 0, 1920), 960);
        // Out of range or no size: held, never a division by zero.
        assert_eq!(absolute_to_pixel(99999, 0, 1920), 1919);
        assert_eq!(absolute_to_pixel(-5, 0, 1920), 0);
        assert_eq!(absolute_to_pixel(500, 0, 0), 0);
    }

    #[test]
    fn a_move_on_a_second_monitor_is_checked_there() {
        // Primary 1920x1080 at (0,0), second 2560x1440 to its left: the
        // virtual desktop is (-2560, 0) 4480x1440.
        let desk = (-2560, 0, 4480, 1440);
        let second = (-2560, 0, 0, 1440);
        // The centre of the second monitor's picture...
        let (ax, ay) = virtual_desk_coords(640, 360, (1280, 720), second, desk);
        let at = (
            absolute_to_pixel(ax, desk.0, desk.2),
            absolute_to_pixel(ay, desk.1, desk.3),
        );
        // ...is the centre of that monitor, not a point on the primary one.
        assert!(!missed(at, (-1280, 720)), "{at:?}");
        assert!(at.0 < 0);
    }

    #[test]
    fn a_move_that_landed_within_a_pixel_is_not_redone() {
        assert!(!missed((960, 540), (960, 540)));
        assert!(!missed((961, 539), (960, 540)));
        assert!(missed((960, 540), (1400, 800)));
        assert!(missed((962, 540), (960, 540)));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod secure_attention_tests {
    #[test]
    fn ctrl_alt_shift_esc_is_held_back() {
        use super::secure_attention as sak;
        assert!(!sak(1, true), "Esc alone");
        assert!(!sak(1, false));
        assert!(!sak(29, true));
        assert!(!sak(56, true));
        assert!(!sak(1, true), "Ctrl+Alt+Esc (KDE's kill window) goes");
        assert!(!sak(1, false));
        assert!(!sak(54, true));
        assert!(sak(1, true), "Ctrl+Alt+Shift+Esc");
        assert!(!sak(1, false), "its release goes");
        assert!(!sak(111, true), "Ctrl+Alt+Shift+Delete goes");
        assert!(!sak(111, false));
        assert!(sak(59, true), "Ctrl+Alt+F1");
        assert!(sak(88, true), "Ctrl+Alt+F12");
        for m in [29, 56, 54] {
            assert!(!sak(m, false));
        }
        assert!(!sak(1, true), "modifiers released");
    }
}

#[cfg(test)]
mod relative_scale_tests {
    use super::{scale_relative, set_relative_scale};

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn relative_moves_follow_a_scaled_down_stream() {
        // 1920x1080 captured, streamed at 1280x720: 200 stream pixels are
        // 300 of the screen's, however the moves cut them.
        set_relative_scale("t-scale", Some(((1920, 1080), (1280, 720))));
        let (mut x, mut y) = (0, 0);
        for _ in 0..200 {
            let (dx, dy) = scale_relative(Some("t-scale"), -1, 1);
            x += dx;
            y += dy;
        }
        assert_eq!((x, y), (-300, 300));
        // Streamed at the size captured: as they come.
        set_relative_scale("t-scale", Some(((1920, 1080), (1920, 1080))));
        assert_eq!(scale_relative(Some("t-scale"), 7, -3), (7, -3));
        set_relative_scale("t-scale", None);
        assert_eq!(scale_relative(Some("t-scale"), 7, -3), (7, -3));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod kwin_flat_tests {
    /// On a KDE session with the agent's relative mouse there:
    /// `cargo test --lib kwin_flat -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn kwin_flat_profile_on_the_relative_mouse() {
        let conn = zbus::Connection::session().await.expect("session bus");
        assert!(super::flatten_relative_mouse(&conn).await.expect("KWin"), "no relative mouse in KWin");
    }
}

#[cfg(test)]
mod relative_follow_tests {
    use super::followed_start;
    use std::time::{Duration, Instant};

    /// A move a moment after the last counts from where that one put the
    /// pointer, not from the older place the system still reports.
    #[test]
    fn a_quick_move_counts_from_where_the_last_one_put_the_pointer() {
        let t = Instant::now();
        assert_eq!(followed_start(Some(((500.0, 300.0), t)), (499.0, 299.0), t + Duration::from_millis(1)), (500.0, 300.0));
        // Later: where the system says (the person here may have moved it).
        assert_eq!(followed_start(Some(((500.0, 300.0), t)), (10.0, 20.0), t + Duration::from_millis(500)), (10.0, 20.0));
        assert_eq!(followed_start(None, (10.0, 20.0), t), (10.0, 20.0));
    }
}
