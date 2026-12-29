//! 落盘文件路径、Direct I/O 与断点续传区间计算工具。

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use compio::fs::{File, OpenOptions};

use crate::download::manager::DownloadTasks;

/// 构造 `.dtool.part` 临时文件路径（保留完整原文件名，避免丢失 `.tar.gz` 等双扩展名）。
pub(crate) fn part_file_path(output: &Path) -> PathBuf {
    let mut os: OsString = output.as_os_str().to_os_string();
    os.push(".dtool.part");
    PathBuf::from(os)
}

#[cfg(windows)]
fn encode_wide_nul(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "路径包含非法 NUL 字符",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// 将 `.dtool.part` 临时文件原子重命名为最终目标路径（兼容目标已存在的 Windows 场景）。
pub(super) fn rename_part_to_target(part: &Path, target: &Path) -> std::io::Result<()> {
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
        Err(std::io::Error::last_os_error())
    }
    #[cfg(not(windows))]
    {
        // POSIX `rename(2)` 在目标文件已存在时本身即具备原子替换语义；
        // 仅在极端非标准文件系统返回 `AlreadyExists` 且源文件确实存在时才回退清理目标后重试。
        match std::fs::rename(part, target) {
            Ok(()) => Ok(()),
            Err(first_err)
                if first_err.kind() == std::io::ErrorKind::AlreadyExists && part.exists() =>
            {
                std::fs::remove_file(target)?;
                std::fs::rename(part, target)
            }
            Err(first_err) => Err(first_err),
        }
    }
}

/// 从活跃 `DownloadTasks`、尚未认领的空闲区间 `pending` 与写入失败脏区间集合 `dirty`
/// 收集所有未完成半开区间，按起点升序排列并合并相邻/重叠区间。
pub(super) fn collect_unfinished_ranges(
    tasks: &DownloadTasks,
    pending: impl IntoIterator<Item = (u64, u64)>,
    dirty: &[(u64, u64)],
) -> Vec<(u64, u64)> {
    let mut raw: Vec<(u64, u64)> = tasks
        .iter_ranges()
        .map(|r| (r.process(), r.end))
        .chain(pending)
        .chain(dirty.iter().copied())
        .filter(|&(s, e)| s < e)
        .collect();
    if raw.is_empty() {
        return raw;
    }
    raw.sort_unstable_by_key(|&(s, _)| s);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(raw.len());
    for (s, e) in raw {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            if e > last.1 {
                last.1 = e;
            }
        } else {
            merged.push((s, e));
        }
    }
    merged
}

/// 计算断点续传所需的本地文件最小已落盘字节长度，防止文件缺失或被截断时被 `set_len` 静默填零。
///
/// 直接委托 [`crate::pure::resume::required_resume_file_len`]，确保新旧引擎对空洞间隙与
/// `file_size == None` 边界判定完全一致。
pub(super) fn required_resume_file_len(
    downloaded_offset: u64,
    unfinished_ranges: &[(u64, u64)],
    file_size: Option<u64>,
) -> u64 {
    crate::pure::resume::required_resume_file_len(downloaded_offset, unfinished_ranges, file_size)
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

    #[test]
    fn collect_unfinished_ranges_merges_dirty_ranges_and_computes_resume_len() {
        let mut tasks = DownloadTasks::new(0);
        // 活跃下载中区间 [16384, 24576)
        let _ = tasks.insert_range(16384, 24576);
        // 未认领空闲区间 [24576, 32768) 与 [49152, 65536)
        let pending = [(24576, 32768), (49152, 65536)];
        // 即使部分分段已 advance 完毕，写盘失败的脏区间与未认领空闲区间都必须保留并正确合并
        let merged = collect_unfinished_ranges(
            &tasks,
            pending,
            &[(8192, 16384), (0, 8192), (32768, 40960)],
        );
        assert_eq!(merged, vec![(0, 40960), (49152, 65536)]);

        // 空活跃表 + 纯脏区间场景同样正确合并
        let empty_tasks = DownloadTasks::new(0);
        let dirty_only = collect_unfinished_ranges(
            &empty_tasks,
            [],
            &[(8192, 16384), (0, 8192), (32768, 40960)],
        );
        assert_eq!(dirty_only, vec![(0, 16384), (32768, 40960)]);

        // 单偏移续传至少要求本地文件长度 >= downloaded_offset
        assert_eq!(required_resume_file_len(65536, &[], Some(131072)), 65536);
        // 存在空洞之后已完成数据（例如空洞在 [0, 4096)，总长 65536）时要求本地文件至少已扩展至 file_size
        assert_eq!(
            required_resume_file_len(0, &[(0, 4096)], Some(65536)),
            65536
        );
        // 仅有尾部未完成区间 [(32768, 65536)] 时要求本地文件至少包含前缀 32768 字节
        assert_eq!(
            required_resume_file_len(32768, &[(32768, 65536)], Some(65536)),
            32768
        );
        // file_size == None 且存在空洞间隙（[4096, 16384) 已落盘）时至少要求 16384 字节
        assert_eq!(
            required_resume_file_len(0, &[(0, 4096), (16384, 24576)], None),
            16384
        );
        // 相邻空洞间无已落盘数据时不虚增要求长度
        assert_eq!(
            required_resume_file_len(0, &[(0, 4096), (4096, 8192)], None),
            0
        );
    }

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
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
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
