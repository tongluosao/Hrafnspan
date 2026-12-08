//! PUNCH2 控制帧：把「双方各写一行候选」升级成多轮会话。
//!
//! 帧是纯文本、一行一帧、key=value 空格分隔（值内不允许空格）：抓包可读、不引序列化依赖；
//! 一期的 `PUNCH a,b` 行仍能被识别（Frame::Legacy），老对端不会被打死。协议只管「说什么」不管「谁先连谁」：
//! 角色由 NAT 分类决定，对称侧发起、锥形侧执行。

use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::net::{IpAddr, SocketAddr};

use crate::{parse_candidates_line, PunchError, MAX_CANDIDATES_V2};

/// 单帧解析上限。候选/出口列表各最多 {@link MAX_CANDIDATES_V2} 条，一帧写不满 1 KiB。
pub const MAX_FRAME: usize = 1024;

/// 编码侧预算：整行（不含换行）不超过这么多字节。
/// 解析上限是给对端兜底的硬线，编码侧必须留余量（读帧缓冲、行尾换行、以后加字段）；push_list 在预算内逐条塞，塞不下的尾部丢弃。
pub const PUNCH2_FRAME_BUDGET: usize = 900;

/// 新协议前缀。旧协议是 `PUNCH `（一个空格）。
pub const PUNCH2_PREFIX: &str = "PUNCH2";

/// 本端对自己 NAT 的粗分。只区分打洞真正关心的两类：
/// 锥形（映射与目的无关）与对称（端口随目的变）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatClass {
    Cone,
    Sym,
}

impl NatClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cone => "cone",
            Self::Sym => "sym",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "cone" => Some(Self::Cone),
            "sym" | "symmetric" => Some(Self::Sym),
            _ => None,
        }
    }
}

/// 会话开头的一次性告知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// 本机安装级的随机标识（16 位十六进制）。用来识别「中继把自己和自己配到一起」。
    pub dev: String,
    pub nat: NatClass,
    /// 本端开了几个打洞套接字。
    pub socks: u8,
    /// 本端公布的自有候选（含手填出口）。
    pub cand: Vec<SocketAddr>,
    /// 出口 IP 并集：对端撒包的目标 IP 清单。
    pub ips: Vec<IpAddr>,
    /// 本端各套接字的观测映射，锥形路径下可直接被对端打。
    pub obs: Vec<SocketAddr>,
}

/// 一条控制帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Hello(Hello),
    /// 「请朝这些 IP 撒第 round 轮，端口表从 idx 开始」。
    Hard {
        round: u32,
        idx: u32,
        tid: u32,
        targets: Vec<IpAddr>,
    },
    /// 「我通了」：告诉对端命中地址与命中的套接字序号，可以停手了。
    Hit {
        peer: SocketAddr,
        sock: u8,
    },
    Bye {
        reason: String,
    },
    /// 一期格式的一行候选。
    Legacy(Vec<SocketAddr>),
}

/// 把一帧渲染成一行（不含换行）。
pub fn encode(frame: &Frame) -> String {
    let mut out = String::with_capacity(128);
    match frame {
        Frame::Hello(hello) => {
            let _ = write!(
                out,
                "{} kind=hello dev={} nat={} socks={}",
                PUNCH2_PREFIX,
                hello.dev,
                hello.nat.as_str(),
                hello.socks
            );
            push_addrs(&mut out, "cand", &hello.cand);
            push_list(&mut out, "ips", &hello.ips, |ip| ip.to_string());
            push_addrs(&mut out, "obs", &hello.obs);
        }
        Frame::Hard {
            round,
            idx,
            tid,
            targets,
        } => {
            let _ = write!(
                out,
                "{} kind=hard round={} idx={} tid={:08x}",
                PUNCH2_PREFIX, round, idx, tid
            );
            push_list(&mut out, "targets", targets, |ip| ip.to_string());
        }
        Frame::Hit { peer, sock } => {
            let _ = write!(
                out,
                "{} kind=hit peer={} sock={}",
                PUNCH2_PREFIX, peer, sock
            );
        }
        Frame::Bye { reason } => {
            let _ = write!(
                out,
                "{} kind=bye reason={}",
                PUNCH2_PREFIX,
                sanitize(reason)
            );
        }
        Frame::Legacy(addrs) => {
            out.push_str(&crate::candidates_line(addrs));
        }
    }
    out
}

/// 解析一行（不含换行）。未知字段忽略——对端加了新字段不该让本端直接判错。
pub fn parse(line: &str) -> Result<Frame, PunchError> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.starts_with("PUNCH ") {
        return parse_candidates_line(line).map(Frame::Legacy);
    }
    let Some(rest) = line.strip_prefix(PUNCH2_PREFIX) else {
        return Err(PunchError::Protocol(format!(
            "缺少 {} 前缀: {}",
            PUNCH2_PREFIX,
            truncate(line)
        )));
    };
    let mut kind = None;
    let mut dev = None;
    let mut nat = None;
    let mut socks = None;
    let mut cand = Vec::new();
    let mut ips = Vec::new();
    let mut obs = Vec::new();
    let mut round = 0u32;
    let mut idx = 0u32;
    let mut tid = 0u32;
    let mut targets: Vec<IpAddr> = Vec::new();
    let mut peer = None;
    let mut sock = None;
    let mut reason = String::new();

    for token in rest.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        match key {
            "kind" => kind = Some(value.to_string()),
            "dev" => dev = Some(value.to_string()),
            "nat" => nat = NatClass::parse(value),
            "socks" => socks = value.parse::<u8>().ok(),
            "cand" => cand = parse_addrs(value)?,
            "ips" => {
                ips = parse_list(value, |s| s.parse::<IpAddr>().ok()).ok_or_else(|| {
                    PunchError::Protocol(format!("出口 IP 解析失败: {}", truncate(value)))
                })?
            }
            "obs" => obs = parse_addrs(value)?,
            "round" => round = value.parse().unwrap_or(0),
            "idx" => idx = value.parse().unwrap_or(0),
            "tid" => tid = u32::from_str_radix(value, 16).unwrap_or(0),
            "targets" => {
                targets = parse_list(value, |s| s.parse::<IpAddr>().ok()).ok_or_else(|| {
                    PunchError::Protocol(format!("targets 解析失败: {}", truncate(value)))
                })?
            }
            "peer" => {
                peer = Some(
                    value
                        .parse::<SocketAddr>()
                        .map_err(|e| PunchError::Protocol(format!("peer 解析失败: {e}")))?,
                )
            }
            "sock" => sock = value.parse::<u8>().ok(),
            "reason" => reason = value.to_string(),
            _ => {}
        }
    }

    match kind.as_deref() {
        Some("hello") => Ok(Frame::Hello(Hello {
            dev: dev.ok_or_else(|| PunchError::Protocol("hello 缺 dev".into()))?,
            nat: nat.unwrap_or(NatClass::Cone),
            socks: socks.unwrap_or(1),
            cand,
            ips,
            obs,
        })),
        Some("hard") => Ok(Frame::Hard {
            round,
            idx,
            tid,
            targets,
        }),
        Some("hit") => Ok(Frame::Hit {
            peer: peer.ok_or_else(|| PunchError::Protocol("hit 缺 peer".into()))?,
            sock: sock.unwrap_or(0),
        }),
        Some("bye") => Ok(Frame::Bye { reason }),
        Some(other) => Err(PunchError::Protocol(format!("未知帧类型: {other}"))),
        None => Err(PunchError::Protocol("帧里没有 kind".into())),
    }
}

/// 写一帧（自动补换行并 flush）。
pub fn write_frame(w: &mut impl Write, frame: &Frame) -> Result<(), PunchError> {
    let mut line = encode(frame);
    if line.len() > MAX_FRAME - 2 {
        // 宁可报错也不截断：截断后的帧在对端是语法错误，更难查。
        return Err(PunchError::Protocol(format!(
            "帧过长: {} 字节（上限 {}）",
            line.len(),
            MAX_FRAME
        )));
    }
    line.push('\n');
    w.write_all(line.as_bytes())?;
    w.flush()?;
    Ok(())
}

/// 读一帧。空行被跳过；超过 `max` 字节判错，避免对端用长行把内存撑爆。
pub fn read_frame(r: &mut impl BufRead, max: usize) -> Result<Frame, PunchError> {
    let mut buf: Vec<u8> = Vec::with_capacity(128);
    loop {
        buf.clear();
        let mut chunk = [0u8; 1];
        loop {
            let n = r.read(&mut chunk)?;
            if n == 0 {
                return Err(PunchError::Protocol("对端关闭了打洞通道".into()));
            }
            if chunk[0] == b'\n' {
                break;
            }
            buf.push(chunk[0]);
            if buf.len() > max {
                return Err(PunchError::Protocol(format!("帧超过 {max} 字节")));
            }
        }
        if buf.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        return parse(&text);
    }
}

fn push_addrs(out: &mut String, key: &str, addrs: &[SocketAddr]) {
    push_list(out, key, addrs, |addr| addr.to_string());
}

fn push_list<T>(out: &mut String, key: &str, items: &[T], render: impl Fn(&T) -> String) {
    if items.is_empty() {
        return;
    }
    // 预算检查在**逐条**这一层：整帧不超过 PUNCH2_FRAME_BUDGET，超了就从尾部丢条目。
    // 丢尾部而不是丢头部，是因为调用方按「最可信的在前」排好了序。
    if out.len() + 1 + key.len() + 1 > PUNCH2_FRAME_BUDGET {
        return;
    }
    out.push(' ');
    out.push_str(key);
    out.push('=');
    for (i, item) in items.iter().take(MAX_CANDIDATES_V2).enumerate() {
        let rendered = sanitize(&render(item));
        let added = rendered.len() + usize::from(i > 0);
        if out.len() + added > PUNCH2_FRAME_BUDGET {
            break;
        }
        if i > 0 {
            out.push(',');
        }
        out.push_str(&rendered);
    }
}

fn parse_addrs(value: &str) -> Result<Vec<SocketAddr>, PunchError> {
    parse_list(value, |s| s.parse::<SocketAddr>().ok())
        .ok_or_else(|| PunchError::Protocol(format!("地址解析失败: {}", truncate(value))))
}

fn parse_list<T>(value: &str, parse_one: impl Fn(&str) -> Option<T>) -> Option<Vec<T>> {
    let mut out = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        out.push(parse_one(part)?);
        if out.len() >= MAX_CANDIDATES_V2 {
            break;
        }
    }
    Some(out)
}

/// 值里不允许空格（空格是字段分隔符）。出问题的只可能是错误信息，替换成连字符。
fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .collect()
}

fn truncate(text: &str) -> String {
    text.chars().take(64).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn hello() -> Frame {
        Frame::Hello(Hello {
            dev: "0011223344556677".into(),
            nat: NatClass::Sym,
            socks: 48,
            cand: vec!["192.168.1.2:4000".parse().unwrap()],
            ips: vec![
                "203.0.113.7".parse().unwrap(),
                "198.51.100.9".parse().unwrap(),
            ],
            obs: vec!["203.0.113.7:4000".parse().unwrap()],
        })
    }

    #[test]
    fn hello_round_trips() {
        let encoded = encode(&hello());
        assert!(encoded.starts_with("PUNCH2 kind=hello"));
        assert_eq!(parse(&encoded).unwrap(), hello());
    }

    #[test]
    fn hard_round_trips_with_targets() {
        let frame = Frame::Hard {
            round: 3,
            idx: 2400,
            tid: 0xdead_beef,
            targets: vec!["203.0.113.7".parse().unwrap()],
        };
        let encoded = encode(&frame);
        assert!(encoded.contains("tid=deadbeef"), "{encoded}");
        assert_eq!(parse(&encoded).unwrap(), frame);
    }

    #[test]
    fn hit_round_trips() {
        let frame = Frame::Hit {
            peer: "203.0.113.7:5555".parse().unwrap(),
            sock: 12,
        };
        assert_eq!(parse(&encode(&frame)).unwrap(), frame);
    }

    #[test]
    fn legacy_line_is_understood() {
        let frame = parse("PUNCH 1.2.3.4:5,6.7.8.9:10").unwrap();
        assert_eq!(
            frame,
            Frame::Legacy(vec![
                "1.2.3.4:5".parse().unwrap(),
                "6.7.8.9:10".parse().unwrap()
            ])
        );
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let line = "PUNCH2 kind=bye reason=no_hit future=1";
        assert_eq!(
            parse(line).unwrap(),
            Frame::Bye {
                reason: "no_hit".into()
            }
        );
    }

    #[test]
    fn frame_without_kind_is_rejected() {
        let err = parse("PUNCH2 dev=abc").unwrap_err();
        assert!(format!("{err}").contains("kind"), "{err}");
    }

    #[test]
    fn frame_without_prefix_is_rejected() {
        let err = parse("hello dev=abc").unwrap_err();
        assert!(format!("{err}").contains("PUNCH2"), "{err}");
    }

    #[test]
    fn oversized_line_is_rejected() {
        let long = format!("PUNCH2 kind=bye reason={}", "x".repeat(64));
        let mut cursor = Cursor::new(long.into_bytes());
        let err = read_frame(&mut cursor, 16).unwrap_err();
        assert!(format!("{err}").contains("16"), "{err}");
    }

    #[test]
    fn blank_lines_are_skipped() {
        let mut cursor = Cursor::new(b"\n\nPUNCH2 kind=bye reason=timeout\n".to_vec());
        assert_eq!(
            read_frame(&mut cursor, MAX_FRAME).unwrap(),
            Frame::Bye {
                reason: "timeout".into()
            }
        );
    }

    #[test]
    fn write_then_read_round_trips() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &hello()).unwrap();
        write_frame(
            &mut buf,
            &Frame::Bye {
                reason: "no_map".into(),
            },
        )
        .unwrap();
        let mut cursor = Cursor::new(buf);
        assert_eq!(read_frame(&mut cursor, MAX_FRAME).unwrap(), hello());
        assert_eq!(
            read_frame(&mut cursor, MAX_FRAME).unwrap(),
            Frame::Bye {
                reason: "no_map".into()
            }
        );
    }

    #[test]
    fn lists_are_capped_at_candidate_limit() {
        // 40 条进去，最多留 MAX_CANDIDATES_V2 条（二期上限 24，一期文本行仍是 8）。
        let ips: Vec<IpAddr> = (1..=40)
            .map(|i| IpAddr::from([10, 0, 0, i as u8]))
            .collect();
        let frame = Frame::Hello(Hello {
            dev: "aa".into(),
            nat: NatClass::Cone,
            socks: 1,
            cand: vec![],
            ips,
            obs: vec![],
        });
        let encoded = encode(&frame);
        let Frame::Hello(back) = parse(&encoded).unwrap() else {
            panic!("not hello");
        };
        assert_eq!(back.ips.len(), MAX_CANDIDATES_V2);
    }

    /// 24 条 IPv6 候选（每条最长形态）+ 24 条出口，编码后必须仍在一帧预算内：
    /// 超预算的尾部条目被丢掉，而不是编出一个对端收不了的帧。
    #[test]
    fn long_hello_stays_within_the_encode_budget() {
        let cand: Vec<SocketAddr> = (1..=24)
            .map(|i| {
                format!("[2001:db8:1234:5678:9abc:def0:1234:{i:04x}]:65535")
                    .parse()
                    .unwrap()
            })
            .collect();
        let ips: Vec<IpAddr> = (1..=24)
            .map(|i| {
                format!("2001:db8:1234:5678:9abc:def0:1234:{i:04x}")
                    .parse()
                    .unwrap()
            })
            .collect();
        let frame = Frame::Hello(Hello {
            dev: "0011223344556677".into(),
            nat: NatClass::Sym,
            socks: 48,
            cand: cand.clone(),
            ips,
            obs: cand,
        });
        let encoded = encode(&frame);
        assert!(
            encoded.len() <= PUNCH2_FRAME_BUDGET,
            "整帧 {} 字节超预算 {}",
            encoded.len(),
            PUNCH2_FRAME_BUDGET
        );
        // 预算内编出来的帧必须能被自己解析回去（不截断成语法错误）。
        assert!(parse(&encoded).is_ok(), "预算内的帧必须可解析");
    }
}
