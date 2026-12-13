//! 网络传输抽象、HTTP/1.1 协议引擎、头部策略校验与原地分块解码子系统。

pub mod chunk_transport;
pub mod cookie_interface;
pub mod dns;
pub mod header_methods;
pub mod header_praser;
pub mod http_methods;
pub mod interface;
pub mod prase_headers;

pub use chunk_transport::ChunkedDecoder;
pub use cookie_interface::{CookieJar, MemoryCookieError, MemoryCookieJar, NoopCookie};
pub use dns::SystemDns;
pub use header_praser::{
    CheckExt, DefaultHeaderStrategy, HeaderError, HeaderIter, HeaderStrategy, PackedTaskMeta,
};
pub use http_methods::H1Error;
pub use interface::{DNS, HttpStream, TcpConnectError, TcpConnector};
pub use prase_headers::{ContentRange, ResponseMeta};
