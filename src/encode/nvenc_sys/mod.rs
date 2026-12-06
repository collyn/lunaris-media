// NVENC API 12.0 bindings for the native Windows NVENC encoder
// (encode/windows_nvenc.rs) and its configuration (encode/nvenc_config.rs).
//
// `generated.rs` is bindgen output and is checked in: the Windows build has
// no libclang, so bindgen cannot run from a build script. It keeps bindgen's
// layout assertions (`const _: () = { ["Size of ..."][...]; ... }`), which
// are evaluated at compile time: a wrong size, alignment or field offset
// fails the build. Everything in the header is a fixed-width integer, an
// `int`-sized enum or a pointer, so the layout is the same on every 64-bit
// target and the module also compiles (and its assertions hold) for the unit
// tests on Linux and macOS. It is not meant for a 32-bit target.
//
// Source header: FFmpeg/nv-codec-headers tag n12.0.16.1,
// include/ffnvcodec/nvEncodeAPI.h (NVENCAPI 12.0, sha256
// 808db2a21232839ee8a6057601f1964e90b20385f6dbf080f3cd33f6470c66c4; MIT
// licence, Copyright (c) 2010-2022 NVIDIA Corporation). 12.0 and not the
// 12.2 header: `NVENCAPI_VERSION` is part of every struct version and of
// `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS::apiVersion`, so a 12.2 header would
// need a 12.2 driver. (Sunshine also builds against the 12.0 header for the
// 12.x drivers.)
//
// The header's notice, which covers `generated.rs` and the constants below:
//
//   Copyright (c) 2010-2022 NVIDIA Corporation
//
//   Permission is hereby granted, free of charge, to any person obtaining a
//   copy of this software and associated documentation files (the
//   "Software"), to deal in the Software without restriction, including
//   without limitation the rights to use, copy, modify, merge, publish,
//   distribute, sublicense, and/or sell copies of the software, and to
//   permit persons to whom the software is furnished to do so, subject to
//   the following conditions:
//
//   The above copyright notice and this permission notice shall be included
//   in all copies or substantial portions of the Software.
//
//   THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
//   OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
//   MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
//   IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
//   CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
//   TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
//   SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// To regenerate (bindgen-cli 0.73.2, libclang 21):
//
//   mkdir stub && : > stub/stdlib.h && cat > stub/windows.h <<'H'
//   typedef struct _GUID {
//       unsigned int   Data1;   /* DWORD: 32 bits on Windows */
//       unsigned short Data2;
//       unsigned short Data3;
//       unsigned char  Data4[8];
//   } GUID;
//   typedef struct tagRECT { int left; int top; int right; int bottom; } RECT;
//   H
//   LIBCLANG_PATH=/usr/lib/llvm-21/lib bindgen ffnvcodec/nvEncodeAPI.h \
//     --allowlist-type 'NV_ENCODE_API_FUNCTION_LIST' \
//     --allowlist-type 'NV_ENC_RECONFIGURE_PARAMS' \
//     --allowlist-type 'NV_ENC_CAPS' \
//     --allowlist-type 'NV_ENC_VUI_.*' \
//     --allowlist-type 'NV_ENC_H264_ENTROPY_CODING_MODE' \
//     --allowlist-type 'NV_ENC_PIC_FLAGS' \
//     --allowlist-type 'NV_ENC_DEVICE_TYPE' \
//     --allowlist-type 'NV_ENC_NUM_REF_FRAMES' \
//     --allowlist-type 'NV_ENC_MULTI_PASS' \
//     --allowlist-type 'NV_ENC_PARAMS_RC_MODE' \
//     --allowlist-var 'NVENCAPI_MAJOR_VERSION|NVENCAPI_MINOR_VERSION|NVENC_INFINITE_GOPLENGTH' \
//     --no-prepend-enum-name --no-doc-comments --with-derive-default --use-core \
//     -o generated.rs \
//     -- --target=x86_64-pc-windows-msvc -ffreestanding -Istub
//
// The stub stands in for <windows.h> (not installed on the Linux box that
// ran bindgen); nvEncodeAPI.h takes only `GUID` and `RECT` from it.
// `NV_ENCODE_API_FUNCTION_LIST` pulls in every struct its functions take.
//
// bindgen cannot translate the header's function-like macros or its
// `static const GUID` initialisers, so the struct versions and the GUIDs
// below are written by hand, each with its header line.

#![allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    dead_code,
    unused_imports,
    clippy::all
)]

#[rustfmt::skip]
mod generated;
pub use generated::*;

/// `NVENCAPI_VERSION` (`nvEncodeAPI.h:122`).
pub const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

/// `NVENCAPI_STRUCT_VERSION(ver)` (`nvEncodeAPI.h:127`).
pub const fn nvencapi_struct_version(ver: u32) -> u32 {
    NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}

/// `NV_ENC_CAPS_PARAM_VER` (`nvEncodeAPI.h:1297`).
pub const NV_ENC_CAPS_PARAM_VER: u32 = nvencapi_struct_version(1);
/// `NV_ENC_CREATE_BITSTREAM_BUFFER_VER` (`nvEncodeAPI.h:1349`).
pub const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = nvencapi_struct_version(1);
/// `NV_ENC_CREATE_INPUT_BUFFER_VER` (`nvEncodeAPI.h:1331`).
pub const NV_ENC_CREATE_INPUT_BUFFER_VER: u32 = nvencapi_struct_version(1);
/// `NV_ENC_LOCK_INPUT_BUFFER_VER` (`nvEncodeAPI.h:2418`).
pub const NV_ENC_LOCK_INPUT_BUFFER_VER: u32 = nvencapi_struct_version(1);
/// `NV_ENC_RC_PARAMS_VER` (`nvEncodeAPI.h:1480`).
pub const NV_ENC_RC_PARAMS_VER: u32 = nvencapi_struct_version(1);
/// `NV_ENC_CONFIG_VER` (`nvEncodeAPI.h:1949`).
pub const NV_ENC_CONFIG_VER: u32 = nvencapi_struct_version(8) | (1 << 31);
/// `NV_ENC_INITIALIZE_PARAMS_VER` (`nvEncodeAPI.h:2012`).
pub const NV_ENC_INITIALIZE_PARAMS_VER: u32 = nvencapi_struct_version(5) | (1 << 31);
/// `NV_ENC_RECONFIGURE_PARAMS_VER` (`nvEncodeAPI.h:2046`).
pub const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = nvencapi_struct_version(1) | (1 << 31);
/// `NV_ENC_PRESET_CONFIG_VER` (`nvEncodeAPI.h:2061`).
pub const NV_ENC_PRESET_CONFIG_VER: u32 = nvencapi_struct_version(4) | (1 << 31);
/// `NV_ENC_PIC_PARAMS_VER` (`nvEncodeAPI.h:2314`).
pub const NV_ENC_PIC_PARAMS_VER: u32 = nvencapi_struct_version(6) | (1 << 31);
/// `NV_ENC_LOCK_BITSTREAM_VER` (`nvEncodeAPI.h:2398`).
pub const NV_ENC_LOCK_BITSTREAM_VER: u32 = nvencapi_struct_version(2);
/// `NV_ENC_MAP_INPUT_RESOURCE_VER` (`nvEncodeAPI.h:2438`).
pub const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = nvencapi_struct_version(4);
/// `NV_ENC_REGISTER_RESOURCE_VER` (`nvEncodeAPI.h:2548`).
pub const NV_ENC_REGISTER_RESOURCE_VER: u32 = nvencapi_struct_version(4);
/// `NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER` (`nvEncodeAPI.h:2598`).
pub const NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER: u32 = nvencapi_struct_version(1);
/// `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER` (`nvEncodeAPI.h:2630`).
pub const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = nvencapi_struct_version(1);
/// `NV_ENCODE_API_FUNCTION_LIST_VER` (`nvEncodeAPI.h:4260`).
pub const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = nvencapi_struct_version(2);

const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> GUID {
    GUID {
        Data1: data1,
        Data2: data2,
        Data3: data3,
        Data4: data4,
    }
}

/// Whether two GUIDs are the same.
pub fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.Data1 == b.Data1 && a.Data2 == b.Data2 && a.Data3 == b.Data3 && a.Data4 == b.Data4
}

/// `nvEncodeAPI.h:145`.
pub const NV_ENC_CODEC_H264_GUID: GUID = guid(
    0x6bc82762,
    0x4e63,
    0x4ca4,
    [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
);
/// `nvEncodeAPI.h:149`.
pub const NV_ENC_CODEC_HEVC_GUID: GUID = guid(
    0x790cdc88,
    0x4522,
    0x4d7b,
    [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
);
/// `nvEncodeAPI.h:153`.
pub const NV_ENC_CODEC_AV1_GUID: GUID = guid(
    0x0a352289,
    0x0aa7,
    0x4759,
    [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54],
);
/// `nvEncodeAPI.h:163`.
pub const NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID: GUID = guid(
    0xbfd6f8e7,
    0x233c,
    0x4341,
    [0x8b, 0x3e, 0x48, 0x18, 0x52, 0x38, 0x03, 0xf4],
);
/// `nvEncodeAPI.h:175`.
pub const NV_ENC_H264_PROFILE_HIGH_GUID: GUID = guid(
    0xe7cbc309,
    0x4f7a,
    0x4b89,
    [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
);
/// `nvEncodeAPI.h:179`.
pub const NV_ENC_H264_PROFILE_HIGH_444_GUID: GUID = guid(
    0x7ac663cb,
    0xa598,
    0x4960,
    [0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52],
);
/// `nvEncodeAPI.h:204`: HEVC Range Extensions, the profile of 4:4:4.
pub const NV_ENC_HEVC_PROFILE_FREXT_GUID: GUID = guid(
    0x51ec32b5,
    0x1b4c,
    0x453c,
    [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
);
/// `nvEncodeAPI.h:254`.
pub const NV_ENC_PRESET_P1_GUID: GUID = guid(
    0xfc0a8d3e,
    0x45f8,
    0x4cf8,
    [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
);
/// `nvEncodeAPI.h:258`.
pub const NV_ENC_PRESET_P2_GUID: GUID = guid(
    0xf581cfb8,
    0x88d6,
    0x4381,
    [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
);
/// `nvEncodeAPI.h:262`.
pub const NV_ENC_PRESET_P3_GUID: GUID = guid(
    0x36850110,
    0x3a07,
    0x441f,
    [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
);
/// `nvEncodeAPI.h:266`.
pub const NV_ENC_PRESET_P4_GUID: GUID = guid(
    0x90a7b826,
    0xdf06,
    0x4862,
    [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
);
/// `nvEncodeAPI.h:270`.
pub const NV_ENC_PRESET_P5_GUID: GUID = guid(
    0x21c6e6b4,
    0x297a,
    0x4cba,
    [0x99, 0x8f, 0xb6, 0xcb, 0xde, 0x72, 0xad, 0xe3],
);
/// `nvEncodeAPI.h:274`.
pub const NV_ENC_PRESET_P6_GUID: GUID = guid(
    0x8e75c279,
    0x6299,
    0x4ab6,
    [0x83, 0x02, 0x0b, 0x21, 0x5a, 0x33, 0x5c, 0xf5],
);
/// `nvEncodeAPI.h:278`.
pub const NV_ENC_PRESET_P7_GUID: GUID = guid(
    0x84848c12,
    0x6f71,
    0x4c13,
    [0x93, 0x1b, 0x53, 0xe2, 0x83, 0xf5, 0x79, 0x74],
);

#[cfg(test)]
mod tests {
    use super::*;

    // Worked out by hand from nvEncodeAPI.h:119-127 (12 | 0 << 24 = 0x0000000c,
    // `| ver << 16 | 0x7 << 28`, and `| 1 << 31` where the macro has it).
    #[test]
    fn struct_versions_of_api_12_0() {
        assert_eq!(NVENCAPI_VERSION, 0x0000_000c);
        assert_eq!(NV_ENCODE_API_FUNCTION_LIST_VER, 0x7002_000c);
        assert_eq!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER, 0x7001_000c);
        assert_eq!(NV_ENC_CAPS_PARAM_VER, 0x7001_000c);
        assert_eq!(NV_ENC_CONFIG_VER, 0xf008_000c);
        assert_eq!(NV_ENC_INITIALIZE_PARAMS_VER, 0xf005_000c);
        assert_eq!(NV_ENC_RECONFIGURE_PARAMS_VER, 0xf001_000c);
        assert_eq!(NV_ENC_PRESET_CONFIG_VER, 0xf004_000c);
        assert_eq!(NV_ENC_PIC_PARAMS_VER, 0xf006_000c);
        assert_eq!(NV_ENC_LOCK_BITSTREAM_VER, 0x7002_000c);
        assert_eq!(NV_ENC_MAP_INPUT_RESOURCE_VER, 0x7004_000c);
        assert_eq!(NV_ENC_REGISTER_RESOURCE_VER, 0x7004_000c);
        assert_eq!(NV_ENC_CREATE_BITSTREAM_BUFFER_VER, 0x7001_000c);
        assert_eq!(NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER, 0x7001_000c);
    }

    // The function list is what `NvEncodeAPICreateInstance` fills: its size
    // is fixed by the header (2 x u32 + 318 pointers, nvEncodeAPI.h:4210-4256).
    #[test]
    fn function_list_is_a_table_of_pointers() {
        assert_eq!(
            std::mem::size_of::<NV_ENCODE_API_FUNCTION_LIST>(),
            8 + 318 * 8
        );
    }

    #[test]
    fn guid_eq_compares_every_field() {
        assert!(guid_eq(&NV_ENC_CODEC_HEVC_GUID, &NV_ENC_CODEC_HEVC_GUID));
        assert!(!guid_eq(&NV_ENC_CODEC_HEVC_GUID, &NV_ENC_CODEC_H264_GUID));
        let mut other = NV_ENC_PRESET_P1_GUID;
        other.Data4[7] ^= 1;
        assert!(!guid_eq(&NV_ENC_PRESET_P1_GUID, &other));
    }
}
