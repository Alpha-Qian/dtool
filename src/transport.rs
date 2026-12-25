//! 网络传输抽象、BoringSSL TLS、HTTP/1.1、自研 HTTP/2 与 `quiche` HTTP/3 多协议引擎子系统。

pub mod chunk_transport;
pub(crate) mod client_session;
pub mod cookie_interface;
pub mod dns;
pub mod h2;
pub mod h3;
pub mod header_methods;
pub mod header_praser;
pub mod http_methods;
pub mod interface;
pub mod prase_headers;
pub mod tls;

pub use chunk_transport::ChunkedDecoder;
pub use cookie_interface::{CookieJar, MemoryCookieError, MemoryCookieJar, NoopCookie};
pub use dns::SystemDns;
pub use h2::{H2ClientHandle, H2Config, H2DriverInit, H2Error, H2ResponseHead, H2ResponseStream};
pub use h3::{H3ClientHandle, H3Config, H3DriverInit, H3Error, H3ResponseHead, H3ResponseStream};
pub use header_praser::{
    CheckExt, DefaultHeaderStrategy, HeaderError, HeaderIter, HeaderStrategy, PackedTaskMeta,
};
pub use http_methods::H1Error;
pub use interface::{
    AlpnProtocol, BoringTlsConnector, DNS, DefaultConnector, HttpStream, HttpVersion,
    HttpVersionPref, NegotiatedTransport, StreamTransport, StreamTransportError, TcpConnectError,
    TcpConnector, TransportConnectError, TransportProvider,
};
pub use prase_headers::{ContentRange, ResponseMeta};
pub use tls::{MaybeTlsStream, TlsCodec, TlsConfig, TlsError, TlsStream};
