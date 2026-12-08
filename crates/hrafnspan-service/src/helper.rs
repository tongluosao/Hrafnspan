//! helper 侧控制面：连上服务、上报身份、接收 StartSession 与停止指令。
//!
//! 跑在用户会话里（普通权限），只做三件事：报身份、按服务给的地址监听、收到停止指令时体面退出。
//! 媒体面不经过管道，所以管道断了画面不会立刻消失；只有明确收到停止指令（或服务进程消失）才结束会话。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use hrafnspan_proto::{
    Message, ServiceBrokerMessage, ServiceHello, ServiceMessage, SessionStatus, StartSession,
    WindowsSessionTarget,
};
use tokio::net::windows::named_pipe::NamedPipeClient;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::pipe::{connect_to_service, ServiceConn};
use crate::session::current_session_id;

/// 连管道的总超时：服务可能比 helper 晚起（被打断的升级、机器刚开机）。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 重试间隔。管道客户端连不上时是同步报错，只能靠重试等对端把实例建出来。
const CONNECT_RETRY: Duration = Duration::from_millis(50);
/// 心跳间隔。比服务端的 30 秒超时短得多，丢了两次也还能救回来。
pub const STATUS_INTERVAL: Duration = Duration::from_secs(5);

/// helper 上报给服务的实时数据。媒体面更新，控制面每 5 秒取走一次。
#[derive(Debug, Default)]
pub struct HelperSample {
    pub clients: AtomicU32,
    pub fps: AtomicU32,
    pub kbps: AtomicU32,
}

/// 一条已建立的 helper 控制连接。
pub struct HelperLink {
    conn: Option<ServiceConn<NamedPipeClient>>,
    listen_addr: String,
    session_id: u32,
    stop: Arc<AtomicBool>,
    stop_signal: Arc<Notify>,
    sample: Arc<HelperSample>,
    control: Arc<Mutex<Option<tokio::sync::mpsc::Sender<Message>>>>,
    broker: Arc<Mutex<Option<BrokerState>>>,
    outgoing: tokio::sync::mpsc::Sender<ServiceMessage>,
    outgoing_rx: Option<tokio::sync::mpsc::Receiver<ServiceMessage>>,
}

struct BrokerState {
    auth: Arc<hrafnspan_auth_server::AuthContext>,
    target: WindowsSessionTarget,
}

fn local_target(session: u32) -> Result<WindowsSessionTarget> {
    let current = crate::session::list_session_details()?
        .into_iter()
        .find(|entry| entry.session.id == session)
        .context("当前登录会话已退出")?;
    let target = WindowsSessionTarget {
        id: session,
        owner: current.owner.context("无法确认当前会话所有者")?,
        logon_time: current.logon_time.context("无法确认当前登录时间")?,
    };
    anyhow::ensure!(target.valid(), "当前会话身份无效");
    Ok(target)
}

fn apply_broker_command(
    state: &Option<BrokerState>,
    message: ServiceBrokerMessage,
) -> Option<ServiceMessage> {
    match message {
        ServiceBrokerMessage::Authorize {
            request,
            target,
            client_id,
            public_key,
            channel_binding,
            expires,
        } => {
            let accepted = state.as_ref().is_some_and(|state| {
                if target != state.target || local_target(target.id).ok().as_ref() != Some(&target)
                {
                    return false;
                }
                let Some(now) = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                else {
                    return false;
                };
                let Some(seconds) = expires
                    .checked_sub(now.as_secs())
                    .filter(|seconds| *seconds > 0 && *seconds <= 60)
                else {
                    return false;
                };
                state
                    .auth
                    .vouch_session_peer(
                        request,
                        client_id,
                        public_key,
                        channel_binding,
                        Duration::from_secs(seconds),
                    )
                    .is_ok()
            });
            Some(ServiceMessage::Broker(ServiceBrokerMessage::Authorized {
                request,
                accepted,
            }))
        }
        ServiceBrokerMessage::Revoke { request } => {
            if let Some(state) = state {
                state.auth.revoke_session_grant(request);
            }
            None
        }
        _ => None,
    }
}

impl HelperLink {
    /// 连上管道、上报 Hello、等服务下发 StartSession。
    /// 版本串由调用方给（agent 的版本，而不是 service crate 的）：服务端据此判断媒体面协议版本是否对得上。
    pub async fn connect(pipe: &str, version: &str) -> Result<Self> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut conn = loop {
            match connect_to_service(pipe) {
                Ok(c) => break c,
                Err(e) => {
                    if Instant::now() >= deadline {
                        return Err(e).with_context(|| {
                            format!("连不上服务管道 {pipe}（服务没起或会话号不对）")
                        });
                    }
                    tokio::time::sleep(CONNECT_RETRY).await;
                }
            }
        };

        let session_id = current_session_id().unwrap_or(0);
        conn.send(&ServiceMessage::Hello(ServiceHello::new(
            session_id,
            std::process::id(),
            version,
        )))
        .await
        .context("上报 ServiceHello 失败")?;

        // 服务可能先发别的消息（未来加能力协商），这里只认 StartSession，其余记日志跳过。
        let listen_addr = loop {
            match conn.recv().await.context("等待 StartSession 失败")? {
                ServiceMessage::StartSession(StartSession { listen_addr }) => break listen_addr,
                other => debug!(msg = ?other, "helper 收到非 StartSession 消息，忽略"),
            }
        };
        if listen_addr.is_empty() {
            bail!("服务下发了空监听地址");
        }

        let (outgoing, outgoing_rx) = tokio::sync::mpsc::channel(8);
        Ok(Self {
            conn: Some(conn),
            listen_addr,
            session_id,
            stop: Arc::new(AtomicBool::new(false)),
            stop_signal: Arc::new(Notify::new()),
            sample: Arc::new(HelperSample::default()),
            control: Arc::new(Mutex::new(None)),
            broker: Arc::new(Mutex::new(None)),
            outgoing,
            outgoing_rx: Some(outgoing_rx),
        })
    }

    pub fn listen_addr(&self) -> &str {
        &self.listen_addr
    }

    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    pub fn sample(&self) -> Arc<HelperSample> {
        self.sample.clone()
    }

    /// Register only after the authenticated TLS listener is actually bound.
    pub async fn enable_session_broker(
        &self,
        auth: Arc<hrafnspan_auth_server::AuthContext>,
        certificate: [u8; 32],
    ) -> Result<()> {
        anyhow::ensure!(
            auth.enabled() && !auth.pair_each_time(),
            "会话代理要求设备鉴权，且不能启用每次配对"
        );
        let target = local_target(self.session_id)?;
        let identity = ServiceBrokerMessage::Identity {
            target: target.clone(),
            public_key: auth.public_key(),
            device_id: auth.device_id(),
            certificate,
        };
        identity.validate()?;
        *self.broker.lock().unwrap_or_else(|e| e.into_inner()) = Some(BrokerState { auth, target });
        self.outgoing
            .send(ServiceMessage::Broker(identity))
            .await
            .context("服务控制面已停止")?;
        Ok(())
    }

    /// 等待停止信号的句柄。给它一个 Arc 是为了在 select 里和 accept 并排等。
    pub fn stop_signal(&self) -> Arc<Notify> {
        self.stop_signal.clone()
    }

    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// 登记当前会话的控制通道。停止指令要靠它把 Bye 送进正在跑的会话，
    /// 否则 helper 只能等这一轮会话自己结束才退出（用户可能永远不主动断开）。
    pub fn attach_control(&self, tx: tokio::sync::mpsc::Sender<Message>) {
        if let Ok(mut slot) = self.control.lock() {
            *slot = Some(tx);
        }
    }

    pub fn detach_control(&self) {
        if let Ok(mut slot) = self.control.lock() {
            *slot = None;
        }
    }

    /// 起后台任务：定期上报心跳，并在收到停止指令时唤醒主循环。
    pub fn spawn_control_loop(&mut self) {
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        let stop = self.stop.clone();
        let signal = self.stop_signal.clone();
        let sample = self.sample.clone();
        let control = self.control.clone();
        let broker = self.broker.clone();
        let Some(mut outgoing) = self.outgoing_rx.take() else {
            return;
        };

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(STATUS_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    message=outgoing.recv() => {
                        let Some(message)=message else {break;};
                        if conn.send(&message).await.is_err() {request_stop(&stop,&signal,&control);break;}
                    }
                    _ = ticker.tick() => {
                        let status = ServiceMessage::Status(SessionStatus::new(
                            sample.clients.load(Ordering::Relaxed),
                            sample.fps.load(Ordering::Relaxed).min(u16::MAX as u32) as u16,
                            sample.kbps.load(Ordering::Relaxed),
                        ));
                        if let Err(e) = conn.send(&status).await {
                            warn!(error = %e, "上报心跳失败，helper 退出");
                            stop.store(true, Ordering::Relaxed);
                            signal.notify_waiters();
                            break;
                        }
                    }
                    incoming = conn.recv() => {
                        match incoming {
                            Ok(ServiceMessage::StopSession(s)) => {
                                info!(reason = %s.reason, "服务要求停止会话");
                                request_stop(&stop, &signal, &control);
                                break;
                            }
                            Ok(ServiceMessage::Shutdown) => {
                                info!("服务要求 helper 退出");
                                request_stop(&stop, &signal, &control);
                                break;
                            }
                            Ok(ServiceMessage::Broker(message)) => {
                                let reply=apply_broker_command(&broker.lock().unwrap_or_else(|e|e.into_inner()),message);
                                if let Some(reply)=reply {
                                    if conn.send(&reply).await.is_err() {request_stop(&stop,&signal,&control);break;}
                                }
                            }
                            Ok(other) => debug!(msg = ?other, "helper 收到未处理的服务消息"),
                            Err(e) => {
                                // 管道断了通常意味着服务进程没了：继续跑下去就成了没人管的孤儿。
                                warn!(error = %e, "服务管道断开，helper 退出");
                                request_stop(&stop, &signal, &control);
                                break;
                            }
                        }
                    }
                }
            }
        });
    }
}

/// 置停止标志、叫醒主循环、顺手把正在跑的会话断开。
fn request_stop(
    stop: &Arc<AtomicBool>,
    signal: &Arc<Notify>,
    control: &Arc<Mutex<Option<tokio::sync::mpsc::Sender<Message>>>>,
) {
    stop.store(true, Ordering::Relaxed);
    // 先把 sender 克隆出来再发送：std 的 Mutex 不能跨 await 持有。
    let sender = control.lock().ok().and_then(|slot| slot.clone());
    if let Some(tx) = sender {
        // Bye 是会话循环里已有的退出路径；队列满说明发送端正忙，那就让会话自己结束。
        if tx.try_send(Message::Bye).is_ok() {
            debug!("已向当前会话投递 Bye，等待其收尾");
        }
    }
    signal.notify_waiters();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_flag_is_shared_with_main_loop() {
        let stop = Arc::new(AtomicBool::new(false));
        let signal = Arc::new(Notify::new());
        let control: Arc<Mutex<Option<tokio::sync::mpsc::Sender<Message>>>> =
            Arc::new(Mutex::new(None));
        request_stop(&stop, &signal, &control);
        assert!(stop.load(Ordering::Relaxed), "停止标志必须对主循环可见");
    }

    #[test]
    fn request_stop_delivers_bye_to_active_session() {
        let stop = Arc::new(AtomicBool::new(false));
        let signal = Arc::new(Notify::new());
        let control: Arc<Mutex<Option<tokio::sync::mpsc::Sender<Message>>>> =
            Arc::new(Mutex::new(None));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        *control.lock().unwrap() = Some(tx);
        request_stop(&stop, &signal, &control);
        assert_eq!(rx.try_recv().ok(), Some(Message::Bye));
    }
}
