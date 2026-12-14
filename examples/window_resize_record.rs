//! Streams an application window through the real pipeline while it is made
//! smaller and then maximised (what a viewer does), as the agent does: a
//! key frame asked for every 3 s once maximised (a viewer's PLI). Every
//! encoded frame is written to a file, to be decoded and checked.
//!
//! cargo run --example window_resize_record -- --title Firefox --codec h264 \
//!     --output /tmp/w.h264 [--shrink 800x600] [--seconds 14]
//!
//! Linux only (X11 window or KWin window, `linux_windows`).

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() {
    use lunaris_media::capture::linux_kwin::state;
    use lunaris_media::capture::linux_windows as windows;
    use lunaris_media::pipeline::{MediaEvent, MediaPipeline, PipelineCommand};
    use lunaris_media::types::{FrameType, StreamConfig, VideoCodec};
    use std::io::Write;
    use std::time::{Duration, Instant};

    env_logger::init();
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone());
    let title = arg("--title").expect("--title <part of the window's title>");
    let codec = match arg("--codec").as_deref() {
        Some("h265") => VideoCodec::H265,
        _ => VideoCodec::H264,
    };
    let output = arg("--output").expect("--output <file>");
    let (sw, sh) = arg("--shrink")
        .and_then(|s| s.split_once('x').map(|(w, h)| (w.parse().unwrap(), h.parse().unwrap())))
        .unwrap_or((800u32, 600u32));
    let seconds: u64 = arg("--seconds").and_then(|s| s.parse().ok()).unwrap_or(14);

    let win = windows::windows().into_iter().find(|w| w.title.contains(&title)).expect("no such window");
    let handle = win.handle;
    println!("window {handle}: {:?} state {:#x}", win.geometry, win.state);
    // Maximised first (as Firefox starts here).
    windows::set_state(handle, state::MAXIMIZED, true);
    tokio::time::sleep(Duration::from_millis(800)).await;

    let config = StreamConfig { width: 3840, height: 2160, fps: 60, codec, bitrate_kbps: 15_000, ..Default::default() };
    let (pipeline, mut events, commands) = MediaPipeline::new(config);
    let display = format!("window:{handle}");
    tokio::spawn(async move {
        if let Err(e) = pipeline.run(&display).await {
            eprintln!("pipeline: {e}");
        }
    });

    let started = Instant::now();
    let mut file = std::fs::File::create(&output).unwrap();
    let mut shrunk = false;
    let mut maximised = false;
    let mut last_key_ask = Instant::now();
    let mut frames = 0u32;
    loop {
        let t = started.elapsed();
        if t > Duration::from_secs(seconds) {
            let _ = commands.send(PipelineCommand::Stop).await;
            break;
        }
        if !shrunk && t > Duration::from_secs(3) {
            shrunk = true;
            windows::set_state(handle, state::MAXIMIZED, false);
            windows::resize(handle, sw, sh);
            println!("{:>6} ms: made {sw}x{sh}", t.as_millis());
        }
        if !maximised && t > Duration::from_secs(7) {
            maximised = true;
            windows::set_state(handle, state::MAXIMIZED, true);
            println!("{:>6} ms: maximised", t.as_millis());
        }
        if maximised && last_key_ask.elapsed() > Duration::from_secs(3) {
            last_key_ask = Instant::now();
            let _ = commands.send(PipelineCommand::RequestKeyframe).await;
            println!("{:>6} ms: key frame asked", t.as_millis());
        }
        match tokio::time::timeout(Duration::from_millis(100), events.recv()).await {
            Ok(Some(MediaEvent::VideoFrame(f))) => {
                frames += 1;
                if f.frame_type == FrameType::Key {
                    println!("{:>6} ms: key frame #{frames}, {} bytes", t.as_millis(), f.data.len());
                }
                file.write_all(&f.data).unwrap();
            }
            Ok(Some(MediaEvent::EncoderStarted { encoder, size, .. })) => {
                println!("{:>6} ms: encoder {} size {size:?}", t.as_millis(), encoder.name);
            }
            Ok(Some(MediaEvent::Stopped)) | Ok(None) => break,
            _ => {}
        }
    }
    println!("{frames} frames written to {output}");
}

#[cfg(not(target_os = "linux"))]
fn main() {}
