//! ICodecAPI 的最小调用封装（只覆盖 SetValue）：本 crate 未启用 Win32_System_Ole feature，而 COM vtable 布局由 ABI 固定，故按 IDL 声明顺序复刻 SetValue 之前的槽位。
//! 接口指针仍由 windows crate 的 ICodecAPI 持有，AddRef/Release 由它负责；所有参数都可选，设置失败只影响延迟/画质，调用方记日志后继续。

use windows::core::{Error, Interface, GUID, HRESULT};
use windows::Win32::Media::MediaFoundation::ICodecAPI;

/// VARENUM 的取值。
const VT_BOOL: u16 = 11;
const VT_UI4: u16 = 19;
const VARIANT_TRUE: i16 = -1;

/// 与 Windows VARIANT 二进制兼容的布局（24 字节，8 字节对齐）。
#[repr(C)]
struct Variant {
    vt: u16,
    _reserved: [u16; 3],
    value: VariantValue,
}

#[repr(C)]
union VariantValue {
    ul: u32,
    boolean: i16,
    /// 仅用于撑到真实 VARIANT 的大小（DECIMAL 为 16 字节）。
    _layout: [u64; 2],
}

impl Variant {
    fn from_u32(value: u32) -> Self {
        Self {
            vt: VT_UI4,
            _reserved: [0; 3],
            value: VariantValue { ul: value },
        }
    }

    fn from_bool(value: bool) -> Self {
        Self {
            vt: VT_BOOL,
            _reserved: [0; 3],
            value: VariantValue {
                boolean: if value { VARIANT_TRUE } else { 0 },
            },
        }
    }
}

/// ICodecAPI 的 vtable 前缀：IUnknown 3 个方法 + 7 个方法后才是 SetValue。
#[repr(C)]
struct CodecApiVtbl {
    _query_interface: usize,
    _add_ref: usize,
    _release: usize,
    _is_supported: usize,
    _is_modifiable: usize,
    _get_parameter_range: usize,
    _get_parameter_values: usize,
    _get_default_value: usize,
    _get_value: usize,
    set_value:
        unsafe extern "system" fn(*mut core::ffi::c_void, *const GUID, *const Variant) -> HRESULT,
}

fn set_value(api: &ICodecAPI, key: &GUID, value: &Variant) -> Result<(), Error> {
    // SAFETY: api 是有效的 COM 接口指针；COM 对象的首字段即 vtable 指针，
    // 本结构体的槽位顺序与 ICodecAPI 的 IDL 声明一致（IUnknown 3 个 + 7 个）。
    // key/value 均为栈上有效值，调用期间不会被释放。
    unsafe {
        let raw = Interface::as_raw(api);
        let vtbl = raw.cast::<*const CodecApiVtbl>().read();
        let hr = ((*vtbl).set_value)(raw, key, value);
        hr.ok()
    }
}

/// 以 VT_UI4 设置一个整数参数。
pub(crate) fn set_u32(api: &ICodecAPI, key: &GUID, value: u32) -> Result<(), Error> {
    set_value(api, key, &Variant::from_u32(value))
}

/// 以 VT_BOOL 设置一个布尔参数。
pub(crate) fn set_bool(api: &ICodecAPI, key: &GUID, value: bool) -> Result<(), Error> {
    set_value(api, key, &Variant::from_bool(value))
}
