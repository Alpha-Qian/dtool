//! 统一 Sans-I/O 下载引擎门面（[`DownloadEngine`]）。
//!
//! 将 [`TaskFlow<S>`] 的全部编译期类型状态收敛为单一可步进状态机：
//! - 通过 [`DownloadEngine::new`] 创建任务；
//! - 调用 [`DownloadEngine::start`] 校验并生成首批 [`Effect`]；
//! - 在外部运行时主循环中不断消费 [`DownloadEngine::poll_effect`] / [`DownloadEngine::drain_effects`]，
//!   并将执行结果通过 [`DownloadEngine::handle_event`] 喂回引擎；
//! - 到达终态后通过 [`DownloadEngine::into_outcome`] 零拷贝提取 `Result<DownloadReport, PureTaskFailure>`。

use std::collections::VecDeque;

use crate::download::result::DownloadReport;
use crate::pure::config::{OutputTarget, PureDownloadConfig};
use crate::pure::effect::{
    Effect, Event, IdGen, NetEffect, NetEvent, TimerEvent, WriteEffect, WriteEvent,
};
use crate::pure::error::{PureTaskFailure, PureTaskUninitedError};
use crate::pure::task_flow::{
    Completed, Failed, Failing, FailingNext, FinalizeNext, Finalizing, HandshakeNext, Handshaking,
    LocalCheckNext, LocalFileCheck, MultiNext, PrepareNext, PreparingFile, RunningMulti,
    RunningSingle, RunningUnknownLength, SingleNext, SniffNext, Sniffing, TaskFlow,
    UnknownLengthNext, Unvalidated, ValidatedNext,
};
use crate::transport::header_praser::PackedTaskMeta;

/// 引擎当前所处宏观阶段的可观测只读标签（便于调试、日志与测试断言）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnginePhase {
    Unvalidated,
    LocalFileCheck,
    Handshaking,
    PreparingFile,
    RunningUnknownLength,
    RunningSingle,
    Sniffing,
    RunningMulti,
    Finalizing,
    Failing,
    Completed,
    Failed,
}

#[derive(Debug, Clone)]
enum PhaseState {
    Unvalidated(TaskFlow<Unvalidated>),
    LocalFileCheck(TaskFlow<LocalFileCheck>),
    Handshaking(TaskFlow<Handshaking>),
    PreparingFile(TaskFlow<PreparingFile>),
    RunningUnknownLength(TaskFlow<RunningUnknownLength>),
    RunningSingle(TaskFlow<RunningSingle>),
    Sniffing(TaskFlow<Sniffing>),
    RunningMulti(TaskFlow<RunningMulti>),
    Finalizing(TaskFlow<Finalizing>),
    Failing(TaskFlow<Failing>),
    Completed(TaskFlow<Completed>),
    Failed(TaskFlow<Failed>),
    /// 内部瞬时占位态（仅在 `std::mem::replace` 推进状态转换期间短暂存在，绝不对外暴露）
    Transitioning,
}

/// 统一 Sans-I/O 单任务下载状态机。
#[derive(Debug, Clone)]
pub struct DownloadEngine {
    phase: PhaseState,
    ids: IdGen,
    outbox: VecDeque<Effect>,
}

impl DownloadEngine {
    /// 创建一个新的未启动下载引擎实例。
    pub fn new(
        config: PureDownloadConfig,
        packed: PackedTaskMeta,
        output: OutputTarget,
    ) -> Self {
        Self {
            phase: PhaseState::Unvalidated(TaskFlow::create(config, packed, output)),
            ids: IdGen::new(),
            outbox: VecDeque::new(),
        }
    }

    /// 查看引擎当前所处的宏观阶段。
    pub fn phase(&self) -> EnginePhase {
        match &self.phase {
            PhaseState::Unvalidated(_) => EnginePhase::Unvalidated,
            PhaseState::LocalFileCheck(_) => EnginePhase::LocalFileCheck,
            PhaseState::Handshaking(_) => EnginePhase::Handshaking,
            PhaseState::PreparingFile(_) => EnginePhase::PreparingFile,
            PhaseState::RunningUnknownLength(_) => EnginePhase::RunningUnknownLength,
            PhaseState::RunningSingle(_) => EnginePhase::RunningSingle,
            PhaseState::Sniffing(_) => EnginePhase::Sniffing,
            PhaseState::RunningMulti(_) => EnginePhase::RunningMulti,
            PhaseState::Finalizing(_) => EnginePhase::Finalizing,
            PhaseState::Failing(_) => EnginePhase::Failing,
            PhaseState::Completed(_) => EnginePhase::Completed,
            PhaseState::Failed(_) => EnginePhase::Failed,
            PhaseState::Transitioning => unreachable!("Transitioning 态不可对外可见"),
        }
    }

    /// 引擎是否已进入终态（`Completed` 或 `Failed`）。
    #[inline]
    pub fn is_terminal(&self) -> bool {
        matches!(self.phase, PhaseState::Completed(_) | PhaseState::Failed(_))
    }

    /// 待外部运行时执行的排队效应数量。
    #[inline]
    pub fn pending_effects(&self) -> usize {
        self.outbox.len()
    }

    /// 取出队列中下一条待执行的副作用。
    #[inline]
    pub fn poll_effect(&mut self) -> Option<Effect> {
        self.outbox.pop_front()
    }

    /// 一次性取出当前积压的全部副作用。
    pub fn drain_effects(&mut self) -> Vec<Effect> {
        self.outbox.drain(..).collect()
    }

    /// 启动下载引擎（仅在 `Unvalidated` 态有效），返回首批生成的副作用。
    pub fn start(&mut self) -> Vec<Effect> {
        let mut emitted = Vec::new();
        let current = std::mem::replace(&mut self.phase, PhaseState::Transitioning);
        self.phase = match current {
            PhaseState::Unvalidated(flow) => match flow.validate() {
                Ok(validated) => match validated.begin(&mut self.ids, &mut emitted) {
                    ValidatedNext::LocalCheck(s) => PhaseState::LocalFileCheck(s),
                    ValidatedNext::Handshaking(s) => PhaseState::Handshaking(s),
                },
                Err(err) => PhaseState::Failed(TaskFlow::new(Failed {
                    failure: PureTaskFailure::Uninited(PureTaskUninitedError { source: err.source }),
                })),
            },
            other => other,
        };
        self.outbox.extend(emitted.iter().cloned());
        emitted
    }

    /// 向引擎喂入一条外部完成事件，同步推进状态机并返回本步新产生的副作用（同时追加进 `outbox`）。
    pub fn handle_event(&mut self, event: Event) -> Vec<Effect> {
        let mut emitted = Vec::new();
        let current = std::mem::replace(&mut self.phase, PhaseState::Transitioning);
        self.phase = self.advance(current, event, &mut emitted);
        self.outbox.extend(emitted.iter().cloned());
        emitted
    }

    /// 在到达终态后消费引擎并提取最终结果；若尚未到达终态则返回 `Err(self)`。
    pub fn into_outcome(self) -> Result<Result<DownloadReport, PureTaskFailure>, Self> {
        match self.phase {
            PhaseState::Completed(c) => Ok(Ok(c.into_report())),
            PhaseState::Failed(f) => Ok(Err(f.into_failure())),
            _ => Err(self),
        }
    }

    fn advance(&mut self, current: PhaseState, event: Event, out: &mut Vec<Effect>) -> PhaseState {
        // 统一处理外部取消事件
        if matches!(event, Event::Cancel) {
            return match current {
                PhaseState::Unvalidated(_) => PhaseState::Failed(TaskFlow::new(Failed {
                    failure: PureTaskFailure::Uninited(PureTaskUninitedError::from(
                        crate::pure::error::PureError::TaskCancelled,
                    )),
                })),
                PhaseState::LocalFileCheck(s) => PhaseState::Failed(s.cancel(out)),
                PhaseState::Handshaking(s) => PhaseState::Failed(s.cancel(out)),
                PhaseState::PreparingFile(s) => PhaseState::Failed(s.cancel(&mut self.ids, out)),
                PhaseState::RunningUnknownLength(s) => {
                    PhaseState::Failing(s.cancel(&mut self.ids, out))
                }
                PhaseState::RunningSingle(s) => PhaseState::Failing(s.cancel(&mut self.ids, out)),
                PhaseState::Sniffing(s) => PhaseState::Failing(s.cancel(&mut self.ids, out)),
                PhaseState::RunningMulti(s) => PhaseState::Failing(s.cancel(&mut self.ids, out)),
                other @ (PhaseState::Finalizing(_)
                | PhaseState::Failing(_)
                | PhaseState::Completed(_)
                | PhaseState::Failed(_)) => other,
                PhaseState::Transitioning => unreachable!(),
            };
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

        let mut consumed = false;
        let next = match current {
            PhaseState::Unvalidated(s) => PhaseState::Unvalidated(s),
            PhaseState::LocalFileCheck(s) => match event {
                Event::Fs(crate::pure::effect::FsEvent::StatResult { op_id, file_size }) => {
                    consumed = true;
                    match s.on_stat(op_id, file_size, &mut self.ids, out) {
                        LocalCheckNext::StillChecking(st) => PhaseState::LocalFileCheck(st),
                        LocalCheckNext::Handshaking(hs) => PhaseState::Handshaking(hs),
                    }
                }
                _ => PhaseState::LocalFileCheck(s),
            },
            PhaseState::Handshaking(s) => match event {
                Event::Net(NetEvent::HopResponse { req_id, result }) => {
                    consumed = s.state.redirect.active_req() == req_id;
                    match s.on_hop_response(req_id, result, &mut self.ids, out) {
                        HandshakeNext::StillHandshaking(hs) => PhaseState::Handshaking(hs),
                        HandshakeNext::PreparingFile(prep) => PhaseState::PreparingFile(prep),
                        HandshakeNext::Failed(f) => PhaseState::Failed(f),
                    }
                }
                Event::Timer(TimerEvent::Fired { timer_id }) => {
                    consumed = true;
                    match s.on_timer_fired(timer_id, out) {
                        HandshakeNext::StillHandshaking(hs) => PhaseState::Handshaking(hs),
                        HandshakeNext::PreparingFile(prep) => PhaseState::PreparingFile(prep),
                        HandshakeNext::Failed(f) => PhaseState::Failed(f),
                    }
                }
                _ => PhaseState::Handshaking(s),
            },
            PhaseState::PreparingFile(s) => match event {
                Event::Fs(fs_ev) => {
                    consumed = true;
                    match s.on_fs_event(fs_ev, &mut self.ids, out) {
                        PrepareNext::StillPreparing(p) => PhaseState::PreparingFile(p),
                        PrepareNext::FastFinalizing(f) => PhaseState::Finalizing(f),
                        PrepareNext::UnknownLength(u) => PhaseState::RunningUnknownLength(u),
                        PrepareNext::SingleFixed(sg) => PhaseState::RunningSingle(sg),
                        PrepareNext::Sniffing(sn) => PhaseState::Sniffing(sn),
                        PrepareNext::MultiSegment(m) => PhaseState::RunningMulti(m),
                        PrepareNext::Failed(f) => PhaseState::Failed(f),
                    }
                }
                _ => PhaseState::PreparingFile(s),
            },
            PhaseState::RunningUnknownLength(s) => {
                let next = match event {
                    Event::Net(net_ev) => {
                        if let NetEvent::StreamChunk { stream_id, .. } = &net_ev
                            && *stream_id == s.state.stream_id
                            && matches!(
                                s.state.sub,
                                crate::pure::task_flow::UnknownStreamSubState::Reading { .. }
                            )
                        {
                            consumed = true;
                        }
                        s.on_net_event(net_ev, out)
                    }
                    Event::Write(WriteEvent::ChunkAccepted {
                        handle_id,
                        chunk_id,
                        result,
                    }) => {
                        consumed = true;
                        s.on_write_event(
                            handle_id,
                            Some((chunk_id, result)),
                            None,
                            &mut self.ids,
                            out,
                        )
                    }
                    Event::Write(WriteEvent::HandleClosed { handle_id, result }) => {
                        consumed = true;
                        s.on_write_event(handle_id, None, Some(result), &mut self.ids, out)
                    }
                    Event::Timer(TimerEvent::Fired { timer_id }) => {
                        consumed = true;
                        s.on_timer_fired(timer_id, out)
                    }
                    Event::Fs(_) | Event::Cancel => UnknownLengthNext::Running(s),
                };
                match next {
                    UnknownLengthNext::Running(u) => PhaseState::RunningUnknownLength(u),
                    UnknownLengthNext::Finalizing(f) => PhaseState::Finalizing(f),
                    UnknownLengthNext::Failing(fl) => PhaseState::Failing(fl),
                }
            }
            PhaseState::RunningSingle(s) => {
                let next = match event {
                    Event::Net(NetEvent::HopResponse { req_id, result }) => s.step_worker(
                        |w, env, o| {
                            let (nw, did) = w.on_hop_response(req_id, result, env, o);
                            consumed = did;
                            (nw, did)
                        },
                        &mut self.ids,
                        out,
                    ),
                    Event::Net(NetEvent::StreamChunk { stream_id, chunk }) => s.step_worker(
                        |w, env, o| {
                            let (nw, did) = w.on_stream_chunk(stream_id, chunk, env, o);
                            consumed = did;
                            (nw, did)
                        },
                        &mut self.ids,
                        out,
                    ),
                    Event::Net(NetEvent::StreamEof {
                        stream_id,
                        has_trailing_bytes,
                    }) => s.step_worker(
                        |w, env, o| w.on_stream_eof(stream_id, has_trailing_bytes, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Net(NetEvent::StreamError { stream_id, error }) => s.step_worker(
                        |w, env, o| w.on_stream_error(stream_id, error, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Write(WriteEvent::ChunkAccepted {
                        handle_id,
                        chunk_id,
                        result,
                    }) => s.step_worker(
                        |w, env, o| w.on_chunk_accepted(handle_id, chunk_id, result, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Write(WriteEvent::HandleClosed { handle_id, result }) => s.step_worker(
                        |w, env, o| w.on_handle_closed(handle_id, result, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Timer(TimerEvent::Fired { timer_id }) => s.step_worker(
                        |w, env, o| w.on_timer_fired(timer_id, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Fs(_) | Event::Cancel => SingleNext::Running(s),
                };
                match next {
                    SingleNext::Running(sg) => PhaseState::RunningSingle(sg),
                    SingleNext::Finalizing(f) => PhaseState::Finalizing(f),
                    SingleNext::Failing(fl) => PhaseState::Failing(fl),
                }
            }
            PhaseState::Sniffing(s) => {
                let next = match event {
                    Event::Net(NetEvent::HopResponse { req_id, result }) => {
                        consumed = s.state.sniffer.active_req() == req_id;
                        s.on_hop_response(req_id, result, &mut self.ids, out)
                    }
                    Event::Net(NetEvent::StreamChunk { stream_id, chunk }) => s.step_worker0(
                        |w, env, o| {
                            let (nw, did) = w.on_stream_chunk(stream_id, chunk, env, o);
                            consumed = did;
                            (nw, did)
                        },
                        &mut self.ids,
                        out,
                    ),
                    Event::Net(NetEvent::StreamEof {
                        stream_id,
                        has_trailing_bytes,
                    }) => s.step_worker0(
                        |w, env, o| w.on_stream_eof(stream_id, has_trailing_bytes, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Net(NetEvent::StreamError { stream_id, error }) => s.step_worker0(
                        |w, env, o| w.on_stream_error(stream_id, error, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Write(WriteEvent::ChunkAccepted {
                        handle_id,
                        chunk_id,
                        result,
                    }) => s.step_worker0(
                        |w, env, o| w.on_chunk_accepted(handle_id, chunk_id, result, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Write(WriteEvent::HandleClosed { handle_id, result }) => s.step_worker0(
                        |w, env, o| w.on_handle_closed(handle_id, result, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Timer(TimerEvent::Fired { timer_id }) => {
                        s.on_timer_fired(timer_id, &mut self.ids, out)
                    }
                    Event::Fs(_) | Event::Cancel => SniffNext::StillSniffing(s),
                };
                match next {
                    SniffNext::StillSniffing(sn) => PhaseState::Sniffing(sn),
                    SniffNext::FallbackSingle(sg) => PhaseState::RunningSingle(sg),
                    SniffNext::UpgradedMulti(m) => PhaseState::RunningMulti(m),
                    SniffNext::Finalizing(f) => PhaseState::Finalizing(f),
                    SniffNext::Failing(fl) => PhaseState::Failing(fl),
                }
            }
            PhaseState::RunningMulti(s) => {
                let next = match event {
                    Event::Net(NetEvent::HopResponse { req_id, result }) => {
                        let mut res_opt = Some(result);
                        s.route_to_workers(
                            |w, env, o| {
                                if let crate::pure::worker::WorkerMachine::Dialing(ref d) = w
                                    && d.state.redirect.active_req() == req_id
                                {
                                    let r = res_opt.take().expect("唯一匹配 req_id");
                                    let (nw, did) = w.on_hop_response(req_id, r, env, o);
                                    consumed = did;
                                    (nw, did)
                                } else {
                                    (w, false)
                                }
                            },
                            &mut self.ids,
                            out,
                        )
                    }
                    Event::Net(NetEvent::StreamChunk { stream_id, chunk }) => s.route_to_workers(
                        |w, env, o| {
                            let (nw, did) = w.on_stream_chunk(stream_id, chunk, env, o);
                            if did {
                                consumed = true;
                            }
                            (nw, did)
                        },
                        &mut self.ids,
                        out,
                    ),
                    Event::Net(NetEvent::StreamEof {
                        stream_id,
                        has_trailing_bytes,
                    }) => s.route_to_workers(
                        |w, env, o| w.on_stream_eof(stream_id, has_trailing_bytes, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Net(NetEvent::StreamError { stream_id, error }) => {
                        let mut err_opt = Some(error);
                        s.route_to_workers(
                            |w, env, o| {
                                if let crate::pure::worker::WorkerMachine::Reading(ref r) = w
                                    && r.state.ctx.stream_id == stream_id
                                {
                                    let e = err_opt.take().expect("唯一匹配 stream_id");
                                    w.on_stream_error(stream_id, e, env, o)
                                } else {
                                    (w, false)
                                }
                            },
                            &mut self.ids,
                            out,
                        )
                    }
                    Event::Write(WriteEvent::ChunkAccepted {
                        handle_id,
                        chunk_id,
                        result,
                    }) => {
                        let mut res_opt = Some(result);
                        s.route_to_workers(
                            |w, env, o| {
                                if let crate::pure::worker::WorkerMachine::PushingWrite(ref p) = w
                                    && p.state.ctx.handle_id == handle_id
                                    && p.state.pending_chunk == chunk_id
                                {
                                    let r = res_opt.take().expect("唯一匹配 handle_id");
                                    w.on_chunk_accepted(handle_id, chunk_id, r, env, o)
                                } else {
                                    (w, false)
                                }
                            },
                            &mut self.ids,
                            out,
                        )
                    }
                    Event::Write(WriteEvent::HandleClosed { handle_id, result }) => {
                        let mut res_opt = Some(result);
                        s.route_to_workers(
                            |w, env, o| {
                                if let crate::pure::worker::WorkerMachine::ClosingWriter(ref c) = w
                                    && c.state.handle_id == handle_id
                                {
                                    let r = res_opt.take().expect("唯一匹配 handle_id");
                                    w.on_handle_closed(handle_id, r, env, o)
                                } else {
                                    (w, false)
                                }
                            },
                            &mut self.ids,
                            out,
                        )
                    }
                    Event::Timer(TimerEvent::Fired { timer_id }) => s.route_to_workers(
                        |w, env, o| w.on_timer_fired(timer_id, env, o),
                        &mut self.ids,
                        out,
                    ),
                    Event::Fs(_) | Event::Cancel => MultiNext::Running(s),
                };
                match next {
                    MultiNext::Running(m) => PhaseState::RunningMulti(m),
                    MultiNext::Finalizing(f) => PhaseState::Finalizing(f),
                    MultiNext::Failing(fl) => PhaseState::Failing(fl),
                }
            }
            PhaseState::Finalizing(s) => match event {
                Event::Fs(fs_ev) => {
                    consumed = true;
                    match s.on_fs_event(fs_ev, &mut self.ids, out) {
                        FinalizeNext::StillFinalizing(f) => PhaseState::Finalizing(f),
                        FinalizeNext::Completed(c) => PhaseState::Completed(c),
                        FinalizeNext::Failed(fl) => PhaseState::Failed(fl),
                    }
                }
                _ => PhaseState::Finalizing(s),
            },
            PhaseState::Failing(s) => match event {
                Event::Fs(fs_ev) => {
                    consumed = true;
                    match s.on_fs_event(fs_ev, &mut self.ids, out) {
                        FailingNext::StillFailing(fl) => PhaseState::Failing(fl),
                        FailingNext::Failed(f) => PhaseState::Failed(f),
                    }
                }
                _ => PhaseState::Failing(s),
            },
            PhaseState::Completed(c) => PhaseState::Completed(c),
            PhaseState::Failed(f) => PhaseState::Failed(f),
            PhaseState::Transitioning => unreachable!(),
        };

        // 零泄漏防线：取消、收尾或竞态下到达的未消费数据块/响应流必须立即归还内存池或丢弃
        if !consumed {
            if let Some(chunk_id) = stray_chunk {
                out.push(Effect::Write(WriteEffect::RecycleChunk { chunk_id }));
            }
            if let Some(stream_id) = stray_stream {
                out.push(Effect::Net(NetEffect::DiscardStream { stream_id }));
            }
        }

        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_engine_stack_size_stays_compact() {
        let sz = std::mem::size_of::<DownloadEngine>();
        assert!(
            sz <= 256,
            "DownloadEngine 栈体积过大 ({sz} B)，应通过 TaskFlow<Box<S>> 保持紧凑"
        );
    }
}
