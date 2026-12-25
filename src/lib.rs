//! `dtool` — 基于 `compio` 完成式异步运行时与底层 HTTP/1.1 协议引擎构建的
//! 高性能单线程多连接（多流）4KB 对齐分段下载器。
//!
//! 四大核心子系统：
//! - [`download`]：顶层下载客户端、两阶段嗅探状态机、4KB 分段调度与区间动态二分；
//! - [`page_alloc`]：4KB 对齐内存页与 `MemPool` 零重分配缓冲复用池；
//! - [`write_client`]：边缘触发的集中式异步向量化磁盘写入协程；
//! - [`transport`]：外部依赖注入网络接口（`DNS`/`HttpStream`/`CookieJar`）、HTTP/1.1 收发、两阶段重定向与原地 `chunked` 解码器。

#[cfg(feature = "cli")]
pub mod cil;
pub mod download;
pub mod error;
pub mod page_alloc;
pub mod transport;
pub mod utils;
pub(crate) mod write_client;

pub use download::{
    ALIGN, Client, ConnectType, ConnectionMode, DownloadConfig, DownloadError, DownloadProgress,
    DownloadReport, DownloadRequest, ErrorHook, ErrorLog, NoopErrorHook, NoopProgressHook,
    ProgressHook, Segment, SegmentEnds, Task, TaskCreateResult, TaskFailure, TaskInitedError,
    TaskResult, TaskUninitedError, TransportError, plan_aligned_segments, segment_ends,
};
pub use page_alloc::{DEFAULT_BUFFER_SIZE, Mem, MemPool, PAGE_SIZE, Page4K, PagedBuffer};
pub use transport::{
    CheckExt, ChunkedDecoder, ContentRange, CookieJar, DNS, DefaultHeaderStrategy, H1Error,
    HeaderError, HeaderIter, HeaderStrategy, HttpStream, MemoryCookieError, MemoryCookieJar,
    NoopCookie, PackedTaskMeta, ResponseMeta, SystemDns, TcpConnectError, TcpConnector,
};
pub use utils::{
    ConnectIndex, EitherFuture, EitherOutput, HandleIndex, JoinWithCleanup, TaskId, TaskIndex,
    merge_either_futures, merge_writer_and_futures, type_alias,
};
