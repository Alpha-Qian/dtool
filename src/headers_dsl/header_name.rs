//! 保留 HTTP/1.1 原始大小写与 HTTP/2 / HTTP/3 规范小写的 Header 名称封装。

use std::borrow::Cow;

use bytes::Bytes;
use http::header::{HeaderName, InvalidHeaderName};

/// 同时保存原始大小写（用于 H11）和规范小写（用于 H2/H3 与冲突检测）的 Header 名称。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CaseHeaderName {
    raw: Cow<'static, str>,
    canonical: HeaderName,
}

impl CaseHeaderName {
    /// 校验并构造保留原始大小写的 Header 名称。
    pub fn try_new(raw: impl Into<Cow<'static, str>>) -> Result<Self, InvalidHeaderName> {
        let raw = raw.into();
        let canonical = HeaderName::from_bytes(raw.as_bytes())?;
        Ok(Self { raw, canonical })
    }

    /// 从静态字符串构造（若非法则 panic，适合编写静态 DSL 模板）。
    pub fn from_static(raw: &'static str) -> Self {
        let canonical = HeaderName::from_bytes(raw.as_bytes()).expect("invalid static header name");
        Self {
            raw: Cow::Borrowed(raw),
            canonical,
        }
    }

    /// 从规范小写的 `http::HeaderName` 构造。
    pub fn from_header_name(canonical: HeaderName) -> Self {
        let raw = Cow::Owned(canonical.as_str().to_string());
        Self { raw, canonical }
    }

    #[inline]
    pub fn raw(&self) -> &str {
        &self.raw
    }

    #[inline]
    pub fn raw_bytes(&self) -> Bytes {
        match &self.raw {
            Cow::Borrowed(s) => Bytes::from_static(s.as_bytes()),
            Cow::Owned(s) => Bytes::copy_from_slice(s.as_bytes()),
        }
    }

    #[inline]
    pub fn canonical(&self) -> &HeaderName {
        &self.canonical
    }
}

impl From<HeaderName> for CaseHeaderName {
    fn from(value: HeaderName) -> Self {
        Self::from_header_name(value)
    }
}

impl TryFrom<&'static str> for CaseHeaderName {
    type Error = InvalidHeaderName;

    fn try_from(value: &'static str) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl TryFrom<String> for CaseHeaderName {
    type Error = InvalidHeaderName;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}
