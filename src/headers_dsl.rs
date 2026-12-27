//! 面向 HTTP/1.1 (h11)、HTTP/2 (h2)、HTTP/3 (h3) 的声明式 Headers 线序 DSL 与协议编译器。
//!
//! 子模块拆分：
//! - [`proto`]：协议作用域掩码（[`Proto`]）、目标协议（[`TargetProto`]）与 H2/H3 伪头部（[`Pseudo`] / [`PseudoValues`]）；
//! - [`header_name`]：保留 H11 原始大小写与 H2/H3 规范小写的 [`CaseHeaderName`]；
//! - [`slot`]：内置头占位符（[`InnerHeader`]）、分组排序（[`GroupSort`]）、槽位（[`HeaderSlot`]）与遗漏策略（[`MissingInnerPolicy`]）；
//! - [`context`]：请求编译上下文（[`RequestContext`]）、策略请求头规格（[`RequestHeaders`]）与编译结果（[`CompiledHeaders`]）；
//! - [`plan`]：可复用跨协议蓝图（[`HeaderPlan`]）与构建器（[`HeaderPlanBuilder`]）；
//! - [`compiler`]：通用与下载器内置头强制覆盖编译器；
//! - [`dsl`]：快捷构造辅助函数（`custom` / `try_custom` / `custom_group` / `inner`）；
//! - [`error`]：DSL 构建与编译错误类型（[`HeaderDslError`]）。

pub mod compiler;
pub mod context;
pub mod dsl;
pub mod error;
pub mod header_name;
pub mod plan;
pub mod proto;
pub mod slot;

pub use context::{CompiledHeaders, RequestContext, RequestHeaders};
pub use error::HeaderDslError;
pub use header_name::CaseHeaderName;
pub use plan::{HeaderPlan, HeaderPlanBuilder};
pub use proto::{Proto, Pseudo, PseudoValues, TargetProto};
pub use slot::{GroupSort, HeaderSlot, InnerHeader, MissingInnerPolicy};

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use http::{HeaderValue, Uri};

    use super::compiler::{DownloadCompileInput, compile_download_headers};
    use super::dsl::*;
    use super::*;

    fn sample_context() -> RequestContext {
        RequestContext {
            pseudo: PseudoValues {
                method: Some(Bytes::from_static(b"POST")),
                authority: Some(Bytes::from_static(b"api.example.com")),
                scheme: Some(Bytes::from_static(b"https")),
                path: Some(Bytes::from_static(b"/v1/submit")),
                protocol: None,
            },
            host: Some(HeaderValue::from_static("api.example.com")),
            connection: Some(HeaderValue::from_static("keep-alive")),
            user_agent: None,
            range: None,
            if_range: None,
            content_length: Some(HeaderValue::from_static("42")),
            content_type: Some(HeaderValue::from_static("application/json")),
            accept_encoding: Some(HeaderValue::from_static("gzip, deflate, br, zstd")),
            cookies: vec![
                HeaderValue::from_static("sid=abc123"),
                HeaderValue::from_static("csrf=xyz789"),
            ],
            priority: Some(HeaderValue::from_static("u=1, i")),
        }
    }

    fn sample_plan() -> HeaderPlan {
        let user_headers = vec![
            (
                CaseHeaderName::from_static("X-Trace-Id"),
                HeaderValue::from_static("t-001"),
            ),
            (
                CaseHeaderName::from_static("Authorization"),
                HeaderValue::from_static("Bearer token"),
            ),
        ];

        HeaderPlan::builder()
            .pseudo_order([
                Pseudo::Method,
                Pseudo::Authority,
                Pseudo::Scheme,
                Pseudo::Path,
            ])
            .h3_pseudo_order([
                Pseudo::Method,
                Pseudo::Scheme,
                Pseudo::Authority,
                Pseudo::Path,
            ])
            .slots([
                inner(InnerHeader::Host),
                inner(InnerHeader::Connection),
                inner(InnerHeader::ContentLength),
                custom("sec-ch-ua", "\"Chromium\";v=\"131\""),
                custom("User-Agent", "Mozilla/5.0"),
                custom_group(user_headers).sort_alpha(),
                inner(InnerHeader::ContentType),
                custom("Accept", "*/*"),
                inner(InnerHeader::AcceptEncoding),
                inner(InnerHeader::Cookie),
                inner(InnerHeader::Priority),
                // 故意放一个在 H2/H3 下非法的头，验证自动过滤
                custom("Upgrade", "h2c"),
            ])
            .build()
    }

    #[test]
    fn compile_h11_preserves_case_and_folds_cookies() {
        let compiled = sample_plan()
            .compile(TargetProto::H11, &sample_context())
            .unwrap();

        let CompiledHeaders::H11 { headers } = compiled else {
            panic!("expected H11");
        };

        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(k, v)| (std::str::from_utf8(k).unwrap(), v.to_str().unwrap()))
            .collect();

        assert_eq!(
            pairs,
            vec![
                ("Host", "api.example.com"),
                ("Connection", "keep-alive"),
                ("Content-Length", "42"),
                ("sec-ch-ua", "\"Chromium\";v=\"131\""),
                ("User-Agent", "Mozilla/5.0"),
                // CustomGroup 已按字母序排列且保留原始大小写
                ("Authorization", "Bearer token"),
                ("X-Trace-Id", "t-001"),
                ("Content-Type", "application/json"),
                ("Accept", "*/*"),
                ("Accept-Encoding", "gzip, deflate, br, zstd"),
                // Cookie 在 H11 下自动合并
                ("Cookie", "sid=abc123; csrf=xyz789"),
                // Priority 默认仅 H2_H3，不会出现在 H11；Upgrade 在 H11 允许
                ("Upgrade", "h2c"),
            ]
        );
    }

    #[test]
    fn compile_h2_lowercases_splits_cookies_and_strips_forbidden() {
        let compiled = sample_plan()
            .compile(TargetProto::H2, &sample_context())
            .unwrap();

        let CompiledHeaders::H2 {
            pseudo_order,
            pseudo_headers,
            headers,
        } = compiled
        else {
            panic!("expected H2");
        };

        assert_eq!(
            pseudo_order,
            vec![
                Pseudo::Method,
                Pseudo::Authority,
                Pseudo::Scheme,
                Pseudo::Path,
            ]
        );
        assert_eq!(pseudo_headers.len(), 4);

        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.to_str().unwrap()))
            .collect();

        assert_eq!(
            pairs,
            vec![
                ("content-length", "42"),
                ("sec-ch-ua", "\"Chromium\";v=\"131\""),
                ("user-agent", "Mozilla/5.0"),
                ("authorization", "Bearer token"),
                ("x-trace-id", "t-001"),
                ("content-type", "application/json"),
                ("accept", "*/*"),
                ("accept-encoding", "gzip, deflate, br, zstd"),
                // H2 下 Cookie 按条拆分
                ("cookie", "sid=abc123"),
                ("cookie", "csrf=xyz789"),
                ("priority", "u=1, i"),
                // Host/Connection/Upgrade 均已自动跳过或剔除
            ]
        );
    }

    #[test]
    fn compile_h3_uses_dedicated_pseudo_order_and_wire_pairs() {
        let compiled = sample_plan()
            .compile(TargetProto::H3, &sample_context())
            .unwrap();

        assert_eq!(
            compiled.pseudo_order(),
            &[
                Pseudo::Method,
                Pseudo::Scheme,
                Pseudo::Authority,
                Pseudo::Path,
            ]
        );

        let wire = compiled.to_wire_pairs();
        assert_eq!(wire[0].0.as_ref(), b":method");
        assert_eq!(wire[1].0.as_ref(), b":scheme");
        assert_eq!(wire[2].0.as_ref(), b":authority");
        assert_eq!(wire[3].0.as_ref(), b":path");
        assert_eq!(wire[4].0.as_ref(), b"content-length");
    }

    #[test]
    fn custom_overrides_inner_and_remaining_inner_fills_gaps() {
        let plan = HeaderPlan::builder()
            .slots([
                custom("Content-Type", "application/json; charset=utf-8"),
                inner(InnerHeader::ContentType), // 应被上面的 Custom 抑制，不重复输出
                inner(InnerHeader::RemainingInner),
            ])
            .build();

        let compiled = plan.compile(TargetProto::H2, &sample_context()).unwrap();
        let CompiledHeaders::H2 { headers, .. } = compiled else {
            panic!("expected H2");
        };

        let names: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "content-type",
                "content-length",
                "accept-encoding",
                "cookie",
                "cookie",
                "priority",
            ]
        );
        assert_eq!(
            headers[0].1.to_str().unwrap(),
            "application/json; charset=utf-8"
        );
    }

    #[test]
    fn strict_mode_rejects_missing_required_headers() {
        let plan = HeaderPlan::builder()
            .missing_inner_policy(MissingInnerPolicy::StrictError)
            .slots([custom("User-Agent", "Mozilla/5.0")])
            .build();

        let err = plan
            .compile(TargetProto::H11, &sample_context())
            .unwrap_err();
        assert_eq!(
            err,
            HeaderDslError::MissingRequiredHeader(InnerHeader::Host)
        );
    }

    #[test]
    fn download_compiler_enforces_builtin_overrides_and_preserves_slot_order() {
        let uri: Uri = "https://cdn.example.com:8443/pkg.tar.zst".parse().unwrap();
        let plan = HeaderPlan::builder()
            .pseudo_order([
                Pseudo::Method,
                Pseudo::Path,
                Pseudo::Authority,
                Pseudo::Scheme,
            ])
            .slots([
                inner(InnerHeader::Host),
                custom("Host", "spoof.invalid"),
                custom("X-First", "1"),
                inner(InnerHeader::Range),
                custom("Range", "bytes=0-1"),
                inner(InnerHeader::UserAgent),
                custom("User-Agent", "SpoofUA/0.1"),
                inner(InnerHeader::Cookie),
                custom("Cookie", "spoof=1"),
                inner(InnerHeader::Connection),
                custom("Connection", "close"),
            ])
            .build();

        let req_headers = RequestHeaders::with_range(
            plan,
            Some(HeaderValue::from_static("bytes=4096-8191")),
            None,
        );

        let h11 = compile_download_headers(DownloadCompileInput {
            target: TargetProto::H11,
            url: &uri,
            req_headers: &req_headers,
            jar_cookie: Some(b"sid=a; theme=dark"),
            default_user_agent: Some("ConfiguredUA/2.0"),
            fallback_user_agent: "dtool/test",
        })
        .unwrap();
        let CompiledHeaders::H11 { headers } = h11 else {
            panic!("expected H11");
        };
        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(k, v)| (std::str::from_utf8(k).unwrap(), v.to_str().unwrap()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("Host", "cdn.example.com:8443"),
                ("X-First", "1"),
                ("Range", "bytes=4096-8191"),
                ("User-Agent", "ConfiguredUA/2.0"),
                ("Cookie", "sid=a; theme=dark"),
                ("Connection", "keep-alive"),
            ]
        );

        let h2 = compile_download_headers(DownloadCompileInput {
            target: TargetProto::H2,
            url: &uri,
            req_headers: &req_headers,
            jar_cookie: Some(b"sid=a; theme=dark"),
            default_user_agent: Some("ConfiguredUA/2.0"),
            fallback_user_agent: "dtool/test",
        })
        .unwrap();
        let CompiledHeaders::H2 {
            pseudo_order,
            headers: h2_headers,
            ..
        } = h2
        else {
            panic!("expected H2");
        };
        assert_eq!(
            pseudo_order,
            vec![
                Pseudo::Method,
                Pseudo::Path,
                Pseudo::Authority,
                Pseudo::Scheme,
            ]
        );
        let h2_pairs: Vec<(&str, &str)> = h2_headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.to_str().unwrap()))
            .collect();
        assert_eq!(
            h2_pairs,
            vec![
                ("x-first", "1"),
                ("range", "bytes=4096-8191"),
                ("user-agent", "ConfiguredUA/2.0"),
                ("cookie", "sid=a"),
                ("cookie", "theme=dark"),
            ]
        );
    }

    #[test]
    fn merge_defaults_preserves_client_dsl_and_overrides_same_name() {
        let client_defaults = HeaderPlan::builder()
            .pseudo_order([
                Pseudo::Method,
                Pseudo::Path,
                Pseudo::Scheme,
                Pseudo::Authority,
            ])
            .slots([
                inner(InnerHeader::Host),
                custom("X-Shared", "from-client"),
                custom("X-Client-Only", "yes"),
                inner(InnerHeader::RemainingInner),
            ])
            .build();

        let task_headers = HeaderPlan::from_headers([
            (
                CaseHeaderName::from_static("X-Shared"),
                HeaderValue::from_static("from-task"),
            ),
            (
                CaseHeaderName::from_static("X-Task-Only"),
                HeaderValue::from_static("ok"),
            ),
        ]);

        let merged = task_headers.merge_defaults(&client_defaults);
        assert_eq!(
            merged.h2_pseudo_order(),
            &[
                Pseudo::Method,
                Pseudo::Path,
                Pseudo::Scheme,
                Pseudo::Authority,
            ]
        );
        let customs: Vec<(&str, &str)> = merged
            .iter_custom_headers()
            .map(|(k, v)| (k.raw(), v.to_str().unwrap()))
            .collect();
        assert_eq!(
            customs,
            vec![
                ("X-Client-Only", "yes"),
                ("X-Shared", "from-task"),
                ("X-Task-Only", "ok"),
            ]
        );
    }

    #[test]
    fn case_override_validates_header_name_and_blocks_crlf_injection() {
        use std::borrow::Cow;

        // 1. try_with_h11_case 仅接受同规范名的合法 HeaderName
        assert!(inner(InnerHeader::Host).try_with_h11_case("HOST").is_ok());
        assert!(
            inner(InnerHeader::Host)
                .try_with_h11_case("Host\r\nX-Injected: 1")
                .is_err()
        );
        assert!(
            inner(InnerHeader::Host)
                .try_with_h11_case("X-Other")
                .is_err()
        );
        assert!(
            inner(InnerHeader::RemainingInner)
                .try_with_h11_case("Host")
                .is_err()
        );

        // 2. with_h11_case 遇到非法覆盖时安全忽略，不写入脏字符串
        let safe_slot = inner(InnerHeader::Host).with_h11_case("Host\r\nX-Evil: 1");
        assert!(matches!(
            safe_slot,
            HeaderSlot::Inner {
                case_override: None,
                ..
            }
        ));

        // 3. 即使绕过构造器直接拼出含 CRLF 或异名的 HeaderSlot::Inner，编译期也会安全回退到默认头名
        let tampered_plan = HeaderPlan::builder()
            .slots([
                HeaderSlot::Inner {
                    kind: InnerHeader::Host,
                    case_override: Some(Cow::Borrowed("Host\r\nX-Injected: 1")),
                    proto: Proto::H11,
                },
                HeaderSlot::Inner {
                    kind: InnerHeader::Connection,
                    case_override: Some(Cow::Borrowed("X-Spoof")),
                    proto: Proto::H11,
                },
                inner(InnerHeader::ContentLength).with_h11_case("CONTENT-LENGTH"),
            ])
            .build();
        let compiled = tampered_plan
            .compile(TargetProto::H11, &sample_context())
            .unwrap();
        let CompiledHeaders::H11 { headers } = compiled else {
            panic!("expected H11");
        };
        let names: Vec<&str> = headers
            .iter()
            .map(|(k, _)| std::str::from_utf8(k).unwrap())
            .collect();
        assert_eq!(names, vec!["Host", "Connection", "CONTENT-LENGTH"]);
    }
}
