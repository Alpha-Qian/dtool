//! 统一落盘收尾（`DrainingWriters` -> `SyncFile` -> `CloseFile` -> 可选 `RenameFile`）与断点构造。

use crate::download::result::{ConnectionMode, DownloadReport};
use crate::pure::effect::{
    Effect, Event, FsEffect, FsEvent, IdGen, NetEffect, RenameFileEffect, WriteEvent,
    WriteHandleId,
};
use crate::pure::error::{PureError, PureTaskFailure, PureTaskInitedError};
use crate::pure::resume::{build_failure_checkpoint, collect_unfinished_ranges};
use crate::pure::task_flow::{
    CloseThen, ClosingFileState, ClosingFileStep, CompleteMeta, OpenedInfo,
};
use crate::pure::worker::TaskRangeStore;
use crate::transport::header_praser::{DefaultHeaderStrategy, HeaderStrategy, PackedTaskMeta};

use super::TaskState;

pub(super) fn build_running_checkpoint(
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
        store.dirty_ranges.iter().copied(),
        opened.start_offset,
        file_size,
        is_io_error,
    )
}

/// 终态不变量兜底校验：仅当活跃区间、待领队列与脏区间全部清空时才允许进入完成落盘；
/// 若仍存在未完成字节，转为携带完整断点的失败收尾，绝不静默丢字节并虚报 `Completed`。
pub(super) fn verify_store_completed_or_fail(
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
        store.dirty_ranges.iter().copied(),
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

pub(super) fn enter_drain_then_sync(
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

pub(super) fn enter_complete_sync(
    opened: OpenedInfo,
    strategy: DefaultHeaderStrategy,
    total_bytes: u64,
    mode: ConnectionMode,
    set_cp_size: bool,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> TaskState {
    let meta = CompleteMeta {
        strategy: Box::new(strategy),
        total_bytes,
        mode,
        set_cp_size,
    };
    let then = if opened.need_rename_part() {
        CloseThen::RenameThenComplete(meta)
    } else {
        CloseThen::Complete(meta)
    };
    enter_sync_then(opened, then, ids, out)
}

pub(super) fn enter_sync_then(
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

pub(super) fn enter_close_then(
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

pub(super) fn handle_closing_file(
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
                (CloseThen::Complete(meta) | CloseThen::RenameThenComplete(meta), Err(io_err)) => {
                    let cp = build_finalize_io_failure_checkpoint(
                        *meta.strategy,
                        &opened,
                        meta.total_bytes,
                        meta.set_cp_size,
                        false,
                    );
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
                CloseThen::Complete(meta) => {
                    out.push(Effect::Net(NetEffect::ShutdownSessions));
                    (
                        TaskState::Completed(Box::new(build_download_report(opened, meta))),
                        true,
                    )
                }
                CloseThen::RenameThenComplete(meta) => {
                    let rename_op = ids.next_op();
                    out.push(Effect::Fs(FsEffect::RenameFile(Box::new(
                        RenameFileEffect {
                            op_id: rename_op,
                            from: opened.working_path().to_path_buf(),
                            to: opened.output_path.clone(),
                        },
                    ))));
                    (
                        TaskState::ClosingFile(Box::new(ClosingFileState {
                            opened,
                            step: ClosingFileStep::Renaming {
                                op_id: rename_op,
                                meta,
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
            ClosingFileStep::Renaming { op_id, meta },
            FsEvent::FileRenamed {
                op_id: got,
                result,
            },
        ) if op_id == got => {
            out.push(Effect::Net(NetEffect::ShutdownSessions));
            match result {
                Ok(()) => (
                    TaskState::Completed(Box::new(build_download_report(opened, meta))),
                    true,
                ),
                Err(io_err) => {
                    let cp = build_finalize_io_failure_checkpoint(
                        *meta.strategy,
                        &opened,
                        meta.total_bytes,
                        meta.set_cp_size,
                        true,
                    );
                    let working_path = opened.failure_working_path();
                    (
                        TaskState::Failed(PureTaskFailure::Inited(Box::new(
                            PureTaskInitedError {
                                source: PureError::Io(io_err),
                                checkpoint: cp,
                                output_path: opened.output_path,
                                working_path,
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

fn build_finalize_io_failure_checkpoint(
    strategy: DefaultHeaderStrategy,
    opened: &OpenedInfo,
    total_bytes: u64,
    set_cp_size: bool,
    all_synced: bool,
) -> PackedTaskMeta {
    let mut cp = strategy.into_data();
    if set_cp_size {
        cp.file_size = Some(total_bytes);
    }
    cp.downloaded_offset = if all_synced || set_cp_size {
        total_bytes
    } else {
        opened.start_offset
    };
    cp.unfinished_ranges.clear();
    cp
}

fn build_download_report(opened: OpenedInfo, meta: CompleteMeta) -> DownloadReport {
    let final_url = meta.strategy.final_url().clone();
    let persistent_url = meta.strategy.persistent_url().clone();
    let suggested_filename = meta.strategy.suggested_filename().map(ToString::to_string);
    let restarted_from_zero = meta.strategy.restarted_from_zero();
    let mut checkpoint = meta.strategy.into_data();
    if meta.set_cp_size {
        checkpoint.file_size = Some(meta.total_bytes);
    }
    checkpoint.downloaded_offset = meta.total_bytes;
    checkpoint.unfinished_ranges.clear();
    DownloadReport {
        output_path: opened.output_path,
        final_url,
        persistent_url,
        http_version: opened.http_version,
        total_bytes: meta.total_bytes,
        mode: meta.mode,
        suggested_filename,
        checkpoint,
        restarted_from_zero,
    }
}
