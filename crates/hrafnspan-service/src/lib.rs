//! 被控端服务：会话枚举、在用户会话里拉起 helper、命名管道控制面、SCM 注册与守护。
//!
//! 可测试的部分（退避策略、命令行与参数拼装、会话状态映射）与平台 API 分开，真正需要 SYSTEM 的路径只做尽量薄的封装。

pub mod backoff;
#[cfg(windows)]
pub mod broker;
#[cfg(windows)]
pub mod control;
#[cfg(windows)]
pub mod eventlog;
#[cfg(windows)]
pub mod helper;
#[cfg(windows)]
pub mod manager;
pub mod pipe;
#[cfg(windows)]
mod private_data;
#[cfg(windows)]
pub mod serve;
pub mod session;
#[cfg(windows)]
pub mod session_registry;
pub mod sessionmgr;
#[cfg(windows)]
pub mod supervise;
pub mod supervisor;

pub use backoff::Backoff;
pub use pipe::{PipeError, ServiceConn};
pub use session::{
    build_command_line, current_session_id, list_sessions, process_alive, spawn_helper,
    spawn_helper_plain, SessionError, SessionInfo, SessionState,
};
pub use supervisor::RestartPolicy;

#[cfg(windows)]
pub use control::{install, query_state, run_dispatcher, uninstall, uninstall_owned, SERVICE_NAME};
#[cfg(windows)]
pub use helper::HelperLink;
#[cfg(windows)]
pub use manager::{ManagerConfig, ManagerStats, DEFAULT_POLL};
#[cfg(windows)]
pub use pipe::{accept_helper, connect_to_service};
/// 服务的运行形态：单会话（诊断/固定会话）还是按会话表守护多个。
///
/// SCM 入口没有命令行可传，形态必须在安装/启动之前定好，所以它和配置一起塞进 OnceLock。
#[cfg(windows)]
#[derive(Debug, Clone)]
pub enum ServiceMode {
    Single(supervise::SuperviseConfig),
    Multi(ManagerConfig),
}

#[cfg(windows)]
pub use serve::{handle_helper, SessionOptions, SessionOutcome};
#[cfg(windows)]
pub use supervise::{supervise, SuperviseConfig};
