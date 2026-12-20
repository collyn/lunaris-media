//! macOS input: Quartz events (CGEventPost), as Sunshine's macOS input did
//! before libvirtualhid. Needs the Accessibility permission (System Settings
//! > Privacy & Security > Accessibility); without it macOS drops the events.
//!
//! macOS wants more than a press and a release: a move with a button held
//! is a "dragged" event (or windows and selections do not follow), and a
//! double click is two clicks whose click state counts 1 then 2.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use core_graphics::display::{CGDisplay, CGPoint};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

/// Two clicks closer in time and place than this count as a double click
/// (the macOS defaults are about 0.5 s and a few points).
const MULTI_CLICK_TIME: Duration = Duration::from_millis(500);
const MULTI_CLICK_DISTANCE: f64 = 4.0;

#[derive(Default)]
struct State {
    /// Buttons held: bit 0 left, 1 right, 2 middle, 3.. others.
    held: u32,
    /// Modifier keys held, for the flags of every event.
    flags: u64,
    /// The last click: button, place, time and count (for double clicks).
    last_click: Option<(u32, CGPoint, Instant, i64)>,
    /// The current click's count, kept until its release.
    click_count: i64,
}

pub(crate) struct MacInput {
    state: Mutex<State>,
}

fn source() -> Option<CGEventSource> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok()
}

/// Where the pointer is now, in global display points.
fn pointer() -> CGPoint {
    source()
        .and_then(|s| CGEvent::new(s).ok())
        .map(|e| e.location())
        .unwrap_or(CGPoint::new(0.0, 0.0))
}

/// The displays' union, to keep the pointer on a screen.
fn desktop_bounds() -> (f64, f64, f64, f64) {
    let ids = CGDisplay::active_displays().unwrap_or_default();
    let mut b = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for id in ids {
        let r = CGDisplay::new(id).bounds();
        b.0 = b.0.min(r.origin.x);
        b.1 = b.1.min(r.origin.y);
        b.2 = b.2.max(r.origin.x + r.size.width);
        b.3 = b.3.max(r.origin.y + r.size.height);
    }
    if b.0 > b.2 {
        let r = CGDisplay::main().bounds();
        return (
            r.origin.x,
            r.origin.y,
            r.origin.x + r.size.width,
            r.origin.y + r.size.height,
        );
    }
    b
}

fn clamp_to_desktop(p: CGPoint) -> CGPoint {
    let (x0, y0, x1, y1) = desktop_bounds();
    CGPoint::new(p.x.clamp(x0, x1 - 1.0), p.y.clamp(y0, y1 - 1.0))
}

/// The point a position in a picture of `reference` size aims at, on the
/// display `display` (a CGDirectDisplayID; else the main one). Past the
/// picture's edge goes on onto the next display.
/// The desktop's part streamed for each display id that is not a display (an
/// application window, `window:<id>`): its frame in points.
static REGIONS: std::sync::Mutex<Vec<(String, (f64, f64, f64, f64))>> = std::sync::Mutex::new(Vec::new());

/// Absolute moves of display `display_id`'s viewer land in `region` (points:
/// x, y, width, height), a window's place.
pub(crate) fn set_region_for(display_id: &str, region: (f64, f64, f64, f64)) {
    let mut all = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|(d, _)| d != display_id);
    all.push((display_id.to_string(), region));
}

/// The pointer's place on the desktop (points).
pub(crate) fn desktop_pointer() -> (i32, i32) {
    let p = pointer();
    (p.x.round() as i32, p.y.round() as i32)
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceButtonState(state: i32, button: u32) -> u8;
}

/// Whether the left button is down now (whoever pressed it).
pub(crate) fn left_button_held() -> bool {
    // kCGEventSourceStateCombinedSessionState, kCGMouseButtonLeft.
    unsafe { CGEventSourceButtonState(0, 0) != 0 }
}

pub(crate) fn display_point(
    display: Option<&str>,
    x: i32,
    y: i32,
    reference: (i32, i32),
) -> CGPoint {
    let region = display.and_then(|d| {
        REGIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(id, _)| id == d).map(|(_, r)| *r)
    });
    if let Some((rx, ry, rw, rh)) = region {
        let px = rx + (x as f64 + 0.5) * rw / reference.0.max(1) as f64;
        let py = ry + (y as f64 + 0.5) * rh / reference.1.max(1) as f64;
        return clamp_to_desktop(CGPoint::new(px, py));
    }
    let id = display
        .and_then(|d| d.parse::<u32>().ok())
        .unwrap_or_else(|| CGDisplay::main().id);
    let r = CGDisplay::new(id).bounds();
    let r = if r.size.width > 0.0 {
        r
    } else {
        CGDisplay::main().bounds()
    };
    let px = r.origin.x + x as f64 * r.size.width / reference.0.max(1) as f64;
    let py = r.origin.y + y as f64 * r.size.height / reference.1.max(1) as f64;
    clamp_to_desktop(CGPoint::new(px, py))
}

/// The bit of a held button, its Quartz button and its event types.
fn button_kind(
    button: u32,
) -> Option<(
    u32,
    CGMouseButton,
    i64,
    CGEventType,
    CGEventType,
    CGEventType,
)> {
    Some(match button {
        1 => (
            1,
            CGMouseButton::Left,
            0,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGEventType::LeftMouseDragged,
        ),
        3 => (
            2,
            CGMouseButton::Right,
            1,
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGEventType::RightMouseDragged,
        ),
        2 => (
            4,
            CGMouseButton::Center,
            2,
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            CGEventType::OtherMouseDragged,
        ),
        // Back / forward.
        8 | 9 => (
            if button == 8 { 8 } else { 16 },
            CGMouseButton::Center,
            if button == 8 { 3 } else { 4 },
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            CGEventType::OtherMouseDragged,
        ),
        _ => return None,
    })
}

/// The modifier flag of a macOS key code, if it is a modifier key.
fn modifier_flag(key: u16) -> Option<CGEventFlags> {
    Some(match key {
        0x38 | 0x3C => CGEventFlags::CGEventFlagShift,
        0x3B | 0x3E => CGEventFlags::CGEventFlagControl,
        0x3A | 0x3D => CGEventFlags::CGEventFlagAlternate,
        0x37 | 0x36 => CGEventFlags::CGEventFlagCommand,
        0x39 => CGEventFlags::CGEventFlagAlphaShift,
        0x3F => CGEventFlags::CGEventFlagSecondaryFn,
        _ => return None,
    })
}

impl MacInput {
    pub(crate) fn new() -> Self {
        if !accessibility_allowed() {
            log::warn!(
                "Accessibility is not allowed for this program: macOS will drop the mouse and keyboard \
                 (System Settings > Privacy & Security > Accessibility)"
            );
        }
        Self {
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A move to `to`: "dragged" while a button is held.
    fn move_to(&self, to: CGPoint, delta: Option<(i32, i32)>) {
        let held = self.state().held;
        let flags = self.state().flags;
        let (kind, button) = if held & 1 != 0 {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left)
        } else if held & 2 != 0 {
            (CGEventType::RightMouseDragged, CGMouseButton::Right)
        } else if held != 0 {
            (CGEventType::OtherMouseDragged, CGMouseButton::Center)
        } else {
            (CGEventType::MouseMoved, CGMouseButton::Left)
        };
        let Some(src) = source() else { return };
        if let Ok(e) = CGEvent::new_mouse_event(src, kind, to, button) {
            if let Some((dx, dy)) = delta {
                // Games read the deltas (pointer lock).
                e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx as i64);
                e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy as i64);
            }
            e.set_flags(CGEventFlags::from_bits_truncate(flags));
            e.post(CGEventTapLocation::HID);
        }
    }

    pub(crate) fn move_relative(&self, dx: i32, dy: i32) {
        // From where the last move put it a moment ago: the system may still
        // report the place before it (moves come up to 1000 a second), and a
        // move counted from there was lost.
        let at = pointer();
        let (x, y) = crate::input::relative_start((at.x, at.y));
        let to = clamp_to_desktop(CGPoint::new(x + dx as f64, y + dy as f64));
        self.move_to(to, Some((dx, dy)));
        crate::input::relative_placed(Some((to.x, to.y)));
    }

    pub(crate) fn move_absolute(
        &self,
        display: Option<&str>,
        x: i32,
        y: i32,
        reference: (i32, i32),
    ) {
        self.move_to(display_point(display, x, y, reference), None);
    }

    pub(crate) fn button(&self, button: u32, is_press: bool) {
        // Wheel steps: 4 up, 5 down, 6 left, 7 right.
        if (4..=7).contains(&button) {
            if is_press {
                let (v, h) = match button {
                    4 => (1, 0),
                    5 => (-1, 0),
                    6 => (0, 1),
                    _ => (0, -1),
                };
                self.scroll(v, h);
            }
            return;
        }
        let Some((bit, which, number, down, up, _)) = button_kind(button) else {
            return;
        };
        let at = pointer();
        let (count, flags) = {
            let mut st = self.state();
            if is_press {
                let now = Instant::now();
                let count = match st.last_click {
                    Some((b, p, t, n))
                        if b == button
                            && now.duration_since(t) < MULTI_CLICK_TIME
                            && (p.x - at.x).abs() <= MULTI_CLICK_DISTANCE
                            && (p.y - at.y).abs() <= MULTI_CLICK_DISTANCE =>
                    {
                        n + 1
                    }
                    _ => 1,
                };
                st.last_click = Some((button, at, now, count));
                st.click_count = count;
                st.held |= bit;
            } else {
                st.held &= !bit;
            }
            (st.click_count.max(1), st.flags)
        };
        let Some(src) = source() else { return };
        if let Ok(e) = CGEvent::new_mouse_event(src, if is_press { down } else { up }, at, which) {
            e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, count);
            e.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, number);
            e.set_flags(CGEventFlags::from_bits_truncate(flags));
            e.post(CGEventTapLocation::HID);
        }
    }

    /// Wheel steps (one per notch), vertical and horizontal.
    pub(crate) fn scroll(&self, vertical: i32, horizontal: i32) {
        let Some(src) = source() else { return };
        if let Ok(e) =
            CGEvent::new_scroll_event(src, ScrollEventUnit::LINE, 2, vertical, horizontal, 0)
        {
            e.set_flags(CGEventFlags::from_bits_truncate(self.state().flags));
            e.post(CGEventTapLocation::HID);
        }
    }

    /// A key, from a Windows virtual-key code (what the clients send).
    pub(crate) fn key(&self, vk: u16, is_press: bool) {
        let Some(code) = vk_to_mac(vk) else {
            log::debug!("no macOS key for VK 0x{vk:02x}");
            return;
        };
        let flags = {
            let mut st = self.state();
            if let Some(flag) = modifier_flag(code) {
                if code == 0x39 {
                    // Caps Lock toggles on its press.
                    if is_press {
                        st.flags ^= flag.bits();
                    }
                } else if is_press {
                    st.flags |= flag.bits();
                } else {
                    st.flags &= !flag.bits();
                }
            }
            st.flags
        };
        log::debug!("key vk=0x{vk:02x} mac=0x{code:02x} down={is_press} flags=0x{flags:x}");
        let Some(src) = source() else { return };
        if let Ok(e) = CGEvent::new_keyboard_event(src, code, is_press) {
            let mut f = CGEventFlags::from_bits_truncate(flags);
            if is_numeric_pad(code) {
                f |= CGEventFlags::CGEventFlagNumericPad;
            }
            e.set_flags(f);
            e.post(CGEventTapLocation::HID);
        }
    }

    /// Types text as characters, whatever the keyboard layout.
    pub(crate) fn type_text(&self, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        // Quartz takes up to 20 UTF-16 units per event.
        for chunk in units.chunks(20) {
            for down in [true, false] {
                let Some(src) = source() else { return };
                if let Ok(e) = CGEvent::new_keyboard_event(src, 0, down) {
                    e.set_string_from_utf16_unchecked(chunk);
                    e.post(CGEventTapLocation::HID);
                }
            }
        }
    }

    /// Whether Caps Lock is on.
    pub(crate) fn caps_lock(&self) -> bool {
        self.state().flags & CGEventFlags::CGEventFlagAlphaShift.bits() != 0
    }
}

/// Whether macOS lets this program post input events (Accessibility).
pub(crate) fn accessibility_allowed() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    unsafe { AXIsProcessTrusted() }
}

fn is_numeric_pad(code: u16) -> bool {
    matches!(code, 0x41 | 0x43 | 0x45 | 0x47 | 0x4B | 0x4C | 0x4E | 0x51..=0x59 | 0x5B | 0x5C | 0x7B..=0x7E)
}

/// The macOS virtual key code (kVK_*, Carbon HIToolbox/Events.h) of a
/// Windows virtual-key code. The Windows key is Command and Alt is Option,
/// as on an Apple keyboard used with Windows.
pub(crate) fn vk_to_mac(vk: u16) -> Option<u16> {
    Some(match vk {
        // Letters.
        0x41 => 0x00, // A
        0x42 => 0x0B, // B
        0x43 => 0x08, // C
        0x44 => 0x02, // D
        0x45 => 0x0E, // E
        0x46 => 0x03, // F
        0x47 => 0x05, // G
        0x48 => 0x04, // H
        0x49 => 0x22, // I
        0x4A => 0x26, // J
        0x4B => 0x28, // K
        0x4C => 0x25, // L
        0x4D => 0x2E, // M
        0x4E => 0x2D, // N
        0x4F => 0x1F, // O
        0x50 => 0x23, // P
        0x51 => 0x0C, // Q
        0x52 => 0x0F, // R
        0x53 => 0x01, // S
        0x54 => 0x11, // T
        0x55 => 0x20, // U
        0x56 => 0x09, // V
        0x57 => 0x0D, // W
        0x58 => 0x07, // X
        0x59 => 0x10, // Y
        0x5A => 0x06, // Z
        // Digits.
        0x30 => 0x1D,
        0x31 => 0x12,
        0x32 => 0x13,
        0x33 => 0x14,
        0x34 => 0x15,
        0x35 => 0x17,
        0x36 => 0x16,
        0x37 => 0x1A,
        0x38 => 0x1C,
        0x39 => 0x19,
        // Editing and navigation.
        0x08 => 0x33, // Backspace → Delete
        0x09 => 0x30, // Tab
        0x0D => 0x24, // Enter → Return
        0x1B => 0x35, // Escape
        0x20 => 0x31, // Space
        0x21 => 0x74, // Page Up
        0x22 => 0x79, // Page Down
        0x23 => 0x77, // End
        0x24 => 0x73, // Home
        0x25 => 0x7B, // Left
        0x26 => 0x7E, // Up
        0x27 => 0x7C, // Right
        0x28 => 0x7D, // Down
        0x2D => 0x72, // Insert → Help
        0x2E => 0x75, // Delete → Forward Delete
        0x14 => 0x39, // Caps Lock
        // Modifiers (generic ones are the left keys).
        0x10 | 0xA0 => 0x38, // Shift
        0xA1 => 0x3C,        // Right Shift
        0x11 | 0xA2 => 0x3B, // Control
        0xA3 => 0x3E,        // Right Control
        0x12 | 0xA4 => 0x3A, // Alt → Option
        0xA5 => 0x3D,        // Right Alt → Right Option
        0x5B => 0x37,        // Left Windows → Command
        0x5C => 0x36,        // Right Windows → Right Command
        // Keypad.
        0x60 => 0x52,
        0x61 => 0x53,
        0x62 => 0x54,
        0x63 => 0x55,
        0x64 => 0x56,
        0x65 => 0x57,
        0x66 => 0x58,
        0x67 => 0x59,
        0x68 => 0x5B,
        0x69 => 0x5C,
        0x6A => 0x43, // *
        0x6B => 0x45, // +
        0x6D => 0x4E, // -
        0x6E => 0x41, // .
        0x6F => 0x4B, // /
        0x90 => 0x47, // Num Lock → Clear
        // Function keys.
        0x70 => 0x7A,
        0x71 => 0x78,
        0x72 => 0x63,
        0x73 => 0x76,
        0x74 => 0x60,
        0x75 => 0x61,
        0x76 => 0x62,
        0x77 => 0x64,
        0x78 => 0x65,
        0x79 => 0x6D,
        0x7A => 0x67,
        0x7B => 0x6F,
        0x7C => 0x69, // F13
        0x7D => 0x6B, // F14
        0x7E => 0x71, // F15
        0x7F => 0x6A, // F16
        0x80 => 0x40, // F17
        0x81 => 0x4F, // F18
        0x82 => 0x50, // F19
        0x83 => 0x5A, // F20
        // Volume.
        0xAD => 0x4A,
        0xAE => 0x49,
        0xAF => 0x48,
        // Punctuation (US layout positions).
        0xBA => 0x29, // ;
        0xBB => 0x18, // =
        0xBC => 0x2B, // ,
        0xBD => 0x1B, // -
        0xBE => 0x2F, // .
        0xBF => 0x2C, // /
        0xC0 => 0x32, // `
        0xDB => 0x21, // [
        0xDC => 0x2A, // \
        0xDD => 0x1E, // ]
        0xDE => 0x27, // '
        0xE2 => 0x0A, // ISO section key
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::vk_to_mac;

    #[test]
    fn windows_keys_have_mac_codes() {
        assert_eq!(vk_to_mac(0x41), Some(0x00)); // A
        assert_eq!(vk_to_mac(0x5A), Some(0x06)); // Z
        assert_eq!(vk_to_mac(0x0D), Some(0x24)); // Return
        assert_eq!(vk_to_mac(0x5B), Some(0x37)); // Windows → Command
        assert_eq!(vk_to_mac(0x12), Some(0x3A)); // Alt → Option
                                                 // Every letter and digit has a key, and no two share one.
        let mut seen = std::collections::HashSet::new();
        for vk in (0x30..=0x39).chain(0x41..=0x5A) {
            assert!(seen.insert(vk_to_mac(vk).expect("mapped")), "VK 0x{vk:02x}");
        }
    }
}
