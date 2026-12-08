//! 一条 helper 连接的会话循环。
//!
//! --serve（手工等 helper 连上来）与 SCM 守护（自己拉起 helper）共用它：把「Hello 校验 → 下发监听地址 →
//! 心跳观察 → 停止」只写一份，避免两条路径的停止行为不一致——那种 bug 只在服务模式下出现，最难复现。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hrafnspan_proto::{ServiceBrokerMessage, ServiceMessage, StartSession, StopSession};
use std::collections::HashMap;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tracing::{info, warn};

use crate::pipe::{PipeError, ServiceConn};

/// 心跳检查的粒度：既要及时响应停止，又不能把空闲的管道读成忙等。
const STOP_POLL: Duration = Duration::from_millis(200);

pub struct SessionOptions<'a> {
    pub registry: Option<Arc<crate::session_registry::SessionRegistry>>,
    pub expected_pid: Option<u32>,
    /// 下发给 helper 的监听地址。
    pub listen: &'a str,
    /// 期望的会话号；None 表示不校验（自测）。
    pub expected_session: Option<u32>,
    /// 到点主动下发 StopSession（验证停止链路用）。
    pub deadline: Option<Instant>,
    /// 外部停止标志（SCM 收到 STOP/SHUTDOWN 时置位）。
    pub stopping: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOutcome {
    /// 服务侧要求停止（截止时间或停止标志）。
    StopRequested,
    /// helper 自己断开（崩溃或退出）。
    HelperGone,
}

/// 处理一条已连上的 helper 连接，直到会话结束。
pub async fn handle_helper<S>(
    mut conn: ServiceConn<S>,
    opts: SessionOptions<'_>,
) -> Result<SessionOutcome, PipeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let hello = conn.recv().await?;
    let ServiceMessage::Hello(h) = hello else {
        return Err(PipeError::Unexpected(format!(
            "helper 的第一条消息不是 Hello：{hello:?}"
        )));
    };
    info!(
        event = "service_hello",
        session = h.session_id,
        pid = h.pid,
        version = h.version,
        "helper 已上线"
    );
    if let Some(expected) = opts.expected_session {
        if h.session_id != expected {
            // 管道名里带会话号，出现这种情况说明 helper 连错了管道或版本对不上，直接拒绝。
            return Err(PipeError::Unexpected(format!(
                "helper 上报会话 {} 与管道所属会话 {} 不一致",
                h.session_id, expected
            )));
        }
    }
    if opts.expected_pid.is_some_and(|pid| pid != h.pid) {
        return Err(PipeError::Unexpected(
            "helper 上报进程与内核管道进程不一致".into(),
        ));
    }
    if opts.registry.is_some() && (opts.expected_session.is_none() || opts.expected_pid.is_none()) {
        return Err(PipeError::Unexpected("会话代理缺少已校验的进程归属".into()));
    }

    conn.send(&ServiceMessage::StartSession(StartSession::new(
        opts.listen.to_string(),
    )))
    .await?;
    info!(
        event = "service_start_session",
        listen = opts.listen,
        "已下发监听地址"
    );

    if let Some(deadline) = opts.deadline {
        tokio::select! {
            outcome = pump(&mut conn, &opts) => outcome,
            _ = tokio::time::sleep_until(deadline) => {
                request_stop(&mut conn, "服务端测试停止").await?;
                Ok(SessionOutcome::StopRequested)
            }
        }
    } else {
        pump(&mut conn, &opts).await
    }
}

async fn pump<S>(
    conn: &mut ServiceConn<S>,
    opts: &SessionOptions<'_>,
) -> Result<SessionOutcome, PipeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (commands, mut receiver) = mpsc::channel(16);
    let mut registration = None;
    let mut pending: HashMap<u64, oneshot::Sender<bool>> = HashMap::new();
    loop {
        let tick = tokio::time::sleep(STOP_POLL);
        tokio::select! {
            received = conn.recv() => {
                match received {
                    Ok(ServiceMessage::Status(s)) => {
                        info!(event = "service_status", clients = s.clients, fps = s.fps, kbps = s.kbps, "helper 心跳");
                    }
                    Ok(ServiceMessage::Shutdown) => {
                        info!(event = "service_shutdown", "helper 主动退出");
                        return Ok(SessionOutcome::HelperGone);
                    }
                    Ok(ServiceMessage::Broker(message)) => {
                        match message {
                            identity @ ServiceBrokerMessage::Identity {..} => {
                                let registry=opts.registry.as_ref().ok_or_else(||PipeError::Unexpected("未启用会话代理".into()))?;
                                if registration.is_some() {return Err(PipeError::Unexpected("辅助进程重复登记身份".into()));}
                                registration=Some(registry.register(opts.expected_session.unwrap(),identity,opts.listen,commands.clone())
                                    .map_err(|e|PipeError::Unexpected(e.to_string()))?);
                            }
                            ServiceBrokerMessage::Authorized {request,accepted} => {
                                if let Some(reply)=pending.remove(&request) {let _=reply.send(accepted);}
                            }
                            _ => return Err(PipeError::Unexpected("辅助进程发送了服务侧专用授权指令".into())),
                        }
                    }
                    Ok(other) => {
                        warn!(event = "service_unexpected", msg = ?other, "helper 发来意料之外的消息");
                    }
                    Err(e) => {
                        info!(event = "service_eof", error = %e, "管道断开");
                        return Ok(SessionOutcome::HelperGone);
                    }
                }
            }
            command = receiver.recv(), if registration.is_some() => {
                match command {
                    Some(crate::session_registry::HelperCommand::Authorize {message,result}) => {
                        let ServiceBrokerMessage::Authorize {request,..}=&message else {unreachable!()};
                        pending.retain(|_,reply|!reply.is_closed());
                        if pending.len() >= 8 {let _=result.send(false);continue;}
                        pending.insert(*request,result);
                        conn.send(&ServiceMessage::Broker(message)).await?;
                    }
                    Some(crate::session_registry::HelperCommand::Revoke {request}) => {
                        pending.remove(&request);
                        conn.send(&ServiceMessage::Broker(ServiceBrokerMessage::Revoke {request})).await?;
                    }
                    None => return Ok(SessionOutcome::HelperGone),
                }
            }
            _ = tick => {
                if let Some(flag) = &opts.stopping {
                    if flag.load(Ordering::SeqCst) {
                        request_stop(conn, "服务要求停止").await?;
                        return Ok(SessionOutcome::StopRequested);
                    }
                }
            }
        }
    }
}

/// 下发 StopSession 并给 helper 一点时间收尾：它要先把当前的 Bye 投给控制端。
async fn request_stop<S>(conn: &mut ServiceConn<S>, reason: &str) -> Result<(), PipeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    info!(event = "service_stop_session", reason, "下发 StopSession");
    conn.send(&ServiceMessage::StopSession(StopSession::new(reason)))
        .await?;
    let _ = tokio::time::timeout(Duration::from_secs(5), conn.recv()).await;
    Ok(())
}
