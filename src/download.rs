//! 顶层下载层：客户端单例、任务状态机、4KB 分段调度、区间动态二分与多连接下载引擎。

pub mod client;
pub(crate) mod download_stream;
pub mod error;
pub mod interface;
pub(crate) mod manager;
pub mod result;
pub mod schedule;
pub mod task;

pub use client::{Client, DownloadConfig, DownloadRequest};
pub use error::{DownloadError, TransportError};
pub use interface::{
    DownloadProgress, ErrorHook, ErrorLog, NoopErrorHook, NoopProgressHook, ProgressHook,
};
pub use result::{
    ConnectionMode, DownloadReport, TaskCreateResult, TaskFailure, TaskInitedError, TaskResult,
    TaskUninitedError,
};
pub use schedule::{ALIGN, SegmentEnds, plan_aligned_segments, segment_ends};
pub use task::{ConnectType, Segment, Task};
