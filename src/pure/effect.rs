//! 统一效应（[`Effect`]）与外部事件（[`Event`]）代数建模。
//!
//! 本模块定义了 Sans-I/O 下载引擎与外部运行时（`compio`、测试仿真器、模糊测试驱动等）之间的
//! 唯一契约边界：
//! - 引擎永不直接触发任何文件、网络、定时器或外部钩子副作用，而是发射强类型的 [`Effect`]；
//! - 运行时执行副作用并将完成结果封装为 [`Event`] 喂回引擎；
//! - 数据面通过不透明零拷贝令牌 [`ChunkId`] 与 [`ChunkMeta`] 传递元数据，
//!   使未来接入 `compio` + `MemPool` 4KB 对齐页时保持零多余字节拷贝。

use std::path::PathBuf;
use std::time::Duration;

use http::Uri;
use httparse::Header;
use smallvec::SmallVec;

use crate::headers_dsl::RequestHeaders;
use crate::pure::config::NormalizedConfig;
use crate::pure::error::{PureError, PureIoError};
use crate::transport::interface::{HttpVersion, HttpVersionPref};

// ───────────────────────── 强类型相关性标识 ─────────────────────────

/// 文件系统操作相关性 ID。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OpId(pub u64);

/// 单跳 HTTP 请求相关性 ID。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(pub u64);

/// 活跃 HTTP 响应体流标识（H1 / H2 / H3 统一句柄）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamId(pub u64);

/// 已打开目标文件句柄标识（可同时关联普通句柄与可选 Direct I/O 句柄）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub u64);

/// 集中式写入句柄标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WriteHandleId(pub u64);

/// 定时器标识（连接超时、读取超时、重试退避）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TimerId(pub u64);

/// 分段工作状态机标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkerId(pub usize);

/// 零拷贝数据块/4KB 对齐页所有权令牌（运行时据此在 `MemPool` 槽位中索引实际 `PinData`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkId(pub u64);

/// 写入批次标识（供 [`crate::pure::writer::WriterScheduler`] 关联在途落盘批次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BatchId(pub u64);

/// 纯确定性单调递增 ID 分配器（零全局状态、可随状态机完整快照）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IdGen {
    next_op: u64,
    next_req: u64,
    next_write_handle: u64,
    next_timer: u64,
    next_worker: usize,
}

impl IdGen {
    /// 创建从 1 开始分配的确定性 ID 生成器。
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_op(&mut self) -> OpId {
        self.next_op += 1;
        OpId(self.next_op)
    }

    pub fn next_req(&mut self) -> RequestId {
        self.next_req += 1;
        RequestId(self.next_req)
    }

    pub fn next_write_handle(&mut self) -> WriteHandleId {
        self.next_write_handle += 1;
        WriteHandleId(self.next_write_handle)
    }

    pub fn next_timer(&mut self) -> TimerId {
        self.next_timer += 1;
        TimerId(self.next_timer)
    }

    pub fn next_worker(&mut self) -> WorkerId {
        self.next_worker += 1;
        WorkerId(self.next_worker)
    }
}

// ───────────────────────── 统一效应代数 ─────────────────────────

/// 下载引擎向外部运行时发出的统一副作用描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// 文件系统元数据与文件生命周期操作
    Fs(FsEffect),
    /// 单跳 HTTP 请求、Cookie 存储与响应体流控制
    Net(NetEffect),
    /// 集中式写入句柄与零拷贝数据块提交/回收
    Write(WriteEffect),
    /// 超时与重试退避定时器控制
    Timer(TimerEffect),
    /// 外部可观测性钩子（非致命错误日志与实时进度）
    Hook(HookEffect),
}

/// 文件系统副作用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsEffect {
    /// 查询目标路径当前磁盘文件长度（不存在或无法访问时回传 `None`）
    StatFile { op_id: OpId, path: PathBuf },
    /// 递归创建目标父目录
    CreateDirAll { op_id: OpId, path: PathBuf },
    /// 打开目标工作文件（可选尝试同时打开 Direct I/O 句柄）
    OpenFile {
        op_id: OpId,
        path: PathBuf,
        truncate: bool,
        try_direct_io: bool,
    },
    /// 预置已知长度文件的磁盘大小
    SetFileLen {
        op_id: OpId,
        file_id: FileId,
        len: u64,
    },
    /// 同步文件数据落盘（`sync_data`）
    SyncFile { op_id: OpId, file_id: FileId },
    /// 显式关闭文件句柄（确保 Windows 原子重命名前已释放句柄）
    CloseFile { op_id: OpId, file_id: FileId },
    /// 将 `.dtool.part` 临时文件原子重命名为最终目标文件
    RenameFile {
        op_id: OpId,
        from: PathBuf,
        to: PathBuf,
    },
}

/// 响应体流读取模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamReadMode {
    /// 已知长度或 Range 分段读取（含 H1 双缓冲向量化 / H2 / H3 4KB 对齐页）
    FixedRange,
    /// HTTP/1.1 `Transfer-Encoding: chunked` 原地流式解码
    Chunked,
    /// 未知总长度读取直至 EOF / H2 `END_STREAM` / H3 `FIN`
    Eof,
}

/// 单跳 HTTP 请求的会话级协议与标识选项（来自已规范化的 [`NormalizedConfig`]）。
///
/// 随 [`NetEffect::SendHop`] 显式透传给传输运行时，确保 `user_agent`、`http_version`
/// 与 `h2_max_tcp_connections` 在每跳建连/多路复用中均有单一确定数据源、无隐式死字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HopOptions {
    /// 可选自定义 `User-Agent`（为 `Some` 时强制覆盖自定义头中的 `User-Agent`）
    pub user_agent: Option<String>,
    /// HTTP 协议版本协商偏好（`Auto` / `Http11` / `Http2` / `Http3` / `Http3Only`）
    pub http_version: HttpVersionPref,
    /// HTTP/2 同源最大并发 TCP 连接数（已规范化下限为 `1`）
    pub h2_max_tcp_connections: Option<usize>,
}

impl Default for HopOptions {
    fn default() -> Self {
        Self {
            user_agent: None,
            http_version: HttpVersionPref::Auto,
            h2_max_tcp_connections: None,
        }
    }
}

impl HopOptions {
    /// 从已规范化配置构造单跳请求选项。
    pub fn from_config(config: &NormalizedConfig) -> Self {
        Self {
            user_agent: config.user_agent.clone(),
            http_version: config.http_version,
            h2_max_tcp_connections: config.h2_max_tcp_connections,
        }
    }
}

/// 单跳 HTTP 请求的冷路径载荷（装箱放入 [`NetEffect::SendHop`]，
/// 将热路径 [`Effect`] 枚举体积压缩至 80 字节以内，避免逐块 `ReadChunk`/`PushChunk` 携带大结构体）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendHopRequest {
    pub req_id: RequestId,
    pub url: Uri,
    pub headers: RequestHeaders,
    pub allow_idle_h1_reuse: bool,
    pub options: HopOptions,
}

/// 网络与协议会话副作用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetEffect {
    /// 发送单跳 HTTP 请求（多跳重定向由纯引擎内的 `RedirectMachine` 驱动）
    SendHop(Box<SendHopRequest>),
    /// 取消尚未完成的在途 HTTP 请求（如流 1 先完成时取消嗅探探测）
    CancelRequest { req_id: RequestId },
    /// 将单跳响应中的所有 `Set-Cookie` 值写入外部 Cookie 容器
    StoreCookies {
        url: Uri,
        set_cookies: Vec<Vec<u8>>,
    },
    /// 请求从响应体流中读取下一块 4KB 对齐数据页（或首块非对齐补齐字节）
    ReadChunk {
        stream_id: StreamId,
        max_bytes: usize,
        is_exact_tail: bool,
        mode: StreamReadMode,
    },
    /// 丢弃不再需要的响应体流并回收底层缓冲（H2/H3 发送 `RST_STREAM`/`STOP_SENDING`）
    DiscardStream { stream_id: StreamId },
    /// 将满足 Keep-Alive 不变量的完好空闲 HTTP/1.1 流归还连接池复用
    ReturnIdleH1 { stream_id: StreamId },
    /// 通知关闭当前任务作用域内的所有 H2/H3 会话与后台协议驱动
    ShutdownSessions,
}

/// 集中式写入与零拷贝缓冲块生命周期副作用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteEffect {
    /// 在指定文件偏移处创建新的集中写入句柄
    OpenHandle {
        handle_id: WriteHandleId,
        file_id: FileId,
        start_offset: u64,
        direct_io_enabled: bool,
    },
    /// 将网络收到的零拷贝块截断至 `accept_len` 并推入集中写入句柄
    /// （运行时在背压解除或遇到写盘失败后回传 [`WriteEvent::ChunkAccepted`]）
    PushChunk {
        handle_id: WriteHandleId,
        chunk_id: ChunkId,
        accept_len: usize,
    },
    /// 无需落盘时直接归还零拷贝缓冲块到 `MemPool`
    RecycleChunk { chunk_id: ChunkId },
    /// 刷出全部已推入数据并正常关闭写入句柄
    FlushAndClose { handle_id: WriteHandleId },
    /// 中止句柄、丢弃未刷出缓冲并安全回收槽位
    AbortAndClose { handle_id: WriteHandleId },
}

/// 定时器用途分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerKind {
    /// 单次建连与响应头读取超时
    ConnectTimeout(RequestId),
    /// 单次响应体块读取空闲超时
    ReadTimeout(StreamId),
    /// 分段失败后的指数退避等待
    RetryBackoff(WorkerId),
}

/// 定时器副作用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerEffect {
    /// 启动一次性定时器
    Start {
        timer_id: TimerId,
        duration: Duration,
        kind: TimerKind,
    },
    /// 取消未触发的定时器
    Cancel { timer_id: TimerId },
}

/// 外部观测回调副作用（进度查询统一采用拉取式 [`crate::pure::engine::DownloadEngine::progress`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookEffect {
    /// 记录内部非致命错误（如嗅探回退、验证器重下、单段重试）
    RecordNonFatalError(PureError),
}

// ───────────────────────── 外部事件代数 ─────────────────────────

/// 外部运行时回传给下载引擎的统一完成事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Fs(FsEvent),
    Net(NetEvent),
    Write(WriteEvent),
    Timer(TimerEvent),
    /// 外部请求取消当前下载任务
    Cancel,
}

/// 成功打开的文件句柄元信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenedFile {
    pub file_id: FileId,
    pub direct_io_enabled: bool,
}

/// 文件系统事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsEvent {
    StatResult {
        op_id: OpId,
        file_size: Option<u64>,
    },
    DirCreated {
        op_id: OpId,
        result: Result<(), PureIoError>,
    },
    FileOpened {
        op_id: OpId,
        result: Result<OpenedFile, PureIoError>,
    },
    FileLenSet {
        op_id: OpId,
        result: Result<(), PureIoError>,
    },
    FileSynced {
        op_id: OpId,
        result: Result<(), PureIoError>,
    },
    FileClosed {
        op_id: OpId,
    },
    FileRenamed {
        op_id: OpId,
        result: Result<(), PureIoError>,
    },
}

/// 单条响应头在 [`ResponseHeadEvent::header_buf`] 中的连续字节区间 `(offset, len)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderSlice {
    pub name_off: u32,
    pub name_len: u32,
    pub value_off: u32,
    pub value_len: u32,
}

/// 单跳 HTTP 响应头完成载荷（扁平连续字节缓冲 + 切片索引表）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHeadEvent {
    pub version: HttpVersion,
    pub status: u16,
    pub stream_id: StreamId,
    /// 对端响应是否声明 `Connection: close`（决定 H1 Keep-Alive 能否复用）
    pub connection_close: bool,
    /// 连续存放全部响应头名称与值的扁平字节缓冲
    pub header_buf: Vec<u8>,
    /// 各响应头条目在 `header_buf` 中的 `(offset, len)` 切片表
    pub header_entries: Vec<HeaderSlice>,
}

impl ResponseHeadEvent {
    /// 创建一个空的响应头载荷。
    pub fn new(
        version: HttpVersion,
        status: u16,
        stream_id: StreamId,
        connection_close: bool,
    ) -> Self {
        Self {
            version,
            status,
            stream_id,
            connection_close,
            header_buf: Vec::new(),
            header_entries: Vec::new(),
        }
    }

    /// 便捷构造函数：从 `(name, value)` 字节对列表一次性写入扁平缓冲。
    pub fn from_pairs<'a>(
        version: HttpVersion,
        status: u16,
        stream_id: StreamId,
        connection_close: bool,
        pairs: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
    ) -> Self {
        let mut head = Self::new(version, status, stream_id, connection_close);
        for (k, v) in pairs {
            head.push_header(k, v);
        }
        head
    }

    /// 向扁平缓冲追加一条响应头（单次 HTTP 响应头受限于协议上限，正常情况不会超过 `u32::MAX`）。
    pub fn push_header(&mut self, name: &[u8], value: &[u8]) {
        let name_off = u32::try_from(self.header_buf.len()).expect("header_buf 超过 u32::MAX");
        let name_len = u32::try_from(name.len()).expect("header name 超过 u32::MAX");
        self.header_buf.extend_from_slice(name);
        let value_off = u32::try_from(self.header_buf.len()).expect("header_buf 超过 u32::MAX");
        let value_len = u32::try_from(value.len()).expect("header value 超过 u32::MAX");
        self.header_buf.extend_from_slice(value);
        self.header_entries.push(HeaderSlice {
            name_off,
            name_len,
            value_off,
            value_len,
        });
    }

    #[inline]
    fn slice_pair(&self, entry: HeaderSlice) -> (&[u8], &[u8]) {
        let ns = entry.name_off as usize;
        let ne = ns + entry.name_len as usize;
        let vs = entry.value_off as usize;
        let ve = vs + entry.value_len as usize;
        (&self.header_buf[ns..ne], &self.header_buf[vs..ve])
    }

    /// 遍历全部原始 `(name, value)` 字节切片。
    #[inline]
    pub fn iter_headers(&self) -> impl Iterator<Item = (&[u8], &[u8])> + '_ {
        self.header_entries.iter().copied().map(|e| self.slice_pair(e))
    }

    /// 按 ASCII 忽略大小写查找首个匹配的响应头值。
    pub fn find_header(&self, name: &str) -> Option<&[u8]> {
        let target = name.as_bytes();
        self.iter_headers()
            .find(|(k, _)| k.eq_ignore_ascii_case(target))
            .map(|(_, v)| v)
    }

    /// 提取全部 `Set-Cookie` 响应头值。
    pub fn extract_set_cookies(&self) -> Vec<Vec<u8>> {
        self.iter_headers()
            .filter(|(k, _)| k.eq_ignore_ascii_case(b"set-cookie"))
            .map(|(_, v)| v.to_vec())
            .collect()
    }

    /// 以栈优先 `SmallVec` 将切片表映射为 `&[httparse::Header<'_>]`（常规 ≤32 头零堆分配）。
    pub fn with_httparse_headers<R>(&self, f: impl FnOnce(&[Header<'_>]) -> R) -> R {
        let mut headers: SmallVec<[Header<'_>; 32]> =
            SmallVec::with_capacity(self.header_entries.len());
        for (name_bytes, value) in self.iter_headers() {
            if let Ok(name) = std::str::from_utf8(name_bytes) {
                headers.push(Header { name, value });
            }
        }
        f(&headers)
    }
}

/// 单次网络响应体块元信息（零拷贝句柄 + 字节数统计）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkMeta {
    pub id: ChunkId,
    /// 本块内可供落盘的有效负载字节数
    pub len: usize,
    /// 本次从线上实际消费的字节数（用于 H1 Keep-Alive 精确边界判定）
    pub wire_len: usize,
    /// H1 双缓冲备用页中是否仍残留未消费的额外线上字节
    pub has_trailing_bytes: bool,
}

impl ChunkMeta {
    /// 构造常规单块元信息（`wire_len == len` 且无备用页残留字节）。
    pub const fn exact(id: ChunkId, len: usize) -> Self {
        Self {
            id,
            len,
            wire_len: len,
            has_trailing_bytes: false,
        }
    }
}

/// 网络事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetEvent {
    /// 单跳 HTTP 请求的响应头已就绪或失败。
    ///
    /// **1xx 临时响应续投契约**：若对端返回非 `101` 的 `1xx` 临时响应（如 `100`/`103`），
    /// 引擎内部 [`crate::pure::redirect::RedirectMachine`] 会跳过该响应且保持当前 `req_id` 不变
    /// （不发新 `SendHop`，也不发 `DiscardStream`）；外部运行时须在同一 `req_id` 上继续投递后续正式响应头。
    HopResponse {
        req_id: RequestId,
        result: Result<ResponseHeadEvent, PureError>,
    },
    /// 响应体流读出一块数据。
    ///
    /// **零长度块契约**：
    /// - 未知长度流（`Chunked` / `Eof`）收到 `chunk.len == 0` 视作正常 EOF；
    /// - 定长流（`FixedRange`）正常结束应由 [`Self::StreamEof`] 表达，若仍收到 `chunk.len == 0`
    ///   且剩余字节 `> 0`，引擎将回收该块并按提前 EOF（[`PureError::UnexpectedEof`]）处理，绝不静默完成。
    StreamChunk {
        stream_id: StreamId,
        chunk: ChunkMeta,
    },
    /// 响应体流正常到达末尾（EOF / `END_STREAM` / `FIN` / chunked 0-chunk）
    StreamEof {
        stream_id: StreamId,
        /// H1 结束时备用缓冲是否仍有未消费的额外线上字节
        has_trailing_bytes: bool,
    },
    /// 响应体流读取失败
    StreamError {
        stream_id: StreamId,
        error: PureError,
    },
}

/// 集中式写入事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteEvent {
    /// 单块数据已被集中写入句柄接收（或因该句柄先前写盘失败而报错）
    ChunkAccepted {
        handle_id: WriteHandleId,
        chunk_id: ChunkId,
        result: Result<(), PureIoError>,
    },
    /// 写入句柄已完成 `FlushAndClose` 或 `AbortAndClose`
    HandleClosed {
        handle_id: WriteHandleId,
        result: Result<(), PureIoError>,
    },
}

/// 定时器事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerEvent {
    Fired { timer_id: TimerId },
}
