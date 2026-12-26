//! 声明式 Headers DSL 快捷构造函数。

use std::borrow::Cow;

use http::header::HeaderValue;

use crate::headers_dsl::error::HeaderDslError;
use crate::headers_dsl::header_name::CaseHeaderName;
use crate::headers_dsl::proto::Proto;
use crate::headers_dsl::slot::{GroupSort, HeaderSlot, InnerHeader};

/// 构造静态自定义头（用于字面量模板，非法头名或值会 panic）。
pub fn custom(name: &'static str, value: &'static str) -> HeaderSlot {
    HeaderSlot::Custom {
        name: CaseHeaderName::from_static(name),
        value: HeaderValue::from_static(value),
        proto: Proto::ALL,
    }
}

/// 构造动态自定义头（返回 `Result`，适合运行时外部输入）。
pub fn try_custom(
    name: impl Into<Cow<'static, str>>,
    value: impl AsRef<[u8]>,
) -> Result<HeaderSlot, HeaderDslError> {
    Ok(HeaderSlot::Custom {
        name: CaseHeaderName::try_new(name)?,
        value: HeaderValue::from_bytes(value.as_ref())?,
        proto: Proto::ALL,
    })
}

/// 构造自定义头分组（默认保持原序，可链式 `.sort_alpha()`）。
pub fn custom_group(
    headers: impl IntoIterator<Item = (CaseHeaderName, HeaderValue)>,
) -> HeaderSlot {
    HeaderSlot::CustomGroup {
        headers: headers.into_iter().collect(),
        sort: GroupSort::AsIs,
        proto: Proto::ALL,
    }
}

/// 构造内置头占位符（默认携带该头对应的协议掩码，可用 `.only(...)` / `.except(...)` 覆写）。
pub fn inner(kind: InnerHeader) -> HeaderSlot {
    HeaderSlot::Inner {
        kind,
        case_override: None,
        proto: kind.default_proto(),
    }
}
