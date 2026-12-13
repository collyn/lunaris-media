//! A window's picture drawn by `PrintWindow(PW_RENDERFULLCONTENT)`: the
//! fallback of the Windows.Graphics.Capture window source
//! (`windows_wgc.rs`) for a window whose capture shows nothing new or only
//! black (seen with Chromium/CEF windows: Chrome, the NVIDIA app), and its
//! first picture when the capture is slow to give one.
//!
//! `PW_RENDERFULLCONTENT` (Windows 8.1+) has DWM draw the window as it
//! shows it, DirectComposition and GPU content included, into a GDI
//! bitmap; it works on covered windows. The cost is a copy on the CPU and
//! a message the window's UI thread answers, each picture: the caller
//! takes few of them (probes, or ~30 a second once it has switched).
//!
//! ```text
//!   SendMessageTimeout(WM_NULL, 35 ms)   -- a hung window is not asked
//!   PrintWindow(hwnd, memory DC, PW_RENDERFULLCONTENT)
//!     -> top-down BGRA DIB of the window rectangle (GetWindowRect)
//!   caller: crop to the visible frame, upload to its texture
//! ```

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, IsIconic, SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_NULL,
};

const PW_RENDERFULLCONTENT: u32 = 2;

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(hwnd: HWND, hdc: HDC, flags: u32) -> BOOL;
}

/// The bitmap a window is drawn into, kept between pictures.
pub struct PrintWindowGrabber {
    dc: HDC,
    bitmap: Option<(HBITMAP, HGDIOBJ, *mut u8)>,
    size: (i32, i32),
}

// Used from the task that owns the capture only.
unsafe impl Send for PrintWindowGrabber {}
unsafe impl Sync for PrintWindowGrabber {}

/// One picture: the window's rectangle on the desktop and its pixels
/// (top-down BGRA rows of `stride` bytes).
pub struct Grab<'a> {
    pub window: (i32, i32, i32, i32),
    pub bits: &'a [u8],
    pub stride: usize,
}

impl PrintWindowGrabber {
    pub fn new() -> Self {
        Self { dc: unsafe { CreateCompatibleDC(None) }, bitmap: None, size: (0, 0) }
    }

    /// The last picture's pixels and row stride.
    pub fn bits(&self) -> Option<(&[u8], usize)> {
        let (_, _, bits) = self.bitmap?;
        let stride = self.size.0 as usize * 4;
        Some((unsafe { std::slice::from_raw_parts(bits as *const u8, stride * self.size.1 as usize) }, stride))
    }

    fn ensure_bitmap(&mut self, w: i32, h: i32) -> bool {
        if self.bitmap.is_some() && self.size == (w, h) {
            return true;
        }
        self.free_bitmap();
        if self.dc.is_invalid() {
            return false;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // Negative: rows top-down, as the textures are.
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(bitmap) = (unsafe { CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) }) else {
            return false;
        };
        if bits.is_null() {
            unsafe {
                let _ = DeleteObject(bitmap.into());
            }
            return false;
        }
        let old = unsafe { SelectObject(self.dc, bitmap.into()) };
        self.bitmap = Some((bitmap, old, bits as *mut u8));
        self.size = (w, h);
        true
    }

    fn free_bitmap(&mut self) {
        if let Some((bitmap, old, _)) = self.bitmap.take() {
            unsafe {
                let _ = SelectObject(self.dc, old);
                let _ = DeleteObject(bitmap.into());
            }
        }
        self.size = (0, 0);
    }

    /// Draws window `hwnd`. None when it does not answer within 35 ms (hung:
    /// PrintWindow would wait for it), is minimised or cannot be drawn.
    pub fn grab(&mut self, hwnd: isize) -> Option<Grab<'_>> {
        let h = HWND(hwnd as *mut _);
        if unsafe { IsIconic(h) }.as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        unsafe { GetWindowRect(h, &mut rect) }.ok()?;
        let (w, ht) = (rect.right - rect.left, rect.bottom - rect.top);
        if w < 2 || ht < 2 || w > 16384 || ht > 16384 {
            return None;
        }
        let mut answer = 0usize;
        let alive = unsafe {
            SendMessageTimeoutW(h, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG | SMTO_BLOCK, 35, Some(&mut answer))
        };
        if alive.0 == 0 {
            return None;
        }
        if !self.ensure_bitmap(w, ht) {
            return None;
        }
        let printed = unsafe { PrintWindow(h, self.dc, PW_RENDERFULLCONTENT) }.as_bool();
        unsafe {
            let _ = GdiFlush();
        }
        if !printed {
            return None;
        }
        let (_, _, bits) = self.bitmap?;
        let stride = w as usize * 4;
        let bits = unsafe { std::slice::from_raw_parts(bits as *const u8, stride * ht as usize) };
        Some(Grab { window: (rect.left, rect.top, rect.right, rect.bottom), bits, stride })
    }
}

impl Drop for PrintWindowGrabber {
    fn drop(&mut self) {
        self.free_bitmap();
        if !self.dc.is_invalid() {
            unsafe {
                let _ = DeleteDC(self.dc);
            }
        }
    }
}

/// Whether the region (x, y, w, h) of BGRA rows is black: a grid of
/// samples, all darker than 8 in each colour.
pub fn region_is_black(bits: &[u8], stride: usize, x: u32, y: u32, w: u32, h: u32) -> bool {
    const GRID: u32 = 24;
    for gy in 0..GRID {
        for gx in 0..GRID {
            let px = x + (w - 1) * gx / (GRID - 1);
            let py = y + (h - 1) * gy / (GRID - 1);
            let at = py as usize * stride + px as usize * 4;
            if let Some(p) = bits.get(at..at + 3) {
                if p.iter().any(|&c| c >= 8) {
                    return false;
                }
            }
        }
    }
    true
}

/// A hash of the region's colours (every second row, alpha left out):
/// tells a changed picture from the same one.
pub fn region_hash(bits: &[u8], stride: usize, x: u32, y: u32, w: u32, h: u32) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for row in (y..y + h).step_by(2) {
        let start = row as usize * stride + x as usize * 4;
        let Some(line) = bits.get(start..start + w as usize * 4) else { break };
        for px in line.chunks_exact(4) {
            let v = u32::from_le_bytes([px[0], px[1], px[2], 0]) as u64;
            hash = (hash ^ v).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_and_hash_of_a_region() {
        let (w, h) = (40u32, 30u32);
        let stride = w as usize * 4;
        let mut bits = vec![0u8; stride * h as usize];
        assert!(region_is_black(&bits, stride, 0, 0, w, h));
        let before = region_hash(&bits, stride, 0, 0, w, h);
        // Alpha alone changes nothing.
        bits[3] = 255;
        assert_eq!(region_hash(&bits, stride, 0, 0, w, h), before);
        assert!(region_is_black(&bits, stride, 0, 0, w, h));
        // A grey picture is not black, and hashes otherwise.
        for p in bits.chunks_exact_mut(4) {
            p[..3].copy_from_slice(&[60, 60, 60]);
        }
        assert!(!region_is_black(&bits, stride, 0, 0, w, h));
        assert_ne!(region_hash(&bits, stride, 0, 0, w, h), before);
        // Outside the region: not looked at.
        assert!(!region_is_black(&bits, stride, 2, 2, 10, 10));
    }
}
