//! 基于 `quiche` 与 `compio::net::UdpSocket` 的无 `spawn` HTTP/3 多路复用驱动。
//!
//! 设计红线：
//! - 零 `compio::runtime::spawn`、零 `dyn Future`：[`connect_h3`] 返回 `(H3ClientHandle, H3DriverInit)`，
//!   由调用方通过 [`drive_h3_connection`] 与业务协程并发轮询；
//! - 持久化不取消 UDP 接收：通过 `std::pin::pin!` + `Pin::set` 复用在途 [`recv_dgram`] Future，
//!   绝不在 `select` 定时器或命令唤醒时取消 IOCP / `io_uring` `recv_from`，避免丢失 QUIC 数据报；
//! - 严格遵守 `UnsafeCell` 借用红线：任何对 [`H3Shared`] 的借用都在同步代码块内完成并立即释放。

use std::cell::UnsafeCell;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use compio::buf::BufResult;
use compio::net::UdpSocket;
use futures::future::{Either, select};
use http::{HeaderName, HeaderValue, Uri};
use quiche::h3::NameValue;
use slab::Slab;

use super::{H3Config, H3Error};
use crate::transport::http_methods::DEFAULT_USER_AGENT;
use crate::transport::tls::{TlsConfig, build_boring_ssl_context_builder, strip_host_brackets};

/// RFC 9114 §8.1 HTTP/3 应用层错误码
const H3_NO_ERROR: u64 = 0x0100;
const H3_REQUEST_CANCELLED: u64 = 0x010c;

const MAX_UDP_RECV_SIZE: usize = 65_535;
const MAX_UDP_SEND_SIZE: usize = 1350;
/// 单条 H3 流应用层未读缓存高水位（达到时暂停 `recv_body`，利用 QUIC 原生流控向对端施加背压）
const STREAM_HIGH_WATER_MARK: usize = 2 * 1024 * 1024;
const RECV_BODY_SCRATCH_SIZE: usize = 64 * 1024;

/// 已解码完成的 HTTP/3 响应头。
#[derive(Debug, Clone)]
pub struct H3ResponseHead {
    pub status: u16,
    pub headers: Vec<(String, Vec<u8>)>,
}

/// 单条 HTTP/3 客户端流的生命周期状态机（互斥变体）。
#[derive(Debug)]
enum StreamState {
    /// 已提交请求命令，等待驱动调用 `h3_conn.send_request` 分配 QUIC Stream ID
    PendingOpen,
    /// 已发送请求，等待最终（非 1xx）响应头
    AwaitingHeaders { stream_id: u64 },
    /// 已收到最终响应头，正在接收 DATA 响应体
    Streaming { stream_id: u64 },
    /// 远端已正常结束流（FIN）
    RemoteFinished { stream_id: u64 },
    /// 流被重置或发生不可恢复错误
    Failed(H3Error),
}

struct H3StreamSlot {
    /// 单调递增代数，防止 `Slab` 槽位复用导致 `pending_opens` ABA 串流
    generation: u64,
    state: StreamState,
    response_head: Option<H3ResponseHead>,
    data_queue: VecDeque<Vec<u8>>,
    buffered_bytes: usize,
    /// 因超过单流缓冲高水位暂缓调用 `recv_body` 的标记
    readable_pending: bool,
    waker: Option<Waker>,
}

struct PendingRequest {
    slot_id: usize,
    generation: u64,
    headers: Vec<quiche::h3::Header>,
}

/// 同一 QUIC+HTTP/3 连接内由 [`H3ClientHandle`]、各 [`H3ResponseStream`] 与 [`drive_h3_connection`] 共享的同步状态。
pub(crate) struct H3Shared {
    slots: Slab<H3StreamSlot>,
    next_generation: u64,
    /// QUIC Stream ID -> `slots` 槽位索引
    stream_to_slot: HashMap<u64, usize>,
    pending_opens: VecDeque<PendingRequest>,
    /// 当 `h3_conn.send_request` 触发 `StreamBlocked` / `StreamLimit` 时置位，
    /// 直到收到新 UDP 数据报、超时或流结束释放信用后再清零，防止单线程执行器 100% CPU 活锁
    pending_opens_blocked: bool,
    pending_cancels: Vec<u64>,
    /// 剩余可并发新建的双向流信用估算（随驱动实时同步 `quic_conn.peer_streams_left_bidi()`）
    peer_streams_left_bidi: u64,
    goaway_received: bool,
    shutdown: bool,
    driver_exited: bool,
    fatal_error: Option<H3Error>,
    driver_waker: Option<Waker>,
}

impl H3Shared {
    fn wake_driver(&mut self) {
        if let Some(w) = self.driver_waker.take() {
            w.wake();
        }
    }

    fn wake_slot(&mut self, slot_id: usize) {
        if let Some(slot) = self.slots.get_mut(slot_id)
            && let Some(w) = slot.waker.take()
        {
            w.wake();
        }
    }

    fn wake_all_slots(&mut self) {
        for (_, slot) in self.slots.iter_mut() {
            if let Some(w) = slot.waker.take() {
                w.wake();
            }
        }
    }

    fn fail_all_active(&mut self, err: H3Error) {
        if self.fatal_error.is_none() {
            self.fatal_error = Some(err.clone());
        }
        self.pending_opens.clear();
        for (_, slot) in self.slots.iter_mut() {
            if !matches!(
                slot.state,
                StreamState::RemoteFinished { .. } | StreamState::Failed(_)
            ) {
                slot.state = StreamState::Failed(err.clone());
            }
        }
        self.driver_exited = true;
        self.wake_all_slots();
    }
}

/// 启动 [`drive_h3_connection`] 所需的纯数据初始化包（零 `dyn Future`；对大型 `quiche` 状态机装箱以控制异步帧栈尺寸）。
pub struct H3DriverInit {
    shared: Rc<UnsafeCell<H3Shared>>,
    sock: UdpSocket,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    quic_conn: Box<quiche::Connection>,
    h3_conn: Box<quiche::h3::Connection>,
}

/// 单条 QUIC+HTTP/3 多路复用连接的客户端句柄（廉价 `Clone`）。
#[derive(Clone)]
pub struct H3ClientHandle {
    shared: Rc<UnsafeCell<H3Shared>>,
}

impl H3ClientHandle {
    /// 检查当前 HTTP/3 连接是否可继续复用并发开启新流。
    pub fn can_open_stream(&self) -> bool {
        // SAFETY: 单线程同步只读检查。
        let st = unsafe { &*self.shared.get() };
        !st.driver_exited
            && !st.shutdown
            && !st.goaway_received
            && st.fatal_error.is_none()
            && st.peer_streams_left_bidi > st.pending_opens.len() as u64
    }

    /// 当前活跃流数量。
    pub fn active_stream_count(&self) -> usize {
        // SAFETY: 单线程同步只读查询。
        unsafe { (&*self.shared.get()).slots.len() }
    }

    /// 连接是否已关闭或收到 GOAWAY。
    pub fn is_closed_or_draining(&self) -> bool {
        // SAFETY: 单线程同步只读查询。
        let st = unsafe { &*self.shared.get() };
        st.driver_exited || st.shutdown || st.goaway_received || st.fatal_error.is_some()
    }

    /// 底层 QUIC/H3 驱动协程是否已完全退出。
    pub fn is_driver_exited(&self) -> bool {
        // SAFETY: 单线程同步只读查询。
        unsafe { (&*self.shared.get()).driver_exited }
    }

    /// 请求底层 QUIC+HTTP/3 驱动在活跃流排空后优雅关闭连接并退出。
    pub fn request_shutdown(&self) {
        // SAFETY: 单线程同步置位关闭标志并唤醒驱动。
        let st = unsafe { &mut *self.shared.get() };
        st.shutdown = true;
        st.wake_driver();
    }

    /// 在本 HTTP/3 连接上发起 GET 请求并返回响应流句柄。
    ///
    /// 内置协议头始终强制覆盖自定义头：
    /// - 强制按 URI 构造 `:method` / `:scheme` / `:authority` / `:path` 伪头；
    /// - 剥离 `host` 与逐跳连接头（`connection`/`keep-alive`/`proxy-connection`/`transfer-encoding`/`upgrade` 及非 `trailers` 的 `te`）；
    /// - 当 `default_user_agent` 为 `Some` 时强制覆盖自定义 `user-agent`（为 `None` 时允许自定义 UA，均缺省则补 `DEFAULT_USER_AGENT`）；
    /// - 当 `cookie_header` 非空时强制覆盖自定义 `cookie`（为空或 `None` 时保留自定义 `cookie`）。
    pub fn send_request(
        &self,
        uri: &Uri,
        extra_headers: &[(HeaderName, HeaderValue)],
        cookie_header: Option<&[u8]>,
        default_user_agent: Option<&str>,
    ) -> Result<H3ResponseStream, H3Error> {
        let authority: &[u8] = uri
            .authority()
            .ok_or(H3Error::InvalidUrl)?
            .as_str()
            .as_bytes();
        let path = uri
            .path_and_query()
            .map_or("/", |pq| pq.as_str())
            .as_bytes();

        if let Some(ua) = default_user_agent
            && ua.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(H3Error::InvalidHeader("User-Agent 包含非法控制字符"));
        }
        let jar_cookie = cookie_header.filter(|c| !c.is_empty());
        if let Some(cookie) = jar_cookie
            && cookie.iter().any(|&b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(H3Error::InvalidHeader("Cookie 包含非法控制字符"));
        }

        let mut h3_headers = Vec::with_capacity(extra_headers.len() + 6);
        h3_headers.push(quiche::h3::Header::new(b":method", b"GET"));
        h3_headers.push(quiche::h3::Header::new(b":scheme", b"https"));
        h3_headers.push(quiche::h3::Header::new(b":authority", authority));
        h3_headers.push(quiche::h3::Header::new(b":path", path));

        let has_explicit_ua = default_user_agent.is_some();
        let has_jar_cookie = jar_cookie.is_some();
        let mut has_custom_ua = false;
        for (name, value) in extra_headers {
            let n = name.as_str();
            // RFC 9114 §4.2：HTTP/3 禁止逐跳连接头（`te` 仅允许 `trailers`）；`host` 强制由 `:authority` 取代
            if n.eq_ignore_ascii_case("host")
                || n.eq_ignore_ascii_case("connection")
                || n.eq_ignore_ascii_case("keep-alive")
                || n.eq_ignore_ascii_case("proxy-connection")
                || n.eq_ignore_ascii_case("transfer-encoding")
                || n.eq_ignore_ascii_case("upgrade")
                || (n.eq_ignore_ascii_case("te") && !value.as_bytes().eq_ignore_ascii_case(b"trailers"))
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
            h3_headers.push(quiche::h3::Header::new(n.as_bytes(), value.as_bytes()));
        }

        if let Some(ua) = default_user_agent {
            h3_headers.push(quiche::h3::Header::new(b"user-agent", ua.as_bytes()));
        } else if !has_custom_ua {
            h3_headers.push(quiche::h3::Header::new(
                b"user-agent",
                DEFAULT_USER_AGENT.as_bytes(),
            ));
        }

        if let Some(cookie) = jar_cookie {
            h3_headers.push(quiche::h3::Header::new(b"cookie", cookie));
        }

        let slot_id = {
            // SAFETY: 单线程同步插入新流槽位并压入发送请求队列。
            let st = unsafe { &mut *self.shared.get() };
            if st.driver_exited || st.shutdown {
                return Err(H3Error::ConnectionClosed);
            }
            if st.goaway_received {
                return Err(H3Error::GoAway);
            }
            if let Some(err) = &st.fatal_error {
                return Err(err.clone());
            }
            let generation = st.next_generation;
            st.next_generation = st.next_generation.wrapping_add(1);
            let sid = st.slots.insert(H3StreamSlot {
                generation,
                state: StreamState::PendingOpen,
                response_head: None,
                data_queue: VecDeque::new(),
                buffered_bytes: 0,
                readable_pending: false,
                waker: None,
            });
            st.pending_opens.push_back(PendingRequest {
                slot_id: sid,
                generation,
                headers: h3_headers,
            });
            st.wake_driver();
            sid
        };

        Ok(H3ResponseStream {
            shared: Rc::clone(&self.shared),
            slot_id,
            closed: false,
        })
    }
}

/// 单条 HTTP/3 响应流（支持异步读取响应头与响应体，提前 Drop 时自动发送 `STOP_SENDING` 不断连）。
pub struct H3ResponseStream {
    shared: Rc<UnsafeCell<H3Shared>>,
    slot_id: usize,
    closed: bool,
}

impl H3ResponseStream {
    /// 异步等待并取出最终（非 1xx）HTTP/3 响应头。
    pub async fn read_headers(&mut self) -> Result<H3ResponseHead, H3Error> {
        let shared = &self.shared;
        let slot_id = self.slot_id;
        let res = std::future::poll_fn(|cx| {
            // SAFETY: 单线程同步查询响应头或注册 Waker，返回前释放借用。
            let st = unsafe { &mut *shared.get() };
            let Some(slot) = st.slots.get_mut(slot_id) else {
                return Poll::Ready(Err(H3Error::ConnectionClosed));
            };
            if let Some(head) = slot.response_head.take() {
                return Poll::Ready(Ok(head));
            }
            match &slot.state {
                StreamState::Failed(err) => return Poll::Ready(Err(err.clone())),
                StreamState::RemoteFinished { .. } => {
                    return Poll::Ready(Err(H3Error::Protocol(
                        "HTTP/3 流在收到最终响应头前已结束".into(),
                    )));
                }
                StreamState::PendingOpen
                | StreamState::AwaitingHeaders { .. }
                | StreamState::Streaming { .. } => {}
            }
            if st.driver_exited {
                return Poll::Ready(Err(H3Error::ConnectionClosed));
            }
            slot.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;

        if res.is_err() {
            self.finish_local();
        }
        res
    }

    /// 异步读取最多 `max_bytes` 字节响应体并追加到 `dst`，返回实际读入字节数（`0` 表示干净 `FIN`）。
    pub async fn read_into_buf(
        &mut self,
        dst: &mut Vec<u8>,
        max_bytes: usize,
    ) -> Result<usize, H3Error> {
        if max_bytes == 0 {
            return Ok(0);
        }
        let shared = &self.shared;
        let slot_id = self.slot_id;
        let res = std::future::poll_fn(|cx| {
            // SAFETY: 单线程同步消费响应体缓冲并在水位回落后唤醒驱动继续 `recv_body`。
            let st = unsafe { &mut *shared.get() };
            let Some(slot) = st.slots.get_mut(slot_id) else {
                return Poll::Ready(Err(H3Error::ConnectionClosed));
            };

            let mut copied = 0usize;
            while copied < max_bytes {
                let Some(front) = slot.data_queue.front_mut() else {
                    break;
                };
                let need = max_bytes - copied;
                if front.len() <= need {
                    let chunk = slot.data_queue.pop_front().unwrap();
                    dst.extend_from_slice(&chunk);
                    copied += chunk.len();
                } else {
                    dst.extend_from_slice(&front[..need]);
                    front.copy_within(need.., 0);
                    front.truncate(front.len() - need);
                    copied += need;
                }
            }

            if copied > 0 {
                slot.buffered_bytes = slot.buffered_bytes.saturating_sub(copied);
                let need_drain =
                    slot.readable_pending && slot.buffered_bytes <= STREAM_HIGH_WATER_MARK / 2;
                if need_drain {
                    st.wake_driver();
                }
                return Poll::Ready(Ok(copied));
            }

            match &slot.state {
                StreamState::RemoteFinished { .. } => Poll::Ready(Ok(0)),
                StreamState::Failed(err) => Poll::Ready(Err(err.clone())),
                StreamState::PendingOpen
                | StreamState::AwaitingHeaders { .. }
                | StreamState::Streaming { .. } => {
                    if st.driver_exited {
                        Poll::Ready(Err(H3Error::ConnectionClosed))
                    } else {
                        slot.waker = Some(cx.waker().clone());
                        Poll::Pending
                    }
                }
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
            // SAFETY: 单线程同步清理槽位并在远端尚未 FIN 时排队发送 STOP_SENDING。
            let st = unsafe { &mut *self.shared.get() };
            if st.slots.contains(self.slot_id) {
                let slot = st.slots.remove(self.slot_id);
                match slot.state {
                    StreamState::AwaitingHeaders { stream_id }
                    | StreamState::Streaming { stream_id } => {
                        st.stream_to_slot.remove(&stream_id);
                        st.pending_cancels.push(stream_id);
                        st.pending_opens_blocked = false;
                        st.wake_driver();
                    }
                    StreamState::RemoteFinished { stream_id } => {
                        st.stream_to_slot.remove(&stream_id);
                        st.pending_opens_blocked = false;
                        if (st.shutdown || st.goaway_received) && st.slots.is_empty() {
                            st.wake_driver();
                        }
                    }
                    StreamState::PendingOpen => {
                        // 立即从待发队列中清除本槽位，彻底杜绝 Slab 索引复用导致的 ABA 串流
                        let removed_gen = slot.generation;
                        st.pending_opens
                            .retain(|r| !(r.slot_id == self.slot_id && r.generation == removed_gen));
                        if (st.shutdown || st.goaway_received) && st.slots.is_empty() {
                            st.wake_driver();
                        }
                    }
                    StreamState::Failed(_) => {
                        st.pending_opens_blocked = false;
                        if (st.shutdown || st.goaway_received) && st.slots.is_empty() {
                            st.wake_driver();
                        }
                    }
                }
            }
        }
    }
}

impl Drop for H3ResponseStream {
    fn drop(&mut self) {
        self.finish_local();
    }
}

/// 持久化 UDP 接收辅助协程，配合 `Pin::set` 避免在途 `recv_from` 被 `select` 取消。
async fn recv_dgram(
    sock: UdpSocket,
    mut buf: Vec<u8>,
) -> (io::Result<(usize, SocketAddr)>, UdpSocket, Vec<u8>) {
    buf.clear();
    let BufResult(res, buf) = sock.recv_from(buf).await;
    (res, sock, buf)
}

async fn flush_quic_packets(
    sock: &UdpSocket,
    quic_conn: &mut quiche::Connection,
    out_buf: &mut Vec<u8>,
) -> Result<(), H3Error> {
    loop {
        if out_buf.len() < MAX_UDP_SEND_SIZE {
            out_buf.resize(MAX_UDP_SEND_SIZE, 0);
        }
        let (written, send_info) = match quic_conn.send(out_buf) {
            Ok(v) => v,
            Err(quiche::Error::Done) => return Ok(()),
            Err(e) => return Err(H3Error::Quic(e.to_string())),
        };
        let pkt = out_buf[..written].to_vec();
        let BufResult(res, _) = sock.send_to(pkt, send_info.to).await;
        res.map_err(|e| H3Error::Io(e.to_string()))?;
    }
}

/// 构建共享默认 BoringSSL 根证书配置的 `quiche::Config`。
pub(crate) fn build_quiche_client_config(
    tls_cfg: &TlsConfig,
    h3_cfg: &H3Config,
    ip_verify_target: Option<IpAddr>,
) -> Result<quiche::Config, H3Error> {
    let mut ssl_builder = build_boring_ssl_context_builder(tls_cfg, None)?;
    if !tls_cfg.danger_accept_invalid_certs
        && let Some(ip) = ip_verify_target
    {
        ssl_builder
            .verify_param_mut()
            .set_ip(ip)
            .map_err(|e| H3Error::Tls(e.to_string()))?;
    }

    let mut qcfg = quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, ssl_builder)
        .map_err(|e| H3Error::Quic(e.to_string()))?;
    qcfg.set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
        .map_err(|e| H3Error::Quic(e.to_string()))?;
    qcfg.verify_peer(!tls_cfg.danger_accept_invalid_certs);
    qcfg.set_max_idle_timeout(h3_cfg.max_idle_timeout_ms);
    qcfg.set_max_recv_udp_payload_size(MAX_UDP_RECV_SIZE);
    qcfg.set_max_send_udp_payload_size(MAX_UDP_SEND_SIZE);
    qcfg.set_initial_max_data(h3_cfg.initial_max_data);
    qcfg.set_initial_max_stream_data_bidi_local(h3_cfg.initial_max_stream_data_bidi_local);
    qcfg.set_initial_max_stream_data_bidi_remote(1024 * 1024);
    qcfg.set_initial_max_stream_data_uni(1024 * 1024);
    qcfg.set_initial_max_streams_bidi(h3_cfg.initial_max_streams_bidi);
    qcfg.set_initial_max_streams_uni(16);
    qcfg.set_disable_active_migration(true);

    Ok(qcfg)
}

/// 在 `compio::net::UdpSocket` 上异步完成 QUIC + HTTP/3 握手，返回客户端句柄与无 `spawn` 驱动初始化包。
pub async fn connect_h3(
    uri: &Uri,
    addrs: &[SocketAddr],
    tls_cfg: &TlsConfig,
    h3_cfg: &H3Config,
) -> Result<(H3ClientHandle, H3DriverInit), H3Error> {
    if !uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("https"))
    {
        return Err(H3Error::UnsupportedScheme(
            uri.scheme_str().unwrap_or("").to_string(),
        ));
    }
    let raw_host = uri.host().ok_or(H3Error::InvalidUrl)?;
    let clean_host = strip_host_brackets(raw_host);
    if clean_host.is_empty() {
        return Err(H3Error::InvalidUrl);
    }
    if addrs.is_empty() {
        return Err(H3Error::Io("DNS 未返回任何可用的目标地址".into()));
    }

    let parsed_ip = clean_host.parse::<IpAddr>().ok();
    let sni_name = if parsed_ip.is_some() {
        None
    } else {
        Some(clean_host)
    };

    let mut last_err: Option<H3Error> = None;

    for &peer_addr in addrs {
        match connect_h3_single(peer_addr, sni_name, parsed_ip, tls_cfg, h3_cfg).await {
            Ok(pair) => return Ok(pair),
            Err(e) => last_err = Some(e),
        }
    }

    Err(last_err.unwrap_or_else(|| H3Error::Handshake("无法建立任何 HTTP/3 QUIC 连接".into())))
}

#[inline(never)]
fn create_boxed_quic_connection(
    sni_name: Option<&str>,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    ip_verify_target: Option<IpAddr>,
    tls_cfg: &TlsConfig,
    h3_cfg: &H3Config,
) -> Result<Box<quiche::Connection>, H3Error> {
    let mut qcfg = build_quiche_client_config(tls_cfg, h3_cfg, ip_verify_target)?;
    let mut scid_bytes = [0u8; 16];
    boring::rand::rand_bytes(&mut scid_bytes).map_err(|e| H3Error::Tls(e.to_string()))?;
    let scid = quiche::ConnectionId::from_ref(&scid_bytes);
    let conn = quiche::connect(sni_name, &scid, local_addr, peer_addr, &mut qcfg)
        .map_err(|e| H3Error::Quic(e.to_string()))?;
    Ok(Box::new(conn))
}

#[inline(never)]
fn create_boxed_h3_connection(
    quic_conn: &mut quiche::Connection,
) -> Result<Box<quiche::h3::Connection>, H3Error> {
    let h3_proto_cfg =
        quiche::h3::Config::new().map_err(|e| H3Error::Protocol(format!("{e:?}")))?;
    let h3_conn = quiche::h3::Connection::with_transport(quic_conn, &h3_proto_cfg)
        .map_err(|e| H3Error::Protocol(format!("{e:?}")))?;
    Ok(Box::new(h3_conn))
}

async fn connect_h3_single(
    peer_addr: SocketAddr,
    sni_name: Option<&str>,
    ip_verify_target: Option<IpAddr>,
    tls_cfg: &TlsConfig,
    h3_cfg: &H3Config,
) -> Result<(H3ClientHandle, H3DriverInit), H3Error> {
    let bind_addr = match peer_addr {
        SocketAddr::V4(_) => SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)),
    };
    let sock = UdpSocket::bind(bind_addr)
        .await
        .map_err(|e| H3Error::Io(e.to_string()))?;
    let local_addr = sock.local_addr().map_err(|e| H3Error::Io(e.to_string()))?;

    let mut quic_conn = create_boxed_quic_connection(
        sni_name,
        local_addr,
        peer_addr,
        ip_verify_target,
        tls_cfg,
        h3_cfg,
    )?;

    let mut out_buf = vec![0u8; MAX_UDP_SEND_SIZE];
    flush_quic_packets(&sock, &mut quic_conn, &mut out_buf).await?;

    let mut recv_fut = pin!(recv_dgram(sock.clone(), Vec::with_capacity(MAX_UDP_RECV_SIZE)));

    while !quic_conn.is_established() {
        if quic_conn.is_closed() {
            return Err(H3Error::Handshake(format_quic_close_reason(&quic_conn)));
        }

        let wait_dur = quic_conn
            .timeout()
            .unwrap_or_else(|| Duration::from_millis(50));
        let timer_fut = pin!(compio::time::sleep(wait_dur));

        match select(recv_fut.as_mut(), timer_fut).await {
            Either::Left(((res, s, mut buf), _)) => match res {
                Ok((n, from)) => {
                    if from != peer_addr {
                        recv_fut.set(recv_dgram(s, buf));
                        continue;
                    }
                    let recv_info = quiche::RecvInfo {
                        from,
                        to: local_addr,
                    };
                    // RFC 9000 §5.2：损坏或无效的 UDP 数据报应当丢弃，仅在 `quic_conn.is_closed()` 时终止握手
                    let _ = quic_conn.recv(&mut buf[..n], recv_info);
                    recv_fut.set(recv_dgram(s, buf));
                    flush_quic_packets(&sock, &mut quic_conn, &mut out_buf).await?;
                }
                Err(e) => {
                    // Windows WSAECONNRESET (10054) 表示目标 UDP 端口不可达，立即返回以便快速回退
                    return Err(H3Error::Io(e.to_string()));
                }
            },
            Either::Right(((), _)) => {
                quic_conn.on_timeout();
                flush_quic_packets(&sock, &mut quic_conn, &mut out_buf).await?;
            }
        }
    }

    let h3_conn = create_boxed_h3_connection(&mut quic_conn)?;
    // 立即刷出 HTTP/3 Control + QPACK 单向流与 SETTINGS 帧
    flush_quic_packets(&sock, &mut quic_conn, &mut out_buf).await?;

    let initial_bidi_credit = quic_conn.peer_streams_left_bidi();
    let shared = Rc::new(UnsafeCell::new(H3Shared {
        slots: Slab::new(),
        next_generation: 1,
        stream_to_slot: HashMap::new(),
        pending_opens: VecDeque::new(),
        pending_opens_blocked: false,
        pending_cancels: Vec::new(),
        peer_streams_left_bidi: initial_bidi_credit,
        goaway_received: false,
        shutdown: false,
        driver_exited: false,
        fatal_error: None,
        driver_waker: None,
    }));

    let handle = H3ClientHandle {
        shared: Rc::clone(&shared),
    };
    let init = H3DriverInit {
        shared,
        sock,
        local_addr,
        peer_addr,
        quic_conn,
        h3_conn,
    };

    Ok((handle, init))
}

fn format_quic_close_reason(conn: &quiche::Connection) -> String {
    if let Some(err) = conn.peer_error() {
        format!(
            "对端关闭 QUIC 连接 (is_app={}, code=0x{:x}, reason={})",
            err.is_app,
            err.error_code,
            String::from_utf8_lossy(&err.reason)
        )
    } else if let Some(err) = conn.local_error() {
        format!(
            "本地关闭 QUIC 连接 (is_app={}, code=0x{:x}, reason={})",
            err.is_app,
            err.error_code,
            String::from_utf8_lossy(&err.reason)
        )
    } else if conn.is_timed_out() {
        "QUIC 握手或连接空闲超时".to_string()
    } else {
        "QUIC 连接已关闭".to_string()
    }
}

async fn wait_h3_wakeup_or_timeout(shared: &UnsafeCell<H3Shared>, timeout: Option<Duration>) -> bool {
    let wake_fut = pin!(std::future::poll_fn(|cx| {
        // SAFETY: 单线程同步检查是否有待发请求、取消、排空水位或关闭信号。
        let st = unsafe { &mut *shared.get() };
        let has_drainable = st.slots.iter().any(|(_, s)| {
            s.readable_pending && s.buffered_bytes <= STREAM_HIGH_WATER_MARK / 2
        });
        if (!st.pending_opens.is_empty() && !st.pending_opens_blocked)
            || !st.pending_cancels.is_empty()
            || has_drainable
            || ((st.shutdown || st.goaway_received) && st.slots.is_empty())
        {
            return Poll::Ready(());
        }
        st.driver_waker = Some(cx.waker().clone());
        Poll::Pending
    }));

    match timeout {
        Some(dur) => {
            let timer_fut = pin!(compio::time::sleep(dur));
            match select(wake_fut, timer_fut).await {
                Either::Left(((), _)) => false,
                Either::Right(((), _)) => true,
            }
        }
        None => {
            wake_fut.await;
            false
        }
    }
}

/// 驱动单条 QUIC+HTTP/3 多路复用连接的全生命周期协程（无 `spawn`、无 `dyn Future`、永不取消在途 `recv_from`）。
pub async fn drive_h3_connection(init: H3DriverInit) {
    let H3DriverInit {
        shared,
        sock,
        local_addr,
        peer_addr,
        mut quic_conn,
        mut h3_conn,
    } = init;

    let mut out_buf = vec![0u8; MAX_UDP_SEND_SIZE];
    let mut body_scratch = vec![0u8; RECV_BODY_SCRATCH_SIZE];
    let mut recv_fut = pin!(recv_dgram(sock.clone(), Vec::with_capacity(MAX_UDP_RECV_SIZE)));

    loop {
        // 1. 同步消费应用层提交的取消命令与新请求命令
        process_client_commands(&shared, &mut quic_conn, &mut h3_conn);

        // 2 & 3. 先排空因背压高水位暂停的流，再轮询 HTTP/3 事件，循环直至两者均无进展，
        // 避免排空当前 DATA 帧后滞留在 quic_conn 内的后续 DATA / Finished 事件未被及时消费而挂死
        loop {
            let drained = drain_pending_readable_streams(
                &shared,
                &mut quic_conn,
                &mut h3_conn,
                &mut body_scratch,
            );
            if let Err(e) = poll_h3_events(&shared, &mut quic_conn, &mut h3_conn, &mut body_scratch)
            {
                let _ = flush_quic_packets(&sock, &mut quic_conn, &mut out_buf).await;
                // SAFETY: 单线程同步标记连接错误并唤醒所有流。
                unsafe { (&mut *shared.get()).fail_all_active(e) };
                return;
            }
            if !drained {
                break;
            }
        }

        // 4. 更新最新对端流信用
        {
            // SAFETY: 单线程同步更新对端双向流剩余信用。
            unsafe {
                (&mut *shared.get()).peer_streams_left_bidi = quic_conn.peer_streams_left_bidi();
            }
        }

        // 5. 刷出所有待发送 QUIC UDP 包
        if let Err(e) = flush_quic_packets(&sock, &mut quic_conn, &mut out_buf).await {
            // SAFETY: 单线程同步报错退出。
            unsafe { (&mut *shared.get()).fail_all_active(e) };
            return;
        }

        // 6. 检查是否收到优雅关闭或 GOAWAY 且所有活跃流已完成，或底层 QUIC 连接已关闭
        let should_exit = {
            // SAFETY: 单线程同步读取关闭状态。
            let st = unsafe { &*shared.get() };
            (st.shutdown || st.goaway_received) && st.slots.is_empty()
        };
        if should_exit {
            let _ = quic_conn.close(true, H3_NO_ERROR, b"done");
            let _ = flush_quic_packets(&sock, &mut quic_conn, &mut out_buf).await;
            // SAFETY: 单线程同步标记退出并唤醒残留等待者。
            let st = unsafe { &mut *shared.get() };
            st.driver_exited = true;
            st.wake_all_slots();
            return;
        }

        if quic_conn.is_closed() {
            let reason = format_quic_close_reason(&quic_conn);
            // SAFETY: 单线程同步通知未完成流连接已关闭。
            unsafe { (&mut *shared.get()).fail_all_active(H3Error::Quic(reason)) };
            return;
        }

        // 7. 等待 UDP 包到达、应用层新命令/水位回落或 QUIC 定时器到期（绝不取消 `recv_fut`！）
        let timer = quic_conn.timeout();
        let wait_fut = pin!(wait_h3_wakeup_or_timeout(&shared, timer));
        match select(recv_fut.as_mut(), wait_fut).await {
            Either::Left(((res, s, mut buf), _)) => match res {
                Ok((n, from)) => {
                    if from == peer_addr {
                        let recv_info = quiche::RecvInfo {
                            from,
                            to: local_addr,
                        };
                        // RFC 9000 §5.2：丢弃损坏/未认证数据报，不断开健康连接（致命错误会体现在 `quic_conn.is_closed()`）
                        let _ = quic_conn.recv(&mut buf[..n], recv_info);
                        // 收到新包可能携带 MAX_STREAMS / MAX_DATA，解除 pending_opens 阻塞标记
                        // SAFETY: 单线程同步更新阻塞标记。
                        unsafe { (&mut *shared.get()).pending_opens_blocked = false };
                    }
                    recv_fut.set(recv_dgram(s, buf));
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                    // Windows 上可能出现零星 ICMP Port Unreachable，若连接仍活跃继续接收，由 QUIC 超时判定死活
                    recv_fut.set(recv_dgram(s, buf));
                }
                Err(e) => {
                    // SAFETY: 单线程同步报错退出。
                    unsafe { (&mut *shared.get()).fail_all_active(H3Error::Io(e.to_string())) };
                    return;
                }
            },
            Either::Right((timed_out, _)) => {
                if timed_out {
                    quic_conn.on_timeout();
                    // SAFETY: 单线程同步在超时推进后尝试重检待开流队列。
                    unsafe { (&mut *shared.get()).pending_opens_blocked = false };
                }
            }
        }
    }
}

fn process_client_commands(
    shared: &UnsafeCell<H3Shared>,
    quic_conn: &mut quiche::Connection,
    h3_conn: &mut quiche::h3::Connection,
) {
    // SAFETY: 整个函数为纯同步逻辑（无 `.await`），单线程访问 `shared` 绝对安全。
    let st = unsafe { &mut *shared.get() };

    for stream_id in st.pending_cancels.drain(..) {
        let _ = quic_conn.stream_shutdown(stream_id, quiche::Shutdown::Read, H3_REQUEST_CANCELLED);
        let _ =
            quic_conn.stream_shutdown(stream_id, quiche::Shutdown::Write, H3_REQUEST_CANCELLED);
    }

    while let Some(req) = st.pending_opens.pop_front() {
        let valid_pending = st.slots.get(req.slot_id).is_some_and(|slot| {
            slot.generation == req.generation && matches!(slot.state, StreamState::PendingOpen)
        });
        if !valid_pending {
            continue;
        }
        if st.goaway_received {
            if let Some(slot) = st.slots.get_mut(req.slot_id) {
                slot.state = StreamState::Failed(H3Error::GoAway);
                if let Some(w) = slot.waker.take() {
                    w.wake();
                }
            }
            continue;
        }
        match h3_conn.send_request(quic_conn, &req.headers, true) {
            Ok(stream_id) => {
                st.pending_opens_blocked = false;
                st.stream_to_slot.insert(stream_id, req.slot_id);
                if let Some(slot) = st.slots.get_mut(req.slot_id) {
                    slot.state = StreamState::AwaitingHeaders { stream_id };
                }
            }
            Err(
                quiche::h3::Error::StreamBlocked
                | quiche::h3::Error::TransportError(quiche::Error::StreamLimit),
            ) => {
                // 对端流信用暂满：放回队首并置位阻塞标志，等待对端 UDP 包或超时后再试，防止单线程活锁
                st.pending_opens.push_front(req);
                st.pending_opens_blocked = true;
                break;
            }
            Err(e) => {
                if let Some(slot) = st.slots.get_mut(req.slot_id) {
                    slot.state = StreamState::Failed(H3Error::Protocol(format!("{e:?}")));
                    if let Some(w) = slot.waker.take() {
                        w.wake();
                    }
                }
            }
        }
    }
}

fn poll_h3_events(
    shared: &UnsafeCell<H3Shared>,
    quic_conn: &mut quiche::Connection,
    h3_conn: &mut quiche::h3::Connection,
    body_scratch: &mut [u8],
) -> Result<(), H3Error> {
    loop {
        match h3_conn.poll(quic_conn) {
            Ok((stream_id, quiche::h3::Event::Headers { list, .. })) => {
                handle_h3_headers(shared, stream_id, list);
            }
            Ok((stream_id, quiche::h3::Event::Data)) => {
                drain_single_stream_body(shared, quic_conn, h3_conn, stream_id, body_scratch);
            }
            Ok((stream_id, quiche::h3::Event::Finished)) => {
                // SAFETY: 单线程同步更新流完成状态并唤醒读取协程（绝不覆盖既有的 Failed 状态）。
                let st = unsafe { &mut *shared.get() };
                st.pending_opens_blocked = false;
                if let Some(&slot_id) = st.stream_to_slot.get(&stream_id) {
                    if let Some(slot) = st.slots.get_mut(slot_id) {
                        match &slot.state {
                            StreamState::Failed(_) => {}
                            StreamState::AwaitingHeaders { .. } | StreamState::PendingOpen => {
                                slot.state = StreamState::Failed(H3Error::Protocol(
                                    "HTTP/3 流在收到最终响应头前结束".into(),
                                ));
                            }
                            StreamState::Streaming { .. } | StreamState::RemoteFinished { .. } => {
                                slot.state = StreamState::RemoteFinished { stream_id };
                            }
                        }
                        slot.readable_pending = false;
                    }
                    st.wake_slot(slot_id);
                }
            }
            Ok((stream_id, quiche::h3::Event::Reset(err_code))) => {
                // SAFETY: 单线程同步标记流重置错误并唤醒等待协程。
                let st = unsafe { &mut *shared.get() };
                st.pending_opens_blocked = false;
                if let Some(&slot_id) = st.stream_to_slot.get(&stream_id) {
                    if let Some(slot) = st.slots.get_mut(slot_id) {
                        slot.state = StreamState::Failed(H3Error::StreamReset {
                            stream_id,
                            error_code: err_code,
                        });
                        slot.readable_pending = false;
                    }
                    st.wake_slot(slot_id);
                }
            }
            Ok((goaway_id, quiche::h3::Event::GoAway)) => {
                // SAFETY: 单线程同步标记收到 GOAWAY，拒绝所有未发出及 >= goaway_id 的流。
                let st = unsafe { &mut *shared.get() };
                st.goaway_received = true;
                st.pending_opens_blocked = false;
                while let Some(req) = st.pending_opens.pop_front() {
                    if let Some(slot) = st.slots.get_mut(req.slot_id)
                        && slot.generation == req.generation
                        && matches!(slot.state, StreamState::PendingOpen)
                    {
                        slot.state = StreamState::Failed(H3Error::GoAway);
                        if let Some(w) = slot.waker.take() {
                            w.wake();
                        }
                    }
                }
                let affected: Vec<usize> = st
                    .stream_to_slot
                    .iter()
                    .filter_map(|(&sid, &slot_id)| (sid >= goaway_id).then_some(slot_id))
                    .collect();
                for slot_id in affected {
                    if let Some(slot) = st.slots.get_mut(slot_id)
                        && !matches!(
                            slot.state,
                            StreamState::RemoteFinished { .. } | StreamState::Failed(_)
                        )
                    {
                        slot.state = StreamState::Failed(H3Error::GoAway);
                        slot.readable_pending = false;
                        if let Some(w) = slot.waker.take() {
                            w.wake();
                        }
                    }
                }
            }
            Ok((_, quiche::h3::Event::PriorityUpdate)) => {}
            Err(quiche::h3::Error::Done) => return Ok(()),
            Err(e) => return Err(H3Error::Protocol(format!("{e:?}"))),
        }
    }
}

fn handle_h3_headers(
    shared: &UnsafeCell<H3Shared>,
    stream_id: u64,
    list: Vec<quiche::h3::Header>,
) {
    // SAFETY: 单线程同步解析响应头并唤醒对应流。
    let st = unsafe { &mut *shared.get() };
    let Some(&slot_id) = st.stream_to_slot.get(&stream_id) else {
        return;
    };
    let Some(slot) = st.slots.get_mut(slot_id) else {
        return;
    };

    // 若已收过最终响应头，后续 HEADERS 帧为 Trailers，忽略即可
    if !matches!(slot.state, StreamState::AwaitingHeaders { .. }) {
        return;
    }

    let mut status: Option<u16> = None;
    let mut headers = Vec::with_capacity(list.len());
    for h in list {
        let name = h.name();
        let val = h.value();
        if name == b":status" {
            if let Ok(s) = std::str::from_utf8(val)
                && let Ok(code) = s.parse::<u16>()
            {
                status = Some(code);
            }
        } else if !name.starts_with(b":")
            && let Ok(name_str) = std::str::from_utf8(name)
        {
            headers.push((name_str.to_string(), val.to_vec()));
        }
    }

    let Some(code) = status else {
        slot.state = StreamState::Failed(H3Error::Protocol("HTTP/3 响应缺少 :status 伪头".into()));
        st.wake_slot(slot_id);
        return;
    };

    // RFC 9114 §4.1：跳过 1xx 临时响应头，等待最终响应头
    if (100..200).contains(&code) && code != 101 {
        return;
    }

    slot.response_head = Some(H3ResponseHead {
        status: code,
        headers,
    });
    slot.state = StreamState::Streaming { stream_id };
    st.wake_slot(slot_id);
}

fn drain_single_stream_body(
    shared: &UnsafeCell<H3Shared>,
    quic_conn: &mut quiche::Connection,
    h3_conn: &mut quiche::h3::Connection,
    stream_id: u64,
    scratch: &mut [u8],
) -> bool {
    // SAFETY: 纯同步函数，无 `.await`。
    let st = unsafe { &mut *shared.get() };
    let Some(&slot_id) = st.stream_to_slot.get(&stream_id) else {
        // 已取消流：发送 STOP_SENDING 停止接收
        let _ = quic_conn.stream_shutdown(stream_id, quiche::Shutdown::Read, H3_REQUEST_CANCELLED);
        return false;
    };

    let mut received_any = false;
    let mut cleared_pending = false;
    loop {
        let at_limit = st
            .slots
            .get(slot_id)
            .is_none_or(|s| s.buffered_bytes >= STREAM_HIGH_WATER_MARK);
        if at_limit {
            if let Some(slot) = st.slots.get_mut(slot_id) {
                slot.readable_pending = true;
            }
            break;
        }

        match h3_conn.recv_body(quic_conn, stream_id, scratch) {
            Ok(0) => {
                if let Some(slot) = st.slots.get_mut(slot_id)
                    && slot.readable_pending
                {
                    slot.readable_pending = false;
                    cleared_pending = true;
                }
                break;
            }
            Ok(n) => {
                if let Some(slot) = st.slots.get_mut(slot_id) {
                    slot.data_queue.push_back(scratch[..n].to_vec());
                    slot.buffered_bytes += n;
                    if slot.readable_pending {
                        slot.readable_pending = false;
                        cleared_pending = true;
                    }
                    received_any = true;
                }
            }
            Err(quiche::h3::Error::Done) => {
                if let Some(slot) = st.slots.get_mut(slot_id)
                    && slot.readable_pending
                {
                    slot.readable_pending = false;
                    cleared_pending = true;
                }
                break;
            }
            Err(e) => {
                if let Some(slot) = st.slots.get_mut(slot_id) {
                    slot.state = StreamState::Failed(H3Error::Protocol(format!("{e:?}")));
                    if slot.readable_pending {
                        slot.readable_pending = false;
                        cleared_pending = true;
                    }
                    received_any = true;
                }
                break;
            }
        }
    }

    if received_any {
        st.wake_slot(slot_id);
    }
    received_any || cleared_pending
}

fn drain_pending_readable_streams(
    shared: &UnsafeCell<H3Shared>,
    quic_conn: &mut quiche::Connection,
    h3_conn: &mut quiche::h3::Connection,
    scratch: &mut [u8],
) -> bool {
    let stream_ids: Vec<u64> = {
        // SAFETY: 单线程同步收集需要继续排空的流 ID。
        let st = unsafe { &*shared.get() };
        st.slots
            .iter()
            .filter_map(|(_, slot)| {
                if slot.readable_pending && slot.buffered_bytes <= STREAM_HIGH_WATER_MARK / 2 {
                    match slot.state {
                        StreamState::Streaming { stream_id }
                        | StreamState::AwaitingHeaders { stream_id } => Some(stream_id),
                        _ => None,
                    }
                } else {
                    None
                }
            })
            .collect()
    };

    let mut progressed = false;
    for sid in stream_ids {
        if drain_single_stream_body(shared, quic_conn, h3_conn, sid, scratch) {
            progressed = true;
        }
    }
    progressed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::Context;

    #[test]
    fn h3_shared_prevents_stream_blocked_livelock_and_slab_aba() {
        let shared = Rc::new(UnsafeCell::new(H3Shared {
            slots: Slab::new(),
            next_generation: 1,
            stream_to_slot: HashMap::new(),
            pending_opens: VecDeque::new(),
            pending_opens_blocked: false,
            pending_cancels: Vec::new(),
            peer_streams_left_bidi: 1,
            goaway_received: false,
            shutdown: false,
            driver_exited: false,
            fatal_error: None,
            driver_waker: None,
        }));
        let handle = H3ClientHandle {
            shared: Rc::clone(&shared),
        };
        let uri: Uri = "https://127.0.0.1:443/a.bin".parse().unwrap();

        // 1. 模拟 Request A 入队后立即 Drop，随后 Request B 复用相同 Slab 索引：不得产生 ABA 串流
        let stream_a = handle.send_request(&uri, &[], None, None).unwrap();
        let slot_a = stream_a.slot_id;
        drop(stream_a);
        unsafe {
            assert!(
                (&*shared.get()).pending_opens.is_empty(),
                "Drop 处于 PendingOpen 态的流必须立即从 pending_opens 移除"
            );
        }

        let stream_b = handle.send_request(&uri, &[], None, None).unwrap();
        assert_eq!(stream_b.slot_id, slot_a, "Slab 复用了原槽位索引");
        unsafe {
            let st = &mut *shared.get();
            assert_eq!(st.pending_opens.len(), 1);
            assert_eq!(st.pending_opens[0].generation, st.slots[slot_a].generation);
            // 2. 模拟 StreamBlocked：wait_h3_wakeup_or_timeout 必须返回 Pending 而非死循环 Ready
            st.pending_opens_blocked = true;
        }

        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        {
            let mut wait_fut = pin!(wait_h3_wakeup_or_timeout(&shared, None));
            assert!(
                matches!(wait_fut.as_mut().poll(&mut cx), Poll::Pending),
                "pending_opens_blocked 为 true 时不得立即返回 Ready 导致单线程活锁"
            );
        }

        // 3. 若流在收到最终响应头前进入 RemoteFinished，read_headers 必须立即报错而非永久挂起
        let mut stream_b = stream_b;
        unsafe {
            let st = &mut *shared.get();
            st.slots[stream_b.slot_id].state = StreamState::RemoteFinished { stream_id: 4 };
        }
        let mut hdr_fut = pin!(stream_b.read_headers());
        assert!(matches!(hdr_fut.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
    }

    #[test]
    fn h3_send_request_enforces_builtin_header_overrides() {
        let shared = Rc::new(UnsafeCell::new(H3Shared {
            slots: Slab::new(),
            next_generation: 1,
            stream_to_slot: HashMap::new(),
            pending_opens: VecDeque::new(),
            pending_opens_blocked: false,
            pending_cancels: Vec::new(),
            peer_streams_left_bidi: 4,
            goaway_received: false,
            shutdown: false,
            driver_exited: false,
            fatal_error: None,
            driver_waker: None,
        }));
        let handle = H3ClientHandle {
            shared: Rc::clone(&shared),
        };
        let uri: Uri = "https://real.h3.test:8443/data.bin".parse().unwrap();
        let custom = vec![
            (http::header::HOST, HeaderValue::from_static("spoof.h3.test")),
            (http::header::CONNECTION, HeaderValue::from_static("close")),
            (http::header::TE, HeaderValue::from_static("deflate")),
            (http::header::TE, HeaderValue::from_static("trailers")),
            (http::header::USER_AGENT, HeaderValue::from_static("CustomUA/1.0")),
            (http::header::COOKIE, HeaderValue::from_static("custom=1")),
            (HeaderName::from_static("x-req-id"), HeaderValue::from_static("abc")),
        ];

        // 1. 显式 UA 与非空 Cookie 强制覆盖
        let _s1 = handle
            .send_request(&uri, &custom, Some(b"jar=99"), Some("ExplicitH3/2.0"))
            .unwrap();
        let headers1: Vec<(Vec<u8>, Vec<u8>)> = unsafe {
            (&*shared.get()).pending_opens[0]
                .headers
                .iter()
                .map(|h| (h.name().to_vec(), h.value().to_vec()))
                .collect()
        };
        assert!(headers1.contains(&(b":authority".to_vec(), b"real.h3.test:8443".to_vec())));
        assert!(!headers1.iter().any(|(k, _)| k == b"host" || k == b"connection"));
        assert!(headers1.contains(&(b"te".to_vec(), b"trailers".to_vec())));
        assert!(!headers1.contains(&(b"te".to_vec(), b"deflate".to_vec())));
        assert_eq!(headers1.iter().filter(|(k, _)| k == b"user-agent").count(), 1);
        assert!(headers1.contains(&(b"user-agent".to_vec(), b"ExplicitH3/2.0".to_vec())));
        assert_eq!(headers1.iter().filter(|(k, _)| k == b"cookie").count(), 1);
        assert!(headers1.contains(&(b"cookie".to_vec(), b"jar=99".to_vec())));
        assert!(headers1.contains(&(b"x-req-id".to_vec(), b"abc".to_vec())));

        // 2. 未配置显式 UA 且无 CookieJar 值时保留自定义 UA 与 Cookie
        let _s2 = handle.send_request(&uri, &custom, None, None).unwrap();
        let headers2: Vec<(Vec<u8>, Vec<u8>)> = unsafe {
            (&*shared.get()).pending_opens[1]
                .headers
                .iter()
                .map(|h| (h.name().to_vec(), h.value().to_vec()))
                .collect()
        };
        assert!(headers2.contains(&(b"user-agent".to_vec(), b"CustomUA/1.0".to_vec())));
        assert!(headers2.contains(&(b"cookie".to_vec(), b"custom=1".to_vec())));

        // 3. 非法控制字符 Cookie 必须拒绝
        assert!(matches!(
            handle.send_request(&uri, &[], Some(b"bad\ncookie"), None),
            Err(H3Error::InvalidHeader(_))
        ));
    }
}
