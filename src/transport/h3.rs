//! 基于 `quiche` 的 HTTP/3 客户端协议栈（RFC 9000 QUIC + RFC 9114 HTTP/3）。
//!
//! 默认复用 [`crate::transport::tls::build_boring_ssl_context_builder`] 构建 `quiche::Config`，
//! 与 TCP+TLS（HTTP/1.1 / HTTP/2）共享同一份 BoringSSL 与系统/自定义根证书信任库。

pub mod driver;

use thiserror::Error;

use crate::headers_dsl::HeaderDslError;
use crate::transport::tls::TlsError;

pub use driver::{
    H3ClientHandle, H3DriverInit, H3ResponseHead, H3ResponseStream, connect_h3,
    drive_h3_connection,
};

/// HTTP/3 / QUIC 传输参数配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H3Config {
    /// QUIC 空闲超时时长（毫秒，默认 30,000 ms）
    pub max_idle_timeout_ms: u64,
    /// QUIC 连接级初始最大接收数据窗口（默认 32 MiB）
    pub initial_max_data: u64,
    /// QUIC 单条本地发起双向流初始最大接收窗口（默认 4 MiB）
    pub initial_max_stream_data_bidi_local: u64,
    /// QUIC 允许的最大并发双向流数量（默认 128）
    pub initial_max_streams_bidi: u64,
}

impl Default for H3Config {
    fn default() -> Self {
        Self {
            max_idle_timeout_ms: 30_000,
            initial_max_data: 32 * 1024 * 1024,
            initial_max_stream_data_bidi_local: 4 * 1024 * 1024,
            initial_max_streams_bidi: 128,
        }
    }
}

/// HTTP/3 / QUIC 客户端错误类型。
#[derive(Debug, Clone, Error)]
pub enum H3Error {
    #[error("HTTP/3 仅支持 https:// 协议，不支持 '{0}'")]
    UnsupportedScheme(String),
    #[error("HTTP/3 无效的请求 URL")]
    InvalidUrl,
    #[error("HTTP/3 非法请求头: {0}")]
    InvalidHeader(&'static str),
    #[error("HTTP/3 请求头 DSL 编译错误: {0}")]
    HeaderDsl(#[from] HeaderDslError),
    #[error("HTTP/3 TLS 配置错误: {0}")]
    Tls(String),
    #[error("HTTP/3 QUIC 握手失败: {0}")]
    Handshake(String),
    #[error("HTTP/3 QUIC 传输错误: {0}")]
    Quic(String),
    #[error("HTTP/3 协议错误: {0}")]
    Protocol(String),
    #[error("HTTP/3 网络 I/O 错误: {0}")]
    Io(String),
    #[error("HTTP/3 流 {stream_id} 被对端重置 (error_code = 0x{error_code:x})")]
    StreamReset { stream_id: u64, error_code: u64 },
    #[error("HTTP/3 对端发送 GOAWAY")]
    GoAway,
    #[error("HTTP/3 连接已关闭")]
    ConnectionClosed,
}

impl From<TlsError> for H3Error {
    fn from(e: TlsError) -> Self {
        Self::Tls(e.to_string())
    }
}
