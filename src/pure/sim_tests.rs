//! 纯内存确定性仿真器与端到端测试套件。
//!
//! 零磁盘 I/O、零真实网络、零异步运行时、零 `sleep`：
//! 通过实现一个小型纯内存 [`Effect`] 解释器，在单线程同步循环中驱动 [`DownloadEngine`]
//! 与 [`WriterScheduler`]，以 100% 确定性验证所有正常与边界场景。

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use http::Uri;

use crate::download::interface::DownloadProgress;
use crate::download::result::{ConnectionMode, DownloadReport};
use crate::headers_dsl::HeaderPlan;
use crate::headers_dsl::dsl::custom;
use crate::pure::config::{OutputTarget, PureDownloadConfig};
use crate::pure::effect::{
    BatchId, ChunkId, ChunkMeta, Effect, Event, FileId, FsEffect, FsEvent, HookEffect, HopOptions,
    NetEffect, NetEvent, OpenedFile, RequestId, ResponseHeadEvent, StreamId, TimerEffect,
    TimerEvent, TimerId, TimerKind, WireTail, WriteEffect,
};
use crate::pure::engine::{DownloadEngine, EnginePhase};
use crate::pure::error::{PureError, PureIoError, PureTaskFailure, RedirectError, TimeoutStage};
use crate::pure::resume::part_file_path;
use crate::pure::writer::{QueuedChunk, WriterBridge, WriterIoEffect};
use crate::transport::header_praser::PackedTaskMeta;
use crate::transport::interface::{HttpVersion, HttpVersionPref};

// ───────────────────────── 纯内存仿真运行时 ─────────────────────────

#[derive(Debug, Clone)]
struct SimStream {
    data: Vec<u8>,
    pos: usize,
    chunk_step: usize,
    fail_after_bytes: Option<usize>,
    read_so_far: usize,
}

#[derive(Debug, Clone)]
struct SimRequest {
    url: Uri,
    range_header: Option<String>,
    if_range_header: Option<String>,
    has_auth_header: bool,
}

#[derive(Debug, Clone)]
struct HeldWriteBatch {
    batch_id: BatchId,
    file_id: FileId,
    offset: u64,
    prefer_direct_io: bool,
    chunks: Vec<QueuedChunk>,
}

type HopHandler = Box<dyn FnMut(&SimRequest, &mut u64) -> Result<(ResponseHeadEvent, Option<SimStream>), PureError>>;

struct SimRuntime {
    fs: HashMap<PathBuf, Vec<u8>>,
    open_files: HashMap<FileId, PathBuf>,
    next_file_id: u64,
    next_stream_id: u64,
    next_chunk_id: u64,
    streams: HashMap<StreamId, SimStream>,
    chunks: HashMap<ChunkId, Vec<u8>>,
    writer: WriterBridge,
    /// 延迟写盘开关：开启后 `SubmitBatch` 暂存在 `held_write_batches` 中，用于验证异步在途写盘收尾顺序
    hold_write_batches: bool,
    held_write_batches: VecDeque<HeldWriteBatch>,
    /// 模拟写盘失败开关（第 N 次 SubmitBatch 返回硬 IO 错误）
    fail_write_on_batch: Option<usize>,
    write_batch_count: usize,
    /// 模拟 Direct I/O 首次不支持以触发降级重放
    fail_first_direct_io: bool,
    /// 控制 `FileOpened` 上报的 `direct_io_enabled` 能力开关
    allow_direct_io_on_open: bool,
    /// 模拟 `SetFileLen` 失败
    fail_set_file_len: bool,
    /// 模拟 `SyncFile` 失败
    fail_sync_file: bool,
    /// 记录观测指标
    non_fatal_errors: Vec<PureError>,
    final_progress: Option<DownloadProgress>,
    open_handle_direct_io_flags: Vec<bool>,
    submitted_direct_io_batches: usize,
    returned_idle_h1: Vec<StreamId>,
    discarded_streams: Vec<StreamId>,
    cancelled_requests: Vec<RequestId>,
    stored_cookies: Vec<(Uri, Vec<Vec<u8>>)>,
    seen_hop_options: Vec<HopOptions>,
    active_timers: HashMap<TimerId, TimerKind>,
    read_timer_starts: usize,
    read_timer_cancels: usize,
    fs_trace: Vec<&'static str>,
    sessions_shutdown: bool,
    /// 延迟响应队列（用于精确控制嗅探与流 1 竞争顺序）
    hold_requests_after_first: bool,
    held_requests: VecDeque<(RequestId, SimRequest)>,
    handler: HopHandler,
}

impl SimRuntime {
    fn new(
        suggest_flush: usize,
        max_buffered: usize,
        handler: impl FnMut(&SimRequest, &mut u64) -> Result<(ResponseHeadEvent, Option<SimStream>), PureError>
        + 'static,
    ) -> Self {
        Self {
            fs: HashMap::new(),
            open_files: HashMap::new(),
            next_file_id: 0,
            next_stream_id: 0,
            next_chunk_id: 0,
            streams: HashMap::new(),
            chunks: HashMap::new(),
            writer: WriterBridge::new(suggest_flush, max_buffered),
            hold_write_batches: false,
            held_write_batches: VecDeque::new(),
            fail_write_on_batch: None,
            write_batch_count: 0,
            fail_first_direct_io: false,
            allow_direct_io_on_open: true,
            fail_set_file_len: false,
            fail_sync_file: false,
            non_fatal_errors: Vec::new(),
            final_progress: None,
            open_handle_direct_io_flags: Vec::new(),
            submitted_direct_io_batches: 0,
            returned_idle_h1: Vec::new(),
            discarded_streams: Vec::new(),
            cancelled_requests: Vec::new(),
            stored_cookies: Vec::new(),
            seen_hop_options: Vec::new(),
            active_timers: HashMap::new(),
            read_timer_starts: 0,
            read_timer_cancels: 0,
            fs_trace: Vec::new(),
            sessions_shutdown: false,
            hold_requests_after_first: false,
            held_requests: VecDeque::new(),
            handler: Box::new(handler),
        }
    }

    fn execute_effect(&mut self, eff: Effect, events: &mut VecDeque<Event>) {
        match eff {
            Effect::Fs(fs_eff) => match fs_eff {
                FsEffect::StatFile { op_id, path } => {
                    self.fs_trace.push("stat");
                    let size = self.fs.get(&path).map(|v| v.len() as u64);
                    events.push_back(Event::Fs(FsEvent::StatResult {
                        op_id,
                        file_size: size,
                    }));
                }
                FsEffect::CreateDirAll { op_id, .. } => {
                    self.fs_trace.push("mkdir");
                    events.push_back(Event::Fs(FsEvent::DirCreated {
                        op_id,
                        result: Ok(()),
                    }));
                }
                FsEffect::OpenFile {
                    op_id,
                    path,
                    truncate,
                    try_direct_io,
                } => {
                    self.fs_trace.push("open");
                    if truncate || !self.fs.contains_key(&path) {
                        self.fs.insert(path.clone(), Vec::new());
                    }
                    self.next_file_id += 1;
                    let file_id = FileId(self.next_file_id);
                    self.open_files.insert(file_id, path);
                    events.push_back(Event::Fs(FsEvent::FileOpened {
                        op_id,
                        result: Ok(OpenedFile {
                            file_id,
                            direct_io_enabled: try_direct_io && self.allow_direct_io_on_open,
                        }),
                    }));
                }
                FsEffect::SetFileLen {
                    op_id,
                    file_id,
                    len,
                } => {
                    self.fs_trace.push("set_len");
                    let res = if self.fail_set_file_len {
                        Err(PureIoError::new(io::ErrorKind::StorageFull, "set_len failed"))
                    } else {
                        let path = self.open_files.get(&file_id).expect("file opened").clone();
                        let buf = self.fs.entry(path).or_default();
                        buf.resize(len as usize, 0);
                        Ok(())
                    };
                    events.push_back(Event::Fs(FsEvent::FileLenSet { op_id, result: res }));
                }
                FsEffect::SyncFile { op_id, .. } => {
                    self.fs_trace.push("sync");
                    let res = if self.fail_sync_file {
                        Err(PureIoError::new(io::ErrorKind::Other, "simulated sync failure"))
                    } else {
                        Ok(())
                    };
                    events.push_back(Event::Fs(FsEvent::FileSynced { op_id, result: res }));
                }
                FsEffect::CloseFile { op_id, file_id } => {
                    self.fs_trace.push("close");
                    self.open_files.remove(&file_id);
                    events.push_back(Event::Fs(FsEvent::FileClosed { op_id }));
                }
                FsEffect::RenameFile(rename) => {
                    let op_id = rename.op_id;
                    let from = rename.from;
                    let to = rename.to;
                    self.fs_trace.push("rename");
                    assert!(
                        !self.open_files.values().any(|p| p == &from),
                        "Windows 安全红线：RenameFile 前必须先关闭源文件句柄"
                    );
                    let res = match self.fs.remove(&from) {
                        Some(data) => {
                            self.fs.insert(to, data);
                            Ok(())
                        }
                        None => Err(PureIoError::new(io::ErrorKind::NotFound, "part missing")),
                    };
                    events.push_back(Event::Fs(FsEvent::FileRenamed { op_id, result: res }));
                }
            },
            Effect::Net(net_eff) => match net_eff {
                NetEffect::SendHop(hop) => {
                    let req_id = hop.req_id;
                    let url = hop.url;
                    let headers = hop.headers;
                    let options = hop.options;
                    self.seen_hop_options.push(options);
                    let has_auth = headers
                        .plan
                        .iter_custom_headers()
                        .any(|(k, _)| k.canonical().as_str() == "authorization");
                    let req = SimRequest {
                        url,
                        range_header: headers
                            .range
                            .as_ref()
                            .and_then(|v| v.to_str().ok())
                            .map(ToString::to_string),
                        if_range_header: headers
                            .if_range
                            .as_ref()
                            .and_then(|v| v.to_str().ok())
                            .map(ToString::to_string),
                        has_auth_header: has_auth,
                    };
                    if self.hold_requests_after_first && req_id.0 > 1 {
                        self.held_requests.push_back((req_id, req));
                        return;
                    }
                    self.dispatch_request(req_id, &req, events);
                }
                NetEffect::CancelRequest { req_id } => {
                    self.cancelled_requests.push(req_id);
                    self.held_requests.retain(|(id, _)| *id != req_id);
                }
                NetEffect::StoreCookies(sc) => {
                    self.stored_cookies.push((sc.url, sc.set_cookies));
                }
                NetEffect::ReadChunk {
                    stream_id,
                    max_bytes,
                    ..
                } => {
                    let Some(st) = self.streams.get_mut(&stream_id) else {
                        return;
                    };
                    if let Some(fail_at) = st.fail_after_bytes
                        && st.read_so_far >= fail_at
                    {
                        events.push_back(Event::Net(NetEvent::StreamError {
                            stream_id,
                            error: PureError::Transport(
                                crate::pure::error::PureTransportError::H1("simulated drop".into()),
                            ),
                        }));
                        return;
                    }
                    if st.pos >= st.data.len() {
                        events.push_back(Event::Net(NetEvent::StreamEof {
                            stream_id,
                            tail: WireTail::Clean,
                        }));
                        return;
                    }
                    let take = max_bytes.min(st.chunk_step).min(st.data.len() - st.pos);
                    let bytes = st.data[st.pos..st.pos + take].to_vec();
                    st.pos += take;
                    st.read_so_far += take;
                    self.next_chunk_id += 1;
                    let cid = ChunkId(self.next_chunk_id);
                    self.chunks.insert(cid, bytes);
                    events.push_back(Event::Net(NetEvent::StreamChunk {
                        stream_id,
                        chunk: ChunkMeta::exact(cid, take),
                    }));
                }
                NetEffect::DiscardStream { stream_id } => {
                    self.discarded_streams.push(stream_id);
                    self.streams.remove(&stream_id);
                }
                NetEffect::ReturnIdleH1 { stream_id } => {
                    self.returned_idle_h1.push(stream_id);
                    self.streams.remove(&stream_id);
                }
                NetEffect::ShutdownSessions => {
                    self.sessions_shutdown = true;
                }
            },
            Effect::Write(w_eff) => {
                match &w_eff {
                    WriteEffect::OpenHandle {
                        direct_io_enabled, ..
                    } => {
                        self.open_handle_direct_io_flags.push(*direct_io_enabled);
                    }
                    WriteEffect::PushChunk {
                        chunk_id,
                        accept_len,
                        ..
                    } => {
                        if let Some(buf) = self.chunks.get_mut(chunk_id) {
                            buf.truncate(*accept_len);
                        }
                    }
                    _ => {}
                }
                let mut io_out = Vec::new();
                let mut w_events = Vec::new();
                self.writer
                    .handle_write_effect(w_eff, true, &mut io_out, &mut w_events);
                for ev in w_events {
                    events.push_back(Event::Write(ev));
                }
                self.drive_writer_io_effects(io_out, events);
            }
            Effect::Timer(t_eff) => match t_eff {
                TimerEffect::Start {
                    timer_id, kind, ..
                } => {
                    if matches!(kind, TimerKind::ReadTimeout(_)) {
                        self.read_timer_starts += 1;
                    }
                    self.active_timers.insert(timer_id, kind);
                    if matches!(kind, TimerKind::RetryBackoff(_)) {
                        // 确定性仿真中立即推进重试退避定时器
                        self.active_timers.remove(&timer_id);
                        events.push_back(Event::Timer(TimerEvent::Fired { timer_id }));
                    }
                }
                TimerEffect::Cancel { timer_id } => {
                    if let Some(kind) = self.active_timers.remove(&timer_id)
                        && matches!(kind, TimerKind::ReadTimeout(_))
                    {
                        self.read_timer_cancels += 1;
                    }
                }
            },
            Effect::Hook(h_eff) => match h_eff {
                HookEffect::RecordNonFatalError(err) => self.non_fatal_errors.push(*err),
            },
        }
    }

    fn dispatch_request(
        &mut self,
        req_id: RequestId,
        req: &SimRequest,
        events: &mut VecDeque<Event>,
    ) {
        let res = (self.handler)(req, &mut self.next_stream_id);
        match res {
            Ok((head, stream_opt)) => {
                if let Some(st) = stream_opt {
                    self.streams.insert(head.stream_id, st);
                }
                events.push_back(Event::Net(NetEvent::HopResponse {
                    req_id,
                    result: Ok(head),
                }));
            }
            Err(err) => {
                events.push_back(Event::Net(NetEvent::HopResponse {
                    req_id,
                    result: Err(err),
                }));
            }
        }
    }

    fn drive_writer_io_effects(
        &mut self,
        initial: Vec<WriterIoEffect>,
        events: &mut VecDeque<Event>,
    ) {
        let mut queue: VecDeque<WriterIoEffect> = initial.into();
        while let Some(we) = queue.pop_front() {
            match we {
                WriterIoEffect::SubmitBatch {
                    batch_id,
                    file_id,
                    offset,
                    prefer_direct_io,
                    chunks,
                    ..
                } => {
                    if self.hold_write_batches {
                        self.held_write_batches.push_back(HeldWriteBatch {
                            batch_id,
                            file_id,
                            offset,
                            prefer_direct_io,
                            chunks,
                        });
                        continue;
                    }
                    self.complete_write_batch(
                        HeldWriteBatch {
                            batch_id,
                            file_id,
                            offset,
                            prefer_direct_io,
                            chunks,
                        },
                        &mut queue,
                        events,
                    );
                }
                WriterIoEffect::RecycleChunks(chunks) => {
                    for c in &chunks {
                        self.chunks.remove(&c.id);
                    }
                    self.writer.return_chunk_vec(chunks);
                }
                WriterIoEffect::RecycleChunkId(chunk_id) => {
                    self.chunks.remove(&chunk_id);
                }
            }
        }
    }

    fn complete_write_batch(
        &mut self,
        batch: HeldWriteBatch,
        queue: &mut VecDeque<WriterIoEffect>,
        events: &mut VecDeque<Event>,
    ) {
        self.write_batch_count += 1;
        if batch.prefer_direct_io {
            self.submitted_direct_io_batches += 1;
        }
        let batch_res = if batch.prefer_direct_io && self.fail_first_direct_io {
            self.fail_first_direct_io = false;
            Err(PureIoError::new(
                io::ErrorKind::InvalidInput,
                "direct io unsupported",
            ))
        } else if self.fail_write_on_batch == Some(self.write_batch_count) {
            Err(PureIoError::new(
                io::ErrorKind::WriteZero,
                "simulated disk full",
            ))
        } else {
            let path = self
                .open_files
                .get(&batch.file_id)
                .expect("open file must remain open while batch is in flight")
                .clone();
            let file_buf = self.fs.entry(path).or_default();
            let mut cur = batch.offset as usize;
            for c in &batch.chunks {
                let bytes = self.chunks.get(&c.id).expect("chunk live");
                let end = cur + bytes.len();
                if file_buf.len() < end {
                    file_buf.resize(end, 0);
                }
                file_buf[cur..end].copy_from_slice(bytes);
                cur = end;
            }
            Ok(())
        };
        let mut next_io = Vec::new();
        let mut next_events = Vec::new();
        self.writer.on_batch_completed(
            batch.batch_id,
            batch.chunks,
            batch_res,
            &mut next_io,
            &mut next_events,
        );
        for ev in next_events {
            events.push_back(Event::Write(ev));
        }
        queue.extend(next_io);
    }

    fn flush_held_write_batches(&mut self, events: &mut VecDeque<Event>) {
        self.hold_write_batches = false;
        let mut queue = VecDeque::new();
        while let Some(batch) = self.held_write_batches.pop_front() {
            self.complete_write_batch(batch, &mut queue, events);
            self.drive_writer_io_effects(queue.drain(..).collect(), events);
        }
    }

    fn run_to_completion(
        &mut self,
        mut engine: DownloadEngine,
    ) -> Result<DownloadReport, PureTaskFailure> {
        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            self.execute_effect(eff, &mut events);
        }

        let mut steps = 0usize;
        while !engine.is_terminal() {
            steps += 1;
            assert!(steps < 50_000, "仿真超过最大步数，可能存在状态机死循环");
            let Some(ev) = events.pop_front() else {
                panic!(
                    "引擎未到达终态（当前阶段 {:?}）但事件队列已空",
                    engine.phase()
                );
            };
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                self.execute_effect(eff, &mut events);
            }
        }

        // 零泄漏核心不变量检查
        assert!(self.sessions_shutdown, "终态前必须发射 ShutdownSessions");
        assert!(self.open_files.is_empty(), "终态不得残留未关闭文件句柄");
        assert!(self.chunks.is_empty(), "终态不得泄漏零拷贝缓冲块");
        assert_eq!(
            self.writer.scheduler().total_buffered(),
            0,
            "终态集中写入缓冲区应清空"
        );
        assert_eq!(
            self.writer.scheduler().backpressured_count(),
            0,
            "终态背压计数应归零"
        );
        assert_eq!(
            self.writer.scheduler().handle_count(),
            0,
            "终态不得残留活跃写入句柄"
        );
        assert!(self.held_write_batches.is_empty(), "终态不得残留挂起写盘批次");
        assert!(self.active_timers.is_empty(), "终态不得残留未取消定时器");

        self.final_progress = engine.progress();
        engine.into_outcome().expect("engine is terminal")
    }
}

fn make_payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + 17) & 0xFF) as u8).collect()
}

fn parse_range(spec: &str, total: usize) -> (usize, usize) {
    let rest = spec.strip_prefix("bytes=").expect("bytes= prefix");
    let (s, e) = rest.split_once('-').expect("dash");
    let start: usize = s.parse().unwrap();
    let end_incl: usize = if e.is_empty() {
        total - 1
    } else {
        e.parse().unwrap()
    };
    (start, end_incl)
}

fn standard_range_handler(
    payload: Vec<u8>,
    etag: &'static str,
    version: HttpVersion,
    chunk_step: usize,
    allow_range: bool,
) -> impl FnMut(&SimRequest, &mut u64) -> Result<(ResponseHeadEvent, Option<SimStream>), PureError> {
    move |req, next_sid| {
        *next_sid += 1;
        let sid = StreamId(*next_sid);
        let total = payload.len();
        if let Some(ref range_str) = req.range_header {
            if !allow_range {
                let cl = total.to_string();
                return Ok((
                    ResponseHeadEvent::from_pairs(
                        version,
                        200,
                        sid,
                        false,
                        [
                            (b"Content-Length".as_slice(), cl.as_bytes()),
                            (b"ETag".as_slice(), etag.as_bytes()),
                        ],
                    ),
                    Some(SimStream {
                        data: payload.clone(),
                        pos: 0,
                        chunk_step,
                        fail_after_bytes: None,
                        read_so_far: 0,
                    }),
                ));
            }
            if let Some(ref ifr) = req.if_range_header
                && ifr != etag
            {
                let cl = total.to_string();
                return Ok((
                    ResponseHeadEvent::from_pairs(
                        version,
                        200,
                        sid,
                        false,
                        [
                            (b"Content-Length".as_slice(), cl.as_bytes()),
                            (b"ETag".as_slice(), etag.as_bytes()),
                        ],
                    ),
                    Some(SimStream {
                        data: payload.clone(),
                        pos: 0,
                        chunk_step,
                        fail_after_bytes: None,
                        read_so_far: 0,
                    }),
                ));
            }
            let (s, e_incl) = parse_range(range_str, total);
            if s >= total {
                let cr = format!("bytes */{total}");
                return Ok((
                    ResponseHeadEvent::from_pairs(
                        version,
                        416,
                        sid,
                        false,
                        [
                            (b"Content-Range".as_slice(), cr.as_bytes()),
                            (b"ETag".as_slice(), etag.as_bytes()),
                        ],
                    ),
                    None,
                ));
            }
            let slice = payload[s..=e_incl].to_vec();
            let cl = slice.len().to_string();
            let cr = format!("bytes {s}-{e_incl}/{total}");
            return Ok((
                ResponseHeadEvent::from_pairs(
                    version,
                    206,
                    sid,
                    false,
                    [
                        (b"Content-Length".as_slice(), cl.as_bytes()),
                        (b"Content-Range".as_slice(), cr.as_bytes()),
                        (b"Accept-Ranges".as_slice(), b"bytes".as_slice()),
                        (b"ETag".as_slice(), etag.as_bytes()),
                    ],
                ),
                Some(SimStream {
                    data: slice,
                    pos: 0,
                    chunk_step,
                    fail_after_bytes: None,
                    read_so_far: 0,
                }),
            ));
        }

        let cl = total.to_string();
        let mut head = ResponseHeadEvent::from_pairs(
            version,
            200,
            sid,
            false,
            [
                (b"Content-Length".as_slice(), cl.as_bytes()),
                (b"ETag".as_slice(), etag.as_bytes()),
            ],
        );
        if allow_range {
            head.push_header(b"Accept-Ranges", b"bytes").unwrap();
        }
        Ok((
            head,
            Some(SimStream {
                data: payload.clone(),
                pos: 0,
                chunk_step,
                fail_after_bytes: None,
                read_so_far: 0,
            }),
        ))
    }
}

// ───────────────────────── 端到端确定性仿真用例 ─────────────────────────

#[test]
fn sim_sniff_multi_segment_with_part_file_backpressure_and_direct_io_fallback() {
    let payload = make_payload(100_003);
    let cfg = PureDownloadConfig {
        max_connections: 4,
        buffer_size: 8192,
        min_segment_size: 8192,
        use_part_file: true,
        ..Default::default()
    };

    let packed = PackedTaskMeta::new("https://example.test/file.bin".parse().unwrap());
    let engine = DownloadEngine::new(cfg, packed, OutputTarget::File(PathBuf::from("/out/file.bin")));

    // 刻意收紧集中写入软上限至 16KB 并注入首次 Direct I/O 降级，全链路联调背压与降级重放
    let mut sim = SimRuntime::new(
        8192,
        16384,
        standard_range_handler(payload.clone(), "\"v1\"", HttpVersion::Http11, 4096, true),
    );
    sim.fail_first_direct_io = true;

    let report = sim.run_to_completion(engine).expect("下载应成功");
    assert_eq!(report.total_bytes, payload.len() as u64);
    assert!(matches!(report.mode, ConnectionMode::MutiConnect(n) if (2..=4).contains(&n)));
    assert_eq!(sim.fs.get(Path::new("/out/file.bin")).unwrap(), &payload);
    assert!(!sim.fs.contains_key(&part_file_path(Path::new("/out/file.bin"))));
    // 严格校验落盘顺序：sync -> close -> rename
    let tail = &sim.fs_trace[sim.fs_trace.len() - 3..];
    assert_eq!(tail, &["sync", "close", "rename"]);
    // 校验 H1 分段流在精确读满且非 close 时正确归还 Keep-Alive 池
    assert!(!sim.returned_idle_h1.is_empty());
    // 校验看门狗读超时：每流仅 1 次 Start + 1 次 Cancel，而非每块（100KB / 4KB = 25 次）
    assert!(
        sim.read_timer_starts <= 6 && sim.read_timer_starts == sim.read_timer_cancels,
        "看门狗读定时器不应每块重启，starts={}, cancels={}",
        sim.read_timer_starts,
        sim.read_timer_cancels
    );
    // 校验拉取式进度：engine.progress() 精确反映完成进度
    assert_eq!(
        sim.final_progress,
        Some(DownloadProgress {
            downloaded_bytes: payload.len() as u64,
            total_bytes: Some(payload.len() as u64),
            active_connections: 0,
        })
    );
}

#[test]
fn sim_sniff_fallback_to_single_when_range_rejected() {
    let payload = make_payload(40_000);
    let cfg = PureDownloadConfig {
        max_connections: 4,
        min_segment_size: 4096,
        ..Default::default()
    };

    let packed = PackedTaskMeta::new("http://example.test/norange.bin".parse().unwrap());
    let engine = DownloadEngine::new(cfg, packed, OutputTarget::File(PathBuf::from("/out/nr.bin")));
    let mut sim = SimRuntime::new(
        8192,
        65536,
        standard_range_handler(payload.clone(), "\"v1\"", HttpVersion::Http11, 4096, false),
    );

    let report = sim.run_to_completion(engine).expect("应平滑回退单流成功");
    assert_eq!(report.mode, ConnectionMode::SingleConnect);
    assert_eq!(sim.fs.get(Path::new("/out/nr.bin")).unwrap(), &payload);
    assert!(!sim.non_fatal_errors.is_empty(), "嗅探失败应上报 ErrorHook");
}

#[test]
fn sim_sniff_stream0_outruns_probe_start_and_uses_post_sniff_cutoff() {
    let payload = make_payload(65_536);
    let cfg = PureDownloadConfig {
        max_connections: 4,
        buffer_size: 8192,
        min_segment_size: 8192,
        ..Default::default()
    };

    let packed = PackedTaskMeta::new("https://example.test/fast0.bin".parse().unwrap());
    let mut engine = DownloadEngine::new(cfg, packed, OutputTarget::File(PathBuf::from("/out/f0.bin")));
    let mut sim = SimRuntime::new(
        16384,
        65536,
        standard_range_handler(payload.clone(), "\"v1\"", HttpVersion::Http2, 8192, true),
    );
    // 扣留嗅探探测请求（req_id > 1），先让流 1 跑过 probe_start (16384) 再放行探测响应
    sim.hold_requests_after_first = true;

    let mut events = VecDeque::new();
    let mut effects = Vec::new();
    engine.start_into(&mut effects);
    for eff in effects.drain(..) {
        sim.execute_effect(eff, &mut events);
    }

    let mut released_probe = false;
    while !engine.is_terminal() {
        if !released_probe
            && engine.phase() == EnginePhase::Sniffing
            && engine.progress().is_some_and(|p| p.downloaded_bytes >= 24_576)
        {
            sim.hold_requests_after_first = false;
            while let Some((rid, req)) = sim.held_requests.pop_front() {
                sim.dispatch_request(rid, &req, &mut events);
            }
            released_probe = true;
        }
        let ev = events.pop_front().expect("event");
        engine.handle_event_into(ev, &mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
    }

    assert!(released_probe);
    let report = engine.into_outcome().unwrap().expect("应通过 cutoff 切入多流完成");
    assert!(matches!(report.mode, ConnectionMode::MutiConnect(n) if n >= 2));
    assert_eq!(sim.fs.get(Path::new("/out/f0.bin")).unwrap(), &payload);
}

#[test]
fn sim_cross_origin_redirect_cookies_and_dir_filename_resolution() {
    let payload = make_payload(12_345);
    let cfg = PureDownloadConfig {
        max_connections: 1,
        ..Default::default()
    };

    let plan = HeaderPlan::builder()
        .slots([custom("Authorization", "Bearer top-secret")])
        .build();
    let packed = PackedTaskMeta::new("http://origin.test/download".parse().unwrap()).with_headers(plan);
    let engine = DownloadEngine::new(cfg, packed, OutputTarget::Dir(PathBuf::from("/downloads")));

    let p_clone = payload.clone();
    let mut sim = SimRuntime::new(8192, 65536, move |req, next_sid| {
        *next_sid += 1;
        let sid = StreamId(*next_sid);
        match req.url.to_string().as_str() {
            "http://origin.test/download" => {
                assert!(req.has_auth_header, "同源首跳应携带 Authorization");
                Ok((
                    ResponseHeadEvent::from_pairs(
                        HttpVersion::Http11,
                        301,
                        sid,
                        false,
                        [
                            (b"Location".as_slice(), b"/v2/download".as_slice()),
                            (b"Set-Cookie".as_slice(), b"token=abc; Path=/".as_slice()),
                        ],
                    ),
                    None,
                ))
            }
            "http://origin.test/v2/download" => {
                assert!(req.has_auth_header, "同源 301 跳转仍保留 Authorization");
                Ok((
                    ResponseHeadEvent::from_pairs(
                        HttpVersion::Http11,
                        302,
                        sid,
                        false,
                        [(b"Location".as_slice(), b"https://cdn.other/blob".as_slice())],
                    ),
                    None,
                ))
            }
            "https://cdn.other/blob" => {
                assert!(!req.has_auth_header, "跨域重定向必须剥离 Authorization");
                let cl = p_clone.len().to_string();
                Ok((
                    ResponseHeadEvent::from_pairs(
                        HttpVersion::Http2,
                        200,
                        sid,
                        false,
                        [
                            (b"Content-Length".as_slice(), cl.as_bytes()),
                            (
                                b"Content-Disposition".as_slice(),
                                b"attachment; filename=\"report.tar.gz\"".as_slice(),
                            ),
                        ],
                    ),
                    Some(SimStream {
                        data: p_clone.clone(),
                        pos: 0,
                        chunk_step: 4096,
                        fail_after_bytes: None,
                        read_so_far: 0,
                    }),
                ))
            }
            other => panic!("unexpected url: {other}"),
        }
    });

    let report = sim.run_to_completion(engine).expect("重定向下载应成功");
    assert_eq!(report.output_path, PathBuf::from("/downloads/report.tar.gz"));
    assert_eq!(report.persistent_url.to_string(), "http://origin.test/v2/download");
    assert_eq!(report.final_url.to_string(), "https://cdn.other/blob");
    assert_eq!(sim.stored_cookies.len(), 1);
    assert_eq!(
        sim.fs.get(Path::new("/downloads/report.tar.gz")).unwrap(),
        &payload
    );
}

#[test]
fn sim_chunked_and_unknown_eof_streams() {
    for (is_chunked, ver) in [(true, HttpVersion::Http11), (false, HttpVersion::Http2)] {
        let payload = make_payload(20_005);
        let p_clone = payload.clone();
        let engine = DownloadEngine::new(
            PureDownloadConfig::default(),
            PackedTaskMeta::new("https://example.test/stream".parse().unwrap()),
            OutputTarget::File(PathBuf::from("/out/stream.bin")),
        );
        let mut sim = SimRuntime::new(8192, 65536, move |_req, next_sid| {
            *next_sid += 1;
            let sid = StreamId(*next_sid);
            let mut head = ResponseHeadEvent::new(ver, 200, sid, true);
            if is_chunked {
                head.push_header(b"Transfer-Encoding", b"chunked").unwrap();
            }
            Ok((
                head,
                Some(SimStream {
                    data: p_clone.clone(),
                    pos: 0,
                    chunk_step: 3000,
                    fail_after_bytes: None,
                    read_so_far: 0,
                }),
            ))
        });

        let report = sim.run_to_completion(engine).expect("未知长度下载应成功");
        assert_eq!(report.total_bytes, payload.len() as u64);
        assert_eq!(report.checkpoint.file_size, Some(payload.len() as u64));
        assert_eq!(sim.fs.get(Path::new("/out/stream.bin")).unwrap(), &payload);
    }
}

#[test]
fn sim_resume_416_already_complete_and_validator_mismatch_restart() {
    let payload = make_payload(32_768);
    let path = PathBuf::from("/out/res.bin");

    // 1. 416 已完整快速路径
    {
        let packed = PackedTaskMeta::new("https://example.test/res.bin".parse().unwrap())
            .with_resume(32_768, Some("\"v1\"".into()), None, Some(32_768));
        let engine = DownloadEngine::new(
            PureDownloadConfig::default(),
            packed,
            OutputTarget::File(path.clone()),
        );
        let mut sim = SimRuntime::new(
            8192,
            65536,
            standard_range_handler(payload.clone(), "\"v1\"", HttpVersion::Http2, 4096, true),
        );
        sim.fs.insert(path.clone(), payload.clone());
        let report = sim.run_to_completion(engine).expect("416 快速完成");
        assert_eq!(report.total_bytes, 32_768);
        assert!(!report.restarted_from_zero);
        // P3-2: OutputTarget::File 续传直接复用握手前 LocalFileCheck 的探测结果，不再重复 StatFile
        let stat_count = sim.fs_trace.iter().filter(|&&op| op == "stat").count();
        assert_eq!(
            stat_count, 1,
            "续传不应在握手前后重复 StatFile，fs_trace={:?}",
            sim.fs_trace
        );
    }

    // 2. ETag 变更触发 ValidatorMismatch -> 自动从 0 重下
    {
        let packed = PackedTaskMeta::new("https://example.test/res.bin".parse().unwrap())
            .with_resume(16_384, Some("\"old-etag\"".into()), None, Some(32_768));
        let engine = DownloadEngine::new(
            PureDownloadConfig::default(),
            packed,
            OutputTarget::File(path.clone()),
        );
        // 服务端返回 206 但携带新 ETag "\"new-etag\"" -> 触发 ValidatorMismatch 重下
        let p_clone = payload.clone();
        let mut sim = SimRuntime::new(8192, 65536, move |req, next_sid| {
            *next_sid += 1;
            let sid = StreamId(*next_sid);
            if let Some(ref r) = req.range_header {
                let (s, e) = parse_range(r, p_clone.len());
                let slice = p_clone[s..=e].to_vec();
                let cl = slice.len().to_string();
                let cr = format!("bytes {s}-{e}/{}", p_clone.len());
                Ok((
                    ResponseHeadEvent::from_pairs(
                        HttpVersion::Http2,
                        206,
                        sid,
                        false,
                        [
                            (b"Content-Length".as_slice(), cl.as_bytes()),
                            (b"Content-Range".as_slice(), cr.as_bytes()),
                            (b"ETag".as_slice(), b"\"new-etag\"".as_slice()),
                        ],
                    ),
                    Some(SimStream {
                        data: slice,
                        pos: 0,
                        chunk_step: 4096,
                        fail_after_bytes: None,
                        read_so_far: 0,
                    }),
                ))
            } else {
                let cl = p_clone.len().to_string();
                Ok((
                    ResponseHeadEvent::from_pairs(
                        HttpVersion::Http2,
                        200,
                        sid,
                        false,
                        [
                            (b"Content-Length".as_slice(), cl.as_bytes()),
                            (b"ETag".as_slice(), b"\"new-etag\"".as_slice()),
                            (b"Accept-Ranges".as_slice(), b"bytes".as_slice()),
                        ],
                    ),
                    Some(SimStream {
                        data: p_clone.clone(),
                        pos: 0,
                        chunk_step: 4096,
                        fail_after_bytes: None,
                        read_so_far: 0,
                    }),
                ))
            }
        });
        sim.fs.insert(path.clone(), vec![0u8; 16_384]);
        let report = sim.run_to_completion(engine).expect("重下应成功");
        assert!(report.restarted_from_zero);
        assert_eq!(sim.fs.get(&path).unwrap(), &payload);
        assert!(
            sim.non_fatal_errors
                .iter()
                .any(|e| matches!(e, PureError::ValidatorMismatch))
        );
    }
}

#[test]
fn sim_holes_resume_with_pending_ranges_and_retry_on_transient_drop() {
    let payload = make_payload(65_536);
    let path = PathBuf::from("/out/holes.bin");

    // 构造已有部分落盘文件 + 4 个离散空洞，但 max_connections = 2，迫使后 2 个空洞进入 pending_ranges 并由空闲工作者认领
    let mut disk = payload.clone();
    let holes = vec![
        (0u64, 8192u64),
        (16384, 24576),
        (32768, 40960),
        (49152, 65536),
    ];
    for &(s, e) in &holes {
        disk[s as usize..e as usize].fill(0);
    }

    let packed = PackedTaskMeta::new("https://example.test/holes.bin".parse().unwrap())
        .with_resume(0, Some("\"h1\"".into()), None, Some(65_536))
        .with_unfinished_ranges(holes);

    let cfg = PureDownloadConfig {
        max_connections: 2,
        min_segment_size: 4096,
        max_retries: 2,
        retry_initial_backoff: Duration::from_millis(50),
        ..Default::default()
    };

    let engine = DownloadEngine::new(cfg, packed, OutputTarget::File(path.clone()));

    // 模拟第 2 条分段流在读完 4096 字节后瞬断，验证指数退避重试续下剩余区间
    let p_clone = payload.clone();
    let mut dropped_once = false;
    let mut sim = SimRuntime::new(8192, 65536, move |req, next_sid| {
        *next_sid += 1;
        let sid = StreamId(*next_sid);
        let (s, e) = parse_range(req.range_header.as_deref().unwrap(), p_clone.len());
        let slice = p_clone[s..=e].to_vec();
        let fail_after = if !dropped_once && s == 16384 {
            dropped_once = true;
            Some(4096)
        } else {
            None
        };
        let cl = slice.len().to_string();
        let cr = format!("bytes {s}-{e}/{}", p_clone.len());
        Ok((
            ResponseHeadEvent::from_pairs(
                HttpVersion::Http2,
                206,
                sid,
                false,
                [
                    (b"Content-Length".as_slice(), cl.as_bytes()),
                    (b"Content-Range".as_slice(), cr.as_bytes()),
                    (b"ETag".as_slice(), b"\"h1\"".as_slice()),
                ],
            ),
            Some(SimStream {
                data: slice,
                pos: 0,
                chunk_step: 4096,
                fail_after_bytes: fail_after,
                read_so_far: 0,
            }),
        ))
    });
    sim.fs.insert(path.clone(), disk);

    let report = sim.run_to_completion(engine).expect("空洞续传 + 重试应全部补齐");
    assert_eq!(report.total_bytes, 65_536);
    assert_eq!(
        report.mode,
        ConnectionMode::MutiConnect(2),
        "峰值并发度应精确等于 2，不应因窃取/认领空洞而累加"
    );
    assert_eq!(sim.fs.get(&path).unwrap(), &payload);
    assert!(!sim.non_fatal_errors.is_empty(), "瞬断重试应记录非致命错误");
}

#[test]
fn sim_disk_write_failure_records_dirty_range_and_produces_safe_checkpoint() {
    let payload = make_payload(32_768);
    let cfg = PureDownloadConfig {
        max_connections: 1,
        buffer_size: 8192,
        ..Default::default()
    };

    let packed = PackedTaskMeta::new("https://example.test/ioerr.bin".parse().unwrap());
    let engine = DownloadEngine::new(
        cfg,
        packed,
        OutputTarget::File(PathBuf::from("/out/ioerr.bin")),
    );
    let mut sim = SimRuntime::new(
        8192,
        65536,
        standard_range_handler(payload, "\"v1\"", HttpVersion::Http11, 8192, true),
    );
    sim.fail_write_on_batch = Some(2);

    let failure = sim
        .run_to_completion(engine)
        .expect_err("写盘失败必须返回 TaskFailure::Inited");
    let cp = failure.checkpoint().expect("已初始化阶段失败必须携带断点");
    assert!(
        cp.downloaded_offset < 32_768,
        "写盘失败绝不能虚报 100% 完成，实际 offset={}",
        cp.downloaded_offset
    );
}

#[test]
fn sim_external_cancel_before_and_after_init() {
    // 1. 握手期间取消 -> Uninited
    {
        let mut engine = DownloadEngine::new(
            PureDownloadConfig::default(),
            PackedTaskMeta::new("https://example.test/cancel.bin".parse().unwrap()),
            OutputTarget::File(PathBuf::from("/out/c1.bin")),
        );
        let effs = engine.start();
        assert!(!effs.is_empty());
        assert_eq!(engine.phase(), EnginePhase::Handshaking);

        let cancel_effs = engine.handle_event(Event::Cancel);
        assert!(cancel_effs.iter().any(|e| matches!(e, Effect::Net(NetEffect::CancelRequest { .. }))));
        assert!(cancel_effs.iter().any(|e| matches!(e, Effect::Net(NetEffect::ShutdownSessions))));
        let fail = engine.into_outcome().unwrap().unwrap_err();
        assert!(matches!(fail, PureTaskFailure::Uninited(_)));
        assert_eq!(fail.pure_error(), &PureError::TaskCancelled);
    }

    // 2. 下载进行中取消 -> Inited + 安全断点 + 清理流/句柄/文件
    {
        let payload = make_payload(65_536);
        let cfg = PureDownloadConfig {
            max_connections: 2,
            min_segment_size: 8192,
            ..Default::default()
        };
        let mut engine = DownloadEngine::new(
            cfg,
            PackedTaskMeta::new("https://example.test/cancel2.bin".parse().unwrap()),
            OutputTarget::File(PathBuf::from("/out/c2.bin")),
        );
        let mut sim = SimRuntime::new(
            8192,
            65536,
            standard_range_handler(payload, "\"c2\"", HttpVersion::Http2, 4096, true),
        );
        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }

        let mut cancelled = false;
        while !engine.is_terminal() {
            if !cancelled && matches!(engine.phase(), EnginePhase::Sniffing | EnginePhase::RunningMulti) {
                cancelled = true;
                engine.handle_event_into(Event::Cancel, &mut effects);
                for eff in effects.drain(..) {
                    sim.execute_effect(eff, &mut events);
                }
                continue;
            }
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert!(cancelled);
        assert!(sim.open_files.is_empty());
        assert!(sim.chunks.is_empty());
        assert!(sim.active_timers.is_empty());
        let fail = engine.into_outcome().unwrap().unwrap_err();
        assert!(matches!(fail, PureTaskFailure::Inited(_)));
        assert_eq!(fail.pure_error(), &PureError::TaskCancelled);
        assert_eq!(fail.output_path(), Some(Path::new("/out/c2.bin")));
        assert_eq!(fail.working_path(), None);
        // 取消时尚未刷盘确认的区间已登记为脏区间，绝不虚报 100% 完成
        let cp = fail.checkpoint().unwrap();
        assert!(
            cp.downloaded_offset < 65_536,
            "取消后绝不得虚报完整下载，实际 downloaded_offset={}",
            cp.downloaded_offset
        );
    }
}

#[test]
fn sim_watchdog_read_timer_rearms_on_activity_and_times_out_when_stalled() {
    // 1. 定长单流：收到首块后看门狗到期 -> 按需续期不报错；随后无新块再次到期 -> 判定读超时
    {
        let payload = make_payload(16_384);
        let cfg = PureDownloadConfig {
            max_connections: 1,
            buffer_size: 4096,
            read_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let mut engine = DownloadEngine::new(
            cfg,
            PackedTaskMeta::new("https://example.test/wd_fixed.bin".parse().unwrap()),
            OutputTarget::File(PathBuf::from("/out/wd_fixed.bin")),
        );
        let mut sim = SimRuntime::new(
            8192,
            65536,
            standard_range_handler(payload, "\"wd1\"", HttpVersion::Http2, 4096, true),
        );
        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }

        // 推进直到首个 4KB 块被接收确认，且已发出第 2 次 ReadChunk
        while engine.progress().is_none_or(|p| p.downloaded_bytes < 4096) {
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert_eq!(sim.read_timer_starts, 1, "首块期间不应重建读超时定时器");
        assert_eq!(sim.read_timer_cancels, 0);

        // 扣留后续网络读事件，触发第 1 次看门狗到期：因窗口内有活跃数据，应续期而不超时
        events.clear();
        let first_tid = *sim
            .active_timers
            .iter()
            .find(|(_, k)| matches!(k, TimerKind::ReadTimeout(_)))
            .map(|(id, _)| id)
            .expect("应存在活跃读超时定时器");
        sim.active_timers.remove(&first_tid);
        engine.handle_event_into(Event::Timer(TimerEvent::Fired { timer_id: first_tid }), &mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
        assert_eq!(engine.phase(), EnginePhase::RunningSingle);
        assert_eq!(sim.read_timer_starts, 2, "有活跃数据时看门狗应按需续期一次");

        // 再次无新数据触发第 2 次看门狗到期 -> 真正超时失败并完整清理
        let second_tid = *sim
            .active_timers
            .iter()
            .find(|(_, k)| matches!(k, TimerKind::ReadTimeout(_)))
            .map(|(id, _)| id)
            .expect("应存在续期后的读超时定时器");
        sim.active_timers.remove(&second_tid);
        events.push_back(Event::Timer(TimerEvent::Fired {
            timer_id: second_tid,
        }));
        while !engine.is_terminal() {
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert!(sim.active_timers.is_empty());
        assert!(sim.open_files.is_empty());
        let fail = engine.into_outcome().unwrap().unwrap_err();
        assert_eq!(
            fail.pure_error(),
            &PureError::Timeout {
                stage: TimeoutStage::FixedBody,
            }
        );
    }

    // 2. 未知长度流：同样验证看门狗续期与停滞超时，以及非 Reading 态零克隆
    {
        let payload = make_payload(16_384);
        let p_clone = payload.clone();
        let cfg = PureDownloadConfig {
            buffer_size: 4096,
            read_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let mut engine = DownloadEngine::new(
            cfg,
            PackedTaskMeta::new("https://example.test/wd_eof.bin".parse().unwrap()),
            OutputTarget::File(PathBuf::from("/out/wd_eof.bin")),
        );
        let mut sim = SimRuntime::new(8192, 65536, move |_req, next_sid| {
            *next_sid += 1;
            let sid = StreamId(*next_sid);
            Ok((
                ResponseHeadEvent::new(HttpVersion::Http2, 200, sid, true),
                Some(SimStream {
                    data: p_clone.clone(),
                    pos: 0,
                    chunk_step: 4096,
                    fail_after_bytes: None,
                    read_so_far: 0,
                }),
            ))
        });

        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
        while engine.progress().is_none_or(|p| p.downloaded_bytes < 4096) {
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert_eq!(sim.read_timer_starts, 1);

        events.clear();
        let t1 = *sim
            .active_timers
            .iter()
            .find(|(_, k)| matches!(k, TimerKind::ReadTimeout(_)))
            .map(|(id, _)| id)
            .unwrap();
        sim.active_timers.remove(&t1);
        engine.handle_event_into(Event::Timer(TimerEvent::Fired { timer_id: t1 }), &mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
        assert_eq!(engine.phase(), EnginePhase::RunningUnknownLength);
        assert_eq!(sim.read_timer_starts, 2);

        let t2 = *sim
            .active_timers
            .iter()
            .find(|(_, k)| matches!(k, TimerKind::ReadTimeout(_)))
            .map(|(id, _)| id)
            .unwrap();
        sim.active_timers.remove(&t2);
        events.push_back(Event::Timer(TimerEvent::Fired { timer_id: t2 }));
        while !engine.is_terminal() {
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert!(sim.active_timers.is_empty());
        assert!(sim.open_files.is_empty());
        let fail = engine.into_outcome().unwrap().unwrap_err();
        assert_eq!(
            fail.pure_error(),
            &PureError::Timeout {
                stage: TimeoutStage::EofBody,
            }
        );
    }
}

#[test]
fn sim_backpressure_does_not_renew_read_timer_forever() {
    // 1. 定长单流在 PushingWrite 期间触发 read_timer -> 清空定时器，不得无限续期
    {
        let payload = make_payload(16_384);
        let cfg = PureDownloadConfig {
            max_connections: 1,
            buffer_size: 4096,
            read_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let mut engine = DownloadEngine::new(
            cfg,
            PackedTaskMeta::new("https://example.test/bp_wd.bin".parse().unwrap()),
            OutputTarget::File(PathBuf::from("/out/bp_wd.bin")),
        );
        // 紧缩全局软上限至 4KB，确保推入首块即触发背压并停留在 PushingWrite
        let mut sim = SimRuntime::new(
            4096,
            4096,
            standard_range_handler(payload, "\"bp\"", HttpVersion::Http2, 4096, true),
        );
        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }

        // 推进直到首个 ChunkId 被推入并触发 PushChunk（进入 PushingWrite）
        while !sim.active_timers.values().any(|k| matches!(k, TimerKind::ReadTimeout(_))) {
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        // 手动只推进网络 StreamChunk，暂扣 ChunkAccepted 以停留在 PushingWrite
        let chunk_ev = loop {
            let ev = events.pop_front().expect("event");
            if matches!(ev, Event::Net(NetEvent::StreamChunk { .. })) {
                break ev;
            }
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        };
        engine.handle_event_into(chunk_ev, &mut effects);
        let push_effs = std::mem::take(&mut effects);
        assert!(push_effs.iter().any(|e| matches!(e, Effect::Write(WriteEffect::PushChunk { .. }))));
        // 此时处于 PushingWrite，触发 read_timer -> 必须撤除而不重新 Start
        let tid = *sim
            .active_timers
            .iter()
            .find(|(_, k)| matches!(k, TimerKind::ReadTimeout(_)))
            .map(|(id, _)| id)
            .expect("read_timer exists");
        sim.active_timers.remove(&tid);
        let starts_before = sim.read_timer_starts;
        engine.handle_event_into(Event::Timer(TimerEvent::Fired { timer_id: tid }), &mut effects);
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Timer(TimerEffect::Start { .. }))),
            "PushingWrite 背压期间绝不得无限续期读超时定时器"
        );
        assert_eq!(sim.read_timer_starts, starts_before);
    }

    // 2. 未知长度流在 PushingWrite 期间触发 read_timer -> 同样不得无限续期
    {
        let payload = make_payload(16_384);
        let cfg = PureDownloadConfig {
            buffer_size: 4096,
            read_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let mut engine = DownloadEngine::new(
            cfg,
            PackedTaskMeta::new("https://example.test/bp_wd_eof.bin".parse().unwrap()),
            OutputTarget::File(PathBuf::from("/out/bp_wd_eof.bin")),
        );
        let p_clone = payload.clone();
        let mut sim = SimRuntime::new(4096, 4096, move |_req, next_sid| {
            *next_sid += 1;
            let sid = StreamId(*next_sid);
            Ok((
                ResponseHeadEvent::new(HttpVersion::Http2, 200, sid, true),
                Some(SimStream {
                    data: p_clone.clone(),
                    pos: 0,
                    chunk_step: 4096,
                    fail_after_bytes: None,
                    read_so_far: 0,
                }),
            ))
        });
        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
        let chunk_ev = loop {
            let ev = events.pop_front().expect("event");
            if matches!(ev, Event::Net(NetEvent::StreamChunk { .. })) {
                break ev;
            }
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        };
        engine.handle_event_into(chunk_ev, &mut effects);
        assert!(effects.iter().any(|e| matches!(e, Effect::Write(WriteEffect::PushChunk { .. }))));
        effects.clear();
        let tid = *sim
            .active_timers
            .iter()
            .find(|(_, k)| matches!(k, TimerKind::ReadTimeout(_)))
            .map(|(id, _)| id)
            .expect("read_timer exists");
        sim.active_timers.remove(&tid);
        engine.handle_event_into(Event::Timer(TimerEvent::Fired { timer_id: tid }), &mut effects);
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Timer(TimerEffect::Start { .. }))),
            "未知长度流 PushingWrite 背压期间绝不得无限续期读超时定时器"
        );
    }
}

#[test]
fn sim_multi_first_err_immediately_cancels_sibling_workers() {
    let payload = make_payload(65_536);
    let path = PathBuf::from("/out/cancel_sib.bin");

    // 3 个离散空洞，首个挂起兄弟请求返回致命 403 -> worker 0 与另一挂起兄弟请求必须被立即取消
    let holes = vec![(0u64, 16384u64), (16384, 32768), (32768, 65536)];
    let packed = PackedTaskMeta::new("https://example.test/sib.bin".parse().unwrap())
        .with_resume(0, Some("\"s1\"".into()), None, Some(65_536))
        .with_unfinished_ranges(holes);

    let cfg = PureDownloadConfig {
        max_connections: 3,
        min_segment_size: 4096,
        max_retries: 2,
        ..Default::default()
    };
    let mut engine = DownloadEngine::new(cfg, packed, OutputTarget::File(path.clone()));

    let p_clone = payload.clone();
    let mut sim = SimRuntime::new(8192, 65536, move |req, next_sid| {
        *next_sid += 1;
        let sid = StreamId(*next_sid);
        let (s, e) = parse_range(req.range_header.as_deref().unwrap(), p_clone.len());
        let slice = p_clone[s..=e].to_vec();
        let cl = slice.len().to_string();
        let cr = format!("bytes {s}-{e}/{}", p_clone.len());
        Ok((
            ResponseHeadEvent::from_pairs(
                HttpVersion::Http2,
                206,
                sid,
                false,
                [
                    (b"Content-Length".as_slice(), cl.as_bytes()),
                    (b"Content-Range".as_slice(), cr.as_bytes()),
                    (b"ETag".as_slice(), b"\"s1\"".as_slice()),
                ],
            ),
            Some(SimStream {
                data: slice,
                pos: 0,
                chunk_step: 4096,
                fail_after_bytes: None,
                read_so_far: 0,
            }),
        ))
    });
    sim.fs.insert(path.clone(), payload);
    // 扣留后续拨号请求（worker 1 与 worker 2 保持在 Dialing 挂起态）
    sim.hold_requests_after_first = true;

    let mut events = VecDeque::new();
    let mut effects = Vec::new();
    engine.start_into(&mut effects);
    for eff in effects.drain(..) {
        sim.execute_effect(eff, &mut events);
    }

    // 推进直到进入 RunningMulti 且已发出 worker 1/2 的挂起请求
    while engine.phase() != EnginePhase::RunningMulti {
        let ev = events.pop_front().expect("event");
        engine.handle_event_into(ev, &mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
    }
    assert!(sim.held_requests.len() >= 2, "兄弟 worker 应处于挂起 Dialing 态");

    // 让第一个兄弟请求收到致命 403 -> 另一挂起兄弟请求与 worker 0 必须立即被取消并进入 Failing
    let (fatal_req_id, _) = sim.held_requests.pop_front().unwrap();
    engine.handle_event_into(
        Event::Net(NetEvent::HopResponse {
            req_id: fatal_req_id,
            result: Ok(ResponseHeadEvent::new(HttpVersion::Http2, 403, StreamId(999), false)),
        }),
        &mut effects,
    );
    assert_eq!(engine.phase(), EnginePhase::Failing, "first_err 后应立即取消兄弟并切入 Failing");
    assert!(
        effects.iter().any(|e| matches!(e, Effect::Net(NetEffect::CancelRequest { .. }))),
        "必须立即发射 CancelRequest 取消挂起的兄弟 worker"
    );
    for eff in effects.drain(..) {
        sim.execute_effect(eff, &mut events);
    }
    while !engine.is_terminal() {
        let ev = events.pop_front().expect("event");
        engine.handle_event_into(ev, &mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
    }
    assert!(sim.held_requests.is_empty(), "所有挂起兄弟请求必须已取消清空");
    assert!(sim.active_timers.is_empty());
    assert!(sim.open_files.is_empty());
    let fail = engine.into_outcome().unwrap().unwrap_err();
    assert!(matches!(fail, PureTaskFailure::Inited(_)));
}

#[test]
fn sim_setting_file_len_error_and_cancel_wait_for_file_closed() {
    let payload = make_payload(16_384);
    let out_path = PathBuf::from("/out/setlen.bin");
    let part_path = part_file_path(&out_path);

    // 1. SetFileLen 返回 IO 错误 -> 必须先 CloseFile 并等待 FileClosed 后才进入 Failed
    {
        let cfg = PureDownloadConfig {
            use_part_file: true,
            ..Default::default()
        };
        let mut engine = DownloadEngine::new(
            cfg,
            PackedTaskMeta::new("https://example.test/setlen.bin".parse().unwrap()),
            OutputTarget::File(out_path.clone()),
        );
        let mut sim = SimRuntime::new(
            8192,
            65536,
            standard_range_handler(payload.clone(), "\"sl1\"", HttpVersion::Http2, 4096, true),
        );
        sim.fail_set_file_len = true;

        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }

        let mut saw_failing_waiting_close = false;
        while !engine.is_terminal() {
            let ev = events.pop_front().expect("event");
            let was_file_len_set = matches!(ev, Event::Fs(FsEvent::FileLenSet { .. }));
            engine.handle_event_into(ev, &mut effects);
            if was_file_len_set {
                assert_eq!(
                    engine.phase(),
                    EnginePhase::Failing,
                    "SetFileLen 失败后必须先切入 Failing 等待 FileClosed，不得跳过关闭直接 Failed"
                );
                assert!(
                    effects
                        .iter()
                        .any(|e| matches!(e, Effect::Fs(FsEffect::CloseFile { .. }))),
                    "SetFileLen 失败后必须发射 CloseFile"
                );
                assert!(
                    !effects
                        .iter()
                        .any(|e| matches!(e, Effect::Net(NetEffect::ShutdownSessions))),
                    "未收到 FileClosed 前不得提前发射 ShutdownSessions"
                );
                saw_failing_waiting_close = true;
            }
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert!(saw_failing_waiting_close);
        assert!(sim.open_files.is_empty());
        assert!(sim.sessions_shutdown);
        let fail = engine.into_outcome().unwrap().unwrap_err();
        assert!(matches!(fail, PureTaskFailure::Inited(_)));
        assert_eq!(fail.output_path(), Some(out_path.as_path()));
        assert_eq!(fail.working_path(), Some(part_path.as_path()));
    }

    // 2. SettingFileLen 期间收到外部 Cancel -> 同样必须先等待 FileClosed，不泄漏打开句柄
    {
        let cfg = PureDownloadConfig {
            use_part_file: true,
            ..Default::default()
        };
        let mut engine = DownloadEngine::new(
            cfg,
            PackedTaskMeta::new("https://example.test/setlen_cancel.bin".parse().unwrap()),
            OutputTarget::File(out_path.clone()),
        );
        let mut sim = SimRuntime::new(
            8192,
            65536,
            standard_range_handler(payload, "\"sl2\"", HttpVersion::Http2, 4096, true),
        );

        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }

        // 推进直到 FileOpened 被消费（刚发射 SetFileLen 并停留在 SettingFileLen 子步骤）
        loop {
            let ev = events.pop_front().expect("event");
            let is_opened = matches!(ev, Event::Fs(FsEvent::FileOpened { .. }));
            engine.handle_event_into(ev, &mut effects);
            if is_opened {
                assert!(
                    effects
                        .iter()
                        .any(|e| matches!(e, Effect::Fs(FsEffect::SetFileLen { .. })))
                );
                // 暂扣 SetFileLen 执行，立即注入外部 Cancel
                effects.clear();
                break;
            }
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert_eq!(sim.open_files.len(), 1);

        engine.handle_event_into(Event::Cancel, &mut effects);
        assert_eq!(engine.phase(), EnginePhase::Failing);
        assert!(!engine.is_terminal(), "SettingFileLen 取消后必须等待 FileClosed");
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Fs(FsEffect::CloseFile { .. })))
        );
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
        while !engine.is_terminal() {
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert!(sim.open_files.is_empty());
        assert!(sim.sessions_shutdown);
        let fail = engine.into_outcome().unwrap().unwrap_err();
        assert_eq!(fail.pure_error(), &PureError::TaskCancelled);
        assert_eq!(fail.output_path(), Some(out_path.as_path()));
        assert_eq!(fail.working_path(), Some(part_path.as_path()));
    }
}

#[test]
fn sim_direct_io_disabled_propagates_to_writer_open_handle() {
    let payload = make_payload(32_768);
    let cfg = PureDownloadConfig {
        max_connections: 2,
        buffer_size: 8192,
        min_segment_size: 8192,
        ..Default::default()
    };
    let engine = DownloadEngine::new(
        cfg,
        PackedTaskMeta::new("https://example.test/nodirect.bin".parse().unwrap()),
        OutputTarget::File(PathBuf::from("/out/nodirect.bin")),
    );
    let mut sim = SimRuntime::new(
        8192,
        65536,
        standard_range_handler(payload.clone(), "\"nd\"", HttpVersion::Http2, 4096, true),
    );
    sim.allow_direct_io_on_open = false;

    let report = sim.run_to_completion(engine).expect("关闭 Direct I/O 仍应正常下载");
    assert_eq!(report.total_bytes, payload.len() as u64);
    assert!(!sim.open_handle_direct_io_flags.is_empty());
    assert!(
        sim.open_handle_direct_io_flags.iter().all(|&flag| !flag),
        "FsEvent::FileOpened 的 direct_io_enabled=false 必须无损透传到所有 WriteEffect::OpenHandle"
    );
    assert_eq!(
        sim.submitted_direct_io_batches, 0,
        "direct_io_enabled=false 时不得提交 prefer_direct_io=true 批次"
    );
}

#[test]
fn sim_redirect_error_in_multi_worker_is_fatal_without_retry() {
    let payload = make_payload(32_768);
    let path = PathBuf::from("/out/redir_fatal.bin");
    let holes = vec![(0u64, 16_384u64), (16_384, 32_768)];
    let packed = PackedTaskMeta::new("https://example.test/rf.bin".parse().unwrap())
        .with_resume(0, Some("\"rf\"".into()), None, Some(32_768))
        .with_unfinished_ranges(holes);
    let cfg = PureDownloadConfig {
        max_connections: 2,
        max_retries: 5,
        retry_initial_backoff: Duration::from_millis(10),
        ..Default::default()
    };
    let engine = DownloadEngine::new(cfg, packed, OutputTarget::File(path.clone()));

    let p_clone = payload.clone();
    let second_hole_requests = Rc::new(Cell::new(0usize));
    let req_counter = Rc::clone(&second_hole_requests);
    let mut sim = SimRuntime::new(8192, 65536, move |req, next_sid| {
        *next_sid += 1;
        let sid = StreamId(*next_sid);
        let (s, e) = parse_range(req.range_header.as_deref().unwrap(), p_clone.len());
        if s == 16_384 {
            req_counter.set(req_counter.get() + 1);
            // 返回缺少 Location 的 302 -> RedirectError::MissingLocation（Fatal，不得重试）
            return Ok((ResponseHeadEvent::new(HttpVersion::Http2, 302, sid, false), None));
        }
        let slice = p_clone[s..=e].to_vec();
        let cl = slice.len().to_string();
        let cr = format!("bytes {s}-{e}/{}", p_clone.len());
        Ok((
            ResponseHeadEvent::from_pairs(
                HttpVersion::Http2,
                206,
                sid,
                false,
                [
                    (b"Content-Length".as_slice(), cl.as_bytes()),
                    (b"Content-Range".as_slice(), cr.as_bytes()),
                    (b"ETag".as_slice(), b"\"rf\"".as_slice()),
                ],
            ),
            Some(SimStream {
                data: slice,
                pos: 0,
                chunk_step: 4096,
                fail_after_bytes: None,
                read_so_far: 0,
            }),
        ))
    });
    sim.fs.insert(path, payload);

    let fail = sim
        .run_to_completion(engine)
        .expect_err("缺少 Location 的重定向必须致命失败");
    assert_eq!(
        fail.pure_error(),
        &PureError::from(RedirectError::MissingLocation)
    );
    assert_eq!(
        second_hole_requests.get(),
        1,
        "RedirectError 属于 Fatal，不得触发重试"
    );
    assert!(
        sim.non_fatal_errors.is_empty(),
        "RedirectError 属于 Fatal，不得记为非致命错误"
    );
}

#[test]
fn sim_fixed_stream_zero_len_chunk_never_silently_completes() {
    let payload = make_payload(16_384);
    let out_path = PathBuf::from("/out/zero_chunk.bin");
    let cfg = PureDownloadConfig {
        max_connections: 1,
        buffer_size: 4096,
        max_retries: 0,
        ..Default::default()
    };
    let mut engine = DownloadEngine::new(
        cfg,
        PackedTaskMeta::new("https://example.test/zero_chunk.bin".parse().unwrap()),
        OutputTarget::File(out_path.clone()),
    );
    let mut sim = SimRuntime::new(
        4096,
        65536,
        standard_range_handler(payload, "\"zc\"", HttpVersion::Http2, 4096, true),
    );

    let mut events = VecDeque::new();
    let mut effects = Vec::new();
    engine.start_into(&mut effects);
    for eff in effects.drain(..) {
        sim.execute_effect(eff, &mut events);
    }

    // 推进直到收到第一块 4096 字节并确认接收，紧接着对下一次 ReadChunk 注入 len == 0 的空块
    let mut injected_empty = false;
    while !engine.is_terminal() {
        let ev = events.pop_front().expect("event");
        engine.handle_event_into(ev, &mut effects);
        for eff in effects.drain(..) {
            if !injected_empty
                && let Effect::Net(NetEffect::ReadChunk { stream_id, .. }) = &eff
                && sim.chunks.is_empty()
                && engine
                    .progress()
                    .is_some_and(|p| p.downloaded_bytes == 4096)
            {
                injected_empty = true;
                sim.next_chunk_id += 1;
                let cid = ChunkId(sim.next_chunk_id);
                sim.chunks.insert(cid, Vec::new());
                events.push_back(Event::Net(NetEvent::StreamChunk {
                    stream_id: *stream_id,
                    chunk: ChunkMeta::exact(cid, 0),
                }));
                continue;
            }
            sim.execute_effect(eff, &mut events);
        }
    }

    assert!(injected_empty);
    assert!(sim.chunks.is_empty(), "零长度块必须被立即回收");
    assert!(sim.open_files.is_empty());
    assert!(sim.sessions_shutdown);
    let fail = engine
        .into_outcome()
        .unwrap()
        .expect_err("定长流 remain > 0 收到空块绝不可虚报 Completed");
    assert_eq!(
        fail.pure_error(),
        &PureError::UnexpectedEof {
            expected: 16_384,
            actual: 4096,
        }
    );
    let cp = fail.checkpoint().expect("应携带可续传断点");
    assert_eq!(cp.downloaded_offset, 4096);
}

#[test]
fn sim_in_flight_writer_drains_before_sync_and_close_on_multi_failure_and_cancel() {
    // 场景 1：多流下载时，流 1 已有在途写盘批次挂起，流 2 命中致命错误 ->
    // 必须严格等待流 1 的 HandleClosed 到达后，才允许发射 SyncFile -> CloseFile
    {
        let payload = make_payload(32_768);
        let out_path = PathBuf::from("/out/drain_multi.bin");
        let holes = vec![(0u64, 16_384u64), (16_384, 32_768)];
        let packed = PackedTaskMeta::new("https://example.test/dm.bin".parse().unwrap())
            .with_resume(0, Some("\"dm\"".into()), None, Some(32_768))
            .with_unfinished_ranges(holes);
        let cfg = PureDownloadConfig {
            max_connections: 2,
            buffer_size: 4096,
            suggest_flush_size: 4096,
            max_retries: 0,
            ..Default::default()
        };
        let mut engine = DownloadEngine::new(cfg, packed, OutputTarget::File(out_path.clone()));

        let p_clone = payload.clone();
        let mut sim = SimRuntime::new(4096, 65536, move |req, next_sid| {
            *next_sid += 1;
            let sid = StreamId(*next_sid);
            let (s, e) = parse_range(req.range_header.as_deref().unwrap(), p_clone.len());
            if s == 16_384 {
                // 延迟后由测试主动放行返回致命 403
                return Ok((ResponseHeadEvent::new(HttpVersion::Http2, 403, sid, false), None));
            }
            let slice = p_clone[s..=e].to_vec();
            let cl = slice.len().to_string();
            let cr = format!("bytes {s}-{e}/{}", p_clone.len());
            Ok((
                ResponseHeadEvent::from_pairs(
                    HttpVersion::Http2,
                    206,
                    sid,
                    false,
                    [
                        (b"Content-Length".as_slice(), cl.as_bytes()),
                        (b"Content-Range".as_slice(), cr.as_bytes()),
                        (b"ETag".as_slice(), b"\"dm\"".as_slice()),
                    ],
                ),
                Some(SimStream {
                    data: slice,
                    pos: 0,
                    chunk_step: 4096,
                    fail_after_bytes: None,
                    read_so_far: 0,
                }),
            ))
        });
        sim.fs.insert(out_path, payload);
        sim.hold_requests_after_first = true;
        sim.hold_write_batches = true;

        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }

        // 推进直到流 1 产生首个挂起中的 SubmitBatch（在途写盘未完成）
        while sim.held_write_batches.is_empty() {
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert_eq!(sim.held_write_batches.len(), 1);
        assert!(sim.writer.scheduler().has_in_flight());

        // 此时放行流 2 的 403 致命失败 -> 引擎发射 AbortAndClose 给流 1，但绝不能在 HandleClosed 前发 SyncFile/CloseFile
        let (req2, sim_req2) = sim.held_requests.pop_front().expect("held worker2 req");
        sim.dispatch_request(req2, &sim_req2, &mut events);
        while let Some(ev) = events.pop_front() {
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                assert!(
                    !matches!(
                        eff,
                        Effect::Fs(FsEffect::SyncFile { .. } | FsEffect::CloseFile { .. })
                    ),
                    "在途写入批次尚未完成（未收到 HandleClosed）前绝不允许 SyncFile 或 CloseFile"
                );
                sim.execute_effect(eff, &mut events);
            }
        }
        assert_eq!(engine.phase(), EnginePhase::Failing);
        assert!(!engine.is_terminal());
        assert_eq!(sim.open_files.len(), 1, "排空在途写盘期间文件句柄必须保持打开");

        // 现在完成挂起的在途写盘批次 -> WriterBridge 发射 HandleClosed -> 引擎才发射 SyncFile -> CloseFile -> Failed
        sim.flush_held_write_batches(&mut events);
        while !engine.is_terminal() {
            let ev = events.pop_front().expect("drain event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert!(sim.open_files.is_empty());
        assert!(sim.chunks.is_empty());
        assert!(sim.sessions_shutdown);
        assert_eq!(sim.writer.scheduler().handle_count(), 0);
        let fail = engine.into_outcome().unwrap().unwrap_err();
        assert!(matches!(fail, PureTaskFailure::Inited(_)));
    }

    // 场景 2：未知长度流已进入 ClosingWriter（在途刷盘中）时收到 Cancel -> 必须先等 HandleClosed 再 SyncFile -> CloseFile
    {
        let payload = make_payload(8192);
        let out_path = PathBuf::from("/out/drain_unknown.bin");
        let cfg = PureDownloadConfig {
            max_connections: 1,
            buffer_size: 4096,
            suggest_flush_size: 4096,
            ..Default::default()
        };
        let mut engine = DownloadEngine::new(
            cfg,
            PackedTaskMeta::new("https://example.test/du.bin".parse().unwrap()),
            OutputTarget::File(out_path),
        );
        let p_clone = payload.clone();
        let mut sim = SimRuntime::new(4096, 65536, move |_req, next_sid| {
            *next_sid += 1;
            let sid = StreamId(*next_sid);
            Ok((
                ResponseHeadEvent::new(HttpVersion::Http2, 200, sid, false),
                Some(SimStream {
                    data: p_clone.clone(),
                    pos: 0,
                    chunk_step: 4096,
                    fail_after_bytes: None,
                    read_so_far: 0,
                }),
            ))
        });
        sim.hold_write_batches = true;

        let mut events = VecDeque::new();
        let mut effects = Vec::new();
        engine.start_into(&mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }

        // 推进直到 EOF 触发 FlushAndClose（进入 UnknownRunSub::ClosingWriter），且在途批次仍挂起
        let mut saw_flush_and_close = false;
        while !saw_flush_and_close {
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                if matches!(eff, Effect::Write(WriteEffect::FlushAndClose { .. })) {
                    saw_flush_and_close = true;
                }
                sim.execute_effect(eff, &mut events);
            }
        }
        assert_eq!(engine.phase(), EnginePhase::RunningUnknownLength);
        assert!(!sim.held_write_batches.is_empty());

        // 注入 Cancel：不得在 HandleClosed 前发 SyncFile/CloseFile
        engine.handle_event_into(Event::Cancel, &mut effects);
        for eff in effects.drain(..) {
            assert!(!matches!(
                eff,
                Effect::Fs(FsEffect::SyncFile { .. } | FsEffect::CloseFile { .. })
            ));
            sim.execute_effect(eff, &mut events);
        }
        assert_eq!(engine.phase(), EnginePhase::Failing);
        assert_eq!(sim.open_files.len(), 1);

        sim.flush_held_write_batches(&mut events);
        while !engine.is_terminal() {
            let ev = events.pop_front().expect("event");
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        }
        assert!(sim.open_files.is_empty());
        assert!(sim.chunks.is_empty());
        assert!(sim.sessions_shutdown);
        assert_eq!(sim.writer.scheduler().handle_count(), 0);
        let fail = engine.into_outcome().unwrap().unwrap_err();
        assert_eq!(fail.pure_error(), &PureError::TaskCancelled);
    }
}

#[test]
fn sim_hop_options_propagate_user_agent_http_version_and_h2_limit() {
    let payload = make_payload(32_768);
    let cfg = PureDownloadConfig {
        max_connections: 2,
        buffer_size: 4096,
        min_segment_size: 8192,
        user_agent: Some("custom-agent/2.0".to_string()),
        http_version: HttpVersionPref::Http2,
        h2_max_tcp_connections: Some(0), // 应规范化为 Some(1)
        ..Default::default()
    };
    let engine = DownloadEngine::new(
        cfg,
        PackedTaskMeta::new("https://example.test/opts.bin".parse().unwrap()),
        OutputTarget::File(PathBuf::from("/out/opts.bin")),
    );
    assert_eq!(engine.config().user_agent(), Some("custom-agent/2.0"));
    assert_eq!(engine.config().http_version(), HttpVersionPref::Http2);
    assert_eq!(engine.config().h2_max_tcp_connections(), Some(1));

    let mut sim = SimRuntime::new(
        4096,
        65536,
        standard_range_handler(payload, "\"opt\"", HttpVersion::Http2, 4096, true),
    );
    let report = sim.run_to_completion(engine).expect("下载应成功");
    assert_eq!(report.total_bytes, 32_768);
    assert!(sim.seen_hop_options.len() >= 2, "应包含握手与嗅探/分段多跳请求");
    for opts in &sim.seen_hop_options {
        assert_eq!(opts.user_agent.as_deref(), Some("custom-agent/2.0"));
        assert_eq!(opts.http_version, HttpVersionPref::Http2);
        assert_eq!(opts.h2_max_tcp_connections, Some(1));
    }
}

#[test]
fn sim_p0_2_sniff_shrink_at_exact_probe_start_survives_trailing_stream0_error() {
    let payload = make_payload(65_536);
    let cfg = PureDownloadConfig {
        max_connections: 4,
        buffer_size: 8192,
        min_segment_size: 8192,
        ..Default::default()
    };
    let packed = PackedTaskMeta::new("https://example.test/exact_p1.bin".parse().unwrap());
    let mut engine = DownloadEngine::new(
        cfg,
        packed,
        OutputTarget::File(PathBuf::from("/out/exact_p1.bin")),
    );
    let mut sim = SimRuntime::new(
        8192,
        65536,
        standard_range_handler(payload.clone(), "\"ep1\"", HttpVersion::Http2, 8192, true),
    );
    // 扣留嗅探探测响应，等流 0 恰好推进到 probe_start (16384) 后放行，并令流 0 紧接着在尾读处断流
    sim.hold_requests_after_first = true;

    let mut events = VecDeque::new();
    let mut effects = Vec::new();
    engine.start_into(&mut effects);
    for eff in effects.drain(..) {
        sim.execute_effect(eff, &mut events);
    }

    let mut injected = false;
    while !engine.is_terminal() {
        if !injected
            && engine.phase() == EnginePhase::Sniffing
            && engine.progress().is_some_and(|p| p.downloaded_bytes == 16_384)
        {
            // 流 0 已恰好读到 probe_start (16384)，让流 0 的下一次读报错，并先放行嗅探探测响应
            if let Some(st0) = sim.streams.get_mut(&StreamId(1)) {
                st0.fail_after_bytes = Some(st0.read_so_far);
            }
            // 清空已提前排队但尚未投递的流 0 读块事件（如有），确保放行嗅探后再收到流 0 尾包错误
            let had_stream0_chunk = events
                .iter()
                .any(|e| matches!(e, Event::Net(NetEvent::StreamChunk { stream_id: StreamId(1), .. })));
            if !had_stream0_chunk {
                sim.hold_requests_after_first = false;
                while let Some((rid, req)) = sim.held_requests.pop_front() {
                    sim.dispatch_request(rid, &req, &mut events);
                }
                // 主动投递一条流 0 尾包断流错误，验证 shrink_end 使 remaining==0 后不误杀整任务
                events.push_back(Event::Net(NetEvent::StreamError {
                    stream_id: StreamId(1),
                    error: PureError::Transport(crate::pure::error::PureTransportError::H2(
                        "rst after probe_start".into(),
                    )),
                }));
                injected = true;
            }
        }
        let ev = events.pop_front().expect("event");
        engine.handle_event_into(ev, &mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
    }

    assert!(injected);
    let report = engine
        .into_outcome()
        .unwrap()
        .expect("流 0 在 p1 == probe_start 缩减后尾读断流不应误杀整任务");
    assert_eq!(report.total_bytes, payload.len() as u64);
    assert_eq!(sim.fs.get(Path::new("/out/exact_p1.bin")).unwrap(), &payload);
}

#[test]
fn sim_p0_5_sync_file_failure_clears_stale_holes_and_sets_unknown_file_size() {
    // 1. 带空洞续传在 SyncFile 失败时，必须清空过期 unfinished_ranges 并保守回退 downloaded_offset
    {
        let payload = make_payload(32_768);
        let path = PathBuf::from("/out/sync_holes.bin");
        let holes = vec![(0u64, 8192u64), (16_384, 24_576)];
        let packed = PackedTaskMeta::new("https://example.test/sh.bin".parse().unwrap())
            .with_resume(0, Some("\"sh\"".into()), None, Some(32_768))
            .with_unfinished_ranges(holes);
        let engine = DownloadEngine::new(
            PureDownloadConfig::default(),
            packed,
            OutputTarget::File(path.clone()),
        );
        let mut sim = SimRuntime::new(
            8192,
            65536,
            standard_range_handler(payload.clone(), "\"sh\"", HttpVersion::Http2, 8192, true),
        );
        sim.fs.insert(path, payload);
        sim.fail_sync_file = true;

        let fail = sim
            .run_to_completion(engine)
            .expect_err("SyncFile 失败应返回 Inited 错误");
        let cp = fail.checkpoint().expect("应携带断点");
        assert!(
            cp.unfinished_ranges.is_empty(),
            "SyncFile 失败时不得把旧空洞原样吐回"
        );
        assert_eq!(cp.downloaded_offset, 0);
        assert_eq!(cp.file_size, Some(32_768));
    }

    // 2. 未知长度流在 SyncFile 失败时，应同步写入 file_size 与 downloaded_offset
    {
        let payload = make_payload(12_345);
        let p_clone = payload.clone();
        let engine = DownloadEngine::new(
            PureDownloadConfig::default(),
            PackedTaskMeta::new("https://example.test/sync_unk.bin".parse().unwrap()),
            OutputTarget::File(PathBuf::from("/out/sync_unk.bin")),
        );
        let mut sim = SimRuntime::new(8192, 65536, move |_req, next_sid| {
            *next_sid += 1;
            let sid = StreamId(*next_sid);
            Ok((
                ResponseHeadEvent::new(HttpVersion::Http2, 200, sid, true),
                Some(SimStream {
                    data: p_clone.clone(),
                    pos: 0,
                    chunk_step: 4096,
                    fail_after_bytes: None,
                    read_so_far: 0,
                }),
            ))
        });
        sim.fail_sync_file = true;

        let fail = sim
            .run_to_completion(engine)
            .expect_err("未知长度流 SyncFile 失败应返回 Inited 错误");
        let cp = fail.checkpoint().expect("应携带断点");
        assert_eq!(cp.file_size, Some(12_345));
        assert_eq!(cp.downloaded_offset, 12_345);
        assert!(cp.unfinished_ranges.is_empty());
    }
}

#[test]
fn sim_p0_8_late_file_opened_after_cancel_emits_close_file() {
    let payload = make_payload(16_384);
    let mut engine = DownloadEngine::new(
        PureDownloadConfig::default(),
        PackedTaskMeta::new("https://example.test/open_cancel.bin".parse().unwrap()),
        OutputTarget::File(PathBuf::from("/out/open_cancel.bin")),
    );
    let mut sim = SimRuntime::new(
        8192,
        65536,
        standard_range_handler(payload, "\"oc\"", HttpVersion::Http2, 4096, true),
    );
    let mut events = VecDeque::new();
    let mut effects = Vec::new();
    engine.start_into(&mut effects);
    for eff in effects.drain(..) {
        sim.execute_effect(eff, &mut events);
    }

    // 推进直到发射 FsEffect::OpenFile，截留 OpenFile 后立即发送 Cancel
    let open_op = loop {
        let ev = events.pop_front().expect("event");
        engine.handle_event_into(ev, &mut effects);
        let mut found = None;
        for eff in effects.drain(..) {
            if let Effect::Fs(FsEffect::OpenFile { op_id, .. }) = eff {
                found = Some(op_id);
            } else {
                sim.execute_effect(eff, &mut events);
            }
        }
        if let Some(op_id) = found {
            break op_id;
        }
    };

    assert!(engine.try_handle_event_into(Event::Cancel, &mut effects));
    assert!(engine.is_terminal());
    effects.clear();

    // 模拟已取消后迟到的 FileOpened(Ok) 事件 -> 引擎必须发射 CloseFile 防止句柄泄漏
    let consumed = engine.try_handle_event_into(
        Event::Fs(FsEvent::FileOpened {
            op_id: open_op,
            result: Ok(OpenedFile {
                file_id: FileId(77),
                direct_io_enabled: true,
            }),
        }),
        &mut effects,
    );
    assert!(!consumed);
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::Fs(FsEffect::CloseFile {
                file_id: FileId(77),
                ..
            })
        )),
        "取消后迟到的 FileOpened(Ok) 必须触发 CloseFile，实际 effects={effects:?}"
    );
}

#[test]
fn sim_p1_6_cancel_preserves_flushed_watermark_and_only_dirties_unflushed_tail() {
    let payload = make_payload(65_536);
    let cfg = PureDownloadConfig {
        max_connections: 1,
        buffer_size: 4096,
        suggest_flush_size: 8192,
        ..Default::default()
    };
    let mut engine = DownloadEngine::new(
        cfg,
        PackedTaskMeta::new("https://example.test/watermark.bin".parse().unwrap()),
        OutputTarget::File(PathBuf::from("/out/watermark.bin")),
    );
    let mut sim = SimRuntime::new(
        8192,
        65536,
        standard_range_handler(payload, "\"wm\"", HttpVersion::Http2, 4096, true),
    );
    let mut events = VecDeque::new();
    let mut effects = Vec::new();
    engine.start_into(&mut effects);
    for eff in effects.drain(..) {
        sim.execute_effect(eff, &mut events);
    }

    // 推进直到已提交 20480 字节（前 16384 字节已落盘触发 FlushedUpTo，后 4096 字节尚在缓冲中未刷盘）
    while engine.progress().is_none_or(|p| p.downloaded_bytes < 20_480) {
        let ev = events.pop_front().expect("event");
        engine.handle_event_into(ev, &mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
    }
    // 消费已排队的 FlushedUpTo 事件
    while let Some(ev) = events.front() {
        if matches!(ev, Event::Write(_)) {
            let ev = events.pop_front().unwrap();
            engine.handle_event_into(ev, &mut effects);
            for eff in effects.drain(..) {
                sim.execute_effect(eff, &mut events);
            }
        } else {
            break;
        }
    }

    engine.handle_event_into(Event::Cancel, &mut effects);
    for eff in effects.drain(..) {
        sim.execute_effect(eff, &mut events);
    }
    while !engine.is_terminal() {
        let ev = events.pop_front().expect("event");
        engine.handle_event_into(ev, &mut effects);
        for eff in effects.drain(..) {
            sim.execute_effect(eff, &mut events);
        }
    }
    let fail = engine.into_outcome().unwrap().unwrap_err();
    let cp = fail.checkpoint().expect("取消后应返回断点");
    assert_eq!(
        cp.downloaded_offset, 16_384,
        "已落盘的 16KB 水位必须保留，不应回退到 0"
    );
    assert!(cp.unfinished_ranges.is_empty());
}
