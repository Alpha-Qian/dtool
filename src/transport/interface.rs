//! 传输层外部可注入抽象 Trait（[`CookieJar`]、[`DNS`]、[`HttpStream`]、[`TransportProvider`]）
//! 以及默认全协议连接器（[`DefaultConnector`]：明文 TCP + BoringSSL TLS ALPN H1/H2 + `quiche` UDP/QUIC H3）。

use std::cell::UnsafeCell;
use std::fmt;
use std::io;
use std::net::SocketAddr;

use boring::ssl::SslContext;
use compio::buf::{BufResult, IoBuf, IoBufMut};
use compio::io::{AsyncRead, AsyncWrite};
use compio::net::TcpStream;
use http::Uri;
use thiserror::Error;

pub use super::cookie_interface::{CookieJar, MemoryCookieError, MemoryCookieJar, NoopCookie};
pub use super::dns::SystemDns;
use super::h3::{H3ClientHandle, H3Config, H3DriverInit, H3Error, connect_h3};
use super::tls::{
    ALPN_H2, ALPN_H2_HTTP11, ALPN_HTTP11, MaybeTlsStream, TlsCodec, TlsConfig, TlsError,
    build_boring_ssl_context_builder, connect_tls_stream,
};

/// 实际协商或使用的 HTTP 协议版本。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpVersion {
    Http11,
    Http2,
    Http3,
}

impl fmt::Display for HttpVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http11 => f.write_str("HTTP/1.1"),
            Self::Http2 => f.write_str("HTTP/2"),
            Self::Http3 => f.write_str("HTTP/3"),
        }
    }
}

/// 客户端请求偏好的 HTTP 协议版本策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HttpVersionPref {
    /// 自动协商（默认）：`http://` 使用 HTTP/1.1；`https://` 通过 TLS ALPN 优先协商 `h2`，不支持则回退 `http/1.1`
    #[default]
    Auto,
    /// 强制仅使用 HTTP/1.1（`https://` ALPN 仅通告 `http/1.1`）
    Http11,
    /// 强制使用 HTTP/2（`https://` ALPN 仅通告 `h2`；`http://` 使用明文 h2c Prior Knowledge）
    Http2,
    /// 优先尝试 HTTP/3（QUIC），若目标为 `http://` 或 QUIC 建连失败则平滑回退至 TCP/TLS（H2 / HTTP/1.1）
    Http3,
    /// 强制仅使用 HTTP/3（QUIC），禁止回退（非 `https://` 或 QUIC 建连失败直接报错）
    Http3Only,
}

/// TCP / TLS 握手阶段协商出的应用层协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlpnProtocol {
    Http11,
    H2,
}

/// 异步 DNS 解析抽象。
///
/// 采用 `&self` 以便多流并发连接时可同时解析不同重定向目标而无可变借用冲突。
#[allow(async_fn_in_trait)]
pub trait DNS {
    type Error: std::error::Error + 'static;

    /// 将 `(host, port)` 解析为可尝试连接的 [`SocketAddr`] 列表。
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, Self::Error>;
}

/// 底层 HTTP 字节流连接器抽象（可用于注入明文 TCP、自定义 TLS 或 HTTP/SOCKS 代理流）。
///
/// 保持简洁向后兼容；配合 [`StreamTransport`] 或 [`crate::Client::new`] 可零改动接入客户端。
#[allow(async_fn_in_trait)]
pub trait HttpStream {
    type Stream: AsyncRead + AsyncWrite + Unpin + 'static;
    type Error: std::error::Error + 'static;

    /// 使用目标 `uri`（可供 TLS SNI 或代理使用）与解析得到的 `addrs` 建立异步读写流。
    async fn connect(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
    ) -> Result<Self::Stream, Self::Error>;
}

/// TCP / TLS 建连完成后产出的已协商传输通道（HTTP/1.1 单流或 HTTP/2 全双工半部 + 可选 TLS 编解码器）。
pub enum NegotiatedTransport<H1St, H2R, H2W> {
    H1(H1St),
    H2 {
        rx: H2R,
        tx: H2W,
        tls: Option<TlsCodec>,
    },
}

/// 多协议统一传输提供者抽象（负责按目标 URI、地址列表、协议偏好与 TLS/H3 配置建立底层连接）。
#[allow(async_fn_in_trait)]
pub trait TransportProvider {
    /// HTTP/1.1 单连接读写流类型
    type H1Stream: AsyncRead + AsyncWrite + Unpin + 'static;
    /// HTTP/2 全双工底层读半部类型
    type H2Read: AsyncRead + Unpin + 'static;
    /// HTTP/2 全双工底层写半部类型
    type H2Write: AsyncWrite + Unpin + 'static;
    /// 建连错误类型
    type Error: std::error::Error + 'static;

    /// 建立 TCP 或 TLS 连接并按 ALPN / 协议偏好产出 HTTP/1.1 或 HTTP/2 传输通道。
    async fn connect_tcp_or_tls(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
        pref: HttpVersionPref,
        tls_cfg: &TlsConfig,
    ) -> Result<NegotiatedTransport<Self::H1Stream, Self::H2Read, Self::H2Write>, Self::Error>;

    /// 建立基于 UDP/QUIC 的 HTTP/3 多路复用连接，返回客户端句柄与无 `spawn` 驱动初始化包。
    async fn connect_h3(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
        tls_cfg: &TlsConfig,
        h3_cfg: &H3Config,
    ) -> Result<(H3ClientHandle, H3DriverInit), Self::Error>;
}

// ───────────────────────── 错误类型 ─────────────────────────

/// [`TcpConnector`] 建立明文连接时可能产生的错误。
#[derive(Debug, Error)]
pub enum TcpConnectError {
    #[error("不支持的协议 scheme '{0}'（明文 TcpConnector 仅支持 http，https 请使用 DefaultConnector 或注入支持 TLS 的连接器）")]
    UnsupportedScheme(String),
    #[error("明文 TcpConnector 不支持 {0}")]
    UnsupportedProtocol(&'static str),
    #[error("TCP 连接失败: {0}")]
    Io(#[from] io::Error),
}

/// [`DefaultConnector`] / [`BoringTlsConnector`] 建连时可能产生的错误。
#[derive(Debug, Error)]
pub enum TransportConnectError {
    #[error("不支持的协议 scheme '{0}'（仅支持 http 与 https）")]
    UnsupportedScheme(String),
    #[error("当前连接器不支持 {0}")]
    UnsupportedProtocol(&'static str),
    #[error("TCP 网络连接失败: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error(transparent)]
    H3(#[from] H3Error),
}

/// 包装自定义 [`HttpStream`] 的 [`StreamTransport`] 错误。
#[derive(Debug, Error)]
pub enum StreamTransportError<E: std::error::Error + 'static> {
    #[error(transparent)]
    Inner(#[from] E),
    #[error("自定义 HttpStream 适配器不支持 {0}")]
    UnsupportedProtocol(&'static str),
}

// ───────────────────────── TcpConnector（纯明文） ─────────────────────────

/// 基于 `compio::net::TcpStream` 的明文连接器（支持 HTTP/1.1 与 h2c Prior Knowledge）。
#[derive(Debug, Default, Clone, Copy)]
pub struct TcpConnector;

impl HttpStream for TcpConnector {
    type Stream = TcpStream;
    type Error = TcpConnectError;

    async fn connect(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
    ) -> Result<Self::Stream, Self::Error> {
        if let Some(scheme) = uri.scheme_str()
            && !scheme.eq_ignore_ascii_case("http")
        {
            return Err(TcpConnectError::UnsupportedScheme(scheme.to_string()));
        }
        let stream = TcpStream::connect(addrs).await?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }
}

impl TransportProvider for TcpConnector {
    type H1Stream = TcpStream;
    type H2Read = TcpStream;
    type H2Write = TcpStream;
    type Error = TcpConnectError;

    async fn connect_tcp_or_tls(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
        pref: HttpVersionPref,
        _tls_cfg: &TlsConfig,
    ) -> Result<NegotiatedTransport<Self::H1Stream, Self::H2Read, Self::H2Write>, Self::Error> {
        let tcp = <Self as HttpStream>::connect(self, uri, addrs).await?;
        if pref == HttpVersionPref::Http2 {
            let (rx, tx) = tcp.into_split();
            Ok(NegotiatedTransport::H2 { rx, tx, tls: None })
        } else {
            Ok(NegotiatedTransport::H1(tcp))
        }
    }

    async fn connect_h3(
        &self,
        _uri: &Uri,
        _addrs: &[SocketAddr],
        _tls_cfg: &TlsConfig,
        _h3_cfg: &H3Config,
    ) -> Result<(H3ClientHandle, H3DriverInit), Self::Error> {
        Err(TcpConnectError::UnsupportedProtocol(
            "HTTP/3 (QUIC)，请使用 DefaultConnector",
        ))
    }
}

// ───────────────────────── DefaultConnector & BoringTlsConnector ─────────────────────────

/// 缓存单线程下已构建的 BoringSSL [`SslContext`]，避免多段并发建连时重复解析系统根证书。
struct CachedTlsContexts {
    config: TlsConfig,
    alpn_auto: SslContext,
    alpn_h1: SslContext,
    alpn_h2: SslContext,
}

impl CachedTlsContexts {
    fn build(config: &TlsConfig) -> Result<Self, TlsError> {
        let alpn_auto = build_boring_ssl_context_builder(config, Some(ALPN_H2_HTTP11))?.build();
        let alpn_h1 = build_boring_ssl_context_builder(config, Some(ALPN_HTTP11))?.build();
        let alpn_h2 = build_boring_ssl_context_builder(config, Some(ALPN_H2))?.build();
        Ok(Self {
            config: config.clone(),
            alpn_auto,
            alpn_h1,
            alpn_h2,
        })
    }

    fn context_for(&self, pref: HttpVersionPref) -> &SslContext {
        match pref {
            HttpVersionPref::Http11 => &self.alpn_h1,
            HttpVersionPref::Http2 => &self.alpn_h2,
            HttpVersionPref::Auto | HttpVersionPref::Http3 | HttpVersionPref::Http3Only => {
                &self.alpn_auto
            }
        }
    }
}

/// 基于 `quiche` 内置 BoringSSL 的 TCP + TLS（HTTP/1.1 + HTTP/2）连接器。
pub struct BoringTlsConnector {
    tls_cache: UnsafeCell<Option<CachedTlsContexts>>,
    default_tls: TlsConfig,
}

impl Default for BoringTlsConnector {
    fn default() -> Self {
        Self::new(TlsConfig::default())
    }
}

impl BoringTlsConnector {
    /// 使用指定默认 [`TlsConfig`] 创建 BoringSSL TCP+TLS 连接器。
    pub fn new(default_tls: TlsConfig) -> Self {
        Self {
            tls_cache: UnsafeCell::new(None),
            default_tls,
        }
    }

    fn get_or_build_ctx(
        &self,
        tls_cfg: &TlsConfig,
        pref: HttpVersionPref,
    ) -> Result<SslContext, TlsError> {
        // SAFETY: 单线程运行时内同步查询并更新缓存，克隆 BoringSSL 引用计数 `SslContext` 后立即释放借用。
        let slot = unsafe { &mut *self.tls_cache.get() };
        let matches = slot.as_ref().is_some_and(|c| &c.config == tls_cfg);
        if !matches {
            *slot = Some(CachedTlsContexts::build(tls_cfg)?);
        }
        Ok(slot.as_ref().unwrap().context_for(pref).clone())
    }

    async fn connect_tcp_tls_inner(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
        pref: HttpVersionPref,
        tls_cfg: &TlsConfig,
    ) -> Result<NegotiatedTransport<MaybeTlsStream<TcpStream>, TcpStream, TcpStream>, TransportConnectError>
    {
        let scheme = uri.scheme_str().unwrap_or("http");
        if scheme.eq_ignore_ascii_case("http") {
            let tcp = TcpStream::connect(addrs).await?;
            let _ = tcp.set_nodelay(true);
            if pref == HttpVersionPref::Http2 {
                let (rx, tx) = tcp.into_split();
                return Ok(NegotiatedTransport::H2 { rx, tx, tls: None });
            }
            return Ok(NegotiatedTransport::H1(MaybeTlsStream::Plain(tcp)));
        }

        if !scheme.eq_ignore_ascii_case("https") {
            return Err(TransportConnectError::UnsupportedScheme(scheme.to_string()));
        }

        let host = uri.host().ok_or(TlsError::InvalidHost)?;
        let tcp = TcpStream::connect(addrs).await?;
        let _ = tcp.set_nodelay(true);

        let ctx = self.get_or_build_ctx(tls_cfg, pref)?;
        let tls_stream =
            connect_tls_stream(&ctx, host, !tls_cfg.danger_accept_invalid_certs, tcp).await?;

        if tls_stream.selected_alpn() == Some(b"h2") {
            let (tcp, codec) = tls_stream.into_parts();
            let (rx, tx) = tcp.into_split();
            Ok(NegotiatedTransport::H2 {
                rx,
                tx,
                tls: Some(codec),
            })
        } else if pref == HttpVersionPref::Http2 {
            let actual = tls_stream
                .selected_alpn()
                .map(|p| String::from_utf8_lossy(p).into_owned());
            Err(TransportConnectError::Tls(TlsError::AlpnMismatch {
                expected: "h2",
                actual,
            }))
        } else {
            Ok(NegotiatedTransport::H1(MaybeTlsStream::Tls(tls_stream)))
        }
    }
}

impl HttpStream for BoringTlsConnector {
    type Stream = MaybeTlsStream<TcpStream>;
    type Error = TransportConnectError;

    async fn connect(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
    ) -> Result<Self::Stream, Self::Error> {
        match self
            .connect_tcp_tls_inner(uri, addrs, HttpVersionPref::Http11, &self.default_tls)
            .await?
        {
            NegotiatedTransport::H1(s) => Ok(s),
            NegotiatedTransport::H2 { .. } => unreachable!("Http11 偏好只会产出 H1 流"),
        }
    }
}

impl TransportProvider for BoringTlsConnector {
    type H1Stream = MaybeTlsStream<TcpStream>;
    type H2Read = TcpStream;
    type H2Write = TcpStream;
    type Error = TransportConnectError;

    async fn connect_tcp_or_tls(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
        pref: HttpVersionPref,
        tls_cfg: &TlsConfig,
    ) -> Result<NegotiatedTransport<Self::H1Stream, Self::H2Read, Self::H2Write>, Self::Error> {
        self.connect_tcp_tls_inner(uri, addrs, pref, tls_cfg).await
    }

    async fn connect_h3(
        &self,
        _uri: &Uri,
        _addrs: &[SocketAddr],
        _tls_cfg: &TlsConfig,
        _h3_cfg: &H3Config,
    ) -> Result<(H3ClientHandle, H3DriverInit), Self::Error> {
        Err(TransportConnectError::UnsupportedProtocol(
            "HTTP/3 (QUIC)，请使用 DefaultConnector",
        ))
    }
}

/// `dtool` 默认全协议连接器：
/// - `http://` -> 明文 TCP（HTTP/1.1 或 `HttpVersionPref::Http2` 下的明文 h2c）；
/// - `https://` -> 基于 `quiche` 内置 BoringSSL 的 TLS ALPN（自动协商 HTTP/2 与 HTTP/1.1）；
/// - `https://` (HTTP/3) -> 基于 `quiche` + `compio::net::UdpSocket` 的 QUIC/HTTP/3。
#[derive(Default)]
pub struct DefaultConnector {
    tcp_tls: BoringTlsConnector,
}

impl DefaultConnector {
    /// 使用默认配置创建全协议连接器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl TransportProvider for DefaultConnector {
    type H1Stream = MaybeTlsStream<TcpStream>;
    type H2Read = TcpStream;
    type H2Write = TcpStream;
    type Error = TransportConnectError;

    async fn connect_tcp_or_tls(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
        pref: HttpVersionPref,
        tls_cfg: &TlsConfig,
    ) -> Result<NegotiatedTransport<Self::H1Stream, Self::H2Read, Self::H2Write>, Self::Error> {
        self.tcp_tls
            .connect_tcp_tls_inner(uri, addrs, pref, tls_cfg)
            .await
    }

    async fn connect_h3(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
        tls_cfg: &TlsConfig,
        h3_cfg: &H3Config,
    ) -> Result<(H3ClientHandle, H3DriverInit), Self::Error> {
        connect_h3(uri, addrs, tls_cfg, h3_cfg)
            .await
            .map_err(TransportConnectError::H3)
    }
}

// ───────────────────────── StreamTransport<H> 兼容适配器 ─────────────────────────

/// 零尺寸占位 I/O 类型，仅用于纯 HTTP/1.1 [`StreamTransport`] 满足 [`TransportProvider`] 关联类型约束。
#[derive(Debug, Default)]
pub struct UnusedH2Io;

impl AsyncRead for UnusedH2Io {
    async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
        BufResult(
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "StreamTransport 不支持 HTTP/2",
            )),
            buf,
        )
    }
}

impl AsyncWrite for UnusedH2Io {
    async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
        BufResult(
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "StreamTransport 不支持 HTTP/2",
            )),
            buf,
        )
    }

    async fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 将任意实现了 [`HttpStream`] 的自定义单流连接器零开销适配为 [`TransportProvider`]。
#[derive(Debug, Clone)]
pub struct StreamTransport<H>(pub H);

impl<H: HttpStream> TransportProvider for StreamTransport<H> {
    type H1Stream = H::Stream;
    type H2Read = UnusedH2Io;
    type H2Write = UnusedH2Io;
    type Error = StreamTransportError<H::Error>;

    async fn connect_tcp_or_tls(
        &self,
        uri: &Uri,
        addrs: &[SocketAddr],
        pref: HttpVersionPref,
        _tls_cfg: &TlsConfig,
    ) -> Result<NegotiatedTransport<Self::H1Stream, Self::H2Read, Self::H2Write>, Self::Error> {
        if pref == HttpVersionPref::Http2 {
            return Err(StreamTransportError::UnsupportedProtocol(
                "强制 HTTP/2，请实现 TransportProvider 或使用 DefaultConnector",
            ));
        }
        let stream = self.0.connect(uri, addrs).await?;
        Ok(NegotiatedTransport::H1(stream))
    }

    async fn connect_h3(
        &self,
        _uri: &Uri,
        _addrs: &[SocketAddr],
        _tls_cfg: &TlsConfig,
        _h3_cfg: &H3Config,
    ) -> Result<(H3ClientHandle, H3DriverInit), Self::Error> {
        Err(StreamTransportError::UnsupportedProtocol(
            "HTTP/3 (QUIC)，请实现 TransportProvider 或使用 DefaultConnector",
        ))
    }
}
