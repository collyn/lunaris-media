//! GNOME on Wayland (Mutter): the desktop's application windows, and one of
//! them streamed on its own (a client-qml application window).
//!
//! ```text
//!   thread "lunaris-gnome": its own session-bus connection
//!     org.lunaris.Windows (the agent's GNOME Shell extension)
//!       List ─▶ windows (id, title, app id, pid, frame, state, parent)
//!       SetState / Close / Resize
//!     org.gnome.Mutter.ScreenCast
//!       CreateSession ─▶ RecordWindow(window-id) ─▶ Start
//!       ─▶ PipeWireStreamAdded(node)
//!   KwinWindowCapture (Source::Gnome): "window:<handle>"
//!     node ─▶ PipeWireCapture::start_node (zero-copy)
//! ```
//!
//! GNOME has no public API that lists the windows: org.gnome.Shell.Introspect
//! only answers GNOME's own programs. The agent's package carries a GNOME
//! Shell extension (`lunaris-windows@lunaris`, agent/gnome-extension) that
//! does, on the session bus, for a caller named `lunaris*` only. Without it
//! [`available`] is false and no window is listed. Mutter's ScreenCast API is
//! private too (it may change between GNOME versions); version 4 (GNOME 50)
//! is the one measured.
//!
//! A window's handle is Mutter's own window id (`MetaWindow::get_id`), so
//! `window:<handle>` stays the window's for as long as it lives.

use std::collections::HashMap;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use zbus::{OwnedObjectPath, Variant as Value};

use super::linux_kwin::KwinWindow;

const EXTENSION_NAME: &str = "org.lunaris.Windows";
const EXTENSION_PATH: &str = "/org/lunaris/Windows";
const SCREENCAST_NAME: &str = "org.gnome.Mutter.ScreenCast";
const SCREENCAST_PATH: &str = "/org/gnome/Mutter/ScreenCast";

/// How long a listing is used again (the capture looks at its window's
/// place every 200 ms; the agent lists often).
const LIST_FRESH: Duration = Duration::from_millis(100);
/// Not asked again sooner than this after the extension did not answer.
const RETRY_AFTER: Duration = Duration::from_secs(10);
/// How long Mutter may take to make a window's PipeWire node.
const STREAM_TIMEOUT: Duration = Duration::from_secs(5);
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

enum Req {
    List(mpsc::Sender<Result<String, String>>),
    SetState(u64, u32, bool),
    Close(u64),
    Resize(u64, u32, u32),
    Stream(u64, mpsc::Sender<Result<(u32, OwnedObjectPath), String>>),
    /// A part of the desktop (x, y, width, height, logical coordinates).
    StreamArea((i32, i32, u32, u32), mpsc::Sender<Result<(u32, OwnedObjectPath), String>>),
    StopStream(OwnedObjectPath),
    Layout(mpsc::Sender<Result<DisplayState, String>>),
}

/// `org.gnome.Mutter.DisplayConfig.GetCurrentState`'s answer.
type MonitorSpec = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, zbus::OwnedVariant>);
type Monitor = (MonitorSpec, Vec<Mode>, HashMap<String, zbus::OwnedVariant>);
type LogicalMonitor = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, HashMap<String, zbus::OwnedVariant>);
pub(crate) type DisplayState = (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, zbus::OwnedVariant>);

/// The desktop's screens in its logical coordinates (where windows and the
/// pointer are): each logical monitor at its place, its size its first
/// monitor's current mode, turned by its transform, divided by its scale
/// when the layout is logical (GNOME's default on Wayland).
pub(crate) fn logical_regions(state: &DisplayState) -> Vec<(i32, i32, u32, u32)> {
    let (_, monitors, logical, props) = state;
    // 1 logical, 2 physical (org.gnome.Mutter.DisplayConfig.xml).
    let physical = matches!(props.get("layout-mode").map(|v| &**v), Some(zbus::Variant::U32(2)));
    logical
        .iter()
        .filter_map(|(x, y, scale, transform, _, specs, _)| {
            let spec = specs.first()?;
            let (_, modes, _) = monitors.iter().find(|(s, _, _)| s == spec)?;
            let (_, w, h, ..) = modes
                .iter()
                .find(|(.., p)| matches!(p.get("is-current").map(|v| &**v), Some(zbus::Variant::Bool(true))))?;
            // 90 and 270 degrees, flipped or not.
            let (w, h) = if transform % 2 == 1 { (*h, *w) } else { (*w, *h) };
            let scale = if physical || *scale <= 0.0 { 1.0 } else { *scale };
            Some((*x, *y, (w as f64 / scale).round() as u32, (h as f64 / scale).round() as u32))
        })
        .collect()
}

/// The screens of a GNOME session (Mutter's DisplayConfig), or None.
pub fn monitors() -> Option<Vec<(i32, i32, u32, u32)>> {
    if !is_gnome_session() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    worker()?.send(Req::Layout(tx)).ok()?;
    match rx.recv_timeout(CALL_TIMEOUT + Duration::from_millis(500)) {
        Ok(Ok(state)) => Some(logical_regions(&state)).filter(|r| !r.is_empty()),
        Ok(Err(e)) => {
            log::warn!("GNOME screens: {e}");
            None
        }
        Err(_) => None,
    }
}

/// The thread's queue, made once.
fn worker() -> Option<tokio::sync::mpsc::UnboundedSender<Req>> {
    static WORKER: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Req>>> = Mutex::new(None);
    let mut w = WORKER.lock().ok()?;
    if let Some(tx) = w.as_ref().filter(|tx| !tx.is_closed()) {
        return Some(tx.clone());
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("lunaris-gnome".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => return log::warn!("GNOME windows: no runtime: {e}"),
            };
            rt.block_on(serve(rx));
        })
        .ok()?;
    *w = Some(tx.clone());
    Some(tx)
}

async fn serve(mut rx: tokio::sync::mpsc::UnboundedReceiver<Req>) {
    let conn = match zbus::Connection::session().await {
        Ok(c) => c,
        Err(e) => return log::warn!("GNOME windows: no session bus: {e}"),
    };
    while let Some(req) = rx.recv().await {
        match req {
            Req::List(tx) => {
                let _ = tx.send(call::<String>(&conn, "List", &()).await);
            }
            Req::SetState(id, flags, on) => log_err("SetState", call::<()>(&conn, "SetState", &(id, flags, on)).await),
            Req::Close(id) => log_err("Close", call::<()>(&conn, "Close", &(id,)).await),
            Req::Resize(id, w, h) => log_err("Resize", call::<()>(&conn, "Resize", &(id, w, h)).await),
            Req::Stream(id, tx) => {
                // Waits for Mutter (up to STREAM_TIMEOUT) on its own task:
                // the extension is still answered meanwhile.
                let conn = conn.clone();
                tokio::spawn(async move {
                    let _ = tx.send(record_window(&conn, id).await);
                });
            }
            Req::StreamArea(area, tx) => {
                let conn = conn.clone();
                tokio::spawn(async move {
                    let _ = tx.send(record_area(&conn, area).await);
                });
            }
            Req::Layout(tx) => {
                let r = tokio::time::timeout(
                    CALL_TIMEOUT,
                    conn.call_method(
                        Some("org.gnome.Mutter.DisplayConfig"),
                        "/org/gnome/Mutter/DisplayConfig",
                        Some("org.gnome.Mutter.DisplayConfig"),
                        "GetCurrentState",
                        &(),
                    ),
                )
                .await
                .map_err(|_| "GetCurrentState: no answer".to_string())
                .and_then(|r| r.map_err(|e| e.to_string()))
                .and_then(|m| m.body().deserialize::<DisplayState>().map_err(|e| e.to_string()));
                let _ = tx.send(r);
            }
            Req::StopStream(session) => {
                let r = screencast_call::<()>(&conn, session.as_str(), "org.gnome.Mutter.ScreenCast.Session", "Stop", &()).await;
                log_err("ScreenCast Stop", r);
            }
        }
    }
}

fn log_err(what: &str, r: Result<(), String>) {
    if let Err(e) = r {
        log::warn!("GNOME windows: {what}: {e}");
    }
}

async fn call<R>(conn: &zbus::Connection, method: &str, args: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> Result<R, String>
where
    R: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
{
    let msg = tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(Some(EXTENSION_NAME), EXTENSION_PATH, Some(EXTENSION_NAME), method, args),
    )
    .await
    .map_err(|_| format!("{method}: no answer"))?
    .map_err(|e| e.to_string())?;
    msg.body().deserialize::<R>().map_err(|e| e.to_string())
}

async fn screencast_call<R>(
    conn: &zbus::Connection,
    path: &str,
    iface: &str,
    method: &str,
    args: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) -> Result<R, String>
where
    R: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
{
    let msg = tokio::time::timeout(CALL_TIMEOUT, conn.call_method(Some(SCREENCAST_NAME), path, Some(iface), method, args))
        .await
        .map_err(|_| format!("{method}: no answer"))?
        .map_err(|e| e.to_string())?;
    msg.body().deserialize::<R>().map_err(|e| e.to_string())
}

/// A Mutter ScreenCast session recording window `id`: its PipeWire node,
/// and the session (stopped when the stream ends).
async fn record_window(conn: &zbus::Connection, id: u64) -> Result<(u32, OwnedObjectPath), String> {
    record(conn, Recorded::Window(id)).await
}

/// A Mutter ScreenCast session recording a part of the desktop.
async fn record_area(conn: &zbus::Connection, area: (i32, i32, u32, u32)) -> Result<(u32, OwnedObjectPath), String> {
    record(conn, Recorded::Area(area)).await
}

enum Recorded {
    Window(u64),
    Area((i32, i32, u32, u32)),
}

async fn record(conn: &zbus::Connection, what: Recorded) -> Result<(u32, OwnedObjectPath), String> {
    let none: HashMap<&str, Value> = HashMap::new();
    let session: OwnedObjectPath =
        screencast_call(conn, SCREENCAST_PATH, "org.gnome.Mutter.ScreenCast", "CreateSession", &(none,)).await?;
    let started = async {
        let mut props: HashMap<&str, Value> = HashMap::new();
        // Hidden: the viewer draws its own pointer.
        props.insert("cursor-mode", Value::U32(0));
        let iface = "org.gnome.Mutter.ScreenCast.Session";
        let stream: OwnedObjectPath = match what {
            Recorded::Window(id) => {
                props.insert("window-id", Value::U64(id));
                screencast_call(conn, session.as_str(), iface, "RecordWindow", &(props,)).await?
            }
            Recorded::Area((x, y, w, h)) => {
                screencast_call(conn, session.as_str(), iface, "RecordArea", &(x, y, w as i32, h as i32, props)).await?
            }
        };
        let proxy = zbus::Proxy::new(conn, SCREENCAST_NAME, stream.as_str(), "org.gnome.Mutter.ScreenCast.Stream")
            .await
            .map_err(|e| e.to_string())?;
        let mut added = proxy.receive_signal("PipeWireStreamAdded").await.map_err(|e| e.to_string())?;
        screencast_call::<()>(conn, session.as_str(), "org.gnome.Mutter.ScreenCast.Session", "Start", &()).await?;
        let signal = tokio::time::timeout(STREAM_TIMEOUT, added.next())
            .await
            .map_err(|_| "Mutter made no stream in 5 s".to_string())?
            .ok_or("Mutter's stream ended")?;
        signal.body().deserialize::<u32>().map_err(|e| e.to_string())
    }
    .await;
    match started {
        Ok(node) => Ok((node, session)),
        Err(e) => {
            let _ = screencast_call::<()>(conn, session.as_str(), "org.gnome.Mutter.ScreenCast.Session", "Stop", &()).await;
            Err(e)
        }
    }
}

/// The windows as the extension last said, and when; when it last failed.
struct Listing {
    at: Option<Instant>,
    windows: Vec<KwinWindow>,
    /// Each window's buffer: its frame and the shadow around it.
    buffers: Vec<(isize, (i32, i32, u32, u32))>,
    /// Each window's open menus (their frames).
    menus: Vec<(isize, Vec<(i32, i32, u32, u32)>)>,
    failed_at: Option<Instant>,
}

static LISTING: Mutex<Listing> =
    Mutex::new(Listing { at: None, windows: Vec::new(), buffers: Vec::new(), menus: Vec::new(), failed_at: None });

fn is_gnome_session() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .any(|d| d.eq_ignore_ascii_case("GNOME"))
}

/// The windows the extension tells of, or None when it does not answer.
fn listing() -> Option<Vec<KwinWindow>> {
    let mut l = LISTING.lock().ok()?;
    if l.at.is_some_and(|at| at.elapsed() < LIST_FRESH) {
        return Some(l.windows.clone());
    }
    if l.failed_at.is_some_and(|at| at.elapsed() < RETRY_AFTER) || !is_gnome_session() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    worker()?.send(Req::List(tx)).ok()?;
    match rx.recv_timeout(CALL_TIMEOUT + Duration::from_millis(500)) {
        Ok(Ok(json)) => {
            let first = l.at.is_none();
            l.windows = parse_list(&json);
            l.buffers = parse_buffers(&json);
            l.menus = parse_menus(&json);
            l.at = Some(Instant::now());
            l.failed_at = None;
            if first {
                log::info!("GNOME windows (extension lunaris-windows@lunaris): {} window(s)", l.windows.len());
            }
            Some(l.windows.clone())
        }
        Ok(Err(e)) => {
            if l.failed_at.is_none() {
                log::info!("GNOME windows not available: {e} (is the GNOME Shell extension lunaris-windows@lunaris enabled?)");
            }
            l.failed_at = Some(Instant::now());
            l.at = None;
            None
        }
        Err(_) => {
            l.failed_at = Some(Instant::now());
            l.at = None;
            None
        }
    }
}

/// The extension's `List` answer as windows.
pub(crate) fn parse_list(json: &str) -> Vec<KwinWindow> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let rect = rect_of;
    items
        .iter()
        .filter_map(|w| {
            let id = w.get("id")?.as_u64()?;
            let handle = isize::try_from(id).ok()?;
            let frame = rect(w.get("frame")?)?;
            Some(KwinWindow {
                handle,
                uuid: id.to_string(),
                title: w.get("title").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                app_id: w.get("app_id").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                pid: w.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                geometry: frame,
                client_geometry: frame,
                state: w.get("state").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                parent: w.get("parent").and_then(|v| v.as_u64()).and_then(|p| isize::try_from(p).ok()),
            })
        })
        .collect()
}

fn rect_of(v: &serde_json::Value) -> Option<(i32, i32, u32, u32)> {
    let a = v.as_array()?;
    let n = |i: usize| a.get(i).and_then(|x| x.as_i64());
    Some((n(0)? as i32, n(1)? as i32, n(2)?.max(0) as u32, n(3)?.max(0) as u32))
}

fn parse_buffers(json: &str) -> Vec<(isize, (i32, i32, u32, u32))> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|w| Some((isize::try_from(w.get("id")?.as_u64()?).ok()?, rect_of(w.get("buffer")?)?)))
        .collect()
}

/// Each window's open menus, as the extension's `List` tells (older
/// extensions: none).
pub(crate) fn parse_menus(json: &str) -> Vec<(isize, Vec<(i32, i32, u32, u32)>)> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|w| {
            let menus: Vec<_> = w.get("menus")?.as_array()?.iter().filter_map(rect_of).filter(|r| r.2 > 0 && r.3 > 0).collect();
            (!menus.is_empty()).then_some((isize::try_from(w.get("id")?.as_u64()?).ok()?, menus))
        })
        .collect()
}

/// Window `handle`'s open menus (frames), as the last listing said.
pub fn menus_of(handle: isize) -> Vec<(i32, i32, u32, u32)> {
    listing();
    LISTING.lock().ok().and_then(|l| l.menus.iter().find(|(h, _)| *h == handle).map(|(_, m)| m.clone())).unwrap_or_default()
}

/// Where a window's frame is in a picture of its buffer (`picture` pixels,
/// its screen's scale): None when the picture is not of this buffer.
pub(crate) fn frame_region(
    frame: (i32, i32, u32, u32),
    buffer: (i32, i32, u32, u32),
    picture: (u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    if buffer.2 == 0 || buffer.3 == 0 || frame.2 == 0 || frame.3 == 0 {
        return None;
    }
    let scale = picture.0 as f64 / buffer.2 as f64;
    if (picture.1 as f64 - buffer.3 as f64 * scale).abs() > 1.5 {
        return None;
    }
    let at = |v: i32| (v as f64 * scale).round().max(0.0) as u32;
    let (x, y) = (at(frame.0 - buffer.0), at(frame.1 - buffer.1));
    if x >= picture.0 || y >= picture.1 {
        return None;
    }
    let w = ((frame.2 as f64 * scale).round() as u32).min(picture.0 - x);
    let h = ((frame.3 as f64 * scale).round() as u32).min(picture.1 - y);
    Some((x, y, w, h))
}

/// The part of `rect` within `screen`, if any.
pub(crate) fn clip(rect: (i32, i32, u32, u32), screen: (i32, i32, u32, u32)) -> Option<(i32, i32, u32, u32)> {
    let x0 = rect.0.max(screen.0);
    let y0 = rect.1.max(screen.1);
    let x1 = (rect.0 + rect.2 as i32).min(screen.0 + screen.2 as i32);
    let y1 = (rect.1 + rect.3 as i32).min(screen.1 + screen.3 as i32);
    (x1 > x0 && y1 > y0).then(|| (x0, y0, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// Where window `handle`'s frame is in a `picture` of its buffer, as the
/// extension says now.
pub fn frame_in_picture(handle: isize, picture: (u32, u32)) -> Option<(u32, u32, u32, u32)> {
    changed();
    let frame = window(handle)?.geometry;
    let buffer = LISTING.lock().ok()?.buffers.iter().find(|(h, _)| *h == handle)?.1;
    // Mutter's picture is the buffer's part on the window's screen: the
    // whole buffer, or (a window at a screen's edge, maximised) the buffer
    // cut at that screen's edges.
    // (Tried first: a cut buffer may have nearly the shape of the whole.)
    let centre = (frame.0 + frame.2 as i32 / 2, frame.1 + frame.3 as i32 / 2);
    let screen = monitors().unwrap_or_default().into_iter().find(|m| {
        (m.0..m.0 + m.2 as i32).contains(&centre.0) && (m.1..m.1 + m.3 as i32).contains(&centre.1)
    });
    let shown = screen.and_then(|m| clip(buffer, m)).unwrap_or(buffer);
    let part = frame_region(frame, shown, picture).or_else(|| frame_region(frame, buffer, picture));
    log::debug!("Window {handle}: frame {frame:?} buffer {buffer:?} picture {picture:?}: {part:?}");
    part
}

/// Whether the extension answers here (a GNOME session with it enabled).
pub fn available() -> bool {
    listing().is_some()
}

pub fn windows() -> Vec<KwinWindow> {
    listing().unwrap_or_default()
}

pub fn window(handle: isize) -> Option<KwinWindow> {
    listing()?.into_iter().find(|w| w.handle == handle)
}

/// A change is seen by the next listing at once.
fn changed() {
    if let Ok(mut l) = LISTING.lock() {
        l.at = None;
    }
}

pub fn set_state(handle: isize, flags: u32, on: bool) {
    if let Some(tx) = worker() {
        let _ = tx.send(Req::SetState(handle as u64, flags, on));
    }
    changed();
}

pub fn close(handle: isize) {
    if let Some(tx) = worker() {
        let _ = tx.send(Req::Close(handle as u64));
    }
    changed();
}

/// Gives window `handle` the size `width`x`height`, its frame included
/// (restored first when maximised).
pub fn resize(handle: isize, width: u32, height: u32) {
    if let Some(tx) = worker() {
        let _ = tx.send(Req::Resize(handle as u64, width, height));
    }
    changed();
}

/// A window's Mutter ScreenCast session: stopped when dropped.
pub struct WindowStream {
    session: Option<OwnedObjectPath>,
}

impl Drop for WindowStream {
    fn drop(&mut self) {
        if let (Some(session), Some(tx)) = (self.session.take(), worker()) {
            let _ = tx.send(Req::StopStream(session));
        }
    }
}

/// Asks Mutter for the pictures of a part of the desktop (logical
/// coordinates): its PipeWire node.
pub fn stream_area(area: (i32, i32, u32, u32)) -> Result<(u32, WindowStream), String> {
    let (tx, rx) = mpsc::channel();
    worker().ok_or("GNOME streams are not available")?.send(Req::StreamArea(area, tx)).map_err(|_| "the GNOME thread ended")?;
    match rx.recv_timeout(STREAM_TIMEOUT + CALL_TIMEOUT * 3) {
        Ok(Ok((node, session))) => Ok((node, WindowStream { session: Some(session) })),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("Mutter made no stream for the area".into()),
    }
}

/// Asks Mutter for the pictures of window `handle`: its PipeWire node.
pub fn stream_window(handle: isize) -> Result<(u32, WindowStream), String> {
    let (tx, rx) = mpsc::channel();
    worker().ok_or("GNOME window streams are not available")?.send(Req::Stream(handle as u64, tx)).map_err(|_| "the GNOME thread ended")?;
    match rx.recv_timeout(STREAM_TIMEOUT + CALL_TIMEOUT * 3) {
        Ok(Ok((node, session))) => Ok((node, WindowStream { session: Some(session) })),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("Mutter made no stream for the window".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_extensions_list_is_read() {
        let json = r#"[{"id":1802217208,"title":"New Document - Text Editor","app_id":"org.gnome.TextEditor","pid":27066,
            "frame":[610,296,700,520],"buffer":[585,271,750,570],"state":5,"parent":null},
            {"id":7,"title":"Save?","app_id":"org.gnome.TextEditor","pid":27066,"frame":[-10,0,300,200],"buffer":[0,0,1,1],"state":0,"parent":1802217208},
            {"title":"no id","frame":[0,0,1,1]}]"#;
        let w = parse_list(json);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].handle, 1802217208);
        assert_eq!(w[0].app_id, "org.gnome.TextEditor");
        assert_eq!(w[0].geometry, (610, 296, 700, 520));
        assert_eq!(w[0].state, 5);
        assert_eq!(w[0].parent, None);
        assert_eq!(w[1].geometry, (-10, 0, 300, 200));
        assert_eq!(w[1].parent, Some(1802217208));
        assert!(parse_list("not json").is_empty());
    }

    #[test]
    fn open_menus_are_read() {
        let json = r#"[{"id":7,"frame":[0,0,10,10],"menus":[[5,6,100,200],[0,0,0,0]]},{"id":8,"frame":[0,0,10,10],"menus":[]},{"id":9,"frame":[0,0,10,10]}]"#;
        assert_eq!(parse_menus(json), vec![(7, vec![(5, 6, 100, 200)])]);
    }

    #[test]
    fn the_frame_is_cut_out_of_the_buffer() {
        // A GTK window with its shadow.
        let (frame, buffer) = ((640, 356, 640, 400), (626, 343, 668, 429));
        assert_eq!(frame_region(frame, buffer, (668, 429)), Some((14, 13, 640, 400)));
        // At scale 2.
        assert_eq!(frame_region(frame, buffer, (1336, 858)), Some((28, 26, 1280, 800)));
        // Maximised: no shadow.
        assert_eq!(frame_region((0, 32, 1920, 1048), (0, 32, 1920, 1048), (1920, 1048)), Some((0, 0, 1920, 1048)));
        // A picture of another size (the window was resized since).
        assert_eq!(frame_region(frame, buffer, (800, 429)), None);
        // At the screen's edges (1920x1080), the buffer (its shadow) is cut.
        let (frame, buffer) = ((0, 44, 1920, 1036), (-26, 21, 1972, 1088));
        let screen = (0, 0, 1920, 1080);
        assert_eq!(clip(buffer, screen), Some((0, 21, 1920, 1059)));
        assert_eq!(frame_region(frame, clip(buffer, screen).unwrap(), (1920, 1059)), Some((0, 23, 1920, 1036)));
        assert_eq!(clip(buffer, (1920, 0, 1920, 1080)), Some((1920, 21, 26, 1059)));
        assert_eq!(clip(buffer, (0, 1200, 1920, 1080)), None);
        assert_eq!(parse_buffers(r#"[{"id":7,"buffer":[1,2,3,4]}]"#), vec![(7, (1, 2, 3, 4))]);
    }

    #[test]
    fn screens_in_logical_coordinates() {
        let spec = |c: &str| (c.to_string(), "v".to_string(), "p".to_string(), "s".to_string());
        let current = || HashMap::from([("is-current".to_string(), zbus::OwnedVariant::from(true))]);
        let mode = |w, h, props| ("m".to_string(), w, h, 60.0, 1.0, vec![1.0], props);
        let state: DisplayState = (
            1,
            vec![
                (spec("eDP-1"), vec![mode(1920, 1080, HashMap::new()), mode(2880, 1800, current())], HashMap::new()),
                (spec("HDMI-1"), vec![mode(1920, 1080, current())], HashMap::new()),
            ],
            vec![
                (0, 0, 2.0, 0, true, vec![spec("eDP-1")], HashMap::new()),
                // Turned 90 degrees.
                (1440, 0, 1.0, 1, false, vec![spec("HDMI-1")], HashMap::new()),
            ],
            HashMap::from([("layout-mode".to_string(), zbus::OwnedVariant::from(1u32))]),
        );
        assert_eq!(logical_regions(&state), vec![(0, 0, 1440, 900), (1440, 0, 1080, 1920)]);
        let mut physical = state;
        physical.3.insert("layout-mode".into(), zbus::OwnedVariant::from(2u32));
        assert_eq!(logical_regions(&physical)[0], (0, 0, 2880, 1800));
        assert!(parse_list("{}").is_empty());
    }
}

#[cfg(test)]
#[path = "linux_gnome_live_tests.rs"]
mod live_tests;
