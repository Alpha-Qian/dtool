//! HTTP/1.1 响应头元数据解析（`Content-Length`、`Accept-Ranges`、`Content-Range`、`ETag`、`Last-Modified`、`Content-Disposition`、`Transfer-Encoding`）。

use http::Uri;
use httparse::Header;

/// `Content-Range: bytes <start>-<end>/<total|*>` 解析结果（闭区间 `[start, end]`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub start: u64,
    pub end: u64,
    /// `None` 表示服务器返回的是 `*`（总长度未知）
    pub total: Option<u64>,
}

/// 从单次 HTTP/1.1 响应头集合中提取的结构化元数据。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResponseMeta<'a> {
    pub content_length: Option<u64>,
    /// 是否检测到非法或数值冲突的 `Content-Length` 头（防 HTTP 报文歧义）
    pub invalid_content_length: bool,
    /// `Accept-Ranges` 含有 `bytes`
    pub accept_ranges: bool,
    /// `Accept-Ranges` 显式声明为 `none`
    pub accept_ranges_none: bool,
    pub content_range: Option<ContentRange>,
    /// `416` 等响应中 `Content-Range: bytes */<total>` 携带的完整资源总长度
    pub unsatisfied_range_total: Option<u64>,
    /// `Transfer-Encoding` 中包含 `chunked`
    pub transfer_encoding_chunked: bool,
    /// `Connection` 响应头中包含 `close`（表示对端不维持 Keep-Alive）
    pub connection_close: bool,
    pub etag: Option<&'a [u8]>,
    pub last_modified: Option<&'a [u8]>,
    pub location: Option<&'a [u8]>,
    /// 从 `Content-Disposition` 提取并清洗后的安全建议文件名
    pub file_name: Option<String>,
}

impl<'a> ResponseMeta<'a> {
    /// 获取响应建议的安全文件名。
    pub fn file_name(&self) -> Option<&str> {
        self.file_name.as_deref()
    }

    /// 从 `Content-Range` 中获取完整文件总长度（若服务器返回具体数值）。
    pub fn range_total(&self) -> Option<u64> {
        self.content_range?.total
    }

    /// 是否被服务器显式声明禁止分段请求（`Accept-Ranges: none`）。
    pub fn explicitly_rejects_range(&self) -> bool {
        self.accept_ranges_none && !self.accept_ranges
    }

    /// 一次遍历响应头切片并提取所有关键元数据。
    pub fn from_headers(headers: &[Header<'a>]) -> Self {
        let mut meta = Self::default();

        for h in headers {
            let name = h.name;
            let value = h.value;

            if name.eq_ignore_ascii_case("content-length") {
                for token in value.split(|&b| b == b',') {
                    match parse_u64(token) {
                        Some(v) => match meta.content_length {
                            None => meta.content_length = Some(v),
                            Some(prev) if prev == v => {}
                            Some(_) => {
                                meta.invalid_content_length = true;
                                meta.content_length = None;
                            }
                        },
                        None => {
                            meta.invalid_content_length = true;
                            meta.content_length = None;
                        }
                    }
                }
            } else if name.eq_ignore_ascii_case("accept-ranges") {
                // 可能是 "bytes" / "none" / "bytes, foo"
                for token in value.split(|&b| b == b',') {
                    let t = token.trim_ascii();
                    if t.eq_ignore_ascii_case(b"bytes") {
                        meta.accept_ranges = true;
                    } else if t.eq_ignore_ascii_case(b"none") {
                        meta.accept_ranges_none = true;
                    }
                }
            } else if name.eq_ignore_ascii_case("content-range") {
                if meta.content_range.is_none() {
                    if let Some(cr) = parse_content_range(value) {
                        meta.content_range = Some(cr);
                    } else if meta.unsatisfied_range_total.is_none() {
                        meta.unsatisfied_range_total = parse_unsatisfied_content_range(value);
                    }
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                if value
                    .split(|&b| b == b',')
                    .any(|t| t.trim_ascii().eq_ignore_ascii_case(b"chunked"))
                {
                    meta.transfer_encoding_chunked = true;
                }
            } else if name.eq_ignore_ascii_case("connection") {
                if value
                    .split(|&b| b == b',')
                    .any(|t| t.trim_ascii().eq_ignore_ascii_case(b"close"))
                {
                    meta.connection_close = true;
                }
            } else if name.eq_ignore_ascii_case("etag") {
                meta.etag.get_or_insert(value.trim_ascii());
            } else if name.eq_ignore_ascii_case("last-modified") {
                meta.last_modified.get_or_insert(value.trim_ascii());
            } else if name.eq_ignore_ascii_case("location") {
                meta.location.get_or_insert(value.trim_ascii());
            } else if name.eq_ignore_ascii_case("content-disposition")
                && meta.file_name.is_none()
            {
                meta.file_name = parse_content_disposition_filename(value);
            }
        }

        // RFC 9112：若同时出现 Transfer-Encoding: chunked 与 Content-Length，忽略 Content-Length
        if meta.transfer_encoding_chunked {
            meta.content_length = None;
        }
        if meta.invalid_content_length {
            meta.content_length = None;
        }

        meta
    }
}

/// 仅当服务器通过 `Accept-Ranges: none` 明确拒绝分段时返回 `true`。
pub fn check_if_not_allow_range(meta: &ResponseMeta<'_>) -> bool {
    meta.explicitly_rejects_range()
}

fn parse_u64(v: &[u8]) -> Option<u64> {
    std::str::from_utf8(v.trim_ascii()).ok()?.parse().ok()
}

fn parse_content_range(v: &[u8]) -> Option<ContentRange> {
    let s = std::str::from_utf8(v).ok()?.trim();
    let bytes = s.as_bytes();
    let rest = if bytes.len() >= 5 && bytes[..5].eq_ignore_ascii_case(b"bytes") {
        // 前 5 字节已确认是纯 ASCII "bytes"，字节偏移 5 必为合法 UTF-8 字符边界
        s[5..].trim_start()
    } else {
        return None;
    };
    let (range, total) = rest.split_once('/')?;

    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };

    // "bytes */1234"（416 响应）里 range 是 "*"，这里返回 None
    let (start, end) = range.trim().split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    if let Some(total) = total
        && end >= total
    {
        return None;
    }
    Some(ContentRange { start, end, total })
}

/// 解析 `416` 响应中的 `Content-Range: bytes */<total>`，提取完整文件总长度。
fn parse_unsatisfied_content_range(v: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(v).ok()?.trim();
    let bytes = s.as_bytes();
    let rest = if bytes.len() >= 5 && bytes[..5].eq_ignore_ascii_case(b"bytes") {
        s[5..].trim_start()
    } else {
        return None;
    };
    let (range, total) = rest.split_once('/')?;
    if range.trim() != "*" {
        return None;
    }
    total.trim().parse().ok()
}

/// 解析 `Content-Disposition` 中的 `filename*`（RFC 5987）或 `filename`，并做安全路径清洗。
fn parse_content_disposition_filename(v: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(v).ok()?;
    let mut fallback: Option<String> = None;

    for part in s.split(';').skip(1) {
        let part = part.trim();
        let Some((k, raw_val)) = part.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = raw_val.trim();

        if key.eq_ignore_ascii_case("filename*") {
            // 格式示例：UTF-8''hello%20world.bin 或 "UTF-8''hello.bin"
            let unquoted = val.trim_matches('"');
            let (charset_ok, encoded) = match unquoted.split_once("''") {
                Some((charset, rest)) => {
                    let cs = charset.trim();
                    let ok = cs.is_empty()
                        || cs.eq_ignore_ascii_case("utf-8")
                        || cs.eq_ignore_ascii_case("utf8")
                        || cs.eq_ignore_ascii_case("us-ascii")
                        || cs.eq_ignore_ascii_case("ascii");
                    (ok, rest)
                }
                None => (true, unquoted),
            };
            if charset_ok
                && let Some(decoded) = percent_decode_utf8(encoded)
                && let Some(clean) = sanitize_filename(&decoded)
            {
                return Some(clean);
            }
        } else if key.eq_ignore_ascii_case("filename") && fallback.is_none() {
            let unquoted = val.trim_matches('"');
            if let Some(clean) = sanitize_filename(unquoted) {
                fallback = Some(clean);
            }
        }
    }

    fallback
}

/// 从 URL 路径末尾推导安全文件名。
pub fn infer_filename_from_uri(uri: &Uri) -> Option<String> {
    let path = uri.path();
    let segment = path.rsplit('/').find(|s| !s.is_empty())?;
    let decoded = percent_decode_utf8(segment).unwrap_or_else(|| segment.to_string());
    sanitize_filename(&decoded)
}

/// 过滤路径穿越、路径分隔符与 Windows 非法字符，返回安全单层文件名。
pub fn sanitize_filename(raw: &str) -> Option<String> {
    // 仅取路径分隔符之后的最末段，杜绝 "../../etc/passwd" 或 "C:\evil.exe"
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();

    if base.is_empty() || base == "." || base == ".." {
        return None;
    }

    let cleaned: String = base
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    if is_windows_reserved_device_name(trimmed) {
        return Some(format!("_{trimmed}"));
    }
    Some(trimmed.to_string())
}

/// 检查文件名主干是否命中 Windows 保留设备名（CON/PRN/AUX/NUL/COM1..9/LPT1..9）。
fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let b = stem.as_bytes();
    stem.eq_ignore_ascii_case("CON")
        || stem.eq_ignore_ascii_case("PRN")
        || stem.eq_ignore_ascii_case("AUX")
        || stem.eq_ignore_ascii_case("NUL")
        || (b.len() == 4
            && (b[..3].eq_ignore_ascii_case(b"COM") || b[..3].eq_ignore_ascii_case(b"LPT"))
            && matches!(b[3], b'1'..=b'9'))
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_response_meta_and_sanitizes_disposition() {
        let headers = [
            Header {
                name: "Content-Length",
                value: b"4096",
            },
            Header {
                name: "Accept-Ranges",
                value: b"bytes",
            },
            Header {
                name: "Content-Range",
                value: b"bytes 0-4095/8192",
            },
            Header {
                name: "ETag",
                value: b"\"abc-123\"",
            },
            Header {
                name: "Content-Disposition",
                value: b"attachment; filename=\"../../evil/report.tar.gz\"",
            },
        ];

        let meta = ResponseMeta::from_headers(&headers);
        assert_eq!(meta.content_length, Some(4096));
        assert!(meta.accept_ranges);
        assert!(!meta.explicitly_rejects_range());
        assert_eq!(
            meta.content_range,
            Some(ContentRange {
                start: 0,
                end: 4095,
                total: Some(8192),
            })
        );
        assert_eq!(meta.etag, Some(b"\"abc-123\"".as_slice()));
        assert_eq!(meta.file_name(), Some("report.tar.gz"));
    }

    #[test]
    fn parses_rfc5987_filename_star_and_chunked() {
        let headers = [
            Header {
                name: "Transfer-Encoding",
                value: b"gzip, chunked",
            },
            Header {
                name: "Accept-Ranges",
                value: b"none",
            },
            Header {
                name: "Content-Disposition",
                value: b"attachment; filename=\"fallback.bin\"; filename*=UTF-8''hello%20world.zip",
            },
        ];
        let meta = ResponseMeta::from_headers(&headers);
        assert!(meta.transfer_encoding_chunked);
        assert!(check_if_not_allow_range(&meta));
        assert_eq!(meta.file_name(), Some("hello world.zip"));
    }

    #[test]
    fn infer_filename_from_uri_works() {
        let u: Uri = "http://example.com/dir/my%20file.iso?token=xyz"
            .parse()
            .unwrap();
        assert_eq!(infer_filename_from_uri(&u).as_deref(), Some("my file.iso"));
    }

    #[test]
    fn rejects_conflicting_content_length_parses_416_and_sanitizes_windows_devices() {
        let conflict = [
            Header {
                name: "Content-Length",
                value: b"1024",
            },
            Header {
                name: "Content-Length",
                value: b"2048",
            },
        ];
        let meta = ResponseMeta::from_headers(&conflict);
        assert!(meta.invalid_content_length);
        assert_eq!(meta.content_length, None);

        let r416 = [
            Header {
                name: "Content-Range",
                value: b"bytes */65536",
            },
            Header {
                name: "Connection",
                value: b"close",
            },
        ];
        let meta416 = ResponseMeta::from_headers(&r416);
        assert_eq!(meta416.content_range, None);
        assert_eq!(meta416.unsatisfied_range_total, Some(65536));
        assert!(meta416.connection_close);

        assert_eq!(sanitize_filename("nul.txt").as_deref(), Some("_nul.txt"));
        assert_eq!(sanitize_filename("COM1").as_deref(), Some("_COM1"));
        assert_eq!(sanitize_filename("normal.bin").as_deref(), Some("normal.bin"));

        // 4 字节 UTF-8 主干与多字节 Content-Range 绝不得触发 UTF-8 字符边界 Panic
        assert_eq!(sanitize_filename("🚀.bin").as_deref(), Some("🚀.bin"));
        assert_eq!(sanitize_filename("αβ.txt").as_deref(), Some("αβ.txt"));
        assert_eq!(sanitize_filename("1中.zip").as_deref(), Some("1中.zip"));
        assert_eq!(sanitize_filename("fié.pdf").as_deref(), Some("fié.pdf"));
        assert_eq!(parse_content_range("字节0-10/20".as_bytes()), None);
        assert_eq!(parse_unsatisfied_content_range("字节*/20".as_bytes()), None);

        // RFC 9110 §14.4：存在 total 时必须严格满足 end < total（且自动排除 u64::MAX / u64::MAX）
        assert_eq!(parse_content_range(b"bytes 0-10/10"), None);
        assert_eq!(parse_content_range(b"bytes 0-11/10"), None);
        assert_eq!(parse_content_range(b"bytes 0-0/0"), None);
        assert_eq!(
            parse_content_range(b"bytes 0-18446744073709551615/18446744073709551615"),
            None
        );
        assert_eq!(
            parse_content_range(b"bytes 0-9/10"),
            Some(ContentRange {
                start: 0,
                end: 9,
                total: Some(10),
            })
        );
    }
}
