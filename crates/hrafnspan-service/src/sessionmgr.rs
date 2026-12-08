//! 多会话编排：把「本机现在有哪些活动会话」翻译成「该起哪些 helper、该停哪些」。
//!
//! 决策全是纯逻辑（比对集合、给每个会话分配独立端口），真正拉起进程在 manager.rs——分开是为了让
//! 「谁来谁走」这类最易写错的判断能在没有 SYSTEM、没有真实登录时被单测覆盖。

use crate::session::{SessionError, SessionInfo};

/// 一次同步要做的动作。start 与 stop 不会同时含同一个会话号：那说明输入被自己搞脏了，plan 会归一成「保持不动」。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SupervisorPlan {
    pub start: Vec<u32>,
    pub stop: Vec<u32>,
}

impl SupervisorPlan {
    pub fn is_empty(&self) -> bool {
        self.start.is_empty() && self.stop.is_empty()
    }
}

/// 比对「正在守护的会话」与「应该守护的会话」；输入都会被排序去重，调用方不必关心 WTS 枚举顺序与同一 tick 里的重复。
pub fn plan(running: &[u32], desired: &[u32]) -> SupervisorPlan {
    let mut running = running.to_vec();
    running.sort_unstable();
    running.dedup();
    let mut desired = desired.to_vec();
    desired.sort_unstable();
    desired.dedup();

    let start = desired
        .iter()
        .copied()
        .filter(|id| !running.contains(id))
        .collect();
    let stop = running
        .iter()
        .copied()
        .filter(|id| !desired.contains(id))
        .collect();
    SupervisorPlan { start, stop }
}

/// 从会话状态里挑出该跑 helper 的会话号。
pub fn desired_sessions(sessions: &[SessionInfo]) -> Vec<u32> {
    let mut ids: Vec<u32> = sessions
        .iter()
        .filter(|s| s.wants_helper())
        .map(|s| s.id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// 每个会话一个独立端口：base 的端口加上会话号。同一台机器可能有两个登录会话（本地 + 远程桌面）各跑一个 helper，
/// 共用端口时第二个绑定失败，表现为「一个会话能用、另一个连不上」，日志里只有一个 EADDRINUSE。
pub fn session_listen(base: &str, session: u32) -> Result<String, String> {
    let (host, port) = base
        .rsplit_once(':')
        .ok_or_else(|| format!("监听地址缺少端口: {base}"))?;
    let port: u32 = port
        .parse()
        .map_err(|_| format!("监听地址端口不是数字: {base}"))?;
    let port = port
        .checked_add(session)
        .filter(|p| *p <= u32::from(u16::MAX))
        .ok_or_else(|| format!("会话 {session} 的端口超出 65535（base={base}），请换一个基端口"))?;
    Ok(format!("{host}:{port}"))
}

impl From<SessionError> for SupervisorPlan {
    /// 枚举失败时不做任何动作：宁可少起一个 helper，也不要把「读不到会话」当成「会话都没了」。
    /// 后者会在一次瞬时 API 失败时把所有正在服务的会话停掉——用户看到的是画面突然断。
    fn from(_: SessionError) -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionState;

    fn session(id: u32, state: SessionState) -> SessionInfo {
        SessionInfo {
            id,
            name: format!("s{id}"),
            state,
        }
    }

    #[test]
    fn empty_to_one_starts_a_helper() {
        let p = plan(&[], &[7]);
        assert_eq!(p.start, vec![7]);
        assert!(p.stop.is_empty());
    }

    #[test]
    fn one_to_empty_stops_the_helper() {
        let p = plan(&[7], &[]);
        assert!(p.start.is_empty());
        assert_eq!(p.stop, vec![7]);
    }

    #[test]
    fn unchanged_sessions_produce_no_actions() {
        assert!(plan(&[1, 2], &[2, 1]).is_empty());
    }

    #[test]
    fn switching_sessions_starts_and_stops_in_one_pass() {
        let p = plan(&[1], &[2]);
        assert_eq!(p.start, vec![2]);
        assert_eq!(p.stop, vec![1]);
    }

    #[test]
    fn duplicates_and_order_are_normalized() {
        let p = plan(&[3, 3, 1], &[3, 3]);
        assert!(p.start.is_empty());
        assert_eq!(p.stop, vec![1]);
    }

    #[test]
    fn only_active_sessions_are_desired() {
        let sessions = vec![
            session(1, SessionState::Active),
            session(2, SessionState::Disconnected),
            session(3, SessionState::Listen),
        ];
        assert_eq!(desired_sessions(&sessions), vec![1]);
    }

    #[test]
    fn listen_port_is_offset_by_session() {
        assert_eq!(session_listen("0.0.0.0:9500", 7).unwrap(), "0.0.0.0:9507");
        assert_eq!(
            session_listen("127.0.0.1:9960", 0).unwrap(),
            "127.0.0.1:9960"
        );
    }

    #[test]
    fn listen_rejects_bad_base_and_overflow() {
        assert!(session_listen("0.0.0.0", 1).is_err());
        assert!(session_listen("0.0.0.0:abc", 1).is_err());
        assert!(session_listen("0.0.0.0:65000", 60000).is_err());
    }

    #[test]
    fn enumeration_failure_plans_nothing() {
        let p = SupervisorPlan::from(SessionError::Windows("boom".into()));
        assert!(p.is_empty());
    }
}
