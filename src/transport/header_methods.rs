//! 基于 [`HeaderIter`] 的响应头能力提取辅助方法。

use super::header_praser::{CheckExt, HeaderError, HeaderIter};

/// 表示服务器是否显式声明支持字节范围分段下载。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeAble(pub bool);

/// 通过流式头部迭代器检测响应是否携带 `Accept-Ranges: bytes`。
pub fn get_range_able<'a>(headers: impl HeaderIter<'a>) -> Result<RangeAble, HeaderError> {
    let mut range_able = false;
    headers
        .check(|h| {
            if h.name.eq_ignore_ascii_case("accept-ranges")
                && h.value
                    .split(|&b| b == b',')
                    .any(|t| t.trim_ascii().eq_ignore_ascii_case(b"bytes"))
            {
                range_able = true;
            }
            Ok(())
        })
        .run()?;
    Ok(RangeAble(range_able))
}
