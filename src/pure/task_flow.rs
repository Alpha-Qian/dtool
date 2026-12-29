//! 下载任务顶层编译期类型状态机（[`TaskFlow<S>`]）。
//!
//! 通过编译期类型参数 `S` 静态隔离下载任务的全部生命周期阶段，确保：
//! - 初始化前（`Unvalidated` / `LocalFileCheck` / `Handshaking` / `PreparingFile` 打开前）
//!   错误仅产出 [`PureTaskFailure::Uninited`]；
//! - 文件初始化完成后（`Running*` / `Sniffing` / `Finalizing` / `Failing`）
//!   错误必然携带精确安全断点并产出 [`PureTaskFailure::Inited`]；
//! - `.dtool.part` 原子重命名绝不可能在 `SyncFile` 与 `CloseFile` 完成前触发；
//! - 终态 [`Completed`] 与 [`Failed`] 在类型层面不再接受任何事件推进。

use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::PathBuf;

use crate::download::interface::DownloadProgress;
use crate::download::result::{ConnectionMode, DownloadReport};
use crate::pure::config::{OutputTarget, PureDownloadConfig};
use crate::pure::effect::{
    ChunkId, ChunkMeta, Effect, FileId, FsEffect, FsEvent, HookEffect, IdGen, NetEffect, NetEvent,
    OpId, RequestId, ResponseHeadEvent, StreamId, StreamReadMode, TimerEffect, TimerId, TimerKind,
    WorkerId, WriteEffect, WriteHandleId,
};
use crate::pure::error::{
    PureError, PureIoError, PureTaskFailure, PureTaskInitedError, PureTaskUninitedError,
};
use crate::pure::range_table::RangeKey;
use crate::pure::redirect::{RedirectMachine, RedirectStep};
use crate::pure::resume::{
    build_failure_checkpoint, is_local_resume_file_valid, part_file_path, required_resume_file_len,
    resolve_output_path, resolve_working_path,
};
use crate::pure::schedule::{first_align_remain, plan_aligned_segments, plan_post_sniff_cutoff};
use crate::pure::worker::{TaskRangeStore, WorkerEnv, WorkerInit, WorkerMachine, WorkerRouteKeys};
use crate::transport::header_praser::{
    DefaultHeaderStrategy, HeaderError, HeaderStrategy, PackedTaskMeta,
};
use crate::transport::interface::HttpVersion;

// ───────────────────────── 编译期类型状态容器 ─────────────────────────

/// 编译期类型状态下载任务流程器（内联 `Box<S>` 保持跨状态枚举与 `Future` 栈帧极小，避免 Windows Debug 栈压力）。
#[derive(Debug, Clone)]
pub struct TaskFlow<S> {
    pub state: Box<S>,
    _marker: PhantomData<S>,
}

impl<S> TaskFlow<S> {
    #[inline]
    pub fn new(state: S) -> Self {
        Self {
            state: Box::new(state),
            _marker: PhantomData,
        }
    }

    #[inline]
    fn transition<N>(next: N) -> TaskFlow<N> {
        TaskFlow::new(next)
    }
}

/// 所有阶段共享的任务基础参数。
#[derive(Debug, Clone)]
pub struct TaskSpec {
    pub config: PureDownloadConfig,
    pub output: OutputTarget,
}

// ───────────────────────── 阶段 0：未校验 / 已校验 ─────────────────────────

/// 初始未校验状态。
#[derive(Debug, Clone)]
pub struct Unvalidated {
    pub config: PureDownloadConfig,
    pub packed: PackedTaskMeta,
    pub output: OutputTarget,
}

/// 已校验且配置已规范化状态。
#[derive(Debug, Clone)]
pub struct Validated {
    pub spec: TaskSpec,
    pub packed: PackedTaskMeta,
}

/// [`TaskFlow<Validated>::begin`] 的互斥后继分支。
#[derive(Debug, Clone)]
pub enum ValidatedNext {
    LocalCheck(TaskFlow<LocalFileCheck>),
    Handshaking(TaskFlow<Handshaking>),
}

impl TaskFlow<Unvalidated> {
    /// 创建处于未校验态的任务流程器。
    pub fn create(
        config: PureDownloadConfig,
        packed: PackedTaskMeta,
        output: OutputTarget,
    ) -> Self {
        Self::new(Unvalidated {
            config,
            packed,
            output,
        })
    }

    /// 纯函数校验 URL 与规范化配置，合并客户端默认自定义请求头。
    pub fn validate(self) -> Result<TaskFlow<Validated>, PureTaskUninitedError> {
        if self.state.packed.raw_url.host().is_none() {
            return Err(PureTaskUninitedError::from(PureError::InvalidUrl {
                url: self.state.packed.raw_url.to_string(),
                reason: "URL 缺少主机名".to_string(),
            }));
        }
        let config = self.state.config.into_normalized();
        let mut packed = self.state.packed;
        if !config.default_headers.is_empty() {
            packed.custom_headers = packed.custom_headers.merge_defaults(&config.default_headers);
        }
        Ok(Self::transition(Validated {
            spec: TaskSpec {
                config,
                output: self.state.output,
            },
            packed,
        }))
    }
}

impl TaskFlow<Validated> {
    /// 启动任务：若为本地文件路径断点续传，先发射 `StatFile` 校验本地文件长度；否则直接握手。
    pub fn begin(self, ids: &mut IdGen, out: &mut Vec<Effect>) -> ValidatedNext {
        let Validated { spec, packed } = *self.state;
        let has_resume = packed.downloaded_offset > 0 || !packed.unfinished_ranges.is_empty();
        if has_resume && let OutputTarget::File(ref target_path) = spec.output {
            let required_len = required_resume_file_len(
                packed.downloaded_offset,
                &packed.unfinished_ranges,
                packed.file_size,
            );
            let op_id = ids.next_op();
            let step = if spec.config.use_part_file {
                let part = part_file_path(target_path);
                out.push(Effect::Fs(FsEffect::StatFile {
                    op_id,
                    path: part.clone(),
                }));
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
            return ValidatedNext::LocalCheck(Self::transition(LocalFileCheck {
                spec,
                packed,
                required_len,
                step,
            }));
        }

        let handshaking = start_handshake(spec, packed, false, ids, out);
        ValidatedNext::Handshaking(Self::transition(handshaking))
    }
}

// ───────────────────────── 阶段 1：握手前本地续传校验 ─────────────────────────

#[derive(Debug, Clone)]
pub enum LocalCheckStep {
    CheckingPartThenTarget { op_id: OpId, target_path: PathBuf },
    CheckingSingle { op_id: OpId },
}

/// 握手前本地文件长度预检状态。
#[derive(Debug, Clone)]
pub struct LocalFileCheck {
    pub spec: TaskSpec,
    pub packed: PackedTaskMeta,
    pub required_len: u64,
    pub step: LocalCheckStep,
}

/// [`TaskFlow<LocalFileCheck>::on_stat`] 的互斥后继分支。
#[derive(Debug, Clone)]
pub enum LocalCheckNext {
    StillChecking(TaskFlow<LocalFileCheck>),
    Handshaking(TaskFlow<Handshaking>),
}

impl TaskFlow<LocalFileCheck> {
    /// 处理 `FsEvent::StatResult`。
    pub fn on_stat(
        mut self,
        op_id: OpId,
        file_size: Option<u64>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> LocalCheckNext {
        match &self.state.step {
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
                    self.state.step = LocalCheckStep::CheckingSingle { op_id: next_op };
                    return LocalCheckNext::StillChecking(self);
                }
            }
            LocalCheckStep::CheckingSingle { op_id: expected } if *expected == op_id => {}
            _ => return LocalCheckNext::StillChecking(self),
        }

        let mut force_restart_from_zero = false;
        if !is_local_resume_file_valid(file_size, self.state.required_len) {
            self.state.packed.downloaded_offset = 0;
            self.state.packed.unfinished_ranges.clear();
            force_restart_from_zero = true;
        }
        let hs = start_handshake(
            self.state.spec,
            self.state.packed,
            force_restart_from_zero,
            ids,
            out,
        );
        LocalCheckNext::Handshaking(Self::transition(hs))
    }

    /// 外部取消。
    pub fn cancel(self, out: &mut Vec<Effect>) -> TaskFlow<Failed> {
        out.push(Effect::Net(NetEffect::ShutdownSessions));
        Self::transition(Failed {
            failure: PureTaskFailure::Uninited(PureTaskUninitedError::from(
                PureError::TaskCancelled,
            )),
        })
    }
}

// ───────────────────────── 阶段 2：首请求握手（含重定向与校验器重下） ─────────────────────────

/// 首请求握手与响应头校验状态。
#[derive(Debug, Clone)]
pub struct Handshaking {
    pub spec: TaskSpec,
    pub packed: PackedTaskMeta,
    pub force_restart_from_zero: bool,
    pub redirect: RedirectMachine,
}

/// 握手阶段的后继分支。
#[derive(Debug, Clone)]
pub enum HandshakeNext {
    StillHandshaking(TaskFlow<Handshaking>),
    PreparingFile(TaskFlow<PreparingFile>),
    Failed(TaskFlow<Failed>),
}

fn start_handshake(
    spec: TaskSpec,
    packed: PackedTaskMeta,
    force_restart_from_zero: bool,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> Handshaking {
    let (req_url, req_headers) = DefaultHeaderStrategy::resume_download(&packed);
    let req_id = ids.next_req();
    let timeout = spec
        .config
        .connect_timeout
        .map(|d| (ids.next_timer(), d));
    let (redirect, effs) = RedirectMachine::start(
        req_url,
        req_headers,
        false,
        spec.config.max_redirects,
        req_id,
        timeout,
    );
    out.extend(effs);
    Handshaking {
        spec,
        packed,
        force_restart_from_zero,
        redirect,
    }
}

impl TaskFlow<Handshaking> {
    /// 处理单跳响应事件。
    pub fn on_hop_response(
        mut self,
        req_id: RequestId,
        result: Result<ResponseHeadEvent, PureError>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> HandshakeNext {
        let step = self
            .state
            .redirect
            .on_hop_response(req_id, result, || ids.next_req(), out);
        match step {
            None | Some(RedirectStep::Continue) => HandshakeNext::StillHandshaking(self),
            Some(RedirectStep::Failed(err)) => {
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                HandshakeNext::Failed(Self::transition(Failed {
                    failure: PureTaskFailure::Uninited(PureTaskUninitedError::from(err)),
                }))
            }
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
                let res = DefaultHeaderStrategy::from_full_response_header(
                    self.state.packed.clone(),
                    done.final_url,
                    done.persistent_url,
                    done.response.status,
                    &raw_hdrs,
                );
                match res {
                    Ok(mut strategy) => {
                        if self.state.force_restart_from_zero {
                            strategy.restarted_from_zero = true;
                        }
                        let prep = begin_prepare_file(
                            self.state.spec,
                            strategy,
                            done.response.version,
                            done.response.stream_id,
                            done.response.connection_close,
                            ids,
                            out,
                        );
                        HandshakeNext::PreparingFile(Self::transition(prep))
                    }
                    Err(HeaderError::ValidatorMismatch)
                        if self.state.packed.downloaded_offset > 0
                            || !self.state.packed.unfinished_ranges.is_empty() =>
                    {
                        out.push(Effect::Net(NetEffect::DiscardStream {
                            stream_id: done.response.stream_id,
                        }));
                        out.push(Effect::Hook(HookEffect::RecordNonFatalError(
                            PureError::ValidatorMismatch,
                        )));
                        let mut packed = self.state.packed;
                        packed.downloaded_offset = 0;
                        packed.unfinished_ranges.clear();
                        packed.etag = None;
                        packed.last_modified = None;
                        packed.file_size = None;
                        let hs = start_handshake(self.state.spec, packed, true, ids, out);
                        HandshakeNext::StillHandshaking(Self::transition(hs))
                    }
                    Err(header_err) => {
                        out.push(Effect::Net(NetEffect::DiscardStream {
                            stream_id: done.response.stream_id,
                        }));
                        out.push(Effect::Net(NetEffect::ShutdownSessions));
                        HandshakeNext::Failed(Self::transition(Failed {
                            failure: PureTaskFailure::Uninited(PureTaskUninitedError::from(
                                PureError::from(header_err),
                            )),
                        }))
                    }
                }
            }
        }
    }

    /// 处理建连超时事件。
    pub fn on_timer_fired(
        mut self,
        timer_id: TimerId,
        out: &mut Vec<Effect>,
    ) -> HandshakeNext {
        match self.state.redirect.on_timer_fired(timer_id, out) {
            Some(RedirectStep::Failed(err)) => {
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                HandshakeNext::Failed(Self::transition(Failed {
                    failure: PureTaskFailure::Uninited(PureTaskUninitedError::from(err)),
                }))
            }
            _ => HandshakeNext::StillHandshaking(self),
        }
    }

    /// 外部取消。
    pub fn cancel(mut self, out: &mut Vec<Effect>) -> TaskFlow<Failed> {
        out.extend(self.state.redirect.cancel_effects());
        out.push(Effect::Net(NetEffect::ShutdownSessions));
        Self::transition(Failed {
            failure: PureTaskFailure::Uninited(PureTaskUninitedError::from(
                PureError::TaskCancelled,
            )),
        })
    }
}

// ───────────────────────── 阶段 3：文件准备（创建目录 -> 续传二次防线 -> 打开 -> 预置长度） ─────────────────────────

#[derive(Debug, Clone)]
pub enum PrepareStep {
    CreatingParentDir { op_id: OpId },
    StatPartForResume { op_id: OpId, part_path: PathBuf },
    StatTargetForResume { op_id: OpId, part_exists: bool },
    OpeningFile { op_id: OpId },
    SettingFileLen { op_id: OpId, file_id: FileId },
}

/// 握手完成后的文件准备状态。
#[derive(Debug, Clone)]
pub struct PreparingFile {
    pub spec: TaskSpec,
    pub strategy: DefaultHeaderStrategy,
    pub http_version: HttpVersion,
    pub body0_stream: StreamId,
    pub body0_conn_close: bool,
    pub output_path: PathBuf,
    pub working_path: PathBuf,
    pub need_rename_part: bool,
    pub is_resuming: bool,
    pub step: PrepareStep,
}

/// 文件准备完成后的互斥运行模式后继分支。
#[derive(Debug, Clone)]
pub enum PrepareNext {
    StillPreparing(TaskFlow<PreparingFile>),
    FastFinalizing(TaskFlow<Finalizing>),
    UnknownLength(TaskFlow<RunningUnknownLength>),
    SingleFixed(TaskFlow<RunningSingle>),
    Sniffing(TaskFlow<Sniffing>),
    MultiSegment(TaskFlow<RunningMulti>),
    Failed(TaskFlow<Failed>),
}

fn begin_prepare_file(
    spec: TaskSpec,
    strategy: DefaultHeaderStrategy,
    http_version: HttpVersion,
    body0_stream: StreamId,
    body0_conn_close: bool,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> PreparingFile {
    let output_path = resolve_output_path(
        &spec.output,
        strategy.suggested_filename(),
        strategy.final_url(),
        strategy.persistent_url(),
    );
    let has_holes = !strategy.packed.unfinished_ranges.is_empty();
    let is_resuming =
        (strategy.effective_start_offset() > 0 || has_holes) && !strategy.restarted_from_zero();

    let (working_path, need_rename_part) = resolve_working_path(
        &output_path,
        spec.config.use_part_file,
        is_resuming,
        true,
        false,
    );

    let mut prep = PreparingFile {
        spec,
        strategy,
        http_version,
        body0_stream,
        body0_conn_close,
        output_path: output_path.clone(),
        working_path,
        need_rename_part,
        is_resuming,
        step: PrepareStep::OpeningFile { op_id: OpId(0) },
    };

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let op_id = ids.next_op();
        out.push(Effect::Fs(FsEffect::CreateDirAll {
            op_id,
            path: parent.to_path_buf(),
        }));
        prep.step = PrepareStep::CreatingParentDir { op_id };
    } else {
        advance_after_dir_created(&mut prep, ids, out);
    }

    prep
}

fn advance_after_dir_created(prep: &mut PreparingFile, ids: &mut IdGen, out: &mut Vec<Effect>) {
    if prep.is_resuming {
        if prep.spec.config.use_part_file {
            let part = part_file_path(&prep.output_path);
            let op_id = ids.next_op();
            out.push(Effect::Fs(FsEffect::StatFile {
                op_id,
                path: part.clone(),
            }));
            prep.step = PrepareStep::StatPartForResume {
                op_id,
                part_path: part,
            };
        } else {
            let op_id = ids.next_op();
            out.push(Effect::Fs(FsEffect::StatFile {
                op_id,
                path: prep.output_path.clone(),
            }));
            prep.step = PrepareStep::StatTargetForResume {
                op_id,
                part_exists: false,
            };
        }
    } else {
        emit_open_file(prep, ids, out);
    }
}

fn emit_open_file(prep: &mut PreparingFile, ids: &mut IdGen, out: &mut Vec<Effect>) {
    let op_id = ids.next_op();
    out.push(Effect::Fs(FsEffect::OpenFile {
        op_id,
        path: prep.working_path.clone(),
        truncate: !prep.is_resuming,
        try_direct_io: true,
    }));
    prep.step = PrepareStep::OpeningFile { op_id };
}

impl TaskFlow<PreparingFile> {
    /// 处理文件系统事件推进文件准备流程。
    pub fn on_fs_event(
        mut self,
        ev: FsEvent,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> PrepareNext {
        match (self.state.step.clone(), ev) {
            (PrepareStep::CreatingParentDir { op_id }, FsEvent::DirCreated { op_id: got, result })
                if op_id == got =>
            {
                match result {
                    Ok(()) => {
                        advance_after_dir_created(&mut self.state, ids, out);
                        PrepareNext::StillPreparing(self)
                    }
                    Err(io_err) => {
                        out.push(Effect::Net(NetEffect::DiscardStream {
                            stream_id: self.state.body0_stream,
                        }));
                        out.push(Effect::Net(NetEffect::ShutdownSessions));
                        PrepareNext::Failed(Self::transition(Failed {
                            failure: PureTaskFailure::Uninited(PureTaskUninitedError::from(
                                PureError::Io(io_err),
                            )),
                        }))
                    }
                }
            }
            (
                PrepareStep::StatPartForResume { op_id, part_path },
                FsEvent::StatResult {
                    op_id: got,
                    file_size,
                },
            ) if op_id == got => {
                if let Some(len) = file_size {
                    self.state.working_path = part_path;
                    self.state.need_rename_part = true;
                    return self.validate_resume_guard_and_open(Some(len), ids, out);
                }
                let next_op = ids.next_op();
                out.push(Effect::Fs(FsEffect::StatFile {
                    op_id: next_op,
                    path: self.state.output_path.clone(),
                }));
                self.state.step = PrepareStep::StatTargetForResume {
                    op_id: next_op,
                    part_exists: false,
                };
                PrepareNext::StillPreparing(self)
            }
            (
                PrepareStep::StatTargetForResume { op_id, part_exists },
                FsEvent::StatResult {
                    op_id: got,
                    file_size,
                },
            ) if op_id == got => {
                let target_exists = file_size.is_some();
                let (wp, rename) = resolve_working_path(
                    &self.state.output_path,
                    self.state.spec.config.use_part_file,
                    self.state.is_resuming,
                    part_exists,
                    target_exists,
                );
                self.state.working_path = wp;
                self.state.need_rename_part = rename;
                self.validate_resume_guard_and_open(file_size, ids, out)
            }
            (PrepareStep::OpeningFile { op_id }, FsEvent::FileOpened { op_id: got, result })
                if op_id == got =>
            {
                match result {
                    Ok(opened) => {
                        if let Some(total_size) = self.state.strategy.file_size() {
                            let set_op = ids.next_op();
                            out.push(Effect::Fs(FsEffect::SetFileLen {
                                op_id: set_op,
                                file_id: opened.file_id,
                                len: total_size,
                            }));
                            self.state.step = PrepareStep::SettingFileLen {
                                op_id: set_op,
                                file_id: opened.file_id,
                            };
                            PrepareNext::StillPreparing(self)
                        } else {
                            self.dispatch_running(opened.file_id, ids, out)
                        }
                    }
                    Err(io_err) => {
                        out.push(Effect::Net(NetEffect::DiscardStream {
                            stream_id: self.state.body0_stream,
                        }));
                        out.push(Effect::Net(NetEffect::ShutdownSessions));
                        PrepareNext::Failed(Self::transition(Failed {
                            failure: PureTaskFailure::Uninited(PureTaskUninitedError::from(
                                PureError::Io(io_err),
                            )),
                        }))
                    }
                }
            }
            (
                PrepareStep::SettingFileLen { op_id, file_id },
                FsEvent::FileLenSet { op_id: got, result },
            ) if op_id == got => match result {
                Ok(()) => self.dispatch_running(file_id, ids, out),
                Err(io_err) => {
                    out.push(Effect::Net(NetEffect::DiscardStream {
                        stream_id: self.state.body0_stream,
                    }));
                    let close_op = ids.next_op();
                    out.push(Effect::Fs(FsEffect::CloseFile {
                        op_id: close_op,
                        file_id,
                    }));
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                    let output_path = self.state.output_path;
                    let checkpoint = self.state.strategy.into_data();
                    PrepareNext::Failed(Self::transition(Failed {
                        failure: PureTaskFailure::Inited(Box::new(PureTaskInitedError {
                            source: PureError::Io(io_err),
                            checkpoint,
                            output_path: Some(output_path),
                        })),
                    }))
                }
            },
            _ => PrepareNext::StillPreparing(self),
        }
    }

    fn validate_resume_guard_and_open(
        mut self,
        actual_len: Option<u64>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> PrepareNext {
        let start_offset = self.state.strategy.effective_start_offset();
        let min_existing = required_resume_file_len(
            start_offset,
            &self.state.strategy.packed.unfinished_ranges,
            self.state.strategy.file_size(),
        );
        if !is_local_resume_file_valid(actual_len, min_existing) {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: self.state.body0_stream,
            }));
            out.push(Effect::Net(NetEffect::ShutdownSessions));
            let output_path = self.state.output_path;
            let working_display = self.state.working_path.display().to_string();
            let mut reset_cp = self.state.strategy.into_data();
            reset_cp.downloaded_offset = 0;
            reset_cp.unfinished_ranges.clear();
            return PrepareNext::Failed(Self::transition(Failed {
                failure: PureTaskFailure::Inited(Box::new(PureTaskInitedError {
                    source: PureError::Io(PureIoError::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "本地续传文件 {working_display} 缺失或长度不足（期望至少 {min_existing} 字节，实际 {actual_len:?} 字节）"
                        ),
                    )),
                    checkpoint: reset_cp,
                    output_path: Some(output_path),
                })),
            }));
        }
        emit_open_file(&mut self.state, ids, out);
        PrepareNext::StillPreparing(self)
    }

    /// 文件已打开并完成预置长度后，纯函数分流至对应下载运行态。
    fn dispatch_running(
        self,
        file_id: FileId,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> PrepareNext {
        let s = *self.state;
        let has_holes = !s.strategy.packed.unfinished_ranges.is_empty();
        let start_offset = s.strategy.effective_start_offset();

        let meta = OpenedTaskMeta {
            spec: s.spec,
            strategy: s.strategy,
            http_version: s.http_version,
            file_id,
            output_path: s.output_path,
            working_path: s.working_path,
            need_rename_part: s.need_rename_part,
            start_offset,
        };

        // 1. 0 字节文件或 416 已完成快速路径
        if !meta.strategy.is_chunked() && !has_holes && meta.strategy.file_size() == Some(start_offset)
        {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: s.body0_stream,
            }));
            out.push(Effect::Hook(HookEffect::ReportProgress(DownloadProgress {
                downloaded_bytes: start_offset,
                total_bytes: Some(start_offset),
                active_connections: 0,
            })));
            let fin = start_finalizing(
                meta,
                start_offset,
                ConnectionMode::SingleConnect,
                false,
                ids,
                out,
            );
            return PrepareNext::FastFinalizing(Self::transition(fin));
        }

        // 2. 分支 A：HTTP/1.1 Transfer-Encoding: chunked
        if !has_holes
            && meta.strategy.is_chunked()
            && matches!(meta.http_version, HttpVersion::Http11)
        {
            let running =
                start_unknown_length(meta, s.body0_stream, StreamReadMode::Chunked, ids, out);
            return PrepareNext::UnknownLength(Self::transition(running));
        }

        // 3. 分支 B：未知总长度（H1 EOF / H2 END_STREAM / H3 FIN）
        let Some(file_size) = meta.strategy.file_size() else {
            let running =
                start_unknown_length(meta, s.body0_stream, StreamReadMode::Eof, ids, out);
            return PrepareNext::UnknownLength(Self::transition(running));
        };

        // 4. 分支 C1：多段离散空洞恢复
        let use_holes = has_holes && !meta.strategy.restarted_from_zero();
        if use_holes {
            let multi = start_holes_resume(
                meta,
                file_size,
                s.body0_stream,
                s.body0_conn_close,
                ids,
                out,
            );
            return PrepareNext::MultiSegment(Self::transition(multi));
        }

        // 5. 分支 C2/C3：已知总长度（单流直下 或 两阶段并发嗅探）
        let planned = plan_aligned_segments(
            start_offset,
            file_size,
            meta.spec.config.max_connections,
            meta.spec.config.min_segment_size,
        );
        let can_sniff = meta.spec.config.max_connections > 1
            && !meta.strategy.explicitly_rejects_range()
            && planned.len() >= 2;

        let mut store = TaskRangeStore::new(start_offset, Some(file_size));
        let range_key_0 = store
            .ranges
            .insert_range(start_offset, file_size)
            .expect("start_offset < file_size");
        let wid0 = ids.next_worker();
        let mut env = WorkerEnv {
            config: &meta.spec.config,
            strategy: &meta.strategy,
            file_id: meta.file_id,
            store: &mut store,
            ids,
        };
        let worker0 = WorkerMachine::start(
            wid0,
            WorkerInit::ExistingDirect {
                range_key: range_key_0,
                start_pos: start_offset,
                requested_len: file_size - start_offset,
                stream_id: s.body0_stream,
                version: meta.http_version,
                connection_close: s.body0_conn_close,
            },
            &mut env,
            out,
        );

        if !can_sniff {
            return PrepareNext::SingleFixed(Self::transition(RunningSingle {
                meta,
                file_size,
                store,
                worker: worker0,
            }));
        }

        // 两阶段并发嗅探：流 1 已启动，同时流 2 发起 planned[1] Range 探测
        let (probe_start, probe_end) = planned[1];
        let (probe_url, probe_headers) = meta.strategy.build_part_header(probe_start, probe_end);
        let req_id = ids.next_req();
        let timeout = meta
            .spec
            .config
            .connect_timeout
            .map(|d| (ids.next_timer(), d));
        let (sniffer, effs) = RedirectMachine::start(
            probe_url,
            probe_headers,
            true,
            meta.spec.config.max_redirects,
            req_id,
            timeout,
        );
        out.extend(effs);

        PrepareNext::Sniffing(Self::transition(Sniffing {
            meta,
            file_size,
            store,
            worker0,
            range_key_0,
            planned,
            sniffer,
        }))
    }

    /// 外部取消。
    pub fn cancel(self, ids: &mut IdGen, out: &mut Vec<Effect>) -> TaskFlow<Failed> {
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: self.state.body0_stream,
        }));
        if let PrepareStep::SettingFileLen { file_id, .. } = self.state.step {
            let close_op = ids.next_op();
            out.push(Effect::Fs(FsEffect::CloseFile {
                op_id: close_op,
                file_id,
            }));
            out.push(Effect::Net(NetEffect::ShutdownSessions));
            return Self::transition(Failed {
                failure: PureTaskFailure::Inited(Box::new(PureTaskInitedError {
                    source: PureError::TaskCancelled,
                    checkpoint: self.state.strategy.into_data(),
                    output_path: Some(self.state.output_path),
                })),
            });
        }
        out.push(Effect::Net(NetEffect::ShutdownSessions));
        Self::transition(Failed {
            failure: PureTaskFailure::Uninited(PureTaskUninitedError::from(
                PureError::TaskCancelled,
            )),
        })
    }
}

/// 文件已成功打开后的公共任务元数据。
#[derive(Debug, Clone)]
pub struct OpenedTaskMeta {
    pub spec: TaskSpec,
    pub strategy: DefaultHeaderStrategy,
    pub http_version: HttpVersion,
    pub file_id: FileId,
    pub output_path: PathBuf,
    pub working_path: PathBuf,
    pub need_rename_part: bool,
    pub start_offset: u64,
}

// ───────────────────────── 阶段 4A：未知长度单流（Chunked / EOF / END_STREAM / FIN） ─────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownStreamSubState {
    Reading,
    PushingWrite {
        chunk_id: ChunkId,
        len: usize,
    },
    ClosingWriter {
        pending_err: Option<PureError>,
    },
}

/// 未知长度单流运行态。
#[derive(Debug, Clone)]
pub struct RunningUnknownLength {
    pub meta: OpenedTaskMeta,
    pub stream_id: StreamId,
    pub mode: StreamReadMode,
    pub handle_id: WriteHandleId,
    pub first_align_remain: usize,
    pub total_written: u64,
    /// 看门狗读超时定时器（流期间单次启动、到期按需续期，避免每块 Cancel+Start）
    pub read_timer: Option<TimerId>,
    /// 当前读超时窗口内是否收到过有效数据块
    pub read_activity: bool,
    pub sub: UnknownStreamSubState,
}

impl RunningUnknownLength {
    /// 零副作用查询未知长度流当前下载进度快照。
    #[inline]
    pub fn progress(&self) -> DownloadProgress {
        DownloadProgress {
            downloaded_bytes: self.meta.start_offset + self.total_written,
            total_bytes: None,
            active_connections: usize::from(!matches!(
                self.sub,
                UnknownStreamSubState::ClosingWriter { .. }
            )),
        }
    }
}

/// 运行态统一后继枚举。
#[derive(Debug, Clone)]
pub enum UnknownLengthNext {
    Running(TaskFlow<RunningUnknownLength>),
    Finalizing(TaskFlow<Finalizing>),
    Failing(TaskFlow<Failing>),
}

fn start_unknown_length(
    meta: OpenedTaskMeta,
    stream_id: StreamId,
    mode: StreamReadMode,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> RunningUnknownLength {
    let handle_id = ids.next_write_handle();
    out.push(Effect::Write(WriteEffect::OpenHandle {
        handle_id,
        file_id: meta.file_id,
        start_offset: meta.start_offset,
    }));
    let first_align = first_align_remain(meta.start_offset, meta.spec.config.buffer_size);
    let mut state = RunningUnknownLength {
        meta,
        stream_id,
        mode,
        handle_id,
        first_align_remain: first_align,
        total_written: 0,
        read_timer: None,
        read_activity: false,
        sub: UnknownStreamSubState::Reading,
    };
    issue_unknown_read(&mut state, ids, out);
    state
}

fn issue_unknown_read(state: &mut RunningUnknownLength, ids: &mut IdGen, out: &mut Vec<Effect>) {
    let max_bytes = if state.first_align_remain > 0 {
        state.first_align_remain
    } else {
        state.meta.spec.config.buffer_size
    };
    out.push(Effect::Net(NetEffect::ReadChunk {
        stream_id: state.stream_id,
        max_bytes,
        is_exact_tail: false,
        mode: state.mode,
    }));
    if state.read_timer.is_none()
        && let Some(dur) = state.meta.spec.config.read_timeout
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

impl TaskFlow<RunningUnknownLength> {
    /// 处理网络响应体块、EOF 或错误事件（纯引用匹配，零 `sub` 克隆）。
    pub fn on_net_event(
        mut self,
        ev: NetEvent,
        out: &mut Vec<Effect>,
    ) -> UnknownLengthNext {
        if !matches!(self.state.sub, UnknownStreamSubState::Reading) {
            return UnknownLengthNext::Running(self);
        }
        match ev {
            NetEvent::StreamChunk { stream_id, chunk } if stream_id == self.state.stream_id => {
                // 标记窗口内收到活跃数据，复用看门狗定时器而不在每块 Cancel+Start
                self.state.read_activity = true;
                if chunk.len == 0 {
                    out.push(Effect::Write(WriteEffect::RecycleChunk {
                        chunk_id: chunk.id,
                    }));
                    self.enter_close_writer(None, out);
                } else {
                    out.push(Effect::Write(WriteEffect::PushChunk {
                        handle_id: self.state.handle_id,
                        chunk_id: chunk.id,
                        accept_len: chunk.len,
                    }));
                    self.state.sub = UnknownStreamSubState::PushingWrite {
                        chunk_id: chunk.id,
                        len: chunk.len,
                    };
                }
                UnknownLengthNext::Running(self)
            }
            NetEvent::StreamEof { stream_id, .. } if stream_id == self.state.stream_id => {
                self.enter_close_writer(None, out);
                UnknownLengthNext::Running(self)
            }
            NetEvent::StreamError { stream_id, error } if stream_id == self.state.stream_id => {
                self.enter_abort_writer(error, out);
                UnknownLengthNext::Running(self)
            }
            _ => UnknownLengthNext::Running(self),
        }
    }

    /// 处理写入事件。
    pub fn on_write_event(
        mut self,
        handle_id: WriteHandleId,
        accepted_chunk: Option<(ChunkId, Result<(), PureIoError>)>,
        closed_result: Option<Result<(), PureIoError>>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> UnknownLengthNext {
        if handle_id != self.state.handle_id {
            return UnknownLengthNext::Running(self);
        }

        if let Some((cid, res)) = accepted_chunk
            && let UnknownStreamSubState::PushingWrite { chunk_id, len } = self.state.sub
            && cid == chunk_id
        {
            match res {
                Ok(()) => {
                    if self.state.first_align_remain > 0 {
                        self.state.first_align_remain =
                            self.state.first_align_remain.saturating_sub(len);
                    }
                    self.state.total_written += len as u64;
                    issue_unknown_read(&mut self.state, ids, out);
                }
                Err(io_err) => {
                    self.enter_abort_writer(PureError::Io(io_err), out);
                }
            }
            return UnknownLengthNext::Running(self);
        }

        if let Some(res) = closed_result
            && let UnknownStreamSubState::ClosingWriter { ref mut pending_err } = self.state.sub
        {
            let outcome = match (pending_err.take(), res) {
                (Some(e), _) => Err(e),
                (None, Err(io_err)) => Err(PureError::Io(io_err)),
                (None, Ok(())) => Ok(()),
            };
            return match outcome {
                Ok(()) => {
                    let total_bytes = self.state.meta.start_offset + self.state.total_written;
                    let fin = start_finalizing(
                        self.state.meta,
                        total_bytes,
                        ConnectionMode::SingleConnect,
                        true,
                        ids,
                        out,
                    );
                    UnknownLengthNext::Finalizing(Self::transition(fin))
                }
                Err(err) => {
                    let checkpoint = self.state.meta.strategy.snapshot();
                    let fail = start_failing(self.state.meta, err, checkpoint, ids, out);
                    UnknownLengthNext::Failing(Self::transition(fail))
                }
            };
        }

        UnknownLengthNext::Running(self)
    }

    /// 处理看门狗读超时事件。
    pub fn on_timer_fired(
        mut self,
        timer_id: TimerId,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> UnknownLengthNext {
        if self.state.read_timer != Some(timer_id) {
            return UnknownLengthNext::Running(self);
        }
        self.state.read_timer = None;

        match self.state.sub {
            UnknownStreamSubState::Reading if !self.state.read_activity => {
                let stage = match self.state.mode {
                    StreamReadMode::Chunked => "分块响应体读取",
                    _ => "EOF 响应体读取",
                };
                self.enter_abort_writer(PureError::Timeout { stage }, out);
            }
            UnknownStreamSubState::Reading | UnknownStreamSubState::PushingWrite { .. } => {
                // 窗口内收到过数据或正处于写入背压等待：按需续期看门狗定时器
                self.state.read_activity = false;
                if let Some(dur) = self.state.meta.spec.config.read_timeout {
                    let next_tid = ids.next_timer();
                    out.push(Effect::Timer(TimerEffect::Start {
                        timer_id: next_tid,
                        duration: dur,
                        kind: TimerKind::ReadTimeout(self.state.stream_id),
                    }));
                    self.state.read_timer = Some(next_tid);
                }
            }
            UnknownStreamSubState::ClosingWriter { .. } => {}
        }
        UnknownLengthNext::Running(self)
    }

    /// 外部取消。
    pub fn cancel(mut self, ids: &mut IdGen, out: &mut Vec<Effect>) -> TaskFlow<Failing> {
        if let Some(tid) = self.state.read_timer.take() {
            out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
        }
        if !matches!(self.state.sub, UnknownStreamSubState::ClosingWriter { .. }) {
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: self.state.stream_id,
            }));
            out.push(Effect::Write(WriteEffect::AbortAndClose {
                handle_id: self.state.handle_id,
            }));
        }
        let checkpoint = self.state.meta.strategy.snapshot();
        Self::transition(start_failing(
            self.state.meta,
            PureError::TaskCancelled,
            checkpoint,
            ids,
            out,
        ))
    }

    fn enter_close_writer(&mut self, pending_err: Option<PureError>, out: &mut Vec<Effect>) {
        if let Some(tid) = self.state.read_timer.take() {
            out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
        }
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: self.state.stream_id,
        }));
        out.push(Effect::Write(WriteEffect::FlushAndClose {
            handle_id: self.state.handle_id,
        }));
        self.state.sub = UnknownStreamSubState::ClosingWriter { pending_err };
    }

    fn enter_abort_writer(&mut self, err: PureError, out: &mut Vec<Effect>) {
        if let Some(tid) = self.state.read_timer.take() {
            out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
        }
        out.push(Effect::Net(NetEffect::DiscardStream {
            stream_id: self.state.stream_id,
        }));
        out.push(Effect::Write(WriteEffect::AbortAndClose {
            handle_id: self.state.handle_id,
        }));
        self.state.sub = UnknownStreamSubState::ClosingWriter {
            pending_err: Some(err),
        };
    }
}

// ───────────────────────── 阶段 4B：定长单流运行态 ─────────────────────────

/// 定长单流运行态（无法嗅探或嗅探回退后进入）。
#[derive(Debug, Clone)]
pub struct RunningSingle {
    pub meta: OpenedTaskMeta,
    pub file_size: u64,
    pub store: TaskRangeStore,
    pub worker: WorkerMachine,
}

#[derive(Debug, Clone)]
pub enum SingleNext {
    Running(TaskFlow<RunningSingle>),
    Finalizing(TaskFlow<Finalizing>),
    Failing(TaskFlow<Failing>),
}

impl TaskFlow<RunningSingle> {
    /// 分发网络/写入/定时器事件到单流工作者。
    pub fn step_worker(
        mut self,
        apply: impl FnOnce(WorkerMachine, &mut WorkerEnv<'_>, &mut Vec<Effect>) -> (WorkerMachine, bool),
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> SingleNext {
        let mut env = WorkerEnv {
            config: &self.state.meta.spec.config,
            strategy: &self.state.meta.strategy,
            file_id: self.state.meta.file_id,
            store: &mut self.state.store,
            ids,
        };
        let (worker, _) = apply(self.state.worker, &mut env, out);
        self.state.worker = worker;

        if self.state.worker.is_terminal() {
            if let Some(err) = self.state.worker.failed_error().cloned() {
                let cp = build_failure_checkpoint(
                    self.state.meta.strategy.snapshot(),
                    &self.state.store.ranges,
                    self.state.store.pending_ranges.iter().copied(),
                    &self.state.store.dirty_ranges,
                    self.state.meta.start_offset,
                    self.state.file_size,
                    matches!(err, PureError::Io(_)),
                );
                let failing = start_failing(self.state.meta, err, cp, ids, out);
                return SingleNext::Failing(Self::transition(failing));
            }
            let fin = start_finalizing(
                self.state.meta,
                self.state.file_size,
                ConnectionMode::SingleConnect,
                false,
                ids,
                out,
            );
            return SingleNext::Finalizing(Self::transition(fin));
        }

        SingleNext::Running(self)
    }

    /// 外部取消。
    pub fn cancel(mut self, ids: &mut IdGen, out: &mut Vec<Effect>) -> TaskFlow<Failing> {
        self.state.store.aborted = true;
        let _ = self.state.worker.cancel(&mut self.state.store, out);
        let cp = build_failure_checkpoint(
            self.state.meta.strategy.snapshot(),
            &self.state.store.ranges,
            self.state.store.pending_ranges.iter().copied(),
            &self.state.store.dirty_ranges,
            self.state.meta.start_offset,
            self.state.file_size,
            false,
        );
        Self::transition(start_failing(
            self.state.meta,
            PureError::TaskCancelled,
            cp,
            ids,
            out,
        ))
    }
}

// ───────────────────────── 阶段 4C：两阶段并发嗅探态 ─────────────────────────

/// 两阶段并发嗅探运行态：流 1 已开跑，同时流 2 正在发起 Range 能力探测。
#[derive(Debug, Clone)]
pub struct Sniffing {
    pub meta: OpenedTaskMeta,
    pub file_size: u64,
    pub store: TaskRangeStore,
    pub worker0: WorkerMachine,
    pub range_key_0: RangeKey,
    pub planned: Vec<(u64, u64)>,
    pub sniffer: RedirectMachine,
}

#[derive(Debug, Clone)]
pub enum SniffNext {
    StillSniffing(TaskFlow<Sniffing>),
    FallbackSingle(TaskFlow<RunningSingle>),
    UpgradedMulti(TaskFlow<RunningMulti>),
    Finalizing(TaskFlow<Finalizing>),
    Failing(TaskFlow<Failing>),
}

impl TaskFlow<Sniffing> {
    /// 处理单跳响应事件（仅嗅探探测请求 `sniffer` 会处于 `Dialing`）。
    pub fn on_hop_response(
        mut self,
        req_id: RequestId,
        result: Result<ResponseHeadEvent, PureError>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> SniffNext {
        if self.state.sniffer.active_req() != req_id {
            return SniffNext::StillSniffing(self);
        }
        let step = self
            .state
            .sniffer
            .on_hop_response(req_id, result, || ids.next_req(), out);
        match step {
            None | Some(RedirectStep::Continue) => SniffNext::StillSniffing(self),
            Some(RedirectStep::Failed(err)) => {
                out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                SniffNext::FallbackSingle(Self::transition(RunningSingle {
                    meta: self.state.meta,
                    file_size: self.state.file_size,
                    store: self.state.store,
                    worker: self.state.worker0,
                }))
            }
            Some(RedirectStep::Completed(done)) => {
                let (probe_start, probe_end) = self.state.planned[1];
                let raw_hdrs: Vec<httparse::Header<'_>> = done
                    .response
                    .headers
                    .iter()
                    .map(|(k, v)| httparse::Header {
                        name: k.as_str(),
                        value: v.as_slice(),
                    })
                    .collect();
                if let Err(header_err) = self.state.meta.strategy.check_part_header(
                    probe_start,
                    probe_end,
                    done.response.status,
                    &raw_hdrs,
                ) {
                    out.push(Effect::Net(NetEffect::DiscardStream {
                        stream_id: done.response.stream_id,
                    }));
                    out.push(Effect::Hook(HookEffect::RecordNonFatalError(
                        PureError::from(header_err),
                    )));
                    return SniffNext::FallbackSingle(Self::transition(RunningSingle {
                        meta: self.state.meta,
                        file_size: self.state.file_size,
                        store: self.state.store,
                        worker: self.state.worker0,
                    }));
                }

                // 嗅探验证成功！根据流 1 当前进度决定原地收缩切入多流策略
                let p1_opt = self.state.store.ranges.current_pos(self.state.range_key_0);
                let Some(p1) = p1_opt else {
                    out.push(Effect::Net(NetEffect::DiscardStream {
                        stream_id: done.response.stream_id,
                    }));
                    return SniffNext::FallbackSingle(Self::transition(RunningSingle {
                        meta: self.state.meta,
                        file_size: self.state.file_size,
                        store: self.state.store,
                        worker: self.state.worker0,
                    }));
                };

                if p1 <= probe_start {
                    self.state
                        .store
                        .ranges
                        .shrink_end(self.state.range_key_0, probe_start);
                    let idx1 = self
                        .state
                        .store
                        .ranges
                        .insert_range(probe_start, probe_end)
                        .expect("probe_start < probe_end");
                    let mut extra_keys = Vec::new();
                    for &(s, e) in &self.state.planned[2..] {
                        if let Some(k) = self.state.store.ranges.insert_range(s, e) {
                            extra_keys.push(k);
                        }
                    }
                    let used = 2 + extra_keys.len();
                    self.state.store.multi_enabled = true;
                    self.state.store.mode = ConnectionMode::MutiConnect(used);

                    let mut workers = Vec::with_capacity(used);
                    workers.push(self.state.worker0);

                    let mut env = WorkerEnv {
                        config: &self.state.meta.spec.config,
                        strategy: &self.state.meta.strategy,
                        file_id: self.state.meta.file_id,
                        store: &mut self.state.store,
                        ids,
                    };
                    let wid1 = env.ids.next_worker();
                    workers.push(WorkerMachine::start(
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
                        workers.push(WorkerMachine::start(
                            wid,
                            WorkerInit::DialRange { range_key: k },
                            &mut env,
                            out,
                        ));
                    }

                    SniffNext::UpgradedMulti(Self::transition(RunningMulti::new(
                        self.state.meta,
                        self.state.file_size,
                        self.state.store,
                        workers,
                    )))
                } else {
                    // 流 1 跑得太快已越过 probe_start：丢弃探测流，在 4KB 向上对齐点 cutoff 切分剩余空间
                    out.push(Effect::Net(NetEffect::DiscardStream {
                        stream_id: done.response.stream_id,
                    }));
                    let Some((cutoff, rem_segs)) = plan_post_sniff_cutoff(
                        p1,
                        self.state.file_size,
                        self.state.meta.spec.config.max_connections,
                        self.state.meta.spec.config.min_segment_size,
                    ) else {
                        return SniffNext::FallbackSingle(Self::transition(RunningSingle {
                            meta: self.state.meta,
                            file_size: self.state.file_size,
                            store: self.state.store,
                            worker: self.state.worker0,
                        }));
                    };

                    self.state
                        .store
                        .ranges
                        .shrink_end(self.state.range_key_0, cutoff);
                    let mut job_keys = Vec::with_capacity(rem_segs.len());
                    for (s, e) in rem_segs {
                        if let Some(k) = self.state.store.ranges.insert_range(s, e) {
                            job_keys.push(k);
                        }
                    }
                    self.state.store.multi_enabled = true;
                    self.state.store.mode = ConnectionMode::MutiConnect(1 + job_keys.len());

                    let mut workers = Vec::with_capacity(1 + job_keys.len());
                    workers.push(self.state.worker0);
                    let mut env = WorkerEnv {
                        config: &self.state.meta.spec.config,
                        strategy: &self.state.meta.strategy,
                        file_id: self.state.meta.file_id,
                        store: &mut self.state.store,
                        ids,
                    };
                    for k in job_keys {
                        let wid = env.ids.next_worker();
                        workers.push(WorkerMachine::start(
                            wid,
                            WorkerInit::DialRange { range_key: k },
                            &mut env,
                            out,
                        ));
                    }

                    SniffNext::UpgradedMulti(Self::transition(RunningMulti::new(
                        self.state.meta,
                        self.state.file_size,
                        self.state.store,
                        workers,
                    )))
                }
            }
        }
    }

    /// 处理定时器事件（可能属于嗅探建连超时或流 1 读超时）。
    pub fn on_timer_fired(
        mut self,
        timer_id: TimerId,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> SniffNext {
        if self.state.sniffer.timeout_timer() == Some(timer_id) {
            if let Some(RedirectStep::Failed(err)) = self.state.sniffer.on_timer_fired(timer_id, out)
            {
                out.push(Effect::Hook(HookEffect::RecordNonFatalError(err)));
                return SniffNext::FallbackSingle(Self::transition(RunningSingle {
                    meta: self.state.meta,
                    file_size: self.state.file_size,
                    store: self.state.store,
                    worker: self.state.worker0,
                }));
            }
            return SniffNext::StillSniffing(self);
        }

        self.step_worker0(|w, env, o| w.on_timer_fired(timer_id, env, o), ids, out)
    }

    /// 将流 1 的网络/写入事件路由给 `worker0`。
    pub fn step_worker0(
        mut self,
        apply: impl FnOnce(WorkerMachine, &mut WorkerEnv<'_>, &mut Vec<Effect>) -> (WorkerMachine, bool),
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> SniffNext {
        let mut env = WorkerEnv {
            config: &self.state.meta.spec.config,
            strategy: &self.state.meta.strategy,
            file_id: self.state.meta.file_id,
            store: &mut self.state.store,
            ids,
        };
        let (worker0, _) = apply(self.state.worker0, &mut env, out);
        self.state.worker0 = worker0;

        if self.state.worker0.is_terminal() {
            // 流 1 先于嗅探结束：取消在途嗅探探测
            out.extend(self.state.sniffer.cancel_effects());
            if let Some(err) = self.state.worker0.failed_error().cloned() {
                let cp = build_failure_checkpoint(
                    self.state.meta.strategy.snapshot(),
                    &self.state.store.ranges,
                    self.state.store.pending_ranges.iter().copied(),
                    &self.state.store.dirty_ranges,
                    self.state.meta.start_offset,
                    self.state.file_size,
                    matches!(err, PureError::Io(_)),
                );
                let failing = start_failing(self.state.meta, err, cp, ids, out);
                return SniffNext::Failing(Self::transition(failing));
            }
            let fin = start_finalizing(
                self.state.meta,
                self.state.file_size,
                ConnectionMode::SingleConnect,
                false,
                ids,
                out,
            );
            return SniffNext::Finalizing(Self::transition(fin));
        }

        SniffNext::StillSniffing(self)
    }

    /// 外部取消。
    pub fn cancel(mut self, ids: &mut IdGen, out: &mut Vec<Effect>) -> TaskFlow<Failing> {
        self.state.store.aborted = true;
        out.extend(self.state.sniffer.cancel_effects());
        let _ = self.state.worker0.cancel(&mut self.state.store, out);
        let cp = build_failure_checkpoint(
            self.state.meta.strategy.snapshot(),
            &self.state.store.ranges,
            self.state.store.pending_ranges.iter().copied(),
            &self.state.store.dirty_ranges,
            self.state.meta.start_offset,
            self.state.file_size,
            false,
        );
        Self::transition(start_failing(
            self.state.meta,
            PureError::TaskCancelled,
            cp,
            ids,
            out,
        ))
    }
}

// ───────────────────────── 阶段 4D：多流并发分段运行态 ─────────────────────────

/// 多流并发分段运行态（嗅探升级或多段空洞恢复后进入）。
///
/// 内部维护 O(1) 反向路由索引（`req_id`/`stream_id`/`handle_id`/`timer_id` -> `worker_idx`）
/// 与 `active_workers` 计数，实现零 `Vec` 重建的原地槽位推进与 O(1) 终态判定。
#[derive(Debug, Clone)]
pub struct RunningMulti {
    pub meta: OpenedTaskMeta,
    pub file_size: u64,
    pub store: TaskRangeStore,
    pub workers: Vec<WorkerMachine>,
    pub first_err: Option<PureError>,
    active_workers: usize,
    req_index: HashMap<RequestId, usize>,
    stream_index: HashMap<StreamId, usize>,
    handle_index: HashMap<WriteHandleId, usize>,
    timer_index: HashMap<TimerId, usize>,
}

impl RunningMulti {
    /// 构造多流并发运行态并初始化反向事件路由索引与活跃工作者计数。
    pub fn new(
        meta: OpenedTaskMeta,
        file_size: u64,
        store: TaskRangeStore,
        workers: Vec<WorkerMachine>,
    ) -> Self {
        let cap = workers.len();
        let mut active_workers = 0usize;
        let mut req_index = HashMap::with_capacity(cap);
        let mut stream_index = HashMap::with_capacity(cap);
        let mut handle_index = HashMap::with_capacity(cap);
        let mut timer_index = HashMap::with_capacity(cap);

        for (idx, w) in workers.iter().enumerate() {
            if !w.is_terminal() {
                active_workers += 1;
            }
            let keys = w.route_keys();
            if let Some(id) = keys.req_id {
                req_index.insert(id, idx);
            }
            if let Some(id) = keys.stream_id {
                stream_index.insert(id, idx);
            }
            if let Some(id) = keys.handle_id {
                handle_index.insert(id, idx);
            }
            if let Some(id) = keys.timer_id {
                timer_index.insert(id, idx);
            }
        }

        Self {
            meta,
            file_size,
            store,
            workers,
            first_err: None,
            active_workers,
            req_index,
            stream_index,
            handle_index,
            timer_index,
        }
    }

    /// 差量同步单个工作者槽位的反向路由索引（键未变化时零 `HashMap` 写入）。
    #[inline]
    fn sync_worker_index(&mut self, idx: usize, old: WorkerRouteKeys, new: WorkerRouteKeys) {
        if old.req_id != new.req_id {
            if let Some(id) = old.req_id {
                self.req_index.remove(&id);
            }
            if let Some(id) = new.req_id {
                self.req_index.insert(id, idx);
            }
        }
        if old.stream_id != new.stream_id {
            if let Some(id) = old.stream_id {
                self.stream_index.remove(&id);
            }
            if let Some(id) = new.stream_id {
                self.stream_index.insert(id, idx);
            }
        }
        if old.handle_id != new.handle_id {
            if let Some(id) = old.handle_id {
                self.handle_index.remove(&id);
            }
            if let Some(id) = new.handle_id {
                self.handle_index.insert(id, idx);
            }
        }
        if old.timer_id != new.timer_id {
            if let Some(id) = old.timer_id {
                self.timer_index.remove(&id);
            }
            if let Some(id) = new.timer_id {
                self.timer_index.insert(id, idx);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum MultiNext {
    Running(TaskFlow<RunningMulti>),
    Finalizing(TaskFlow<Finalizing>),
    Failing(TaskFlow<Failing>),
}

fn start_holes_resume(
    meta: OpenedTaskMeta,
    file_size: u64,
    body0_stream: StreamId,
    body0_conn_close: bool,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> RunningMulti {
    let holes = meta.strategy.packed.unfinished_ranges.as_slice();
    let holes_bytes: u64 = holes.iter().map(|&(s, e)| e.saturating_sub(s)).sum();
    let initial_downloaded = file_size.saturating_sub(holes_bytes);

    let mut store = TaskRangeStore::new(initial_downloaded, Some(file_size));
    let (s0, e0) = holes[0];
    let range_idx_0 = store
        .ranges
        .insert_range(s0, e0)
        .expect("空洞首区间必然非空");

    let max_extra = meta.spec.config.max_connections.saturating_sub(1);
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
                plan_aligned_segments(hs, he, per_hole_max, meta.spec.config.min_segment_size);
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
    if total_workers > 1 || meta.spec.config.max_connections > 1 || !store.pending_ranges.is_empty()
    {
        store.multi_enabled = true;
        store.mode = if total_workers > 1 {
            ConnectionMode::MutiConnect(total_workers)
        } else {
            ConnectionMode::SingleConnect
        };
    }

    let mut workers = Vec::with_capacity(meta.spec.config.max_connections);
    {
        let mut env = WorkerEnv {
            config: &meta.spec.config,
            strategy: &meta.strategy,
            file_id: meta.file_id,
            store: &mut store,
            ids,
        };
        let wid0 = env.ids.next_worker();
        workers.push(WorkerMachine::start(
            wid0,
            WorkerInit::ExistingWithRetry {
                range_key: range_idx_0,
                initial_start: s0,
                requested_len: e0 - s0,
                stream_id: body0_stream,
                version: meta.http_version,
                connection_close: body0_conn_close,
            },
            &mut env,
            out,
        ));

        for k in direct_jobs {
            let wid = env.ids.next_worker();
            workers.push(WorkerMachine::start(
                wid,
                WorkerInit::DialRange { range_key: k },
                &mut env,
                out,
            ));
        }

        let extra_stealers = meta
            .spec
            .config
            .max_connections
            .saturating_sub(workers.len());
        if extra_stealers > 0 && !meta.strategy.explicitly_rejects_range() {
            for _ in 0..extra_stealers {
                let wid = env.ids.next_worker();
                workers.push(WorkerMachine::start(
                    wid,
                    WorkerInit::StealOnly,
                    &mut env,
                    out,
                ));
            }
        }
    }

    RunningMulti::new(meta, file_size, store, workers)
}

impl TaskFlow<RunningMulti> {
    /// O(1) 定向路由单跳响应事件。
    pub fn on_hop_response(
        self,
        req_id: RequestId,
        result: Result<ResponseHeadEvent, PureError>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> (MultiNext, bool) {
        let Some(&idx) = self.state.req_index.get(&req_id) else {
            return (MultiNext::Running(self), false);
        };
        self.step_worker_at(
            idx,
            |w, env, o| w.on_hop_response(req_id, result, env, o),
            ids,
            out,
        )
    }

    /// O(1) 定向路由响应体块事件。
    pub fn on_stream_chunk(
        self,
        stream_id: StreamId,
        chunk: ChunkMeta,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> (MultiNext, bool) {
        let Some(&idx) = self.state.stream_index.get(&stream_id) else {
            return (MultiNext::Running(self), false);
        };
        self.step_worker_at(
            idx,
            |w, env, o| w.on_stream_chunk(stream_id, chunk, env, o),
            ids,
            out,
        )
    }

    /// O(1) 定向路由响应体 EOF 事件。
    pub fn on_stream_eof(
        self,
        stream_id: StreamId,
        has_trailing_bytes: bool,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> (MultiNext, bool) {
        let Some(&idx) = self.state.stream_index.get(&stream_id) else {
            return (MultiNext::Running(self), false);
        };
        self.step_worker_at(
            idx,
            |w, env, o| w.on_stream_eof(stream_id, has_trailing_bytes, env, o),
            ids,
            out,
        )
    }

    /// O(1) 定向路由响应体错误事件。
    pub fn on_stream_error(
        self,
        stream_id: StreamId,
        error: PureError,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> (MultiNext, bool) {
        let Some(&idx) = self.state.stream_index.get(&stream_id) else {
            return (MultiNext::Running(self), false);
        };
        self.step_worker_at(
            idx,
            |w, env, o| w.on_stream_error(stream_id, error, env, o),
            ids,
            out,
        )
    }

    /// O(1) 定向路由写入块接收确认事件。
    pub fn on_chunk_accepted(
        self,
        handle_id: WriteHandleId,
        chunk_id: ChunkId,
        result: Result<(), PureIoError>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> (MultiNext, bool) {
        let Some(&idx) = self.state.handle_index.get(&handle_id) else {
            return (MultiNext::Running(self), false);
        };
        self.step_worker_at(
            idx,
            |w, env, o| w.on_chunk_accepted(handle_id, chunk_id, result, env, o),
            ids,
            out,
        )
    }

    /// O(1) 定向路由写入句柄关闭事件。
    pub fn on_handle_closed(
        self,
        handle_id: WriteHandleId,
        result: Result<(), PureIoError>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> (MultiNext, bool) {
        let Some(&idx) = self.state.handle_index.get(&handle_id) else {
            return (MultiNext::Running(self), false);
        };
        self.step_worker_at(
            idx,
            |w, env, o| w.on_handle_closed(handle_id, result, env, o),
            ids,
            out,
        )
    }

    /// O(1) 定向路由定时器触发事件。
    pub fn on_timer_fired(
        self,
        timer_id: TimerId,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> (MultiNext, bool) {
        let Some(&idx) = self.state.timer_index.get(&timer_id) else {
            return (MultiNext::Running(self), false);
        };
        self.step_worker_at(idx, |w, env, o| w.on_timer_fired(timer_id, env, o), ids, out)
    }

    /// 原地推进指定下标的工作者槽位（零 `Vec` 分配、差量索引同步、O(1) 终态计数）。
    fn step_worker_at(
        mut self,
        idx: usize,
        apply: impl FnOnce(WorkerMachine, &mut WorkerEnv<'_>, &mut Vec<Effect>) -> (WorkerMachine, bool),
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> (MultiNext, bool) {
        let old_keys = self.state.workers[idx].route_keys();
        let was_active = !self.state.workers[idx].is_terminal();

        // 原地替换出当前槽位（WorkerMachine::Done 为零堆分配占位）
        let worker = std::mem::replace(
            &mut self.state.workers[idx],
            WorkerMachine::Done(WorkerId(usize::MAX)),
        );
        let (updated, did_handle) = {
            let mut env = WorkerEnv {
                config: &self.state.meta.spec.config,
                strategy: &self.state.meta.strategy,
                file_id: self.state.meta.file_id,
                store: &mut self.state.store,
                ids,
            };
            apply(worker, &mut env, out)
        };

        let new_keys = updated.route_keys();
        let is_active = !updated.is_terminal();
        if did_handle && let Some(err) = updated.failed_error().cloned() {
            self.state.store.aborted = true;
            if self.state.first_err.is_none() {
                self.state.first_err = Some(err);
            }
        }
        self.state.workers[idx] = updated;
        self.state.sync_worker_index(idx, old_keys, new_keys);

        if was_active && !is_active {
            self.state.active_workers = self.state.active_workers.saturating_sub(1);
        } else if !was_active && is_active {
            self.state.active_workers += 1;
        }

        if self.state.active_workers == 0 {
            if let Some(err) = self.state.first_err.take() {
                let cp = build_failure_checkpoint(
                    self.state.meta.strategy.snapshot(),
                    &self.state.store.ranges,
                    self.state.store.pending_ranges.iter().copied(),
                    &self.state.store.dirty_ranges,
                    self.state.meta.start_offset,
                    self.state.file_size,
                    matches!(err, PureError::Io(_)),
                );
                let failing = start_failing(self.state.meta, err, cp, ids, out);
                return (MultiNext::Failing(Self::transition(failing)), did_handle);
            }
            let mode = self.state.store.mode;
            let fin = start_finalizing(self.state.meta, self.state.file_size, mode, false, ids, out);
            return (MultiNext::Finalizing(Self::transition(fin)), did_handle);
        }

        (MultiNext::Running(self), did_handle)
    }

    /// 外部取消。
    pub fn cancel(mut self, ids: &mut IdGen, out: &mut Vec<Effect>) -> TaskFlow<Failing> {
        self.state.store.aborted = true;
        self.state.req_index.clear();
        self.state.stream_index.clear();
        self.state.handle_index.clear();
        self.state.timer_index.clear();
        self.state.active_workers = 0;
        let workers = std::mem::take(&mut self.state.workers);
        for w in workers {
            let _ = w.cancel(&mut self.state.store, out);
        }
        let cp = build_failure_checkpoint(
            self.state.meta.strategy.snapshot(),
            &self.state.store.ranges,
            self.state.store.pending_ranges.iter().copied(),
            &self.state.store.dirty_ranges,
            self.state.meta.start_offset,
            self.state.file_size,
            false,
        );
        Self::transition(start_failing(
            self.state.meta,
            PureError::TaskCancelled,
            cp,
            ids,
            out,
        ))
    }
}

// ───────────────────────── 阶段 5：落盘收尾（Sync -> Close -> Optional Rename） ─────────────────────────

#[derive(Debug, Clone)]
pub enum FinalizeStep {
    Syncing { op_id: OpId },
    Closing { op_id: OpId },
    ClosingAfterSyncError { op_id: OpId, io_err: PureIoError },
    Renaming { op_id: OpId },
}

/// 成功路径收尾状态（严格先 `SyncFile` -> 再 `CloseFile` -> 最后可选 `RenameFile`）。
#[derive(Debug, Clone)]
pub struct Finalizing {
    pub meta: OpenedTaskMeta,
    pub total_bytes: u64,
    pub mode: ConnectionMode,
    /// 未知长度下载在最终落盘后需回填 `checkpoint.file_size = Some(total_bytes)`
    pub set_checkpoint_file_size: bool,
    pub step: FinalizeStep,
}

#[derive(Debug, Clone)]
pub enum FinalizeNext {
    StillFinalizing(TaskFlow<Finalizing>),
    Completed(TaskFlow<Completed>),
    Failed(TaskFlow<Failed>),
}

fn start_finalizing(
    meta: OpenedTaskMeta,
    total_bytes: u64,
    mode: ConnectionMode,
    set_checkpoint_file_size: bool,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> Finalizing {
    let op_id = ids.next_op();
    out.push(Effect::Fs(FsEffect::SyncFile {
        op_id,
        file_id: meta.file_id,
    }));
    Finalizing {
        meta,
        total_bytes,
        mode,
        set_checkpoint_file_size,
        step: FinalizeStep::Syncing { op_id },
    }
}

impl TaskFlow<Finalizing> {
    /// 处理收尾阶段文件系统事件。
    pub fn on_fs_event(
        mut self,
        ev: FsEvent,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> FinalizeNext {
        match (self.state.step.clone(), ev) {
            (FinalizeStep::Syncing { op_id }, FsEvent::FileSynced { op_id: got, result })
                if op_id == got =>
            {
                let close_op = ids.next_op();
                out.push(Effect::Fs(FsEffect::CloseFile {
                    op_id: close_op,
                    file_id: self.state.meta.file_id,
                }));
                match result {
                    Ok(()) => {
                        self.state.step = FinalizeStep::Closing { op_id: close_op };
                    }
                    Err(io_err) => {
                        self.state.step = FinalizeStep::ClosingAfterSyncError {
                            op_id: close_op,
                            io_err,
                        };
                    }
                }
                FinalizeNext::StillFinalizing(self)
            }
            (FinalizeStep::Closing { op_id }, FsEvent::FileClosed { op_id: got })
                if op_id == got =>
            {
                if self.state.meta.need_rename_part {
                    let rename_op = ids.next_op();
                    out.push(Effect::Fs(FsEffect::RenameFile {
                        op_id: rename_op,
                        from: self.state.meta.working_path.clone(),
                        to: self.state.meta.output_path.clone(),
                    }));
                    self.state.step = FinalizeStep::Renaming { op_id: rename_op };
                    FinalizeNext::StillFinalizing(self)
                } else {
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                    FinalizeNext::Completed(Self::transition(Completed {
                        report: build_download_report(*self.state),
                    }))
                }
            }
            (
                FinalizeStep::ClosingAfterSyncError { op_id, io_err },
                FsEvent::FileClosed { op_id: got },
            ) if op_id == got => {
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                let output_path = self.state.meta.output_path;
                let mut cp = self.state.meta.strategy.into_data();
                cp.downloaded_offset = if self.state.set_checkpoint_file_size {
                    self.state.total_bytes
                } else {
                    self.state.meta.start_offset
                };
                FinalizeNext::Failed(Self::transition(Failed {
                    failure: PureTaskFailure::Inited(Box::new(PureTaskInitedError {
                        source: PureError::Io(io_err),
                        checkpoint: cp,
                        output_path: Some(output_path),
                    })),
                }))
            }
            (FinalizeStep::Renaming { op_id }, FsEvent::FileRenamed { op_id: got, result })
                if op_id == got =>
            {
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                match result {
                    Ok(()) => FinalizeNext::Completed(Self::transition(Completed {
                        report: build_download_report(*self.state),
                    })),
                    Err(io_err) => {
                        let output_path = self.state.meta.output_path;
                        let mut cp = self.state.meta.strategy.into_data();
                        cp.downloaded_offset = self.state.total_bytes;
                        cp.unfinished_ranges.clear();
                        FinalizeNext::Failed(Self::transition(Failed {
                            failure: PureTaskFailure::Inited(Box::new(PureTaskInitedError {
                                source: PureError::Io(io_err),
                                checkpoint: cp,
                                output_path: Some(output_path),
                            })),
                        }))
                    }
                }
            }
            _ => FinalizeNext::StillFinalizing(self),
        }
    }
}

fn build_download_report(fin: Finalizing) -> DownloadReport {
    let final_url = fin.meta.strategy.final_url().clone();
    let persistent_url = fin.meta.strategy.persistent_url().clone();
    let suggested_filename = fin.meta.strategy.suggested_filename().map(ToString::to_string);
    let restarted_from_zero = fin.meta.strategy.restarted_from_zero();
    let mut checkpoint = fin.meta.strategy.into_data();
    if fin.set_checkpoint_file_size {
        checkpoint.file_size = Some(fin.total_bytes);
    }
    checkpoint.downloaded_offset = fin.total_bytes;
    checkpoint.unfinished_ranges.clear();
    DownloadReport {
        output_path: fin.meta.output_path,
        final_url,
        persistent_url,
        http_version: fin.meta.http_version,
        total_bytes: fin.total_bytes,
        mode: fin.mode,
        suggested_filename,
        checkpoint,
        restarted_from_zero,
    }
}

// ───────────────────────── 阶段 6：失败收尾（尽力 Sync -> Close -> Inited 断点） ─────────────────────────

#[derive(Debug, Clone)]
pub enum FailingStep {
    Syncing { op_id: OpId },
    Closing { op_id: OpId },
}

/// 失败收尾态：先尽力 `SyncFile` 再 `CloseFile`，最终产出带安全断点的 [`PureTaskInitedError`]。
#[derive(Debug, Clone)]
pub struct Failing {
    pub file_id: FileId,
    pub output_path: PathBuf,
    pub error: PureError,
    pub checkpoint: PackedTaskMeta,
    pub step: FailingStep,
}

#[derive(Debug, Clone)]
pub enum FailingNext {
    StillFailing(TaskFlow<Failing>),
    Failed(TaskFlow<Failed>),
}

fn start_failing(
    meta: OpenedTaskMeta,
    error: PureError,
    checkpoint: PackedTaskMeta,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> Failing {
    let op_id = ids.next_op();
    out.push(Effect::Fs(FsEffect::SyncFile {
        op_id,
        file_id: meta.file_id,
    }));
    Failing {
        file_id: meta.file_id,
        output_path: meta.output_path,
        error,
        checkpoint,
        step: FailingStep::Syncing { op_id },
    }
}

impl TaskFlow<Failing> {
    /// 处理失败收尾文件系统事件。
    pub fn on_fs_event(
        mut self,
        ev: FsEvent,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> FailingNext {
        match (self.state.step.clone(), ev) {
            (FailingStep::Syncing { op_id }, FsEvent::FileSynced { op_id: got, .. })
                if op_id == got =>
            {
                let close_op = ids.next_op();
                out.push(Effect::Fs(FsEffect::CloseFile {
                    op_id: close_op,
                    file_id: self.state.file_id,
                }));
                self.state.step = FailingStep::Closing { op_id: close_op };
                FailingNext::StillFailing(self)
            }
            (FailingStep::Closing { op_id }, FsEvent::FileClosed { op_id: got })
                if op_id == got =>
            {
                out.push(Effect::Net(NetEffect::ShutdownSessions));
                FailingNext::Failed(Self::transition(Failed {
                    failure: PureTaskFailure::Inited(Box::new(PureTaskInitedError {
                        source: self.state.error,
                        checkpoint: self.state.checkpoint,
                        output_path: Some(self.state.output_path),
                    })),
                }))
            }
            _ => FailingNext::StillFailing(self),
        }
    }
}

// ───────────────────────── 终态：已完成 / 已失败 ─────────────────────────

/// 终态：下载任务全部完成并落盘。
#[derive(Debug, Clone)]
pub struct Completed {
    pub report: DownloadReport,
}

/// 终态：下载任务失败（严格区分 `Uninited` 与 `Inited` 残余断点）。
#[derive(Debug, Clone)]
pub struct Failed {
    pub failure: PureTaskFailure,
}

impl TaskFlow<Completed> {
    pub fn into_report(self) -> DownloadReport {
        self.state.report
    }
}

impl TaskFlow<Failed> {
    pub fn into_failure(self) -> PureTaskFailure {
        self.state.failure
    }
}
