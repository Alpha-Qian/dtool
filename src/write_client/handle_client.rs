//! 集中式写入句柄管理与边缘触发唤醒通道。
//!
//! 多个下载流协程将 4KB 对齐的已填满缓冲区推入各自的 [`WriteHandle`]，
//! 当单个句柄积压量达到 `suggest_flush_size` 时通过 [`WriteChannel`] 边缘触发唤醒后台写入协程，
//! 由后台协程统一执行定位向量化落盘（`write_vectored_all_at`）并批量归还 [`MemPool`]。

use std::cell::UnsafeCell;
use std::io;
use std::task::{Poll, Waker};

use compio::buf::{BufResult, IntoInner, IoBuf};
use compio::fs::File;
use compio::io::AsyncWriteAtExt;
use slab::Slab;

use crate::download::task::Task;
use crate::page_alloc::io_vector::{IoVector, WriteBuf};
use crate::page_alloc::{MemPool, PAGE_SIZE};
use crate::utils::type_alias::{HandleIndex, TaskId};

/// 默认单句柄建议刷盘阈值（1MB）
pub const DEFAULT_SUGGEST_FLUSH_SIZE: usize = 1024 * 1024;

/// 默认集中写入缓冲区全局总积压软上限（16MB）
pub const DEFAULT_MAX_BUFFERED_SIZE: usize = 16 * 1024 * 1024;

/// 单次定位向量化写入（`write_vectored_all_at`）允许提交的最大缓冲区数量（低于 Linux `UIO_MAXIOV = 1024`）
pub const MAX_IOV_BUFFERS_PER_BATCH: usize = 512;

/// 跨批次复用的分散/聚集写入暂存缓冲（Windows 下复用 `FILE_SEGMENT_ELEMENT` 数组，非 Windows 为零大小类型）。
#[cfg(windows)]
pub(crate) struct GatherScratch(
    Vec<windows_sys::Win32::Storage::FileSystem::FILE_SEGMENT_ELEMENT>,
);

/// 跨批次复用的分散/聚集写入暂存缓冲（非 Windows 占位零大小类型）。
#[cfg(not(windows))]
pub(crate) struct GatherScratch;

impl GatherScratch {
    /// 创建空的暂存缓冲（零初始堆分配）。
    #[inline]
    pub(crate) fn new() -> Self {
        #[cfg(windows)]
        {
            Self(Vec::new())
        }
        #[cfg(not(windows))]
        {
            Self
        }
    }
}

/// 判断 Direct I/O 落盘错误是否属于底层文件系统、虚拟盘或过滤驱动不支持场景，
/// 命中后关闭当前批次的 Direct I/O 路由并无损重放至普通缓冲句柄。
#[inline]
fn is_direct_io_fallback_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
        };
        if let Some(code) = err.raw_os_error() {
            return code == ERROR_INVALID_FUNCTION as i32
                || code == ERROR_NOT_SUPPORTED as i32
                || code == ERROR_INVALID_PARAMETER as i32;
        }
    }
    false
}

type HandleSlab = Slab<WriteHandle>;

/// 写入句柄生命周期与并发协作状态机。
///
/// 由于后台写入执行协程（`execute_until_shutdown`）在单线程内串行消费待刷盘队列，
/// 单个句柄最多只会存在 **1 批**在途写入，因此所有分散的入队标记、在途计数、关闭状态、
/// 取消托孤标记、错误与唤醒器均收敛进互斥枚举变体中，由类型系统杜绝非法状态组合。
pub(crate) enum HandleState {
    /// 空闲活跃态：未入队、无在途写入、无错误
    Idle,
    /// 已入队等待态：已推入 `WriteChannel::flush_quene`，等待后台协程领取批次
    Queued,
    /// 后台在途写入态：后台协程正在执行该句柄的 `write_batches_and_recycle`；
    /// `requeued` 标记在途期间下载流是否又攒满新数据并再次入队
    Writing { requeued: bool },
    /// 收尾等待态：下载流正在等待当前在途写入完成以便安全关闭句柄
    Closing(Option<Waker>),
    /// 取消托孤态：下载流在存在在途写入时被异步取消（Drop），
    /// 委托后台写入协程在本次落盘完成后移除句柄并回收残留缓冲
    Aborted,
    /// 错误态：后台落盘遇到首个 I/O 错误，等待下载流提取并上报
    Failed(io::Error),
    /// 终态毒化：错误已被提取且残留未刷盘缓冲已清空归还，禁止后续继续写盘以防错位空洞
    Poisoned,
}

/// 单个下载流对应的待写入句柄。
pub struct WriteHandle {
    /// 所属下载任务在 `Slab<Task>` 中的任务标识（写入端据此通过 `ClientInner` 访问 `Task` 中的 `File`）
    pub(crate) task_id: TaskId,
    /// 下一次刷盘在文件中的起始字节偏移
    pub(crate) position: u64,
    /// 当前 `vector_iobuf` 中累计待写入字节数
    pub(crate) total_len: usize,
    /// 可直接用于向量化写入的缓冲区队列（支持普通 `Vec<u8>` 与 4KB 对齐 `PinData`）
    pub(crate) vector_iobuf: Vec<WriteBuf>,
    /// 句柄生命周期与并发协作状态机
    pub(crate) state: HandleState,
    /// 集中缓冲区达到软上限时挂起当前下载协程的唤醒器（每个句柄独享一个，由后台写入协程在总积压低于上限后顺便唤醒）
    pub(crate) backpressure_waker: Option<Waker>,
}

/// 向集中写入句柄推入缓冲区后的调度协作提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushHint {
    /// 尚未触及刷盘阈值与集中缓冲软上限，继续接收
    Continue,
    /// 刚触发边缘入队并唤醒后台写入协程，建议主动让出一次轮询以立即提交异步落盘
    Yield,
    /// 集中写入缓冲区总积压已达软上限（当前缓冲已先推入），需挂起等待后台写入协程消费至上限以下
    Backpressure,
}

/// 集中管理所有活跃写入句柄的 Slab 容器，便于下载协程与写入协程共享访问。
pub struct HandleClient {
    pub(crate) handlers: HandleSlab,
    pub(crate) total_len: usize,
    /// 集中写入缓冲区的全局总积压软上限（字节）
    pub(crate) max_buffered_size: usize,
}

/// 下载协程与后台写入执行器之间的边缘触发通信通道。
pub struct WriteChannel {
    /// 单个句柄积压字节数达到或超过此阈值时触发入队唤醒
    pub(crate) suggest_flush_size: usize,
    /// 需要后台写入执行器尽快刷盘的句柄索引队列（保留历史命名）
    pub(crate) flush_quene: Vec<HandleIndex>,
    /// `Some` 表示后台写入执行器正在休眠等待唤醒
    pub(crate) writer_waker: Option<Waker>,
    /// 置为 `true` 时通知后台写入执行器优雅退出
    pub(crate) shutdown: bool,
}

/// 聚合集中写入句柄池与边缘触发通道的共享核心（内嵌于 `ClientInner` 中，经外提的单个 `Rc<ClientInner>` 在下载协程与后台写入协程间共享）。
pub(crate) struct WriterCore {
    pub(crate) handles: UnsafeCell<HandleClient>,
    pub(crate) channel: UnsafeCell<WriteChannel>,
}

impl WriterCore {
    /// 创建一对绑定在一起的集中写入句柄管理器与边缘触发通道。
    pub(crate) fn new(suggest_flush_size: usize, max_buffered_size: usize) -> Self {
        Self {
            handles: UnsafeCell::new(HandleClient::with_max_buffered_size(max_buffered_size)),
            channel: UnsafeCell::new(WriteChannel::with_flush_size(suggest_flush_size)),
        }
    }
}

/// 写入执行器控制命令。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecuteCommand {
    FlushEnough,
    FlushAll,
}

impl Default for HandleClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HandleClient {
    /// 创建空的集中写入管理器（使用默认全局软上限 [`DEFAULT_MAX_BUFFERED_SIZE`]）。
    pub fn new() -> Self {
        Self::with_max_buffered_size(DEFAULT_MAX_BUFFERED_SIZE)
    }

    /// 使用自定义全局缓冲软上限创建空的集中写入管理器。
    pub fn with_max_buffered_size(max_buffered_size: usize) -> Self {
        Self {
            handlers: Slab::new(),
            total_len: 0,
            max_buffered_size: max_buffered_size.max(PAGE_SIZE),
        }
    }

    /// 为指定任务标识及起始偏移注册一个新的写入句柄。
    pub fn new_handle(&mut self, task_id: TaskId, start_position: u64) -> HandleIndex {
        let val = WriteHandle::new(task_id, start_position);
        self.handlers.insert(val)
    }

    /// 向指定写入句柄追加一个常规缓冲区，并更新全局积压统计。
    pub fn push_buffer(&mut self, handle_index: HandleIndex, buffer: Vec<u8>) -> io::Result<usize> {
        self.push_write_buf(handle_index, WriteBuf::Vec(buffer))
    }

    /// 向指定写入句柄追加一个统一写入缓冲区（支持普通 `Vec<u8>` 与 4KB 地址对齐 `PinData`）。
    pub(crate) fn push_write_buf(
        &mut self,
        handle_index: HandleIndex,
        buffer: WriteBuf,
    ) -> io::Result<usize> {
        let handle = &mut self.handlers[handle_index];
        if matches!(handle.state, HandleState::Poisoned) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "写入句柄已处于不可恢复的错误状态",
            ));
        }
        if let Some(err) = handle.take_error_and_discard() {
            let discarded = handle.total_len;
            handle.total_len = 0;
            handle.vector_iobuf.clear();
            self.total_len = self.total_len.saturating_sub(discarded);
            self.wake_backpressure_if_below_limit();
            return Err(err);
        }
        let len = buffer.len();
        if len > 0 {
            self.total_len += len;
            handle.push_buffer(buffer);
        }
        Ok(handle.total_len)
    }

    /// 取出指定句柄当前所有待写入缓冲区，同时推进偏移与统计。
    #[allow(dead_code)]
    pub(crate) fn take_vec_iobuf(
        &mut self,
        handle_index: HandleIndex,
    ) -> (u64, Vec<WriteBuf>, usize) {
        let handle = &mut self.handlers[handle_index];
        let pos = handle.position;
        let len = handle.total_len;
        let bufs = handle.write_advance();
        self.total_len = self.total_len.saturating_sub(len);
        self.wake_backpressure_if_below_limit();
        (pos, bufs, len)
    }

    /// 当前所有句柄尚未落盘的缓冲总字节数。
    #[inline]
    pub fn total_buffered_len(&self) -> usize {
        self.total_len
    }

    /// 集中写入缓冲区的全局总积压软上限（字节）。
    #[inline]
    pub fn max_buffered_size(&self) -> usize {
        self.max_buffered_size
    }

    /// 判断集中写入缓冲区总积压是否已达到或超过软上限。
    #[inline]
    pub fn is_over_soft_limit(&self) -> bool {
        self.total_len >= self.max_buffered_size
    }

    /// 当集中缓冲区总积压严格小于软上限时，顺便唤醒所有因背压挂起的写入句柄。
    #[inline]
    pub(crate) fn wake_backpressure_if_below_limit(&mut self) {
        if self.total_len < self.max_buffered_size {
            self.wake_all_backpressure();
        }
    }

    /// 唤醒当前所有登记了背压 `Waker` 的写入句柄。
    #[inline]
    pub(crate) fn wake_all_backpressure(&mut self) {
        for (_, handle) in self.handlers.iter_mut() {
            handle.wake_backpressure();
        }
    }
}

impl Default for WriteChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl WriteChannel {
    /// 使用默认刷盘阈值（1MB）创建写入通道。
    pub fn new() -> Self {
        Self::with_flush_size(DEFAULT_SUGGEST_FLUSH_SIZE)
    }

    /// 使用自定义刷盘阈值创建写入通道。
    pub fn with_flush_size(suggest_flush_size: usize) -> Self {
        Self {
            suggest_flush_size: suggest_flush_size.max(4096),
            flush_quene: Vec::new(),
            writer_waker: None,
            shutdown: false,
        }
    }

    /// 由后台写入执行器调用：若队列为空且未关闭，则注册 `Waker` 休眠等待。
    ///
    /// # Safety
    /// 调用方必须保证处于单线程 `compio` 协程环境中，且不存在跨 `.await` 的对 `this` 的其他可变借用。
    pub async unsafe fn wait_on_channel(this: &UnsafeCell<Self>) {
        std::future::poll_fn(|cx| {
            // SAFETY: 单线程执行器同步检查队列状态并在返回前释放借用。
            let ch = unsafe { &mut *this.get() };
            if !ch.flush_quene.is_empty() || ch.shutdown {
                return Poll::Ready(());
            }
            ch.writer_waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }

    /// 如果后台写入执行器处于休眠状态，则立即唤醒。
    pub fn wake_write_executer(&mut self) {
        if let Some(waker) = self.writer_waker.take() {
            waker.wake();
        }
    }

    /// 取出当前所有待刷盘的句柄索引。
    pub fn take_wirte_quene(&mut self) -> Vec<HandleIndex> {
        std::mem::take(&mut self.flush_quene)
    }

    /// 请求后台写入执行器在刷完队列后退出。
    pub fn request_shutdown(&mut self) {
        self.shutdown = true;
        self.wake_write_executer();
    }
}

impl WriteHandle {
    /// 创建一个绑定任务标识与初始偏移的写入句柄。
    pub(crate) fn new(task_id: TaskId, position: u64) -> Self {
        Self {
            task_id,
            position,
            total_len: 0,
            vector_iobuf: Vec::new(),
            state: HandleState::Idle,
            backpressure_waker: None,
        }
    }

    /// 唤醒因背压高水位挂起的下载协程（如有）。
    #[inline]
    pub(crate) fn wake_backpressure(&mut self) {
        if let Some(w) = self.backpressure_waker.take() {
            w.wake();
        }
    }

    /// 推入一个非空缓冲区。
    pub(crate) fn push_buffer(&mut self, buf: WriteBuf) {
        self.total_len += buf.len();
        self.vector_iobuf.push(buf);
    }

    /// 原子推进文件偏移并取出当前累积的缓冲区列表。
    pub(crate) fn write_advance(&mut self) -> Vec<WriteBuf> {
        self.position += self.total_len as u64;
        self.total_len = 0;
        std::mem::take(&mut self.vector_iobuf)
    }

    /// 若句柄处于 [`HandleState::Failed`]，取出其中的 I/O 错误并将状态置为终态 [`HandleState::Poisoned`]，
    /// 防止后续 `flush_and_close` 在跳过失败批次的偏移处继续落盘。
    pub(crate) fn take_error_and_discard(&mut self) -> Option<io::Error> {
        if matches!(self.state, HandleState::Failed(_))
            && let HandleState::Failed(err) =
                std::mem::replace(&mut self.state, HandleState::Poisoned)
        {
            return Some(err);
        }
        None
    }
}

/// 将缓冲区推入写入句柄；若达到刷盘阈值或集中缓冲软上限则按边缘触发入队并唤醒后台写入执行器。
///
/// 若缓冲区为空（`len == 0`），直接归还 `mem_pool` 不触发写入。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 协程中调用，且此刻无其他活跃的 `UnsafeCell` 借用。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) unsafe fn push_buffer_and_maybe_wake(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    mem_pool: &UnsafeCell<MemPool>,
    handle_index: HandleIndex,
    buf: impl Into<WriteBuf>,
) -> io::Result<()> {
    // SAFETY: 透传相同的单线程借用契约。
    unsafe { push_buffer_with_hint(handles, channel, mem_pool, handle_index, buf).map(|_| ()) }
}

/// 将缓冲区推入写入句柄并返回调度协作提示（[`PushHint`]），供流式接收协程在单线程下避免饿死后台写入协程。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 协程中调用，且此刻无其他活跃的 `UnsafeCell` 借用。
pub(crate) unsafe fn push_buffer_with_hint(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    mem_pool: &UnsafeCell<MemPool>,
    handle_index: HandleIndex,
    buf: impl Into<WriteBuf>,
) -> io::Result<PushHint> {
    let buf = buf.into();
    if buf.is_empty() {
        // SAFETY: 单线程同步归还空缓冲区。
        unsafe { (&mut *mem_pool.get()).recycle_write_buf(buf) };
        return Ok(PushHint::Continue);
    }

    // SAFETY: 单线程同步代码块内访问，执行完毕立即释放借用。
    let hc = unsafe { &mut *handles.get() };
    let ch = unsafe { &mut *channel.get() };

    let handle = &mut hc.handlers[handle_index];
    if matches!(handle.state, HandleState::Poisoned) {
        // SAFETY: `mem_pool` 与 `handles`/`channel` 指向不同对象。
        unsafe { (&mut *mem_pool.get()).recycle_write_buf(buf) };
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "写入句柄已处于不可恢复的错误状态",
        ));
    }
    if let Some(err) = handle.take_error_and_discard() {
        // 发生后台落盘错误时，清空该句柄积压的后续批次缓冲并归还内存池，
        // 避免后续 `flush_and_close` 在跳过失败批次的高偏移处写出空洞损坏文件
        let stale_len = handle.total_len;
        handle.total_len = 0;
        let stale_bufs = std::mem::take(&mut handle.vector_iobuf);
        hc.total_len = hc.total_len.saturating_sub(stale_len);
        hc.wake_backpressure_if_below_limit();
        // SAFETY: `mem_pool` 与 `handles`/`channel` 指向不同对象。
        let pool = unsafe { &mut *mem_pool.get() };
        pool.extend_write_bufs(stale_bufs);
        pool.recycle_write_buf(buf);
        return Err(err);
    }

    // 集中缓冲区上限为软上限：无论是否已触及上限，写入端均先将本次缓冲区推入句柄
    let len = buf.len();
    hc.total_len += len;
    handle.push_buffer(buf);

    let over_soft_limit = hc.total_len >= hc.max_buffered_size;
    let flush_triggered = handle.total_len >= ch.suggest_flush_size
        || handle.vector_iobuf.len() >= MAX_IOV_BUFFERS_PER_BATCH
        || over_soft_limit;
    if !flush_triggered {
        return Ok(PushHint::Continue);
    }

    let mut just_enqueued = false;
    match &mut handle.state {
        HandleState::Idle => {
            handle.state = HandleState::Queued;
            ch.flush_quene.push(handle_index);
            ch.wake_write_executer();
            just_enqueued = true;
        }
        HandleState::Writing {
            requeued: requeued @ false,
        } => {
            *requeued = true;
            ch.flush_quene.push(handle_index);
            ch.wake_write_executer();
            just_enqueued = true;
        }
        HandleState::Queued
        | HandleState::Writing { requeued: true }
        | HandleState::Closing(_)
        | HandleState::Aborted
        | HandleState::Failed(_)
        | HandleState::Poisoned => {}
    }

    if over_soft_limit {
        ch.wake_write_executer();
        return Ok(PushHint::Backpressure);
    }

    if just_enqueued {
        Ok(PushHint::Yield)
    } else {
        Ok(PushHint::Continue)
    }
}

/// 将缓冲区推入写入句柄，并在触发刷盘或集中缓冲软上限时执行协作让出或背压等待。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 协程中调用，且跨 `.await` 期间不持有对这些 `UnsafeCell` 的借用。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async unsafe fn push_buffer_and_apply_backpressure(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    mem_pool: &UnsafeCell<MemPool>,
    handle_index: HandleIndex,
    buf: impl Into<WriteBuf>,
) -> io::Result<()> {
    // SAFETY: 单线程同步推入缓冲并立即释放 `UnsafeCell` 借用。
    let hint = unsafe { push_buffer_with_hint(handles, channel, mem_pool, handle_index, buf)? };
    match hint {
        PushHint::Continue => Ok(()),
        PushHint::Yield => {
            crate::utils::future::yield_now().await;
            Ok(())
        }
        PushHint::Backpressure => {
            // SAFETY: 单线程协程挂起等待集中缓冲区回落至软上限以下，不跨 `.await` 持有借用。
            unsafe {
                wait_for_write_backpressure(handles, channel, handle_index).await;
            }
            Ok(())
        }
    }
}

/// 将缓冲区列表按 [`MAX_IOV_BUFFERS_PER_BATCH`] 分批执行定位向量化落盘，并在每批完成或失败后立即归还 [`MemPool`]。
///
/// 落盘路由策略：
/// - 若存在 `direct_file` 且当前偏移与缓冲区均满足 4096 字节地址、偏移与长度对齐条件，
///   优先走 Direct I/O 批量写入（Windows 上通过原生 `WriteFileGather` IOCP 合并提交，非 Windows 走 `write_vectored_all_at`）；
///   若底层文件系统或过滤驱动不支持（如 `InvalidInput` / `Unsupported` / `ERROR_INVALID_FUNCTION`），自动无缝降级至普通缓冲 `file`；
/// - 若单个 4KB 对齐页同时包含整页前缀与不满 4KB 的文件尾块，自动拆分为前缀 Direct I/O + 尾块普通缓冲写入（零额外拷贝，且两区间页边界严格不相交）；
/// - 其余常规 `Vec<u8>` 或非对齐小块走普通缓冲 `file.write_vectored_all_at`。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 协程中执行，且跨 `.await` 期间不持有对 `mem_pool` 的借用。
pub(crate) async unsafe fn write_batches_and_recycle(
    file: &mut File,
    mut direct_file: Option<&mut File>,
    start_pos: u64,
    bufs: Vec<WriteBuf>,
    mem_pool: &UnsafeCell<MemPool>,
    #[cfg_attr(not(windows), allow(unused_variables))] gather_scratch: &mut GatherScratch,
) -> io::Result<()> {
    let mut cur_pos = start_pos;
    let mut direct_enabled = direct_file.is_some();
    let mut iter = bufs.into_iter().peekable();

    while let Some(peek) = iter.peek() {
        if peek.is_empty() {
            let empty = iter.next().unwrap();
            // SAFETY: 单线程同步归还空缓冲区。
            unsafe { (&mut *mem_pool.get()).recycle_write_buf(empty) };
            continue;
        }

        let pos_aligned = cur_pos.is_multiple_of(PAGE_SIZE as u64);

        // 分支 A：连续 4KB 对齐整页，优先批量走 Direct I/O
        if direct_enabled && pos_aligned && peek.is_direct_io_ready() {
            let mut batch = Vec::new();
            let mut batch_len = 0u64;
            while batch.len() < MAX_IOV_BUFFERS_PER_BATCH
                && iter.peek().is_some_and(WriteBuf::is_direct_io_ready)
            {
                let b = iter.next().unwrap();
                batch_len += b.len() as u64;
                batch.push(b);
            }

            #[cfg(windows)]
            let (final_res, recycled_batch) = {
                let scratch = std::mem::take(&mut gather_scratch.0);
                let (res, batch, scratch) =
                    crate::write_client::windows_gather::write_gather_all_at_with_scratch(
                        direct_file
                            .as_deref()
                            .expect("direct_enabled 仅在 direct_file 为 Some 时置位"),
                        batch,
                        cur_pos,
                        scratch,
                    )
                    .await;
                gather_scratch.0 = scratch;

                match res {
                    Ok(()) => (Ok(()), batch),
                    Err(e) if is_direct_io_fallback_error(&e) => {
                        // 文件系统、物理扇区或过滤驱动不支持 4KB Direct I/O / WriteFileGather：
                        // 优雅降级至普通缓冲句柄无损重放本批
                        direct_enabled = false;
                        let io_vec = IoVector::with_len(batch, batch_len as usize);
                        let BufResult(fb_res, fb_vec) =
                            file.write_vectored_all_at(io_vec, cur_pos).await;
                        (fb_res, fb_vec.into_buffers())
                    }
                    Err(e) => (Err(e), batch),
                }
            };

            #[cfg(not(windows))]
            let (final_res, recycled_batch) = {
                let io_vec = IoVector::with_len(batch, batch_len as usize);
                let BufResult(res, io_vec) = direct_file
                    .as_deref_mut()
                    .expect("direct_enabled 仅在 direct_file 为 Some 时置位")
                    .write_vectored_all_at(io_vec, cur_pos)
                    .await;

                let (final_res, io_vec) = match res {
                    Ok(()) => (Ok(()), io_vec),
                    Err(e) if is_direct_io_fallback_error(&e) => {
                        // 文件系统或物理扇区不支持 4KB Direct I/O：优雅降级至普通缓冲句柄重放本批
                        direct_enabled = false;
                        let BufResult(fb_res, fb_vec) =
                            file.write_vectored_all_at(io_vec, cur_pos).await;
                        (fb_res, fb_vec)
                    }
                    Err(e) => (Err(e), io_vec),
                };
                (final_res, io_vec.into_buffers())
            };

            // SAFETY: 无论写盘成败，先归还本批缓冲区。
            unsafe { (&mut *mem_pool.get()).extend_write_bufs(recycled_batch) };
            if let Err(e) = final_res {
                // SAFETY: 归还剩余未写入批次，杜绝内存池泄漏。
                unsafe { (&mut *mem_pool.get()).extend_write_bufs(iter) };
                return Err(e);
            }
            cur_pos += batch_len;
            continue;
        }

        // 分支 B：单个 4KB 对齐页包含 `>= 4096` 整页前缀 + 非 4KB 尾块，拆分为前缀 Direct I/O + 尾块普通写入（零拷贝）
        if direct_enabled
            && pos_aligned
            && matches!(
                peek,
                WriteBuf::Aligned(p)
                    if p.len() > PAGE_SIZE && !p.len().is_multiple_of(PAGE_SIZE)
            )
        {
            let WriteBuf::Aligned(pin) = iter.next().unwrap() else {
                unreachable!()
            };
            let total_len = pin.len();
            let aligned_len = total_len & !(PAGE_SIZE - 1);

            let BufResult(res_head, slice_head) = direct_file
                .as_deref_mut()
                .expect("direct_enabled 仅在 direct_file 为 Some 时置位")
                .write_all_at(pin.slice(..aligned_len), cur_pos)
                .await;
            let pin = slice_head.into_inner();

            let final_res = match res_head {
                Ok(()) => {
                    let BufResult(res_tail, slice_tail) = file
                        .write_all_at(
                            pin.slice(aligned_len..total_len),
                            cur_pos + aligned_len as u64,
                        )
                        .await;
                    let pin = slice_tail.into_inner();
                    // SAFETY: 单线程同步归还 4KB 对齐页。
                    unsafe { (&mut *mem_pool.get()).recycle_aligned_page(pin) };
                    res_tail
                }
                Err(e) if is_direct_io_fallback_error(&e) => {
                    direct_enabled = false;
                    let BufResult(fb_res, pin) = file.write_all_at(pin, cur_pos).await;
                    // SAFETY: 单线程同步归还 4KB 对齐页。
                    unsafe { (&mut *mem_pool.get()).recycle_aligned_page(pin) };
                    fb_res
                }
                Err(e) => {
                    // SAFETY: 单线程同步归还 4KB 对齐页。
                    unsafe { (&mut *mem_pool.get()).recycle_aligned_page(pin) };
                    Err(e)
                }
            };

            if let Err(e) = final_res {
                // SAFETY: 归还剩余未写入批次。
                unsafe { (&mut *mem_pool.get()).extend_write_bufs(iter) };
                return Err(e);
            }
            cur_pos += total_len as u64;
            continue;
        }

        // 分支 C：普通缓冲向量化写入（一旦下一偏移回到 4KB 对齐且下一块可走 Direct I/O，立即切回）
        let mut batch = Vec::new();
        let mut batch_len = 0u64;
        while batch.len() < MAX_IOV_BUFFERS_PER_BATCH {
            let Some(next) = iter.peek() else {
                break;
            };
            if next.is_empty() {
                let empty = iter.next().unwrap();
                // SAFETY: 单线程同步归还空缓冲。
                unsafe { (&mut *mem_pool.get()).recycle_write_buf(empty) };
                continue;
            }
            if !batch.is_empty()
                && direct_enabled
                && (cur_pos + batch_len).is_multiple_of(PAGE_SIZE as u64)
                && matches!(next, WriteBuf::Aligned(p) if p.len() >= PAGE_SIZE)
            {
                break;
            }
            let b = iter.next().unwrap();
            batch_len += b.len() as u64;
            batch.push(b);
        }

        if batch.is_empty() {
            continue;
        }
        let io_vec = IoVector::with_len(batch, batch_len as usize);
        let BufResult(res, io_vec) = file.write_vectored_all_at(io_vec, cur_pos).await;
        // SAFETY: 无论写盘成败，先归还本批缓冲区。
        unsafe { (&mut *mem_pool.get()).extend_write_bufs(io_vec.into_buffers()) };
        if let Err(e) = res {
            // SAFETY: 归还剩余未写入批次，杜绝内存池泄漏。
            unsafe { (&mut *mem_pool.get()).extend_write_bufs(iter) };
            return Err(e);
        }
        cur_pos += batch_len;
    }

    Ok(())
}

/// 具备异步取消安全性（Cancellation Safety）的集中写入句柄 RAII 守卫。
///
/// - 正常收尾调用 [`Self::flush_and_close`] 或 [`Self::abort_and_close`]；
/// - 若持有该守卫的协程在 `.await` 处被超时或外部 `select` 直接取消（Drop），
///   `Drop` 实现会在单线程下安全清理 `Slab<WriteHandle>` 槽位与残留缓冲区（或委派后台写入协程在途归零后清理）。
pub(crate) struct WriteHandleGuard<'a> {
    writer: &'a WriterCore,
    tasks: &'a UnsafeCell<Slab<Task>>,
    mem_pool: &'a UnsafeCell<MemPool>,
    handle_index: HandleIndex,
    closed: bool,
}

impl<'a> WriteHandleGuard<'a> {
    /// 注册一个新的集中写入句柄并绑定到 RAII 守卫。
    pub(crate) fn new(
        writer: &'a WriterCore,
        tasks: &'a UnsafeCell<Slab<Task>>,
        mem_pool: &'a UnsafeCell<MemPool>,
        task_id: TaskId,
        start_position: u64,
    ) -> Self {
        let handle_index = {
            // SAFETY: 单线程同步插入新 WriteHandle，块结束立即释放借用。
            unsafe { (&mut *writer.handles.get()).new_handle(task_id, start_position) }
        };
        Self {
            writer,
            tasks,
            mem_pool,
            handle_index,
            closed: false,
        }
    }

    /// 获取底层 `Slab<WriteHandle>` 索引。
    #[inline]
    pub(crate) fn index(&self) -> HandleIndex {
        self.handle_index
    }

    /// 同步推入缓冲区并返回调度协作提示（[`PushHint`]），供事件驱动适配层按需异步让出或等待背压。
    pub(crate) fn push_buf_sync(&self, buf: impl Into<WriteBuf>) -> io::Result<PushHint> {
        // SAFETY: 单线程同步推入缓冲并立即释放 `UnsafeCell` 借用。
        unsafe {
            push_buffer_with_hint(
                &self.writer.handles,
                &self.writer.channel,
                self.mem_pool,
                self.handle_index,
                buf,
            )
        }
    }

    /// 推入缓冲区并在达到刷盘/集中缓冲软上限时协作让出或等待后台写入协程消费至上限以下，
    /// 保持「网络读 + Direct I/O 落盘」双缓冲并行流水线并限制集中缓冲区峰值内存膨胀。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn push_buf(&self, buf: impl Into<WriteBuf>) -> io::Result<()> {
        // SAFETY: 单线程协程先推入缓冲再按需让出或背压挂起，不跨 `.await` 持有借用。
        unsafe {
            push_buffer_and_apply_backpressure(
                &self.writer.handles,
                &self.writer.channel,
                self.mem_pool,
                self.handle_index,
                buf,
            )
            .await
        }
    }

    /// 等待在途写入完成，刷出全部尾块并安全释放句柄。
    pub(crate) async fn flush_and_close(mut self) -> io::Result<()> {
        // 先等待在途写入完成并从 Slab 移除句柄；若等待期间被外部取消，
        // `self.closed` 仍为 `false`，`Drop` 会将 `Closing` 切为 `Aborted` 移交后台安全清理。
        // SAFETY: 单线程协程收尾刷盘，不跨 `.await` 持有 `UnsafeCell` 借用。
        let removed = unsafe {
            wait_and_remove_handle(&self.writer.handles, &self.writer.channel, self.handle_index)
                .await
        };
        self.closed = true;

        let Some(handle) = removed else {
            return Ok(());
        };
        // SAFETY: 单线程协程分批落盘尾块并归还缓冲。
        unsafe { finish_flush_removed_handle(handle, self.tasks, self.mem_pool).await }
    }

    /// 异常中止时放弃未刷盘尾块并安全释放句柄。
    pub(crate) async fn abort_and_close(mut self) {
        // SAFETY: 单线程协程等待在途写入结束并移除句柄。
        let removed = unsafe {
            wait_and_remove_handle(&self.writer.handles, &self.writer.channel, self.handle_index)
                .await
        };
        self.closed = true;

        if let Some(handle) = removed {
            // SAFETY: 单线程同步归还缓冲区。
            unsafe { (&mut *self.mem_pool.get()).extend_write_bufs(handle.vector_iobuf) };
        }
    }
}

impl Drop for WriteHandleGuard<'_> {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        // SAFETY: 单线程运行时内同步检查并回收未显式关闭的句柄。
        let hc = unsafe { &mut *self.writer.handles.get() };
        let Some(handle) = hc.handlers.get_mut(self.handle_index) else {
            return;
        };
        match handle.state {
            HandleState::Idle
            | HandleState::Queued
            | HandleState::Failed(_)
            | HandleState::Poisoned => {
                let dead = hc.handlers.remove(self.handle_index);
                hc.total_len = hc.total_len.saturating_sub(dead.total_len);
                hc.wake_backpressure_if_below_limit();
                // SAFETY: `mem_pool` 与 `handles` 指向不同对象，单线程同步归还缓冲区。
                unsafe { (&mut *self.mem_pool.get()).extend_write_bufs(dead.vector_iobuf) };
            }
            HandleState::Writing { .. } | HandleState::Closing(_) | HandleState::Aborted => {
                // 后台协程正在对该句柄执行在途写入：转为 `Aborted` 交由后台写完后移除并回收缓冲
                handle.backpressure_waker = None;
                handle.state = HandleState::Aborted;
                // SAFETY: 单线程同步唤醒后台写入协程。
                unsafe { (&mut *self.writer.channel.get()).wake_write_executer() };
            }
        }
    }
}

/// 等待集中写入缓冲区总积压回落至软上限以下，并在唤醒后检查该句柄是否在背压期间遭遇后台写盘错误。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 协程中调用，且无其他跨 `.await` 借用。
pub(crate) async unsafe fn wait_backpressure_and_check_error(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    mem_pool: &UnsafeCell<MemPool>,
    handle_index: HandleIndex,
) -> io::Result<()> {
    // SAFETY: 透传单线程借用契约。
    unsafe { wait_for_write_backpressure(handles, channel, handle_index).await };

    // SAFETY: 单线程同步检查并释放借用。
    let hc = unsafe { &mut *handles.get() };
    if let Some(handle) = hc.handlers.get_mut(handle_index)
        && let Some(err) = handle.take_error_and_discard()
    {
        let stale_len = handle.total_len;
        handle.total_len = 0;
        let stale_bufs = std::mem::take(&mut handle.vector_iobuf);
        hc.total_len = hc.total_len.saturating_sub(stale_len);
        hc.wake_backpressure_if_below_limit();
        // SAFETY: `mem_pool` 与 `handles` 指向不同对象。
        unsafe { (&mut *mem_pool.get()).extend_write_bufs(stale_bufs) };
        return Err(err);
    }
    Ok(())
}

/// 等待集中写入缓冲区总积压回落至软上限以下（取消安全：不修改 `HandleState`）。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 协程中调用，且无其他跨 `.await` 借用。
async unsafe fn wait_for_write_backpressure(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    handle_index: HandleIndex,
) {
    std::future::poll_fn(|cx| {
        // SAFETY: 单线程同步检查集中缓冲区总积压并登记当前句柄背压唤醒器，闭包返回前释放借用。
        let hc = unsafe { &mut *handles.get() };
        let ch = unsafe { &mut *channel.get() };
        let over_soft_limit = hc.is_over_soft_limit();
        let Some(handle) = hc.handlers.get_mut(handle_index) else {
            return Poll::Ready(());
        };
        if !over_soft_limit {
            handle.backpressure_waker = None;
            return Poll::Ready(());
        }
        if ch.shutdown
            || matches!(
                handle.state,
                HandleState::Closing(_)
                    | HandleState::Aborted
                    | HandleState::Failed(_)
                    | HandleState::Poisoned
            )
        {
            handle.backpressure_waker = None;
            return Poll::Ready(());
        }
        // 确保本句柄若仍有未刷盘数据已被入队，防止因其他路径未入队导致后台休眠死锁
        if handle.total_len > 0 {
            match &mut handle.state {
                HandleState::Idle => {
                    handle.state = HandleState::Queued;
                    ch.flush_quene.push(handle_index);
                }
                HandleState::Writing {
                    requeued: requeued @ false,
                } => {
                    *requeued = true;
                    ch.flush_quene.push(handle_index);
                }
                HandleState::Queued
                | HandleState::Writing { requeued: true }
                | HandleState::Closing(_)
                | HandleState::Aborted
                | HandleState::Failed(_)
                | HandleState::Poisoned => {}
            }
        }
        handle.backpressure_waker = Some(cx.waker().clone());
        ch.wake_write_executer();
        Poll::Pending
    })
    .await;
}

/// 等待后台在途写入完成，并从 `Slab<WriteHandle>` 中同步移除该句柄。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 协程中调用，且调用时无其他跨越 `.await` 的 `UnsafeCell` 借用。
async unsafe fn wait_and_remove_handle(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    handle_index: HandleIndex,
) -> Option<WriteHandle> {
    std::future::poll_fn(|cx| {
        // SAFETY: 单线程同步检查与推进状态机，闭包返回前释放借用。
        let hc = unsafe { &mut *handles.get() };
        let Some(handle) = hc.handlers.get_mut(handle_index) else {
            return Poll::Ready(());
        };
        match &mut handle.state {
            HandleState::Idle
            | HandleState::Failed(_)
            | HandleState::Poisoned
            | HandleState::Aborted => Poll::Ready(()),
            HandleState::Queued => {
                handle.state = HandleState::Idle;
                Poll::Ready(())
            }
            HandleState::Writing { .. } => {
                handle.state = HandleState::Closing(Some(cx.waker().clone()));
                // 确保后台协程未被阻塞
                // SAFETY: 单线程同步唤醒。
                unsafe { (&mut *channel.get()).wake_write_executer() };
                Poll::Pending
            }
            HandleState::Closing(waker) => {
                *waker = Some(cx.waker().clone());
                // SAFETY: 单线程同步唤醒。
                unsafe { (&mut *channel.get()).wake_write_executer() };
                Poll::Pending
            }
        }
    })
    .await;

    // 同步移除句柄并扣减全局积压统计
    // SAFETY: 单线程同步移除 Slab 条目，借用在返回前释放。
    let hc = unsafe { &mut *handles.get() };
    if hc.handlers.contains(handle_index) {
        let handle = hc.handlers.remove(handle_index);
        hc.total_len = hc.total_len.saturating_sub(handle.total_len);
        hc.wake_backpressure_if_below_limit();
        Some(handle)
    } else {
        None
    }
}

/// 对已从 `Slab` 移除的句柄执行尾块落盘或错误传播，并归还所有池化缓冲。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 协程中执行，且跨 `.await` 期间不持有 `tasks` 或 `mem_pool` 借用。
async unsafe fn finish_flush_removed_handle(
    handle: WriteHandle,
    tasks: &UnsafeCell<Slab<Task>>,
    mem_pool: &UnsafeCell<MemPool>,
) -> io::Result<()> {
    // 若后台协程曾报告写入错误或已进入毒化终态，仅归还残留缓冲而绝不再写盘
    match handle.state {
        HandleState::Failed(err) => {
            // SAFETY: 单线程同步归还残留缓冲区。
            unsafe { (&mut *mem_pool.get()).extend_write_bufs(handle.vector_iobuf) };
            return Err(err);
        }
        HandleState::Poisoned => {
            // SAFETY: 单线程同步归还残留缓冲区。
            unsafe { (&mut *mem_pool.get()).extend_write_bufs(handle.vector_iobuf) };
            return Ok(());
        }
        _ => {}
    }

    if handle.total_len == 0 || handle.vector_iobuf.is_empty() {
        // SAFETY: 单线程同步归还可能存在的空缓冲区。
        unsafe { (&mut *mem_pool.get()).extend_write_bufs(handle.vector_iobuf) };
        return Ok(());
    }

    // 同步通过 `task_id` 从 `Slab<Task>` 获取目标 `File` 与可选 Direct I/O `File`，立即释放 `UnsafeCell` 借用
    let (mut file, mut direct_file) = {
        // SAFETY: 单线程同步查询任务注册表并克隆 `compio::fs::File`（底层 `SharedFd` 廉价引用计数）。
        let task_slab = unsafe { &*tasks.get() };
        match task_slab.get(handle.task_id) {
            Some(task) => (task.file.clone(), task.direct_file.clone()),
            None => {
                // SAFETY: 异常路径归还残留缓冲，避免内存池泄漏。
                unsafe { (&mut *mem_pool.get()).extend_write_bufs(handle.vector_iobuf) };
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("收尾刷盘时任务槽位 {} 已不存在", handle.task_id),
                ));
            }
        }
    };

    // 在不持有任何 UnsafeCell 借用的状态下执行剩余尾块的分批向量化落盘并归还缓冲
    let pos = handle.position;
    let mut gather_scratch = GatherScratch::new();
    // SAFETY: 单线程协程分批落盘并归还缓冲区。
    unsafe {
        write_batches_and_recycle(
            &mut file,
            direct_file.as_mut(),
            pos,
            handle.vector_iobuf,
            mem_pool,
            &mut gather_scratch,
        )
        .await
    }
}

/// 等待后台在途写入完成，将句柄中残留的尾块数据直接向量化落盘，归还缓冲区并移除句柄。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 协程中调用，且调用时无其他跨越 `.await` 的 `UnsafeCell` 借用。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async unsafe fn flush_and_close_handle(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    tasks: &UnsafeCell<Slab<Task>>,
    mem_pool: &UnsafeCell<MemPool>,
    handle_index: HandleIndex,
) -> io::Result<()> {
    // SAFETY: 单线程协程等待在途写入结束并移除句柄。
    let Some(handle) = (unsafe { wait_and_remove_handle(handles, channel, handle_index).await })
    else {
        return Ok(());
    };
    // SAFETY: 单线程协程落盘尾块并归还缓冲。
    unsafe { finish_flush_removed_handle(handle, tasks, mem_pool).await }
}

/// 异常中止时放弃未刷盘的残余缓冲并安全移除句柄（同样等待后台在途写入结束以防悬挂）。
///
/// # Safety
/// 与 [`flush_and_close_handle`] 相同的单线程借用安全契约。
#[allow(dead_code)]
pub(crate) async unsafe fn abort_and_close_handle(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    mem_pool: &UnsafeCell<MemPool>,
    handle_index: HandleIndex,
) {
    // SAFETY: 单线程协程等待在途写入结束并移除句柄。
    if let Some(handle) = unsafe { wait_and_remove_handle(handles, channel, handle_index).await } {
        // SAFETY: 单线程同步归还缓冲区。
        unsafe { (&mut *mem_pool.get()).extend_write_bufs(handle.vector_iobuf) };
    }
}
