//! http客户端实现

use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use http::{HeaderName, HeaderValue, Uri};
use httparse::{EMPTY_HEADER, Header, Response as RawResponse, Status};

use std::cell::UnsafeCell;
use std::io::{self, Write as _};

use crate::handle_client::{HandleClient, WriteChannel};
use crate::mem_manager::mem_pool::MemPool;

const MAX_HEADERS: usize = 64;
const READ_CHUNK: usize = 8 * 1024;
const MAX_HEAD_SIZE: usize = 64 * 1024;

// ───────────────────────── 错误类型 ─────────────────────────

#[derive(Debug)]
pub enum H1Error {
    Io(io::Error),
    Parse(httparse::Error),
    InvalidUrl,
    BadResponse,
    HeadTooLarge,
    MaxRedirect(usize),
}

impl From<io::Error> for H1Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<httparse::Error> for H1Error {
    fn from(e: httparse::Error) -> Self {
        Self::Parse(e)
    }
}

// ───────────────────────── 请求 ─────────────────────────

/// 向未完成的response缓冲区追加一行 `name: value\r\n`
pub(crate) fn put_header(buf: &mut Vec<u8>, name: &HeaderName, value: &HeaderValue) {
    let n = name.as_str().as_bytes();
    let v = value.as_bytes();

    buf.reserve(n.len() + v.len() + 4); // ": " + "\r\n"
    buf.extend_from_slice(n);
    buf.extend_from_slice(b": ");
    buf.extend_from_slice(v);
    buf.extend_from_slice(b"\r\n");
}

///构造请求缓冲区
pub(crate) fn build_request(
    url: &Uri,
    extra: &[(HeaderName, HeaderValue)],
) -> Result<Vec<u8>, H1Error> {
    let host = url.host().ok_or(H1Error::InvalidUrl)?;
    let path = url.path_and_query().map_or("/", |p| p.as_str());

    let mut req = Vec::with_capacity(256);
    write!(req, "GET {path} HTTP/1.1\r\nHost: {host}")?;
    if let Some(port) = url.port_u16() {
        write!(req, ":{port}")?;
    }
    req.extend_from_slice(b"\r\nConnection: keep-alive\r\n");

    for (name, value) in extra {
        put_header(&mut req, name, value);
    }
    req.extend_from_slice(b"\r\n");
    Ok(req)
}

/// 向流发送 GET 请求
pub(crate) async fn send_request<St>(
    stream: &mut St,
    url: &Uri,
    extra: &[(HeaderName, HeaderValue)],
) -> Result<(), H1Error>
where
    St: AsyncWrite + Unpin,
{
    let req = build_request(url, extra)?;
    let BufResult(res, _req) = stream.write_all(req).await;
    res?;
    Ok(())
}

// ───────────────────────── 响应头读取 ─────────────────────────

/// 读取直到响应头完整，返回头部长度（`\r\n\r\n` 之后的位置）。
/// 多读到的 body 字节留在 `buf[head_len..]`。
pub(crate) async fn read_head<St>(stream: &mut St, buf: &mut Vec<u8>) -> Result<usize, H1Error>
where
    St: AsyncRead + Unpin,
{
    loop {
        // compio 对 Vec<u8> 的读取写入 spare capacity 并推进 len，所以先预留空间
        buf.reserve(READ_CHUNK);
        let BufResult(res, b) = stream.read(std::mem::take(buf)).await;
        *buf = b; // 无论成败都要把 buffer 拿回来
        let n = res?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }

        // 只用来探测是否完整，探测用的借用在这一轮结束时就释放
        let mut probe = [EMPTY_HEADER; MAX_HEADERS];
        let mut resp = RawResponse::new(&mut probe);
        match resp.parse(buf)? {
            Status::Complete(head_len) => return Ok(head_len),
            Status::Partial if buf.len() > MAX_HEAD_SIZE => return Err(H1Error::HeadTooLarge),
            Status::Partial => {}
        }
    }
}

// ───────────────────────── 重定向 ─────────────────────────

/// 处理 Location：绝对 URL 直接用，"/path?query" 沿用当前的 scheme+authority
pub(crate) fn resolve_location(base: &Uri, value: &[u8]) -> Result<Uri, H1Error> {
    let loc = Uri::try_from(value).map_err(|_| H1Error::BadResponse)?;
    if loc.scheme().is_some() {
        return Ok(loc);
    }
    let mut parts = base.clone().into_parts();
    parts.path_and_query = loc.into_parts().path_and_query;
    Uri::from_parts(parts).map_err(|_| H1Error::BadResponse)
}

/// 直到获取非重定向响应。
///
/// 阶段一在循环里用局部 headers 探测，只产出拥有所有权的 `Uri`，借用不会跨迭代；
/// 阶段二对最终的 buffer 解析一次，把借用返回给调用者。
///
/// 返回 `(最终 URL, 最终连接, 响应, body 在 buffer 中的起始位置)`
pub async fn redirect_loop<'head, 'buf, St>(
    mut url: Uri,
    mut dns_socket: impl AsyncFnMut(Uri) -> Result<St, io::Error>,
    send_headers: &[(HeaderName, HeaderValue)],
    headers: &'head mut [Header<'buf>],
    buffer: &'buf mut Vec<u8>,
    max_redirect: usize,
) -> Result<(Uri, St, RawResponse<'head, 'buf>, usize), H1Error>
where
    St: AsyncRead + AsyncWrite + Unpin,
{
    let mut redirected = 0usize;

    // ---------- 阶段一：循环探测 ----------
    let (stream, head_len) = loop {
        let mut stream = dns_socket(url.clone()).await?;
        send_request(&mut stream, &url, send_headers).await?;

        buffer.clear();
        let head_len = read_head(&mut stream, buffer).await?;

        // 块结束后对 buffer 的借用全部结束
        let next: Option<Uri> = {
            let mut probe = [EMPTY_HEADER; MAX_HEADERS];
            let mut resp = RawResponse::new(&mut probe);

            if let Status::Partial = resp.parse(&buffer[..head_len])? {
                unreachable!();
                return Err(H1Error::BadResponse);
            }

            let code = resp.code.ok_or(H1Error::BadResponse)?;

            // 301, 308是永久重定向，其他是临时重定向
            if matches!(code, 301 | 302 | 303 | 307 | 308) {
                let loc = resp
                    .headers
                    .iter()
                    .find(|h| h.name.eq_ignore_ascii_case("location"))
                    .ok_or(H1Error::BadResponse)?;
                Some(resolve_location(&url, loc.value)?) // 立刻转成 owned Uri
            } else {
                None
            }
        };

        match next {
            Some(next_url) => {
                redirected += 1;
                if redirected > max_redirect {
                    return Err(H1Error::MaxRedirect(max_redirect));
                }
                url = next_url; // 旧 stream 在迭代结束时 drop
            }
            None => break (stream, head_len),
        }
    };

    // ---------- 阶段二：只解析一次，把借用返回出去 ----------
    let buf: &'buf [u8] = buffer;
    let mut resp = RawResponse::new(headers);
    resp.parse(&buf[..head_len])?;

    Ok((url, stream, resp, head_len))
}

// ───────────────────────── 响应体 ─────────────────────────

///  删除请求头，返回对齐良好的请求体
pub fn delete_response_head(
    mem_pool: &mut MemPool,
    body_start: usize,
    response: Vec<u8>,
) -> Vec<u8> {
    let body = mem_pool.new_buffer();
    body.extend_from_slice(&response[body_start..]);
    mem_pool.recycle_buffer(response);
    return body;
}

///
/// Safety:
///   调用者保证同一时刻没有其他对 `mem_pool`参数的可变引用
///
///
///
pub async fn read_stream_aligned<St>(
    mem_pool: &UnsafeCell<MemPool>,
    stream: &mut St,
    handle_index: usize,
    handle_client: &UnsafeCell<HandleClient>,
    write_channel: &UnsafeCell<WriteChannel>,
) -> Result<(), io::Error>
where
    St: AsyncRead + Unpin,
{
    loop {
        let buf = unsafe { &mut *mem_pool.get() }.new_buffer();

        // 写入到取出的缓冲区中
        let BufResult(res, buf) = stream.read_exact(buf).await;
        res?;

        unsafe {
            // WARNING: unsafe
            // 通常只会在末尾写入垃圾数据，但是会截断
            buf.set_len((buf.len() + 4093) / 4096 * 4096);

            // 从unsafe cell中取出
            let handle_client = handle_client.as_mut_unchecked();
            let write_channel = write_channel.as_mut_unchecked();
            let handle = &mut handle_client.handlers[handle_index];

            debug_assert_eq!(handle.position % 4096, 0);

            // 推送缓冲区到向量缓冲区中
            handle.push_buffer(buf);

            // 需要刷新这唤醒
            if handle.total_len > write_channel.suggest_flush_size {
                write_channel.flush_quene.push(handle_index);
                write_channel.wake_write_executer();
            }
        }
    }
}

/// 对首个块拷贝到4K对齐的地址
pub async fn align_body_stream(
    part_response: Vec<u8>,
    body_start: usize,
    mem_pool: &mut MemPool,
) -> Vec<u8> {
    let new_page = mem_pool.new_buffer();
}

///
pub async fn first_stream<St>(url: &Uri, socket: impl FnMut(Uri) -> St) -> (St, Vec<u8>, Uri)
where
    St: AsyncReadExt + AsyncWriteExt,
{
    todo!()
}
