//! vdd_settings.xml 的最小读写实现（不引入第三方 XML crate）。
//!
//! 驱动只认「元素名 + 文本节点」这一层结构（Driver.cpp 用 XmlLite 顺序读，从不看属性/命名空间），而我们只需要改两处
//! （monitor count、分辨率表），其余节点必须原样保留（colour / cursor / iddcx / logging / hdr_advanced 是用户的显示偏好），
//! 所以用一个几百行的 DOM 让「未知节点保留」成为结构性保证，比正则替换安全得多。
//!
//! 与驱动行为的对齐点（全部来自 Driver.cpp 源码）：驱动按文档顺序扫描文本节点、遇到名字是 count 的就
//! monitorcount = stoi(...)，所以「最后一个 count 节点赢」；读的时候照这个规则，写的时候把所有 count 节点都改写。
//! count=0 是无效配置（if (monitorcount == 0) monitorcount = 1），最少 1 块，对外把 0 钳成 1 并写进返回值（effective count）。
//! <resolution> 要 width/height/refresh_rate 三个齐了才成一条模式，<global> 里的每个 g_refresh_rate 会与
//! resolutions 里的每个 (width,height) 交叉再生成模式。渲染时重新缩进、注释原样保留：「节点保留」是保证，「字节级原样」不是。

use crate::backend::ModeSpec;

/// XML 解析/渲染错误。
#[derive(Debug, thiserror::Error)]
pub enum XmlError {
    #[error("XML 没有根元素")]
    NoRoot,
    #[error("XML 结构错误：{0}")]
    Structure(String),
}

impl From<XmlError> for crate::VddError {
    fn from(value: XmlError) -> Self {
        crate::VddError::Mtt(format!("vdd_settings.xml 解析失败：{value}"))
    }
}

/// 一个元素节点：名字、原样保留的属性文本、子节点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    pub name: String,
    /// 名字之后、> 之前的原始文本（含前导空格），原样写回。
    pub attrs: String,
    pub nodes: Vec<Node>,
}

/// 子节点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Element(Element),
    Text(String),
    Comment(String),
}

impl Element {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            attrs: String::new(),
            nodes: Vec::new(),
        }
    }

    /// 直接子元素。
    pub fn child(&self, name: &str) -> Option<&Element> {
        self.nodes.iter().find_map(|node| match node {
            Node::Element(element) if element.name == name => Some(element),
            _ => None,
        })
    }

    pub fn child_mut(&mut self, name: &str) -> Option<&mut Element> {
        self.nodes.iter_mut().find_map(|node| match node {
            Node::Element(element) if element.name == name => Some(element),
            _ => None,
        })
    }

    /// 拿到子元素，没有就新建（追加到末尾，读起来更像人写的文件）。
    pub fn ensure_child(&mut self, name: &str) -> &mut Element {
        if self.child(name).is_none() {
            self.nodes.push(Node::Element(Element::new(name)));
        }
        self.child_mut(name).expect("上面刚插入")
    }

    /// 直接子元素名字（诊断用）。
    pub fn child_names(&self) -> Vec<&str> {
        self.nodes
            .iter()
            .filter_map(|node| match node {
                Node::Element(element) => Some(element.name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// 本元素的文本内容（直接 Text 子节点拼接后 trim）。
    pub fn text(&self) -> String {
        let mut out = String::new();
        for node in &self.nodes {
            if let Node::Text(text) = node {
                out.push_str(text);
            }
        }
        out.trim().to_string()
    }

    /// 替换文本内容（丢掉原本的 Text 子节点，保留子元素与注释）。
    pub fn set_text(&mut self, value: &str) {
        self.nodes.retain(|node| !matches!(node, Node::Text(_)));
        self.nodes.insert(0, Node::Text(value.to_string()));
    }

    /// 深度优先收集所有同名元素（文档顺序）。
    fn collect_named<'a>(&'a self, name: &str, out: &mut Vec<&'a Element>) {
        if self.name == name {
            out.push(self);
        }
        for node in &self.nodes {
            if let Node::Element(element) = node {
                element.collect_named(name, out);
            }
        }
    }

    /// 文档顺序里最后一个同名元素的文本（驱动就是「最后写入的 count 生效」）。
    pub fn last_text_named(&self, name: &str) -> Option<String> {
        let mut found = Vec::new();
        self.collect_named(name, &mut found);
        found.last().map(|element| element.text())
    }

    /// 把所有同名元素的文本改成同一个值；返回改动了几个。
    pub fn set_text_named(&mut self, name: &str, value: &str) -> usize {
        fn rewrite(element: &mut Element, name: &str, value: &str, hits: &mut usize) {
            if element.name == name {
                element.set_text(value);
                *hits += 1;
            }
            for node in &mut element.nodes {
                if let Node::Element(child) = node {
                    rewrite(child, name, value, hits);
                }
            }
        }
        let mut hits = 0;
        rewrite(self, name, value, &mut hits);
        hits
    }
}

/// 解析一段 XML 文本，返回根元素（根元素之外的注释被丢弃，需要保留请用 parse_document）。
pub fn parse(text: &str) -> Result<Element, XmlError> {
    parse_document(text).map(|(_, root)| root)
}

/// 解析整篇文档：返回（根元素之外的注释, 根元素）。
/// 单独返回 prolog 是因为上游随包的 vdd_settings.xml 在根元素之前带注释，回写时丢掉等于把第三方文件改成自己写的东西；
/// 代价是根元素之后出现的注释也会被提到根元素之前（位置变化，内容不丢）。
pub fn parse_document(text: &str) -> Result<(Vec<String>, Element), XmlError> {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    // 栈里保存还没闭合的元素；闭合时把元素挂到父节点上。
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    let mut prolog: Vec<String> = Vec::new();

    while pos < bytes.len() {
        if bytes[pos] != b'<' {
            // 文本节点：一直读到下一个 <。
            let start = pos;
            while pos < bytes.len() && bytes[pos] != b'<' {
                pos += 1;
            }
            let chunk = &text[start..pos];
            if let Some(current) = stack.last_mut() {
                let trimmed = chunk.trim();
                if !trimmed.is_empty() {
                    current.nodes.push(Node::Text(trimmed.to_string()));
                }
            }
            continue;
        }

        // 到这里一定是 <。
        let rest = &text[pos..];
        if rest.starts_with("<?") {
            // XML 声明/处理指令：跳过。
            pos += rest
                .find("?>")
                .ok_or_else(|| XmlError::Structure("处理指令没有结束的 ?>".to_string()))?
                + 2;
        } else if rest.starts_with("<!--") {
            let end = rest
                .find("-->")
                .ok_or_else(|| XmlError::Structure("注释没有结束的 -->".to_string()))?;
            let body = rest[4..end].trim().to_string();
            match stack.last_mut() {
                // 元素内部的注释跟着父元素走，往返后位置不变。
                Some(current) => current.nodes.push(Node::Comment(body)),
                // 根元素之前/之后的注释没有父元素可挂：收进 prolog，渲染时写在
                // XML 声明与根元素之间，而不是丢掉。
                None => prolog.push(body),
            }
            pos += end + 3;
        } else if rest.starts_with("</") {
            let end = rest
                .find('>')
                .ok_or_else(|| XmlError::Structure("闭合标签没有 >".to_string()))?;
            let name = rest[2..end].trim().to_string();
            let element = stack
                .pop()
                .ok_or_else(|| XmlError::Structure(format!("多余的闭合标签 </{name}>")))?;
            if element.name != name {
                return Err(XmlError::Structure(format!(
                    "闭合标签不匹配：期望 </{}>，实际 </{name}>",
                    element.name
                )));
            }
            finish(element, &mut stack, &mut root)?;
            pos += end + 1;
        } else if rest.starts_with("<!") {
            // DOCTYPE / CDATA 这类我们不支持的构造：明确报错，而不是悄悄吞掉内容。
            let end = rest
                .find('>')
                .ok_or_else(|| XmlError::Structure("<!...> 没有 >".to_string()))?;
            let kind = rest[..end.min(9)].to_string();
            return Err(XmlError::Structure(format!(
                "不支持 {kind}… 这类节点（vdd_settings.xml 里不该出现）"
            )));
        } else {
            // 开始标签或自闭合标签。
            let end = rest
                .find('>')
                .ok_or_else(|| XmlError::Structure("开始标签没有 >".to_string()))?;
            let inner = &rest[1..end];
            let self_closing = inner.ends_with('/');
            let inner = if self_closing {
                &inner[..inner.len() - 1]
            } else {
                inner
            };
            let name_end = inner
                .find(|c: char| c.is_whitespace())
                .unwrap_or(inner.len());
            let name = inner[..name_end].to_string();
            if name.is_empty() {
                return Err(XmlError::Structure("标签名为空".to_string()));
            }
            let attrs = inner[name_end..].trim_end().to_string();
            let element = Element {
                name,
                attrs,
                nodes: Vec::new(),
            };
            if self_closing {
                finish(element, &mut stack, &mut root)?;
            } else {
                stack.push(element);
            }
            pos += end + 1;
        }
    }

    if let Some(extra) = stack.last() {
        return Err(XmlError::Structure(format!(
            "元素 <{}> 没有闭合",
            extra.name
        )));
    }
    let root = root.ok_or(XmlError::NoRoot)?;
    Ok((prolog, root))
}

fn finish(
    element: Element,
    stack: &mut [Element],
    root: &mut Option<Element>,
) -> Result<(), XmlError> {
    match stack.last_mut() {
        Some(parent) => {
            parent.nodes.push(Node::Element(element));
            Ok(())
        }
        None => {
            if root.is_some() {
                return Err(XmlError::Structure("出现了多个根元素".to_string()));
            }
            *root = Some(element);
            Ok(())
        }
    }
}

/// 渲染成带缩进的 XML 文本（带 XML 声明，LF 换行）。
pub fn render(root: &Element) -> String {
    render_document(&[], root)
}

/// 渲染整篇文档：XML 声明 → prolog 注释（各占一行）→ 根元素。
pub fn render_document(prolog: &[String], root: &Element) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    for comment in prolog {
        // 与元素内部注释保持同一种排版（<!-- 文本 -->），且不允许出现 "--"。
        out.push_str(&format!("<!-- {} -->\n", comment.replace("--", "- -")));
    }
    render_element(root, 0, &mut out);
    out
}

fn render_element(element: &Element, depth: usize, out: &mut String) {
    let pad = "    ".repeat(depth);
    let has_element_children = element
        .nodes
        .iter()
        .any(|node| matches!(node, Node::Element(_) | Node::Comment(_)));
    let text = element.text();
    if !has_element_children {
        if text.is_empty() {
            out.push_str(&format!("{pad}<{}{} />\n", element.name, element.attrs));
        } else {
            out.push_str(&format!(
                "{pad}<{}{}>{}</{}>\n",
                element.name,
                element.attrs,
                escape(&text),
                element.name
            ));
        }
        return;
    }
    out.push_str(&format!("{pad}<{}{}>\n", element.name, element.attrs));
    if !text.is_empty() {
        // 混合内容：文本放在子元素之前（配置文件里没有这种结构，但别丢数据）。
        out.push_str(&format!("{pad}    {}\n", escape(&text)));
    }
    for node in &element.nodes {
        match node {
            Node::Element(child) => render_element(child, depth + 1, out),
            Node::Comment(comment) => {
                out.push_str(&format!(
                    "{pad}    <!-- {} -->\n",
                    comment.replace("--", "- -")
                ));
            }
            Node::Text(_) => {}
        }
    }
    out.push_str(&format!("{pad}</{}>\n", element.name));
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 驱动最少给 1 块虚拟屏：if (monitorcount == 0) monitorcount = 1;（Driver.cpp:2726）。
/// 「写 0 来禁用」是无效配置，对外暴露成 1 才不会让调用方以为关掉了。
pub const MIN_MONITORS: u32 = 1;
/// 我们自己的保守上限：驱动没有声明上限，16 已经远超任何真实用途，
/// 设上限是为了防止写坏文件（比如传进来 u32::MAX 把驱动撑死）。
pub const MAX_MONITORS: u32 = 16;

/// vdd_settings.xml 的语义视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// 根元素之外的注释（上游随包文件里就有），回写时原样带回。
    prolog: Vec<String>,
    root: Element,
}

impl Settings {
    pub fn parse(text: &str) -> Result<Self, XmlError> {
        let (prolog, root) = parse_document(text)?;
        Ok(Self { prolog, root })
    }

    /// 从根元素构造（测试与「从随包模板拷贝」用）。prolog 为空。
    pub fn from_root(root: Element) -> Self {
        Self {
            prolog: Vec::new(),
            root,
        }
    }

    /// 最小可用骨架：随包 vdd_settings.xml 丢失时兜底，保证 set_monitors 有地方写。
    ///
    /// 默认值与上游随包文件一致（1920x1080@60 / 1 块屏 / 硬件光标开），不追求覆盖全部选项。
    pub fn template() -> Self {
        let xml = r#"<vdd_settings>
    <monitors>
        <count>1</count>
    </monitors>
    <gpu>
        <friendlyname>default</friendlyname>
    </gpu>
    <global>
        <g_refresh_rate>60</g_refresh_rate>
    </global>
    <resolutions>
        <resolution>
            <width>1920</width>
            <height>1080</height>
            <refresh_rate>60</refresh_rate>
        </resolution>
    </resolutions>
</vdd_settings>
"#;
        Self::parse(xml).expect("内置模板必须能被自己解析（有单测覆盖）")
    }

    pub fn root(&self) -> &Element {
        &self.root
    }

    pub fn to_xml(&self) -> String {
        render_document(&self.prolog, &self.root)
    }

    /// 生效的显示器数量：文档顺序最后一个 count；缺失/非数字按 1；0 钳成 1。
    pub fn monitor_count(&self) -> u32 {
        let raw = self
            .root
            .last_text_named("count")
            .and_then(|text| text.trim().parse::<u32>().ok())
            .unwrap_or(MIN_MONITORS);
        raw.clamp(MIN_MONITORS, MAX_MONITORS)
    }

    /// 写入显示器数量，返回实际生效值（0 会被钳成 1，超过上限会被钳到上限）。
    pub fn set_monitor_count(&mut self, count: u32) -> u32 {
        let effective = count.clamp(MIN_MONITORS, MAX_MONITORS);
        let text = effective.to_string();
        // 先把 <monitors><count> 建出来，再统一改写所有 count 节点：
        // 驱动读的是「任意 count 文本节点」，全部写同一个值才不会互相打架。
        let monitors = self.root.ensure_child("monitors");
        monitors.ensure_child("count").set_text(&text);
        self.root.set_text_named("count", &text);
        effective
    }

    /// <resolutions> 里成组出现的模式（width/height/refresh_rate 缺一不可）。
    pub fn resolutions(&self) -> Vec<ModeSpec> {
        let Some(resolutions) = self.root.child("resolutions") else {
            return Vec::new();
        };
        resolutions
            .nodes
            .iter()
            .filter_map(|node| match node {
                Node::Element(element) if element.name == "resolution" => {
                    let width = element.child("width")?.text().parse().ok()?;
                    let height = element.child("height")?.text().parse().ok()?;
                    let refresh = element.child("refresh_rate")?.text().parse().ok()?;
                    Some(ModeSpec {
                        width,
                        height,
                        refresh,
                    })
                }
                _ => None,
            })
            .collect()
    }

    /// 替换 <resolutions> 的内容（其它节点保持不动）。
    pub fn set_resolutions(&mut self, modes: &[ModeSpec]) {
        let resolutions = self.root.ensure_child("resolutions");
        resolutions
            .nodes
            .retain(|node| !matches!(node, Node::Element(element) if element.name == "resolution"));
        for mode in modes {
            let mut resolution = Element::new("resolution");
            resolution
                .ensure_child("width")
                .set_text(&mode.width.to_string());
            resolution
                .ensure_child("height")
                .set_text(&mode.height.to_string());
            resolution
                .ensure_child("refresh_rate")
                .set_text(&mode.refresh.to_string());
            resolutions.nodes.push(Node::Element(resolution));
        }
    }

    /// <global> 里的刷新率列表（会与全部分辨率交叉生成模式）。
    pub fn global_refresh_rates(&self) -> Vec<u32> {
        let Some(global) = self.root.child("global") else {
            return Vec::new();
        };
        global
            .nodes
            .iter()
            .filter_map(|node| match node {
                Node::Element(element) if element.name == "g_refresh_rate" => {
                    element.text().parse().ok()
                }
                _ => None,
            })
            .collect()
    }

    /// 写 <global> 的刷新率列表（去重、保持顺序、丢掉 0）。
    pub fn set_global_refresh_rates(&mut self, rates: &[u32]) {
        let global = self.root.ensure_child("global");
        global.nodes.retain(
            |node| !matches!(node, Node::Element(element) if element.name == "g_refresh_rate"),
        );
        let mut seen = Vec::new();
        for rate in rates.iter().copied().filter(|rate| *rate > 0) {
            if seen.contains(&rate) {
                continue;
            }
            seen.push(rate);
            let mut element = Element::new("g_refresh_rate");
            element.set_text(&rate.to_string());
            global.nodes.push(Node::Element(element));
        }
    }

    /// 驱动实际会生成的全部模式：显式 <resolution> 三条 + 「global × 分辨率对」的交叉。
    /// 与 Driver.cpp 一致：交叉用的是 resolutions 集合里的 (width,height)，所以即使某条 <resolution> 的 refresh_rate 被删掉，它的宽高仍参与交叉。
    pub fn expanded_modes(&self) -> Vec<ModeSpec> {
        let mut out = self.resolutions();
        let rates = self.global_refresh_rates();
        let pairs: Vec<(u32, u32)> = out.iter().map(|mode| (mode.width, mode.height)).collect();
        for rate in rates {
            for (width, height) in &pairs {
                out.push(ModeSpec {
                    width: *width,
                    height: *height,
                    refresh: rate,
                });
            }
        }
        dedup_modes(out)
    }
}

/// 去重（保持首次出现顺序）。
pub fn dedup_modes(modes: Vec<ModeSpec>) -> Vec<ModeSpec> {
    let mut out: Vec<ModeSpec> = Vec::with_capacity(modes.len());
    for mode in modes {
        if !out.contains(&mode) {
            out.push(mode);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version='1.0' encoding='utf-8'?>
<!-- 上游随包文件的节选：故意保留注释与未知节点 -->
<vdd_settings>
    <monitors>
        <count>1</count>
    </monitors>
    <gpu>
        <friendlyname>default</friendlyname>
    </gpu>
    <global>
        <g_refresh_rate>60</g_refresh_rate>
        <g_refresh_rate>144</g_refresh_rate>
    </global>
    <resolutions>
        <resolution>
            <width>1920</width>
            <height>1080</height>
            <refresh_rate>60</refresh_rate>
        </resolution>
    </resolutions>
    <colour>
        <SDR10bit>false</SDR10bit>
        <HDRPlus>true</HDRPlus>
        <ColourFormat>YCbCr444</ColourFormat>
    </colour>
    <cursor>
        <HardwareCursor>true</HardwareCursor>
    </cursor>
    <iddcx>
        <D3D12SwapChain>true</D3D12SwapChain>
        <StaticDesktopReencodeFrameCount>7</StaticDesktopReencodeFrameCount>
    </iddcx>
    <logging>
        <SendLogsThroughPipe>true</SendLogsThroughPipe>
        <debuglogging>false</debuglogging>
    </logging>
</vdd_settings>
"#;

    #[test]
    fn parses_count_and_resolutions() {
        let settings = Settings::parse(SAMPLE).unwrap();
        assert_eq!(settings.monitor_count(), 1);
        assert_eq!(
            settings.resolutions(),
            vec![ModeSpec {
                width: 1920,
                height: 1080,
                refresh: 60
            }]
        );
        assert_eq!(settings.global_refresh_rates(), vec![60, 144]);
    }

    #[test]
    fn monitor_count_zero_is_clamped_to_one() {
        // 驱动源码：if (monitorcount == 0) monitorcount = 1;
        // 「写 0 关掉虚拟屏」在 26.12.3 上无效，这里必须把事实暴露出来。
        let mut settings = Settings::parse(SAMPLE).unwrap();
        assert_eq!(settings.set_monitor_count(0), 1);
        assert_eq!(settings.monitor_count(), 1);
        let xml = settings.to_xml();
        assert!(xml.contains("<count>1</count>"), "{xml}");
        assert!(!xml.contains("<count>0</count>"), "{xml}");
    }

    #[test]
    fn monitor_count_clamps_to_upper_bound() {
        let mut settings = Settings::parse(SAMPLE).unwrap();
        assert_eq!(settings.set_monitor_count(u32::MAX), MAX_MONITORS);
        assert_eq!(settings.monitor_count(), MAX_MONITORS);
    }

    #[test]
    fn unknown_nodes_and_comments_survive_roundtrip() {
        let mut settings = Settings::parse(SAMPLE).unwrap();
        settings.set_monitor_count(3);
        settings.set_resolutions(&[
            ModeSpec {
                width: 2560,
                height: 1600,
                refresh: 60,
            },
            ModeSpec {
                width: 3840,
                height: 2160,
                refresh: 120,
            },
        ]);
        settings.set_global_refresh_rates(&[60, 120, 60]);
        let xml = settings.to_xml();
        // 未知/不关心的节点一个都不能丢：用户就是靠它们调 HDR / 光标 / 日志的。
        for needle in [
            "<friendlyname>default</friendlyname>",
            "<HDRPlus>true</HDRPlus>",
            "<ColourFormat>YCbCr444</ColourFormat>",
            "<HardwareCursor>true</HardwareCursor>",
            "<StaticDesktopReencodeFrameCount>7</StaticDesktopReencodeFrameCount>",
            "<SendLogsThroughPipe>true</SendLogsThroughPipe>",
            "<!-- 上游随包文件的节选",
        ] {
            assert!(xml.contains(needle), "丢失 {needle}\n{xml}");
        }
        let reparsed = Settings::parse(&xml).unwrap();
        assert_eq!(reparsed.monitor_count(), 3);
        assert_eq!(reparsed.resolutions().len(), 2);
        assert_eq!(reparsed.global_refresh_rates(), vec![60, 120]);
    }

    #[test]
    fn every_count_node_is_rewritten() {
        // 驱动会读任意位置的 count 文本节点；两处 count 不一致时行为取决于顺序。
        // 我们统一改写，让「文件里的 count」只有一个含义。
        let xml = r#"<vdd_settings>
    <monitors><count>2</count></monitors>
    <extra><count>5</count></extra>
</vdd_settings>"#;
        let mut settings = Settings::parse(xml).unwrap();
        assert_eq!(
            settings.monitor_count(),
            5,
            "最后一个 count 节点生效（与驱动一致）"
        );
        assert_eq!(settings.set_monitor_count(4), 4);
        assert_eq!(settings.monitor_count(), 4);
        assert_eq!(
            settings.root().last_text_named("count").as_deref(),
            Some("4")
        );
    }

    #[test]
    fn resolution_needs_all_three_values() {
        let xml = r#"<vdd_settings>
    <resolutions>
        <resolution><width>1920</width><height>1080</height></resolution>
        <resolution><width>2560</width><height>1440</height><refresh_rate>75</refresh_rate></resolution>
    </resolutions>
</vdd_settings>"#;
        let settings = Settings::parse(xml).unwrap();
        assert_eq!(
            settings.resolutions(),
            vec![ModeSpec {
                width: 2560,
                height: 1440,
                refresh: 75
            }]
        );
    }

    #[test]
    fn global_rates_cross_with_resolutions() {
        let settings = Settings::parse(SAMPLE).unwrap();
        let modes = settings.expanded_modes();
        // 显式 1920x1080@60 + 两条 global（60/144）×1920x1080；60 重复所以去重后 2 条。
        assert_eq!(
            modes,
            vec![
                ModeSpec {
                    width: 1920,
                    height: 1080,
                    refresh: 60
                },
                ModeSpec {
                    width: 1920,
                    height: 1080,
                    refresh: 144
                },
            ]
        );
    }

    #[test]
    fn malformed_xml_reports_structure_error() {
        assert!(Settings::parse("<vdd_settings><monitors>").is_err());
        assert!(Settings::parse("<a></b>").is_err());
        assert!(Settings::parse("").is_err());
        assert!(Settings::parse("<!DOCTYPE x><a/>").is_err());
    }

    #[test]
    fn template_is_valid_and_self_consistent() {
        let settings = Settings::template();
        assert_eq!(settings.monitor_count(), 1);
        assert_eq!(settings.resolutions().len(), 1);
        let reparsed = Settings::parse(&settings.to_xml()).unwrap();
        assert_eq!(reparsed, settings);
    }

    #[test]
    fn real_bundled_settings_file_parses() {
        // 随包文件是真实输入：解析不了说明我们的解析器对上游格式有假设错误。
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../third_party/vdd/vdd_settings.xml");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()));
        let settings = Settings::parse(&text).unwrap();
        assert!(settings.monitor_count() >= 1);
        assert!(!settings.resolutions().is_empty());
        let roundtrip = Settings::parse(&settings.to_xml()).unwrap();
        assert_eq!(roundtrip.monitor_count(), settings.monitor_count());
        assert_eq!(roundtrip.resolutions(), settings.resolutions());
    }
}
