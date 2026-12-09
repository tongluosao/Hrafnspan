//! 命名管道上的服务控制面。
//!
//! 服务（Session 0）与 helper（用户会话）只走这条本机管道：开 socket 会引入防火墙与端口占用，管道天然本机、可 ACL 限制。
//! 帧格式与媒体协议一致（4 字节大端长度 + 1 字节类型 + postcard 载荷），两边读帧逻辑只有一份。

use std::io;

use hrafnspan_proto::{ProtoError, ServiceKind, ServiceMessage, LEN_PREFIX};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, thiserror::Error)]
pub enum PipeError {
    #[error("管道 IO 失败: {0}")]
    Io(#[from] io::Error),
    #[error("服务协议错误: {0}")]
    Proto(#[from] ProtoError),
    #[error("载荷长度超出上限: {0}")]
    BadLength(u32),
    #[error("服务控制面消息不合预期: {0}")]
    Unexpected(String),
}

/// 一条服务控制连接。泛型是为了让同一套收发逻辑既能套服务端也能套客户端，
/// 测试里还能套内存管道。
pub struct ServiceConn<S> {
    io: S,
    received: Vec<u8>,
}

/// Service messages contain metadata, never media or arbitrary file contents.
pub const MAX_SERVICE_PAYLOAD_LEN: u32 = 64 * 1024;

impl<S: AsyncRead + AsyncWrite + Unpin> ServiceConn<S> {
    pub fn new(io: S) -> Self {
        Self {
            io,
            received: Vec::new(),
        }
    }

    pub async fn send(&mut self, m: &ServiceMessage) -> Result<(), PipeError> {
        let bytes = m.to_bytes()?;
        if bytes.len() > MAX_SERVICE_PAYLOAD_LEN as usize + LEN_PREFIX + 1 {
            return Err(PipeError::BadLength((bytes.len() - LEN_PREFIX - 1) as u32));
        }
        self.io.write_all(&bytes).await?;
        // 管道是流式语义：不 flush 的话对端可能一直等不到这几个字节。
        self.io.flush().await?;
        Ok(())
    }

    /// 读一条消息。长度前缀先做上限检查再分配内存——对端是 SYSTEM 也不代表可以无界分配。
    pub async fn recv(&mut self) -> Result<ServiceMessage, PipeError> {
        self.receive_until(LEN_PREFIX).await?;
        let len = u32::from_be_bytes(self.received[..LEN_PREFIX].try_into().unwrap());
        if len > MAX_SERVICE_PAYLOAD_LEN {
            return Err(PipeError::BadLength(len));
        }
        self.receive_until(LEN_PREFIX + 1).await?;
        let kind = ServiceKind::from_u8(self.received[LEN_PREFIX])?;
        let end = LEN_PREFIX + 1 + len as usize;
        self.receive_until(end).await?;
        let message = ServiceMessage::from_payload(kind, &self.received[LEN_PREFIX + 1..end])?;
        self.received.clear();
        Ok(message)
    }

    async fn receive_until(&mut self, required: usize) -> Result<(), PipeError> {
        while self.received.len() < required {
            let mut chunk = [0u8; 4096];
            let limit = (required - self.received.len()).min(chunk.len());
            // read() is cancellation-safe; every completed read is committed
            // to connection-owned storage before the next await/select tick.
            let count = self.io.read(&mut chunk[..limit]).await?;
            if count == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            self.received.extend_from_slice(&chunk[..count]);
        }
        Ok(())
    }

    pub fn into_inner(self) -> S {
        self.io
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use std::time::Duration;
    #[tokio::test]
    async fn interrupted_prefix_and_payload_resume_without_losing_framing() {
        let (mut writer, reader) = tokio::io::duplex(512);
        let mut conn = ServiceConn::new(reader);
        let message =
            ServiceMessage::Hello(hrafnspan_proto::ServiceHello::new(7, 42, "v".repeat(64)));
        let bytes = message.to_bytes().unwrap();
        writer.write_all(&bytes[..2]).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(10), conn.recv())
            .await
            .is_err());
        writer.write_all(&bytes[2..9]).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(10), conn.recv())
            .await
            .is_err());
        writer.write_all(&bytes[9..]).await.unwrap();
        writer
            .write_all(&ServiceMessage::Shutdown.to_bytes().unwrap())
            .await
            .unwrap();
        assert_eq!(conn.recv().await.unwrap(), message);
        assert_eq!(conn.recv().await.unwrap(), ServiceMessage::Shutdown);
    }
    #[tokio::test]
    async fn service_payload_limit_rejects_a_prefix_without_waiting_for_its_body() {
        let (mut writer, reader) = tokio::io::duplex(16);
        let mut conn = ServiceConn::new(reader);
        writer
            .write_all(&(MAX_SERVICE_PAYLOAD_LEN + 1).to_be_bytes())
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_millis(100), conn.recv())
            .await
            .unwrap();
        assert!(matches!(result,Err(PipeError::BadLength(n)) if n==MAX_SERVICE_PAYLOAD_LEN+1));
    }
}

#[cfg(windows)]
pub use windows_pipe::{accept_helper, connect_to_service, create_helper_pipe, HelperPipe};

#[cfg(windows)]
mod windows_pipe {
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

    use super::{PipeError, ServiceConn};

    /// 管道 DACL 的久期与安全描述符一致：SD 要活到 create 返回之后。
    struct PipeSecurity {
        attrs: SECURITY_ATTRIBUTES,
        sd: PSECURITY_DESCRIPTOR,
    }

    impl PipeSecurity {
        fn new(sddl: &[u16]) -> Result<Self, PipeError> {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            // SAFETY: sddl 以 NUL 结尾；sd 是有效出参，成功后由 Drop 里的 LocalFree 释放。
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
            }
            .map_err(|e| {
                PipeError::Io(std::io::Error::other(format!("构造管道 DACL 失败: {e}")))
            })?;
            let attrs = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: windows::Win32::Foundation::FALSE,
            };
            Ok(Self { attrs, sd })
        }

        fn as_mut_ptr(&mut self) -> *mut core::ffi::c_void {
            (&mut self.attrs as *mut SECURITY_ATTRIBUTES).cast()
        }
    }

    impl Drop for PipeSecurity {
        fn drop(&mut self) {
            if !self.sd.0.is_null() {
                // SAFETY: sd 由 ConvertStringSecurityDescriptorToSecurityDescriptorW 分配。
                let _ = unsafe { LocalFree(Some(HLOCAL(self.sd.0))) };
            }
        }
    }

    /// 生成管道安全描述符：SYSTEM 与管理员全权，再单独放行该会话的登录用户（否则 helper connect 得到 ERROR_ACCESS_DENIED）。
    /// 取不到 WTS 用户令牌时只放行本进程用户，不扩大到所有已登录用户；两种 SID 都不可读时拒绝建管道。
    fn pipe_security(session: u32) -> Result<PipeSecurity, PipeError> {
        let mut sddl = String::from("D:(A;;GA;;;SY)(A;;GA;;;BA)");
        match crate::session::session_user_sid(session) {
            Some(sid) => sddl.push_str(&format!("(A;;GRGW;;;{sid})")),
            None => {
                let sid = crate::session::current_user_sid().ok_or_else(|| {
                    PipeError::Unexpected("无法确认管道所属用户，拒绝创建控制管道".into())
                })?;
                tracing::warn!(
                    event = "pipe_dacl_fallback",
                    session,
                    "取不到会话用户 SID，管道仅放行本进程所属用户"
                );
                sddl.push_str(&format!("(A;;GRGW;;;{sid})"));
            }
        }
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        PipeSecurity::new(&wide)
    }

    /// 建一条管道实例并等 helper 连上来。first_pipe_instance(true)：同名管道已存在说明另一个服务实例在跑，直接失败更好排查。
    /// 必须先建实例再拉起 helper：反过来有 250 ms 竞态窗口，helper 先连一次发现没管道就退出，双方互等；
    /// 同一轮的重试也不会再踩 FILE_FLAG_FIRST_PIPE_INSTANCE（名字已存在时该标志直接返回 ERROR_ACCESS_DENIED）。
    pub fn create_helper_pipe(pipe: &str, session: u32) -> Result<HelperPipe, PipeError> {
        let mut security = pipe_security(session)?;
        let mut options = ServerOptions::new();
        options.first_pipe_instance(true);
        options.reject_remote_clients(true);
        // SAFETY: security 在 create 调用期间一直存活，其描述符指针有效；
        // 句柄本身不可继承（bInheritHandle = FALSE）。
        let server =
            unsafe { options.create_with_security_attributes_raw(pipe, security.as_mut_ptr()) }
                .map_err(|e| {
                    PipeError::Io(std::io::Error::new(
                        e.kind(),
                        format!("建管道 {pipe} 失败: {e}"),
                    ))
                })?;
        Ok(HelperPipe { server })
    }

    /// 已经建好的管道实例，等 helper 连上来。
    pub struct HelperPipe {
        server: NamedPipeServer,
    }

    impl HelperPipe {
        pub async fn connect(self) -> Result<ServiceConn<NamedPipeServer>, PipeError> {
            self.connect_inner(None, None).await
        }

        /// Verify the kernel's client identity before accepting any self-reported
        /// ServiceHello fields or disclosing session configuration.
        pub async fn connect_verified(
            self,
            pid: u32,
            session: Option<u32>,
        ) -> Result<ServiceConn<NamedPipeServer>, PipeError> {
            self.connect_inner(Some(pid), session).await
        }

        async fn connect_inner(
            self,
            pid: Option<u32>,
            session: Option<u32>,
        ) -> Result<ServiceConn<NamedPipeServer>, PipeError> {
            self.server.connect().await.map_err(|e| {
                PipeError::Io(std::io::Error::new(
                    e.kind(),
                    format!("等 helper 连上来失败: {e}"),
                ))
            })?;
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::System::Pipes::{
                GetNamedPipeClientProcessId, GetNamedPipeClientSessionId,
            };
            let handle = HANDLE(self.server.as_raw_handle());
            if let Some(expected) = pid {
                let mut actual = 0;
                // SAFETY: server owns a connected pipe; actual is a valid output.
                unsafe { GetNamedPipeClientProcessId(handle, &mut actual) }
                    .map_err(|e| PipeError::Unexpected(format!("读取 helper 进程身份失败: {e}")))?;
                if actual != expected {
                    return Err(PipeError::Unexpected(
                        "管道连接者不是服务启动的 helper".into(),
                    ));
                }
            }
            if let Some(expected) = session {
                let mut actual = 0;
                // SAFETY: same live connected handle and valid output slot.
                unsafe { GetNamedPipeClientSessionId(handle, &mut actual) }
                    .map_err(|e| PipeError::Unexpected(format!("读取 helper 会话身份失败: {e}")))?;
                if actual != expected {
                    return Err(PipeError::Unexpected(
                        "管道连接者不属于目标 Windows 会话".into(),
                    ));
                }
            }
            Ok(ServiceConn::new(self.server))
        }
    }

    /// 建实例并等连上来（一步到位）。
    pub async fn accept_helper(
        pipe: &str,
        session: u32,
    ) -> Result<ServiceConn<NamedPipeServer>, PipeError> {
        create_helper_pipe(pipe, session)?.connect().await
    }

    /// 连到服务已经建好的管道。
    pub fn connect_to_service(pipe: &str) -> Result<ServiceConn<NamedPipeClient>, PipeError> {
        let client = ClientOptions::new().open(pipe)?;
        Ok(ServiceConn::new(client))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[tokio::test]
        async fn kernel_identity_overrides_a_forged_helper_hello() {
            let actual_pid = std::process::id();
            let actual_session = crate::session::current_session_id().unwrap();
            for (index, pid, session, accepted) in [
                (0, actual_pid, actual_session, true),
                (1, actual_pid.wrapping_add(1), actual_session, false),
                (2, actual_pid, actual_session.wrapping_add(1), false),
            ] {
                let name = format!(r"\\.\pipe\hrafnspan.identity.{actual_pid}.{index}");
                let server = create_helper_pipe(&name, actual_session).unwrap();
                let task = tokio::spawn(server.connect_verified(pid, Some(session)));
                let mut client = connect_to_service(&name).unwrap();
                // A caller may claim any PID/session in its payload. The native
                // pipe identity must still reject both kinds of impersonation.
                let _ = client
                    .send(&hrafnspan_proto::ServiceMessage::Hello(
                        hrafnspan_proto::ServiceHello::new(session, pid, "forged-test"),
                    ))
                    .await;
                assert_eq!(task.await.unwrap().is_ok(), accepted);
            }
        }

        #[test]
        fn missing_wts_identity_does_not_grant_authenticated_users_access() {
            use windows::core::PWSTR;
            use windows::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
            use windows::Win32::Security::DACL_SECURITY_INFORMATION;
            let security = pipe_security(u32::MAX).expect("owner-only diagnostic pipe");
            let mut text = PWSTR::null();
            // SAFETY: the descriptor remains alive until conversion completes;
            // the returned string is released with LocalFree below.
            unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    security.sd,
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    None,
                )
            }
            .unwrap();
            let sddl = unsafe { text.to_string() }.unwrap();
            let _ = unsafe { LocalFree(Some(HLOCAL(text.0 as *mut core::ffi::c_void))) };
            assert!(
                !sddl.contains(";;;AU)"),
                "all authenticated users must never be a fallback trustee"
            );
            assert!(
                !sddl.contains(";;;WD)"),
                "the pipe must not grant Everyone access"
            );
            let owner = crate::session::current_user_sid().unwrap();
            assert!(sddl.split('(').skip(1).any(|ace| {
                ace.trim_end_matches(')')
                    .rsplit(';')
                    .next()
                    .is_some_and(|sid| crate::private_data::same_sid(sid, &owner))
            }));
        }
    }
}
