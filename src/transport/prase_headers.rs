use std::io::Write;
use compio::{
    buf::BufResult, io::{AsyncRead, AsyncReadExt, AsyncWriteExt}, net::TcpStream,
};
use httparse::Response;

use httparse::Header;

/// Content-Range: bytes <start>-<end>/<total|*>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub start: u64,
    pub end: u64,
    /// `None` 表示服务器返回的是 `*`(总长度未知)
    pub total: Option<u64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResponseMeta<'a> {
    pub content_length: Option<u64>,
    /// Accept-Ranges 含有 `bytes`
    pub accept_ranges: bool,
    pub content_range: Option<ContentRange>,
    pub etag: Option<&'a [u8]>,
    pub last_modified: Option<&'a [u8]>,
}

impl<'a> ResponseMeta<'a> {
    pub fn range_total(&self) -> Option<u64> {
        self.content_range?.total
    }

    pub fn from_headers(headers: &[Header<'a>]) -> Self {
        let mut meta = Self::default();

        for h in headers {
            let name = h.name;
            let value = h.value;
            let eq = str::eq_ignore_ascii_case;

            if eq(name, "content-length") {
                if meta.content_length.is_none() {
                    meta.content_length = parse_u64(value);
                }
            } else if eq(name, "accept-ranges") {
                // 可能是 "bytes" / "none" / "bytes, foo"
                if value
                    .split(|&b| b == b',')
                    .any(|t| t.trim_ascii().eq_ignore_ascii_case(b"bytes"))
                {
                    meta.accept_ranges = true;
                }
            } else if eq(name, "content-range") {
                if meta.content_range.is_none() {
                    meta.content_range = parse_content_range(value);
                }
            } else if eq(name, "etag") {
                meta.etag.get_or_insert(value.trim_ascii());
            } else if eq(name, "last-modified") {
                meta.last_modified.get_or_insert(value.trim_ascii());
            }
        }

        meta
    }
}

fn parse_u64(v: &[u8]) -> Option<u64> {
    std::str::from_utf8(v.trim_ascii()).ok()?.parse().ok()
}

fn parse_content_range(v: &[u8]) -> Option<ContentRange> {
    let s = std::str::from_utf8(v).ok()?.trim();
    let rest = s.strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;

    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };

    // "bytes */1234"(416 响应)里 range 是 "*",这里会返回 None
    let (start, end) = range.trim().split_once('-')?;
    Some(ContentRange {
        start: start.trim().parse().ok()?,
        end: end.trim().parse().ok()?,
        total,
    })
}




// TODO:仅在明确拒绝时返回None
fn check_if_not_allow_range(meta: ResponseMeta) -> bool {todo!()}



// ============================
#[compio::main]
async fn main() -> std::io::Result<()> {
    let mut stream = TcpStream::connect("example.com:80").await?;

    // 1. 构造请求：Vec<u8> 实现了 io::Write
    let mut req = Vec::with_capacity(512);
    write!(req, "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\n\r\n")?;

    // 2. 发送：所有权移交，完成后原样还回
    let BufResult(res, mut req) = stream.write_all(req).await;
    res?;
    req.clear(); // 还回来的 buffer 可以清空后复用，下个请求不用重新分配

    // 3. 读取响应并用 httparse 解析
    let mut buf = Vec::with_capacity(8192);
    loop {
        if buf.capacity() - buf.len() < 1024 {
            buf.reserve(4096); // read 写入的是 Vec 的剩余容量
        }
        let BufResult(res, b) = stream.read(buf).await;
        buf = b;
        if res? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }

        // headers 数组借用 buf，所以每轮重新创建
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut resp = httparse::Response::new(&mut headers);
        match resp.parse(&buf) {
            Ok(httparse::Status::Complete(head_len)) => {
                println!("status = {:?}, 头部 {} 字节", resp.code, head_len);
                // body 从 buf[head_len..] 开始，按 Content-Length 或 chunked 继续读
                break;
            }
            Ok(httparse::Status::Partial) => continue,
            Err(e) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        }
    }
    Ok(())
}
