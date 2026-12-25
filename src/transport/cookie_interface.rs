//! 外部可插拔 Cookie 管理抽象与默认实现。
//!
//! 由于 Cookie 属于跨请求共享的全局/会话状态，下载核心不硬编码全局 Cookie 容器，
//! 而是通过 [`CookieJar`] trait 注入。

use std::convert::Infallible;
use std::io::{self, Write};
use std::net::IpAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use cookie::Cookie;
use http::Uri;
use smallvec::SmallVec;
use thiserror::Error;

/// 外部 Cookie 存储抽象。
pub trait CookieJar {
    type Error: std::error::Error + 'static;

    /// 处理响应中的一个 `Set-Cookie` 头。`url` 是产生该响应的请求 URL。
    fn set_cookie(&mut self, url: &Uri, field: &[u8]) -> Result<(), Self::Error>;

    /// 把适用于 `url` 的 cookie 以 `name=value; name2=value2` 的形式写入 `request`，
    /// 返回写入的字节数（无匹配 Cookie 时返回 `0`）。
    fn get_cookie(&self, url: &Uri, request: &mut impl Write) -> io::Result<usize>;
}

/// 空操作 Cookie 容器：丢弃所有 `Set-Cookie`，永不发送 `Cookie` 头。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopCookie;

impl CookieJar for NoopCookie {
    type Error = Infallible;

    fn set_cookie(&mut self, _url: &Uri, _field: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    fn get_cookie(&self, _url: &Uri, _out: &mut impl Write) -> io::Result<usize> {
        Ok(0)
    }
}

/// [`MemoryCookieJar`] 解析 `Set-Cookie` 时可能产生的错误。
#[derive(Debug, Error)]
pub enum MemoryCookieError {
    #[error("Set-Cookie 头不是合法的 UTF-8: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
    #[error("Set-Cookie 格式非法: {0}")]
    Parse(#[from] cookie::ParseError),
    #[error("请求 URL 缺少主机名")]
    MissingHost,
    #[error("Set-Cookie Domain '{cookie_domain}' 与请求主机 '{request_host}' 不匹配")]
    DomainMismatch {
        request_host: String,
        cookie_domain: String,
    },
    #[error("Set-Cookie 名称或值包含非法控制字符")]
    InvalidControlChars,
}

#[derive(Debug, Clone)]
struct StoredCookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
}

/// 基于 `cookie` crate 的轻量级内存 Cookie 容器。
///
/// 支持 `Domain`、`Path`、`Secure`、`Max-Age=0` 过期删除以及同名覆盖。
#[derive(Debug, Default, Clone)]
pub struct MemoryCookieJar {
    cookies: Vec<StoredCookie>,
}

impl MemoryCookieJar {
    /// 创建一个空的内存 Cookie 容器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前存储的 Cookie 数量。
    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    /// 判断容器是否为空。
    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    /// 清空所有已存 Cookie。
    pub fn clear(&mut self) {
        self.cookies.clear();
    }
}

fn default_cookie_path(uri: &Uri) -> String {
    let path = uri.path();
    if path.is_empty() || !path.starts_with('/') {
        return "/".to_string();
    }
    if path == "/" {
        return "/".to_string();
    }
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => path[..idx].to_string(),
    }
}

fn is_ip_host(host: &str) -> bool {
    host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
}

fn domain_matches(req_host: &str, cookie_domain: &str, host_only: bool) -> bool {
    if req_host.eq_ignore_ascii_case(cookie_domain) {
        return true;
    }
    if host_only || is_ip_host(req_host) {
        return false;
    }
    let req_lower = req_host.to_ascii_lowercase();
    req_lower.len() > cookie_domain.len()
        && req_lower.ends_with(cookie_domain)
        && req_lower.as_bytes()[req_lower.len() - cookie_domain.len() - 1] == b'.'
}

fn path_matches(req_path: &str, cookie_path: &str) -> bool {
    if req_path == cookie_path {
        return true;
    }
    if req_path.starts_with(cookie_path) {
        if cookie_path.ends_with('/') {
            return true;
        }
        if req_path.as_bytes().get(cookie_path.len()) == Some(&b'/') {
            return true;
        }
    }
    false
}

impl CookieJar for MemoryCookieJar {
    type Error = MemoryCookieError;

    fn set_cookie(&mut self, url: &Uri, field: &[u8]) -> Result<(), Self::Error> {
        let raw = std::str::from_utf8(field)?.trim();
        let parsed = Cookie::parse(raw)?;
        let req_host = url
            .host()
            .ok_or(MemoryCookieError::MissingHost)?
            .to_ascii_lowercase();

        let (domain, host_only) = match parsed.domain() {
            Some(d) => {
                let normalized = d.trim().trim_start_matches('.').to_ascii_lowercase();
                if normalized.is_empty() {
                    (req_host, true)
                } else {
                    // RFC 6265：仅允许为当前请求主机或其合法父域设置 Cookie，阻断跨域 Cookie Tossing
                    if !domain_matches(&req_host, &normalized, false) {
                        return Err(MemoryCookieError::DomainMismatch {
                            request_host: req_host,
                            cookie_domain: normalized,
                        });
                    }
                    let host_only = is_ip_host(&req_host);
                    (normalized, host_only)
                }
            }
            None => (req_host, true),
        };

        let path = parsed
            .path()
            .filter(|p| p.starts_with('/'))
            .map(ToString::to_string)
            .unwrap_or_else(|| default_cookie_path(url));

        let name = parsed.name().to_string();
        let value = parsed.value().to_string();
        // RFC 6265 §4.1.1：拒绝包含 CTL（含 CR/LF/NUL）或分隔符 ';' 的 Cookie，阻断跨协议 CRLF 注入与走私
        if name.is_empty()
            || name
                .bytes()
                .any(|b| b <= 0x20 || b == 0x7f || b == b';' || b == b'=')
            || value
                .bytes()
                .any(|b| b < 0x20 || b == 0x7f || b == b';')
        {
            return Err(MemoryCookieError::InvalidControlChars);
        }
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let expired_by_max_age = parsed
            .max_age()
            .is_some_and(|d| d.is_zero() || d.is_negative());
        let expired_by_expires = parsed
            .expires_datetime()
            .is_some_and(|dt| dt.unix_timestamp() <= now_ts);
        let expired = expired_by_max_age || expired_by_expires;

        // 先删除同 (name, domain, path) 的旧记录
        self.cookies
            .retain(|c| !(c.name == name && c.domain == domain && c.path == path));

        if !expired {
            self.cookies.push(StoredCookie {
                name,
                value,
                domain,
                host_only,
                path,
                secure: parsed.secure().unwrap_or(false),
            });
        }
        Ok(())
    }

    fn get_cookie(&self, url: &Uri, request: &mut impl Write) -> io::Result<usize> {
        let Some(req_host) = url.host() else {
            return Ok(0);
        };
        let req_path = if url.path().is_empty() {
            "/"
        } else {
            url.path()
        };
        let is_https = url
            .scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("https"));

        let mut matched: SmallVec<[&StoredCookie; 8]> = SmallVec::new();
        for c in &self.cookies {
            if c.secure && !is_https {
                continue;
            }
            if !domain_matches(req_host, &c.domain, c.host_only) {
                continue;
            }
            if !path_matches(req_path, &c.path) {
                continue;
            }
            matched.push(c);
        }

        // RFC 6265 §5.4：更长 Path 的 Cookie 优先发送，长度相同时保持插入顺序
        matched.sort_by_key(|a| std::cmp::Reverse(a.path.len()));

        let mut written = 0usize;
        for (idx, c) in matched.iter().enumerate() {
            if idx > 0 {
                request.write_all(b"; ")?;
                written += 2;
            }
            request.write_all(c.name.as_bytes())?;
            request.write_all(b"=")?;
            request.write_all(c.value.as_bytes())?;
            written += c.name.len() + 1 + c.value.len();
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_cookie_jar_domain_path_and_expiry() {
        let mut jar = MemoryCookieJar::new();
        let u1: Uri = "http://dl.example.com/files/a.bin".parse().unwrap();
        jar.set_cookie(&u1, b"sid=12345; Path=/files").unwrap();
        jar.set_cookie(&u1, b"global=ok; Domain=.example.com; Path=/")
            .unwrap();
        jar.set_cookie(&u1, b"sec=onlyhttps; Secure; Path=/")
            .unwrap();

        let mut out = Vec::new();
        let n = jar.get_cookie(&u1, &mut out).unwrap();
        assert_eq!(n, out.len());
        let header = String::from_utf8(out).unwrap();
        assert!(header.contains("sid=12345"));
        assert!(header.contains("global=ok"));
        assert!(!header.contains("sec=onlyhttps"));

        // 不同路径不应携带 /files 限定 Cookie
        let u2: Uri = "http://cdn.example.com/other/x".parse().unwrap();
        let mut out2 = Vec::new();
        jar.get_cookie(&u2, &mut out2).unwrap();
        assert_eq!(out2, b"global=ok");

        // Max-Age=0 删除
        jar.set_cookie(&u1, b"sid=; Path=/files; Max-Age=0")
            .unwrap();
        let mut out3 = Vec::new();
        jar.get_cookie(&u1, &mut out3).unwrap();
        assert_eq!(out3, b"global=ok");

        // 过期 Expires 删除
        jar.set_cookie(
            &u1,
            b"global=; Domain=.example.com; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        )
        .unwrap();
        let mut out4 = Vec::new();
        jar.get_cookie(&u1, &mut out4).unwrap();
        assert!(out4.is_empty());
    }

    #[test]
    fn memory_cookie_jar_blocks_tossing_ip_suffix_and_sorts_path() {
        let mut jar = MemoryCookieJar::new();
        let evil: Uri = "http://evil.test/login".parse().unwrap();
        // 跨域 Cookie Tossing 必须被拒绝
        let err = jar
            .set_cookie(&evil, b"stolen=1; Domain=bank.test; Path=/")
            .unwrap_err();
        assert!(matches!(err, MemoryCookieError::DomainMismatch { .. }));

        // 含 CR/LF/NUL 的 Cookie 必须被拒绝，阻断跨协议 HTTP/1.1 请求头注入
        let crlf_err = jar
            .set_cookie(&evil, b"sid=ok\r\nX-Injected: 1")
            .unwrap_err();
        assert!(matches!(crlf_err, MemoryCookieError::InvalidControlChars));
        let nul_err = jar.set_cookie(&evil, b"sid=a\0b").unwrap_err();
        assert!(matches!(nul_err, MemoryCookieError::InvalidControlChars));

        // IP 字面量不得进行后缀匹配
        let ip1: Uri = "http://127.0.0.1/a".parse().unwrap();
        assert!(jar.set_cookie(&ip1, b"x=1; Domain=0.1; Path=/").is_err());
        assert!(!domain_matches("127.0.1.1", "1.1", false));

        // 更长 Path 优先输出
        let u: Uri = "http://app.test/a/b/c".parse().unwrap();
        jar.set_cookie(&u, b"p=root; Path=/").unwrap();
        jar.set_cookie(&u, b"p=deep; Path=/a/b").unwrap();
        let mut out = Vec::new();
        jar.get_cookie(&u, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "p=deep; p=root");
    }
}
