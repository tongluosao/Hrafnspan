//! 兼容入口：冒烟流程只有一份实现，见 smoke_viiper_pipe。
//!
//! 控制面走 Windows 命名管道，管道句柄不可复制，TCP 版写法不再代表真实链路；这里直接转调管道版。

include!("smoke_viiper_pipe.rs");
