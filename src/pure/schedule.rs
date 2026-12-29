//! 4KB（4096 字节）对齐计算与下载分段规划纯函数。
//!
//! 内部区间统一采用半开区间 `[start, end)`，除最后一段末尾等于 `file_size` 外，
//! 所有内部分界偏移严格保证 `boundary % 4096 == 0`。

/// 分段与 Direct I/O 边界对齐粒度（4KB）。
pub const ALIGN: u64 = 4096;

/// 将 `usize` 向上对齐至 4KB（4096 字节）整数倍（`0` 保持为 `0`，溢出时饱和至最大 4KB 对齐值）。
#[inline]
pub const fn align_up_4k_usize(n: usize) -> usize {
    let align = ALIGN as usize;
    let rem = n % align;
    if rem == 0 {
        n
    } else {
        match n.checked_add(align - rem) {
            Some(v) => v,
            None => !(align - 1),
        }
    }
}

/// 将 `u64` 向上对齐至 4KB 整数倍（`0` 保持为 `0`，溢出时饱和至最大 4KB 对齐值）。
#[inline]
pub const fn align_up_4k_u64(n: u64) -> u64 {
    let rem = n % ALIGN;
    if rem == 0 {
        n
    } else {
        match n.checked_add(ALIGN - rem) {
            Some(v) => v,
            None => !(ALIGN - 1),
        }
    }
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
        if boundary > cur
            && boundary < end
            && boundary - cur >= min_seg
            && end - boundary >= min_seg
        {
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
///
/// 若 `file_size - cutoff < min_segment_size.max(ALIGN)`，返回 `None`，避免为极小尾段额外建连。
pub fn plan_post_sniff_cutoff(
    p1: u64,
    file_size: u64,
    max_connections: usize,
    min_segment_size: u64,
) -> Option<(u64, Vec<(u64, u64)>)> {
    let cutoff = align_up_4k_u64(p1);
    let min_seg = min_segment_size.max(ALIGN);
    if cutoff >= file_size || file_size - cutoff < min_seg {
        return None;
    }
    let segs = plan_aligned_segments(
        cutoff,
        file_size,
        max_connections.saturating_sub(1).max(1),
        min_seg,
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
        assert_eq!(align_up_4k_usize(0), 0);
        assert_eq!(align_up_4k_usize(1), 4096);
        assert_eq!(align_up_4k_usize(4096), 4096);
        assert_eq!(align_up_4k_usize(4097), 8192);
        assert_eq!(align_up_4k_usize(usize::MAX), !(ALIGN as usize - 1));
        assert_eq!(align_up_4k_usize(usize::MAX) % ALIGN as usize, 0);

        assert_eq!(align_up_4k_u64(0), 0);
        assert_eq!(align_up_4k_u64(1), 4096);
        assert_eq!(align_up_4k_u64(4096), 4096);
        assert_eq!(align_up_4k_u64(4097), 8192);
        assert_eq!(align_up_4k_u64(u64::MAX), !(ALIGN - 1));
        assert_eq!(align_up_4k_u64(u64::MAX) % ALIGN, 0);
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

        // P3-6: 非 4KB 对齐的 start 也必须保证首段及所有分段不小于 min_segment_size
        let segs = plan_aligned_segments(100, 16_384, 4, ALIGN);
        assert_eq!(segs.first().unwrap().0, 100);
        assert_eq!(segs.last().unwrap().1, 16_384);
        assert!(segs.len() >= 2);
        for &(s, e) in &segs {
            assert!(e - s >= ALIGN, "段 [{s}, {e}) 短于 min_segment_size");
        }
        for w in segs.windows(2) {
            assert_eq!(w[0].1, w[1].0);
            assert_eq!(w[0].1 % ALIGN, 0);
        }
    }

    #[test]
    fn post_sniff_cutoff_aligns_and_plans() {
        assert!(plan_post_sniff_cutoff(100_000, 100_000, 4, ALIGN).is_none());
        // P3-6: 剩余尾巴小于 min_segment_size 时返回 None，避免多开连接
        assert!(plan_post_sniff_cutoff(95_000, 100_000, 4, 8192).is_none());
        let (cutoff, segs) = plan_post_sniff_cutoff(4097, 100_000, 4, ALIGN).unwrap();
        assert_eq!(cutoff, 8192);
        assert_eq!(segs.first().unwrap().0, 8192);
        assert_eq!(segs.last().unwrap().1, 100_000);
    }
}
