//! 剪贴板文本同步。
//!
//! 支持纯文本（CF_UNICODETEXT）、位图（CF_DIB，本 crate 内做设备无关位图与自上而下 BGRA 的互转）
//! 与文件列表（CF_HDROP，这里只做读写格式；文件内容的传输与落盘由文件传输承担）。
//!
//! 回声抑制：远端写入本地剪贴板后本地轮询会立刻看到同一段内容，两端互相回灌会形成死循环；
//! [`SyncState`] 记住"最近一次已知文本"，轮询时没变就当没有变化，只在用户真正修改时才发送。

use std::time::Duration;

/// 一张位图：自上而下、32bpp、BGRA 顺序（与采集/渲染的像素格式一致）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageData {
    pub width: u32,
    pub height: u32,
    /// 长度必须是 width * height * 4。
    pub bgra: Vec<u8>,
}

impl ImageData {
    /// 建一张图并校验尺寸/长度是否自洽。
    pub fn new(width: u32, height: u32, bgra: Vec<u8>) -> Result<Self, ClipboardError> {
        let expected = width as usize * height as usize * 4;
        if width == 0 || height == 0 {
            return Err(ClipboardError::Unsupported("图片尺寸为 0"));
        }
        if bgra.len() != expected {
            return Err(ClipboardError::Platform(format!(
                "图片数据长度不符：期望 {expected}，实际 {}",
                bgra.len()
            )));
        }
        Ok(Self {
            width,
            height,
            bgra,
        })
    }

    pub fn bytes(&self) -> usize {
        self.bgra.len()
    }
}

/// 单边最大像素。超过这个尺寸的剪贴板图片没有同步意义（渲染、编码都会卡住）。
pub const MAX_IMAGE_DIM: u32 = 8192;

/// 单张图片最大字节数（8192 x 8192 x 4 已经远大于任何截图）。
pub const MAX_IMAGE_BYTES: usize = MAX_IMAGE_DIM as usize * MAX_IMAGE_DIM as usize * 4;

/// 剪贴板操作错误。
#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("平台不支持: {0}")]
    Unsupported(&'static str),
    #[error("剪贴板被占用（重试后仍然失败）")]
    Busy,
    #[error("剪贴板 API 失败: {0}")]
    Platform(String),
}

/// 平台剪贴板抽象。测试用 [`MemoryClipboard`]，不碰真实系统剪贴板。
pub trait Clipboard: Send {
    /// 变化序号。系统每次修改剪贴板都会自增，用来低成本判断"有没有变"。
    fn sequence(&self) -> u32;
    /// 读取文本；剪贴板里不是文本时返回 None。
    fn get_text(&self) -> Result<Option<String>, ClipboardError>;
    /// 写入文本（覆盖剪贴板全部内容）。
    fn set_text(&mut self, text: &str) -> Result<(), ClipboardError>;
    /// 读取位图；剪贴板里没有图片时返回 None。
    ///
    /// 默认实现返回"不支持"，这样只实现文本的后端（含测试桩）不必被迫实现图片。
    fn get_image(&self) -> Result<Option<ImageData>, ClipboardError> {
        Err(ClipboardError::Unsupported("该后端不支持图片"))
    }
    /// 写入位图。
    fn set_image(&mut self, _image: &ImageData) -> Result<(), ClipboardError> {
        Err(ClipboardError::Unsupported("该后端不支持图片"))
    }
    /// 读取剪贴板里的文件列表（CF_HDROP）；没有文件时返回 None。
    ///
    /// 只返回路径，不碰文件内容：内容传输要走文件传输（进度、续传、校验都在那边）。
    fn get_files(&self) -> Result<Option<Vec<std::path::PathBuf>>, ClipboardError> {
        Err(ClipboardError::Unsupported("该后端不支持文件列表"))
    }
    /// 把一批路径写进剪贴板（CF_HDROP），让用户能在资源管理器里直接粘贴；路径必须已存在于**本机**。
    fn set_files(&mut self, _paths: &[std::path::PathBuf]) -> Result<(), ClipboardError> {
        Err(ClipboardError::Unsupported("该后端不支持文件列表"))
    }
    fn name(&self) -> &'static str;
}

/// 同步状态：回声抑制 + 只在变化时发送。
#[derive(Debug, Default)]
pub struct SyncState {
    /// 最近一次已知的文本（本地发出或远端写入）。
    last_known: Option<String>,
    /// 最近一次已知图片的指纹（本地发出或远端写入）。
    ///
    /// 用指纹而不是保留整张图：一张 4K 截图 33 MB，两端的 SyncState 都常驻它没有意义。
    last_image: Option<u64>,
    /// 最近一次已知文件列表的指纹（路径拼起来算）。
    last_files: Option<u64>,
    /// 各类内容最近一次轮询时看到的变化序号。
    ///
    /// 这是性能命门：轮询每 200 ms 一拍，每拍都读 CF_DIB 就是 16 MiB 整块拷贝 + 全量指纹（吃掉 0.8 个核、
    /// fps 30→11）；GetClipboardSequenceNumber 是 O(1) 只读查询，序号没变就不打开剪贴板。三类内容各记一个
    /// 序号：调用方按"文本 → 图片 → 文件"依次轮，共用一格会让后面的永远轮不到。
    last_seq_text: Option<u32>,
    last_seq_image: Option<u32>,
    last_seq_files: Option<u32>,
}

impl SyncState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 读剪贴板内容，并在**读成功之后**才登记变化序号。
    ///
    /// 先登记序号再读内容时，读失败（OpenClipboard 被别的程序占用是常态）会让变化被永久吞掉；
    /// 读失败不登记、下一拍重试，读成功（含"确实没有这种内容"）才登记。
    fn read_with_seq<T>(
        seen: &mut Option<u32>,
        seq: u32,
        read: impl FnOnce() -> Result<Option<T>, ClipboardError>,
    ) -> Option<T> {
        if *seen == Some(seq) {
            return None;
        }
        match read() {
            Ok(Some(value)) => {
                *seen = Some(seq);
                Some(value)
            }
            // 读成功但剪贴板里没有这种内容（例如放的是图片、查的是文本）：登记序号，
            // 免得每 200ms 重试一次注定失败的解析。
            Ok(None) => {
                *seen = Some(seq);
                None
            }
            // 读失败：绝不登记，留给下一拍。
            Err(_) => None,
        }
    }

    /// 本地写过剪贴板之后，把三个序号缓存一起刷新到当前值：否则下一拍会把自己刚写的内容当成新变化（回声）。
    fn resync_sequences(&mut self, cb: &dyn Clipboard) {
        let seq = cb.sequence();
        self.last_seq_text = Some(seq);
        self.last_seq_image = Some(seq);
        self.last_seq_files = Some(seq);
    }

    /// 轮询本地剪贴板：有**新**文本时返回需要发送的内容，否则返回 None；读失败（被别的进程独占）也返回 None，下一拍重试。
    pub fn poll(&mut self, cb: &dyn Clipboard) -> Option<String> {
        let seq = cb.sequence();
        let text = Self::read_with_seq(&mut self.last_seq_text, seq, || cb.get_text())?;
        if self.last_known.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.last_known = Some(text.clone());
        Some(text)
    }

    /// 应用远端文本，并记为已知内容以抑制回声。
    pub fn apply_remote(
        &mut self,
        cb: &mut dyn Clipboard,
        text: &str,
    ) -> Result<(), ClipboardError> {
        cb.set_text(text)?;
        self.last_known = Some(text.to_string());
        self.resync_sequences(cb);
        Ok(())
    }

    /// 已知文本（测试与日志用）。
    pub fn last_known(&self) -> Option<&str> {
        self.last_known.as_deref()
    }

    /// 轮询本地剪贴板的图片：有**新**图片时返回它，否则返回 None。
    ///
    /// 读失败按"这一刻没有图片"处理：剪贴板被别的程序占用是常态，下一拍再试即可。
    pub fn poll_image(&mut self, cb: &dyn Clipboard) -> Option<ImageData> {
        let seq = cb.sequence();
        let image = Self::read_with_seq(&mut self.last_seq_image, seq, || cb.get_image())?;
        let hash = image_fingerprint(&image);
        if self.last_image == Some(hash) {
            return None;
        }
        self.last_image = Some(hash);
        Some(image)
    }

    /// 应用远端图片，并记下指纹以抑制回声。
    pub fn apply_remote_image(
        &mut self,
        cb: &mut dyn Clipboard,
        image: &ImageData,
    ) -> Result<(), ClipboardError> {
        cb.set_image(image)?;
        self.last_image = Some(image_fingerprint(image));
        // 写入图片会覆盖文本，本地已知文本必须一起清掉，否则下次轮询会把
        // "文本没了"当成一次新变化发出去。
        self.last_known = None;
        self.resync_sequences(cb);
        Ok(())
    }

    /// 已知图片指纹（测试与日志用）。
    pub fn last_image_hash(&self) -> Option<u64> {
        self.last_image
    }

    /// 轮询本地剪贴板的文件列表：有新列表时返回它；按指纹去重，避免反复重发同一批文件的内容。
    pub fn poll_files(&mut self, cb: &dyn Clipboard) -> Option<Vec<std::path::PathBuf>> {
        let seq = cb.sequence();
        let files = Self::read_with_seq(&mut self.last_seq_files, seq, || cb.get_files())?;
        let hash = file_list_fingerprint(&files);
        if self.last_files == Some(hash) {
            return None;
        }
        self.last_files = Some(hash);
        Some(files)
    }

    /// 应用远端文件列表（写进本地剪贴板），并记下指纹抑制回声；写入会覆盖文本/图片，已知内容必须一起清掉。
    pub fn apply_remote_files(
        &mut self,
        cb: &mut dyn Clipboard,
        paths: &[std::path::PathBuf],
    ) -> Result<(), ClipboardError> {
        cb.set_files(paths)?;
        self.last_files = Some(file_list_fingerprint(paths));
        self.last_known = None;
        self.last_image = None;
        self.resync_sequences(cb);
        Ok(())
    }

    /// 已知文件列表指纹（测试与日志用）。
    pub fn last_files_hash(&self) -> Option<u64> {
        self.last_files
    }
}

/// 内存剪贴板：单元测试与演练用，绝不触碰真实系统剪贴板。
#[derive(Debug, Default)]
pub struct MemoryClipboard {
    text: Option<String>,
    image: Option<ImageData>,
    files: Option<Vec<std::path::PathBuf>>,
    seq: u32,
}

impl MemoryClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// 模拟"用户在本地改了剪贴板"：写入并递增序号。
    pub fn user_set(&mut self, text: &str) {
        self.text = Some(text.to_string());
        self.image = None;
        self.seq = self.seq.wrapping_add(1);
    }

    /// 模拟"用户复制了一张图片"：文本与文件被清空（与真实剪贴板一致，一次只装一种内容）。
    pub fn user_set_image(&mut self, image: ImageData) {
        self.text = None;
        self.image = Some(image);
        self.files = None;
        self.seq = self.seq.wrapping_add(1);
    }

    /// 模拟"用户复制了一批文件"。
    pub fn user_set_files(&mut self, paths: Vec<std::path::PathBuf>) {
        self.text = None;
        self.image = None;
        self.files = Some(paths);
        self.seq = self.seq.wrapping_add(1);
    }
}

impl Clipboard for MemoryClipboard {
    fn sequence(&self) -> u32 {
        self.seq
    }

    fn get_text(&self) -> Result<Option<String>, ClipboardError> {
        Ok(self.text.clone())
    }

    fn set_text(&mut self, text: &str) -> Result<(), ClipboardError> {
        self.text = Some(text.to_string());
        self.image = None;
        self.files = None;
        self.seq = self.seq.wrapping_add(1);
        Ok(())
    }

    fn get_image(&self) -> Result<Option<ImageData>, ClipboardError> {
        Ok(self.image.clone())
    }

    fn set_image(&mut self, image: &ImageData) -> Result<(), ClipboardError> {
        self.text = None;
        self.image = Some(image.clone());
        self.files = None;
        Ok(())
    }

    fn get_files(&self) -> Result<Option<Vec<std::path::PathBuf>>, ClipboardError> {
        Ok(self.files.clone())
    }

    fn set_files(&mut self, paths: &[std::path::PathBuf]) -> Result<(), ClipboardError> {
        self.text = None;
        self.image = None;
        self.files = Some(paths.to_vec());
        self.seq = self.seq.wrapping_add(1);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "memory"
    }
}

pub mod dib;

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::WindowsClipboard;

/// 创建当前平台的剪贴板实现。
#[cfg(windows)]
pub fn create() -> Result<Box<dyn Clipboard>, ClipboardError> {
    Ok(Box::new(WindowsClipboard::new()?))
}

#[cfg(not(windows))]
pub fn create() -> Result<Box<dyn Clipboard>, ClipboardError> {
    Err(ClipboardError::Unsupported("当前平台没有剪贴板实现"))
}

/// 图片指纹：FNV-1a 叠加尺寸与像素；只关心"内容变没变"，速度快比抗碰撞重要（碰撞只是漏同步一次）。
pub fn image_fingerprint(image: &ImageData) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for byte in image
        .width
        .to_le_bytes()
        .iter()
        .chain(image.height.to_le_bytes().iter())
        .chain(image.bgra.iter())
    {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// 把图片按 2×2 盒式降采样逐次减半，直到满足字节数上限与单边上限。
///
/// 协议单条消息上限 12 MiB，而 3840x2160 的 BGRA 是 31.6 MiB：超限时先缩再发（画质会降，但"能粘出来"
/// 比"原样失败"有用）。只做整数倍减半、不引入插值依赖。返回 `(宽, 高, 像素)`，调用方须把降过的尺寸如实告诉对端。
pub fn fit_image(
    width: u32,
    height: u32,
    mut bgra: Vec<u8>,
    max_bytes: usize,
    max_dim: u32,
) -> (u32, u32, Vec<u8>) {
    let mut w = width.max(1);
    let mut h = height.max(1);
    // 调用方传进来的长度与尺寸不自洽时原样返回：这不是本函数该修的问题，
    // 硬缩只会把错误数据变成"看起来正常"的错误数据。
    if bgra.len() != w as usize * h as usize * 4 {
        return (w, h, bgra);
    }
    loop {
        if bgra.len() <= max_bytes && w <= max_dim && h <= max_dim {
            return (w, h, bgra);
        }
        if w <= 1 && h <= 1 {
            // 1×1 还放不下只可能是上限被调用方设成了 0，别再算了。
            return (w, h, bgra);
        }
        let nw = (w / 2).max(1);
        let nh = (h / 2).max(1);
        bgra = halve(&bgra, w, h, nw, nh);
        w = nw;
        h = nh;
    }
}

/// 2×2 盒式平均：每个目标像素是源图 2×2 区域的平均值；奇数宽/高时边缘多出的源像素被丢弃（最多 1 像素）。
fn halve(src: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    let mut out = vec![0u8; nw as usize * nh as usize * 4];
    for y in 0..nh as usize {
        for x in 0..nw as usize {
            let sx = x * 2;
            let sy = y * 2;
            // 源图上参与平均的列/行数（奇数尺寸时右侧/下侧的最后一个目标像素只有 1 列/行）。
            let cols = if sx + 1 < w as usize { 2 } else { 1 };
            let rows = if sy + 1 < h as usize { 2 } else { 1 };
            let mut acc = [0u32; 4];
            for dy in 0..rows {
                for dx in 0..cols {
                    let si = ((sy + dy) * w as usize + (sx + dx)) * 4;
                    for c in 0..4 {
                        acc[c] += src[si + c] as u32;
                    }
                }
            }
            let n = (cols * rows) as u32;
            let di = (y * nw as usize + x) * 4;
            for c in 0..4 {
                out[di + c] = (acc[c] / n) as u8;
            }
        }
    }
    out
}

/// 打开剪贴板的重试间隔与次数。剪辑板是全局独占资源，别的程序（输入法、
/// 剪贴板管理器）随时可能占用几十毫秒，必须重试而不是直接失败。
pub(crate) const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);
pub(crate) const OPEN_RETRIES: u32 = 8;

/// 文件列表指纹：路径按顺序拼起来做 FNV-1a 再混入条目数；必须计入顺序与边界，否则 ["a","b"] 与 ["ab"] 同值。
pub fn file_list_fingerprint(paths: &[std::path::PathBuf]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    hash ^= paths.len() as u64;
    hash = hash.wrapping_mul(PRIME);
    for path in paths {
        // Windows 上路径大小写不敏感：用 as_os_str 的原始字节会区分大小写，
        // 同一批文件因此被判成"变了"。转成小写字符串比较更符合实际语义。
        for unit in path.to_string_lossy().to_lowercase().encode_utf16() {
            for byte in unit.to_le_bytes() {
                hash ^= byte as u64;
                hash = hash.wrapping_mul(PRIME);
            }
        }
        // 每个路径后面混入分隔符，避免 ["ab","c"] 与 ["a","bc"] 撞车。
        hash ^= 0x1f;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn file_list_poll_reports_each_change_once() {
        let mut cb = MemoryClipboard::new();
        let mut state = SyncState::new();
        cb.user_set_files(vec![PathBuf::from(r"C:\a.txt"), PathBuf::from(r"C:\b.txt")]);
        assert_eq!(state.poll_files(&cb).map(|v| v.len()), Some(2));
        // 同一批文件再轮询一次：不该重复触发（否则会把整批文件的内容重发一遍）。
        assert!(state.poll_files(&cb).is_none());
        // 清空后再复制同一批：指纹相同，仍然算"没变化"——
        // 这是有意的取舍：用户清空剪贴板后又复制同样两个文件，对端本来就有这两份内容。
        cb.user_set("x");
        cb.user_set_files(vec![PathBuf::from(r"C:\a.txt"), PathBuf::from(r"C:\b.txt")]);
        assert!(state.poll_files(&cb).is_none());
        // 换内容必须报出来。
        cb.user_set_files(vec![PathBuf::from(r"C:\c.txt")]);
        assert_eq!(state.poll_files(&cb).map(|v| v.len()), Some(1));
    }

    #[test]
    fn file_fingerprint_ignores_case_and_counts_boundaries() {
        let a = file_list_fingerprint(&[PathBuf::from(r"C:\Temp\A.txt")]);
        let b = file_list_fingerprint(&[PathBuf::from(r"c:\temp\a.txt")]);
        assert_eq!(a, b, "Windows 路径大小写不敏感，指纹必须一致");
        let split = file_list_fingerprint(&[PathBuf::from("ab"), PathBuf::from("c")]);
        let joined = file_list_fingerprint(&[PathBuf::from("a"), PathBuf::from("bc")]);
        assert_ne!(
            split, joined,
            "路径边界必须计入，否则不同列表会撞同一个指纹"
        );
    }

    #[test]
    fn applying_remote_files_clears_text_and_image_echo_state() {
        let mut cb = MemoryClipboard::new();
        let mut state = SyncState::new();
        cb.user_set("hello");
        assert_eq!(state.poll(&cb).as_deref(), Some("hello"));
        let paths = vec![PathBuf::from(r"C:\x.txt")];
        state
            .apply_remote_files(&mut cb, &paths)
            .expect("写入文件列表");
        // 写文件列表会覆盖文本：已知文本必须被清掉，否则下一次轮询会把"文本没了"
        // 当成一次新变化发出去，把对端的剪贴板清空。
        assert_eq!(state.last_known(), None);
        assert_eq!(
            cb.get_files().expect("读文件列表").as_deref(),
            Some(paths.as_slice())
        );
        assert!(
            state.poll_files(&cb).is_none(),
            "自己写进去的内容不该再发回去"
        );
    }

    #[test]
    fn poll_returns_only_new_text() {
        let mut cb = MemoryClipboard::new();
        let mut st = SyncState::new();
        assert!(st.poll(&cb).is_none(), "空剪贴板不该产生消息");
        cb.user_set("hello");
        assert_eq!(st.poll(&cb).as_deref(), Some("hello"));
        assert!(st.poll(&cb).is_none(), "同样的文本不该重复发送");
        cb.user_set("world");
        assert_eq!(st.poll(&cb).as_deref(), Some("world"));
    }

    #[test]
    fn remote_write_does_not_echo_back() {
        let mut cb = MemoryClipboard::new();
        let mut st = SyncState::new();
        st.apply_remote(&mut cb, "来自对端").unwrap();
        assert_eq!(cb.get_text().unwrap().as_deref(), Some("来自对端"));
        assert!(
            st.poll(&cb).is_none(),
            "远端写入后本地轮询必须静默，否则两端会来回回灌"
        );
    }

    #[test]
    fn local_change_after_remote_write_is_sent() {
        let mut cb = MemoryClipboard::new();
        let mut st = SyncState::new();
        st.apply_remote(&mut cb, "远端").unwrap();
        cb.user_set("用户新内容");
        assert_eq!(st.poll(&cb).as_deref(), Some("用户新内容"));
    }

    fn image(width: u32, height: u32, seed: u8) -> ImageData {
        ImageData::new(width, height, vec![seed; (width * height * 4) as usize]).unwrap()
    }

    #[test]
    fn fingerprint_is_stable_and_content_sensitive() {
        let a = image(2, 2, 3);
        let b = image(2, 2, 3);
        let c = image(2, 2, 4);
        assert_eq!(
            image_fingerprint(&a),
            image_fingerprint(&b),
            "同内容必须同指纹"
        );
        assert_ne!(
            image_fingerprint(&a),
            image_fingerprint(&c),
            "内容不同必须换指纹"
        );
    }

    #[test]
    fn image_poll_returns_only_new_images() {
        let mut cb = MemoryClipboard::new();
        let mut st = SyncState::new();
        assert!(st.poll_image(&cb).is_none(), "空剪贴板不该产生图片消息");
        cb.user_set_image(image(2, 2, 7));
        let first = st.poll_image(&cb).expect("第一张图必须被取到");
        assert_eq!(first.width, 2);
        assert!(st.poll_image(&cb).is_none(), "同样的图片不该重复发送");
        cb.user_set_image(image(2, 2, 9));
        assert!(st.poll_image(&cb).is_some(), "内容变了必须重新发送");
    }

    #[test]
    fn remote_image_does_not_echo_back() {
        let mut cb = MemoryClipboard::new();
        let mut st = SyncState::new();
        let img = image(3, 2, 5);
        st.apply_remote_image(&mut cb, &img).unwrap();
        assert!(st.poll_image(&cb).is_none(), "远端写入后轮询必须静默");
        assert_eq!(cb.get_image().unwrap().as_ref(), Some(&img));
    }

    #[test]
    fn writing_image_clears_known_text() {
        // 真实剪贴板一次只装一种内容：图片覆盖文本后，不能把"文本消失"当成一次改动发出去。
        let mut cb = MemoryClipboard::new();
        let mut st = SyncState::new();
        cb.user_set("文本");
        assert_eq!(st.poll(&cb).as_deref(), Some("文本"));
        st.apply_remote_image(&mut cb, &image(2, 2, 1)).unwrap();
        assert!(st.last_known().is_none());
    }

    #[test]
    fn empty_text_is_valid_content() {
        let mut cb = MemoryClipboard::new();
        let mut st = SyncState::new();
        cb.user_set("x");
        assert_eq!(st.poll(&cb).as_deref(), Some("x"));
        cb.user_set("");
        assert_eq!(
            st.poll(&cb).as_deref(),
            Some(""),
            "清空剪贴板本身也是一次变化"
        );
    }

    /// 计数用剪贴板：包一层内存剪贴板，记录"真正读内容的次数"——序号没变时一次内容读都不该发生（200 ms 轮询的性能回归点）。
    #[derive(Debug, Default)]
    struct CountingClipboard {
        inner: MemoryClipboard,
        text_reads: std::cell::Cell<u32>,
        image_reads: std::cell::Cell<u32>,
    }

    impl CountingClipboard {
        fn text_reads(&self) -> u32 {
            self.text_reads.get()
        }
        fn image_reads(&self) -> u32 {
            self.image_reads.get()
        }
    }

    impl Clipboard for CountingClipboard {
        fn sequence(&self) -> u32 {
            self.inner.sequence()
        }
        fn get_text(&self) -> Result<Option<String>, ClipboardError> {
            self.text_reads.set(self.text_reads.get() + 1);
            self.inner.get_text()
        }
        fn set_text(&mut self, text: &str) -> Result<(), ClipboardError> {
            self.inner.set_text(text)
        }
        fn get_image(&self) -> Result<Option<ImageData>, ClipboardError> {
            self.image_reads.set(self.image_reads.get() + 1);
            self.inner.get_image()
        }
        fn set_image(&mut self, image: &ImageData) -> Result<(), ClipboardError> {
            self.inner.set_image(image)
        }
        fn get_files(&self) -> Result<Option<Vec<std::path::PathBuf>>, ClipboardError> {
            self.inner.get_files()
        }
        fn set_files(&mut self, paths: &[std::path::PathBuf]) -> Result<(), ClipboardError> {
            self.inner.set_files(paths)
        }
        fn name(&self) -> &'static str {
            "counting"
        }
    }

    #[test]
    fn poll_skips_reading_when_sequence_is_unchanged() {
        let mut cb = CountingClipboard::default();
        cb.inner.user_set("hello");
        let mut st = SyncState::new();
        assert_eq!(st.poll(&cb).as_deref(), Some("hello"));
        assert_eq!(cb.text_reads(), 1);
        // 同一份内容再轮十拍：一次都不该再读内容（只查序号）。
        for _ in 0..10 {
            assert!(st.poll(&cb).is_none());
        }
        assert_eq!(cb.text_reads(), 1, "序号没变时不允许读剪贴板内容");
        cb.inner.user_set("world");
        assert_eq!(st.poll(&cb).as_deref(), Some("world"));
        assert_eq!(cb.text_reads(), 2, "真变化了才读一次");
    }

    #[test]
    fn image_poll_is_gated_by_sequence_too() {
        let mut cb = CountingClipboard::default();
        let img = image(64, 64, 3);
        cb.inner.user_set_image(img.clone());
        let mut st = SyncState::new();
        assert_eq!(st.poll_image(&cb).map(|i| i.bytes()), Some(img.bytes()));
        assert_eq!(cb.image_reads(), 1);
        for _ in 0..10 {
            assert!(st.poll_image(&cb).is_none());
        }
        assert_eq!(
            cb.image_reads(),
            1,
            "大图躺在剪贴板里时，每拍都读一遍像素会把画面挤掉"
        );
        cb.inner.user_set_image(image(64, 64, 4));
        assert!(st.poll_image(&cb).is_some());
        assert_eq!(cb.image_reads(), 2);
    }

    #[test]
    fn local_write_resyncs_sequence_so_next_poll_is_silent() {
        let mut cb = CountingClipboard::default();
        let mut st = SyncState::new();
        st.apply_remote(&mut cb, "from-remote").unwrap();
        let reads = cb.text_reads();
        assert!(st.poll(&cb).is_none(), "自己写进去的内容不能被当成新变化");
        assert_eq!(
            cb.text_reads(),
            reads,
            "本地写入后序号已刷新，轮询不该再读内容"
        );
        // 但用户随后真的改了剪贴板，仍然要能发现。
        cb.inner.user_set("user-edit");
        assert_eq!(st.poll(&cb).as_deref(), Some("user-edit"));
    }

    #[test]
    fn text_and_image_track_their_own_sequence() {
        // 共用一格序号时，poll 处理完这一拍，poll_image 就会误以为"已经处理过"而永远读不到图。
        let mut cb = CountingClipboard::default();
        cb.inner.user_set_image(image(2, 2, 11));
        let mut st = SyncState::new();
        assert!(st.poll(&cb).is_none(), "剪贴板里是图片，没有文本");
        assert_eq!(cb.text_reads(), 1);
        assert!(st.poll_image(&cb).is_some(), "紧接着的图片轮询必须能读到");
        assert_eq!(cb.image_reads(), 1);
    }

    /// 造一张每像素同色的图，便于断言平均值。
    fn solid(w: u32, h: u32, b: u8, g: u8, r: u8, a: u8) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            v.extend_from_slice(&[b, g, r, a]);
        }
        v
    }

    /// 读失败一次的剪贴板：模拟"这一拍剪贴板被别的程序独占"。
    #[derive(Debug, Default)]
    struct FlakyClipboard {
        inner: MemoryClipboard,
        text_failures: std::cell::Cell<u32>,
        image_failures: std::cell::Cell<u32>,
    }

    impl Clipboard for FlakyClipboard {
        fn sequence(&self) -> u32 {
            self.inner.sequence()
        }
        fn get_text(&self) -> Result<Option<String>, ClipboardError> {
            if self.text_failures.get() > 0 {
                self.text_failures.set(self.text_failures.get() - 1);
                return Err(ClipboardError::Platform("剪贴板被占用".into()));
            }
            self.inner.get_text()
        }
        fn set_text(&mut self, text: &str) -> Result<(), ClipboardError> {
            self.inner.set_text(text)
        }
        fn get_image(&self) -> Result<Option<ImageData>, ClipboardError> {
            if self.image_failures.get() > 0 {
                self.image_failures.set(self.image_failures.get() - 1);
                return Err(ClipboardError::Platform("剪贴板被占用".into()));
            }
            self.inner.get_image()
        }
        fn set_image(&mut self, image: &ImageData) -> Result<(), ClipboardError> {
            self.inner.set_image(image)
        }
        fn get_files(&self) -> Result<Option<Vec<std::path::PathBuf>>, ClipboardError> {
            self.inner.get_files()
        }
        fn set_files(&mut self, paths: &[std::path::PathBuf]) -> Result<(), ClipboardError> {
            self.inner.set_files(paths)
        }
        fn name(&self) -> &'static str {
            "flaky"
        }
    }

    #[test]
    fn text_read_failure_does_not_consume_the_change() {
        // 这一拍读失败（剪贴板被独占）不能把变化序号记成"看过"：否则内容永远发不出去，
        // 只能等用户再改一次剪贴板。真实故障就这么来的（验证脚本运行期放图那次）。
        let mut cb = FlakyClipboard::default();
        cb.inner.user_set("hi");
        cb.text_failures.set(1);
        let mut st = SyncState::new();
        assert!(st.poll(&cb).is_none(), "第一拍读失败，不该返回内容");
        assert_eq!(
            st.poll(&cb).as_deref(),
            Some("hi"),
            "下一拍必须重试并读到同一份内容"
        );
    }

    #[test]
    fn image_read_failure_does_not_consume_the_change() {
        let mut cb = FlakyClipboard::default();
        cb.inner.user_set_image(image(16, 16, 5));
        cb.image_failures.set(2);
        let mut st = SyncState::new();
        assert!(st.poll_image(&cb).is_none());
        assert!(st.poll_image(&cb).is_none());
        assert!(st.poll_image(&cb).is_some(), "读失败两次后第三次必须成功");
    }

    #[test]
    fn fit_image_keeps_image_that_already_fits() {
        let px = solid(8, 4, 1, 2, 3, 255);
        let (w, h, out) = fit_image(8, 4, px.clone(), 1024, 8192);
        assert_eq!((w, h), (8, 4));
        assert_eq!(out, px, "放得下就一个字节都不该动");
    }

    #[test]
    fn fit_image_halves_until_under_limit() {
        // 1024x1024 BGRA = 4 MiB；上限压到 1 MiB，减半一次（512x512 = 1 MiB）正好放下。
        let px = solid(1024, 1024, 10, 20, 30, 255);
        let (w, h, out) = fit_image(1024, 1024, px, 1024 * 1024, 8192);
        assert!(out.len() <= 1024 * 1024);
        assert_eq!((w, h), (512, 512), "减半一次就够（1 MiB 正好放下）");
        assert_eq!(out.len(), 512 * 512 * 4);
        assert_eq!(&out[0..4], &[10, 20, 30, 255], "同色图降采样后仍是同色");
    }

    #[test]
    fn fit_image_respects_dimension_limit() {
        // 字节数够小，但单边超过 8192 时也必须缩：协议按尺寸校验。
        let px = solid(3, 20000, 7, 7, 7, 255);
        let (w, h, out) = fit_image(3, 20000, px, 100 * 1024 * 1024, 8192);
        assert!(w <= 8192 && h <= 8192);
        assert_eq!(out.len(), (w * h * 4) as usize);
    }

    #[test]
    fn fit_image_averages_2x2_blocks() {
        // 2x2 四个像素 10/20/30/40，平均 25。
        let mut px = Vec::new();
        for v in [10u8, 20, 30, 40] {
            px.extend_from_slice(&[v, v, v, 255]);
        }
        // 上限设成 4 字节（1x1 的 BGRA）迫使它缩到 1x1。
        let (w, h, out) = fit_image(2, 2, px, 4, 8192);
        assert_eq!((w, h), (1, 1));
        assert_eq!(out[0], 25, "盒式平均应取四个像素的均值");
        assert_eq!(out[3], 255);
    }

    #[test]
    fn fit_image_leaves_inconsistent_buffer_alone() {
        // 长度与尺寸不自洽时不能瞎缩：原样返回，让上层的校验去报错。
        let px = vec![0u8; 7];
        let (w, h, out) = fit_image(4, 4, px.clone(), 4, 8192);
        assert_eq!((w, h), (4, 4));
        assert_eq!(out, px);
    }
}
