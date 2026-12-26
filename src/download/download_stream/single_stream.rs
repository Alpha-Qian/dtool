//! 未知长度单流下载路径：HTTP/1.1 原地 `chunked` 解码、H1 EOF 与 H2 / H3 `END_STREAM` / `FIN` 流接收及收尾。

use std::path::{Path, PathBuf};

use compio::buf::{BufResult, IntoInner, IoBufMut};
use compio::io::AsyncRead;

use crate::download::error::{DownloadError, TransportError};
use crate::download::interface::ProgressHook;
use crate::download::result::{ConnectionMode, DownloadReport, TaskFailure, TaskInitedError};
use crate::download::schedule::ALIGN;
use crate::page_alloc::align_up_4k;
use crate::page_alloc::freeze_vec::PinData;
use crate::page_alloc::io_vector::WriteBuf;
use crate::transport::chunk_transport::ChunkedDecoder;
use crate::transport::client_session::ExchangeBody;
use crate::transport::header_praser::{DefaultHeaderStrategy, HeaderStrategy};
use crate::transport::http_methods::H1Error;
use crate::transport::interface::{HttpVersion, TransportProvider};
use crate::utils::type_alias::TaskId;
use crate::write_client::handle_client::{WriteHandleGuard, push_buffer_and_maybe_wake};

use super::context::{SharedRuntime, TaskSlotGuard, report_direct_progress, with_opt_timeout};
use super::io_resume::rename_part_to_target;
use super::range_reader::AlignedPageStream;

/// 未知长度单流下载完成后的落盘同步、原子重命名与报告构造。
#[allow(clippy::too_many_arguments)]
pub(super) async fn finalize_unknown_length_download(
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

/// 单连接 HTTP/1.1 `Transfer-Encoding: chunked` 流式原地解码下载路径：
/// 直接向 `MemPool` 获取的 4KB 地址对齐 [`PinData`] 内存页解码写入，优先走 Direct I/O 落盘。
pub(super) async fn run_chunked_single_stream<C, D, T, E, P, St>(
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

    let mut first_align_remain: usize = if !start_pos.is_multiple_of(ALIGN) {
        ((ALIGN - (start_pos % ALIGN)) as usize).min(buf_size)
    } else {
        0
    };
    let mut total_written = 0u64;

    loop {
        let page = {
            // SAFETY: 单线程同步从池取 4KB 地址对齐内存页。
            unsafe { (&mut *rt.client.mem_pool.get()).aligned_page_with_capacity(buf_size) }
        };
        let max_bytes = if first_align_remain > 0 {
            Some(first_align_remain)
        } else {
            None
        };

        let read_out = with_opt_timeout(
            rt.config.read_timeout,
            "分块响应体读取",
            decoder.read_into_aligned_page(page, max_bytes),
        )
        .await;

        let BufResult(res, page) = match read_out {
            Ok(v) => v,
            Err(timeout_err) => {
                let (_r, leftover) = decoder.into_parts();
                // SAFETY: 超时路径归还残余缓冲并清理句柄。
                unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(leftover) };
                handle_guard.abort_and_close().await;
                return Err(timeout_err);
            }
        };

        let n = match res {
            Ok(0) => {
                let (_r, leftover) = decoder.into_parts();
                {
                    // SAFETY: 归还空 4KB 对齐页与多余缓冲。
                    let pool = unsafe { &mut *rt.client.mem_pool.get() };
                    pool.recycle_aligned_page(page);
                    pool.recycle_buffer(leftover);
                }
                break;
            }
            Ok(n) => n as u64,
            Err(e) => {
                let (_r, leftover) = decoder.into_parts();
                {
                    // SAFETY: 错误路径归还 4KB 对齐页与残余缓冲。
                    let pool = unsafe { &mut *rt.client.mem_pool.get() };
                    pool.recycle_aligned_page(page);
                    pool.recycle_buffer(leftover);
                }
                handle_guard.abort_and_close().await;
                return Err(DownloadError::Transport(TransportError::Chunked(e)));
            }
        };

        if let Err(e) = unsafe {
            push_buffer_and_maybe_wake(
                &rt.client.writer.handles,
                &rt.client.writer.channel,
                &rt.client.mem_pool,
                handle_index,
                WriteBuf::Aligned(page),
            )
        } {
            let (_r, leftover) = decoder.into_parts();
            // SAFETY: 归还残余缓冲。
            unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(leftover) };
            handle_guard.abort_and_close().await;
            return Err(DownloadError::Io(e));
        }
        if first_align_remain > 0 {
            first_align_remain = first_align_remain.saturating_sub(n as usize);
        }
        total_written += n;
        report_direct_progress(rt, start_pos + total_written, None, 1);
    }

    handle_guard.flush_and_close().await?;
    Ok(total_written)
}

/// 未知长度响应体下载路径（支持 H1 EOF、H2 `END_STREAM` 与 H3 `FIN`，统一写入 4KB 对齐页优先走 Direct I/O）。
pub(super) async fn run_eof_single_stream<C, D, T, E, P>(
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
            let mut first_align_target: Option<usize> = if !start_pos.is_multiple_of(ALIGN) {
                Some(((ALIGN - (start_pos % ALIGN)) as usize).min(buf_size))
            } else {
                None
            };

            let mut work_buf: Option<PinData> = None;
            let mut initial_slice = if head_len <= head_buf.len() {
                &head_buf[head_len..]
            } else {
                &[]
            };
            let mut init_err: Option<DownloadError> = None;

            while !initial_slice.is_empty() {
                let wb = work_buf.get_or_insert_with(|| {
                    // SAFETY: 单线程同步从池取 4KB 地址对齐页。
                    unsafe { (&mut *rt.client.mem_pool.get()).aligned_page_with_capacity(buf_size) }
                });
                let target_cap = first_align_target.unwrap_or_else(|| wb.capacity());
                let space = target_cap.saturating_sub(wb.len());
                let take = space.min(initial_slice.len());
                if take > 0 {
                    let copied = wb.try_extend_from_slice(&initial_slice[..take]);
                    debug_assert!(copied, "首包拷贝长度绝不应超出 PinData 剩余容量");
                    initial_slice = &initial_slice[take..];
                }
                if wb.len() >= target_cap {
                    let to_push = work_buf.take().expect("work_buf 已初始化");
                    let n = to_push.len() as u64;
                    if let Err(e) = unsafe {
                        push_buffer_and_maybe_wake(
                            &rt.client.writer.handles,
                            &rt.client.writer.channel,
                            &rt.client.mem_pool,
                            handle_index,
                            WriteBuf::Aligned(to_push),
                        )
                    } {
                        init_err = Some(DownloadError::Io(e));
                        break;
                    }
                    first_align_target = None;
                    total_written += n;
                    report_direct_progress(rt, start_pos + total_written, None, 1);
                }
            }

            // SAFETY: 单线程同步归还 `head_buf`。
            unsafe { (&mut *rt.client.mem_pool.get()).recycle_buffer(head_buf) };

            if let Some(e) = init_err {
                if let Some(wb) = work_buf {
                    // SAFETY: 归还 4KB 对齐页。
                    unsafe { (&mut *rt.client.mem_pool.get()).recycle_aligned_page(wb) };
                }
                handle_guard.abort_and_close().await;
                return Err(e);
            }

            loop {
                if let Some(align_target) = first_align_target
                    && work_buf
                        .as_ref()
                        .is_some_and(|wb| wb.len() >= align_target)
                {
                    let mut to_push = work_buf.take().expect("work_buf 非空");
                    let carry = if to_push.len() > align_target {
                        let mut c = {
                            // SAFETY: 单线程同步申请 4KB 对齐页承载溢出数据。
                            unsafe {
                                (&mut *rt.client.mem_pool.get())
                                    .aligned_page_with_capacity(buf_size)
                            }
                        };
                        let copied = c.try_extend_from_slice(&to_push.as_ref()[align_target..]);
                        debug_assert!(copied, "溢出数据绝不应超出 PinData 容量");
                        Some(c)
                    } else {
                        None
                    };
                    to_push.truncate(align_target);
                    let n = to_push.len() as u64;
                    if let Err(e) = unsafe {
                        push_buffer_and_maybe_wake(
                            &rt.client.writer.handles,
                            &rt.client.writer.channel,
                            &rt.client.mem_pool,
                            handle_index,
                            WriteBuf::Aligned(to_push),
                        )
                    } {
                        if let Some(c) = carry {
                            // SAFETY: 归还临时 4KB 对齐页。
                            unsafe { (&mut *rt.client.mem_pool.get()).recycle_aligned_page(c) };
                        }
                        handle_guard.abort_and_close().await;
                        return Err(DownloadError::Io(e));
                    }
                    first_align_target = None;
                    total_written += n;
                    report_direct_progress(rt, start_pos + total_written, None, 1);
                    work_buf = carry;
                    continue;
                }

                if work_buf.as_ref().is_some_and(PinData::is_full) {
                    let to_push = work_buf.take().expect("work_buf 非空");
                    let n = to_push.len() as u64;
                    if let Err(e) = unsafe {
                        push_buffer_and_maybe_wake(
                            &rt.client.writer.handles,
                            &rt.client.writer.channel,
                            &rt.client.mem_pool,
                            handle_index,
                            WriteBuf::Aligned(to_push),
                        )
                    } {
                        handle_guard.abort_and_close().await;
                        return Err(DownloadError::Io(e));
                    }
                    total_written += n;
                    report_direct_progress(rt, start_pos + total_written, None, 1);
                    continue;
                }

                let wb = work_buf.take().unwrap_or_else(|| {
                    // SAFETY: 单线程同步取 4KB 对齐页。
                    unsafe { (&mut *rt.client.mem_pool.get()).aligned_page_with_capacity(buf_size) }
                });

                let read_out = with_opt_timeout(
                    rt.config.read_timeout,
                    "EOF 响应体读取",
                    stream.read(wb.uninit()),
                )
                .await;

                let BufResult(res, uninit_b) = match read_out {
                    Ok(v) => v,
                    Err(timeout_err) => {
                        handle_guard.abort_and_close().await;
                        return Err(timeout_err);
                    }
                };
                let wb = uninit_b.into_inner();
                match res {
                    Ok(0) => {
                        work_buf = Some(wb);
                        break;
                    }
                    Ok(_) => {
                        work_buf = Some(wb);
                    }
                    Err(e) => {
                        // SAFETY: 失败前归还 4KB 对齐页。
                        unsafe { (&mut *rt.client.mem_pool.get()).recycle_aligned_page(wb) };
                        handle_guard.abort_and_close().await;
                        return Err(DownloadError::Transport(TransportError::H1(H1Error::Io(e))));
                    }
                }
            }

            if let Some(wb) = work_buf {
                if !wb.is_empty() {
                    let n = wb.len() as u64;
                    if let Err(e) = unsafe {
                        push_buffer_and_maybe_wake(
                            &rt.client.writer.handles,
                            &rt.client.writer.channel,
                            &rt.client.mem_pool,
                            handle_index,
                            WriteBuf::Aligned(wb),
                        )
                    } {
                        handle_guard.abort_and_close().await;
                        return Err(DownloadError::Io(e));
                    }
                    total_written += n;
                    report_direct_progress(rt, start_pos + total_written, None, 1);
                } else {
                    // SAFETY: 归还空 4KB 对齐页。
                    unsafe { (&mut *rt.client.mem_pool.get()).recycle_aligned_page(wb) };
                }
            }

            handle_guard.flush_and_close().await?;
            Ok(total_written)
        }
        ExchangeBody::H2(h2_stream) => {
            run_aligned_eof_stream(rt, h2_stream, handle_guard, buf_size, start_pos).await
        }
        ExchangeBody::H3(h3_stream) => {
            run_aligned_eof_stream(rt, h3_stream, handle_guard, buf_size, start_pos).await
        }
    }
}

/// HTTP/2 `END_STREAM` 与 HTTP/3 `FIN` 未知长度流零多余拷贝接收路径
/// （直接移交 `MemPool` 4KB 对齐页优先走 Direct I/O 落盘）。
async fn run_aligned_eof_stream<C, D, T, E, P, S>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    mut page_stream: S,
    handle_guard: WriteHandleGuard<'_>,
    buf_size: usize,
    start_pos: u64,
) -> Result<u64, DownloadError>
where
    T: TransportProvider,
    P: ProgressHook,
    S: AlignedPageStream,
{
    let handle_index = handle_guard.index();
    let mut total_written = 0u64;

    loop {
        let page_res = with_opt_timeout(
            rt.config.read_timeout,
            "响应体读取",
            page_stream.read_page(&rt.client.mem_pool, buf_size, false),
        )
        .await;

        let page_opt = match page_res {
            Ok(Ok(opt)) => opt,
            Ok(Err(e)) => {
                drop(page_stream);
                handle_guard.abort_and_close().await;
                return Err(e);
            }
            Err(timeout_err) => {
                drop(page_stream);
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
            drop(page_stream);
            handle_guard.abort_and_close().await;
            return Err(DownloadError::Io(e));
        }
        total_written += n;
        report_direct_progress(rt, start_pos + total_written, None, 1);
    }

    drop(page_stream);
    handle_guard.flush_and_close().await?;
    Ok(total_written)
}
