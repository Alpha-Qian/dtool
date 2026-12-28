//! 4KB（4096 字节）对齐计算与下载分段规划纯函数。
//!
//! 内部区间统一采用半开区间 `[start, end)`，除最后一段末尾等于 `file_size` 外，
//! 所有内部分界偏移严格保证 `boundary % 4096 == 0`。

/// 分段与 Direct I/O 边界对齐粒度（4KB）。
pub const ALIGN: u64 = 4096;

/// 将 `usize` 向上对齐至 4KB（4096 字节）整数倍（`0` 对齐为 `4096`）。
#[inline]
pub const fn align_up_4k_usize(n: usize) -> usize {
    let align = ALIGN as usize;
    if n == 0 {
        return align;
    }
    let rem = n % align;
    if rem == 0 { n } else { n + (align - rem) }
}

/// 将 `u64` 向上对齐至 4KB 整数倍（`0` 保持为 `0`）。
#[inline]
pub const fn align_up_4k_u64(n: u64) -> u64 {
    n.div_ceil(ALIGN).saturating_mul(ALIGN)
}

/// 将 `u64` 向下对齐至 4KB 整数倍。
#[inline]
pub const fn align_down_4k_u64(n: u64) -> u64 {
    n & !(ALIGN - 1)
}

/// 当起始写入偏移未按 4KB 对齐时，计算首块需要补齐的字节数（不超过 `buf_size`）；
/// 已对齐则返回 `0`。
#[inline]
pub const fn first_align_remain(start_pos: u64, buf_size: usize) -> usize {
    let rem = start_pos % ALIGN;
    if rem == 0 {
        0
    } else {
        let need = (ALIGN - rem) as usize;
        if need < buf_size { need } else { buf_size }
    }
}

/// 对下载文件进行 4KB 对齐分段，返回每段半开区间末尾偏移的迭代器。
///
/// 除最后一段末尾恒等于 `file_size` 外，其余所有边界均向下对齐至 `4096` 的整数倍。
pub fn segment_ends(file_size: u64, n: usize) -> SegmentEnds {
    SegmentEnds {
        file_size,
        n: n as u64,
        i: 0,
    }
}

/// 按 4KB 对齐生成每段结束偏移（半开区间末尾）的纯迭代器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentEnds {
    file_size: u64,
    n: u64,
    i: u64,
}

impl Iterator for SegmentEnds {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        if self.i >= self.n {
            return None;
        }
        self.i += 1;

        if self.i == self.n {
            return Some(self.file_size);
        }

        let ideal = (self.file_size as u128 * self.i as u128 / self.n as u128) as u64;
        Some(align_down_4k_u64(ideal))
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
        let boundary = align_down_4k_u64(ideal);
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

/// 当两阶段嗅探返回时若流 1 进度 `p1` 已经越过原探测起点 `probe_start`，
/// 计算 4KB 向上对齐的收缩截断点 `cutoff` 与剩余分段规划 `(cutoff, remaining_segments)`。
pub fn plan_post_sniff_cutoff(
    p1: u64,
    file_size: u64,
    max_connections: usize,
    min_segment_size: u64,
) -> Option<(u64, Vec<(u64, u64)>)> {
    let cutoff = align_up_4k_u64(p1);
    if cutoff >= file_size {
        return None;
    }
    let segs = plan_aligned_segments(
        cutoff,
        file_size,
        max_connections.saturating_sub(1).max(1),
        min_segment_size,
    );
    if segs.is_empty() {
        None
    } else {
        Some((cutoff, segs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_helpers_cover_boundaries() {
        assert_eq!(align_up_4k_usize(0), 4096);
        assert_eq!(align_up_4k_usize(1), 4096);
        assert_eq!(align_up_4k_usize(4096), 4096);
        assert_eq!(align_up_4k_usize(4097), 8192);

        assert_eq!(align_up_4k_u64(0), 0);
        assert_eq!(align_up_4k_u64(1), 4096);
        assert_eq!(align_up_4k_u64(4096), 4096);
        assert_eq!(align_down_4k_u64(8191), 4096);

        assert_eq!(first_align_remain(0, 65536), 0);
        assert_eq!(first_align_remain(4096, 65536), 0);
        assert_eq!(first_align_remain(100, 65536), 3996);
        assert_eq!(first_align_remain(100, 1024), 1024);
    }

    #[test]
    fn plan_aligned_segments_preserves_invariants() {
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

    #[test]
    fn post_sniff_cutoff_aligns_and_plans() {
        assert!(plan_post_sniff_cutoff(100_000, 100_000, 4, ALIGN).is_none());
        let (cutoff, segs) = plan_post_sniff_cutoff(4097, 100_000, 4, ALIGN).unwrap();
        assert_eq!(cutoff, 8192);
        assert_eq!(segs.first().unwrap().0, 8192);
        assert_eq!(segs.last().unwrap().1, 100_000);
    }
}
