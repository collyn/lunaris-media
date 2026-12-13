//! Window capture for an agent that runs as SYSTEM (the Windows service).
//!
//! Windows.Graphics.Capture refuses SYSTEM (`CreateForWindow` fails with
//! E_OUTOFMEMORY, impersonating the user does not help), so the agent starts
//! a helper process with the console user's token. The helper captures the
//! window and copies each frame into one of a few shared textures (NT
//! handles, keyed mutex); the agent opens them on its own device and copies
//! the frame out for its encoder.
//!
//! ```text
//!  agent (SYSTEM)                                   helper (console user)
//!  WgcHelperCapture ── Start{hwnd,fps} ──pipe──▶    run_helper: WgcWindowCapture
//!    DuplicateHandle ◀── Textures{gen,w,h,handles}   CopyResource → slot
//!    AcquireSync(1) → copy → ReleaseSync(0)          AcquireSync(0) … ReleaseSync(1)
//!                    ◀── Frame{gen,slot,ts}
//! ```
//!
//! The pipes are anonymous; the helper finds its ends in [`PIPES_ENV`].

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::FromRawHandle;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{IDXGIKeyedMutex, IDXGIResource1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE};
use windows::Win32::Security::*;
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::*;

use crate::capture::gpu_buffer::GpuBuffer;
use crate::capture::windows::DxgiCapture;
use crate::capture::windows_wgc::{parse_window_id, WgcWindowCapture};
use crate::capture::{CapturedFrame, ScreenCapture};
use crate::error::MediaError;
use crate::types::*;

/// Environment variable with the helper's pipe handles: `<read>,<write>`.
pub const PIPES_ENV: &str = "LUNARIS_WGC_HELPER_PIPES";
/// Shared textures in the ring.
const SLOTS: usize = 3;
/// While waiting for the next frame time the agent takes the helper's
/// frames this often, so its slots never all wait on the agent.
const POLL: Duration = Duration::from_millis(2);

/// The time the next frame goes out: frames leave at an even interval
/// (like the screen capture's frame pacing), whenever the window drew.
/// Late by more than an interval, the schedule starts again from now.
fn next_tick(due: Option<Instant>, now: Instant, interval: Duration) -> Instant {
    match due {
        Some(due) if due + interval > now => due,
        _ => now,
    }
}
/// Keyed mutex keys: the helper writes a slot at 0, the agent reads at 1.
const KEY_HELPER: u64 = 0;
const KEY_AGENT: u64 = 1;

/// Takes `mutex` with `key`. AcquireSync's WAIT_TIMEOUT (and
/// WAIT_ABANDONED) are success codes, which `windows`' Result takes for
/// Ok: the texture is not taken then, and a copy into or out of it is
/// dropped (the picture stays as it was).
fn acquire(mutex: &IDXGIKeyedMutex, key: u64, ms: u32) -> bool {
    let hr = unsafe { (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), key, ms) };
    hr == S_OK
}

// ---------------------------------------------------------------------------
// Protocol: [u32 len][u8 tag][payload], little-endian.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum ToHelper {
    Start { hwnd: i64, fps: u32 },
    SetFps(u32),
    Stop,
}

#[derive(Debug, Clone, PartialEq)]
enum FromHelper {
    Textures { generation: u32, width: u32, height: u32, handles: [u64; SLOTS] },
    Frame { generation: u32, slot: u32, timestamp_us: u64, rect: (i32, i32, i32, i32) },
    Closed,
    Error(String),
    /// A line of the helper's log, written in the agent's.
    Log(String),
}

fn write_msg(out: &mut impl Write, tag: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.extend_from_slice(&(1 + payload.len() as u32).to_le_bytes());
    buf.push(tag);
    buf.extend_from_slice(payload);
    out.write_all(&buf)?;
    out.flush()
}

fn read_msg(input: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut len = [0u8; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > 64 * 1024 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad message length"));
    }
    let mut buf = vec![0u8; len];
    input.read_exact(&mut buf)?;
    let tag = buf[0];
    buf.remove(0);
    Ok((tag, buf))
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()))
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).map_or(0, |s| u64::from_le_bytes(s.try_into().unwrap()))
}

impl ToHelper {
    fn send(&self, out: &mut impl Write) -> std::io::Result<()> {
        match self {
            ToHelper::Start { hwnd, fps } => {
                let mut p = hwnd.to_le_bytes().to_vec();
                p.extend_from_slice(&fps.to_le_bytes());
                write_msg(out, 1, &p)
            }
            ToHelper::SetFps(fps) => write_msg(out, 2, &fps.to_le_bytes()),
            ToHelper::Stop => write_msg(out, 3, &[]),
        }
    }
    fn parse(tag: u8, p: &[u8]) -> Option<Self> {
        match tag {
            1 => Some(ToHelper::Start { hwnd: u64_at(p, 0) as i64, fps: u32_at(p, 8) }),
            2 => Some(ToHelper::SetFps(u32_at(p, 0))),
            3 => Some(ToHelper::Stop),
            _ => None,
        }
    }
}

impl FromHelper {
    fn send(&self, out: &mut impl Write) -> std::io::Result<()> {
        match self {
            FromHelper::Textures { generation, width, height, handles } => {
                let mut p = Vec::new();
                p.extend_from_slice(&generation.to_le_bytes());
                p.extend_from_slice(&width.to_le_bytes());
                p.extend_from_slice(&height.to_le_bytes());
                for h in handles {
                    p.extend_from_slice(&h.to_le_bytes());
                }
                write_msg(out, 10, &p)
            }
            FromHelper::Frame { generation, slot, timestamp_us, rect } => {
                let mut p = Vec::new();
                p.extend_from_slice(&generation.to_le_bytes());
                p.extend_from_slice(&slot.to_le_bytes());
                p.extend_from_slice(&timestamp_us.to_le_bytes());
                for v in [rect.0, rect.1, rect.2, rect.3] {
                    p.extend_from_slice(&v.to_le_bytes());
                }
                write_msg(out, 11, &p)
            }
            FromHelper::Closed => write_msg(out, 12, &[]),
            FromHelper::Error(e) => write_msg(out, 13, e.as_bytes()),
            FromHelper::Log(line) => write_msg(out, 14, line.as_bytes()),
        }
    }
    fn parse(tag: u8, p: &[u8]) -> Option<Self> {
        match tag {
            10 => {
                let mut handles = [0u64; SLOTS];
                for (i, h) in handles.iter_mut().enumerate() {
                    *h = u64_at(p, 12 + 8 * i);
                }
                Some(FromHelper::Textures {
                    generation: u32_at(p, 0),
                    width: u32_at(p, 4),
                    height: u32_at(p, 8),
                    handles,
                })
            }
            11 => Some(FromHelper::Frame {
                generation: u32_at(p, 0),
                slot: u32_at(p, 4),
                timestamp_us: u64_at(p, 8),
                rect: (
                    u32_at(p, 16) as i32,
                    u32_at(p, 20) as i32,
                    u32_at(p, 24) as i32,
                    u32_at(p, 28) as i32,
                ),
            }),
            12 => Some(FromHelper::Closed),
            13 => Some(FromHelper::Error(String::from_utf8_lossy(p).into_owned())),
            14 => Some(FromHelper::Log(String::from_utf8_lossy(p).into_owned())),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Which capture: in-process, or through the helper.
// ---------------------------------------------------------------------------

/// The command that runs [`run_helper`]: the agent's executable and the
/// arguments of its helper mode.
static HELPER_COMMAND: Mutex<Option<(PathBuf, Vec<String>)>> = Mutex::new(None);

/// Sets the command that starts the helper (default: this executable with
/// `--wgc-helper`).
pub fn set_helper_command(exe: PathBuf, args: Vec<String>) {
    if let Ok(mut c) = HELPER_COMMAND.lock() {
        *c = Some((exe, args));
    }
}

fn helper_command() -> (PathBuf, Vec<String>) {
    HELPER_COMMAND
        .lock()
        .ok()
        .and_then(|c| c.clone())
        .unwrap_or_else(|| {
            (
                std::env::current_exe().unwrap_or_default(),
                vec!["--wgc-helper".to_string()],
            )
        })
}

/// Whether this process runs as LocalSystem.
pub fn running_as_system() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut buf = [0u64; 32];
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut _),
            std::mem::size_of_val(&buf) as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && IsWellKnownSid((*(buf.as_ptr() as *const TOKEN_USER)).User.Sid, WinLocalSystemSid)
            .as_bool()
    }
}

/// A capture backend for `window:<hwnd>` ids: in this process, or through
/// the helper when this process runs as SYSTEM.
pub fn create_window_capture() -> Result<Box<dyn ScreenCapture + Sync>, MediaError> {
    if running_as_system() {
        Ok(Box::new(WgcHelperCapture::new()))
    } else {
        Ok(Box::new(WgcWindowCapture::new()?))
    }
}

// ---------------------------------------------------------------------------
// Helper side.
// ---------------------------------------------------------------------------

struct SharedRing {
    generation: u32,
    width: u32,
    height: u32,
    textures: Vec<(ID3D11Texture2D, IDXGIKeyedMutex)>,
    handles: Vec<HANDLE>,
    next: usize,
}

impl Drop for SharedRing {
    fn drop(&mut self) {
        for h in &self.handles {
            unsafe {
                let _ = CloseHandle(*h);
            }
        }
    }
}

fn make_ring(device: &ID3D11Device, generation: u32, width: u32, height: u32) -> Result<SharedRing, MediaError> {
    let err = |what: &str, e: windows::core::Error| MediaError::CaptureError(format!("helper {what}: {e}"));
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
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32,
    };
    let mut textures = Vec::new();
    let mut handles = Vec::new();
    for _ in 0..SLOTS {
        let mut t = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut t)) }.map_err(|e| err("CreateTexture2D", e))?;
        let t = t.ok_or_else(|| MediaError::CaptureError("helper: no texture".into()))?;
        let resource: IDXGIResource1 = t.cast().map_err(|e| err("IDXGIResource1", e))?;
        let handle = unsafe {
            resource.CreateSharedHandle(
                None,
                (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0,
                PCWSTR::null(),
            )
        }
        .map_err(|e| err("CreateSharedHandle", e))?;
        let mutex: IDXGIKeyedMutex = t.cast().map_err(|e| err("IDXGIKeyedMutex", e))?;
        textures.push((t, mutex));
        handles.push(handle);
    }
    Ok(SharedRing { generation, width, height, textures, handles, next: 0 })
}

/// The helper's main: serves one agent over the pipes named in
/// [`PIPES_ENV`] until they close. Returns the process exit code.
/// The helper's log (info and up): lines kept until its loop sends them to
/// the agent (`FromHelper::Log`), the helper having no log of its own.
struct HelperLog;

static HELPER_LOG_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

impl log::Log for HelperLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let mut lines = HELPER_LOG_LINES.lock().unwrap();
            if lines.len() < 200 {
                lines.push(format!("{}", record.args()));
            }
        }
    }
    fn flush(&self) {}
}

fn send_helper_log(out: &mut impl Write) -> std::io::Result<()> {
    let lines = std::mem::take(&mut *HELPER_LOG_LINES.lock().unwrap());
    for line in lines {
        FromHelper::Log(line).send(out)?;
    }
    Ok(())
}

pub fn run_helper() -> i32 {
    if log::set_logger(&HelperLog).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    let Some((read_h, write_h)) = std::env::var(PIPES_ENV).ok().and_then(|v| {
        let (r, w) = v.split_once(',')?;
        Some((r.parse::<usize>().ok()?, w.parse::<usize>().ok()?))
    }) else {
        eprintln!("{PIPES_ENV} is not set");
        return 2;
    };
    // Physical pixels for window and client rectangles at any scaling.
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let mut input = unsafe { File::from_raw_handle(read_h as *mut _) };
    let mut output = unsafe { File::from_raw_handle(write_h as *mut _) };

    // Commands are read on their own thread so the capture loop never blocks on the pipe.
    let (tx, rx) = mpsc::channel::<Option<ToHelper>>();
    std::thread::spawn(move || loop {
        match read_msg(&mut input) {
            Ok((tag, p)) => {
                if let Some(m) = ToHelper::parse(tag, &p) {
                    if tx.send(Some(m)).is_err() {
                        return;
                    }
                }
            }
            Err(_) => {
                let _ = tx.send(None);
                return;
            }
        }
    });

    // Most helpers are started ahead and wait: ready for their window.
    crate::capture::windows_wgc::prewarm();
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(_) => return 3,
    };
    rt.block_on(async move {
        let mut capture: Option<Box<dyn crate::capture::windows_wgc::WindowSource>> = None;
        let mut ring: Option<SharedRing> = None;
        let mut generation = 0u32;
        let (mut dropped, mut dropped_since) = (0u32, Instant::now());
        // New pictures of the window, and sent: the first 5 s of a capture, then every 30 s.
        let (mut stats_from, mut taken, mut sent_count): (Option<Instant>, u32, u32) = (None, 0, 0);
        let mut first_stats = true;
        let mut current: Option<(i64, u32)> = None;
        loop {
            if send_helper_log(&mut output).is_err() {
                return 0;
            }
            // Commands first.
            // Waits for a command only when there is nothing to capture: a
            // capture stopped by a resize starts again at once.
            let command = if current.is_some() {
                match rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => return 0,
                }
            } else {
                match rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => return 0,
                }
            };
            match command {
                Some(None) => return 0,
                Some(Some(ToHelper::Stop)) => {
                    if let Some(mut c) = capture.take() {
                        let _ = c.stop().await;
                    }
                    ring = None;
                    current = None;
                    continue;
                }
                Some(Some(ToHelper::SetFps(fps))) => {
                    if let Some(c) = capture.as_mut() {
                        let _ = c.set_fps(fps).await;
                    }
                    if let Some(cur) = current.as_mut() {
                        cur.1 = fps;
                    }
                    continue;
                }
                Some(Some(ToHelper::Start { hwnd, fps })) => {
                    if let Some(mut c) = capture.take() {
                        let _ = c.stop().await;
                    }
                    ring = None;
                    current = Some((hwnd, fps));
                }
                None => {}
            }

            if capture.is_none() {
                let Some((hwnd, fps)) = current else { continue };
                let c = match crate::capture::windows_wgc::start_window_source(hwnd as isize, fps).await {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = FromHelper::Error(e.to_string()).send(&mut output);
                        current = None;
                        continue;
                    }
                };
                capture = Some(c);
                (stats_from, taken, sent_count, first_stats) = (Some(Instant::now()), 0, 0, true);
            }
            // The first 5 s, then every 30 s: a window whose pictures stop
            // shows here.
            let span = if first_stats { 5 } else { 30 };
            if stats_from.is_some_and(|t| t.elapsed() >= Duration::from_secs(span)) {
                let what = if first_stats { "first 5 s" } else { "last 30 s" };
                let _ = FromHelper::Log(format!("{what}: {taken} new pictures of the window, {sent_count} sent")).send(&mut output);
                (stats_from, taken, sent_count, first_stats) = (Some(Instant::now()), 0, 0, false);
            }
            let c = capture.as_mut().unwrap();

            // Minimised, a window draws nothing (its capture shrinks to its
            // title's 160x28): the agent keeps the last picture meanwhile.
            if let Some((hwnd, _)) = current {
                let minimized = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::IsIconic(HWND(hwnd as isize as *mut _)).as_bool()
                };
                if minimized {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            }

            match c.next_frame().await {
                Ok(frame) => {
                    if !frame.is_new_frame || frame.width == 0 {
                        continue;
                    }
                    taken += 1;
                    let GpuBuffer::D3D11Texture { texture, .. } = &frame.buffer else { continue };
                    let Some((dev_ptr, ctx_ptr)) = c.get_d3d11_device() else { continue };
                    let device_raw = dev_ptr as *mut std::ffi::c_void;
                    let context_raw = ctx_ptr as *mut std::ffi::c_void;
                    let (Some(device), Some(context), Some(source)) = (unsafe {
                        (
                            ID3D11Device::from_raw_borrowed(&device_raw),
                            ID3D11DeviceContext::from_raw_borrowed(&context_raw),
                            ID3D11Texture2D::from_raw_borrowed(texture),
                        )
                    }) else {
                        continue;
                    };
                    let size_changed = ring
                        .as_ref()
                        .map_or(true, |r| r.width != frame.width || r.height != frame.height);
                    if size_changed {
                        generation += 1;
                        match make_ring(device, generation, frame.width, frame.height) {
                            Ok(r) => {
                                let handles: [u64; SLOTS] =
                                    std::array::from_fn(|i| r.handles[i].0 as u64);
                                let m = FromHelper::Textures {
                                    generation,
                                    width: r.width,
                                    height: r.height,
                                    handles,
                                };
                                if m.send(&mut output).is_err()
                                {
                                    return 0;
                                }
                                ring = Some(r);
                            }
                            Err(e) => {
                                let _ = FromHelper::Error(e.to_string()).send(&mut output);
                                return 4;
                            }
                        }
                    }
                    let r = ring.as_mut().unwrap();
                    // A slot the agent still holds is skipped; if all are, the frame is dropped.
                    let mut sent = false;
                    for _ in 0..SLOTS {
                        let slot = r.next;
                        r.next = (r.next + 1) % SLOTS;
                        let (tex, mutex) = &r.textures[slot];
                        if !acquire(mutex, KEY_HELPER, 0) {
                            continue;
                        }
                        unsafe {
                            context.CopyResource(tex, source);
                            let _ = mutex.ReleaseSync(KEY_AGENT);
                        }
                        // The agent may be waiting on another thread: make the copy visible.
                        unsafe { context.Flush() };
                        let m = FromHelper::Frame {
                            generation: r.generation,
                            slot: slot as u32,
                            timestamp_us: frame.timestamp_us,
                            rect: c.input_rect().unwrap_or_default(),
                        };
                        if m.send(&mut output).is_err()
                        {
                            return 0;
                        }
                        sent = true;
                        sent_count += 1;
                        break;
                    }
                    if !sent {
                        dropped += 1;
                    }
                    if dropped > 0 && dropped_since.elapsed() >= Duration::from_secs(5) {
                        let _ = FromHelper::Log(format!("{dropped} frames dropped in 5 s: every slot held by the agent"))
                            .send(&mut output);
                        dropped = 0;
                        dropped_since = Instant::now();
                    }
                }
                Err(MediaError::CaptureReinit) => {
                    // Resized: start again; new textures follow with the first frame.
                    if let Some(mut c) = capture.take() {
                        let _ = c.stop().await;
                    }
                }
                Err(e) => {
                    let closed = e.to_string().contains("closed");
                    let _ = if closed { FromHelper::Closed } else { FromHelper::Error(e.to_string()) }
                        .send(&mut output);
                    if let Some(mut c) = capture.take() {
                        let _ = c.stop().await;
                    }
                    ring = None;
                    current = None;
                }
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Agent side.
// ---------------------------------------------------------------------------

struct HelperProcess {
    process: HANDLE,
    /// The console session it was started in (as its user).
    session: u32,
    to_helper: File,
    from_helper: mpsc::Receiver<Option<FromHelper>>,
}

// The handles are only used from one owner at a time.
unsafe impl Send for HelperProcess {}

/// A helper started ahead of need: a window shown next (an application's
/// dialog) starts capturing without waiting for a process to start
/// (300-400 ms of a dialog's 0.5 s on a Windows 10 VM).
static SPARE: std::sync::Mutex<Option<HelperProcess>> = std::sync::Mutex::new(None);

impl HelperProcess {
    fn alive(&self) -> bool {
        // Another user at the console since: not for their windows.
        unsafe { WaitForSingleObject(self.process, 0) != WAIT_OBJECT_0 && self.session == WTSGetActiveConsoleSessionId() }
    }
}

/// A helper: the spare one when it is still there, and another spare made
/// in the background for the next.
fn take_helper() -> Result<HelperProcess, MediaError> {
    let spare = SPARE.lock().unwrap().take().filter(|h| h.alive());
    let helper = match spare {
        Some(h) => {
            log::info!("Window capture helper: the one started ahead");
            h
        }
        None => spawn_helper()?,
    };
    std::thread::spawn(|| {
        if SPARE.lock().unwrap().is_some() {
            return;
        }
        match spawn_helper() {
            Ok(h) => *SPARE.lock().unwrap() = Some(h),
            Err(e) => log::warn!("No spare window capture helper: {e}"),
        }
    });
    Ok(helper)
}

impl Drop for HelperProcess {
    fn drop(&mut self) {
        unsafe {
            // Closing the pipe ends the helper; make sure.
            if WaitForSingleObject(self.process, 500) != WAIT_OBJECT_0 {
                let _ = TerminateProcess(self.process, 1);
            }
            let _ = CloseHandle(self.process);
        }
    }
}

/// The console user's token for the helper: the elevated (linked) token of
/// an administrator when there is one, so that elevated windows can be
/// captured too.
unsafe fn console_user_token() -> Result<HANDLE, MediaError> {
    let session = WTSGetActiveConsoleSessionId();
    let mut token = HANDLE::default();
    WTSQueryUserToken(session, &mut token)
        .map_err(|e| MediaError::CaptureError(format!("No user at the console (session {session}): {e}")))?;
    if std::env::var_os("LUNARIS_WGC_HELPER_PLAIN_TOKEN").is_some() {
        return Ok(token);
    }
    let mut linked = TOKEN_LINKED_TOKEN::default();
    let mut len = 0u32;
    if GetTokenInformation(
        token,
        TokenLinkedToken,
        Some(&mut linked as *mut _ as *mut _),
        std::mem::size_of::<TOKEN_LINKED_TOKEN>() as u32,
        &mut len,
    )
    .is_ok()
        && !linked.LinkedToken.is_invalid()
    {
        let mut primary = HANDLE::default();
        let dup = DuplicateTokenEx(
            linked.LinkedToken,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        );
        let _ = CloseHandle(linked.LinkedToken);
        if dup.is_ok() {
            log::info!("Window capture helper: the console user's elevated token");
            let _ = CloseHandle(token);
            return Ok(primary);
        }
        log::info!("Window capture helper: elevated token not usable: {:?}", dup.err());
    }
    Ok(token)
}

unsafe fn enable_privilege(name: PCWSTR) {
    let mut token = HANDLE::default();
    if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).is_err() {
        return;
    }
    let mut luid = LUID::default();
    if LookupPrivilegeValueW(None, name, &mut luid).is_ok() {
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
        };
        let _ = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
    }
    let _ = CloseHandle(token);
}

fn spawn_helper() -> Result<HelperProcess, MediaError> {
    let err = |what: &str, e: windows::core::Error| MediaError::CaptureError(format!("Window capture helper: {what}: {e}"));
    let (exe, args) = helper_command();
    unsafe {
        let inheritable = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        // agent → helper
        let (mut a_read, mut a_write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut a_read, &mut a_write, Some(&inheritable), 0).map_err(|e| err("CreatePipe", e))?;
        // helper → agent
        let (mut b_read, mut b_write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut b_read, &mut b_write, Some(&inheritable), 0).map_err(|e| err("CreatePipe", e))?;
        // The agent's ends stay here.
        let _ = SetHandleInformation(a_write, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
        let _ = SetHandleInformation(b_read, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));

        // Held by SYSTEM, not always enabled.
        enable_privilege(windows::core::w!("SeTcbPrivilege"));
        let token = console_user_token()?;
        enable_privilege(windows::core::w!("SeAssignPrimaryTokenPrivilege"));
        enable_privilege(windows::core::w!("SeIncreaseQuotaPrivilege"));

        // Only the two pipe ends are inherited.
        let inherit = [a_read, b_write];
        let mut size = 0usize;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
        let mut attr_buf = vec![0u8; size];
        let attrs = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr() as *mut _);
        InitializeProcThreadAttributeList(Some(attrs), 1, None, &mut size).map_err(|e| err("attributes", e))?;
        if std::env::var_os("LUNARIS_WGC_HELPER_NO_HANDLE_LIST").is_none() {
        UpdateProcThreadAttribute(
            attrs,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(inherit.as_ptr() as *const _),
            std::mem::size_of_val(&inherit),
            None,
            None,
        )
        .map_err(|e| err("handle list", e))?;
        }

        // Environment: this process's, plus where the pipes are.
        let mut env: Vec<u16> = Vec::new();
        for (k, v) in std::env::vars_os() {
            if k.to_string_lossy().eq_ignore_ascii_case(PIPES_ENV) {
                continue;
            }
            let mut s = k.clone();
            s.push("=");
            s.push(v);
            env.extend(std::os::windows::ffi::OsStrExt::encode_wide(s.as_os_str()));
            env.push(0);
        }
        let pipes = format!("{PIPES_ENV}={},{}", a_read.0 as usize, b_write.0 as usize);
        env.extend(pipes.encode_utf16());
        env.push(0);
        env.push(0);

        let mut cmd = format!("\"{}\"", exe.display());
        for a in &args {
            cmd.push(' ');
            if a.contains(' ') {
                cmd.push_str(&format!("\"{a}\""));
            } else {
                cmd.push_str(a);
            }
        }
        let mut cmd_w: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
        let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
        si.lpAttributeList = attrs;
        let mut pi = PROCESS_INFORMATION::default();
        let created = CreateProcessAsUserW(
            Some(token),
            PCWSTR::null(),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            Some(env.as_ptr() as *const _),
            PCWSTR::null(),
            &si as *const STARTUPINFOEXW as *const STARTUPINFOW,
            &mut pi,
        );
        DeleteProcThreadAttributeList(attrs);
        let _ = CloseHandle(token);
        let _ = CloseHandle(a_read);
        let _ = CloseHandle(b_write);
        created.map_err(|e| err("CreateProcessAsUserW", e))?;
        let _ = CloseHandle(pi.hThread);
        log::info!("Window capture helper started (pid {}) as the console user", pi.dwProcessId);

        let to_helper = File::from_raw_handle(a_write.0);
        let mut from = File::from_raw_handle(b_read.0);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("lunaris-wgc-helper-reader".into())
            .spawn(move || loop {
                match read_msg(&mut from) {
                    Ok((tag, p)) => {
                        if let Some(m) = FromHelper::parse(tag, &p) {
                            if tx.send(Some(m)).is_err() {
                                return;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(None);
                        return;
                    }
                }
            })
            .map_err(|e| MediaError::CaptureError(format!("helper reader thread: {e}")))?;
        Ok(HelperProcess { process: pi.hProcess, session: WTSGetActiveConsoleSessionId(), to_helper, from_helper: rx })
    }
}

struct OpenedRing {
    generation: u32,
    width: u32,
    height: u32,
    textures: Vec<(ID3D11Texture2D, IDXGIKeyedMutex)>,
}

/// `window:<hwnd>` capture through the helper (agent side).
pub struct WgcHelperCapture {
    helper: Option<HelperProcess>,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    ring: Option<OpenedRing>,
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    started_size: Option<(u32, u32)>,
    have_frame: bool,
    hwnd: isize,
    display_id: String,
    fps: u32,
    last_rect: Option<(i32, i32, i32, i32)>,
    last_timestamp: u64,
    pending_reinit: bool,
    /// The window the helper was asked to capture.
    hwnd_started: isize,
    /// Stopped for a resize: the helper goes on, the next start resumes.
    resume: bool,
    /// A frame of the new size is in `texture` already (resume).
    resume_frame: bool,
    retired: Option<ID3D11Texture2D>,
    /// When the next frame goes out (`next_tick`).
    next_due: Option<Instant>,
    timer: Option<crate::win_timer::HighPrecisionTimer>,
}

unsafe impl Send for WgcHelperCapture {}
unsafe impl Sync for WgcHelperCapture {}

impl WgcHelperCapture {
    pub fn new() -> Self {
        Self {
            helper: None,
            device: None,
            context: None,
            ring: None,
            texture: None,
            width: 0,
            height: 0,
            started_size: None,
            have_frame: false,
            hwnd: 0,
            display_id: String::new(),
            fps: 60,
            last_rect: None,
            last_timestamp: 0,
            pending_reinit: false,
            hwnd_started: 0,
            resume: false,
            resume_frame: false,
            retired: None,
            next_due: None,
            timer: None,
        }
    }

    fn send(&mut self, m: ToHelper) -> Result<(), MediaError> {
        let helper = self.helper.as_mut().ok_or(MediaError::CaptureNotStarted)?;
        m.send(&mut helper.to_helper)
            .map_err(|e| MediaError::CaptureError(format!("Window capture helper is gone: {e}")))
    }

    fn open_ring(&mut self, generation: u32, width: u32, height: u32, handles: [u64; SLOTS]) -> Result<(), MediaError> {
        let err = |what: &str, e: windows::core::Error| MediaError::CaptureError(format!("helper textures: {what}: {e}"));
        let helper = self.helper.as_ref().ok_or(MediaError::CaptureNotStarted)?;
        let device = self.device.as_ref().ok_or(MediaError::CaptureNotStarted)?;
        let device1: ID3D11Device1 = device.cast().map_err(|e| err("ID3D11Device1", e))?;
        let mut textures = Vec::new();
        for h in handles {
            let mut local = HANDLE::default();
            unsafe {
                DuplicateHandle(
                    helper.process,
                    HANDLE(h as *mut _),
                    GetCurrentProcess(),
                    &mut local,
                    0,
                    false,
                    DUPLICATE_SAME_ACCESS,
                )
            }
            .map_err(|e| err("DuplicateHandle", e))?;
            let opened: Result<ID3D11Texture2D, _> = unsafe { device1.OpenSharedResource1(local) };
            unsafe {
                let _ = CloseHandle(local);
            }
            let t = opened.map_err(|e| err("OpenSharedResource1", e))?;
            let m: IDXGIKeyedMutex = t.cast().map_err(|e| err("IDXGIKeyedMutex", e))?;
            textures.push((t, m));
        }
        self.ring = Some(OpenedRing { generation, width, height, textures });
        Ok(())
    }

    fn ensure_texture(&mut self, width: u32, height: u32) -> Result<(), MediaError> {
        if self.texture.is_some() && self.width == width && self.height == height {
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
        let mut t = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut t)) }
            .map_err(|e| MediaError::CaptureError(format!("Window capture texture: {e}")))?;
        // The encoder may still hold the old one until it is rebuilt.
        self.retired = self.texture.take();
        self.texture = t;
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Handles one message; `Ok(true)` when a new frame was copied.
    fn handle(&mut self, m: FromHelper, copy: bool) -> Result<bool, MediaError> {
        match m {
            FromHelper::Textures { generation, width, height, handles } => {
                self.open_ring(generation, width, height, handles)?;
                if let Some(started) = self.started_size {
                    if started != (width, height) {
                        log::info!(
                            "Window capture: window resized {}x{} -> {}x{}: re-initialising",
                            started.0, started.1, width, height
                        );
                        self.pending_reinit = true;
                    }
                }
                Ok(false)
            }
            FromHelper::Frame { generation, slot, timestamp_us, rect } => {
                // Input lands on the window's client area, as the helper (DPI
                // aware) sees it.
                if rect.2 > rect.0 && self.last_rect != Some(rect) {
                    self.last_rect = Some(rect);
                    crate::input::note_windows_display_rect(&self.display_id, rect);
                }
                let Some(ring) = &self.ring else { return Ok(false) };
                if ring.generation != generation {
                    return Ok(false);
                }
                let (w, h) = (ring.width, ring.height);
                let Some((tex, mutex)) = ring.textures.get(slot as usize).cloned() else {
                    return Ok(false);
                };
                if !acquire(&mutex, KEY_AGENT, 100) {
                    log::warn!("Window capture helper: frame in slot {slot} not taken (the helper still holds it)");
                    return Ok(false);
                }
                let mut copied = false;
                // While a resize waits for the pipeline, the new size's
                // frames are kept too: a window that stops drawing after
                // the resize has its picture when the stream resumes.
                if copy {
                    if self.started_size.is_none() && !self.pending_reinit {
                        self.started_size = Some((w, h));
                    }
                    if self.ensure_texture(w, h).is_ok() {
                        if let (Some(ctx), Some(dst)) = (&self.context, &self.texture) {
                            unsafe { ctx.CopyResource(dst, &tex) };
                            copied = !self.pending_reinit;
                            self.resume_frame = self.pending_reinit;
                            self.last_timestamp = timestamp_us;
                        }
                    }
                }
                unsafe {
                    let _ = mutex.ReleaseSync(KEY_HELPER);
                }
                Ok(copied)
            }
            FromHelper::Log(line) => {
                log::info!("Window capture helper: {line}");
                Ok(false)
            }
            FromHelper::Closed => Err(MediaError::SourceClosed),
            FromHelper::Error(e) => Err(MediaError::CaptureError(format!("Window capture helper: {e}"))),
        }
    }

    /// Takes every waiting message; copies only the newest frame.
    fn drain(&mut self, first: FromHelper) -> Result<bool, MediaError> {
        let mut messages = vec![first];
        if let Some(h) = &self.helper {
            while let Ok(m) = h.from_helper.try_recv() {
                match m {
                    Some(m) => messages.push(m),
                    None => return Err(MediaError::CaptureError("Window capture helper exited".into())),
                }
            }
        }
        let last_frame = messages.iter().rposition(|m| matches!(m, FromHelper::Frame { .. }));
        let mut new = false;
        for (i, m) in messages.into_iter().enumerate() {
            new |= self.handle(m, Some(i) == last_frame)?;
        }
        Ok(new)
    }

    fn recv(&mut self, timeout: Duration) -> Result<Option<FromHelper>, MediaError> {
        let h = self.helper.as_ref().ok_or(MediaError::CaptureNotStarted)?;
        match h.from_helper.recv_timeout(timeout) {
            Ok(Some(m)) => Ok(Some(m)),
            Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.helper = None;
                Err(MediaError::CaptureError("Window capture helper exited".into()))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        }
    }

    fn frame(&self, is_new_frame: bool) -> CapturedFrame {
        CapturedFrame {
            buffer: GpuBuffer::D3D11Texture {
                texture: self.texture.as_ref().map_or(std::ptr::null_mut(), |t| t.as_raw()),
                array_index: 0,
            },
            timestamp_us: self.last_timestamp,
            width: self.width,
            height: self.height,
            format: PixelFormat::BGRA,
            is_new_frame,
            cursor: None,
        }
    }
}

#[async_trait::async_trait]
impl ScreenCapture for WgcHelperCapture {
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, MediaError> {
        Ok(Vec::new())
    }

    async fn start(&mut self, display_id: &str, config: &StreamConfig) -> Result<(), MediaError> {
        let hwnd = parse_window_id(display_id)
            .ok_or_else(|| MediaError::CaptureError(format!("Not a window capture id: {display_id}")))?;
        self.hwnd = hwnd;
        self.display_id = display_id.to_string();
        self.fps = config.fps.max(1);
        self.next_due = None;
        if self.device.is_none() {
            let (device, context) = DxgiCapture::create_d3d11_device()?;
            self.device = Some(device);
            self.context = Some(context);
        }
        if self.helper.is_none() {
            self.helper = Some(take_helper()?);
            self.resume = false;
        }
        let resume = std::mem::take(&mut self.resume) && self.ring.is_some() && self.hwnd_started == hwnd;
        self.started_size = None;
        self.pending_reinit = false;
        self.have_frame = false;
        if resume && std::mem::take(&mut self.resume_frame) && self.texture.is_some() {
            self.started_size = Some((self.width, self.height));
            self.have_frame = true;
        }
        if !resume {
            self.resume_frame = false;
            self.ring = None;
            self.last_rect = None;
            self.send(ToHelper::Start { hwnd: hwnd as i64, fps: self.fps })?;
        }
        self.hwnd_started = hwnd;

        // The first frame decides the stream size.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !self.have_frame {
            if let Some(m) = self.recv(Duration::from_millis(100))? {
                if self.drain(m)? {
                    self.have_frame = true;
                }
            }
        }
        if !self.have_frame {
            return Err(MediaError::CaptureError("Window capture helper sent no frame".into()));
        }
        log::info!("Window capture (helper) started: hwnd {hwnd} {}x{}", self.width, self.height);
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        if self.pending_reinit {
            return Err(MediaError::CaptureReinit);
        }
        let interval = Duration::from_nanos(1_000_000_000 / self.fps as u64);
        let due = next_tick(self.next_due, Instant::now(), interval);
        // Until the frame time, take what the helper sends; the newest
        // frame goes out on time, an unchanged window repeats its last.
        let mut new = false;
        loop {
            if let Some(m) = self.recv(Duration::ZERO)? {
                new |= self.drain(m)?;
                if self.pending_reinit {
                    return Err(MediaError::CaptureReinit);
                }
            }
            let now = Instant::now();
            if now >= due {
                break;
            }
            self.timer
                .get_or_insert_with(crate::win_timer::HighPrecisionTimer::new)
                .sleep_for((due - now).min(POLL));
        }
        self.next_due = Some(due + interval);
        Ok(self.frame(new))
    }

    async fn stop(&mut self) -> Result<(), MediaError> {
        if self.pending_reinit {
            // A resize: the helper captures on at the new size (its new
            // textures are open already); `start` resumes.
            self.resume = true;
            return Ok(());
        }
        // The helper stays for a restart; dropping this ends it.
        self.resume = false;
        let _ = self.send(ToHelper::Stop);
        self.ring = None;
        Ok(())
    }

    async fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.fps = fps.max(1);
        let _ = self.send(ToHelper::SetFps(self.fps));
        Ok(())
    }

    fn is_capturing(&self) -> bool {
        self.helper.is_some() && self.ring.is_some()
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

#[cfg(test)]
mod tests {
    #[test]
    fn frames_leave_at_an_even_interval() {
        let i = Duration::from_millis(16);
        let t0 = Instant::now();
        assert_eq!(next_tick(None, t0, i), t0);
        // On time or a little late: the schedule holds.
        assert_eq!(next_tick(Some(t0 + i), t0 + Duration::from_millis(3), i), t0 + i);
        assert_eq!(next_tick(Some(t0 + i), t0 + i + Duration::from_millis(5), i), t0 + i);
        // More than an interval behind: start again from now.
        let late = t0 + i * 3;
        assert_eq!(next_tick(Some(t0 + i), late, i), late);
    }

    use super::*;

    #[test]
    fn messages_round_trip() {
        let mut buf = Vec::new();
        ToHelper::Start { hwnd: -5, fps: 120 }.send(&mut buf).unwrap();
        FromHelper::Textures { generation: 2, width: 640, height: 480, handles: [1, 2, 3] }.send(&mut buf).unwrap();
        FromHelper::Frame { generation: 2, slot: 1, timestamp_us: 99, rect: (-10, 20, 300, 400) }.send(&mut buf).unwrap();
        FromHelper::Error("x".into()).send(&mut buf).unwrap();
        let mut r = &buf[..];
        let (t, p) = read_msg(&mut r).unwrap();
        assert_eq!(ToHelper::parse(t, &p), Some(ToHelper::Start { hwnd: -5, fps: 120 }));
        let (t, p) = read_msg(&mut r).unwrap();
        assert_eq!(
            FromHelper::parse(t, &p),
            Some(FromHelper::Textures { generation: 2, width: 640, height: 480, handles: [1, 2, 3] })
        );
        let (t, p) = read_msg(&mut r).unwrap();
        assert_eq!(
            FromHelper::parse(t, &p),
            Some(FromHelper::Frame { generation: 2, slot: 1, timestamp_us: 99, rect: (-10, 20, 300, 400) })
        );
        let (t, p) = read_msg(&mut r).unwrap();
        assert_eq!(FromHelper::parse(t, &p), Some(FromHelper::Error("x".into())));
    }
}
