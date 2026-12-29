# GEMINI.md — `dtool` 开发与架构指南

> 本文档为 Gemini / Antigravity 等 AI 编程助手提供 `dtool` crate 的架构全景、核心不变量与编码规范。当模块结构或核心约定发生变更时，请同步更新 `GEMINI.md` 与 `AGENTS.md`。

## 1. 项目概览

`dtool`（Rust Edition `2024`）是一个基于**完成式异步运行时（`compio`）**与底层多协议 HTTP 引擎（HTTP/1.1 `httparse` + **自研 RFC 9113 / RFC 7541 HTTP/2** + **`quiche` HTTP/3 / QUIC** + **`quiche` 内置 BoringSSL TLS**）构建的高性能、单线程多连接/多流分段下载器库及命令行工具（`dtool` CLI）。

项目不依赖 `reqwest` 等高层 HTTP 客户端，而是直接面向字节流与操作系统异步原语（Windows IOCP / Linux `io_uring`），以实现**4KB 页对齐缓冲池复用**、**原地分块解码**、**同源 H2/H3 0-RTT 多路复用**与**集中式向量化磁盘写入（Vectored I/O）**。

### 核心术语（参见 `Human.md`）
- **单任务（`Task`）**：一次完整的文件下载作业（对应一个目标 URL 与本地 `compio::fs::File`），存储在 `Slab<Task>` 中，通过 `TaskIndex` 索引。
- **多流（`Stream` / `Segment`）**：同一 `Task` 下并发建立的多个 HTTP `Range` 连接/下载协程，各自负责 4KB 对齐的半开文件区间 `[start, end)`，并汇总至集中写入端落盘。

---

## 2. 技术栈与工具链

- **语言与工具链**：Stable Rust `edition = "2024"`（当前环境 `rustc 1.100.0`），全库完全基于稳定版标准库实现，不依赖任何 `#![feature(...)]`。
- **核心依赖（`Cargo.toml`）**：
  - `compio` (`0.19`, features: `fs`, `bytes`, `net`, `time`；`macros` 仅在 `cli` feature 与 `dev-dependencies` 中启用)：完成式异步 I/O 与定时器原语（库本身不持有 `compio::runtime::Runtime`，也不调用 `spawn`）。
  - `httparse` (`1.10`) + `http` (`1.5`)：零拷贝 HTTP/1.1 响应头解析与 `Uri`/`HeaderName`/`HeaderValue` 类型。
  - `quiche` (`0.30`) + `boring` (`5`) + Windows `schannel` (`0.1`) / `windows-sys` (`0.61`)：HTTP/3 (QUIC) 协议引擎、与 `quiche` 共用的内置 BoringSSL TLS 层（支持 ALPN、SNI/IP SAN 校验、自定义 PEM CA、`SSL_CERT_FILE` 及系统根证书加载），以及 Windows Direct I/O 原生 `WriteFileGather` IOCP 绑定。
  - `slab` (`0.4`)：固定索引对象池（替代引用计数指针，在单线程协程间用 `usize` 索引共享状态）。
  - `cookie` (`0.18`)、`smallvec` (`1.16`)、`futures` (`0.3`)、`thiserror` (`2.0`)，以及置于默认开启 `cli` feature 下的可选 `clap` (`4.6`, `derive`)——纯库调用方可使用 `default-features = false` 零 `clap` 依赖引入。
- **版本控制**：仓库同时启用 **Jujutsu (`.jj`)** 与 **Git (`.git`)**（colocated 模式）。检查状态优先使用只读命令或 `jj status` / `jj diff`，避免执行破坏 `.jj` 快照的强制 `git reset`/`rebase`。

### 当前工程状态
项目已完成 HTTP/1.1 + 自研 HTTP/2 + `quiche` HTTP/3 + 内置 BoringSSL TLS 核心库与 CLI 二进制端到端打通，所有子系统均可正常编译并通过单元与本地全协议集成测试：
- **库入口**：`Client::with_defaults()` / `Client::with_config(...)`（默认 `DefaultConnector` 全协议支持）/ `Client::with_transport(dns, provider, cookie_jar, config)` / 兼容入口 `Client::new(dns, http_stream, cookie_jar)` 直接返回 `(Client, impl Future<Output = ()> + 'static)`（零内置 `Runtime`、零 `spawn`），由调用方通过 `Client::run_with_writer`、`Client::download_futures_with_writer` / `merge_writer_and_futures`（返回元素为 `EitherFuture<F1, F2>` 静态分发枚举的 `Future` 迭代器，替代 `dyn Future`）或自定义执行器驱动；支持 `HttpVersionPref`（`Auto` / `Http11` / `Http2` / `Http3` / `Http3Only`）、`h2_max_tcp_connections`（HTTP/2 同源最大 TCP 连接数与均衡复用）、`TlsConfig`、同源 H2/H3 多路复用及并发上限扩容、跨协议重定向、直接下载到路径或目录、声明式跨协议自定义请求头（`headers_dsl::HeaderPlan`，通过 `DownloadConfig::with_headers` / `DownloadRequest::with_headers` / `Client::download_to_path_with_headers` / `Client::download_request_with_headers` 与单头 `with_header` 传入，支持 H1.1 大小写保留与 Cookie 折叠、H2/H3 伪头部排序与 Cookie 拆分、槽位线序与协议作用域过滤，内置协议与分段头强制覆盖）、多段断点续传、`.dtool.part` 原子重命名、超时/指数退避以及实时观测钩子（`ErrorHook` + `ProgressHook`）。
- **CLI 入口**：`src/main.rs`（`#[compio::main]`）+ `src/cil.rs`（异步 `run_cli`，受 `cli` feature 门控）提供 `dtool <URL> [-o PATH] [-n CONNS] [-H "K: V"] [--buffer-kb] [--flush-kb] [--min-segment-kb] [--max-redirects] [--retries] [-A UA] [-c/--continue] [--connect-timeout] [--read-timeout] [--http1.1|--http2|--http3|--http3-only] [--h2-max-tcp-connections N] [-k/--insecure] [--cacert PEM] [-q]`。
- **TLS / 多协议扩展**：默认 `DefaultConnector` 内置 `quiche` 同源 BoringSSL TLS 与 ALPN 协商（`https://` 默认优先 `h2` 回退 `http/1.1`，`--http2` 下 `http://` 支持明文 h2c Prior Knowledge，`--http3` 失败自动回退 TCP/TLS）；外部仍可通过实现 `transport::TransportProvider` 或兼容 trait `transport::HttpStream` 注入自定义 TLS/代理连接器。

### 常用命令
```powershell
cargo check --all-targets        # 全目标编译检查（库 + 二进制 + 测试）
cargo clippy --all-targets       # 静态检查（零警告要求）
cargo test -- --nocapture        # 运行全部单元测试与本地 HTTP/1.1 集成测试
cargo bench --bench download_pipeline # 运行 H1.1 / H2 / H3 端到端下载链路性能基准测试（支持 --quick / --filter / --size-mb / --json）
cargo build                      # 构建 dtool 库与可执行文件
jj status                        # 查看工作区变更（colocated jj + git）
```

---

## 3. 目录与模块架构

```text
src/
├── lib.rs                      # 库入口，串联并导出四大核心子系统公共 API
├── main.rs                     # dtool 命令行可执行入口
├── cil.rs                      # 基于 clap 的命令行参数解析与 run_cli 执行逻辑（保留文件名 cil.rs）
├── error.rs                    # 顶层错误重导出
├── headers_dsl.rs              # 跨协议声明式 Headers DSL 入口与公开重导出
├── headers_dsl/                # [声明式请求头层] 跨 H1.1 / H2 / H3 线序伪装与协议编译器
│   ├── proto.rs                # Proto 协议位掩码、TargetProto、Pseudo 与 PseudoValues
│   ├── header_name.rs          # CaseHeaderName（保留 H11 原始大小写 + 规范小写 HeaderName）
│   ├── slot.rs                 # InnerHeader（含 Range / IfRange / UserAgent）、GroupSort、HeaderSlot、MissingInnerPolicy
│   ├── context.rs              # RequestContext、RequestHeaders 与 CompiledHeaders
│   ├── plan.rs                 # HeaderPlan、HeaderPlanBuilder（合并默认头、跨域敏感头剥离、断点文本序列化）
│   ├── compiler.rs             # 通用编译与下载器内置头强制覆盖跨协议编译器
│   ├── dsl.rs                  # 快捷构造辅助函数：custom / try_custom / custom_group / inner
│   └── error.rs                # HeaderDslError 错误类型
├── utils.rs                    # 通用基础工具模块入口（导出 future 与 type_alias 工具）
├── utils/                      # [基础工具层] 与业务解耦的 Future 组合器与类型别名
│   ├── future.rs               # EitherFuture/EitherOutput、JoinWithCleanup、merge_either_futures/merge_writer_and_futures
│   └── type_alias.rs           # Slab 索引别名：TaskIndex, TaskId, HandleIndex, ConnectIndex
├── download/                   # [顶层下载层] 客户端门面与基于 pure::DownloadEngine 的 compio 运行时适配
│   ├── client.rs               # Client<C, D, H>（外提单 Rc<ClientInner<C, D, H>>，无内置 Runtime/spawn，返回写入 Future）、DownloadConfig、DownloadRequest
│   ├── task.rs                 # Task 元数据与连接状态机（Sniffing -> MutiConnect / SingleConnect）
│   ├── schedule.rs             # SegmentEnds 与 plan_aligned_segments（委托 pure::schedule）：按 4KB (4096B) 向下对齐切分分段边界
│   ├── download_stream.rs      # 基于 pure::DownloadEngine 的单任务事件循环与零 dyn Future 静态分发在途操作调度器
│   ├── download_stream/        # [pure 引擎 compio 运行时适配子模块] 分别执行 Fs / Net / Stream / Write 效应
│   │   ├── io_ops.rs           # TaskFileTable（Slab<Task> 槽位托管）、Direct I/O 句柄打开、.dtool.part 原子重命名与异步文件操作
│   │   ├── net_ops.rs          # 单跳 send_single_hop 适配（透传 HopOptions）与会话 4KB 页池回收守卫
│   │   ├── stream_io.rs        # ActiveStream（Drop 自动归还缓冲）：H1 双缓冲向量化 / Keep-Alive / chunked / EOF 与 H2/H3 4KB 对齐零拷贝页
│   │   └── write_ops.rs        # ChunkStore（Drop 自动归还块）、WriteHandleTable 与 write_client 集中写入背压/收尾桥接
│   ├── result.rs               # 分层结果与错误建模（DownloadReport、ConnectionMode、TaskUninitedError / TaskInitedError）
│   ├── interface.rs            # 外部观测钩子：ErrorHook<E>、NoopErrorHook、ErrorLog<E>、ProgressHook
│   └── error.rs                # 统一 DownloadError 与 TransportError 定义
├── pure.rs                     # 纯 Sans-I/O 下载引擎内核入口与公开重导出
├── pure/                       # [纯 Sans-I/O 引擎层] 零 I/O、零 async、零 UnsafeCell 的核心下载状态机与纯函数
│   ├── config.rs               # PureDownloadConfig / NormalizedConfig / OutputTarget 配置规范化
│   ├── effect.rs               # 统一副作用代数 Effect（Fs/Net/Write/Timer/Hook）与外部事件 Event
│   ├── engine.rs               # DownloadEngine 顶层门面、TaskState 独占阶段状态树与取消清理（拆分 prepare / sniff / closing 子模块）
│   ├── error.rs                # 可克隆可比较的纯值错误体系及与 DownloadError / TaskFailure 的映射
│   ├── range_table.rs          # RangeTable / RangeKey（代数校验防 ABA）与 4KB 对齐动态二分窃取
│   ├── redirect.rs             # Sans-I/O 跨协议多跳重定向、1xx 跳过与跨域敏感头剥离状态机
│   ├── resume.rs               # .dtool.part 路径、断点区间合并、续传最小长度校验与安全断点构造
│   ├── retry.rs                # 错误致命/可重试分类与有界抖动指数退避
│   ├── schedule.rs             # 4KB 对齐与分段边界规划纯函数
│   ├── stream_pump.rs          # 定长/未知长度流共用的稳态读取/背压/看门狗泵送状态机
│   ├── task_flow.rs            # 生命周期独占阶段载荷与统一文件收尾枚举
│   ├── worker.rs               # 定长分段工作状态机 Worker / TaskRangeStore
│   ├── writer.rs               # Sans-I/O 集中写入调度器 WriterScheduler 与 WriterBridge
│   └── sim_tests.rs            # 零真实 I/O 的纯内存确定性仿真测试套件
├── transport/                  # [传输与协议层] 可插拔网络抽象、BoringSSL TLS、HTTP/1.1、自研 HTTP/2 与 quiche HTTP/3
│   ├── note.md                 # 传输层设计备忘（外部注入 DNS/TLS/代理/Cookie 的原因）
│   ├── interface.rs            # 外部注入 Trait：CookieJar, DNS, HttpStream, TransportProvider 与 DefaultConnector / BoringTlsConnector / TcpConnector / StreamTransport
│   ├── tls.rs                  # 基于 quiche 内置 BoringSSL 的 TlsConfig、根证书加载、Sans-I/O BioBuf/TlsCodec 与 compio TlsStream/MaybeTlsStream
│   ├── client_session.rs       # 统一多协议会话池（H2/H3 复用与扩容 + H1 Keep-Alive）、静态分发 run_protocol_drivers 与单跳交换 send_single_hop
│   ├── h2.rs                   # 自研 HTTP/2 子系统入口、H2Config 与 H2Error
│   ├── h2/                     # [自研 HTTP/2 协议栈] RFC 9113 + RFC 7541
│   │   ├── huffman.rs          # RFC 7541 附录 B 静态 Huffman 编解码
│   │   ├── hpack.rs            # RFC 7541 静态表 + 动态表 HPACK 编解码（敏感头 Never Indexed）
│   │   ├── frame.rs            # RFC 9113 全帧类型解析与编码（含 Padding / CONTINUATION / 校验）
│   │   ├── proto.rs            # 纯 Sans-I/O 客户端连接/流状态机（SETTINGS/PING/GOAWAY/1xx/流控窗口恢复）
│   │   └── driver.rs           # 无 spawn 全双工 compio 驱动（Pin::set 持久化不取消读）与 H2ClientHandle/H2ResponseStream
│   ├── h3.rs                   # 基于 quiche 的 HTTP/3 子系统入口、H3Config 与 H3Error
│   ├── h3/                     # [HTTP/3 协议栈] RFC 9000 QUIC + RFC 9114 HTTP/3
│   │   └── driver.rs           # 基于 quiche + compio UdpSocket 的无 spawn QUIC/H3 驱动（Pin::set 持久化不取消 recv_from）与背压流控
│   ├── cookie_interface.rs     # CookieJar Trait、NoopCookie 与基于 cookie crate 的 MemoryCookieJar
│   ├── dns.rs                  # 基于 compio::net::ToSocketAddrsAsync 的默认 SystemDns 实现
│   ├── http_methods.rs         # HTTP/1.1 GET 构造、read_head（append 语义）、redirect_loop_with_cookies 两阶段重定向
│   ├── chunk_transport.rs      # ChunkedDecoder<R>：基于同步回调分配缓冲的原地 (in-place) chunked 状态机解码器
│   ├── header_praser.rs        # HeaderStrategy Trait、DefaultHeaderStrategy、PackedTaskMeta、CheckExt/HeaderIter 与 headers! 宏
│   ├── header_methods.rs       # 基于 HeaderIter 的头部能力提取（RangeAble）
│   └── prase_headers.rs        # ResponseMeta、ContentRange、Content-Disposition 安全文件名解析与路径穿越清洗
├── page_alloc/                 # [内存与页分配层] 4KB 对齐缓冲池
│   ├── mem_pool.rs             # MemPool（Stable Rust 零重分配 Vec<u8> <-> Box<[MaybeUninit<u8>]> 复用）、Page4K、PagedBuffer
│   ├── freeze_vec.rs           # PinMem / PinData / PinVec：基于 std::alloc 4096 字节地址对齐的固定容量页缓冲区
│   └── io_vector.rs            # IoVector：实现 compio::buf::IoVectoredBuf 的 O(1) 长度聚合包装
└── write_client/               # [集中写入层] 异步聚合落盘协程
    ├── handle_client.rs        # WriterCore、WriteHandle（持有 TaskId 与 HandleState 状态机）、HandleClient、WriteChannel、WriteHandleGuard、GatherScratch 与 write_batches_and_recycle
    ├── windows_gather.rs       # [仅 Windows] 基于 compio::driver::OpCode 的原生 WriteFileGather IOCP 分散/聚集 Direct I/O 写入（含 4 MiB 分批、FILE_SKIP_COMPLETION_PORT_ON_SUCCESS 与 CancelIoEx 取消安全）
    └── write_executer.rs       # execute_forever(Rc<ClientInner>) / execute_until_shutdown：经 TaskId 访问 Task.file / Task.direct_file 复用 GatherScratch 集中落盘并批量归还 MemPool
tests/
├── integration_test.rs         # 本地可控 HTTP/1.1 服务端端到端集成测试（多流 4K、回退、chunked、重定向/Cookie、重试窃取、断点续传、CLI）
└── h2_h3_integration_test.rs   # 本地自签名 CA 端到端集成测试（BoringSSL HTTPS H1、H2 单连多流/RST/WINDOW_UPDATE/扩容、h2c、跨协议重定向、H3 QUIC、H3 回退与 CLI）
benches/
├── download_pipeline.rs        # H1.1 / H2（h2c & TLS）/ H3（QUIC）端到端下载链路性能基准测试入口（无外部 bench 依赖，支持 --quick / --filter / --size-mb / --json）
└── download_pipeline/          # 高吞吐本地非阻塞基准服务端与统计模块（pki.rs / h1_server.rs / h2_server.rs / h3_server.rs / stats.rs）
```

> **命名提示**：现有源码中包含若干历史拼写（如 `cil.rs`、`header_praser.rs`、`prase_headers.rs`、`write_executer.rs`、`MutiConnect`、`flush_quene`）。在未获用户明确指示前，请保持现有模块路径与标识符一致，避免无故重命名破坏引用。

---

## 4. 核心设计约束与编码规范（必读）

### 4.1 完成式异步 I/O（`compio`）所有权与缓冲契约
1. **严禁混入 `tokio` I/O Trait**：统一使用 `compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, AsyncWriteAt, AsyncWriteAtExt}` 与 `compio::buf::{BufResult, IntoInner, IoBuf, IoBufMut, IoVectoredBuf, IoVectoredBufMut, SetLen}`。
2. **所有权移交与归还**：`compio` 的读写操作按值拿走缓冲区所有权，通过 `let BufResult(res, buf) = stream.append(buf).await;` 原样归还。**务必先接回 `buf`（放回结构体或归还 `MemPool`），再对 `res?` 做错误传播**，避免错误路径泄漏池化缓冲区。
3. **`compio 0.19` 的 `read` vs `append` 语义红线**：
   - `AsyncRead::read(buf)` 会从 `buf` **索引 `0` 开始覆盖写入**（`Vec<u8>::as_uninit()` 暴露完整 `0..capacity`）。
   - 向已有前缀数据的 `Vec<u8>` 末尾（`len..capacity`）追加读取时，**必须使用 `AsyncReadExt::append(buf)`**（如 `read_head`、`ChunkedDecoder::fill_with`），或在向量化接收时使用 `buf.uninit()` 构造 cons-list 元组 `(work_buf.uninit(), (next_buf,))` 并在完成后用 `IntoInner::into_inner` 恢复 `Vec<u8>`。
   - 调用读取前必须保证剩余容量大于 `0`（例如 `buf.capacity() > buf.len()`），否则将读入 `0` 字节。

### 4.2 单线程并发模型：`Slab` + `UnsafeCell`（无锁设计）
1. **不使用 `Arc<Mutex<T>>`，并最小化 `Rc`，严禁库内持有 `Runtime` 或调用 `spawn`**：`compio` 采用单线程局部协程模型（`!Send`），库层完全不持有 `compio::runtime::Runtime`，也不调用 `spawn`；构造 `Client` 时直接返回 `(Client, impl Future<Output = ()> + 'static)` 供调用方驱动，需在同构迭代器或 `FuturesUnordered` 中组合异构 `Future` 时使用 [`EitherFuture`] 静态分发枚举替代 `dyn Future`。整个客户端仅使用**单个外提的 `Rc<ClientInner<C, D, H>>`** 由 `Client` 与 `'static` 集中写入协程（`execute_forever`）共享（`ClientInner` 内部直接内联 `MemPool`、`WriterCore`、`Slab<Task>` 与网络组件，零内部 `Rc`）；`WriteHandle` 不再持有 `compio::fs::File`，改为持有 `TaskId`（即 `TaskIndex`），由写入端通过持有的 `Rc<ClientInner>` 与 `TaskId` 同步访问 `Slab<Task>` 中的 `Task.file`；其余外部钩子（`ErrorHook`、`ProgressHook`）与单任务多流分段协程均通过结构化并发（`FuturesUnordered`）与栈生命周期借用 `&ClientInner` / `&UnsafeCell<T>` + `Slab` 整数索引零 `Rc` 共享。`Drop` 实现在 `Client` 句柄上（而非 `ClientInner`），确保释放 `Client` 时即使写入协程仍持有 `Rc<ClientInner>` 也能立即通知其优雅退出。
2. **借用生命周期红线（Safety Invariant）**：
   - **绝对禁止跨越 `.await` 挂起点持有从 `UnsafeCell` 取出的 `&mut T` 或 `&T` 引用！**
   - 必须在同步代码块内完成缓冲区弹出、压入、`std::mem::take` 或状态更新，立即释放借用，随后再执行 `.await` I/O。
   - 任何 `unsafe` 代码块或 `unsafe fn` 必须附带清晰的 `// SAFETY:` 简体中文注释说明单线程不重入与内存布局保证。
3. **内存布局安全（Windows MSVC / 全局分配器）**：
   - `MemPool` 的 `vec_to_mem` / `mem_to_vec` 仅在布局完全一致的 `Vec<u8>` 与 `Box<[MaybeUninit<u8>]>`（`size = 1, align = 1`）间零拷贝转换；**禁止**将 `align(4096)` 分配的块强转为 `Vec<u8>` 释放。需要真实 4096 地址对齐时使用 `freeze_vec::PinMem` / `PinData`（通过同 `Layout` 成对 `alloc`/`dealloc`）。
4. **异步 RAII Guard 取消安全与持久化在途读红线**：
   - 托管 `Slab` 槽位、写入句柄或后台资源的 RAII Guard（如 `WriteHandleGuard`）在提供显式异步收尾方法（`async fn flush_and_close` / `abort_and_close`）时，**禁止在 `.await` 挂起点之前提前撤防（如提前设置 `closed = true`）**。
   - 必须先完成异步等待并同步从共享容器移除条目后，再撤防；确保在收尾等待期间被外部取消（Drop）时，`Drop` 仍能接管清理或切入延迟回收态（如 `HandleState::Aborted`）。
   - 多路复用驱动（`drive_h2_connection`、`drive_h3_connection`）在 `select` 循环中必须通过 `pin!` + `Pin::set` 持久化在途读（`read_net_chunk` / `recv_dgram`），**绝不在另一侧写/命令/定时器唤醒时取消底层 `compio` 读操作**，避免丢失字节或破坏 TLS/QUIC 状态流。
5. **Debug 栈帧与顶层 Future 体积红线（Windows 1 MiB 主线程栈）**：
   - 顶层协调协程与冷建连路径（如 `execute_pure_engine_task`、`send_over_h3`、`connect_tcp_or_tls`）通过静态分发的 `Box::pin(...)`（具体 `Pin<Box<F>>`，零 `dyn Future`）控制单 Future 体积与递归展开栈深，`download_request` / `run_cli` Future 体积受单元测试 `debug_future_sizes_stay_bounded` 门禁保护，避免在 Windows 默认 1 MiB 主线程栈的 debug 构建下发生栈溢出。

### 4.3 4KB（4096 字节）对齐与集中落盘不变量
1. **区间表示与活跃/空闲分离约定**：内部调度（`SegmentEnds`、`plan_aligned_segments`、`RangeTable` / `SliceRange`、文件偏移）统一使用**半开区间 `[start, end)`**；HTTP 报文头 `Range` 与 `Content-Range` 按 RFC 9110 使用**闭区间 `bytes={start}-{end - 1}`**。除文件末尾外，所有分段起止偏移均为 `4096` 的整数倍。`pure::range_table::RangeTable` 仅存放已分配给活跃工作状态机、正在下载中的区间（`RangeKey` 通过 `generation` 防止嗅探 `shrink_end` 移除并立即复用 `Slab` 槽位导致的 ABA 误操作）；超出并发上限的未认领空洞以纯 `(u64, u64)` 暂存于 `TaskRangeStore::pending_ranges`，由工作者整块认领后才注册进 `RangeTable`，确保 `try_split_largest_aligned` 仅对活跃下载区间执行二分窃取，且失败断点汇总均联合覆盖活跃区间、空闲队列与写盘失败脏区间。
2. **首包裁剪与双缓冲向量化接收**：HTTP 响应头长度不固定，首包残余响应体（`head_buf[head_len..]`）须搬移至池化 4KB 倍数缓冲区并回收 `head_buf`；后续通过 `stream.read_vectored((work_buf.uninit(), (next_buf,)))` 持续填满 4KB 倍数缓冲块后提交。
3. **集中式边缘触发落盘、软上限写入背压与取消安全**：下载流通过 `WriteHandleGuard::push_buf` 托管写入句柄并推入缓冲区，单句柄积压达 `suggest_flush_size`、块数达 `MAX_IOV_BUFFERS_PER_BATCH (512)` 或集中缓冲区总积压 `HandleClient::total_len` 达到全局软上限 `max_buffered_size`（默认 `16MB`）时，在 `HandleState::Idle` / `Writing { requeued: false }` 态入队 `flush_quene` 并唤醒 `execute_forever` 分批落盘并归还 `MemPool`（防 `UIO_MAXIOV` 溢出）；集中缓冲上限采用**软上限背压**——写端发现达到上限时仍先将当前缓冲 `push` 进句柄，再挂起在各自 `WriteHandle::backpressure_waker: Option<Waker>` 上，由文件写入端 `execute_until_shutdown` 在消费缓冲使 `HandleClient::total_len < max_buffered_size` 后于轮询时顺便唤醒全部等待句柄（队列空闲但总积压仍超限时自动兜底刷出最大 `Idle` 句柄防死锁）；其中连续 4KB 对齐页优先走 Direct I/O（Windows 下通过 `windows_gather::WriteFileGatherAt` 原生 `OpCode` 合并为单次 IOCP `WriteFileGather` 提交，单次上限 `MAX_GATHER_BYTES = 4 MiB` 并复用 `GatherScratch`，正确处理 `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS` 与 `CancelIoEx`，文件系统/驱动不支持时自动降级至普通缓冲 `write_vectored_all_at`）；正常结束调用 `flush_and_close`，协程超时或被外部取消 Drop 时由 `WriteHandleGuard::drop` 与 `HandleState::Aborted` 闭环安全回收槽位与缓冲并在总积压降回上限以下时唤醒其他挂起句柄。
4. **安全与协议加固约定**：`MemPool::recycle_buffer` 仅接纳 4KB 对齐且在合理容量范围内的缓冲区，防止小 `Vec` 污染池；`redirect_loop_with_cookies` 自动跳过 `1xx` 临时响应并在跨域重定向时剥离 `Authorization`/`Proxy-Authorization`/`Cookie`/`Host`；`MemoryCookieJar` 拦截跨域 Cookie Tossing、禁用 IP 后缀匹配、支持 `Expires` 与长 Path 优先排序；`sanitize_filename` 额外规避 Windows 保留设备名；H1/H2/H3 与 `DefaultHeaderStrategy` 统一执行内置头强制覆盖（`Host`/`:authority`、`Connection`/逐跳头、`Range`、`If-Range` 始终强制覆盖；`CookieJar` 非空时强制覆盖 `Cookie`；显式配置 `user_agent` 时强制覆盖 `User-Agent`，未配置时允许自定义 UA）。

### 4.4 协议与状态机设计哲学
1. **两阶段连接嗅探（`ConnectType`）**：
   - 第一个连接握手后立即开始流式下载并进入 `Sniffing` 状态；
   - 并发发起第二个 `Range` 连接嗅探服务器分段能力：成功则原地收缩流 1 末尾、切入 `MutiConnect` 并按 4KB 对齐并发拉取剩余区间（支持单段断流重试与动态二分工作窃取）；被拒绝或失败则记录 `ErrorHook` 并平滑回退至 `SingleConnect`，绝不浪费首连接。
2. **“Let it crash” 状态持久化（`HeaderStrategy`）**：
   - 严格区分**跨会话持久化数据**（`PackedTaskMeta`：`raw_url`、Cookie、`ETag`、`Last-Modified`、`file_size`、自定义请求头、`downloaded_offset`）与**单次运行态**（`final_url`、连接模式、临时分段状态）。
   - `301`/`308` 永久重定向更新持久化 `raw_url`，`302`/`303`/`307` 临时重定向仅更新当次 `final_url`；续传时若服务端 `ETag`/`Last-Modified` 变更或返回 `200`，自动清空偏移并截断旧文件从 `0` 重下。
3. **无全局状态的网络层依赖注入**：
   - DNS 解析（`DNS`）、底层流/多协议传输（`TransportProvider` 与兼容 `HttpStream`）与 Cookie 管理（`CookieJar`）均作为外部泛型注入 `Client<C, D, T>`，不在传输层内部引入全局静态状态（Windows 系统根证书 DER 读取结果除外，仅做只读 `OnceLock` 缓存以避免重复打开系统证书库）。
4. **互斥状态收敛为 `enum` 状态机（禁止平铺耦合标志）**：
   - 当结构体出现多个相互耦合或互斥的生命周期/并发控制字段（如多个 `bool` 标志、`Option<Waker>`、`Option<Error>`、在途状态等）时，**必须优先收敛为互斥的 `enum` 状态机**（如 `ConnectType`、`HandleState`），避免继续叠加散落标志位；所有状态转换使用穷尽 `match`（避免无条件通配分支掩盖新状态）。

### 4.5 注释与代码风格
- 代码注释、模块文档（`//!` / `///`）及设计说明统一使用**简体中文**。
- 优先使用零拷贝或原地处理（如 `ChunkedDecoder::decode_in_place` 使用 `copy_within`，`redirect_loop_with_cookies` 分阶段探测规避跨循环借用冲突，`SmallVec` 栈上头数组）与迭代器组合子（`CheckExt` / `HeaderIter`），减少不必要的堆内存分配。
