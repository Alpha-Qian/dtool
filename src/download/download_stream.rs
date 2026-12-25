//! 单连接与多连接分段下载核心执行引擎。
//!
//! 实现流程：
//! 1. 首连接握手（零拷贝响应头校验、两阶段重定向与 Cookie 传播、连接超时保护、断点续传与 `416` 已完成识别）；
//! 2. 支持单偏移续传与多段离散空洞（`unfinished_ranges`）恢复，以及可选 `.dtool.part` 临时文件原子重命名；
//! 3. 根据文件大小与服务器能力决定进入 `SingleConnect`（定长 / `chunked` 4KB 聚合 / EOF）或两阶段 `Sniffing`；
//! 4. 嗅探成功切入 `MutiConnect`，按 4KB 对齐并发拉取剩余区间，支持单段指数退避重试、任务内 DNS 缓存、
//!    Keep-Alive 窃取流复用与 `FuturesUnordered` 并发快速失败；
//! 5. 所有写入句柄由 RAII [`WriteHandleGuard`] 托管，确保超时或外部取消时零句柄与零缓冲泄漏。

use std::cell::UnsafeCell;
use std::ffi::OsString;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::Duration;

use compio::buf::{BufResult, IntoInner, IoBufMut};
use compio::fs::{File, OpenOptions};
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use futures::future::{Either, select};
use futures::stream::{FuturesUnordered, StreamExt};
use http::{HeaderName, HeaderValue, Uri};
use httparse::{EMPTY_HEADER, Response as RawResponse, Status};
use slab::Slab;

use crate::download::client::{ClientInner, DownloadConfig};
use crate::download::error::{DownloadError, TransportError};
use crate::download::interface::{DownloadProgress, ErrorHook, ProgressHook};
use crate::download::manager::{DownloadTasks, RangeKey};
use crate::download::result::{
    ConnectionMode, DownloadReport, TaskFailure, TaskInitedError, TaskUninitedError,
};
use crate::download::schedule::{ALIGN, plan_aligned_segments};
use crate::download::task::{ConnectType, Segment, Task};
use crate::page_alloc::{MemPool, align_up_4k};
use crate::transport::chunk_transport::ChunkedDecoder;
use crate::transport::cookie_interface::CookieJar;
use crate::transport::header_praser::{
    DefaultHeaderStrategy, HeaderError, HeaderStrategy, PackedTaskMeta,
};
use crate::transport::http_methods::{
    H1Error, MAX_HEADERS, build_request_with_cookies, is_same_origin, read_head,
    redirect_loop_with_cookies, uri_host_and_port,
};
use crate::transport::interface::{DNS, HttpStream};
use crate::transport::prase_headers::{ResponseMeta, infer_filename_from_uri};
use crate::utils::type_alias::TaskId;
use crate::write_client::handle_client::{WriteHandleGuard, push_buffer_and_maybe_wake};

/// 单任务 DNS 缓存上限（防止极端重定向链导致无限增长）
const MAX_DNS_CACHE_ENTRIES: usize = 32;

/// 重试指数退避最大等待时长
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// 目标文件输出位置配置。
#[derive(Debug, Clone)]
pub enum OutputTarget {
    /// 写入到指定精确文件路径
    File(PathBuf),
    /// 写入到指定目录，文件名由响应 `Content-Disposition` 或最终 URL 自动推导
    Dir(PathBuf),
}

/// 单任务 DNS 缓存条目列表 `(host_lower, port, addrs)`。
pub(crate) type DnsCache = Vec<(String, u16, Vec<SocketAddr>)>;

/// 在单线程 `compio` 结构化并发协程间零拷贝共享的任务上下文（全部基于栈生命周期借用与 `UnsafeCell`）。
pub(crate) struct SharedRuntime<'a, C, D, H, E, P> {
    pub(crate) client: &'a ClientInner<C, D, H>,
    pub(crate) error_hook: &'a UnsafeCell<E>,
    pub(crate) progress_hook: &'a UnsafeCell<P>,
    pub(crate) dns_cache: &'a UnsafeCell<DnsCache>,
    pub(crate) config: &'a DownloadConfig,
}

impl<C, D, H, E, P> Clone for SharedRuntime<'_, C, D, H, E, P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C, D, H, E, P> Copy for SharedRuntime<'_, C, D, H, E, P> {}

/// 单任务执行期间的区间与进度状态容器（供同一任务的多个分段协程同步协作）。
struct SharedTaskRanges {
    ranges: DownloadTasks,
    mode: ConnectionMode,
    /// 记录是否已成功切入多连接（用于允许完成分段的协程参与动态二分窃取）
    multi_enabled: bool,
    /// 若任一协程发生不可恢复错误，置位以尽快停止其余协程继续工作
    aborted: bool,
    /// 当前任务累计已提交落盘的总字节数（含续传已保留前缀/已完成段）
    downloaded_bytes: u64,
    /// 文件已知总字节数
    total_bytes: Option<u64>,
    /// 当前活跃的分段工作协程数
    active_connections: usize,
}

impl SharedTaskRanges {
    fn new(initial_downloaded: u64, total_bytes: Option<u64>) -> Self {
        Self {
            ranges: DownloadTasks::new(0),
            mode: ConnectionMode::SingleConnect,
            multi_enabled: false,
            aborted: false,
            downloaded_bytes: initial_downloaded,
            total_bytes,
            active_connections: 0,
        }
    }
}

/// 维护 `Slab<Task>` 活跃任务槽位生命周期的 RAII 守卫（支持显式提前释放文件句柄以便 Windows 原子重命名）。
struct TaskSlotGuard<'a> {
    tasks: &'a UnsafeCell<Slab<Task>>,
    index: Option<TaskId>,
}

impl<'a> TaskSlotGuard<'a> {
    fn insert(tasks: &'a UnsafeCell<Slab<Task>>, task: Task) -> Self {
        let idx = {
            // SAFETY: 单线程同步插入新任务，块结束立即释放借用。
            unsafe { (&mut *tasks.get()).insert(task) }
        };
        Self {
            tasks,
            index: Some(idx),
        }
    }

    #[inline]
    fn task_id(&self) -> TaskId {
        self.index.expect("活跃任务槽位尚未释放")
    }

    /// 同步克隆当前任务的文件句柄（用于 `sync_data` 等跨 `.await` 操作，调用方须在 `release` 前释放克隆）。
    fn clone_file(&self) -> Option<File> {
        let idx = self.index?;
        // SAFETY: 单线程同步读取 `Slab<Task>` 并克隆廉价引用计数 `File`，返回前立即释放借用。
        let slab = unsafe { &*self.tasks.get() };
        slab.get(idx).map(|t| t.file.clone())
    }

    fn mark_single_connect(&self, progress: u64) {
        if let Some(idx) = self.index {
            // SAFETY: 单线程同步更新任务状态机。
            let slab = unsafe { &mut *self.tasks.get() };
            if let Some(task) = slab.get_mut(idx) {
                let p = task.to_single_connect();
                *p = progress;
            }
        }
    }

    fn sync_muti_connect(&self, ranges: &DownloadTasks) {
        if let Some(idx) = self.index {
            let mut segs = Slab::with_capacity(ranges.len());
            for r in ranges.iter_ranges() {
                segs.insert(Segment {
                    remain: r.remain,
                    end: r.end,
                });
            }
            // SAFETY: 单线程同步更新任务状态机至多连接模式。
            let slab = unsafe { &mut *self.tasks.get() };
            if let Some(task) = slab.get_mut(idx) {
                task.to_muti_connect(segs);
            }
        }
    }

    /// 显式提前移除任务记录，确保释放 `Task` 内持有的 `compio::fs::File` 句柄。
    fn release(&mut self) {
        if let Some(idx) = self.index.take() {
            // SAFETY: 单线程同步移除任务槽位。
            let slab = unsafe { &mut *self.tasks.get() };
            if slab.contains(idx) {
                let _ = slab.remove(idx);
            }
        }
    }
}

impl Drop for TaskSlotGuard<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

/// 维护活跃连接计数器的 RAII 守卫，确保协程正常结束、报错或取消时计数准确归零。
struct ActiveConnGuard<'a> {
    state: &'a UnsafeCell<SharedTaskRanges>,
}

impl<'a> ActiveConnGuard<'a> {
    fn enter(state: &'a UnsafeCell<SharedTaskRanges>) -> Self {
        {
            // SAFETY: 单线程同步递增活跃连接数。
            let st = unsafe { &mut *state.get() };
            st.active_connections += 1;
        }
        Self { state }
    }
}

impl Drop for ActiveConnGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: 单线程同步递减活跃连接数。
        let st = unsafe { &mut *self.state.get() };
        st.active_connections = st.active_connections.saturating_sub(1);
    }
}

/// 构造 `.dtool.part` 临时文件路径（保留完整原文件名，避免丢失 `.tar.gz` 等双扩展名）。
pub(crate) fn part_file_path(output: &Path) -> PathBuf {
    let mut os: OsString = output.as_os_str().to_os_string();
    os.push(".dtool.part");
    PathBuf::from(os)
}

/// 将 `.dtool.part` 临时文件原子重命名为最终目标路径（兼容目标已存在的 Windows 场景）。
fn rename_part_to_target(part: &Path, target: &Path) -> std::io::Result<()> {
    match std::fs::rename(part, target) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if target.exists() {
                let _ = std::fs::remove_file(target);
                std::fs::rename(part, target)
            } else {
                Err(first_err)
            }
        }
    }
}

/// 为异步操作施加可选超时控制。
async fn with_opt_timeout<F: Future>(
    dur: Option<Duration>,
    stage: &'static str,
    fut: F,
) -> Result<F::Output, DownloadError> {
    match dur {
        Some(d) if !d.is_zero() => compio::time::timeout(d, fut)
            .await
            .map_err(|_| DownloadError::Timeout { stage }),
        _ => Ok(fut.await),
    }
}

/// 同步更新已下载字节统计并上报外部 `ProgressHook`（确保调用外部回调前已释放 `task_state` 借用）。
fn report_progress<C, D, H, E, P>(
    rt: &SharedRuntime<'_, C, D, H, E, P>,
    task_state: &UnsafeCell<SharedTaskRanges>,
    delta: u64,
) where
    P: ProgressHook,
{
    let snapshot = {
        // SAFETY: 单线程同步更新进度并复制值类型快照，块结束立即释放借用。
        let st = unsafe { &mut *task_state.get() };
        st.downloaded_bytes = st.downloaded_bytes.saturating_add(delta);
        DownloadProgress {
            downloaded_bytes: st.downloaded_bytes,
            total_bytes: st.total_bytes,
            active_connections: st.active_connections,
        }
    };
    // SAFETY: 单线程同步触发进度钩子，此时无其他 `task_state` 借用活跃。
    unsafe { (&mut *rt.progress_hook.get()).on_progress(snapshot) };
}

/// 单流（Chunked / EOF）路径使用的进度上报辅助函数。
fn report_direct_progress<C, D, H, E, P>(
    rt: &SharedRuntime<'_, C, D, H, E, P>,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    active_connections: usize,
) where
    P: ProgressHook,
{
    let snapshot = DownloadProgress {
        downloaded_bytes,
        total_bytes,
        active_connections,
    };
    // SAFETY: 单线程同步触发进度钩子。
    unsafe { (&mut *rt.progress_hook.get()).on_progress(snapshot) };
}

/// 解析 DNS（带单任务内地址缓存）并通过注入的 [`HttpStream`] 建立底层传输流。
async fn dial_uri<C, D, H, E, P>(
    rt: &SharedRuntime<'_, C, D, H, E, P>,
    uri: Uri,
) -> Result<H::Stream, DownloadError>
where
    D: DNS,
    H: HttpStream,
{
    let (host, port) = uri_host_and_port(&uri)?;
    let cached_addrs = {
        // SAFETY: 单线程同步查询单任务 DNS 缓存。
        let cache = unsafe { &*rt.dns_cache.get() };
        cache
            .iter()
            .find(|(h, p, _)| *p == port && h.eq_ignore_ascii_case(host))
            .map(|(_, _, addrs)| addrs.clone())
    };

    let (addrs, from_cache) = match cached_addrs {
        Some(addrs) => (addrs, true),
        None => {
            let resolved = rt
                .client
                .dns
                .resolve(host, port)
                .await
                .map_err(|e| DownloadError::Transport(TransportError::Dns(e.to_string())))?;
            {
                // SAFETY: 单线程同步写入单任务 DNS 缓存。
                let cache = unsafe { &mut *rt.dns_cache.get() };
                if let Some(entry) = cache
                    .iter_mut()
                    .find(|(h, p, _)| *p == port && h.eq_ignore_ascii_case(host))
                {
                    entry.2 = resolved.clone();
                } else {
                    if cache.len() >= MAX_DNS_CACHE_ENTRIES {
                        cache.remove(0);
                    }
                    cache.push((host.to_ascii_lowercase(), port, resolved.clone()));
                }
            }
            (resolved, false)
        }
    };

    match rt.client.connector.connect(&uri, &addrs).await {
        Ok(stream) => Ok(stream),
        Err(e) => {
            if from_cache {
                // 缓存地址连接失败时清除该条目，确保重试时重新触发 DNS 解析
                // SAFETY: 单线程同步清理失效缓存条目。
                let cache = unsafe { &mut *rt.dns_cache.get() };
                cache.retain(|(h, p, _)| !(*p == port && h.eq_ignore_ascii_case(host)));
            }
            Err(DownloadError::Transport(TransportError::Connect(
                e.to_string(),
            )))
        }
    }
}

/// 发起一次带超时、重定向与 Cookie 支持的 HTTP/1.1 请求，并在零拷贝借用作用域内就地校验响应头。
async fn request_with_redirects<C, D, H, E, P, R>(
    rt: &SharedRuntime<'_, C, D, H, E, P>,
    url: Uri,
    send_headers: &[(HeaderName, HeaderValue)],
    head_buf: &mut Vec<u8>,
    on_response: impl FnOnce(Uri, Uri, u16, &[httparse::Header<'_>]) -> Result<R, DownloadError>,
) -> Result<(H::Stream, usize, R), DownloadError>
where
    C: CookieJar,
    D: DNS,
    H: HttpStream,
{
    let mut raw_headers = [EMPTY_HEADER; MAX_HEADERS];
    let res = with_opt_timeout(
        rt.config.connect_timeout,
        "连接与响应头读取",
        redirect_loop_with_cookies(
            url,
            |target_uri| async move { dial_uri(rt, target_uri).await },
            send_headers,
            &rt.client.cookie_jar,
            rt.config.user_agent.as_deref(),
            &mut raw_headers,
            head_buf,
            rt.config.max_redirects,
        ),
    )
    .await?;

    match res {
        Ok((final_url, persistent_url, stream, resp, head_len)) => {
            let status = resp
                .code
                .ok_or(DownloadError::from(H1Error::BadResponse("响应缺少状态码")))?;
            let parsed = on_response(final_url, persistent_url, status, resp.headers)?;
            Ok((stream, head_len, parsed))
        }
        Err(Ok(h1)) => Err(DownloadError::from(h1)),
        Err(Err(de)) => Err(de),
    }
}

/// 从 `DownloadTasks` 收集所有未完成半开区间，按起点升序排列并合并相邻区间。
fn collect_unfinished_ranges(tasks: &DownloadTasks) -> Vec<(u64, u64)> {
    let mut raw: Vec<(u64, u64)> = tasks
        .iter_ranges()
        .map(|r| (r.process(), r.end))
        .filter(|&(s, e)| s < e)
        .collect();
    if raw.is_empty() {
        return raw;
    }
    raw.sort_unstable_by_key(|&(s, _)| s);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(raw.len());
    for (s, e) in raw {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            if e > last.1 {
                last.1 = e;
            }
        } else {
            merged.push((s, e));
        }
    }
    merged
}

/// 执行完整的单任务下载流程（握手 -> 准备文件 -> 单流或两阶段嗅探多流 / 空洞续传 -> 落盘同步与原子重命名）。
pub(crate) async fn execute_download_task<C, D, H, E, P>(
    rt: SharedRuntime<'_, C, D, H, E, P>,
    mut packed: PackedTaskMeta,
    output_target: OutputTarget,
) -> Result<DownloadReport, TaskFailure>
where
    C: CookieJar,
    D: DNS,
    H: HttpStream,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    let mut head_buf = {
        // SAFETY: 单线程同步从内存池取缓冲。
        unsafe { (&mut *rt.client.mem_pool.get()).new_buffer() }
    };

    // 1. 首连接握手（若断点续传遭遇 ETag/Last-Modified 不匹配，则自动清空偏移与空洞列表从 0 重新握手）
    let mut force_restart_from_zero = false;
    let (strategy, stream0, head_len) = loop {
        let (req_url, req_headers) = DefaultHeaderStrategy::resume_download(&packed);
        head_buf.clear();

        let packed_attempt = packed.clone();
        let req_res = request_with_redirects(
            &rt,
            req_url,
            &req_headers,
            &mut head_buf,
            |final_url, persistent_url, status, hdrs| {
                DefaultHeaderStrategy::from_full_response_header(
                    packed_attempt,
                    final_url,
                    persistent_url,
                    status,
                    hdrs,
                )
                .map_err(DownloadError::from)
            },
        )
        .await;

        match req_res {
            Ok((stream, head_len, mut strat)) => {
                if force_restart_from_zero {
                    strat.restarted_from_zero = true;
                }
                break (strat, stream, head_len);
            }
            Err(DownloadError::Transport(TransportError::Header(
                HeaderError::ValidatorMismatch,
            ))) if packed.downloaded_offset > 0 || !packed.unfinished_ranges.is_empty() => {
                // 续传时服务端资源校验不一致或文件已缩小：记录内部事件并从 0 安全重下
                {
                    // SAFETY: 单线程同步记录内部错误钩子。
                    let hook = unsafe { &mut *rt.error_hook.get() };
                    hook.record_inner_error(DownloadError::ValidatorMismatch);
                }
                packed.downloaded_offset = 0;
                packed.unfinished_ranges.clear();
                packed.etag = None;
                packed.last_modified = None;
                packed.file_size = None;
                force_restart_from_zero = true;
                continue;
            }
            Err(e) => {
                // SAFETY: 失败前先归还池化缓冲区。
                unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf) };
                return Err(TaskUninitedError::from(e).into());
            }
        }
    };

    // 2. 推导最终落盘路径与实际工作文件路径（支持 `.dtool.part` 原子重命名）
    let output_path = match output_target {
        OutputTarget::File(p) => p,
        OutputTarget::Dir(dir) => {
            let name = strategy
                .suggested_filename()
                .map(ToString::to_string)
                .or_else(|| infer_filename_from_uri(strategy.final_url()))
                .or_else(|| infer_filename_from_uri(strategy.persistent_url()))
                .unwrap_or_else(|| "download.bin".to_string());
            dir.join(name)
        }
    };

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        // SAFETY: 失败前归还缓冲。
        unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf) };
        return Err(TaskUninitedError::from(DownloadError::Io(e)).into());
    }

    let has_holes = !strategy.packed.unfinished_ranges.is_empty();
    let is_resuming = (strategy.effective_start_offset() > 0 || has_holes)
        && !strategy.restarted_from_zero();

    let (working_path, need_rename_part) = if rt.config.use_part_file {
        let part = part_file_path(&output_path);
        // 若正在续传且 `.dtool.part` 不存在但目标文件本身已存在，则直接续传目标文件
        if is_resuming && !part.exists() && output_path.exists() {
            (output_path.clone(), false)
        } else {
            (part, true)
        }
    } else {
        (output_path.clone(), false)
    };

    let file_open_res = if is_resuming {
        OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .open(&working_path)
            .await
    } else {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&working_path)
            .await
    };

    let file = match file_open_res {
        Ok(f) => f,
        Err(e) => {
            // SAFETY: 失败前归还缓冲。
            unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf) };
            return Err(TaskUninitedError::from(DownloadError::Io(e)).into());
        }
    };

    // 若已知文件总大小，预置目标文件长度以便多流随机偏移向量化落盘
    if let Some(total_size) = strategy.file_size()
        && let Err(e) = file.set_len(total_size).await
    {
        // SAFETY: 失败前归还缓冲。
        unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf) };
        return Err(TaskInitedError {
            source: DownloadError::Io(e),
            checkpoint: strategy.into_data(),
        }
        .into());
    }

    let start_offset = strategy.effective_start_offset();

    // 在客户端 `Slab<Task>` 中注册本活跃任务（RAII 自动清理，文件句柄唯一归属于 `Task`）
    let mut task_slot = TaskSlotGuard::insert(
        &rt.client.task_client,
        Task::new(
            0,
            strategy.persistent_url().clone(),
            strategy.final_url().clone(),
            strategy.packed.etag.clone(),
            strategy.packed.last_modified.clone(),
            strategy.file_size(),
            strategy.suggested_filename().map(ToString::to_string),
            file,
            ConnectType::Sniffing(start_offset),
        ),
    );
    let task_id = task_slot.task_id();

    // 3. 处理 0 字节文件或 `416` 识别已完成快速路径
    if !strategy.is_chunked()
        && !has_holes
        && strategy.file_size() == Some(start_offset)
    {
        // SAFETY: 归还不再使用的头缓冲区。
        unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf) };
        if let Some(f) = task_slot.clone_file() {
            let _ = f.sync_data().await;
        }
        // 重命名前必须先释放所有指向 `working_path` 的文件句柄（Windows 强约束）
        task_slot.release();
        if need_rename_part
            && let Err(e) = rename_part_to_target(&working_path, &output_path)
        {
            return Err(TaskInitedError {
                source: DownloadError::Io(e),
                checkpoint: strategy.into_data(),
            }
            .into());
        }
        report_direct_progress(&rt, start_offset, Some(start_offset), 0);
        let final_url = strategy.final_url().clone();
        let persistent_url = strategy.persistent_url().clone();
        let suggested_filename = strategy.suggested_filename().map(ToString::to_string);
        let restarted_from_zero = strategy.restarted_from_zero();
        let mut checkpoint = strategy.into_data();
        checkpoint.downloaded_offset = start_offset;
        checkpoint.unfinished_ranges.clear();
        return Ok(DownloadReport {
            output_path,
            final_url,
            persistent_url,
            total_bytes: start_offset,
            mode: ConnectionMode::SingleConnect,
            suggested_filename,
            checkpoint,
            restarted_from_zero,
        });
    }

    // 4. 分支 A：Transfer-Encoding: chunked（未知总长度，单流原地解码 + 4KB 聚合落盘）
    if strategy.is_chunked() {
        task_slot.mark_single_connect(start_offset);
        let written_res = run_chunked_single_stream(
            &rt,
            stream0,
            head_buf,
            head_len,
            task_id,
            start_offset,
        )
        .await;

        return match written_res {
            Ok(written) => {
                if let Some(f) = task_slot.clone_file() {
                    let sync_res = f.sync_data().await;
                    drop(f);
                    if let Err(e) = sync_res {
                        let mut cp = strategy.into_data();
                        cp.downloaded_offset = start_offset + written;
                        return Err(TaskInitedError {
                            source: DownloadError::Io(e),
                            checkpoint: cp,
                        }
                        .into());
                    }
                }
                task_slot.release();
                if need_rename_part
                    && let Err(e) = rename_part_to_target(&working_path, &output_path)
                {
                    let mut cp = strategy.into_data();
                    cp.downloaded_offset = start_offset + written;
                    return Err(TaskInitedError {
                        source: DownloadError::Io(e),
                        checkpoint: cp,
                    }
                    .into());
                }
                let total_bytes = start_offset + written;
                let final_url = strategy.final_url().clone();
                let persistent_url = strategy.persistent_url().clone();
                let suggested_filename = strategy.suggested_filename().map(ToString::to_string);
                let restarted_from_zero = strategy.restarted_from_zero();
                let mut checkpoint = strategy.into_data();
                checkpoint.file_size = Some(total_bytes);
                checkpoint.downloaded_offset = total_bytes;
                checkpoint.unfinished_ranges.clear();
                Ok(DownloadReport {
                    output_path,
                    final_url,
                    persistent_url,
                    total_bytes,
                    mode: ConnectionMode::SingleConnect,
                    suggested_filename,
                    checkpoint,
                    restarted_from_zero,
                })
            }
            Err(err) => Err(TaskInitedError {
                source: err,
                checkpoint: strategy.into_data(),
            }
            .into()),
        };
    }

    // 5. 分支 B：既非 chunked 也无 Content-Length（读至对端关闭 EOF）
    let Some(file_size) = strategy.file_size() else {
        task_slot.mark_single_connect(start_offset);
        let written_res = run_eof_single_stream(
            &rt,
            stream0,
            head_buf,
            head_len,
            task_id,
            start_offset,
        )
        .await;

        return match written_res {
            Ok(written) => {
                if let Some(f) = task_slot.clone_file() {
                    let sync_res = f.sync_data().await;
                    drop(f);
                    if let Err(e) = sync_res {
                        return Err(TaskInitedError {
                            source: DownloadError::Io(e),
                            checkpoint: strategy.into_data(),
                        }
                        .into());
                    }
                }
                task_slot.release();
                if need_rename_part
                    && let Err(e) = rename_part_to_target(&working_path, &output_path)
                {
                    return Err(TaskInitedError {
                        source: DownloadError::Io(e),
                        checkpoint: strategy.into_data(),
                    }
                    .into());
                }
                let total_bytes = start_offset + written;
                let final_url = strategy.final_url().clone();
                let persistent_url = strategy.persistent_url().clone();
                let suggested_filename = strategy.suggested_filename().map(ToString::to_string);
                let restarted_from_zero = strategy.restarted_from_zero();
                let mut checkpoint = strategy.into_data();
                checkpoint.file_size = Some(total_bytes);
                checkpoint.downloaded_offset = total_bytes;
                checkpoint.unfinished_ranges.clear();
                Ok(DownloadReport {
                    output_path,
                    final_url,
                    persistent_url,
                    total_bytes,
                    mode: ConnectionMode::SingleConnect,
                    suggested_filename,
                    checkpoint,
                    restarted_from_zero,
                })
            }
            Err(err) => Err(TaskInitedError {
                source: err,
                checkpoint: strategy.into_data(),
            }
            .into()),
        };
    };

    // 6. 分支 C：已知总长度（支持离散空洞续传、单流或两阶段并发嗅探多流）
    let use_holes = has_holes && !strategy.restarted_from_zero();
    let initial_downloaded = if use_holes {
        let holes_bytes: u64 = strategy
            .packed
            .unfinished_ranges
            .iter()
            .map(|&(s, e)| e.saturating_sub(s))
            .sum();
        file_size.saturating_sub(holes_bytes)
    } else {
        start_offset
    };

    let task_state = UnsafeCell::new(SharedTaskRanges::new(initial_downloaded, Some(file_size)));

    let run_res: Result<ConnectionMode, DownloadError> = if use_holes {
        // 6a. 多段离散空洞恢复路径：首流已握手 `[s0, e0)`，并发拉取其余未完成空洞
        let holes = &strategy.packed.unfinished_ranges;
        let (s0, e0) = holes[0];

        let (range_idx_0, extra_jobs) = {
            // SAFETY: 单线程同步注册全部未完成区间。
            let st = unsafe { &mut *task_state.get() };
            let idx0 = st
                .ranges
                .insert_range(s0, e0)
                .expect("空洞首区间必然非空");
            let mut extras = Vec::new();
            let remain_conns = rt.config.max_connections.saturating_sub(1);
            let other_holes = &holes[1..];
            if !other_holes.is_empty() {
                let per_hole_max = (remain_conns / other_holes.len()).max(1);
                for &(hs, he) in other_holes {
                    let sub_segs = plan_aligned_segments(
                        hs,
                        he,
                        per_hole_max,
                        rt.config.min_segment_size,
                    );
                    for (ss, se) in sub_segs {
                        if let Some(idx) = st.ranges.insert_range(ss, se) {
                            extras.push((idx, ss));
                        }
                    }
                }
            }
            let total_workers = 1 + extras.len();
            if total_workers > 1 || rt.config.max_connections > 1 {
                st.multi_enabled = true;
                st.mode = if total_workers > 1 {
                    ConnectionMode::MutiConnect(total_workers)
                } else {
                    ConnectionMode::SingleConnect
                };
            }
            (idx0, extras)
        };

        {
            // SAFETY: 单线程同步刷新 `Slab<Task>` 状态。
            let st = unsafe { &*task_state.get() };
            task_slot.sync_muti_connect(&st.ranges);
        }

        let workers = FuturesUnordered::new();

        // 首流直接用已建好的 `stream0` 下载首个空洞 `[s0, e0)`，支持断流重试与后续窃取
        push_worker(&workers, || {
            run_segment_worker(
                rt,
                &task_state,
                &strategy,
                task_id,
                WorkerInit::ExistingWithRetry {
                    range_index: range_idx_0,
                    initial_start: s0,
                    requested_len: e0 - s0,
                    connection_close: strategy.connection_close,
                    stream: stream0,
                    head_buf,
                    head_len,
                },
            )
        });

        for (idx, _seg_start) in extra_jobs {
            push_worker(&workers, || {
                run_segment_worker(
                    rt,
                    &task_state,
                    &strategy,
                    task_id,
                    WorkerInit::DialRange { range_index: idx },
                )
            });
        }

        // 若单空洞很大且仍有空闲并发槽位，直接触发额外窃取协程协助二分拉取
        let extra_stealers = rt
            .config
            .max_connections
            .saturating_sub(workers.len());
        if extra_stealers > 0 && !strategy.explicitly_rejects_range() {
            for _ in 0..extra_stealers {
                push_worker(&workers, || {
                    run_segment_worker(
                        rt,
                        &task_state,
                        &strategy,
                        task_id,
                        WorkerInit::StealOnly,
                    )
                });
            }
        }

        await_all_workers(workers, &task_state).await
    } else {
        // 6b. 常规全新下载 / 单偏移连续续传路径
        let planned = plan_aligned_segments(
            start_offset,
            file_size,
            rt.config.max_connections,
            rt.config.min_segment_size,
        );
        let can_sniff = rt.config.max_connections > 1
            && !strategy.explicitly_rejects_range()
            && planned.len() >= 2;

        let range_idx_0 = {
            // SAFETY: 单线程同步插入首连接覆盖的全区间 `[start_offset, file_size)`。
            let st = unsafe { &mut *task_state.get() };
            st.ranges
                .insert_range(start_offset, file_size)
                .expect("start_offset < file_size 已在上方检查")
        };

        let conn0_close = strategy.connection_close;
        let requested_len_0 = file_size - start_offset;

        if !can_sniff {
            task_slot.mark_single_connect(start_offset);
            let res = stream_range_on_existing(
                &rt,
                &task_state,
                range_idx_0,
                start_offset,
                requested_len_0,
                conn0_close,
                stream0,
                head_buf,
                head_len,
                task_id,
            )
            .await;
            res.map(|_| ConnectionMode::SingleConnect)
        } else {
            // 两阶段并发嗅探：连接 1 立即在结构化并发集合中开跑，同时连接 2 发起 Range 探测
            let mut workers = FuturesUnordered::new();
            push_worker(&workers, || {
                run_segment_worker(
                    rt,
                    &task_state,
                    &strategy,
                    task_id,
                    WorkerInit::ExistingDirect {
                        range_index: range_idx_0,
                        start_pos: start_offset,
                        requested_len: requested_len_0,
                        connection_close: conn0_close,
                        stream: stream0,
                        head_buf,
                        head_len,
                    },
                )
            });

            let (probe_start, probe_end) = planned[1];
            let sniffer_fut = pin!(dial_range_stream(&rt, &strategy, probe_start, probe_end));

            match select(workers.next(), sniffer_fut).await {
                Either::Left((first_res, _dropped_sniffer)) => {
                    // 首连接在探测完成前就已将整个文件下载完毕
                    task_slot.mark_single_connect(file_size);
                    first_res
                        .expect("workers 包含首连接")
                        .map(|_| ConnectionMode::SingleConnect)
                }
                Either::Right((sniff_res, pending_next)) => {
                    // 立即释放 `workers.next()` 对 `workers` 的可变借用，首连接状态机仍完好保存在集合内
                    drop(pending_next);
                    match sniff_res {
                        Err(sniff_err) => {
                            // 嗅探失败（如返回 200 / 403 / 超时断连）：记录内部错误，平滑回退单连接由流 1 完成
                            task_slot.mark_single_connect(start_offset);
                            {
                                // SAFETY: 单线程同步记录回退原因到 ErrorHook。
                                let hook = unsafe { &mut *rt.error_hook.get() };
                                hook.record_inner_error(sniff_err);
                            }
                            workers
                                .next()
                                .await
                                .expect("首连接仍在 workers 中")
                                .map(|_| ConnectionMode::SingleConnect)
                        }
                        Ok((stream2, head_buf2, head_len2, conn2_close)) => {
                            // 嗅探返回合法 206！同步检查流 1 当前最新提交偏移，无重叠切分剩余区间
                            let p1_opt = {
                                // SAFETY: 单线程同步读取流 1 进度。
                                let st = unsafe { &*task_state.get() };
                                st.ranges.current_pos(range_idx_0)
                            };

                            if let Some(p1) = p1_opt {
                                if p1 <= probe_start {
                                    // 常规路径：流 1 尚未抵达 probe_start，原地收缩流 1 末尾并复用已建好的连接 2
                                    let (range_idx_1, extra_jobs) = {
                                        // SAFETY: 单线程同步更新区间集合。
                                        let st = unsafe { &mut *task_state.get() };
                                        st.ranges.shrink_end(range_idx_0, probe_start);
                                        let idx1 = st
                                            .ranges
                                            .insert_range(probe_start, probe_end)
                                            .expect("probe_start < probe_end");
                                        let mut extras = Vec::new();
                                        for &(s, e) in &planned[2..] {
                                            if let Some(idx) = st.ranges.insert_range(s, e) {
                                                extras.push((idx, s, e));
                                            }
                                        }
                                        let used = 2 + extras.len();
                                        st.multi_enabled = true;
                                        st.mode = ConnectionMode::MutiConnect(used);
                                        task_slot.sync_muti_connect(&st.ranges);
                                        (idx1, extras)
                                    };

                                    // 立即用连接 2 下载 `[probe_start, probe_end)`，出错可重试，完成后参与窃取
                                    push_worker(&workers, || {
                                        run_segment_worker(
                                            rt,
                                            &task_state,
                                            &strategy,
                                            task_id,
                                            WorkerInit::ExistingWithRetry {
                                                range_index: range_idx_1,
                                                initial_start: probe_start,
                                                requested_len: probe_end - probe_start,
                                                connection_close: conn2_close,
                                                stream: stream2,
                                                head_buf: head_buf2,
                                                head_len: head_len2,
                                            },
                                        )
                                    });

                                    // 并发启动剩余分段的拉取协程
                                    for (idx, _seg_start, _seg_end) in extra_jobs {
                                        push_worker(&workers, || {
                                            run_segment_worker(
                                                rt,
                                                &task_state,
                                                &strategy,
                                                task_id,
                                                WorkerInit::DialRange { range_index: idx },
                                            )
                                        });
                                    }
                                } else {
                                    // 极速本地回环竞态：流 1 已越过 probe_start，丢弃过期的探测连接并按新 4KB 边界重切
                                    {
                                        // SAFETY: 单线程同步归还探测头缓冲。
                                        unsafe {
                                            (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf2)
                                        };
                                    }
                                    drop(stream2);

                                    let cutoff = p1.div_ceil(ALIGN) * ALIGN;
                                    let rem_segs = if cutoff < file_size {
                                        plan_aligned_segments(
                                            cutoff,
                                            file_size,
                                            rt.config.max_connections.saturating_sub(1).max(1),
                                            rt.config.min_segment_size,
                                        )
                                    } else {
                                        Vec::new()
                                    };

                                    if !rem_segs.is_empty() {
                                        let jobs = {
                                            // SAFETY: 单线程同步收缩流 1 并注册剩余 4KB 对齐区间。
                                            let st = unsafe { &mut *task_state.get() };
                                            st.ranges.shrink_end(range_idx_0, cutoff);
                                            let mut jobs = Vec::new();
                                            for (s, e) in rem_segs {
                                                if let Some(idx) = st.ranges.insert_range(s, e) {
                                                    jobs.push((idx, s));
                                                }
                                            }
                                            st.multi_enabled = true;
                                            st.mode = ConnectionMode::MutiConnect(1 + jobs.len());
                                            task_slot.sync_muti_connect(&st.ranges);
                                            jobs
                                        };

                                        for (idx, _seg_start) in jobs {
                                            push_worker(&workers, || {
                                                run_segment_worker(
                                                    rt,
                                                    &task_state,
                                                    &strategy,
                                                    task_id,
                                                    WorkerInit::DialRange { range_index: idx },
                                                )
                                            });
                                        }
                                    }
                                }
                            } else {
                                // 流 1 恰好已完成
                                // SAFETY: 单线程同步归还缓冲。
                                unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf2) };
                                drop(stream2);
                            }

                            await_all_workers(workers, &task_state).await
                        }
                    }
                }
            }
        }
    };

    match run_res {
        Ok(mode) => {
            if let Some(f) = task_slot.clone_file() {
                let sync_res = f.sync_data().await;
                drop(f);
                if let Err(e) = sync_res {
                    let mut cp = strategy.into_data();
                    cp.downloaded_offset = start_offset;
                    return Err(TaskInitedError {
                        source: DownloadError::Io(e),
                        checkpoint: cp,
                    }
                    .into());
                }
            }
            // 先彻底释放 `Slab<Task>` 中的文件句柄，再在 Windows 上安全原子重命名 `.dtool.part`
            task_slot.release();
            if need_rename_part
                && let Err(e) = rename_part_to_target(&working_path, &output_path)
            {
                let mut cp = strategy.into_data();
                cp.downloaded_offset = file_size;
                cp.unfinished_ranges.clear();
                return Err(TaskInitedError {
                    source: DownloadError::Io(e),
                    checkpoint: cp,
                }
                .into());
            }
            let final_url = strategy.final_url().clone();
            let persistent_url = strategy.persistent_url().clone();
            let suggested_filename = strategy.suggested_filename().map(ToString::to_string);
            let restarted_from_zero = strategy.restarted_from_zero();
            let mut checkpoint = strategy.into_data();
            checkpoint.downloaded_offset = file_size;
            checkpoint.unfinished_ranges.clear();
            Ok(DownloadReport {
                output_path,
                final_url,
                persistent_url,
                total_bytes: file_size,
                mode,
                suggested_filename,
                checkpoint,
                restarted_from_zero,
            })
        }
        Err(err) => {
            // 同步刷出所有已安全落盘的元数据，保住连续前缀水位线以及多连接离散已完成分段
            if let Some(f) = task_slot.clone_file() {
                let _ = f.sync_data().await;
            }
            let mut checkpoint = strategy.into_data();
            let st = task_state.into_inner();
            let unfinished = collect_unfinished_ranges(&st.ranges);
            let safe_prefix = unfinished.first().map_or(file_size, |&(s, _)| s);
            checkpoint.downloaded_offset = safe_prefix;
            if unfinished.len() > 1
                || unfinished
                    .first()
                    .is_some_and(|&(_, end)| end < file_size)
            {
                checkpoint.unfinished_ranges = unfinished;
            } else {
                checkpoint.unfinished_ranges.clear();
            }
            Err(TaskInitedError {
                source: err,
                checkpoint,
            }
            .into())
        }
    }
}

/// 同构分段工作协程的启动模式，用于将各类分段流统一放入零 `Rc` 栈借用 [`FuturesUnordered`]。
enum WorkerInit<St> {
    /// 首连接直接消费已握手的流（首段不重连，完成后若已开启多连接则参与窃取）
    ExistingDirect {
        range_index: RangeKey,
        start_pos: u64,
        requested_len: u64,
        connection_close: bool,
        stream: St,
        head_buf: Vec<u8>,
        head_len: usize,
    },
    /// 在已握手的分段流上运行（支持断流退避重试，完成后参与窃取）
    ExistingWithRetry {
        range_index: RangeKey,
        initial_start: u64,
        requested_len: u64,
        connection_close: bool,
        stream: St,
        head_buf: Vec<u8>,
        head_len: usize,
    },
    /// 新建 Range 连接拉取指定区间（支持断流退避重试，完成后参与窃取）
    DialRange {
        range_index: RangeKey,
    },
    /// 无初始区间，直接进入动态二分窃取循环
    StealOnly,
}

/// 归还池化缓冲区的取消安全 RAII 守卫：当所在异步协程在 `.await` 处被 `select`/超时取消 Drop 时，
/// 自动将未交接的池化缓冲归还 [`MemPool`]，避免缓冲池空闲计数流失。
struct PooledBufGuard<'a> {
    pool: &'a UnsafeCell<MemPool>,
    buf: Vec<u8>,
}

impl<'a> PooledBufGuard<'a> {
    fn new(pool: &'a UnsafeCell<MemPool>, buf: Vec<u8>) -> Self {
        Self { pool, buf }
    }

    fn take(mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

impl Drop for PooledBufGuard<'_> {
    fn drop(&mut self) {
        if self.buf.capacity() > 0 {
            let buf = std::mem::take(&mut self.buf);
            // SAFETY: 单线程运行时内同步归还缓冲到内存池。
            unsafe { (&mut *self.pool.get()).recycle_buffer(buf) };
        }
    }
}

/// 将分段工作协程压入 `FuturesUnordered`（禁止内联，避免父协程帧为多次 push 预留多份临时栈空间）。
#[inline(never)]
fn push_worker<F>(workers: &FuturesUnordered<F>, make: impl FnOnce() -> F)
where
    F: Future<Output = Result<(), DownloadError>>,
{
    workers.push(make());
}

/// 统一同构的分段下载工作协程入口（纯栈生命周期借用，无需 `spawn` 与 `Rc`）。
///
/// 采用单副本扁平状态机循环，确保全协程仅包含 1 份 `stream_range_on_existing` 与 1 份 `dial_range_stream`
/// 子状态，防止 Debug 构建下协程帧体积膨胀。
async fn run_segment_worker<'a, C, D, H, E, P>(
    rt: SharedRuntime<'a, C, D, H, E, P>,
    task_state: &'a UnsafeCell<SharedTaskRanges>,
    strategy: &'a DefaultHeaderStrategy,
    task_id: TaskId,
    init: WorkerInit<H::Stream>,
) -> Result<(), DownloadError>
where
    C: CookieJar,
    D: DNS,
    H: HttpStream,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    enum RetryPolicy {
        /// 首连接直连模式：出错直接返回，不重试
        None,
        /// 已建立连接出错后从 `attempt = 0` 开始退避重试
        ResetFromZero,
        /// 处于第 `attempt` 次退避重试中（若本轮失败且达到上限则上报 `RetriesExhausted`）
        InAttempt {
            attempt: usize,
            dial_end: u64,
        },
    }

    enum WorkerStep<St> {
        StreamExisting {
            range_index: RangeKey,
            start: u64,
            requested_len: u64,
            connection_close: bool,
            stream: St,
            head_buf: Vec<u8>,
            head_len: usize,
            retry_policy: RetryPolicy,
        },
        DialWithRetries {
            range_index: RangeKey,
            attempt: usize,
        },
        Steal {
            idle_stream: Option<St>,
        },
    }

    let max_attempts = rt.config.max_retries.saturating_add(1);
    let mut step = match init {
        WorkerInit::ExistingDirect {
            range_index,
            start_pos,
            requested_len,
            connection_close,
            stream,
            head_buf,
            head_len,
        } => WorkerStep::StreamExisting {
            range_index,
            start: start_pos,
            requested_len,
            connection_close,
            stream,
            head_buf,
            head_len,
            retry_policy: RetryPolicy::None,
        },
        WorkerInit::ExistingWithRetry {
            range_index,
            initial_start,
            requested_len,
            connection_close,
            stream,
            head_buf,
            head_len,
        } => WorkerStep::StreamExisting {
            range_index,
            start: initial_start,
            requested_len,
            connection_close,
            stream,
            head_buf,
            head_len,
            retry_policy: RetryPolicy::ResetFromZero,
        },
        WorkerInit::DialRange { range_index } => WorkerStep::DialWithRetries {
            range_index,
            attempt: 0,
        },
        WorkerInit::StealOnly => WorkerStep::Steal { idle_stream: None },
    };

    loop {
        match step {
            WorkerStep::StreamExisting {
                range_index,
                start,
                requested_len,
                connection_close,
                stream,
                head_buf,
                head_len,
                retry_policy,
            } => {
                match stream_range_on_existing(
                    &rt,
                    task_state,
                    range_index,
                    start,
                    requested_len,
                    connection_close,
                    stream,
                    head_buf,
                    head_len,
                    task_id,
                )
                .await
                {
                    Ok(idle) => {
                        step = WorkerStep::Steal { idle_stream: idle };
                    }
                    Err(err) => match retry_policy {
                        RetryPolicy::None => return Err(err),
                        RetryPolicy::ResetFromZero => {
                            if is_fatal_non_retryable(&err) {
                                // SAFETY: 遇到致命不可重试错误立即置位中止标志。
                                unsafe { (&mut *task_state.get()).aborted = true };
                                return Err(err);
                            }
                            {
                                // SAFETY: 单线程同步记录单段瞬断错误。
                                let hook = unsafe { &mut *rt.error_hook.get() };
                                hook.record_inner_error(err);
                            }
                            let has_more = {
                                // SAFETY: 单线程同步查询该段是否仍有剩余字节。
                                let st = unsafe { &*task_state.get() };
                                st.ranges.remaining(range_index) > 0
                            };
                            if has_more {
                                step = WorkerStep::DialWithRetries {
                                    range_index,
                                    attempt: 0,
                                };
                            } else {
                                step = WorkerStep::Steal { idle_stream: None };
                            }
                        }
                        RetryPolicy::InAttempt { attempt, dial_end } => {
                            if is_fatal_non_retryable(&err) {
                                // SAFETY: 致命错误立即置位中止标志。
                                unsafe { (&mut *task_state.get()).aborted = true };
                                return Err(err);
                            }
                            let last_err_msg = err.to_string();
                            {
                                // SAFETY: 单线程同步记录内部重试错误。
                                let hook = unsafe { &mut *rt.error_hook.get() };
                                hook.record_inner_error(err);
                            }
                            let still_remaining = {
                                // SAFETY: 单线程同步检查剩余字节。
                                let st = unsafe { &*task_state.get() };
                                st.ranges.remaining(range_index)
                            };
                            if still_remaining == 0 {
                                step = WorkerStep::Steal { idle_stream: None };
                                continue;
                            }
                            if attempt + 1 >= max_attempts {
                                let final_end = {
                                    // SAFETY: 单线程同步读取结束偏移。
                                    let st = unsafe { &*task_state.get() };
                                    st.ranges
                                        .get(range_index)
                                        .map_or(dial_end, |r| r.end)
                                };
                                // SAFETY: 重试耗尽立即置位中止标志。
                                unsafe { (&mut *task_state.get()).aborted = true };
                                return Err(DownloadError::RetriesExhausted {
                                    start,
                                    end: final_end,
                                    last_error: last_err_msg,
                                });
                            }
                            step = WorkerStep::DialWithRetries {
                                range_index,
                                attempt: attempt + 1,
                            };
                        }
                    },
                }
            }
            WorkerStep::DialWithRetries {
                range_index,
                attempt,
            } => {
                if attempt >= max_attempts {
                    step = WorkerStep::Steal { idle_stream: None };
                    continue;
                }
                if attempt > 0 {
                    let backoff = compute_retry_backoff(
                        rt.config.retry_initial_backoff,
                        attempt - 1,
                        range_index.index(),
                    );
                    if !backoff.is_zero() {
                        compio::time::sleep(backoff).await;
                    }
                }

                let (start, end, aborted) = {
                    // SAFETY: 单线程同步读取区间最新起止。
                    let st = unsafe { &*task_state.get() };
                    if st.aborted {
                        return Ok(());
                    }
                    let Some(r) = st.ranges.get(range_index) else {
                        step = WorkerStep::Steal { idle_stream: None };
                        continue;
                    };
                    (r.process(), r.end, st.aborted)
                };
                if aborted || start >= end {
                    step = WorkerStep::Steal { idle_stream: None };
                    continue;
                }

                let dial_res = dial_range_stream(&rt, strategy, start, end).await;
                let (stream, head_buf, head_len, conn_close) = match dial_res {
                    Ok(v) => v,
                    Err(e) => {
                        if is_fatal_non_retryable(&e) {
                            // SAFETY: 遇到致命不可重试错误立即置位中止标志。
                            unsafe { (&mut *task_state.get()).aborted = true };
                            return Err(e);
                        }
                        let last_err_msg = e.to_string();
                        {
                            // SAFETY: 单线程同步记录内部重试错误。
                            let hook = unsafe { &mut *rt.error_hook.get() };
                            hook.record_inner_error(e);
                        }
                        if attempt + 1 >= max_attempts {
                            // SAFETY: 重试耗尽立即置位中止标志，通知其余协程尽快收尾。
                            unsafe { (&mut *task_state.get()).aborted = true };
                            return Err(DownloadError::RetriesExhausted {
                                start,
                                end,
                                last_error: last_err_msg,
                            });
                        }
                        step = WorkerStep::DialWithRetries {
                            range_index,
                            attempt: attempt + 1,
                        };
                        continue;
                    }
                };

                step = WorkerStep::StreamExisting {
                    range_index,
                    start,
                    requested_len: end - start,
                    connection_close: conn_close,
                    stream,
                    head_buf,
                    head_len,
                    retry_policy: RetryPolicy::InAttempt {
                        attempt,
                        dial_end: end,
                    },
                };
            }
            WorkerStep::Steal { mut idle_stream } => {
                let stolen = {
                    // SAFETY: 单线程同步尝试二分窃取最大剩余分段。
                    let st = unsafe { &mut *task_state.get() };
                    if st.aborted || !st.multi_enabled {
                        return Ok(());
                    }
                    let res = st
                        .ranges
                        .try_split_largest_aligned(rt.config.min_segment_size);
                    if res.is_some()
                        && let ConnectionMode::MutiConnect(ref mut count) = st.mode
                    {
                        *count += 1;
                    }
                    res
                };

                let Some((new_idx, new_start, new_end)) = stolen else {
                    return Ok(());
                };

                // 优先尝试零握手复用刚刚读完精确字节数的 Keep-Alive 空闲流
                if let Some(stream) = idle_stream.take()
                    && let Some((reused_stream, head_buf, head_len, conn_close)) =
                        try_reuse_range_stream(&rt, strategy, stream, new_start, new_end).await
                {
                    step = WorkerStep::StreamExisting {
                        range_index: new_idx,
                        start: new_start,
                        requested_len: new_end - new_start,
                        connection_close: conn_close,
                        stream: reused_stream,
                        head_buf,
                        head_len,
                        retry_policy: RetryPolicy::ResetFromZero,
                    };
                    continue;
                }

                step = WorkerStep::DialWithRetries {
                    range_index: new_idx,
                    attempt: 0,
                };
            }
        }
    }
}

/// 并发等待所有分段工作协程完成；任一协程率先报错时立即置位 `aborted` 通知其余协程提前收尾。
async fn await_all_workers<F>(
    mut workers: FuturesUnordered<F>,
    task_state: &UnsafeCell<SharedTaskRanges>,
) -> Result<ConnectionMode, DownloadError>
where
    F: Future<Output = Result<(), DownloadError>>,
{
    let mut first_err: Option<DownloadError> = None;
    while let Some(res) = workers.next().await {
        if let Err(e) = res {
            // SAFETY: 单线程同步置位中止标志，促使其他慢协程立即退出循环。
            unsafe { (&mut *task_state.get()).aborted = true };
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
    }

    if let Some(err) = first_err {
        Err(err)
    } else {
        // SAFETY: 所有工作协程均已结束，单线程同步读取最终连接模式。
        let mode = unsafe { (&*task_state.get()).mode };
        Ok(mode)
    }
}

/// 发起一次分段 `Range` 请求并零拷贝校验 `206 Partial Content`、`Content-Range` 及 `ETag`/`Last-Modified`。
async fn dial_range_stream<C, D, H, E, P>(
    rt: &SharedRuntime<'_, C, D, H, E, P>,
    strategy: &DefaultHeaderStrategy,
    start: u64,
    end: u64,
) -> Result<(H::Stream, Vec<u8>, usize, bool), DownloadError>
where
    C: CookieJar,
    D: DNS,
    H: HttpStream,
{
    let (url, headers) = strategy.build_part_header(start, end);
    let mut head_guard = PooledBufGuard::new(&rt.client.mem_pool, {
        // SAFETY: 单线程同步从池取缓冲。
        unsafe { (&mut *rt.client.mem_pool.get()).new_buffer() }
    });

    let req_res = request_with_redirects(
        rt,
        url,
        &headers,
        &mut head_guard.buf,
        |_final_url, _persistent_url, status, hdrs| {
            strategy
                .check_part_header(start, end, status, hdrs)
                .map_err(DownloadError::from)?;
            let meta = ResponseMeta::from_headers(hdrs);
            Ok(meta.connection_close)
        },
    )
    .await;

    match req_res {
        Ok((stream, head_len, conn_close)) => {
            Ok((stream, head_guard.take(), head_len, conn_close))
        }
        Err(e) => Err(e),
    }
}

/// 尝试在完好的空闲 HTTP/1.1 Keep-Alive 流上零握手发起新的 `Range` 分段请求。
///
/// 若对端已关闭空闲连接或返回重定向/非 206，则静默归还缓冲区并返回 `None`，由调用方回退新建连接。
async fn try_reuse_range_stream<C, D, H, E, P>(
    rt: &SharedRuntime<'_, C, D, H, E, P>,
    strategy: &DefaultHeaderStrategy,
    mut stream: H::Stream,
    start: u64,
    end: u64,
) -> Option<(H::Stream, Vec<u8>, usize, bool)>
where
    C: CookieJar,
    D: DNS,
    H: HttpStream,
{
    let (url, headers) = strategy.build_part_header(start, end);
    if !is_same_origin(strategy.final_url(), &url) {
        return None;
    }

    let req = {
        // SAFETY: 单线程同步借用 CookieJar 构造请求字节，绝不跨越 `.await`。
        let jar = unsafe { &*rt.client.cookie_jar.get() };
        build_request_with_cookies(
            &url,
            &headers,
            Some(jar),
            rt.config.user_agent.as_deref(),
        )
        .ok()?
    };

    let mut head_guard = PooledBufGuard::new(&rt.client.mem_pool, {
        // SAFETY: 单线程同步取缓冲。
        unsafe { (&mut *rt.client.mem_pool.get()).new_buffer() }
    });

    let exchange = with_opt_timeout(rt.config.connect_timeout, "复用连接响应头读取", async {
        let BufResult(write_res, _req) = stream.write_all(req).await;
        write_res.map_err(H1Error::Io)?;

        head_guard.buf.clear();
        loop {
            let head_len = read_head(&mut stream, &mut head_guard.buf).await?;
            let mut probe = [EMPTY_HEADER; MAX_HEADERS];
            let mut resp = RawResponse::new(&mut probe);
            match resp
                .parse(&head_guard.buf[..head_len])
                .map_err(H1Error::Parse)?
            {
                Status::Complete(_) => {
                    let code = resp
                        .code
                        .ok_or(H1Error::BadResponse("复用连接响应缺少状态码"))?;
                    if (100..200).contains(&code) && code != 101 {
                        head_guard.buf.drain(..head_len);
                        continue;
                    }
                    // 校验是否合法 206（若收到重定向等则放弃复用，交由完整建连流程处理）
                    strategy
                        .check_part_header(start, end, code, resp.headers)
                        .map_err(DownloadError::from)?;
                    let meta = ResponseMeta::from_headers(resp.headers);
                    return Ok::<(usize, bool), DownloadError>((head_len, meta.connection_close));
                }
                Status::Partial => {
                    return Err(DownloadError::from(H1Error::BadResponse(
                        "复用连接完整响应头再次解析为 Partial",
                    )));
                }
            }
        }
    })
    .await;

    match exchange {
        Ok(Ok((head_len, conn_close))) => Some((stream, head_guard.take(), head_len, conn_close)),
        _ => None,
    }
}

/// 计算单段重试的指数退避时长（带确定性微抖动，上限 [`MAX_RETRY_BACKOFF`]）。
fn compute_retry_backoff(base: Duration, attempt: usize, range_index: usize) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let factor = 1u32 << attempt.min(5);
    let exp = base.saturating_mul(factor);
    let jitter_ms = ((range_index.wrapping_mul(37) ^ attempt.wrapping_mul(17)) % 50) as u64;
    exp.saturating_add(Duration::from_millis(jitter_ms))
        .min(MAX_RETRY_BACKOFF)
}

/// 判断错误是否属于确定性不可恢复错误（不应对其做无意义的盲目重试）。
fn is_fatal_non_retryable(err: &DownloadError) -> bool {
    match err {
        DownloadError::ValidatorMismatch
        | DownloadError::Io(_)
        | DownloadError::InvalidUrl(_, _) => true,
        DownloadError::Transport(TransportError::Header(header_err)) => match header_err {
            HeaderError::ValidatorMismatch
            | HeaderError::ContentRangeMismatch { .. }
            | HeaderError::InvalidValue(_)
            | HeaderError::NoExist(_)
            | HeaderError::Duplicate(_) => true,
            HeaderError::RangeRejected(code) | HeaderError::UnexpectedStatus(code) => {
                // 400..500 确定性客户端错误（除 408 Request Timeout 与 429 Too Many Requests 外）不重试
                (400..500).contains(code) && !matches!(code, 408 | 429)
            }
        },
        DownloadError::Transport(TransportError::H1(
            H1Error::MaxRedirect(_) | H1Error::HeadTooLarge | H1Error::InvalidUrl,
        )) => true,
        _ => false,
    }
}

/// 核心单流向量化接收循环：
/// 1. 裁剪响应头，将残余首包响应体拷贝至池化对齐缓冲区并回收 `head_buf`；
/// 2. 若续传起始偏移未对齐 4KB，首块先补齐至下一个 4KB 边界以恢复全程 4KB 页对齐落盘；
/// 3. 使用 `(work_buf.uninit(), (next_buf,))` 执行带读超时的 `read_vectored`，满页立即提交至 [`WriteHandleGuard`]；
/// 4. 若流完整消费了精确的 `requested_len` 字节且对端未声明 `Connection: close`，归还完好流供 Keep-Alive 复用。
#[allow(clippy::too_many_arguments)]
async fn stream_range_on_existing<C, D, H, E, P, St>(
    rt: &SharedRuntime<'_, C, D, H, E, P>,
    task_state: &UnsafeCell<SharedTaskRanges>,
    range_index: RangeKey,
    start_pos: u64,
    requested_len: u64,
    connection_close: bool,
    mut stream: St,
    head_buf: Vec<u8>,
    head_len: usize,
    task_id: TaskId,
) -> Result<Option<St>, DownloadError>
where
    St: AsyncRead + AsyncWrite + Unpin,
    P: ProgressHook,
{
    let _conn_guard = ActiveConnGuard::enter(task_state);
    let buf_size = align_up_4k(rt.config.buffer_size.max(ALIGN as usize));

    // 若断点续传起始偏移非 4KB 倍数，首块先补齐到下一个 4KB 边界，此后所有写入均为严格 4KB 对齐
    let mut first_align_target: Option<usize> = if !start_pos.is_multiple_of(ALIGN) {
        Some(((ALIGN - (start_pos % ALIGN)) as usize).min(buf_size))
    } else {
        None
    };

    // 使用取消安全的 RAII 守卫托管本分段对应的集中写入句柄（仅持有 `TaskId`）
    let handle_guard = WriteHandleGuard::new(
        &rt.client.writer,
        &rt.client.task_client,
        &rt.client.mem_pool,
        task_id,
        start_pos,
    );
    let handle_index = handle_guard.index();

    let mut work_buf = {
        // SAFETY: 单线程同步从池取精确 4KB 倍数容量缓冲区。
        unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) }
    };

    // 1. 将 `head_buf[head_len..]` 内的残余响应体搬移至对齐工作缓冲区，并立刻回收 `head_buf`
    let mut initial_slice = if head_len <= head_buf.len() {
        &head_buf[head_len..]
    } else {
        &[]
    };
    let mut wire_body_bytes: u64 = initial_slice.len() as u64;
    let mut committed_bytes: u64 = 0;
    let mut init_err: Option<DownloadError> = None;

    while !initial_slice.is_empty() {
        let remain = {
            // SAFETY: 单线程同步查询当前剩余量。
            let st = unsafe { &*task_state.get() };
            if st.aborted {
                0
            } else {
                st.ranges.remaining(range_index)
            }
        };
        if remain == 0 {
            break;
        }

        let target_cap = first_align_target
            .unwrap_or_else(|| work_buf.capacity().min(buf_size).max(ALIGN as usize));
        let space = target_cap.saturating_sub(work_buf.len());
        // 在 u64 域先截断到 `usize::MAX`，杜绝 32 位目标 >4GB 文件高位截断死循环
        let max_need = remain
            .saturating_sub(work_buf.len() as u64)
            .min(usize::MAX as u64) as usize;
        let copy_len = space.min(initial_slice.len()).min(max_need);

        if copy_len > 0 {
            work_buf.extend_from_slice(&initial_slice[..copy_len]);
            initial_slice = &initial_slice[copy_len..];
        }

        if work_buf.len() as u64 >= remain {
            // 首包已完全覆盖当前分段
            work_buf.truncate(remain as usize);
            let push_buf = std::mem::take(&mut work_buf);
            let (accepted, _) = {
                // SAFETY: 单线程同步推进进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            let mut push_buf = push_buf;
            push_buf.truncate(accepted as usize);
            if let Err(e) = unsafe {
                push_buffer_and_maybe_wake(
                    &rt.client.writer.handles,
                    &rt.client.writer.channel,
                    &rt.client.mem_pool,
                    handle_index,
                    push_buf,
                )
            } {
                init_err = Some(DownloadError::Io(e));
            } else if accepted > 0 {
                committed_bytes += accepted;
                first_align_target = None;
                report_progress(rt, task_state, accepted);
            }
            break;
        }

        if work_buf.len() >= target_cap {
            let push_buf = std::mem::take(&mut work_buf);
            let (accepted, _) = {
                // SAFETY: 单线程同步推进进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            let mut push_buf = push_buf;
            push_buf.truncate(accepted as usize);
            if let Err(e) = unsafe {
                push_buffer_and_maybe_wake(
                    &rt.client.writer.handles,
                    &rt.client.writer.channel,
                    &rt.client.mem_pool,
                    handle_index,
                    push_buf,
                )
            } {
                init_err = Some(DownloadError::Io(e));
                break;
            }
            if accepted > 0 {
                committed_bytes += accepted;
                first_align_target = None;
                report_progress(rt, task_state, accepted);
            }
            // SAFETY: 单线程同步申请新缓冲。
            work_buf = unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) };
        }
    }

    // 无论成功或失败都先归还 `head_buf`
    // SAFETY: 单线程同步归还。
    unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf) };

    if let Some(e) = init_err {
        // SAFETY: 归还缓冲并中止句柄。
        unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(work_buf) };
        handle_guard.abort_and_close().await;
        return Err(e);
    }

    // 2. 双缓冲向量化接收循环：`(work_buf.uninit(), (next_buf,))`
    let mut next_buf = {
        // SAFETY: 单线程同步从池取备用缓冲区。
        unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) }
    };

    let loop_res: Result<(), DownloadError> = loop {
        // 先检查是否已满足剩余需求（包含首包正好满或刚被其他协程收缩结束）
        let (remain, aborted) = {
            // SAFETY: 单线程同步读取区间剩余字节数。
            let st = unsafe { &*task_state.get() };
            (st.ranges.remaining(range_index), st.aborted)
        };

        if aborted || remain == 0 {
            break Ok(());
        }

        // 若 `work_buf` 当前累积字节已经覆盖剩余需求，直接截断提交并完成
        if work_buf.len() as u64 >= remain {
            work_buf.truncate(remain as usize);
            let push_buf = std::mem::take(&mut work_buf);
            let (accepted, _) = {
                // SAFETY: 单线程同步推进分段进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            let mut push_buf = push_buf;
            push_buf.truncate(accepted as usize);
            if let Err(e) = unsafe {
                push_buffer_and_maybe_wake(
                    &rt.client.writer.handles,
                    &rt.client.writer.channel,
                    &rt.client.mem_pool,
                    handle_index,
                    push_buf,
                )
            } {
                break Err(DownloadError::Io(e));
            }
            if accepted > 0 {
                committed_bytes += accepted;
                report_progress(rt, task_state, accepted);
            }
            break Ok(());
        }

        // 若存在续传首块对齐目标且已攒够，先切出对齐首块落盘并将超出部分转移到下一池化缓冲
        if let Some(align_target) = first_align_target
            && work_buf.len() >= align_target
        {
            let mut carry_buf = {
                // SAFETY: 单线程同步申请池化缓冲承载首块溢出数据。
                unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) }
            };
            if work_buf.len() > align_target {
                carry_buf.extend_from_slice(&work_buf[align_target..]);
            }
            work_buf.truncate(align_target);
            let push_buf = std::mem::take(&mut work_buf);
            let (accepted, finished) = {
                // SAFETY: 单线程同步推进分段进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            let mut push_buf = push_buf;
            push_buf.truncate(accepted as usize);
            if let Err(e) = unsafe {
                push_buffer_and_maybe_wake(
                    &rt.client.writer.handles,
                    &rt.client.writer.channel,
                    &rt.client.mem_pool,
                    handle_index,
                    push_buf,
                )
            } {
                // SAFETY: 归还临时缓冲。
                unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(carry_buf) };
                break Err(DownloadError::Io(e));
            }
            if accepted > 0 {
                committed_bytes += accepted;
                report_progress(rt, task_state, accepted);
            }
            first_align_target = None;
            if finished {
                // SAFETY: 归还临时缓冲。
                unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(carry_buf) };
                break Ok(());
            }
            if !next_buf.is_empty() {
                // 把 `next_buf` 中已有数据拼接至 `carry_buf`（保持容量不超过 `buf_size`）
                let avail = carry_buf.capacity().saturating_sub(carry_buf.len());
                let take_n = avail.min(next_buf.len());
                carry_buf.extend_from_slice(&next_buf[..take_n]);
                if take_n < next_buf.len() {
                    next_buf.copy_within(take_n.., 0);
                    next_buf.truncate(next_buf.len() - take_n);
                } else {
                    next_buf.clear();
                }
            }
            work_buf = carry_buf;
            continue;
        }

        // 若 `work_buf` 已满页（4KB 整数倍）且仍未到段尾，先提交再轮转
        if work_buf.len() == work_buf.capacity() && !work_buf.is_empty() {
            let push_buf = std::mem::take(&mut work_buf);
            let (accepted, finished) = {
                // SAFETY: 单线程同步推进分段进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            let mut push_buf = push_buf;
            push_buf.truncate(accepted as usize);
            if let Err(e) = unsafe {
                push_buffer_and_maybe_wake(
                    &rt.client.writer.handles,
                    &rt.client.writer.channel,
                    &rt.client.mem_pool,
                    handle_index,
                    push_buf,
                )
            } {
                break Err(DownloadError::Io(e));
            }
            if accepted > 0 {
                committed_bytes += accepted;
                report_progress(rt, task_state, accepted);
            }
            if finished {
                break Ok(());
            }
            work_buf = next_buf;
            // SAFETY: 单线程同步申请新缓冲。
            next_buf = unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) };
            continue;
        }

        // 确保 `work_buf` 和 `next_buf` 均具有非零容量
        if work_buf.capacity() == 0 {
            // SAFETY: 单线程同步取缓冲。
            work_buf = unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) };
        }
        if next_buf.capacity() == 0 {
            // SAFETY: 单线程同步取缓冲。
            next_buf = unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) };
        }

        // 使用 `(work_buf.uninit(), (next_buf,))` 保证已有前缀不被覆盖，溢出字节自动落入 `next_buf`
        let read_out = with_opt_timeout(
            rt.config.read_timeout,
            "响应体读取",
            stream.read_vectored((work_buf.uninit(), (next_buf,))),
        )
        .await;

        let BufResult(read_res, pair) = match read_out {
            Ok(res) => res,
            Err(timeout_err) => {
                // 超时取消时缓冲区所有权已由 compio 内核完成队列接管，清空局部占位并退出
                work_buf = Vec::new();
                next_buf = Vec::new();
                break Err(timeout_err);
            }
        };
        work_buf = pair.0.into_inner();
        next_buf = (pair.1).0;

        let n = match read_res {
            Ok(n) => n,
            Err(e) => {
                // 丢弃未提交的部分缓冲，保持已提交偏移严格 4KB 对齐以便干净重试
                break Err(DownloadError::Transport(TransportError::H1(H1Error::Io(e))));
            }
        };

        wire_body_bytes = wire_body_bytes.saturating_add(n as u64);

        if n == 0 {
            // 对端提前 EOF；再次同步检查期间是否已被其他协程收缩完成
            let cur_rem = {
                // SAFETY: 单线程同步查询剩余量。
                unsafe { (&*task_state.get()).ranges.remaining(range_index) }
            };
            if cur_rem == 0 {
                break Ok(());
            }
            if work_buf.len() as u64 >= cur_rem {
                continue;
            }
            break Err(DownloadError::UnexpectedEof {
                expected: cur_rem,
                actual: work_buf.len() as u64,
            });
        }
    };

    let next_buf_empty = next_buf.is_empty();

    // 3. 归还残余未提交的 `work_buf` 与 `next_buf`
    {
        // SAFETY: 单线程同步归还缓冲区到内存池。
        let pool = unsafe { &mut *rt.client.mem_pool.get() };
        pool.recycle_buffer(work_buf);
        pool.recycle_buffer(next_buf);
    }

    // 4. 收尾刷新本句柄已提交的所有数据（出错路径也刷出已提交部分，确保重试偏移与磁盘严格一致）
    let flush_res = handle_guard.flush_and_close().await;

    match (loop_res, flush_res) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(io_err)) => Err(DownloadError::Io(io_err)),
        (Ok(()), Ok(())) => {
            // 仅当对端未要求关闭且本次连接恰好读完原本请求的全部响应体字节（无提前截短也无多余溢出）时复用
            let can_reuse = !connection_close
                && next_buf_empty
                && committed_bytes == requested_len
                && wire_body_bytes == requested_len;
            if can_reuse {
                Ok(Some(stream))
            } else {
                Ok(None)
            }
        }
    }
}

/// 单连接 `Transfer-Encoding: chunked` 流式原地解码下载路径（带 4KB 聚合缓冲防止小块内存放大与 `IOV_MAX` 越界）。
async fn run_chunked_single_stream<C, D, H, E, P, St>(
    rt: &SharedRuntime<'_, C, D, H, E, P>,
    stream: St,
    head_buf: Vec<u8>,
    head_len: usize,
    task_id: TaskId,
    start_pos: u64,
) -> Result<u64, DownloadError>
where
    St: AsyncRead + Unpin,
    P: ProgressHook,
{
    let mut decoder = ChunkedDecoder::new(stream, head_buf, head_len)
        .map_err(|e| DownloadError::Transport(TransportError::Chunked(e)))?;

    let handle_guard = WriteHandleGuard::new(
        &rt.client.writer,
        &rt.client.task_client,
        &rt.client.mem_pool,
        task_id,
        start_pos,
    );
    let handle_index = handle_guard.index();
    let buf_size = align_up_4k(rt.config.buffer_size.max(ALIGN as usize));

    let mut work_buf = {
        // SAFETY: 单线程同步取聚合写盘缓冲。
        unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) }
    };
    let mut total_written = 0u64;
    let pool_ref = &rt.client.mem_pool;

    loop {
        let block_res = with_opt_timeout(
            rt.config.read_timeout,
            "分块响应体读取",
            decoder.next_block_with(|| {
                // SAFETY: 仅在同步回调瞬间借用 `MemPool` 取缓冲，绝不跨越 `.await`。
                unsafe { (&mut *pool_ref.get()).new_buffer() }
            }),
        )
        .await;

        let next_block = match block_res {
            Ok(Ok(opt)) => opt,
            Ok(Err(e)) => {
                let (_r, leftover) = decoder.into_parts();
                // SAFETY: 错误路径归还残余缓冲。
                {
                    let pool = unsafe { &mut *rt.client.mem_pool.get() };
                    pool.recycle_buffer(leftover);
                    pool.recycle_buffer(work_buf);
                }
                handle_guard.abort_and_close().await;
                return Err(DownloadError::Transport(TransportError::Chunked(e)));
            }
            Err(timeout_err) => {
                // SAFETY: 超时路径归还聚合缓冲并清理句柄。
                unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(work_buf) };
                handle_guard.abort_and_close().await;
                return Err(timeout_err);
            }
        };

        let Some(block) = next_block else {
            let (_r, leftover) = decoder.into_parts();
            // SAFETY: 归还多余缓冲。
            unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(leftover) };
            break;
        };

        // 快速路径：若聚合缓冲为空且当前解码块本身已达到标准 4KB 对齐满页，直接零拷贝推入写入句柄
        if work_buf.is_empty()
            && block.len() >= buf_size
            && block.len().is_multiple_of(ALIGN as usize)
        {
            let n = block.len() as u64;
            if let Err(e) = unsafe {
                push_buffer_and_maybe_wake(
                    &rt.client.writer.handles,
                    &rt.client.writer.channel,
                    &rt.client.mem_pool,
                    handle_index,
                    block,
                )
            } {
                let (_r, leftover) = decoder.into_parts();
                {
                    // SAFETY: 归还缓冲。
                    let pool = unsafe { &mut *rt.client.mem_pool.get() };
                    pool.recycle_buffer(leftover);
                    pool.recycle_buffer(work_buf);
                }
                handle_guard.abort_and_close().await;
                return Err(DownloadError::Io(e));
            }
            total_written += n;
            report_direct_progress(rt, start_pos + total_written, None, 1);
            continue;
        }

        // 常规路径：将小解码块聚合进 `work_buf`，攒满 `buf_size`（4KB 倍数）再统一提交
        let mut slice = block.as_slice();
        while !slice.is_empty() {
            let space = buf_size.saturating_sub(work_buf.len());
            let take = space.min(slice.len());
            work_buf.extend_from_slice(&slice[..take]);
            slice = &slice[take..];

            if work_buf.len() >= buf_size {
                let to_push = std::mem::take(&mut work_buf);
                let n = to_push.len() as u64;
                if let Err(e) = unsafe {
                    push_buffer_and_maybe_wake(
                        &rt.client.writer.handles,
                        &rt.client.writer.channel,
                        &rt.client.mem_pool,
                        handle_index,
                        to_push,
                    )
                } {
                    let (_r, leftover) = decoder.into_parts();
                    {
                        // SAFETY: 归还缓冲。
                        let pool = unsafe { &mut *rt.client.mem_pool.get() };
                        pool.recycle_buffer(block);
                        pool.recycle_buffer(leftover);
                    }
                    handle_guard.abort_and_close().await;
                    return Err(DownloadError::Io(e));
                }
                total_written += n;
                report_direct_progress(rt, start_pos + total_written, None, 1);
                // SAFETY: 单线程同步申请下一块聚合缓冲。
                work_buf =
                    unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) };
            }
        }
        // 归还已拷贝完毕的解码块
        // SAFETY: 单线程同步归还。
        unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(block) };
    }

    // 提交末尾未满页的残余聚合块
    if !work_buf.is_empty() {
        let n = work_buf.len() as u64;
        if let Err(e) = unsafe {
            push_buffer_and_maybe_wake(
                &rt.client.writer.handles,
                &rt.client.writer.channel,
                &rt.client.mem_pool,
                handle_index,
                work_buf,
            )
        } {
            handle_guard.abort_and_close().await;
            return Err(DownloadError::Io(e));
        }
        total_written += n;
        report_direct_progress(rt, start_pos + total_written, None, 1);
    } else {
        // SAFETY: 归还空聚合缓冲。
        unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(work_buf) };
    }

    handle_guard.flush_and_close().await?;
    Ok(total_written)
}

/// 单连接未知长度（无 `Content-Length` 且非 `chunked`）读取至 EOF 的下载路径。
async fn run_eof_single_stream<C, D, H, E, P, St>(
    rt: &SharedRuntime<'_, C, D, H, E, P>,
    mut stream: St,
    head_buf: Vec<u8>,
    head_len: usize,
    task_id: TaskId,
    start_pos: u64,
) -> Result<u64, DownloadError>
where
    St: AsyncRead + Unpin,
    P: ProgressHook,
{
    let handle_guard = WriteHandleGuard::new(
        &rt.client.writer,
        &rt.client.task_client,
        &rt.client.mem_pool,
        task_id,
        start_pos,
    );
    let handle_index = handle_guard.index();

    let mut total_written = 0u64;
    let mut work_buf = {
        // SAFETY: 单线程同步取缓冲并裁剪首包响应体前缀。
        let pool = unsafe { &mut *rt.client.mem_pool.get() };
        let mut b = pool.new_buffer();
        if head_len < head_buf.len() {
            b.extend_from_slice(&head_buf[head_len..]);
        }
        pool.recycle_buffer(head_buf);
        b
    };

    loop {
        if work_buf.len() == work_buf.capacity() && !work_buf.is_empty() {
            let n = work_buf.len() as u64;
            let to_push = std::mem::take(&mut work_buf);
            if let Err(e) = unsafe {
                push_buffer_and_maybe_wake(
                    &rt.client.writer.handles,
                    &rt.client.writer.channel,
                    &rt.client.mem_pool,
                    handle_index,
                    to_push,
                )
            } {
                handle_guard.abort_and_close().await;
                return Err(DownloadError::Io(e));
            }
            total_written += n;
            report_direct_progress(rt, start_pos + total_written, None, 1);
            // SAFETY: 单线程同步取新缓冲。
            work_buf = unsafe { (&mut *rt.client.mem_pool.get()).new_buffer() };
        }

        let read_out = with_opt_timeout(
            rt.config.read_timeout,
            "EOF 响应体读取",
            stream.append(work_buf),
        )
        .await;

        let BufResult(res, b) = match read_out {
            Ok(v) => v,
            Err(timeout_err) => {
                handle_guard.abort_and_close().await;
                return Err(timeout_err);
            }
        };
        work_buf = b;

        match res {
            Ok(0) => {
                if !work_buf.is_empty() {
                    let n = work_buf.len() as u64;
                    if let Err(e) = unsafe {
                        push_buffer_and_maybe_wake(
                            &rt.client.writer.handles,
                            &rt.client.writer.channel,
                            &rt.client.mem_pool,
                            handle_index,
                            work_buf,
                        )
                    } {
                        handle_guard.abort_and_close().await;
                        return Err(DownloadError::Io(e));
                    }
                    total_written += n;
                    report_direct_progress(rt, start_pos + total_written, None, 1);
                } else {
                    // SAFETY: 归还空缓冲。
                    unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(work_buf) };
                }
                break;
            }
            Ok(_) => {}
            Err(e) => {
                // SAFETY: 错误路径先归还缓冲再清理句柄。
                unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(work_buf) };
                handle_guard.abort_and_close().await;
                return Err(DownloadError::Transport(TransportError::H1(H1Error::Io(e))));
            }
        }
    }

    handle_guard.flush_and_close().await?;
    Ok(total_written)
}
