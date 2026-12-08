//! Per-source Windows scale settings. The optional -3/-4 device-info extension
//! is not a documented Windows contract: probe, validate and read back every
//! operation; unsupported drivers expose no choices.
//! ABI reference (Unlicense):
//! https://github.com/lihas/windows-DPI-scaling-sample/tree/master/DPIHelper
#![cfg(windows)]

use crate::CaptureError;
use serde::{Deserialize, Serialize};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::LUID;

const PERCENTAGES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

#[repr(C)]
#[derive(Default)]
struct ScaleGet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min: i32,
    current: i32,
    max: i32,
}

#[repr(C)]
#[derive(Default)]
struct ScaleSet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    relative: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SavedScale {
    low: u32,
    high: i32,
    source: u32,
    percent: u32,
}

#[derive(Debug)]
pub struct ScaleInfo {
    pub current: u32,
    pub supported: Vec<u32>,
}

fn invalid() -> CaptureError {
    CaptureError::Platform("此显示器暂不支持调整 Windows 缩放".into())
}

fn header(adapter: LUID, source: u32, kind: i32, size: usize) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(kind),
        size: size as u32,
        adapterId: adapter,
        id: source,
    }
}

fn indices(min: i32, current: i32, max: i32) -> Option<(usize, usize)> {
    if min > 0 || current < min || current > max || max < 0 {
        return None;
    }
    let last = max.checked_sub(min)? as usize;
    let selected = current.checked_sub(min)? as usize;
    (last < PERCENTAGES.len() && selected <= last).then_some((selected, last))
}

fn query(adapter: LUID, source: u32) -> Result<ScaleGet, CaptureError> {
    let mut packet = ScaleGet {
        header: header(adapter, source, -3, size_of::<ScaleGet>()),
        ..Default::default()
    };
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut packet.header) };
    if result != 0 || indices(packet.min, packet.current, packet.max).is_none() {
        return Err(invalid());
    }
    Ok(packet)
}

fn info(adapter: LUID, source: u32) -> Result<ScaleInfo, CaptureError> {
    let q = query(adapter, source)?;
    let (current, last) = indices(q.min, q.current, q.max).ok_or_else(invalid)?;
    Ok(ScaleInfo {
        current: PERCENTAGES[current],
        supported: PERCENTAGES[..=last].to_vec(),
    })
}

fn set(adapter: LUID, source: u32, percent: u32) -> Result<ScaleInfo, CaptureError> {
    let q = query(adapter, source)?;
    let (_, last) = indices(q.min, q.current, q.max).ok_or_else(invalid)?;
    let index = PERCENTAGES[..=last]
        .iter()
        .position(|&p| p == percent)
        .ok_or_else(invalid)?;
    let packet = ScaleSet {
        header: header(adapter, source, -4, size_of::<ScaleSet>()),
        relative: index as i32 + q.min,
    };
    if unsafe { DisplayConfigSetDeviceInfo(&packet.header) } != 0 {
        return Err(invalid());
    }
    // Settings broadcasts and driver changes may complete asynchronously.
    for _ in 0..10 {
        let actual = info(adapter, source)?;
        if actual.current == percent {
            return Ok(actual);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(CaptureError::Platform("Windows 未应用所选缩放比例".into()))
}

pub(crate) fn find_source(device: &str) -> Result<(LUID, u32), CaptureError> {
    let paths = crate::display::active_paths()?;
    for path in paths {
        let source = path.sourceInfo;
        let mut packet = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: header(
                source.adapterId,
                source.id,
                1,
                size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(),
            ),
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut packet.header) } == 0 {
            let len = packet
                .viewGdiDeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(packet.viewGdiDeviceName.len());
            if String::from_utf16_lossy(&packet.viewGdiDeviceName[..len])
                .eq_ignore_ascii_case(device)
            {
                return Ok((source.adapterId, source.id));
            }
        }
    }
    Err(invalid())
}

pub fn for_device(device: &str) -> Result<ScaleInfo, CaptureError> {
    let (adapter, source) = find_source(device)?;
    info(adapter, source)
}

pub(crate) fn set_device(device: &str, percent: u32) -> Result<ScaleInfo, CaptureError> {
    let (adapter, source) = find_source(device)?;
    set(adapter, source, percent)
}

pub(crate) fn snapshot(paths: &[DISPLAYCONFIG_PATH_INFO]) -> Vec<SavedScale> {
    let mut saved: Vec<SavedScale> = Vec::new();
    for path in paths {
        let source = path.sourceInfo;
        if saved.iter().any(|s| {
            s.low == source.adapterId.LowPart
                && s.high == source.adapterId.HighPart
                && s.source == source.id
        }) {
            continue;
        }
        if let Ok(scale) = info(source.adapterId, source.id) {
            saved.push(SavedScale {
                low: source.adapterId.LowPart,
                high: source.adapterId.HighPart,
                source: source.id,
                percent: scale.current,
            });
        }
    }
    saved
}

pub(crate) fn valid(saved: &[SavedScale]) -> bool {
    saved.len() <= 256 && saved.iter().all(|s| PERCENTAGES.contains(&s.percent))
}

pub(crate) fn restore(saved: &[SavedScale]) -> Result<(), CaptureError> {
    for item in saved {
        set(
            LUID {
                LowPart: item.low,
                HighPart: item.high,
            },
            item.source,
            item.percent,
        )?;
    }
    Ok(())
}

pub(crate) fn captured_device(saved: &[SavedScale], device: &str) -> bool {
    find_source(device).ok().is_some_and(|(adapter, source)| {
        saved
            .iter()
            .any(|s| s.low == adapter.LowPart && s.high == adapter.HighPart && s.source == source)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scale_abi_and_bounds_are_checked_before_windows_calls() {
        assert_eq!(size_of::<ScaleGet>(), 32);
        assert_eq!(size_of::<ScaleSet>(), 24);
        assert_eq!(indices(-3, 0, 4), Some((3, 7)));
        assert!(indices(i32::MIN, 0, i32::MAX).is_none());
        assert!(indices(-2, -3, 5).is_none());
        assert!(indices(1, 1, 4).is_none());
        assert!(indices(-3, 0, 20).is_none());
    }
}
