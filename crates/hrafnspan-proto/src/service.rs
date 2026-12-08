//! 服务层（命名管道）控制面消息：只跑在同一台机器的服务进程与本机用户会话 helper 之间，不经过网络，也不受媒体协议的兼容性约束。
//! 线格式与媒体协议一致：4 字节大端长度（只数类型之后的部分）+ 1 字节类型 + postcard 载荷，服务侧可复用同一套读帧代码。

use serde::{Deserialize, Serialize};

use crate::{ProtoError, LEN_PREFIX, MAX_PAYLOAD_LEN};

/// 服务层消息类型号。从 64 起：媒体协议现在是 1..=32，将来继续加也不会撞上。
/// 类型号是持久化契约（服务与 helper 可能不同版本），改动只能新增不能改义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ServiceKind {
    /// helper -> 服务：我起来了，这是我的会话号/进程号/版本。
    Hello = 64,
    /// 服务 -> helper：按这些参数开始接受控制端连接。
    StartSession = 65,
    /// 服务 -> helper：停止当前会话（用户注销、服务要升级）。
    StopSession = 66,
    /// helper -> 服务：每秒心跳，服务据此判断 helper 是否还活着。
    Status = 67,
    /// 服务 -> helper：优雅退出进程。
    Shutdown = 68,
    /// Verified local session-broker metadata and transient grants.
    Broker = 69,
}

impl ServiceKind {
    pub fn to_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        Ok(match v {
            64 => Self::Hello,
            65 => Self::StartSession,
            66 => Self::StopSession,
            67 => Self::Status,
            68 => Self::Shutdown,
            69 => Self::Broker,
            other => return Err(ProtoError::UnknownKind(other)),
        })
    }
}

/// 版本串上限：够放 0.1.0 与 git 短哈希，又不给对端拿超长字符串打日志的余地。
pub const MAX_SERVICE_VERSION: usize = 64;
/// 监听地址上限（host:port 或 [::1]:port）。
pub const MAX_LISTEN_ADDR: usize = 128;
/// 停止原因上限：原因会进日志，允许超长等于允许日志注入。
pub const MAX_STOP_REASON: usize = 256;
/// 同时在线的控制端上限（超出说明有人在做端口扫描或共享了配对码）。
pub const MAX_CLIENTS: u32 = 64;

/// helper 上线时自报身份。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceHello {
    /// 所在的 Windows 会话号；服务据此确认管道没被别的会话复用。
    pub session_id: u32,
    pub pid: u32,
    pub version: String,
}

impl ServiceHello {
    pub fn new(session_id: u32, pid: u32, version: impl Into<String>) -> Self {
        Self {
            session_id,
            pid,
            version: version.into(),
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.version.is_empty() || self.version.len() > MAX_SERVICE_VERSION {
            return Err(ProtoError::InvalidFragment(format!(
                "版本串长度非法: {}",
                self.version.len()
            )));
        }
        Ok(())
    }
}

/// 服务要求 helper 开始接受控制端。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartSession {
    /// helper 监听的地址。由服务决定而不是 helper 自己挑：端口冲突时服务才能统一重排。
    pub listen_addr: String,
}

impl StartSession {
    pub fn new(listen_addr: impl Into<String>) -> Self {
        Self {
            listen_addr: listen_addr.into(),
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.listen_addr.is_empty() || self.listen_addr.len() > MAX_LISTEN_ADDR {
            return Err(ProtoError::InvalidFragment(format!(
                "监听地址长度非法: {}",
                self.listen_addr.len()
            )));
        }
        Ok(())
    }
}

/// 服务要求 helper 停止当前会话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopSession {
    pub reason: String,
}

impl StopSession {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.reason.len() > MAX_STOP_REASON {
            return Err(ProtoError::InvalidFragment(format!(
                "停止原因过长: {}",
                self.reason.len()
            )));
        }
        Ok(())
    }
}

/// helper 心跳。字段都取整，够服务做死活与负载判断，不值得为它加浮点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub clients: u32,
    pub fps: u16,
    pub kbps: u32,
}

impl SessionStatus {
    pub fn new(clients: u32, fps: u16, kbps: u32) -> Self {
        Self { clients, fps, kbps }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.clients > MAX_CLIENTS {
            return Err(ProtoError::InvalidFragment(format!(
                "客户端数非法: {}",
                self.clients
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceBrokerMessage {
    Identity {
        target: crate::WindowsSessionTarget,
        public_key: [u8; 32],
        device_id: [u8; 16],
        certificate: [u8; 32],
    },
    Authorize {
        request: u64,
        target: crate::WindowsSessionTarget,
        client_id: [u8; 16],
        public_key: [u8; 32],
        channel_binding: [u8; 32],
        expires: u64,
    },
    Authorized {
        request: u64,
        accepted: bool,
    },
    Revoke {
        request: u64,
    },
}

impl ServiceBrokerMessage {
    pub fn validate(&self) -> Result<(), ProtoError> {
        let valid = match self {
            Self::Identity {
                target,
                public_key,
                device_id,
                certificate,
            } => {
                target.valid()
                    && *public_key != [0; 32]
                    && *device_id != [0; 16]
                    && *certificate != [0; 32]
            }
            Self::Authorize {
                request,
                target,
                client_id,
                public_key,
                channel_binding,
                expires,
            } => {
                *request != 0
                    && target.valid()
                    && *client_id != [0; 16]
                    && *public_key != [0; 32]
                    && *channel_binding != [0; 32]
                    && *expires != 0
            }
            Self::Authorized { request, .. } | Self::Revoke { request } => *request != 0,
        };
        if valid {
            Ok(())
        } else {
            Err(ProtoError::InvalidFragment("本机会话代理消息无效".into()))
        }
    }
}

/// 服务层消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceMessage {
    Hello(ServiceHello),
    StartSession(StartSession),
    StopSession(StopSession),
    Status(SessionStatus),
    Shutdown,
    Broker(ServiceBrokerMessage),
}

impl ServiceMessage {
    pub fn kind(&self) -> ServiceKind {
        match self {
            Self::Hello(_) => ServiceKind::Hello,
            Self::StartSession(_) => ServiceKind::StartSession,
            Self::StopSession(_) => ServiceKind::StopSession,
            Self::Status(_) => ServiceKind::Status,
            Self::Shutdown => ServiceKind::Shutdown,
            Self::Broker(_) => ServiceKind::Broker,
        }
    }

    /// 序列化成可直接写进管道的完整字节（含长度前缀）。
    pub fn to_bytes(&self) -> Result<Vec<u8>, ProtoError> {
        // 发送端先校验：把明显非法的内容拦在本机，而不是让对端去拒绝。
        match self {
            Self::Hello(m) => m.validate()?,
            Self::StartSession(m) => m.validate()?,
            Self::StopSession(m) => m.validate()?,
            Self::Status(m) => m.validate()?,
            Self::Shutdown => {}
            Self::Broker(m) => m.validate()?,
        }
        let payload: Vec<u8> = match self {
            Self::Hello(m) => postcard::to_allocvec(m),
            Self::StartSession(m) => postcard::to_allocvec(m),
            Self::StopSession(m) => postcard::to_allocvec(m),
            Self::Status(m) => postcard::to_allocvec(m),
            Self::Shutdown => Ok(Vec::new()),
            Self::Broker(m) => postcard::to_allocvec(m),
        }
        .map_err(|e| ProtoError::Encode(e.to_string()))?;

        if payload.len() as u32 > MAX_PAYLOAD_LEN {
            return Err(ProtoError::InvalidLength(payload.len() as u32));
        }
        let mut out = Vec::with_capacity(LEN_PREFIX + 1 + payload.len());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.push(self.kind().to_u8());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// 由已读出的类型与载荷构造消息。载荷边界由读帧方保证。
    pub fn from_payload(kind: ServiceKind, payload: &[u8]) -> Result<Self, ProtoError> {
        let dec = |e: postcard::Error| ProtoError::Decode(e.to_string());
        Ok(match kind {
            ServiceKind::Hello => {
                let m: ServiceHello = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::Hello(m)
            }
            ServiceKind::StartSession => {
                let m: StartSession = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::StartSession(m)
            }
            ServiceKind::StopSession => {
                let m: StopSession = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::StopSession(m)
            }
            ServiceKind::Status => {
                let m: SessionStatus = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::Status(m)
            }
            ServiceKind::Shutdown => Self::Shutdown,
            ServiceKind::Broker => {
                let message: ServiceBrokerMessage = postcard::from_bytes(payload).map_err(dec)?;
                message.validate()?;
                Self::Broker(message)
            }
        })
    }
}

/// 每个会话一条管道。带会话号是刻意的：不同用户的 helper 之间不能互相看见，
/// 名字里带号也方便运维直接看出是哪条会话的连接。
pub fn pipe_name(session_id: u32) -> String {
    format!(r"\\.\pipe\hrafnspan.ctl.{}", session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_numbers_are_locked() {
        // 服务与 helper 可能不同版本，类型号一旦定下就不能改义。
        assert_eq!(ServiceKind::Hello.to_u8(), 64);
        assert_eq!(ServiceKind::StartSession.to_u8(), 65);
        assert_eq!(ServiceKind::StopSession.to_u8(), 66);
        assert_eq!(ServiceKind::Status.to_u8(), 67);
        assert_eq!(ServiceKind::Shutdown.to_u8(), 68);
        assert_eq!(ServiceKind::Broker.to_u8(), 69);
        for v in 64u8..=69 {
            assert_eq!(ServiceKind::from_u8(v).unwrap().to_u8(), v);
        }
        assert!(ServiceKind::from_u8(63).is_err());
        assert!(ServiceKind::from_u8(70).is_err());
        assert!(ServiceKind::from_u8(1).is_err());
    }

    #[test]
    fn broker_grants_roundtrip_and_require_a_local_tls_binding() {
        let target = crate::WindowsSessionTarget {
            id: 2,
            owner: "S-1-5-21-100".into(),
            logon_time: 134409988123456789,
        };
        let cases = [
            ServiceBrokerMessage::Identity {
                target: target.clone(),
                public_key: [1; 32],
                device_id: [2; 16],
                certificate: [3; 32],
            },
            ServiceBrokerMessage::Authorize {
                request: 4,
                target: target.clone(),
                client_id: [5; 16],
                public_key: [6; 32],
                channel_binding: [7; 32],
                expires: 1800000000,
            },
            ServiceBrokerMessage::Authorized {
                request: 4,
                accepted: true,
            },
            ServiceBrokerMessage::Revoke { request: 4 },
        ];
        for message in cases {
            let message = ServiceMessage::Broker(message);
            let bytes = message.to_bytes().unwrap();
            assert_eq!(
                ServiceMessage::from_payload(ServiceKind::from_u8(bytes[4]).unwrap(), &bytes[5..])
                    .unwrap(),
                message
            );
        }
        let invalid = ServiceMessage::Broker(ServiceBrokerMessage::Authorize {
            request: 4,
            target,
            client_id: [5; 16],
            public_key: [6; 32],
            channel_binding: [0; 32],
            expires: 1800000000,
        });
        assert!(invalid.to_bytes().is_err());
    }

    #[test]
    fn hello_roundtrip_keeps_length_prefix() {
        let m = ServiceMessage::Hello(ServiceHello::new(2, 4321, "0.1.0"));
        let bytes = m.to_bytes().unwrap();
        // 4 字节长度只数类型之后的部分。
        let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        assert_eq!(len, bytes.len() - LEN_PREFIX - 1);
        assert_eq!(bytes[4], 64);
        let kind = ServiceKind::from_u8(bytes[4]).unwrap();
        let back = ServiceMessage::from_payload(kind, &bytes[5..]).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn start_stop_and_status_roundtrip() {
        let cases = vec![
            ServiceMessage::StartSession(StartSession::new("0.0.0.0:9500")),
            ServiceMessage::StopSession(StopSession::new("用户注销")),
            ServiceMessage::Status(SessionStatus::new(1, 60, 8000)),
            ServiceMessage::Shutdown,
        ];
        for m in cases {
            let bytes = m.to_bytes().unwrap();
            let kind = ServiceKind::from_u8(bytes[4]).unwrap();
            let back = ServiceMessage::from_payload(kind, &bytes[5..]).unwrap();
            assert_eq!(back, m);
        }
        // Shutdown 不带载荷，总长正好是 4 + 1。
        assert_eq!(
            ServiceMessage::Shutdown.to_bytes().unwrap().len(),
            LEN_PREFIX + 1
        );
    }

    #[test]
    fn validate_rejects_oversized_fields() {
        let long_version = "v".repeat(MAX_SERVICE_VERSION + 1);
        assert!(ServiceMessage::Hello(ServiceHello::new(1, 1, long_version))
            .to_bytes()
            .is_err());
        let long_addr = "a".repeat(MAX_LISTEN_ADDR + 1);
        assert!(ServiceMessage::StartSession(StartSession::new(long_addr))
            .to_bytes()
            .is_err());
        let long_reason = "r".repeat(MAX_STOP_REASON + 1);
        assert!(ServiceMessage::StopSession(StopSession::new(long_reason))
            .to_bytes()
            .is_err());
        assert!(
            ServiceMessage::Status(SessionStatus::new(MAX_CLIENTS + 1, 60, 1000))
                .to_bytes()
                .is_err()
        );
        // 空版本串同样非法：日志里会出现无法识别的进程。
        assert!(ServiceMessage::Hello(ServiceHello::new(1, 1, ""))
            .to_bytes()
            .is_err());
    }

    #[test]
    fn pipe_name_is_per_session() {
        assert_eq!(pipe_name(1), r"\\.\pipe\hrafnspan.ctl.1");
        assert_ne!(pipe_name(1), pipe_name(2));
    }
}
