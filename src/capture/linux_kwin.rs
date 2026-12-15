//! KDE Plasma on Wayland (KWin): the desktop's application windows, and one
//! of them streamed on its own (a client-qml application window).
//!
//! ```text
//!   thread "lunaris-kwin": its own Wayland connection
//!     org_kde_plasma_window_management ─▶ WINDOWS (title, app id, pid,
//!                                          geometry, state, parent)
//!     zkde_screencast_unstable_v1.stream_window(uuid) ─▶ created(node)
//!   KwinWindowCapture: "window:<handle>"
//!     stream_window ─▶ node ─▶ PipeWireCapture::start_node (zero-copy)
//!     window geometry ─▶ input::set_capture_region_for (pointer mapping)
//! ```
//!
//! Both interfaces are restricted: KWin offers them only to a program whose
//! `.desktop` file (matched by its `Exec`) lists them in
//! `X-KDE-Wayland-Interfaces`, as Sunshine does. The agent's package
//! installs that file (`lunaris-agent-kwin.desktop`). Without it
//! [`available`] is false and no window is listed.
//!
//! A window is named by a small number of its own (`handle`), kept for as
//! long as KWin keeps the window's UUID, so that `window:<handle>` ids look
//! like Windows' `window:<hwnd>`. A window stream holds the window's own
//! picture: still drawn when it is covered or minimised (measured with KWin
//! 6.6.6), but without its menus and tooltips, which are windows of their own.

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use wayland_client::{
    backend::ObjectId, protocol::wl_registry, Connection, Dispatch, Proxy, QueueHandle,
};
use wayland_protocols_plasma::plasma_window_management::client::{
    org_kde_plasma_window::{self, OrgKdePlasmaWindow},
    org_kde_plasma_window_management::{self, OrgKdePlasmaWindowManagement},
};
use wayland_protocols_plasma::screencast::v1::client::{
    zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1},
    zkde_screencast_unstable_v1::{self, ZkdeScreencastUnstableV1},
};

use crate::capture::linux_wayland::PipeWireCapture;
use crate::capture::{CapturedFrame, ScreenCapture};
use crate::error::MediaError;
use crate::types::{DisplayInfo, StreamConfig};

/// `org_kde_plasma_window` states (the protocol's `state` enum).
pub mod state {
    pub const ACTIVE: u32 = 0x1;
    pub const MINIMIZED: u32 = 0x2;
    pub const MAXIMIZED: u32 = 0x4;
    pub const FULLSCREEN: u32 = 0x8;
    pub const SKIP_TASKBAR: u32 = 0x1000;
    pub const SKIP_SWITCHER: u32 = 0x40000;
    /// Being moved by the window manager now (its title bar dragged; told
    /// by the GNOME extension).
    pub const MOVING: u32 = 0x80000;
}

/// A window of the desktop as KWin describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KwinWindow {
    /// This process's number for it (`window:<handle>`).
    pub handle: isize,
    /// KWin's id of the window.
    pub uuid: String,
    pub title: String,
    /// Its `.desktop` file's id (`org.kde.dolphin`), or the program's name.
    pub app_id: String,
    pub pid: u32,
    /// Where it lies on the desktop, its frame included (compositor logical
    /// coordinates): the size of its stream's pictures.
    pub geometry: (i32, i32, u32, u32),
    /// The same without the frame KWin draws (title bar, borders); equal to
    /// `geometry` for a window that draws its own.
    pub client_geometry: (i32, i32, u32, u32),
    /// [`state`] flags.
    pub state: u32,
    /// The window it is a dialog of.
    pub parent: Option<isize>,
}

/// What the thread keeps of a window.
struct Win {
    proxy: OrgKdePlasmaWindow,
    info: KwinWindow,
    /// Its `initial_state` came: everything about it has been said.
    ready: bool,
}

#[derive(Default)]
struct Inner {
    manager: Option<OrgKdePlasmaWindowManagement>,
    screencast: Option<ZkdeScreencastUnstableV1>,
    windows: HashMap<isize, Win>,
    /// Handles by KWin's window object, for `parent_window`.
    by_object: HashMap<ObjectId, isize>,
    /// Handles by UUID: a window keeps its number across reconnections.
    by_uuid: HashMap<String, isize>,
    next: isize,
    /// Window streams waiting for their node.
    streams: HashMap<ObjectId, mpsc::Sender<Result<u32, String>>>,
    /// The connection broke: the next call connects again.
    dead: bool,
    /// The thread's queue, for requests that make objects (streams) from
    /// other threads.
    qh: Option<QueueHandle<State>>,
}

struct Client {
    conn: Connection,
    inner: Arc<Mutex<Inner>>,
}

/// The connection, and when the last try to make one was.
static CLIENT: Mutex<(Option<Arc<Client>>, Option<Instant>)> = Mutex::new((None, None));

/// Not tried again sooner than this after a failed connection (no KWin, no
/// grant).
const RETRY_AFTER: Duration = Duration::from_secs(10);

fn client() -> Option<Arc<Client>> {
    let mut c = CLIENT.lock().ok()?;
    if let Some(client) = &c.0 {
        if !client.inner.lock().map(|i| i.dead).unwrap_or(true) {
            return Some(client.clone());
        }
        c.0 = None;
    }
    if c.1.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
        return None;
    }
    c.1 = Some(Instant::now());
    match connect() {
        Ok(client) => {
            c.0 = Some(client.clone());
            Some(client)
        }
        Err(e) => {
            log::info!("KWin window management not available: {e}");
            None
        }
    }
}

fn connect() -> Result<Arc<Client>, String> {
    if !std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_ascii_uppercase().contains("KDE") {
        return Err("not a KDE Plasma session".into());
    }
    let conn = Connection::connect_to_env().map_err(|e| format!("no Wayland display: {e}"))?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let inner = Arc::new(Mutex::new(Inner { next: 1, ..Default::default() }));
    let mut st = State { inner: inner.clone() };
    // Globals, then the windows they announce, then those windows' state.
    for _ in 0..3 {
        queue.roundtrip(&mut st).map_err(|e| format!("Wayland: {e}"))?;
    }
    {
        let i = inner.lock().map_err(|_| "poisoned")?;
        if i.manager.is_none() || i.screencast.is_none() {
            return Err(format!(
                "KWin did not offer {}{} (is lunaris-agent-kwin.desktop installed for this program?)",
                if i.manager.is_none() { "org_kde_plasma_window_management " } else { "" },
                if i.screencast.is_none() { "zkde_screencast_unstable_v1" } else { "" },
            ));
        }
        log::info!(
            "KWin window management: {} window(s)",
            i.windows.values().filter(|w| w.ready).count()
        );
    }
    let thread_inner = inner.clone();
    std::thread::Builder::new()
        .name("lunaris-kwin".into())
        .spawn(move || {
            let mut st = State { inner: thread_inner.clone() };
            loop {
                if let Err(e) = queue.blocking_dispatch(&mut st) {
                    log::warn!("KWin window management connection ended: {e}");
                    if let Ok(mut i) = thread_inner.lock() {
                        i.dead = true;
                        for (_, tx) in i.streams.drain() {
                            let _ = tx.send(Err("the Wayland connection ended".into()));
                        }
                    }
                    break;
                }
            }
        })
        .map_err(|e| format!("thread: {e}"))?;
    Ok(Arc::new(Client { conn, inner }))
}

/// Whether KWin lets this program list and stream windows.
pub fn available() -> bool {
    client().is_some()
}

/// The desktop's windows (those KWin has fully described).
pub fn windows() -> Vec<KwinWindow> {
    let Some(c) = client() else { return Vec::new() };
    let Ok(i) = c.inner.lock() else { return Vec::new() };
    let mut list: Vec<KwinWindow> = i.windows.values().filter(|w| w.ready).map(|w| w.info.clone()).collect();
    list.sort_by_key(|w| w.handle);
    list
}

/// Window `handle`, if it is still there.
pub fn window(handle: isize) -> Option<KwinWindow> {
    let c = client()?;
    let i = c.inner.lock().ok()?;
    i.windows.get(&handle).filter(|w| w.ready).map(|w| w.info.clone())
}

/// Sets (`on`) or clears the [`state`] flags `flags` of window `handle`.
pub fn set_state(handle: isize, flags: u32, on: bool) {
    with_window(handle, |w| w.set_state(flags, if on { flags } else { 0 }));
}

/// Asks window `handle` to close, as its close button does.
pub fn close(handle: isize) {
    with_window(handle, |w| w.close());
}

fn with_window(handle: isize, f: impl FnOnce(&OrgKdePlasmaWindow)) {
    let Some(c) = client() else { return };
    let proxy = c.inner.lock().ok().and_then(|i| i.windows.get(&handle).map(|w| w.proxy.clone()));
    if let Some(proxy) = proxy {
        f(&proxy);
        let _ = c.conn.flush();
    }
}

/// Runs `js` as a KWin script (D-Bus `org.kde.KWin /Scripting`), on a
/// thread of its own: for what the window management protocol cannot do
/// (a window's size, its frame). Its `workspace` is KWin's.
pub fn run_script(js: String) {
    if js.is_empty() {
        return;
    }
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _ = std::thread::Builder::new().name("lunaris-kwin-script".into()).spawn(move || {
        // Only in the session's own runtime directory (0700): KWin runs the
        // file it is given, and a name another user could guess in /tmp
        // could be put there first (a link, or a script of theirs).
        let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(std::path::PathBuf::from) else {
            log::warn!("KWin script: no XDG_RUNTIME_DIR, not run");
            return;
        };
        let name = format!("lunaris-{}-{n}", std::process::id());
        let path = dir.join(format!("{name}.js"));
        let written = {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .and_then(|mut f| f.write_all(js.as_bytes()))
        };
        if let Err(e) = written {
            log::warn!("KWin script {}: {e}", path.display());
            return;
        }
        let busctl = |args: &[&str]| -> Option<String> {
            let out = std::process::Command::new("busctl")
                .args(["--user", "call", "org.kde.KWin"])
                .args(args)
                .output()
                .ok()?;
            if !out.status.success() {
                log::warn!("KWin script: busctl {:?}: {}", args, String::from_utf8_lossy(&out.stderr).trim());
                return None;
            }
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let path_text = path.to_string_lossy().into_owned();
        // "i 3": the script's number.
        if let Some(id) = busctl(&["/Scripting", "org.kde.kwin.Scripting", "loadScript", "ss", &path_text, &name])
            .and_then(|out| out.split_whitespace().nth(1).map(str::to_string))
        {
            let object = format!("/Scripting/Script{id}");
            busctl(&[&object, "org.kde.kwin.Script", "run"]);
        }
        busctl(&["/Scripting", "org.kde.kwin.Scripting", "unloadScript", "s", &name]);
        let _ = std::fs::remove_file(&path);
    });
}

/// A KWin script that runs `body` with `w`, the window of `uuid`.
fn with_window_script(uuid: &str, body: &str) -> String {
    // KWin's UUIDs are "{8-4-4-4-12}" hex: anything else is not one of
    // them, and is not put into a script.
    let inner = uuid.strip_prefix('{').and_then(|u| u.strip_suffix('}')).unwrap_or("");
    if inner.len() != 36 || !inner.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return String::new();
    }
    format!(
        "for (const w of workspace.windowList()) {{ if (w.internalId.toString() === \"{uuid}\") {{ {body} }} }}"
    )
}

/// Gives window `handle` the size `width` x `height` (its content: its
/// frame is off while it is streamed), where it is.
pub fn resize(handle: isize, width: u32, height: u32) {
    let Some(w) = window(handle) else { return };
    let body = format!(
        "const g = w.frameGeometry; w.frameGeometry = {{ x: g.x, y: g.y, width: {width}, height: {height} }};"
    );
    run_script(with_window_script(&w.uuid, &body));
}

/// An open window stream: closed when dropped.
pub struct WindowStream {
    client: Arc<Client>,
    stream: ZkdeScreencastStreamUnstableV1,
}

impl Drop for WindowStream {
    fn drop(&mut self) {
        self.stream.close();
        let _ = self.client.conn.flush();
        if let Ok(mut i) = self.client.inner.lock() {
            i.streams.remove(&self.stream.id());
        }
    }
}

/// How long KWin may take to make a window's PipeWire node.
const STREAM_TIMEOUT: Duration = Duration::from_secs(5);

/// Asks KWin for the pictures of window `handle`: its PipeWire node.
pub fn stream_window(handle: isize) -> Result<(u32, WindowStream), String> {
    let c = client().ok_or("KWin window streams are not available")?;
    let (tx, rx) = mpsc::channel();
    let stream = {
        let mut i = c.inner.lock().map_err(|_| "poisoned")?;
        let uuid = i.windows.get(&handle).map(|w| w.info.uuid.clone()).ok_or("the window is gone")?;
        let screencast = i.screencast.clone().ok_or("no zkde_screencast_unstable_v1")?;
        let qh = i.qh.clone().ok_or("no Wayland queue")?;
        // Pointer: 1 hidden (the viewer draws its own).
        let stream = screencast.stream_window(uuid, 1, &qh, ());
        i.streams.insert(stream.id(), tx);
        stream
    };
    let _ = c.conn.flush();
    let guard = WindowStream { client: c, stream };
    match rx.recv_timeout(STREAM_TIMEOUT) {
        Ok(Ok(node)) => Ok((node, guard)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("KWin made no stream for the window in 5 s".into()),
    }
}

struct State {
    inner: Arc<Mutex<Inner>>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(st: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            let Ok(mut i) = st.inner.lock() else { return };
            i.qh.get_or_insert_with(|| qh.clone());
            match interface.as_str() {
                "org_kde_plasma_window_management" if version >= 16 => {
                    i.manager = Some(registry.bind(name, version.min(18), qh, ()));
                }
                "zkde_screencast_unstable_v1" => {
                    i.screencast = Some(registry.bind(name, version.min(5), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<OrgKdePlasmaWindowManagement, ()> for State {
    fn event(st: &mut Self, manager: &OrgKdePlasmaWindowManagement, event: org_kde_plasma_window_management::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let org_kde_plasma_window_management::Event::WindowWithUuid { uuid, .. } = event {
            let Ok(mut i) = st.inner.lock() else { return };
            let handle = match i.by_uuid.get(&uuid) {
                Some(h) => *h,
                None => {
                    let h = i.next;
                    i.next += 1;
                    i.by_uuid.insert(uuid.clone(), h);
                    h
                }
            };
            let proxy = manager.get_window_by_uuid(uuid.clone(), qh, handle);
            i.by_object.insert(proxy.id(), handle);
            i.windows.insert(
                handle,
                Win {
                    proxy,
                    info: KwinWindow { handle, uuid, title: String::new(), app_id: String::new(), pid: 0, geometry: (0, 0, 0, 0), client_geometry: (0, 0, 0, 0), state: 0, parent: None },
                    ready: false,
                },
            );
        }
    }
}

impl Dispatch<OrgKdePlasmaWindow, isize> for State {
    fn event(st: &mut Self, proxy: &OrgKdePlasmaWindow, event: org_kde_plasma_window::Event, handle: &isize, _: &Connection, _: &QueueHandle<Self>) {
        use org_kde_plasma_window::Event as E;
        let Ok(mut i) = st.inner.lock() else { return };
        if let E::Unmapped = event {
            i.windows.remove(handle);
            i.by_object.remove(&proxy.id());
            proxy.destroy();
            return;
        }
        let parent = match &event {
            E::ParentWindow { parent } => Some(parent.as_ref().and_then(|p| i.by_object.get(&p.id()).copied())),
            _ => None,
        };
        let Some(w) = i.windows.get_mut(handle) else { return };
        match event {
            E::TitleChanged { title } => w.info.title = title,
            E::AppIdChanged { app_id } => w.info.app_id = app_id,
            E::PidChanged { pid } => w.info.pid = pid,
            E::StateChanged { flags } => w.info.state = flags,
            E::Geometry { x, y, width, height } => w.info.geometry = (x, y, width, height),
            E::ClientGeometry { x, y, width, height } => w.info.client_geometry = (x, y, width, height),
            E::ParentWindow { .. } => w.info.parent = parent.flatten(),
            E::InitialState => w.ready = true,
            _ => {}
        }
    }
}

impl Dispatch<ZkdeScreencastUnstableV1, ()> for State {
    fn event(_: &mut Self, _: &ZkdeScreencastUnstableV1, _: zkde_screencast_unstable_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for State {
    fn event(st: &mut Self, stream: &ZkdeScreencastStreamUnstableV1, event: zkde_screencast_stream_unstable_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use zkde_screencast_stream_unstable_v1::Event as E;
        let result = match event {
            E::Created { node } => Ok(node),
            E::Failed { error } => Err(format!("KWin: {error}")),
            E::Closed => Err("KWin closed the stream".into()),
            _ => return,
        };
        if let Ok(mut i) = st.inner.lock() {
            if let Some(tx) = i.streams.remove(&stream.id()) {
                let _ = tx.send(result);
            }
        }
    }
}

/// The handle in a `window:<handle>` display id.
pub fn parse_window_id(display_id: &str) -> Option<isize> {
    display_id.strip_prefix("window:")?.parse().ok()
}

/// How often the window's place is looked at again for the pointer mapping.
const GEOMETRY_EVERY: Duration = Duration::from_millis(200);

/// Whose stream of a window a [`KwinWindowCapture`] reads: KWin's
/// (zkde_screencast) or Mutter's (GNOME, `linux_gnome`). Both are a PipeWire
/// node of the window; the rest is the same.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Compositor {
    Kwin,
    Gnome,
}

impl Compositor {
    fn window(self, handle: isize) -> Option<KwinWindow> {
        match self {
            Compositor::Kwin => window(handle),
            Compositor::Gnome => super::linux_gnome::window(handle),
        }
    }

    /// The window's PipeWire node, and what keeps the stream open.
    fn stream(self, handle: isize) -> Result<(u32, Box<dyn Send>), String> {
        match self {
            Compositor::Kwin => stream_window(handle).map(|(n, s)| (n, Box::new(s) as Box<dyn Send>)),
            Compositor::Gnome => super::linux_gnome::stream_window(handle).map(|(n, s)| (n, Box::new(s) as Box<dyn Send>)),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Compositor::Kwin => "KWin",
            Compositor::Gnome => "Mutter",
        }
    }
}

/// The capture of one window (`window:<handle>`) through the compositor's
/// stream of it (KWin's or Mutter's).
pub struct KwinWindowCapture {
    compositor: Compositor,
    pipewire: PipeWireCapture,
    handle: isize,
    display_id: String,
    /// Where the window was last told to the input mapping, and when looked.
    region: Option<(i32, i32, u32, u32)>,
    region_at: Option<Instant>,
    /// The size of the window's pictures: the stream follows it
    /// (`stream_size`) instead of stretching the window to the viewer's
    /// screen. A new size re-initialises the encoder (`CaptureReinit`).
    size: Option<(u32, u32)>,
    /// A picture taken before the pipeline asked for one (the first, which
    /// gives the size; the first of a new size).
    pending: Option<CapturedFrame>,
    /// The re-initialisation is only the encoder's: the KWin stream stays.
    reinit: bool,
    /// The stream's settings and zero-copy choice (for the menus' stream).
    config: Option<StreamConfig>,
    passthrough: Option<bool>,
    /// While the window has a menu open (GNOME: a window of its own, left
    /// out of the window's stream), its pictures are taken from the screen
    /// at the window's place: this stream, made while one is open.
    menus: MenuArea,
}

#[derive(Default)]
struct MenuArea {
    capture: Option<PipeWireCapture>,
    starting: Option<tokio::sync::oneshot::Receiver<Result<(u32, super::linux_gnome::WindowStream), String>>>,
    /// When a menu was last seen open; when the screen's stream last failed.
    seen: Option<Instant>,
    failed_at: Option<Instant>,
}

/// The screen's stream is kept this long after the last menu closed (a
/// menu opened from another one, a list opened again).
const MENU_LINGER: Duration = Duration::from_millis(400);
/// After the screen's stream failed or did not fit, not tried again sooner.
const MENU_RETRY: Duration = Duration::from_secs(30);

impl KwinWindowCapture {
    pub fn new() -> Result<Self, MediaError> {
        Self::of(Compositor::Kwin)
    }

    pub fn of(compositor: Compositor) -> Result<Self, MediaError> {
        Ok(Self {
            compositor,
            pipewire: PipeWireCapture::new()?,
            handle: 0,
            display_id: String::new(),
            region: None,
            region_at: None,
            size: None,
            pending: None,
            reinit: false,
            config: None,
            passthrough: None,
            menus: MenuArea::default(),
        })
    }

    /// GNOME: the menus' stream is started while the window has a menu open
    /// (then sent instead of the window's), and stopped when none is.
    async fn follow_menus(&mut self) {
        if self.compositor != Compositor::Gnome {
            return;
        }
        let open = !super::linux_gnome::menus_of(self.handle).is_empty();
        if open {
            self.menus.seen = Some(Instant::now());
        }
        let m = &mut self.menus;
        if open
            && m.capture.is_none()
            && m.starting.is_none()
            && !m.failed_at.is_some_and(|t| t.elapsed() < MENU_RETRY)
        {
            if let Some(area) = self.compositor.window(self.handle).map(|w| w.geometry).filter(|g| g.2 > 0 && g.3 > 0) {
                let (tx, rx) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(super::linux_gnome::stream_area(area));
                });
                log::info!("Window {}: a menu is open: its place on the screen {area:?} is streamed", self.handle);
                m.starting = Some(rx);
            }
        }
        if let Some(rx) = m.starting.as_mut() {
            match rx.try_recv() {
                Ok(Ok((node, stream))) => {
                    m.starting = None;
                    let started = PipeWireCapture::new().and_then(|mut capture| {
                        if let Some(on) = self.passthrough {
                            capture.set_dmabuf_passthrough(on);
                        }
                        let config = self.config.clone().ok_or(MediaError::CaptureNotStarted)?;
                        capture.start_node(node, &config, Box::new(move || drop(stream)))?;
                        Ok(capture)
                    });
                    match started {
                        Ok(capture) => m.capture = Some(capture),
                        Err(e) => {
                            log::warn!("Window {}: the menus' stream: {e}", self.handle);
                            m.failed_at = Some(Instant::now());
                        }
                    }
                }
                Ok(Err(e)) => {
                    log::warn!("Window {}: the menus' stream: {e}", self.handle);
                    m.starting = None;
                    m.failed_at = Some(Instant::now());
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => m.starting = None,
            }
        }
        if m.capture.is_some() && !m.seen.is_some_and(|t| t.elapsed() < MENU_LINGER) {
            log::info!("Window {}: no menu open: the window's own stream again", self.handle);
            self.stop_menus().await;
        }
    }

    async fn stop_menus(&mut self) {
        if let Some(mut capture) = self.menus.capture.take() {
            capture.stop().await.ok();
        }
    }

    /// The next picture: the menus' stream's while it runs (a picture of
    /// the window's size), else the window's.
    async fn next_picture(&mut self) -> Result<CapturedFrame, MediaError> {
        if let Some(capture) = self.menus.capture.as_mut() {
            match capture.next_frame().await {
                Ok(frame) if frame.width == 0 || Some((frame.width, frame.height)) == self.size => return Ok(frame),
                Ok(frame) => {
                    log::warn!(
                        "Window {}: the screen's pictures are {}x{}, not the window's {:?}: menus are not shown",
                        self.handle, frame.width, frame.height, self.size
                    );
                }
                Err(e) => log::warn!("Window {}: the menus' stream ended: {e}", self.handle),
            }
            self.menus.failed_at = Some(Instant::now());
            self.stop_menus().await;
        }
        self.pipewire.next_frame().await
    }

    /// Absolute pointer moves of this stream land on the window where it is.
    fn map_input(&mut self) {
        if self.region_at.is_some_and(|at| at.elapsed() < GEOMETRY_EVERY) {
            return;
        }
        self.region_at = Some(Instant::now());
        let Some(w) = self.compositor.window(self.handle) else { return };
        if self.region == Some(w.geometry) || w.geometry.2 == 0 || w.geometry.3 == 0 {
            return;
        }
        self.region = Some(w.geometry);
        let (x, y, width, height) = w.geometry;
        crate::input::set_capture_region_for(
            &self.display_id,
            crate::input::ScreenRegion { x, y, width: width as i32, height: height as i32 },
        );
    }
}

#[async_trait::async_trait]
impl ScreenCapture for KwinWindowCapture {
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, MediaError> {
        let listed = match self.compositor {
            Compositor::Kwin => windows(),
            Compositor::Gnome => super::linux_gnome::windows(),
        };
        Ok(listed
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

    async fn start(&mut self, display_id: &str, config: &StreamConfig) -> Result<(), MediaError> {
        let handle = parse_window_id(display_id)
            .ok_or_else(|| MediaError::CaptureError(format!("not a window id: {display_id}")))?;
        if std::mem::take(&mut self.reinit) && handle == self.handle && self.pipewire.is_capturing() {
            // A new size: the stream goes on, the encoder is made again.
            return Ok(());
        }
        self.pipewire.stop().await.ok();
        self.stop_menus().await;
        self.menus = MenuArea::default();
        self.config = Some(config.clone());
        self.pending = None;
        self.size = None;
        let started = Instant::now();
        // A window just opened may not be known to the screencast yet.
        let compositor = self.compositor;
        let (node, stream) = loop {
            let result = tokio::task::spawn_blocking(move || compositor.stream(handle))
                .await
                .map_err(|e| MediaError::CaptureError(format!("{} stream task: {e}", compositor.name())))?;
            match result {
                Ok(stream) => break stream,
                Err(e) if started.elapsed() < Duration::from_secs(2) && compositor.window(handle).is_some() => {
                    log::debug!("Window {handle}: {e}; asking again");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(e) => return Err(MediaError::CaptureError(e)),
            }
        };
        log::info!("Window {handle}: {} stream on PipeWire node {node} in {} ms", compositor.name(), started.elapsed().as_millis());
        self.handle = handle;
        self.display_id = display_id.to_string();
        self.region = None;
        self.region_at = None;
        self.map_input();
        if compositor == Compositor::Gnome {
            // Mutter draws the window into a buffer of its screen's size and
            // names the window's part of it, shadow included: the frame is
            // sent (as KWin's stream is).
            self.pipewire.set_cropped(Some(std::sync::Arc::new(move |picture| {
                super::linux_gnome::frame_in_picture(handle, picture)
            })));
        }
        // The compositor's stream stays open while PipeWire reads it.
        self.pipewire.start_node(node, config, Box::new(move || drop(stream)))?;
        // The window's own size, from its first picture (KWin's geometry
        // when none comes in time).
        let waited = Instant::now();
        while waited.elapsed() < Duration::from_millis(1500) {
            match self.pipewire.next_frame().await {
                Ok(frame) if frame.width > 0 && frame.height > 0 => {
                    self.size = Some((frame.width, frame.height));
                    self.pending = Some(frame);
                    break;
                }
                Ok(_) => {}
                Err(e) => return Err(e),
            }
        }
        if self.size.is_none() {
            // The stream is the window with its frame (title bar, borders):
            // the viewer's window has none, the host's is shown.
            self.size = compositor.window(handle).map(|w| (w.geometry.2, w.geometry.3)).filter(|s| s.0 > 0 && s.1 > 0);
        }
        log::info!("Window {handle}: {:?} pictures", self.size);
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        if self.compositor.window(self.handle).is_none() {
            // Closed: the pipeline ends.
            return Err(MediaError::SourceClosed);
        }
        self.map_input();
        self.follow_menus().await;
        if screen_locked() {
            // Nothing of the window while the screen is locked (KWin's
            // stream would go on showing it): the last picture is sent
            // again, and its viewer goes to the lock screen (the agent).
            self.pending = None;
            let _ = self.pipewire.next_frame().await;
            return Ok(CapturedFrame {
                buffer: crate::capture::gpu_buffer::GpuBuffer::CpuBuffer { data: Vec::new(), stride: 0, format: crate::types::PixelFormat::BGRA, width: 0, height: 0 },
                timestamp_us: 0,
                width: 0,
                height: 0,
                format: crate::types::PixelFormat::BGRA,
                is_new_frame: false,
                cursor: None,
            });
        }
        let frame = match self.pending.take() {
            Some(frame) => frame,
            None => self.next_picture().await?,
        };
        if frame.width > 0 && frame.height > 0 && self.size != Some((frame.width, frame.height)) {
            log::info!("Window {}: now {}x{}", self.handle, frame.width, frame.height);
            self.size = Some((frame.width, frame.height));
            self.pending = Some(frame);
            self.reinit = true;
            return Err(MediaError::CaptureReinit);
        }
        Ok(frame)
    }

    async fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.pipewire.set_fps(fps).await
    }

    async fn stop(&mut self) -> Result<(), MediaError> {
        if self.reinit {
            // Only the encoder is made again (see `start`).
            return Ok(());
        }
        self.pending = None;
        self.stop_menus().await;
        self.pipewire.stop().await
    }

    fn is_capturing(&self) -> bool {
        self.pipewire.is_capturing()
    }

    fn delivers_dmabuf(&self) -> bool {
        self.pipewire.delivers_dmabuf()
    }

    fn paces_frames(&self) -> bool {
        self.pipewire.paces_frames()
    }

    fn set_dmabuf_passthrough(&mut self, enabled: bool) {
        self.passthrough = Some(enabled);
        if let Some(capture) = self.menus.capture.as_mut() {
            capture.set_dmabuf_passthrough(enabled);
        }
        self.pipewire.set_dmabuf_passthrough(enabled)
    }

    fn stream_size(&self) -> Option<(u32, u32)> {
        self.size.map(stream_size_of)
    }
}

/// Whether the desktop's screen is locked (through the first ScreenSaver
/// D-Bus API that answers), looked at most once a second. A window is
/// not shown then: its viewer is sent to the whole screen, to unlock it.
pub fn screen_locked() -> bool {
    static LAST: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if let Some((at, locked)) = *last {
        if at.elapsed() < Duration::from_secs(1) {
            return locked;
        }
    }
    // KDE and Xfce answer the freedesktop name; Cinnamon, GNOME and MATE
    // their own.
    let locked = [
        ("org.freedesktop.ScreenSaver", "/ScreenSaver", "org.freedesktop.ScreenSaver"),
        ("org.cinnamon.ScreenSaver", "/org/cinnamon/ScreenSaver", "org.cinnamon.ScreenSaver"),
        ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver", "org.gnome.ScreenSaver"),
        ("org.mate.ScreenSaver", "/org/mate/ScreenSaver", "org.mate.ScreenSaver"),
    ]
    .iter()
    .find_map(|(name, path, iface)| {
        std::process::Command::new("busctl")
            // Not started by asking (D-Bus activation would start another
            // desktop's screensaver).
            .args(["--user", "--timeout=1", "--auto-start=no", "call", name, path, iface, "GetActive"])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "b true")
    })
    .unwrap_or(false);
    *last = Some((Instant::now(), locked));
    locked
}

/// The encoded size of a window of `size`: a multiple of 8 each way (its
/// picture scaled by at most 7 pixels). An H.265 picture of another size is
/// cut from a larger one ("conformance window"); the cut VAAPI on AMD writes
/// showed broken, green pictures in Windows' D3D11 decoder, which then hung
/// (a maximised window, 1920x1036; 2026-12-13).
pub(crate) fn stream_size_of(size: (u32, u32)) -> (u32, u32) {
    ((size.0 & !7).max(64), (size.1 & !7).max(64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_sizes_are_multiples_of_8() {
        assert_eq!(stream_size_of((1920, 1036)), (1920, 1032));
        assert_eq!(stream_size_of((1247, 815)), (1240, 808));
        assert_eq!(stream_size_of((1920, 1080)), (1920, 1080));
        assert_eq!(stream_size_of((20, 30)), (64, 64));
    }

    #[test]
    fn window_ids() {
        assert_eq!(parse_window_id("window:12"), Some(12));
        assert_eq!(parse_window_id("window:x"), None);
        assert_eq!(parse_window_id("kms:card1:DP-1"), None);
    }

    #[test]
    fn scripts_name_one_window() {
        let js = with_window_script("{1b437daa-0369-4f58-8bac-863032b45a9f}", "w.noBorder = true;");
        assert!(js.contains("\"{1b437daa-0369-4f58-8bac-863032b45a9f}\")"), "{js}");
        assert_eq!(with_window_script("{1b437daa-0369-4f58-8bac-863032b45a9f}\"; evil()", "x"), "");
        assert_eq!(with_window_script("", "x"), "");
    }
}
