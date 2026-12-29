//! 统一 Sans-I/O 单任务下载引擎门面（[`DownloadEngine`]）。
//!
//! 采用扁平壳 + 阶段独占状态树（`TaskState`）设计，并按生命周期职责拆分为子模块：
//! - `engine.rs`：顶层门面 [`DownloadEngine`]、状态枚举 [`TaskState`]、单点事件分派与取消清理；
//! - `prepare.rs`：启动校验、握手前本地续传预检、首请求握手与文件准备；
//! - `sniff.rs`：未知长度单流、定长单流、两阶段并发嗅探与多流分段调度；
//! - `closing.rs`：在途写入排空、`Sync -> Close -> 可选 Rename` 统一落盘收尾与断点构造。

mod closing;
mod prepare;
mod sniff;

use crate::download::interface::DownloadProgress;
use crate::download::result::DownloadReport;
use crate::pure::config::{NormalizedConfig, OutputTarget, PureDownloadConfig};
use crate::pure::effect::{
    Effect, Event, FsEffect, FsEvent, IdGen, NetEffect, NetEvent, WriteEffect, WriteHandleId,
};
use crate::pure::error::{
    PureError, PureTaskFailure, PureTaskInitedError, PureTaskUninitedError,
};
pub use crate::pure::task_flow::EnginePhase;
use crate::pure::task_flow::{
    CloseThen, ClosingFileState, HandshakeState, LocalCheckState, MultiRunState, OpenedInfo,
    PrepareState, PrepareStep, SingleRunState, SniffState, UnknownRunState, UnknownRunSub,
    UnvalidatedState,
};
use crate::pure::worker::{TaskRangeStore, Worker};
use crate::transport::header_praser::{HeaderStrategy, PackedTaskMeta};

use closing::{build_running_checkpoint, enter_close_then, enter_drain_then_sync, handle_closing_file};
use prepare::{handle_handshaking, handle_local_check, handle_preparing, start_unvalidated};
use sniff::{handle_running_multi, handle_running_single, handle_sniffing, handle_unknown_length};

/// 顶层唯一状态树：每个阶段严格独占自身合法数据，大载荷装箱保证按值移动廉价。
#[derive(Debug, Clone)]
pub(super) enum TaskState {
    Unvalidated(Box<UnvalidatedState>),
    LocalFileCheck(Box<LocalCheckState>),
    Handshaking(Box<HandshakeState>),
    PreparingFile(Box<PrepareState>),
    RunningUnknown(Box<UnknownRunState>),
    RunningSingle(Box<SingleRunState>),
    Sniffing(Box<SniffState>),
    RunningMulti(Box<MultiRunState>),
    /// 统一落盘收尾：`DrainingWriters` -> `SyncFile` -> `CloseFile` ->（可选 `RenameFile`）-> `Completed` / `Failed`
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
    /// 内部不变量：除同步转移方法（`start_into` / `try_handle_event_into` / `into_outcome`）
    /// 执行期间瞬时取出外，对外恒为 `Some(TaskState)`。
    state: Option<TaskState>,
}

impl DownloadEngine {
    /// 创建一个新的未启动下载引擎实例（构造时即完成配置规范化并剥离仅启动用一次的 `default_headers`）。
    pub fn new(
        config: PureDownloadConfig,
        packed: PackedTaskMeta,
        output: OutputTarget,
    ) -> Self {
        let (config, default_headers) = config.into_normalized_parts();
        Self {
            config,
            ids: IdGen::new(),
            state: Some(TaskState::Unvalidated(Box::new(UnvalidatedState {
                packed,
                output,
                default_headers,
            }))),
        }
    }

    /// 查看引擎当前所处的宏观阶段。
    #[inline]
    pub fn phase(&self) -> EnginePhase {
        debug_assert!(self.state.is_some(), "TaskState 不应在对外可见时为空");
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
        debug_assert!(self.state.is_some(), "TaskState 不应在对外可见时为空");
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
        debug_assert!(self.state.is_some(), "TaskState 不应在对外可见时为空");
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

    /// 向引擎喂入一条外部完成事件，同步推进状态机并将新产生的副作用追加到 `out`，
    /// 返回该事件是否被当前阶段实际消费。
    pub fn try_handle_event_into(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        debug_assert!(self.state.is_some(), "TaskState 不应在对外可见时为空");
        let Some(state) = self.state.take() else {
            return false;
        };
        let (next, consumed) = step_state(state, event, &self.config, &mut self.ids, out);
        self.state = Some(next);
        consumed
    }

    /// 向引擎喂入一条外部完成事件，同步推进状态机并将新产生的副作用追加到 `out`。
    pub fn handle_event_into(&mut self, event: Event, out: &mut Vec<Effect>) {
        let _ = self.try_handle_event_into(event, out);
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

// ───────────────────────── 顶层单点事件分派与取消 ─────────────────────────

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
    let stray_opened_file = match &event {
        Event::Fs(FsEvent::FileOpened {
            result: Ok(file), ..
        }) => Some(file.file_id),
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

    // 零泄漏防线：取消、收尾或竞态下到达的未消费数据块、响应流与已打开文件句柄立即回收或关闭
    if !consumed {
        if let Some(chunk_id) = stray_chunk {
            out.push(Effect::Write(WriteEffect::RecycleChunk { chunk_id }));
        }
        if let Some(stream_id) = stray_stream {
            out.push(Effect::Net(NetEffect::DiscardStream { stream_id }));
        }
        if let Some(file_id) = stray_opened_file {
            let op_id = ids.next_op();
            out.push(Effect::Fs(FsEffect::CloseFile { op_id, file_id }));
        }
    }

    (next, consumed)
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
                    part_path: prep.part_path,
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

pub(super) fn cancel_multi_workers(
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
