//! 定长分段工作协程的 Sans-I/O 类型状态机（[`WorkerFlow`] / [`WorkerMachine`]）。
//!
//! 负责单个并发分段工作者的完整生命周期：
//! - 消费已握手或新拨号的 Range 响应体流（支持 H1 / H2 / H3 统一块接口）；
//! - 维护非 4KB 对齐起点的首块补齐、区间推进截断、集中写入背压等待、写盘失败脏区间登记；
//! - 精确判定 HTTP/1.1 Keep-Alive 复用不变量；
//! - 瞬断指数退避重试（含 `ExistingDirect` 切入多流后的平滑重试能力）；
//! - 完成当前分段后优先认领 `pending_ranges` 空洞，其次执行 4KB 对齐动态二分窃取。

use std::collections::VecDeque;
use std::marker::PhantomData;
use std::time::Duration;

use crate::download::interface::DownloadProgress;
use crate::download::result::ConnectionMode;
use crate::pure::config::PureDownloadConfig;
use crate::pure::effect::{
    ChunkId, ChunkMeta, Effect, FileId, HookEffect, IdGen, NetEffect, RequestId, ResponseHeadEvent,
    StreamId, StreamReadMode, TimerEffect, TimerId, TimerKind, WorkerId, WriteEffect,
    WriteHandleId,
};
use crate::pure::error::{PureError, PureIoError};
use crate::pure::range_table::{RangeKey, RangeTable};
use crate::pure::redirect::{RedirectMachine, RedirectStep};
use crate::pure::retry::{ErrorClass, classify_error, compute_retry_backoff};
use crate::pure::schedule::first_align_remain;
use crate::transport::header_praser::{DefaultHeaderStrategy, HeaderStrategy};
use crate::transport::interface::HttpVersion;

// ───────────────────────── 单任务纯区间协作状态 ─────────────────────────

/// 同一任务内所有并发分段工作状态机共享的纯数据容器（零 `UnsafeCell`、零 `Rc`）。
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
    /// 任一工作者遇致命/不可恢复错误时置位，促使其他工作者尽快停止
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

    /// 零副作用查询当前下载进度快照（供外部按时间/字节节流拉取）。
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

// ───────────────────────── 编译期工作者类型状态 ─────────────────────────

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
    /// 看门狗读超时定时器（流期间单次启动、仅在窗口到期时按需续期，避免每块 Cancel+Start）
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

/// 工作者当前等待路由的外部事件关联键快照（供 `RunningMulti` 零拷贝差量维护 O(1) 反向索引）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkerRouteKeys {
    pub req_id: Option<RequestId>,
    pub stream_id: Option<StreamId>,
    pub handle_id: Option<WriteHandleId>,
    pub timer_id: Option<TimerId>,
}

/// 工作者类型状态：正在等待下一块响应体数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadingState {
    pub ctx: ActiveStreamCtx,
}

/// 工作者类型状态：已将块推入集中写入句柄，等待背压解除/接收确认。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushingWriteState {
    pub ctx: ActiveStreamCtx,
    pub pending_chunk: ChunkId,
    pub accepted: u64,
    pub range_finished: bool,
}

/// 工作者类型状态：已结束网络流读取，正在等待集中写入句柄刷盘关闭。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosingWriterState {
    pub range_key: RangeKey,
    pub start_pos: u64,
    pub advanced_bytes: u64,
    pub handle_id: WriteHandleId,
    pub retry_policy: WorkerRetryPolicy,
    pub pending_err: Option<PureError>,
    /// 若该流满足 H1 Keep-Alive 候选条件，则推迟到 `HandleClosed` 成功后再归还连接池
    pub h1_keep_alive_stream: Option<StreamId>,
}

/// 工作者类型状态：正在等待指数退避定时器到期。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackoffState {
    pub range_key: RangeKey,
    pub attempt: usize,
    pub timer_id: TimerId,
}

/// 工作者类型状态：正在通过 [`RedirectMachine`] 拨号 Range 请求。
#[derive(Debug, Clone)]
pub struct DialingState {
    pub range_key: RangeKey,
    pub attempt: usize,
    pub dial_start: u64,
    pub dial_end: u64,
    pub redirect: RedirectMachine,
}

/// 编译期类型状态包装：仅允许在合法状态间迁移。
#[derive(Debug, Clone)]
pub struct WorkerFlow<S> {
    pub worker_id: WorkerId,
    pub state: S,
    _marker: PhantomData<S>,
}

impl<S> WorkerFlow<S> {
    pub fn new(worker_id: WorkerId, state: S) -> Self {
        Self {
            worker_id,
            state,
            _marker: PhantomData,
        }
    }

    pub fn transition<N>(self, next: N) -> WorkerFlow<N> {
        WorkerFlow {
            worker_id: self.worker_id,
            state: next,
            _marker: PhantomData,
        }
    }
}

/// 统一工作者状态机（封装 [`WorkerFlow<S>`] 各类型状态，供任务调度器统一管理）。
#[derive(Debug, Clone)]
pub enum WorkerMachine {
    Reading(WorkerFlow<ReadingState>),
    PushingWrite(WorkerFlow<PushingWriteState>),
    ClosingWriter(WorkerFlow<ClosingWriterState>),
    Backoff(WorkerFlow<BackoffState>),
    Dialing(Box<WorkerFlow<DialingState>>),
    Done(WorkerId),
    Failed(WorkerId, PureError),
}

/// 工作者推进所需的只读/可变环境引用。
pub struct WorkerEnv<'a> {
    pub config: &'a PureDownloadConfig,
    pub strategy: &'a DefaultHeaderStrategy,
    pub file_id: FileId,
    pub store: &'a mut TaskRangeStore,
    pub ids: &'a mut IdGen,
}

impl WorkerMachine {
    /// 启动一个分段工作状态机，将初始副作用追加到 `out`。
    pub fn start(
        worker_id: WorkerId,
        init: WorkerInit,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> Self {
        match init {
            WorkerInit::ExistingDirect {
                range_key,
                start_pos,
                requested_len,
                stream_id,
                version,
                connection_close,
            } => Self::enter_stream(
                worker_id,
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
            } => Self::enter_stream(
                worker_id,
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
                Self::enter_dial_with_retries(worker_id, range_key, 0, env, out)
            }
            WorkerInit::StealOnly => Self::enter_steal(worker_id, env, out),
        }
    }

    #[inline]
    pub fn worker_id(&self) -> WorkerId {
        match self {
            Self::Reading(w) => w.worker_id,
            Self::PushingWrite(w) => w.worker_id,
            Self::ClosingWriter(w) => w.worker_id,
            Self::Backoff(w) => w.worker_id,
            Self::Dialing(w) => w.worker_id,
            Self::Done(id) | Self::Failed(id, _) => *id,
        }
    }

    /// 是否已到达终态（`Done` 或 `Failed`）。
    #[inline]
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done(_) | Self::Failed(_, _))
    }

    /// 是否失败终态。
    #[inline]
    pub fn failed_error(&self) -> Option<&PureError> {
        match self {
            Self::Failed(_, e) => Some(e),
            _ => None,
        }
    }

    /// 提取当前状态关联的事件路由键（用于在 `RunningMulti` 中 O(1) 定向派发事件）。
    #[inline]
    pub fn route_keys(&self) -> WorkerRouteKeys {
        match self {
            Self::Reading(w) => WorkerRouteKeys {
                req_id: None,
                stream_id: Some(w.state.ctx.stream_id),
                handle_id: Some(w.state.ctx.handle_id),
                timer_id: w.state.ctx.read_timer,
            },
            Self::PushingWrite(w) => WorkerRouteKeys {
                req_id: None,
                stream_id: Some(w.state.ctx.stream_id),
                handle_id: Some(w.state.ctx.handle_id),
                timer_id: w.state.ctx.read_timer,
            },
            Self::ClosingWriter(w) => WorkerRouteKeys {
                req_id: None,
                stream_id: None,
                handle_id: Some(w.state.handle_id),
                timer_id: None,
            },
            Self::Backoff(w) => WorkerRouteKeys {
                req_id: None,
                stream_id: None,
                handle_id: None,
                timer_id: Some(w.state.timer_id),
            },
            Self::Dialing(w) => WorkerRouteKeys {
                req_id: Some(w.state.redirect.active_req()),
                stream_id: None,
                handle_id: None,
                timer_id: w.state.redirect.timeout_timer(),
            },
            Self::Done(_) | Self::Failed(_, _) => WorkerRouteKeys::default(),
        }
    }

    /// 取消当前工作者持有的所有在途请求、流、定时器，并中止开放写入句柄。
    pub fn cancel(self, store: &mut TaskRangeStore, out: &mut Vec<Effect>) -> Self {
        let wid = self.worker_id();
        match self {
            Self::Reading(mut w) => {
                store.active_connections = store.active_connections.saturating_sub(1);
                if let Some(tid) = w.state.ctx.read_timer.take() {
                    out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
                }
                out.push(Effect::Net(NetEffect::DiscardStream {
                    stream_id: w.state.ctx.stream_id,
                }));
                if w.state.ctx.advanced_bytes > 0 {
                    store.record_dirty_range(
                        w.state.ctx.start_pos,
                        w.state.ctx.start_pos.saturating_add(w.state.ctx.advanced_bytes),
                    );
                }
                out.push(Effect::Write(WriteEffect::AbortAndClose {
                    handle_id: w.state.ctx.handle_id,
                }));
                Self::Done(wid)
            }
            Self::PushingWrite(mut w) => {
                store.active_connections = store.active_connections.saturating_sub(1);
                if let Some(tid) = w.state.ctx.read_timer.take() {
                    out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
                }
                out.push(Effect::Net(NetEffect::DiscardStream {
                    stream_id: w.state.ctx.stream_id,
                }));
                if w.state.ctx.advanced_bytes > 0 {
                    store.record_dirty_range(
                        w.state.ctx.start_pos,
                        w.state.ctx.start_pos.saturating_add(w.state.ctx.advanced_bytes),
                    );
                }
                out.push(Effect::Write(WriteEffect::AbortAndClose {
                    handle_id: w.state.ctx.handle_id,
                }));
                Self::Done(wid)
            }
            Self::ClosingWriter(w) => {
                if let Some(sid) = w.state.h1_keep_alive_stream {
                    out.push(Effect::Net(NetEffect::DiscardStream { stream_id: sid }));
                }
                if w.state.advanced_bytes > 0 {
                    store.record_dirty_range(
                        w.state.start_pos,
                        w.state.start_pos.saturating_add(w.state.advanced_bytes),
                    );
                }
                out.push(Effect::Write(WriteEffect::AbortAndClose {
                    handle_id: w.state.handle_id,
                }));
                Self::Done(wid)
            }
            Self::Backoff(w) => {
                out.push(Effect::Timer(TimerEffect::Cancel {
                    timer_id: w.state.timer_id,
                }));
                Self::Done(wid)
            }
            Self::Dialing(mut w) => {
                out.extend(w.state.redirect.cancel_effects());
                Self::Done(wid)
            }
            other @ (Self::Done(_) | Self::Failed(_, _)) => other,
        }
    }

    /// 尝试消费单跳响应事件（仅 `Dialing` 态响应匹配的 `req_id`）。
    pub fn on_hop_response(
        self,
        req_id: RequestId,
        result: Result<ResponseHeadEvent, PureError>,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> (Self, bool) {
        let Self::Dialing(mut w) = self else {
            return (self, false);
        };
        if w.state.redirect.active_req() != req_id {
            return (Self::Dialing(w), false);
        }

        let ids = &mut *env.ids;
        let step = w
            .state
            .redirect
            .on_hop_response(req_id, result, || ids.next_req(), out);

        let next = match step {
            None | Some(RedirectStep::Continue) => Self::Dialing(w),
            Some(RedirectStep::Failed(err)) => Self::handle_dial_error(
                w.worker_id,
                w.state.range_key,
                w.state.attempt,
                w.state.dial_start,
                w.state.dial_end,
                err,
                env,
                out,
            ),
            Some(RedirectStep::Completed(done)) => {
                let raw_hdrs: Vec<httparse::Header<'_>> = done
                    .response
                    .headers
                    .iter()
                    .map(|(k, v)| httparse::Header {
                        name: k.as_str(),
                        value: v.as_slice(),
                    })
                    .collect();
                match env.strategy.check_part_header(
                    w.state.dial_start,
                    w.state.dial_end,
                    done.response.status,
                    &raw_hdrs,
                ) {
                    Ok(()) => Self::enter_stream(
                        w.worker_id,
                        w.state.range_key,
                        w.state.dial_start,
                        w.state.dial_end - w.state.dial_start,
                        done.response.stream_id,
                        done.response.version,
                        done.response.connection_close,
                        WorkerRetryPolicy::InAttempt {
                            attempt: w.state.attempt,
                            dial_end: w.state.dial_end,
                        },
                        env,
                        out,
                    ),
                    Err(header_err) => {
                        out.push(Effect::Net(NetEffect::DiscardStream {
                            stream_id: done.response.stream_id,
                        }));
                        Self::handle_dial_error(
                            w.worker_id,
                            w.state.range_key,
                            w.state.attempt,
                            w.state.dial_start,
                            w.state.dial_end,
                            PureError::from(header_err),
                            env,
                            out,
                        )
                    }
                }
            }
        };
        (next, true)
    }

    /// 尝试消费响应体块事件。
    pub fn on_stream_chunk(
        self,
        stream_id: StreamId,
        chunk: ChunkMeta,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> (Self, bool) {
        let Self::Reading(mut w) = self else {
            return (self, false);
        };
        if w.state.ctx.stream_id != stream_id {
            return (Self::Reading(w), false);
        }

        // 标记当前读超时窗口存在活跃数据，复用看门狗定时器而不在每块 Cancel+Start
        w.state.ctx.read_activity = true;

        w.state.ctx.wire_body_bytes = w
            .state
            .ctx
            .wire_body_bytes
            .saturating_add(chunk.wire_len as u64);
        w.state.ctx.has_trailing_bytes |= chunk.has_trailing_bytes;

        let (accepted, finished) = env
            .store
            .ranges
            .advance_range(w.state.ctx.range_key, chunk.len);
        w.state.ctx.advanced_bytes = w.state.ctx.advanced_bytes.saturating_add(accepted);

        if accepted == 0 {
            out.push(Effect::Write(WriteEffect::RecycleChunk {
                chunk_id: chunk.id,
            }));
            let next = Self::enter_closing_writer(w.worker_id, w.state.ctx, None, env.store, out);
            return (next, true);
        }

        out.push(Effect::Write(WriteEffect::PushChunk {
            handle_id: w.state.ctx.handle_id,
            chunk_id: chunk.id,
            accept_len: accepted as usize,
        }));
        let ctx = w.state.ctx;
        let next = Self::PushingWrite(WorkerFlow::new(
            w.worker_id,
            PushingWriteState {
                ctx,
                pending_chunk: chunk.id,
                accepted,
                range_finished: finished,
            },
        ));
        (next, true)
    }

    /// 尝试消费响应体流 EOF 事件。
    pub fn on_stream_eof(
        self,
        stream_id: StreamId,
        has_trailing_bytes: bool,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> (Self, bool) {
        let Self::Reading(mut w) = self else {
            return (self, false);
        };
        if w.state.ctx.stream_id != stream_id {
            return (Self::Reading(w), false);
        }
        w.state.ctx.has_trailing_bytes |= has_trailing_bytes;

        let cur_rem = env.store.ranges.remaining(w.state.ctx.range_key);
        let err = if cur_rem == 0 {
            None
        } else {
            Some(PureError::UnexpectedEof {
                expected: cur_rem,
                actual: 0,
            })
        };
        let next = Self::enter_closing_writer(w.worker_id, w.state.ctx, err, env.store, out);
        (next, true)
    }

    /// 尝试消费响应体流错误事件。
    pub fn on_stream_error(
        self,
        stream_id: StreamId,
        error: PureError,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> (Self, bool) {
        let Self::Reading(w) = self else {
            return (self, false);
        };
        if w.state.ctx.stream_id != stream_id {
            return (Self::Reading(w), false);
        }
        let next =
            Self::enter_closing_writer(w.worker_id, w.state.ctx, Some(error), env.store, out);
        (next, true)
    }

    /// 尝试消费写入块确认事件（解除背压或返回写盘错误）。
    pub fn on_chunk_accepted(
        self,
        handle_id: WriteHandleId,
        chunk_id: ChunkId,
        result: Result<(), PureIoError>,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> (Self, bool) {
        let Self::PushingWrite(w) = self else {
            return (self, false);
        };
        if w.state.ctx.handle_id != handle_id || w.state.pending_chunk != chunk_id {
            return (Self::PushingWrite(w), false);
        }

        let mut ctx = w.state.ctx;
        match result {
            Ok(()) => {
                ctx.committed_bytes = ctx.committed_bytes.saturating_add(w.state.accepted);
                if ctx.first_align_remain > 0 {
                    ctx.first_align_remain = ctx
                        .first_align_remain
                        .saturating_sub(w.state.accepted as usize);
                }
                env.store.advance_progress(w.state.accepted);

                let remain = env.store.ranges.remaining(ctx.range_key);
                if w.state.range_finished || env.store.aborted || remain == 0 {
                    let next =
                        Self::enter_closing_writer(w.worker_id, ctx, None, env.store, out);
                    (next, true)
                } else {
                    let next = Self::issue_next_read(w.worker_id, ctx, remain, env, out);
                    (next, true)
                }
            }
            Err(io_err) => {
                let next = Self::enter_closing_writer(
                    w.worker_id,
                    ctx,
                    Some(PureError::Io(io_err)),
                    env.store,
                    out,
                );
                (next, true)
            }
        }
    }

    /// 尝试消费写入句柄关闭完成事件。
    pub fn on_handle_closed(
        self,
        handle_id: WriteHandleId,
        result: Result<(), PureIoError>,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> (Self, bool) {
        let Self::ClosingWriter(w) = self else {
            return (self, false);
        };
        if w.state.handle_id != handle_id {
            return (Self::ClosingWriter(w), false);
        }

        let write_failed =
            result.is_err() || matches!(w.state.pending_err, Some(PureError::Io(_)));
        if write_failed && w.state.advanced_bytes > 0 {
            env.store.record_dirty_range(
                w.state.start_pos,
                w.state.start_pos.saturating_add(w.state.advanced_bytes),
            );
        }

        if let Some(stream_id) = w.state.h1_keep_alive_stream {
            if result.is_ok() {
                out.push(Effect::Net(NetEffect::ReturnIdleH1 { stream_id }));
            } else {
                out.push(Effect::Net(NetEffect::DiscardStream { stream_id }));
            }
        }

        let outcome = match (w.state.pending_err, result) {
            (Some(e), _) => Err(e),
            (None, Err(io_err)) => Err(PureError::Io(io_err)),
            (None, Ok(())) => Ok(()),
        };

        let next = match outcome {
            Ok(()) => Self::enter_steal(w.worker_id, env, out),
            Err(err) => Self::handle_stream_error(
                w.worker_id,
                w.state.range_key,
                w.state.start_pos,
                w.state.retry_policy,
                err,
                env,
                out,
            ),
        };
        (next, true)
    }

    /// 尝试消费定时器触发事件（看门狗读超时、建连超时或指数退避）。
    pub fn on_timer_fired(
        self,
        timer_id: TimerId,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> (Self, bool) {
        match self {
            Self::Reading(mut w) if w.state.ctx.read_timer == Some(timer_id) => {
                w.state.ctx.read_timer = None;
                if w.state.ctx.read_activity {
                    // 窗口内收到过数据：按需续期看门狗定时器，不判定超时
                    w.state.ctx.read_activity = false;
                    if let Some(dur) = env.config.read_timeout {
                        let next_tid = env.ids.next_timer();
                        out.push(Effect::Timer(TimerEffect::Start {
                            timer_id: next_tid,
                            duration: dur,
                            kind: TimerKind::ReadTimeout(w.state.ctx.stream_id),
                        }));
                        w.state.ctx.read_timer = Some(next_tid);
                    }
                    (Self::Reading(w), true)
                } else {
                    let next = Self::enter_closing_writer(
                        w.worker_id,
                        w.state.ctx,
                        Some(PureError::Timeout {
                            stage: "响应体读取",
                        }),
                        env.store,
                        out,
                    );
                    (next, true)
                }
            }
            Self::PushingWrite(mut w) if w.state.ctx.read_timer == Some(timer_id) => {
                // 等待集中写入背压解除期间不属于网络读停滞，续期看门狗定时器
                w.state.ctx.read_timer = None;
                w.state.ctx.read_activity = false;
                if let Some(dur) = env.config.read_timeout {
                    let next_tid = env.ids.next_timer();
                    out.push(Effect::Timer(TimerEffect::Start {
                        timer_id: next_tid,
                        duration: dur,
                        kind: TimerKind::ReadTimeout(w.state.ctx.stream_id),
                    }));
                    w.state.ctx.read_timer = Some(next_tid);
                }
                (Self::PushingWrite(w), true)
            }
            Self::Backoff(w) if w.state.timer_id == timer_id => {
                let next = Self::begin_dial_attempt(
                    w.worker_id,
                    w.state.range_key,
                    w.state.attempt,
                    env,
                    out,
                );
                (next, true)
            }
            Self::Dialing(mut w) if w.state.redirect.timeout_timer() == Some(timer_id) => {
                let step = w.state.redirect.on_timer_fired(timer_id, out);
                let next = match step {
                    Some(RedirectStep::Failed(err)) => Self::handle_dial_error(
                        w.worker_id,
                        w.state.range_key,
                        w.state.attempt,
                        w.state.dial_start,
                        w.state.dial_end,
                        err,
                        env,
                        out,
                    ),
                    _ => Self::Dialing(w),
                };
                (next, true)
            }
            other => (other, false),
        }
    }

    // ───────────────────────── 内部状态转换纯逻辑 ─────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn enter_stream(
        worker_id: WorkerId,
        range_key: RangeKey,
        start_pos: u64,
        requested_len: u64,
        stream_id: StreamId,
        version: HttpVersion,
        connection_close: bool,
        retry_policy: WorkerRetryPolicy,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> Self {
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
            return Self::enter_closing_writer(worker_id, ctx, None, env.store, out);
        }

        Self::issue_next_read(worker_id, ctx, remain, env, out)
    }

    fn issue_next_read(
        worker_id: WorkerId,
        mut ctx: ActiveStreamCtx,
        remain: u64,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> Self {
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

        Self::Reading(WorkerFlow::new(worker_id, ReadingState { ctx }))
    }

    fn enter_closing_writer(
        worker_id: WorkerId,
        mut ctx: ActiveStreamCtx,
        pending_err: Option<PureError>,
        store: &mut TaskRangeStore,
        out: &mut Vec<Effect>,
    ) -> Self {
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

        Self::ClosingWriter(WorkerFlow::new(
            worker_id,
            ClosingWriterState {
                range_key: ctx.range_key,
                start_pos: ctx.start_pos,
                advanced_bytes: ctx.advanced_bytes,
                handle_id: ctx.handle_id,
                retry_policy: ctx.retry_policy,
                pending_err,
                h1_keep_alive_stream,
            },
        ))
    }

    fn handle_stream_error(
        worker_id: WorkerId,
        range_key: RangeKey,
        start_pos: u64,
        policy: WorkerRetryPolicy,
        err: PureError,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> Self {
        let max_attempts = env.config.max_retries.saturating_add(1);
        match policy {
            WorkerRetryPolicy::DirectFirstStream => {
                let can_retry_as_multi = classify_error(&err) == ErrorClass::Retryable
                    && env.store.multi_enabled
                    && !env.store.aborted
                    && env.store.ranges.remaining(range_key) > 0;
                if can_retry_as_multi {
                    out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                    Self::enter_dial_with_retries(worker_id, range_key, 0, env, out)
                } else {
                    Self::Failed(worker_id, err)
                }
            }
            WorkerRetryPolicy::ResetFromZero => {
                if classify_error(&err) == ErrorClass::Fatal {
                    env.store.aborted = true;
                    return Self::Failed(worker_id, err);
                }
                out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                if env.store.ranges.remaining(range_key) > 0 {
                    Self::enter_dial_with_retries(worker_id, range_key, 0, env, out)
                } else {
                    Self::enter_steal(worker_id, env, out)
                }
            }
            WorkerRetryPolicy::InAttempt { attempt, dial_end } => {
                if classify_error(&err) == ErrorClass::Fatal {
                    env.store.aborted = true;
                    return Self::Failed(worker_id, err);
                }
                let last_err_msg = err.to_string();
                out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                if env.store.ranges.remaining(range_key) == 0 {
                    return Self::enter_steal(worker_id, env, out);
                }
                if attempt + 1 >= max_attempts {
                    let final_end = env
                        .store
                        .ranges
                        .get(range_key)
                        .map_or(dial_end, |r| r.end);
                    env.store.aborted = true;
                    return Self::Failed(
                        worker_id,
                        PureError::RetriesExhausted {
                            start: start_pos,
                            end: final_end,
                            last_error: last_err_msg,
                        },
                    );
                }
                Self::enter_dial_with_retries(worker_id, range_key, attempt + 1, env, out)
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
    ) -> Self {
        let max_attempts = env.config.max_retries.saturating_add(1);
        if classify_error(&err) == ErrorClass::Fatal {
            env.store.aborted = true;
            return Self::Failed(worker_id, err);
        }
        let last_err_msg = err.to_string();
        out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
        if attempt + 1 >= max_attempts {
            env.store.aborted = true;
            return Self::Failed(
                worker_id,
                PureError::RetriesExhausted {
                    start,
                    end,
                    last_error: last_err_msg,
                },
            );
        }
        Self::enter_dial_with_retries(worker_id, range_key, attempt + 1, env, out)
    }

    fn enter_dial_with_retries(
        worker_id: WorkerId,
        range_key: RangeKey,
        attempt: usize,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> Self {
        let max_attempts = env.config.max_retries.saturating_add(1);
        if attempt >= max_attempts {
            return Self::enter_steal(worker_id, env, out);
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
                return Self::Backoff(WorkerFlow::new(
                    worker_id,
                    BackoffState {
                        range_key,
                        attempt,
                        timer_id,
                    },
                ));
            }
        }
        Self::begin_dial_attempt(worker_id, range_key, attempt, env, out)
    }

    fn begin_dial_attempt(
        worker_id: WorkerId,
        range_key: RangeKey,
        attempt: usize,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> Self {
        if env.store.aborted {
            return Self::Done(worker_id);
        }
        let Some(range) = env.store.ranges.get(range_key) else {
            return Self::enter_steal(worker_id, env, out);
        };
        let start = range.process();
        let end = range.end;
        if start >= end {
            return Self::enter_steal(worker_id, env, out);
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

        Self::Dialing(Box::new(WorkerFlow::new(
            worker_id,
            DialingState {
                range_key,
                attempt,
                dial_start: start,
                dial_end: end,
                redirect,
            },
        )))
    }

    fn enter_steal(
        worker_id: WorkerId,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> Self {
        if env.store.aborted || !env.store.multi_enabled {
            return Self::Done(worker_id);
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
            return Self::Done(worker_id);
        };

        match env.store.mode {
            ConnectionMode::SingleConnect => {
                env.store.mode = ConnectionMode::MutiConnect(2);
            }
            ConnectionMode::MutiConnect(ref mut count) => {
                *count += 1;
            }
        }

        Self::enter_dial_with_retries(worker_id, next_key, 0, env, out)
    }
}
