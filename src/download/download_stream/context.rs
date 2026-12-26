//! 单任务共享运行时上下文、活跃区间状态容器、RAII 守卫与基础请求/进度辅助。

use std::cell::{RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::future::Future;
use std::time::Duration;

use compio::fs::File;
use http::Uri;
use slab::Slab;

use crate::download::client::{ClientInner, DownloadConfig};
use crate::download::error::DownloadError;
use crate::download::interface::{DownloadProgress, ErrorHook, ProgressHook};
use crate::download::manager::DownloadTasks;
use crate::download::result::ConnectionMode;
use crate::download::schedule::ALIGN;
use crate::download::task::{Segment, Task};
use crate::headers_dsl::RequestHeaders;
use crate::page_alloc::{MemPool, align_up_4k};
use crate::transport::client_session::{
    DnsCache, DriverChannel, ExchangeBody, ExchangeResult, SessionContext, TaskSessions,
    exchange_with_redirects, recycle_exchange_body_on_discard,
};
use crate::transport::cookie_interface::CookieJar;
use crate::transport::h2::H2Config;
use crate::transport::h3::H3Config;
use crate::transport::interface::{DNS, HttpVersion, TransportProvider};
use crate::utils::type_alias::TaskId;

/// 在单线程 `compio` 结构化并发协程间零拷贝共享的任务上下文（全部基于栈生命周期借用与 `UnsafeCell`）。
pub(super) struct SharedRuntime<'a, C, D, T: TransportProvider, E, P> {
    pub(super) client: &'a ClientInner<C, D, T>,
    pub(super) error_hook: &'a RefCell<E>,
    pub(super) progress_hook: &'a RefCell<P>,
    pub(super) dns_cache: &'a UnsafeCell<DnsCache>,
    pub(super) sessions: &'a UnsafeCell<TaskSessions<T::H1Stream>>,
    pub(super) drivers: &'a UnsafeCell<DriverChannel<T::H2Read, T::H2Write>>,
    pub(super) config: &'a DownloadConfig,
}

impl<C, D, T: TransportProvider, E, P> Clone for SharedRuntime<'_, C, D, T, E, P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C, D, T: TransportProvider, E, P> Copy for SharedRuntime<'_, C, D, T, E, P> {}

impl<'a, C, D, T: TransportProvider, E, P> SharedRuntime<'a, C, D, T, E, P> {
    pub(super) fn session_ctx(&self) -> SessionContext<'a, C, D, T, E> {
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
pub(super) struct SharedTaskRanges {
    /// 当前已分配给活跃工作协程、正在下载中的区间集合（100% 为活跃区间，供二分窃取与进度推进）
    pub(super) ranges: DownloadTasks,
    /// 超出 `max_connections` 上限暂存的纯空闲待领半开区间 `[start, end)`（不提前占用 `DownloadTasks` 槽位，
    /// 由完成当前分段的工作协程整块认领后才注册进 `ranges` 转为活跃区间）
    pub(super) pending_ranges: VecDeque<(u64, u64)>,
    /// 记录发生磁盘写入或刷盘失败的区间 `[start, end)`，在汇总失败断点时并入未完成区间，
    /// 彻底杜绝写盘失败却因已 `advance_range` 导致断点虚报 100% 完成的数据损坏
    pub(super) dirty_ranges: Vec<(u64, u64)>,
    pub(super) mode: ConnectionMode,
    /// 记录是否已成功切入多流分段（用于允许完成分段的协程参与动态二分窃取）
    pub(super) multi_enabled: bool,
    /// 若任一协程发生不可恢复错误，置位以尽快停止其余协程继续工作
    pub(super) aborted: bool,
    /// 当前任务累计已提交落盘的总字节数（含续传已保留前缀/已完成段）
    pub(super) downloaded_bytes: u64,
    /// 文件已知总字节数
    pub(super) total_bytes: Option<u64>,
    /// 当前活跃的分段工作协程数
    pub(super) active_connections: usize,
}

impl SharedTaskRanges {
    pub(super) fn new(initial_downloaded: u64, total_bytes: Option<u64>) -> Self {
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

    pub(super) fn record_dirty_range(&mut self, start: u64, end: u64) {
        if start < end {
            self.dirty_ranges.push((start, end));
        }
    }
}

/// 维护 `Slab<Task>` 活跃任务槽位生命周期的 RAII 守卫（支持显式提前释放文件句柄以便 Windows 原子重命名）。
pub(super) struct TaskSlotGuard<'a> {
    tasks: &'a UnsafeCell<Slab<Task>>,
    index: Option<TaskId>,
}

impl<'a> TaskSlotGuard<'a> {
    pub(super) fn insert(tasks: &'a UnsafeCell<Slab<Task>>, task: Task) -> Self {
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
    pub(super) fn task_id(&self) -> TaskId {
        self.index.expect("活跃任务槽位尚未释放")
    }

    /// 同步克隆当前任务的文件句柄（用于 `sync_data` 等跨 `.await` 操作，调用方须在 `release` 前释放克隆）。
    pub(super) fn clone_file(&self) -> Option<File> {
        let idx = self.index?;
        // SAFETY: 单线程同步读取 `Slab<Task>` 并克隆廉价引用计数 `File`，返回前立即释放借用。
        let slab = unsafe { &*self.tasks.get() };
        slab.get(idx).map(|t| t.file.clone())
    }

    pub(super) fn mark_single_connect(&self, progress: u64) {
        if let Some(idx) = self.index {
            // SAFETY: 单线程同步更新任务状态机。
            let slab = unsafe { &mut *self.tasks.get() };
            if let Some(task) = slab.get_mut(idx) {
                let p = task.to_single_connect();
                *p = progress;
            }
        }
    }

    pub(super) fn sync_muti_connect(&self, state: &SharedTaskRanges) {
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
    pub(super) fn release(&mut self) {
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
pub(super) struct ActiveConnGuard<'a> {
    state: &'a UnsafeCell<SharedTaskRanges>,
}

impl<'a> ActiveConnGuard<'a> {
    pub(super) fn enter(state: &'a UnsafeCell<SharedTaskRanges>) -> Self {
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

/// 确保任务结束或被外部取消时，将 H2 / H3 会话内空闲的 4KB 地址对齐页全部归还 `MemPool`。
pub(super) struct SessionPageReclaimGuard<'a, H1St> {
    pub(super) sessions: &'a UnsafeCell<TaskSessions<H1St>>,
    pub(super) mem_pool: &'a UnsafeCell<MemPool>,
}

impl<H1St> Drop for SessionPageReclaimGuard<'_, H1St> {
    fn drop(&mut self) {
        // SAFETY: 单线程同步回收 H2 / H3 会话内残留的空闲 4KB 对齐页到 `MemPool`。
        unsafe { (&mut *self.sessions.get()).drain_session_pages_into(self.mem_pool) };
    }
}

/// 为异步操作施加可选超时控制。
pub(super) async fn with_opt_timeout<F: Future>(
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
pub(super) fn report_progress<C, D, T, E, P>(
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
pub(super) fn report_direct_progress<C, D, T, E, P>(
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
pub(super) async fn request_with_redirects<C, D, T, E, P, R>(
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
