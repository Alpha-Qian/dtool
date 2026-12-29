//! 统一多协议响应体流封装（H1 双缓冲向量化 / 原地 chunked / EOF 与 H2 / H3 4KB 对齐零拷贝页）。
//!
//! [`ActiveStream`] 持有对 [`MemPool`] 的借用并在 `Drop` 时自动归还所有尚未提交的池化缓冲
//! （`head_buf`、`work_buf`、`next_buf`、`ChunkedDecoder` 残余缓冲），确保正常丢弃、超时取消或
//! 外部任务中止时均零缓冲区泄漏。

use std::cell::UnsafeCell;

use compio::buf::{BufResult, IntoInner, IoBufMut};
use compio::io::{AsyncRead, AsyncWrite};

use crate::download::error::DownloadError;
use crate::page_alloc::MemPool;
use crate::page_alloc::freeze_vec::PinData;
use crate::page_alloc::io_vector::WriteBuf;
use crate::pure::effect::{StreamId, StreamReadMode, WireTail};
use crate::pure::error::{PureError, PureIoError, PureTransportError};
use crate::transport::chunk_transport::ChunkedDecoder;
use crate::transport::client_session::{ExchangeBody, OriginKey};
use crate::transport::h2::H2ResponseStream;
use crate::transport::h3::H3ResponseStream;
use crate::transport::http_methods::H1Error;

/// 单次 `ReadChunk` 的异步读取结果。
pub(super) enum ReadChunkOutcome {
    /// 读出一段非空数据页及其线上字节统计与尾随状态
    Chunk {
        buf: WriteBuf,
        wire_len: usize,
        tail: WireTail,
    },
    /// 响应体流正常到达 EOF / `END_STREAM` / `FIN` / chunked 0-chunk
    Eof(WireTail),
    /// 传输或解码错误
    Error(PureError),
}

struct H1RawState<H1St> {
    stream: H1St,
    origin: OriginKey,
    head_buf: Option<Vec<u8>>,
    head_offset: usize,
    work_buf: Option<PinData>,
    next_buf: Option<PinData>,
    unreported_wire_bytes: usize,
    eof_reached: bool,
}

impl<H1St> H1RawState<H1St> {
    #[inline]
    fn has_any_leftover(&self) -> bool {
        self.head_buf
            .as_ref()
            .is_some_and(|hb| self.head_offset < hb.len())
            || self.work_buf.as_ref().is_some_and(|wb| !wb.is_empty())
            || self.next_buf.as_ref().is_some_and(|nb| !nb.is_empty())
    }

    fn recycle_buffers(&mut self, mem_pool: &UnsafeCell<MemPool>) {
        // SAFETY: 单线程同步归还所有池化缓冲，块结束立即释放借用。
        let pool = unsafe { &mut *mem_pool.get() };
        if let Some(hb) = self.head_buf.take() {
            pool.recycle_buffer(hb);
        }
        if let Some(wb) = self.work_buf.take() {
            pool.recycle_aligned_page(wb);
        }
        if let Some(nb) = self.next_buf.take() {
            pool.recycle_aligned_page(nb);
        }
    }

    /// 将 `head_buf[head_offset..]` 中至多 `target - wb.len()` 字节拷贝到 `wb`，耗尽时立即归还 `head_buf`。
    fn drain_head_into(&mut self, mem_pool: &UnsafeCell<MemPool>, wb: &mut PinData, target: usize) {
        let Some(hb) = self.head_buf.as_ref() else {
            return;
        };
        if wb.len() < target && self.head_offset < hb.len() {
            let take = (target - wb.len()).min(hb.len() - self.head_offset);
            let copied = wb.try_extend_from_slice(&hb[self.head_offset..self.head_offset + take]);
            debug_assert!(copied, "首包拷贝长度绝不应超出 PinData 剩余容量");
            self.head_offset += take;
        }
        if self.head_offset >= hb.len()
            && let Some(hb) = self.head_buf.take()
        {
            self.head_offset = 0;
            // SAFETY: 单线程同步归还已耗尽的 `head_buf`。
            unsafe { (&mut *mem_pool.get()).recycle_buffer(hb) };
        }
    }

    /// 将 `next_buf` 中已预读字节尽量搬入 `wb`（仅在对齐切割产生接续缓冲时触发）。
    fn drain_next_into(&mut self, wb: &mut PinData, target: usize) {
        let Some(nb) = self.next_buf.as_mut() else {
            return;
        };
        if wb.len() >= target || nb.is_empty() {
            return;
        }
        let take = (target - wb.len()).min(nb.len());
        let copied = wb.try_extend_from_slice(&nb.as_ref()[..take]);
        debug_assert!(copied, "承接备用页字节绝不应超出 PinData 剩余容量");
        if take < nb.len() {
            let remain = nb.len() - take;
            nb.as_mut().copy_within(take.., 0);
            nb.truncate(remain);
        } else {
            nb.clear();
        }
    }

    /// 在 `wb.len() > target` 且非精确尾块（即 `first_align_remain` 对齐切割）时，
    /// 将溢出字节与 `next_buf` 头部承接到新 4KB 对齐页放入 `work_buf`。
    fn split_carry_from_wb(
        &mut self,
        mem_pool: &UnsafeCell<MemPool>,
        wb: &mut PinData,
        target: usize,
        buf_size: usize,
    ) {
        let mut carry = {
            // SAFETY: 单线程同步申请 4KB 对齐页承载对齐切割溢出字节。
            unsafe { (&mut *mem_pool.get()).aligned_page_with_capacity(buf_size) }
        };
        let copied = carry.try_extend_from_slice(&wb.as_ref()[target..]);
        debug_assert!(copied, "对齐切割溢出字节绝不应超出 PinData 容量");
        wb.truncate(target);

        if let Some(nb) = self.next_buf.as_mut()
            && !nb.is_empty()
        {
            let take = carry.remaining_capacity().min(nb.len());
            if take > 0 {
                let ok = carry.try_extend_from_slice(&nb.as_ref()[..take]);
                debug_assert!(ok, "承接备用页数据绝不应超出 PinData 剩余容量");
                if take < nb.len() {
                    let remain = nb.len() - take;
                    nb.as_mut().copy_within(take.., 0);
                    nb.truncate(remain);
                } else {
                    nb.clear();
                }
            }
        }
        self.work_buf = Some(carry);
    }

    async fn read_fixed(
        &mut self,
        mem_pool: &UnsafeCell<MemPool>,
        max_bytes: usize,
        is_exact_tail: bool,
        buf_size: usize,
    ) -> ReadChunkOutcome
    where
        H1St: AsyncRead + Unpin,
    {
        if max_bytes == 0 {
            return ReadChunkOutcome::Eof(WireTail::Clean);
        }
        let target = max_bytes.min(buf_size);

        let mut wb = self
            .work_buf
            .take()
            .or_else(|| self.next_buf.take())
            .unwrap_or_else(|| {
                // SAFETY: 单线程同步从池取 4KB 地址对齐内存页。
                unsafe { (&mut *mem_pool.get()).aligned_page_with_capacity(buf_size) }
            });

        self.drain_head_into(mem_pool, &mut wb, target);
        self.drain_next_into(&mut wb, target);

        while wb.len() < target && !self.eof_reached {
            // 若 `next_buf` 中有未搬完的数据，前面 `drain_next_into` 已保证 `wb.len() == target` 或 `next_buf` 为空
            let nb = self.next_buf.take().unwrap_or_else(|| {
                // SAFETY: 单线程同步从池取备用 4KB 地址对齐页。
                unsafe { (&mut *mem_pool.get()).aligned_page_with_capacity(buf_size) }
            });
            debug_assert!(nb.is_empty(), "双缓冲向量化接收前备用对齐页必须为空");

            let BufResult(read_res, pair) = self.stream.read_vectored((wb.uninit(), (nb,))).await;
            wb = pair.0.into_inner();
            self.next_buf = Some((pair.1).0);

            match read_res {
                Ok(0) => {
                    self.eof_reached = true;
                    break;
                }
                Ok(n) => {
                    self.unreported_wire_bytes = self.unreported_wire_bytes.saturating_add(n);
                }
                Err(e) => {
                    self.work_buf = Some(wb);
                    return ReadChunkOutcome::Error(PureError::Transport(PureTransportError::H1(
                        H1Error::Io(e).to_string(),
                    )));
                }
            }
        }

        if wb.is_empty() {
            // SAFETY: 单线程同步归还空 4KB 对齐页。
            unsafe { (&mut *mem_pool.get()).recycle_aligned_page(wb) };
            let tail = if self.has_any_leftover() {
                WireTail::TrailingBytes
            } else {
                WireTail::Clean
            };
            return ReadChunkOutcome::Eof(tail);
        }

        if wb.len() > target {
            if is_exact_tail {
                // 精确尾块收到超出区间的额外线上字节：截断并标记 `TrailingBytes` 禁止 Keep-Alive 复用
                wb.truncate(target);
                let wire_len = std::mem::take(&mut self.unreported_wire_bytes);
                return ReadChunkOutcome::Chunk {
                    buf: WriteBuf::Aligned(wb),
                    wire_len,
                    tail: WireTail::TrailingBytes,
                };
            }
            // 首块非 4KB 对齐切割：将溢出字节转移至下一 4KB 对齐工作页
            self.split_carry_from_wb(mem_pool, &mut wb, target, buf_size);
            let wire_len = std::mem::take(&mut self.unreported_wire_bytes);
            return ReadChunkOutcome::Chunk {
                buf: WriteBuf::Aligned(wb),
                wire_len,
                tail: WireTail::Clean,
            };
        }

        let wire_len = std::mem::take(&mut self.unreported_wire_bytes);
        let tail = if is_exact_tail && self.has_any_leftover() {
            WireTail::TrailingBytes
        } else {
            WireTail::Clean
        };
        ReadChunkOutcome::Chunk {
            buf: WriteBuf::Aligned(wb),
            wire_len,
            tail,
        }
    }

    async fn read_eof(
        &mut self,
        mem_pool: &UnsafeCell<MemPool>,
        max_bytes: usize,
        buf_size: usize,
    ) -> ReadChunkOutcome
    where
        H1St: AsyncRead + Unpin,
    {
        if max_bytes == 0 {
            return ReadChunkOutcome::Eof(WireTail::Clean);
        }
        let target = max_bytes.min(buf_size);

        let mut wb = self.work_buf.take().unwrap_or_else(|| {
            // SAFETY: 单线程同步从池取 4KB 地址对齐内存页。
            unsafe { (&mut *mem_pool.get()).aligned_page_with_capacity(buf_size) }
        });

        self.drain_head_into(mem_pool, &mut wb, target);

        while wb.len() < target && !self.eof_reached {
            let BufResult(res, uninit_wb) = self.stream.read(wb.uninit()).await;
            wb = uninit_wb.into_inner();
            match res {
                Ok(0) => {
                    self.eof_reached = true;
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    self.work_buf = Some(wb);
                    return ReadChunkOutcome::Error(PureError::Transport(PureTransportError::H1(
                        H1Error::Io(e).to_string(),
                    )));
                }
            }
        }

        if wb.is_empty() {
            // SAFETY: 单线程同步归还空 4KB 对齐页。
            unsafe { (&mut *mem_pool.get()).recycle_aligned_page(wb) };
            return ReadChunkOutcome::Eof(WireTail::Clean);
        }

        if wb.len() > target {
            self.split_carry_from_wb(mem_pool, &mut wb, target, buf_size);
        }

        let len = wb.len();
        ReadChunkOutcome::Chunk {
            buf: WriteBuf::Aligned(wb),
            wire_len: len,
            tail: WireTail::Clean,
        }
    }
}

enum ActiveStreamKind<H1St> {
    H1Raw(H1RawState<H1St>),
    H1Chunked(ChunkedDecoder<H1St>),
    H2(H2ResponseStream),
    H3(H3ResponseStream),
}

/// 具备自动缓冲回收 `Drop` 守卫的活跃响应体流包装。
pub(super) struct ActiveStream<'a, H1St: AsyncRead> {
    mem_pool: &'a UnsafeCell<MemPool>,
    kind: Option<ActiveStreamKind<H1St>>,
}

impl<'a, H1St: AsyncRead> ActiveStream<'a, H1St> {
    /// 从单跳交换返回的 [`ExchangeBody`] 构造托管响应体流。
    pub(super) fn from_exchange_body(
        body: ExchangeBody<H1St>,
        mem_pool: &'a UnsafeCell<MemPool>,
    ) -> Self {
        let kind = match body {
            ExchangeBody::H1 {
                stream,
                head_buf,
                head_len,
                origin,
                ..
            } => {
                let head_offset = head_len.min(head_buf.len());
                let unreported_wire_bytes = head_buf.len().saturating_sub(head_offset);
                let kept_head_buf = if head_offset >= head_buf.len() {
                    // 首包不含任何响应体字节，立即归还 `head_buf`
                    // SAFETY: 单线程同步归还池化缓冲区。
                    unsafe { (&mut *mem_pool.get()).recycle_buffer(head_buf) };
                    None
                } else {
                    Some(head_buf)
                };
                ActiveStreamKind::H1Raw(H1RawState {
                    stream,
                    origin,
                    head_buf: kept_head_buf,
                    head_offset: if unreported_wire_bytes > 0 {
                        head_offset
                    } else {
                        0
                    },
                    work_buf: None,
                    next_buf: None,
                    unreported_wire_bytes,
                    eof_reached: false,
                })
            }
            ExchangeBody::H2(s) => ActiveStreamKind::H2(s),
            ExchangeBody::H3(s) => ActiveStreamKind::H3(s),
        };
        Self {
            mem_pool,
            kind: Some(kind),
        }
    }

    /// 提取完好空闲的 HTTP/1.1 Keep-Alive 流（并归还其持有的全部空池化缓冲）。
    pub(super) fn into_idle_h1(mut self) -> Option<(OriginKey, H1St)> {
        match self.kind.take()? {
            ActiveStreamKind::H1Raw(mut raw) => {
                raw.recycle_buffers(self.mem_pool);
                Some((raw.origin, raw.stream))
            }
            other => {
                self.kind = Some(other);
                None
            }
        }
    }

    /// 按引擎指定的 [`StreamReadMode`] 与 `max_bytes` 读取下一块 4KB 对齐响应体数据。
    pub(super) async fn read_chunk(
        &mut self,
        max_bytes: usize,
        is_exact_tail: bool,
        mode: StreamReadMode,
        buf_size: usize,
    ) -> ReadChunkOutcome
    where
        H1St: AsyncRead + AsyncWrite + Unpin,
    {
        // 若收到 H1 Chunked 读取指令，首次调用时原地升级为 `ChunkedDecoder`
        if matches!(mode, StreamReadMode::Chunked)
            && matches!(self.kind, Some(ActiveStreamKind::H1Raw(_)))
        {
            let Some(ActiveStreamKind::H1Raw(mut raw)) = self.kind.take() else {
                unreachable!()
            };
            // 释放可能残留的对齐页
            {
                let pool = unsafe { &mut *self.mem_pool.get() };
                if let Some(wb) = raw.work_buf.take() {
                    pool.recycle_aligned_page(wb);
                }
                if let Some(nb) = raw.next_buf.take() {
                    pool.recycle_aligned_page(nb);
                }
            }
            let (head_buf, body_start) = match raw.head_buf.take() {
                Some(hb) => (hb, raw.head_offset),
                None => {
                    // SAFETY: 单线程同步从池取工作缓冲。
                    let buf = unsafe { (&mut *self.mem_pool.get()).new_buffer() };
                    (buf, 0)
                }
            };
            match ChunkedDecoder::new(raw.stream, head_buf, body_start) {
                Ok(decoder) => {
                    self.kind = Some(ActiveStreamKind::H1Chunked(decoder));
                }
                Err(e) => {
                    return ReadChunkOutcome::Error(PureError::Transport(
                        PureTransportError::Chunked(PureIoError::from(e)),
                    ));
                }
            }
        }

        match self.kind.as_mut() {
            Some(ActiveStreamKind::H1Raw(raw)) => match mode {
                StreamReadMode::FixedRange => {
                    raw.read_fixed(self.mem_pool, max_bytes, is_exact_tail, buf_size)
                        .await
                }
                StreamReadMode::Eof => raw.read_eof(self.mem_pool, max_bytes, buf_size).await,
                StreamReadMode::Chunked => unreachable!("H1Raw 已在上方升级为 H1Chunked"),
            },
            Some(ActiveStreamKind::H1Chunked(decoder)) => {
                let page = {
                    // SAFETY: 单线程同步从池取 4KB 地址对齐内存页。
                    unsafe { (&mut *self.mem_pool.get()).aligned_page_with_capacity(buf_size) }
                };
                let max_opt = (max_bytes < page.capacity()).then_some(max_bytes);
                let BufResult(res, page) = decoder.read_into_aligned_page(page, max_opt).await;
                match res {
                    Ok(0) => {
                        // SAFETY: 单线程同步归还空 4KB 对齐页。
                        unsafe { (&mut *self.mem_pool.get()).recycle_aligned_page(page) };
                        ReadChunkOutcome::Eof(WireTail::Clean)
                    }
                    Ok(n) => ReadChunkOutcome::Chunk {
                        buf: WriteBuf::Aligned(page),
                        wire_len: n,
                        tail: WireTail::Clean,
                    },
                    Err(e) => {
                        // SAFETY: 错误路径归还 4KB 对齐页。
                        unsafe { (&mut *self.mem_pool.get()).recycle_aligned_page(page) };
                        ReadChunkOutcome::Error(PureError::Transport(
                            PureTransportError::Chunked(PureIoError::from(e)),
                        ))
                    }
                }
            }
            Some(ActiveStreamKind::H2(h2)) => {
                match h2
                    .read_aligned_page(self.mem_pool, max_bytes, is_exact_tail)
                    .await
                {
                    Ok(Some(page)) => {
                        let len = page.len();
                        ReadChunkOutcome::Chunk {
                            buf: WriteBuf::Aligned(page),
                            wire_len: len,
                            tail: WireTail::Clean,
                        }
                    }
                    Ok(None) => ReadChunkOutcome::Eof(WireTail::Clean),
                    Err(e) => {
                        let dl_err = DownloadError::from(e);
                        ReadChunkOutcome::Error(PureError::from(&dl_err))
                    }
                }
            }
            Some(ActiveStreamKind::H3(h3)) => {
                match h3
                    .read_aligned_page(self.mem_pool, max_bytes, is_exact_tail)
                    .await
                {
                    Ok(Some(page)) => {
                        let len = page.len();
                        ReadChunkOutcome::Chunk {
                            buf: WriteBuf::Aligned(page),
                            wire_len: len,
                            tail: WireTail::Clean,
                        }
                    }
                    Ok(None) => ReadChunkOutcome::Eof(WireTail::Clean),
                    Err(e) => {
                        let dl_err = DownloadError::from(e);
                        ReadChunkOutcome::Error(PureError::from(&dl_err))
                    }
                }
            }
            None => ReadChunkOutcome::Eof(WireTail::Clean),
        }
    }
}

impl<H1St: AsyncRead> Drop for ActiveStream<'_, H1St> {
    fn drop(&mut self) {
        let Some(kind) = self.kind.take() else {
            return;
        };
        match kind {
            ActiveStreamKind::H1Raw(mut raw) => {
                raw.recycle_buffers(self.mem_pool);
            }
            ActiveStreamKind::H1Chunked(decoder) => {
                let (_reader, leftover) = decoder.into_parts();
                // SAFETY: 单线程同步归还 `ChunkedDecoder` 残余缓冲。
                unsafe { (&mut *self.mem_pool.get()).recycle_buffer(leftover) };
            }
            ActiveStreamKind::H2(h2) => drop(h2),
            ActiveStreamKind::H3(h3) => drop(h3),
        }
    }
}

/// 异步读取单块响应体数据并原样交回 [`ActiveStream`] 所有权。
pub(super) async fn run_read_op<'a, H1St>(
    stream_id: StreamId,
    mut stream: ActiveStream<'a, H1St>,
    max_bytes: usize,
    is_exact_tail: bool,
    mode: StreamReadMode,
    buf_size: usize,
) -> (StreamId, ActiveStream<'a, H1St>, ReadChunkOutcome)
where
    H1St: AsyncRead + AsyncWrite + Unpin,
{
    let outcome = stream
        .read_chunk(max_bytes, is_exact_tail, mode, buf_size)
        .await;
    (stream_id, stream, outcome)
}
