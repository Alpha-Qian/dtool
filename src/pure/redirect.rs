//! Sans-I/O 跨协议多跳重定向状态机与 URI 纯函数。
//!
//! 将原 `client_session::exchange_with_redirects` 中的重定向核心策略抽离为纯状态机：
//! - 支持 `301`/`302`/`303`/`307`/`308` 跳转；
//! - 严格区分永久重定向（`301`/`308` 更新 `persistent_url`）与临时重定向（`302`/`303`/`307` 仅更新 `final_url`）；
//! - 跨域跳转时自动剥离 `Authorization` / `Proxy-Authorization` / `Cookie` / `Host` 等原站敏感头；
//! - 提取每跳响应中的全部 `Set-Cookie` 供运行时写入 `CookieJar`；
//! - 强制执行 `max_redirects` 最大跳数门禁。

use http::Uri;

use crate::headers_dsl::RequestHeaders;
use crate::pure::effect::{
    Effect, HopOptions, NetEffect, RequestId, ResponseHeadEvent, SendHopRequest,
    StoreCookiesEffect, StreamId, TimerEffect, TimerId, TimerKind,
};
use crate::pure::error::{PureError, PureTransportError, RedirectError, TimeoutStage};

/// 提取 `http` / `https` URI 中的主机名与默认端口（`https` 默认 443，`http` 默认 80）。
///
/// 缺失 scheme 或非 `http`/`https` 协议方案均返回 [`PureTransportError::InvalidUrl`]。
pub fn uri_host_and_port(uri: &Uri) -> Result<(&str, u16), PureError> {
    let scheme = uri
        .scheme_str()
        .ok_or_else(|| PureError::Transport(PureTransportError::invalid_url(uri.to_string())))?;
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        return Err(PureError::Transport(PureTransportError::invalid_url(
            uri.to_string(),
        )));
    };
    let host = uri
        .host()
        .ok_or_else(|| PureError::Transport(PureTransportError::invalid_url(uri.to_string())))?;
    let port = uri.port_u16().unwrap_or(default_port);
    Ok((host, port))
}

/// 纯函数判断两个 `http`/`https` URI 是否同源（显式 scheme、host 忽略大小写一致且端口相同）。
///
/// 缺失或未知 scheme 一律返回 `false`。
pub fn is_same_origin(a: &Uri, b: &Uri) -> bool {
    let (Some(scheme_a), Some(scheme_b)) = (a.scheme_str(), b.scheme_str()) else {
        return false;
    };
    if !scheme_a.eq_ignore_ascii_case(scheme_b) {
        return false;
    }
    let (Ok((host_a, port_a)), Ok((host_b, port_b))) = (uri_host_and_port(a), uri_host_and_port(b))
    else {
        return false;
    };
    port_a == port_b && host_a.eq_ignore_ascii_case(host_b)
}

/// 连续 `1xx` 临时响应最大允许次数（防止异常服务端无限悬挂连接）。
const MAX_INTERIM_1XX: usize = 16;

/// 判断字节切片是否为合法 `http` / `https` 绝对 URI，并返回规范化后的 URI。
fn validate_http_uri(uri: Uri) -> Result<Uri, PureError> {
    let scheme = uri.scheme_str().unwrap_or("");
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(PureError::from(RedirectError::InvalidLocation(format!(
            "不支持的重定向协议方案: {scheme}"
        ))));
    }
    if uri.authority().is_none() || uri.host().is_none() {
        return Err(PureError::from(RedirectError::InvalidLocation(format!(
            "重定向 URL 缺少主机名: {uri}"
        ))));
    }
    normalize_uri_dot_segments(uri)
}

/// 严格按 RFC 3986 §5.2.4 规范化路径中的 `.` 与 `..` 点段，保留路径中间的空段（如 `/a//b`）与尾随 `/`。
fn remove_dot_segments(path: &str) -> String {
    let mut input = path;
    let mut out = String::with_capacity(path.len());

    while !input.is_empty() {
        // A: 若以 "../" 或 "./" 开头，移除该前缀
        if let Some(rest) = input.strip_prefix("../") {
            input = rest;
        } else if let Some(rest) = input.strip_prefix("./") {
            input = rest;
        }
        // B: 若以 "/./" 开头或等于 "/."，将该前缀替换为 "/"
        else if let Some(rest) = input.strip_prefix("/./") {
            input = &input[2..]; // 保留后续的 "/"
            let _ = rest;
        } else if input == "/." {
            input = "/";
        }
        // C: 若以 "/../" 开头或等于 "/.."，替换为 "/" 并从输出末尾移除最后一个段及其前导 "/"
        else if input.starts_with("/../") {
            input = &input[3..]; // 保留后续的 "/"
            pop_last_segment(&mut out);
        } else if input == "/.." {
            input = "/";
            pop_last_segment(&mut out);
        }
        // D: 若仅剩 "." 或 ".."，移除
        else if input == "." || input == ".." {
            input = "";
        }
        // E: 将首个段（含可选前导 "/"，直至下一个 "/" 之前）移入输出
        else {
            let search_from = usize::from(input.starts_with('/'));
            let seg_end = match input[search_from..].find('/') {
                Some(rel) => search_from + rel,
                None => input.len(),
            };
            out.push_str(&input[..seg_end]);
            input = &input[seg_end..];
        }
    }

    out
}

#[inline]
fn pop_last_segment(out: &mut String) {
    match out.rfind('/') {
        Some(idx) => out.truncate(idx),
        None => out.clear(),
    }
}

/// 规范化已解析 `Uri` 的路径点段，保留其 `scheme`、`authority` 与 `query`。
///
/// 路径无变化时零克隆直接返回原 `Uri`；仅在确实发生点段消除后重组，重组失败时显式报错。
fn normalize_uri_dot_segments(uri: Uri) -> Result<Uri, PureError> {
    let orig_path = uri.path();
    if !orig_path.contains("/.") && orig_path != "." && orig_path != ".." {
        return Ok(uri);
    }
    let mut normalized = remove_dot_segments(orig_path);
    if normalized.is_empty() {
        normalized.push('/');
    }
    if normalized == orig_path {
        return Ok(uri);
    }
    let new_pq = match uri.query() {
        Some(q) => format!("{normalized}?{q}"),
        None => normalized,
    };
    let pq = new_pq.parse().map_err(|_| {
        PureError::from(RedirectError::InvalidLocation(
            "点段规范化后的路径格式非法".into(),
        ))
    })?;
    let mut parts = uri.into_parts();
    parts.path_and_query = Some(pq);
    Uri::from_parts(parts).map_err(|_| {
        PureError::from(RedirectError::InvalidLocation(
            "无法重组规范化后的重定向 URL".into(),
        ))
    })
}

/// 按 RFC 3986 §3.1 检测字符串是否以 `<scheme>:` 开头。
fn has_explicit_scheme(s: &str) -> bool {
    let Some((prefix, _)) = s.split_once(':') else {
        return false;
    };
    let mut bytes = prefix.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// 纯函数根据当前 `base` URI 解析 HTTP `Location` 头部值（RFC 9110 / RFC 3986）：
/// - 拒绝非法 UTF-8、空值、控制字符（`\r`/`\n`/`\0`）与非 `http`/`https` 协议方案；
/// - 自动剥离 `#fragment`（纯 `#fragment` 保持 `base` 不变）；
/// - 支持绝对 URL、协议相对 `//`、纯查询 `?q`、根相对 `/` 与目录相对路径；
/// - 对路径中的 `.` / `..` 执行 RFC 3986 §5.2.4 点段归并。
pub fn resolve_location(base: &Uri, location_bytes: &[u8]) -> Result<Uri, PureError> {
    let raw = std::str::from_utf8(location_bytes)
        .map_err(|_| {
            PureError::from(RedirectError::InvalidLocation(
                "Location 包含非法 UTF-8".into(),
            ))
        })?
        .trim();
    if raw.is_empty() {
        return Err(PureError::from(RedirectError::InvalidLocation(
            "Location 为空".into(),
        )));
    }
    if raw.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(PureError::from(RedirectError::InvalidLocation(
            "Location 包含非法控制字符".into(),
        )));
    }

    // 剥离 RFC 3986 fragment（HTTP 请求不发送 fragment）
    let raw = raw.split('#').next().unwrap_or(raw);
    if raw.is_empty() {
        return Ok(base.clone());
    }

    // 1. 协议相对 URL："//cdn.example.com/file"
    if let Some(rest) = raw.strip_prefix("//") {
        let scheme = base.scheme_str().unwrap_or("http");
        let parsed = format!("{scheme}://{rest}").parse::<Uri>().map_err(|_| {
            PureError::from(RedirectError::InvalidLocation(
                "协议相对 Location 格式非法".into(),
            ))
        })?;
        return validate_http_uri(parsed);
    }

    // 2. 完整绝对 URL（含显式 scheme）
    if has_explicit_scheme(raw) {
        let parsed = raw.parse::<Uri>().map_err(|_| {
            PureError::from(RedirectError::InvalidLocation(
                "绝对 Location URL 格式非法".into(),
            ))
        })?;
        return validate_http_uri(parsed);
    }

    // 3. 纯查询相对引用："?new=2" 保留 base.path() 并仅替换 query
    let mut parts = base.clone().into_parts();
    let (raw_path, raw_query) = match raw.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw, None),
    };
    let merged_path = if raw_path.is_empty() {
        base.path().to_string()
    } else if raw_path.starts_with('/') {
        remove_dot_segments(raw_path)
    } else {
        let base_path = base.path();
        let dir = match base_path.rfind('/') {
            Some(idx) => &base_path[..=idx],
            None => "/",
        };
        remove_dot_segments(&format!("{dir}{raw_path}"))
    };
    let new_pq = match raw_query {
        Some(q) => format!("{merged_path}?{q}"),
        None => merged_path,
    };
    parts.path_and_query = Some(new_pq.parse().map_err(|_| {
        PureError::from(RedirectError::InvalidLocation(
            "相对 Location 路径非法".into(),
        ))
    })?);
    Uri::from_parts(parts).map_err(|_| {
        PureError::from(RedirectError::InvalidLocation(
            "无法拼接重定向 URL".into(),
        ))
    })
}

/// 从单跳响应头提取全部 `Set-Cookie` 字节值。
pub fn extract_set_cookies(head: &ResponseHeadEvent) -> Vec<Vec<u8>> {
    head.extract_set_cookies()
}

/// 完成一轮重定向交换后的最终结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectCompleted {
    pub final_url: Uri,
    pub persistent_url: Uri,
    pub response: ResponseHeadEvent,
}

/// 单次推进 [`RedirectMachine`] 后的转移结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirectStep {
    /// 命中 3xx 重定向，状态机已推进至下一跳并输出对应效应（存 Cookie、丢弃旧流、发新跳）
    Continue,
    /// 收到最终非重定向响应，返回完成结果
    Completed(RedirectCompleted),
    /// 重定向过程失败（超出最大跳数、缺少 Location、超时或网络错误）
    Failed(PureError),
}

/// Sans-I/O 多跳重定向状态机。
#[derive(Debug, Clone)]
pub struct RedirectMachine {
    initial_url: Uri,
    current_url: Uri,
    persistent_url: Uri,
    base_headers: RequestHeaders,
    allow_idle_h1_reuse: bool,
    hop_options: HopOptions,
    max_redirects: usize,
    redirected: usize,
    interim_1xx: usize,
    crossed_origin: bool,
    active_req: RequestId,
    timeout_timer: Option<TimerId>,
}

impl RedirectMachine {
    /// 创建并启动首跳请求，返回 `(状态机, 待执行效应列表)`。
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        url: Uri,
        headers: RequestHeaders,
        allow_idle_h1_reuse: bool,
        hop_options: HopOptions,
        max_redirects: usize,
        req_id: RequestId,
        connect_timeout: Option<(TimerId, std::time::Duration)>,
    ) -> (Self, Vec<Effect>) {
        let mut effects = Vec::with_capacity(2);
        effects.push(Effect::Net(NetEffect::SendHop(Box::new(SendHopRequest {
            req_id,
            url: url.clone(),
            headers: headers.clone(),
            allow_idle_h1_reuse,
            options: hop_options.clone(),
        }))));
        let timeout_timer = connect_timeout.map(|(timer_id, duration)| {
            effects.push(Effect::Timer(TimerEffect::Start {
                timer_id,
                duration,
                kind: TimerKind::ConnectTimeout(req_id),
            }));
            timer_id
        });

        let machine = Self {
            initial_url: url.clone(),
            current_url: url.clone(),
            persistent_url: url,
            base_headers: headers,
            allow_idle_h1_reuse,
            hop_options,
            max_redirects,
            redirected: 0,
            interim_1xx: 0,
            crossed_origin: false,
            active_req: req_id,
            timeout_timer,
        };
        (machine, effects)
    }

    /// 当前正在等待响应的请求 ID。
    #[inline]
    pub const fn active_req(&self) -> RequestId {
        self.active_req
    }

    /// 当前建连超时定时器 ID（若有）。
    #[inline]
    pub const fn timeout_timer(&self) -> Option<TimerId> {
        self.timeout_timer
    }

    #[inline]
    fn cancel_timeout_timer(&mut self, out: &mut Vec<Effect>) {
        if let Some(tid) = self.timeout_timer.take() {
            out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
        }
    }

    /// 取消当前在途请求与超时定时器，生成清理效应。
    pub fn cancel_effects(&mut self) -> Vec<Effect> {
        let mut effects = Vec::with_capacity(2);
        effects.push(Effect::Net(NetEffect::CancelRequest {
            req_id: self.active_req,
        }));
        self.cancel_timeout_timer(&mut effects);
        effects
    }

    /// 处理超时事件。若 `timer_id` 匹配，则取消在途请求并返回超时失败。
    pub fn on_timer_fired(&mut self, timer_id: TimerId, out: &mut Vec<Effect>) -> Option<RedirectStep> {
        if self.timeout_timer != Some(timer_id) {
            return None;
        }
        self.timeout_timer = None;
        out.push(Effect::Net(NetEffect::CancelRequest {
            req_id: self.active_req,
        }));
        Some(RedirectStep::Failed(PureError::Timeout {
            stage: TimeoutStage::ConnectHead,
        }))
    }

    /// 处理单跳响应结果，将产生的副作用写入 `out` 并返回转移决策。
    pub fn on_hop_response(
        &mut self,
        req_id: RequestId,
        result: Result<ResponseHeadEvent, PureError>,
        next_req_id: impl FnOnce() -> RequestId,
        out: &mut Vec<Effect>,
    ) -> Option<RedirectStep> {
        if req_id != self.active_req {
            return None;
        }

        let head = match result {
            Ok(h) => h,
            Err(err) => {
                self.cancel_timeout_timer(out);
                return Some(RedirectStep::Failed(err));
            }
        };

        // 跳过 1xx 临时响应（如 100 Continue / 102 Processing / 103 Early Hints；101 Switching Protocols 除外）
        if (100..200).contains(&head.status) && head.status != 101 {
            self.interim_1xx += 1;
            if self.interim_1xx > MAX_INTERIM_1XX {
                self.cancel_timeout_timer(out);
                out.push(Effect::Net(NetEffect::DiscardStream {
                    stream_id: head.stream_id,
                }));
                return Some(RedirectStep::Failed(PureError::from(
                    RedirectError::TooManyInterim1xx(MAX_INTERIM_1XX),
                )));
            }
            return Some(RedirectStep::Continue);
        }
        self.interim_1xx = 0;

        // 提取并存储当前跳下发的全部 Set-Cookie
        let cookies = extract_set_cookies(&head);
        if !cookies.is_empty() {
            out.push(Effect::Net(NetEffect::StoreCookies(Box::new(
                StoreCookiesEffect {
                    url: self.current_url.clone(),
                    set_cookies: cookies,
                },
            ))));
        }

        if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
            let discarded_stream: StreamId = head.stream_id;
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: discarded_stream,
            }));

            let loc = match head.find_header("location") {
                Some(v) => v,
                None => {
                    self.cancel_timeout_timer(out);
                    return Some(RedirectStep::Failed(PureError::from(
                        RedirectError::MissingLocation,
                    )));
                }
            };

            let next_url = match resolve_location(&self.current_url, loc) {
                Ok(u) => u,
                Err(e) => {
                    self.cancel_timeout_timer(out);
                    return Some(RedirectStep::Failed(e));
                }
            };

            self.redirected += 1;
            if self.redirected > self.max_redirects {
                self.cancel_timeout_timer(out);
                return Some(RedirectStep::Failed(PureError::from(
                    RedirectError::MaxRedirect(self.max_redirects),
                )));
            }

            if !is_same_origin(&self.initial_url, &next_url) {
                self.crossed_origin = true;
            }
            if matches!(head.status, 301 | 308) {
                self.persistent_url = next_url.clone();
            }
            self.current_url = next_url.clone();

            let effective_headers = if self.crossed_origin {
                self.base_headers.without_cross_origin_sensitive_headers()
            } else {
                self.base_headers.clone()
            };

            let new_req = next_req_id();
            self.active_req = new_req;
            out.push(Effect::Net(NetEffect::SendHop(Box::new(SendHopRequest {
                req_id: new_req,
                url: next_url,
                headers: effective_headers,
                allow_idle_h1_reuse: self.allow_idle_h1_reuse,
                options: self.hop_options.clone(),
            }))));
            return Some(RedirectStep::Continue);
        }

        // 到达最终响应：取消总建连超时定时器
        self.cancel_timeout_timer(out);

        Some(RedirectStep::Completed(RedirectCompleted {
            final_url: self.current_url.clone(),
            persistent_url: self.persistent_url.clone(),
            response: head,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers_dsl::HeaderPlan;
    use crate::headers_dsl::dsl::custom;
    use crate::transport::interface::HttpVersion;

    #[test]
    fn resolve_location_and_same_origin_rules() {
        let base: Uri = "https://example.com:443/dir/a.bin".parse().unwrap();
        let same: Uri = "HTTPS://EXAMPLE.COM/other".parse().unwrap();
        let diff: Uri = "https://cdn.example.com/other".parse().unwrap();
        assert!(is_same_origin(&base, &same));
        assert!(!is_same_origin(&base, &diff));

        assert_eq!(
            resolve_location(&base, b"//cdn.test/x.bin")
                .unwrap()
                .to_string(),
            "https://cdn.test/x.bin"
        );
        assert_eq!(
            resolve_location(&base, b"/root/b.bin")
                .unwrap()
                .to_string(),
            "https://example.com:443/root/b.bin"
        );
        assert_eq!(
            resolve_location(&base, b"c.bin").unwrap().to_string(),
            "https://example.com:443/dir/c.bin"
        );
        // 点段归并、纯查询替换、fragment 剥离与非法 scheme 拦截
        assert_eq!(
            resolve_location(&base, b"../other/./file.bin#frag")
                .unwrap()
                .to_string(),
            "https://example.com:443/other/file.bin"
        );
        assert_eq!(
            resolve_location(&base, b"?v=2").unwrap().to_string(),
            "https://example.com:443/dir/a.bin?v=2"
        );
        assert_eq!(
            resolve_location(&base, b"#only-frag").unwrap().to_string(),
            "https://example.com:443/dir/a.bin"
        );
        assert!(resolve_location(&base, b"javascript:alert(1)").is_err());
        assert!(resolve_location(&base, b"file:///etc/passwd").is_err());
        assert!(resolve_location(&base, b"https:///nohost").is_err());
        assert!(resolve_location(&base, b"///nohost").is_err());

        // P0-6: RFC 3986 §5.2.4 点段归并保留路径中间的连续斜杠 //
        assert_eq!(remove_dot_segments("/a//b"), "/a//b");
        assert_eq!(remove_dot_segments("/a/./b/../c"), "/a/c");
        assert_eq!(remove_dot_segments("/a//./b"), "/a//b");
        assert_eq!(remove_dot_segments("."), "");
        assert_eq!(remove_dot_segments(".."), "");
        assert_eq!(remove_dot_segments("/a/b/"), "/a/b/");
        assert_eq!(remove_dot_segments("/a/b/."), "/a/b/");
        assert_eq!(remove_dot_segments("/a/b/.."), "/a/");
        assert_eq!(
            resolve_location(&base, b"/a//b").unwrap().to_string(),
            "https://example.com:443/a//b"
        );
        assert_eq!(
            resolve_location(&base, b"https://example.com/a//./b")
                .unwrap()
                .to_string(),
            "https://example.com/a//b"
        );

        // P1-7: 非 http/https 或缺失 scheme 不得被静默视为 http:80 同源
        let http_uri: Uri = "http://example.com/a".parse().unwrap();
        let ftp_uri: Uri = "ftp://example.com/a".parse().unwrap();
        let schemeless_uri: Uri = "//example.com/a".parse().unwrap();
        assert!(uri_host_and_port(&ftp_uri).is_err());
        assert!(uri_host_and_port(&schemeless_uri).is_err());
        assert!(!is_same_origin(&http_uri, &ftp_uri));
        assert!(!is_same_origin(&http_uri, &schemeless_uri));
        assert!(!is_same_origin(&ftp_uri, &ftp_uri));
    }

    #[test]
    fn redirect_errors_are_structured_and_fatal() {
        use crate::pure::retry::{ErrorClass, classify_error};

        // 1. 缺少 Location
        let (mut m, _) = RedirectMachine::start(
            "http://origin.test/a".parse().unwrap(),
            RequestHeaders::default(),
            false,
            HopOptions::default(),
            5,
            RequestId(1),
            None,
        );
        let mut out = Vec::new();
        let step = m
            .on_hop_response(
                RequestId(1),
                Ok(ResponseHeadEvent::new(HttpVersion::Http11, 302, StreamId(1), false)),
                || RequestId(2),
                &mut out,
            )
            .unwrap();
        match step {
            RedirectStep::Failed(err) => {
                assert_eq!(err, PureError::from(RedirectError::MissingLocation));
                assert_eq!(classify_error(&err), ErrorClass::Fatal);
            }
            other => panic!("expected MissingLocation failure, got {other:?}"),
        }

        // 2. 非法 Location
        let err = resolve_location(&"http://origin.test/a".parse().unwrap(), b"").unwrap_err();
        assert!(matches!(
            err,
            PureError::Transport(PureTransportError::Redirect(RedirectError::InvalidLocation(_)))
        ));
        assert_eq!(classify_error(&err), ErrorClass::Fatal);

        // 3. 超过连续 1xx 上限
        let (mut m, _) = RedirectMachine::start(
            "http://origin.test/a".parse().unwrap(),
            RequestHeaders::default(),
            false,
            HopOptions::default(),
            5,
            RequestId(1),
            None,
        );
        let mut last = None;
        for _ in 0..=MAX_INTERIM_1XX {
            out.clear();
            last = m.on_hop_response(
                RequestId(1),
                Ok(ResponseHeadEvent::new(HttpVersion::Http11, 100, StreamId(1), false)),
                || RequestId(2),
                &mut out,
            );
        }
        match last.unwrap() {
            RedirectStep::Failed(err) => {
                assert_eq!(
                    err,
                    PureError::from(RedirectError::TooManyInterim1xx(MAX_INTERIM_1XX))
                );
                assert_eq!(classify_error(&err), ErrorClass::Fatal);
            }
            other => panic!("expected TooManyInterim1xx failure, got {other:?}"),
        }

        // 4. 超过最大重定向次数
        let (mut m, _) = RedirectMachine::start(
            "http://origin.test/a".parse().unwrap(),
            RequestHeaders::default(),
            false,
            HopOptions::default(),
            1,
            RequestId(1),
            None,
        );
        out.clear();
        let _ = m.on_hop_response(
            RequestId(1),
            Ok(ResponseHeadEvent::from_pairs(
                HttpVersion::Http11,
                302,
                StreamId(1),
                false,
                [(b"Location".as_slice(), b"/b".as_slice())],
            )),
            || RequestId(2),
            &mut out,
        );
        out.clear();
        let step = m
            .on_hop_response(
                RequestId(2),
                Ok(ResponseHeadEvent::from_pairs(
                    HttpVersion::Http11,
                    302,
                    StreamId(2),
                    false,
                    [(b"Location".as_slice(), b"/c".as_slice())],
                )),
                || RequestId(3),
                &mut out,
            )
            .unwrap();
        match step {
            RedirectStep::Failed(err) => {
                assert_eq!(err, PureError::from(RedirectError::MaxRedirect(1)));
                assert_eq!(classify_error(&err), ErrorClass::Fatal);
            }
            other => panic!("expected MaxRedirect failure, got {other:?}"),
        }
    }

    #[test]
    fn redirect_machine_skips_1xx_interim_responses() {
        let (mut m, _init) = RedirectMachine::start(
            "http://origin.test/file".parse().unwrap(),
            RequestHeaders::default(),
            false,
            HopOptions::default(),
            5,
            RequestId(1),
            Some((TimerId(9), std::time::Duration::from_secs(10))),
        );
        let mut out = Vec::new();
        let s1 = m
            .on_hop_response(
                RequestId(1),
                Ok(ResponseHeadEvent::from_pairs(
                    HttpVersion::Http11,
                    103,
                    StreamId(1),
                    false,
                    [(b"Link".as_slice(), b"</preload>".as_slice())],
                )),
                || panic!("1xx 不应分配新 req_id"),
                &mut out,
            )
            .unwrap();
        assert_eq!(s1, RedirectStep::Continue);
        assert!(out.is_empty(), "1xx 不应取消定时器或丢弃流");
        assert_eq!(m.timeout_timer(), Some(TimerId(9)));

        let s2 = m
            .on_hop_response(
                RequestId(1),
                Ok(ResponseHeadEvent::from_pairs(
                    HttpVersion::Http11,
                    200,
                    StreamId(1),
                    false,
                    [(b"Content-Length".as_slice(), b"4096".as_slice())],
                )),
                || panic!("200 不应分配新 req_id"),
                &mut out,
            )
            .unwrap();
        assert!(matches!(s2, RedirectStep::Completed(done) if done.response.status == 200));
        assert_eq!(m.timeout_timer(), None);
    }

    #[test]
    fn redirect_machine_strips_cross_origin_headers_and_tracks_permanent_url() {
        let plan = HeaderPlan::builder()
            .slots([
                custom("Authorization", "Bearer secret"),
                custom("X-Trace", "keep"),
            ])
            .build();
        let (mut m, init_eff) = RedirectMachine::start(
            "http://origin.test/start".parse().unwrap(),
            RequestHeaders::from_plan(plan),
            false,
            HopOptions::default(),
            5,
            RequestId(1),
            None,
        );
        assert_eq!(init_eff.len(), 1);

        // 第 1 跳：301 永久同源重定向 + Set-Cookie
        let mut out = Vec::new();
        let step1 = m
            .on_hop_response(
                RequestId(1),
                Ok(ResponseHeadEvent::from_pairs(
                    HttpVersion::Http11,
                    301,
                    StreamId(10),
                    false,
                    [
                        (b"Location".as_slice(), b"/perm".as_slice()),
                        (b"Set-Cookie".as_slice(), b"sid=1; Path=/".as_slice()),
                    ],
                )),
                || RequestId(2),
                &mut out,
            )
            .unwrap();
        assert_eq!(step1, RedirectStep::Continue);
        assert!(out.iter().any(|e| matches!(
            e,
            Effect::Net(NetEffect::StoreCookies(sc)) if sc.set_cookies.len() == 1
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            Effect::Net(NetEffect::DiscardStream { stream_id: StreamId(10) })
        )));

        // 第 2 跳：302 临时跨域重定向 -> 必须剥离 Authorization，但 persistent_url 保持 /perm
        out.clear();
        let step2 = m
            .on_hop_response(
                RequestId(2),
                Ok(ResponseHeadEvent::from_pairs(
                    HttpVersion::Http2,
                    302,
                    StreamId(11),
                    false,
                    [(b"Location".as_slice(), b"https://cdn.other/file.bin".as_slice())],
                )),
                || RequestId(3),
                &mut out,
            )
            .unwrap();
        assert_eq!(step2, RedirectStep::Continue);
        let next_send = out.iter().find_map(|e| match e {
            Effect::Net(NetEffect::SendHop(req)) => Some(&req.headers),
            _ => None,
        });
        let next_headers = next_send.expect("应发出第 3 跳请求");
        assert!(
            !next_headers
                .plan
                .iter_custom_headers()
                .any(|(n, _)| n.canonical().as_str() == "authorization")
        );
        assert!(
            next_headers
                .plan
                .iter_custom_headers()
                .any(|(n, _)| n.canonical().as_str() == "x-trace")
        );

        // 第 3 跳：200 最终响应
        out.clear();
        let step3 = m
            .on_hop_response(
                RequestId(3),
                Ok(ResponseHeadEvent::from_pairs(
                    HttpVersion::Http2,
                    200,
                    StreamId(12),
                    false,
                    [(b"Content-Length".as_slice(), b"4096".as_slice())],
                )),
                || panic!("最终响应不应分配新 req_id"),
                &mut out,
            )
            .unwrap();
        match step3 {
            RedirectStep::Completed(done) => {
                assert_eq!(done.final_url.to_string(), "https://cdn.other/file.bin");
                assert_eq!(done.persistent_url.to_string(), "http://origin.test/perm");
            }
            other => panic!("预期完成，实际: {other:?}"),
        }
    }
}
