//! 跨协议 Headers 编译器（支持通用 DSL 编译与下载器强制内置头覆盖编译）。

use std::collections::HashSet;

use bytes::{Bytes, BytesMut};
use http::Uri;
use http::header::{self, HeaderName, HeaderValue};

use crate::headers_dsl::context::{CompiledHeaders, RequestContext, RequestHeaders};
use crate::headers_dsl::error::HeaderDslError;
use crate::headers_dsl::plan::HeaderPlan;
use crate::headers_dsl::proto::{Pseudo, PseudoValues, TargetProto, resolve_pseudos};
use crate::headers_dsl::slot::{GroupSort, HeaderSlot, InnerHeader, MissingInnerPolicy};

/// RFC 9113 §8.2.2 & RFC 9114 §4.2：H2/H3 禁止发送连接级头，`te` 仅允许 `trailers`。
pub(crate) fn is_forbidden_h2_h3(name: &HeaderName, value: &HeaderValue) -> bool {
    let s = name.as_str();
    if matches!(
        s,
        "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade"
    ) {
        return true;
    }
    if s == "te" {
        return !value.as_bytes().eq_ignore_ascii_case(b"trailers");
    }
    false
}

/// 判断给定头名是否属于下载器在 HTTP/1.1 下需剥离的逐跳/连接控制头。
fn is_h11_download_stripped(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-connection"
            | "transfer-encoding"
            | "upgrade"
            | "te"
    )
}

/// 将规范头名映射为对应的具体 `InnerHeader`（用于强制内置头拦截检测）。
fn canonical_to_inner(name: &HeaderName) -> Option<InnerHeader> {
    match name.as_str() {
        "host" => Some(InnerHeader::Host),
        "connection" => Some(InnerHeader::Connection),
        "user-agent" => Some(InnerHeader::UserAgent),
        "range" => Some(InnerHeader::Range),
        "if-range" => Some(InnerHeader::IfRange),
        "content-length" => Some(InnerHeader::ContentLength),
        "content-type" => Some(InnerHeader::ContentType),
        "accept-encoding" => Some(InnerHeader::AcceptEncoding),
        "cookie" => Some(InnerHeader::Cookie),
        "priority" => Some(InnerHeader::Priority),
        _ => None,
    }
}

/// 内部编译模式配置。
#[derive(Debug, Clone, Copy, Default)]
struct CompileOptions {
    /// 按位标记强制由内置上下文覆盖（禁止被 `Custom` / `CustomGroup` 覆写或透传）的内置头
    forced_inners_mask: u16,
    /// 下载器模式：H11 剥离逐跳头、H2/H3 剥离 `host` 并补齐必需伪头、非严格模式下补齐下载器核心内置头
    download_mode: bool,
}

impl CompileOptions {
    #[inline]
    const fn is_forced(self, kind: InnerHeader) -> bool {
        (self.forced_inners_mask & kind.bit()) != 0
    }

    fn is_custom_blocked(self, target: TargetProto, name: &HeaderName, value: &HeaderValue) -> bool {
        if let Some(kind) = canonical_to_inner(name)
            && self.is_forced(kind)
        {
            return true;
        }
        if self.download_mode {
            match target {
                TargetProto::H11 => is_h11_download_stripped(name),
                TargetProto::H2 | TargetProto::H3 => {
                    name == header::HOST || is_forbidden_h2_h3(name, value)
                }
            }
        } else {
            target != TargetProto::H11 && is_forbidden_h2_h3(name, value)
        }
    }
}

/// 通用声明式蓝图编译入口（完全遵循 `Custom` 覆盖 `Inner` 与 `MissingInnerPolicy` 语义）。
pub(crate) fn compile_plan(
    plan: &HeaderPlan,
    target: TargetProto,
    ctx: &RequestContext,
) -> Result<CompiledHeaders, HeaderDslError> {
    compile_plan_with_options(plan, target, ctx, CompileOptions::default())
}

/// 下载器运行时专用的跨协议请求头编译参数。
pub(crate) struct DownloadCompileInput<'a> {
    pub(crate) target: TargetProto,
    pub(crate) url: &'a Uri,
    pub(crate) req_headers: &'a RequestHeaders,
    pub(crate) jar_cookie: Option<&'a [u8]>,
    pub(crate) default_user_agent: Option<&'a str>,
    pub(crate) fallback_user_agent: &'static str,
}

/// 将 [`RequestHeaders`] 与下载器运行态参数（URL、分段 Range/If-Range、CookieJar、User-Agent）
/// 编译为对应目标协议（H11 / H2 / H3）的最终线序头。
///
/// 强制覆盖语义：
/// - `Host`/`:authority`、`Connection`/逐跳头、`Range`、`If-Range` 始终由下载器强制管理；
/// - `jar_cookie` 非空时强制覆盖自定义 `Cookie`（H11 以 `"; "` 折叠，H2/H3 按条拆分）；
/// - `default_user_agent` 为 `Some(...)` 时强制覆盖自定义 `User-Agent`；为 `None` 时允许自定义 `User-Agent`，
///   若用户亦未指定则回退至 `fallback_user_agent`。
pub(crate) fn compile_download_headers(
    input: DownloadCompileInput<'_>,
) -> Result<CompiledHeaders, HeaderDslError> {
    let authority = input
        .url
        .authority()
        .ok_or_else(|| HeaderDslError::InvalidValue("URL 缺少 authority".to_string()))?
        .as_str();
    let scheme = match input.target {
        TargetProto::H3 => "https",
        TargetProto::H2 => input.url.scheme_str().unwrap_or("https"),
        TargetProto::H11 => input.url.scheme_str().unwrap_or("http"),
    };
    let path = input
        .url
        .path_and_query()
        .map_or("/", |pq| pq.as_str());

    if let Some(ua) = input.default_user_agent
        && ua.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
    {
        return Err(HeaderDslError::InvalidValue(
            "User-Agent 包含非法控制字符".to_string(),
        ));
    }

    let jar_cookie = input.jar_cookie.filter(|c| !c.is_empty());
    if let Some(cookie) = jar_cookie
        && cookie.iter().any(|&b| b == b'\r' || b == b'\n' || b == 0)
    {
        return Err(HeaderDslError::InvalidValue(
            "Cookie 包含非法控制字符".to_string(),
        ));
    }

    let host_val = HeaderValue::from_str(authority)?;
    let ua_val = match input.default_user_agent {
        Some(ua) => HeaderValue::from_str(ua)?,
        None => HeaderValue::from_static(input.fallback_user_agent),
    };

    let mut cookies = Vec::new();
    if let Some(raw_cookie) = jar_cookie {
        for part in raw_cookie.split(|&b| b == b';') {
            let trimmed = trim_ascii_whitespace(part);
            if !trimmed.is_empty() {
                cookies.push(HeaderValue::from_bytes(trimmed)?);
            }
        }
    }

    let ctx = RequestContext {
        pseudo: PseudoValues {
            method: Some(Bytes::from_static(b"GET")),
            authority: Some(Bytes::copy_from_slice(authority.as_bytes())),
            scheme: Some(Bytes::copy_from_slice(scheme.as_bytes())),
            path: Some(Bytes::copy_from_slice(path.as_bytes())),
            protocol: None,
        },
        host: Some(host_val),
        connection: Some(HeaderValue::from_static("keep-alive")),
        user_agent: Some(ua_val),
        range: input.req_headers.range.clone(),
        if_range: input.req_headers.if_range.clone(),
        content_length: None,
        content_type: None,
        accept_encoding: None,
        cookies,
        priority: None,
    };

    let mut forced_inners_mask = InnerHeader::Host.bit()
        | InnerHeader::Connection.bit()
        | InnerHeader::Range.bit()
        | InnerHeader::IfRange.bit();
    if !ctx.cookies.is_empty() {
        forced_inners_mask |= InnerHeader::Cookie.bit();
    }
    if input.default_user_agent.is_some() {
        forced_inners_mask |= InnerHeader::UserAgent.bit();
    }

    compile_plan_with_options(
        &input.req_headers.plan,
        input.target,
        &ctx,
        CompileOptions {
            forced_inners_mask,
            download_mode: true,
        },
    )
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn compile_plan_with_options(
    plan: &HeaderPlan,
    target: TargetProto,
    ctx: &RequestContext,
    opts: CompileOptions,
) -> Result<CompiledHeaders, HeaderDslError> {
    let target_mask = target.as_mask();

    // 1. 预扫描：收集本次会在目标协议下实际发出的 Custom 头名与显式点名的 InnerHeader。
    let mut custom_override_names = HashSet::<HeaderName>::new();
    let mut explicit_inners = HashSet::<InnerHeader>::new();

    for slot in plan.slots() {
        match slot {
            HeaderSlot::Custom { name, value, proto } if proto.intersects(target_mask) => {
                if !opts.is_custom_blocked(target, name.canonical(), value) {
                    custom_override_names.insert(name.canonical().clone());
                }
            }
            HeaderSlot::CustomGroup { headers, proto, .. } if proto.intersects(target_mask) => {
                for (name, value) in headers {
                    if !opts.is_custom_blocked(target, name.canonical(), value) {
                        custom_override_names.insert(name.canonical().clone());
                    }
                }
            }
            HeaderSlot::Inner { kind, proto, .. }
                if proto.intersects(target_mask) && *kind != InnerHeader::RemainingInner =>
            {
                explicit_inners.insert(*kind);
            }
            _ => {}
        }
    }

    // 2. 按槽位顺序展开。
    let mut emitted_inners = HashSet::<InnerHeader>::new();
    let mut h11_out: Vec<(Bytes, HeaderValue)> = Vec::new();
    let mut h23_out: Vec<(HeaderName, HeaderValue)> = Vec::new();

    for slot in plan.slots() {
        match slot {
            HeaderSlot::Custom { name, value, proto } => {
                if !proto.intersects(target_mask)
                    || opts.is_custom_blocked(target, name.canonical(), value)
                {
                    continue;
                }
                push_header(
                    target,
                    name.raw_bytes(),
                    name.canonical().clone(),
                    value.clone(),
                    &mut h11_out,
                    &mut h23_out,
                );
            }
            HeaderSlot::CustomGroup {
                headers,
                sort,
                proto,
            } => {
                if !proto.intersects(target_mask) {
                    continue;
                }
                match sort {
                    GroupSort::AsIs => {
                        for (name, value) in headers {
                            if opts.is_custom_blocked(target, name.canonical(), value) {
                                continue;
                            }
                            push_header(
                                target,
                                name.raw_bytes(),
                                name.canonical().clone(),
                                value.clone(),
                                &mut h11_out,
                                &mut h23_out,
                            );
                        }
                    }
                    GroupSort::Alphabetical => {
                        let mut indices: Vec<usize> = (0..headers.len()).collect();
                        indices.sort_by(|&a, &b| {
                            headers[a]
                                .0
                                .canonical()
                                .as_str()
                                .cmp(headers[b].0.canonical().as_str())
                        });
                        for idx in indices {
                            let (name, value) = &headers[idx];
                            if opts.is_custom_blocked(target, name.canonical(), value) {
                                continue;
                            }
                            push_header(
                                target,
                                name.raw_bytes(),
                                name.canonical().clone(),
                                value.clone(),
                                &mut h11_out,
                                &mut h23_out,
                            );
                        }
                    }
                }
            }
            HeaderSlot::Inner {
                kind,
                case_override,
                proto,
            } => {
                if !proto.intersects(target_mask) {
                    continue;
                }
                if *kind == InnerHeader::RemainingInner {
                    for candidate in InnerHeader::ALL_CONCRETE {
                        if !candidate.default_proto().intersects(target_mask)
                            || explicit_inners.contains(&candidate)
                            || emitted_inners.contains(&candidate)
                        {
                            continue;
                        }
                        emit_inner_header(
                            target,
                            candidate,
                            None,
                            ctx,
                            &custom_override_names,
                            &mut emitted_inners,
                            &mut h11_out,
                            &mut h23_out,
                        );
                    }
                } else if !emitted_inners.contains(kind) {
                    emit_inner_header(
                        target,
                        *kind,
                        case_override.as_deref(),
                        ctx,
                        &custom_override_names,
                        &mut emitted_inners,
                        &mut h11_out,
                        &mut h23_out,
                    );
                }
            }
        }
    }

    // 3. 兜底处理未显式排布且未被 Custom 覆盖的内置头。
    for candidate in InnerHeader::ALL_CONCRETE {
        if !candidate.default_proto().intersects(target_mask) {
            continue;
        }
        let canonical = candidate.canonical_name().expect("concrete inner has name");
        if custom_override_names.contains(&canonical) || emitted_inners.contains(&candidate) {
            continue;
        }

        let is_required = candidate.is_protocol_required(target);
        let has_val = ctx.has_value(candidate);

        match plan.missing_inner_policy() {
            MissingInnerPolicy::StrictError => {
                // H11 的 Host 无论 ctx 是否提供都属于必需头；Content-Length / Range / If-Range 仅在有值时必需。
                let missing_required = (candidate == InnerHeader::Host
                    && target == TargetProto::H11)
                    || (is_required && has_val);
                if missing_required {
                    return Err(HeaderDslError::MissingRequiredHeader(candidate));
                }
            }
            MissingInnerPolicy::RequiredOnly => {
                let should_emit = if opts.download_mode {
                    (is_required || candidate.is_download_managed(target)) && has_val
                } else {
                    is_required && has_val
                };
                if should_emit {
                    emit_inner_header(
                        target,
                        candidate,
                        None,
                        ctx,
                        &custom_override_names,
                        &mut emitted_inners,
                        &mut h11_out,
                        &mut h23_out,
                    );
                }
            }
            MissingInnerPolicy::AppendAll => {
                if has_val {
                    emit_inner_header(
                        target,
                        candidate,
                        None,
                        ctx,
                        &custom_override_names,
                        &mut emitted_inners,
                        &mut h11_out,
                        &mut h23_out,
                    );
                }
            }
        }
    }

    // 4. 构造目标协议结果。
    match target {
        TargetProto::H11 => Ok(CompiledHeaders::H11 { headers: h11_out }),
        TargetProto::H2 => {
            let pseudo_order = finalize_pseudo_order(plan.h2_pseudo_order(), opts.download_mode);
            let pseudo_headers = resolve_pseudos(&pseudo_order, &ctx.pseudo);
            Ok(CompiledHeaders::H2 {
                pseudo_order,
                pseudo_headers,
                headers: h23_out,
            })
        }
        TargetProto::H3 => {
            let pseudo_order = finalize_pseudo_order(plan.h3_pseudo_order(), opts.download_mode);
            let pseudo_headers = resolve_pseudos(&pseudo_order, &ctx.pseudo);
            Ok(CompiledHeaders::H3 {
                pseudo_order,
                pseudo_headers,
                headers: h23_out,
            })
        }
    }
}

fn finalize_pseudo_order(configured: &[Pseudo], ensure_required: bool) -> Vec<Pseudo> {
    let mut order = configured.to_vec();
    if ensure_required {
        for req in Pseudo::REQUIRED_REQUEST_PSEUDOS {
            if !order.contains(&req) {
                order.push(req);
            }
        }
    }
    order
}

fn push_header(
    target: TargetProto,
    raw_h11_name: Bytes,
    canonical: HeaderName,
    value: HeaderValue,
    h11_out: &mut Vec<(Bytes, HeaderValue)>,
    h23_out: &mut Vec<(HeaderName, HeaderValue)>,
) {
    match target {
        TargetProto::H11 => h11_out.push((raw_h11_name, value)),
        TargetProto::H2 | TargetProto::H3 => {
            if !is_forbidden_h2_h3(&canonical, &value) {
                h23_out.push((canonical, value));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_inner_header(
    target: TargetProto,
    kind: InnerHeader,
    case_override: Option<&str>,
    ctx: &RequestContext,
    custom_override_names: &HashSet<HeaderName>,
    emitted_inners: &mut HashSet<InnerHeader>,
    h11_out: &mut Vec<(Bytes, HeaderValue)>,
    h23_out: &mut Vec<(HeaderName, HeaderValue)>,
) {
    let Some(canonical) = kind.canonical_name() else {
        return;
    };
    if custom_override_names.contains(&canonical) {
        emitted_inners.insert(kind);
        return;
    }

    let h11_name = match case_override {
        Some(raw) if kind.validate_h11_case_override(raw).is_ok() => {
            Bytes::copy_from_slice(raw.as_bytes())
        }
        _ => Bytes::from_static(
            kind.default_h11_name()
                .expect("concrete inner header has default h11 name")
                .as_bytes(),
        ),
    };

    if kind == InnerHeader::Cookie {
        if ctx.cookies.is_empty() {
            return;
        }
        match target {
            TargetProto::H11 => {
                // H11 将多条 Cookie 用 "; " 折叠为单条头。
                let total_len: usize = ctx.cookies.iter().map(|c| c.len()).sum::<usize>()
                    + ctx.cookies.len().saturating_sub(1) * 2;
                let mut buf = BytesMut::with_capacity(total_len);
                for (i, cookie) in ctx.cookies.iter().enumerate() {
                    if i > 0 {
                        buf.extend_from_slice(b"; ");
                    }
                    buf.extend_from_slice(cookie.as_bytes());
                }
                if let Ok(folded) = HeaderValue::from_maybe_shared(buf.freeze()) {
                    h11_out.push((h11_name, folded));
                }
            }
            TargetProto::H2 | TargetProto::H3 => {
                // H2/H3 按条拆分为多个 cookie 字段以模拟浏览器 HPACK/QPACK 行为。
                for cookie in &ctx.cookies {
                    h23_out.push((header::COOKIE, cookie.clone()));
                }
            }
        }
        emitted_inners.insert(kind);
        return;
    }

    if let Some(value) = ctx.single_value(kind) {
        push_header(target, h11_name, canonical, value.clone(), h11_out, h23_out);
        emitted_inners.insert(kind);
    }
}
