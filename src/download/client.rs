//! 下载器顶层客户端单例 `Client<C, D, H>`。
//!
//! 持有单线程 `compio::runtime::Runtime`、全局复用的 [`MemPool`]、集中式写入管理器
//! [`HandleClient`]/[`WriteChannel`] 以及外部注入的 `CookieJar`、`DNS` 与 `HttpStream`。

use std::cell::UnsafeCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use compio::driver::AsRawFd;
use compio::runtime::{JoinHandle, Runtime};
use http::{HeaderName, HeaderValue, Uri};
use slab::Slab;

use crate::download::download_stream::{OutputTarget, SharedRuntime, execute_download_task};
use crate::download::error::DownloadError;
use crate::download::interface::{
    DownloadProgress, ErrorHook, NoopErrorHook, NoopProgressHook, ProgressHook,
};
use crate::download::result::{DownloadReport, TaskFailure, TaskUninitedError};
use crate::download::schedule::ALIGN;
use crate::download::task::Task;
use crate::page_alloc::{DEFAULT_BUFFER_SIZE, MemPool, PAGE_SIZE, align_up_4k};
use crate::transport::header_praser::PackedTaskMeta;
use crate::transport::interface::{CookieJar, DNS, HttpStream, MemoryCookieJar, SystemDns, TcpConnector};
use crate::write_client::handle_client::{DEFAULT_SUGGEST_FLUSH_SIZE, WriteChannel, WriterCore};
use crate::write_client::write_executer::execute_forever;

/// 下载器运行参数配置。
#[derive(Debug, Clone)]
pub struct DownloadConfig {
    /// 单任务最大并发分段连接数（默认 `8`）
    pub max_connections: usize,
    /// 池化单块缓冲区大小（字节，自动向上对齐到 4KB 整数倍，默认 `64KB`）
    pub buffer_size: usize,
    /// 启动时预分配到内存池的缓冲区数量（默认 `16`）
    pub pool_initial_buffers: usize,
    /// 单写入句柄触发后台向量化刷盘的积压阈值（默认 `1MB`）
    pub suggest_flush_size: usize,
    /// 最小分段大小（字节，自动向上对齐到 4KB，默认 `64KB`）
    pub min_segment_size: u64,
    /// 最大 HTTP 重定向跳转次数（默认 `10`）
    pub max_redirects: usize,
    /// 单分段失败最大重试次数（默认 `3`）
    pub max_retries: usize,
    /// 可选自定义 `User-Agent`
    pub user_agent: Option<String>,
    /// 单次连接建立（含 DNS 与响应头读取）超时时间（默认 `30s`，`None` 或 `0` 表示不限制）
    pub connect_timeout: Option<Duration>,
    /// 响应体单次网络读取空闲超时时间（默认 `30s`，`None` 或 `0` 表示不限制）
    pub read_timeout: Option<Duration>,
    /// 单分段失败后指数退避的初始等待时长（默认 `200ms`，指数退避上限 `5s`）
    pub retry_initial_backoff: Duration,
    /// 是否先写入 `<output>.dtool.part` 临时文件并在完成后原子重命名为目标文件（默认 `false`）
    pub use_part_file: bool,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            max_connections: 8,
            buffer_size: DEFAULT_BUFFER_SIZE,
            pool_initial_buffers: 16,
            suggest_flush_size: DEFAULT_SUGGEST_FLUSH_SIZE,
            min_segment_size: 64 * 1024,
            max_redirects: 10,
            max_retries: 3,
            user_agent: None,
            connect_timeout: Some(Duration::from_secs(30)),
            read_timeout: Some(Duration::from_secs(30)),
            retry_initial_backoff: Duration::from_millis(200),
            use_part_file: false,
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
            min_segment_size: (self.min_segment_size.max(ALIGN)).div_ceil(ALIGN) * ALIGN,
            max_redirects: self.max_redirects,
            max_retries: self.max_retries,
            user_agent: self.user_agent.clone(),
            connect_timeout: self.connect_timeout.filter(|d| !d.is_zero()),
            read_timeout: self.read_timeout.filter(|d| !d.is_zero()),
            retry_initial_backoff: self.retry_initial_backoff,
            use_part_file: self.use_part_file,
        }
    }
}

/// 单次下载任务的请求参数构建器。
#[derive(Debug, Clone)]
pub struct DownloadRequest {
    /// 持久化任务元数据（包含 URL、自定义头与可选断点信息）
    pub packed: PackedTaskMeta,
    /// 输出目标（精确文件路径或输出目录）
    pub output: OutputTarget,
    /// 可选覆盖客户端默认的最大并发连接数
    pub max_connections_override: Option<usize>,
    /// 可选覆盖最小分段大小
    pub min_segment_size_override: Option<u64>,
    /// 可选覆盖是否启用 `.dtool.part` 临时文件原子落盘
    pub use_part_file_override: Option<bool>,
}

impl DownloadRequest {
    /// 创建一个下载到指定文件路径的请求。
    pub fn to_file(url: &str, path: impl Into<PathBuf>) -> Result<Self, DownloadError> {
        let uri: Uri = url
            .parse()
            .map_err(|e: http::uri::InvalidUri| DownloadError::InvalidUrl(url.to_string(), e.to_string()))?;
        Ok(Self {
            packed: PackedTaskMeta::new(uri),
            output: OutputTarget::File(path.into()),
            max_connections_override: None,
            min_segment_size_override: None,
            use_part_file_override: None,
        })
    }

    /// 创建一个下载到指定目录（自动推导安全文件名）的请求。
    pub fn to_dir(url: &str, dir: impl Into<PathBuf>) -> Result<Self, DownloadError> {
        let uri: Uri = url
            .parse()
            .map_err(|e: http::uri::InvalidUri| DownloadError::InvalidUrl(url.to_string(), e.to_string()))?;
        Ok(Self {
            packed: PackedTaskMeta::new(uri),
            output: OutputTarget::Dir(dir.into()),
            max_connections_override: None,
            min_segment_size_override: None,
            use_part_file_override: None,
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
        }
    }

    /// 追加单个自定义请求头。
    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.packed.custom_headers.push((name, value));
        self
    }

    /// 批量设置自定义请求头。
    pub fn with_headers(mut self, headers: Vec<(HeaderName, HeaderValue)>) -> Self {
        self.packed.custom_headers.extend(headers);
        self
    }

    /// 覆盖本次任务的最大并发连接数。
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
}

/// 单线程完成式多流下载客户端单例。
pub struct Client<C, D, H> {
    cookie_jar: UnsafeCell<C>,
    dns: D,
    connector: H,
    runtime: Runtime,
    task_client: UnsafeCell<Slab<Task>>,
    mem_pool: Rc<UnsafeCell<MemPool>>,
    writer: Rc<WriterCore>,
    writer_handle: Option<JoinHandle<()>>,
    config: DownloadConfig,
}

/// 零分配栈借用错误钩子适配器（避免与闭包 blanket impl 冲突）。
struct MutErrorHook<'a, E>(&'a mut E);

impl<E: ErrorHook<DownloadError>> ErrorHook<DownloadError> for MutErrorHook<'_, E> {
    fn record_inner_error(&mut self, error: DownloadError) {
        self.0.record_inner_error(error);
    }
}

/// 零分配栈借用进度钩子适配器（避免与 `impl<F: FnMut(DownloadProgress)> ProgressHook for F` 冲突）。
struct MutProgressHook<'a, P>(&'a mut P);

impl<P: ProgressHook> ProgressHook for MutProgressHook<'_, P> {
    fn on_progress(&mut self, progress: DownloadProgress) {
        self.0.on_progress(progress);
    }
}

/// 跨 Runtime 调用 `download_request_async*` 时，确保异常取消（Drop）也能通知局部写入协程退出。
struct LocalWriterShutdownGuard<'a> {
    channel: &'a UnsafeCell<WriteChannel>,
    done: bool,
}

impl<'a> LocalWriterShutdownGuard<'a> {
    fn new(channel: &'a UnsafeCell<WriteChannel>) -> Self {
        Self {
            channel,
            done: false,
        }
    }

    fn disarm(&mut self) {
        self.done = true;
    }
}

impl Drop for LocalWriterShutdownGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            // SAFETY: 单线程下通知局部写入协程退出。
            unsafe { (&mut *self.channel.get()).request_shutdown() };
        }
    }
}

impl Client<MemoryCookieJar, SystemDns, TcpConnector> {
    /// 使用默认组件（`MemoryCookieJar` + `SystemDns` + `TcpConnector`）与默认配置创建客户端。
    pub fn with_defaults() -> io::Result<Self> {
        Self::with_config(DownloadConfig::default())
    }

    /// 使用默认网络组件与自定义 [`DownloadConfig`] 创建客户端。
    pub fn with_config(config: DownloadConfig) -> io::Result<Self> {
        Self::new_with_config(SystemDns, TcpConnector, MemoryCookieJar::new(), config)
    }
}

impl<C, D, H> Client<C, D, H>
where
    C: CookieJar + 'static,
    D: DNS + 'static,
    H: HttpStream + 'static,
{
    /// 使用外部注入的 `DNS`、`HttpStream` 与 `CookieJar` 创建默认配置客户端。
    pub fn new(dns: D, connector: H, cookie_jar: C) -> io::Result<Self> {
        Self::new_with_config(dns, connector, cookie_jar, DownloadConfig::default())
    }

    /// 使用外部注入组件与完整 [`DownloadConfig`] 创建客户端，并立即启动后台集中写入协程。
    pub fn new_with_config(
        dns: D,
        connector: H,
        cookie_jar: C,
        config: DownloadConfig,
    ) -> io::Result<Self> {
        let config = config.normalized();
        let runtime = Runtime::new()?;

        let mem_pool = Rc::new(UnsafeCell::new(MemPool::new_with_capacity(
            config.pool_initial_buffers,
            config.buffer_size,
        )));
        let writer = Rc::new(WriterCore::new(config.suggest_flush_size));

        // 在客户端专属 `compio` 运行时中拉起后台集中向量化写入协程
        let writer_handle = runtime.spawn(execute_forever(
            Rc::clone(&writer),
            Rc::clone(&mem_pool),
        ));

        Ok(Self {
            cookie_jar: UnsafeCell::new(cookie_jar),
            dns,
            connector,
            runtime,
            task_client: UnsafeCell::new(Slab::new()),
            mem_pool,
            writer,
            writer_handle: Some(writer_handle),
            config,
        })
    }

    /// 获取当前生效的下载配置。
    pub fn config(&self) -> &DownloadConfig {
        &self.config
    }

    /// 获取客户端内置的 `compio::runtime::Runtime` 引用（便于并发驱动多个异步下载任务）。
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// 查看当前内存池空闲缓冲区数量（供监控与测试校验无缓冲区泄漏）。
    pub fn pool_idle_buffers(&self) -> usize {
        // SAFETY: 同步方法调用时无正在运行的并发协程持有 `mem_pool` 可变借用。
        unsafe { (&*self.mem_pool.get()).idle_count() }
    }

    /// 查看当前 `Slab<Task>` 中正在执行的活跃任务数量。
    pub fn active_task_count(&self) -> usize {
        // SAFETY: 单线程同步只读查询任务注册表长度。
        unsafe { (&*self.task_client.get()).len() }
    }

    /// 便捷同步入口：下载 `url` 并保存至指定文件路径 `path`。
    pub fn download_to_path(
        &self,
        url: &str,
        path: impl AsRef<Path>,
    ) -> Result<DownloadReport, DownloadError> {
        let req = DownloadRequest::to_file(url, path.as_ref().to_path_buf())?;
        self.download_request(req)
            .map_err(TaskFailure::into_download_error)
    }

    /// 同步执行完整的 [`DownloadRequest`]（使用默认空操作钩子）。
    pub fn download_request(&self, req: DownloadRequest) -> Result<DownloadReport, TaskFailure> {
        let mut hook = NoopErrorHook;
        let mut progress = NoopProgressHook;
        self.download_request_with_hooks(req, &mut hook, &mut progress)
    }

    /// 同步执行 [`DownloadRequest`] 并通过自定义 `hook` 收集内部非致命事件（如嗅探回退、单段重试）。
    pub fn download_request_with_hook<E>(
        &self,
        req: DownloadRequest,
        hook: &mut E,
    ) -> Result<DownloadReport, TaskFailure>
    where
        E: ErrorHook<DownloadError>,
    {
        let mut progress = NoopProgressHook;
        self.download_request_with_hooks(req, hook, &mut progress)
    }

    /// 同步执行 [`DownloadRequest`] 并实时回调 `error_hook`（内部非致命错误）与 `progress_hook`（下载进度）。
    pub fn download_request_with_hooks<E, P>(
        &self,
        req: DownloadRequest,
        error_hook: &mut E,
        progress_hook: &mut P,
    ) -> Result<DownloadReport, TaskFailure>
    where
        E: ErrorHook<DownloadError>,
        P: ProgressHook,
    {
        let err_cell = UnsafeCell::new(MutErrorHook(error_hook));
        let prog_cell = UnsafeCell::new(MutProgressHook(progress_hook));
        self.runtime.block_on(
            self.download_request_async_with_hooks(req, &err_cell, &prog_cell),
        )
    }

    /// 异步执行 [`DownloadRequest`]（兼容客户端内置 Runtime 及同线程外部独立 `compio` Runtime）。
    pub async fn download_request_async(
        &self,
        req: DownloadRequest,
    ) -> Result<DownloadReport, TaskFailure> {
        let hook = UnsafeCell::new(NoopErrorHook);
        let prog = UnsafeCell::new(NoopProgressHook);
        self.download_request_async_with_hooks(req, &hook, &prog)
            .await
    }

    /// 异步执行 [`DownloadRequest`] 并注入共享 `ErrorHook`。
    pub async fn download_request_async_with_hook<E>(
        &self,
        req: DownloadRequest,
        error_hook: &UnsafeCell<E>,
    ) -> Result<DownloadReport, TaskFailure>
    where
        E: ErrorHook<DownloadError>,
    {
        let prog = UnsafeCell::new(NoopProgressHook);
        self.download_request_async_with_hooks(req, error_hook, &prog)
            .await
    }

    /// 异步执行 [`DownloadRequest`] 并注入共享 `ErrorHook` 与 `ProgressHook`。
    ///
    /// 若调用方位于外部独立的 `compio::runtime::Runtime` 中而非 `self.runtime`，
    /// 将自动在当前活跃 Runtime 上启动局部后台写入协程并在任务结束时优雅回收，避免跨 Runtime 死锁。
    pub async fn download_request_async_with_hooks<E, P>(
        &self,
        req: DownloadRequest,
        error_hook: &UnsafeCell<E>,
        progress_hook: &UnsafeCell<P>,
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

        let mut cfg = self.config.clone();
        if let Some(n) = req.max_connections_override {
            cfg.max_connections = n.max(1);
        }
        if let Some(min_seg) = req.min_segment_size_override {
            cfg.min_segment_size = min_seg;
        }
        if let Some(use_part) = req.use_part_file_override {
            cfg.use_part_file = use_part;
        }
        let cfg = cfg.normalized();

        let same_runtime = Runtime::try_with_current(|cur| {
            cur.as_raw_fd() == self.runtime.as_raw_fd()
        })
        .unwrap_or(false);

        let mut local_writer_core: Option<Rc<WriterCore>> = None;
        let mut local_writer_jh: Option<JoinHandle<()>> = None;
        if !same_runtime {
            let lw = Rc::new(WriterCore::new(cfg.suggest_flush_size));
            let jh = compio::runtime::spawn(execute_forever(
                Rc::clone(&lw),
                Rc::clone(&self.mem_pool),
            ));
            local_writer_core = Some(lw);
            local_writer_jh = Some(jh);
        }

        let writer_ref: &WriterCore = local_writer_core.as_deref().unwrap_or(&self.writer);
        let mut shutdown_guard =
            (!same_runtime).then(|| LocalWriterShutdownGuard::new(&writer_ref.channel));
        let dns_cache = UnsafeCell::new(Vec::new());

        let shared = SharedRuntime {
            mem_pool: &self.mem_pool,
            writer: writer_ref,
            cookie_jar: &self.cookie_jar,
            dns: &self.dns,
            connector: &self.connector,
            error_hook,
            progress_hook,
            dns_cache: &dns_cache,
            config: &cfg,
        };

        let res = execute_download_task(shared, &self.task_client, req.packed, req.output).await;

        if let Some(mut guard) = shutdown_guard.take() {
            guard.disarm();
        }
        if let Some(jh) = local_writer_jh.take() {
            // SAFETY: 单线程通知局部写入协程退出并等待其清理完毕。
            unsafe { (&mut *writer_ref.channel.get()).request_shutdown() };
            let _ = jh.await;
        }

        res
    }

    /// 主动优雅关闭后台写入执行协程。
    pub fn shutdown(&mut self) {
        if let Some(jh) = self.writer_handle.take() {
            // SAFETY: 单线程通知写入协程退出，随后 `block_on` 回收协程句柄。
            unsafe { (&mut *self.writer.channel.get()).request_shutdown() };
            let _ = self.runtime.block_on(jh);
        }
    }
}

impl<C, D, H> Drop for Client<C, D, H> {
    fn drop(&mut self) {
        if let Some(jh) = self.writer_handle.take() {
            // SAFETY: 客户端销毁时通知后台写入协程退出并等待其清理完毕。
            unsafe { (&mut *self.writer.channel.get()).request_shutdown() };
            let _ = self.runtime.block_on(jh);
        }
    }
}
