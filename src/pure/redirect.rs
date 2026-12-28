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
    Effect, NetEffect, RequestId, ResponseHeadEvent, StreamId, TimerEffect, TimerId, TimerKind,
};
use crate::pure::error::{PureError, PureTransportError};

/// 提取 URI 中的主机名与默认端口（`https` 默认 443，其余默认 80）。
pub fn uri_host_and_port(uri: &Uri) -> Result<(&str, u16), PureError> {
    let host = uri
        .host()
        .ok_or_else(|| PureError::Transport(PureTransportError::InvalidUrl(uri.to_string())))?;
    let port = match uri.port_u16() {
        Some(p) => p,
        None => match uri.scheme_str() {
            Some(s) if s.eq_ignore_ascii_case("https") => 443,
            _ => 80,
        },
    };
    Ok((host, port))
}

/// 纯函数判断两个 URI 是否同源（scheme、host 忽略大小写一致且端口相同）。
pub fn is_same_origin(a: &Uri, b: &Uri) -> bool {
    let scheme_a = a.scheme_str().unwrap_or("http");
    let scheme_b = b.scheme_str().unwrap_or("http");
    if !scheme_a.eq_ignore_ascii_case(scheme_b) {
        return false;
    }
    let (Ok((host_a, port_a)), Ok((host_b, port_b))) = (uri_host_and_port(a), uri_host_and_port(b))
    else {
        return false;
    };
    port_a == port_b && host_a.eq_ignore_ascii_case(host_b)
}

/// 纯函数根据当前 `base` URI 解析 HTTP `Location` 头部值（支持绝对 URL、协议相对 `//`、根相对 `/` 与目录相对路径）。
pub fn resolve_location(base: &Uri, location_bytes: &[u8]) -> Result<Uri, PureError> {
    let raw = std::str::from_utf8(location_bytes)
        .map_err(|_| PureError::Transport(PureTransportError::H1("Location 包含非法 UTF-8".into())))?
        .trim();
    if raw.is_empty() {
        return Err(PureError::Transport(PureTransportError::H1(
            "Location 为空".into(),
        )));
    }

    // 1. 协议相对 URL："//cdn.example.com/file"
    if let Some(rest) = raw.strip_prefix("//") {
        let scheme = base.scheme_str().unwrap_or("http");
        return format!("{scheme}://{rest}")
            .parse::<Uri>()
            .map_err(|_| {
                PureError::Transport(PureTransportError::H1("协议相对 Location 格式非法".into()))
            });
    }

    // 2. 完整绝对 URL（含 scheme）
    if let Ok(loc) = raw.parse::<Uri>()
        && loc.scheme().is_some()
    {
        return Ok(loc);
    }

    // 3. 根相对路径 "/path?q" 或目录相对路径 "sub/file"
    let mut parts = base.clone().into_parts();
    let new_pq = if raw.starts_with('/') {
        raw.to_string()
    } else {
        let base_path = base.path();
        let dir = match base_path.rfind('/') {
            Some(idx) => &base_path[..=idx],
            None => "/",
        };
        format!("{dir}{raw}")
    };
    parts.path_and_query = Some(new_pq.parse().map_err(|_| {
        PureError::Transport(PureTransportError::H1("相对 Location 路径非法".into()))
    })?);
    Uri::from_parts(parts)
        .map_err(|_| PureError::Transport(PureTransportError::H1("无法拼接重定向 URL".into())))
}

/// 从单跳响应头提取全部 `Set-Cookie` 字节值。
pub fn extract_set_cookies(headers: &[(String, Vec<u8>)]) -> Vec<Vec<u8>> {
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.clone())
        .collect()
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
    max_redirects: usize,
    redirected: usize,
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
        max_redirects: usize,
        req_id: RequestId,
        connect_timeout: Option<(TimerId, std::time::Duration)>,
    ) -> (Self, Vec<Effect>) {
        let mut effects = Vec::with_capacity(2);
        effects.push(Effect::Net(NetEffect::SendHop {
            req_id,
            url: url.clone(),
            headers: headers.clone(),
            allow_idle_h1_reuse,
        }));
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
            max_redirects,
            redirected: 0,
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

    /// 取消当前在途请求与超时定时器，生成清理效应。
    pub fn cancel_effects(&mut self) -> Vec<Effect> {
        let mut effects = Vec::with_capacity(2);
        effects.push(Effect::Net(NetEffect::CancelRequest {
            req_id: self.active_req,
        }));
        if let Some(tid) = self.timeout_timer.take() {
            effects.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
        }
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
            stage: "连接与响应头读取",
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
                if let Some(tid) = self.timeout_timer.take() {
                    out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
                }
                return Some(RedirectStep::Failed(err));
            }
        };

        // 提取并存储当前跳下发的全部 Set-Cookie
        let cookies = extract_set_cookies(&head.headers);
        if !cookies.is_empty() {
            out.push(Effect::Net(NetEffect::StoreCookies {
                url: self.current_url.clone(),
                set_cookies: cookies,
            }));
        }

        if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
            let discarded_stream: StreamId = head.stream_id;
            out.push(Effect::Net(NetEffect::DiscardStream {
                stream_id: discarded_stream,
            }));

            let loc = match head
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("location"))
            {
                Some((_, v)) => v,
                None => {
                    if let Some(tid) = self.timeout_timer.take() {
                        out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
                    }
                    return Some(RedirectStep::Failed(PureError::Transport(
                        PureTransportError::H1("重定向响应缺少 Location 头".into()),
                    )));
                }
            };

            let next_url = match resolve_location(&self.current_url, loc) {
                Ok(u) => u,
                Err(e) => {
                    if let Some(tid) = self.timeout_timer.take() {
                        out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
                    }
                    return Some(RedirectStep::Failed(e));
                }
            };

            self.redirected += 1;
            if self.redirected > self.max_redirects {
                if let Some(tid) = self.timeout_timer.take() {
                    out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
                }
                return Some(RedirectStep::Failed(PureError::Transport(
                    PureTransportError::MaxRedirect(self.max_redirects),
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
            out.push(Effect::Net(NetEffect::SendHop {
                req_id: new_req,
                url: next_url,
                headers: effective_headers,
                allow_idle_h1_reuse: self.allow_idle_h1_reuse,
            }));
            return Some(RedirectStep::Continue);
        }

        // 到达最终响应：取消总建连超时定时器
        if let Some(tid) = self.timeout_timer.take() {
            out.push(Effect::Timer(TimerEffect::Cancel { timer_id: tid }));
        }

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
                Ok(ResponseHeadEvent {
                    version: HttpVersion::Http11,
                    status: 301,
                    headers: vec![
                        ("Location".into(), b"/perm".to_vec()),
                        ("Set-Cookie".into(), b"sid=1; Path=/".to_vec()),
                    ],
                    stream_id: StreamId(10),
                    connection_close: false,
                }),
                || RequestId(2),
                &mut out,
            )
            .unwrap();
        assert_eq!(step1, RedirectStep::Continue);
        assert!(out.iter().any(|e| matches!(
            e,
            Effect::Net(NetEffect::StoreCookies { set_cookies, .. }) if set_cookies.len() == 1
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
                Ok(ResponseHeadEvent {
                    version: HttpVersion::Http2,
                    status: 302,
                    headers: vec![("Location".into(), b"https://cdn.other/file.bin".to_vec())],
                    stream_id: StreamId(11),
                    connection_close: false,
                }),
                || RequestId(3),
                &mut out,
            )
            .unwrap();
        assert_eq!(step2, RedirectStep::Continue);
        let next_send = out.iter().find_map(|e| match e {
            Effect::Net(NetEffect::SendHop { headers, .. }) => Some(headers),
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
                Ok(ResponseHeadEvent {
                    version: HttpVersion::Http2,
                    status: 200,
                    headers: vec![("Content-Length".into(), b"4096".to_vec())],
                    stream_id: StreamId(12),
                    connection_close: false,
                }),
                || unreachable!(),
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
