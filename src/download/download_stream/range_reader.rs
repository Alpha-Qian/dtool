//! 定长分段响应体接收引擎：H1 双缓冲向量化接收与 H2 / H3 4KB 对齐零拷贝接收。

use std::cell::UnsafeCell;
use std::future::Future;

use compio::buf::{BufResult, IntoInner, IoBufMut};
use compio::io::{AsyncRead, AsyncWrite};

use crate::download::error::{DownloadError, TransportError};
use crate::download::interface::ProgressHook;
use crate::download::manager::RangeKey;
use crate::download::schedule::ALIGN;
use crate::page_alloc::freeze_vec::PinData;
use crate::page_alloc::io_vector::WriteBuf;
use crate::page_alloc::{MemPool, align_up_4k};
use crate::transport::client_session::ExchangeBody;
use crate::transport::h2::H2ResponseStream;
use crate::transport::h3::H3ResponseStream;
use crate::transport::http_methods::H1Error;
use crate::transport::interface::TransportProvider;
use crate::utils::type_alias::TaskId;
use crate::write_client::handle_client::{WriteHandleGuard, push_buffer_and_maybe_wake};

use super::context::{
    ActiveConnGuard, SharedRuntime, SharedTaskRanges, report_progress, with_opt_timeout,
};

/// 4KB 地址对齐内存页流抽象（由 [`H2ResponseStream`] 与 [`H3ResponseStream`] 实现，纯静态分发）。
pub(super) trait AlignedPageStream {
    fn read_page(
        &mut self,
        mem_pool: &UnsafeCell<MemPool>,
        max_bytes: usize,
        is_exact_tail: bool,
    ) -> impl Future<Output = Result<Option<PinData>, DownloadError>>;
}

impl AlignedPageStream for H2ResponseStream {
    async fn read_page(
        &mut self,
        mem_pool: &UnsafeCell<MemPool>,
        max_bytes: usize,
        is_exact_tail: bool,
    ) -> Result<Option<PinData>, DownloadError> {
        self.read_aligned_page(mem_pool, max_bytes, is_exact_tail)
            .await
            .map_err(DownloadError::from)
    }
}

impl AlignedPageStream for H3ResponseStream {
    async fn read_page(
        &mut self,
        mem_pool: &UnsafeCell<MemPool>,
        max_bytes: usize,
        is_exact_tail: bool,
    ) -> Result<Option<PinData>, DownloadError> {
        self.read_aligned_page(mem_pool, max_bytes, is_exact_tail)
            .await
            .map_err(DownloadError::from)
    }
}

/// 统一分发定长分段的响应体接收（H1 走双缓冲向量化接收 + Keep-Alive 归还；H2 / H3 走 4KB 对齐多路复用流接收）。
#[allow(clippy::too_many_arguments)]
pub(super) async fn stream_range_on_existing<C, D, T, E, P>(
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
            stream_range_aligned(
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
            stream_range_aligned(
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

/// HTTP/2 与 HTTP/3 零多余拷贝定长分段 4KB 对齐接收循环：
///
/// 底层 H2 帧解析器与 H3 `quiche::h3::Connection::recv_body` 均已将响应体直接写入 `MemPool` 的
/// 4KB 地址对齐 [`PinData`] 内存页，此处直接零拷贝接管整页所有权并提交给 [`WriteHandle`] 优先走
/// Direct I/O 落盘，完成后自动归还 `MemPool`。
/// 当区间因两阶段嗅探被收缩完成或提前退出时，释放响应流会自动发送 `RST_STREAM(CANCEL)` /
/// `STOP_SENDING` 并将流内未读 4KB 页回收进空闲页池，而绝不断开底层共享多路复用连接。
async fn stream_range_aligned<C, D, T, E, P, S>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    task_state: &UnsafeCell<SharedTaskRanges>,
    range_index: RangeKey,
    start_pos: u64,
    mut page_stream: S,
    task_id: TaskId,
) -> Result<(), DownloadError>
where
    T: TransportProvider,
    P: ProgressHook,
    S: AlignedPageStream,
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
            page_stream.read_page(&rt.client.mem_pool, want, is_exact_tail),
        )
        .await;

        let page_opt = match page_res {
            Ok(Ok(opt)) => opt,
            Ok(Err(e)) => break Err(e),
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

    // 释放 H2/H3 响应流（若提前结束或收缩则自动发送 RST_STREAM(CANCEL) / STOP_SENDING 并回收流内未读页）
    drop(page_stream);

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
