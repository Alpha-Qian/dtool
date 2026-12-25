# dtool

基于 **完成式异步运行时（[`compio`](https://github.com/compio-rs/compio)）** 与底层多协议 HTTP 引擎（HTTP/1.1 + **自研 HTTP/2** + **`quiche` HTTP/3 / QUIC** + **`quiche` 内置 BoringSSL TLS**）构建的高性能、单线程多流（多连接）4KB 对齐分段下载器，同时提供 **Rust 库（Library）** 与 **命令行工具（CLI）**。

`dtool` 不依赖 `reqwest` 等高层 HTTP 客户端，而是直接面向操作系统异步 I/O 原语（Windows IOCP / Linux `io_uring`），围绕**单线程无锁协程协作**、**4KB 页对齐缓冲池复用**、**双缓冲向量化接收**与**集中式向量化落盘**进行设计。

---

## 核心特性

- **完成式异步 I/O（`compio`），零内置 Runtime / 零 `spawn`**：全栈基于 `compio` I/O 原语（`AsyncRead` / `AsyncWrite` / `AsyncWriteAt`），库本身不持有 `compio::runtime::Runtime`，也不在内部调用 `spawn`；构造 `Client` 直接返回 `(Client, impl Future<Output = ()> + 'static)`，组合异构 `Future` 时采用 `EitherFuture` 静态分发枚举替代 `dyn Future`。
- **单线程无锁模型**：基于 `Slab` 固定索引、单个外提的 `Rc<ClientInner>` 与 `UnsafeCell<T>` 在客户端与集中写入协程间共享缓冲池、写入队列与任务文件表（`WriteHandle` 仅持 `TaskId`，经 `ClientInner` 访问 `Task` 中的 `File`），零 `Arc<Mutex<T>>` 锁竞争。
- **两阶段连接嗅探（`Sniffing` → `MutiConnect` / `SingleConnect`）**：
  - 第一个连接握手完成后立即开始流式下载，不阻塞等待探测结果；
  - 同时并发发起第二个 `Range` 连接嗅探服务端并发分段能力：成功则原地收缩首连接末尾并按 4KB 对齐切分剩余区间并发拉取；被拒绝或失败则通过 `ErrorHook` 记录并平滑回退至单连接，绝不浪费首连接数据流。
- **4KB 页对齐与零重分配缓冲复用（`MemPool`）**：
  - 在 Stable Rust 下通过 `Vec<u8>` 与 `Box<[MaybeUninit<u8>]>` 零重分配互转复用缓冲块；
  - 自动裁剪首包 HTTP 响应头前缀并搬移至对齐工作缓冲区，后续采用 `(work_buf.uninit(), (next_buf,))` 双缓冲向量化接收（`read_vectored`）。
- **集中式边缘触发向量化落盘（`write_client`）**：
  - 多条下载流将填满的缓冲区推入各自 `WriteHandle`，积压达阈值时边缘触发唤醒后台写入协程执行定位向量化落盘（`write_vectored_all_at`），完成后批量归还 `MemPool`。
- **单段指数退避重试、超时保护、DNS 缓存与 Keep-Alive 动态窃取**：
  - 内置连接/读头与响应体读超时控制（`compio::time`）与指数退避重试，精确过滤不可重试 4xx 错误；
  - 提前完成自身分段的工作协程会在 4KB 边界动态二分窃取剩余最大分段，并优先零握手复用完好的 HTTP/1.1 Keep-Alive 空闲流。
- **多段空洞断点续传、`.dtool.part` 原子落盘与实时进度钩子**：
  - 严格区分跨会话持久化元数据（`PackedTaskMeta`：`raw_url`、`ETag`、`Last-Modified`、`file_size`、自定义头、`downloaded_offset`、`unfinished_ranges` 离散未完成区间及内置文本序列化）与单次运行态；
  - 区分永久重定向（`301`/`308`）与临时重定向（`302`/`303`/`307`），跨域重定向自动剥离 `Authorization`/`Cookie` 敏感头并防御 Cookie Tossing；
  - 支持 `416` 已完成续传识别、`.dtool.part` 临时文件原子重命名、以及单线程无锁实时进度回调 `ProgressHook`。
- **全协议栈（HTTP/1.1 + 自研 HTTP/2 + `quiche` HTTP/3 + 内置 BoringSSL TLS）**：
  - 默认内置 `quiche` 同源 BoringSSL TLS 与系统/自定义根证书验证，`https://` 通过 ALPN 自动优先协商 `h2` 并平滑回退 `http/1.1`；
  - 自研 RFC 9113 + RFC 7541 HPACK HTTP/2 客户端与基于 `quiche` 的 HTTP/3 客户端均在同源单连接上以 0-RTT 多路复用并发拉取多段 `Range`，超过并发上限自动扩容连接，嗅探收缩首流时发送 `RST_STREAM(CANCEL)` / `STOP_SENDING` 而不断连；
  - 支持 `HttpVersionPref::Http3` 建连失败自动回退至 TCP/TLS（H2 / HTTP/1.1），以及 `Http3Only` 严格模式和明文 `h2c` Prior Knowledge。
- **可裁剪 Feature 与无全局状态依赖注入**：
  - `clap` 与 CLI 模块置于默认开启的 `cli` feature 下，纯库调用方可配置 `default-features = false` 零 CLI 依赖引入；
  - DNS 解析（`DNS`）、底层传输/TLS/代理（`TransportProvider` 与兼容 `HttpStream`）、Cookie 管理（`CookieJar`）与观测钩子（`ErrorHook` / `ProgressHook`）均通过泛型注入 `Client<C, D, T>`。

---

## 环境要求与构建

- **工具链**：Stable Rust（Edition `2024`，已在 `rustc 1.100.0` 验证，不依赖任何 nightly feature）

```bash
# 构建库与 dtool 命令行二进制
cargo build --release

# 运行全部单元测试与本地 HTTP/1.1 端到端集成测试
cargo test

# 静态检查
cargo clippy --all-targets
```

---

## 命令行（CLI）用法

```bash
# 基本下载（自动从 Content-Disposition 或 URL 推导安全文件名保存至当前目录）
dtool http://example.com/archive.tar.gz

# 指定输出路径与 8 路并发连接
dtool http://example.com/archive.tar.gz -o ./archive.tar.gz -n 8

# 携带自定义请求头与 User-Agent
dtool http://example.com/private.bin \
  -o private.bin \
  -H "Authorization: Bearer YOUR_TOKEN" \
  -H "X-Custom: value" \
  -A "MyDownloader/1.0"

# 调优缓冲块大小、刷盘阈值与最小分段大小
dtool http://example.com/large.iso \
  -o large.iso \
  -n 8 \
  --buffer-kb 64 \
  --flush-kb 1024 \
  --min-segment-kb 64 \
  --retries 3
```

### 参数说明

| 参数 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `<URL>` | 必填 | 目标下载 URL（支持 `http://` 与 `https://`，默认内置 BoringSSL TLS 与 ALPN 自动协商） |
| `-o, --output <PATH>` | 自动推导 | 输出文件路径；缺省时优先取响应 `Content-Disposition` 清洗后的安全文件名，其次取 URL 路径末段，兜底 `download.bin` |
| `-n, --connections <N>` | `8` | 单任务最大并发分段流/连接数 |
| `-H, --header <NAME: VALUE>` | 无 | 自定义 HTTP 请求头，可重复传入多次 |
| `--buffer-kb <KB>` | `64` | 池化单块缓冲区大小（KB，自动按 4KB 向上对齐） |
| `--flush-kb <KB>` | `1024` | 单写入句柄触发后台向量化刷盘的积压阈值（KB） |
| `--min-segment-kb <KB>` | `64` | 最小分段大小（KB，自动按 4KB 向上对齐） |
| `--max-redirects <N>` | `10` | 最大 HTTP 重定向跳转次数 |
| `--retries <N>` | `3` | 单分段失败后的最大重试次数 |
| `-A, --user-agent <STR>` | `dtool/0.1.0` | 自定义 `User-Agent` |
| `-c, --continue` | `false` | 启用断点续传（使用 `.dtool.part` + `.dtool.meta` 崩溃恢复并在完成后原子重命名） |
| `--connect-timeout <SECS>` | `30` | 连接建立与响应头读取超时秒数（`0` 表示不限制） |
| `--read-timeout <SECS>` | `30` | 响应体单次网络读取超时秒数（`0` 表示不限制） |
| `--http1.1` | `false` | 强制仅使用 HTTP/1.1 |
| `--http2` | `false` | 强制使用自研 HTTP/2（`https` 走 ALPN `h2`，`http` 走明文 `h2c`） |
| `--http3` | `false` | 优先尝试 HTTP/3 (QUIC)，失败自动回退至 TCP/TLS（H2 / HTTP/1.1） |
| `--http3-only` | `false` | 强制仅使用基于 `quiche` 的 HTTP/3 (QUIC)，禁止回退 |
| `-k, --insecure` | `false` | 跳过服务端 TLS 证书有效性校验（仅限调试或自签名环境） |
| `--cacert <PEM>` | 无 | 指定额外信任的自定义 CA 证书 PEM 文件路径 |
| `-q, --quiet` | `false` | 静默模式（不输出实时进度与下载完成摘要） |

---

## 作为 Rust 库使用

### 1. 最简下载

```rust
use dtool::Client;

#[compio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (client, writer_fut) = Client::with_defaults();
    let report = client
        .run_with_writer(
            writer_fut,
            client.download_to_path("http://example.com/file.bin", "./file.bin"),
        )
        .await?;

    println!(
        "下载完成: {} ({} 字节, 模式: {:?})",
        report.output_path.display(),
        report.total_bytes,
        report.mode
    );
    Ok(())
}
```

### 2. 自定义配置、多任务 `EitherFuture` 迭代器与内部错误观测

```rust
use dtool::{
    Client, DownloadConfig, DownloadError, DownloadRequest, EitherOutput, ErrorLog,
};
use futures::stream::{FuturesUnordered, StreamExt};
use http::header::{AUTHORIZATION, HeaderValue};

#[compio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = DownloadConfig {
        max_connections: 8,
        buffer_size: 64 * 1024,
        suggest_flush_size: 1024 * 1024,
        min_segment_size: 64 * 1024,
        max_redirects: 10,
        max_retries: 3,
        ..Default::default()
    };

    let (client, writer_fut) = Client::with_config(config);
    let req = DownloadRequest::to_dir("http://example.com/download", "./downloads")?
        .with_header(AUTHORIZATION, HeaderValue::from_static("Bearer token"));

    let mut err_log = ErrorLog::<DownloadError>::new();
    let report = client
        .run_with_writer(writer_fut, client.download_request_with_hook(req, &mut err_log))
        .await
        .map_err(|e| e.into_download_error())?;

    println!("保存至: {}", report.output_path.display());
    println!("内部非致命事件数（如嗅探回退或单段重试）: {}", err_log.len());

    // 批量并发下载：返回元素为 EitherFuture 枚举的 Future 迭代器（零 dyn Future、零 spawn）
    let (batch_client, batch_writer) = Client::with_defaults();
    let reqs = [
        DownloadRequest::to_file("http://example.com/a.bin", "./a.bin")?,
        DownloadRequest::to_file("http://example.com/b.bin", "./b.bin")?,
    ];
    let mut remaining = reqs.len();
    let mut tasks: FuturesUnordered<_> = batch_client
        .download_futures_with_writer(batch_writer, reqs)
        .collect();
    while let Some(out) = tasks.next().await {
        if let EitherOutput::Second(res) = out {
            let _rep = res.map_err(|e| e.into_download_error())?;
            remaining -= 1;
            if remaining == 0 {
                batch_client.shutdown();
            }
        }
    }
    Ok(())
}
```

### 3. 断点续传（`PackedTaskMeta`）

```rust
use dtool::{Client, DownloadRequest, PackedTaskMeta};

async fn resume_example() -> Result<(), Box<dyn std::error::Error>> {
    let (client, writer_fut) = Client::with_defaults();

    // 从上次保存的元数据（或 TaskFailure::checkpoint()）恢复
    let checkpoint = PackedTaskMeta::new("http://example.com/large.bin".parse()?).with_resume(
        65_536,                        // 本地文件已连续落盘的偏移
        Some("\"etag-v1\"".into()),    // 上次响应的 ETag
        None,                          // 可选 Last-Modified
        Some(10 * 1024 * 1024),        // 已知总大小
    );

    let req = DownloadRequest::from_checkpoint(checkpoint, "./large.bin");
    let report = client
        .run_with_writer(writer_fut, client.download_request(req))
        .await
        .map_err(|e| e.into_download_error())?;

    if report.restarted_from_zero {
        println!("检测到远端资源已更新，已自动从 0 重新下载");
    }
    Ok(())
}
```

### 4. 注入自定义传输 / 代理 / DNS / CookieJar

默认 `Client::with_defaults()` 使用 `MemoryCookieJar` + `SystemDns` + `DefaultConnector`（内置 BoringSSL TLS + HTTP/1.1 + 自研 HTTP/2 + `quiche` HTTP/3）。如需接入 HTTP/SOCKS5 代理、自定义 TLS 栈或持久化 Cookie 存储，可实现 `TransportProvider`（通过 `Client::with_transport` 注入）或兼容单流 trait `HttpStream`（通过 `Client::new` / `Client::new_with_config` 注入）：

```rust
use std::net::SocketAddr;
use compio::io::{AsyncRead, AsyncWrite};
use dtool::{Client, CookieJar, DNS, HttpStream, NoopCookie, SystemDns};
use http::Uri;

struct MyTlsConnector;

impl HttpStream for MyTlsConnector {
    type Stream = MyTlsStream; // 任意实现 compio::io::AsyncRead + AsyncWrite + Unpin + 'static 的流
    type Error = std::io::Error;

    async fn connect(&self, uri: &Uri, addrs: &[SocketAddr]) -> Result<Self::Stream, Self::Error> {
        // 根据 uri.scheme_str() 与 uri.host()（SNI）建立明文或 TLS 连接
        todo!()
    }
}

// 组合外部注入组件创建客户端与集中写入协程 Future
// let (client, writer_fut) = Client::new(SystemDns, MyTlsConnector, NoopCookie);
```

---

## 架构概览

```text
                       DownloadRequest / CLI
                                 │
                                 ▼
┌─────────────────────────────────────────────────────────────────┐
│                     download (顶层下载层)                        │
│  Client<C, D, H> ──▶ execute_download_task                      │
│   ├─ 首连接握手 + 两阶段重定向 (redirect_loop_with_cookies)      │
│   ├─ 状态机: Sniffing ──┬──▶ MutiConnect (4KB 分段 + 动态窃取)   │
│   │                     └──▶ SingleConnect (定长 / Chunked / EOF)│
│   └─ 双缓冲向量化接收: read_vectored((work_buf.uninit(), (next,)))│
└──────────────┬──────────────────────────────────┬───────────────┘
               │ 外部泛型注入                      │ 推送 4KB 对齐缓冲
               ▼                                  ▼
┌──────────────────────────────┐   ┌──────────────────────────────┐
│     transport (传输协议层)    │   │   write_client (集中写入层)   │
│  DNS / HttpStream / CookieJar│   │  HandleClient (Slab)         │
│  http_methods / prase_headers│   │  WriteChannel (边缘触发唤醒)  │
│  header_praser / Chunked     │   │  execute_forever (向量化写盘) │
└──────────────────────────────┘   └──────────────┬───────────────┘
                                                  │ 写完批量归还
                                                  ▼
                                   ┌──────────────────────────────┐
                                   │     page_alloc (内存页池)     │
                                   │  MemPool / Page4K / IoVector │
                                   │  PinMem / PinData (4K 对齐)   │
                                   └──────────────────────────────┘
```

### 核心模块清单

| 模块 | 路径 | 职责 |
| :--- | :--- | :--- |
| 下载层 | `src/download/` | `Client` 单例、两阶段嗅探状态机、4KB 分段规划（`schedule.rs`）、动态区间二分（`manager.rs`）、多流引擎（`download_stream.rs`）与错误/钩子模型 |
| 传输层 | `src/transport/` | `DNS`/`HttpStream`/`TransportProvider`/`CookieJar` 抽象、BoringSSL TLS（`tls.rs`）、统一会话与重定向（`client_session.rs`）、HTTP/1.1、自研 HTTP/2（`h2/`）与 `quiche` HTTP/3（`h3/`） |
| 页分配层 | `src/page_alloc/` | `MemPool` 零重分配缓冲复用池、`PagedBuffer`、`IoVector` 及 4096 字节地址对齐 `PinMem`/`PinData` |
| 集中写入层 | `src/write_client/` | `WriteHandle`、`HandleClient`、`WriteChannel` 与后台异步定位向量化落盘协程 `execute_forever` |
| 基础工具层 | `src/utils/` | `EitherFuture`/`EitherOutput`、`JoinWithCleanup`、`merge_either_futures` 等静态分发 `Future` 工具与 `Slab` 索引类型别名 |
| 命令行层 | `src/cil.rs`, `src/main.rs` | 基于 `clap` 的参数解析与 `dtool` 可执行程序入口 |
| 集成测试 | `tests/` | `integration_test.rs`（HTTP/1.1 全场景）与 `h2_h3_integration_test.rs`（BoringSSL HTTPS H1、自研 H2/h2c、跨协议重定向、`quiche` H3、回退与 CLI 端到端） |

---

## 协议支持

- **HTTP/1.1**：完整支持明文 `http://` 与 BoringSSL `https://`，保留双缓冲向量化接收、原地 `chunked` 解码与 Keep-Alive 空闲流复用。
- **HTTP/2（自研）**：完整实现 RFC 9113 帧协议与 RFC 7541 HPACK（含静态 Huffman、敏感头 Never Indexed、`1xx` 跳过、`PING ACK`、`HEADERS`+`CONTINUATION`、流控窗口恢复与单连多流复用扩容），支持 TLS ALPN `h2` 与明文 `h2c` Prior Knowledge。
- **HTTP/3（`quiche`）**：基于 `quiche` + `compio::net::UdpSocket` 的无 `spawn` QUIC/HTTP/3 客户端，共享同一份 BoringSSL 证书验证配置，支持单 QUIC 连接多路复用、`Http3` 自动回退 TCP/TLS 与 `Http3Only` 严格模式。

---

## 开发与验证

```bash
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test -- --nocapture
```

---

## 许可证

本项目采用 [GNU General Public License v3.0 (GPLv3)](LICENSE) 开源协议。
