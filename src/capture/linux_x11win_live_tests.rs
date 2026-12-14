//! Live cases of `linux_x11win` on a real X server with an EWMH window
//! manager (`DISPLAY`): kwin_x11 on Xvfb (`scripts/test-x11-windows.sh`),
//! or a real desktop (Cinnamon's Muffin on the test laptop). The test makes
//! its own windows through a connection of its own (solid colours, the
//! properties applications set), so no application is needed.
//!
//! `cargo test --lib x11_live -- --ignored --nocapture --test-threads=1`
//!
//! Every case runs, the failures are listed at the end. Cases:
//!  1. listed: title, pid, class, frame, not a dialog, not skipped
//!  2. app ids: _GTK_APPLICATION_ID, _BAMF_DESKTOP_FILE, the class
//!  3. a dialog names its parent (WM_TRANSIENT_FOR)
//!  4. docks and skip-taskbar windows are marked SKIP_TASKBAR
//!  5. activating a window
//!  6. the first picture: the window's size, its colour
//!  7. a window covered by another is still captured
//!  8. GTK's shadow is cut off (client-side decorations)
//!  9. resizing: the exact size asked for, the pictures follow
//! 10. moving: the pictures keep their size, the input mapping follows
//! 11. maximising and restoring
//! 12. minimising: no picture, no error; shown again: pictures again
//! 13. full screen
//! 14. closing asks the window (WM_DELETE_WINDOW)
//! 15. a window destroyed while streamed ends the stream
//! 16. windows coming and going while listed

use super::*;
use crate::capture::linux_kwin::state;
use std::ffi::CString;

/// The test's own connection and the windows it made.
struct Desk {
    dpy: *mut xlib::Display,
    root: xlib::Window,
    windows: Vec<xlib::Window>,
}

#[derive(Default)]
struct Spec<'a> {
    title: &'a str,
    class: &'a str,
    at: (i32, i32),
    size: (u32, u32),
    /// 0xRRGGBB.
    color: u64,
    transient_for: Option<xlib::Window>,
    window_type: Option<&'a str>,
    /// _NET_WM_STATE atoms set before mapping.
    states: &'a [&'a str],
    gtk_extents: Option<[i32; 4]>,
    gtk_app_id: Option<&'a str>,
    bamf: Option<&'a str>,
    /// No frame of the window manager (_MOTIF_WM_HINTS), as a GTK window
    /// with client-side decorations asks.
    undecorated: bool,
    /// Takes WM_DELETE_WINDOW.
    delete_protocol: bool,
}

impl Desk {
    fn open() -> Self {
        unsafe {
            xlib::XInitThreads();
            let dpy = xlib::XOpenDisplay(ptr::null());
            assert!(!dpy.is_null(), "no X display (DISPLAY)");
            Self {
                dpy,
                root: xlib::XDefaultRootWindow(dpy),
                windows: Vec::new(),
            }
        }
    }

    fn atom(&self, name: &str) -> xlib::Atom {
        let c = CString::new(name).unwrap();
        unsafe { xlib::XInternAtom(self.dpy, c.as_ptr(), xlib::False) }
    }

    fn set_longs(&self, w: xlib::Window, prop: &str, kind: &str, values: &[c_long]) {
        unsafe {
            xlib::XChangeProperty(
                self.dpy,
                w,
                self.atom(prop),
                self.atom(kind),
                32,
                xlib::PropModeReplace,
                values.as_ptr() as *const c_uchar,
                values.len() as c_int,
            );
        }
    }

    fn set_string(&self, w: xlib::Window, prop: &str, value: &str) {
        unsafe {
            xlib::XChangeProperty(
                self.dpy,
                w,
                self.atom(prop),
                self.atom("UTF8_STRING"),
                8,
                xlib::PropModeReplace,
                value.as_ptr(),
                value.len() as c_int,
            );
        }
    }

    /// Makes and shows a window; returns it once the window manager lists it.
    async fn window(&mut self, spec: Spec<'_>) -> Result<xlib::Window, String> {
        let w = unsafe {
            let w = xlib::XCreateSimpleWindow(
                self.dpy,
                self.root,
                spec.at.0,
                spec.at.1,
                spec.size.0,
                spec.size.1,
                0,
                0,
                spec.color as c_ulong,
            );
            let title = CString::new(spec.title).unwrap();
            xlib::XStoreName(self.dpy, w, title.as_ptr());
            self.set_string(w, "_NET_WM_NAME", spec.title);
            let class = CString::new(spec.class).unwrap();
            let name = CString::new(spec.class.to_lowercase()).unwrap();
            let mut hint = xlib::XClassHint {
                res_name: name.as_ptr() as *mut _,
                res_class: class.as_ptr() as *mut _,
            };
            xlib::XSetClassHint(self.dpy, w, &mut hint);
            self.set_longs(
                w,
                "_NET_WM_PID",
                "CARDINAL",
                &[std::process::id() as c_long],
            );
            // Placed where asked (a program-given position).
            let mut size_hints: xlib::XSizeHints = std::mem::zeroed();
            size_hints.flags = xlib::USPosition | xlib::USSize | xlib::PPosition | xlib::PSize;
            size_hints.x = spec.at.0;
            size_hints.y = spec.at.1;
            size_hints.width = spec.size.0 as c_int;
            size_hints.height = spec.size.1 as c_int;
            xlib::XSetWMNormalHints(self.dpy, w, &mut size_hints);
            if let Some(parent) = spec.transient_for {
                xlib::XSetTransientForHint(self.dpy, w, parent);
            }
            if let Some(kind) = spec.window_type {
                let t = self.atom(kind) as c_long;
                self.set_longs(w, "_NET_WM_WINDOW_TYPE", "ATOM", &[t]);
            }
            if !spec.states.is_empty() {
                let atoms: Vec<c_long> =
                    spec.states.iter().map(|s| self.atom(s) as c_long).collect();
                self.set_longs(w, "_NET_WM_STATE", "ATOM", &atoms);
            }
            if let Some(e) = spec.gtk_extents {
                self.set_longs(w, "_GTK_FRAME_EXTENTS", "CARDINAL", &e.map(|v| v as c_long));
            }
            if let Some(id) = spec.gtk_app_id {
                self.set_string(w, "_GTK_APPLICATION_ID", id);
            }
            if let Some(path) = spec.bamf {
                self.set_string(w, "_BAMF_DESKTOP_FILE", path);
            }
            if spec.undecorated {
                // flags: decorations; decorations: none.
                self.set_longs(w, "_MOTIF_WM_HINTS", "_MOTIF_WM_HINTS", &[2, 0, 0, 0, 0]);
            }
            if spec.delete_protocol {
                let mut delete = self.atom("WM_DELETE_WINDOW");
                xlib::XSetWMProtocols(self.dpy, w, &mut delete, 1);
            }
            xlib::XMapWindow(self.dpy, w);
            xlib::XSync(self.dpy, xlib::False);
            w
        };
        self.windows.push(w);
        wait_for(&format!("\"{}\" listed", spec.title), || {
            window(w as isize).is_some()
        })
        .await?;
        // The window manager places it and draws its frame.
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(w)
    }

    /// Paints `rect` of window `w` in `color` (0xRRGGBB).
    fn fill(&self, w: xlib::Window, rect: (i32, i32, u32, u32), color: u64) {
        unsafe {
            let gc = xlib::XCreateGC(self.dpy, w, 0, ptr::null_mut());
            xlib::XSetForeground(self.dpy, gc, color as c_ulong);
            xlib::XFillRectangle(self.dpy, w, gc, rect.0, rect.1, rect.2, rect.3);
            xlib::XFreeGC(self.dpy, gc);
            xlib::XSync(self.dpy, xlib::False);
        }
    }

    fn destroy(&mut self, w: xlib::Window) {
        unsafe {
            xlib::XDestroyWindow(self.dpy, w);
            xlib::XSync(self.dpy, xlib::False);
        }
        self.windows.retain(|&x| x != w);
    }

    /// Whether `w` was sent WM_DELETE_WINDOW.
    fn delete_asked(&self, w: xlib::Window) -> bool {
        unsafe {
            let mut event: xlib::XEvent = std::mem::zeroed();
            while xlib::XCheckTypedWindowEvent(self.dpy, w, xlib::ClientMessage, &mut event) != 0 {
                let m = event.client_message;
                if m.data.get_long(0) as xlib::Atom == self.atom("WM_DELETE_WINDOW") {
                    return true;
                }
            }
            false
        }
    }

    fn move_to(&self, w: xlib::Window, x: i32, y: i32) {
        // As a person dragging it: through the window manager.
        let a = self.atom("_NET_MOVERESIZE_WINDOW");
        unsafe {
            let mut ev: xlib::XClientMessageEvent = std::mem::zeroed();
            ev.type_ = xlib::ClientMessage;
            ev.window = w;
            ev.message_type = a;
            ev.format = 32;
            ev.data.set_long(0, (1 << 8) | (1 << 9) | (2 << 12));
            ev.data.set_long(1, x as c_long);
            ev.data.set_long(2, y as c_long);
            let mut event = xlib::XEvent { client_message: ev };
            xlib::XSendEvent(
                self.dpy,
                self.root,
                xlib::False,
                xlib::SubstructureRedirectMask | xlib::SubstructureNotifyMask,
                &mut event,
            );
            xlib::XSync(self.dpy, xlib::False);
        }
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        unsafe {
            for &w in &self.windows {
                xlib::XDestroyWindow(self.dpy, w);
            }
            xlib::XCloseDisplay(self.dpy);
        }
    }
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) -> Result<(), String> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        if ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    Err(format!("timed out waiting for {what}"))
}

macro_rules! ensure {
    ($cond:expr, $($fmt:tt)+) => {
        if !$cond {
            return Err(format!($($fmt)+));
        }
    };
}

fn listed(w: xlib::Window) -> Result<KwinWindow, String> {
    window(w as isize).ok_or_else(|| format!("window {w:#x} not listed"))
}

/// The colour (0xRRGGBB) at `(x, y)` of a BGRA picture.
fn color_at(frame: &CapturedFrame, x: u32, y: u32) -> Option<u64> {
    let GpuBuffer::CpuBuffer { data, stride, .. } = &frame.buffer else {
        return None;
    };
    let i = (y * stride + x * 4) as usize;
    let p = data.get(i..i + 4)?;
    Some(((p[2] as u64) << 16) | ((p[1] as u64) << 8) | p[0] as u64)
}

/// The next picture with something in it (skipping "nothing new" ones and
/// following a size change as the pipeline does).
async fn picture(capture: &mut X11WindowCapture, id: &str) -> Result<CapturedFrame, String> {
    for _ in 0..60 {
        match capture.next_frame().await {
            Ok(f) if f.width > 0 => return Ok(f),
            Ok(_) => tokio::time::sleep(Duration::from_millis(30)).await,
            Err(MediaError::CaptureReinit) => {
                capture.stop().await.map_err(|e| e.to_string())?;
                capture
                    .start(id, &StreamConfig::default())
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Err(e) => return Err(format!("next_frame: {e}")),
        }
    }
    Err("no picture".into())
}

async fn streamed(w: xlib::Window) -> Result<(X11WindowCapture, String), String> {
    let id = format!("window:{}", w);
    let mut capture = X11WindowCapture::new().map_err(|e| e.to_string())?;
    capture
        .start(&id, &StreamConfig::default())
        .await
        .map_err(|e| e.to_string())?;
    Ok((capture, id))
}

const RED: u64 = 0xd02020;
const BLUE: u64 = 0x2040d0;
const GREEN: u64 = 0x20b040;
const BLACK: u64 = 0x000000;

fn near(a: u64, b: u64) -> bool {
    let c = |v: u64, s: u32| ((v >> s) & 0xff) as i32;
    (0..3).all(|i| (c(a, i * 8) - c(b, i * 8)).abs() <= 6)
}

#[tokio::test]
#[ignore]
async fn x11_live_suite() {
    let _ = env_logger::builder().is_test(true).try_init();
    assert!(
        available(),
        "no X11 desktop with an EWMH window manager here (DISPLAY)"
    );
    // A locked screen gives no pictures (on purpose: the lock screen is not
    // shown through an application's window).
    assert!(
        !crate::capture::linux_kwin::screen_locked(),
        "the screen is locked: unlock it first"
    );
    let mut desk = Desk::open();
    let mut results: Vec<(&str, Result<(), String>)> = Vec::new();

    macro_rules! case {
        ($name:expr, $body:expr) => {{
            let r: Result<(), String> = $body.await;
            println!(
                "{} {}{}",
                if r.is_ok() { "ok  " } else { "FAIL" },
                $name,
                r.as_ref()
                    .err()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            );
            results.push(($name, r));
        }};
    }

    let main = desk
        .window(Spec {
            title: "Lunaris test main",
            class: "LunarisTestMain",
            at: (120, 120),
            size: (500, 360),
            color: RED,
            delete_protocol: true,
            ..Default::default()
        })
        .await
        .expect("the main test window");

    case!("1 listed with its frame", async {
        let w = listed(main)?;
        ensure!(w.title == "Lunaris test main", "title {:?}", w.title);
        ensure!(w.pid == std::process::id(), "pid {}", w.pid);
        ensure!(w.app_id == "LunarisTestMain", "app id {:?}", w.app_id);
        ensure!(w.parent.is_none(), "parent {:?}", w.parent);
        ensure!(
            w.state & state::SKIP_TASKBAR == 0,
            "skipped: {:#x}",
            w.state
        );
        ensure!(
            (w.client_geometry.2, w.client_geometry.3) == (500, 360),
            "client {:?}",
            w.client_geometry
        );
        ensure!(
            w.geometry.2 >= 500 && w.geometry.3 > 360,
            "no frame around it: {:?}",
            w.geometry
        );
        ensure!(
            w.geometry.1 < w.client_geometry.1,
            "title bar above: {:?} / {:?}",
            w.geometry,
            w.client_geometry
        );
        Ok(())
    });

    case!("2 app ids", async {
        let gtk = desk
            .window(Spec {
                title: "gtk id",
                class: "Whatever",
                at: (60, 60),
                size: (200, 120),
                color: BLUE,
                gtk_app_id: Some("org.example.Gtk"),
                ..Default::default()
            })
            .await?;
        let bamf = desk
            .window(Spec {
                title: "bamf id",
                class: "Whatever",
                at: (80, 80),
                size: (200, 120),
                color: BLUE,
                bamf: Some("/usr/share/applications/example-bamf.desktop"),
                ..Default::default()
            })
            .await?;
        let (g, b) = (listed(gtk)?, listed(bamf)?);
        desk.destroy(gtk);
        desk.destroy(bamf);
        ensure!(g.app_id == "org.example.Gtk", "gtk: {:?}", g.app_id);
        ensure!(b.app_id == "example-bamf", "bamf: {:?}", b.app_id);
        Ok(())
    });

    case!("3 a dialog names its parent", async {
        let d = desk
            .window(Spec {
                title: "Lunaris test dialog",
                class: "LunarisTestMain",
                at: (200, 200),
                size: (240, 160),
                color: GREEN,
                transient_for: Some(main),
                window_type: Some("_NET_WM_WINDOW_TYPE_DIALOG"),
                ..Default::default()
            })
            .await?;
        let w = listed(d)?;
        desk.destroy(d);
        ensure!(
            w.parent == Some(main as isize),
            "parent {:?}, main {main:#x}",
            w.parent
        );
        // (Muffin marks a dialog skip-taskbar: fine, it is shown through its parent.)
        Ok(())
    });

    case!("4 docks and skip-taskbar windows", async {
        let dock = desk
            .window(Spec {
                title: "dock",
                class: "Dock",
                at: (0, 0),
                size: (300, 30),
                color: BLACK,
                window_type: Some("_NET_WM_WINDOW_TYPE_DOCK"),
                ..Default::default()
            })
            .await;
        let skip = desk
            .window(Spec {
                title: "skip",
                class: "Skip",
                at: (90, 90),
                size: (200, 120),
                color: BLACK,
                states: &["_NET_WM_STATE_SKIP_TASKBAR"],
                ..Default::default()
            })
            .await?;
        let s = listed(skip)?;
        desk.destroy(skip);
        ensure!(
            s.state & state::SKIP_TASKBAR != 0,
            "skip-taskbar not marked: {:#x}",
            s.state
        );
        // Some window managers do not list docks at all: also fine.
        if let Ok(dock) = dock {
            let d = window(dock as isize);
            desk.destroy(dock);
            ensure!(
                d.as_ref()
                    .is_none_or(|d| d.state & state::SKIP_TASKBAR != 0),
                "dock listed as an application: {d:?}"
            );
        }
        Ok(())
    });

    case!("5 activating a window", async {
        let other = desk
            .window(Spec {
                title: "other",
                class: "Other",
                at: (700, 400),
                size: (200, 120),
                color: BLUE,
                ..Default::default()
            })
            .await?;
        set_state(other as isize, state::ACTIVE, true);
        let r1 = wait_for("the other window active", || {
            window(other as isize).is_some_and(|w| w.state & state::ACTIVE != 0)
        })
        .await;
        set_state(main as isize, state::ACTIVE, true);
        let r2 = wait_for("the main window active", || {
            listed(main).is_ok_and(|w| w.state & state::ACTIVE != 0)
        })
        .await;
        desk.destroy(other);
        r1?;
        r2
    });

    case!("6 the first picture", async {
        let (mut capture, id) = streamed(main).await?;
        let f = picture(&mut capture, &id).await?;
        let w = listed(main)?;
        ensure!(
            (f.width, f.height) == (w.geometry.2, w.geometry.3),
            "picture {}x{}, window {:?}",
            f.width,
            f.height,
            w.geometry
        );
        // The client area's middle, in picture coordinates.
        let (cx, cy) = (
            (w.client_geometry.0 - w.geometry.0) as u32 + 250,
            (w.client_geometry.1 - w.geometry.1) as u32 + 180,
        );
        let c = color_at(&f, cx, cy).unwrap_or(0);
        ensure!(
            near(c, RED),
            "colour {c:06x} at the middle, not the window's {RED:06x}"
        );
        capture.stop().await.ok();
        Ok(())
    });

    case!("7 covered by another window", async {
        let w = listed(main)?;
        let cover = desk
            .window(Spec {
                title: "cover",
                class: "Cover",
                at: (w.client_geometry.0, w.client_geometry.1),
                size: (500, 360),
                color: BLUE,
                ..Default::default()
            })
            .await?;
        set_state(cover as isize, state::ACTIVE, true);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (mut capture, id) = streamed(main).await?;
        let f = picture(&mut capture, &id).await?;
        capture.stop().await.ok();
        desk.destroy(cover);
        let (cx, cy) = (
            (w.client_geometry.0 - w.geometry.0) as u32 + 250,
            (w.client_geometry.1 - w.geometry.1) as u32 + 180,
        );
        let c = color_at(&f, cx, cy).unwrap_or(0);
        ensure!(
            near(c, RED),
            "colour {c:06x}: the cover shows through (not {RED:06x})"
        );
        Ok(())
    });

    case!("8 GTK's shadow is cut off", async {
        // A 340x240 X window: a 20 px "shadow" (black) around a green
        // window, no frame of the window manager.
        let csd = desk
            .window(Spec {
                title: "csd",
                class: "Csd",
                at: (300, 150),
                size: (340, 240),
                color: BLACK,
                gtk_extents: Some([20, 20, 20, 20]),
                undecorated: true,
                ..Default::default()
            })
            .await?;
        desk.fill(csd, (20, 20, 300, 200), GREEN);
        let w = listed(csd)?;
        let (mut capture, id) = streamed(csd).await?;
        desk.fill(csd, (20, 20, 300, 200), GREEN);
        let f = picture(&mut capture, &id).await?;
        capture.stop().await.ok();
        desk.destroy(csd);
        ensure!(
            (w.client_geometry.2, w.client_geometry.3) == (300, 200),
            "client {:?}",
            w.client_geometry
        );
        ensure!(
            w.geometry == w.client_geometry,
            "a frame around a window drawing its own: {:?}",
            w.geometry
        );
        ensure!(
            (f.width, f.height) == (300, 200),
            "picture {}x{}",
            f.width,
            f.height
        );
        for (x, y) in [(0, 0), (299, 0), (0, 199), (299, 199), (150, 100)] {
            let c = color_at(&f, x, y).unwrap_or(0);
            ensure!(
                near(c, GREEN),
                "colour {c:06x} at ({x}, {y}): the shadow is in the picture"
            );
        }
        Ok(())
    });

    case!("9 resizing", async {
        let before = listed(main)?;
        let (mut capture, id) = streamed(main).await?;
        let want = (before.geometry.2 + 120, before.geometry.3 + 80);
        resize(main as isize, want.0, want.1);
        wait_for("the new size", || {
            listed(main).is_ok_and(|w| (w.geometry.2, w.geometry.3) == want)
        })
        .await?;
        let mut size_change = false;
        let mut last = None;
        for _ in 0..40 {
            match capture.next_frame().await {
                Err(MediaError::CaptureReinit) => {
                    size_change = true;
                    capture.stop().await.map_err(|e| e.to_string())?;
                    capture
                        .start(&id, &StreamConfig::default())
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(f) if f.width > 0 && size_change => {
                    last = Some((f.width, f.height));
                    let c = color_at(&f, f.width / 2, f.height / 2).unwrap_or(0);
                    ensure!(near(c, RED), "after resizing, colour {c:06x} in the middle");
                    break;
                }
                Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                Err(e) => return Err(e.to_string()),
            }
        }
        ensure!(size_change, "no re-initialisation for the new size");
        ensure!(last == Some(want), "pictures {last:?}, window {want:?}");
        ensure!(
            capture
                .stream_size()
                .is_some_and(|s| s.0 % 16 == 0 && s.1 % 16 == 0),
            "stream size {:?}",
            capture.stream_size()
        );
        // Back to the first size for the other cases.
        resize(main as isize, before.geometry.2, before.geometry.3);
        wait_for("the first size again", || {
            listed(main).is_ok_and(|w| {
                (w.geometry.2, w.geometry.3) == (before.geometry.2, before.geometry.3)
            })
        })
        .await?;
        capture.stop().await.ok();
        Ok(())
    });

    case!("10 moving", async {
        let (mut capture, id) = streamed(main).await?;
        let f = picture(&mut capture, &id).await?;
        let size = (f.width, f.height);
        for i in 0..40 {
            desk.move_to(main, 100 + i * 9, 100 + i * 6);
            match capture.next_frame().await {
                Ok(f) if f.width > 0 => ensure!(
                    (f.width, f.height) == size,
                    "picture {i} {}x{} while moving, not {size:?}",
                    f.width,
                    f.height
                ),
                Ok(_) => {}
                Err(e) => return Err(format!("picture {i} while moving: {e}")),
            }
        }
        // The input mapping follows (looked at every 200 ms).
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = capture.next_frame().await;
        let w = listed(main)?;
        ensure!(
            capture.region == Some(w.geometry),
            "input mapped to {:?}, window at {:?}",
            capture.region,
            w.geometry
        );
        desk.move_to(main, 120, 120);
        capture.stop().await.ok();
        Ok(())
    });

    case!("11 maximising and restoring", async {
        let before = listed(main)?;
        let (mut capture, id) = streamed(main).await?;
        set_state(main as isize, state::MAXIMIZED, true);
        wait_for("maximised", || {
            listed(main).is_ok_and(|w| w.state & state::MAXIMIZED != 0)
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let w = listed(main)?;
        let f = picture(&mut capture, &id).await?;
        ensure!(
            (f.width, f.height) == (w.geometry.2, w.geometry.3),
            "maximised picture {}x{}, window {:?}",
            f.width,
            f.height,
            w.geometry
        );
        ensure!(
            w.geometry.2 > before.geometry.2 && w.geometry.3 > before.geometry.3,
            "not larger: {:?}",
            w.geometry
        );
        set_state(main as isize, state::MAXIMIZED, false);
        wait_for("restored", || {
            listed(main)
                .is_ok_and(|w| w.state & state::MAXIMIZED == 0 && w.geometry.2 == before.geometry.2)
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let f = picture(&mut capture, &id).await?;
        ensure!(
            (f.width, f.height) == (before.geometry.2, before.geometry.3),
            "restored picture {}x{}",
            f.width,
            f.height
        );
        capture.stop().await.ok();
        Ok(())
    });

    case!("12 minimising", async {
        let (mut capture, id) = streamed(main).await?;
        set_state(main as isize, state::MINIMIZED, true);
        wait_for("minimised", || {
            listed(main).is_ok_and(|w| w.state & state::MINIMIZED != 0)
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        for i in 0..10 {
            match capture.next_frame().await {
                Ok(f) => ensure!(!f.is_new_frame || f.width > 0, "picture {i} empty but new"),
                Err(e) => return Err(format!("minimised, picture {i}: {e}")),
            }
        }
        set_state(main as isize, state::MINIMIZED, false);
        wait_for("shown again", || {
            listed(main).is_ok_and(|w| w.state & state::MINIMIZED == 0)
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let f = picture(&mut capture, &id).await?;
        let w = listed(main)?;
        let (cx, cy) = (
            (w.client_geometry.0 - w.geometry.0) as u32 + 250,
            (w.client_geometry.1 - w.geometry.1) as u32 + 180,
        );
        let c = color_at(&f, cx, cy).unwrap_or(0);
        ensure!(near(c, RED), "shown again: colour {c:06x}");
        capture.stop().await.ok();
        Ok(())
    });

    case!("13 full screen", async {
        set_state(main as isize, state::FULLSCREEN, true);
        let r = wait_for("full screen", || {
            listed(main).is_ok_and(|w| w.state & state::FULLSCREEN != 0)
        })
        .await;
        set_state(main as isize, state::FULLSCREEN, false);
        r?;
        wait_for("not full screen", || {
            listed(main).is_ok_and(|w| w.state & state::FULLSCREEN == 0)
        })
        .await
    });

    case!("14 closing asks the window", async {
        close(main as isize);
        let mut asked = false;
        let started = Instant::now();
        while !asked && started.elapsed() < Duration::from_secs(3) {
            asked = desk.delete_asked(main);
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        ensure!(asked, "no WM_DELETE_WINDOW");
        ensure!(
            listed(main).is_ok(),
            "gone without the application closing it"
        );
        Ok(())
    });

    case!("15 a window destroyed while streamed", async {
        let gone = desk
            .window(Spec {
                title: "gone",
                class: "Gone",
                at: (400, 300),
                size: (260, 180),
                color: BLUE,
                ..Default::default()
            })
            .await?;
        let (mut capture, id) = streamed(gone).await?;
        picture(&mut capture, &id).await?;
        desk.destroy(gone);
        for _ in 0..40 {
            match capture.next_frame().await {
                Err(MediaError::SourceClosed) => return Ok(()),
                Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                Err(e) => return Err(format!("{e} instead of the end")),
            }
        }
        Err("the stream did not end".into())
    });

    case!("16 windows coming and going while listed", async {
        let mut made = Vec::new();
        for i in 0..12 {
            let w = desk
                .window(Spec {
                    title: "churn",
                    class: "Churn",
                    at: (50 + i * 20, 50 + i * 10),
                    size: (120, 80),
                    color: GREEN,
                    ..Default::default()
                })
                .await?;
            made.push(w);
            if i % 3 == 2 {
                for w in made.drain(..) {
                    desk.destroy(w);
                    let _ = windows();
                }
            }
        }
        for w in made {
            desk.destroy(w);
        }
        ensure!(listed(main).is_ok(), "the main window lost from the list");
        Ok(())
    });

    case!("17 maximised, then the viewer asks for a size", async {
        // What the agent does when the viewer's window is restored to a
        // size: not maximised any more, then that size, at once.
        set_state(main as isize, state::MAXIMIZED, true);
        wait_for("maximised", || {
            listed(main).is_ok_and(|w| w.state & state::MAXIMIZED != 0)
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let want = (700, 460);
        set_state(main as isize, state::MAXIMIZED, false);
        resize(main as isize, want.0, want.1);
        let r = wait_for("the viewer's size", || {
            listed(main).is_ok_and(|w| {
                w.state & state::MAXIMIZED == 0 && (w.geometry.2, w.geometry.3) == want
            })
        })
        .await;
        let w = listed(main)?;
        r.map_err(|e| format!("{e}: now {:?}, state {:#x}", w.geometry, w.state))
    });

    case!("18 the viewer resizes in quick steps", async {
        // A person dragging the viewer's edge: many sizes, the last wins.
        for i in 0..20u32 {
            resize(main as isize, 500 + i * 13, 360 + i * 7);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let want = (500 + 19 * 13, 360 + 19 * 7);
        let r = wait_for("the last size", || {
            listed(main).is_ok_and(|w| (w.geometry.2, w.geometry.3) == want)
        })
        .await;
        let w = listed(main)?;
        r.map_err(|e| format!("{e}: now {:?}", w.geometry))
    });

    let failed: Vec<_> = results.iter().filter(|(_, r)| r.is_err()).collect();
    println!(
        "\n{} of {} cases passed",
        results.len() - failed.len(),
        results.len()
    );
    assert!(
        failed.is_empty(),
        "failed: {:?}",
        failed
            .iter()
            .map(|(n, r)| format!("{n}: {}", r.as_ref().unwrap_err()))
            .collect::<Vec<_>>()
    );
}

/// What the agent does with a real application's window when its viewer is
/// restored to a size: `X11_TRY="<title part> <width>x<height>"`.
#[tokio::test]
#[ignore]
async fn x11_try_viewer_size() {
    let Ok(spec) = std::env::var("X11_TRY") else { return };
    let (title, size) = spec.rsplit_once(' ').unwrap();
    let (w, h) = size.split_once('x').unwrap();
    let want: (u32, u32) = (w.parse().unwrap(), h.parse().unwrap());
    let win = windows().into_iter().find(|w| w.title.contains(title)).expect("no such window");
    println!("before: {:?} client {:?} state {:#x}", win.geometry, win.client_geometry, win.state);
    set_state(win.handle, state::MAXIMIZED, true);
    tokio::time::sleep(Duration::from_millis(800)).await;
    let m = window(win.handle).unwrap();
    println!("maximised: {:?} client {:?} state {:#x}", m.geometry, m.client_geometry, m.state);
    set_state(win.handle, state::MAXIMIZED, false);
    resize(win.handle, want.0, want.1);
    for t in [50, 150, 400, 1000] {
        tokio::time::sleep(Duration::from_millis(t)).await;
        let n = window(win.handle).unwrap();
        println!("+{t} ms: {:?} client {:?} state {:#x}", n.geometry, n.client_geometry, n.state);
    }
}
