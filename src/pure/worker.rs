//! 定长分段工作协程的 Sans-I/O 扁平状态机（[`Worker`] / [`WorkerState`]）。
//!
//! 负责单个并发分段工作者的完整生命周期：
//! - 消费已握手或新拨号的 Range 响应体流（支持 H1 / H2 / H3 统一块接口）；
//! - 维护非 4KB 对齐起点的首块补齐、区间推进截断、集中写入背压等待、写盘失败脏区间登记；
//! - 精确判定 HTTP/1.1 Keep-Alive 复用不变量；
//! - 瞬断指数退避重试（含 `ExistingDirect` 切入多流后的平滑重试能力）；
//! - 完成当前分段后优先认领 `pending_ranges` 空洞，其次执行 4KB 对齐动态二分窃取。

use std::collections::VecDeque;
use std::time::Duration;

use crate::download::interface::DownloadProgress;
use crate::download::result::ConnectionMode;
use crate::pure::config::PureDownloadConfig;
use crate::pure::effect::{
    ChunkId, ChunkMeta, Effect, Event, FileId, HookEffect, IdGen, NetEffect, NetEvent, RequestId,
    ResponseHeadEvent, StreamId, StreamReadMode, TimerEffect, TimerEvent, TimerId, TimerKind,
    WorkerId, WriteEffect, WriteEvent, WriteHandleId,
};
use crate::pure::error::{PureError, PureIoError};
use crate::pure::range_table::{RangeKey, RangeTable};
use crate::pure::redirect::{RedirectMachine, RedirectStep};
use crate::pure::retry::{ErrorClass, classify_error, compute_retry_backoff};
use crate::pure::schedule::first_align_remain;
use crate::transport::header_praser::{DefaultHeaderStrategy, HeaderStrategy};
use crate::transport::interface::HttpVersion;

// ───────────────────────── 单任务纯区间协作状态 ─────────────────────────

/// 同一任务内所有并发分段工作状态机共享的纯数据容器。
#[derive(Debug, Clone)]
pub struct TaskRangeStore {
    /// 当前正在下载中的活跃区间集合（100% 活跃区间，供二分窃取与进度推进）
    pub ranges: RangeTable,
    /// 超出并发上限暂存的未认领半开区间 `[start, end)`
    pub pending_ranges: VecDeque<(u64, u64)>,
    /// 写盘或刷盘失败的脏区间 `[start, end)`，汇总失败断点时并入未完成区间
    pub dirty_ranges: Vec<(u64, u64)>,
    pub mode: ConnectionMode,
    /// 是否已切入多流分段（决定分段完成后是否参与动态二分窃取）
    pub multi_enabled: bool,
    /// 任一工作者遇致命/不可恢复错误时置位，促使其他工作者立即中止
    pub aborted: bool,
    /// 累计已确认提交的字节数（含续传起始已落盘字节）
    pub downloaded_bytes: u64,
    /// 文件已知总大小
    pub total_bytes: Option<u64>,
    /// 当前活跃读取中的连接数
    pub active_connections: usize,
}

impl TaskRangeStore {
    /// 创建任务区间协作容器。
    pub fn new(initial_downloaded: u64, total_bytes: Option<u64>) -> Self {
        Self {
            ranges: RangeTable::new(),
            pending_ranges: VecDeque::new(),
            dirty_ranges: Vec::new(),
            mode: ConnectionMode::SingleConnect,
            multi_enabled: false,
            aborted: false,
            downloaded_bytes: initial_downloaded,
            total_bytes,
            active_connections: 0,
        }
    }

    /// 登记写盘失败的脏区间。
    pub fn record_dirty_range(&mut self, start: u64, end: u64) {
        if start < end {
            self.dirty_ranges.push((start, end));
        }
    }

    /// 累加进度并生成实时进度快照。
    #[inline]
    pub fn advance_progress(&mut self, delta: u64) -> DownloadProgress {
        self.downloaded_bytes = self.downloaded_bytes.saturating_add(delta);
        self.progress()
    }

    /// 零副作用查询当前下载进度快照。
    #[inline]
    pub const fn progress(&self) -> DownloadProgress {
        DownloadProgress {
            downloaded_bytes: self.downloaded_bytes,
            total_bytes: self.total_bytes,
            active_connections: self.active_connections,
        }
    }
}

// ───────────────────────── 工作者启动模式与重试策略 ─────────────────────────

/// 单个分段工作状态机的重试语义策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerRetryPolicy {
    /// 首流直连：单流模式不重连；一旦已切入多流则允许按多流策略从 0 次起重试
    DirectFirstStream,
    /// 已握手分段流（如嗅探流或空洞首流）：首次断流后从第 0 次重试起拨号续传
    ResetFromZero,
    /// 正在第 `attempt` 次拨号尝试中（记录本次拨号区间终点 `dial_end`）
    InAttempt { attempt: usize, dial_end: u64 },
}

/// 分段工作状态机的启动参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerInit {
    /// 首流直接消费已握手响应体
    ExistingDirect {
        range_key: RangeKey,
        start_pos: u64,
        requested_len: u64,
        stream_id: StreamId,
        version: HttpVersion,
        connection_close: bool,
    },
    /// 在已握手分段流上运行（支持断流退避重试）
    ExistingWithRetry {
        range_key: RangeKey,
        initial_start: u64,
        requested_len: u64,
        stream_id: StreamId,
        version: HttpVersion,
        connection_close: bool,
    },
    /// 新建/复用 Range 请求拉取指定活跃区间
    DialRange { range_key: RangeKey },
    /// 无初始区间，直接进入动态窃取循环
    StealOnly,
}

// ───────────────────────── 扁平工作者结构体与状态枚举 ─────────────────────────

/// 正在流式读取单个响应体的共享上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveStreamCtx {
    pub range_key: RangeKey,
    pub start_pos: u64,
    pub requested_len: u64,
    pub stream_id: StreamId,
    pub version: HttpVersion,
    pub connection_close: bool,
    pub handle_id: WriteHandleId,
    pub retry_policy: WorkerRetryPolicy,
    pub first_align_remain: usize,
    pub wire_body_bytes: u64,
    pub committed_bytes: u64,
    pub advanced_bytes: u64,
    pub has_trailing_bytes: bool,
    /// 看门狗读超时定时器（流期间单次启动、仅在窗口到期且有读取活跃时按需续期）
    pub read_timer: Option<TimerId>,
    /// 当前读超时窗口内是否收到过有效数据块
    pub read_activity: bool,
}

impl ActiveStreamCtx {
    /// 纯函数判定该流在写盘全部成功后是否满足 HTTP/1.1 Keep-Alive 复用不变量。
    pub const fn can_reuse_h1_keep_alive(&self, pending_err_none: bool) -> bool {
        matches!(self.version, HttpVersion::Http11)
            && pending_err_none
            && !self.connection_close
            && !self.has_trailing_bytes
            && self.committed_bytes == self.requested_len
            && self.wire_body_bytes == self.requested_len
    }
}

/// 单个分段工作者的状态标签枚举（扁平值存储，零 `Box<S>`、零 `PhantomData`）。
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum WorkerState {
    Reading {
        ctx: ActiveStreamCtx,
    },
    PushingWrite {
        ctx: ActiveStreamCtx,
        pending_chunk: ChunkId,
        accepted: u64,
        range_finished: bool,
    },
    ClosingWriter {
        range_key: RangeKey,
        start_pos: u64,
        advanced_bytes: u64,
        handle_id: WriteHandleId,
        retry_policy: WorkerRetryPolicy,
        pending_err: Option<PureError>,
        /// 若该流满足 H1 Keep-Alive 候选条件，则推迟到 `HandleClosed` 成功后再归还连接池
        h1_keep_alive_stream: Option<StreamId>,
    },
    Backoff {
        range_key: RangeKey,
        attempt: usize,
        timer_id: TimerId,
    },
    Dialing {
        range_key: RangeKey,
        attempt: usize,
        dial_start: u64,
        dial_end: u64,
        redirect: RedirectMachine,
    },
    Done,
    Failed(PureError),
}

/// 扁平化单分段工作者状态机。
#[derive(Debug, Clone)]
pub struct Worker {
    pub id: WorkerId,
    pub state: WorkerState,
}

/// 工作者推进所需的只读/可变环境引用。
pub struct WorkerEnv<'a> {
    pub config: &'a PureDownloadConfig,
    pub strategy: &'a DefaultHeaderStrategy,
    pub file_id: FileId,
    pub store: &'a mut TaskRangeStore,
    pub ids: &'a mut IdGen,
}

impl Worker {
    /// 启动一个分段工作状态机，将初始副作用追加到 `out`。
    pub fn start(
        id: WorkerId,
        init: WorkerInit,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> Self {
        let state = match init {
            WorkerInit::ExistingDirect {
                range_key,
                start_pos,
                requested_len,
                stream_id,
                version,
                connection_close,
            } => enter_stream(
                range_key,
                start_pos,
                requested_len,
                stream_id,
                version,
                connection_close,
                WorkerRetryPolicy::DirectFirstStream,
                env,
                out,
            ),
            WorkerInit::ExistingWithRetry {
                range_key,
                initial_start,
                requested_len,
                stream_id,
                version,
                connection_close,
            } => enter_stream(
                range_key,
                initial_start,
                requested_len,
                stream_id,
                version,
                connection_close,
                WorkerRetryPolicy::ResetFromZero,
                env,
                out,
            ),
            WorkerInit::DialRange { range_key } => {
                enter_dial_with_retries(id, range_key, 0, env, out)
            }
            WorkerInit::StealOnly => enter_steal(id, env, out),
        };
        Self { id, state }
    }

    /// 是否已到达终态（`Done` 或 `Failed`）。
    #[inline]
    pub const fn is_terminal(&self) -> bool {
        matches!(self.state, WorkerState::Done | WorkerState::Failed(_))
    }

    /// 若处于失败终态则返回错误引用。
    #[inline]
    pub const fn failed_error(&self) -> Option<&PureError> {
        match &self.state {
            WorkerState::Failed(e) => Some(e),
            _ => None,
        }
    }

    /// 零副作用判断外部事件是否定向匹配当前工作者（供稠密 `workers` 切片直接按槽位路由）。
    #[inline]
    pub fn matches_event(&self, event: &Event) -> bool {
        match (&self.state, event) {
            (
                WorkerState::Dialing { redirect, .. },
                Event::Net(NetEvent::HopResponse { req_id, .. }),
            ) => redirect.active_req() == *req_id,
            (
                WorkerState::Reading { ctx },
                Event::Net(
                    NetEvent::StreamChunk { stream_id, .. }
                    | NetEvent::StreamEof { stream_id, .. }
                    | NetEvent::StreamError { stream_id, .. },
                ),
            ) => ctx.stream_id == *stream_id,
            (
                WorkerState::PushingWrite {
                    ctx, pending_chunk, ..
                },
                Event::Write(WriteEvent::ChunkAccepted {
                    handle_id,
                    chunk_id,
                    ..
                }),
            ) => ctx.handle_id == *handle_id && *pending_chunk == *chunk_id,
            (
                WorkerState::ClosingWriter {
                    handle_id: expected,
                    ..
                },
                Event::Write(WriteEvent::HandleClosed { handle_id, .. }),
            ) => expected == handle_id,
            (
                WorkerState::Reading { ctx } | WorkerState::PushingWrite { ctx, .. },
                Event::Timer(TimerEvent::Fired { timer_id }),
            ) => ctx.read_timer == Some(*timer_id),
            (
                WorkerState::Backoff {
                    timer_id: expected, ..
                },
                Event::Timer(TimerEvent::Fired { timer_id }),
            ) => expected == timer_id,
            (
                WorkerState::Dialing { redirect, .. },
                Event::Timer(TimerEvent::Fired { timer_id }),
            ) => redirect.timeout_timer() == Some(*timer_id),
            _ => false,
        }
    }

    /// 取消当前工作者持有的所有在途请求、流、定时器，并中止开放写入句柄。
    pub fn cancel(&mut self, store: &mut TaskRangeStore, out: &mut Vec<Effect>) {
        match &mut self.state {
            WorkerState::Reading { ctx } | WorkerState::PushingWrite { ctx, .. } => {
                store.active_connections = store.active_connections.saturating_sub(1);
                if let Some(tid) = ctx.read_timer.take() {
                    out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
                }
                out.push(Effect::Net(NetEffect::DiscardStream {
                    stream_id: ctx.stream_id,
                }));
                if ctx.advanced_bytes > 0 {
                    store.record_dirty_range(
                        ctx.start_pos,
                        ctx.start_pos.saturating_add(ctx.advanced_bytes),
                    );
                }
                out.push(Effect::Write(WriteEffect::AbortAndClose {
                    handle_id: ctx.handle_id,
                }));
            }
            WorkerState::ClosingWriter {
                start_pos,
                advanced_bytes,
                handle_id,
                h1_keep_alive_stream,
                ..
            } => {
                if let Some(sid) = h1_keep_alive_stream.take() {
                    out.push(Effect::Net(NetEffect::DiscardStream { stream_id: sid }));
                }
                if *advanced_bytes > 0 {
                    store.record_dirty_range(*start_pos, start_pos.saturating_add(*advanced_bytes));
                }
                out.push(Effect::Write(WriteEffect::AbortAndClose {
                    handle_id: *handle_id,
                }));
            }
            WorkerState::Backoff { timer_id, .. } => {
                out.push(Effect::Timer(TimerEffect::Cancel {
                    timer_id: *timer_id,
                }));
            }
            WorkerState::Dialing { redirect, .. } => {
                out.extend(redirect.cancel_effects());
            }
            WorkerState::Done | WorkerState::Failed(_) => return,
        }
        self.state = WorkerState::Done;
    }

    /// 尝试消费单跳响应事件（仅 `Dialing` 态响应匹配的 `req_id`）。
    pub fn on_hop_response(
        &mut self,
        req_id: RequestId,
        result: Result<ResponseHeadEvent, PureError>,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> bool {
        let WorkerState::Dialing {
            range_key,
            attempt,
            dial_start,
            dial_end,
            redirect,
        } = &mut self.state
        else {
            return false;
        };
        if redirect.active_req() != req_id {
            return false;
        }

        let range_key = *range_key;
        let attempt = *attempt;
        let dial_start = *dial_start;
        let dial_end = *dial_end;

        let ids = &mut *env.ids;
        let step = redirect.on_hop_response(req_id, result, || ids.next_req(), out);

        match step {
            None | Some(RedirectStep::Continue) => {}
            Some(RedirectStep::Failed(err)) => {
                self.state =
                    handle_dial_error(self.id, range_key, attempt, dial_start, dial_end, err, env, out);
            }
            Some(RedirectStep::Completed(done)) => {
                let check = done.response.with_httparse_headers(|raw_hdrs| {
                    env.strategy
                        .check_part_header(dial_start, dial_end, done.response.status, raw_hdrs)
                });
                match check {
                    Ok(()) => {
                        self.state = enter_stream(
                            range_key,
                            dial_start,
                            dial_end - dial_start,
                            done.response.stream_id,
                            done.response.version,
                            done.response.connection_close,
                            WorkerRetryPolicy::InAttempt { attempt, dial_end },
                            env,
                            out,
                        );
                    }
                    Err(header_err) => {
                        out.push(Effect::Net(NetEffect::DiscardStream {
                            stream_id: done.response.stream_id,
                        }));
                        self.state = handle_dial_error(
                            self.id,
                            range_key,
                            attempt,
                            dial_start,
                            dial_end,
                            PureError::from(header_err),
                            env,
                            out,
                        );
                    }
                }
            }
        }
        true
    }

    /// 尝试消费响应体块事件。
    pub fn on_stream_chunk(
        &mut self,
        stream_id: StreamId,
        chunk: ChunkMeta,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> bool {
        let WorkerState::Reading { ctx } = &self.state else {
            return false;
        };
        if ctx.stream_id != stream_id {
            return false;
        }

        let mut ctx = match std::mem::replace(&mut self.state, WorkerState::Done) {
            WorkerState::Reading { ctx } => ctx,
            _ => return false,
        };

        ctx.read_activity = true;
        ctx.wire_body_bytes = ctx.wire_body_bytes.saturating_add(chunk.wire_len as u64);
        ctx.has_trailing_bytes |= chunk.has_trailing_bytes;

        let (accepted, finished) = env.store.ranges.advance_range(ctx.range_key, chunk.len);
        ctx.advanced_bytes = ctx.advanced_bytes.saturating_add(accepted);

        if accepted == 0 {
            out.push(Effect::Write(WriteEffect::RecycleChunk {
                chunk_id: chunk.id,
            }));
            self.state = enter_closing_writer(ctx, None, env.store, out);
            return true;
        }

        out.push(Effect::Write(WriteEffect::PushChunk {
            handle_id: ctx.handle_id,
            chunk_id: chunk.id,
            accept_len: accepted as usize,
        }));
        self.state = WorkerState::PushingWrite {
            ctx,
            pending_chunk: chunk.id,
            accepted,
            range_finished: finished,
        };
        true
    }

    /// 尝试消费响应体流 EOF 事件。
    pub fn on_stream_eof(
        &mut self,
        stream_id: StreamId,
        has_trailing_bytes: bool,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> bool {
        let WorkerState::Reading { ctx } = &self.state else {
            return false;
        };
        if ctx.stream_id != stream_id {
            return false;
        }

        let mut ctx = match std::mem::replace(&mut self.state, WorkerState::Done) {
            WorkerState::Reading { ctx } => ctx,
            _ => return false,
        };
        ctx.has_trailing_bytes |= has_trailing_bytes;

        let cur_rem = env.store.ranges.remaining(ctx.range_key);
        let err = if cur_rem == 0 {
            None
        } else {
            Some(PureError::UnexpectedEof {
                expected: cur_rem,
                actual: 0,
            })
        };
        self.state = enter_closing_writer(ctx, err, env.store, out);
        true
    }

    /// 尝试消费响应体流错误事件。
    pub fn on_stream_error(
        &mut self,
        stream_id: StreamId,
        error: PureError,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> bool {
        let WorkerState::Reading { ctx } = &self.state else {
            return false;
        };
        if ctx.stream_id != stream_id {
            return false;
        }

        let ctx = match std::mem::replace(&mut self.state, WorkerState::Done) {
            WorkerState::Reading { ctx } => ctx,
            _ => return false,
        };
        self.state = enter_closing_writer(ctx, Some(error), env.store, out);
        true
    }

    /// 尝试消费写入块确认事件（解除背压或返回写盘错误）。
    pub fn on_chunk_accepted(
        &mut self,
        handle_id: WriteHandleId,
        chunk_id: ChunkId,
        result: Result<(), PureIoError>,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> bool {
        let WorkerState::PushingWrite {
            ctx,
            pending_chunk,
            ..
        } = &self.state
        else {
            return false;
        };
        if ctx.handle_id != handle_id || *pending_chunk != chunk_id {
            return false;
        }

        let (mut ctx, accepted, range_finished) =
            match std::mem::replace(&mut self.state, WorkerState::Done) {
                WorkerState::PushingWrite {
                    ctx,
                    accepted,
                    range_finished,
                    ..
                } => (ctx, accepted, range_finished),
                _ => return false,
            };

        match result {
            Ok(()) => {
                ctx.committed_bytes = ctx.committed_bytes.saturating_add(accepted);
                if ctx.first_align_remain > 0 {
                    ctx.first_align_remain = ctx.first_align_remain.saturating_sub(accepted as usize);
                }
                env.store.advance_progress(accepted);

                let remain = env.store.ranges.remaining(ctx.range_key);
                if range_finished || env.store.aborted || remain == 0 {
                    self.state = enter_closing_writer(ctx, None, env.store, out);
                } else {
                    self.state = issue_next_read(ctx, remain, env, out);
                }
            }
            Err(io_err) => {
                self.state = enter_closing_writer(ctx, Some(PureError::Io(io_err)), env.store, out);
            }
        }
        true
    }

    /// 尝试消费写入句柄关闭完成事件。
    pub fn on_handle_closed(
        &mut self,
        handle_id: WriteHandleId,
        result: Result<(), PureIoError>,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> bool {
        let WorkerState::ClosingWriter {
            handle_id: expected,
            ..
        } = &self.state
        else {
            return false;
        };
        if *expected != handle_id {
            return false;
        }

        let (range_key, start_pos, advanced_bytes, retry_policy, pending_err, h1_keep_alive_stream) =
            match std::mem::replace(&mut self.state, WorkerState::Done) {
                WorkerState::ClosingWriter {
                    range_key,
                    start_pos,
                    advanced_bytes,
                    retry_policy,
                    pending_err,
                    h1_keep_alive_stream,
                    ..
                } => (
                    range_key,
                    start_pos,
                    advanced_bytes,
                    retry_policy,
                    pending_err,
                    h1_keep_alive_stream,
                ),
                _ => return false,
            };

        let write_failed = result.is_err() || matches!(pending_err, Some(PureError::Io(_)));
        if write_failed && advanced_bytes > 0 {
            env.store
                .record_dirty_range(start_pos, start_pos.saturating_add(advanced_bytes));
        }

        if let Some(stream_id) = h1_keep_alive_stream {
            if result.is_ok() {
                out.push(Effect::Net(NetEffect::ReturnIdleH1 { stream_id }));
            } else {
                out.push(Effect::Net(NetEffect::DiscardStream { stream_id }));
            }
        }

        let outcome = match (pending_err, result) {
            (Some(e), _) => Err(e),
            (None, Err(io_err)) => Err(PureError::Io(io_err)),
            (None, Ok(())) => Ok(()),
        };

        self.state = match outcome {
            Ok(()) => enter_steal(self.id, env, out),
            Err(err) => {
                handle_stream_error(self.id, range_key, start_pos, retry_policy, err, env, out)
            }
        };
        true
    }

    /// 尝试消费定时器触发事件（看门狗读超时、建连超时或指数退避）。
    pub fn on_timer_fired(
        &mut self,
        timer_id: TimerId,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> bool {
        match &mut self.state {
            WorkerState::Reading { ctx } if ctx.read_timer == Some(timer_id) => {
                ctx.read_timer = None;
                if ctx.read_activity {
                    // 窗口内收到过数据：按需续期看门狗定时器，不判定超时
                    ctx.read_activity = false;
                    if let Some(dur) = env.config.read_timeout {
                        let next_tid = env.ids.next_timer();
                        out.push(Effect::Timer(TimerEffect::Start {
                            timer_id: next_tid,
                            duration: dur,
                            kind: TimerKind::ReadTimeout(ctx.stream_id),
                        }));
                        ctx.read_timer = Some(next_tid);
                    }
                    true
                } else {
                    let ctx = match std::mem::replace(&mut self.state, WorkerState::Done) {
                        WorkerState::Reading { ctx } => ctx,
                        _ => return false,
                    };
                    self.state = enter_closing_writer(
                        ctx,
                        Some(PureError::Timeout {
                            stage: "响应体读取",
                        }),
                        env.store,
                        out,
                    );
                    true
                }
            }
            WorkerState::PushingWrite { ctx, .. } if ctx.read_timer == Some(timer_id) => {
                // 等待集中写入背压解除期间不属于网络读停滞：撤除读定时器且**不再无限续期**；
                // 待背压解除回到 issue_next_read 时会自动启动新的读超时定时器。
                ctx.read_timer = None;
                ctx.read_activity = false;
                true
            }
            WorkerState::Backoff {
                timer_id: expected, ..
            } if *expected == timer_id => {
                let (range_key, attempt) = match std::mem::replace(&mut self.state, WorkerState::Done) {
                    WorkerState::Backoff {
                        range_key, attempt, ..
                    } => (range_key, attempt),
                    _ => return false,
                };
                self.state = begin_dial_attempt(self.id, range_key, attempt, env, out);
                true
            }
            WorkerState::Dialing {
                range_key,
                attempt,
                dial_start,
                dial_end,
                redirect,
            } if redirect.timeout_timer() == Some(timer_id) => {
                let range_key = *range_key;
                let attempt = *attempt;
                let dial_start = *dial_start;
                let dial_end = *dial_end;
                if let Some(RedirectStep::Failed(err)) = redirect.on_timer_fired(timer_id, out) {
                    self.state = handle_dial_error(
                        self.id, range_key, attempt, dial_start, dial_end, err, env, out,
                    );
                }
                true
            }
            _ => false,
        }
    }
}

// ───────────────────────── 内部状态转换纯逻辑 ─────────────────────────

#[allow(clippy::too_many_arguments)]
fn enter_stream(
    range_key: RangeKey,
    start_pos: u64,
    requested_len: u64,
    stream_id: StreamId,
    version: HttpVersion,
    connection_close: bool,
    retry_policy: WorkerRetryPolicy,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    let handle_id = env.ids.next_write_handle();
    env.store.active_connections += 1;
    out.push(Effect::Write(WriteEffect::OpenHandle {
        handle_id,
        file_id: env.file_id,
        start_offset: start_pos,
    }));

    let ctx = ActiveStreamCtx {
        range_key,
        start_pos,
        requested_len,
        stream_id,
        version,
        connection_close,
        handle_id,
        retry_policy,
        first_align_remain: first_align_remain(start_pos, env.config.buffer_size),
        wire_body_bytes: 0,
        committed_bytes: 0,
        advanced_bytes: 0,
        has_trailing_bytes: false,
        read_timer: None,
        read_activity: false,
    };

    let remain = env.store.ranges.remaining(range_key);
    if env.store.aborted || remain == 0 {
        return enter_closing_writer(ctx, None, env.store, out);
    }

    issue_next_read(ctx, remain, env, out)
}

fn issue_next_read(
    mut ctx: ActiveStreamCtx,
    remain: u64,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    let buf_size = env.config.buffer_size;
    let (want, is_exact_tail) = if ctx.first_align_remain > 0 {
        let need = remain.min(ctx.first_align_remain as u64) as usize;
        (need, remain <= need as u64)
    } else {
        let need = remain.min(buf_size as u64) as usize;
        (need, remain <= buf_size as u64)
    };

    out.push(Effect::Net(NetEffect::ReadChunk {
        stream_id: ctx.stream_id,
        max_bytes: want,
        is_exact_tail,
        mode: StreamReadMode::FixedRange,
    }));

    if ctx.read_timer.is_none()
        && let Some(dur) = env.config.read_timeout
    {
        let tid = env.ids.next_timer();
        out.push(Effect::Timer(TimerEffect::Start {
            timer_id: tid,
            duration: dur,
            kind: TimerKind::ReadTimeout(ctx.stream_id),
        }));
        ctx.read_timer = Some(tid);
        ctx.read_activity = false;
    }

    WorkerState::Reading { ctx }
}

fn enter_closing_writer(
    mut ctx: ActiveStreamCtx,
    pending_err: Option<PureError>,
    store: &mut TaskRangeStore,
    out: &mut Vec<Effect>,
) -> WorkerState {
    if let Some(tid) = ctx.read_timer.take() {
        out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
    }
    store.active_connections = store.active_connections.saturating_sub(1);
    let h1_keep_alive_stream = if ctx.can_reuse_h1_keep_alive(pending_err.is_none()) {
        Some(ctx.stream_id)
    } else {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: ctx.stream_id,
        }));
        None
    };

    out.push(Effect::Write(WriteEffect::FlushAndClose {
        handle_id: ctx.handle_id,
    }));

    WorkerState::ClosingWriter {
        range_key: ctx.range_key,
        start_pos: ctx.start_pos,
        advanced_bytes: ctx.advanced_bytes,
        handle_id: ctx.handle_id,
        retry_policy: ctx.retry_policy,
        pending_err,
        h1_keep_alive_stream,
    }
}

fn handle_stream_error(
    worker_id: WorkerId,
    range_key: RangeKey,
    start_pos: u64,
    policy: WorkerRetryPolicy,
    err: PureError,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    let max_attempts = env.config.max_retries.saturating_add(1);
    match policy {
        WorkerRetryPolicy::DirectFirstStream => {
            let can_retry_as_multi = classify_error(&err) == ErrorClass::Retryable
                && env.store.multi_enabled
                && !env.store.aborted
                && env.store.ranges.remaining(range_key) > 0;
            if can_retry_as_multi {
                out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                enter_dial_with_retries(worker_id, range_key, 0, env, out)
            } else {
                env.store.aborted = true;
                WorkerState::Failed(err)
            }
        }
        WorkerRetryPolicy::ResetFromZero => {
            if classify_error(&err) == ErrorClass::Fatal {
                env.store.aborted = true;
                return WorkerState::Failed(err);
            }
            out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
            if env.store.ranges.remaining(range_key) > 0 {
                enter_dial_with_retries(worker_id, range_key, 0, env, out)
            } else {
                enter_steal(worker_id, env, out)
            }
        }
        WorkerRetryPolicy::InAttempt { attempt, dial_end } => {
            if classify_error(&err) == ErrorClass::Fatal {
                env.store.aborted = true;
                return WorkerState::Failed(err);
            }
            let last_err_msg = err.to_string();
            out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
            if env.store.ranges.remaining(range_key) == 0 {
                return enter_steal(worker_id, env, out);
            }
            if attempt + 1 >= max_attempts {
                let final_end = env.store.ranges.get(range_key).map_or(dial_end, |r| r.end);
                env.store.aborted = true;
                return WorkerState::Failed(PureError::RetriesExhausted {
                    start: start_pos,
                    end: final_end,
                    last_error: last_err_msg,
                });
            }
            enter_dial_with_retries(worker_id, range_key, attempt + 1, env, out)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_dial_error(
    worker_id: WorkerId,
    range_key: RangeKey,
    attempt: usize,
    start: u64,
    end: u64,
    err: PureError,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    let max_attempts = env.config.max_retries.saturating_add(1);
    if classify_error(&err) == ErrorClass::Fatal {
        env.store.aborted = true;
        return WorkerState::Failed(err);
    }
    let last_err_msg = err.to_string();
    out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
    if attempt + 1 >= max_attempts {
        env.store.aborted = true;
        return WorkerState::Failed(PureError::RetriesExhausted {
            start,
            end,
            last_error: last_err_msg,
        });
    }
    enter_dial_with_retries(worker_id, range_key, attempt + 1, env, out)
}

fn enter_dial_with_retries(
    worker_id: WorkerId,
    range_key: RangeKey,
    attempt: usize,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    let max_attempts = env.config.max_retries.saturating_add(1);
    if attempt >= max_attempts {
        return enter_steal(worker_id, env, out);
    }
    if attempt > 0 {
        let backoff: Duration = compute_retry_backoff(
            env.config.retry_initial_backoff,
            attempt - 1,
            range_key.index(),
        );
        if !backoff.is_zero() {
            let timer_id = env.ids.next_timer();
            out.push(Effect::Timer(TimerEffect::Start {
                timer_id,
                duration: backoff,
                kind: TimerKind::RetryBackoff(worker_id),
            }));
            return WorkerState::Backoff {
                range_key,
                attempt,
                timer_id,
            };
        }
    }
    begin_dial_attempt(worker_id, range_key, attempt, env, out)
}

fn begin_dial_attempt(
    worker_id: WorkerId,
    range_key: RangeKey,
    attempt: usize,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    if env.store.aborted {
        return WorkerState::Done;
    }
    let Some(range) = env.store.ranges.get(range_key) else {
        return enter_steal(worker_id, env, out);
    };
    let start = range.process();
    let end = range.end;
    if start >= end {
        return enter_steal(worker_id, env, out);
    }

    let (url, headers) = env.strategy.build_part_header(start, end);
    let req_id = env.ids.next_req();
    let timeout = env
        .config
        .connect_timeout
        .map(|dur| (env.ids.next_timer(), dur));
    let (redirect, effs) =
        RedirectMachine::start(url, headers, true, env.config.max_redirects, req_id, timeout);
    out.extend(effs);

    WorkerState::Dialing {
        range_key,
        attempt,
        dial_start: start,
        dial_end: end,
        redirect,
    }
}

fn enter_steal(
    worker_id: WorkerId,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    if env.store.aborted || !env.store.multi_enabled {
        return WorkerState::Done;
    }
    let mut picked: Option<RangeKey> = None;
    while let Some((s, e)) = env.store.pending_ranges.pop_front() {
        if let Some(k) = env.store.ranges.insert_range(s, e) {
            picked = Some(k);
            break;
        }
    }
    if picked.is_none()
        && let Some(split) = env
            .store
            .ranges
            .try_split_largest_aligned(env.config.min_segment_size)
    {
        picked = Some(split.stolen_key);
    }

    let Some(next_key) = picked else {
        return WorkerState::Done;
    };

    match env.store.mode {
        ConnectionMode::SingleConnect => {
            env.store.mode = ConnectionMode::MutiConnect(2);
        }
        ConnectionMode::MutiConnect(ref mut count) => {
            *count += 1;
        }
    }

    enter_dial_with_retries(worker_id, next_key, 0, env, out)
}
