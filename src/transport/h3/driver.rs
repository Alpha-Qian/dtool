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
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use compio::buf::{BufResult, IntoInner};
use compio::net::UdpSocket;
use futures::future::{Either, select};
use http::Uri;
use quiche::h3::NameValue;
use slab::Slab;
use smallvec::SmallVec;

use super::{H3Config, H3Error};
use crate::headers_dsl::compiler::{DownloadCompileInput, compile_download_headers};
use crate::headers_dsl::{CompiledHeaders, RequestHeaders, TargetProto};
use crate::page_alloc::freeze_vec::PinData;
use crate::page_alloc::{DEFAULT_BUFFER_SIZE, MemPool, PAGE_SIZE, align_up_4k};
use crate::transport::http_methods::DEFAULT_USER_AGENT;
use crate::transport::tls::{TlsConfig, build_boring_ssl_context_builder, strip_host_brackets};

/// RFC 9114 §8.1 HTTP/3 应用层错误码
const H3_NO_ERROR: u64 = 0x0100;
const H3_REQUEST_CANCELLED: u64 = 0x010c;

const MAX_UDP_RECV_SIZE: usize = 65_535;
const MAX_UDP_SEND_SIZE: usize = 1350;
/// 单轮驱动最多批量排空的已就绪入站 UDP 数据报数量（显著降低事件循环、定时器重建与 ACK 频次）
const MAX_UDP_RECV_BATCH: usize = 128;
/// HTTP/3 QUIC 客户端 UDP 接收缓冲区建议尺寸（4 MiB，防止 Windows 默认 64 KiB 接收缓冲在高速突发下丢包导致拥塞窗口退避）
#[cfg(windows)]
const CLIENT_UDP_RECV_BUF_BYTES: i32 = 4 * 1024 * 1024;
/// HTTP/3 QUIC 客户端 UDP 发送缓冲区建议尺寸（512 KiB）
#[cfg(windows)]
const CLIENT_UDP_SEND_BUF_BYTES: i32 = 512 * 1024;
/// 单条 H3 流应用层未读缓存高水位（达到时暂停 `recv_body`，利用 QUIC 原生流控向对端施加背压）
const STREAM_HIGH_WATER_MARK: usize = 2 * 1024 * 1024;
/// 单条 H3 连接本地暂存的空闲 4KB 对齐页数量上限（超出直接释放，避免单连接独占过多内存）
const MAX_LOCAL_FREE_PAGES: usize = 64;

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
    /// 由 `quiche::h3::Connection::recv_body` 直接填充的 4KB 地址对齐内存页队列（零中转拷贝）
    data_queue: VecDeque<PinData>,
    /// 队首对齐页的已读游标偏移（彻底消除部分消费时的 `copy_within` 内存搬移）
    front_offset: usize,
    buffered_bytes: usize,
    /// 因超过单流缓冲高水位暂缓调用 `recv_body` 的标记
    readable_pending: bool,
    /// 当前挂起读协程期望的最小可读字节阈值（用于精准唤醒，避免每收 1 个 ~1.2 KiB UDP 包就空唤醒 64 KiB 对齐页消费者）
    wait_min_bytes: usize,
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
    /// QUIC Stream ID -> `(slots 槽位索引, 槽位代数)`（代数校验防止 Slab 复用 ABA 串流）
    stream_to_slot: HashMap<u64, (usize, u64)>,
    pending_opens: VecDeque<PendingRequest>,
    /// 当 `h3_conn.send_request` 触发 `StreamBlocked` / `StreamLimit` 时置位，
    /// 直到收到新 UDP 数据报、超时或流结束释放信用后再清零，防止单线程执行器 100% CPU 活锁
    pending_opens_blocked: bool,
    pending_cancels: Vec<u64>,
    /// 剩余可并发新建的双向流信用估算（随驱动实时同步 `quic_conn.peer_streams_left_bidi()`）
    peer_streams_left_bidi: u64,
    /// 本连接用于直接接收响应体的 4KB 地址对齐页尺寸（与 `DownloadConfig::buffer_size` 对齐）
    page_size: usize,
    /// 来自 `MemPool` 或流回收的空闲 4KB 地址对齐内存页池，供 `recv_body` 直接零拷贝写入
    free_pages: Vec<PinData>,
    goaway_received: bool,
    shutdown: bool,
    driver_exited: bool,
    fatal_error: Option<H3Error>,
    driver_waker: Option<Waker>,
}

impl H3Shared {
    fn take_free_page(&mut self) -> PinData {
        if let Some(pos) = self
            .free_pages
            .iter()
            .rposition(|p| p.capacity() == self.page_size)
        {
            let mut page = self.free_pages.swap_remove(pos);
            page.clear();
            return page;
        }
        PinData::new_zeroed(self.page_size)
    }

    fn recycle_free_page(&mut self, mut page: PinData) {
        page.clear();
        if page.capacity() == self.page_size && self.free_pages.len() < MAX_LOCAL_FREE_PAGES {
            self.free_pages.push(page);
        }
    }

    fn replenish_from_mem_pool(
        &mut self,
        mem_pool: &UnsafeCell<MemPool>,
        min_pages: usize,
        soft_target: usize,
    ) {
        let target = self.page_size;
        let mut matching = self
            .free_pages
            .iter()
            .filter(|p| p.capacity() == target)
            .count();
        let soft_cap = soft_target.min(MAX_LOCAL_FREE_PAGES);
        let hard_cap = min_pages.min(soft_cap);
        if matching >= soft_cap {
            return;
        }
        // SAFETY: `mem_pool` 与 `H3Shared` 指向不同对象，单线程同步取 4KB 对齐页后立即释放借用。
        let pool = unsafe { &mut *mem_pool.get() };
        // 1. 先确保达到硬下限 `hard_cap`（不足时允许新分配）
        while matching < hard_cap && self.free_pages.len() < MAX_LOCAL_FREE_PAGES {
            self.free_pages.push(pool.aligned_page_with_capacity(target));
            matching += 1;
        }
        // 2. 其余目标水位仅零分配转移 `MemPool` 中已有空闲对齐页，兼顾小文件零过度预分配与大文件零逃逸分配
        while matching < soft_cap && self.free_pages.len() < MAX_LOCAL_FREE_PAGES {
            let Some(page) = pool.try_pop_aligned_page_with_capacity(target) else {
                break;
            };
            self.free_pages.push(page);
            matching += 1;
        }
    }

    #[inline]
    fn recommended_soft_free_pages(&self) -> usize {
        self.slots
            .len()
            .max(1)
            .saturating_mul(8)
            .clamp(32, MAX_LOCAL_FREE_PAGES)
    }

    fn drain_free_pages_into(&mut self, mem_pool: &UnsafeCell<MemPool>) {
        // SAFETY: `mem_pool` 与 `H3Shared` 指向不同对象，单线程同步批量归还全部空闲 4KB 对齐页。
        let pool = unsafe { &mut *mem_pool.get() };
        pool.extend_aligned(self.free_pages.drain(..));
    }

    fn wake_driver(&mut self) {
        if let Some(w) = self.driver_waker.take() {
            w.wake();
        }
    }

    fn wake_slot(&mut self, slot_id: usize) -> bool {
        if let Some(slot) = self.slots.get_mut(slot_id)
            && let Some(w) = slot.waker.take()
        {
            w.wake();
            return true;
        }
        false
    }

    fn wake_all_slots(&mut self) {
        for (_, slot) in self.slots.iter_mut() {
            if let Some(w) = slot.waker.take() {
                w.wake();
            }
        }
    }

    /// 按 `stream_id` 查找仍存活且代数匹配的槽位索引；若槽位已释放或被新流复用，顺手清理陈旧映射。
    fn lookup_slot(&mut self, stream_id: u64) -> Option<usize> {
        let &(slot_id, expected_gen) = self.stream_to_slot.get(&stream_id)?;
        if self
            .slots
            .get(slot_id)
            .is_some_and(|slot| slot.generation == expected_gen)
        {
            Some(slot_id)
        } else {
            self.stream_to_slot.remove(&stream_id);
            None
        }
    }

    /// 将指定 `stream_id` 对应槽位转入 `Failed` 态、立即解除 `stream_to_slot` 映射并唤醒读取协程。
    fn fail_stream_by_id(&mut self, stream_id: u64, err: H3Error) -> bool {
        let Some(slot_id) = self.lookup_slot(stream_id) else {
            return false;
        };
        self.stream_to_slot.remove(&stream_id);
        if let Some(slot) = self.slots.get_mut(slot_id) {
            slot.state = StreamState::Failed(err);
            slot.readable_pending = false;
        }
        self.wake_slot(slot_id)
    }

    fn fail_all_active(&mut self, err: H3Error) {
        if self.fatal_error.is_none() {
            self.fatal_error = Some(err.clone());
        }
        self.pending_opens.clear();
        self.stream_to_slot.clear();
        for (_, slot) in self.slots.iter_mut() {
            if !matches!(
                slot.state,
                StreamState::RemoteFinished { .. } | StreamState::Failed(_)
            ) {
                slot.state = StreamState::Failed(err.clone());
                slot.readable_pending = false;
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

    /// 配置本连接的 4KB 对齐目标页大小，并从外部 [`MemPool`] 预补充空闲 4KB 对齐页供 `recv_body` 直接写入。
    pub(crate) fn configure_page_pool(
        &self,
        page_size: usize,
        mem_pool: &UnsafeCell<MemPool>,
        prefill_pages: usize,
    ) {
        let aligned = align_up_4k(page_size.max(PAGE_SIZE));
        // SAFETY: 单线程同步更新页尺寸并归还旧尺寸空闲页后补充目标尺寸对齐页。
        let st = unsafe { &mut *self.shared.get() };
        if st.page_size != aligned {
            st.drain_free_pages_into(mem_pool);
            st.page_size = aligned;
        }
        let soft = st.recommended_soft_free_pages();
        st.replenish_from_mem_pool(mem_pool, prefill_pages, soft);
    }

    /// 将本连接空闲页池中暂存的所有 4KB 地址对齐页归还外部 [`MemPool`]，确保任务结束后零泄漏。
    pub(crate) fn drain_free_pages_into(&self, mem_pool: &UnsafeCell<MemPool>) {
        // SAFETY: 单线程同步回收空闲对齐页。
        unsafe { (&mut *self.shared.get()).drain_free_pages_into(mem_pool) };
    }

    /// 在本 HTTP/3 连接上发起 GET 请求并返回响应流句柄。
    ///
    /// 基于 [`RequestHeaders`] 中的声明式 [`crate::HeaderPlan`] 编译最终伪头部顺序与普通头线序，
    /// 并强制覆盖内置协议头（`:authority`、`Range`/`If-Range`、非空 `CookieJar` 的 `cookie`、显式 `default_user_agent`）
    /// 与剔除 RFC 9114 §4.2 禁令头。
    pub fn send_request(
        &self,
        uri: &Uri,
        req_headers: &RequestHeaders,
        cookie_header: Option<&[u8]>,
        default_user_agent: Option<&str>,
    ) -> Result<H3ResponseStream, H3Error> {
        let _authority = uri.authority().ok_or(H3Error::InvalidUrl)?;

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

        let compiled = compile_download_headers(DownloadCompileInput {
            target: TargetProto::H3,
            url: uri,
            req_headers,
            jar_cookie,
            default_user_agent,
            fallback_user_agent: DEFAULT_USER_AGENT,
        })?;
        let CompiledHeaders::H3 {
            pseudo_headers,
            headers,
            ..
        } = compiled
        else {
            unreachable!("TargetProto::H3 必返回 CompiledHeaders::H3");
        };

        let mut h3_headers = Vec::with_capacity(pseudo_headers.len() + headers.len());
        for (p, v) in &pseudo_headers {
            h3_headers.push(quiche::h3::Header::new(p.as_str().as_bytes(), v.as_ref()));
        }
        for (k, v) in &headers {
            h3_headers.push(quiche::h3::Header::new(k.as_str().as_bytes(), v.as_bytes()));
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
                front_offset: 0,
                buffered_bytes: 0,
                readable_pending: false,
                wait_min_bytes: 0,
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
    ///
    /// 使用 `front_offset` 游标读取（零 `copy_within` 搬移），消费完毕的 4KB 对齐页立即归还连接空闲页池。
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
            let mut copied = 0usize;
            let mut consumed_pages: SmallVec<[PinData; 4]> = SmallVec::new();
            let wake_driver_after: bool;

            {
                let Some(slot) = st.slots.get_mut(slot_id) else {
                    return Poll::Ready(Err(H3Error::ConnectionClosed));
                };

                while copied < max_bytes {
                    let Some(front) = slot.data_queue.front() else {
                        break;
                    };
                    let avail = front.len() - slot.front_offset;
                    let need = max_bytes - copied;
                    if avail <= need {
                        dst.extend_from_slice(&front.as_ref()[slot.front_offset..]);
                        copied += avail;
                        slot.front_offset = 0;
                        let page = slot.data_queue.pop_front().unwrap();
                        consumed_pages.push(page);
                    } else {
                        dst.extend_from_slice(
                            &front.as_ref()[slot.front_offset..slot.front_offset + need],
                        );
                        slot.front_offset += need;
                        copied += need;
                    }
                }

                if copied > 0 {
                    slot.buffered_bytes = slot.buffered_bytes.saturating_sub(copied);
                    wake_driver_after =
                        slot.readable_pending && slot.buffered_bytes <= STREAM_HIGH_WATER_MARK / 2;
                } else {
                    return match &slot.state {
                        StreamState::RemoteFinished { .. } => Poll::Ready(Ok(0)),
                        StreamState::Failed(err) => Poll::Ready(Err(err.clone())),
                        StreamState::PendingOpen
                        | StreamState::AwaitingHeaders { .. }
                        | StreamState::Streaming { .. } => {
                            if st.driver_exited {
                                Poll::Ready(Err(H3Error::ConnectionClosed))
                            } else {
                                slot.wait_min_bytes = 1;
                                slot.waker = Some(cx.waker().clone());
                                Poll::Pending
                            }
                        }
                    };
                }
            }

            for page in consumed_pages {
                st.recycle_free_page(page);
            }
            if wake_driver_after {
                st.wake_driver();
            }
            Poll::Ready(Ok(copied))
        })
        .await;

        match res {
            Ok(0) | Err(_) => self.finish_local(),
            Ok(_) => {}
        }
        res
    }

    /// 零拷贝异步获取一块 4KB 地址对齐 [`PinData`] 响应体页，优先直接移交由 `recv_body` 写满的 [`MemPool`] 对齐页。
    ///
    /// - 每次调用前自动确保连接空闲页池有来自 `mem_pool` 的 4KB 对齐页可供驱动直接写入；
    /// - 常规 4KB 对齐分段与 EOF 流（`front_offset == 0`）下，直接将满页或终页所有权零拷贝移交调用方用于 Direct I/O 落盘；
    /// - `is_exact_tail == true` 表示本次读取的 `max_bytes` 即为该流剩余全部需求（如最后一块或嗅探收缩尾段），
    ///   即使队首页略大于 `max_bytes` 也可直接整页移交并就地 `truncate(max_bytes)`，避免额外拷贝；
    /// - 返回 `Ok(None)` 表示已到达干净 `FIN`。
    pub(crate) async fn read_aligned_page(
        &mut self,
        mem_pool: &UnsafeCell<MemPool>,
        max_bytes: usize,
        is_exact_tail: bool,
    ) -> Result<Option<PinData>, H3Error> {
        if max_bytes == 0 {
            return Ok(None);
        }
        let shared = &self.shared;
        let slot_id = self.slot_id;
        let res = std::future::poll_fn(|cx| {
            // SAFETY: 单线程同步补充对齐页并零拷贝移交就绪页，返回前立即释放借用。
            let st = unsafe { &mut *shared.get() };
            let soft = st.recommended_soft_free_pages();
            st.replenish_from_mem_pool(mem_pool, 4, soft);

            let driver_exited = st.driver_exited;
            let page_size = st.page_size;

            let Some(slot) = st.slots.get_mut(slot_id) else {
                return Poll::Ready(Err(H3Error::ConnectionClosed));
            };

            let stream_ended = matches!(
                slot.state,
                StreamState::RemoteFinished { .. } | StreamState::Failed(_)
            ) || driver_exited;

            let Some(front) = slot.data_queue.front() else {
                return match &slot.state {
                    StreamState::RemoteFinished { .. } => Poll::Ready(Ok(None)),
                    StreamState::Failed(err) => Poll::Ready(Err(err.clone())),
                    StreamState::PendingOpen
                    | StreamState::AwaitingHeaders { .. }
                    | StreamState::Streaming { .. } => {
                        if driver_exited {
                            Poll::Ready(Err(H3Error::ConnectionClosed))
                        } else {
                            slot.wait_min_bytes = max_bytes.min(page_size).max(1);
                            slot.waker = Some(cx.waker().clone());
                            Poll::Pending
                        }
                    }
                };
            };

            let front_avail = front.len() - slot.front_offset;
            let ready = front.is_full()
                || slot.data_queue.len() > 1
                || front_avail >= max_bytes
                || stream_ended
                || slot.readable_pending;

            if !ready {
                slot.wait_min_bytes = max_bytes.min(page_size).max(1);
                slot.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }

            // 热路径：队首页从偏移 0 起完整可读，直接零拷贝移交 `PinData` 所有权！
            if slot.front_offset == 0 && (front_avail <= max_bytes || is_exact_tail) {
                let mut page = slot.data_queue.pop_front().unwrap();
                let raw_len = page.len();
                slot.buffered_bytes = slot.buffered_bytes.saturating_sub(raw_len);
                if raw_len > max_bytes {
                    page.truncate(max_bytes);
                }
                let wake_driver_after =
                    slot.readable_pending && slot.buffered_bytes <= STREAM_HIGH_WATER_MARK / 2;
                if wake_driver_after {
                    st.wake_driver();
                }
                return Poll::Ready(Ok(Some(page)));
            }

            // 兜底路径（仅在非 4KB 对齐续传首块导致 `front_offset > 0` 或需保留队首后半段时触发）：
            // 按游标拷贝至一块新 `MemPool` 4KB 对齐页，绝不执行 `copy_within`
            let mut out = {
                // SAFETY: `mem_pool` 与 `H3Shared` 指向不同对象。
                unsafe { (&mut *mem_pool.get()).aligned_page_with_capacity(page_size) }
            };
            let target = max_bytes.min(out.capacity());
            let mut copied = 0usize;
            let mut consumed_pages: SmallVec<[PinData; 4]> = SmallVec::new();
            let wake_driver_after: bool;

            {
                let slot = st.slots.get_mut(slot_id).unwrap();
                while copied < target {
                    let Some(front) = slot.data_queue.front() else {
                        break;
                    };
                    let avail = front.len() - slot.front_offset;
                    let need = target - copied;
                    if avail <= need {
                        let ok = out.try_extend_from_slice(&front.as_ref()[slot.front_offset..]);
                        debug_assert!(ok);
                        copied += avail;
                        slot.front_offset = 0;
                        consumed_pages.push(slot.data_queue.pop_front().unwrap());
                    } else {
                        let ok = out.try_extend_from_slice(
                            &front.as_ref()[slot.front_offset..slot.front_offset + need],
                        );
                        debug_assert!(ok);
                        slot.front_offset += need;
                        copied += need;
                    }
                }
                slot.buffered_bytes = slot.buffered_bytes.saturating_sub(copied);
                wake_driver_after =
                    slot.readable_pending && slot.buffered_bytes <= STREAM_HIGH_WATER_MARK / 2;
            }

            for page in consumed_pages {
                st.recycle_free_page(page);
            }
            if wake_driver_after {
                st.wake_driver();
            }
            Poll::Ready(Ok(Some(out)))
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
            // SAFETY: 单线程同步清理槽位、回收未读 4KB 对齐页并在远端尚未 FIN 时排队发送 STOP_SENDING。
            let st = unsafe { &mut *self.shared.get() };
            if st.slots.contains(self.slot_id) {
                let slot = st.slots.remove(self.slot_id);
                for page in slot.data_queue {
                    st.recycle_free_page(page);
                }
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
                        let removed_gen = slot.generation;
                        st.stream_to_slot.retain(|_, &mut (sid, slot_gen)| {
                            !(sid == self.slot_id && slot_gen == removed_gen)
                        });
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

/// 尝试同步推进已固定的在途 `recv_fut` 一次（仅消费操作系统接收队列中已就绪的 UDP 数据报，
/// 返回 `None` 时保留 `recv_fut` 在途，绝不取消底层 `recv_from`）。
async fn try_poll_recv_once<F: Future>(mut fut: Pin<&mut F>) -> Option<F::Output> {
    std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
        Poll::Ready(out) => Poll::Ready(Some(out)),
        Poll::Pending => Poll::Ready(None),
    })
    .await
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
        // 零分配、零拷贝按切片移交 `out_buf` 前 `written` 字节，完成后先归还 `out_buf` 再传播错误
        let pkt = compio::buf::IoBuf::slice(std::mem::take(out_buf), ..written);
        let BufResult(res, pkt) = sock.send_to(pkt, send_info.to).await;
        *out_buf = pkt.into_inner();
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

/// 为 QUIC 客户端 UDP 套接字尽力调大操作系统收发缓冲，减少高速突发下的内核队列丢包（失败静默忽略）。
fn tune_udp_socket_buffers(sock: &UdpSocket) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{
            SO_RCVBUF, SO_SNDBUF, SOL_SOCKET, SOCKET, setsockopt,
        };
        let raw = sock.as_raw_socket() as SOCKET;
        let rcv = CLIENT_UDP_RECV_BUF_BYTES;
        let snd = CLIENT_UDP_SEND_BUF_BYTES;
        // SAFETY: `raw` 为当前存活 `UdpSocket` 的合法 Windows 套接字句柄，`rcv`/`snd` 为有效 `i32` 指针。
        unsafe {
            let _ = setsockopt(
                raw,
                SOL_SOCKET,
                SO_RCVBUF,
                (&rcv as *const i32).cast::<u8>(),
                std::mem::size_of::<i32>() as i32,
            );
            let _ = setsockopt(
                raw,
                SOL_SOCKET,
                SO_SNDBUF,
                (&snd as *const i32).cast::<u8>(),
                std::mem::size_of::<i32>() as i32,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = sock;
    }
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
    tune_udp_socket_buffers(&sock);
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
        page_size: DEFAULT_BUFFER_SIZE,
        free_pages: Vec::new(),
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
    let mut recv_fut = pin!(recv_dgram(sock.clone(), Vec::with_capacity(MAX_UDP_RECV_SIZE)));

    loop {
        // 0. 推进已到期的 QUIC 定时器（防止高吞吐连续批量收包时遗漏延迟 ACK / PTO 超时）
        if quic_conn.timeout() == Some(Duration::ZERO) {
            quic_conn.on_timeout();
            // SAFETY: 单线程同步更新阻塞标记。
            unsafe { (&mut *shared.get()).pending_opens_blocked = false };
        }

        // 1. 同步消费应用层提交的取消命令与新请求命令
        process_client_commands(&shared, &mut quic_conn, &mut h3_conn);

        // 2 & 3. 先排空因背压高水位暂停的流，再轮询 HTTP/3 事件，循环直至两者均无进展，
        // 避免排空当前 DATA 帧后滞留在 quic_conn 内的后续 DATA / Finished 事件未被及时消费而挂死
        let mut woke_any_stream = false;
        loop {
            let (drained, w1) =
                drain_pending_readable_streams(&shared, &mut quic_conn, &mut h3_conn);
            woke_any_stream |= w1;
            match poll_h3_events(&shared, &mut quic_conn, &mut h3_conn) {
                Ok(w2) => woke_any_stream |= w2,
                Err(e) => {
                    let _ = flush_quic_packets(&sock, &mut quic_conn, &mut out_buf).await;
                    // SAFETY: 单线程同步标记连接错误并唤醒所有流。
                    unsafe { (&mut *shared.get()).fail_all_active(e) };
                    return;
                }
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
        let (should_exit, low_free_pages) = {
            // SAFETY: 单线程同步读取关闭状态与空闲页水位。
            let st = unsafe { &*shared.get() };
            let exit = (st.shutdown || st.goaway_received) && st.slots.is_empty();
            let low = st.free_pages.len() <= 4
                && st
                    .slots
                    .iter()
                    .any(|(_, s)| s.data_queue.front().is_some_and(PinData::is_full));
            (exit, low)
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

        // 7. 若本轮已唤醒消费者（产生满 64 KiB 对齐页 / 响应头 / 流结束）或本地空闲页见底，
        //    协作让出一次调度给下游消费协程与集中写入协程，及时消费对齐页并从 MemPool 补页，
        //    避免 Windows IOCP 同步收包霸占主线程触发大量 PinData::new_zeroed 逃逸分配。
        if woke_any_stream || low_free_pages {
            crate::utils::future::yield_now().await;
            let has_app_work = {
                // SAFETY: 单线程同步检查让出期间消费者是否提交了新命令、高水位排空或关闭信号。
                let st = unsafe { &*shared.get() };
                (!st.pending_opens.is_empty() && !st.pending_opens_blocked)
                    || !st.pending_cancels.is_empty()
                    || ((st.shutdown || st.goaway_received) && st.slots.is_empty())
                    || st.slots.iter().any(|(_, s)| {
                        s.readable_pending && s.buffered_bytes <= STREAM_HIGH_WATER_MARK / 2
                    })
            };
            if has_app_work {
                continue;
            }
        }

        // 8. 先尝试非阻塞批量排空已就绪的入站 UDP 数据报（最多 MAX_UDP_RECV_BATCH 个），
        //    保持 `recv_fut` 持久化不取消，且在队列有包时完全避免构造 `compio::time::sleep` 定时器。
        let mut recvd_batch = 0usize;
        while recvd_batch < MAX_UDP_RECV_BATCH {
            let Some((res, s, mut buf)) = try_poll_recv_once(recv_fut.as_mut()).await else {
                break;
            };
            match res {
                Ok((n, from)) => {
                    if from == peer_addr {
                        let recv_info = quiche::RecvInfo {
                            from,
                            to: local_addr,
                        };
                        // RFC 9000 §5.2：丢弃损坏/未认证数据报，不断开健康连接
                        let _ = quic_conn.recv(&mut buf[..n], recv_info);
                        // SAFETY: 单线程同步更新阻塞标记。
                        unsafe { (&mut *shared.get()).pending_opens_blocked = false };
                    }
                    recv_fut.set(recv_dgram(s, buf));
                    recvd_batch += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                    recv_fut.set(recv_dgram(s, buf));
                    recvd_batch += 1;
                }
                Err(e) => {
                    // SAFETY: 单线程同步报错退出。
                    unsafe { (&mut *shared.get()).fail_all_active(H3Error::Io(e.to_string())) };
                    return;
                }
            }
        }
        if recvd_batch > 0 {
            continue;
        }

        // 9. 操作系统接收队列暂时排空：挂起等待 UDP 包到达、应用层新命令/水位回落或 QUIC 定时器到期（绝不取消 `recv_fut`！）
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
                    // 收到首包后顺带同步排空同一突发中其余已到达的 UDP 包，合并 ACK 与 H3 事件轮询
                    for _ in 1..MAX_UDP_RECV_BATCH {
                        let Some((res2, s2, mut buf2)) =
                            try_poll_recv_once(recv_fut.as_mut()).await
                        else {
                            break;
                        };
                        match res2 {
                            Ok((n2, from2)) => {
                                if from2 == peer_addr {
                                    let recv_info = quiche::RecvInfo {
                                        from: from2,
                                        to: local_addr,
                                    };
                                    let _ = quic_conn.recv(&mut buf2[..n2], recv_info);
                                    // SAFETY: 单线程同步更新阻塞标记。
                                    unsafe { (&mut *shared.get()).pending_opens_blocked = false };
                                }
                                recv_fut.set(recv_dgram(s2, buf2));
                            }
                            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                                recv_fut.set(recv_dgram(s2, buf2));
                            }
                            Err(e) => {
                                // SAFETY: 单线程同步报错退出。
                                unsafe {
                                    (&mut *shared.get()).fail_all_active(H3Error::Io(e.to_string()))
                                };
                                return;
                            }
                        }
                    }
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
                st.stream_to_slot
                    .insert(stream_id, (req.slot_id, req.generation));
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
) -> Result<bool, H3Error> {
    let mut woke_any = false;
    loop {
        match h3_conn.poll(quic_conn) {
            Ok((stream_id, quiche::h3::Event::Headers { list, .. })) => {
                woke_any |= handle_h3_headers(shared, stream_id, list);
            }
            Ok((stream_id, quiche::h3::Event::Data)) => {
                let (_, woke) = drain_single_stream_body(shared, quic_conn, h3_conn, stream_id);
                woke_any |= woke;
            }
            Ok((stream_id, quiche::h3::Event::Finished)) => {
                // SAFETY: 单线程同步更新流完成状态、解除映射并唤醒读取协程（绝不覆盖既有的 Failed 状态）。
                let st = unsafe { &mut *shared.get() };
                st.pending_opens_blocked = false;
                if let Some(slot_id) = st.lookup_slot(stream_id) {
                    st.stream_to_slot.remove(&stream_id);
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
                    woke_any |= st.wake_slot(slot_id);
                }
            }
            Ok((stream_id, quiche::h3::Event::Reset(err_code))) => {
                // SAFETY: 单线程同步标记流重置错误、解除映射并唤醒等待协程。
                let st = unsafe { &mut *shared.get() };
                st.pending_opens_blocked = false;
                woke_any |= st.fail_stream_by_id(
                    stream_id,
                    H3Error::StreamReset {
                        stream_id,
                        error_code: err_code,
                    },
                );
            }
            Ok((goaway_id, quiche::h3::Event::GoAway)) => {
                // SAFETY: 单线程同步标记收到 GOAWAY，拒绝所有未发出及 >= goaway_id 的流并解除其映射。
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
                            woke_any = true;
                        }
                    }
                }
                let affected: Vec<u64> = st
                    .stream_to_slot
                    .keys()
                    .copied()
                    .filter(|&sid| sid >= goaway_id)
                    .collect();
                for sid in affected {
                    if let Some(slot_id) = st.lookup_slot(sid) {
                        let should_fail = st.slots.get(slot_id).is_some_and(|slot| {
                            !matches!(
                                slot.state,
                                StreamState::RemoteFinished { .. } | StreamState::Failed(_)
                            )
                        });
                        if should_fail {
                            woke_any |= st.fail_stream_by_id(sid, H3Error::GoAway);
                        }
                    }
                }
            }
            Ok((_, quiche::h3::Event::PriorityUpdate)) => {}
            Err(quiche::h3::Error::Done) => return Ok(woke_any),
            Err(e) => return Err(H3Error::Protocol(format!("{e:?}"))),
        }
    }
}

fn handle_h3_headers(
    shared: &UnsafeCell<H3Shared>,
    stream_id: u64,
    list: Vec<quiche::h3::Header>,
) -> bool {
    // SAFETY: 单线程同步解析响应头并唤醒对应流。
    let st = unsafe { &mut *shared.get() };
    let Some(slot_id) = st.lookup_slot(stream_id) else {
        return false;
    };
    let Some(slot) = st.slots.get_mut(slot_id) else {
        return false;
    };

    // 若已收过最终响应头，后续 HEADERS 帧为 Trailers，忽略即可
    if !matches!(slot.state, StreamState::AwaitingHeaders { .. }) {
        return false;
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
        return st.fail_stream_by_id(
            stream_id,
            H3Error::Protocol("HTTP/3 响应缺少 :status 伪头".into()),
        );
    };

    // RFC 9114 §4.1：跳过 1xx 临时响应头，等待最终响应头
    if (100..200).contains(&code) && code != 101 {
        return false;
    }

    slot.response_head = Some(H3ResponseHead {
        status: code,
        headers,
    });
    slot.state = StreamState::Streaming { stream_id };
    st.wake_slot(slot_id)
}

#[inline]
fn should_wake_slot_for_body(slot: &H3StreamSlot) -> bool {
    if slot.waker.is_none() {
        return false;
    }
    if matches!(
        slot.state,
        StreamState::RemoteFinished { .. } | StreamState::Failed(_)
    ) || slot.readable_pending
        || slot.data_queue.len() > 1
    {
        return true;
    }
    let Some(front) = slot.data_queue.front() else {
        return false;
    };
    if front.is_full() {
        return true;
    }
    let front_avail = front.len().saturating_sub(slot.front_offset);
    let min_bytes = slot.wait_min_bytes.max(1);
    front_avail >= min_bytes
}

fn drain_single_stream_body(
    shared: &UnsafeCell<H3Shared>,
    quic_conn: &mut quiche::Connection,
    h3_conn: &mut quiche::h3::Connection,
    stream_id: u64,
) -> (bool, bool) {
    // SAFETY: 纯同步函数，无 `.await`。
    let st = unsafe { &mut *shared.get() };
    let Some(slot_id) = st.lookup_slot(stream_id) else {
        // 已取消或已失败流：发送 STOP_SENDING 停止接收
        let _ = quic_conn.stream_shutdown(stream_id, quiche::Shutdown::Read, H3_REQUEST_CANCELLED);
        return (false, false);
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

        let can_append_back = st
            .slots
            .get(slot_id)
            .is_some_and(|s| s.data_queue.back().is_some_and(|p| !p.is_full()));

        // 直接让 `quiche::h3::Connection::recv_body` 写入 4KB 地址对齐的 `PinData` 尾部空闲区，
        // 彻底消除 `body_scratch` 中转与每包 `to_vec()` 堆分配
        let (recv_res, new_page_opt) = if can_append_back {
            let back = st
                .slots
                .get_mut(slot_id)
                .unwrap()
                .data_queue
                .back_mut()
                .unwrap();
            let res = back.fill_spare(|spare| h3_conn.recv_body(quic_conn, stream_id, spare));
            (res, None)
        } else {
            let mut page = st.take_free_page();
            let res = page.fill_spare(|spare| h3_conn.recv_body(quic_conn, stream_id, spare));
            (res, Some(page))
        };

        match recv_res {
            Ok(0) => {
                if let Some(page) = new_page_opt {
                    st.recycle_free_page(page);
                }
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
                    if let Some(page) = new_page_opt {
                        slot.data_queue.push_back(page);
                    }
                    slot.buffered_bytes += n;
                    if slot.readable_pending {
                        slot.readable_pending = false;
                        cleared_pending = true;
                    }
                    received_any = true;
                } else if let Some(page) = new_page_opt {
                    st.recycle_free_page(page);
                }
            }
            Err(quiche::h3::Error::Done) => {
                if let Some(page) = new_page_opt {
                    st.recycle_free_page(page);
                }
                if let Some(slot) = st.slots.get_mut(slot_id)
                    && slot.readable_pending
                {
                    slot.readable_pending = false;
                    cleared_pending = true;
                }
                break;
            }
            Err(e) => {
                if let Some(page) = new_page_opt {
                    st.recycle_free_page(page);
                }
                st.stream_to_slot.remove(&stream_id);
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

    let woke = if received_any
        && st
            .slots
            .get(slot_id)
            .is_some_and(should_wake_slot_for_body)
    {
        st.wake_slot(slot_id)
    } else {
        false
    };
    (received_any || cleared_pending, woke)
}

fn drain_pending_readable_streams(
    shared: &UnsafeCell<H3Shared>,
    quic_conn: &mut quiche::Connection,
    h3_conn: &mut quiche::h3::Connection,
) -> (bool, bool) {
    let stream_ids: SmallVec<[u64; 8]> = {
        // SAFETY: 单线程同步收集需要继续排空的流 ID（栈上 SmallVec，零堆分配）。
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
    let mut woke_any = false;
    for sid in stream_ids {
        let (p, w) = drain_single_stream_body(shared, quic_conn, h3_conn, sid);
        progressed |= p;
        woke_any |= w;
    }
    (progressed, woke_any)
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
            page_size: DEFAULT_BUFFER_SIZE,
            free_pages: Vec::new(),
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

        let empty_req = RequestHeaders::default();
        // 1. 模拟 Request A 入队后立即 Drop，随后 Request B 复用相同 Slab 索引：不得产生 ABA 串流
        let stream_a = handle.send_request(&uri, &empty_req, None, None).unwrap();
        let slot_a = stream_a.slot_id;
        drop(stream_a);
        unsafe {
            assert!(
                (&*shared.get()).pending_opens.is_empty(),
                "Drop 处于 PendingOpen 态的流必须立即从 pending_opens 移除"
            );
        }

        let stream_b = handle.send_request(&uri, &empty_req, None, None).unwrap();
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
        use crate::headers_dsl::dsl::{custom, inner};
        use crate::headers_dsl::{HeaderPlan, InnerHeader, Pseudo};

        let shared = Rc::new(UnsafeCell::new(H3Shared {
            slots: Slab::new(),
            next_generation: 1,
            stream_to_slot: HashMap::new(),
            pending_opens: VecDeque::new(),
            pending_opens_blocked: false,
            pending_cancels: Vec::new(),
            peer_streams_left_bidi: 4,
            page_size: DEFAULT_BUFFER_SIZE,
            free_pages: Vec::new(),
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
        let plan = HeaderPlan::builder()
            .h3_pseudo_order([
                Pseudo::Method,
                Pseudo::Scheme,
                Pseudo::Authority,
                Pseudo::Path,
            ])
            .slots([
                custom("Host", "spoof.h3.test"),
                custom("Connection", "close"),
                custom("TE", "deflate"),
                custom("TE", "trailers"),
                custom("User-Agent", "CustomUA/1.0"),
                custom("Cookie", "custom=1"),
                custom("X-Req-Id", "abc"),
                inner(InnerHeader::RemainingInner),
            ])
            .build();
        let req_headers = RequestHeaders::from_plan(plan);

        // 1. 显式 UA 与非空 Cookie 强制覆盖，且伪头部遵循 H3 专属顺序、Cookie 按条拆分
        let _s1 = handle
            .send_request(
                &uri,
                &req_headers,
                Some(b"jar=99; k2=v2"),
                Some("ExplicitH3/2.0"),
            )
            .unwrap();
        let headers1: Vec<(Vec<u8>, Vec<u8>)> = unsafe {
            (&*shared.get()).pending_opens[0]
                .headers
                .iter()
                .map(|h| (h.name().to_vec(), h.value().to_vec()))
                .collect()
        };
        let pseudos1: Vec<&[u8]> = headers1.iter().take(4).map(|(k, _)| k.as_slice()).collect();
        assert_eq!(
            pseudos1,
            vec![
                b":method".as_slice(),
                b":scheme",
                b":authority",
                b":path"
            ]
        );
        assert!(headers1.contains(&(b":authority".to_vec(), b"real.h3.test:8443".to_vec())));
        assert!(!headers1.iter().any(|(k, _)| k == b"host" || k == b"connection"));
        assert!(headers1.contains(&(b"te".to_vec(), b"trailers".to_vec())));
        assert!(!headers1.contains(&(b"te".to_vec(), b"deflate".to_vec())));
        assert_eq!(headers1.iter().filter(|(k, _)| k == b"user-agent").count(), 1);
        assert!(headers1.contains(&(b"user-agent".to_vec(), b"ExplicitH3/2.0".to_vec())));
        assert_eq!(headers1.iter().filter(|(k, _)| k == b"cookie").count(), 2);
        assert!(headers1.contains(&(b"cookie".to_vec(), b"jar=99".to_vec())));
        assert!(headers1.contains(&(b"cookie".to_vec(), b"k2=v2".to_vec())));
        assert!(headers1.contains(&(b"x-req-id".to_vec(), b"abc".to_vec())));

        // 2. 未配置显式 UA 且无 CookieJar 值时保留自定义 UA 与 Cookie
        let _s2 = handle.send_request(&uri, &req_headers, None, None).unwrap();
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
        let empty = RequestHeaders::default();
        assert!(matches!(
            handle.send_request(&uri, &empty, Some(b"bad\ncookie"), None),
            Err(H3Error::InvalidHeader(_))
        ));
    }

    #[test]
    fn h3_read_aligned_page_transfers_zero_copy_and_recycles_to_mem_pool() {
        let mem_pool = UnsafeCell::new(MemPool::new_with_capacity(2, 8192));
        let shared = Rc::new(UnsafeCell::new(H3Shared {
            slots: Slab::new(),
            next_generation: 1,
            stream_to_slot: HashMap::new(),
            pending_opens: VecDeque::new(),
            pending_opens_blocked: false,
            pending_cancels: Vec::new(),
            peer_streams_left_bidi: 4,
            page_size: 8192,
            free_pages: Vec::new(),
            goaway_received: false,
            shutdown: false,
            driver_exited: false,
            fatal_error: None,
            driver_waker: None,
        }));
        let handle = H3ClientHandle {
            shared: Rc::clone(&shared),
        };
        handle.configure_page_pool(8192, &mem_pool, 2);

        let uri: Uri = "https://127.0.0.1:443/zero_copy.bin".parse().unwrap();
        let mut stream = handle
            .send_request(&uri, &RequestHeaders::default(), None, None)
            .unwrap();

        // 模拟驱动将两块 4KB 对齐页直接填满并推入流队列（第一块记录原始指针用于验证零拷贝移交）
        let (orig_ptr, page1_data, page2_data) = unsafe {
            let st = &mut *shared.get();
            let mut p1 = st.take_free_page();
            let d1: Vec<u8> = (0..8192usize).map(|i| (i & 0xFF) as u8).collect();
            assert!(p1.try_extend_from_slice(&d1));
            let ptr1 = p1.as_ptr();

            let mut p2 = st.take_free_page();
            let d2: Vec<u8> = (0..1234usize).map(|i| ((i + 17) & 0xFF) as u8).collect();
            assert!(p2.try_extend_from_slice(&d2));

            let slot = &mut st.slots[stream.slot_id];
            slot.state = StreamState::RemoteFinished { stream_id: 0 };
            slot.data_queue.push_back(p1);
            slot.data_queue.push_back(p2);
            slot.buffered_bytes = d1.len() + d2.len();
            (ptr1, d1, d2)
        };

        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        // 1. 整页零拷贝移交：返回页指针必须与队列内原始 `PinData` 指针完全一致
        let got_p1 = {
            let mut fut = pin!(stream.read_aligned_page(&mem_pool, 8192, false));
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(Some(p))) => p,
                other => panic!("预期立即零拷贝移交第 1 页，实际: {:?}", other.is_ready()),
            }
        };
        assert_eq!(got_p1.as_ptr(), orig_ptr, "满页必须零拷贝直接移交原 4KB 对齐页指针");
        assert_eq!(got_p1.as_ref(), page1_data.as_slice());
        unsafe { (&mut *mem_pool.get()).recycle_aligned_page(got_p1) };

        // 2. 对第 2 页先用 `read_into_buf` 读走前 200 字节（推进 front_offset 而不 copy_within），再读走余下字节
        let mut prefix = Vec::new();
        {
            let mut fut = pin!(stream.read_into_buf(&mut prefix, 200));
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(200))));
        }
        assert_eq!(prefix, &page2_data[..200]);

        let got_tail = {
            let mut fut = pin!(stream.read_aligned_page(&mem_pool, 8192, true));
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(Some(p))) => p,
                _ => panic!("预期读出剩余尾块"),
            }
        };
        assert_eq!(got_tail.as_ref(), &page2_data[200..]);
        unsafe { (&mut *mem_pool.get()).recycle_aligned_page(got_tail) };

        // 3. 到达 FIN 返回 Ok(None)
        {
            let mut fut = pin!(stream.read_aligned_page(&mem_pool, 8192, false));
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(None))));
        }

        // 4. 连接回收后所有空闲 4KB 对齐页均归还 MemPool
        handle.drain_free_pages_into(&mem_pool);
        unsafe {
            assert!(
                (&*shared.get()).free_pages.is_empty(),
                "drain 后连接内不应残留未归还对齐页"
            );
            assert!(
                (&*mem_pool.get()).aligned_idle_count() >= 2,
                "归还后 MemPool 应回收全部 4KB 对齐页"
            );
        }
    }

    #[test]
    fn h3_tiered_replenish_and_precise_wakeup_avoid_over_alloc_and_spurious_wakes() {
        let mem_pool = UnsafeCell::new(MemPool::new_with_capacity(0, 8192));
        let shared = Rc::new(UnsafeCell::new(H3Shared {
            slots: Slab::new(),
            next_generation: 1,
            stream_to_slot: HashMap::new(),
            pending_opens: VecDeque::new(),
            pending_opens_blocked: false,
            pending_cancels: Vec::new(),
            peer_streams_left_bidi: 4,
            page_size: 8192,
            free_pages: Vec::new(),
            goaway_received: false,
            shutdown: false,
            driver_exited: false,
            fatal_error: None,
            driver_waker: None,
        }));

        // 1. 当 MemPool 为空时，tiered replenish 只硬分配到 hard_min(4)，绝不盲目分配到 soft_target(32)
        unsafe {
            let st = &mut *shared.get();
            st.replenish_from_mem_pool(&mem_pool, 4, 32);
            assert_eq!(st.free_pages.len(), 4);
        }

        // 2. 向 MemPool 归还 10 个既有空闲页后，tiered replenish 应零分配转移至 14 个（<= soft_target）
        unsafe {
            let pool = &mut *mem_pool.get();
            for _ in 0..10 {
                pool.recycle_aligned_page(PinData::new_zeroed(8192));
            }
            let st = &mut *shared.get();
            st.replenish_from_mem_pool(&mem_pool, 4, 32);
            assert_eq!(st.free_pages.len(), 14);
            assert_eq!((&*mem_pool.get()).aligned_idle_count(), 0);
        }

        // 3. 精准唤醒：等待 8192B 整页时，仅收到 1200B 不应触发唤醒；写满 8192B 后立即触发唤醒
        let mut p = PinData::new_zeroed(8192);
        assert!(p.try_extend_from_slice(&[0xAAu8; 1200]));
        let mut slot = H3StreamSlot {
            generation: 1,
            state: StreamState::Streaming { stream_id: 0 },
            response_head: None,
            data_queue: VecDeque::from([p]),
            front_offset: 0,
            buffered_bytes: 1200,
            readable_pending: false,
            wait_min_bytes: 8192,
            waker: Some(Waker::noop().clone()),
        };
        assert!(
            !should_wake_slot_for_body(&slot),
            "1200B 未满足 8192B 整页需求，不应空唤醒消费者"
        );

        // read_into_buf 场景（wait_min_bytes = 1）应立即触发唤醒
        slot.wait_min_bytes = 1;
        assert!(should_wake_slot_for_body(&slot));

        // 切回 8192B 并填满后应立即触发唤醒
        slot.wait_min_bytes = 8192;
        assert!(
            slot.data_queue
                .front_mut()
                .unwrap()
                .try_extend_from_slice(&[0xBBu8; 8192 - 1200])
        );
        slot.buffered_bytes = 8192;
        assert!(should_wake_slot_for_body(&slot));
    }

    #[test]
    fn h3_failed_stream_clears_stream_to_slot_and_blocks_aba_reuse() {
        let shared = Rc::new(UnsafeCell::new(H3Shared {
            slots: Slab::new(),
            next_generation: 1,
            stream_to_slot: HashMap::new(),
            pending_opens: VecDeque::new(),
            pending_opens_blocked: false,
            pending_cancels: Vec::new(),
            peer_streams_left_bidi: 4,
            page_size: DEFAULT_BUFFER_SIZE,
            free_pages: Vec::new(),
            goaway_received: false,
            shutdown: false,
            driver_exited: false,
            fatal_error: None,
            driver_waker: None,
        }));
        let handle = H3ClientHandle {
            shared: Rc::clone(&shared),
        };
        let uri: Uri = "https://127.0.0.1:443/aba.bin".parse().unwrap();
        let req = RequestHeaders::default();

        // 1. 流 A 绑定 stream_id=0，收到缺少 :status 的响应头进入 Failed 时必须立即移除 stream_to_slot
        let stream_a = handle.send_request(&uri, &req, None, None).unwrap();
        let slot_a = stream_a.slot_id;
        let gen_a = unsafe {
            let st = &mut *shared.get();
            let g = st.slots[slot_a].generation;
            st.slots[slot_a].state = StreamState::AwaitingHeaders { stream_id: 0 };
            st.stream_to_slot.insert(0, (slot_a, g));
            g
        };

        let bad_headers = vec![quiche::h3::Header::new(b"content-type", b"text/plain")];
        handle_h3_headers(&shared, 0, bad_headers);
        unsafe {
            let st = &*shared.get();
            assert!(matches!(st.slots[slot_a].state, StreamState::Failed(_)));
            assert!(
                !st.stream_to_slot.contains_key(&0),
                "流进入 Failed 态后必须立即移除 stream_to_slot 映射"
            );
        }

        // 2. 释放流 A 后新建流 B 复用相同 Slab 索引，即使人为注入旧代数映射，迟到事件也不得串流到流 B
        drop(stream_a);
        let stream_b = handle.send_request(&uri, &req, None, None).unwrap();
        assert_eq!(stream_b.slot_id, slot_a, "Slab 应复用槽位索引");
        unsafe {
            let st = &mut *shared.get();
            let gen_b = st.slots[slot_a].generation;
            assert_ne!(gen_a, gen_b);
            st.slots[slot_a].state = StreamState::AwaitingHeaders { stream_id: 4 };
            st.stream_to_slot.insert(4, (slot_a, gen_b));
            // 模拟陈旧 (slot_a, gen_a) 映射仍存在
            st.stream_to_slot.insert(0, (slot_a, gen_a));
        }

        // 旧流 0 的迟到响应头与重置事件均不得影响新流 B，且陈旧映射会被自动清理
        let stale_headers = vec![quiche::h3::Header::new(b":status", b"500")];
        assert!(!handle_h3_headers(&shared, 0, stale_headers));
        unsafe {
            let st = &mut *shared.get();
            assert!(!st.stream_to_slot.contains_key(&0));
            assert!(matches!(
                st.slots[slot_a].state,
                StreamState::AwaitingHeaders { stream_id: 4 }
            ));
            assert!(st.slots[slot_a].response_head.is_none());

            // 3. 对活跃流 B 触发 fail_stream_by_id（模拟 Reset/GoAway），同样必须立即清理映射
            st.slots[slot_a].waker = Some(Waker::noop().clone());
            assert!(st.fail_stream_by_id(
                4,
                H3Error::StreamReset {
                    stream_id: 4,
                    error_code: 0x010c,
                }
            ));
            assert!(!st.stream_to_slot.contains_key(&4));
            assert!(matches!(st.slots[slot_a].state, StreamState::Failed(_)));
        }

        drop(stream_b);
        unsafe {
            assert!((&*shared.get()).stream_to_slot.is_empty());
        }
    }
}
