use crate::handle_client::HandleClient;
use crate::handle_client::WriteHandle;
use crate::mem_pool::MemPool;

use compio::{buf::BufResult, io::AsyncRead};
use std::io;

const MAX_SIZE_LINE: usize = 4 * 1024;
const MAX_TRAILER: usize = 16 * 1024;

#[derive(Debug, Clone, Copy)]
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

pub struct ChunkedDecoder<R> {
    reader: R,
    buf: Vec<u8>,      // 工作缓冲区，解码前只含未解析的原始字节
    carry: Vec<u8>,    // 上一个块尾部残留的不完整帧字节（很小）
    state: State,
    trailers: Vec<u8>,
}

impl<R: AsyncRead> ChunkedDecoder<R> {
    /// `buf` 直接作为第一个工作缓冲区；`body_start` 之前的响应头会被挪掉
    /// （这里有一次 memmove，是必须的裁剪）。
    pub fn new(reader: R, mut buf: Vec<u8>, body_start: usize) -> io::Result<Self> {
        if body_start > buf.len() {
            return Err(invalid("body_start out of range"));
        }
        buf.drain(..body_start);
        Ok(Self { reader, buf, carry: Vec::new(), state: State::Size, trailers: Vec::new() })
    }

    /// 返回一个解码后的数据块（来自池，调用方写完后归还）。
    /// 块长度 <= 缓冲区容量，被裁掉帧信息的块会更短。
    /// `None` 表示整个 body（含 trailer）已结束。
    pub async fn next_block(&mut self, pool: &mut MemPool) -> io::Result<Option<Vec<u8>>> {
        loop {
            let w = self.decode_in_place()?;
            if w > 0 {
                let mut out = std::mem::take(&mut self.buf);
                self.carry.extend_from_slice(&out[w..]); // 残留的不完整帧，几个字节
                out.truncate(w);
                return Ok(Some(out));
            }
            if matches!(self.state, State::Done) {
                return Ok(None);
            }
            self.fill(pool).await?;
        }
    }

    /// 在 `self.buf` 上原地解析。返回值 w：`buf[..w]` 是解码后的数据，
    /// `buf[w..]` 是尚未解析完的原始字节。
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
                        buf.copy_within(r..r + n, w); // 只有前面裁过帧才会拷贝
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

    async fn fill(&mut self, pool: &mut MemPool) -> io::Result<()> {
        if self.buf.capacity() == 0 {
            // 没有工作缓冲区：从池里取一个，并把残留的帧字节放到开头
            let mut b = pool.new_buffer();
            b.clear();
            if b.capacity() == 0 {
                return Err(io::Error::other("mem pool returned an empty buffer"));
            }
            b.extend_from_slice(&self.carry);
            self.carry.clear();
            self.buf = b;
        }
        if self.buf.len() == self.buf.capacity() {
            return Err(invalid("buffer too small to hold chunk framing"));
        }

        // compio 读 Vec<u8> 时追加到 len 之后（写入剩余容量）
        let buf = std::mem::take(&mut self.buf);
        let BufResult(res, buf) = self.reader.read(buf).await;
        self.buf = buf;

        match res? {
            0 => Err(io::ErrorKind::UnexpectedEof.into()),
            _ => Ok(()),
        }
    }

    pub fn trailers(&self) -> &[u8] {
        &self.trailers
    }

    /// 结束后取回 reader 和多读的字节（keep-alive / pipelining）
    pub fn into_parts(self) -> (R, Vec<u8>) {
        let leftover = if self.buf.is_empty() { self.carry } else { self.buf };
        (self.reader, leftover)
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// chunk-size [ chunk-ext ]，扩展直接忽略
fn parse_chunk_size(line: &[u8]) -> io::Result<u64> {
    let end = line.iter().position(|&b| b == b';').unwrap_or(line.len());
    let digits = line[..end].trim_ascii_end(); // Rust 1.80+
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
