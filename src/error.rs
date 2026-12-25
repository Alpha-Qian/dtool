//! 顶层错误重导出。

pub use crate::download::error::{DownloadError, TransportError};
pub use crate::download::result::{TaskFailure, TaskInitedError, TaskUninitedError};
pub use crate::transport::h2::H2Error;
pub use crate::transport::h3::H3Error;
pub use crate::transport::header_praser::HeaderError;
pub use crate::transport::http_methods::H1Error;
pub use crate::transport::tls::TlsError;
