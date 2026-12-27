//! 内置头占位符、自定义头分组排序、槽位模型与遗漏内置头策略。

use std::borrow::Cow;

use http::header::{self, HeaderName, HeaderValue};

use crate::headers_dsl::error::HeaderDslError;
use crate::headers_dsl::header_name::CaseHeaderName;
use crate::headers_dsl::proto::{Proto, TargetProto};

/// 库内置/动态生成的 Header 占位符。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InnerHeader {
    Host,
    Connection,
    UserAgent,
    Range,
    IfRange,
    ContentLength,
    ContentType,
    AcceptEncoding,
    Cookie,
    Priority,
    /// 兜底槽位：接收本次请求存在、当前协议允许、且未被单独点名或被 Custom 覆盖的所有内置头。
    RemainingInner,
}

impl InnerHeader {
    /// 用于确定性展开 `RemainingInner` 和兜底检查的固定顺序。
    pub(crate) const ALL_CONCRETE: [Self; 10] = [
        Self::Host,
        Self::Connection,
        Self::UserAgent,
        Self::Range,
        Self::IfRange,
        Self::ContentLength,
        Self::ContentType,
        Self::AcceptEncoding,
        Self::Cookie,
        Self::Priority,
    ];

    /// 每个内置头在各协议下的默认生效范围。
    #[inline]
    pub const fn default_proto(self) -> Proto {
        match self {
            Self::Host | Self::Connection => Proto::H11,
            Self::Priority => Proto::H2_H3,
            Self::UserAgent
            | Self::Range
            | Self::IfRange
            | Self::ContentLength
            | Self::ContentType
            | Self::AcceptEncoding
            | Self::Cookie
            | Self::RemainingInner => Proto::ALL,
        }
    }

    /// H11 下的默认大小写格式。
    #[inline]
    pub const fn default_h11_name(self) -> Option<&'static str> {
        match self {
            Self::Host => Some("Host"),
            Self::Connection => Some("Connection"),
            Self::UserAgent => Some("User-Agent"),
            Self::Range => Some("Range"),
            Self::IfRange => Some("If-Range"),
            Self::ContentLength => Some("Content-Length"),
            Self::ContentType => Some("Content-Type"),
            Self::AcceptEncoding => Some("Accept-Encoding"),
            Self::Cookie => Some("Cookie"),
            Self::Priority => Some("priority"),
            Self::RemainingInner => None,
        }
    }

    /// 规范化小写 `HeaderName`。
    #[inline]
    pub fn canonical_name(self) -> Option<HeaderName> {
        match self {
            Self::Host => Some(header::HOST),
            Self::Connection => Some(header::CONNECTION),
            Self::UserAgent => Some(header::USER_AGENT),
            Self::Range => Some(header::RANGE),
            Self::IfRange => Some(header::IF_RANGE),
            Self::ContentLength => Some(header::CONTENT_LENGTH),
            Self::ContentType => Some(header::CONTENT_TYPE),
            Self::AcceptEncoding => Some(header::ACCEPT_ENCODING),
            Self::Cookie => Some(header::COOKIE),
            Self::Priority => Some(HeaderName::from_static("priority")),
            Self::RemainingInner => None,
        }
    }

    /// 校验 HTTP/1.1 大小写覆写串是否为合法 `HeaderName` 且规范小写名与本内置头一致。
    pub(crate) fn validate_h11_case_override(self, raw: &str) -> Result<(), HeaderDslError> {
        let Some(expected) = self.canonical_name() else {
            return Err(HeaderDslError::InvalidName(format!(
                "{self:?} 不支持自定义 HTTP/1.1 头名大小写"
            )));
        };
        let parsed = HeaderName::from_bytes(raw.as_bytes())?;
        if parsed != expected {
            return Err(HeaderDslError::InvalidName(format!(
                "case_override {:?} 与内置头 {:?} ({}) 不匹配",
                raw,
                self,
                expected.as_str()
            )));
        }
        Ok(())
    }

    /// 在目标协议下是否属于协议必需头（当对应上下文值存在时不可静默丢弃）。
    #[inline]
    pub const fn is_protocol_required(self, target: TargetProto) -> bool {
        matches!(
            (self, target),
            (Self::Host, TargetProto::H11)
                | (Self::ContentLength | Self::Range | Self::IfRange, _)
        )
    }

    /// 在下载器上下文中是否属于下载器核心自动管理头（有值时在非严格模式下自动兜底补齐）。
    #[inline]
    pub(crate) const fn is_download_managed(self, target: TargetProto) -> bool {
        matches!(
            (self, target),
            (Self::Host | Self::Connection, TargetProto::H11)
                | (
                    Self::UserAgent
                        | Self::Range
                        | Self::IfRange
                        | Self::ContentLength
                        | Self::Cookie,
                    _,
                )
        )
    }

    /// 内部位索引（供轻量化内置头集合位掩码使用）。
    #[inline]
    pub(crate) const fn bit(self) -> u16 {
        match self {
            Self::Host => 1 << 0,
            Self::Connection => 1 << 1,
            Self::UserAgent => 1 << 2,
            Self::Range => 1 << 3,
            Self::IfRange => 1 << 4,
            Self::ContentLength => 1 << 5,
            Self::ContentType => 1 << 6,
            Self::AcceptEncoding => 1 << 7,
            Self::Cookie => 1 << 8,
            Self::Priority => 1 << 9,
            Self::RemainingInner => 0,
        }
    }

    /// 供断点元数据文本序列化使用的稳定短标识。
    #[inline]
    pub(crate) const fn token(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Connection => "connection",
            Self::UserAgent => "user_agent",
            Self::Range => "range",
            Self::IfRange => "if_range",
            Self::ContentLength => "content_length",
            Self::ContentType => "content_type",
            Self::AcceptEncoding => "accept_encoding",
            Self::Cookie => "cookie",
            Self::Priority => "priority",
            Self::RemainingInner => "remaining_inner",
        }
    }

    /// 从稳定短标识反序列化内置头类型。
    #[inline]
    pub(crate) fn from_token(s: &str) -> Option<Self> {
        match s {
            "host" => Some(Self::Host),
            "connection" => Some(Self::Connection),
            "user_agent" => Some(Self::UserAgent),
            "range" => Some(Self::Range),
            "if_range" => Some(Self::IfRange),
            "content_length" => Some(Self::ContentLength),
            "content_type" => Some(Self::ContentType),
            "accept_encoding" => Some(Self::AcceptEncoding),
            "cookie" => Some(Self::Cookie),
            "priority" => Some(Self::Priority),
            "remaining_inner" => Some(Self::RemainingInner),
            _ => None,
        }
    }
}

/// 自定义头分组的内部排序策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupSort {
    /// 保持调用者传入顺序。
    #[default]
    AsIs,
    /// 按规范小写名称的 ASCII 字典序稳定升序排列（贴近 Chromium Fetch Headers 行为）。
    Alphabetical,
}

impl GroupSort {
    #[inline]
    pub(crate) const fn token(self) -> &'static str {
        match self {
            Self::AsIs => "as_is",
            Self::Alphabetical => "alpha",
        }
    }

    #[inline]
    pub(crate) fn from_token(s: &str) -> Option<Self> {
        match s {
            "as_is" => Some(Self::AsIs),
            "alpha" => Some(Self::Alphabetical),
            _ => None,
        }
    }
}

/// DSL 中的单个 Header 槽位定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderSlot {
    /// 调用者提供的单个自定义头。
    Custom {
        name: CaseHeaderName,
        value: HeaderValue,
        proto: Proto,
    },
    /// 调用者提供的一组自定义头（可配置组内排序）。
    CustomGroup {
        headers: Vec<(CaseHeaderName, HeaderValue)>,
        sort: GroupSort,
        proto: Proto,
    },
    /// 库内部动态生成的头占位符。
    Inner {
        kind: InnerHeader,
        case_override: Option<Cow<'static, str>>,
        proto: Proto,
    },
}

impl HeaderSlot {
    /// 限定该槽位仅在指定协议集合中生效。
    pub fn only(mut self, proto: Proto) -> Self {
        match &mut self {
            Self::Custom { proto: p, .. }
            | Self::CustomGroup { proto: p, .. }
            | Self::Inner { proto: p, .. } => *p = proto,
        }
        self
    }

    /// 从当前槽位的生效协议中排除指定协议。
    pub fn except(mut self, proto: Proto) -> Self {
        match &mut self {
            Self::Custom { proto: p, .. }
            | Self::CustomGroup { proto: p, .. }
            | Self::Inner { proto: p, .. } => *p = p.without(proto),
        }
        self
    }

    /// 校验并覆盖 `Inner` 槽位在 HTTP/1.1 下的大小写形式（对其他变体无效果）。
    ///
    /// 要求 `raw` 为合法 HTTP Header 名称且其规范小写名与当前 `InnerHeader` 一致，防止注入非法字符或 CRLF。
    pub fn try_with_h11_case(
        mut self,
        raw: impl Into<Cow<'static, str>>,
    ) -> Result<Self, HeaderDslError> {
        if let Self::Inner {
            kind,
            case_override,
            ..
        } = &mut self
        {
            let raw = raw.into();
            kind.validate_h11_case_override(&raw)?;
            *case_override = Some(raw);
        }
        Ok(self)
    }

    /// 覆盖 `Inner` 槽位在 HTTP/1.1 下的大小写形式（对其他变体无效果）。
    ///
    /// 若传入名称非法或与当前 `InnerHeader` 规范名不匹配，将忽略该覆盖并安全回退到默认大小写；
    /// 如需显式获取校验错误，请使用 [`Self::try_with_h11_case`]。
    pub fn with_h11_case(mut self, raw: impl Into<Cow<'static, str>>) -> Self {
        if let Self::Inner {
            kind,
            case_override,
            ..
        } = &mut self
        {
            let raw = raw.into();
            if kind.validate_h11_case_override(&raw).is_ok() {
                *case_override = Some(raw);
            } else {
                *case_override = None;
            }
        }
        self
    }

    /// 将 `CustomGroup` 的组内排序设置为按小写名称字母升序。
    pub fn sort_alpha(mut self) -> Self {
        if let Self::CustomGroup { sort, .. } = &mut self {
            *sort = GroupSort::Alphabetical;
        }
        self
    }
}

/// 当请求上下文中存在某些内置头、但 DSL 既未显式点名也未放置 `RemainingInner` 时的处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MissingInnerPolicy {
    /// 仅兜底追加协议必需头（如 H11 的 `Host`、有值时的 `Content-Length`/`Range`/`If-Range`），其余跳过。
    #[default]
    RequiredOnly,
    /// 将所有遗漏且当前协议允许的内置头追加到末尾。
    AppendAll,
    /// 严格模式：若缺少协议必需头直接返回编译错误，绝不隐式改动线序。
    StrictError,
}

impl MissingInnerPolicy {
    #[inline]
    pub(crate) const fn token(self) -> &'static str {
        match self {
            Self::RequiredOnly => "required_only",
            Self::AppendAll => "append_all",
            Self::StrictError => "strict_error",
        }
    }

    #[inline]
    pub(crate) fn from_token(s: &str) -> Option<Self> {
        match s {
            "required_only" => Some(Self::RequiredOnly),
            "append_all" => Some(Self::AppendAll),
            "strict_error" => Some(Self::StrictError),
            _ => None,
        }
    }
}
