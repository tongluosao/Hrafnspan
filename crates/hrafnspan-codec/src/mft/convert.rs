//! 颜色空间转换：BGRA8888 与 NV12 / I420 / YV12 互转。
//! 编码端与解码端统一用 BT.709 矩阵 + 有限范围（16-235）的系数及其逆变换，色偏只来自 YUV 量化误差；宽高按偶数处理（编码器入口已校验），奇数尺寸时尾部像素保持 0，不越界也不 panic。

use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{
    MFVideoFormat_I420, MFVideoFormat_IYUV, MFVideoFormat_NV12, MFVideoFormat_YV12,
};

use std::ptr;

// Reuse workers across frames: creating/joining OS threads on every frame
// adds scheduler jitter precisely when the machine is under contention.
fn conversion_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("color-{index}"))
            .build()
            .ok()
    })
    .as_ref()
}

/// 解码器可输出的 YUV 布局。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum YuvFormat {
    /// Y 平面 + UV 交织平面（Media Foundation 默认）。
    Nv12,
    /// Y + U + V 三个平面。
    I420,
    /// Y + V + U 三个平面。
    Yv12,
}

impl YuvFormat {
    pub(crate) fn from_subtype(subtype: &GUID) -> Option<Self> {
        if *subtype == MFVideoFormat_NV12 {
            Some(Self::Nv12)
        } else if *subtype == MFVideoFormat_I420 || *subtype == MFVideoFormat_IYUV {
            Some(Self::I420)
        } else if *subtype == MFVideoFormat_YV12 {
            Some(Self::Yv12)
        } else {
            None
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::I420 => "I420",
            Self::Yv12 => "YV12",
        }
    }
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// 把 [row_start, row_end) 这段偶数行转成 NV12，写进调用方给的切片；`y_band`/`uv_band` 都从 0 开始编号，便于多线程各持一段互不重叠的可变切片并行写。
fn bgra_to_nv12_rows(
    bgra: &[u8],
    stride: usize,
    width: usize,
    row_start: usize,
    row_end: usize,
    y_band: &mut [u8],
    uv_band: &mut [u8],
) {
    let mut row = row_start;
    while row + 1 < row_end {
        let line0 = &bgra[row * stride..row * stride + width * 4];
        let line1 = &bgra[(row + 1) * stride..(row + 1) * stride + width * 4];
        // 这一段内部的相对行号：切片本身从 0 开始，不能再用全局行号。
        let local = row - row_start;
        let y_row0 = local * width;
        let y_row1 = (local + 1) * width;
        let uv_row = (local / 2) * width;

        // 两条亮度行互不相干，先各自算完；色度要用到两行的像素，所以放在后面。
        {
            let (upper, lower) = y_band.split_at_mut(y_row1);
            let dst0 = &mut upper[y_row0..y_row0 + width];
            let dst1 = &mut lower[..width];
            #[cfg(target_arch = "x86_64")]
            {
                // SAFETY: 两条目的一行 width 字节，源片长度已按 width*4 截断；
                // SSE2 在 x86_64 上属于基线特性，无需运行期检测。
                unsafe {
                    y_row_sse2(line0, dst0);
                    y_row_sse2(line1, dst1);
                }
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                y_row_scalar(line0, dst0);
                y_row_scalar(line1, dst1);
            }
        }

        let mut col = 0usize;
        // 两个 2x2 块的 U/V 一次算完，4 个字节一条指令写出去：
        // 平均用 16 位通道，系数乘加用 madd，最后两次 packus 得到 U0,V0,U1,V1。
        #[cfg(target_arch = "x86_64")]
        while col + 3 < width {
            let idx = uv_row + col;
            if idx + 4 > uv_band.len() {
                break;
            }
            // SAFETY: 两行切片都按 width*4 截断过，col+3 < width 保证读取的 16 字节在界内；
            // idx+4 <= uv_plane.len() 保证 4 字节写不越界；目标类型是 u8，写 u32 不需要对齐。
            unsafe {
                let blocks = avg_two_blocks16(line0, line1, col);
                let packed = uv_four_bytes(blocks);
                (uv_band.as_mut_ptr().add(idx) as *mut i32).write_unaligned(packed);
            }
            col += 4;
        }
        while col + 1 < width {
            let p = col * 4;
            let b0 = i32::from(line0[p]);
            let g0 = i32::from(line0[p + 1]);
            let r0 = i32::from(line0[p + 2]);
            let b1 = i32::from(line0[p + 4]);
            let g1 = i32::from(line0[p + 5]);
            let r1 = i32::from(line0[p + 6]);
            let b2 = i32::from(line1[p]);
            let g2 = i32::from(line1[p + 1]);
            let r2 = i32::from(line1[p + 2]);
            let b3 = i32::from(line1[p + 4]);
            let g3 = i32::from(line1[p + 5]);
            let r3 = i32::from(line1[p + 6]);

            let r = (r0 + r1 + r2 + r3 + 2) >> 2;
            let g = (g0 + g1 + g2 + g3 + 2) >> 2;
            let b = (b0 + b1 + b2 + b3 + 2) >> 2;
            // 取值天然落在 16~240（系数和与输入范围决定），不需要 clamp：省掉比较分支，平坦区域也不会因为截断出现色带。
            uv_band[uv_row + col] = (((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128) as u8;
            uv_band[uv_row + col + 1] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
            col += 2;
        }
        row += 2;
    }
}

/// 把整帧 BGRA8888 转成 NV12，写进调用方给的缓冲（不分配，供直写驱动缓冲复用）；`dst` 至少 width*height*3/2 字节（Y 平面在前、UV 交织在后）。
/// 按行分带并行，输出与单线程逐字节一致。
pub(crate) fn bgra_to_nv12_into(
    bgra: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    dst: &mut [u8],
) {
    let y_size = width * height;
    debug_assert!(dst.len() >= y_size + y_size / 2);
    let rows = height & !1;
    let threads = convert_threads(width, height);
    if threads <= 1 || rows < 2 || conversion_pool().is_none() {
        let (y_plane, uv_plane) = dst.split_at_mut(y_size);
        bgra_to_nv12_rows(bgra, stride, width, 0, rows, y_plane, uv_plane);
        return;
    }
    // 每段必须是偶数行，一个色度行才不会被两个线程同时写。
    let band = ((rows.div_ceil(threads) + 1) & !1).clamp(2, rows);
    let (y_plane, uv_plane) = dst.split_at_mut(y_size);
    let mut row = 0usize;
    conversion_pool().unwrap().scope(|scope| {
        let y_bands = y_plane.chunks_mut(band * width);
        let uv_bands = uv_plane.chunks_mut(band / 2 * width);
        for (y_band, uv_band) in y_bands.zip(uv_bands) {
            let start = row;
            let end = (row + band).min(rows);
            scope.spawn(move |_| {
                bgra_to_nv12_rows(bgra, stride, width, start, end, y_band, uv_band);
            });
            row += band;
        }
    });
}

/// 多线程阈值：小画面开线程的调度开销比省下的转换时间还多，直接单线程。
fn convert_threads(width: usize, height: usize) -> usize {
    if width * height < 1280 * 720 {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8)
}

/// BGRA8888 -> NV12；输入按 stride 取行、只读 width*4 字节，输出长度为 width*height*3/2，要求宽高为偶数。
pub(crate) fn bgra_to_nv12(
    bgra: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) {
    let y_size = width * height;
    dst.clear();
    dst.resize(y_size + y_size / 2, 0);
    bgra_to_nv12_into(bgra, stride, width, height, dst.as_mut_slice());
}

/// 一行亮度的标量实现（非 x86_64 的兜底，也是 SSE2 版本的语义说明）。
#[allow(dead_code)]
fn y_row_scalar(line: &[u8], dst: &mut [u8]) {
    for (col, out) in dst.iter_mut().enumerate() {
        let p = col * 4;
        if p + 2 >= line.len() {
            break;
        }
        let b = i32::from(line[p]);
        let g = i32::from(line[p + 1]);
        let r = i32::from(line[p + 2]);
        // BT.709 有限范围：Y = (47R + 157G + 16B) >> 8 + 16
        *out = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
    }
}

/// 一行亮度的 SSE2 实现：一次处理 8 个像素，`16B + 157G + 47R` 用 madd 做乘加、packus + and 取结果。
///
/// # Safety
/// 调用方保证 `dst.len() <= line.len() / 4`：函数按 dst 长度决定写多远，每 8 像素读 32 字节源、写 8 字节目的。
#[cfg(target_arch = "x86_64")]
unsafe fn y_row_sse2(line: &[u8], dst: &mut [u8]) {
    use std::arch::x86_64::*;

    let n = dst.len();
    let src = line.as_ptr();
    let out = dst.as_mut_ptr();
    let zero = _mm_setzero_si128();
    // 一张像素的四个字节 B,G,R,A 对应的系数：B*16, G*157, R*47, A*0。
    let weights = _mm_setr_epi16(16, 157, 47, 0, 16, 157, 47, 0);
    let round = _mm_set1_epi32(128);
    let bias = _mm_set1_epi32(16);

    let mut col = 0usize;
    while col + 8 <= n {
        let v0 = _mm_loadu_si128(src.add(col * 4).cast::<__m128i>());
        let v1 = _mm_loadu_si128(src.add(col * 4 + 16).cast::<__m128i>());
        let y0 = y_four_pixels(v0, zero, weights, round, bias);
        let y1 = y_four_pixels(v1, zero, weights, round, bias);
        // y0 的低 4 字节是 Y(col..col+4)，y1 的低 4 字节是 Y(col+4..col+8)。
        let joined = _mm_or_si128(y0, _mm_slli_si128(y1, 4));
        _mm_storel_epi64(out.add(col).cast::<__m128i>(), joined);
        col += 8;
    }
    while col < n {
        let p = col * 4;
        if p + 2 >= line.len() {
            break;
        }
        let b = i32::from(*line.get_unchecked(p));
        let g = i32::from(*line.get_unchecked(p + 1));
        let r = i32::from(*line.get_unchecked(p + 2));
        *out.add(col) = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
        col += 1;
    }
}

/// 两个相邻 2x2 块求平均后，把块 0、块 1 的 (B,G,R,A) 十六位通道拼成一条；`(sum + 2) >> 2` 与标量实现取整一致（先加再除）。
///
/// # Safety
/// 两行切片都必须至少包含 `col*4 + 16` 字节（调用方保证 col+3 < width）。
#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn avg_two_blocks16(line0: &[u8], line1: &[u8], col: usize) -> core::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let zero = _mm_setzero_si128();
    let v0 = _mm_loadu_si128(line0.as_ptr().add(col * 4).cast::<__m128i>());
    let v1 = _mm_loadu_si128(line1.as_ptr().add(col * 4).cast::<__m128i>());
    // 每个 16 位通道放一个字节值：像素 0、1 在低半，像素 2、3 在高半。
    let lo = _mm_add_epi16(_mm_unpacklo_epi8(v0, zero), _mm_unpacklo_epi8(v1, zero));
    let hi = _mm_add_epi16(_mm_unpackhi_epi8(v0, zero), _mm_unpackhi_epi8(v1, zero));
    // 把像素 1 的四个通道搬到像素 0 再加，一个 2x2 块的和就落在低 4 个通道里。
    // 注意这里是 16 位分量的重排，和亮度那边 [s1,s0,s3,s2] 的 32 位模式不是一回事。
    const SWAP_64: i32 = 0b0100_1110;
    let pair = _mm_set1_epi16(2);
    let a = _mm_srli_epi16(
        _mm_add_epi16(_mm_add_epi16(lo, _mm_shuffle_epi32(lo, SWAP_64)), pair),
        2,
    );
    let b = _mm_srli_epi16(
        _mm_add_epi16(_mm_add_epi16(hi, _mm_shuffle_epi32(hi, SWAP_64)), pair),
        2,
    );
    // a 的低 64 位是块 0，b 的低 64 位是块 1；拼起来就是 [块0 B,G,R,A, 块1 B,G,R,A]。
    _mm_unpacklo_epi64(a, b)
}

/// 由两个块的平均 (B,G,R) 算出 4 个色度字节，按 U0,V0,U1,V1 的顺序放在返回值低 4 字节；PMADDWD 的中间乘积是 32 位，不会在 16 位里回绕。
///
/// # Safety
/// 输入必须是 `avg_two_blocks16` 的返回值（每 16 位通道一个 0~255 的值）。
#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn uv_four_bytes(blocks: core::arch::x86_64::__m128i) -> i32 {
    use std::arch::x86_64::*;
    let zero = _mm_setzero_si128();
    // 系数按通道顺序 B, G, R, A 排（不是公式里写的 R, G, B 顺序）：
    // U = (112B - 86G - 26R) >> 8 + 128，V = (-10B - 102G + 112R) >> 8 + 128。
    let cu = _mm_setr_epi16(112, -86, -26, 0, 112, -86, -26, 0);
    let cv = _mm_setr_epi16(-10, -102, 112, 0, -10, -102, 112, 0);
    let round = _mm_set1_epi32(128);
    let bias = _mm_set1_epi32(128);
    // madd 之后是 [B/G 项, R 项, B/G 项, R 项]，把相邻两路相加得到每个块的加权和。
    let u = scale_pairs(_mm_madd_epi16(blocks, cu), round, bias);
    let v = scale_pairs(_mm_madd_epi16(blocks, cv), round, bias);
    // u = [U0,U0,U1,U1]、v = [V0,V0,V1,V1]：每个像素占两个 32 位通道。
    // 交错后取每个像素的第一份，再两次 packus + 掩码挑出偶数位，得到 U0,V0,U1,V1。
    let lo = _mm_unpacklo_epi32(u, v);
    let hi = _mm_unpackhi_epi32(u, v);
    let inter = _mm_unpacklo_epi64(lo, hi);
    let as16 = _mm_packus_epi32(inter, zero);
    let masked = _mm_and_si128(as16, _mm_set1_epi16(0x00FF));
    _mm_cvtsi128_si32(_mm_packus_epi16(masked, zero))
}

/// 32 位加权和 → `((sum + 128) >> 8) + 128`，同像素的两份重复通道保留。
#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn scale_pairs(
    p: core::arch::x86_64::__m128i,
    round: core::arch::x86_64::__m128i,
    bias: core::arch::x86_64::__m128i,
) -> core::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let s = _mm_add_epi32(p, _mm_shuffle_epi32(p, 0b1011_0001));
    _mm_add_epi32(_mm_srai_epi32(_mm_add_epi32(s, round), 8), bias)
}

/// 4 个像素的亮度：返回的 __m128i 低 4 字节为 Y0..Y3，其余为 0。
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "sse2")]
unsafe fn y_four_pixels(
    v: core::arch::x86_64::__m128i,
    zero: core::arch::x86_64::__m128i,
    weights: core::arch::x86_64::__m128i,
    round: core::arch::x86_64::__m128i,
    bias: core::arch::x86_64::__m128i,
) -> core::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    // 低 8 字节 = 像素 0、1 的 B,G,R,A；高 8 字节 = 像素 2、3。
    let lo = _mm_unpacklo_epi8(v, zero);
    let hi = _mm_unpackhi_epi8(v, zero);
    // 用 madd 做乘加：PMADDWD 的中间乘积是 32 位，不会像 mullo_epi16 那样在 16 位里回绕（157*210 已超过 i16 上限）。
    let p0 = _mm_madd_epi16(lo, weights);
    let p1 = _mm_madd_epi16(hi, weights);
    // p0 = [16B0+157G0, 47R0, 16B1+157G1, 47R1]，把相邻两路相加得到像素 0、1 的分母。
    let s0 = _mm_add_epi32(p0, _mm_shuffle_epi32(p0, 0b1011_0001));
    let s1 = _mm_add_epi32(p1, _mm_shuffle_epi32(p1, 0b1011_0001));
    let y0 = _mm_add_epi32(_mm_srai_epi32(_mm_add_epi32(s0, round), 8), bias);
    let y1 = _mm_add_epi32(_mm_srai_epi32(_mm_add_epi32(s1, round), 8), bias);
    // 压到 16 位再压到字节，得到 [Y0,Y0,Y1,Y1,Y2,Y2,Y3,Y3]；用 0x00FF 清掉每个 16 位通道的高字节（丢掉重复那份）后再压一次，才是 4 个连续像素。
    let packed = _mm_packs_epi32(y0, y1);
    let bytes = _mm_packus_epi16(packed, zero);
    let even = _mm_and_si128(bytes, _mm_set1_epi16(0x00FF));
    _mm_packus_epi16(even, zero)
}

#[inline]
fn yuv_to_rgb(y: i32, u: i32, v: i32) -> (u8, u8, u8) {
    let c = (y - 16).max(0);
    let d = u - 128;
    let e = v - 128;
    // BT.709 逆变换：C = Y-16、D = U-128、E = V-128，8 位定点 1.164→298/256、1.793→459/256、0.213→55/256、0.533→136/256、2.112→541/256。
    // G 的两项不能对调：U 配 0.213、V 配 0.533，写反后饱和色整体发灰。
    let r = (298 * c + 459 * e + 128) >> 8;
    let g = (298 * c - 55 * d - 136 * e + 128) >> 8;
    let b = (298 * c + 541 * d + 128) >> 8;
    (clamp_u8(b), clamp_u8(g), clamp_u8(r))
}

/// 把一路 YUV 转成 BGRA8888。
///
/// # Safety
/// luma 必须指向可读的 YUV 缓冲区：前 coded_height 行每行 pitch 字节为 Y 平面，其后是色度平面（NV12 为交织 UV，I420/YV12 为两个 (coded_height/2) 行的平面）；pitch 允许为负（自下而上），色度按同方向寻址；out 长度不足时直接返回、不做任何写入。
pub(crate) unsafe fn yuv_to_bgra(
    format: YuvFormat,
    luma: *const u8,
    pitch: isize,
    coded_height: usize,
    width: usize,
    height: usize,
    out: &mut [u8],
) {
    if luma.is_null() || out.len() < width * height * 4 || coded_height == 0 {
        return;
    }
    let chroma = luma.offset(coded_height as isize * pitch);
    match format {
        // NV12 是硬解唯一直出的格式：走多线程 + 色度系数预计算的快路径。
        YuvFormat::Nv12 => nv12_to_bgra_into(luma, chroma, pitch, width, height, out),
        YuvFormat::I420 => {
            let v = chroma.offset((coded_height / 2) as isize * pitch);
            planar_to_bgra(luma, pitch, chroma, v, width, height, out);
        }
        YuvFormat::Yv12 => {
            let u = chroma.offset((coded_height / 2) as isize * pitch);
            planar_to_bgra(luma, pitch, u, chroma, width, height, out);
        }
    }
}

/// NV12 -> BGRA 的标量参考实现（逐像素、每像素重算色度系数）；快路径必须与它逐字节一致——平坦区域差 1 的取整误差会变成可见横条。
///
/// # Safety
/// 见 yuv_to_bgra 的说明。
#[allow(dead_code)]
unsafe fn nv12_to_bgra_scalar(
    chroma: *const u8,
    pitch: isize,
    luma: *const u8,
    width: usize,
    height: usize,
    out: &mut [u8],
) {
    let dst_base = out.as_mut_ptr();
    let mut row = 0usize;
    while row < height {
        let y_row = luma.offset(row as isize * pitch);
        let uv_row = chroma.offset((row / 2) as isize * pitch);
        let dst = dst_base.add(row * width * 4);
        let mut col = 0usize;
        while col < width {
            let yy = i32::from(*y_row.add(col));
            let uv = col & !1;
            let u = i32::from(*uv_row.add(uv));
            let v = i32::from(*uv_row.add(uv + 1));
            let (b, g, r) = yuv_to_rgb(yy, u, v);
            let p = col * 4;
            ptr::write(dst.add(p), b);
            ptr::write(dst.add(p + 1), g);
            ptr::write(dst.add(p + 2), r);
            ptr::write(dst.add(p + 3), 255);
            col += 1;
        }
        row += 1;
    }
}

/// 解码侧的线程数：与编码侧的 convert_threads 分开，因为这两个进程常常同机跑，
/// 各占满全部核心只会互相拖慢；HRAFNSPAN_HWDEC_THREADS 可强制指定（排障用）。
fn nv12_convert_threads(width: usize, height: usize) -> usize {
    if width * height < 1280 * 720 || height < 128 {
        return 1;
    }
    if let Ok(raw) = std::env::var("HRAFNSPAN_HWDEC_THREADS") {
        if let Ok(n) = raw.trim().parse::<usize>() {
            return n.clamp(1, 32);
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(4)
}

/// 把 [row_start, row_end) 这几行 NV12 转成 BGRA，写进调用方给的这一段输出；与标量版逐字节一致（乘法顺序不同但整数可交换），
/// 一对像素共用同一色度样本，U/V 的四项加权（459E、55D、136E、541D）每两像素只算一次，内层只剩一次乘法（298C）和三次加法。
#[allow(clippy::too_many_arguments)] // 内核式函数：行区间 + 平面参数，拆成结构体反而更难读
unsafe fn nv12_rows(
    luma: *const u8,
    chroma: *const u8,
    pitch: isize,
    width: usize,
    row_start: usize,
    row_end: usize,
    out: &mut [u8],
    stream: bool,
) {
    let dst_base = out.as_mut_ptr();
    for row in row_start..row_end {
        let y_row = luma.offset(row as isize * pitch);
        let uv_row = chroma.offset((row / 2) as isize * pitch);
        let dst = dst_base.add((row - row_start) * width * 4);
        // SSE2 一次吃 4 个像素，余下的尾巴（width%4 与奇数宽最后一个）才走标量。
        #[cfg(target_arch = "x86_64")]
        let done = nv12_row_sse2(y_row, uv_row, width, dst, stream);
        #[cfg(not(target_arch = "x86_64"))]
        let done = 0usize;
        nv12_tail_pixels(y_row, uv_row, done, width, dst);
    }
}

/// 一行里剩下的像素走标量，逐字节与参考实现一致。
unsafe fn nv12_tail_pixels(
    y_row: *const u8,
    uv_row: *const u8,
    from: usize,
    width: usize,
    dst: *mut u8,
) {
    for col in from..width {
        // 色度按 2x2 块共享：列号向下对齐到偶数。
        let uv = col & !1;
        let d = i32::from(*uv_row.add(uv)) - 128;
        let e = i32::from(*uv_row.add(uv + 1)) - 128;
        let c = (i32::from(*y_row.add(col)) - 16).max(0);
        let rc = 298 * c;
        let p = col * 4;
        ptr::write(dst.add(p), clamp_u8((rc + 541 * d + 128) >> 8));
        ptr::write(dst.add(p + 1), clamp_u8((rc - 55 * d - 136 * e + 128) >> 8));
        ptr::write(dst.add(p + 2), clamp_u8((rc + 459 * e + 128) >> 8));
        ptr::write(dst.add(p + 3), 255);
    }
}

/// 4 像素一组的 SSE2 内核，返回已处理的列数（4 的倍数）；与标量版逐字节一致（同为 rc=298c、三组整数权重、算术右移 8 位、饱和到 [0,255]），只是把四次标量乘加换成 pmaddwd，饱和交给 packss/packus。
///
/// # Safety
/// y_row、uv_row 至少可读 width 字节，dst 至少可写 width*4 字节。
#[cfg(target_arch = "x86_64")]
unsafe fn nv12_row_sse2(
    y_row: *const u8,
    uv_row: *const u8,
    width: usize,
    dst: *mut u8,
    stream: bool,
) -> usize {
    use core::arch::x86_64::*;
    let zero = _mm_setzero_si128();
    let mut col = 0usize;
    while col + 4 <= width {
        // 亮度：4 个 Y 字节 → u16 → c=max(Y-16,0) → rc=298c（4 个 32 位）。
        let yb = _mm_cvtsi32_si128(ptr::read_unaligned(y_row.add(col) as *const i32));
        let y16 = _mm_unpacklo_epi8(yb, zero);
        let c16 = _mm_max_epi16(_mm_sub_epi16(y16, _mm_set1_epi16(16)), zero);
        let rc = _mm_madd_epi16(_mm_unpacklo_epi16(c16, zero), _mm_set1_epi32(298));
        // 色度：u0 v0 u1 v1 → d=U-128、e=V-128，再各自复制一份对齐到两个像素。
        let uv4 = _mm_cvtsi32_si128(ptr::read_unaligned(uv_row.add(col) as *const i32));
        let uvd = _mm_sub_epi16(_mm_unpacklo_epi8(uv4, zero), _mm_set1_epi16(128));
        let d_dup = _mm_shufflelo_epi16(uvd, 0b1010_0000); // [d0,d0,d1,d1]
        let e_dup = _mm_shufflelo_epi16(uvd, 0b1111_0101); // [e0,e0,e1,e1]
        let bd = _mm_madd_epi16(_mm_unpacklo_epi16(d_dup, zero), _mm_set1_epi32(541));
        let gd = _mm_madd_epi16(_mm_unpacklo_epi16(d_dup, zero), _mm_set1_epi32(55));
        let ge = _mm_madd_epi16(_mm_unpacklo_epi16(e_dup, zero), _mm_set1_epi32(136));
        let re = _mm_madd_epi16(_mm_unpacklo_epi16(e_dup, zero), _mm_set1_epi32(459));
        let round = _mm_set1_epi32(128);
        let b32 = _mm_srai_epi32(_mm_add_epi32(_mm_add_epi32(rc, bd), round), 8);
        let g32 = _mm_srai_epi32(
            _mm_sub_epi32(_mm_add_epi32(rc, round), _mm_add_epi32(gd, ge)),
            8,
        );
        let r32 = _mm_srai_epi32(_mm_add_epi32(_mm_add_epi32(rc, re), round), 8);
        // 32 位 → 16 位 → 8 位，两次饱和正好等于 clamp(0,255)。
        let b8 = _mm_packus_epi16(_mm_packs_epi32(b32, b32), zero);
        let g8 = _mm_packus_epi16(_mm_packs_epi32(g32, g32), zero);
        let r8 = _mm_packus_epi16(_mm_packs_epi32(r32, r32), zero);
        let bg = _mm_unpacklo_epi8(b8, g8);
        let ra = _mm_unpacklo_epi8(r8, _mm_set1_epi8(-1));
        let pixel = _mm_unpacklo_epi16(bg, ra);
        let slot = dst.add(col * 4) as *mut __m128i;
        if stream {
            // 这块内存写完就交给 IPC，CPU 不会再读它：绕过缓存省掉 33 MB 的
            // 「读-改-写」流量（4K 单帧省下的带宽比转换本身还值钱）。
            _mm_stream_si128(slot, pixel);
        } else {
            _mm_storeu_si128(slot, pixel);
        }
        col += 4;
    }
    col
}

/// 整帧 NV12 -> BGRA：按行分带并行，输出与标量版逐字节一致；GPU 只回读 12.4 MB 的 NV12（BGRA 是 33 MB），颜色转换交给多核 CPU。
///
/// # Safety
/// luma 有 height 行、每行 pitch 字节，chroma 有 height/2 行、每行 pitch 字节；out 至少 width*height*4 字节。
pub(crate) unsafe fn nv12_to_bgra_into(
    luma: *const u8,
    chroma: *const u8,
    pitch: isize,
    width: usize,
    height: usize,
    out: &mut [u8],
) {
    if luma.is_null() || chroma.is_null() || width == 0 || height == 0 {
        return;
    }
    if out.len() < width * height * 4 {
        return;
    }
    // 输出写完后只被 IPC 读走，可以用非临时写：但要求每行 16 字节对齐。
    let stream = width.is_multiple_of(4) && (out.as_ptr() as usize).is_multiple_of(16);
    let threads = nv12_convert_threads(width, height);
    // 小画面/行数太少时线程调度比转换本身贵。
    if threads <= 1 || height < 128 || conversion_pool().is_none() {
        nv12_rows(luma, chroma, pitch, width, 0, height, out, stream);
        #[cfg(target_arch = "x86_64")]
        core::arch::x86_64::_mm_sfence();
        return;
    }
    let band = height.div_ceil(threads).max(1);
    // 裸指针不是 Send：转成地址交给线程，在闭包里再换回来。
    let luma_addr = luma as usize;
    let chroma_addr = chroma as usize;
    conversion_pool().unwrap().scope(|scope| {
        for (index, chunk) in out.chunks_mut(band * width * 4).enumerate() {
            let start = index * band;
            let end = (start + band).min(height);
            scope.spawn(move |_| {
                // SAFETY: 每个线程只写自己那一段 out（chunk 与行区间一一对应），
                // 两个源平面只读，跨线程共享是安全的。
                unsafe {
                    nv12_rows(
                        luma_addr as *const u8,
                        chroma_addr as *const u8,
                        pitch,
                        width,
                        start,
                        end,
                        chunk,
                        stream,
                    );
                    // 非临时写对其他核可见之前必须过一次 sfence。
                    #[cfg(target_arch = "x86_64")]
                    core::arch::x86_64::_mm_sfence();
                }
            });
        }
    });
}

/// I420/YV12 -> BGRA；u、v 分别是两个色度平面首行。
///
/// # Safety
/// 见 yuv_to_bgra 的说明；u、v 平面各自可读 (height/2) 行、每行 pitch 字节。
unsafe fn planar_to_bgra(
    luma: *const u8,
    pitch: isize,
    u_plane: *const u8,
    v_plane: *const u8,
    width: usize,
    height: usize,
    out: &mut [u8],
) {
    let dst_base = out.as_mut_ptr();
    let mut row = 0usize;
    while row < height {
        let y_row = luma.offset(row as isize * pitch);
        let u_row = u_plane.offset((row / 2) as isize * pitch);
        let v_row = v_plane.offset((row / 2) as isize * pitch);
        let dst = dst_base.add(row * width * 4);
        let mut col = 0usize;
        while col < width {
            let yy = i32::from(*y_row.add(col));
            let c = col / 2;
            let u = i32::from(*u_row.add(c));
            let v = i32::from(*v_row.add(c));
            let (b, g, r) = yuv_to_rgb(yy, u, v);
            let p = col * 4;
            ptr::write(dst.add(p), b);
            ptr::write(dst.add(p + 1), g);
            ptr::write(dst.add(p + 2), r);
            ptr::write(dst.add(p + 3), 255);
            col += 1;
        }
        row += 1;
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 参考实现（逐像素标量）。快路径必须与它逐字节一致——屏幕内容里通道差异小时，
    /// 差 1 的取整误差会在平坦区域变成可见的横条。
    fn reference_bgra_to_nv12(bgra: &[u8], stride: usize, width: usize, height: usize) -> Vec<u8> {
        let y_size = width * height;
        let mut out = vec![0u8; y_size + y_size / 2];
        {
            let (y_plane, uv_plane) = out.split_at_mut(y_size);
            for row in 0..height {
                for col in 0..width {
                    let p = row * stride + col * 4;
                    let b = i32::from(bgra[p]);
                    let g = i32::from(bgra[p + 1]);
                    let r = i32::from(bgra[p + 2]);
                    y_plane[row * width + col] =
                        clamp_u8(((47 * r + 157 * g + 16 * b + 128) >> 8) + 16);
                }
            }
            for row in (0..height).step_by(2) {
                for col in (0..width).step_by(2) {
                    let mut sum = [0i32; 3];
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let p = (row + dy) * stride + (col + dx) * 4;
                            sum[0] += i32::from(bgra[p]);
                            sum[1] += i32::from(bgra[p + 1]);
                            sum[2] += i32::from(bgra[p + 2]);
                        }
                    }
                    let b = (sum[0] + 2) >> 2;
                    let g = (sum[1] + 2) >> 2;
                    let r = (sum[2] + 2) >> 2;
                    let uv = (row / 2) * width + col;
                    uv_plane[uv] = clamp_u8(((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128);
                    uv_plane[uv + 1] = clamp_u8(((112 * r - 102 * g - 10 * b + 128) >> 8) + 128);
                }
            }
        }
        out
    }

    /// 造一帧带渐变的 BGRA：纯色测不出通道错位，随机数据又不好核对。
    fn gradient_frame(width: usize, height: usize) -> (Vec<u8>, usize) {
        let stride = width * 4;
        let mut bgra = vec![0u8; stride * height];
        for row in 0..height {
            for col in 0..width {
                let p = row * stride + col * 4;
                let r = (col * 3) as u8;
                let g = (row * 5) as u8;
                let b = ((col + row) * 7) as u8;
                bgra[p] = b;
                bgra[p + 1] = g;
                bgra[p + 2] = r;
                bgra[p + 3] = 255;
            }
        }
        (bgra, stride)
    }

    /// 出问题时手动跑：cargo test -p hrafnspan-codec -- --ignored debug_mismatch --nocapture
    #[test]
    #[ignore]
    fn debug_mismatch() {
        // 出问题时先跑这个：把第一处不一致的索引和前后几字节打出来，比对着看是亮度还是色度。
        let (w, h) = (16usize, 8usize);
        let (bgra, stride) = gradient_frame(w, h);
        let mut got = Vec::new();
        bgra_to_nv12(&bgra, stride, w, h, &mut got);
        let want = reference_bgra_to_nv12(&bgra, stride, w, h);
        let mut shown = 0;
        for i in 0..got.len() {
            if got[i] != want[i] {
                let plane = if i < w * h { "Y" } else { "UV" };
                println!("idx={i} plane={plane} got={} want={}", got[i], want[i]);
                shown += 1;
                if shown > 12 {
                    break;
                }
            }
        }
        println!("dims {w}x{h} y_bytes={}", w * h);
    }
    #[test]
    fn nv12_conversion_matches_scalar_reference() {
        for (w, h) in [(2usize, 2usize), (16, 8), (66, 34), (1920, 64)] {
            let (bgra, stride) = gradient_frame(w, h);
            let mut got = Vec::new();
            bgra_to_nv12(&bgra, stride, w, h, &mut got);
            assert_eq!(
                got,
                reference_bgra_to_nv12(&bgra, stride, w, h),
                "{w}x{h} 与标量参考不一致"
            );
        }
    }

    /// 造一帧 NV12：Y 用行列渐变，UV 每个 2x2 块一个值。
    fn gradient_nv12(width: usize, height: usize) -> (Vec<u8>, usize) {
        // 色度行要放得下 ceil(width/2)*2 字节，所以 pitch 取偶数向上取整。
        let pitch = (width + 1) & !1;
        let y_size = pitch * height;
        let uv_rows = height.div_ceil(2);
        let mut buf = vec![0u8; y_size + pitch * uv_rows];
        for row in 0..height {
            for col in 0..width {
                buf[row * pitch + col] = ((col * 7 + row * 3) % 256) as u8;
            }
        }
        for row in 0..uv_rows {
            for c in 0..pitch / 2 {
                let uv = y_size + row * pitch + c * 2;
                buf[uv] = ((c * 11 + row * 5) % 256) as u8;
                buf[uv + 1] = ((c * 13 + row * 17) % 256) as u8;
            }
        }
        (buf, pitch)
    }

    /// 多线程 + 色度预计算的新路径必须与逐像素标量参考逐字节一致。
    #[test]
    fn nv12_to_bgra_matches_scalar_reference() {
        for (w, h) in [
            (2usize, 2usize),
            (16, 8),
            (66, 34),
            (1920, 64),
            (1920, 720),
            (7, 5),
            (1279, 129),
        ] {
            let (buf, pitch) = gradient_nv12(w, h);
            let y_size = pitch * h;
            let mut got = vec![0u8; w * h * 4];
            let mut want = vec![0u8; w * h * 4];
            // SAFETY: 缓冲区按 pitch 行距造好，Y 平面 h 行、UV 平面 h/2 行均可读。
            unsafe {
                nv12_to_bgra_into(
                    buf.as_ptr(),
                    buf.as_ptr().add(y_size),
                    pitch as isize,
                    w,
                    h,
                    &mut got,
                );
                nv12_to_bgra_scalar(
                    buf.as_ptr().add(y_size),
                    pitch as isize,
                    buf.as_ptr(),
                    w,
                    h,
                    &mut want,
                );
            }
            assert_eq!(got, want, "{w}x{h} 与标量参考不一致");
        }
    }

    /// 手动跑：cargo test -p hrafnspan-codec --release -- --ignored nv12_convert_bench --nocapture
    #[test]
    #[ignore]
    fn nv12_convert_bench() {
        let (w, h) = (3840usize, 2160usize);
        let (buf, pitch) = gradient_nv12(w, h);
        let y_size = pitch * h;
        let mut out = vec![0u8; w * h * 4];
        for _ in 0..3 {
            // SAFETY: 同上面的测试。
            unsafe {
                nv12_to_bgra_into(
                    buf.as_ptr(),
                    buf.as_ptr().add(y_size),
                    pitch as isize,
                    w,
                    h,
                    &mut out,
                );
            }
        }
        println!(
            "threads: {:?}",
            std::thread::available_parallelism().map(|n| n.get())
        );
        let start = std::time::Instant::now();
        // SAFETY: 单线程对照。
        unsafe {
            nv12_rows(
                buf.as_ptr(),
                buf.as_ptr().add(y_size),
                pitch as isize,
                w,
                0,
                h,
                &mut out,
                false,
            );
        }
        println!(
            "nv12 单线程 3840x2160: {:.0} us/帧",
            start.elapsed().as_secs_f64() * 1e6
        );
        let rounds = 10;
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            // SAFETY: 同上。
            unsafe {
                nv12_to_bgra_into(
                    buf.as_ptr(),
                    buf.as_ptr().add(y_size),
                    pitch as isize,
                    w,
                    h,
                    &mut out,
                );
            }
        }
        println!(
            "nv12_to_bgra 3840x2160: {:.0} us/帧",
            start.elapsed().as_secs_f64() * 1e6 / rounds as f64
        );
        std::hint::black_box(&out);
    }

    /// 奇数宽高不能越界写：真机上外接屏可能是 1081 行这种裁剪分辨率。
    #[test]
    fn odd_size_does_not_panic() {
        let (bgra, stride) = gradient_frame(9, 5);
        let mut got = Vec::new();
        bgra_to_nv12(&bgra, stride, 9, 5, &mut got);
        assert_eq!(got.len(), 9 * 5 + 9 * 5 / 2);
    }

    /// 手动跑：cargo test -p hrafnspan-codec --release -- --ignored convert_bench --nocapture
    #[test]
    #[ignore]
    fn convert_bench() {
        let (bgra, stride) = gradient_frame(1920, 1080);
        let mut dst = Vec::new();
        for _ in 0..5 {
            bgra_to_nv12(&bgra, stride, 1920, 1080, &mut dst);
        }
        let rounds = 30;
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            bgra_to_nv12(&bgra, stride, 1920, 1080, &mut dst);
        }
        let per = start.elapsed().as_secs_f64() * 1e6 / rounds as f64;
        println!("bgra_to_nv12 1920x1080: {per:.0} us/帧");
    }

    /// 分段计时：亮度与色度分别多快（决定下一步优化谁）。
    #[test]
    #[ignore]
    fn convert_bench_phases() {
        let (bgra, stride) = gradient_frame(1920, 1080);
        let bgra = std::hint::black_box(bgra);
        let mut y_plane = vec![0u8; 1920 * 1080];
        let rounds = 30;
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            for row in 0..1080 {
                let line = &bgra[row * stride..row * stride + 1920 * 4];
                let dst = &mut y_plane[row * 1920..(row + 1) * 1920];
                #[cfg(target_arch = "x86_64")]
                unsafe {
                    y_row_sse2(line, dst);
                }
            }
        }
        println!(
            "亮度: {:.0} us/帧",
            start.elapsed().as_secs_f64() * 1e6 / rounds as f64
        );
        std::hint::black_box(&y_plane);

        let start = std::time::Instant::now();
        let mut uv = vec![0u8; 1920 * 540];
        for _ in 0..rounds {
            for row in (0..1080).step_by(2) {
                let line0 = &bgra[row * stride..row * stride + 1920 * 4];
                let line1 = &bgra[(row + 1) * stride..(row + 1) * stride + 1920 * 4];
                let uv_row = (row / 2) * 1920;
                for col in (0..1920).step_by(2) {
                    let p = col * 4;
                    let b0 = i32::from(line0[p]);
                    let g0 = i32::from(line0[p + 1]);
                    let r0 = i32::from(line0[p + 2]);
                    let b1 = i32::from(line0[p + 4]);
                    let g1 = i32::from(line0[p + 5]);
                    let r1 = i32::from(line0[p + 6]);
                    let b2 = i32::from(line1[p]);
                    let g2 = i32::from(line1[p + 1]);
                    let r2 = i32::from(line1[p + 2]);
                    let b3 = i32::from(line1[p + 4]);
                    let g3 = i32::from(line1[p + 5]);
                    let r3 = i32::from(line1[p + 6]);
                    let r = (r0 + r1 + r2 + r3 + 2) >> 2;
                    let g = (g0 + g1 + g2 + g3 + 2) >> 2;
                    let b = (b0 + b1 + b2 + b3 + 2) >> 2;
                    uv[uv_row + col] = (((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128) as u8;
                    uv[uv_row + col + 1] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
                }
            }
        }
        println!(
            "色度: {:.0} us/帧",
            start.elapsed().as_secs_f64() * 1e6 / rounds as f64
        );
        std::hint::black_box(&uv);
    }
}
