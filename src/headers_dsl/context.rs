//! 请求编译上下文（`RequestContext`）、编译结果（`CompiledHeaders`）与策略请求头规格（`RequestHeaders`）。

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};

use crate::headers_dsl::plan::HeaderPlan;
use crate::headers_dsl::proto::{Pseudo, PseudoValues};
use crate::headers_dsl::slot::InnerHeader;

/// 请求发送前由客户端库填充的动态上下文。
#[derive(Debug, Clone, Default)]
pub struct RequestContext {
    pub pseudo: PseudoValues,
    pub host: Option<HeaderValue>,
    pub connection: Option<HeaderValue>,
    pub user_agent: Option<HeaderValue>,
    pub range: Option<HeaderValue>,
    pub if_range: Option<HeaderValue>,
    pub content_length: Option<HeaderValue>,
    pub content_type: Option<HeaderValue>,
    pub accept_encoding: Option<HeaderValue>,
    /// 每条 Cookie 独立存放（如 `"sid=1"`, `"theme=dark"`）：
    /// - H11 自动以 `"; "` 合并为单条 `Cookie`
    /// - H2 / H3 自动拆分为多条连续的 `cookie`
    pub cookies: Vec<HeaderValue>,
    pub priority: Option<HeaderValue>,
}

impl RequestContext {
    pub(crate) fn single_value(&self, kind: InnerHeader) -> Option<&HeaderValue> {
        match kind {
            InnerHeader::Host => self.host.as_ref(),
            InnerHeader::Connection => self.connection.as_ref(),
            InnerHeader::UserAgent => self.user_agent.as_ref(),
            InnerHeader::Range => self.range.as_ref(),
            InnerHeader::IfRange => self.if_range.as_ref(),
            InnerHeader::ContentLength => self.content_length.as_ref(),
            InnerHeader::ContentType => self.content_type.as_ref(),
            InnerHeader::AcceptEncoding => self.accept_encoding.as_ref(),
            InnerHeader::Priority => self.priority.as_ref(),
            InnerHeader::Cookie | InnerHeader::RemainingInner => None,
        }
    }

    pub(crate) fn has_value(&self, kind: InnerHeader) -> bool {
        match kind {
            InnerHeader::Cookie => !self.cookies.is_empty(),
            InnerHeader::RemainingInner => false,
            other => self.single_value(other).is_some(),
        }
    }
}

/// 单次下载请求携带的声明式 [`HeaderPlan`] 与下载器动态分段控制头（`Range` / `If-Range`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestHeaders {
    /// 用户/客户端声明的跨协议 Headers 线序蓝图
    pub plan: HeaderPlan,
    /// 下载器自动生成的 `Range` 字节区间头（强制覆盖自定义头）
    pub range: Option<HeaderValue>,
    /// 下载器自动生成的 `If-Range` 续传校验头（强制覆盖自定义头）
    pub if_range: Option<HeaderValue>,
}

impl RequestHeaders {
    /// 仅基于 [`HeaderPlan`] 构造不带 `Range` / `If-Range` 的请求头规格。
    pub fn from_plan(plan: HeaderPlan) -> Self {
        Self {
            plan,
            range: None,
            if_range: None,
        }
    }

    /// 构造带可选 `Range` / `If-Range` 的请求头规格。
    pub fn with_range(
        plan: HeaderPlan,
        range: Option<HeaderValue>,
        if_range: Option<HeaderValue>,
    ) -> Self {
        Self {
            plan,
            range,
            if_range,
        }
    }

    /// 返回剥离跨域敏感凭据头（`Authorization` / `Proxy-Authorization` / `Cookie` / `Host`）后的副本。
    pub fn without_cross_origin_sensitive_headers(&self) -> Self {
        Self {
            plan: self.plan.without_cross_origin_sensitive_headers(),
            range: self.range.clone(),
            if_range: self.if_range.clone(),
        }
    }
}

/// 编译后可直接喂给底层 HTTP/1.1、HTTP/2、HTTP/3 传输层的强类型结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledHeaders {
    H11 {
        /// 严格保序且保留原始大小写的 (name, value) 列表。
        headers: Vec<(Bytes, HeaderValue)>,
    },
    H2 {
        /// 去重保序的伪头部顺序。
        pseudo_order: Vec<Pseudo>,
        /// 已解析值的伪头部列表（按 `pseudo_order` 排列）。
        pseudo_headers: Vec<(Pseudo, Bytes)>,
        /// 严格保序、全小写、已剔除 RFC 9113 禁令头的普通头列表。
        headers: Vec<(HeaderName, HeaderValue)>,
    },
    H3 {
        /// 去重保序的伪头部顺序。
        pseudo_order: Vec<Pseudo>,
        /// 已解析值的伪头部列表（按 `pseudo_order` 排列，可直接喂给 QPACK 编码器）。
        pseudo_headers: Vec<(Pseudo, Bytes)>,
        /// 严格保序、全小写、已剔除 RFC 9114 禁令头的普通头列表。
        headers: Vec<(HeaderName, HeaderValue)>,
    },
}

impl CompiledHeaders {
    /// 提取按线序排列的原始 Header 名称字节。
    pub fn orig_header_names(&self) -> Vec<Bytes> {
        match self {
            Self::H11 { headers } => headers.iter().map(|(k, _)| k.clone()).collect(),
            Self::H2 { headers, .. } | Self::H3 { headers, .. } => headers
                .iter()
                .map(|(k, _)| Bytes::copy_from_slice(k.as_str().as_bytes()))
                .collect(),
        }
    }

    /// 提取 H2/H3 的伪头部顺序（H11 返回空切片）。
    pub fn pseudo_order(&self) -> &[Pseudo] {
        match self {
            Self::H11 { .. } => &[],
            Self::H2 { pseudo_order, .. } | Self::H3 { pseudo_order, .. } => pseudo_order,
        }
    }

    /// 导出完整的线序字节对（H2/H3 会将伪头部放在最前面，适合直接对接 QPACK / 自定义编码器或抓包对比）。
    pub fn to_wire_pairs(&self) -> Vec<(Bytes, Bytes)> {
        match self {
            Self::H11 { headers } => headers
                .iter()
                .map(|(k, v)| (k.clone(), Bytes::copy_from_slice(v.as_bytes())))
                .collect(),
            Self::H2 {
                pseudo_headers,
                headers,
                ..
            }
            | Self::H3 {
                pseudo_headers,
                headers,
                ..
            } => {
                let mut out = Vec::with_capacity(pseudo_headers.len() + headers.len());
                for (p, v) in pseudo_headers {
                    out.push((Bytes::from_static(p.as_str().as_bytes()), v.clone()));
                }
                for (k, v) in headers {
                    out.push((
                        Bytes::copy_from_slice(k.as_str().as_bytes()),
                        Bytes::copy_from_slice(v.as_bytes()),
                    ));
                }
                out
            }
        }
    }
}
