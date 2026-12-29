//! 统一 Sans-I/O 单任务下载引擎门面（[`DownloadEngine`]）。
//!
//! 采用扁平结构体 + [`TaskPhase`] 枚举标签设计：
//! - 零 `TaskFlow<S>`、零 `Box<S>`、零 `PhantomData`；
//! - 零 `Transitioning` 占位态、零 `usize::MAX` 哨兵、零 `unreachable!()`；
//! - 零 `HashMap<u64, usize>`（`workers` 为稠密小数组，直接按槽位扫描）；
//! - 任一多流工作者遇致命/不可恢复错误（`first_err`）时立即取消全部兄弟工作者并转入收尾。

use std::path::Path;

use crate::download::interface::DownloadProgress;
use crate::download::result::{ConnectionMode, DownloadReport};
use crate::pure::config::{OutputTarget, PureDownloadConfig};
use crate::pure::effect::{
    Effect, Event, FileId, FsEffect, FsEvent, HookEffect, IdGen, NetEffect, NetEvent, StreamId,
    StreamReadMode, TimerEffect, TimerEvent, TimerKind, WriteEffect, WriteEvent,
};
use crate::pure::error::{
    PureError, PureIoError, PureTaskFailure, PureTaskInitedError, PureTaskUninitedError,
};
use crate::pure::redirect::{RedirectMachine, RedirectStep};
use crate::pure::resume::{
    build_failure_checkpoint, is_local_resume_file_valid, part_file_path, required_resume_file_len,
    resolve_output_path, resolve_working_path,
};
use crate::pure::schedule::{first_align_remain, plan_aligned_segments, plan_post_sniff_cutoff};
pub use crate::pure::task_flow::EnginePhase;
use crate::pure::task_flow::{
    FailingStep, FinalizeStep, LocalCheckStep, OpenedInfo, PrepareStep, TaskPhase,
    UnknownLengthState, UnknownStreamSubState,
};
use crate::pure::worker::{TaskRangeStore, Worker, WorkerEnv, WorkerInit};
use crate::transport::header_praser::{
    DefaultHeaderStrategy, HeaderError, HeaderStrategy, PackedTaskMeta,
};
use crate::transport::interface::HttpVersion;

/// 统一 Sans-I/O 单任务下载状态机。
#[derive(Debug, Clone)]
pub struct DownloadEngine {
    config: PureDownloadConfig,
    output: OutputTarget,
    /// 握手前持久化元数据（握手完成后移交至 `strategy`）
    handshake_meta: Option<PackedTaskMeta>,
    /// 握手完成后的单次运行头部策略
    strategy: Option<DefaultHeaderStrategy>,
    /// 文件打开后的公共任务元信息
    opened: Option<OpenedInfo>,
    /// 定长/嗅探/多流阶段共享区间状态
    store: Option<TaskRangeStore>,
    /// 稠密工作者数组（单流/嗅探为 1 元素，多流为并发数元素；直接按槽位扫描）
    workers: Vec<Worker>,
    /// 宏观阶段状态标签
    phase: TaskPhase,
    /// 确定性单调递增 ID 生成器
    ids: IdGen,
}

impl DownloadEngine {
    /// 创建一个新的未启动下载引擎实例。
    pub fn new(
        config: PureDownloadConfig,
        packed: PackedTaskMeta,
        output: OutputTarget,
    ) -> Self {
        Self {
            config,
            output,
            handshake_meta: Some(packed),
            strategy: None,
            opened: None,
            store: None,
            workers: Vec::new(),
            phase: TaskPhase::Unvalidated,
            ids: IdGen::new(),
        }
    }

    /// 查看引擎当前所处的宏观阶段。
    pub fn phase(&self) -> EnginePhase {
        match &self.phase {
            TaskPhase::Unvalidated => EnginePhase::Unvalidated,
            TaskPhase::LocalFileCheck { .. } => EnginePhase::LocalFileCheck,
            TaskPhase::Handshaking { .. } => EnginePhase::Handshaking,
            TaskPhase::PreparingFile { .. } => EnginePhase::PreparingFile,
            TaskPhase::RunningUnknownLength(_) => EnginePhase::RunningUnknownLength,
            TaskPhase::RunningSingle { .. } => EnginePhase::RunningSingle,
            TaskPhase::Sniffing { .. } => EnginePhase::Sniffing,
            TaskPhase::RunningMulti { .. } => EnginePhase::RunningMulti,
            TaskPhase::Finalizing { .. } => EnginePhase::Finalizing,
            TaskPhase::Failing { .. } => EnginePhase::Failing,
            TaskPhase::Completed(_) => EnginePhase::Completed,
            TaskPhase::Failed(_) => EnginePhase::Failed,
        }
    }

    /// 引擎是否已进入终态（`Completed` 或 `Failed`）。
    #[inline]
    pub fn is_terminal(&self) -> bool {
        matches!(self.phase, TaskPhase::Completed(_) | TaskPhase::Failed(_))
    }

    /// 零副作用查询当前下载进度快照。
    #[inline]
    pub fn progress(&self) -> Option<DownloadProgress> {
        match &self.phase {
            TaskPhase::RunningUnknownLength(u) => {
                let start = self.opened.as_ref().map_or(0, |o| o.start_offset);
                Some(DownloadProgress {
                    downloaded_bytes: start + u.total_written,
                    total_bytes: None,
                    active_connections: usize::from(!matches!(
                        u.sub,
                        UnknownStreamSubState::ClosingWriter { .. }
                    )),
                })
            }
            TaskPhase::RunningSingle { .. }
            | TaskPhase::Sniffing { .. }
            | TaskPhase::RunningMulti { .. } => self.store.as_ref().map(TaskRangeStore::progress),
            TaskPhase::Finalizing { total_bytes, .. } => Some(DownloadProgress {
                downloaded_bytes: *total_bytes,
                total_bytes: Some(*total_bytes),
                active_connections: 0,
            }),
            TaskPhase::Completed(report) => Some(DownloadProgress {
                downloaded_bytes: report.total_bytes,
                total_bytes: Some(report.total_bytes),
                active_connections: 0,
            }),
            TaskPhase::Unvalidated
            | TaskPhase::LocalFileCheck { .. }
            | TaskPhase::Handshaking { .. }
            | TaskPhase::PreparingFile { .. }
            | TaskPhase::Failing { .. }
            | TaskPhase::Failed(_) => None,
        }
    }

    /// 启动下载引擎（仅在 `Unvalidated` 态有效），将首批生成的副作用追加到 `out`。
    pub fn start_into(&mut self, out: &mut Vec<Effect>) {
        if !matches!(self.phase, TaskPhase::Unvalidated) {
            return;
        }
        let Some(mut packed) = self.handshake_meta.take() else {
            self.phase = TaskPhase::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(
                PureError::TaskCancelled,
            )));
            return;
        };
        if packed.raw_url.host().is_none() {
            self.phase = TaskPhase::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(
                PureError::InvalidUrl {
                    url: packed.raw_url.to_string(),
                    reason: "URL 缺少主机名".to_string(),
                },
            )));
            return;
        }
        self.config = self.config.clone().into_normalized();
        if !self.config.default_headers.is_empty() {
            packed.custom_headers = packed
                .custom_headers
                .merge_defaults(&self.config.default_headers);
        }

        let has_resume = packed.downloaded_offset > 0 || !packed.unfinished_ranges.is_empty();
        if has_resume && let OutputTarget::File(ref target_path) = self.output {
            let required_len = required_resume_file_len(
                packed.downloaded_offset,
                &packed.unfinished_ranges,
                packed.file_size,
            );
            let op_id = self.ids.next_op();
            let step = if self.config.use_part_file {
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
            self.handshake_meta = Some(packed);
            self.phase = TaskPhase::LocalFileCheck { required_len, step };
            return;
        }

        self.start_handshake(packed, false, out);
    }

    /// 启动下载引擎的便捷版本：分配单个 `Vec<Effect>` 返回。
    pub fn start(&mut self) -> Vec<Effect> {
        let mut emitted = Vec::new();
        self.start_into(&mut emitted);
        emitted
    }

    /// 向引擎喂入一条外部完成事件，同步推进状态机并将新产生的副作用追加到 `out`。
    pub fn handle_event_into(&mut self, event: Event, out: &mut Vec<Effect>) {
        if matches!(event, Event::Cancel) {
            self.handle_cancel(out);
            return;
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

        let consumed = match &self.phase {
            TaskPhase::Unvalidated | TaskPhase::Completed(_) | TaskPhase::Failed(_) => false,
            TaskPhase::LocalFileCheck { .. } => self.handle_local_check(event, out),
            TaskPhase::Handshaking { .. } => self.handle_handshaking(event, out),
            TaskPhase::PreparingFile { .. } => self.handle_preparing(event, out),
            TaskPhase::RunningUnknownLength(_) => self.handle_unknown_length(event, out),
            TaskPhase::RunningSingle { .. } => self.handle_running_single(event, out),
            TaskPhase::Sniffing { .. } => self.handle_sniffing(event, out),
            TaskPhase::RunningMulti { .. } => self.handle_running_multi(event, out),
            TaskPhase::Finalizing { .. } => self.handle_finalizing(event, out),
            TaskPhase::Failing { .. } => self.handle_failing(event, out),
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
    }

    /// 向引擎喂入一条外部完成事件的便捷版本。
    pub fn handle_event(&mut self, event: Event) -> Vec<Effect> {
        let mut emitted = Vec::new();
        self.handle_event_into(event, &mut emitted);
        emitted
    }

    /// 在到达终态后消费引擎并提取最终结果；若尚未到达终态则返回 `Err(self)`。
    #[allow(clippy::result_large_err)]
    pub fn into_outcome(self) -> Result<Result<DownloadReport, PureTaskFailure>, Self> {
        match self.phase {
            TaskPhase::Completed(report) => Ok(Ok(report)),
            TaskPhase::Failed(failure) => Ok(Err(failure)),
            _ => Err(self),
        }
    }

    // ───────────────────────── 取消处理 ─────────────────────────

    fn handle_cancel(&mut self, out: &mut Vec<Effect>) {
        match &mut self.phase {
            TaskPhase::Unvalidated | TaskPhase::LocalFileCheck { .. } => {
                if matches!(self.phase, TaskPhase::LocalFileCheck { .. }) {
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                }
                self.phase = TaskPhase::Failed(PureTaskFailure::Uninited(
                    PureTaskUninitedError::from(PureError::TaskCancelled),
                ));
            }
            TaskPhase::Handshaking { redirect, .. } => {
                out.extend(redirect.cancel_effects());
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                self.phase = TaskPhase::Failed(PureTaskFailure::Uninited(
                    PureTaskUninitedError::from(PureError::TaskCancelled),
                ));
            }
            TaskPhase::PreparingFile {
                body0_stream,
                output_path,
                step,
                ..
            } => {
                let stream_id = *body0_stream;
                out.push(Effect::Net(NetEffect::DiscardStream { stream_id }));
                if let PrepareStep::SettingFileLen { file_id, .. } = step {
                    let close_op = self.ids.next_op();
                    out.push(Effect::Fs(FsEffect::CloseFile {
                        op_id: close_op,
                        file_id: *file_id,
                    }));
                    let out_path = output_path.clone();
                    let checkpoint = self
                        .strategy
                        .take()
                        .map_or_else(
                            || PackedTaskMeta::new("http://invalid".parse().expect("const uri")),
                            DefaultHeaderStrategy::into_data,
                        );
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                    self.phase = TaskPhase::Failed(PureTaskFailure::Inited(Box::new(
                        PureTaskInitedError {
                            source: PureError::TaskCancelled,
                            checkpoint,
                            output_path: Some(out_path),
                        },
                    )));
                    return;
                }
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                self.phase = TaskPhase::Failed(PureTaskFailure::Uninited(
                    PureTaskUninitedError::from(PureError::TaskCancelled),
                ));
            }
            TaskPhase::RunningUnknownLength(u) => {
                if let Some(tid) = u.read_timer.take() {
                    out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
                }
                if !matches!(u.sub, UnknownStreamSubState::ClosingWriter { .. }) {
                    out.push(Effect::Net(NetEffect::DiscardStream {
                        stream_id: u.stream_id,
                    }));
                    out.push(Effect::Write(WriteEffect::AbortAndClose {
                        handle_id: u.handle_id,
                    }));
                }
                let cp = self
                    .strategy
                    .as_ref()
                    .expect("strategy alive")
                    .snapshot();
                self.enter_failing(PureError::TaskCancelled, cp, out);
            }
            TaskPhase::RunningSingle { file_size, .. } => {
                let file_size = *file_size;
                self.cancel_all_workers(out);
                let cp = self.build_checkpoint(file_size, false);
                self.enter_failing(PureError::TaskCancelled, cp, out);
            }
            TaskPhase::Sniffing {
                file_size, sniffer, ..
            } => {
                let file_size = *file_size;
                out.extend(sniffer.cancel_effects());
                self.cancel_all_workers(out);
                let cp = self.build_checkpoint(file_size, false);
                self.enter_failing(PureError::TaskCancelled, cp, out);
            }
            TaskPhase::RunningMulti { file_size, .. } => {
                let file_size = *file_size;
                self.cancel_all_workers(out);
                let cp = self.build_checkpoint(file_size, false);
                self.enter_failing(PureError::TaskCancelled, cp, out);
            }
            TaskPhase::Finalizing { .. }
            | TaskPhase::Failing { .. }
            | TaskPhase::Completed(_)
            | TaskPhase::Failed(_) => {}
        }
    }

    fn cancel_all_workers(&mut self, out: &mut Vec<Effect>) {
        if let Some(store) = self.store.as_mut() {
            store.aborted = true;
            for w in &mut self.workers {
                w.cancel(store, out);
            }
        }
    }

    // ───────────────────────── 阶段 1：握手前本地续传预检 ─────────────────────────

    fn handle_local_check(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        let Event::Fs(FsEvent::StatResult { op_id, file_size }) = event else {
            return false;
        };
        let TaskPhase::LocalFileCheck { required_len, step } = &mut self.phase else {
            return false;
        };
        match step {
            LocalCheckStep::CheckingPartThenTarget {
                op_id: expected,
                target_path,
            } if *expected == op_id => {
                if file_size.is_none() {
                    let next_op = self.ids.next_op();
                    out.push(Effect::Fs(FsEffect::StatFile {
                        op_id: next_op,
                        path: target_path.clone(),
                    }));
                    *step = LocalCheckStep::CheckingSingle { op_id: next_op };
                    return true;
                }
            }
            LocalCheckStep::CheckingSingle { op_id: expected } if *expected == op_id => {}
            _ => return false,
        }

        let required_len = *required_len;
        let Some(mut packed) = self.handshake_meta.take() else {
            return true;
        };
        let mut force_restart_from_zero = false;
        if !is_local_resume_file_valid(file_size, required_len) {
            packed.downloaded_offset = 0;
            packed.unfinished_ranges.clear();
            force_restart_from_zero = true;
        }
        self.start_handshake(packed, force_restart_from_zero, out);
        true
    }

    // ───────────────────────── 阶段 2：首请求握手 ─────────────────────────

    fn start_handshake(
        &mut self,
        packed: PackedTaskMeta,
        force_restart_from_zero: bool,
        out: &mut Vec<Effect>,
    ) {
        let (req_url, req_headers) = DefaultHeaderStrategy::resume_download(&packed);
        let req_id = self.ids.next_req();
        let timeout = self
            .config
            .connect_timeout
            .map(|d| (self.ids.next_timer(), d));
        let (redirect, effs) = RedirectMachine::start(
            req_url,
            req_headers,
            false,
            self.config.max_redirects,
            req_id,
            timeout,
        );
        out.extend(effs);
        self.handshake_meta = Some(packed);
        self.phase = TaskPhase::Handshaking {
            force_restart_from_zero,
            redirect,
        };
    }

    fn handle_handshaking(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        match event {
            Event::Net(NetEvent::HopResponse { req_id, result }) => {
                let TaskPhase::Handshaking {
                    force_restart_from_zero,
                    redirect,
                } = &mut self.phase
                else {
                    return false;
                };
                if redirect.active_req() != req_id {
                    return false;
                }
                let force_restart = *force_restart_from_zero;
                let step = redirect.on_hop_response(req_id, result, || self.ids.next_req(), out);
                match step {
                    None | Some(RedirectStep::Continue) => {}
                    Some(RedirectStep::Failed(err)) => {
                        self.handshake_meta = None;
                        out.push(Effect::Net(NetEffect::ShutdownSessions));
                        self.phase = TaskPhase::Failed(PureTaskFailure::Uninited(
                            PureTaskUninitedError::from(err),
                        ));
                    }
                    Some(RedirectStep::Completed(done)) => {
                        let Some(packed) = self.handshake_meta.take() else {
                            return true;
                        };
                        let res = done.response.with_httparse_headers(|raw_hdrs| {
                            DefaultHeaderStrategy::from_full_response_header(
                                packed.clone(),
                                done.final_url,
                                done.persistent_url,
                                done.response.status,
                                raw_hdrs,
                            )
                        });
                        match res {
                            Ok(mut strategy) => {
                                if force_restart {
                                    strategy.restarted_from_zero = true;
                                }
                                self.begin_prepare_file(
                                    strategy,
                                    done.response.version,
                                    done.response.stream_id,
                                    done.response.connection_close,
                                    out,
                                );
                            }
                            Err(HeaderError::ValidatorMismatch)
                                if packed.downloaded_offset > 0
                                    || !packed.unfinished_ranges.is_empty() =>
                            {
                                out.push(Effect::Net(NetEffect::DiscardStream {
                                    stream_id: done.response.stream_id,
                                }));
                                out.push(Effect::Hook(HookEffect::RecordNonFatalError(
                                    PureError::ValidatorMismatch,
                                )));
                                let mut reset = packed;
                                reset.downloaded_offset = 0;
                                reset.unfinished_ranges.clear();
                                reset.etag = None;
                                reset.last_modified = None;
                                reset.file_size = None;
                                self.start_handshake(reset, true, out);
                            }
                            Err(header_err) => {
                                out.push(Effect::Net(NetEffect::DiscardStream {
                                    stream_id: done.response.stream_id,
                                }));
                                out.push(Effect::Net(NetEffect::ShutdownSessions));
                                self.phase = TaskPhase::Failed(PureTaskFailure::Uninited(
                                    PureTaskUninitedError::from(PureError::from(header_err)),
                                ));
                            }
                        }
                    }
                }
                true
            }
            Event::Timer(TimerEvent::Fired { timer_id }) => {
                let TaskPhase::Handshaking { redirect, .. } = &mut self.phase else {
                    return false;
                };
                if let Some(RedirectStep::Failed(err)) = redirect.on_timer_fired(timer_id, out) {
                    self.handshake_meta = None;
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                    self.phase = TaskPhase::Failed(PureTaskFailure::Uninited(
                        PureTaskUninitedError::from(err),
                    ));
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    // ───────────────────────── 阶段 3：文件准备 ─────────────────────────

    fn begin_prepare_file(
        &mut self,
        strategy: DefaultHeaderStrategy,
        http_version: HttpVersion,
        body0_stream: StreamId,
        body0_conn_close: bool,
        out: &mut Vec<Effect>,
    ) {
        let output_path = resolve_output_path(
            &self.output,
            strategy.suggested_filename(),
            strategy.final_url(),
            strategy.persistent_url(),
        );
        let has_holes = !strategy.packed.unfinished_ranges.is_empty();
        let is_resuming = (strategy.effective_start_offset() > 0 || has_holes)
            && !strategy.restarted_from_zero();
        let (working_path, need_rename_part) = resolve_working_path(
            &output_path,
            self.config.use_part_file,
            is_resuming,
            true,
            false,
        );

        let step = if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let op_id = self.ids.next_op();
            out.push(Effect::Fs(FsEffect::CreateDirAll {
                op_id,
                path: parent.to_path_buf(),
            }));
            PrepareStep::CreatingParentDir { op_id }
        } else {
            self.next_step_after_dir(&output_path, &working_path, is_resuming, out)
        };

        self.strategy = Some(strategy);
        self.phase = TaskPhase::PreparingFile {
            http_version,
            body0_stream,
            body0_conn_close,
            output_path,
            working_path,
            need_rename_part,
            is_resuming,
            step,
        };
    }

    fn next_step_after_dir(
        &mut self,
        output_path: &Path,
        working_path: &Path,
        is_resuming: bool,
        out: &mut Vec<Effect>,
    ) -> PrepareStep {
        if is_resuming {
            let op_id = self.ids.next_op();
            if self.config.use_part_file {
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
        } else {
            let op_id = self.ids.next_op();
            out.push(Effect::Fs(FsEffect::OpenFile {
                op_id,
                path: working_path.to_path_buf(),
                truncate: true,
                try_direct_io: true,
            }));
            PrepareStep::OpeningFile { op_id }
        }
    }

    fn handle_preparing(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        let Event::Fs(ev) = event else {
            return false;
        };
        enum PrepAction {
            Continue,
            ValidateAndOpen(Option<u64>),
            DispatchRunning(FileId),
            FailUninited(PureIoError),
            FailAfterOpen(FileId, PureIoError),
        }

        let action = {
            let TaskPhase::PreparingFile {
                output_path,
                working_path,
                need_rename_part,
                is_resuming,
                step,
                ..
            } = &mut self.phase
            else {
                return false;
            };
            match (&*step, ev) {
                (PrepareStep::CreatingParentDir { op_id }, FsEvent::DirCreated { op_id: got, result })
                    if *op_id == got =>
                {
                    match result {
                        Ok(()) => {
                            let next_step = if *is_resuming {
                                let op_id = self.ids.next_op();
                                if self.config.use_part_file {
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
                                        path: output_path.clone(),
                                    }));
                                    PrepareStep::StatTargetForResume {
                                        op_id,
                                        part_exists: false,
                                    }
                                }
                            } else {
                                let op_id = self.ids.next_op();
                                out.push(Effect::Fs(FsEffect::OpenFile {
                                    op_id,
                                    path: working_path.clone(),
                                    truncate: true,
                                    try_direct_io: true,
                                }));
                                PrepareStep::OpeningFile { op_id }
                            };
                            *step = next_step;
                            PrepAction::Continue
                        }
                        Err(io_err) => PrepAction::FailUninited(io_err),
                    }
                }
                (
                    PrepareStep::StatPartForResume { op_id, part_path },
                    FsEvent::StatResult {
                        op_id: got,
                        file_size,
                    },
                ) if *op_id == got => {
                    if let Some(len) = file_size {
                        *working_path = part_path.clone();
                        *need_rename_part = true;
                        PrepAction::ValidateAndOpen(Some(len))
                    } else {
                        let next_op = self.ids.next_op();
                        out.push(Effect::Fs(FsEffect::StatFile {
                            op_id: next_op,
                            path: output_path.clone(),
                        }));
                        *step = PrepareStep::StatTargetForResume {
                            op_id: next_op,
                            part_exists: false,
                        };
                        PrepAction::Continue
                    }
                }
                (
                    PrepareStep::StatTargetForResume { op_id, part_exists },
                    FsEvent::StatResult {
                        op_id: got,
                        file_size,
                    },
                ) if *op_id == got => {
                    let (wp, rename) = resolve_working_path(
                        output_path,
                        self.config.use_part_file,
                        *is_resuming,
                        *part_exists,
                        file_size.is_some(),
                    );
                    *working_path = wp;
                    *need_rename_part = rename;
                    PrepAction::ValidateAndOpen(file_size)
                }
                (PrepareStep::OpeningFile { op_id }, FsEvent::FileOpened { op_id: got, result })
                    if *op_id == got =>
                {
                    match result {
                        Ok(opened) => {
                            let total = self.strategy.as_ref().and_then(DefaultHeaderStrategy::file_size);
                            if let Some(total_size) = total {
                                let set_op = self.ids.next_op();
                                out.push(Effect::Fs(FsEffect::SetFileLen {
                                    op_id: set_op,
                                    file_id: opened.file_id,
                                    len: total_size,
                                }));
                                *step = PrepareStep::SettingFileLen {
                                    op_id: set_op,
                                    file_id: opened.file_id,
                                };
                                PrepAction::Continue
                            } else {
                                PrepAction::DispatchRunning(opened.file_id)
                            }
                        }
                        Err(io_err) => PrepAction::FailUninited(io_err),
                    }
                }
                (
                    PrepareStep::SettingFileLen { op_id, file_id },
                    FsEvent::FileLenSet { op_id: got, result },
                ) if *op_id == got => match result {
                    Ok(()) => PrepAction::DispatchRunning(*file_id),
                    Err(io_err) => PrepAction::FailAfterOpen(*file_id, io_err),
                },
                _ => return false,
            }
        };

        match action {
            PrepAction::Continue => {}
            PrepAction::ValidateAndOpen(actual_len) => {
                let Some(strategy) = self.strategy.as_ref() else {
                    return true;
                };
                let start_offset = strategy.effective_start_offset();
                let min_existing = required_resume_file_len(
                    start_offset,
                    &strategy.packed.unfinished_ranges,
                    strategy.file_size(),
                );
                if !is_local_resume_file_valid(actual_len, min_existing) {
                    let (body0_stream, output_path, working_path) = match &self.phase {
                        TaskPhase::PreparingFile {
                            body0_stream,
                            output_path,
                            working_path,
                            ..
                        } => (*body0_stream, output_path.clone(), working_path.clone()),
                        _ => return true,
                    };
                    out.push(Effect::Net(NetEffect::DiscardStream {
                        stream_id: body0_stream,
                    }));
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                    let mut reset_cp = self.strategy.take().expect("strategy alive").into_data();
                    reset_cp.downloaded_offset = 0;
                    reset_cp.unfinished_ranges.clear();
                    self.phase = TaskPhase::Failed(PureTaskFailure::Inited(Box::new(
                        PureTaskInitedError {
                            source: PureError::Io(PureIoError::new(
                                std::io::ErrorKind::InvalidData,
                                format!(
                                    "本地续传文件 {} 缺失或长度不足（期望至少 {min_existing} 字节，实际 {actual_len:?} 字节）",
                                    working_path.display()
                                ),
                            )),
                            checkpoint: reset_cp,
                            output_path: Some(output_path),
                        },
                    )));
                    return true;
                }
                if let TaskPhase::PreparingFile {
                    working_path,
                    is_resuming,
                    step,
                    ..
                } = &mut self.phase
                {
                    let op_id = self.ids.next_op();
                    out.push(Effect::Fs(FsEffect::OpenFile {
                        op_id,
                        path: working_path.clone(),
                        truncate: !*is_resuming,
                        try_direct_io: true,
                    }));
                    *step = PrepareStep::OpeningFile { op_id };
                }
            }
            PrepAction::DispatchRunning(file_id) => {
                self.dispatch_running(file_id, out);
            }
            PrepAction::FailUninited(io_err) => {
                if let TaskPhase::PreparingFile { body0_stream, .. } = &self.phase {
                    out.push(Effect::Net(NetEffect::DiscardStream {
                        stream_id: *body0_stream,
                    }));
                }
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                self.strategy = None;
                self.phase = TaskPhase::Failed(PureTaskFailure::Uninited(
                    PureTaskUninitedError::from(PureError::Io(io_err)),
                ));
            }
            PrepAction::FailAfterOpen(file_id, io_err) => {
                let (body0_stream, output_path) = match &self.phase {
                    TaskPhase::PreparingFile {
                        body0_stream,
                        output_path,
                        ..
                    } => (*body0_stream, output_path.clone()),
                    _ => return true,
                };
                out.push(Effect::Net(NetEffect::DiscardStream {
                    stream_id: body0_stream,
                }));
                let close_op = self.ids.next_op();
                out.push(Effect::Fs(FsEffect::CloseFile {
                    op_id: close_op,
                    file_id,
                }));
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                let checkpoint = self.strategy.take().expect("strategy alive").into_data();
                self.phase = TaskPhase::Failed(PureTaskFailure::Inited(Box::new(
                    PureTaskInitedError {
                        source: PureError::Io(io_err),
                        checkpoint,
                        output_path: Some(output_path),
                    },
                )));
            }
        }
        true
    }

    fn dispatch_running(&mut self, file_id: FileId, out: &mut Vec<Effect>) {
        let (http_version, body0_stream, body0_conn_close, output_path, working_path, need_rename_part) =
            match &mut self.phase {
                TaskPhase::PreparingFile {
                    http_version,
                    body0_stream,
                    body0_conn_close,
                    output_path,
                    working_path,
                    need_rename_part,
                    ..
                } => (
                    *http_version,
                    *body0_stream,
                    *body0_conn_close,
                    std::mem::take(output_path),
                    std::mem::take(working_path),
                    *need_rename_part,
                ),
                _ => return,
            };

        let strategy = self.strategy.as_ref().expect("strategy alive");
        let has_holes = !strategy.packed.unfinished_ranges.is_empty();
        let start_offset = strategy.effective_start_offset();

        self.opened = Some(OpenedInfo {
            http_version,
            file_id,
            output_path,
            working_path,
            need_rename_part,
            start_offset,
        });

        // 1. 0 字节文件或 416 已完成快速路径
        if !strategy.is_chunked() && !has_holes && strategy.file_size() == Some(start_offset) {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: body0_stream,
            }));
            out.push(Effect::Hook(HookEffect::ReportProgress(DownloadProgress {
                downloaded_bytes: start_offset,
                total_bytes: Some(start_offset),
                active_connections: 0,
            })));
            self.enter_finalizing(start_offset, ConnectionMode::SingleConnect, false, out);
            return;
        }

        // 2. 分支 A：HTTP/1.1 Transfer-Encoding: chunked
        if !has_holes && strategy.is_chunked() && matches!(http_version, HttpVersion::Http11) {
            self.start_unknown_length(file_id, start_offset, body0_stream, StreamReadMode::Chunked, out);
            return;
        }

        // 3. 分支 B：未知总长度（H1 EOF / H2 END_STREAM / H3 FIN）
        let Some(file_size) = strategy.file_size() else {
            self.start_unknown_length(file_id, start_offset, body0_stream, StreamReadMode::Eof, out);
            return;
        };

        // 4. 分支 C1：多段离散空洞恢复
        let use_holes = has_holes && !strategy.restarted_from_zero();
        if use_holes {
            self.start_holes_resume(
                file_id,
                http_version,
                file_size,
                body0_stream,
                body0_conn_close,
                out,
            );
            return;
        }

        // 5. 分支 C2/C3：已知总长度（单流直下 或 两阶段并发嗅探）
        let planned = plan_aligned_segments(
            start_offset,
            file_size,
            self.config.max_connections,
            self.config.min_segment_size,
        );
        let can_sniff = self.config.max_connections > 1
            && !strategy.explicitly_rejects_range()
            && planned.len() >= 2;

        let mut store = TaskRangeStore::new(start_offset, Some(file_size));
        let range_key_0 = store
            .ranges
            .insert_range(start_offset, file_size)
            .expect("start_offset < file_size");
        let wid0 = self.ids.next_worker();
        let worker0 = {
            let mut env = WorkerEnv {
                config: &self.config,
                strategy,
                file_id,
                store: &mut store,
                ids: &mut self.ids,
            };
            Worker::start(
                wid0,
                WorkerInit::ExistingDirect {
                    range_key: range_key_0,
                    start_pos: start_offset,
                    requested_len: file_size - start_offset,
                    stream_id: body0_stream,
                    version: http_version,
                    connection_close: body0_conn_close,
                },
                &mut env,
                out,
            )
        };
        self.workers.clear();
        self.workers.push(worker0);

        if !can_sniff {
            self.store = Some(store);
            self.phase = TaskPhase::RunningSingle { file_size };
            return;
        }

        let (probe_start, probe_end) = planned[1];
        let (probe_url, probe_headers) = strategy.build_part_header(probe_start, probe_end);
        let req_id = self.ids.next_req();
        let timeout = self
            .config
            .connect_timeout
            .map(|d| (self.ids.next_timer(), d));
        let (sniffer, effs) = RedirectMachine::start(
            probe_url,
            probe_headers,
            true,
            self.config.max_redirects,
            req_id,
            timeout,
        );
        out.extend(effs);

        self.store = Some(store);
        self.phase = TaskPhase::Sniffing {
            file_size,
            range_key_0,
            planned,
            sniffer,
        };
    }

    // ───────────────────────── 阶段 4A：未知长度单流 ─────────────────────────

    fn start_unknown_length(
        &mut self,
        file_id: FileId,
        start_offset: u64,
        stream_id: StreamId,
        mode: StreamReadMode,
        out: &mut Vec<Effect>,
    ) {
        let handle_id = self.ids.next_write_handle();
        out.push(Effect::Write(WriteEffect::OpenHandle {
            handle_id,
            file_id,
            start_offset,
        }));
        let mut state = UnknownLengthState {
            stream_id,
            mode,
            handle_id,
            first_align_remain: first_align_remain(start_offset, self.config.buffer_size),
            total_written: 0,
            read_timer: None,
            read_activity: false,
            sub: UnknownStreamSubState::Reading,
        };
        Self::issue_unknown_read(&self.config, &mut self.ids, &mut state, out);
        self.phase = TaskPhase::RunningUnknownLength(state);
    }

    fn issue_unknown_read(
        config: &PureDownloadConfig,
        ids: &mut IdGen,
        state: &mut UnknownLengthState,
        out: &mut Vec<Effect>,
    ) {
        let max_bytes = if state.first_align_remain > 0 {
            state.first_align_remain
        } else {
            config.buffer_size
        };
        out.push(Effect::Net(NetEffect::ReadChunk {
            stream_id: state.stream_id,
            max_bytes,
            is_exact_tail: false,
            mode: state.mode,
        }));
        if state.read_timer.is_none()
            && let Some(dur) = config.read_timeout
        {
            let tid = ids.next_timer();
            out.push(Effect::Timer(TimerEffect::Start {
                timer_id: tid,
                duration: dur,
                kind: TimerKind::ReadTimeout(state.stream_id),
            }));
            state.read_timer = Some(tid);
            state.read_activity = false;
        }
        state.sub = UnknownStreamSubState::Reading;
    }

    fn handle_unknown_length(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        match event {
            Event::Net(net_ev) => {
                let TaskPhase::RunningUnknownLength(u) = &mut self.phase else {
                    return false;
                };
                if !matches!(u.sub, UnknownStreamSubState::Reading) {
                    return false;
                }
                match net_ev {
                    NetEvent::StreamChunk { stream_id, chunk } if stream_id == u.stream_id => {
                        u.read_activity = true;
                        if chunk.len == 0 {
                            out.push(Effect::Write(WriteEffect::RecycleChunk {
                                chunk_id: chunk.id,
                            }));
                            Self::unknown_enter_close(u, None, out);
                        } else {
                            out.push(Effect::Write(WriteEffect::PushChunk {
                                handle_id: u.handle_id,
                                chunk_id: chunk.id,
                                accept_len: chunk.len,
                            }));
                            u.sub = UnknownStreamSubState::PushingWrite {
                                chunk_id: chunk.id,
                                len: chunk.len,
                            };
                        }
                        true
                    }
                    NetEvent::StreamEof { stream_id, .. } if stream_id == u.stream_id => {
                        Self::unknown_enter_close(u, None, out);
                        true
                    }
                    NetEvent::StreamError { stream_id, error } if stream_id == u.stream_id => {
                        Self::unknown_enter_abort(u, error, out);
                        true
                    }
                    _ => false,
                }
            }
            Event::Write(WriteEvent::ChunkAccepted {
                handle_id,
                chunk_id,
                result,
            }) => {
                let TaskPhase::RunningUnknownLength(u) = &mut self.phase else {
                    return false;
                };
                if handle_id != u.handle_id {
                    return false;
                }
                let UnknownStreamSubState::PushingWrite {
                    chunk_id: expected,
                    len,
                } = u.sub
                else {
                    return false;
                };
                if chunk_id != expected {
                    return false;
                }
                match result {
                    Ok(()) => {
                        if u.first_align_remain > 0 {
                            u.first_align_remain = u.first_align_remain.saturating_sub(len);
                        }
                        u.total_written += len as u64;
                        Self::issue_unknown_read(&self.config, &mut self.ids, u, out);
                    }
                    Err(io_err) => {
                        Self::unknown_enter_abort(u, PureError::Io(io_err), out);
                    }
                }
                true
            }
            Event::Write(WriteEvent::HandleClosed { handle_id, result }) => {
                let outcome = {
                    let TaskPhase::RunningUnknownLength(u) = &mut self.phase else {
                        return false;
                    };
                    if handle_id != u.handle_id {
                        return false;
                    }
                    let UnknownStreamSubState::ClosingWriter { pending_err } = &mut u.sub else {
                        return false;
                    };
                    let total_written = u.total_written;
                    match (pending_err.take(), result) {
                        (Some(e), _) => Err(e),
                        (None, Err(io_err)) => Err(PureError::Io(io_err)),
                        (None, Ok(())) => Ok(total_written),
                    }
                };
                match outcome {
                    Ok(total_written) => {
                        let start = self.opened.as_ref().expect("opened").start_offset;
                        self.enter_finalizing(
                            start + total_written,
                            ConnectionMode::SingleConnect,
                            true,
                            out,
                        );
                    }
                    Err(err) => {
                        let cp = self.strategy.as_ref().expect("strategy").snapshot();
                        self.enter_failing(err, cp, out);
                    }
                }
                true
            }
            Event::Timer(TimerEvent::Fired { timer_id }) => {
                let TaskPhase::RunningUnknownLength(u) = &mut self.phase else {
                    return false;
                };
                if u.read_timer != Some(timer_id) {
                    return false;
                }
                u.read_timer = None;
                match u.sub {
                    UnknownStreamSubState::Reading if !u.read_activity => {
                        let stage = match u.mode {
                            StreamReadMode::Chunked => "分块响应体读取",
                            _ => "EOF 响应体读取",
                        };
                        Self::unknown_enter_abort(u, PureError::Timeout { stage }, out);
                    }
                    UnknownStreamSubState::Reading => {
                        // 窗口内收到过活跃数据：按需续期看门狗定时器
                        u.read_activity = false;
                        if let Some(dur) = self.config.read_timeout {
                            let next_tid = self.ids.next_timer();
                            out.push(Effect::Timer(TimerEffect::Start {
                                timer_id: next_tid,
                                duration: dur,
                                kind: TimerKind::ReadTimeout(u.stream_id),
                            }));
                            u.read_timer = Some(next_tid);
                        }
                    }
                    UnknownStreamSubState::PushingWrite { .. } => {
                        // 写入背压等待期间不属于网络读停滞：撤除读定时器且不再无限续期；
                        // 背压解除后由 issue_unknown_read 重新启动新窗口。
                        u.read_activity = false;
                    }
                    UnknownStreamSubState::ClosingWriter { .. } => {}
                }
                true
            }
            _ => false,
        }
    }

    fn unknown_enter_close(
        u: &mut UnknownLengthState,
        pending_err: Option<PureError>,
        out: &mut Vec<Effect>,
    ) {
        if let Some(tid) = u.read_timer.take() {
            out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
        }
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: u.stream_id,
        }));
        out.push(Effect::Write(WriteEffect::FlushAndClose {
            handle_id: u.handle_id,
        }));
        u.sub = UnknownStreamSubState::ClosingWriter { pending_err };
    }

    fn unknown_enter_abort(u: &mut UnknownLengthState, err: PureError, out: &mut Vec<Effect>) {
        if let Some(tid) = u.read_timer.take() {
            out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
        }
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: u.stream_id,
        }));
        out.push(Effect::Write(WriteEffect::AbortAndClose {
            handle_id: u.handle_id,
        }));
        u.sub = UnknownStreamSubState::ClosingWriter {
            pending_err: Some(err),
        };
    }

    // ───────────────────────── 阶段 4B：定长单流 ─────────────────────────

    fn handle_running_single(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        let TaskPhase::RunningSingle { file_size } = self.phase else {
            return false;
        };
        let did = self.dispatch_event_to_worker(0, event, out);
        if self.workers[0].is_terminal() {
            if let Some(err) = self.workers[0].failed_error().cloned() {
                let cp = self.build_checkpoint(file_size, matches!(err, PureError::Io(_)));
                self.enter_failing(err, cp, out);
            } else {
                self.enter_finalizing(file_size, ConnectionMode::SingleConnect, false, out);
            }
        }
        did
    }

    // ───────────────────────── 阶段 4C：两阶段并发嗅探 ─────────────────────────

    fn handle_sniffing(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        let file_size = match self.phase {
            TaskPhase::Sniffing { file_size, .. } => file_size,
            _ => return false,
        };

        // 1. 检查是否命中嗅探请求或嗅探超时
        match event {
            Event::Net(NetEvent::HopResponse { req_id, result }) => {
                let TaskPhase::Sniffing { sniffer, .. } = &mut self.phase else {
                    return false;
                };
                if sniffer.active_req() != req_id {
                    return false;
                }
                let step = sniffer.on_hop_response(req_id, result, || self.ids.next_req(), out);
                match step {
                    None | Some(RedirectStep::Continue) => {}
                    Some(RedirectStep::Failed(err)) => {
                        out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                        self.phase = TaskPhase::RunningSingle { file_size };
                    }
                    Some(RedirectStep::Completed(done)) => {
                        self.finish_sniffing(file_size, done, out);
                    }
                }
                return true;
            }
            Event::Timer(TimerEvent::Fired { timer_id }) => {
                if let TaskPhase::Sniffing { sniffer, .. } = &mut self.phase
                    && sniffer.timeout_timer() == Some(timer_id)
                {
                    if let Some(RedirectStep::Failed(err)) = sniffer.on_timer_fired(timer_id, out) {
                        out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                        self.phase = TaskPhase::RunningSingle { file_size };
                    }
                    return true;
                }
            }
            _ => {}
        }

        // 2. 否则路由给 workers[0]
        let did = self.dispatch_event_to_worker(0, event, out);
        if self.workers[0].is_terminal() {
            if let TaskPhase::Sniffing { sniffer, .. } = &mut self.phase {
                out.extend(sniffer.cancel_effects());
            }
            if let Some(err) = self.workers[0].failed_error().cloned() {
                let cp = self.build_checkpoint(file_size, matches!(err, PureError::Io(_)));
                self.enter_failing(err, cp, out);
            } else {
                self.enter_finalizing(file_size, ConnectionMode::SingleConnect, false, out);
            }
        }
        did
    }

    fn finish_sniffing(
        &mut self,
        file_size: u64,
        done: crate::pure::redirect::RedirectCompleted,
        out: &mut Vec<Effect>,
    ) {
        let (range_key_0, planned) = match &mut self.phase {
            TaskPhase::Sniffing {
                range_key_0,
                planned,
                ..
            } => (*range_key_0, std::mem::take(planned)),
            _ => return,
        };
        let (probe_start, probe_end) = planned[1];
        let strategy = self.strategy.as_ref().expect("strategy alive");
        let check = done.response.with_httparse_headers(|raw_hdrs| {
            strategy.check_part_header(probe_start, probe_end, done.response.status, raw_hdrs)
        });
        if let Err(header_err) = check {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: done.response.stream_id,
            }));
            out.push(Effect::Hook(HookEffect::RecordNonFatalError(
                PureError::from(header_err),
            )));
            self.phase = TaskPhase::RunningSingle { file_size };
            return;
        }

        let file_id = self.opened.as_ref().expect("opened").file_id;
        let store = self.store.as_mut().expect("store alive");
        let Some(p1) = store.ranges.current_pos(range_key_0) else {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: done.response.stream_id,
            }));
            self.phase = TaskPhase::RunningSingle { file_size };
            return;
        };

        if p1 <= probe_start {
            store.ranges.shrink_end(range_key_0, probe_start);
            let idx1 = store
                .ranges
                .insert_range(probe_start, probe_end)
                .expect("probe_start < probe_end");
            let mut extra_keys = Vec::new();
            for &(s, e) in &planned[2..] {
                if let Some(k) = store.ranges.insert_range(s, e) {
                    extra_keys.push(k);
                }
            }
            let used = 2 + extra_keys.len();
            store.multi_enabled = true;
            store.mode = ConnectionMode::MutiConnect(used);

            let mut env = WorkerEnv {
                config: &self.config,
                strategy,
                file_id,
                store,
                ids: &mut self.ids,
            };
            let wid1 = env.ids.next_worker();
            self.workers.push(Worker::start(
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
                self.workers
                    .push(Worker::start(wid, WorkerInit::DialRange { range_key: k }, &mut env, out));
            }
            self.phase = TaskPhase::RunningMulti {
                file_size,
                first_err: None,
            };
        } else {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: done.response.stream_id,
            }));
            let Some((cutoff, rem_segs)) = plan_post_sniff_cutoff(
                p1,
                file_size,
                self.config.max_connections,
                self.config.min_segment_size,
            ) else {
                self.phase = TaskPhase::RunningSingle { file_size };
                return;
            };
            store.ranges.shrink_end(range_key_0, cutoff);
            let mut job_keys = Vec::with_capacity(rem_segs.len());
            for (s, e) in rem_segs {
                if let Some(k) = store.ranges.insert_range(s, e) {
                    job_keys.push(k);
                }
            }
            store.multi_enabled = true;
            store.mode = ConnectionMode::MutiConnect(1 + job_keys.len());

            let mut env = WorkerEnv {
                config: &self.config,
                strategy,
                file_id,
                store,
                ids: &mut self.ids,
            };
            for k in job_keys {
                let wid = env.ids.next_worker();
                self.workers
                    .push(Worker::start(wid, WorkerInit::DialRange { range_key: k }, &mut env, out));
            }
            self.phase = TaskPhase::RunningMulti {
                file_size,
                first_err: None,
            };
        }
    }

    // ───────────────────────── 阶段 4D：多流并发分段 ─────────────────────────

    fn start_holes_resume(
        &mut self,
        file_id: FileId,
        http_version: HttpVersion,
        file_size: u64,
        body0_stream: StreamId,
        body0_conn_close: bool,
        out: &mut Vec<Effect>,
    ) {
        let strategy = self.strategy.as_ref().expect("strategy alive");
        let holes = strategy.packed.unfinished_ranges.as_slice();
        let holes_bytes: u64 = holes.iter().map(|&(s, e)| e.saturating_sub(s)).sum();
        let initial_downloaded = file_size.saturating_sub(holes_bytes);

        let mut store = TaskRangeStore::new(initial_downloaded, Some(file_size));
        let (s0, e0) = holes[0];
        let range_idx_0 = store
            .ranges
            .insert_range(s0, e0)
            .expect("空洞首区间必然非空");

        let max_extra = self.config.max_connections.saturating_sub(1);
        let mut direct_jobs = Vec::with_capacity(max_extra);
        let other_holes = &holes[1..];
        if !other_holes.is_empty() {
            let per_hole_max = if max_extra == 0 {
                1
            } else {
                (max_extra / other_holes.len()).max(1)
            };
            for &(hs, he) in other_holes {
                let sub_segs =
                    plan_aligned_segments(hs, he, per_hole_max, self.config.min_segment_size);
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

        let total_workers = 1 + direct_jobs.len();
        if total_workers > 1 || self.config.max_connections > 1 || !store.pending_ranges.is_empty()
        {
            store.multi_enabled = true;
            store.mode = if total_workers > 1 {
                ConnectionMode::MutiConnect(total_workers)
            } else {
                ConnectionMode::SingleConnect
            };
        }

        self.workers.clear();
        self.workers.reserve(self.config.max_connections);
        {
            let mut env = WorkerEnv {
                config: &self.config,
                strategy,
                file_id,
                store: &mut store,
                ids: &mut self.ids,
            };
            let wid0 = env.ids.next_worker();
            self.workers.push(Worker::start(
                wid0,
                WorkerInit::ExistingWithRetry {
                    range_key: range_idx_0,
                    initial_start: s0,
                    requested_len: e0 - s0,
                    stream_id: body0_stream,
                    version: http_version,
                    connection_close: body0_conn_close,
                },
                &mut env,
                out,
            ));

            for k in direct_jobs {
                let wid = env.ids.next_worker();
                self.workers
                    .push(Worker::start(wid, WorkerInit::DialRange { range_key: k }, &mut env, out));
            }

            let extra_stealers = self.config.max_connections.saturating_sub(self.workers.len());
            if extra_stealers > 0 && !strategy.explicitly_rejects_range() {
                for _ in 0..extra_stealers {
                    let wid = env.ids.next_worker();
                    self.workers
                        .push(Worker::start(wid, WorkerInit::StealOnly, &mut env, out));
                }
            }
        }

        self.store = Some(store);
        self.phase = TaskPhase::RunningMulti {
            file_size,
            first_err: None,
        };
    }

    fn handle_running_multi(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        let file_size = match self.phase {
            TaskPhase::RunningMulti { file_size, .. } => file_size,
            _ => return false,
        };

        // 稠密小数组直接按槽位扫描匹配（零 HashMap、零 usize::MAX 哨兵、零事件丢失）
        let Some(idx) = self.workers.iter().position(|w| w.matches_event(&event)) else {
            return false;
        };
        let did = self.dispatch_event_to_worker(idx, event, out);
        if !did {
            return false;
        }

        // 任一工作者遇致命/不可恢复错误时，立即取消全部兄弟工作者并切入 Failing！
        if let Some(err) = self.workers[idx].failed_error().cloned() {
            if let TaskPhase::RunningMulti { first_err, .. } = &mut self.phase
                && first_err.is_none()
            {
                *first_err = Some(err);
            }
            self.cancel_all_workers(out);
            let final_err = match &mut self.phase {
                TaskPhase::RunningMulti { first_err, .. } => first_err.take(),
                _ => None,
            }
            .unwrap_or(PureError::TaskCancelled);
            let cp = self.build_checkpoint(file_size, matches!(final_err, PureError::Io(_)));
            self.enter_failing(final_err, cp, out);
            return true;
        }

        if self.workers.iter().all(Worker::is_terminal) {
            let mode = self.store.as_ref().expect("store alive").mode;
            self.enter_finalizing(file_size, mode, false, out);
        }
        true
    }

    fn dispatch_event_to_worker(&mut self, idx: usize, event: Event, out: &mut Vec<Effect>) -> bool {
        let strategy = self.strategy.as_ref().expect("strategy alive");
        let file_id = self.opened.as_ref().expect("opened").file_id;
        let store = self.store.as_mut().expect("store alive");
        let mut env = WorkerEnv {
            config: &self.config,
            strategy,
            file_id,
            store,
            ids: &mut self.ids,
        };
        let worker = &mut self.workers[idx];
        match event {
            Event::Net(NetEvent::HopResponse { req_id, result }) => {
                worker.on_hop_response(req_id, result, &mut env, out)
            }
            Event::Net(NetEvent::StreamChunk { stream_id, chunk }) => {
                worker.on_stream_chunk(stream_id, chunk, &mut env, out)
            }
            Event::Net(NetEvent::StreamEof {
                stream_id,
                has_trailing_bytes,
            }) => worker.on_stream_eof(stream_id, has_trailing_bytes, &mut env, out),
            Event::Net(NetEvent::StreamError { stream_id, error }) => {
                worker.on_stream_error(stream_id, error, &mut env, out)
            }
            Event::Write(WriteEvent::ChunkAccepted {
                handle_id,
                chunk_id,
                result,
            }) => worker.on_chunk_accepted(handle_id, chunk_id, result, &mut env, out),
            Event::Write(WriteEvent::HandleClosed { handle_id, result }) => {
                worker.on_handle_closed(handle_id, result, &mut env, out)
            }
            Event::Timer(TimerEvent::Fired { timer_id }) => {
                worker.on_timer_fired(timer_id, &mut env, out)
            }
            Event::Fs(_) | Event::Cancel => false,
        }
    }

    // ───────────────────────── 阶段 5/6：收尾 ─────────────────────────

    fn build_checkpoint(&self, file_size: u64, is_io_error: bool) -> PackedTaskMeta {
        let strategy = self.strategy.as_ref().expect("strategy alive");
        let opened = self.opened.as_ref().expect("opened");
        let store = self.store.as_ref().expect("store alive");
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

    fn enter_finalizing(
        &mut self,
        total_bytes: u64,
        mode: ConnectionMode,
        set_checkpoint_file_size: bool,
        out: &mut Vec<Effect>,
    ) {
        let file_id = self.opened.as_ref().expect("opened").file_id;
        let op_id = self.ids.next_op();
        out.push(Effect::Fs(FsEffect::SyncFile { op_id, file_id }));
        self.phase = TaskPhase::Finalizing {
            total_bytes,
            mode,
            set_checkpoint_file_size,
            step: FinalizeStep::Syncing { op_id },
        };
    }

    fn enter_failing(
        &mut self,
        error: PureError,
        checkpoint: PackedTaskMeta,
        out: &mut Vec<Effect>,
    ) {
        let file_id = self.opened.as_ref().expect("opened").file_id;
        let op_id = self.ids.next_op();
        out.push(Effect::Fs(FsEffect::SyncFile { op_id, file_id }));
        self.phase = TaskPhase::Failing {
            error: Some(error),
            checkpoint: Some(checkpoint),
            step: FailingStep::Syncing { op_id },
        };
    }

    fn handle_finalizing(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        let Event::Fs(ev) = event else {
            return false;
        };
        let file_id = self.opened.as_ref().expect("opened").file_id;
        let need_rename = self.opened.as_ref().expect("opened").need_rename_part;

        enum FinAction {
            Continue,
            Complete(u64, ConnectionMode, bool),
            FailSync(PureIoError, u64, bool),
            FailRename(PureIoError, u64),
        }

        let action = {
            let TaskPhase::Finalizing {
                total_bytes,
                mode,
                set_checkpoint_file_size,
                step,
            } = &mut self.phase
            else {
                return false;
            };
            match (&*step, ev) {
                (FinalizeStep::Syncing { op_id }, FsEvent::FileSynced { op_id: got, result })
                    if *op_id == got =>
                {
                    let close_op = self.ids.next_op();
                    out.push(Effect::Fs(FsEffect::CloseFile {
                        op_id: close_op,
                        file_id,
                    }));
                    *step = match result {
                        Ok(()) => FinalizeStep::Closing { op_id: close_op },
                        Err(io_err) => FinalizeStep::ClosingAfterSyncError {
                            op_id: close_op,
                            io_err,
                        },
                    };
                    FinAction::Continue
                }
                (FinalizeStep::Closing { op_id }, FsEvent::FileClosed { op_id: got })
                    if *op_id == got =>
                {
                    if need_rename {
                        let opened = self.opened.as_ref().expect("opened");
                        let rename_op = self.ids.next_op();
                        out.push(Effect::Fs(FsEffect::RenameFile {
                            op_id: rename_op,
                            from: opened.working_path.clone(),
                            to: opened.output_path.clone(),
                        }));
                        *step = FinalizeStep::Renaming { op_id: rename_op };
                        FinAction::Continue
                    } else {
                        FinAction::Complete(*total_bytes, *mode, *set_checkpoint_file_size)
                    }
                }
                (
                    FinalizeStep::ClosingAfterSyncError { op_id, io_err },
                    FsEvent::FileClosed { op_id: got },
                ) if *op_id == got => {
                    FinAction::FailSync(io_err.clone(), *total_bytes, *set_checkpoint_file_size)
                }
                (FinalizeStep::Renaming { op_id }, FsEvent::FileRenamed { op_id: got, result })
                    if *op_id == got =>
                {
                    match result {
                        Ok(()) => FinAction::Complete(*total_bytes, *mode, *set_checkpoint_file_size),
                        Err(io_err) => FinAction::FailRename(io_err, *total_bytes),
                    }
                }
                _ => return false,
            }
        };

        match action {
            FinAction::Continue => {}
            FinAction::Complete(total_bytes, mode, set_cp_size) => {
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                let opened = self.opened.take().expect("opened");
                let strategy = self.strategy.take().expect("strategy");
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
                self.phase = TaskPhase::Completed(DownloadReport {
                    output_path: opened.output_path,
                    final_url,
                    persistent_url,
                    http_version: opened.http_version,
                    total_bytes,
                    mode,
                    suggested_filename,
                    checkpoint,
                    restarted_from_zero,
                });
            }
            FinAction::FailSync(io_err, total_bytes, set_cp_size) => {
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                let opened = self.opened.take().expect("opened");
                let mut cp = self.strategy.take().expect("strategy").into_data();
                cp.downloaded_offset = if set_cp_size {
                    total_bytes
                } else {
                    opened.start_offset
                };
                self.phase = TaskPhase::Failed(PureTaskFailure::Inited(Box::new(
                    PureTaskInitedError {
                        source: PureError::Io(io_err),
                        checkpoint: cp,
                        output_path: Some(opened.output_path),
                    },
                )));
            }
            FinAction::FailRename(io_err, total_bytes) => {
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                let opened = self.opened.take().expect("opened");
                let mut cp = self.strategy.take().expect("strategy").into_data();
                cp.downloaded_offset = total_bytes;
                cp.unfinished_ranges.clear();
                self.phase = TaskPhase::Failed(PureTaskFailure::Inited(Box::new(
                    PureTaskInitedError {
                        source: PureError::Io(io_err),
                        checkpoint: cp,
                        output_path: Some(opened.output_path),
                    },
                )));
            }
        }
        true
    }

    fn handle_failing(&mut self, event: Event, out: &mut Vec<Effect>) -> bool {
        let Event::Fs(ev) = event else {
            return false;
        };
        let file_id = self.opened.as_ref().expect("opened").file_id;
        let done = {
            let TaskPhase::Failing { step, .. } = &mut self.phase else {
                return false;
            };
            match (&*step, ev) {
                (FailingStep::Syncing { op_id }, FsEvent::FileSynced { op_id: got, .. })
                    if *op_id == got =>
                {
                    let close_op = self.ids.next_op();
                    out.push(Effect::Fs(FsEffect::CloseFile {
                        op_id: close_op,
                        file_id,
                    }));
                    *step = FailingStep::Closing { op_id: close_op };
                    false
                }
                (FailingStep::Closing { op_id }, FsEvent::FileClosed { op_id: got })
                    if *op_id == got =>
                {
                    true
                }
                _ => return false,
            }
        };

        if done {
            out.push(Effect::Net(NetEffect::ShutdownSessions));
            let output_path = self.opened.take().expect("opened").output_path;
            let (error, checkpoint) = match &mut self.phase {
                TaskPhase::Failing {
                    error, checkpoint, ..
                } => (
                    error.take().unwrap_or(PureError::TaskCancelled),
                    checkpoint.take().expect("checkpoint alive"),
                ),
                _ => return true,
            };
            self.strategy = None;
            self.phase = TaskPhase::Failed(PureTaskFailure::Inited(Box::new(
                PureTaskInitedError {
                    source: error,
                    checkpoint,
                    output_path: Some(output_path),
                },
            )));
        }
        true
    }
}
