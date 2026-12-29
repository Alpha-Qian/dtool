//! 统一 Sans-I/O 单任务下载引擎门面（[`DownloadEngine`]）。
//!
//! 采用扁平壳 + 阶段独占状态树（`TaskState`）设计：
//! - `DownloadEngine` 仅含 3 个字段（`NormalizedConfig`、`IdGen`、`Option<TaskState>`），零跨阶段 `Option` 汤；
//! - 零 `.expect()`、零 `"http://invalid"` 哨兵、零死字段 `first_err`；
//! - 未知长度流复用 [`StreamPump<UnknownMeta>`]，与定长流共享同一份看门狗与背压逻辑；
//! - 所有“文件已打开”的失败或取消（含 `SettingFileLen`）统一走 [`ClosingFileState`]，严格等待 `FsEvent::FileClosed`。

use std::path::Path;

use crate::download::interface::DownloadProgress;
use crate::download::result::{ConnectionMode, DownloadReport};
use crate::pure::config::{NormalizedConfig, OutputTarget, PureDownloadConfig};
use crate::pure::effect::{
    Effect, Event, FileId, FsEffect, FsEvent, HookEffect, HopOptions, IdGen, NetEffect, NetEvent,
    StreamId, TimerEvent, WriteEffect, WriteEvent, WriteHandleId,
};
use crate::pure::error::{
    PureError, PureIoError, PureTaskFailure, PureTaskInitedError, PureTaskUninitedError,
};
use crate::pure::redirect::{RedirectCompleted, RedirectMachine, RedirectStep};
use crate::pure::resume::{
    PartFileMode, ResumeTargetProbe, build_failure_checkpoint, collect_unfinished_ranges,
    is_local_resume_file_valid, part_file_path, required_resume_file_len, resolve_output_path,
    resolve_working_path,
};
use crate::pure::schedule::{first_align_remain, plan_aligned_segments, plan_post_sniff_cutoff};
use crate::pure::stream_pump::{PumpPhase, StreamPump, TimerTickResult, UnknownMeta, UnknownReadMode};
pub use crate::pure::task_flow::EnginePhase;
use crate::pure::task_flow::{
    CloseThen, ClosingFileState, ClosingFileStep, HandshakeState, LocalCheckState, LocalCheckStep,
    MultiRunState, OpenedInfo, PrepareMode, PrepareState, PrepareStep, SingleRunState, SniffState,
    UnknownRunState, UnknownRunSub, UnvalidatedState,
};
use crate::pure::worker::{TaskRangeStore, Worker, WorkerEnv, WorkerEvent, WorkerInit};
use crate::transport::header_praser::{
    DefaultHeaderStrategy, HeaderError, HeaderStrategy, PackedTaskMeta,
};
use crate::transport::interface::HttpVersion;

/// 顶层唯一状态树：每个阶段严格独占自身合法数据，大载荷装箱保证按值移动廉价。
#[derive(Debug, Clone)]
enum TaskState {
    Unvalidated(Box<UnvalidatedState>),
    LocalFileCheck(Box<LocalCheckState>),
    Handshaking(Box<HandshakeState>),
    PreparingFile(Box<PrepareState>),
    RunningUnknown(Box<UnknownRunState>),
    RunningSingle(Box<SingleRunState>),
    Sniffing(Box<SniffState>),
    RunningMulti(Box<MultiRunState>),
    /// 统一落盘收尾：`SyncFile` -> `CloseFile` ->（可选 `RenameFile`）-> `Completed` / `Failed`
    ClosingFile(Box<ClosingFileState>),
    Completed(Box<DownloadReport>),
    Failed(PureTaskFailure),
}

impl TaskState {
    /// 全量穷举映射宏观阶段标签（无 `_` 通配，增删状态时由编译器强校验）。
    #[inline]
    fn phase(&self) -> EnginePhase {
        match self {
            Self::Unvalidated(_) => EnginePhase::Unvalidated,
            Self::LocalFileCheck(_) => EnginePhase::LocalFileCheck,
            Self::Handshaking(_) => EnginePhase::Handshaking,
            Self::PreparingFile(_) => EnginePhase::PreparingFile,
            Self::RunningUnknown(_) => EnginePhase::RunningUnknownLength,
            Self::RunningSingle(_) => EnginePhase::RunningSingle,
            Self::Sniffing(_) => EnginePhase::Sniffing,
            Self::RunningMulti(_) => EnginePhase::RunningMulti,
            Self::ClosingFile(c) => c.engine_phase(),
            Self::Completed(_) => EnginePhase::Completed,
            Self::Failed(_) => EnginePhase::Failed,
        }
    }

    #[inline]
    const fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed(_) | Self::Failed(_))
    }
}

/// 统一 Sans-I/O 单任务下载状态机。
#[derive(Debug, Clone)]
pub struct DownloadEngine {
    config: NormalizedConfig,
    ids: IdGen,
    /// 仅在同步状态转移闭包执行瞬间为 `None`，对外永不可见
    state: Option<TaskState>,
}

impl DownloadEngine {
    /// 创建一个新的未启动下载引擎实例（构造时即完成配置规范化）。
    pub fn new(
        config: PureDownloadConfig,
        packed: PackedTaskMeta,
        output: OutputTarget,
    ) -> Self {
        Self {
            config: NormalizedConfig::from(config),
            ids: IdGen::new(),
            state: Some(TaskState::Unvalidated(Box::new(UnvalidatedState {
                packed,
                output,
            }))),
        }
    }

    /// 查看引擎当前所处的宏观阶段。
    #[inline]
    pub fn phase(&self) -> EnginePhase {
        match self.state.as_ref() {
            Some(state) => state.phase(),
            None => EnginePhase::Failed,
        }
    }

    /// 只读访问引擎已规范化的配置（供外层运行时初始化缓冲池、写入调度器与协议超时）。
    #[inline]
    pub const fn config(&self) -> &NormalizedConfig {
        &self.config
    }

    /// 引擎是否已进入终态（`Completed` 或 `Failed`）。
    #[inline]
    pub fn is_terminal(&self) -> bool {
        self.state.as_ref().is_none_or(TaskState::is_terminal)
    }

    /// 零副作用查询当前下载进度快照。
    #[inline]
    pub fn progress(&self) -> Option<DownloadProgress> {
        let state = self.state.as_ref()?;
        match state {
            TaskState::RunningUnknown(u) => {
                let (written, active) = match &u.sub {
                    UnknownRunSub::Streaming(pump) => (pump.meta.total_written, 1),
                    UnknownRunSub::ClosingWriter { total_written, .. } => (*total_written, 0),
                };
                Some(DownloadProgress {
                    downloaded_bytes: u.opened.start_offset + written,
                    total_bytes: None,
                    active_connections: active,
                })
            }
            TaskState::RunningSingle(s) => Some(s.store.progress()),
            TaskState::Sniffing(s) => Some(s.store.progress()),
            TaskState::RunningMulti(m) => Some(m.store.progress()),
            TaskState::ClosingFile(c) => c.completing_total_bytes().map(|total_bytes| {
                DownloadProgress {
                    downloaded_bytes: total_bytes,
                    total_bytes: Some(total_bytes),
                    active_connections: 0,
                }
            }),
            TaskState::Completed(report) => Some(DownloadProgress {
                downloaded_bytes: report.total_bytes,
                total_bytes: Some(report.total_bytes),
                active_connections: 0,
            }),
            TaskState::Unvalidated(_)
            | TaskState::LocalFileCheck(_)
            | TaskState::Handshaking(_)
            | TaskState::PreparingFile(_)
            | TaskState::Failed(_) => None,
        }
    }

    /// 启动下载引擎（仅在 `Unvalidated` 态有效），将首批生成的副作用追加到 `out`。
    pub fn start_into(&mut self, out: &mut Vec<Effect>) {
        let Some(state) = self.state.take() else {
            return;
        };
        let next = match state {
            TaskState::Unvalidated(unvalidated) => {
                start_unvalidated(*unvalidated, &self.config, &mut self.ids, out)
            }
            other => other,
        };
        self.state = Some(next);
    }

    /// 启动下载引擎的便捷版本：分配单个 `Vec<Effect>` 返回。
    pub fn start(&mut self) -> Vec<Effect> {
        let mut emitted = Vec::new();
        self.start_into(&mut emitted);
        emitted
    }

    /// 向引擎喂入一条外部完成事件，同步推进状态机并将新产生的副作用追加到 `out`。
    pub fn handle_event_into(&mut self, event: Event, out: &mut Vec<Effect>) {
        let Some(state) = self.state.take() else {
            return;
        };
        let (next, consumed) = step_state(state, event, &self.config, &mut self.ids, out);
        self.state = Some(next);
        let _ = consumed;
    }

    /// 向引擎喂入一条外部完成事件的便捷版本。
    pub fn handle_event(&mut self, event: Event) -> Vec<Effect> {
        let mut emitted = Vec::new();
        self.handle_event_into(event, &mut emitted);
        emitted
    }

    /// 在到达终态后消费引擎并提取最终结果；若尚未到达终态则返回 `Err(self)`。
    #[allow(clippy::result_large_err)]
    pub fn into_outcome(mut self) -> Result<Result<DownloadReport, PureTaskFailure>, Self> {
        match self.state.take() {
            Some(TaskState::Completed(report)) => Ok(Ok(*report)),
            Some(TaskState::Failed(failure)) => Ok(Err(failure)),
            other => {
                self.state = other;
                Err(self)
            }
        }
    }
}

// ───────────────────────── 顶层单点事件分派 ─────────────────────────

fn step_state(
    state: TaskState,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    if matches!(event, Event::Cancel) {
        return (handle_cancel(state, ids, out), true);
    }

    let stray_chunk = match &event {
        Event::Net(NetEvent::StreamChunk { chunk, .. }) => Some(chunk.id),
        _ => None,
    };
    let stray_stream = match &event {
        Event::Net(NetEvent::HopResponse {
            result: Ok(head), ..
        }) => Some(head.stream_id),
        _ => None,
    };

    let (next, consumed) = match state {
        s @ (TaskState::Unvalidated(_) | TaskState::Completed(_) | TaskState::Failed(_)) => {
            (s, false)
        }
        TaskState::LocalFileCheck(lc) => handle_local_check(lc, event, config, ids, out),
        TaskState::Handshaking(hs) => handle_handshaking(hs, event, config, ids, out),
        TaskState::PreparingFile(prep) => handle_preparing(prep, event, config, ids, out),
        TaskState::RunningUnknown(unk) => handle_unknown_length(unk, event, config, ids, out),
        TaskState::RunningSingle(single) => handle_running_single(single, event, config, ids, out),
        TaskState::Sniffing(sniff) => handle_sniffing(sniff, event, config, ids, out),
        TaskState::RunningMulti(multi) => handle_running_multi(multi, event, config, ids, out),
        TaskState::ClosingFile(closing) => handle_closing_file(*closing, event, ids, out),
    };

    // 零泄漏防线：取消、收尾或竞态下到达的未消费数据块/响应流立即归还或丢弃
    if !consumed {
        if let Some(chunk_id) = stray_chunk {
            out.push(Effect::Write(WriteEffect::RecycleChunk { chunk_id }));
        }
        if let Some(stream_id) = stray_stream {
            out.push(Effect::Net(NetEffect::DiscardStream { stream_id }));
        }
    }

    (next, consumed)
}

// ───────────────────────── 启动与取消 ─────────────────────────

fn start_unvalidated(
    unvalidated: UnvalidatedState,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let UnvalidatedState { mut packed, output } = unvalidated;
    if packed.raw_url.host().is_none() {
        return TaskState::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(
            PureError::InvalidUrl {
                url: packed.raw_url.to_string(),
                reason: "URL 缺少主机名".to_string(),
            },
        )));
    }
    if !config.default_headers.is_empty() {
        packed.custom_headers = packed
            .custom_headers
            .merge_defaults(&config.default_headers);
    }

    let has_resume = packed.downloaded_offset > 0 || !packed.unfinished_ranges.is_empty();
    if has_resume && let OutputTarget::File(ref target_path) = output {
        let required_len = required_resume_file_len(
            packed.downloaded_offset,
            &packed.unfinished_ranges,
            packed.file_size,
        );
        let op_id = ids.next_op();
        let step = if config.use_part_file {
            let part = part_file_path(target_path);
            out.push(Effect::Fs(FsEffect::StatFile { op_id, path: part }));
            LocalCheckStep::CheckingPartThenTarget {
                op_id,
                target_path: target_path.clone(),
            }
        } else {
            out.push(Effect::Fs(FsEffect::StatFile {
                op_id,
                path: target_path.clone(),
            }));
            LocalCheckStep::CheckingSingle { op_id }
        };
        return TaskState::LocalFileCheck(Box::new(LocalCheckState {
            packed,
            output,
            required_len,
            step,
        }));
    }

    start_handshake(packed, output, false, config, ids, out)
}

fn handle_cancel(state: TaskState, ids: &mut IdGen, out: &mut Vec<Effect>) -> TaskState {
    match state {
        TaskState::Unvalidated(_) => TaskState::Failed(PureTaskFailure::Uninited(
            PureTaskUninitedError::from(PureError::TaskCancelled),
        )),
        TaskState::LocalFileCheck(_) => {
            out.push(Effect::Net(NetEffect::ShutdownSessions));
            TaskState::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(
                PureError::TaskCancelled,
            )))
        }
        TaskState::Handshaking(mut hs) => {
            out.extend(hs.redirect.cancel_effects());
            out.push(Effect::Net(NetEffect::ShutdownSessions));
            TaskState::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(
                PureError::TaskCancelled,
            )))
        }
        TaskState::PreparingFile(prep) => {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: prep.body0_stream,
            }));
            if let PrepareStep::SettingFileLen {
                file_id,
                direct_io_enabled,
                ..
            } = prep.step
            {
                let start_offset = prep.strategy.effective_start_offset();
                let opened = OpenedInfo {
                    http_version: prep.http_version,
                    file_id,
                    direct_io_enabled,
                    output_path: prep.output_path,
                    working_path: prep.working_path,
                    need_rename_part: prep.need_rename_part,
                    start_offset,
                };
                let inited = PureTaskInitedError {
                    source: PureError::TaskCancelled,
                    checkpoint: prep.strategy.into_data(),
                    output_path: opened.output_path.clone(),
                    working_path: opened.failure_working_path(),
                };
                return enter_close_then(opened, CloseThen::Fail(Box::new(inited)), ids, out);
            }
            out.push(Effect::Net(NetEffect::ShutdownSessions));
            TaskState::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(
                PureError::TaskCancelled,
            )))
        }
        TaskState::RunningUnknown(mut unk) => {
            let mut pending = Vec::new();
            match &mut unk.sub {
                UnknownRunSub::Streaming(pump) => {
                    pump.disarm_read_timer(out);
                    out.push(Effect::Net(NetEffect::DiscardStream {
                        stream_id: pump.core.stream_id,
                    }));
                    let handle_id = pump.core.handle_id;
                    out.push(Effect::Write(WriteEffect::AbortAndClose { handle_id }));
                    pending.push(handle_id);
                }
                UnknownRunSub::ClosingWriter { handle_id, .. } => {
                    let handle_id = *handle_id;
                    out.push(Effect::Write(WriteEffect::AbortAndClose { handle_id }));
                    pending.push(handle_id);
                }
            }
            let inited = PureTaskInitedError {
                source: PureError::TaskCancelled,
                checkpoint: unk.strategy.into_data(),
                output_path: unk.opened.output_path.clone(),
                working_path: unk.opened.failure_working_path(),
            };
            enter_drain_then_sync(
                unk.opened,
                pending,
                CloseThen::Fail(Box::new(inited)),
                ids,
                out,
            )
        }
        TaskState::RunningSingle(mut single) => {
            single.store.aborted = true;
            let pending: Vec<WriteHandleId> = single
                .worker
                .cancel(&mut single.store, out)
                .into_iter()
                .collect();
            let cp = build_running_checkpoint(
                &single.strategy,
                &single.opened,
                &single.store,
                single.file_size,
                false,
            );
            let inited = PureTaskInitedError {
                source: PureError::TaskCancelled,
                checkpoint: cp,
                output_path: single.opened.output_path.clone(),
                working_path: single.opened.failure_working_path(),
            };
            enter_drain_then_sync(
                single.opened,
                pending,
                CloseThen::Fail(Box::new(inited)),
                ids,
                out,
            )
        }
        TaskState::Sniffing(mut sniff) => {
            out.extend(sniff.sniffer.cancel_effects());
            sniff.store.aborted = true;
            let pending: Vec<WriteHandleId> = sniff
                .worker0
                .cancel(&mut sniff.store, out)
                .into_iter()
                .collect();
            let cp = build_running_checkpoint(
                &sniff.strategy,
                &sniff.opened,
                &sniff.store,
                sniff.file_size,
                false,
            );
            let inited = PureTaskInitedError {
                source: PureError::TaskCancelled,
                checkpoint: cp,
                output_path: sniff.opened.output_path.clone(),
                working_path: sniff.opened.failure_working_path(),
            };
            enter_drain_then_sync(
                sniff.opened,
                pending,
                CloseThen::Fail(Box::new(inited)),
                ids,
                out,
            )
        }
        TaskState::RunningMulti(mut multi) => {
            let pending = cancel_multi_workers(&mut multi.store, &mut multi.workers, out);
            let cp = build_running_checkpoint(
                &multi.strategy,
                &multi.opened,
                &multi.store,
                multi.file_size,
                false,
            );
            let inited = PureTaskInitedError {
                source: PureError::TaskCancelled,
                checkpoint: cp,
                output_path: multi.opened.output_path.clone(),
                working_path: multi.opened.failure_working_path(),
            };
            enter_drain_then_sync(
                multi.opened,
                pending,
                CloseThen::Fail(Box::new(inited)),
                ids,
                out,
            )
        }
        other @ (TaskState::ClosingFile(_) | TaskState::Completed(_) | TaskState::Failed(_)) => {
            other
        }
    }
}

fn cancel_multi_workers(
    store: &mut TaskRangeStore,
    workers: &mut [Worker],
    out: &mut Vec<Effect>,
) -> Vec<WriteHandleId> {
    store.aborted = true;
    let mut pending = Vec::new();
    for w in workers {
        if let Some(hid) = w.cancel(store, out) {
            pending.push(hid);
        }
    }
    pending
}

// ───────────────────────── 阶段 1：握手前本地续传预检 ─────────────────────────

fn handle_local_check(
    mut lc: Box<LocalCheckState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    let Event::Fs(FsEvent::StatResult { op_id, file_size }) = event else {
        return (TaskState::LocalFileCheck(lc), false);
    };
    match &mut lc.step {
        LocalCheckStep::CheckingPartThenTarget {
            op_id: expected,
            target_path,
        } if *expected == op_id => {
            if file_size.is_none() {
                let next_op = ids.next_op();
                out.push(Effect::Fs(FsEffect::StatFile {
                    op_id: next_op,
                    path: target_path.clone(),
                }));
                lc.step = LocalCheckStep::CheckingSingle { op_id: next_op };
                return (TaskState::LocalFileCheck(lc), true);
            }
        }
        LocalCheckStep::CheckingSingle { op_id: expected } if *expected == op_id => {}
        _ => return (TaskState::LocalFileCheck(lc), false),
    }

    let LocalCheckState {
        mut packed,
        output,
        required_len,
        ..
    } = *lc;
    let mut force_restart_from_zero = false;
    if !is_local_resume_file_valid(file_size, required_len) {
        packed.downloaded_offset = 0;
        packed.unfinished_ranges.clear();
        force_restart_from_zero = true;
    }
    (
        start_handshake(packed, output, force_restart_from_zero, config, ids, out),
        true,
    )
}

// ───────────────────────── 阶段 2：首请求握手 ─────────────────────────

fn start_handshake(
    packed: PackedTaskMeta,
    output: OutputTarget,
    force_restart_from_zero: bool,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let (req_url, req_headers) = DefaultHeaderStrategy::resume_download(&packed);
    let req_id = ids.next_req();
    let timeout = config.connect_timeout.map(|d| (ids.next_timer(), d));
    let (redirect, effs) = RedirectMachine::start(
        req_url,
        req_headers,
        false,
        HopOptions::from_config(config),
        config.max_redirects,
        req_id,
        timeout,
    );
    out.extend(effs);
    TaskState::Handshaking(Box::new(HandshakeState {
        packed,
        output,
        force_restart_from_zero,
        redirect,
    }))
}

fn handle_handshaking(
    mut hs: Box<HandshakeState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    match event {
        Event::Net(NetEvent::HopResponse { req_id, result }) => {
            if hs.redirect.active_req() != req_id {
                return (TaskState::Handshaking(hs), false);
            }
            let step = hs
                .redirect
                .on_hop_response(req_id, result, || ids.next_req(), out);
            match step {
                None | Some(RedirectStep::Continue) => (TaskState::Handshaking(hs), true),
                Some(RedirectStep::Failed(err)) => {
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                    (
                        TaskState::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(
                            err,
                        ))),
                        true,
                    )
                }
                Some(RedirectStep::Completed(done)) => {
                    let HandshakeState {
                        packed,
                        output,
                        force_restart_from_zero,
                        ..
                    } = *hs;
                    let body0 = Body0Meta {
                        http_version: done.response.version,
                        stream_id: done.response.stream_id,
                        connection_close: done.response.connection_close,
                    };
                    let res = done.response.with_httparse_headers(|raw_hdrs| {
                        DefaultHeaderStrategy::try_from_full_response_header(
                            packed,
                            done.final_url,
                            done.persistent_url,
                            done.response.status,
                            raw_hdrs,
                        )
                    });
                    match res {
                        Ok(mut strategy) => {
                            if force_restart_from_zero {
                                strategy.restarted_from_zero = true;
                            }
                            let next = begin_prepare_file(
                                strategy, output, body0, config, ids, out,
                            );
                            (next, true)
                        }
                        Err(boxed) => {
                            let (mut packed, header_err) = *boxed;
                            if matches!(header_err, HeaderError::ValidatorMismatch)
                                && (packed.downloaded_offset > 0
                                    || !packed.unfinished_ranges.is_empty())
                            {
                                out.push(Effect::Net(NetEffect::DiscardStream {
                                    stream_id: body0.stream_id,
                                }));
                                out.push(Effect::Hook(HookEffect::RecordNonFatalError(
                                    PureError::ValidatorMismatch,
                                )));
                                packed.downloaded_offset = 0;
                                packed.unfinished_ranges.clear();
                                packed.etag = None;
                                packed.last_modified = None;
                                packed.file_size = None;
                                (
                                    start_handshake(packed, output, true, config, ids, out),
                                    true,
                                )
                            } else {
                                out.push(Effect::Net(NetEffect::DiscardStream {
                                    stream_id: body0.stream_id,
                                }));
                                out.push(Effect::Net(NetEffect::ShutdownSessions));
                                (
                                    TaskState::Failed(PureTaskFailure::Uninited(
                                        PureTaskUninitedError::from(PureError::from(header_err)),
                                    )),
                                    true,
                                )
                            }
                        }
                    }
                }
            }
        }
        Event::Timer(TimerEvent::Fired { timer_id }) => {
            if let Some(RedirectStep::Failed(err)) = hs.redirect.on_timer_fired(timer_id, out) {
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                (
                    TaskState::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(err))),
                    true,
                )
            } else {
                (TaskState::Handshaking(hs), false)
            }
        }
        _ => (TaskState::Handshaking(hs), false),
    }
}

// ───────────────────────── 阶段 3：文件准备 ─────────────────────────

#[derive(Debug, Clone, Copy)]
struct Body0Meta {
    http_version: HttpVersion,
    stream_id: StreamId,
    connection_close: bool,
}

fn begin_prepare_file(
    strategy: DefaultHeaderStrategy,
    output: OutputTarget,
    body0: Body0Meta,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let output_path = resolve_output_path(
        &output,
        strategy.suggested_filename(),
        strategy.final_url(),
        strategy.persistent_url(),
    );
    let has_holes = !strategy.packed.unfinished_ranges.is_empty();
    let mode = if (strategy.effective_start_offset() > 0 || has_holes)
        && !strategy.restarted_from_zero()
    {
        PrepareMode::Resume
    } else {
        PrepareMode::Fresh
    };
    let (working_path, need_rename_part) = resolve_working_path(
        &output_path,
        PartFileMode::from_bool(config.use_part_file),
        mode.is_resuming().then_some(ResumeTargetProbe::PartExists),
    );

    let step = if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let op_id = ids.next_op();
        out.push(Effect::Fs(FsEffect::CreateDirAll {
            op_id,
            path: parent.to_path_buf(),
        }));
        PrepareStep::CreatingParentDir { op_id }
    } else {
        begin_after_dir(config, ids, &output_path, &working_path, mode, out)
    };

    TaskState::PreparingFile(Box::new(PrepareState {
        strategy,
        http_version: body0.http_version,
        body0_stream: body0.stream_id,
        body0_conn_close: body0.connection_close,
        output_path,
        working_path,
        need_rename_part,
        mode,
        step,
    }))
}

fn begin_after_dir(
    config: &NormalizedConfig,
    ids: &mut IdGen,
    output_path: &Path,
    working_path: &Path,
    mode: PrepareMode,
    out: &mut Vec<Effect>,
) -> PrepareStep {
    match mode {
        PrepareMode::Resume => {
            let op_id = ids.next_op();
            if config.use_part_file {
                let part = part_file_path(output_path);
                out.push(Effect::Fs(FsEffect::StatFile {
                    op_id,
                    path: part.clone(),
                }));
                PrepareStep::StatPartForResume {
                    op_id,
                    part_path: part,
                }
            } else {
                out.push(Effect::Fs(FsEffect::StatFile {
                    op_id,
                    path: output_path.to_path_buf(),
                }));
                PrepareStep::StatTargetForResume {
                    op_id,
                    part_exists: false,
                }
            }
        }
        PrepareMode::Fresh => {
            let op_id = ids.next_op();
            out.push(Effect::Fs(FsEffect::OpenFile {
                op_id,
                path: working_path.to_path_buf(),
                truncate: true,
                try_direct_io: true,
            }));
            PrepareStep::OpeningFile { op_id }
        }
    }
}

fn handle_preparing(
    mut prep: Box<PrepareState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    let Event::Fs(ev) = event else {
        return (TaskState::PreparingFile(prep), false);
    };

    match (&prep.step, ev) {
        (
            PrepareStep::CreatingParentDir { op_id },
            FsEvent::DirCreated {
                op_id: got,
                result,
            },
        ) if *op_id == got => match result {
            Ok(()) => {
                prep.step = begin_after_dir(
                    config,
                    ids,
                    &prep.output_path,
                    &prep.working_path,
                    prep.mode,
                    out,
                );
                (TaskState::PreparingFile(prep), true)
            }
            Err(io_err) => (fail_prepare_uninited(prep.body0_stream, io_err, out), true),
        },
        (
            PrepareStep::StatPartForResume { op_id, part_path },
            FsEvent::StatResult {
                op_id: got,
                file_size,
            },
        ) if *op_id == got => {
            if let Some(len) = file_size {
                prep.working_path = part_path.clone();
                prep.need_rename_part = true;
                (validate_resume_and_open(prep, Some(len), ids, out), true)
            } else {
                let next_op = ids.next_op();
                out.push(Effect::Fs(FsEffect::StatFile {
                    op_id: next_op,
                    path: prep.output_path.clone(),
                }));
                prep.step = PrepareStep::StatTargetForResume {
                    op_id: next_op,
                    part_exists: false,
                };
                (TaskState::PreparingFile(prep), true)
            }
        }
        (
            PrepareStep::StatTargetForResume { op_id, part_exists },
            FsEvent::StatResult {
                op_id: got,
                file_size,
            },
        ) if *op_id == got => {
            let probe = if *part_exists {
                ResumeTargetProbe::PartExists
            } else if file_size.is_some() {
                ResumeTargetProbe::OnlyTargetExists
            } else {
                ResumeTargetProbe::NeitherExists
            };
            let (wp, rename) = resolve_working_path(
                &prep.output_path,
                PartFileMode::from_bool(config.use_part_file),
                prep.mode.is_resuming().then_some(probe),
            );
            prep.working_path = wp;
            prep.need_rename_part = rename;
            (validate_resume_and_open(prep, file_size, ids, out), true)
        }
        (
            PrepareStep::OpeningFile { op_id },
            FsEvent::FileOpened {
                op_id: got,
                result,
            },
        ) if *op_id == got => match result {
            Ok(opened_file) => {
                if let Some(total_size) = prep.strategy.file_size() {
                    let set_op = ids.next_op();
                    out.push(Effect::Fs(FsEffect::SetFileLen {
                        op_id: set_op,
                        file_id: opened_file.file_id,
                        len: total_size,
                    }));
                    prep.step = PrepareStep::SettingFileLen {
                        op_id: set_op,
                        file_id: opened_file.file_id,
                        direct_io_enabled: opened_file.direct_io_enabled,
                    };
                    (TaskState::PreparingFile(prep), true)
                } else {
                    (
                        dispatch_running(
                            *prep,
                            opened_file.file_id,
                            opened_file.direct_io_enabled,
                            config,
                            ids,
                            out,
                        ),
                        true,
                    )
                }
            }
            Err(io_err) => (fail_prepare_uninited(prep.body0_stream, io_err, out), true),
        },
        (
            PrepareStep::SettingFileLen {
                op_id,
                file_id,
                direct_io_enabled,
            },
            FsEvent::FileLenSet {
                op_id: got,
                result,
            },
        ) if *op_id == got => {
            let file_id = *file_id;
            let direct_io_enabled = *direct_io_enabled;
            match result {
                Ok(()) => (
                    dispatch_running(*prep, file_id, direct_io_enabled, config, ids, out),
                    true,
                ),
                Err(io_err) => {
                    out.push(Effect::Net(NetEffect::DiscardStream {
                        stream_id: prep.body0_stream,
                    }));
                    let start_offset = prep.strategy.effective_start_offset();
                    let opened = OpenedInfo {
                        http_version: prep.http_version,
                        file_id,
                        direct_io_enabled,
                        output_path: prep.output_path,
                        working_path: prep.working_path,
                        need_rename_part: prep.need_rename_part,
                        start_offset,
                    };
                    let inited = PureTaskInitedError {
                        source: PureError::Io(io_err),
                        checkpoint: prep.strategy.into_data(),
                        output_path: opened.output_path.clone(),
                        working_path: opened.failure_working_path(),
                    };
                    // 严格等待 FileClosed 后再转入终态 Failed
                    (
                        enter_close_then(opened, CloseThen::Fail(Box::new(inited)), ids, out),
                        true,
                    )
                }
            }
        }
        _ => (TaskState::PreparingFile(prep), false),
    }
}

fn fail_prepare_uninited(
    body0_stream: StreamId,
    io_err: PureIoError,
    out: &mut Vec<Effect>,
) -> TaskState {
    out.push(Effect::Net(NetEffect::DiscardStream {
        stream_id: body0_stream,
    }));
    out.push(Effect::Net(NetEffect::ShutdownSessions));
    TaskState::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(
        PureError::Io(io_err),
    )))
}

fn validate_resume_and_open(
    mut prep: Box<PrepareState>,
    actual_len: Option<u64>,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let start_offset = prep.strategy.effective_start_offset();
    let min_existing = required_resume_file_len(
        start_offset,
        &prep.strategy.packed.unfinished_ranges,
        prep.strategy.file_size(),
    );
    if !is_local_resume_file_valid(actual_len, min_existing) {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: prep.body0_stream,
        }));
        out.push(Effect::Net(NetEffect::ShutdownSessions));
        let mut reset_cp = prep.strategy.into_data();
        reset_cp.downloaded_offset = 0;
        reset_cp.unfinished_ranges.clear();
        let working_path_display = prep.working_path.display().to_string();
        return TaskState::Failed(PureTaskFailure::Inited(Box::new(PureTaskInitedError {
            source: PureError::Io(PureIoError::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "本地续传文件 {working_path_display} 缺失或长度不足（期望至少 {min_existing} 字节，实际 {actual_len:?} 字节）"
                ),
            )),
            checkpoint: reset_cp,
            output_path: prep.output_path,
            working_path: prep.need_rename_part.then_some(prep.working_path),
        })));
    }

    let op_id = ids.next_op();
    out.push(Effect::Fs(FsEffect::OpenFile {
        op_id,
        path: prep.working_path.clone(),
        truncate: !prep.mode.is_resuming(),
        try_direct_io: true,
    }));
    prep.step = PrepareStep::OpeningFile { op_id };
    TaskState::PreparingFile(prep)
}

fn dispatch_running(
    prep: PrepareState,
    file_id: FileId,
    direct_io_enabled: bool,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let PrepareState {
        strategy,
        http_version,
        body0_stream,
        body0_conn_close,
        output_path,
        working_path,
        need_rename_part,
        ..
    } = prep;

    let has_holes = !strategy.packed.unfinished_ranges.is_empty();
    let start_offset = strategy.effective_start_offset();

    let opened = OpenedInfo {
        http_version,
        file_id,
        direct_io_enabled,
        output_path,
        working_path,
        need_rename_part,
        start_offset,
    };

    // 1. 0 字节文件或 416 已完成快速路径
    if !strategy.is_chunked() && !has_holes && strategy.file_size() == Some(start_offset) {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: body0_stream,
        }));
        return enter_complete_sync(
            opened,
            strategy,
            start_offset,
            ConnectionMode::SingleConnect,
            false,
            ids,
            out,
        );
    }

    // 2. 分支 A：HTTP/1.1 Transfer-Encoding: chunked
    if !has_holes && strategy.is_chunked() && matches!(http_version, HttpVersion::Http11) {
        return start_unknown_length(
            strategy,
            opened,
            body0_stream,
            UnknownReadMode::Chunked,
            config,
            ids,
            out,
        );
    }

    // 3. 分支 B：未知总长度（H1 EOF / H2 END_STREAM / H3 FIN）
    let Some(file_size) = strategy.file_size() else {
        return start_unknown_length(
            strategy,
            opened,
            body0_stream,
            UnknownReadMode::Eof,
            config,
            ids,
            out,
        );
    };

    // 4. 分支 C1：多段离散空洞恢复
    if has_holes && !strategy.restarted_from_zero() {
        return start_holes_resume(
            strategy,
            opened,
            file_size,
            Body0Meta {
                http_version,
                stream_id: body0_stream,
                connection_close: body0_conn_close,
            },
            config,
            ids,
            out,
        );
    }

    // 5. 分支 C2/C3：已知总长度（单流直下 或 两阶段并发嗅探）
    let planned = plan_aligned_segments(
        start_offset,
        file_size,
        config.max_connections,
        config.min_segment_size,
    );
    let can_sniff =
        config.max_connections > 1 && !strategy.explicitly_rejects_range() && planned.len() >= 2;

    let mut store = TaskRangeStore::new(start_offset, Some(file_size));
    let Some(range_key_0) = store.ranges.insert_range(start_offset, file_size) else {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: body0_stream,
        }));
        return enter_complete_sync(
            opened,
            strategy,
            file_size,
            ConnectionMode::SingleConnect,
            false,
            ids,
            out,
        );
    };

    let wid0 = ids.next_worker();
    let worker0 = {
        let mut env = WorkerEnv {
            config,
            strategy: &strategy,
            file_id: opened.file_id,
            direct_io_enabled: opened.direct_io_enabled,
            store: &mut store,
            ids,
        };
        Worker::start(
            wid0,
            WorkerInit::ExistingDirect {
                range_key: range_key_0,
                start_pos: start_offset,
                requested_len: file_size - start_offset,
                stream_id: body0_stream,
                version: opened.http_version,
                connection_close: body0_conn_close,
            },
            &mut env,
            out,
        )
    };

    if !can_sniff {
        return TaskState::RunningSingle(Box::new(SingleRunState {
            strategy,
            opened,
            file_size,
            store,
            worker: worker0,
        }));
    }

    let (probe_start, probe_end) = planned[1];
    let (probe_url, probe_headers) = strategy.build_part_header(probe_start, probe_end);
    let req_id = ids.next_req();
    let timeout = config.connect_timeout.map(|d| (ids.next_timer(), d));
    let (sniffer, effs) = RedirectMachine::start(
        probe_url,
        probe_headers,
        true,
        HopOptions::from_config(config),
        config.max_redirects,
        req_id,
        timeout,
    );
    out.extend(effs);

    TaskState::Sniffing(Box::new(SniffState {
        strategy,
        opened,
        file_size,
        store,
        worker0,
        range_key_0,
        planned,
        sniffer,
    }))
}

// ───────────────────────── 阶段 4A：未知长度单流（复用 StreamPump） ─────────────────────────

fn start_unknown_length(
    strategy: DefaultHeaderStrategy,
    opened: OpenedInfo,
    stream_id: StreamId,
    mode: UnknownReadMode,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let handle_id = ids.next_write_handle();
    out.push(Effect::Write(WriteEffect::OpenHandle {
        handle_id,
        file_id: opened.file_id,
        start_offset: opened.start_offset,
        direct_io_enabled: opened.direct_io_enabled,
    }));
    let align_rem = first_align_remain(opened.start_offset, config.buffer_size) as u32;
    let mut pump = StreamPump::new(
        stream_id,
        handle_id,
        align_rem,
        UnknownMeta {
            mode,
            total_written: 0,
        },
    );
    issue_unknown_read(&mut pump, config, ids, out);
    TaskState::RunningUnknown(Box::new(UnknownRunState {
        strategy,
        opened,
        sub: UnknownRunSub::Streaming(pump),
    }))
}

fn issue_unknown_read(
    pump: &mut StreamPump<UnknownMeta>,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) {
    let want = if pump.core.first_align_remain > 0 {
        pump.core.first_align_remain as usize
    } else {
        config.buffer_size
    };
    pump.begin_read(
        want,
        false,
        pump.meta.mode.into_wire_mode(),
        config.read_timeout,
        ids,
        out,
    );
}

fn handle_unknown_length(
    mut unk: Box<UnknownRunState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    match (&mut unk.sub, event) {
        (
            UnknownRunSub::Streaming(pump),
            Event::Net(NetEvent::StreamChunk { stream_id, chunk }),
        ) if pump.matches_stream(stream_id) => {
            pump.core.read_activity = true;
            if chunk.len == 0 {
                out.push(Effect::Write(WriteEffect::RecycleChunk {
                    chunk_id: chunk.id,
                }));
                unk.sub = unknown_enter_close(pump, None, out);
            } else {
                pump.begin_push(chunk.id, chunk.len as u64, false, out);
            }
            (TaskState::RunningUnknown(unk), true)
        }
        (UnknownRunSub::Streaming(pump), Event::Net(NetEvent::StreamEof { stream_id, .. }))
            if pump.matches_stream(stream_id) =>
        {
            unk.sub = unknown_enter_close(pump, None, out);
            (TaskState::RunningUnknown(unk), true)
        }
        (
            UnknownRunSub::Streaming(pump),
            Event::Net(NetEvent::StreamError { stream_id, error }),
        ) if pump.matches_stream(stream_id) => {
            unk.sub = unknown_enter_abort(pump, error, out);
            (TaskState::RunningUnknown(unk), true)
        }
        (
            UnknownRunSub::Streaming(pump),
            Event::Write(WriteEvent::ChunkAccepted {
                handle_id,
                chunk_id,
                result,
            }),
        ) if pump.matches_chunk_accepted(handle_id, chunk_id) => {
            let PumpPhase::PushingWrite { accepted, .. } = pump.core.phase else {
                return (TaskState::RunningUnknown(unk), false);
            };
            match result {
                Ok(()) => {
                    pump.consume_first_align(accepted);
                    pump.meta.total_written = pump.meta.total_written.saturating_add(accepted);
                    issue_unknown_read(pump, config, ids, out);
                }
                Err(io_err) => {
                    unk.sub = unknown_enter_abort(pump, PureError::Io(io_err), out);
                }
            }
            (TaskState::RunningUnknown(unk), true)
        }
        (UnknownRunSub::Streaming(pump), Event::Timer(TimerEvent::Fired { timer_id }))
            if pump.matches_timer(timer_id) =>
        {
            match pump.on_read_timer(timer_id, config.read_timeout, ids, out) {
                TimerTickResult::Ignored => (TaskState::RunningUnknown(unk), false),
                TimerTickResult::Handled => (TaskState::RunningUnknown(unk), true),
                TimerTickResult::TimedOut => {
                    let stage = pump.meta.mode.timeout_stage();
                    unk.sub = unknown_enter_abort(pump, PureError::Timeout { stage }, out);
                    (TaskState::RunningUnknown(unk), true)
                }
            }
        }
        (
            UnknownRunSub::ClosingWriter {
                handle_id: expected,
                ..
            },
            Event::Write(WriteEvent::HandleClosed { handle_id, result }),
        ) if *expected == handle_id => {
            let UnknownRunState {
                strategy,
                opened,
                sub,
            } = *unk;
            let UnknownRunSub::ClosingWriter {
                total_written,
                pending_err,
                ..
            } = sub
            else {
                return (
                    TaskState::RunningUnknown(Box::new(UnknownRunState {
                        strategy,
                        opened,
                        sub,
                    })),
                    false,
                );
            };
            let outcome = match (pending_err, result) {
                (Some(err), _) => Err(err),
                (None, Err(io_err)) => Err(PureError::Io(io_err)),
                (None, Ok(())) => Ok(total_written),
            };
            match outcome {
                Ok(written) => {
                    let total_bytes = opened.start_offset + written;
                    (
                        enter_complete_sync(
                            opened,
                            strategy,
                            total_bytes,
                            ConnectionMode::SingleConnect,
                            true,
                            ids,
                            out,
                        ),
                        true,
                    )
                }
                Err(err) => {
                    let inited = PureTaskInitedError {
                        source: err,
                        checkpoint: strategy.into_data(),
                        output_path: opened.output_path.clone(),
                        working_path: opened.failure_working_path(),
                    };
                    (
                        enter_sync_then(opened, CloseThen::Fail(Box::new(inited)), ids, out),
                        true,
                    )
                }
            }
        }
        _ => (TaskState::RunningUnknown(unk), false),
    }
}

fn unknown_enter_close(
    pump: &mut StreamPump<UnknownMeta>,
    pending_err: Option<PureError>,
    out: &mut Vec<Effect>,
) -> UnknownRunSub {
    pump.disarm_read_timer(out);
    out.push(Effect::Net(NetEffect::DiscardStream {
        stream_id: pump.core.stream_id,
    }));
    out.push(Effect::Write(WriteEffect::FlushAndClose {
        handle_id: pump.core.handle_id,
    }));
    UnknownRunSub::ClosingWriter {
        handle_id: pump.core.handle_id,
        total_written: pump.meta.total_written,
        pending_err,
    }
}

fn unknown_enter_abort(
    pump: &mut StreamPump<UnknownMeta>,
    err: PureError,
    out: &mut Vec<Effect>,
) -> UnknownRunSub {
    pump.disarm_read_timer(out);
    out.push(Effect::Net(NetEffect::DiscardStream {
        stream_id: pump.core.stream_id,
    }));
    out.push(Effect::Write(WriteEffect::AbortAndClose {
        handle_id: pump.core.handle_id,
    }));
    UnknownRunSub::ClosingWriter {
        handle_id: pump.core.handle_id,
        total_written: pump.meta.total_written,
        pending_err: Some(err),
    }
}

// ───────────────────────── 阶段 4B：定长单流 ─────────────────────────

fn handle_running_single(
    mut single: Box<SingleRunState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    let Ok(worker_event) = WorkerEvent::try_from(event) else {
        return (TaskState::RunningSingle(single), false);
    };
    let consumed = {
        let mut env = WorkerEnv {
            config,
            strategy: &single.strategy,
            file_id: single.opened.file_id,
            direct_io_enabled: single.opened.direct_io_enabled,
            store: &mut single.store,
            ids,
        };
        single.worker.handle_event(worker_event, &mut env, out)
    };
    if !consumed {
        return (TaskState::RunningSingle(single), false);
    }

    if single.worker.is_terminal() {
        if let Some(err) = single.worker.take_failed_error() {
            let is_io = matches!(err.as_ref(), PureError::Io(_));
            let cp = build_running_checkpoint(
                &single.strategy,
                &single.opened,
                &single.store,
                single.file_size,
                is_io,
            );
            let inited = PureTaskInitedError {
                source: *err,
                checkpoint: cp,
                output_path: single.opened.output_path.clone(),
                working_path: single.opened.failure_working_path(),
            };
            return (
                enter_sync_then(single.opened, CloseThen::Fail(Box::new(inited)), ids, out),
                true,
            );
        }
        return (
            verify_store_completed_or_fail(
                single.opened,
                single.strategy,
                &single.store,
                single.file_size,
                ConnectionMode::SingleConnect,
                ids,
                out,
            ),
            true,
        );
    }

    (TaskState::RunningSingle(single), true)
}

// ───────────────────────── 阶段 4C：两阶段并发嗅探 ─────────────────────────

fn handle_sniffing(
    mut sniff: Box<SniffState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    // 1. 优先检查是否命中嗅探请求或嗅探建连超时
    match &event {
        Event::Net(NetEvent::HopResponse { req_id, .. })
            if sniff.sniffer.active_req() == *req_id =>
        {
            if let Event::Net(NetEvent::HopResponse { req_id, result }) = event {
                let step = sniff
                    .sniffer
                    .on_hop_response(req_id, result, || ids.next_req(), out);
                return match step {
                    None | Some(RedirectStep::Continue) => (TaskState::Sniffing(sniff), true),
                    Some(RedirectStep::Failed(err)) => {
                        out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                        (downgrade_sniff_to_single(*sniff), true)
                    }
                    Some(RedirectStep::Completed(done)) => {
                        (finish_sniffing(*sniff, done, config, ids, out), true)
                    }
                };
            }
        }
        Event::Timer(TimerEvent::Fired { timer_id })
            if sniff.sniffer.timeout_timer() == Some(*timer_id) =>
        {
            if let Some(RedirectStep::Failed(err)) = sniff.sniffer.on_timer_fired(*timer_id, out) {
                out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                return (downgrade_sniff_to_single(*sniff), true);
            }
            return (TaskState::Sniffing(sniff), true);
        }
        _ => {}
    }

    // 2. 否则路由给 worker0
    let Ok(worker_event) = WorkerEvent::try_from(event) else {
        return (TaskState::Sniffing(sniff), false);
    };
    let consumed = {
        let mut env = WorkerEnv {
            config,
            strategy: &sniff.strategy,
            file_id: sniff.opened.file_id,
            direct_io_enabled: sniff.opened.direct_io_enabled,
            store: &mut sniff.store,
            ids,
        };
        sniff.worker0.handle_event(worker_event, &mut env, out)
    };
    if !consumed {
        return (TaskState::Sniffing(sniff), false);
    }

    if sniff.worker0.is_terminal() {
        out.extend(sniff.sniffer.cancel_effects());
        if let Some(err) = sniff.worker0.take_failed_error() {
            let is_io = matches!(err.as_ref(), PureError::Io(_));
            let cp = build_running_checkpoint(
                &sniff.strategy,
                &sniff.opened,
                &sniff.store,
                sniff.file_size,
                is_io,
            );
            let inited = PureTaskInitedError {
                source: *err,
                checkpoint: cp,
                output_path: sniff.opened.output_path.clone(),
                working_path: sniff.opened.failure_working_path(),
            };
            return (
                enter_sync_then(sniff.opened, CloseThen::Fail(Box::new(inited)), ids, out),
                true,
            );
        }
        return (
            verify_store_completed_or_fail(
                sniff.opened,
                sniff.strategy,
                &sniff.store,
                sniff.file_size,
                ConnectionMode::SingleConnect,
                ids,
                out,
            ),
            true,
        );
    }

    (TaskState::Sniffing(sniff), true)
}

fn downgrade_sniff_to_single(sniff: SniffState) -> TaskState {
    TaskState::RunningSingle(Box::new(SingleRunState {
        strategy: sniff.strategy,
        opened: sniff.opened,
        file_size: sniff.file_size,
        store: sniff.store,
        worker: sniff.worker0,
    }))
}

fn finish_sniffing(
    mut sniff: SniffState,
    done: RedirectCompleted,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let (probe_start, probe_end) = sniff.planned[1];
    let check = done.response.with_httparse_headers(|raw_hdrs| {
        sniff
            .strategy
            .check_part_header(probe_start, probe_end, done.response.status, raw_hdrs)
    });
    if let Err(header_err) = check {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: done.response.stream_id,
        }));
        out.push(Effect::Hook(HookEffect::RecordNonFatalError(
            PureError::from(header_err),
        )));
        return downgrade_sniff_to_single(sniff);
    }

    let Some(p1) = sniff.store.ranges.current_pos(sniff.range_key_0) else {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: done.response.stream_id,
        }));
        return downgrade_sniff_to_single(sniff);
    };

    if p1 <= probe_start {
        sniff.store.ranges.shrink_end(sniff.range_key_0, probe_start);
        let Some(idx1) = sniff.store.ranges.insert_range(probe_start, probe_end) else {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: done.response.stream_id,
            }));
            return downgrade_sniff_to_single(sniff);
        };
        let mut extra_keys = Vec::new();
        for &(s, e) in &sniff.planned[2..] {
            if let Some(k) = sniff.store.ranges.insert_range(s, e) {
                extra_keys.push(k);
            }
        }
        sniff.store.multi_enabled = true;

        let mut workers = Vec::with_capacity(2 + extra_keys.len());
        workers.push(sniff.worker0);
        {
            let mut env = WorkerEnv {
                config,
                strategy: &sniff.strategy,
                file_id: sniff.opened.file_id,
                direct_io_enabled: sniff.opened.direct_io_enabled,
                store: &mut sniff.store,
                ids,
            };
            let wid1 = env.ids.next_worker();
            workers.push(Worker::start(
                wid1,
                WorkerInit::ExistingWithRetry {
                    range_key: idx1,
                    initial_start: probe_start,
                    requested_len: probe_end - probe_start,
                    stream_id: done.response.stream_id,
                    version: done.response.version,
                    connection_close: done.response.connection_close,
                },
                &mut env,
                out,
            ));
            for k in extra_keys {
                let wid = env.ids.next_worker();
                workers.push(Worker::start(
                    wid,
                    WorkerInit::DialRange { range_key: k },
                    &mut env,
                    out,
                ));
            }
        }

        TaskState::RunningMulti(Box::new(MultiRunState {
            strategy: sniff.strategy,
            opened: sniff.opened,
            file_size: sniff.file_size,
            store: sniff.store,
            workers,
        }))
    } else {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: done.response.stream_id,
        }));
        let Some((cutoff, rem_segs)) = plan_post_sniff_cutoff(
            p1,
            sniff.file_size,
            config.max_connections,
            config.min_segment_size,
        ) else {
            return downgrade_sniff_to_single(sniff);
        };
        sniff.store.ranges.shrink_end(sniff.range_key_0, cutoff);
        let mut job_keys = Vec::with_capacity(rem_segs.len());
        for (s, e) in rem_segs {
            if let Some(k) = sniff.store.ranges.insert_range(s, e) {
                job_keys.push(k);
            }
        }
        sniff.store.multi_enabled = true;

        let mut workers = Vec::with_capacity(1 + job_keys.len());
        workers.push(sniff.worker0);
        {
            let mut env = WorkerEnv {
                config,
                strategy: &sniff.strategy,
                file_id: sniff.opened.file_id,
                direct_io_enabled: sniff.opened.direct_io_enabled,
                store: &mut sniff.store,
                ids,
            };
            for k in job_keys {
                let wid = env.ids.next_worker();
                workers.push(Worker::start(
                    wid,
                    WorkerInit::DialRange { range_key: k },
                    &mut env,
                    out,
                ));
            }
        }

        TaskState::RunningMulti(Box::new(MultiRunState {
            strategy: sniff.strategy,
            opened: sniff.opened,
            file_size: sniff.file_size,
            store: sniff.store,
            workers,
        }))
    }
}

// ───────────────────────── 阶段 4D：多流并发分段 ─────────────────────────

fn start_holes_resume(
    strategy: DefaultHeaderStrategy,
    opened: OpenedInfo,
    file_size: u64,
    body0: Body0Meta,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let holes = strategy.packed.unfinished_ranges.as_slice();
    let holes_bytes: u64 = holes.iter().map(|&(s, e)| e.saturating_sub(s)).sum();
    let initial_downloaded = file_size.saturating_sub(holes_bytes);

    let mut store = TaskRangeStore::new(initial_downloaded, Some(file_size));
    let Some(&(s0, e0)) = holes.first() else {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: body0.stream_id,
        }));
        return enter_complete_sync(
            opened,
            strategy,
            file_size,
            ConnectionMode::SingleConnect,
            false,
            ids,
            out,
        );
    };
    let Some(range_idx_0) = store.ranges.insert_range(s0, e0) else {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: body0.stream_id,
        }));
        return enter_complete_sync(
            opened,
            strategy,
            file_size,
            ConnectionMode::SingleConnect,
            false,
            ids,
            out,
        );
    };

    let max_extra = config.max_connections.saturating_sub(1);
    let mut direct_jobs = Vec::with_capacity(max_extra);
    let other_holes = &holes[1..];
    if !other_holes.is_empty() {
        let per_hole_max = if max_extra == 0 {
            1
        } else {
            (max_extra / other_holes.len()).max(1)
        };
        for &(hs, he) in other_holes {
            let sub_segs = plan_aligned_segments(hs, he, per_hole_max, config.min_segment_size);
            for (ss, se) in sub_segs {
                if ss >= se {
                    continue;
                }
                if direct_jobs.len() < max_extra {
                    if let Some(k) = store.ranges.insert_range(ss, se) {
                        direct_jobs.push(k);
                    }
                } else {
                    store.pending_ranges.push_back((ss, se));
                }
            }
        }
    }

    let total_initial = 1 + direct_jobs.len();
    if total_initial > 1 || config.max_connections > 1 || !store.pending_ranges.is_empty() {
        store.multi_enabled = true;
    }

    let mut workers = Vec::with_capacity(config.max_connections);
    {
        let mut env = WorkerEnv {
            config,
            strategy: &strategy,
            file_id: opened.file_id,
            direct_io_enabled: opened.direct_io_enabled,
            store: &mut store,
            ids,
        };
        let wid0 = env.ids.next_worker();
        workers.push(Worker::start(
            wid0,
            WorkerInit::ExistingWithRetry {
                range_key: range_idx_0,
                initial_start: s0,
                requested_len: e0 - s0,
                stream_id: body0.stream_id,
                version: body0.http_version,
                connection_close: body0.connection_close,
            },
            &mut env,
            out,
        ));

        for k in direct_jobs {
            let wid = env.ids.next_worker();
            workers.push(Worker::start(
                wid,
                WorkerInit::DialRange { range_key: k },
                &mut env,
                out,
            ));
        }

        let extra_stealers = config.max_connections.saturating_sub(workers.len());
        if extra_stealers > 0 && !strategy.explicitly_rejects_range() {
            for _ in 0..extra_stealers {
                let wid = env.ids.next_worker();
                workers.push(Worker::start(wid, WorkerInit::StealOnly, &mut env, out));
            }
        }
    }

    TaskState::RunningMulti(Box::new(MultiRunState {
        strategy,
        opened,
        file_size,
        store,
        workers,
    }))
}

fn handle_running_multi(
    mut multi: Box<MultiRunState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    let Ok(worker_event) = WorkerEvent::try_from(event) else {
        return (TaskState::RunningMulti(multi), false);
    };

    // 稠密小数组直接按槽位扫描匹配（零 HashMap、零克隆）
    let Some(idx) = multi
        .workers
        .iter()
        .position(|w| w.matches_worker_event(&worker_event))
    else {
        return (TaskState::RunningMulti(multi), false);
    };

    let consumed = {
        let mut env = WorkerEnv {
            config,
            strategy: &multi.strategy,
            file_id: multi.opened.file_id,
            direct_io_enabled: multi.opened.direct_io_enabled,
            store: &mut multi.store,
            ids,
        };
        multi.workers[idx].handle_event(worker_event, &mut env, out)
    };
    if !consumed {
        return (TaskState::RunningMulti(multi), false);
    }

    // 任一工作者失败：直接按值移出 Box<PureError>，取消全部兄弟并等待全部写入句柄关闭后再收尾
    if let Some(err) = multi.workers[idx].take_failed_error() {
        let pending = cancel_multi_workers(&mut multi.store, &mut multi.workers, out);
        let is_io = matches!(err.as_ref(), PureError::Io(_));
        let cp = build_running_checkpoint(
            &multi.strategy,
            &multi.opened,
            &multi.store,
            multi.file_size,
            is_io,
        );
        let inited = PureTaskInitedError {
            source: *err,
            checkpoint: cp,
            output_path: multi.opened.output_path.clone(),
            working_path: multi.opened.failure_working_path(),
        };
        return (
            enter_drain_then_sync(
                multi.opened,
                pending,
                CloseThen::Fail(Box::new(inited)),
                ids,
                out,
            ),
            true,
        );
    }

    if multi.workers.iter().all(Worker::is_terminal) {
        let mode = multi.store.mode;
        return (
            verify_store_completed_or_fail(
                multi.opened,
                multi.strategy,
                &multi.store,
                multi.file_size,
                mode,
                ids,
                out,
            ),
            true,
        );
    }

    (TaskState::RunningMulti(multi), true)
}

// ───────────────────────── 阶段 5：统一落盘收尾（Sync -> Close -> 可选 Rename） ─────────────────────────

fn build_running_checkpoint(
    strategy: &DefaultHeaderStrategy,
    opened: &OpenedInfo,
    store: &TaskRangeStore,
    file_size: u64,
    is_io_error: bool,
) -> PackedTaskMeta {
    build_failure_checkpoint(
        strategy.snapshot(),
        &store.ranges,
        store.pending_ranges.iter().copied(),
        &store.dirty_ranges,
        opened.start_offset,
        file_size,
        is_io_error,
    )
}

/// 终态不变量兜底校验：仅当活跃区间、待领队列与脏区间全部清空时才允许进入完成落盘；
/// 若仍存在未完成字节，转为携带完整断点的失败收尾，绝不静默丢字节并虚报 `Completed`。
fn verify_store_completed_or_fail(
    opened: OpenedInfo,
    strategy: DefaultHeaderStrategy,
    store: &TaskRangeStore,
    file_size: u64,
    mode: ConnectionMode,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    if store.ranges.is_empty() && store.pending_ranges.is_empty() && store.dirty_ranges.is_empty() {
        return enter_complete_sync(opened, strategy, file_size, mode, false, ids, out);
    }
    let unfinished = collect_unfinished_ranges(
        &store.ranges,
        store.pending_ranges.iter().copied(),
        &store.dirty_ranges,
    );
    let remaining_bytes: u64 = unfinished.iter().map(|&(s, e)| e.saturating_sub(s)).sum();
    let cp = build_running_checkpoint(&strategy, &opened, store, file_size, false);
    let inited = PureTaskInitedError {
        source: PureError::UnexpectedEof {
            expected: file_size,
            actual: file_size.saturating_sub(remaining_bytes),
        },
        checkpoint: cp,
        output_path: opened.output_path.clone(),
        working_path: opened.failure_working_path(),
    };
    enter_sync_then(opened, CloseThen::Fail(Box::new(inited)), ids, out)
}

fn enter_drain_then_sync(
    opened: OpenedInfo,
    pending_handles: Vec<WriteHandleId>,
    then: CloseThen,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    if pending_handles.is_empty() {
        return enter_sync_then(opened, then, ids, out);
    }
    TaskState::ClosingFile(Box::new(ClosingFileState {
        opened,
        step: ClosingFileStep::DrainingWriters {
            pending_handles,
            then,
        },
    }))
}

fn enter_complete_sync(
    opened: OpenedInfo,
    strategy: DefaultHeaderStrategy,
    total_bytes: u64,
    mode: ConnectionMode,
    set_cp_size: bool,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let strategy = Box::new(strategy);
    let then = if opened.need_rename_part {
        CloseThen::RenameThenComplete {
            strategy,
            total_bytes,
            mode,
            set_cp_size,
        }
    } else {
        CloseThen::Complete {
            strategy,
            total_bytes,
            mode,
            set_cp_size,
        }
    };
    enter_sync_then(opened, then, ids, out)
}

fn enter_sync_then(
    opened: OpenedInfo,
    then: CloseThen,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let op_id = ids.next_op();
    out.push(Effect::Fs(FsEffect::SyncFile {
        op_id,
        file_id: opened.file_id,
    }));
    TaskState::ClosingFile(Box::new(ClosingFileState {
        opened,
        step: ClosingFileStep::Syncing { op_id, then },
    }))
}

fn enter_close_then(
    opened: OpenedInfo,
    then: CloseThen,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let op_id = ids.next_op();
    out.push(Effect::Fs(FsEffect::CloseFile {
        op_id,
        file_id: opened.file_id,
    }));
    TaskState::ClosingFile(Box::new(ClosingFileState {
        opened,
        step: ClosingFileStep::Closing { op_id, then },
    }))
}

fn handle_closing_file(
    closing: ClosingFileState,
    event: Event,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    let ClosingFileState { opened, step } = closing;

    if let ClosingFileStep::DrainingWriters {
        mut pending_handles,
        then,
    } = step
    {
        if let Event::Write(WriteEvent::HandleClosed { handle_id, .. }) = event
            && let Some(pos) = pending_handles.iter().position(|&id| id == handle_id)
        {
            pending_handles.swap_remove(pos);
            let next = if pending_handles.is_empty() {
                enter_sync_then(opened, then, ids, out)
            } else {
                TaskState::ClosingFile(Box::new(ClosingFileState {
                    opened,
                    step: ClosingFileStep::DrainingWriters {
                        pending_handles,
                        then,
                    },
                }))
            };
            return (next, true);
        }
        return (
            TaskState::ClosingFile(Box::new(ClosingFileState {
                opened,
                step: ClosingFileStep::DrainingWriters {
                    pending_handles,
                    then,
                },
            })),
            false,
        );
    }

    let Event::Fs(ev) = event else {
        return (
            TaskState::ClosingFile(Box::new(ClosingFileState { opened, step })),
            false,
        );
    };

    match (step, ev) {
        (
            ClosingFileStep::Syncing { op_id, then },
            FsEvent::FileSynced {
                op_id: got,
                result,
            },
        ) if op_id == got => {
            let close_op = ids.next_op();
            out.push(Effect::Fs(FsEffect::CloseFile {
                op_id: close_op,
                file_id: opened.file_id,
            }));
            let next_then = match (then, result) {
                (CloseThen::Fail(inited), _) => CloseThen::Fail(inited),
                (ok_then, Ok(())) => ok_then,
                (
                    CloseThen::Complete {
                        strategy,
                        total_bytes,
                        set_cp_size,
                        ..
                    }
                    | CloseThen::RenameThenComplete {
                        strategy,
                        total_bytes,
                        set_cp_size,
                        ..
                    },
                    Err(io_err),
                ) => {
                    let mut cp = strategy.into_data();
                    cp.downloaded_offset = if set_cp_size {
                        total_bytes
                    } else {
                        opened.start_offset
                    };
                    CloseThen::Fail(Box::new(PureTaskInitedError {
                        source: PureError::Io(io_err),
                        checkpoint: cp,
                        output_path: opened.output_path.clone(),
                        working_path: opened.failure_working_path(),
                    }))
                }
            };
            (
                TaskState::ClosingFile(Box::new(ClosingFileState {
                    opened,
                    step: ClosingFileStep::Closing {
                        op_id: close_op,
                        then: next_then,
                    },
                })),
                true,
            )
        }
        (ClosingFileStep::Closing { op_id, then }, FsEvent::FileClosed { op_id: got })
            if op_id == got =>
        {
            match then {
                CloseThen::Complete {
                    strategy,
                    total_bytes,
                    mode,
                    set_cp_size,
                } => {
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                    (
                        TaskState::Completed(Box::new(build_download_report(
                            opened,
                            *strategy,
                            total_bytes,
                            mode,
                            set_cp_size,
                        ))),
                        true,
                    )
                }
                CloseThen::RenameThenComplete {
                    strategy,
                    total_bytes,
                    mode,
                    set_cp_size,
                } => {
                    let rename_op = ids.next_op();
                    out.push(Effect::Fs(FsEffect::RenameFile {
                        op_id: rename_op,
                        from: opened.working_path.clone(),
                        to: opened.output_path.clone(),
                    }));
                    (
                        TaskState::ClosingFile(Box::new(ClosingFileState {
                            opened,
                            step: ClosingFileStep::Renaming {
                                op_id: rename_op,
                                strategy,
                                total_bytes,
                                mode,
                                set_cp_size,
                            },
                        })),
                        true,
                    )
                }
                CloseThen::Fail(inited) => {
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                    (TaskState::Failed(PureTaskFailure::Inited(inited)), true)
                }
            }
        }
        (
            ClosingFileStep::Renaming {
                op_id,
                strategy,
                total_bytes,
                mode,
                set_cp_size,
            },
            FsEvent::FileRenamed {
                op_id: got,
                result,
            },
        ) if op_id == got => {
            out.push(Effect::Net(NetEffect::ShutdownSessions));
            match result {
                Ok(()) => (
                    TaskState::Completed(Box::new(build_download_report(
                        opened,
                        *strategy,
                        total_bytes,
                        mode,
                        set_cp_size,
                    ))),
                    true,
                ),
                Err(io_err) => {
                    let mut cp = strategy.into_data();
                    cp.downloaded_offset = total_bytes;
                    cp.unfinished_ranges.clear();
                    (
                        TaskState::Failed(PureTaskFailure::Inited(Box::new(
                            PureTaskInitedError {
                                source: PureError::Io(io_err),
                                checkpoint: cp,
                                output_path: opened.output_path,
                                working_path: Some(opened.working_path),
                            },
                        ))),
                        true,
                    )
                }
            }
        }
        (step, _) => (
            TaskState::ClosingFile(Box::new(ClosingFileState { opened, step })),
            false,
        ),
    }
}

fn build_download_report(
    opened: OpenedInfo,
    strategy: DefaultHeaderStrategy,
    total_bytes: u64,
    mode: ConnectionMode,
    set_cp_size: bool,
) -> DownloadReport {
    let final_url = strategy.final_url().clone();
    let persistent_url = strategy.persistent_url().clone();
    let suggested_filename = strategy.suggested_filename().map(ToString::to_string);
    let restarted_from_zero = strategy.restarted_from_zero();
    let mut checkpoint = strategy.into_data();
    if set_cp_size {
        checkpoint.file_size = Some(total_bytes);
    }
    checkpoint.downloaded_offset = total_bytes;
    checkpoint.unfinished_ranges.clear();
    DownloadReport {
        output_path: opened.output_path,
        final_url,
        persistent_url,
        http_version: opened.http_version,
        total_bytes,
        mode,
        suggested_filename,
        checkpoint,
        restarted_from_zero,
    }
}
