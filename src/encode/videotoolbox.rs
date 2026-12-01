//! macOS: H.264 / HEVC straight through VideoToolbox (VTCompressionSession),
//! without FFmpeg.
//!
//! FFmpeg's h264/hevc_videotoolbox hand a frame's packet out only when the
//! next frame is sent (its encode2 API polls VideoToolbox without waiting),
//! and AMD / Intel Macs refuse its low-delay rate control: the packets came
//! three frames late (about 40 ms at 75 fps). Here each frame is encoded and
//! then waited for (VTCompressionSessionCompleteFrames), so its packet leaves
//! as soon as the GPU has made it.
//!
//! Frames: ScreenCaptureKit's NV12 IOSurface pixel buffers as they are (zero
//! copy), or BGRA in memory copied into a pixel buffer. Output: Annex B, the
//! parameter sets (VPS/SPS/PPS) before every keyframe.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use core_foundation::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation::base::{CFRelease, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryGetValue, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

use super::{EncoderConfig, VideoEncoder, KEYFRAME_INTERVAL_ON_DEMAND};
use crate::capture::gpu_buffer::GpuBuffer;
use crate::error::MediaError;
use crate::types::{
    EncodedVideoFrame, EncoderInfo, FrameType, HwAccelType, PixelFormat, VideoCodec,
};

type OSStatus = i32;
type SessionRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    const INVALID: CMTime = CMTime {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };
    fn micros(us: u64) -> CMTime {
        CMTime {
            value: us as i64,
            timescale: 1_000_000,
            flags: 1,
            epoch: 0,
        }
    }
}

type OutputCallback = extern "C" fn(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample: *mut c_void,
);

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    fn VTCompressionSessionCreate(
        allocator: *const c_void,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: *const c_void,
        output_callback: OutputCallback,
        output_callback_refcon: *mut c_void,
        session_out: *mut SessionRef,
    ) -> OSStatus;
    fn VTSessionSetProperty(session: SessionRef, key: CFStringRef, value: CFTypeRef) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: SessionRef) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: SessionRef,
        image_buffer: *mut c_void,
        pts: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(session: SessionRef, until: CMTime) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: SessionRef);

    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTVideoEncoderSpecification_EnableLowLatencyRateControl: CFStringRef;
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxFrameDelayCount: CFStringRef;
    static kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality: CFStringRef;
    static kVTCompressionPropertyKey_ColorPrimaries: CFStringRef;
    static kVTCompressionPropertyKey_TransferFunction: CFStringRef;
    static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
    static kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel: CFStringRef;
    static kVTProfileLevel_HEVC_Main_AutoLevel: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetDataBuffer(sbuf: *mut c_void) -> *mut c_void;
    fn CMSampleBufferGetFormatDescription(sbuf: *mut c_void) -> *mut c_void;
    fn CMSampleBufferGetSampleAttachmentsArray(sbuf: *mut c_void, create: u8) -> CFArrayRef;
    fn CMBlockBufferGetDataLength(bbuf: *mut c_void) -> usize;
    fn CMBlockBufferCopyDataBytes(
        bbuf: *mut c_void,
        offset: usize,
        length: usize,
        dest: *mut c_void,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        desc: *mut c_void,
        index: usize,
        pointer_out: *mut *const u8,
        size_out: *mut usize,
        count_out: *mut usize,
        nal_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        desc: *mut c_void,
        index: usize,
        pointer_out: *mut *const u8,
        size_out: *mut usize,
        count_out: *mut usize,
        nal_header_length_out: *mut i32,
    ) -> OSStatus;
    static kCMSampleAttachmentKey_NotSync: CFStringRef;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVPixelBufferCreate(
        allocator: *const c_void,
        width: usize,
        height: usize,
        pixel_format: u32,
        attributes: CFDictionaryRef,
        out: *mut *mut c_void,
    ) -> i32;
    fn CVPixelBufferLockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: *mut c_void) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pb: *mut c_void) -> usize;

    static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
    static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_601_4: CFStringRef;
}

const CODEC_H264: u32 = u32::from_be_bytes(*b"avc1");
const CODEC_HEVC: u32 = u32::from_be_bytes(*b"hvc1");
const PIXEL_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
/// The packet of a frame being encoded, from VideoToolbox's thread.
struct Output {
    status: OSStatus,
    data: Vec<u8>,
    key: bool,
}

/// What the output callback fills (behind the session's refcon).
struct Shared {
    codec: VideoCodec,
    out: Mutex<Outputs>,
    ready: Condvar,
}

#[derive(Default)]
struct Outputs {
    queue: VecDeque<Output>,
    /// Frames VideoToolbox has called back for (made or dropped).
    done: u64,
}

extern "C" fn on_output(
    refcon: *mut c_void,
    _frame: *mut c_void,
    status: OSStatus,
    _flags: u32,
    sample: *mut c_void,
) {
    // SAFETY: refcon is the `Shared` the encoder keeps alive (an Arc whose
    // raw pointer it holds) until the session is invalidated.
    let shared = unsafe { &*(refcon as *const Shared) };
    let output = if status != 0 || sample.is_null() {
        // A dropped frame (no sample) is not an error by itself.
        Output {
            status,
            data: Vec::new(),
            key: false,
        }
    } else {
        // SAFETY: a valid CMSampleBuffer for the duration of the callback.
        match unsafe { annex_b(shared.codec, sample) } {
            Some((data, key)) => Output {
                status: 0,
                data,
                key,
            },
            None => Output {
                status: -1,
                data: Vec::new(),
                key: false,
            },
        }
    };
    if let Ok(mut out) = shared.out.lock() {
        out.queue.push_back(output);
        out.done += 1;
    }
    shared.ready.notify_all();
}

/// The sample's NAL units in Annex B, the parameter sets first on a keyframe.
unsafe fn annex_b(codec: VideoCodec, sample: *mut c_void) -> Option<(Vec<u8>, bool)> {
    let key = {
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, 0);
        if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
            true
        } else {
            let dict = CFArrayGetValueAtIndex(attachments, 0) as CFDictionaryRef;
            let not_sync =
                CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync as *const c_void);
            not_sync.is_null() || !bool::from(CFBoolean::wrap_under_get_rule(not_sync as _))
        }
    };
    let block = CMSampleBufferGetDataBuffer(sample);
    if block.is_null() {
        return None;
    }
    let len = CMBlockBufferGetDataLength(block);
    let mut avcc = vec![0u8; len];
    if CMBlockBufferCopyDataBytes(block, 0, len, avcc.as_mut_ptr() as *mut c_void) != 0 {
        return None;
    }

    let desc = CMSampleBufferGetFormatDescription(sample);
    type GetParameterSet = unsafe extern "C" fn(
        *mut c_void,
        usize,
        *mut *const u8,
        *mut usize,
        *mut usize,
        *mut i32,
    ) -> OSStatus;
    let get: GetParameterSet = match codec {
        VideoCodec::H265 => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
        _ => CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    };
    let mut out = Vec::with_capacity(len + 256);
    let mut header_len: i32 = 4;
    if !desc.is_null() {
        let mut count = 0usize;
        let (mut p, mut n) = (ptr::null(), 0usize);
        if get(desc, 0, &mut p, &mut n, &mut count, &mut header_len) == 0 && key {
            for i in 0..count {
                if get(desc, i, &mut p, &mut n, ptr::null_mut(), ptr::null_mut()) == 0
                    && !p.is_null()
                {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(std::slice::from_raw_parts(p, n));
                }
            }
        }
    }
    let header_len = header_len.clamp(1, 4) as usize;
    let mut at = 0usize;
    while at + header_len <= avcc.len() {
        let mut nal = 0usize;
        for b in &avcc[at..at + header_len] {
            nal = (nal << 8) | *b as usize;
        }
        at += header_len;
        if nal == 0 || at + nal > avcc.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[at..at + nal]);
        at += nal;
    }
    Some((out, key))
}

fn status_err(what: &str, status: OSStatus) -> MediaError {
    MediaError::EncodeError(format!("VideoToolbox {what} failed (OSStatus {status})"))
}

pub struct VideoToolboxEncoder {
    session: SessionRef,
    shared: Option<Arc<Shared>>,
    codec: VideoCodec,
    fps: u32,
    width: u32,
    height: u32,
    force_keyframe: bool,
    /// Frames handed to VideoToolbox.
    submitted: u64,
    /// A BGRA pixel buffer for frames that come in memory.
    staging: *mut c_void,
}

// SAFETY: the session and the staging buffer are used from the thread that
// owns the encoder; VideoToolbox sessions may be used from any thread.
unsafe impl Send for VideoToolboxEncoder {}

impl VideoToolboxEncoder {
    pub fn new() -> Self {
        Self {
            session: ptr::null_mut(),
            shared: None,
            codec: VideoCodec::H264,
            fps: 60,
            width: 0,
            height: 0,
            force_keyframe: true,
            submitted: 0,
            staging: ptr::null_mut(),
        }
    }

    pub fn supports(codec: VideoCodec) -> bool {
        matches!(codec, VideoCodec::H264 | VideoCodec::H265)
    }

    fn set(&self, key: CFStringRef, value: &CFType, what: &str) -> bool {
        // SAFETY: a live session, a CF key and value.
        let status = unsafe { VTSessionSetProperty(self.session, key, value.as_CFTypeRef()) };
        if status != 0 {
            log::debug!("VideoToolbox: {what} not taken (OSStatus {status})");
        }
        status == 0
    }

    /// The session with low-latency rate control (Apple silicon), else
    /// without (Intel / AMD refuse it).
    fn create_session(
        &mut self,
        config: &EncoderConfig,
        codec_type: u32,
    ) -> Result<(), MediaError> {
        let shared = Arc::new(Shared {
            codec: config.codec,
            out: Mutex::new(Outputs::default()),
            ready: Condvar::new(),
        });
        // SAFETY: the framework's key constants.
        let (hw_enable, hw_require, low_latency) = unsafe {
            (
                CFString::wrap_under_get_rule(
                    kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
                ),
                CFString::wrap_under_get_rule(
                    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
                ),
                CFString::wrap_under_get_rule(
                    kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
                ),
            )
        };
        let yes = CFBoolean::true_value().as_CFType();
        let mut attempts = Vec::new();
        if config.low_latency {
            attempts.push(CFDictionary::from_CFType_pairs(&[
                (hw_enable.as_CFType(), yes.clone()),
                (hw_require.as_CFType(), yes.clone()),
                (low_latency.as_CFType(), yes.clone()),
            ]));
        }
        attempts.push(CFDictionary::from_CFType_pairs(&[
            (hw_enable.as_CFType(), yes.clone()),
            (hw_require.as_CFType(), yes.clone()),
        ]));
        if !config.hardware_only {
            attempts.push(CFDictionary::from_CFType_pairs(&[(
                hw_enable.as_CFType(),
                yes.clone(),
            )]));
        }
        let mut last = 0;
        for (i, spec) in attempts.iter().enumerate() {
            let mut session: SessionRef = ptr::null_mut();
            // SAFETY: valid arguments; the refcon outlives the session
            // (kept in `self.shared` until shutdown invalidates it).
            let status = unsafe {
                VTCompressionSessionCreate(
                    ptr::null(),
                    config.width as i32,
                    config.height as i32,
                    codec_type,
                    spec.as_concrete_TypeRef(),
                    ptr::null(),
                    ptr::null(),
                    on_output,
                    Arc::as_ptr(&shared) as *mut c_void,
                    &mut session,
                )
            };
            if status == 0 && !session.is_null() {
                log::info!(
                    "VideoToolbox session: {} {}x{}{}",
                    if config.codec == VideoCodec::H265 {
                        "HEVC"
                    } else {
                        "H.264"
                    },
                    config.width,
                    config.height,
                    match (config.low_latency, i) {
                        (true, 0) => ", low-latency rate control",
                        (_, n) if n == attempts.len() - 1 && !config.hardware_only => "",
                        _ => " (no low-latency rate control on this GPU)",
                    }
                );
                self.session = session;
                self.shared = Some(shared);
                return Ok(());
            }
            last = status;
        }
        Err(MediaError::EncoderInitFailed(format!(
            "VideoToolbox session creation failed (OSStatus {last})"
        )))
    }

    fn apply_bitrate(&self, kbps: u32) {
        let bps = kbps as i64 * 1000;
        // SAFETY: the framework's key constants.
        unsafe {
            self.set(
                kVTCompressionPropertyKey_AverageBitRate,
                &CFNumber::from(bps).as_CFType(),
                "AverageBitRate",
            );
            // At most the rate in any second (without the low-latency rate
            // control VideoToolbox overshot the average by a quarter).
            let limits = core_foundation::array::CFArray::from_CFTypes(&[
                CFNumber::from(bps / 8).as_CFType(),
                CFNumber::from(1i32).as_CFType(),
            ]);
            self.set(
                kVTCompressionPropertyKey_DataRateLimits,
                &limits.as_CFType(),
                "DataRateLimits",
            );
        }
    }

    /// A pixel buffer holding a BGRA frame from memory.
    fn stage_bgra(
        &mut self,
        data: &[u8],
        stride: usize,
        width: u32,
        height: u32,
    ) -> Result<*mut c_void, MediaError> {
        // SAFETY: CoreVideo calls on a buffer this encoder owns.
        unsafe {
            if self.staging.is_null() {
                let mut pb = ptr::null_mut();
                let status = CVPixelBufferCreate(
                    ptr::null(),
                    width as usize,
                    height as usize,
                    PIXEL_BGRA,
                    ptr::null(),
                    &mut pb,
                );
                if status != 0 || pb.is_null() {
                    return Err(status_err("pixel buffer creation", status));
                }
                self.staging = pb;
            }
            let pb = self.staging;
            if CVPixelBufferLockBaseAddress(pb, 0) != 0 {
                return Err(MediaError::EncodeError(
                    "cannot lock the pixel buffer".into(),
                ));
            }
            let base = CVPixelBufferGetBaseAddress(pb) as *mut u8;
            let row = CVPixelBufferGetBytesPerRow(pb);
            let copy = (width as usize * 4).min(row).min(stride);
            for y in 0..height as usize {
                if (y + 1) * stride > data.len() {
                    break;
                }
                ptr::copy_nonoverlapping(data.as_ptr().add(y * stride), base.add(y * row), copy);
            }
            CVPixelBufferUnlockBaseAddress(pb, 0);
            Ok(pb)
        }
    }

    fn take_outputs(&self, pts_us: u64) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        let Some(shared) = self.shared.as_ref() else {
            return Ok(vec![]);
        };
        let mut frames = Vec::new();
        let duration = 1_000_000 / self.fps.max(1) as u64;
        let mut out = shared
            .out
            .lock()
            .map_err(|_| MediaError::EncodeError("poisoned".into()))?;
        while let Some(o) = out.queue.pop_front() {
            if o.status != 0 {
                log::warn!(
                    "VideoToolbox could not encode a frame (OSStatus {})",
                    o.status
                );
                continue;
            }
            if o.data.is_empty() {
                continue;
            }
            frames.push(EncodedVideoFrame {
                data: o.data,
                frame_type: if o.key {
                    FrameType::Key
                } else {
                    FrameType::Inter
                },
                pts: pts_us,
                duration,
                codec: self.codec,
            });
        }
        Ok(frames)
    }
}

impl Default for VideoToolboxEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoEncoder for VideoToolboxEncoder {
    fn initialize(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        self.shutdown();
        let codec_type = match config.codec {
            VideoCodec::H264 => CODEC_H264,
            VideoCodec::H265 => CODEC_HEVC,
            other => {
                return Err(MediaError::EncoderInitFailed(format!(
                    "VideoToolbox here makes H.264 and HEVC, not {other:?}"
                )))
            }
        };
        if config.yuv444 {
            return Err(MediaError::EncoderInitFailed(
                "VideoToolbox: no 4:4:4 here".into(),
            ));
        }
        self.codec = config.codec;
        self.fps = config.fps.max(1);
        self.width = config.width;
        self.height = config.height;
        self.submitted = 0;
        self.create_session(config, codec_type)?;

        // SAFETY: the framework's key and value constants.
        unsafe {
            let yes = CFBoolean::true_value().as_CFType();
            let no = CFBoolean::false_value().as_CFType();
            self.set(kVTCompressionPropertyKey_RealTime, &yes, "RealTime");
            self.set(
                kVTCompressionPropertyKey_AllowFrameReordering,
                &no,
                "AllowFrameReordering",
            );
            self.set(
                kVTCompressionPropertyKey_MaxFrameDelayCount,
                &CFNumber::from(0i32).as_CFType(),
                "MaxFrameDelayCount",
            );
            self.set(
                kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                &yes,
                "PrioritizeEncodingSpeedOverQuality",
            );
            let profile = match config.codec {
                // The SDP's 42e0xx (constrained baseline).
                VideoCodec::H265 => kVTProfileLevel_HEVC_Main_AutoLevel,
                _ => kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel,
            };
            self.set(
                kVTCompressionPropertyKey_ProfileLevel,
                &CFString::wrap_under_get_rule(profile).as_CFType(),
                "ProfileLevel",
            );
            self.set(
                kVTCompressionPropertyKey_ExpectedFrameRate,
                &CFNumber::from(self.fps as i32).as_CFType(),
                "ExpectedFrameRate",
            );
            let interval = match config.keyframe_interval {
                KEYFRAME_INTERVAL_ON_DEMAND => i32::MAX,
                0 => (self.fps * 2) as i32,
                n => n.min(i32::MAX as u32) as i32,
            };
            self.set(
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                &CFNumber::from(interval).as_CFType(),
                "MaxKeyFrameInterval",
            );
            // ScreenCaptureKit's 420v is BT.709, video range.
            let matrix = if config.colorspace.colorspace == crate::colorspace::Colorspace::Rec601 {
                kCVImageBufferYCbCrMatrix_ITU_R_601_4
            } else {
                kCVImageBufferYCbCrMatrix_ITU_R_709_2
            };
            self.set(
                kVTCompressionPropertyKey_ColorPrimaries,
                &CFString::wrap_under_get_rule(kCVImageBufferColorPrimaries_ITU_R_709_2)
                    .as_CFType(),
                "ColorPrimaries",
            );
            self.set(
                kVTCompressionPropertyKey_TransferFunction,
                &CFString::wrap_under_get_rule(kCVImageBufferTransferFunction_ITU_R_709_2)
                    .as_CFType(),
                "TransferFunction",
            );
            self.set(
                kVTCompressionPropertyKey_YCbCrMatrix,
                &CFString::wrap_under_get_rule(matrix).as_CFType(),
                "YCbCrMatrix",
            );
        }
        self.apply_bitrate(config.bitrate_kbps);
        // SAFETY: a live session.
        let status = unsafe { VTCompressionSessionPrepareToEncodeFrames(self.session) };
        if status != 0 {
            log::debug!("VideoToolbox PrepareToEncodeFrames: OSStatus {status}");
        }
        self.force_keyframe = true;
        log::info!(
            "VideoToolbox encoder ready: {}x{} @{}fps {}kbps",
            config.width,
            config.height,
            self.fps,
            config.bitrate_kbps
        );
        Ok(())
    }

    fn encode(
        &mut self,
        buffer: &GpuBuffer,
        pts_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        if self.session.is_null() {
            return Err(MediaError::EncodeError(
                "VideoToolbox encoder is not initialized".into(),
            ));
        }
        let image = match buffer {
            GpuBuffer::CVPixelBuffer { pixel_buffer } => *pixel_buffer,
            GpuBuffer::CpuBuffer {
                data,
                stride,
                format: PixelFormat::BGRA,
                width,
                height,
                ..
            } => self.stage_bgra(data, *stride as usize, *width, *height)?,
            other => {
                return Err(MediaError::EncodeError(format!(
                    "VideoToolbox cannot encode {other:?}"
                )));
            }
        };
        let pts = CMTime::micros(pts_us);
        let options = if self.force_keyframe {
            // SAFETY: the framework's key constant.
            let key =
                unsafe { CFString::wrap_under_get_rule(kVTEncodeFrameOptionKey_ForceKeyFrame) };
            Some(CFDictionary::from_CFType_pairs(&[(
                key.as_CFType(),
                CFBoolean::true_value().as_CFType(),
            )]))
        } else {
            None
        };
        // SAFETY: a live session and pixel buffer (VideoToolbox retains it
        // while it encodes).
        unsafe {
            let status = VTCompressionSessionEncodeFrame(
                self.session,
                image,
                pts,
                CMTime::INVALID,
                options
                    .as_ref()
                    .map_or(ptr::null(), |o| o.as_concrete_TypeRef()),
                ptr::null_mut(),
                ptr::null_mut(),
            );
            if status != 0 {
                return Err(status_err("EncodeFrame", status));
            }
        }
        self.submitted += 1;
        self.force_keyframe = false;
        // This frame's packet now, not with the next frame. HEVC: told to
        // finish it (CompleteFrames); without that the encoder held frames
        // back. H.264: waited for (its output callback), since CompleteFrames
        // ends the sequence and the H.264 encoder of AMD Macs then made every
        // frame an IDR (64 KB each where a P frame takes a few).
        if self.codec == VideoCodec::H265 {
            // SAFETY: a live session.
            let status = unsafe { VTCompressionSessionCompleteFrames(self.session, pts) };
            if status != 0 {
                return Err(status_err("CompleteFrames", status));
            }
        } else if let Some(shared) = self.shared.as_ref() {
            let limit = Duration::from_millis(100);
            let out = shared
                .out
                .lock()
                .map_err(|_| MediaError::EncodeError("poisoned".into()))?;
            let (_out, timeout) = shared
                .ready
                .wait_timeout_while(out, limit, |o| o.done < self.submitted)
                .map_err(|_| MediaError::EncodeError("poisoned".into()))?;
            if timeout.timed_out() {
                log::debug!(
                    "VideoToolbox: frame not out after {limit:?}; it goes with a later one"
                );
            }
        }
        self.take_outputs(pts_us)
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), MediaError> {
        if !self.session.is_null() {
            self.apply_bitrate(bitrate_kbps);
        }
        Ok(())
    }

    fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.fps = fps.max(1);
        if !self.session.is_null() {
            // SAFETY: the framework's key constant.
            unsafe {
                self.set(
                    kVTCompressionPropertyKey_ExpectedFrameRate,
                    &CFNumber::from(self.fps as i32).as_CFType(),
                    "ExpectedFrameRate",
                );
            }
        }
        Ok(())
    }

    fn encoder_info(&self) -> EncoderInfo {
        EncoderInfo {
            name: match self.codec {
                VideoCodec::H265 => "videotoolbox_hevc",
                _ => "videotoolbox_h264",
            }
            .to_string(),
            hw_type: HwAccelType::VideoToolbox,
            supported_codecs: vec![VideoCodec::H264, VideoCodec::H265],
        }
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        if self.session.is_null() {
            return Ok(vec![]);
        }
        // SAFETY: a live session; INVALID completes every pending frame.
        unsafe { VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID) };
        self.take_outputs(0)
    }

    fn shutdown(&mut self) {
        // SAFETY: the session and buffer this encoder created; invalidating
        // waits for VideoToolbox to stop calling back before `shared` goes.
        unsafe {
            if !self.session.is_null() {
                VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID);
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session as CFTypeRef);
                self.session = ptr::null_mut();
            }
            if !self.staging.is_null() {
                CFRelease(self.staging as CFTypeRef);
                self.staging = ptr::null_mut();
            }
        }
        self.shared = None;
    }
}

impl Drop for VideoToolboxEncoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}
