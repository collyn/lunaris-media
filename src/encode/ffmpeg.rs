//! FFmpeg hardware-accelerated video encoder implementation.
//!
//! This module provides [`FfmpegEncoder`] which implements the [`VideoEncoder`]
//! trait using FFmpeg's hardware encoding APIs (VAAPI, NVENC, QSV) for
//! zero-copy GPU encoding.
//!
//! # Architecture
//!
//! ```text
//! GpuBuffer (DmaBuf/CpuBuffer)
//!   │
//!   ▼
//! AVFrame (DRM_PRIME or upload to HW surface)
//!   │
//!   ▼
//! avcodec_send_frame → avcodec_receive_packet
//!   │
//!   ▼
//! EncodedVideoFrame (Annex-B H.264 bitstream)
//! ```
//!
//! # Encoder Selection Priority (Linux)
//!
//! 1. `h264_nvenc` — NVIDIA GPU (via CUDA)
//! 2. `h264_vaapi` — Intel/AMD GPU (via VAAPI)
//! 3. `h264_qsv` — Intel Quick Sync Video
//! 4. `libx264` — Software fallback

#![allow(non_upper_case_globals)]

use std::ffi::CString;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

use ffmpeg_next::sys as ffi;

use crate::encode::sunshine_tables;

#[cfg(target_os = "windows")]
const SWS_FAST_BILINEAR: libc::c_int = ffi::SwsFlags::SWS_FAST_BILINEAR as libc::c_int;

#[cfg(target_os = "windows")]
use windows::core::Interface;
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_TEX2D_ARRAY_VPOV,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_VIDEO_FRAME_FORMAT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
};
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL;

#[cfg(not(target_os = "windows"))]
const SWS_FAST_BILINEAR: libc::c_int = 1; // SWS_FAST_BILINEAR = 1 in all FFmpeg versions

use crate::capture::gpu_buffer::GpuBuffer;
use crate::colorspace::{codec_colorspace, software_format, SoftwareFormat, StreamColorspace};
use crate::encode::{EncoderConfig, VideoEncoder};
use crate::error::MediaError;
use crate::types::*;

#[cfg(target_os = "linux")]
struct CudaCopier {
    cu_memcpy_dtod: unsafe extern "C" fn(u64, u64, usize) -> i32,
    cu_memcpy_dtoh: unsafe extern "C" fn(*mut libc::c_void, u64, usize) -> i32,
    cu_ctx_set_current: unsafe extern "C" fn(*mut libc::c_void) -> i32,
    cu_ctx_get_current: unsafe extern "C" fn(*mut *mut libc::c_void) -> i32,
    _lib: *mut libc::c_void,
}

#[cfg(target_os = "linux")]
unsafe impl Send for CudaCopier {}
#[cfg(target_os = "linux")]
unsafe impl Sync for CudaCopier {}
#[cfg(target_os = "windows")]
#[repr(C)]
struct AVD3D11VADeviceContext {
    device: *mut std::ffi::c_void,
    device_context: *mut std::ffi::c_void,
    video_device: *mut std::ffi::c_void,
    video_context: *mut std::ffi::c_void,
    lock: Option<unsafe extern "C" fn(lock_ctx: *mut std::ffi::c_void)>,
    unlock: Option<unsafe extern "C" fn(lock_ctx: *mut std::ffi::c_void)>,
    lock_ctx: *mut std::ffi::c_void,
}

#[cfg(target_os = "windows")]
#[repr(C)]
/// `AVD3D11VAFramesContext` of FFmpeg 8.1 (libavutil/hwcontext_d3d11va.h:166-189).
struct AVD3D11VAFramesContext {
    texture: *mut std::ffi::c_void,
    bind_flags: std::ffi::c_uint,
    misc_flags: std::ffi::c_uint,
    texture_infos: *mut std::ffi::c_void,
}

#[cfg(target_os = "linux")]
static CUDA_COPIER: std::sync::OnceLock<Option<CudaCopier>> = std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
fn get_cuda_copier() -> Option<&'static CudaCopier> {
    CUDA_COPIER
        .get_or_init(|| unsafe {
            let mut lib = libc::dlopen(
                b"libcuda.so.1\0".as_ptr() as *const libc::c_char,
                libc::RTLD_LAZY,
            );
            if lib.is_null() {
                lib = libc::dlopen(
                    b"libcuda.so\0".as_ptr() as *const libc::c_char,
                    libc::RTLD_LAZY,
                );
            }
            if lib.is_null() {
                return None;
            }
            let sym_memcpy = libc::dlsym(lib, b"cuMemcpyDtoD_v2\0".as_ptr() as *const libc::c_char);
            let sym_memcpy_dtoh =
                libc::dlsym(lib, b"cuMemcpyDtoH_v2\0".as_ptr() as *const libc::c_char);
            let sym_set_cur =
                libc::dlsym(lib, b"cuCtxSetCurrent\0".as_ptr() as *const libc::c_char);
            let sym_get_cur =
                libc::dlsym(lib, b"cuCtxGetCurrent\0".as_ptr() as *const libc::c_char);
            if sym_memcpy.is_null()
                || sym_memcpy_dtoh.is_null()
                || sym_set_cur.is_null()
                || sym_get_cur.is_null()
            {
                libc::dlclose(lib);
                return None;
            }
            Some(CudaCopier {
                cu_memcpy_dtod: std::mem::transmute(sym_memcpy),
                cu_memcpy_dtoh: std::mem::transmute(sym_memcpy_dtoh),
                cu_ctx_set_current: std::mem::transmute(sym_set_cur),
                cu_ctx_get_current: std::mem::transmute(sym_get_cur),
                _lib: lib,
            })
        })
        .as_ref()
}

// ---------------------------------------------------------------------------
// FFmpeg global init (idempotent)
// ---------------------------------------------------------------------------

static FFMPEG_INIT: Once = Once::new();
static FFMPEG_INIT_OK: AtomicBool = AtomicBool::new(false);

/// Routes FFmpeg's own warnings/errors (e.g. why `hevc_vaapi` refused to
/// open) into the `log` crate, so they show up in the agent's log instead of
/// only on stderr. (x86_64 Linux: `va_list` is passed as `*mut __va_list_tag`
/// there; other targets keep FFmpeg's default stderr logging.)
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe extern "C" fn ffmpeg_log_callback(
    avcl: *mut libc::c_void,
    level: libc::c_int,
    fmt: *const libc::c_char,
    args: *mut ffi::__va_list_tag,
) {
    if level > ffi::AV_LOG_WARNING || fmt.is_null() {
        return;
    }
    let mut buf = [0 as libc::c_char; 1024];
    let mut print_prefix: libc::c_int = 1;
    let n = ffi::av_log_format_line2(
        avcl,
        level,
        fmt,
        args,
        buf.as_mut_ptr(),
        buf.len() as libc::c_int,
        &mut print_prefix,
    );
    if n < 0 {
        return;
    }
    let line = std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy();
    let line = line.trim_end();
    if line.is_empty() {
        return;
    }
    if level <= ffi::AV_LOG_ERROR {
        log::warn!(target: "ffmpeg", "{}", line);
    } else {
        log::info!(target: "ffmpeg", "{}", line);
    }
}

/// Constant QP used when a VAAPI driver offers no bitrate control, picked from
/// the requested bitrate (lower QP = higher quality and more bits).
fn vaapi_cqp_for_bitrate(bitrate_kbps: u32) -> u32 {
    match bitrate_kbps {
        30_000.. => 20,
        15_000..=29_999 => 23,
        8_000..=14_999 => 26,
        4_000..=7_999 => 29,
        _ => 32,
    }
}

fn ensure_ffmpeg_init() {
    FFMPEG_INIT.call_once(|| {
        ffmpeg_next::init().expect("Failed to initialize FFmpeg");
        // SAFETY: the callback only formats the message with FFmpeg's own
        // helper into a stack buffer; it never unwinds into C.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        unsafe {
            ffi::av_log_set_callback(Some(ffmpeg_log_callback))
        };
        FFMPEG_INIT_OK.store(true, Ordering::SeqCst);
        log::info!("FFmpeg initialized successfully");
    });
}

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

/// Convert an FFmpeg negative error code into a [`MediaError::FfmpegError`].
fn ff_err(code: i32) -> MediaError {
    let mut buf = [0u8; 256];
    // SAFETY: `av_strerror` writes a NUL-terminated error string into the
    // supplied buffer. The buffer is large enough and the pointer is valid.
    unsafe {
        ffi::av_strerror(code, buf.as_mut_ptr() as *mut libc::c_char, buf.len());
    }
    let msg = String::from_utf8_lossy(&buf)
        .trim_end_matches('\0')
        .to_string();
    MediaError::FfmpegError { code, message: msg }
}

/// Return the hardware pixel format corresponding to a [`HwAccelType`].
fn hw_pix_fmt(hw_type: HwAccelType) -> ffi::AVPixelFormat {
    match hw_type {
        HwAccelType::Vaapi => ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
        HwAccelType::Nvenc => ffi::AVPixelFormat::AV_PIX_FMT_CUDA,
        HwAccelType::Amf => ffi::AVPixelFormat::AV_PIX_FMT_D3D11,
        HwAccelType::Qsv => ffi::AVPixelFormat::AV_PIX_FMT_QSV,
        HwAccelType::VideoToolbox => ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
        _ => ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
    }
}

/// Check whether a given [`HwAccelType`] uses a hardware pixel format or is
/// software-only.
fn is_hw_encoder(hw_type: HwAccelType) -> bool {
    !matches!(hw_type, HwAccelType::Software)
}

/// `config.videoFormat` of Sunshine: 0 H.264, 1 HEVC, 2 AV1 (video.cpp:2061-2082).
fn sunshine_video_format(codec: VideoCodec) -> i32 {
    match codec {
        VideoCodec::H264 => 0,
        VideoCodec::H265 => 1,
        VideoCodec::AV1 => 2,
    }
}

/// Result of `FfmpegEncoder::sunshine_h264_cbp_overrides`: the `ctx->profile`
/// and the option values that replace the table's (empty when not active).
struct H264CbpOverrides {
    profile: Option<sunshine_tables::Profile>,
    options: Vec<(&'static str, i64)>,
}

fn software_av1_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 16)
}

// ---------------------------------------------------------------------------
// FfmpegEncoder
// ---------------------------------------------------------------------------

/// FFmpeg-based hardware-accelerated H.264 video encoder.
///
/// Uses FFmpeg's codec API to encode frames. Supports hardware-accelerated
/// encoding via VAAPI, NVENC, QSV on Linux, with software fallback to libx264.
///
/// # Thread Safety
///
/// This type is `Send` but **not** `Sync`. The FFmpeg codec context must only
/// be accessed from a single thread at a time.
pub struct FfmpegEncoder {
    /// FFmpeg codec context — owns the encoder state.
    codec_ctx: *mut ffi::AVCodecContext,
    /// Hardware device context (e.g. VAAPI display, CUDA context).
    hw_device_ctx: *mut ffi::AVBufferRef,
    /// Hardware frames context — pool of GPU surfaces.
    hw_frames_ctx: *mut ffi::AVBufferRef,
    /// Reusable AVFrame for the hardware surface (or SW frame if software).
    frame: *mut ffi::AVFrame,
    /// Reusable AVFrame used as the CPU-side staging surface for upload.
    sw_frame: *mut ffi::AVFrame,
    /// Reusable AVPacket for receiving encoded data.
    packet: *mut ffi::AVPacket,
    /// SIMD-optimized color converter (BGRA → NV12) via FFmpeg swscale.
    sws_ctx: *mut ffi::SwsContext,
    /// Source size and destination format `sws_ctx` was created for.
    sws_key: (libc::c_int, libc::c_int, libc::c_int),
    /// Zero-copy DMA-BUF → NV12 converter (VAAPI VPP), created lazily.
    #[cfg(target_os = "linux")]
    vaapi_dmabuf: Option<super::vaapi_dmabuf::VaapiDmabufConverter>,
    /// Set after the zero-copy path failed once; DMA-BUFs then use readback.
    #[cfg(target_os = "linux")]
    dmabuf_zero_copy_failed: bool,
    /// Set after the GPU copy into a VA staging surface failed once.
    #[cfg(target_os = "linux")]
    dmabuf_gpu_copy_failed: bool,
    /// EGL readback used when a DMA-BUF cannot be consumed zero-copy.
    #[cfg(target_os = "linux")]
    dmabuf_readback: Option<crate::capture::egl_import::EglImporter>,
    /// When `true`, the next encoded frame will be forced as a keyframe.
    force_keyframe: bool,
    /// AMF: a bitrate waiting for the encoder to be opened again (it reads
    /// the bitrate only when opened), and when it last was for one.
    amf_bitrate_pending: Option<u32>,
    amf_reopened_at: Option<std::time::Instant>,
    /// Monotonically increasing frame counter.
    frame_count: u64,
    /// The active encoder configuration.
    config: Option<EncoderConfig>,
    /// Metadata about the selected encoder.
    info: Option<EncoderInfo>,
    /// Whether the encoder has been initialized.
    initialized: bool,
    /// Cached H.264 SPS/PPS or H.265 VPS/SPS/PPS in Annex-B format.
    /// Prepended to every IDR keyframe to guarantee the browser has codec parameters,
    /// regardless of whether the encoder supports the `repeat-headers` option.
    sps_pps_cache: Option<Vec<u8>>,
    /// NAL length prefix size from AVCC/hvcC extradata, used to normalize
    /// length-prefixed encoder packets to Annex-B.
    nal_length_size: usize,
    /// Cached Direct3D11 Video Device for zero-copy format conversion.
    #[cfg(target_os = "windows")]
    video_device: Option<ID3D11VideoDevice>,
    /// Cached Direct3D11 Video Context for zero-copy format conversion.
    #[cfg(target_os = "windows")]
    video_context: Option<ID3D11VideoContext>,
    /// Cached Direct3D11 Video Processor for zero-copy format conversion.
    #[cfg(target_os = "windows")]
    video_processor: Option<ID3D11VideoProcessor>,
    /// Cached Direct3D11 Video Processor Enumerator.
    #[cfg(target_os = "windows")]
    video_enumerator: Option<ID3D11VideoProcessorEnumerator>,
    /// Cached Input View for the video processor.
    #[cfg(target_os = "windows")]
    video_input_view: Option<ID3D11VideoProcessorInputView>,
    /// Cached Output View for the video processor.
    #[cfg(target_os = "windows")]
    video_output_view: Option<ID3D11VideoProcessorOutputView>,
    /// BGRA to NV12 by our shaders (d3d11_rgb_to_nv12.rs), once set up.
    #[cfg(target_os = "windows")]
    rgb_to_nv12: Option<super::d3d11_rgb_to_nv12::RgbToNv12>,
    /// The shaders are not used (they failed, or the video processor was asked for).
    #[cfg(target_os = "windows")]
    rgb_to_nv12_off: bool,
    /// The source texture pointer used to create the cached input view.
    #[cfg(target_os = "windows")]
    cached_src_tex: usize,
    /// The destination texture pointer used to create the cached output view.
    #[cfg(target_os = "windows")]
    cached_dst_tex: usize,
    /// The array index used to create the cached output view.
    #[cfg(target_os = "windows")]
    cached_dst_idx: u32,
    /// Cached Direct3D11 Staging Texture for software fallback.
    #[cfg(target_os = "windows")]
    staging_texture: Option<ID3D11Texture2D>,
}

// SAFETY: The FFmpeg codec context is only accessed through `&mut self` methods,
// so sending the encoder to another thread is safe as long as it is not used
// concurrently (which Rust's ownership system enforces).
unsafe impl Send for FfmpegEncoder {}

impl FfmpegEncoder {
    /// Create a new uninitialized FFmpeg encoder.
    ///
    /// Call [`initialize`](VideoEncoder::initialize) before encoding frames.
    pub fn new() -> Result<Self, MediaError> {
        ensure_ffmpeg_init();

        Ok(Self {
            codec_ctx: ptr::null_mut(),
            hw_device_ctx: ptr::null_mut(),
            hw_frames_ctx: ptr::null_mut(),
            frame: ptr::null_mut(),
            sw_frame: ptr::null_mut(),
            packet: ptr::null_mut(),
            sws_ctx: ptr::null_mut(),
            sws_key: (0, 0, -1),
            #[cfg(target_os = "linux")]
            vaapi_dmabuf: None,
            #[cfg(target_os = "linux")]
            dmabuf_zero_copy_failed: false,
            #[cfg(target_os = "linux")]
            dmabuf_gpu_copy_failed: false,
            #[cfg(target_os = "linux")]
            dmabuf_readback: None,
            force_keyframe: false,
            amf_bitrate_pending: None,
            amf_reopened_at: None,
            frame_count: 0,
            config: None,
            info: None,
            initialized: false,
            sps_pps_cache: None,
            nal_length_size: 4,
            #[cfg(target_os = "windows")]
            video_device: None,
            #[cfg(target_os = "windows")]
            video_context: None,
            #[cfg(target_os = "windows")]
            video_processor: None,
            #[cfg(target_os = "windows")]
            video_enumerator: None,
            #[cfg(target_os = "windows")]
            video_input_view: None,
            #[cfg(target_os = "windows")]
            video_output_view: None,
            #[cfg(target_os = "windows")]
            rgb_to_nv12: None,
            #[cfg(target_os = "windows")]
            rgb_to_nv12_off: false,
            #[cfg(target_os = "windows")]
            cached_src_tex: 0,
            #[cfg(target_os = "windows")]
            cached_dst_tex: 0,
            #[cfg(target_os = "windows")]
            cached_dst_idx: 0,
            #[cfg(target_os = "windows")]
            staging_texture: None,
        })
    }

    /// Probe which video encoders are available on this system.
    ///
    /// Performs a lightweight check by attempting to find each encoder in the
    /// FFmpeg build.
    pub fn list_available() -> Vec<EncoderInfo> {
        ensure_ffmpeg_init();

        let mut available = Vec::new();

        // Encoder candidates in priority order
        let candidates: &[(&str, HwAccelType, VideoCodec)] = &[
            // H.264 Candidates
            #[cfg(target_os = "linux")]
            ("h264_nvenc", HwAccelType::Nvenc, VideoCodec::H264),
            #[cfg(target_os = "linux")]
            ("h264_vaapi", HwAccelType::Vaapi, VideoCodec::H264),
            #[cfg(target_os = "linux")]
            ("h264_qsv", HwAccelType::Qsv, VideoCodec::H264),
            #[cfg(target_os = "windows")]
            ("h264_nvenc", HwAccelType::Nvenc, VideoCodec::H264),
            #[cfg(target_os = "windows")]
            ("h264_amf", HwAccelType::Amf, VideoCodec::H264),
            #[cfg(target_os = "windows")]
            ("h264_qsv", HwAccelType::Qsv, VideoCodec::H264),
            #[cfg(target_os = "macos")]
            (
                "h264_videotoolbox",
                HwAccelType::VideoToolbox,
                VideoCodec::H264,
            ),
            ("libx264", HwAccelType::Software, VideoCodec::H264),
            // H.265 / HEVC Candidates
            #[cfg(target_os = "linux")]
            ("hevc_nvenc", HwAccelType::Nvenc, VideoCodec::H265),
            #[cfg(target_os = "linux")]
            ("hevc_vaapi", HwAccelType::Vaapi, VideoCodec::H265),
            #[cfg(target_os = "linux")]
            ("hevc_qsv", HwAccelType::Qsv, VideoCodec::H265),
            #[cfg(target_os = "windows")]
            ("hevc_nvenc", HwAccelType::Nvenc, VideoCodec::H265),
            #[cfg(target_os = "windows")]
            ("hevc_amf", HwAccelType::Amf, VideoCodec::H265),
            #[cfg(target_os = "windows")]
            ("hevc_qsv", HwAccelType::Qsv, VideoCodec::H265),
            #[cfg(target_os = "macos")]
            (
                "hevc_videotoolbox",
                HwAccelType::VideoToolbox,
                VideoCodec::H265,
            ),
            ("libx265", HwAccelType::Software, VideoCodec::H265),
            // AV1 Candidates
            #[cfg(target_os = "linux")]
            ("av1_nvenc", HwAccelType::Nvenc, VideoCodec::AV1),
            #[cfg(target_os = "linux")]
            ("av1_vaapi", HwAccelType::Vaapi, VideoCodec::AV1),
            #[cfg(target_os = "linux")]
            ("av1_qsv", HwAccelType::Qsv, VideoCodec::AV1),
            #[cfg(target_os = "windows")]
            ("av1_nvenc", HwAccelType::Nvenc, VideoCodec::AV1),
            #[cfg(target_os = "windows")]
            ("av1_amf", HwAccelType::Amf, VideoCodec::AV1),
            #[cfg(target_os = "windows")]
            ("av1_qsv", HwAccelType::Qsv, VideoCodec::AV1),
            #[cfg(target_os = "macos")]
            (
                "av1_videotoolbox",
                HwAccelType::VideoToolbox,
                VideoCodec::AV1,
            ),
            ("libsvtav1", HwAccelType::Software, VideoCodec::AV1),
            ("libaom-av1", HwAccelType::Software, VideoCodec::AV1),
        ];

        for &(name, hw_type, codec) in candidates {
            if ffmpeg_next::encoder::find_by_name(name).is_some() {
                log::info!(
                    "Found encoder: {} ({:?}) for codec {}",
                    name,
                    hw_type,
                    codec
                );
                available.push(EncoderInfo {
                    name: name.to_string(),
                    hw_type,
                    supported_codecs: vec![codec],
                });
            } else {
                log::debug!("Encoder '{}' not found in FFmpeg build", name);
            }
        }

        if available.is_empty() {
            log::warn!("No video encoders found! Encoding will not be possible.");
        }

        available
    }

    /// Select the best encoder for the given codec and optional hardware
    /// preference. Returns `(encoder_name, hw_accel_type)`.
    #[allow(dead_code)]
    fn select_encoder(
        codec: VideoCodec,
        preferred_hw: Option<HwAccelType>,
    ) -> Result<(&'static str, HwAccelType), MediaError> {
        let candidates: &[(&str, HwAccelType)] = match codec {
            VideoCodec::H264 => &[
                #[cfg(target_os = "linux")]
                ("h264_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "linux")]
                ("h264_vaapi", HwAccelType::Vaapi),
                #[cfg(target_os = "linux")]
                ("h264_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "windows")]
                ("h264_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "windows")]
                ("h264_amf", HwAccelType::Amf),
                #[cfg(target_os = "windows")]
                ("h264_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "macos")]
                ("h264_videotoolbox", HwAccelType::VideoToolbox),
                ("libx264", HwAccelType::Software),
            ],
            VideoCodec::H265 => &[
                #[cfg(target_os = "linux")]
                ("hevc_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "linux")]
                ("hevc_vaapi", HwAccelType::Vaapi),
                #[cfg(target_os = "linux")]
                ("hevc_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "windows")]
                ("hevc_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "windows")]
                ("hevc_amf", HwAccelType::Amf),
                #[cfg(target_os = "windows")]
                ("hevc_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "macos")]
                ("hevc_videotoolbox", HwAccelType::VideoToolbox),
                ("libx265", HwAccelType::Software),
            ],
            VideoCodec::AV1 => &[
                #[cfg(target_os = "linux")]
                ("av1_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "linux")]
                ("av1_vaapi", HwAccelType::Vaapi),
                #[cfg(target_os = "linux")]
                ("av1_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "windows")]
                ("av1_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "windows")]
                ("av1_amf", HwAccelType::Amf),
                #[cfg(target_os = "windows")]
                ("av1_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "macos")]
                ("av1_videotoolbox", HwAccelType::VideoToolbox),
                ("libsvtav1", HwAccelType::Software),
                ("libaom-av1", HwAccelType::Software),
            ],
        };

        // If the caller expressed a preference, try that first.
        if let Some(preferred) = preferred_hw {
            for &(name, hw_type) in candidates {
                if hw_type == preferred {
                    let cname = CString::new(name).unwrap();
                    // SAFETY: FFmpeg is initialized; the C string is valid.
                    let codec_ptr = unsafe { ffi::avcodec_find_encoder_by_name(cname.as_ptr()) };
                    if !codec_ptr.is_null() {
                        log::info!("Selected preferred encoder: {} ({})", name, hw_type);
                        return Ok((name, hw_type));
                    }
                }
            }
            log::warn!(
                "Preferred HW type {:?} not available, falling back to auto-select",
                preferred
            );
        }

        // Auto-select: first available from the priority list.
        for &(name, hw_type) in candidates {
            let cname = CString::new(name).unwrap();
            // SAFETY: FFmpeg is initialized; the C string is valid.
            let codec_ptr = unsafe { ffi::avcodec_find_encoder_by_name(cname.as_ptr()) };
            if !codec_ptr.is_null() {
                log::info!("Auto-selected encoder: {} ({})", name, hw_type);
                return Ok((name, hw_type));
            }
        }

        Err(MediaError::NoEncoderAvailable)
    }

    #[cfg(target_os = "windows")]
    fn get_d3d11_vendor_id(device_ptr: usize) -> Option<u32> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::ID3D11Device;
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;

        unsafe {
            let device_raw = device_ptr as *mut std::ffi::c_void;
            let device = std::mem::ManuallyDrop::new(ID3D11Device::from_raw(device_raw));
            let dxgi_device: Result<IDXGIDevice, _> = (*device).cast();
            if let Ok(dxgi_dev) = dxgi_device {
                if let Ok(adapter) = dxgi_dev.GetAdapter() {
                    if let Ok(desc) = adapter.GetDesc() {
                        return Some(desc.VendorId);
                    }
                }
            }
        }
        None
    }

    /// Returns all available encoder candidates in priority order.
    /// Used by `initialize()` to try each one until one succeeds at `avcodec_open2`.
    pub fn select_encoder_candidates(
        codec: VideoCodec,
        preferred_hw: Option<HwAccelType>,
        d3d11_device: Option<usize>,
    ) -> Vec<(String, HwAccelType)> {
        let candidates: &[(&str, HwAccelType)] = match codec {
            VideoCodec::H264 => &[
                #[cfg(target_os = "linux")]
                ("h264_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "linux")]
                ("h264_vaapi", HwAccelType::Vaapi),
                #[cfg(target_os = "linux")]
                ("h264_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "windows")]
                ("h264_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "windows")]
                ("h264_amf", HwAccelType::Amf),
                #[cfg(target_os = "windows")]
                ("h264_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "macos")]
                ("h264_videotoolbox", HwAccelType::VideoToolbox),
                ("libx264", HwAccelType::Software),
            ],
            VideoCodec::H265 => &[
                #[cfg(target_os = "linux")]
                ("hevc_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "linux")]
                ("hevc_vaapi", HwAccelType::Vaapi),
                #[cfg(target_os = "linux")]
                ("hevc_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "windows")]
                ("hevc_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "windows")]
                ("hevc_amf", HwAccelType::Amf),
                #[cfg(target_os = "windows")]
                ("hevc_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "macos")]
                ("hevc_videotoolbox", HwAccelType::VideoToolbox),
                ("libx265", HwAccelType::Software),
            ],
            VideoCodec::AV1 => &[
                #[cfg(target_os = "linux")]
                ("av1_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "linux")]
                ("av1_vaapi", HwAccelType::Vaapi),
                #[cfg(target_os = "linux")]
                ("av1_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "windows")]
                ("av1_nvenc", HwAccelType::Nvenc),
                #[cfg(target_os = "windows")]
                ("av1_amf", HwAccelType::Amf),
                #[cfg(target_os = "windows")]
                ("av1_qsv", HwAccelType::Qsv),
                #[cfg(target_os = "macos")]
                ("av1_videotoolbox", HwAccelType::VideoToolbox),
                ("libsvtav1", HwAccelType::Software),
                ("libaom-av1", HwAccelType::Software),
            ],
        };

        #[cfg(not(target_os = "windows"))]
        let _ = d3d11_device;

        let detected_hw = {
            #[allow(unused_mut)]
            let mut hw = None;
            #[cfg(target_os = "windows")]
            if let Some(device_ptr) = d3d11_device {
                if let Some(vendor_id) = Self::get_d3d11_vendor_id(device_ptr) {
                    log::info!("Detected GPU Vendor ID: {:#X}", vendor_id);
                    match vendor_id {
                        0x10DE => {
                            log::info!("Primary GPU is Nvidia. Prioritizing NVENC.");
                            hw = Some(HwAccelType::Nvenc);
                        }
                        0x1002 => {
                            log::info!("Primary GPU is AMD. Prioritizing AMF.");
                            hw = Some(HwAccelType::Amf);
                        }
                        0x8086 => {
                            log::info!("Primary GPU is Intel. Prioritizing QSV.");
                            hw = Some(HwAccelType::Qsv);
                        }
                        _ => {}
                    }
                }
            }
            hw
        };

        let effective_pref = preferred_hw.or(detected_hw);

        let mut result = Vec::new();

        // If preferred HW specified or detected, put those first
        if let Some(preferred) = effective_pref {
            for &(name, hw_type) in candidates {
                if hw_type == preferred {
                    let cname = CString::new(name).unwrap();
                    let codec_ptr = unsafe { ffi::avcodec_find_encoder_by_name(cname.as_ptr()) };
                    if !codec_ptr.is_null() {
                        result.push((name.to_string(), hw_type));
                    }
                }
            }
        }

        // Then add all remaining available candidates
        for &(name, hw_type) in candidates {
            let cname = CString::new(name).unwrap();
            let codec_ptr = unsafe { ffi::avcodec_find_encoder_by_name(cname.as_ptr()) };
            if !codec_ptr.is_null() {
                let entry = (name.to_string(), hw_type);
                if !result.contains(&entry) {
                    result.push(entry);
                }
            }
        }

        log::info!(
            "Encoder candidates: {:?}",
            result
                .iter()
                .map(|(n, h)| format!("{} ({:?})", n, h))
                .collect::<Vec<_>>()
        );
        result
    }

    /// Log that an H.264 encoder that is not configured from a Sunshine table
    /// runs in YUV 4:4:4 (the Nvenc and Software encoders take the 4:4:4 settings
    /// from their table, see [`Self::sunshine_def`]).
    fn apply_yuv444_options(codec_ctx: *mut ffi::AVCodecContext, hw_type: HwAccelType) {
        // Lunaris still hands NVENC BGRA frames (Sunshine converts to YUV
        // 4:4:4 itself, so its table has no option for this). With RGB input
        // h264_nvenc only keeps full chroma when told to, so these two
        // options of the BGRA path stay until that path is replaced
        // (Phase 6): `profile` = `nv::profile_h264_e::high_444p`
        // (video.cpp:104-109) and FFmpeg's `rgb_mode=yuv444`.
        if hw_type == HwAccelType::Nvenc {
            for (key, value) in [("profile", "high444p"), ("rgb_mode", "yuv444")] {
                let ckey = CString::new(key).unwrap();
                let cval = CString::new(value).unwrap();
                let ret = unsafe {
                    ffi::av_opt_set((*codec_ctx).priv_data, ckey.as_ptr(), cval.as_ptr(), 0)
                };
                if ret < 0 {
                    log::warn!("YUV 4:4:4: av_opt_set({}, {}) failed: {}", key, value, ret);
                }
            }
        }
        log::info!("YUV 4:4:4 enabled ({:?}, H.264 High 4:4:4)", hw_type);
    }

    /// `SessionParams` of the AMF session (Sunshine `config_t`, video.h:36-49).
    fn sunshine_session_params(config: &EncoderConfig) -> sunshine_tables::SessionParams {
        sunshine_tables::SessionParams {
            width: config.width as i32,
            height: config.height as i32,
            framerate: config.fps as i32,
            // Sunshine's config.bitrate is in kbps too (video.cpp:2247 multiplies by 1000).
            bitrate: config.bitrate_kbps as i32,
            // Deviation 2 (Lunaris): Lunaris clients do not send GameStream's
            // videoEncoderSlicesPerFrame. Sunshine's rtsp.cpp:1150 reads it with
            // `args.at(...)` and has no `try_emplace` default for it (the defaults
            // are at rtsp.cpp:1077-1091), so 1 (the fewest slices) is Lunaris's choice.
            slices_per_frame: 1,
            num_ref_frames: 0, // not requested
            video_format: sunshine_video_format(config.codec),
            dynamic_range: 0,
            chroma_sampling_type: if config.yuv444 { 1 } else { 0 },
        }
    }

    /// The Sunshine encoder definition that configures this FFmpeg encoder, if any.
    ///
    /// * `Amf` is `amdvce` (video.cpp:980-1092).
    /// * `Nvenc` is Sunshine's avcodec `nvenc` (video.cpp:761-863).
    /// * `Software` H.264 / HEVC is `software` (video.cpp:1158-1232). Its AV1 entry
    ///   has no encoder name (video.cpp:1188-1194), so software AV1 keeps the
    ///   Lunaris code path (libsvtav1 / libaom).
    /// * Everything else (VAAPI, QSV, VideoToolbox) keeps the Lunaris code path.
    fn sunshine_def(
        hw_type: HwAccelType,
        codec: VideoCodec,
    ) -> Option<&'static sunshine_tables::EncoderDef> {
        match (hw_type, codec) {
            (HwAccelType::Amf, _) => Some(&sunshine_tables::AMDVCE),
            (HwAccelType::Nvenc, _) => Some(&sunshine_tables::NVENC),
            (HwAccelType::Software, VideoCodec::H264 | VideoCodec::H265) => {
                Some(&sunshine_tables::SOFTWARE)
            }
            _ => None,
        }
    }

    /// `config::video.amd.amd_coder` default, as passed to `select_h264_profile`
    /// (video.cpp:2067).
    fn sunshine_default_amd_coder() -> i32 {
        match sunshine_tables::config_default(sunshine_tables::ConfigKey::AmdCoder) {
            Some(sunshine_tables::ConfigDefault::Int(v)) => v as i32,
            _ => 0,
        }
    }

    /// Deviation 1 (Lunaris, WebRTC), the only place it is implemented: H.264
    /// 4:2:0 is Constrained Baseline for all encoders configured from a table.
    ///
    /// The agent's SDP offers `profile-level-id=42002a` (Constrained Baseline);
    /// Sunshine would produce High (`select_h264_profile`, video.cpp:152-162),
    /// which needs an SDP change, a later step of Phase 3. So, for H.264 without
    /// 4:4:4, `ctx->profile` becomes Constrained Baseline and the options that
    /// select High / CABAC in the table are given baseline / CAVLC values:
    /// `coder` (AMF: `amf::coder_e::cavlc` = 2, video.h:68; NVENC:
    /// `NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC` = 2, nvEncodeAPI.h:713, used by
    /// Sunshine at config.cpp:1655) and, for NVENC only, `profile` (FFmpeg's
    /// `NV_ENC_H264_PROFILE_BASELINE` = 0, libavcodec/nvenc.h; Sunshine's
    /// `nv::profile_h264_e`, video.cpp:104-109, has no baseline entry, its
    /// `high` = 2 and `high_444p` = 3 are the same numbering). 4:4:4 keeps
    /// Sunshine's rules untouched.
    fn sunshine_h264_cbp_overrides(
        def: &sunshine_tables::EncoderDef,
        config: &EncoderConfig,
    ) -> H264CbpOverrides {
        if config.codec != VideoCodec::H264 || config.yuv444 {
            return H264CbpOverrides {
                profile: None,
                options: Vec::new(),
            };
        }
        let options = if def.name == sunshine_tables::NVENC.name {
            // NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC = 2; NV_ENC_H264_PROFILE_BASELINE = 0.
            vec![("coder", 2), ("profile", 0)]
        } else {
            vec![("coder", sunshine_tables::AMF_CODER_CAVLC as i64)]
        };
        H264CbpOverrides {
            profile: Some(sunshine_tables::Profile::H264ConstrainedBaseline),
            options,
        }
    }

    /// Port of the `AVCodecContext` setup of `make_avcodec_encode_session`
    /// (Sunshine video.cpp:2046-2305) for the encoders configured from a
    /// Sunshine table (see [`Self::sunshine_def`]), steps before the options. The fields
    /// that Lunaris sets elsewhere (size, time base, colour tags, pixel format,
    /// hw contexts) are not touched.
    fn apply_sunshine_context(
        codec_ctx: *mut ffi::AVCodecContext,
        config: &EncoderConfig,
        def: &sunshine_tables::EncoderDef,
    ) {
        use sunshine_tables as st;
        let params = Self::sunshine_session_params(config);
        let amd_coder = Self::sunshine_default_amd_coder();
        let cbp = Self::sunshine_h264_cbp_overrides(def, config);
        let format = def.codec_from_video_format(params.video_format);

        // SAFETY: codec_ctx is a valid, not yet opened context.
        unsafe {
            // video.cpp:2061-2082 (profile switch).
            match cbp.profile.unwrap_or_else(|| {
                st::profile(
                    params.video_format,
                    params.dynamic_range,
                    params.chroma_sampling_type,
                    format.name,
                    amd_coder,
                )
            }) {
                st::Profile::H264High444Predictive => {
                    (*codec_ctx).profile = ffi::AV_PROFILE_H264_HIGH_444_PREDICTIVE
                }
                st::Profile::H264ConstrainedBaseline => {
                    (*codec_ctx).profile = ffi::AV_PROFILE_H264_CONSTRAINED_BASELINE
                }
                st::Profile::H264High => (*codec_ctx).profile = ffi::AV_PROFILE_H264_HIGH,
                st::Profile::HevcRext => (*codec_ctx).profile = ffi::AV_PROFILE_HEVC_REXT,
                st::Profile::HevcMain10 => (*codec_ctx).profile = ffi::AV_PROFILE_HEVC_MAIN_10,
                st::Profile::HevcMain => (*codec_ctx).profile = ffi::AV_PROFILE_HEVC_MAIN,
                st::Profile::Av1High => (*codec_ctx).profile = ffi::AV_PROFILE_AV1_HIGH,
                st::Profile::Av1Main => (*codec_ctx).profile = ffi::AV_PROFILE_AV1_MAIN,
                st::Profile::Unset => {}
            }
            // FFmpeg's libx264 wrapper only maps AV_PROFILE_H264_BASELINE to
            // x264's "baseline" (it ignores CONSTRAINED_BASELINE and would
            // encode High); x264's baseline streams are Constrained Baseline.
            if cbp.profile.is_some() && def.name == st::SOFTWARE.name {
                (*codec_ctx).profile = ffi::AV_PROFILE_H264_BASELINE;
            }

            // video.cpp:2085.
            (*codec_ctx).max_b_frames = st::MAX_B_FRAMES;

            // video.cpp:2087-2098.
            let (gop_size, keyint_min) = st::gop(def.flags);
            (*codec_ctx).gop_size = gop_size;
            (*codec_ctx).keyint_min = keyint_min;

            // video.cpp:2109-2113 (flags reset, then CLOSED_GOP | LOW_DELAY; flags2 FAST).
            (*codec_ctx).flags = 0;
            let cf = st::CONTEXT_FLAGS;
            if cf.closed_gop {
                (*codec_ctx).flags |= ffi::AV_CODEC_FLAG_CLOSED_GOP as libc::c_int;
            }
            if cf.low_delay {
                (*codec_ctx).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as libc::c_int;
            }
            if cf.flag2_fast {
                (*codec_ctx).flags2 |= ffi::AV_CODEC_FLAG2_FAST;
            }

            // video.cpp:2178-2193 (hardware branch of the slices, then thread setup).
            let sl = st::slices(
                def.flags,
                def.is_hardware(),
                params.slices_per_frame,
                st::DEFAULT_MIN_THREADS,
            );
            (*codec_ctx).slices = sl.slices;
            if sl.thread_type_slice {
                (*codec_ctx).thread_type = ffi::FF_THREAD_SLICE;
            }
            (*codec_ctx).thread_count = sl.thread_count;

            // video.cpp:2247-2279.
            let rc = st::rate_control(
                def.flags,
                def.name,
                def.is_hardware(),
                sl.slices,
                &params,
                st::DEFAULT_MAX_BITRATE,
                st::DEFAULT_NV_LEGACY_VBV_PERCENTAGE_INCREASE,
            );
            (*codec_ctx).rc_max_rate = rc.rc_max_rate;
            (*codec_ctx).bit_rate = rc.bit_rate;
            if let Some(min) = rc.rc_min_rate {
                (*codec_ctx).rc_min_rate = min;
            }
            if rc.compliance_unofficial {
                (*codec_ctx).strict_std_compliance = ffi::FF_COMPLIANCE_UNOFFICIAL;
            }
            if let Some(size) = rc.rc_buffer_size {
                (*codec_ctx).rc_buffer_size = size as libc::c_int;
            }
        }
    }

    /// The option list of `make_avcodec_encode_session` (video.cpp:2196-2245)
    /// for the encoders configured from a Sunshine table, applied in order with
    /// `av_opt_set` on `priv_data` before `avcodec_open2` (Sunshine hands the
    /// same list to `avcodec_open2` as an AVDictionary, which applies it with
    /// `av_opt_set` to the same private data). An option that is rejected is
    /// logged and skipped.
    ///
    /// Lunaris feeds NVENC BGRA CUDA frames where Sunshine feeds NV12 (it
    /// converts first); the frame format is not part of this list (Phase 6).
    fn apply_sunshine_options(
        codec_ctx: *mut ffi::AVCodecContext,
        config: &EncoderConfig,
        def: &sunshine_tables::EncoderDef,
        retry: bool,
    ) {
        let params = Self::sunshine_session_params(config);
        let format = def.codec_from_video_format(params.video_format);
        let cbp = Self::sunshine_h264_cbp_overrides(def, config);
        for (name, value) in Self::sunshine_option_list(def, &params, &cbp, retry) {
            let ckey = CString::new(name).unwrap();
            let cval = CString::new(value.clone()).unwrap();
            // SAFETY: codec_ctx is valid and not yet opened.
            let ret =
                unsafe { ffi::av_opt_set((*codec_ctx).priv_data, ckey.as_ptr(), cval.as_ptr(), 0) };
            if ret < 0 {
                log::warn!(
                    "av_opt_set({}, {}) failed: {} (non-fatal)",
                    name,
                    value,
                    ret
                );
            } else {
                log::debug!("av_opt_set({}, {})", name, value);
            }
        }
        log::info!("Applied Sunshine {} options (retry={})", format.name, retry);
    }

    /// `options_for` resolved to decimal/string values, with the values of
    /// Deviation 1 (see [`Self::sunshine_h264_cbp_overrides`]) in place of the
    /// table's where it is active.
    fn sunshine_option_list(
        def: &sunshine_tables::EncoderDef,
        params: &sunshine_tables::SessionParams,
        cbp: &H264CbpOverrides,
        retry: bool,
    ) -> Vec<(&'static str, String)> {
        use sunshine_tables as st;
        let format = def.codec_from_video_format(params.video_format);
        st::options_for(format, params, retry)
            .into_iter()
            .map(|(name, value)| {
                let value = match value {
                    st::ConfigDefault::Int(v) => v.to_string(),
                    st::ConfigDefault::Str(s) => s.to_string(),
                };
                match cbp.options.iter().find(|(n, _)| *n == name) {
                    Some((_, v)) => (name, v.to_string()),
                    None => (name, value),
                }
            })
            .collect()
    }

    /// Set encoder-specific private options via `av_opt_set`.
    ///
    /// This applies tuning parameters that differ per encoder backend.
    fn set_encoder_options(
        codec_ctx: *mut ffi::AVCodecContext,
        encoder_name: &str,
        hw_type: HwAccelType,
        codec: VideoCodec,
        low_latency: bool,
        vaapi_cqp: Option<u32>,
    ) {
        // Helper to call av_opt_set on the codec's private data.
        let opt_set = |key: &str, value: &str| {
            let ckey = CString::new(key).unwrap();
            let cval = CString::new(value).unwrap();
            // SAFETY: codec_ctx is valid and opened; av_opt_set on priv_data
            // is the standard way to pass encoder-specific options.
            let ret =
                unsafe { ffi::av_opt_set((*codec_ctx).priv_data, ckey.as_ptr(), cval.as_ptr(), 0) };
            if ret < 0 {
                log::warn!("av_opt_set({}, {}) failed: {} (non-fatal)", key, value, ret);
            } else {
                log::debug!("av_opt_set({}, {})", key, value);
            }
        };

        // The encoders with a Sunshine table (AMF, NVENC, software H.264 / HEVC)
        // are configured by `apply_sunshine_options`, never through here.
        if Self::sunshine_def(hw_type, codec).is_none() {
            if codec == VideoCodec::H264 || codec == VideoCodec::H265 {
                opt_set("repeat-headers", "1");
            }
            if codec == VideoCodec::H265 {
                opt_set("annexb", "1");
            }
        }

        match hw_type {
            // NVENC: see `apply_sunshine_options`.
            HwAccelType::Nvenc => {}
            HwAccelType::Vaapi => {
                match vaapi_cqp {
                    // Some drivers only offer constant QP (e.g. Intel iHD
                    // without HuC firmware: "supported modes: CQP").
                    Some(qp) => {
                        opt_set("rc_mode", "CQP");
                        opt_set("qp", &qp.to_string());
                    }
                    None => opt_set("rc_mode", "CBR"),
                }
                if codec == VideoCodec::H264 {
                    // Match SDP 42e0xx (CBP). h264_vaapi has no "baseline"
                    // profile name, only "constrained_baseline".
                    opt_set("profile", "constrained_baseline");
                } else if codec == VideoCodec::H265 {
                    opt_set("profile", "main");
                } else if codec == VideoCodec::AV1 {
                    opt_set("profile", "main");
                }
                if low_latency {
                    opt_set("async_depth", "1");
                }
                log::info!("Applied VAAPI encoder options");
            }
            HwAccelType::Qsv => {
                opt_set("preset", "veryfast");
                opt_set("forced_idr", "1");
                opt_set("repeat_pps", "1");
                if codec == VideoCodec::H264 {
                    opt_set("profile", "baseline"); // Match SDP 42e033 (CBP)
                } else if codec == VideoCodec::H265 {
                    opt_set("profile", "main");
                } else if codec == VideoCodec::AV1 {
                    opt_set("profile", "main");
                }
                if low_latency {
                    opt_set("async_depth", "1");
                }
                log::info!("Applied QSV encoder options");
            }
            // AMF: see `apply_sunshine_options`.
            HwAccelType::Amf => {}
            HwAccelType::VideoToolbox => {
                opt_set("realtime", "1");
                if codec == VideoCodec::H264 {
                    opt_set("profile", "baseline"); // Match SDP 42e033 (CBP)
                } else if codec == VideoCodec::H265 {
                    opt_set("profile", "main");
                }
                log::info!("Applied VideoToolbox encoder options");
            }
            HwAccelType::Software => {
                if codec == VideoCodec::AV1 {
                    match encoder_name {
                        "libsvtav1" => {
                            // SVT-AV1 expects a numeric preset; 13 is the fastest.
                            opt_set("preset", "13");
                            opt_set("la_depth", "0");
                            opt_set("sc_detection", "0");
                            let params = format!("lp={}:enable-tf=0", software_av1_threads());
                            opt_set("svtav1-params", &params);
                        }
                        "libaom-av1" => {
                            opt_set("usage", "realtime");
                            opt_set("cpu-used", "8");
                            opt_set("lag-in-frames", "0");
                            opt_set("row-mt", "1");
                        }
                        _ => {}
                    }
                }
                // Software H.264 / HEVC: see `apply_sunshine_options`.
                log::info!("Applied software encoder options for {}", encoder_name);
            }
        }
    }

    /// Receive all available packets from the encoder and convert them to
    /// [`EncodedVideoFrame`]s. If `sps_pps_cache` is provided, it will be
    /// prepended to every IDR keyframe to ensure the browser always has the
    /// codec parameters it needs to decode, even if the encoder doesn't
    /// support the `repeat-headers` option (e.g. AMF on Windows).
    fn drain_packets(
        &mut self,
        codec: VideoCodec,
        fps: u32,
        prepend_headers: bool,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        let mut frames = Vec::new();
        let duration_us = if fps > 0 {
            1_000_000u64 / fps as u64
        } else {
            0
        };

        loop {
            // SAFETY: codec_ctx and packet are valid, non-null pointers
            // allocated by FFmpeg. `avcodec_receive_packet` may return
            // AVERROR(EAGAIN) when no more output is available.
            let ret = unsafe { ffi::avcodec_receive_packet(self.codec_ctx, self.packet) };

            if ret == ffi::AVERROR(ffi::EAGAIN) || ret == ffi::AVERROR_EOF {
                // No more packets available right now.
                break;
            }
            if ret < 0 {
                return Err(ff_err(ret));
            }

            // SAFETY: If avcodec_receive_packet returned 0, the packet data
            // pointer and size are valid. We copy the data out immediately.
            let mut data = unsafe {
                let pkt = &*self.packet;
                if pkt.data.is_null() || pkt.size <= 0 {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(pkt.data, pkt.size as usize).to_vec()
                }
            };

            if codec_needs_parameter_sets(codec) && !starts_with_annexb(&data) {
                if let Some(annexb) = length_prefixed_packet_to_annexb(&data, self.nal_length_size)
                {
                    log::debug!(
                        "Converted {} length-prefixed packet to Annex-B ({} -> {} bytes)",
                        codec,
                        data.len(),
                        annexb.len(),
                    );
                    data = annexb;
                }
            }

            let is_key = unsafe { (*self.packet).flags & ffi::AV_PKT_FLAG_KEY != 0 };
            let frame_type = if is_key {
                FrameType::Key
            } else {
                FrameType::Inter
            };

            // Prepend SPS/PPS (extradata) to every IDR keyframe.
            // This is required for WebRTC because:
            // 1. The `repeat-headers` AVOption fails silently for some encoders (AMF on Windows).
            // 2. Without inline SPS/PPS, the browser's H264 decoder fails on every IDR
            //    and continuously sends PLI requests, preventing video from displaying.
            let final_data = if is_key && prepend_headers && codec_needs_parameter_sets(codec) {
                // Diagnostic: log first 16 bytes of raw encoder output to confirm Annex-B vs AVCC.
                // Annex-B: starts with 00 00 00 01 or 00 00 01 (start code)
                // AVCC: starts with 4-byte big-endian NAL length
                let raw_prefix: Vec<String> =
                    data.iter().take(16).map(|b| format!("{:02x}", b)).collect();
                log::debug!(
                    "IDR frame from encoder: {} bytes, first 16 bytes: [{}] ({})",
                    data.len(),
                    raw_prefix.join(" "),
                    if data.len() >= 4
                        && data[0] == 0
                        && data[1] == 0
                        && ((data[2] == 0 && data[3] == 1) || data[2] == 1)
                    {
                        "Annex-B ✓"
                    } else {
                        "NOT Annex-B! (AVCC?)"
                    }
                );

                let slice_offset = find_annexb_headers(&data, codec).unwrap_or(0);
                let already_has_headers = has_sps_pps(&data[..slice_offset], codec);

                // Dynamically cache SPS/PPS/VPS headers from first keyframe if not already cached.
                if self.sps_pps_cache.is_none() && already_has_headers {
                    let extracted = extract_sps_pps(&data[..slice_offset], codec);
                    if !extracted.is_empty() {
                        log::debug!(
                            "Dynamically cached SPS/PPS/VPS headers from first keyframe: {} bytes",
                            extracted.len()
                        );
                        self.sps_pps_cache = Some(extracted);
                    }
                }

                if !already_has_headers {
                    if let Some(headers) = &self.sps_pps_cache {
                        let mut combined = Vec::with_capacity(data.len() + headers.len());
                        combined.extend_from_slice(&data[..slice_offset]);
                        combined.extend_from_slice(headers);
                        combined.extend_from_slice(&data[slice_offset..]);
                        log::debug!(
                            "IDR combined with SPS/PPS at offset {}: {} bytes total",
                            slice_offset,
                            combined.len()
                        );
                        combined
                    } else {
                        data
                    }
                } else {
                    log::debug!("IDR frame already has SPS/PPS prepended, using as-is");
                    data
                }
            } else {
                data
            };

            let pts = unsafe { (*self.packet).pts as u64 };

            frames.push(EncodedVideoFrame {
                data: final_data,
                frame_type,
                pts,
                duration: duration_us,
                codec,
            });

            log::trace!(
                "Received encoded packet: size={} key={} pts={}",
                frames.last().map(|f| f.data.len()).unwrap_or(0),
                is_key,
                pts,
            );

            // SAFETY: After extracting data, we must unref the packet to
            // release its internal buffers before the next receive call.
            unsafe {
                ffi::av_packet_unref(self.packet);
            }
        }

        Ok(frames)
    }

    /// Try to initialize a specific encoder. Returns Ok(()) on success,
    /// or an error if this encoder can't be used (e.g. NVENC session limit).
    fn try_initialize_encoder(
        &mut self,
        config: &EncoderConfig,
        encoder_name: &str,
        hw_type: HwAccelType,
        vaapi_cqp: Option<u32>,
    ) -> Result<(), MediaError> {
        let mut open_failed = false;
        let result = self.try_initialize_encoder_once(
            config,
            encoder_name,
            hw_type,
            vaapi_cqp,
            false,
            &mut open_failed,
        );
        // Port of the retry of make_avcodec_encode_session (Sunshine
        // video.cpp:2052, 2283-2297): when `avcodec_open2` fails and the
        // codec has fallback options, everything is built again (a fresh
        // AVCodecContext) and opened once more with the fallback options.
        if result.is_err()
            && open_failed
            && hw_type == HwAccelType::VideoToolbox
            && config.low_latency
        {
            log::info!("Retrying VideoToolbox without low-latency rate control (not on this GPU)");
            let mut open_failed = false;
            return self.try_initialize_encoder_once(
                config,
                encoder_name,
                hw_type,
                vaapi_cqp,
                true,
                &mut open_failed,
            );
        }
        let def = Self::sunshine_def(hw_type, config.codec);
        if let (true, true, Some(def)) = (result.is_err(), open_failed, def) {
            let format = def.codec_from_video_format(sunshine_video_format(config.codec));
            if !format.fallback.is_empty() {
                log::info!(
                    "Retrying with fallback configuration options for [{}] after error: {:?}",
                    format.name,
                    result.as_ref().err()
                );
                let mut open_failed = false;
                return self.try_initialize_encoder_once(
                    config,
                    encoder_name,
                    hw_type,
                    vaapi_cqp,
                    true,
                    &mut open_failed,
                );
            }
        }
        result
    }

    /// One attempt of [`Self::try_initialize_encoder`]. `retry` is Sunshine's
    /// `retries > 0` (video.cpp:2241); `open_failed` is set when the attempt
    /// failed in `avcodec_open2`.
    fn try_initialize_encoder_once(
        &mut self,
        config: &EncoderConfig,
        encoder_name: &str,
        hw_type: HwAccelType,
        vaapi_cqp: Option<u32>,
        retry: bool,
        open_failed: &mut bool,
    ) -> Result<(), MediaError> {
        // Step 2: Find the FFmpeg encoder by name.
        let cname = CString::new(encoder_name).unwrap();
        let codec = unsafe { ffi::avcodec_find_encoder_by_name(cname.as_ptr()) };
        if codec.is_null() {
            return Err(MediaError::EncoderInitFailed(format!(
                "Encoder '{}' not found",
                encoder_name
            )));
        }

        let codec_ctx = unsafe { ffi::avcodec_alloc_context3(codec) };
        if codec_ctx.is_null() {
            return Err(MediaError::EncoderInitFailed(
                "Failed to allocate AVCodecContext".into(),
            ));
        }

        // Encoders configured from a Sunshine table (video.cpp:2046-2305) get their
        // rate control, GOP, B-frames, threads, profile, level and flags from
        // `apply_sunshine_context` below; the Lunaris values here are for the others.
        let sunshine_def = Self::sunshine_def(hw_type, config.codec);

        unsafe {
            let bitrate = (config.bitrate_kbps as i64) * 1000;
            if sunshine_def.is_none() {
                (*codec_ctx).bit_rate = bitrate;
                (*codec_ctx).rc_max_rate = bitrate;
                (*codec_ctx).rc_buffer_size = ((bitrate * 2) / config.fps as i64) as libc::c_int;
            }
            if config.codec == VideoCodec::AV1 && encoder_name == "libsvtav1" {
                // SVT-AV1 2.x only accepts a max bitrate in CRF mode.
                (*codec_ctx).rc_max_rate = 0;
                (*codec_ctx).rc_buffer_size =
                    bitrate.saturating_mul(2).min(libc::c_int::MAX as i64) as libc::c_int;
            }
            (*codec_ctx).width = config.width as libc::c_int;
            (*codec_ctx).height = config.height as libc::c_int;
            // Port of Sunshine video.cpp:2115-2120.
            let avcodec_colorspace = codec_colorspace(&config.colorspace);
            (*codec_ctx).color_range = if avcodec_colorspace.full_range {
                ffi::AVColorRange::AVCOL_RANGE_JPEG
            } else {
                ffi::AVColorRange::AVCOL_RANGE_MPEG
            };
            (*codec_ctx).color_primaries = av_color_primaries(avcodec_colorspace.primaries);
            (*codec_ctx).color_trc = av_color_trc(avcodec_colorspace.transfer);
            (*codec_ctx).colorspace = av_color_space(avcodec_colorspace.matrix);
            (*codec_ctx).time_base = ffi::AVRational {
                num: 1,
                den: config.fps as libc::c_int,
            };
            (*codec_ctx).framerate = ffi::AVRational {
                num: config.fps as libc::c_int,
                den: 1,
            };
            let software_av1 = config.codec == VideoCodec::AV1 && hw_type == HwAccelType::Software;
            if sunshine_def.is_none() {
                (*codec_ctx).gop_size = if config.keyframe_interval
                    == super::KEYFRAME_INTERVAL_ON_DEMAND
                    && !software_av1
                {
                    // No periodic IDR: keyframes only when requested (PLI/new
                    // client). Periodic IDRs under a small VBV are heavily
                    // compressed and show up as a visible blur "pulse".
                    libc::c_int::MAX
                } else if config.keyframe_interval > 0
                    && config.keyframe_interval != super::KEYFRAME_INTERVAL_ON_DEMAND
                {
                    config.keyframe_interval as libc::c_int
                } else if software_av1 {
                    config.fps.max(1) as libc::c_int
                } else {
                    (config.fps * 5) as libc::c_int // 5 seconds GOP (allows dynamic keyframe insertion on HW encoders)
                };
                (*codec_ctx).keyint_min =
                    if config.codec == VideoCodec::AV1 && hw_type == HwAccelType::Software {
                        config.fps.max(1) as libc::c_int
                    } else {
                        0
                    };
                (*codec_ctx).max_b_frames = 0;
                (*codec_ctx).thread_count =
                    if config.codec == VideoCodec::AV1 && hw_type == HwAccelType::Software {
                        software_av1_threads() as libc::c_int
                    } else {
                        1
                    };

                // Lunaris level (the Sunshine tables set none).
                if config.codec == VideoCodec::H264 {
                    // 4:4:4 is negotiated as profile-level-id=f4002a (Level 4.2).
                    (*codec_ctx).level = if config.yuv444 { 42 } else { 31 }; // 4:2:0: SDP 42001f (Level 3.1)
                }
            }

            let is_d3d11 = if cfg!(target_os = "windows")
                && config.d3d11_device.is_some()
                && config.d3d11_context.is_some()
                && matches!(hw_type, HwAccelType::Amf | HwAccelType::Nvenc)
            {
                true
            } else {
                false
            };

            // macOS: VideoToolbox frames, so captured CVPixelBuffers go in
            // without a copy (CPU frames are uploaded into its pool).
            let has_hw_frames = matches!(hw_type, HwAccelType::Vaapi | HwAccelType::Nvenc)
                || is_d3d11
                || (cfg!(target_os = "macos") && hw_type == HwAccelType::VideoToolbox);

            if is_hw_encoder(hw_type) {
                if is_d3d11 {
                    (*codec_ctx).pix_fmt = ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
                } else if has_hw_frames {
                    (*codec_ctx).pix_fmt = hw_pix_fmt(hw_type);
                } else {
                    (*codec_ctx).pix_fmt = ffi::AVPixelFormat::AV_PIX_FMT_NV12;
                }
            } else if config.yuv444 {
                (*codec_ctx).pix_fmt = ffi::AVPixelFormat::AV_PIX_FMT_YUV444P;
            } else {
                (*codec_ctx).pix_fmt = ffi::AVPixelFormat::AV_PIX_FMT_YUV420P;
            }

            // VideoToolbox's low-latency rate control (what LOW_DELAY asks
            // for) exists on Apple Silicon only; an AMD or Intel encoder
            // refuses to open with it, so the retry goes without (Sunshine's
            // fallback for h264_videotoolbox: flags -low_delay).
            let vt_fallback = retry && hw_type == HwAccelType::VideoToolbox;
            if config.low_latency && sunshine_def.is_none() && !vt_fallback {
                (*codec_ctx).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as libc::c_int;
            }
        }

        // Encoders configured from a Sunshine table (video.cpp:2046-2305) take
        // this path; the others keep the code above and below unchanged.
        if let Some(def) = sunshine_def {
            Self::apply_sunshine_context(codec_ctx, config, def);
        }

        let mut hw_device_ctx: *mut ffi::AVBufferRef = ptr::null_mut();
        let mut hw_frames_ctx: *mut ffi::AVBufferRef = ptr::null_mut();

        let is_d3d11 = if cfg!(target_os = "windows")
            && config.d3d11_device.is_some()
            && config.d3d11_context.is_some()
            && matches!(hw_type, HwAccelType::Amf | HwAccelType::Nvenc)
        {
            true
        } else {
            false
        };

        let has_hw_frames = matches!(hw_type, HwAccelType::Vaapi | HwAccelType::Nvenc)
            || is_d3d11
            || (cfg!(target_os = "macos") && hw_type == HwAccelType::VideoToolbox);

        if is_hw_encoder(hw_type) && has_hw_frames {
            let ret = if is_d3d11 {
                #[cfg(target_os = "windows")]
                {
                    hw_device_ctx = unsafe {
                        ffi::av_hwdevice_ctx_alloc(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA)
                    };
                    if hw_device_ctx.is_null() {
                        -1
                    } else {
                        unsafe {
                            let device_raw = config.d3d11_device.unwrap() as *mut std::ffi::c_void;
                            let context_raw =
                                config.d3d11_context.unwrap() as *mut std::ffi::c_void;

                            // Increment refcount so FFmpeg's internal release doesn't destroy our shared context
                            let device_owned =
                                std::mem::ManuallyDrop::new(ID3D11Device::from_raw(device_raw));
                            let context_owned = std::mem::ManuallyDrop::new(
                                ID3D11DeviceContext::from_raw(context_raw),
                            );

                            let device_clone = (*device_owned).clone();
                            let context_clone = (*context_owned).clone();

                            let device_ctx = (*hw_device_ctx).data as *mut ffi::AVHWDeviceContext;
                            let d3d11_ctx = (*device_ctx).hwctx as *mut AVD3D11VADeviceContext;
                            (*d3d11_ctx).device = device_clone.as_raw() as *mut std::ffi::c_void;
                            (*d3d11_ctx).device_context =
                                context_clone.as_raw() as *mut std::ffi::c_void;

                            std::mem::forget(device_clone);
                            std::mem::forget(context_clone);

                            ffi::av_hwdevice_ctx_init(hw_device_ctx)
                        }
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    -1
                }
            } else {
                let (device_type, device_path): (ffi::AVHWDeviceType, Option<CString>) =
                    match hw_type {
                        HwAccelType::Vaapi => {
                            // Encode on the GPU that drives the displays so that
                            // captured DMA-BUFs can be imported without a copy
                            // (renderD128 is often an unrelated iGPU).
                            #[cfg(target_os = "linux")]
                            let node = crate::capture::dmabuf_caps::display_render_node()
                                .unwrap_or_else(|| "/dev/dri/renderD128".to_string());
                            #[cfg(not(target_os = "linux"))]
                            let node = "/dev/dri/renderD128".to_string();
                            log::info!("VAAPI device: {}", node);
                            (
                                ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                                Some(CString::new(node).unwrap()),
                            )
                        }
                        HwAccelType::Nvenc => (ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA, None),
                        HwAccelType::VideoToolbox => {
                            (ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX, None)
                        }
                        _ => (ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE, None),
                    };

                let device_ptr = device_path
                    .as_ref()
                    .map(|p| p.as_ptr())
                    .unwrap_or(ptr::null());

                unsafe {
                    ffi::av_hwdevice_ctx_create(
                        &mut hw_device_ctx,
                        device_type,
                        device_ptr,
                        ptr::null_mut(),
                        0,
                    )
                }
            };

            if ret < 0 || hw_device_ctx.is_null() {
                unsafe {
                    if !hw_device_ctx.is_null() {
                        ffi::av_buffer_unref(&mut hw_device_ctx);
                    }
                    ffi::avcodec_free_context(&mut (codec_ctx as *mut _));
                }
                log::error!(
                    "Failed to create HW device context for {:?}: {}",
                    hw_type,
                    ret
                );
                // The usual cause on Linux: no VA-API driver for the GPU is
                // installed (libva then fails with "unknown libva error").
                // Said once per run; the probes try VAAPI many times.
                #[cfg(target_os = "linux")]
                if hw_type == HwAccelType::Vaapi {
                    static HINT: std::sync::Once = std::sync::Once::new();
                    HINT.call_once(|| {
                        log::warn!(
                            "VA-API could not start, so encoding falls back to the CPU. Is the VA-API driver \
                             for this GPU installed? Intel: intel-media-va-driver; AMD: mesa-va-drivers \
                             (`vainfo` shows whether one loads)."
                        );
                    });
                }
                return Err(ff_err(ret));
            }

            log::info!(
                "Created HW device context for {:?} (shared_d3d11={})",
                hw_type,
                is_d3d11
            );

            hw_frames_ctx = unsafe { ffi::av_hwframe_ctx_alloc(hw_device_ctx) };
            if hw_frames_ctx.is_null() {
                unsafe {
                    ffi::av_buffer_unref(&mut hw_device_ctx);
                    ffi::avcodec_free_context(&mut (codec_ctx as *mut _));
                }
                return Err(MediaError::EncoderInitFailed(
                    "Failed to allocate HW frames context".into(),
                ));
            }

            unsafe {
                let frames_ctx = (*hw_frames_ctx).data as *mut ffi::AVHWFramesContext;
                let sw_format = match hw_type {
                    HwAccelType::Nvenc => ffi::AVPixelFormat::AV_PIX_FMT_BGRA,
                    _ => ffi::AVPixelFormat::AV_PIX_FMT_NV12,
                };
                if is_d3d11 {
                    (*frames_ctx).format = ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
                    #[cfg(target_os = "windows")]
                    {
                        let d3d11_frames = (*frames_ctx).hwctx as *mut AVD3D11VAFramesContext;
                        if sw_format == ffi::AVPixelFormat::AV_PIX_FMT_BGRA {
                            (*d3d11_frames).bind_flags = 40; // D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET
                        } else {
                            // Sunshine display_vram.cpp:1157-1159 (init_hwframes): "The
                            // encoder requires textures with D3D11_BIND_RENDER_TARGET set".
                            (*d3d11_frames).bind_flags = 32; // D3D11_BIND_RENDER_TARGET
                        }
                        (*d3d11_frames).misc_flags = 0;
                    }
                } else {
                    (*frames_ctx).format = hw_pix_fmt(hw_type);
                }
                (*frames_ctx).sw_format = sw_format;
                (*frames_ctx).width = config.width as libc::c_int;
                (*frames_ctx).height = config.height as libc::c_int;
                (*frames_ctx).initial_pool_size = if hw_type == HwAccelType::Amf { 1 } else { 4 };
            }

            let ret = unsafe { ffi::av_hwframe_ctx_init(hw_frames_ctx) };
            if ret < 0 {
                unsafe {
                    #[cfg(target_os = "windows")]
                    if is_d3d11 {
                        let frames_ctx = (*hw_frames_ctx).data as *mut ffi::AVHWFramesContext;
                        let d3d11_frames = (*frames_ctx).hwctx as *mut AVD3D11VAFramesContext;
                        (*d3d11_frames).texture = ptr::null_mut();
                    }
                    ffi::av_buffer_unref(&mut hw_frames_ctx);
                    ffi::av_buffer_unref(&mut hw_device_ctx);
                    ffi::avcodec_free_context(&mut (codec_ctx as *mut _));
                }
                log::error!("Failed to init HW frames context: {}", ret);
                return Err(ff_err(ret));
            }

            unsafe {
                (*codec_ctx).hw_frames_ctx = ffi::av_buffer_ref(hw_frames_ctx);
                if (*codec_ctx).hw_frames_ctx.is_null() {
                    ffi::av_buffer_unref(&mut hw_frames_ctx);
                    ffi::av_buffer_unref(&mut hw_device_ctx);
                    ffi::avcodec_free_context(&mut (codec_ctx as *mut _));
                    return Err(MediaError::EncoderInitFailed(
                        "av_buffer_ref for hw_frames_ctx failed".into(),
                    ));
                }
                let frames_ctx = (*hw_frames_ctx).data as *mut ffi::AVHWFramesContext;
                log::info!(
                    "HW frames context initialized: pool_size={} format={:?} sw_format={:?}",
                    (*frames_ctx).initial_pool_size,
                    (*frames_ctx).format,
                    (*frames_ctx).sw_format
                );
            }
        }

        if let Some(def) = sunshine_def {
            Self::apply_sunshine_options(codec_ctx, config, def, retry);
        } else {
            Self::set_encoder_options(
                codec_ctx,
                encoder_name,
                hw_type,
                config.codec,
                config.low_latency,
                vaapi_cqp,
            );
        }
        // Software 4:4:4 comes from its table (ctx->profile); NVENC needs the
        // options of its BGRA input path, see apply_yuv444_options.
        if config.yuv444 && config.codec == VideoCodec::H264 && hw_type != HwAccelType::Software {
            Self::apply_yuv444_options(codec_ctx, hw_type);
        }

        let ret = unsafe { ffi::avcodec_open2(codec_ctx, codec, ptr::null_mut()) };
        if ret < 0 {
            *open_failed = true;
            // A warning: the next candidate is tried, and the caller reports
            // it when none opens.
            log::warn!(
                "avcodec_open2 failed for '{}': {} (e.g. NVENC session limit)",
                encoder_name,
                ret
            );
            unsafe {
                if !hw_frames_ctx.is_null() {
                    ffi::av_buffer_unref(&mut hw_frames_ctx);
                }
                if !hw_device_ctx.is_null() {
                    ffi::av_buffer_unref(&mut hw_device_ctx);
                }
                ffi::avcodec_free_context(&mut (codec_ctx as *mut _));
            }
            return Err(ff_err(ret));
        }

        log::info!(
            "Encoder '{}' opened successfully (hw_type={:?})",
            encoder_name,
            hw_type
        );

        let frame = unsafe { ffi::av_frame_alloc() };
        let sw_frame = unsafe { ffi::av_frame_alloc() };
        let packet = unsafe { ffi::av_packet_alloc() };

        if frame.is_null() || sw_frame.is_null() || packet.is_null() {
            unsafe {
                if !frame.is_null() {
                    ffi::av_frame_free(&mut (frame as *mut _));
                }
                if !sw_frame.is_null() {
                    ffi::av_frame_free(&mut (sw_frame as *mut _));
                }
                if !packet.is_null() {
                    ffi::av_packet_free(&mut (packet as *mut _));
                }
                if !hw_frames_ctx.is_null() {
                    ffi::av_buffer_unref(&mut hw_frames_ctx);
                }
                if !hw_device_ctx.is_null() {
                    ffi::av_buffer_unref(&mut hw_device_ctx);
                }
                ffi::avcodec_free_context(&mut (codec_ctx as *mut _));
            }
            return Err(MediaError::EncoderInitFailed(
                "Failed to allocate AVFrame/AVPacket".into(),
            ));
        }

        self.codec_ctx = codec_ctx;
        self.hw_device_ctx = hw_device_ctx;
        self.hw_frames_ctx = hw_frames_ctx;
        self.frame = frame;
        self.sw_frame = sw_frame;
        self.packet = packet;
        self.force_keyframe = false;
        self.frame_count = 0;
        self.config = Some(config.clone());
        self.info = Some(EncoderInfo {
            name: encoder_name.to_string(),
            hw_type,
            supported_codecs: vec![config.codec],
        });
        self.initialized = true;

        unsafe {
            (*self.sw_frame).width = config.width as libc::c_int;
            (*self.sw_frame).height = config.height as libc::c_int;
            let sw_format = match hw_type {
                HwAccelType::Nvenc => ffi::AVPixelFormat::AV_PIX_FMT_BGRA,
                // What the encoder was opened for: a 4:2:0 frame handed
                // to x264 opened for 4:4:4 fails every encode.
                HwAccelType::Software if config.yuv444 => ffi::AVPixelFormat::AV_PIX_FMT_YUV444P,
                HwAccelType::Software => ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                _ => ffi::AVPixelFormat::AV_PIX_FMT_NV12,
            };
            (*self.sw_frame).format = sw_format as libc::c_int;
            let ret = ffi::av_frame_get_buffer(self.sw_frame, 32);
            if ret < 0 {
                log::warn!("Pre-allocation of sw_frame buffer failed: {}", ret);
            }
        }

        // Extract codec parameter sets from extradata and cache them in Annex-B format.
        // H.264/H.265 need these near IDR frames for WebRTC decoder recovery. AV1
        // carries sequence headers as OBUs and must not use NAL/SPS/PPS handling.
        self.sps_pps_cache = unsafe {
            let ctx = &*codec_ctx;
            if !codec_needs_parameter_sets(config.codec) {
                None
            } else if !ctx.extradata.is_null() && ctx.extradata_size > 0 {
                let extra = std::slice::from_raw_parts(ctx.extradata, ctx.extradata_size as usize);
                if let Some(length_size) = nal_length_size_from_extradata(extra, config.codec) {
                    self.nal_length_size = length_size;
                }
                let annexb = parameter_sets_to_annexb(extra, config.codec);
                if !annexb.is_empty() {
                    if config.codec == VideoCodec::H264 {
                        log::info!(
                            "Cached H.264 SPS/PPS extradata: {} bytes (Annex-B). {}",
                            annexb.len(),
                            describe_h264_profile(&annexb),
                        );
                    } else {
                        log::info!(
                            "Cached H.265 VPS/SPS/PPS extradata: {} bytes (Annex-B)",
                            annexb.len(),
                        );
                    }
                    Some(annexb)
                } else {
                    log::warn!(
                        "{} extradata present but parameter-set conversion produced empty output",
                        config.codec,
                    );
                    None
                }
            } else {
                log::warn!(
                    "No {} extradata in codec context after init; IDR frames may lack parameter sets",
                    config.codec,
                );
                None
            }
        };

        log::info!(
            "FFmpeg encoder fully initialized: {} {}x{} @{}fps {}kbps",
            encoder_name,
            config.width,
            config.height,
            config.fps,
            config.bitrate_kbps,
        );

        Ok(())
    }
}

/// Normalize encoder extradata to Annex-B parameter sets for prepending to IDR keyframes.
/// H.273 colour primaries code point (from `codec_colorspace`) to the FFmpeg
/// enumerator (`AVCOL_PRI_*`, values equal the code points).
fn av_color_primaries(code: u8) -> ffi::AVColorPrimaries {
    match code {
        1 => ffi::AVColorPrimaries::AVCOL_PRI_BT709,
        6 => ffi::AVColorPrimaries::AVCOL_PRI_SMPTE170M,
        9 => ffi::AVColorPrimaries::AVCOL_PRI_BT2020,
        _ => {
            debug_assert!(false, "unexpected colour primaries code point {code}");
            ffi::AVColorPrimaries::AVCOL_PRI_UNSPECIFIED
        }
    }
}

/// H.273 transfer characteristics code point to `AVCOL_TRC_*`.
fn av_color_trc(code: u8) -> ffi::AVColorTransferCharacteristic {
    match code {
        1 => ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709,
        6 => ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE170M,
        14 => ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT2020_10,
        16 => ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084,
        _ => {
            debug_assert!(
                false,
                "unexpected transfer characteristics code point {code}"
            );
            ffi::AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED
        }
    }
}

/// H.273 matrix coefficients code point to `AVCOL_SPC_*`.
fn av_color_space(code: u8) -> ffi::AVColorSpace {
    match code {
        1 => ffi::AVColorSpace::AVCOL_SPC_BT709,
        6 => ffi::AVColorSpace::AVCOL_SPC_SMPTE170M,
        9 => ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL,
        _ => {
            debug_assert!(false, "unexpected matrix coefficients code point {code}");
            ffi::AVColorSpace::AVCOL_SPC_UNSPECIFIED
        }
    }
}

/// Whether `len` bytes hold `h` rows of `w` BGRA pixels, `stride` bytes
/// apart (the last row needs no padding).
fn bgra_buffer_fits(len: usize, stride: usize, w: libc::c_int, h: libc::c_int) -> bool {
    let (Ok(w), Ok(h)) = (usize::try_from(w), usize::try_from(h)) else {
        return false;
    };
    let row = w * 4;
    if w == 0 || h == 0 || stride < row {
        return false;
    }
    stride
        .checked_mul(h - 1)
        .and_then(|n| n.checked_add(row))
        .is_some_and(|needed| needed <= len)
}

/// Port of `avcodec_software_encode_device_t::apply_colorspace`
/// (Sunshine video.cpp:318-321): source table default, srcRange 0, destination
/// table from `software_format`, dstRange `range - 1` (1 full, 0 limited).
fn apply_colorspace(sws_ctx: *mut ffi::SwsContext, colorspace: &StreamColorspace) {
    let software_format = match software_format(colorspace) {
        SoftwareFormat::Smpte170m => ffi::SWS_CS_SMPTE170M,
        SoftwareFormat::Itu709 => ffi::SWS_CS_ITU709,
        SoftwareFormat::Bt2020 => ffi::SWS_CS_BT2020,
    };
    unsafe {
        ffi::sws_setColorspaceDetails(
            sws_ctx,
            ffi::sws_getCoefficients(ffi::SWS_CS_DEFAULT),
            0,
            ffi::sws_getCoefficients(software_format),
            colorspace.full_range as libc::c_int,
            0,
            1 << 16,
            1 << 16,
        );
    }
}

fn parameter_sets_to_annexb(extra: &[u8], codec: VideoCodec) -> Vec<u8> {
    match codec {
        VideoCodec::H264 => h264_avcc_extradata_to_annexb(extra),
        VideoCodec::H265 => h265_hvcc_extradata_to_annexb(extra),
        VideoCodec::AV1 => Vec::new(),
    }
}

fn codec_needs_parameter_sets(codec: VideoCodec) -> bool {
    matches!(codec, VideoCodec::H264 | VideoCodec::H265)
}

/// Handles two common H.264 extradata formats from FFmpeg encoders:
/// Annex-B and AVCC. AVCC is converted by replacing length prefixes with
/// `00 00 00 01` start codes.
fn h264_avcc_extradata_to_annexb(extra: &[u8]) -> Vec<u8> {
    if extra.is_empty() {
        return Vec::new();
    }

    if starts_with_annexb(extra) {
        log::debug!("H.264 extradata is already Annex-B, using SPS/PPS directly");
        return extract_sps_pps(extra, VideoCodec::H264);
    }

    if extra.len() < 7 || extra[0] != 1 {
        log::warn!(
            "H.264 extradata is neither Annex-B nor valid AVCC (first bytes: {:02x?})",
            &extra[..extra.len().min(8)]
        );
        return Vec::new();
    }

    let mut out = Vec::new();
    let annexb_start_code = &[0u8, 0, 0, 1];
    let mut pos = 5;

    if pos >= extra.len() {
        return out;
    }
    let num_sps = (extra[pos] & 0x1F) as usize;
    pos += 1;
    for _ in 0..num_sps {
        if pos + 2 > extra.len() {
            break;
        }
        let len = u16::from_be_bytes([extra[pos], extra[pos + 1]]) as usize;
        pos += 2;
        if pos + len > extra.len() {
            break;
        }
        out.extend_from_slice(annexb_start_code);
        out.extend_from_slice(&extra[pos..pos + len]);
        pos += len;
    }

    if pos >= extra.len() {
        return out;
    }
    let num_pps = extra[pos] as usize;
    pos += 1;
    for _ in 0..num_pps {
        if pos + 2 > extra.len() {
            break;
        }
        let len = u16::from_be_bytes([extra[pos], extra[pos + 1]]) as usize;
        pos += 2;
        if pos + len > extra.len() {
            break;
        }
        out.extend_from_slice(annexb_start_code);
        out.extend_from_slice(&extra[pos..pos + len]);
        pos += len;
    }

    out
}

/// Convert HEVCDecoderConfigurationRecord (`hvcC`) to Annex-B VPS/SPS/PPS.
fn h265_hvcc_extradata_to_annexb(extra: &[u8]) -> Vec<u8> {
    if extra.is_empty() {
        return Vec::new();
    }

    if starts_with_annexb(extra) {
        log::debug!("H.265 extradata is already Annex-B, extracting VPS/SPS/PPS");
        return extract_sps_pps(extra, VideoCodec::H265);
    }

    if extra.len() < 23 || extra[0] != 1 {
        log::warn!(
            "H.265 extradata is neither Annex-B nor valid hvcC (first bytes: {:02x?})",
            &extra[..extra.len().min(8)]
        );
        return Vec::new();
    }

    let mut out = Vec::new();
    let annexb_start_code = &[0u8, 0, 0, 1];
    let num_arrays = extra[22] as usize;
    let mut pos = 23;

    for _ in 0..num_arrays {
        if pos + 3 > extra.len() {
            break;
        }
        let nal_unit_type = extra[pos] & 0x3F;
        pos += 1;
        let num_nalus = u16::from_be_bytes([extra[pos], extra[pos + 1]]) as usize;
        pos += 2;

        for _ in 0..num_nalus {
            if pos + 2 > extra.len() {
                break;
            }
            let len = u16::from_be_bytes([extra[pos], extra[pos + 1]]) as usize;
            pos += 2;
            if pos + len > extra.len() {
                break;
            }
            if matches!(nal_unit_type, 32 | 33 | 34) {
                out.extend_from_slice(annexb_start_code);
                out.extend_from_slice(&extra[pos..pos + len]);
            }
            pos += len;
        }
    }

    out
}

fn starts_with_annexb(data: &[u8]) -> bool {
    (data.len() >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1)
        || (data.len() >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 1)
}

fn nal_length_size_from_extradata(extra: &[u8], codec: VideoCodec) -> Option<usize> {
    if starts_with_annexb(extra) {
        return None;
    }
    match codec {
        VideoCodec::H264 if extra.len() >= 5 && extra[0] == 1 => {
            Some(((extra[4] & 0x03) + 1) as usize)
        }
        VideoCodec::H265 if extra.len() >= 22 && extra[0] == 1 => {
            Some(((extra[21] & 0x03) + 1) as usize)
        }
        _ => None,
    }
}

fn length_prefixed_packet_to_annexb(data: &[u8], length_size: usize) -> Option<Vec<u8>> {
    if !(1..=4).contains(&length_size) || data.len() <= length_size {
        return None;
    }

    let mut pos = 0usize;
    let mut out = Vec::with_capacity(data.len() + 16);
    while pos + length_size <= data.len() {
        let mut len = 0usize;
        for byte in &data[pos..pos + length_size] {
            len = (len << 8) | (*byte as usize);
        }
        pos += length_size;
        if len == 0 || pos + len > data.len() {
            return None;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
    }

    if pos == data.len() && !out.is_empty() {
        Some(out)
    } else {
        None
    }
}

fn describe_h264_profile(annexb: &[u8]) -> String {
    if annexb.len() < 8 {
        return "Actual H264 profile: Unknown (SPS too short)".to_string();
    }
    let profile_idc = annexb[5];
    let constraints = annexb[6];
    let level_idc = annexb[7];
    let profile_name = match profile_idc {
        66 if constraints & 0xE0 == 0xE0 => "Constrained Baseline (CBP)",
        66 => "Baseline",
        77 => "Main",
        88 => "Extended",
        100 if constraints & 0x0C == 0x0C => "Constrained High",
        100 => "High",
        110 => "High 10",
        122 => "High 4:2:2",
        244 => "High 4:4:4",
        _ => "Unknown",
    };
    format!(
        "Actual H264 profile: {} (profile_idc={}, constraints=0x{:02x}, level={}.{})",
        profile_name,
        profile_idc,
        constraints,
        level_idc / 10,
        level_idc % 10,
    )
}

/// Find the byte offset in an Annex-B stream where the first actual coded slice NAL unit starts.
/// Returns Some(offset) if found, where everything before that offset constitutes the stream headers (VPS/SPS/PPS/SEI).
fn find_annexb_headers(data: &[u8], codec: VideoCodec) -> Option<usize> {
    if data.len() < 3 {
        return None;
    }
    let mut i = 0;
    while i + 3 <= data.len() {
        let mut start_code_len = 0;
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            start_code_len = 3;
        } else if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            start_code_len = 4;
        }

        if start_code_len > 0 {
            let nalu_start = i + start_code_len;
            if nalu_start < data.len() {
                match codec {
                    VideoCodec::H264 => {
                        let nalu_type = data[nalu_start] & 0x1F;
                        // H.264 slice NAL units: 1 to 5
                        if nalu_type >= 1 && nalu_type <= 5 {
                            return Some(i);
                        }
                    }
                    VideoCodec::H265 => {
                        let nalu_type = (data[nalu_start] >> 1) & 0x3F;
                        // H.265 coded slice NAL units: 0 to 21
                        if nalu_type <= 21 {
                            return Some(i);
                        }
                    }
                    _ => {}
                }
            }
            i += start_code_len;
        } else {
            i += 1;
        }
    }
    None
}

/// Check if the provided header bytes contain both SPS and PPS NAL units.
fn has_sps_pps(data: &[u8], codec: VideoCodec) -> bool {
    if data.len() < 3 {
        return false;
    }
    let mut has_sps = false;
    let mut has_pps = false;
    let mut i = 0;
    while i + 3 <= data.len() {
        let mut start_code_len = 0;
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            start_code_len = 3;
        } else if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            start_code_len = 4;
        }

        if start_code_len > 0 {
            let nalu_start = i + start_code_len;
            if nalu_start < data.len() {
                match codec {
                    VideoCodec::H264 => {
                        let nalu_type = data[nalu_start] & 0x1F;
                        if nalu_type == 7 {
                            has_sps = true;
                        } else if nalu_type == 8 {
                            has_pps = true;
                        }
                    }
                    VideoCodec::H265 => {
                        let nalu_type = (data[nalu_start] >> 1) & 0x3F;
                        if nalu_type == 33 {
                            has_sps = true;
                        } else if nalu_type == 34 {
                            has_pps = true;
                        }
                    }
                    _ => {}
                }
            }
            i += start_code_len;
        } else {
            i += 1;
        }
    }
    has_sps && has_pps
}

/// Extract only the SPS, PPS (and VPS for H.265) NAL units from the header data.
fn extract_sps_pps(data: &[u8], codec: VideoCodec) -> Vec<u8> {
    let mut extracted = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let mut start_code_len = 0;
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            start_code_len = 3;
        } else if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            start_code_len = 4;
        }

        if start_code_len > 0 {
            let nalu_start = i + start_code_len;
            let mut nalu_end = data.len();
            let mut next_i = nalu_start;
            while next_i + 3 <= data.len() {
                let is_next_start = data[next_i] == 0
                    && data[next_i + 1] == 0
                    && (data[next_i + 2] == 1
                        || (next_i + 4 <= data.len()
                            && data[next_i + 2] == 0
                            && data[next_i + 3] == 1));
                if is_next_start {
                    nalu_end = next_i;
                    break;
                }
                next_i += 1;
            }

            if nalu_start < data.len() {
                let is_header = match codec {
                    VideoCodec::H264 => {
                        let nalu_type = data[nalu_start] & 0x1F;
                        nalu_type == 7 || nalu_type == 8
                    }
                    VideoCodec::H265 => {
                        let nalu_type = (data[nalu_start] >> 1) & 0x3F;
                        nalu_type == 32 || nalu_type == 33 || nalu_type == 34
                    }
                    _ => false,
                };

                if is_header {
                    extracted.extend_from_slice(&data[i..nalu_end]);
                }
            }
            i = nalu_end;
        } else {
            i += 1;
        }
    }
    extracted
}

#[cfg(test)]
mod tests {
    #[test]
    fn bgra_frames_must_fit_their_buffer() {
        use super::bgra_buffer_fits;
        assert!(bgra_buffer_fits(1280 * 4 * 720, 1280 * 4, 1280, 720));
        // Padded rows; the last one needs no padding.
        assert!(bgra_buffer_fits(5184 * 719 + 5120, 5184, 1280, 720));
        assert!(!bgra_buffer_fits(5184 * 719 + 5119, 5184, 1280, 720));
        // Short buffer, short stride, empty or negative sizes, overflow.
        assert!(!bgra_buffer_fits(1280 * 4 * 720 - 1, 1280 * 4, 1280, 720));
        assert!(!bgra_buffer_fits(usize::MAX, 4000, 1280, 720));
        assert!(!bgra_buffer_fits(usize::MAX, 5120, 0, 720));
        assert!(!bgra_buffer_fits(usize::MAX, 5120, 1280, -1));
        assert!(!bgra_buffer_fits(usize::MAX, usize::MAX, 1280, 720));
    }

    use super::*;

    #[test]
    fn converts_h264_avcc_extradata_to_annexb() {
        let avcc = [
            1, 66, 0, 31, 0xff, 0xe1, 0, 3, 0x67, 0x42, 0x1f, 1, 0, 2, 0x68, 0xce,
        ];
        let annexb = parameter_sets_to_annexb(&avcc, VideoCodec::H264);
        assert_eq!(
            annexb,
            vec![0, 0, 0, 1, 0x67, 0x42, 0x1f, 0, 0, 0, 1, 0x68, 0xce]
        );
    }

    #[test]
    fn converts_h265_hvcc_extradata_to_annexb_parameter_sets() {
        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1;
        hvcc[21] = 0xfc | 3;
        hvcc[22] = 3;
        hvcc.extend_from_slice(&[0x80 | 32, 0, 1, 0, 2, 0x40, 0x01]);
        hvcc.extend_from_slice(&[0x80 | 33, 0, 1, 0, 2, 0x42, 0x01]);
        hvcc.extend_from_slice(&[0x80 | 34, 0, 1, 0, 2, 0x44, 0x01]);

        let annexb = parameter_sets_to_annexb(&hvcc, VideoCodec::H265);
        assert_eq!(
            annexb,
            vec![0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 1, 0x44, 0x01,]
        );
    }

    #[test]
    fn av1_does_not_use_parameter_set_cache() {
        assert!(!codec_needs_parameter_sets(VideoCodec::AV1));
        assert!(parameter_sets_to_annexb(&[1, 2, 3], VideoCodec::AV1).is_empty());
    }

    #[test]
    fn converts_length_prefixed_packets_to_annexb() {
        let packet = [0, 0, 0, 2, 0x65, 0x88, 0, 0, 0, 3, 0x41, 0x9a, 0xbc];
        let annexb = length_prefixed_packet_to_annexb(&packet, 4).unwrap();
        assert_eq!(
            annexb,
            vec![0, 0, 0, 1, 0x65, 0x88, 0, 0, 0, 1, 0x41, 0x9a, 0xbc]
        );
    }

    #[test]
    fn reads_nal_length_size_from_hvcc() {
        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1;
        hvcc[21] = 0xfc | 3;
        assert_eq!(
            nal_length_size_from_extradata(&hvcc, VideoCodec::H265),
            Some(4)
        );
    }

    #[test]
    fn h264_parameter_sets_required() {
        assert!(codec_needs_parameter_sets(VideoCodec::H264));
    }

    #[test]
    fn h265_parameter_sets_required() {
        assert!(codec_needs_parameter_sets(VideoCodec::H265));
    }

    #[test]
    fn av1_parameter_sets_not_required() {
        assert!(!codec_needs_parameter_sets(VideoCodec::AV1));
    }

    #[test]
    fn finds_h264_sps_pps() {
        // H.264 SPS (NAL type 7 = 0x67) + PPS (NAL type 8 = 0x68)
        let data = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1f, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x00, 0x00, // PPS
        ];
        assert!(has_sps_pps(&data, VideoCodec::H264));
        let extracted = extract_sps_pps(&data, VideoCodec::H264);
        assert_eq!(extracted.len(), 16); // 2 NALs × 8 bytes each
    }

    #[test]
    fn h264_sps_only_not_enough() {
        // Only SPS, no PPS - has_sps_pps should return false
        let data = [0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1f];
        assert!(!has_sps_pps(&data, VideoCodec::H264));
        // But extract_sps_pps should still extract the SPS
        let extracted = extract_sps_pps(&data, VideoCodec::H264);
        assert!(!extracted.is_empty());
    }

    #[test]
    fn finds_h265_vps_sps_pps() {
        // H.265 VPS (NAL type 32 = 0x40), SPS (33 = 0x42), PPS (34 = 0x44)
        let data = [
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, // VPS
            0x00, 0x00, 0x00, 0x01, 0x42, 0x01, // SPS
            0x00, 0x00, 0x00, 0x01, 0x44, 0x01, // PPS
        ];
        assert!(has_sps_pps(&data, VideoCodec::H265));
        let extracted = extract_sps_pps(&data, VideoCodec::H265);
        assert_eq!(extracted.len(), 18); // 3 NALs × 6 bytes each
    }

    #[test]
    fn h265_pps_only_extracted_but_no_sps_pps() {
        // Only PPS (NAL type 34 = 0x44) - has_sps_pps should return false
        let data = [0x00, 0x00, 0x00, 0x01, 0x44, 0x01];
        assert!(!has_sps_pps(&data, VideoCodec::H265));
        // But extract_sps_pps should still extract the PPS
        let extracted = extract_sps_pps(&data, VideoCodec::H265);
        assert!(!extracted.is_empty());
    }

    #[test]
    fn h265_extradata_to_annexb_empty_returns_empty() {
        assert!(h265_hvcc_extradata_to_annexb(&[]).is_empty());
    }

    #[test]
    fn h265_extradata_to_annexb_short_returns_empty() {
        assert!(h265_hvcc_extradata_to_annexb(&[0, 1, 2]).is_empty());
    }
}

impl VideoEncoder for FfmpegEncoder {
    fn initialize(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        if self.initialized {
            return Err(MediaError::EncoderInitFailed(
                "Encoder already initialized".into(),
            ));
        }

        // 4:4:4 here is H.264 only (NVENC high444p, libx264): another codec
        // is encoded 4:2:0 by the encoder it would have had without it.
        let without_444;
        let config = if config.yuv444 && config.codec != VideoCodec::H264 {
            log::warn!(
                "YUV 4:4:4 with {} is not available from FFmpeg's encoders; encoding 4:2:0",
                config.codec
            );
            without_444 = EncoderConfig {
                yuv444: false,
                ..config.clone()
            };
            &without_444
        } else {
            config
        };

        log::info!(
            "Initializing FFmpeg encoder: {}x{} {}fps {}kbps codec={} low_latency={}",
            config.width,
            config.height,
            config.fps,
            config.bitrate_kbps,
            config.codec,
            config.low_latency,
        );

        // Get the full list of encoder candidates to try.
        let mut candidates =
            Self::select_encoder_candidates(config.codec, config.preferred_hw, config.d3d11_device);
        if config.yuv444 {
            // Only NVENC (high444p) and libx264 (yuv444p) can produce H.264
            // 4:4:4 here; VAAPI/QSV/AMF are 4:2:0-only on current drivers.
            candidates.retain(|(_, hw)| matches!(hw, HwAccelType::Nvenc | HwAccelType::Software));
            log::info!("YUV 4:4:4: encoder candidates narrowed to {:?}", candidates);
        }
        if config.hardware_only {
            candidates.retain(|(_, hw)| *hw != HwAccelType::Software);
        }

        let mut last_err = MediaError::EncoderInitFailed("No encoders available".into());

        for (encoder_name, hw_type) in &candidates {
            let mut result = self.try_initialize_encoder(config, encoder_name, *hw_type, None);
            // VAAPI drivers without bitrate control reject CBR with EINVAL
            // ("Driver does not support CBR RC mode (supported modes: CQP)").
            // Constant QP still beats falling back to a software encoder.
            if *hw_type == HwAccelType::Vaapi
                && matches!(result, Err(MediaError::FfmpegError { code: -22, .. }))
            {
                let qp = vaapi_cqp_for_bitrate(config.bitrate_kbps);
                log::info!(
                    "'{}': driver refused CBR; retrying with constant QP {} (no bitrate control)",
                    encoder_name,
                    qp
                );
                result = self.try_initialize_encoder(config, encoder_name, *hw_type, Some(qp));
            }
            match result {
                Ok(()) => return Ok(()),
                Err(e) => {
                    log::warn!(
                        "Encoder '{}' ({:?}) failed to initialize: {}. Trying next candidate...",
                        encoder_name,
                        hw_type,
                        e
                    );
                    last_err = e;
                }
            }
        }

        Err(last_err)
    }

    fn encode(
        &mut self,
        buffer: &GpuBuffer,
        pts_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        if !self.initialized {
            return Err(MediaError::EncoderNotInitialized);
        }
        self.apply_amf_bitrate();

        #[cfg(target_os = "linux")]
        if let GpuBuffer::DmaBuf { .. } = buffer {
            return self.encode_dmabuf(buffer, pts_us);
        }

        let config = self.config.as_ref().unwrap();
        let info = self.info.as_ref().unwrap();
        let hw_type = info.hw_type;
        let use_hw = is_hw_encoder(hw_type);

        let send_frame: *mut ffi::AVFrame = match buffer {
            #[cfg(target_os = "windows")]
            GpuBuffer::D3D11Texture {
                texture,
                array_index,
            } => {
                if self.hw_frames_ctx.is_null() {
                    #[cfg(target_os = "windows")]
                    unsafe {
                        use windows::core::Interface;
                        use windows::Win32::Graphics::Direct3D11::{
                            ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
                            D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
                            D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
                        };

                        let device_ptr = config.d3d11_device.ok_or_else(|| {
                            MediaError::EncodeError("D3D11 device not available in config".into())
                        })? as *mut std::ffi::c_void;
                        let context_ptr = config.d3d11_context.ok_or_else(|| {
                            MediaError::EncodeError("D3D11 context not available in config".into())
                        })? as *mut std::ffi::c_void;

                        let device =
                            std::mem::ManuallyDrop::new(ID3D11Device::from_raw(device_ptr));
                        let context =
                            std::mem::ManuallyDrop::new(ID3D11DeviceContext::from_raw(context_ptr));
                        let src_tex =
                            std::mem::ManuallyDrop::new(ID3D11Texture2D::from_raw(*texture));

                        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                        (*src_tex).GetDesc(&mut src_desc);

                        let w = src_desc.Width as libc::c_int;
                        let h = src_desc.Height as libc::c_int;

                        let staging = if let Some(stg) = &self.staging_texture {
                            let mut stg_desc = D3D11_TEXTURE2D_DESC::default();
                            stg.GetDesc(&mut stg_desc);
                            if stg_desc.Width != src_desc.Width
                                || stg_desc.Height != src_desc.Height
                            {
                                let stg_desc_new = D3D11_TEXTURE2D_DESC {
                                    Width: src_desc.Width,
                                    Height: src_desc.Height,
                                    MipLevels: 1,
                                    ArraySize: 1,
                                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                                    SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                                        Count: 1,
                                        Quality: 0,
                                    },
                                    Usage: D3D11_USAGE_STAGING,
                                    BindFlags: 0,
                                    CPUAccessFlags: windows::Win32::Graphics::Direct3D11::D3D11_CPU_ACCESS_READ.0 as u32,
                                    MiscFlags: 0,
                                };
                                let mut stg_new = None;
                                (*device)
                                    .CreateTexture2D(&stg_desc_new, None, Some(&mut stg_new))
                                    .map_err(|e| {
                                        MediaError::EncodeError(format!(
                                            "CreateTexture2D staging failed: {e}"
                                        ))
                                    })?;
                                let stg_new = stg_new.unwrap();
                                self.staging_texture = Some(stg_new.clone());
                                stg_new
                            } else {
                                stg.clone()
                            }
                        } else {
                            let stg_desc_new = D3D11_TEXTURE2D_DESC {
                                Width: src_desc.Width,
                                Height: src_desc.Height,
                                MipLevels: 1,
                                ArraySize: 1,
                                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                Usage: D3D11_USAGE_STAGING,
                                BindFlags: 0,
                                CPUAccessFlags: windows::Win32::Graphics::Direct3D11::D3D11_CPU_ACCESS_READ.0 as u32,
                                MiscFlags: 0,
                            };
                            let mut stg_new = None;
                            (*device)
                                .CreateTexture2D(&stg_desc_new, None, Some(&mut stg_new))
                                .map_err(|e| {
                                    MediaError::EncodeError(format!(
                                        "CreateTexture2D staging failed: {e}"
                                    ))
                                })?;
                            let stg_new = stg_new.unwrap();
                            self.staging_texture = Some(stg_new.clone());
                            stg_new
                        };

                        let src_res = (*src_tex).cast::<ID3D11Resource>().map_err(|e| {
                            MediaError::EncodeError(format!(
                                "Cast src_tex to ID3D11Resource failed: {e}"
                            ))
                        })?;
                        let dst_res = staging.cast::<ID3D11Resource>().map_err(|e| {
                            MediaError::EncodeError(format!(
                                "Cast staging to ID3D11Resource failed: {e}"
                            ))
                        })?;

                        (*context).CopySubresourceRegion(
                            &dst_res,
                            0,
                            0,
                            0,
                            0,
                            &src_res,
                            *array_index,
                            None,
                        );
                        (*context).Flush();

                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                        (*context)
                            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                            .map_err(|e| {
                                MediaError::EncodeError(format!("Map staging failed: {e}"))
                            })?;

                        let src_stride = mapped.RowPitch as usize;
                        let src_ptr = mapped.pData as *const u8;

                        let sw_format = match hw_type {
                            HwAccelType::Nvenc => ffi::AVPixelFormat::AV_PIX_FMT_BGRA,
                            // As the encoder was opened (initialize()): the
                            // Windows software encoder got 4:2:0 frames for
                            // a 4:4:4 stream and encoded none of them.
                            HwAccelType::Software if config.yuv444 => {
                                ffi::AVPixelFormat::AV_PIX_FMT_YUV444P
                            }
                            HwAccelType::Software => ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                            _ => ffi::AVPixelFormat::AV_PIX_FMT_NV12,
                        };

                        let ret = ffi::av_frame_make_writable(self.sw_frame);
                        if ret < 0 {
                            ffi::av_frame_unref(self.sw_frame);
                            (*self.sw_frame).width = w;
                            (*self.sw_frame).height = h;
                            (*self.sw_frame).format = sw_format as libc::c_int;
                            let ret = ffi::av_frame_get_buffer(self.sw_frame, 32);
                            if ret < 0 {
                                (*context).Unmap(&dst_res, 0);
                                return Err(ff_err(ret));
                            }
                        }

                        if sw_format == ffi::AVPixelFormat::AV_PIX_FMT_BGRA {
                            let dst = (*self.sw_frame).data[0];
                            let dst_stride = (*self.sw_frame).linesize[0] as usize;
                            if src_stride == dst_stride {
                                ptr::copy_nonoverlapping(src_ptr, dst, src_stride * h as usize);
                            } else {
                                let w_bytes = w as usize * 4;
                                for row in 0..h as usize {
                                    ptr::copy_nonoverlapping(
                                        src_ptr.add(row * src_stride),
                                        dst.add(row * dst_stride),
                                        w_bytes,
                                    );
                                }
                            }
                        } else {
                            if self.sws_ctx.is_null() {
                                self.sws_ctx = ffi::sws_getContext(
                                    w,
                                    h,
                                    ffi::AVPixelFormat::AV_PIX_FMT_BGRA,
                                    w,
                                    h,
                                    sw_format,
                                    SWS_FAST_BILINEAR,
                                    ptr::null_mut(),
                                    ptr::null_mut(),
                                    ptr::null(),
                                );
                                if self.sws_ctx.is_null() {
                                    (*context).Unmap(&dst_res, 0);
                                    return Err(MediaError::EncodeError(
                                        "Failed to create SwsContext for BGRA→YUV/NV12".into(),
                                    ));
                                }
                                apply_colorspace(self.sws_ctx, &config.colorspace);
                            }

                            let src_data: [*const u8; 4] =
                                [src_ptr, ptr::null(), ptr::null(), ptr::null()];
                            let src_linesize: [libc::c_int; 4] =
                                [src_stride as libc::c_int, 0, 0, 0];

                            ffi::sws_scale(
                                self.sws_ctx,
                                src_data.as_ptr(),
                                src_linesize.as_ptr(),
                                0,
                                h,
                                (*self.sw_frame).data.as_ptr() as *const *mut u8,
                                (*self.sw_frame).linesize.as_ptr(),
                            );
                        }

                        (*context).Unmap(&dst_res, 0);

                        (*self.sw_frame).width = w;
                        (*self.sw_frame).height = h;
                        (*self.sw_frame).pts = pts_us as i64;
                    }

                    #[cfg(not(target_os = "windows"))]
                    {
                        return Err(MediaError::EncodeError(
                            "D3D11 zero-copy not supported on non-Windows".into(),
                        ));
                    }

                    self.sw_frame
                } else {
                    unsafe {
                        ffi::av_frame_unref(self.frame);
                        let ret = ffi::av_hwframe_get_buffer(self.hw_frames_ctx, self.frame, 0);
                        if ret < 0 {
                            log::error!("av_hwframe_get_buffer failed: {}", ret);
                            return Err(ff_err(ret));
                        }

                        let dst_tex_ptr = (*self.frame).data[0] as *mut std::ffi::c_void;
                        let dst_idx = (*self.frame).data[1] as u32;

                        use windows::core::Interface;
                        use windows::Win32::Graphics::Direct3D11::{
                            ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
                            ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
                            ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
                            ID3D11VideoProcessorOutputView, D3D11_TEX2D_ARRAY_VPOV,
                            D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_VIDEO_FRAME_FORMAT,
                            D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                            D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
                            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
                            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
                            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
                            D3D11_VIDEO_USAGE, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                            D3D11_VPIV_DIMENSION, D3D11_VPIV_DIMENSION_TEXTURE2D,
                            D3D11_VPOV_DIMENSION, D3D11_VPOV_DIMENSION_TEXTURE2D,
                            D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                        };
                        use windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL;

                        let context_ptr = config.d3d11_context.ok_or_else(|| {
                            MediaError::EncodeError("D3D11 context not available in config".into())
                        })? as *mut std::ffi::c_void;

                        let context =
                            std::mem::ManuallyDrop::new(ID3D11DeviceContext::from_raw(context_ptr));
                        let src_tex =
                            std::mem::ManuallyDrop::new(ID3D11Texture2D::from_raw(*texture));
                        let dst_tex =
                            std::mem::ManuallyDrop::new(ID3D11Texture2D::from_raw(dst_tex_ptr));

                        let res = (|| -> Result<(), MediaError> {
                            let mut src_desc =
                                windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default(
                                );
                            let mut dst_desc =
                                windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default(
                                );
                            (*src_tex).GetDesc(&mut src_desc);
                            (*dst_tex).GetDesc(&mut dst_desc);

                            static mut COPY_LOG_COUNT: u32 = 0;
                            COPY_LOG_COUNT += 1;
                            if COPY_LOG_COUNT == 1 || COPY_LOG_COUNT % 120 == 0 {
                                log::info!(
                                "D3D11 zero-copy textures (copy #{}): src={:?}x{:?} format={} ArraySize={} | dst={:?}x{:?} format={} ArraySize={} dst_idx={}",
                                COPY_LOG_COUNT,
                                src_desc.Width, src_desc.Height, src_desc.Format.0, src_desc.ArraySize,
                                dst_desc.Width, dst_desc.Height, dst_desc.Format.0, dst_desc.ArraySize,
                                dst_idx
                            );
                            }

                            if src_desc.Format == dst_desc.Format {
                                if let (Ok(src_res), Ok(dst_res)) = (
                                    (*src_tex).cast::<ID3D11Resource>(),
                                    (*dst_tex).cast::<ID3D11Resource>(),
                                ) {
                                    (*context).CopySubresourceRegion(
                                        &dst_res,
                                        dst_idx,
                                        0,
                                        0,
                                        0,
                                        &src_res,
                                        *array_index,
                                        None,
                                    );
                                    (*context).Flush();
                                } else {
                                    return Err(MediaError::EncodeError(
                                        "Failed to cast textures to ID3D11Resource".into(),
                                    ));
                                }
                            } else {
                                // Video Processor path
                                let device_ptr = config.d3d11_device.ok_or_else(|| {
                                    MediaError::EncodeError(
                                        "D3D11 device not available in config".into(),
                                    )
                                })?
                                    as *mut std::ffi::c_void;

                                // Our shaders first (d3d11_rgb_to_nv12.rs): the video
                                // processor below picks one pixel's colour per 2x2
                                // block, which smears thin coloured text. It stays as
                                // the way for what the shaders do not do (10-bit,
                                // BT.2020) and when they cannot be set up.
                                // LUNARIS_D3D11_VIDEO_PROCESSOR=1 asks for it.
                                let mut converted = false;
                                let shader_colorspace = match config.colorspace.colorspace {
                                    crate::colorspace::Colorspace::Rec601 => Some(false),
                                    crate::colorspace::Colorspace::Rec709 => Some(true),
                                    _ => None,
                                }
                                .filter(|_| config.colorspace.bit_depth == 8);
                                if let (false, Some(bt709)) =
                                    (self.rgb_to_nv12_off, shader_colorspace)
                                {
                                    if self.rgb_to_nv12.is_none() {
                                        if std::env::var_os("LUNARIS_D3D11_VIDEO_PROCESSOR")
                                            .is_some_and(|v| v == "1")
                                        {
                                            log::info!("BGRA to NV12 by the D3D11 video processor (LUNARIS_D3D11_VIDEO_PROCESSOR=1)");
                                            self.rgb_to_nv12_off = true;
                                        } else {
                                            let d3d_device = std::mem::ManuallyDrop::new(
                                                ID3D11Device::from_raw(device_ptr),
                                            );
                                            match super::d3d11_rgb_to_nv12::RgbToNv12::new(
                                                &d3d_device,
                                                bt709,
                                                config.colorspace.full_range,
                                            ) {
                                                Ok(converter) => {
                                                    log::info!(
                                                    "BGRA to NV12 by shaders with filtered colour ({}, {} range)",
                                                    if bt709 { "BT.709" } else { "BT.601" },
                                                    if config.colorspace.full_range { "full" } else { "limited" }
                                                );
                                                    self.rgb_to_nv12 = Some(converter);
                                                }
                                                Err(e) => {
                                                    log::warn!("BGRA to NV12 shaders not set up ({e}); using the D3D11 video processor");
                                                    self.rgb_to_nv12_off = true;
                                                }
                                            }
                                        }
                                    }
                                    if let Some(converter) = self.rgb_to_nv12.as_mut() {
                                        match converter
                                            .convert(&context, &src_tex, &dst_tex, dst_idx)
                                        {
                                            Ok(()) => {
                                                (*context).Flush();
                                                converted = true;
                                            }
                                            Err(e) => {
                                                log::warn!("BGRA to NV12 shaders cannot convert this frame ({e}); using the D3D11 video processor");
                                                self.rgb_to_nv12 = None;
                                                self.rgb_to_nv12_off = true;
                                            }
                                        }
                                    }
                                }
                                if converted {
                                    return Ok(());
                                }

                                if self.video_device.is_none() {
                                    let d3d_device = std::mem::ManuallyDrop::new(
                                        ID3D11Device::from_raw(device_ptr),
                                    );
                                    let v_device = (*d3d_device).cast::<ID3D11VideoDevice>().map_err(|e| {
                                    MediaError::EncodeError(format!("Cast ID3D11Device to ID3D11VideoDevice failed: {e}"))
                                })?;
                                    self.video_device = Some(v_device);
                                }
                                let video_device = self.video_device.as_ref().unwrap();

                                if self.video_context.is_none() {
                                    let v_context = (*context).cast::<ID3D11VideoContext>().map_err(|e| {
                                    MediaError::EncodeError(format!("Cast ID3D11DeviceContext to ID3D11VideoContext failed: {e}"))
                                })?;
                                    self.video_context = Some(v_context);
                                }
                                let video_context = self.video_context.as_ref().unwrap();

                                if self.video_processor.is_none() {
                                    let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                                        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                                        InputFrameRate: DXGI_RATIONAL {
                                            Numerator: config.fps,
                                            Denominator: 1,
                                        },
                                        InputWidth: config.width,
                                        InputHeight: config.height,
                                        OutputFrameRate: DXGI_RATIONAL {
                                            Numerator: config.fps,
                                            Denominator: 1,
                                        },
                                        OutputWidth: config.width,
                                        OutputHeight: config.height,
                                        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                                    };
                                    let enumerator = video_device
                                        .CreateVideoProcessorEnumerator(&desc)
                                        .map_err(|e| {
                                            MediaError::EncodeError(format!(
                                                "CreateVideoProcessorEnumerator failed: {e}"
                                            ))
                                        })?;
                                    let processor = video_device
                                        .CreateVideoProcessor(&enumerator, 0)
                                        .map_err(|e| {
                                            MediaError::EncodeError(format!(
                                                "CreateVideoProcessor failed: {e}"
                                            ))
                                        })?;
                                    // Same colourspace as the codec context tags (codec_ctx).
                                    super::set_video_processor_colorspace(
                                        video_context,
                                        &processor,
                                        &config.colorspace,
                                    );
                                    self.video_enumerator = Some(enumerator);
                                    self.video_processor = Some(processor);
                                }
                                let video_processor = self.video_processor.as_ref().unwrap();
                                let video_enumerator = self.video_enumerator.as_ref().unwrap();

                                let mut recreate_views = false;
                                if self.video_input_view.is_none()
                                    || self.cached_src_tex != *texture as usize
                                {
                                    recreate_views = true;
                                }
                                if self.video_output_view.is_none()
                                    || self.cached_dst_tex != dst_tex_ptr as usize
                                    || self.cached_dst_idx != dst_idx
                                {
                                    recreate_views = true;
                                }

                                if recreate_views {
                                    let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                                        FourCC: 0,
                                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                                            Texture2D: D3D11_TEX2D_VPIV {
                                                MipSlice: 0,
                                                ArraySlice: *array_index,
                                            },
                                        },
                                    };
                                    let in_res =
                                        (*src_tex).cast::<ID3D11Resource>().map_err(|e| {
                                            MediaError::EncodeError(format!(
                                                "Cast src_tex to ID3D11Resource failed: {e}"
                                            ))
                                        })?;
                                    let mut in_view = None;
                                    video_device
                                        .CreateVideoProcessorInputView(
                                            &in_res,
                                            video_enumerator,
                                            &input_desc,
                                            Some(&mut in_view),
                                        )
                                        .map_err(|e| {
                                            MediaError::EncodeError(format!(
                                                "CreateVideoProcessorInputView failed: {e}"
                                            ))
                                        })?;
                                    self.video_input_view = in_view;
                                    self.cached_src_tex = *texture as usize;

                                    let output_desc = if dst_desc.ArraySize > 1 {
                                        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                                            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                                            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                                                Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                                                    MipSlice: 0,
                                                    FirstArraySlice: dst_idx,
                                                    ArraySize: 1,
                                                },
                                            },
                                        }
                                    } else {
                                        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                                            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                                            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                                                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                                            },
                                        }
                                    };
                                    let out_res =
                                        (*dst_tex).cast::<ID3D11Resource>().map_err(|e| {
                                            MediaError::EncodeError(format!(
                                                "Cast dst_tex to ID3D11Resource failed: {e}"
                                            ))
                                        })?;
                                    let mut out_view = None;
                                    video_device
                                        .CreateVideoProcessorOutputView(
                                            &out_res,
                                            video_enumerator,
                                            &output_desc,
                                            Some(&mut out_view),
                                        )
                                        .map_err(|e| {
                                            MediaError::EncodeError(format!(
                                                "CreateVideoProcessorOutputView failed: {e}"
                                            ))
                                        })?;
                                    self.video_output_view = out_view;
                                    self.cached_dst_tex = dst_tex_ptr as usize;
                                    self.cached_dst_idx = dst_idx;
                                }

                                let input_view = self.video_input_view.as_ref().unwrap();
                                let output_view = self.video_output_view.as_ref().unwrap();

                                let mut stream = D3D11_VIDEO_PROCESSOR_STREAM::default();
                                stream.Enable = true.into();
                                stream.pInputSurface =
                                    std::mem::ManuallyDrop::new(Some(input_view.clone()));
                                let mut streams = [stream];

                                let blt = video_context.VideoProcessorBlt(
                                    video_processor,
                                    output_view,
                                    0,
                                    &streams,
                                );
                                // The stream holds a reference to the input
                                // view: released here, or one reference
                                // would leak per frame.
                                std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
                                blt.map_err(|e| {
                                    MediaError::EncodeError(format!(
                                        "VideoProcessorBlt failed: {e}"
                                    ))
                                })?;
                                (*context).Flush();
                            }
                            Ok(())
                        })();

                        res?;

                        (*self.frame).width = config.width as libc::c_int;
                        (*self.frame).height = config.height as libc::c_int;
                        self.frame
                    }
                }
            }

            // Zero copy on macOS (Sunshine nv12_zero_device.cpp): the
            // captured CVPixelBuffer goes to VideoToolbox as it is: data[3]
            // holds it (AV_PIX_FMT_VIDEOTOOLBOX) and buf[0] a retain of it, so
            // avcodec_send_frame takes a reference instead of a deep copy.
            #[cfg(target_os = "macos")]
            GpuBuffer::CVPixelBuffer { pixel_buffer } => {
                if self.hw_frames_ctx.is_null() {
                    return Err(MediaError::EncodeError(
                        "a CVPixelBuffer needs the VideoToolbox encoder (no hardware frames)"
                            .into(),
                    ));
                }
                unsafe extern "C" fn release_pixel_buffer(
                    _opaque: *mut libc::c_void,
                    data: *mut u8,
                ) {
                    if let Some(pb) =
                        std::ptr::NonNull::new(data as *mut objc2_core_video::CVPixelBuffer)
                    {
                        drop(objc2_core_foundation::CFRetained::from_raw(pb));
                    }
                }
                let pb =
                    std::ptr::NonNull::new(*pixel_buffer as *mut objc2_core_video::CVPixelBuffer)
                        .ok_or_else(|| MediaError::EncodeError("empty CVPixelBuffer".into()))?;
                unsafe {
                    ffi::av_frame_unref(self.frame);
                    // A retain owned by the AVBuffer, released when FFmpeg
                    // (and VideoToolbox) are done with the frame.
                    let held = objc2_core_foundation::CFRetained::into_raw(
                        objc2_core_foundation::CFRetained::retain(pb),
                    );
                    (*self.frame).buf[0] = ffi::av_buffer_create(
                        held.as_ptr() as *mut u8,
                        0,
                        Some(release_pixel_buffer),
                        ptr::null_mut(),
                        0,
                    );
                    if (*self.frame).buf[0].is_null() {
                        release_pixel_buffer(ptr::null_mut(), held.as_ptr() as *mut u8);
                        return Err(MediaError::EncodeError("av_buffer_create failed".into()));
                    }
                    (*self.frame).data[3] = pb.as_ptr() as *mut u8;
                    (*self.frame).format =
                        ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as libc::c_int;
                    (*self.frame).width = config.width as libc::c_int;
                    (*self.frame).height = config.height as libc::c_int;
                    (*self.frame).hw_frames_ctx = ffi::av_buffer_ref(self.hw_frames_ctx);
                }
                self.frame
            }

            #[cfg(target_os = "linux")]
            GpuBuffer::DmaBuf { .. } => {
                // Handled by `encode_dmabuf` before this match.
                return Err(MediaError::EncodeError(
                    "unexpected DMA-BUF in generic path".into(),
                ));
            }

            #[cfg(target_os = "linux")]
            GpuBuffer::CudaPointer {
                ptr,
                cuda_context,
                width,
                height,
                stride,
                format,
                ..
            } => {
                let copier = get_cuda_copier().ok_or_else(|| {
                    MediaError::EncodeError("CUDA driver library not loaded".into())
                })?;

                let src_y = *ptr as u64;
                let src_stride = *stride as usize;
                let h = *height as usize;

                if !use_hw {
                    unsafe {
                        let sw_format = ffi::AVPixelFormat::AV_PIX_FMT_YUV420P;
                        let ret = ffi::av_frame_make_writable(self.sw_frame);
                        if ret < 0 {
                            ffi::av_frame_unref(self.sw_frame);
                            (*self.sw_frame).width = *width as libc::c_int;
                            (*self.sw_frame).height = *height as libc::c_int;
                            (*self.sw_frame).format = sw_format as libc::c_int;
                            let ret = ffi::av_frame_get_buffer(self.sw_frame, 32);
                            if ret < 0 {
                                return Err(ff_err(ret));
                            }
                        }

                        let host_len = match format {
                            PixelFormat::BGRA => src_stride * h,
                            PixelFormat::NV12 => src_stride * h + src_stride * (h / 2),
                            PixelFormat::P010 => {
                                return Err(MediaError::EncodeError(
                                    "P010 CUDA software fallback not supported".into(),
                                ));
                            }
                        };

                        let mut old_ctx: *mut std::ffi::c_void = ptr::null_mut();
                        if *cuda_context != 0 {
                            (copier.cu_ctx_get_current)(&mut old_ctx);
                            let res =
                                (copier.cu_ctx_set_current)(*cuda_context as *mut std::ffi::c_void);
                            if res != 0 {
                                return Err(MediaError::EncodeError(format!(
                                    "cuCtxSetCurrent capture context failed: {}",
                                    res
                                )));
                            }
                        }
                        struct SoftwareCudaContextRestorer<'a> {
                            copier: &'a CudaCopier,
                            old_ctx: *mut std::ffi::c_void,
                            should_restore: bool,
                        }
                        impl<'a> Drop for SoftwareCudaContextRestorer<'a> {
                            fn drop(&mut self) {
                                if self.should_restore {
                                    unsafe {
                                        (self.copier.cu_ctx_set_current)(self.old_ctx);
                                    }
                                }
                            }
                        }
                        let _ctx_restorer = SoftwareCudaContextRestorer {
                            copier,
                            old_ctx,
                            should_restore: *cuda_context != 0,
                        };

                        let mut host_data = vec![0u8; host_len];
                        let res = (copier.cu_memcpy_dtoh)(
                            host_data.as_mut_ptr() as *mut libc::c_void,
                            src_y,
                            host_len,
                        );
                        if res != 0 {
                            return Err(MediaError::EncodeError(format!(
                                "cuMemcpyDtoH CUDA software fallback failed: {}",
                                res
                            )));
                        }

                        let (src_pix_fmt, src_data, src_linesize): (
                            ffi::AVPixelFormat,
                            [*const u8; 4],
                            [libc::c_int; 4],
                        ) = match format {
                            PixelFormat::BGRA => (
                                ffi::AVPixelFormat::AV_PIX_FMT_BGRA,
                                [host_data.as_ptr(), ptr::null(), ptr::null(), ptr::null()],
                                [src_stride as libc::c_int, 0, 0, 0],
                            ),
                            PixelFormat::NV12 => (
                                ffi::AVPixelFormat::AV_PIX_FMT_NV12,
                                [
                                    host_data.as_ptr(),
                                    host_data.as_ptr().add(src_stride * h),
                                    ptr::null(),
                                    ptr::null(),
                                ],
                                [src_stride as libc::c_int, src_stride as libc::c_int, 0, 0],
                            ),
                            PixelFormat::P010 => unreachable!(),
                        };

                        if self.sws_ctx.is_null() {
                            self.sws_ctx = ffi::sws_getContext(
                                *width as libc::c_int,
                                *height as libc::c_int,
                                src_pix_fmt,
                                *width as libc::c_int,
                                *height as libc::c_int,
                                sw_format,
                                SWS_FAST_BILINEAR,
                                ptr::null_mut(),
                                ptr::null_mut(),
                                ptr::null(),
                            );
                            if self.sws_ctx.is_null() {
                                return Err(MediaError::EncodeError(
                                    "Failed to create SwsContext for CUDA software fallback".into(),
                                ));
                            }
                            apply_colorspace(self.sws_ctx, &config.colorspace);
                            log::info!(
                                "Created CUDA software fallback SwsContext {:?}->{:?} {}x{}",
                                src_pix_fmt,
                                sw_format,
                                width,
                                height
                            );
                        }

                        ffi::sws_scale(
                            self.sws_ctx,
                            src_data.as_ptr(),
                            src_linesize.as_ptr(),
                            0,
                            *height as libc::c_int,
                            (*self.sw_frame).data.as_ptr() as *const *mut u8,
                            (*self.sw_frame).linesize.as_ptr(),
                        );
                        (*self.sw_frame).width = *width as libc::c_int;
                        (*self.sw_frame).height = *height as libc::c_int;
                    }

                    self.sw_frame
                } else {
                    unsafe {
                        // Extract FFmpeg's CUDA context
                        if self.hw_device_ctx.is_null() {
                            return Err(MediaError::EncodeError("hw_device_ctx is null".into()));
                        }
                        let buffer_ref = self.hw_device_ctx as *mut ffi::AVBufferRef;
                        if buffer_ref.is_null() || (*buffer_ref).data.is_null() {
                            return Err(MediaError::EncodeError(
                                "hw_device_ctx data is null".into(),
                            ));
                        }
                        let device_ctx = (*buffer_ref).data as *mut ffi::AVHWDeviceContext;
                        if device_ctx.is_null() || (*device_ctx).hwctx.is_null() {
                            return Err(MediaError::EncodeError("hwctx is null".into()));
                        }
                        let ffmpeg_ctx = *((*device_ctx).hwctx as *mut *mut std::ffi::c_void);
                        if ffmpeg_ctx.is_null() {
                            return Err(MediaError::EncodeError("ffmpeg_ctx is null".into()));
                        }

                        // Save current context, and set FFmpeg's context as current
                        let mut old_ctx: *mut std::ffi::c_void = std::ptr::null_mut();
                        (copier.cu_ctx_get_current)(&mut old_ctx);
                        let res = (copier.cu_ctx_set_current)(ffmpeg_ctx);
                        if res != 0 {
                            return Err(MediaError::EncodeError(format!(
                                "cuCtxSetCurrent failed: {}",
                                res
                            )));
                        }

                        // Use RAII to restore context on scope exit
                        struct ContextRestorer<'a> {
                            copier: &'a CudaCopier,
                            old_ctx: *mut std::ffi::c_void,
                        }
                        impl<'a> Drop for ContextRestorer<'a> {
                            fn drop(&mut self) {
                                unsafe {
                                    (self.copier.cu_ctx_set_current)(self.old_ctx);
                                }
                            }
                        }
                        let _restorer = ContextRestorer { copier, old_ctx };

                        ffi::av_frame_unref(self.frame);
                        let ret = ffi::av_hwframe_get_buffer(self.hw_frames_ctx, self.frame, 0);
                        if ret < 0 {
                            log::error!("av_hwframe_get_buffer failed: {}", ret);
                            return Err(ff_err(ret));
                        }

                        let dst_y = (*self.frame).data[0] as u64;
                        let dst_stride_y = (*self.frame).linesize[0] as usize;

                        if *format == PixelFormat::BGRA {
                            if src_stride == dst_stride_y {
                                let res = (copier.cu_memcpy_dtod)(dst_y, src_y, src_stride * h);
                                if res != 0 {
                                    return Err(MediaError::EncodeError(format!(
                                        "cuMemcpyDtoD BGRA plane failed: {}",
                                        res
                                    )));
                                }
                            } else {
                                let w_bytes = *width as usize * 4;
                                for row in 0..h {
                                    let src_row = src_y + (row * src_stride) as u64;
                                    let dst_row = dst_y + (row * dst_stride_y) as u64;
                                    let res = (copier.cu_memcpy_dtod)(dst_row, src_row, w_bytes);
                                    if res != 0 {
                                        return Err(MediaError::EncodeError(format!(
                                            "cuMemcpyDtoD BGRA row {} failed: {}",
                                            row, res
                                        )));
                                    }
                                }
                            }
                        } else {
                            let src_uv = src_y + (src_stride as u64 * h as u64);
                            let dst_uv = (*self.frame).data[1] as u64;
                            let dst_stride_uv = (*self.frame).linesize[1] as usize;
                            let w = *width as usize;

                            if src_stride == dst_stride_y && src_stride == dst_stride_uv {
                                let res = (copier.cu_memcpy_dtod)(dst_y, src_y, src_stride * h);
                                if res != 0 {
                                    return Err(MediaError::EncodeError(format!(
                                        "cuMemcpyDtoD Y plane failed: {}",
                                        res
                                    )));
                                }
                                let res =
                                    (copier.cu_memcpy_dtod)(dst_uv, src_uv, src_stride * (h / 2));
                                if res != 0 {
                                    return Err(MediaError::EncodeError(format!(
                                        "cuMemcpyDtoD UV plane failed: {}",
                                        res
                                    )));
                                }
                            } else {
                                for row in 0..h {
                                    let src_row = src_y + (row * src_stride) as u64;
                                    let dst_row = dst_y + (row * dst_stride_y) as u64;
                                    let res = (copier.cu_memcpy_dtod)(dst_row, src_row, w);
                                    if res != 0 {
                                        return Err(MediaError::EncodeError(format!(
                                            "cuMemcpyDtoD Y row {} failed: {}",
                                            row, res
                                        )));
                                    }
                                }
                                for row in 0..(h / 2) {
                                    let src_row = src_uv + (row * src_stride) as u64;
                                    let dst_row = dst_uv + (row * dst_stride_uv) as u64;
                                    let res = (copier.cu_memcpy_dtod)(dst_row, src_row, w);
                                    if res != 0 {
                                        return Err(MediaError::EncodeError(format!(
                                            "cuMemcpyDtoD UV row {} failed: {}",
                                            row, res
                                        )));
                                    }
                                }
                            }
                        }
                    }
                    self.frame
                }
            }

            GpuBuffer::CpuBuffer {
                data,
                stride,
                format,
                width,
                height,
            } => {
                let w = *width as libc::c_int;
                let h = *height as libc::c_int;
                let src_stride = *stride as usize;
                // The encoder (and its HW frame pool) is sized from the
                // config; captures may arrive at the monitor's native size
                // (e.g. PipeWire), in which case swscale also rescales.
                let dst_w = config.width as libc::c_int;
                let dst_h = config.height as libc::c_int;
                let needs_scale = (w, h) != (dst_w, dst_h);

                let sw_format = match hw_type {
                    HwAccelType::Nvenc => ffi::AVPixelFormat::AV_PIX_FMT_BGRA,
                    HwAccelType::Software if config.yuv444 => {
                        ffi::AVPixelFormat::AV_PIX_FMT_YUV444P
                    }
                    HwAccelType::Software => ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                    _ => ffi::AVPixelFormat::AV_PIX_FMT_NV12,
                };
                unsafe {
                    let ret = ffi::av_frame_make_writable(self.sw_frame);
                    if ret < 0
                        || (*self.sw_frame).width != dst_w
                        || (*self.sw_frame).height != dst_h
                        || (*self.sw_frame).format != sw_format as libc::c_int
                    {
                        ffi::av_frame_unref(self.sw_frame);
                        (*self.sw_frame).width = dst_w;
                        (*self.sw_frame).height = dst_h;
                        (*self.sw_frame).format = sw_format as libc::c_int;
                        let ret = ffi::av_frame_get_buffer(self.sw_frame, 32);
                        if ret < 0 {
                            return Err(ff_err(ret));
                        }
                    }
                }

                match format {
                    PixelFormat::NV12 if needs_scale => {
                        return Err(MediaError::EncodeError(format!(
                            "NV12 frame {}x{} does not match encoder size {}x{}",
                            w, h, dst_w, dst_h
                        )));
                    }
                    PixelFormat::NV12 => unsafe {
                        let y_dst = (*self.sw_frame).data[0];
                        let y_dst_stride = (*self.sw_frame).linesize[0] as usize;

                        for row in 0..h as usize {
                            let src_offset = row * src_stride;
                            let dst_offset = row * y_dst_stride;
                            let copy_len = w as usize;
                            if src_offset + copy_len <= data.len() {
                                ptr::copy_nonoverlapping(
                                    data.as_ptr().add(src_offset),
                                    y_dst.add(dst_offset),
                                    copy_len,
                                );
                            }
                        }

                        let uv_dst = (*self.sw_frame).data[1];
                        let uv_dst_stride = (*self.sw_frame).linesize[1] as usize;
                        let uv_h = (h / 2) as usize;
                        let y_plane_size = h as usize * src_stride;

                        for row in 0..uv_h {
                            let src_offset = y_plane_size + row * src_stride;
                            let dst_offset = row * uv_dst_stride;
                            let copy_len = w as usize;
                            if src_offset + copy_len <= data.len() {
                                ptr::copy_nonoverlapping(
                                    data.as_ptr().add(src_offset),
                                    uv_dst.add(dst_offset),
                                    copy_len,
                                );
                            }
                        }
                    },
                    PixelFormat::BGRA => {
                        // Every path below reads `h` rows of `w` pixels,
                        // `src_stride` apart: the buffer must hold them.
                        if !bgra_buffer_fits(data.len(), src_stride, w, h) {
                            return Err(MediaError::EncodeError(format!(
                                "BGRA frame {}x{} (stride {}) does not fit its {} bytes",
                                w,
                                h,
                                src_stride,
                                data.len()
                            )));
                        }
                        if sw_format == ffi::AVPixelFormat::AV_PIX_FMT_BGRA && !needs_scale {
                            unsafe {
                                let dst = (*self.sw_frame).data[0];
                                let dst_stride = (*self.sw_frame).linesize[0] as usize;
                                if src_stride == dst_stride && data.len() >= src_stride * h as usize
                                {
                                    ptr::copy_nonoverlapping(
                                        data.as_ptr(),
                                        dst,
                                        src_stride * h as usize,
                                    );
                                } else {
                                    let w_bytes = w as usize * 4;
                                    for row in 0..h as usize {
                                        ptr::copy_nonoverlapping(
                                            data.as_ptr().add(row * src_stride),
                                            dst.add(row * dst_stride),
                                            w_bytes,
                                        );
                                    }
                                }
                            }
                        } else {
                            let key = (w, h, sw_format as libc::c_int);
                            if !self.sws_ctx.is_null() && self.sws_key != key {
                                unsafe { ffi::sws_freeContext(self.sws_ctx) };
                                self.sws_ctx = ptr::null_mut();
                            }
                            if self.sws_ctx.is_null() {
                                self.sws_key = key;
                                self.sws_ctx = unsafe {
                                    ffi::sws_getContext(
                                        w,
                                        h,
                                        ffi::AVPixelFormat::AV_PIX_FMT_BGRA,
                                        dst_w,
                                        dst_h,
                                        sw_format,
                                        SWS_FAST_BILINEAR,
                                        ptr::null_mut(),
                                        ptr::null_mut(),
                                        ptr::null(),
                                    )
                                };
                                if self.sws_ctx.is_null() {
                                    return Err(MediaError::EncodeError(
                                        "Failed to create SwsContext for BGRA→NV12".into(),
                                    ));
                                }
                                apply_colorspace(self.sws_ctx, &config.colorspace);
                                log::info!(
                                    "Created SIMD SwsContext for BGRA→{:?} {}x{} with {} colorspace ({} range)",
                                    sw_format,
                                    w,
                                    h,
                                    config.colorspace.colorspace.label(),
                                    if config.colorspace.full_range { "full" } else { "limited" }
                                );
                            }

                            let src_data: [*const u8; 4] =
                                [data.as_ptr(), ptr::null(), ptr::null(), ptr::null()];
                            let src_linesize: [libc::c_int; 4] =
                                [(src_stride) as libc::c_int, 0, 0, 0];

                            unsafe {
                                ffi::sws_scale(
                                    self.sws_ctx,
                                    src_data.as_ptr(),
                                    src_linesize.as_ptr(),
                                    0,
                                    h,
                                    (*self.sw_frame).data.as_ptr() as *const *mut u8,
                                    (*self.sw_frame).linesize.as_ptr(),
                                );
                            }
                        }
                    }
                    PixelFormat::P010 => {
                        log::warn!("P010 pixel format not yet supported for encoding");
                        return Err(MediaError::EncodeError(
                            "P010 pixel format not supported".into(),
                        ));
                    }
                }

                if use_hw && !self.hw_frames_ctx.is_null() {
                    unsafe {
                        ffi::av_frame_unref(self.frame);

                        let ret = ffi::av_hwframe_get_buffer(self.hw_frames_ctx, self.frame, 0);
                        if ret < 0 {
                            log::error!("av_hwframe_get_buffer failed: {}", ret);
                            return Err(ff_err(ret));
                        }

                        let ret = ffi::av_hwframe_transfer_data(self.frame, self.sw_frame, 0);
                        if ret < 0 {
                            log::error!("av_hwframe_transfer_data failed: {}", ret);
                            return Err(ff_err(ret));
                        }

                        (*self.frame).width = dst_w;
                        (*self.frame).height = dst_h;
                    }
                    self.frame
                } else {
                    self.sw_frame
                }
            }

            #[allow(unreachable_patterns)]
            _ => {
                log::error!("Unsupported GpuBuffer variant for encoding");
                return Err(MediaError::EncodeError(
                    "Unsupported buffer type for this platform".into(),
                ));
            }
        };

        self.submit_frame(send_frame, pts_us)
    }

    fn request_keyframe(&mut self) {
        log::debug!("Keyframe requested for next frame");
        self.force_keyframe = true;
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), MediaError> {
        if !self.initialized {
            return Err(MediaError::EncoderNotInitialized);
        }

        log::debug!("Setting bitrate to {} kbps", bitrate_kbps);

        // FFmpeg's AMF encoders read the bitrate only when they are opened
        // (libavcodec/amfenc_h264.c:378-389, amfenc_hevc.c:388-399, FFmpeg
        // 8.1): writing the codec context changed nothing (measured: ten key
        // frames in two minutes at an unchanged output bitrate). So the
        // encoder is opened again with the new bitrate, as for VAAPI below,
        // at the start of the next frame (`apply_amf_bitrate`), and not for
        // every small step of the client's estimate: each opening starts
        // with a key frame.
        if self.info.as_ref().map(|i| i.hw_type) == Some(HwAccelType::Amf) {
            let current = self.config.as_ref().map(|c| c.bitrate_kbps).unwrap_or(bitrate_kbps);
            self.amf_bitrate_pending = (bitrate_kbps != current).then_some(bitrate_kbps);
            return Ok(());
        }

        // FFmpeg's VAAPI encoders fix the rate control when they are opened
        // (libavcodec/vaapi_encode.c `vaapi_encode_init_rate_control`, FFmpeg
        // 8.1: `rc_params.bits_per_second` and `fr_params.framerate` are
        // built once from the codec context and sent as global parameters),
        // so writing the codec context below changed nothing. Open the
        // encoder again with the new bitrate; capture keeps running, and the
        // new session starts with an IDR frame.
        if self.info.as_ref().map(|i| i.hw_type) == Some(HwAccelType::Vaapi) {
            if self.config.as_ref().map(|c| c.bitrate_kbps) == Some(bitrate_kbps) {
                return Ok(());
            }
            return self.reopen(|config| config.bitrate_kbps = bitrate_kbps);
        }

        unsafe {
            let bitrate = (bitrate_kbps as i64) * 1000;
            (*self.codec_ctx).bit_rate = bitrate;
            let is_svt_av1 = self
                .info
                .as_ref()
                .map(|info| info.name == "libsvtav1")
                .unwrap_or(false);
            (*self.codec_ctx).rc_max_rate = if is_svt_av1 {
                0 // SVT-AV1 2.x only accepts a max bitrate in CRF mode
            } else {
                bitrate
            };
            // Use 1 second of video data as buffer size (same as initial encoder setup).
            // The old formula `(bitrate * 2) / fps` was far too small and caused
            // NVENC to produce corrupted output after bitrate changes.
            (*self.codec_ctx).rc_buffer_size = if is_svt_av1 {
                bitrate.saturating_mul(2).min(libc::c_int::MAX as i64) as libc::c_int
            } else {
                bitrate.min(libc::c_int::MAX as i64) as libc::c_int
            };
        }

        if let Some(config) = &mut self.config {
            config.bitrate_kbps = bitrate_kbps;
        }

        // Force a keyframe after bitrate change so the decoder can recover cleanly
        self.force_keyframe = true;

        Ok(())
    }

    fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        if !self.initialized {
            return Err(MediaError::EncoderNotInitialized);
        }
        let fps = fps.max(1);
        // VAAPI: the frame rate of the rate control is fixed at open as well
        // (see `set_bitrate`); with the old rate the encoder kept its budget
        // per frame, so the bitrate followed the frame rate (measured with
        // h264_vaapi: 30 -> 60 fps doubled it).
        if self.info.as_ref().map(|i| i.hw_type) == Some(HwAccelType::Vaapi) {
            if self.config.as_ref().map(|c| c.fps) == Some(fps) {
                return Ok(());
            }
            return self.reopen(|config| config.fps = fps);
        }
        if let Some(config) = &mut self.config {
            config.fps = fps;
            if config.keyframe_interval == 0 {
                unsafe {
                    (*self.codec_ctx).gop_size = (fps * 2) as libc::c_int;
                    (*self.codec_ctx).keyint_min = fps as libc::c_int;
                }
            }
        }
        unsafe {
            (*self.codec_ctx).time_base = ffi::AVRational {
                num: 1,
                den: fps as libc::c_int,
            };
            (*self.codec_ctx).framerate = ffi::AVRational {
                num: fps as libc::c_int,
                den: 1,
            };
        }
        self.force_keyframe = true;
        log::debug!("FFmpeg target FPS updated to {}", fps);
        Ok(())
    }

    fn yuv444(&self) -> bool {
        self.config.as_ref().is_some_and(|config| config.yuv444)
    }

    fn encoder_info(&self) -> EncoderInfo {
        self.info.clone().unwrap_or(EncoderInfo {
            name: "uninitialized".to_string(),
            hw_type: HwAccelType::Software,
            supported_codecs: vec![],
        })
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        if !self.initialized {
            return Ok(vec![]);
        }

        log::debug!("Flushing encoder (sending NULL frame)");

        let config = self.config.as_ref().unwrap();

        // SAFETY: Sending a null frame signals end-of-stream to the encoder.
        // The codec context is valid because we checked `initialized`.
        let ret = unsafe { ffi::avcodec_send_frame(self.codec_ctx, ptr::null()) };
        if ret < 0 && ret != ffi::AVERROR_EOF {
            log::warn!("avcodec_send_frame(NULL) returned {}", ret);
            // Some encoders return AVERROR_EOF if already flushed; not fatal.
        }

        // Drain all remaining packets (flush does not need SPS/PPS prepend).
        let result = self.drain_packets(config.codec, config.fps, false);

        log::debug!(
            "Flush complete: {} packets drained",
            result.as_ref().map(|v| v.len()).unwrap_or(0),
        );

        result
    }

    fn shutdown(&mut self) {
        if !self.initialized {
            return;
        }

        log::info!("Shutting down FFmpeg encoder");

        // SAFETY: All pointers below were set during initialize() and are
        // either valid or null. FFmpeg's free functions are null-safe
        // (they check internally), and we null them out after freeing to
        // prevent double-free.
        // The VPP converter borrows FFmpeg's VADisplay: release it first.
        #[cfg(target_os = "linux")]
        {
            self.vaapi_dmabuf = None;
            self.dmabuf_readback = None;
            self.dmabuf_zero_copy_failed = false;
            self.dmabuf_gpu_copy_failed = false;
        }

        unsafe {
            if !self.codec_ctx.is_null() {
                ffi::avcodec_free_context(&mut self.codec_ctx);
                self.codec_ctx = ptr::null_mut();
            }

            if !self.hw_frames_ctx.is_null() {
                ffi::av_buffer_unref(&mut self.hw_frames_ctx);
                self.hw_frames_ctx = ptr::null_mut();
            }

            if !self.hw_device_ctx.is_null() {
                ffi::av_buffer_unref(&mut self.hw_device_ctx);
                self.hw_device_ctx = ptr::null_mut();
            }

            if !self.frame.is_null() {
                ffi::av_frame_free(&mut self.frame);
                self.frame = ptr::null_mut();
            }

            if !self.sw_frame.is_null() {
                ffi::av_frame_free(&mut self.sw_frame);
                self.sw_frame = ptr::null_mut();
            }

            if !self.packet.is_null() {
                ffi::av_packet_free(&mut self.packet);
                self.packet = ptr::null_mut();
            }

            if !self.sws_ctx.is_null() {
                ffi::sws_freeContext(self.sws_ctx);
                self.sws_ctx = ptr::null_mut();
            }
            self.sws_key = (0, 0, -1);
        }

        self.initialized = false;
        self.config = None;
        self.info = None;
        self.frame_count = 0;
        self.force_keyframe = false;
        #[cfg(target_os = "windows")]
        {
            self.video_device = None;
            self.video_context = None;
            self.video_processor = None;
            self.video_enumerator = None;
            self.video_input_view = None;
            self.video_output_view = None;
            self.rgb_to_nv12 = None;
            self.rgb_to_nv12_off = false;
            self.cached_src_tex = 0;
            self.cached_dst_tex = 0;
            self.cached_dst_idx = 0;
        }

        log::info!("FFmpeg encoder shut down successfully");
    }
}

/// How long an AMF encoder runs between two openings for a new bitrate.
const AMF_REOPEN_SPACING: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether an AMF encoder at `current` kbps is opened again for `wanted`:
/// a change of a fifth or more (a step of the client's estimate is a few per
/// cent), or any change to or from a rate under 4 Mbit/s (a congested path),
/// and not sooner than `AMF_REOPEN_SPACING` after the last opening.
fn amf_reopens_for(current: u32, wanted: u32, since_last: Option<std::time::Duration>) -> bool {
    if current == wanted || since_last.is_some_and(|t| t < AMF_REOPEN_SPACING) {
        return false;
    }
    let change = (wanted as f64 - current as f64).abs() / current.max(1) as f64;
    change >= 0.2 || (current.min(wanted) < 4_000 && change >= 0.1)
}

impl FfmpegEncoder {
    /// Opens an AMF encoder again with the bitrate `set_bitrate` left
    /// waiting, when `amf_reopens_for` says so; otherwise it waits on.
    fn apply_amf_bitrate(&mut self) {
        let Some(wanted) = self.amf_bitrate_pending else {
            return;
        };
        let current = self.config.as_ref().map(|c| c.bitrate_kbps).unwrap_or(wanted);
        if current == wanted {
            self.amf_bitrate_pending = None;
            return;
        }
        if !amf_reopens_for(current, wanted, self.amf_reopened_at.map(|t| t.elapsed())) {
            return;
        }
        self.amf_bitrate_pending = None;
        self.amf_reopened_at = Some(std::time::Instant::now());
        if let Err(e) = self.reopen(|config| config.bitrate_kbps = wanted) {
            log::warn!("AMF encoder could not be opened again at {} kbps: {}", wanted, e);
        }
    }

    /// Closes the encoder and opens it again with a changed configuration,
    /// for settings an open encoder does not take. When the changed
    /// configuration cannot be opened the previous one is restored.
    fn reopen(&mut self, change: impl FnOnce(&mut EncoderConfig)) -> Result<(), MediaError> {
        let Some(previous) = self.config.clone() else {
            return Err(MediaError::EncoderNotInitialized);
        };
        let mut config = previous.clone();
        change(&mut config);
        let started = std::time::Instant::now();
        self.shutdown();
        let result = match self.initialize(&config) {
            Ok(()) => Ok(()),
            Err(e) => {
                log::warn!("Encoder could not be reopened with the new settings ({}); restoring the previous ones", e);
                self.shutdown();
                self.initialize(&previous).and(Err(e))
            }
        };
        log::info!(
            "Encoder reopened in {:.1} ms ({} fps, {} kbps)",
            started.elapsed().as_secs_f64() * 1000.0,
            self.config.as_ref().map(|c| c.fps).unwrap_or(0),
            self.config.as_ref().map(|c| c.bitrate_kbps).unwrap_or(0),
        );
        result
    }

    /// Stamp, send and drain one frame (shared tail of all encode paths).
    fn submit_frame(
        &mut self,
        send_frame: *mut ffi::AVFrame,
        pts_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        let config = self.config.as_ref().unwrap();
        let codec = config.codec;
        let fps = config.fps;

        // Set PTS and colorspace characteristics.
        unsafe {
            (*send_frame).pts = self.frame_count as i64;
            // Port of Sunshine video.cpp:2311-2314: copied from the codec context.
            (*send_frame).color_range = (*self.codec_ctx).color_range;
            (*send_frame).color_primaries = (*self.codec_ctx).color_primaries;
            (*send_frame).color_trc = (*self.codec_ctx).color_trc;
            (*send_frame).colorspace = (*self.codec_ctx).colorspace;
        }

        // Force keyframe if requested.
        if self.force_keyframe {
            unsafe {
                (*send_frame).pict_type = ffi::AVPictureType::AV_PICTURE_TYPE_I;
                (*send_frame).flags |= ffi::AV_FRAME_FLAG_KEY as libc::c_int;
            }
            log::debug!("Forcing keyframe at frame #{}", self.frame_count);
        } else {
            unsafe {
                (*send_frame).pict_type = ffi::AVPictureType::AV_PICTURE_TYPE_NONE;
                (*send_frame).flags &= !(ffi::AV_FRAME_FLAG_KEY as libc::c_int);
            }
        }

        // Send the frame to the encoder.
        let ret = unsafe { ffi::avcodec_send_frame(self.codec_ctx, send_frame) };
        if ret < 0 {
            log::error!(
                "avcodec_send_frame failed at frame #{}: {}",
                self.frame_count,
                ret
            );
            unsafe {
                ffi::av_frame_unref(self.frame);
                ffi::av_frame_unref(self.sw_frame);
            }
            return Err(ff_err(ret));
        }

        // Drain output packets, prepending SPS/PPS to any IDR keyframes.
        let result = self.drain_packets(codec, fps, true);

        // Clean up frame state for this iteration.
        unsafe {
            ffi::av_frame_unref(self.frame);
            ffi::av_frame_unref(self.sw_frame);
        }

        self.frame_count += 1;
        self.force_keyframe = false;

        log::trace!(
            "Encoded frame #{} pts={}us -> {} packets",
            self.frame_count - 1,
            pts_us,
            result.as_ref().map(|v| v.len()).unwrap_or(0),
        );

        result
    }

    /// Encode a DMA-BUF frame.
    ///
    /// VAAPI: import the buffer as a VA surface and colour-convert/scale it
    /// into an NV12 pool surface with VPP — zero-copy, all on the GPU.
    /// If VA-API cannot import the buffer (some Intel scan-out buffers),
    /// EGL draws it into a VA-allocated RGB surface first — still on the GPU.
    /// Other encoders (or if both fail): EGL readback into a CPU buffer.
    #[cfg(target_os = "linux")]
    fn encode_dmabuf(
        &mut self,
        buffer: &GpuBuffer,
        pts_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        let GpuBuffer::DmaBuf {
            fd,
            offset,
            stride,
            modifier,
            size,
            width,
            height,
            fourcc,
            aux_planes,
        } = buffer
        else {
            return Err(MediaError::EncodeError(
                "encode_dmabuf: not a DMA-BUF".into(),
            ));
        };
        let frame = super::vaapi_dmabuf::DmabufFrame {
            fd: *fd,
            offset: *offset,
            stride: *stride,
            modifier: *modifier,
            size: *size,
            width: *width,
            height: *height,
            drm_format: *fourcc,
            aux_planes: *aux_planes,
        };
        let hw_type = self.info.as_ref().unwrap().hw_type;

        if hw_type == HwAccelType::Vaapi
            && !self.dmabuf_zero_copy_failed
            && super::vaapi_dmabuf::misreads_modifier(frame.modifier)
        {
            log::info!(
                "VAAPI reads modifier 0x{:016X} wrongly; copying captured buffers on the GPU instead",
                frame.modifier
            );
            self.dmabuf_zero_copy_failed = true;
        }
        if hw_type == HwAccelType::Vaapi
            && !self.hw_frames_ctx.is_null()
            && !self.dmabuf_zero_copy_failed
        {
            match self.vaapi_convert_dmabuf(&frame) {
                Ok(()) => return self.submit_frame(self.frame, pts_us),
                Err(e) => {
                    log::warn!(
                        "VAAPI cannot import the captured buffer (fmt=0x{:08X} mod=0x{:016X} planes={}): {}; \
                         copying it on the GPU instead",
                        frame.drm_format,
                        frame.modifier,
                        1 + frame.aux_planes.count,
                        e
                    );
                    self.dmabuf_zero_copy_failed = true;
                    unsafe { ffi::av_frame_unref(self.frame) };
                }
            }
        }

        if hw_type == HwAccelType::Vaapi
            && !self.hw_frames_ctx.is_null()
            && self.dmabuf_zero_copy_failed
            && !self.dmabuf_gpu_copy_failed
        {
            match self.vaapi_copy_dmabuf(&frame) {
                Ok(()) => return self.submit_frame(self.frame, pts_us),
                Err(e) => {
                    log::warn!(
                        "GPU copy into a VA surface failed ({}); falling back to EGL readback",
                        e
                    );
                    self.dmabuf_gpu_copy_failed = true;
                    self.vaapi_dmabuf = None;
                    unsafe { ffi::av_frame_unref(self.frame) };
                }
            }
        }

        // Fallback: GPU → CPU readback, then the regular upload path.
        if self.dmabuf_readback.is_none() {
            self.dmabuf_readback = Some(crate::capture::egl_import::EglImporter::new()?);
            log::info!("DMA-BUF readback via EGL enabled for {:?} encoder", hw_type);
        }
        let bgra = self
            .dmabuf_readback
            .as_mut()
            .unwrap()
            .import_dmabuf_planes(
                frame.fd,
                frame.width,
                frame.height,
                frame.stride,
                frame.drm_format,
                frame.offset,
                frame.modifier,
                frame.aux_planes,
            )?;
        let cpu = GpuBuffer::CpuBuffer {
            data: bgra,
            stride: frame.width * 4,
            format: PixelFormat::BGRA,
            width: frame.width,
            height: frame.height,
        };
        self.encode(&cpu, pts_us)
    }

    /// Fill `self.frame` with an NV12 pool surface converted from `frame`
    /// after EGL drew it into the converter's staging surface.
    #[cfg(target_os = "linux")]
    fn vaapi_copy_dmabuf(
        &mut self,
        frame: &super::vaapi_dmabuf::DmabufFrame,
    ) -> Result<(), MediaError> {
        self.ensure_vaapi_converter()?;
        if self.dmabuf_readback.is_none() {
            self.dmabuf_readback = Some(crate::capture::egl_import::EglImporter::new()?);
        }
        let converter = self.vaapi_dmabuf.as_mut().unwrap();
        let target = converter.staging(frame.width, frame.height, frame.drm_format)?;
        let src = crate::capture::egl_import::DmabufPlanes {
            fd: frame.fd,
            width: frame.width,
            height: frame.height,
            fourcc: frame.drm_format,
            modifier: frame.modifier,
            offset: frame.offset,
            pitch: frame.stride,
            aux_planes: frame.aux_planes,
        };
        self.dmabuf_readback
            .as_mut()
            .unwrap()
            .copy_dmabuf(&src, &target)?;
        unsafe {
            ffi::av_frame_unref(self.frame);
            let ret = ffi::av_hwframe_get_buffer(self.hw_frames_ctx, self.frame, 0);
            if ret < 0 {
                return Err(ff_err(ret));
            }
            let dst = (*self.frame).data[3] as usize as u32;
            let c = self.config.as_ref().unwrap();
            (*self.frame).width = c.width as libc::c_int;
            (*self.frame).height = c.height as libc::c_int;
            self.vaapi_dmabuf.as_mut().unwrap().convert_staging(dst)?;
        }
        Ok(())
    }

    /// Create the VPP converter on the encoder's VADisplay if needed.
    #[cfg(target_os = "linux")]
    fn ensure_vaapi_converter(&mut self) -> Result<(), MediaError> {
        let (out_w, out_h, colorspace) = {
            let c = self.config.as_ref().unwrap();
            (c.width, c.height, c.colorspace)
        };
        if self.vaapi_dmabuf.is_none() {
            let display = unsafe {
                let device_ctx = (*self.hw_device_ctx).data as *mut ffi::AVHWDeviceContext;
                // AVVAAPIDeviceContext { VADisplay display; unsigned driver_quirks; }
                *((*device_ctx).hwctx as *mut *mut libc::c_void)
            };
            self.vaapi_dmabuf = Some(unsafe {
                super::vaapi_dmabuf::VaapiDmabufConverter::new(display, out_w, out_h, colorspace)?
            });
        }
        Ok(())
    }

    /// Fill `self.frame` with an NV12 pool surface converted from `frame`.
    #[cfg(target_os = "linux")]
    fn vaapi_convert_dmabuf(
        &mut self,
        frame: &super::vaapi_dmabuf::DmabufFrame,
    ) -> Result<(), MediaError> {
        self.ensure_vaapi_converter()?;
        let (out_w, out_h) = {
            let c = self.config.as_ref().unwrap();
            (c.width, c.height)
        };
        unsafe {
            ffi::av_frame_unref(self.frame);
            let ret = ffi::av_hwframe_get_buffer(self.hw_frames_ctx, self.frame, 0);
            if ret < 0 {
                return Err(ff_err(ret));
            }
            // For AV_PIX_FMT_VAAPI, data[3] carries the VASurfaceID.
            let dst = (*self.frame).data[3] as usize as u32;
            (*self.frame).width = out_w as libc::c_int;
            (*self.frame).height = out_h as libc::c_int;
            self.vaapi_dmabuf.as_mut().unwrap().convert(frame, dst)?;
        }
        Ok(())
    }
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod amf_reopen_tests {
    use super::{amf_reopens_for, AMF_REOPEN_SPACING};
    use std::time::Duration;

    #[test]
    fn small_steps_of_the_estimate_wait() {
        assert!(!amf_reopens_for(20_000, 18_500, None));
        assert!(!amf_reopens_for(5_000, 5_300, None));
    }

    #[test]
    fn a_large_change_opens_it_again() {
        assert!(amf_reopens_for(20_000, 3_000, None));
        assert!(amf_reopens_for(20_000, 15_000, None));
        assert!(amf_reopens_for(15_000, 30_000, None));
        // Near a congested rate, a tenth already counts.
        assert!(amf_reopens_for(3_000, 3_400, None));
    }

    #[test]
    fn not_sooner_than_the_spacing() {
        assert!(!amf_reopens_for(20_000, 3_000, Some(Duration::from_millis(500))));
        assert!(amf_reopens_for(20_000, 3_000, Some(AMF_REOPEN_SPACING)));
    }

    #[test]
    fn no_change_no_opening() {
        assert!(!amf_reopens_for(8_000, 8_000, None));
    }
}
