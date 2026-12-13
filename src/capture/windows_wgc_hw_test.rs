//! [`WgcWindowCapture`] against a real desktop: one window captured and
//! encoded with the encoder the pipeline would pick (zero-copy on the
//! capture's D3D11 device).
//!
//! Needs an interactive desktop session (not session 0). By default the test
//! opens its own window and animates it at about 60 Hz; with
//! `LUNARIS_WGC_TITLE=<part of a title>` it captures that existing window
//! instead (a game, a browser, ...), for `LUNARIS_WGC_SECS` seconds (5).
//!
//! ```text
//! cargo test --lib wgc_window_hw -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Writes `wgc-window.h264` and `wgc-window.bmp` (the last frame read back)
//! to `LUNARIS_WGC_TEST_OUT` (default: the temporary directory).

use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use super::wgc_helper;
use super::windows_wgc::window_is_capturable;
use crate::capture::gpu_buffer::GpuBuffer;
use crate::encode::{create_encoder, EncoderConfig};
use crate::error::MediaError;
use crate::types::*;

static PAINTS: AtomicU32 = AtomicU32::new(0);
static TEST_HWND: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let n = PAINTS.fetch_add(1, Ordering::Relaxed);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            // Background changes colour; a bar moves across.
            let bg = CreateSolidBrush(windows::Win32::Foundation::COLORREF(
                ((n * 3) % 256) | (((n * 5) % 256) << 8) | (((n * 7) % 256) << 16),
            ));
            FillRect(dc, &rc, bg);
            let _ = DeleteObject(bg.into());
            let x = (n as i32 * 8) % (rc.right.max(1));
            let bar = RECT { left: x, top: 0, right: x + 40, bottom: rc.bottom };
            let white = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x00FF_FFFF));
            FillRect(dc, &bar, white);
            let _ = DeleteObject(white.into());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Median, 95th percentile, largest and spread (ms) of frame gaps.
fn gap_stats(gaps: &mut [f64]) -> String {
    if gaps.is_empty() {
        return "none".into();
    }
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = gaps.len() as f64;
    let mean = gaps.iter().sum::<f64>() / n;
    let sd = (gaps.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / n).sqrt();
    format!(
        "median {:.1} p95 {:.1} max {:.1} sd {:.1} ms ({} gaps)",
        gaps[gaps.len() / 2],
        gaps[((n * 0.95) as usize).min(gaps.len() - 1)],
        gaps[gaps.len() - 1],
        sd,
        gaps.len()
    )
}

/// Opens the animated test window on its own thread; returns its HWND.
fn open_test_window() -> isize {
    std::thread::spawn(|| unsafe {
        let instance = GetModuleHandleW(None).expect("GetModuleHandleW");
        let class = w!("LunarisWgcTest");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("Lunaris window capture test"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            100,
            1000,
            700,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .expect("CreateWindowExW");
        SetTimer(Some(hwnd), 1, 1, None);
        let _ = SetForegroundWindow(hwnd);
        if std::env::var_os("LUNARIS_WGC_COVER").is_some() {
            // A topmost window over half of the captured one: the capture
            // must still show the captured window's own content there.
            let _ = CreateWindowExW(
                WS_EX_TOPMOST,
                w!("STATIC"),
                w!("cover"),
                WS_POPUP | WS_VISIBLE | WS_BORDER,
                300,
                250,
                700,
                500,
                None,
                None,
                Some(instance.into()),
                None,
            );
        }
        TEST_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    TEST_HWND.store(0, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(5);
    while TEST_HWND.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "the test window did not open");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    TEST_HWND.load(Ordering::SeqCst)
}

fn find_window(part: &str) -> Option<(isize, String)> {
    struct Search {
        part: String,
        found: Option<(isize, String)>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let search = &mut *(lp.0 as *mut Search);
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut buf);
        let title = String::from_utf16_lossy(&buf[..len.max(0) as usize]);
        if !title.is_empty()
            && title.to_lowercase().contains(&search.part)
            && window_is_capturable(hwnd.0 as isize)
        {
            search.found = Some((hwnd.0 as isize, title));
            return false.into();
        }
        true.into()
    }
    let mut search = Search {
        part: part.to_lowercase(),
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut search as *mut Search as isize));
    }
    search.found
}

fn out_dir() -> PathBuf {
    std::env::var_os("LUNARIS_WGC_TEST_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Reads the frame back and writes it as a 32-bit BMP.
fn save_bmp(device_ptr: usize, context_ptr: usize, frame: &crate::capture::CapturedFrame, path: &PathBuf) {
    let GpuBuffer::D3D11Texture { texture, .. } = &frame.buffer else {
        return;
    };
    unsafe {
        let device_raw = device_ptr as *mut std::ffi::c_void;
        let context_raw = context_ptr as *mut std::ffi::c_void;
        let device = ID3D11Device::from_raw_borrowed(&device_raw).unwrap();
        let context = ID3D11DeviceContext::from_raw_borrowed(&context_raw).unwrap();
        let source = ID3D11Texture2D::from_raw_borrowed(texture).unwrap();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        source.GetDesc(&mut desc);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        device.CreateTexture2D(&desc, None, Some(&mut staging)).unwrap();
        let staging = staging.unwrap();
        context.CopyResource(&staging, source);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
        let (w, h) = (desc.Width as usize, desc.Height as usize);
        let mut file = Vec::with_capacity(54 + w * h * 4);
        let size = (54 + w * h * 4) as u32;
        file.extend_from_slice(b"BM");
        file.extend_from_slice(&size.to_le_bytes());
        file.extend_from_slice(&0u32.to_le_bytes());
        file.extend_from_slice(&54u32.to_le_bytes());
        file.extend_from_slice(&40u32.to_le_bytes());
        file.extend_from_slice(&(w as i32).to_le_bytes());
        file.extend_from_slice(&(-(h as i32)).to_le_bytes());
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&32u16.to_le_bytes());
        file.extend_from_slice(&[0u8; 24]);
        for y in 0..h {
            let row = std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                w * 4,
            );
            file.extend_from_slice(row);
        }
        context.Unmap(&staging, 0);
        std::fs::write(path, file).unwrap();
    }
}

/// Runs `wgc_window_hw` again as SYSTEM in the console session, the way
/// the agent service runs: with the primary token of the process
/// `LUNARIS_WGC_TOKEN_PID` (winlogon.exe of the console session), started
/// from an elevated administrator (needs SeImpersonatePrivilege).
#[test]
#[ignore = "needs an elevated Windows session and LUNARIS_WGC_TOKEN_PID"]
fn wgc_window_as_system() {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::*;
    use windows::Win32::System::Threading::*;
    let pid: u32 = std::env::var("LUNARIS_WGC_TOKEN_PID")
        .expect("LUNARIS_WGC_TOKEN_PID")
        .parse()
        .unwrap();
    unsafe {
        // SeDebugPrivilege, to open winlogon's token.
        let mut own = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut own,
        )
        .expect("own token");
        let mut luid = windows::Win32::Foundation::LUID::default();
        LookupPrivilegeValueW(None, w!("SeDebugPrivilege"), &mut luid).expect("luid");
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        AdjustTokenPrivileges(own, false, Some(&tp), 0, None, None).expect("SeDebugPrivilege");

        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).expect("OpenProcess");
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_DUPLICATE | TOKEN_QUERY, &mut token).expect("token");
        let mut primary = HANDLE::default();
        DuplicateTokenEx(
            token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
        .expect("DuplicateTokenEx");
        let exe = std::env::current_exe().unwrap();
        let out = out_dir().join("system-out.txt");
        let forwarded: String = std::env::vars()
            .filter(|(k, _)| k.starts_with("LUNARIS_WGC_") && k != "LUNARIS_WGC_TOKEN_PID")
            .map(|(k, v)| format!("set {k}={v}&& "))
            .collect();
        let cmd = format!(
            "cmd.exe /c \"{forwarded}set RUST_LOG=info&& \"{}\" wgc_window_hw --ignored --nocapture --test-threads=1 > \"{}\" 2>&1\"",
            exe.display(),
            out.display()
        );
        let mut cmd_w: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
        let desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: windows::core::PWSTR(desktop.as_ptr() as *mut _),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        CreateProcessWithTokenW(
            primary,
            CREATE_PROCESS_LOGON_FLAGS(0),
            None,
            Some(windows::core::PWSTR(cmd_w.as_mut_ptr())),
            CREATE_NO_WINDOW,
            None,
            None,
            &si,
            &mut pi,
        )
        .expect("CreateProcessWithTokenW");
        WaitForSingleObject(pi.hProcess, 120_000);
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(pi.hThread);
        println!("{}", std::fs::read_to_string(&out).unwrap_or_default());
    }
}

/// The helper side, started by `wgc_window_hw` when it runs as SYSTEM.
#[test]
#[ignore = "started by wgc_window_hw as the helper"]
fn wgc_helper_child() {
    if std::env::var_os(wgc_helper::PIPES_ENV).is_some() {
        let _ = env_logger::builder().is_test(true).try_init();
        wgc_helper::run_helper();
    }
}

#[test]
#[ignore = "needs a Windows desktop session"]
fn wgc_window_hw() {
    let who = std::process::Command::new("whoami").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    println!("wgc: running as {who}");
    let _ = env_logger::builder().is_test(true).try_init();
    let secs: u64 = std::env::var("LUNARIS_WGC_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let by_hwnd = std::env::var("LUNARIS_WGC_HWND").ok().and_then(|h| h.parse::<isize>().ok());
    let (hwnd, title, own) = match std::env::var("LUNARIS_WGC_TITLE") {
        _ if by_hwnd.is_some() => (by_hwnd.unwrap(), "LUNARIS_WGC_HWND".to_string(), false),
        Ok(part) if !part.is_empty() => {
            let (hwnd, title) = find_window(&part).expect("no visible window with that title");
            (hwnd, title, false)
        }
        _ => (open_test_window(), "own test window".to_string(), true),
    };
    println!("wgc: capturing hwnd {hwnd} ({title})");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let id = format!("window:{hwnd}");
        let config = StreamConfig::default();
        if wgc_helper::running_as_system() {
            // The helper is this test binary, in `wgc_helper_child`.
            wgc_helper::set_helper_command(
                std::env::current_exe().unwrap(),
                vec![
                    "capture::windows_wgc_hw_test::wgc_helper_child".into(),
                    "--ignored".into(),
                    "--exact".into(),
                    "--nocapture".into(),
                ],
            );
            println!("wgc: SYSTEM: capturing through the helper");
        }
        let mut capture = wgc_helper::create_window_capture().unwrap();
        let started = Instant::now();
        capture.start(&id, &config).await.expect("start");
        println!("wgc: started in {} ms", started.elapsed().as_millis());

        let mut phase = 0;
        let mut stream = Vec::new();
        let mut reinit_ms = None;
        loop {
            let (device, context) = capture.get_d3d11_device().expect("device");
            let first = capture.next_frame().await.expect("first frame");
            let (w, h) = (first.width, first.height);
            println!("wgc: phase {phase}: {w}x{h}");
            assert!(w > 0 && h > 0, "no picture from the window");

            let mut encoder = create_encoder().unwrap();
            encoder
                .initialize(&EncoderConfig {
                    codec: VideoCodec::H264,
                    width: w,
                    height: h,
                    fps: 60,
                    bitrate_kbps: 15_000,
                    keyframe_interval: 240,
                    d3d11_device: Some(device),
                    d3d11_context: Some(context),
                    ..EncoderConfig::default()
                })
                .expect("encoder");
            println!("wgc: encoder {}", encoder.encoder_info().name);

            let t0 = Instant::now();
            let (mut frames, mut new_frames) = (0u32, 0u32);
            let mut encode_ms = Vec::new();
            // Gaps between the frames the pipeline gets, and between new ones.
            let (mut gaps, mut new_gaps) = (Vec::new(), Vec::new());
            let (mut prev, mut prev_new) = (Instant::now(), None::<Instant>);
            let mut last = first;
            let mut resized = false;
            let run_for = Duration::from_secs(if own && phase == 0 { 3 } else { secs });
            let outcome = loop {
                if t0.elapsed() >= run_for {
                    break Ok(());
                }
                let frame = match capture.next_frame().await {
                    Ok(f) => f,
                    Err(e) => break Err(e),
                };
                frames += 1;
                let now = Instant::now();
                gaps.push((now - prev).as_secs_f64() * 1000.0);
                prev = now;
                if frame.is_new_frame {
                    if let Some(p) = prev_new {
                        new_gaps.push((now - p).as_secs_f64() * 1000.0);
                    }
                    prev_new = Some(now);
                }
                if !frame.is_new_frame {
                    last = frame;
                    continue;
                }
                new_frames += 1;
                let e0 = Instant::now();
                for p in encoder.encode(&frame.buffer, frame.timestamp_us).expect("encode") {
                    stream.extend_from_slice(&p.data);
                }
                encode_ms.push(e0.elapsed().as_secs_f64() * 1000.0);
                last = frame;
                // Own window: resize it once in the first phase.
                if own && phase == 0 && !resized && t0.elapsed() > Duration::from_secs(2) {
                    resized = true;
                    unsafe {
                        let _ = SetWindowPos(
                            HWND(hwnd as *mut _),
                            None,
                            0,
                            0,
                            1280,
                            800,
                            SWP_NOMOVE | SWP_NOZORDER,
                        );
                    }
                    reinit_ms = Some(Instant::now());
                }
            };
            let secs = t0.elapsed().as_secs_f64();
            encode_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let median = encode_ms.get(encode_ms.len() / 2).copied().unwrap_or(0.0);
            println!(
                "wgc: phase {phase}: {:.1} s, {} frames ({:.1}/s), {} new ({:.1}/s), encode median {:.2} ms, own window paints {}",
                secs,
                frames,
                frames as f64 / secs,
                new_frames,
                new_frames as f64 / secs,
                median,
                PAINTS.load(Ordering::Relaxed)
            );
            println!("wgc: phase {phase}: frame gaps {}", gap_stats(&mut gaps));
            println!("wgc: phase {phase}: new-frame gaps {}", gap_stats(&mut new_gaps));
            save_bmp(device, context, &last, &out_dir().join(format!("wgc-window-{phase}.bmp")));
            match outcome {
                Ok(()) => break,
                Err(MediaError::CaptureReinit) => {
                    capture.stop().await.unwrap();
                    capture.start(&id, &config).await.expect("restart");
                    if let Some(t) = reinit_ms.take() {
                        println!("wgc: resize -> restarted in {} ms", t.elapsed().as_millis());
                    }
                    phase += 1;
                    assert!(phase < 4, "too many re-initialisations");
                }
                Err(e) => panic!("next_frame: {e}"),
            }
        }
        capture.stop().await.unwrap();
        let path = out_dir().join("wgc-window.h264");
        std::fs::write(&path, &stream).unwrap();
        println!("wgc: wrote {} ({} bytes)", path.display(), stream.len());
    });
    if own {
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// `window:<hwnd>` through [`WindowsScreenCapture`]: the own test window
/// goes fullscreen (no caption, the whole monitor), the capture switches to
/// the monitor; it goes back, the capture follows the window again.
#[test]
#[ignore = "needs a Windows desktop session"]
fn wgc_fullscreen_switch_hw() {
    let _ = env_logger::builder().is_test(true).try_init();
    use crate::capture::windows::WindowsScreenCapture;
    use crate::capture::ScreenCapture;
    let hwnd = open_test_window();
    let h = HWND(hwnd as *mut _);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async move {
        let id = format!("window:{hwnd}");
        let config = StreamConfig::default();
        let mut capture = WindowsScreenCapture::new().unwrap();
        capture.start(&id, &config).await.expect("start");
        println!("fs: window: stream size {:?}", capture.stream_size());

        // Run frames until a re-initialisation, then restart like the pipeline.
        async fn until_reinit(capture: &mut WindowsScreenCapture, id: &str, config: &StreamConfig) -> Duration {
            let t0 = Instant::now();
            loop {
                match capture.next_frame().await {
                    Ok(_) => {}
                    Err(MediaError::CaptureReinit) => break,
                    Err(e) => panic!("next_frame: {e}"),
                }
                assert!(t0.elapsed() < Duration::from_secs(5), "no switch");
            }
            let took = t0.elapsed();
            capture.stop().await.unwrap();
            capture.start(id, config).await.expect("restart");
            took
        }

        // A few frames as a window.
        for _ in 0..30 {
            capture.next_frame().await.expect("frame");
        }
        let (saved_style, saved) = unsafe {
            let style = GetWindowLongW(h, GWL_STYLE);
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            (style, r)
        };
        unsafe {
            let monitor = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(monitor, &mut info);
            let m = info.rcMonitor;
            SetWindowLongW(h, GWL_STYLE, (saved_style as u32 & !WS_OVERLAPPEDWINDOW.0 | WS_POPUP.0) as i32);
            let _ = SetWindowPos(h, Some(HWND_TOP), m.left, m.top, m.right - m.left, m.bottom - m.top, SWP_FRAMECHANGED | SWP_SHOWWINDOW);
        }
        let took = until_reinit(&mut capture, &id, &config).await;
        println!("fs: fullscreen -> switched after {} ms, stream size {:?}", took.as_millis(), capture.stream_size());
        for _ in 0..30 {
            capture.next_frame().await.expect("monitor frame");
        }
        unsafe {
            SetWindowLongW(h, GWL_STYLE, saved_style);
            let _ = SetWindowPos(
                h,
                None,
                saved.left,
                saved.top,
                saved.right - saved.left,
                saved.bottom - saved.top,
                SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOZORDER,
            );
        }
        let took = until_reinit(&mut capture, &id, &config).await;
        println!("fs: window again -> switched after {} ms, stream size {:?}", took.as_millis(), capture.stream_size());
        for _ in 0..30 {
            capture.next_frame().await.expect("window frame");
        }
        capture.stop().await.unwrap();
    });
    unsafe {
        let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}
