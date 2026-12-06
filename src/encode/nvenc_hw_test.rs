//! The native NVENC configuration against a real NVIDIA driver.
//!
//! `windows_nvenc.rs` cannot run on the Linux development box (it needs
//! D3D11), but everything it sends to the driver is built by the pure
//! functions of [`super::nvenc_config`]. This test sends the same structs to
//! the Linux driver, on one of two devices:
//!
//! * a CUDA context, with a system-memory input buffer (the default);
//! * with `LUNARIS_NVENC_TEST_API=opengl`, an OpenGL context (EGL on the
//!   NVIDIA device, no window system), with an NV12 texture that is
//!   registered and mapped per frame. This is the same sequence of calls as
//!   the D3D11 path of the Windows encoder (register, map, encode, read,
//!   unmap), with another resource type.
//!
//! Either way the driver needs its `nvidia_uvm` kernel module (see
//! `require_uvm`); `nvenc_hw_driver_accepts_the_bindings` runs without it.
//!
//! The struct layouts are the same on both systems (64-bit, asserted in
//! `nvenc_sys`).
//!
//! What it shows: the driver accepts the struct versions and the
//! configuration, every frame comes out at once, keyframes appear only on
//! request and carry their parameter sets, the rate control follows the
//! bitrate (also after `NvEncReconfigureEncoder`), and the stream decodes
//! with the colour description that was asked for.
//!
//! What it cannot show: registering and mapping D3D11 textures as such, and
//! anything the Windows driver does differently.
//!
//! Run on a machine with an NVIDIA GPU:
//!
//! ```text
//! cargo test --lib nvenc_hw -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `LUNARIS_NVENC_TEST_DEVICE` picks the CUDA device (default 0);
//! `LUNARIS_NVENC_TEST_OUT` is where the bitstreams are written (default:
//! the system's temporary directory). `ffmpeg` and `ffprobe` must be on PATH.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::path::PathBuf;
use std::process::Command;
use std::ptr;

use super::nvenc_config as nv;
use super::nvenc_sys as sys;
use crate::colorspace::{Colorspace, StreamColorspace};
use crate::types::VideoCodec;

// ---------------------------------------------------------------------------
// CUDA: only what it takes to have a context
// ---------------------------------------------------------------------------

type CuInit = unsafe extern "C" fn(c_uint) -> c_int;
type CuDeviceGet = unsafe extern "C" fn(*mut c_int, c_int) -> c_int;
type CuCtxCreate = unsafe extern "C" fn(*mut *mut c_void, c_uint, c_int) -> c_int;
type CuCtxDestroy = unsafe extern "C" fn(*mut c_void) -> c_int;

struct CudaContext {
    context: *mut c_void,
    destroy: CuCtxDestroy,
    _library: libloading::Library,
}

impl CudaContext {
    fn new() -> Result<Self, String> {
        let device_index: c_int = std::env::var("LUNARIS_NVENC_TEST_DEVICE")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        // SAFETY: the driver's CUDA library; its initialisers have no
        // preconditions.
        let library = unsafe { libloading::Library::new("libcuda.so.1") }
            .map_err(|e| format!("libcuda.so.1: {e}"))?;
        // SAFETY: the four functions have these signatures in cuda.h.
        let (init, device_get, create, destroy) = unsafe {
            (
                *library.get::<CuInit>(b"cuInit\0").unwrap(),
                *library.get::<CuDeviceGet>(b"cuDeviceGet\0").unwrap(),
                *library.get::<CuCtxCreate>(b"cuCtxCreate_v2\0").unwrap(),
                *library.get::<CuCtxDestroy>(b"cuCtxDestroy_v2\0").unwrap(),
            )
        };
        let mut device = 0;
        let mut context = ptr::null_mut();
        let step = |result: c_int, call: &str| match result {
            0 => Ok(()),
            code => Err(format!("{call} failed with CUDA error {code}")),
        };
        // SAFETY: plain CUDA calls with valid out pointers. The context
        // stays current on this thread, which is the one that encodes.
        unsafe {
            step(init(0), "cuInit")?;
            step(device_get(&mut device, device_index), "cuDeviceGet")?;
            step(create(&mut context, 0, device), "cuCtxCreate")?;
        }
        Ok(Self {
            context,
            destroy,
            _library: library,
        })
    }
}

impl Drop for CudaContext {
    fn drop(&mut self) {
        // SAFETY: the context created in `new`, destroyed once, after the
        // NVENC session on it (field order in `Session`).
        unsafe { (self.destroy)(self.context) };
    }
}

// ---------------------------------------------------------------------------
// OpenGL: a context on the NVIDIA GPU without a window system
// ---------------------------------------------------------------------------

const EGL_PLATFORM_DEVICE_EXT: c_uint = 0x313F;
const EGL_VENDOR: c_int = 0x3053;
const EGL_OPENGL_API: c_uint = 0x30A2;
const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_RED: c_uint = 0x1903;
const GL_R8: c_int = 0x8229;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const GL_UNPACK_ALIGNMENT: c_uint = 0x0CF5;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_NEAREST: c_int = 0x2600;

type EglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *mut c_void;

/// The GL functions the test calls.
struct Gl {
    gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    tex_parameteri: unsafe extern "C" fn(c_uint, c_uint, c_int),
    pixel_storei: unsafe extern "C" fn(c_uint, c_int),
    #[allow(clippy::type_complexity)]
    tex_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    #[allow(clippy::type_complexity)]
    tex_sub_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    get_error: unsafe extern "C" fn() -> c_uint,
    finish: unsafe extern "C" fn(),
}

struct GlContext {
    gl: Gl,
    display: *mut c_void,
    context: *mut c_void,
    library: libloading::Library,
}

impl GlContext {
    fn new() -> Result<Self, String> {
        // SAFETY: the system's EGL dispatch library; no preconditions.
        let library = unsafe { libloading::Library::new("libEGL.so.1") }
            .map_err(|e| format!("libEGL.so.1: {e}"))?;
        // SAFETY: eglGetProcAddress has this signature; every function
        // looked up below is cast to the signature its specification gives.
        let get_proc = unsafe {
            *library
                .get::<EglGetProcAddress>(b"eglGetProcAddress\0")
                .unwrap()
        };
        macro_rules! egl {
            ($name:literal as $ty:ty) => {{
                // SAFETY: see above.
                let address = unsafe { get_proc(concat!($name, "\0").as_ptr() as *const c_char) };
                if address.is_null() {
                    return Err(concat!($name, " not available").to_string());
                }
                // SAFETY: a non-null function address of that signature.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(address) }
            }};
        }
        let query_devices = egl!(
            "eglQueryDevicesEXT"
                as unsafe extern "C" fn(c_int, *mut *mut c_void, *mut c_int) -> c_uint
        );
        let get_platform_display = egl!(
            "eglGetPlatformDisplayEXT"
                as unsafe extern "C" fn(c_uint, *mut c_void, *const c_int) -> *mut c_void
        );
        let initialize = egl!(
            "eglInitialize" as unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint
        );
        let query_string =
            egl!("eglQueryString" as unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char);
        let bind_api = egl!("eglBindAPI" as unsafe extern "C" fn(c_uint) -> c_uint);
        let create_context = egl!(
            "eglCreateContext"
                as unsafe extern "C" fn(
                    *mut c_void,
                    *mut c_void,
                    *mut c_void,
                    *const c_int,
                ) -> *mut c_void
        );
        let make_current = egl!(
            "eglMakeCurrent"
                as unsafe extern "C" fn(
                    *mut c_void,
                    *mut c_void,
                    *mut c_void,
                    *mut c_void,
                ) -> c_uint
        );

        // The EGL device that is the NVIDIA GPU (the desktop's GPU on this
        // kind of machine is another one).
        let mut devices = [ptr::null_mut(); 16];
        let mut count = 0;
        // SAFETY: the array holds 16 devices, the size passed.
        if unsafe { query_devices(16, devices.as_mut_ptr(), &mut count) } == 0 {
            return Err("eglQueryDevicesEXT failed".into());
        }
        let mut display = ptr::null_mut();
        for device in &devices[..count as usize] {
            // SAFETY: a device EGL just listed; no attributes.
            let candidate =
                unsafe { get_platform_display(EGL_PLATFORM_DEVICE_EXT, *device, ptr::null()) };
            // SAFETY: a display handle or null, both accepted by eglInitialize.
            if candidate.is_null()
                || unsafe { initialize(candidate, ptr::null_mut(), ptr::null_mut()) } == 0
            {
                continue;
            }
            // SAFETY: an initialised display; the string is static.
            let vendor = unsafe { query_string(candidate, EGL_VENDOR) };
            // SAFETY: NUL-terminated when non-null.
            if !vendor.is_null() && unsafe { CStr::from_ptr(vendor) }.to_bytes() == b"NVIDIA" {
                display = candidate;
                break;
            }
        }
        if display.is_null() {
            return Err("no EGL device of the NVIDIA driver".into());
        }
        // A desktop OpenGL context without a config or a surface
        // (EGL_KHR_no_config_context, EGL_KHR_surfaceless_context).
        // SAFETY: an initialised display; null config and share context.
        let context = unsafe {
            if bind_api(EGL_OPENGL_API) == 0 {
                return Err("eglBindAPI(OpenGL) failed".into());
            }
            create_context(display, ptr::null_mut(), ptr::null_mut(), ptr::null())
        };
        if context.is_null() {
            return Err("eglCreateContext failed".into());
        }
        // SAFETY: the context just created, made current on this thread,
        // which is the one that encodes.
        if unsafe { make_current(display, ptr::null_mut(), ptr::null_mut(), context) } == 0 {
            return Err("eglMakeCurrent failed".into());
        }
        let gl = Gl {
            gen_textures: egl!("glGenTextures" as unsafe extern "C" fn(c_int, *mut c_uint)),
            delete_textures: egl!("glDeleteTextures" as unsafe extern "C" fn(c_int, *const c_uint)),
            bind_texture: egl!("glBindTexture" as unsafe extern "C" fn(c_uint, c_uint)),
            tex_parameteri: egl!("glTexParameteri" as unsafe extern "C" fn(c_uint, c_uint, c_int)),
            pixel_storei: egl!("glPixelStorei" as unsafe extern "C" fn(c_uint, c_int)),
            tex_image_2d: egl!(
                "glTexImage2D"
                    as unsafe extern "C" fn(
                        c_uint,
                        c_int,
                        c_int,
                        c_int,
                        c_int,
                        c_int,
                        c_uint,
                        c_uint,
                        *const c_void,
                    )
            ),
            tex_sub_image_2d: egl!(
                "glTexSubImage2D"
                    as unsafe extern "C" fn(
                        c_uint,
                        c_int,
                        c_int,
                        c_int,
                        c_int,
                        c_int,
                        c_uint,
                        c_uint,
                        *const c_void,
                    )
            ),
            get_error: egl!("glGetError" as unsafe extern "C" fn() -> c_uint),
            finish: egl!("glFinish" as unsafe extern "C" fn()),
        };
        Ok(Self {
            gl,
            display,
            context,
            library,
        })
    }

    /// An NV12 picture as NVENC takes it from OpenGL: one single-channel
    /// texture, the luma rows followed by the interleaved chroma rows.
    fn create_nv12_texture(&self, width: u32, height: u32) -> c_uint {
        let mut texture = 0;
        // SAFETY: the context is current; plain texture setup.
        unsafe {
            (self.gl.gen_textures)(1, &mut texture);
            (self.gl.bind_texture)(GL_TEXTURE_2D, texture);
            (self.gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
            (self.gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            (self.gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_R8,
                width as c_int,
                (height + height / 2) as c_int,
                0,
                GL_RED,
                GL_UNSIGNED_BYTE,
                ptr::null(),
            );
            assert_eq!((self.gl.get_error)(), 0, "creating the NV12 texture");
        }
        texture
    }

    fn upload(&self, texture: c_uint, width: u32, height: u32, pixels: &[u8]) {
        assert_eq!(pixels.len(), (width * (height + height / 2)) as usize);
        // SAFETY: the context is current; `pixels` holds the rows read.
        unsafe {
            (self.gl.bind_texture)(GL_TEXTURE_2D, texture);
            (self.gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
            (self.gl.tex_sub_image_2d)(
                GL_TEXTURE_2D,
                0,
                0,
                0,
                width as c_int,
                (height + height / 2) as c_int,
                GL_RED,
                GL_UNSIGNED_BYTE,
                pixels.as_ptr() as *const c_void,
            );
            (self.gl.finish)();
            assert_eq!((self.gl.get_error)(), 0, "uploading a frame");
        }
    }
}

impl Drop for GlContext {
    fn drop(&mut self) {
        type MakeCurrent =
            unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> c_uint;
        type DestroyContext = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;
        // SAFETY: the two EGL functions have these signatures; the context
        // is released from the thread and destroyed once.
        unsafe {
            let make_current = *self
                .library
                .get::<MakeCurrent>(b"eglMakeCurrent\0")
                .unwrap();
            let destroy = *self
                .library
                .get::<DestroyContext>(b"eglDestroyContext\0")
                .unwrap();
            make_current(
                self.display,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            );
            destroy(self.display, self.context);
        }
    }
}

/// What NVENC takes as `resourceToRegister` for an OpenGL texture
/// (`NV_ENC_INPUT_RESOURCE_OPENGL_TEX` in nvEncodeAPI.h).
#[repr(C)]
struct OpenGlTextureResource {
    texture: u32,
    target: u32,
}

/// Fails the test where the driver cannot open a session at all.
///
/// The Linux driver needs its `nvidia_uvm` kernel module for NVENC, whatever
/// the device type. Without it `cuInit` fails with error 999 and, worse,
/// `NvEncOpenEncodeSessionEx` on an OpenGL device never returns (driver
/// 615.71: it spins after failing to open `/dev/nvidia-uvm`). The driver
/// loads the module itself through `nvidia-modprobe` where that is
/// installed; elsewhere root has to (`modprobe nvidia_uvm`).
fn require_uvm() {
    assert!(
        std::path::Path::new("/dev/nvidia-uvm").exists(),
        "NVENC needs the nvidia_uvm kernel module, which is not loaded \
         (/dev/nvidia-uvm is missing): run `sudo modprobe nvidia_uvm` first"
    );
}

/// The device the session is opened on.
enum Device {
    Cuda(CudaContext),
    OpenGl(GlContext),
}

impl Device {
    fn open() -> Self {
        require_uvm();
        if std::env::var("LUNARIS_NVENC_TEST_API").as_deref() == Ok("opengl") {
            Device::OpenGl(GlContext::new().expect("an OpenGL context on the NVIDIA GPU"))
        } else {
            Device::Cuda(CudaContext::new().expect("a CUDA context"))
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Device::Cuda(_) => "CUDA, system-memory input buffer",
            Device::OpenGl(_) => "OpenGL, registered NV12 texture",
        }
    }

    fn session_request(&self) -> sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
        match self {
            Device::Cuda(cuda) => {
                nv::open_session_request(cuda.context, sys::NV_ENC_DEVICE_TYPE_CUDA)
            }
            // The device is the context that is current on the thread.
            Device::OpenGl(_) => {
                nv::open_session_request(ptr::null_mut(), sys::NV_ENC_DEVICE_TYPE_OPENGL)
            }
        }
    }
}

/// The picture the encoder reads.
enum Input {
    None,
    /// A buffer of the driver that is locked and written (CUDA).
    Buffer(sys::NV_ENC_INPUT_PTR),
    /// A texture registered with the session, mapped for each frame (OpenGL).
    Texture {
        texture: c_uint,
        registered: sys::NV_ENC_REGISTERED_PTR,
        /// Kept alive: the registration points to it.
        _resource: Box<OpenGlTextureResource>,
        staging: std::cell::RefCell<Vec<u8>>,
    },
}

// ---------------------------------------------------------------------------
// The driver
// ---------------------------------------------------------------------------

type GetMaxSupportedVersionFn = unsafe extern "C" fn(*mut u32) -> sys::NVENCSTATUS;
type CreateInstanceFn =
    unsafe extern "C" fn(*mut sys::NV_ENCODE_API_FUNCTION_LIST) -> sys::NVENCSTATUS;

struct Driver {
    functions: sys::NV_ENCODE_API_FUNCTION_LIST,
    version: nv::ApiVersion,
    _library: libloading::Library,
}

impl Driver {
    /// What `NvencApi::load` does on Windows, with the Linux library.
    fn load() -> Self {
        // SAFETY: the driver's NVENC library; no preconditions.
        let library = unsafe { libloading::Library::new("libnvidia-encode.so.1") }
            .expect("libnvidia-encode.so.1");
        // SAFETY: the two exports have these signatures in nvEncodeAPI.h.
        let (get_max_version, create_instance) = unsafe {
            (
                *library
                    .get::<GetMaxSupportedVersionFn>(b"NvEncodeAPIGetMaxSupportedVersion\0")
                    .unwrap(),
                *library
                    .get::<CreateInstanceFn>(b"NvEncodeAPICreateInstance\0")
                    .unwrap(),
            )
        };
        let mut packed = 0u32;
        // SAFETY: the driver writes one u32.
        let status = unsafe { get_max_version(&mut packed) };
        assert_eq!(
            status,
            sys::NV_ENC_SUCCESS,
            "NvEncodeAPIGetMaxSupportedVersion"
        );
        let version = nv::ApiVersion::from_packed(packed);
        version.check_driver().expect("driver new enough");

        let mut functions = sys::NV_ENCODE_API_FUNCTION_LIST {
            version: sys::NV_ENCODE_API_FUNCTION_LIST_VER,
            ..Default::default()
        };
        // SAFETY: a zeroed function list with its version set.
        let status = unsafe { create_instance(&mut functions) };
        assert_eq!(
            status,
            sys::NV_ENC_SUCCESS,
            "NvEncodeAPICreateInstance: {}",
            nv::status_name(status)
        );
        Self {
            functions,
            version,
            _library: library,
        }
    }
}

/// An open session with one input picture and one bitstream buffer.
/// The session's own `Drop` runs first, then the fields go in order: the
/// driver library, then the device.
struct Session {
    encoder: *mut c_void,
    input: Input,
    bitstream: sys::NV_ENC_OUTPUT_PTR,
    driver: Driver,
    device: Device,
}

impl Session {
    fn open() -> Self {
        let device = Device::open();
        let driver = Driver::load();
        let mut request = device.session_request();
        let mut encoder = ptr::null_mut();
        // SAFETY: the request has the header's layout; the device is a live
        // CUDA context, or the OpenGL context current on this thread.
        let status = unsafe {
            driver.functions.nvEncOpenEncodeSessionEx.unwrap()(&mut request, &mut encoder)
        };
        let session = Self {
            encoder,
            input: Input::None,
            bitstream: ptr::null_mut(),
            driver,
            device,
        };
        session.expect(status, "NvEncOpenEncodeSessionEx");
        session
    }

    /// Panics with the status name and the driver's own error text.
    fn expect(&self, status: sys::NVENCSTATUS, call: &str) {
        if status != sys::NV_ENC_SUCCESS {
            panic!(
                "{call} failed: {} ({})",
                nv::status_name(status),
                self.last_error()
            );
        }
    }

    fn last_error(&self) -> String {
        let Some(get_last_error) = self.driver.functions.nvEncGetLastErrorString else {
            return String::new();
        };
        if self.encoder.is_null() {
            return String::new();
        }
        // SAFETY: an open session; the driver returns a NUL-terminated
        // string it owns, or null.
        let text: *const c_char = unsafe { get_last_error(self.encoder) };
        if text.is_null() {
            String::new()
        } else {
            // SAFETY: non-null and NUL-terminated, see above.
            unsafe { CStr::from_ptr(text) }
                .to_string_lossy()
                .trim()
                .to_string()
        }
    }

    fn gpu_codecs(&self) -> Vec<sys::GUID> {
        let f = &self.driver.functions;
        let mut count = 0u32;
        // SAFETY: an open session; one u32 is written.
        let status = unsafe { f.nvEncGetEncodeGUIDCount.unwrap()(self.encoder, &mut count) };
        self.expect(status, "NvEncGetEncodeGUIDCount");
        let mut guids = vec![sys::GUID::default(); count as usize];
        let mut written = 0u32;
        // SAFETY: the buffer holds `count` GUIDs.
        let status = unsafe {
            f.nvEncGetEncodeGUIDs.unwrap()(self.encoder, guids.as_mut_ptr(), count, &mut written)
        };
        self.expect(status, "NvEncGetEncodeGUIDs");
        guids.truncate(written as usize);
        guids
    }

    fn gpu_caps(&self, codec: sys::GUID) -> nv::GpuCaps {
        nv::GpuCaps::from_query(|cap| {
            let mut param = nv::caps_request(cap);
            let mut value = 0;
            // SAFETY: an open session; both structs live across the call.
            let status = unsafe {
                self.driver.functions.nvEncGetEncodeCaps.unwrap()(
                    self.encoder,
                    codec,
                    &mut param,
                    &mut value,
                )
            };
            self.expect(status, "NvEncGetEncodeCaps");
            value
        })
    }

    /// Initialises the session the way `WindowsNvencEncoder::start_session`
    /// does and makes the two buffers.
    fn start(
        &mut self,
        stream: &nv::StreamParams,
    ) -> Result<
        (
            nv::GpuCaps,
            Box<sys::NV_ENC_INITIALIZE_PARAMS>,
            Box<sys::NV_ENC_CONFIG>,
        ),
        String,
    > {
        let gpu_codecs = self.gpu_codecs();
        let codec = nv::codec_guid(stream.codec);
        if !nv::gpu_has_codec(&gpu_codecs, stream.codec) {
            return Err(format!("this GPU has no {} encoder", stream.codec));
        }
        let caps = self.gpu_caps(codec);
        let mut session_params = Box::new(nv::session_params(stream, &gpu_codecs, &caps)?);

        let mut preset = Box::new(nv::preset_request());
        // SAFETY: an open session; the preset struct carries both versions.
        let status = unsafe {
            self.driver.functions.nvEncGetEncodePresetConfigEx.unwrap()(
                self.encoder,
                codec,
                nv::PRESET,
                nv::TUNING,
                &mut *preset,
            )
        };
        self.expect(status, "NvEncGetEncodePresetConfigEx");

        let mut encode_config = Box::new(nv::encode_config(
            &preset.presetCfg,
            &mut session_params,
            stream,
            &caps,
        ));
        session_params.encodeConfig = &mut *encode_config;
        // SAFETY: both structs live across the call.
        let status = unsafe {
            self.driver.functions.nvEncInitializeEncoder.unwrap()(
                self.encoder,
                &mut *session_params,
            )
        };
        session_params.encodeConfig = ptr::null_mut();
        self.expect(status, "NvEncInitializeEncoder");

        self.input = match &self.device {
            Device::Cuda(_) => {
                let mut input = sys::NV_ENC_CREATE_INPUT_BUFFER {
                    version: sys::NV_ENC_CREATE_INPUT_BUFFER_VER,
                    width: stream.width,
                    height: stream.height,
                    bufferFmt: nv::INPUT_FORMAT,
                    ..Default::default()
                };
                // SAFETY: an initialised session; the driver fills the struct.
                let status = unsafe {
                    self.driver.functions.nvEncCreateInputBuffer.unwrap()(self.encoder, &mut input)
                };
                self.expect(status, "NvEncCreateInputBuffer");
                Input::Buffer(input.inputBuffer)
            }
            Device::OpenGl(gl) => {
                let texture = gl.create_nv12_texture(stream.width, stream.height);
                let mut resource = Box::new(OpenGlTextureResource {
                    texture,
                    target: GL_TEXTURE_2D,
                });
                // The request of the Windows encoder with the OpenGL
                // resource type; a texture has no pitch of its own, so the
                // driver is told the row length.
                let mut registration = nv::register_request(
                    stream,
                    sys::NV_ENC_INPUT_RESOURCE_TYPE_OPENGL_TEX,
                    &mut *resource as *mut OpenGlTextureResource as *mut c_void,
                );
                registration.pitch = stream.width;
                // SAFETY: an initialised session; the texture exists in the
                // context the session was opened on.
                let status = unsafe {
                    self.driver.functions.nvEncRegisterResource.unwrap()(
                        self.encoder,
                        &mut registration,
                    )
                };
                self.expect(status, "NvEncRegisterResource");
                Input::Texture {
                    texture,
                    registered: registration.registeredResource,
                    _resource: resource,
                    staging: std::cell::RefCell::new(vec![
                        0;
                        (stream.width * (stream.height + stream.height / 2))
                            as usize
                    ]),
                }
            }
        };

        let mut bitstream = sys::NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: sys::NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };
        // SAFETY: an initialised session; the driver fills the struct.
        let status = unsafe {
            self.driver.functions.nvEncCreateBitstreamBuffer.unwrap()(self.encoder, &mut bitstream)
        };
        self.expect(status, "NvEncCreateBitstreamBuffer");
        self.bitstream = bitstream.bitstreamBuffer;

        Ok((caps, session_params, encode_config))
    }

    /// Puts one NV12 frame into the input picture.
    fn upload(&self, picture: &TestPicture, frame_index: u64) {
        match &self.input {
            Input::None => panic!("the session has no input"),
            Input::Buffer(buffer) => {
                let mut lock = sys::NV_ENC_LOCK_INPUT_BUFFER {
                    version: sys::NV_ENC_LOCK_INPUT_BUFFER_VER,
                    inputBuffer: *buffer,
                    ..Default::default()
                };
                // SAFETY: the session's input buffer, not locked.
                let status = unsafe {
                    self.driver.functions.nvEncLockInputBuffer.unwrap()(self.encoder, &mut lock)
                };
                self.expect(status, "NvEncLockInputBuffer");
                let pitch = lock.pitch as usize;
                let rows = picture.height + picture.height / 2;
                // SAFETY: a locked NV12 buffer is `pitch` bytes per row for
                // the luma rows followed by the interleaved chroma rows.
                let pixels = unsafe {
                    std::slice::from_raw_parts_mut(lock.bufferDataPtr as *mut u8, pitch * rows)
                };
                picture.draw(frame_index, pixels, pitch);
                // SAFETY: the buffer locked above.
                let status = unsafe {
                    self.driver.functions.nvEncUnlockInputBuffer.unwrap()(self.encoder, *buffer)
                };
                self.expect(status, "NvEncUnlockInputBuffer");
            }
            Input::Texture {
                texture, staging, ..
            } => {
                let Device::OpenGl(gl) = &self.device else {
                    unreachable!("a texture input belongs to an OpenGL session");
                };
                let mut pixels = staging.borrow_mut();
                picture.draw(frame_index, &mut pixels, picture.width);
                gl.upload(
                    *texture,
                    picture.width as u32,
                    picture.height as u32,
                    &pixels,
                );
            }
        }
    }

    /// Encodes the uploaded frame as `WindowsNvencEncoder::encode` does and
    /// returns its packet. Any status but success fails the test, including
    /// `NV_ENC_ERR_NEED_MORE_INPUT`: a frame in must be a packet out.
    fn encode(&self, stream: &nv::StreamParams, frame_index: u64, force_idr: bool) -> Packet {
        // A registered texture is mapped for the frame, as the Windows
        // encoder maps its D3D11 texture; a driver buffer is passed as it is.
        let (input, input_format, mapped) = match &self.input {
            Input::None => panic!("the session has no input"),
            Input::Buffer(buffer) => (*buffer, nv::INPUT_FORMAT, None),
            Input::Texture { registered, .. } => {
                let mut map = nv::map_request(*registered);
                // SAFETY: a resource registered with this session.
                let status = unsafe {
                    self.driver.functions.nvEncMapInputResource.unwrap()(self.encoder, &mut map)
                };
                self.expect(status, "NvEncMapInputResource");
                assert_eq!(map.mappedBufferFmt, nv::INPUT_FORMAT);
                (
                    map.mappedResource,
                    map.mappedBufferFmt,
                    Some(map.mappedResource),
                )
            }
        };
        let mut request = nv::picture_request(
            stream,
            frame_index,
            force_idr,
            input,
            input_format,
            self.bitstream,
        );
        // SAFETY: an initialised session; input and output are its buffers.
        let status = unsafe {
            self.driver.functions.nvEncEncodePicture.unwrap()(self.encoder, &mut request)
        };
        self.expect(status, "NvEncEncodePicture");

        let mut lock = nv::lock_bitstream_request(self.bitstream);
        // SAFETY: the buffer the picture was encoded into.
        let status =
            unsafe { self.driver.functions.nvEncLockBitstream.unwrap()(self.encoder, &mut lock) };
        self.expect(status, "NvEncLockBitstream");
        // SAFETY: the locked bitstream is `bitstreamSizeInBytes` bytes.
        let data = unsafe {
            std::slice::from_raw_parts(
                lock.bitstreamBufferPtr as *const u8,
                lock.bitstreamSizeInBytes as usize,
            )
        }
        .to_vec();
        let packet = Packet {
            data,
            picture_type: lock.pictureType,
            timestamp: lock.outputTimeStamp,
        };
        // SAFETY: the buffer locked above.
        let status = unsafe {
            self.driver.functions.nvEncUnlockBitstream.unwrap()(self.encoder, self.bitstream)
        };
        self.expect(status, "NvEncUnlockBitstream");
        // Unmapped after the bitstream was read, as on Windows.
        if let Some(mapped) = mapped {
            // SAFETY: the resource mapped above, unmapped once.
            let status = unsafe {
                self.driver.functions.nvEncUnmapInputResource.unwrap()(self.encoder, mapped)
            };
            self.expect(status, "NvEncUnmapInputResource");
        }
        packet
    }

    /// What `WindowsNvencEncoder::change_rate` does. `session_params` and
    /// `encode_config` are replaced when the driver accepts.
    fn change_rate(
        &self,
        stream: &nv::StreamParams,
        caps: &nv::GpuCaps,
        session_params: &mut Box<sys::NV_ENC_INITIALIZE_PARAMS>,
        encode_config: &mut Box<sys::NV_ENC_CONFIG>,
    ) {
        let mut new_config = encode_config.clone();
        let mut request = Box::new(nv::reconfigure_request(
            session_params,
            &mut new_config,
            stream,
            caps,
        ));
        // SAFETY: the request and the configuration it points to live
        // across the call.
        let status = unsafe {
            self.driver.functions.nvEncReconfigureEncoder.unwrap()(self.encoder, &mut *request)
        };
        self.expect(status, "NvEncReconfigureEncoder");
        **session_params = request.reInitEncodeParams;
        session_params.encodeConfig = ptr::null_mut();
        *encode_config = new_config;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let f = &self.driver.functions;
        if self.encoder.is_null() {
            return;
        }
        // SAFETY: buffers and registrations of this session, then the
        // session, each once; the texture after its registration.
        unsafe {
            if !self.bitstream.is_null() {
                f.nvEncDestroyBitstreamBuffer.unwrap()(self.encoder, self.bitstream);
            }
            match &self.input {
                Input::None => {}
                Input::Buffer(buffer) => {
                    f.nvEncDestroyInputBuffer.unwrap()(self.encoder, *buffer);
                }
                Input::Texture {
                    texture,
                    registered,
                    ..
                } => {
                    f.nvEncUnregisterResource.unwrap()(self.encoder, *registered);
                    if let Device::OpenGl(gl) = &self.device {
                        (gl.gl.delete_textures)(1, texture);
                    }
                }
            }
            f.nvEncDestroyEncoder.unwrap()(self.encoder);
        }
    }
}

struct Packet {
    data: Vec<u8>,
    picture_type: sys::NV_ENC_PIC_TYPE,
    timestamp: u64,
}

// ---------------------------------------------------------------------------
// The picture that is encoded
// ---------------------------------------------------------------------------

/// A moving picture that costs bits: tiles of random brightness that scroll
/// (motion the encoder can follow) under fine noise that is different in
/// every frame (which it cannot), so that the rate control has to work for
/// its target instead of coasting below it.
struct TestPicture {
    width: usize,
    height: usize,
    tiles: Vec<u8>,
    noise: Vec<u8>,
}

impl TestPicture {
    const TILE: usize = 16;
    const NOISE_AMPLITUDE: u8 = 24;

    fn new(width: usize, height: usize) -> Self {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        };
        let tiles = (0..256 * 256).map(|_| 48 + next() / 2).collect();
        let noise = (0..width * height + 65_536)
            .map(|_| next() % Self::NOISE_AMPLITUDE)
            .collect();
        Self {
            width,
            height,
            tiles,
            noise,
        }
    }

    fn draw(&self, frame_index: u64, pixels: &mut [u8], pitch: usize) {
        let shift = frame_index as usize * 3;
        let noise_offset = (frame_index as usize * 7_919) % 65_536;
        for y in 0..self.height {
            let tile_row = (y / Self::TILE) % 256;
            let noise_row = &self.noise[noise_offset + y * self.width..][..self.width];
            let row = &mut pixels[y * pitch..][..self.width];
            for (x, (pixel, noise)) in row.iter_mut().zip(noise_row).enumerate() {
                let tile = self.tiles[tile_row * 256 + ((x + shift) / Self::TILE) % 256];
                *pixel = tile + noise;
            }
        }
        // Chroma: a slow gradient, so that the colour planes are not empty.
        for y in 0..self.height / 2 {
            let row = &mut pixels[(self.height + y) * pitch..][..self.width];
            for (x, pair) in row.chunks_exact_mut(2).enumerate() {
                pair[0] = (96 + (x + shift / 2) % 64) as u8;
                pair[1] = (96 + (y + shift / 2) % 64) as u8;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Reading the bitstream
// ---------------------------------------------------------------------------

/// The NAL unit types of an Annex-B packet, in order.
fn nal_types(data: &[u8], codec: VideoCodec) -> Vec<u8> {
    let mut types = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let header = data[i + 3];
            types.push(match codec {
                VideoCodec::H264 => header & 0x1f,
                _ => (header >> 1) & 0x3f,
            });
            i += 3;
        } else {
            i += 1;
        }
    }
    types
}

/// Whether a packet starts with the parameter sets a decoder needs to begin
/// with it, followed by an IDR slice.
fn has_parameter_sets_and_idr(data: &[u8], codec: VideoCodec) -> bool {
    let types = nal_types(data, codec);
    let has = |wanted: u8| types.contains(&wanted);
    match codec {
        // SPS 7, PPS 8, IDR slice 5.
        VideoCodec::H264 => has(7) && has(8) && has(5),
        // VPS 32, SPS 33, PPS 34, IDR slice 19 or 20.
        VideoCodec::H265 => has(32) && has(33) && has(34) && (has(19) || has(20)),
        VideoCodec::AV1 => true,
    }
}

fn has_idr_slice(data: &[u8], codec: VideoCodec) -> bool {
    let types = nal_types(data, codec);
    match codec {
        VideoCodec::H264 => types.contains(&5),
        VideoCodec::H265 => types.iter().any(|t| (16..=21).contains(t)),
        VideoCodec::AV1 => false,
    }
}

// ---------------------------------------------------------------------------
// One phase of a run: frames at one bitrate and frame rate
// ---------------------------------------------------------------------------

struct PhaseResult {
    /// What the frames amount to at the phase's frame rate, in kbit/s.
    measured_kbps: f64,
    /// The largest packet that is not a keyframe, in bits.
    largest_inter_bits: usize,
    /// The largest keyframe, in bits (0 without one).
    largest_key_bits: usize,
}

const FRAMES_PER_PHASE: u64 = 120;

/// Encodes [`FRAMES_PER_PHASE`] frames and checks what must hold for every
/// one of them. `forced_idr` is the frame (counted in this phase) that asks
/// for a keyframe; `first_of_stream` makes frame 0 one as well.
#[allow(clippy::too_many_arguments)]
fn run_phase(
    session: &Session,
    picture: &TestPicture,
    stream: &nv::StreamParams,
    first_frame: u64,
    first_of_stream: bool,
    forced_idr: Option<u64>,
    settle_frames: u64,
    out: &mut Vec<u8>,
) -> PhaseResult {
    let mut bits_after_settling = 0usize;
    let mut largest_inter_bits = 0;
    let mut largest_key_bits = 0;
    for n in 0..FRAMES_PER_PHASE {
        let frame_index = first_frame + n;
        let force = forced_idr == Some(n);
        session.upload(picture, frame_index);
        let packet = session.encode(stream, frame_index, force);

        assert!(!packet.data.is_empty(), "frame {frame_index}: empty packet");
        assert_eq!(
            packet.timestamp, frame_index,
            "frame {frame_index}: the packet of another frame came out"
        );
        let expect_idr = force || (first_of_stream && n == 0);
        if expect_idr {
            assert_eq!(
                packet.picture_type,
                sys::NV_ENC_PIC_TYPE_IDR,
                "frame {frame_index}: a keyframe was asked for"
            );
            assert!(
                has_parameter_sets_and_idr(&packet.data, stream.codec),
                "frame {frame_index}: keyframe without parameter sets: NAL types {:?}",
                nal_types(&packet.data, stream.codec)
            );
            largest_key_bits = largest_key_bits.max(packet.data.len() * 8);
        } else {
            assert_eq!(
                packet.picture_type,
                sys::NV_ENC_PIC_TYPE_P,
                "frame {frame_index}: only P-frames are expected between keyframes"
            );
            assert!(
                !has_idr_slice(&packet.data, stream.codec),
                "frame {frame_index}: an IDR slice nobody asked for"
            );
            largest_inter_bits = largest_inter_bits.max(packet.data.len() * 8);
        }
        if n >= settle_frames {
            bits_after_settling += packet.data.len() * 8;
        }
        out.extend_from_slice(&packet.data);
    }
    let measured_frames = (FRAMES_PER_PHASE - settle_frames) as f64;
    PhaseResult {
        measured_kbps: bits_after_settling as f64 / measured_frames * stream.fps as f64 / 1000.0,
        largest_inter_bits,
        largest_key_bits,
    }
}

fn report_phase(label: &str, stream: &nv::StreamParams, vbv_bits: u32, result: &PhaseResult) {
    println!(
        "  {label}: target {} kbit/s at {} fps -> measured {:.0} kbit/s ({:+.1} %); VBV {} bits; \
         largest P-frame {} bits ({:.2} x VBV); largest keyframe {} bits ({:.2} x VBV)",
        stream.bitrate_kbps,
        stream.fps,
        result.measured_kbps,
        (result.measured_kbps / stream.bitrate_kbps as f64 - 1.0) * 100.0,
        vbv_bits,
        result.largest_inter_bits,
        result.largest_inter_bits as f64 / vbv_bits as f64,
        result.largest_key_bits,
        result.largest_key_bits as f64 / vbv_bits as f64,
    );
}

/// The rate control took: the measured rate is near the target, and no
/// frame, keyframes included, is above the one frame's worth of bits the
/// VBV allows.
///
/// The bounds come from an RTX 2060 (driver 615.71): CBR without filler data
/// came out 4 to 14 % under the target on this picture, and the largest
/// frame of every phase was between 0.88 and 1.01 times the VBV size.
fn assert_rate(label: &str, stream: &nv::StreamParams, vbv_bits: u32, result: &PhaseResult) {
    let ratio = result.measured_kbps / stream.bitrate_kbps as f64;
    assert!(
        (0.80..=1.02).contains(&ratio),
        "{label}: measured {:.0} kbit/s for a target of {}",
        result.measured_kbps,
        stream.bitrate_kbps
    );
    let largest = result.largest_inter_bits.max(result.largest_key_bits);
    assert!(
        largest as f64 <= 1.05 * vbv_bits as f64,
        "{label}: a frame of {largest} bits with a VBV of {vbv_bits}"
    );
}

// ---------------------------------------------------------------------------
// A whole run
// ---------------------------------------------------------------------------

fn output_path(name: &str) -> PathBuf {
    let dir = std::env::var_os("LUNARIS_NVENC_TEST_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// The stream properties ffprobe reports after decoding every frame with
/// the software decoder.
fn ffprobe(path: &std::path::Path) -> std::collections::HashMap<String, String> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-count_frames"])
        .args([
            "-show_entries",
            "stream=codec_name,profile,width,height,pix_fmt,has_b_frames,nb_read_frames,\
             color_range,color_space,color_transfer,color_primaries",
        ])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(path)
        .output()
        .expect("ffprobe on PATH");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && errors.trim().is_empty(),
        "ffprobe: {errors}"
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// Decodes the whole file with the software decoder; any decoder complaint
/// fails the test.
fn decode_with_ffmpeg(path: &std::path::Path, decoder: &str) {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-xerror", "-c:v", decoder, "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg on PATH");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && errors.trim().is_empty(),
        "ffmpeg could not decode {}: {errors}",
        path.display()
    );
}

struct Expected {
    codec_name: &'static str,
    decoder: &'static str,
    extension: &'static str,
    color_range: &'static str,
    color: &'static str,
}

fn run(codec: VideoCodec, width: u32, height: u32, fps: u32, colorspace: StreamColorspace) {
    let expected = Expected {
        codec_name: match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::H265 => "hevc",
            VideoCodec::AV1 => "av1",
        },
        decoder: match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::H265 => "hevc",
            VideoCodec::AV1 => "libdav1d",
        },
        extension: match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::H265 => "h265",
            VideoCodec::AV1 => "obu",
        },
        color_range: if colorspace.full_range { "pc" } else { "tv" },
        color: match colorspace.colorspace {
            Colorspace::Rec601 => "smpte170m",
            _ => "bt709",
        },
    };
    let mut stream = nv::StreamParams {
        codec,
        width,
        height,
        fps,
        bitrate_kbps: 8_000,
        colorspace,
        yuv444: false,
        rgb_input: false,
    };

    let mut session = Session::open();
    println!(
        "{codec} {width}x{height} @{fps} ({}): driver NVENC API {}.{}, session opened with {}.{}",
        session.device.name(),
        session.driver.version.major,
        session.driver.version.minor,
        nv::ApiVersion::BINDINGS.major,
        nv::ApiVersion::BINDINGS.minor
    );
    let (caps, mut session_params, mut encode_config) =
        session.start(&stream).expect("the GPU has the codec");
    println!("  {caps:?}");
    assert!(
        caps.custom_vbv,
        "the VBV checks below need a GPU that takes a VBV size"
    );

    let picture = TestPicture::new(width as usize, height as usize);
    let mut bitstream = Vec::new();
    // Skipped when the rate is measured: the first frames after a keyframe
    // or a rate change, while the rate control finds its level.
    let settle = fps as u64 / 2;

    // Phase 1: the configuration as created, with a keyframe asked for in
    // the middle.
    let vbv = encode_config.rcParams.vbvBufferSize;
    assert_eq!(
        vbv,
        nv::rate_numbers(stream.bitrate_kbps, stream.fps).vbv_buffer_size
    );
    let first = run_phase(
        &session,
        &picture,
        &stream,
        0,
        true,
        Some(60),
        settle,
        &mut bitstream,
    );
    report_phase("as created", &stream, vbv, &first);
    assert_rate("as created", &stream, vbv, &first);

    // Phase 2: another bitrate, as set_bitrate does. No keyframe.
    stream.bitrate_kbps = 3_000;
    session.change_rate(&stream, &caps, &mut session_params, &mut encode_config);
    let vbv = encode_config.rcParams.vbvBufferSize;
    let second = run_phase(
        &session,
        &picture,
        &stream,
        FRAMES_PER_PHASE,
        false,
        None,
        settle,
        &mut bitstream,
    );
    report_phase("after set_bitrate", &stream, vbv, &second);
    assert_rate("after set_bitrate", &stream, vbv, &second);

    // Phase 3: another frame rate, as set_fps does. No keyframe; the same
    // bitrate is now spread over half (or twice) as many frames.
    stream.fps = if fps >= 60 { fps / 2 } else { fps * 2 };
    session.change_rate(&stream, &caps, &mut session_params, &mut encode_config);
    let vbv = encode_config.rcParams.vbvBufferSize;
    let third = run_phase(
        &session,
        &picture,
        &stream,
        2 * FRAMES_PER_PHASE,
        false,
        None,
        settle,
        &mut bitstream,
    );
    report_phase("after set_fps", &stream, vbv, &third);
    assert_rate("after set_fps", &stream, vbv, &third);
    drop(session);

    // The stream as a decoder sees it.
    let path = output_path(&format!(
        "nvenc_hw_{}_{width}x{height}_{fps}.{}",
        expected.codec_name, expected.extension
    ));
    std::fs::write(&path, &bitstream).unwrap();
    decode_with_ffmpeg(&path, expected.decoder);
    let probed = ffprobe(&path);
    println!(
        "  {} ({} bytes): {probed:?}",
        path.display(),
        bitstream.len()
    );
    let field = |key: &str| probed.get(key).map(String::as_str).unwrap_or("<missing>");
    assert_eq!(field("codec_name"), expected.codec_name);
    assert_eq!(field("width"), width.to_string());
    assert_eq!(field("height"), height.to_string());
    assert_eq!(field("nb_read_frames"), (3 * FRAMES_PER_PHASE).to_string());
    assert_eq!(field("has_b_frames"), "0");
    assert_eq!(
        field("pix_fmt"),
        if colorspace.full_range {
            "yuvj420p"
        } else {
            "yuv420p"
        }
    );
    assert_eq!(field("color_range"), expected.color_range);
    assert_eq!(field("color_space"), expected.color);
    assert_eq!(field("color_transfer"), expected.color);
    assert_eq!(field("color_primaries"), expected.color);
}

const REC709_LIMITED: StreamColorspace = StreamColorspace {
    colorspace: Colorspace::Rec709,
    full_range: false,
    bit_depth: 8,
};

const REC601_FULL: StreamColorspace = StreamColorspace {
    colorspace: Colorspace::Rec601,
    full_range: true,
    bit_depth: 8,
};

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_hw_h264_1080p60() {
    run(VideoCodec::H264, 1920, 1080, 60, REC709_LIMITED);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_hw_h264_720p30() {
    run(VideoCodec::H264, 1280, 720, 30, REC601_FULL);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_hw_hevc_1080p60() {
    run(VideoCodec::H265, 1920, 1080, 60, REC709_LIMITED);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_hw_hevc_720p30() {
    run(VideoCodec::H265, 1280, 720, 30, REC601_FULL);
}

/// A GPU without an AV1 encoder (anything before the RTX 40 series) is told
/// apart before the session is initialised; a GPU with one runs the same
/// checks as the other codecs.
#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_hw_av1_offered_or_refused_cleanly() {
    let stream = nv::StreamParams {
        codec: VideoCodec::AV1,
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_kbps: 8_000,
        colorspace: REC709_LIMITED,
        yuv444: false,
        rgb_input: false,
    };
    let mut session = Session::open();
    let offered = nv::gpu_has_codec(&session.gpu_codecs(), VideoCodec::AV1);
    println!("AV1 offered by this GPU: {offered}");
    if offered {
        drop(session);
        run(VideoCodec::AV1, 1920, 1080, 60, REC709_LIMITED);
        return;
    }
    // The check `start_session` makes first, and the one inside
    // `session_params` behind it.
    let error = session.start(&stream).err().expect("AV1 must be refused");
    assert_eq!(error, "this GPU has no AV1 encoder");
    let h264_caps = session.gpu_caps(sys::NV_ENC_CODEC_H264_GUID);
    let error = nv::session_params(&stream, &session.gpu_codecs(), &h264_caps).unwrap_err();
    assert_eq!(error, "this GPU has no AV1 encoder");
    // Nothing was initialised and the session closes without complaint.
    assert!(matches!(session.input, Input::None) && session.bitstream.is_null());
}

/// The first two driver calls of the Windows encoder, which need no device:
/// the driver is new enough for the bindings and fills a function list of
/// the bindings' version.
#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_hw_driver_accepts_the_bindings() {
    let driver = Driver::load();
    println!(
        "driver NVENC API {}.{}; bindings {}.{}",
        driver.version.major,
        driver.version.minor,
        nv::ApiVersion::BINDINGS.major,
        nv::ApiVersion::BINDINGS.minor
    );
    let f = &driver.functions;
    // Every function the Windows encoder calls is in the table.
    assert!(f.nvEncOpenEncodeSessionEx.is_some());
    assert!(f.nvEncGetEncodeGUIDCount.is_some() && f.nvEncGetEncodeGUIDs.is_some());
    assert!(f.nvEncGetInputFormatCount.is_some() && f.nvEncGetInputFormats.is_some());
    assert!(f.nvEncGetEncodeCaps.is_some() && f.nvEncGetEncodePresetConfigEx.is_some());
    assert!(f.nvEncInitializeEncoder.is_some() && f.nvEncReconfigureEncoder.is_some());
    assert!(f.nvEncRegisterResource.is_some() && f.nvEncUnregisterResource.is_some());
    assert!(f.nvEncMapInputResource.is_some() && f.nvEncUnmapInputResource.is_some());
    assert!(f.nvEncCreateBitstreamBuffer.is_some() && f.nvEncDestroyBitstreamBuffer.is_some());
    assert!(f.nvEncEncodePicture.is_some() && f.nvEncGetSequenceParams.is_some());
    assert!(f.nvEncLockBitstream.is_some() && f.nvEncUnlockBitstream.is_some());
    assert!(f.nvEncDestroyEncoder.is_some());
}

/// The driver's answers for the capabilities the configuration reads, for
/// the record.
#[test]
#[ignore = "needs an NVIDIA GPU"]
fn nvenc_hw_capabilities() {
    let session = Session::open();
    let codecs = session.gpu_codecs();
    for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1] {
        if nv::gpu_has_codec(&codecs, codec) {
            println!("{codec}: {:?}", session.gpu_caps(nv::codec_guid(codec)));
        } else {
            println!("{codec}: not offered");
        }
    }
    assert!(nv::gpu_has_codec(&codecs, VideoCodec::H264));
}
