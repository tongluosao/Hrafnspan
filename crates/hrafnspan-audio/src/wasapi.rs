//! Windows 上的系统声音采集（WASAPI 回环）与播放。
//!
//! 回环：拿**渲染**端点（eRender）开 IAudioClient 并加 `AUDCLNT_STREAMFLAGS_LOOPBACK`，
//! 即可拿到正在播放的声音而不需虚拟声卡驱动；代价是只能拿到混音结果，无法按应用分离。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::{
    AudioError, AudioSink, AudioSource, PcmChunk, CHANNELS, FRAME_INTERLEAVED, SAMPLE_RATE,
};

/// 缓冲时长（100 ns 单位）：100 ms。太小会频繁下溢，太大会把延迟顶上去。
const BUFFER_HNS: i64 = 1_000_000;
/// 每块的等待上限：一次拿不到就等下一次，绝不忙等。
const POLL_MS: u32 = 2;

fn com_scope() -> Result<(), AudioError> {
    // SAFETY: CoInitializeEx 只影响调用线程的 COM 单元；重复调用返回 S_FALSE，无害。
    // 用 MTA 是因为采集线程与写入线程可能不同，MTA 下对象可跨线程直接调用。
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_err() && hr.0 != 1 {
        return Err(AudioError::Unsupported(format!("COM 初始化失败: {hr:?}")));
    }
    Ok(())
}

/// 混音格式的格式标签：windows crate 只导出了 PCM，另外两个自己写。
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

/// 设备混音格式（共享模式的唯一合法格式）：WASAPI **只接受**它，自造 48k/立体声/16 位往往
/// 直接失败（AUDCLNT_E_UNSUPPORTED_FORMAT），所以采集与播放都先 GetMixFormat 再与内部格式互转。
#[derive(Clone, Copy, Debug)]
struct CaptureFormat {
    rate: u32,
    channels: u16,
    /// 混音格式常见 32 位浮点（WAVE_FORMAT_IEEE_FLOAT），也可能是 16 位整数。
    float32: bool,
    /// 容器位深（WAVEFORMATEX::wBitsPerSample），与 `float32` **正交**：32 位整数（含 24-in-32）与
    /// 32 位浮点都合法；24/32 位整数容器一律不能按 16 位读。
    bits: u16,
    /// 一帧的字节数（WAVEFORMATEX::nBlockAlign）。24 位打包是 3×声道、
    /// 24-in-32 是 4×声道，所以不能按「声道数 × 位深 / 8」自己推。
    block_align: u16,
    /// 原始格式标签，诊断日志里要原样打出来才能判断到底走的哪条分支。
    tag: u16,
}

impl CaptureFormat {
    /// 一个设备帧占多少字节（交错排列的所有声道）。
    fn frame_bytes(&self) -> usize {
        if self.block_align > 0 {
            return self.block_align as usize;
        }
        self.channels as usize * (self.bits as usize / 8).max(1)
    }

    fn describe(&self) -> String {
        let kind = if self.float32 {
            "float"
        } else if self.tag == WAVE_FORMAT_EXTENSIBLE_TAG {
            "pcm(extensible)"
        } else {
            "pcm"
        };
        format!(
            "{} Hz / {} 声道 / {}-bit {} / 帧 {} 字节 / tag 0x{:04X}",
            self.rate,
            self.channels,
            self.bits,
            kind,
            self.frame_bytes(),
            self.tag
        )
    }
}

/// 从设备的混音格式指针里取出我们关心的字段。
///
/// # Safety
/// 调用方必须保证 `fmt` 指向一个有效的、活着的 WAVEFORMATEX（GetMixFormat 的返回值）。
unsafe fn read_mix_format(fmt: *const WAVEFORMATEX) -> CaptureFormat {
    let tag = (*fmt).wFormatTag;
    // WAVE_FORMAT_EXTENSIBLE 时要看子格式 GUID 才能分清浮点与整数。
    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00aa00389b71}，即
    // Data1=0x00000003、Data3=0x0010、Data4=[0x80,0x00,0xaa,0x00,0x38,0x9b,0x71]（别把 Data3 当 Data4[0]）。
    let float32 = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG {
        true
    } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG {
        let ext = fmt.cast::<windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE>();
        let sub = (*ext).SubFormat;
        sub.data1 == 0x0000_0003 && sub.data3 == 0x0010 && sub.data4[0] == 0x80
    } else {
        false
    };
    CaptureFormat {
        rate: (*fmt).nSamplesPerSec,
        channels: (*fmt).nChannels,
        float32,
        bits: (*fmt).wBitsPerSample,
        block_align: (*fmt).nBlockAlign,
        tag,
    }
}

/// 诊断用：原样打印默认渲染端点的混音格式字段与缓冲大小；位深、是否 EXTENSIBLE、子格式共同决定解析方式。
pub fn probe_format() -> Result<String, AudioError> {
    com_scope()?;
    // SAFETY: 指针在函数内取得、读完立刻 CoTaskMemFree，不跨调用保留裸指针。
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| AudioError::Unsupported(format!("拿设备枚举器失败: {e}")))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| AudioError::Unsupported(format!("没有默认播放设备: {e}")))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| AudioError::Unsupported(format!("激活音频客户端失败: {e}")))?;
        let mix = client
            .GetMixFormat()
            .map_err(|e| AudioError::Unsupported(format!("取混音格式失败: {e}")))?;
        let fmt = read_mix_format(mix);
        // WAVEFORMATEX 是 1 字节对齐的 packed 结构：字段必须先按值拷进局部变量，
        // 直接把它们交给 format! 会生成「对未对齐字段的引用」（E0793，未定义行为）。
        let wf: WAVEFORMATEX = std::ptr::read_unaligned(mix);
        // 每个字段再单独按值取一次：packed 结构的字段连「按引用传给 format!」都不行。
        let tag = wf.wFormatTag;
        let ch = wf.nChannels;
        let rate = wf.nSamplesPerSec;
        let bits = wf.wBitsPerSample;
        let block_align = wf.nBlockAlign;
        let avg = wf.nAvgBytesPerSec;
        let cbsize = wf.cbSize;
        let mut out = format!(
            "tag=0x{tag:04X} channels={ch} rate={rate} bits={bits} blockAlign={block_align} avgBytesPerSec={avg} cbSize={cbsize}"
        );
        if tag == WAVE_FORMAT_EXTENSIBLE_TAG {
            let ext: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE =
                std::ptr::read_unaligned(mix.cast());
            let valid_bits = ext.Samples.wValidBitsPerSample;
            let mask = ext.dwChannelMask;
            let sub = ext.SubFormat;
            out.push_str(&format!(
                " validBits={valid_bits} channelMask=0x{mask:X} subFormat={sub:?}"
            ));
        }
        out.push_str(&format!(
            " | 解析为: {} | bufferFrames={}",
            fmt.describe(),
            client.GetBufferSize().unwrap_or(0)
        ));
        CoTaskMemFree(Some(mix as *const core::ffi::c_void));
        Ok(out)
    }
}

/// 诊断：把回环采集到的**原始字节**原样落盘（不做格式解释），返回设备格式字段、每包 flags 统计与前几包字节。
pub fn dump_raw_loopback(path: &std::path::Path, ms: u64) -> Result<String, AudioError> {
    use std::io::Write as _;
    com_scope()?;
    let mut summary = probe_format()?;
    // SAFETY: 指针在函数内取得，ReleaseBuffer 之后不再访问。
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| AudioError::Unsupported(format!("拿设备枚举器失败: {e}")))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| AudioError::Unsupported(format!("没有默认播放设备: {e}")))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| AudioError::Unsupported(format!("激活音频客户端失败: {e}")))?;
        let mix = client
            .GetMixFormat()
            .map_err(|e| AudioError::Unsupported(format!("取混音格式失败: {e}")))?;
        let format = read_mix_format(mix);
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                BUFFER_HNS,
                0,
                mix,
                None,
            )
            .map_err(|e| AudioError::Unsupported(format!("初始化采集失败: {e}")))?;
        CoTaskMemFree(Some(mix as *const core::ffi::c_void));
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| AudioError::Unsupported(format!("取采集接口失败: {e}")))?;
        client
            .Start()
            .map_err(|e| AudioError::Unsupported(format!("启动采集失败: {e}")))?;
        let mut file = std::fs::File::create(path)?;
        let began = std::time::Instant::now();
        let frame_bytes = format.frame_bytes();
        let (mut packets, mut frames_total, mut written) = (0u64, 0u64, 0u64);
        let (mut silent, mut disc) = (0u64, 0u64);
        let mut heads: Vec<String> = Vec::new();
        while began.elapsed().as_millis() < ms as u128 {
            let frames = capture
                .GetNextPacketSize()
                .map_err(|e| AudioError::Io(format!("取包大小失败: {e}")))?;
            if frames == 0 {
                std::thread::sleep(std::time::Duration::from_millis(POLL_MS as u64));
                continue;
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut got: u32 = 0;
            let mut flags: u32 = 0;
            capture
                .GetBuffer(&mut data, &mut got, &mut flags, None, None)
                .map_err(|e| AudioError::Io(format!("取包失败: {e}")))?;
            if flags & BUFFERFLAGS_SILENT != 0 {
                silent += 1;
            }
            if flags & BUFFERFLAGS_DATA_DISCONTINUITY != 0 {
                disc += 1;
            }
            if !data.is_null() && got > 0 {
                if heads.len() < 4 {
                    let n = 24.min(got as usize * frame_bytes);
                    let bytes = std::slice::from_raw_parts(data, n);
                    heads.push(
                        bytes
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<Vec<_>>()
                            .join(" "),
                    );
                }
                let n = got as usize * frame_bytes;
                let bytes = std::slice::from_raw_parts(data, n);
                file.write_all(bytes)?;
                written += n as u64;
            }
            capture
                .ReleaseBuffer(got)
                .map_err(|e| AudioError::Io(format!("释放包失败: {e}")))?;
            packets += 1;
            frames_total += got as u64;
        }
        let _ = client.Stop();
        summary.push_str(&format!(
            "\nraw: file={} packets={packets} frames={frames_total} bytes={written} silent={silent} discontinuity={disc} frameBytes={frame_bytes}",
            path.display()
        ));
        for (i, h) in heads.iter().enumerate() {
            summary.push_str(&format!("\nraw-head[{i}]: {h}"));
        }
        Ok(summary)
    }
}

/// WASAPI 采集的两条路径：系统声音从**渲染**端点取并加 LOOPBACK，麦克风从**采集**端点取且不加。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureFlow {
    /// 采正在播放的声音：渲染端点 + LOOPBACK。
    Loopback,
    /// 采麦克风：采集端点，不加 LOOPBACK。
    Microphone,
}

impl CaptureFlow {
    /// 日志与统计里用的后端名，一眼能看出采的是麦克风还是系统声音。
    fn backend(self) -> &'static str {
        match self {
            Self::Loopback => "wasapi-loopback",
            Self::Microphone => "wasapi-mic",
        }
    }
}

/** WASAPI 采集源。 */
pub struct WasapiSource {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// 已攒下但还不够一帧 20 ms 的交错采样。
    pending: Vec<i16>,
    /// 设备混音格式（采集到的是这个格式，转成内部 48 kHz 立体声 16 位再入队）。
    format: CaptureFormat,
    /// 重采样进度（0..1 表示落在"上一帧 → 当前帧"之间的位置）。
    resample_t: f64,
    /// 重采样需要保留上一个输入帧（立体声）。
    resample_prev: (f32, f32),
    flow: CaptureFlow,
    started: AtomicBool,
    dropped_packets: u64,
}

/// GetBuffer 的 flags 位：0x2 = 该包是静音；置位时**缓冲区内容未定义**，不能当音频编码出去。
const BUFFERFLAGS_SILENT: u32 = 0x2;
/// 0x1 = 时间轴上有缺口（丢包/设备切换），只用于统计。
const BUFFERFLAGS_DATA_DISCONTINUITY: u32 = 0x1;

impl CaptureFormat {
    /// 一个**声道**的采样占多少字节：帧字节数摊到声道上，24 位打包就是 3。
    fn sample_bytes(&self) -> usize {
        let channels = self.channels.max(1) as usize;
        (self.frame_bytes() / channels).max(1)
    }

    /// 读一帧里的第 `index` 个采样，归一化到 -1.0..1.0；必须按**设备混音格式**解释
    /// （浮点/16 位/24 位打包/32 位整数的字节数与缩放系数各不相同）。
    ///
    /// # Safety
    /// `base` 必须指向至少 `(index+1) * sample_bytes()` 字节的有效缓冲。
    unsafe fn read_sample(&self, base: *const u8, index: usize) -> f32 {
        let p = base.add(index * self.sample_bytes());
        if self.float32 {
            return *(p as *const f32);
        }
        match self.bits {
            16 => *(p as *const i16) as f32 / 32768.0,
            // 24 位打包（3 字节小端）：先拼成 32 位再把符号位补回去。
            24 => {
                let raw = (*p as u32) | ((*p.add(1) as u32) << 8) | ((*p.add(2) as u32) << 16);
                let signed = ((raw as i32) << 8) >> 8;
                signed as f32 / 8_388_608.0
            }
            // 32 位整数容器（含 24-in-32）：按容器位宽缩放。validBits < 32 时
            // 我们的假设是样本对齐在容器高位（WASAPI 共享模式的常态），
            // 若某驱动改成低位对齐只会整体偏小 2^n，不会变成噪声。
            32 => *(p as *const i32) as f32 / 2_147_483_648.0,
            _ => 0.0,
        }
    }
}

impl WasapiSource {
    /// 系统声音回环。
    pub fn loopback() -> Result<Self, AudioError> {
        Self::open(CaptureFlow::Loopback)
    }

    /// 默认麦克风。没有麦克风时报 Unsupported，上层据此不发送语音。
    pub fn microphone() -> Result<Self, AudioError> {
        Self::open(CaptureFlow::Microphone)
    }

    fn open(flow: CaptureFlow) -> Result<Self, AudioError> {
        com_scope()?;
        let (data_flow, flags) = match flow {
            CaptureFlow::Loopback => (eRender, AUDCLNT_STREAMFLAGS_LOOPBACK),
            CaptureFlow::Microphone => (eCapture, 0u32),
        };
        // SAFETY: 所有指针都在本函数内取得并立刻交给智能指针包装（windows crate 的
        // COM 包装会在 Drop 时 Release），不跨线程共享裸指针。
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| AudioError::Unsupported(format!("拿设备枚举器失败: {e}")))?;
            let device = enumerator
                .GetDefaultAudioEndpoint(data_flow, eConsole)
                .map_err(|e| AudioError::Unsupported(format!("没有默认音频设备: {e}")))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| AudioError::Unsupported(format!("激活音频客户端失败: {e}")))?;
            // 共享模式只接受设备混音格式；自己写死 48k/立体声/16 位在麦克风上必然失败。
            // 混音格式挂在音频客户端上（不是设备上）：先 Activate 再问。
            let mix = client
                .GetMixFormat()
                .map_err(|e| AudioError::Unsupported(format!("取设备混音格式失败: {e}")))?;
            // SAFETY: mix 由 GetMixFormat 分配，在本函数内有效；读完后立刻释放。
            let format = read_mix_format(mix);
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, mix, None)
                .map_err(|e| {
                    AudioError::Unsupported(format!(
                        "初始化采集失败（设备格式 {}）: {e}",
                        format.describe()
                    ))
                })?;
            // 混音格式块由 COM 分配，读完必须还回去，否则每次开麦都漏一小块。
            // SAFETY: mix 来自 GetMixFormat（CoTaskMemAlloc），只释放一次。
            windows::Win32::System::Com::CoTaskMemFree(Some(mix as *const core::ffi::c_void));
            let capture: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| AudioError::Unsupported(format!("取采集接口失败: {e}")))?;
            client
                .Start()
                .map_err(|e| AudioError::Unsupported(format!("启动回环采集失败: {e}")))?;
            tracing::info!(
                backend = flow.backend(),
                device_format = %format.describe(),
                sample_rate = SAMPLE_RATE,
                channels = CHANNELS,
                "音频采集已启动"
            );
            Ok(Self {
                format,
                resample_t: 0.0,
                resample_prev: (0.0, 0.0),
                client,
                capture,
                pending: Vec::with_capacity(FRAME_INTERLEAVED),
                flow,
                started: AtomicBool::new(true),
                dropped_packets: 0,
            })
        }
    }

    /// 把驱动里攒着的包全部取出来，转成 48 kHz 立体声 16 位后拼进 `pending`：
    /// 按设备格式解析 → 上混立体声 → 重采样 48 kHz（Opus 只吃 48 kHz 立体声）。
    fn drain(&mut self) -> Result<(), AudioError> {
        loop {
            // SAFETY: GetBuffer 返回的指针只在 ReleaseBuffer 之前有效，
            // 这里立刻拷贝到 Vec 再释放，不做任何跨调用保留。
            unsafe {
                let frames = self
                    .capture
                    .GetNextPacketSize()
                    .map_err(|e| AudioError::Io(format!("取包大小失败: {e}")))?;
                if frames == 0 {
                    return Ok(());
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut got: u32 = 0;
                let mut flags: u32 = 0;
                self.capture
                    .GetBuffer(&mut data, &mut got, &mut flags, None, None)
                    .map_err(|e| AudioError::Io(format!("取包失败: {e}")))?;
                // SILENT 表示"这一包是静音，缓冲区内容未定义"：必须当静音处理，
                // 绝不能读缓冲区（读了就是把驱动残留的垃圾编码出去）。
                let silent = flags & BUFFERFLAGS_SILENT != 0;
                if flags & BUFFERFLAGS_DATA_DISCONTINUITY != 0 {
                    self.dropped_packets = self.dropped_packets.saturating_add(1);
                }
                if got > 0 && (silent || !data.is_null()) {
                    self.convert(data, got, silent);
                }
                self.capture
                    .ReleaseBuffer(got)
                    .map_err(|e| AudioError::Io(format!("释放包失败: {e}")))?;
            }
        }
    }

    /// 把一块原始设备数据转成 48 kHz 立体声 i16 追加到 `pending`；重采样用线性插值——
    /// 语音带宽窄、混叠在 8 kHz 以上，不值得为此引入重采样库。
    fn convert(&mut self, data: *mut u8, frames: u32, silent: bool) {
        let channels = self.format.channels.max(1) as usize;
        let step = self.format.rate as f64 / SAMPLE_RATE as f64;
        let mut t_frac = self.resample_t;
        let mut prev = self.resample_prev;
        // SAFETY: data 指向 frames * channels 个采样，格式由设备混音格式决定，
        // 在本函数内读完后调用方立刻 ReleaseBuffer。silent 时**不读** data
        // （此时它的内容是未定义的），只按同样的帧数推进时间轴。
        unsafe {
            for i in 0..frames as usize {
                let (l, r) = if silent {
                    (0.0f32, 0.0f32)
                } else {
                    let l = self.format.read_sample(data, i * channels);
                    let r = if channels > 1 {
                        self.format.read_sample(data, i * channels + 1)
                    } else {
                        l
                    };
                    (l, r)
                };
                // 在当前区间里按进度插值到 48 kHz。
                while t_frac < 1.0 {
                    let ol = prev.0 + (l - prev.0) * t_frac as f32;
                    let or = prev.1 + (r - prev.1) * t_frac as f32;
                    self.pending.push((ol.clamp(-1.0, 1.0) * 32767.0) as i16);
                    self.pending.push((or.clamp(-1.0, 1.0) * 32767.0) as i16);
                    t_frac += step;
                }
                t_frac -= 1.0;
                prev = (l, r);
            }
        }
        self.resample_t = t_frac;
        self.resample_prev = prev;
    }
}

// SAFETY: 内部是 COM 接口指针（windows crate 标记为 !Send）：每个实例只在采集线程上使用。
// RenderSink 内部不含 COM 指针，天然 Send，无需处理。
unsafe impl Send for WasapiSource {}

impl AudioSource for WasapiSource {
    fn backend(&self) -> &'static str {
        self.flow.backend()
    }

    fn next_chunk(&mut self, timeout_ms: u32) -> Result<Option<PcmChunk>, AudioError> {
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms as u64);
        loop {
            self.drain()?;
            if self.pending.len() >= FRAME_INTERLEAVED {
                let rest = self.pending.split_off(FRAME_INTERLEAVED);
                let chunk = std::mem::replace(&mut self.pending, rest);
                return Ok(Some(PcmChunk::new(chunk)));
            }
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(std::time::Duration::from_millis(POLL_MS as u64));
        }
    }
}

impl Drop for WasapiSource {
    fn drop(&mut self) {
        if self.started.swap(false, Ordering::Relaxed) {
            // SAFETY: 只是停止采集；Stop 对未启动的客户端也安全。
            unsafe {
                let _ = self.client.Stop();
            }
        }
        if self.dropped_packets > 0 {
            tracing::debug!(
                gaps = self.dropped_packets,
                "采集时间轴出现过不连续（设备切换或被抢占）"
            );
        }
        // SAFETY: 与 com_scope 的初始化配对；每线程都要配对，这里对应的就是采集线程。
        unsafe { CoUninitialize() };
    }
}

/// 把内部格式（48 kHz / 立体声）的帧线性插值到设备采样率。
/// `pos` 是跨块保持的相位（0 = 上一块末帧，1 = 本块第一帧）：块边界因此不出现咔哒声，代价约 0.02 ms 延迟。
fn resample_block(prev: (f32, f32), samples: &[i16], rate: u32, pos: &mut f64) -> Vec<(f32, f32)> {
    let n_in = samples.len() / CHANNELS as usize;
    if n_in == 0 || rate == 0 {
        return Vec::new();
    }
    let step = SAMPLE_RATE as f64 / rate as f64;
    let mut ext: Vec<(f32, f32)> = Vec::with_capacity(n_in + 1);
    ext.push(prev);
    for f in 0..n_in {
        ext.push((
            samples[f * 2] as f32 / 32768.0,
            samples[f * 2 + 1] as f32 / 32768.0,
        ));
    }
    let last = n_in as f64;
    let mut out: Vec<(f32, f32)> = Vec::with_capacity(((last / step) as usize) + 2);
    let mut p = *pos;
    while p + 1.0 <= last {
        let idx = p.floor() as usize;
        let frac = (p - idx as f64) as f32;
        let a = ext[idx];
        let b = ext[idx + 1];
        out.push((a.0 + (b.0 - a.0) * frac, a.1 + (b.1 - a.1) * frac));
        p += step;
    }
    *pos = (p - last).max(0.0);
    out
}

/// 往交错字节流里追加一帧：单声道取两声道均值，多声道除前两路外补零（不做真正的 5.1 下混）。
fn push_frame(out: &mut Vec<u8>, frame: (f32, f32), channels: usize, float32: bool) {
    for ch in 0..channels {
        let v = if channels == 1 {
            (frame.0 + frame.1) * 0.5
        } else if ch == 0 {
            frame.0
        } else if ch == 1 {
            frame.1
        } else {
            0.0
        };
        if float32 {
            out.extend_from_slice(&v.to_le_bytes());
        } else {
            let s = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
}

/// 播放线程内部持有的 WASAPI 对象。
///
/// 单独成结构体的原因：这些 COM 接口不保证 Send，所有调用必须固定在同一个线程上。
struct Player {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: windows::Win32::Foundation::HANDLE,
    buffer_frames: u32,
    written_frames: u64,
    /// 播放端点的混音格式。共享模式不接受别的格式，所以写卡之前必须转到它。
    format: CaptureFormat,
    /// 重采样相位（以「上一块末帧 + 本块帧」坐标计），跨块保持才能不出咔哒声。
    resample_t: f64,
    /// 上一块最后一帧，用来在块边界上做插值。
    prev: (f32, f32),
}

impl Player {
    fn new() -> Result<Self, AudioError> {
        com_scope()?;
        // SAFETY: 指针都在本函数内取得并立即交给 windows crate 的 COM 包装（Drop 时 Release）。
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| AudioError::Unsupported(format!("拿设备枚举器失败: {e}")))?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| AudioError::Unsupported(format!("没有默认播放设备: {e}")))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| AudioError::Unsupported(format!("激活音频客户端失败: {e}")))?;
            // 共享模式只接受设备混音格式：写死 16 位整型会被 AUDCLNT_E_UNSUPPORTED_FORMAT 拒掉。
            let mix = client
                .GetMixFormat()
                .map_err(|e| AudioError::Unsupported(format!("取播放混音格式失败: {e}")))?;
            let format = read_mix_format(mix);
            // 事件回调模式：Initialize 的最后一个参数是**会话 GUID**，不是事件句柄；
            // 事件要在 Initialize 之后用 SetEventHandle 绑定。
            let event = CreateEventW(None, false, false, None)
                .map_err(|e| AudioError::Unsupported(format!("建事件失败: {e}")))?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    windows::Win32::Media::Audio::AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    BUFFER_HNS,
                    0,
                    mix,
                    None,
                )
                .map_err(|e| AudioError::Unsupported(format!("初始化播放失败: {e}")))?;
            // Initialize 是唯一需要这个指针的调用，之后立刻还给 COM 分配器。
            CoTaskMemFree(Some(mix as *const core::ffi::c_void));
            client
                .SetEventHandle(event)
                .map_err(|e| AudioError::Unsupported(format!("绑定事件失败: {e}")))?;
            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| AudioError::Unsupported(format!("取播放接口失败: {e}")))?;
            let buffer_frames = client
                .GetBufferSize()
                .map_err(|e| AudioError::Unsupported(format!("取缓冲大小失败: {e}")))?;
            client
                .Start()
                .map_err(|e| AudioError::Unsupported(format!("启动播放失败: {e}")))?;
            Ok(Self {
                client,
                render,
                event,
                buffer_frames,
                written_frames: 0,
                format,
                resample_t: 1.0,
                prev: (0.0, 0.0),
            })
        }
    }

    /// 内部格式（48 kHz / 立体声 / 16 位）转设备混音格式字节流：重采样 + 声道映射 + 采样格式，
    /// 按帧处理、跨块保留相位与末帧，避免块边界咔哒声。
    fn convert(&mut self, samples: &[i16]) -> Vec<u8> {
        let n_in = samples.len() / CHANNELS as usize;
        if n_in == 0 {
            return Vec::new();
        }
        let frames = resample_block(self.prev, samples, self.format.rate, &mut self.resample_t);
        self.prev = (
            samples[(n_in - 1) * 2] as f32 / 32768.0,
            samples[(n_in - 1) * 2 + 1] as f32 / 32768.0,
        );
        let mut out = Vec::with_capacity(frames.len() * self.format.frame_bytes());
        let channels = self.format.channels as usize;
        for frame in frames {
            push_frame(&mut out, frame, channels, self.format.float32);
        }
        out
    }

    /// 把一块采样写进声卡缓冲。等不到位置就丢掉剩下的——音频块只有 20 ms，
    /// 丢一块没人察觉，而这条线程后面还排着几十毫秒的实时声音。
    fn play(&mut self, samples: &[i16]) -> Result<(), AudioError> {
        let bytes = self.convert(samples);
        let frame_bytes = self.format.frame_bytes();
        if frame_bytes == 0 {
            return Ok(());
        }
        let total_frames = bytes.len() / frame_bytes;
        let mut offset = 0usize;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
        while offset < total_frames {
            if std::time::Instant::now() >= deadline {
                tracing::debug!(
                    dropped_frames = total_frames - offset,
                    "播放设备不消费缓冲，丢弃这一块"
                );
                return Ok(());
            }
            // SAFETY: GetBuffer 的写指针只在 ReleaseBuffer 之前有效。
            unsafe {
                let _ = WaitForSingleObject(self.event, 10);
                let padding = self
                    .client
                    .GetCurrentPadding()
                    .map_err(|e| AudioError::Io(format!("取可用空间失败: {e}")))?;
                let free = self.buffer_frames.saturating_sub(padding) as usize;
                if free == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                let n = free.min(total_frames - offset);
                let ptr = self
                    .render
                    .GetBuffer(n as u32)
                    .map_err(|e| AudioError::Io(format!("取写缓冲失败: {e}")))?;
                if ptr.is_null() {
                    return Err(AudioError::Io("写缓冲为空".into()));
                }
                let src = &bytes[offset * frame_bytes..(offset + n) * frame_bytes];
                std::ptr::copy_nonoverlapping(src.as_ptr(), ptr, src.len());
                self.render
                    .ReleaseBuffer(n as u32, 0)
                    .map_err(|e| AudioError::Io(format!("提交缓冲失败: {e}")))?;
                offset += n;
                self.written_frames += n as u64;
            }
        }
        Ok(())
    }

    fn describe(&self) -> String {
        self.format.describe()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // SAFETY: 停流 + 关事件句柄；两者都只在初始化成功后执行。
        unsafe {
            let _ = self.client.Stop();
            let _ = windows::Win32::Foundation::CloseHandle(self.event);
            CoUninitialize();
        }
    }
}

/// 队列深度：32 × 20 ms ≈ 640 ms 的缓冲。够吸收网络抖动，又不至于让声音落后画面太多。
const PLAYBACK_QUEUE: usize = 32;

/// 声卡播放：网络线程只把解码好的采样塞进有界队列，WASAPI 调用全在专属播放线程里；
/// 声卡被独占/拔掉/不消费缓冲时只是队列满丢声音，不会卡住画面与输入。
pub struct RenderSink {
    tx: SyncSender<Vec<i16>>,
    written: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl RenderSink {
    pub fn new() -> Result<Self, AudioError> {
        let (tx, rx) = mpsc::sync_channel::<Vec<i16>>(PLAYBACK_QUEUE);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, String), String>>();
        let written = Arc::new(AtomicU64::new(0));
        let written_thread = Arc::clone(&written);
        let handle = std::thread::Builder::new()
            .name("hrafnspan-playback".into())
            .spawn(move || match Player::new() {
                Ok(mut player) => {
                    let buffer_frames = player.buffer_frames;
                    let device = player.describe();
                    let _ = ready_tx.send(Ok((buffer_frames, device)));
                    while let Ok(samples) = rx.recv() {
                        if let Err(e) = player.play(&samples) {
                            tracing::warn!(error = %e, "播放失败");
                        }
                        written_thread.store(player.written_frames, Ordering::Relaxed);
                    }
                    tracing::debug!(frames = player.written_frames, "播放线程退出");
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                }
            })
            .map_err(|e| AudioError::Io(format!("起播放线程失败: {e}")))?;

        match ready_rx.recv_timeout(std::time::Duration::from_secs(3)) {
            Ok(Ok((buffer_frames, device_format))) => {
                tracing::info!(
                    backend = "wasapi-render",
                    buffer_frames,
                    device_format = %device_format,
                    "声音播放已启动"
                );
                Ok(Self {
                    tx,
                    written,
                    dropped: Arc::new(AtomicU64::new(0)),
                    handle: Some(handle),
                })
            }
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(AudioError::Unsupported(e))
            }
            Err(_) => Err(AudioError::Unsupported("播放线程启动超时".into())),
        }
    }

    pub fn written_frames(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    /// 队列满导致丢掉的块数（观测用：一直增长说明声卡跟不上或已失效）。
    pub fn dropped_chunks(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl AudioSink for RenderSink {
    fn backend(&self) -> &'static str {
        "wasapi-render"
    }

    fn write(&mut self, chunk: &PcmChunk) -> Result<(), AudioError> {
        match self.tx.try_send(chunk.samples.clone()) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n.is_multiple_of(100) {
                    tracing::warn!(dropped_chunks = n, "播放队列已满，丢弃声音块");
                }
                Ok(())
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err(AudioError::Io("播放线程已退出".into()))
            }
        }
    }
}

impl Drop for RenderSink {
    fn drop(&mut self) {
        // 关掉发送端，播放线程会在队列排空后退出（最多再放几百毫秒的声音）。
        drop(std::mem::replace(
            &mut self.tx,
            mpsc::sync_channel::<Vec<i16>>(0).0,
        ));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
/// 打印一句诊断：没有音频设备时让用户知道是设备问题而不是链路问题。
pub fn probe() -> String {
    let loopback = match WasapiSource::loopback() {
        Ok(_) => "wasapi-loopback 可用".to_string(),
        Err(e) => format!("wasapi-loopback 不可用: {e}"),
    };
    let mic = match WasapiSource::microphone() {
        Ok(_) => "wasapi-mic 可用".to_string(),
        Err(e) => format!("wasapi-mic 不可用: {e}"),
    };
    format!("{loopback}；{mic}")
}

#[allow(dead_code)]
fn _assert_wait_constant() {
    // WAIT_OBJECT_0 只用于文档化语义（WaitForSingleObject 返回 0 表示事件已置位），
    // 这里引用一次以免常量导入被判定为未使用。
    let _ = WAIT_OBJECT_0;
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：WAVE_FORMAT_EXTENSIBLE + KSDATAFORMAT_SUBTYPE_IEEE_FLOAT 必须判成浮点
    /// （GUID 判定写成 `data4[0] == 0x10` 会把 32 位浮点按 16 位整数读，采到宽带噪声）。
    #[test]
    fn extensible_float_subformat_is_detected() {
        let mut ext: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE =
            unsafe { std::mem::zeroed() };
        ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE_TAG;
        ext.Format.nChannels = 2;
        ext.Format.nSamplesPerSec = 48_000;
        ext.Format.wBitsPerSample = 32;
        ext.Format.nBlockAlign = 8;
        ext.Format.nAvgBytesPerSec = 48_000 * 8;
        ext.Samples.wValidBitsPerSample = 32;
        ext.dwChannelMask = 0x3;
        // {00000003-0000-0010-8000-00aa00389b71}
        ext.SubFormat = windows::core::GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71);
        let fmt = unsafe { read_mix_format(&ext.Format) };
        assert!(fmt.float32, "EXTENSIBLE + IEEE_FLOAT 被误判成整数 PCM");
        assert_eq!(fmt.bits, 32);
        assert_eq!(fmt.frame_bytes(), 8, "立体声浮点一帧是 8 字节");
    }

    /// EXTENSIBLE + PCM 子格式必须判成整数（不能被上一条的修复带成浮点）。
    #[test]
    fn extensible_pcm_subformat_stays_integer() {
        let mut ext: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE =
            unsafe { std::mem::zeroed() };
        ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE_TAG;
        ext.Format.nChannels = 2;
        ext.Format.nSamplesPerSec = 48_000;
        ext.Format.wBitsPerSample = 16;
        ext.Format.nBlockAlign = 4;
        ext.SubFormat = windows::core::GUID::from_u128(0x0000_0001_0000_0010_8000_00aa_0038_9b71);
        let fmt = unsafe { read_mix_format(&ext.Format) };
        assert!(!fmt.float32);
        assert_eq!(fmt.bits, 16);
        assert_eq!(fmt.frame_bytes(), 4);
    }

    /// 采样解析：同一段字节按浮点读是正弦，按 16 位读就是噪声——这里逐种格式锁定缩放。
    #[test]
    fn read_sample_decodes_each_container_format() {
        // 浮点立体声：左 +0.5、右 -0.5。
        let mut f32buf = [0u8; 8];
        f32buf[0..4].copy_from_slice(&0.5f32.to_le_bytes());
        f32buf[4..8].copy_from_slice(&(-0.5f32).to_le_bytes());
        let f32fmt = CaptureFormat {
            rate: 48_000,
            channels: 2,
            float32: true,
            bits: 32,
            block_align: 8,
            tag: WAVE_FORMAT_EXTENSIBLE_TAG,
        };
        unsafe {
            assert!((f32fmt.read_sample(f32buf.as_ptr(), 0) - 0.5).abs() < 1e-6);
            assert!((f32fmt.read_sample(f32buf.as_ptr(), 1) + 0.5).abs() < 1e-6);
        }

        // 16 位整数立体声：+16384 / -16384。
        let mut i16buf = [0u8; 4];
        i16buf[0..2].copy_from_slice(&16_384i16.to_le_bytes());
        i16buf[2..4].copy_from_slice(&(-16_384i16).to_le_bytes());
        let i16fmt = CaptureFormat {
            rate: 48_000,
            channels: 2,
            float32: false,
            bits: 16,
            block_align: 4,
            tag: 1,
        };
        unsafe {
            assert!((i16fmt.read_sample(i16buf.as_ptr(), 0) - 0.5).abs() < 1e-6);
            assert!((i16fmt.read_sample(i16buf.as_ptr(), 1) + 0.5).abs() < 1e-6);
        }

        // 24 位打包立体声：满幅正负值与 -1。
        let mut i24buf = [0u8; 12];
        i24buf[0..3].copy_from_slice(&[0xFF, 0xFF, 0x7F]); // +8388607
        i24buf[3..6].copy_from_slice(&[0x00, 0x00, 0x80]); // -8388608
        i24buf[6..9].copy_from_slice(&[0x00, 0x00, 0x40]); // +4194304 = 0.5
        let i24fmt = CaptureFormat {
            rate: 48_000,
            channels: 2,
            float32: false,
            bits: 24,
            block_align: 6,
            tag: 1,
        };
        unsafe {
            assert!(i24fmt.read_sample(i24buf.as_ptr(), 0) > 0.999);
            assert!(i24fmt.read_sample(i24buf.as_ptr(), 1) < -0.999);
            assert!((i24fmt.read_sample(i24buf.as_ptr(), 2) - 0.5).abs() < 1e-6);
        }
    }

    /// 回归：把 32 位浮点当 16 位读就是宽带噪声——同一段本机真实字节，按浮点解是 440 Hz 纯音（过零 880/s），
    /// 按 16 位解过零率高出十几倍。
    #[test]
    fn misreading_float32_as_int16_turns_a_tone_into_noise() {
        let frames = 4800usize; // 100 ms
        let mut bytes = Vec::with_capacity(frames * 8);
        for i in 0..frames {
            let v = 0.4 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin();
            bytes.extend_from_slice(&v.to_le_bytes());
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let fmt = CaptureFormat {
            rate: 48_000,
            channels: 2,
            float32: true,
            bits: 32,
            block_align: 8,
            tag: WAVE_FORMAT_EXTENSIBLE_TAG,
        };
        let (mut zcr_good, mut zcr_bad) = (0usize, 0usize);
        let (mut prev_good, mut prev_bad) = (0.0f32, 0.0f32);
        unsafe {
            // 修复后：按格式解析。
            for i in 0..frames {
                let v = fmt.read_sample(bytes.as_ptr(), i * 2);
                if (v >= 0.0) != (prev_good >= 0.0) {
                    zcr_good += 1;
                }
                prev_good = v;
            }
            // 修复前：i16 指针、每帧 4 字节（channels × 2）。
            let as_i16 = bytes.as_ptr() as *const i16;
            for i in 0..frames {
                let v = *as_i16.add(i * 2) as f32 / 32768.0;
                if (v >= 0.0) != (prev_bad >= 0.0) {
                    zcr_bad += 1;
                }
                prev_bad = v;
            }
        }
        // 440 Hz 在 100 ms 里过零约 88 次；按 16 位解会到 1330 次上下。
        assert!(zcr_good < 200, "按浮点解不应是噪声: {zcr_good}");
        assert!(
            zcr_bad > 800,
            "按 16 位解应当过零率高得多（至少 800 次/100ms）: {zcr_bad}"
        );
    }

    /// 48 kHz 进、48 kHz 出：只搬运，不改内容；每块留下一帧给下一块做插值。
    #[test]
    fn resample_block_is_passthrough_at_same_rate() {
        let mut pos = 1.0;
        let mut samples = Vec::new();
        for f in 0..10i16 {
            samples.push(f * 100);
            samples.push(-(f * 100));
        }
        let frames = resample_block((0.0, 0.0), &samples, 48000, &mut pos);
        assert_eq!(frames.len(), 9);
        let first = frames[0];
        assert!((first.0 - 0.0).abs() < 1e-6);
        let second = frames[1];
        assert!((second.0 - 100.0 / 32768.0).abs() < 1e-6);
        assert!((second.1 + 100.0 / 32768.0).abs() < 1e-6);
        // 剩下那一帧的相位要跨块保留，否则每块都会丢 20 us。
        assert!((pos - 0.0).abs() < 1e-9 || (pos - 1.0).abs() < 0.5);
    }

    /// 设备是 44.1 kHz（内部 48 kHz → 降采样）：块长按比例变短，且下一块从上一块末帧接着走，
    /// 把两块拼起来看不能有台阶（相位丢了就会在半秒内累积成可闻的咔哒）。
    #[test]
    fn resample_block_downsample_keeps_phase_across_blocks() {
        let mut pos = 1.0;
        let mut total = 0usize;
        let mut last_out: Option<(f32, f32)> = None;
        let mut prev = (0.0f32, 0.0f32);
        for block in 0..10 {
            let mut samples = Vec::new();
            // 直流信号：插值结果必须也是同一个值，出现台阶立刻可见。
            for _ in 0..480 {
                samples.push(16384);
                samples.push(16384);
            }
            let frames = resample_block(prev, &samples, 44100, &mut pos);
            total += frames.len();
            for f in &frames {
                if let Some(prev_f) = last_out {
                    assert!((f.0 - prev_f.0).abs() < 1e-3, "block {block} seams");
                }
                last_out = Some(*f);
            }
            prev = (16384.0 / 32768.0, 16384.0 / 32768.0);
        }
        // 10 块 × 480 帧 = 4800 帧 @48k = 100 ms，降到 44.1k 应约 4410 帧。
        assert!((4380..4440).contains(&total), "total={total}");
    }

    /// 声道映射与采样格式：单声道取均值、多声道补零、浮点与 16 位各自按字节序写。
    #[test]
    fn push_frame_maps_channels_and_sample_formats() {
        let mut mono = Vec::new();
        push_frame(&mut mono, (0.5, -0.5), 1, false);
        assert_eq!(mono.len(), 2);
        assert_eq!(i16::from_le_bytes([mono[0], mono[1]]), 0);

        let mut stereo = Vec::new();
        push_frame(&mut stereo, (0.5, -0.5), 2, false);
        // 0.5 落到 16383.5，四舍五入是 16384 而不是 16383——写成 expect 时别手算。
        assert_eq!(i16::from_le_bytes([stereo[0], stereo[1]]), 16384);
        assert_eq!(i16::from_le_bytes([stereo[2], stereo[3]]), -16384);

        let mut quad = Vec::new();
        push_frame(&mut quad, (0.25, 0.25), 4, true);
        assert_eq!(quad.len(), 16);
        assert!(f32::from_le_bytes([quad[0], quad[1], quad[2], quad[3]]) > 0.24);
        assert_eq!(
            f32::from_le_bytes([quad[8], quad[9], quad[10], quad[11]]),
            0.0
        );
    }

    /// 削波保护：超过 ±1.0 的样本要夹到极值，不能让 i16 溢出回绕（听起来是爆音）。
    #[test]
    fn push_frame_clamps_instead_of_wrapping() {
        let mut out = Vec::new();
        push_frame(&mut out, (3.0, -3.0), 2, false);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), i16::MAX);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), -i16::MAX);
    }

    /// 空块不产生任何输出（最后一个块收尾时会走到这里）。
    #[test]
    fn resample_block_ignores_empty_input() {
        let mut pos = 1.0;
        assert!(resample_block((0.0, 0.0), &[], 48000, &mut pos).is_empty());
    }

    /// 真机测试：锁屏的机器上也能跑（回环采集不要求前台会话有声音，只是会采到静音）。
    /// 没有音频设备时会返回 Unsupported，所以这里允许被跳过而不是记失败。
    #[test]
    #[ignore = "需要真实音频设备"]
    fn loopback_yields_chunks_or_reports_no_device() {
        match WasapiSource::loopback() {
            Ok(mut src) => {
                let chunk = src.next_chunk(500).expect("采集");
                if let Some(c) = chunk {
                    assert_eq!(c.samples.len(), FRAME_INTERLEAVED);
                    println!("回环采集到一块，RMS={:.1}", c.rms());
                } else {
                    println!("回环可用但在 500 ms 内没有数据（可能确实没有声音在播）");
                }
            }
            Err(e) => println!("没有可用的回环设备: {e}"),
        }
    }

    /// 麦克风：没有麦克风的机器上返回 Unsupported，所以允许跳过。
    #[test]
    #[ignore = "需要真实麦克风"]
    fn microphone_yields_chunks_or_reports_no_device() {
        match WasapiSource::microphone() {
            Ok(mut src) => {
                assert_eq!(src.backend(), "wasapi-mic");
                let chunk = src.next_chunk(500).expect("采集");
                if let Some(c) = chunk {
                    assert_eq!(c.samples.len(), FRAME_INTERLEAVED);
                    println!("麦克风采到一块，RMS={:.1}", c.rms());
                } else {
                    println!("麦克风可用但在 500 ms 内没有数据");
                }
            }
            Err(e) => println!("没有可用的麦克风: {e}"),
        }
    }

    #[test]
    #[ignore = "需要真实音频设备"]
    fn render_sink_accepts_one_chunk() {
        match RenderSink::new() {
            Ok(mut sink) => {
                let chunk = PcmChunk::new(vec![0i16; FRAME_INTERLEAVED]);
                sink.write(&chunk).expect("播放");
                // 写入是异步的（队列 → 播放线程），给它一点时间落到声卡。
                std::thread::sleep(std::time::Duration::from_millis(300));
                assert!(sink.written_frames() > 0);
                println!("播放器接受了一块，累计 {} 帧", sink.written_frames());
            }
            Err(e) => println!("没有可用的播放设备: {e}"),
        }
    }
}
