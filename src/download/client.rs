//! 下载器顶层客户端单例 `Client<C, D, T>`。
//!
//! 不持有任何 `compio::runtime::Runtime`，也不在内部调用 `spawn`：
//! 构造客户端时直接返回 `(Client, impl Future<Output = ()> + 'static)`，
//! 由调用方通过 `join`、`FuturesUnordered` 或自定义执行器驱动后台集中写入协程；
//! 当需要将写入协程与下载任务放入同一迭代器或集合时，使用 [`EitherFuture`] 静态分发枚举替代 `dyn Future`。

use std::cell::{RefCell, UnsafeCell};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use http::{HeaderValue, Uri};
use slab::Slab;

use crate::download::download_stream::{OutputTarget, execute_download_task};
use crate::download::error::DownloadError;
use crate::download::interface::{
    ErrorHook, MutErrorHook, MutProgressHook, NoopErrorHook, NoopProgressHook, ProgressHook,
};
use crate::download::result::{DownloadReport, TaskFailure, TaskUninitedError};
use crate::download::schedule::ALIGN;
use crate::download::task::Task;
use crate::headers_dsl::{CaseHeaderName, HeaderPlan};
use crate::page_alloc::{DEFAULT_BUFFER_SIZE, MemPool, PAGE_SIZE, align_up_4k};
use crate::transport::header_praser::PackedTaskMeta;
use crate::transport::interface::{
    CookieJar, DNS, DefaultConnector, HttpStream, HttpVersionPref, MemoryCookieJar,
    StreamTransport, SystemDns, TransportProvider,
};
use crate::transport::tls::TlsConfig;
use crate::utils::future::{EitherFuture, JoinWithCleanup, merge_writer_and_futures};
use crate::write_client::handle_client::{
    DEFAULT_MAX_BUFFERED_SIZE, DEFAULT_SUGGEST_FLUSH_SIZE, WriterCore,
};
use crate::write_client::write_executer::execute_forever;

/// 下载器运行参数配置。
#[derive(Debug, Clone)]
pub struct DownloadConfig {
    /// 单任务最大并发分段流数量（默认 `8`）
    pub max_connections: usize,
    /// 池化单块缓冲区大小（字节，自动向上对齐到 4KB 整数倍，默认 `64KB`）
    pub buffer_size: usize,
    /// 启动时预分配到内存池的缓冲区数量（默认 `16`）
    pub pool_initial_buffers: usize,
    /// 单写入句柄触发后台向量化刷盘的积压阈值（默认 `1MB`）
    pub suggest_flush_size: usize,
    /// 集中写入缓冲区的全局总积压软上限（默认 `16MB`；写端先推入再按需挂起，后台写盘降回上限以下后唤醒）
    pub max_buffered_size: usize,
    /// 最小分段大小（字节，自动向上对齐到 4KB，默认 `64KB`）
    pub min_segment_size: u64,
    /// 最大 HTTP 重定向跳转次数（默认 `10`）
    pub max_redirects: usize,
    /// 单分段失败最大重试次数（默认 `3`）
    pub max_retries: usize,
    /// 可选自定义 `User-Agent`（显式设置为 `Some(...)` 时强制覆盖自定义请求头中的 `User-Agent`；为 `None` 时允许自定义 `User-Agent`，均未指定则使用默认 `dtool/<version>`）
    pub user_agent: Option<String>,
    /// 客户端级默认自定义请求头蓝图（支持 H1/H2/H3 线序控制、伪头顺序、H11 大小写保留与协议过滤；
    /// 同任务同名自定义头会覆盖此处默认头，内置协议与分段头始终强制覆盖）
    pub default_headers: HeaderPlan,
    /// 单次连接建立（含 DNS 与响应头读取）超时时间（默认 `30s`，`None` 或 `0` 表示不限制）
    pub connect_timeout: Option<Duration>,
    /// 响应体单次网络读取空闲超时时间（默认 `30s`，`None` 或 `0` 表示不限制）
    pub read_timeout: Option<Duration>,
    /// 单分段失败后指数退避的初始等待时长（默认 `200ms`，指数退避上限 `5s`）
    pub retry_initial_backoff: Duration,
    /// 是否先写入 `<output>.dtool.part` 临时文件并在完成后原子重命名为目标文件（默认 `false`）
    pub use_part_file: bool,
    /// HTTP 协议版本协商偏好（默认 `Auto`：`https://` 优先 ALPN 协商 `h2`，不支持则回退 `http/1.1`）
    pub http_version: HttpVersionPref,
    /// 单任务 HTTP/2 同源最大并发 TCP 连接数
    ///
    /// - `None`（默认）：单连接多路复用，仅在触达对端 `SETTINGS_MAX_CONCURRENT_STREAMS` 时按需自动扩容；
    /// - `Some(n)`（自动下限为 `1`）：最多建立 `n` 条同源 HTTP/2 TCP 连接；当活跃连接均有在途流且总数未达 `n` 时
    ///   主动新建 TCP 连接以获取多条独立拥塞窗口，达到上限后按最少活跃流均衡复用（全满时等待流槽释放，绝不突破上限）。
    pub h2_max_tcp_connections: Option<usize>,
    /// TLS 安全验证与根证书配置（默认基于 `quiche` 内置 BoringSSL 与系统根证书库）
    pub tls: TlsConfig,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            max_connections: 8,
            buffer_size: DEFAULT_BUFFER_SIZE,
            pool_initial_buffers: 16,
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
            tls: TlsConfig::default(),
        }
    }
}

impl DownloadConfig {
    /// 规范化配置参数，确保所有尺寸满足 4KB 对齐与最小下界要求。
    pub(crate) fn normalized(&self) -> Self {
        Self {
            max_connections: self.max_connections.max(1),
            buffer_size: align_up_4k(self.buffer_size.max(PAGE_SIZE)),
            pool_initial_buffers: self.pool_initial_buffers,
            suggest_flush_size: self.suggest_flush_size.max(PAGE_SIZE),
            max_buffered_size: self.max_buffered_size.max(PAGE_SIZE),
            min_segment_size: (self.min_segment_size.max(ALIGN)).div_ceil(ALIGN) * ALIGN,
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
            tls: self.tls.clone(),
        }
    }

    /// 追加单个客户端默认自定义请求头（接受 [`http::HeaderName`] 或保留 H11 大小写的 [`CaseHeaderName`]）。
    pub fn with_header(mut self, name: impl Into<CaseHeaderName>, value: HeaderValue) -> Self {
        self.default_headers.push_header(name, value);
        self
    }

    /// 设置/合并客户端级默认声明式请求头蓝图 [`HeaderPlan`]。
    ///
    /// 内置协议与分段头（`Host`/`:authority`、`Connection`/逐跳头、`Range`、`If-Range`）、
    /// 非空 `CookieJar` 的 `Cookie` 以及显式配置的 `user_agent` 将在发送时强制覆盖同名自定义头，
    /// 并严格遵循蓝图中对应 [`crate::InnerHeader`] 槽位的线序与大小写配置。
    pub fn with_headers(mut self, headers: HeaderPlan) -> Self {
        self.default_headers = headers.merge_defaults(&self.default_headers);
        self
    }
}

/// 单次下载任务的请求参数构建器。
#[derive(Debug, Clone)]
pub struct DownloadRequest {
    /// 持久化任务元数据（包含 URL、自定义头与可选断点信息）
    pub packed: PackedTaskMeta,
    /// 输出目标（精确文件路径或输出目录）
    pub output: OutputTarget,
    /// 可选覆盖客户端默认的最大并发流数量
    pub max_connections_override: Option<usize>,
    /// 可选覆盖最小分段大小
    pub min_segment_size_override: Option<u64>,
    /// 可选覆盖是否启用 `.dtool.part` 临时文件原子落盘
    pub use_part_file_override: Option<bool>,
    /// 可选覆盖 HTTP 协议版本偏好（`Auto` / `Http11` / `Http2` / `Http3` / `Http3Only`）
    pub http_version_override: Option<HttpVersionPref>,
    /// 可选覆盖单任务 HTTP/2 同源最大并发 TCP 连接数
    pub h2_max_tcp_connections_override: Option<usize>,
    /// 可选覆盖本次请求的 TLS 配置
    pub tls_override: Option<TlsConfig>,
}

impl DownloadRequest {
    /// 创建一个下载到指定文件路径的请求。
    pub fn to_file(url: &str, path: impl Into<PathBuf>) -> Result<Self, DownloadError> {
        let uri: Uri = url.parse().map_err(|e: http::uri::InvalidUri| {
            DownloadError::InvalidUrl(url.to_string(), e.to_string())
        })?;
        Ok(Self {
            packed: PackedTaskMeta::new(uri),
            output: OutputTarget::File(path.into()),
            max_connections_override: None,
            min_segment_size_override: None,
            use_part_file_override: None,
            http_version_override: None,
            h2_max_tcp_connections_override: None,
            tls_override: None,
        })
    }

    /// 创建一个下载到指定目录（自动推导安全文件名）的请求。
    pub fn to_dir(url: &str, dir: impl Into<PathBuf>) -> Result<Self, DownloadError> {
        let uri: Uri = url.parse().map_err(|e: http::uri::InvalidUri| {
            DownloadError::InvalidUrl(url.to_string(), e.to_string())
        })?;
        Ok(Self {
            packed: PackedTaskMeta::new(uri),
            output: OutputTarget::Dir(dir.into()),
            max_connections_override: None,
            min_segment_size_override: None,
            use_part_file_override: None,
            http_version_override: None,
            h2_max_tcp_connections_override: None,
            tls_override: None,
        })
    }

    /// 从已有持久化断点 [`PackedTaskMeta`] 恢复下载到指定路径。
    pub fn from_checkpoint(packed: PackedTaskMeta, path: impl Into<PathBuf>) -> Self {
        Self {
            packed,
            output: OutputTarget::File(path.into()),
            max_connections_override: None,
            min_segment_size_override: None,
            use_part_file_override: None,
            http_version_override: None,
            h2_max_tcp_connections_override: None,
            tls_override: None,
        }
    }

    /// 追加单个自定义请求头（接受 [`http::HeaderName`] 或保留 H11 大小写的 [`CaseHeaderName`]；内置协议与分段头始终强制覆盖）。
    pub fn with_header(mut self, name: impl Into<CaseHeaderName>, value: HeaderValue) -> Self {
        self.packed.custom_headers.push_header(name, value);
        self
    }

    /// 设置/合并本次任务的声明式请求头蓝图 [`HeaderPlan`]（内置协议与分段头始终强制覆盖）。
    pub fn with_headers(mut self, headers: HeaderPlan) -> Self {
        self.packed.custom_headers = headers.merge_defaults(&self.packed.custom_headers);
        self
    }

    /// 覆盖本次任务的最大并发连接/流数量。
    pub fn with_max_connections(mut self, n: usize) -> Self {
        self.max_connections_override = Some(n.max(1));
        self
    }

    /// 覆盖本次任务的最小分段大小（自动 4KB 对齐）。
    pub fn with_min_segment_size(mut self, bytes: u64) -> Self {
        self.min_segment_size_override = Some(bytes);
        self
    }

    /// 覆盖本次任务是否使用 `.dtool.part` 临时文件并在完成后原子重命名。
    pub fn with_part_file(mut self, enabled: bool) -> Self {
        self.use_part_file_override = Some(enabled);
        self
    }

    /// 覆盖本次任务偏好的 HTTP 协议版本（H1 / H2 / H3 / Auto）。
    pub fn with_http_version(mut self, pref: HttpVersionPref) -> Self {
        self.http_version_override = Some(pref);
        self
    }

    /// 覆盖本次任务 HTTP/2 同源最大并发 TCP 连接数（自动下限为 `1`）。
    pub fn with_h2_max_tcp_connections(mut self, n: usize) -> Self {
        self.h2_max_tcp_connections_override = Some(n.max(1));
        self
    }

    /// 覆盖本次任务的 TLS 配置（自定义 CA / 证书校验开关）。
    pub fn with_tls_config(mut self, tls: TlsConfig) -> Self {
        self.tls_override = Some(tls);
        self
    }
}

/// 客户端内部共享核心状态（由 [`Client`] 与后台集中写入协程共同通过单个 `Rc<ClientInner<C, D, T>>` 持有）。
pub(crate) struct ClientInner<C, D, T> {
    pub(crate) cookie_jar: UnsafeCell<C>,
    pub(crate) dns: D,
    pub(crate) connector: T,
    pub(crate) task_client: UnsafeCell<Slab<Task>>,
    pub(crate) mem_pool: UnsafeCell<MemPool>,
    pub(crate) writer: WriterCore,
    pub(crate) config: DownloadConfig,
}

/// 单线程无锁多流下载客户端单例（无内置 Runtime，不调用 `spawn`）。
///
/// 内部仅通过单个 `Rc<ClientInner<C, D, T>>` 与后台集中写入协程共享内存池、写入队列与任务注册表。
/// 默认使用 [`DefaultConnector`]（内置 BoringSSL TLS + 自研 HTTP/2 + `quiche` HTTP/3 + HTTP/1.1）。
pub struct Client<C, D, T> {
    inner: Rc<ClientInner<C, D, T>>,
}

impl Client<MemoryCookieJar, SystemDns, DefaultConnector> {
    /// 使用默认组件（`MemoryCookieJar` + `SystemDns` + `DefaultConnector`）与默认配置创建客户端，
    /// 并返回需并发驱动的集中式写入协程 `Future`。
    pub fn with_defaults() -> (Self, impl Future<Output = ()> + 'static) {
        Self::with_config(DownloadConfig::default())
    }

    /// 使用默认全协议网络组件与自定义 [`DownloadConfig`] 创建客户端，
    /// 并返回需并发驱动的集中式写入协程 `Future`。
    pub fn with_config(config: DownloadConfig) -> (Self, impl Future<Output = ()> + 'static) {
        Self::with_transport(
            SystemDns,
            DefaultConnector::new(),
            MemoryCookieJar::new(),
            config,
        )
    }
}

impl<C, D, H> Client<C, D, StreamTransport<H>>
where
    C: CookieJar + 'static,
    D: DNS + 'static,
    H: HttpStream + 'static,
{
    /// 兼容入口：使用外部注入的 `DNS`、自定义 [`HttpStream`] 与 `CookieJar` 创建默认配置客户端。
    pub fn new(dns: D, connector: H, cookie_jar: C) -> (Self, impl Future<Output = ()> + 'static) {
        Self::new_with_config(dns, connector, cookie_jar, DownloadConfig::default())
    }

    /// 兼容入口：使用外部注入 [`HttpStream`] 与完整 [`DownloadConfig`] 创建客户端。
    pub fn new_with_config(
        dns: D,
        connector: H,
        cookie_jar: C,
        config: DownloadConfig,
    ) -> (Self, impl Future<Output = ()> + 'static) {
        Self::with_transport(dns, StreamTransport(connector), cookie_jar, config)
    }
}

impl<C, D, T> Client<C, D, T>
where
    C: CookieJar + 'static,
    D: DNS + 'static,
    T: TransportProvider + 'static,
{
    /// 使用外部注入的多协议 [`TransportProvider`]、`DNS`、`CookieJar` 与 [`DownloadConfig`] 创建客户端，
    /// 直接返回后台集中向量化写入协程 `Future` 替代 `spawn`。
    pub fn with_transport(
        dns: D,
        connector: T,
        cookie_jar: C,
        config: DownloadConfig,
    ) -> (Self, impl Future<Output = ()> + 'static) {
        let config = config.normalized();

        let inner = Rc::new(ClientInner {
            cookie_jar: UnsafeCell::new(cookie_jar),
            dns,
            connector,
            task_client: UnsafeCell::new(Slab::new()),
            mem_pool: UnsafeCell::new(MemPool::new_with_capacity(
                config.pool_initial_buffers,
                config.buffer_size,
            )),
            writer: WriterCore::new(config.suggest_flush_size, config.max_buffered_size),
            config,
        });

        let writer_fut = execute_forever(Rc::clone(&inner));
        (Self { inner }, writer_fut)
    }

    /// 获取当前生效的下载配置。
    pub fn config(&self) -> &DownloadConfig {
        &self.inner.config
    }

    /// 查看当前内存池空闲缓冲区数量（供监控与测试校验无缓冲区泄漏）。
    pub fn pool_idle_buffers(&self) -> usize {
        // SAFETY: 同步方法调用时无正在运行的并发协程持有 `mem_pool` 可变借用。
        unsafe { (&*self.inner.mem_pool.get()).idle_count() }
    }

    /// 查看当前内存池空闲 4KB 地址对齐页数量（供 Direct I/O 零拷贝路径监控与泄漏校验）。
    pub fn pool_aligned_idle_pages(&self) -> usize {
        // SAFETY: 同步方法调用时无正在运行的并发协程持有 `mem_pool` 可变借用。
        unsafe { (&*self.inner.mem_pool.get()).aligned_idle_count() }
    }

    /// 查看当前 `Slab<Task>` 中正在执行的活跃任务数量。
    pub fn active_task_count(&self) -> usize {
        // SAFETY: 单线程同步只读查询任务注册表长度。
        unsafe { (&*self.inner.task_client.get()).len() }
    }

    /// 通知集中式写入执行协程在刷完已入队批次后优雅退出。
    pub fn shutdown(&self) {
        // SAFETY: 单线程同步置位关闭标志并唤醒写入协程，不跨 `.await` 持有借用。
        unsafe { (&mut *self.inner.writer.channel.get()).request_shutdown() };
    }

    /// 将集中式写入协程与指定下载逻辑合并为单一 `Future`（无需 `spawn`）。
    pub fn run_with_writer<'a, W, F, Out>(&'a self, writer_fut: W, task: F) -> impl Future<Output = Out> + 'a
    where
        W: Future<Output = ()> + 'a,
        F: Future<Output = Out> + 'a,
    {
        let channel = &self.inner.writer.channel;
        JoinWithCleanup::new(writer_fut, task, move || {
            // SAFETY: 单线程同步通知集中式写入协程刷盘退出。
            unsafe { (&mut *channel.get()).request_shutdown() };
        })
    }

    /// 便捷异步入口：下载 `url` 并保存至指定文件路径 `path`。
    pub async fn download_to_path(
        &self,
        url: &str,
        path: impl AsRef<Path>,
    ) -> Result<DownloadReport, DownloadError> {
        let req = DownloadRequest::to_file(url, path.as_ref().to_path_buf())?;
        self.download_request(req)
            .await
            .map_err(TaskFailure::into_download_error)
    }

    /// 便捷异步入口：携带声明式 [`HeaderPlan`] 自定义请求头下载 `url` 并保存至指定文件路径 `path`。
    ///
    /// 内置协议与分段头（`Host`/`:authority`、`Connection`/逐跳头、`Range`、`If-Range`）、
    /// 非空 `CookieJar` 的 `Cookie` 以及显式配置的 `user_agent` 将强制覆盖同名自定义头，
    /// 并遵循 [`HeaderPlan`] 中的伪头部顺序、槽位线序与 HTTP/1.1 原始大小写设置。
    pub fn download_to_path_with_headers(
        &self,
        url: &str,
        path: impl AsRef<Path>,
        headers: HeaderPlan,
    ) -> impl Future<Output = Result<DownloadReport, DownloadError>> + '_ {
        let req_res =
            DownloadRequest::to_file(url, path.as_ref().to_path_buf()).map(|r| r.with_headers(headers));
        async move {
            let req = req_res?;
            self.download_request(req)
                .await
                .map_err(TaskFailure::into_download_error)
        }
    }

    /// 异步执行完整的 [`DownloadRequest`]（使用默认空操作钩子）。
    pub async fn download_request(
        &self,
        req: DownloadRequest,
    ) -> Result<DownloadReport, TaskFailure> {
        let hook = RefCell::new(NoopErrorHook);
        let prog = RefCell::new(NoopProgressHook);
        self.download_request_with_shared_hooks(req, &hook, &prog)
            .await
    }

    /// 异步执行 [`DownloadRequest`] 并附加声明式 [`HeaderPlan`] 自定义请求头（使用默认空操作钩子）。
    ///
    /// 内置协议与分段头始终强制覆盖，并保留 [`HeaderPlan`] 中定义的协议线序与伪头部顺序。
    pub fn download_request_with_headers(
        &self,
        req: DownloadRequest,
        headers: HeaderPlan,
    ) -> impl Future<Output = Result<DownloadReport, TaskFailure>> + '_ {
        let req = req.with_headers(headers);
        self.download_request(req)
    }

    /// 异步执行 [`DownloadRequest`] 并通过自定义 `hook` 收集内部非致命事件（如嗅探回退、H3 回退、单段重试）。
    pub async fn download_request_with_hook<E>(
        &self,
        req: DownloadRequest,
        hook: &mut E,
    ) -> Result<DownloadReport, TaskFailure>
    where
        E: ErrorHook<DownloadError>,
    {
        let mut progress = NoopProgressHook;
        self.download_request_with_hooks(req, hook, &mut progress)
            .await
    }

    /// 异步执行 [`DownloadRequest`] 并实时回调 `error_hook` 与 `progress_hook`。
    pub async fn download_request_with_hooks<E, P>(
        &self,
        req: DownloadRequest,
        error_hook: &mut E,
        progress_hook: &mut P,
    ) -> Result<DownloadReport, TaskFailure>
    where
        E: ErrorHook<DownloadError>,
        P: ProgressHook,
    {
        let err_cell = RefCell::new(MutErrorHook(error_hook));
        let prog_cell = RefCell::new(MutProgressHook(progress_hook));
        self.download_request_with_shared_hooks(req, &err_cell, &prog_cell)
            .await
    }

    /// 异步执行 [`DownloadRequest`] 并注入可在多任务间安全共享的栈借用 `ErrorHook` 与 `ProgressHook`。
    pub async fn download_request_with_shared_hooks<E, P>(
        &self,
        req: DownloadRequest,
        error_hook: &RefCell<E>,
        progress_hook: &RefCell<P>,
    ) -> Result<DownloadReport, TaskFailure>
    where
        E: ErrorHook<DownloadError>,
        P: ProgressHook,
    {
        if req.packed.raw_url.host().is_none() {
            return Err(TaskUninitedError::from(DownloadError::InvalidUrl(
                req.packed.raw_url.to_string(),
                "URL 缺少主机名".to_string(),
            ))
            .into());
        }

        let mut cfg = self.inner.config.clone();
        if let Some(n) = req.max_connections_override {
            cfg.max_connections = n.max(1);
        }
        if let Some(min_seg) = req.min_segment_size_override {
            cfg.min_segment_size = min_seg;
        }
        if let Some(use_part) = req.use_part_file_override {
            cfg.use_part_file = use_part;
        }
        if let Some(pref) = req.http_version_override {
            cfg.http_version = pref;
        }
        if let Some(h2_max) = req.h2_max_tcp_connections_override {
            cfg.h2_max_tcp_connections = Some(h2_max.max(1));
        }
        if let Some(tls) = req.tls_override {
            cfg.tls = tls;
        }
        let cfg = cfg.normalized();
        let mut packed = req.packed;
        if !cfg.default_headers.is_empty() {
            packed.custom_headers = packed.custom_headers.merge_defaults(&cfg.default_headers);
        }

        execute_download_task(
            &self.inner,
            error_hook,
            progress_hook,
            &cfg,
            packed,
            req.output,
        )
        .await
    }

    /// 将一组 [`DownloadRequest`] 惰性映射为同构下载任务 `Future` 迭代器（零 `spawn`）。
    pub fn download_futures<'a, I>(
        &'a self,
        requests: I,
    ) -> impl Iterator<Item = impl Future<Output = Result<DownloadReport, TaskFailure>> + 'a> + 'a
    where
        I: IntoIterator<Item = DownloadRequest>,
        I::IntoIter: 'a,
    {
        requests
            .into_iter()
            .map(move |req| self.download_request(req))
    }

    /// 将后台写入协程与一组 [`DownloadRequest`] 组合为同构 `Future` 迭代器
    /// （元素为 [`EitherFuture`] 枚举，零 `dyn Future`、零 `spawn`）。
    pub fn download_futures_with_writer<'a, W, I>(
        &'a self,
        writer_fut: W,
        requests: I,
    ) -> impl Iterator<
        Item = EitherFuture<W, impl Future<Output = Result<DownloadReport, TaskFailure>> + 'a>,
    > + 'a
    where
        W: Future<Output = ()> + 'a,
        I: IntoIterator<Item = DownloadRequest>,
        I::IntoIter: 'a,
    {
        merge_writer_and_futures(writer_fut, self.download_futures(requests))
    }
}

impl<C, D, T> Drop for Client<C, D, T> {
    fn drop(&mut self) {
        // SAFETY: 客户端句柄销毁时同步通知持有 `Rc<ClientInner>` 的集中式写入协程退出。
        unsafe { (&mut *self.inner.writer.channel.get()).request_shutdown() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_future_sizes_stay_bounded() {
        let (client, writer_fut) = Client::with_defaults();
        let req = DownloadRequest::to_file("https://127.0.0.1:443/a.bin", "a.bin").unwrap();
        let dl_fut = client.download_request(req);
        let custom = HeaderPlan::builder()
            .slot(crate::headers_dsl::dsl::custom("X-Test", "1"))
            .build();
        let dl_hdr_fut = client.download_to_path_with_headers(
            "https://127.0.0.1:443/a.bin",
            "a.bin",
            custom,
        );
        let writer_sz = std::mem::size_of_val(&writer_fut);
        let dl_sz = std::mem::size_of_val(&dl_fut);
        let dl_hdr_sz = std::mem::size_of_val(&dl_hdr_fut);
        assert!(
            writer_sz <= 2048,
            "writer_fut 过大 ({writer_sz} B)，可能加剧 Windows debug 栈压力"
        );
        assert!(
            dl_sz <= 4096,
            "download_request future 过大 ({dl_sz} B)，请检查是否在热/顶层 Future 中内联了大型状态机"
        );
        assert!(
            dl_hdr_sz <= 4096,
            "download_to_path_with_headers future 过大 ({dl_hdr_sz} B)"
        );
        drop(dl_hdr_fut);
        #[cfg(feature = "cli")]
        {
            use clap::Parser;
            let cli_args =
                crate::cil::CliArgs::try_parse_from(["dtool", "https://127.0.0.1:443/a.bin"])
                    .unwrap();
            let cli_fut = crate::cil::run_cli(cli_args);
            let cli_sz = std::mem::size_of_val(&cli_fut);
            assert!(
                cli_sz <= 8192,
                "run_cli future 过大 ({cli_sz} B)，可能在 Windows 默认 1 MiB 主线程栈上溢出"
            );
            drop(cli_fut);
        }
        drop(dl_fut);
        drop(writer_fut);
    }
}
