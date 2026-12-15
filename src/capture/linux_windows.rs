//! The desktop's application windows on Linux, whichever desktop this is:
//! KDE Plasma on Wayland through KWin (`linux_kwin`), GNOME on Wayland
//! through the agent's GNOME Shell extension and Mutter (`linux_gnome`), an
//! X11 desktop through EWMH (`linux_x11win`). The agent's application
//! windows use this.

pub use super::linux_kwin::{parse_window_id, screen_locked, state, KwinWindow as DesktopWindow};
use super::{linux_gnome as gnome, linux_kwin as kwin, linux_x11win as x11};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Desktop {
    Kwin,
    Gnome,
    X11,
}

/// Which desktop lists and streams the windows here, if any.
pub fn desktop() -> Option<Desktop> {
    // A Wayland session's windows are its compositor's (KWin's or, through
    // the extension, Mutter's); an X11 session's the window manager's.
    let wayland = std::env::var("WAYLAND_DISPLAY").is_ok_and(|w| !w.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
    if wayland {
        if kwin::available() {
            Some(Desktop::Kwin)
        } else {
            gnome::available().then_some(Desktop::Gnome)
        }
    } else {
        x11::available().then_some(Desktop::X11)
    }
}

pub fn available() -> bool {
    desktop().is_some()
}

pub fn windows() -> Vec<DesktopWindow> {
    match desktop() {
        Some(Desktop::Kwin) => kwin::windows(),
        Some(Desktop::Gnome) => gnome::windows(),
        Some(Desktop::X11) => x11::windows(),
        None => Vec::new(),
    }
}

pub fn window(handle: isize) -> Option<DesktopWindow> {
    match desktop()? {
        Desktop::Kwin => kwin::window(handle),
        Desktop::Gnome => gnome::window(handle),
        Desktop::X11 => x11::window(handle),
    }
}

pub fn set_state(handle: isize, flags: u32, on: bool) {
    match desktop() {
        Some(Desktop::Kwin) => kwin::set_state(handle, flags, on),
        Some(Desktop::Gnome) => gnome::set_state(handle, flags, on),
        Some(Desktop::X11) => x11::set_state(handle, flags, on),
        None => {}
    }
}

pub fn close(handle: isize) {
    match desktop() {
        Some(Desktop::Kwin) => kwin::close(handle),
        Some(Desktop::Gnome) => gnome::close(handle),
        Some(Desktop::X11) => x11::close(handle),
        None => {}
    }
}

/// Gives window `handle` the size `width`x`height`, its frame included.
pub fn resize(handle: isize, width: u32, height: u32) {
    match desktop() {
        Some(Desktop::Kwin) => kwin::resize(handle, width, height),
        Some(Desktop::Gnome) => gnome::resize(handle, width, height),
        Some(Desktop::X11) => x11::resize(handle, width, height),
        None => {}
    }
}
