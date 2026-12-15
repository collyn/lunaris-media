//! macOS: lists the application windows (Accessibility) and streams one
//! (ScreenCaptureKit) for a while, telling each new picture size.
//! Run inside the GUI session (ScreenCaptureKit refuses SSH sessions):
//! `mac_window_capture [window id] [seconds]`.

#[cfg(target_os = "macos")]
#[tokio::main]
async fn main() {
    use lunaris_media::capture::macos_windows as mac;
    env_logger::init();
    println!("Accessibility: {}", mac::trusted());
    let windows = mac::windows();
    for w in &windows {
        println!("{:>6} pid {:>6} state {:#06x} parent {:?} {:?} \"{}\" {}", w.handle, w.pid, w.state, w.parent, w.geometry, w.title, w.app_id);
    }
    println!("usable areas: {:?}", mac::usable_areas());
    let args: Vec<String> = std::env::args().collect();
    let Some(id) = args.get(1).and_then(|a| a.parse::<isize>().ok()) else { return };
    let seconds: u64 = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(10);
    let mut cap = lunaris_media::capture::create_capture_for(&format!("window:{id}")).expect("capture");
    let config = lunaris_media::types::StreamConfig { fps: 30, ..Default::default() };
    cap.start(&format!("window:{id}"), &config).await.expect("start");
    println!("stream size {:?}", cap.stream_size());
    let sheet = args.get(3).is_some_and(|a| a == "sheet");
    let t0 = std::time::Instant::now();
    let mut step = 0;
    let (mut frames, mut last) = (0, (0, 0));
    let mut shot_sec = u64::MAX;
    while t0.elapsed().as_secs() < seconds {
        if sheet && step == 0 && t0.elapsed().as_secs() >= 2 {
            // Cmd+P: the print sheet.
            step = 1;
            mac::set_state(id, mac::state::ACTIVE, true);
            std::thread::sleep(std::time::Duration::from_millis(300));
            key(35, true);
            println!("{:5.2} s Cmd+P", t0.elapsed().as_secs_f64());
        }
        if sheet && step == 1 && t0.elapsed().as_secs() >= 6 {
            step = 2;
            // The sheet's Cancel button (a test helper, when given).
            if let Ok(helper) = std::env::var("SHEET_CANCEL") {
                let _ = std::process::Command::new(helper).args(["cancel", &id.to_string()]).status();
            } else {
                key(53, false);
            }
            println!("{:5.2} s sheet cancelled", t0.elapsed().as_secs_f64());
        }
        match cap.next_frame().await {
            Ok(f) => {
                if f.is_new_frame {
                    frames += 1;
                    // SHOTS=<dir>: one picture each 1/4 s (with
                    // LUNARIS_MAC_ZERO_COPY=0, BGRA in memory).
                    if let (Ok(dir), lunaris_media::capture::gpu_buffer::GpuBuffer::CpuBuffer { data, stride, width, height, .. }) =
                        (std::env::var("SHOTS"), &f.buffer)
                    {
                        let sec = t0.elapsed().as_millis() as u64 / 250;
                        if sec != shot_sec && !data.is_empty() {
                            shot_sec = sec;
                            let mut rgba = Vec::with_capacity((*width * *height * 4) as usize);
                            for y in 0..*height as usize {
                                for px in data[y * *stride as usize..][..*width as usize * 4].chunks(4) {
                                    rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
                                }
                            }
                            let _ = image::save_buffer(format!("{dir}/shot-{sec:03}.png"), &rgba, *width, *height, image::ExtendedColorType::Rgba8);
                        }
                    }
                }
                if f.width > 0 && (f.width, f.height) != last {
                    last = (f.width, f.height);
                    println!("{:5.2} s picture {}x{}", t0.elapsed().as_secs_f64(), f.width, f.height);
                }
            }
            Err(lunaris_media::error::MediaError::CaptureReinit) => {
                cap.stop().await.ok();
                cap.start(&format!("window:{id}"), &config).await.expect("restart");
                println!("{:5.2} s reinit: stream size {:?}", t0.elapsed().as_secs_f64(), cap.stream_size());
            }
            Err(e) => {
                println!("ended: {e}");
                break;
            }
        }
    }
    println!("{frames} new frames in {seconds} s");
    cap.stop().await.ok();
}

/// Presses and lets go key `code` (with Command when `command`).
#[cfg(target_os = "macos")]
fn key(code: u16, command: bool) {
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else { return };
    for down in [true, false] {
        if let Ok(e) = CGEvent::new_keyboard_event(source.clone(), code, down) {
            if command {
                e.set_flags(CGEventFlags::CGEventFlagCommand);
            }
            e.post(CGEventTapLocation::HID);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
