//! Video encoding subsystem.
//!
//! This module defines the [`VideoEncoder`] trait for encoding captured GPU
//! frames into a compressed bitstream (e.g., Annex-B H.264). The primary
//! implementation wraps FFmpeg's hardware-accelerated encoders (VAAPI, NVENC,
//! QSV, AMF, VideoToolbox).
//!
//! Use [`create_encoder`] to obtain the best available encoder for the current
//! platform, or [`list_available_encoders`] to enumerate all detected hardware
//! encoders.

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub mod d3d11_rgb_to_nv12;
pub mod ffmpeg;
// The native NVENC encoder's configuration and the NVENC API bindings it
// fills. Used by windows_nvenc.rs; compiled for the tests everywhere (the
// configuration is pure, and the bindings' layout assertions hold on any
// 64-bit target).
#[cfg(any(target_os = "windows", test))]
mod nvenc_config;
// The same configuration against a real NVIDIA driver (ignored tests).
#[cfg(all(test, target_os = "linux"))]
mod nvenc_hw_test;
// The Windows encoder itself against a real NVIDIA driver (ignored tests).
#[cfg(all(test, target_os = "windows"))]
mod nvenc_d3d11_hw_test;
#[cfg(any(target_os = "windows", test))]
mod nvenc_sys;
// The native Quick Sync encoder's configuration and the VPL API bindings it
// fills. Used by windows_qsv.rs; compiled for the tests everywhere (the
// configuration is pure, and the bindings' layout assertions hold on any
// 64-bit target).
#[cfg(any(target_os = "windows", test))]
mod qsv_config;
#[cfg(any(target_os = "windows", test))]
mod qsv_sys;
// The same configuration against a real Intel driver (ignored tests).
#[cfg(all(test, target_os = "linux"))]
mod qsv_hw_test;
pub mod sunshine_tables;
#[cfg(target_os = "linux")]
pub mod vaapi_dmabuf;
#[cfg(target_os = "macos")]
pub mod videotoolbox;
#[cfg(target_os = "windows")]
pub mod windows_amf;
#[cfg(target_os = "windows")]
pub mod windows_nvenc;
#[cfg(target_os = "windows")]
pub mod windows_qsv;

use crate::capture::gpu_buffer::GpuBuffer;
use crate::error::MediaError;
use crate::types::*;

/// [`EncoderConfig::keyframe_interval`] value meaning "no periodic IDR":
/// keyframes are only produced on request (`request_keyframe`, e.g. on PLI).
pub const KEYFRAME_INTERVAL_ON_DEMAND: u32 = u32::MAX;

/// Configuration for initializing a [`VideoEncoder`].
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    /// Video codec to encode.
    pub codec: VideoCodec,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Target frame rate.
    pub fps: u32,
    /// Target bitrate in kbps.
    pub bitrate_kbps: u32,
    /// Enable low-latency tuning (disables look-ahead, reduces buffering).
    pub low_latency: bool,
    /// Keyframe interval in frames. `0` means automatic (`2 × fps`).
    pub keyframe_interval: u32,
    /// Preferred hardware acceleration type, or `None` for auto-detection.
    pub preferred_hw: Option<HwAccelType>,
    /// Force the FFmpeg backend even when a native Windows backend is available.
    pub force_ffmpeg: bool,
    /// Optional Direct3D11 device pointer (cast to usize) for Windows zero-copy GPU encoding.
    pub d3d11_device: Option<usize>,
    /// Optional Direct3D11 device context pointer (cast to usize) for Windows zero-copy GPU encoding.
    pub d3d11_context: Option<usize>,
    /// Full-resolution chroma (YUV 4:4:4). H.264: NVENC and libx264. HEVC:
    /// the native Windows NVENC encoder. An encoder that cannot produce it
    /// encodes 4:2:0 ([`VideoEncoder::yuv444`] says which it is).
    pub yuv444: bool,
    /// Colourspace, range and bit depth to convert to and to signal
    /// (Sunshine `encode_device->colorspace`, video.cpp:2040).
    pub colorspace: crate::colorspace::StreamColorspace,
    /// Try hardware encoders only (no software fallback). For probes that
    /// only want to know whether a hardware encoder opens: opening a software
    /// encoder there costs much memory for nothing (libsvtav1 at 1080p60
    /// takes about 1 GB, and the allocator keeps it after the encoder closes).
    pub hardware_only: bool,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 10_000,
            low_latency: true,
            keyframe_interval: 0,
            preferred_hw: None,
            force_ffmpeg: false,
            d3d11_device: None,
            d3d11_context: None,
            yuv444: false,
            colorspace: crate::colorspace::from_client_config(
                crate::types::DEFAULT_ENCODER_CSC_MODE,
                0,
                false,
            ),
            hardware_only: false,
        }
    }
}

/// Trait for hardware-accelerated video encoders.
///
/// Implementations consume GPU-resident buffers from the capture subsystem and
/// produce encoded video frames. The encoder is designed to be driven from a
/// single thread/task; `Send` is required so the owning task can migrate between
/// executor threads.
pub trait VideoEncoder: Send {
    /// Initialize the encoder with the given configuration.
    ///
    /// Must be called before [`encode`](Self::encode). May probe the system for
    /// available hardware and select the best encoder automatically.
    fn initialize(&mut self, config: &EncoderConfig) -> Result<(), MediaError>;

    /// Encode a single GPU frame.
    ///
    /// Returns zero or more encoded frames (encoders may buffer internally).
    fn encode(
        &mut self,
        buffer: &GpuBuffer,
        pts_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError>;

    /// Request that the next encoded frame be an IDR/keyframe.
    fn request_keyframe(&mut self);

    /// Dynamically change the target bitrate.
    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), MediaError>;

    /// Dynamically change the target frame rate.
    fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        let _ = fps;
        Ok(())
    }

    /// Return metadata about this encoder instance.
    fn encoder_info(&self) -> EncoderInfo;

    /// Whether the stream being produced is 4:4:4. A 4:4:4 request an
    /// encoder cannot meet is encoded 4:2:0 (see each encoder).
    fn yuv444(&self) -> bool {
        false
    }

    /// Flush any internally buffered frames.
    fn flush(&mut self) -> Result<Vec<EncodedVideoFrame>, MediaError>;

    /// Shut down the encoder and release all resources.
    fn shutdown(&mut self);
}

#[cfg(target_os = "windows")]
enum WindowsEncoderBackend {
    NativeNvenc(windows_nvenc::WindowsNvencEncoder),
    NativeAmf(windows_amf::WindowsAmfEncoder),
    NativeQsv(windows_qsv::WindowsQsvEncoder),
    Ffmpeg(ffmpeg::FfmpegEncoder),
}

#[cfg(target_os = "windows")]
struct WindowsAutoEncoder {
    backend: Option<WindowsEncoderBackend>,
}

#[cfg(target_os = "windows")]
impl WindowsAutoEncoder {
    fn new() -> Self {
        Self { backend: None }
    }

    fn detected_d3d11_hw(config: &EncoderConfig) -> Option<HwAccelType> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::ID3D11Device;
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;

        let device_ptr = config.d3d11_device? as *mut std::ffi::c_void;
        unsafe {
            let device = std::mem::ManuallyDrop::new(ID3D11Device::from_raw(device_ptr));
            let dxgi_device: IDXGIDevice = (*device).cast().ok()?;
            let adapter = dxgi_device.GetAdapter().ok()?;
            let desc = adapter.GetDesc().ok()?;
            match desc.VendorId {
                0x10DE => Some(HwAccelType::Nvenc),
                0x1002 => Some(HwAccelType::Amf),
                0x8086 => Some(HwAccelType::Qsv),
                _ => None,
            }
        }
    }

    fn has_d3d11_pair(config: &EncoderConfig) -> bool {
        config.d3d11_device.is_some() && config.d3d11_context.is_some()
    }

    /// The native NVENC encoder takes H.264, HEVC and AV1; whether the GPU
    /// has the codec it finds out when it opens its session.
    fn supports_native_d3d11_nvenc(config: &EncoderConfig) -> bool {
        nvenc_config::supports_codec(config.codec) && Self::has_d3d11_pair(config)
    }

    fn supports_native_d3d11_amf(config: &EncoderConfig) -> bool {
        matches!(
            config.codec,
            VideoCodec::H264 | VideoCodec::H265 | VideoCodec::AV1
        ) && Self::has_d3d11_pair(config)
    }

    fn supports_native_d3d11_qsv(config: &EncoderConfig) -> bool {
        matches!(
            config.codec,
            VideoCodec::H264 | VideoCodec::H265 | VideoCodec::AV1
        ) && Self::has_d3d11_pair(config)
    }

    fn should_try_native_nvenc(config: &EncoderConfig) -> bool {
        if config.force_ffmpeg || !Self::supports_native_d3d11_nvenc(config) {
            return false;
        }

        match config.preferred_hw {
            Some(HwAccelType::Nvenc) => true,
            Some(_) => false,
            None => Self::detected_d3d11_hw(config).map_or(false, |hw| hw == HwAccelType::Nvenc),
        }
    }

    fn should_try_native_amf(config: &EncoderConfig) -> bool {
        if config.force_ffmpeg || !Self::supports_native_d3d11_amf(config) {
            return false;
        }

        match config.preferred_hw {
            Some(HwAccelType::Amf) => true,
            Some(_) => false,
            None => Self::detected_d3d11_hw(config).map_or(false, |hw| hw == HwAccelType::Amf),
        }
    }

    fn should_try_native_qsv(config: &EncoderConfig) -> bool {
        if config.force_ffmpeg || !Self::supports_native_d3d11_qsv(config) {
            return false;
        }

        match config.preferred_hw {
            Some(HwAccelType::Qsv) => true,
            Some(_) => false,
            None => Self::detected_d3d11_hw(config).map_or(false, |hw| hw == HwAccelType::Qsv),
        }
    }
}

#[cfg(target_os = "windows")]
impl VideoEncoder for WindowsAutoEncoder {
    fn initialize(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        if config.force_ffmpeg {
            log::info!(
                "FFmpeg encoder backend explicitly requested; skipping native Windows encoders"
            );
            let mut encoder = ffmpeg::FfmpegEncoder::new()?;
            encoder.initialize(config)?;
            self.backend = Some(WindowsEncoderBackend::Ffmpeg(encoder));
            return Ok(());
        }

        if Self::should_try_native_nvenc(config) {
            match windows_nvenc::WindowsNvencEncoder::new().and_then(|mut encoder| {
                encoder.initialize(config)?;
                Ok(encoder)
            }) {
                Ok(encoder) => {
                    log::info!("Selected native Windows NVENC D3D11 encoder");
                    self.backend = Some(WindowsEncoderBackend::NativeNvenc(encoder));
                    return Ok(());
                }
                Err(err) if nvenc_config::is_no_encoder_error(&err.to_string()) => {
                    // The GPU has no encoder for this codec (AV1 on an older
                    // card): nothing failed, and FFmpeg's encoder for the
                    // same GPU would only be refused the same way.
                    log::info!("Native Windows NVENC: {}", err);
                    return Err(err);
                }
                Err(err) => {
                    log::warn!("Native Windows NVENC initialization failed: {}", err);
                }
            }
        }

        // Set when FFmpeg was already asked and had nothing usable: asking
        // it again below would only repeat its errors.
        let mut ffmpeg_had_nothing = None;

        if Self::should_try_native_amf(config) {
            // AMD goes through FFmpeg's AMF encoders on D3D11 frames, as in
            // Sunshine (`amdvce`, video.cpp:983-1092). The hand-written AMF
            // encoder below stays for one release as the fallback for H.264
            // (it cannot create HEVC or AV1).
            let ffmpeg_config = EncoderConfig {
                preferred_hw: Some(HwAccelType::Amf),
                ..config.clone()
            };
            match ffmpeg::FfmpegEncoder::new().and_then(|mut encoder| {
                encoder.initialize(&ffmpeg_config)?;
                Ok(encoder)
            }) {
                Ok(encoder) if encoder.encoder_info().hw_type == HwAccelType::Amf => {
                    log::info!(
                        "Selected FFmpeg AMF encoder ({})",
                        encoder.encoder_info().name
                    );
                    self.backend = Some(WindowsEncoderBackend::Ffmpeg(encoder));
                    return Ok(());
                }
                Ok(mut encoder) => {
                    log::warn!(
                        "FFmpeg picked {} instead of AMF; trying the native AMF encoder",
                        encoder.encoder_info().name
                    );
                    encoder.shutdown();
                }
                Err(err) => {
                    log::warn!("FFmpeg AMF initialization failed: {}", err);
                    ffmpeg_had_nothing = Some(err);
                }
            }
            match windows_amf::WindowsAmfEncoder::new().and_then(|mut encoder| {
                encoder.initialize(config)?;
                Ok(encoder)
            }) {
                Ok(encoder) => {
                    log::info!("Selected native Windows AMF D3D11 encoder");
                    self.backend = Some(WindowsEncoderBackend::NativeAmf(encoder));
                    return Ok(());
                }
                Err(err) => {
                    log::warn!("Native Windows AMF initialization failed: {}", err);
                }
            }
        }

        if Self::should_try_native_qsv(config) {
            match windows_qsv::WindowsQsvEncoder::new().and_then(|mut encoder| {
                encoder.initialize(config)?;
                Ok(encoder)
            }) {
                Ok(encoder) => {
                    log::info!("Selected native Windows QSV D3D11 encoder");
                    self.backend = Some(WindowsEncoderBackend::NativeQsv(encoder));
                    return Ok(());
                }
                Err(err) => {
                    log::warn!("Native Windows QSV initialization failed: {}", err);
                }
            }
        }

        // No native encoder fits this adapter (a virtual or basic display
        // adapter, a GPU without the codec) or the one that fits did not
        // start: FFmpeg picks what its build has, down to software H.264,
        // which reads the captured texture back to memory. A slow stream is
        // better than none.
        let fallback = match ffmpeg_had_nothing {
            Some(err) => Err(err),
            None => ffmpeg::FfmpegEncoder::new().and_then(|mut encoder| {
                encoder.initialize(config)?;
                Ok(encoder)
            }),
        };
        match fallback {
            Ok(encoder) => {
                log::warn!(
                    "No native Windows encoder started (none fits the adapter, or the one that fits failed: see above): using FFmpeg's {}",
                    encoder.encoder_info().name
                );
                self.backend = Some(WindowsEncoderBackend::Ffmpeg(encoder));
                Ok(())
            }
            Err(err) => {
                let adapter = Self::detected_d3d11_hw(config);
                let native = match (config.preferred_hw, adapter) {
                    (Some(HwAccelType::Qsv), _) | (_, Some(HwAccelType::Qsv)) => {
                        "native Intel/QSV encoding needs libvpl.dll and a successful initialization"
                    }
                    (Some(HwAccelType::Nvenc), _) | (_, Some(HwAccelType::Nvenc)) => {
                        "native NVENC needs a D3D11 device/context and a successful initialization"
                    }
                    (Some(HwAccelType::Amf), _) | (_, Some(HwAccelType::Amf)) => {
                        "native AMF needs a D3D11 device/context and a successful initialization"
                    }
                    _ => "no native Windows encoder fits this adapter",
                };
                Err(MediaError::EncoderInitFailed(format!(
                    "{native}; FFmpeg had no usable encoder either ({err})"
                )))
            }
        }
    }

    fn encode(
        &mut self,
        buffer: &GpuBuffer,
        pts_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        match self.backend.as_mut() {
            Some(WindowsEncoderBackend::NativeNvenc(encoder)) => encoder.encode(buffer, pts_us),
            Some(WindowsEncoderBackend::NativeAmf(encoder)) => encoder.encode(buffer, pts_us),
            Some(WindowsEncoderBackend::NativeQsv(encoder)) => encoder.encode(buffer, pts_us),
            Some(WindowsEncoderBackend::Ffmpeg(encoder)) => encoder.encode(buffer, pts_us),
            None => Err(MediaError::EncoderNotInitialized),
        }
    }

    fn request_keyframe(&mut self) {
        match self.backend.as_mut() {
            Some(WindowsEncoderBackend::NativeNvenc(encoder)) => encoder.request_keyframe(),
            Some(WindowsEncoderBackend::NativeAmf(encoder)) => encoder.request_keyframe(),
            Some(WindowsEncoderBackend::NativeQsv(encoder)) => encoder.request_keyframe(),
            Some(WindowsEncoderBackend::Ffmpeg(encoder)) => encoder.request_keyframe(),
            None => {}
        }
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), MediaError> {
        match self.backend.as_mut() {
            Some(WindowsEncoderBackend::NativeNvenc(encoder)) => encoder.set_bitrate(bitrate_kbps),
            Some(WindowsEncoderBackend::NativeAmf(encoder)) => encoder.set_bitrate(bitrate_kbps),
            Some(WindowsEncoderBackend::NativeQsv(encoder)) => encoder.set_bitrate(bitrate_kbps),
            Some(WindowsEncoderBackend::Ffmpeg(encoder)) => encoder.set_bitrate(bitrate_kbps),
            None => Err(MediaError::EncoderNotInitialized),
        }
    }

    fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        match self.backend.as_mut() {
            Some(WindowsEncoderBackend::NativeNvenc(encoder)) => encoder.set_fps(fps),
            Some(WindowsEncoderBackend::NativeAmf(encoder)) => encoder.set_fps(fps),
            Some(WindowsEncoderBackend::NativeQsv(encoder)) => encoder.set_fps(fps),
            Some(WindowsEncoderBackend::Ffmpeg(encoder)) => encoder.set_fps(fps),
            None => Err(MediaError::EncoderNotInitialized),
        }
    }

    fn encoder_info(&self) -> EncoderInfo {
        match self.backend.as_ref() {
            Some(WindowsEncoderBackend::NativeNvenc(encoder)) => encoder.encoder_info(),
            Some(WindowsEncoderBackend::NativeAmf(encoder)) => encoder.encoder_info(),
            Some(WindowsEncoderBackend::NativeQsv(encoder)) => encoder.encoder_info(),
            Some(WindowsEncoderBackend::Ffmpeg(encoder)) => encoder.encoder_info(),
            None => EncoderInfo {
                name: "uninitialized".to_string(),
                hw_type: HwAccelType::Software,
                supported_codecs: vec![],
            },
        }
    }

    fn yuv444(&self) -> bool {
        match self.backend.as_ref() {
            Some(WindowsEncoderBackend::NativeNvenc(encoder)) => encoder.yuv444(),
            Some(WindowsEncoderBackend::Ffmpeg(encoder)) => encoder.yuv444(),
            _ => false,
        }
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        match self.backend.as_mut() {
            Some(WindowsEncoderBackend::NativeNvenc(encoder)) => encoder.flush(),
            Some(WindowsEncoderBackend::NativeAmf(encoder)) => encoder.flush(),
            Some(WindowsEncoderBackend::NativeQsv(encoder)) => encoder.flush(),
            Some(WindowsEncoderBackend::Ffmpeg(encoder)) => encoder.flush(),
            None => Ok(vec![]),
        }
    }

    fn shutdown(&mut self) {
        if let Some(backend) = self.backend.as_mut() {
            match backend {
                WindowsEncoderBackend::NativeNvenc(encoder) => encoder.shutdown(),
                WindowsEncoderBackend::NativeAmf(encoder) => encoder.shutdown(),
                WindowsEncoderBackend::NativeQsv(encoder) => encoder.shutdown(),
                WindowsEncoderBackend::Ffmpeg(encoder) => encoder.shutdown(),
            }
        }
        self.backend = None;
    }
}

/// Return a human-readable D3D11 adapter description for a borrowed device pointer.
#[cfg(target_os = "windows")]
pub fn describe_d3d11_device(device_ptr: Option<usize>) -> Option<String> {
    use std::mem::ManuallyDrop;
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::ID3D11Device;
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;

    let device_ptr = device_ptr? as *mut std::ffi::c_void;
    unsafe {
        let device = ManuallyDrop::new(ID3D11Device::from_raw(device_ptr));
        let dxgi_device: IDXGIDevice = (*device).cast().ok()?;
        let adapter = dxgi_device.GetAdapter().ok()?;
        let desc = adapter.GetDesc().ok()?;
        let name = String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .trim()
            .to_string();
        if name.is_empty() {
            Some(format!(
                "Unknown GPU (vendor={:#06x}, device={:#06x})",
                desc.VendorId, desc.DeviceId
            ))
        } else {
            Some(format!(
                "{} (vendor={:#06x}, device={:#06x})",
                name, desc.VendorId, desc.DeviceId
            ))
        }
    }
}

/// Return a human-readable GPU description when the platform exposes one.
#[cfg(not(target_os = "windows"))]
pub fn describe_d3d11_device(_device_ptr: Option<usize>) -> Option<String> {
    None
}

/// Return a human-readable GPU description for the active host.
/// Opens a real encoder for `codec` at the given size and immediately drops
/// it, returning the encoder that worked (the same choice a pipeline would
/// make). FFmpeg listing an encoder (e.g. `hevc_vaapi`) does not mean the
/// GPU driver accepts it, so callers use this before offering a codec.
pub fn probe_encoder(codec: VideoCodec, width: u32, height: u32, fps: u32) -> Option<EncoderInfo> {
    probe_encoder_with(codec, width, height, fps, false)
}

/// Like [`probe_encoder`], trying hardware encoders only: `None` when no
/// hardware encoder opens (a software one is never opened to find out).
/// macOS: H.264 / HEVC through VideoToolbox itself ([`videotoolbox`]: each
/// frame's packet as soon as it is made), FFmpeg for the rest (AV1, 4:4:4)
/// and when that fails. `LUNARIS_MAC_ENCODER=ffmpeg` keeps to FFmpeg.
#[cfg(target_os = "macos")]
enum MacEncoderBackend {
    Native(videotoolbox::VideoToolboxEncoder),
    Ffmpeg(ffmpeg::FfmpegEncoder),
}

#[cfg(target_os = "macos")]
struct MacAutoEncoder {
    backend: Option<MacEncoderBackend>,
}

#[cfg(target_os = "macos")]
impl MacAutoEncoder {
    fn backend(&mut self) -> Result<&mut dyn VideoEncoder, MediaError> {
        match self.backend.as_mut() {
            Some(MacEncoderBackend::Native(e)) => Ok(e),
            Some(MacEncoderBackend::Ffmpeg(e)) => Ok(e),
            None => Err(MediaError::EncoderNotInitialized),
        }
    }
}

#[cfg(target_os = "macos")]
impl VideoEncoder for MacAutoEncoder {
    fn initialize(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        self.shutdown();
        let wants_ffmpeg = config.force_ffmpeg
            || std::env::var("LUNARIS_MAC_ENCODER").is_ok_and(|v| v.eq_ignore_ascii_case("ffmpeg"));
        if !wants_ffmpeg
            && !(config.yuv444 && config.codec == VideoCodec::H264)
            && videotoolbox::VideoToolboxEncoder::supports(config.codec)
        {
            let mut encoder = videotoolbox::VideoToolboxEncoder::new();
            match encoder.initialize(config) {
                Ok(()) => {
                    self.backend = Some(MacEncoderBackend::Native(encoder));
                    return Ok(());
                }
                Err(e) => log::warn!("VideoToolbox encoder: {e}; using FFmpeg's"),
            }
        }
        let mut encoder = ffmpeg::FfmpegEncoder::new()?;
        encoder.initialize(config)?;
        self.backend = Some(MacEncoderBackend::Ffmpeg(encoder));
        Ok(())
    }

    fn encode(
        &mut self,
        buffer: &GpuBuffer,
        pts_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        self.backend()?.encode(buffer, pts_us)
    }

    fn request_keyframe(&mut self) {
        if let Ok(e) = self.backend() {
            e.request_keyframe();
        }
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), MediaError> {
        self.backend()?.set_bitrate(bitrate_kbps)
    }

    fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.backend()?.set_fps(fps)
    }

    fn encoder_info(&self) -> EncoderInfo {
        match self.backend.as_ref() {
            Some(MacEncoderBackend::Native(e)) => e.encoder_info(),
            Some(MacEncoderBackend::Ffmpeg(e)) => e.encoder_info(),
            None => EncoderInfo {
                name: "none".into(),
                hw_type: HwAccelType::VideoToolbox,
                supported_codecs: vec![],
            },
        }
    }

    fn yuv444(&self) -> bool {
        match self.backend.as_ref() {
            Some(MacEncoderBackend::Ffmpeg(e)) => e.yuv444(),
            _ => false,
        }
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        match self.backend() {
            Ok(e) => e.flush(),
            Err(_) => Ok(vec![]),
        }
    }

    fn shutdown(&mut self) {
        if let Ok(e) = self.backend() {
            e.shutdown();
        }
        self.backend = None;
    }
}

pub fn probe_hardware_encoder(
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
) -> Option<EncoderInfo> {
    probe_encoder_with(codec, width, height, fps, true)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn probe_encoder_with(
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    hardware_only: bool,
) -> Option<EncoderInfo> {
    let mut encoder = create_encoder().ok()?;
    let config = EncoderConfig {
        codec,
        width,
        height,
        fps,
        bitrate_kbps: 8_000,
        keyframe_interval: KEYFRAME_INTERVAL_ON_DEMAND,
        hardware_only,
        ..EncoderConfig::default()
    };
    match encoder.initialize(&config) {
        Ok(()) => Some(encoder.encoder_info()),
        Err(e) => {
            log::info!(
                "Encoder probe for {:?} {}x{}: no usable encoder ({})",
                codec,
                width,
                height,
                e
            );
            None
        }
    }
}

/// Windows counterpart of the probe above: opens the encoder a session would
/// use for `codec` (through [`create_encoder`], so FFmpeg AMF on AMD and the
/// native NVENC / QSV encoders elsewhere) at the given size, then shuts it
/// down. Those encoders need a D3D11 device, so one is created with the
/// capture backend's own routine; Sunshine's `probe_encoders` likewise probes
/// against its real display device (`reset_display`, video.cpp).
#[cfg(target_os = "windows")]
fn probe_encoder_with(
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    hardware_only: bool,
) -> Option<EncoderInfo> {
    use windows::core::Interface;

    let (device, context) = match crate::capture::windows::DxgiCapture::create_d3d11_device() {
        Ok(pair) => pair,
        Err(e) => {
            log::info!(
                "Encoder probe for {:?} {}x{}: no D3D11 device ({})",
                codec,
                width,
                height,
                e
            );
            return None;
        }
    };
    let config = EncoderConfig {
        codec,
        width,
        height,
        fps,
        bitrate_kbps: 8_000,
        keyframe_interval: KEYFRAME_INTERVAL_ON_DEMAND,
        d3d11_device: Some(device.as_raw() as usize),
        d3d11_context: Some(context.as_raw() as usize),
        hardware_only,
        ..EncoderConfig::default()
    };
    let result = create_encoder().and_then(|mut encoder| match encoder.initialize(&config) {
        Ok(()) => {
            let info = encoder.encoder_info();
            // Encoder first, device afterwards, as the pipeline does on shutdown.
            encoder.shutdown();
            Ok(info)
        }
        Err(e) => {
            encoder.shutdown();
            Err(e)
        }
    });
    drop(context);
    drop(device);
    match result {
        Ok(info) => Some(info),
        Err(e) => {
            log::info!(
                "Encoder probe for {:?} {}x{}: no usable encoder ({})",
                codec,
                width,
                height,
                e
            );
            None
        }
    }
}

pub fn describe_host_gpu(d3d11_device: Option<usize>) -> Option<String> {
    #[cfg(not(target_os = "windows"))]
    let _ = d3d11_device;

    #[cfg(target_os = "windows")]
    {
        return describe_d3d11_device(d3d11_device);
    }

    #[cfg(target_os = "linux")]
    {
        return describe_linux_gpu();
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = d3d11_device;
        None
    }
}

/// Describe the GPU the given encoder actually runs on.
///
/// On multi-GPU Linux hosts [`describe_host_gpu`] reports the first NVIDIA
/// card even when VAAPI encodes on the AMD/Intel GPU driving the displays;
/// this picks the device matching the encoder backend instead.
pub fn describe_encoder_gpu(hw_type: HwAccelType, d3d11_device: Option<usize>) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let specific = match hw_type {
            HwAccelType::Vaapi => crate::capture::dmabuf_caps::display_render_node()
                .and_then(|node| describe_drm_device(&render_node_device_dir(&node))),
            HwAccelType::Nvenc => describe_nvidia_proc_gpu(),
            HwAccelType::Qsv => describe_drm_gpu_matching(|vendor| vendor == "0x8086"),
            _ => None,
        };
        if specific.is_some() {
            return specific;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = hw_type;
    describe_host_gpu(d3d11_device)
}

#[cfg(target_os = "linux")]
fn render_node_device_dir(node: &str) -> std::path::PathBuf {
    let name = std::path::Path::new(node)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    std::path::PathBuf::from(format!("/sys/class/drm/{}/device", name))
}

#[cfg(target_os = "linux")]
fn describe_linux_gpu() -> Option<String> {
    describe_nvidia_proc_gpu().or_else(describe_drm_gpu)
}

#[cfg(target_os = "linux")]
fn describe_nvidia_proc_gpu() -> Option<String> {
    let entries = std::fs::read_dir("/proc/driver/nvidia/gpus").ok()?;
    for entry in entries.flatten() {
        let info = std::fs::read_to_string(entry.path().join("information")).ok()?;
        if let Some(model) = info
            .lines()
            .find_map(|line| line.strip_prefix("Model:").map(str::trim))
        {
            if !model.is_empty() {
                // /proc already reports e.g. "NVIDIA GeForce RTX 2060".
                return Some(if model.to_ascii_lowercase().starts_with("nvidia") {
                    model.to_string()
                } else {
                    format!("NVIDIA {model}")
                });
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn describe_drm_gpu() -> Option<String> {
    describe_drm_gpu_matching(|_| true)
}

/// First DRM card whose PCI vendor id satisfies `want`.
#[cfg(target_os = "linux")]
fn describe_drm_gpu_matching(want: impl Fn(&str) -> bool) -> Option<String> {
    let mut entries: Vec<_> = std::fs::read_dir("/sys/class/drm")
        .ok()?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        if !file_name.starts_with("card") || file_name.contains('-') {
            continue;
        }
        let device_dir = entry.path().join("device");
        let Some(vendor) = read_trimmed(device_dir.join("vendor")) else {
            continue;
        };
        if !want(&vendor) {
            continue;
        }
        if let Some(desc) = describe_drm_device(&device_dir) {
            return Some(desc);
        }
    }
    None
}

/// Human-readable name for a DRM device directory (`.../device`).
#[cfg(target_os = "linux")]
fn describe_drm_device(device_dir: &std::path::Path) -> Option<String> {
    let vendor = read_trimmed(device_dir.join("vendor"))?;
    let device = read_trimmed(device_dir.join("device")).unwrap_or_else(|| "unknown".to_string());
    let vendor_name = match vendor.as_str() {
        "0x10de" => "NVIDIA",
        "0x1002" | "0x1022" => "AMD",
        "0x8086" => "Intel",
        _ => "GPU",
    };

    if let Some(product_name) = read_trimmed(device_dir.join("product_name"))
        .or_else(|| read_trimmed(device_dir.join("product_info")))
        .filter(|name| !name.is_empty())
    {
        return Some(format!(
            "{vendor_name} {product_name} (vendor={vendor}, device={device})"
        ));
    }

    // Marketing name from the PCI ID database, e.g. "Radeon RX 6600/6600 XT/6600M".
    if let Some(model) = pci_ids_model_name(&vendor, &device) {
        return Some(format!("{vendor_name} {model}"));
    }

    let driver = read_trimmed(device_dir.join("uevent"))
        .and_then(|uevent| {
            uevent
                .lines()
                .find_map(|line| line.strip_prefix("DRIVER=").map(str::to_string))
        })
        .filter(|driver| !driver.is_empty());

    Some(match driver {
        Some(driver) => format!("{vendor_name} GPU ({driver}, vendor={vendor}, device={device})"),
        None => format!("{vendor_name} GPU (vendor={vendor}, device={device})"),
    })
}

/// Look up a device in pci.ids; prefers the bracketed marketing name.
#[cfg(target_os = "linux")]
fn pci_ids_model_name(vendor: &str, device: &str) -> Option<String> {
    let vendor = vendor.trim_start_matches("0x").to_ascii_lowercase();
    let device = device.trim_start_matches("0x").to_ascii_lowercase();
    let db = [
        "/usr/share/hwdata/pci.ids",
        "/usr/share/misc/pci.ids",
        "/usr/share/pci.ids",
    ]
    .iter()
    .find_map(|p| std::fs::read_to_string(p).ok())?;
    parse_pci_ids_model(&db, &vendor, &device)
}

#[cfg(target_os = "linux")]
fn parse_pci_ids_model(db: &str, vendor: &str, device: &str) -> Option<String> {
    let mut in_vendor = false;
    for line in db.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            if in_vendor {
                return None; // left the vendor block without a match
            }
            in_vendor = line.to_ascii_lowercase().starts_with(&format!("{vendor} "));
            continue;
        }
        if in_vendor && !line.starts_with("\t\t") {
            let entry = &line[1..];
            if entry
                .to_ascii_lowercase()
                .starts_with(&format!("{device} "))
            {
                let name = entry[device.len()..].trim();
                let model = match (name.find('['), name.rfind(']')) {
                    (Some(a), Some(b)) if b > a => &name[a + 1..b],
                    _ => name,
                };
                return Some(model.to_string());
            }
        }
    }
    None
}

#[cfg(all(test, target_os = "linux"))]
mod gpu_name_tests {
    use super::parse_pci_ids_model;

    const DB: &str = "# comment\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t73df  Navi 22 [Radeon RX 6700/6700 XT/6750 XT]\n\t73ff  Navi 23 [Radeon RX 6600/6600 XT/6600M]\n\t\t1002 0e3b  sub\n10de  NVIDIA Corporation\n\t1f08  TU106 [GeForce RTX 2060 Rev. A]\n\t1234  Plain Name\n";

    #[test]
    fn finds_bracketed_marketing_name() {
        assert_eq!(
            parse_pci_ids_model(DB, "1002", "73ff").as_deref(),
            Some("Radeon RX 6600/6600 XT/6600M")
        );
        assert_eq!(
            parse_pci_ids_model(DB, "10de", "1f08").as_deref(),
            Some("GeForce RTX 2060 Rev. A")
        );
    }

    #[test]
    fn falls_back_to_plain_name_and_misses() {
        assert_eq!(
            parse_pci_ids_model(DB, "10de", "1234").as_deref(),
            Some("Plain Name")
        );
        assert_eq!(parse_pci_ids_model(DB, "1002", "ffff"), None);
        assert_eq!(parse_pci_ids_model(DB, "8086", "73ff"), None);
    }
}

#[cfg(target_os = "linux")]
fn read_trimmed(path: impl AsRef<std::path::Path>) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
}

/// Create the best available [`VideoEncoder`] for the current platform.
pub fn create_encoder() -> Result<Box<dyn VideoEncoder>, MediaError> {
    #[cfg(target_os = "windows")]
    {
        return Ok(Box::new(WindowsAutoEncoder::new()));
    }

    #[cfg(target_os = "linux")]
    {
        return Ok(Box::new(ffmpeg::FfmpegEncoder::new()?));
    }

    #[cfg(target_os = "macos")]
    {
        return Ok(Box::new(MacAutoEncoder { backend: None }));
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    Err(MediaError::PlatformNotSupported(
        "No encoder available on this platform".into(),
    ))
}

/// List all hardware-accelerated encoders detected on this system.
pub fn list_available_encoders() -> Vec<EncoderInfo> {
    #[cfg(target_os = "windows")]
    {
        let mut encoders = Vec::new();
        if windows_nvenc::WindowsNvencEncoder::is_available() {
            encoders.push(EncoderInfo {
                name: "native_nvenc_d3d11".to_string(),
                hw_type: HwAccelType::Nvenc,
                supported_codecs: vec![VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1],
            });
        }
        if windows_amf::WindowsAmfEncoder::is_available() {
            encoders.push(EncoderInfo {
                name: "native_amf_d3d11".to_string(),
                hw_type: HwAccelType::Amf,
                supported_codecs: vec![VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1],
            });
        }
        if windows_qsv::WindowsQsvEncoder::is_available() {
            encoders.push(EncoderInfo {
                name: "native_qsv_d3d11".to_string(),
                hw_type: HwAccelType::Qsv,
                supported_codecs: vec![VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1],
            });
        }
        return encoders;
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        return ffmpeg::FfmpegEncoder::list_available();
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    Vec::new()
}

/// Makes a D3D11 video processor convert the captured BGRA (full-range RGB)
/// to YCbCr in the stream's colourspace: `Rec601` selects the BT.601 matrix,
/// `Rec709` the BT.709 one; `full_range` selects 0-255, otherwise 16-235.
/// Left alone the processor uses BT.601, which shifted colours on BT.709
/// streams.
///
/// The `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` bit field cannot express BT.2020:
/// `Bt2020Sdr` / `Bt2020` log an error and use the BT.709 matrix. They cannot
/// occur before Phase 5 (they need 10-bit; `from_client_config` falls back
/// otherwise).
#[cfg(target_os = "windows")]
pub(crate) fn set_video_processor_colorspace(
    context: &windows::Win32::Graphics::Direct3D11::ID3D11VideoContext,
    processor: &windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessor,
    colorspace: &crate::colorspace::StreamColorspace,
) {
    use crate::colorspace::Colorspace;
    use windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_COLOR_SPACE;
    // Bits: Usage(1) RGB_Range(1) YCbCr_Matrix(1) YCbCr_xvYCC(1) Nominal_Range(2).
    const RGB_FULL: u32 = 0; // RGB_Range 0 = 0-255
    const YCBCR_601: u32 = 0; // YCbCr_Matrix 0 = BT.601
    const YCBCR_709: u32 = 1 << 2; // YCbCr_Matrix 1 = BT.709
    const NOMINAL_16_235: u32 = 1 << 4; // D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235
    const NOMINAL_0_255: u32 = 2 << 4; // D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255
    let matrix = match colorspace.colorspace {
        Colorspace::Rec601 => YCBCR_601,
        Colorspace::Rec709 => YCBCR_709,
        Colorspace::Bt2020Sdr | Colorspace::Bt2020 => {
            // Phase 5: replaced by Sunshine's conversion shaders (Phase 4).
            static BT2020_UNSUPPORTED: std::sync::Once = std::sync::Once::new();
            BT2020_UNSUPPORTED.call_once(|| {
                log::error!(
                    "D3D11 video processor cannot convert to BT.2020; using the BT.709 matrix"
                );
            });
            YCBCR_709
        }
    };
    let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: RGB_FULL,
    };
    let range = if colorspace.full_range {
        NOMINAL_0_255
    } else {
        NOMINAL_16_235
    };
    let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: matrix | range,
    };
    unsafe {
        context.VideoProcessorSetStreamColorSpace(processor, 0, &input);
        context.VideoProcessorSetOutputColorSpace(processor, &output);
    }
}
