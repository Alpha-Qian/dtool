//! 单跳 HTTP 请求执行与会话 4KB 页池回收守卫。

use std::cell::{RefCell, UnsafeCell};

use crate::download::client::ClientInner;
use crate::download::error::DownloadError;
use crate::download::interface::ErrorHook;
use crate::page_alloc::MemPool;
use crate::pure::effect::{RequestId, SendHopRequest};
use crate::transport::client_session::{
    DnsCache, DriverChannel, ExchangeBody, OwnedResponseHead, SessionContext, TaskSessions,
    send_single_hop,
};
use crate::transport::cookie_interface::CookieJar;
use crate::transport::h2::H2Config;
use crate::transport::h3::H3Config;
use crate::transport::interface::{DNS, TransportProvider};
use crate::transport::tls::TlsConfig;

/// 确保任务结束或被外部取消时，将 H2 / H3 会话内空闲的 4KB 地址对齐页全部归还 [`MemPool`]。
pub(super) struct SessionPageReclaimGuard<'a, H1St> {
    pub(super) sessions: &'a UnsafeCell<TaskSessions<H1St>>,
    pub(super) mem_pool: &'a UnsafeCell<MemPool>,
}

impl<H1St> Drop for SessionPageReclaimGuard<'_, H1St> {
    fn drop(&mut self) {
        // SAFETY: 单线程同步回收 H2 / H3 会话内残留的空闲 4KB 对齐页到 `MemPool`。
        unsafe { (&mut *self.sessions.get()).drain_session_pages_into(self.mem_pool) };
    }
}

/// 供并发 `SendHop` 协程轻量按值拷贝共享的单跳传输上下文。
pub(super) struct HopSharedCtx<'a, C, D, T: TransportProvider, E> {
    pub(super) client: &'a ClientInner<C, D, T>,
    pub(super) error_hook: &'a RefCell<E>,
    pub(super) dns_cache: &'a UnsafeCell<DnsCache>,
    pub(super) sessions: &'a UnsafeCell<TaskSessions<T::H1Stream>>,
    pub(super) drivers: &'a UnsafeCell<DriverChannel<T::H2Read, T::H2Write>>,
    pub(super) tls_config: &'a TlsConfig,
    pub(super) buffer_size: usize,
    pub(super) h3_idle_timeout_ms: u64,
}

impl<C, D, T: TransportProvider, E> Clone for HopSharedCtx<'_, C, D, T, E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C, D, T: TransportProvider, E> Copy for HopSharedCtx<'_, C, D, T, E> {}

/// 单跳 HTTP 请求完成结果类型别名。
pub(super) type HopCompletion<H1St> = (
    RequestId,
    Result<(OwnedResponseHead, ExchangeBody<H1St>), DownloadError>,
);

/// 执行单跳 HTTP 请求（支持 H1 Keep-Alive / H2 多路复用 / H3 QUIC 与 H3 回退），返回响应头与响应体流。
pub(super) async fn run_hop_op<C, D, T, E>(
    ctx: HopSharedCtx<'_, C, D, T, E>,
    req: Box<SendHopRequest>,
) -> HopCompletion<T::H1Stream>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
{
    let req_id = req.req_id;
    let session_ctx = SessionContext {
        dns: &ctx.client.dns,
        transport: &ctx.client.connector,
        cookie_jar: &ctx.client.cookie_jar,
        mem_pool: &ctx.client.mem_pool,
        dns_cache: ctx.dns_cache,
        sessions: ctx.sessions,
        drivers: ctx.drivers,
        error_hook: ctx.error_hook,
        http_version: req.options.http_version,
        h2_max_tcp_connections: req.options.h2_max_tcp_connections,
        tls_config: ctx.tls_config,
        h2_config: H2Config::default(),
        h3_config: H3Config {
            max_idle_timeout_ms: ctx.h3_idle_timeout_ms,
            ..H3Config::default()
        },
        buffer_size: ctx.buffer_size,
        user_agent: req.options.user_agent.as_deref(),
    };

    let res = send_single_hop(
        &session_ctx,
        &req.url,
        &req.headers,
        req.allow_idle_h1_reuse,
    )
    .await;
    (req_id, res)
}
