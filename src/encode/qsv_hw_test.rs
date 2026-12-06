//! The native Quick Sync configuration against a real Intel driver.
//!
//! `windows_qsv.rs` cannot run on the Linux development box (it needs
//! D3D11), but everything it sends to the encoder is built by the pure
//! functions of [`super::qsv_config`] from the structs of
//! [`super::qsv_sys`]. This test sends the same structs to the Linux
//! runtime, in the same order of calls: a session on a VA display instead of
//! a D3D11 device, and NV12 frames in system memory instead of textures (the
//! one field changed is `IOPattern`). The struct layouts are the same on
//! both systems (64-bit, asserted in `qsv_sys`).
//!
//! What it shows: the runtime accepts the structs and the configuration and
//! what it changes in them, one frame comes out for every frame that goes in,
//! keyframes appear only where they are forced, there are no B-frames, the
//! rate control follows the bitrate (also after `MFXVideoENCODE_Reset`), and
//! the stream decodes.
//!
//! What it cannot show: D3D11 surfaces and the frame allocator, the session
//! filters for the D3D11 adapter, and anything the Windows driver does
//! differently.
//!
//! Run on a machine with an Intel GPU and a VPL or Media SDK runtime:
//!
//! ```text
//! cargo test --lib qsv_hw -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `LUNARIS_QSV_TEST_DEVICE` is the DRM render node (default
//! `/dev/dri/renderD128`); `LUNARIS_QSV_TEST_OUT` is where the bitstreams are
//! written (default: the system's temporary directory). A runtime that is
//! not installed system-wide is found through `ONEVPL_SEARCH_PATH`. `ffmpeg`
//! and `ffprobe` must be on PATH (or `LUNARIS_QSV_TEST_DECODE=off`: see `decode`).

use std::ffi::{c_int, c_void};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Command;
use std::ptr;
use std::time::{Duration, Instant};

use super::qsv_config::{self as qsv, EncodeParams};
use super::qsv_sys::*;
use super::{EncoderConfig, KEYFRAME_INTERVAL_ON_DEMAND};
use crate::types::VideoCodec;

// What Linux uses in place of the D3D11 values (`mfxstructures.h`,
// `mfxcommon.h`).
const MFX_HANDLE_VA_DISPLAY: i32 = 4;
const MFX_IOPATTERN_IN_SYSTEM_MEMORY: u16 = 0x02;
const MFX_ACCEL_MODE_VIA_VAAPI: u32 = 0x0400;
const MFX_FRAMETYPE_P: u16 = 0x0002;
const MFX_FRAMETYPE_B: u16 = 0x0004;
const MFX_RATECONTROL_CQP: u16 = 3;

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const FPS: u32 = 60;
const SURFACES: usize = 4;

type VaGetDisplayDrm = unsafe extern "C" fn(c_int) -> *mut c_void;
type VaInitialize = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
type VaTerminate = unsafe extern "C" fn(*mut c_void) -> c_int;

/// The exports of the dispatcher that `windows_qsv.rs` uses.
struct Vpl {
    load: MfxLoadFn,
    unload: MfxUnloadFn,
    create_config: MfxCreateConfigFn,
    set_config_filter_property: MfxSetConfigFilterPropertyFn,
    create_session: MfxCreateSessionFn,
    close: MfxCloseFn,
    query_version: MfxQueryVersionFn,
    set_handle: MfxVideoCoreSetHandleFn,
    sync_operation: MfxVideoCoreSyncOperationFn,
    encode_query: MfxVideoEncodeQueryFn,
    encode_init: MfxVideoEncodeParamFn,
    encode_reset: MfxVideoEncodeParamFn,
    encode_close: MfxVideoEncodeCloseFn,
    encode_get_video_param: MfxVideoEncodeParamFn,
    encode_frame_async: MfxVideoEncodeEncodeFrameAsyncFn,
    _library: libloading::Library,
}

impl Vpl {
    fn open() -> Self {
        // SAFETY: loading the system's VPL dispatcher; each symbol is read
        // with the function pointer type of its C prototype (`qsv_sys`).
        unsafe {
            let library = libloading::Library::new("libvpl.so.2").expect("libvpl.so.2");
            macro_rules! sym {
                ($name:literal) => {
                    *library.get(concat!($name, "\0").as_bytes()).expect($name)
                };
            }
            Self {
                load: sym!("MFXLoad"),
                unload: sym!("MFXUnload"),
                create_config: sym!("MFXCreateConfig"),
                set_config_filter_property: sym!("MFXSetConfigFilterProperty"),
                create_session: sym!("MFXCreateSession"),
                close: sym!("MFXClose"),
                query_version: sym!("MFXQueryVersion"),
                set_handle: sym!("MFXVideoCORE_SetHandle"),
                sync_operation: sym!("MFXVideoCORE_SyncOperation"),
                encode_query: sym!("MFXVideoENCODE_Query"),
                encode_init: sym!("MFXVideoENCODE_Init"),
                encode_reset: sym!("MFXVideoENCODE_Reset"),
                encode_close: sym!("MFXVideoENCODE_Close"),
                encode_get_video_param: sym!("MFXVideoENCODE_GetVideoParam"),
                encode_frame_async: sym!("MFXVideoENCODE_EncodeFrameAsync"),
                _library: library,
            }
        }
    }
}

/// A VA display on a DRM render node.
struct VaDisplay {
    display: *mut c_void,
    terminate: VaTerminate,
    _file: std::fs::File,
    _va: libloading::Library,
    _va_drm: libloading::Library,
}

impl VaDisplay {
    fn open() -> Self {
        let path = std::env::var("LUNARIS_QSV_TEST_DEVICE")
            .unwrap_or_else(|_| "/dev/dri/renderD128".into());
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap_or_else(|e| panic!("open {path}: {e}"));
        // SAFETY: the libva entry points are called with their C
        // prototypes; `file` outlives the display.
        unsafe {
            let va = libloading::Library::new("libva.so.2").expect("libva.so.2");
            let va_drm = libloading::Library::new("libva-drm.so.2").expect("libva-drm.so.2");
            let get_display: VaGetDisplayDrm = *va_drm.get(b"vaGetDisplayDRM\0").unwrap();
            let initialize: VaInitialize = *va.get(b"vaInitialize\0").unwrap();
            let terminate: VaTerminate = *va.get(b"vaTerminate\0").unwrap();
            let display = get_display(file.as_raw_fd());
            assert!(!display.is_null(), "vaGetDisplayDRM({path})");
            let (mut major, mut minor) = (0, 0);
            let status = initialize(display, &mut major, &mut minor);
            assert_eq!(status, 0, "vaInitialize({path})");
            println!("VA-API {major}.{minor} on {path}");
            Self {
                display,
                terminate,
                _file: file,
                _va: va,
                _va_drm: va_drm,
            }
        }
    }
}

impl Drop for VaDisplay {
    fn drop(&mut self) {
        // SAFETY: the display was initialised and is not used afterwards.
        unsafe { (self.terminate)(self.display) };
    }
}

/// How the test opens the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateControl {
    /// As `windows_qsv.rs` does: the attempts of `qsv_config`, unchanged.
    AsConfigured,
    /// For a driver without any rate control (see [`open_h264`]): the
    /// same parameters with `RateControlMethod` replaced by constant QP.
    ConstantQp,
}

/// An NV12 frame in system memory with the surface that describes it.
struct Surface {
    surface: Box<MfxFrameSurface1>,
    pixels: Vec<u8>,
}

/// One encoded frame.
#[derive(Debug, Clone)]
struct Frame {
    data: Vec<u8>,
    frame_type: u16,
    time_stamp: u64,
    decode_time_stamp: i64,
}

impl Frame {
    fn is_idr(&self) -> bool {
        self.frame_type & MFX_FRAMETYPE_IDR != 0
    }
}

struct Encoder {
    vpl: Vpl,
    loader: MfxLoader,
    session: MfxSession,
    params: Box<EncodeParams>,
    surfaces: Vec<Surface>,
    bitstream: Vec<u8>,
    frame_index: u64,
    fps: u32,
    _display: VaDisplay,
}

impl Encoder {
    /// Session, `Query`, `Init`: the sequence of `windows_qsv.rs`.
    fn open(config: &EncoderConfig, rate_control: RateControl) -> Result<Self, String> {
        let vpl = Vpl::open();
        let display = VaDisplay::open();

        // SAFETY: the calls follow the API's contract; every pointer is to a
        // live local or a boxed value that outlives its use.
        unsafe {
            let loader = (vpl.load)();
            assert!(!loader.is_null(), "MFXLoad");
            let filter = |name: &str, value: u32| {
                let cname = std::ffi::CString::new(name).unwrap();
                let mut variant = MfxVariant::zeroed();
                variant.type_ = MFX_VARIANT_TYPE_U32;
                variant.data = MfxVariantData { u32_: value };
                let config = (vpl.create_config)(loader);
                assert!(!config.is_null(), "MFXCreateConfig");
                let status =
                    (vpl.set_config_filter_property)(config, cname.as_ptr() as *const u8, variant);
                assert_eq!(status, MFX_ERR_NONE, "MFXSetConfigFilterProperty({name})");
            };
            filter("mfxImplDescription.Impl", MFX_IMPL_TYPE_HARDWARE);
            filter("mfxImplDescription.VendorID", 0x8086);
            filter(
                "mfxImplDescription.AccelerationMode",
                MFX_ACCEL_MODE_VIA_VAAPI,
            );

            let mut session: MfxSession = ptr::null_mut();
            let mut last = MFX_ERR_NOT_FOUND;
            for index in 0..16 {
                last = (vpl.create_session)(loader, index, &mut session);
                if last == MFX_ERR_NONE || last == MFX_ERR_NOT_FOUND {
                    break;
                }
            }
            if last != MFX_ERR_NONE || session.is_null() {
                (vpl.unload)(loader);
                return Err(format!(
                    "no hardware implementation: MFXCreateSession {last}"
                ));
            }
            let mut version = MfxVersion::zeroed();
            assert_eq!((vpl.query_version)(session, &mut version), MFX_ERR_NONE);
            println!("session API {}.{}", version.major, version.minor);

            let status = (vpl.set_handle)(session, MFX_HANDLE_VA_DISPLAY, display.display);
            assert_eq!(status, MFX_ERR_NONE, "MFXVideoCORE_SetHandle");

            let mut opened = None;
            let mut error = String::new();
            for &attempt in qsv::attempts(config.codec) {
                let mut params = Box::new(EncodeParams::new(config, attempt)?);
                // The one difference to Windows: frames in system memory.
                params.video.io_pattern = MFX_IOPATTERN_IN_SYSTEM_MEMORY;
                if rate_control == RateControl::ConstantQp {
                    // The same structs with the rate control taken out: in
                    // CQP mode the three bitrate fields are the QP of I-,
                    // P- and B-frames (a union in `mfxInfoMFX`).
                    let mfx = &mut params.video.mfx;
                    mfx.rate_control_method = MFX_RATECONTROL_CQP;
                    mfx.initial_delay_in_kb = 26; // QPI
                    mfx.target_kbps = 28; // QPP
                    mfx.max_kbps = 0; // QPB
                    mfx.brc_param_multiplier = 0;
                }
                let asked = params.video;
                let asked_buffers = ext_buffer_bytes(&mut params);
                params.link();
                let video: *mut MfxVideoParam = &mut params.video;
                let query = (vpl.encode_query)(session, video, video);
                println!("{attempt:?}: MFXVideoENCODE_Query -> {query}");
                report_buffer_changes(&asked_buffers, &ext_buffer_bytes(&mut params));
                if query < MFX_ERR_NONE {
                    // `Query` zeroes what it does not support.
                    report_changes("the refused Query", &asked, &params.video);
                    error = format!("MFXVideoENCODE_Query {query}");
                    continue;
                }
                report_changes("Query", &asked, &params.video);
                let init = (vpl.encode_init)(session, video);
                println!("{attempt:?}: MFXVideoENCODE_Init -> {init}");
                if init < MFX_ERR_NONE {
                    error = format!("MFXVideoENCODE_Init {init}");
                    continue;
                }
                opened = Some((params, asked));
                break;
            }
            let Some((params, asked)) = opened else {
                (vpl.close)(session);
                (vpl.unload)(loader);
                return Err(error);
            };

            let info = params.video.mfx.frame_info;
            let surfaces = (0..SURFACES)
                .map(|_| {
                    let pitch = usize::from(info.width);
                    let mut pixels = vec![0u8; pitch * usize::from(info.height) * 3 / 2];
                    let mut surface = Box::new(MfxFrameSurface1::zeroed());
                    surface.info = info;
                    surface.data.pitch = info.width;
                    surface.data.y = pixels.as_mut_ptr();
                    surface.data.uv = pixels.as_mut_ptr().add(pitch * usize::from(info.height));
                    Surface { surface, pixels }
                })
                .collect();

            let mut encoder = Self {
                vpl,
                loader,
                session,
                params,
                surfaces,
                bitstream: Vec::new(),
                frame_index: 0,
                fps: config.fps,
                _display: display,
            };
            let actual = encoder.read_back();
            report_changes("Init (GetVideoParam)", &asked, &actual);
            Ok(encoder)
        }
    }

    /// `GetVideoParam`, and the bitstream buffer sized from it as in
    /// `windows_qsv.rs`.
    fn read_back(&mut self) -> MfxVideoParam {
        let mut actual = MfxVideoParam::zeroed();
        // SAFETY: live session with an open encoder; `actual` is a local.
        let status = unsafe { (self.vpl.encode_get_video_param)(self.session, &mut actual) };
        assert_eq!(status, MFX_ERR_NONE, "MFXVideoENCODE_GetVideoParam");
        let capacity = qsv::bitstream_capacity(&actual.mfx);
        if self.bitstream.len() < capacity {
            self.bitstream.resize(capacity, 0);
        }
        actual
    }

    /// One `EncodeFrameAsync` and its `SyncOperation`; `surface` null
    /// drains.
    fn run(&mut self, surface: *mut MfxFrameSurface1, keyframe: bool) -> Option<Frame> {
        let mut ctrl = MfxEncodeCtrl::zeroed();
        ctrl.frame_type = MFX_FRAMETYPE_I | MFX_FRAMETYPE_REF | MFX_FRAMETYPE_IDR;
        let ctrl_ptr: *mut MfxEncodeCtrl = if keyframe { &mut ctrl } else { ptr::null_mut() };
        let mut bs = MfxBitstream::zeroed();
        bs.data = self.bitstream.as_mut_ptr();
        bs.max_length = self.bitstream.len() as u32;
        let mut sync_point: MfxSyncPoint = ptr::null_mut();
        // SAFETY: live session with an open encoder; the structs are locals
        // that live until the operation is synchronised; `surface` is null
        // or a boxed surface that stays in place.
        unsafe {
            let status = loop {
                let status = (self.vpl.encode_frame_async)(
                    self.session,
                    ctrl_ptr,
                    surface,
                    &mut bs,
                    &mut sync_point,
                );
                if status != MFX_WRN_DEVICE_BUSY && status != MFX_WRN_IN_EXECUTION {
                    break status;
                }
                std::thread::sleep(Duration::from_micros(500));
            };
            if status == MFX_ERR_MORE_DATA {
                return None;
            }
            assert!(status >= MFX_ERR_NONE, "EncodeFrameAsync {status}");
            if sync_point.is_null() {
                return None;
            }
            let started = Instant::now();
            let status = loop {
                let status = (self.vpl.sync_operation)(self.session, sync_point, 1_000);
                if status != MFX_WRN_IN_EXECUTION || started.elapsed() > Duration::from_secs(60) {
                    break status;
                }
            };
            assert_eq!(status, MFX_ERR_NONE, "SyncOperation");
        }
        let start = bs.data_offset as usize;
        let end = start + bs.data_length as usize;
        Some(Frame {
            data: self.bitstream[start..end].to_vec(),
            frame_type: bs.frame_type,
            time_stamp: bs.time_stamp,
            decode_time_stamp: bs.decode_time_stamp,
        })
    }

    /// Draws the next frame of a moving pattern and encodes it.
    fn encode(&mut self, keyframe: bool) -> Option<Frame> {
        let index = self
            .surfaces
            .iter()
            // SAFETY: the library changes `Locked` from its own threads.
            .position(|s| unsafe { ptr::read_volatile(&s.surface.data.locked) } == 0)
            .expect("a free surface");
        let n = self.frame_index;
        let slot = &mut self.surfaces[index];
        let info = slot.surface.info;
        let (pitch, height) = (usize::from(info.width), usize::from(info.height));
        // A diagonal gradient that scrolls, with a bright bar crossing it:
        // every frame differs from the last and there is detail to code.
        for y in 0..height {
            let row = &mut slot.pixels[y * pitch..(y + 1) * pitch];
            for (x, pixel) in row.iter_mut().enumerate() {
                let bar = (x + pitch - (n as usize * 8) % pitch) % pitch < 48;
                *pixel = if bar {
                    235
                } else {
                    16 + ((x + y + n as usize * 3) % 200) as u8
                };
            }
        }
        for y in 0..height / 2 {
            let row = &mut slot.pixels[(height + y) * pitch..(height + y + 1) * pitch];
            for (x, pixel) in row.iter_mut().enumerate() {
                *pixel = 128u8.wrapping_add(((x / 2 + y + n as usize) % 64) as u8);
            }
        }
        let pts_us = n * 1_000_000 / u64::from(self.fps.max(1));
        slot.surface.data.time_stamp = qsv::timestamp_from_us(pts_us);
        self.frame_index += 1;
        let surface: *mut MfxFrameSurface1 = &mut *slot.surface;
        self.run(surface, keyframe)
    }

    /// Drain and `Reset`, as `apply_parameters` in `windows_qsv.rs`.
    fn apply_parameters(&mut self) -> MfxStatus {
        let mut drained = 0;
        while self.run(ptr::null_mut(), false).is_some() {
            drained += 1;
        }
        assert_eq!(drained, 0, "the encoder held frames back");
        self.params.link();
        // SAFETY: live session, no frame in flight, boxed parameters.
        let status = unsafe { (self.vpl.encode_reset)(self.session, &mut self.params.video) };
        println!("MFXVideoENCODE_Reset -> {status}");
        status
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the session and the loader are live and not used again.
        unsafe {
            (self.vpl.encode_close)(self.session);
            (self.vpl.close)(self.session);
            (self.vpl.unload)(self.loader);
        }
    }
}

/// The bytes of every linked extension buffer, by buffer id.
fn ext_buffer_bytes(params: &mut EncodeParams) -> Vec<(u32, Vec<u8>)> {
    params.link();
    (0..usize::from(params.video.num_ext_param))
        .map(|i| {
            // SAFETY: `link` filled the array with pointers to buffers
            // inside `params`, each `buffer_sz` bytes long.
            unsafe {
                let buffer = *params.video.ext_param.add(i);
                let bytes =
                    std::slice::from_raw_parts(buffer as *const u8, (*buffer).buffer_sz as usize);
                ((*buffer).buffer_id, bytes.to_vec())
            }
        })
        .collect()
}

/// Prints the 16-bit fields of the extension buffers the runtime changed,
/// by their offset in the struct (see the layout table in `qsv_sys`).
fn report_buffer_changes(asked: &[(u32, Vec<u8>)], actual: &[(u32, Vec<u8>)]) {
    for ((id, before), (_, after)) in asked.iter().zip(actual) {
        let name = String::from_utf8_lossy(&id.to_le_bytes()).to_string();
        for offset in (0..before.len().min(after.len())).step_by(2) {
            let old = u16::from_le_bytes([before[offset], before[offset + 1]]);
            let new = u16::from_le_bytes([after[offset], after[offset + 1]]);
            if old != new {
                println!("  ext buffer {name} offset {offset}: asked {old:#x} got {new:#x}");
            }
        }
    }
}

/// Prints the fields of interest and marks the ones the runtime changed.
fn report_changes(stage: &str, asked: &MfxVideoParam, actual: &MfxVideoParam) {
    let (a, b) = (&asked.mfx, &actual.mfx);
    let fields: [(&str, u32, u32); 17] = [
        (
            "AsyncDepth",
            asked.async_depth.into(),
            actual.async_depth.into(),
        ),
        ("LowPower", a.low_power.into(), b.low_power.into()),
        ("TargetUsage", a.target_usage.into(), b.target_usage.into()),
        (
            "CodecProfile",
            a.codec_profile.into(),
            b.codec_profile.into(),
        ),
        ("CodecLevel", a.codec_level.into(), b.codec_level.into()),
        ("GopPicSize", a.gop_pic_size.into(), b.gop_pic_size.into()),
        ("GopRefDist", a.gop_ref_dist.into(), b.gop_ref_dist.into()),
        ("GopOptFlag", a.gop_opt_flag.into(), b.gop_opt_flag.into()),
        ("IdrInterval", a.idr_interval.into(), b.idr_interval.into()),
        (
            "RateControlMethod",
            a.rate_control_method.into(),
            b.rate_control_method.into(),
        ),
        ("TargetKbps", a.target_kbps.into(), b.target_kbps.into()),
        ("MaxKbps", a.max_kbps.into(), b.max_kbps.into()),
        (
            "BufferSizeInKB",
            a.buffer_size_in_kb.into(),
            b.buffer_size_in_kb.into(),
        ),
        (
            "InitialDelayInKB",
            a.initial_delay_in_kb.into(),
            b.initial_delay_in_kb.into(),
        ),
        (
            "BRCParamMultiplier",
            a.brc_param_multiplier.into(),
            b.brc_param_multiplier.into(),
        ),
        ("NumSlice", a.num_slice.into(), b.num_slice.into()),
        (
            "NumRefFrame",
            a.num_ref_frame.into(),
            b.num_ref_frame.into(),
        ),
    ];
    println!("after {stage}:");
    for (name, asked, actual) in fields {
        let mark = if asked == actual { "" } else { "   <- changed" };
        println!("  {name:<20} asked {asked:>6}  got {actual:>6}{mark}");
    }
}

fn config(codec: VideoCodec, bitrate_kbps: u32) -> EncoderConfig {
    EncoderConfig {
        codec,
        width: WIDTH,
        height: HEIGHT,
        fps: FPS,
        bitrate_kbps,
        keyframe_interval: KEYFRAME_INTERVAL_ON_DEMAND,
        ..EncoderConfig::default()
    }
}

fn kbps(frames: &[Frame], fps: u32) -> u64 {
    let bytes: usize = frames.iter().map(|f| f.data.len()).sum();
    bytes as u64 * 8 * u64::from(fps) / frames.len() as u64 / 1000
}

fn out_path(name: &str) -> PathBuf {
    std::env::var_os("LUNARIS_QSV_TEST_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(name)
}

/// Decodes the stream with the system's ffmpeg; returns the frame count.
///
/// `LUNARIS_QSV_TEST_DECODE=off` skips this on a machine without ffmpeg (the
/// expected count is returned): the bitstream is kept, to be decoded
/// elsewhere.
fn decode(path: &std::path::Path, expected: u64) -> u64 {
    if std::env::var("LUNARIS_QSV_TEST_DECODE").as_deref() == Ok("off") {
        println!("NOT DECODED here: {}", path.display());
        return expected;
    }
    let decoded = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg");
    let errors = String::from_utf8_lossy(&decoded.stderr);
    assert!(
        decoded.status.success() && errors.trim().is_empty(),
        "ffmpeg could not decode {}: {errors}",
        path.display()
    );
    let probed = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=nb_read_frames,has_b_frames,profile,pix_fmt,color_space,color_range",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output()
        .expect("ffprobe");
    let text = String::from_utf8_lossy(&probed.stdout).to_string();
    println!("ffprobe {}:\n{text}", path.display());
    assert!(text.contains("has_b_frames=0"), "the stream has B-frames");
    text.lines()
        .find_map(|l| l.strip_prefix("nb_read_frames="))
        .and_then(|n| n.trim().parse().ok())
        .expect("nb_read_frames")
}

/// Encodes `count` frames, forcing an IDR at the given indices, and checks
/// what the low-delay configuration promises for each of them.
fn encode_run(encoder: &mut Encoder, count: usize, forced: &[usize]) -> Vec<Frame> {
    let mut frames = Vec::with_capacity(count);
    for i in 0..count {
        let frame = encoder
            .encode(forced.contains(&i))
            .unwrap_or_else(|| panic!("frame {i} went in and nothing came out"));
        assert!(!frame.data.is_empty());
        // The frame that came out is the one that went in.
        assert_eq!(
            frame.time_stamp,
            qsv::timestamp_from_us(
                (encoder.frame_index - 1) * 1_000_000 / u64::from(encoder.fps.max(1))
            ),
            "frame {i} came out with another frame's time"
        );
        assert_eq!(
            frame.frame_type & MFX_FRAMETYPE_B,
            0,
            "frame {i} is a B-frame"
        );
        assert_eq!(
            frame.decode_time_stamp, frame.time_stamp as i64,
            "frame {i} is reordered"
        );
        assert_eq!(
            frame.is_idr(),
            forced.contains(&i),
            "frame {i}: type {:#x}",
            frame.frame_type
        );
        if !frame.is_idr() {
            assert_ne!(frame.frame_type & MFX_FRAMETYPE_P, 0, "frame {i}");
        }
        frames.push(frame);
    }
    frames
}

/// Opens the encoder as configured, or, where the driver has no rate
/// control at all, in constant QP.
///
/// The second case is real: the fixed-function H.264 encoder does its rate
/// control in the HuC firmware, and on Linux i915 loads that only when asked
/// to (`i915.enable_guc`). Without it the VA driver offers `VA_RC_CQP`
/// alone and the runtime answers every bitrate mode with "unsupported".
/// Everything but the rate control can still be checked then.
fn open_h264(bitrate_kbps: u32) -> (Encoder, RateControl) {
    let config = config(VideoCodec::H264, bitrate_kbps);
    match Encoder::open(&config, RateControl::AsConfigured) {
        Ok(encoder) => (encoder, RateControl::AsConfigured),
        Err(err) => {
            println!(
                "the configured rate control was refused ({err}); \
                 RATE CONTROL IS NOT TESTED, continuing in constant QP"
            );
            let encoder =
                Encoder::open(&config, RateControl::ConstantQp).expect("H.264 in constant QP");
            (encoder, RateControl::ConstantQp)
        }
    }
}

#[test]
#[ignore = "needs an Intel GPU with a QSV runtime"]
fn qsv_hw_h264_low_delay_stream() {
    const BITRATE: u32 = 6_000;
    let (mut encoder, mode) = open_h264(BITRATE);
    let rate_controlled = mode == RateControl::AsConfigured;
    let mut stream = Vec::new();

    // Two seconds; an IDR at the start and one forced in the middle.
    let first = encode_run(&mut encoder, 120, &[0, 60]);
    let rate = kbps(&first, FPS);
    let largest_p = first
        .iter()
        .filter(|f| !f.is_idr())
        .map(|f| f.data.len())
        .max()
        .unwrap();
    println!(
        "{BITRATE} kbps asked: {rate} kbps, IDR {} and {} bytes, largest P {largest_p} bytes \
         (a frame's share is {} bytes)",
        first[0].data.len(),
        first[60].data.len(),
        BITRATE * 1000 / 8 / FPS
    );
    if rate_controlled {
        assert!(
            rate * 10 >= u64::from(BITRATE) * 5 && rate * 10 <= u64::from(BITRATE) * 13,
            "{rate} kbps for {BITRATE} kbps"
        );
    }
    stream.extend(first.iter().flat_map(|f| f.data.iter().copied()));

    // A new bitrate through Reset.
    const LOWER: u32 = 2_000;
    let mut expected = 120;
    if rate_controlled {
        encoder.params.set_bitrate(LOWER);
        assert!(
            encoder.apply_parameters() >= MFX_ERR_NONE,
            "Reset (bitrate)"
        );
        let actual = encoder.read_back();
        println!(
            "after the bitrate Reset: rc {} target {} max {} mult {} buffer {} delay {}",
            actual.mfx.rate_control_method,
            actual.mfx.target_kbps,
            actual.mfx.max_kbps,
            actual.mfx.brc_param_multiplier,
            actual.mfx.buffer_size_in_kb,
            actual.mfx.initial_delay_in_kb
        );
        // The target is what the rate follows (measured below). The maximum
        // is not compared: the oneVPL runtime of an Iris Xe keeps the one
        // given at Init.
        assert_eq!(
            u32::from(actual.mfx.target_kbps) * u32::from(actual.mfx.brc_param_multiplier.max(1)),
            LOWER - 1
        );
        // Whether the reset started a new sequence shows in the first frame.
        let after = encoder.encode(false).expect("a frame after Reset");
        println!(
            "first frame after the bitrate Reset: type {:#x} ({})",
            after.frame_type,
            if after.is_idr() {
                "IDR: the reset started a new sequence"
            } else {
                "no IDR: the sequence continued"
            }
        );
        stream.extend_from_slice(&after.data);
        let second = encode_run(&mut encoder, 120, &[]);
        let rate = kbps(&second[30..], FPS);
        println!("{LOWER} kbps asked after Reset: {rate} kbps");
        assert!(
            rate * 10 >= u64::from(LOWER) * 5 && rate * 10 <= u64::from(LOWER) * 13,
            "{rate} kbps for {LOWER} kbps"
        );
        stream.extend(second.iter().flat_map(|f| f.data.iter().copied()));
        expected += 1 + 120;
    }

    // A new frame rate through Reset.
    encoder.params.set_fps(30);
    assert!(encoder.apply_parameters() >= MFX_ERR_NONE, "Reset (fps)");
    let actual = encoder.read_back();
    assert_eq!(actual.mfx.frame_info.frame_rate_ext_n, 30);
    encoder.fps = 30;
    // Timestamps go on from where they were.
    encoder.frame_index = encoder.frame_index * 30 / u64::from(FPS) + 1;
    let after = encoder.encode(false).expect("a frame after Reset");
    println!(
        "first frame after the frame rate Reset: type {:#x} ({})",
        after.frame_type,
        if after.is_idr() { "IDR" } else { "no IDR" }
    );
    stream.extend_from_slice(&after.data);
    let third = encode_run(&mut encoder, 60, &[30]);
    println!("at 30 fps: {} kbps", kbps(&third, 30));
    stream.extend(third.iter().flat_map(|f| f.data.iter().copied()));
    expected += 1 + 60;

    let path = out_path("lunaris-qsv-hw-test.h264");
    std::fs::write(&path, &stream).unwrap();
    assert_eq!(decode(&path, expected), expected, "decoded frames");
    if !rate_controlled {
        println!("NOTE: this run was in constant QP; the rate control was not exercised");
    }
}

#[test]
#[ignore = "needs an Intel GPU with a QSV runtime"]
fn qsv_hw_hevc_low_delay_stream() {
    let config = config(VideoCodec::H265, 6_000);
    let mut encoder = match Encoder::open(&config, RateControl::AsConfigured) {
        Ok(encoder) => encoder,
        Err(err) => {
            // Not every GPU/driver build has an HEVC encoder.
            println!("HEVC: the runtime offers no encoder for this configuration: {err}");
            return;
        }
    };
    let frames = encode_run(&mut encoder, 120, &[0, 60]);
    println!("HEVC 6000 kbps asked: {} kbps", kbps(&frames, FPS));
    let stream: Vec<u8> = frames.iter().flat_map(|f| f.data.iter().copied()).collect();
    let path = out_path("lunaris-qsv-hw-test.hevc");
    std::fs::write(&path, &stream).unwrap();
    assert_eq!(decode(&path, 120), 120);
}
