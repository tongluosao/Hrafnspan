//! 编码前的降采样：编码器追不上帧率时按 2 的幂缩小画面，先保帧率再保清晰度。
//!
//! 放在采集层是因为分辨率一变 H.264 的 SPS 就得重写、等于换一路码流，只能由「知道帧预算和编码耗时」的被控端主循环发起。

use crate::FrameData;

/// 盒式平均降采样（factor x factor 个像素取平均）。
/// 只支持整数倍：远程桌面里降一档就是 1/2 或 1/4，非整数倍会把字体搞得更难认，收益不如直接降码率。
pub fn box_downscale(frame: &FrameData, factor: u32) -> Option<FrameData> {
    let mut out = None;
    if box_downscale_into(frame, factor, &mut out) {
        out
    } else {
        None
    }
}
/// 同 box_downscale，但把结果写进 out（复用已有缓冲：1080p 降到 720p 后每帧仍 3.7 MB，重新分配会吃掉降采样省下的时间）。
/// 返回 false 表示降不了（factor 小于 2，或画面比 factor 还小），调用方应当原样编码。
pub fn box_downscale_into(frame: &FrameData, factor: u32, out: &mut Option<FrameData>) -> bool {
    if factor < 2 {
        return false;
    }
    if frame.bgra.is_empty() || frame.width < factor || frame.height < factor {
        return false;
    }
    let dw = frame.width / factor;
    let dh = frame.height / factor;
    if dw == 0 || dh == 0 {
        return false;
    }
    let (dw_usize, dh_usize, factor_usize) = (dw as usize, dh as usize, factor as usize);
    let len = dw_usize * dh_usize * 4;
    // 尺寸对上就复用旧缓冲，否则重新分配。
    let mut bgra = match out.take() {
        Some(old) if old.width == dw && old.height == dh && old.bgra.len() == len => old.bgra,
        _ => vec![0u8; len],
    };
    let src_stride = frame.stride.max(frame.width as usize * 4);
    let samples = (factor_usize * factor_usize) as u32;
    for dy in 0..dh_usize {
        for dx in 0..dw_usize {
            let mut sum = [0u32; 4];
            for sy in 0..factor_usize {
                let row = (dy * factor_usize + sy) * src_stride + dx * factor_usize * 4;
                for sx in 0..factor_usize {
                    let p = row + sx * 4;
                    // 帧是采集后端给的，行宽和高度通常都对得上；真越界时跳过该像素，
                    // 绝不 panic——读越界 panic 会让整个会话挂掉，画面稍暗可以接受。
                    if p + 4 > frame.bgra.len() {
                        continue;
                    }
                    sum[0] += frame.bgra[p] as u32;
                    sum[1] += frame.bgra[p + 1] as u32;
                    sum[2] += frame.bgra[p + 2] as u32;
                    sum[3] += frame.bgra[p + 3] as u32;
                }
            }
            let o = (dy * dw_usize + dx) * 4;
            bgra[o] = (sum[0] / samples) as u8;
            bgra[o + 1] = (sum[1] / samples) as u8;
            bgra[o + 2] = (sum[2] / samples) as u8;
            bgra[o + 3] = (sum[3] / samples) as u8;
        }
    }
    *out = Some(FrameData {
        width: dw,
        height: dh,
        stride: dw_usize * 4,
        bgra,
        #[cfg(windows)]
        texture: None,
        dirty: None,
    });
    true
}
#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, px: [u8; 4]) -> FrameData {
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        // as_chunks_mut 而不是 chunks_exact_mut：clippy 的 chunks-exact-to-as-chunks 在
        // -D warnings 下会直接判失败，且 as_chunks 拿到的本来就是 [u8; 4]，少一次拷贝。
        bgra.as_chunks_mut::<4>().0.fill(px);
        FrameData::new(width, height, bgra)
    }

    #[test]
    fn solid_color_survives_downscale() {
        let f = solid(8, 6, [10, 20, 30, 255]);
        let out = box_downscale(&f, 2).unwrap();
        assert_eq!((out.width, out.height), (4, 3));
        assert_eq!(out.stride, 16);
        assert_eq!(out.bgra.len(), 4 * 3 * 4);
        assert!(out
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [10, 20, 30, 255]));
    }

    #[test]
    fn averages_the_block() {
        let mut f = FrameData::new(2, 2, vec![0u8; 16]);
        for (i, v) in [0u8, 100, 200, 255].iter().enumerate() {
            f.bgra[i * 4] = *v;
            f.bgra[i * 4 + 3] = 255;
        }
        let out = box_downscale(&f, 2).unwrap();
        assert_eq!((out.width, out.height), (1, 1));
        // 四像素平均：100+200+255 已经超过 u8，必须用 u32 算（写 (0u32 + ...) 会被
        // clippy::identity_op 判为无效运算）。
        assert_eq!(out.bgra[0] as u32, (100u32 + 200 + 255) / 4);
    }

    #[test]
    fn odd_dimensions_round_down() {
        let f = solid(5, 3, [1, 2, 3, 255]);
        let out = box_downscale(&f, 2).unwrap();
        assert_eq!((out.width, out.height), (2, 1));
    }

    #[test]
    fn refuses_impossible_factor() {
        let f = solid(4, 4, [0, 0, 0, 255]);
        assert!(box_downscale(&f, 1).is_none());
        assert!(box_downscale(&f, 8).is_none());
    }

    #[test]
    fn refuses_placeholder_frame() {
        let f = FrameData::unchanged(64, 48);
        assert!(box_downscale(&f, 2).is_none());
    }

    #[test]
    fn reuses_buffer_across_calls() {
        let f = solid(8, 8, [7, 7, 7, 255]);
        let mut out = None;
        assert!(box_downscale_into(&f, 2, &mut out));
        let first_ptr = out.as_ref().unwrap().bgra.as_ptr();
        assert!(box_downscale_into(&f, 2, &mut out));
        let second_ptr = out.as_ref().unwrap().bgra.as_ptr();
        assert_eq!(first_ptr, second_ptr);
    }

    #[test]
    fn honours_wide_stride() {
        let width = 2u32;
        let height = 2u32;
        let stride = 16usize;
        let mut bgra = vec![0u8; stride * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let p = y * stride + x * 4;
                bgra[p] = 40;
                bgra[p + 3] = 255;
            }
        }
        let f = FrameData {
            width,
            height,
            stride,
            bgra,
            #[cfg(windows)]
            texture: None,
            dirty: None,
        };
        let out = box_downscale(&f, 2).unwrap();
        assert_eq!(out.bgra[0], 40);
    }
}
