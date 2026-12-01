//! macOS: prints each pointer picture cursor/macos.rs hands out (size, hot
//! spot) for `SECS` seconds (default 20), moving the pointer across the
//! screen when `MOVE=1`. Run in the GUI session.
#[cfg(target_os = "macos")]
fn main() {
    use lunaris_media::cursor::create_cursor_capture;
    let secs: u64 = std::env::var("SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let mv = std::env::var("MOVE").is_ok_and(|v| v == "1");
    let mut cap = create_cursor_capture().expect("cursor capture");
    cap.start().unwrap();
    let start = std::time::Instant::now();
    let mut i = 0u32;
    while start.elapsed().as_secs() < secs {
        if mv {
            use core_graphics::event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton};
            use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
            use core_graphics::geometry::CGPoint;
            i += 1;
            let x = ((i * 37) % 1900) as f64;
            let y = ((i * 23) % 1070) as f64;
            let src = CGEventSource::new(CGEventSourceStateID::HIDSystemState).unwrap();
            if let Ok(e) = CGEvent::new_mouse_event(
                src,
                CGEventType::MouseMoved,
                CGPoint::new(x, y),
                CGMouseButton::Left,
            ) {
                e.post(CGEventTapLocation::HID);
            }
        }
        let s = cap.get_cursor_state().unwrap();
        if let Some(img) = s.image {
            println!(
                "at {},{} visible={} image {}x{} hot {},{}",
                s.x, s.y, s.visible, img.width, img.height, img.hotspot_x, img.hotspot_y
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
}
#[cfg(not(target_os = "macos"))]
fn main() {}
