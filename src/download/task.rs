//! 单任务（`Task`）元数据与两阶段连接嗅探状态机（`Sniffing` -> `MutiConnect` / `SingleConnect`）。

use std::num::NonZero;

use compio::fs::File;
use http::Uri;
use slab::Slab;

/// 单个下载任务的元数据与当前连接模式状态。
#[allow(dead_code)]
pub struct Task {
    pub(crate) user_data: u64,
    /// 原始请求 URL（遇到 301/308 永久重定向时更新）
    pub(crate) raw_url: Uri,
    /// 当前会话最终 URL（包含 302/307 临时重定向）
    pub(crate) final_url: Uri,
    pub(crate) etag: Option<String>,
    pub(crate) last_modified: Option<String>,
    pub(crate) file_size: Option<u64>,
    pub(crate) suggested_filename: Option<String>,
    pub(crate) file: File,
    /// 可选 Direct I/O 写入句柄（Windows `FILE_FLAG_NO_BUFFERING` / Linux `O_DIRECT`），
    /// 仅对 4096 字节地址、偏移与长度均对齐的页块生效；不支持时为 `None` 自动走普通 `file`。
    pub(crate) direct_file: Option<File>,
    /// 连接类型及分段状态机
    pub(crate) connect_info: ConnectType,
}

/// 单连接模式下已下载进度字节数。
pub type Process = u64;

/// 任务连接状态机（保留历史拼写 `MutiConnect`）。
pub enum ConnectType {
    /// 已建立第一个连接并开始流式下载，同时正在嗅探服务器并发分段能力
    Sniffing(Process),
    /// 仅单连接下载（或嗅探被拒绝/失败后平滑回退）
    SingleConnect(Process),
    /// 嗅探成功，进入多连接并发 4KB 对齐分段下载
    MutiConnect {
        total_remain: Option<NonZero<u64>>,
        segments: Slab<Segment>,
    },
}

/// 多连接模式下的单个分段记录。
#[derive(Debug, Clone, Copy)]
pub struct Segment {
    pub remain: NonZero<u64>,
    pub end: u64,
}

#[allow(dead_code)]
impl Task {
    /// 创建处于初始嗅探或单连接状态的任务实例。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        user_data: u64,
        raw_url: Uri,
        final_url: Uri,
        etag: Option<String>,
        last_modified: Option<String>,
        file_size: Option<u64>,
        suggested_filename: Option<String>,
        file: File,
        connect_info: ConnectType,
    ) -> Self {
        Self {
            user_data,
            raw_url,
            final_url,
            etag,
            last_modified,
            file_size,
            suggested_filename,
            file,
            direct_file: None,
            connect_info,
        }
    }

    /// 为任务附加可选 Direct I/O 写入句柄。
    pub(crate) fn with_direct_file(mut self, direct_file: Option<File>) -> Self {
        self.direct_file = direct_file;
        self
    }

    /// 切换状态机至多连接模式（`MutiConnect`）。
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_muti_connect(&mut self, segments: Slab<Segment>) {
        let total: u64 = segments.iter().map(|(_, s)| s.remain.get()).sum();
        self.connect_info = ConnectType::MutiConnect {
            total_remain: NonZero::new(total),
            segments,
        };
    }

    /// 切换状态机至单连接模式（`SingleConnect`），保留当前已下载进度。
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_single_connect(&mut self) -> &mut Process {
        let cur = match &self.connect_info {
            ConnectType::Sniffing(p) | ConnectType::SingleConnect(p) => *p,
            ConnectType::MutiConnect { .. } => 0,
        };
        self.connect_info = ConnectType::SingleConnect(cur);
        match &mut self.connect_info {
            ConnectType::SingleConnect(p) => p,
            _ => unreachable!(),
        }
    }

    /// 查询任务原始/永久 URL。
    pub fn raw_url(&self) -> &Uri {
        &self.raw_url
    }

    /// 查询任务会话最终 URL。
    pub fn final_url(&self) -> &Uri {
        &self.final_url
    }

    /// 查询已知文件大小。
    pub fn file_size(&self) -> Option<u64> {
        self.file_size
    }
}
