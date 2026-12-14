//! # X11 Screen Capture via XShm (X Shared Memory Extension)
//!
//! Uses shared memory to capture the screen without X server round-trip
//! overhead. The shared memory segment is allocated once during `start()`
//! and reused for every frame, eliminating per-frame allocation.
//!
//! ## Performance vs XGetImage
//!
//! | Method     | Per-frame alloc | X server round-trip | CPU copy   |
//! |------------|-----------------|---------------------|------------|
//! | XGetImage  | 8MB XImage      | Yes (synchronous)   | 8MB + 8MB  |
//! | XShmGetImage | None (reuse)  | Minimal             | 0 (shared) |

use std::os::raw::c_int;
use std::ptr;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};
use x11::xlib;
use x11::xshm;

use crate::capture::gpu_buffer::GpuBuffer;
use crate::capture::{CapturedFrame, ScreenCapture};
use crate::error::MediaError;
use crate::types::*;

/// X11-based screen capture backend using XShm for zero-copy shared memory.
pub struct X11Capture {
    display: *mut xlib::Display,
    root: xlib::Window,
    /// Size of the captured rectangle: the selected output, cut to the root
    /// window. The encoder scales it to the stream size.
    width: u32,
    height: u32,
    fps: u32,
    capture_x: i32,
    capture_y: i32,
    /// The output asked for in `start`, looked up again when a grab fails.
    display_id: String,
    capturing: bool,
    last_frame_time: Instant,
    /// When the capture rectangle was last checked after a failed grab.
    last_geometry_check: Option<Instant>,
    /// XShm shared memory segment info (persistent across frames).
    shm_info: xshm::XShmSegmentInfo,
    /// XImage backed by shared memory (persistent across frames).
    shm_image: *mut xlib::XImage,
    /// Size of the shared memory segment in bytes.
    shm_size: usize,
    /// Whether XShm was successfully initialized.
    shm_active: bool,
    /// Reusable tightly packed BGRA buffer handed to the encoder.
    bgra_buffer: Vec<u8>,
}

// Safety: X11 Display pointer is safe to send between threads when
// synchronized via X11_MUTEX. Shared memory pointers are process-global.
unsafe impl Send for X11Capture {}
unsafe impl Sync for X11Capture {}

/// The code of the X error caught by [`XErrorTrap`] (0 = none).
static TRAPPED_X_ERROR: AtomicU8 = AtomicU8::new(0);

unsafe extern "C" fn trap_x_error(
    _display: *mut xlib::Display,
    event: *mut xlib::XErrorEvent,
) -> c_int {
    let code = if event.is_null() {
        0
    } else {
        (*event).error_code
    };
    // 0 is "no error"; keep any error visible even if a code were 0.
    TRAPPED_X_ERROR.store(code.max(1), Ordering::Relaxed);
    0
}

type XErrorHandler =
    Option<unsafe extern "C" fn(*mut xlib::Display, *mut xlib::XErrorEvent) -> c_int>;

/// Catches X errors in place of Xlib's default handler, which prints the
/// error and exits the whole process. A capture rectangle that no longer fits
/// the screen (an output turned off or shrunk mid-session) answers BadMatch,
/// and that must become a capture error, not the end of the agent.
///
/// The handler is process-wide, so it is installed only around our own
/// requests, with `X11_MUTEX` held, and the previous one is put back on drop
/// (as `linux_nvfbc` does).
pub(crate) struct XErrorTrap {
    previous: XErrorHandler,
}

impl XErrorTrap {
    /// Caller holds `X11_MUTEX`.
    pub(crate) fn install() -> Self {
        TRAPPED_X_ERROR.store(0, Ordering::Relaxed);
        let previous = unsafe { xlib::XSetErrorHandler(Some(trap_x_error)) };
        Self { previous }
    }

    /// The error caught since `install`. A request with a reply reports its
    /// error before it returns; one without (XShmAttach) only after XSync.
    pub(crate) fn error(&self) -> Option<u8> {
        match TRAPPED_X_ERROR.load(Ordering::Relaxed) {
            0 => None,
            code => Some(code),
        }
    }
}

impl Drop for XErrorTrap {
    fn drop(&mut self) {
        unsafe {
            xlib::XSetErrorHandler(self.previous);
        }
    }
}

/// The capture rectangle: an output's rectangle cut to the root window, so a
/// grab never asks for pixels outside it (BadMatch). `None` when none of the
/// output is on the root window.
fn clamp_to_root(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    root_width: u32,
    root_height: u32,
) -> Option<(i32, i32, u32, u32)> {
    let (rw, rh) = (i64::from(root_width), i64::from(root_height));
    let x0 = i64::from(x).clamp(0, rw);
    let y0 = i64::from(y).clamp(0, rh);
    let x1 = (i64::from(x) + i64::from(width)).clamp(0, rw);
    let y1 = (i64::from(y) + i64::from(height)).clamp(0, rh);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// Checks that an XImage holds at least `width`x`height` pixels of 32 bits
/// each and returns its row length in bytes. Other formats (a 16-bit screen)
/// are not BGRA and are refused rather than read as if they were.
pub(crate) fn image_layout(
    bits_per_pixel: i32,
    bytes_per_line: i32,
    image_width: i32,
    image_height: i32,
    width: u32,
    height: u32,
) -> Result<usize, MediaError> {
    if bits_per_pixel != 32 {
        return Err(MediaError::CaptureError(format!(
            "X11 capture needs 32 bits per pixel (a 24-bit or 32-bit screen), the screen has {bits_per_pixel}"
        )));
    }
    let fits = i64::from(image_width) >= i64::from(width)
        && i64::from(image_height) >= i64::from(height)
        && i64::from(bytes_per_line) >= i64::from(width) * 4;
    if !fits {
        return Err(MediaError::CaptureError(format!(
            "X11 image {image_width}x{image_height} ({bytes_per_line} bytes per line) is smaller than {width}x{height}"
        )));
    }
    Ok(bytes_per_line as usize)
}

/// Copies `height` rows of `width` 32-bit pixels, `bytes_per_line` apart in
/// `src`, into `dst` as tightly packed BGRA. Rows can be padded, so the image
/// is never read as one `width*height*4` block.
pub(crate) fn copy_image_rows(
    src: &[u8],
    bytes_per_line: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) -> Result<(), MediaError> {
    let row = width
        .checked_mul(4)
        .ok_or_else(|| MediaError::CaptureError("X11 image too wide".into()))?;
    let needed = match height {
        0 => 0,
        h => bytes_per_line
            .checked_mul(h - 1)
            .and_then(|n| n.checked_add(row))
            .ok_or_else(|| MediaError::CaptureError("X11 image too large".into()))?,
    };
    if bytes_per_line < row || src.len() < needed {
        return Err(MediaError::CaptureError(format!(
            "X11 image has {} bytes, {width}x{height} needs {needed}",
            src.len()
        )));
    }
    dst.resize(row * height, 0);
    for (y, out) in dst.chunks_exact_mut(row.max(1)).take(height).enumerate() {
        let start = y * bytes_per_line;
        out.copy_from_slice(&src[start..start + row]);
    }
    Ok(())
}

impl X11Capture {
    /// Attempts to create a new X11 capture instance.
    pub fn new() -> Result<Self, MediaError> {
        unsafe {
            xlib::XInitThreads();
        }
        let display = {
            let _lock = crate::X11_MUTEX.lock().unwrap();
            unsafe { xlib::XOpenDisplay(ptr::null()) }
        };
        if display.is_null() {
            return Err(MediaError::CaptureError(
                "Failed to open X11 display. Check your DISPLAY environment variable.".into(),
            ));
        }
        let screen = unsafe { xlib::XDefaultScreen(display) };
        let root = unsafe { xlib::XRootWindow(display, screen) };

        let width = unsafe { xlib::XDisplayWidth(display, screen) } as u32;
        let height = unsafe { xlib::XDisplayHeight(display, screen) } as u32;

        log::info!(
            "Initialized X11 capture on root window ({}x{})",
            width,
            height
        );

        Ok(Self {
            display,
            root,
            width,
            height,
            fps: 60,
            capture_x: 0,
            capture_y: 0,
            display_id: String::new(),
            capturing: false,
            last_frame_time: Instant::now(),
            last_geometry_check: None,
            shm_info: unsafe { std::mem::zeroed() },
            shm_image: ptr::null_mut(),
            shm_size: 0,
            shm_active: false,
            bgra_buffer: Vec::new(),
        })
    }

    /// Bits per pixel of the screen's default depth in a ZPixmap image.
    /// Caller holds `X11_MUTEX`.
    fn screen_bits_per_pixel(&self) -> Option<i32> {
        unsafe {
            let depth = xlib::XDefaultDepth(self.display, xlib::XDefaultScreen(self.display));
            let mut count = 0;
            let formats = xlib::XListPixmapFormats(self.display, &mut count);
            if formats.is_null() {
                return None;
            }
            let bpp = std::slice::from_raw_parts(formats, count.max(0) as usize)
                .iter()
                .find(|f| f.depth == depth)
                .map(|f| f.bits_per_pixel);
            xlib::XFree(formats as *mut _);
            bpp
        }
    }

    /// The root window's current size, asked from the server: the size cached
    /// in the Display goes stale when the screen is resized.
    /// Caller holds `X11_MUTEX`.
    fn root_size(&self) -> Option<(u32, u32)> {
        let trap = XErrorTrap::install();
        let (mut root, mut x, mut y, mut w, mut h, mut border, mut depth) = (0, 0, 0, 0, 0, 0, 0);
        let ok = unsafe {
            xlib::XGetGeometry(
                self.display,
                self.root,
                &mut root,
                &mut x,
                &mut y,
                &mut w,
                &mut h,
                &mut border,
                &mut depth,
            )
        };
        (ok != 0 && trap.error().is_none() && w > 0 && h > 0).then_some((w, h))
    }

    /// Picks the capture rectangle: the output named `display_id` (else the
    /// primary one) at its real size, cut to the root window; the whole root
    /// window when xrandr lists no such output.
    fn select_area(&mut self) -> Result<(), MediaError> {
        let output = Self::query_xrandr_displays().ok().and_then(|displays| {
            displays
                .iter()
                .find(|(display, _, _)| display.id == self.display_id)
                .or_else(|| displays.iter().find(|(display, _, _)| display.is_primary))
                .filter(|(display, _, _)| display.width > 0 && display.height > 0)
                .map(|(display, x, y)| (display.id.clone(), *x, *y, display.width, display.height))
        });
        let (root_w, root_h) = {
            let _lock = crate::X11_MUTEX.lock().unwrap();
            self.root_size()
        }
        .ok_or_else(|| MediaError::CaptureError("Cannot read the X11 root window size".into()))?;

        let area = output
            .as_ref()
            .and_then(|(_, x, y, w, h)| clamp_to_root(*x, *y, *w, *h, root_w, root_h))
            .unwrap_or((0, 0, root_w, root_h));
        (self.capture_x, self.capture_y, self.width, self.height) = area;
        log::info!(
            "X11 capture area {}x{}+{}+{} ({}, root window {}x{})",
            self.width,
            self.height,
            self.capture_x,
            self.capture_y,
            output.map_or_else(
                || "whole screen".to_string(),
                |(id, ..)| format!("output '{id}'")
            ),
            root_w,
            root_h
        );
        Ok(())
    }

    /// After a failed grab: the screen may have shrunk or an output gone away,
    /// so the rectangle is looked up again (at most once a second, since it
    /// runs xrandr) and the shared memory image remade at the new size.
    fn recheck_area(&mut self) {
        if self
            .last_geometry_check
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.last_geometry_check = Some(Instant::now());
        let before = (self.capture_x, self.capture_y, self.width, self.height);
        if let Err(e) = self.select_area() {
            log::warn!("X11 capture: {e}");
            return;
        }
        if before != (self.capture_x, self.capture_y, self.width, self.height) && self.shm_active {
            self.cleanup_shm();
            if !self.init_shm() {
                log::warn!("XShm init failed; will use XGetImage fallback (slower)");
            }
        }
    }

    /// Initialize XShm shared memory segment and XImage.
    fn init_shm(&mut self) -> bool {
        let _lock = crate::X11_MUTEX.lock().unwrap();

        // Check if XShm extension is available
        let shm_available = unsafe { xshm::XShmQueryExtension(self.display) };
        if shm_available == 0 {
            log::warn!("XShm extension not available, falling back to XGetImage");
            return false;
        }

        let screen = unsafe { xlib::XDefaultScreen(self.display) };
        let visual = unsafe { xlib::XDefaultVisual(self.display, screen) };
        let depth = unsafe { xlib::XDefaultDepth(self.display, screen) } as u32;

        // Create XImage backed by shared memory
        let image = unsafe {
            xshm::XShmCreateImage(
                self.display,
                visual,
                depth,
                xlib::ZPixmap,
                ptr::null_mut(),
                &mut self.shm_info,
                self.width,
                self.height,
            )
        };

        if image.is_null() {
            log::warn!("XShmCreateImage failed, falling back to XGetImage");
            return false;
        }

        // Calculate shared memory size
        let image_size = unsafe {
            usize::try_from((*image).bytes_per_line).unwrap_or(0)
                * usize::try_from((*image).height).unwrap_or(0)
        };

        // Create the shared memory segment. Owner-only: the screen's pixels
        // go through it, and any local user could attach a 0777 segment. The
        // X server attaches it as the same user (or as root).
        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, image_size, libc::IPC_CREAT | 0o600) };

        if shmid < 0 {
            log::warn!("shmget failed: {}", std::io::Error::last_os_error());
            unsafe {
                xlib::XDestroyImage(image);
            }
            return false;
        }

        // Attach shared memory
        let shmaddr = unsafe { libc::shmat(shmid, ptr::null(), 0) };
        if shmaddr == (-1isize) as *mut libc::c_void {
            log::warn!("shmat failed: {}", std::io::Error::last_os_error());
            unsafe {
                libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                xlib::XDestroyImage(image);
            }
            return false;
        }

        self.shm_info.shmid = shmid;
        self.shm_info.shmaddr = shmaddr as *mut libc::c_char;
        self.shm_info.readOnly = xlib::False;

        // Point XImage data to shared memory
        unsafe {
            (*image).data = self.shm_info.shmaddr;
        }

        // Attach to X server. A refusal (a server that cannot attach the
        // segment, e.g. a remote one) comes back as an asynchronous error,
        // so XSync with the trap installed to see it here.
        let attached = {
            let trap = XErrorTrap::install();
            let attached = unsafe { xshm::XShmAttach(self.display, &mut self.shm_info) };
            unsafe {
                xlib::XSync(self.display, xlib::False);
            }
            attached != 0 && trap.error().is_none()
        };
        if !attached {
            log::warn!("XShmAttach failed, falling back to XGetImage");
            unsafe {
                libc::shmdt(shmaddr);
                libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                (*image).data = ptr::null_mut();
                xlib::XDestroyImage(image);
            }
            self.shm_info.shmaddr = ptr::null_mut();
            return false;
        }

        // Mark segment for deletion when all processes detach
        unsafe {
            libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
        }

        self.shm_image = image;
        self.shm_size = image_size;
        self.shm_active = true;

        log::info!(
            "XShm initialized: {}x{} depth={} shm_size={}MB",
            self.width,
            self.height,
            depth,
            image_size / (1024 * 1024)
        );

        true
    }

    /// Cleanup XShm resources.
    fn cleanup_shm(&mut self) {
        if !self.shm_active {
            return;
        }

        let _lock = crate::X11_MUTEX.lock().unwrap();

        unsafe {
            if !self.shm_image.is_null() {
                // The trap keeps a detach from a server in trouble from
                // ending the process.
                let _trap = XErrorTrap::install();
                xshm::XShmDetach(self.display, &mut self.shm_info);
                xlib::XSync(self.display, xlib::False);
                (*self.shm_image).data = ptr::null_mut();
                xlib::XDestroyImage(self.shm_image);
                self.shm_image = ptr::null_mut();
            }

            if !self.shm_info.shmaddr.is_null() {
                libc::shmdt(self.shm_info.shmaddr as *const libc::c_void);
                self.shm_info.shmaddr = ptr::null_mut();
            }
        }

        self.shm_size = 0;
        self.shm_active = false;
        log::info!("XShm resources cleaned up");
    }

    /// The pointer image to draw into the frame, or null. Caller holds
    /// `X11_MUTEX`; free the result with XFree.
    fn fetch_cursor(&self) -> *mut x11::xfixes::XFixesCursorImage {
        if crate::capture::should_embed_host_cursor() {
            unsafe { x11::xfixes::XFixesGetCursorImage(self.display) }
        } else {
            ptr::null_mut()
        }
    }

    /// Copies the grabbed image into the frame buffer and draws the pointer.
    fn finish_frame(
        &mut self,
        src: &[u8],
        bytes_per_line: usize,
        cursor: *mut x11::xfixes::XFixesCursorImage,
    ) -> Result<CapturedFrame, MediaError> {
        let copied = copy_image_rows(
            src,
            bytes_per_line,
            self.width as usize,
            self.height as usize,
            &mut self.bgra_buffer,
        );
        if !cursor.is_null() {
            if copied.is_ok() {
                unsafe {
                    draw_cursor(
                        &*cursor,
                        &mut self.bgra_buffer,
                        self.width,
                        self.height,
                        self.capture_x,
                        self.capture_y,
                    );
                }
            }
            unsafe {
                xlib::XFree(cursor as *mut _);
            }
        }
        copied?;

        // Swap buffer out to avoid clone (zero-copy handoff to encoder)
        let frame_data = std::mem::take(&mut self.bgra_buffer);

        let timestamp_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;

        Ok(CapturedFrame {
            buffer: GpuBuffer::CpuBuffer {
                data: frame_data,
                stride: self.width * 4,
                format: PixelFormat::BGRA,
                width: self.width,
                height: self.height,
            },
            timestamp_us,
            width: self.width,
            height: self.height,
            format: PixelFormat::BGRA,
            is_new_frame: true,
            cursor: None,
        })
    }

    /// Capture using XShm (fast path — no per-frame allocation, no X round-trip).
    fn capture_shm(&mut self) -> Result<CapturedFrame, MediaError> {
        let (bytes_per_line, cursor) = {
            let _lock = crate::X11_MUTEX.lock().unwrap();
            let trap = XErrorTrap::install();

            // XShmGetImage captures directly into shared memory — no allocation
            let result = unsafe {
                xshm::XShmGetImage(
                    self.display,
                    self.root,
                    self.shm_image,
                    self.capture_x,
                    self.capture_y,
                    xlib::XAllPlanes() as u32,
                )
            };

            if result == 0 || trap.error().is_some() {
                return Err(MediaError::CaptureError(format!(
                    "XShmGetImage failed (X error {})",
                    trap.error().unwrap_or(0)
                )));
            }
            let img = unsafe { &*self.shm_image };
            let bytes_per_line = image_layout(
                img.bits_per_pixel,
                img.bytes_per_line,
                img.width,
                img.height,
                self.width,
                self.height,
            )?;
            (bytes_per_line, self.fetch_cursor())
        };
        // Lock released — input injection can proceed immediately

        // Copy out of shared memory: the next grab overwrites it.
        let src = unsafe {
            std::slice::from_raw_parts(self.shm_info.shmaddr as *const u8, self.shm_size)
        };
        self.finish_frame(src, bytes_per_line, cursor)
    }

    /// Capture using XGetImage (slow fallback).
    fn capture_xgetimage(&mut self) -> Result<CapturedFrame, MediaError> {
        let (image, cursor) = {
            let _lock = crate::X11_MUTEX.lock().unwrap();
            let trap = XErrorTrap::install();
            let img = unsafe {
                xlib::XGetImage(
                    self.display,
                    self.root,
                    self.capture_x,
                    self.capture_y,
                    self.width,
                    self.height,
                    xlib::XAllPlanes(),
                    xlib::ZPixmap,
                )
            };
            if img.is_null() || trap.error().is_some() {
                if !img.is_null() {
                    unsafe {
                        xlib::XDestroyImage(img);
                    }
                }
                return Err(MediaError::CaptureError(format!(
                    "XGetImage failed (X error {})",
                    trap.error().unwrap_or(0)
                )));
            }
            (img, self.fetch_cursor())
        };

        let result = {
            let img = unsafe { &*image };
            match image_layout(
                img.bits_per_pixel,
                img.bytes_per_line,
                img.width,
                img.height,
                self.width,
                self.height,
            ) {
                Ok(bytes_per_line) => {
                    let len = bytes_per_line * img.height as usize;
                    let src = unsafe { std::slice::from_raw_parts(img.data as *const u8, len) };
                    self.finish_frame(src, bytes_per_line, cursor)
                }
                Err(e) => {
                    if !cursor.is_null() {
                        unsafe {
                            xlib::XFree(cursor as *mut _);
                        }
                    }
                    Err(e)
                }
            }
        };

        unsafe {
            xlib::XDestroyImage(image);
        }
        result
    }

    /// Parses `xrandr --query` output to enumerate connected displays.
    #[allow(dead_code)]
    fn parse_xrandr_output(output: &str) -> Vec<DisplayInfo> {
        Self::parse_xrandr_output_with_offsets(output)
            .into_iter()
            .map(|(display, _, _)| display)
            .collect()
    }

    fn parse_xrandr_output_with_offsets(output: &str) -> Vec<(DisplayInfo, i32, i32)> {
        let mut displays = Vec::new();

        for line in output.lines() {
            if !line.starts_with(' ') && line.contains(" connected") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 2 {
                    continue;
                }

                let id = parts[0].to_string();
                let is_primary = parts.contains(&"primary");
                let (width, height, x, y) =
                    Self::extract_xrandr_geometry(&parts).unwrap_or((0, 0, 0, 0));

                displays.push((
                    DisplayInfo {
                        id: id.clone(),
                        name: id,
                        width,
                        height,
                        refresh_rate: 0.0,
                        is_primary,
                    },
                    x,
                    y,
                ));
            }

            if line.starts_with("   ") && !displays.is_empty() {
                let trimmed = line.trim();
                if trimmed.contains('*') {
                    if let Some(hz) = Self::extract_active_refresh_rate(trimmed) {
                        if let Some((last, _, _)) = displays.last_mut() {
                            if last.refresh_rate == 0.0 {
                                last.refresh_rate = hz;
                            }
                        }
                    }
                }
            }
        }

        displays
    }

    fn extract_xrandr_geometry(parts: &[&str]) -> Option<(u32, u32, i32, i32)> {
        for part in parts {
            if !part.contains('x') || !part.contains('+') {
                continue;
            }

            let mut geometry = part.split('+');
            let resolution = geometry.next()?;
            let x = geometry.next()?.parse::<i32>().ok()?;
            let y = geometry.next()?.parse::<i32>().ok()?;
            let mut dims = resolution.split('x');
            let width = dims.next()?.parse::<u32>().ok()?;
            let height = dims.next()?.parse::<u32>().ok()?;
            return Some((width, height, x, y));
        }
        None
    }

    fn query_xrandr_displays() -> Result<Vec<(DisplayInfo, i32, i32)>, MediaError> {
        let output = std::process::Command::new("xrandr")
            .arg("--query")
            .output()
            .map_err(|e| MediaError::CaptureError(format!("xrandr failed: {}", e)))?;

        if !output.status.success() {
            return Err(MediaError::CaptureError(format!(
                "xrandr --query failed with status {}",
                output.status
            )));
        }

        let text = String::from_utf8_lossy(&output.stdout);
        Ok(Self::parse_xrandr_output_with_offsets(&text))
    }

    /// Extracts the active refresh rate from an xrandr mode line.
    #[allow(dead_code)]
    fn extract_active_refresh_rate(mode_line: &str) -> Option<f64> {
        for part in mode_line.split_whitespace().skip(1) {
            if part.contains('*') {
                let rate_str = part.trim_end_matches(|c| c == '*' || c == '+');
                if let Ok(rate) = rate_str.parse::<f64>() {
                    return Some(rate);
                }
            }
        }
        None
    }
}

impl Drop for X11Capture {
    fn drop(&mut self) {
        self.cleanup_shm();

        if !self.display.is_null() {
            let _lock = crate::X11_MUTEX.lock().unwrap();
            unsafe {
                xlib::XCloseDisplay(self.display);
            }
            log::info!("Closed X11 display connection");
        }
    }
}

#[async_trait::async_trait]
impl ScreenCapture for X11Capture {
    /// Lists available displays.
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, MediaError> {
        match Self::query_xrandr_displays() {
            Ok(displays) if !displays.is_empty() => Ok(displays
                .into_iter()
                .map(|(display, _, _)| display)
                .collect()),
            Ok(_) | Err(_) => Ok(vec![DisplayInfo {
                id: "default".to_string(),
                name: "Default X11 Display".to_string(),
                width: self.width,
                height: self.height,
                refresh_rate: 60.0,
                is_primary: true,
            }]),
        }
    }

    /// Starts screen capture, initializing XShm if available.
    async fn start(&mut self, display_id: &str, config: &StreamConfig) -> Result<(), MediaError> {
        // The output is captured at its own size; the encoder scales it to
        // the stream size. Capturing the stream size instead would ask the
        // server for pixels past the screen's edge, which it answers with
        // BadMatch.
        self.fps = config.fps;
        self.display_id = display_id.to_string();
        self.last_frame_time = Instant::now();
        self.last_geometry_check = None;

        if crate::capture::should_embed_host_cursor() {
            log::info!("X11 capture: embedding host cursor in video frames");
        } else {
            log::info!(
                "X11 capture: hiding host cursor from video frames; browser overlay will render it"
            );
        }

        let bpp = {
            let _lock = crate::X11_MUTEX.lock().unwrap();
            self.screen_bits_per_pixel()
        };
        if bpp != Some(32) {
            return Err(MediaError::CaptureError(format!(
                "X11 capture needs a 24-bit or 32-bit screen (32 bits per pixel), this one has {}",
                bpp.map_or_else(
                    || "an unknown format".to_string(),
                    |b| format!("{b} bits per pixel")
                )
            )));
        }

        // A restart can pick another output: the segment is remade at its size.
        self.cleanup_shm();
        self.select_area()?;

        // Try to initialize XShm for fast capture
        if !self.shm_active {
            if !self.init_shm() {
                log::warn!("XShm init failed; will use XGetImage fallback (slower)");
            }
        }

        self.capturing = true;
        let mode = if self.shm_active {
            "XShm"
        } else {
            "XGetImage (fallback)"
        };
        log::info!(
            "Started X11 capture at {}x{} {}fps via {}",
            self.width,
            self.height,
            self.fps,
            mode
        );
        Ok(())
    }

    /// Receives the next captured frame.
    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        if !self.capturing {
            return Err(MediaError::CaptureNotStarted);
        }

        self.last_frame_time = Instant::now();
        tokio::task::yield_now().await;

        // Use XShm fast path if available, otherwise fall back to XGetImage
        let frame = if self.shm_active {
            self.capture_shm()
        } else {
            self.capture_xgetimage()
        };
        if frame.is_err() {
            self.recheck_area();
        }
        frame
    }

    /// Stops screen capture.
    async fn stop(&mut self) -> Result<(), MediaError> {
        self.capturing = false;
        self.cleanup_shm();
        log::info!("Stopped X11 capture");
        Ok(())
    }

    /// Returns capturing status.
    fn is_capturing(&self) -> bool {
        self.capturing
    }
}

/// Draws the pointer image into a tightly packed BGRA frame of
/// `width`x`height` whose top-left is at (`capture_x`, `capture_y`) on the
/// root window.
unsafe fn draw_cursor(
    img: &x11::xfixes::XFixesCursorImage,
    bgra: &mut [u8],
    width: u32,
    height: u32,
    capture_x: i32,
    capture_y: i32,
) {
    let x_start = img.x as i32 - capture_x;
    let y_start = img.y as i32 - capture_y;
    let c_width = img.width as i32;
    let c_height = img.height as i32;
    if img.pixels.is_null() {
        return;
    }

    let pixel_count = (c_width * c_height) as usize;
    let pixels = std::slice::from_raw_parts(img.pixels, pixel_count);

    for cy in 0..c_height {
        let sy = y_start + cy;
        if sy < 0 || sy >= height as i32 {
            continue;
        }

        for cx in 0..c_width {
            let sx = x_start + cx;
            if sx < 0 || sx >= width as i32 {
                continue;
            }

            let pixel = pixels[(cy * c_width + cx) as usize] as u32;
            let alpha = (pixel >> 24) & 0xFF;
            if alpha == 0 {
                continue;
            }

            let red = (pixel >> 16) & 0xFF;
            let green = (pixel >> 8) & 0xFF;
            let blue = pixel & 0xFF;

            let idx = (sy as usize * width as usize + sx as usize) * 4;
            let Some(dst) = bgra.get_mut(idx..idx + 3) else {
                continue;
            };
            if alpha == 255 {
                dst.copy_from_slice(&[blue as u8, green as u8, red as u8]);
            } else {
                let blend =
                    |src: u32, dst: u8| ((src * alpha + dst as u32 * (255 - alpha)) / 255) as u8;
                dst[0] = blend(blue, dst[0]);
                dst[1] = blend(green, dst[1]);
                dst[2] = blend(red, dst[2]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_xrandr_output() {
        let xrandr_output = r#"Screen 0: minimum 320 x 200, current 5760 x 2160, maximum 16384 x 16384
DP-1 connected primary 3840x2160+0+0 (normal left inverted right x axis y axis) 597mm x 336mm
   3840x2160     60.00*+  30.00  
   2560x1440     59.95  
HDMI-1 disconnected (normal left inverted right x axis y axis)
DP-2 connected 1920x1080+3840+0 (normal left inverted right x axis y axis) 530mm x 300mm
   1920x1080     60.00*+  50.00    59.94  
"#;

        let displays = X11Capture::parse_xrandr_output(xrandr_output);
        assert_eq!(displays.len(), 2, "Should find 2 connected displays");

        assert_eq!(displays[0].id, "DP-1");
        assert_eq!(displays[0].width, 3840);
        assert_eq!(displays[0].height, 2160);
        assert!((displays[0].refresh_rate - 60.0).abs() < 0.01);
        assert!(displays[0].is_primary);

        assert_eq!(displays[1].id, "DP-2");
        assert_eq!(displays[1].width, 1920);
        assert_eq!(displays[1].height, 1080);
        assert!((displays[1].refresh_rate - 60.0).abs() < 0.01);
        assert!(!displays[1].is_primary);
    }

    #[test]
    fn capture_area_is_cut_to_the_root_window() {
        // Inside: unchanged.
        assert_eq!(
            clamp_to_root(0, 0, 1280, 720, 1280, 720),
            Some((0, 0, 1280, 720))
        );
        assert_eq!(
            clamp_to_root(1920, 0, 1920, 1080, 3840, 1080),
            Some((1920, 0, 1920, 1080))
        );
        // Past the right and bottom edges (a screen that shrank).
        assert_eq!(
            clamp_to_root(0, 0, 3840, 2160, 1280, 720),
            Some((0, 0, 1280, 720))
        );
        assert_eq!(
            clamp_to_root(1000, 500, 1920, 1080, 1280, 720),
            Some((1000, 500, 280, 220))
        );
        // A negative offset.
        assert_eq!(
            clamp_to_root(-100, -10, 300, 100, 1280, 720),
            Some((0, 0, 200, 90))
        );
        // Off the root window altogether.
        assert_eq!(clamp_to_root(1280, 0, 1920, 1080, 1280, 720), None);
        assert_eq!(clamp_to_root(i32::MAX, 0, u32::MAX, 1, 1280, 720), None);
        assert_eq!(clamp_to_root(0, 0, 0, 0, 1280, 720), None);
    }

    #[test]
    fn only_32_bit_images_of_the_full_size_are_read() {
        assert_eq!(image_layout(32, 5120, 1280, 720, 1280, 720).unwrap(), 5120);
        // Padded rows are fine.
        assert_eq!(image_layout(32, 5184, 1280, 720, 1280, 720).unwrap(), 5184);
        // A 16-bit screen is refused, not read as BGRA.
        assert!(image_layout(16, 2560, 1280, 720, 1280, 720).is_err());
        assert!(image_layout(24, 3840, 1280, 720, 1280, 720).is_err());
        // An image smaller than the frame.
        assert!(image_layout(32, 5120, 1280, 719, 1280, 720).is_err());
        assert!(image_layout(32, 4000, 1280, 720, 1280, 720).is_err());
        assert!(image_layout(32, -1, 1280, 720, 1280, 720).is_err());
    }

    #[test]
    fn rows_are_copied_by_their_real_length() {
        // 2x2 pixels, rows padded to 12 bytes.
        let src: Vec<u8> = (0..24).collect();
        let mut dst = Vec::new();
        copy_image_rows(&src, 12, 2, 2, &mut dst).unwrap();
        assert_eq!(
            dst,
            [0, 1, 2, 3, 4, 5, 6, 7, 12, 13, 14, 15, 16, 17, 18, 19]
        );
        // The last row does not need its padding.
        copy_image_rows(&src[..20], 12, 2, 2, &mut dst).unwrap();
        // Too short, or rows shorter than a line of pixels.
        assert!(copy_image_rows(&src[..19], 12, 2, 2, &mut dst).is_err());
        assert!(copy_image_rows(&src, 4, 2, 2, &mut dst).is_err());
        assert!(copy_image_rows(&src, usize::MAX, 2, 3, &mut dst).is_err());
        copy_image_rows(&[], 0, 0, 0, &mut dst).unwrap();
        assert!(dst.is_empty());
    }

    /// Against a real X server (Xvfb). Run with
    /// `DISPLAY=:99 cargo test --lib linux_x11 -- --ignored --test-threads=1`
    /// once with `Xvfb :99 -screen 0 1280x720x24` and once with `...x16`:
    /// a 24-bit screen streams at its own size from a private segment, a
    /// 16-bit one is a clear error.
    #[test]
    #[ignore = "needs an X server (Xvfb) on DISPLAY"]
    fn xvfb_capture() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut cap = X11Capture::new().expect("open DISPLAY");
            let depth =
                unsafe { xlib::XDefaultDepth(cap.display, xlib::XDefaultScreen(cap.display)) };
            let (root_w, root_h) = {
                let _lock = crate::X11_MUTEX.lock().unwrap();
                cap.root_size().unwrap()
            };
            // A stream size larger than the screen: the capture stays at the
            // screen's size instead of asking for pixels past its edge.
            let config = StreamConfig {
                width: root_w * 2,
                height: root_h * 2,
                ..StreamConfig::default()
            };
            let started = cap.start("no-such-output", &config).await;
            if depth != 24 && depth != 32 {
                let err = started.expect_err("a 16-bit screen must be refused");
                assert!(err.to_string().contains("bits per pixel"), "{err}");
                // Forcing a grab anyway is an error, not a crash.
                cap.width = root_w;
                cap.height = root_h;
                cap.capturing = true;
                assert!(cap.next_frame().await.is_err());
                return;
            }
            started.unwrap();
            assert!(cap.shm_active, "XShm should work on Xvfb");

            // The segment is the owner's alone.
            let mut ds: libc::shmid_ds = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe { libc::shmctl(cap.shm_info.shmid, libc::IPC_STAT, &mut ds) },
                0
            );
            assert_eq!(ds.shm_perm.mode & 0o777, 0o600);

            for _ in 0..3 {
                let frame = cap.next_frame().await.unwrap();
                assert_eq!((frame.width, frame.height), (root_w, root_h));
                match &frame.buffer {
                    GpuBuffer::CpuBuffer { data, stride, .. } => {
                        assert_eq!(*stride, root_w * 4);
                        assert_eq!(data.len(), (root_w * root_h * 4) as usize);
                    }
                    other => panic!("unexpected buffer {other:?}"),
                }
            }

            // A rectangle past the edge (the screen shrank under us): the
            // server answers BadMatch, which must be an error, not exit().
            // The next grab, after the area is checked again, works.
            cap.capture_x = 64;
            assert!(cap.next_frame().await.is_err());
            assert_eq!((cap.capture_x, cap.width), (0, root_w));
            cap.next_frame().await.unwrap();

            // The same through XGetImage.
            cap.cleanup_shm();
            cap.next_frame().await.unwrap();
            cap.capture_y = 32;
            cap.last_geometry_check = None;
            assert!(cap.next_frame().await.is_err());
            let frame = cap.next_frame().await.unwrap();
            assert_eq!((frame.width, frame.height), (root_w, root_h));
            cap.stop().await.unwrap();
        });
    }
}
