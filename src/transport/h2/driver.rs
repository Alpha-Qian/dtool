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
use http::{HeaderName, HeaderValue, Uri};
use smallvec::SmallVec;

use super::proto::{H2Proto, H2ResponseHead, ProtoWake};
use super::{H2Config, H2Error};
use crate::transport::http_methods::DEFAULT_USER_AGENT;
use crate::transport::tls::{TlsCodec, TlsReadOutcome};

const NET_READ_BUF_SIZE: usize = 64 * 1024;
const TLS_PLAIN_CHUNK_SIZE: usize = 32 * 1024;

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

    fn wake_stream(&mut self, stream_id: u32) {
        if let Some(w) = self.stream_wakers.remove(&stream_id) {
            w.wake();
        }
    }

    fn wake_all_streams(&mut self) {
        for (_, w) in self.stream_wakers.drain() {
            w.wake();
        }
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

    fn apply_wakes(&mut self, wakes: &[ProtoWake]) {
        for &w in wakes {
            match w {
                ProtoWake::Stream(sid) => self.wake_stream(sid),
                ProtoWake::AllStreams => self.wake_all_streams(),
            }
        }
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

    /// 在本连接上发起一次 HTTP/2 GET 请求并返回对应的响应流句柄。
    ///
    /// 自动按 RFC 9113 §8.3.1 构造 `:method` / `:scheme` / `:authority` / `:path` 伪头，
    /// 剥离 HTTP/1.1 逐跳连接头（`connection`/`keep-alive`/`transfer-encoding`/`upgrade`/`host`），
    /// 并补齐缺省 `user-agent` 与可选 `cookie`。
    pub fn send_request(
        &self,
        uri: &Uri,
        extra_headers: &[(HeaderName, HeaderValue)],
        cookie_header: Option<&[u8]>,
        default_user_agent: Option<&str>,
    ) -> Result<H2ResponseStream, H2Error> {
        let authority: &[u8] = if let Some((_, custom_host)) = extra_headers
            .iter()
            .find(|(name, _)| *name == http::header::HOST)
        {
            custom_host.as_bytes()
        } else {
            uri.authority()
                .ok_or(H2Error::InvalidUrl)?
                .as_str()
                .as_bytes()
        };
        let scheme = uri.scheme_str().unwrap_or("https").as_bytes();
        let path = uri
            .path_and_query()
            .map_or("/", |pq| pq.as_str())
            .as_bytes();

        let mut req_headers: SmallVec<[(&[u8], &[u8]); 16]> = SmallVec::new();
        req_headers.push((b":method", b"GET"));
        req_headers.push((b":scheme", scheme));
        req_headers.push((b":authority", authority));
        req_headers.push((b":path", path));

        let mut has_ua = false;
        let mut has_cookie = false;
        for (name, value) in extra_headers {
            let n = name.as_str();
            // RFC 9113 §8.2.2：禁止在 HTTP/2 中发送逐跳连接头；`host` 由 `:authority` 取代
            if n.eq_ignore_ascii_case("host")
                || n.eq_ignore_ascii_case("connection")
                || n.eq_ignore_ascii_case("keep-alive")
                || n.eq_ignore_ascii_case("proxy-connection")
                || n.eq_ignore_ascii_case("transfer-encoding")
                || n.eq_ignore_ascii_case("upgrade")
            {
                continue;
            }
            if *name == http::header::USER_AGENT {
                has_ua = true;
            }
            if *name == http::header::COOKIE {
                has_cookie = true;
            }
            // http::HeaderName 保证全小写 ASCII
            req_headers.push((n.as_bytes(), value.as_bytes()));
        }

        if !has_ua {
            let ua = default_user_agent.unwrap_or(DEFAULT_USER_AGENT);
            if ua.bytes().any(|b| b == b'\r' || b == b'\n') {
                return Err(H2Error::InvalidHeader("User-Agent 包含非法换行控制字符"));
            }
            req_headers.push((b"user-agent", ua.as_bytes()));
        }

        if !has_cookie
            && let Some(cookie) = cookie_header
            && !cookie.is_empty()
        {
            req_headers.push((b"cookie", cookie));
        }

        let stream_id = {
            // SAFETY: 单线程同步开启流并将 HEADERS 帧压入 tx_buf，块结束释放借用。
            let st = unsafe { &mut *self.shared.get() };
            if st.driver_exited {
                return Err(H2Error::ConnectionClosed);
            }
            let sid = st.proto.open_request_stream(req_headers)?;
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

    let mut plain_scratch = vec![0u8; TLS_PLAIN_CHUNK_SIZE];

    // 若 TLS 握手末尾已携带服务端首包（如 SETTINGS 与 ServerFinished 粘包到达），先同步解密消费
    if let Some(codec) = tls.as_mut()
        && let Err(e) = drain_tls_into_proto(codec, &mut plain_scratch, &shared)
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
            Either::Left(((read_res, rx_back, net_buf), _)) => match read_res {
                Ok(0) => {
                    if let Some(codec) = tls.as_mut() {
                        codec.set_rx_eof();
                        let _ = drain_tls_into_proto(codec, &mut plain_scratch, &shared);
                    }
                    finish_driver_with_error(&shared, H2Error::ConnectionClosed);
                    return;
                }
                Ok(n) => {
                    let feed_res = if let Some(codec) = tls.as_mut() {
                        codec.push_rx_ciphertext(&net_buf[..n]);
                        drain_tls_into_proto(codec, &mut plain_scratch, &shared)
                    } else {
                        feed_plaintext_to_proto(&shared, &net_buf[..n])
                    };

                    // 立即重置下一次读，避免下轮挂起漏收
                    rx_fut.set(read_net_chunk(rx_back, net_buf));

                    if let Err(e) = feed_res {
                        let _ = flush_h2_tx(&mut tx, &mut tls, &shared).await;
                        finish_driver_with_error(&shared, e);
                        return;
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

fn drain_tls_into_proto(
    codec: &mut TlsCodec,
    plain_scratch: &mut [u8],
    shared: &UnsafeCell<H2Shared>,
) -> Result<(), H2Error> {
    loop {
        match codec
            .read_plaintext(plain_scratch)
            .map_err(|e| H2Error::Io(e.to_string()))?
        {
            TlsReadOutcome::Bytes(0) | TlsReadOutcome::WantRead => return Ok(()),
            TlsReadOutcome::Bytes(n) => {
                feed_plaintext_to_proto(shared, &plain_scratch[..n])?;
            }
            TlsReadOutcome::Eof => {
                return Err(H2Error::ConnectionClosed);
            }
        }
    }
}

fn feed_plaintext_to_proto(shared: &UnsafeCell<H2Shared>, bytes: &[u8]) -> Result<(), H2Error> {
    // SAFETY: 单线程同步喂入明文字节至 H2Proto 并复用 `wakes_scratch` 唤醒受影响的响应流，块结束即释放借用。
    let st = unsafe { &mut *shared.get() };
    let prev_can_open = st.proto.can_open_stream();
    let prev_draining = st.proto.is_closed_or_draining();
    let mut wakes = std::mem::take(&mut st.wakes_scratch);
    let res = st.proto.receive_bytes_into(bytes, &mut wakes);
    if res.is_ok() {
        st.apply_wakes(&wakes);
        if st.proto.can_open_stream() != prev_can_open
            || st.proto.is_closed_or_draining() != prev_draining
        {
            st.wake_slot_waiters();
        }
    }
    wakes.clear();
    st.wakes_scratch = wakes;
    res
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
}
