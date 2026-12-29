//! 纯 Sans-I/O 下载引擎内核（纯函数 + 扁平状态枚举 + 统一效应建模）。
//!
//! 本模块将 `dtool` 完整下载引擎的核心业务与状态机迁移至零 I/O、零 `compio`、零 `async`、
//! 零 `UnsafeCell`、零 `Rc` 的纯架构中，便于独立验证、确定性内存仿真测试及后续平滑接入任意异步运行时：
//!
//! - [`error`]：可克隆可比较的纯值错误（[`PureError`] / [`PureTaskFailure`] / [`TimeoutStage`]），与旧错误体系提供保留重试分类语义的映射；
//! - [`effect`]：强类型统一效应（[`Effect`]：`Fs`/`Net`/`Write`/`Timer`/`Hook`，冷路径装箱守卫 `<= 64B`）、扁平化响应头（[`ResponseHeadEvent`]）与外部完成事件（[`Event`]）；
//! - [`config`]：配置规范化与目标输出路径枚举（[`PureDownloadConfig`] / [`NormalizedConfig`] / [`OutputTarget`]）；
//! - [`schedule`]：4KB 对齐与分段边界规划纯函数（[`plan_aligned_segments`] / [`plan_post_sniff_cutoff`]）；
//! - [`range_table`]：带代数校验防 ABA 的活跃区间表（[`RangeTable`] / [`RangeKey`] / [`AdvanceOutcome`]）；
//! - [`resume`]：`.dtool.part` 路径、工作路径模式（[`WorkPathMode`]）、断点区间合并、续传最小长度与安全断点构造纯函数；
//! - [`retry`]：错误致命/可重试分类与上限防惊群指数退避纯函数；
//! - [`redirect`]：Sans-I/O 跨协议多跳重定向、1xx 跳过与跨域敏感头剥离状态机（[`RedirectMachine`]）；
//! - [`stream_pump`]：定长流与未知长度流共用的纯底层稳态读取/背压/看门狗泵送状态机（[`StreamPump`]）；
//! - [`writer`]：集中写入句柄扁平状态机（[`WriteHandle`] / [`HandleState`]）与软上限背压/Direct I/O 调度器（[`WriterScheduler`]）；
//! - [`worker`]：单分段工作协程扁平状态机（[`Worker`] / [`WorkerState`] / [`FixedMeta`]）；
//! - [`task_flow`]：下载任务生命周期独占阶段载荷与统一收尾枚举（[`EnginePhase`] / [`ClosingFileState`] / [`CloseThen`] / [`CompleteMeta`]）；
//! - [`engine`]：统一 Sans-I/O 单任务引擎门面（[`DownloadEngine`]）。

pub mod config;
pub mod effect;
pub mod engine;
pub mod error;
pub mod range_table;
pub mod redirect;
pub mod resume;
pub mod retry;
pub mod schedule;
pub mod stream_pump;
pub mod task_flow;
pub mod worker;
pub mod writer;

#[cfg(test)]
mod sim_tests;

pub use config::{NormalizedConfig, OutputTarget, PureDownloadConfig};
pub use effect::{
    BatchId, ChunkId, ChunkMeta, Effect, Event, FileId, FsEffect, FsEvent, HeaderBufOverflow,
    HeaderSlice, HookEffect, HopOptions, IdGen, NetEffect, NetEvent, OpId, OpenedFile,
    RenameFileEffect, RequestId, ResponseHeadEvent, SendHopRequest, StoreCookiesEffect, StreamId,
    StreamReadMode, TimerEffect, TimerEvent, TimerId, TimerKind, WireTail, WorkerId, WriteEffect,
    WriteEvent, WriteHandleId,
};
pub use engine::{DownloadEngine, EnginePhase};
pub use error::{
    PureError, PureIoError, PureTaskFailure, PureTaskInitedError, PureTaskUninitedError,
    PureTransportError, RedirectError, TimeoutStage,
};
pub use range_table::{AdvanceOutcome, RangeKey, RangeTable, SliceRange, SplitResult};
pub use redirect::{
    RedirectCompleted, RedirectMachine, RedirectStep, extract_set_cookies, is_same_origin,
    resolve_location, uri_host_and_port,
};
pub use resume::{
    ResumeTargetProbe, WorkPathMode, build_failure_checkpoint, collect_unfinished_ranges,
    is_local_resume_file_valid, is_sorted_disjoint_ranges, part_file_path,
    required_resume_file_len, resolve_output_path, resolve_working_path,
};
pub use retry::{ErrorClass, MAX_RETRY_BACKOFF, classify_error, compute_retry_backoff};
pub use schedule::{
    ALIGN, align_down_4k_u64, align_up_4k_u64, align_up_4k_usize, first_align_remain,
    plan_aligned_segments, plan_post_sniff_cutoff,
};
pub use stream_pump::{PumpPhase, StreamCore, StreamPump, TimerTickResult, UnknownMeta, UnknownReadMode};
pub use task_flow::{
    CloseThen, ClosingFileState, ClosingFileStep, CompleteMeta, HandshakeState, LocalCheckState,
    LocalCheckStep, LocalResumeProbe, MultiRunState, OpenedInfo, PrepareMode, PrepareState,
    PrepareStep, SingleRunState, SniffState, UnknownRunState, UnknownRunSub, UnvalidatedState,
};
pub use worker::{
    BackoffState, CloseDisposition, ClosingState, DialState, FixedMeta, TaskRangeStore, Worker,
    WorkerEnv, WorkerEvent, WorkerInit, WorkerRetryPolicy, WorkerState,
};
pub use writer::{
    HandleState, MAX_DIRECT_GATHER_BYTES, MAX_IOV_BUFFERS_PER_BATCH, PlannedWriteBatch,
    PushOutcome, QueuedChunk, WriteHandle, WriterBridge, WriterEffect, WriterIoEffect,
    WriterScheduler, is_batch_direct_io_eligible, is_chunk_direct_io_eligible,
    is_direct_io_fallback_error, split_write_batches,
};
