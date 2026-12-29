//! 带代数校验防 ABA 的纯活跃下载区间表（[`RangeTable`]）。
//!
//! 仅存放已分配给活跃工作状态机、正在下载中的半开区间 `[process(), end)`，
//! 未认领的空闲空洞不进入本表，从而保证 [`RangeTable::try_split_largest_aligned`]
//! 仅对活跃区间执行 4KB 对齐动态二分窃取。

use std::num::NonZeroU64;

use slab::Slab;

use crate::pure::schedule::{ALIGN, align_down_4k_u64};

/// 具备代数校验的区间唯一标识，彻底杜绝槽位移除并立即复用导致的 ABA 误操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RangeKey {
    index: usize,
    generation: u64,
}

impl RangeKey {
    /// 获取底层槽位索引（用于重试退避微抖动种子等确定性计算）。
    #[inline]
    pub const fn index(self) -> usize {
        self.index
    }

    /// 获取该键的代数编号。
    #[inline]
    pub const fn generation(self) -> u64 {
        self.generation
    }
}

/// 单个半开下载区间 `[process(), end)`，以私有非零 `remain` 严格维护 `remain <= end` 不变量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceRange {
    remain: NonZeroU64,
    end: u64,
}

impl SliceRange {
    /// 构造非空半开区间 `[start, end)`；若 `start >= end` 则返回 `None`。
    #[inline]
    pub fn new(start: u64, end: u64) -> Option<Self> {
        let len = end.checked_sub(start)?;
        let remain = NonZeroU64::new(len)?;
        Some(Self { remain, end })
    }

    /// 获取尚未提交的剩余字节数（恒非零）。
    #[inline]
    pub const fn remain(self) -> NonZeroU64 {
        self.remain
    }

    /// 获取该区间的半开终点偏移。
    #[inline]
    pub const fn end(self) -> u64 {
        self.end
    }

    /// 获取当前已推进完成的起始偏移（区间当前起点）。
    #[inline]
    pub const fn process(self) -> u64 {
        self.end - self.remain.get()
    }

    /// 纯函数推进进度，返回 `(剩余区间, 本次合法接受的字节数)`。
    #[inline]
    pub fn advance(self, length: usize) -> (Option<Self>, u64) {
        let len = length as u64;
        match NonZeroU64::new(self.remain.get().saturating_sub(len)) {
            Some(next_remain) => (
                Some(Self {
                    remain: next_remain,
                    end: self.end,
                }),
                len,
            ),
            None => (None, self.remain.get()),
        }
    }

    /// 纯函数拆分：保留前半段 `keep_remain` 字节，返回 `(收缩后的前半段, 拆出的后半段)`。
    pub fn split_keeping(self, keep_remain: NonZeroU64) -> Option<(Self, Self)> {
        if keep_remain >= self.remain {
            return None;
        }
        let start = self.process();
        let stolen_remain = NonZeroU64::new(self.remain.get() - keep_remain.get())?;
        let kept = Self {
            remain: keep_remain,
            end: start + keep_remain.get(),
        };
        let stolen = Self {
            remain: stolen_remain,
            end: self.end,
        };
        Some((kept, stolen))
    }
}

/// 推进活跃区间后的结构化结果（严格区分“正常推进/完成”与“过期/已移除键”）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvanceOutcome {
    /// 键有效且推进完成
    Advanced {
        /// 本次合法接受的字节数（已被截断至区间剩余量）
        accepted: u64,
        /// 该区间是否已全部完成并从表中移除
        finished: bool,
    },
    /// 键已过期（代数不匹配）或对应区间已提前移除
    StaleKey,
}

/// 动态二分窃取成功结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitResult {
    /// 新拆分出后半段区间的带代数校验键
    pub stolen_key: RangeKey,
    /// 拆分点（严格 4KB 对齐）
    pub split_pos: u64,
    /// 后半段末尾偏移
    pub end: u64,
}

/// 单任务活跃下载区间集合。
#[derive(Debug, Default, Clone)]
pub struct RangeTable {
    entries: Slab<(u64, SliceRange)>,
    next_generation: u64,
}

impl RangeTable {
    /// 创建空的活跃区间表。
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn alloc_generation(&mut self) -> u64 {
        let gen_id = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        gen_id
    }

    /// 当前活跃区间数量。
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否没有活跃区间。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 遍历当前全部活跃区间。
    pub fn iter_ranges(&self) -> impl Iterator<Item = SliceRange> + '_ {
        self.entries.iter().map(|(_, (_, r))| *r)
    }

    /// 按带代数校验的 [`RangeKey`] 查询活跃区间。
    #[inline]
    pub fn get(&self, key: RangeKey) -> Option<SliceRange> {
        let &(gen_id, range) = self.entries.get(key.index)?;
        (gen_id == key.generation).then_some(range)
    }

    #[inline]
    fn get_mut(&mut self, key: RangeKey) -> Option<&mut SliceRange> {
        let (gen_id, range) = self.entries.get_mut(key.index)?;
        (*gen_id == key.generation).then_some(range)
    }

    /// 注册一个新的非空半开区间 `[start, end)`，返回带代数校验的 [`RangeKey`]。
    pub fn insert_range(&mut self, start: u64, end: u64) -> Option<RangeKey> {
        let range = SliceRange::new(start, end)?;
        let generation = self.alloc_generation();
        let index = self.entries.insert((generation, range));
        Some(RangeKey { index, generation })
    }

    /// 查询区间当前起点（若已完成移除则返回 `None`）。
    #[inline]
    pub fn current_pos(&self, key: RangeKey) -> Option<u64> {
        self.get(key).map(SliceRange::process)
    }

    /// 查询区间当前剩余字节数（已移除则返回 `0`）。
    #[inline]
    pub fn remaining(&self, key: RangeKey) -> u64 {
        self.get(key).map_or(0, |r| r.remain().get())
    }

    /// 所有活跃区间的总剩余字节数。
    pub fn total_remain(&self) -> u64 {
        self.iter_ranges().map(|r| r.remain().get()).sum()
    }

    /// 单次查表推进区间进度，严格区分有效推进与过期键（[`AdvanceOutcome::StaleKey`]）。
    pub fn advance_range(&mut self, key: RangeKey, length: usize) -> AdvanceOutcome {
        let Some(slot) = self.get_mut(key) else {
            return AdvanceOutcome::StaleKey;
        };
        let (next, accepted) = (*slot).advance(length);
        match next {
            Some(updated) => {
                *slot = updated;
                AdvanceOutcome::Advanced {
                    accepted,
                    finished: false,
                }
            }
            None => {
                self.entries.remove(key.index);
                AdvanceOutcome::Advanced {
                    accepted,
                    finished: true,
                }
            }
        }
    }

    /// 将指定区间的末尾收缩至 `new_end`；若 `new_end <= current_pos` 则立即完成并移除。
    pub fn shrink_end(&mut self, key: RangeKey, new_end: u64) {
        let Some(range) = self.get_mut(key) else {
            return;
        };
        if new_end >= range.end {
            return;
        }
        let cur = range.process();
        match NonZeroU64::new(new_end.saturating_sub(cur)) {
            Some(next_remain) => {
                range.end = new_end;
                range.remain = next_remain;
            }
            None => {
                self.entries.remove(key.index);
            }
        }
    }

    /// 从所有活跃区间中挑选剩余量最大的一个，在 4KB 边界处二分拆分后半段。
    pub fn try_split_largest_aligned(&mut self, min_segment_size: u64) -> Option<SplitResult> {
        let min_seg = min_segment_size.max(ALIGN);
        let (target_idx, range) = self
            .entries
            .iter()
            .filter(|(_, (_, r))| r.remain.get() >= min_seg.saturating_mul(2))
            .max_by_key(|(_, (_, r))| r.remain.get())
            .map(|(idx, (_, r))| (idx, *r))?;

        let cur = range.process();
        let old_end = range.end;
        let mid = cur + range.remain.get() / 2;
        let split_pos = align_down_4k_u64(mid);

        if split_pos <= cur
            || split_pos >= old_end
            || (split_pos - cur) < min_seg
            || (old_end - split_pos) < min_seg
        {
            return None;
        }

        let keep_remain = NonZeroU64::new(split_pos - cur)?;
        let (kept, stolen) = range.split_keeping(keep_remain)?;
        self.entries[target_idx].1 = kept;

        let generation = self.alloc_generation();
        let new_idx = self.entries.insert((generation, stolen));
        Some(SplitResult {
            stolen_key: RangeKey {
                index: new_idx,
                generation,
            },
            split_pos,
            end: old_end,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_table_advance_split_and_aba_protection() {
        let mut table = RangeTable::new();
        let old_key = table.insert_range(0, 131_627).unwrap();
        assert_eq!(
            table.advance_range(old_key, 49_152),
            AdvanceOutcome::Advanced {
                accepted: 49_152,
                finished: false,
            }
        );

        // shrink_end 触发移除后立即插入新区间，复用同一 Slab 索引
        table.shrink_end(old_key, 49_152);
        let new_key = table.insert_range(49_152, 73_728).unwrap();
        assert_eq!(new_key.index(), old_key.index());
        assert_ne!(new_key, old_key);

        // 旧键必须彻底失效，不得误伤新区间，且明确返回 StaleKey 而非冒充已完成
        assert_eq!(table.current_pos(old_key), None);
        assert_eq!(table.remaining(old_key), 0);
        assert_eq!(table.advance_range(old_key, 4096), AdvanceOutcome::StaleKey);

        // 对新区间执行 4KB 对齐二分窃取
        let split = table.try_split_largest_aligned(4096).unwrap();
        assert_eq!(split.split_pos % ALIGN, 0);
        assert_eq!(split.end, 73_728);
        assert_eq!(table.get(new_key).unwrap().end(), split.split_pos);
        assert_eq!(table.current_pos(split.stolen_key), Some(split.split_pos));
    }
}
