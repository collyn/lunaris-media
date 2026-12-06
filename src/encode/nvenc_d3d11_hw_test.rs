//! The native Windows NVENC encoder against a real NVIDIA driver, on D3D11.
//!
//! `nvenc_hw_test.rs` sends the configuration to the Linux driver; this test
//! runs [`WindowsNvencEncoder`] itself: the DirectX session, the ring of
//! registered NV12 textures, the video processor that fills them from BGRA,
//! and the reconfiguration of bitrate and frame rate.
//!
//! It needs no monitor on the NVIDIA card and no desktop session: the frames
//! are BGRA textures the test draws itself, on a D3D11 device made on the
//! NVIDIA adapter (the textures have the bind flags of a duplicated desktop).
//!
//! Run on a Windows machine with an NVIDIA GPU:
//!
//! ```text
//! cargo test --lib nvenc_d3d11_hw -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `LUNARIS_NVENC_TEST_OUT` is where the bitstreams are written (default: the
//! system's temporary directory). The test does not decode them; decode them
//! with `ffmpeg -i <file> -f null -` where FFmpeg is at hand.

use std::ffi::c_void;
use std::path::PathBuf;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

use super::windows_nvenc::WindowsNvencEncoder;
use super::{EncoderConfig, VideoEncoder};
use crate::capture::gpu_buffer::GpuBuffer;
use crate::types::*;

const NVIDIA_VENDOR_ID: u32 = 0x10DE;

/// A D3D11 device on the first NVIDIA adapter, made the way the capture
/// makes its device (BGRA support, no other flag).
fn nvidia_device() -> (ID3D11Device, ID3D11DeviceContext, String) {
    // SAFETY: plain DXGI/D3D11 calls; every out pointer lives across its call.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().expect("CreateDXGIFactory1");
        let mut index = 0;
        loop {
            let adapter = factory
                .EnumAdapters1(index)
                .expect("no NVIDIA adapter among the DXGI adapters");
            index += 1;
            let desc = adapter.GetDesc1().expect("GetDesc1");
            if desc.VendorId != NVIDIA_VENDOR_ID {
                continue;
            }
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_string();
            let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .expect("D3D11CreateDevice on the NVIDIA adapter");
            return (device.unwrap(), context.unwrap(), name);
        }
    }
}

/// A BGRA texture like a duplicated desktop frame.
fn bgra_texture(device: &ID3D11Device, width: u32, height: u32) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: `desc` and the out pointer live across the call.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .expect("CreateTexture2D(BGRA)");
    }
    texture.unwrap()
}

/// A picture that costs bits and changes every frame: a colour gradient, a
/// field of blocks that changes with the frame, and a bar that moves.
struct TestPicture {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl TestPicture {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; width * height * 4],
        }
    }

    fn draw(&mut self, frame: u64) {
        let (w, h) = (self.width, self.height);
        let bar = (frame as usize * 12) % w;
        for y in 0..h {
            let row = &mut self.pixels[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let block = ((x / 16) as u64)
                    .wrapping_mul(0x9E37_79B9)
                    .wrapping_add(((y / 16) as u64).wrapping_mul(0x85EB_CA6B))
                    .wrapping_add(frame.wrapping_mul(0xC2B2_AE35));
                let noise = ((block >> 7) & 0x3f) as u8;
                let in_bar = x >= bar && x < bar + 48;
                let px = &mut row[x * 4..x * 4 + 4];
                px[0] = if in_bar {
                    255
                } else {
                    (x * 255 / w) as u8 / 2 + noise
                };
                px[1] = if in_bar {
                    255
                } else {
                    (y * 255 / h) as u8 / 2 + noise
                };
                px[2] = if in_bar { 255 } else { 64 + noise };
                px[3] = 255;
            }
        }
    }

    fn upload(&self, context: &ID3D11DeviceContext, texture: &ID3D11Texture2D) {
        // SAFETY: `pixels` holds height rows of width*4 bytes, the size of
        // subresource 0 of a BGRA texture of this size.
        unsafe {
            context.UpdateSubresource(
                texture,
                0,
                None,
                self.pixels.as_ptr() as *const c_void,
                (self.width * 4) as u32,
                0,
            );
        }
    }
}

/// Waits until the GPU has done everything queued so far, so that the time
/// of the next call is that call's alone (here: not the upload of the test
/// picture, which a captured frame does not have).
fn wait_for_gpu(device: &ID3D11Device, context: &ID3D11DeviceContext) {
    let desc = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_EVENT,
        MiscFlags: 0,
    };
    let mut query = None;
    // SAFETY: `desc`, the out pointer and `done` live across their calls;
    // an event query's data is one BOOL.
    unsafe {
        device
            .CreateQuery(&desc, Some(&mut query))
            .expect("CreateQuery(event)");
        let query = query.unwrap();
        context.End(&query);
        context.Flush();
        let mut done = 0i32;
        while done == 0 {
            let _ = context.GetData(
                &query,
                Some(&mut done as *mut i32 as *mut c_void),
                std::mem::size_of::<i32>() as u32,
                0,
            );
            if done == 0 {
                std::thread::yield_now();
            }
        }
    }
}

/// The NAL unit types of an Annex B access unit.
fn nal_types(data: &[u8], codec: VideoCodec) -> Vec<u8> {
    let mut types = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let byte = data[i + 3];
            types.push(match codec {
                VideoCodec::H265 => (byte >> 1) & 0x3f,
                _ => byte & 0x1f,
            });
            i += 3;
        } else {
            i += 1;
        }
    }
    types
}

fn has_idr(data: &[u8], codec: VideoCodec) -> bool {
    nal_types(data, codec).iter().any(|t| match codec {
        VideoCodec::H265 => (16..=21).contains(t),
        _ => *t == 5,
    })
}

fn has_parameter_sets(data: &[u8], codec: VideoCodec) -> bool {
    let types = nal_types(data, codec);
    match codec {
        VideoCodec::H265 => [32u8, 33, 34].iter().all(|t| types.contains(t)),
        _ => [7u8, 8].iter().all(|t| types.contains(t)),
    }
}

fn output_path(name: &str) -> PathBuf {
    let dir = std::env::var_os("LUNARIS_NVENC_TEST_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&dir).ok();
    dir.join(name)
}

struct Phase {
    label: &'static str,
    frames: u64,
    fps: u32,
    bitrate_kbps: u32,
    bytes: u64,
    largest: usize,
}

impl Phase {
    fn report(&self) {
        let seconds = self.frames as f64 / self.fps as f64;
        let kbps = self.bytes as f64 * 8.0 / 1000.0 / seconds;
        let frame_budget = self.bitrate_kbps as f64 * 1000.0 / 8.0 / self.fps as f64;
        println!(
            "  {:<22} {} frames at {} fps: {:.0} kbps of {} asked ({:+.1}%), largest frame {:.2}x of a frame's share",
            self.label,
            self.frames,
            self.fps,
            kbps,
            self.bitrate_kbps,
            (kbps / self.bitrate_kbps as f64 - 1.0) * 100.0,
            self.largest as f64 / frame_budget,
        );
    }
}

fn run(codec: VideoCodec, width: u32, height: u32, fps: u32, bitrate_kbps: u32) {
    let (device, context, adapter) = nvidia_device();
    println!("{codec:?} {width}x{height}@{fps} {bitrate_kbps} kbps on {adapter}");

    let config = EncoderConfig {
        codec,
        width,
        height,
        fps,
        bitrate_kbps,
        d3d11_device: Some(device.as_raw() as usize),
        d3d11_context: Some(context.as_raw() as usize),
        ..EncoderConfig::default()
    };
    let mut encoder = WindowsNvencEncoder::new().expect("nvEncodeAPI64.dll");
    encoder.initialize(&config).expect("initialize");

    let source = bgra_texture(&device, width, height);
    let mut picture = TestPicture::new(width as usize, height as usize);
    let mut stream = Vec::new();
    let mut encode_ms = Vec::new();

    // Three phases of two seconds each: as configured, half the bitrate,
    // half the frame rate. One keyframe is asked for in the first.
    const FORCED_IDR_AT: u64 = 60;
    let half_fps = (fps / 2).max(1);
    let plan = [
        ("as configured", fps, bitrate_kbps),
        ("half the bitrate", fps, bitrate_kbps / 2),
        ("half the frame rate", half_fps, bitrate_kbps / 2),
    ];
    let mut phases = Vec::new();
    let mut frame = 0u64;
    let mut pts_us = 0u64;
    for (phase_index, (label, phase_fps, phase_kbps)) in plan.into_iter().enumerate() {
        match phase_index {
            1 => encoder.set_bitrate(phase_kbps).expect("set_bitrate"),
            2 => encoder.set_fps(phase_fps).expect("set_fps"),
            _ => {}
        }
        let mut phase = Phase {
            label,
            frames: phase_fps as u64 * 2,
            fps: phase_fps,
            bitrate_kbps: phase_kbps,
            bytes: 0,
            largest: 0,
        };
        for _ in 0..phase.frames {
            if frame == FORCED_IDR_AT {
                encoder.request_keyframe();
            }
            picture.draw(frame);
            picture.upload(&context, &source);
            wait_for_gpu(&device, &context);
            let buffer = GpuBuffer::D3D11Texture {
                texture: source.as_raw(),
                array_index: 0,
            };
            let started = Instant::now();
            let packets = encoder.encode(&buffer, pts_us).expect("encode");
            encode_ms.push(started.elapsed().as_secs_f64() * 1000.0);

            assert_eq!(packets.len(), 1, "frame {frame}: one packet per frame");
            let packet = &packets[0];
            assert_eq!(
                packet.pts, pts_us,
                "frame {frame}: the packet is this frame's"
            );
            let expect_idr = frame == 0 || frame == FORCED_IDR_AT;
            assert_eq!(
                has_idr(&packet.data, codec),
                expect_idr,
                "frame {frame}: keyframes only at the start and on request (NAL types {:?})",
                nal_types(&packet.data, codec)
            );
            assert_eq!(
                packet.frame_type == FrameType::Key,
                expect_idr,
                "frame {frame}: frame_type matches the bitstream"
            );
            if expect_idr {
                assert!(
                    has_parameter_sets(&packet.data, codec),
                    "frame {frame}: a keyframe carries its parameter sets (NAL types {:?})",
                    nal_types(&packet.data, codec)
                );
            }
            // The keyframes are not held to a frame's share of the rate.
            if !expect_idr {
                phase.largest = phase.largest.max(packet.data.len());
            }
            phase.bytes += packet.data.len() as u64;
            stream.extend_from_slice(&packet.data);
            frame += 1;
            pts_us += 1_000_000 / phase_fps as u64;
        }
        phases.push(phase);
    }
    encoder.shutdown();

    encode_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "  encode() per frame, with the BGRA to NV12 conversion: median {:.2} ms, p99 {:.2} ms, max {:.2} ms",
        encode_ms[encode_ms.len() / 2],
        encode_ms[encode_ms.len() * 99 / 100],
        encode_ms[encode_ms.len() - 1],
    );
    for phase in &phases {
        phase.report();
    }

    let extension = match codec {
        VideoCodec::H265 => "h265",
        _ => "h264",
    };
    let path = output_path(&format!("nvenc-d3d11-{width}x{height}.{extension}"));
    std::fs::write(&path, &stream).expect("write the bitstream");
    println!("  {} bytes in {}", stream.len(), path.display());

    for phase in &phases {
        let seconds = phase.frames as f64 / phase.fps as f64;
        let kbps = phase.bytes as f64 * 8.0 / 1000.0 / seconds;
        assert!(
            kbps < phase.bitrate_kbps as f64 * 1.25,
            "{}: {kbps:.0} kbps is over the {} asked for",
            phase.label,
            phase.bitrate_kbps
        );
    }
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_h264_1080p60() {
    run(VideoCodec::H264, 1920, 1080, 60, 15_000);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_h264_720p30() {
    run(VideoCodec::H264, 1280, 720, 30, 4_000);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_hevc_1080p60() {
    run(VideoCodec::H265, 1920, 1080, 60, 15_000);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_hevc_1440p60() {
    run(VideoCodec::H265, 2560, 1440, 60, 20_000);
}

/// AV1 needs an RTX 40 card. On an older one initialize() must fail with an
/// error, not crash, and leave the encoder usable for another codec.
#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_av1_works_or_is_refused_cleanly() {
    let (device, context, adapter) = nvidia_device();
    let config = EncoderConfig {
        codec: VideoCodec::AV1,
        d3d11_device: Some(device.as_raw() as usize),
        d3d11_context: Some(context.as_raw() as usize),
        ..EncoderConfig::default()
    };
    let mut encoder = WindowsNvencEncoder::new().expect("nvEncodeAPI64.dll");
    match encoder.initialize(&config) {
        Ok(()) => println!("AV1 on {adapter}: session opened"),
        Err(err) => {
            println!("AV1 on {adapter}: refused: {err}");
            let h264 = EncoderConfig {
                codec: VideoCodec::H264,
                ..config.clone()
            };
            encoder
                .initialize(&h264)
                .expect("H.264 after a refused AV1 session");
        }
    }
    encoder.shutdown();
}

/// Sessions opened and closed in a row: nothing may be left behind that
/// counts against the driver's session limit.
#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_sessions_are_released() {
    let (device, context, _) = nvidia_device();
    let config = EncoderConfig {
        codec: VideoCodec::H264,
        width: 1280,
        height: 720,
        d3d11_device: Some(device.as_raw() as usize),
        d3d11_context: Some(context.as_raw() as usize),
        ..EncoderConfig::default()
    };
    let source = bgra_texture(&device, 1280, 720);
    for round in 0..24 {
        let mut encoder = WindowsNvencEncoder::new().expect("nvEncodeAPI64.dll");
        encoder
            .initialize(&config)
            .unwrap_or_else(|err| panic!("session {round}: {err}"));
        let buffer = GpuBuffer::D3D11Texture {
            texture: source.as_raw(),
            array_index: 0,
        };
        let packets = encoder.encode(&buffer, 0).expect("encode");
        assert_eq!(packets.len(), 1);
        // Dropped without shutdown(): Drop must do it.
    }
}

/// A picture that only 4:4:4 keeps: columns one pixel wide, red and blue in
/// turn, on the left; plain red, green, blue, white and grey bars on the
/// right (to check the colours after decoding).
fn chroma_picture(width: usize, height: usize) -> TestPicture {
    let mut picture = TestPicture::new(width, height);
    const BARS: [[u8; 3]; 5] = [
        [0, 0, 255],
        [0, 255, 0],
        [255, 0, 0],
        [255, 255, 255],
        [128, 128, 128],
    ];
    for y in 0..height {
        for x in 0..width {
            let bgr = if x < width / 2 {
                if x % 2 == 0 {
                    [0, 0, 255]
                } else {
                    [255, 0, 0]
                }
            } else {
                BARS[(x - width / 2) * BARS.len() / (width - width / 2)]
            };
            let px = &mut picture.pixels[(y * width + x) * 4..][..4];
            px[..3].copy_from_slice(&bgr);
            px[3] = 255;
        }
    }
    picture
}

/// 4:4:4 (or 4:2:0 for comparison) of the chroma picture, written to
/// `nvenc-d3d11-<chroma>.<codec>`. Decode it where FFmpeg is at hand: the
/// 4:4:4 one must be `yuv444p` and keep the red and blue columns apart.
fn run_chroma(codec: VideoCodec, yuv444: bool) {
    run_chroma_in(codec, yuv444, EncoderConfig::default().colorspace, "");
}

/// [`run_chroma`] in a colourspace; `tag` goes into the file's name.
fn run_chroma_in(
    codec: VideoCodec,
    yuv444: bool,
    colorspace: crate::colorspace::StreamColorspace,
    tag: &str,
) {
    let (width, height, fps) = (1280u32, 720u32, 30u32);
    let (device, context, adapter) = nvidia_device();
    let config = EncoderConfig {
        codec,
        width,
        height,
        fps,
        bitrate_kbps: 30_000,
        yuv444,
        colorspace,
        d3d11_device: Some(device.as_raw() as usize),
        d3d11_context: Some(context.as_raw() as usize),
        ..EncoderConfig::default()
    };
    let mut encoder = WindowsNvencEncoder::new().expect("nvEncodeAPI64.dll");
    encoder.initialize(&config).expect("initialize");
    println!(
        "{codec:?} asked {} on {adapter}: encoding {} from {} pictures",
        if yuv444 { "4:4:4" } else { "4:2:0" },
        if encoder.yuv444() { "4:4:4" } else { "4:2:0" },
        encoder.input_name(),
    );
    assert_eq!(
        encoder.yuv444(),
        yuv444,
        "this GPU has 4:4:4 for H.264 and HEVC (GTX 1000 series and later)"
    );

    let source = bgra_texture(&device, width, height);
    chroma_picture(width as usize, height as usize).upload(&context, &source);
    let mut stream = Vec::new();
    let mut encode_ms = Vec::new();
    for frame in 0..60u64 {
        let buffer = GpuBuffer::D3D11Texture {
            texture: source.as_raw(),
            array_index: 0,
        };
        let started = Instant::now();
        let packets = encoder
            .encode(&buffer, frame * 1_000_000 / fps as u64)
            .expect("encode");
        encode_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(packets.len(), 1, "frame {frame}: one packet per frame");
        assert_eq!(has_idr(&packets[0].data, codec), frame == 0);
        stream.extend_from_slice(&packets[0].data);
    }
    // The rate still follows a change.
    encoder.set_bitrate(10_000).expect("set_bitrate");
    encoder.shutdown();
    encode_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("  encode() median {:.2} ms", encode_ms[encode_ms.len() / 2]);

    let extension = match codec {
        VideoCodec::H265 => "h265",
        _ => "h264",
    };
    let chroma = if yuv444 { "444" } else { "420" };
    let path = output_path(&format!("nvenc-d3d11-{chroma}{tag}.{extension}"));
    std::fs::write(&path, &stream).expect("write the bitstream");
    println!("  {} bytes in {}", stream.len(), path.display());
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_chroma_h264_444() {
    run_chroma(VideoCodec::H264, true);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_chroma_hevc_444() {
    run_chroma(VideoCodec::H265, true);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_chroma_h264_420() {
    run_chroma(VideoCodec::H264, false);
}

/// The encoder converts the BGRA pictures of a 4:4:4 stream itself: it must
/// convert to the colourspace the stream says it has.
#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_d3d11_hw_chroma_h264_444_rec601_full() {
    use crate::colorspace::{Colorspace, StreamColorspace};
    run_chroma_in(
        VideoCodec::H264,
        true,
        StreamColorspace {
            colorspace: Colorspace::Rec601,
            full_range: true,
            bit_depth: 8,
        },
        "-601full",
    );
}
