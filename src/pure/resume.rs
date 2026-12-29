//! 落盘路径解析、`.dtool.part` 命名、断点区间合并与安全断点构造纯函数。

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use http::Uri;

use crate::pure::config::OutputTarget;
use crate::pure::range_table::RangeTable;
use crate::transport::header_praser::PackedTaskMeta;
use crate::transport::prase_headers::infer_filename_from_uri;

/// 构造 `.dtool.part` 临时文件路径（保留完整原文件名，避免丢失 `.tar.gz` 等双扩展名）。
pub fn part_file_path(output: &Path) -> PathBuf {
    let mut os: OsString = output.as_os_str().to_os_string();
    os.push(".dtool.part");
    PathBuf::from(os)
}

/// 根据 [`OutputTarget`]、响应建议文件名与 URL 纯函数推导最终落盘路径。
pub fn resolve_output_path(
    target: &OutputTarget,
    suggested_filename: Option<&str>,
    final_url: &Uri,
    persistent_url: &Uri,
) -> PathBuf {
    match target {
        OutputTarget::File(p) => p.clone(),
        OutputTarget::Dir(dir) => {
            let name = suggested_filename
                .map(ToString::to_string)
                .or_else(|| infer_filename_from_uri(final_url))
                .or_else(|| infer_filename_from_uri(persistent_url))
                .unwrap_or_else(|| "download.bin".to_string());
            dir.join(name)
        }
    }
}

/// 续传场景下本地 `.dtool.part` 与最终目标文件的存在性探测结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeTargetProbe {
    /// `.dtool.part` 临时文件存在（优先在其上续传）
    PartExists,
    /// `.dtool.part` 不存在，但最终目标文件已存在（直接在目标文件上续传且无需重命名）
    OnlyTargetExists,
    /// 两者均不存在
    NeitherExists,
}

/// 工作文件路径解析模式（将“是否启用 `.dtool.part`”与“续传探测结果”合为合法枚举，杜绝非法组合）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkPathMode {
    /// 直接写入最终目标文件路径（无需 `.dtool.part` 临时文件与重命名）
    Direct,
    /// 启用 `.dtool.part` 模式：`None` 为全新下载，`Some(probe)` 为续传探测结果
    PartFile(Option<ResumeTargetProbe>),
}

impl WorkPathMode {
    /// 便捷构造函数：按 `use_part_file` 与可选续传探测结果构造模式。
    #[inline]
    pub const fn new(use_part_file: bool, resume_probe: Option<ResumeTargetProbe>) -> Self {
        if use_part_file {
            Self::PartFile(resume_probe)
        } else {
            Self::Direct
        }
    }
}

/// 根据工作模式推导是否使用独立 `.dtool.part` 临时文件：
/// - 返回 `Some(part_path)` 表示写入该 `.dtool.part` 临时文件并在完成后原子重命名至 `output_path`；
/// - 返回 `None` 表示直接写入 `output_path` 且无需重命名。
pub fn resolve_working_path(output_path: &Path, mode: WorkPathMode) -> Option<PathBuf> {
    match mode {
        WorkPathMode::Direct => None,
        WorkPathMode::PartFile(Some(ResumeTargetProbe::OnlyTargetExists)) => None,
        WorkPathMode::PartFile(
            None | Some(ResumeTargetProbe::PartExists | ResumeTargetProbe::NeitherExists),
        ) => Some(part_file_path(output_path)),
    }
}

/// 从活跃区间表、尚未认领的空闲队列与写盘失败脏区间收集全部未完成半开区间，
/// 按起点升序排列并合并相邻或重叠区间。
pub fn collect_unfinished_ranges(
    ranges: &RangeTable,
    pending: impl IntoIterator<Item = (u64, u64)>,
    dirty: impl IntoIterator<Item = (u64, u64)>,
) -> Vec<(u64, u64)> {
    let mut raw: Vec<(u64, u64)> = ranges
        .iter_ranges()
        .map(|r| (r.process(), r.end()))
        .chain(pending)
        .chain(dirty)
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

/// 校验区间切片是否满足“每个区间非空 (`s < e`)、按起点升序且互不重叠 (`prev.end <= next.start`)”。
#[inline]
pub fn is_sorted_disjoint_ranges(ranges: &[(u64, u64)]) -> bool {
    ranges.iter().all(|&(s, e)| s < e) && ranges.windows(2).all(|w| w[0].1 <= w[1].0)
}

/// 计算断点续传所需的本地文件最小已落盘字节长度，防止文件缺失或被截断时被 `set_len` 静默填零。
///
/// **前置条件**：`unfinished_ranges` 必须满足 [`is_sorted_disjoint_ranges`]（非空、按起点升序且互不重叠）。
pub fn required_resume_file_len(
    downloaded_offset: u64,
    unfinished_ranges: &[(u64, u64)],
    file_size: Option<u64>,
) -> u64 {
    debug_assert!(
        is_sorted_disjoint_ranges(unfinished_ranges),
        "unfinished_ranges 必须按起点升序且无重叠: {unfinished_ranges:?}"
    );
    if unfinished_ranges.is_empty() {
        return downloaded_offset;
    }
    let max_gap_end = unfinished_ranges
        .windows(2)
        .filter(|w| w[0].1 < w[1].0)
        .map(|w| w[1].0)
        .max()
        .unwrap_or(0);
    let tail_has_data = unfinished_ranges
        .last()
        .is_some_and(|&(_, end)| file_size.is_some_and(|fs| end < fs));
    let has_data_after_first_hole = max_gap_end > 0 || tail_has_data;
    if has_data_after_first_hole {
        match file_size {
            Some(fs) => fs.max(downloaded_offset).max(max_gap_end),
            None => max_gap_end.max(downloaded_offset),
        }
    } else {
        unfinished_ranges[0].0.max(downloaded_offset)
    }
}

/// 校验本地文件实际长度是否满足续传最低要求。
#[inline]
pub fn is_local_resume_file_valid(actual_len: Option<u64>, required_len: u64) -> bool {
    actual_len.is_some_and(|len| len >= required_len)
}

/// 根据已知总长度任务失败时的活跃/待领/脏区间快照，纯函数生成安全持久化断点 [`PackedTaskMeta`]。
///
/// 若发生磁盘 I/O 错误但未收集到脏区间，保守回退至 `start_offset.min(file_size)`，绝不虚报 100% 完成。
pub fn build_failure_checkpoint(
    mut base: PackedTaskMeta,
    ranges: &RangeTable,
    pending: impl IntoIterator<Item = (u64, u64)>,
    dirty: impl IntoIterator<Item = (u64, u64)>,
    start_offset: u64,
    file_size: u64,
    is_io_error: bool,
) -> PackedTaskMeta {
    let unfinished = collect_unfinished_ranges(ranges, pending, dirty);
    let safe_prefix = if unfinished.is_empty() && is_io_error {
        start_offset.min(file_size)
    } else {
        unfinished.first().map_or(file_size, |&(s, _)| s)
    };
    base.downloaded_offset = safe_prefix;
    if unfinished.len() > 1
        || unfinished
            .first()
            .is_some_and(|&(_, end)| end < file_size)
    {
        base.unfinished_ranges = unfinished;
    } else {
        base.unfinished_ranges.clear();
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_unfinished_and_compute_required_len() {
        let mut ranges = RangeTable::new();
        let _ = ranges.insert_range(16384, 24576);
        let merged = collect_unfinished_ranges(
            &ranges,
            [(24576, 32768), (49152, 65536)],
            [(8192, 16384), (0, 8192), (32768, 40960)],
        );
        assert_eq!(merged, vec![(0, 40960), (49152, 65536)]);
        assert!(is_sorted_disjoint_ranges(&merged));
        assert!(!is_sorted_disjoint_ranges(&[(4096, 8192), (0, 4096)]));
        assert!(!is_sorted_disjoint_ranges(&[(0, 8192), (4096, 12288)]));
        assert!(!is_sorted_disjoint_ranges(&[(4096, 4096)]));

        assert_eq!(required_resume_file_len(65536, &[], Some(131072)), 65536);
        assert_eq!(
            required_resume_file_len(0, &[(0, 4096)], Some(65536)),
            65536
        );
        assert_eq!(
            required_resume_file_len(32768, &[(32768, 65536)], Some(65536)),
            32768
        );
        // file_size == None 且存在空洞间隙（[4096, 16384) 已落盘）时，至少要求 16384 字节
        assert_eq!(
            required_resume_file_len(0, &[(0, 4096), (16384, 24576)], None),
            16384
        );
        // 相邻空洞间无已落盘数据时，不虚增要求长度
        assert_eq!(
            required_resume_file_len(0, &[(0, 4096), (4096, 8192)], None),
            0
        );
    }

    #[test]
    fn resolve_working_path_respects_part_mode_and_resume_probe() {
        let out = Path::new("/tmp/a.tar.gz");
        let part = part_file_path(out);
        assert_eq!(resolve_working_path(out, WorkPathMode::Direct), None);
        assert_eq!(
            resolve_working_path(out, WorkPathMode::PartFile(None)),
            Some(part.clone())
        );
        assert_eq!(
            resolve_working_path(
                out,
                WorkPathMode::PartFile(Some(ResumeTargetProbe::PartExists))
            ),
            Some(part.clone())
        );
        assert_eq!(
            resolve_working_path(
                out,
                WorkPathMode::PartFile(Some(ResumeTargetProbe::OnlyTargetExists))
            ),
            None
        );
        assert_eq!(
            resolve_working_path(
                out,
                WorkPathMode::PartFile(Some(ResumeTargetProbe::NeitherExists))
            ),
            Some(part)
        );
    }

    #[test]
    fn failure_checkpoint_defends_against_io_error_without_dirty_ranges() {
        let base = PackedTaskMeta::new("http://example.com/a.bin".parse().unwrap());
        let empty = RangeTable::new();
        let cp = build_failure_checkpoint(base, &empty, [], [], 4096, 65536, true);
        assert_eq!(cp.downloaded_offset, 4096);
        assert!(cp.unfinished_ranges.is_empty());
    }
}
