//! 纯下载引擎配置与输出目标规范化。

use std::path::PathBuf;
use std::time::Duration;

use crate::download::client::DownloadConfig;
use crate::download::download_stream::OutputTarget as LegacyOutputTarget;
use crate::headers_dsl::HeaderPlan;
use crate::page_alloc::{DEFAULT_BUFFER_SIZE, PAGE_SIZE};
use crate::pure::schedule::{ALIGN, align_up_4k_u64, align_up_4k_usize};
use crate::transport::interface::HttpVersionPref;
use crate::write_client::handle_client::{DEFAULT_MAX_BUFFERED_SIZE, DEFAULT_SUGGEST_FLUSH_SIZE};

/// 下载文件目标输出位置（纯值定义，与旧 `download_stream::OutputTarget` 可双向转换）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    /// 写入到指定精确文件路径
    File(PathBuf),
    /// 写入到指定目录，文件名由 `Content-Disposition` 或最终 URL 自动推导
    Dir(PathBuf),
}

impl From<LegacyOutputTarget> for OutputTarget {
    fn from(target: LegacyOutputTarget) -> Self {
        match target {
            LegacyOutputTarget::File(p) => Self::File(p),
            LegacyOutputTarget::Dir(d) => Self::Dir(d),
        }
    }
}

impl From<OutputTarget> for LegacyOutputTarget {
    fn from(target: OutputTarget) -> Self {
        match target {
            OutputTarget::File(p) => Self::File(p),
            OutputTarget::Dir(d) => Self::Dir(d),
        }
    }
}

/// 供纯 Sans-I/O 下载引擎使用的规范化配置。
///
/// 通过 [`PureDownloadConfig::normalized`] 构造后，保证所有尺寸均满足 4KB 对齐与最小下界不变量。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PureDownloadConfig {
    /// 单任务最大并发分段流数量（至少为 `1`）
    pub max_connections: usize,
    /// 池化单块缓冲区大小（字节，4KB 整数倍，至少 `4096`）
    pub buffer_size: usize,
    /// 单写入句柄触发后台向量化刷盘的积压阈值（字节，至少 `4096`）
    pub suggest_flush_size: usize,
    /// 集中写入缓冲区的全局总积压软上限（字节，至少 `4096`）
    pub max_buffered_size: usize,
    /// 最小分段大小（字节，4KB 整数倍，至少 `4096`）
    pub min_segment_size: u64,
    /// 最大 HTTP 重定向跳转次数
    pub max_redirects: usize,
    /// 单分段失败最大重试次数
    pub max_retries: usize,
    /// 可选自定义 `User-Agent`
    pub user_agent: Option<String>,
    /// 客户端级默认自定义请求头蓝图
    pub default_headers: HeaderPlan,
    /// 单次连接建立（含重定向响应头读取）超时时间（`None` 表示不限制）
    pub connect_timeout: Option<Duration>,
    /// 响应体单次网络读取空闲超时时间（`None` 表示不限制）
    pub read_timeout: Option<Duration>,
    /// 单分段失败后指数退避初始等待时长
    pub retry_initial_backoff: Duration,
    /// 是否先写入 `<output>.dtool.part` 并在完成后原子重命名
    pub use_part_file: bool,
    /// HTTP 协议版本协商偏好
    pub http_version: HttpVersionPref,
    /// HTTP/2 同源最大并发 TCP 连接数
    pub h2_max_tcp_connections: Option<usize>,
}

impl Default for PureDownloadConfig {
    fn default() -> Self {
        Self {
            max_connections: 8,
            buffer_size: DEFAULT_BUFFER_SIZE,
            suggest_flush_size: DEFAULT_SUGGEST_FLUSH_SIZE,
            max_buffered_size: DEFAULT_MAX_BUFFERED_SIZE,
            min_segment_size: 64 * 1024,
            max_redirects: 10,
            max_retries: 3,
            user_agent: None,
            default_headers: HeaderPlan::default(),
            connect_timeout: Some(Duration::from_secs(30)),
            read_timeout: Some(Duration::from_secs(30)),
            retry_initial_backoff: Duration::from_millis(200),
            use_part_file: false,
            http_version: HttpVersionPref::Auto,
            h2_max_tcp_connections: None,
        }
    }
}

impl PureDownloadConfig {
    /// 纯函数规范化：确保所有 4KB 对齐尺寸、并发下限与零超时过滤满足不变量。
    pub fn normalized(&self) -> Self {
        Self {
            max_connections: self.max_connections.max(1),
            buffer_size: align_up_4k_usize(self.buffer_size.max(PAGE_SIZE)),
            suggest_flush_size: self.suggest_flush_size.max(PAGE_SIZE),
            max_buffered_size: self.max_buffered_size.max(PAGE_SIZE),
            min_segment_size: align_up_4k_u64(self.min_segment_size.max(ALIGN)),
            max_redirects: self.max_redirects,
            max_retries: self.max_retries,
            user_agent: self.user_agent.clone(),
            default_headers: self.default_headers.clone(),
            connect_timeout: self.connect_timeout.filter(|d| !d.is_zero()),
            read_timeout: self.read_timeout.filter(|d| !d.is_zero()),
            retry_initial_backoff: self.retry_initial_backoff,
            use_part_file: self.use_part_file,
            http_version: self.http_version,
            h2_max_tcp_connections: self.h2_max_tcp_connections.map(|n| n.max(1)),
        }
    }
}

impl From<&DownloadConfig> for PureDownloadConfig {
    fn from(cfg: &DownloadConfig) -> Self {
        Self {
            max_connections: cfg.max_connections,
            buffer_size: cfg.buffer_size,
            suggest_flush_size: cfg.suggest_flush_size,
            max_buffered_size: cfg.max_buffered_size,
            min_segment_size: cfg.min_segment_size,
            max_redirects: cfg.max_redirects,
            max_retries: cfg.max_retries,
            user_agent: cfg.user_agent.clone(),
            default_headers: cfg.default_headers.clone(),
            connect_timeout: cfg.connect_timeout,
            read_timeout: cfg.read_timeout,
            retry_initial_backoff: cfg.retry_initial_backoff,
            use_part_file: cfg.use_part_file,
            http_version: cfg.http_version,
            h2_max_tcp_connections: cfg.h2_max_tcp_connections,
        }
        .normalized()
    }
}
