//! 创建对齐的分块

use std::iter;

const ALIGN: u64 = 4096;

/// 只保证输出的长度小于等于n
pub fn segment_ends(file_size: u64, n: usize) -> impl Iterator<Item = u64> {
    SegmentEnds { file_size, n: n as u64, i: 0 }
}

// pub fn fuse_4k



 

/// 把 `file_size` 分成 `n` 段,依次返回每段的结束偏移(开区间末尾)。
/// 除最后一段外,结束偏移均为 4K 对齐;最后一段末尾恒为 `file_size`。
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
            return Some(self.file_size); // 最后一段:不要求对齐
        }

        // 理想边界 = file_size * i / n(用 u128 防溢出),再向下对齐到 4K
        let ideal = (self.file_size as u128 * self.i as u128 / self.n as u128) as u64;
        Some(ideal & !(ALIGN - 1))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = (self.n - self.i) as usize;
        (rem, Some(rem))
    }
}
