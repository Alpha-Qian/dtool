//! 下载层与传输层统一错误类型定义。

use std::io;

use thiserror::Error;

use crate::headers_dsl::HeaderDslError;
use crate::transport::h2::H2Error;
use crate::transport::h3::H3Error;
use crate::transport::header_praser::HeaderError;
use crate::transport::http_methods::H1Error;
use crate::transport::tls::TlsError;

/// 传输层错误聚合。
#[derive(Debug, Error)]
pub enum TransportError {
    /// HTTP/1.1 协议收发与解析错误
    #[error("HTTP/1.1 错误: {0}")]
    H1(#[from] H1Error),
    /// 自研 HTTP/2 协议错误
    #[error("HTTP/2 错误: {0}")]
    H2(#[from] H2Error),
    /// 基于 quiche 的 HTTP/3 / QUIC 错误
    #[error("HTTP/3 错误: {0}")]
    H3(#[from] H3Error),
    /// BoringSSL TLS 配置与握手错误
    #[error("TLS 错误: {0}")]
    Tls(#[from] TlsError),
    /// 头部策略校验错误
    #[error("响应头校验错误: {0}")]
    Header(#[from] HeaderError),
    /// 声明式请求头 DSL 编译错误
    #[error("请求头 DSL 编译错误: {0}")]
    HeaderDsl(#[from] HeaderDslError),
    /// Chunked 流式解码错误
    #[error("分块传输解码错误: {0}")]
    Chunked(io::Error),
    /// 外部 DNS 解析错误
    #[error("DNS 解析错误: {0}")]
    Dns(String),
    /// 外部流连接器错误
    #[error("建立 HTTP 流连接失败: {0}")]
    Connect(String),
    /// 外部 Cookie 容器错误
    #[error("Cookie 处理错误: {0}")]
    Cookie(String),
}

/// 应用层下载错误。
#[derive(Debug, Error)]
pub enum DownloadError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("文件或系统 I/O 错误: {0}")]
    Io(#[from] io::Error),
    #[error("无效的 URL '{0}': {1}")]
    InvalidUrl(String, String),
    #[error("远端资源校验（ETag/Last-Modified）不一致")]
    ValidatorMismatch,
    #[error("连接提前关闭（预期 {expected} 字节，实际仅收到 {actual} 字节）")]
    UnexpectedEof { expected: u64, actual: u64 },
    #[error("网络操作超时 ({stage})")]
    Timeout { stage: &'static str },
    #[error("下载速度过慢触发中断")]
    TooSlow,
    #[error("分段 [{start}, {end}) 重试耗尽: {last_error}")]
    RetriesExhausted {
        start: u64,
        end: u64,
        last_error: String,
    },
    #[error("下载任务被取消或异常中止")]
    TaskCancelled,
}

impl From<H1Error> for DownloadError {
    fn from(e: H1Error) -> Self {
        Self::Transport(TransportError::H1(e))
    }
}

impl From<H2Error> for DownloadError {
    fn from(e: H2Error) -> Self {
        Self::Transport(TransportError::H2(e))
    }
}

impl From<H3Error> for DownloadError {
    fn from(e: H3Error) -> Self {
        Self::Transport(TransportError::H3(e))
    }
}

impl From<TlsError> for DownloadError {
    fn from(e: TlsError) -> Self {
        Self::Transport(TransportError::Tls(e))
    }
}

impl From<HeaderError> for DownloadError {
    fn from(e: HeaderError) -> Self {
        Self::Transport(TransportError::Header(e))
    }
}

impl From<HeaderDslError> for DownloadError {
    fn from(e: HeaderDslError) -> Self {
        Self::Transport(TransportError::HeaderDsl(e))
    }
}
