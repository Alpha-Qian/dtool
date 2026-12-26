//! 单流与多流（H1 / H2 / H3）4KB 对齐分段下载核心执行引擎。
//!
//! 实现流程：
//! 1. 在任务顶层通过 [`JoinWithCleanup`] 并发驱动无 `spawn` 的协议驱动协程 [`run_protocol_drivers`]
//!    与下载逻辑主体，实现同源 H2 / H3 单连接多路复用与 H1 Keep-Alive 复用；
//! 2. 首请求握手（跨协议多跳重定向、Cookie 传播、连接超时保护、断点续传与 `416` 已完成识别）；
//! 3. 支持单偏移续传与多段离散空洞（`unfinished_ranges`）恢复，以及可选 `.dtool.part` 临时文件原子重命名；
//! 4. 根据文件大小与服务器能力决定进入 `SingleConnect`（定长 / H1 `chunked` / EOF-FIN 流）或两阶段 `Sniffing`；
//! 5. 嗅探成功切入 `MutiConnect`，按 4KB 对齐并发拉取剩余区间：
//!    - H1 保留双缓冲向量化接收 `read_vectored((work_buf.uninit(), (next_buf,)))` 与 Keep-Alive 复用；
//!    - H2 / H3 在同源多路复用连接上以 0 RTT 并发开启多条 `Range` 流（超对端并发上限时自动扩容连接），
//!      嗅探收缩首流时由 `Drop` 自动发 `RST_STREAM(CANCEL)` / `STOP_SENDING` 而不中断底层多路复用连接；
//! 6. 所有写入句柄由 RAII [`WriteHandleGuard`] 托管，确保超时或外部取消时零句柄与零缓冲泄漏。

use std::cell::{RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::Duration;

use compio::buf::{BufResult, IntoInner, IoBufMut};
use compio::fs::{File, OpenOptions};
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use futures::future::{Either, select};
use futures::stream::{FuturesUnordered, StreamExt};
use http::Uri;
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
use crate::headers_dsl::RequestHeaders;
use crate::page_alloc::io_vector::WriteBuf;
use crate::page_alloc::{MemPool, align_up_4k};
use crate::transport::chunk_transport::ChunkedDecoder;
use crate::transport::client_session::{
    DnsCache, DriverChannel, ExchangeBody, ExchangeResult, SessionContext, TaskSessions,
    exchange_with_redirects, recycle_exchange_body_on_discard, run_protocol_drivers,
};
use crate::transport::cookie_interface::CookieJar;
use crate::transport::h2::{H2Config, H2Error, H2ResponseStream};
use crate::transport::h3::{H3Config, H3Error, H3ResponseStream};
use crate::transport::header_praser::{
    DefaultHeaderStrategy, HeaderError, HeaderStrategy, PackedTaskMeta,
};
use crate::transport::http_methods::H1Error;
use crate::transport::interface::{DNS, HttpVersion, TransportProvider};
use crate::transport::prase_headers::infer_filename_from_uri;
use crate::transport::tls::TlsError;
use crate::utils::future::JoinWithCleanup;
use crate::utils::type_alias::TaskId;
use crate::write_client::handle_client::{WriteHandleGuard, push_buffer_and_maybe_wake};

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

/// 在单线程 `compio` 结构化并发协程间零拷贝共享的任务上下文（全部基于栈生命周期借用与 `UnsafeCell`）。
struct SharedRuntime<'a, C, D, T: TransportProvider, E, P> {
    client: &'a ClientInner<C, D, T>,
    error_hook: &'a RefCell<E>,
    progress_hook: &'a RefCell<P>,
    dns_cache: &'a UnsafeCell<DnsCache>,
    sessions: &'a UnsafeCell<TaskSessions<T::H1Stream>>,
    drivers: &'a UnsafeCell<DriverChannel<T::H2Read, T::H2Write>>,
    config: &'a DownloadConfig,
}

impl<C, D, T: TransportProvider, E, P> Clone for SharedRuntime<'_, C, D, T, E, P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C, D, T: TransportProvider, E, P> Copy for SharedRuntime<'_, C, D, T, E, P> {}

impl<'a, C, D, T: TransportProvider, E, P> SharedRuntime<'a, C, D, T, E, P> {
    fn session_ctx(&self) -> SessionContext<'a, C, D, T, E> {
        let idle_ms = self
            .config
            .read_timeout
            .or(self.config.connect_timeout)
            .map_or(30_000, |d| (d.as_millis() as u64).max(5_000));
        SessionContext {
            dns: &self.client.dns,
            transport: &self.client.connector,
            cookie_jar: &self.client.cookie_jar,
            mem_pool: &self.client.mem_pool,
            dns_cache: self.dns_cache,
            sessions: self.sessions,
            drivers: self.drivers,
            error_hook: self.error_hook,
            http_version: self.config.http_version,
            h2_max_tcp_connections: self.config.h2_max_tcp_connections,
            tls_config: &self.config.tls,
            h2_config: H2Config::default(),
            h3_config: H3Config {
                max_idle_timeout_ms: idle_ms,
                ..H3Config::default()
            },
            buffer_size: align_up_4k(self.config.buffer_size.max(ALIGN as usize)),
            user_agent: self.config.user_agent.as_deref(),
            max_redirects: self.config.max_redirects,
        }
    }
}

/// 单任务执行期间的区间与进度状态容器（供同一任务的多个分段协程同步协作）。
struct SharedTaskRanges {
    /// 当前已分配给活跃工作协程、正在下载中的区间集合（100% 为活跃区间，供二分窃取与进度推进）
    ranges: DownloadTasks,
    /// 超出 `max_connections` 上限暂存的纯空闲待领半开区间 `[start, end)`（不提前占用 `DownloadTasks` 槽位，
    /// 由完成当前分段的工作协程整块认领后才注册进 `ranges` 转为活跃区间）
    pending_ranges: VecDeque<(u64, u64)>,
    /// 记录发生磁盘写入或刷盘失败的区间 `[start, end)`，在汇总失败断点时并入未完成区间，
    /// 彻底杜绝写盘失败却因已 `advance_range` 导致断点虚报 100% 完成的数据损坏
    dirty_ranges: Vec<(u64, u64)>,
    mode: ConnectionMode,
    /// 记录是否已成功切入多流分段（用于允许完成分段的协程参与动态二分窃取）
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
            pending_ranges: VecDeque::new(),
            dirty_ranges: Vec::new(),
            mode: ConnectionMode::SingleConnect,
            multi_enabled: false,
            aborted: false,
            downloaded_bytes: initial_downloaded,
            total_bytes,
            active_connections: 0,
        }
    }

    fn record_dirty_range(&mut self, start: u64, end: u64) {
        if start < end {
            self.dirty_ranges.push((start, end));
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

    fn sync_muti_connect(&self, state: &SharedTaskRanges) {
        if let Some(idx) = self.index {
            let mut segs = Slab::with_capacity(state.ranges.len() + state.pending_ranges.len());
            for r in state.ranges.iter_ranges() {
                segs.insert(Segment {
                    remain: r.remain,
                    end: r.end,
                });
            }
            for &(s, e) in &state.pending_ranges {
                if let Some(remain) = e.checked_sub(s).and_then(std::num::NonZero::new) {
                    segs.insert(Segment { remain, end: e });
                }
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

/// 维护活跃流计数器的 RAII 守卫，确保协程正常结束、报错或取消时计数准确归零。
struct ActiveConnGuard<'a> {
    state: &'a UnsafeCell<SharedTaskRanges>,
}

impl<'a> ActiveConnGuard<'a> {
    fn enter(state: &'a UnsafeCell<SharedTaskRanges>) -> Self {
        {
            // SAFETY: 单线程同步递增活跃流计数。
            let st = unsafe { &mut *state.get() };
            st.active_connections += 1;
        }
        Self { state }
    }
}

impl Drop for ActiveConnGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: 单线程同步递减活跃流计数。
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
fn report_progress<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    task_state: &UnsafeCell<SharedTaskRanges>,
    delta: u64,
) where
    T: TransportProvider,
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
    rt.progress_hook.borrow_mut().on_progress(snapshot);
}

/// 单流（Chunked / EOF-FIN）路径使用的进度上报辅助函数。
fn report_direct_progress<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    active_connections: usize,
) where
    T: TransportProvider,
    P: ProgressHook,
{
    let snapshot = DownloadProgress {
        downloaded_bytes,
        total_bytes,
        active_connections,
    };
    rt.progress_hook.borrow_mut().on_progress(snapshot);
}

/// 发起一次带超时、跨协议重定向与 Cookie 支持的请求，并在校验失败时自动回收池化缓冲。
async fn request_with_redirects<C, D, T, E, P, R>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    url: Uri,
    send_headers: &RequestHeaders,
    allow_idle_h1_reuse: bool,
    on_response: impl FnOnce(
        Uri,
        Uri,
        HttpVersion,
        u16,
        &[httparse::Header<'_>],
    ) -> Result<R, DownloadError>,
) -> Result<(ExchangeBody<T::H1Stream>, R), DownloadError>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
{
    let session_ctx = rt.session_ctx();
    let ex: ExchangeResult<T::H1Stream> = with_opt_timeout(
        rt.config.connect_timeout,
        "连接与响应头读取",
        Box::pin(exchange_with_redirects(
            &session_ctx,
            url,
            send_headers,
            allow_idle_h1_reuse,
        )),
    )
    .await??;

    let raw_hdrs = ex.head.as_raw_headers();
    match on_response(
        ex.final_url,
        ex.persistent_url,
        ex.head.version,
        ex.head.status,
        &raw_hdrs,
    ) {
        Ok(parsed) => Ok((ex.body, parsed)),
        Err(e) => {
            recycle_exchange_body_on_discard(ex.body, &rt.client.mem_pool);
            Err(e)
        }
    }
}

/// 从活跃 `DownloadTasks`、尚未认领的空闲区间 `pending` 与写入失败脏区间集合 `dirty`
/// 收集所有未完成半开区间，按起点升序排列并合并相邻/重叠区间。
fn collect_unfinished_ranges(
    tasks: &DownloadTasks,
    pending: impl IntoIterator<Item = (u64, u64)>,
    dirty: &[(u64, u64)],
) -> Vec<(u64, u64)> {
    let mut raw: Vec<(u64, u64)> = tasks
        .iter_ranges()
        .map(|r| (r.process(), r.end))
        .chain(pending)
        .chain(dirty.iter().copied())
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

/// 计算断点续传所需的本地文件最小已落盘字节长度，防止文件缺失或被截断时被 `set_len` 静默填零。
fn required_resume_file_len(
    downloaded_offset: u64,
    unfinished_ranges: &[(u64, u64)],
    file_size: Option<u64>,
) -> u64 {
    if unfinished_ranges.is_empty() {
        return downloaded_offset;
    }
    let has_data_after_first_hole = unfinished_ranges.len() > 1
        || unfinished_ranges
            .last()
            .is_some_and(|&(_, end)| file_size.is_some_and(|fs| end < fs));
    if has_data_after_first_hole {
        file_size
            .unwrap_or(downloaded_offset)
            .max(downloaded_offset)
    } else {
        unfinished_ranges[0].0.max(downloaded_offset)
    }
}

/// 尝试以 Direct I/O 标志打开同路径的辅助写盘句柄（Windows `FILE_FLAG_NO_BUFFERING` / Linux `O_DIRECT`）。
///
/// 仅用于 4096 字节地址、偏移与长度均对齐的内存页块；若当前平台或文件系统不支持则静默返回 `None` 回退普通缓冲写入。
async fn open_direct_io_file(path: &Path) -> Option<File> {
    #[cfg(windows)]
    {
        // Win32 `FILE_FLAG_NO_BUFFERING` (0x2000_0000)，与 `compio` 默认 `FILE_FLAG_OVERLAPPED` 自动组合
        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING)
            .open(path)
            .await
            .ok()
    }
    #[cfg(target_os = "linux")]
    {
        #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
        const O_DIRECT: i32 = 0x10000;
        #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
        const O_DIRECT: i32 = 0x4000;
        OpenOptions::new()
            .write(true)
            .custom_flags(O_DIRECT)
            .open(path)
            .await
            .ok()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = path;
        None
    }
}

/// 确保任务结束或被外部取消时，将 H2 / H3 会话内空闲的 4KB 地址对齐页全部归还 `MemPool`。
struct SessionPageReclaimGuard<'a, H1St> {
    sessions: &'a UnsafeCell<TaskSessions<H1St>>,
    mem_pool: &'a UnsafeCell<MemPool>,
}

impl<H1St> Drop for SessionPageReclaimGuard<'_, H1St> {
    fn drop(&mut self) {
        // SAFETY: 单线程同步回收 H2 / H3 会话内残留的空闲 4KB 对齐页到 `MemPool`。
        unsafe { (&mut *self.sessions.get()).drain_session_pages_into(self.mem_pool) };
    }
}

/// 顶层单任务下载入口：在单任务作用域内使用 [`JoinWithCleanup`] 并发驱动协议驱动协程与任务主体（零 `spawn`）。
pub(crate) async fn execute_download_task<C, D, T, E, P>(
    client: &ClientInner<C, D, T>,
    error_hook: &RefCell<E>,
    progress_hook: &RefCell<P>,
    config: &DownloadConfig,
    packed: PackedTaskMeta,
    output_target: OutputTarget,
) -> Result<DownloadReport, TaskFailure>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    let dns_cache = UnsafeCell::new(Vec::new());
    let sessions = UnsafeCell::new(TaskSessions::new());
    let drivers = UnsafeCell::new(DriverChannel::new());
    let _reclaim_guard = SessionPageReclaimGuard {
        sessions: &sessions,
        mem_pool: &client.mem_pool,
    };

    let rt = SharedRuntime {
        client,
        error_hook,
        progress_hook,
        dns_cache: &dns_cache,
        sessions: &sessions,
        drivers: &drivers,
        config,
    };

    JoinWithCleanup::new(
        run_protocol_drivers(&drivers),
        Box::pin(execute_download_task_inner(rt, packed, output_target)),
        || {
            // SAFETY: 任务完成、报错或被外部取消时，单线程同步通知所有 H2/H3 会话与驱动协程退出。
            unsafe {
                (&mut *sessions.get()).shutdown_all();
                (&mut *drivers.get()).request_shutdown();
            }
        },
    )
    .await
}

/// 执行完整的单任务下载流程（握手 -> 准备文件 -> 单流或两阶段嗅探多流 / 空洞续传 -> 落盘同步与原子重命名）。
async fn execute_download_task_inner<C, D, T, E, P>(
    rt: SharedRuntime<'_, C, D, T, E, P>,
    mut packed: PackedTaskMeta,
    output_target: OutputTarget,
) -> Result<DownloadReport, TaskFailure>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    // 0. 握手前先校验断点续传所需的本地文件是否存在且长度足够；
    //    若本地文件已被删除或截断，立即重置为从 0 开始下载，绝不静默填零或按 416 误判完成
    let mut force_restart_from_zero = false;
    if (packed.downloaded_offset > 0 || !packed.unfinished_ranges.is_empty())
        && let OutputTarget::File(ref target_path) = output_target
    {
        let required_len = required_resume_file_len(
            packed.downloaded_offset,
            &packed.unfinished_ranges,
            packed.file_size,
        );
        let candidate_path = if rt.config.use_part_file {
            let part = part_file_path(target_path);
            if part.exists() {
                part
            } else {
                target_path.clone()
            }
        } else {
            target_path.clone()
        };
        let actual_len = std::fs::metadata(&candidate_path).ok().map(|m| m.len());
        if actual_len.is_none_or(|len| len < required_len) {
            packed.downloaded_offset = 0;
            packed.unfinished_ranges.clear();
            force_restart_from_zero = true;
        }
    }

    // 1. 首请求握手（若断点续传遭遇 ETag/Last-Modified 不匹配，则自动清空偏移与空洞列表从 0 重新握手）
    let (strategy, http_version, body0) = loop {
        let (req_url, req_headers) = DefaultHeaderStrategy::resume_download(&packed);
        let packed_attempt = packed.clone();

        let req_res = request_with_redirects(
            &rt,
            req_url,
            &req_headers,
            false,
            |final_url, persistent_url, version, status, hdrs| {
                let strat = DefaultHeaderStrategy::from_full_response_header(
                    packed_attempt,
                    final_url,
                    persistent_url,
                    status,
                    hdrs,
                )
                .map_err(DownloadError::from)?;
                Ok((strat, version))
            },
        )
        .await;

        match req_res {
            Ok((body, (mut strat, version))) => {
                if force_restart_from_zero {
                    strat.restarted_from_zero = true;
                }
                break (strat, version, body);
            }
            Err(DownloadError::Transport(TransportError::Header(
                HeaderError::ValidatorMismatch,
            ))) if packed.downloaded_offset > 0 || !packed.unfinished_ranges.is_empty() => {
                rt.error_hook
                    .borrow_mut()
                    .record_inner_error(DownloadError::ValidatorMismatch);
                packed.downloaded_offset = 0;
                packed.unfinished_ranges.clear();
                packed.etag = None;
                packed.last_modified = None;
                packed.file_size = None;
                force_restart_from_zero = true;
                continue;
            }
            Err(e) => {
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
        recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
        return Err(TaskUninitedError::from(DownloadError::Io(e)).into());
    }

    let has_holes = !strategy.packed.unfinished_ranges.is_empty();
    let is_resuming = (strategy.effective_start_offset() > 0 || has_holes)
        && !strategy.restarted_from_zero();

    let (working_path, need_rename_part) = if rt.config.use_part_file {
        let part = part_file_path(&output_path);
        if is_resuming && !part.exists() && output_path.exists() {
            (output_path.clone(), false)
        } else {
            (part, true)
        }
    } else {
        (output_path.clone(), false)
    };

    let start_offset = strategy.effective_start_offset();

    // 续传路径二次防线：确认打开前磁盘上的工作文件确实存在且长度不小于已假定落盘偏移，
    // 防止目录模式续传或握手期间外部截断文件导致 `set_len` 静默填零甚至 `416` 误判完成
    if is_resuming {
        let min_existing = required_resume_file_len(
            start_offset,
            &strategy.packed.unfinished_ranges,
            strategy.file_size(),
        );
        let actual_len = std::fs::metadata(&working_path).ok().map(|m| m.len());
        if actual_len.is_none_or(|len| len < min_existing) {
            recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
            let mut reset_cp = strategy.into_data();
            reset_cp.downloaded_offset = 0;
            reset_cp.unfinished_ranges.clear();
            return Err(TaskInitedError {
                source: DownloadError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "本地续传文件 {} 缺失或长度不足（期望至少 {} 字节，实际 {:?} 字节）",
                        working_path.display(),
                        min_existing,
                        actual_len
                    ),
                )),
                checkpoint: reset_cp,
                output_path: Some(output_path),
            }
            .into());
        }
    }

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
            recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
            return Err(TaskUninitedError::from(DownloadError::Io(e)).into());
        }
    };

    // 若已知文件总大小，预置目标文件长度以便多流随机偏移向量化落盘
    if let Some(total_size) = strategy.file_size()
        && let Err(e) = file.set_len(total_size).await
    {
        recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
        return Err(TaskInitedError {
            source: DownloadError::Io(e),
            checkpoint: strategy.into_data(),
            output_path: Some(output_path),
        }
        .into());
    }

    // 尝试打开同路径 Direct I/O 句柄，专供 4KB 地址、偏移与长度均对齐的内存页块使用
    let direct_file = open_direct_io_file(&working_path).await;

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
        )
        .with_direct_file(direct_file),
    );
    let task_id = task_slot.task_id();

    // 3. 处理 0 字节文件或 `416` 识别已完成快速路径
    if !strategy.is_chunked()
        && !has_holes
        && strategy.file_size() == Some(start_offset)
    {
        recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
        if let Some(f) = task_slot.clone_file() {
            let _ = f.sync_data().await;
        }
        task_slot.release();
        if need_rename_part
            && let Err(e) = rename_part_to_target(&working_path, &output_path)
        {
            return Err(TaskInitedError {
                source: DownloadError::Io(e),
                checkpoint: strategy.into_data(),
                output_path: Some(output_path),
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
            http_version,
            total_bytes: start_offset,
            mode: ConnectionMode::SingleConnect,
            suggested_filename,
            checkpoint,
            restarted_from_zero,
        });
    }

    // 4. 分支 A：HTTP/1.1 Transfer-Encoding: chunked（原地解码 + 4KB 聚合落盘，多空洞续传禁止进入）
    if !has_holes
        && strategy.is_chunked()
        && matches!(body0, ExchangeBody::H1 { .. })
    {
        let ExchangeBody::H1 {
            stream: stream0,
            head_buf,
            head_len,
            ..
        } = body0
        else {
            unreachable!()
        };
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

        return finalize_unknown_length_download(
            written_res,
            &mut task_slot,
            need_rename_part,
            &working_path,
            output_path,
            start_offset,
            http_version,
            strategy,
        )
        .await;
    }

    // 5. 分支 B：未知总长度（H1 读至 EOF，或 H2/H3 读至 END_STREAM / FIN）
    let Some(file_size) = strategy.file_size() else {
        task_slot.mark_single_connect(start_offset);
        let written_res = run_eof_single_stream(&rt, body0, task_id, start_offset).await;

        return finalize_unknown_length_download(
            written_res,
            &mut task_slot,
            need_rename_part,
            &working_path,
            output_path,
            start_offset,
            http_version,
            strategy,
        )
        .await;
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

        let (range_idx_0, direct_jobs) = {
            // SAFETY: 单线程同步注册全部未完成区间，并严格按 `max_connections` 上限分配初始并发工作协程，
            // 超出并发上限的空洞子分段存入 `pending_ranges`，由完成当前分段的工作协程接力认领。
            let st = unsafe { &mut *task_state.get() };
            let idx0 = st
                .ranges
                .insert_range(s0, e0)
                .expect("空洞首区间必然非空");
            let max_extra_workers = rt.config.max_connections.saturating_sub(1);
            let mut direct = Vec::with_capacity(max_extra_workers);
            let other_holes = &holes[1..];
            if !other_holes.is_empty() {
                let per_hole_max = if max_extra_workers == 0 {
                    1
                } else {
                    (max_extra_workers / other_holes.len()).max(1)
                };
                for &(hs, he) in other_holes {
                    let sub_segs = plan_aligned_segments(
                        hs,
                        he,
                        per_hole_max,
                        rt.config.min_segment_size,
                    );
                    for (ss, se) in sub_segs {
                        if ss >= se {
                            continue;
                        }
                        if direct.len() < max_extra_workers {
                            if let Some(idx) = st.ranges.insert_range(ss, se) {
                                direct.push(idx);
                            }
                        } else {
                            st.pending_ranges.push_back((ss, se));
                        }
                    }
                }
            }
            let total_workers = 1 + direct.len();
            if total_workers > 1 || rt.config.max_connections > 1 || !st.pending_ranges.is_empty() {
                st.multi_enabled = true;
                st.mode = if total_workers > 1 {
                    ConnectionMode::MutiConnect(total_workers)
                } else {
                    ConnectionMode::SingleConnect
                };
            }
            (idx0, direct)
        };

        {
            // SAFETY: 单线程同步刷新 `Slab<Task>` 状态。
            let st = unsafe { &*task_state.get() };
            task_slot.sync_muti_connect(st);
        }

        let workers = FuturesUnordered::new();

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
                    body: body0,
                },
            )
        });

        for idx in direct_jobs {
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

        let extra_stealers = rt.config.max_connections.saturating_sub(workers.len());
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
            // SAFETY: 单线程同步插入首流覆盖的全区间 `[start_offset, file_size)`。
            let st = unsafe { &mut *task_state.get() };
            st.ranges
                .insert_range(start_offset, file_size)
                .expect("start_offset < file_size 已在上方检查")
        };

        let requested_len_0 = file_size - start_offset;

        if !can_sniff {
            task_slot.mark_single_connect(start_offset);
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
                        body: body0,
                    },
                )
            });
            workers
                .next()
                .await
                .expect("单流 workers 包含首流")
                .map(|()| ConnectionMode::SingleConnect)
        } else {
            // 两阶段并发嗅探：流 1 立即在结构化并发集合中开跑，同时流 2 发起 Range 探测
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
                        body: body0,
                    },
                )
            });

            let (probe_start, probe_end) = planned[1];
            let sniffer_fut = pin!(dial_range_stream(&rt, &strategy, probe_start, probe_end));

            match select(workers.next(), sniffer_fut).await {
                Either::Left((first_res, _dropped_sniffer)) => {
                    task_slot.mark_single_connect(file_size);
                    first_res
                        .expect("workers 包含首流")
                        .map(|()| ConnectionMode::SingleConnect)
                }
                Either::Right((sniff_res, pending_next)) => {
                    drop(pending_next);
                    match sniff_res {
                        Err(sniff_err) => {
                            task_slot.mark_single_connect(start_offset);
                            rt.error_hook.borrow_mut().record_inner_error(sniff_err);
                            workers
                                .next()
                                .await
                                .expect("首流仍在 workers 中")
                                .map(|()| ConnectionMode::SingleConnect)
                        }
                        Ok(body2) => {
                            let p1_opt = {
                                // SAFETY: 单线程同步读取流 1 进度。
                                let st = unsafe { &*task_state.get() };
                                st.ranges.current_pos(range_idx_0)
                            };

                            if let Some(p1) = p1_opt {
                                if p1 <= probe_start {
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
                                        task_slot.sync_muti_connect(st);
                                        (idx1, extras)
                                    };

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
                                                body: body2,
                                            },
                                        )
                                    });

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
                                    recycle_exchange_body_on_discard(body2, &rt.client.mem_pool);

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
                                            task_slot.sync_muti_connect(st);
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
                                recycle_exchange_body_on_discard(body2, &rt.client.mem_pool);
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
                        output_path: Some(output_path),
                    }
                    .into());
                }
            }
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
                    output_path: Some(output_path),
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
                http_version,
                total_bytes: file_size,
                mode,
                suggested_filename,
                checkpoint,
                restarted_from_zero,
            })
        }
        Err(err) => {
            if let Some(f) = task_slot.clone_file() {
                let _ = f.sync_data().await;
            }
            let mut checkpoint = strategy.into_data();
            let st = task_state.into_inner();
            let unfinished = collect_unfinished_ranges(
                &st.ranges,
                st.pending_ranges.iter().copied(),
                &st.dirty_ranges,
            );
            let safe_prefix = if unfinished.is_empty() && matches!(err, DownloadError::Io(_)) {
                // 兜底防御：若发生磁盘 I/O 错误但未收集到脏区间，保守回退至本次任务起点，绝不虚报 100% 完成
                start_offset.min(file_size)
            } else {
                unfinished.first().map_or(file_size, |&(s, _)| s)
            };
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
                output_path: Some(output_path),
            }
            .into())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalize_unknown_length_download(
    written_res: Result<u64, DownloadError>,
    task_slot: &mut TaskSlotGuard<'_>,
    need_rename_part: bool,
    working_path: &Path,
    output_path: PathBuf,
    start_offset: u64,
    http_version: HttpVersion,
    strategy: DefaultHeaderStrategy,
) -> Result<DownloadReport, TaskFailure> {
    match written_res {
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
                        output_path: Some(output_path),
                    }
                    .into());
                }
            }
            task_slot.release();
            if need_rename_part
                && let Err(e) = rename_part_to_target(working_path, &output_path)
            {
                let mut cp = strategy.into_data();
                cp.downloaded_offset = start_offset + written;
                return Err(TaskInitedError {
                    source: DownloadError::Io(e),
                    checkpoint: cp,
                    output_path: Some(output_path),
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
                http_version,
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
            output_path: Some(output_path),
        }
        .into()),
    }
}

/// 同构分段工作协程的启动模式，用于将各类分段流统一放入零 `Rc` 栈借用 [`FuturesUnordered`]。
enum WorkerInit<H1St> {
    /// 首流直接消费已握手的响应体（首段不重连，完成后若已开启多流则参与窃取）
    ExistingDirect {
        range_index: RangeKey,
        start_pos: u64,
        requested_len: u64,
        body: ExchangeBody<H1St>,
    },
    /// 在已握手的分段流上运行（支持断流退避重试，完成后参与窃取）
    ExistingWithRetry {
        range_index: RangeKey,
        initial_start: u64,
        requested_len: u64,
        body: ExchangeBody<H1St>,
    },
    /// 新建/多路复用 Range 请求拉取指定区间（支持断流退避重试，完成后参与窃取）
    DialRange {
        range_index: RangeKey,
    },
    /// 无初始区间，直接进入动态二分窃取循环
    StealOnly,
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
async fn run_segment_worker<'a, C, D, T, E, P>(
    rt: SharedRuntime<'a, C, D, T, E, P>,
    task_state: &'a UnsafeCell<SharedTaskRanges>,
    strategy: &'a DefaultHeaderStrategy,
    task_id: TaskId,
    init: WorkerInit<T::H1Stream>,
) -> Result<(), DownloadError>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    enum RetryPolicy {
        None,
        ResetFromZero,
        InAttempt { attempt: usize, dial_end: u64 },
    }

    enum WorkerStep<H1St> {
        StreamExisting {
            range_index: RangeKey,
            start: u64,
            requested_len: u64,
            body: ExchangeBody<H1St>,
            retry_policy: RetryPolicy,
        },
        DialWithRetries {
            range_index: RangeKey,
            attempt: usize,
        },
        Steal,
    }

    let max_attempts = rt.config.max_retries.saturating_add(1);
    let mut step = match init {
        WorkerInit::ExistingDirect {
            range_index,
            start_pos,
            requested_len,
            body,
        } => WorkerStep::StreamExisting {
            range_index,
            start: start_pos,
            requested_len,
            body,
            retry_policy: RetryPolicy::None,
        },
        WorkerInit::ExistingWithRetry {
            range_index,
            initial_start,
            requested_len,
            body,
        } => WorkerStep::StreamExisting {
            range_index,
            start: initial_start,
            requested_len,
            body,
            retry_policy: RetryPolicy::ResetFromZero,
        },
        WorkerInit::DialRange { range_index } => WorkerStep::DialWithRetries {
            range_index,
            attempt: 0,
        },
        WorkerInit::StealOnly => WorkerStep::Steal,
    };

    loop {
        match step {
            WorkerStep::StreamExisting {
                range_index,
                start,
                requested_len,
                body,
                retry_policy,
            } => {
                match stream_range_on_existing(
                    &rt,
                    task_state,
                    range_index,
                    start,
                    requested_len,
                    body,
                    task_id,
                )
                .await
                {
                    Ok(()) => {
                        step = WorkerStep::Steal;
                    }
                    Err(err) => match retry_policy {
                        RetryPolicy::None => {
                            // 若首流已成功切入多流分段（证明服务端支持 Range）且遇可重试瞬断错误，
                            // 允许流 1 按多流策略重连续下剩余区间，避免单次瞬断打断整个多流任务
                            let can_retry_as_multi = !is_fatal_non_retryable(&err) && {
                                // SAFETY: 单线程同步查询任务多流状态与剩余字节。
                                let st = unsafe { &*task_state.get() };
                                st.multi_enabled
                                    && !st.aborted
                                    && st.ranges.remaining(range_index) > 0
                            };
                            if can_retry_as_multi {
                                rt.error_hook.borrow_mut().record_inner_error(err);
                                step = WorkerStep::DialWithRetries {
                                    range_index,
                                    attempt: 0,
                                };
                            } else {
                                return Err(err);
                            }
                        }
                        RetryPolicy::ResetFromZero => {
                            if is_fatal_non_retryable(&err) {
                                // SAFETY: 遇到致命不可重试错误立即置位中止标志。
                                unsafe { (&mut *task_state.get()).aborted = true };
                                return Err(err);
                            }
                            rt.error_hook.borrow_mut().record_inner_error(err);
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
                                step = WorkerStep::Steal;
                            }
                        }
                        RetryPolicy::InAttempt { attempt, dial_end } => {
                            if is_fatal_non_retryable(&err) {
                                // SAFETY: 致命错误立即置位中止标志。
                                unsafe { (&mut *task_state.get()).aborted = true };
                                return Err(err);
                            }
                            let last_err_msg = err.to_string();
                            rt.error_hook.borrow_mut().record_inner_error(err);
                            let still_remaining = {
                                // SAFETY: 单线程同步检查剩余字节。
                                let st = unsafe { &*task_state.get() };
                                st.ranges.remaining(range_index)
                            };
                            if still_remaining == 0 {
                                step = WorkerStep::Steal;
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
                    step = WorkerStep::Steal;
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
                        step = WorkerStep::Steal;
                        continue;
                    };
                    (r.process(), r.end, st.aborted)
                };
                if aborted || start >= end {
                    step = WorkerStep::Steal;
                    continue;
                }

                let body = match dial_range_stream(&rt, strategy, start, end).await {
                    Ok(v) => v,
                    Err(e) => {
                        if is_fatal_non_retryable(&e) {
                            // SAFETY: 遇到致命不可重试错误立即置位中止标志。
                            unsafe { (&mut *task_state.get()).aborted = true };
                            return Err(e);
                        }
                        let last_err_msg = e.to_string();
                        rt.error_hook.borrow_mut().record_inner_error(e);
                        if attempt + 1 >= max_attempts {
                            // SAFETY: 重试耗尽立即置位中止标志。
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
                    body,
                    retry_policy: RetryPolicy::InAttempt {
                        attempt,
                        dial_end: end,
                    },
                };
            }
            WorkerStep::Steal => {
                let next_key = {
                    // SAFETY: 单线程同步优先认领待处理空洞队列，其次尝试二分窃取最大剩余分段。
                    let st = unsafe { &mut *task_state.get() };
                    if st.aborted || !st.multi_enabled {
                        return Ok(());
                    }
                    let mut picked: Option<RangeKey> = None;
                    // 1. 优先整块认领空闲待领队列中的未分配区间，认领后才注册进活跃 `DownloadTasks`
                    while let Some((s, e)) = st.pending_ranges.pop_front() {
                        if let Some(k) = st.ranges.insert_range(s, e) {
                            picked = Some(k);
                            break;
                        }
                    }
                    // 2. 空闲队列耗尽后，再从活跃 `DownloadTasks` 中二分窃取剩余量最大区间的后半段
                    if picked.is_none()
                        && let Some((split_key, _, _)) = st
                            .ranges
                            .try_split_largest_aligned(rt.config.min_segment_size)
                    {
                        picked = Some(split_key);
                    }
                    if picked.is_some() {
                        match st.mode {
                            ConnectionMode::SingleConnect => {
                                st.mode = ConnectionMode::MutiConnect(2);
                            }
                            ConnectionMode::MutiConnect(ref mut count) => {
                                *count += 1;
                            }
                        }
                    }
                    picked
                };

                let Some(new_idx) = next_key else {
                    return Ok(());
                };

                // `dial_range_stream` 内部自动优先复用 H2 多路复用会话、H3 多路复用会话或 H1 Keep-Alive 空闲流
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

/// 发起一次分段 `Range` 请求并校验 `206 Partial Content`、`Content-Range` 及 `ETag`/`Last-Modified`。
///
/// 底层自动走同源 H2/H3 0-RTT 多路复用或 H1 Keep-Alive 复用，容量满或断连时自动扩容新连接。
async fn dial_range_stream<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    strategy: &DefaultHeaderStrategy,
    start: u64,
    end: u64,
) -> Result<ExchangeBody<T::H1Stream>, DownloadError>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
{
    let (url, headers) = strategy.build_part_header(start, end);
    let (body, ()) = request_with_redirects(
        rt,
        url,
        &headers,
        true,
        |_final_url, _persistent_url, _version, status, hdrs| {
            strategy
                .check_part_header(start, end, status, hdrs)
                .map_err(DownloadError::from)
        },
    )
    .await?;
    Ok(body)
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
                (400..500).contains(code) && !matches!(code, 408 | 429)
            }
        },
        DownloadError::Transport(TransportError::HeaderDsl(_)) => true,
        DownloadError::Transport(TransportError::H1(
            H1Error::MaxRedirect(_)
            | H1Error::HeadTooLarge
            | H1Error::InvalidUrl
            | H1Error::HeaderDsl(_),
        )) => true,
        DownloadError::Transport(TransportError::Tls(
            TlsError::AlpnMismatch { .. } | TlsError::CertLoad(_) | TlsError::InvalidHost,
        )) => true,
        DownloadError::Transport(TransportError::H2(
            H2Error::InvalidUrl | H2Error::InvalidHeader(_) | H2Error::HeaderDsl(_),
        )) => true,
        DownloadError::Transport(TransportError::H3(
            H3Error::UnsupportedScheme(_)
            | H3Error::InvalidUrl
            | H3Error::InvalidHeader(_)
            | H3Error::HeaderDsl(_)
            | H3Error::Tls(_),
        )) => true,
        _ => false,
    }
}

/// 统一分发定长分段的响应体接收（H1 走双缓冲向量化接收 + Keep-Alive 归还；H2 / H3 走 4KB 对齐多路复用流接收）。
#[allow(clippy::too_many_arguments)]
async fn stream_range_on_existing<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    task_state: &UnsafeCell<SharedTaskRanges>,
    range_index: RangeKey,
    start_pos: u64,
    requested_len: u64,
    body: ExchangeBody<T::H1Stream>,
    task_id: TaskId,
) -> Result<(), DownloadError>
where
    T: TransportProvider,
    P: ProgressHook,
{
    match body {
        ExchangeBody::H1 {
            stream,
            head_buf,
            head_len,
            connection_close,
            origin,
        } => {
            let idle = stream_range_h1(
                rt,
                task_state,
                range_index,
                start_pos,
                requested_len,
                connection_close,
                stream,
                head_buf,
                head_len,
                task_id,
            )
            .await?;
            if let Some(reusable) = idle {
                // SAFETY: 单线程同步将完好空闲的 HTTP/1.1 Keep-Alive 流放回连接池供后续窃取复用。
                unsafe { (&mut *rt.sessions.get()).put_idle_h1(origin, reusable) };
            }
            Ok(())
        }
        ExchangeBody::H2(h2_stream) => {
            stream_range_h2(
                rt,
                task_state,
                range_index,
                start_pos,
                h2_stream,
                task_id,
            )
            .await
        }
        ExchangeBody::H3(h3_stream) => {
            stream_range_h3(
                rt,
                task_state,
                range_index,
                start_pos,
                h3_stream,
                task_id,
            )
            .await
        }
    }
}

/// HTTP/3 零多余拷贝定长分段接收循环：
///
/// 底层 `quiche::h3::Connection::recv_body` 已将响应体直接写入 `MemPool` 的 4KB 地址对齐 [`PinData`] 内存页，
/// 此处直接零拷贝接管整页所有权并提交给 [`WriteHandle`] 优先走 Direct I/O 落盘，完成后自动归还 `MemPool`。
async fn stream_range_h3<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    task_state: &UnsafeCell<SharedTaskRanges>,
    range_index: RangeKey,
    start_pos: u64,
    mut h3_stream: H3ResponseStream,
    task_id: TaskId,
) -> Result<(), DownloadError>
where
    T: TransportProvider,
    P: ProgressHook,
{
    let _conn_guard = ActiveConnGuard::enter(task_state);
    let buf_size = align_up_4k(rt.config.buffer_size.max(ALIGN as usize));

    let mut first_align_remain: usize = if !start_pos.is_multiple_of(ALIGN) {
        ((ALIGN - (start_pos % ALIGN)) as usize).min(buf_size)
    } else {
        0
    };

    let handle_guard = WriteHandleGuard::new(
        &rt.client.writer,
        &rt.client.task_client,
        &rt.client.mem_pool,
        task_id,
        start_pos,
    );
    let handle_index = handle_guard.index();
    let mut advanced_bytes: u64 = 0;

    let loop_res: Result<(), DownloadError> = loop {
        let (remain, aborted) = {
            // SAFETY: 单线程同步查询区间剩余量与中止标志。
            let st = unsafe { &*task_state.get() };
            (st.ranges.remaining(range_index), st.aborted)
        };
        if aborted || remain == 0 {
            break Ok(());
        }

        let (want, is_exact_tail) = if first_align_remain > 0 {
            let need = remain.min(first_align_remain as u64) as usize;
            (need, remain <= need as u64)
        } else {
            let need = remain.min(buf_size as u64) as usize;
            (need, remain <= buf_size as u64)
        };

        let page_res = with_opt_timeout(
            rt.config.read_timeout,
            "响应体读取",
            h3_stream.read_aligned_page(&rt.client.mem_pool, want, is_exact_tail),
        )
        .await;

        let page_opt = match page_res {
            Ok(Ok(opt)) => opt,
            Ok(Err(e)) => break Err(DownloadError::from(e)),
            Err(timeout_err) => break Err(timeout_err),
        };

        let Some(mut page) = page_opt else {
            let cur_rem = {
                // SAFETY: 单线程同步查询剩余量。
                unsafe { (&*task_state.get()).ranges.remaining(range_index) }
            };
            if cur_rem == 0 {
                break Ok(());
            }
            break Err(DownloadError::UnexpectedEof {
                expected: cur_rem,
                actual: 0,
            });
        };

        let (accepted, finished) = {
            // SAFETY: 单线程同步推进区间进度。
            unsafe {
                (&mut *task_state.get())
                    .ranges
                    .advance_range(range_index, page.len())
            }
        };
        advanced_bytes = advanced_bytes.saturating_add(accepted);
        page.truncate(accepted as usize);

        if accepted == 0 {
            // SAFETY: 单线程同步归还多余对齐页。
            unsafe { (&mut *rt.client.mem_pool.get()).recycle_aligned_page(page) };
            break Ok(());
        }

        if let Err(e) = unsafe {
            push_buffer_and_maybe_wake(
                &rt.client.writer.handles,
                &rt.client.writer.channel,
                &rt.client.mem_pool,
                handle_index,
                WriteBuf::Aligned(page),
            )
        } {
            break Err(DownloadError::Io(e));
        }

        if first_align_remain > 0 {
            first_align_remain = first_align_remain.saturating_sub(accepted as usize);
        }
        report_progress(rt, task_state, accepted);

        if finished {
            break Ok(());
        }
    };

    // 释放 H3 响应流（若提前结束或收缩则自动发送 STOP_SENDING 并将流内未读 4KB 页回收进空闲页池）
    drop(h3_stream);

    let flush_res = handle_guard.flush_and_close().await;
    let write_failed = flush_res.is_err() || matches!(loop_res, Err(DownloadError::Io(_)));
    if write_failed && advanced_bytes > 0 {
        // SAFETY: 磁盘写盘或刷盘失败，将本句柄已推进区间记为脏区间以便断点重下，绝不误判已落盘。
        unsafe {
            (&mut *task_state.get())
                .record_dirty_range(start_pos, start_pos.saturating_add(advanced_bytes));
        }
    }
    match (loop_res, flush_res) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(io_err)) => Err(DownloadError::Io(io_err)),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// HTTP/2 零多余拷贝定长分段 4KB 对齐接收循环：
///
/// 底层流式帧解析器已将 DATA 载荷直接解密/写入 `MemPool` 的 4KB 地址对齐 [`PinData`] 内存页，
/// 此处直接零拷贝接管整页所有权并提交给 [`WriteHandle`] 优先走 Direct I/O 落盘，完成后自动归还 `MemPool`。
/// 当区间因两阶段嗅探被收缩完成或提前退出时，释放 `h2_stream` 会自动发送 `RST_STREAM(CANCEL)` 而绝不断开底层共享连接。
async fn stream_range_h2<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    task_state: &UnsafeCell<SharedTaskRanges>,
    range_index: RangeKey,
    start_pos: u64,
    mut h2_stream: H2ResponseStream,
    task_id: TaskId,
) -> Result<(), DownloadError>
where
    T: TransportProvider,
    P: ProgressHook,
{
    let _conn_guard = ActiveConnGuard::enter(task_state);
    let buf_size = align_up_4k(rt.config.buffer_size.max(ALIGN as usize));

    let mut first_align_remain: usize = if !start_pos.is_multiple_of(ALIGN) {
        ((ALIGN - (start_pos % ALIGN)) as usize).min(buf_size)
    } else {
        0
    };

    let handle_guard = WriteHandleGuard::new(
        &rt.client.writer,
        &rt.client.task_client,
        &rt.client.mem_pool,
        task_id,
        start_pos,
    );
    let handle_index = handle_guard.index();
    let mut advanced_bytes: u64 = 0;

    let loop_res: Result<(), DownloadError> = loop {
        let (remain, aborted) = {
            // SAFETY: 单线程同步查询区间剩余量与中止标志。
            let st = unsafe { &*task_state.get() };
            (st.ranges.remaining(range_index), st.aborted)
        };
        if aborted || remain == 0 {
            break Ok(());
        }

        let (want, is_exact_tail) = if first_align_remain > 0 {
            let need = remain.min(first_align_remain as u64) as usize;
            (need, remain <= need as u64)
        } else {
            let need = remain.min(buf_size as u64) as usize;
            (need, remain <= buf_size as u64)
        };

        let page_res = with_opt_timeout(
            rt.config.read_timeout,
            "响应体读取",
            h2_stream.read_aligned_page(&rt.client.mem_pool, want, is_exact_tail),
        )
        .await;

        let page_opt = match page_res {
            Ok(Ok(opt)) => opt,
            Ok(Err(e)) => break Err(DownloadError::from(e)),
            Err(timeout_err) => break Err(timeout_err),
        };

        let Some(mut page) = page_opt else {
            let cur_rem = {
                // SAFETY: 单线程同步查询剩余量。
                unsafe { (&*task_state.get()).ranges.remaining(range_index) }
            };
            if cur_rem == 0 {
                break Ok(());
            }
            break Err(DownloadError::UnexpectedEof {
                expected: cur_rem,
                actual: 0,
            });
        };

        let (accepted, finished) = {
            // SAFETY: 单线程同步推进区间进度。
            unsafe {
                (&mut *task_state.get())
                    .ranges
                    .advance_range(range_index, page.len())
            }
        };
        advanced_bytes = advanced_bytes.saturating_add(accepted);
        page.truncate(accepted as usize);

        if accepted == 0 {
            // SAFETY: 单线程同步归还多余对齐页。
            unsafe { (&mut *rt.client.mem_pool.get()).recycle_aligned_page(page) };
            break Ok(());
        }

        if let Err(e) = unsafe {
            push_buffer_and_maybe_wake(
                &rt.client.writer.handles,
                &rt.client.writer.channel,
                &rt.client.mem_pool,
                handle_index,
                WriteBuf::Aligned(page),
            )
        } {
            break Err(DownloadError::Io(e));
        }

        if first_align_remain > 0 {
            first_align_remain = first_align_remain.saturating_sub(accepted as usize);
        }
        report_progress(rt, task_state, accepted);

        if finished {
            break Ok(());
        }
    };

    // 释放 H2 响应流（若提前结束或收缩则自动发送 RST_STREAM(CANCEL) 并将流内未读 4KB 页回收进空闲页池）
    drop(h2_stream);

    let flush_res = handle_guard.flush_and_close().await;
    let write_failed = flush_res.is_err() || matches!(loop_res, Err(DownloadError::Io(_)));
    if write_failed && advanced_bytes > 0 {
        // SAFETY: 磁盘写盘或刷盘失败，将本句柄已推进区间记为脏区间以便断点重下，绝不误判已落盘。
        unsafe {
            (&mut *task_state.get())
                .record_dirty_range(start_pos, start_pos.saturating_add(advanced_bytes));
        }
    }
    match (loop_res, flush_res) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(io_err)) => Err(DownloadError::Io(io_err)),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// HTTP/1.1 核心单流双缓冲向量化接收循环（保留既有零拷贝与 Keep-Alive 复用路径）。
#[allow(clippy::too_many_arguments)]
async fn stream_range_h1<C, D, T, E, P, St>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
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
    T: TransportProvider,
    St: AsyncRead + AsyncWrite + Unpin,
    P: ProgressHook,
{
    let _conn_guard = ActiveConnGuard::enter(task_state);
    let buf_size = align_up_4k(rt.config.buffer_size.max(ALIGN as usize));

    let mut first_align_target: Option<usize> = if !start_pos.is_multiple_of(ALIGN) {
        Some(((ALIGN - (start_pos % ALIGN)) as usize).min(buf_size))
    } else {
        None
    };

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

    let mut initial_slice = if head_len <= head_buf.len() {
        &head_buf[head_len..]
    } else {
        &[]
    };
    let mut wire_body_bytes: u64 = initial_slice.len() as u64;
    let mut committed_bytes: u64 = 0;
    let mut advanced_bytes: u64 = 0;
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
        let max_need = remain
            .saturating_sub(work_buf.len() as u64)
            .min(usize::MAX as u64) as usize;
        let copy_len = space.min(initial_slice.len()).min(max_need);

        if copy_len > 0 {
            work_buf.extend_from_slice(&initial_slice[..copy_len]);
            initial_slice = &initial_slice[copy_len..];
        }

        if work_buf.len() as u64 >= remain {
            work_buf.truncate(remain as usize);
            let mut push_buf = std::mem::take(&mut work_buf);
            let (accepted, _) = {
                // SAFETY: 单线程同步推进进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            advanced_bytes = advanced_bytes.saturating_add(accepted);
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
            let mut push_buf = std::mem::take(&mut work_buf);
            let (accepted, _) = {
                // SAFETY: 单线程同步推进进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            advanced_bytes = advanced_bytes.saturating_add(accepted);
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
            work_buf =
                unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) };
        }
    }

    // SAFETY: 单线程同步归还 `head_buf`。
    unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf) };

    if let Some(e) = init_err {
        if advanced_bytes > 0 {
            // SAFETY: 中止句柄将丢弃未落盘的首包已推进缓冲，必须记为脏区间以免断点漏下。
            unsafe {
                (&mut *task_state.get())
                    .record_dirty_range(start_pos, start_pos.saturating_add(advanced_bytes));
            }
        }
        // SAFETY: 归还缓冲并中止句柄。
        unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(work_buf) };
        handle_guard.abort_and_close().await;
        return Err(e);
    }

    let mut next_buf = {
        // SAFETY: 单线程同步从池取备用缓冲区。
        unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) }
    };

    let loop_res: Result<(), DownloadError> = loop {
        let (remain, aborted) = {
            // SAFETY: 单线程同步读取区间剩余字节数。
            let st = unsafe { &*task_state.get() };
            (st.ranges.remaining(range_index), st.aborted)
        };

        if aborted || remain == 0 {
            break Ok(());
        }

        if work_buf.len() as u64 >= remain {
            work_buf.truncate(remain as usize);
            let mut push_buf = std::mem::take(&mut work_buf);
            let (accepted, _) = {
                // SAFETY: 单线程同步推进分段进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            advanced_bytes = advanced_bytes.saturating_add(accepted);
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
            let mut push_buf = std::mem::take(&mut work_buf);
            let (accepted, finished) = {
                // SAFETY: 单线程同步推进分段进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            advanced_bytes = advanced_bytes.saturating_add(accepted);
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

        if work_buf.len() == work_buf.capacity() && !work_buf.is_empty() {
            let mut push_buf = std::mem::take(&mut work_buf);
            let (accepted, finished) = {
                // SAFETY: 单线程同步推进分段进度。
                unsafe {
                    (&mut *task_state.get())
                        .ranges
                        .advance_range(range_index, push_buf.len())
                }
            };
            advanced_bytes = advanced_bytes.saturating_add(accepted);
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
            next_buf =
                unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) };
            continue;
        }

        if work_buf.capacity() == 0 {
            // SAFETY: 单线程同步取缓冲。
            work_buf =
                unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) };
        }
        if next_buf.capacity() == 0 {
            // SAFETY: 单线程同步取缓冲。
            next_buf =
                unsafe { (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size) };
        }

        let read_out = with_opt_timeout(
            rt.config.read_timeout,
            "响应体读取",
            stream.read_vectored((work_buf.uninit(), (next_buf,))),
        )
        .await;

        let BufResult(read_res, pair) = match read_out {
            Ok(res) => res,
            Err(timeout_err) => {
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
                break Err(DownloadError::Transport(TransportError::H1(H1Error::Io(e))));
            }
        };

        wire_body_bytes = wire_body_bytes.saturating_add(n as u64);

        if n == 0 {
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

    {
        // SAFETY: 单线程同步归还缓冲区到内存池。
        let pool = unsafe { &mut *rt.client.mem_pool.get() };
        pool.recycle_buffer(work_buf);
        pool.recycle_buffer(next_buf);
    }

    let flush_res = handle_guard.flush_and_close().await;
    let write_failed = flush_res.is_err() || matches!(loop_res, Err(DownloadError::Io(_)));
    if write_failed && advanced_bytes > 0 {
        // SAFETY: 磁盘写盘或刷盘失败，将本句柄已推进区间记为脏区间以便断点重下，绝不误判已落盘。
        unsafe {
            (&mut *task_state.get())
                .record_dirty_range(start_pos, start_pos.saturating_add(advanced_bytes));
        }
    }

    match (loop_res, flush_res) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(io_err)) => Err(DownloadError::Io(io_err)),
        (Ok(()), Ok(())) => {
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

/// 单连接 HTTP/1.1 `Transfer-Encoding: chunked` 流式原地解码下载路径（带 4KB 聚合缓冲）。
async fn run_chunked_single_stream<C, D, T, E, P, St>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    stream: St,
    head_buf: Vec<u8>,
    head_len: usize,
    task_id: TaskId,
    start_pos: u64,
) -> Result<u64, DownloadError>
where
    T: TransportProvider,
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
                {
                    // SAFETY: 错误路径归还残余缓冲。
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
        // SAFETY: 单线程同步归还解码块。
        unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(block) };
    }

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

/// 未知长度响应体下载路径（支持 H1 EOF、H2 END_STREAM 与 H3 FIN）。
async fn run_eof_single_stream<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    body: ExchangeBody<T::H1Stream>,
    task_id: TaskId,
    start_pos: u64,
) -> Result<u64, DownloadError>
where
    T: TransportProvider,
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
    let buf_size = align_up_4k(rt.config.buffer_size.max(ALIGN as usize));

    match body {
        ExchangeBody::H1 {
            mut stream,
            head_buf,
            head_len,
            ..
        } => {
            let mut total_written = 0u64;
            let mut work_buf = {
                // SAFETY: 单线程同步取缓冲并裁剪首包响应体前缀。
                let pool = unsafe { &mut *rt.client.mem_pool.get() };
                let mut b = pool.buffer_with_capacity_exact(buf_size);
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
                    work_buf = unsafe {
                        (&mut *rt.client.mem_pool.get()).buffer_with_capacity_exact(buf_size)
                    };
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
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => {
                        // SAFETY: 失败前归还缓冲。
                        unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(work_buf) };
                        handle_guard.abort_and_close().await;
                        return Err(DownloadError::Transport(TransportError::H1(H1Error::Io(e))));
                    }
                }
            }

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

            handle_guard.flush_and_close().await?;
            Ok(total_written)
        }
        ExchangeBody::H2(h2_stream) => {
            run_h2_eof_stream(rt, h2_stream, handle_guard, buf_size, start_pos).await
        }
        ExchangeBody::H3(h3_stream) => {
            run_h3_eof_stream(rt, h3_stream, handle_guard, buf_size, start_pos).await
        }
    }
}

/// HTTP/3 未知长度 FIN 流零多余拷贝接收路径（直接移交 `MemPool` 4KB 对齐页优先走 Direct I/O 落盘）。
async fn run_h3_eof_stream<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    mut h3_stream: H3ResponseStream,
    handle_guard: WriteHandleGuard<'_>,
    buf_size: usize,
    start_pos: u64,
) -> Result<u64, DownloadError>
where
    T: TransportProvider,
    P: ProgressHook,
{
    let handle_index = handle_guard.index();
    let mut total_written = 0u64;

    loop {
        let page_res = with_opt_timeout(
            rt.config.read_timeout,
            "响应体读取",
            h3_stream.read_aligned_page(&rt.client.mem_pool, buf_size, false),
        )
        .await;

        let page_opt = match page_res {
            Ok(Ok(opt)) => opt,
            Ok(Err(e)) => {
                drop(h3_stream);
                handle_guard.abort_and_close().await;
                return Err(DownloadError::from(e));
            }
            Err(timeout_err) => {
                drop(h3_stream);
                handle_guard.abort_and_close().await;
                return Err(timeout_err);
            }
        };

        let Some(page) = page_opt else {
            break;
        };

        let n = page.len() as u64;
        if let Err(e) = unsafe {
            push_buffer_and_maybe_wake(
                &rt.client.writer.handles,
                &rt.client.writer.channel,
                &rt.client.mem_pool,
                handle_index,
                WriteBuf::Aligned(page),
            )
        } {
            drop(h3_stream);
            handle_guard.abort_and_close().await;
            return Err(DownloadError::Io(e));
        }
        total_written += n;
        report_direct_progress(rt, start_pos + total_written, None, 1);
    }

    drop(h3_stream);
    handle_guard.flush_and_close().await?;
    Ok(total_written)
}

/// HTTP/2 未知长度 `END_STREAM` 流零多余拷贝接收路径（直接移交 `MemPool` 4KB 对齐页优先走 Direct I/O 落盘）。
async fn run_h2_eof_stream<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    mut h2_stream: H2ResponseStream,
    handle_guard: WriteHandleGuard<'_>,
    buf_size: usize,
    start_pos: u64,
) -> Result<u64, DownloadError>
where
    T: TransportProvider,
    P: ProgressHook,
{
    let handle_index = handle_guard.index();
    let mut total_written = 0u64;

    loop {
        let page_res = with_opt_timeout(
            rt.config.read_timeout,
            "响应体读取",
            h2_stream.read_aligned_page(&rt.client.mem_pool, buf_size, false),
        )
        .await;

        let page_opt = match page_res {
            Ok(Ok(opt)) => opt,
            Ok(Err(e)) => {
                drop(h2_stream);
                handle_guard.abort_and_close().await;
                return Err(DownloadError::from(e));
            }
            Err(timeout_err) => {
                drop(h2_stream);
                handle_guard.abort_and_close().await;
                return Err(timeout_err);
            }
        };

        let Some(page) = page_opt else {
            break;
        };

        let n = page.len() as u64;
        if let Err(e) = unsafe {
            push_buffer_and_maybe_wake(
                &rt.client.writer.handles,
                &rt.client.writer.channel,
                &rt.client.mem_pool,
                handle_index,
                WriteBuf::Aligned(page),
            )
        } {
            drop(h2_stream);
            handle_guard.abort_and_close().await;
            return Err(DownloadError::Io(e));
        }
        total_written += n;
        report_direct_progress(rt, start_pos + total_written, None, 1);
    }

    drop(h2_stream);
    handle_guard.flush_and_close().await?;
    Ok(total_written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_unfinished_ranges_merges_dirty_ranges_and_computes_resume_len() {
        let mut tasks = DownloadTasks::new(0);
        // 活跃下载中区间 [16384, 24576)
        let _ = tasks.insert_range(16384, 24576);
        // 未认领空闲区间 [24576, 32768) 与 [49152, 65536)
        let pending = [(24576, 32768), (49152, 65536)];
        // 即使部分分段已 advance 完毕，写盘失败的脏区间与未认领空闲区间都必须保留并正确合并
        let merged = collect_unfinished_ranges(
            &tasks,
            pending,
            &[(8192, 16384), (0, 8192), (32768, 40960)],
        );
        assert_eq!(merged, vec![(0, 40960), (49152, 65536)]);

        // 空活跃表 + 纯脏区间场景同样正确合并
        let empty_tasks = DownloadTasks::new(0);
        let dirty_only = collect_unfinished_ranges(
            &empty_tasks,
            [],
            &[(8192, 16384), (0, 8192), (32768, 40960)],
        );
        assert_eq!(dirty_only, vec![(0, 16384), (32768, 40960)]);

        // 单偏移续传至少要求本地文件长度 >= downloaded_offset
        assert_eq!(required_resume_file_len(65536, &[], Some(131072)), 65536);
        // 存在空洞之后已完成数据（例如空洞在 [0, 4096)，总长 65536）时要求本地文件至少已扩展至 file_size
        assert_eq!(
            required_resume_file_len(0, &[(0, 4096)], Some(65536)),
            65536
        );
        // 仅有尾部未完成区间 [(32768, 65536)] 时要求本地文件至少包含前缀 32768 字节
        assert_eq!(
            required_resume_file_len(32768, &[(32768, 65536)], Some(65536)),
            32768
        );
    }
}
