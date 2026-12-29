//! 定长分段工作协程的 Sans-I/O 扁平状态机（[`Worker`] / [`WorkerState`]）。
//!
//! 负责单个并发分段工作者的完整生命周期：
//! - 持有定长元数据 [`FixedMeta`] 并组合底层 [`StreamPump<FixedMeta>`] 原地推进稳态
//!   `Reading <-> PushingWrite` 与看门狗读超时，消除模块循环依赖；
//! - 仅在冷路径建连/重定向（[`DialState`]）与终态失败（[`PureError`]）装箱，保持 [`WorkerState`] 紧凑；
//! - 以 [`CloseDisposition`] 在类型层杜绝 `Err` 与 HTTP/1.1 Keep-Alive 复用并存；
//! - 单点状态转移，彻底消除重复 `mem::replace` 占位匹配；
//! - [`TaskRangeStore::mode`] 基于 `peak_active_workers` 纯函数计算，杜绝模式与峰值计数失同步。

use std::collections::VecDeque;
use std::time::Duration;

use crate::download::interface::DownloadProgress;
use crate::download::result::ConnectionMode;
use crate::pure::config::NormalizedConfig;
use crate::pure::effect::{
    ChunkId, ChunkMeta, Effect, Event, FileId, HookEffect, HopOptions, IdGen, NetEffect, NetEvent,
    RequestId, ResponseHeadEvent, StreamId, StreamReadMode, TimerEffect, TimerEvent, TimerId,
    TimerKind, WireTail, WorkerId, WriteEffect, WriteEvent, WriteHandleId,
};
use crate::pure::error::{PureError, PureIoError, TimeoutStage};
use crate::pure::range_table::{AdvanceOutcome, RangeKey, RangeTable};
use crate::pure::redirect::{RedirectMachine, RedirectStep};
use crate::pure::retry::{ErrorClass, classify_error, compute_retry_backoff};
use crate::pure::schedule::first_align_remain;
use crate::pure::stream_pump::{PumpPhase, StreamPump, TimerTickResult};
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
    /// 当前处于非终态（运行中）的工作者数
    pub active_workers: usize,
    /// 历史峰值并发工作者数（[`Self::mode`] 基于此值纯函数推导）
    pub peak_active_workers: usize,
}

impl TaskRangeStore {
    /// 创建任务区间协作容器。
    pub fn new(initial_downloaded: u64, total_bytes: Option<u64>) -> Self {
        Self {
            ranges: RangeTable::new(),
            pending_ranges: VecDeque::new(),
            dirty_ranges: Vec::new(),
            multi_enabled: false,
            aborted: false,
            downloaded_bytes: initial_downloaded,
            total_bytes,
            active_connections: 0,
            active_workers: 0,
            peak_active_workers: 0,
        }
    }

    /// 根据历史峰值并发工作者数纯函数推导本次任务的连接模式。
    #[inline]
    pub const fn mode(&self) -> ConnectionMode {
        if self.peak_active_workers >= 2 {
            ConnectionMode::MutiConnect(self.peak_active_workers)
        } else {
            ConnectionMode::SingleConnect
        }
    }

    /// 登记一个非终态工作者开始运行，更新峰值并发度。
    #[inline]
    pub fn note_worker_started(&mut self) {
        self.active_workers += 1;
        if self.active_workers > self.peak_active_workers {
            self.peak_active_workers = self.active_workers;
        }
    }

    /// 登记一个工作者到达终态或被取消。
    #[inline]
    pub fn note_worker_finished(&mut self) {
        self.active_workers = self.active_workers.saturating_sub(1);
    }

    /// 登记写盘失败或未落盘的脏区间。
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

// ───────────────────────── 定长流元数据、启动模式、重试策略与收窄事件 ─────────────────────────

/// 单个分段工作状态机的重试语义策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerRetryPolicy {
    /// 首流直连：单流模式不重连；一旦已切入多流或区间已通过 `shrink_end` 合法完成则允许续传/窃取
    DirectFirstStream,
    /// 已握手分段流（如嗅探流或空洞首流）：首次断流后从第 0 次重试起拨号续传
    ResetFromZero,
    /// 正在第 `attempt` 次拨号尝试中（记录本次拨号区间终点 `dial_end`）
    InAttempt { attempt: usize, dial_end: u64 },
}

/// 定长 Range 流的元数据（与 [`StreamPump`] 组合使用，避免 `stream_pump` 反向依赖 `worker`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedMeta {
    pub range_key: RangeKey,
    pub start_pos: u64,
    pub requested_len: u64,
    pub wire_body_bytes: u64,
    pub committed_bytes: u64,
    pub advanced_bytes: u64,
    /// 集中写入调度器已确认成功落盘的最高文件偏移水位（初始等于 `start_pos`）
    pub flushed_offset: u64,
    pub retry_policy: WorkerRetryPolicy,
    pub version: HttpVersion,
    pub connection_close: bool,
    pub has_trailing_bytes: bool,
}

impl FixedMeta {
    /// 纯函数判定该流在写盘全部成功后是否满足 HTTP/1.1 Keep-Alive 复用不变量。
    #[inline]
    pub const fn can_reuse_h1_keep_alive(&self, no_error: bool) -> bool {
        matches!(self.version, HttpVersion::Http11)
            && no_error
            && !self.connection_close
            && !self.has_trailing_bytes
            && self.committed_bytes == self.requested_len
            && self.wire_body_bytes == self.requested_len
    }
}

/// 分段工作状态机的启动参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerInit {
    /// 在已握手响应体流上直接启动（通过 `retry_policy` 区分首流直连与可重试分段流）
    Existing {
        range_key: RangeKey,
        start_pos: u64,
        requested_len: u64,
        stream_id: StreamId,
        version: HttpVersion,
        connection_close: bool,
        retry_policy: WorkerRetryPolicy,
    },
    /// 新建/复用 Range 请求拉取指定活跃区间
    DialRange { range_key: RangeKey },
    /// 无初始区间，直接进入动态窃取循环
    StealOnly,
}

/// 面向 [`Worker`] 的收窄事件枚举（排除 `Fs` 与 `Cancel`，仅保留工作者关心的网络/写入/定时器事件）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerEvent {
    HopResponse {
        req_id: RequestId,
        result: Result<ResponseHeadEvent, PureError>,
    },
    StreamChunk {
        stream_id: StreamId,
        chunk: ChunkMeta,
    },
    StreamEof {
        stream_id: StreamId,
        tail: WireTail,
    },
    StreamError {
        stream_id: StreamId,
        error: PureError,
    },
    ChunkAccepted {
        handle_id: WriteHandleId,
        chunk_id: ChunkId,
        result: Result<(), PureIoError>,
    },
    FlushedUpTo {
        handle_id: WriteHandleId,
        offset: u64,
    },
    HandleClosed {
        handle_id: WriteHandleId,
        result: Result<(), PureIoError>,
    },
    TimerFired {
        timer_id: TimerId,
    },
}

impl TryFrom<Event> for WorkerEvent {
    type Error = Event;

    fn try_from(event: Event) -> Result<Self, Self::Error> {
        match event {
            Event::Net(NetEvent::HopResponse { req_id, result }) => {
                Ok(Self::HopResponse { req_id, result })
            }
            Event::Net(NetEvent::StreamChunk { stream_id, chunk }) => {
                Ok(Self::StreamChunk { stream_id, chunk })
            }
            Event::Net(NetEvent::StreamEof { stream_id, tail }) => {
                Ok(Self::StreamEof { stream_id, tail })
            }
            Event::Net(NetEvent::StreamError { stream_id, error }) => {
                Ok(Self::StreamError { stream_id, error })
            }
            Event::Write(WriteEvent::ChunkAccepted {
                handle_id,
                chunk_id,
                result,
            }) => Ok(Self::ChunkAccepted {
                handle_id,
                chunk_id,
                result,
            }),
            Event::Write(WriteEvent::FlushedUpTo { handle_id, offset }) => {
                Ok(Self::FlushedUpTo { handle_id, offset })
            }
            Event::Write(WriteEvent::HandleClosed { handle_id, result }) => {
                Ok(Self::HandleClosed { handle_id, result })
            }
            Event::Timer(TimerEvent::Fired { timer_id }) => Ok(Self::TimerFired { timer_id }),
            other @ (Event::Fs(_) | Event::Cancel) => Err(other),
        }
    }
}

// ───────────────────────── 紧凑状态枚举与非法组合清除 ─────────────────────────

/// 关闭写入句柄时的后置意图（`Err` 与 HTTP/1.1 Keep-Alive 在类型层严格互斥）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseDisposition {
    /// 流正常收尾：若携带 `Some(stream_id)` 且刷盘成功，则归还空闲 H1 连接池
    Ok { h1_keep_alive: Option<StreamId> },
    /// 流或写盘已失败：等待 `HandleClosed` 后进入重试或致命失败
    Err(PureError),
}

/// 优雅刷盘等待 `HandleClosed` 的状态载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosingState {
    pub range_key: RangeKey,
    pub start_pos: u64,
    pub advanced_bytes: u64,
    pub flushed_offset: u64,
    pub handle_id: WriteHandleId,
    pub retry_policy: WorkerRetryPolicy,
    pub disposition: CloseDisposition,
}

/// 冷路径拨号与多跳重定向状态（仅在建连/重试期装箱一次，不撑大 [`WorkerState`]）。
#[derive(Debug, Clone)]
pub struct DialState {
    pub range_key: RangeKey,
    pub attempt: usize,
    pub dial_start: u64,
    pub dial_end: u64,
    pub redirect: RedirectMachine,
}

/// 指数退避等待状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackoffState {
    pub range_key: RangeKey,
    pub attempt: usize,
    pub timer_id: TimerId,
}

/// 单个分段工作者的紧凑状态枚举（热路径内联、冷路径装箱）。
#[derive(Debug, Clone)]
pub enum WorkerState {
    /// 稳态流式读取/推写入（内联，原地翻转 `PumpPhase`，零逐块堆分配）
    Streaming(StreamPump<FixedMeta>),
    /// 优雅刷盘等待 `HandleClosed`
    Closing(ClosingState),
    /// 指数退避等待定时器
    Backoff(BackoffState),
    /// 拨号与重定向（冷路径装箱）
    Dialing(Box<DialState>),
    /// 正常结束
    Done,
    /// 终态错误（冷路径装箱，取消兄弟时可直接移出）
    Failed(Box<PureError>),
}

/// 扁平化单分段工作者状态机。
#[derive(Debug, Clone)]
pub struct Worker {
    pub id: WorkerId,
    pub state: WorkerState,
}

/// 工作者推进所需的只读/可变环境引用。
pub struct WorkerEnv<'a> {
    pub config: &'a NormalizedConfig,
    pub strategy: &'a DefaultHeaderStrategy,
    pub file_id: FileId,
    pub direct_io_enabled: bool,
    pub store: &'a mut TaskRangeStore,
    pub ids: &'a mut IdGen,
}

struct StreamLaunch {
    range_key: RangeKey,
    start_pos: u64,
    requested_len: u64,
    stream_id: StreamId,
    version: HttpVersion,
    connection_close: bool,
    retry_policy: WorkerRetryPolicy,
}

struct DialErrorCtx {
    worker_id: WorkerId,
    range_key: RangeKey,
    attempt: usize,
    start: u64,
    end: u64,
}

struct StreamErrorCtx {
    worker_id: WorkerId,
    range_key: RangeKey,
    retry_policy: WorkerRetryPolicy,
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
            WorkerInit::Existing {
                range_key,
                start_pos,
                requested_len,
                stream_id,
                version,
                connection_close,
                retry_policy,
            } => enter_stream(
                StreamLaunch {
                    range_key,
                    start_pos,
                    requested_len,
                    stream_id,
                    version,
                    connection_close,
                    retry_policy,
                },
                env,
                out,
            ),
            WorkerInit::DialRange { range_key } => {
                enter_dial_with_retries(id, range_key, 0, env, out)
            }
            WorkerInit::StealOnly => enter_steal(id, env, out),
        };
        if !is_terminal_state(&state) {
            env.store.note_worker_started();
        }
        Self { id, state }
    }

    /// 是否已到达终态（`Done` 或 `Failed`）。
    #[inline]
    pub const fn is_terminal(&self) -> bool {
        is_terminal_state(&self.state)
    }

    /// 若处于失败终态则返回错误引用。
    #[inline]
    pub fn failed_error(&self) -> Option<&PureError> {
        match &self.state {
            WorkerState::Failed(e) => Some(e.as_ref()),
            _ => None,
        }
    }

    /// 若处于失败终态则直接移出装箱错误（并将自身归位为 `Done`），单次匹配且避免 `PureError::clone()`。
    pub fn take_failed_error(&mut self) -> Option<Box<PureError>> {
        match std::mem::replace(&mut self.state, WorkerState::Done) {
            WorkerState::Failed(err) => Some(err),
            other => {
                self.state = other;
                None
            }
        }
    }

    /// 零副作用判断收窄后的 [`WorkerEvent`] 是否匹配当前工作者。
    #[inline]
    pub fn matches_worker_event(&self, event: &WorkerEvent) -> bool {
        match (&self.state, event) {
            (WorkerState::Dialing(dial), WorkerEvent::HopResponse { req_id, .. }) => {
                dial.redirect.active_req() == *req_id
            }
            (
                WorkerState::Streaming(pump),
                WorkerEvent::StreamChunk { stream_id, .. }
                | WorkerEvent::StreamEof { stream_id, .. }
                | WorkerEvent::StreamError { stream_id, .. },
            ) => pump.matches_stream(*stream_id),
            (
                WorkerState::Streaming(pump),
                WorkerEvent::ChunkAccepted {
                    handle_id,
                    chunk_id,
                    ..
                },
            ) => pump.matches_chunk_accepted(*handle_id, *chunk_id),
            (WorkerState::Streaming(pump), WorkerEvent::FlushedUpTo { handle_id, .. }) => {
                pump.core.handle_id == *handle_id
            }
            (
                WorkerState::Closing(closing),
                WorkerEvent::HandleClosed { handle_id, .. }
                | WorkerEvent::FlushedUpTo { handle_id, .. },
            ) => closing.handle_id == *handle_id,
            (WorkerState::Streaming(pump), WorkerEvent::TimerFired { timer_id }) => {
                pump.matches_timer(*timer_id)
            }
            (WorkerState::Backoff(backoff), WorkerEvent::TimerFired { timer_id }) => {
                backoff.timer_id == *timer_id
            }
            (WorkerState::Dialing(dial), WorkerEvent::TimerFired { timer_id }) => {
                dial.redirect.timeout_timer() == Some(*timer_id)
            }
            _ => false,
        }
    }

    /// 取消当前工作者持有的所有在途请求、流、定时器，并中止开放写入句柄。
    ///
    /// 若该工作者存在尚未关闭的写入句柄（`Streaming` 或 `Closing`），
    /// 返回其 [`WriteHandleId`] 以便上层引擎在 `DrainingWriters` 阶段严格等待
    /// [`WriteEvent::HandleClosed`] 到齐后再执行 `SyncFile -> CloseFile`。
    pub fn cancel(
        &mut self,
        store: &mut TaskRangeStore,
        out: &mut Vec<Effect>,
    ) -> Option<WriteHandleId> {
        if self.is_terminal() {
            return None;
        }
        let pending_handle = match &mut self.state {
            WorkerState::Streaming(pump) => {
                store.active_connections = store.active_connections.saturating_sub(1);
                pump.disarm_read_timer(out);
                out.push(Effect::Net(NetEffect::DiscardStream {
                    stream_id: pump.core.stream_id,
                }));
                if pump.meta.advanced_bytes > 0 {
                    let dirty_start = pump.meta.flushed_offset.max(pump.meta.start_pos);
                    store.record_dirty_range(
                        dirty_start,
                        pump.meta.start_pos.saturating_add(pump.meta.advanced_bytes),
                    );
                }
                let handle_id = pump.core.handle_id;
                out.push(Effect::Write(WriteEffect::AbortAndClose { handle_id }));
                Some(handle_id)
            }
            WorkerState::Closing(closing) => {
                if let CloseDisposition::Ok {
                    h1_keep_alive: Some(sid),
                } = &mut closing.disposition
                {
                    let stream_id = *sid;
                    closing.disposition = CloseDisposition::Ok {
                        h1_keep_alive: None,
                    };
                    out.push(Effect::Net(NetEffect::DiscardStream { stream_id }));
                }
                if closing.advanced_bytes > 0 {
                    let dirty_start = closing.flushed_offset.max(closing.start_pos);
                    store.record_dirty_range(
                        dirty_start,
                        closing.start_pos.saturating_add(closing.advanced_bytes),
                    );
                }
                let handle_id = closing.handle_id;
                out.push(Effect::Write(WriteEffect::AbortAndClose { handle_id }));
                Some(handle_id)
            }
            WorkerState::Backoff(backoff) => {
                out.push(Effect::Timer(TimerEffect::Cancel {
                    timer_id: backoff.timer_id,
                }));
                None
            }
            WorkerState::Dialing(dial) => {
                out.extend(dial.redirect.cancel_effects());
                None
            }
            WorkerState::Done | WorkerState::Failed(_) => return None,
        };
        self.state = WorkerState::Done;
        store.note_worker_finished();
        pending_handle
    }

    /// 唯一单点公开事件入口（先检查定向匹配再推进）。
    pub fn handle_event(
        &mut self,
        event: WorkerEvent,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> bool {
        if !self.matches_worker_event(&event) {
            return false;
        }
        self.handle_event_matched(event, env, out)
    }

    /// 供已由上层完成 `matches_worker_event` 路由的调用方（如多流调度）直接推进，避免二次匹配检查。
    pub(crate) fn handle_event_matched(
        &mut self,
        event: WorkerEvent,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) -> bool {
        debug_assert!(self.matches_worker_event(&event));

        // 1. 稳态热路径原地处理（不碰 mem::replace、不搬移 StreamPump<FixedMeta>）
        match (&mut self.state, event) {
            (WorkerState::Streaming(pump), WorkerEvent::StreamChunk { chunk, .. }) => {
                pump.core.read_activity = true;
                pump.meta.wire_body_bytes =
                    pump.meta.wire_body_bytes.saturating_add(chunk.wire_len as u64);
                pump.meta.has_trailing_bytes |= chunk.tail.has_trailing_bytes();

                if chunk.len == 0 {
                    self.close_after_zero_accepted_chunk(chunk.id, env, out);
                    return true;
                }

                let (accepted, finished) = match env.store.ranges.advance_range(pump.meta.range_key, chunk.len) {
                    AdvanceOutcome::Advanced { accepted, finished } => (accepted, finished),
                    AdvanceOutcome::StaleKey => (0, true),
                };
                pump.meta.advanced_bytes = pump.meta.advanced_bytes.saturating_add(accepted);

                if accepted > 0 {
                    pump.begin_push(chunk.id, accepted as usize, finished, out);
                    return true;
                }

                self.close_after_zero_accepted_chunk(chunk.id, env, out);
                true
            }
            (
                WorkerState::Streaming(pump),
                WorkerEvent::ChunkAccepted {
                    result: Ok(()), ..
                },
            ) => {
                let PumpPhase::PushingWrite {
                    accepted,
                    finish_after_accept,
                    ..
                } = pump.core.phase
                else {
                    return false;
                };
                let accepted_u64 = u64::from(accepted);
                pump.meta.committed_bytes = pump.meta.committed_bytes.saturating_add(accepted_u64);
                pump.consume_first_align(accepted);
                env.store.advance_progress(accepted_u64);

                let remain = env.store.ranges.remaining(pump.meta.range_key);
                if !finish_after_accept && !env.store.aborted && remain > 0 {
                    issue_fixed_read(pump, remain, env, out);
                    return true;
                }

                self.swap_state(env, |state, env| match state {
                    WorkerState::Streaming(pump) => enter_closing(pump, None, env.store, out),
                    other => other,
                });
                true
            }
            (WorkerState::Streaming(pump), WorkerEvent::FlushedUpTo { offset, .. }) => {
                pump.meta.flushed_offset = pump.meta.flushed_offset.max(offset);
                true
            }
            (WorkerState::Closing(closing), WorkerEvent::FlushedUpTo { offset, .. }) => {
                closing.flushed_offset = closing.flushed_offset.max(offset);
                true
            }
            (WorkerState::Streaming(pump), WorkerEvent::TimerFired { timer_id }) => {
                match pump.on_read_timer(timer_id, env.config.read_timeout, env.ids, out) {
                    TimerTickResult::Ignored => false,
                    TimerTickResult::Handled => true,
                    TimerTickResult::TimedOut => {
                        self.swap_state(env, |state, env| match state {
                            WorkerState::Streaming(pump) => enter_closing(
                                pump,
                                Some(PureError::Timeout {
                                    stage: TimeoutStage::FixedBody,
                                }),
                                env.store,
                                out,
                            ),
                            other => other,
                        });
                        true
                    }
                }
            }
            (WorkerState::Dialing(dial), WorkerEvent::HopResponse { req_id, result }) => {
                let ids = &mut *env.ids;
                let step = dial
                    .redirect
                    .on_hop_response(req_id, result, || ids.next_req(), out);
                match step {
                    None | Some(RedirectStep::Continue) => true,
                    Some(RedirectStep::Failed(err)) => {
                        let wid = self.id;
                        self.swap_state(env, |state, env| match state {
                            WorkerState::Dialing(dial) => handle_dial_error(
                                DialErrorCtx {
                                    worker_id: wid,
                                    range_key: dial.range_key,
                                    attempt: dial.attempt,
                                    start: dial.dial_start,
                                    end: dial.dial_end,
                                },
                                err,
                                env,
                                out,
                            ),
                            other => other,
                        });
                        true
                    }
                    Some(RedirectStep::Completed(done)) => {
                        let wid = self.id;
                        self.swap_state(env, |state, env| match state {
                            WorkerState::Dialing(dial) => {
                                let check = done.response.with_httparse_headers(|raw_hdrs| {
                                    env.strategy.check_part_header(
                                        dial.dial_start,
                                        dial.dial_end,
                                        done.response.status,
                                        raw_hdrs,
                                    )
                                });
                                match check {
                                    Ok(()) => enter_stream(
                                        StreamLaunch {
                                            range_key: dial.range_key,
                                            start_pos: dial.dial_start,
                                            requested_len: dial.dial_end - dial.dial_start,
                                            stream_id: done.response.stream_id,
                                            version: done.response.version,
                                            connection_close: done.response.connection_close,
                                            retry_policy: WorkerRetryPolicy::InAttempt {
                                                attempt: dial.attempt,
                                                dial_end: dial.dial_end,
                                            },
                                        },
                                        env,
                                        out,
                                    ),
                                    Err(header_err) => {
                                        out.push(Effect::Net(NetEffect::DiscardStream {
                                            stream_id: done.response.stream_id,
                                        }));
                                        handle_dial_error(
                                            DialErrorCtx {
                                                worker_id: wid,
                                                range_key: dial.range_key,
                                                attempt: dial.attempt,
                                                start: dial.dial_start,
                                                end: dial.dial_end,
                                            },
                                            PureError::from(header_err),
                                            env,
                                            out,
                                        )
                                    }
                                }
                            }
                            other => other,
                        });
                        true
                    }
                }
            }
            // 2. 其余必然跨状态转移的事件统一交由值函数 transition_state
            (_, ev) => {
                let wid = self.id;
                self.swap_state(env, |state, env| {
                    transition_state(wid, state, ev, env, out)
                });
                true
            }
        }
    }

    /// 回收空块或过期键对应的零接收块，并按当前区间剩余量决定正常收尾还是提前 EOF 错误。
    fn close_after_zero_accepted_chunk(
        &mut self,
        chunk_id: ChunkId,
        env: &mut WorkerEnv<'_>,
        out: &mut Vec<Effect>,
    ) {
        out.push(Effect::Write(WriteEffect::RecycleChunk { chunk_id }));
        self.swap_state(env, |state, env| match state {
            WorkerState::Streaming(pump) => {
                let cur_rem = env.store.ranges.remaining(pump.meta.range_key);
                let err = if cur_rem == 0 {
                    None
                } else {
                    Some(PureError::UnexpectedEof {
                        expected: pump.meta.requested_len,
                        actual: pump.meta.requested_len.saturating_sub(cur_rem),
                    })
                };
                enter_closing(pump, err, env.store, out)
            }
            other => other,
        });
    }

    /// 唯一单点状态替换（按值消费旧状态并同步维护 `active_workers` 计数）。
    #[inline]
    fn swap_state(
        &mut self,
        env: &mut WorkerEnv<'_>,
        f: impl FnOnce(WorkerState, &mut WorkerEnv<'_>) -> WorkerState,
    ) {
        let was_terminal = self.is_terminal();
        let prev = std::mem::replace(&mut self.state, WorkerState::Done);
        let next = f(prev, env);
        let now_terminal = is_terminal_state(&next);
        self.state = next;
        if !was_terminal && now_terminal {
            env.store.note_worker_finished();
        }
    }
}

#[inline]
const fn is_terminal_state(state: &WorkerState) -> bool {
    matches!(state, WorkerState::Done | WorkerState::Failed(_))
}

// ───────────────────────── 纯值跨状态转移函数 ─────────────────────────

fn transition_state(
    worker_id: WorkerId,
    state: WorkerState,
    ev: WorkerEvent,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    match (state, ev) {
        (WorkerState::Streaming(mut pump), WorkerEvent::StreamEof { tail, .. }) => {
            pump.meta.has_trailing_bytes |= tail.has_trailing_bytes();
            let cur_rem = env.store.ranges.remaining(pump.meta.range_key);
            let err = if cur_rem == 0 {
                None
            } else {
                Some(PureError::UnexpectedEof {
                    expected: pump.meta.requested_len,
                    actual: pump.meta.requested_len.saturating_sub(cur_rem),
                })
            };
            enter_closing(pump, err, env.store, out)
        }
        (WorkerState::Streaming(pump), WorkerEvent::StreamError { error, .. }) => {
            enter_closing(pump, Some(error), env.store, out)
        }
        (
            WorkerState::Streaming(pump),
            WorkerEvent::ChunkAccepted {
                result: Err(io_err),
                ..
            },
        ) => enter_closing(pump, Some(PureError::Io(io_err)), env.store, out),
        (WorkerState::Closing(closing), WorkerEvent::HandleClosed { result, .. }) => {
            finish_closing(worker_id, closing, result, env, out)
        }
        (WorkerState::Backoff(backoff), WorkerEvent::TimerFired { .. }) => {
            begin_dial_attempt(worker_id, backoff.range_key, backoff.attempt, env, out)
        }
        (WorkerState::Dialing(mut dial), WorkerEvent::TimerFired { timer_id }) => {
            if let Some(RedirectStep::Failed(err)) = dial.redirect.on_timer_fired(timer_id, out) {
                handle_dial_error(
                    DialErrorCtx {
                        worker_id,
                        range_key: dial.range_key,
                        attempt: dial.attempt,
                        start: dial.dial_start,
                        end: dial.dial_end,
                    },
                    err,
                    env,
                    out,
                )
            } else {
                WorkerState::Dialing(dial)
            }
        }
        (other, _) => other,
    }
}

// ───────────────────────── 内部状态转换纯逻辑 ─────────────────────────

fn enter_stream(launch: StreamLaunch, env: &mut WorkerEnv<'_>, out: &mut Vec<Effect>) -> WorkerState {
    let handle_id = env.ids.next_write_handle();
    env.store.active_connections += 1;
    out.push(Effect::Write(WriteEffect::OpenHandle {
        handle_id,
        file_id: env.file_id,
        start_offset: launch.start_pos,
        direct_io_enabled: env.direct_io_enabled,
    }));

    let align_rem = first_align_remain(launch.start_pos, env.config.buffer_size) as u16;
    let mut pump = StreamPump::new(
        launch.stream_id,
        handle_id,
        align_rem,
        FixedMeta {
            range_key: launch.range_key,
            start_pos: launch.start_pos,
            requested_len: launch.requested_len,
            wire_body_bytes: 0,
            committed_bytes: 0,
            advanced_bytes: 0,
            flushed_offset: launch.start_pos,
            retry_policy: launch.retry_policy,
            version: launch.version,
            connection_close: launch.connection_close,
            has_trailing_bytes: false,
        },
    );

    let remain = env.store.ranges.remaining(launch.range_key);
    if env.store.aborted || remain == 0 {
        return enter_closing(pump, None, env.store, out);
    }

    issue_fixed_read(&mut pump, remain, env, out);
    WorkerState::Streaming(pump)
}

fn issue_fixed_read(
    pump: &mut StreamPump<FixedMeta>,
    remain: u64,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) {
    let buf_size = env.config.buffer_size;
    let (want, is_exact_tail) = if pump.core.first_align_remain > 0 {
        let need = remain.min(u64::from(pump.core.first_align_remain)) as usize;
        (need, remain <= need as u64)
    } else {
        let need = remain.min(buf_size as u64) as usize;
        (need, remain <= buf_size as u64)
    };

    pump.begin_read(
        want,
        is_exact_tail,
        StreamReadMode::FixedRange,
        env.config.read_timeout,
        env.ids,
        out,
    );
}

fn enter_closing(
    mut pump: StreamPump<FixedMeta>,
    pending_err: Option<PureError>,
    store: &mut TaskRangeStore,
    out: &mut Vec<Effect>,
) -> WorkerState {
    pump.disarm_read_timer(out);
    store.active_connections = store.active_connections.saturating_sub(1);

    let disposition = match pending_err {
        Some(err) => {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: pump.core.stream_id,
            }));
            CloseDisposition::Err(err)
        }
        None => {
            if pump.meta.can_reuse_h1_keep_alive(true) {
                CloseDisposition::Ok {
                    h1_keep_alive: Some(pump.core.stream_id),
                }
            } else {
                out.push(Effect::Net(NetEffect::DiscardStream {
                    stream_id: pump.core.stream_id,
                }));
                CloseDisposition::Ok {
                    h1_keep_alive: None,
                }
            }
        }
    };

    out.push(Effect::Write(WriteEffect::FlushAndClose {
        handle_id: pump.core.handle_id,
    }));

    WorkerState::Closing(ClosingState {
        range_key: pump.meta.range_key,
        start_pos: pump.meta.start_pos,
        advanced_bytes: pump.meta.advanced_bytes,
        flushed_offset: pump.meta.flushed_offset,
        handle_id: pump.core.handle_id,
        retry_policy: pump.meta.retry_policy,
        disposition,
    })
}

fn finish_closing(
    worker_id: WorkerId,
    closing: ClosingState,
    result: Result<(), PureIoError>,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    let write_failed =
        result.is_err() || matches!(&closing.disposition, CloseDisposition::Err(PureError::Io(_)));
    if write_failed && closing.advanced_bytes > 0 {
        let dirty_start = closing.flushed_offset.max(closing.start_pos);
        env.store.record_dirty_range(
            dirty_start,
            closing.start_pos.saturating_add(closing.advanced_bytes),
        );
    }

    let outcome = match closing.disposition {
        CloseDisposition::Ok { h1_keep_alive } => {
            if let Some(stream_id) = h1_keep_alive {
                if result.is_ok() {
                    out.push(Effect::Net(NetEffect::ReturnIdleH1 { stream_id }));
                } else {
                    out.push(Effect::Net(NetEffect::DiscardStream { stream_id }));
                }
            }
            result.map_err(PureError::Io)
        }
        CloseDisposition::Err(err) => Err(err),
    };

    match outcome {
        Ok(()) => enter_steal(worker_id, env, out),
        Err(err) => handle_stream_error(
            StreamErrorCtx {
                worker_id,
                range_key: closing.range_key,
                retry_policy: closing.retry_policy,
            },
            err,
            env,
            out,
        ),
    }
}

fn handle_stream_error(
    ctx: StreamErrorCtx,
    err: PureError,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    let max_attempts = env.config.max_retries.saturating_add(1);
    match ctx.retry_policy {
        WorkerRetryPolicy::DirectFirstStream => {
            if classify_error(&err) == ErrorClass::Retryable && !env.store.aborted {
                if env.store.ranges.remaining(ctx.range_key) == 0 {
                    // 区间已被 shrink_end 合法完成（例如嗅探在 p1 == probe_start 处缩减了区间），
                    // 余尾断流不应误杀整任务，平滑转入动态窃取/结束。
                    out.push(Effect::Hook(HookEffect::RecordNonFatalError(Box::new(err))));
                    return enter_steal(ctx.worker_id, env, out);
                }
                if env.store.multi_enabled {
                    out.push(Effect::Hook(HookEffect::RecordNonFatalError(Box::new(err))));
                    return enter_dial_with_retries(ctx.worker_id, ctx.range_key, 0, env, out);
                }
            }
            env.store.aborted = true;
            WorkerState::Failed(Box::new(err))
        }
        WorkerRetryPolicy::ResetFromZero => {
            if classify_error(&err) == ErrorClass::Fatal {
                env.store.aborted = true;
                return WorkerState::Failed(Box::new(err));
            }
            out.push(Effect::Hook(HookEffect::RecordNonFatalError(Box::new(err))));
            if env.store.ranges.remaining(ctx.range_key) > 0 {
                enter_dial_with_retries(ctx.worker_id, ctx.range_key, 0, env, out)
            } else {
                enter_steal(ctx.worker_id, env, out)
            }
        }
        WorkerRetryPolicy::InAttempt { attempt, dial_end } => {
            if classify_error(&err) == ErrorClass::Fatal {
                env.store.aborted = true;
                return WorkerState::Failed(Box::new(err));
            }
            let last_err_msg = err.to_string();
            out.push(Effect::Hook(HookEffect::RecordNonFatalError(Box::new(err))));
            let Some(range) = env.store.ranges.get(ctx.range_key) else {
                return enter_steal(ctx.worker_id, env, out);
            };
            if attempt_exhausted(attempt, max_attempts) {
                env.store.aborted = true;
                return WorkerState::Failed(Box::new(PureError::RetriesExhausted {
                    start: range.process(),
                    end: range.end().max(dial_end),
                    last_error: last_err_msg,
                }));
            }
            enter_dial_with_retries(ctx.worker_id, ctx.range_key, attempt + 1, env, out)
        }
    }
}

fn handle_dial_error(
    ctx: DialErrorCtx,
    err: PureError,
    env: &mut WorkerEnv<'_>,
    out: &mut Vec<Effect>,
) -> WorkerState {
    let max_attempts = env.config.max_retries.saturating_add(1);
    if classify_error(&err) == ErrorClass::Fatal {
        env.store.aborted = true;
        return WorkerState::Failed(Box::new(err));
    }
    let last_err_msg = err.to_string();
    out.push(Effect::Hook(HookEffect::RecordNonFatalError(Box::new(err))));
    if attempt_exhausted(ctx.attempt, max_attempts) {
        let (start, end) = env
            .store
            .ranges
            .get(ctx.range_key)
            .map_or((ctx.start, ctx.end), |r| (r.process(), r.end()));
        env.store.aborted = true;
        return WorkerState::Failed(Box::new(PureError::RetriesExhausted {
            start,
            end,
            last_error: last_err_msg,
        }));
    }
    enter_dial_with_retries(ctx.worker_id, ctx.range_key, ctx.attempt + 1, env, out)
}

#[inline]
const fn attempt_exhausted(attempt: usize, max_attempts: usize) -> bool {
    attempt.saturating_add(1) >= max_attempts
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
        let Some(range) = env.store.ranges.get(range_key) else {
            // 区间已被合法完成或缩减移除，不得伪造 [0, 0) RetriesExhausted
            return enter_steal(worker_id, env, out);
        };
        env.store.aborted = true;
        return WorkerState::Failed(Box::new(PureError::RetriesExhausted {
            start: range.process(),
            end: range.end(),
            last_error: "分段重试次数已耗尽".to_string(),
        }));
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
            return WorkerState::Backoff(BackoffState {
                range_key,
                attempt,
                timer_id,
            });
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
    let end = range.end();
    if start >= end {
        return enter_steal(worker_id, env, out);
    }

    let (url, headers) = env.strategy.build_part_header(start, end);
    let req_id = env.ids.next_req();
    let timeout = env
        .config
        .connect_timeout
        .map(|dur| (env.ids.next_timer(), dur));
    let (redirect, effs) = RedirectMachine::start(
        url,
        headers,
        true,
        HopOptions::from_config(env.config),
        env.config.max_redirects,
        req_id,
        timeout,
    );
    out.extend(effs);

    WorkerState::Dialing(Box::new(DialState {
        range_key,
        attempt,
        dial_start: start,
        dial_end: end,
        redirect,
    }))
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

    enter_dial_with_retries(worker_id, next_key, 0, env, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pure::config::PureDownloadConfig;
    use crate::transport::header_praser::{HeaderStrategy, PackedTaskMeta};

    fn test_strategy() -> DefaultHeaderStrategy {
        let packed = PackedTaskMeta::new("https://example.test/file.bin".parse().unwrap());
        let uri: http::Uri = "https://example.test/file.bin".parse().unwrap();
        let hdrs = [
            httparse::Header {
                name: "Content-Length",
                value: b"65536",
            },
            httparse::Header {
                name: "Accept-Ranges",
                value: b"bytes",
            },
        ];
        DefaultHeaderStrategy::from_full_response_header(packed, uri.clone(), uri, 200, &hdrs)
            .unwrap()
    }

    #[test]
    fn unexpected_eof_reports_actual_received_bytes() {
        let config = NormalizedConfig::from(PureDownloadConfig {
            max_retries: 0,
            ..Default::default()
        });
        let strategy = test_strategy();
        let mut store = TaskRangeStore::new(0, Some(16_384));
        let key = store.ranges.insert_range(0, 16_384).unwrap();
        let mut ids = IdGen::new();
        let mut out = Vec::new();
        let mut env = WorkerEnv {
            config: &config,
            strategy: &strategy,
            file_id: FileId(1),
            direct_io_enabled: true,
            store: &mut store,
            ids: &mut ids,
        };
        let wid = env.ids.next_worker();
        let mut w = Worker::start(
            wid,
            WorkerInit::Existing {
                range_key: key,
                start_pos: 0,
                requested_len: 16_384,
                stream_id: StreamId(1),
                version: HttpVersion::Http2,
                connection_close: false,
                retry_policy: WorkerRetryPolicy::DirectFirstStream,
            },
            &mut env,
            &mut out,
        );
        let handle_id = out
            .iter()
            .find_map(|e| match e {
                Effect::Write(WriteEffect::OpenHandle { handle_id, .. }) => Some(*handle_id),
                _ => None,
            })
            .unwrap();
        out.clear();

        // 收到 4096 字节并确认落盘，随后遭遇提前 EOF
        assert!(w.handle_event(
            WorkerEvent::StreamChunk {
                stream_id: StreamId(1),
                chunk: ChunkMeta::exact(ChunkId(1), 4096),
            },
            &mut env,
            &mut out,
        ));
        assert!(w.handle_event(
            WorkerEvent::ChunkAccepted {
                handle_id,
                chunk_id: ChunkId(1),
                result: Ok(()),
            },
            &mut env,
            &mut out,
        ));
        assert!(w.handle_event(
            WorkerEvent::StreamEof {
                stream_id: StreamId(1),
                tail: WireTail::Clean,
            },
            &mut env,
            &mut out,
        ));
        assert!(w.handle_event(
            WorkerEvent::HandleClosed {
                handle_id,
                result: Ok(()),
            },
            &mut env,
            &mut out,
        ));

        assert_eq!(
            w.failed_error(),
            Some(&PureError::UnexpectedEof {
                expected: 16_384,
                actual: 4096,
            })
        );
        assert_eq!(env.store.active_workers, 0);
    }

    #[test]
    fn fixed_stream_zero_len_chunk_triggers_unexpected_eof_and_recycles_chunk() {
        let config = NormalizedConfig::from(PureDownloadConfig {
            max_retries: 0,
            ..Default::default()
        });
        let strategy = test_strategy();
        let mut store = TaskRangeStore::new(0, Some(16_384));
        let key = store.ranges.insert_range(0, 16_384).unwrap();
        let mut ids = IdGen::new();
        let mut out = Vec::new();
        let mut env = WorkerEnv {
            config: &config,
            strategy: &strategy,
            file_id: FileId(1),
            direct_io_enabled: true,
            store: &mut store,
            ids: &mut ids,
        };
        let wid = env.ids.next_worker();
        let mut w = Worker::start(
            wid,
            WorkerInit::Existing {
                range_key: key,
                start_pos: 0,
                requested_len: 16_384,
                stream_id: StreamId(1),
                version: HttpVersion::Http2,
                connection_close: false,
                retry_policy: WorkerRetryPolicy::DirectFirstStream,
            },
            &mut env,
            &mut out,
        );
        let handle_id = out
            .iter()
            .find_map(|e| match e {
                Effect::Write(WriteEffect::OpenHandle { handle_id, .. }) => Some(*handle_id),
                _ => None,
            })
            .unwrap();
        out.clear();

        assert!(w.handle_event(
            WorkerEvent::StreamChunk {
                stream_id: StreamId(1),
                chunk: ChunkMeta::exact(ChunkId(99), 0),
            },
            &mut env,
            &mut out,
        ));
        assert!(out.iter().any(|e| matches!(
            e,
            Effect::Write(WriteEffect::RecycleChunk {
                chunk_id: ChunkId(99)
            })
        )));
        assert!(w.handle_event(
            WorkerEvent::HandleClosed {
                handle_id,
                result: Ok(()),
            },
            &mut env,
            &mut out,
        ));
        assert_eq!(
            w.failed_error(),
            Some(&PureError::UnexpectedEof {
                expected: 16_384,
                actual: 0,
            })
        );
        assert!(!env.store.ranges.is_empty(), "未完成区间不得被错误移除");
    }

    #[test]
    fn peak_active_workers_tracks_real_concurrency_not_steal_count() {
        let mut store = TaskRangeStore::new(0, Some(65_536));
        assert_eq!(store.mode(), ConnectionMode::SingleConnect);

        // 仅 1 个工作者串行执行多个区间，始终保持 SingleConnect
        store.note_worker_started();
        assert_eq!(store.peak_active_workers, 1);
        assert_eq!(store.mode(), ConnectionMode::SingleConnect);
        store.note_worker_finished();
        store.note_worker_started();
        assert_eq!(store.peak_active_workers, 1);
        assert_eq!(store.mode(), ConnectionMode::SingleConnect);

        // 并发出现第 2、第 3 个工作者时，记录峰值并发度 3
        store.note_worker_started();
        store.note_worker_started();
        assert_eq!(store.peak_active_workers, 3);
        assert_eq!(store.mode(), ConnectionMode::MutiConnect(3));
        store.note_worker_finished();
        store.note_worker_finished();
        store.note_worker_finished();
        assert_eq!(store.active_workers, 0);
        assert_eq!(store.mode(), ConnectionMode::MutiConnect(3));
    }

    #[test]
    fn retries_exhausted_reports_current_range_progress_and_never_drops_range() {
        let config = NormalizedConfig::from(PureDownloadConfig {
            max_retries: 0,
            ..Default::default()
        });
        let strategy = test_strategy();
        let mut store = TaskRangeStore::new(0, Some(16_384));
        let key = store.ranges.insert_range(0, 16_384).unwrap();
        // 模拟前 4096 字节已推进
        let _ = store.ranges.advance_range(key, 4096);
        let mut ids = IdGen::new();
        let mut out = Vec::new();
        let mut env = WorkerEnv {
            config: &config,
            strategy: &strategy,
            file_id: FileId(1),
            direct_io_enabled: false,
            store: &mut store,
            ids: &mut ids,
        };
        let state = enter_dial_with_retries(WorkerId(1), key, 1, &mut env, &mut out);
        match state {
            WorkerState::Failed(err) => {
                assert!(matches!(
                    err.as_ref(),
                    PureError::RetriesExhausted {
                        start: 4096,
                        end: 16_384,
                        ..
                    }
                ));
            }
            other => panic!("expected RetriesExhausted failure, got {other:?}"),
        }
        assert!(env.store.aborted);

        // P1-8: 若区间已移除，触达 attempt >= max_attempts 必须转为 Done/窃取而非伪造 [0, 0) 报错
        env.store.aborted = false;
        env.store.ranges.shrink_end(key, 4096);
        let state_removed = enter_dial_with_retries(WorkerId(1), key, 1, &mut env, &mut out);
        assert!(matches!(state_removed, WorkerState::Done));
        assert!(!env.store.aborted);
    }
}
