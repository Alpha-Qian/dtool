//! Headers DSL 构建与编译错误类型定义。

use http::header::{InvalidHeaderName, InvalidHeaderValue};
use thiserror::Error;

use crate::headers_dsl::slot::InnerHeader;

/// 构建 DSL 或编译协议头时可能出现的错误。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HeaderDslError {
    #[error("无效的请求头名称: {0}")]
    InvalidName(String),
    #[error("无效的请求头值: {0}")]
    InvalidValue(String),
    #[error("严格模式下缺少必需的内置请求头: {0:?}")]
    MissingRequiredHeader(InnerHeader),
}

impl From<InvalidHeaderName> for HeaderDslError {
    fn from(err: InvalidHeaderName) -> Self {
        Self::InvalidName(err.to_string())
    }
}

impl From<InvalidHeaderValue> for HeaderDslError {
    fn from(err: InvalidHeaderValue) -> Self {
        Self::InvalidValue(err.to_string())
    }
}
