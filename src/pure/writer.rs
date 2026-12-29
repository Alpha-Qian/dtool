//! Sans-I/O 集中式写入缓冲、软上限背压与 Direct I/O 分批调度器（含 [`WriterBridge`] 协议适配层）。
//!
//! 采用扁平 [`WriteHandle`] 结构体 + [`HandleState`] 状态枚举与稠密 `Vec<WriteHandle>` 槽位表，
//! 零 `HashMap`、零 `PhantomData`、零 `Transitioning` 占位态、零 `unreachable!()`：
//! - 支持边缘触发入队、全局软上限背压（`max_buffered_size`）、反死锁兜底刷盘；
//! - 支持 512-IOV / 4 MiB Direct I/O 分批与文件系统不支持时的零克隆降级重放；
//! - 每次 `open_handle` 均分配单调递增代数 `generation`，彻底杜绝同 `handle_id` 覆盖时的 ABA 错乱与块泄漏；
//! - 复用 `Vec<QueuedChunk>` 容量池，稳态每批落盘零克隆、零额外 `Vec` 分配；
//! - 通过 [`WriterBridge`] 将 [`crate::pure::engine::DownloadEngine`] 的 [`crate::pure::effect::WriteEffect`] /
//!   [`crate::pure::effect::WriteEvent`] 协议与多任务共享 [`WriterScheduler`] 无缝桥接。
//!
//! ## 与旧 `write_client` 的有意架构演进说明
//! - **跨平台 4 MiB Direct I/O 批次上限**：调度层统一按 [`MAX_DIRECT_GATHER_BYTES`] 切分，与 Windows `WriteFileGather` 硬件限制对齐；
//! - **句柄级永久 Direct I/O 降级**：一旦底层文件系统/驱动返回不支持，关闭该句柄后续全部批次的 Direct I/O 路由，避免重复触发失败重试；
//! - **全量尾块统一经 `flush_queue` 单在途提交**：消除多协程与后台写入器对同一文件的并发落盘竞争；
//! - **单块部分对齐尾页拆分**：保持调度层 `ChunkId` 所有权 1:1 映射不分裂；若未来运行时需极致尾页吞吐，
//!   可在执行单块 `prefer_direct_io == false` 且 `addr_aligned_4k && len > 4096` 批次时原地按整页前缀 + 尾块拆分写入。

use std::collections::VecDeque;
use std::io;

use crate::pure::effect::{BatchId, ChunkId, FileId, WriteEffect, WriteEvent, WriteHandleId};
use crate::pure::error::PureIoError;
use crate::pure::schedule::ALIGN;

/// 单次定位向量化写入允许提交的最大缓冲块数（低于 Linux `UIO_MAXIOV = 1024`）。
pub const MAX_IOV_BUFFERS_PER_BATCH: usize = 512;

/// 单次 Direct I/O 分散/聚集写入（如 Windows `WriteFileGather`）允许的最大总字节数（4 MiB）。
pub const MAX_DIRECT_GATHER_BYTES: usize = 4 * 1024 * 1024;

const MAX_POOLED_CHUNK_VECS: usize = 8;
const QUEUED_CHUNK_ALIGNED_BIT: u64 = 1u64 << 63;
const QUEUED_CHUNK_LEN_MASK: u64 = !QUEUED_CHUNK_ALIGNED_BIT;

// ───────────────────────── 块描述与纯策略判定 ─────────────────────────

/// 集中写入队列中的单个零拷贝缓冲块元信息（紧凑 16 字节布局：将 4KB 对齐标志压入长度最高位）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedChunk {
    pub id: ChunkId,
    len_and_flags: u64,
}

const _: () = assert!(std::mem::size_of::<QueuedChunk>() <= 16);

impl QueuedChunk {
    /// 构造零拷贝写入块元信息（单块长度上限为 `i64::MAX`，最高位保留为 4KB 地址对齐标志）。
    #[inline]
    pub fn new(id: ChunkId, len: usize, addr_aligned_4k: bool) -> Self {
        let raw_len = (len as u64) & QUEUED_CHUNK_LEN_MASK;
        debug_assert_eq!(raw_len as usize, len, "QueuedChunk 长度不得占用最高标志位");
        let flags = if addr_aligned_4k {
            QUEUED_CHUNK_ALIGNED_BIT
        } else {
            0
        };
        Self {
            id,
            len_and_flags: raw_len | flags,
        }
    }

    /// 该块的有效负载字节数。
    #[inline]
    pub const fn len(self) -> usize {
        (self.len_and_flags & QUEUED_CHUNK_LEN_MASK) as usize
    }

    /// 是否为空块。
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// 该块底层内存地址是否满足 4096 字节对齐（对应 `PinData`）。
    #[inline]
    pub const fn addr_aligned_4k(self) -> bool {
        (self.len_and_flags & QUEUED_CHUNK_ALIGNED_BIT) != 0
    }
}

/// 判断单个缓冲块是否满足 Direct I/O 地址与长度 4KB 对齐条件。
#[inline]
pub const fn is_chunk_direct_io_eligible(c: QueuedChunk) -> bool {
    let len = c.len();
    c.addr_aligned_4k() && len > 0 && (len as u64).is_multiple_of(ALIGN)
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
    chunks.iter().copied().all(is_chunk_direct_io_eligible)
}

/// 纯函数判断 Direct I/O 落盘错误是否属于底层文件系统或过滤驱动不支持场景，
/// 命中后应关闭该句柄后续 Direct I/O 路由并将当前批次无损重放至普通缓冲路径。
pub fn is_direct_io_fallback_error(err: &PureIoError) -> bool {
    is_direct_io_fallback_error_for_os(err, cfg!(windows))
}

#[inline]
fn is_direct_io_fallback_error_for_os(err: &PureIoError, is_windows: bool) -> bool {
    if matches!(
        err.kind,
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    // 仅 Windows 下按 Win32 错误码兜底：
    // ERROR_INVALID_FUNCTION (1) / ERROR_NOT_SUPPORTED (50) / ERROR_INVALID_PARAMETER (87)；
    // 非 Windows 平台不得把 Unix errno=1 (EPERM) 等权限错误误判为不支持 Direct I/O。
    is_windows && matches!(err.raw_os_error, Some(1 | 50 | 87))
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
            && is_chunk_direct_io_eligible(chunks[idx]);

        let mut selected = Vec::new();
        let mut batch_bytes = 0usize;

        if can_try_direct {
            while idx < chunks.len() && selected.len() < MAX_IOV_BUFFERS_PER_BATCH {
                let c = chunks[idx];
                if !is_chunk_direct_io_eligible(c) {
                    break;
                }
                let next_bytes = batch_bytes.checked_add(c.len());
                if !selected.is_empty()
                    && (next_bytes.is_none_or(|sum| sum > MAX_DIRECT_GATHER_BYTES)
                        || next_bytes
                            .and_then(|sum| offset.checked_add(sum as u64))
                            .is_none())
                {
                    break;
                }
                selected.push(c);
                batch_bytes = next_bytes.unwrap_or(c.len());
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
                let next_bytes = batch_bytes.checked_add(c.len());
                if !selected.is_empty()
                    && (next_bytes.is_none()
                        || next_bytes
                            .and_then(|sum| offset.checked_add(sum as u64))
                            .is_none())
                {
                    break;
                }
                // 若后续出现 4KB 对齐块且此时偏移刚好恢复对齐，切分批次以便后续走 Direct I/O
                if !selected.is_empty()
                    && direct_io_available
                    && offset
                        .checked_add(batch_bytes as u64)
                        .is_some_and(|cur_off| cur_off.is_multiple_of(ALIGN))
                    && is_chunk_direct_io_eligible(c)
                {
                    break;
                }
                selected.push(c);
                batch_bytes = next_bytes.unwrap_or(c.len());
                idx += 1;
            }
            batches.push(PlannedWriteBatch {
                offset,
                total_len: batch_bytes,
                prefer_direct_io: false,
                chunks: selected,
            });
        }

        offset = offset.saturating_add(batch_bytes as u64);
    }

    batches
}

fn has_direct_io_recovery_boundary(start_offset: u64, chunks: &[QueuedChunk]) -> bool {
    let mut cur_offset = start_offset;
    for (idx, &c) in chunks.iter().enumerate() {
        if idx > 0 && cur_offset.is_multiple_of(ALIGN) && is_chunk_direct_io_eligible(c) {
            return true;
        }
        let Some(next) = cur_offset.checked_add(c.len() as u64) else {
            return true;
        };
        cur_offset = next;
    }
    false
}

/// 规划好的单次落盘子批次。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedWriteBatch {
    pub offset: u64,
    pub total_len: usize,
    pub prefer_direct_io: bool,
    pub chunks: Vec<QueuedChunk>,
}

// ───────────────────────── 扁平句柄与状态枚举 ─────────────────────────

/// 集中式写入句柄的生命周期状态标签。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandleState {
    /// 空闲活跃态（未入队、无在途写盘、无错误）
    Idle,
    /// 已入队等待后台调度器领取
    Queued,
    /// 后台正在异步落盘中（`requeued` 表示在途期间已再次请求排队）
    Writing { requeued: bool },
    /// 已请求优雅刷盘关闭，等待在途批次与残余缓冲写完（`requeued` 防止重复入队 `flush_queue`）
    Closing { requeued: bool },
    /// 取消托孤态（待在途批次结束后自动清理并通知 `NotifyHandleClosed`）
    Aborted,
    /// 后台写盘失败，等待调用方提取首个 I/O 错误
    Failed(PureIoError),
    /// 终态毒化（错误已通过 `push_chunk` 或 `FailBackpressured` 上报过一次，
    /// 仍保留原始错误以便后续 `flush_and_close` 返回 `Err` 而非静默返回 `Ok(())`）
    Poisoned(PureIoError),
}

/// 扁平化集中写入句柄条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteHandle {
    pub handle_id: WriteHandleId,
    generation: u64,
    pub file_id: FileId,
    pub position: u64,
    /// 已成功落盘并确认的最高文件偏移水位
    pub flushed_offset: u64,
    pub buffered_len: usize,
    pub chunks: Vec<QueuedChunk>,
    pub direct_io_enabled: bool,
    /// 当前因全局软上限背压挂起等待确认的块（每句柄同一时刻最多一个）
    pending_ack: Option<ChunkId>,
    pub state: HandleState,
}

impl WriteHandle {
    /// 当前句柄是否因全局软上限背压挂起。
    #[inline]
    pub const fn is_backpressured(&self) -> bool {
        self.pending_ack.is_some()
    }

    fn take_batch(&mut self, mut replacement: Vec<QueuedChunk>) -> (u64, usize, Vec<QueuedChunk>) {
        let offset = self.position;
        replacement.clear();
        let drained = std::mem::replace(&mut self.chunks, replacement);
        let len = self.buffered_len;
        self.buffered_len = 0;
        self.position = self.position.saturating_add(len as u64);
        (offset, len, drained)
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
    RecycleChunks(Vec<QueuedChunk>),
    /// 全局软上限解除，唤醒全部被背压挂起的写入句柄及其对应块（以 `Ok(())` 确认）
    WakeBackpressured(Vec<(WriteHandleId, ChunkId)>),
    /// 写入句柄失败或被同 ID 覆盖时，立即以错误结束其背压挂起的确认块（不再误回 `Ok(())`）
    FailBackpressured {
        handle_id: WriteHandleId,
        chunk_id: ChunkId,
        error: PureIoError,
    },
    /// 通知写入句柄已成功将 `[start_offset, offset)` 落盘
    FlushedUpTo {
        handle_id: WriteHandleId,
        offset: u64,
    },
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

struct InFlightWrite {
    batch_id: BatchId,
    handle_id: WriteHandleId,
    handle_gen: u64,
    file_id: FileId,
    offset: u64,
    total_len: usize,
    prefer_direct_io: bool,
    remaining_batches: VecDeque<PlannedWriteBatch>,
}

/// 纯 Sans-I/O 集中式写入调度器。
pub struct WriterScheduler {
    suggest_flush_size: usize,
    max_buffered_size: usize,
    total_buffered: usize,
    backpressured_count: usize,
    handles: Vec<WriteHandle>,
    /// 待刷盘队列：携带 `(handle_id, generation)` 以过滤同 ID 重开后的过期残留条目
    flush_queue: VecDeque<(WriteHandleId, u64)>,
    in_flight: Option<InFlightWrite>,
    next_generation: u64,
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
            handles: Vec::new(),
            flush_queue: VecDeque::new(),
            in_flight: None,
            next_generation: 0,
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
        self.handles.len()
    }

    /// 当前是否存在在途写盘批次。
    #[inline]
    pub const fn has_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// 归还已消费完毕的 `Vec<QueuedChunk>` 容量以供后续刷盘复用。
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
    fn find_idx(&self, handle_id: WriteHandleId) -> Option<usize> {
        self.handles.iter().position(|h| h.handle_id == handle_id)
    }

    #[inline]
    fn update_backpressure_count(&mut self, was_bp: bool, now_bp: bool) {
        if !was_bp && now_bp {
            self.backpressured_count += 1;
        } else if was_bp && !now_bp {
            self.backpressured_count = self.backpressured_count.saturating_sub(1);
        }
    }

    #[inline]
    fn alloc_generation(&mut self) -> u64 {
        let gen_id = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        gen_id
    }

    #[cfg(debug_assertions)]
    fn assert_invariants(&self) {
        let mut expected_buffered = 0usize;
        let mut expected_bp = 0usize;
        for h in &self.handles {
            let chunk_sum: usize = h.chunks.iter().map(|c| c.len()).sum();
            debug_assert_eq!(
                h.buffered_len, chunk_sum,
                "句柄 {:?} buffered_len 与 chunks 长度之和漂移",
                h.handle_id
            );
            expected_buffered = expected_buffered.saturating_add(h.buffered_len);
            if h.is_backpressured() {
                expected_bp += 1;
            }
        }
        if let Some(ref f) = self.in_flight {
            expected_buffered = expected_buffered.saturating_add(f.total_len);
            for b in &f.remaining_batches {
                expected_buffered = expected_buffered.saturating_add(b.total_len);
            }
        }
        debug_assert_eq!(
            self.total_buffered, expected_buffered,
            "WriterScheduler::total_buffered 漂移"
        );
        debug_assert_eq!(
            self.backpressured_count, expected_bp,
            "WriterScheduler::backpressured_count 漂移"
        );
    }

    #[cfg(not(debug_assertions))]
    #[inline]
    fn assert_invariants(&self) {}

    fn remove_at(&mut self, idx: usize) -> WriteHandle {
        let removed = self.handles.swap_remove(idx);
        if removed.is_backpressured() {
            self.backpressured_count = self.backpressured_count.saturating_sub(1);
        }
        removed
    }

    /// 注册新的写入句柄（初始进入 `Idle` 态）。
    ///
    /// 若同 `handle_id` 已存在未终结的旧句柄：
    /// 1. 若旧句柄存在背压挂起块，立即发射 [`WriterEffect::FailBackpressured`] 避免调用方永久挂起；
    /// 2. 回收旧句柄未刷出缓冲块并发射 [`WriterEffect::NotifyHandleClosed`]（携带覆盖错误）；
    /// 3. 新句柄分配单调 `generation`，使 `flush_queue` 与在途批次中的旧代数残留条目被自动过滤。
    pub fn open_handle(
        &mut self,
        handle_id: WriteHandleId,
        file_id: FileId,
        start_offset: u64,
        direct_io_enabled: bool,
        out: &mut Vec<WriterEffect>,
    ) {
        if let Some(old_idx) = self.find_idx(handle_id) {
            let old = self.remove_at(old_idx);
            let overwritten_err = PureIoError::new(
                io::ErrorKind::BrokenPipe,
                "写入句柄被同 ID 新句柄覆盖",
            );
            if let Some(chunk_id) = old.pending_ack {
                out.push(WriterEffect::FailBackpressured {
                    handle_id,
                    chunk_id,
                    error: overwritten_err.clone(),
                });
            }
            self.reclaim_discarded(old.chunks, out);
            out.push(WriterEffect::NotifyHandleClosed {
                handle_id,
                result: Err(overwritten_err),
            });
            self.maybe_wake_backpressured(out);
        }
        let generation = self.alloc_generation();
        let chunks = self.pop_chunk_vec();
        self.handles.push(WriteHandle {
            handle_id,
            generation,
            file_id,
            position: start_offset,
            flushed_offset: start_offset,
            buffered_len: 0,
            chunks,
            direct_io_enabled,
            pending_ack: None,
            state: HandleState::Idle,
        });
        self.assert_invariants();
    }

    /// 推入一块零拷贝缓冲，返回背压/拒绝反馈并将产生的写盘或回收副作用写入 `out`。
    pub fn push_chunk(
        &mut self,
        handle_id: WriteHandleId,
        chunk: QueuedChunk,
        out: &mut Vec<WriterEffect>,
    ) -> PushOutcome {
        let Some(idx) = self.find_idx(handle_id) else {
            out.push(WriterEffect::RecycleChunks(vec![chunk]));
            return PushOutcome::Rejected(PureIoError::new(
                io::ErrorKind::BrokenPipe,
                "写入句柄已关闭或不存在",
            ));
        };

        let outcome = match &self.handles[idx].state {
            HandleState::Failed(_) => {
                let err = match &self.handles[idx].state {
                    HandleState::Failed(e) => e.clone(),
                    _ => PureIoError::new(io::ErrorKind::BrokenPipe, "写入句柄已失败"),
                };
                self.handles[idx].state = HandleState::Poisoned(err.clone());
                out.push(WriterEffect::RecycleChunks(vec![chunk]));
                self.assert_invariants();
                return PushOutcome::Rejected(err);
            }
            HandleState::Poisoned(prev_err) => {
                let err = PureIoError::new(
                    io::ErrorKind::BrokenPipe,
                    format!("写入句柄已因先前错误毒化: {prev_err}"),
                );
                out.push(WriterEffect::RecycleChunks(vec![chunk]));
                return PushOutcome::Rejected(err);
            }
            HandleState::Closing { .. } => {
                out.push(WriterEffect::RecycleChunks(vec![chunk]));
                return PushOutcome::Rejected(PureIoError::new(
                    io::ErrorKind::BrokenPipe,
                    "写入句柄正在关闭",
                ));
            }
            HandleState::Aborted => {
                out.push(WriterEffect::RecycleChunks(vec![chunk]));
                return PushOutcome::Rejected(PureIoError::new(
                    io::ErrorKind::BrokenPipe,
                    "写入句柄已中止",
                ));
            }
            HandleState::Idle | HandleState::Queued | HandleState::Writing { .. }
                if chunk.is_empty() =>
            {
                out.push(WriterEffect::RecycleChunks(vec![chunk]));
                return PushOutcome::Accepted;
            }
            HandleState::Idle | HandleState::Queued | HandleState::Writing { .. } => {
                self.push_chunk_active(idx, chunk)
            }
        };

        self.pump_next_batch(out);
        self.assert_invariants();
        outcome
    }

    fn push_chunk_active(&mut self, idx: usize, chunk: QueuedChunk) -> PushOutcome {
        let chunk_len = chunk.len();
        let chunk_id = chunk.id;
        let h = &mut self.handles[idx];
        let handle_id = h.handle_id;
        let generation = h.generation;
        let prev_bp = h.is_backpressured();

        h.chunks.push(chunk);
        h.buffered_len = h.buffered_len.saturating_add(chunk_len);
        self.total_buffered = self.total_buffered.saturating_add(chunk_len);

        let backpressured = self.total_buffered >= self.max_buffered_size;
        let should_flush = h.buffered_len >= self.suggest_flush_size
            || h.chunks.len() >= MAX_IOV_BUFFERS_PER_BATCH
            || backpressured;
        h.pending_ack = backpressured.then_some(chunk_id);

        match &mut h.state {
            HandleState::Idle if should_flush => {
                h.state = HandleState::Queued;
                self.flush_queue.push_back((handle_id, generation));
            }
            HandleState::Writing { requeued } if should_flush && !*requeued => {
                *requeued = true;
                self.flush_queue.push_back((handle_id, generation));
            }
            _ => {}
        }

        self.update_backpressure_count(prev_bp, backpressured);
        if backpressured {
            PushOutcome::Backpressured
        } else {
            PushOutcome::Accepted
        }
    }

    /// 优雅刷盘并关闭指定句柄（有未写缓冲或存在在途写入时异步完成并最终发射 `NotifyHandleClosed`）。
    ///
    /// 若句柄处于 `Failed(err)` 或 `Poisoned(err)`，均在关闭结果中保留原始错误 `Err(err)`，
    /// 避免调用方在忽略或未保存前置错误时误判为优雅落盘成功。
    pub fn flush_and_close(&mut self, handle_id: WriteHandleId, out: &mut Vec<WriterEffect>) {
        let Some(idx) = self.find_idx(handle_id) else {
            out.push(WriterEffect::NotifyHandleClosed {
                handle_id,
                result: Ok(()),
            });
            return;
        };

        match self.handles[idx].state {
            HandleState::Failed(_) | HandleState::Poisoned(_) => {
                let removed = self.remove_at(idx);
                self.reclaim_discarded(removed.chunks, out);
                let err = match removed.state {
                    HandleState::Failed(e) | HandleState::Poisoned(e) => e,
                    _ => PureIoError::new(io::ErrorKind::BrokenPipe, "写入句柄已失败"),
                };
                self.maybe_wake_backpressured(out);
                out.push(WriterEffect::NotifyHandleClosed {
                    handle_id,
                    result: Err(err),
                });
            }
            HandleState::Idle if self.handles[idx].chunks.is_empty() => {
                let removed = self.remove_at(idx);
                self.return_chunk_vec(removed.chunks);
                out.push(WriterEffect::NotifyHandleClosed {
                    handle_id,
                    result: Ok(()),
                });
            }
            HandleState::Idle => {
                let generation = self.handles[idx].generation;
                self.handles[idx].state = HandleState::Closing { requeued: true };
                self.flush_queue.push_back((handle_id, generation));
                self.pump_next_batch(out);
            }
            HandleState::Queued => {
                self.handles[idx].state = HandleState::Closing { requeued: true };
                self.pump_next_batch(out);
            }
            HandleState::Writing { requeued } => {
                self.handles[idx].state = HandleState::Closing { requeued };
                self.pump_next_batch(out);
            }
            HandleState::Closing { .. } | HandleState::Aborted => {}
        }
        self.assert_invariants();
    }

    /// 立即中止句柄（无在途写入时立刻删除、回收缓冲并通知 `NotifyHandleClosed`；
    /// 存在该句柄的在途写盘批次时切入 `Aborted` 托孤态，待在途批次完成后再回收并发射 `NotifyHandleClosed`）。
    pub fn abort_handle(&mut self, handle_id: WriteHandleId, out: &mut Vec<WriterEffect>) {
        let Some(idx) = self.find_idx(handle_id) else {
            out.push(WriterEffect::NotifyHandleClosed {
                handle_id,
                result: Ok(()),
            });
            return;
        };

        let is_in_flight = self.in_flight.as_ref().is_some_and(|f| {
            f.handle_id == handle_id && f.handle_gen == self.handles[idx].generation
        });

        if is_in_flight {
            let h = &mut self.handles[idx];
            if matches!(h.state, HandleState::Aborted) {
                return;
            }
            let was_bp = h.pending_ack.take().is_some();
            h.buffered_len = 0;
            h.state = HandleState::Aborted;
            let discarded = std::mem::take(&mut h.chunks);
            self.update_backpressure_count(was_bp, false);
            self.reclaim_discarded(discarded, out);
            self.maybe_wake_backpressured(out);
            self.assert_invariants();
            return;
        }

        let discarded = self.remove_at(idx).chunks;
        self.reclaim_discarded(discarded, out);
        self.maybe_wake_backpressured(out);
        out.push(WriterEffect::NotifyHandleClosed {
            handle_id,
            result: Ok(()),
        });
        self.pump_next_batch(out);
        self.assert_invariants();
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
            self.recycle_or_pool(chunks, out);
            return;
        };
        if inflight.batch_id != batch_id {
            self.in_flight = Some(inflight);
            self.recycle_or_pool(chunks, out);
            return;
        }

        let live_idx = self
            .handles
            .iter()
            .position(|h| h.handle_id == inflight.handle_id && h.generation == inflight.handle_gen);
        let is_aborted = match live_idx {
            Some(i) => matches!(self.handles[i].state, HandleState::Aborted),
            None => true,
        };

        // Direct I/O 降级重放：仅当句柄未中止且错误属于文件系统/驱动不支持时，
        // 关闭该句柄 Direct I/O 路由并零克隆重放当前批次，绝不丢数据
        if !is_aborted
            && let Err(ref err) = result
            && inflight.prefer_direct_io
            && is_direct_io_fallback_error(err)
        {
            if let Some(i) = live_idx {
                self.handles[i].direct_io_enabled = false;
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

        // 先扣减总积压并归还当前批次缓冲块
        self.total_buffered = self.total_buffered.saturating_sub(inflight.total_len);
        self.recycle_or_pool(chunks, out);

        // 若句柄已中止或已被同 ID 新句柄覆盖：丢弃剩余子批次并清理旧槽位
        if is_aborted {
            self.reclaim_planned_batches(inflight.remaining_batches, out);
            if let Some(i) = live_idx {
                let removed = self.remove_at(i);
                self.reclaim_discarded(removed.chunks, out);
                out.push(WriterEffect::NotifyHandleClosed {
                    handle_id: inflight.handle_id,
                    result: Ok(()),
                });
            }
            self.maybe_wake_backpressured(out);
            self.pump_next_batch(out);
            self.assert_invariants();
            return;
        }

        let handle_id = inflight.handle_id;
        let handle_gen = inflight.handle_gen;

        match result {
            Ok(()) => {
                // 更新已落盘水位并通知上层（用于取消/失败时收窄脏区间）
                let new_flushed = inflight.offset.saturating_add(inflight.total_len as u64);
                if let Some(i) = live_idx {
                    self.handles[i].flushed_offset = self.handles[i].flushed_offset.max(new_flushed);
                    out.push(WriterEffect::FlushedUpTo {
                        handle_id,
                        offset: self.handles[i].flushed_offset,
                    });
                }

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
                        handle_id,
                        handle_gen,
                        file_id: inflight.file_id,
                        offset: next_batch.offset,
                        total_len: next_batch.total_len,
                        prefer_direct_io: next_batch.prefer_direct_io,
                        remaining_batches: inflight.remaining_batches,
                    });
                    self.maybe_wake_backpressured(out);
                    out.push(submit);
                    self.assert_invariants();
                    return;
                }

                // 本轮所有子批次均落盘成功，结算句柄状态
                if let Some(i) = live_idx {
                    match self.handles[i].state {
                        HandleState::Writing { requeued } => {
                            self.handles[i].state = if requeued {
                                HandleState::Queued
                            } else {
                                HandleState::Idle
                            };
                        }
                        HandleState::Closing { .. } if self.handles[i].chunks.is_empty() => {
                            let removed = self.remove_at(i);
                            self.return_chunk_vec(removed.chunks);
                            out.push(WriterEffect::NotifyHandleClosed {
                                handle_id,
                                result: Ok(()),
                            });
                        }
                        HandleState::Closing { requeued } => {
                            if !requeued {
                                self.handles[i].state = HandleState::Closing { requeued: true };
                                self.flush_queue.push_back((handle_id, handle_gen));
                            }
                        }
                        HandleState::Aborted => {
                            let removed = self.remove_at(i);
                            self.reclaim_discarded(removed.chunks, out);
                            out.push(WriterEffect::NotifyHandleClosed {
                                handle_id,
                                result: Ok(()),
                            });
                        }
                        _ => {}
                    }
                }
            }
            Err(io_err) => {
                // 失败：归还本轮尚未提交的剩余子批次
                self.reclaim_planned_batches(inflight.remaining_batches, out);

                if let Some(i) = live_idx {
                    match self.handles[i].state {
                        HandleState::Writing { .. } => {
                            let discarded = std::mem::take(&mut self.handles[i].chunks);
                            let pending_ack = self.handles[i].pending_ack.take();
                            self.handles[i].buffered_len = 0;
                            self.update_backpressure_count(pending_ack.is_some(), false);
                            self.reclaim_discarded(discarded, out);
                            if let Some(chunk_id) = pending_ack {
                                self.handles[i].state = HandleState::Poisoned(io_err.clone());
                                out.push(WriterEffect::FailBackpressured {
                                    handle_id,
                                    chunk_id,
                                    error: io_err,
                                });
                            } else {
                                self.handles[i].state = HandleState::Failed(io_err);
                            }
                        }
                        HandleState::Closing { .. } => {
                            let removed = self.remove_at(i);
                            self.reclaim_discarded(removed.chunks, out);
                            out.push(WriterEffect::NotifyHandleClosed {
                                handle_id,
                                result: Err(io_err),
                            });
                        }
                        HandleState::Aborted => {
                            let removed = self.remove_at(i);
                            self.reclaim_discarded(removed.chunks, out);
                            out.push(WriterEffect::NotifyHandleClosed {
                                handle_id,
                                result: Ok(()),
                            });
                        }
                        _ => {}
                    }
                }
            }
        }

        self.maybe_wake_backpressured(out);
        self.pump_next_batch(out);
        self.assert_invariants();
    }

    fn alloc_batch_id(&mut self) -> BatchId {
        self.next_batch_id += 1;
        BatchId(self.next_batch_id)
    }

    fn recycle_or_pool(&mut self, chunks: Vec<QueuedChunk>, out: &mut Vec<WriterEffect>) {
        if !chunks.is_empty() {
            out.push(WriterEffect::RecycleChunks(chunks));
        } else {
            self.return_chunk_vec(chunks);
        }
    }

    fn reclaim_discarded(&mut self, discarded: Vec<QueuedChunk>, out: &mut Vec<WriterEffect>) {
        if discarded.is_empty() {
            self.return_chunk_vec(discarded);
            return;
        }
        let bytes: usize = discarded.iter().map(|c| c.len()).sum();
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
            self.recycle_or_pool(batch.chunks, out);
        }
    }

    fn maybe_wake_backpressured(&mut self, out: &mut Vec<WriterEffect>) {
        if self.backpressured_count == 0 || self.total_buffered >= self.max_buffered_size {
            return;
        }
        let mut woken = Vec::with_capacity(self.backpressured_count);
        for h in &mut self.handles {
            if let Some(chunk_id) = h.pending_ack.take() {
                woken.push((h.handle_id, chunk_id));
            }
        }
        self.backpressured_count = 0;
        if !woken.is_empty() {
            woken.sort_unstable_by_key(|&(hid, _)| hid);
            out.push(WriterEffect::WakeBackpressured(woken));
        }
    }

    /// 尝试从待刷盘队列（或反死锁最大 Idle 句柄）领取下一批提交落盘。
    fn pump_next_batch(&mut self, out: &mut Vec<WriterEffect>) {
        if self.in_flight.is_some() {
            return;
        }

        while let Some((hid, queued_gen)) = self.flush_queue.pop_front() {
            let Some(idx) = self.find_idx(hid) else {
                continue;
            };
            if self.handles[idx].generation != queued_gen {
                continue;
            }
            match self.handles[idx].state {
                HandleState::Queued if self.handles[idx].chunks.is_empty() => {
                    self.handles[idx].state = HandleState::Idle;
                }
                HandleState::Queued => {
                    let replacement = self.pop_chunk_vec();
                    let h = &mut self.handles[idx];
                    let handle_gen = h.generation;
                    let file_id = h.file_id;
                    let direct_io = h.direct_io_enabled;
                    let (offset, total_len, chunks) = h.take_batch(replacement);
                    h.state = HandleState::Writing { requeued: false };
                    self.start_batches_owned(
                        hid, handle_gen, file_id, offset, total_len, direct_io, chunks, out,
                    );
                    return;
                }
                HandleState::Closing { .. } if self.handles[idx].chunks.is_empty() => {
                    let removed = self.remove_at(idx);
                    self.return_chunk_vec(removed.chunks);
                    out.push(WriterEffect::NotifyHandleClosed {
                        handle_id: hid,
                        result: Ok(()),
                    });
                }
                HandleState::Closing { .. } => {
                    let replacement = self.pop_chunk_vec();
                    let h = &mut self.handles[idx];
                    let handle_gen = h.generation;
                    let file_id = h.file_id;
                    let direct_io = h.direct_io_enabled;
                    let (offset, total_len, chunks) = h.take_batch(replacement);
                    h.state = HandleState::Closing { requeued: false };
                    self.start_batches_owned(
                        hid, handle_gen, file_id, offset, total_len, direct_io, chunks, out,
                    );
                    return;
                }
                _ => {}
            }
        }

        // 反死锁兜底：队列已空但全局总积压仍触达软上限时，强制刷出积压最大的 Idle 句柄
        if self.total_buffered >= self.max_buffered_size {
            let largest_idle = self
                .handles
                .iter()
                .enumerate()
                .filter(|(_, h)| matches!(h.state, HandleState::Idle) && !h.chunks.is_empty())
                .max_by_key(|(_, h)| h.buffered_len)
                .map(|(idx, _)| idx);

            if let Some(idx) = largest_idle {
                let replacement = self.pop_chunk_vec();
                let h = &mut self.handles[idx];
                let hid = h.handle_id;
                let handle_gen = h.generation;
                let file_id = h.file_id;
                let direct_io = h.direct_io_enabled;
                let (offset, total_len, chunks) = h.take_batch(replacement);
                h.state = HandleState::Writing { requeued: false };
                self.start_batches_owned(
                    hid, handle_gen, file_id, offset, total_len, direct_io, chunks, out,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_batches_owned(
        &mut self,
        handle_id: WriteHandleId,
        handle_gen: u64,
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
        if chunks.len() <= MAX_IOV_BUFFERS_PER_BATCH
            && offset.checked_add(total_len as u64).is_some()
        {
            let direct_eligible = is_batch_direct_io_eligible(direct_io_enabled, offset, &chunks);
            let direct_ok =
                direct_eligible && (total_len <= MAX_DIRECT_GATHER_BYTES || chunks.len() == 1);
            let single_buffered = !direct_eligible
                && (!direct_io_enabled || !has_direct_io_recovery_boundary(offset, &chunks));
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
                    handle_id,
                    handle_gen,
                    file_id,
                    offset,
                    total_len,
                    prefer_direct_io: direct_ok,
                    remaining_batches: VecDeque::new(),
                });
                return;
            }
        }

        // 慢路径：按 512-IOV / 4 MiB / 4KB 对齐边界切分为多个子批次，随后归还原向量容量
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
            handle_id,
            handle_gen,
            file_id,
            offset: first.offset,
            total_len: first.total_len,
            prefer_direct_io: first.prefer_direct_io,
            remaining_batches: planned,
        });
    }
}

// ───────────────────────── DownloadEngine <-> WriterScheduler 纯协议桥接层 ─────────────────────────

/// 经 [`WriterBridge`] 适配后输出给运行时磁盘 I/O 与内存池层的副作用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterIoEffect {
    /// 提交一个连续的定位向量化写盘批次（完成后将 `chunks` 原样交回 [`WriterBridge::on_batch_completed`]）
    SubmitBatch {
        batch_id: BatchId,
        handle_id: WriteHandleId,
        file_id: FileId,
        offset: u64,
        prefer_direct_io: bool,
        chunks: Vec<QueuedChunk>,
    },
    /// 批量归还已完成或已丢弃的零拷贝缓冲块到 `MemPool`（调用方可随后调用 [`WriterBridge::return_chunk_vec`] 归还空向量容量）
    RecycleChunks(Vec<QueuedChunk>),
    /// 归还引擎直接丢弃的单个零拷贝缓冲块到 `MemPool`
    RecycleChunkId(ChunkId),
}

/// 纯 Sans-I/O 协议桥接器：将单任务 [`crate::pure::engine::DownloadEngine`] 的
/// [`WriteEffect`] / [`WriteEvent`] 协议与全局跨任务 [`WriterScheduler`] 无缝对接。
///
/// 职责契约：
/// - `WriteEffect::PushChunk` -> `WriterScheduler::push_chunk`：
///   - `PushOutcome::Accepted` => 立即回传 `WriteEvent::ChunkAccepted(Ok(()))`；
///   - `PushOutcome::Backpressured` => 暂存 `(handle_id, chunk_id)`，待收到 `WriterEffect::WakeBackpressured` 时回传 `ChunkAccepted(Ok(()))`；
///   - `PushOutcome::Rejected(err)` => 立即回传 `WriteEvent::ChunkAccepted(Err(err))`。
/// - `WriteEffect::FlushAndClose` / `WriteEffect::AbortAndClose` => 统一以 `WriterEffect::NotifyHandleClosed` 驱动回传 `WriteEvent::HandleClosed`
///   （若存在在途写盘批次，严格等待 `on_batch_completed` 结束后才回传 `HandleClosed`）。
/// - 多任务共享同一 [`WriterBridge`] 时，由外层运行时保证各任务传入全局唯一的 [`WriteHandleId`] 与 [`FileId`] 命名空间。
pub struct WriterBridge {
    scheduler: WriterScheduler,
    scratch_effects: Vec<WriterEffect>,
}

impl WriterBridge {
    /// 创建桥接器及其内部全局 [`WriterScheduler`]。
    pub fn new(suggest_flush_size: usize, max_buffered_size: usize) -> Self {
        Self {
            scheduler: WriterScheduler::new(suggest_flush_size, max_buffered_size),
            scratch_effects: Vec::new(),
        }
    }

    /// 只读访问底层 [`WriterScheduler`]（用于监控总积压、在途状态与背压计数）。
    #[inline]
    pub const fn scheduler(&self) -> &WriterScheduler {
        &self.scheduler
    }

    /// 归还已消费完毕的 `Vec<QueuedChunk>` 容量给内部向量池复用。
    #[inline]
    pub fn return_chunk_vec(&mut self, buf: Vec<QueuedChunk>) {
        self.scheduler.return_chunk_vec(buf);
    }

    /// 消费一条来自 [`crate::pure::engine::DownloadEngine`] 的 [`WriteEffect`]，
    /// 分别产出待执行的磁盘/池副作用 `io_out` 与待喂回引擎的 [`WriteEvent`] 列表 `events_out`。
    ///
    /// `addr_aligned_4k` 仅在 [`WriteEffect::PushChunk`] 时生效，表示运行时实际持有的数据块内存地址是否满足 4KB 对齐。
    pub fn handle_write_effect(
        &mut self,
        effect: WriteEffect,
        addr_aligned_4k: bool,
        io_out: &mut Vec<WriterIoEffect>,
        events_out: &mut Vec<WriteEvent>,
    ) {
        self.scratch_effects.clear();
        match effect {
            WriteEffect::OpenHandle {
                handle_id,
                file_id,
                start_offset,
                direct_io_enabled,
            } => {
                self.scheduler.open_handle(
                    handle_id,
                    file_id,
                    start_offset,
                    direct_io_enabled,
                    &mut self.scratch_effects,
                );
            }
            WriteEffect::PushChunk {
                handle_id,
                chunk_id,
                accept_len,
            } => {
                let outcome = self.scheduler.push_chunk(
                    handle_id,
                    QueuedChunk::new(chunk_id, accept_len, addr_aligned_4k),
                    &mut self.scratch_effects,
                );
                match outcome {
                    PushOutcome::Accepted => {
                        events_out.push(WriteEvent::ChunkAccepted {
                            handle_id,
                            chunk_id,
                            result: Ok(()),
                        });
                    }
                    PushOutcome::Backpressured => {}
                    PushOutcome::Rejected(err) => {
                        events_out.push(WriteEvent::ChunkAccepted {
                            handle_id,
                            chunk_id,
                            result: Err(err),
                        });
                    }
                }
            }
            WriteEffect::RecycleChunk { chunk_id } => {
                io_out.push(WriterIoEffect::RecycleChunkId(chunk_id));
                return;
            }
            WriteEffect::FlushAndClose { handle_id } => {
                self.scheduler
                    .flush_and_close(handle_id, &mut self.scratch_effects);
            }
            WriteEffect::AbortAndClose { handle_id } => {
                self.scheduler
                    .abort_handle(handle_id, &mut self.scratch_effects);
            }
        }
        self.translate_scratch_effects(io_out, events_out);
    }

    /// 运行时完成一次 [`WriterIoEffect::SubmitBatch`] 后回调本方法，
    /// 推进调度器并将产生的后续磁盘/池副作用与引擎写入事件分别写入 `io_out` 与 `events_out`。
    pub fn on_batch_completed(
        &mut self,
        batch_id: BatchId,
        chunks: Vec<QueuedChunk>,
        result: Result<(), PureIoError>,
        io_out: &mut Vec<WriterIoEffect>,
        events_out: &mut Vec<WriteEvent>,
    ) {
        self.scratch_effects.clear();
        self.scheduler
            .on_batch_completed(batch_id, chunks, result, &mut self.scratch_effects);
        self.translate_scratch_effects(io_out, events_out);
    }

    fn translate_scratch_effects(
        &mut self,
        io_out: &mut Vec<WriterIoEffect>,
        events_out: &mut Vec<WriteEvent>,
    ) {
        for eff in self.scratch_effects.drain(..) {
            match eff {
                WriterEffect::SubmitBatch {
                    batch_id,
                    handle_id,
                    file_id,
                    offset,
                    prefer_direct_io,
                    chunks,
                } => {
                    io_out.push(WriterIoEffect::SubmitBatch {
                        batch_id,
                        handle_id,
                        file_id,
                        offset,
                        prefer_direct_io,
                        chunks,
                    });
                }
                WriterEffect::RecycleChunks(chunks) => {
                    io_out.push(WriterIoEffect::RecycleChunks(chunks));
                }
                WriterEffect::WakeBackpressured(woken) => {
                    for (handle_id, chunk_id) in woken {
                        events_out.push(WriteEvent::ChunkAccepted {
                            handle_id,
                            chunk_id,
                            result: Ok(()),
                        });
                    }
                }
                WriterEffect::FailBackpressured {
                    handle_id,
                    chunk_id,
                    error,
                } => {
                    events_out.push(WriteEvent::ChunkAccepted {
                        handle_id,
                        chunk_id,
                        result: Err(error),
                    });
                }
                WriterEffect::FlushedUpTo { handle_id, offset } => {
                    events_out.push(WriteEvent::FlushedUpTo { handle_id, offset });
                }
                WriterEffect::NotifyHandleClosed { handle_id, result } => {
                    events_out.push(WriteEvent::HandleClosed { handle_id, result });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_io_fallback_ignores_unix_eperm_and_respects_windows_codes() {
        let eperm = PureIoError::with_raw_os_error(io::ErrorKind::PermissionDenied, "EPERM", 1);
        let code50 = PureIoError::with_raw_os_error(io::ErrorKind::Other, "code 50", 50);
        let invalid_input = PureIoError::new(io::ErrorKind::InvalidInput, "EINVAL");
        let unsupported = PureIoError::new(io::ErrorKind::Unsupported, "ENOTSUP");

        // 非 Windows 下不得把 errno=1 (EPERM) / 50 误判为 Direct I/O 不支持
        assert!(!is_direct_io_fallback_error_for_os(&eperm, false));
        assert!(!is_direct_io_fallback_error_for_os(&code50, false));
        assert!(is_direct_io_fallback_error_for_os(&invalid_input, false));
        assert!(is_direct_io_fallback_error_for_os(&unsupported, false));

        // Windows 下保留 Win32 1/50/87 降级识别
        assert!(is_direct_io_fallback_error_for_os(&eperm, true));
        assert!(is_direct_io_fallback_error_for_os(&code50, true));
    }

    #[test]
    fn writer_scheduler_soft_limit_backpressure_and_direct_io_fallback() {
        let mut sched = WriterScheduler::new(16 * 1024, 16 * 1024);
        let h1 = WriteHandleId(1);
        let h2 = WriteHandleId(2);
        let mut out = Vec::new();
        sched.open_handle(h1, FileId(1), 0, true, &mut out);
        sched.open_handle(h2, FileId(1), 65536, true, &mut out);

        // h1 推 8KB（未达 16KB 软上限）
        assert_eq!(
            sched.push_chunk(h1, QueuedChunk::new(ChunkId(1), 8192, true), &mut out),
            PushOutcome::Accepted
        );
        assert!(out.is_empty());
        assert_eq!(sched.backpressured_count(), 0);

        // h2 再推 8KB -> 全局 16KB 触发软上限背压，并提交 h2 的 Direct I/O 批次
        assert_eq!(
            sched.push_chunk(h2, QueuedChunk::new(ChunkId(2), 8192, true), &mut out),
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

        // 模拟 Direct I/O 返回 InvalidInput -> 自动降级零克隆重放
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
            WriterEffect::WakeBackpressured(items) if items == &[(h2, ChunkId(2))]
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::FlushedUpTo { handle_id, offset } if *handle_id == h2 && *offset == 65536 + 8192
        )));
        assert_eq!(sched.total_buffered(), 8192);
        assert_eq!(sched.backpressured_count(), 0);
    }

    #[test]
    fn writer_scheduler_open_handle_reclaims_old_chunks_and_wakes_backpressure() {
        let mut sched = WriterScheduler::new(16 * 1024, 16 * 1024);
        let h1 = WriteHandleId(1);
        let h2 = WriteHandleId(2);
        let mut out = Vec::new();
        sched.open_handle(h1, FileId(1), 0, false, &mut out);
        sched.open_handle(h2, FileId(1), 65536, false, &mut out);

        // h1 积压 8KB，h2 积压 8KB 触达全局软上限进入背压
        assert_eq!(
            sched.push_chunk(h1, QueuedChunk::new(ChunkId(1), 8192, false), &mut out),
            PushOutcome::Accepted
        );
        assert_eq!(
            sched.push_chunk(h2, QueuedChunk::new(ChunkId(2), 8192, false), &mut out),
            PushOutcome::Backpressured
        );
        out.clear();

        // 以同一 handle_id 重开 h1 -> 必须回收 ChunkId(1)、发射 NotifyHandleClosed(Err)、扣减 total_buffered 并唤醒 h2
        sched.open_handle(h1, FileId(1), 4096, false, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::RecycleChunks(cs) if cs.len() == 1 && cs[0].id == ChunkId(1)
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::NotifyHandleClosed { handle_id, result: Err(_) } if *handle_id == h1
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::WakeBackpressured(items) if items == &[(h2, ChunkId(2))]
        )));
        assert_eq!(sched.total_buffered(), 8192);
        assert_eq!(sched.backpressured_count(), 0);
    }

    #[test]
    fn writer_scheduler_p0_9_reopen_with_backpressured_old_handle_and_stale_flush_queue() {
        let mut bridge = WriterBridge::new(8192, 16384);
        let mut io_out = Vec::new();
        let mut ev_out = Vec::new();
        let h1 = WriteHandleId(1);
        let h2 = WriteHandleId(2);

        bridge.handle_write_effect(
            WriteEffect::OpenHandle {
                handle_id: h1,
                file_id: FileId(1),
                start_offset: 0,
                direct_io_enabled: false,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );
        bridge.handle_write_effect(
            WriteEffect::OpenHandle {
                handle_id: h2,
                file_id: FileId(1),
                start_offset: 65536,
                direct_io_enabled: false,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );

        // h2 先占住唯一在途写盘槽位
        bridge.handle_write_effect(
            WriteEffect::PushChunk {
                handle_id: h2,
                chunk_id: ChunkId(1),
                accept_len: 8192,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );
        let (b_h2, c_h2) = io_out
            .drain(..)
            .find_map(|e| match e {
                WriterIoEffect::SubmitBatch {
                    batch_id, chunks, ..
                } => Some((batch_id, chunks)),
                _ => None,
            })
            .unwrap();
        ev_out.clear();

        // h1 推 8192：因 h2 占用在途，h1 进入 flush_queue 且触达背压挂起
        bridge.handle_write_effect(
            WriteEffect::PushChunk {
                handle_id: h1,
                chunk_id: ChunkId(2),
                accept_len: 8192,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );
        assert!(ev_out.is_empty(), "h1 处于背压挂起");

        // 同 ID 重开 h1：旧 h1 的背压挂起块必须收到 ChunkAccepted(Err) 且收到 HandleClosed(Err)
        bridge.handle_write_effect(
            WriteEffect::OpenHandle {
                handle_id: h1,
                file_id: FileId(1),
                start_offset: 16384,
                direct_io_enabled: false,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );
        assert!(ev_out.iter().any(|e| matches!(
            e,
            WriteEvent::ChunkAccepted {
                handle_id,
                chunk_id,
                result: Err(_)
            } if *handle_id == h1 && *chunk_id == ChunkId(2)
        )));
        assert!(ev_out.iter().any(|e| matches!(
            e,
            WriteEvent::HandleClosed {
                handle_id,
                result: Err(_)
            } if *handle_id == h1
        )));

        // 新 h1 推一个小于 suggest_flush_size 的小块（4096），随后完成 h2 批次：
        // flush_queue 中的旧代数 (h1, gen0) 必须被忽略，不能误刷出新 h1 的 Idle 小块
        io_out.clear();
        ev_out.clear();
        bridge.handle_write_effect(
            WriteEffect::PushChunk {
                handle_id: h1,
                chunk_id: ChunkId(3),
                accept_len: 4096,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );
        io_out.clear();
        ev_out.clear();
        bridge.on_batch_completed(b_h2, c_h2, Ok(()), &mut io_out, &mut ev_out);
        assert!(
            !io_out
                .iter()
                .any(|e| matches!(e, WriterIoEffect::SubmitBatch { handle_id, .. } if *handle_id == h1)),
            "旧代数 flush_queue 残留条目不得误触发新 h1 的提前刷盘"
        );
    }

    #[test]
    fn writer_scheduler_abort_in_flight_reclaims_cleanly_and_skips_direct_io_fallback() {
        let mut sched = WriterScheduler::new(4096, 65536);
        let h1 = WriteHandleId(1);
        let mut out = Vec::new();
        sched.open_handle(h1, FileId(1), 0, true, &mut out);

        sched.push_chunk(h1, QueuedChunk::new(ChunkId(1), 4096, true), &mut out);
        let (batch_id, batch_chunks) = out
            .drain(..)
            .find_map(|e| match e {
                WriterEffect::SubmitBatch {
                    batch_id, chunks, ..
                } => Some((batch_id, chunks)),
                _ => None,
            })
            .unwrap();

        sched.push_chunk(h1, QueuedChunk::new(ChunkId(2), 4096, true), &mut out);
        out.clear();
        sched.abort_handle(h1, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::RecycleChunks(cs) if cs.len() == 1 && cs[0].id == ChunkId(2)
        )));
        assert_eq!(sched.handle_count(), 1);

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

    #[test]
    fn writer_scheduler_reuses_chunk_vec_capacity_and_splits_subbatches_cleanly() {
        let mut sched = WriterScheduler::new(16 * 1024, 64 * 1024);
        let h1 = WriteHandleId(1);
        let mut out = Vec::new();
        sched.open_handle(h1, FileId(1), 0, true, &mut out);

        for i in 1..=4u64 {
            assert_eq!(
                sched.push_chunk(h1, QueuedChunk::new(ChunkId(i), 4096, true), &mut out),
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

        sched.on_batch_completed(b1, chunks1, Ok(()), &mut out);
        for eff in out.drain(..) {
            if let WriterEffect::RecycleChunks(recycled) = eff {
                assert_eq!(recycled.len(), 4);
                sched.return_chunk_vec(recycled);
            }
        }
        assert_eq!(sched.vec_pool.len(), 1);
        assert!(sched.vec_pool[0].capacity() >= cap1);

        sched.push_chunk(h1, QueuedChunk::new(ChunkId(10), 4096, false), &mut out);
        sched.push_chunk(h1, QueuedChunk::new(ChunkId(11), 4096, true), &mut out);
        sched.flush_and_close(h1, &mut out);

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

    #[test]
    fn writer_scheduler_p2_4_unaligned_chunks_with_direct_io_take_single_fast_path() {
        let mut sched = WriterScheduler::new(16 * 1024, 64 * 1024);
        let h1 = WriteHandleId(1);
        let mut out = Vec::new();
        sched.open_handle(h1, FileId(1), 0, true, &mut out);

        // 两个均未满足 4KB 对齐的块（direct_io_enabled == true）不应切分，应直接单批次快速提交
        sched.push_chunk(h1, QueuedChunk::new(ChunkId(1), 1000, false), &mut out);
        sched.push_chunk(h1, QueuedChunk::new(ChunkId(2), 2000, false), &mut out);
        sched.flush_and_close(h1, &mut out);

        let (b1, prefer_direct, chunks) = out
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
            .expect("应提交单个 buffered 批次");
        assert!(!prefer_direct);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].id, ChunkId(1));
        assert_eq!(chunks[1].id, ChunkId(2));
        sched.on_batch_completed(b1, chunks, Ok(()), &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::NotifyHandleClosed { handle_id, result: Ok(()) } if *handle_id == h1
        )));
    }

    #[test]
    fn split_write_batches_does_not_overflow_on_huge_chunk_lengths() {
        let huge_aligned = (i64::MAX as usize) & !(ALIGN as usize - 1);
        let direct_batches = split_write_batches(
            0,
            &[
                QueuedChunk::new(ChunkId(1), 4096, true),
                QueuedChunk::new(ChunkId(2), huge_aligned, true),
            ],
            true,
        );
        assert_eq!(direct_batches.len(), 2);
        assert_eq!(direct_batches[0].total_len, 4096);
        assert_eq!(direct_batches[1].total_len, huge_aligned);

        let huge_unaligned = i64::MAX as usize;
        let buffered_batches = split_write_batches(
            0,
            &[
                QueuedChunk::new(ChunkId(3), 100, false),
                QueuedChunk::new(ChunkId(4), huge_unaligned, false),
                QueuedChunk::new(ChunkId(5), huge_unaligned, false),
            ],
            false,
        );
        assert_eq!(buffered_batches.len(), 2);
        assert_eq!(buffered_batches[0].total_len, 100 + huge_unaligned);
        assert_eq!(buffered_batches[1].total_len, huge_unaligned);
    }

    #[test]
    fn writer_scheduler_p3_zero_len_closing_dedup_single_fast_path_and_queued_abort() {
        // 1. 零长度块立即回收且不破坏 Direct I/O 判定
        let mut sched = WriterScheduler::new(4096, 65536);
        let h1 = WriteHandleId(1);
        let mut out = Vec::new();
        sched.open_handle(h1, FileId(1), 0, true, &mut out);
        assert_eq!(
            sched.push_chunk(h1, QueuedChunk::new(ChunkId(1), 0, false), &mut out),
            PushOutcome::Accepted
        );
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::RecycleChunks(cs) if cs.len() == 1 && cs[0].id == ChunkId(1)
        )));
        assert_eq!(sched.total_buffered(), 0);
        out.clear();

        // 2. 单块非对齐快速路径 + 单块 > 4MiB 对齐保留 Direct I/O
        sched.push_chunk(h1, QueuedChunk::new(ChunkId(2), 123, false), &mut out);
        sched.flush_and_close(h1, &mut out);
        let (b1, p1, c1) = out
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
            .expect("单块非对齐应提交");
        assert!(!p1);
        sched.on_batch_completed(b1, c1, Ok(()), &mut out);
        out.clear();

        let h_big = WriteHandleId(2);
        sched.open_handle(h_big, FileId(1), 0, true, &mut out);
        sched.push_chunk(
            h_big,
            QueuedChunk::new(ChunkId(3), MAX_DIRECT_GATHER_BYTES + 4096, true),
            &mut out,
        );
        let (b_big, p_big, c_big) = out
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
            .expect("单块 > 4MiB 对齐块应直接提交");
        assert!(p_big, "单块 > 4MiB 对齐块仍应保持 prefer_direct_io=true");
        sched.on_batch_completed(b_big, c_big, Ok(()), &mut out);
        sched.flush_and_close(h_big, &mut out);
        out.clear();

        // 3. 排队中的 Closing 句柄被 abort 时立刻清理并发 NotifyHandleClosed（不泄漏槽位）
        let ha = WriteHandleId(10);
        let hb = WriteHandleId(11);
        sched.open_handle(ha, FileId(1), 0, false, &mut out);
        sched.open_handle(hb, FileId(1), 4096, false, &mut out);
        sched.push_chunk(ha, QueuedChunk::new(ChunkId(10), 4096, false), &mut out);
        let (ba, ca) = out
            .drain(..)
            .find_map(|e| match e {
                WriterEffect::SubmitBatch {
                    batch_id, chunks, ..
                } => Some((batch_id, chunks)),
                _ => None,
            })
            .unwrap();
        // ha 在途写盘期间，hb 推数据并 flush_and_close 进入排队的 Closing，再 abort_handle(hb)
        sched.push_chunk(hb, QueuedChunk::new(ChunkId(11), 4096, false), &mut out);
        sched.flush_and_close(hb, &mut out);
        out.clear();
        sched.abort_handle(hb, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            WriterEffect::NotifyHandleClosed {
                handle_id,
                result: Ok(())
            } if *handle_id == hb
        )));
        assert_eq!(sched.handle_count(), 1, "排队中的 Closing 句柄中止后应立即释放");
        out.clear();
        sched.on_batch_completed(ba, ca, Ok(()), &mut out);
        sched.abort_handle(ha, &mut out);
        assert_eq!(sched.handle_count(), 0);
    }

    #[test]
    fn writer_bridge_backpressure_and_failed_handle_wake_without_deadlock() {
        let mut bridge = WriterBridge::new(4096, 8192);
        let mut io_out = Vec::new();
        let mut ev_out = Vec::new();
        let h1 = WriteHandleId(1);
        let h2 = WriteHandleId(2);
        bridge.handle_write_effect(
            WriteEffect::OpenHandle {
                handle_id: h1,
                file_id: FileId(1),
                start_offset: 0,
                direct_io_enabled: false,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );
        bridge.handle_write_effect(
            WriteEffect::OpenHandle {
                handle_id: h2,
                file_id: FileId(1),
                start_offset: 65536,
                direct_io_enabled: false,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );

        // h1 推 4096 -> 触发 SubmitBatch（进入 Writing）
        bridge.handle_write_effect(
            WriteEffect::PushChunk {
                handle_id: h1,
                chunk_id: ChunkId(1),
                accept_len: 4096,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );
        assert_eq!(ev_out.len(), 1);
        let (b1, c1) = io_out
            .drain(..)
            .find_map(|e| match e {
                WriterIoEffect::SubmitBatch {
                    batch_id, chunks, ..
                } => Some((batch_id, chunks)),
                _ => None,
            })
            .unwrap();
        ev_out.clear();

        // h2 推 8192 使全局积压超限，随后 h1 在 Writing 期间再推 4096 触发背压
        bridge.handle_write_effect(
            WriteEffect::PushChunk {
                handle_id: h2,
                chunk_id: ChunkId(2),
                accept_len: 8192,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );
        bridge.handle_write_effect(
            WriteEffect::PushChunk {
                handle_id: h1,
                chunk_id: ChunkId(3),
                accept_len: 4096,
            },
            false,
            &mut io_out,
            &mut ev_out,
        );
        assert!(ev_out.is_empty(), "h1 与 h2 均被软上限背压挂起");

        // P0-4: b1 写盘失败 -> 处于背压挂起的 h1 必须立刻收到 ChunkAccepted(Err(disk_full)) 而非 Ok(())
        bridge.on_batch_completed(
            b1,
            c1,
            Err(PureIoError::new(io::ErrorKind::WriteZero, "disk full")),
            &mut io_out,
            &mut ev_out,
        );
        assert!(ev_out.iter().any(|e| matches!(
            e,
            WriteEvent::ChunkAccepted {
                handle_id,
                chunk_id,
                result: Err(err)
            } if *handle_id == h1 && *chunk_id == ChunkId(3) && err.kind == io::ErrorKind::WriteZero
        )));

        // P0-9: Poisoned 句柄随后 FlushAndClose 仍保留原始错误语义而非返回 Ok(())
        ev_out.clear();
        bridge.handle_write_effect(
            WriteEffect::FlushAndClose { handle_id: h1 },
            false,
            &mut io_out,
            &mut ev_out,
        );
        assert!(ev_out.iter().any(|e| matches!(
            e,
            WriteEvent::HandleClosed {
                handle_id,
                result: Err(err)
            } if *handle_id == h1 && err.kind == io::ErrorKind::WriteZero
        )));
    }
}
