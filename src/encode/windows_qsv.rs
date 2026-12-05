//! Native Windows Intel Quick Sync Video encoder on Direct3D 11 textures.
//!
//! This module avoids FFmpeg for Intel GPUs. It loads `libvpl.dll` (the VPL
//! dispatcher), opens a hardware session on the capture device's adapter,
//! converts each captured frame to NV12 in a texture of its own, hands that
//! texture to the encoder as an `mfxFrameSurface1` in video memory and copies
//! the finished frame out of the bitstream buffer.
//!
//! What the encoder is asked to do (rate control, GOP, coding options) is
//! decided in [`super::qsv_config`]; the API structs are in
//! [`super::qsv_sys`]. This file makes the calls.
//!
//! Supports H.264, H.265 and AV1 (hardware permitting), 8-bit 4:2:0.

#![cfg(target_os = "windows")]

use std::ffi::{c_void, CString};
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::{LUID, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

use super::qsv_config::{self, EncodeParams};
use super::qsv_sys::*;
use crate::capture::gpu_buffer::GpuBuffer;
use crate::encode::{EncoderConfig, VideoEncoder};
use crate::error::MediaError;
use crate::types::*;

/// Input textures the encoder rotates through. With one frame in flight and
/// no B-frames the encoder gives a surface back as soon as its frame is
/// done; the spare ones cover an encoder that holds on a little longer.
const INPUT_RING_SIZE: usize = 4;

/// PCI vendor id of Intel, for the session filter.
const INTEL_VENDOR_ID: u32 = 0x8086;

/// How long one wait for a finished frame may take before it is asked again,
/// and how long in total (FFmpeg waits in steps of one second too).
const SYNC_WAIT_MS: u32 = 1_000;
const SYNC_TIMEOUT: Duration = Duration::from_secs(60);

/// The pause before a busy device is asked again, and how often.
const BUSY_PAUSE: Duration = Duration::from_micros(500);
const BUSY_RETRIES: u32 = 4_000;

/// Implementations the dispatcher is asked for before giving up.
const MAX_IMPLEMENTATIONS: u32 = 16;

// ─── VPL function table ─────────────────────────────────────────────────────

struct VplFunctions {
    // Dispatcher.
    load: MfxLoadFn,
    unload: MfxUnloadFn,
    create_config: MfxCreateConfigFn,
    set_config_filter_property: MfxSetConfigFilterPropertyFn,
    create_session: MfxCreateSessionFn,
    /// The Media SDK 1.x way to a session, for a dispatcher whose loader
    /// finds nothing.
    init: Option<MfxInitFn>,
    close: MfxCloseFn,
    query_version: Option<MfxQueryVersionFn>,

    // Session.
    set_handle: MfxVideoCoreSetHandleFn,
    set_frame_allocator: MfxVideoCoreSetFrameAllocatorFn,
    sync_operation: MfxVideoCoreSyncOperationFn,

    // Encoder.
    encode_query: MfxVideoEncodeQueryFn,
    encode_init: MfxVideoEncodeParamFn,
    encode_reset: MfxVideoEncodeParamFn,
    encode_close: MfxVideoEncodeCloseFn,
    encode_get_video_param: MfxVideoEncodeParamFn,
    encode_frame_async: MfxVideoEncodeEncodeFrameAsyncFn,
}

struct VplApi {
    _library: windows::Win32::Foundation::HMODULE,
    functions: VplFunctions,
}

// SAFETY: the table holds function pointers into a DLL that stays loaded for
// the life of the process (it is never freed) and a module handle that is
// only kept; neither is tied to a thread.
unsafe impl Send for VplApi {}
// SAFETY: as above; the table is read-only after `load`.
unsafe impl Sync for VplApi {}

impl VplApi {
    fn load() -> Result<Arc<Self>, MediaError> {
        let dll = CString::new("libvpl.dll").unwrap();
        // SAFETY: `dll` is a NUL-terminated string that outlives the call.
        let library = unsafe { LoadLibraryA(PCSTR(dll.as_ptr() as *const u8)) }.map_err(|e| {
            MediaError::EncoderInitFailed(format!("LoadLibraryA(libvpl.dll) failed: {e}"))
        })?;

        let resolve = |name: &str| -> *mut c_void {
            let cname = CString::new(name).unwrap();
            // SAFETY: `library` is the module just loaded and `cname` a
            // NUL-terminated string that outlives the call.
            unsafe { GetProcAddress(library, PCSTR(cname.as_ptr() as *const u8)) }
                .map(|f| f as *mut c_void)
                .unwrap_or(ptr::null_mut())
        };

        // An export the encoder cannot do without.
        macro_rules! required {
            ($name:literal) => {{
                let address = resolve($name);
                if address.is_null() {
                    return Err(MediaError::EncoderInitFailed(format!(
                        "libvpl.dll does not export {}",
                        $name
                    )));
                }
                // SAFETY: `address` is the non-null address of the export
                // `$name`, whose C prototype is the function pointer type of
                // the field this value initialises (see `qsv_sys`). A data
                // pointer and a function pointer have the same size here.
                unsafe { std::mem::transmute::<*mut c_void, _>(address) }
            }};
        }
        // An export that may be missing: null becomes `None`.
        macro_rules! optional {
            ($name:literal) => {{
                // SAFETY: as for `required!`; `Option` of a function pointer
                // has the layout of a nullable pointer.
                unsafe { std::mem::transmute::<*mut c_void, Option<_>>(resolve($name)) }
            }};
        }

        let functions = VplFunctions {
            load: required!("MFXLoad"),
            unload: required!("MFXUnload"),
            create_config: required!("MFXCreateConfig"),
            set_config_filter_property: required!("MFXSetConfigFilterProperty"),
            create_session: required!("MFXCreateSession"),
            init: optional!("MFXInit"),
            close: required!("MFXClose"),
            query_version: optional!("MFXQueryVersion"),
            set_handle: required!("MFXVideoCORE_SetHandle"),
            set_frame_allocator: required!("MFXVideoCORE_SetFrameAllocator"),
            sync_operation: required!("MFXVideoCORE_SyncOperation"),
            encode_query: required!("MFXVideoENCODE_Query"),
            encode_init: required!("MFXVideoENCODE_Init"),
            encode_reset: required!("MFXVideoENCODE_Reset"),
            encode_close: required!("MFXVideoENCODE_Close"),
            encode_get_video_param: required!("MFXVideoENCODE_GetVideoParam"),
            encode_frame_async: required!("MFXVideoENCODE_EncodeFrameAsync"),
        };

        Ok(Arc::new(Self {
            _library: library,
            functions,
        }))
    }
}

// ─── Frame allocator ────────────────────────────────────────────────────────
//
// For input in video memory the library does not look into the surface: it
// asks the application, through these callbacks, which Direct3D texture a
// frame's `MemId` stands for. The encoder's `MemId` *is* the texture
// pointer, so the callbacks need no state.

/// `mfxFrameAllocator::Alloc`. The input textures are created by the encoder
/// below and never requested through here; frames the library needs for
/// itself it allocates on its own when the application declines.
unsafe extern "C" fn frame_alloc(
    _pthis: MfxHdl,
    _request: *mut MfxFrameAllocRequest,
    _response: *mut MfxFrameAllocResponse,
) -> MfxStatus {
    MFX_ERR_UNSUPPORTED
}

/// `mfxFrameAllocator::Lock` and `Unlock`: the frames are GPU textures and
/// are not mapped for the library.
unsafe extern "C" fn frame_lock(
    _pthis: MfxHdl,
    _mid: MfxMemId,
    _data: *mut MfxFrameData,
) -> MfxStatus {
    MFX_ERR_UNSUPPORTED
}

/// `mfxFrameAllocator::GetHDL`: for Direct3D 11 the handle is an
/// `mfxHDLPair` of the texture and the subresource index.
unsafe extern "C" fn frame_get_hdl(
    _pthis: MfxHdl,
    mid: MfxMemId,
    handle: *mut MfxHdl,
) -> MfxStatus {
    if mid.is_null() || handle.is_null() {
        return MFX_ERR_UNSUPPORTED;
    }
    // SAFETY: with a Direct3D 11 device set on the session the library
    // passes the address of an `mfxHDLPair` here (the API's contract for
    // `GetHDL`), valid for writes for the duration of the call.
    unsafe {
        let pair = handle as *mut MfxHdlPair;
        (*pair).first = mid;
        // Each input texture is a single one, not an array: subresource 0.
        (*pair).second = ptr::null_mut();
    }
    MFX_ERR_NONE
}

/// `mfxFrameAllocator::Free`: nothing was allocated through `Alloc`.
unsafe extern "C" fn frame_free(
    _pthis: MfxHdl,
    _response: *mut MfxFrameAllocResponse,
) -> MfxStatus {
    MFX_ERR_NONE
}

fn frame_allocator() -> MfxFrameAllocator {
    let mut allocator = MfxFrameAllocator::zeroed();
    allocator.alloc = Some(frame_alloc);
    allocator.lock = Some(frame_lock);
    allocator.unlock = Some(frame_lock);
    allocator.get_hdl = Some(frame_get_hdl);
    allocator.free = Some(frame_free);
    allocator
}

// ─── Encoder implementation ─────────────────────────────────────────────────

struct InputSlot {
    /// Keeps the texture alive; `surface.data.mem_id` is its raw pointer.
    texture: ID3D11Texture2D,
    /// Boxed: the library keeps the surface's address while it holds it.
    surface: Box<MfxFrameSurface1>,
}

/// The adapter of the capture device, for the session filter.
struct AdapterId {
    device_id: u16,
    luid: LUID,
}

/// One frame as it came out of the bitstream buffer.
struct Output {
    length: usize,
    frame_type: u16,
    time_stamp: u64,
}

pub struct WindowsQsvEncoder {
    api: Arc<VplApi>,
    /// The dispatcher's loader the session came from (null for a session
    /// made by `MFXInit`). Unloaded after the session is closed.
    loader: MfxLoader,
    session: MfxSession,
    /// Whether `MFXVideoENCODE_Init` has succeeded on the session.
    encoder_open: bool,
    /// The callbacks registered with the session; kept for as long as it.
    allocator: Box<MfxFrameAllocator>,
    /// The parameters the encoder runs with, as `Query` returned them.
    /// Boxed: `video.ext_param` points into it.
    params: Option<Box<EncodeParams>>,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    video_device: Option<ID3D11VideoDevice>,
    video_context: Option<ID3D11VideoContext>,
    video_processor: Option<ID3D11VideoProcessor>,
    video_enumerator: Option<ID3D11VideoProcessorEnumerator>,
    slots: Vec<InputSlot>,
    next_slot: usize,
    bitstream: Vec<u8>,
    /// Frames the encoder gave up while it was drained for a `Reset`.
    pending: Vec<EncodedVideoFrame>,
    config: Option<EncoderConfig>,
    codec: VideoCodec,
    info: EncoderInfo,
    initialized: bool,
    force_keyframe: bool,
    frame_count: u64,
}

// SAFETY: the session, the loader and the surfaces are plain handles and
// memory that the API lets any thread use as long as the calls do not
// overlap, and `&mut self` on every method rules overlap out. The Direct3D
// interfaces are free-threaded COM objects; the device is switched to
// multithread protection in `initialize`.
unsafe impl Send for WindowsQsvEncoder {}

impl WindowsQsvEncoder {
    pub fn new() -> Result<Self, MediaError> {
        let api = VplApi::load()?;
        Ok(Self {
            api,
            loader: ptr::null_mut(),
            session: ptr::null_mut(),
            encoder_open: false,
            allocator: Box::new(frame_allocator()),
            params: None,
            device: None,
            context: None,
            video_device: None,
            video_context: None,
            video_processor: None,
            video_enumerator: None,
            slots: Vec::new(),
            next_slot: 0,
            bitstream: Vec::new(),
            pending: Vec::new(),
            config: None,
            codec: VideoCodec::H264,
            info: EncoderInfo {
                name: "native_qsv_d3d11".to_string(),
                hw_type: HwAccelType::Qsv,
                supported_codecs: vec![VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1],
            },
            initialized: false,
            force_keyframe: false,
            frame_count: 0,
        })
    }

    pub fn is_available() -> bool {
        Self::new().is_ok()
    }

    /// The adapter the capture device lives on.
    fn adapter_id(device: &ID3D11Device) -> Option<AdapterId> {
        let dxgi_device: IDXGIDevice = device.cast().ok()?;
        // SAFETY: plain COM calls on a live interface.
        let desc = unsafe { dxgi_device.GetAdapter().ok()?.GetDesc().ok()? };
        Some(AdapterId {
            device_id: desc.DeviceId as u16,
            luid: desc.AdapterLuid,
        })
    }

    /// Adds one filter to the loader: only implementations whose property
    /// `name` has this value are offered. Each filter gets a config object of
    /// its own, which every version of the dispatcher combines with "and".
    fn add_filter(&self, loader: MfxLoader, name: &str, type_: i32, data: MfxVariantData) -> bool {
        let f = &self.api.functions;
        let cname = CString::new(name).unwrap();
        let mut value = MfxVariant::zeroed();
        value.type_ = type_;
        value.data = data;
        // SAFETY: `loader` is a live loader; the config object it returns
        // belongs to it. `cname` is NUL-terminated and outlives the call; a
        // pointer in `data` is valid for the call (see `loader_session`).
        let status = unsafe {
            let config = (f.create_config)(loader);
            if config.is_null() {
                return false;
            }
            (f.set_config_filter_property)(config, cname.as_ptr() as *const u8, value)
        };
        if status != MFX_ERR_NONE {
            log::debug!("QSV: the dispatcher refused the filter {name}: {status}");
        }
        status == MFX_ERR_NONE
    }

    /// A hardware session from the dispatcher: Intel, Direct3D 11 and, when
    /// `adapter` is given, on that adapter (FFmpeg filters the same way).
    fn loader_session(&self, adapter: Option<&AdapterId>) -> Option<(MfxLoader, MfxSession)> {
        let f = &self.api.functions;
        // SAFETY: `MFXLoad` takes nothing and returns a loader or null.
        let loader = unsafe { (f.load)() };
        if loader.is_null() {
            return None;
        }

        let u32_ = |v: u32| MfxVariantData { u32_: v };
        let mut filtered = self.add_filter(
            loader,
            "mfxImplDescription.Impl",
            MFX_VARIANT_TYPE_U32,
            u32_(MFX_IMPL_TYPE_HARDWARE),
        ) && self.add_filter(
            loader,
            "mfxImplDescription.VendorID",
            MFX_VARIANT_TYPE_U32,
            u32_(INTEL_VENDOR_ID),
        ) && self.add_filter(
            loader,
            "mfxImplDescription.AccelerationMode",
            MFX_VARIANT_TYPE_U32,
            u32_(MFX_ACCEL_MODE_VIA_D3D11),
        );
        // `luid` outlives every use the dispatcher can make of the pointer:
        // it is alive until this function returns, after the session exists.
        let mut luid = adapter.map(|a| a.luid);
        if let (true, Some(adapter), Some(luid)) = (filtered, adapter, luid.as_mut()) {
            filtered = self.add_filter(
                loader,
                "mfxExtendedDeviceId.DeviceID",
                MFX_VARIANT_TYPE_U16,
                MfxVariantData {
                    u16_: adapter.device_id,
                },
            ) && self.add_filter(
                loader,
                "mfxExtendedDeviceId.DeviceLUID",
                MFX_VARIANT_TYPE_PTR,
                MfxVariantData {
                    ptr: (luid as *mut LUID).cast(),
                },
            ) && self.add_filter(
                loader,
                "mfxExtendedDeviceId.LUIDDeviceNodeMask",
                MFX_VARIANT_TYPE_U32,
                u32_(1),
            );
        }

        let mut session: MfxSession = ptr::null_mut();
        if filtered {
            for index in 0..MAX_IMPLEMENTATIONS {
                // SAFETY: `loader` is live and `session` a valid place for
                // the result.
                let status = unsafe { (f.create_session)(loader, index, &mut session) };
                if status == MFX_ERR_NONE && !session.is_null() {
                    return Some((loader, session));
                }
                session = ptr::null_mut();
                if status == MFX_ERR_NOT_FOUND {
                    // Past the last implementation that passes the filters.
                    break;
                }
            }
        }
        // SAFETY: `loader` is live and no session was made from it.
        unsafe { (f.unload)(loader) };
        None
    }

    /// A hardware session the Media SDK 1.x way.
    fn legacy_session(&self) -> Option<MfxSession> {
        let init = self.api.functions.init?;
        // The oldest API the dispatcher may pick; newer is welcome.
        let mut version = MfxVersion { minor: 0, major: 1 };
        let mut session: MfxSession = ptr::null_mut();
        // SAFETY: both pointers are to live locals.
        let status = unsafe {
            init(
                MFX_IMPL_HARDWARE_ANY | MFX_IMPL_VIA_D3D11,
                &mut version,
                &mut session,
            )
        };
        (status == MFX_ERR_NONE && !session.is_null()).then_some(session)
    }

    fn init_session(&mut self, device: &ID3D11Device) -> Result<(), MediaError> {
        let adapter = Self::adapter_id(device);
        // On the capture device's adapter first. A dispatcher too old to
        // know adapters gets a second try without that filter; whether the
        // session it picks can use the device shows at `SetHandle`.
        let from_loader = adapter
            .as_ref()
            .and_then(|adapter| self.loader_session(Some(adapter)))
            .or_else(|| self.loader_session(None));
        match from_loader {
            Some((loader, session)) => {
                self.loader = loader;
                self.session = session;
            }
            None => {
                self.session = self.legacy_session().ok_or_else(|| {
                    MediaError::EncoderInitFailed(
                        "no Intel hardware implementation of VPL / Media SDK for Direct3D 11"
                            .into(),
                    )
                })?;
            }
        }

        let f = &self.api.functions;
        if let Some(query_version) = f.query_version {
            let mut version = MfxVersion::zeroed();
            // SAFETY: the session is live and `version` a live local.
            if unsafe { query_version(self.session, &mut version) } == MFX_ERR_NONE {
                log::info!(
                    "QSV session opened ({}), API {}.{}",
                    if self.loader.is_null() {
                        "MFXInit"
                    } else {
                        "MFXLoad"
                    },
                    version.major,
                    version.minor
                );
            }
        }

        // SAFETY: the session is live; `device` is a live Direct3D 11 device
        // that `self.device` keeps alive for as long as the session.
        let status =
            unsafe { (f.set_handle)(self.session, MFX_HANDLE_D3D11_DEVICE, device.as_raw()) };
        if status != MFX_ERR_NONE {
            return Err(MediaError::EncoderInitFailed(format!(
                "MFXVideoCORE_SetHandle(D3D11) failed: {status}"
            )));
        }
        // SAFETY: the session is live; the allocator struct is boxed in
        // `self` and outlives the session, and its callbacks are the
        // functions above, which are valid for the life of the process.
        let status = unsafe { (f.set_frame_allocator)(self.session, &mut *self.allocator) };
        if status != MFX_ERR_NONE {
            return Err(MediaError::EncoderInitFailed(format!(
                "MFXVideoCORE_SetFrameAllocator failed: {status}"
            )));
        }
        Ok(())
    }

    /// `Query` then `Init` with `params`. On success the encoder is open and
    /// `params` holds what the library made of the request.
    fn open_encoder(&mut self, params: &mut EncodeParams) -> Result<(), MediaError> {
        let f = &self.api.functions;
        params.link();
        let video: *mut MfxVideoParam = &mut params.video;
        // In and out are the same struct: the library corrects it in place.
        // SAFETY: the session is live; `video` and the extension buffers it
        // points to (`link`) are in `params`, which is borrowed for the call
        // and does not move during it.
        let status = unsafe { (f.encode_query)(self.session, video, video) };
        if status < MFX_ERR_NONE {
            return Err(MediaError::EncoderInitFailed(format!(
                "MFXVideoENCODE_Query failed: {status}"
            )));
        }
        if status > MFX_ERR_NONE {
            log::warn!("QSV: MFXVideoENCODE_Query adjusted the parameters ({status})");
        }
        // SAFETY: as for `Query`.
        let status = unsafe { (f.encode_init)(self.session, video) };
        if status < MFX_ERR_NONE {
            return Err(MediaError::EncoderInitFailed(format!(
                "MFXVideoENCODE_Init failed: {status}"
            )));
        }
        if status > MFX_ERR_NONE {
            log::warn!("QSV: MFXVideoENCODE_Init returned the warning {status}");
        }
        self.encoder_open = true;
        Ok(())
    }

    fn close_encoder(&mut self) {
        if self.encoder_open && !self.session.is_null() {
            // SAFETY: the session is live and its encoder was initialised.
            unsafe { (self.api.functions.encode_close)(self.session) };
        }
        self.encoder_open = false;
    }

    fn init_encoder(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        let mut last_error = None;
        for &attempt in qsv_config::attempts(config.codec) {
            let mut params = Box::new(
                EncodeParams::new(config, attempt).map_err(MediaError::EncoderInitFailed)?,
            );
            match self.open_encoder(&mut params) {
                Ok(()) => {
                    self.params = Some(params);
                    self.read_back_parameters();
                    return Ok(());
                }
                Err(err) => {
                    log::warn!(
                        "QSV: {:?} with low power {} and rate control {} did not open: {err}",
                        config.codec,
                        if attempt.low_power { "on" } else { "off" },
                        attempt.rate_control,
                    );
                    last_error = Some(err);
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| MediaError::EncoderInitFailed("no QSV configuration".into())))
    }

    /// Asks the encoder what it runs with: logs it and makes the bitstream
    /// buffer as large as the encoder says a frame can get.
    fn read_back_parameters(&mut self) {
        let Some(params) = self.params.as_ref() else {
            return;
        };
        let mut actual = MfxVideoParam::zeroed();
        // SAFETY: the session is live with an open encoder; `actual` is a
        // live local without extension buffers.
        let status =
            unsafe { (self.api.functions.encode_get_video_param)(self.session, &mut actual) };
        let mfx = if status == MFX_ERR_NONE {
            let mfx = &actual.mfx;
            log::info!(
                "QSV encoder runs with: rate control {} target {} max {} kbps (x{}), \
                 buffer {} KB, GOP {} ref dist {}, {} ref frame(s), async depth {}, \
                 low power {:#x}, target usage {}",
                mfx.rate_control_method,
                mfx.target_kbps,
                mfx.max_kbps,
                mfx.brc_param_multiplier,
                mfx.buffer_size_in_kb,
                mfx.gop_pic_size,
                mfx.gop_ref_dist,
                mfx.num_ref_frame,
                actual.async_depth,
                mfx.low_power,
                mfx.target_usage,
            );
            if mfx.gop_ref_dist > 1 || actual.async_depth > 1 {
                log::warn!("QSV: the encoder did not take the low-delay settings as asked");
            }
            let mut mfx = *mfx;
            if mfx.frame_info.width == 0 || mfx.frame_info.height == 0 {
                mfx.frame_info = params.video.mfx.frame_info;
            }
            mfx
        } else {
            log::warn!("QSV: MFXVideoENCODE_GetVideoParam failed: {status}");
            let mut mfx = params.video.mfx;
            // Not what the encoder reported: size by the frame instead.
            mfx.buffer_size_in_kb = 0;
            mfx
        };
        let capacity = qsv_config::bitstream_capacity(&mfx);
        if self.bitstream.len() < capacity {
            self.bitstream.resize(capacity, 0);
        }
    }

    fn create_input_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, MediaError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // The video processor renders into the texture and the encoder
            // reads it; nothing samples it. Render target alone is also what
            // Sunshine and FFmpeg give the Quick Sync encoder.
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` is a valid description and `texture` a live local.
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(|e| {
                    MediaError::EncoderInitFailed(format!(
                        "CreateTexture2D(NV12 input) failed: {e}"
                    ))
                })?;
        }
        texture.ok_or_else(|| MediaError::EncoderInitFailed("CreateTexture2D returned None".into()))
    }

    /// The input textures, each with the surface that names it to the
    /// encoder. The surfaces carry the frame description the encoder was
    /// opened with.
    fn create_slots(&mut self) -> Result<(), MediaError> {
        let device = self
            .device
            .as_ref()
            .ok_or(MediaError::EncoderNotInitialized)?;
        let info = self
            .params
            .as_ref()
            .ok_or(MediaError::EncoderNotInitialized)?
            .video
            .mfx
            .frame_info;

        self.slots.clear();
        for _ in 0..INPUT_RING_SIZE {
            let texture =
                Self::create_input_texture(device, info.width.into(), info.height.into())?;
            let mut surface = Box::new(MfxFrameSurface1::zeroed());
            surface.info = info;
            // The frame is in video memory: no plane pointers, only the id
            // the frame allocator's `GetHDL` turns into the texture.
            surface.data.mem_id = texture.as_raw();
            self.slots.push(InputSlot { texture, surface });
        }
        self.next_slot = 0;
        Ok(())
    }

    /// The next input slot the encoder is not holding.
    fn free_slot(&mut self) -> Option<usize> {
        let count = self.slots.len();
        let found = (0..count)
            .map(|i| (self.next_slot + i) % count)
            .find(|&i| {
                // SAFETY: the surface is live in `self`. The library counts
                // `Locked` up and down from its own threads, hence the
                // volatile read of a field that may change under us.
                unsafe { ptr::read_volatile(&self.slots[i].surface.data.locked) == 0 }
            })?;
        self.next_slot = (found + 1) % count;
        Some(found)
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
        // SAFETY: plain COM calls with a valid description.
        let enumerator =
            unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }.map_err(|e| {
                MediaError::EncodeError(format!("CreateVideoProcessorEnumerator failed: {e}"))
            })?;
        // SAFETY: as above.
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|e| MediaError::EncodeError(format!("CreateVideoProcessor failed: {e}")))?;
        // The same colourspace the stream signals (`qsv_config`).
        let colorspace = qsv_config::stream_colorspace(config);
        super::set_video_processor_colorspace(&video_context, &processor, &colorspace);
        // The input texture is padded to a multiple of 16; the picture goes
        // into its top left corner at its own size. Without the rectangles
        // the processor would stretch it over the padding, and the crop
        // would then cut the stretched picture.
        let picture = RECT {
            left: 0,
            top: 0,
            right: config.width as i32,
            bottom: config.height as i32,
        };
        // SAFETY: `picture` is a live local, read during the calls.
        unsafe {
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&picture));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&picture));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&picture));
        }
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

        // SAFETY: `src_texture` is the live `ID3D11Texture2D` of the capture
        // buffer; it is borrowed, not owned, hence `ManuallyDrop`.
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
        // SAFETY: plain COM calls with valid descriptions and live locals.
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
        // SAFETY: as above.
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
        // SAFETY: the processor, the views and `streams` are live for the
        // call.
        let blt = unsafe {
            video_context.VideoProcessorBlt(
                processor,
                &output_view,
                self.frame_count as u32,
                &streams,
            )
        };
        // SAFETY: the stream struct owns its reference to the input view
        // and has no destructor of its own; it is dropped here, once, and
        // `streams` is not used again.
        unsafe { ManuallyDrop::drop(&mut streams[0].pInputSurface) };
        blt.map_err(|e| MediaError::EncodeError(format!("VideoProcessorBlt failed: {e}")))?;
        if let Some(context) = &self.context {
            // SAFETY: plain COM call.
            unsafe { context.Flush() };
        }
        Ok(())
    }

    /// One `EncodeFrameAsync` and the wait for its result.
    ///
    /// `surface` null drains the encoder. `Ok(None)` means the encoder took
    /// the input (or has nothing left) and produced no frame; `Ok(Some)`
    /// that a frame is at the start of `self.bitstream`.
    fn run_encoder(
        &mut self,
        surface: *mut MfxFrameSurface1,
        keyframe: bool,
    ) -> Result<Option<Output>, MediaError> {
        let encode = self.api.functions.encode_frame_async;
        let sync = self.api.functions.sync_operation;

        // Asks for an IDR: an I-frame that is a reference and starts a new
        // sequence (FFmpeg's `forced_idr`, which Sunshine sets, sends the
        // same three flags).
        let mut ctrl = MfxEncodeCtrl::zeroed();
        ctrl.frame_type = MFX_FRAMETYPE_I | MFX_FRAMETYPE_REF | MFX_FRAMETYPE_IDR;
        let ctrl_ptr: *mut MfxEncodeCtrl = if keyframe && !surface.is_null() {
            &mut ctrl
        } else {
            ptr::null_mut()
        };

        let mut enlarged = 0;
        loop {
            let mut bs = MfxBitstream::zeroed();
            bs.data = self.bitstream.as_mut_ptr();
            bs.max_length = self.bitstream.len().min(u32::MAX as usize) as u32;
            // The sync point is an opaque pointer-sized handle the call
            // writes; it stays null when the call produced no output.
            let mut sync_point: MfxSyncPoint = ptr::null_mut();

            let mut busy = 0;
            let status = loop {
                // SAFETY: the session is live with an open encoder. `ctrl`,
                // `bs` and `sync_point` are locals that live until the
                // operation is synchronised below; `bs.data` points to
                // `self.bitstream`, which is not touched until then;
                // `surface` is null or a boxed surface in `self.slots` that
                // stays where it is while the library holds it.
                let status =
                    unsafe { encode(self.session, ctrl_ptr, surface, &mut bs, &mut sync_point) };
                if status != MFX_WRN_DEVICE_BUSY && status != MFX_WRN_IN_EXECUTION {
                    break status;
                }
                busy += 1;
                if busy > BUSY_RETRIES {
                    return Err(MediaError::EncodeError(
                        "MFXVideoENCODE_EncodeFrameAsync: the device stayed busy".into(),
                    ));
                }
                std::thread::sleep(BUSY_PAUSE);
            };

            if status == MFX_ERR_MORE_DATA {
                // The frame was taken and nothing is ready (or, when
                // draining, nothing is left).
                return Ok(None);
            }
            if status == MFX_ERR_NOT_ENOUGH_BUFFER && enlarged < 4 {
                // The frame does not fit: a larger buffer and the same call
                // again.
                enlarged += 1;
                let larger = self.bitstream.len().max(64 * 1024) * 2;
                self.bitstream.resize(larger, 0);
                continue;
            }
            if status < MFX_ERR_NONE {
                return Err(MediaError::EncodeError(format!(
                    "MFXVideoENCODE_EncodeFrameAsync failed: {status}"
                )));
            }
            if status > MFX_ERR_NONE {
                log::debug!("QSV: MFXVideoENCODE_EncodeFrameAsync returned the warning {status}");
            }
            if sync_point.is_null() {
                return Ok(None);
            }

            let started = Instant::now();
            let status = loop {
                // SAFETY: the session is live and `sync_point` is the handle
                // the call above returned, used once.
                let status = unsafe { sync(self.session, sync_point, SYNC_WAIT_MS) };
                if status != MFX_WRN_IN_EXECUTION || started.elapsed() > SYNC_TIMEOUT {
                    break status;
                }
            };
            if status != MFX_ERR_NONE {
                return Err(MediaError::EncodeError(format!(
                    "MFXVideoCORE_SyncOperation failed: {status}"
                )));
            }

            let offset = bs.data_offset as usize;
            let length = bs.data_length as usize;
            if length == 0 {
                return Ok(None);
            }
            if offset + length > self.bitstream.len() {
                return Err(MediaError::EncodeError(
                    "the encoder reported more data than the bitstream buffer holds".into(),
                ));
            }
            if offset != 0 {
                self.bitstream.copy_within(offset..offset + length, 0);
            }
            return Ok(Some(Output {
                length,
                frame_type: bs.frame_type,
                time_stamp: bs.time_stamp,
            }));
        }
    }

    fn frame_duration_us(&self) -> u64 {
        match self.config.as_ref().map(|c| c.fps) {
            Some(fps) if fps > 0 => 1_000_000 / u64::from(fps),
            _ => 0,
        }
    }

    fn encoded_frame(&self, output: &Output, pts_us: u64) -> EncodedVideoFrame {
        // A keyframe is an IDR (for AV1 the encoder reports its key frames
        // with the same flag). A plain I-frame is not a place to join.
        let is_key = output.frame_type & (MFX_FRAMETYPE_IDR | MFX_FRAMETYPE_X_IDR) != 0;
        EncodedVideoFrame {
            data: self.bitstream[..output.length].to_vec(),
            frame_type: if is_key {
                FrameType::Key
            } else {
                FrameType::Inter
            },
            pts: pts_us,
            duration: self.frame_duration_us(),
            codec: self.codec,
        }
    }

    /// Takes out of the encoder whatever it still holds, into
    /// `self.pending`. With one frame in flight and every frame waited for
    /// that is normally nothing.
    fn drain(&mut self) -> Result<(), MediaError> {
        // Bounded: the encoder cannot hold more frames than it has surfaces.
        for _ in 0..=INPUT_RING_SIZE {
            match self.run_encoder(ptr::null_mut(), false)? {
                Some(output) => {
                    let pts_us = qsv_config::timestamp_to_us(output.time_stamp);
                    let frame = self.encoded_frame(&output, pts_us);
                    self.pending.push(frame);
                }
                None => break,
            }
        }
        Ok(())
    }

    /// Makes the running encoder take `self.params` as they are now.
    ///
    /// `MFXVideoENCODE_Reset` keeps the session, the surfaces and, where the
    /// change allows it, the sequence: with the HRD off a new bitrate needs
    /// no keyframe. If the encoder refuses the reset it is closed and opened
    /// again with the new parameters, and the stream restarts with a
    /// keyframe.
    fn apply_parameters(&mut self, what: &str) -> Result<(), MediaError> {
        self.drain()?;
        let mut params = self
            .params
            .take()
            .ok_or(MediaError::EncoderNotInitialized)?;
        params.link();
        // SAFETY: the session is live with an open encoder that has no
        // frame in flight; `params.video` and the extension buffers it
        // points to are in the box, which does not move during the call.
        let status = unsafe { (self.api.functions.encode_reset)(self.session, &mut params.video) };
        let result = if status >= MFX_ERR_NONE {
            if status > MFX_ERR_NONE {
                log::debug!("QSV: MFXVideoENCODE_Reset returned the warning {status}");
            }
            Ok(())
        } else {
            log::warn!(
                "QSV: MFXVideoENCODE_Reset refused the new {what} ({status}); reopening the encoder"
            );
            self.close_encoder();
            self.force_keyframe = true;
            self.open_encoder(&mut params).map_err(|err| {
                // Nothing is left to encode with.
                self.initialized = false;
                MediaError::EncodeError(format!("QSV: reopening for the new {what} failed: {err}"))
            })
        };
        self.params = Some(params);
        if result.is_ok() {
            self.read_back_parameters();
        }
        result
    }
}

impl VideoEncoder for WindowsQsvEncoder {
    fn initialize(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        if self.initialized || !self.session.is_null() {
            self.shutdown();
        }
        let device_ptr = config
            .d3d11_device
            .ok_or_else(|| MediaError::EncoderInitFailed("D3D11 device not available".into()))?;
        let context_ptr = config
            .d3d11_context
            .ok_or_else(|| MediaError::EncoderInitFailed("D3D11 context not available".into()))?;

        // SAFETY: the two pointers are the live device and context of the
        // capture, as `EncoderConfig` documents. They are borrowed
        // (`ManuallyDrop`) and cloned, which takes a reference of our own.
        let (device, context) = unsafe {
            let borrowed_device =
                ManuallyDrop::new(ID3D11Device::from_raw(device_ptr as *mut c_void));
            let borrowed_context =
                ManuallyDrop::new(ID3D11DeviceContext::from_raw(context_ptr as *mut c_void));
            ((*borrowed_device).clone(), (*borrowed_context).clone())
        };
        // The encoder uses the device from its own threads while the capture
        // and the conversion use it from ours: the device must serialise its
        // context (the API asks for this; Sunshine and FFmpeg set it too).
        match device.cast::<ID3D11Multithread>() {
            // SAFETY: plain COM call.
            Ok(multithread) => unsafe {
                let _ = multithread.SetMultithreadProtected(true);
            },
            Err(e) => log::warn!("QSV: the device has no ID3D11Multithread: {e}"),
        }
        self.device = Some(device.clone());
        self.context = Some(context);
        self.codec = config.codec;

        let opened = self
            .init_session(&device)
            .and_then(|()| self.init_encoder(config))
            .and_then(|()| self.create_slots());
        if let Err(err) = opened {
            self.shutdown();
            return Err(err);
        }
        self.config = Some(config.clone());
        self.initialized = true;
        self.force_keyframe = true;
        self.frame_count = 0;

        log::info!(
            "Native Windows QSV D3D11 initialized: {}x{} @{}fps {}kbps codec={:?}",
            config.width,
            config.height,
            config.fps,
            config.bitrate_kbps,
            self.codec,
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
                    "native Windows QSV requires GpuBuffer::D3D11Texture".into(),
                ))
            }
        };

        let slot_idx = self.free_slot().ok_or_else(|| {
            MediaError::EncodeError("QSV: the encoder holds every input surface".into())
        })?;
        let slot_texture = self.slots[slot_idx].texture.clone();
        self.convert_bgra_to_nv12(src_texture, src_index, &slot_texture)?;

        let surface: *mut MfxFrameSurface1 = &mut *self.slots[slot_idx].surface;
        // SAFETY: the surface is boxed in `self.slots` and the encoder does
        // not hold it (`free_slot`), so nothing else reads the field now.
        unsafe { (*surface).data.time_stamp = qsv_config::timestamp_from_us(pts_us) };

        let mut frames = std::mem::take(&mut self.pending);
        let keyframe = self.force_keyframe;
        if let Some(output) = self.run_encoder(surface, keyframe)? {
            // No reordering and one frame in flight: what comes out is the
            // frame that went in.
            frames.push(self.encoded_frame(&output, pts_us));
        }
        self.frame_count += 1;
        self.force_keyframe = false;
        Ok(frames)
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), MediaError> {
        if !self.initialized {
            return Err(MediaError::EncoderNotInitialized);
        }
        if self.config.as_ref().map(|c| c.bitrate_kbps) == Some(bitrate_kbps) {
            return Ok(());
        }
        self.params
            .as_mut()
            .ok_or(MediaError::EncoderNotInitialized)?
            .set_bitrate(bitrate_kbps);
        self.apply_parameters("bitrate")?;
        if let Some(config) = &mut self.config {
            config.bitrate_kbps = bitrate_kbps;
        }
        log::info!("Native QSV bitrate changed to {bitrate_kbps} kbps");
        Ok(())
    }

    fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        if !self.initialized {
            return Err(MediaError::EncoderNotInitialized);
        }
        let fps = fps.max(1);
        if self.config.as_ref().map(|c| c.fps) == Some(fps) {
            return Ok(());
        }
        self.params
            .as_mut()
            .ok_or(MediaError::EncoderNotInitialized)?
            .set_fps(fps);
        self.apply_parameters("frame rate")?;
        if let Some(config) = &mut self.config {
            config.fps = fps;
        }
        log::info!("Native QSV frame rate changed to {fps} fps");
        Ok(())
    }

    fn encoder_info(&self) -> EncoderInfo {
        self.info.clone()
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoFrame>, MediaError> {
        // Every frame is waited for in `encode`, so the encoder holds none;
        // only frames a parameter change drained can be left.
        Ok(std::mem::take(&mut self.pending))
    }

    fn shutdown(&mut self) {
        let f = &self.api.functions;
        if !self.session.is_null() {
            if self.encoder_open {
                // SAFETY: the session is live and its encoder initialised.
                unsafe { (f.encode_close)(self.session) };
            }
            // SAFETY: the session is live and not used after this.
            unsafe { (f.close)(self.session) };
        }
        if !self.loader.is_null() {
            // SAFETY: the loader is live and its session is closed.
            unsafe { (f.unload)(self.loader) };
        }
        self.session = ptr::null_mut();
        self.loader = ptr::null_mut();
        self.encoder_open = false;
        self.params = None;
        // Only now: the encoder may have held the surfaces until it closed.
        self.slots.clear();
        self.pending.clear();
        self.device = None;
        self.context = None;
        self.video_device = None;
        self.video_context = None;
        self.video_processor = None;
        self.video_enumerator = None;
        self.initialized = false;
    }
}

impl Drop for WindowsQsvEncoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}
