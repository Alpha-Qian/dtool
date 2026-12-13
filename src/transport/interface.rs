//! 传输层外部可注入抽象 Trait（[`CookieJar`]、[`DNS`]、[`HttpStream`]）与默认明文 TCP 连接器。

use std::io;
use std::net::SocketAddr;

use compio::io::{AsyncRead, AsyncWrite};
use compio::net::TcpStream;
use http::Uri;
use thiserror::Error;

pub use super::cookie_interface::{CookieJar, MemoryCookieError, MemoryCookieJar, NoopCookie};
pub use super::dns::SystemDns;

/// 异步 DNS 解析抽象。
///
/// 采用 `&self` 以便多流并发连接时可同时解析不同重定向目标而无可变借用冲突。
#[allow(async_fn_in_trait)]
pub trait DNS {
    type Error: std::error::Error + 'static;

    /// 将 `(host, port)` 解析为可尝试连接的 [`SocketAddr`] 列表。
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, Self::Error>;
}

/// 底层 HTTP 字节流连接器抽象（可用于注入明文 TCP、TLS 或 HTTP/SOCKS 代理流）。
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

/// [`TcpConnector`] 建立连接时可能产生的错误。
#[derive(Debug, Error)]
pub enum TcpConnectError {
    #[error("不支持的协议 scheme '{0}'（默认 TcpConnector 仅支持 http，https 请注入支持 TLS 的 HttpStream 实现）")]
    UnsupportedScheme(String),
    #[error("TCP 连接失败: {0}")]
    Io(#[from] io::Error),
}

/// 基于 `compio::net::TcpStream` 的默认明文 HTTP/1.1 连接器。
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
