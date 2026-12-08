//! DXGI 采集诊断：环境枚举 + 帧元数据 + 连续 acquisition 统计。
//! 用来把「采集实现有问题」和「这台机器的桌面会话没有在更新」区分开：枚举适配器/输出，直接持有复制接口
//! 打印 AccumulatedFrames / LastPresentTime / TotalMetadataBufferSize，再用 DxgiCapture 连做 N 次 acquisition 统计成功/超时/失效与耗时。
//! 锁屏或安全桌面下 AcquireNextFrame 返回 DXGI_ERROR_ACCESS_LOST 属环境状态，两种计数分开打印。
//! 用法：cargo run -p hrafnspan-capture --example diag_dxgi

use std::time::{Duration, Instant};

use hrafnspan_capture::dxgi::DxgiCapture;
use hrafnspan_capture::{Capture, CaptureError};

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("== 阶段 1：适配器与输出枚举 ==");
    list_adapters_and_outputs()?;

    println!("\n== 阶段 2：原始复制接口的帧元数据（最多 8 帧，每帧 1000 ms）==");
    raw_metadata_probe(8)?;

    println!("\n== 阶段 3：DxgiCapture 连续 40 次 acquisition（每次 250 ms）==");
    library_probe(40, 250)?;
    Ok(())
}

/// 枚举本机所有适配器，以及每个适配器下的所有输出。
fn list_adapters_and_outputs() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: CreateDXGIFactory1 只创建工厂对象，不接受外部指针。
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut adapter_index = 0u32;
    loop {
        // SAFETY: factory 有效；下标不存在时返回 DXGI_ERROR_NOT_FOUND，不会越界写。
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(format!("EnumAdapters1({adapter_index}) 失败: {e}").into()),
        };
        // SAFETY: adapter 有效，GetDesc1 是只读查询且返回结构体。
        let desc = unsafe { adapter.GetDesc1()? };
        println!(
            "适配器 {adapter_index}: {} 厂商 {:#06X} 设备 {:#06X} 显存 {} MiB",
            utf16z(&desc.Description),
            desc.VendorId,
            desc.DeviceId,
            desc.DedicatedVideoMemory / (1024 * 1024)
        );

        let mut output_index = 0u32;
        loop {
            // SAFETY: adapter 有效；越界输出号由 DXGI 返回错误而不是崩溃。
            let output: IDXGIOutput = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => {
                    println!(
                        "  输出枚举中止: 0x{:08X} {}",
                        e.code().0 as u32,
                        e.message()
                    );
                    break;
                }
            };
            // SAFETY: output 有效，GetDesc 是只读查询且返回结构体。
            let od = unsafe { output.GetDesc() }?;
            let r = od.DesktopCoordinates;
            println!(
                "  输出 {output_index}: {} 挂到桌面={} 坐标=({}, {})-({}, {}) 旋转={} 显示器句柄={:?}",
                utf16z(&od.DeviceName),
                od.AttachedToDesktop.as_bool(),
                r.left,
                r.top,
                r.right,
                r.bottom,
                od.Rotation.0,
                od.Monitor.0
            );
            output_index += 1;
        }
        adapter_index += 1;
    }
    println!("适配器总数 {adapter_index}");
    Ok(())
}

/// 直接用复制接口取帧，打印每帧元数据；返回前释放接口。
fn raw_metadata_probe(frames: usize) -> Result<(), Box<dyn std::error::Error>> {
    let device = create_device()?;
    let duplication = open_duplication(&device, 0)?;
    // SAFETY: duplication 有效，GetDesc 只读且返回结构体。
    let dup = unsafe { duplication.GetDesc() };
    println!(
        "  复制会话当前模式: {}x{} 格式={} 刷新={}/{} 旋转={}",
        dup.ModeDesc.Width,
        dup.ModeDesc.Height,
        dup.ModeDesc.Format.0,
        dup.ModeDesc.RefreshRate.Numerator,
        dup.ModeDesc.RefreshRate.Denominator,
        dup.Rotation.0
    );
    let mut ok = 0usize;
    let mut timeouts = 0usize;
    let mut lost = 0usize;
    for i in 0..frames {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let t0 = Instant::now();
        // SAFETY: duplication 有效；info 与 resource 是有效栈上变量，由 DXGI 写入。
        let acquired = unsafe { duplication.AcquireNextFrame(1000, &mut info, &mut resource) };
        let dt = t0.elapsed();
        match acquired {
            Ok(()) => {
                ok += 1;
                println!(
                    "  帧 {i}: 耗时 {dt:?} AccumulatedFrames={} LastPresentTime={} TotalMetadataBufferSize={} PointerShapeBufferSize={}",
                    info.AccumulatedFrames,
                    info.LastPresentTime,
                    info.TotalMetadataBufferSize,
                    info.PointerShapeBufferSize
                );
                // SAFETY: 与上面的 AcquireNextFrame 严格配对，同一帧只释放一次。
                if let Err(e) = unsafe { duplication.ReleaseFrame() } {
                    println!("  ReleaseFrame 失败: 0x{:08X}", e.code().0 as u32);
                }
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                timeouts += 1;
                println!("  帧 {i}: 超时 {dt:?}（窗口内桌面没有更新）");
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                lost += 1;
                println!(
                    "  帧 {i}: ACCESS_LOST 0x{:08X}（锁屏/安全桌面/会话被系统回收）",
                    e.code().0 as u32
                );
                break;
            }
            Err(e) => println!(
                "  帧 {i}: 其他失败 0x{:08X}: {}",
                e.code().0 as u32,
                e.message()
            ),
        }
    }
    println!("  汇总: 成功 {ok} 超时 {timeouts} 失效 {lost}");
    Ok(())
}

/// 用本 crate 的采集器连做 N 次 acquisition，统计结果与耗时。
fn library_probe(times: usize, timeout_ms: u32) -> Result<(), Box<dyn std::error::Error>> {
    let mut capture = DxgiCapture::new(0)?;
    let (w, h) = capture.size();
    println!("  后端={} 初始尺寸={w}x{h}", capture.backend());
    let mut ok = 0usize;
    let mut timeouts = 0usize;
    let mut lost = 0usize;
    let mut other = 0usize;
    let mut slowest = Duration::ZERO;
    let mut total = Duration::ZERO;
    for i in 0..times {
        let t0 = Instant::now();
        let result = capture.next_frame(timeout_ms);
        let dt = t0.elapsed();
        total += dt;
        if dt > slowest {
            slowest = dt;
        }
        match result {
            Ok(Some(frame)) => {
                ok += 1;
                println!(
                    "  #{i} 成功 {}x{} stride={} bytes={} 耗时 {dt:?}",
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.bytes()
                );
            }
            Ok(None) => {
                timeouts += 1;
                println!("  #{i} 超时（Ok(None)）耗时 {dt:?}");
            }
            Err(CaptureError::AccessLost) => {
                lost += 1;
                println!(
                    "  #{i} AccessLost 耗时 {dt:?} 诊断(HRESULT, 内部重建次数)={:?}",
                    capture.last_access_lost()
                );
            }
            Err(e) => {
                other += 1;
                println!("  #{i} 其他错误 耗时 {dt:?}: {e}");
            }
        }
    }
    println!(
        "  汇总: 成功 {ok} 超时 {timeouts} 失效 {lost} 其他 {other}，总耗时 {total:?}，单次最慢 {slowest:?}"
    );
    Ok(())
}

/// 建一个与采集器同参数的 D3D11 硬件设备（仅诊断用）。
fn create_device() -> Result<ID3D11Device, Box<dyn std::error::Error>> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let feature_levels = [
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    // SAFETY: 输出槽位都是有效栈上 Option，由系统写入后立刻取出。
    let created = unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device as *mut _),
            None,
            Some(&mut context as *mut _),
        )
    };
    created?;
    device.ok_or_else(|| "D3D11CreateDevice 未返回设备".into())
}

/// 打开指定输出的复制接口（与采集器内部同一套步骤，诊断专用）。
fn open_duplication(
    device: &ID3D11Device,
    output_index: u32,
) -> Result<IDXGIOutputDuplication, Box<dyn std::error::Error>> {
    let dxgi_device: IDXGIDevice = device.cast()?;
    // SAFETY: dxgi_device 有效，GetAdapter 只读。
    let adapter = unsafe { dxgi_device.GetAdapter() }?;
    // SAFETY: adapter 有效，越界下标由 DXGI 返回错误。
    let output: IDXGIOutput = unsafe { adapter.EnumOutputs(output_index) }?;
    let output1: IDXGIOutput1 = output.cast()?;
    // SAFETY: output1 与 device 有效；DuplicateOutput 只读取设备指针。
    let duplication = unsafe { output1.DuplicateOutput(device) }?;
    Ok(duplication)
}

/// 把以 0 结尾的 UTF-16 缓冲转成可打印字符串。
fn utf16z(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}
