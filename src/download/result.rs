//! 下载任务分层结果、完成报告与残余断点错误模型。

use std::path::{Path, PathBuf};

use http::Uri;
use thiserror::Error;

use crate::download::error::DownloadError;
use crate::transport::header_praser::PackedTaskMeta;
use crate::transport::interface::HttpVersion;

/// 任务尚未初始化握手前的结果类型。
pub type TaskCreateResult<T> = Result<T, TaskUninitedError>;

/// 任务已初始化执行阶段的结果类型（出错时携带可恢复的持久化断点）。
pub type TaskResult<T = DownloadReport> = Result<T, TaskInitedError>;

/// 任务尚未完成首包握手与文件准备时产生的错误。
#[derive(Debug, Error)]
#[error(transparent)]
pub struct TaskUninitedError {
    #[from]
    pub source: DownloadError,
}

/// 任务已经完成初始化握手后产生的错误，携带残余持久化断点以便调用方保存与续传。
#[derive(Debug, Error)]
#[error("下载任务在已初始化阶段失败: {source}")]
pub struct TaskInitedError {
    #[source]
    pub source: DownloadError,
    /// 可用于后续断点续传的最小持久化状态
    pub checkpoint: PackedTaskMeta,
    /// 已解析确定的最终目标落盘路径（便于目录输出模式下自动保存 `.dtool.meta` 侧车文件）
    pub output_path: Option<PathBuf>,
    /// 当数据仍停留在独立 `.dtool.part` 临时文件而尚未原子落位至 `output_path` 时为 `Some(part_path)`；
    /// 直接写入 `output_path` 时为 `None`
    pub working_path: Option<PathBuf>,
}

/// 顶层统一任务失败类型，区分初始化前失败与初始化后可恢复失败。
#[derive(Debug, Error)]
pub enum TaskFailure {
    #[error(transparent)]
    Uninited(#[from] TaskUninitedError),
    #[error(transparent)]
    Inited(Box<TaskInitedError>),
}

impl From<TaskInitedError> for TaskFailure {
    fn from(err: TaskInitedError) -> Self {
        Self::Inited(Box::new(err))
    }
}

impl TaskFailure {
    /// 获取底层 [`DownloadError`] 引用。
    pub fn download_error(&self) -> &DownloadError {
        match self {
            Self::Uninited(e) => &e.source,
            Self::Inited(e) => &e.source,
        }
    }

    /// 消费自身取出底层 [`DownloadError`]。
    pub fn into_download_error(self) -> DownloadError {
        match self {
            Self::Uninited(e) => e.source,
            Self::Inited(e) => e.source,
        }
    }

    /// 若任务已初始化，返回残余持久化断点元数据。
    pub fn checkpoint(&self) -> Option<&PackedTaskMeta> {
        match self {
            Self::Uninited(_) => None,
            Self::Inited(e) => Some(&e.checkpoint),
        }
    }

    /// 若任务已初始化并确定了目标输出路径，返回该路径（便于目录输出模式下落盘 `.dtool.meta`）。
    pub fn output_path(&self) -> Option<&Path> {
        match self {
            Self::Uninited(_) => None,
            Self::Inited(e) => e.output_path.as_deref(),
        }
    }

    /// 若任务已初始化且数据仍停留在独立 `.dtool.part` 临时文件中，返回该工作路径。
    pub fn working_path(&self) -> Option<&Path> {
        match self {
            Self::Uninited(_) => None,
            Self::Inited(e) => e.working_path.as_deref(),
        }
    }
}

/// 实际执行的下载连接模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionMode {
    /// 单流下载（或从 Sniffing 平滑回退到单流）
    SingleConnect,
    /// 多流并发分段下载（记录本任务的并发分段流数量；`pure/` 引擎口径为历史峰值并发工作者数，保留历史拼写 `MutiConnect`）
    MutiConnect(usize),
}

/// 单次下载任务完成后的详细报告。
#[derive(Debug, Clone)]
pub struct DownloadReport {
    /// 最终落盘的文件路径
    pub output_path: PathBuf,
    /// 当次会话的最终响应 URL（包含 302/307 临时重定向）
    pub final_url: Uri,
    /// 持久化 URL（包含 301/308 永久重定向更新）
    pub persistent_url: Uri,
    /// 实际使用的 HTTP 协议版本（`HTTP/1.1` / `HTTP/2` / `HTTP/3`）
    pub http_version: HttpVersion,
    /// 本次任务最终文件总字节数
    pub total_bytes: u64,
    /// 实际使用的连接模式
    pub mode: ConnectionMode,
    /// 响应头 `Content-Disposition` 提供的安全建议文件名（若有）
    pub suggested_filename: Option<String>,
    /// 完成后的持久化元数据快照（可用于 ETag/Last-Modified 校验）
    pub checkpoint: PackedTaskMeta,
    /// 若原本请求断点续传但因远端文件变化被重置从 0 重下，则为 `true`
    pub restarted_from_zero: bool,
}
