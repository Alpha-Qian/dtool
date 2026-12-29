//! 文件系统效应执行、Direct I/O 句柄打开、`.dtool.part` 原子重命名与 `Slab<Task>` 生命周期托管。

use std::cell::UnsafeCell;
use std::io;
use std::path::{Path, PathBuf};

use compio::fs::{File, OpenOptions};
use http::Uri;
use slab::Slab;

use crate::download::task::{ConnectType, Task};
use crate::pure::effect::{FileId, OpId};
use crate::pure::error::PureIoError;
use crate::utils::type_alias::TaskId;

/// 维护当前下载任务已打开文件的 `FileId <-> TaskId` 映射与 `Slab<Task>` 槽位 RAII 清理。
///
/// 当引擎发出 `FsEffect::CloseFile` 或外部取消任务（Drop）时，同步从 `ClientInner::task_client`
/// 移除对应 `Task`，立即释放 `File` 与 `direct_file` 句柄，确保 Windows 原子重命名前句柄已关闭且
/// `Client::active_task_count()` 准确归零。
pub(super) struct TaskFileTable<'a> {
    tasks: &'a UnsafeCell<Slab<Task>>,
    placeholder_uri: Uri,
    entries: Vec<(FileId, TaskId)>,
    next_file_id: u64,
}

impl<'a> TaskFileTable<'a> {
    pub(super) fn new(tasks: &'a UnsafeCell<Slab<Task>>, placeholder_uri: Uri) -> Self {
        Self {
            tasks,
            placeholder_uri,
            entries: Vec::new(),
            next_file_id: 0,
        }
    }

    /// 将已打开文件（及可选 Direct I/O 句柄）登记进 `ClientInner::task_client` 并分配唯一 [`FileId`]。
    pub(super) fn register(&mut self, file: File, direct_file: Option<File>) -> FileId {
        let task = Task::new(
            0,
            self.placeholder_uri.clone(),
            self.placeholder_uri.clone(),
            None,
            None,
            None,
            None,
            file,
            ConnectType::SingleConnect(0),
        )
        .with_direct_file(direct_file);

        let task_id = {
            // SAFETY: 单线程同步插入任务槽位，块结束立即释放借用。
            unsafe { (&mut *self.tasks.get()).insert(task) }
        };
        self.next_file_id += 1;
        let file_id = FileId(self.next_file_id);
        self.entries.push((file_id, task_id));
        file_id
    }

    /// 根据 [`FileId`] 查询对应的 `Slab<Task>` 索引（供集中写入句柄绑定）。
    #[inline]
    pub(super) fn task_id(&self, file_id: FileId) -> Option<TaskId> {
        self.entries
            .iter()
            .find(|&&(fid, _)| fid == file_id)
            .map(|&(_, tid)| tid)
    }

    /// 同步克隆底层 `compio::fs::File`（廉价引用计数，用于跨 `.await` 执行 `set_len` / `sync_data`）。
    pub(super) fn clone_file(&self, file_id: FileId) -> Option<File> {
        let tid = self.task_id(file_id)?;
        // SAFETY: 单线程同步只读访问 `Slab<Task>` 并立即释放借用。
        let slab = unsafe { &*self.tasks.get() };
        slab.get(tid).map(|t| t.file.clone())
    }

    /// 显式关闭文件：从 `Slab<Task>` 移除条目，立即释放普通与 Direct I/O 文件句柄。
    pub(super) fn close(&mut self, file_id: FileId) {
        if let Some(pos) = self.entries.iter().position(|&(fid, _)| fid == file_id) {
            let (_, tid) = self.entries.swap_remove(pos);
            // SAFETY: 单线程同步移除任务槽位。
            let slab = unsafe { &mut *self.tasks.get() };
            if slab.contains(tid) {
                let _ = slab.remove(tid);
            }
        }
    }
}

impl Drop for TaskFileTable<'_> {
    fn drop(&mut self) {
        // SAFETY: 单线程任务退出或被外部取消时清理所有尚未关闭的任务槽位，杜绝文件句柄与计数泄漏。
        let slab = unsafe { &mut *self.tasks.get() };
        for (_, tid) in self.entries.drain(..) {
            if slab.contains(tid) {
                let _ = slab.remove(tid);
            }
        }
    }
}

/// 需要通过 `compio` 异步执行的文件系统操作请求。
pub(super) enum FsAsyncReq {
    OpenFile {
        op_id: OpId,
        path: PathBuf,
        truncate: bool,
        try_direct_io: bool,
    },
    SetFileLen {
        op_id: OpId,
        file: File,
        len: u64,
    },
    SyncFile {
        op_id: OpId,
        file: File,
    },
}

/// 异步文件系统操作完成结果。
pub(super) enum FsAsyncOutcome {
    Opened {
        op_id: OpId,
        result: Result<(File, Option<File>), PureIoError>,
    },
    LenSet {
        op_id: OpId,
        result: Result<(), PureIoError>,
    },
    Synced {
        op_id: OpId,
        result: Result<(), PureIoError>,
    },
}

/// 异步执行单次文件打开、预置长度或数据落盘同步操作。
pub(super) async fn run_fs_op(req: FsAsyncReq) -> FsAsyncOutcome {
    match req {
        FsAsyncReq::OpenFile {
            op_id,
            path,
            truncate,
            try_direct_io,
        } => {
            let open_res = if truncate {
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&path)
                    .await
            } else {
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .read(true)
                    .open(&path)
                    .await
            };
            let result = match open_res {
                Ok(file) => {
                    let direct_file = if try_direct_io {
                        open_direct_io_file(&path).await
                    } else {
                        None
                    };
                    Ok((file, direct_file))
                }
                Err(e) => Err(PureIoError::from(e)),
            };
            FsAsyncOutcome::Opened { op_id, result }
        }
        FsAsyncReq::SetFileLen { op_id, file, len } => {
            let result = file.set_len(len).await.map_err(PureIoError::from);
            drop(file);
            FsAsyncOutcome::LenSet { op_id, result }
        }
        FsAsyncReq::SyncFile { op_id, file } => {
            let result = file.sync_data().await.map_err(PureIoError::from);
            drop(file);
            FsAsyncOutcome::Synced { op_id, result }
        }
    }
}

#[cfg(windows)]
fn encode_wide_nul(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "路径包含非法 NUL 字符",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// 将 `.dtool.part` 临时文件原子重命名为最终目标路径（兼容目标已存在的 Windows 场景）。
pub(super) fn rename_part_to_target(part: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
        let src = encode_wide_nul(part)?;
        let dst = encode_wide_nul(target)?;
        // SAFETY: `src` 与 `dst` 均为以 NUL 结尾的合法 UTF-16 路径缓冲区，在调用期间保持存活。
        let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), MOVEFILE_REPLACE_EXISTING) };
        if ok != 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(not(windows))]
    {
        match std::fs::rename(part, target) {
            Ok(()) => Ok(()),
            Err(first_err)
                if first_err.kind() == io::ErrorKind::AlreadyExists && part.exists() =>
            {
                std::fs::remove_file(target)?;
                std::fs::rename(part, target)
            }
            Err(first_err) => Err(first_err),
        }
    }
}

/// 尝试以 Direct I/O 标志打开同路径的辅助写盘句柄（Windows `FILE_FLAG_NO_BUFFERING` / Linux `O_DIRECT`）。
///
/// 仅用于 4096 字节地址、偏移与长度均对齐的内存页块；若当前平台或文件系统不支持则静默返回 `None` 回退普通缓冲写入。
pub(super) async fn open_direct_io_file(path: &Path) -> Option<File> {
    #[cfg(windows)]
    {
        // Win32 `FILE_FLAG_NO_BUFFERING` (0x2000_0000)，与 `compio` 默认 `FILE_FLAG_OVERLAPPED` 自动组合
        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING)
            .open(path)
            .await
            .ok()
    }
    #[cfg(target_os = "linux")]
    {
        #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
        const O_DIRECT: i32 = 0x10000;
        #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
        const O_DIRECT: i32 = 0x4000;
        OpenOptions::new()
            .write(true)
            .custom_flags(O_DIRECT)
            .open(path)
            .await
            .ok()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pure::resume::part_file_path;

    #[test]
    fn rename_part_to_target_atomically_replaces_and_preserves_target_on_error() {
        let unique = format!(
            "dtool_rename_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();

        let target = dir.join("output.bin");
        let part = part_file_path(&target);

        // 1. 目标已存在且 part 存在：原子替换为新内容
        std::fs::write(&target, b"old-data").unwrap();
        std::fs::write(&part, b"new-data").unwrap();
        rename_part_to_target(&part, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new-data");
        assert!(!part.exists());

        // 2. part 缺失但 target 完好：必须返回错误且绝不能误删已有 target
        let err = rename_part_to_target(&part, &target).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(target.exists(), "rename 失败时绝不能误删已有目标文件");
        assert_eq!(std::fs::read(&target).unwrap(), b"new-data");

        // 3. target 是已存在目录：必须返回错误且保留目录与 part
        let target_dir = dir.join("existing_dir");
        std::fs::create_dir_all(&target_dir).unwrap();
        let part_for_dir = part_file_path(&target_dir);
        std::fs::write(&part_for_dir, b"file-data").unwrap();
        assert!(rename_part_to_target(&part_for_dir, &target_dir).is_err());
        assert!(target_dir.is_dir());
        assert!(part_for_dir.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
