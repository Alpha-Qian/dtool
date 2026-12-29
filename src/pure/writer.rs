//! Sans-I/O 集中式写入缓冲、软上限背压与 Direct I/O 分批调度器（编译期类型状态机）。
//!
//! 将原 `write_client/handle_client.rs` 与 `write_client/write_executer.rs` 的全部状态转移与
//! 调度决策抽离为纯 Sans-I/O 模型：
//! - [`WriterHandleFlow<S>`] 通过编译期类型状态保证句柄仅按合法路径转移
//!   （`Idle` -> `Queued` -> `Writing` -> `Closing` / `Aborted` / `Failed` -> `Poisoned`）；
//! - [`WriterScheduler`] 管理多句柄队列、全局软上限背压（`max_buffered_size`）、
//!   512-IOV / 4 MiB Direct I/O 分批、Direct I/O 不支持降级重放与无死锁兜底刷盘；
//! - 零 `compio`、零 `UnsafeCell`、零 `Waker`，通过 [`WriterEffect`] 驱动外部实际落盘。

use std::collections::{HashMap, VecDeque};
use std::io;
use std::marker::PhantomData;

use slab::Slab;

use crate::pure::effect::{BatchId, ChunkId, FileId, WriteHandleId};
use crate::pure::error::PureIoError;
use crate::pure::schedule::ALIGN;

/// 单次定位向量化写入允许提交的最大缓冲块数（低于 Linux `UIO_MAXIOV = 1024`）。
pub const MAX_IOV_BUFFERS_PER_BATCH: usize = 512;

/// 单次 Direct I/O 分散/聚集写入（如 Windows `WriteFileGather`）允许的最大总字节数（4 MiB）。
pub const MAX_DIRECT_GATHER_BYTES: usize = 4 * 1024 * 1024;

// ───────────────────────── 块描述与纯策略判定 ─────────────────────────

/// 集中写入队列中的单个零拷贝缓冲块元信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedChunk {
    pub id: ChunkId,
    pub len: usize,
    /// 该块底层内存地址是否满足 4096 字节对齐（对应 `PinData`）
    pub addr_aligned_4k: bool,
}

/// 判断给定批次（起始偏移 + 块列表）是否满足 Direct I/O 落盘对齐条件。
///
/// 要求：文件支持 Direct I/O、起始偏移 4KB 对齐、所有块地址与长度均 4KB 对齐且非空。
pub fn is_batch_direct_io_eligible(
    direct_io_available: bool,
    offset: u64,
    chunks: &[QueuedChunk],
) -> bool {
    if !direct_io_available || chunks.is_empty() || !offset.is_multiple_of(ALIGN) {
        return false;
    }
    chunks
        .iter()
        .all(|c| c.addr_aligned_4k && c.len > 0 && (c.len as u64).is_multiple_of(ALIGN))
}

/// 纯函数判断 Direct I/O 落盘错误是否属于底层文件系统或过滤驱动不支持场景，
/// 命中后应关闭该句柄后续 Direct I/O 路由并将当前批次无损重放至普通缓冲路径。
pub fn is_direct_io_fallback_error(err: &PureIoError) -> bool {
    if matches!(
        err.kind,
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    // Windows ERROR_INVALID_FUNCTION (1) / ERROR_NOT_SUPPORTED (50) / ERROR_INVALID_PARAMETER (87)
    matches!(err.raw_os_error, Some(1 | 50 | 87))
}

/// 纯函数将一组待写入缓冲块按 512-IOV 上限及 Direct I/O 4 MiB 对齐边界切分为若干连续写盘子批次。
pub fn split_write_batches(
    start_offset: u64,
    chunks: &[QueuedChunk],
    direct_io_available: bool,
) -> Vec<PlannedWriteBatch> {
    let mut batches = Vec::new();
    let mut offset = start_offset;
    let mut idx = 0usize;

    while idx < chunks.len() {
        let can_try_direct = direct_io_available
            && offset.is_multiple_of(ALIGN)
            && chunks[idx].addr_aligned_4k
            && chunks[idx].len > 0
            && (chunks[idx].len as u64).is_multiple_of(ALIGN);

        let mut selected = Vec::new();
        let mut batch_bytes = 0usize;

        if can_try_direct {
            while idx < chunks.len() && selected.len() < MAX_IOV_BUFFERS_PER_BATCH {
                let c = chunks[idx];
                if !c.addr_aligned_4k
                    || c.len == 0
                    || !(c.len as u64).is_multiple_of(ALIGN)
                    || (!selected.is_empty() && batch_bytes + c.len > MAX_DIRECT_GATHER_BYTES)
                {
                    break;
                }
                selected.push(c);
                batch_bytes += c.len;
                idx += 1;
            }
            batches.push(PlannedWriteBatch {
                offset,
                total_len: batch_bytes,
                prefer_direct_io: true,
                chunks: selected,
            });
        } else {
            while idx < chunks.len() && selected.len() < MAX_IOV_BUFFERS_PER_BATCH {
                let c = chunks[idx];
                // 若后续出现 4KB 对齐块且此时偏移刚好恢复对齐，切分批次以便后续走 Direct I/O
                if !selected.is_empty()
                    && direct_io_available
                    && (offset + batch_bytes as u64).is_multiple_of(ALIGN)
                    && c.addr_aligned_4k
                    && c.len > 0
                    && (c.len as u64).is_multiple_of(ALIGN)
                {
                    break;
                }
                selected.push(c);
                batch_bytes += c.len;
                idx += 1;
            }
            batches.push(PlannedWriteBatch {
                offset,
                total_len: batch_bytes,
                prefer_direct_io: false,
                chunks: selected,
            });
        }

        offset += batch_bytes as u64;
    }

    batches
}

/// 规划好的单次落盘子批次。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedWriteBatch {
    pub offset: u64,
    pub total_len: usize,
    pub prefer_direct_io: bool,
    pub chunks: Vec<QueuedChunk>,
}

// ───────────────────────── 编译期句柄类型状态 ─────────────────────────

/// 类型状态标记：空闲活跃态（未入队、无在途写盘、无错误）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleIdle;

/// 类型状态标记：已入队等待后台写入调度器领取。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleQueued;

/// 类型状态标记：后台正在异步落盘中。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleWriting {
    /// 在途写入期间是否又积压新数据并再次请求排队
    pub requeued: bool,
}

/// 类型状态标记：已请求优雅刷盘关闭，等待在途批次结束。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleClosing;

/// 类型状态标记：取消托孤态（写入端在有在途写盘时取消，待在途批次结束后自动清理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleAborted;

/// 类型状态标记：后台写盘失败，等待调用方提取首个 I/O 错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandleFailed {
    pub error: PureIoError,
}

/// 类型状态标记：终态毒化（错误已提取、未刷出缓冲已清空，禁止继续写入以防错位空洞）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandlePoisoned;

/// 句柄共享核心数据（跨类型状态转移零拷贝搬移）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandleCore {
    pub handle_id: WriteHandleId,
    pub file_id: FileId,
    pub position: u64,
    pub buffered_len: usize,
    pub chunks: Vec<QueuedChunk>,
    pub direct_io_enabled: bool,
    pub backpressured: bool,
}

/// 编译期类型状态封装的单个写入句柄：非法生命周期转移在编译期即不可表达。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterHandleFlow<S> {
    core: HandleCore,
    state: S,
    _marker: PhantomData<S>,
}

impl WriterHandleFlow<HandleIdle> {
    /// 创建处于 `Idle` 态的新写入句柄。
    pub fn open(
        handle_id: WriteHandleId,
        file_id: FileId,
        start_offset: u64,
        direct_io_enabled: bool,
    ) -> Self {
        Self {
            core: HandleCore {
                handle_id,
                file_id,
                position: start_offset,
                buffered_len: 0,
                chunks: Vec::new(),
                direct_io_enabled,
                backpressured: false,
            },
            state: HandleIdle,
            _marker: PhantomData,
        }
    }

    /// 推入缓冲块并保持 `Idle`。
    pub fn push(&mut self, chunk: QueuedChunk) {
        self.core.buffered_len += chunk.len;
        self.core.chunks.push(chunk);
    }

    /// 边缘触发入队：`Idle` -> `Queued`。
    pub fn enqueue(self) -> WriterHandleFlow<HandleQueued> {
        WriterHandleFlow {
            core: self.core,
            state: HandleQueued,
            _marker: PhantomData,
        }
    }

    /// 直接进入在途写入并用 `replacement` 置换内部缓冲（保留已有容量）：`Idle` -> `Writing`。
    pub fn begin_writing_swap(
        mut self,
        mut replacement: Vec<QueuedChunk>,
    ) -> (WriterHandleFlow<HandleWriting>, u64, Vec<QueuedChunk>) {
        let offset = self.core.position;
        replacement.clear();
        let drained = std::mem::replace(&mut self.core.chunks, replacement);
        let len = self.core.buffered_len;
        self.core.buffered_len = 0;
        self.core.position += len as u64;
        (
            WriterHandleFlow {
                core: self.core,
                state: HandleWriting { requeued: false },
                _marker: PhantomData,
            },
            offset,
            drained,
        )
    }

    /// 直接进入在途写入：`Idle` -> `Writing`（用于无死锁兜底刷盘或收尾直接刷盘）。
    pub fn begin_writing(self) -> (WriterHandleFlow<HandleWriting>, u64, Vec<QueuedChunk>) {
        self.begin_writing_swap(Vec::new())
    }

    /// 优雅关闭空句柄时直接释放；若有残余缓冲需先 `begin_writing` 再切入 `Closing`。
    pub fn into_aborted_chunks(self) -> Vec<QueuedChunk> {
        self.core.chunks
    }
}

impl WriterHandleFlow<HandleQueued> {
    /// 已入队期间继续推入缓冲块。
    pub fn push(&mut self, chunk: QueuedChunk) {
        self.core.buffered_len += chunk.len;
        self.core.chunks.push(chunk);
    }

    /// 后台调度器领取批次并用 `replacement` 置换内部缓冲（避免容量归零）：`Queued` -> `Writing`。
    pub fn take_for_writing_swap(
        mut self,
        mut replacement: Vec<QueuedChunk>,
    ) -> (WriterHandleFlow<HandleWriting>, u64, Vec<QueuedChunk>) {
        let offset = self.core.position;
        replacement.clear();
        let drained = std::mem::replace(&mut self.core.chunks, replacement);
        let len = self.core.buffered_len;
        self.core.buffered_len = 0;
        self.core.position += len as u64;
        (
            WriterHandleFlow {
                core: self.core,
                state: HandleWriting { requeued: false },
                _marker: PhantomData,
            },
            offset,
            drained,
        )
    }

    /// 后台调度器领取批次：`Queued` -> `Writing`。
    pub fn take_for_writing(self) -> (WriterHandleFlow<HandleWriting>, u64, Vec<QueuedChunk>) {
        self.take_for_writing_swap(Vec::new())
    }

    /// 取消未进入在途写盘的已入队句柄：直接回收全部未写块。
    pub fn into_aborted_chunks(self) -> Vec<QueuedChunk> {
        self.core.chunks
    }
}

impl WriterHandleFlow<HandleWriting> {
    /// 在途写盘期间推入新缓冲块，若满足边缘触发条件返回 `true` 并标记 `requeued = true`。
    pub fn push_and_mark_requeue(&mut self, chunk: QueuedChunk, should_enqueue: bool) -> bool {
        self.core.buffered_len += chunk.len;
        self.core.chunks.push(chunk);
        if should_enqueue && !self.state.requeued {
            self.state.requeued = true;
            true
        } else {
            false
        }
    }

    /// 在途写盘期间收到优雅关闭请求：`Writing` -> `Closing`。
    pub fn request_close(self) -> WriterHandleFlow<HandleClosing> {
        WriterHandleFlow {
            core: self.core,
            state: HandleClosing,
            _marker: PhantomData,
        }
    }

    /// 在途写盘期间被外部取消：`Writing` -> `Aborted`（托孤，并立即回收待写缓冲）。
    pub fn abort_in_flight(mut self) -> (WriterHandleFlow<HandleAborted>, Vec<QueuedChunk>) {
        let discarded = std::mem::take(&mut self.core.chunks);
        self.core.buffered_len = 0;
        self.core.backpressured = false;
        (
            WriterHandleFlow {
                core: self.core,
                state: HandleAborted,
                _marker: PhantomData,
            },
            discarded,
        )
    }

    /// 在途写盘成功完成：按 `requeued` 标志转换回 `Queued` 或 `Idle`。
    pub fn finish_ok(self) -> WritingOkNext {
        if self.state.requeued {
            WritingOkNext::Queued(WriterHandleFlow {
                core: self.core,
                state: HandleQueued,
                _marker: PhantomData,
            })
        } else {
            WritingOkNext::Idle(WriterHandleFlow {
                core: self.core,
                state: HandleIdle,
                _marker: PhantomData,
            })
        }
    }

    /// 在途写盘失败：`Writing` -> `Failed`，清空残余缓冲并回收。
    pub fn finish_err(
        mut self,
        error: PureIoError,
    ) -> (WriterHandleFlow<HandleFailed>, Vec<QueuedChunk>) {
        let discarded = std::mem::take(&mut self.core.chunks);
        self.core.buffered_len = 0;
        (
            WriterHandleFlow {
                core: self.core,
                state: HandleFailed { error },
                _marker: PhantomData,
            },
            discarded,
        )
    }
}

/// `Writing` 成功完成后的互斥后继类型状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WritingOkNext {
    Idle(WriterHandleFlow<HandleIdle>),
    Queued(WriterHandleFlow<HandleQueued>),
}

impl WriterHandleFlow<HandleClosing> {
    /// 优雅关闭等待期间若被取消：`Closing` -> `Aborted`。
    pub fn abort_in_flight(mut self) -> (WriterHandleFlow<HandleAborted>, Vec<QueuedChunk>) {
        let discarded = std::mem::take(&mut self.core.chunks);
        self.core.buffered_len = 0;
        self.core.backpressured = false;
        (
            WriterHandleFlow {
                core: self.core,
                state: HandleAborted,
                _marker: PhantomData,
            },
            discarded,
        )
    }

    /// 收尾写盘期间若有残余块，用 `replacement` 置换出残余批次；否则完全关闭。
    pub fn take_remaining_or_finish_swap(
        mut self,
        mut replacement: Vec<QueuedChunk>,
    ) -> Result<(Self, u64, Vec<QueuedChunk>), HandleCore> {
        if self.core.chunks.is_empty() {
            Err(self.core)
        } else {
            let offset = self.core.position;
            replacement.clear();
            let drained = std::mem::replace(&mut self.core.chunks, replacement);
            let len = self.core.buffered_len;
            self.core.buffered_len = 0;
            self.core.position += len as u64;
            Ok((self, offset, drained))
        }
    }

    /// 收尾写盘期间若有残余块，可继续取出一批；否则完全关闭。
    pub fn take_remaining_or_finish(self) -> Result<(Self, u64, Vec<QueuedChunk>), HandleCore> {
        self.take_remaining_or_finish_swap(Vec::new())
    }

    /// 收尾期间写盘失败：回收残余块并返回错误。
    pub fn fail_close(mut self, error: PureIoError) -> (PureIoError, Vec<QueuedChunk>) {
        let discarded = std::mem::take(&mut self.core.chunks);
        self.core.buffered_len = 0;
        (error, discarded)
    }
}

impl WriterHandleFlow<HandleFailed> {
    /// 提取首个 I/O 错误并将句柄永久毒化：`Failed` -> `Poisoned`。
    pub fn take_error_and_poison(self) -> (WriterHandleFlow<HandlePoisoned>, PureIoError) {
        (
            WriterHandleFlow {
                core: self.core,
                state: HandlePoisoned,
                _marker: PhantomData,
            },
            self.state.error,
        )
    }
}

impl<S> WriterHandleFlow<S> {
    #[inline]
    pub fn core(&self) -> &HandleCore {
        &self.core
    }

    #[inline]
    pub fn core_mut(&mut self) -> &mut HandleCore {
        &mut self.core
    }
}

// ───────────────────────── 集中写入 Sans-I/O 调度器 ─────────────────────────

/// 写入调度器向运行时发出的副作用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterEffect {
    /// 提交一个连续的定位向量化写盘批次（可选优先 Direct I/O）。
    ///
    /// `chunks` 的所有权直接移交给运行时，写盘结束后须原样交回
    /// [`WriterScheduler::on_batch_completed`]，以实现零克隆 Direct I/O 降级重放与缓冲向量复用。
    SubmitBatch {
        batch_id: BatchId,
        handle_id: WriteHandleId,
        file_id: FileId,
        offset: u64,
        prefer_direct_io: bool,
        chunks: Vec<QueuedChunk>,
    },
    /// 批量归还已完成或已丢弃的零拷贝缓冲块到 `MemPool`。
    ///
    /// 直接复用原始 `Vec<QueuedChunk>`（零二次 `Vec<ChunkId>` 分配）；运行时归还池页后可调用
    /// [`WriterScheduler::return_chunk_vec`] 归还该向量容量。
    RecycleChunks(Vec<QueuedChunk>),
    /// 全局软上限解除，唤醒全部被背压挂起的写入句柄
    WakeBackpressured(Vec<WriteHandleId>),
    /// 通知写入句柄优雅关闭完成（携带最终写盘结果）
    NotifyHandleClosed {
        handle_id: WriteHandleId,
        result: Result<(), PureIoError>,
    },
}

/// 推入缓冲块后的同步反馈结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    /// 立即接收且未触及全局软上限
    Accepted,
    /// 已推入当前块，但全局积压达到软上限，调用方须挂起直至收到 `WakeBackpressured`
    Backpressured,
    /// 句柄处于失败/毒化/不存在状态，调用方应停止写入并上报错误
    Rejected(PureIoError),
}

enum HandleSlot {
    Idle(WriterHandleFlow<HandleIdle>),
    Queued(WriterHandleFlow<HandleQueued>),
    Writing(WriterHandleFlow<HandleWriting>),
    Closing(WriterHandleFlow<HandleClosing>),
    Aborted(WriterHandleFlow<HandleAborted>),
    Failed(WriterHandleFlow<HandleFailed>),
    Poisoned(WriterHandleFlow<HandlePoisoned>),
    /// 内部原地状态切换占位态，绝不跨方法暴露
    Transitioning,
}

impl HandleSlot {
    fn core(&self) -> &HandleCore {
        match self {
            Self::Idle(h) => h.core(),
            Self::Queued(h) => h.core(),
            Self::Writing(h) => h.core(),
            Self::Closing(h) => h.core(),
            Self::Aborted(h) => h.core(),
            Self::Failed(h) => h.core(),
            Self::Poisoned(h) => h.core(),
            Self::Transitioning => unreachable!("HandleSlot::Transitioning 不可对外可见"),
        }
    }

    fn core_mut(&mut self) -> &mut HandleCore {
        match self {
            Self::Idle(h) => h.core_mut(),
            Self::Queued(h) => h.core_mut(),
            Self::Writing(h) => h.core_mut(),
            Self::Closing(h) => h.core_mut(),
            Self::Aborted(h) => h.core_mut(),
            Self::Failed(h) => h.core_mut(),
            Self::Poisoned(h) => h.core_mut(),
            Self::Transitioning => unreachable!("HandleSlot::Transitioning 不可对外可见"),
        }
    }

    fn take_core(self) -> HandleCore {
        match self {
            Self::Idle(h) => h.core,
            Self::Queued(h) => h.core,
            Self::Writing(h) => h.core,
            Self::Closing(h) => h.core,
            Self::Aborted(h) => h.core,
            Self::Failed(h) => h.core,
            Self::Poisoned(h) => h.core,
            Self::Transitioning => unreachable!("HandleSlot::Transitioning 不可对外可见"),
        }
    }
}

struct InFlightWrite {
    batch_id: BatchId,
    slot_idx: usize,
    handle_id: WriteHandleId,
    file_id: FileId,
    offset: u64,
    total_len: usize,
    prefer_direct_io: bool,
    remaining_batches: VecDeque<PlannedWriteBatch>,
}

const MAX_POOLED_CHUNK_VECS: usize = 8;

/// 纯 Sans-I/O 集中式写入调度器。
///
/// 完整忠实复现 `write_client` 的全部并发不变量：
/// 1. 单线程串行消费写盘队列（任意时刻最多 1 批在途磁盘 I/O）；
/// 2. 边缘触发入队（单句柄达到 `suggest_flush_size`、块数达到 `MAX_IOV_BUFFERS_PER_BATCH`
///    或全局总积压达到 `max_buffered_size`）；
/// 3. 全局软上限背压 + 队列空闲但总积压超限时自动刷出最大 `Idle` 句柄防死锁（`backpressured_count` 使无背压常态 O(1)）；
/// 4. Direct I/O 对齐分批与驱动不支持时的无损零克隆降级重放（已 `Aborted` 句柄跳过无用重放）；
/// 5. 取消托孤（`Aborted`）与失败毒化（`Failed` -> `Poisoned`）闭环零泄漏；
/// 6. 基于 `Slab` 原地更新与 `Vec<QueuedChunk>` 容量池，稳态每批落盘零克隆、零额外 `Vec` 分配。
pub struct WriterScheduler {
    suggest_flush_size: usize,
    max_buffered_size: usize,
    total_buffered: usize,
    backpressured_count: usize,
    slots: Slab<HandleSlot>,
    id_to_slot: HashMap<WriteHandleId, usize>,
    flush_queue: VecDeque<(usize, WriteHandleId)>,
    in_flight: Option<InFlightWrite>,
    next_batch_id: u64,
    vec_pool: Vec<Vec<QueuedChunk>>,
}

impl WriterScheduler {
    /// 创建集中式写入调度器。
    pub fn new(suggest_flush_size: usize, max_buffered_size: usize) -> Self {
        Self {
            suggest_flush_size: suggest_flush_size.max(ALIGN as usize),
            max_buffered_size: max_buffered_size.max(ALIGN as usize),
            total_buffered: 0,
            backpressured_count: 0,
            slots: Slab::new(),
            id_to_slot: HashMap::new(),
            flush_queue: VecDeque::new(),
            in_flight: None,
            next_batch_id: 0,
            vec_pool: Vec::with_capacity(MAX_POOLED_CHUNK_VECS),
        }
    }

    /// 当前全局待写入缓冲总字节数（含排队中与尚未领取的块）。
    #[inline]
    pub const fn total_buffered(&self) -> usize {
        self.total_buffered
    }

    /// 当前处于全局软上限背压等待中的句柄数。
    #[inline]
    pub const fn backpressured_count(&self) -> usize {
        self.backpressured_count
    }

    /// 当前活跃写入句柄数。
    #[inline]
    pub fn handle_count(&self) -> usize {
        self.slots.len()
    }

    /// 当前是否存在在途写盘批次。
    #[inline]
    pub const fn has_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// 归还已消费完毕的 `Vec<QueuedChunk>` 容量以供后续刷盘复用（可选优化）。
    pub fn return_chunk_vec(&mut self, mut buf: Vec<QueuedChunk>) {
        if self.vec_pool.len() < MAX_POOLED_CHUNK_VECS
            && buf.capacity() > 0
            && buf.capacity() <= MAX_IOV_BUFFERS_PER_BATCH * 2
        {
            buf.clear();
            self.vec_pool.push(buf);
        }
    }

    #[inline]
    fn pop_chunk_vec(&mut self) -> Vec<QueuedChunk> {
        self.vec_pool.pop().unwrap_or_default()
    }

    #[inline]
    fn update_backpressure_count(&mut self, was_bp: bool, now_bp: bool) {
        if !was_bp && now_bp {
            self.backpressured_count += 1;
        } else if was_bp && !now_bp {
            self.backpressured_count = self.backpressured_count.saturating_sub(1);
        }
    }

    fn remove_slot(&mut self, slot_idx: usize, handle_id: WriteHandleId) -> Option<HandleSlot> {
        if self.slots.get(slot_idx).map(|s| s.core().handle_id) != Some(handle_id) {
            return None;
        }
        let removed = self.slots.remove(slot_idx);
        self.id_to_slot.remove(&handle_id);
        if removed.core().backpressured {
            self.backpressured_count = self.backpressured_count.saturating_sub(1);
        }
        Some(removed)
    }

    /// 注册新的写入句柄（初始进入 `Idle` 态）。
    pub fn open_handle(
        &mut self,
        handle_id: WriteHandleId,
        file_id: FileId,
        start_offset: u64,
        direct_io_enabled: bool,
    ) {
        if let Some(&old_idx) = self.id_to_slot.get(&handle_id)
            && let Some(old_slot) = self.remove_slot(old_idx, handle_id)
        {
            let old_core = old_slot.take_core();
            self.total_buffered = self.total_buffered.saturating_sub(old_core.buffered_len);
            self.return_chunk_vec(old_core.chunks);
        }
        let mut handle = WriterHandleFlow::open(handle_id, file_id, start_offset, direct_io_enabled);
        handle.core_mut().chunks = self.pop_chunk_vec();
        let idx = self.slots.insert(HandleSlot::Idle(handle));
        self.id_to_slot.insert(handle_id, idx);
    }

    /// 推入一块零拷贝缓冲，返回背压/拒绝反馈并将产生的写盘或回收副作用写入 `out`。
    pub fn push_chunk(
        &mut self,
        handle_id: WriteHandleId,
        chunk: QueuedChunk,
        out: &mut Vec<WriterEffect>,
    ) -> PushOutcome {
        let Some(&slot_idx) = self.id_to_slot.get(&handle_id) else {
            out.push(WriterEffect::RecycleChunks(vec![chunk]));
            return PushOutcome::Rejected(PureIoError::new(
                io::ErrorKind::BrokenPipe,
                "写入句柄已关闭或不存在",
            ));
        };

        let outcome = match &mut self.slots[slot_idx] {
            HandleSlot::Failed(_) => {
                let HandleSlot::Failed(f) =
                    std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                else {
                    unreachable!()
                };
                let (poisoned, err) = f.take_error_and_poison();
                self.slots[slot_idx] = HandleSlot::Poisoned(poisoned);
                out.push(WriterEffect::RecycleChunks(vec![chunk]));
                return PushOutcome::Rejected(err);
            }
            HandleSlot::Poisoned(_) => {
                out.push(WriterEffect::RecycleChunks(vec![chunk]));
                return PushOutcome::Rejected(PureIoError::new(
                    io::ErrorKind::BrokenPipe,
                    "写入句柄已因先前错误毒化",
                ));
            }
            HandleSlot::Closing(_) => {
                out.push(WriterEffect::RecycleChunks(vec![chunk]));
                return PushOutcome::Rejected(PureIoError::new(
                    io::ErrorKind::BrokenPipe,
                    "写入句柄正在关闭",
                ));
            }
            HandleSlot::Aborted(_) => {
                out.push(WriterEffect::RecycleChunks(vec![chunk]));
                return PushOutcome::Rejected(PureIoError::new(
                    io::ErrorKind::BrokenPipe,
                    "写入句柄已中止",
                ));
            }
            HandleSlot::Idle(h) => {
                let prev_bp = h.core().backpressured;
                h.push(chunk);
                self.total_buffered += chunk.len;
                let backpressured = self.total_buffered >= self.max_buffered_size;
                let should_flush = h.core().buffered_len >= self.suggest_flush_size
                    || h.core().chunks.len() >= MAX_IOV_BUFFERS_PER_BATCH
                    || backpressured;
                h.core_mut().backpressured = backpressured;
                if should_flush {
                    let HandleSlot::Idle(owned) =
                        std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                    else {
                        unreachable!()
                    };
                    self.slots[slot_idx] = HandleSlot::Queued(owned.enqueue());
                    self.flush_queue.push_back((slot_idx, handle_id));
                }
                self.update_backpressure_count(prev_bp, backpressured);
                if backpressured {
                    PushOutcome::Backpressured
                } else {
                    PushOutcome::Accepted
                }
            }
            HandleSlot::Queued(h) => {
                let prev_bp = h.core().backpressured;
                h.push(chunk);
                self.total_buffered += chunk.len;
                let backpressured = self.total_buffered >= self.max_buffered_size;
                h.core_mut().backpressured = backpressured;
                self.update_backpressure_count(prev_bp, backpressured);
                if backpressured {
                    PushOutcome::Backpressured
                } else {
                    PushOutcome::Accepted
                }
            }
            HandleSlot::Writing(h) => {
                let prev_bp = h.core().backpressured;
                let next_total = self.total_buffered + chunk.len;
                let backpressured = next_total >= self.max_buffered_size;
                let should_flush = (h.core().buffered_len + chunk.len) >= self.suggest_flush_size
                    || (h.core().chunks.len() + 1) >= MAX_IOV_BUFFERS_PER_BATCH
                    || backpressured;
                let enqueued_now = h.push_and_mark_requeue(chunk, should_flush);
                self.total_buffered = next_total;
                h.core_mut().backpressured = backpressured;
                if enqueued_now {
                    self.flush_queue.push_back((slot_idx, handle_id));
                }
                self.update_backpressure_count(prev_bp, backpressured);
                if backpressured {
                    PushOutcome::Backpressured
                } else {
                    PushOutcome::Accepted
                }
            }
            HandleSlot::Transitioning => unreachable!(),
        };

        self.pump_next_batch(out);
        outcome
    }

    /// 优雅刷盘并关闭指定句柄（有未写缓冲或存在在途写入时异步完成并最终发射 `NotifyHandleClosed`）。
    pub fn flush_and_close(&mut self, handle_id: WriteHandleId, out: &mut Vec<WriterEffect>) {
        let Some(&slot_idx) = self.id_to_slot.get(&handle_id) else {
            out.push(WriterEffect::NotifyHandleClosed {
                handle_id,
                result: Ok(()),
            });
            return;
        };

        match &self.slots[slot_idx] {
            HandleSlot::Failed(_) => {
                let HandleSlot::Failed(f) = self.remove_slot(slot_idx, handle_id).unwrap() else {
                    unreachable!()
                };
                let (poisoned, err) = f.take_error_and_poison();
                self.return_chunk_vec(poisoned.core.chunks);
                out.push(WriterEffect::NotifyHandleClosed {
                    handle_id,
                    result: Err(err),
                });
            }
            HandleSlot::Poisoned(_) => {
                if let Some(slot) = self.remove_slot(slot_idx, handle_id) {
                    self.return_chunk_vec(slot.take_core().chunks);
                }
                out.push(WriterEffect::NotifyHandleClosed {
                    handle_id,
                    result: Ok(()),
                });
            }
            HandleSlot::Idle(h) if h.core().chunks.is_empty() => {
                if let Some(slot) = self.remove_slot(slot_idx, handle_id) {
                    self.return_chunk_vec(slot.take_core().chunks);
                }
                out.push(WriterEffect::NotifyHandleClosed {
                    handle_id,
                    result: Ok(()),
                });
            }
            HandleSlot::Idle(_) => {
                let HandleSlot::Idle(h) =
                    std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                else {
                    unreachable!()
                };
                self.slots[slot_idx] = HandleSlot::Closing(WriterHandleFlow {
                    core: h.core,
                    state: HandleClosing,
                    _marker: PhantomData,
                });
                self.flush_queue.push_back((slot_idx, handle_id));
                self.pump_next_batch(out);
            }
            HandleSlot::Queued(_) => {
                let HandleSlot::Queued(h) =
                    std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                else {
                    unreachable!()
                };
                self.slots[slot_idx] = HandleSlot::Closing(WriterHandleFlow {
                    core: h.core,
                    state: HandleClosing,
                    _marker: PhantomData,
                });
                self.pump_next_batch(out);
            }
            HandleSlot::Writing(_) => {
                let HandleSlot::Writing(h) =
                    std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                else {
                    unreachable!()
                };
                self.slots[slot_idx] = HandleSlot::Closing(h.request_close());
            }
            HandleSlot::Closing(_) | HandleSlot::Aborted(_) => {}
            HandleSlot::Transitioning => unreachable!(),
        }
    }

    /// 立即中止句柄（无在途写入时立刻删除并回收缓冲；有在途写入时切入 `Aborted` 托孤态）。
    pub fn abort_handle(&mut self, handle_id: WriteHandleId, out: &mut Vec<WriterEffect>) {
        let Some(&slot_idx) = self.id_to_slot.get(&handle_id) else {
            return;
        };

        let discarded = match &self.slots[slot_idx] {
            HandleSlot::Idle(_) | HandleSlot::Queued(_) => {
                let slot = self.remove_slot(slot_idx, handle_id).unwrap();
                match slot {
                    HandleSlot::Idle(h) => h.into_aborted_chunks(),
                    HandleSlot::Queued(h) => h.into_aborted_chunks(),
                    _ => unreachable!(),
                }
            }
            HandleSlot::Writing(_) => {
                let HandleSlot::Writing(h) =
                    std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                else {
                    unreachable!()
                };
                let was_bp = h.core().backpressured;
                let (aborted, chunks) = h.abort_in_flight();
                self.slots[slot_idx] = HandleSlot::Aborted(aborted);
                self.update_backpressure_count(was_bp, false);
                chunks
            }
            HandleSlot::Closing(_) => {
                let HandleSlot::Closing(c) =
                    std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                else {
                    unreachable!()
                };
                let was_bp = c.core().backpressured;
                let (aborted, chunks) = c.abort_in_flight();
                self.slots[slot_idx] = HandleSlot::Aborted(aborted);
                self.update_backpressure_count(was_bp, false);
                chunks
            }
            HandleSlot::Aborted(_) => Vec::new(),
            HandleSlot::Failed(_) | HandleSlot::Poisoned(_) => {
                if let Some(slot) = self.remove_slot(slot_idx, handle_id) {
                    self.return_chunk_vec(slot.take_core().chunks);
                }
                Vec::new()
            }
            HandleSlot::Transitioning => unreachable!(),
        };

        self.reclaim_discarded(discarded, out);
        self.maybe_wake_backpressured(out);
        self.pump_next_batch(out);
    }

    /// 外部运行时完成一次 [`WriterEffect::SubmitBatch`] 后回调本方法推进调度器，
    /// 并原样交回该批次的 `chunks` 向量以实现零克隆降级重放与直接归还复用。
    pub fn on_batch_completed(
        &mut self,
        batch_id: BatchId,
        chunks: Vec<QueuedChunk>,
        result: Result<(), PureIoError>,
        out: &mut Vec<WriterEffect>,
    ) {
        let Some(mut inflight) = self.in_flight.take() else {
            if !chunks.is_empty() {
                out.push(WriterEffect::RecycleChunks(chunks));
            } else {
                self.return_chunk_vec(chunks);
            }
            return;
        };
        if inflight.batch_id != batch_id {
            self.in_flight = Some(inflight);
            if !chunks.is_empty() {
                out.push(WriterEffect::RecycleChunks(chunks));
            } else {
                self.return_chunk_vec(chunks);
            }
            return;
        }

        let is_aborted = match self.slots.get(inflight.slot_idx) {
            Some(HandleSlot::Aborted(a)) if a.core().handle_id == inflight.handle_id => true,
            Some(slot) if slot.core().handle_id == inflight.handle_id => false,
            _ => true,
        };

        // Direct I/O 降级重放：仅当句柄未中止且错误属于文件系统/驱动不支持时，
        // 关闭该句柄 Direct I/O 路由并零克隆重放当前批次，绝不丢数据
        if !is_aborted
            && let Err(ref err) = result
            && inflight.prefer_direct_io
            && is_direct_io_fallback_error(err)
        {
            if let Some(slot) = self.slots.get_mut(inflight.slot_idx)
                && slot.core().handle_id == inflight.handle_id
            {
                slot.core_mut().direct_io_enabled = false;
            }
            inflight.prefer_direct_io = false;
            for b in &mut inflight.remaining_batches {
                b.prefer_direct_io = false;
            }
            let retry_id = self.alloc_batch_id();
            let submit = WriterEffect::SubmitBatch {
                batch_id: retry_id,
                handle_id: inflight.handle_id,
                file_id: inflight.file_id,
                offset: inflight.offset,
                prefer_direct_io: false,
                chunks,
            };
            inflight.batch_id = retry_id;
            self.in_flight = Some(inflight);
            out.push(submit);
            return;
        }

        // 无论成功、中止或不可降级失败，先扣减总积压并直接归还当前批次缓冲块（零二次 Vec<ChunkId> 分配）
        self.total_buffered = self.total_buffered.saturating_sub(inflight.total_len);
        if !chunks.is_empty() {
            out.push(WriterEffect::RecycleChunks(chunks));
        } else {
            self.return_chunk_vec(chunks);
        }

        // 若句柄在途期间已切入 Aborted 托孤态：直接丢弃尚未提交的剩余子批次并清理槽位
        if is_aborted {
            self.reclaim_planned_batches(inflight.remaining_batches, out);
            if let Some(slot) = self.remove_slot(inflight.slot_idx, inflight.handle_id) {
                self.return_chunk_vec(slot.take_core().chunks);
            }
            self.maybe_wake_backpressured(out);
            self.pump_next_batch(out);
            return;
        }

        let slot_idx = inflight.slot_idx;
        let handle_id = inflight.handle_id;

        match result {
            Ok(()) => {
                // 若当前句柄还有拆分出的后续子批次，零克隆提交下一个子批次
                if let Some(next_batch) = inflight.remaining_batches.pop_front() {
                    let next_id = self.alloc_batch_id();
                    let submit = WriterEffect::SubmitBatch {
                        batch_id: next_id,
                        handle_id,
                        file_id: inflight.file_id,
                        offset: next_batch.offset,
                        prefer_direct_io: next_batch.prefer_direct_io,
                        chunks: next_batch.chunks,
                    };
                    self.in_flight = Some(InFlightWrite {
                        batch_id: next_id,
                        slot_idx,
                        handle_id,
                        file_id: inflight.file_id,
                        offset: next_batch.offset,
                        total_len: next_batch.total_len,
                        prefer_direct_io: next_batch.prefer_direct_io,
                        remaining_batches: inflight.remaining_batches,
                    });
                    self.maybe_wake_backpressured(out);
                    out.push(submit);
                    return;
                }

                // 本轮所有子批次均落盘成功，原地结算句柄状态
                if self.slots.get(slot_idx).map(|s| s.core().handle_id) == Some(handle_id) {
                    match &self.slots[slot_idx] {
                        HandleSlot::Writing(_) => {
                            let HandleSlot::Writing(w) = std::mem::replace(
                                &mut self.slots[slot_idx],
                                HandleSlot::Transitioning,
                            ) else {
                                unreachable!()
                            };
                            self.slots[slot_idx] = match w.finish_ok() {
                                WritingOkNext::Idle(idle) => HandleSlot::Idle(idle),
                                WritingOkNext::Queued(queued) => HandleSlot::Queued(queued),
                            };
                        }
                        HandleSlot::Closing(c) if c.core().chunks.is_empty() => {
                            if let Some(slot) = self.remove_slot(slot_idx, handle_id) {
                                self.return_chunk_vec(slot.take_core().chunks);
                            }
                            out.push(WriterEffect::NotifyHandleClosed {
                                handle_id,
                                result: Ok(()),
                            });
                        }
                        HandleSlot::Closing(_) => {
                            self.flush_queue.push_back((slot_idx, handle_id));
                        }
                        HandleSlot::Aborted(_) => {
                            if let Some(slot) = self.remove_slot(slot_idx, handle_id) {
                                self.return_chunk_vec(slot.take_core().chunks);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Err(io_err) => {
                // 失败：直接归还本轮尚未提交的剩余子批次（零二次聚合分配）
                self.reclaim_planned_batches(inflight.remaining_batches, out);

                if self.slots.get(slot_idx).map(|s| s.core().handle_id) == Some(handle_id) {
                    match &self.slots[slot_idx] {
                        HandleSlot::Writing(_) => {
                            let HandleSlot::Writing(w) = std::mem::replace(
                                &mut self.slots[slot_idx],
                                HandleSlot::Transitioning,
                            ) else {
                                unreachable!()
                            };
                            let (failed, discarded) = w.finish_err(io_err);
                            self.slots[slot_idx] = HandleSlot::Failed(failed);
                            self.reclaim_discarded(discarded, out);
                        }
                        HandleSlot::Closing(_) => {
                            let HandleSlot::Closing(c) =
                                self.remove_slot(slot_idx, handle_id).unwrap()
                            else {
                                unreachable!()
                            };
                            let (err, discarded) = c.fail_close(io_err);
                            self.reclaim_discarded(discarded, out);
                            out.push(WriterEffect::NotifyHandleClosed {
                                handle_id,
                                result: Err(err),
                            });
                        }
                        HandleSlot::Aborted(_) => {
                            if let Some(slot) = self.remove_slot(slot_idx, handle_id) {
                                self.return_chunk_vec(slot.take_core().chunks);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        self.maybe_wake_backpressured(out);
        self.pump_next_batch(out);
    }

    fn alloc_batch_id(&mut self) -> BatchId {
        self.next_batch_id += 1;
        BatchId(self.next_batch_id)
    }

    fn reclaim_discarded(&mut self, discarded: Vec<QueuedChunk>, out: &mut Vec<WriterEffect>) {
        if discarded.is_empty() {
            self.return_chunk_vec(discarded);
            return;
        }
        let bytes: usize = discarded.iter().map(|c| c.len).sum();
        self.total_buffered = self.total_buffered.saturating_sub(bytes);
        out.push(WriterEffect::RecycleChunks(discarded));
    }

    fn reclaim_planned_batches(
        &mut self,
        batches: VecDeque<PlannedWriteBatch>,
        out: &mut Vec<WriterEffect>,
    ) {
        for batch in batches {
            self.total_buffered = self.total_buffered.saturating_sub(batch.total_len);
            if !batch.chunks.is_empty() {
                out.push(WriterEffect::RecycleChunks(batch.chunks));
            } else {
                self.return_chunk_vec(batch.chunks);
            }
        }
    }

    fn maybe_wake_backpressured(&mut self, out: &mut Vec<WriterEffect>) {
        if self.backpressured_count == 0 || self.total_buffered >= self.max_buffered_size {
            return;
        }
        let mut woken = Vec::with_capacity(self.backpressured_count);
        for (_, slot) in &mut self.slots {
            if slot.core().backpressured {
                slot.core_mut().backpressured = false;
                woken.push(slot.core().handle_id);
            }
        }
        self.backpressured_count = 0;
        if !woken.is_empty() {
            woken.sort_unstable();
            out.push(WriterEffect::WakeBackpressured(woken));
        }
    }

    /// 尝试从待刷盘队列（或反死锁最大 Idle 句柄）领取下一批提交落盘。
    fn pump_next_batch(&mut self, out: &mut Vec<WriterEffect>) {
        if self.in_flight.is_some() {
            return;
        }

        while let Some((slot_idx, hid)) = self.flush_queue.pop_front() {
            if self.slots.get(slot_idx).map(|s| s.core().handle_id) != Some(hid) {
                continue;
            }
            match &self.slots[slot_idx] {
                HandleSlot::Queued(q) if q.core().chunks.is_empty() => {
                    let HandleSlot::Queued(owned) =
                        std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                    else {
                        unreachable!()
                    };
                    self.slots[slot_idx] = HandleSlot::Idle(WriterHandleFlow {
                        core: owned.core,
                        state: HandleIdle,
                        _marker: PhantomData,
                    });
                }
                HandleSlot::Queued(_) => {
                    let replacement = self.pop_chunk_vec();
                    let HandleSlot::Queued(q) =
                        std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                    else {
                        unreachable!()
                    };
                    let file_id = q.core().file_id;
                    let direct_io = q.core().direct_io_enabled;
                    let total_len = q.core().buffered_len;
                    let (writing, offset, chunks) = q.take_for_writing_swap(replacement);
                    self.slots[slot_idx] = HandleSlot::Writing(writing);
                    self.start_batches_owned(
                        slot_idx,
                        hid,
                        file_id,
                        offset,
                        total_len,
                        direct_io,
                        chunks,
                        out,
                    );
                    return;
                }
                HandleSlot::Closing(c) if c.core().chunks.is_empty() => {
                    if let Some(slot) = self.remove_slot(slot_idx, hid) {
                        self.return_chunk_vec(slot.take_core().chunks);
                    }
                    out.push(WriterEffect::NotifyHandleClosed {
                        handle_id: hid,
                        result: Ok(()),
                    });
                }
                HandleSlot::Closing(_) => {
                    let replacement = self.pop_chunk_vec();
                    let HandleSlot::Closing(c) =
                        std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                    else {
                        unreachable!()
                    };
                    let file_id = c.core().file_id;
                    let direct_io = c.core().direct_io_enabled;
                    let total_len = c.core().buffered_len;
                    match c.take_remaining_or_finish_swap(replacement) {
                        Ok((closing, offset, chunks)) => {
                            self.slots[slot_idx] = HandleSlot::Closing(closing);
                            self.start_batches_owned(
                                slot_idx,
                                hid,
                                file_id,
                                offset,
                                total_len,
                                direct_io,
                                chunks,
                                out,
                            );
                            return;
                        }
                        Err(core) => {
                            self.return_chunk_vec(core.chunks);
                            let _ = self.slots.remove(slot_idx);
                            self.id_to_slot.remove(&hid);
                            if core.backpressured {
                                self.backpressured_count =
                                    self.backpressured_count.saturating_sub(1);
                            }
                            out.push(WriterEffect::NotifyHandleClosed {
                                handle_id: hid,
                                result: Ok(()),
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        // 反死锁兜底：队列已空但全局总积压仍触达软上限时，强制刷出积压最大的 Idle 句柄
        if self.total_buffered >= self.max_buffered_size {
            let largest_idle = self
                .slots
                .iter()
                .filter_map(|(idx, slot)| match slot {
                    HandleSlot::Idle(h) if !h.core().chunks.is_empty() => {
                        Some((idx, h.core().handle_id, h.core().buffered_len))
                    }
                    _ => None,
                })
                .max_by_key(|&(_, _, len)| len)
                .map(|(idx, hid, _)| (idx, hid));

            if let Some((slot_idx, hid)) = largest_idle {
                let replacement = self.pop_chunk_vec();
                let HandleSlot::Idle(h) =
                    std::mem::replace(&mut self.slots[slot_idx], HandleSlot::Transitioning)
                else {
                    unreachable!()
                };
                let file_id = h.core().file_id;
                let direct_io = h.core().direct_io_enabled;
                let total_len = h.core().buffered_len;
                let (writing, offset, chunks) = h.begin_writing_swap(replacement);
                self.slots[slot_idx] = HandleSlot::Writing(writing);
                self.start_batches_owned(
                    slot_idx,
                    hid,
                    file_id,
                    offset,
                    total_len,
                    direct_io,
                    chunks,
                    out,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_batches_owned(
        &mut self,
        slot_idx: usize,
        handle_id: WriteHandleId,
        file_id: FileId,
        offset: u64,
        total_len: usize,
        direct_io_enabled: bool,
        chunks: Vec<QueuedChunk>,
        out: &mut Vec<WriterEffect>,
    ) {
        if chunks.is_empty() {
            self.return_chunk_vec(chunks);
            return;
        }

        // 单批次零分配快速路径：满足 <= 512 IOV 且无需切分时直接移交 `chunks` 所有权
        if chunks.len() <= MAX_IOV_BUFFERS_PER_BATCH {
            let direct_ok = total_len <= MAX_DIRECT_GATHER_BYTES
                && is_batch_direct_io_eligible(direct_io_enabled, offset, &chunks);
            let single_buffered = !direct_io_enabled;
            if direct_ok || single_buffered {
                let batch_id = self.alloc_batch_id();
                out.push(WriterEffect::SubmitBatch {
                    batch_id,
                    handle_id,
                    file_id,
                    offset,
                    prefer_direct_io: direct_ok,
                    chunks,
                });
                self.in_flight = Some(InFlightWrite {
                    batch_id,
                    slot_idx,
                    handle_id,
                    file_id,
                    offset,
                    total_len,
                    prefer_direct_io: direct_ok,
                    remaining_batches: VecDeque::new(),
                });
                return;
            }
        }

        // 慢路径：需要按 512-IOV / 4 MiB / 4KB 对齐边界切分为多个子批次，随后归还原向量容量
        let mut planned: VecDeque<PlannedWriteBatch> =
            split_write_batches(offset, &chunks, direct_io_enabled).into();
        self.return_chunk_vec(chunks);
        let Some(first) = planned.pop_front() else {
            return;
        };
        let batch_id = self.alloc_batch_id();
        out.push(WriterEffect::SubmitBatch {
            batch_id,
            handle_id,
            file_id,
            offset: first.offset,
            prefer_direct_io: first.prefer_direct_io,
            chunks: first.chunks,
        });
        self.in_flight = Some(InFlightWrite {
            batch_id,
            slot_idx,
            handle_id,
            file_id,
            offset: first.offset,
            total_len: first.total_len,
            prefer_direct_io: first.prefer_direct_io,
            remaining_batches: planned,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_scheduler_soft_limit_backpressure_and_direct_io_fallback() {
        let mut sched = WriterScheduler::new(16 * 1024, 16 * 1024);
        let h1 = WriteHandleId(1);
        let h2 = WriteHandleId(2);
        sched.open_handle(h1, FileId(1), 0, true);
        sched.open_handle(h2, FileId(1), 65536, true);

        let mut out = Vec::new();
        // h1 推 8KB（未达 16KB 软上限）
        assert_eq!(
            sched.push_chunk(
                h1,
                QueuedChunk {
                    id: ChunkId(1),
                    len: 8192,
                    addr_aligned_4k: true,
                },
                &mut out
            ),
            PushOutcome::Accepted
        );
        assert!(out.is_empty());
        assert_eq!(sched.backpressured_count(), 0);

        // h2 再推 8KB -> 全局 16KB 触发软上限背压，并提交 h2 的 Direct I/O 批次
        assert_eq!(
            sched.push_chunk(
                h2,
                QueuedChunk {
                    id: ChunkId(2),
                    len: 8192,
                    addr_aligned_4k: true,
                },
                &mut out
            ),
            PushOutcome::Backpressured
        );
        assert_eq!(sched.backpressured_count(), 1);
        let (batch_id, prefer_direct, batch_chunks) = out
            .drain(..)
            .find_map(|e| match e {
                WriterEffect::SubmitBatch {
                    batch_id,
                    prefer_direct_io,
                    chunks,
                    ..
                } => Some((batch_id, prefer_direct_io, chunks)),
                _ => None,
            })
            .expect("应立即提交写盘批次");
        assert!(prefer_direct);

        // 模拟 Direct I/O 返回 InvalidInput -> 自动降级零克隆重放（绝不报错、不丢失块）
        sched.on_batch_completed(
            batch_id,
            batch_chunks,
            Err(PureIoError::new(io::ErrorKind::InvalidInput, "no direct io")),
            &mut out,
        );
        let (retry_id, retry_direct, retry_chunks) = out
            .drain(..)
            .find_map(|e| match e {
                WriterEffect::SubmitBatch {
                    batch_id,
                    prefer_direct_io,
                    chunks,
                    ..
                } => Some((batch_id, prefer_direct_io, chunks)),
                _ => None,
            })
            .expect("应重放普通缓冲批次");
        assert!(!retry_direct);

        // 重放成功 -> 回收 ChunkId(2)，总积压降至 8KB < 16KB，唤醒被背压的 h2
        sched.on_batch_completed(retry_id, retry_chunks, Ok(()), &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::RecycleChunks(cs) if cs.len() == 1 && cs[0].id == ChunkId(2)
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::WakeBackpressured(ids) if ids == &[h2]
        )));
        assert_eq!(sched.total_buffered(), 8192);
        assert_eq!(sched.backpressured_count(), 0);
    }

    #[test]
    fn writer_scheduler_abort_in_flight_reclaims_cleanly_and_skips_direct_io_fallback() {
        let mut sched = WriterScheduler::new(4096, 65536);
        let h1 = WriteHandleId(1);
        sched.open_handle(h1, FileId(1), 0, true);

        let mut out = Vec::new();
        sched.push_chunk(
            h1,
            QueuedChunk {
                id: ChunkId(1),
                len: 4096,
                addr_aligned_4k: true,
            },
            &mut out,
        );
        let (batch_id, batch_chunks) = out
            .drain(..)
            .find_map(|e| match e {
                WriterEffect::SubmitBatch {
                    batch_id, chunks, ..
                } => Some((batch_id, chunks)),
                _ => None,
            })
            .unwrap();

        // 在途写入期间又推入一块，随后外部取消句柄
        sched.push_chunk(
            h1,
            QueuedChunk {
                id: ChunkId(2),
                len: 4096,
                addr_aligned_4k: true,
            },
            &mut out,
        );
        out.clear();
        sched.abort_handle(h1, &mut out);
        // 排队中的 ChunkId(2) 立即回收，句柄切入 Aborted 托孤态
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::RecycleChunks(cs) if cs.len() == 1 && cs[0].id == ChunkId(2)
        )));
        assert_eq!(sched.handle_count(), 1);

        // 在途批次即使返回 Direct I/O 不支持错误，Aborted 句柄也直接跳过重放并回收 ChunkId(1)
        out.clear();
        sched.on_batch_completed(
            batch_id,
            batch_chunks,
            Err(PureIoError::new(io::ErrorKind::InvalidInput, "no direct io")),
            &mut out,
        );
        assert!(
            !out.iter()
                .any(|e| matches!(e, WriterEffect::SubmitBatch { .. })),
            "已 Aborted 句柄不应再触发无用的 Direct I/O 降级重放"
        );
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::RecycleChunks(cs) if cs.len() == 1 && cs[0].id == ChunkId(1)
        )));
        assert_eq!(sched.handle_count(), 0);
        assert_eq!(sched.total_buffered(), 0);
        assert_eq!(sched.backpressured_count(), 0);
    }

    #[test]
    fn writer_scheduler_reuses_chunk_vec_capacity_and_splits_subbatches_cleanly() {
        let mut sched = WriterScheduler::new(16 * 1024, 64 * 1024);
        let h1 = WriteHandleId(1);
        sched.open_handle(h1, FileId(1), 0, true);

        let mut out = Vec::new();
        // 推入 4 个 4KB 块触发首次单批次快速路径刷盘
        for i in 1..=4u64 {
            assert_eq!(
                sched.push_chunk(
                    h1,
                    QueuedChunk {
                        id: ChunkId(i),
                        len: 4096,
                        addr_aligned_4k: true,
                    },
                    &mut out
                ),
                PushOutcome::Accepted
            );
        }
        let (b1, chunks1) = out
            .drain(..)
            .find_map(|e| match e {
                WriterEffect::SubmitBatch {
                    batch_id, chunks, ..
                } => Some((batch_id, chunks)),
                _ => None,
            })
            .expect("首次应提交单批次");
        assert_eq!(chunks1.len(), 4);
        let cap1 = chunks1.capacity();
        assert!(cap1 >= 4);

        // 完成后归还 Vec 容量到调度器池中，下一批应复用容量
        sched.on_batch_completed(b1, chunks1, Ok(()), &mut out);
        for eff in out.drain(..) {
            if let WriterEffect::RecycleChunks(recycled) = eff {
                assert_eq!(recycled.len(), 4);
                sched.return_chunk_vec(recycled);
            }
        }
        assert_eq!(sched.vec_pool.len(), 1);
        assert!(sched.vec_pool[0].capacity() >= cap1);

        // 混合非对齐块 + 4KB 对齐块：走多子批次切分并逐批零克隆推进
        sched.push_chunk(
            h1,
            QueuedChunk {
                id: ChunkId(10),
                len: 4096,
                addr_aligned_4k: false,
            },
            &mut out,
        );
        sched.push_chunk(
            h1,
            QueuedChunk {
                id: ChunkId(11),
                len: 4096,
                addr_aligned_4k: true,
            },
            &mut out,
        );
        sched.flush_and_close(h1, &mut out);

        // 子批次 1：非对齐缓冲写
        let (sub1_id, sub1_direct, sub1_chunks) = out
            .drain(..)
            .find_map(|e| match e {
                WriterEffect::SubmitBatch {
                    batch_id,
                    prefer_direct_io,
                    chunks,
                    ..
                } => Some((batch_id, prefer_direct_io, chunks)),
                _ => None,
            })
            .expect("子批次 1 应提交");
        assert!(!sub1_direct);
        assert_eq!(sub1_chunks.len(), 1);
        assert_eq!(sub1_chunks[0].id, ChunkId(10));

        // 子批次 1 完成 -> 自动提交子批次 2（4KB 对齐走 Direct I/O）
        sched.on_batch_completed(sub1_id, sub1_chunks, Ok(()), &mut out);
        let (sub2_id, sub2_direct, sub2_chunks) = out
            .drain(..)
            .find_map(|e| match e {
                WriterEffect::SubmitBatch {
                    batch_id,
                    prefer_direct_io,
                    chunks,
                    ..
                } => Some((batch_id, prefer_direct_io, chunks)),
                _ => None,
            })
            .expect("子批次 2 应提交");
        assert!(sub2_direct);
        assert_eq!(sub2_chunks.len(), 1);
        assert_eq!(sub2_chunks[0].id, ChunkId(11));

        // 子批次 2 完成 -> 通知句柄关闭且无残留
        sched.on_batch_completed(sub2_id, sub2_chunks, Ok(()), &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::NotifyHandleClosed {
                handle_id,
                result: Ok(())
            } if *handle_id == h1
        )));
        assert_eq!(sched.handle_count(), 0);
        assert_eq!(sched.total_buffered(), 0);
        assert_eq!(sched.backpressured_count(), 0);
    }
}
