//! 基于 `compio` 完成式异步 I/O 的无 `spawn` HTTP/2 多路复用连接驱动。
//!
//! 设计红线：
//! - 零 `compio::runtime::spawn`、零 `dyn Future`：构造时返回 `(H2ClientHandle, H2DriverInit<R, W>)`，
//!   由调用方在结构化并发集合中通过 [`drive_h2_connection`] 与业务流并发轮询；
//! - 持久化不取消读操作：通过 `std::pin::pin!` + `Pin::set` 复用在途 [`read_net_chunk`] Future，
//!   绝不在 `select` 唤醒写盘/发帧时取消底层 IOCP / `io_uring` 读请求，杜绝丢字节与破坏 TLS 记录流；
//! - 所有 `UnsafeCell<H2Shared>` 访问严格限制在同步代码块内，绝不跨越 `.await`。

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::io;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Poll, Waker};

use compio::buf::BufResult;
use compio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use futures::future::{Either, select};
use http::Uri;
use smallvec::SmallVec;

use super::proto::{AlignedPagePoll, H2Proto, H2ResponseHead, PlaintextPull, ProtoWake};
use super::{H2Config, H2Error};
use crate::headers_dsl::compiler::{DownloadCompileInput, compile_download_headers};
use crate::headers_dsl::{CompiledHeaders, RequestHeaders, TargetProto};
use crate::page_alloc::MemPool;
use crate::page_alloc::freeze_vec::PinData;
use crate::transport::http_methods::DEFAULT_USER_AGENT;
use crate::transport::tls::{TlsCodec, TlsReadOutcome};

const NET_READ_BUF_SIZE: usize = 64 * 1024;

/// 同一 HTTP/2 连接内由 [`H2ClientHandle`]、各 [`H2ResponseStream`] 与 [`drive_h2_connection`] 共享的同步状态。
pub(crate) struct H2Shared {
    proto: Box<H2Proto>,
    stream_wakers: HashMap<u32, Waker>,
    /// 等待该连接释放并发流槽位、调整对端流上限或退出的外部调度器 Waker 列表
    slot_waiters: Vec<Waker>,
    /// 复用的帧唤醒事件缓冲，避免每次网络收包重复分配 `Vec<ProtoWake>`
    wakes_scratch: Vec<ProtoWake>,
    driver_waker: Option<Waker>,
    shutdown: bool,
    driver_exited: bool,
}

impl H2Shared {
    fn wake_driver(&mut self) {
        if let Some(w) = self.driver_waker.take() {
            w.wake();
        }
    }

    fn wake_stream(&mut self, stream_id: u32) -> bool {
        if let Some(w) = self.stream_wakers.remove(&stream_id) {
            w.wake();
            return true;
        }
        false
    }

    fn wake_all_streams(&mut self) -> bool {
        let mut any = false;
        for (_, w) in self.stream_wakers.drain() {
            w.wake();
            any = true;
        }
        any
    }

    fn register_slot_waiter(&mut self, waker: &Waker) {
        if !self.slot_waiters.iter().any(|w| w.will_wake(waker)) {
            self.slot_waiters.push(waker.clone());
        }
    }

    fn wake_slot_waiters(&mut self) {
        for w in self.slot_waiters.drain(..) {
            w.wake();
        }
    }

    fn apply_wakes(&mut self, wakes: &[ProtoWake]) -> bool {
        let mut woke_any = false;
        for &w in wakes {
            match w {
                ProtoWake::Stream(sid) => woke_any |= self.wake_stream(sid),
                ProtoWake::AllStreams => woke_any |= self.wake_all_streams(),
            }
        }
        woke_any
    }
}

/// 启动 [`drive_h2_connection`] 所需的纯数据初始化包（零 `dyn Future`，可直接放入静态分发通道）。
pub struct H2DriverInit<R, W> {
    shared: Rc<UnsafeCell<H2Shared>>,
    rx: R,
    tx: W,
    tls: Option<TlsCodec>,
}

/// 单条 HTTP/2 多路复用连接的客户端句柄（廉价 `Clone`，支持同连接并发开启多条 `Range` 流）。
#[derive(Clone)]
pub struct H2ClientHandle {
    shared: Rc<UnsafeCell<H2Shared>>,
}

impl H2ClientHandle {
    /// 由全双工底层读写半部与可选已握手 [`TlsCodec`] 创建客户端句柄及配套驱动初始化包。
    pub fn from_parts<R, W>(
        rx: R,
        tx: W,
        tls: Option<TlsCodec>,
        config: H2Config,
    ) -> (Self, H2DriverInit<R, W>)
    where
        R: AsyncRead + Unpin + 'static,
        W: AsyncWrite + Unpin + 'static,
    {
        let shared = Rc::new(UnsafeCell::new(H2Shared {
            proto: Box::new(H2Proto::new(config)),
            stream_wakers: HashMap::new(),
            slot_waiters: Vec::new(),
            wakes_scratch: Vec::with_capacity(8),
            driver_waker: None,
            shutdown: false,
            driver_exited: false,
        }));

        let handle = Self {
            shared: Rc::clone(&shared),
        };
        let init = H2DriverInit {
            shared,
            rx,
            tx,
            tls,
        };
        (handle, init)
    }

    /// 检查当前连接是否仍可新开多路复用流（未关闭、未收到 GOAWAY 且未达对端最大并发流上限）。
    pub fn can_open_stream(&self) -> bool {
        // SAFETY: 单线程同步只读查询共享状态，块结束即释放借用。
        let st = unsafe { &*self.shared.get() };
        !st.driver_exited && !st.shutdown && st.proto.can_open_stream()
    }

    /// 当前活跃流数量。
    pub fn active_stream_count(&self) -> usize {
        // SAFETY: 单线程同步只读查询。
        unsafe { (&*self.shared.get()).proto.active_stream_count() }
    }

    /// 连接是否已结束或处于 GOAWAY 排空状态。
    pub fn is_closed_or_draining(&self) -> bool {
        // SAFETY: 单线程同步只读查询。
        let st = unsafe { &*self.shared.get() };
        st.driver_exited || st.shutdown || st.proto.is_closed_or_draining()
    }

    /// 底层驱动协程是否已完全退出。
    pub fn is_driver_exited(&self) -> bool {
        // SAFETY: 单线程同步只读查询。
        unsafe { (&*self.shared.get()).driver_exited }
    }

    /// 通知底层 HTTP/2 驱动协程在排空活跃流后优雅发送 `GOAWAY(NO_ERROR)` 并退出。
    pub fn request_shutdown(&self) {
        // SAFETY: 单线程同步置位关闭标志并唤醒驱动与槽位等待者。
        let st = unsafe { &mut *self.shared.get() };
        st.shutdown = true;
        st.wake_driver();
        st.wake_slot_waiters();
    }

    /// 登记一个并发流槽位等待者，在流关闭、对端调大流上限或连接退出时自动唤醒。
    pub(crate) fn register_slot_waiter(&self, waker: &Waker) {
        // SAFETY: 单线程同步登记 Waker，块结束释放借用。
        unsafe { (&mut *self.shared.get()).register_slot_waiter(waker) };
    }

    /// 配置本连接的 4KB 对齐目标页尺寸，并从外部 [`MemPool`] 预补充空闲 4KB 对齐页供 DATA 帧直写。
    pub(crate) fn configure_page_pool(
        &self,
        page_size: usize,
        mem_pool: &UnsafeCell<MemPool>,
        prefill_pages: usize,
    ) {
        // SAFETY: 单线程同步配置对齐页尺寸并补充空闲对齐页，块结束释放借用。
        unsafe {
            (&mut *self.shared.get())
                .proto
                .configure_page_pool(page_size, mem_pool, prefill_pages);
        }
    }

    /// 将本连接空闲页池中暂存的所有 4KB 地址对齐页归还外部 [`MemPool`]，确保任务结束后零泄漏。
    pub(crate) fn drain_free_pages_into(&self, mem_pool: &UnsafeCell<MemPool>) {
        // SAFETY: 单线程同步批量回收空闲对齐页。
        unsafe {
            (&mut *self.shared.get())
                .proto
                .drain_free_pages_into(mem_pool);
        }
    }

    /// 在本连接上发起一次 HTTP/2 GET 请求并返回对应的响应流句柄。
    ///
    /// 基于 [`RequestHeaders`] 中的声明式 [`crate::HeaderPlan`] 编译最终伪头部顺序与普通头线序，
    /// 并强制覆盖内置协议头（`:authority`、`Range`/`If-Range`、非空 `CookieJar` 的 `cookie`、显式 `default_user_agent`）
    /// 与剔除 RFC 9113 §8.2.2 禁令头。
    pub fn send_request(
        &self,
        uri: &Uri,
        req_headers: &RequestHeaders,
        cookie_header: Option<&[u8]>,
        default_user_agent: Option<&str>,
    ) -> Result<H2ResponseStream, H2Error> {
        let _authority = uri.authority().ok_or(H2Error::InvalidUrl)?;

        if let Some(ua) = default_user_agent
            && ua.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(H2Error::InvalidHeader("User-Agent 包含非法控制字符"));
        }
        let jar_cookie = cookie_header.filter(|c| !c.is_empty());
        if let Some(cookie) = jar_cookie
            && cookie.iter().any(|&b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(H2Error::InvalidHeader("Cookie 包含非法控制字符"));
        }

        let compiled = compile_download_headers(DownloadCompileInput {
            target: TargetProto::H2,
            url: uri,
            req_headers,
            jar_cookie,
            default_user_agent,
            fallback_user_agent: DEFAULT_USER_AGENT,
        })?;
        let CompiledHeaders::H2 {
            pseudo_headers,
            headers,
            ..
        } = compiled
        else {
            unreachable!("TargetProto::H2 必返回 CompiledHeaders::H2");
        };

        let mut wire_headers: SmallVec<[(&[u8], &[u8]); 16]> =
            SmallVec::with_capacity(pseudo_headers.len() + headers.len());
        for (p, v) in &pseudo_headers {
            wire_headers.push((p.as_str().as_bytes(), v.as_ref()));
        }
        for (k, v) in &headers {
            wire_headers.push((k.as_str().as_bytes(), v.as_bytes()));
        }

        let stream_id = {
            // SAFETY: 单线程同步开启流并将 HEADERS 帧压入 tx_buf，块结束释放借用。
            let st = unsafe { &mut *self.shared.get() };
            if st.driver_exited {
                return Err(H2Error::ConnectionClosed);
            }
            let sid = st.proto.open_request_stream(wire_headers)?;
            st.wake_driver();
            sid
        };

        Ok(H2ResponseStream {
            shared: Rc::clone(&self.shared),
            stream_id,
            closed: false,
        })
    }
}

/// 单条 HTTP/2 响应流（支持异步读取响应头与响应体，提前 Drop 时自动发送 `RST_STREAM(CANCEL)` 不断连）。
pub struct H2ResponseStream {
    shared: Rc<UnsafeCell<H2Shared>>,
    stream_id: u32,
    closed: bool,
}

impl H2ResponseStream {
    /// 获取本流对应的 HTTP/2 Stream ID。
    #[inline]
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// 异步等待并取出最终（非 1xx）响应头。
    pub async fn read_headers(&mut self) -> Result<H2ResponseHead, H2Error> {
        let shared = &self.shared;
        let sid = self.stream_id;
        let res = std::future::poll_fn(|cx| {
            // SAFETY: 单线程同步查询响应头或登记 Waker，闭包返回前立即释放借用。
            let st = unsafe { &mut *shared.get() };
            match st.proto.take_response_head(sid) {
                Ok(Some(head)) => Poll::Ready(Ok(head)),
                Ok(None) => {
                    if st.driver_exited {
                        Poll::Ready(Err(H2Error::ConnectionClosed))
                    } else {
                        st.stream_wakers.insert(sid, cx.waker().clone());
                        Poll::Pending
                    }
                }
                Err(e) => Poll::Ready(Err(e)),
            }
        })
        .await;

        if res.is_err() {
            self.finish_local();
        }
        res
    }

    /// 异步读取最多 `max_bytes` 字节响应体并追加到 `dst`，返回实际读入字节数（`0` 表示干净 `END_STREAM`）。
    pub async fn read_into_buf(
        &mut self,
        dst: &mut Vec<u8>,
        max_bytes: usize,
    ) -> Result<usize, H2Error> {
        if max_bytes == 0 {
            return Ok(0);
        }
        let shared = &self.shared;
        let sid = self.stream_id;
        let res = std::future::poll_fn(|cx| {
            // SAFETY: 单线程同步读取流缓冲并补充流控窗口，返回前释放借用。
            let st = unsafe { &mut *shared.get() };
            match st.proto.read_stream_into(sid, dst, max_bytes) {
                Ok(Some(n)) => {
                    if st.proto.has_pending_tx() {
                        st.wake_driver();
                    }
                    Poll::Ready(Ok(n))
                }
                Ok(None) => {
                    if st.driver_exited {
                        Poll::Ready(Err(H2Error::ConnectionClosed))
                    } else {
                        st.stream_wakers.insert(sid, cx.waker().clone());
                        Poll::Pending
                    }
                }
                Err(e) => Poll::Ready(Err(e)),
            }
        })
        .await;

        match res {
            Ok(0) | Err(_) => self.finish_local(),
            Ok(_) => {}
        }
        res
    }

    /// 零拷贝异步获取一块 4KB 地址对齐 [`PinData`] 响应体页，优先直接移交由流式帧解析器写满的 [`MemPool`] 对齐页。
    ///
    /// - 每次调用前自动确保连接空闲页池有来自 `mem_pool` 的 4KB 对齐页可供 DATA 帧直写；
    /// - 常规 4KB 对齐分段与 EOF 流（`front_offset == 0`）下，直接将满页或终页所有权零拷贝移交调用方用于 Direct I/O 落盘；
    /// - `is_exact_tail == true` 表示本次读取的 `max_bytes` 即为该流剩余全部需求（如最后一块或嗅探收缩尾段），
    ///   即使队首页略大于 `max_bytes` 也可直接整页移交并就地 `truncate(max_bytes)`，避免额外拷贝；
    /// - 返回 `Ok(None)` 表示已到达干净 `END_STREAM`。
    pub(crate) async fn read_aligned_page(
        &mut self,
        mem_pool: &UnsafeCell<MemPool>,
        max_bytes: usize,
        is_exact_tail: bool,
    ) -> Result<Option<PinData>, H2Error> {
        if max_bytes == 0 {
            return Ok(None);
        }
        let shared = &self.shared;
        let sid = self.stream_id;
        let res = std::future::poll_fn(|cx| {
            // SAFETY: 单线程同步补充对齐页、零拷贝移交就绪页并触发流控窗口更新，返回前释放借用。
            let st = unsafe { &mut *shared.get() };
            let driver_exited = st.driver_exited;
            match st.proto.read_stream_aligned_page(
                sid,
                mem_pool,
                max_bytes,
                is_exact_tail,
                driver_exited,
            ) {
                Ok(AlignedPagePoll::Page(page)) => {
                    if st.proto.has_pending_tx() {
                        st.wake_driver();
                    }
                    Poll::Ready(Ok(Some(page)))
                }
                Ok(AlignedPagePoll::Eof) => Poll::Ready(Ok(None)),
                Ok(AlignedPagePoll::Pending) => {
                    st.stream_wakers.insert(sid, cx.waker().clone());
                    Poll::Pending
                }
                Err(e) => Poll::Ready(Err(e)),
            }
        })
        .await;

        match &res {
            Ok(None) | Err(_) => self.finish_local(),
            Ok(Some(_)) => {}
        }
        res
    }

    fn finish_local(&mut self) {
        if !self.closed {
            self.closed = true;
            // SAFETY: 单线程同步释放流槽位并在必要时发送 RST_STREAM(CANCEL) 与连接级 WINDOW_UPDATE。
            let st = unsafe { &mut *self.shared.get() };
            st.stream_wakers.remove(&self.stream_id);
            st.proto.close_or_cancel_stream(self.stream_id);
            st.wake_slot_waiters();
            if st.proto.has_pending_tx()
                || ((st.shutdown || st.proto.is_closed_or_draining())
                    && st.proto.active_stream_count() == 0)
            {
                st.wake_driver();
            }
        }
    }
}

impl Drop for H2ResponseStream {
    fn drop(&mut self) {
        self.finish_local();
    }
}

/// 独立持有读半部与缓冲所有权的读取辅助协程，配合 `Pin::set` 保证在途读永不被 `select` 取消。
async fn read_net_chunk<R: AsyncRead + Unpin>(
    mut rx: R,
    mut buf: Vec<u8>,
) -> (io::Result<usize>, R, Vec<u8>) {
    buf.clear();
    let BufResult(res, buf) = rx.read(buf).await;
    (res, rx, buf)
}

/// 等待外部流产生新出站帧、窗口更新、取消或关闭信号。
async fn wait_driver_wakeup(shared: &UnsafeCell<H2Shared>) {
    std::future::poll_fn(|cx| {
        // SAFETY: 单线程同步检查是否有待发数据或可退出条件，返回前释放借用。
        // 注意：收到 GOAWAY 但仍有活跃流时绝不能立即返回 Ready，否则单线程执行器会 100% CPU 活锁！
        let st = unsafe { &mut *shared.get() };
        if st.proto.has_pending_tx()
            || ((st.shutdown || st.proto.is_closed_or_draining())
                && st.proto.active_stream_count() == 0)
        {
            return Poll::Ready(());
        }
        st.driver_waker = Some(cx.waker().clone());
        Poll::Pending
    })
    .await;
}

async fn flush_h2_tx<W: AsyncWrite + Unpin>(
    tx: &mut W,
    tls: &mut Option<TlsCodec>,
    shared: &UnsafeCell<H2Shared>,
) -> Result<(), H2Error> {
    if let Some(codec) = tls.as_mut() {
        {
            // SAFETY: 单线程同步借用出站明文切片写入内存 BIO 后立即清空并释放借用，零 Vec 移交与重分配。
            let st = unsafe { &mut *shared.get() };
            let plain_tx = st.proto.tx_slice();
            if !plain_tx.is_empty() {
                codec
                    .write_plaintext(plain_tx)
                    .map_err(|e| H2Error::Io(e.to_string()))?;
                st.proto.clear_tx();
            }
        }
        if codec.has_pending_tx() {
            let cipher = codec.take_tx_ciphertext();
            let BufResult(res, sent) = tx.write_all(cipher).await;
            codec.recycle_tx_ciphertext(sent);
            res.map_err(|e| H2Error::Io(e.to_string()))?;
            tx.flush().await.map_err(|e| H2Error::Io(e.to_string()))?;
        }
    } else {
        let plain_tx = {
            // SAFETY: 单线程同步取出出站帧字节，绝不跨 `.await` 借用 `shared`。
            unsafe { (&mut *shared.get()).proto.take_tx() }
        };
        if !plain_tx.is_empty() {
            let BufResult(res, sent) = tx.write_all(plain_tx).await;
            // SAFETY: 单线程同步将写完的出站缓冲区归还 `H2Proto` 复用容量（先归还缓冲再传播错误）。
            unsafe { (&mut *shared.get()).proto.recycle_tx(sent) };
            res.map_err(|e| H2Error::Io(e.to_string()))?;
            tx.flush().await.map_err(|e| H2Error::Io(e.to_string()))?;
        }
    }

    Ok(())
}

/// 驱动单条 HTTP/2 多路复用连接的全生命周期协程（无 `spawn`、无 `dyn Future`、永不取消在途读）。
pub async fn drive_h2_connection<R, W>(init: H2DriverInit<R, W>)
where
    R: AsyncRead + Unpin + 'static,
    W: AsyncWrite + Unpin + 'static,
{
    let H2DriverInit {
        shared,
        rx,
        mut tx,
        mut tls,
    } = init;

    // 若 TLS 握手末尾已携带服务端首包（如 SETTINGS 与 ServerFinished 粘包到达），先同步解密消费
    if let Some(codec) = tls.as_mut()
        && let Err(e) = drain_tls_into_proto(codec, &shared)
    {
        finish_driver_with_error(&shared, e);
        return;
    }

    // 启动持久化在途读 Future（后续仅在 Ready 后用 Pin::set 重置，永不在 select 另一侧唤醒时取消）
    let mut rx_fut = pin!(read_net_chunk(rx, Vec::with_capacity(NET_READ_BUF_SIZE)));

    loop {
        if let Err(e) = flush_h2_tx(&mut tx, &mut tls, &shared).await {
            finish_driver_with_error(&shared, e);
            return;
        }

        let should_graceful_exit = {
            // SAFETY: 单线程同步检查退出条件。
            let st = unsafe { &*shared.get() };
            st.shutdown && st.proto.active_stream_count() == 0
        };
        if should_graceful_exit {
            {
                // SAFETY: 单线程同步排入优雅 GOAWAY 帧。
                unsafe { (&mut *shared.get()).proto.send_graceful_goaway() };
            }
            let _ = flush_h2_tx(&mut tx, &mut tls, &shared).await;
            if let Some(codec) = tls.as_mut() {
                let _ = codec.shutdown_step();
                let _ = flush_h2_tx(&mut tx, &mut tls, &shared).await;
            }
            mark_driver_exited(&shared);
            return;
        }

        let is_fatal = {
            // SAFETY: 单线程同步检查致命状态。
            let st = unsafe { &*shared.get() };
            st.proto.is_closed_or_draining() && st.proto.active_stream_count() == 0
        };
        if is_fatal {
            mark_driver_exited(&shared);
            return;
        }

        let wake_fut = pin!(wait_driver_wakeup(&shared));
        match select(rx_fut.as_mut(), wake_fut).await {
            Either::Left(((read_res, rx_back, mut net_buf), _)) => match read_res {
                Ok(0) => {
                    if let Some(codec) = tls.as_mut() {
                        codec.set_rx_eof();
                        let _ = drain_tls_into_proto(codec, &shared);
                    }
                    finish_driver_with_error(&shared, H2Error::ConnectionClosed);
                    return;
                }
                Ok(n) => {
                    net_buf.truncate(n);
                    let feed_res = if let Some(codec) = tls.as_mut() {
                        // 零拷贝交换底层密文缓冲区指针（避免 `net_buf -> BioBuf` 二次拷贝）
                        codec.push_rx_ciphertext_buf(&mut net_buf);
                        if net_buf.capacity() < NET_READ_BUF_SIZE {
                            net_buf.reserve(NET_READ_BUF_SIZE);
                        }
                        drain_tls_into_proto(codec, &shared)
                    } else {
                        feed_plaintext_to_proto(&shared, &net_buf[..n])
                    };

                    // 立即重置下一次读，避免下轮挂起漏收
                    rx_fut.set(read_net_chunk(rx_back, net_buf));

                    match feed_res {
                        Ok(should_yield) => {
                            // 若本轮已唤醒流消费者（产出满 64 KiB 对齐页 / 响应头 / END_STREAM）或本地空闲页见底，
                            // 协作让出一次给下载消费协程与集中写入协程，及时消费对齐页、从 MemPool 补页并合并 WINDOW_UPDATE
                            if should_yield {
                                crate::utils::future::yield_now().await;
                            }
                        }
                        Err(e) => {
                            let _ = flush_h2_tx(&mut tx, &mut tls, &shared).await;
                            finish_driver_with_error(&shared, e);
                            return;
                        }
                    }
                }
                Err(e) => {
                    finish_driver_with_error(&shared, H2Error::Io(e.to_string()));
                    return;
                }
            },
            Either::Right(((), _)) => {
                // `rx_fut` 未被取消或释放，继续循环刷出新入队的出站帧并重新轮询 `rx_fut`
            }
        }
    }
}

/// 将 BoringSSL 解密后的明文零中转直接喂入 `H2Proto` 流式帧解析器：
/// DATA 帧负载直接解密落入目标流的 4KB 地址对齐 [`PinData`] 内存页，彻底消除 `plain_scratch` 与 `rx_buf`。
fn drain_tls_into_proto(
    codec: &mut TlsCodec,
    shared: &UnsafeCell<H2Shared>,
) -> Result<bool, H2Error> {
    // SAFETY: 单线程同步解密并驱动 H2Proto，块结束即释放借用。
    let st = unsafe { &mut *shared.get() };
    let prev_can_open = st.proto.can_open_stream();
    let prev_draining = st.proto.is_closed_or_draining();
    let mut wakes = std::mem::take(&mut st.wakes_scratch);
    let res = st.proto.receive_from_reader(&mut wakes, |dst| {
        match codec
            .read_plaintext(dst)
            .map_err(|e| H2Error::Io(e.to_string()))?
        {
            TlsReadOutcome::Bytes(0) | TlsReadOutcome::WantRead => Ok(PlaintextPull::WantMore),
            TlsReadOutcome::Bytes(n) => Ok(PlaintextPull::Bytes(n)),
            TlsReadOutcome::Eof => Ok(PlaintextPull::Eof),
        }
    });
    // 即使随后遇到 EOF（如服务端末帧携带 END_STREAM 并紧接 TLS close_notify），也须先唤醒已就绪的流
    let mut should_yield = false;
    if res.is_ok() {
        should_yield = st.apply_wakes(&wakes) || st.proto.should_yield_for_free_pages();
        if st.proto.can_open_stream() != prev_can_open
            || st.proto.is_closed_or_draining() != prev_draining
        {
            st.wake_slot_waiters();
        }
    }
    wakes.clear();
    st.wakes_scratch = wakes;

    match res {
        Ok(true) => Err(H2Error::ConnectionClosed),
        Ok(false) => Ok(should_yield),
        Err(e) => Err(e),
    }
}

fn feed_plaintext_to_proto(shared: &UnsafeCell<H2Shared>, bytes: &[u8]) -> Result<bool, H2Error> {
    // SAFETY: 单线程同步喂入明文字节至 H2Proto 并复用 `wakes_scratch` 唤醒受影响的响应流，块结束即释放借用。
    let st = unsafe { &mut *shared.get() };
    let prev_can_open = st.proto.can_open_stream();
    let prev_draining = st.proto.is_closed_or_draining();
    let mut wakes = std::mem::take(&mut st.wakes_scratch);
    let res = st.proto.receive_bytes_into(bytes, &mut wakes);
    let mut should_yield = false;
    if res.is_ok() {
        should_yield = st.apply_wakes(&wakes) || st.proto.should_yield_for_free_pages();
        if st.proto.can_open_stream() != prev_can_open
            || st.proto.is_closed_or_draining() != prev_draining
        {
            st.wake_slot_waiters();
        }
    }
    wakes.clear();
    st.wakes_scratch = wakes;
    res.map(|()| should_yield)
}

fn finish_driver_with_error(shared: &UnsafeCell<H2Shared>, err: H2Error) {
    // SAFETY: 单线程同步标记退出并通知所有等待流与槽位等待者。
    let st = unsafe { &mut *shared.get() };
    st.proto.on_transport_closed(err);
    st.driver_exited = true;
    st.wake_all_streams();
    st.wake_slot_waiters();
}

fn mark_driver_exited(shared: &UnsafeCell<H2Shared>) {
    // SAFETY: 单线程同步标记正常退出并唤醒可能残留的等待流与槽位等待者。
    let st = unsafe { &mut *shared.get() };
    st.driver_exited = true;
    st.wake_all_streams();
    st.wake_slot_waiters();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::h2::frame::{ErrorCode, write_goaway_frame};
    use std::future::Future;
    use std::task::Context;

    #[test]
    fn wait_driver_wakeup_does_not_livelock_on_goaway_with_active_stream() {
        let mut proto = H2Proto::new(H2Config::default());
        let sid = proto
            .open_request_stream([(b":method".as_slice(), b"GET".as_slice())])
            .unwrap();
        let _ = proto.take_tx();

        // 服务端发送优雅 GOAWAY(last_stream_id = 1)，此时流 1 仍活跃
        let mut goaway = Vec::new();
        write_goaway_frame(&mut goaway, sid, ErrorCode::NoError, b"");
        proto.receive_bytes(&goaway).unwrap();
        assert!(proto.is_closed_or_draining());
        assert_eq!(proto.active_stream_count(), 1);

        let shared = UnsafeCell::new(H2Shared {
            proto: Box::new(proto),
            stream_wakers: HashMap::new(),
            slot_waiters: Vec::new(),
            wakes_scratch: Vec::with_capacity(8),
            driver_waker: None,
            shutdown: false,
            driver_exited: false,
        });

        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        // 活跃流尚未关闭时，wait_driver_wakeup 必须返回 Pending（严禁返回 Ready 导致单线程 100% CPU 活锁）
        {
            let mut fut = pin!(wait_driver_wakeup(&shared));
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        }

        // 关闭最后一条活跃流后，wait_driver_wakeup 应立即返回 Ready 促使驱动退出
        unsafe { (&mut *shared.get()).proto.close_or_cancel_stream(sid) };
        let mut fut2 = pin!(wait_driver_wakeup(&shared));
        assert!(matches!(fut2.as_mut().poll(&mut cx), Poll::Ready(())));
    }

    #[test]
    fn h2_send_request_enforces_builtin_header_overrides() {
        use crate::headers_dsl::dsl::{custom, inner};
        use crate::headers_dsl::{HeaderPlan, InnerHeader, Pseudo};
        use crate::transport::h2::frame::{FRAME_HEADER_LEN, Frame, FrameHeader, parse_frame};
        use crate::transport::h2::hpack::HpackDecoder;

        let mut proto = H2Proto::new(H2Config::default());
        let _ = proto.take_tx(); // 清空前言与初始 SETTINGS

        let shared = Rc::new(UnsafeCell::new(H2Shared {
            proto: Box::new(proto),
            stream_wakers: HashMap::new(),
            slot_waiters: Vec::new(),
            wakes_scratch: Vec::with_capacity(8),
            driver_waker: None,
            shutdown: false,
            driver_exited: false,
        }));
        let handle = H2ClientHandle {
            shared: Rc::clone(&shared),
        };
        let uri: Uri = "https://real.example.com:8443/path?q=1".parse().unwrap();
        let plan = HeaderPlan::builder()
            .pseudo_order([
                Pseudo::Method,
                Pseudo::Path,
                Pseudo::Authority,
                Pseudo::Scheme,
            ])
            .slots([
                custom("Host", "spoof.example.com"),
                custom("Connection", "keep-alive"),
                custom("TE", "gzip"),
                custom("TE", "trailers"),
                custom("User-Agent", "CustomUA/1.0"),
                custom("Cookie", "custom=1"),
                custom("X-Trace", "t1"),
                inner(InnerHeader::RemainingInner),
            ])
            .build();
        let req_headers = RequestHeaders::from_plan(plan);

        let mut dec = HpackDecoder::default();

        // 1. 显式 UA 与非空 CookieJar 值必须强制覆盖自定义头，且伪头部遵循 DSL 声明顺序
        let _s1 = handle
            .send_request(
                &uri,
                &req_headers,
                Some(b"jar=42; theme=dark"),
                Some("ExplicitUA/2.0"),
            )
            .unwrap();
        let tx1 = unsafe { (&mut *shared.get()).proto.take_tx() };
        let hdr1 = FrameHeader::parse(tx1[..FRAME_HEADER_LEN].try_into().unwrap());
        let Frame::Headers {
            header_block_fragment,
            ..
        } = parse_frame(hdr1, &tx1[FRAME_HEADER_LEN..FRAME_HEADER_LEN + hdr1.length as usize])
            .unwrap()
        else {
            panic!("预期 HEADERS 帧");
        };
        let decoded1 = dec.decode(header_block_fragment).unwrap();
        let pseudos1: Vec<&[u8]> = decoded1
            .iter()
            .take(4)
            .map(|(k, _)| k.as_slice())
            .collect();
        assert_eq!(
            pseudos1,
            vec![
                b":method".as_slice(),
                b":path",
                b":authority",
                b":scheme"
            ]
        );
        assert!(decoded1.contains(&(b":authority".to_vec(), b"real.example.com:8443".to_vec())));
        assert!(!decoded1.iter().any(|(k, _)| k == b"host" || k == b"connection"));
        assert!(decoded1.contains(&(b"te".to_vec(), b"trailers".to_vec())));
        assert!(!decoded1.contains(&(b"te".to_vec(), b"gzip".to_vec())));
        assert_eq!(
            decoded1.iter().filter(|(k, _)| k == b"user-agent").count(),
            1
        );
        assert!(decoded1.contains(&(b"user-agent".to_vec(), b"ExplicitUA/2.0".to_vec())));
        assert_eq!(decoded1.iter().filter(|(k, _)| k == b"cookie").count(), 2);
        assert!(decoded1.contains(&(b"cookie".to_vec(), b"jar=42".to_vec())));
        assert!(decoded1.contains(&(b"cookie".to_vec(), b"theme=dark".to_vec())));
        assert!(decoded1.contains(&(b"x-trace".to_vec(), b"t1".to_vec())));

        // 2. 未配置显式 UA 且无 CookieJar 值时，允许保留自定义 UA 与 Cookie
        let _s2 = handle.send_request(&uri, &req_headers, None, None).unwrap();
        let tx2 = unsafe { (&mut *shared.get()).proto.take_tx() };
        let hdr2 = FrameHeader::parse(tx2[..FRAME_HEADER_LEN].try_into().unwrap());
        let Frame::Headers {
            header_block_fragment,
            ..
        } = parse_frame(hdr2, &tx2[FRAME_HEADER_LEN..FRAME_HEADER_LEN + hdr2.length as usize])
            .unwrap()
        else {
            panic!("预期 HEADERS 帧");
        };
        let decoded2 = dec.decode(header_block_fragment).unwrap();
        assert!(decoded2.contains(&(b"user-agent".to_vec(), b"CustomUA/1.0".to_vec())));
        assert!(decoded2.contains(&(b"cookie".to_vec(), b"custom=1".to_vec())));

        // 3. 含控制字符的 Cookie 必须拒绝
        let empty = RequestHeaders::default();
        assert!(matches!(
            handle.send_request(&uri, &empty, Some(b"bad\r\ncookie"), None),
            Err(H2Error::InvalidHeader(_))
        ));
    }
}
