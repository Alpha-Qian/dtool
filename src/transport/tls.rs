//! 基于 `quiche` 内置 BoringSSL（`boring` crate）的默认 TLS 安全传输层。
//!
//! 职责单一清晰：
//! - 管理 [`TlsConfig`] 与操作系统根证书信任库加载（Windows 经 `schannel` 读取系统 `ROOT` 并进程级缓存 DER，
//!   Unix 走默认验证路径，全平台支持 `SSL_CERT_FILE`、自定义 PEM CA 与 `danger_accept_invalid_certs`）；
//! - 提供统一的 [`build_boring_ssl_context_builder`]，同时供 TCP+TLS（HTTP/1.1 / HTTP/2）
//!   与 `quiche::Config::with_boring_ssl_ctx_builder`（HTTP/3）复用同一份证书验证配置；
//! - 提供纯内存 Sans-I/O [`BioBuf`] + [`TlsCodec`] 与面向 `compio` 完成式异步原语的 [`TlsStream`] / [`MaybeTlsStream`]。

use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::net::IpAddr;
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::OnceLock;

use boring::error::ErrorStack;
use boring::ssl::{
    ErrorCode, HandshakeError, Ssl, SslContext, SslContextBuilder, SslMethod, SslMode, SslOptions,
    SslStream, SslVerifyMode, SslVersion,
};
use boring::x509::X509;
use boring::x509::store::X509StoreBuilder;
use boring::x509::verify::X509CheckFlags;
use compio::buf::{BufResult, IoBuf, IoBufMut};
use compio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use thiserror::Error;

/// TLS ALPN 线格式：优先协商 `h2`，其次回退 `http/1.1`
pub const ALPN_H2_HTTP11: &[u8] = b"\x02h2\x08http/1.1";
/// TLS ALPN 线格式：仅通告 `h2`
pub const ALPN_H2: &[u8] = b"\x02h2";
/// TLS ALPN 线格式：仅通告 `http/1.1`
pub const ALPN_HTTP11: &[u8] = b"\x08http/1.1";

const NET_RX_BUF_CAP: usize = 16 * 1024;

/// TLS 配置、握手与加解密错误。
#[derive(Debug, Error)]
pub enum TlsError {
    #[error("TLS 底层 BoringSSL 错误: {0}")]
    Ssl(#[from] ErrorStack),
    #[error("TLS 握手失败: {0}")]
    Handshake(String),
    #[error("TLS 网络 I/O 错误: {0}")]
    Io(#[from] io::Error),
    #[error("TLS 目标主机名非法或缺失")]
    InvalidHost,
    #[error("TLS ALPN 协议协商不匹配（期望 {expected}，服务端返回 {actual:?}）")]
    AlpnMismatch {
        expected: &'static str,
        actual: Option<String>,
    },
    #[error("TLS 根证书加载失败: {0}")]
    CertLoad(String),
}

/// TLS 客户端验证与根证书配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsConfig {
    /// 是否跳过服务端证书有效性校验（仅限调试或自签名环境，对应 CLI `-k / --insecure`）
    pub danger_accept_invalid_certs: bool,
    /// 附加信任的自定义根证书 PEM 字节列表（可追加多张自签名或企业 CA）
    pub extra_root_certs_pem: Vec<Vec<u8>>,
    /// 可选自定义 CA 证书 PEM 文件路径（对应 CLI `--cacert`）
    pub ca_cert_file: Option<PathBuf>,
    /// 是否加载操作系统默认根证书库（默认 `true`）
    pub use_system_root_certs: bool,
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            danger_accept_invalid_certs: false,
            extra_root_certs_pem: Vec::new(),
            ca_cert_file: None,
            use_system_root_certs: true,
        }
    }
}

impl TlsConfig {
    /// 配置是否跳过服务端证书校验。
    pub fn with_danger_accept_invalid_certs(mut self, accept: bool) -> Self {
        self.danger_accept_invalid_certs = accept;
        self
    }

    /// 追加一组 PEM 格式根证书字节。
    pub fn with_extra_root_cert_pem(mut self, pem: Vec<u8>) -> Self {
        self.extra_root_certs_pem.push(pem);
        self
    }

    /// 设置自定义 CA 证书文件路径。
    pub fn with_ca_cert_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.ca_cert_file = Some(path.into());
        self
    }

    /// 设置是否加载操作系统默认根证书库。
    pub fn with_system_root_certs(mut self, enabled: bool) -> Self {
        self.use_system_root_certs = enabled;
        self
    }
}

/// 进程级缓存 Windows 系统 `ROOT` 证书库中的 DER 字节，避免每次构建上下文重复打开系统证书库。
#[cfg(windows)]
fn load_windows_root_certs_der() -> &'static [Vec<u8>] {
    static CACHE: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut out = Vec::new();
        let store = schannel::cert_store::CertStore::open_current_user("ROOT")
            .or_else(|_| schannel::cert_store::CertStore::open_local_machine("ROOT"));
        if let Ok(store) = store {
            for cert in store.certs() {
                out.push(cert.to_der().to_vec());
            }
        }
        out
    })
}

/// 构造统一配置好的 BoringSSL [`SslContextBuilder`]。
///
/// 该构建器同时服务于：
/// - TCP+TLS（HTTP/1.1 与 HTTP/2，经 `alpn_wire` 注入 ALPN 列表）；
/// - QUIC+HTTP/3（传入 `alpn_wire = None`，交由 `quiche::Config::with_boring_ssl_ctx_builder`
///   并再调用 `quiche::Config::set_application_protos(quiche::h3::APPLICATION_PROTOCOL)`）。
#[inline(never)]
pub fn build_boring_ssl_context_builder(
    cfg: &TlsConfig,
    alpn_wire: Option<&[u8]>,
) -> Result<SslContextBuilder, TlsError> {
    let mut builder = SslContextBuilder::new(SslMethod::tls())?;

    let opts = SslOptions::ALL
        | SslOptions::NO_COMPRESSION
        | SslOptions::NO_SSLV2
        | SslOptions::NO_SSLV3
        | SslOptions::NO_TLSV1
        | SslOptions::NO_TLSV1_1;
    builder.set_options(opts);
    builder.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    builder.set_mode(
        SslMode::AUTO_RETRY
            | SslMode::ACCEPT_MOVING_WRITE_BUFFER
            | SslMode::ENABLE_PARTIAL_WRITE
            | SslMode::RELEASE_BUFFERS,
    );

    if cfg.danger_accept_invalid_certs {
        builder.set_verify(SslVerifyMode::NONE);
    } else {
        builder.set_verify(SslVerifyMode::PEER);

        let mut store_builder = X509StoreBuilder::new()?;

        if cfg.use_system_root_certs {
            if let Some(cert_file) = std::env::var_os("SSL_CERT_FILE") {
                let pem = std::fs::read(&cert_file).map_err(|e| {
                    TlsError::CertLoad(format!(
                        "无法读取 SSL_CERT_FILE ({}): {e}",
                        PathBuf::from(&cert_file).display()
                    ))
                })?;
                add_pem_certs_to_store(&mut store_builder, &pem)?;
            } else {
                #[cfg(windows)]
                {
                    for der in load_windows_root_certs_der() {
                        if let Ok(x509) = X509::from_der(der) {
                            let _ = store_builder.add_cert(&x509);
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    store_builder.set_default_paths()?;
                }
            }
        }

        if let Some(path) = &cfg.ca_cert_file {
            let pem = std::fs::read(path).map_err(|e| {
                TlsError::CertLoad(format!("无法读取 CA 证书文件 {}: {e}", path.display()))
            })?;
            add_pem_certs_to_store(&mut store_builder, &pem)?;
        }

        for pem in &cfg.extra_root_certs_pem {
            add_pem_certs_to_store(&mut store_builder, pem)?;
        }

        builder.set_cert_store(store_builder.build());
    }

    if let Some(protos) = alpn_wire {
        builder.set_alpn_protos(protos)?;
    }

    Ok(builder)
}

fn add_pem_certs_to_store(store: &mut X509StoreBuilder, pem: &[u8]) -> Result<(), TlsError> {
    let certs = X509::stack_from_pem(pem)
        .map_err(|e| TlsError::CertLoad(format!("解析 PEM 证书链失败: {e}")))?;
    if certs.is_empty() {
        return Err(TlsError::CertLoad("PEM 数据中未找到任何 X.509 证书".into()));
    }
    for cert in certs {
        let _ = store.add_cert(&cert);
    }
    Ok(())
}

/// 剥离 URI 中 IPv6 字面量外层的 `[` `]` 方括号。
#[inline]
pub fn strip_host_brackets(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

// ───────────────────────── 纯内存 Sans-I/O BIO ─────────────────────────

/// 供 BoringSSL `SslStream` 使用的纯内存同步 BIO 缓冲区。
///
/// 彻底将 BoringSSL 加密状态机与底层 `compio` 完成式异步 I/O 解耦：
/// 底层读操作写入 `rx`，BoringSSL 产生的密文记录写入 `tx`，绝不阻塞线程。
/// 当 `rx` 无未读残余时可通过 [`Self::push_rx_buf`] 直接与网络读缓冲交换底层指针，实现密文零拷贝移交。
#[derive(Debug, Default)]
pub struct BioBuf {
    rx: Vec<u8>,
    rx_pos: usize,
    tx: Vec<u8>,
    rx_eof: bool,
}

impl BioBuf {
    /// 创建默认容量的内存 BIO 缓冲。
    pub fn new() -> Self {
        Self {
            rx: Vec::with_capacity(NET_RX_BUF_CAP),
            rx_pos: 0,
            tx: Vec::with_capacity(4096),
            rx_eof: false,
        }
    }

    /// 喂入从网络收到的密文字节（切片拷贝路径）。
    #[inline]
    pub fn push_rx(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.rx_pos == self.rx.len() {
            self.rx.clear();
            self.rx_pos = 0;
        } else if self.rx_pos >= 32 * 1024 {
            self.rx.copy_within(self.rx_pos.., 0);
            let rem = self.rx.len() - self.rx_pos;
            self.rx.truncate(rem);
            self.rx_pos = 0;
        }
        self.rx.extend_from_slice(data);
    }

    /// 零拷贝移入从网络读到的密文缓冲区：当内部 `rx` 无未读残余时直接交换底层堆指针，
    /// 仅在存在未读残余时回退追加拷贝；返回时 `buf` 已清空可直接复用于下一次 `AsyncRead::read`。
    #[inline]
    pub fn push_rx_buf(&mut self, buf: &mut Vec<u8>) {
        if Vec::is_empty(buf) {
            return;
        }
        if self.rx_pos == self.rx.len() {
            self.rx.clear();
            self.rx_pos = 0;
            std::mem::swap(&mut self.rx, buf);
        } else {
            self.push_rx(buf);
            buf.clear();
        }
    }

    /// 标记底层网络读方向已到达 EOF。
    #[inline]
    pub fn set_rx_eof(&mut self) {
        self.rx_eof = true;
    }

    /// 是否存在待发送至网络的加密密文。
    #[inline]
    pub fn has_pending_tx(&self) -> bool {
        !self.tx.is_empty()
    }

    /// 取出当前所有待发送密文并保留内部缓冲以供后续复用。
    #[inline]
    pub fn take_tx(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.tx)
    }

    /// 归还已发送完毕的密文缓冲区以复用分配。
    #[inline]
    pub fn recycle_tx(&mut self, mut buf: Vec<u8>) {
        buf.clear();
        if self.tx.capacity() < buf.capacity() {
            self.tx = buf;
        }
    }
}

impl Read for BioBuf {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let avail = self.rx.len() - self.rx_pos;
        if avail == 0 {
            if self.rx_eof {
                return Ok(0);
            }
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        let n = avail.min(out.len());
        out[..n].copy_from_slice(&self.rx[self.rx_pos..self.rx_pos + n]);
        self.rx_pos += n;
        if self.rx_pos == self.rx.len() {
            self.rx.clear();
            self.rx_pos = 0;
        }
        Ok(n)
    }
}

impl Write for BioBuf {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.tx.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ───────────────────────── Sans-I/O TlsCodec ─────────────────────────

/// Sans-I/O 解密读取结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsReadOutcome {
    /// 成功解密并写入 `n` 字节明文（`n > 0`）
    Bytes(usize),
    /// 对端正常关闭 TLS 会话（`close_notify` 或干净 EOF）
    Eof,
    /// 需要从底层网络继续读取更多密文再重试
    WantRead,
}

/// 已完成握手的纯内存 Sans-I/O BoringSSL 编解码器。
///
/// 可直接嵌入 [`TlsStream`]（供 HTTP/1.1 单连接读写），也可拆出后交由
/// HTTP/2 全双工多路复用驱动（`H2DriverFuture`）在不取消在途 `TcpStream::read` 的情况下加解密帧。
pub struct TlsCodec {
    ssl: SslStream<BioBuf>,
}

impl TlsCodec {
    /// 获取 TLS 握手协商选中的 ALPN 协议字节（如 `b"h2"` 或 `b"http/1.1"`）。
    #[inline]
    pub fn selected_alpn(&self) -> Option<&[u8]> {
        self.ssl.ssl().selected_alpn_protocol()
    }

    /// 向 TLS 引擎喂入新到达的网络密文（切片拷贝路径）。
    #[inline]
    pub fn push_rx_ciphertext(&mut self, data: &[u8]) {
        self.ssl.get_mut().push_rx(data);
    }

    /// 零拷贝移入新到达的网络密文缓冲区（内部空时直接交换底层堆指针，调用后 `buf` 已被清空）。
    #[inline]
    pub fn push_rx_ciphertext_buf(&mut self, buf: &mut Vec<u8>) {
        self.ssl.get_mut().push_rx_buf(buf);
    }

    /// 通知 TLS 引擎底层网络读流已关闭（EOF）。
    #[inline]
    pub fn set_rx_eof(&mut self) {
        self.ssl.get_mut().set_rx_eof();
    }

    /// 是否存在待发送的密文记录（含 TLS 1.3 Post-Handshake 消息或 Alert）。
    #[inline]
    pub fn has_pending_tx(&self) -> bool {
        self.ssl.get_ref().has_pending_tx()
    }

    /// 取出所有待发送密文。
    #[inline]
    pub fn take_tx_ciphertext(&mut self) -> Vec<u8> {
        self.ssl.get_mut().take_tx()
    }

    /// 归还发送完毕的密文缓冲区。
    #[inline]
    pub fn recycle_tx_ciphertext(&mut self, buf: Vec<u8>) {
        self.ssl.get_mut().recycle_tx(buf);
    }

    /// 尝试从 TLS 引擎同步解密明文到 `out`。
    pub fn read_plaintext(&mut self, out: &mut [u8]) -> Result<TlsReadOutcome, TlsError> {
        if <[u8]>::is_empty(out) {
            return Ok(TlsReadOutcome::Bytes(0));
        }
        match self.ssl.ssl_read(out) {
            Ok(0) => Ok(TlsReadOutcome::Eof),
            Ok(n) => Ok(TlsReadOutcome::Bytes(n)),
            Err(e) => Self::map_read_err(e),
        }
    }

    /// 尝试从 TLS 引擎同步解密明文到未初始化缓冲区 `out`。
    pub fn read_plaintext_uninit(
        &mut self,
        out: &mut [MaybeUninit<u8>],
    ) -> Result<TlsReadOutcome, TlsError> {
        if out.is_empty() {
            return Ok(TlsReadOutcome::Bytes(0));
        }
        match self.ssl.ssl_read_uninit(out) {
            Ok(0) => Ok(TlsReadOutcome::Eof),
            Ok(n) => Ok(TlsReadOutcome::Bytes(n)),
            Err(e) => Self::map_read_err(e),
        }
    }

    fn map_read_err(e: boring::ssl::Error) -> Result<TlsReadOutcome, TlsError> {
        match e.code() {
            ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => Ok(TlsReadOutcome::WantRead),
            ErrorCode::ZERO_RETURN => Ok(TlsReadOutcome::Eof),
            ErrorCode::SYSCALL if e.io_error().is_none() && e.ssl_error().is_none() => {
                // 部分对端在未发送 close_notify 的情况下直接关闭 TCP
                Ok(TlsReadOutcome::Eof)
            }
            _ => Err(TlsError::Io(io::Error::other(format!(
                "TLS 读取失败: {e}"
            )))),
        }
    }

    /// 将明文加密并追加至内部 `BioBuf::tx` 密文队列。
    pub fn write_plaintext(&mut self, mut data: &[u8]) -> Result<usize, TlsError> {
        let mut total = 0usize;
        while !data.is_empty() {
            match self.ssl.ssl_write(data) {
                Ok(0) => {
                    return Err(TlsError::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "TLS 写入返回 0 字节",
                    )));
                }
                Ok(n) => {
                    total += n;
                    data = &data[n..];
                }
                Err(e) => {
                    return Err(TlsError::Io(io::Error::other(format!(
                        "TLS 加密写入失败: {e}"
                    ))));
                }
            }
        }
        Ok(total)
    }

    /// 发起 TLS `close_notify` 关机步骤（产生的告警密文写入 `BioBuf::tx`）。
    pub fn shutdown_step(&mut self) -> Result<(), TlsError> {
        match self.ssl.shutdown() {
            Ok(_) => Ok(()),
            Err(e)
                if matches!(
                    e.code(),
                    ErrorCode::WANT_READ | ErrorCode::WANT_WRITE | ErrorCode::ZERO_RETURN
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(TlsError::Io(io::Error::other(format!(
                "TLS 关闭失败: {e}"
            )))),
        }
    }
}

// ───────────────────────── compio 异步 TlsStream ─────────────────────────

/// 面向 `compio` 完成式异步 I/O 的 BoringSSL TLS 流封装。
pub struct TlsStream<S> {
    inner: S,
    codec: TlsCodec,
    net_rx_buf: Vec<u8>,
}

impl<S> TlsStream<S> {
    /// 获取协商选中的 ALPN 协议标识（如 `Some(b"h2")` 或 `Some(b"http/1.1")`）。
    #[inline]
    pub fn selected_alpn(&self) -> Option<&[u8]> {
        self.codec.selected_alpn()
    }

    /// 拆出底层传输流与已握手的 Sans-I/O [`TlsCodec`]（供 HTTP/2 全双工多路复用驱动使用）。
    pub fn into_parts(self) -> (S, TlsCodec) {
        (self.inner, self.codec)
    }
}

#[inline(never)]
fn setup_ssl_mid_handshake(
    ctx: &SslContext,
    raw_host: &str,
    verify_hostname: bool,
) -> Result<boring::ssl::MidHandshakeSslStream<BioBuf>, TlsError> {
    let clean_host = strip_host_brackets(raw_host);
    if clean_host.is_empty() {
        return Err(TlsError::InvalidHost);
    }

    let mut ssl = Ssl::new(ctx)?;
    let parsed_ip = clean_host.parse::<IpAddr>();
    // RFC 6066 §3：IP 字面量不得出现在 SNI 扩展中
    if parsed_ip.is_err() {
        ssl.set_hostname(clean_host)?;
    }

    if verify_hostname {
        let param = ssl.param_mut();
        param.set_hostflags(X509CheckFlags::NO_PARTIAL_WILDCARDS);
        match parsed_ip {
            Ok(ip) => param.set_ip(ip)?,
            Err(_) => param.set_host(clean_host)?,
        }
    }

    Ok(ssl.setup_connect(BioBuf::new()))
}

/// 在任意 `compio` 异步读写流上完成 BoringSSL 客户端 TLS 握手（直接装箱返回以控制异步帧栈体积）。
pub async fn connect_tls_stream<S>(
    ctx: &SslContext,
    raw_host: &str,
    verify_hostname: bool,
    mut io: S,
) -> Result<Box<TlsStream<S>>, TlsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut net_rx_buf = Vec::with_capacity(NET_RX_BUF_CAP);
    let mut mid = setup_ssl_mid_handshake(ctx, raw_host, verify_hostname)?;

    let mut ssl_stream = loop {
        match mid.handshake() {
            Ok(mut stream) => {
                // 关键：TLS 1.3 / 1.2 握手刚完成瞬间可能向 BioBuf::tx 写入了客户端 Finished，
                // 必须立即全部刷到底层流，防止服务端等待 Finished 导致死锁。
                flush_bio_tx(&mut io, stream.get_mut()).await?;
                break stream;
            }
            Err(HandshakeError::SetupFailure(e)) => return Err(TlsError::Ssl(e)),
            Err(HandshakeError::Failure(fail_mid)) => {
                let err_msg = fail_mid.into_error().to_string();
                return Err(TlsError::Handshake(err_msg));
            }
            Err(HandshakeError::WouldBlock(mut next_mid)) => {
                // 在等待读取对端握手包前，先把本地生成的 ClientHello / Finished 等密文刷出
                flush_bio_tx(&mut io, next_mid.get_mut()).await?;

                match next_mid.error().code() {
                    ErrorCode::WANT_READ => {
                        net_rx_buf.clear();
                        let BufResult(res, b) = io.read(net_rx_buf).await;
                        net_rx_buf = b;
                        let n = res?;
                        if n == 0 {
                            next_mid.get_mut().set_rx_eof();
                        } else {
                            net_rx_buf.truncate(n);
                            next_mid.get_mut().push_rx_buf(&mut net_rx_buf);
                            if net_rx_buf.capacity() < NET_RX_BUF_CAP {
                                net_rx_buf.reserve(NET_RX_BUF_CAP);
                            }
                        }
                    }
                    ErrorCode::WANT_WRITE => {
                        // 上方已执行过 flush_bio_tx
                    }
                    _ => {
                        let err_msg = next_mid.into_error().to_string();
                        return Err(TlsError::Handshake(err_msg));
                    }
                }
                mid = next_mid;
            }
        }
    };

    // 兜底再次确认无残留握手密文未刷出
    flush_bio_tx(&mut io, ssl_stream.get_mut()).await?;

    Ok(Box::new(TlsStream {
        inner: io,
        codec: TlsCodec { ssl: ssl_stream },
        net_rx_buf,
    }))
}

async fn flush_bio_tx<S: AsyncWrite + Unpin>(io: &mut S, bio: &mut BioBuf) -> io::Result<()> {
    if !bio.has_pending_tx() {
        return Ok(());
    }
    let tx = bio.take_tx();
    let BufResult(res, sent) = io.write_all(tx).await;
    bio.recycle_tx(sent);
    res?;
    io.flush().await
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TlsStream<S> {
    async fn read<B: IoBufMut>(&mut self, mut buf: B) -> BufResult<usize, B> {
        if buf.as_uninit().is_empty() {
            return BufResult(Ok(0), buf);
        }

        loop {
            match self.codec.read_plaintext_uninit(buf.as_uninit()) {
                Ok(TlsReadOutcome::Bytes(n)) => {
                    // SAFETY: BoringSSL `ssl_read_uninit` 已向 `buf.as_uninit()[..n]` 写入 `n` 字节有效数据，
                    // 且 `AsyncRead::read` 契约要求覆盖起始位置并将长度设为 `n`。
                    unsafe { buf.set_len(n) };
                    if let Err(e) = flush_bio_tx(&mut self.inner, self.codec.ssl.get_mut()).await {
                        return BufResult(Err(e), buf);
                    }
                    return BufResult(Ok(n), buf);
                }
                Ok(TlsReadOutcome::Eof) => {
                    // SAFETY: EOF 读入 0 字节，`set_len(0)` 恒合法。
                    unsafe { buf.set_len(0) };
                    return BufResult(Ok(0), buf);
                }
                Ok(TlsReadOutcome::WantRead) => {
                    if let Err(e) = flush_bio_tx(&mut self.inner, self.codec.ssl.get_mut()).await {
                        return BufResult(Err(e), buf);
                    }
                    self.net_rx_buf.clear();
                    let BufResult(res, b) = self.inner.read(std::mem::take(&mut self.net_rx_buf)).await;
                    self.net_rx_buf = b;
                    match res {
                        Ok(0) => self.codec.set_rx_eof(),
                        Ok(n) => {
                            self.net_rx_buf.truncate(n);
                            self.codec.push_rx_ciphertext_buf(&mut self.net_rx_buf);
                            if self.net_rx_buf.capacity() < NET_RX_BUF_CAP {
                                self.net_rx_buf.reserve(NET_RX_BUF_CAP);
                            }
                        }
                        Err(e) => return BufResult(Err(e), buf),
                    }
                }
                Err(e) => {
                    return BufResult(Err(io::Error::other(e.to_string())), buf);
                }
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for TlsStream<S> {
    async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
        let slice = buf.as_init();
        if slice.is_empty() {
            return BufResult(Ok(0), buf);
        }
        let written = match self.codec.write_plaintext(slice) {
            Ok(n) => n,
            Err(e) => return BufResult(Err(io::Error::other(e.to_string())), buf),
        };
        if let Err(e) = flush_bio_tx(&mut self.inner, self.codec.ssl.get_mut()).await {
            return BufResult(Err(e), buf);
        }
        BufResult(Ok(written), buf)
    }

    async fn flush(&mut self) -> io::Result<()> {
        flush_bio_tx(&mut self.inner, self.codec.ssl.get_mut()).await
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        let _ = self.codec.shutdown_step();
        let _ = flush_bio_tx(&mut self.inner, self.codec.ssl.get_mut()).await;
        self.inner.shutdown().await
    }
}

// ───────────────────────── MaybeTlsStream ─────────────────────────

/// 统一承载明文流或 TLS 加密流的静态分发枚举（零 `dyn` 装箱）。
pub enum MaybeTlsStream<S> {
    Plain(S),
    Tls(Box<TlsStream<S>>),
}

impl<S> MaybeTlsStream<S> {
    /// 若为 TLS 流则返回握手协商选中的 ALPN 协议字节。
    #[inline]
    pub fn selected_alpn(&self) -> Option<&[u8]> {
        match self {
            Self::Plain(_) => None,
            Self::Tls(tls) => tls.selected_alpn(),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for MaybeTlsStream<S> {
    async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
        match self {
            Self::Plain(s) => s.read(buf).await,
            Self::Tls(tls) => tls.read(buf).await,
        }
    }

    async fn read_vectored<V: compio::buf::IoVectoredBufMut>(
        &mut self,
        buf: V,
    ) -> BufResult<usize, V> {
        match self {
            Self::Plain(s) => s.read_vectored(buf).await,
            Self::Tls(tls) => tls.read_vectored(buf).await,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for MaybeTlsStream<S> {
    async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
        match self {
            Self::Plain(s) => s.write(buf).await,
            Self::Tls(tls) => tls.write(buf).await,
        }
    }

    async fn write_vectored<T: compio::buf::IoVectoredBuf>(
        &mut self,
        buf: T,
    ) -> BufResult<usize, T> {
        match self {
            Self::Plain(s) => s.write_vectored(buf).await,
            Self::Tls(tls) => tls.write_vectored(buf).await,
        }
    }

    async fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush().await,
            Self::Tls(tls) => tls.flush().await,
        }
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.shutdown().await,
            Self::Tls(tls) => tls.shutdown().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boring::asn1::Asn1Time;
    use boring::bn::{BigNum, MsbOption};
    use boring::ec::{EcGroup, EcKey};
    use boring::hash::MessageDigest;
    use boring::nid::Nid;
    use boring::pkey::PKey;
    use boring::ssl::{AlpnError, SslAcceptor};
    use boring::x509::extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName};
    use boring::x509::{X509Builder, X509Name};
    use compio::io::AsyncReadExt;
    use compio::net::TcpStream as CompioTcpStream;
    use std::net::TcpListener;
    use std::thread;

    fn generate_test_ca_and_leaf() -> (Vec<u8>, X509, PKey<boring::pkey::Private>) {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let ca_key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();

        let mut ca_name = X509Name::builder().unwrap();
        ca_name.append_entry_by_text("CN", "dtool-test-ca").unwrap();
        let ca_name = ca_name.build();

        let mut ca_builder = X509Builder::new().unwrap();
        ca_builder.set_version(2).unwrap();
        let mut serial = BigNum::new().unwrap();
        serial.rand(64, MsbOption::MAYBE_ZERO, false).unwrap();
        ca_builder
            .set_serial_number(&serial.to_asn1_integer().unwrap())
            .unwrap();
        ca_builder.set_subject_name(&ca_name).unwrap();
        ca_builder.set_issuer_name(&ca_name).unwrap();
        ca_builder.set_pubkey(&ca_key).unwrap();
        ca_builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        ca_builder
            .set_not_after(&Asn1Time::days_from_now(30).unwrap())
            .unwrap();
        ca_builder
            .append_extension(&BasicConstraints::new().critical().ca().build().unwrap())
            .unwrap();
        ca_builder
            .append_extension(
                &KeyUsage::new()
                    .critical()
                    .key_cert_sign()
                    .crl_sign()
                    .build()
                    .unwrap(),
            )
            .unwrap();
        ca_builder.sign(&ca_key, MessageDigest::sha256()).unwrap();
        let ca_cert = ca_builder.build();
        let ca_pem = ca_cert.to_pem().unwrap();

        let leaf_key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
        let mut leaf_name = X509Name::builder().unwrap();
        leaf_name.append_entry_by_text("CN", "localhost").unwrap();
        let leaf_name = leaf_name.build();

        let mut leaf_builder = X509Builder::new().unwrap();
        leaf_builder.set_version(2).unwrap();
        let mut leaf_serial = BigNum::new().unwrap();
        leaf_serial.rand(64, MsbOption::MAYBE_ZERO, false).unwrap();
        leaf_builder
            .set_serial_number(&leaf_serial.to_asn1_integer().unwrap())
            .unwrap();
        leaf_builder.set_subject_name(&leaf_name).unwrap();
        leaf_builder.set_issuer_name(&ca_name).unwrap();
        leaf_builder.set_pubkey(&leaf_key).unwrap();
        leaf_builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        leaf_builder
            .set_not_after(&Asn1Time::days_from_now(30).unwrap())
            .unwrap();
        leaf_builder
            .append_extension(&BasicConstraints::new().build().unwrap())
            .unwrap();
        leaf_builder
            .append_extension(
                &KeyUsage::new()
                    .critical()
                    .digital_signature()
                    .key_encipherment()
                    .build()
                    .unwrap(),
            )
            .unwrap();
        leaf_builder
            .append_extension(&ExtendedKeyUsage::new().server_auth().build().unwrap())
            .unwrap();
        let san = {
            let ctx = leaf_builder.x509v3_context(Some(&ca_cert), None);
            SubjectAlternativeName::new()
                .dns("localhost")
                .ip("127.0.0.1")
                .build(&ctx)
                .unwrap()
        };
        leaf_builder.append_extension(&san).unwrap();
        leaf_builder.sign(&ca_key, MessageDigest::sha256()).unwrap();
        let leaf_cert = leaf_builder.build();

        (ca_pem, leaf_cert, leaf_key)
    }

    #[compio::test]
    async fn boring_tls_handshake_alpn_and_cert_verification() {
        let (ca_pem, leaf_cert, leaf_key) = generate_test_ca_and_leaf();

        let mut acc_builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        acc_builder.set_certificate(&leaf_cert).unwrap();
        acc_builder.set_private_key(&leaf_key).unwrap();
        acc_builder.set_alpn_select_callback(|_ssl, client_protos| {
            // 若客户端提供 h2 则选 h2，否则选 http/1.1
            let mut i = 0;
            let mut has_h1 = false;
            while i < client_protos.len() {
                let len = client_protos[i] as usize;
                let proto = &client_protos[i + 1..i + 1 + len];
                if proto == b"h2" {
                    return Ok(b"h2");
                }
                if proto == b"http/1.1" {
                    has_h1 = true;
                }
                i += 1 + len;
            }
            if has_h1 {
                Ok(b"http/1.1")
            } else {
                Err(AlpnError::NOACK)
            }
        });
        let acceptor = acc_builder.build();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_handle = thread::spawn(move || {
            for _ in 0..3 {
                let (tcp, _) = listener.accept().unwrap();
                if let Ok(mut tls) = acceptor.accept(tcp) {
                    let mut req = [0u8; 4];
                    if tls.read_exact(&mut req).is_ok() {
                        let _ = tls.write_all(b"pong");
                        let _ = tls.flush();
                    }
                }
            }
        });

        // 1. 未配置自定义 CA 且开启验证时，应拒绝自签名证书
        let untrusted_cfg = TlsConfig::default().with_system_root_certs(false);
        let untrusted_ctx = build_boring_ssl_context_builder(&untrusted_cfg, Some(ALPN_H2_HTTP11))
            .unwrap()
            .build();
        let tcp1 = CompioTcpStream::connect(addr).await.unwrap();
        assert!(
            connect_tls_stream(&untrusted_ctx, "127.0.0.1", true, tcp1)
                .await
                .is_err(),
            "未信任自签名 CA 时必须拒绝握手"
        );

        // 2. 配置自定义 CA，通过 IP SAN 校验并协商 ALPN h2 + 往返收发
        let trusted_cfg = TlsConfig::default()
            .with_system_root_certs(false)
            .with_extra_root_cert_pem(ca_pem);
        let trusted_ctx = build_boring_ssl_context_builder(&trusted_cfg, Some(ALPN_H2_HTTP11))
            .unwrap()
            .build();
        let tcp2 = CompioTcpStream::connect(addr).await.unwrap();
        let mut tls2 = connect_tls_stream(&trusted_ctx, "127.0.0.1", true, tcp2)
            .await
            .unwrap();
        assert_eq!(tls2.selected_alpn(), Some(b"h2".as_slice()));
        let BufResult(w_res, _) = tls2.write_all(b"ping").await;
        w_res.unwrap();
        let BufResult(r_res, resp) = tls2.read_exact(Vec::with_capacity(4)).await;
        r_res.unwrap();
        assert_eq!(&resp[..], b"pong");

        // 3. danger_accept_invalid_certs + 仅通告 http/1.1
        let insecure_cfg = TlsConfig::default().with_danger_accept_invalid_certs(true);
        let insecure_ctx = build_boring_ssl_context_builder(&insecure_cfg, Some(ALPN_HTTP11))
            .unwrap()
            .build();
        let tcp3 = CompioTcpStream::connect(addr).await.unwrap();
        let mut tls3 = connect_tls_stream(&insecure_ctx, "localhost", false, tcp3)
            .await
            .unwrap();
        assert_eq!(tls3.selected_alpn(), Some(b"http/1.1".as_slice()));
        let BufResult(w_res, _) = tls3.write_all(b"ping").await;
        w_res.unwrap();
        let BufResult(r_res, resp3) = tls3.read_exact(Vec::with_capacity(4)).await;
        r_res.unwrap();
        assert_eq!(&resp3[..], b"pong");

        server_handle.join().unwrap();
    }

    #[test]
    fn bio_buf_push_rx_buf_zero_copy_swaps_and_handles_residual() {
        let mut bio = BioBuf::new();
        let mut net_buf = Vec::with_capacity(64 * 1024);
        net_buf.extend_from_slice(b"ciphertext-block-1");
        let original_ptr = net_buf.as_ptr();

        // 内部为空时，push_rx_buf 必须直接交换底层堆指针实现零拷贝移交
        bio.push_rx_buf(&mut net_buf);
        assert!(Vec::is_empty(&net_buf));
        assert_eq!(bio.rx.as_ptr(), original_ptr);

        // 仅消费前缀后再次喂入，存在未读残余时应安全回退追加而不丢字节
        let mut part = [0u8; 10];
        assert_eq!(bio.read(&mut part).unwrap(), 10);
        assert_eq!(&part, b"ciphertext");

        let mut net_buf2 = b"-block-2".to_vec();
        bio.push_rx_buf(&mut net_buf2);
        assert!(Vec::is_empty(&net_buf2));

        let mut rest = Vec::new();
        bio.set_rx_eof();
        bio.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"-block-1-block-2");
    }
}
