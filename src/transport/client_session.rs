//! 统一多协议会话池、静态分发后台协议驱动与跨协议重定向协调层。
//!
//! 职责单一：
//! - 将 HTTP/1.1（单流 + Keep-Alive 复用）、自研 HTTP/2（单连接多流复用 + 并发上限自动扩容）
//!   与 `quiche` HTTP/3（单 QUIC 连接多流复用 + 流信用不足自动扩容）收敛为统一的请求/响应交换接口；
//! - 通过 [`DriverChannel`] + [`run_protocol_drivers`] 在单任务作用域内使用静态分发 [`EitherFuture`]
//!   并发驱动所有 H2/H3 连接协程，**零 `spawn`、零 `dyn Future`**；
//! - 统一处理跨协议多跳重定向（`301`/`302`/`303`/`307`/`308`）、`CookieJar` 读写、
//!   跨域敏感头剥离（`Authorization` / `Proxy-Authorization` / `Cookie` / `Host`）、`1xx` 跳过，
//!   以及 `HttpVersionPref::Http3` 建连失败时的平滑 TCP/TLS 回退。

use std::cell::{RefCell, UnsafeCell};
use std::pin::pin;
use std::task::{Poll, Waker};
use std::time::Duration;

use compio::buf::BufResult;
use compio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use futures::future::{Either, select};
use futures::stream::{FuturesUnordered, StreamExt};
use http::{HeaderName, HeaderValue, Uri};
use httparse::{EMPTY_HEADER, Header, Response as RawResponse, Status};
use smallvec::SmallVec;

use crate::download::error::{DownloadError, TransportError};
use crate::download::interface::ErrorHook;
use crate::page_alloc::MemPool;
use crate::transport::cookie_interface::CookieJar;
use crate::transport::h2::{
    H2ClientHandle, H2Config, H2DriverInit, H2Error, H2ResponseStream, drive_h2_connection,
};
use crate::transport::h3::{
    H3ClientHandle, H3Config, H3DriverInit, H3Error, H3ResponseStream, drive_h3_connection,
};
use crate::transport::http_methods::{
    H1Error, MAX_HEADERS, build_request_with_cookies, is_same_origin, read_head, resolve_location,
    uri_host_and_port,
};
use crate::transport::interface::{
    DNS, HttpVersion, HttpVersionPref, NegotiatedTransport, TransportProvider,
};
use crate::transport::prase_headers::ResponseMeta;
use crate::transport::tls::TlsConfig;
use crate::utils::future::EitherFuture;

/// 单任务 DNS 缓存上限（防止极端重定向链无限增长）
const MAX_DNS_CACHE_ENTRIES: usize = 32;

/// 单任务 DNS 缓存条目列表 `(host_lower, port, addrs)`。
pub(crate) type DnsCache = Vec<(String, u16, Vec<std::net::SocketAddr>)>;

/// 连接池同源键（scheme 忽略大小写 + host 忽略大小写 + 规范端口）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct OriginKey {
    pub(crate) scheme: String,
    pub(crate) host_lower: String,
    pub(crate) port: u16,
}

impl OriginKey {
    pub(crate) fn from_uri(uri: &Uri) -> Result<Self, H1Error> {
        let (host, port) = uri_host_and_port(uri)?;
        let scheme = uri.scheme_str().unwrap_or("http").to_ascii_lowercase();
        Ok(Self {
            scheme,
            host_lower: host.to_ascii_lowercase(),
            port,
        })
    }
}

/// 向任务级协议驱动协程提交新 H2 / H3 连接驱动的静态初始化指令（零 `dyn Future`）。
pub(crate) enum DriverSpawn<R, W> {
    H2(H2DriverInit<R, W>),
    H3(H3DriverInit),
}

/// 单任务内用于将新建 H2 / H3 驱动注入 [`run_protocol_drivers`] 的同步通道。
pub(crate) struct DriverChannel<R, W> {
    pending: Vec<DriverSpawn<R, W>>,
    waker: Option<Waker>,
    shutdown: bool,
}

impl<R, W> Default for DriverChannel<R, W> {
    fn default() -> Self {
        Self::new()
    }
}

impl<R, W> DriverChannel<R, W> {
    pub(crate) fn new() -> Self {
        Self {
            pending: Vec::new(),
            waker: None,
            shutdown: false,
        }
    }

    pub(crate) fn push(&mut self, spawn: DriverSpawn<R, W>) {
        self.pending.push(spawn);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }

    pub(crate) fn request_shutdown(&mut self) {
        self.shutdown = true;
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }
}

async fn wait_driver_channel_event<R, W>(channel: &UnsafeCell<DriverChannel<R, W>>) {
    std::future::poll_fn(|cx| {
        // SAFETY: 单线程同步检查通道待启动驱动队列与关闭标志，返回前释放借用。
        let ch = unsafe { &mut *channel.get() };
        if !ch.pending.is_empty() || ch.shutdown {
            return Poll::Ready(());
        }
        ch.waker = Some(cx.waker().clone());
        Poll::Pending
    })
    .await;
}

#[inline(never)]
fn push_protocol_driver<R, W, F1, F2>(
    active: &FuturesUnordered<EitherFuture<F1, F2>>,
    spawn: DriverSpawn<R, W>,
    make_h2: impl FnOnce(H2DriverInit<R, W>) -> F1,
    make_h3: impl FnOnce(H3DriverInit) -> F2,
) {
    match spawn {
        DriverSpawn::H2(init) => active.push(EitherFuture::First(make_h2(init))),
        DriverSpawn::H3(init) => active.push(EitherFuture::Second(make_h3(init))),
    }
}

/// 单任务级 H2 / H3 协议驱动汇总协程（通过 [`EitherFuture`] 静态分发，零 `spawn`、零 `dyn Future`）。
///
/// 由 `execute_download_task` 外层的 [`crate::utils::future::JoinWithCleanup`] 与下载逻辑并发轮询；
/// 当任务结束、出错或被外部取消时自动通知关闭所有 H2/H3 会话并等待驱动优雅退出。
pub(crate) async fn run_protocol_drivers<R, W>(channel: &UnsafeCell<DriverChannel<R, W>>)
where
    R: AsyncRead + Unpin + 'static,
    W: AsyncWrite + Unpin + 'static,
{
    let mut active = FuturesUnordered::new();

    loop {
        let (spawns, shutdown) = {
            // SAFETY: 单线程同步取出待启动驱动包，块结束释放借用。
            let ch = unsafe { &mut *channel.get() };
            (std::mem::take(&mut ch.pending), ch.shutdown)
        };

        for sp in spawns {
            push_protocol_driver(&active, sp, drive_h2_connection, drive_h3_connection);
        }

        if active.is_empty() {
            if shutdown {
                return;
            }
            wait_driver_channel_event(channel).await;
            continue;
        }

        if shutdown {
            // 已经收到任务结束/关闭信号：限短超时排空已通知关闭的驱动集合，避免半开僵死连接无限阻塞任务收尾
            let _ = compio::time::timeout(Duration::from_secs(2), async {
                while active.next().await.is_some() {}
            })
            .await;
            return;
        }

        let wait_evt = pin!(wait_driver_channel_event(channel));
        match select(active.next(), wait_evt).await {
            Either::Left((_done, _)) => {}
            Either::Right(((), pending_next)) => {
                // `pending_next` 仅借用 `active`，释放它不会取消集合中任何正在运行的驱动 Future
                drop(pending_next);
            }
        }
    }
}

/// 单任务级多协议连接复用池（维护同源 H2/H3 多路复用会话与 H1 Keep-Alive 空闲流）。
pub(crate) struct TaskSessions<H1St> {
    h2_pool: Vec<(OriginKey, H2ClientHandle)>,
    h3_pool: Vec<(OriginKey, H3ClientHandle)>,
    h1_idle: Vec<(OriginKey, H1St)>,
    /// 若本任务在某 Origin 上尝试 HTTP/3 失败并已回退，记住之以避免后续每个分段重复尝试无响应的 UDP 端口
    h3_fallback_origins: Vec<OriginKey>,
}

impl<H1St> Default for TaskSessions<H1St> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H1St> TaskSessions<H1St> {
    pub(crate) fn new() -> Self {
        Self {
            h2_pool: Vec::new(),
            h3_pool: Vec::new(),
            h1_idle: Vec::new(),
            h3_fallback_origins: Vec::new(),
        }
    }

    pub(crate) fn find_h2(&mut self, origin: &OriginKey) -> Option<H2ClientHandle> {
        // 仅清理驱动已真正退出的句柄，保留处于 GOAWAY 排空期的句柄以便 `shutdown_all` 仍能通知其退出
        self.h2_pool.retain(|(_, h)| !h.is_driver_exited());
        self.h2_pool
            .iter()
            .find(|(o, h)| o == origin && h.can_open_stream())
            .map(|(_, h)| h.clone())
    }

    pub(crate) fn register_h2(&mut self, origin: OriginKey, handle: H2ClientHandle) {
        self.h2_pool.retain(|(_, h)| !h.is_driver_exited());
        self.h2_pool.push((origin, handle));
    }

    pub(crate) fn find_h3(&mut self, origin: &OriginKey) -> Option<H3ClientHandle> {
        // 仅清理驱动已真正退出的句柄，保留处于 GOAWAY 排空期的句柄以便 `shutdown_all` 仍能通知其退出
        self.h3_pool.retain(|(_, h)| !h.is_driver_exited());
        self.h3_pool
            .iter()
            .find(|(o, h)| o == origin && h.can_open_stream())
            .map(|(_, h)| h.clone())
    }

    pub(crate) fn register_h3(&mut self, origin: OriginKey, handle: H3ClientHandle) {
        self.h3_pool.retain(|(_, h)| !h.is_driver_exited());
        self.h3_pool.push((origin, handle));
    }

    pub(crate) fn mark_h3_fallback(&mut self, origin: OriginKey) {
        if !self.h3_fallback_origins.contains(&origin) {
            self.h3_fallback_origins.push(origin);
        }
    }

    pub(crate) fn is_h3_fallen_back(&self, origin: &OriginKey) -> bool {
        self.h3_fallback_origins.contains(origin)
    }

    pub(crate) fn take_idle_h1(&mut self, origin: &OriginKey) -> Option<H1St> {
        let pos = self.h1_idle.iter().position(|(o, _)| o == origin)?;
        Some(self.h1_idle.swap_remove(pos).1)
    }

    pub(crate) fn put_idle_h1(&mut self, origin: OriginKey, stream: H1St) {
        if self.h1_idle.len() < 16 {
            self.h1_idle.push((origin, stream));
        }
    }

    /// 通知所有活跃 H2/H3 会话优雅关闭，并释放空闲 H1 连接。
    pub(crate) fn shutdown_all(&mut self) {
        for (_, h) in self.h2_pool.drain(..) {
            h.request_shutdown();
        }
        for (_, h) in self.h3_pool.drain(..) {
            h.request_shutdown();
        }
        self.h1_idle.clear();
    }
}

/// 协议无关的拥有式 HTTP 响应头（统一适配 HTTP/1.1、HTTP/2、HTTP/3，复用 [`ResponseMeta`] 与 [`crate::DefaultHeaderStrategy`]）。
#[derive(Debug, Clone)]
pub(crate) struct OwnedResponseHead {
    pub(crate) version: HttpVersion,
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, Vec<u8>)>,
}

impl OwnedResponseHead {
    /// 零分配（栈上 SmallVec）构造临时 `httparse::Header` 切片，供 `HeaderStrategy` 与 `ResponseMeta` 统一校验。
    pub(crate) fn as_raw_headers(&self) -> SmallVec<[Header<'_>; 32]> {
        self.headers
            .iter()
            .map(|(k, v)| Header {
                name: k.as_str(),
                value: v.as_slice(),
            })
            .collect()
    }
}

/// 统一多协议响应体流枚举。
pub(crate) enum ExchangeBody<H1St> {
    /// HTTP/1.1 响应体流（保留双缓冲向量化接收、原地 `ChunkedDecoder` 与 Keep-Alive 复用）
    H1 {
        stream: H1St,
        head_buf: Vec<u8>,
        head_len: usize,
        connection_close: bool,
        origin: OriginKey,
    },
    /// 自研 HTTP/2 多路复用响应体流
    H2(H2ResponseStream),
    /// 基于 `quiche` 的 HTTP/3 多路复用响应体流
    H3(H3ResponseStream),
}

/// 单次带多跳重定向 HTTP 交换的完整结果。
pub(crate) struct ExchangeResult<H1St> {
    pub(crate) final_url: Uri,
    pub(crate) persistent_url: Uri,
    pub(crate) head: OwnedResponseHead,
    pub(crate) body: ExchangeBody<H1St>,
}

/// 传入统一交换层的只读/同步共享依赖集合。
pub(crate) struct SessionContext<'a, C, D, T: TransportProvider, E> {
    pub(crate) dns: &'a D,
    pub(crate) transport: &'a T,
    pub(crate) cookie_jar: &'a UnsafeCell<C>,
    pub(crate) mem_pool: &'a UnsafeCell<MemPool>,
    pub(crate) dns_cache: &'a UnsafeCell<DnsCache>,
    pub(crate) sessions: &'a UnsafeCell<TaskSessions<T::H1Stream>>,
    pub(crate) drivers: &'a UnsafeCell<DriverChannel<T::H2Read, T::H2Write>>,
    pub(crate) error_hook: &'a RefCell<E>,
    pub(crate) http_version: HttpVersionPref,
    pub(crate) tls_config: &'a TlsConfig,
    pub(crate) h2_config: H2Config,
    pub(crate) h3_config: H3Config,
    pub(crate) user_agent: Option<&'a str>,
    pub(crate) max_redirects: usize,
}

/// 解析目标主机（带单任务 DNS 缓存）。
async fn resolve_with_cache<C, D, T, E>(
    ctx: &SessionContext<'_, C, D, T, E>,
    uri: &Uri,
) -> Result<(Vec<std::net::SocketAddr>, bool), DownloadError>
where
    D: DNS,
    T: TransportProvider,
{
    let (host, port) = uri_host_and_port(uri)?;
    let cached = {
        // SAFETY: 单线程同步查询 DNS 缓存。
        let cache = unsafe { &*ctx.dns_cache.get() };
        cache
            .iter()
            .find(|(h, p, _)| *p == port && h.eq_ignore_ascii_case(host))
            .map(|(_, _, addrs)| addrs.clone())
    };

    if let Some(addrs) = cached {
        return Ok((addrs, true));
    }

    let resolved = ctx
        .dns
        .resolve(host, port)
        .await
        .map_err(|e| DownloadError::Transport(TransportError::Dns(e.to_string())))?;

    {
        // SAFETY: 单线程同步写入 DNS 缓存。
        let cache = unsafe { &mut *ctx.dns_cache.get() };
        if let Some(entry) = cache
            .iter_mut()
            .find(|(h, p, _)| *p == port && h.eq_ignore_ascii_case(host))
        {
            entry.2 = resolved.clone();
        } else {
            if cache.len() >= MAX_DNS_CACHE_ENTRIES {
                cache.remove(0);
            }
            cache.push((host.to_ascii_lowercase(), port, resolved.clone()));
        }
    }

    Ok((resolved, false))
}

fn invalidate_dns_cache<C, D, T: TransportProvider, E>(
    ctx: &SessionContext<'_, C, D, T, E>,
    uri: &Uri,
) {
    if let Ok((host, port)) = uri_host_and_port(uri) {
        // SAFETY: 单线程同步清理失效缓存条目。
        let cache = unsafe { &mut *ctx.dns_cache.get() };
        cache.retain(|(h, p, _)| !(*p == port && h.eq_ignore_ascii_case(host)));
    }
}

/// 在单跳上执行完整的请求发送与响应头读取（自动复用 H2 / H3 多路复用会话或 H1 Keep-Alive）。
async fn send_single_hop<C, D, T, E>(
    ctx: &SessionContext<'_, C, D, T, E>,
    url: &Uri,
    send_headers: &[(HeaderName, HeaderValue)],
    allow_idle_h1_reuse: bool,
) -> Result<(OwnedResponseHead, ExchangeBody<T::H1Stream>), DownloadError>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
{
    let origin = OriginKey::from_uri(url)?;
    let is_https = origin.scheme == "https";

    // 同步从 CookieJar 提取匹配当前 URL 的 Cookie 头字节（绝不跨 `.await` 持有借用）
    let cookie_header: Option<Vec<u8>> = {
        let has_explicit_cookie = send_headers
            .iter()
            .any(|(name, _)| *name == http::header::COOKIE);
        if has_explicit_cookie {
            None
        } else {
            // SAFETY: 单线程同步只读查询 CookieJar。
            let jar = unsafe { &*ctx.cookie_jar.get() };
            let mut buf = Vec::new();
            let written = jar
                .get_cookie(url, &mut buf)
                .map_err(|e| DownloadError::Transport(TransportError::H1(H1Error::Io(e))))?;
            (written > 0).then_some(buf)
        }
    };

    // ---------- 路径 1：HTTP/3（Http3Only 或 Http3 且未在该 Origin 触发过回退） ----------
    if matches!(ctx.http_version, HttpVersionPref::Http3Only)
        || (matches!(ctx.http_version, HttpVersionPref::Http3)
            && is_https
            && !unsafe { (&*ctx.sessions.get()).is_h3_fallen_back(&origin) })
    {
        if !is_https {
            return Err(DownloadError::from(H3Error::UnsupportedScheme(
                origin.scheme.clone(),
            )));
        }

        match Box::pin(send_over_h3(
            ctx,
            url,
            &origin,
            send_headers,
            cookie_header.as_deref(),
        ))
        .await
        {
            Ok(res) => return Ok(res),
            Err(h3_err) => {
                if matches!(ctx.http_version, HttpVersionPref::Http3Only) {
                    return Err(h3_err);
                }
                // HttpVersionPref::Http3：记录内部回退错误并标记此 Origin 回退 TCP/TLS（H2 / H1.1）
                ctx.error_hook.borrow_mut().record_inner_error(h3_err);
                // SAFETY: 单线程同步标记此 Origin 回退至 TCP/TLS。
                unsafe { (&mut *ctx.sessions.get()).mark_h3_fallback(origin.clone()) };
            }
        }
    }

    // ---------- 路径 2：优先复用已有健康 H2 多路复用会话（0 RTT 开新流） ----------
    let tcp_tls_pref = match ctx.http_version {
        HttpVersionPref::Http3 => HttpVersionPref::Auto,
        other => other,
    };

    if matches!(tcp_tls_pref, HttpVersionPref::Auto | HttpVersionPref::Http2) {
        let pooled_h2 = {
            // SAFETY: 单线程同步查找可开流的同源 H2 会话。
            unsafe { (&mut *ctx.sessions.get()).find_h2(&origin) }
        };
        if let Some(h2_handle) = pooled_h2 {
            match h2_handle.send_request(url, send_headers, cookie_header.as_deref(), ctx.user_agent)
            {
                Ok(mut stream) => {
                    let head = stream.read_headers().await?;
                    return Ok((
                        OwnedResponseHead {
                            version: HttpVersion::Http2,
                            status: head.status,
                            headers: head.headers,
                        },
                        ExchangeBody::H2(stream),
                    ));
                }
                Err(H2Error::MaxConcurrentStreamsReached | H2Error::ConnectionClosed | H2Error::GoAway { .. }) => {
                    // 竞态下该连接已满或刚收到 GOAWAY：回落建立新 H2 连接扩容
                }
                Err(e) => return Err(DownloadError::from(e)),
            }
        }
    }

    // ---------- 路径 3：若允许 H1 Keep-Alive 复用且存在同源空闲 H1 流，先尝试零握手复用 ----------
    if allow_idle_h1_reuse && tcp_tls_pref != HttpVersionPref::Http2 {
        let idle_h1 = {
            // SAFETY: 单线程同步取出空闲 H1 流。
            unsafe { (&mut *ctx.sessions.get()).take_idle_h1(&origin) }
        };
        if let Some(stream) = idle_h1
            && let Ok(res) =
                Box::pin(send_over_h1_stream(ctx, url, &origin, stream, send_headers)).await
        {
            return Ok(res);
        }
    }

    // ---------- 路径 4：新建 TCP / BoringSSL TLS 连接，按 ALPN 自动路由 H2 或 H1 ----------
    let (addrs, from_cache) = resolve_with_cache(ctx, url).await?;
    let negotiated = match Box::pin(ctx.transport.connect_tcp_or_tls(
        url,
        &addrs,
        tcp_tls_pref,
        ctx.tls_config,
    ))
    .await
    {
        Ok(n) => n,
        Err(e) => {
            if from_cache {
                invalidate_dns_cache(ctx, url);
            }
            return Err(DownloadError::Transport(TransportError::Connect(
                e.to_string(),
            )));
        }
    };

    match negotiated {
        NegotiatedTransport::H1(stream) => {
            Box::pin(send_over_h1_stream(ctx, url, &origin, stream, send_headers)).await
        }
        NegotiatedTransport::H2 { rx, tx, tls } => {
            let (h2_handle, h2_init) = H2ClientHandle::from_parts(rx, tx, tls, ctx.h2_config);
            {
                // SAFETY: 单线程同步注册新 H2 连接并提交后台驱动初始化包。
                unsafe {
                    (&mut *ctx.sessions.get()).register_h2(origin, h2_handle.clone());
                    (&mut *ctx.drivers.get()).push(DriverSpawn::H2(h2_init));
                }
            }
            let mut stream =
                h2_handle.send_request(url, send_headers, cookie_header.as_deref(), ctx.user_agent)?;
            let head = stream.read_headers().await?;
            Ok((
                OwnedResponseHead {
                    version: HttpVersion::Http2,
                    status: head.status,
                    headers: head.headers,
                },
                ExchangeBody::H2(stream),
            ))
        }
    }
}

async fn send_over_h3<C, D, T, E>(
    ctx: &SessionContext<'_, C, D, T, E>,
    url: &Uri,
    origin: &OriginKey,
    send_headers: &[(HeaderName, HeaderValue)],
    cookie_header: Option<&[u8]>,
) -> Result<(OwnedResponseHead, ExchangeBody<T::H1Stream>), DownloadError>
where
    D: DNS,
    T: TransportProvider,
{
    let pooled = {
        // SAFETY: 单线程同步查找可复用的同源 H3 会话。
        unsafe { (&mut *ctx.sessions.get()).find_h3(origin) }
    };

    if let Some(h3_handle) = pooled {
        match h3_handle.send_request(url, send_headers, cookie_header, ctx.user_agent) {
            Ok(mut stream) => {
                let head = stream.read_headers().await?;
                return Ok((
                    OwnedResponseHead {
                        version: HttpVersion::Http3,
                        status: head.status,
                        headers: head.headers,
                    },
                    ExchangeBody::H3(stream),
                ));
            }
            Err(H3Error::GoAway | H3Error::ConnectionClosed) => {}
            Err(e) => return Err(DownloadError::from(e)),
        }
    }

    let (addrs, from_cache) = resolve_with_cache(ctx, url).await?;
    let (h3_handle, h3_init) = match ctx
        .transport
        .connect_h3(url, &addrs, ctx.tls_config, &ctx.h3_config)
        .await
    {
        Ok(pair) => pair,
        Err(e) => {
            if from_cache {
                invalidate_dns_cache(ctx, url);
            }
            return Err(DownloadError::from(H3Error::Handshake(e.to_string())));
        }
    };

    {
        // SAFETY: 单线程同步注册 H3 会话并提交驱动初始化包。
        unsafe {
            (&mut *ctx.sessions.get()).register_h3(origin.clone(), h3_handle.clone());
            (&mut *ctx.drivers.get()).push(DriverSpawn::H3(h3_init));
        }
    }

    let mut stream = h3_handle.send_request(url, send_headers, cookie_header, ctx.user_agent)?;
    let head = stream.read_headers().await?;
    Ok((
        OwnedResponseHead {
            version: HttpVersion::Http3,
            status: head.status,
            headers: head.headers,
        },
        ExchangeBody::H3(stream),
    ))
}

async fn send_over_h1_stream<C, D, T, E>(
    ctx: &SessionContext<'_, C, D, T, E>,
    url: &Uri,
    origin: &OriginKey,
    mut stream: T::H1Stream,
    send_headers: &[(HeaderName, HeaderValue)],
) -> Result<(OwnedResponseHead, ExchangeBody<T::H1Stream>), DownloadError>
where
    C: CookieJar,
    T: TransportProvider,
{
    let req = {
        // SAFETY: 单线程同步从 CookieJar 构造 HTTP/1.1 请求报文，绝不跨 `.await`。
        let jar = unsafe { &*ctx.cookie_jar.get() };
        build_request_with_cookies(url, send_headers, Some(jar), ctx.user_agent)?
    };
    let BufResult(write_res, _) = stream.write_all(req).await;
    write_res.map_err(H1Error::Io)?;
    stream.flush().await.map_err(H1Error::Io)?;

    let mut head_buf = {
        // SAFETY: 单线程同步从内存池取缓冲。
        unsafe { (&mut *ctx.mem_pool.get()).new_buffer() }
    };

    let (head_len, status, headers, conn_close) = loop {
        let head_len = match read_head(&mut stream, &mut head_buf).await {
            Ok(n) => n,
            Err(e) => {
                // SAFETY: 失败前归还池化缓冲区。
                unsafe { (&mut *ctx.mem_pool.get()).recycle_buffer(head_buf) };
                return Err(DownloadError::from(e));
            }
        };

        let parse_res = parse_h1_head_owned(&head_buf[..head_len]);
        match parse_res {
            Ok(None) => {
                // 跳过 100 / 103 等 1xx 临时响应头
                head_buf.drain(..head_len);
                continue;
            }
            Ok(Some((status, headers, conn_close))) => break (head_len, status, headers, conn_close),
            Err(e) => {
                // SAFETY: 失败前归还池化缓冲区。
                unsafe { (&mut *ctx.mem_pool.get()).recycle_buffer(head_buf) };
                return Err(DownloadError::from(e));
            }
        }
    };

    Ok((
        OwnedResponseHead {
            version: HttpVersion::Http11,
            status,
            headers,
        },
        ExchangeBody::H1 {
            stream,
            head_buf,
            head_len,
            connection_close: conn_close,
            origin: origin.clone(),
        },
    ))
}

type ParsedH1Head = (u16, Vec<(String, Vec<u8>)>, bool);

#[inline(never)]
fn parse_h1_head_owned(head_bytes: &[u8]) -> Result<Option<ParsedH1Head>, H1Error> {
    let mut probe = [EMPTY_HEADER; MAX_HEADERS];
    let mut resp = RawResponse::new(&mut probe);
    if let Status::Partial = resp.parse(head_bytes)? {
        return Err(H1Error::BadResponse("已完整读取的响应头再次解析为 Partial"));
    }
    let code = resp
        .code
        .ok_or(H1Error::BadResponse("响应缺少状态码"))?;
    if (100..200).contains(&code) && code != 101 {
        return Ok(None);
    }
    let meta = ResponseMeta::from_headers(resp.headers);
    let owned: Vec<(String, Vec<u8>)> = resp
        .headers
        .iter()
        .map(|h| (h.name.to_string(), h.value.to_vec()))
        .collect();
    Ok(Some((code, owned, meta.connection_close)))
}

/// 跨协议（H1 / H2 / H3）多跳重定向循环，统一管理 Cookie 读写、跨域敏感头剥离与永久/临时 URL 更新。
pub(crate) async fn exchange_with_redirects<C, D, T, E>(
    ctx: &SessionContext<'_, C, D, T, E>,
    mut url: Uri,
    send_headers: &[(HeaderName, HeaderValue)],
    allow_idle_h1_reuse: bool,
) -> Result<ExchangeResult<T::H1Stream>, DownloadError>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
{
    let initial_url = url.clone();
    let mut persistent_url = url.clone();
    let mut redirected = 0usize;
    let mut crossed_origin = false;

    loop {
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

        let (head, body) = send_single_hop(ctx, &url, effective_headers, allow_idle_h1_reuse).await?;

        // 同步保存当前跳的所有 Set-Cookie（不跨 `.await`）
        {
            // SAFETY: 单线程同步写入 CookieJar。
            let jar = unsafe { &mut *ctx.cookie_jar.get() };
            for (k, v) in &head.headers {
                if k.eq_ignore_ascii_case("set-cookie") {
                    let _ = jar.set_cookie(&url, v);
                }
            }
        }

        if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
            // 回收可能属于 H1 的头部缓冲区，H2/H3 响应流 Drop 自动取消该单流而不影响多路复用连接
            recycle_exchange_body_on_discard(body, ctx.mem_pool);

            let loc = head
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                .ok_or(DownloadError::from(H1Error::BadResponse(
                    "重定向响应缺少 Location 头",
                )))?;
            let next_url = resolve_location(&url, &loc.1)?;

            redirected += 1;
            if redirected > ctx.max_redirects {
                return Err(DownloadError::from(H1Error::MaxRedirect(ctx.max_redirects)));
            }
            if !is_same_origin(&initial_url, &next_url) {
                crossed_origin = true;
            }
            if matches!(head.status, 301 | 308) {
                persistent_url = next_url.clone();
            }
            url = next_url;
            continue;
        }

        return Ok(ExchangeResult {
            final_url: url,
            persistent_url,
            head,
            body,
        });
    }
}

/// 丢弃不再需要的响应体流并立即归还可能持有的池化头部缓冲（杜绝 MemPool 泄漏）。
pub(crate) fn recycle_exchange_body_on_discard<H1St>(
    body: ExchangeBody<H1St>,
    mem_pool: &UnsafeCell<MemPool>,
) {
    match body {
        ExchangeBody::H1 { head_buf, .. } => {
            // SAFETY: 单线程同步归还池化缓冲区。
            unsafe { (&mut *mem_pool.get()).recycle_buffer(head_buf) };
        }
        ExchangeBody::H2(stream) => drop(stream),
        ExchangeBody::H3(stream) => drop(stream),
    }
}
