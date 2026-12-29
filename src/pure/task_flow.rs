//! 下载任务生命周期状态标签与纯辅助类型。
//!
//! 采用扁平结构体 + 状态枚举标签设计（零 `TaskFlow<S>`、零 `Box<S>`、零 `PhantomData`、
//! 零 `Transitioning` 占位态、零 `unreachable!()`、零 `OpId(0)` 哨兵）。

use std::path::PathBuf;

use crate::download::result::ConnectionMode;
use crate::pure::effect::{ChunkId, FileId, OpId, StreamId, StreamReadMode, TimerId};
use crate::pure::error::{PureError, PureIoError, PureTaskFailure};
use crate::pure::range_table::RangeKey;
use crate::pure::redirect::RedirectMachine;
use crate::transport::header_praser::PackedTaskMeta;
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

/// 握手前本地续传文件长度预检子步骤。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCheckStep {
    CheckingPartThenTarget { op_id: OpId, target_path: PathBuf },
    CheckingSingle { op_id: OpId },
}

/// 文件准备阶段子步骤。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareStep {
    CreatingParentDir { op_id: OpId },
    StatPartForResume { op_id: OpId, part_path: PathBuf },
    StatTargetForResume { op_id: OpId, part_exists: bool },
    OpeningFile { op_id: OpId },
    SettingFileLen { op_id: OpId, file_id: FileId },
}

/// 未知长度流（Chunked / EOF / END_STREAM / FIN）子状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownStreamSubState {
    Reading,
    PushingWrite {
        chunk_id: ChunkId,
        len: usize,
    },
    ClosingWriter {
        pending_err: Option<PureError>,
    },
}

/// 未知长度单流运行态上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownLengthState {
    pub stream_id: StreamId,
    pub mode: StreamReadMode,
    pub handle_id: crate::pure::effect::WriteHandleId,
    pub first_align_remain: usize,
    pub total_written: u64,
    /// 看门狗读超时定时器（流期间单次启动、到期且窗口内有读取活跃时按需续期）
    pub read_timer: Option<TimerId>,
    /// 当前读超时窗口内是否收到过有效数据块
    pub read_activity: bool,
    pub sub: UnknownStreamSubState,
}

/// 成功路径落盘收尾子步骤（严格先 `SyncFile` -> 再 `CloseFile` -> 最后可选 `RenameFile`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalizeStep {
    Syncing { op_id: OpId },
    Closing { op_id: OpId },
    ClosingAfterSyncError { op_id: OpId, io_err: PureIoError },
    Renaming { op_id: OpId },
}

/// 失败路径落盘收尾子步骤（尽力 `SyncFile` -> `CloseFile` -> 产出带断点 `Inited` 失败）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailingStep {
    Syncing { op_id: OpId },
    Closing { op_id: OpId },
}

/// 文件成功打开后的公共任务元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedInfo {
    pub http_version: HttpVersion,
    pub file_id: FileId,
    pub output_path: PathBuf,
    pub working_path: PathBuf,
    pub need_rename_part: bool,
    pub start_offset: u64,
}

/// 下载任务顶层扁平状态枚举。
#[derive(Debug, Clone)]
pub enum TaskPhase {
    /// 初始未校验态
    Unvalidated,
    /// 握手前本地文件长度预检态
    LocalFileCheck {
        required_len: u64,
        step: LocalCheckStep,
    },
    /// 首请求握手（含重定向与校验器重下）
    Handshaking {
        force_restart_from_zero: bool,
        redirect: RedirectMachine,
    },
    /// 握手完成后的目录创建、续传二次防线、打开与预置长度
    PreparingFile {
        http_version: HttpVersion,
        body0_stream: StreamId,
        body0_conn_close: bool,
        output_path: PathBuf,
        working_path: PathBuf,
        need_rename_part: bool,
        is_resuming: bool,
        step: PrepareStep,
    },
    /// 未知长度单流运行态
    RunningUnknownLength(UnknownLengthState),
    /// 定长单流运行态（使用 `workers[0]`）
    RunningSingle {
        file_size: u64,
    },
    /// 两阶段并发嗅探态（`workers[0]` 已开跑，`sniffer` 并发探测 Range 能力）
    Sniffing {
        file_size: u64,
        range_key_0: RangeKey,
        planned: Vec<(u64, u64)>,
        sniffer: RedirectMachine,
    },
    /// 多流并发分段运行态（稠密 `workers` 切片直接按槽位扫描）
    RunningMulti {
        file_size: u64,
        first_err: Option<PureError>,
    },
    /// 成功路径收尾态
    Finalizing {
        total_bytes: u64,
        mode: ConnectionMode,
        set_checkpoint_file_size: bool,
        step: FinalizeStep,
    },
    /// 失败路径收尾态
    Failing {
        error: Option<PureError>,
        checkpoint: Option<PackedTaskMeta>,
        step: FailingStep,
    },
    /// 终态：已完成并落盘
    Completed(crate::download::result::DownloadReport),
    /// 终态：已失败
    Failed(PureTaskFailure),
}
