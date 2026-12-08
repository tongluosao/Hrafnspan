//! JNI 胶水：把 Java 的 native 方法绑到 crate 里的 C ABI 上。
//!
//! 用 RegisterNatives 而不是依赖自动生成的符号名：手写 Java_com_hrafnspan_mobile_Native_xxx 一旦包名或类名改了就会在运行时 UnsatisfiedLinkError，
//! 而注册表在 JNI_OnLoad 里失败会立刻返回错误码。这里只做类型转换，业务逻辑全部在 crate 根里的 orm_* 函数，方便在桌面上单测。

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};

use jni::objects::{JByteArray, JByteBuffer, JClass, JIntArray, JObject, JString};
use jni::sys::{jboolean, jint, jintArray, jlong, jstring, JNI_VERSION_1_6};
use jni::{JNIEnv, JavaVM, NativeMethod};

use crate::OrSession;

/// 把一个 Rust 字符串转成 CString，失败（内嵌 NUL）返回 None。
fn to_cstring(s: &str) -> Option<CString> {
    CString::new(s).ok()
}

/// 从 Java String 取 Rust 字符串；null 返回 None。
fn opt_string(env: &mut JNIEnv, s: &JString) -> Option<String> {
    if s.is_null() {
        return None;
    }
    env.get_string(s).ok().map(|s| s.into())
}

extern "system" fn init_log(mut env: JNIEnv, _class: JClass, dir: JString) -> jint {
    let Some(dir) = opt_string(&mut env, &dir) else {
        return -1;
    };
    let Some(dir) = to_cstring(&dir) else {
        return -1;
    };
    crate::orm_init_log(dir.as_ptr())
}

/// 连接码候选的竞速策略（Java: `Native.setConnectRace`）。
///
/// 直接转发到 crate 根的 orm_set_connect_race：手机与桌面共用同一份实现与夹取规则，胶水层不写第二套参数校验。
extern "system" fn set_connect_race(
    _env: JNIEnv,
    _class: JClass,
    mode: jint,
    max_parallel: jint,
    stagger_ms: jint,
) -> jint {
    crate::orm_set_connect_race(mode, max_parallel, stagger_ms)
}

/// 中继/打洞设置（Java: `Native.setRelay`）：四个可空字符串（中继地址、房间名、STUN、备用 STUN），全 null 即关掉、回到纯直连。
///
/// 返回 0 成功、-1 参数不合法、-2 内部错误。
extern "system" fn set_relay(
    mut env: JNIEnv,
    _class: JClass,
    addr: JObject,
    room: JObject,
    stun: JObject,
    stun_alt: JObject,
) -> jint {
    let read = |env: &mut JNIEnv, s: &JObject| -> Option<Option<String>> {
        if s.is_null() {
            return Some(None);
        }
        // JObject -> JString 只能按引用取：JString 是对同一个句柄的视图，
        // 按值 From 需要拿走 JObject 的所有权，而这里只借到了它。
        let js = <&JString>::from(s);
        opt_string(env, js).map(|v| {
            let v = v.trim().to_string();
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        })
    };
    let (Some(addr), Some(room), Some(stun), Some(stun_alt)) = (
        read(&mut env, &addr),
        read(&mut env, &room),
        read(&mut env, &stun),
        read(&mut env, &stun_alt),
    ) else {
        return -1;
    };
    let owned: Vec<Option<std::ffi::CString>> = [addr, room, stun, stun_alt]
        .into_iter()
        .map(|s| s.and_then(|s| to_cstring(&s)))
        .collect();
    let ptr = |i: usize| {
        owned
            .get(i)
            .and_then(|o| o.as_ref())
            .map(|c| c.as_ptr())
            .unwrap_or(std::ptr::null())
    };
    unsafe { crate::orm_set_relay(ptr(0), ptr(1), ptr(2), ptr(3)) }
}

/// 中继鉴权 token（Java: `Native.setRelayAuth`）。空串/null 表示清掉。
extern "system" fn set_relay_auth(mut env: JNIEnv, _class: JClass, token: JObject) -> jint {
    if token.is_null() {
        return unsafe { crate::orm_set_relay_token(std::ptr::null()) };
    }
    let js = <&JString>::from(&token);
    let Some(text) = opt_string(&mut env, js) else {
        return -1;
    };
    let Some(text) = to_cstring(&text) else {
        return -1;
    };
    unsafe { crate::orm_set_relay_token(text.as_ptr()) }
}

/// 本机控制端身份公钥（Java: `Native.clientPublicKey`）。
extern "system" fn client_public_key(
    mut env: JNIEnv,
    _class: JClass,
    data_dir: JString,
    out: JByteBuffer,
) -> jint {
    let Some(dir) = opt_string(&mut env, &data_dir) else {
        return -1;
    };
    let Some(dir) = to_cstring(&dir) else {
        return -1;
    };
    let Ok(dst) = env.get_direct_buffer_address(&out) else {
        return -2;
    };
    let Ok(cap) = env.get_direct_buffer_capacity(&out) else {
        return -2;
    };
    unsafe { crate::orm_client_public_key(dir.as_ptr(), dst as *mut c_char, cap as c_int) }
}

/// 手填出口 IP（Java: `Native.setPunchExtra`）：逗号分隔的 IP（不带端口），空串表示清空。
///
/// 返回 0 成功、-1 参数不合法、-2 内部错误；校验全部在 crate 根的 orm_set_punch_extra 里做。
extern "system" fn set_physical_only(_env: JNIEnv, _class: JClass, on: jint) -> jint {
    crate::orm_set_physical_only(on)
}

extern "system" fn set_punch_only(_env: JNIEnv, _class: JClass, on: jint) -> jint {
    crate::orm_set_punch_only(on)
}

extern "system" fn set_punch_extra(mut env: JNIEnv, _class: JClass, csv: JObject) -> jint {
    if csv.is_null() {
        return unsafe { crate::orm_set_punch_extra(std::ptr::null()) };
    }
    let js = <&JString>::from(&csv);
    let Some(text) = opt_string(&mut env, js) else {
        return -1;
    };
    let Some(csv) = to_cstring(&text) else {
        return -1;
    };
    unsafe { crate::orm_set_punch_extra(csv.as_ptr()) }
}

/// 一次性 STUN 探测（Java: `Native.probeStun`）：返回 "ip:port"（本机在这台 STUN 上看到的公网映射），失败返回 null。
///
/// 超时 3 秒：设置页点一下要即时反馈，跨洋 STUN 也不该等更久。
extern "system" fn probe_stun(mut env: JNIEnv, _class: JClass, stun: JString) -> jstring {
    let Some(server) = opt_string(&mut env, &stun) else {
        return std::ptr::null_mut();
    };
    let server = server.trim();
    if server.is_empty() {
        return std::ptr::null_mut();
    }
    match crate::orm_probe_stun(server, std::time::Duration::from_secs(3)) {
        Ok(addr) => match env.new_string(addr.to_string()) {
            Ok(s) => s.into_raw(),
            Err(_) => std::ptr::null_mut(),
        },
        Err(e) => {
            tracing::warn!(error = %e, "STUN 探测失败");
            std::ptr::null_mut()
        }
    }
}

extern "system" fn session_new() -> jlong {
    crate::orm_session_new() as jlong
}

extern "system" fn connect(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    addr: JString,
    data_dir: JString,
    pair_code: JObject,
    fps: jint,
    kbps: jint,
    tls: jint,
) -> jint {
    let Some(addr) = opt_string(&mut env, &addr) else {
        return -2;
    };
    let Some(data_dir) = opt_string(&mut env, &data_dir) else {
        return -2;
    };
    let (Some(addr), Some(data_dir)) = (to_cstring(&addr), to_cstring(&data_dir)) else {
        return -2;
    };
    let pair = if pair_code.is_null() {
        None
    } else {
        let pair_str = JString::from(pair_code);
        let text = opt_string(&mut env, &pair_str);
        match text.and_then(|t| to_cstring(&t)) {
            Some(c) => Some(c),
            // 传了配对码但取不出来：宁可报错，也不要悄悄按免码连接。
            None => return -2,
        }
    };
    let pair_ptr = pair
        .as_ref()
        .map(|c| c.as_ptr())
        .unwrap_or(std::ptr::null());
    unsafe {
        crate::orm_connect(
            handle as *mut OrSession,
            addr.as_ptr(),
            data_dir.as_ptr(),
            pair_ptr,
            fps,
            kbps,
            tls,
        )
    }
}

extern "system" fn connect_code(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    text: JString,
    addr_hint: JString,
    data_dir: JString,
    pair_code: JObject,
    fps: jint,
    kbps: jint,
    tls: jint,
) -> jint {
    let Some(text) = opt_string(&mut env, &text) else {
        return -2;
    };
    let Some(data_dir) = opt_string(&mut env, &data_dir) else {
        return -2;
    };
    let (Some(text), Some(data_dir)) = (to_cstring(&text), to_cstring(&data_dir)) else {
        return -2;
    };
    // 提示地址可以为空串（没有从设备列表进来时）。
    let hint = opt_string(&mut env, &addr_hint).unwrap_or_default();
    let hint = to_cstring(&hint).unwrap_or_default();
    let pair = if pair_code.is_null() {
        None
    } else {
        let pair_str = JString::from(pair_code);
        let text = opt_string(&mut env, &pair_str);
        match text.and_then(|t| to_cstring(&t)) {
            Some(c) => Some(c),
            None => return -2,
        }
    };
    let pair_ptr = pair
        .as_ref()
        .map(|c| c.as_ptr())
        .unwrap_or(std::ptr::null());
    unsafe {
        crate::orm_connect_code(
            handle as *mut OrSession,
            text.as_ptr(),
            hint.as_ptr(),
            data_dir.as_ptr(),
            pair_ptr,
            fps,
            kbps,
            tls,
        )
    }
}

extern "system" fn set_presence(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    server: JString,
    trust: JString,
) -> jint {
    let server = opt_string(&mut env, &server).and_then(|value| to_cstring(&value));
    let trust = opt_string(&mut env, &trust).and_then(|value| to_cstring(&value));
    let (Some(server), Some(trust)) = (server, trust) else {
        return -2;
    };
    unsafe { crate::orm_set_presence(handle as *mut OrSession, server.as_ptr(), trust.as_ptr()) }
}

extern "system" fn revoke_saved_pairing(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    addr: JString,
    dir: JString,
    trust: JString,
    id: jint,
) -> jint {
    let addr = opt_string(&mut env, &addr).and_then(|s| to_cstring(&s));
    let dir = opt_string(&mut env, &dir).and_then(|s| to_cstring(&s));
    let trust = opt_string(&mut env, &trust).and_then(|s| to_cstring(&s));
    let (Some(addr), Some(dir), Some(trust)) = (addr, dir, trust) else {
        return -2;
    };
    if id <= 0 {
        return -2;
    }
    unsafe {
        crate::orm_revoke_saved_pairing(
            handle as *mut OrSession,
            addr.as_ptr(),
            dir.as_ptr(),
            trust.as_ptr(),
            id as u32,
        )
    }
}

extern "system" fn peer_presence_trust(env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    host_text(env, |out, cap| unsafe {
        crate::orm_peer_presence_trust(handle as *mut OrSession, out.cast(), cap)
    })
}

extern "system" fn poll_frame(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    buf: JByteBuffer,
    timeout_ms: jint,
    flags: JIntArray,
) -> jint {
    let Ok(dst) = env.get_direct_buffer_address(&buf) else {
        return -2;
    };
    let Ok(cap) = env.get_direct_buffer_capacity(&buf) else {
        return -2;
    };
    let mut out_flags: jint = 0;
    let n = unsafe {
        crate::orm_poll_frame(
            handle as *mut OrSession,
            dst,
            cap as jint,
            timeout_ms,
            &mut out_flags,
        )
    };
    if n > 0 {
        let _ = env.set_int_array_region(&flags, 0, &[out_flags]);
    }
    n
}

extern "system" fn send_input(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    kind: jint,
    a: jint,
    b: jint,
    c: jint,
) -> jint {
    unsafe { crate::orm_send_input(handle as *mut OrSession, kind, a, b, c) }
}

/// 原始触摸：把 Kotlin 侧打好的定长触点直接缓冲区交给 Rust。
///
/// 形状与 pollFrame/micWrite 一致（JLjava/nio/ByteBuffer;II）：直接缓冲区本来就是一块原生内存，不需要先摊成 Java 数组再拷一遍。
extern "system" fn send_touch(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    points: JByteBuffer,
    len: jint,
    phase: jint,
) -> jint {
    if len < 0 || !(0..=255).contains(&phase) {
        return -2;
    }
    // len == 0 合法（End/Cancel 可以不带触点），此时连缓冲区都不碰。
    let mut ptr = std::ptr::null();
    if len > 0 {
        match env.get_direct_buffer_address(&points) {
            Ok(p) if !p.is_null() => ptr = p as *const u8,
            _ => return -2,
        }
        if env.get_direct_buffer_capacity(&points).unwrap_or(0) < len as usize {
            return -2;
        }
    }
    unsafe { crate::orm_send_touch(handle as *mut OrSession, phase as u8, ptr, len) }
}

/// 手写笔：字段逐个过 FFI（单笔事件不值得再打一份缓冲）。
///
/// 这里只做宽度饱和（jint → u16/i16 的窄化不能让负值绕回大正数）；协议区间（压感 1024 / 倾斜 ±90° / 旋转 360）由 Rust 侧统一收敛。
#[allow(clippy::too_many_arguments)]
extern "system" fn send_pen(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    phase: jint,
    x: jint,
    y: jint,
    pressure: jint,
    tilt_x: jint,
    tilt_y: jint,
    rotation: jint,
    flags: jint,
) -> jint {
    if !(0..=255).contains(&phase) {
        return -2;
    }
    unsafe {
        crate::orm_send_pen(
            handle as *mut OrSession,
            phase as u8,
            x,
            y,
            pressure.clamp(0, u16::MAX as jint) as u16,
            tilt_x.clamp(i16::MIN as jint, i16::MAX as jint) as i16,
            tilt_y.clamp(i16::MIN as jint, i16::MAX as jint) as i16,
            rotation.clamp(0, u16::MAX as jint) as u16,
            (flags & 0xFF) as u8,
        )
    }
}

extern "system" fn send_text(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    text: JString,
) -> jint {
    let Ok(text) = env.get_string(&text) else {
        return -2;
    };
    let mut bytes = text.to_string_lossy().into_owned().into_bytes();
    bytes.push(0);
    unsafe { crate::orm_send_text(handle as *mut OrSession, bytes.as_ptr() as *const c_char) }
}

extern "system" fn send_file(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    path: JString,
    dir: JString,
) -> jint {
    let Some(path) = opt_string(&mut env, &path) else {
        return -2;
    };
    let dir = opt_string(&mut env, &dir).unwrap_or_default();
    let mut p = path.into_bytes();
    p.push(0);
    let mut d = dir.into_bytes();
    d.push(0);
    unsafe {
        crate::orm_send_file(
            handle as *mut OrSession,
            p.as_ptr() as *const c_char,
            d.as_ptr() as *const c_char,
        )
    }
}

extern "system" fn send_file_tree(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    path: JString,
    dir: JString,
) -> jint {
    let Some(path) = opt_string(&mut env, &path) else {
        return -2;
    };
    let dir = opt_string(&mut env, &dir).unwrap_or_default();
    let mut p = path.into_bytes();
    p.push(0);
    let mut d = dir.into_bytes();
    d.push(0);
    unsafe {
        crate::orm_send_file_tree(
            handle as *mut OrSession,
            p.as_ptr() as *const c_char,
            d.as_ptr() as *const c_char,
        )
    }
}

extern "system" fn request_pull(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    path: JString,
) -> jint {
    let Some(path) = opt_string(&mut env, &path) else {
        return -2;
    };
    let mut p = path.into_bytes();
    p.push(0);
    unsafe { crate::orm_request_pull(handle as *mut OrSession, p.as_ptr() as *const c_char) }
}

extern "system" fn transfer_state(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jni::sys::jstring {
    let mut buf = [0u8; 512];
    let n = unsafe {
        crate::orm_transfer_state(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut c_char,
            buf.len() as jint,
        )
    };
    if n <= 0 {
        return std::ptr::null_mut();
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).to_string();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn recv_state(mut env: JNIEnv, _class: JClass, handle: jlong) -> jni::sys::jstring {
    // 一行里有落盘路径，512 字节在极长的中文路径上可能被截断；给两倍余量。
    let mut buf = [0u8; 1024];
    let n = unsafe {
        crate::orm_recv_state(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut c_char,
            buf.len() as jint,
        )
    };
    if n <= 0 {
        return std::ptr::null_mut();
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).to_string();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn request_keyframe(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_request_keyframe(handle as *mut OrSession) }
}

extern "system" fn set_bitrate(_env: JNIEnv, _class: JClass, handle: jlong, kbps: jint) -> jint {
    unsafe { crate::orm_send_bitrate(handle as *mut OrSession, kbps) }
}

extern "system" fn set_fps(_env: JNIEnv, _class: JClass, handle: jlong, fps: jint) -> jint {
    unsafe { crate::orm_send_fps(handle as *mut OrSession, fps) }
}

extern "system" fn set_codec(_env: JNIEnv, _class: JClass, handle: jlong, codec: jint) -> jint {
    unsafe { crate::orm_set_codec(handle as *mut OrSession, codec) }
}

extern "system" fn get_codec(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_get_codec(handle as *mut OrSession) }
}

extern "system" fn codec_caps(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_codec_caps(handle as *mut OrSession) }
}

extern "system" fn outputs(mut env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    // 先问一次需要多少字节（-3 表示列表还没到），再按实际长度分配。
    const CAP: usize = 4096;
    let mut buf = vec![0u8; CAP];
    let n = unsafe {
        crate::orm_outputs(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut c_char,
            CAP as c_int,
        )
    };
    if n <= 0 {
        // 没有列表时给空串而不是 null，Java 侧不用判空。
        return match env.new_string("") {
            Ok(s) => s.into_raw(),
            Err(_) => std::ptr::null_mut(),
        };
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn cursor_state(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    known: jint,
    cached: jboolean,
) -> jintArray {
    let Some(session) = (unsafe { (handle as *const OrSession).as_ref() }) else {
        return std::ptr::null_mut();
    };
    let cursor = session
        .shared
        .cursor
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut values = vec![i32::from(cursor.visible), cursor.x, cursor.y, 0, 0, 0, 0, 0];
    if let Some(shape) = cursor.shape.as_ref() {
        values[3..8].copy_from_slice(&[
            shape.id as i32,
            i32::from(shape.width),
            i32::from(shape.height),
            i32::from(shape.hotspot_x),
            i32::from(shape.hotspot_y),
        ]);
        if cached == 0 || known != shape.id as i32 {
            values.extend(
                shape
                    .bgra
                    .chunks_exact(4)
                    .map(|pixel| i32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]])),
            );
        }
    }
    drop(cursor);
    let Ok(array) = env.new_int_array(values.len() as i32) else {
        return std::ptr::null_mut();
    };
    if env.set_int_array_region(&array, 0, &values).is_err() {
        return std::ptr::null_mut();
    }
    array.into_raw()
}

extern "system" fn offline_return(env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    let mut buffer = [0u8; 1601];
    let n = unsafe {
        crate::orm_offline_return(
            handle as *mut OrSession,
            buffer.as_mut_ptr().cast(),
            buffer.len() as i32,
        )
    };
    let text = if n > 0 {
        String::from_utf8_lossy(&buffer[..n as usize]).into_owned()
    } else {
        String::new()
    };
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

extern "system" fn connected_target(env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    let mut buffer = [0u8; 256];
    let n = unsafe {
        crate::orm_connected_target(
            handle as *mut OrSession,
            buffer.as_mut_ptr().cast(),
            buffer.len() as i32,
        )
    };
    let text = if n > 0 {
        String::from_utf8_lossy(&buffer[..n as usize]).into_owned()
    } else {
        String::new()
    };
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

extern "system" fn windows_sessions(env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    let mut buffer = vec![0u8; 128 * 1024];
    let n = unsafe {
        crate::orm_windows_sessions(
            handle as *mut OrSession,
            buffer.as_mut_ptr().cast(),
            buffer.len() as i32,
        )
    };
    let text = if n > 0 {
        String::from_utf8_lossy(&buffer[..n as usize]).into_owned()
    } else {
        String::new()
    };
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

extern "system" fn select_windows_session(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    request: jlong,
    target: JString,
) -> jint {
    let Ok(request) = u32::try_from(request) else {
        return -2;
    };
    let Some(target) = opt_string(&mut env, &target)
        .filter(|target| target.len() <= 512)
        .and_then(|target| to_cstring(&target))
    else {
        return -2;
    };
    unsafe { crate::orm_select_windows_session(handle as *mut OrSession, request, target.as_ptr()) }
}

extern "system" fn auto_reconnect(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    enabled: jint,
) -> jint {
    unsafe { crate::orm_set_auto_reconnect(handle as *mut OrSession, enabled) }
}

extern "system" fn session_active(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_session_active(handle as *mut OrSession) }
}

extern "system" fn set_output(_env: JNIEnv, _class: JClass, handle: jlong, index: jint) -> jint {
    unsafe { crate::orm_set_output(handle as *mut OrSession, index) }
}

/// 局域网发现：阻塞最多 timeoutMs 毫秒（Java 侧必须放在工作线程）。
///
/// 失败时返回空串而不是抛异常：扫描失败（端口占用/防火墙）和「真的没有设备」在界面上是同一种结果。
extern "system" fn discover(mut env: JNIEnv, _class: JClass, timeout_ms: jint) -> jstring {
    let text = crate::discover_text(timeout_ms).unwrap_or_default();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// 解析连接码（Java 侧 UI 线程直接调：纯解析 + 查一次重放缓存，不碰网络）。
///
/// 返回 JSON 字符串；参数非法或缓冲不够时返回空串，调用方按「解析失败」处理。
extern "system" fn linkcode_parse(mut env: JNIEnv, _class: JClass, text: JString) -> jstring {
    let empty = |env: &mut JNIEnv| match env.new_string("") {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    };
    let Some(raw) = env.get_string(&text).ok() else {
        return empty(&mut env);
    };
    let raw: String = raw.into();
    // 连接码上限 160 字符，4 KB 的 JSON 缓冲绰绰有余（错误文案也就几十字节）。
    const CAP: usize = 4 * 1024;
    let mut buf = vec![0u8; CAP];
    let c_text = match std::ffi::CString::new(raw) {
        Ok(c) => c,
        Err(_) => return empty(&mut env),
    };
    let n = unsafe {
        crate::orm_linkcode_parse(
            c_text.as_ptr(),
            buf.as_mut_ptr() as *mut c_char,
            CAP as c_int,
        )
    };
    if n <= 0 {
        return empty(&mut env);
    }
    let json = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
    match env.new_string(json) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// 取当前会话对端设备的公钥指纹（握手后才非空，16 位小写十六进制）。
///
/// 还没握手完成时返回空串：Java 侧按「不可校验」处理（断开且不落信任），绝不能用空串冒充「已信任」。
extern "system" fn peer_fingerprint(mut env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    // 16 位 hex + NUL，64 字节绰绰有余。
    const CAP: usize = 64;
    let mut buf = vec![0u8; CAP];
    let n = unsafe {
        crate::orm_peer_fingerprint(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut c_char,
            CAP as c_int,
        )
    };
    if n <= 0 {
        return match env.new_string("") {
            Ok(s) => s.into_raw(),
            Err(_) => std::ptr::null_mut(),
        };
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// 取对端自报的设备名（握手后才非空；空串 = 对端没给名字，按「回落地址」处理）。
///
/// 可能含中文、最长 64 字符（agent 侧已截断），UTF-8 最多 256 字节；缓冲开 512 字节保证不会把多字节字符劈成两半。
extern "system" fn peer_device_name(mut env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    const CAP: usize = 512;
    let mut buf = vec![0u8; CAP];
    let n = unsafe {
        crate::orm_peer_device_name(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut c_char,
            CAP as c_int,
        )
    };
    if n <= 0 {
        return match env.new_string("") {
            Ok(s) => s.into_raw(),
            Err(_) => std::ptr::null_mut(),
        };
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn display_mode_reply(env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    let reply = unsafe { (handle as *const OrSession).as_ref() }.and_then(|session| {
        session
            .shared
            .display_mode_reply
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    });
    let text = reply
        .and_then(|reply| serde_json::to_string(&reply).ok())
        .unwrap_or_default();
    env.new_string(text)
        .map(|string| string.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

extern "system" fn management_reply(mut env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    // 一块屏可以报几百个模式，16 KB 够放（每行约 20 字节）。
    const CAP: usize = 16 * 1024;
    let mut buf = vec![0u8; CAP];
    let n = unsafe {
        crate::orm_management_reply(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut c_char,
            CAP as c_int,
        )
    };
    if n <= 0 {
        return match env.new_string("") {
            Ok(s) => s.into_raw(),
            Err(_) => std::ptr::null_mut(),
        };
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn manage(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    id: jint,
    output: jint,
    percent: jint,
) -> jint {
    unsafe { crate::orm_manage(handle as *mut OrSession, id as u32, output, percent) }
}

extern "system" fn display_modes(mut env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    // 一块屏可以报几百个模式，16 KB 够放（每行约 20 字节）。
    const CAP: usize = 16 * 1024;
    let mut buf = vec![0u8; CAP];
    let n = unsafe {
        crate::orm_display_modes(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut c_char,
            CAP as c_int,
        )
    };
    if n <= 0 {
        return match env.new_string("") {
            Ok(s) => s.into_raw(),
            Err(_) => std::ptr::null_mut(),
        };
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn start_record(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    path: JString,
) -> jint {
    let Some(path) = opt_string(&mut env, &path) else {
        return -2;
    };
    let mut p = path.into_bytes();
    p.push(0);
    unsafe { crate::orm_start_record(handle as *mut OrSession, p.as_ptr() as *const c_char) }
}

extern "system" fn stop_record(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_stop_record(handle as *mut OrSession) }
}

/// 录制状态 `active|path|bytes|err`；没有会话时返回空串（Java 侧不判空）。
extern "system" fn record_state(mut env: JNIEnv, _class: JClass, handle: jlong) -> jstring {
    // 路径最长 1 KB，加上字节数与错误文本，2 KB 足够。
    const CAP: usize = 2048;
    let mut buf = vec![0u8; CAP];
    let n = unsafe {
        crate::orm_record_state(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut c_char,
            CAP as c_int,
        )
    };
    if n <= 0 {
        return match env.new_string("") {
            Ok(s) => s.into_raw(),
            Err(_) => std::ptr::null_mut(),
        };
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn request_modes(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_request_modes(handle as *mut OrSession) }
}

extern "system" fn set_display_mode(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    output: jint,
    width: jint,
    height: jint,
    refresh: jint,
) -> jint {
    unsafe { crate::orm_set_display_mode(handle as *mut OrSession, output, width, height, refresh) }
}

extern "system" fn can_set_display_mode(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_can_set_display_mode(handle as *mut OrSession) }
}

extern "system" fn request_display_mode(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    output: jint,
    width: jint,
    height: jint,
    refresh: jint,
) -> jint {
    unsafe {
        crate::orm_request_display_mode(handle as *mut OrSession, output, width, height, refresh)
    }
}

extern "system" fn stats(env: JNIEnv, _class: JClass, handle: jlong, out: JByteBuffer) -> jint {
    let Ok(dst) = env.get_direct_buffer_address(&out) else {
        return -2;
    };
    let Ok(cap) = env.get_direct_buffer_capacity(&out) else {
        return -2;
    };
    if cap < std::mem::size_of::<crate::OrStats>() {
        return -2;
    }
    unsafe { crate::orm_stats(handle as *mut OrSession, dst as *mut crate::OrStats) }
}

extern "system" fn rtt_ms(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_rtt_ms(handle as *mut OrSession) }
}

extern "system" fn last_error(env: JNIEnv, _class: JClass, handle: jlong) -> jni::sys::jstring {
    let mut buf = [0u8; 512];
    let n = unsafe {
        crate::orm_last_error(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut std::os::raw::c_char,
            buf.len() as jint,
        )
    };
    if n <= 0 {
        return std::ptr::null_mut();
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).to_string();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn session_stage(env: JNIEnv, _class: JClass, handle: jlong) -> jni::sys::jstring {
    // 512 字节足够：八个字段里最长的 detail 也只有几个汉字。
    let mut buf = [0u8; 512];
    let n = unsafe {
        crate::orm_session_stage(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut std::os::raw::c_char,
            buf.len() as jint,
        )
    };
    if n <= 0 {
        return std::ptr::null_mut();
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).to_string();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn stats_text(env: JNIEnv, _class: JClass, handle: jlong) -> jni::sys::jstring {
    // Includes encoder ACK, capture state and IPv6 peer address. 128 bytes
    // silently cut off the trailing fields (or even changed 30 fps into 3).
    let mut buf = [0u8; 1024];
    let n = unsafe {
        crate::orm_stats_text(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut std::os::raw::c_char,
            buf.len() as jint,
        )
    };
    if n <= 0 {
        return std::ptr::null_mut();
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).to_string();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn send_clipboard(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    text: JString,
) -> jint {
    let Ok(text) = env.get_string(&text) else {
        return -2;
    };
    let mut bytes = text.to_string_lossy().into_owned().into_bytes();
    bytes.push(0);
    unsafe { crate::orm_send_clipboard(handle as *mut OrSession, bytes.as_ptr() as *const c_char) }
}

extern "system" fn take_clipboard(env: JNIEnv, _class: JClass, handle: jlong) -> jni::sys::jstring {
    // 上限 1 MiB，用堆缓冲：栈上开 1 MiB 会直接撑爆 Android 的默认栈。
    let mut buf = vec![0u8; (1 << 21) + 1];
    let n = unsafe {
        crate::orm_take_clipboard(
            handle as *mut OrSession,
            buf.as_mut_ptr() as *mut c_char,
            buf.len() as jint,
        )
    };
    if n <= 0 {
        return std::ptr::null_mut();
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).to_string();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn audio_format(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    out: JIntArray,
) -> jint {
    if env.get_array_length(&out).unwrap_or(0) < 2 {
        return -2;
    }
    let mut buf = [0i32; 2];
    let rc = unsafe { crate::orm_audio_format(handle as *mut OrSession, buf.as_mut_ptr()) };
    if rc == 1 {
        let _ = env.set_int_array_region(&out, 0, &buf);
    }
    rc
}

/// 把 PCM 直接写进 Java 的 DirectByteBuffer。
///
/// 不用 short[]：部分 ART 版本上 RegisterNatives 认不出 (J[SI)I，而直接缓冲区的签名 (JLjava/nio/ByteBuffer;I)I 是 pollFrame 已经在用的形状，注册稳定。
extern "system" fn audio_poll(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    out: JByteBuffer,
    cap_samples: jint,
) -> jint {
    if cap_samples <= 0 || out.is_null() {
        return -2;
    }
    let dst = match env.get_direct_buffer_address(&out) {
        Ok(p) if !p.is_null() => p as *mut i16,
        _ => return -2,
    };
    let bytes = env.get_direct_buffer_capacity(&out).unwrap_or(0);
    if bytes < (cap_samples as usize) * 2 {
        return -2;
    }
    unsafe { crate::orm_audio_poll(handle as *mut OrSession, dst, cap_samples) }
}

extern "system" fn audio_stats(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    out: JIntArray,
) -> jint {
    if env.get_array_length(&out).unwrap_or(0) < 3 {
        return -2;
    }
    let mut buf = [0i32; 3];
    let rc = unsafe { crate::orm_audio_stats(handle as *mut OrSession, buf.as_mut_ptr()) };
    if rc == 1 {
        let _ = env.set_int_array_region(&out, 0, &buf);
    }
    rc
}

/// 把麦克风 PCM 从 Java 的直接缓冲区搬进 Rust（上行语音）。
///
/// 与 audioPoll 对称：都用 DirectByteBuffer，避开 `[S` 在部分 ART 上的注册问题。
extern "system" fn mic_write(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    pcm: JByteBuffer,
    samples: jint,
) -> jint {
    if samples <= 0 || pcm.is_null() {
        return -2;
    }
    let src = match env.get_direct_buffer_address(&pcm) {
        Ok(p) if !p.is_null() => p as *const i16,
        _ => return -2,
    };
    let bytes = env.get_direct_buffer_capacity(&pcm).unwrap_or(0);
    if bytes < (samples as usize) * 2 {
        return -2;
    }
    unsafe { crate::orm_mic_write(handle as *mut OrSession, src, samples) }
}

extern "system" fn mic_stats(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    out: JIntArray,
) -> jint {
    if env.get_array_length(&out).unwrap_or(0) < 2 {
        return -2;
    }
    let mut buf = [0i32; 2];
    let rc = unsafe { crate::orm_mic_stats(handle as *mut OrSession, buf.as_mut_ptr()) };
    if rc == 1 {
        let _ = env.set_int_array_region(&out, 0, &buf);
    }
    rc
}

/// 发送剪贴板图片：Java 侧已经把 Bitmap 转成自上而下 BGRA 的直接缓冲区。
///
/// 宽高单独传而不是从缓冲长度推：`w*h*4` 只是恰好能验算，真正的语义由调用方给。
extern "system" fn send_clipboard_image(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    width: jint,
    height: jint,
    bgra: JByteBuffer,
    len: jint,
) -> jint {
    if bgra.is_null() || len <= 0 {
        return -2;
    }
    let src = match env.get_direct_buffer_address(&bgra) {
        Ok(p) if !p.is_null() => p,
        _ => return -2,
    };
    let cap = env.get_direct_buffer_capacity(&bgra).unwrap_or(0);
    if cap < len as usize {
        return -2;
    }
    unsafe { crate::orm_send_clipboard_image(handle as *mut OrSession, width, height, src, len) }
}

/// 取走对端推来的剪贴板图片，写进 Java 的直接缓冲区；返回字节数，0 表示没有新图。
///
/// `dims` 是长度 2 的 int[]，成功时写宽高（Java 侧据此新建 Bitmap）。
///
/// 待处理剪贴板图片的字节数（0 表示没有，-1 会话为空）。
extern "system" fn clipboard_image_size(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_clipboard_image_size(handle as *mut OrSession) }
}

extern "system" fn take_clipboard_image(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    out: JByteBuffer,
    dims: JIntArray,
) -> jint {
    if out.is_null() || env.get_array_length(&dims).unwrap_or(0) < 2 {
        return -3;
    }
    let dst = match env.get_direct_buffer_address(&out) {
        Ok(p) if !p.is_null() => p,
        _ => return -3,
    };
    let cap = env.get_direct_buffer_capacity(&out).unwrap_or(0);
    let mut dim = [0i32; 2];
    let n = unsafe {
        crate::orm_take_clipboard_image(
            handle as *mut OrSession,
            dst,
            cap as jint,
            dim.as_mut_ptr(),
        )
    };
    if n > 0 {
        let _ = env.set_int_array_region(&dims, 0, &dim);
    }
    n
}

extern "system" fn stop(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::orm_stop(handle as *mut OrSession) }
}

extern "system" fn free(_env: JNIEnv, _class: JClass, handle: jlong) {
    unsafe { crate::orm_free(handle as *mut OrSession) }
}

// ---- 被控端（安卓当 host）----

extern "system" fn host_new() -> jlong {
    crate::host::orm_host_new() as jlong
}

#[allow(clippy::too_many_arguments)]
extern "system" fn host_start(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    port: jint,
    width: jint,
    height: jint,
    fps: jint,
    kbps: jint,
    pair_code: JObject,
    data_dir: JString,
    no_auth: jni::sys::jboolean,
) -> jint {
    let Some(data_dir) = opt_string(&mut env, &data_dir) else {
        return -2;
    };
    let Some(data_dir) = to_cstring(&data_dir) else {
        return -2;
    };
    // 配对码允许为空（null/空串都由 Rust 侧自动生成八位码），但传了就必须能取出来。
    let pair = if pair_code.is_null() {
        None
    } else {
        let pair_str = JString::from(pair_code);
        match opt_string(&mut env, &pair_str) {
            Some(text) => Some(to_cstring(&text).unwrap_or_default()),
            None => return -2,
        }
    };
    let pair_ptr = pair
        .as_ref()
        .map(|c| c.as_ptr())
        .unwrap_or(std::ptr::null());
    unsafe {
        crate::host::orm_host_start(
            handle as *mut crate::host::HostSession,
            port,
            width,
            height,
            fps,
            kbps,
            pair_ptr,
            data_dir.as_ptr(),
            i32::from(no_auth != 0),
        )
    }
}

extern "system" fn host_push_frame(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    buf: JByteBuffer,
    len: jint,
    keyframe: jni::sys::jboolean,
    pts_us: jlong,
) -> jint {
    if len <= 0 {
        return -3;
    }
    let Ok(dst) = env.get_direct_buffer_address(&buf) else {
        return -3;
    };
    let Ok(cap) = env.get_direct_buffer_capacity(&buf) else {
        return -3;
    };
    if (len as usize) > cap {
        return -3;
    }
    unsafe {
        crate::host::orm_host_push_frame(
            handle as *mut crate::host::HostSession,
            dst,
            len,
            i32::from(keyframe != 0),
            pts_us,
        )
    }
}

extern "system" fn host_poll_input(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    out: JIntArray,
) -> jint {
    if env.get_array_length(&out).unwrap_or(0) < 4 {
        return -1;
    }
    let mut slot = [0i32; 4];
    let n = unsafe {
        crate::host::orm_host_poll_input(handle as *mut crate::host::HostSession, slot.as_mut_ptr())
    };
    if n == 1 {
        let _ = env.set_int_array_region(&out, 0, &slot);
    }
    n
}

extern "system" fn host_take_keyframe_request(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::host::orm_host_take_keyframe_request(handle as *mut crate::host::HostSession) }
}

extern "system" fn host_force_keyframe(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::host::orm_host_force_keyframe(handle as *mut crate::host::HostSession) }
}

extern "system" fn host_send_notice(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    level: jint,
    code: jint,
    text: JString,
) -> jint {
    let Some(text) = opt_string(&mut env, &text) else {
        return -2;
    };
    let Some(text) = to_cstring(&text) else {
        return -2;
    };
    unsafe {
        crate::host::orm_host_send_notice(
            handle as *mut crate::host::HostSession,
            level,
            code,
            text.as_ptr(),
        )
    }
}

extern "system" fn host_stats(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    out: JByteBuffer,
) -> jint {
    let Ok(dst) = env.get_direct_buffer_address(&out) else {
        return -2;
    };
    let Ok(cap) = env.get_direct_buffer_capacity(&out) else {
        return -2;
    };
    if cap < std::mem::size_of::<crate::host::HostStats>() {
        return -2;
    }
    unsafe {
        crate::host::orm_host_stats(
            handle as *mut crate::host::HostSession,
            dst as *mut crate::host::HostStats,
        )
    }
}

/// 把 Rust 侧的定长文本读进 Java String；没有内容返回 null。
///
/// 用闭包而不是函数指针：三个调用点都要带上 handle，捕获后就不再是 fn 指针了。
fn host_text(env: JNIEnv, reader: impl FnOnce(*mut u8, jint) -> jint) -> jni::sys::jstring {
    let mut buf = [0u8; 512];
    let n = reader(buf.as_mut_ptr(), buf.len() as jint);
    if n <= 0 {
        return std::ptr::null_mut();
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).to_string();
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

extern "system" fn host_pair_code(env: JNIEnv, _class: JClass, handle: jlong) -> jni::sys::jstring {
    host_text(env, |p, cap| unsafe {
        crate::host::orm_host_pair_code(
            handle as *mut crate::host::HostSession,
            p as *mut c_char,
            cap,
        )
    })
}

extern "system" fn host_last_input(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jni::sys::jstring {
    host_text(env, |p, cap| unsafe {
        crate::host::orm_host_last_input(
            handle as *mut crate::host::HostSession,
            p as *mut c_char,
            cap,
        )
    })
}

extern "system" fn host_last_error(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jni::sys::jstring {
    host_text(env, |p, cap| unsafe {
        crate::host::orm_host_last_error(
            handle as *mut crate::host::HostSession,
            p as *mut c_char,
            cap,
        )
    })
}

extern "system" fn host_stop(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    unsafe { crate::host::orm_host_stop(handle as *mut crate::host::HostSession) }
}

extern "system" fn host_free(_env: JNIEnv, _class: JClass, handle: jlong) {
    unsafe { crate::host::orm_host_free(handle as *mut crate::host::HostSession) }
}

type PendingUdp = (std::time::Instant, std::net::UdpSocket);
static ACCOUNT_UDP: std::sync::Mutex<Option<(i64, PendingUdp)>> = std::sync::Mutex::new(None);
static NEXT_ACCOUNT_UDP: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

extern "system" fn prepare_account_udp(
    mut env: JNIEnv,
    _class: JClass,
    stun: JString,
    stun_alt: JString,
    extra: JString,
    public_only: jni::sys::jboolean,
    physical_only: jni::sys::jboolean,
) -> jstring {
    let stun = opt_string(&mut env, &stun).unwrap_or_default();
    let stun_alt = opt_string(&mut env, &stun_alt);
    let extra = opt_string(&mut env, &extra).unwrap_or_default();
    let extra = hrafnspan_punch::parse_extra_list(&extra).unwrap_or_default();
    let local = hrafnspan_discovery::local_ipv4_addrs()
        .into_iter()
        .map(std::net::IpAddr::V4);
    let Ok((socket, mut candidates)) = hrafnspan_punch::invitation::account_socket(
        &stun,
        stun_alt.as_deref(),
        physical_only != 0,
        local,
        &extra,
    ) else {
        return std::ptr::null_mut();
    };
    if public_only != 0 {
        candidates.retain(|addr| hrafnspan_client::offline::is_public_candidate(addr.ip()));
    }
    if candidates.is_empty() {
        return std::ptr::null_mut();
    }
    let id = NEXT_ACCOUNT_UDP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let addresses = candidates
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Ok(result) = env.new_string(format!("{id}\n{addresses}")) else {
        return std::ptr::null_mut();
    };
    *ACCOUNT_UDP
        .lock()
        .unwrap_or_else(|error| error.into_inner()) =
        Some((id, (std::time::Instant::now(), socket)));
    result.into_raw()
}

extern "system" fn set_account_udp(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    id: jlong,
    session_id: JString,
    answer: JString,
    device: JString,
    peer_key: JString,
    direct_addr: JString,
) -> jboolean {
    let values = (
        opt_string(&mut env, &session_id),
        opt_string(&mut env, &answer),
        opt_string(&mut env, &device),
        opt_string(&mut env, &peer_key),
    );
    let (Some(session_id), Some(answer), Some(device), Some(peer_key)) = values else {
        return 0;
    };
    let Some((peers, Some(certificate))) = hrafnspan_signal::decode_b64(&answer)
        .ok()
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|text| hrafnspan_signal::account::udp_candidates(text, "target", &device))
    else {
        return 0;
    };
    let Some(peer_key) = hrafnspan_signal::decode_b64(&peer_key)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
    else {
        return 0;
    };
    let direct_addr = opt_string(&mut env, &direct_addr).and_then(|address| address.parse().ok());
    let mut pending = ACCOUNT_UDP
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !pending.as_ref().is_some_and(|(saved, _)| *saved == id) {
        return 0;
    }
    let Some((_, (created, socket))) = pending.take() else {
        return 0;
    };
    if created.elapsed() > std::time::Duration::from_secs(25) || session_id.len() > 80 {
        return 0;
    }
    // SAFETY: The activity owns this handle from sessionNew until teardown.
    let Some(session) = (unsafe { (handle as *mut OrSession).as_ref() }) else {
        return 0;
    };
    *session
        .shared
        .account_udp
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(crate::account_udp::Prepared {
        socket,
        peers,
        session_id,
        certificate,
        peer_key,
        direct_addr,
    });
    1
}

fn register(env: &mut JNIEnv, class: &JClass) -> jni::errors::Result<()> {
    let methods = [
        NativeMethod {
            name: "prepareAccountUdp".into(),
            sig: "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZZ)Ljava/lang/String;".into(),
            fn_ptr: prepare_account_udp as *mut c_void,
        },
        NativeMethod {
            name: "setAccountUdp".into(),
            sig: "(JJLjava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z".into(),
            fn_ptr: set_account_udp as *mut c_void,
        },
        NativeMethod {
            name: "initLog".into(),
            sig: "(Ljava/lang/String;)I".into(),
            fn_ptr: init_log as *mut c_void,
        },
        NativeMethod {
            name: "setConnectRace".into(),
            sig: "(III)I".into(),
            fn_ptr: set_connect_race as *mut c_void,
        },
        NativeMethod {
            name: "setRelay".into(),
            sig: "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I"
                .into(),
            fn_ptr: set_relay as *mut c_void,
        },
        NativeMethod {
            name: "setRelayAuth".into(),
            sig: "(Ljava/lang/String;)I".into(),
            fn_ptr: set_relay_auth as *mut c_void,
        },
        NativeMethod {
            name: "clientPublicKey".into(),
            sig: "(Ljava/lang/String;Ljava/nio/ByteBuffer;)I".into(),
            fn_ptr: client_public_key as *mut c_void,
        },
        NativeMethod {
            name: "setPunchExtra".into(),
            sig: "(Ljava/lang/String;)I".into(),
            fn_ptr: set_punch_extra as *mut c_void,
        },
        NativeMethod {
            name: "setPhysicalOnly".into(),
            sig: "(Z)I".into(),
            fn_ptr: set_physical_only as *mut c_void,
        },
        NativeMethod {
            name: "setPunchOnly".into(),
            sig: "(Z)I".into(),
            fn_ptr: set_punch_only as *mut c_void,
        },
        NativeMethod {
            name: "probeStun".into(),
            sig: "(Ljava/lang/String;)Ljava/lang/String;".into(),
            fn_ptr: probe_stun as *mut c_void,
        },
        NativeMethod {
            name: "sessionNew".into(),
            sig: "()J".into(),
            fn_ptr: session_new as *mut c_void,
        },
        NativeMethod {
            name: "connect".into(),
            sig: "(JLjava/lang/String;Ljava/lang/String;Ljava/lang/String;III)I".into(),
            fn_ptr: connect as *mut c_void,
        },
        NativeMethod {
            name: "connectCode".into(),
            sig: "(JLjava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;III)I"
                .into(),
            fn_ptr: connect_code as *mut c_void,
        },
        NativeMethod {
            name: "pollFrame".into(),
            sig: "(JLjava/nio/ByteBuffer;I[I)I".into(),
            fn_ptr: poll_frame as *mut c_void,
        },
        NativeMethod {
            name: "sendInput".into(),
            sig: "(JIIII)I".into(),
            fn_ptr: send_input as *mut c_void,
        },
        NativeMethod {
            name: "sendTouch".into(),
            sig: "(JLjava/nio/ByteBuffer;II)I".into(),
            fn_ptr: send_touch as *mut c_void,
        },
        NativeMethod {
            name: "sendPen".into(),
            sig: "(JIIIIIIII)I".into(),
            fn_ptr: send_pen as *mut c_void,
        },
        NativeMethod {
            name: "sendText".into(),
            sig: "(JLjava/lang/String;)I".into(),
            fn_ptr: send_text as *mut c_void,
        },
        NativeMethod {
            name: "sendFile".into(),
            sig: "(JLjava/lang/String;Ljava/lang/String;)I".into(),
            fn_ptr: send_file as *mut c_void,
        },
        NativeMethod {
            name: "sendFileTree".into(),
            sig: "(JLjava/lang/String;Ljava/lang/String;)I".into(),
            fn_ptr: send_file_tree as *mut c_void,
        },
        NativeMethod {
            name: "requestPull".into(),
            sig: "(JLjava/lang/String;)I".into(),
            fn_ptr: request_pull as *mut c_void,
        },
        NativeMethod {
            name: "transferState".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: transfer_state as *mut c_void,
        },
        NativeMethod {
            name: "recvState".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: recv_state as *mut c_void,
        },
        NativeMethod {
            name: "sendClipboard".into(),
            sig: "(JLjava/lang/String;)I".into(),
            fn_ptr: send_clipboard as *mut c_void,
        },
        NativeMethod {
            name: "takeClipboard".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: take_clipboard as *mut c_void,
        },
        NativeMethod {
            name: "audioFormat".into(),
            sig: "(J[I)I".into(),
            fn_ptr: audio_format as *mut c_void,
        },
        NativeMethod {
            name: "audioPoll".into(),
            sig: "(JLjava/nio/ByteBuffer;I)I".into(),
            fn_ptr: audio_poll as *mut c_void,
        },
        NativeMethod {
            name: "audioStats".into(),
            sig: "(J[I)I".into(),
            fn_ptr: audio_stats as *mut c_void,
        },
        NativeMethod {
            name: "requestKeyframe".into(),
            sig: "(J)I".into(),
            fn_ptr: request_keyframe as *mut c_void,
        },
        NativeMethod {
            name: "setBitrate".into(),
            sig: "(JI)I".into(),
            fn_ptr: set_bitrate as *mut c_void,
        },
        NativeMethod {
            name: "setFps".into(),
            sig: "(JI)I".into(),
            fn_ptr: set_fps as *mut c_void,
        },
        NativeMethod {
            name: "setCodec".into(),
            sig: "(JI)I".into(),
            fn_ptr: set_codec as *mut c_void,
        },
        NativeMethod {
            name: "getCodec".into(),
            sig: "(J)I".into(),
            fn_ptr: get_codec as *mut c_void,
        },
        NativeMethod {
            name: "codecCaps".into(),
            sig: "(J)I".into(),
            fn_ptr: codec_caps as *mut c_void,
        },
        NativeMethod {
            name: "outputs".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: outputs as *mut c_void,
        },
        NativeMethod {
            name: "cursorState".into(),
            sig: "(JIZ)[I".into(),
            fn_ptr: cursor_state as *mut c_void,
        },
        NativeMethod {
            name: "setOutput".into(),
            sig: "(JI)I".into(),
            fn_ptr: set_output as *mut c_void,
        },
        NativeMethod {
            name: "discover".into(),
            sig: "(I)Ljava/lang/String;".into(),
            fn_ptr: discover as *mut c_void,
        },
        NativeMethod {
            name: "linkcodeParse".into(),
            sig: "(Ljava/lang/String;)Ljava/lang/String;".into(),
            fn_ptr: linkcode_parse as *mut c_void,
        },
        NativeMethod {
            name: "peerFingerprint".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: peer_fingerprint as *mut c_void,
        },
        NativeMethod {
            name: "peerDeviceName".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: peer_device_name as *mut c_void,
        },
        NativeMethod {
            name: "setPresence".into(),
            sig: "(JLjava/lang/String;Ljava/lang/String;)I".into(),
            fn_ptr: set_presence as *mut c_void,
        },
        NativeMethod {
            name: "peerPresenceTrust".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: peer_presence_trust as *mut c_void,
        },
        NativeMethod {
            name: "manage".into(),
            sig: "(JIII)I".into(),
            fn_ptr: manage as *mut c_void,
        },
        NativeMethod {
            name: "revokeSavedPairing".into(),
            sig: "(JLjava/lang/String;Ljava/lang/String;Ljava/lang/String;I)I".into(),
            fn_ptr: revoke_saved_pairing as *mut c_void,
        },
        NativeMethod {
            name: "managementReply".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: management_reply as *mut c_void,
        },
        NativeMethod {
            name: "displayModeReply".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: display_mode_reply as *mut c_void,
        },
        NativeMethod {
            name: "windowsSessions".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: windows_sessions as *mut c_void,
        },
        NativeMethod {
            name: "selectWindowsSession".into(),
            sig: "(JJLjava/lang/String;)I".into(),
            fn_ptr: select_windows_session as *mut c_void,
        },
        NativeMethod {
            name: "displayModes".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: display_modes as *mut c_void,
        },
        NativeMethod {
            name: "requestModes".into(),
            sig: "(J)I".into(),
            fn_ptr: request_modes as *mut c_void,
        },
        NativeMethod {
            name: "requestDisplayMode".into(),
            sig: "(JIIII)I".into(),
            fn_ptr: request_display_mode as *mut c_void,
        },
        NativeMethod {
            name: "setDisplayMode".into(),
            sig: "(JIIII)I".into(),
            fn_ptr: set_display_mode as *mut c_void,
        },
        NativeMethod {
            name: "canSetDisplayMode".into(),
            sig: "(J)I".into(),
            fn_ptr: can_set_display_mode as *mut c_void,
        },
        NativeMethod {
            name: "startRecord".into(),
            sig: "(JLjava/lang/String;)I".into(),
            fn_ptr: start_record as *mut c_void,
        },
        NativeMethod {
            name: "stopRecord".into(),
            sig: "(J)I".into(),
            fn_ptr: stop_record as *mut c_void,
        },
        NativeMethod {
            name: "recordState".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: record_state as *mut c_void,
        },
        NativeMethod {
            name: "stats".into(),
            sig: "(JLjava/nio/ByteBuffer;)I".into(),
            fn_ptr: stats as *mut c_void,
        },
        NativeMethod {
            name: "rttMs".into(),
            sig: "(J)I".into(),
            fn_ptr: rtt_ms as *mut c_void,
        },
        NativeMethod {
            name: "lastError".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: last_error as *mut c_void,
        },
        NativeMethod {
            name: "sessionStage".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: session_stage as *mut c_void,
        },
        NativeMethod {
            name: "statsText".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: stats_text as *mut c_void,
        },
        NativeMethod {
            name: "offlineReturn".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: offline_return as *mut c_void,
        },
        NativeMethod {
            name: "connectedTarget".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: connected_target as *mut c_void,
        },
        NativeMethod {
            name: "setAutoReconnect".into(),
            sig: "(JI)I".into(),
            fn_ptr: auto_reconnect as *mut c_void,
        },
        NativeMethod {
            name: "sessionActive".into(),
            sig: "(J)I".into(),
            fn_ptr: session_active as *mut c_void,
        },
        NativeMethod {
            name: "micWrite".into(),
            sig: "(JLjava/nio/ByteBuffer;I)I".into(),
            fn_ptr: mic_write as *mut c_void,
        },
        NativeMethod {
            name: "micStats".into(),
            sig: "(J[I)I".into(),
            fn_ptr: mic_stats as *mut c_void,
        },
        NativeMethod {
            name: "sendClipboardImage".into(),
            sig: "(JIILjava/nio/ByteBuffer;I)I".into(),
            fn_ptr: send_clipboard_image as *mut c_void,
        },
        NativeMethod {
            name: "clipboardImageSize".into(),
            sig: "(J)I".into(),
            fn_ptr: clipboard_image_size as *mut c_void,
        },
        NativeMethod {
            name: "takeClipboardImage".into(),
            sig: "(JLjava/nio/ByteBuffer;[I)I".into(),
            fn_ptr: take_clipboard_image as *mut c_void,
        },
        NativeMethod {
            name: "stop".into(),
            sig: "(J)I".into(),
            fn_ptr: stop as *mut c_void,
        },
        NativeMethod {
            name: "free".into(),
            sig: "(J)V".into(),
            fn_ptr: free as *mut c_void,
        },
        // ---- 被控端 ----
        NativeMethod {
            name: "hostNew".into(),
            sig: "()J".into(),
            fn_ptr: host_new as *mut c_void,
        },
        NativeMethod {
            name: "hostStart".into(),
            sig: "(JIIIIILjava/lang/String;Ljava/lang/String;Z)I".into(),
            fn_ptr: host_start as *mut c_void,
        },
        NativeMethod {
            name: "hostPushFrame".into(),
            sig: "(JLjava/nio/ByteBuffer;IZJ)I".into(),
            fn_ptr: host_push_frame as *mut c_void,
        },
        NativeMethod {
            name: "hostPollInput".into(),
            sig: "(J[I)I".into(),
            fn_ptr: host_poll_input as *mut c_void,
        },
        NativeMethod {
            name: "hostTakeKeyframeRequest".into(),
            sig: "(J)I".into(),
            fn_ptr: host_take_keyframe_request as *mut c_void,
        },
        NativeMethod {
            name: "hostForceKeyframe".into(),
            sig: "(J)I".into(),
            fn_ptr: host_force_keyframe as *mut c_void,
        },
        NativeMethod {
            name: "hostSendNotice".into(),
            sig: "(JIILjava/lang/String;)I".into(),
            fn_ptr: host_send_notice as *mut c_void,
        },
        NativeMethod {
            name: "hostStats".into(),
            sig: "(JLjava/nio/ByteBuffer;)I".into(),
            fn_ptr: host_stats as *mut c_void,
        },
        NativeMethod {
            name: "hostPairCode".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: host_pair_code as *mut c_void,
        },
        NativeMethod {
            name: "hostLastInput".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: host_last_input as *mut c_void,
        },
        NativeMethod {
            name: "hostLastError".into(),
            sig: "(J)Ljava/lang/String;".into(),
            fn_ptr: host_last_error as *mut c_void,
        },
        NativeMethod {
            name: "hostStop".into(),
            sig: "(J)I".into(),
            fn_ptr: host_stop as *mut c_void,
        },
        NativeMethod {
            name: "hostFree".into(),
            sig: "(J)V".into(),
            fn_ptr: host_free as *mut c_void,
        },
    ];
    env.register_native_methods(class, &methods)
}

/// 由 Java 侧的静态块显式调用：用**它传进来的** Class 对象注册整张表。
///
/// 不在 JNI_OnLoad 里 find_class：Android 上那阶段的 FindClass 走「加载这个 so 的 ClassLoader」，部分机型/ART 版本会拿到不带新增方法的类副本，
/// RegisterNatives 直接报 NoSuchMethodError 并把进程 abort（错误里的方法名/签名明明都存在，极难排查）。由 Java 传 Class 进来没有任何歧义。
///
/// 这个函数本身用 JNI 的静态命名规则导出，不需要先注册。
#[no_mangle]
pub extern "system" fn Java_com_hrafnspan_mobile_Native_registerAll(
    mut env: JNIEnv,
    class: JClass,
) -> jint {
    match register(&mut env, &class) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// 动态库被加载时只报告版本：注册改由 registerAll 完成。
#[no_mangle]
pub extern "system" fn JNI_OnLoad(_vm: JavaVM, _reserved: *mut c_void) -> jint {
    JNI_VERSION_1_6
}
