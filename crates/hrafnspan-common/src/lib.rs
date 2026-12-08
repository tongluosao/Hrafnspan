//! 公共设施：日志、会话时钟、崩溃记录、会话审计、版本信息。
//!
//! 只放所有 crate 共用且无平台耦合的东西；平台相关代码放到各自 crate。
#![forbid(unsafe_code)]

pub mod audit;
pub mod autoscale;
pub mod clock;
pub mod crash;
pub mod install;
pub mod logging;
pub mod stall;

pub use audit::{
    append_session, audit_dir, format_utc, human_duration, parse_line, read_log, summarize,
    AuditLog, AuditSummary, SessionRecord,
};
pub use autoscale::AutoScale;
pub use clock::SessionClock;
pub use crash::{crash_dir, install_panic_hook, write_crash_report};
pub use install::{app_data_dir, load_or_create_install_id, load_or_create_install_id_at};
pub use logging::{init_logging, init_logging_to_file};
pub use stall::{StallEvent, StallWatch};

/// crate 版本，用于日志和握手排查。
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
