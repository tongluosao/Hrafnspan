//! 传输层：把 [Message] 可靠地送到对端。
//!
//! 约束：对端地址与数据都是不可信输入，异常只返回错误、不 panic；延迟优先，不为补齐顺序无限缓存（见 proto::Reassembler）。

#![forbid(unsafe_code)]

mod priority;
pub mod tcp;
pub use priority::PriorityWriter;

use hrafnspan_proto::ProtoError;

pub use tcp::{connect_tcp, Connection, Listener, Reader, Writer};

use tokio::io::{AsyncRead, AsyncWrite};

/// 双向字节流的最小约束；把 TCP 与 TLS 连接放进同一字段时用 [BoxedStream] 装箱消除类型差异（每次读写一次虚调用，可忽略）。
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> Stream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// 装箱后的双向流：明文 TCP 与 TLS 流都能装进来。
pub type BoxedStream = Box<dyn Stream>;

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("协议错误: {0}")]
    Proto(#[from] ProtoError),
    #[error("连接已关闭")]
    Closed,
    #[error("地址无法解析: {0}")]
    InvalidAddress(String),
    #[error("连接超时")]
    Timeout,
}
