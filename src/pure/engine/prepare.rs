//! 引擎启动预检、首请求握手与文件准备阶段。

use std::path::Path;

use crate::download::result::ConnectionMode;
use crate::pure::config::{NormalizedConfig, OutputTarget};
use crate::pure::effect::{
    Effect, Event, FileId, FsEffect, FsEvent, HookEffect, HopOptions, IdGen, NetEffect, NetEvent,
    StreamId, TimerEvent,
};
use crate::pure::error::{
    PureError, PureIoError, PureTaskFailure, PureTaskInitedError, PureTaskUninitedError,
};
use crate::pure::redirect::{RedirectMachine, RedirectStep};
use crate::pure::resume::{
    ResumeTargetProbe, WorkPathMode, is_local_resume_file_valid, part_file_path,
    required_resume_file_len, resolve_output_path, resolve_working_path,
};
use crate::pure::schedule::plan_aligned_segments;
use crate::pure::stream_pump::UnknownReadMode;
use crate::pure::task_flow::{
    CloseThen, HandshakeState, LocalCheckState, LocalCheckStep, LocalResumeProbe, OpenedInfo,
    PrepareMode, PrepareState, PrepareStep, SingleRunState, SniffState, UnvalidatedState,
};
use crate::pure::worker::{
    TaskRangeStore, Worker, WorkerEnv, WorkerInit, WorkerRetryPolicy,
};
use crate::transport::header_praser::{
    DefaultHeaderStrategy, HeaderError, HeaderStrategy, PackedTaskMeta,
};
use crate::transport::interface::HttpVersion;

use super::TaskState;
use super::closing::{enter_close_then, enter_complete_sync};
use super::sniff::{start_holes_resume, start_unknown_length};

#[derive(Debug, Clone, Copy)]
pub(super) struct Body0Meta {
    pub(super) http_version: HttpVersion,
    pub(super) stream_id: StreamId,
    pub(super) connection_close: bool,
}

pub(super) fn start_unvalidated(
    unvalidated: UnvalidatedState,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let UnvalidatedState {
        mut packed,
        output,
        default_headers,
    } = unvalidated;
    if packed.raw_url.host().is_none() {
        return TaskState::Failed(PureTaskFailure::Uninited(PureTaskUninitedError::from(
            PureError::InvalidUrl {
                url: packed.raw_url.to_string(),
                reason: "URL 缺少主机名".to_string(),
            },
        )));
    }
    if !default_headers.is_empty() {
        packed.custom_headers = packed.custom_headers.merge_defaults(&default_headers);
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
            LocalCheckStep::CheckingTargetOnly {
                op_id,
                checked_part: false,
            }
        };
        return TaskState::LocalFileCheck(Box::new(LocalCheckState {
            packed,
            output,
            required_len,
            step,
        }));
    }

    start_handshake(packed, output, false, None, config, ids, out)
}

// ───────────────────────── 阶段 1：握手前本地续传预检 ─────────────────────────

pub(super) fn handle_local_check(
    mut lc: Box<LocalCheckState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    let Event::Fs(FsEvent::StatResult { op_id, file_size }) = event else {
        return (TaskState::LocalFileCheck(lc), false);
    };
    let target_probe = match &mut lc.step {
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
                lc.step = LocalCheckStep::CheckingTargetOnly {
                    op_id: next_op,
                    checked_part: true,
                };
                return (TaskState::LocalFileCheck(lc), true);
            }
            ResumeTargetProbe::PartExists
        }
        LocalCheckStep::CheckingTargetOnly {
            op_id: expected,
            checked_part,
        } if *expected == op_id => {
            if file_size.is_some() {
                ResumeTargetProbe::OnlyTargetExists
            } else {
                let _ = checked_part;
                ResumeTargetProbe::NeitherExists
            }
        }
        _ => return (TaskState::LocalFileCheck(lc), false),
    };

    let LocalCheckState {
        mut packed,
        output,
        required_len,
        ..
    } = *lc;
    let mut force_restart_from_zero = false;
    let local_probe = if !is_local_resume_file_valid(file_size, required_len) {
        packed.downloaded_offset = 0;
        packed.unfinished_ranges.clear();
        force_restart_from_zero = true;
        None
    } else {
        Some(LocalResumeProbe {
            target_probe,
            file_size,
        })
    };
    (
        start_handshake(
            packed,
            output,
            force_restart_from_zero,
            local_probe,
            config,
            ids,
            out,
        ),
        true,
    )
}

// ───────────────────────── 阶段 2：首请求握手 ─────────────────────────

pub(super) fn start_handshake(
    packed: PackedTaskMeta,
    output: OutputTarget,
    force_restart_from_zero: bool,
    local_probe: Option<LocalResumeProbe>,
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
        local_probe,
        redirect,
    }))
}

pub(super) fn handle_handshaking(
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
                        local_probe,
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
                                strategy,
                                output,
                                body0,
                                local_probe,
                                config,
                                ids,
                                out,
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
                                out.push(Effect::Hook(HookEffect::RecordNonFatalError(Box::new(
                                    PureError::ValidatorMismatch,
                                ))));
                                packed.downloaded_offset = 0;
                                packed.unfinished_ranges.clear();
                                packed.etag = None;
                                packed.last_modified = None;
                                packed.file_size = None;
                                (
                                    start_handshake(packed, output, true, None, config, ids, out),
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

fn begin_prepare_file(
    strategy: DefaultHeaderStrategy,
    output: OutputTarget,
    body0: Body0Meta,
    local_probe: Option<LocalResumeProbe>,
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
    let prechecked_resume = if mode.is_resuming() {
        local_probe
    } else {
        None
    };
    let part_path = resolve_working_path(
        &output_path,
        WorkPathMode::new(
            config.use_part_file,
            prechecked_resume.map(|p| p.target_probe),
        ),
    );

    let mut prep = Box::new(PrepareState {
        strategy,
        http_version: body0.http_version,
        body0_stream: body0.stream_id,
        body0_conn_close: body0.connection_close,
        output_path,
        part_path,
        mode,
        prechecked_resume,
        step: PrepareStep::OpeningFile {
            op_id: crate::pure::effect::OpId(0),
        },
    });

    if let Some(parent) = prep.output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let op_id = ids.next_op();
        out.push(Effect::Fs(FsEffect::CreateDirAll {
            op_id,
            path: parent.to_path_buf(),
        }));
        prep.step = PrepareStep::CreatingParentDir { op_id };
        return TaskState::PreparingFile(prep);
    }

    advance_after_dir(prep, config, ids, out)
}

fn advance_after_dir(
    mut prep: Box<PrepareState>,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    match prep.mode {
        PrepareMode::Resume => {
            // 若握手前 LocalFileCheck 已对同一 OutputTarget::File 路径完成探测，直接复用结果省去重复 StatFile
            if let Some(probe) = prep.prechecked_resume.take() {
                prep.part_path = resolve_working_path(
                    &prep.output_path,
                    WorkPathMode::new(config.use_part_file, Some(probe.target_probe)),
                );
                return validate_resume_and_open(prep, probe.file_size, ids, out);
            }
            let op_id = ids.next_op();
            prep.step = if config.use_part_file {
                let part = part_file_path(&prep.output_path);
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
                    path: prep.output_path.clone(),
                }));
                PrepareStep::StatTargetForResume { op_id }
            };
            TaskState::PreparingFile(prep)
        }
        PrepareMode::Fresh => {
            let op_id = ids.next_op();
            out.push(Effect::Fs(FsEffect::OpenFile {
                op_id,
                path: prep.working_path().to_path_buf(),
                truncate: true,
                try_direct_io: true,
            }));
            prep.step = PrepareStep::OpeningFile { op_id };
            TaskState::PreparingFile(prep)
        }
    }
}

pub(super) fn handle_preparing(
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
            Ok(()) => (advance_after_dir(prep, config, ids, out), true),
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
                prep.part_path = Some(part_path.clone());
                (validate_resume_and_open(prep, Some(len), ids, out), true)
            } else {
                let next_op = ids.next_op();
                out.push(Effect::Fs(FsEffect::StatFile {
                    op_id: next_op,
                    path: prep.output_path.clone(),
                }));
                prep.step = PrepareStep::StatTargetForResume { op_id: next_op };
                (TaskState::PreparingFile(prep), true)
            }
        }
        (
            PrepareStep::StatTargetForResume { op_id },
            FsEvent::StatResult {
                op_id: got,
                file_size,
            },
        ) if *op_id == got => {
            let probe = if file_size.is_some() {
                ResumeTargetProbe::OnlyTargetExists
            } else {
                ResumeTargetProbe::NeitherExists
            };
            prep.part_path = resolve_working_path(
                &prep.output_path,
                WorkPathMode::new(config.use_part_file, prep.mode.is_resuming().then_some(probe)),
            );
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
                        part_path: prep.part_path,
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
        let working_path_display = Path::display(prep.working_path()).to_string();
        let mut reset_cp = prep.strategy.into_data();
        reset_cp.downloaded_offset = 0;
        reset_cp.unfinished_ranges.clear();
        return TaskState::Failed(PureTaskFailure::Inited(Box::new(PureTaskInitedError {
            source: PureError::Io(PureIoError::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "本地续传文件 {working_path_display} 缺失或长度不足（期望至少 {min_existing} 字节，实际 {actual_len:?} 字节）"
                ),
            )),
            checkpoint: reset_cp,
            output_path: prep.output_path,
            working_path: prep.part_path,
        })));
    }

    let op_id = ids.next_op();
    out.push(Effect::Fs(FsEffect::OpenFile {
        op_id,
        path: prep.working_path().to_path_buf(),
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
        part_path,
        ..
    } = prep;

    let has_holes = !strategy.packed.unfinished_ranges.is_empty();
    let start_offset = strategy.effective_start_offset();

    let opened = OpenedInfo {
        http_version,
        file_id,
        direct_io_enabled,
        output_path,
        part_path,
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
            WorkerInit::Existing {
                range_key: range_key_0,
                start_pos: start_offset,
                requested_len: file_size - start_offset,
                stream_id: body0_stream,
                version: opened.http_version,
                connection_close: body0_conn_close,
                retry_policy: WorkerRetryPolicy::DirectFirstStream,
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
