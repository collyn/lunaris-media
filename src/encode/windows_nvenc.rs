//! Native Windows NVENC encoder backed by Direct3D 11 textures.
//!
//! Capture stays in D3D11: the captured BGRA texture is converted to NV12 on
//! the GPU by the D3D11 video processor into a texture registered with
//! NVENC, and NVENC encodes it in place. No frame goes through system memory
//! or FFmpeg.
//!
//! The encoder is configured for low latency: P1 preset with the
//! ultra-low-latency tuning, CBR with a VBV of one frame, no B-frames or
//! lookahead, keyframes only on request. The configuration itself is in
//! [`super::nvenc_config`], which is pure and unit-tested on every platform;
//! this file makes the driver calls. Which settings matter, and the order
//! the driver wants its calls in, were informed by studying Sunshine's
//! native NVENC encoder (`src/nvenc/nvenc_base.cpp`).
//!
//! The NVENC structs are bindgen output from NVIDIA's header
//! ([`super::nvenc_sys`], API 12.0) with compile-time layout checks.
//!
//! How a frame is encoded:
//!
//! 1. the next slot of a small ring of NV12 textures is filled by the video
//!    processor (a ring, so the texture NVENC is still reading is not the
//!    one being written);
//! 2. the slot's registered texture is mapped and `NvEncEncodePicture` is
//!    called. The session is synchronous, so
//! 3. `NvEncLockBitstream` waits for the frame, which is copied out;
//! 4. the texture is unmapped, after the bitstream was read.

#![cfg(target_os = "windows")]

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::Arc;

use windows::core::{s, Interface};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExA, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use super::nvenc_config as nv;
use super::nvenc_sys as sys;
use crate::capture::gpu_buffer::GpuBuffer;
use crate::colorspace::StreamColorspace;
use crate::encode::{EncoderConfig, VideoEncoder};
use crate::error::MediaError;
use crate::types::*;

const INPUT_RING_SIZE: usize = 4;

/// Where an encode's time goes, for `LUNARIS_NVENC_TIMING=1` (a diagnostic,
/// off otherwise). With it on, the encoder waits for the GPU to finish the
/// colour conversion before it hands the frame to NVENC, so that the
/// conversion and the encode are timed apart; that wait is not there in a
/// normal run, where both overlap. Medians and maxima are logged every 300
/// frames, in milliseconds.
#[derive(Default)]
struct StageTiming {
    /// The video processor calls return (the GPU has not done the work yet).
    convert_submit: Vec<f32>,
    /// The GPU finished the conversion.
    convert_gpu: Vec<f32>,
    map: Vec<f32>,
    encode_picture: Vec<f32>,
    lock_bitstream: Vec<f32>,
}

impl StageTiming {
    fn from_env() -> Option<Box<Self>> {
        std::env::var("LUNARIS_NVENC_TIMING")
            .ok()
            .filter(|v| v == "1")
            .map(|_| Box::default())
    }

    fn report_when_full(&mut self) {
        if self.encode_picture.len() < 300 {
            return;
        }
        fn stat(values: &mut Vec<f32>) -> String {
            values.sort_by(|a, b| a.total_cmp(b));
            let text = match (values.get(values.len() / 2), values.last()) {
                (Some(median), Some(max)) => format!("{median:.2}/{max:.2}"),
                _ => "-".to_string(),
            };
            values.clear();
            text
        }
        log::info!(
            "NVENC timing ms (median/max): convert_submit={} convert_gpu={} map={} encode_picture={} lock_bitstream={}",
            stat(&mut self.convert_submit),
            stat(&mut self.convert_gpu),
            stat(&mut self.map),
            stat(&mut self.encode_picture),
            stat(&mut self.lock_bitstream),
        );
    }
}

fn ms_since(start: std::time::Instant) -> f32 {
    start.elapsed().as_secs_f32() * 1000.0
}

/// The two exports of `nvEncodeAPI64.dll` (`NVENCAPI` is `__stdcall`).
type GetMaxSupportedVersionFn = unsafe extern "system" fn(*mut u32) -> sys::NVENCSTATUS;
type CreateInstanceFn =
    unsafe extern "system" fn(*mut sys::NV_ENCODE_API_FUNCTION_LIST) -> sys::NVENCSTATUS;

/// A function of the driver's table, or an error for a table without it.
macro_rules! nvenc_fn {
    ($api:expr, $field:ident) => {
        $api.functions.$field.ok_or_else(|| {
            MediaError::EncodeError(concat!("NVENC driver has no ", stringify!($field)).into())
        })?
    };
}

/// `Err` naming the call and the status for anything but success.
fn check(status: sys::NVENCSTATUS, call: &str) -> Result<(), String> {
    if status == sys::NV_ENC_SUCCESS {
        Ok(())
    } else {
        Err(format!("NVENC {call} failed: {}", nv::status_name(status)))
    }
}

/// Like [`check`] for teardown calls, where a failure can only be logged.
fn log_failure(status: sys::NVENCSTATUS, call: &str) {
    if let Err(message) = check(status, call) {
        log::error!("{message}");
    }
}

/// Detect IDR/keyframe in Annex-B NAL units for both H.264 and H.265.
///
/// H.264: NAL type is in bits 0-4 of the first byte (type 5 = IDR).
/// H.265: NAL type is in bits 1-6 of the first byte (types 16-21 = IDR/BLA/CRA).
fn is_idr_annexb(data: &[u8], is_hevc: bool) -> bool {
    let mut i = 0usize;
    while i + 4 <= data.len() {
        let start_len = if data[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        if i + start_len < data.len() {
            let nal_byte = data[i + start_len];
            if is_hevc {
                let nal_type = (nal_byte >> 1) & 0x3f;
                // 16-18 BLA, 19 IDR_W_RADL, 20 IDR_N_LP, 21 CRA: the random
                // access pictures.
                if (16..=21).contains(&nal_type) {
                    return true;
                }
            } else {
                let nal_type = nal_byte & 0x1f;
                if nal_type == 5 {
                    return true;
                }
            }
        }
        i += start_len;
    }
    false
}

struct NvencApi {
    _library: windows::Win32::Foundation::HMODULE,
    functions: sys::NV_ENCODE_API_FUNCTION_LIST,
}

// SAFETY: the function table is plain function pointers into the driver
// library, which stays loaded for the life of the process (`_library` is
// never freed); the NVENC entry points may be called from any thread.
unsafe impl Send for NvencApi {}
// SAFETY: as above; the table is never written after `load`.
unsafe impl Sync for NvencApi {}

impl NvencApi {
    fn load() -> Result<Arc<Self>, MediaError> {
        let init_error = |message: String| MediaError::EncoderInitFailed(message);

        // From System32 only: the driver installs the library there, and a
        // DLL of that name next to the executable or on PATH is not it.
        // SAFETY: a NUL-terminated literal, no file handle, a valid flag.
        let library =
            unsafe { LoadLibraryExA(s!("nvEncodeAPI64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|e| init_error(format!("nvEncodeAPI64.dll not available: {e}")))?;

        // SAFETY: `library` is the module just loaded; the names are literals.
        let (get_max_version, create_instance) = unsafe {
            (
                GetProcAddress(library, s!("NvEncodeAPIGetMaxSupportedVersion")),
                GetProcAddress(library, s!("NvEncodeAPICreateInstance")),
            )
        };
        let (Some(get_max_version), Some(create_instance)) = (get_max_version, create_instance)
        else {
            return Err(init_error(
                "nvEncodeAPI64.dll lacks the NVENC entry points".into(),
            ));
        };
        // SAFETY: the two exports have these signatures in every NVENC
        // release; only the function pointer type changes.
        let (get_max_version, create_instance) = unsafe {
            (
                std::mem::transmute::<_, GetMaxSupportedVersionFn>(get_max_version),
                std::mem::transmute::<_, CreateInstanceFn>(create_instance),
            )
        };

        // The structs here are those of one API version; a driver older
        // than that would reject every one of them.
        let mut packed_version = 0u32;
        // SAFETY: the driver writes one u32 through the pointer.
        let status = unsafe { get_max_version(&mut packed_version) };
        check(status, "NvEncodeAPIGetMaxSupportedVersion").map_err(init_error)?;
        nv::ApiVersion::from_packed(packed_version)
            .check_driver()
            .map_err(init_error)?;

        let mut functions = sys::NV_ENCODE_API_FUNCTION_LIST {
            version: sys::NV_ENCODE_API_FUNCTION_LIST_VER,
            ..Default::default()
        };
        // SAFETY: `functions` is a zeroed function list of the header's
        // layout (asserted in nvenc_sys) with its version set; the driver
        // fills in the function pointers.
        let status = unsafe { create_instance(&mut functions) };
        check(status, "NvEncodeAPICreateInstance").map_err(init_error)?;

        Ok(Arc::new(Self {
            _library: library,
            functions,
        }))
    }
}

/// An input texture (NV12, or AYUV for 4:4:4) registered with NVENC, and
/// the bitstream buffer
/// its frames are encoded into.
struct InputSlot {
    texture: ID3D11Texture2D,
    registered: sys::NV_ENC_REGISTERED_PTR,
    bitstream: sys::NV_ENC_OUTPUT_PTR,
}

/// What the running session was configured with. Kept to change the bitrate
/// or the frame rate later, which needs the complete parameters again.
struct SessionState {
    stream: nv::StreamParams,
    caps: nv::GpuCaps,
    /// `encodeConfig` is null here and pointed at `encode_config` for each
    /// driver call.
    session_params: Box<sys::NV_ENC_INITIALIZE_PARAMS>,
    encode_config: Box<sys::NV_ENC_CONFIG>,
}

pub struct WindowsNvencEncoder {
    api: Arc<NvencApi>,
    encoder: *mut c_void,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    video_device: Option<ID3D11VideoDevice>,
    video_context: Option<ID3D11VideoContext>,
    video_processor: Option<ID3D11VideoProcessor>,
    video_enumerator: Option<ID3D11VideoProcessorEnumerator>,
    slots: Vec<InputSlot>,
    next_slot: usize,
    config: Option<EncoderConfig>,
    codec: VideoCodec,
    info: EncoderInfo,
    initialized: bool,
    force_keyframe: bool,
    frame_count: u64,
    sps_pps: Vec<u8>,
    session: Option<SessionState>,
    /// The colourspace the frames are converted to and the stream signals.
    colorspace: StreamColorspace,
    /// `NV_ENC_ERR_NEED_MORE_INPUT` is reported once, not once per frame.
    warned_need_more_input: bool,
    /// `LUNARIS_NVENC_TIMING=1`: see [`StageTiming`].
    timing: Option<Box<StageTiming>>,
}

// SAFETY: the raw pointers are NVENC handles (session, registered resources,
// bitstream buffers) and null reserved pointers inside the stored parameter
// structs. NVENC does not tie a session to the thread that opened it, and
// the encoder is driven by one thread at a time (`VideoEncoder` methods take
// `&mut self`).
unsafe impl Send for WindowsNvencEncoder {}

impl WindowsNvencEncoder {
    pub fn new() -> Result<Self, MediaError> {
        let api = NvencApi::load()?;
        Ok(Self {
            api,
            encoder: ptr::null_mut(),
            device: None,
            context: None,
            video_device: None,
            video_context: None,
            video_processor: None,
            video_enumerator: None,
            slots: Vec::new(),
            next_slot: 0,
            config: None,
            codec: VideoCodec::H264,
            info: EncoderInfo {
                name: "native_nvenc_d3d11".to_string(),
                hw_type: HwAccelType::Nvenc,
                supported_codecs: vec![VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1],
            },
            initialized: false,
            force_keyframe: false,
            frame_count: 0,
            sps_pps: Vec::new(),
            session: None,
            colorspace: crate::colorspace::from_client_config(
                crate::types::DEFAULT_ENCODER_CSC_MODE,
                0,
                false,
            ),
            warned_need_more_input: false,
            timing: StageTiming::from_env(),
        })
    }

    pub fn is_available() -> bool {
        Self::new().is_ok()
    }

    fn open_session(&mut self, device_ptr: usize) -> Result<(), MediaError> {
        let open_session = nvenc_fn!(self.api, nvEncOpenEncodeSessionEx);
        let mut params =
            nv::open_session_request(device_ptr as *mut c_void, sys::NV_ENC_DEVICE_TYPE_DIRECTX);
        let mut encoder = ptr::null_mut();
        // SAFETY: `params` has the header's layout and version; `device` is
        // the caller's live ID3D11Device (kept alive by `self.device`); the
        // driver writes the session handle.
        let status = unsafe { open_session(&mut params, &mut encoder) };
        // The handle is kept even when the call failed: the NVENC
        // documentation asks for NvEncDestroyEncoder in that case too, and
        // shutdown() does it.
        self.encoder = encoder;
        check(status, "NvEncOpenEncodeSessionEx").map_err(MediaError::EncoderInitFailed)
    }

    /// The codecs of the GPU.
    fn gpu_codecs(&self) -> Result<Vec<sys::GUID>, MediaError> {
        let get_count = nvenc_fn!(self.api, nvEncGetEncodeGUIDCount);
        let get_guids = nvenc_fn!(self.api, nvEncGetEncodeGUIDs);
        let mut count = 0u32;
        // SAFETY: an open session; the driver writes one u32.
        let status = unsafe { get_count(self.encoder, &mut count) };
        check(status, "NvEncGetEncodeGUIDCount").map_err(MediaError::EncoderInitFailed)?;
        let mut guids = vec![sys::GUID::default(); count as usize];
        let mut written = 0u32;
        // SAFETY: the buffer holds `count` GUIDs, the size passed; the
        // driver writes at most that many and how many it wrote.
        let status = unsafe { get_guids(self.encoder, guids.as_mut_ptr(), count, &mut written) };
        check(status, "NvEncGetEncodeGUIDs").map_err(MediaError::EncoderInitFailed)?;
        guids.truncate(written as usize);
        Ok(guids)
    }

    /// What the GPU's encoder for `codec` can do. A capability the driver
    /// does not answer counts as absent.
    fn gpu_caps(&self, codec: sys::GUID) -> nv::GpuCaps {
        let Some(get_caps) = self.api.functions.nvEncGetEncodeCaps else {
            return nv::GpuCaps::from_query(|_| 0);
        };
        nv::GpuCaps::from_query(|cap| {
            let mut param = nv::caps_request(cap);
            let mut value = 0;
            // SAFETY: an open session; `param` and `value` live across the
            // call and have the header's layout.
            let status = unsafe { get_caps(self.encoder, codec, &mut param, &mut value) };
            if status == sys::NV_ENC_SUCCESS {
                value
            } else {
                0
            }
        })
    }

    /// Whether the video processor can write `format` (it must, to fill the
    /// input ring). `ensure_video_processor` has run.
    fn video_processor_writes(&self, format: DXGI_FORMAT) -> bool {
        let Some(enumerator) = self.video_enumerator.as_ref() else {
            return false;
        };
        // SAFETY: an enumerator of this encoder's video device.
        match unsafe { enumerator.CheckVideoProcessorFormat(format) } {
            Ok(flags) => flags & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 != 0,
            Err(_) => false,
        }
    }

    /// The video processor copies (and scales) the frame without a colour
    /// conversion: full-range RGB in, full-range RGB out.
    fn set_video_processor_rgb_output(&self) {
        if let (Some(context), Some(processor)) = (&self.video_context, &self.video_processor) {
            let rgb_full = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            // SAFETY: the processor of this encoder's video context; the
            // struct lives across the call.
            unsafe { context.VideoProcessorSetOutputColorSpace(processor, &rgb_full) };
        }
    }

    /// What the pictures handed to the encoder are, for the log.
    pub fn input_name(&self) -> &'static str {
        match self.session.as_ref().map(|s| s.stream.input_format()) {
            Some(nv::INPUT_FORMAT_444_RGB) => "BGRA",
            Some(nv::INPUT_FORMAT_444) => "AYUV",
            Some(_) => "NV12",
            None => "none",
        }
    }

    /// Fails unless the codec takes `format` pictures.
    fn check_input_format(
        &self,
        codec: sys::GUID,
        format: sys::NV_ENC_BUFFER_FORMAT,
    ) -> Result<(), MediaError> {
        let get_count = nvenc_fn!(self.api, nvEncGetInputFormatCount);
        let get_formats = nvenc_fn!(self.api, nvEncGetInputFormats);
        let mut count = 0u32;
        // SAFETY: an open session; the driver writes one u32.
        let status = unsafe { get_count(self.encoder, codec, &mut count) };
        check(status, "NvEncGetInputFormatCount").map_err(MediaError::EncoderInitFailed)?;
        let mut formats: Vec<sys::NV_ENC_BUFFER_FORMAT> = vec![0; count as usize];
        let mut written = 0u32;
        // SAFETY: the buffer holds `count` formats, the size passed; the
        // driver writes at most that many and how many it wrote.
        let status = unsafe {
            get_formats(
                self.encoder,
                codec,
                formats.as_mut_ptr(),
                count,
                &mut written,
            )
        };
        check(status, "NvEncGetInputFormats").map_err(MediaError::EncoderInitFailed)?;
        formats.truncate(written as usize);
        if !formats.contains(&format) {
            return Err(MediaError::EncoderInitFailed(format!(
                "NVENC does not take {} input for this codec",
                match format {
                    nv::INPUT_FORMAT_444_RGB => "BGRA",
                    nv::INPUT_FORMAT_444 => "AYUV",
                    _ => "NV12",
                }
            )));
        }
        Ok(())
    }

    /// Opens a session on the device and initialises it for `config`.
    ///
    /// The driver wants: the session, then the preset's configuration for
    /// the codec and tuning, then `NvEncInitializeEncoder` with that
    /// configuration adjusted ([`nv::encode_config`]).
    fn start_session(
        &mut self,
        config: &EncoderConfig,
        device_ptr: usize,
    ) -> Result<(), MediaError> {
        let (mut stream, downgrades) = nv::StreamParams::from_config(config);
        for downgrade in downgrades {
            log::warn!("Native NVENC: {downgrade}");
        }
        // The conversion in front of the encoder is made now: whether it
        // can fill 4:4:4 pictures decides what the session is opened for.
        self.colorspace = stream.colorspace;
        self.ensure_video_processor(config)
            .map_err(|e| MediaError::EncoderInitFailed(e.to_string()))?;

        self.open_session(device_ptr)?;
        let gpu_codecs = self.gpu_codecs()?;
        let codec = nv::codec_guid(stream.codec);
        if !nv::gpu_has_codec(&gpu_codecs, stream.codec) {
            return Err(MediaError::EncoderInitFailed(nv::no_encoder_error(
                stream.codec,
            )));
        }
        let caps = self.gpu_caps(codec);
        if stream.yuv444 {
            // 4:4:4 needs the GPU's encoder to have it for this codec
            // (H.264 since the GTX 900 series, HEVC since the GTX 1000
            // series) and pictures with a chroma sample per pixel: AYUV
            // where the video processor writes it, else BGRA, which the
            // encoder converts itself. Without them the stream is 4:2:0,
            // which every decoder of the 4:4:4 profile shows.
            let ayuv = self.check_input_format(codec, nv::INPUT_FORMAT_444).is_ok()
                && self.video_processor_writes(DXGI_FORMAT_AYUV);
            let bgra = self
                .check_input_format(codec, nv::INPUT_FORMAT_444_RGB)
                .is_ok()
                && self.video_processor_writes(DXGI_FORMAT_B8G8R8A8_UNORM);
            if !caps.yuv444 {
                log::warn!(
                    "Native NVENC: this GPU's encoder has no 4:4:4 for the codec; encoding 4:2:0"
                );
                stream.yuv444 = false;
            } else if ayuv {
                log::info!("Native NVENC 4:4:4: AYUV pictures from the video processor");
            } else if bgra {
                log::info!("Native NVENC 4:4:4: BGRA pictures, converted by the encoder");
                stream.rgb_input = true;
                self.set_video_processor_rgb_output();
            } else {
                log::warn!(
                    "Native NVENC: neither AYUV nor BGRA pictures can be made for the encoder; encoding 4:2:0"
                );
                stream.yuv444 = false;
            }
        }
        let mut session_params = Box::new(
            nv::session_params(&stream, &gpu_codecs, &caps)
                .map_err(MediaError::EncoderInitFailed)?,
        );
        self.check_input_format(codec, stream.input_format())?;

        let get_preset_config = nvenc_fn!(self.api, nvEncGetEncodePresetConfigEx);
        let mut preset = Box::new(nv::preset_request());
        // SAFETY: an open session; `preset` has the header's layout with
        // both versions set and lives across the call.
        let status =
            unsafe { get_preset_config(self.encoder, codec, nv::PRESET, nv::TUNING, &mut *preset) };
        check(status, "NvEncGetEncodePresetConfigEx").map_err(MediaError::EncoderInitFailed)?;

        let mut encode_config = Box::new(nv::encode_config(
            &preset.presetCfg,
            &mut session_params,
            &stream,
            &caps,
        ));

        let initialize_encoder = nvenc_fn!(self.api, nvEncInitializeEncoder);
        session_params.encodeConfig = &mut *encode_config;
        // SAFETY: an open session; `session_params` and the `encode_config`
        // it points to have the header's layout and live across the call.
        let status = unsafe { initialize_encoder(self.encoder, &mut *session_params) };
        session_params.encodeConfig = ptr::null_mut();
        check(status, "NvEncInitializeEncoder").map_err(MediaError::EncoderInitFailed)?;

        log::debug!(
            "Native NVENC session: {caps:?}, VBV {} bits",
            encode_config.rcParams.vbvBufferSize
        );
        self.session = Some(SessionState {
            stream,
            caps,
            session_params,
            encode_config,
        });
        Ok(())
    }

    fn create_input_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<ID3D11Texture2D, MediaError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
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
                .map_err(|e| {
                    MediaError::EncoderInitFailed(format!(
                        "CreateTexture2D(encoder input) failed: {e}"
                    ))
                })?;
        }
        texture.ok_or_else(|| MediaError::EncoderInitFailed("CreateTexture2D returned None".into()))
    }

    /// Fills the input ring: per slot a texture (NV12, or AYUV for 4:4:4)
    /// registered with the session, and a bitstream buffer.
    fn create_slots(&mut self) -> Result<(), MediaError> {
        let device = self
            .device
            .as_ref()
            .ok_or(MediaError::EncoderNotInitialized)?;
        let stream = self
            .session
            .as_ref()
            .ok_or(MediaError::EncoderNotInitialized)?
            .stream;
        let register_resource = nvenc_fn!(self.api, nvEncRegisterResource);
        let create_bitstream_buffer = nvenc_fn!(self.api, nvEncCreateBitstreamBuffer);
        for _ in 0..INPUT_RING_SIZE {
            let format = match stream.input_format() {
                nv::INPUT_FORMAT_444_RGB => DXGI_FORMAT_B8G8R8A8_UNORM,
                nv::INPUT_FORMAT_444 => DXGI_FORMAT_AYUV,
                _ => DXGI_FORMAT_NV12,
            };
            let texture = Self::create_input_texture(device, stream.width, stream.height, format)?;
            let mut registration = nv::register_request(
                &stream,
                sys::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
                texture.as_raw(),
            );
            // SAFETY: an initialised session; `registration` has the
            // header's layout and names a live texture of the session's
            // device, which the slot keeps alive until it is unregistered.
            let status = unsafe { register_resource(self.encoder, &mut registration) };
            check(status, "NvEncRegisterResource").map_err(MediaError::EncoderInitFailed)?;

            // Stored before the bitstream buffer is made, so that shutdown()
            // unregisters the texture if that fails.
            self.slots.push(InputSlot {
                texture,
                registered: registration.registeredResource,
                bitstream: ptr::null_mut(),
            });

            let mut buffer = sys::NV_ENC_CREATE_BITSTREAM_BUFFER {
                version: sys::NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
                ..Default::default()
            };
            // SAFETY: an initialised session; the driver fills the struct.
            let status = unsafe { create_bitstream_buffer(self.encoder, &mut buffer) };
            check(status, "NvEncCreateBitstreamBuffer").map_err(MediaError::EncoderInitFailed)?;
            if let Some(slot) = self.slots.last_mut() {
                slot.bitstream = buffer.bitstreamBuffer;
            }
        }
        Ok(())
    }

    fn ensure_video_processor(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        if self.video_processor.is_some() {
            return Ok(());
        }
        let device = self
            .device
            .as_ref()
            .ok_or(MediaError::EncoderNotInitialized)?;
        let context = self
            .context
            .as_ref()
            .ok_or(MediaError::EncoderNotInitialized)?;
        let video_device: ID3D11VideoDevice = device.cast().map_err(|e| {
            MediaError::EncodeError(format!(
                "Cast ID3D11Device to ID3D11VideoDevice failed: {e}"
            ))
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|e| {
            MediaError::EncodeError(format!(
                "Cast ID3D11DeviceContext to ID3D11VideoContext failed: {e}"
            ))
        })?;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: config.fps.max(1),
                Denominator: 1,
            },
            InputWidth: config.width,
            InputHeight: config.height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: config.fps.max(1),
                Denominator: 1,
            },
            OutputWidth: config.width,
            OutputHeight: config.height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: `desc` lives across the call.
        let enumerator =
            unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }.map_err(|e| {
                MediaError::EncodeError(format!("CreateVideoProcessorEnumerator failed: {e}"))
            })?;
        // SAFETY: an enumerator of this video device.
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|e| MediaError::EncodeError(format!("CreateVideoProcessor failed: {e}")))?;
        // The conversion must produce what the stream says it carries:
        // `start_session` wrote this same colourspace into the stream's
        // colour description.
        let colorspace = self.colorspace;
        super::set_video_processor_colorspace(&video_context, &processor, &colorspace);
        self.video_device = Some(video_device);
        self.video_context = Some(video_context);
        self.video_enumerator = Some(enumerator);
        self.video_processor = Some(processor);
        Ok(())
    }

    fn convert_bgra_to_nv12(
        &mut self,
        src_texture: *mut c_void,
        src_index: u32,
        dst_texture: &ID3D11Texture2D,
    ) -> Result<(), MediaError> {
        let config = self
            .config
            .clone()
            .ok_or(MediaError::EncoderNotInitialized)?;
        self.ensure_video_processor(&config)?;

        // SAFETY: `src_texture` is the live ID3D11Texture2D of the captured
        // frame (GpuBuffer::D3D11Texture), borrowed without taking a reference.
        let src = unsafe { ManuallyDrop::new(ID3D11Texture2D::from_raw(src_texture)) };
        let video_device = self.video_device.as_ref().unwrap();
        let video_context = self.video_context.as_ref().unwrap();
        let processor = self.video_processor.as_ref().unwrap();
        let enumerator = self.video_enumerator.as_ref().unwrap();

        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: src_index,
                },
            },
        };
        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };

        let in_res: ID3D11Resource = (*src).cast().map_err(|e| {
            MediaError::EncodeError(format!("Cast source texture to ID3D11Resource failed: {e}"))
        })?;
        let out_res: ID3D11Resource = dst_texture.cast().map_err(|e| {
            MediaError::EncodeError(format!(
                "Cast destination texture to ID3D11Resource failed: {e}"
            ))
        })?;

        let mut input_view = None;
        // SAFETY: a resource and an enumerator of this device; the descriptor
        // and the out pointer live across the call.
        unsafe {
            video_device
                .CreateVideoProcessorInputView(
                    &in_res,
                    enumerator,
                    &input_desc,
                    Some(&mut input_view),
                )
                .map_err(|e| {
                    MediaError::EncodeError(format!("CreateVideoProcessorInputView failed: {e}"))
                })?;
        }
        let mut output_view = None;
        // SAFETY: as for the input view.
        unsafe {
            video_device
                .CreateVideoProcessorOutputView(
                    &out_res,
                    enumerator,
                    &output_desc,
                    Some(&mut output_view),
                )
                .map_err(|e| {
                    MediaError::EncodeError(format!("CreateVideoProcessorOutputView failed: {e}"))
                })?;
        }

        let input_view = input_view
            .ok_or_else(|| MediaError::EncodeError("VideoProcessor input view was None".into()))?;
        let output_view = output_view
            .ok_or_else(|| MediaError::EncodeError("VideoProcessor output view was None".into()))?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM::default();
        stream.Enable = true.into();
        stream.pInputSurface = ManuallyDrop::new(Some(input_view));
        let mut streams = [stream];
        // SAFETY: the processor, the views and the stream array are alive
        // for the call; the views belong to this processor's enumerator.
        let blt = unsafe {
            video_context.VideoProcessorBlt(
                processor,
                &output_view,
                self.frame_count as u32,
                &streams,
            )
        };
        // The stream holds a reference to the input view (`ManuallyDrop`):
        // it is released here, or one view would leak per frame.
        // SAFETY: set above, dropped once, not used afterwards.
        unsafe { ManuallyDrop::drop(&mut streams[0].pInputSurface) };
        blt.map_err(|e| MediaError::EncodeError(format!("VideoProcessorBlt failed: {e}")))?;
        if let Some(context) = &self.context {
            // SAFETY: the immediate context of the device, used by this thread.
            unsafe { context.Flush() };
        }
        Ok(())
    }

    /// Waits until the GPU has done everything submitted so far (an event
    /// query). Only for [`StageTiming`].
    fn wait_for_gpu(&self) {
        let (Some(device), Some(context)) = (&self.device, &self.context) else {
            return;
        };
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut query = None;
        // SAFETY: `desc`, the out pointer and `done` live across their
        // calls; an event query's data is one BOOL.
        unsafe {
            if device.CreateQuery(&desc, Some(&mut query)).is_err() {
                return;
            }
            let Some(query) = query else { return };
            context.End(&query);
            context.Flush();
            let started = std::time::Instant::now();
            let mut done = 0i32;
            while done == 0 && started.elapsed().as_millis() < 200 {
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

    /// The parameter sets (SPS/PPS, with the VPS for HEVC) of the running
    /// encoder, to put in front of a keyframe that lacks them.
    fn query_sps_pps(&mut self) -> Result<(), MediaError> {
        let get_sequence_params = nvenc_fn!(self.api, nvEncGetSequenceParams);
        let mut buffer = vec![0u8; 512];
        let mut out_size = 0u32;
        let mut payload = sys::NV_ENC_SEQUENCE_PARAM_PAYLOAD {
            version: sys::NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER,
            inBufferSize: buffer.len() as u32,
            spsppsBuffer: buffer.as_mut_ptr() as *mut c_void,
            outSPSPPSPayloadSize: &mut out_size,
            ..Default::default()
        };
        // SAFETY: an initialised session; `buffer` holds `inBufferSize` bytes
        // and `out_size` lives across the call.
        let status = unsafe { get_sequence_params(self.encoder, &mut payload) };
        if status == sys::NV_ENC_SUCCESS && out_size > 0 && out_size as usize <= buffer.len() {
            buffer.truncate(out_size as usize);
            self.sps_pps = buffer;
            log::info!("Cached native NVENC SPS/PPS: {} bytes", self.sps_pps.len());
        } else {
            log::warn!(
                "NvEncGetSequenceParams failed or returned no payload: {}",
                nv::status_name(status)
            );
        }
        Ok(())
    }

    /// Waits for the frame encoded into a slot's bitstream buffer and
    /// copies it out.
    fn read_bitstream(
        &mut self,
        slot_idx: usize,
        pts_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        let fps = self
            .session
            .as_ref()
            .ok_or(MediaError::EncoderNotInitialized)?
            .stream
            .fps;
        let lock_bitstream = nvenc_fn!(self.api, nvEncLockBitstream);
        let unlock_bitstream = nvenc_fn!(self.api, nvEncUnlockBitstream);
        let bitstream = self.slots[slot_idx].bitstream;
        // Waits: the lock returns when the frame is ready.
        let mut lock = nv::lock_bitstream_request(bitstream);
        // SAFETY: an initialised session; `outputBitstream` is the buffer
        // the picture was just encoded into; the struct has the header's
        // layout.
        let started = std::time::Instant::now();
        let status = unsafe { lock_bitstream(self.encoder, &mut lock) };
        if let Some(timing) = self.timing.as_mut() {
            timing.lock_bitstream.push(ms_since(started));
        }
        check(status, "NvEncLockBitstream").map_err(MediaError::EncodeError)?;

        let mut data = if lock.bitstreamBufferPtr.is_null() || lock.bitstreamSizeInBytes == 0 {
            Vec::new()
        } else {
            // SAFETY: while the bitstream is locked the driver guarantees
            // `bitstreamSizeInBytes` readable bytes at `bitstreamBufferPtr`;
            // they are copied before the unlock below.
            unsafe {
                std::slice::from_raw_parts(
                    lock.bitstreamBufferPtr as *const u8,
                    lock.bitstreamSizeInBytes as usize,
                )
                .to_vec()
            }
        };
        let driver_says_idr = lock.pictureType == sys::NV_ENC_PIC_TYPE_IDR;

        // SAFETY: the buffer locked above, unlocked once.
        let status = unsafe { unlock_bitstream(self.encoder, bitstream) };
        log_failure(status, "NvEncUnlockBitstream");

        if data.is_empty() {
            return Ok(vec![]);
        }

        // The driver reports the picture type. For H.264 and HEVC the
        // bitstream is looked at as well, and the parameter sets are put in
        // front of a keyframe that does not start with them (the encoder is
        // asked to repeat them, so normally it does).
        let is_key = match self.codec {
            VideoCodec::AV1 => driver_says_idr,
            VideoCodec::H264 => driver_says_idr || is_idr_annexb(&data, false),
            VideoCodec::H265 => driver_says_idr || is_idr_annexb(&data, true),
        };
        if is_key
            && self.codec != VideoCodec::AV1
            && !self.sps_pps.is_empty()
            && !data.starts_with(&self.sps_pps)
        {
            let mut with_headers = Vec::with_capacity(self.sps_pps.len() + data.len());
            with_headers.extend_from_slice(&self.sps_pps);
            with_headers.extend_from_slice(&data);
            data = with_headers;
        }

        Ok(vec![EncodedVideoFrame {
            data,
            frame_type: if is_key {
                FrameType::Key
            } else {
                FrameType::Inter
            },
            pts: pts_us,
            duration: 1_000_000 / fps.max(1) as u64,
            codec: self.codec,
        }])
    }

    /// Gives the running session a new bitrate and / or frame rate with
    /// `NvEncReconfigureEncoder` ([`nv::reconfigure_request`]): no encoder
    /// reset, no keyframe. The stored parameters change only when the driver
    /// accepts, so a refused change leaves the encoder and this state as
    /// they were. (Sunshine has no counterpart: it never changes a running
    /// native NVENC encoder.)
    fn change_rate(&mut self, stream: nv::StreamParams) -> Result<(), MediaError> {
        let session = self
            .session
            .as_mut()
            .ok_or(MediaError::EncoderNotInitialized)?;
        if session.stream == stream {
            return Ok(());
        }
        let reconfigure_encoder = nvenc_fn!(self.api, nvEncReconfigureEncoder);

        // A copy: the stored parameters change only when the driver accepts.
        let mut encode_config = session.encode_config.clone();
        let mut request = Box::new(nv::reconfigure_request(
            &session.session_params,
            &mut encode_config,
            &stream,
            &session.caps,
        ));

        // SAFETY: an initialised session; `request` and the `encode_config`
        // it points to have the header's layout and live across the call.
        let status = unsafe { reconfigure_encoder(self.encoder, &mut *request) };
        check(status, "NvEncReconfigureEncoder").map_err(MediaError::EncodeError)?;

        *session.session_params = request.reInitEncodeParams;
        session.session_params.encodeConfig = ptr::null_mut();
        session.encode_config = encode_config;
        session.stream = stream;
        Ok(())
    }
}

impl VideoEncoder for WindowsNvencEncoder {
    fn initialize(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        if !nv::supports_codec(config.codec) {
            return Err(MediaError::EncoderInitFailed(
                "native Windows NVENC supports H.264, H.265 and AV1 only".into(),
            ));
        }
        let device_ptr = config
            .d3d11_device
            .ok_or_else(|| MediaError::EncoderInitFailed("D3D11 device not available".into()))?;
        let context_ptr = config
            .d3d11_context
            .ok_or_else(|| MediaError::EncoderInitFailed("D3D11 context not available".into()))?;

        // A second initialize() starts from nothing.
        if !self.encoder.is_null() {
            self.shutdown();
        }

        // SAFETY: the caller hands over live ID3D11Device / ID3D11DeviceContext
        // pointers (EncoderConfig::d3d11_device / d3d11_context). They are
        // only borrowed here (ManuallyDrop: no Release); the clones take
        // their own references.
        unsafe {
            let borrowed_device =
                ManuallyDrop::new(ID3D11Device::from_raw(device_ptr as *mut c_void));
            let borrowed_context =
                ManuallyDrop::new(ID3D11DeviceContext::from_raw(context_ptr as *mut c_void));
            self.device = Some((*borrowed_device).clone());
            self.context = Some((*borrowed_context).clone());
        }

        self.codec = config.codec;

        // On an error, the session and whatever was made so far are left
        // for shutdown(), which Drop calls.
        self.start_session(config, device_ptr)?;
        self.create_slots()?;
        self.config = Some(config.clone());
        self.sps_pps.clear();
        if self.codec != VideoCodec::AV1 {
            if let Err(err) = self.query_sps_pps() {
                log::warn!("Failed to query native NVENC SPS/PPS: {err}");
            }
        }
        self.initialized = true;
        self.force_keyframe = true;
        self.frame_count = 0;
        self.next_slot = 0;
        self.warned_need_more_input = false;

        log::info!(
            "Native Windows NVENC D3D11 initialized: {}x{} @{}fps {}kbps codec={:?} {} ({}, {} range)",
            config.width,
            config.height,
            config.fps,
            config.bitrate_kbps,
            self.codec,
            if self.yuv444() { "4:4:4" } else { "4:2:0" },
            self.colorspace.colorspace.label(),
            if self.colorspace.full_range {
                "full"
            } else {
                "limited"
            },
        );
        Ok(())
    }

    fn encode(
        &mut self,
        buffer: &GpuBuffer,
        pts_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        if !self.initialized {
            return Err(MediaError::EncoderNotInitialized);
        }
        let (src_texture, src_index) = match buffer {
            GpuBuffer::D3D11Texture {
                texture,
                array_index,
            } => (*texture, *array_index),
            _ => {
                return Err(MediaError::EncodeError(
                    "native Windows NVENC requires GpuBuffer::D3D11Texture".into(),
                ))
            }
        };
        let stream = match &self.session {
            Some(session) => session.stream,
            None => return Err(MediaError::EncoderNotInitialized),
        };

        let slot_idx = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.slots.len();
        let slot_texture = self.slots[slot_idx].texture.clone();
        let started = std::time::Instant::now();
        self.convert_bgra_to_nv12(src_texture, src_index, &slot_texture)?;
        if self.timing.is_some() {
            let submitted = ms_since(started);
            self.wait_for_gpu();
            let finished = ms_since(started);
            if let Some(timing) = self.timing.as_mut() {
                timing.convert_submit.push(submitted);
                timing.convert_gpu.push(finished);
            }
        }

        let map_input_resource = nvenc_fn!(self.api, nvEncMapInputResource);
        let unmap_input_resource = nvenc_fn!(self.api, nvEncUnmapInputResource);
        let encode_picture = nvenc_fn!(self.api, nvEncEncodePicture);

        let slot = &self.slots[slot_idx];
        let mut mapped = nv::map_request(slot.registered);
        // SAFETY: an initialised session; `registeredResource` is a resource
        // registered with it and not unregistered before shutdown().
        let started = std::time::Instant::now();
        let status = unsafe { map_input_resource(self.encoder, &mut mapped) };
        if let Some(timing) = self.timing.as_mut() {
            timing.map.push(ms_since(started));
        }
        check(status, "NvEncMapInputResource").map_err(MediaError::EncodeError)?;

        let mut picture = nv::picture_request(
            &stream,
            self.frame_count,
            self.force_keyframe,
            mapped.mappedResource,
            mapped.mappedBufferFmt,
            slot.bitstream,
        );
        // SAFETY: an initialised session; `picture` has the header's layout,
        // its input is the resource mapped above and its output a bitstream
        // buffer of this session; both stay valid until the bitstream is
        // read and the resource unmapped below.
        let started = std::time::Instant::now();
        let status = unsafe { encode_picture(self.encoder, &mut picture) };
        if let Some(timing) = self.timing.as_mut() {
            timing.encode_picture.push(ms_since(started));
        }
        let result = if status == sys::NV_ENC_ERR_NEED_MORE_INPUT {
            // The encoder kept the frame and has no output yet. That is not
            // an error, but with no B-frames and no lookahead it is not
            // expected either, so it is said once.
            if !self.warned_need_more_input {
                self.warned_need_more_input = true;
                log::warn!("Native NVENC asked for more input before producing a frame");
            }
            Ok(vec![])
        } else {
            check(status, "NvEncEncodePicture")
                .map_err(MediaError::EncodeError)
                .and_then(|()| self.read_bitstream(slot_idx, pts_us))
        };

        // Unmapped only now, after the bitstream was read, and on failure
        // as well.
        // SAFETY: the resource mapped above, unmapped once.
        let status = unsafe { unmap_input_resource(self.encoder, mapped.mappedResource) };
        log_failure(status, "NvEncUnmapInputResource");

        if let Some(timing) = self.timing.as_mut() {
            timing.report_when_full();
        }
        let frames = result?;
        self.frame_count += 1;
        self.force_keyframe = false;
        Ok(frames)
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), MediaError> {
        let session = self
            .session
            .as_ref()
            .ok_or(MediaError::EncoderNotInitialized)?;
        self.change_rate(nv::StreamParams {
            bitrate_kbps,
            ..session.stream
        })?;
        if let Some(config) = &mut self.config {
            config.bitrate_kbps = bitrate_kbps;
        }
        log::debug!("Native NVENC bitrate changed to {bitrate_kbps} kbps");
        Ok(())
    }

    fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        let fps = fps.max(1);
        let session = self
            .session
            .as_ref()
            .ok_or(MediaError::EncoderNotInitialized)?;
        self.change_rate(nv::StreamParams {
            fps,
            ..session.stream
        })?;
        if let Some(config) = &mut self.config {
            config.fps = fps;
        }
        log::debug!("Native NVENC frame rate changed to {fps}");
        Ok(())
    }

    fn yuv444(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.stream.yuv444)
    }

    fn encoder_info(&self) -> EncoderInfo {
        self.info.clone()
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        Ok(vec![])
    }

    fn shutdown(&mut self) {
        if !self.encoder.is_null() {
            // Buffers and registrations go before the session they belong to.
            for slot in self.slots.drain(..) {
                if !slot.bitstream.is_null() {
                    if let Some(destroy_bitstream_buffer) =
                        self.api.functions.nvEncDestroyBitstreamBuffer
                    {
                        // SAFETY: a bitstream buffer of this session, destroyed once.
                        let status =
                            unsafe { destroy_bitstream_buffer(self.encoder, slot.bitstream) };
                        log_failure(status, "NvEncDestroyBitstreamBuffer");
                    }
                }
                if !slot.registered.is_null() {
                    if let Some(unregister_resource) = self.api.functions.nvEncUnregisterResource {
                        // SAFETY: a resource registered with this session,
                        // unregistered once; its texture is released after.
                        let status = unsafe { unregister_resource(self.encoder, slot.registered) };
                        log_failure(status, "NvEncUnregisterResource");
                    }
                }
            }
            if let Some(destroy_encoder) = self.api.functions.nvEncDestroyEncoder {
                // SAFETY: the session of this encoder, destroyed once (the
                // handle is cleared below).
                let status = unsafe { destroy_encoder(self.encoder) };
                log_failure(status, "NvEncDestroyEncoder");
            }
        }
        self.slots.clear();
        self.encoder = ptr::null_mut();
        self.session = None;
        self.sps_pps.clear();
        self.device = None;
        self.context = None;
        self.video_device = None;
        self.video_context = None;
        self.video_processor = None;
        self.video_enumerator = None;
        self.initialized = false;
    }
}

impl Drop for WindowsNvencEncoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}
