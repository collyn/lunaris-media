//! Bindings for the part of the Intel VPL (Media SDK) API that the native QSV
//! encoder uses.
//!
//! Written by hand from the VPL 2.14 headers (`vpl/mfxdefs.h`,
//! `mfxcommon.h`, `mfxstructures.h`, `mfxvideo.h`, `mfxsession.h`,
//! `mfxdispatcher.h`). Only what `encode/windows_qsv.rs` and
//! `encode/qsv_config.rs` touch is declared; the members of a union that the
//! encoder does not use are left out and the first member stands for it.
//!
//! The headers pack most structs to 4 bytes (`MFX_PACK_BEGIN_USUAL_STRUCT`)
//! and the ones holding pointers to 8 (`MFX_PACK_BEGIN_STRUCT_W_PTR`). None
//! of the structs below has a member that the packing would move: with
//! `repr(C)` every field falls on the offset the header gives it. That is not
//! taken on trust: the assertions at the end of the file hold the size, the
//! alignment and every field offset, and the numbers in them were printed by
//! a C program built against the headers (`sizeof`/`offsetof`), then checked
//! again as `_Static_assert`s compiled by clang for `x86_64-pc-windows-msvc`,
//! `x86_64-pc-windows-gnu` and `x86_64-unknown-linux-gnu`. The three layouts
//! are the same, which is why this module can be compiled, and its assertions
//! evaluated, by the tests on any 64-bit host.

#![allow(dead_code)]

use std::ffi::c_void;

// ---------------------------------------------------------------------------
// Scalar types
// ---------------------------------------------------------------------------

/// `mfxStatus`: an enum in C, 4 bytes.
pub type MfxStatus = i32;
/// `mfxIMPL`.
pub type MfxImpl = i32;
/// `mfxSession`: `struct _mfxSession *`.
pub type MfxSession = *mut c_void;
/// `mfxLoader`: `struct _mfxLoader *`.
pub type MfxLoader = *mut c_void;
/// `mfxConfig`: `struct _mfxConfig *`.
pub type MfxConfig = *mut c_void;
/// `mfxHDL`: `void *`.
pub type MfxHdl = *mut c_void;
/// `mfxMemId`: `mfxHDL`.
pub type MfxMemId = *mut c_void;
/// `mfxSyncPoint`: `struct _mfxSyncPoint *`. An opaque, pointer-sized handle
/// that `EncodeFrameAsync` writes and `SyncOperation` takes back.
pub type MfxSyncPoint = *mut c_void;

// ---------------------------------------------------------------------------
// Constants (values printed from the headers by the same C program)
// ---------------------------------------------------------------------------

pub const MFX_ERR_NONE: MfxStatus = 0;
pub const MFX_ERR_UNSUPPORTED: MfxStatus = -3;
pub const MFX_ERR_NOT_ENOUGH_BUFFER: MfxStatus = -5;
pub const MFX_ERR_NOT_FOUND: MfxStatus = -9;
pub const MFX_ERR_MORE_DATA: MfxStatus = -10;
pub const MFX_ERR_MORE_SURFACE: MfxStatus = -11;
pub const MFX_ERR_INCOMPATIBLE_VIDEO_PARAM: MfxStatus = -14;
pub const MFX_ERR_INVALID_VIDEO_PARAM: MfxStatus = -15;
pub const MFX_WRN_IN_EXECUTION: MfxStatus = 1;
pub const MFX_WRN_DEVICE_BUSY: MfxStatus = 2;
pub const MFX_WRN_VIDEO_PARAM_CHANGED: MfxStatus = 3;
pub const MFX_WRN_PARTIAL_ACCELERATION: MfxStatus = 4;
pub const MFX_WRN_INCOMPATIBLE_VIDEO_PARAM: MfxStatus = 5;

/// `mfxIMPL` values for the legacy `MFXInit` entry point.
pub const MFX_IMPL_HARDWARE_ANY: MfxImpl = 0x0004;
pub const MFX_IMPL_VIA_D3D11: MfxImpl = 0x0300;

/// `mfxVideoParam::IOPattern`: input frames are GPU surfaces.
pub const MFX_IOPATTERN_IN_VIDEO_MEMORY: u16 = 0x01;

/// `mfxInfoMFX::CodecId`: four-character codes (`MFX_MAKEFOURCC`).
pub const MFX_CODEC_AVC: u32 = fourcc(b"AVC ");
pub const MFX_CODEC_HEVC: u32 = fourcc(b"HEVC");
pub const MFX_CODEC_AV1: u32 = fourcc(b"AV1 ");

pub const MFX_PROFILE_AVC_HIGH: u16 = 100;
pub const MFX_PROFILE_HEVC_MAIN: u16 = 1;
pub const MFX_PROFILE_AV1_MAIN: u16 = 1;

pub const MFX_RATECONTROL_CBR: u16 = 1;
pub const MFX_RATECONTROL_VBR: u16 = 2;
pub const MFX_RATECONTROL_VCM: u16 = 10;

/// Tri-state of the coding options: 0 leaves the choice to the library.
pub const MFX_CODINGOPTION_UNKNOWN: u16 = 0;
pub const MFX_CODINGOPTION_ON: u16 = 0x10;
pub const MFX_CODINGOPTION_OFF: u16 = 0x20;

/// `mfxInfoMFX::TargetUsage`: 1 is the best quality, 7 the best speed.
pub const MFX_TARGETUSAGE_BALANCED: u16 = 4;

pub const MFX_GOP_CLOSED: u16 = 1;

pub const MFX_FRAMETYPE_I: u16 = 0x0001;
pub const MFX_FRAMETYPE_REF: u16 = 0x0040;
pub const MFX_FRAMETYPE_IDR: u16 = 0x0080;
/// The IDR flag of the second field of an interlaced frame.
pub const MFX_FRAMETYPE_X_IDR: u16 = 0x8000;

/// `mfxHandleType`.
pub const MFX_HANDLE_D3D11_DEVICE: i32 = 3;

pub const MFX_FOURCC_NV12: u32 = fourcc(b"NV12");
pub const MFX_CHROMAFORMAT_YUV420: u16 = 1;
pub const MFX_PICSTRUCT_PROGRESSIVE: u16 = 1;

/// `mfxExtBuffer::BufferId` values.
pub const MFX_EXTBUFF_CODING_OPTION: u32 = fourcc(b"CDOP");
pub const MFX_EXTBUFF_CODING_OPTION2: u32 = fourcc(b"CDO2");
pub const MFX_EXTBUFF_CODING_OPTION3: u32 = fourcc(b"CDO3");
pub const MFX_EXTBUFF_VIDEO_SIGNAL_INFO: u32 = fourcc(b"VSIN");
pub const MFX_EXTBUFF_AV1_BITSTREAM_PARAM: u32 = fourcc(b"A1BS");

/// `mfxVariantType`.
pub const MFX_VARIANT_TYPE_U16: i32 = 3;
pub const MFX_VARIANT_TYPE_U32: i32 = 5;
pub const MFX_VARIANT_TYPE_PTR: i32 = 11;

/// `mfxImplType`.
pub const MFX_IMPL_TYPE_HARDWARE: u32 = 2;
/// `mfxAccelerationMode`.
pub const MFX_ACCEL_MODE_VIA_D3D11: u32 = 0x0300;

/// `MFX_MAKEFOURCC`: the first character is the lowest byte.
const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

const _: () = {
    // The numbers the C program printed for the four-character codes.
    assert!(MFX_CODEC_AVC == 541_283_905);
    assert!(MFX_CODEC_HEVC == 1_129_727_304);
    assert!(MFX_CODEC_AV1 == 540_104_257);
    assert!(MFX_FOURCC_NV12 == 842_094_158);
    assert!(MFX_EXTBUFF_CODING_OPTION == 1_347_372_099);
    assert!(MFX_EXTBUFF_CODING_OPTION2 == 844_055_619);
    assert!(MFX_EXTBUFF_CODING_OPTION3 == 860_832_835);
    assert!(MFX_EXTBUFF_VIDEO_SIGNAL_INFO == 1_313_428_310);
    assert!(MFX_EXTBUFF_AV1_BITSTREAM_PARAM == 1_396_846_913);
};

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

/// Gives a struct of plain integers, raw pointers and optional function
/// pointers its all-zero value, which is how the API wants every struct to
/// start (reserved fields must be zero).
macro_rules! zeroable {
    ($($name:ident),+ $(,)?) => {$(
        impl $name {
            pub fn zeroed() -> Self {
                // SAFETY: every field is an integer, a raw pointer, an
                // `Option` of a function pointer or a struct/union of those;
                // all bits zero is a valid value of each.
                unsafe { std::mem::zeroed() }
            }
        }
    )+};
}

/// `mfxVersion` (the struct member of the union; the `mfxU32 Version` that
/// overlays both gives the union its alignment of 4).
#[repr(C, align(4))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MfxVersion {
    pub minor: u16,
    pub major: u16,
}

/// `mfxExtBuffer`: the header every extension buffer starts with.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MfxExtBuffer {
    pub buffer_id: u32,
    pub buffer_sz: u32,
}

/// `mfxFrameId`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxFrameId {
    pub temporal_id: u16,
    pub priority_id: u16,
    pub dependency_id: u16,
    pub quality_id: u16,
}

/// `mfxFrameInfo`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxFrameInfo {
    pub reserved: [u32; 4],
    pub channel_id: u16,
    pub bit_depth_luma: u16,
    pub bit_depth_chroma: u16,
    pub shift: u16,
    pub frame_id: MfxFrameId,
    pub four_cc: u32,
    // First member of a union with `{ mfxU64 BufferSize; mfxU32 reserved5; }`
    // (12 bytes either way).
    pub width: u16,
    pub height: u16,
    pub crop_x: u16,
    pub crop_y: u16,
    pub crop_w: u16,
    pub crop_h: u16,
    pub frame_rate_ext_n: u32,
    pub frame_rate_ext_d: u32,
    pub reserved3: u16,
    pub aspect_ratio_w: u16,
    pub aspect_ratio_h: u16,
    pub pic_struct: u16,
    pub chroma_format: u16,
    pub reserved2: u16,
}

/// `mfxFrameData`. The plane pointers are unions of differently typed
/// pointers in the header; for a surface in video memory they stay null and
/// `mem_id` names the frame.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxFrameData {
    pub ext_param: *mut *mut MfxExtBuffer,
    pub num_ext_param: u16,
    pub reserved: [u16; 9],
    pub mem_type: u16,
    pub pitch_high: u16,
    pub time_stamp: u64,
    pub frame_order: u32,
    /// Counted up by the library while it holds the surface.
    pub locked: u16,
    pub pitch: u16,
    pub y: *mut u8,
    pub uv: *mut u8,
    pub v: *mut u8,
    pub a: *mut u8,
    pub mem_id: MfxMemId,
    pub corrupted: u16,
    pub data_flag: u16,
}

/// `mfxFrameSurface1`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxFrameSurface1 {
    /// `struct mfxFrameSurfaceInterface *`, in a union with `mfxU32[2]`.
    pub frame_interface: *mut c_void,
    /// `mfxStructVersion`.
    pub version: u16,
    pub reserved1: [u16; 3],
    pub info: MfxFrameInfo,
    pub data: MfxFrameData,
}

/// `mfxInfoMFX`, with the encoder's member of the union at its end.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxInfoMfx {
    pub reserved: [u32; 7],
    pub low_power: u16,
    pub brc_param_multiplier: u16,
    pub frame_info: MfxFrameInfo,
    pub codec_id: u32,
    pub codec_profile: u16,
    pub codec_level: u16,
    pub num_thread: u16,
    pub target_usage: u16,
    pub gop_pic_size: u16,
    pub gop_ref_dist: u16,
    pub gop_opt_flag: u16,
    pub idr_interval: u16,
    pub rate_control_method: u16,
    pub initial_delay_in_kb: u16,
    pub buffer_size_in_kb: u16,
    pub target_kbps: u16,
    pub max_kbps: u16,
    pub num_slice: u16,
    pub num_ref_frame: u16,
    pub encoded_order: u16,
}

/// `mfxVideoParam`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxVideoParam {
    pub alloc_id: u32,
    pub reserved: [u32; 2],
    pub reserved3: u16,
    pub async_depth: u16,
    pub mfx: MfxInfoMfx,
    /// `mfx` is in a union with `mfxInfoVPP`, which is 32 bytes longer.
    pub vpp_tail: [u32; 8],
    pub protected: u16,
    pub io_pattern: u16,
    pub ext_param: *mut *mut MfxExtBuffer,
    pub num_ext_param: u16,
    pub reserved2: u16,
}

/// `mfxBitstream`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxBitstream {
    // These four are a struct in a union with `mfxU32 reserved[6]`.
    pub encrypted_data: *mut c_void,
    pub ext_param: *mut *mut MfxExtBuffer,
    pub num_ext_param: u16,
    pub codec_id: u32,
    pub decode_time_stamp: i64,
    pub time_stamp: u64,
    pub data: *mut u8,
    pub data_offset: u32,
    pub data_length: u32,
    pub max_length: u32,
    pub pic_struct: u16,
    pub frame_type: u16,
    pub data_flag: u16,
    pub reserved2: u16,
}

/// `mfxEncodeCtrl`: what to do with one frame.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxEncodeCtrl {
    pub header: MfxExtBuffer,
    pub reserved: [u32; 4],
    pub reserved1: u16,
    pub mfx_nal_unit_type: u16,
    pub skip_frame: u16,
    pub qp: u16,
    pub frame_type: u16,
    pub num_ext_param: u16,
    pub num_payload: u16,
    pub reserved2: u16,
    pub ext_param: *mut *mut MfxExtBuffer,
    /// `mfxPayload **`.
    pub payload: *mut *mut c_void,
}

/// `mfxFrameAllocRequest`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxFrameAllocRequest {
    pub alloc_id: u32,
    pub reserved3: [u32; 3],
    pub info: MfxFrameInfo,
    pub type_: u16,
    pub num_frame_min: u16,
    pub num_frame_suggested: u16,
    pub reserved2: u16,
}

/// `mfxFrameAllocResponse`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxFrameAllocResponse {
    pub alloc_id: u32,
    pub reserved: [u32; 3],
    pub mids: *mut MfxMemId,
    pub num_frame_actual: u16,
    pub reserved2: u16,
}

pub type MfxAllocFn = unsafe extern "C" fn(
    pthis: MfxHdl,
    request: *mut MfxFrameAllocRequest,
    response: *mut MfxFrameAllocResponse,
) -> MfxStatus;
pub type MfxLockFn =
    unsafe extern "C" fn(pthis: MfxHdl, mid: MfxMemId, data: *mut MfxFrameData) -> MfxStatus;
pub type MfxGetHdlFn =
    unsafe extern "C" fn(pthis: MfxHdl, mid: MfxMemId, handle: *mut MfxHdl) -> MfxStatus;
pub type MfxFreeFn =
    unsafe extern "C" fn(pthis: MfxHdl, response: *mut MfxFrameAllocResponse) -> MfxStatus;

/// `mfxFrameAllocator`: the callbacks through which the library asks the
/// application about frames in video memory.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxFrameAllocator {
    pub reserved: [u32; 4],
    pub pthis: MfxHdl,
    pub alloc: Option<MfxAllocFn>,
    pub lock: Option<MfxLockFn>,
    pub unlock: Option<MfxLockFn>,
    pub get_hdl: Option<MfxGetHdlFn>,
    pub free: Option<MfxFreeFn>,
}

/// `mfxHDLPair`: for Direct3D 11, the texture and the index of the
/// subresource in it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxHdlPair {
    pub first: MfxHdl,
    pub second: MfxHdl,
}

/// `mfxVariant::Data`, with the members the session filters use.
#[repr(C)]
#[derive(Clone, Copy)]
pub union MfxVariantData {
    pub u16_: u16,
    pub u32_: u32,
    pub u64_: u64,
    pub ptr: MfxHdl,
}

/// `mfxVariant`: a typed value of a session filter. Passed by value to
/// `MFXSetConfigFilterProperty`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxVariant {
    /// `mfxStructVersion`.
    pub version: u16,
    /// `mfxVariantType`, an enum.
    pub type_: i32,
    pub data: MfxVariantData,
}

/// `mfxExtCodingOption`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxExtCodingOption {
    pub header: MfxExtBuffer,
    pub reserved1: u16,
    pub rate_distortion_opt: u16,
    pub me_cost_type: u16,
    pub me_search_type: u16,
    pub mv_search_window: [i16; 2],
    pub end_of_sequence: u16,
    pub frame_picture: u16,
    pub cavlc: u16,
    pub reserved2: [u16; 2],
    pub recovery_point_sei: u16,
    pub view_output: u16,
    pub nal_hrd_conformance: u16,
    pub single_sei_nal_unit: u16,
    pub vui_vcl_hrd_parameters: u16,
    pub ref_pic_list_reordering: u16,
    pub reset_ref_list: u16,
    pub ref_pic_mark_rep: u16,
    pub field_output: u16,
    pub intra_pred_block_size: u16,
    pub inter_pred_block_size: u16,
    pub mv_precision: u16,
    pub max_dec_frame_buffering: u16,
    pub au_delimiter: u16,
    pub end_of_stream: u16,
    pub pic_timing_sei: u16,
    pub vui_nal_hrd_parameters: u16,
}

/// `mfxExtCodingOption2`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxExtCodingOption2 {
    pub header: MfxExtBuffer,
    pub int_ref_type: u16,
    pub int_ref_cycle_size: u16,
    pub int_ref_qp_delta: i16,
    pub max_frame_size: u32,
    pub max_slice_size: u32,
    pub bitrate_limit: u16,
    pub mbbrc: u16,
    pub ext_brc: u16,
    pub look_ahead_depth: u16,
    pub trellis: u16,
    pub repeat_pps: u16,
    pub b_ref_type: u16,
    pub adaptive_i: u16,
    pub adaptive_b: u16,
    pub look_ahead_ds: u16,
    pub num_mb_per_slice: u16,
    pub skip_frame: u16,
    pub min_qpi: u8,
    pub max_qpi: u8,
    pub min_qpp: u8,
    pub max_qpp: u8,
    pub min_qpb: u8,
    pub max_qpb: u8,
    pub fixed_frame_rate: u16,
    pub disable_deblocking_idc: u16,
    pub disable_vui: u16,
    pub buffering_period_sei: u16,
    pub enable_mad: u16,
    pub use_raw_ref: u16,
}

/// `mfxExtCodingOption3`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxExtCodingOption3 {
    pub header: MfxExtBuffer,
    pub num_slice_i: u16,
    pub num_slice_p: u16,
    pub num_slice_b: u16,
    pub win_brc_max_avg_kbps: u16,
    pub win_brc_size: u16,
    pub qvbr_quality: u16,
    pub enable_mbqp: u16,
    pub int_ref_cycle_dist: u16,
    pub direct_bias_adjustment: u16,
    pub global_motion_bias_adjustment: u16,
    pub mv_cost_scaling_factor: u16,
    pub mb_disable_skip_map: u16,
    pub weighted_pred: u16,
    pub weighted_bi_pred: u16,
    pub aspect_ratio_info_present: u16,
    pub overscan_info_present: u16,
    pub overscan_appropriate: u16,
    pub timing_info_present: u16,
    pub bitstream_restriction: u16,
    pub low_delay_hrd: u16,
    pub motion_vectors_over_pic_boundaries: u16,
    pub reserved1: [u16; 2],
    pub scenario_info: u16,
    pub content_info: u16,
    pub p_ref_type: u16,
    pub fade_detection: u16,
    pub reserved2: [u16; 2],
    pub gpb: u16,
    pub max_frame_size_i: u32,
    pub max_frame_size_p: u32,
    pub reserved3: [u32; 3],
    pub enable_qp_offset: u16,
    pub qp_offset: [i16; 8],
    pub num_ref_active_p: [u16; 8],
    pub num_ref_active_bl0: [u16; 8],
    pub num_ref_active_bl1: [u16; 8],
    pub reserved6: u16,
    pub transform_skip: u16,
    pub target_chroma_format_plus1: u16,
    pub target_bit_depth_luma: u16,
    pub target_bit_depth_chroma: u16,
    pub brc_panic_mode: u16,
    pub low_delay_brc: u16,
    pub enable_mb_force_intra: u16,
    pub adaptive_max_frame_size: u16,
    pub repartition_check_enable: u16,
    pub reserved5: [u16; 3],
    pub encoded_units_info: u16,
    pub enable_nal_unit_type: u16,
    pub adaptive_ltr: u16,
    pub adaptive_cqm: u16,
    pub adaptive_ref: u16,
    pub reserved: [u16; 161],
}

/// `mfxExtVideoSignalInfo`: the colour description of the stream.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxExtVideoSignalInfo {
    pub header: MfxExtBuffer,
    pub video_format: u16,
    pub video_full_range: u16,
    pub colour_description_present: u16,
    pub colour_primaries: u16,
    pub transfer_characteristics: u16,
    pub matrix_coefficients: u16,
}

/// `mfxExtAV1BitstreamParam`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfxExtAv1BitstreamParam {
    pub header: MfxExtBuffer,
    pub write_ivf_headers: u16,
    pub reserved: [u16; 31],
}

zeroable!(
    MfxVersion,
    MfxFrameInfo,
    MfxFrameSurface1,
    MfxVideoParam,
    MfxBitstream,
    MfxEncodeCtrl,
    MfxFrameAllocRequest,
    MfxFrameAllocator,
    MfxVariant,
    MfxExtCodingOption,
    MfxExtCodingOption2,
    MfxExtCodingOption3,
    MfxExtVideoSignalInfo,
    MfxExtAv1BitstreamParam,
);

// ---------------------------------------------------------------------------
// Functions (`MFX_CDECL`, which is the C calling convention on x86-64)
// ---------------------------------------------------------------------------

/// `mfxLoader MFXLoad(void)`.
pub type MfxLoadFn = unsafe extern "C" fn() -> MfxLoader;
/// `void MFXUnload(mfxLoader)`.
pub type MfxUnloadFn = unsafe extern "C" fn(MfxLoader);
/// `mfxConfig MFXCreateConfig(mfxLoader)`.
pub type MfxCreateConfigFn = unsafe extern "C" fn(MfxLoader) -> MfxConfig;
/// `mfxStatus MFXSetConfigFilterProperty(mfxConfig, const mfxU8 *name, mfxVariant value)`.
pub type MfxSetConfigFilterPropertyFn =
    unsafe extern "C" fn(MfxConfig, *const u8, MfxVariant) -> MfxStatus;
/// `mfxStatus MFXCreateSession(mfxLoader, mfxU32 i, mfxSession *)`.
pub type MfxCreateSessionFn = unsafe extern "C" fn(MfxLoader, u32, *mut MfxSession) -> MfxStatus;
/// `mfxStatus MFXInit(mfxIMPL, mfxVersion *, mfxSession *)` (Media SDK 1.x).
pub type MfxInitFn = unsafe extern "C" fn(MfxImpl, *mut MfxVersion, *mut MfxSession) -> MfxStatus;
/// `mfxStatus MFXClose(mfxSession)`.
pub type MfxCloseFn = unsafe extern "C" fn(MfxSession) -> MfxStatus;
/// `mfxStatus MFXQueryVersion(mfxSession, mfxVersion *)`.
pub type MfxQueryVersionFn = unsafe extern "C" fn(MfxSession, *mut MfxVersion) -> MfxStatus;
/// `mfxStatus MFXVideoCORE_SetHandle(mfxSession, mfxHandleType, mfxHDL)`.
pub type MfxVideoCoreSetHandleFn = unsafe extern "C" fn(MfxSession, i32, MfxHdl) -> MfxStatus;
/// `mfxStatus MFXVideoCORE_SetFrameAllocator(mfxSession, mfxFrameAllocator *)`.
pub type MfxVideoCoreSetFrameAllocatorFn =
    unsafe extern "C" fn(MfxSession, *mut MfxFrameAllocator) -> MfxStatus;
/// `mfxStatus MFXVideoCORE_SyncOperation(mfxSession, mfxSyncPoint, mfxU32 wait)`.
pub type MfxVideoCoreSyncOperationFn =
    unsafe extern "C" fn(MfxSession, MfxSyncPoint, u32) -> MfxStatus;
/// `mfxStatus MFXVideoENCODE_Query(mfxSession, mfxVideoParam *in, mfxVideoParam *out)`.
pub type MfxVideoEncodeQueryFn =
    unsafe extern "C" fn(MfxSession, *mut MfxVideoParam, *mut MfxVideoParam) -> MfxStatus;
/// `MFXVideoENCODE_Init`, `_Reset` and `_GetVideoParam`:
/// `mfxStatus (mfxSession, mfxVideoParam *)`.
pub type MfxVideoEncodeParamFn = unsafe extern "C" fn(MfxSession, *mut MfxVideoParam) -> MfxStatus;
/// `mfxStatus MFXVideoENCODE_Close(mfxSession)`.
pub type MfxVideoEncodeCloseFn = unsafe extern "C" fn(MfxSession) -> MfxStatus;
/// `mfxStatus MFXVideoENCODE_EncodeFrameAsync(mfxSession, mfxEncodeCtrl *,
/// mfxFrameSurface1 *, mfxBitstream *, mfxSyncPoint *)`.
pub type MfxVideoEncodeEncodeFrameAsyncFn = unsafe extern "C" fn(
    MfxSession,
    *mut MfxEncodeCtrl,
    *mut MfxFrameSurface1,
    *mut MfxBitstream,
    *mut MfxSyncPoint,
) -> MfxStatus;

// ---------------------------------------------------------------------------
// Layout assertions
// ---------------------------------------------------------------------------

/// `layout!(Type: size, align; field @ offset, ...)`.
macro_rules! layout {
    ($ty:ty: $size:literal, $align:literal; $($field:ident @ $offset:literal),* $(,)?) => {
        const _: () = {
            assert!(std::mem::size_of::<$ty>() == $size);
            assert!(std::mem::align_of::<$ty>() == $align);
            $(assert!(std::mem::offset_of!($ty, $field) == $offset);)*
        };
    };
}

// Handles and scalar types.
const _: () = {
    assert!(std::mem::size_of::<MfxSyncPoint>() == 8);
    assert!(std::mem::size_of::<MfxSession>() == 8);
    assert!(std::mem::size_of::<MfxLoader>() == 8);
    assert!(std::mem::size_of::<MfxConfig>() == 8);
    assert!(std::mem::size_of::<MfxHdl>() == 8);
    assert!(std::mem::size_of::<MfxMemId>() == 8);
    assert!(std::mem::size_of::<MfxStatus>() == 4);
    assert!(std::mem::size_of::<MfxImpl>() == 4);
};

// @generated-layout-begin
// Numbers from `sizeof`/`_Alignof`/`offsetof` on the VPL 2.14 headers.
layout!(MfxVersion: 4, 4;
    minor @ 0,
    major @ 2,
);
layout!(MfxExtBuffer: 8, 4;
    buffer_id @ 0,
    buffer_sz @ 4,
);
layout!(MfxFrameId: 8, 2;
    temporal_id @ 0,
    priority_id @ 2,
    dependency_id @ 4,
    quality_id @ 6,
);
layout!(MfxFrameInfo: 68, 4;
    reserved @ 0,
    channel_id @ 16,
    bit_depth_luma @ 18,
    bit_depth_chroma @ 20,
    shift @ 22,
    frame_id @ 24,
    four_cc @ 32,
    width @ 36,
    height @ 38,
    crop_x @ 40,
    crop_y @ 42,
    crop_w @ 44,
    crop_h @ 46,
    frame_rate_ext_n @ 48,
    frame_rate_ext_d @ 52,
    reserved3 @ 56,
    aspect_ratio_w @ 58,
    aspect_ratio_h @ 60,
    pic_struct @ 62,
    chroma_format @ 64,
    reserved2 @ 66,
);
layout!(MfxFrameData: 96, 8;
    ext_param @ 0,
    num_ext_param @ 8,
    reserved @ 10,
    mem_type @ 28,
    pitch_high @ 30,
    time_stamp @ 32,
    frame_order @ 40,
    locked @ 44,
    pitch @ 46,
    y @ 48,
    uv @ 56,
    v @ 64,
    a @ 72,
    mem_id @ 80,
    corrupted @ 88,
    data_flag @ 90,
);
layout!(MfxFrameSurface1: 184, 8;
    frame_interface @ 0,
    version @ 8,
    reserved1 @ 10,
    info @ 16,
    data @ 88,
);
layout!(MfxInfoMfx: 136, 4;
    reserved @ 0,
    low_power @ 28,
    brc_param_multiplier @ 30,
    frame_info @ 32,
    codec_id @ 100,
    codec_profile @ 104,
    codec_level @ 106,
    num_thread @ 108,
    target_usage @ 110,
    gop_pic_size @ 112,
    gop_ref_dist @ 114,
    gop_opt_flag @ 116,
    idr_interval @ 118,
    rate_control_method @ 120,
    initial_delay_in_kb @ 122,
    buffer_size_in_kb @ 124,
    target_kbps @ 126,
    max_kbps @ 128,
    num_slice @ 130,
    num_ref_frame @ 132,
    encoded_order @ 134,
);
layout!(MfxVideoParam: 208, 8;
    alloc_id @ 0,
    reserved @ 4,
    reserved3 @ 12,
    async_depth @ 14,
    mfx @ 16,
    protected @ 184,
    io_pattern @ 186,
    ext_param @ 192,
    num_ext_param @ 200,
    reserved2 @ 202,
);
layout!(MfxBitstream: 72, 8;
    encrypted_data @ 0,
    ext_param @ 8,
    num_ext_param @ 16,
    codec_id @ 20,
    decode_time_stamp @ 24,
    time_stamp @ 32,
    data @ 40,
    data_offset @ 48,
    data_length @ 52,
    max_length @ 56,
    pic_struct @ 60,
    frame_type @ 62,
    data_flag @ 64,
    reserved2 @ 66,
);
layout!(MfxEncodeCtrl: 56, 8;
    header @ 0,
    reserved @ 8,
    reserved1 @ 24,
    mfx_nal_unit_type @ 26,
    skip_frame @ 28,
    qp @ 30,
    frame_type @ 32,
    num_ext_param @ 34,
    num_payload @ 36,
    reserved2 @ 38,
    ext_param @ 40,
    payload @ 48,
);
layout!(MfxFrameAllocRequest: 92, 4;
    alloc_id @ 0,
    reserved3 @ 4,
    info @ 16,
    type_ @ 84,
    num_frame_min @ 86,
    num_frame_suggested @ 88,
    reserved2 @ 90,
);
layout!(MfxFrameAllocResponse: 32, 8;
    alloc_id @ 0,
    reserved @ 4,
    mids @ 16,
    num_frame_actual @ 24,
    reserved2 @ 26,
);
layout!(MfxFrameAllocator: 64, 8;
    reserved @ 0,
    pthis @ 16,
    alloc @ 24,
    lock @ 32,
    unlock @ 40,
    get_hdl @ 48,
    free @ 56,
);
layout!(MfxHdlPair: 16, 8;
    first @ 0,
    second @ 8,
);
layout!(MfxVariant: 16, 8;
    version @ 0,
    type_ @ 4,
    data @ 8,
);
layout!(MfxExtCodingOption: 64, 4;
    header @ 0,
    reserved1 @ 8,
    rate_distortion_opt @ 10,
    me_cost_type @ 12,
    me_search_type @ 14,
    mv_search_window @ 16,
    end_of_sequence @ 20,
    frame_picture @ 22,
    cavlc @ 24,
    reserved2 @ 26,
    recovery_point_sei @ 30,
    view_output @ 32,
    nal_hrd_conformance @ 34,
    single_sei_nal_unit @ 36,
    vui_vcl_hrd_parameters @ 38,
    ref_pic_list_reordering @ 40,
    reset_ref_list @ 42,
    ref_pic_mark_rep @ 44,
    field_output @ 46,
    intra_pred_block_size @ 48,
    inter_pred_block_size @ 50,
    mv_precision @ 52,
    max_dec_frame_buffering @ 54,
    au_delimiter @ 56,
    end_of_stream @ 58,
    pic_timing_sei @ 60,
    vui_nal_hrd_parameters @ 62,
);
layout!(MfxExtCodingOption2: 68, 4;
    header @ 0,
    int_ref_type @ 8,
    int_ref_cycle_size @ 10,
    int_ref_qp_delta @ 12,
    max_frame_size @ 16,
    max_slice_size @ 20,
    bitrate_limit @ 24,
    mbbrc @ 26,
    ext_brc @ 28,
    look_ahead_depth @ 30,
    trellis @ 32,
    repeat_pps @ 34,
    b_ref_type @ 36,
    adaptive_i @ 38,
    adaptive_b @ 40,
    look_ahead_ds @ 42,
    num_mb_per_slice @ 44,
    skip_frame @ 46,
    min_qpi @ 48,
    max_qpi @ 49,
    min_qpp @ 50,
    max_qpp @ 51,
    min_qpb @ 52,
    max_qpb @ 53,
    fixed_frame_rate @ 54,
    disable_deblocking_idc @ 56,
    disable_vui @ 58,
    buffering_period_sei @ 60,
    enable_mad @ 62,
    use_raw_ref @ 64,
);
layout!(MfxExtCodingOption3: 512, 4;
    header @ 0,
    num_slice_i @ 8,
    num_slice_p @ 10,
    num_slice_b @ 12,
    win_brc_max_avg_kbps @ 14,
    win_brc_size @ 16,
    qvbr_quality @ 18,
    enable_mbqp @ 20,
    int_ref_cycle_dist @ 22,
    direct_bias_adjustment @ 24,
    global_motion_bias_adjustment @ 26,
    mv_cost_scaling_factor @ 28,
    mb_disable_skip_map @ 30,
    weighted_pred @ 32,
    weighted_bi_pred @ 34,
    aspect_ratio_info_present @ 36,
    overscan_info_present @ 38,
    overscan_appropriate @ 40,
    timing_info_present @ 42,
    bitstream_restriction @ 44,
    low_delay_hrd @ 46,
    motion_vectors_over_pic_boundaries @ 48,
    reserved1 @ 50,
    scenario_info @ 54,
    content_info @ 56,
    p_ref_type @ 58,
    fade_detection @ 60,
    reserved2 @ 62,
    gpb @ 66,
    max_frame_size_i @ 68,
    max_frame_size_p @ 72,
    reserved3 @ 76,
    enable_qp_offset @ 88,
    qp_offset @ 90,
    num_ref_active_p @ 106,
    num_ref_active_bl0 @ 122,
    num_ref_active_bl1 @ 138,
    reserved6 @ 154,
    transform_skip @ 156,
    target_chroma_format_plus1 @ 158,
    target_bit_depth_luma @ 160,
    target_bit_depth_chroma @ 162,
    brc_panic_mode @ 164,
    low_delay_brc @ 166,
    enable_mb_force_intra @ 168,
    adaptive_max_frame_size @ 170,
    repartition_check_enable @ 172,
    reserved5 @ 174,
    encoded_units_info @ 180,
    enable_nal_unit_type @ 182,
    adaptive_ltr @ 184,
    adaptive_cqm @ 186,
    adaptive_ref @ 188,
    reserved @ 190,
);
layout!(MfxExtVideoSignalInfo: 20, 4;
    header @ 0,
    video_format @ 8,
    video_full_range @ 10,
    colour_description_present @ 12,
    colour_primaries @ 14,
    transfer_characteristics @ 16,
    matrix_coefficients @ 18,
);
layout!(MfxExtAv1BitstreamParam: 72, 4;
    header @ 0,
    write_ivf_headers @ 8,
    reserved @ 10,
);
// @generated-layout-end
