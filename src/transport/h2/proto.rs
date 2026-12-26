//! 纯 Sans-I/O 自研 HTTP/2 客户端状态机（RFC 9113）。
//!
//! 职责单一：
//! - 管理 HTTP/2 连接前言、`SETTINGS` 协商、`PING` 自动应答、`GOAWAY` 优雅排空；
//! - 维护连接级（32 MiB）与流级（4 MiB）接收流量控制窗口与背压感知 `WINDOW_UPDATE`；
//! - 组装 `HEADERS` + `CONTINUATION` 头部块、过滤 `1xx` 临时响应、分发 `DATA` 块；
//! - 所有互斥生命周期状态均使用穷尽 `enum` 建模，零 `async`、零 I/O 耦合，可完全在内存中单元测试。

use std::collections::{HashMap, VecDeque};

use super::frame::{
    CLIENT_PREFACE, DEFAULT_MAX_FRAME_SIZE, ErrorCode, FLAG_PADDED, FLAG_PRIORITY,
    FRAME_HEADER_LEN, Frame, FrameHeader, MAX_FLOW_CONTROL_WINDOW, SETTINGS_ENABLE_PUSH,
    SETTINGS_HEADER_TABLE_SIZE, SETTINGS_INITIAL_WINDOW_SIZE, SETTINGS_MAX_CONCURRENT_STREAMS,
    SETTINGS_MAX_FRAME_SIZE, SettingParam, parse_frame, write_goaway_frame, write_headers_frames,
    write_ping_frame, write_rst_stream_frame, write_settings_frame, write_window_update_frame,
};
use super::hpack::{DEFAULT_HEADER_TABLE_SIZE, HpackDecoder, HpackEncoder};
use super::{H2Config, H2Error};

/// 默认 RFC 初始窗口大小（65,535 字节）
const RFC_DEFAULT_WINDOW: u32 = 65_535;
/// 客户端通告的本地单帧最大负载（64 KiB，契合 dtool 默认 64KB 页缓冲）
const LOCAL_MAX_FRAME_SIZE: u32 = 64 * 1024;
/// 连接级 DATA 块复用池最多缓存块数（上限 64 × 64 KiB = 4 MiB）
const MAX_POOLED_CHUNKS: usize = 64;
/// 允许进入连接级复用池的单块最大容量
const MAX_POOLED_CHUNK_CAP: usize = 64 * 1024;
/// 允许回收复用的出站帧缓冲最大容量
const MAX_POOLED_TX_CAP: usize = 64 * 1024;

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

#[derive(Debug)]
struct StreamEntry {
    phase: StreamPhase,
    /// 最终响应头（待消费方取出）
    response_head: Option<H2ResponseHead>,
    /// 待应用消费的 DATA 载荷块队列
    data_queue: VecDeque<Vec<u8>>,
    /// 队首 DATA 块的已读游标偏移（避免部分消费时执行 `copy_within`）
    front_offset: usize,
    /// 当前队列中未消费字节总数（用于流取消时向连接级窗口精确归还信用）
    buffered_bytes: usize,
    /// 本端剩余可接收流级流控窗口
    local_recv_window: i64,
    /// 本流已被应用消费但尚未发出 `WINDOW_UPDATE` 的字节数
    consumed_unacked: u32,
    /// 对端可接收的流发送窗口（GET 请求无请求体，但按规范随 SETTINGS 追踪）
    peer_send_window: i64,
}

/// 头部块字节来源：单帧 `HEADERS` 直接零拷贝借用 `rx_buf` 切片，`CONTINUATION` 拼装完毕走临时拥有缓冲。
enum HeaderBlockSource<'a> {
    RxSlice(usize, usize),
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
    /// 待解析的入站明文字节流
    rx_buf: Vec<u8>,
    /// 已经消费的前缀偏移（避免每帧 `drain` 频繁移动内存）
    rx_offset: usize,
    /// 待发送至底层传输层的出站明文帧队列
    tx_buf: Vec<u8>,
    /// 可复用的请求头 HPACK 编码临时缓冲，避免每次请求重复分配
    header_scratch: Vec<u8>,
    /// 连接级 DATA 块复用池，避免热路径每 DATA 帧向系统堆 `malloc`/`free`
    chunk_pool: Vec<Vec<u8>>,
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
            rx_buf: Vec::with_capacity(64 * 1024),
            rx_offset: 0,
            tx_buf,
            header_scratch: Vec::with_capacity(256),
            chunk_pool: Vec::new(),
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
    fn take_pooled_chunk(pool: &mut Vec<Vec<u8>>, data: &[u8]) -> Vec<u8> {
        let mut buf = pool.pop().unwrap_or_else(|| Vec::with_capacity(data.len()));
        buf.clear();
        buf.extend_from_slice(data);
        buf
    }

    #[inline]
    fn recycle_pooled_chunk(pool: &mut Vec<Vec<u8>>, mut buf: Vec<u8>) {
        if buf.capacity() > 0
            && buf.capacity() <= MAX_POOLED_CHUNK_CAP
            && pool.len() < MAX_POOLED_CHUNKS
        {
            buf.clear();
            pool.push(buf);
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

    /// 喂入来自底层网络的明文字节并将需要唤醒的流去重写回可复用的 `wakes` 缓冲区（零额外堆分配）。
    pub fn receive_bytes_into(
        &mut self,
        bytes: &[u8],
        wakes: &mut Vec<ProtoWake>,
    ) -> Result<(), H2Error> {
        wakes.clear();
        if let Some(err) = &self.fatal_error {
            return Err(err.clone());
        }
        if !bytes.is_empty() {
            self.rx_buf.extend_from_slice(bytes);
        }

        loop {
            let avail = self.rx_buf.len() - self.rx_offset;
            if avail < FRAME_HEADER_LEN {
                break;
            }
            let raw_hdr: [u8; FRAME_HEADER_LEN] = self.rx_buf
                [self.rx_offset..self.rx_offset + FRAME_HEADER_LEN]
                .try_into()
                .expect("已检查长度 >= 9");
            let header = FrameHeader::parse(&raw_hdr);

            if header.length > self.config.max_frame_size {
                let err = H2Error::Protocol(
                    ErrorCode::FrameSizeError,
                    "对端发送帧长度超出本端通告的 SETTINGS_MAX_FRAME_SIZE",
                );
                self.enter_fatal(ErrorCode::FrameSizeError, err.clone());
                return Err(err);
            }

            let frame_total = FRAME_HEADER_LEN + header.length as usize;
            if avail < frame_total {
                break;
            }

            let payload_start = self.rx_offset + FRAME_HEADER_LEN;
            let payload_end = self.rx_offset + frame_total;
            self.rx_offset = payload_end;

            let res = self.process_single_frame(header, payload_start, payload_end, wakes);
            if let Err(err) = res {
                let code = match &err {
                    H2Error::Protocol(c, _) => *c,
                    H2Error::Compression(_) => ErrorCode::CompressionError,
                    _ => ErrorCode::InternalError,
                };
                self.enter_fatal(code, err.clone());
                return Err(err);
            }
        }

        // 适时压缩 rx_buf 已消费前缀，避免内存线性增长
        if self.rx_offset == self.rx_buf.len() {
            self.rx_buf.clear();
            self.rx_offset = 0;
        } else if self.rx_offset >= 32 * 1024 {
            self.rx_buf.copy_within(self.rx_offset.., 0);
            let rem = self.rx_buf.len() - self.rx_offset;
            self.rx_buf.truncate(rem);
            self.rx_offset = 0;
        }

        Ok(())
    }

    fn process_single_frame(
        &mut self,
        header: FrameHeader,
        payload_start: usize,
        payload_end: usize,
        wakes: &mut Vec<ProtoWake>,
    ) -> Result<(), H2Error> {
        // RFC 9113 §6.10：处于 CONTINUATION 组装期时，禁止任何非本流 CONTINUATION 帧插队
        if let ContinuationState::Collecting { stream_id, .. } = &self.continuation
            && (header.frame_type != super::frame::FRAME_CONTINUATION
                || header.stream_id != *stream_id)
        {
            return Err(H2Error::Protocol(
                ErrorCode::ProtocolError,
                "HEADERS 未收到 END_HEADERS 前出现其他帧插队",
            ));
        }

        let payload = &self.rx_buf[payload_start..payload_end];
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
                // `parse_frame` 已校验 PADDED 与 PRIORITY 边界，直接计算其在 `rx_buf` 中的零拷贝切片区间
                let mut frag_start = payload_start;
                let mut frag_end = payload_end;
                if (header.flags & FLAG_PADDED) != 0 {
                    let pad_len = self.rx_buf[payload_start] as usize;
                    frag_start += 1;
                    frag_end -= pad_len;
                }
                if (header.flags & FLAG_PRIORITY) != 0 {
                    frag_start += 5;
                }
                debug_assert_eq!(&self.rx_buf[frag_start..frag_end], header_block_fragment);

                if end_headers {
                    self.finish_header_block(
                        stream_id,
                        HeaderBlockSource::RxSlice(frag_start, frag_end),
                        end_stream,
                        wakes,
                    )?;
                } else {
                    self.continuation = ContinuationState::Collecting {
                        stream_id,
                        end_stream,
                        buf: self.rx_buf[frag_start..frag_end].to_vec(),
                    };
                }
            }
            Frame::Continuation {
                stream_id,
                header_block_fragment,
                end_headers,
            } => {
                debug_assert_eq!(&self.rx_buf[payload_start..payload_end], header_block_fragment);
                let finished = match &mut self.continuation {
                    ContinuationState::Collecting {
                        stream_id: expected_sid,
                        end_stream,
                        buf,
                    } if *expected_sid == stream_id => {
                        buf.extend_from_slice(&self.rx_buf[payload_start..payload_end]);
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
            Frame::Data {
                stream_id,
                data,
                flow_len,
                end_stream,
            } => {
                // 先记录去 Padding 后数据在 `rx_buf` 中的区间，释放对 `rx_buf` 的临时切片借用；
                // 延迟到确认流处于活跃 `Streaming` 且窗口合法后再从 `chunk_pool` 取块拷贝，
                // 杜绝已取消/已失败/空帧触发任何堆分配或内存拷贝。
                let (data_start, data_end) = if (header.flags & FLAG_PADDED) != 0 {
                    let pad_len = self.rx_buf[payload_start] as usize;
                    (payload_start + 1, payload_end - pad_len)
                } else {
                    (payload_start, payload_end)
                };
                debug_assert_eq!(&self.rx_buf[data_start..data_end], data);

                // 无论该流是否已本地重置，连接级流控窗口必须始终按整帧长（含 Padding）扣减
                self.local_conn_window -= flow_len as i64;
                if self.local_conn_window < 0 {
                    return Err(H2Error::Protocol(
                        ErrorCode::FlowControlError,
                        "对端发送 DATA 超出连接级接收窗口",
                    ));
                }

                let data_len = (data_end - data_start) as u32;
                let padding_len = flow_len.saturating_sub(data_len);
                if padding_len > 0 {
                    // Padding 字节不会缓存给应用，立刻归还连接级窗口信用
                    self.account_conn_consumed(padding_len);
                }

                if let Some(st) = self.streams.get_mut(&stream_id) {
                    match &st.phase {
                        StreamPhase::AwaitingHeaders => {
                            self.account_conn_consumed(data_len);
                            return Err(H2Error::Protocol(
                                ErrorCode::ProtocolError,
                                "在收到响应 HEADERS 之前收到了 DATA 帧",
                            ));
                        }
                        StreamPhase::RemoteClosed => {
                            self.account_conn_consumed(data_len);
                            return Err(H2Error::Protocol(
                                ErrorCode::StreamClosed,
                                "在流收到 END_STREAM 后继续收到 DATA 帧",
                            ));
                        }
                        StreamPhase::Failed(_) => {
                            // 保留既有 Failed 状态，不拼接数据且不覆盖为 RemoteClosed，立即归还连接流控信用
                            self.account_conn_consumed(data_len);
                            return Ok(());
                        }
                        StreamPhase::Streaming => {}
                    }
                    st.local_recv_window -= flow_len as i64;
                    if st.local_recv_window < 0 {
                        write_rst_stream_frame(
                            &mut self.tx_buf,
                            stream_id,
                            ErrorCode::FlowControlError,
                        );
                        st.phase = StreamPhase::Failed(H2Error::Protocol(
                            ErrorCode::FlowControlError,
                            "对端发送 DATA 超出流级接收窗口",
                        ));
                        self.account_conn_consumed(data_len);
                        Self::push_wake(wakes, ProtoWake::Stream(stream_id));
                        return Ok(());
                    }
                    if padding_len > 0 {
                        st.consumed_unacked = st.consumed_unacked.saturating_add(padding_len);
                    }
                    if data_len > 0 {
                        let chunk = Self::take_pooled_chunk(
                            &mut self.chunk_pool,
                            &self.rx_buf[data_start..data_end],
                        );
                        st.buffered_bytes += chunk.len();
                        st.data_queue.push_back(chunk);
                    }
                    if end_stream {
                        st.phase = StreamPhase::RemoteClosed;
                    }
                    // 若 Padding 消耗触发流级窗口补充且流未关闭
                    if !end_stream {
                        self.maybe_emit_stream_window_update(stream_id);
                    }
                    Self::push_wake(wakes, ProtoWake::Stream(stream_id));
                } else {
                    // 若该流刚刚被本端主动取消（如两阶段嗅探收缩流 1 发送了 RST_STREAM），
                    // 静默丢弃在途 DATA 并立刻归还连接级窗口信用，防止误报错误或泄漏连接窗口！
                    self.account_conn_consumed(data_len);
                    if !self.recently_reset.contains(&stream_id) {
                        write_rst_stream_frame(&mut self.tx_buf, stream_id, ErrorCode::StreamClosed);
                    }
                }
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
            HeaderBlockSource::RxSlice(start, end) => &self.rx_buf[start..end],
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
        while copied < max_bytes {
            let Some(front) = st.data_queue.front() else {
                break;
            };
            let avail = front.len() - st.front_offset;
            let need = max_bytes - copied;
            if avail <= need {
                dst.extend_from_slice(&front[st.front_offset..]);
                copied += avail;
                st.front_offset = 0;
                let chunk = st.data_queue.pop_front().unwrap();
                Self::recycle_pooled_chunk(&mut self.chunk_pool, chunk);
            } else {
                dst.extend_from_slice(&front[st.front_offset..st.front_offset + need]);
                st.front_offset += need;
                copied += need;
            }
        }

        if copied > 0 {
            st.buffered_bytes = st.buffered_bytes.saturating_sub(copied);
            st.consumed_unacked = st.consumed_unacked.saturating_add(copied as u32);
            let is_remote_closed = matches!(st.phase, StreamPhase::RemoteClosed);
            self.account_conn_consumed(copied as u32);
            if !is_remote_closed {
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
                    Ok(None)
                }
            }
        }
    }

    /// 释放已结束或被提前取消的流：若远端尚未 `END_STREAM`，自动发送 `RST_STREAM(CANCEL)` 并
    /// 将该流未消费缓冲字节全部归还连接级流控窗口，杜绝连接窗口泄漏。
    pub fn close_or_cancel_stream(&mut self, stream_id: u32) {
        let Some(st) = self.streams.remove(&stream_id) else {
            return;
        };

        for chunk in st.data_queue {
            Self::recycle_pooled_chunk(&mut self.chunk_pool, chunk);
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

        // 3. 验证 front_offset 多次分段读取（跨 chunk 边界）与 chunk_pool 回收复用
        let mut got = Vec::new();
        assert_eq!(proto.read_stream_into(sid, &mut got, 300).unwrap(), Some(300));
        assert_eq!(proto.chunk_pool.len(), 0);
        assert_eq!(proto.read_stream_into(sid, &mut got, 800).unwrap(), Some(800));
        // part1 (1000B) 已读完归还池，part2 已读 100B
        assert_eq!(proto.chunk_pool.len(), 1);
        assert_eq!(proto.read_stream_into(sid, &mut got, 1000).unwrap(), Some(500));
        assert_eq!(proto.chunk_pool.len(), 2);

        let mut expected = Vec::new();
        expected.extend_from_slice(&part1);
        expected.extend_from_slice(&part2);
        assert_eq!(got, expected);

        // 4. 新 DATA 帧应优先从 chunk_pool 弹出复用而非重新分配
        let mut wire2 = Vec::new();
        write_data_frame(&mut wire2, sid, b"reused-chunk", true);
        proto.receive_bytes_into(&wire2, &mut wakes).unwrap();
        assert_eq!(proto.chunk_pool.len(), 1);
        let mut tail = Vec::new();
        assert_eq!(proto.read_stream_into(sid, &mut tail, 64).unwrap(), Some(12));
        assert_eq!(tail, b"reused-chunk");
        assert_eq!(proto.chunk_pool.len(), 2);
        assert_eq!(proto.read_stream_into(sid, &mut tail, 64).unwrap(), Some(0));
    }
}
