//! 统一的响应体流泵送状态机（[`StreamPump`]）。
//!
//! 将定长分段流（[`FixedMeta`]）与未知长度单流（[`UnknownMeta`]）的公共读取、背压推写入与
//! 看门狗读超时逻辑收敛至同一份零分配实现：
//! - 稳态 `Reading <-> PushingWrite` 切换仅原地改写 [`StreamCore::phase`]，不搬移外层结构体；
//! - `UnknownReadMode` 仅包含 `Chunked | Eof`，在类型层杜绝 `FixedRange` 落入未知长度分支；
//! - 看门狗读超时在 `Reading` 窗口内有活跃数据时按需续期、无活跃数据时超时、在 `PushingWrite`
//!   背压等待期间撤除定时器且不续期，彻底消除双份实现分叉。

use std::time::Duration;

use crate::pure::effect::{
    ChunkId, Effect, IdGen, NetEffect, StreamId, StreamReadMode, TimerEffect, TimerId, TimerKind,
    WriteEffect, WriteHandleId,
};
use crate::pure::range_table::RangeKey;
use crate::pure::worker::WorkerRetryPolicy;
use crate::transport::interface::HttpVersion;

/// 未知长度读取模式（排除 `FixedRange`，非法状态不可表示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownReadMode {
    /// HTTP/1.1 `Transfer-Encoding: chunked` 原地流式解码
    Chunked,
    /// 未知总长度读取直至 EOF / H2 `END_STREAM` / H3 `FIN`
    Eof,
}

impl UnknownReadMode {
    /// 映射为传输层读取模式。
    #[inline]
    pub const fn into_wire_mode(self) -> StreamReadMode {
        match self {
            Self::Chunked => StreamReadMode::Chunked,
            Self::Eof => StreamReadMode::Eof,
        }
    }

    /// 对应读超时错误的阶段描述。
    #[inline]
    pub const fn timeout_stage(self) -> &'static str {
        match self {
            Self::Chunked => "分块响应体读取",
            Self::Eof => "EOF 响应体读取",
        }
    }
}

/// 稳态泵送的轻量内部子态（切换时原地更新，不搬移 [`StreamCore`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PumpPhase {
    /// 正在等待网络层返回下一块数据（或 EOF / 错误）
    Reading,
    /// 正在等待集中写入端确认接收数据块（背压挂起窗口）
    PushingWrite {
        chunk_id: ChunkId,
        accepted: u64,
        /// 定长模式表示本块已覆盖到区间终点；未知长度模式恒为 `false`
        finish_after_accept: bool,
    },
}

/// 看门狗读超时定时器触发后的纯判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerTickResult {
    /// `timer_id` 不匹配当前流的看门狗定时器
    Ignored,
    /// 已在原地处理（`Reading` 有活跃数据并已续期，或 `PushingWrite` 背压期撤除定时器）
    Handled,
    /// `Reading` 窗口内无活跃数据，判定读超时
    TimedOut,
}

/// 所有流式读取共用的热字段（字段按对齐降序排列，紧凑无冗余）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCore {
    pub stream_id: StreamId,
    pub handle_id: WriteHandleId,
    pub read_timer: Option<TimerId>,
    /// 起始偏移非 4KB 对齐时首块还需补齐的字节数（恒 `< 4096`）
    pub first_align_remain: u32,
    /// 当前读超时窗口内是否收到过有效数据块
    pub read_activity: bool,
    pub phase: PumpPhase,
}

/// 泛型响应体流泵送状态机（稳态零堆分配、原地翻转 [`PumpPhase`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPump<M> {
    pub core: StreamCore,
    pub meta: M,
}

/// 未知长度流的元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownMeta {
    pub mode: UnknownReadMode,
    pub total_written: u64,
}

/// 定长 Range 流的元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedMeta {
    pub range_key: RangeKey,
    pub start_pos: u64,
    pub requested_len: u64,
    pub wire_body_bytes: u64,
    pub committed_bytes: u64,
    pub advanced_bytes: u64,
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

impl<M> StreamPump<M> {
    /// 构造一个新的流泵送状态机（初始相位为 [`PumpPhase::Reading`]，尚未发出首读与定时器）。
    pub const fn new(
        stream_id: StreamId,
        handle_id: WriteHandleId,
        first_align_remain: u32,
        meta: M,
    ) -> Self {
        Self {
            core: StreamCore {
                stream_id,
                handle_id,
                read_timer: None,
                first_align_remain,
                read_activity: false,
                phase: PumpPhase::Reading,
            },
            meta,
        }
    }

    /// 是否正处于等待网络数据块的状态。
    #[inline]
    pub const fn is_reading(&self) -> bool {
        matches!(self.core.phase, PumpPhase::Reading)
    }

    /// 判断流事件是否匹配当前 `Reading` 态流句柄。
    #[inline]
    pub const fn matches_stream(&self, stream_id: StreamId) -> bool {
        matches!(self.core.phase, PumpPhase::Reading) && self.core.stream_id.0 == stream_id.0
    }

    /// 判断 `ChunkAccepted` 事件是否匹配当前 `PushingWrite` 态。
    #[inline]
    pub const fn matches_chunk_accepted(&self, handle_id: WriteHandleId, chunk_id: ChunkId) -> bool {
        if self.core.handle_id.0 != handle_id.0 {
            return false;
        }
        matches!(
            self.core.phase,
            PumpPhase::PushingWrite { chunk_id: expected, .. } if expected.0 == chunk_id.0
        )
    }

    /// 判断定时器事件是否匹配当前看门狗读超时定时器。
    #[inline]
    pub const fn matches_timer(&self, timer_id: TimerId) -> bool {
        matches!(self.core.read_timer, Some(expected) if expected.0 == timer_id.0)
    }

    /// 若尚未启动看门狗读超时定时器且配置了 `timeout`，则启动一次。
    pub fn arm_read_timer_if_needed(
        &mut self,
        timeout: Option<Duration>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) {
        if self.core.read_timer.is_none()
            && let Some(dur) = timeout
        {
            let tid = ids.next_timer();
            out.push(Effect::Timer(TimerEffect::Start {
                timer_id: tid,
                duration: dur,
                kind: TimerKind::ReadTimeout(self.core.stream_id),
            }));
            self.core.read_timer = Some(tid);
            self.core.read_activity = false;
        }
    }

    /// 取消并清除当前看门狗读超时定时器（若有）。
    pub fn disarm_read_timer(&mut self, out: &mut Vec<Effect>) {
        if let Some(tid) = self.core.read_timer.take() {
            out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
        }
    }

    /// 唯一一处写 `PumpPhase::Reading` + 发射 `ReadChunk` + 按需启动看门狗读定时器。
    pub fn begin_read(
        &mut self,
        want: usize,
        is_exact_tail: bool,
        wire_mode: StreamReadMode,
        timeout: Option<Duration>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) {
        self.core.phase = PumpPhase::Reading;
        out.push(Effect::Net(NetEffect::ReadChunk {
            stream_id: self.core.stream_id,
            max_bytes: want,
            is_exact_tail,
            mode: wire_mode,
        }));
        self.arm_read_timer_if_needed(timeout, ids, out);
    }

    /// 原地切入 `PumpPhase::PushingWrite` 并发射 `PushChunk`。
    pub fn begin_push(
        &mut self,
        chunk_id: ChunkId,
        accepted: u64,
        finish_after_accept: bool,
        out: &mut Vec<Effect>,
    ) {
        self.core.phase = PumpPhase::PushingWrite {
            chunk_id,
            accepted,
            finish_after_accept,
        };
        out.push(Effect::Write(WriteEffect::PushChunk {
            handle_id: self.core.handle_id,
            chunk_id,
            accept_len: accepted as usize,
        }));
    }

    /// 在块被集中写入端确认接收后扣减首块对齐剩余字节数。
    #[inline]
    pub fn consume_first_align(&mut self, accepted: u64) {
        if self.core.first_align_remain > 0 {
            let sub = u32::try_from(accepted).unwrap_or(u32::MAX);
            self.core.first_align_remain = self.core.first_align_remain.saturating_sub(sub);
        }
    }

    /// 统一处理看门狗读超时定时器触发：
    /// - `Reading` + `read_activity` => 重置活跃标志并按需续期，返回 [`TimerTickResult::Handled`]；
    /// - `Reading` + `!read_activity` => 返回 [`TimerTickResult::TimedOut`]；
    /// - `PushingWrite` => 撤除定时器且不续期（背压解除切回 `begin_read` 时再重启），返回 [`TimerTickResult::Handled`]。
    pub fn on_read_timer(
        &mut self,
        timer_id: TimerId,
        timeout: Option<Duration>,
        ids: &mut IdGen,
        out: &mut Vec<Effect>,
    ) -> TimerTickResult {
        if self.core.read_timer != Some(timer_id) {
            return TimerTickResult::Ignored;
        }
        self.core.read_timer = None;

        match self.core.phase {
            PumpPhase::Reading => {
                if self.core.read_activity {
                    self.core.read_activity = false;
                    self.arm_read_timer_if_needed(timeout, ids, out);
                    TimerTickResult::Handled
                } else {
                    TimerTickResult::TimedOut
                }
            }
            PumpPhase::PushingWrite { .. } => {
                self.core.read_activity = false;
                TimerTickResult::Handled
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_pump_watchdog_renews_on_activity_times_out_on_stall_and_stops_on_backpressure() {
        let mut ids = IdGen::new();
        let mut out = Vec::new();
        let timeout = Some(Duration::from_secs(5));
        let mut pump = StreamPump::new(
            StreamId(1),
            WriteHandleId(1),
            100,
            UnknownMeta {
                mode: UnknownReadMode::Eof,
                total_written: 0,
            },
        );

        // 1. begin_read 启动首个看门狗
        pump.begin_read(100, false, StreamReadMode::Eof, timeout, &mut ids, &mut out);
        let t1 = pump.core.read_timer.expect("timer armed");
        assert!(pump.is_reading());

        // 2. 收到数据并原地切到 PushingWrite -> 触发定时器时撤除且不续期
        pump.core.read_activity = true;
        pump.begin_push(ChunkId(1), 100, false, &mut out);
        out.clear();
        assert_eq!(
            pump.on_read_timer(t1, timeout, &mut ids, &mut out),
            TimerTickResult::Handled
        );
        assert_eq!(pump.core.read_timer, None);
        assert!(out.is_empty(), "背压期间不得重启读定时器");

        // 3. 背压解除回到 begin_read -> 启动新看门狗 t2
        pump.consume_first_align(100);
        assert_eq!(pump.core.first_align_remain, 0);
        pump.begin_read(4096, false, StreamReadMode::Eof, timeout, &mut ids, &mut out);
        let t2 = pump.core.read_timer.expect("re-armed after backpressure");
        assert_ne!(t1, t2);

        // 4. Reading 期间有活跃数据 -> 续期为 t3
        pump.core.read_activity = true;
        out.clear();
        assert_eq!(
            pump.on_read_timer(t2, timeout, &mut ids, &mut out),
            TimerTickResult::Handled
        );
        let t3 = pump.core.read_timer.expect("renewed on activity");
        assert_ne!(t2, t3);

        // 5. Reading 期间无活跃数据 -> 判定超时
        out.clear();
        assert_eq!(
            pump.on_read_timer(t3, timeout, &mut ids, &mut out),
            TimerTickResult::TimedOut
        );
        assert_eq!(pump.core.read_timer, None);
    }
}
