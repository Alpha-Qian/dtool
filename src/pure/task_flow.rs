//! 下载任务生命周期独占状态模型与纯辅助类型。
//!
//! 每个宏观阶段严格独占自身合法数据（消除跨阶段的兄弟 `Option` 字段与 `.expect()`）：
//! - 大载荷阶段均装箱（`Box<...State>`），保持顶层 `TaskState` 栈体积紧凑、按值转移零大块拷贝；
//! - [`OpenedInfo`] 与 [`PrepareState`] 统一用 `output_path` + `part_path: Option<PathBuf>` 消除
//!   `(working_path, need_rename_part)` 不一致的非法组合；
//! - 合并成功路径 `Finalizing` 与失败路径 `Failing` 为统一的 [`ClosingFileState`] + [`CloseThen`]，
//!   并以 [`CompleteMeta`] 消除收尾步骤间的字段重复。

use std::path::{Path, PathBuf};

use crate::download::result::ConnectionMode;
use crate::headers_dsl::HeaderPlan;
use crate::pure::config::OutputTarget;
use crate::pure::effect::{FileId, OpId, StreamId, WriteHandleId};
use crate::pure::error::PureTaskInitedError;
use crate::pure::range_table::RangeKey;
use crate::pure::redirect::RedirectMachine;
use crate::pure::resume::ResumeTargetProbe;
use crate::pure::stream_pump::{StreamPump, UnknownMeta};
use crate::pure::worker::{TaskRangeStore, Worker};
use crate::transport::header_praser::{DefaultHeaderStrategy, PackedTaskMeta};
use crate::transport::interface::HttpVersion;

/// 引擎当前所处宏观阶段的可观测只读标签（便于调试、日志与测试断言）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnginePhase {
    Unvalidated,
    LocalFileCheck,
    Handshaking,
    PreparingFile,
    RunningUnknownLength,
    RunningSingle,
    Sniffing,
    RunningMulti,
    Finalizing,
    Failing,
    Completed,
    Failed,
}

/// 初始未启动载荷（携带仅启动阶段消费一次的 `default_headers`）。
#[derive(Debug, Clone)]
pub struct UnvalidatedState {
    pub packed: PackedTaskMeta,
    pub output: OutputTarget,
    pub default_headers: HeaderPlan,
}

/// 握手前本地续传文件长度预检子步骤。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCheckStep {
    CheckingPartThenTarget { op_id: OpId, target_path: PathBuf },
    CheckingTargetOnly { op_id: OpId, checked_part: bool },
}

/// 握手前本地文件长度预检态载荷。
#[derive(Debug, Clone)]
pub struct LocalCheckState {
    pub packed: PackedTaskMeta,
    pub output: OutputTarget,
    pub required_len: u64,
    pub step: LocalCheckStep,
}

/// 握手前已完成的本地续传文件探测快照（避免握手后对同一 `OutputTarget::File` 路径重复 `StatFile`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalResumeProbe {
    pub target_probe: ResumeTargetProbe,
    pub file_size: Option<u64>,
}

/// 首请求握手（含重定向与校验器重下）态载荷。
#[derive(Debug, Clone)]
pub struct HandshakeState {
    pub packed: PackedTaskMeta,
    pub output: OutputTarget,
    pub force_restart_from_zero: bool,
    pub local_probe: Option<LocalResumeProbe>,
    pub redirect: RedirectMachine,
}

/// 文件准备阶段的新建/续传模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareMode {
    /// 全新下载（允许截断覆盖工作文件）
    Fresh,
    /// 断点续传（打开前需校验本地工作文件长度）
    Resume,
}

impl PrepareMode {
    #[inline]
    pub const fn is_resuming(self) -> bool {
        matches!(self, Self::Resume)
    }
}

/// 文件准备阶段子步骤。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareStep {
    CreatingParentDir {
        op_id: OpId,
    },
    StatPartForResume {
        op_id: OpId,
        part_path: PathBuf,
    },
    StatTargetForResume {
        op_id: OpId,
    },
    OpeningFile {
        op_id: OpId,
    },
    SettingFileLen {
        op_id: OpId,
        file_id: FileId,
        direct_io_enabled: bool,
    },
}

/// 文件准备阶段载荷。
#[derive(Debug, Clone)]
pub struct PrepareState {
    pub strategy: DefaultHeaderStrategy,
    pub http_version: HttpVersion,
    pub body0_stream: StreamId,
    pub body0_conn_close: bool,
    pub output_path: PathBuf,
    /// `Some(part_path)` 表示写入独立 `.dtool.part` 并在完成后原子重命名；`None` 表示直写 `output_path`
    pub part_path: Option<PathBuf>,
    pub mode: PrepareMode,
    /// 若握手前已对同一路径完成有效续传预检，直接复用探测结果省去重复 `StatFile`
    pub prechecked_resume: Option<LocalResumeProbe>,
    pub step: PrepareStep,
}

impl PrepareState {
    /// 当前实际用于打开/写入的工作文件路径。
    #[inline]
    pub fn working_path(&self) -> &Path {
        self.part_path.as_deref().unwrap_or(&self.output_path)
    }
}

/// 文件成功打开后的公共任务元数据（携带 `direct_io_enabled`；以 `part_path: Option<PathBuf>` 消除非法组合）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedInfo {
    pub http_version: HttpVersion,
    pub file_id: FileId,
    pub direct_io_enabled: bool,
    pub output_path: PathBuf,
    /// `Some(part_path)` 表示当前写入 `.dtool.part` 并在完成后原子重命名；`None` 表示直写 `output_path`
    pub part_path: Option<PathBuf>,
    pub start_offset: u64,
}

impl OpenedInfo {
    /// 当前实际写入的工作文件路径。
    #[inline]
    pub fn working_path(&self) -> &Path {
        self.part_path.as_deref().unwrap_or(&self.output_path)
    }

    /// 完成后是否需要原子重命名 `.dtool.part -> output_path`。
    #[inline]
    pub const fn need_rename_part(&self) -> bool {
        self.part_path.is_some()
    }

    /// 失败时若数据仍停留在独立 `.dtool.part` 文件中，返回该工作路径。
    #[inline]
    pub fn failure_working_path(&self) -> Option<PathBuf> {
        self.part_path.clone()
    }
}

/// 未知长度单流的内部子态（流式泵送 vs 等待写入句柄关闭）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownRunSub {
    Streaming(StreamPump<UnknownMeta>),
    ClosingWriter {
        handle_id: WriteHandleId,
        total_written: u64,
        pending_err: Option<crate::pure::error::PureError>,
    },
}

/// 未知长度单流运行态载荷。
#[derive(Debug, Clone)]
pub struct UnknownRunState {
    pub strategy: DefaultHeaderStrategy,
    pub opened: OpenedInfo,
    pub sub: UnknownRunSub,
}

/// 定长单流运行态载荷。
#[derive(Debug, Clone)]
pub struct SingleRunState {
    pub strategy: DefaultHeaderStrategy,
    pub opened: OpenedInfo,
    pub file_size: u64,
    pub store: TaskRangeStore,
    pub worker: Worker,
}

/// 两阶段并发嗅探态载荷。
#[derive(Debug, Clone)]
pub struct SniffState {
    pub strategy: DefaultHeaderStrategy,
    pub opened: OpenedInfo,
    pub file_size: u64,
    pub store: TaskRangeStore,
    pub worker0: Worker,
    pub range_key_0: RangeKey,
    pub planned: Vec<(u64, u64)>,
    pub sniffer: RedirectMachine,
}

/// 多流并发分段运行态载荷（任一工作者失败立即取消兄弟并切入收尾，无死字段 `first_err`）。
#[derive(Debug, Clone)]
pub struct MultiRunState {
    pub strategy: DefaultHeaderStrategy,
    pub opened: OpenedInfo,
    pub file_size: u64,
    pub store: TaskRangeStore,
    pub workers: Vec<Worker>,
}

/// 成功落盘收尾共享元数据（消除 `CloseThen` 与 `ClosingFileStep::Renaming` 的字段重复）。
#[derive(Debug, Clone)]
pub struct CompleteMeta {
    pub strategy: Box<DefaultHeaderStrategy>,
    pub total_bytes: u64,
    pub mode: ConnectionMode,
    pub set_cp_size: bool,
}

/// 关闭文件后的统一后置语义（合并成功落盘、重命名与失败断点收尾）。
#[derive(Debug, Clone)]
pub enum CloseThen {
    /// 无需重命名，文件关闭后直接完成任务
    Complete(CompleteMeta),
    /// 文件关闭后原子重命名 `.dtool.part -> output_path`，再完成任务
    RenameThenComplete(CompleteMeta),
    /// 文件关闭后以已初始化失败（携带断点与路径）结束任务
    Fail(Box<PureTaskInitedError>),
}

/// 统一文件收尾子步骤（可选 `DrainingWriters` -> `SyncFile` -> `CloseFile` -> 可选 `RenameFile`）。
#[derive(Debug, Clone)]
pub enum ClosingFileStep {
    /// 等待全部已中止或关闭中的写入句柄回报 [`crate::pure::effect::WriteEvent::HandleClosed`]，
    /// 确保不再有任何在途写盘批次后再执行 `SyncFile -> CloseFile`
    DrainingWriters {
        pending_handles: Vec<WriteHandleId>,
        then: CloseThen,
    },
    Syncing {
        op_id: OpId,
        then: CloseThen,
    },
    Closing {
        op_id: OpId,
        then: CloseThen,
    },
    Renaming {
        op_id: OpId,
        meta: CompleteMeta,
    },
}

/// 统一落盘收尾态载荷。
#[derive(Debug, Clone)]
pub struct ClosingFileState {
    pub opened: OpenedInfo,
    pub step: ClosingFileStep,
}

impl ClosingFileState {
    /// 映射为宏观只读阶段标签（区分 `Finalizing` 与 `Failing`）。
    #[inline]
    pub const fn engine_phase(&self) -> EnginePhase {
        match &self.step {
            ClosingFileStep::DrainingWriters {
                then: CloseThen::Fail(_),
                ..
            }
            | ClosingFileStep::Syncing {
                then: CloseThen::Fail(_),
                ..
            }
            | ClosingFileStep::Closing {
                then: CloseThen::Fail(_),
                ..
            } => EnginePhase::Failing,
            ClosingFileStep::DrainingWriters { .. }
            | ClosingFileStep::Syncing { .. }
            | ClosingFileStep::Closing { .. }
            | ClosingFileStep::Renaming { .. } => EnginePhase::Finalizing,
        }
    }

    /// 若正处于成功收尾路径，返回最终字节总数以供进度快照展示。
    #[inline]
    pub const fn completing_total_bytes(&self) -> Option<u64> {
        match &self.step {
            ClosingFileStep::DrainingWriters {
                then: CloseThen::Complete(meta) | CloseThen::RenameThenComplete(meta),
                ..
            }
            | ClosingFileStep::Syncing {
                then: CloseThen::Complete(meta) | CloseThen::RenameThenComplete(meta),
                ..
            }
            | ClosingFileStep::Closing {
                then: CloseThen::Complete(meta) | CloseThen::RenameThenComplete(meta),
                ..
            }
            | ClosingFileStep::Renaming { meta, .. } => Some(meta.total_bytes),
            ClosingFileStep::DrainingWriters {
                then: CloseThen::Fail(_),
                ..
            }
            | ClosingFileStep::Syncing {
                then: CloseThen::Fail(_),
                ..
            }
            | ClosingFileStep::Closing {
                then: CloseThen::Fail(_),
                ..
            } => None,
        }
    }
}
