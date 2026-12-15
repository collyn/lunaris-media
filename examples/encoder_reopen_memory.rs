//! Does reopening encoders keep memory? Opens an encoder, encodes a few
//! frames, closes it, many times over, at a size that changes each time (a
//! window being resized), and also runs the start-up codec probe (a hardware
//! AV1 encoder that may not open). Prints the resident size as it goes, before
//! and after glibc gives free memory back: a size that keeps growing after a
//! trim is a leak, one that only grows before it is the allocator keeping
//! freed memory.
//!
//! `cargo run --release --example encoder_reopen_memory -- [rounds] [codec]`
//! (codec: h264, h265 or av1; default 300 rounds of h265).

#[cfg(target_os = "linux")]
fn main() {
    use lunaris_media::capture::gpu_buffer::GpuBuffer;
    use lunaris_media::encode::{create_encoder, probe_hardware_encoder, EncoderConfig};
    use lunaris_media::{PixelFormat, VideoCodec};

    let mut args = std::env::args().skip(1);
    let rounds: u32 = args.next().and_then(|a| a.parse().ok()).unwrap_or(300);
    let codec = match args.next().as_deref() {
        Some("h264") => VideoCodec::H264,
        Some("av1") => VideoCodec::AV1,
        _ => VideoCodec::H265,
    };
    let rss_mb = || {
        std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map(|pages| pages * 4096 / (1024 * 1024))
            .unwrap_or(0)
    };
    let trimmed_mb = || {
        // SAFETY: only gives free heap pages back.
        unsafe { libc::malloc_trim(0) };
        rss_mb()
    };
    println!("start: {} MB", rss_mb());
    for round in 0..rounds {
        // Sizes a dragged window goes through: even, 640x400 .. 1920x1080.
        let width = 640 + (round * 37 % 1280) / 2 * 2;
        let height = 400 + (round * 23 % 680) / 2 * 2;
        let _ = probe_hardware_encoder(VideoCodec::AV1, width, height, 60);
        let mut encoder = create_encoder().expect("encoder");
        let config = EncoderConfig {
            codec,
            width,
            height,
            fps: 60,
            bitrate_kbps: 8_000,
            hardware_only: true,
            ..EncoderConfig::default()
        };
        let opened = encoder.initialize(&config);
        if let Err(e) = &opened {
            if round == 0 {
                eprintln!("{width}x{height} did not open: {e}");
            }
        } else {
            let frame = GpuBuffer::CpuBuffer {
                data: vec![(round % 255) as u8; (width * height * 4) as usize],
                stride: width * 4,
                format: PixelFormat::BGRA,
                width,
                height,
            };
            for i in 0..10u64 {
                let _ = encoder.encode(&frame, i * 16_666);
            }
        }
        drop(encoder);
        if round % 50 == 49 || round + 1 == rounds {
            let before = rss_mb();
            let opened = if opened.is_ok() { "opened" } else { "failed" };
            println!(
                "round {:4} ({opened}): {} MB, after trim {} MB",
                round + 1,
                before,
                trimmed_mb()
            );
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {}
