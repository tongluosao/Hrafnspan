// 本文件由 nvenc-probe 的 dump.c 机器生成，字段名刻意沿用 C 结构体名便于与 nvEncodeAPI.h 对照；升级头文件后必须重新生成，不要手改。
#![allow(non_upper_case_globals)]

//! NVENC 结构体布局常量（机器生成，勿手改）。
//!
//! 生成方式：nv-codec-headers 的 nvEncodeAPI.h 经 MSVC 编译一个小程序打印 sizeof/offsetof。不在 Rust 里直接声明这些结构体，是因为它们带大量保留字段与版本相关的 union，手抄容易错位，而没有 GPU 就发现不了（表现是驱动直接崩）；这里用「不透明字节缓冲 + 偏移量」，偏移由 C 编译器保证。
//!
//! 升级 nv-codec-headers 后必须重新生成：偏移变了而版本号没变时，驱动可能接受初始化但读错参数（例如把 gopLength 当 profileGUID），症状是码流怪异而不是报错。
//!
//! 版本固定在 nvEncodeAPI 13.0：本机驱动的 NvEncodeAPIGetMaxSupportedVersion 只报 13.0，用 13.1 的版本号会在 nvEncOpenEncodeSessionEx 直接返回 15（NV_ENC_ERR_INVALID_VERSION）；两版偏移与大小一致，只有 VER_* 常量里的次版本位不同。

#![allow(dead_code)]
// generated from nvEncodeAPI.h 13.0
pub const VER_OPEN_ENCODE_SESSION_EX_PARAMS: u32 = 0x7001000d;
pub const VER_INITIALIZE_PARAMS: u32 = 0xf007000d;
pub const VER_CONFIG: u32 = 0xf009000d;
pub const VER_PIC_PARAMS: u32 = 0xf007000d;
pub const VER_REGISTER_RESOURCE: u32 = 0x7005000d;
pub const VER_MAP_INPUT_RESOURCE: u32 = 0x7004000d;
pub const VER_CREATE_BITSTREAM_BUFFER: u32 = 0x7001000d;
pub const VER_LOCK_BITSTREAM: u32 = 0xf002000d;
pub const VER_FUNCTION_LIST: u32 = 0x7002000d;
pub const VER_PRESET_CONFIG: u32 = 0xf005000d;
pub const VER_CAPS_PARAM: u32 = 0x7001000d;
pub const VERSION_MAJOR: u32 = 13;
pub const VERSION_MINOR: u32 = 0;
pub const GUID_CODEC_H264: [u8; 16] = [
    98, 39, 200, 107, 99, 78, 164, 76, 170, 133, 30, 80, 243, 33, 246, 191,
];
pub const GUID_PROFILE_AUTOSELECT: [u8; 16] = [
    231, 248, 214, 191, 60, 35, 65, 67, 139, 62, 72, 24, 82, 56, 3, 244,
];
pub const GUID_PRESET_P1: [u8; 16] = [
    62, 141, 10, 252, 248, 69, 248, 76, 128, 199, 41, 136, 113, 89, 14, 191,
];
pub const GUID_PRESET_P3: [u8; 16] = [
    16, 1, 133, 54, 7, 58, 31, 68, 148, 213, 54, 112, 99, 31, 145, 246,
];
pub const GUID_PRESET_P4: [u8; 16] = [
    38, 184, 167, 144, 6, 223, 98, 72, 185, 210, 205, 109, 115, 160, 134, 129,
];
pub const SIZE_NV_ENCODE_API_FUNCTION_LIST: usize = 2552;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncOpenEncodeSessionEx: usize = 240;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncGetEncodeGUIDs: usize = 40;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncGetEncodeCaps: usize = 64;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncGetEncodePresetConfigEx: usize = 320;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncInitializeEncoder: usize = 96;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncGetSequenceParams: usize = 184;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncRegisterResource: usize = 248;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnregisterResource: usize = 256;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncMapInputResource: usize = 208;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnmapInputResource: usize = 216;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncCreateBitstreamBuffer: usize = 120;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncDestroyBitstreamBuffer: usize = 128;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncEncodePicture: usize = 136;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncLockBitstream: usize = 144;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnlockBitstream: usize = 152;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncDestroyEncoder: usize = 224;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncGetLastErrorString: usize = 304;
pub const SIZE_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS: usize = 1552;
pub const OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_version: usize = 0;
pub const OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_deviceType: usize = 4;
pub const OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_device: usize = 8;
pub const OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_apiVersion: usize = 24;
pub const SIZE_NV_ENC_INITIALIZE_PARAMS: usize = 1800;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_version: usize = 0;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_encodeGUID: usize = 4;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_presetGUID: usize = 20;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_encodeWidth: usize = 36;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_encodeHeight: usize = 40;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_frameRateNum: usize = 52;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_frameRateDen: usize = 56;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_enableEncodeAsync: usize = 60;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_enablePTD: usize = 64;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_encodeConfig: usize = 88;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_maxEncodeWidth: usize = 96;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_maxEncodeHeight: usize = 100;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_bufferFormat: usize = 140;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_darWidth: usize = 44;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_darHeight: usize = 48;
pub const OFF_NV_ENC_INITIALIZE_PARAMS_tuningInfo: usize = 136;
pub const SIZE_NV_ENC_CAPS_PARAM: usize = 256;
pub const OFF_NV_ENC_CAPS_PARAM_capsToQuery: usize = 4;
pub const CAPS_NUM_ENCODER_ENGINES: u32 = 49;
pub const CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;
pub const CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
pub const CAPS_SUPPORT_LOOKAHEAD: u32 = 37;
pub const SIZE_NV_ENC_PRESET_CONFIG: usize = 5128;
pub const OFF_NV_ENC_PRESET_CONFIG_presetCfg: usize = 8;
pub const OFF_NV_ENC_PRESET_CONFIG_version: usize = 0;
pub const SIZE_NV_ENC_CONFIG: usize = 3584;
pub const OFF_NV_ENC_CONFIG_version: usize = 0;
pub const OFF_NV_ENC_CONFIG_profileGUID: usize = 4;
pub const OFF_NV_ENC_CONFIG_gopLength: usize = 20;
pub const OFF_NV_ENC_CONFIG_frameIntervalP: usize = 24;
pub const OFF_NV_ENC_CONFIG_frameFieldMode: usize = 32;
pub const OFF_NV_ENC_CONFIG_rcParams: usize = 40;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig: usize = 168;
pub const SIZE_NV_ENC_RC_PARAMS: usize = 128;
pub const OFF_NV_ENC_RC_PARAMS_rateControlMode: usize = 4;
pub const OFF_NV_ENC_RC_PARAMS_constQP: usize = 8;
pub const OFF_NV_ENC_RC_PARAMS_averageBitRate: usize = 20;
pub const OFF_NV_ENC_RC_PARAMS_maxBitRate: usize = 24;
pub const OFF_NV_ENC_RC_PARAMS_vbvBufferSize: usize = 28;
pub const OFF_NV_ENC_RC_PARAMS_vbvInitialDelay: usize = 32;
pub const OFF_NV_ENC_RC_PARAMS_targetQuality: usize = 88;
pub const OFF_NV_ENC_RC_PARAMS_multiPass: usize = 100;
pub const SIZE_NV_ENC_CODEC_CONFIG: usize = 1792;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_idrPeriod: usize = 176;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_sliceMode: usize = 232;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_sliceModeData: usize = 236;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_entropyCodingMode: usize = 212;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_disableDeblockingFilterIDC: usize = 184;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_level: usize = 172;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_chromaFormatIDC: usize = 360;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_separateColourPlaneFlag: usize = 180;
// HEVC（NV_ENC_CONFIG_HEVC）：C 结构体以 level 开头，所以偏移比 H.264 少 4；sizeof=1560，位于 NV_ENC_CONFIG 的 encodeCodecConfig（168）处。注意 184 是它的位标志字段（与 H.264 的 level 位置相同），不是 idrPeriod（HEVC 的 idrPeriod 在 188）——写错一档的后果是驱动把 GOP 当位标志读。
pub const SIZE_NV_ENC_CONFIG_HEVC: usize = 1560;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_level: usize = 168;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_tier: usize = 172;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_minCUSize: usize = 176;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_maxCUSize: usize = 180;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_flags: usize = 184;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_idrPeriod: usize = 188;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_intraRefreshPeriod: usize = 192;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_intraRefreshCnt: usize = 196;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_maxNumRefFramesInDPB: usize = 200;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_vpsId: usize = 208;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_spsId: usize = 212;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_ppsId: usize = 216;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_sliceMode: usize = 220;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_sliceModeData: usize = 224;
pub const OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_maxTemporalLayersMinus1: usize = 228;
pub const OFF_NV_ENC_PRESET_CONFIG_presetCfg_version: usize = 8;
pub const SIZE_NV_ENC_PIC_PARAMS: usize = 3360;
pub const OFF_NV_ENC_PIC_PARAMS_version: usize = 0;
pub const OFF_NV_ENC_PIC_PARAMS_inputWidth: usize = 4;
pub const OFF_NV_ENC_PIC_PARAMS_inputHeight: usize = 8;
pub const OFF_NV_ENC_PIC_PARAMS_inputPitch: usize = 12;
pub const OFF_NV_ENC_PIC_PARAMS_encodePicFlags: usize = 16;
pub const OFF_NV_ENC_PIC_PARAMS_frameIdx: usize = 20;
pub const OFF_NV_ENC_PIC_PARAMS_inputTimeStamp: usize = 24;
pub const OFF_NV_ENC_PIC_PARAMS_inputBuffer: usize = 40;
pub const OFF_NV_ENC_PIC_PARAMS_outputBitstream: usize = 48;
pub const OFF_NV_ENC_PIC_PARAMS_bufferFmt: usize = 64;
pub const OFF_NV_ENC_PIC_PARAMS_pictureStruct: usize = 68;
pub const OFF_NV_ENC_PIC_PARAMS_pictureType: usize = 72;
pub const SIZE_NV_ENC_REGISTER_RESOURCE: usize = 1536;
pub const OFF_NV_ENC_REGISTER_RESOURCE_version: usize = 0;
pub const OFF_NV_ENC_REGISTER_RESOURCE_resourceType: usize = 4;
pub const OFF_NV_ENC_REGISTER_RESOURCE_width: usize = 8;
pub const OFF_NV_ENC_REGISTER_RESOURCE_height: usize = 12;
pub const OFF_NV_ENC_REGISTER_RESOURCE_pitch: usize = 16;
pub const OFF_NV_ENC_REGISTER_RESOURCE_resourceToRegister: usize = 24;
pub const OFF_NV_ENC_REGISTER_RESOURCE_registeredResource: usize = 32;
pub const OFF_NV_ENC_REGISTER_RESOURCE_bufferFormat: usize = 40;
pub const OFF_NV_ENC_REGISTER_RESOURCE_bufferUsage: usize = 44;
pub const SIZE_NV_ENC_MAP_INPUT_RESOURCE: usize = 1544;
pub const OFF_NV_ENC_MAP_INPUT_RESOURCE_version: usize = 0;
pub const OFF_NV_ENC_MAP_INPUT_RESOURCE_subResourceIndex: usize = 4;
// API 13.0 的 NV_ENC_MAP_INPUT_RESOURCE 里注册句柄叫 registeredResource（偏移 16），偏移 8 的 inputResource 是头文件标了 "Deprecated. Do not use." 的旧字段；把句柄写进旧字段而让 registeredResource 保持 NULL，驱动只回 GENERIC(20)（DIRECTX 纹理）或 INVALID_PARAM(8)（CUDA 指针）。
pub const OFF_NV_ENC_MAP_INPUT_RESOURCE_inputResource: usize = 8;
pub const OFF_NV_ENC_MAP_INPUT_RESOURCE_registeredResource: usize = 16;
pub const OFF_NV_ENC_MAP_INPUT_RESOURCE_mappedResource: usize = 24;
pub const OFF_NV_ENC_MAP_INPUT_RESOURCE_mappedBufferFmt: usize = 32;
pub const SIZE_NV_ENC_CREATE_BITSTREAM_BUFFER: usize = 776;
pub const OFF_NV_ENC_CREATE_BITSTREAM_BUFFER_version: usize = 0;
pub const OFF_NV_ENC_CREATE_BITSTREAM_BUFFER_size: usize = 4;
pub const OFF_NV_ENC_CREATE_BITSTREAM_BUFFER_memoryHeap: usize = 8;
pub const OFF_NV_ENC_CREATE_BITSTREAM_BUFFER_bitstreamBuffer: usize = 16;
pub const OFF_NV_ENC_CREATE_BITSTREAM_BUFFER_bitstreamBufferPtr: usize = 24;
pub const SIZE_NV_ENC_LOCK_BITSTREAM: usize = 1544;
pub const OFF_NV_ENC_LOCK_BITSTREAM_version: usize = 0;
pub const OFF_NV_ENC_LOCK_BITSTREAM_outputBitstream: usize = 8;
pub const OFF_NV_ENC_LOCK_BITSTREAM_hwEncodeStatus: usize = 28;
pub const OFF_NV_ENC_LOCK_BITSTREAM_numSlices: usize = 32;
pub const OFF_NV_ENC_LOCK_BITSTREAM_bitstreamSizeInBytes: usize = 36;
pub const OFF_NV_ENC_LOCK_BITSTREAM_bitstreamBufferPtr: usize = 56;
pub const OFF_NV_ENC_LOCK_BITSTREAM_pictureType: usize = 64;
pub const OFF_NV_ENC_LOCK_BITSTREAM_outputTimeStamp: usize = 40;
pub const DEVICE_TYPE_CUDA: u32 = 1;
pub const DEVICE_TYPE_DIRECTX: u32 = 0;
pub const RESOURCE_TYPE_CUDA_DEVICE_PTR: u32 = 1;
/// `NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX`：把一张 D3D11 纹理直接注册给 NVENC。值就是 0（DIRECTX=0x0、CUDA_DEVICE_PTR=0x1、CUDA_ARRAY=0x2）；写成 2 等于把纹理按 CUDA Array 注册，驱动只回 NV_ENC_ERR_GENERIC(20)。
pub const RESOURCE_TYPE_DIRECTX: u32 = 0;
pub const MEMORY_HEAP_DEFAULT: u32 = 0;
pub const BUFFER_FMT_NV12: u32 = 1;
pub const BUFFER_FMT_ARGB: u32 = 16777216;
pub const BUFFER_USAGE_ANY: u32 = 0;
pub const PIC_FLAG_FORCEIDR: u32 = 2;
pub const PIC_FLAG_FORCEINTRA: u32 = 1;
pub const PIC_STRUCT_FRAME: u32 = 1;
pub const PIC_TYPE_I: u32 = 2;
pub const RC_MODE_CONSTQP: u32 = 0;
pub const RC_MODE_VBR: u32 = 1;
pub const RC_MODE_CBR: u32 = 2;
pub const FIELD_MODE_FRAME: u32 = 1;
pub const TUNING_ULTRA_LOW_LATENCY: u32 = 3;
pub const INFINITE_GOPLENGTH: u32 = 4294967295;
pub const ERR_SUCCESS: u32 = 0;
// —— 系统内存输入缓冲（NV_ENC_CREATE_INPUT_BUFFER / NV_ENC_LOCK_INPUT_BUFFER）—— 由 dump_input.c 用同一份 nv-codec-headers 13.0 生成；这条路线不经过 register/map 互操作，不受 D3D11 纹理与 CUDA 设备指针被驱动拒绝（status 20/23）的影响。
pub const SIZE_NV_ENC_CREATE_INPUT_BUFFER: usize = 776;
pub const OFF_NV_ENC_CREATE_INPUT_BUFFER_version: usize = 0;
pub const OFF_NV_ENC_CREATE_INPUT_BUFFER_width: usize = 4;
pub const OFF_NV_ENC_CREATE_INPUT_BUFFER_height: usize = 8;
pub const OFF_NV_ENC_CREATE_INPUT_BUFFER_memoryHeap: usize = 12;
pub const OFF_NV_ENC_CREATE_INPUT_BUFFER_bufferFmt: usize = 16;
pub const OFF_NV_ENC_CREATE_INPUT_BUFFER_inputBuffer: usize = 24;
pub const OFF_NV_ENC_CREATE_INPUT_BUFFER_pSysMemBuffer: usize = 32;
pub const SIZE_NV_ENC_LOCK_INPUT_BUFFER: usize = 1544;
pub const OFF_NV_ENC_LOCK_INPUT_BUFFER_version: usize = 0;
pub const OFF_NV_ENC_LOCK_INPUT_BUFFER_inputBuffer: usize = 8;
pub const OFF_NV_ENC_LOCK_INPUT_BUFFER_bufferDataPtr: usize = 16;
pub const OFF_NV_ENC_LOCK_INPUT_BUFFER_pitch: usize = 24;
/// nvEncCreateInputBuffer / DestroyInputBuffer / LockInputBuffer / UnlockInputBuffer 在 NV_ENCODE_API_FUNCTION_LIST 里的偏移（SIZE 2552 与既有常量一致）。
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncCreateInputBuffer: usize = 104;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncDestroyInputBuffer: usize = 112;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncLockInputBuffer: usize = 160;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnlockInputBuffer: usize = 168;
/// 两个结构的版本号（NVENCAPI_STRUCT_VERSION(2) / NVENCAPI_STRUCT_VERSION(1)）。
pub const VER_NV_ENC_CREATE_INPUT_BUFFER: u32 = 0x7002_000d;
pub const VER_NV_ENC_LOCK_INPUT_BUFFER: u32 = 0x7001_000d;

// —— 会话内重配置（NV_ENC_RECONFIGURE_PARAMS）—— 由 reconf.c 用同一份 13.0 头文件生成：码率在会话运行中就能改，不用重建编码器（重建会断流、丢关键帧）。resetEncoder / forceIDR / reserved 是紧邻的三个位域、合起来一个 u32，偏移 1808 = 8 + sizeof(NV_ENC_INITIALIZE_PARAMS)=1800（位域取不到 offsetof，这个偏移被打印的 sizeof/offset 交叉验证过）。
pub const SIZE_NV_ENC_RECONFIGURE_PARAMS: usize = 1816;
pub const OFF_NV_ENC_RECONFIGURE_PARAMS_version: usize = 0;
pub const OFF_NV_ENC_RECONFIGURE_PARAMS_reInitEncodeParams: usize = 8;
/// resetEncoder(1) | forceIDR(1) | reserved(30) 合成的那个 u32 的偏移。
pub const OFF_NV_ENC_RECONFIGURE_PARAMS_flags: usize = 1808;
pub const VER_RECONFIGURE_PARAMS: u32 = 0xf002_000d;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncReconfigureEncoder: usize = 264;

// ---- 异步编码（双缓冲重叠）补充常量 ---- 生成 layout.rs 时这些结构体还没用上；做重叠必须用到异步模式，而异步模式下 NV_ENC_PIC_PARAMS.completionEvent 必须是已注册的事件（不填就回 INVALID_PARAM，状态码 8）；数值由 offsetof 探针从 nvEncodeAPI.h 13.0 打印得到，与驱动版本无关。
pub const OFF_NV_ENC_PIC_PARAMS_completionEvent: usize = 56;
pub const SIZE_NV_ENC_EVENT_PARAMS: usize = 1544;
pub const OFF_NV_ENC_EVENT_PARAMS_version: usize = 0;
pub const OFF_NV_ENC_EVENT_PARAMS_completionEvent: usize = 8;
pub const VER_EVENT_PARAMS: u32 = 0x7002_000d;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncRegisterAsyncEvent: usize = 192;
pub const OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnregisterAsyncEvent: usize = 200;
