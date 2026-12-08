//! 随机输入的健壮性自检（不引 proptest / cargo-fuzz）。
//!
//! 线上格式每一段都由对端字节驱动：一条损坏或恶意的消息不该让进程崩掉。这里用确定性 PRNG 造随机缓冲与
//! 部分可信的头部，跑固定次数逐项统计「解析成功」与「按预期报错」；只有真的 panic 才算失败。
//! 用现成 fuzz 框架需 nightly/额外工具链，而这里要的是每次 CI 都能跑、失败可复现的固定种子回归。

use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Result};

use hrafnspan_proto::{flags, CodecId, FrameHeader, Message, MessageKind, Reassembler};

/// 一帧结构完全合法的头部：随机化从它出发，才能走到「字段合法但内容怪」的深水区。
fn plausible_header() -> FrameHeader {
    FrameHeader {
        frame_id: 1,
        capture_ts_us: 0,
        width: 640,
        height: 360,
        codec: CodecId::H264AnnexB,
        flag_bits: flags::KEYFRAME | flags::LAST_FRAGMENT,
        frag_index: 0,
        frag_count: 1,
        total_len: 16,
        fec_group: 0,
    }
}

/// 确定性 xorshift64*：同 seed 同序列，出了问题能拿 seed 复现。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // 0 是 xorshift 的不动点，会一直吐 0；换成常量避免「随机」变常量。
        Rng(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for slot in buf.iter_mut() {
            *slot = (self.next_u64() >> 24) as u8;
        }
    }

    /// 偏「像文本」的字节：JSON / 日志解析器更容易走进有用分支，
    /// 纯随机 0..255 里大半是非法 UTF-8，第一层就被挡回去，测不到深水区。
    fn text_byte(&mut self) -> u8 {
        const ALPHABET: &[u8] = b"{}[]\",:0123456789abcdefghijklmnopqrstuvwxyz \\/\n-_.+";
        ALPHABET[self.below(ALPHABET.len())]
    }
}

#[derive(Default, Clone, Copy)]
struct Tally {
    iter: u64,
    ok: u64,
    err: u64,
    extra: u64,
    panics: u64,
}

/// 跑一次闭包，把 panic 变成计数：模糊测试的目的就是「崩了要报出来」而不是崩掉整个命令。
fn guard<T>(f: impl FnOnce() -> T, panics: &AtomicU64) -> Option<T> {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(_) => {
            panics.fetch_add(1, Ordering::Relaxed);
            None
        }
    }
}

/// 七个目标的随机输入回归。返回 Ok 表示全程没有 panic。
pub fn run(iters: u64, seed: u64) -> Result<()> {
    let iters = iters.max(1);
    println!("fuzz: iters={iters} seed={seed}");
    let panics = AtomicU64::new(0);
    // 静音默认 hook（会把每次 panic 的堆栈刷满 stderr），但把第一条 panic 的信息留下来：
    // 「崩了」本身没有价值，知道崩在哪个解析器、哪一行才有。
    let first_panic: std::sync::Arc<std::sync::Mutex<Option<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let prev_hook = panic::take_hook();
    {
        let slot = first_panic.clone();
        panic::set_hook(Box::new(move |info| {
            if let Ok(mut guard) = slot.lock() {
                if guard.is_none() {
                    *guard = Some(info.to_string());
                }
            }
        }));
    }
    let mut rng = Rng::new(seed);

    // ---- 目标 1：线上消息（类型字节 + 载荷） ----
    let mut msg = Tally::default();
    let msg_before = panics.load(Ordering::Relaxed);
    for _ in 0..iters {
        let kind_byte = (rng.next_u64() >> 24) as u8;
        let mut payload = vec![0u8; rng.below(1024)];
        rng.fill(&mut payload);
        msg.iter += 1;
        match guard(
            || match MessageKind::from_u8(kind_byte) {
                Ok(kind) => Message::from_payload(kind, &payload).map(|_| ()),
                Err(e) => Err(e),
            },
            &panics,
        ) {
            Some(Ok(())) => msg.ok += 1,
            Some(Err(_)) => msg.err += 1,
            None => {}
        }
    }

    // ---- 目标 2：帧头（从合法头部出发做单字节翻转，偶尔整体随机 / 长度不足） ----
    let mut hdr = Tally::default();
    let hdr_before = panics.load(Ordering::Relaxed);
    let valid = plausible_header().encode();
    for _ in 0..iters {
        let mut buf = valid;
        let flips = 1 + rng.below(3);
        for _ in 0..flips {
            let i = rng.below(valid.len());
            buf[i] ^= 1u8 << rng.below(8);
        }
        // 四分之一整体随机（连魔数一起错），四分之一截短到不足 32 字节。
        let mode = rng.below(4);
        if mode == 0 {
            rng.fill(&mut buf);
        }
        hdr.iter += 1;
        let n = if mode == 1 {
            8 + rng.below(24)
        } else {
            buf.len()
        };
        match guard(|| FrameHeader::decode(&buf[..n]), &panics) {
            Some(Ok(_)) => hdr.ok += 1,
            Some(Err(_)) => hdr.err += 1,
            None => {}
        }
    }

    // ---- 目标 3：重组器（合法头部 + 随机载荷；四分之一把头部也搅乱） ----
    let mut reasm = Reassembler::new();
    let mut re = Tally::default();
    let re_before = panics.load(Ordering::Relaxed);
    for step in 0..iters {
        // 帧号递增、total_len 与载荷一致：这样大多数输入是「结构完全合法」的帧，
        // 才会真的走到交付、乱序窗口、缓存淘汰与 FEC 这些深水区；
        // 帧号全用 1 的话第二片起就被当成过时帧直接丢掉了。
        let body_len = rng.below(2048);
        let header = FrameHeader {
            frame_id: (step % 200_000) as u32,
            total_len: body_len as u32,
            ..plausible_header()
        };
        let mut buf = vec![0u8; 32 + body_len];
        buf[..32].copy_from_slice(&header.encode());
        let body = buf.len();
        rng.fill(&mut buf[32..body]);
        if rng.below(4) == 0 {
            // 头部也搅乱：可能连魔数都不对，走「直接拒绝」那条路。
            for _ in 0..(1 + rng.below(3)) {
                let i = rng.below(32);
                buf[i] ^= 1u8 << rng.below(8);
            }
        }
        re.iter += 1;
        match guard(|| reasm.push(&buf), &panics) {
            Some(Ok(Some(_))) => {
                re.ok += 1;
                re.extra += 1;
            }
            Some(Ok(None)) => re.ok += 1,
            Some(Err(_)) => re.err += 1,
            None => {}
        }
    }

    // ---- 目标 4：差分包应用（长度、偏移、标签都可能非法） ----
    let mut dl = Tally::default();
    let dl_before = panics.load(Ordering::Relaxed);
    for _ in 0..iters {
        let mut old = vec![0u8; rng.below(512)];
        rng.fill(&mut old);
        // 一半喂「真的差分包」（再翻转几个字节），否则纯随机永远在魔数那层被拒，
        // 有效载荷与指令序列就永远测不到；长度字段被改坏时正是要测的拒绝路径。
        let delta = if rng.below(2) == 0 {
            let mut new = vec![0u8; rng.below(512)];
            rng.fill(&mut new);
            let mut good = hrafnspan_update::delta::make_delta(&old, &new, 8192);
            if !good.is_empty() {
                for _ in 0..(1 + rng.below(3)) {
                    let i = rng.below(good.len());
                    good[i] ^= 1u8 << rng.below(8);
                }
            }
            good
        } else {
            let mut raw = vec![0u8; rng.below(512)];
            rng.fill(&mut raw);
            raw
        };
        dl.iter += 1;
        match guard(
            || hrafnspan_update::delta::apply_delta(&old, &delta),
            &panics,
        ) {
            Some(Ok(_)) => dl.ok += 1,
            Some(Err(_)) => dl.err += 1,
            None => {}
        }
    }

    // ---- 目标 5：审计行解析（只喂 ASCII，保证走到解析器的语义分支） ----
    let mut au = Tally::default();
    let au_before = panics.load(Ordering::Relaxed);
    // 真实审计行做底（再改几个字符）：纯随机 ASCII 几乎永远过不了 JSON 结构。
    const AUDIT_SAMPLE: &str = "{\"started_unix\":1700000000,\"duration_ms\":12345,\"peer\":\"192.0.2.7:51544\",\"transport\":\"tls\",\"frames\":900,\"bytes\":8123456,\"end\":\"peer_closed\"}";
    for _ in 0..iters {
        let s = if rng.below(2) == 0 {
            let mut bytes = AUDIT_SAMPLE.as_bytes().to_vec();
            for _ in 0..(1 + rng.below(3)) {
                let i = rng.below(bytes.len());
                bytes[i] = rng.text_byte();
            }
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            let len = rng.below(200);
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                s.push(rng.text_byte() as char);
            }
            s
        };
        au.iter += 1;
        match guard(
            || {
                if hrafnspan_common::parse_line(&s).is_some() {
                    1u8
                } else {
                    2u8
                }
            },
            &panics,
        ) {
            Some(1) => au.ok += 1,
            Some(_) => au.err += 1,
            None => {}
        }
    }

    // ---- 目标 6：STUN 绑定请求的应答（对端可直接往 UDP 端口发任意字节） ----
    let mut st = Tally::default();
    let st_before = panics.load(Ordering::Relaxed);
    // 观测地址固定一个合法值：这里要测的是包里那些长度/属性字段，不是地址解析。
    let observed: std::net::SocketAddr = "192.0.2.1:40000".parse().expect("固定地址必然合法");
    for _ in 0..iters {
        let pkt = if rng.below(2) == 0 {
            let mut tx = [0u8; 12];
            rng.fill(&mut tx);
            let mut p = hrafnspan_punch::binding_request(&tx);
            for _ in 0..(1 + rng.below(3)) {
                let i = rng.below(p.len());
                p[i] = rng.next_u64() as u8;
            }
            p
        } else {
            let mut p = vec![0u8; rng.below(128)];
            rng.fill(&mut p);
            p
        };
        st.iter += 1;
        match guard(
            || hrafnspan_punch::respond_binding_request(&pkt, observed),
            &panics,
        ) {
            Some(Some(_)) => st.ok += 1,
            Some(None) => st.err += 1,
            None => {}
        }
    }

    // ---- 目标 7：中继转发的候选地址文本（对端文本驱动，含长度上限） ----
    let mut rl = Tally::default();
    let rl_before = panics.load(Ordering::Relaxed);
    const CANDIDATE_SAMPLE: &str = "PUNCH 192.0.2.7:51544,203.0.113.9:60001";
    for _ in 0..iters {
        let s = if rng.below(2) == 0 {
            let mut bytes = CANDIDATE_SAMPLE.as_bytes().to_vec();
            for _ in 0..(1 + rng.below(3)) {
                let i = rng.below(bytes.len());
                bytes[i] = rng.text_byte();
            }
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            let len = rng.below(120);
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                s.push(rng.text_byte() as char);
            }
            s
        };
        rl.iter += 1;
        // 两个入口都喂：多候选那行是"新语法"，单候选是它的特例，实现共享一条解析路径。
        match guard(
            || {
                let multi = hrafnspan_punch::parse_candidates_line(&s).is_ok();
                let single = hrafnspan_punch::parse_candidate_line(&s).is_ok();
                multi as u8 + single as u8
            },
            &panics,
        ) {
            Some(0) => rl.err += 1,
            Some(n) => {
                rl.ok += 1;
                rl.extra += n as u64;
            }
            None => {}
        }
    }

    panic::set_hook(prev_hook);

    msg.panics = panics.load(Ordering::Relaxed) - msg_before;
    println!(
        "fuzz-target: messages iter={} ok={} err={} panics={}",
        msg.iter, msg.ok, msg.err, msg.panics
    );
    hdr.panics = panics.load(Ordering::Relaxed) - hdr_before;
    println!(
        "fuzz-target: frame_header iter={} ok={} err={} panics={}",
        hdr.iter, hdr.ok, hdr.err, hdr.panics
    );
    re.panics = panics.load(Ordering::Relaxed) - re_before;
    println!(
        "fuzz-target: reassembler iter={} ok={} err={} frames={} panics={}",
        re.iter, re.ok, re.err, re.extra, re.panics
    );
    dl.panics = panics.load(Ordering::Relaxed) - dl_before;
    println!(
        "fuzz-target: delta iter={} ok={} err={} panics={}",
        dl.iter, dl.ok, dl.err, dl.panics
    );
    au.panics = panics.load(Ordering::Relaxed) - au_before;
    println!(
        "fuzz-target: audit_line iter={} some={} none={} panics={}",
        au.iter, au.ok, au.err, au.panics
    );
    st.panics = panics.load(Ordering::Relaxed) - st_before;
    println!(
        "fuzz-target: stun_reply iter={} answered={} rejected={} panics={}",
        st.iter, st.ok, st.err, st.panics
    );
    rl.panics = panics.load(Ordering::Relaxed) - rl_before;
    println!(
        "fuzz-target: relay_lines iter={} accepted={} rejected={} both={} panics={}",
        rl.iter, rl.ok, rl.err, rl.extra, rl.panics
    );

    let total = panics.load(Ordering::Relaxed);
    if total > 0 {
        let detail = first_panic
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "（没有捕获到 panic 信息）".to_string());
        println!("fuzz-panic: {}", detail.replace('\n', " | "));
        bail!("{total} 次输入导致 panic（seed={seed}，可用同一 seed 复现）");
    }
    println!("fuzz-summary: targets=7 panics=0");
    Ok(())
}
#[cfg(test)]
mod fuzz_tests {
    use super::*;

    #[test]
    fn same_seed_repeats_same_sequence() {
        let mut a = Rng::new(42);
        let mut b = Rng::new(42);
        for _ in 0..16 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    #[test]
    fn zero_seed_does_not_stick_at_zero() {
        let mut r = Rng::new(0);
        let first = r.next_u64();
        let second = r.next_u64();
        assert_ne!(first, second, "0 是 xorshift 的不动点，必须被替换掉");
    }

    #[test]
    fn guard_turns_panic_into_counter() {
        let panics = AtomicU64::new(0);
        let ok: Option<u32> = guard(|| 7, &panics);
        assert_eq!(ok, Some(7));
        assert_eq!(panics.load(Ordering::Relaxed), 0);
        let hook = panic::take_hook();
        panic::set_hook(Box::new(|_| {}));
        let caught: Option<u32> = guard(|| panic!("boom"), &panics);
        panic::set_hook(hook);
        assert_eq!(caught, None);
        assert_eq!(panics.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn text_bytes_stay_printable_ascii() {
        let mut r = Rng::new(7);
        for _ in 0..1000 {
            let b = r.text_byte();
            assert!(
                b.is_ascii_graphic() || b == b' ' || b == b'\n',
                "不该吐非 ASCII: {b}"
            );
        }
    }
}
