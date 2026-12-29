//! 纯值错误与分层任务失败模型。
//!
//! 与 [`crate::download::error::DownloadError`] 不同，本模块中的所有错误类型均满足
//! `Clone + PartialEq + Eq`，不包含非纯 OS 句柄或不可比较的 `std::io::Error`，
//! 便于 Sans-I/O 确定性状态机快照、重放与属性测试，同时提供与旧错误体系的映射
//! （注：保留致命/可重试分类语义与可读错误消息，反向转换回旧类型时部分底层细节与
//! `raw_os_error` 为有损映射）。

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::download::error::{DownloadError, TransportError};
use crate::download::result::{TaskFailure, TaskInitedError, TaskUninitedError};
use crate::headers_dsl::HeaderDslError;
use crate::transport::h2::H2Error;
use crate::transport::h3::H3Error;
use crate::transport::header_praser::{HeaderError, PackedTaskMeta};
use crate::transport::http_methods::H1Error;
use crate::transport::interface::HttpVersion;
use crate::transport::tls::TlsError;

/// 可克隆、可比较的纯值 I/O 错误描述（与 [`std::io::Error`] 双向转换）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message} (kind={kind:?})")]
pub struct PureIoError {
    pub kind: io::ErrorKind,
    pub message: String,
    /// 可选原始操作系统错误码（用于 Windows Direct I/O 降级判定等纯逻辑）
    pub raw_os_error: Option<i32>,
}

impl PureIoError {
    /// 构造一个不带原始错误码的纯值 I/O 错误。
    pub fn new(kind: io::ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            raw_os_error: None,
        }
    }

    /// 构造一个携带原始 OS 错误码的纯值 I/O 错误。
    pub fn with_raw_os_error(
        kind: io::ErrorKind,
        message: impl Into<String>,
        raw_os_error: i32,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            raw_os_error: Some(raw_os_error),
        }
    }

    /// 转换回标准 [`std::io::Error`]（有损：不保留 `raw_os_error`）。
    pub fn to_io_error(&self) -> io::Error {
        io::Error::new(self.kind, self.message.clone())
    }
}

impl From<&io::Error> for PureIoError {
    fn from(err: &io::Error) -> Self {
        Self {
            kind: err.kind(),
            message: err.to_string(),
            raw_os_error: err.raw_os_error(),
        }
    }
}

impl From<io::Error> for PureIoError {
    fn from(err: io::Error) -> Self {
        Self::from(&err)
    }
}

impl From<PureIoError> for io::Error {
    fn from(err: PureIoError) -> Self {
        io::Error::new(err.kind, err.message)
    }
}

/// 网络超时发生的强类型阶段标识（替代自由字符串）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TimeoutStage {
    /// 单次建连与响应头读取（含重定向）
    ConnectHead,
    /// 定长/Range 响应体读取
    FixedBody,
    /// HTTP/1.1 分块响应体读取
    ChunkedBody,
    /// 未知总长度 EOF / END_STREAM / FIN 响应体读取
    EofBody,
}

impl TimeoutStage {
    /// 返回可读中文阶段描述（供日志与映射回 [`DownloadError::Timeout`]）。
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConnectHead => "连接与响应头读取",
            Self::FixedBody => "响应体读取",
            Self::ChunkedBody => "分块响应体读取",
            Self::EofBody => "EOF 响应体读取",
        }
    }

    fn from_legacy_str(stage: &str) -> Self {
        if stage.contains("分块") || stage.contains("chunk") {
            Self::ChunkedBody
        } else if stage.contains("EOF") || stage.contains("eof") {
            Self::EofBody
        } else if stage.contains("连接") || stage.contains("头") || stage.contains("head") {
            Self::ConnectHead
        } else {
            Self::FixedBody
        }
    }
}

impl fmt::Display for TimeoutStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// HTTP 重定向与 1xx 临时响应确定性错误（一律不可重试）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RedirectError {
    /// 3xx 重定向响应缺少 `Location` 头
    #[error("重定向响应缺少 Location 头")]
    MissingLocation,
    /// `Location` 头包含非法 UTF-8、控制字符、不支持的协议方案或格式错误
    #[error("重定向 Location 无效: {0}")]
    InvalidLocation(String),
    /// 连续收到过多 `1xx` 临时响应
    #[error("超过连续 1xx 临时响应上限 ({0})")]
    TooManyInterim1xx(usize),
    /// 超出最大重定向跳转次数
    #[error("超过最大重定向次数限制 ({0})")]
    MaxRedirect(usize),
}

/// 纯值传输层错误（保留确定性致命/可重试分类所需的全部结构化变体）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PureTransportError {
    /// 响应头策略校验错误（如 206 拒绝、Content-Range 不匹配、ValidatorMismatch）
    #[error("响应头校验错误: {0}")]
    Header(#[from] HeaderError),
    /// 声明式请求头 DSL 编译错误（确定性不可重试，无损保留 [`HeaderDslError`]）
    #[error("请求头 DSL 编译错误: {0}")]
    HeaderDsl(#[from] HeaderDslError),
    /// HTTP 重定向与 1xx 临时响应确定性错误（确定性不可重试）
    #[error("重定向错误: {0}")]
    Redirect(#[from] RedirectError),
    /// HTTP/1.1 响应头过大（确定性不可重试）
    #[error("HTTP 响应头超出最大限制")]
    HeadTooLarge,
    /// 非法 URL 或不支持的协议方案（确定性不可重试，保留可选协议来源）
    #[error("无效的 URL 或协议方案: {detail}")]
    InvalidUrl {
        version: Option<HttpVersion>,
        detail: String,
    },
    /// TLS 确定性配置/证书/ALPN 错误（确定性不可重试）
    #[error("TLS 致命错误: {0}")]
    TlsFatal(String),
    /// HTTP/2 或 HTTP/3 确定性头部/协议构造错误（确定性不可重试）
    #[error("协议请求构造致命错误: {0}")]
    ProtocolFatal(String),
    /// HTTP/1.1 可重试网络或解析错误
    #[error("HTTP/1.1 传输错误: {0}")]
    H1(String),
    /// HTTP/2 可重试流/连接错误
    #[error("HTTP/2 传输错误: {0}")]
    H2(String),
    /// HTTP/3 / QUIC 可重试传输错误
    #[error("HTTP/3 传输错误: {0}")]
    H3(String),
    /// TLS 可重试握手/传输错误
    #[error("TLS 传输错误: {0}")]
    Tls(String),
    /// Chunked 流式解码错误
    #[error("分块传输解码错误: {0}")]
    Chunked(PureIoError),
    /// DNS 解析错误
    #[error("DNS 解析错误: {0}")]
    Dns(String),
    /// 底层建连错误
    #[error("建立 HTTP 流连接失败: {0}")]
    Connect(String),
    /// Cookie 容器错误
    #[error("Cookie 处理错误: {0}")]
    Cookie(String),
}

impl PureTransportError {
    /// 构造无特定协议版本的非法 URL 传输错误。
    pub fn invalid_url(detail: impl Into<String>) -> Self {
        Self::InvalidUrl {
            version: None,
            detail: detail.into(),
        }
    }
}

/// 纯值下载引擎错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PureError {
    #[error(transparent)]
    Transport(#[from] PureTransportError),
    #[error("文件或系统 I/O 错误: {0}")]
    Io(#[from] PureIoError),
    #[error("无效的 URL '{url}': {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("远端资源校验（ETag/Last-Modified）不一致")]
    ValidatorMismatch,
    /// 连接提前关闭（跨 H1/H2/H3 统一语义：`expected` 为本次请求或任务期望总字节数，
    /// `actual` 为已推进接收的实际字节数）
    #[error("连接提前关闭（预期 {expected} 字节，实际仅收到 {actual} 字节）")]
    UnexpectedEof { expected: u64, actual: u64 },
    #[error("网络操作超时 ({stage})")]
    Timeout { stage: TimeoutStage },
    #[error("分段 [{start}, {end}) 重试耗尽: {last_error}")]
    RetriesExhausted {
        start: u64,
        end: u64,
        last_error: String,
    },
    #[error("下载任务被取消或异常中止")]
    TaskCancelled,
}

impl From<HeaderError> for PureError {
    fn from(err: HeaderError) -> Self {
        Self::Transport(PureTransportError::Header(err))
    }
}

impl From<RedirectError> for PureError {
    fn from(err: RedirectError) -> Self {
        Self::Transport(PureTransportError::Redirect(err))
    }
}

/// 初始化握手与文件打开前的纯值失败（无持久化断点）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(transparent)]
pub struct PureTaskUninitedError {
    #[from]
    pub source: PureError,
}

/// 已完成初始化后的纯值失败（携带用于下次断点续传的 [`PackedTaskMeta`] 与目标输出路径）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("下载任务在已初始化阶段失败: {source}")]
pub struct PureTaskInitedError {
    #[source]
    pub source: PureError,
    /// 可用于后续断点续传的最小持久化状态
    pub checkpoint: PackedTaskMeta,
    /// 已解析确定的最终目标落盘路径
    pub output_path: PathBuf,
    /// 当数据仍停留在 `.dtool.part` 临时文件而尚未原子落位至 `output_path` 时为 `Some(part_path)`；
    /// 直接写入 `output_path` 时为 `None`
    pub working_path: Option<PathBuf>,
}

/// 顶层统一纯值任务失败类型，按初始化边界严格区分。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PureTaskFailure {
    #[error(transparent)]
    Uninited(#[from] PureTaskUninitedError),
    #[error(transparent)]
    Inited(Box<PureTaskInitedError>),
}

impl From<PureTaskInitedError> for PureTaskFailure {
    fn from(err: PureTaskInitedError) -> Self {
        Self::Inited(Box::new(err))
    }
}

impl PureTaskFailure {
    /// 获取底层 [`PureError`] 引用。
    pub fn pure_error(&self) -> &PureError {
        match self {
            Self::Uninited(e) => &e.source,
            Self::Inited(e) => &e.source,
        }
    }

    /// 消费自身取出底层 [`PureError`]。
    pub fn into_pure_error(self) -> PureError {
        match self {
            Self::Uninited(e) => e.source,
            Self::Inited(e) => e.source,
        }
    }

    /// 若任务已初始化，返回残余持久化断点元数据。
    pub fn checkpoint(&self) -> Option<&PackedTaskMeta> {
        match self {
            Self::Uninited(_) => None,
            Self::Inited(e) => Some(&e.checkpoint),
        }
    }

    /// 若任务已初始化并确定了目标输出路径，返回该路径。
    pub fn output_path(&self) -> Option<&Path> {
        match self {
            Self::Uninited(_) => None,
            Self::Inited(e) => Some(e.output_path.as_path()),
        }
    }

    /// 若任务已初始化且数据仍停留在独立 `.dtool.part` 临时文件中，返回该工作路径。
    pub fn working_path(&self) -> Option<&Path> {
        match self {
            Self::Uninited(_) => None,
            Self::Inited(e) => e.working_path.as_deref(),
        }
    }
}

// ───────────────────────── 与既有 DownloadError / TaskFailure 的映射 ─────────────────────────
// 说明：正向（旧 -> 纯）保留确定性重试分类所需的语义标签；反向（纯 -> 旧）对 `Header` /
// `HeaderDsl` / `InvalidUrl` 协议来源与 `ProtocolFatal` 保持结构化映射，其余底层细节降级为消息变体。

impl From<&DownloadError> for PureError {
    fn from(err: &DownloadError) -> Self {
        match err {
            DownloadError::Transport(te) => Self::Transport(PureTransportError::from(te)),
            DownloadError::Io(ioe) => Self::Io(PureIoError::from(ioe)),
            DownloadError::InvalidUrl(url, reason) => Self::InvalidUrl {
                url: url.clone(),
                reason: reason.clone(),
            },
            DownloadError::ValidatorMismatch => Self::ValidatorMismatch,
            DownloadError::UnexpectedEof { expected, actual } => Self::UnexpectedEof {
                expected: *expected,
                actual: *actual,
            },
            DownloadError::Timeout { stage } => Self::Timeout {
                stage: TimeoutStage::from_legacy_str(stage),
            },
            // 纯引擎内核不设独立速度看门狗，旧版 TooSlow 映射为可重试的响应体读取超时
            DownloadError::TooSlow => Self::Timeout {
                stage: TimeoutStage::FixedBody,
            },
            DownloadError::RetriesExhausted {
                start,
                end,
                last_error,
            } => Self::RetriesExhausted {
                start: *start,
                end: *end,
                last_error: last_error.clone(),
            },
            DownloadError::TaskCancelled => Self::TaskCancelled,
        }
    }
}

impl From<&TransportError> for PureTransportError {
    fn from(err: &TransportError) -> Self {
        match err {
            TransportError::Header(h) => Self::Header(h.clone()),
            TransportError::HeaderDsl(d) => Self::HeaderDsl(d.clone()),
            TransportError::Chunked(e) => Self::Chunked(PureIoError::from(e)),
            TransportError::Dns(s) => Self::Dns(s.clone()),
            TransportError::Connect(s) => Self::Connect(s.clone()),
            TransportError::Cookie(s) => Self::Cookie(s.clone()),
            TransportError::H1(h1) => match h1 {
                H1Error::MaxRedirect(n) => Self::Redirect(RedirectError::MaxRedirect(*n)),
                H1Error::HeadTooLarge => Self::HeadTooLarge,
                H1Error::InvalidUrl => Self::InvalidUrl {
                    version: Some(HttpVersion::Http11),
                    detail: "HTTP/1.1 无效 URL".to_string(),
                },
                H1Error::HeaderDsl(d) => Self::HeaderDsl(d.clone()),
                other => Self::H1(other.to_string()),
            },
            TransportError::Tls(tls) => match tls {
                TlsError::AlpnMismatch { .. } | TlsError::CertLoad(_) | TlsError::InvalidHost => {
                    Self::TlsFatal(tls.to_string())
                }
                other => Self::Tls(other.to_string()),
            },
            TransportError::H2(h2) => match h2 {
                H2Error::InvalidUrl => Self::InvalidUrl {
                    version: Some(HttpVersion::Http2),
                    detail: "HTTP/2 无效 URL".to_string(),
                },
                H2Error::InvalidHeader(_) => Self::ProtocolFatal(h2.to_string()),
                H2Error::HeaderDsl(d) => Self::HeaderDsl(d.clone()),
                other => Self::H2(other.to_string()),
            },
            TransportError::H3(h3) => match h3 {
                H3Error::UnsupportedScheme(s) => Self::InvalidUrl {
                    version: Some(HttpVersion::Http3),
                    detail: format!("HTTP/3 不支持协议: {s}"),
                },
                H3Error::InvalidUrl => Self::InvalidUrl {
                    version: Some(HttpVersion::Http3),
                    detail: "HTTP/3 无效 URL".to_string(),
                },
                H3Error::InvalidHeader(_) => Self::ProtocolFatal(h3.to_string()),
                H3Error::HeaderDsl(d) => Self::HeaderDsl(d.clone()),
                H3Error::Tls(t) => Self::TlsFatal(t.to_string()),
                other => Self::H3(other.to_string()),
            },
        }
    }
}

impl From<PureTransportError> for TransportError {
    fn from(err: PureTransportError) -> Self {
        match err {
            PureTransportError::Header(h) => Self::Header(h),
            PureTransportError::HeaderDsl(dsl) => Self::HeaderDsl(dsl),
            PureTransportError::Redirect(RedirectError::MaxRedirect(n)) => {
                Self::H1(H1Error::MaxRedirect(n))
            }
            PureTransportError::Redirect(other) => Self::H1(H1Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                other.to_string(),
            ))),
            PureTransportError::HeadTooLarge => Self::H1(H1Error::HeadTooLarge),
            PureTransportError::InvalidUrl { version, .. } => match version {
                Some(HttpVersion::Http2) => Self::H2(H2Error::InvalidUrl),
                Some(HttpVersion::Http3) => Self::H3(H3Error::InvalidUrl),
                Some(HttpVersion::Http11) | None => Self::H1(H1Error::InvalidUrl),
            },
            PureTransportError::TlsFatal(msg) | PureTransportError::Tls(msg) => {
                Self::Tls(TlsError::Handshake(msg))
            }
            PureTransportError::ProtocolFatal(_) => {
                Self::H2(H2Error::InvalidHeader("协议请求构造致命错误"))
            }
            PureTransportError::H1(msg) => Self::H1(H1Error::Io(io::Error::other(msg))),
            PureTransportError::H2(msg) => Self::H2(H2Error::Io(msg)),
            PureTransportError::H3(msg) => Self::H3(H3Error::Protocol(msg)),
            PureTransportError::Chunked(ioe) => Self::Chunked(ioe.into()),
            PureTransportError::Dns(s) => Self::Dns(s),
            PureTransportError::Connect(s) => Self::Connect(s),
            PureTransportError::Cookie(s) => Self::Cookie(s),
        }
    }
}

impl From<PureError> for DownloadError {
    fn from(err: PureError) -> Self {
        match err {
            PureError::Transport(te) => Self::Transport(te.into()),
            PureError::Io(ioe) => Self::Io(ioe.into()),
            PureError::InvalidUrl { url, reason } => Self::InvalidUrl(url, reason),
            PureError::ValidatorMismatch => Self::ValidatorMismatch,
            PureError::UnexpectedEof { expected, actual } => {
                Self::UnexpectedEof { expected, actual }
            }
            PureError::Timeout { stage } => Self::Timeout {
                stage: stage.as_str(),
            },
            PureError::RetriesExhausted {
                start,
                end,
                last_error,
            } => Self::RetriesExhausted {
                start,
                end,
                last_error,
            },
            PureError::TaskCancelled => Self::TaskCancelled,
        }
    }
}

impl From<PureTaskFailure> for TaskFailure {
    fn from(failure: PureTaskFailure) -> Self {
        match failure {
            PureTaskFailure::Uninited(u) => Self::Uninited(TaskUninitedError {
                source: u.source.into(),
            }),
            PureTaskFailure::Inited(i) => Self::Inited(Box::new(TaskInitedError {
                source: i.source.into(),
                checkpoint: i.checkpoint,
                output_path: Some(i.output_path),
                working_path: i.working_path,
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_failure_conversion_preserves_output_and_working_path() {
        let pure_fail = PureTaskFailure::from(PureTaskInitedError {
            source: PureError::TaskCancelled,
            checkpoint: PackedTaskMeta::new("https://example.test/a.bin".parse().unwrap()),
            output_path: PathBuf::from("/out/a.bin"),
            working_path: Some(PathBuf::from("/out/a.bin.dtool.part")),
        });
        let legacy: TaskFailure = pure_fail.into();
        assert_eq!(legacy.output_path(), Some(Path::new("/out/a.bin")));
        assert_eq!(
            legacy.working_path(),
            Some(Path::new("/out/a.bin.dtool.part"))
        );
    }

    #[test]
    fn transport_error_reverse_mapping_preserves_dsl_and_protocol_origin() {
        let dsl_err = HeaderDslError::InvalidName("bad\r\n".into());
        let pure_dsl = PureTransportError::HeaderDsl(dsl_err.clone());
        let back_dsl: TransportError = pure_dsl.into();
        assert!(matches!(back_dsl, TransportError::HeaderDsl(e) if e == dsl_err));

        let back_h2_url: TransportError = PureTransportError::InvalidUrl {
            version: Some(HttpVersion::Http2),
            detail: "bad".into(),
        }
        .into();
        assert!(matches!(back_h2_url, TransportError::H2(H2Error::InvalidUrl)));

        let back_h3_url: TransportError = PureTransportError::InvalidUrl {
            version: Some(HttpVersion::Http3),
            detail: "bad".into(),
        }
        .into();
        assert!(matches!(back_h3_url, TransportError::H3(H3Error::InvalidUrl)));

        let back_proto_fatal: TransportError =
            PureTransportError::ProtocolFatal("bad header".into()).into();
        assert!(matches!(
            back_proto_fatal,
            TransportError::H2(H2Error::InvalidHeader(_))
        ));
    }
}
