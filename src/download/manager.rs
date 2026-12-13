//! 集中下载区间管理：追踪各分段剩余字节量、推进进度并支持 4KB 对齐的动态二分窃取。

use std::num::NonZero;
use std::ops::{Index, IndexMut};

use slab::Slab;

use crate::download::schedule::ALIGN;

/// 同一任务下所有活跃下载区间的集合。
#[derive(Debug, Default)]
#[allow(dead_code)]
pub(crate) struct DownloadTasks {
    tasks: Slab<SliceRange>,
    file_index: usize,
}

/// 单个半开下载区间 `[process(), end)`，以 `remain` 记录尚未提交写入的剩余字节数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SliceRange {
    pub(crate) remain: NonZero<u64>,
    pub(crate) end: u64,
}

pub(crate) type NeedToWriteLength = u64;

#[allow(dead_code)]
impl DownloadTasks {
    /// 创建空的区间集合。
    pub(crate) fn new(file_index: usize) -> Self {
        Self {
            tasks: Slab::new(),
            file_index,
        }
    }

    #[inline]
    pub(crate) fn file_index(&self) -> usize {
        self.file_index
    }

    pub(crate) fn task_ranges(&self) -> &Slab<SliceRange> {
        &self.tasks
    }

    pub(crate) fn task_ranges_mut(&mut self) -> &mut Slab<SliceRange> {
        &mut self.tasks
    }

    /// 注册一个新的非空半开区间 `[start, end)`，返回其在 `Slab` 中的索引。
    pub(crate) fn insert_range(&mut self, start: u64, end: u64) -> Option<usize> {
        let len = end.checked_sub(start)?;
        let remain = NonZero::new(len)?;
        Some(self.tasks.insert(SliceRange { remain, end }))
    }

    /// 查询指定区间当前已完成的起始偏移（若区间已完成移除则返回 `None`）。
    pub(crate) fn current_pos(&self, index: usize) -> Option<u64> {
        self.tasks.get(index).map(SliceRange::process)
    }

    /// 查询指定区间当前剩余字节数（若区间已完成移除则返回 `0`）。
    pub(crate) fn remaining(&self, index: usize) -> u64 {
        self.tasks.get(index).map_or(0, |r| r.remain.get())
    }

    /// 查询所有活跃区间的总剩余字节数。
    pub(crate) fn total_remain(&self) -> u64 {
        self.tasks.iter().map(|(_, r)| r.remain.get()).sum()
    }

    /// 推进指定区间的下载进度，返回 `(实际允许写入的字节数, 该区间是否已完成)`。
    pub(crate) fn advance_range(&mut self, index: usize, length: usize) -> (u64, bool) {
        let Some(&range) = self.tasks.get(index) else {
            return (0, true);
        };
        let (next, accepted) = range.push_process(length);
        match next {
            Some(updated) => {
                self.tasks[index] = updated;
                (accepted, false)
            }
            None => {
                self.tasks.remove(index);
                (accepted, true)
            }
        }
    }

    /// 将指定区间的 `end` 收缩至 `new_end`（用于嗅探成功后切分连接 1 的剩余范围）。
    ///
    /// 若 `new_end <= current_pos`，则直接将原区间标记完成并移除。
    pub(crate) fn shrink_end(&mut self, index: usize, new_end: u64) {
        let Some(range) = self.tasks.get_mut(index) else {
            return;
        };
        if new_end >= range.end {
            return;
        }
        let cur = range.process();
        if new_end <= cur {
            self.tasks.remove(index);
        } else {
            range.end = new_end;
            range.remain = NonZero::new(new_end - cur).expect("new_end > cur");
        }
    }

    /// 在所有活跃区间中挑选剩余量最大的一个，在 4KB 边界处将其二分拆分。
    ///
    /// 若成功，原区间被原地收缩为 `[cur, split_pos)`，新区间 `[split_pos, old_end)` 插入 `Slab`，
    /// 返回 `Some((new_index, split_pos, old_end))`。
    pub(crate) fn try_split_largest_aligned(
        &mut self,
        min_segment_size: u64,
    ) -> Option<(usize, u64, u64)> {
        let min_seg = min_segment_size.max(ALIGN);
        let target_idx = self
            .tasks
            .iter()
            .filter(|(_, r)| r.remain.get() >= min_seg.saturating_mul(2))
            .max_by_key(|(_, r)| r.remain.get())
            .map(|(idx, _)| idx)?;

        let range = self.tasks.get_mut(target_idx)?;
        let cur = range.process();
        let old_end = range.end;
        let mid = ((cur as u128 + old_end as u128) / 2) as u64;
        let split_pos = mid & !(ALIGN - 1);

        if split_pos <= cur
            || split_pos >= old_end
            || (split_pos - cur) < min_seg
            || (old_end - split_pos) < min_seg
        {
            return None;
        }

        let keep_remain = NonZero::new(split_pos - cur)?;
        let stolen = range.split_to_remain(keep_remain);
        let new_idx = self.tasks.insert(stolen);
        Some((new_idx, split_pos, old_end))
    }
}

impl SliceRange {
    /// 获取当前已完成的进度偏移（区间当前起点）。
    #[inline]
    pub(crate) fn process(&self) -> u64 {
        self.end - self.remain.get()
    }

    /// 推进下载进度，返回 `(剩余区间, 本次应落盘的合法字节数)`。
    pub(crate) fn push_process(self, length: usize) -> (Option<Self>, NeedToWriteLength) {
        let length = length as u64;
        let Self { remain, end } = self;

        if length >= remain.get() {
            return (None, remain.get());
        }

        let new_task = Self {
            remain: NonZero::new(remain.get() - length).expect("length < remain"),
            end,
        };

        (Some(new_task), length)
    }

    /// 将自身剩余量收缩为 `new_remain`，并返回拆分出的后半段新区间。
    pub(crate) fn split_to_remain(&mut self, new_remain: NonZero<u64>) -> Self {
        assert!(
            new_remain < self.remain,
            "new_remain ({new_remain}) 必须严格小于当前 remain ({})",
            self.remain
        );
        let start = self.process();
        let new_range_remain = self.remain.get() - new_remain.get();
        let new_range_end = self.end;

        self.remain = new_remain;
        self.end = start + new_remain.get();

        Self {
            remain: NonZero::new(new_range_remain).expect("new_remain < old remain"),
            end: new_range_end,
        }
    }
}

impl Index<usize> for DownloadTasks {
    type Output = SliceRange;

    fn index(&self, index: usize) -> &Self::Output {
        &self.tasks[index]
    }
}

impl IndexMut<usize> for DownloadTasks {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.tasks[index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_range_push_and_aligned_split() {
        let mut tasks = DownloadTasks::new(0);
        let idx0 = tasks.insert_range(0, 32768).unwrap();

        let (accepted, done) = tasks.advance_range(idx0, 4096);
        assert_eq!(accepted, 4096);
        assert!(!done);
        assert_eq!(tasks.current_pos(idx0), Some(4096));

        let (idx1, split_pos, end1) = tasks.try_split_largest_aligned(4096).unwrap();
        assert_eq!(split_pos % ALIGN, 0);
        assert_eq!(end1, 32768);
        assert_eq!(tasks[idx0].end, split_pos);
        assert_eq!(tasks[idx1].process(), split_pos);
        assert_eq!(tasks[idx1].end, 32768);

        // 超出末尾的推进应截断为实际剩余量
        let rem0 = tasks.remaining(idx0);
        let (acc_end, done0) = tasks.advance_range(idx0, rem0 as usize + 500);
        assert_eq!(acc_end, rem0);
        assert!(done0);
        assert_eq!(tasks.remaining(idx0), 0);
    }
}
