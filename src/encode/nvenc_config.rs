//! Low-latency configuration of the native NVENC encoder.
//!
//! Everything that decides *what* the encoder is asked to do lives here, as
//! plain functions that fill NVENC structs ([`super::nvenc_sys`]) from a
//! [`StreamParams`] and the GPU's [`GpuCaps`]. Nothing here talks to the
//! driver, so the module is unit-tested on every platform;
//! `encode/windows_nvenc.rs` makes the driver calls around it.
//!
//! The configuration is for interactive streaming: every frame leaves the
//! encoder as soon as it went in, at a size the network can carry in one
//! frame interval.
//!
//! * P1 preset with the ultra-low-latency tuning: the fastest preset.
//! * No B-frames, no lookahead, no reordering: nothing waits for a later frame.
//! * Constant bitrate with a VBV of one frame's worth of bits, so a frame
//!   cannot be much larger than its share of the bitrate. This is what keeps
//!   the latency flat when the picture changes.
//! * Quarter-resolution two-pass: the first pass costs little and makes the
//!   rate control hit that small VBV far more reliably.
//! * No periodic keyframes (they are several times the size of a P-frame and
//!   show as a quality pulse). A keyframe is produced when the viewer asks.
//! * Parameter sets with every keyframe, so a viewer can join on any of them.
//! * The colour description of the stream is written (VUI / AV1 sequence
//!   header), so decoders do not have to guess the matrix and the range.
//!
//! Which settings matter and their values were worked out by studying
//! Sunshine's native NVENC encoder (`src/nvenc/nvenc_base.cpp`,
//! `create_encoder`, at commit f186813), which streams with the same goals;
//! the values here match its defaults unless a comment says otherwise.
//! What Lunaris has no use for is left out: Sunshine's user options (minimum
//! QP, spatial AQ, weighted prediction, filler data, a larger VBV, forced
//! CAVLC), slices and AV1 tiles (a GameStream client request; Lunaris always
//! encodes one slice), intra refresh and split-frame encoding.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use super::nvenc_sys as sys;
use super::EncoderConfig;
use crate::colorspace::StreamColorspace;
use crate::types::VideoCodec;

// ---------------------------------------------------------------------------
// Driver API version
// ---------------------------------------------------------------------------

/// An NVENC API version, as `NvEncodeAPIGetMaxSupportedVersion` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ApiVersion {
    pub major: u32,
    pub minor: u32,
}

impl ApiVersion {
    /// The version of the bindings, which is the version the session is
    /// opened with and the one every struct version carries.
    pub const BINDINGS: Self = Self {
        major: sys::NVENCAPI_MAJOR_VERSION,
        minor: sys::NVENCAPI_MINOR_VERSION,
    };

    /// The driver packs its version as `major << 4 | minor`.
    pub const fn from_packed(packed: u32) -> Self {
        Self {
            major: packed >> 4,
            minor: packed & 0xf,
        }
    }

    /// Whether a driver with this maximum version can be used.
    ///
    /// A driver accepts any API version up to its own, so one set of
    /// bindings (12.0) serves every driver from 522.25 on, including the
    /// 13.x ones. Older drivers are refused. (Sunshine goes further in both
    /// directions with a separate build per API version, 11.0 to 13.1; the
    /// 12.0 build is its choice for the 12.x drivers as well.)
    pub fn check_driver(self) -> Result<(), String> {
        if self >= Self::BINDINGS {
            Ok(())
        } else {
            Err(format!(
                "the NVIDIA driver supports NVENC API {}.{}, the native encoder needs {}.{} (driver 522.25 or newer)",
                self.major,
                self.minor,
                Self::BINDINGS.major,
                Self::BINDINGS.minor
            ))
        }
    }
}

/// The name of an NVENC status code, for error messages.
pub fn status_name(status: sys::NVENCSTATUS) -> String {
    let name = match status {
        sys::NV_ENC_SUCCESS => "NV_ENC_SUCCESS",
        sys::NV_ENC_ERR_NO_ENCODE_DEVICE => "NV_ENC_ERR_NO_ENCODE_DEVICE",
        sys::NV_ENC_ERR_UNSUPPORTED_DEVICE => "NV_ENC_ERR_UNSUPPORTED_DEVICE",
        sys::NV_ENC_ERR_INVALID_ENCODERDEVICE => "NV_ENC_ERR_INVALID_ENCODERDEVICE",
        sys::NV_ENC_ERR_INVALID_DEVICE => "NV_ENC_ERR_INVALID_DEVICE",
        sys::NV_ENC_ERR_DEVICE_NOT_EXIST => "NV_ENC_ERR_DEVICE_NOT_EXIST",
        sys::NV_ENC_ERR_INVALID_PTR => "NV_ENC_ERR_INVALID_PTR",
        sys::NV_ENC_ERR_INVALID_EVENT => "NV_ENC_ERR_INVALID_EVENT",
        sys::NV_ENC_ERR_INVALID_PARAM => "NV_ENC_ERR_INVALID_PARAM",
        sys::NV_ENC_ERR_INVALID_CALL => "NV_ENC_ERR_INVALID_CALL",
        sys::NV_ENC_ERR_OUT_OF_MEMORY => "NV_ENC_ERR_OUT_OF_MEMORY",
        sys::NV_ENC_ERR_ENCODER_NOT_INITIALIZED => "NV_ENC_ERR_ENCODER_NOT_INITIALIZED",
        sys::NV_ENC_ERR_UNSUPPORTED_PARAM => "NV_ENC_ERR_UNSUPPORTED_PARAM",
        sys::NV_ENC_ERR_LOCK_BUSY => "NV_ENC_ERR_LOCK_BUSY",
        sys::NV_ENC_ERR_NOT_ENOUGH_BUFFER => "NV_ENC_ERR_NOT_ENOUGH_BUFFER",
        sys::NV_ENC_ERR_INVALID_VERSION => "NV_ENC_ERR_INVALID_VERSION",
        sys::NV_ENC_ERR_MAP_FAILED => "NV_ENC_ERR_MAP_FAILED",
        sys::NV_ENC_ERR_NEED_MORE_INPUT => "NV_ENC_ERR_NEED_MORE_INPUT",
        sys::NV_ENC_ERR_ENCODER_BUSY => "NV_ENC_ERR_ENCODER_BUSY",
        sys::NV_ENC_ERR_EVENT_NOT_REGISTERD => "NV_ENC_ERR_EVENT_NOT_REGISTERD",
        sys::NV_ENC_ERR_GENERIC => "NV_ENC_ERR_GENERIC",
        sys::NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY => "NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY",
        sys::NV_ENC_ERR_UNIMPLEMENTED => "NV_ENC_ERR_UNIMPLEMENTED",
        sys::NV_ENC_ERR_RESOURCE_REGISTER_FAILED => "NV_ENC_ERR_RESOURCE_REGISTER_FAILED",
        sys::NV_ENC_ERR_RESOURCE_NOT_REGISTERED => "NV_ENC_ERR_RESOURCE_NOT_REGISTERED",
        sys::NV_ENC_ERR_RESOURCE_NOT_MAPPED => "NV_ENC_ERR_RESOURCE_NOT_MAPPED",
        other => return format!("NVENC status {other}"),
    };
    name.to_string()
}

// ---------------------------------------------------------------------------
// What is encoded
// ---------------------------------------------------------------------------

/// The input format of a 4:2:0 stream: the input ring is NV12 textures
/// (8-bit 4:2:0) filled by the D3D11 video processor. There is no P010
/// conversion in front of the encoder, so no 10-bit.
pub const INPUT_FORMAT: sys::NV_ENC_BUFFER_FORMAT = sys::NV_ENC_BUFFER_FORMAT_NV12;

/// The input format of a 4:4:4 stream: AYUV textures (8-bit, one chroma
/// sample per pixel), filled by the same video processor.
pub const INPUT_FORMAT_444: sys::NV_ENC_BUFFER_FORMAT = sys::NV_ENC_BUFFER_FORMAT_AYUV;

/// The input format of a 4:4:4 stream where the video processor writes no
/// AYUV (NVIDIA's does not): BGRA pictures, which the encoder converts
/// itself, to the colourspace of the stream's colour description.
pub const INPUT_FORMAT_444_RGB: sys::NV_ENC_BUFFER_FORMAT = sys::NV_ENC_BUFFER_FORMAT_ARGB;

/// Whether the native encoder has a codec at all. Whether the GPU has it is
/// known once a session is open ([`session_params`]).
pub fn supports_codec(codec: VideoCodec) -> bool {
    matches!(codec, VideoCodec::H264 | VideoCodec::H265 | VideoCodec::AV1)
}

/// The stream the encoder produces: what of an [`EncoderConfig`] NVENC is
/// told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamParams {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    /// Frames per second, at least 1.
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// The colourspace the frames are converted to and the stream signals.
    pub colorspace: StreamColorspace,
    /// One chroma sample per pixel (H.264 High 4:4:4 Predictive, HEVC Range
    /// Extensions) instead of one per four. Whether the GPU can is known
    /// once a session is open ([`GpuCaps::yuv444`]).
    pub yuv444: bool,
    /// A 4:4:4 stream whose pictures are handed over as BGRA
    /// ([`INPUT_FORMAT_444_RGB`]). Decided once a session is open.
    pub rgb_input: bool,
}

impl StreamParams {
    /// The picture format NVENC is given for this stream.
    pub fn input_format(&self) -> sys::NV_ENC_BUFFER_FORMAT {
        match (self.yuv444, self.rgb_input) {
            (true, true) => INPUT_FORMAT_444_RGB,
            (true, false) => INPUT_FORMAT_444,
            (false, _) => INPUT_FORMAT,
        }
    }

    /// The stream for `config`, and what was asked for that this encoder
    /// cannot give (for the log).
    ///
    /// An 8-bit colourspace is taken as requested, and 4:4:4 for H.264 and
    /// HEVC. A request this encoder cannot produce is not refused, because
    /// `encode/mod.rs` has no other encoder to offer on an NVIDIA GPU after
    /// this one: 10-bit becomes 8-bit Rec. 709 limited, and AV1 4:4:4
    /// (which NVENC does not have) becomes 4:2:0.
    ///
    /// `config.low_latency` and `config.keyframe_interval` are not read:
    /// this encoder has one configuration, the low-latency one, with
    /// keyframes on request.
    pub fn from_config(config: &EncoderConfig) -> (Self, Vec<&'static str>) {
        let mut downgrades = Vec::new();
        let yuv444 = config.yuv444 && config.codec != VideoCodec::AV1;
        if config.yuv444 && !yuv444 {
            downgrades.push("NVENC has no AV1 4:4:4; encoding 4:2:0");
        }
        let colorspace = if config.colorspace.bit_depth == 8 {
            config.colorspace
        } else {
            downgrades.push(
                "10-bit is not available on the 8-bit input; encoding 8-bit Rec. 709 limited",
            );
            crate::colorspace::from_client_config(crate::types::DEFAULT_ENCODER_CSC_MODE, 0, false)
        };
        let stream = Self {
            codec: config.codec,
            width: config.width,
            height: config.height,
            fps: config.fps.max(1),
            bitrate_kbps: config.bitrate_kbps,
            colorspace,
            yuv444,
            rgb_input: false,
        };
        (stream, downgrades)
    }
}

/// The NVENC codec GUID of a codec.
pub fn codec_guid(codec: VideoCodec) -> sys::GUID {
    match codec {
        VideoCodec::H264 => sys::NV_ENC_CODEC_H264_GUID,
        VideoCodec::H265 => sys::NV_ENC_CODEC_HEVC_GUID,
        VideoCodec::AV1 => sys::NV_ENC_CODEC_AV1_GUID,
    }
}

/// What the configuration needs to know about the GPU's encoder for one
/// codec. The values are answers of `NvEncGetEncodeCaps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuCaps {
    pub max_width: u32,
    pub max_height: u32,
    /// The VBV size can be chosen (otherwise the preset's stays).
    pub custom_vbv: bool,
    /// H.264 CABAC entropy coding.
    pub cabac: bool,
    /// More than one frame in the decoded picture buffer.
    pub multiple_ref_frames: bool,
    /// 4:4:4 encoding of this codec.
    pub yuv444: bool,
}

impl GpuCaps {
    /// Asks `query` (one `NvEncGetEncodeCaps` call per capability; 0 when
    /// the driver does not answer) for everything the configuration reads.
    pub fn from_query(mut query: impl FnMut(sys::NV_ENC_CAPS) -> i32) -> Self {
        Self {
            max_width: query(sys::NV_ENC_CAPS_WIDTH_MAX).max(0) as u32,
            max_height: query(sys::NV_ENC_CAPS_HEIGHT_MAX).max(0) as u32,
            custom_vbv: query(sys::NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE) != 0,
            cabac: query(sys::NV_ENC_CAPS_SUPPORT_CABAC) != 0,
            multiple_ref_frames: query(sys::NV_ENC_CAPS_SUPPORT_MULTIPLE_REF_FRAMES) != 0,
            yuv444: query(sys::NV_ENC_CAPS_SUPPORT_YUV444_ENCODE) > 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Session parameters
// ---------------------------------------------------------------------------

/// The fastest preset. With the ultra-low-latency tuning the higher presets
/// buy little quality for their encode time at streaming bitrates.
pub const PRESET: sys::GUID = sys::NV_ENC_PRESET_P1_GUID;

/// The tuning the preset is looked up and the session is created with.
pub const TUNING: sys::NV_ENC_TUNING_INFO = sys::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;

/// `NV_ENC_INITIALIZE_PARAMS` for a stream, without its `encodeConfig`
/// (the caller points it at [`encode_config`]'s result for the call).
///
/// `gpu_codecs` is the driver's list of codec GUIDs. Fails when the GPU
/// does not have the codec or cannot encode the size.
/// What a session is refused with when the GPU has no encoder for the codec
/// (AV1 before the RTX 40 series). Not a fault: the caller offers the codecs
/// the GPU does have.
pub fn no_encoder_error(codec: VideoCodec) -> String {
    format!("{NO_ENCODER_PREFIX} {codec} encoder")
}

/// Whether an error text is [`no_encoder_error`]'s.
pub fn is_no_encoder_error(text: &str) -> bool {
    text.contains(NO_ENCODER_PREFIX)
}

const NO_ENCODER_PREFIX: &str = "this GPU has no";

pub fn session_params(
    stream: &StreamParams,
    gpu_codecs: &[sys::GUID],
    caps: &GpuCaps,
) -> Result<sys::NV_ENC_INITIALIZE_PARAMS, String> {
    let codec = codec_guid(stream.codec);
    if !gpu_has_codec(gpu_codecs, stream.codec) {
        return Err(no_encoder_error(stream.codec));
    }
    if stream.width > caps.max_width || stream.height > caps.max_height {
        return Err(format!(
            "this GPU encodes {} up to {}x{}; {}x{} was asked for",
            stream.codec, caps.max_width, caps.max_height, stream.width, stream.height
        ));
    }

    let mut params = sys::NV_ENC_INITIALIZE_PARAMS {
        version: sys::NV_ENC_INITIALIZE_PARAMS_VER,
        encodeGUID: codec,
        presetGUID: PRESET,
        tuningInfo: TUNING,
        encodeWidth: stream.width,
        encodeHeight: stream.height,
        // Square pixels.
        darWidth: stream.width,
        darHeight: stream.height,
        // The encoder picks the picture types: P-frames, and an IDR when one
        // is forced.
        enablePTD: 1,
        // Synchronous: NvEncLockBitstream waits for the frame. (Sunshine
        // registers a completion event when the GPU supports it; the
        // synchronous mode needs none and this encoder always used it.)
        enableEncodeAsync: 0,
        ..Default::default()
    };
    set_frame_rate(&mut params, stream);
    Ok(params)
}

/// Whether the driver's codec list has a codec.
pub fn gpu_has_codec(gpu_codecs: &[sys::GUID], codec: VideoCodec) -> bool {
    let wanted = codec_guid(codec);
    gpu_codecs.iter().any(|guid| sys::guid_eq(guid, &wanted))
}

fn set_frame_rate(params: &mut sys::NV_ENC_INITIALIZE_PARAMS, stream: &StreamParams) {
    params.frameRateNum = stream.fps;
    params.frameRateDen = 1;
}

/// The struct `NvEncGetEncodePresetConfigEx` fills with the preset's
/// configuration. Both it and the configuration inside carry a version.
pub fn preset_request() -> sys::NV_ENC_PRESET_CONFIG {
    let mut request = sys::NV_ENC_PRESET_CONFIG {
        version: sys::NV_ENC_PRESET_CONFIG_VER,
        ..Default::default()
    };
    request.presetCfg.version = sys::NV_ENC_CONFIG_VER;
    request
}

// ---------------------------------------------------------------------------
// Encode configuration
// ---------------------------------------------------------------------------

/// Frames kept in the decoded picture buffer for H.264 and HEVC. Each frame
/// still references only the previous one ([`sys::NV_ENC_NUM_REF_FRAMES_1`]);
/// the larger buffer is the one Sunshine runs with (it needs it to recover
/// from loss by invalidating reference frames, which this encoder could
/// then do too) and costs nothing in latency.
const DPB_FRAMES_H26X: u32 = 5;
/// The same for AV1.
const DPB_FRAMES_AV1: u32 = 8;

/// Bitrate-dependent numbers of the rate control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateNumbers {
    /// Target bitrate in bit/s.
    pub average_bitrate: u32,
    /// VBV size in bits: what one frame interval carries at that bitrate.
    pub vbv_buffer_size: u32,
}

/// The rate-control numbers for a bitrate and a frame rate.
pub fn rate_numbers(bitrate_kbps: u32, fps: u32) -> RateNumbers {
    let average_bitrate = bitrate_kbps.saturating_mul(1000);
    RateNumbers {
        average_bitrate,
        vbv_buffer_size: average_bitrate / fps.max(1),
    }
}

/// Puts the stream's bitrate and frame rate into a session's parameters:
/// when the encoder is created, and again for `NvEncReconfigureEncoder` when
/// either changes.
pub fn apply_rate(
    params: &mut sys::NV_ENC_INITIALIZE_PARAMS,
    config: &mut sys::NV_ENC_CONFIG,
    stream: &StreamParams,
    caps: &GpuCaps,
) {
    set_frame_rate(params, stream);
    let numbers = rate_numbers(stream.bitrate_kbps, stream.fps);
    config.rcParams.averageBitRate = numbers.average_bitrate;
    if caps.custom_vbv {
        config.rcParams.vbvBufferSize = numbers.vbv_buffer_size;
    }
}

/// The encode configuration for a stream, starting from the configuration
/// the driver returned for [`PRESET`] and [`TUNING`]. `params` is the
/// session's [`session_params`]; its frame rate is set along with the rate
/// control.
pub fn encode_config(
    preset: &sys::NV_ENC_CONFIG,
    params: &mut sys::NV_ENC_INITIALIZE_PARAMS,
    stream: &StreamParams,
    caps: &GpuCaps,
) -> sys::NV_ENC_CONFIG {
    let mut config = *preset;

    // One endless GOP of P-frames: no periodic keyframe, no B-frames.
    config.gopLength = sys::NVENC_INFINITE_GOPLENGTH;
    config.frameIntervalP = 1;

    let rc = &mut config.rcParams;
    rc.rateControlMode = sys::NV_ENC_PARAMS_RC_CBR;
    // Frames come out in the order they went in, at once.
    rc.set_zeroReorderDelay(1);
    rc.set_enableLookahead(0);
    // Do not let a keyframe take more than a P-frame's share of the VBV.
    rc.lowDelayKeyFrameScale = 1;
    rc.multiPass = sys::NV_ENC_TWO_PASS_QUARTER_RESOLUTION;
    apply_rate(params, &mut config, stream, caps);

    let dpb_frames = |wanted: u32| if caps.multiple_ref_frames { wanted } else { 1 };
    match stream.codec {
        VideoCodec::H264 => {
            config.profileGUID = if stream.yuv444 {
                sys::NV_ENC_H264_PROFILE_HIGH_444_GUID
            } else {
                sys::NV_ENC_H264_PROFILE_HIGH_GUID
            };
            // SAFETY: `encodeCodecConfig` is a union of plain-data structs
            // (integers and pointers; every bit pattern is valid). The H.264
            // member is the one NVENC reads for the H.264 codec GUID.
            let h264 = unsafe { &mut config.encodeCodecConfig.h264Config };
            h264.set_repeatSPSPPS(1);
            h264.idrPeriod = sys::NVENC_INFINITE_GOPLENGTH;
            // One slice per frame (mode 3: the data is the slice count). A
            // single slice compresses best; Lunaris clients never ask for more.
            h264.sliceMode = 3;
            h264.sliceModeData = 1;
            h264.entropyCodingMode = if caps.cabac {
                sys::NV_ENC_H264_ENTROPY_CODING_MODE_CABAC
            } else {
                sys::NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC
            };
            h264.maxNumRefFrames = dpb_frames(DPB_FRAMES_H26X);
            h264.numRefL0 = sys::NV_ENC_NUM_REF_FRAMES_1;
            if stream.yuv444 {
                h264.chromaFormatIDC = CHROMA_FORMAT_IDC_444;
            }
            describe_colour(&mut h264.h264VUIParameters, stream);
        }
        VideoCodec::H265 => {
            config.profileGUID = if stream.yuv444 {
                sys::NV_ENC_HEVC_PROFILE_FREXT_GUID
            } else {
                sys::NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID
            };
            // SAFETY: as for H.264; the HEVC member is the one NVENC reads
            // for the HEVC codec GUID.
            let hevc = unsafe { &mut config.encodeCodecConfig.hevcConfig };
            hevc.set_repeatSPSPPS(1);
            hevc.idrPeriod = sys::NVENC_INFINITE_GOPLENGTH;
            // One slice per frame, as for H.264.
            hevc.sliceMode = 3;
            hevc.sliceModeData = 1;
            hevc.maxNumRefFramesInDPB = dpb_frames(DPB_FRAMES_H26X);
            hevc.numRefL0 = sys::NV_ENC_NUM_REF_FRAMES_1;
            if stream.yuv444 {
                hevc.set_chromaFormatIDC(CHROMA_FORMAT_IDC_444);
            }
            describe_colour(&mut hevc.hevcVUIParameters, stream);
        }
        VideoCodec::AV1 => {
            config.profileGUID = sys::NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID;
            let colour = crate::colorspace::codec_colorspace(&stream.colorspace);
            // SAFETY: as for H.264; the AV1 member is the one NVENC reads
            // for the AV1 codec GUID.
            let av1 = unsafe { &mut config.encodeCodecConfig.av1Config };
            // The sequence header is AV1's parameter set.
            av1.set_repeatSeqHdr(1);
            av1.idrPeriod = sys::NVENC_INFINITE_GOPLENGTH;
            // AV1 has no VUI: the colour description is in the sequence
            // header, with the same H.273 code points.
            av1.colorPrimaries = colour.primaries as _;
            av1.transferCharacteristics = colour.transfer as _;
            av1.matrixCoefficients = colour.matrix as _;
            av1.colorRange = colour.full_range as u32;
            // 1 = chroma samples sit with the left luma column, as in the
            // H.264 / HEVC description below.
            av1.chromaSamplePosition = 1;
            av1.maxNumRefFramesInDPB = dpb_frames(DPB_FRAMES_AV1);
            av1.numFwdRefs = sys::NV_ENC_NUM_REF_FRAMES_1;
        }
    }
    config
}

/// `chroma_format_idc` of a 4:4:4 stream. A 4:2:0 stream keeps the
/// preset's (1).
const CHROMA_FORMAT_IDC_444: u32 = 3;

/// Writes the stream's colourspace into the VUI of an H.264 or HEVC stream
/// (the two share the struct). NVENC's VUI enums are the H.273 code points,
/// the same numbers [`crate::colorspace::codec_colorspace`] gives.
fn describe_colour(vui: &mut sys::NV_ENC_CONFIG_H264_VUI_PARAMETERS, stream: &StreamParams) {
    let colour = crate::colorspace::codec_colorspace(&stream.colorspace);
    vui.videoSignalTypePresentFlag = 1;
    vui.videoFormat = sys::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
    vui.videoFullRangeFlag = colour.full_range as u32;
    vui.colourDescriptionPresentFlag = 1;
    vui.colourPrimaries = colour.primaries as _;
    vui.transferCharacteristics = colour.transfer as _;
    vui.colourMatrix = colour.matrix as _;
    // 4:2:0 chroma sited left (type 0), the H.264 / HEVC default, stated
    // explicitly. 4:4:4 has a chroma sample on every pixel: nothing to say.
    vui.chromaSampleLocationFlag = (!stream.yuv444) as u32;
    vui.chromaSampleLocationTop = 0;
    vui.chromaSampleLocationBot = 0;
    // The bitstream restrictions tell the decoder there is no reordering, so
    // it can show each frame as soon as it is decoded.
    vui.bitstreamRestrictionFlag = 1;
}

// ---------------------------------------------------------------------------
// Requests of a running session
// ---------------------------------------------------------------------------
//
// The structs handed to the driver per call. They are built here, not where
// the calls are made, so that the hardware test (`nvenc_hw_test.rs`, a real
// driver on Linux) sends exactly what the Windows encoder sends.

/// `NvEncOpenEncodeSessionEx` parameters for a device (an `ID3D11Device` on
/// Windows) at the API version of the bindings.
pub fn open_session_request(
    device: *mut core::ffi::c_void,
    device_type: sys::NV_ENC_DEVICE_TYPE,
) -> sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
    sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
        version: sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
        device,
        deviceType: device_type,
        apiVersion: sys::NVENCAPI_VERSION,
        ..Default::default()
    }
}

/// `NvEncGetEncodeCaps` parameters for one capability.
pub fn caps_request(cap: sys::NV_ENC_CAPS) -> sys::NV_ENC_CAPS_PARAM {
    sys::NV_ENC_CAPS_PARAM {
        version: sys::NV_ENC_CAPS_PARAM_VER,
        capsToQuery: cap,
        ..Default::default()
    }
}

/// `NvEncRegisterResource` parameters for an input picture of the stream's
/// size in [`INPUT_FORMAT`]. `resource` is what the resource type says it is
/// (an `ID3D11Texture2D` for `NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX`).
pub fn register_request(
    stream: &StreamParams,
    resource_type: sys::NV_ENC_INPUT_RESOURCE_TYPE,
    resource: *mut core::ffi::c_void,
) -> sys::NV_ENC_REGISTER_RESOURCE {
    sys::NV_ENC_REGISTER_RESOURCE {
        version: sys::NV_ENC_REGISTER_RESOURCE_VER,
        resourceType: resource_type,
        width: stream.width,
        height: stream.height,
        resourceToRegister: resource,
        bufferFormat: stream.input_format(),
        bufferUsage: sys::NV_ENC_INPUT_IMAGE,
        ..Default::default()
    }
}

/// `NvEncMapInputResource` parameters for a registered resource.
pub fn map_request(registered: sys::NV_ENC_REGISTERED_PTR) -> sys::NV_ENC_MAP_INPUT_RESOURCE {
    sys::NV_ENC_MAP_INPUT_RESOURCE {
        version: sys::NV_ENC_MAP_INPUT_RESOURCE_VER,
        registeredResource: registered,
        ..Default::default()
    }
}

/// `NvEncEncodePicture` parameters for one frame.
///
/// The encoder chooses the picture type; the only thing asked of it per
/// frame is an IDR when a keyframe was requested. `frame_index` becomes the
/// timestamp, which only has to increase and comes back with the packet.
pub fn picture_request(
    stream: &StreamParams,
    frame_index: u64,
    force_idr: bool,
    input: sys::NV_ENC_INPUT_PTR,
    input_format: sys::NV_ENC_BUFFER_FORMAT,
    output: sys::NV_ENC_OUTPUT_PTR,
) -> sys::NV_ENC_PIC_PARAMS {
    sys::NV_ENC_PIC_PARAMS {
        version: sys::NV_ENC_PIC_PARAMS_VER,
        inputWidth: stream.width,
        inputHeight: stream.height,
        encodePicFlags: if force_idr {
            sys::NV_ENC_PIC_FLAG_FORCEIDR as u32
        } else {
            0
        },
        inputTimeStamp: frame_index,
        pictureStruct: sys::NV_ENC_PIC_STRUCT_FRAME,
        inputBuffer: input,
        bufferFmt: input_format,
        outputBitstream: output,
        ..Default::default()
    }
}

/// `NvEncLockBitstream` parameters that wait for the frame (`doNotWait` 0):
/// the session is synchronous, the lock returns when the frame is ready.
pub fn lock_bitstream_request(bitstream: sys::NV_ENC_OUTPUT_PTR) -> sys::NV_ENC_LOCK_BITSTREAM {
    sys::NV_ENC_LOCK_BITSTREAM {
        version: sys::NV_ENC_LOCK_BITSTREAM_VER,
        outputBitstream: bitstream,
        ..Default::default()
    }
}

/// `NvEncReconfigureEncoder` parameters that give a running session the
/// bitrate and frame rate of `stream`, without resetting the encoder and
/// without a keyframe: the stream simply continues at the new rate.
///
/// The driver takes the complete session parameters again. `session_params`
/// are the ones the session runs with; `encode_config` is a copy of its
/// configuration, which is adjusted here ([`apply_rate`]) and which the
/// returned struct points to, so it must outlive the driver call. When the
/// driver accepts, the two are the session's new parameters.
pub fn reconfigure_request(
    session_params: &sys::NV_ENC_INITIALIZE_PARAMS,
    encode_config: &mut sys::NV_ENC_CONFIG,
    stream: &StreamParams,
    caps: &GpuCaps,
) -> sys::NV_ENC_RECONFIGURE_PARAMS {
    let mut request = sys::NV_ENC_RECONFIGURE_PARAMS {
        version: sys::NV_ENC_RECONFIGURE_PARAMS_VER,
        reInitEncodeParams: *session_params,
        ..Default::default()
    };
    apply_rate(&mut request.reInitEncodeParams, encode_config, stream, caps);
    request.reInitEncodeParams.encodeConfig = encode_config;
    request.set_resetEncoder(0);
    request.set_forceIDR(0);
    request
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::colorspace::Colorspace;

    const CAPABLE: GpuCaps = GpuCaps {
        max_width: 8192,
        max_height: 8192,
        custom_vbv: true,
        cabac: true,
        multiple_ref_frames: true,
        yuv444: true,
    };

    const BARE: GpuCaps = GpuCaps {
        max_width: 4096,
        max_height: 4096,
        custom_vbv: false,
        cabac: false,
        multiple_ref_frames: false,
        yuv444: false,
    };

    fn stream(codec: VideoCodec, bitrate_kbps: u32, fps: u32) -> StreamParams {
        StreamParams {
            codec,
            width: 1920,
            height: 1080,
            fps,
            bitrate_kbps,
            colorspace: StreamColorspace {
                colorspace: Colorspace::Rec709,
                full_range: false,
                bit_depth: 8,
            },
            yuv444: false,
            rgb_input: false,
        }
    }

    /// A stand-in for the driver's preset configuration, with values the
    /// configuration must replace and one it must leave alone.
    fn driver_preset() -> sys::NV_ENC_CONFIG {
        let mut preset = sys::NV_ENC_CONFIG {
            version: sys::NV_ENC_CONFIG_VER,
            gopLength: 250,
            frameIntervalP: 3,
            ..Default::default()
        };
        preset.rcParams.rateControlMode = sys::NV_ENC_PARAMS_RC_VBR;
        preset.rcParams.set_enableLookahead(1);
        preset.rcParams.vbvBufferSize = 777;
        preset.rcParams.maxBitRate = 555;
        preset
    }

    fn configured(
        stream: &StreamParams,
        caps: &GpuCaps,
    ) -> (sys::NV_ENC_INITIALIZE_PARAMS, sys::NV_ENC_CONFIG) {
        let codecs = [
            sys::NV_ENC_CODEC_H264_GUID,
            sys::NV_ENC_CODEC_HEVC_GUID,
            sys::NV_ENC_CODEC_AV1_GUID,
        ];
        let mut params = session_params(stream, &codecs, caps).unwrap();
        let config = encode_config(&driver_preset(), &mut params, stream, caps);
        (params, config)
    }

    #[test]
    fn driver_versions() {
        assert_eq!(
            ApiVersion::BINDINGS,
            ApiVersion {
                major: 12,
                minor: 0
            }
        );
        assert_eq!(sys::NVENCAPI_VERSION, 12);
        assert_eq!(
            ApiVersion::from_packed(0xC2),
            ApiVersion {
                major: 12,
                minor: 2
            }
        );
        // 12.0, 12.2, 13.0, 13.1 and a future 14.0 are all served.
        for packed in [0xC0, 0xC2, 0xD0, 0xD1, 0xE0] {
            assert_eq!(ApiVersion::from_packed(packed).check_driver(), Ok(()));
        }
        // 11.1 and 9.0 are too old.
        let err = ApiVersion::from_packed(0xB1).check_driver().unwrap_err();
        assert!(err.contains("11.1") && err.contains("12.0"), "{err}");
        assert!(ApiVersion::from_packed(0x90).check_driver().is_err());
    }

    #[test]
    fn status_names() {
        assert_eq!(status_name(sys::NV_ENC_SUCCESS), "NV_ENC_SUCCESS");
        // The values the header gives these two.
        assert_eq!(status_name(10), "NV_ENC_ERR_OUT_OF_MEMORY");
        assert_eq!(status_name(17), "NV_ENC_ERR_NEED_MORE_INPUT");
        assert_eq!(status_name(1234), "NVENC status 1234");
    }

    #[test]
    fn stream_from_encoder_config() {
        let config = EncoderConfig {
            codec: VideoCodec::H265,
            width: 2560,
            height: 1440,
            fps: 120,
            bitrate_kbps: 25_000,
            ..EncoderConfig::default()
        };
        let (stream, downgrades) = StreamParams::from_config(&config);
        assert_eq!(
            stream,
            StreamParams {
                codec: VideoCodec::H265,
                width: 2560,
                height: 1440,
                fps: 120,
                bitrate_kbps: 25_000,
                colorspace: config.colorspace,
                yuv444: false,
                rgb_input: false,
            }
        );
        assert!(downgrades.is_empty());

        // A zero frame rate would divide the VBV by zero.
        let zero_fps = EncoderConfig {
            fps: 0,
            ..EncoderConfig::default()
        };
        assert_eq!(StreamParams::from_config(&zero_fps).0.fps, 1);
    }

    #[test]
    fn requests_the_nv12_input_cannot_give() {
        assert_eq!(INPUT_FORMAT, 1); // NV_ENC_BUFFER_FORMAT_NV12
        for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1] {
            assert!(supports_codec(codec));
        }
        let base = EncoderConfig::default();

        // 8-bit Rec. 601 full range: as requested.
        let rec601_full = StreamColorspace {
            colorspace: Colorspace::Rec601,
            full_range: true,
            bit_depth: 8,
        };
        let (stream, downgrades) = StreamParams::from_config(&EncoderConfig {
            colorspace: rec601_full,
            ..base.clone()
        });
        assert_eq!(stream.colorspace, rec601_full);
        assert!(downgrades.is_empty());

        // 4:4:4: as requested for H.264 and HEVC, on AYUV input.
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let (stream, downgrades) = StreamParams::from_config(&EncoderConfig {
                codec,
                yuv444: true,
                ..base.clone()
            });
            assert!(stream.yuv444);
            assert_eq!(stream.input_format(), sys::NV_ENC_BUFFER_FORMAT_AYUV);
            let rgb = StreamParams {
                rgb_input: true,
                ..stream
            };
            assert_eq!(rgb.input_format(), sys::NV_ENC_BUFFER_FORMAT_ARGB);
            assert_eq!(stream.colorspace, base.colorspace);
            assert!(downgrades.is_empty());
        }
        // AV1 4:4:4: NVENC has none; 4:2:0 and a note.
        let (stream, downgrades) = StreamParams::from_config(&EncoderConfig {
            codec: VideoCodec::AV1,
            yuv444: true,
            ..base.clone()
        });
        assert!(!stream.yuv444);
        assert_eq!(stream.input_format(), INPUT_FORMAT);
        assert_eq!(downgrades.len(), 1);

        // 10-bit HDR: 8-bit Rec. 709 limited, and a note.
        let (stream, downgrades) = StreamParams::from_config(&EncoderConfig {
            colorspace: StreamColorspace {
                colorspace: Colorspace::Bt2020,
                full_range: false,
                bit_depth: 10,
            },
            ..base
        });
        assert_eq!(
            stream.colorspace,
            StreamColorspace {
                colorspace: Colorspace::Rec709,
                full_range: false,
                bit_depth: 8,
            }
        );
        assert_eq!(downgrades.len(), 1);
    }

    /// 4:4:4: the profile that has it, `chroma_format_idc` 3, AYUV pictures
    /// and no chroma siting; 4:2:0 keeps what it had.
    #[test]
    fn yuv444_profile_and_input() {
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            for yuv444 in [false, true] {
                let s = StreamParams {
                    yuv444,
                    ..stream(codec, 20_000, 60)
                };
                let (_, config) = configured(&s, &CAPABLE);
                // SAFETY: the member encode_config wrote for the codec.
                let (profile, idc, vui) = unsafe {
                    match codec {
                        VideoCodec::H264 => (
                            sys::NV_ENC_H264_PROFILE_HIGH_444_GUID,
                            config.encodeCodecConfig.h264Config.chromaFormatIDC,
                            config.encodeCodecConfig.h264Config.h264VUIParameters,
                        ),
                        _ => (
                            sys::NV_ENC_HEVC_PROFILE_FREXT_GUID,
                            config.encodeCodecConfig.hevcConfig.chromaFormatIDC(),
                            config.encodeCodecConfig.hevcConfig.hevcVUIParameters,
                        ),
                    }
                };
                assert_eq!(sys::guid_eq(&config.profileGUID, &profile), yuv444);
                // The preset of these tests is all zeros; the driver's has 1.
                assert_eq!(idc, if yuv444 { 3 } else { 0 });
                assert_eq!(vui.chromaSampleLocationFlag, (!yuv444) as u32);
                let request = register_request(
                    &s,
                    sys::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
                    core::ptr::null_mut(),
                );
                assert_eq!(
                    request.bufferFormat,
                    if yuv444 {
                        sys::NV_ENC_BUFFER_FORMAT_AYUV
                    } else {
                        sys::NV_ENC_BUFFER_FORMAT_NV12
                    }
                );
            }
        }
    }

    #[test]
    fn caps_from_driver_answers() {
        let caps = GpuCaps::from_query(|cap| match cap {
            sys::NV_ENC_CAPS_WIDTH_MAX => 8192,
            sys::NV_ENC_CAPS_HEIGHT_MAX => 4320,
            sys::NV_ENC_CAPS_SUPPORT_CABAC => 1,
            _ => 0,
        });
        assert_eq!(
            caps,
            GpuCaps {
                max_width: 8192,
                max_height: 4320,
                custom_vbv: false,
                cabac: true,
                multiple_ref_frames: false,
                yuv444: false,
            }
        );
        // A driver that answers nothing (or nonsense) encodes nothing.
        let none = GpuCaps::from_query(|_| -1);
        assert_eq!((none.max_width, none.max_height), (0, 0));
    }

    #[test]
    fn rate_numbers_for_a_frame_interval() {
        // 10 Mbit/s at 60 fps: one frame's share is 166 666 bits.
        assert_eq!(
            rate_numbers(10_000, 60),
            RateNumbers {
                average_bitrate: 10_000_000,
                vbv_buffer_size: 166_666,
            }
        );
        assert_eq!(rate_numbers(20_000, 144).vbv_buffer_size, 138_888);
        assert_eq!(rate_numbers(8_000, 0).vbv_buffer_size, 8_000_000);
        // No overflow for an absurd bitrate.
        assert_eq!(rate_numbers(u32::MAX, 60).average_bitrate, u32::MAX);
    }

    #[test]
    fn session_parameters() {
        let s = stream(VideoCodec::H265, 10_000, 60);
        let (params, _) = configured(&s, &CAPABLE);
        assert_eq!(params.version, sys::NV_ENC_INITIALIZE_PARAMS_VER);
        assert!(sys::guid_eq(
            &params.encodeGUID,
            &sys::NV_ENC_CODEC_HEVC_GUID
        ));
        assert!(sys::guid_eq(
            &params.presetGUID,
            &sys::NV_ENC_PRESET_P1_GUID
        ));
        assert_eq!(params.tuningInfo, 3); // NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY
        assert_eq!((params.enablePTD, params.enableEncodeAsync), (1, 0));
        assert_eq!((params.encodeWidth, params.encodeHeight), (1920, 1080));
        assert_eq!((params.darWidth, params.darHeight), (1920, 1080));
        assert_eq!((params.frameRateNum, params.frameRateDen), (60, 1));
        assert!(params.encodeConfig.is_null());
    }

    #[test]
    fn session_refused_for_a_missing_codec_or_a_large_frame() {
        let h264_only = [sys::NV_ENC_CODEC_H264_GUID];
        let av1 = stream(VideoCodec::AV1, 10_000, 60);
        let err = session_params(&av1, &h264_only, &CAPABLE).unwrap_err();
        assert!(err.contains("AV1"), "{err}");

        let wide = StreamParams {
            width: 7680,
            ..stream(VideoCodec::H264, 10_000, 60)
        };
        let err = session_params(&wide, &h264_only, &BARE).unwrap_err();
        assert!(
            err.contains("4096x4096") && err.contains("7680x1080"),
            "{err}"
        );
    }

    #[test]
    fn preset_request_carries_both_versions() {
        let request = preset_request();
        assert_eq!(request.version, sys::NV_ENC_PRESET_CONFIG_VER);
        assert_eq!(request.presetCfg.version, sys::NV_ENC_CONFIG_VER);
    }

    fn assert_low_latency_rate_control(config: &sys::NV_ENC_CONFIG) {
        assert_eq!(config.gopLength, 0xffff_ffff);
        assert_eq!(config.frameIntervalP, 1);
        let rc = &config.rcParams;
        assert_eq!(rc.rateControlMode, 2); // NV_ENC_PARAMS_RC_CBR
        assert_eq!(rc.zeroReorderDelay(), 1);
        assert_eq!(rc.enableLookahead(), 0);
        assert_eq!(rc.lowDelayKeyFrameScale, 1);
        assert_eq!(rc.multiPass, sys::NV_ENC_TWO_PASS_QUARTER_RESOLUTION);
        // Left to the preset.
        assert_eq!(rc.maxBitRate, 555);
        assert_eq!(rc.enableAQ(), 0);
        assert_eq!(rc.enableMinQP(), 0);
    }

    fn assert_rec709_limited_vui(vui: &sys::NV_ENC_CONFIG_H264_VUI_PARAMETERS) {
        assert_eq!(vui.videoSignalTypePresentFlag, 1);
        assert_eq!(vui.videoFormat, 5); // unspecified
        assert_eq!(vui.videoFullRangeFlag, 0);
        assert_eq!(vui.colourDescriptionPresentFlag, 1);
        assert_eq!(
            (
                vui.colourPrimaries,
                vui.transferCharacteristics,
                vui.colourMatrix
            ),
            (1, 1, 1)
        );
        assert_eq!(
            (
                vui.chromaSampleLocationFlag,
                vui.chromaSampleLocationTop,
                vui.chromaSampleLocationBot
            ),
            (1, 0, 0)
        );
        assert_eq!(vui.bitstreamRestrictionFlag, 1);
    }

    #[test]
    fn h264_configuration() {
        let s = stream(VideoCodec::H264, 10_000, 60);
        let (_, config) = configured(&s, &CAPABLE);
        assert_eq!(config.version, sys::NV_ENC_CONFIG_VER);
        assert_low_latency_rate_control(&config);
        assert_eq!(config.rcParams.averageBitRate, 10_000_000);
        assert_eq!(config.rcParams.vbvBufferSize, 166_666);
        assert!(sys::guid_eq(
            &config.profileGUID,
            &sys::NV_ENC_H264_PROFILE_HIGH_GUID
        ));
        // SAFETY: the H.264 member is the one encode_config wrote.
        let h264 = unsafe { &config.encodeCodecConfig.h264Config };
        assert_eq!(h264.repeatSPSPPS(), 1);
        assert_eq!(h264.idrPeriod, 0xffff_ffff);
        assert_eq!((h264.sliceMode, h264.sliceModeData), (3, 1));
        assert_eq!(
            h264.entropyCodingMode,
            sys::NV_ENC_H264_ENTROPY_CODING_MODE_CABAC
        );
        assert_eq!((h264.maxNumRefFrames, h264.numRefL0), (5, 1));
        assert_eq!(h264.enableIntraRefresh(), 0);
        assert_rec709_limited_vui(&h264.h264VUIParameters);
    }

    #[test]
    fn h264_on_a_gpu_with_few_capabilities() {
        let s = stream(VideoCodec::H264, 8_000, 30);
        let (_, config) = configured(&s, &BARE);
        assert_low_latency_rate_control(&config);
        assert_eq!(config.rcParams.averageBitRate, 8_000_000);
        // The VBV size cannot be chosen: the preset's stays.
        assert_eq!(config.rcParams.vbvBufferSize, 777);
        // SAFETY: the H.264 member is the one encode_config wrote.
        let h264 = unsafe { &config.encodeCodecConfig.h264Config };
        assert_eq!(
            h264.entropyCodingMode,
            sys::NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC
        );
        assert_eq!((h264.maxNumRefFrames, h264.numRefL0), (1, 1));
    }

    #[test]
    fn hevc_configuration() {
        let s = stream(VideoCodec::H265, 15_000, 60);
        let (_, config) = configured(&s, &CAPABLE);
        assert_low_latency_rate_control(&config);
        assert_eq!(config.rcParams.averageBitRate, 15_000_000);
        assert_eq!(config.rcParams.vbvBufferSize, 250_000);
        assert!(sys::guid_eq(
            &config.profileGUID,
            &sys::NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID
        ));
        // SAFETY: the HEVC member is the one encode_config wrote.
        let hevc = unsafe { &config.encodeCodecConfig.hevcConfig };
        assert_eq!(hevc.repeatSPSPPS(), 1);
        assert_eq!(hevc.idrPeriod, 0xffff_ffff);
        assert_eq!((hevc.sliceMode, hevc.sliceModeData), (3, 1));
        assert_eq!((hevc.maxNumRefFramesInDPB, hevc.numRefL0), (5, 1));
        assert_eq!((hevc.chromaFormatIDC(), hevc.pixelBitDepthMinus8()), (0, 0));
        assert_rec709_limited_vui(&hevc.hevcVUIParameters);
    }

    #[test]
    fn av1_configuration_in_rec601_full_range() {
        let s = StreamParams {
            colorspace: StreamColorspace {
                colorspace: Colorspace::Rec601,
                full_range: true,
                bit_depth: 8,
            },
            ..stream(VideoCodec::AV1, 12_000, 60)
        };
        let (_, config) = configured(&s, &CAPABLE);
        assert_low_latency_rate_control(&config);
        assert_eq!(config.rcParams.vbvBufferSize, 200_000);
        // SAFETY: the AV1 member is the one encode_config wrote.
        let av1 = unsafe { &config.encodeCodecConfig.av1Config };
        assert_eq!(av1.repeatSeqHdr(), 1);
        assert_eq!(av1.idrPeriod, 0xffff_ffff);
        // SMPTE 170M primaries, transfer and matrix are all code point 6.
        assert_eq!(
            (
                av1.colorPrimaries,
                av1.transferCharacteristics,
                av1.matrixCoefficients,
                av1.colorRange
            ),
            (6, 6, 6, 1)
        );
        assert_eq!(av1.chromaSamplePosition, 1);
        assert_eq!((av1.maxNumRefFramesInDPB, av1.numFwdRefs), (8, 1));
        assert_eq!((av1.numTileRows, av1.numTileColumns), (0, 0));
        assert_eq!((av1.chromaFormatIDC(), av1.pixelBitDepthMinus8()), (0, 0));
    }

    #[test]
    fn full_range_reaches_the_vui() {
        let s = StreamParams {
            colorspace: StreamColorspace {
                colorspace: Colorspace::Rec601,
                full_range: true,
                bit_depth: 8,
            },
            ..stream(VideoCodec::H264, 10_000, 60)
        };
        let (_, config) = configured(&s, &CAPABLE);
        // SAFETY: the H.264 member is the one encode_config wrote.
        let vui = unsafe { &config.encodeCodecConfig.h264Config.h264VUIParameters };
        assert_eq!(vui.videoFullRangeFlag, 1);
        assert_eq!(
            (
                vui.colourPrimaries,
                vui.transferCharacteristics,
                vui.colourMatrix
            ),
            (6, 6, 6)
        );
    }

    #[test]
    fn per_frame_requests() {
        let s = stream(VideoCodec::H264, 10_000, 60);
        let input = 0x10 as sys::NV_ENC_INPUT_PTR;
        let output = 0x20 as sys::NV_ENC_OUTPUT_PTR;

        let picture = picture_request(&s, 7, false, input, INPUT_FORMAT, output);
        assert_eq!(picture.version, sys::NV_ENC_PIC_PARAMS_VER);
        assert_eq!((picture.inputWidth, picture.inputHeight), (1920, 1080));
        assert_eq!(picture.encodePicFlags, 0);
        assert_eq!(picture.inputTimeStamp, 7);
        assert_eq!(picture.pictureStruct, 1); // NV_ENC_PIC_STRUCT_FRAME
        assert_eq!(
            (picture.inputBuffer, picture.outputBitstream),
            (input, output)
        );
        assert_eq!(picture.bufferFmt, INPUT_FORMAT);
        assert!(picture.completionEvent.is_null());
        // Left to the encoder.
        assert_eq!(picture.pictureType, 0);

        let forced = picture_request(&s, 8, true, input, INPUT_FORMAT, output);
        assert_eq!(forced.encodePicFlags, 2); // NV_ENC_PIC_FLAG_FORCEIDR only

        let lock = lock_bitstream_request(output);
        assert_eq!(lock.version, sys::NV_ENC_LOCK_BITSTREAM_VER);
        assert_eq!(lock.outputBitstream, output);
        assert_eq!(lock.doNotWait(), 0);

        let open = open_session_request(input, sys::NV_ENC_DEVICE_TYPE_DIRECTX);
        assert_eq!(open.version, sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
        assert_eq!((open.device, open.deviceType), (input, 0));
        assert_eq!(open.apiVersion, 12);

        let register = register_request(&s, sys::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX, input);
        assert_eq!(register.version, sys::NV_ENC_REGISTER_RESOURCE_VER);
        assert_eq!((register.width, register.height), (1920, 1080));
        assert_eq!(
            (register.resourceType, register.resourceToRegister),
            (0, input)
        );
        assert_eq!(register.bufferFormat, INPUT_FORMAT);
        assert_eq!(register.bufferUsage, 0); // NV_ENC_INPUT_IMAGE

        let map = map_request(input);
        assert_eq!(map.version, sys::NV_ENC_MAP_INPUT_RESOURCE_VER);
        assert_eq!(map.registeredResource, input);

        let caps = caps_request(sys::NV_ENC_CAPS_WIDTH_MAX);
        assert_eq!(caps.version, sys::NV_ENC_CAPS_PARAM_VER);
        assert_eq!(caps.capsToQuery, sys::NV_ENC_CAPS_WIDTH_MAX);
    }

    #[test]
    fn reconfigure_request_changes_the_rate_only() {
        let before = stream(VideoCodec::H264, 10_000, 60);
        let (params, config) = configured(&before, &CAPABLE);
        let after = StreamParams {
            bitrate_kbps: 5_000,
            ..before
        };
        let mut new_config = config;
        let request = reconfigure_request(&params, &mut new_config, &after, &CAPABLE);
        assert_eq!(request.version, sys::NV_ENC_RECONFIGURE_PARAMS_VER);
        assert_eq!((request.resetEncoder(), request.forceIDR()), (0, 0));
        assert!(core::ptr::eq(
            request.reInitEncodeParams.encodeConfig,
            &new_config
        ));
        assert_eq!(new_config.rcParams.averageBitRate, 5_000_000);
        assert_eq!(new_config.rcParams.vbvBufferSize, 83_333);
        assert_eq!(request.reInitEncodeParams.frameRateNum, 60);
        assert_eq!(request.reInitEncodeParams.encodeWidth, 1920);
        // The session's own parameters are untouched until the driver accepts.
        assert_eq!(config.rcParams.averageBitRate, 10_000_000);
        assert!(params.encodeConfig.is_null());
    }

    #[test]
    fn a_new_rate_changes_the_rate_numbers_and_nothing_else() {
        let before = stream(VideoCodec::H265, 10_000, 60);
        let (mut params, mut config) = configured(&before, &CAPABLE);

        let after = StreamParams {
            bitrate_kbps: 4_000,
            fps: 30,
            ..before
        };
        apply_rate(&mut params, &mut config, &after, &CAPABLE);
        assert_eq!((params.frameRateNum, params.frameRateDen), (30, 1));
        assert_eq!(config.rcParams.averageBitRate, 4_000_000);
        assert_eq!(config.rcParams.vbvBufferSize, 133_333);

        // Otherwise it is the configuration it was.
        assert_low_latency_rate_control(&config);
        // SAFETY: the HEVC member is the one encode_config wrote.
        let hevc = unsafe { &config.encodeCodecConfig.hevcConfig };
        assert_eq!(hevc.repeatSPSPPS(), 1);
        assert_eq!((hevc.maxNumRefFramesInDPB, hevc.numRefL0), (5, 1));

        // And the numbers are those of an encoder created at that rate.
        let (fresh_params, fresh_config) = configured(&after, &CAPABLE);
        assert_eq!(params.frameRateNum, fresh_params.frameRateNum);
        assert_eq!(
            config.rcParams.averageBitRate,
            fresh_config.rcParams.averageBitRate
        );
        assert_eq!(
            config.rcParams.vbvBufferSize,
            fresh_config.rcParams.vbvBufferSize
        );
    }
}
