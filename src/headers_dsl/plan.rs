//! 可复用的跨协议 Headers 蓝图（[`HeaderPlan`]）与构建器（[`HeaderPlanBuilder`]）。

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;

use http::header::{self, HeaderName, HeaderValue};

use crate::headers_dsl::compiler::compile_plan;
use crate::headers_dsl::context::{CompiledHeaders, RequestContext};
use crate::headers_dsl::error::HeaderDslError;
use crate::headers_dsl::header_name::CaseHeaderName;
use crate::headers_dsl::proto::{Proto, Pseudo, TargetProto, dedup_preserve_order};
use crate::headers_dsl::slot::{GroupSort, HeaderSlot, InnerHeader, MissingInnerPolicy};

/// 默认 H2 / H3 伪头部顺序（Chrome 风格：`m, a, s, p`）。
const DEFAULT_PSEUDO_ORDER: [Pseudo; 4] = [
    Pseudo::Method,
    Pseudo::Authority,
    Pseudo::Scheme,
    Pseudo::Path,
];

/// 可复用的跨协议 Headers 蓝图（可安全用于客户端默认策略、任务配置、重定向重放与断点持久化）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderPlan {
    h2_pseudo: Vec<Pseudo>,
    h3_pseudo: Vec<Pseudo>,
    slots: Vec<HeaderSlot>,
    missing_inner_policy: MissingInnerPolicy,
}

impl Default for HeaderPlan {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl HeaderPlan {
    /// 创建一个新的 [`HeaderPlanBuilder`]。
    pub fn builder() -> HeaderPlanBuilder {
        HeaderPlanBuilder::new()
    }

    /// 从任意 `(CaseHeaderName, HeaderValue)` 迭代器构造默认顺序的 [`HeaderPlan`]。
    pub fn from_headers(
        headers: impl IntoIterator<Item = (CaseHeaderName, HeaderValue)>,
    ) -> Self {
        let slots = headers
            .into_iter()
            .map(|(name, value)| HeaderSlot::Custom {
                name,
                value,
                proto: Proto::ALL,
            })
            .collect();
        Self {
            h2_pseudo: DEFAULT_PSEUDO_ORDER.to_vec(),
            h3_pseudo: DEFAULT_PSEUDO_ORDER.to_vec(),
            slots,
            missing_inner_policy: MissingInnerPolicy::RequiredOnly,
        }
    }

    /// 返回当前蓝图是否为空（无槽位、且伪头部顺序与遗漏策略均为默认值）。
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty() && self.uses_default_layout_meta()
    }

    /// 是否未自定义伪头部顺序和 `MissingInnerPolicy`。
    fn uses_default_layout_meta(&self) -> bool {
        self.h2_pseudo.as_slice() == DEFAULT_PSEUDO_ORDER
            && self.h3_pseudo.as_slice() == DEFAULT_PSEUDO_ORDER
            && self.missing_inner_policy == MissingInnerPolicy::RequiredOnly
    }

    /// 是否包含任何 `Inner` 槽位。
    fn has_inner_slots(&self) -> bool {
        self.slots
            .iter()
            .any(|s| matches!(s, HeaderSlot::Inner { .. }))
    }

    /// 查看 H2 伪头部顺序。
    #[inline]
    pub fn h2_pseudo_order(&self) -> &[Pseudo] {
        &self.h2_pseudo
    }

    /// 查看 H3 伪头部顺序。
    #[inline]
    pub fn h3_pseudo_order(&self) -> &[Pseudo] {
        &self.h3_pseudo
    }

    /// 查看声明的槽位切片。
    #[inline]
    pub fn slots(&self) -> &[HeaderSlot] {
        &self.slots
    }

    /// 查看遗漏内置头策略。
    #[inline]
    pub fn missing_inner_policy(&self) -> MissingInnerPolicy {
        self.missing_inner_policy
    }

    /// 追加单个自定义请求头（全协议生效）。
    pub fn push_header(&mut self, name: impl Into<CaseHeaderName>, value: HeaderValue) {
        self.slots.push(HeaderSlot::Custom {
            name: name.into(),
            value,
            proto: Proto::ALL,
        });
    }

    /// 追加单个 [`HeaderSlot`]。
    pub fn push_slot(&mut self, slot: HeaderSlot) {
        self.slots.push(slot);
    }

    /// 遍历蓝图中所有自定义头（展平 `Custom` 与 `CustomGroup`，按槽位声明顺序）。
    pub fn iter_custom_headers(&self) -> impl Iterator<Item = (&CaseHeaderName, &HeaderValue)> {
        self.slots.iter().flat_map(|slot| match slot {
            HeaderSlot::Custom { name, value, .. } => {
                vec![(name, value)].into_iter()
            }
            HeaderSlot::CustomGroup { headers, .. } => {
                headers.iter().map(|(k, v)| (k, v)).collect::<Vec<_>>().into_iter()
            }
            HeaderSlot::Inner { .. } => Vec::new().into_iter(),
        })
    }

    /// 收集蓝图中所有自定义头的规范小写名集合。
    fn custom_header_names(&self) -> HashSet<HeaderName> {
        let mut set = HashSet::new();
        for slot in &self.slots {
            match slot {
                HeaderSlot::Custom { name, .. } => {
                    set.insert(name.canonical().clone());
                }
                HeaderSlot::CustomGroup { headers, .. } => {
                    for (name, _) in headers {
                        set.insert(name.canonical().clone());
                    }
                }
                HeaderSlot::Inner { .. } => {}
            }
        }
        set
    }

    /// 将当前任务级蓝图与客户端级默认蓝图合并（同规范名自定义头以任务级 `self` 优先，不重复）。
    ///
    /// - 若任务侧仅为纯自定义头集合（无 `Inner` 槽位且未改写伪头顺序/策略），则完整继承 `defaults` 的
    ///   伪头顺序、策略与 `Inner` 布局，并将任务自定义头合并入其中（覆盖同名默认头）；
    /// - 若任务侧提供了显式 DSL 布局，则保留任务侧的伪头顺序、策略与槽位编排，并补充 `defaults` 中
    ///   未与任务侧重名的自定义头。
    pub fn merge_defaults(&self, defaults: &HeaderPlan) -> HeaderPlan {
        if defaults.is_empty() {
            return self.clone();
        }
        if self.is_empty() {
            return defaults.clone();
        }

        let task_names = self.custom_header_names();

        if !self.has_inner_slots() && self.uses_default_layout_meta() {
            let mut merged_slots = Vec::with_capacity(defaults.slots.len() + self.slots.len());
            let mut inserted_task_slots = false;
            for slot in &defaults.slots {
                if matches!(
                    slot,
                    HeaderSlot::Inner {
                        kind: InnerHeader::RemainingInner,
                        ..
                    }
                ) && !inserted_task_slots
                {
                    merged_slots.extend(self.slots.iter().cloned());
                    inserted_task_slots = true;
                }
                if let Some(filtered) = filter_slot_by_excluded_names(slot, &task_names) {
                    merged_slots.push(filtered);
                }
            }
            if !inserted_task_slots {
                merged_slots.extend(self.slots.iter().cloned());
            }
            HeaderPlan {
                h2_pseudo: defaults.h2_pseudo.clone(),
                h3_pseudo: defaults.h3_pseudo.clone(),
                slots: merged_slots,
                missing_inner_policy: defaults.missing_inner_policy,
            }
        } else {
            let mut extra_default_customs = Vec::new();
            for slot in &defaults.slots {
                if matches!(slot, HeaderSlot::Inner { .. }) {
                    continue;
                }
                if let Some(filtered) = filter_slot_by_excluded_names(slot, &task_names) {
                    extra_default_customs.push(filtered);
                }
            }

            let mut merged_slots =
                Vec::with_capacity(self.slots.len() + extra_default_customs.len());
            let mut inserted_defaults = false;
            for slot in &self.slots {
                if matches!(
                    slot,
                    HeaderSlot::Inner {
                        kind: InnerHeader::RemainingInner,
                        ..
                    }
                ) && !inserted_defaults
                {
                    merged_slots.append(&mut extra_default_customs);
                    inserted_defaults = true;
                }
                merged_slots.push(slot.clone());
            }
            if !inserted_defaults {
                merged_slots.extend(extra_default_customs);
            }
            HeaderPlan {
                h2_pseudo: self.h2_pseudo.clone(),
                h3_pseudo: self.h3_pseudo.clone(),
                slots: merged_slots,
                missing_inner_policy: self.missing_inner_policy,
            }
        }
    }

    /// 原地剥离跨域重定向时不得透传给第三方的敏感凭据头（`Authorization` / `Proxy-Authorization` / `Cookie` / `Host`）。
    pub fn strip_cross_origin_sensitive_headers(&mut self) {
        let mut kept = Vec::with_capacity(self.slots.len());
        for slot in self.slots.drain(..) {
            match slot {
                HeaderSlot::Custom { name, value, proto } => {
                    if !is_cross_origin_sensitive(name.canonical()) {
                        kept.push(HeaderSlot::Custom { name, value, proto });
                    }
                }
                HeaderSlot::CustomGroup {
                    mut headers,
                    sort,
                    proto,
                } => {
                    headers.retain(|(name, _)| !is_cross_origin_sensitive(name.canonical()));
                    if !headers.is_empty() {
                        kept.push(HeaderSlot::CustomGroup {
                            headers,
                            sort,
                            proto,
                        });
                    }
                }
                inner @ HeaderSlot::Inner { .. } => kept.push(inner),
            }
        }
        self.slots = kept;
    }

    /// 返回剥离跨域敏感凭据头后的新 [`HeaderPlan`] 副本。
    pub fn without_cross_origin_sensitive_headers(&self) -> Self {
        let mut cloned = self.clone();
        cloned.strip_cross_origin_sensitive_headers();
        cloned
    }

    /// 将声明式蓝图编译为指定协议（H11 / H2 / H3）的最终线序头。
    pub fn compile(
        &self,
        target: TargetProto,
        ctx: &RequestContext,
    ) -> Result<CompiledHeaders, HeaderDslError> {
        compile_plan(self, target, ctx)
    }

    /// 将当前蓝图编码为无外部依赖的可读文本行（供 `.dtool.meta` 断点持久化无损往返）。
    pub(crate) fn write_meta_lines(&self, out: &mut String) {
        if self.h2_pseudo.as_slice() != DEFAULT_PSEUDO_ORDER {
            let list: Vec<&str> = self.h2_pseudo.iter().map(|p| p.token()).collect();
            let _ = writeln!(out, "h2_pseudo={}", list.join(","));
        }
        if self.h3_pseudo != self.h2_pseudo {
            let list: Vec<&str> = self.h3_pseudo.iter().map(|p| p.token()).collect();
            let _ = writeln!(out, "h3_pseudo={}", list.join(","));
        }
        if self.missing_inner_policy != MissingInnerPolicy::RequiredOnly {
            let _ = writeln!(out, "missing_inner={}", self.missing_inner_policy.token());
        }
        for slot in &self.slots {
            match slot {
                HeaderSlot::Custom { name, value, proto } => {
                    let _ = writeln!(
                        out,
                        "slot_custom={}:{}:{}",
                        proto.bits(),
                        hex_encode(name.raw().as_bytes()),
                        hex_encode(value.as_bytes())
                    );
                }
                HeaderSlot::CustomGroup {
                    headers,
                    sort,
                    proto,
                } => {
                    let pairs: Vec<String> = headers
                        .iter()
                        .map(|(k, v)| {
                            format!(
                                "{}:{}",
                                hex_encode(k.raw().as_bytes()),
                                hex_encode(v.as_bytes())
                            )
                        })
                        .collect();
                    let _ = writeln!(
                        out,
                        "slot_group={}:{}:{}",
                        proto.bits(),
                        sort.token(),
                        pairs.join(",")
                    );
                }
                HeaderSlot::Inner {
                    kind,
                    case_override,
                    proto,
                } => {
                    let case_hex = case_override
                        .as_deref()
                        .map(|s| hex_encode(s.as_bytes()))
                        .unwrap_or_default();
                    let _ = writeln!(
                        out,
                        "slot_inner={}:{}:{}",
                        proto.bits(),
                        kind.token(),
                        case_hex
                    );
                }
            }
        }
    }

    /// 从 `.dtool.meta` 文本键值对逐步应用并恢复 [`HeaderPlan`]。
    pub(crate) fn apply_meta_line(
        &mut self,
        key: &str,
        val: &str,
        h3_explicit: &mut bool,
    ) -> Result<bool, String> {
        match key {
            "h2_pseudo" => {
                let mut list = Vec::new();
                if !val.is_empty() {
                    for tok in val.split(',') {
                        let p = Pseudo::from_token(tok)
                            .ok_or_else(|| format!("非法的 h2_pseudo 项: {tok}"))?;
                        list.push(p);
                    }
                }
                self.h2_pseudo = dedup_preserve_order(list);
                if !*h3_explicit {
                    self.h3_pseudo = self.h2_pseudo.clone();
                }
                Ok(true)
            }
            "h3_pseudo" => {
                let mut list = Vec::new();
                if !val.is_empty() {
                    for tok in val.split(',') {
                        let p = Pseudo::from_token(tok)
                            .ok_or_else(|| format!("非法的 h3_pseudo 项: {tok}"))?;
                        list.push(p);
                    }
                }
                self.h3_pseudo = dedup_preserve_order(list);
                *h3_explicit = true;
                Ok(true)
            }
            "missing_inner" => {
                self.missing_inner_policy = MissingInnerPolicy::from_token(val)
                    .ok_or_else(|| format!("非法的 missing_inner 策略: {val}"))?;
                Ok(true)
            }
            "header" => {
                // 向后兼容旧版 `.dtool.meta` 的 `header=<hex_name>:<hex_val>` 格式
                let Some((kh, vh)) = val.split_once(':') else {
                    return Err(format!("header 格式非法: {val}"));
                };
                let kb = hex_decode(kh)?;
                let vb = hex_decode(vh)?;
                let raw_name =
                    String::from_utf8(kb).map_err(|e| format!("HeaderName 非法 UTF-8: {e}"))?;
                let name = CaseHeaderName::try_new(raw_name)
                    .map_err(|e| format!("HeaderName 解析失败: {e}"))?;
                let value = HeaderValue::from_bytes(&vb)
                    .map_err(|e| format!("HeaderValue 解析失败: {e}"))?;
                self.slots.push(HeaderSlot::Custom {
                    name,
                    value,
                    proto: Proto::ALL,
                });
                Ok(true)
            }
            "slot_custom" => {
                let mut parts = val.splitn(3, ':');
                let proto_bits: u8 = parts
                    .next()
                    .ok_or_else(|| format!("slot_custom 缺少 proto: {val}"))?
                    .parse()
                    .map_err(|e| format!("slot_custom proto 解析失败: {e}"))?;
                let kh = parts
                    .next()
                    .ok_or_else(|| format!("slot_custom 缺少 name: {val}"))?;
                let vh = parts
                    .next()
                    .ok_or_else(|| format!("slot_custom 缺少 value: {val}"))?;
                let kb = hex_decode(kh)?;
                let vb = hex_decode(vh)?;
                let raw_name =
                    String::from_utf8(kb).map_err(|e| format!("slot_custom 名称非法 UTF-8: {e}"))?;
                let name = CaseHeaderName::try_new(raw_name)
                    .map_err(|e| format!("slot_custom 名称非法: {e}"))?;
                let value = HeaderValue::from_bytes(&vb)
                    .map_err(|e| format!("slot_custom 值非法: {e}"))?;
                self.slots.push(HeaderSlot::Custom {
                    name,
                    value,
                    proto: Proto::from_bits_truncate(proto_bits),
                });
                Ok(true)
            }
            "slot_group" => {
                let mut parts = val.splitn(3, ':');
                let proto_bits: u8 = parts
                    .next()
                    .ok_or_else(|| format!("slot_group 缺少 proto: {val}"))?
                    .parse()
                    .map_err(|e| format!("slot_group proto 解析失败: {e}"))?;
                let sort_tok = parts
                    .next()
                    .ok_or_else(|| format!("slot_group 缺少 sort: {val}"))?;
                let sort = GroupSort::from_token(sort_tok)
                    .ok_or_else(|| format!("slot_group sort 非法: {sort_tok}"))?;
                let rest = parts.next().unwrap_or("");
                let mut headers = Vec::new();
                if !rest.is_empty() {
                    for pair in rest.split(',') {
                        let Some((kh, vh)) = pair.split_once(':') else {
                            return Err(format!("slot_group 条目格式非法: {pair}"));
                        };
                        let kb = hex_decode(kh)?;
                        let vb = hex_decode(vh)?;
                        let raw_name = String::from_utf8(kb)
                            .map_err(|e| format!("slot_group 名称非法 UTF-8: {e}"))?;
                        let name = CaseHeaderName::try_new(raw_name)
                            .map_err(|e| format!("slot_group 名称非法: {e}"))?;
                        let value = HeaderValue::from_bytes(&vb)
                            .map_err(|e| format!("slot_group 值非法: {e}"))?;
                        headers.push((name, value));
                    }
                }
                self.slots.push(HeaderSlot::CustomGroup {
                    headers,
                    sort,
                    proto: Proto::from_bits_truncate(proto_bits),
                });
                Ok(true)
            }
            "slot_inner" => {
                let mut parts = val.splitn(3, ':');
                let proto_bits: u8 = parts
                    .next()
                    .ok_or_else(|| format!("slot_inner 缺少 proto: {val}"))?
                    .parse()
                    .map_err(|e| format!("slot_inner proto 解析失败: {e}"))?;
                let kind_tok = parts
                    .next()
                    .ok_or_else(|| format!("slot_inner 缺少 kind: {val}"))?;
                let kind = InnerHeader::from_token(kind_tok)
                    .ok_or_else(|| format!("slot_inner kind 非法: {kind_tok}"))?;
                let case_hex = parts.next().unwrap_or("");
                let case_override = if case_hex.is_empty() {
                    None
                } else {
                    let bytes = hex_decode(case_hex)?;
                    let s = String::from_utf8(bytes)
                        .map_err(|e| format!("slot_inner case_override 非法 UTF-8: {e}"))?;
                    kind.validate_h11_case_override(&s)
                        .map_err(|e| format!("slot_inner case_override 非法: {e}"))?;
                    Some(Cow::Owned(s))
                };
                self.slots.push(HeaderSlot::Inner {
                    kind,
                    case_override,
                    proto: Proto::from_bits_truncate(proto_bits),
                });
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

fn is_cross_origin_sensitive(name: &HeaderName) -> bool {
    *name == header::AUTHORIZATION
        || *name == header::PROXY_AUTHORIZATION
        || *name == header::COOKIE
        || *name == header::HOST
}

fn filter_slot_by_excluded_names(
    slot: &HeaderSlot,
    excluded: &HashSet<HeaderName>,
) -> Option<HeaderSlot> {
    match slot {
        HeaderSlot::Custom { name, value, proto } => {
            if excluded.contains(name.canonical()) {
                None
            } else {
                Some(HeaderSlot::Custom {
                    name: name.clone(),
                    value: value.clone(),
                    proto: *proto,
                })
            }
        }
        HeaderSlot::CustomGroup {
            headers,
            sort,
            proto,
        } => {
            let kept: Vec<(CaseHeaderName, HeaderValue)> = headers
                .iter()
                .filter(|(name, _)| !excluded.contains(name.canonical()))
                .cloned()
                .collect();
            if kept.is_empty() {
                None
            } else {
                Some(HeaderSlot::CustomGroup {
                    headers: kept,
                    sort: *sort,
                    proto: *proto,
                })
            }
        }
        HeaderSlot::Inner { .. } => Some(slot.clone()),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(TABLE[(b >> 4) as usize] as char);
        s.push(TABLE[(b & 0x0F) as usize] as char);
    }
    s
}

fn hex_decode(hex: &str) -> Result<Vec<u8>, String> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("十六进制长度必须为偶数".to_string());
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.as_chunks::<2>().0 {
        let hi = from_hex_digit(chunk[0])?;
        let lo = from_hex_digit(chunk[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn from_hex_digit(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("非法十六进制字符: {}", b as char)),
    }
}

impl From<HeaderPlanBuilder> for HeaderPlan {
    fn from(builder: HeaderPlanBuilder) -> Self {
        builder.build()
    }
}

impl From<Vec<(CaseHeaderName, HeaderValue)>> for HeaderPlan {
    fn from(headers: Vec<(CaseHeaderName, HeaderValue)>) -> Self {
        Self::from_headers(headers)
    }
}

impl From<Vec<(HeaderName, HeaderValue)>> for HeaderPlan {
    fn from(headers: Vec<(HeaderName, HeaderValue)>) -> Self {
        Self::from_headers(
            headers
                .into_iter()
                .map(|(k, v)| (CaseHeaderName::from_header_name(k), v)),
        )
    }
}

impl FromIterator<HeaderSlot> for HeaderPlan {
    fn from_iter<T: IntoIterator<Item = HeaderSlot>>(iter: T) -> Self {
        HeaderPlanBuilder::new().slots(iter).build()
    }
}

impl FromIterator<(CaseHeaderName, HeaderValue)> for HeaderPlan {
    fn from_iter<T: IntoIterator<Item = (CaseHeaderName, HeaderValue)>>(iter: T) -> Self {
        Self::from_headers(iter)
    }
}

impl FromIterator<(HeaderName, HeaderValue)> for HeaderPlan {
    fn from_iter<T: IntoIterator<Item = (HeaderName, HeaderValue)>>(iter: T) -> Self {
        Self::from_headers(
            iter.into_iter()
                .map(|(k, v)| (CaseHeaderName::from_header_name(k), v)),
        )
    }
}

/// [`HeaderPlan`] 构建器。
#[derive(Debug, Clone)]
pub struct HeaderPlanBuilder {
    h2_pseudo: Vec<Pseudo>,
    h3_pseudo: Option<Vec<Pseudo>>,
    slots: Vec<HeaderSlot>,
    missing_inner_policy: MissingInnerPolicy,
}

impl Default for HeaderPlanBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl HeaderPlanBuilder {
    pub fn new() -> Self {
        Self {
            h2_pseudo: DEFAULT_PSEUDO_ORDER.to_vec(),
            h3_pseudo: None,
            slots: Vec::new(),
            missing_inner_policy: MissingInnerPolicy::RequiredOnly,
        }
    }

    /// 同时设置 H2 与默认 H3 的伪头部顺序（自动去重保序）。
    pub fn pseudo_order(mut self, order: impl IntoIterator<Item = Pseudo>) -> Self {
        self.h2_pseudo = dedup_preserve_order(order);
        self
    }

    /// 单独覆写 H2 的伪头部顺序。
    pub fn h2_pseudo_order(mut self, order: impl IntoIterator<Item = Pseudo>) -> Self {
        self.h2_pseudo = dedup_preserve_order(order);
        self
    }

    /// 单独覆写 H3 的伪头部顺序（未调用时默认复用 H2 顺序）。
    pub fn h3_pseudo_order(mut self, order: impl IntoIterator<Item = Pseudo>) -> Self {
        self.h3_pseudo = Some(dedup_preserve_order(order));
        self
    }

    /// 批量追加 Header 槽位（接收任意 `IntoIterator`，可直接传数组、Vec 或迭代器）。
    pub fn slots(mut self, slots: impl IntoIterator<Item = HeaderSlot>) -> Self {
        self.slots.extend(slots);
        self
    }

    /// 追加单个 Header 槽位。
    pub fn slot(mut self, slot: HeaderSlot) -> Self {
        self.slots.push(slot);
        self
    }

    /// 设置遗漏内置头的兜底策略。
    pub fn missing_inner_policy(mut self, policy: MissingInnerPolicy) -> Self {
        self.missing_inner_policy = policy;
        self
    }

    /// 完成构建并生成可复用的 [`HeaderPlan`]。
    pub fn build(self) -> HeaderPlan {
        let h3_pseudo = self.h3_pseudo.unwrap_or_else(|| self.h2_pseudo.clone());
        HeaderPlan {
            h2_pseudo: self.h2_pseudo,
            h3_pseudo,
            slots: self.slots,
            missing_inner_policy: self.missing_inner_policy,
        }
    }
}
