//! 创建按 4KB（4096 字节）对齐的下载文件分段边界。

/// 分段边界对齐粒度（4KB）
pub const ALIGN: u64 = 4096;

/// 对下载文件进行 4KB 对齐分段，返回每段开区间末尾偏移的迭代器。
///
/// 除最后一段末尾恒等于 `file_size` 外，其余所有边界均向下对齐至 `4096` 的整数倍。
pub fn segment_ends(file_size: u64, n: usize) -> SegmentEnds {
    SegmentEnds {
        file_size,
        n: n as u64,
        i: 0,
    }
}

/// 把 `file_size` 分成 `n` 段，依次返回每段的结束偏移（半开区间末尾）。
/// 除最后一段外，结束偏移均为 4K 对齐；最后一段末尾恒为 `file_size`。
pub struct SegmentEnds {
    file_size: u64,
    n: u64,
    i: u64, // 已返回的段数
}

impl Iterator for SegmentEnds {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        if self.i >= self.n {
            return None;
        }
        self.i += 1;

        if self.i == self.n {
            return Some(self.file_size); // 最后一段：不要求 4KB 对齐
        }

        // 理想边界 = file_size * i / n（使用 u128 防止乘法溢出），再向下对齐到 4K
        let ideal = (self.file_size as u128 * self.i as u128 / self.n as u128) as u64;
        Some(ideal & !(ALIGN - 1))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = (self.n - self.i) as usize;
        (rem, Some(rem))
    }
}

/// 将半开区间 `[start, end)` 规划为最多 `max_segments` 个互不重叠、无空洞的非空子区间。
///
/// 保证：
/// - 每段满足 `s < e`；
/// - 除第 1 段的 `start` 与最后 1 段的 `end` 外，所有内部分界点均严格满足 `boundary % 4096 == 0`；
/// - 仅当区间长度足够支撑 `min_segment_size`（至少 4KB）时才会拆分多段。
pub fn plan_aligned_segments(
    start: u64,
    end: u64,
    max_segments: usize,
    min_segment_size: u64,
) -> Vec<(u64, u64)> {
    if start >= end {
        return Vec::new();
    }
    let total = end - start;
    let min_seg = min_segment_size.max(ALIGN);
    let max_by_size = (total / min_seg).max(1) as usize;
    let count = max_segments.max(1).min(max_by_size);

    if count <= 1 {
        return vec![(start, end)];
    }

    let mut result = Vec::with_capacity(count);
    let mut cur = start;

    for i in 1..count {
        let ideal = start + ((total as u128 * i as u128) / count as u128) as u64;
        let boundary = ideal & !(ALIGN - 1);
        if boundary > cur && boundary < end {
            result.push((cur, boundary));
            cur = boundary;
        }
    }

    if cur < end {
        result.push((cur, end));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_ends_aligns_boundaries_to_4k() {
        let ends: Vec<u64> = segment_ends(100_000, 4).collect();
        assert_eq!(ends.len(), 4);
        for &e in &ends[..3] {
            assert_eq!(e % ALIGN, 0);
        }
        assert_eq!(*ends.last().unwrap(), 100_000);
    }

    #[test]
    fn plan_aligned_segments_covers_all_edge_sizes() {
        for &size in &[0u64, 1, 4095, 4096, 4097, 8192, 100_003, 512 * 1024 + 1337] {
            let segs = plan_aligned_segments(0, size, 8, ALIGN);
            if size == 0 {
                assert!(segs.is_empty());
                continue;
            }
            assert_eq!(segs.first().unwrap().0, 0);
            assert_eq!(segs.last().unwrap().1, size);
            for w in segs.windows(2) {
                assert_eq!(w[0].1, w[1].0);
                assert_eq!(w[0].1 % ALIGN, 0);
            }
            for &(s, e) in &segs {
                assert!(s < e);
            }
        }
    }
}
