//! 未知长度单流、定长单流、两阶段并发嗅探与多流分段调度阶段。

use crate::download::result::ConnectionMode;
use crate::pure::config::NormalizedConfig;
use crate::pure::effect::{
    Effect, Event, HookEffect, IdGen, NetEffect, NetEvent, StreamId, TimerEvent, WriteEffect,
    WriteEvent,
};
use crate::pure::error::{PureError, PureTaskInitedError};
use crate::pure::redirect::{RedirectCompleted, RedirectStep};
use crate::pure::schedule::{first_align_remain, plan_aligned_segments, plan_post_sniff_cutoff};
use crate::pure::stream_pump::{
    PumpPhase, StreamPump, TimerTickResult, UnknownMeta, UnknownReadMode,
};
use crate::pure::task_flow::{
    CloseThen, MultiRunState, OpenedInfo, SingleRunState, SniffState, UnknownRunState,
    UnknownRunSub,
};
use crate::pure::worker::{
    TaskRangeStore, Worker, WorkerEnv, WorkerEvent, WorkerInit, WorkerRetryPolicy,
};
use crate::transport::header_praser::{DefaultHeaderStrategy, HeaderStrategy};

use super::closing::{
    build_running_checkpoint, enter_complete_sync, enter_drain_then_sync, enter_sync_then,
    verify_store_completed_or_fail,
};
use super::prepare::Body0Meta;
use super::{TaskState, cancel_multi_workers};

// ───────────────────────── 阶段 4A：未知长度单流（复用 StreamPump） ─────────────────────────

pub(super) fn start_unknown_length(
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
    let align_rem = first_align_remain(opened.start_offset, config.buffer_size) as u16;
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
        usize::from(pump.core.first_align_remain)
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

pub(super) fn handle_unknown_length(
    mut unk: Box<UnknownRunState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    // ClosingWriter 终结事件按值拆包，避免二次枚举匹配
    if let (
        UnknownRunSub::ClosingWriter {
            handle_id: expected,
            ..
        },
        Event::Write(WriteEvent::HandleClosed { handle_id, result }),
    ) = (&unk.sub, &event)
        && *expected == *handle_id
    {
        let result = result.clone();
        let UnknownRunState {
            strategy,
            opened,
            sub,
        } = *unk;
        if let UnknownRunSub::ClosingWriter {
            total_written,
            pending_err,
            ..
        } = sub
        {
            let outcome = match (pending_err, result) {
                (Some(err), _) => Err(err),
                (None, Err(io_err)) => Err(PureError::Io(io_err)),
                (None, Ok(())) => Ok(total_written),
            };
            return match outcome {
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
            };
        }
        return (
            TaskState::RunningUnknown(Box::new(UnknownRunState {
                strategy,
                opened,
                sub,
            })),
            false,
        );
    }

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
                pump.begin_push(chunk.id, chunk.len, false, out);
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
                    pump.meta.total_written =
                        pump.meta.total_written.saturating_add(u64::from(accepted));
                    issue_unknown_read(pump, config, ids, out);
                }
                Err(io_err) => {
                    unk.sub = unknown_enter_abort(pump, PureError::Io(io_err), out);
                }
            }
            (TaskState::RunningUnknown(unk), true)
        }
        (
            UnknownRunSub::Streaming(pump),
            Event::Write(WriteEvent::FlushedUpTo { handle_id, .. }),
        ) if pump.core.handle_id == handle_id => (TaskState::RunningUnknown(unk), true),
        (
            UnknownRunSub::ClosingWriter {
                handle_id: expected,
                ..
            },
            Event::Write(WriteEvent::FlushedUpTo { handle_id, .. }),
        ) if *expected == handle_id => (TaskState::RunningUnknown(unk), true),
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

pub(super) fn handle_running_single(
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

pub(super) fn handle_sniffing(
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
                        out.push(Effect::Hook(HookEffect::RecordNonFatalError(Box::new(err))));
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
                out.push(Effect::Hook(HookEffect::RecordNonFatalError(Box::new(err))));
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
        out.push(Effect::Hook(HookEffect::RecordNonFatalError(Box::new(
            PureError::from(header_err),
        ))));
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
                WorkerInit::Existing {
                    range_key: idx1,
                    start_pos: probe_start,
                    requested_len: probe_end - probe_start,
                    stream_id: done.response.stream_id,
                    version: done.response.version,
                    connection_close: done.response.connection_close,
                    retry_policy: WorkerRetryPolicy::ResetFromZero,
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

pub(super) fn start_holes_resume(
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
            WorkerInit::Existing {
                range_key: range_idx_0,
                start_pos: s0,
                requested_len: e0 - s0,
                stream_id: body0.stream_id,
                version: body0.http_version,
                connection_close: body0.connection_close,
                retry_policy: WorkerRetryPolicy::ResetFromZero,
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

pub(super) fn handle_running_multi(
    mut multi: Box<MultiRunState>,
    event: Event,
    config: &NormalizedConfig,
    ids: &mut IdGen,
    out: &mut Vec<Effect>,
) -> (TaskState, bool) {
    let Ok(worker_event) = WorkerEvent::try_from(event) else {
        return (TaskState::RunningMulti(multi), false);
    };

    // 稠密小数组单次匹配路由（命中后直接调用 handle_event_matched 避免二次匹配）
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
        multi.workers[idx].handle_event_matched(worker_event, &mut env, out)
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
        let mode = multi.store.mode();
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
