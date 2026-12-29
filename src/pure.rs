//! 纯 Sans-I/O 下载引擎内核（纯函数 + 编译期类型状态 + 统一效应建模）。
//!
//! 本模块将 `dtool` 完整下载引擎的核心业务与状态机迁移至零 I/O、零 `compio`、零 `async`、
//! 零 `UnsafeCell`、零 `Rc` 的纯架构中，便于独立验证、确定性内存仿真测试及后续平滑接入任意异步运行时：
//!
//! - [`error`]：可克隆可比较的纯值错误（[`PureError`] / [`PureTaskFailure`]）及与旧错误体系的无损互转；
//! - [`effect`]：强类型统一效应（[`Effect`]：`Fs`/`Net`/`Write`/`Timer`/`Hook`）与外部完成事件（[`Event`]）；
//! - [`config`]：配置规范化与目标输出路径枚举（[`PureDownloadConfig`] / [`OutputTarget`]）；
//! - [`schedule`]：4KB 对齐与分段边界规划纯函数（[`plan_aligned_segments`] / [`plan_post_sniff_cutoff`]）；
//! - [`range_table`]：带代数校验防 ABA 的活跃区间表（[`RangeTable`] / [`RangeKey`]）；
//! - [`resume`]：`.dtool.part` 路径、断点区间合并、续传最小长度与安全断点构造纯函数；
//! - [`retry`]：错误致命/可重试分类与指数退避纯函数；
//! - [`redirect`]：Sans-I/O 跨协议多跳重定向与跨域敏感头剥离状态机（[`RedirectMachine`]）；
//! - [`writer`]：集中写入句柄编译期类型状态（[`WriterHandleFlow`]）与软上限背压/Direct I/O 调度器（[`WriterScheduler`]）；
//! - [`worker`]：单分段工作协程类型状态机（[`WorkerFlow`] / [`WorkerMachine`]）；
//! - [`task_flow`]：下载任务顶层编译期类型状态机（[`TaskFlow`]）；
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
pub mod task_flow;
pub mod worker;
pub mod writer;

#[cfg(test)]
mod sim_tests;

pub use config::{OutputTarget, PureDownloadConfig};
pub use effect::{
    BatchId, ChunkId, ChunkMeta, Effect, Event, FileId, FsEffect, FsEvent, HookEffect, IdGen,
    NetEffect, NetEvent, OpId, OpenedFile, RequestId, ResponseHeadEvent, StreamId, StreamReadMode,
    TimerEffect, TimerEvent, TimerId, TimerKind, WorkerId, WriteEffect, WriteEvent, WriteHandleId,
};
pub use engine::{DownloadEngine, EnginePhase};
pub use error::{
    PureError, PureIoError, PureTaskFailure, PureTaskInitedError, PureTaskUninitedError,
    PureTransportError,
};
pub use range_table::{RangeKey, RangeTable, SliceRange, SplitResult};
pub use redirect::{
    RedirectCompleted, RedirectMachine, RedirectStep, extract_set_cookies, is_same_origin,
    resolve_location, uri_host_and_port,
};
pub use resume::{
    build_failure_checkpoint, collect_unfinished_ranges, is_local_resume_file_valid,
    part_file_path, required_resume_file_len, resolve_output_path, resolve_working_path,
};
pub use retry::{ErrorClass, MAX_RETRY_BACKOFF, classify_error, compute_retry_backoff};
pub use schedule::{
    ALIGN, SegmentEnds, align_down_4k_u64, align_up_4k_u64, align_up_4k_usize, first_align_remain,
    plan_aligned_segments, plan_post_sniff_cutoff, segment_ends,
};
pub use task_flow::{
    Completed, Failed, Failing, Finalizing, Handshaking, LocalFileCheck, OpenedTaskMeta,
    PreparingFile, RunningMulti, RunningSingle, RunningUnknownLength, Sniffing, TaskFlow,
    TaskSpec, Unvalidated, Validated,
};
pub use worker::{
    TaskRangeStore, WorkerEnv, WorkerFlow, WorkerInit, WorkerMachine, WorkerRetryPolicy,
    WorkerRouteKeys,
};
pub use writer::{
    HandleAborted, HandleClosing, HandleCore, HandleFailed, HandleIdle, HandlePoisoned,
    HandleQueued, HandleWriting, MAX_DIRECT_GATHER_BYTES, MAX_IOV_BUFFERS_PER_BATCH,
    PlannedWriteBatch, PushOutcome, QueuedChunk, WriterEffect, WriterHandleFlow, WriterScheduler,
    WritingOkNext, is_batch_direct_io_eligible, is_direct_io_fallback_error, split_write_batches,
};
