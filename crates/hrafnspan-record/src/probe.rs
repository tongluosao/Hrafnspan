//! 用 Windows 自己的 Media Foundation 打开刚写出的 MP4。
//!
//! 结构自洽（盒子能遍历、样本数对得上）只证明我们的写法自洽，不证明系统真能读——MP4 里一个偏移写错，
//! 播放器就是整段静音或打不开。这里只读流类型与样本数、不解码：能列出音频轨并按 AAC 读出 N 个样本，
//! 就说明 track 头、stsd/esds、stsc/stco/stsz 与 mdat 偏移一致。

#![cfg(windows)]

use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Media::MediaFoundation::{
    MFAudioFormat_AAC, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFShutdown, MFStartup,
    MFSTARTUP_NOSOCKET, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS, MF_VERSION,
};

use crate::RecordError;

/// 探测结果：系统视角下这个文件有什么。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mp4Probe {
    pub has_audio: bool,
    pub audio_aac: bool,
    pub sample_rate: u32,
    pub channels: u32,
    /// 系统解复用器真正读出来的音频样本数（不是我们写在 stsz 里的数字）。
    pub audio_samples: u32,
}

/// 用源读取器打开 MP4，报告音频轨。
pub fn probe_mp4(path: &Path) -> Result<Mp4Probe, RecordError> {
    // 必须传 URL 而不是裸路径：源读取器把 "I:" 当成协议名，会报
    // 0xC00D36C4（不支持的字节流类型），看起来像文件坏了。
    let url = format!("file:///{}", path.display()).replace('\\', "/");
    let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
            .map_err(|e| RecordError::InvalidIndex(format!("MFStartup 失败: {e}")))?;
        let result = probe_inner(PCWSTR(wide.as_ptr()));
        let _ = MFShutdown();
        result
    }
}

fn probe_inner(url: PCWSTR) -> Result<Mp4Probe, RecordError> {
    unsafe {
        let reader = MFCreateSourceReaderFromURL(url, None)
            .map_err(|e| RecordError::InvalidIndex(format!("系统打不开这个 MP4: {e}")))?;
        let all = MF_SOURCE_READER_ALL_STREAMS.0 as u32;

        let mut probe = Mp4Probe::default();
        let mut audio_stream: Option<u32> = None;
        for stream in 0..8u32 {
            let Ok(kind) = reader.GetNativeMediaType(stream, 0) else {
                continue;
            };
            let Ok(major) = kind.GetGUID(&MF_MT_MAJOR_TYPE) else {
                continue;
            };
            if major != MFMediaType_Audio {
                continue;
            }
            audio_stream = Some(stream);
            probe.has_audio = true;
            if let Ok(subtype) = kind.GetGUID(&MF_MT_SUBTYPE) {
                probe.audio_aac = subtype == MFAudioFormat_AAC;
            }
            probe.sample_rate = kind.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0);
            probe.channels = kind.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0);
            break;
        }

        let Some(stream) = audio_stream else {
            return Ok(probe);
        };
        reader
            .SetStreamSelection(all, false)
            .map_err(|e| RecordError::InvalidIndex(format!("只选音频流失败: {e}")))?;
        reader
            .SetStreamSelection(stream, true)
            .map_err(|e| RecordError::InvalidIndex(format!("只选音频流失败: {e}")))?;

        loop {
            let mut flags: u32 = 0;
            let mut sample: Option<windows::Win32::Media::MediaFoundation::IMFSample> = None;
            reader
                .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                .map_err(|e| RecordError::InvalidIndex(format!("读音频样本失败: {e}")))?;
            if sample.is_some() {
                probe.audio_samples += 1;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            if sample.is_none() && flags == 0 {
                // 没有样本、没有流标记：源读取器在等数据（本地文件不该出现），避免死循环。
                break;
            }
        }
        Ok(probe)
    }
}
