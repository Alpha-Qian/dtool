//! 基于 [`crate::pure::DownloadEngine`] 的 `compio` 异步运行时适配层。
//!
//! 将纯 Sans-I/O 下载引擎发射的五类统一副作用（`Fs` / `Net` / `Write` / `Timer` / `Hook`）
//! 接入底层 `compio` 完成式异步 I/O、`transport::client_session`（H1 / H2 / H3）与
//! `write_client` 集中式向量化落盘协程（零 `spawn`、零 `dyn Future`、零跨 `.await` `UnsafeCell` 借用）。

mod io_ops;
mod net_ops;
mod stream_io;
mod write_ops;

use std::cell::{RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use crate::download::client::ClientInner;
use crate::download::error::DownloadError;
use crate::download::interface::{DownloadProgress, ErrorHook, ProgressHook};
use crate::download::result::{DownloadReport, TaskFailure, TaskUninitedError};
use crate::page_alloc::io_vector::WriteBuf;
use crate::pure::config::PureDownloadConfig;
use crate::pure::effect::{
    ChunkMeta, Effect, Event, FsEffect, FsEvent, HookEffect, NetEffect, NetEvent, OpId, OpenedFile,
    RequestId, ResponseHeadEvent, StreamId, TimerEffect, TimerEvent, TimerId, WriteEffect,
    WriteEvent,
};
use crate::pure::engine::DownloadEngine;
use crate::pure::error::{PureError, PureIoError, PureTransportError};
use crate::transport::client_session::{
    DriverChannel, ExchangeBody, TaskSessions, run_protocol_drivers,
};
use crate::transport::cookie_interface::CookieJar;
use crate::transport::interface::{DNS, TransportProvider};
use crate::transport::tls::TlsConfig;
use crate::utils::future::JoinWithCleanup;
use crate::write_client::handle_client::{PushHint, WriteHandleGuard};

#[cfg(feature = "cli")]
pub(crate) use crate::pure::resume::part_file_path;

use io_ops::{FsAsyncOutcome, FsAsyncReq, TaskFileTable, rename_part_to_target, run_fs_op};
use net_ops::{HopCompletion, HopSharedCtx, SessionPageReclaimGuard, run_hop_op};
use stream_io::{ActiveStream, ReadChunkOutcome, run_read_op};
use write_ops::{ChunkStore, WriteAsyncReq, WriteHandleTable, WriteOpKey, run_write_op};

/// 目标文件输出位置配置。
#[derive(Debug, Clone)]
pub enum OutputTarget {
    /// 写入到指定精确文件路径
    File(PathBuf),
    /// 写入到指定目录，文件名由响应 `Content-Disposition` 或最终 URL 自动推导
    Dir(PathBuf),
}

/// 顶层单任务下载入口：在单任务作用域内使用 [`JoinWithCleanup`] 并发驱动协议驱动协程与纯引擎事件循环（零 `spawn`）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_download_task<C, D, T, E, P>(
    client: &ClientInner<C, D, T>,
    error_hook: &RefCell<E>,
    progress_hook: &RefCell<P>,
    pure_config: PureDownloadConfig,
    tls_config: TlsConfig,
    packed: crate::transport::header_praser::PackedTaskMeta,
    output_target: OutputTarget,
) -> Result<DownloadReport, TaskFailure>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    let dns_cache = UnsafeCell::new(Vec::new());
    let sessions = UnsafeCell::new(TaskSessions::new());
    let drivers = UnsafeCell::new(DriverChannel::new());
    let _reclaim_guard = SessionPageReclaimGuard {
        sessions: &sessions,
        mem_pool: &client.mem_pool,
    };

    let engine = DownloadEngine::new(pure_config, packed, output_target.into());

    JoinWithCleanup::new(
        run_protocol_drivers(&drivers),
        Box::pin(execute_pure_engine_task(
            client,
            error_hook,
            progress_hook,
            &dns_cache,
            &sessions,
            &drivers,
            tls_config,
            engine,
        )),
        || {
            // SAFETY: 任务完成、报错或被外部取消时，单线程同步通知所有 H2/H3 会话与驱动协程退出。
            unsafe {
                (&mut *sessions.get()).shutdown_all();
                (&mut *drivers.get()).request_shutdown();
            }
        },
    )
    .await
}

/// 零 `dyn Future` 的静态分发并发在途异步操作集合（支持按强类型 ID 即时取消）。
struct PendingOps<FFs, FHop, FRead, FWrite, FTimer> {
    fs: Vec<(OpId, Pin<Box<FFs>>)>,
    hops: Vec<(RequestId, Pin<Box<FHop>>)>,
    reads: Vec<(StreamId, Pin<Box<FRead>>)>,
    writes: Vec<(WriteOpKey, Pin<Box<FWrite>>)>,
    timers: Vec<(TimerId, Pin<Box<FTimer>>)>,
}

impl<FFs, FHop, FRead, FWrite, FTimer> PendingOps<FFs, FHop, FRead, FWrite, FTimer> {
    fn new() -> Self {
        Self {
            fs: Vec::new(),
            hops: Vec::new(),
            reads: Vec::new(),
            writes: Vec::new(),
            timers: Vec::new(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.fs.is_empty()
            && self.hops.is_empty()
            && self.reads.is_empty()
            && self.writes.is_empty()
            && self.timers.is_empty()
    }

    #[inline(never)]
    fn push_fs(&mut self, id: OpId, fut: FFs) {
        self.fs.push((id, Box::pin(fut)));
    }

    #[inline(never)]
    fn push_hop(&mut self, id: RequestId, fut: FHop) {
        self.hops.push((id, Box::pin(fut)));
    }

    #[inline(never)]
    fn push_read(&mut self, id: StreamId, fut: FRead) {
        self.reads.push((id, Box::pin(fut)));
    }

    #[inline(never)]
    fn push_write(&mut self, key: WriteOpKey, fut: FWrite) {
        self.writes.push((key, Box::pin(fut)));
    }

    #[inline(never)]
    fn push_timer(&mut self, id: TimerId, fut: FTimer) {
        self.timers.push((id, Box::pin(fut)));
    }

    fn cancel_hop(&mut self, id: RequestId) {
        if let Some(pos) = self.hops.iter().position(|(k, _)| *k == id) {
            self.hops.swap_remove(pos);
        }
    }

    fn cancel_read(&mut self, id: StreamId) {
        if let Some(pos) = self.reads.iter().position(|(k, _)| *k == id) {
            self.reads.swap_remove(pos);
        }
    }

    fn cancel_write_push(&mut self, key: WriteOpKey) {
        if let Some(pos) = self.writes.iter().position(|(k, _)| *k == key) {
            self.writes.swap_remove(pos);
        }
    }

    fn has_write(&self, key: WriteOpKey) -> bool {
        self.writes.iter().any(|(k, _)| *k == key)
    }

    fn cancel_timer(&mut self, id: TimerId) {
        if let Some(pos) = self.timers.iter().position(|(k, _)| *k == id) {
            self.timers.swap_remove(pos);
        }
    }
}

/// 单轮轮询收集到的已完成异步操作载荷（按 `Fs -> Write -> Read -> Hop -> Timer` 优先级归并，
/// 避免真实 I/O 与同 tick 竞态超时定时器同时就绪时误判超时）。
struct CompletedBatch<'a, H1St: compio::io::AsyncRead> {
    fs: Vec<FsAsyncOutcome>,
    writes: Vec<WriteEvent>,
    reads: Vec<(StreamId, ActiveStream<'a, H1St>, ReadChunkOutcome)>,
    hops: Vec<HopCompletion<H1St>>,
    timers: Vec<TimerId>,
}

impl<'a, H1St: compio::io::AsyncRead> CompletedBatch<'a, H1St> {
    fn new() -> Self {
        Self {
            fs: Vec::new(),
            writes: Vec::new(),
            reads: Vec::new(),
            hops: Vec::new(),
            timers: Vec::new(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.fs.is_empty()
            && self.writes.is_empty()
            && self.reads.is_empty()
            && self.hops.is_empty()
            && self.timers.is_empty()
    }
}

fn poll_vec<K, F, Out>(
    list: &mut Vec<(K, Pin<Box<F>>)>,
    cx: &mut Context<'_>,
    out: &mut Vec<Out>,
) where
    F: Future<Output = Out>,
{
    let mut i = 0;
    while i < list.len() {
        match list[i].1.as_mut().poll(cx) {
            Poll::Ready(val) => {
                let _ = list.swap_remove(i);
                out.push(val);
            }
            Poll::Pending => {
                i += 1;
            }
        }
    }
}

async fn run_timer_op(timer_id: TimerId, duration: Duration) -> TimerId {
    compio::time::sleep(duration).await;
    timer_id
}

/// 在单任务作用域内将 [`DownloadEngine`] 的全部副作用驱动至终态。
#[allow(clippy::too_many_arguments)]
async fn execute_pure_engine_task<C, D, T, E, P>(
    client: &ClientInner<C, D, T>,
    error_hook: &RefCell<E>,
    progress_hook: &RefCell<P>,
    dns_cache: &UnsafeCell<crate::transport::client_session::DnsCache>,
    sessions: &UnsafeCell<TaskSessions<T::H1Stream>>,
    drivers: &UnsafeCell<DriverChannel<T::H2Read, T::H2Write>>,
    tls_config: TlsConfig,
    mut engine: DownloadEngine,
) -> Result<DownloadReport, TaskFailure>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    let buf_size = engine.config().buffer_size();
    let h3_idle_timeout_ms = engine
        .config()
        .read_timeout()
        .or(engine.config().connect_timeout())
        .map_or(30_000, |d| (d.as_millis() as u64).max(5_000));

    let hop_ctx = HopSharedCtx {
        client,
        error_hook,
        dns_cache,
        sessions,
        drivers,
        tls_config: &tls_config,
        buffer_size: buf_size,
        h3_idle_timeout_ms,
    };

    let placeholder_uri: http::Uri = http::Uri::from_static("http://127.0.0.1/");
    let mut files = TaskFileTable::new(&client.task_client, placeholder_uri);
    let mut chunks = ChunkStore::new(&client.mem_pool);
    let mut handles = WriteHandleTable::new();
    let mut streams: Vec<(StreamId, ActiveStream<'_, T::H1Stream>)> = Vec::new();
    let mut next_stream_id = 0u64;

    let mut pending = PendingOps::new();
    let mut effects: Vec<Effect> = Vec::new();
    let mut events: VecDeque<Event> = VecDeque::new();
    let mut completed: CompletedBatch<'_, T::H1Stream> = CompletedBatch::new();
    let mut last_progress: Option<DownloadProgress> = None;

    // 1. 启动引擎并派发首批副作用
    engine.start_into(&mut effects);

    loop {
        // 2. 派发所有引擎产出的副作用（同步效应立即执行并可能产生同步事件，异步效应压入 pending）
        for eff in effects.drain(..) {
            match eff {
                Effect::Fs(fs_eff) => match fs_eff {
                    FsEffect::StatFile { op_id, path } => {
                        let file_size = std::fs::metadata(&path).ok().map(|m| m.len());
                        events.push_back(Event::Fs(FsEvent::StatResult { op_id, file_size }));
                    }
                    FsEffect::CreateDirAll { op_id, path } => {
                        let result = std::fs::create_dir_all(&path).map_err(PureIoError::from);
                        events.push_back(Event::Fs(FsEvent::DirCreated { op_id, result }));
                    }
                    FsEffect::OpenFile {
                        op_id,
                        path,
                        truncate,
                        try_direct_io,
                    } => {
                        pending.push_fs(
                            op_id,
                            run_fs_op(FsAsyncReq::OpenFile {
                                op_id,
                                path,
                                truncate,
                                try_direct_io,
                            }),
                        );
                    }
                    FsEffect::SetFileLen {
                        op_id,
                        file_id,
                        len,
                    } => {
                        if let Some(file) = files.clone_file(file_id) {
                            pending.push_fs(
                                op_id,
                                run_fs_op(FsAsyncReq::SetFileLen { op_id, file, len }),
                            );
                        } else {
                            events.push_back(Event::Fs(FsEvent::FileLenSet {
                                op_id,
                                result: Err(PureIoError::new(
                                    std::io::ErrorKind::NotFound,
                                    "目标文件句柄不存在",
                                )),
                            }));
                        }
                    }
                    FsEffect::SyncFile { op_id, file_id } => {
                        if let Some(file) = files.clone_file(file_id) {
                            pending.push_fs(
                                op_id,
                                run_fs_op(FsAsyncReq::SyncFile { op_id, file }),
                            );
                        } else {
                            events.push_back(Event::Fs(FsEvent::FileSynced {
                                op_id,
                                result: Ok(()),
                            }));
                        }
                    }
                    FsEffect::CloseFile { op_id, file_id } => {
                        files.close(file_id);
                        events.push_back(Event::Fs(FsEvent::FileClosed { op_id }));
                    }
                    FsEffect::RenameFile(rename) => {
                        let result = rename_part_to_target(&rename.from, &rename.to)
                            .map_err(PureIoError::from);
                        events.push_back(Event::Fs(FsEvent::FileRenamed {
                            op_id: rename.op_id,
                            result,
                        }));
                    }
                },
                Effect::Net(net_eff) => match net_eff {
                    NetEffect::SendHop(hop) => {
                        let req_id = hop.req_id;
                        pending.push_hop(req_id, run_hop_op(hop_ctx, hop));
                    }
                    NetEffect::CancelRequest { req_id } => {
                        pending.cancel_hop(req_id);
                    }
                    NetEffect::StoreCookies(sc) => {
                        // SAFETY: 单线程同步写入外部 CookieJar，块结束立即释放借用。
                        let jar = unsafe { &mut *client.cookie_jar.get() };
                        for raw in &sc.set_cookies {
                            let _ = jar.set_cookie(&sc.url, raw);
                        }
                    }
                    NetEffect::ReadChunk {
                        stream_id,
                        max_bytes,
                        is_exact_tail,
                        mode,
                    } => {
                        if let Some(pos) = streams.iter().position(|(sid, _)| *sid == stream_id) {
                            let (_, stream) = streams.swap_remove(pos);
                            pending.push_read(
                                stream_id,
                                run_read_op(
                                    stream_id,
                                    stream,
                                    max_bytes,
                                    is_exact_tail,
                                    mode,
                                    buf_size,
                                ),
                            );
                        } else {
                            events.push_back(Event::Net(NetEvent::StreamError {
                                stream_id,
                                error: PureError::Transport(PureTransportError::H1(
                                    "目标响应体流不存在".to_string(),
                                )),
                            }));
                        }
                    }
                    NetEffect::DiscardStream { stream_id } => {
                        pending.cancel_read(stream_id);
                        if let Some(pos) = streams.iter().position(|(sid, _)| *sid == stream_id) {
                            let _ = streams.swap_remove(pos);
                        }
                    }
                    NetEffect::ReturnIdleH1 { stream_id } => {
                        pending.cancel_read(stream_id);
                        if let Some(pos) = streams.iter().position(|(sid, _)| *sid == stream_id) {
                            let (_, stream) = streams.swap_remove(pos);
                            if let Some((origin, h1)) = stream.into_idle_h1() {
                                // SAFETY: 单线程同步归还完好空闲的 HTTP/1.1 Keep-Alive 流。
                                unsafe { (&mut *sessions.get()).put_idle_h1(origin, h1) };
                            }
                        }
                    }
                    NetEffect::ShutdownSessions => {
                        // SAFETY: 单线程同步通知所有 H2/H3 会话与后台驱动退出。
                        unsafe {
                            (&mut *sessions.get()).shutdown_all();
                            (&mut *drivers.get()).request_shutdown();
                        }
                    }
                },
                Effect::Write(write_eff) => match write_eff {
                    WriteEffect::OpenHandle {
                        handle_id,
                        file_id,
                        start_offset,
                        ..
                    } => {
                        if let Some(task_id) = files.task_id(file_id) {
                            let guard = WriteHandleGuard::new(
                                &client.writer,
                                &client.task_client,
                                &client.mem_pool,
                                task_id,
                                start_offset,
                            );
                            handles.insert(handle_id, guard);
                        }
                    }
                    WriteEffect::PushChunk {
                        handle_id,
                        chunk_id,
                        accept_len,
                    } => {
                        let Some(mut buf) = chunks.take(chunk_id) else {
                            events.push_back(Event::Write(WriteEvent::ChunkAccepted {
                                handle_id,
                                chunk_id,
                                result: Err(PureIoError::new(
                                    std::io::ErrorKind::InvalidInput,
                                    "写入块令牌不存在",
                                )),
                            }));
                            continue;
                        };
                        match &mut buf {
                            WriteBuf::Aligned(p) => p.truncate(accept_len),
                            WriteBuf::Vec(v) => v.truncate(accept_len),
                        }
                        let Some(guard) = handles.get(handle_id) else {
                            // SAFETY: 句柄不存在时归还缓冲避免泄漏。
                            unsafe { (&mut *client.mem_pool.get()).recycle_write_buf(buf) };
                            events.push_back(Event::Write(WriteEvent::ChunkAccepted {
                                handle_id,
                                chunk_id,
                                result: Err(PureIoError::new(
                                    std::io::ErrorKind::BrokenPipe,
                                    "写入句柄已关闭或不存在",
                                )),
                            }));
                            continue;
                        };
                        let handle_index = guard.index();
                        match guard.push_buf_sync(buf) {
                            Ok(PushHint::Continue) => {
                                events.push_back(Event::Write(WriteEvent::ChunkAccepted {
                                    handle_id,
                                    chunk_id,
                                    result: Ok(()),
                                }));
                            }
                            Ok(PushHint::Yield) => {
                                pending.push_write(
                                    WriteOpKey::Push(handle_id),
                                    run_write_op(WriteAsyncReq::Yield {
                                        handle_id,
                                        chunk_id,
                                    }),
                                );
                            }
                            Ok(PushHint::Backpressure) => {
                                pending.push_write(
                                    WriteOpKey::Push(handle_id),
                                    run_write_op(WriteAsyncReq::Backpressure {
                                        handle_id,
                                        chunk_id,
                                        writer: &client.writer,
                                        mem_pool: &client.mem_pool,
                                        handle_index,
                                    }),
                                );
                            }
                            Err(io_err) => {
                                events.push_back(Event::Write(WriteEvent::ChunkAccepted {
                                    handle_id,
                                    chunk_id,
                                    result: Err(PureIoError::from(io_err)),
                                }));
                            }
                        }
                    }
                    WriteEffect::RecycleChunk { chunk_id } => {
                        chunks.recycle(chunk_id);
                    }
                    WriteEffect::FlushAndClose { handle_id } => {
                        pending.cancel_write_push(WriteOpKey::Push(handle_id));
                        if let Some(guard) = handles.take(handle_id) {
                            pending.push_write(
                                WriteOpKey::Close(handle_id),
                                run_write_op(WriteAsyncReq::FlushAndClose { handle_id, guard }),
                            );
                        } else if !pending.has_write(WriteOpKey::Close(handle_id)) {
                            events.push_back(Event::Write(WriteEvent::HandleClosed {
                                handle_id,
                                result: Ok(()),
                            }));
                        }
                    }
                    WriteEffect::AbortAndClose { handle_id } => {
                        pending.cancel_write_push(WriteOpKey::Push(handle_id));
                        if let Some(guard) = handles.take(handle_id) {
                            pending.push_write(
                                WriteOpKey::Close(handle_id),
                                run_write_op(WriteAsyncReq::AbortAndClose { handle_id, guard }),
                            );
                        } else if !pending.has_write(WriteOpKey::Close(handle_id)) {
                            events.push_back(Event::Write(WriteEvent::HandleClosed {
                                handle_id,
                                result: Ok(()),
                            }));
                        }
                    }
                },
                Effect::Timer(timer_eff) => match timer_eff {
                    TimerEffect::Start {
                        timer_id, duration, ..
                    } => {
                        pending.push_timer(timer_id, run_timer_op(timer_id, duration));
                    }
                    TimerEffect::Cancel { timer_id } => {
                        pending.cancel_timer(timer_id);
                    }
                },
                Effect::Hook(HookEffect::RecordNonFatalError(pure_err)) => {
                    error_hook
                        .borrow_mut()
                        .record_inner_error(DownloadError::from(*pure_err));
                }
            }
        }

        // 3. 若进度有推进则通知外部 ProgressHook（拉取式转推式，保证单调非递减）
        if let Some(cur) = engine.progress()
            && last_progress != Some(cur)
        {
            last_progress = Some(cur);
            progress_hook.borrow_mut().on_progress(cur);
        }

        // 4. 终态退出
        if engine.is_terminal() {
            break;
        }

        // 5. 优先同步喂回已就绪事件
        if let Some(ev) = events.pop_front() {
            engine.handle_event_into(ev, &mut effects);
            continue;
        }

        // 6. 所有同步事件已消费，若无任何在途异步操作则防御退出避免死锁
        if pending.is_empty() {
            debug_assert!(false, "DownloadEngine 未达终态但无任何在途异步操作");
            return Err(TaskUninitedError::from(DownloadError::TaskCancelled).into());
        }

        // 7. 单次全量轮询所有在途异步操作（保证新提交的 compio I/O 立即入队且无饥饿）
        std::future::poll_fn(|cx| {
            poll_vec(&mut pending.fs, cx, &mut completed.fs);
            poll_vec(&mut pending.writes, cx, &mut completed.writes);
            poll_vec(&mut pending.reads, cx, &mut completed.reads);
            poll_vec(&mut pending.hops, cx, &mut completed.hops);
            poll_vec(&mut pending.timers, cx, &mut completed.timers);
            if completed.is_empty() {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;

        // 8. 按 Fs -> Write -> Read -> Hop -> Timer 顺序将完成结果翻译回纯引擎 Event
        for fs_out in completed.fs.drain(..) {
            match fs_out {
                FsAsyncOutcome::Opened { op_id, result } => {
                    let ev_res = result.map(|(file, direct_file)| {
                        let direct_io_enabled = direct_file.is_some();
                        let file_id = files.register(file, direct_file);
                        OpenedFile {
                            file_id,
                            direct_io_enabled,
                        }
                    });
                    events.push_back(Event::Fs(FsEvent::FileOpened {
                        op_id,
                        result: ev_res,
                    }));
                }
                FsAsyncOutcome::LenSet { op_id, result } => {
                    events.push_back(Event::Fs(FsEvent::FileLenSet { op_id, result }));
                }
                FsAsyncOutcome::Synced { op_id, result } => {
                    events.push_back(Event::Fs(FsEvent::FileSynced { op_id, result }));
                }
            }
        }

        for write_ev in completed.writes.drain(..) {
            events.push_back(Event::Write(write_ev));
        }

        for (stream_id, stream, outcome) in completed.reads.drain(..) {
            streams.push((stream_id, stream));
            match outcome {
                ReadChunkOutcome::Chunk {
                    buf,
                    wire_len,
                    tail,
                } => {
                    let len = buf.len();
                    let chunk_id = chunks.insert(buf);
                    events.push_back(Event::Net(NetEvent::StreamChunk {
                        stream_id,
                        chunk: ChunkMeta {
                            id: chunk_id,
                            len,
                            wire_len,
                            tail,
                        },
                    }));
                }
                ReadChunkOutcome::Eof(tail) => {
                    events.push_back(Event::Net(NetEvent::StreamEof { stream_id, tail }));
                }
                ReadChunkOutcome::Error(error) => {
                    events.push_back(Event::Net(NetEvent::StreamError { stream_id, error }));
                }
            }
        }

        for (req_id, res) in completed.hops.drain(..) {
            let hop_ev = match res {
                Ok((head, body)) => {
                    next_stream_id += 1;
                    let stream_id = StreamId(next_stream_id);
                    let connection_close = match &body {
                        ExchangeBody::H1 {
                            connection_close, ..
                        } => *connection_close,
                        ExchangeBody::H2(_) | ExchangeBody::H3(_) => false,
                    };
                    let active = ActiveStream::from_exchange_body(body, &client.mem_pool);
                    match ResponseHeadEvent::try_from_pairs(
                        head.version,
                        head.status,
                        stream_id,
                        connection_close,
                        head.headers
                            .iter()
                            .map(|(k, v)| (k.as_bytes(), v.as_slice())),
                    ) {
                        Ok(head_ev) => {
                            streams.push((stream_id, active));
                            Ok(head_ev)
                        }
                        Err(_) => {
                            drop(active);
                            Err(PureError::Transport(PureTransportError::HeadTooLarge))
                        }
                    }
                }
                Err(dl_err) => Err(PureError::from(&dl_err)),
            };
            events.push_back(Event::Net(NetEvent::HopResponse {
                req_id,
                result: hop_ev,
            }));
        }

        for timer_id in completed.timers.drain(..) {
            events.push_back(Event::Timer(TimerEvent::Fired { timer_id }));
        }
    }

    match engine.into_outcome() {
        Ok(Ok(report)) => Ok(report),
        Ok(Err(pure_failure)) => Err(TaskFailure::from(pure_failure)),
        Err(_) => Err(TaskUninitedError::from(DownloadError::TaskCancelled).into()),
    }
}
