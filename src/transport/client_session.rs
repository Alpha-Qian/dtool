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
use http::Uri;
use httparse::{EMPTY_HEADER, Header, Response as RawResponse, Status};
use smallvec::SmallVec;

use crate::download::error::{DownloadError, TransportError};
use crate::download::interface::ErrorHook;
use crate::headers_dsl::RequestHeaders;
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

/// 单次 HTTP/2 请求在同源连接池中的调度决策。
pub(crate) enum H2AcquireDecision {
    /// 复用已有健康且可开流的 H2 连接（0-RTT）
    Reuse(H2ClientHandle),
    /// 允许建立一条新的 H2 TCP 连接（调用方已通过 `h2_connecting` 占位）
    DialNew,
    /// 已达用户配置的最大 H2 TCP 连接数上限，且当前无立即可用流槽，需挂起等待
    WaitForSlot,
}

/// 单任务级多协议连接复用池（维护同源 H2/H3 多路复用会话与 H1 Keep-Alive 空闲流）。
pub(crate) struct TaskSessions<H1St> {
    h2_pool: Vec<(OriginKey, H2ClientHandle)>,
    /// 各 Origin 当前正在异步建连中的 H2 TCP 连接计数（防并发分段穿透最大 TCP 连接数上限）
    h2_connecting: Vec<(OriginKey, usize)>,
    /// 等待 H2 建连完成或连接释放的 Waker 列表
    h2_waiters: Vec<Waker>,
    /// 在 `HttpVersionPref::Auto` 模式下已确认协商为 HTTP/1.1 的 Origin，避免被 H2 连接数上限约束
    h1_confirmed_origins: Vec<OriginKey>,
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
            h2_connecting: Vec::new(),
            h2_waiters: Vec::new(),
            h1_confirmed_origins: Vec::new(),
            h3_pool: Vec::new(),
            h1_idle: Vec::new(),
            h3_fallback_origins: Vec::new(),
        }
    }

    fn h2_connecting_count(&self, origin: &OriginKey) -> usize {
        self.h2_connecting
            .iter()
            .find(|(o, _)| o == origin)
            .map_or(0, |&(_, n)| n)
    }

    fn inc_h2_connecting(&mut self, origin: &OriginKey) {
        if let Some((_, n)) = self.h2_connecting.iter_mut().find(|(o, _)| o == origin) {
            *n += 1;
        } else {
            self.h2_connecting.push((origin.clone(), 1));
        }
    }

    fn dec_h2_connecting(&mut self, origin: &OriginKey) {
        if let Some(pos) = self.h2_connecting.iter().position(|(o, _)| o == origin) {
            self.h2_connecting[pos].1 = self.h2_connecting[pos].1.saturating_sub(1);
            if self.h2_connecting[pos].1 == 0 {
                self.h2_connecting.swap_remove(pos);
            }
        }
    }

    fn register_h2_waiter(&mut self, origin: &OriginKey, waker: &Waker) {
        if !self.h2_waiters.iter().any(|w| w.will_wake(waker)) {
            self.h2_waiters.push(waker.clone());
        }
        // 同时向同源所有尚未退出的 H2 连接登记 Waker，确保流结束、SETTINGS 扩容或连接退出时即时唤醒
        for (o, h) in &self.h2_pool {
            if o == origin {
                h.register_slot_waiter(waker);
            }
        }
    }

    fn wake_h2_waiters(&mut self) {
        for w in self.h2_waiters.drain(..) {
            w.wake();
        }
    }

    /// 决定本次同源 HTTP/2 请求应复用现有连接、新建 TCP 连接（并原子占位 `h2_connecting`）还是等待槽位。
    ///
    /// - `max_tcp_conns == None`：默认策略，优先按最少活跃流复用健康 H2 连接，仅在全满或无连接时扩容新建；
    /// - `max_tcp_conns == Some(limit)`（`limit >= 1`）：若存在完全空闲（0 活跃流）的健康连接则直接 0-RTT 复用；
    ///   否则只要 `活跃连接数 + 正在建连数 < limit` 就新建独立 TCP 连接以铺满多条拥塞窗口；
    ///   达到上限 `limit` 后按最少活跃流均衡复用已有连接，若全满或均在握手中则返回 `WaitForSlot`。
    pub(crate) fn try_acquire_h2(
        &mut self,
        origin: &OriginKey,
        max_tcp_conns: Option<usize>,
    ) -> H2AcquireDecision {
        // 仅清理驱动已真正退出的句柄，保留处于 GOAWAY 排空期的句柄以便 `shutdown_all` 仍能通知其退出
        self.h2_pool.retain(|(_, h)| !h.is_driver_exited());

        let best_reusable = self
            .h2_pool
            .iter()
            .filter(|(o, h)| o == origin && h.can_open_stream())
            .min_by_key(|(_, h)| h.active_stream_count())
            .map(|(_, h)| (h.clone(), h.active_stream_count()));

        match max_tcp_conns {
            None => {
                if let Some((handle, _)) = best_reusable {
                    H2AcquireDecision::Reuse(handle)
                } else {
                    self.inc_h2_connecting(origin);
                    H2AcquireDecision::DialNew
                }
            }
            Some(limit) => {
                let limit = limit.max(1);
                if let Some((handle, 0)) = best_reusable {
                    return H2AcquireDecision::Reuse(handle);
                }
                let live_count = self.h2_pool.iter().filter(|(o, _)| o == origin).count();
                let total_conns = live_count.saturating_add(self.h2_connecting_count(origin));
                if total_conns < limit {
                    self.inc_h2_connecting(origin);
                    H2AcquireDecision::DialNew
                } else if let Some((handle, _)) = best_reusable {
                    H2AcquireDecision::Reuse(handle)
                } else {
                    H2AcquireDecision::WaitForSlot
                }
            }
        }
    }

    pub(crate) fn register_h2(&mut self, origin: OriginKey, handle: H2ClientHandle) {
        self.h2_pool.retain(|(_, h)| !h.is_driver_exited());
        self.h2_pool.push((origin, handle));
        self.wake_h2_waiters();
    }

    pub(crate) fn mark_h1_confirmed(&mut self, origin: OriginKey) {
        if !self.h1_confirmed_origins.contains(&origin) {
            self.h1_confirmed_origins.push(origin);
        }
        self.wake_h2_waiters();
    }

    pub(crate) fn is_h1_confirmed(&self, origin: &OriginKey) -> bool {
        self.h1_confirmed_origins.contains(origin)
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
    ///
    /// 保留 `h2_pool` 与 `h3_pool` 句柄直至后台驱动完全退出后由 [`Self::drain_session_pages_into`]
    /// 统一回收空闲 4KB 地址对齐页回 [`MemPool`]。
    pub(crate) fn shutdown_all(&mut self) {
        for (_, h) in &self.h2_pool {
            h.request_shutdown();
        }
        for (_, h) in &self.h3_pool {
            h.request_shutdown();
        }
        self.h1_idle.clear();
        self.wake_h2_waiters();
    }

    /// 清理驱动已退出的 H2 / H3 会话句柄，并将其暂存的空闲 4KB 对齐页及时归还 [`MemPool`]。
    pub(crate) fn prune_exited_and_reclaim(&mut self, mem_pool: &UnsafeCell<MemPool>) {
        let mut i = 0;
        while i < self.h2_pool.len() {
            if self.h2_pool[i].1.is_driver_exited() {
                let (_, h) = self.h2_pool.swap_remove(i);
                h.drain_free_pages_into(mem_pool);
            } else {
                i += 1;
            }
        }
        let mut j = 0;
        while j < self.h3_pool.len() {
            if self.h3_pool[j].1.is_driver_exited() {
                let (_, h) = self.h3_pool.swap_remove(j);
                h.drain_free_pages_into(mem_pool);
            } else {
                j += 1;
            }
        }
    }

    /// 在所有 H2 / H3 驱动退出（或任务被取消清理）后，将所有会话内暂存的空闲 4KB 对齐页归还 [`MemPool`]。
    pub(crate) fn drain_session_pages_into(&mut self, mem_pool: &UnsafeCell<MemPool>) {
        for (_, h) in self.h2_pool.drain(..) {
            h.drain_free_pages_into(mem_pool);
        }
        for (_, h) in self.h3_pool.drain(..) {
            h.drain_free_pages_into(mem_pool);
        }
    }
}

/// 维护单次 H2 异步建连槽位计数的取消安全 RAII 守卫。
///
/// 若异步建连成功且协商出 HTTP/2，须调用 [`Self::commit_h2`] 原子注册连接并释放占位；
/// 若建连失败、协商出 HTTP/1.1 或协程被超时/外部取消，[`Drop`] 会自动归还占位并唤醒等待者。
struct H2ConnectPermit<'a, H1St> {
    sessions: &'a UnsafeCell<TaskSessions<H1St>>,
    origin: OriginKey,
    active: bool,
}

impl<'a, H1St> H2ConnectPermit<'a, H1St> {
    fn new(sessions: &'a UnsafeCell<TaskSessions<H1St>>, origin: OriginKey) -> Self {
        Self {
            sessions,
            origin,
            active: true,
        }
    }

    fn commit_h2(mut self, handle: H2ClientHandle) {
        if self.active {
            self.active = false;
            // SAFETY: 单线程同步将新连接注册进池后再扣减在途建连计数并唤醒等待者，保持总连接数视图连续。
            let s = unsafe { &mut *self.sessions.get() };
            s.h2_pool.retain(|(_, h)| !h.is_driver_exited());
            s.h2_pool.push((self.origin.clone(), handle));
            s.dec_h2_connecting(&self.origin);
            s.wake_h2_waiters();
        }
    }
}

impl<H1St> Drop for H2ConnectPermit<'_, H1St> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            // SAFETY: 单线程同步释放建连占位并唤醒等待者。
            let s = unsafe { &mut *self.sessions.get() };
            s.dec_h2_connecting(&self.origin);
            s.wake_h2_waiters();
        }
    }
}

enum H2AcquireAction<'a, H1St> {
    Reuse(H2ClientHandle),
    DialWithPermit(H2ConnectPermit<'a, H1St>),
    FallbackToH1,
}

async fn acquire_h2_or_wait<'a, H1St>(
    sessions: &'a UnsafeCell<TaskSessions<H1St>>,
    origin: &OriginKey,
    max_tcp_conns: Option<usize>,
    tcp_tls_pref: HttpVersionPref,
) -> H2AcquireAction<'a, H1St> {
    std::future::poll_fn(|cx| {
        // SAFETY: 单线程同步查询/占位 H2 连接池，闭包返回前立即释放借用。
        let s = unsafe { &mut *sessions.get() };
        if matches!(tcp_tls_pref, HttpVersionPref::Auto) && s.is_h1_confirmed(origin) {
            return Poll::Ready(H2AcquireAction::FallbackToH1);
        }
        match s.try_acquire_h2(origin, max_tcp_conns) {
            H2AcquireDecision::Reuse(handle) => Poll::Ready(H2AcquireAction::Reuse(handle)),
            H2AcquireDecision::DialNew => Poll::Ready(H2AcquireAction::DialWithPermit(
                H2ConnectPermit::new(sessions, origin.clone()),
            )),
            H2AcquireDecision::WaitForSlot => {
                s.register_h2_waiter(origin, cx.waker());
                Poll::Pending
            }
        }
    })
    .await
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
    pub(crate) h2_max_tcp_connections: Option<usize>,
    pub(crate) tls_config: &'a TlsConfig,
    pub(crate) h2_config: H2Config,
    pub(crate) h3_config: H3Config,
    pub(crate) buffer_size: usize,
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
    send_headers: &RequestHeaders,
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

    // 同步从 CookieJar 提取匹配当前 URL 的 Cookie 头字节（绝不跨 `.await` 持有借用）；
    // 当 CookieJar 返回非空 Cookie 时将强制覆盖自定义请求头中的 Cookie，为空时才保留自定义 Cookie。
    let cookie_header: Option<Vec<u8>> = {
        // SAFETY: 单线程同步只读查询 CookieJar。
        let jar = unsafe { &*ctx.cookie_jar.get() };
        let mut buf = Vec::new();
        let written = jar
            .get_cookie(url, &mut buf)
            .map_err(|e| DownloadError::Transport(TransportError::H1(H1Error::Io(e))))?;
        (written > 0).then_some(buf)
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

    // ---------- 路径 2：H2 连接池调度（按最大 TCP 连接数策略铺开独立连接或 0-RTT 均衡复用） ----------
    let tcp_tls_pref = match ctx.http_version {
        HttpVersionPref::Http3 => HttpVersionPref::Auto,
        other => other,
    };

    let allow_h2_pool = matches!(tcp_tls_pref, HttpVersionPref::Http2)
        || (matches!(tcp_tls_pref, HttpVersionPref::Auto)
            && !unsafe { (&*ctx.sessions.get()).is_h1_confirmed(&origin) });

    let mut h2_connect_permit: Option<H2ConnectPermit<'_, T::H1Stream>> = None;

    if allow_h2_pool {
        // 先及时回收已退出 H2/H3 连接的空闲 4KB 对齐页回 MemPool
        // SAFETY: 单线程同步清理已退出句柄。
        unsafe { (&mut *ctx.sessions.get()).prune_exited_and_reclaim(ctx.mem_pool) };
        loop {
            match acquire_h2_or_wait(
                ctx.sessions,
                &origin,
                ctx.h2_max_tcp_connections,
                tcp_tls_pref,
            )
            .await
            {
                H2AcquireAction::Reuse(h2_handle) => {
                    h2_handle.configure_page_pool(ctx.buffer_size, ctx.mem_pool, 4);
                    match h2_handle.send_request(
                        url,
                        send_headers,
                        cookie_header.as_deref(),
                        ctx.user_agent,
                    ) {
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
                        Err(
                            H2Error::MaxConcurrentStreamsReached
                            | H2Error::ConnectionClosed
                            | H2Error::GoAway { .. },
                        ) => {
                            // 竞态下该连接已满或刚收到 GOAWAY：回到调度器重新决策，严禁绕过最大连接数上限
                            continue;
                        }
                        Err(e) => return Err(DownloadError::from(e)),
                    }
                }
                H2AcquireAction::DialWithPermit(permit) => {
                    h2_connect_permit = Some(permit);
                    break;
                }
                H2AcquireAction::FallbackToH1 => {
                    break;
                }
            }
        }
    }

    // ---------- 路径 3：若允许 H1 Keep-Alive 复用且存在同源空闲 H1 流，先尝试零握手复用 ----------
    if h2_connect_permit.is_none()
        && allow_idle_h1_reuse
        && tcp_tls_pref != HttpVersionPref::Http2
    {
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
            drop(h2_connect_permit);
            // SAFETY: 单线程同步标记该 Origin 为 HTTP/1.1，后续并发流不再受 H2 最大 TCP 连接数约束。
            unsafe { (&mut *ctx.sessions.get()).mark_h1_confirmed(origin.clone()) };
            Box::pin(send_over_h1_stream(ctx, url, &origin, stream, send_headers)).await
        }
        NegotiatedTransport::H2 { rx, tx, tls } => {
            let (h2_handle, h2_init) = H2ClientHandle::from_parts(rx, tx, tls, ctx.h2_config);
            // 在启动 H2 驱动前先从 MemPool 预填充 4KB 地址对齐内存页，确保首帧 DATA 即直写 MemPool 对齐页
            h2_handle.configure_page_pool(ctx.buffer_size, ctx.mem_pool, 4);
            let mut stream =
                h2_handle.send_request(url, send_headers, cookie_header.as_deref(), ctx.user_agent)?;
            {
                // SAFETY: 单线程同步提交后台驱动初始化包。
                unsafe { (&mut *ctx.drivers.get()).push(DriverSpawn::H2(h2_init)) };
            }
            if let Some(permit) = h2_connect_permit.take() {
                permit.commit_h2(h2_handle);
            } else {
                // SAFETY: 单线程同步注册新 H2 连接。
                unsafe { (&mut *ctx.sessions.get()).register_h2(origin, h2_handle) };
            }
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
    send_headers: &RequestHeaders,
    cookie_header: Option<&[u8]>,
) -> Result<(OwnedResponseHead, ExchangeBody<T::H1Stream>), DownloadError>
where
    D: DNS,
    T: TransportProvider,
{
    let pooled = {
        // SAFETY: 单线程同步回收已退出会话对齐页并查找可复用的同源 H3 会话。
        let s = unsafe { &mut *ctx.sessions.get() };
        s.prune_exited_and_reclaim(ctx.mem_pool);
        s.find_h3(origin)
    };

    if let Some(h3_handle) = pooled {
        h3_handle.configure_page_pool(ctx.buffer_size, ctx.mem_pool, 4);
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

    // 在启动 H3 驱动前先从 MemPool 预填充 4KB 地址对齐内存页，确保首包 DATA 即直写 MemPool 对齐页
    h3_handle.configure_page_pool(ctx.buffer_size, ctx.mem_pool, 4);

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
    send_headers: &RequestHeaders,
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

    let mut interim_1xx = 0usize;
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
                interim_1xx += 1;
                if interim_1xx > crate::transport::http_methods::MAX_INTERIM_1XX {
                    // SAFETY: 失败前归还池化缓冲区。
                    unsafe { (&mut *ctx.mem_pool.get()).recycle_buffer(head_buf) };
                    return Err(DownloadError::from(H1Error::BadResponse(
                        "超过连续 1xx 临时响应上限",
                    )));
                }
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
    send_headers: &RequestHeaders,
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
        let filtered;
        let effective_headers: &RequestHeaders = if crossed_origin {
            filtered = send_headers.without_cross_origin_sensitive_headers();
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

#[cfg(test)]
mod tests {
    use super::*;
    use compio::buf::{BufResult, IoBuf, IoBufMut};

    struct DummyIo;

    impl AsyncRead for DummyIo {
        async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
            BufResult(Ok(0), buf)
        }
    }

    impl AsyncWrite for DummyIo {
        async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
            let len = buf.buf_len();
            BufResult(Ok(len), buf)
        }

        async fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }

        async fn shutdown(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn dummy_h2_handle() -> H2ClientHandle {
        let (handle, _init) = H2ClientHandle::from_parts(DummyIo, DummyIo, None, H2Config::default());
        handle
    }

    fn test_origin() -> OriginKey {
        OriginKey {
            scheme: "https".to_string(),
            host_lower: "example.com".to_string(),
            port: 443,
        }
    }

    #[test]
    fn h2_pool_spreads_up_to_max_tcp_connections_and_reuses_least_loaded() {
        let sessions = UnsafeCell::new(TaskSessions::<DummyIo>::new());
        let origin = test_origin();
        let uri: Uri = "https://example.com/file.bin".parse().unwrap();

        let empty_req = RequestHeaders::default();

        // 1. 首连接建连（limit = 2）
        let d1 = unsafe { (&mut *sessions.get()).try_acquire_h2(&origin, Some(2)) };
        assert!(matches!(d1, H2AcquireDecision::DialNew));
        let p1 = H2ConnectPermit::new(&sessions, origin.clone());
        let h1 = dummy_h2_handle();
        let s1 = h1.send_request(&uri, &empty_req, None, None).unwrap();
        p1.commit_h2(h1.clone());

        // 2. h1 已有 1 条活跃流且总数 1 < 2 -> 应主动建第 2 条 TCP 连接
        let d2 = unsafe { (&mut *sessions.get()).try_acquire_h2(&origin, Some(2)) };
        assert!(matches!(d2, H2AcquireDecision::DialNew));
        let p2 = H2ConnectPermit::new(&sessions, origin.clone());

        // 3. 在第 2 条连接仍在握手中（live=1 + connecting=1 == 2）时，新流绝不突破上限，直接复用 h1
        let d3 = unsafe { (&mut *sessions.get()).try_acquire_h2(&origin, Some(2)) };
        let H2AcquireDecision::Reuse(h_reused) = d3 else {
            panic!("达到上限且 h1 可开流时应复用 h1");
        };
        let s2 = h_reused.send_request(&uri, &empty_req, None, None).unwrap();
        assert_eq!(h1.active_stream_count(), 2);

        // 4. 提交第 2 条连接（活跃流为 1）
        let h2 = dummy_h2_handle();
        let s3 = h2.send_request(&uri, &empty_req, None, None).unwrap();
        p2.commit_h2(h2.clone());
        assert_eq!(h2.active_stream_count(), 1);

        // 5. 此时 h1(2 流) vs h2(1 流)，且已达上限 2 -> 应按最少活跃流均衡选择 h2
        let d4 = unsafe { (&mut *sessions.get()).try_acquire_h2(&origin, Some(2)) };
        let H2AcquireDecision::Reuse(h_balanced) = d4 else {
            panic!("应复用最少活跃流的连接");
        };
        assert_eq!(h_balanced.active_stream_count(), 1);
        let s4 = h_balanced.send_request(&uri, &empty_req, None, None).unwrap();
        assert_eq!(h2.active_stream_count(), 2);

        // 6. 释放 h2 的两条流使其变为空闲（0 活跃流）；即使上限放宽到 4，也应优先 0-RTT 复用空闲连接
        drop(s3);
        drop(s4);
        assert_eq!(h2.active_stream_count(), 0);
        let d5 = unsafe { (&mut *sessions.get()).try_acquire_h2(&origin, Some(4)) };
        let H2AcquireDecision::Reuse(h_idle) = d5 else {
            panic!("存在 0 活跃流空闲连接时应优先复用");
        };
        assert_eq!(h_idle.active_stream_count(), 0);

        drop(s1);
        drop(s2);
    }

    #[test]
    fn h2_pool_waits_when_limit_reached_during_in_flight_connect_and_permit_drop_releases() {
        let sessions = UnsafeCell::new(TaskSessions::<DummyIo>::new());
        let origin = test_origin();

        // 1. 上限为 1，首个请求拿到建连许可
        let d1 = unsafe { (&mut *sessions.get()).try_acquire_h2(&origin, Some(1)) };
        assert!(matches!(d1, H2AcquireDecision::DialNew));
        let p1 = H2ConnectPermit::new(&sessions, origin.clone());

        // 2. 在首个连接尚未建成时，第二个请求看到 live(0)+connecting(1) == 1，必须进入 WaitForSlot
        let d2 = unsafe { (&mut *sessions.get()).try_acquire_h2(&origin, Some(1)) };
        assert!(matches!(d2, H2AcquireDecision::WaitForSlot));

        // 3. 若首个建连失败/取消触发 Permit Drop，计数归零，后续请求立刻重新获得 DialNew
        drop(p1);
        let d3 = unsafe { (&mut *sessions.get()).try_acquire_h2(&origin, Some(1)) };
        assert!(matches!(d3, H2AcquireDecision::DialNew));
    }
}
