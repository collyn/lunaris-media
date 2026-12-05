//! Low-latency configuration of the native Intel QSV encoder.
//!
//! Everything that decides *what* the encoder is asked to do lives here, as
//! plain functions that fill VPL structs ([`super::qsv_sys`]) from an
//! [`EncoderConfig`]. Nothing here talks to the driver, so the module is
//! unit-tested on every platform; `encode/windows_qsv.rs` makes the calls
//! around it.
//!
//! The configuration is for interactive streaming: a frame leaves the encoder
//! as soon as it went in, at a size the network can carry in one frame
//! interval.
//!
//! * `AsyncDepth` 1: the encoder holds no frame back to work on several at
//!   once.
//! * `GopRefDist` 1: no B-frames, so nothing waits for a later frame.
//! * A variable-bitrate mode capped at the requested bitrate (VCM for H.264,
//!   or VBR where the driver has no VCM; VBR for HEVC and AV1) with
//!   `LowDelayBRC`, which makes the rate control
//!   keep every frame near its share of the bitrate. `LowDelayBRC` exists for
//!   VBR, QVBR and VCM only (`mfxExtCodingOption3` in `mfxstructures.h`),
//!   which is why the mode is not CBR.
//! * No HRD conformance and no HRD buffer size of our own: with the HRD off
//!   the encoder takes a new bitrate without starting a new sequence.
//! * The fixed-function ("low power") encoder, which is the fast path of the
//!   GPU; H.264 falls back to the other one where the GPU has none.
//! * No periodic keyframes unless the caller asks for them; a keyframe is an
//!   IDR produced on request.
//! * No SEI and no access unit delimiters that a viewer has no use for.
//!
//! Which settings matter and their values were worked out by studying how
//! Sunshine configures Quick Sync (`src/video.cpp`, the `quicksync` encoder,
//! at commit f186813: options for FFmpeg's `h264_qsv`/`hevc_qsv`/`av1_qsv`)
//! and how FFmpeg turns those options into VPL fields
//! (`libavcodec/qsvenc.c`, `init_video_param`, release 8.0). The values here
//! match what that pair ends up with unless a comment says otherwise.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use super::qsv_sys as sys;
use super::{EncoderConfig, KEYFRAME_INTERVAL_ON_DEMAND};
use crate::colorspace::StreamColorspace;
use crate::types::VideoCodec;

/// Frames in flight inside the encoder. 1: a frame is finished before the
/// next one is taken (Sunshine: `async_depth` 1).
pub const ASYNC_DEPTH: u16 = 1;

/// Distance between reference frames. 1 means no B-frames (Sunshine sets
/// `max_b_frames` 0, which FFmpeg writes as `GopRefDist` 1).
pub const GOP_REF_DIST: u16 = 1;

/// The longest GOP the 16-bit field can hold. The API has no value for
/// "never": 0 hands the choice to the library. At 60 fps this is one
/// keyframe every 18 minutes. Sunshine arrives at the same number (its
/// `INT_MAX` GOP is cut to 16 bits when FFmpeg stores it).
pub const GOP_ON_DEMAND: u16 = u16::MAX;

/// Reference frames. One, as this encoder always asked for: a P-frame that
/// refers to the frame before it is all a stream without B-frames needs, and
/// it is the number hardware decoders handle everywhere. (Sunshine leaves
/// the library default unless the client asks for a limit.)
pub const NUM_REF_FRAME: u16 = 1;

/// Slices per frame. Lunaris never splits a frame.
pub const NUM_SLICE: u16 = 1;

/// VPL timestamps count in units of 1/90000 s.
const TIMESTAMP_HZ: u64 = 90_000;

/// The coded picture is padded to a multiple of 16 in both directions; the
/// crop rectangle carries the real size.
pub fn align16(v: u32) -> u32 {
    (v + 15) & !15
}

/// `mfxInfoMFX::CodecId`.
pub fn codec_id(codec: VideoCodec) -> u32 {
    match codec {
        VideoCodec::H264 => sys::MFX_CODEC_AVC,
        VideoCodec::H265 => sys::MFX_CODEC_HEVC,
        VideoCodec::AV1 => sys::MFX_CODEC_AV1,
    }
}

/// `mfxInfoMFX::CodecProfile` for 8-bit 4:2:0, the only input this encoder
/// produces (NV12): H.264 High, HEVC Main, AV1 Main. The same profiles
/// Sunshine picks for SDR 4:2:0.
pub fn codec_profile(codec: VideoCodec) -> u16 {
    match codec {
        VideoCodec::H264 => sys::MFX_PROFILE_AVC_HIGH,
        VideoCodec::H265 => sys::MFX_PROFILE_HEVC_MAIN,
        VideoCodec::AV1 => sys::MFX_PROFILE_AV1_MAIN,
    }
}

/// `mfxInfoMFX::IdrInterval`: every I-frame is an IDR.
///
/// The field counts differently per codec: for H.264 0 means "every I-frame
/// is an IDR", for HEVC 0 means "only the first one" and 1 means every one
/// (FFmpeg adds one for HEVC for the same reason). AV1 has key frames only.
pub fn idr_interval(codec: VideoCodec) -> u16 {
    match codec {
        VideoCodec::H265 => 1,
        VideoCodec::H264 | VideoCodec::AV1 => 0,
    }
}

/// `mfxInfoMFX::GopPicSize` from [`EncoderConfig::keyframe_interval`]:
/// 0 is the automatic two seconds, [`KEYFRAME_INTERVAL_ON_DEMAND`] the
/// longest GOP there is, anything else the interval itself.
pub fn gop_pic_size(keyframe_interval: u32, fps: u32) -> u16 {
    let frames = match keyframe_interval {
        0 => fps.max(1).saturating_mul(2),
        KEYFRAME_INTERVAL_ON_DEMAND => return GOP_ON_DEMAND,
        n => n,
    };
    frames.min(u32::from(GOP_ON_DEMAND)) as u16
}

/// One way of opening the encoder: which of the GPU's two encoders, and
/// which rate control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt {
    /// `mfxInfoMFX::LowPower`: the fixed-function encoder.
    pub low_power: bool,
    /// `mfxInfoMFX::RateControlMethod`.
    pub rate_control: u16,
}

/// The ways of opening the encoder, in the order to try them.
///
/// The fixed-function ("low power") encoder comes first: it is the fast
/// path of the GPU (Sunshine: `low_power` 1). Old and low-end Intel GPUs
/// have none for H.264, so H.264 is tried without it as well; HEVC and AV1
/// stay on it (Sunshine does the same on its second attempt).
///
/// The rate control is a variable-bitrate mode capped at the requested
/// bitrate. For H.264 that is VCM first, the mode made for video calls: no
/// B-frames, no HRD, tight frame sizes (Sunshine: `vcm` 1). Not every
/// driver has VCM (the Linux driver of a UHD 630 refuses it on the
/// fixed-function encoder: `Query` returns "unsupported" and zeroes the
/// field), so each H.264 attempt is followed by the same one with VBR. HEVC
/// and AV1 have no VCM; they use VBR, which with `LowDelayBRC` behaves like
/// a constant bitrate without the padding CBR would add.
pub fn attempts(codec: VideoCodec) -> &'static [Attempt] {
    const fn attempt(low_power: bool, rate_control: u16) -> Attempt {
        Attempt {
            low_power,
            rate_control,
        }
    }
    const H264: [Attempt; 4] = [
        attempt(true, sys::MFX_RATECONTROL_VCM),
        attempt(true, sys::MFX_RATECONTROL_VBR),
        attempt(false, sys::MFX_RATECONTROL_VCM),
        attempt(false, sys::MFX_RATECONTROL_VBR),
    ];
    const VBR_ONLY: [Attempt; 1] = [attempt(true, sys::MFX_RATECONTROL_VBR)];
    match codec {
        VideoCodec::H264 => &H264,
        VideoCodec::H265 | VideoCodec::AV1 => &VBR_ONLY,
    }
}

/// The bitrate fields of `mfxInfoMFX`.
///
/// They are 16 bits wide. `BRCParamMultiplier` scales all four, so a bitrate
/// above 65535 kbps is written as a smaller number times the multiplier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateFields {
    pub target_kbps: u16,
    pub max_kbps: u16,
    pub buffer_size_in_kb: u16,
    pub initial_delay_in_kb: u16,
    pub multiplier: u16,
}

impl RateFields {
    /// The fields for a requested bitrate.
    ///
    /// The maximum is the requested bitrate and the target one kbps below
    /// it, so the pair is a real VBR setting whichever layer looks at it
    /// (Sunshine ends up with the same pair: it lowers the target by one bit
    /// per second and FFmpeg rounds down to kbps). The buffer size and the
    /// initial delay stay 0: the library sizes its own buffer, and with the
    /// HRD off (see [`coding_option`]) nothing else depends on it. Sunshine
    /// leaves them unset for Quick Sync too.
    pub fn for_bitrate(bitrate_kbps: u32) -> Self {
        // The largest bitrate the fields can express, and at least 2 so the
        // target stays above zero.
        let max = bitrate_kbps.clamp(2, u32::from(u16::MAX) * u32::from(u16::MAX));
        let target = max - 1;
        // The smallest multiplier that brings the largest value under 65536
        // (FFmpeg computes the same number).
        let multiplier = max / 0x1_0000 + 1;
        Self {
            target_kbps: (target / multiplier) as u16,
            max_kbps: (max / multiplier) as u16,
            buffer_size_in_kb: 0,
            initial_delay_in_kb: 0,
            multiplier: multiplier as u16,
        }
    }

    /// Writes the fields into `mfx`.
    pub fn apply(&self, mfx: &mut sys::MfxInfoMfx) {
        mfx.target_kbps = self.target_kbps;
        mfx.max_kbps = self.max_kbps;
        mfx.buffer_size_in_kb = self.buffer_size_in_kb;
        mfx.initial_delay_in_kb = self.initial_delay_in_kb;
        mfx.brc_param_multiplier = self.multiplier;
    }

    /// The maximum bitrate the fields stand for, in kbps.
    pub fn max_bitrate_kbps(&self) -> u32 {
        u32::from(self.max_kbps) * u32::from(self.multiplier)
    }
}

/// Bytes the output buffer must hold: the encoder's own buffer size
/// (`BufferSizeInKB` times the multiplier, read back after `Init`), or four
/// bytes per pixel where it reports none. FFmpeg sizes its packets the same
/// way.
pub fn bitstream_capacity(mfx: &sys::MfxInfoMfx) -> usize {
    let reported =
        usize::from(mfx.buffer_size_in_kb) * usize::from(mfx.brc_param_multiplier.max(1)) * 1000;
    if reported > 0 {
        reported
    } else {
        usize::from(mfx.frame_info.width) * usize::from(mfx.frame_info.height) * 4
    }
}

/// A presentation time in microseconds as a VPL timestamp.
pub fn timestamp_from_us(pts_us: u64) -> u64 {
    (u128::from(pts_us) * u128::from(TIMESTAMP_HZ) / 1_000_000) as u64
}

/// A VPL timestamp in microseconds.
pub fn timestamp_to_us(timestamp: u64) -> u64 {
    (u128::from(timestamp) * 1_000_000 / u128::from(TIMESTAMP_HZ)) as u64
}

/// The colourspace the frames are converted to and the stream signals.
///
/// Always Rec. 709 limited range, whatever was requested, as before: the
/// Direct3D video processor in front of this encoder converts to 8-bit NV12
/// only, and until the requested colourspaces have been seen to decode right
/// from this encoder the one every decoder assumes for HD is the safe one.
pub fn stream_colorspace(_config: &EncoderConfig) -> StreamColorspace {
    crate::colorspace::from_client_config(crate::types::DEFAULT_ENCODER_CSC_MODE, 0, false)
}

/// `mfxExtCodingOption`, for H.264 and HEVC (it describes NAL-unit streams;
/// AV1 gets none).
pub fn coding_option(codec: VideoCodec) -> Option<sys::MfxExtCodingOption> {
    if !matches!(codec, VideoCodec::H264 | VideoCodec::H265) {
        return None;
    }
    let mut co = sys::MfxExtCodingOption::zeroed();
    co.header = header::<sys::MfxExtCodingOption>(sys::MFX_EXTBUFF_CODING_OPTION);
    // No HRD: the stream is not bound to a decoder buffer model, which is
    // what lets the bitrate change without a new sequence, and no HRD
    // parameters are written. (Sunshine asks FFmpeg for relaxed compliance,
    // which FFmpeg writes as this.)
    co.nal_hrd_conformance = sys::MFX_CODINGOPTION_OFF;
    // SEI a viewer of a live stream has no use for: there is no HRD for the
    // picture timing to refer to, and no gradual refresh for a recovery
    // point to mark. Sunshine turns both options off; FFmpeg writes "off" for
    // the recovery point and leaves the picture timing to the library, here
    // it is switched off outright.
    co.pic_timing_sei = sys::MFX_CODINGOPTION_OFF;
    co.recovery_point_sei = sys::MFX_CODINGOPTION_OFF;
    // No access unit delimiters: each frame travels as one packet (FFmpeg's
    // default for both encoders).
    co.au_delimiter = sys::MFX_CODINGOPTION_OFF;
    if codec == VideoCodec::H264 {
        // The decoder outputs a frame as soon as it has decoded it instead
        // of holding frames for a reordering that never happens (Sunshine:
        // `max_dec_frame_buffering` 1).
        co.max_dec_frame_buffering = 1;
    }
    Some(co)
}

/// `mfxExtCodingOption2`, for H.264 only: every other field of it would be
/// left to the library anyway.
pub fn coding_option2(codec: VideoCodec) -> Option<sys::MfxExtCodingOption2> {
    if codec != VideoCodec::H264 {
        return None;
    }
    let mut co2 = sys::MfxExtCodingOption2::zeroed();
    co2.header = header::<sys::MfxExtCodingOption2>(sys::MFX_EXTBUFF_CODING_OPTION2);
    // The parameter sets go out with each IDR, not with every frame
    // (FFmpeg's default).
    co2.repeat_pps = sys::MFX_CODINGOPTION_OFF;
    Some(co2)
}

/// `mfxExtCodingOption3`.
pub fn coding_option3(codec: VideoCodec) -> sys::MfxExtCodingOption3 {
    let mut co3 = sys::MfxExtCodingOption3::zeroed();
    co3.header = header::<sys::MfxExtCodingOption3>(sys::MFX_EXTBUFF_CODING_OPTION3);
    // The rate control keeps each frame near its share of the bitrate
    // instead of only the average over many frames. This is the setting that
    // keeps the latency flat when the picture changes (Sunshine:
    // `low_delay_brc` 1).
    co3.low_delay_brc = sys::MFX_CODINGOPTION_ON;
    if codec == VideoCodec::H265 {
        // P-frames coded as generalized B-frames that only look back, the
        // form the HEVC hardware encoders are built around (FFmpeg's
        // default for `hevc_qsv`).
        co3.gpb = sys::MFX_CODINGOPTION_ON;
    }
    co3
}

/// `mfxExtVideoSignalInfo`: the colour description of the stream, so a
/// decoder does not have to guess the matrix and the range.
pub fn video_signal_info(colorspace: &StreamColorspace) -> sys::MfxExtVideoSignalInfo {
    let colour = crate::colorspace::codec_colorspace(colorspace);
    let mut vsi = sys::MfxExtVideoSignalInfo::zeroed();
    vsi.header = header::<sys::MfxExtVideoSignalInfo>(sys::MFX_EXTBUFF_VIDEO_SIGNAL_INFO);
    // 5 is "unspecified" in the H.264/HEVC VUI (0 would claim component
    // video).
    vsi.video_format = 5;
    vsi.video_full_range = u16::from(colour.full_range);
    vsi.colour_description_present = 1;
    vsi.colour_primaries = u16::from(colour.primaries);
    vsi.transfer_characteristics = u16::from(colour.transfer);
    vsi.matrix_coefficients = u16::from(colour.matrix);
    vsi
}

/// `mfxExtAV1BitstreamParam`, for AV1: plain OBUs, without the IVF file
/// headers the encoder writes by default (FFmpeg switches them off too).
pub fn av1_bitstream_param(codec: VideoCodec) -> Option<sys::MfxExtAv1BitstreamParam> {
    if codec != VideoCodec::AV1 {
        return None;
    }
    let mut param = sys::MfxExtAv1BitstreamParam::zeroed();
    param.header = header::<sys::MfxExtAv1BitstreamParam>(sys::MFX_EXTBUFF_AV1_BITSTREAM_PARAM);
    param.write_ivf_headers = sys::MFX_CODINGOPTION_OFF;
    Some(param)
}

fn header<T>(buffer_id: u32) -> sys::MfxExtBuffer {
    sys::MfxExtBuffer {
        buffer_id,
        buffer_sz: std::mem::size_of::<T>() as u32,
    }
}

/// Everything `MFXVideoENCODE_Query`/`Init`/`Reset` are given: the video
/// parameters and the extension buffers they point to.
pub struct EncodeParams {
    pub video: sys::MfxVideoParam,
    pub coding_option: Option<sys::MfxExtCodingOption>,
    pub coding_option2: Option<sys::MfxExtCodingOption2>,
    pub coding_option3: sys::MfxExtCodingOption3,
    pub video_signal_info: sys::MfxExtVideoSignalInfo,
    pub av1_bitstream_param: Option<sys::MfxExtAv1BitstreamParam>,
    /// The array `video.ext_param` points to once [`Self::link`] has run.
    ext: [*mut sys::MfxExtBuffer; 5],
}

impl EncodeParams {
    /// The parameters for a stream. `attempt` is one of [`attempts`].
    pub fn new(config: &EncoderConfig, attempt: Attempt) -> Result<Self, String> {
        let codec = config.codec;
        if config.width == 0 || config.height == 0 {
            return Err("the frame size is zero".into());
        }
        let coded_width = align16(config.width);
        let coded_height = align16(config.height);
        if coded_width > u32::from(u16::MAX) || coded_height > u32::from(u16::MAX) {
            return Err(format!(
                "{}x{} does not fit the 16-bit frame size fields",
                config.width, config.height
            ));
        }
        let fps = config.fps.max(1);

        let mut video = sys::MfxVideoParam::zeroed();
        video.async_depth = ASYNC_DEPTH;
        video.io_pattern = sys::MFX_IOPATTERN_IN_VIDEO_MEMORY;

        let info = &mut video.mfx.frame_info;
        info.four_cc = sys::MFX_FOURCC_NV12;
        info.chroma_format = sys::MFX_CHROMAFORMAT_YUV420;
        info.pic_struct = sys::MFX_PICSTRUCT_PROGRESSIVE;
        info.bit_depth_luma = 8;
        info.bit_depth_chroma = 8;
        info.width = coded_width as u16;
        info.height = coded_height as u16;
        info.crop_w = config.width as u16;
        info.crop_h = config.height as u16;
        info.frame_rate_ext_n = fps;
        info.frame_rate_ext_d = 1;

        let mfx = &mut video.mfx;
        mfx.codec_id = codec_id(codec);
        mfx.codec_profile = codec_profile(codec);
        mfx.low_power = if attempt.low_power {
            sys::MFX_CODINGOPTION_ON
        } else {
            sys::MFX_CODINGOPTION_OFF
        };
        // The middle of the speed/quality scale, as before and as Sunshine's
        // default preset ("medium").
        mfx.target_usage = sys::MFX_TARGETUSAGE_BALANCED;
        mfx.gop_pic_size = gop_pic_size(config.keyframe_interval, fps);
        mfx.gop_ref_dist = GOP_REF_DIST;
        // No frame refers to one before the last keyframe, so a viewer can
        // start at any keyframe (Sunshine: the closed-GOP flag).
        mfx.gop_opt_flag = sys::MFX_GOP_CLOSED;
        mfx.idr_interval = idr_interval(codec);
        mfx.rate_control_method = attempt.rate_control;
        RateFields::for_bitrate(config.bitrate_kbps).apply(mfx);
        mfx.num_slice = NUM_SLICE;
        mfx.num_ref_frame = NUM_REF_FRAME;

        Ok(Self {
            video,
            coding_option: coding_option(codec),
            coding_option2: coding_option2(codec),
            coding_option3: coding_option3(codec),
            video_signal_info: video_signal_info(&stream_colorspace(config)),
            av1_bitstream_param: av1_bitstream_param(codec),
            ext: [std::ptr::null_mut(); 5],
        })
    }

    /// Writes a new bitrate into the parameters (for `Reset`).
    pub fn set_bitrate(&mut self, bitrate_kbps: u32) {
        RateFields::for_bitrate(bitrate_kbps).apply(&mut self.video.mfx);
    }

    /// Writes a new frame rate into the parameters (for `Reset`). The GOP
    /// length is left alone: a change of it would start a new sequence.
    pub fn set_fps(&mut self, fps: u32) {
        self.video.mfx.frame_info.frame_rate_ext_n = fps.max(1);
        self.video.mfx.frame_info.frame_rate_ext_d = 1;
    }

    /// Points `video.ext_param` at the extension buffers.
    ///
    /// The pointers are into `self`: call this again after `self` has moved
    /// and before every use of `video` by the library.
    pub fn link(&mut self) {
        let mut count = 0;
        let mut push = |ext: &mut [*mut sys::MfxExtBuffer; 5], buffer: *mut sys::MfxExtBuffer| {
            ext[count] = buffer;
            count += 1;
        };
        // Every extension buffer starts with its `MfxExtBuffer` header
        // (`repr(C)`, offset 0, asserted in `qsv_sys`), so a pointer to the
        // buffer is a pointer to its header.
        if let Some(co) = self.coding_option.as_mut() {
            push(&mut self.ext, (co as *mut sys::MfxExtCodingOption).cast());
        }
        if let Some(co2) = self.coding_option2.as_mut() {
            push(&mut self.ext, (co2 as *mut sys::MfxExtCodingOption2).cast());
        }
        push(
            &mut self.ext,
            (&mut self.coding_option3 as *mut sys::MfxExtCodingOption3).cast(),
        );
        push(
            &mut self.ext,
            (&mut self.video_signal_info as *mut sys::MfxExtVideoSignalInfo).cast(),
        );
        if let Some(av1) = self.av1_bitstream_param.as_mut() {
            push(
                &mut self.ext,
                (av1 as *mut sys::MfxExtAv1BitstreamParam).cast(),
            );
        }
        for slot in &mut self.ext[count..] {
            *slot = std::ptr::null_mut();
        }
        self.video.ext_param = self.ext.as_mut_ptr();
        self.video.num_ext_param = count as u16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first attempt for a codec.
    fn first(codec: VideoCodec) -> Attempt {
        attempts(codec)[0]
    }

    fn config(codec: VideoCodec) -> EncoderConfig {
        EncoderConfig {
            codec,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 10_000,
            keyframe_interval: KEYFRAME_INTERVAL_ON_DEMAND,
            ..EncoderConfig::default()
        }
    }

    /// The buffer ids `link` hands to the library, read through the pointers
    /// the library would follow.
    fn linked_ids(params: &mut EncodeParams) -> Vec<u32> {
        params.link();
        (0..usize::from(params.video.num_ext_param))
            .map(|i| {
                // SAFETY: `link` filled `num_ext_param` entries with
                // pointers to buffers inside `params`, which is alive and
                // has not moved since.
                unsafe {
                    let buffer = *params.video.ext_param.add(i);
                    assert_eq!(
                        (*buffer).buffer_sz as usize,
                        match (*buffer).buffer_id {
                            sys::MFX_EXTBUFF_CODING_OPTION =>
                                std::mem::size_of::<sys::MfxExtCodingOption>(),
                            sys::MFX_EXTBUFF_CODING_OPTION2 =>
                                std::mem::size_of::<sys::MfxExtCodingOption2>(),
                            sys::MFX_EXTBUFF_CODING_OPTION3 =>
                                std::mem::size_of::<sys::MfxExtCodingOption3>(),
                            sys::MFX_EXTBUFF_VIDEO_SIGNAL_INFO =>
                                std::mem::size_of::<sys::MfxExtVideoSignalInfo>(),
                            sys::MFX_EXTBUFF_AV1_BITSTREAM_PARAM =>
                                std::mem::size_of::<sys::MfxExtAv1BitstreamParam>(),
                            other => panic!("unexpected buffer id {other:#x}"),
                        }
                    );
                    (*buffer).buffer_id
                }
            })
            .collect()
    }

    #[test]
    fn bitrate_below_the_16_bit_limit_needs_no_multiplier() {
        let rate = RateFields::for_bitrate(10_000);
        assert_eq!(
            rate,
            RateFields {
                target_kbps: 9_999,
                max_kbps: 10_000,
                buffer_size_in_kb: 0,
                initial_delay_in_kb: 0,
                multiplier: 1,
            }
        );
        assert_eq!(rate.max_bitrate_kbps(), 10_000);

        let rate = RateFields::for_bitrate(65_535);
        assert_eq!(
            (rate.target_kbps, rate.max_kbps, rate.multiplier),
            (65_534, 65_535, 1)
        );
    }

    #[test]
    fn bitrate_above_the_16_bit_limit_is_scaled_by_the_multiplier() {
        let rate = RateFields::for_bitrate(65_536);
        assert_eq!(
            (rate.target_kbps, rate.max_kbps, rate.multiplier),
            (32_767, 32_768, 2)
        );
        assert_eq!(rate.max_bitrate_kbps(), 65_536);

        let rate = RateFields::for_bitrate(150_000);
        assert_eq!(
            (rate.target_kbps, rate.max_kbps, rate.multiplier),
            (49_999, 50_000, 3)
        );
        assert_eq!(rate.max_bitrate_kbps(), 150_000);

        // 500 Mbps: the fields still fit and the target never passes the
        // maximum.
        let rate = RateFields::for_bitrate(500_000);
        assert_eq!(rate.multiplier, 8);
        assert_eq!(rate.max_kbps, 62_500);
        assert!(rate.target_kbps <= rate.max_kbps);
    }

    #[test]
    fn bitrate_fields_never_overflow() {
        for bitrate in [
            0,
            1,
            2,
            100,
            65_534,
            65_535,
            65_536,
            65_537,
            131_071,
            131_072,
            1_000_000,
            u32::MAX,
        ] {
            let rate = RateFields::for_bitrate(bitrate);
            assert!(rate.multiplier >= 1, "bitrate {bitrate}");
            assert!(rate.max_kbps >= 1, "bitrate {bitrate}");
            assert!(rate.target_kbps <= rate.max_kbps, "bitrate {bitrate}");
            // What the encoder is told never exceeds what was asked for
            // (but for the floor of 2 kbps).
            assert!(
                rate.max_bitrate_kbps() <= bitrate.max(2),
                "bitrate {bitrate}"
            );
            // The multiplier costs at most its own value in precision.
            if bitrate >= 2 && bitrate <= u32::from(u16::MAX) * u32::from(u16::MAX) {
                assert!(
                    bitrate - rate.max_bitrate_kbps() < u32::from(rate.multiplier),
                    "bitrate {bitrate}"
                );
            }
        }
        let rate = RateFields::for_bitrate(0);
        assert_eq!((rate.target_kbps, rate.max_kbps), (1, 2));
    }

    #[test]
    fn gop_follows_the_keyframe_interval() {
        assert_eq!(gop_pic_size(0, 60), 120);
        assert_eq!(gop_pic_size(0, 0), 2);
        assert_eq!(gop_pic_size(30, 60), 30);
        assert_eq!(gop_pic_size(KEYFRAME_INTERVAL_ON_DEMAND, 60), 0xFFFF);
        assert_eq!(gop_pic_size(1_000_000, 60), 0xFFFF);
        assert_eq!(gop_pic_size(0, u32::MAX), 0xFFFF);
    }

    #[test]
    fn codec_ids_and_profiles() {
        assert_eq!(codec_id(VideoCodec::H264), u32::from_le_bytes(*b"AVC "));
        assert_eq!(codec_id(VideoCodec::H265), u32::from_le_bytes(*b"HEVC"));
        assert_eq!(codec_id(VideoCodec::AV1), u32::from_le_bytes(*b"AV1 "));
        assert_eq!(codec_profile(VideoCodec::H264), 100);
        assert_eq!(codec_profile(VideoCodec::H265), 1);
        assert_eq!(codec_profile(VideoCodec::AV1), 1);
    }

    #[test]
    fn video_params_are_low_delay_for_every_codec() {
        for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1] {
            let params = EncodeParams::new(&config(codec), first(codec)).unwrap();
            let video = &params.video;
            assert_eq!(video.async_depth, 1, "{codec:?}");
            assert_eq!(video.io_pattern, sys::MFX_IOPATTERN_IN_VIDEO_MEMORY);
            let mfx = &video.mfx;
            assert_eq!(mfx.gop_ref_dist, 1, "{codec:?}: no B-frames");
            assert_eq!(mfx.gop_pic_size, 0xFFFF);
            assert_eq!(mfx.gop_opt_flag, sys::MFX_GOP_CLOSED);
            assert_eq!(mfx.num_ref_frame, 1);
            assert_eq!(mfx.num_slice, 1);
            assert_eq!(mfx.encoded_order, 0);
            assert_eq!(mfx.low_power, sys::MFX_CODINGOPTION_ON);
            assert_eq!(mfx.target_usage, 4);
            assert_eq!(mfx.codec_id, codec_id(codec));
            assert_eq!((mfx.target_kbps, mfx.max_kbps), (9_999, 10_000));
            assert_eq!(mfx.brc_param_multiplier, 1);
            assert_eq!((mfx.buffer_size_in_kb, mfx.initial_delay_in_kb), (0, 0));
            let info = &mfx.frame_info;
            assert_eq!(info.four_cc, sys::MFX_FOURCC_NV12);
            assert_eq!(info.chroma_format, sys::MFX_CHROMAFORMAT_YUV420);
            assert_eq!(info.pic_struct, sys::MFX_PICSTRUCT_PROGRESSIVE);
            assert_eq!((info.width, info.height), (1920, 1088));
            assert_eq!((info.crop_x, info.crop_y), (0, 0));
            assert_eq!((info.crop_w, info.crop_h), (1920, 1080));
            assert_eq!((info.frame_rate_ext_n, info.frame_rate_ext_d), (60, 1));
            assert_eq!((info.bit_depth_luma, info.bit_depth_chroma), (8, 8));
            // Every coding option is the low-delay one.
            assert_eq!(
                params.coding_option3.low_delay_brc,
                sys::MFX_CODINGOPTION_ON
            );
            assert_eq!(
                params.coding_option2.map_or(0, |co2| co2.look_ahead_depth),
                0
            );
        }
    }

    #[test]
    fn rate_control_and_idr_interval_per_codec() {
        let h264 = EncodeParams::new(&config(VideoCodec::H264), first(VideoCodec::H264)).unwrap();
        assert_eq!(h264.video.mfx.rate_control_method, sys::MFX_RATECONTROL_VCM);
        assert_eq!(h264.video.mfx.idr_interval, 0);
        assert_eq!(h264.video.mfx.codec_profile, sys::MFX_PROFILE_AVC_HIGH);

        let hevc = EncodeParams::new(&config(VideoCodec::H265), first(VideoCodec::H265)).unwrap();
        assert_eq!(hevc.video.mfx.rate_control_method, sys::MFX_RATECONTROL_VBR);
        assert_eq!(hevc.video.mfx.idr_interval, 1);
        assert_eq!(hevc.coding_option3.gpb, sys::MFX_CODINGOPTION_ON);

        let av1 = EncodeParams::new(&config(VideoCodec::AV1), first(VideoCodec::AV1)).unwrap();
        assert_eq!(av1.video.mfx.rate_control_method, sys::MFX_RATECONTROL_VBR);
        assert_eq!(av1.video.mfx.idr_interval, 0);
        assert_eq!(av1.coding_option3.gpb, sys::MFX_CODINGOPTION_UNKNOWN);
    }

    #[test]
    fn coding_options_per_codec() {
        let h264 = coding_option(VideoCodec::H264).unwrap();
        assert_eq!(h264.nal_hrd_conformance, sys::MFX_CODINGOPTION_OFF);
        assert_eq!(h264.pic_timing_sei, sys::MFX_CODINGOPTION_OFF);
        assert_eq!(h264.recovery_point_sei, sys::MFX_CODINGOPTION_OFF);
        assert_eq!(h264.au_delimiter, sys::MFX_CODINGOPTION_OFF);
        assert_eq!(h264.max_dec_frame_buffering, 1);
        assert_eq!(h264.cavlc, sys::MFX_CODINGOPTION_UNKNOWN);

        let hevc = coding_option(VideoCodec::H265).unwrap();
        assert_eq!(hevc.nal_hrd_conformance, sys::MFX_CODINGOPTION_OFF);
        assert_eq!(hevc.max_dec_frame_buffering, 0);

        assert!(coding_option(VideoCodec::AV1).is_none());
        assert!(coding_option2(VideoCodec::H265).is_none());
        assert!(coding_option2(VideoCodec::AV1).is_none());
        assert_eq!(
            coding_option2(VideoCodec::H264).unwrap().repeat_pps,
            sys::MFX_CODINGOPTION_OFF
        );
        assert_eq!(
            av1_bitstream_param(VideoCodec::AV1)
                .unwrap()
                .write_ivf_headers,
            sys::MFX_CODINGOPTION_OFF
        );
        assert!(av1_bitstream_param(VideoCodec::H264).is_none());
    }

    #[test]
    fn extension_buffers_linked_per_codec() {
        let mut h264 =
            EncodeParams::new(&config(VideoCodec::H264), first(VideoCodec::H264)).unwrap();
        assert_eq!(
            linked_ids(&mut h264),
            [
                sys::MFX_EXTBUFF_CODING_OPTION,
                sys::MFX_EXTBUFF_CODING_OPTION2,
                sys::MFX_EXTBUFF_CODING_OPTION3,
                sys::MFX_EXTBUFF_VIDEO_SIGNAL_INFO,
            ]
        );
        let mut hevc =
            EncodeParams::new(&config(VideoCodec::H265), first(VideoCodec::H265)).unwrap();
        assert_eq!(
            linked_ids(&mut hevc),
            [
                sys::MFX_EXTBUFF_CODING_OPTION,
                sys::MFX_EXTBUFF_CODING_OPTION3,
                sys::MFX_EXTBUFF_VIDEO_SIGNAL_INFO,
            ]
        );
        let mut av1 = EncodeParams::new(&config(VideoCodec::AV1), first(VideoCodec::AV1)).unwrap();
        assert_eq!(
            linked_ids(&mut av1),
            [
                sys::MFX_EXTBUFF_CODING_OPTION3,
                sys::MFX_EXTBUFF_VIDEO_SIGNAL_INFO,
                sys::MFX_EXTBUFF_AV1_BITSTREAM_PARAM,
            ]
        );
        // Linking again after a move points at the new place.
        let mut moved = Box::new(av1);
        moved.link();
        assert_eq!(moved.video.ext_param, moved.ext.as_mut_ptr());
        assert_eq!(
            moved.ext[0],
            (&mut moved.coding_option3 as *mut sys::MfxExtCodingOption3).cast()
        );
    }

    #[test]
    fn colour_description_is_rec709_limited() {
        let params = EncodeParams::new(&config(VideoCodec::H264), first(VideoCodec::H264)).unwrap();
        let vsi = &params.video_signal_info;
        assert_eq!(vsi.video_format, 5);
        assert_eq!(vsi.video_full_range, 0);
        assert_eq!(vsi.colour_description_present, 1);
        assert_eq!(
            (
                vsi.colour_primaries,
                vsi.transfer_characteristics,
                vsi.matrix_coefficients
            ),
            (1, 1, 1)
        );
    }

    #[test]
    fn attempts_per_codec() {
        let vbr = sys::MFX_RATECONTROL_VBR;
        let vcm = sys::MFX_RATECONTROL_VCM;
        let list = |codec| -> Vec<(bool, u16)> {
            attempts(codec)
                .iter()
                .map(|a| (a.low_power, a.rate_control))
                .collect()
        };
        assert_eq!(
            list(VideoCodec::H264),
            [(true, vcm), (true, vbr), (false, vcm), (false, vbr)]
        );
        assert_eq!(list(VideoCodec::H265), [(true, vbr)]);
        assert_eq!(list(VideoCodec::AV1), [(true, vbr)]);
        // Every attempt is a rate control `LowDelayBRC` applies to.
        for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1] {
            for attempt in attempts(codec) {
                assert!(attempt.rate_control == vbr || attempt.rate_control == vcm);
                let params = EncodeParams::new(&config(codec), *attempt).unwrap();
                assert_eq!(params.video.mfx.rate_control_method, attempt.rate_control);
                assert_eq!(
                    params.video.mfx.low_power,
                    if attempt.low_power {
                        sys::MFX_CODINGOPTION_ON
                    } else {
                        sys::MFX_CODINGOPTION_OFF
                    }
                );
            }
        }
    }

    #[test]
    fn runtime_changes_touch_only_their_fields() {
        let mut params =
            EncodeParams::new(&config(VideoCodec::H265), first(VideoCodec::H265)).unwrap();
        params.set_bitrate(80_000);
        let mfx = &params.video.mfx;
        assert_eq!(
            (mfx.target_kbps, mfx.max_kbps, mfx.brc_param_multiplier),
            (39_999, 40_000, 2)
        );
        assert_eq!(mfx.gop_pic_size, 0xFFFF);
        params.set_fps(30);
        assert_eq!(params.video.mfx.frame_info.frame_rate_ext_n, 30);
        assert_eq!(params.video.mfx.frame_info.frame_rate_ext_d, 1);
        assert_eq!(params.video.mfx.max_kbps, 40_000);
        params.set_fps(0);
        assert_eq!(params.video.mfx.frame_info.frame_rate_ext_n, 1);
    }

    #[test]
    fn frame_size_is_checked() {
        assert!(EncodeParams::new(
            &EncoderConfig {
                width: 0,
                ..config(VideoCodec::H264)
            },
            first(VideoCodec::H264)
        )
        .is_err());
        assert!(EncodeParams::new(
            &EncoderConfig {
                width: 70_000,
                ..config(VideoCodec::H264)
            },
            first(VideoCodec::H264)
        )
        .is_err());
        // Odd sizes are padded, the crop keeps the real size.
        let params = EncodeParams::new(
            &EncoderConfig {
                width: 1366,
                height: 768,
                ..config(VideoCodec::H264)
            },
            first(VideoCodec::H264),
        )
        .unwrap();
        let info = &params.video.mfx.frame_info;
        assert_eq!((info.width, info.height), (1376, 768));
        assert_eq!((info.crop_w, info.crop_h), (1366, 768));
    }

    #[test]
    fn bitstream_capacity_from_the_encoder_or_the_frame_size() {
        let mut params =
            EncodeParams::new(&config(VideoCodec::H264), first(VideoCodec::H264)).unwrap();
        // Nothing reported: four bytes per pixel of the coded size.
        assert_eq!(bitstream_capacity(&params.video.mfx), 1920 * 1088 * 4);
        params.video.mfx.buffer_size_in_kb = 1_250;
        assert_eq!(bitstream_capacity(&params.video.mfx), 1_250_000);
        params.video.mfx.brc_param_multiplier = 3;
        assert_eq!(bitstream_capacity(&params.video.mfx), 3_750_000);
    }

    #[test]
    fn timestamps_are_90_khz() {
        assert_eq!(timestamp_from_us(0), 0);
        assert_eq!(timestamp_from_us(1_000_000), 90_000);
        assert_eq!(timestamp_from_us(16_667), 1_500);
        assert_eq!(timestamp_to_us(90_000), 1_000_000);
        assert_eq!(timestamp_to_us(1_500), 16_666);
        // No overflow for a time far in the future.
        assert_eq!(
            timestamp_from_us(u64::MAX / 2),
            (u128::from(u64::MAX / 2) * 9 / 100) as u64
        );
    }
}
