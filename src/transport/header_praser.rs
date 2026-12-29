//! HTTP 应用层头部策略（[`HeaderStrategy`]）、持久化断点数据（[`PackedTaskMeta`]）与迭代器校验组合子。
//!
//! 遵循 “Let it crash” 持久化原则：
//! - 持久化数据（[`PackedTaskMeta`]）：`raw_url`、`etag`、`last_modified`、`file_size`、`custom_headers`、`downloaded_offset`；
//! - 单次运行态（[`DefaultHeaderStrategy`]）：`final_url`、当前会话连接模式与分段能力，暂停或崩溃恢复时清除并重新握手校验。

use std::fmt::Write as _;
use std::io;
use std::path::Path;

use http::{HeaderValue, Uri};
use httparse::Header;
use thiserror::Error;

use super::prase_headers::ResponseMeta;
use crate::headers_dsl::{HeaderPlan, RequestHeaders};

/// 响应头策略校验与构造错误。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HeaderError {
    #[error("缺少必需的响应头: {0}")]
    NoExist(&'static str),
    #[error("响应头重复出现: {0}")]
    Duplicate(&'static str),
    #[error("非预期的 HTTP 状态码: {0}")]
    UnexpectedStatus(u16),
    #[error("服务器拒绝或不支持 Range 分段请求（状态码 {0}）")]
    RangeRejected(u16),
    #[error("ETag 或 Last-Modified 校验不一致，远端资源可能已变更")]
    ValidatorMismatch,
    #[error("Content-Range 响应与请求区间不匹配: 期望 [{expected_start}, {expected_end_inclusive}]")]
    ContentRangeMismatch {
        expected_start: u64,
        expected_end_inclusive: u64,
    },
    #[error("无效的头部值: {0}")]
    InvalidValue(&'static str),
}

/// 跨会话持久化的任务头部/校验元数据（断点与恢复的唯一事实来源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedTaskMeta {
    /// 原始请求 URL（遇到 301/308 永久重定向时会更新为新永久 URL）
    pub raw_url: Uri,
    /// 服务端返回的 ETag（若存在）
    pub etag: Option<String>,
    /// 服务端返回的 Last-Modified（若存在）
    pub last_modified: Option<String>,
    /// 已知的文件总大小
    pub file_size: Option<u64>,
    /// 用户声明的跨协议自定义请求头蓝图（支持线序控制、伪头顺序、H11 大小写保留与协议过滤）
    pub custom_headers: HeaderPlan,
    /// 断点续传的连续已下载偏移（0 表示全新下载）
    pub downloaded_offset: u64,
    /// 多连接中途失败后尚未完成的离散半开区间列表 `[(start, end), ...]`（升序、互不重叠）；
    /// 为空时表示使用标准的单连续偏移 `downloaded_offset` 续传。
    pub unfinished_ranges: Vec<(u64, u64)>,
}

const META_MAGIC: &str = "DTOOL_META_V1";

impl PackedTaskMeta {
    /// 以目标 URL 创建全新任务的持久化元数据。
    pub fn new(raw_url: Uri) -> Self {
        Self {
            raw_url,
            etag: None,
            last_modified: None,
            file_size: None,
            custom_headers: HeaderPlan::default(),
            downloaded_offset: 0,
            unfinished_ranges: Vec::new(),
        }
    }

    /// 设置自定义请求头蓝图（接受 [`HeaderPlan`]、[`crate::HeaderPlanBuilder`] 或 `(HeaderName/CaseHeaderName, HeaderValue)` 列表）。
    pub fn with_headers(mut self, headers: impl Into<HeaderPlan>) -> Self {
        self.custom_headers = headers.into();
        self
    }

    /// 设置断点续传偏移与已有校验标签。
    pub fn with_resume(
        mut self,
        downloaded_offset: u64,
        etag: Option<String>,
        last_modified: Option<String>,
        file_size: Option<u64>,
    ) -> Self {
        self.downloaded_offset = downloaded_offset;
        self.etag = etag;
        self.last_modified = last_modified;
        self.file_size = file_size;
        self
    }

    /// 设置多连接断点的未完成半开区间列表（自动过滤无效空区间并按起点升序排序）。
    pub fn with_unfinished_ranges(mut self, mut ranges: Vec<(u64, u64)>) -> Self {
        ranges.retain(|&(s, e)| s < e);
        ranges.sort_unstable_by_key(|&(s, _)| s);
        self.unfinished_ranges = ranges;
        self
    }

    /// 序列化为无外部依赖的可读文本格式（所有字节/字符串采用十六进制无损编码）。
    pub fn to_text(&self) -> String {
        let mut out = String::with_capacity(256);
        let _ = writeln!(out, "{META_MAGIC}");
        let _ = writeln!(out, "url={}", hex_encode(self.raw_url.to_string().as_bytes()));
        let _ = writeln!(out, "offset={}", self.downloaded_offset);
        if let Some(sz) = self.file_size {
            let _ = writeln!(out, "size={sz}");
        }
        if let Some(etag) = &self.etag {
            let _ = writeln!(out, "etag={}", hex_encode(etag.as_bytes()));
        }
        if let Some(lm) = &self.last_modified {
            let _ = writeln!(out, "lm={}", hex_encode(lm.as_bytes()));
        }
        self.custom_headers.write_meta_lines(&mut out);
        for &(s, e) in &self.unfinished_ranges {
            if s < e {
                let _ = writeln!(out, "range={s}-{e}");
            }
        }
        out
    }

    /// 从 [`Self::to_text`] 生成的文本格式反序列化持久化元数据。
    pub fn from_text(input: &str) -> Result<Self, String> {
        let mut lines = input.lines();
        let Some(magic) = lines.next() else {
            return Err("断点元数据为空".to_string());
        };
        if magic.trim() != META_MAGIC {
            return Err(format!("不支持的断点元数据版本头: {magic}"));
        }

        let mut raw_url: Option<Uri> = None;
        let mut downloaded_offset: u64 = 0;
        let mut file_size: Option<u64> = None;
        let mut etag: Option<String> = None;
        let mut last_modified: Option<String> = None;
        let mut custom_headers = HeaderPlan::default();
        let mut h3_pseudo_explicit = false;
        let mut unfinished_ranges: Vec<(u64, u64)> = Vec::new();

        for line in lines {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!("非法元数据行: {line}"));
            };
            match k {
                "url" => {
                    let bytes = hex_decode(v)?;
                    let s = String::from_utf8(bytes).map_err(|e| format!("URL 非法 UTF-8: {e}"))?;
                    raw_url = Some(s.parse().map_err(|e| format!("URL 解析失败: {e}"))?);
                }
                "offset" => {
                    downloaded_offset = v.parse().map_err(|e| format!("offset 解析失败: {e}"))?;
                }
                "size" => {
                    file_size = Some(v.parse().map_err(|e| format!("size 解析失败: {e}"))?);
                }
                "etag" => {
                    let bytes = hex_decode(v)?;
                    etag = Some(
                        String::from_utf8(bytes).map_err(|e| format!("etag 非法 UTF-8: {e}"))?,
                    );
                }
                "lm" => {
                    let bytes = hex_decode(v)?;
                    last_modified = Some(
                        String::from_utf8(bytes)
                            .map_err(|e| format!("last_modified 非法 UTF-8: {e}"))?,
                    );
                }
                "range" => {
                    let Some((ss, es)) = v.split_once('-') else {
                        return Err(format!("range 格式非法: {v}"));
                    };
                    let s: u64 = ss.parse().map_err(|e| format!("range start 非法: {e}"))?;
                    let e: u64 = es.parse().map_err(|e| format!("range end 非法: {e}"))?;
                    if s < e {
                        unfinished_ranges.push((s, e));
                    }
                }
                other => {
                    let _ = custom_headers.apply_meta_line(other, v, &mut h3_pseudo_explicit)?;
                }
            }
        }

        let raw_url = raw_url.ok_or_else(|| "断点元数据缺少 url 字段".to_string())?;
        unfinished_ranges.sort_unstable_by_key(|&(s, _)| s);
        Ok(Self {
            raw_url,
            etag,
            last_modified,
            file_size,
            custom_headers,
            downloaded_offset,
            unfinished_ranges,
        })
    }

    /// 将持久化断点元数据原子写入磁盘文件。
    pub fn save_to_path(&self, path: impl AsRef<Path>) -> io::Result<()> {
        std::fs::write(path, self.to_text())
    }

    /// 从磁盘文件读取并反序列化持久化断点元数据。
    pub fn load_from_path(path: impl AsRef<Path>) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::from_text(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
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

/// HTTP 请求头生成与响应头校验策略抽象。
pub trait HeaderStrategy: Sized {
    /// 可跨会话持久化的最小数据包。
    type Packed;
    type Error: std::error::Error + 'static;

    /// 根据持久化状态生成首个连接（全新或续传）的目标 URL 与请求头规格（含 [`HeaderPlan`] 与动态 `Range`/`If-Range`）。
    fn resume_download(packed: &Self::Packed) -> (Uri, RequestHeaders);

    /// 校验首个连接的响应头，完成“握手”并转换为运行态策略对象。
    fn from_full_response_header(
        data: Self::Packed,
        final_url: Uri,
        persistent_url: Uri,
        status: u16,
        headers: &[Header<'_>],
    ) -> Result<Self, Self::Error>;

    /// 为半开区间 `[start, end)` 生成分段请求的 URL 与请求头规格（自动转换为 HTTP 闭区间 `bytes=start-(end-1)`）。
    fn build_part_header(&self, start: u64, end: u64) -> (Uri, RequestHeaders);

    /// 校验分段响应的状态码与响应头（验证 206、Content-Range、ETag、Last-Modified）。
    fn check_part_header(
        &self,
        expect_start: u64,
        expect_end: u64,
        status: u16,
        headers: &[Header<'_>],
    ) -> Result<(), Self::Error>;

    /// 丢弃易失运行态，收敛回可持久化数据（Let it crash）。
    fn into_data(self) -> Self::Packed;
}

/// 默认 HTTP/1.1 分段下载头部策略实现。
#[derive(Debug, Clone)]
pub struct DefaultHeaderStrategy {
    pub(crate) packed: PackedTaskMeta,
    /// 当前会话最终 URL（包含 302/307 临时重定向结果）
    pub(crate) final_url: Uri,
    /// 本次首连接响应体长度（对 206 而言为剩余段长）
    pub(crate) content_length: Option<u64>,
    pub(crate) is_chunked: bool,
    pub(crate) accept_ranges: bool,
    pub(crate) accept_ranges_none: bool,
    /// 首连接服务端是否声明 `Connection: close`
    pub(crate) connection_close: bool,
    pub(crate) suggested_filename: Option<String>,
    /// 本次首连接实际起始文件偏移（若断点续传被服务器回退为 200 或 ETag 失效则为 0）
    pub(crate) effective_start_offset: u64,
    /// 若续传请求因远端变更或不支持 Range 被迫从 0 重下，该标志为 `true`
    pub(crate) restarted_from_zero: bool,
    /// 首连接握手过程是否发生了跨域重定向（用于禁止后续分段 Range 请求透传原站敏感头）
    pub(crate) crossed_origin: bool,
}

impl DefaultHeaderStrategy {
    /// 获取当前会话的最终目标 URL。
    pub fn final_url(&self) -> &Uri {
        &self.final_url
    }

    /// 获取已持久化（含永久重定向更新）的 URL。
    pub fn persistent_url(&self) -> &Uri {
        &self.packed.raw_url
    }

    /// 获取已知文件总大小。
    pub fn file_size(&self) -> Option<u64> {
        self.packed.file_size
    }

    /// 获取本次首连接响应体 `Content-Length`。
    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    /// 是否使用分块传输编码。
    pub fn is_chunked(&self) -> bool {
        self.is_chunked
    }

    /// 是否被服务器显式拒绝分段。
    pub fn explicitly_rejects_range(&self) -> bool {
        self.accept_ranges_none && !self.accept_ranges
    }

    /// 是否收到对端 `Connection: close` 指示。
    pub fn connection_close(&self) -> bool {
        self.connection_close
    }

    /// 建议输出文件名（来自 `Content-Disposition`）。
    pub fn suggested_filename(&self) -> Option<&str> {
        self.suggested_filename.as_deref()
    }

    /// 首连接实际开始写入的文件偏移。
    pub fn effective_start_offset(&self) -> u64 {
        self.effective_start_offset
    }

    /// 是否因资源校验失效或服务器不支持续传而回退到从偏移 0 重新下载。
    pub fn restarted_from_zero(&self) -> bool {
        self.restarted_from_zero
    }

    /// 克隆一份当前持久化快照。
    pub fn snapshot(&self) -> PackedTaskMeta {
        self.packed.clone()
    }

    /// 校验首个连接的响应头并按值构造运行态策略；校验失败时原样归还 `data`，
    /// 避免调用方为 `ValidatorMismatch` 重试而预先 `clone()` [`PackedTaskMeta`]。
    pub fn try_from_full_response_header(
        mut data: PackedTaskMeta,
        final_url: Uri,
        persistent_url: Uri,
        status: u16,
        headers: &[Header<'_>],
    ) -> Result<Self, Box<(PackedTaskMeta, HeaderError)>> {
        let crossed_origin = !super::http_methods::is_same_origin(&data.raw_url, &final_url);
        let persistent_crossed_origin =
            !super::http_methods::is_same_origin(&data.raw_url, &persistent_url);

        let meta = ResponseMeta::from_headers(headers);
        if meta.invalid_content_length {
            return Err(Box::new((
                data,
                HeaderError::InvalidValue("Content-Length 冲突或格式非法"),
            )));
        }

        let resp_etag = meta
            .etag
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(ToString::to_string);
        let resp_lm = meta
            .last_modified
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(ToString::to_string);

        let mut effective_start_offset = 0u64;
        let mut restarted_from_zero = false;
        let file_size: Option<u64>;

        if let Some(&(s0, e0)) = data.unfinished_ranges.first()
            && e0 > s0
        {
            match status {
                206 => {
                    let etag_ok = match (&data.etag, &resp_etag) {
                        (Some(old), Some(new)) => old == new,
                        (Some(_), None) => false,
                        _ => true,
                    };
                    let lm_ok = match (&data.last_modified, &resp_lm) {
                        (Some(old), Some(new)) => old == new,
                        _ => true,
                    };
                    let range_ok = meta
                        .content_range
                        .is_some_and(|cr| cr.start == s0 && cr.end.checked_add(1) == Some(e0));
                    let cl_ok = meta.content_length.is_none_or(|cl| cl == e0 - s0);

                    if !etag_ok
                        || !lm_ok
                        || !range_ok
                        || !cl_ok
                        || meta.transfer_encoding_chunked
                    {
                        return Err(Box::new((data, HeaderError::ValidatorMismatch)));
                    }
                    effective_start_offset = s0;
                    file_size = meta.range_total().or(data.file_size);
                    if file_size.is_none() {
                        return Err(Box::new((data, HeaderError::ValidatorMismatch)));
                    }
                }
                200 => {
                    // 服务端忽略 Range 或 If-Range 失效返回全量 200：清空所有断点区间并从 0 重下
                    restarted_from_zero = true;
                    effective_start_offset = 0;
                    file_size = if meta.transfer_encoding_chunked {
                        None
                    } else {
                        meta.content_length
                    };
                }
                416 => return Err(Box::new((data, HeaderError::ValidatorMismatch))),
                code => return Err(Box::new((data, HeaderError::UnexpectedStatus(code)))),
            }
        } else if data.downloaded_offset > 0 {
            match status {
                206 => {
                    // 校验 ETag / Last-Modified 与 Content-Range 起点
                    let etag_ok = match (&data.etag, &resp_etag) {
                        (Some(old), Some(new)) => old == new,
                        (Some(_), None) => false,
                        _ => true,
                    };
                    let lm_ok = match (&data.last_modified, &resp_lm) {
                        (Some(old), Some(new)) => old == new,
                        _ => true,
                    };
                    let range_ok = meta
                        .content_range
                        .is_some_and(|cr| cr.start == data.downloaded_offset);

                    if !etag_ok || !lm_ok || !range_ok {
                        return Err(Box::new((data, HeaderError::ValidatorMismatch)));
                    }
                    effective_start_offset = data.downloaded_offset;
                    file_size = meta.range_total().or_else(|| {
                        meta.content_length
                            .map(|cl| data.downloaded_offset.saturating_add(cl))
                    });
                }
                200 => {
                    // 服务器忽略 Range 或 If-Range 校验不匹配而返回 200 全量响应：安全重置为从 0 开始
                    restarted_from_zero = true;
                    effective_start_offset = 0;
                    file_size = if meta.transfer_encoding_chunked {
                        None
                    } else {
                        meta.content_length
                    };
                }
                416 => {
                    // 416 Range Not Satisfiable：若 Content-Range: bytes */total 恰好等于本地已下载偏移且 ETag 未变更，
                    // 说明本地文件其实已经 100% 完整下载；否则视为远端文件已缩小/变更，交由外层从 0 重下
                    let etag_ok = match (&data.etag, &resp_etag) {
                        (Some(old), Some(new)) => old == new,
                        _ => true,
                    };
                    if etag_ok && meta.unsatisfied_range_total == Some(data.downloaded_offset) {
                        effective_start_offset = data.downloaded_offset;
                        file_size = Some(data.downloaded_offset);
                    } else {
                        return Err(Box::new((data, HeaderError::ValidatorMismatch)));
                    }
                }
                code => return Err(Box::new((data, HeaderError::UnexpectedStatus(code)))),
            }
        } else {
            if status != 200 {
                return Err(Box::new((data, HeaderError::UnexpectedStatus(status))));
            }
            file_size = if meta.transfer_encoding_chunked {
                None
            } else {
                meta.content_length
            };
        }

        // 所有校验均已通过，按需更新持久化元数据
        if restarted_from_zero {
            data.downloaded_offset = 0;
            data.unfinished_ranges.clear();
        }
        if persistent_crossed_origin {
            // 发生跨域 301/308 永久重定向时，同步从持久化 custom_headers 剥离原站敏感凭据，
            // 防止后续断点续传将原站 Authorization/Cookie 发送给第三方源
            data.custom_headers.strip_cross_origin_sensitive_headers();
        }
        data.raw_url = persistent_url;
        if resp_etag.is_some() {
            data.etag = resp_etag;
        }
        if resp_lm.is_some() {
            data.last_modified = resp_lm;
        }
        data.file_size = file_size;

        Ok(Self {
            packed: data,
            final_url,
            content_length: if meta.transfer_encoding_chunked {
                None
            } else if status == 416 {
                Some(0)
            } else {
                meta.content_length
            },
            is_chunked: meta.transfer_encoding_chunked,
            accept_ranges: meta.accept_ranges,
            accept_ranges_none: meta.accept_ranges_none,
            connection_close: meta.connection_close,
            suggested_filename: meta.file_name,
            effective_start_offset,
            restarted_from_zero,
            crossed_origin,
        })
    }
}

impl HeaderStrategy for DefaultHeaderStrategy {
    type Packed = PackedTaskMeta;
    type Error = HeaderError;

    fn resume_download(packed: &Self::Packed) -> (Uri, RequestHeaders) {
        let range_spec = if let Some(&(s0, e0)) = packed.unfinished_ranges.first()
            && e0 > s0
        {
            Some(format!("bytes={s0}-{}", e0 - 1))
        } else if packed.downloaded_offset > 0 {
            Some(format!("bytes={}-", packed.downloaded_offset))
        } else {
            None
        };

        let mut range = None;
        let mut if_range = None;
        if let Some(spec) = range_spec {
            if let Ok(val) = HeaderValue::from_str(&spec) {
                range = Some(val);
            }
            if let Some(etag) = &packed.etag {
                if let Ok(val) = HeaderValue::from_str(etag) {
                    if_range = Some(val);
                }
            } else if let Some(lm) = &packed.last_modified
                && let Ok(val) = HeaderValue::from_str(lm)
            {
                if_range = Some(val);
            }
        }
        (
            packed.raw_url.clone(),
            RequestHeaders::with_range(packed.custom_headers.clone(), range, if_range),
        )
    }

    fn from_full_response_header(
        data: Self::Packed,
        final_url: Uri,
        persistent_url: Uri,
        status: u16,
        headers: &[Header<'_>],
    ) -> Result<Self, Self::Error> {
        Self::try_from_full_response_header(data, final_url, persistent_url, status, headers)
            .map_err(|boxed| boxed.1)
    }

    fn build_part_header(&self, start: u64, end: u64) -> (Uri, RequestHeaders) {
        debug_assert!(end > start, "分段请求区间必须非空");
        let last_inclusive = end - 1;
        // Range / If-Range 始终由内置分段调度强制覆盖；跨域重定向时额外剥离原站敏感鉴权头
        let plan = if self.crossed_origin {
            self.packed
                .custom_headers
                .without_cross_origin_sensitive_headers()
        } else {
            self.packed.custom_headers.clone()
        };
        let range = HeaderValue::from_str(&format!("bytes={start}-{last_inclusive}")).ok();
        (
            self.final_url.clone(),
            RequestHeaders::with_range(plan, range, None),
        )
    }

    fn check_part_header(
        &self,
        expect_start: u64,
        expect_end: u64,
        status: u16,
        headers: &[Header<'_>],
    ) -> Result<(), Self::Error> {
        if status != 206 {
            return Err(HeaderError::RangeRejected(status));
        }
        let meta = ResponseMeta::from_headers(headers);
        if meta.invalid_content_length {
            return Err(HeaderError::InvalidValue("Content-Length 冲突或格式非法"));
        }
        if meta.transfer_encoding_chunked {
            return Err(HeaderError::InvalidValue(
                "206 分段响应不支持 Transfer-Encoding: chunked",
            ));
        }
        let expect_len = expect_end
            .checked_sub(expect_start)
            .filter(|&l| l > 0)
            .ok_or(HeaderError::InvalidValue("empty range"))?;
        if let Some(cl) = meta.content_length
            && cl != expect_len
        {
            return Err(HeaderError::InvalidValue(
                "206 响应 Content-Length 与请求区间长度不一致",
            ));
        }
        let expect_end_inclusive = expect_end
            .checked_sub(1)
            .ok_or(HeaderError::InvalidValue("empty range"))?;

        // 校验 ETag 与 Last-Modified，防止下载过程中远端文件被替换
        if let Some(expected_etag) = &self.packed.etag {
            let actual = meta.etag.and_then(|b| std::str::from_utf8(b).ok());
            if actual != Some(expected_etag.as_str()) {
                return Err(HeaderError::ValidatorMismatch);
            }
        }
        if let Some(expected_lm) = &self.packed.last_modified
            && let Some(actual) = meta.last_modified.and_then(|b| std::str::from_utf8(b).ok())
            && actual != expected_lm.as_str()
        {
            return Err(HeaderError::ValidatorMismatch);
        }

        // 校验 Content-Range 起止与总大小
        let Some(cr) = meta.content_range else {
            return Err(HeaderError::NoExist("Content-Range"));
        };
        if cr.start != expect_start || cr.end != expect_end_inclusive {
            return Err(HeaderError::ContentRangeMismatch {
                expected_start: expect_start,
                expected_end_inclusive: expect_end_inclusive,
            });
        }
        if let (Some(expected_total), Some(actual_total)) = (self.packed.file_size, cr.total)
            && expected_total != actual_total
        {
            return Err(HeaderError::ValidatorMismatch);
        }

        Ok(())
    }

    fn into_data(self) -> Self::Packed {
        self.packed
    }
}

// ───────────────────────── 迭代器校验组合子 ─────────────────────────

impl<'a, I> HeaderIter<'a> for I where I: Iterator<Item = Result<Header<'a>, HeaderError>> {}

/// 面向 `Header<'a>` 迭代器的链式校验扩展 Trait。
pub trait HeaderIter<'a>: CheckExt<Header<'a>, HeaderError> {
    fn exist_and_check(
        self,
        name: &'static str,
        f: impl FnMut(&[u8]) -> Result<(), HeaderError>,
    ) -> impl HeaderIter<'a> {
        self.exist_header_name(name).check_header_value(name, f)
    }

    fn check_header_value(
        self,
        name: &'static str,
        mut f: impl FnMut(&[u8]) -> Result<(), HeaderError>,
    ) -> impl HeaderIter<'a> {
        self.check(move |x| {
            if x.name.eq_ignore_ascii_case(name) {
                f(x.value)
            } else {
                Ok(())
            }
        })
    }

    fn exist_header_name(self, name: &'static str) -> impl HeaderIter<'a> {
        self.exist(
            move |x| x.name.eq_ignore_ascii_case(name),
            move || HeaderError::NoExist(name),
        )
    }

    fn exist_header_once(self, name: &'static str) -> impl HeaderIter<'a> {
        self.exist_once(
            move |x| x.name.eq_ignore_ascii_case(name),
            move || HeaderError::NoExist(name),
            move || HeaderError::Duplicate(name),
        )
    }
}

impl<I, T, E> CheckExt<T, E> for I where I: Iterator<Item = Result<T, E>> {}

/// 通用零分配流式校验迭代器组合子。
pub trait CheckExt<T, E>: Iterator<Item = Result<T, E>> + Sized {
    #[inline]
    fn check<F>(self, mut f: F) -> impl Iterator<Item = Result<T, E>>
    where
        F: FnMut(&T) -> Result<(), E>,
    {
        self.map(move |res| res.and_then(|item| f(&item).map(|()| item)))
    }

    #[inline]
    fn exist<F>(
        self,
        pred: F,
        on_not_contain: impl FnOnce() -> E,
    ) -> MustExist<Self, F, impl FnOnce() -> E>
    where
        F: FnMut(&T) -> bool,
    {
        MustExist {
            inner: self,
            pred,
            on_not_contain: Some(on_not_contain),
            contained: false,
            done: false,
        }
    }

    #[inline]
    fn exist_once<F>(
        self,
        pred: F,
        on_not_contain: impl FnOnce() -> E,
        on_duplicate: impl FnOnce() -> E,
    ) -> MustExistOnce<Self, F, impl FnOnce() -> E, impl FnOnce() -> E>
    where
        F: FnMut(&T) -> bool,
    {
        MustExistOnce {
            inner: self,
            pred,
            on_not_contain: Some(on_not_contain),
            on_duplicate: Some(on_duplicate),
            contained: false,
            done: false,
        }
    }

    fn run(mut self) -> Result<(), E> {
        self.try_for_each(|res| res.map(drop))
    }
}

/// 要求流中至少出现一次满足条件的元素的适配器。
pub struct MustExist<I, F, EFn> {
    inner: I,
    pred: F,
    on_not_contain: Option<EFn>,
    contained: bool,
    done: bool,
}

impl<I, T, E, F, EFn> Iterator for MustExist<I, F, EFn>
where
    I: Iterator<Item = Result<T, E>>,
    F: FnMut(&T) -> bool,
    EFn: FnOnce() -> E,
{
    type Item = Result<T, E>;

    fn size_hint(&self) -> (usize, Option<usize>) {
        let (a, b) = self.inner.size_hint();
        (a, b.map(|x| x + 1))
    }

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.inner.next() {
            Some(Ok(t)) => {
                if (self.pred)(&t) {
                    self.contained = true;
                }
                Some(Ok(t))
            }
            Some(Err(e)) => {
                self.done = true;
                Some(Err(e))
            }
            None => {
                self.done = true;
                if !self.contained {
                    let f = self.on_not_contain.take()?;
                    return Some(Err(f()));
                }
                None
            }
        }
    }
}

/// 要求流中恰好出现一次满足条件的元素的适配器。
pub struct MustExistOnce<I, F, MissingFn, DupFn> {
    inner: I,
    pred: F,
    on_not_contain: Option<MissingFn>,
    on_duplicate: Option<DupFn>,
    contained: bool,
    done: bool,
}

impl<I, T, E, F, MissingFn, DupFn> Iterator for MustExistOnce<I, F, MissingFn, DupFn>
where
    I: Iterator<Item = Result<T, E>>,
    F: FnMut(&T) -> bool,
    MissingFn: FnOnce() -> E,
    DupFn: FnOnce() -> E,
{
    type Item = Result<T, E>;

    fn size_hint(&self) -> (usize, Option<usize>) {
        let (a, b) = self.inner.size_hint();
        (a, b.map(|x| x + 1))
    }

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.inner.next() {
            Some(Ok(t)) => {
                if (self.pred)(&t) {
                    if self.contained {
                        self.done = true;
                        let f = self.on_duplicate.take()?;
                        return Some(Err(f()));
                    }
                    self.contained = true;
                }
                Some(Ok(t))
            }
            Some(Err(e)) => {
                self.done = true;
                Some(Err(e))
            }
            None => {
                self.done = true;
                if !self.contained {
                    let f = self.on_not_contain.take()?;
                    return Some(Err(f()));
                }
                None
            }
        }
    }
}

// ───────────────────────── 宏 ─────────────────────────

/// 便捷构造 `httparse::Header` 迭代器的声明宏。
#[macro_export]
macro_rules! headers {
    ($( $name:expr => $value:expr ),* $(,)?) => {
        [
            $(
                ::httparse::Header {
                    name: $name,
                    value: $value.as_bytes(),
                },
            )*
        ].into_iter()
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_ext_and_header_iter_work() {
        let iter = headers![
            "Content-Type" => "application/octet-stream",
            "Accept-Ranges" => "bytes",
        ]
        .map(Ok::<_, HeaderError>);

        iter.exist_header_once("Accept-Ranges")
            .exist_and_check("Content-Type", |v| {
                if v == b"application/octet-stream" {
                    Ok(())
                } else {
                    Err(HeaderError::InvalidValue("Content-Type"))
                }
            })
            .run()
            .unwrap();

        // 重复头应当报错
        let dup = headers![
            "ETag" => "\"a\"",
            "ETag" => "\"b\"",
        ]
        .map(Ok::<_, HeaderError>);
        assert_eq!(
            dup.exist_header_once("ETag").run(),
            Err(HeaderError::Duplicate("ETag"))
        );
    }

    #[test]
    fn default_header_strategy_validates_part_range_and_etag() {
        let u: Uri = "http://example.com/a.bin".parse().unwrap();
        let packed = PackedTaskMeta::new(u.clone());
        let first_headers = [
            Header {
                name: "Content-Length",
                value: b"8192",
            },
            Header {
                name: "ETag",
                value: b"\"v1\"",
            },
            Header {
                name: "Accept-Ranges",
                value: b"bytes",
            },
        ];

        let strat = DefaultHeaderStrategy::from_full_response_header(
            packed,
            u.clone(),
            u,
            200,
            &first_headers,
        )
        .unwrap();
        assert_eq!(strat.file_size(), Some(8192));

        let (_part_u, req_hdrs) = strat.build_part_header(4096, 8192);
        assert_eq!(
            req_hdrs.range.as_ref().map(|v| v.to_str().unwrap()),
            Some("bytes=4096-8191")
        );

        let ok_part = [
            Header {
                name: "Content-Range",
                value: b"bytes 4096-8191/8192",
            },
            Header {
                name: "ETag",
                value: b"\"v1\"",
            },
        ];
        strat.check_part_header(4096, 8192, 206, &ok_part).unwrap();

        // ETag 变更拒绝
        let bad_etag = [
            Header {
                name: "Content-Range",
                value: b"bytes 4096-8191/8192",
            },
            Header {
                name: "ETag",
                value: b"\"v2\"",
            },
        ];
        assert_eq!(
            strat.check_part_header(4096, 8192, 206, &bad_etag),
            Err(HeaderError::ValidatorMismatch)
        );

        // 206 分段响应携带 Transfer-Encoding: chunked 或 Content-Length 不匹配必须拒绝
        let chunked_part = [
            Header {
                name: "Content-Range",
                value: b"bytes 4096-8191/8192",
            },
            Header {
                name: "ETag",
                value: b"\"v1\"",
            },
            Header {
                name: "Transfer-Encoding",
                value: b"chunked",
            },
        ];
        assert!(matches!(
            strat.check_part_header(4096, 8192, 206, &chunked_part),
            Err(HeaderError::InvalidValue(_))
        ));

        let bad_cl_part = [
            Header {
                name: "Content-Range",
                value: b"bytes 4096-8191/8192",
            },
            Header {
                name: "ETag",
                value: b"\"v1\"",
            },
            Header {
                name: "Content-Length",
                value: b"100",
            },
        ];
        assert!(matches!(
            strat.check_part_header(4096, 8192, 206, &bad_cl_part),
            Err(HeaderError::InvalidValue(_))
        ));

        // 跨域 301/308 永久重定向必须从持久化 custom_headers 剥离敏感凭据
        let orig_u: Uri = "https://origin.example/file.bin".parse().unwrap();
        let third_u: Uri = "https://cdn.other.example/file.bin".parse().unwrap();
        let packed_auth = PackedTaskMeta::new(orig_u).with_headers(vec![
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_static("Bearer secret"),
            ),
            (
                http::header::COOKIE,
                HeaderValue::from_static("sid=1"),
            ),
            (
                http::HeaderName::from_static("x-keep"),
                HeaderValue::from_static("yes"),
            ),
        ]);
        let strat_redir = DefaultHeaderStrategy::from_full_response_header(
            packed_auth,
            third_u.clone(),
            third_u,
            200,
            &first_headers,
        )
        .unwrap();
        let saved = strat_redir.into_data();
        let saved_customs: Vec<&str> = saved
            .custom_headers
            .iter_custom_headers()
            .map(|(k, _)| k.canonical().as_str())
            .collect();
        assert_eq!(saved_customs, vec!["x-keep"]);
    }

    #[test]
    fn packed_task_meta_text_roundtrip_and_416_completed_recognition() {
        use crate::headers_dsl::dsl::{custom, custom_group, inner};
        use crate::headers_dsl::{CaseHeaderName, InnerHeader, MissingInnerPolicy, Proto, Pseudo};

        let u: Uri = "http://example.com/archive.tar.gz?sig=a%20b".parse().unwrap();
        let plan = HeaderPlan::builder()
            .pseudo_order([
                Pseudo::Method,
                Pseudo::Path,
                Pseudo::Authority,
                Pseudo::Scheme,
            ])
            .h3_pseudo_order([
                Pseudo::Method,
                Pseudo::Scheme,
                Pseudo::Authority,
                Pseudo::Path,
            ])
            .missing_inner_policy(MissingInnerPolicy::AppendAll)
            .slots([
                inner(InnerHeader::Host).with_h11_case("HOST"),
                custom("Authorization", "Bearer token-123"),
                custom_group([
                    (
                        CaseHeaderName::from_static("X-B"),
                        HeaderValue::from_static("2"),
                    ),
                    (
                        CaseHeaderName::from_static("X-A"),
                        HeaderValue::from_static("1"),
                    ),
                ])
                .sort_alpha()
                .only(Proto::H11 | Proto::H2),
                inner(InnerHeader::RemainingInner),
            ])
            .build();
        let meta = PackedTaskMeta::new(u.clone())
            .with_headers(plan)
            .with_resume(
                16384,
                Some("\"etag-xyz\"".to_string()),
                Some("Wed, 21 Oct 2015 07:28:00 GMT".to_string()),
                Some(65536),
            )
            .with_unfinished_ranges(vec![(32768, 49152), (16384, 24576)]);

        let encoded = meta.to_text();
        let decoded = PackedTaskMeta::from_text(&encoded).unwrap();
        assert_eq!(decoded, meta);
        assert_eq!(decoded.unfinished_ranges, vec![(16384, 24576), (32768, 49152)]);

        // 416 Content-Range: bytes */65536 识别已完成文件
        let done_cp = PackedTaskMeta::new(u.clone()).with_resume(
            65536,
            Some("\"etag-done\"".to_string()),
            None,
            Some(65536),
        );
        let r416_headers = [
            Header {
                name: "Content-Range",
                value: b"bytes */65536",
            },
            Header {
                name: "ETag",
                value: b"\"etag-done\"",
            },
        ];
        let strat = DefaultHeaderStrategy::from_full_response_header(
            done_cp,
            u.clone(),
            u,
            416,
            &r416_headers,
        )
        .unwrap();
        assert_eq!(strat.effective_start_offset(), 65536);
        assert_eq!(strat.file_size(), Some(65536));
    }

    #[test]
    fn header_strategy_force_overrides_custom_range_and_if_range() {
        use crate::headers_dsl::compiler::{DownloadCompileInput, compile_download_headers};
        use crate::headers_dsl::{CompiledHeaders, TargetProto};

        let u: Uri = "http://example.com/file.bin".parse().unwrap();
        let custom = vec![
            (http::header::RANGE, HeaderValue::from_static("bytes=0-10")),
            (http::header::IF_RANGE, HeaderValue::from_static("\"fake\"")),
            (
                http::HeaderName::from_static("x-keep"),
                HeaderValue::from_static("1"),
            ),
        ];

        // 1. 全新下载：自定义 Range 与 If-Range 编译时必须被强制剥离
        let fresh = PackedTaskMeta::new(u.clone()).with_headers(custom.clone());
        let (_, fresh_req) = DefaultHeaderStrategy::resume_download(&fresh);
        assert!(fresh_req.range.is_none());
        assert!(fresh_req.if_range.is_none());
        let CompiledHeaders::H2 {
            headers: fresh_hdrs,
            ..
        } = compile_download_headers(DownloadCompileInput {
            target: TargetProto::H2,
            url: &u,
            req_headers: &fresh_req,
            jar_cookie: None,
            default_user_agent: None,
            fallback_user_agent: "dtool/test",
        })
        .unwrap()
        else {
            panic!("expected H2");
        };
        assert!(!fresh_hdrs.iter().any(|(k, _)| *k == http::header::RANGE));
        assert!(!fresh_hdrs.iter().any(|(k, _)| *k == http::header::IF_RANGE));
        assert!(fresh_hdrs.iter().any(|(k, v)| k == "x-keep" && v == "1"));

        // 2. 断点续传：仅发送内置 Range 与 If-Range，不得与自定义头重复
        let resumed = PackedTaskMeta::new(u.clone())
            .with_headers(custom)
            .with_resume(4096, Some("\"real-etag\"".to_string()), None, Some(16384));
        let (_, resume_req) = DefaultHeaderStrategy::resume_download(&resumed);
        let CompiledHeaders::H2 {
            headers: resume_hdrs,
            ..
        } = compile_download_headers(DownloadCompileInput {
            target: TargetProto::H2,
            url: &u,
            req_headers: &resume_req,
            jar_cookie: None,
            default_user_agent: None,
            fallback_user_agent: "dtool/test",
        })
        .unwrap()
        else {
            panic!("expected H2");
        };
        let range_vals: Vec<&[u8]> = resume_hdrs
            .iter()
            .filter(|(k, _)| *k == http::header::RANGE)
            .map(|(_, v)| v.as_bytes())
            .collect();
        assert_eq!(range_vals, vec![b"bytes=4096-".as_slice()]);
        let if_range_vals: Vec<&[u8]> = resume_hdrs
            .iter()
            .filter(|(k, _)| *k == http::header::IF_RANGE)
            .map(|(_, v)| v.as_bytes())
            .collect();
        assert_eq!(if_range_vals, vec![b"\"real-etag\"".as_slice()]);

        // 3. 分段请求：仅发送内置分段 Range，剥离自定义 Range 与 If-Range
        let resp_headers = [
            Header {
                name: "Content-Length",
                value: b"16384",
            },
            Header {
                name: "Accept-Ranges",
                value: b"bytes",
            },
            Header {
                name: "ETag",
                value: b"\"real-etag\"",
            },
        ];
        let strat = DefaultHeaderStrategy::from_full_response_header(
            fresh,
            u.clone(),
            u.clone(),
            200,
            &resp_headers,
        )
        .unwrap();
        let (_, part_req) = strat.build_part_header(4096, 8192);
        let CompiledHeaders::H2 {
            headers: part_hdrs,
            ..
        } = compile_download_headers(DownloadCompileInput {
            target: TargetProto::H2,
            url: &u,
            req_headers: &part_req,
            jar_cookie: None,
            default_user_agent: None,
            fallback_user_agent: "dtool/test",
        })
        .unwrap()
        else {
            panic!("expected H2");
        };
        let part_ranges: Vec<&[u8]> = part_hdrs
            .iter()
            .filter(|(k, _)| *k == http::header::RANGE)
            .map(|(_, v)| v.as_bytes())
            .collect();
        assert_eq!(part_ranges, vec![b"bytes=4096-8191".as_slice()]);
        assert!(!part_hdrs.iter().any(|(k, _)| *k == http::header::IF_RANGE));
        assert!(part_hdrs.iter().any(|(k, v)| k == "x-keep" && v == "1"));
    }

    #[test]
    fn from_full_response_header_handles_content_range_u64_max_without_overflow() {
        let u: Uri = "http://example.com/huge.bin".parse().unwrap();
        let packed = PackedTaskMeta::new(u.clone())
            .with_resume(0, None, None, Some(8192))
            .with_unfinished_ranges(vec![(0, 4096)]);
        let overflow_headers = [
            Header {
                name: "Content-Range",
                value: b"bytes 0-18446744073709551615/*",
            },
            Header {
                name: "Content-Length",
                value: b"4096",
            },
        ];
        assert_eq!(
            DefaultHeaderStrategy::from_full_response_header(
                packed,
                u.clone(),
                u,
                206,
                &overflow_headers,
            )
            .unwrap_err(),
            HeaderError::ValidatorMismatch
        );
    }

    #[test]
    fn packed_task_meta_from_text_rejects_malicious_slot_inner_case_override() {
        let url_hex = hex_encode(b"http://example.com/a.bin");
        let crlf_hex = hex_encode(b"Host\r\nX-Injected: 1");
        let meta_crlf = format!(
            "DTOOL_META_V1\nurl={url_hex}\noffset=0\nslot_inner=1:host:{crlf_hex}\n"
        );
        assert!(
            PackedTaskMeta::from_text(&meta_crlf).is_err(),
            "包含 CRLF 的 slot_inner case_override 必须在反序列化阶段拒绝"
        );

        let mismatch_hex = hex_encode(b"X-Other");
        let meta_mismatch = format!(
            "DTOOL_META_V1\nurl={url_hex}\noffset=0\nslot_inner=1:host:{mismatch_hex}\n"
        );
        assert!(
            PackedTaskMeta::from_text(&meta_mismatch).is_err(),
            "与 kind 规范名不匹配的 slot_inner case_override 必须在反序列化阶段拒绝"
        );
    }
}
