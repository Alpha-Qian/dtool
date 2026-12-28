//! `dtool` — 基于 `compio` 完成式异步运行时与底层多协议 HTTP 引擎（HTTP/1.1 + 自研 HTTP/2 + `quiche` HTTP/3 + 内置 BoringSSL TLS）
//! 构建的高性能单线程多流 4KB 对齐分段下载器。
//!
//! 四大核心子系统：
//! - [`download`]：顶层下载客户端、两阶段嗅探状态机、4KB 分段调度与区间动态二分；
//! - [`page_alloc`]：4KB 对齐内存页与 `MemPool` 零重分配缓冲复用池；
//! - [`write_client`]：边缘触发的集中式异步向量化磁盘写入协程；
//! - [`transport`]：外部依赖注入网络接口（`DNS`/`HttpStream`/`TransportProvider`/`CookieJar`）、BoringSSL TLS、HTTP/1.1、自研 HTTP/2 与 `quiche` HTTP/3。

#[cfg(feature = "cli")]
pub mod cil;
pub mod download;
pub mod error;
pub mod headers_dsl;
pub mod page_alloc;
pub mod pure;
pub mod transport;
pub mod utils;
pub(crate) mod write_client;

pub use download::{
    ALIGN, Client, ConnectType, ConnectionMode, DownloadConfig, DownloadError, DownloadProgress,
    DownloadReport, DownloadRequest, ErrorHook, ErrorLog, NoopErrorHook, NoopProgressHook,
    ProgressHook, Segment, SegmentEnds, Task, TaskCreateResult, TaskFailure, TaskInitedError,
    TaskResult, TaskUninitedError, TransportError, plan_aligned_segments, segment_ends,
};
pub use headers_dsl::{
    CaseHeaderName, CompiledHeaders, GroupSort, HeaderDslError, HeaderPlan, HeaderPlanBuilder,
    HeaderSlot, InnerHeader, MissingInnerPolicy, Proto, Pseudo, PseudoValues, RequestContext,
    RequestHeaders, TargetProto,
};
pub use page_alloc::{DEFAULT_BUFFER_SIZE, Mem, MemPool, PAGE_SIZE, Page4K, PagedBuffer};
pub use transport::{
    AlpnProtocol, BoringTlsConnector, CheckExt, ChunkedDecoder, ContentRange, CookieJar, DNS,
    DefaultConnector, DefaultHeaderStrategy, H1Error, H2ClientHandle, H2Config, H2DriverInit,
    H2Error, H2ResponseHead, H2ResponseStream, H3ClientHandle, H3Config, H3DriverInit, H3Error,
    H3ResponseHead, H3ResponseStream, HeaderError, HeaderIter, HeaderStrategy, HttpStream,
    HttpVersion, HttpVersionPref, MaybeTlsStream, MemoryCookieError, MemoryCookieJar,
    NegotiatedTransport, NoopCookie, PackedTaskMeta, ResponseMeta, StreamTransport,
    StreamTransportError, SystemDns, TcpConnectError, TcpConnector, TlsCodec, TlsConfig, TlsError,
    TlsStream, TransportConnectError, TransportProvider,
};
pub use utils::{
    ConnectIndex, EitherFuture, EitherOutput, HandleIndex, JoinWithCleanup, TaskId, TaskIndex,
    merge_either_futures, merge_writer_and_futures, type_alias,
};
