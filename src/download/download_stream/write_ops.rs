//! 零拷贝数据块存储（[`ChunkStore`]）与集中式写入句柄（`write_client`）异步桥接层。

use std::cell::UnsafeCell;

use crate::page_alloc::MemPool;
use crate::page_alloc::io_vector::WriteBuf;
use crate::pure::effect::{ChunkId, WriteEvent, WriteHandleId};
use crate::pure::error::PureIoError;
use crate::utils::future::yield_now;
use crate::utils::type_alias::HandleIndex;
use crate::write_client::handle_client::{
    WriteHandleGuard, WriterCore, wait_backpressure_and_check_error,
};

/// 暂存尚未提交至集中写入器的零拷贝数据块，并在 Drop 时自动归还所有残留块到 [`MemPool`]。
pub(super) struct ChunkStore<'a> {
    mem_pool: &'a UnsafeCell<MemPool>,
    entries: Vec<(ChunkId, WriteBuf)>,
    next_id: u64,
}

impl<'a> ChunkStore<'a> {
    pub(super) fn new(mem_pool: &'a UnsafeCell<MemPool>) -> Self {
        Self {
            mem_pool,
            entries: Vec::new(),
            next_id: 0,
        }
    }

    pub(super) fn insert(&mut self, buf: WriteBuf) -> ChunkId {
        self.next_id += 1;
        let id = ChunkId(self.next_id);
        self.entries.push((id, buf));
        id
    }

    pub(super) fn take(&mut self, id: ChunkId) -> Option<WriteBuf> {
        let pos = self.entries.iter().position(|(cid, _)| *cid == id)?;
        Some(self.entries.swap_remove(pos).1)
    }

    pub(super) fn recycle(&mut self, id: ChunkId) {
        if let Some(buf) = self.take(id) {
            // SAFETY: 单线程同步归还零拷贝缓冲块。
            unsafe { (&mut *self.mem_pool.get()).recycle_write_buf(buf) };
        }
    }
}

impl Drop for ChunkStore<'_> {
    fn drop(&mut self) {
        // SAFETY: 任务退出或外部取消时归还所有未消费数据块，杜绝内存池泄漏。
        let pool = unsafe { &mut *self.mem_pool.get() };
        for (_, buf) in self.entries.drain(..) {
            pool.recycle_write_buf(buf);
        }
    }
}

/// 托管当前任务打开的集中式写入句柄（`WriteHandleId <-> WriteHandleGuard`）。
pub(super) struct WriteHandleTable<'a> {
    entries: Vec<(WriteHandleId, WriteHandleGuard<'a>)>,
}

impl<'a> WriteHandleTable<'a> {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub(super) fn insert(&mut self, id: WriteHandleId, guard: WriteHandleGuard<'a>) {
        if let Some(pos) = self.entries.iter().position(|(hid, _)| *hid == id) {
            let _ = self.entries.swap_remove(pos);
        }
        self.entries.push((id, guard));
    }

    pub(super) fn get(&self, id: WriteHandleId) -> Option<&WriteHandleGuard<'a>> {
        self.entries
            .iter()
            .find(|(hid, _)| *hid == id)
            .map(|(_, g)| g)
    }

    pub(super) fn take(&mut self, id: WriteHandleId) -> Option<WriteHandleGuard<'a>> {
        let pos = self.entries.iter().position(|(hid, _)| *hid == id)?;
        Some(self.entries.swap_remove(pos).1)
    }
}

/// 区分推入背压/让出等待与关闭句柄等待，便于 `AbortAndClose` 精确取消背压等待而不打断在途关闭。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WriteOpKey {
    Push(WriteHandleId),
    Close(WriteHandleId),
}

/// 需要异步执行的集中式写入操作。
pub(super) enum WriteAsyncReq<'a> {
    /// 刚触发边缘入队，协作让出一次调度以尽快提交后台落盘
    Yield {
        handle_id: WriteHandleId,
        chunk_id: ChunkId,
    },
    /// 全局集中缓冲达到软上限，挂起等待水位回落并检查后台写盘错误
    Backpressure {
        handle_id: WriteHandleId,
        chunk_id: ChunkId,
        writer: &'a WriterCore,
        mem_pool: &'a UnsafeCell<MemPool>,
        handle_index: HandleIndex,
    },
    /// 刷出尾块并优雅关闭集中写入句柄
    FlushAndClose {
        handle_id: WriteHandleId,
        guard: WriteHandleGuard<'a>,
    },
    /// 中止句柄、等待在途写入结束并回收残留缓冲
    AbortAndClose {
        handle_id: WriteHandleId,
        guard: WriteHandleGuard<'a>,
    },
}

/// 异步执行单次写入协作/背压/关闭操作，产出对应的 [`WriteEvent`]。
pub(super) async fn run_write_op(req: WriteAsyncReq<'_>) -> WriteEvent {
    match req {
        WriteAsyncReq::Yield {
            handle_id,
            chunk_id,
        } => {
            yield_now().await;
            WriteEvent::ChunkAccepted {
                handle_id,
                chunk_id,
                result: Ok(()),
            }
        }
        WriteAsyncReq::Backpressure {
            handle_id,
            chunk_id,
            writer,
            mem_pool,
            handle_index,
        } => {
            // SAFETY: 单线程协程挂起等待集中缓冲水位回落，不跨 `.await` 持有借用。
            let res = unsafe {
                wait_backpressure_and_check_error(
                    &writer.handles,
                    &writer.channel,
                    mem_pool,
                    handle_index,
                )
                .await
            };
            WriteEvent::ChunkAccepted {
                handle_id,
                chunk_id,
                result: res.map_err(PureIoError::from),
            }
        }
        WriteAsyncReq::FlushAndClose { handle_id, guard } => {
            let res = guard.flush_and_close().await;
            WriteEvent::HandleClosed {
                handle_id,
                result: res.map_err(PureIoError::from),
            }
        }
        WriteAsyncReq::AbortAndClose { handle_id, guard } => {
            guard.abort_and_close().await;
            WriteEvent::HandleClosed {
                handle_id,
                result: Ok(()),
            }
        }
    }
}
