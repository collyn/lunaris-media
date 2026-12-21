//! The host's pointer in the stream's pixels.
//!
//! The cursor backends say where the pointer is on the desktop: Windows in
//! virtual desktop coordinates (`GetCursorPos`, DPI-scaled for this process,
//! which is not DPI aware), X11 on the root window, PipeWire and macOS in the
//! captured screen's pixels. Viewers draw it at `x / stream width` of the
//! picture. A stream smaller than what is captured (1920x1080 streamed at
//! 1280x720), a screen that is not the first (its desktop does not start at
//! 0,0) or a Windows desktop scaled to 150% put the drawn pointer elsewhere
//! than the host's (2026-12-22): positions are mapped here, by the pipeline,
//! before they are sent.

use std::sync::Mutex;

/// Per display id (the pipeline's): the captured size and the stream's.
static MAPS: Mutex<Vec<(String, ((u32, u32), (u32, u32)))>> = Mutex::new(Vec::new());

/// The pipeline of `display_id` captures `source` pixels and streams them at
/// `stream`; `None` when it ends.
pub fn set_sizes(display_id: &str, sizes: Option<((u32, u32), (u32, u32))>) {
    let Ok(mut maps) = MAPS.lock() else { return };
    maps.retain(|(id, _)| id != display_id);
    if let Some(sizes) = sizes {
        maps.push((display_id.to_string(), sizes));
    }
}

/// Where `(x, y)` of the desktop is in the stream of `display_id`.
pub fn to_stream(display_id: &str, x: i32, y: i32) -> (i32, i32) {
    let sizes = MAPS.lock().ok().and_then(|maps| maps.iter().find(|(id, _)| id == display_id).map(|(_, s)| *s));
    let Some((source, stream)) = sizes else { return (x, y) };
    map(x, y, desktop_rect(display_id), source, stream)
}

/// The display's rectangle in the cursor's coordinates (left, top, right,
/// bottom), where they are not the captured pixels from 0,0.
#[cfg(target_os = "windows")]
fn desktop_rect(display_id: &str) -> Option<(i32, i32, i32, i32)> {
    crate::input::windows_display_rect(if display_id.is_empty() { "default" } else { display_id })
}

#[cfg(not(target_os = "windows"))]
fn desktop_rect(_display_id: &str) -> Option<(i32, i32, i32, i32)> {
    None
}

/// `(x, y)` in the stream: from the display's rectangle when known (its
/// origin, and its size in the cursor's coordinates), else from the captured
/// size.
pub fn map(x: i32, y: i32, rect: Option<(i32, i32, i32, i32)>, source: (u32, u32), stream: (u32, u32)) -> (i32, i32) {
    let (left, top, width, height) = match rect {
        Some((l, t, r, b)) if r > l && b > t => (l, t, (r - l) as f64, (b - t) as f64),
        _ => (0, 0, source.0 as f64, source.1 as f64),
    };
    if width <= 0.0 || height <= 0.0 || stream.0 == 0 || stream.1 == 0 {
        return (x, y);
    }
    let sx = ((x - left) as f64 * stream.0 as f64 / width).round() as i32;
    let sy = ((y - top) as f64 * stream.1 as f64 / height).round() as i32;
    (sx, sy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_size_is_left_as_it_is() {
        assert_eq!(map(700, 300, None, (1920, 1080), (1920, 1080)), (700, 300));
    }

    #[test]
    fn a_smaller_stream_scales_the_position() {
        assert_eq!(map(1920, 1080, None, (1920, 1080), (1280, 720)), (1280, 720));
        assert_eq!(map(960, 540, None, (1920, 1080), (1280, 720)), (640, 360));
    }

    #[test]
    fn a_second_windows_screen_starts_at_its_own_origin() {
        // Right of a 1920 wide primary screen, streamed at its size.
        assert_eq!(map(1920 + 100, 50, Some((1920, 0, 3840, 1080)), (1920, 1080), (1920, 1080)), (100, 50));
        // Left of it: negative desktop coordinates.
        assert_eq!(map(-1820, 50, Some((-1920, 0, 0, 1080)), (1920, 1080), (1920, 1080)), (100, 50));
    }

    #[test]
    fn a_scaled_windows_desktop_is_mapped_by_its_rectangle() {
        // 3840x2160 at 150%: this process sees 2560x1440.
        assert_eq!(map(1280, 720, Some((0, 0, 2560, 1440)), (3840, 2160), (1920, 1080)), (960, 540));
    }

    #[test]
    fn sizes_are_kept_per_display_until_the_pipeline_ends() {
        set_sizes("map-test", Some(((1920, 1080), (1280, 720))));
        assert_eq!(to_stream("map-test", 1500, 900), (1000, 600));
        set_sizes("map-test", None);
        assert_eq!(to_stream("map-test", 1500, 900), (1500, 900));
    }
}
