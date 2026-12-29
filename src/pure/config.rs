//! 纯下载引擎配置与输出目标规范化。

use std::path::PathBuf;
use std::time::Duration;

use crate::download::client::{DownloadConfig, DownloadRequest};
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

/// 供纯 Sans-I/O 下载引擎使用的原始下载配置。
///
/// 通过 [`PureDownloadConfig::into_normalized`] 或 [`PureDownloadConfig::into_normalized_parts`]
/// 规范化后，保证所有尺寸均满足 4KB 对齐、最小下界与 `suggest_flush_size <= max_buffered_size` 不变量。
///
/// ## 归属外层运行时（`Client`）管理的字段说明
/// - `pool_initial_buffers`、`tls: TlsConfig` 以及推式 `ProgressHook` 属于运行时基础设施与传输连接器配置，
///   由外层 `Client` 持有并在执行 [`crate::pure::effect::NetEffect::SendHop`] 或轮询
///   [`crate::pure::engine::DownloadEngine::progress`] 时使用，不进入纯引擎内核；
/// - `default_headers` 仅在任务启动阶段合并一次，通过 [`PureDownloadConfig::into_normalized_parts`] 拆出后
///   不再永久驻留于 [`NormalizedConfig`]；
/// - 与 [`DownloadConfig`] 保持一致，`connect_timeout` / `read_timeout` 传入 `None` 或 `Some(Duration::ZERO)`
///   均表示禁用对应超时限制。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PureDownloadConfig {
    /// 单任务最大并发分段流数量（至少为 `1`）
    pub max_connections: usize,
    /// 池化单块缓冲区大小（字节，4KB 整数倍，至少 `4096`）
    pub buffer_size: usize,
    /// 单写入句柄触发后台向量化刷盘的积压阈值（字节，至少 `4096`，规范化时钳位至 `<= max_buffered_size`）
    pub suggest_flush_size: usize,
    /// 集中写入缓冲区的全局总积压软上限（字节，至少 `4096`）
    pub max_buffered_size: usize,
    /// 最小分段大小（字节，4KB 整数倍，至少 `4096`）
    pub min_segment_size: u64,
    /// 最大 HTTP 重定向跳转次数
    pub max_redirects: usize,
    /// 单分段失败最大重试次数
    pub max_retries: usize,
    /// 可选自定义 `User-Agent`（随 [`crate::pure::effect::HopOptions`] 透传给每跳请求）
    pub user_agent: Option<String>,
    /// 客户端级默认自定义请求头蓝图（仅在启动时一次性合并到任务请求头中）
    pub default_headers: HeaderPlan,
    /// 单次连接建立（含重定向响应头读取）超时时间（`None` 或 `Some(Duration::ZERO)` 表示不限制）
    pub connect_timeout: Option<Duration>,
    /// 响应体看门狗空闲读取超时窗口（`None` 或 `Some(Duration::ZERO)` 表示不限制）。
    ///
    /// 内核采用每流复用的看门狗定时器降低热路径定时器启停开销：若窗口初段有读入活动随后卡死，
    /// 实际空闲触发耗时介于 `1×..2× read_timeout` 之间。
    pub read_timeout: Option<Duration>,
    /// 单分段失败后指数退避初始等待时长
    pub retry_initial_backoff: Duration,
    /// 是否先写入 `<output>.dtool.part` 并在完成后原子重命名
    pub use_part_file: bool,
    /// HTTP 协议版本协商偏好（随 [`crate::pure::effect::HopOptions`] 透传给每跳请求）
    pub http_version: HttpVersionPref,
    /// HTTP/2 同源最大并发 TCP 连接数（已规范化下限为 `1`，随 [`crate::pure::effect::HopOptions`] 透传）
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
    /// 按值规范化：确保所有 4KB 对齐尺寸、并发下限、`suggest_flush_size <= max_buffered_size`
    /// 与零超时（`Some(Duration::ZERO) => None` 禁用超时）满足不变量（零额外克隆）。
    pub fn into_normalized(mut self) -> Self {
        self.max_connections = self.max_connections.max(1);
        self.buffer_size = align_up_4k_usize(self.buffer_size.max(PAGE_SIZE));
        self.max_buffered_size = self.max_buffered_size.max(PAGE_SIZE);
        self.suggest_flush_size = self
            .suggest_flush_size
            .max(PAGE_SIZE)
            .min(self.max_buffered_size);
        self.min_segment_size = align_up_4k_u64(self.min_segment_size.max(ALIGN));
        self.connect_timeout = self.connect_timeout.filter(|d| !d.is_zero());
        self.read_timeout = self.read_timeout.filter(|d| !d.is_zero());
        self.h2_max_tcp_connections = self.h2_max_tcp_connections.map(|n| n.max(1));
        self
    }

    /// 按值规范化并拆分为常驻只读 [`NormalizedConfig`] 与仅启动消费一次的 [`HeaderPlan`]。
    pub fn into_normalized_parts(self) -> (NormalizedConfig, HeaderPlan) {
        let norm = self.into_normalized();
        let default_headers = norm.default_headers;
        let config = NormalizedConfig {
            max_connections: norm.max_connections,
            buffer_size: norm.buffer_size,
            suggest_flush_size: norm.suggest_flush_size,
            max_buffered_size: norm.max_buffered_size,
            min_segment_size: norm.min_segment_size,
            max_redirects: norm.max_redirects,
            max_retries: norm.max_retries,
            user_agent: norm.user_agent,
            connect_timeout: norm.connect_timeout,
            read_timeout: norm.read_timeout,
            retry_initial_backoff: norm.retry_initial_backoff,
            use_part_file: norm.use_part_file,
            http_version: norm.http_version,
            h2_max_tcp_connections: norm.h2_max_tcp_connections,
        };
        (config, default_headers)
    }

    /// 纯函数规范化：确保所有 4KB 对齐尺寸、并发下限与零超时过滤满足不变量。
    pub fn normalized(&self) -> Self {
        self.clone().into_normalized()
    }

    /// 合并客户端级 [`DownloadConfig`] 与单任务 [`DownloadRequest`] 的覆盖字段并完成规范化。
    pub fn from_config_and_request(cfg: &DownloadConfig, req: &DownloadRequest) -> Self {
        let mut pure = Self::from(cfg);
        if let Some(max_conns) = req.max_connections_override {
            pure.max_connections = max_conns;
        }
        if let Some(min_seg) = req.min_segment_size_override {
            pure.min_segment_size = min_seg;
        }
        if let Some(use_part) = req.use_part_file_override {
            pure.use_part_file = use_part;
        }
        if let Some(ver) = req.http_version_override {
            pure.http_version = ver;
        }
        if let Some(h2_max) = req.h2_max_tcp_connections_override {
            pure.h2_max_tcp_connections = Some(h2_max);
        }
        pure.into_normalized()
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
        .into_normalized()
    }
}

/// 已完成不变量校验与 4KB 对齐规范化的只读运行时配置（不再持有仅启动用一次的 `default_headers`）。
///
/// 内部字段私有且无可变引用出口，确保引擎一旦构造即永久满足所有尺寸与超时不变量。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedConfig {
    pub(crate) max_connections: usize,
    pub(crate) buffer_size: usize,
    pub(crate) suggest_flush_size: usize,
    pub(crate) max_buffered_size: usize,
    pub(crate) min_segment_size: u64,
    pub(crate) max_redirects: usize,
    pub(crate) max_retries: usize,
    pub(crate) user_agent: Option<String>,
    pub(crate) connect_timeout: Option<Duration>,
    pub(crate) read_timeout: Option<Duration>,
    pub(crate) retry_initial_backoff: Duration,
    pub(crate) use_part_file: bool,
    pub(crate) http_version: HttpVersionPref,
    pub(crate) h2_max_tcp_connections: Option<usize>,
}

impl NormalizedConfig {
    /// 按值规范化并封装配置（丢弃启动期 `default_headers`；如需保留请使用
    /// [`PureDownloadConfig::into_normalized_parts`]）。
    pub fn new(config: PureDownloadConfig) -> Self {
        config.into_normalized_parts().0
    }

    #[inline]
    pub const fn max_connections(&self) -> usize {
        self.max_connections
    }

    #[inline]
    pub const fn buffer_size(&self) -> usize {
        self.buffer_size
    }

    #[inline]
    pub const fn suggest_flush_size(&self) -> usize {
        self.suggest_flush_size
    }

    #[inline]
    pub const fn max_buffered_size(&self) -> usize {
        self.max_buffered_size
    }

    #[inline]
    pub const fn min_segment_size(&self) -> u64 {
        self.min_segment_size
    }

    #[inline]
    pub const fn max_redirects(&self) -> usize {
        self.max_redirects
    }

    #[inline]
    pub const fn max_retries(&self) -> usize {
        self.max_retries
    }

    #[inline]
    pub fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }

    #[inline]
    pub const fn connect_timeout(&self) -> Option<Duration> {
        self.connect_timeout
    }

    #[inline]
    pub const fn read_timeout(&self) -> Option<Duration> {
        self.read_timeout
    }

    #[inline]
    pub const fn retry_initial_backoff(&self) -> Duration {
        self.retry_initial_backoff
    }

    #[inline]
    pub const fn use_part_file(&self) -> bool {
        self.use_part_file
    }

    #[inline]
    pub const fn http_version(&self) -> HttpVersionPref {
        self.http_version
    }

    #[inline]
    pub const fn h2_max_tcp_connections(&self) -> Option<usize> {
        self.h2_max_tcp_connections
    }
}

impl Default for NormalizedConfig {
    fn default() -> Self {
        Self::new(PureDownloadConfig::default())
    }
}

impl From<PureDownloadConfig> for NormalizedConfig {
    fn from(config: PureDownloadConfig) -> Self {
        Self::new(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_config_enforces_invariants_on_construction() {
        let raw = PureDownloadConfig {
            max_connections: 0,
            buffer_size: 100,
            suggest_flush_size: 1,
            max_buffered_size: 0,
            min_segment_size: 5000,
            connect_timeout: Some(Duration::ZERO),
            read_timeout: Some(Duration::ZERO),
            h2_max_tcp_connections: Some(0),
            ..Default::default()
        };
        let norm = NormalizedConfig::from(raw);
        assert_eq!(norm.max_connections(), 1);
        assert_eq!(norm.buffer_size(), PAGE_SIZE);
        assert_eq!(norm.suggest_flush_size(), PAGE_SIZE);
        assert_eq!(norm.max_buffered_size(), PAGE_SIZE);
        assert_eq!(norm.min_segment_size(), 8192);
        assert_eq!(norm.connect_timeout(), None);
        assert_eq!(norm.read_timeout(), None);
        assert_eq!(norm.h2_max_tcp_connections(), Some(1));

        // P1-9: suggest_flush_size > max_buffered_size 应钳位至 max_buffered_size
        let clamped = NormalizedConfig::from(PureDownloadConfig {
            suggest_flush_size: 64 * 1024,
            max_buffered_size: 16 * 1024,
            ..Default::default()
        });
        assert_eq!(clamped.max_buffered_size(), 16 * 1024);
        assert_eq!(clamped.suggest_flush_size(), 16 * 1024);
    }

    #[test]
    fn from_config_and_request_applies_overrides_and_normalizes() {
        let cfg = DownloadConfig {
            max_connections: 8,
            min_segment_size: 65_536,
            use_part_file: false,
            http_version: HttpVersionPref::Auto,
            h2_max_tcp_connections: None,
            ..Default::default()
        };
        let req = DownloadRequest::to_file("https://example.test/a.bin", "/tmp/a.bin")
            .unwrap()
            .with_max_connections(0)
            .with_min_segment_size(5000)
            .with_part_file(true)
            .with_http_version(HttpVersionPref::Http3)
            .with_h2_max_tcp_connections(0);

        let merged = PureDownloadConfig::from_config_and_request(&cfg, &req);
        assert_eq!(merged.max_connections, 1);
        assert_eq!(merged.min_segment_size, 8192);
        assert!(merged.use_part_file);
        assert_eq!(merged.http_version, HttpVersionPref::Http3);
        assert_eq!(merged.h2_max_tcp_connections, Some(1));
    }
}
