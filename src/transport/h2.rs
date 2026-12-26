//! 自研 HTTP/2 客户端协议栈（RFC 9113 + RFC 7541 HPACK）。
//!
//! 层次职责划分清晰：
//! - [`huffman`]：RFC 7541 附录 B 静态 Huffman 编解码；
//! - [`hpack`]：RFC 7541 静态表 + 动态表 HPACK 头部压缩编解码；
//! - [`frame`]：RFC 9113 帧头与全部帧类型序列化/反序列化；
//! - [`proto`]：纯 Sans-I/O 客户端连接与多流状态机；
//! - [`driver`]：面向 `compio` 的无 `spawn` 全双工多路复用连接驱动。

pub mod driver;
pub mod frame;
pub mod hpack;
pub mod huffman;
pub mod proto;

use thiserror::Error;

use crate::headers_dsl::HeaderDslError;

pub use driver::{H2ClientHandle, H2DriverInit, H2ResponseStream, drive_h2_connection};
pub use frame::ErrorCode;
pub use proto::{H2Proto, H2ResponseHead};

/// HTTP/2 客户端流量控制与帧尺寸参数配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H2Config {
    /// 客户端连接级初始接收窗口大小（默认 32 MiB）
    pub initial_connection_window_size: u32,
    /// 客户端单流初始接收窗口大小（默认 4 MiB）
    pub initial_stream_window_size: u32,
    /// 客户端通告的 `SETTINGS_MAX_FRAME_SIZE`（默认 64 KiB）
    pub max_frame_size: u32,
}

impl Default for H2Config {
    fn default() -> Self {
        Self {
            initial_connection_window_size: 32 * 1024 * 1024,
            initial_stream_window_size: 4 * 1024 * 1024,
            max_frame_size: 64 * 1024,
        }
    }
}

/// 自研 HTTP/2 协议栈错误类型。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum H2Error {
    #[error("HTTP/2 网络 I/O 错误: {0}")]
    Io(String),
    #[error("HTTP/2 协议错误 ({0:?}): {1}")]
    Protocol(ErrorCode, &'static str),
    #[error("HTTP/2 HPACK/Huffman 解压缩错误: {0}")]
    Compression(&'static str),
    #[error("HTTP/2 流 {stream_id} 被对端重置 (error_code = 0x{error_code:x})")]
    StreamReset { stream_id: u32, error_code: u32 },
    #[error("HTTP/2 对端发送 GOAWAY (last_stream_id = {last_stream_id}, error_code = 0x{error_code:x})")]
    GoAway {
        last_stream_id: u32,
        error_code: u32,
    },
    #[error("HTTP/2 连接已关闭")]
    ConnectionClosed,
    #[error("HTTP/2 已达到对端允许的最大并发流上限")]
    MaxConcurrentStreamsReached,
    #[error("HTTP/2 流 ID 空间已耗尽")]
    StreamIdExhausted,
    #[error("HTTP/2 无效的请求 URL（缺少 authority）")]
    InvalidUrl,
    #[error("HTTP/2 非法请求头: {0}")]
    InvalidHeader(&'static str),
    #[error("HTTP/2 请求头 DSL 编译错误: {0}")]
    HeaderDsl(#[from] HeaderDslError),
}
