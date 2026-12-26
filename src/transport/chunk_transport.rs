//! 基于池化缓冲区的原地（in-place）`Transfer-Encoding: chunked` 状态机解码器。
//!
//! 特点：
//! - 直接在网络接收缓冲区内通过 `copy_within` 压缩去除帧头/CRLF，无需额外整块拷贝；
//! - 使用 `compio::io::AsyncReadExt::append` 追加读取到剩余容量，保证跨 TCP 包的帧边界不被覆盖；
//! - 通过 [`ChunkedDecoder::next_block_with`] 支持同步回调按需向 `&UnsafeCell<MemPool>` 申请缓冲，绝不跨 `.await` 持有借用。

use std::io;

use compio::buf::{BufResult, IntoInner, IoBufMut};
use compio::io::{AsyncRead, AsyncReadExt};
use smallvec::SmallVec;

use crate::page_alloc::MemPool;
use crate::page_alloc::freeze_vec::PinData;

const MAX_SIZE_LINE: usize = 4 * 1024;
const MAX_TRAILER: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Size,
    Data { remaining: u64 },
    DataCrlf,
    Trailer,
    Done,
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// 原地 HTTP/1.1 Chunked 解码器。
pub struct ChunkedDecoder<R> {
    reader: R,
    buf: Vec<u8>,              // 工作缓冲区，解码前只含未解析的原始字节
    buf_pos: usize,            // `buf` 中尚未消费的起始游标（对齐页路径避免频繁 `drain`）
    carry: SmallVec<[u8; 32]>, // 上一个块尾部残留的不完整帧字节（通常仅数字节，栈上存放零堆分配）
    state: State,
    trailers: Vec<u8>,
}

impl<R: AsyncRead> ChunkedDecoder<R> {
    /// `buf` 直接作为第一个工作缓冲区；`body_start` 之前的响应头会被裁掉。
    pub fn new(reader: R, mut buf: Vec<u8>, body_start: usize) -> io::Result<Self> {
        if body_start > buf.len() {
            return Err(invalid("body_start out of range"));
        }
        buf.drain(..body_start);
        Ok(Self {
            reader,
            buf,
            buf_pos: 0,
            carry: SmallVec::new(),
            state: State::Size,
            trailers: Vec::new(),
        })
    }

    #[inline]
    fn compact_buf_prefix(&mut self) {
        if self.buf_pos > 0 {
            if self.buf_pos >= self.buf.len() {
                self.buf.clear();
            } else {
                let remain = self.buf.len() - self.buf_pos;
                self.buf.copy_within(self.buf_pos.., 0);
                self.buf.truncate(remain);
            }
            self.buf_pos = 0;
        }
    }

    /// 返回一个解码后的数据块（通过同步回调 `alloc_buf` 从池中按需获取工作缓冲区，避免跨 `.await` 借用 `MemPool`）。
    ///
    /// 返回 `Ok(None)` 表示整个 body（含结尾 trailer）已完整结束。
    pub async fn next_block_with(
        &mut self,
        mut alloc_buf: impl FnMut() -> Vec<u8>,
    ) -> io::Result<Option<Vec<u8>>> {
        self.compact_buf_prefix();
        loop {
            let w = self.decode_in_place()?;
            if w > 0 {
                let mut out = std::mem::take(&mut self.buf);
                self.carry.extend_from_slice(&out[w..]);
                out.truncate(w);
                return Ok(Some(out));
            }
            if matches!(self.state, State::Done) {
                return Ok(None);
            }
            self.fill_with(&mut alloc_buf).await?;
        }
    }

    /// 便捷版本：直接传入 `&mut MemPool`（适合单协程独占池场景）。
    pub async fn next_block(&mut self, pool: &mut MemPool) -> io::Result<Option<Vec<u8>>> {
        self.next_block_with(|| pool.new_buffer()).await
    }

    /// 将 chunked 响应体直接解码写入 `MemPool` 分配的 4KB 地址对齐 [`PinData`] 内存页，
    /// 优先让底层 `AsyncRead` 直写对齐页并在页内原地剥离 chunk 帧头，尽量填满整页以供 Direct I/O 落盘。
    ///
    /// - 遵循 `compio` 所有权归还契约：无论成功、EOF 或出错，均通过 [`BufResult`] 原样归还 `page`；
    /// - 返回 `Ok(0)` 表示整个 chunked 响应体（含结尾 trailer）已完整结束（或 `max_bytes == Some(0)`）。
    pub async fn read_into_aligned_page(
        &mut self,
        mut page: PinData,
        max_bytes: Option<usize>,
    ) -> BufResult<usize, PinData> {
        let start_len = page.len();
        let target_len = max_bytes
            .map_or(page.capacity(), |m| start_len.saturating_add(m).min(page.capacity()));
        if matches!(self.state, State::Done) || page.len() >= target_len {
            return BufResult(Ok(0), page);
        }

        if !self.carry.is_empty() {
            self.compact_buf_prefix();
            if self.buf.is_empty() {
                self.buf.extend_from_slice(&self.carry);
            } else {
                let mut combined = Vec::with_capacity(self.carry.len() + self.buf.len());
                combined.extend_from_slice(&self.carry);
                combined.extend_from_slice(&self.buf);
                self.buf = combined;
            }
            self.carry.clear();
        }

        loop {
            // 1. 优先消费 `self.buf[self.buf_pos..]` 中的既有原始帧字节
            if self.buf_pos < self.buf.len() {
                if let Err(e) = self.decode_raw_buf_into_page(&mut page, target_len) {
                    return BufResult(Err(e), page);
                }
                if self.buf_pos >= self.buf.len() {
                    self.buf.clear();
                    self.buf_pos = 0;
                }
                if page.len() >= target_len || matches!(self.state, State::Done) {
                    break;
                }
            }

            // 2. 热路径：无残余帧字节、允许填满整页，且处于载荷态或页尾尚有足够帧头空间时，
            //    直接让底层 socket/TLS 写入 4KB 地址对齐 `PinData`，并在页内原地解码
            let can_direct_read = self.buf_pos >= self.buf.len()
                && target_len == page.capacity()
                && (matches!(self.state, State::Data { .. }) || page.remaining_capacity() >= 128);

            if can_direct_read {
                let decoded_before = page.len();
                let BufResult(res, uninit_page) = self.reader.read(page.uninit()).await;
                page = uninit_page.into_inner();
                match res {
                    Ok(0) => {
                        return BufResult(Err(io::ErrorKind::UnexpectedEof.into()), page);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        return BufResult(Err(e), page);
                    }
                }
                if let Err(e) = self.decode_page_tail_in_place(&mut page, decoded_before) {
                    return BufResult(Err(e), page);
                }
                if page.len() >= target_len || matches!(self.state, State::Done) {
                    break;
                }
                continue;
            }

            // 3. 帧头/Trailer 回退路径（不完整帧行或页尾仅剩极少字节需跨帧补齐对齐边界）：
            //    向 `self.buf` 追加读取并回到步骤 1 消费
            self.compact_buf_prefix();
            if self.buf.capacity() == 0 {
                self.buf.reserve(4096);
            }
            if self.buf.len() == self.buf.capacity() {
                if self.buf.len() <= MAX_TRAILER {
                    self.buf.reserve(4096);
                } else {
                    return BufResult(Err(invalid("buffer too small to hold chunk framing")), page);
                }
            }
            let buf = std::mem::take(&mut self.buf);
            let BufResult(res, buf) = self.reader.append(buf).await;
            self.buf = buf;
            match res {
                Ok(0) => {
                    return BufResult(Err(io::ErrorKind::UnexpectedEof.into()), page);
                }
                Ok(_) => {}
                Err(e) => {
                    return BufResult(Err(e), page);
                }
            }
        }

        BufResult(Ok(page.len() - start_len), page)
    }

    /// 从 `self.buf[self.buf_pos..]` 解析 chunk 帧并将载荷追加写入 `page`（至多到 `target_len`）。
    fn decode_raw_buf_into_page(&mut self, page: &mut PinData, target_len: usize) -> io::Result<()> {
        let len = self.buf.len();
        loop {
            match self.state {
                State::Done => break,

                State::Size => {
                    let Some(i) = find(&self.buf[self.buf_pos..len], b"\r\n") else {
                        if len - self.buf_pos > MAX_SIZE_LINE {
                            return Err(invalid("chunk size line too long"));
                        }
                        break;
                    };
                    let size = parse_chunk_size(&self.buf[self.buf_pos..self.buf_pos + i])?;
                    self.buf_pos += i + 2;
                    self.state = if size == 0 {
                        State::Trailer
                    } else {
                        State::Data { remaining: size }
                    };
                }

                State::Data { remaining } => {
                    let space = target_len.saturating_sub(page.len());
                    if space == 0 {
                        break;
                    }
                    let avail = len - self.buf_pos;
                    let n = ((avail as u64).min(remaining) as usize).min(space);
                    if n == 0 {
                        break;
                    }
                    let copied =
                        page.try_extend_from_slice(&self.buf[self.buf_pos..self.buf_pos + n]);
                    debug_assert!(copied, "载荷拷贝绝不应超出 PinData 剩余容量");
                    self.buf_pos += n;
                    let left = remaining - n as u64;
                    self.state = if left == 0 {
                        State::DataCrlf
                    } else {
                        State::Data { remaining: left }
                    };
                    if page.len() >= target_len {
                        break;
                    }
                }

                State::DataCrlf => {
                    if len - self.buf_pos < 2 {
                        break;
                    }
                    if &self.buf[self.buf_pos..self.buf_pos + 2] != b"\r\n" {
                        return Err(invalid("missing CRLF after chunk data"));
                    }
                    self.buf_pos += 2;
                    self.state = State::Size;
                }

                State::Trailer => {
                    let data = &self.buf[self.buf_pos..len];
                    if data.starts_with(b"\r\n") {
                        self.buf_pos += 2;
                        self.state = State::Done;
                    } else if let Some(i) = find(data, b"\r\n\r\n") {
                        self.trailers = data[..i + 2].to_vec();
                        self.buf_pos += i + 4;
                        self.state = State::Done;
                    } else {
                        if data.len() > MAX_TRAILER {
                            return Err(invalid("trailer too large"));
                        }
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// 在 `page[decoded_before..page.len()]` 上执行原地 chunk 解码：
    /// 载荷紧凑写回 `w`（`r == w` 时完全零拷贝），未能完整解析或位于 `Done` 之后的尾部字节转存至 `self.buf`。
    fn decode_page_tail_in_place(
        &mut self,
        page: &mut PinData,
        decoded_before: usize,
    ) -> io::Result<()> {
        let end = page.len();
        let buf = page.as_mut();
        let (mut r, mut w) = (decoded_before, decoded_before);

        loop {
            match self.state {
                State::Done => break,

                State::Size => {
                    let Some(i) = find(&buf[r..end], b"\r\n") else {
                        if end - r > MAX_SIZE_LINE {
                            return Err(invalid("chunk size line too long"));
                        }
                        break;
                    };
                    let size = parse_chunk_size(&buf[r..r + i])?;
                    r += i + 2;
                    self.state = if size == 0 {
                        State::Trailer
                    } else {
                        State::Data { remaining: size }
                    };
                }

                State::Data { remaining } => {
                    let n = ((end - r) as u64).min(remaining) as usize;
                    if n == 0 {
                        break;
                    }
                    if r != w {
                        buf.copy_within(r..r + n, w);
                    }
                    r += n;
                    w += n;
                    let left = remaining - n as u64;
                    self.state = if left == 0 {
                        State::DataCrlf
                    } else {
                        State::Data { remaining: left }
                    };
                }

                State::DataCrlf => {
                    if end - r < 2 {
                        break;
                    }
                    if &buf[r..r + 2] != b"\r\n" {
                        return Err(invalid("missing CRLF after chunk data"));
                    }
                    r += 2;
                    self.state = State::Size;
                }

                State::Trailer => {
                    let data = &buf[r..end];
                    if data.starts_with(b"\r\n") {
                        r += 2;
                        self.state = State::Done;
                    } else if let Some(i) = find(data, b"\r\n\r\n") {
                        self.trailers = data[..i + 2].to_vec();
                        r += i + 4;
                        self.state = State::Done;
                    } else {
                        if data.len() > MAX_TRAILER {
                            return Err(invalid("trailer too large"));
                        }
                        break;
                    }
                }
            }
        }

        if r < end {
            self.buf.clear();
            self.buf_pos = 0;
            self.buf.extend_from_slice(&buf[r..end]);
        }
        page.truncate(w);
        Ok(())
    }

    /// 在 `self.buf` 上原地解析。返回值 `w`：`buf[..w]` 是解码后的纯载荷数据，
    /// `buf[w..]` 是尚未解析完的原始帧字节。
    fn decode_in_place(&mut self) -> io::Result<usize> {
        let buf = &mut self.buf;
        let len = buf.len();
        let (mut r, mut w) = (0usize, 0usize); // 读游标始终 >= 写游标

        loop {
            match self.state {
                State::Done => break,

                State::Size => {
                    let Some(i) = find(&buf[r..len], b"\r\n") else {
                        if len - r > MAX_SIZE_LINE {
                            return Err(invalid("chunk size line too long"));
                        }
                        break;
                    };
                    let size = parse_chunk_size(&buf[r..r + i])?;
                    r += i + 2;
                    self.state = if size == 0 {
                        State::Trailer
                    } else {
                        State::Data { remaining: size }
                    };
                }

                State::Data { remaining } => {
                    let n = ((len - r) as u64).min(remaining) as usize;
                    if n == 0 {
                        break;
                    }
                    if r != w {
                        buf.copy_within(r..r + n, w); // 只有前面裁过帧头才会发生原地移动
                    }
                    r += n;
                    w += n;
                    let left = remaining - n as u64;
                    self.state = if left == 0 {
                        State::DataCrlf
                    } else {
                        State::Data { remaining: left }
                    };
                }

                State::DataCrlf => {
                    if len - r < 2 {
                        break;
                    }
                    if &buf[r..r + 2] != b"\r\n" {
                        return Err(invalid("missing CRLF after chunk data"));
                    }
                    r += 2;
                    self.state = State::Size;
                }

                State::Trailer => {
                    let data = &buf[r..len];
                    if data.starts_with(b"\r\n") {
                        r += 2;
                        self.state = State::Done;
                    } else if let Some(i) = find(data, b"\r\n\r\n") {
                        self.trailers = data[..i + 2].to_vec();
                        r += i + 4;
                        self.state = State::Done;
                    } else {
                        if data.len() > MAX_TRAILER {
                            return Err(invalid("trailer too large"));
                        }
                        break;
                    }
                }
            }
        }

        // 残留的原始字节紧贴在已解码数据之后
        if r != w {
            buf.copy_within(r..len, w);
        }
        buf.truncate(w + (len - r));
        Ok(w)
    }

    async fn fill_with(&mut self, alloc_buf: &mut impl FnMut() -> Vec<u8>) -> io::Result<()> {
        if self.buf.capacity() == 0 {
            let mut b = alloc_buf();
            b.clear();
            if b.capacity() == 0 {
                return Err(io::Error::other("mem pool returned an empty buffer"));
            }
            if b.capacity() < self.carry.len() {
                b.reserve(self.carry.len() - b.capacity() + 1024);
            }
            b.extend_from_slice(&self.carry);
            self.carry.clear();
            self.buf = b;
        }
        if self.buf.len() == self.buf.capacity() {
            // 若单个不完整帧头行已占满缓冲但尚未达到上限，按需扩容以防卡死
            if self.buf.len() <= MAX_TRAILER {
                self.buf.reserve(4096);
            } else {
                return Err(invalid("buffer too small to hold chunk framing"));
            }
        }

        // 注意：compio 0.19 中必须使用 `append` 向 `len..capacity` 追加，避免覆盖 `carry` 前缀
        let buf = std::mem::take(&mut self.buf);
        let BufResult(res, buf) = self.reader.append(buf).await;
        self.buf = buf;

        match res? {
            0 => Err(io::ErrorKind::UnexpectedEof.into()),
            _ => Ok(()),
        }
    }

    /// 返回解码结束后捕获的 HTTP Trailer 原始字节。
    pub fn trailers(&self) -> &[u8] {
        &self.trailers
    }

    /// 结束后取回底层 reader 与多读出的后续字节（用于 keep-alive / pipelining）。
    ///
    /// 当 `buf` 与 `carry` 均为空时直接返回原 `buf`（保留池化大容量或空 `Vec`），
    /// 避免将小容量的栈上 `carry` 转为堆上小 `Vec` 污染 `MemPool`。
    pub fn into_parts(mut self) -> (R, Vec<u8>) {
        self.compact_buf_prefix();
        let leftover = if !self.buf.is_empty() {
            self.buf
        } else if !self.carry.is_empty() {
            if self.buf.capacity() >= self.carry.len() {
                self.buf.extend_from_slice(&self.carry);
                self.buf
            } else {
                self.carry.into_vec()
            }
        } else {
            self.buf
        };
        (self.reader, leftover)
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// 解析 `chunk-size [ ";" chunk-ext ]`，忽略扩展参数。
fn parse_chunk_size(line: &[u8]) -> io::Result<u64> {
    let end = line.iter().position(|&b| b == b';').unwrap_or(line.len());
    let digits = line[..end].trim_ascii_end();
    if digits.is_empty() {
        return Err(invalid("empty chunk size"));
    }
    let mut n: u64 = 0;
    for &b in digits {
        let d = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return Err(invalid("invalid chunk size")),
        };
        n = n
            .checked_mul(16)
            .and_then(|n| n.checked_add(d as u64))
            .ok_or_else(|| invalid("chunk size overflow"))?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use compio::buf::IoBufMut;

    /// 每次只返回 1 字节的模拟流，专用于严苛测试跨包帧边界拼接
    struct OneByteReader {
        data: Vec<u8>,
        pos: usize,
    }

    impl AsyncRead for OneByteReader {
        async fn read<B: IoBufMut>(&mut self, mut buf: B) -> BufResult<usize, B> {
            if self.pos >= self.data.len() || buf.buf_capacity() == 0 {
                return BufResult(Ok(0), buf);
            }
            let slice = buf.as_uninit();
            slice[0].write(self.data[self.pos]);
            self.pos += 1;
            // SAFETY: 已初始化第 0 字节
            unsafe { buf.set_len(1) };
            BufResult(Ok(1), buf)
        }
    }

    #[test]
    fn chunked_decoder_handles_one_byte_trickle_ext_trailer_and_leftover() {
        futures::executor::block_on(async {
            let wire = b"5;ext=1\r\nHello\r\n7\r\n, World\r\n0\r\nX-Checksum: ok\r\n\r\nNEXT";
            let reader = OneByteReader {
                data: wire.to_vec(),
                pos: 0,
            };
            let mut pool = MemPool::new_with_capacity(4, 4096);
            let mut head_buf = pool.new_buffer();
            head_buf.extend_from_slice(b"HTTP/1.1 200 OK\r\n\r\n");
            let head_len = head_buf.len();

            let mut decoder = ChunkedDecoder::new(reader, head_buf, head_len).unwrap();
            let mut out = Vec::new();
            while let Some(block) = decoder.next_block(&mut pool).await.unwrap() {
                out.extend_from_slice(&block);
                pool.recycle_buffer(block);
            }

            assert_eq!(out, b"Hello, World");
            assert_eq!(decoder.trailers(), b"X-Checksum: ok\r\n");
            let (mut r, mut leftover) = decoder.into_parts();
            leftover.reserve(16);
            while r.pos < r.data.len() {
                let BufResult(res, b) = r.append(leftover).await;
                leftover = b;
                if res.unwrap() == 0 {
                    break;
                }
            }
            assert_eq!(leftover, b"NEXT");
        });
    }

    /// 每次最多返回固定块大小的模拟流，覆盖大块直写与跨页帧边界拼接。
    struct ChunkStepReader {
        data: Vec<u8>,
        pos: usize,
        step: usize,
    }

    impl AsyncRead for ChunkStepReader {
        async fn read<B: IoBufMut>(&mut self, mut buf: B) -> BufResult<usize, B> {
            let cap = buf.buf_capacity();
            if self.pos >= self.data.len() || cap == 0 {
                return BufResult(Ok(0), buf);
            }
            let n = (self.data.len() - self.pos).min(cap).min(self.step);
            let slice = buf.as_uninit();
            for (dst, &src) in slice[..n].iter_mut().zip(&self.data[self.pos..self.pos + n]) {
                dst.write(src);
            }
            self.pos += n;
            // SAFETY: 已初始化前 `n` 字节
            unsafe { buf.set_len(n) };
            BufResult(Ok(n), buf)
        }
    }

    #[test]
    fn chunked_decoder_read_into_aligned_page_handles_trickle_boundaries_and_recycles() {
        futures::executor::block_on(async {
            // 1. 1 字节细流 + 扩展 + Trailer + 管线化残余 NEXT
            let wire = b"5;ext=1\r\nHello\r\n7\r\n, World\r\n0\r\nX-Checksum: ok\r\n\r\nNEXT";
            let reader = OneByteReader {
                data: wire.to_vec(),
                pos: 0,
            };
            let mut pool = MemPool::new_with_capacity(2, 4096);
            let mut head_buf = pool.new_buffer();
            head_buf.extend_from_slice(b"HTTP/1.1 200 OK\r\n\r\n");
            let head_len = head_buf.len();

            let mut decoder = ChunkedDecoder::new(reader, head_buf, head_len).unwrap();
            let mut out = Vec::new();
            loop {
                let page = pool.aligned_page_with_capacity(4096);
                let BufResult(res, page) = decoder.read_into_aligned_page(page, None).await;
                let n = res.unwrap();
                if n == 0 {
                    pool.recycle_aligned_page(page);
                    break;
                }
                assert_eq!(page.as_ptr() as usize % 4096, 0);
                out.extend_from_slice(page.as_ref());
                pool.recycle_aligned_page(page);
            }
            assert_eq!(out, b"Hello, World");
            assert_eq!(decoder.trailers(), b"X-Checksum: ok\r\n");
            let (mut r, mut leftover) = decoder.into_parts();
            leftover.reserve(16);
            while r.pos < r.data.len() {
                let BufResult(res, b) = r.append(leftover).await;
                leftover = b;
                if res.unwrap() == 0 {
                    break;
                }
            }
            assert_eq!(leftover, b"NEXT");
            assert_eq!(pool.aligned_idle_count(), 1);

            // 2. 多整页 + 非对齐尾块 + 紧贴 4KB 页尾边界的混合分块直写对齐页
            let payload: Vec<u8> = (0..(3 * 4096 + 777))
                .map(|i| ((i * 31 + 17) & 0xFF) as u8)
                .collect();
            let mut encoded = Vec::new();
            let chunk_sizes = [4093usize, 3, 1, 2, 4096, 3000, 1200, 5000];
            let mut off = 0usize;
            let mut idx = 0usize;
            while off < payload.len() {
                let n = chunk_sizes[idx % chunk_sizes.len()].min(payload.len() - off);
                idx += 1;
                encoded.extend_from_slice(format!("{n:x}\r\n").as_bytes());
                encoded.extend_from_slice(&payload[off..off + n]);
                encoded.extend_from_slice(b"\r\n");
                off += n;
            }
            encoded.extend_from_slice(b"0\r\n\r\n");

            let reader2 = ChunkStepReader {
                data: encoded,
                pos: 0,
                step: 1500,
            };
            let mut head2 = pool.new_buffer();
            head2.extend_from_slice(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
            let hlen2 = head2.len();
            let mut decoder2 = ChunkedDecoder::new(reader2, head2, hlen2).unwrap();

            let mut decoded = Vec::new();
            let mut full_4k_pages = 0usize;
            loop {
                let page = pool.aligned_page_with_capacity(4096);
                let BufResult(res, page) = decoder2.read_into_aligned_page(page, None).await;
                let n = res.unwrap();
                if n == 0 {
                    pool.recycle_aligned_page(page);
                    break;
                }
                assert_eq!(page.len(), n);
                if page.is_4k_aligned_len() {
                    full_4k_pages += 1;
                }
                decoded.extend_from_slice(page.as_ref());
                pool.recycle_aligned_page(page);
            }
            let (_r2, leftover2) = decoder2.into_parts();
            pool.recycle_buffer(leftover2);

            assert_eq!(decoded, payload);
            assert_eq!(full_4k_pages, 3, "前 3 块必须填满 4KB 对齐整页以走 Direct I/O");
            assert_eq!(pool.aligned_idle_count(), 1);
        });
    }
}
