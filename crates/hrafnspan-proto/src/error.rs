use thiserror::Error;

/// 协议层错误。所有变体都可能由**不可信输入**触发，禁止 panic。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("消息过长或过短: len={0}")]
    InvalidLength(u32),
    #[error("未知消息类型: kind={0}")]
    UnknownKind(u8),
    #[error("帧头魔数不匹配")]
    BadMagic,
    #[error("分片元数据非法: {0}")]
    InvalidFragment(String),
    #[error("序列化失败: {0}")]
    Encode(String),
    #[error("反序列化失败: {0}")]
    Decode(String),
}
