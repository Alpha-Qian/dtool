//! 纯 Sans-I/O 自研 HTTP/2 客户端状态机（RFC 9113）。
//!
//! 职责单一：
//! - 管理 HTTP/2 连接前言、`SETTINGS` 协商、`PING` 自动应答、`GOAWAY` 优雅排空；
//! - 维护连接级（32 MiB）与流级（4 MiB）接收流量控制窗口与背压感知 `WINDOW_UPDATE`；
//! - 组装 `HEADERS` + `CONTINUATION` 头部块、过滤 `1xx` 临时响应、分发 `DATA` 块；
//! - 所有互斥生命周期状态均使用穷尽 `enum` 建模，零 `async`、零 I/O 耦合，可完全在内存中单元测试。

use std::cell::UnsafeCell;
use std::collections::{HashMap, VecDeque};

use smallvec::SmallVec;

use super::frame::{
    CLIENT_PREFACE, DEFAULT_MAX_FRAME_SIZE, ErrorCode, FLAG_END_STREAM, FLAG_PADDED, FLAG_PRIORITY,
    FRAME_CONTINUATION, FRAME_DATA, FRAME_HEADER_LEN, Frame, FrameHeader, MAX_FLOW_CONTROL_WINDOW,
    SETTINGS_ENABLE_PUSH, SETTINGS_HEADER_TABLE_SIZE, SETTINGS_INITIAL_WINDOW_SIZE,
    SETTINGS_MAX_CONCURRENT_STREAMS, SETTINGS_MAX_FRAME_SIZE, SettingParam, parse_frame,
    write_goaway_frame, write_headers_frames, write_ping_frame, write_rst_stream_frame,
    write_settings_frame, write_window_update_frame,
};
use super::hpack::{DEFAULT_HEADER_TABLE_SIZE, HpackDecoder, HpackEncoder};
use super::{H2Config, H2Error};
use crate::page_alloc::freeze_vec::PinData;
use crate::page_alloc::{DEFAULT_BUFFER_SIZE, MemPool, PAGE_SIZE, align_up_4k};

/// 默认 RFC 初始窗口大小（65,535 字节）
const RFC_DEFAULT_WINDOW: u32 = 65_535;
/// 客户端通告的本地单帧最大负载（64 KiB，契合 dtool 默认 64KB 页缓冲）
const LOCAL_MAX_FRAME_SIZE: u32 = 64 * 1024;
/// 单条 H2 连接本地暂存的空闲 4KB 对齐页数量上限（超出直接释放，避免单连接独占过多内存）
const MAX_LOCAL_FREE_PAGES: usize = 64;
/// 允许保留容量的控制帧临时缓冲区上限
const MAX_POOLED_CTRL_CAP: usize = 16 * 1024;
/// 允许回收复用的出站帧缓冲最大容量
const MAX_POOLED_TX_CAP: usize = 64 * 1024;

/// 从外部明文源同步拉取字节的结果（用于让 TLS 解密或明文切片零中转直接写入目标缓冲区）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaintextPull {
    /// 成功写入 `n` 字节明文（`n > 0`）
    Bytes(usize),
    /// 当前暂无更多明文可读，等待下次网络收包
    WantMore,
    /// 对端已到达 EOF
    Eof,
}

/// 零拷贝 4KB 对齐页读取轮询结果。
pub(crate) enum AlignedPagePoll {
    /// 成功取出完整或终态 4KB 地址对齐内存页
    Page(PinData),
    /// 流已到达干净 `END_STREAM`
    Eof,
    /// 当前尚无满足交付条件的就绪页，需挂起等待驱动唤醒
    Pending,
}

/// 入站 HTTP/2 流式帧解析状态机。
///
/// 彻底消除整连接入站大缓冲 `rx_buf` 的二次拷贝：
/// - 9 字节帧头直接读入固定栈数组；
/// - 仅控制帧与 `HEADERS`/`CONTINUATION` 使用轻量 `ctrl_buf`；
/// - `DATA` 帧负载直接流式解密/拷贝进目标流的 4KB 地址对齐 [`PinData`] 内存页。
#[derive(Debug)]
enum FrameReadState {
    /// 正在累积 9 字节帧头
    Header {
        buf: [u8; FRAME_HEADER_LEN],
        filled: usize,
    },
    /// 正在累积非 DATA 帧（控制帧 / HEADERS / CONTINUATION）负载至 `ctrl_buf`
    ControlPayload { header: FrameHeader, filled: usize },
    /// 正在流式消费 `DATA` 帧负载（直接写入目标流 4KB 地址对齐 [`PinData`] 页或静默丢弃）
    DataPayload {
        stream_id: u32,
        flags: u8,
        /// 尚未从流中消费的整帧总剩余字节数（含未读 `pad_len`、应用负载与末尾 Padding）
        frame_remaining: usize,
        /// 若带 `FLAG_PADDED` 且尚未读到首字节 `pad_len`，则为 `true`
        need_pad_len: bool,
        /// 本帧剩余需要交付给应用的纯数据字节数（不含末尾 Padding）
        data_remaining: usize,
        /// 本帧末尾待跳过丢弃的 Padding 字节数
        pad_remaining: usize,
        /// 是否静默丢弃（流已重置/取消/处于 Failed 态）
        discard: bool,
    },
}

/// 已解码完成的 HTTP/2 响应头。
#[derive(Debug, Clone)]
pub struct H2ResponseHead {
    pub status: u16,
    pub headers: Vec<(String, Vec<u8>)>,
}

/// 头部块 `CONTINUATION` 组装状态机（RFC 9113 §6.10 禁止任何帧插队）。
#[derive(Debug)]
enum ContinuationState {
    Idle,
    Collecting {
        stream_id: u32,
        end_stream: bool,
        buf: Vec<u8>,
    },
}

/// 单条 HTTP/2 客户端响应流的生命周期状态机。
#[derive(Debug)]
enum StreamPhase {
    /// 已发送请求，等待最终（非 1xx）响应头
    AwaitingHeaders,
    /// 已收到最终响应头，正在接收 DATA 帧
    Streaming,
    /// 已收到远端 END_STREAM，不再接收数据
    RemoteClosed,
    /// 流被远端重置或发生流级错误
    Failed(H2Error),
}

struct StreamEntry {
    phase: StreamPhase,
    /// 最终响应头（待消费方取出）
    response_head: Option<H2ResponseHead>,
    /// 由帧解析状态机直接填充的 4KB 地址对齐 [`PinData`] 内存页队列（零中转拷贝）
    data_queue: VecDeque<PinData>,
    /// 队首对齐页的已读游标偏移（避免部分消费时执行 `copy_within`）
    front_offset: usize,
    /// 当前队列中未消费字节总数（用于流取消时向连接级窗口精确归还信用）
    buffered_bytes: usize,
    /// 本端剩余可接收流级流控窗口
    local_recv_window: i64,
    /// 本流已被应用消费但尚未发出 `WINDOW_UPDATE` 的字节数
    consumed_unacked: u32,
    /// 对端可接收的流发送窗口（GET 请求无请求体，但按规范随 SETTINGS 追踪）
    peer_send_window: i64,
    /// 当前挂起读协程期望的最小可读字节阈值（用于精准唤醒，避免 TLS 16 KiB 记录多次空唤醒 64 KiB 页消费者）
    wait_min_bytes: usize,
}

/// 头部块字节来源：单帧 `HEADERS` 直接零拷贝借用 `ctrl_buf` 切片，`CONTINUATION` 拼装完毕走临时拥有缓冲。
enum HeaderBlockSource<'a> {
    CtrlSlice(usize, usize),
    Owned(&'a [u8]),
}

/// `H2Proto` 处理入站字节后产出的流事件，供上层异步驱动唤醒对应协程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtoWake {
    Stream(u32),
    AllStreams,
}

/// 纯 Sans-I/O HTTP/2 客户端协议状态机。
pub struct H2Proto {
    config: H2Config,
    /// 流式入站帧解析状态机（直接将 DATA 载荷解密/拷贝至目标流 4KB 对齐页）
    read_state: FrameReadState,
    /// 仅用于非 DATA 控制帧与 HEADERS/CONTINUATION 帧的轻量复用缓冲
    ctrl_buf: Vec<u8>,
    /// 待发送至底层传输层的出站明文帧队列
    tx_buf: Vec<u8>,
    /// 可复用的请求头 HPACK 编码临时缓冲，避免每次请求重复分配
    header_scratch: Vec<u8>,
    /// 本连接用于直接接收响应体的 4KB 地址对齐页尺寸（与 `DownloadConfig::buffer_size` 对齐）
    page_size: usize,
    /// 来自 [`MemPool`] 或流回收的空闲 4KB 地址对齐内存页池，供 DATA 帧零中转直接写入
    free_pages: Vec<PinData>,
    hpack_enc: HpackEncoder,
    hpack_dec: HpackDecoder,

    /// 下一个将要分配的客户端奇数流 ID（1, 3, 5, ...）
    next_stream_id: u32,
    /// 活跃流表
    streams: HashMap<u32, StreamEntry>,
    /// 已被本地主动取消/释放但远端可能仍有在途 DATA 帧到达的流集合（防止误判协议错误并保持连接流控一致）
    recently_reset: VecDeque<u32>,

    /// 对端通告的最大并发流数量（保守默认 100，收到对端 SETTINGS 后更新）
    peer_max_concurrent_streams: u32,
    /// 对端通告的单帧最大负载
    peer_max_frame_size: u32,
    /// 对端通告的初始流发送窗口
    peer_initial_window_size: i64,

    /// 本端通告给对端的连接级接收窗口目标与剩余量
    local_conn_window: i64,
    conn_consumed_unacked: u32,

    /// CONTINUATION 帧组装状态
    continuation: ContinuationState,
    /// 若收到 GOAWAY，记录 `(last_stream_id, error_code)`
    goaway_received: Option<(u32, u32)>,
    /// 若发生不可恢复的连接级错误，冻结连接
    fatal_error: Option<H2Error>,
}

impl H2Proto {
    /// 初始化客户端 HTTP/2 状态机，并立即将连接前言、`SETTINGS` 与初始连接级 `WINDOW_UPDATE` 写入出站队列。
    pub fn new(config: H2Config) -> Self {
        let local_stream_win = config
            .initial_stream_window_size
            .clamp(RFC_DEFAULT_WINDOW, MAX_FLOW_CONTROL_WINDOW);
        let local_conn_win = config
            .initial_connection_window_size
            .clamp(RFC_DEFAULT_WINDOW, MAX_FLOW_CONTROL_WINDOW);
        let local_max_frame = config
            .max_frame_size
            .clamp(DEFAULT_MAX_FRAME_SIZE, LOCAL_MAX_FRAME_SIZE);

        let mut tx_buf = Vec::with_capacity(256);
        tx_buf.extend_from_slice(CLIENT_PREFACE);
        write_settings_frame(
            &mut tx_buf,
            &[
                SettingParam {
                    id: SETTINGS_HEADER_TABLE_SIZE,
                    value: DEFAULT_HEADER_TABLE_SIZE as u32,
                },
                SettingParam {
                    id: SETTINGS_ENABLE_PUSH,
                    value: 0,
                },
                SettingParam {
                    id: SETTINGS_INITIAL_WINDOW_SIZE,
                    value: local_stream_win,
                },
                SettingParam {
                    id: SETTINGS_MAX_FRAME_SIZE,
                    value: local_max_frame,
                },
            ],
            false,
        );
        if local_conn_win > RFC_DEFAULT_WINDOW {
            write_window_update_frame(&mut tx_buf, 0, local_conn_win - RFC_DEFAULT_WINDOW);
        }

        let mut cfg = config;
        cfg.initial_stream_window_size = local_stream_win;
        cfg.initial_connection_window_size = local_conn_win;
        cfg.max_frame_size = local_max_frame;

        Self {
            config: cfg,
            read_state: FrameReadState::Header {
                buf: [0u8; FRAME_HEADER_LEN],
                filled: 0,
            },
            ctrl_buf: Vec::with_capacity(1024),
            tx_buf,
            header_scratch: Vec::with_capacity(256),
            page_size: DEFAULT_BUFFER_SIZE,
            free_pages: Vec::new(),
            hpack_enc: HpackEncoder::new(DEFAULT_HEADER_TABLE_SIZE),
            hpack_dec: HpackDecoder::new(
                DEFAULT_HEADER_TABLE_SIZE,
                super::hpack::DEFAULT_MAX_HEADER_LIST_SIZE,
            ),
            next_stream_id: 1,
            streams: HashMap::new(),
            recently_reset: VecDeque::new(),
            peer_max_concurrent_streams: 100,
            peer_max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            peer_initial_window_size: RFC_DEFAULT_WINDOW as i64,
            local_conn_window: local_conn_win as i64,
            conn_consumed_unacked: 0,
            continuation: ContinuationState::Idle,
            goaway_received: None,
            fatal_error: None,
        }
    }

    /// 配置本连接的 4KB 对齐目标页尺寸，并从外部 [`MemPool`] 预补充空闲对齐页供 DATA 帧直写。
    pub(crate) fn configure_page_pool(
        &mut self,
        page_size: usize,
        mem_pool: &UnsafeCell<MemPool>,
        prefill_pages: usize,
    ) {
        let aligned = align_up_4k(page_size.max(PAGE_SIZE));
        if self.page_size != aligned {
            self.drain_free_pages_into(mem_pool);
            self.page_size = aligned;
        }
        let soft = self.recommended_soft_free_pages();
        self.replenish_from_mem_pool_tiered(mem_pool, prefill_pages, soft);
    }

    #[inline]
    fn recommended_soft_free_pages(&self) -> usize {
        self.streams
            .len()
            .max(1)
            .saturating_mul(8)
            .clamp(24, MAX_LOCAL_FREE_PAGES)
    }

    /// 检查本地空闲页是否见底且存在已写满的就绪页，提示驱动协作让出以便消费者消费并补页。
    #[inline]
    pub(crate) fn should_yield_for_free_pages(&self) -> bool {
        self.free_pages.len() <= 4
            && self
                .streams
                .values()
                .any(|s| s.data_queue.front().is_some_and(PinData::is_full))
    }

    /// 确保本连接空闲对齐页池中至少有 `min_pages` 块（不足允许新分配），
    /// 并尽量从外部 [`MemPool`] 零分配转移已有空闲对齐页直至 `soft_target`。
    pub(crate) fn replenish_from_mem_pool_tiered(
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
        // SAFETY: `mem_pool` 与 `H2Proto` 指向不同对象，单线程同步申请 4KB 对齐页后立即释放借用。
        let pool = unsafe { &mut *mem_pool.get() };
        while matching < hard_cap && self.free_pages.len() < MAX_LOCAL_FREE_PAGES {
            self.free_pages
                .push(pool.aligned_page_with_capacity(target));
            matching += 1;
        }
        while matching < soft_cap && self.free_pages.len() < MAX_LOCAL_FREE_PAGES {
            let Some(page) = pool.try_pop_aligned_page_with_capacity(target) else {
                break;
            };
            self.free_pages.push(page);
            matching += 1;
        }
    }

    /// 将本连接空闲对齐页池中暂存的所有 4KB 地址对齐页归还外部 [`MemPool`]。
    pub(crate) fn drain_free_pages_into(&mut self, mem_pool: &UnsafeCell<MemPool>) {
        // SAFETY: `mem_pool` 与 `H2Proto` 指向不同对象，单线程同步批量归还全部空闲 4KB 对齐页。
        let pool = unsafe { &mut *mem_pool.get() };
        pool.extend_aligned(self.free_pages.drain(..));
    }

    #[inline]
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

    #[inline]
    fn recycle_free_page(&mut self, mut page: PinData) {
        page.clear();
        if page.capacity() == self.page_size && self.free_pages.len() < MAX_LOCAL_FREE_PAGES {
            self.free_pages.push(page);
        }
    }

    /// 是否仍有待发送的出站字节。
    #[inline]
    pub fn has_pending_tx(&self) -> bool {
        !self.tx_buf.is_empty()
    }

    /// 借用当前全部待发送出站字节（供 TLS 同步加密路径零移交写入）。
    #[inline]
    pub fn tx_slice(&self) -> &[u8] {
        &self.tx_buf
    }

    /// 清空已同步消耗完毕的出站字节，同时保留底层容量供后续复用。
    #[inline]
    pub fn clear_tx(&mut self) {
        self.tx_buf.clear();
    }

    /// 取出全部待发送出站字节（明文异步写入完成后请配合 [`Self::recycle_tx`] 归还容量）。
    #[inline]
    pub fn take_tx(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.tx_buf)
    }

    /// 归还已发送完毕的出站帧缓冲区以复用容量，避免每次发帧重新向堆分配。
    #[inline]
    pub fn recycle_tx(&mut self, mut buf: Vec<u8>) {
        buf.clear();
        if self.tx_buf.is_empty()
            && buf.capacity() > self.tx_buf.capacity()
            && buf.capacity() <= MAX_POOLED_TX_CAP
        {
            self.tx_buf = buf;
        }
    }

    #[inline]
    fn push_wake(wakes: &mut Vec<ProtoWake>, wake: ProtoWake) {
        if matches!(wake, ProtoWake::AllStreams) {
            wakes.clear();
            wakes.push(ProtoWake::AllStreams);
            return;
        }
        if wakes.contains(&ProtoWake::AllStreams) || wakes.contains(&wake) {
            return;
        }
        wakes.push(wake);
    }

    /// 当前活跃流数量。
    #[inline]
    pub fn active_stream_count(&self) -> usize {
        self.streams.len()
    }

    /// 对端允许的最大并发流数量。
    #[inline]
    pub fn peer_max_concurrent_streams(&self) -> u32 {
        self.peer_max_concurrent_streams
    }

    /// 是否可以继续在此连接上新开请求流。
    pub fn can_open_stream(&self) -> bool {
        self.fatal_error.is_none()
            && self.goaway_received.is_none()
            && self.next_stream_id <= 0x7FFF_FFFD
            && (self.streams.len() as u32) < self.peer_max_concurrent_streams
    }

    /// 连接是否已收到 GOAWAY 或进入不可恢复错误态。
    #[inline]
    pub fn is_closed_or_draining(&self) -> bool {
        self.fatal_error.is_some() || self.goaway_received.is_some()
    }

    /// 在此连接上打开新客户端流并发送无请求体的 `HEADERS (END_STREAM)` 请求。
    pub fn open_request_stream<'a, I>(&mut self, headers: I) -> Result<u32, H2Error>
    where
        I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
    {
        if let Some(err) = &self.fatal_error {
            return Err(err.clone());
        }
        if let Some((last_stream_id, error_code)) = self.goaway_received {
            return Err(H2Error::GoAway {
                last_stream_id,
                error_code,
            });
        }
        if self.next_stream_id > 0x7FFF_FFFD {
            return Err(H2Error::StreamIdExhausted);
        }
        if (self.streams.len() as u32) >= self.peer_max_concurrent_streams {
            return Err(H2Error::MaxConcurrentStreamsReached);
        }

        let stream_id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.saturating_add(2);

        self.header_scratch.clear();
        self.hpack_enc.encode(headers, &mut self.header_scratch);
        write_headers_frames(
            &mut self.tx_buf,
            stream_id,
            &self.header_scratch,
            true,
            self.peer_max_frame_size,
        );

        self.streams.insert(
            stream_id,
            StreamEntry {
                phase: StreamPhase::AwaitingHeaders,
                response_head: None,
                data_queue: VecDeque::new(),
                front_offset: 0,
                buffered_bytes: 0,
                local_recv_window: self.config.initial_stream_window_size as i64,
                consumed_unacked: 0,
                peer_send_window: self.peer_initial_window_size,
                wait_min_bytes: 0,
            },
        );

        Ok(stream_id)
    }

    /// 喂入来自底层网络的明文字节并驱动全部完整帧状态转换，返回需要唤醒的流列表。
    pub fn receive_bytes(&mut self, bytes: &[u8]) -> Result<Vec<ProtoWake>, H2Error> {
        let mut wakes = Vec::new();
        self.receive_bytes_into(bytes, &mut wakes)?;
        Ok(wakes)
    }

    /// 喂入来自底层网络的明文字节并将需要唤醒的流去重写回可复用的 `wakes` 缓冲区（零中转缓冲，DATA 帧直接写入 4KB 对齐页）。
    pub fn receive_bytes_into(
        &mut self,
        mut bytes: &[u8],
        wakes: &mut Vec<ProtoWake>,
    ) -> Result<(), H2Error> {
        let _ = self.receive_from_reader(wakes, |dst| {
            if bytes.is_empty() {
                return Ok(PlaintextPull::WantMore);
            }
            let n = bytes.len().min(dst.len());
            dst[..n].copy_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            Ok(PlaintextPull::Bytes(n))
        })?;
        Ok(())
    }

    /// 从同步明文拉取源（如 BoringSSL `TlsCodec::read_plaintext`）直接驱动流式 HTTP/2 帧解析：
    /// - 9 字节帧头直接读入固定栈数组；
    /// - 非 DATA 控制帧与 HEADERS 负载直接读入复用 `ctrl_buf`；
    /// - `DATA` 帧负载直接解密/写入目标流的 4KB 地址对齐 [`PinData`] 内存页，彻底消除 `plain_scratch`、`rx_buf` 与 `chunk_pool` 多余拷贝。
    ///
    /// 返回 `Ok(true)` 表示上游报告了 `PlaintextPull::Eof`，返回 `Ok(false)` 表示当前暂无更多可读字节。
    pub fn receive_from_reader<F>(
        &mut self,
        wakes: &mut Vec<ProtoWake>,
        mut read_plain: F,
    ) -> Result<bool, H2Error>
    where
        F: FnMut(&mut [u8]) -> Result<PlaintextPull, H2Error>,
    {
        wakes.clear();
        if let Some(err) = &self.fatal_error {
            return Err(err.clone());
        }

        loop {
            match &mut self.read_state {
                FrameReadState::Header { buf, filled } => {
                    match read_plain(&mut buf[*filled..FRAME_HEADER_LEN])? {
                        PlaintextPull::WantMore | PlaintextPull::Bytes(0) => return Ok(false),
                        PlaintextPull::Eof => return Ok(true),
                        PlaintextPull::Bytes(n) => {
                            *filled += n;
                            if *filled < FRAME_HEADER_LEN {
                                continue;
                            }
                            let header = FrameHeader::parse(buf);
                            if let Err(err) = self.on_frame_header(header, wakes) {
                                self.fail_protocol(err.clone());
                                return Err(err);
                            }
                        }
                    }
                }
                FrameReadState::ControlPayload { header, filled } => {
                    let hdr = *header;
                    let target = hdr.length as usize;
                    match read_plain(&mut self.ctrl_buf[*filled..target])? {
                        PlaintextPull::WantMore | PlaintextPull::Bytes(0) => return Ok(false),
                        PlaintextPull::Eof => return Ok(true),
                        PlaintextPull::Bytes(n) => {
                            *filled += n;
                            if *filled < target {
                                continue;
                            }
                            self.read_state = FrameReadState::Header {
                                buf: [0u8; FRAME_HEADER_LEN],
                                filled: 0,
                            };
                            let res = self.process_control_frame(hdr, target, wakes);
                            if self.ctrl_buf.capacity() > MAX_POOLED_CTRL_CAP {
                                self.ctrl_buf = Vec::with_capacity(1024);
                            }
                            if let Err(err) = res {
                                self.fail_protocol(err.clone());
                                return Err(err);
                            }
                        }
                    }
                }
                FrameReadState::DataPayload { .. } => {
                    let (
                        stream_id,
                        flags,
                        mut frame_remaining,
                        mut need_pad_len,
                        mut data_remaining,
                        mut pad_remaining,
                        discard,
                    ) = match self.read_state {
                        FrameReadState::DataPayload {
                            stream_id,
                            flags,
                            frame_remaining,
                            need_pad_len,
                            data_remaining,
                            pad_remaining,
                            discard,
                        } => (
                            stream_id,
                            flags,
                            frame_remaining,
                            need_pad_len,
                            data_remaining,
                            pad_remaining,
                            discard,
                        ),
                        _ => unreachable!(),
                    };

                    if need_pad_len {
                        let mut pad_byte = [0u8; 1];
                        match read_plain(&mut pad_byte)? {
                            PlaintextPull::WantMore | PlaintextPull::Bytes(0) => return Ok(false),
                            PlaintextPull::Eof => return Ok(true),
                            PlaintextPull::Bytes(_) => {
                                let pad_len = pad_byte[0] as usize;
                                frame_remaining -= 1;
                                if pad_len > frame_remaining {
                                    let err = H2Error::Protocol(
                                        ErrorCode::ProtocolError,
                                        "帧 Padding 长度大于可用负载长度",
                                    );
                                    self.fail_protocol(err.clone());
                                    return Err(err);
                                }
                                // Pad Length 字节不交付应用，立即归还流控窗口信用
                                self.account_conn_consumed(1);
                                if !discard
                                    && let Some(st) = self.streams.get_mut(&stream_id)
                                    && matches!(st.phase, StreamPhase::Streaming)
                                {
                                    st.consumed_unacked = st.consumed_unacked.saturating_add(1);
                                }
                                need_pad_len = false;
                                pad_remaining = pad_len;
                                data_remaining = frame_remaining - pad_len;
                            }
                        }
                    } else if data_remaining > 0 {
                        let active_streaming = !discard
                            && self
                                .streams
                                .get(&stream_id)
                                .is_some_and(|st| matches!(st.phase, StreamPhase::Streaming));

                        if active_streaming {
                            let need_new_page = self
                                .streams
                                .get(&stream_id)
                                .is_some_and(|st| st.data_queue.back().is_none_or(PinData::is_full));
                            let pushed_new = if need_new_page {
                                let page = self.take_free_page();
                                self.streams
                                    .get_mut(&stream_id)
                                    .unwrap()
                                    .data_queue
                                    .push_back(page);
                                true
                            } else {
                                false
                            };

                            let mut saw_eof = false;
                            let mut want_more = false;
                            let read_res = {
                                let back = self
                                    .streams
                                    .get_mut(&stream_id)
                                    .unwrap()
                                    .data_queue
                                    .back_mut()
                                    .unwrap();
                                back.fill_spare(|spare| {
                                    let cap = spare.len().min(data_remaining);
                                    match read_plain(&mut spare[..cap])? {
                                        PlaintextPull::Bytes(n) => {
                                            if n == 0 {
                                                want_more = true;
                                            }
                                            Ok(n)
                                        }
                                        PlaintextPull::WantMore => {
                                            want_more = true;
                                            Ok(0)
                                        }
                                        PlaintextPull::Eof => {
                                            saw_eof = true;
                                            Ok(0)
                                        }
                                    }
                                })
                            };

                            match read_res {
                                Ok(n) if n > 0 => {
                                    let should_wake = if let Some(st) = self.streams.get_mut(&stream_id)
                                    {
                                        st.buffered_bytes += n;
                                        let min_bytes = st.wait_min_bytes.max(1);
                                        if st.front_offset == 0 {
                                            st.data_queue.len() > 1
                                                || st.data_queue.front().is_some_and(|f| {
                                                    f.is_full() || f.len() >= min_bytes
                                                })
                                        } else {
                                            st.buffered_bytes >= min_bytes
                                        }
                                    } else {
                                        false
                                    };
                                    data_remaining -= n;
                                    frame_remaining -= n;
                                    if should_wake {
                                        Self::push_wake(wakes, ProtoWake::Stream(stream_id));
                                    }
                                }
                                Ok(_) => {
                                    if pushed_new
                                        && let Some(st) = self.streams.get_mut(&stream_id)
                                        && st.data_queue.back().is_some_and(PinData::is_empty)
                                        && let Some(empty) = st.data_queue.pop_back()
                                    {
                                        self.recycle_free_page(empty);
                                    }
                                    self.read_state = FrameReadState::DataPayload {
                                        stream_id,
                                        flags,
                                        frame_remaining,
                                        need_pad_len,
                                        data_remaining,
                                        pad_remaining,
                                        discard,
                                    };
                                    return Ok(saw_eof);
                                }
                                Err(e) => {
                                    if pushed_new
                                        && let Some(st) = self.streams.get_mut(&stream_id)
                                        && st.data_queue.back().is_some_and(PinData::is_empty)
                                        && let Some(empty) = st.data_queue.pop_back()
                                    {
                                        self.recycle_free_page(empty);
                                    }
                                    return Err(e);
                                }
                            }
                        } else {
                            let mut trash = [0u8; 1024];
                            let cap = trash.len().min(data_remaining);
                            match read_plain(&mut trash[..cap])? {
                                PlaintextPull::WantMore | PlaintextPull::Bytes(0) => {
                                    return Ok(false);
                                }
                                PlaintextPull::Eof => return Ok(true),
                                PlaintextPull::Bytes(n) => {
                                    data_remaining -= n;
                                    frame_remaining -= n;
                                    self.account_conn_consumed(n as u32);
                                }
                            }
                        }
                    } else if pad_remaining > 0 {
                        // RFC 9113: `pad_len <= 255`，单次即可消费全部末尾 Padding
                        let mut trash = [0u8; 256];
                        let cap = trash.len().min(pad_remaining);
                        match read_plain(&mut trash[..cap])? {
                            PlaintextPull::WantMore | PlaintextPull::Bytes(0) => return Ok(false),
                            PlaintextPull::Eof => return Ok(true),
                            PlaintextPull::Bytes(n) => {
                                pad_remaining -= n;
                                frame_remaining -= n;
                                self.account_conn_consumed(n as u32);
                                if !discard
                                    && let Some(st) = self.streams.get_mut(&stream_id)
                                    && matches!(st.phase, StreamPhase::Streaming)
                                {
                                    st.consumed_unacked =
                                        st.consumed_unacked.saturating_add(n as u32);
                                }
                            }
                        }
                    }

                    if frame_remaining == 0 {
                        self.finish_data_frame(stream_id, flags, discard, wakes);
                        self.read_state = FrameReadState::Header {
                            buf: [0u8; FRAME_HEADER_LEN],
                            filled: 0,
                        };
                    } else {
                        self.read_state = FrameReadState::DataPayload {
                            stream_id,
                            flags,
                            frame_remaining,
                            need_pad_len,
                            data_remaining,
                            pad_remaining,
                            discard,
                        };
                    }
                }
            }
        }
    }

    fn fail_protocol(&mut self, err: H2Error) {
        let code = match &err {
            H2Error::Protocol(c, _) => *c,
            H2Error::Compression(_) => ErrorCode::CompressionError,
            _ => ErrorCode::InternalError,
        };
        self.enter_fatal(code, err);
    }

    fn on_frame_header(
        &mut self,
        header: FrameHeader,
        wakes: &mut Vec<ProtoWake>,
    ) -> Result<(), H2Error> {
        if header.length > self.config.max_frame_size {
            return Err(H2Error::Protocol(
                ErrorCode::FrameSizeError,
                "对端发送帧长度超出本端通告的 SETTINGS_MAX_FRAME_SIZE",
            ));
        }

        // RFC 9113 §6.10：处于 CONTINUATION 组装期时，禁止任何非本流 CONTINUATION 帧插队
        if let ContinuationState::Collecting { stream_id, .. } = &self.continuation
            && (header.frame_type != FRAME_CONTINUATION || header.stream_id != *stream_id)
        {
            return Err(H2Error::Protocol(
                ErrorCode::ProtocolError,
                "HEADERS 未收到 END_HEADERS 前出现其他帧插队",
            ));
        }

        if header.frame_type == FRAME_DATA {
            if header.stream_id == 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "DATA 帧的 stream_id 不能为 0",
                ));
            }
            let padded = (header.flags & FLAG_PADDED) != 0;
            if padded && header.length == 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::FrameSizeError,
                    "带 PADDED 标志的帧缺少 Pad Length 字节",
                ));
            }

            let flow_len = header.length;
            // 无论该流是否已本地重置，连接级流控窗口必须始终按整帧长（含 Padding）扣减
            self.local_conn_window -= flow_len as i64;
            if self.local_conn_window < 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::FlowControlError,
                    "对端发送 DATA 超出连接级接收窗口",
                ));
            }
            // 若连接窗口跌破单页阈值，唤醒全部活跃流以便小窗口场景下及时排空并回送 WINDOW_UPDATE（杜绝死锁）
            if self.local_conn_window < self.page_size as i64 {
                Self::push_wake(wakes, ProtoWake::AllStreams);
            }

            let stream_id = header.stream_id;
            let mut discard = false;
            let mut stream_flow_err = false;
            if let Some(st) = self.streams.get_mut(&stream_id) {
                match &st.phase {
                    StreamPhase::AwaitingHeaders => {
                        self.account_conn_consumed(flow_len);
                        return Err(H2Error::Protocol(
                            ErrorCode::ProtocolError,
                            "在收到响应 HEADERS 之前收到了 DATA 帧",
                        ));
                    }
                    StreamPhase::RemoteClosed => {
                        self.account_conn_consumed(flow_len);
                        return Err(H2Error::Protocol(
                            ErrorCode::StreamClosed,
                            "在流收到 END_STREAM 后继续收到 DATA 帧",
                        ));
                    }
                    StreamPhase::Failed(_) => {
                        // 保留既有 Failed 状态，丢弃迟到载荷并归还连接流控信用
                        discard = true;
                    }
                    StreamPhase::Streaming => {
                        st.local_recv_window -= flow_len as i64;
                        if st.local_recv_window < 0 {
                            stream_flow_err = true;
                            st.phase = StreamPhase::Failed(H2Error::Protocol(
                                ErrorCode::FlowControlError,
                                "对端发送 DATA 超出流级接收窗口",
                            ));
                            discard = true;
                        } else if st.local_recv_window < self.page_size as i64 {
                            Self::push_wake(wakes, ProtoWake::Stream(stream_id));
                        }
                    }
                }
            } else {
                // 若该流刚刚被本端主动取消（如两阶段嗅探收缩流 1 发送了 RST_STREAM），
                // 静默丢弃在途 DATA 并立刻归还连接级窗口信用，防止误报错误或泄漏连接窗口
                discard = true;
                if !self.recently_reset.contains(&stream_id) {
                    write_rst_stream_frame(&mut self.tx_buf, stream_id, ErrorCode::StreamClosed);
                }
            }

            if stream_flow_err {
                write_rst_stream_frame(&mut self.tx_buf, stream_id, ErrorCode::FlowControlError);
                Self::push_wake(wakes, ProtoWake::Stream(stream_id));
            }

            if header.length == 0 {
                self.finish_data_frame(stream_id, header.flags, discard, wakes);
                self.read_state = FrameReadState::Header {
                    buf: [0u8; FRAME_HEADER_LEN],
                    filled: 0,
                };
            } else {
                self.read_state = FrameReadState::DataPayload {
                    stream_id,
                    flags: header.flags,
                    frame_remaining: header.length as usize,
                    need_pad_len: padded,
                    data_remaining: if padded { 0 } else { header.length as usize },
                    pad_remaining: 0,
                    discard,
                };
            }
            return Ok(());
        }

        // 非 DATA 帧：控制帧或 HEADERS/CONTINUATION
        if header.length == 0 {
            self.read_state = FrameReadState::Header {
                buf: [0u8; FRAME_HEADER_LEN],
                filled: 0,
            };
            return self.process_control_frame(header, 0, wakes);
        }

        let target = header.length as usize;
        self.ctrl_buf.resize(target, 0);
        self.read_state = FrameReadState::ControlPayload { header, filled: 0 };
        Ok(())
    }

    fn finish_data_frame(
        &mut self,
        stream_id: u32,
        flags: u8,
        discard: bool,
        wakes: &mut Vec<ProtoWake>,
    ) {
        if discard {
            return;
        }
        let end_stream = (flags & FLAG_END_STREAM) != 0;
        let active_streaming = self
            .streams
            .get(&stream_id)
            .is_some_and(|st| matches!(st.phase, StreamPhase::Streaming));
        if !active_streaming {
            return;
        }
        if end_stream {
            if let Some(st) = self.streams.get_mut(&stream_id) {
                st.phase = StreamPhase::RemoteClosed;
            }
            Self::push_wake(wakes, ProtoWake::Stream(stream_id));
        } else {
            // 若 Padding 消耗触发流级窗口补充且流未关闭
            self.maybe_emit_stream_window_update(stream_id);
        }
    }

    fn process_control_frame(
        &mut self,
        header: FrameHeader,
        payload_len: usize,
        wakes: &mut Vec<ProtoWake>,
    ) -> Result<(), H2Error> {
        let payload = &self.ctrl_buf[..payload_len];
        let frame = parse_frame(header, payload)?;

        match frame {
            Frame::Settings { ack, params } => {
                if !ack {
                    for p in params {
                        match p.id {
                            SETTINGS_HEADER_TABLE_SIZE => {
                                self.hpack_enc.update_max_table_size(p.value as usize);
                            }
                            SETTINGS_MAX_CONCURRENT_STREAMS => {
                                self.peer_max_concurrent_streams = p.value;
                            }
                            SETTINGS_INITIAL_WINDOW_SIZE => {
                                let new_win = p.value as i64;
                                let delta = new_win - self.peer_initial_window_size;
                                self.peer_initial_window_size = new_win;
                                for st in self.streams.values_mut() {
                                    st.peer_send_window += delta;
                                    if st.peer_send_window > MAX_FLOW_CONTROL_WINDOW as i64 {
                                        return Err(H2Error::Protocol(
                                            ErrorCode::FlowControlError,
                                            "SETTINGS_INITIAL_WINDOW_SIZE 调整导致发送窗口溢出",
                                        ));
                                    }
                                }
                            }
                            SETTINGS_MAX_FRAME_SIZE => {
                                self.peer_max_frame_size = p.value;
                            }
                            _ => {}
                        }
                    }
                    // RFC 9113 §6.5：必须回复 SETTINGS ACK
                    write_settings_frame(&mut self.tx_buf, &[], true);
                }
            }
            Frame::Ping { ack, opaque_data } => {
                if !ack {
                    write_ping_frame(&mut self.tx_buf, opaque_data, true);
                }
            }
            Frame::WindowUpdate {
                stream_id,
                increment,
            } => {
                if stream_id == 0 {
                    // 客户端 GET 不发送请求体，仍校验增量溢出
                    if increment > MAX_FLOW_CONTROL_WINDOW {
                        return Err(H2Error::Protocol(
                            ErrorCode::FlowControlError,
                            "连接级 WINDOW_UPDATE 溢出",
                        ));
                    }
                } else if let Some(st) = self.streams.get_mut(&stream_id) {
                    st.peer_send_window += increment as i64;
                    if st.peer_send_window > MAX_FLOW_CONTROL_WINDOW as i64 {
                        write_rst_stream_frame(
                            &mut self.tx_buf,
                            stream_id,
                            ErrorCode::FlowControlError,
                        );
                        st.phase = StreamPhase::Failed(H2Error::Protocol(
                            ErrorCode::FlowControlError,
                            "流级 WINDOW_UPDATE 溢出",
                        ));
                        Self::push_wake(wakes, ProtoWake::Stream(stream_id));
                    }
                }
            }
            Frame::GoAway {
                last_stream_id,
                error_code,
                ..
            } => {
                self.goaway_received = Some((last_stream_id, error_code));
                let err = H2Error::GoAway {
                    last_stream_id,
                    error_code,
                };
                for (&sid, st) in self.streams.iter_mut() {
                    if sid > last_stream_id
                        && !matches!(st.phase, StreamPhase::RemoteClosed | StreamPhase::Failed(_))
                    {
                        st.phase = StreamPhase::Failed(err.clone());
                    }
                }
                Self::push_wake(wakes, ProtoWake::AllStreams);
            }
            Frame::RstStream {
                stream_id,
                error_code,
            } => {
                if let Some(st) = self.streams.get_mut(&stream_id) {
                    st.phase = StreamPhase::Failed(H2Error::StreamReset {
                        stream_id,
                        error_code,
                    });
                    Self::push_wake(wakes, ProtoWake::Stream(stream_id));
                }
            }
            Frame::Headers {
                stream_id,
                header_block_fragment,
                end_stream,
                end_headers,
            } => {
                // `parse_frame` 已校验 PADDED 与 PRIORITY 边界，直接计算其在 `ctrl_buf` 中的零拷贝切片区间
                let mut frag_start = 0usize;
                let mut frag_end = payload_len;
                if (header.flags & FLAG_PADDED) != 0 {
                    let pad_len = self.ctrl_buf[0] as usize;
                    frag_start += 1;
                    frag_end -= pad_len;
                }
                if (header.flags & FLAG_PRIORITY) != 0 {
                    frag_start += 5;
                }
                debug_assert_eq!(&self.ctrl_buf[frag_start..frag_end], header_block_fragment);

                if end_headers {
                    self.finish_header_block(
                        stream_id,
                        HeaderBlockSource::CtrlSlice(frag_start, frag_end),
                        end_stream,
                        wakes,
                    )?;
                } else {
                    self.continuation = ContinuationState::Collecting {
                        stream_id,
                        end_stream,
                        buf: self.ctrl_buf[frag_start..frag_end].to_vec(),
                    };
                }
            }
            Frame::Continuation {
                stream_id,
                header_block_fragment,
                end_headers,
            } => {
                debug_assert_eq!(&self.ctrl_buf[..payload_len], header_block_fragment);
                let finished = match &mut self.continuation {
                    ContinuationState::Collecting {
                        stream_id: expected_sid,
                        end_stream,
                        buf,
                    } if *expected_sid == stream_id => {
                        buf.extend_from_slice(&self.ctrl_buf[..payload_len]);
                        if end_headers {
                            let es = *end_stream;
                            let block = std::mem::take(buf);
                            Some((es, block))
                        } else {
                            None
                        }
                    }
                    _ => {
                        return Err(H2Error::Protocol(
                            ErrorCode::ProtocolError,
                            "收到非预期的孤立 CONTINUATION 帧",
                        ));
                    }
                };
                if let Some((end_stream, block)) = finished {
                    self.continuation = ContinuationState::Idle;
                    self.finish_header_block(
                        stream_id,
                        HeaderBlockSource::Owned(&block),
                        end_stream,
                        wakes,
                    )?;
                }
            }
            Frame::Data { .. } => {
                unreachable!("DATA 帧已由 on_frame_header 流式消费")
            }
            Frame::Priority { .. } | Frame::Unknown { .. } => {}
        }

        Ok(())
    }

    fn finish_header_block(
        &mut self,
        stream_id: u32,
        source: HeaderBlockSource<'_>,
        end_stream: bool,
        wakes: &mut Vec<ProtoWake>,
    ) -> Result<(), H2Error> {
        enum HeaderAction {
            MissingStream,
            ParseResponseHead,
            Trailers,
            RemoteClosed,
            Failed,
        }

        let action = match self.streams.get(&stream_id) {
            None => HeaderAction::MissingStream,
            Some(st) => match &st.phase {
                StreamPhase::AwaitingHeaders => HeaderAction::ParseResponseHead,
                StreamPhase::Streaming => HeaderAction::Trailers,
                StreamPhase::RemoteClosed => HeaderAction::RemoteClosed,
                StreamPhase::Failed(_) => HeaderAction::Failed,
            },
        };

        let block: &[u8] = match source {
            HeaderBlockSource::CtrlSlice(start, end) => &self.ctrl_buf[start..end],
            HeaderBlockSource::Owned(slice) => slice,
        };

        match action {
            HeaderAction::MissingStream => {
                // 即使流已本地重置，也必须执行 HPACK 解码以保持连接级动态表与对端严格同步（零额外输出分配）
                self.hpack_dec.decode_with(block, |_, _| Ok(()))?;
                // RFC 9113 §5.1.1：拒绝服务端主动开启的偶数流或客户端尚未开启的空闲流 HEADERS
                if stream_id == 0
                    || stream_id.is_multiple_of(2)
                    || stream_id >= self.next_stream_id
                {
                    return Err(H2Error::Protocol(
                        ErrorCode::ProtocolError,
                        "收到非法或未打开流的 HEADERS 帧",
                    ));
                }
                return Ok(());
            }
            HeaderAction::Trailers => {
                self.hpack_dec.decode_with(block, |_, _| Ok(()))?;
                // RFC 9113 §8.1：响应体之后的尾部 Trailers HEADERS 必须携带 END_STREAM
                if !end_stream {
                    return Err(H2Error::Protocol(
                        ErrorCode::ProtocolError,
                        "响应尾部 Trailers HEADERS 帧缺少 END_STREAM 标志",
                    ));
                }
                if let Some(st) = self.streams.get_mut(&stream_id) {
                    st.phase = StreamPhase::RemoteClosed;
                }
                Self::push_wake(wakes, ProtoWake::Stream(stream_id));
                return Ok(());
            }
            HeaderAction::RemoteClosed => {
                self.hpack_dec.decode_with(block, |_, _| Ok(()))?;
                return Err(H2Error::Protocol(
                    ErrorCode::StreamClosed,
                    "流已收到 END_STREAM 后再次收到 HEADERS 帧",
                ));
            }
            HeaderAction::Failed => {
                self.hpack_dec.decode_with(block, |_, _| Ok(()))?;
                return Ok(());
            }
            HeaderAction::ParseResponseHead => {}
        }

        let mut status: Option<u16> = None;
        let mut parsed_headers: Vec<(String, Vec<u8>)> = Vec::new();
        let mut seen_regular = false;

        self.hpack_dec.decode_with(block, |name_bytes, value_bytes| {
            if name_bytes.is_empty() {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "响应头名称为空",
                ));
            }
            // RFC 9113 §8.2.1：HTTP/2 头名不得包含大写 ASCII 字母
            if name_bytes.iter().any(|b| b.is_ascii_uppercase()) {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "HTTP/2 响应头名称包含非法大写字符",
                ));
            }
            if name_bytes[0] == b':' {
                if seen_regular {
                    return Err(H2Error::Protocol(
                        ErrorCode::ProtocolError,
                        "伪头出现在常规响应头之后",
                    ));
                }
                if name_bytes == b":status" {
                    if status.is_some() {
                        return Err(H2Error::Protocol(
                            ErrorCode::ProtocolError,
                            "响应包含重复的 :status 伪头",
                        ));
                    }
                    let s = std::str::from_utf8(value_bytes).map_err(|_| {
                        H2Error::Protocol(ErrorCode::ProtocolError, ":status 不是合法 UTF-8")
                    })?;
                    let code: u16 = s.parse().map_err(|_| {
                        H2Error::Protocol(ErrorCode::ProtocolError, ":status 不是合法状态码")
                    })?;
                    status = Some(code);
                } else {
                    return Err(H2Error::Protocol(
                        ErrorCode::ProtocolError,
                        "响应包含非法伪头字段",
                    ));
                }
            } else {
                seen_regular = true;
                let name = std::str::from_utf8(name_bytes).map_err(|_| {
                    H2Error::Protocol(ErrorCode::ProtocolError, "响应头名不是合法 UTF-8")
                })?;
                // 伪头必定位于常规头之前；若已识别为 1xx 临时响应头则跳过常规头收集，零额外分配
                let is_informational =
                    status.is_some_and(|code| (100..200).contains(&code) && code != 101);
                if !is_informational {
                    if parsed_headers.is_empty() {
                        parsed_headers.reserve(16);
                    }
                    parsed_headers.push((name.to_owned(), value_bytes.to_vec()));
                }
            }
            Ok(())
        })?;

        let code = status.ok_or(H2Error::Protocol(
            ErrorCode::ProtocolError,
            "HTTP/2 响应缺少必需的 :status 伪头",
        ))?;

        // RFC 9113 §8.1：跳过 1xx（100 Continue / 103 Early Hints）临时响应头，继续等待最终响应头
        if (100..200).contains(&code) && code != 101 {
            if end_stream {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "1xx 临时响应头不能携带 END_STREAM",
                ));
            }
            return Ok(());
        }

        if let Some(st) = self.streams.get_mut(&stream_id) {
            st.response_head = Some(H2ResponseHead {
                status: code,
                headers: parsed_headers,
            });
            st.phase = if end_stream {
                StreamPhase::RemoteClosed
            } else {
                StreamPhase::Streaming
            };
        }
        Self::push_wake(wakes, ProtoWake::Stream(stream_id));
        Ok(())
    }

    /// 尝试取出指定流已就绪的最终响应头。
    pub fn take_response_head(&mut self, stream_id: u32) -> Result<Option<H2ResponseHead>, H2Error> {
        if let Some(st) = self.streams.get_mut(&stream_id) {
            if let Some(head) = st.response_head.take() {
                return Ok(Some(head));
            }
            if let StreamPhase::Failed(err) = &st.phase {
                return Err(err.clone());
            }
            Ok(None)
        } else if let Some(err) = &self.fatal_error {
            Err(err.clone())
        } else {
            Err(H2Error::ConnectionClosed)
        }
    }

    /// 从指定流的接收队列中读取最多 `max_bytes` 字节追加到 `dst`，并自动触发流控窗口补充。
    ///
    /// 返回：
    /// - `Ok(Some(n))`：`n > 0` 表示读出 `n` 字节，`n == 0` 表示已到达干净的 `END_STREAM`；
    /// - `Ok(None)`：当前暂无数据且流尚未结束，需挂起等待唤醒；
    /// - `Err(e)`：流被 Reset 或连接发生错误。
    pub fn read_stream_into(
        &mut self,
        stream_id: u32,
        dst: &mut Vec<u8>,
        max_bytes: usize,
    ) -> Result<Option<usize>, H2Error> {
        let Some(st) = self.streams.get_mut(&stream_id) else {
            return match &self.fatal_error {
                Some(e) => Err(e.clone()),
                None => Err(H2Error::ConnectionClosed),
            };
        };

        let mut copied = 0usize;
        let mut consumed_pages: SmallVec<[PinData; 4]> = SmallVec::new();
        while copied < max_bytes {
            let Some(front) = st.data_queue.front() else {
                break;
            };
            let avail = front.len() - st.front_offset;
            let need = max_bytes - copied;
            if avail <= need {
                dst.extend_from_slice(&front.as_ref()[st.front_offset..]);
                copied += avail;
                st.front_offset = 0;
                consumed_pages.push(st.data_queue.pop_front().unwrap());
            } else {
                dst.extend_from_slice(&front.as_ref()[st.front_offset..st.front_offset + need]);
                st.front_offset += need;
                copied += need;
            }
        }

        if copied > 0 {
            st.buffered_bytes = st.buffered_bytes.saturating_sub(copied);
            st.consumed_unacked = st.consumed_unacked.saturating_add(copied as u32);
            let skip_stream_wu =
                matches!(st.phase, StreamPhase::RemoteClosed | StreamPhase::Failed(_));
            for page in consumed_pages {
                self.recycle_free_page(page);
            }
            self.account_conn_consumed(copied as u32);
            if !skip_stream_wu {
                self.maybe_emit_stream_window_update(stream_id);
            }
            return Ok(Some(copied));
        }

        match &st.phase {
            StreamPhase::RemoteClosed => Ok(Some(0)),
            StreamPhase::Failed(err) => Err(err.clone()),
            StreamPhase::AwaitingHeaders | StreamPhase::Streaming => {
                if let Some(err) = &self.fatal_error {
                    Err(err.clone())
                } else {
                    st.wait_min_bytes = 1;
                    Ok(None)
                }
            }
        }
    }

    /// 零拷贝尝试获取一块 4KB 地址对齐 [`PinData`] 响应体页，并自动触发流控窗口补充。
    ///
    /// - 常规 4KB 对齐分段与 EOF 流（`front_offset == 0`）直接移交由流式解析器写满的 [`MemPool`] 对齐页所有权；
    /// - `is_exact_tail == true` 表示 `max_bytes` 即为该流剩余全部需求，队首页略大时也可整页移交并就地 `truncate`；
    /// - 仅在非 4KB 对齐续传首块导致 `front_offset > 0` 或需保留队首后半段时拷贝至新 `MemPool` 4KB 对齐页（零 `copy_within`）。
    pub(crate) fn read_stream_aligned_page(
        &mut self,
        stream_id: u32,
        mem_pool: &UnsafeCell<MemPool>,
        max_bytes: usize,
        is_exact_tail: bool,
        driver_exited: bool,
    ) -> Result<AlignedPagePoll, H2Error> {
        let soft = self.recommended_soft_free_pages();
        self.replenish_from_mem_pool_tiered(mem_pool, 4, soft);

        let page_size = self.page_size;
        let conn_window_tight = self.local_conn_window < page_size as i64;

        let Some(st) = self.streams.get_mut(&stream_id) else {
            return match &self.fatal_error {
                Some(e) => Err(e.clone()),
                None => Err(H2Error::ConnectionClosed),
            };
        };

        let stream_ended = matches!(st.phase, StreamPhase::RemoteClosed | StreamPhase::Failed(_))
            || driver_exited
            || self.fatal_error.is_some();

        let Some(front) = st.data_queue.front() else {
            return match &st.phase {
                StreamPhase::RemoteClosed => Ok(AlignedPagePoll::Eof),
                StreamPhase::Failed(err) => Err(err.clone()),
                StreamPhase::AwaitingHeaders | StreamPhase::Streaming => {
                    if let Some(err) = &self.fatal_error {
                        Err(err.clone())
                    } else if driver_exited {
                        Err(H2Error::ConnectionClosed)
                    } else {
                        st.wait_min_bytes = max_bytes.min(page_size).max(1);
                        Ok(AlignedPagePoll::Pending)
                    }
                }
            };
        };

        let front_avail = front.len() - st.front_offset;
        let target = max_bytes.min(page_size);
        let window_tight = conn_window_tight || st.local_recv_window < page_size as i64;

        let ready = if st.front_offset == 0 {
            front.is_full()
                || st.data_queue.len() > 1
                || front_avail >= max_bytes
                || stream_ended
                || window_tight
        } else {
            st.buffered_bytes >= target || stream_ended || window_tight
        };

        if !ready {
            st.wait_min_bytes = target.max(1);
            return Ok(AlignedPagePoll::Pending);
        }

        let skip_stream_wu =
            matches!(st.phase, StreamPhase::RemoteClosed | StreamPhase::Failed(_));

        // 热路径：队首页从偏移 0 起完整可读，直接零拷贝移交 `PinData` 所有权！
        if st.front_offset == 0 && (front_avail <= max_bytes || is_exact_tail) {
            let mut page = st.data_queue.pop_front().unwrap();
            let raw_len = page.len();
            st.buffered_bytes = st.buffered_bytes.saturating_sub(raw_len);
            st.consumed_unacked = st.consumed_unacked.saturating_add(raw_len as u32);
            if raw_len > max_bytes {
                page.truncate(max_bytes);
            }
            self.account_conn_consumed(raw_len as u32);
            if !skip_stream_wu {
                self.maybe_emit_stream_window_update(stream_id);
            }
            return Ok(AlignedPagePoll::Page(page));
        }

        // 兜底路径（仅在非 4KB 对齐续传首块导致 `front_offset > 0` 或需保留队首后半段时触发）：
        // 按游标拷贝至一块新 `MemPool` 4KB 对齐页，绝不执行 `copy_within`
        let mut out = {
            // SAFETY: `mem_pool` 与 `H2Proto` 指向不同对象，单线程同步申请 4KB 对齐页。
            unsafe { (&mut *mem_pool.get()).aligned_page_with_capacity(page_size) }
        };
        let copy_target = max_bytes.min(out.capacity());
        let mut copied = 0usize;
        let mut consumed_pages: SmallVec<[PinData; 4]> = SmallVec::new();

        while copied < copy_target {
            let Some(front) = st.data_queue.front() else {
                break;
            };
            let avail = front.len() - st.front_offset;
            let need = copy_target - copied;
            if avail <= need {
                let ok = out.try_extend_from_slice(&front.as_ref()[st.front_offset..]);
                debug_assert!(ok);
                copied += avail;
                st.front_offset = 0;
                consumed_pages.push(st.data_queue.pop_front().unwrap());
            } else {
                let ok = out.try_extend_from_slice(
                    &front.as_ref()[st.front_offset..st.front_offset + need],
                );
                debug_assert!(ok);
                st.front_offset += need;
                copied += need;
            }
        }

        st.buffered_bytes = st.buffered_bytes.saturating_sub(copied);
        st.consumed_unacked = st.consumed_unacked.saturating_add(copied as u32);
        for page in consumed_pages {
            self.recycle_free_page(page);
        }
        self.account_conn_consumed(copied as u32);
        if !skip_stream_wu {
            self.maybe_emit_stream_window_update(stream_id);
        }
        Ok(AlignedPagePoll::Page(out))
    }

    /// 释放已结束或被提前取消的流：若远端尚未 `END_STREAM`，自动发送 `RST_STREAM(CANCEL)` 并
    /// 将该流未消费缓冲字节全部归还连接级流控窗口，杜绝连接窗口泄漏。
    pub fn close_or_cancel_stream(&mut self, stream_id: u32) {
        let Some(st) = self.streams.remove(&stream_id) else {
            return;
        };

        for page in st.data_queue {
            self.recycle_free_page(page);
        }

        if st.buffered_bytes > 0 {
            self.account_conn_consumed(st.buffered_bytes as u32);
        }

        let need_rst = matches!(
            st.phase,
            StreamPhase::AwaitingHeaders | StreamPhase::Streaming
        ) && self.fatal_error.is_none();

        if need_rst {
            write_rst_stream_frame(&mut self.tx_buf, stream_id, ErrorCode::Cancel);
            self.recently_reset.push_back(stream_id);
            while self.recently_reset.len() > 128 {
                self.recently_reset.pop_front();
            }
        }
    }

    /// 通知状态机底层网络已断开（EOF 或 I/O 错误），唤醒并报错所有尚未结束的活跃流。
    pub fn on_transport_closed(&mut self, err: H2Error) {
        if self.fatal_error.is_none() {
            self.fatal_error = Some(err.clone());
        }
        for st in self.streams.values_mut() {
            if !matches!(st.phase, StreamPhase::RemoteClosed | StreamPhase::Failed(_)) {
                st.phase = StreamPhase::Failed(err.clone());
            }
        }
    }

    /// 优雅关闭连接（若尚未报错则发出 `GOAWAY(NO_ERROR)`）。
    pub fn send_graceful_goaway(&mut self) {
        if self.fatal_error.is_none() {
            write_goaway_frame(&mut self.tx_buf, 0, ErrorCode::NoError, b"");
        }
    }

    fn enter_fatal(&mut self, code: ErrorCode, err: H2Error) {
        if self.fatal_error.is_none() {
            write_goaway_frame(&mut self.tx_buf, 0, code, b"");
            self.on_transport_closed(err);
        }
    }

    fn account_conn_consumed(&mut self, bytes: u32) {
        if bytes == 0 || self.fatal_error.is_some() {
            return;
        }
        self.conn_consumed_unacked = self.conn_consumed_unacked.saturating_add(bytes);
        let threshold = (self.config.initial_connection_window_size / 2).max(RFC_DEFAULT_WINDOW);
        if self.conn_consumed_unacked >= threshold {
            let inc = self.conn_consumed_unacked.min(MAX_FLOW_CONTROL_WINDOW);
            self.conn_consumed_unacked -= inc;
            self.local_conn_window += inc as i64;
            write_window_update_frame(&mut self.tx_buf, 0, inc);
        }
    }

    fn maybe_emit_stream_window_update(&mut self, stream_id: u32) {
        if self.fatal_error.is_some() {
            return;
        }
        let threshold = (self.config.initial_stream_window_size / 2).max(RFC_DEFAULT_WINDOW);
        let inc = if let Some(st) = self.streams.get_mut(&stream_id) {
            if st.consumed_unacked >= threshold {
                let inc = st.consumed_unacked.min(MAX_FLOW_CONTROL_WINDOW);
                st.consumed_unacked -= inc;
                st.local_recv_window += inc as i64;
                inc
            } else {
                0
            }
        } else {
            0
        };
        if inc > 0 {
            write_window_update_frame(&mut self.tx_buf, stream_id, inc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::h2::frame::{
        FLAG_END_HEADERS, FRAME_CONTINUATION, FRAME_HEADERS, FRAME_PING,
        FRAME_RST_STREAM, FRAME_SETTINGS, FRAME_WINDOW_UPDATE, write_data_frame,
    };

    fn encode_server_headers(headers: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut enc = HpackEncoder::default();
        let mut out = Vec::new();
        enc.encode(headers.iter().copied(), &mut out);
        out
    }

    #[test]
    fn proto_preface_settings_ping_1xx_continuation_and_window_recovery() {
        let cfg = H2Config {
            initial_connection_window_size: 128 * 1024,
            initial_stream_window_size: 64 * 1024,
            max_frame_size: 16 * 1024,
        };
        let mut proto = H2Proto::new(cfg);

        // 1. 初始出站必须包含 24 字节前言 + SETTINGS + 连接级 WINDOW_UPDATE
        let init_tx = proto.take_tx();
        assert!(init_tx.starts_with(CLIENT_PREFACE));

        // 2. 服务端发送 SETTINGS + PING
        let mut srv_wire = Vec::new();
        write_settings_frame(
            &mut srv_wire,
            &[SettingParam {
                id: SETTINGS_MAX_CONCURRENT_STREAMS,
                value: 32,
            }],
            false,
        );
        write_ping_frame(&mut srv_wire, *b"12345678", false);
        proto.receive_bytes(&srv_wire).unwrap();
        assert_eq!(proto.peer_max_concurrent_streams(), 32);

        let ack_tx = proto.take_tx();
        // 第一帧必须是 SETTINGS ACK，第二帧必须是 PING ACK
        let h1 = FrameHeader::parse(ack_tx[..9].try_into().unwrap());
        assert_eq!(h1.frame_type, FRAME_SETTINGS);
        assert_eq!(h1.flags, 0x01);
        let h2 = FrameHeader::parse(ack_tx[9..18].try_into().unwrap());
        assert_eq!(h2.frame_type, FRAME_PING);
        assert_eq!(h2.flags, 0x01);
        assert_eq!(&ack_tx[18..26], b"12345678");

        // 3. 打开流 1，服务端发 103 Early Hints -> 200 OK (HEADERS + CONTINUATION) -> DATA
        let sid = proto
            .open_request_stream([
                (b":method".as_slice(), b"GET".as_slice()),
                (b":scheme".as_slice(), b"https".as_slice()),
                (b":authority".as_slice(), b"example.com".as_slice()),
                (b":path".as_slice(), b"/a.bin".as_slice()),
            ])
            .unwrap();
        assert_eq!(sid, 1);
        let _ = proto.take_tx();

        let h103 = encode_server_headers(&[(b":status", b"103"), (b"link", b"</x>; rel=preload")]);
        let h200 = encode_server_headers(&[(b":status", b"200"), (b"content-length", b"80000")]);
        let split = h200.len() / 2;

        let mut resp_wire = Vec::new();
        FrameHeader {
            length: h103.len() as u32,
            frame_type: FRAME_HEADERS,
            flags: FLAG_END_HEADERS,
            stream_id: sid,
        }
        .encode(&mut resp_wire);
        resp_wire.extend_from_slice(&h103);

        // 拆为 HEADERS + CONTINUATION
        FrameHeader {
            length: split as u32,
            frame_type: FRAME_HEADERS,
            flags: 0,
            stream_id: sid,
        }
        .encode(&mut resp_wire);
        resp_wire.extend_from_slice(&h200[..split]);
        FrameHeader {
            length: (h200.len() - split) as u32,
            frame_type: FRAME_CONTINUATION,
            flags: FLAG_END_HEADERS,
            stream_id: sid,
        }
        .encode(&mut resp_wire);
        resp_wire.extend_from_slice(&h200[split..]);

        // 发送 50KB + 20KB 数据但暂不结束（测试取消流时连接窗口回收）
        let chunk50 = vec![0xAAu8; 16 * 1024];
        for _ in 0..4 {
            write_data_frame(&mut resp_wire, sid, &chunk50, false);
        }

        proto.receive_bytes(&resp_wire).unwrap();
        let head = proto.take_response_head(sid).unwrap().unwrap();
        assert_eq!(head.status, 200);

        // 只读取 1KB 后直接取消该流（模拟两阶段嗅探收缩流 1）
        let mut out = Vec::new();
        assert_eq!(proto.read_stream_into(sid, &mut out, 1024).unwrap(), Some(1024));
        proto.close_or_cancel_stream(sid);

        // 取消流时必须发出连接级 WINDOW_UPDATE（回收未消费的 63KB + 已读 1KB = 64KB 达到阈值）以及 RST_STREAM
        let cancel_tx = proto.take_tx();
        let mut saw_wu0 = false;
        let mut saw_rst = false;
        let mut pos = 0;
        while pos + 9 <= cancel_tx.len() {
            let fh = FrameHeader::parse(cancel_tx[pos..pos + 9].try_into().unwrap());
            if fh.frame_type == FRAME_WINDOW_UPDATE && fh.stream_id == 0 {
                saw_wu0 = true;
            }
            if fh.frame_type == FRAME_RST_STREAM && fh.stream_id == sid {
                saw_rst = true;
            }
            pos += 9 + fh.length as usize;
        }
        assert!(saw_wu0, "取消流时必须回收未读缓冲的连接级流控窗口");
        assert!(saw_rst, "提前取消未完成流必须发送 RST_STREAM(CANCEL)");
    }

    #[test]
    fn proto_rejects_interleaved_frame_during_continuation() {
        let mut proto = H2Proto::new(H2Config::default());
        let sid = proto
            .open_request_stream([(b":method".as_slice(), b"GET".as_slice())])
            .unwrap();
        let _ = proto.take_tx();

        let mut bad_wire = Vec::new();
        // HEADERS 没有 END_HEADERS
        FrameHeader {
            length: 1,
            frame_type: FRAME_HEADERS,
            flags: 0,
            stream_id: sid,
        }
        .encode(&mut bad_wire);
        bad_wire.push(0x88);
        // 插队 PING 帧违反 RFC 9113 §6.10
        write_ping_frame(&mut bad_wire, [0u8; 8], false);

        let err = proto.receive_bytes(&bad_wire).unwrap_err();
        assert!(matches!(err, H2Error::Protocol(ErrorCode::ProtocolError, _)));
    }

    #[test]
    fn proto_preserves_failed_state_and_rejects_invalid_stream_transitions() {
        use crate::transport::h2::frame::write_rst_stream_frame;

        let mut proto = H2Proto::new(H2Config::default());
        let sid = proto
            .open_request_stream([(b":method".as_slice(), b"GET".as_slice())])
            .unwrap();
        let _ = proto.take_tx();

        // 服务端先下发 200 响应头，随后 RST_STREAM(CANCEL)
        let h200 = encode_server_headers(&[(b":status", b"200")]);
        let mut wire = Vec::new();
        FrameHeader {
            length: h200.len() as u32,
            frame_type: FRAME_HEADERS,
            flags: FLAG_END_HEADERS,
            stream_id: sid,
        }
        .encode(&mut wire);
        wire.extend_from_slice(&h200);
        write_rst_stream_frame(&mut wire, sid, ErrorCode::Cancel);
        // 紧随其后异常发送带 END_STREAM 的 DATA 与重复 HEADERS：绝不能覆盖 Failed 状态
        write_data_frame(&mut wire, sid, b"garbage", true);
        FrameHeader {
            length: h200.len() as u32,
            frame_type: FRAME_HEADERS,
            flags: FLAG_END_HEADERS,
            stream_id: sid,
        }
        .encode(&mut wire);
        wire.extend_from_slice(&h200);

        proto.receive_bytes(&wire).unwrap();
        let _ = proto.take_response_head(sid).unwrap();
        let mut out = Vec::new();
        let err = proto.read_stream_into(sid, &mut out, 64).unwrap_err();
        assert!(matches!(err, H2Error::StreamReset { stream_id, .. } if stream_id == sid));
        assert!(out.is_empty(), "Failed 流不得追加迟到 DATA 数据");

        // 服务端主动开启的偶数流 HEADERS 必须报 PROTOCOL_ERROR
        let mut even_wire = Vec::new();
        FrameHeader {
            length: h200.len() as u32,
            frame_type: FRAME_HEADERS,
            flags: FLAG_END_HEADERS,
            stream_id: 2,
        }
        .encode(&mut even_wire);
        even_wire.extend_from_slice(&h200);
        assert!(matches!(
            proto.receive_bytes(&even_wire),
            Err(H2Error::Protocol(ErrorCode::ProtocolError, _))
        ));
    }

    #[test]
    fn proto_reuses_data_chunks_tx_buf_wakes_and_handles_padded_priority_frames() {
        let mut proto = H2Proto::new(H2Config::default());

        // 1. 验证 tx_buf 回收复用与 clear_tx 保留容量
        let init_tx = proto.take_tx();
        let cap_before = init_tx.capacity();
        proto.recycle_tx(init_tx);
        assert!(proto.tx_buf.capacity() >= cap_before);

        let sid = proto
            .open_request_stream([(b":method".as_slice(), b"GET".as_slice())])
            .unwrap();
        assert!(!proto.tx_slice().is_empty());
        proto.clear_tx();
        assert!(proto.tx_slice().is_empty());
        assert!(proto.tx_buf.capacity() >= cap_before);

        // 2. 构造同时带 PADDED + PRIORITY 的响应 HEADERS 与多个 DATA 帧（含 PADDED DATA）
        let h200 = encode_server_headers(&[(b":status", b"200"), (b"x-test", b"ok")]);
        let mut wire = Vec::new();
        let pad = [0u8; 4];
        let mut hdr_payload = Vec::new();
        hdr_payload.push(pad.len() as u8);
        hdr_payload.extend_from_slice(&0u32.to_be_bytes()); // stream dependency = 0
        hdr_payload.push(15); // weight
        hdr_payload.extend_from_slice(&h200);
        hdr_payload.extend_from_slice(&pad);
        FrameHeader {
            length: hdr_payload.len() as u32,
            frame_type: FRAME_HEADERS,
            flags: FLAG_END_HEADERS | FLAG_PADDED | FLAG_PRIORITY,
            stream_id: sid,
        }
        .encode(&mut wire);
        wire.extend_from_slice(&hdr_payload);

        // 两帧 DATA（第二帧带 Padding）合包送入，验证 wakes 去重且仅 1 项
        let part1: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let part2: Vec<u8> = (0..600u32).map(|i| ((i + 7) % 251) as u8).collect();
        write_data_frame(&mut wire, sid, &part1, false);
        let mut padded_data = Vec::new();
        padded_data.push(3u8);
        padded_data.extend_from_slice(&part2);
        padded_data.extend_from_slice(&[0u8; 3]);
        FrameHeader {
            length: padded_data.len() as u32,
            frame_type: super::super::frame::FRAME_DATA,
            flags: FLAG_PADDED,
            stream_id: sid,
        }
        .encode(&mut wire);
        wire.extend_from_slice(&padded_data);

        let mut wakes = Vec::with_capacity(8);
        proto.receive_bytes_into(&wire, &mut wakes).unwrap();
        assert_eq!(wakes, vec![ProtoWake::Stream(sid)]);

        let head = proto.take_response_head(sid).unwrap().unwrap();
        assert_eq!(head.status, 200);
        assert_eq!(head.headers, vec![("x-test".to_string(), b"ok".to_vec())]);

        // 3. 验证多帧 DATA 自动聚合写入同一块 4KB 对齐页，且 `front_offset` 分段消费后回收至 `free_pages`
        let mut got = Vec::new();
        assert_eq!(proto.read_stream_into(sid, &mut got, 300).unwrap(), Some(300));
        assert_eq!(proto.free_pages.len(), 0);
        assert_eq!(proto.read_stream_into(sid, &mut got, 800).unwrap(), Some(800));
        assert_eq!(proto.free_pages.len(), 0);
        assert_eq!(proto.read_stream_into(sid, &mut got, 1000).unwrap(), Some(500));
        // 两帧 DATA（1000 + 600 = 1600B）共享同一块 4KB 对齐页，全部读完后归还 1 块对齐页
        assert_eq!(proto.free_pages.len(), 1);
        assert_eq!(proto.free_pages[0].as_ptr() as usize % PAGE_SIZE, 0);

        let mut expected = Vec::new();
        expected.extend_from_slice(&part1);
        expected.extend_from_slice(&part2);
        assert_eq!(got, expected);

        // 4. 新 DATA 帧应零重分配复用同一块 4KB 地址对齐页
        let ptr_before = proto.free_pages[0].as_ptr();
        let mut wire2 = Vec::new();
        write_data_frame(&mut wire2, sid, b"reused-chunk", true);
        proto.receive_bytes_into(&wire2, &mut wakes).unwrap();
        assert_eq!(proto.free_pages.len(), 0);
        assert_eq!(
            proto.streams.get(&sid).unwrap().data_queue[0].as_ptr(),
            ptr_before
        );
        let mut tail = Vec::new();
        assert_eq!(proto.read_stream_into(sid, &mut tail, 64).unwrap(), Some(12));
        assert_eq!(tail, b"reused-chunk");
        assert_eq!(proto.free_pages.len(), 1);
        assert_eq!(proto.free_pages[0].as_ptr(), ptr_before);
        assert_eq!(proto.read_stream_into(sid, &mut tail, 64).unwrap(), Some(0));
    }

    #[test]
    fn proto_streams_data_into_mem_pool_aligned_pages_zero_copy_and_handles_fragmentation() {
        let mem_pool = UnsafeCell::new(MemPool::new_with_capacity(2, 8192));
        // 预先在 MemPool 中放入两块 8KB 的 4KB 地址对齐页，记录其原始堆地址验证零拷贝所有权直传
        let expected_ptrs: Vec<*const u8> = unsafe {
            let pool = &mut *mem_pool.get();
            let p1 = pool.aligned_page_with_capacity(8192);
            let p2 = pool.aligned_page_with_capacity(8192);
            let ptrs = vec![p1.as_ptr(), p2.as_ptr()];
            pool.recycle_aligned_page(p1);
            pool.recycle_aligned_page(p2);
            ptrs
        };

        let mut proto = H2Proto::new(H2Config::default());
        proto.configure_page_pool(8192, &mem_pool, 2);
        let _ = proto.take_tx();

        let sid = proto
            .open_request_stream([(b":method".as_slice(), b"GET".as_slice())])
            .unwrap();
        let _ = proto.take_tx();

        let h200 = encode_server_headers(&[(b":status", b"200")]);
        let mut wire = Vec::new();
        FrameHeader {
            length: h200.len() as u32,
            frame_type: FRAME_HEADERS,
            flags: FLAG_END_HEADERS,
            stream_id: sid,
        }
        .encode(&mut wire);
        wire.extend_from_slice(&h200);

        // 连续发送 3000B + 5192B (带 Padding) + 1234B (END_STREAM) = 9426B
        // 前两帧恰好拼满 1 块 8192B 4KB 对齐页，第三帧作为尾页交付
        let seg1: Vec<u8> = (0..3000usize).map(|i| ((i * 3) & 0xFF) as u8).collect();
        let seg2: Vec<u8> = (0..5192usize).map(|i| ((i * 5 + 1) & 0xFF) as u8).collect();
        let seg3: Vec<u8> = (0..1234usize).map(|i| ((i * 7 + 2) & 0xFF) as u8).collect();

        write_data_frame(&mut wire, sid, &seg1, false);
        let mut padded_seg2 = Vec::with_capacity(1 + seg2.len() + 7);
        padded_seg2.push(7u8);
        padded_seg2.extend_from_slice(&seg2);
        padded_seg2.extend_from_slice(&[0u8; 7]);
        FrameHeader {
            length: padded_seg2.len() as u32,
            frame_type: FRAME_DATA,
            flags: FLAG_PADDED,
            stream_id: sid,
        }
        .encode(&mut wire);
        wire.extend_from_slice(&padded_seg2);
        write_data_frame(&mut wire, sid, &seg3, true);

        // 模拟极度碎片化网络/TLS 明文分片（步长 13 字节，打断帧头、pad_len、载荷与 padding 边界）
        let mut wakes = Vec::new();
        for piece in wire.chunks(13) {
            proto.receive_bytes_into(piece, &mut wakes).unwrap();
        }
        assert_eq!(proto.take_response_head(sid).unwrap().unwrap().status, 200);

        // 第 1 页：8192B 满页零拷贝直传，且指针必须精确来自 MemPool 预填充的 4KB 对齐页
        let AlignedPagePoll::Page(page1) = proto
            .read_stream_aligned_page(sid, &mem_pool, 8192, false, false)
            .unwrap()
        else {
            panic!("预期直接取出满 8192B 的 4KB 对齐页");
        };
        assert_eq!(page1.len(), 8192);
        assert!(page1.is_4k_aligned_len());
        assert!(
            expected_ptrs.contains(&page1.as_ptr()),
            "DATA 帧必须零拷贝直写并移交来自 MemPool 的 4KB 地址对齐页"
        );
        let mut expected_page1 = Vec::with_capacity(8192);
        expected_page1.extend_from_slice(&seg1);
        expected_page1.extend_from_slice(&seg2);
        assert_eq!(page1.as_ref(), expected_page1.as_slice());

        // 第 2 页：1234B 尾页零拷贝直传
        let AlignedPagePoll::Page(page2) = proto
            .read_stream_aligned_page(sid, &mem_pool, 8192, true, false)
            .unwrap()
        else {
            panic!("预期取出 1234B 尾页");
        };
        assert_eq!(page2.as_ref(), seg3.as_slice());
        assert!(expected_ptrs.contains(&page2.as_ptr()));

        // 随后到达干净 EOF
        assert!(matches!(
            proto
                .read_stream_aligned_page(sid, &mem_pool, 8192, false, false)
                .unwrap(),
            AlignedPagePoll::Eof
        ));

        // 归还使用完的对齐页与连接空闲页池，确认 MemPool 无泄漏
        unsafe {
            let pool = &mut *mem_pool.get();
            pool.recycle_aligned_page(page1);
            pool.recycle_aligned_page(page2);
        }
        proto.drain_free_pages_into(&mem_pool);
        assert!(unsafe { (&*mem_pool.get()).aligned_idle_count() } >= 2);
    }

    #[test]
    fn proto_mid_data_frame_cancel_and_small_window_never_leak_or_deadlock() {
        let mem_pool = UnsafeCell::new(MemPool::new_with_capacity(2, 16 * 1024));
        // 故意配置极小连接/流窗口（65535B）与 64KB 页大小，验证不会死锁且半帧取消精准回收连接窗口
        let cfg = H2Config {
            initial_connection_window_size: RFC_DEFAULT_WINDOW,
            initial_stream_window_size: RFC_DEFAULT_WINDOW,
            max_frame_size: 16 * 1024,
        };
        let mut proto = H2Proto::new(cfg);
        proto.configure_page_pool(64 * 1024, &mem_pool, 2);
        let _ = proto.take_tx();

        let sid = proto
            .open_request_stream([(b":method".as_slice(), b"GET".as_slice())])
            .unwrap();
        let _ = proto.take_tx();

        let h200 = encode_server_headers(&[(b":status", b"200")]);
        let mut hdr_wire = Vec::new();
        FrameHeader {
            length: h200.len() as u32,
            frame_type: FRAME_HEADERS,
            flags: FLAG_END_HEADERS,
            stream_id: sid,
        }
        .encode(&mut hdr_wire);
        hdr_wire.extend_from_slice(&h200);
        proto.receive_bytes(&hdr_wire).unwrap();
        assert_eq!(proto.take_response_head(sid).unwrap().unwrap().status, 200);

        // 发送一帧 16KB DATA 的前半段（9B 帧头 + 8KB 载荷），立即使连接窗口跌破 page_size (64KB)
        let mut big_frame = Vec::new();
        let payload_16k = vec![0x5Au8; 16 * 1024];
        write_data_frame(&mut big_frame, sid, &payload_16k, false);

        let mut wakes = Vec::new();
        proto
            .receive_bytes_into(&big_frame[..FRAME_HEADER_LEN + 8192], &mut wakes)
            .unwrap();
        assert!(
            wakes.contains(&ProtoWake::AllStreams),
            "连接窗口低于单页尺寸时必须广播 AllStreams 唤醒避免小窗口死锁"
        );

        // 即使单页尚未满 64KB，小窗口保护也允许立即可读不死锁
        let AlignedPagePoll::Page(partial) = proto
            .read_stream_aligned_page(sid, &mem_pool, 64 * 1024, false, false)
            .unwrap()
        else {
            panic!("小窗口场景下不得挂起死锁");
        };
        assert_eq!(partial.len(), 8192);
        unsafe { (&mut *mem_pool.get()).recycle_aligned_page(partial) };

        // 在该 16KB DATA 帧的剩余 8KB 尚未到达前取消流，随后喂入后半段 8KB + 2 帧 16KB + 1 帧 16383B（总计恰好 65535B = RFC_DEFAULT_WINDOW）
        proto.close_or_cancel_stream(sid);
        proto
            .receive_bytes_into(&big_frame[FRAME_HEADER_LEN + 8192..], &mut wakes)
            .unwrap();
        for _ in 0..2 {
            proto.receive_bytes_into(&big_frame, &mut wakes).unwrap();
        }
        let mut last_win_frame = Vec::new();
        write_data_frame(&mut last_win_frame, sid, &vec![0u8; 16 * 1024 - 1], false);
        proto
            .receive_bytes_into(&last_win_frame, &mut wakes)
            .unwrap();

        // 此时 65535B 全部归还并触发连接级 WINDOW_UPDATE，后续再到达 4KB 帧仍能正常通过连接窗口校验
        let mut extra = Vec::new();
        write_data_frame(&mut extra, sid, &[0u8; 4096], true);
        proto.receive_bytes_into(&extra, &mut wakes).unwrap();

        let tx = proto.take_tx();
        let mut saw_conn_wu = false;
        let mut pos = 0;
        while pos + 9 <= tx.len() {
            let fh = FrameHeader::parse(tx[pos..pos + 9].try_into().unwrap());
            if fh.frame_type == FRAME_WINDOW_UPDATE && fh.stream_id == 0 {
                saw_conn_wu = true;
            }
            pos += 9 + fh.length as usize;
        }
        assert!(
            saw_conn_wu,
            "在 DATA 帧半途取消流后，后半段在途字节必须被精确丢弃并归还连接级流控窗口"
        );
        proto.drain_free_pages_into(&mem_pool);
    }
}
