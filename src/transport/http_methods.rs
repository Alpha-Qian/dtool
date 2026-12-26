//! HTTP/1.1 底层客户端原语：请求构造、响应头探测、两阶段重定向循环与首包对齐裁剪。

use std::cell::UnsafeCell;
use std::io::{self, Write as _};

use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use http::{HeaderName, HeaderValue, Uri};
use httparse::{EMPTY_HEADER, Header, Response as RawResponse, Status};
use smallvec::SmallVec;
use thiserror::Error;

use crate::page_alloc::MemPool;
use crate::transport::cookie_interface::CookieJar;
use crate::write_client::handle_client::{HandleClient, WriteChannel, push_buffer_and_maybe_wake};

/// 单次响应最多解析的头部条目数
pub const MAX_HEADERS: usize = 64;
const READ_CHUNK: usize = 8 * 1024;
const MAX_HEAD_SIZE: usize = 64 * 1024;
/// 默认 User-Agent 标识
pub const DEFAULT_USER_AGENT: &str = concat!("dtool/", env!("CARGO_PKG_VERSION"));

// ───────────────────────── 错误类型 ─────────────────────────

/// HTTP/1.1 传输与协议解析错误。
#[derive(Debug, Error)]
pub enum H1Error {
    #[error("网络 I/O 错误: {0}")]
    Io(#[from] io::Error),
    #[error("HTTP/1.1 报文解析错误: {0}")]
    Parse(#[from] httparse::Error),
    #[error("无效的 URL（缺少主机名或格式非法）")]
    InvalidUrl,
    #[error("HTTP 响应格式非法: {0}")]
    BadResponse(&'static str),
    #[error("HTTP 响应头超出最大限制 ({MAX_HEAD_SIZE} 字节)")]
    HeadTooLarge,
    #[error("超过最大重定向次数限制 ({0})")]
    MaxRedirect(usize),
}

/// 提取 URL 中的主机名与端口（http 默认 80，https 默认 443）。
pub fn uri_host_and_port(url: &Uri) -> Result<(&str, u16), H1Error> {
    let host = url.host().ok_or(H1Error::InvalidUrl)?;
    let port = match url.port_u16() {
        Some(p) => p,
        None => match url.scheme_str() {
            Some(s) if s.eq_ignore_ascii_case("https") => 443,
            _ => 80,
        },
    };
    Ok((host, port))
}

/// 判断两个 URI 是否属于同源（scheme、host 忽略大小写一致且端口相同）。
pub(crate) fn is_same_origin(a: &Uri, b: &Uri) -> bool {
    let scheme_a = a.scheme_str().unwrap_or("http");
    let scheme_b = b.scheme_str().unwrap_or("http");
    if !scheme_a.eq_ignore_ascii_case(scheme_b) {
        return false;
    }
    let (Ok((host_a, port_a)), Ok((host_b, port_b))) = (uri_host_and_port(a), uri_host_and_port(b))
    else {
        return false;
    };
    port_a == port_b && host_a.eq_ignore_ascii_case(host_b)
}

// ───────────────────────── 请求 ─────────────────────────

/// 向请求缓冲区追加一行 `name: value\r\n`。
pub(crate) fn put_header(buf: &mut Vec<u8>, name: &HeaderName, value: &HeaderValue) {
    let n = name.as_str().as_bytes();
    let v = value.as_bytes();

    buf.reserve(n.len() + v.len() + 4);
    buf.extend_from_slice(n);
    buf.extend_from_slice(b": ");
    buf.extend_from_slice(v);
    buf.extend_from_slice(b"\r\n");
}

/// 构造 HTTP/1.1 GET 请求报文（内置协议头强制覆盖：`Host`、`Connection`/逐跳头、非空 `CookieJar` 的 `Cookie` 及显式配置的 `default_user_agent`）。
pub(crate) fn build_request_with_cookies<C: CookieJar>(
    url: &Uri,
    extra_headers: &[(HeaderName, HeaderValue)],
    cookie_jar: Option<&C>,
    default_user_agent: Option<&str>,
) -> Result<Vec<u8>, H1Error> {
    let authority = url.authority().ok_or(H1Error::InvalidUrl)?;
    let path = url.path_and_query().map_or("/", |p| p.as_str());

    if let Some(ua) = default_user_agent
        && ua.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
    {
        return Err(H1Error::BadResponse("User-Agent 包含非法控制字符"));
    }

    let jar_cookie = if let Some(jar) = cookie_jar {
        let mut cookie_buf = Vec::new();
        let written = jar.get_cookie(url, &mut cookie_buf)?;
        if written > 0 {
            if cookie_buf
                .iter()
                .any(|&b| b == b'\r' || b == b'\n' || b == 0)
            {
                return Err(H1Error::BadResponse("Cookie 包含非法换行控制字符"));
            }
            Some(cookie_buf)
        } else {
            None
        }
    } else {
        None
    };

    let mut req = Vec::with_capacity(256);
    // `Host` 与 `Connection: keep-alive` 为协议内置头，始终强制覆盖自定义头
    write!(
        req,
        "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: keep-alive\r\n",
        authority.as_str()
    )?;

    let has_explicit_ua = default_user_agent.is_some();
    let has_jar_cookie = jar_cookie.is_some();
    let mut has_custom_ua = false;

    for (name, value) in extra_headers {
        let n = name.as_str();
        // 强制覆盖并剥离 `Host` 与逐跳连接头，避免重复或破坏 HTTP/1.1 连接语义
        if n.eq_ignore_ascii_case("host")
            || n.eq_ignore_ascii_case("connection")
            || n.eq_ignore_ascii_case("keep-alive")
            || n.eq_ignore_ascii_case("proxy-connection")
            || n.eq_ignore_ascii_case("transfer-encoding")
            || n.eq_ignore_ascii_case("upgrade")
            || n.eq_ignore_ascii_case("te")
        {
            continue;
        }
        if *name == http::header::USER_AGENT {
            if has_explicit_ua {
                continue;
            }
            has_custom_ua = true;
        }
        if *name == http::header::COOKIE && has_jar_cookie {
            continue;
        }
        put_header(&mut req, name, value);
    }

    if let Some(ua) = default_user_agent {
        write!(req, "User-Agent: {ua}\r\n")?;
    } else if !has_custom_ua {
        write!(req, "User-Agent: {DEFAULT_USER_AGENT}\r\n")?;
    }

    if let Some(cookie_buf) = jar_cookie {
        req.extend_from_slice(b"Cookie: ");
        req.extend_from_slice(&cookie_buf);
        req.extend_from_slice(b"\r\n");
    }

    req.extend_from_slice(b"\r\n");
    Ok(req)
}

/// 构造不带 Cookie 注入的简易 HTTP/1.1 GET 请求报文。
pub fn build_request(
    url: &Uri,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Result<Vec<u8>, H1Error> {
    build_request_with_cookies::<crate::transport::cookie_interface::NoopCookie>(
        url,
        extra_headers,
        None,
        None,
    )
}

/// 向流发送 GET 请求。
pub async fn send_request_with_cookies<St, C>(
    stream: &mut St,
    url: &Uri,
    extra: &[(HeaderName, HeaderValue)],
    cookie_jar: Option<&C>,
    default_user_agent: Option<&str>,
) -> Result<(), H1Error>
where
    St: AsyncWrite + Unpin,
    C: CookieJar,
{
    let req = build_request_with_cookies(url, extra, cookie_jar, default_user_agent)?;
    let BufResult(res, _req) = stream.write_all(req).await;
    res?;
    Ok(())
}

/// 向流发送不带 Cookie 注入的 GET 请求。
pub async fn send_request<St>(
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

/// 同步探测缓冲区中是否已包含完整 HTTP 响应头，避免将 `[EMPTY_HEADER; MAX_HEADERS]`
/// 纳入 `read_head` 异步状态机帧。
#[inline(never)]
fn try_parse_head_len(buf: &[u8]) -> Result<Option<usize>, H1Error> {
    let mut probe = [EMPTY_HEADER; MAX_HEADERS];
    let mut resp = RawResponse::new(&mut probe);
    match resp.parse(buf)? {
        Status::Complete(head_len) => Ok(Some(head_len)),
        Status::Partial if buf.len() > MAX_HEAD_SIZE => Err(H1Error::HeadTooLarge),
        Status::Partial => Ok(None),
    }
}

/// 持续向 `buf` 末尾追加读取直到响应头完整，返回头部长度（`\r\n\r\n` 之后的位置）。
/// 多读到的响应体前缀字节留在 `buf[head_len..]`。
///
/// 注意：在 `compio 0.19` 中，`AsyncRead::read` 会从缓冲区索引 0 覆盖写入，
/// 因此此处必须调用 [`AsyncReadExt::append`] 向 `len..capacity` 剩余容量追加写入。
pub(crate) async fn read_head<St>(stream: &mut St, buf: &mut Vec<u8>) -> Result<usize, H1Error>
where
    St: AsyncRead + Unpin,
{
    loop {
        // 先探测缓冲区内已有字节（兼容 `1xx` 临时响应与正式响应头合并在同一 TCP 包中到达的场景）
        if !buf.is_empty()
            && let Some(head_len) = try_parse_head_len(buf)?
        {
            return Ok(head_len);
        }

        if buf.capacity() - buf.len() < 1024 {
            buf.reserve(READ_CHUNK);
        }
        let BufResult(res, b) = stream.append(std::mem::take(buf)).await;
        *buf = b; // 无论成功或失败都先收回缓冲区所有权，防止池化内存泄漏
        let n = res?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
    }
}

// ───────────────────────── 重定向 ─────────────────────────

/// 解析 `Location` 响应头：支持绝对 URL、`//authority/path`、`/abs/path` 与相对路径。
pub(crate) fn resolve_location(base: &Uri, value: &[u8]) -> Result<Uri, H1Error> {
    let raw = std::str::from_utf8(value)
        .map_err(|_| H1Error::BadResponse("Location 不是合法 UTF-8"))?
        .trim();
    if raw.is_empty() {
        return Err(H1Error::BadResponse("Location 为空"));
    }

    // 1. 协议相对 URL："//cdn.example.com/file"
    if let Some(rest) = raw.strip_prefix("//") {
        let scheme = base.scheme_str().unwrap_or("http");
        return format!("{scheme}://{rest}")
            .parse::<Uri>()
            .map_err(|_| H1Error::BadResponse("协议相对 Location 格式非法"));
    }

    // 2. 尝试直接解析为完整 URL（含 scheme）
    if let Ok(loc) = raw.parse::<Uri>()
        && loc.scheme().is_some()
    {
        return Ok(loc);
    }

    // 3. 站点根相对路径 "/path?query" 或当前目录相对路径 "sub/file"
    let mut parts = base.clone().into_parts();
    let new_pq = if raw.starts_with('/') {
        raw.to_string()
    } else {
        let base_path = base.path();
        let dir = match base_path.rfind('/') {
            Some(idx) => &base_path[..=idx],
            None => "/",
        };
        format!("{dir}{raw}")
    };
    parts.path_and_query = Some(
        new_pq
            .parse()
            .map_err(|_| H1Error::BadResponse("相对 Location 路径非法"))?,
    );
    Uri::from_parts(parts).map_err(|_| H1Error::BadResponse("无法拼接重定向 URL"))
}

enum RedirectProbe {
    Skip1xx,
    Done(Option<(Uri, bool)>),
}

/// 同步解析阶段一响应头（提取 Cookie 并判断是否重定向），避免将 `[EMPTY_HEADER; MAX_HEADERS]`
/// 纳入 `redirect_loop_with_cookies` 异步状态机帧。
#[inline(never)]
fn inspect_redirect_head<C: CookieJar>(
    url: &Uri,
    head_bytes: &[u8],
    cookie_jar: &UnsafeCell<C>,
) -> Result<RedirectProbe, H1Error> {
    let mut probe = [EMPTY_HEADER; MAX_HEADERS];
    let mut resp = RawResponse::new(&mut probe);

    if let Status::Partial = resp.parse(head_bytes)? {
        return Err(H1Error::BadResponse("已完整读取的响应头再次解析为 Partial"));
    }

    let code = resp
        .code
        .ok_or(H1Error::BadResponse("响应缺少状态码"))?;

    if (100..200).contains(&code) && code != 101 {
        return Ok(RedirectProbe::Skip1xx);
    }

    // 同步保存当前响应下发的所有 Set-Cookie（单条畸形或跨域 Cookie 忽略以免阻塞正常下载）
    {
        // SAFETY: 单线程同步写入 CookieJar，不跨越 `.await`。
        let jar = unsafe { &mut *cookie_jar.get() };
        for h in resp.headers.iter() {
            if h.name.eq_ignore_ascii_case("set-cookie") {
                let _ = jar.set_cookie(url, h.value);
            }
        }
    }

    // 301 / 308 为永久重定向，302 / 303 / 307 为临时重定向
    let next_hop = if matches!(code, 301 | 302 | 303 | 307 | 308) {
        let loc = resp
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("location"))
            .ok_or(H1Error::BadResponse("重定向响应缺少 Location 头"))?;
        let next_uri = resolve_location(url, loc.value)?;
        Some((next_uri, matches!(code, 301 | 308)))
    } else {
        None
    };

    Ok(RedirectProbe::Done(next_hop))
}

/// 两阶段重定向循环，返回 `(最终会话 URL, 最后永久重定向 URL, 最终流, 解析好的响应, 响应体起始偏移)`。
///
/// - 阶段一在循环中用局部 `probe` 探测重定向并产出拥有的 `Uri`，规避借用跨迭代冲突；
/// - 每一跳都会将 `Set-Cookie` 写入 `cookie_jar` 并在下一跳携带匹配的 `Cookie`；
/// - 遇到 `301` / `308` 永久重定向时同步更新 `persistent_url`，`302` / `303` / `307` 仅更新 `final_url`；
/// - 阶段二对最终 `buffer` 执行一次解析，将借用返回给调用方。
#[allow(clippy::too_many_arguments)]
pub async fn redirect_loop_with_cookies<'head, 'buf, St, C, E>(
    mut url: Uri,
    mut dial: impl AsyncFnMut(Uri) -> Result<St, E>,
    send_headers: &[(HeaderName, HeaderValue)],
    cookie_jar: &UnsafeCell<C>,
    default_user_agent: Option<&str>,
    headers: &'head mut [Header<'buf>],
    buffer: &'buf mut Vec<u8>,
    max_redirect: usize,
) -> Result<(Uri, Uri, St, RawResponse<'head, 'buf>, usize), Result<H1Error, E>>
where
    St: AsyncRead + AsyncWrite + Unpin,
    C: CookieJar,
{
    let initial_url = url.clone();
    let mut persistent_url = url.clone();
    let mut redirected = 0usize;
    let mut crossed_origin = false;

    // ---------- 阶段一：循环探测 ----------
    let (stream, head_len) = loop {
        let mut stream = dial(url.clone()).await.map_err(Err)?;

        // 同步从 CookieJar 构造请求报文，确保绝不跨越 `.await` 持有 `UnsafeCell` 借用；
        // 发生跨域重定向后自动剥离敏感鉴权头（Authorization / Proxy-Authorization / Cookie / Host）
        let req = {
            let filtered: SmallVec<[(HeaderName, HeaderValue); 8]>;
            let effective_headers: &[(HeaderName, HeaderValue)] = if crossed_origin {
                filtered = send_headers
                    .iter()
                    .filter(|(name, _)| {
                        *name != http::header::AUTHORIZATION
                            && *name != http::header::PROXY_AUTHORIZATION
                            && *name != http::header::COOKIE
                            && *name != http::header::HOST
                    })
                    .cloned()
                    .collect();
                &filtered
            } else {
                send_headers
            };
            // SAFETY: 单线程同步借用 CookieJar 生成请求字节，块结束立即释放。
            let jar = unsafe { &*cookie_jar.get() };
            build_request_with_cookies(&url, effective_headers, Some(jar), default_user_agent)
                .map_err(Ok)?
        };
        let BufResult(write_res, _req) = stream.write_all(req).await;
        write_res.map_err(|e| Ok(H1Error::Io(e)))?;

        buffer.clear();
        // 跳过 100 Continue / 103 Early Hints 等 1xx 临时响应头（101 除外）
        let (head_len, next) = loop {
            let head_len = read_head(&mut stream, buffer).await.map_err(Ok)?;
            match inspect_redirect_head(&url, &buffer[..head_len], cookie_jar).map_err(Ok)? {
                RedirectProbe::Skip1xx => {
                    buffer.drain(..head_len);
                    continue;
                }
                RedirectProbe::Done(next_hop) => break (head_len, next_hop),
            }
        };

        match next {
            Some((next_url, is_permanent)) => {
                redirected += 1;
                if redirected > max_redirect {
                    return Err(Ok(H1Error::MaxRedirect(max_redirect)));
                }
                if !is_same_origin(&initial_url, &next_url) {
                    crossed_origin = true;
                }
                if is_permanent {
                    persistent_url = next_url.clone();
                }
                url = next_url;
            }
            None => break (stream, head_len),
        }
    };

    // ---------- 阶段二：只解析一次，将零拷贝借用返回给调用方 ----------
    let buf: &'buf [u8] = buffer;
    let mut resp = RawResponse::new(headers);
    resp.parse(&buf[..head_len]).map_err(|e| Ok(e.into()))?;

    Ok((url, persistent_url, stream, resp, head_len))
}

/// 兼容简化版两阶段重定向循环（不携带 CookieJar）。
pub async fn redirect_loop<'head, 'buf, St>(
    url: Uri,
    dns_socket: impl AsyncFnMut(Uri) -> Result<St, io::Error>,
    send_headers: &[(HeaderName, HeaderValue)],
    headers: &'head mut [Header<'buf>],
    buffer: &'buf mut Vec<u8>,
    max_redirect: usize,
) -> Result<(Uri, St, RawResponse<'head, 'buf>, usize), H1Error>
where
    St: AsyncRead + AsyncWrite + Unpin,
{
    let noop = UnsafeCell::new(crate::transport::cookie_interface::NoopCookie);
    let (final_url, _persistent_url, stream, resp, head_len) = redirect_loop_with_cookies(
        url,
        dns_socket,
        send_headers,
        &noop,
        None,
        headers,
        buffer,
        max_redirect,
    )
    .await
    .map_err(|e| match e {
        Ok(h1) => h1,
        Err(io_err) => H1Error::Io(io_err),
    })?;
    Ok((final_url, stream, resp, head_len))
}

// ───────────────────────── 响应体裁剪与对齐 ─────────────────────────

/// 删除响应头前缀，将残余响应体搬移至新池化缓冲区并立即回收原头部缓冲区。
pub fn delete_response_head(
    mem_pool: &mut MemPool,
    body_start: usize,
    response: Vec<u8>,
) -> Vec<u8> {
    let mut body = mem_pool.new_buffer();
    if body_start < response.len() {
        body.extend_from_slice(&response[body_start..]);
    }
    mem_pool.recycle_buffer(response);
    body
}

/// 将首包响应体前缀拷贝至新的池化对齐缓冲区（同步完成并回收原缓冲）。
pub fn align_body_stream(
    part_response: Vec<u8>,
    body_start: usize,
    mem_pool: &mut MemPool,
) -> Vec<u8> {
    delete_response_head(mem_pool, body_start, part_response)
}

/// 持续从流中读取满块缓冲区并推送至集中写入句柄，直至流结束（EOF）。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 运行时中调用，且无其他跨 `.await` 持有的 `UnsafeCell` 可变借用。
pub async unsafe fn read_stream_aligned<St>(
    mem_pool: &UnsafeCell<MemPool>,
    stream: &mut St,
    handle_index: usize,
    handle_client: &UnsafeCell<HandleClient>,
    write_channel: &UnsafeCell<WriteChannel>,
) -> io::Result<u64>
where
    St: AsyncRead + Unpin,
{
    let mut total_read = 0u64;
    loop {
        let mut buf = {
            // SAFETY: 单线程同步从池中取出空缓冲区。
            unsafe { (&mut *mem_pool.get()).new_buffer() }
        };

        // 持续追加直至填满单个池化页（4KB 整数倍）或到达 EOF
        while buf.len() < buf.capacity() {
            let BufResult(res, b) = stream.append(buf).await;
            buf = b;
            match res {
                Ok(0) => {
                    total_read += buf.len() as u64;
                    if !buf.is_empty() {
                        // SAFETY: 单线程同步推入尾块并释放借用。
                        unsafe {
                            push_buffer_and_maybe_wake(
                                handle_client,
                                write_channel,
                                mem_pool,
                                handle_index,
                                buf,
                            )?;
                        }
                    } else {
                        // SAFETY: 单线程同步归还空缓冲。
                        unsafe { (&mut *mem_pool.get()).recycle_buffer(buf) };
                    }
                    return Ok(total_read);
                }
                Ok(_) => {}
                Err(e) => {
                    // 错误路径先归还缓冲区再返回错误
                    // SAFETY: 单线程同步归还。
                    unsafe { (&mut *mem_pool.get()).recycle_buffer(buf) };
                    return Err(e);
                }
            }
        }

        total_read += buf.len() as u64;
        // SAFETY: 单线程同步将满页缓冲区推入写入句柄并在超阈值时唤醒写盘协程。
        unsafe {
            push_buffer_and_maybe_wake(handle_client, write_channel, mem_pool, handle_index, buf)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_location_variants() {
        let base: Uri = "http://example.com:8080/a/b/file.bin".parse().unwrap();
        assert_eq!(
            resolve_location(&base, b"http://cdn.test/x.bin")
                .unwrap()
                .to_string(),
            "http://cdn.test/x.bin"
        );
        assert_eq!(
            resolve_location(&base, b"//cdn.test/y.bin")
                .unwrap()
                .to_string(),
            "http://cdn.test/y.bin"
        );
        assert_eq!(
            resolve_location(&base, b"/root/z.bin?k=1")
                .unwrap()
                .to_string(),
            "http://example.com:8080/root/z.bin?k=1"
        );
        assert_eq!(
            resolve_location(&base, b"next.bin").unwrap().to_string(),
            "http://example.com:8080/a/b/next.bin"
        );
    }

    #[test]
    fn build_request_enforces_builtin_overrides_and_rejects_control_chars() {
        let u1: Uri = "http://example.com:8080/a".parse().unwrap();
        let u2: Uri = "http://EXAMPLE.COM:8080/b".parse().unwrap();
        let u3: Uri = "http://cdn.example.com/b".parse().unwrap();
        assert!(is_same_origin(&u1, &u2));
        assert!(!is_same_origin(&u1, &u3));

        // 1. 内置 Host 与 Connection/逐跳头必须强制覆盖自定义头；未配置 default_user_agent 时允许自定义 UA；
        //    无 CookieJar 值时保留自定义 Cookie
        let custom = vec![
            (http::header::HOST, HeaderValue::from_static("evil.example.com")),
            (http::header::CONNECTION, HeaderValue::from_static("close")),
            (http::header::TRANSFER_ENCODING, HeaderValue::from_static("chunked")),
            (http::header::USER_AGENT, HeaderValue::from_static("CustomUA/1.0")),
            (http::header::COOKIE, HeaderValue::from_static("custom=1")),
            (HeaderName::from_static("x-custom"), HeaderValue::from_static("ok")),
        ];
        let raw = build_request(&u1, &custom).unwrap();
        let text = String::from_utf8(raw).unwrap();
        let host_lines: Vec<&str> = text
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("host:"))
            .collect();
        assert_eq!(host_lines, vec!["Host: example.com:8080"]);
        let conn_lines: Vec<&str> = text
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("connection:"))
            .collect();
        assert_eq!(conn_lines, vec!["Connection: keep-alive"]);
        assert!(!text.to_ascii_lowercase().contains("transfer-encoding:"));
        assert!(text.contains("user-agent: CustomUA/1.0\r\n"));
        assert!(text.contains("cookie: custom=1\r\n"));
        assert!(text.contains("x-custom: ok\r\n"));

        // 2. 显式配置 default_user_agent 且 CookieJar 有值时，必须强制覆盖自定义 UA 与 Cookie
        let mut jar = crate::transport::cookie_interface::MemoryCookieJar::new();
        jar.set_cookie(&u1, b"session=from-jar; Path=/").unwrap();
        let raw_override =
            build_request_with_cookies(&u1, &custom, Some(&jar), Some("ExplicitUA/2.0")).unwrap();
        let text_override = String::from_utf8(raw_override).unwrap();
        let ua_lines: Vec<&str> = text_override
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("user-agent:"))
            .collect();
        assert_eq!(ua_lines, vec!["User-Agent: ExplicitUA/2.0"]);
        let cookie_lines: Vec<&str> = text_override
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("cookie:"))
            .collect();
        assert_eq!(cookie_lines, vec!["Cookie: session=from-jar"]);

        // 3. 含 CRLF 或 NUL 的 User-Agent 必须拒绝以防止请求头注入
        let err = build_request_with_cookies::<crate::transport::cookie_interface::NoopCookie>(
            &u1,
            &[],
            None,
            Some("evil\r\nX-Injected: 1"),
        )
        .unwrap_err();
        assert!(matches!(err, H1Error::BadResponse(_)));
    }
}
