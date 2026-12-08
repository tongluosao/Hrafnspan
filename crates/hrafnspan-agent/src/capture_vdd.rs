//! 按需启用 MTT 虚拟屏：只有本机模式表里没有请求的尺寸时才动手。
//! 串流期间只采集这块屏；连接级的 ModeRestore 基线负责恢复原拓扑（含 DPI）。
#![cfg(windows)]

use hrafnspan_capture::{display::ModeRestore, CaptureError};

/// Session-owned virtual output; the connection owns its complete display baseline.
pub struct OnDemand {
    enabled: bool,
    session: Option<hrafnspan_vdd::VddSession>,
    exclusive: bool,
    applied: Option<(u32, u32, u32)>,
    output: Option<usize>,
    cleanup_mtt: bool,
}

/// 一次成功的按需启用结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub output: usize,
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
}

impl OnDemand {
    /// enabled 来自 --virtual-display：只有 auto/on 才允许按需加屏。
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            session: None,
            exclusive: false,
            applied: None,
            output: None,
            cleanup_mtt: false,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// 当前是否已经在为控制端提供虚拟屏（日志与测试用）。
    #[allow(dead_code)]
    pub fn active(&self) -> Option<Target> {
        match (self.output, self.applied) {
            (Some(output), Some((width, height, refresh))) => Some(Target {
                output,
                width,
                height,
                refresh,
            }),
            _ => None,
        }
    }

    /// 确保有一块虚拟屏在 width x height 上工作，并返回它的 DXGI 输出序号。
    pub fn ensure(&mut self, width: u32, height: u32, refresh: u32) -> Result<Target, String> {
        if !self.enabled {
            return Err("被控端没有开启虚拟显示器（启动参数 --virtual-display off）".into());
        }
        let mut device = self.ensure_session()?;
        let mut refresh = if refresh == 0 {
            hrafnspan_capture::display::list_modes(&device)
                .ok()
                .into_iter()
                .flatten()
                .filter(|mode| (mode.width, mode.height) == (width, height))
                .map(|mode| mode.refresh)
                .max()
                .unwrap_or(0)
        } else {
            refresh
        };

        // 模式表里没有这一档：把它追加进 MTT 配置并让驱动重载。
        // 只有「桌面上有这块屏、但驱动没提供这个模式」时才走到这里。
        if !has_mode(&device, width, height, refresh) {
            if self.exclusive {
                return Err("请先恢复原显示器，再给虚拟屏补模式".into());
            }
            if refresh == 0 {
                refresh = 60;
            }
            tracing::info!(
                device,
                width,
                height,
                refresh,
                "虚拟屏当前未上报目标模式，补一条配置里的模式"
            );
            if hrafnspan_vdd::mtt::ensure_mode(width, height, refresh).map_err(|e| e.to_string())? {
                // 驱动重载配置会重建输出：设备名/句柄都可能变，重新拿一块。
                self.session = None;
                device = self.ensure_session()?;
            }
        }

        // Preserve the requested resolution/refresh; never silently substitute
        // a different stream size when the MTT driver lacks a mode.
        let current_matches = hrafnspan_capture::display::current_mode(&device).is_ok_and(|mode| {
            (mode.width, mode.height) == (width, height)
                && (refresh == 0 || mode.refresh == refresh)
        });
        if !current_matches {
            let applied = hrafnspan_capture::display::apply_mode(&device, width, height, refresh)
                .map_err(|e| {
                format!("虚拟屏 {device} 无法应用 {width}x{height}@{refresh}：{e}")
            })?;
            if applied.width != width
                || applied.height != height
                || (refresh > 0 && applied.refresh != refresh)
            {
                return Err(format!(
                    "虚拟屏未应用请求的模式，实际为 {}",
                    applied.describe()
                ));
            }
            tracing::info!(
                device,
                width,
                height,
                refresh = applied.refresh,
                "虚拟屏已应用目标模式"
            );
        }
        // 驱动重载/切模式后会重建输出，旧的 \\.\DISPLAYn 当场失效。若直接拿旧名字
        // 去做 CCD 独占，find_source 找不到路径，会报成「不支持调整缩放」这种误导性错误。
        // 独占前刷新到当前名字；名字变了就对新输出再应用一次目标模式。
        for _ in 0..12 {
            let Some(session) = self.session.as_mut() else {
                break;
            };
            let _ = session.refresh();
            let current = session.device_name().to_string();
            if !hrafnspan_capture::display::device_exists(&current) {
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
            if !current.eq_ignore_ascii_case(&device) {
                tracing::info!(
                    event = "vdd_device_renamed",
                    old = %device,
                    new = %current,
                    "虚拟屏重建后编号变化，已刷新"
                );
                device = current;
                let applied =
                    hrafnspan_capture::display::apply_mode(&device, width, height, refresh)
                        .map_err(|e| {
                            format!(
                                "虚拟屏 {device} 重建后无法应用 {width}x{height}@{refresh}：{e}"
                            )
                        })?;
                if applied.width != width
                    || applied.height != height
                    || (refresh > 0 && applied.refresh != refresh)
                {
                    return Err(format!(
                        "虚拟屏重建后未应用请求的模式，实际为 {}",
                        applied.describe()
                    ));
                }
            }
            break;
        }

        if !self.exclusive || hrafnspan_vdd::has_non_driver_display() {
            Self::resolve_output(&device, width, height, refresh, false)?;
            tracing::info!(device, "开始切换到虚拟屏独占布局");
            // Keep the Windows call inside the display lease. A detached call can finish
            // after cleanup and switch the desktop back to the virtual output.
            hrafnspan_capture::display::activate_only(&device)
                .map_err(|error| format!("切换到虚拟屏独占布局失败：{error}"))?;
            self.exclusive = true;
        }

        let target = Self::resolve_output(&device, width, height, refresh, self.exclusive)?;
        self.output = Some(target.output);
        self.applied = Some((target.width, target.height, target.refresh));
        Ok(target)
    }

    fn ensure_session(&mut self) -> Result<String, String> {
        if self.session.is_none() {
            use hrafnspan_vdd::mtt;
            self.cleanup_mtt |= hrafnspan_vdd::has_non_driver_display()
                && mtt::list_displays()
                    .map_err(|error| error.to_string())?
                    .is_empty();
            let reenabled = mtt::adapter_disabled().map_err(|error| error.to_string())?;
            if reenabled {
                hrafnspan_elevate::svc::set_mtt_enabled(true)
                    .map_err(|error| format!("{error:#}"))?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
                loop {
                    if mtt::monitor_present().map_err(|error| error.to_string())? {
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err("启用 MTT 后 Windows 未枚举到虚拟屏".into());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let session = loop {
                match hrafnspan_vdd::VddSession::start(3000, false) {
                    Ok(session) => break session,
                    // The monitor can be visible while the driver is still opening its
                    // control pipe. Retry only the probe before any topology change.
                    Err(hrafnspan_vdd::VddError::MttProbe(_))
                        if reenabled && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    Err(error) => return Err(format!("建立虚拟显示器会话失败：{error}")),
                }
            };
            if !hrafnspan_vdd::is_mtt_display(session.device_name()) {
                return Err(format!(
                    "虚拟屏 {} 不在 MTT 适配器（ROOT\\MTTVDD）上，拒绝在非 MTT 输出上启用独占布局",
                    session.device_name()
                ));
            }
            tracing::info!(
                event = "vdd_ondemand_added",
                device = %session.device_name(),
                index = session.index(),
                "控制端请求的分辨率本机没有，已按需添加虚拟显示器"
            );
            self.session = Some(session);
        }
        self.session
            .as_ref()
            .map(|s| s.device_name().to_string())
            .ok_or_else(|| "虚拟显示器句柄丢失".to_string())
    }

    fn resolve_output(
        device: &str,
        width: u32,
        height: u32,
        refresh: u32,
        exclusive: bool,
    ) -> Result<Target, String> {
        use hrafnspan_capture::{display, dxgi};
        use std::time::{Duration, Instant};

        // Windows can acknowledge the topology change before DXGI reflects it.
        // Confirm an exclusive output across two polls before opening its capture pipeline.
        let deadline = Instant::now() + Duration::from_secs(if exclusive { 5 } else { 2 });
        let mut previous = None;
        loop {
            let mut ready = None;
            if let Ok(outputs) = dxgi::list_outputs() {
                if !exclusive || outputs.len() == 1 {
                    if let Some(output) = outputs.iter().find(|output| {
                        output.device_name.eq_ignore_ascii_case(device)
                            && (output.width, output.height) == (width, height)
                    }) {
                        if let Ok(mode) = display::current_mode(device) {
                            if (mode.width, mode.height) == (width, height)
                                && (refresh == 0 || mode.refresh == refresh)
                            {
                                ready = Some(Target {
                                    output: output.index as usize,
                                    width,
                                    height,
                                    refresh: mode.refresh,
                                });
                            }
                        }
                    }
                }
            }
            if let Some(target) = ready {
                if !exclusive || previous == Some(target) {
                    return Ok(target);
                }
            }
            previous = ready;
            if Instant::now() >= deadline {
                return Err(format!(
                    "虚拟屏 {device} 未就绪，无法采集 {width}x{height}@{refresh}"
                ));
            }
            std::thread::sleep(Duration::from_millis(75));
        }
    }

    pub fn restore_and_release(&mut self, baseline: &mut ModeRestore) -> Result<(), CaptureError> {
        if self.cleanup_mtt {
            baseline.restore_with_cleanup(cleanup_temporary_mtt)?;
        } else {
            baseline.restore()?;
        }
        self.release();
        Ok(())
    }

    pub fn restore_target(&mut self, baseline: &mut ModeRestore) -> Result<Target, String> {
        let mode = baseline.original();
        self.restore_and_release(baseline)
            .map_err(|e| e.to_string())?;
        let outputs = hrafnspan_capture::dxgi::list_outputs().map_err(|e| e.to_string())?;
        let output = outputs
            .iter()
            .find(|out| out.device_name.eq_ignore_ascii_case(baseline.device()))
            .ok_or_else(|| "找不到已恢复的原显示器".to_string())?;
        Ok(Target {
            output: output.index as usize,
            width: mode.width,
            height: mode.height,
            refresh: mode.refresh,
        })
    }

    pub fn release(&mut self) {
        self.exclusive = false;
        self.session = None;
        self.cleanup_mtt = false;
        self.applied = None;
        self.output = None;
    }
}

pub(crate) fn unavailable_reason() -> Option<String> {
    use hrafnspan_vdd::Availability;
    match hrafnspan_vdd::mtt::adapter_disabled() {
        Ok(true) => return None, // The service re-enables this adapter when requested.
        Ok(false) => {}
        Err(error) => return Some(error.to_string()),
    }
    match hrafnspan_vdd::availability() {
        Availability::Ready { .. } => None,
        Availability::NotInstalled => Some("未安装 Hrafnspan 支持的 MTT 虚拟显示器驱动".into()),
        Availability::DriverError { reason } => Some(format!("MTT 虚拟显示器不可用：{reason}")),
    }
}

pub(crate) fn cleanup_temporary_mtt(restore_failed: bool) -> Result<(), CaptureError> {
    use hrafnspan_vdd::mtt;
    use std::time::{Duration, Instant};

    // Restore an alternate desktop output before unplugging the virtual monitor.
    if restore_failed && !hrafnspan_vdd::has_non_driver_display() {
        if let Err(error) = mtt::extend_desktop() {
            tracing::warn!(%error, "恢复其他显示输出失败，等待 Windows 刷新拓扑");
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while !hrafnspan_vdd::has_non_driver_display() {
        if Instant::now() >= deadline {
            return Err(CaptureError::Platform(
                "Windows 尚未恢复其他显示输出，保留虚拟屏".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    if !mtt::device_present().map_err(|error| CaptureError::Platform(error.to_string()))? {
        return Ok(());
    }
    if !mtt::adapter_disabled().map_err(|error| CaptureError::Platform(error.to_string()))? {
        hrafnspan_elevate::svc::set_mtt_enabled(false)
            .map_err(|error| CaptureError::Platform(format!("{error:#}")))?;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if mtt::adapter_disabled().map_err(|error| CaptureError::Platform(error.to_string()))?
            && !mtt::monitor_present().map_err(|error| CaptureError::Platform(error.to_string()))?
            && mtt::list_displays()
                .map_err(|error| CaptureError::Platform(error.to_string()))?
                .is_empty()
        {
            tracing::info!(
                event = "vdd_ondemand_unplugged",
                "临时虚拟屏已从 Windows 移除"
            );
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(CaptureError::Platform(
                "Windows 未完成临时虚拟屏的 PnP 移除，请检查 Hrafnspan 服务".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

impl Drop for OnDemand {
    fn drop(&mut self) {
        self.release();
    }
}

fn has_mode(device: &str, width: u32, height: u32, refresh: u32) -> bool {
    hrafnspan_capture::display::list_modes(device)
        .map(|modes| {
            modes.iter().any(|mode| {
                (mode.width, mode.height) == (width, height)
                    && (refresh == 0 || mode.refresh == refresh)
            })
        })
        .unwrap_or(false)
}

/// 物理屏必须支持相同的尺寸和刷新率，才能直接使用。
pub fn native_has(spec: crate::CaptureSpec, width: u32, height: u32, refresh: u32) -> bool {
    let device = match spec {
        crate::CaptureSpec::Dxgi { output } => {
            match hrafnspan_capture::display::device_name(output) {
                Ok(d) => d,
                Err(_) => return false,
            }
        }
        // 合成源的分辨率由启动参数决定，谈不上"原生支持"。
        _ => return false,
    };
    has_mode(&device, width, height, refresh)
}

/// 纯决策函数（可单测）：四个条件缺一不可——开关允许、后端能切输出、本机模式表无此档、桌面已有非驱动显示器。
/// 缺最后一条会把用户唯一的显示器摘掉；桌面已在驱动屏上时应直接改模式（apply_display_mode）。
pub fn decide(
    enabled: bool,
    can_switch_output: bool,
    native_supports: bool,
    has_non_driver_display: bool,
) -> bool {
    enabled && can_switch_output && !native_supports && has_non_driver_display
}

/// 这次 SetDisplayMode 该不该走按需虚拟屏。
pub fn should_serve(
    enabled: bool,
    spec: crate::CaptureSpec,
    width: u32,
    height: u32,
    refresh: u32,
) -> bool {
    decide(
        enabled,
        matches!(spec, crate::CaptureSpec::Dxgi { .. }),
        native_has(spec, width, height, refresh),
        hrafnspan_vdd::has_non_driver_display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_refuses_without_touching_display() {
        let mut vdd = OnDemand::new(false);
        let err = vdd.ensure(2560, 1440, 60).unwrap_err();
        assert!(err.contains("--virtual-display"), "{err}");
        assert_eq!(vdd.active(), None);
    }

    /// 真机：拿到 MTT 虚拟屏、切到 2560x1440、确认它出现在 DXGI 输出里。
    /// 危险：桌面本身跑在虚拟屏上的机器（headless 远程机）不要跑，先看 has_non_driver_display()；也刻意不切主屏。
    #[test]
    #[ignore = "真机：会切换常驻虚拟屏的模式（约 3 秒）"]
    fn hardware_start_and_apply_mode() {
        match hrafnspan_vdd::availability() {
            hrafnspan_vdd::Availability::Ready { version } => {
                println!("VDD_CASE availability=Ready version={version:?}");
            }
            other => {
                println!("VDD_CASE availability={other:?} 跳过");
                return;
            }
        }
        let before = hrafnspan_capture::dxgi::list_outputs()
            .map(|list| list.len())
            .unwrap_or(0);
        let session = hrafnspan_vdd::VddSession::start(3000, true).expect("建虚拟屏会话失败");
        let device = session.device_name().to_string();
        let (applied, fell_back) =
            hrafnspan_capture::display::apply_mode_nearest(&device, 2560, 1440, 60)
                .expect("切模式失败");
        println!(
            "VDD_CASE device={device} applied={}x{}@{} fallback={fell_back}",
            applied.width, applied.height, applied.refresh
        );
        let list = hrafnspan_capture::dxgi::list_outputs().expect("枚举 DXGI 输出失败");
        let found = list.iter().find(|o| o.device_name == device);
        println!(
            "VDD_CASE outputs_before={before} outputs_after={} index={:?}",
            list.len(),
            found.map(|o| o.index)
        );
        assert!(found.is_some(), "虚拟屏没有出现在 DXGI 输出里");
        assert_eq!(
            (applied.width, applied.height),
            (2560, 1440),
            "模式没有切到 2560x1440"
        );
        drop(session);
        std::thread::sleep(std::time::Duration::from_millis(900));
        let after = hrafnspan_capture::dxgi::list_outputs()
            .map(|list| list.len())
            .unwrap_or(0);
        println!("VDD_CASE outputs_released={after}");
        // 常驻屏：驱动没有移除单块屏的命令，会话结束不应让屏消失。
        assert!(
            after >= before,
            "常驻虚拟屏在会话结束后不应消失（before={before} after={after}）"
        );
    }

    /// 现场恢复用：把一块虚拟屏挂回桌面并按 2560x1440 常驻。
    #[test]
    #[ignore = "现场恢复：常驻一块 2560x1440 虚拟屏，直到进程被杀"]
    fn recover_display_and_hold() {
        let session = hrafnspan_vdd::VddSession::start(3000, false).expect("加虚拟屏失败");
        let device = session.device_name().to_string();
        let applied = hrafnspan_capture::display::apply_mode(&device, 2560, 1440, 60)
            .or_else(|_| {
                hrafnspan_capture::display::apply_mode_nearest(&device, 2560, 1440, 60)
                    .map(|(m, _)| m)
            })
            .expect("切模式失败");
        println!(
            "RECOVER device={device} applied={}x{}@{} adopted={}",
            applied.width,
            applied.height,
            applied.refresh,
            session.adopted()
        );
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }

    /// 判据表：有物理屏 + 模式缺失 → 建；无物理屏（桌面已在虚拟屏上）→ 不建。
    #[test]
    fn decide_table_covers_physical_and_headless() {
        // 有非驱动显示器、模式缺失、开关开、能切输出：建。
        assert!(decide(true, true, false, true));
        // 无物理屏（has_non_driver_display=false）：绝不新建，交给现有屏改模式。
        assert!(!decide(true, true, false, false));
        // 本机原生就有这一档：不建。
        assert!(!decide(true, true, true, true));
        // 开关关闭或后端不能切输出：不建。
        assert!(!decide(false, true, false, true));
        assert!(!decide(true, false, false, true));
    }

    #[test]
    fn target_serializes() {
        let t = Target {
            output: 2,
            width: 2560,
            height: 1440,
            refresh: 60,
        };
        assert_eq!(t.output, 2);
        assert_eq!(t.width, 2560);
    }
}
