//!集中下载区间管理
//!


use std::num::NonZero;

use compio::fs::File;
use slab::Slab;

use std::ops::{Index, IndexMut};

struct DownloadTasks {
    tasks: Slab<SliceRange>,
    file_index: usize,
}

struct SliceRange {
    remain: NonZero<u64>,
    end: u64,
    // handle_index: usize,
}

impl DownloadTasks {
    fn task_ranges(&self) -> &Slab<SliceRange> {
        &self.tasks
    }
    fn task_ranges_mut(&mut self) -> &mut Slab<SliceRange> {
        &mut self.tasks
    }
}

type NeedToWriteLength = u64;

impl SliceRange {
    ///获取进度
    fn process(&self) -> u64 {
        self.end - self.remain.get()
    }

    /// 推进下载进度
    fn push_process(self, length: usize) -> (Option<Self>, NeedToWriteLength) {
        let length = length as u64;
        let Self { remain, end } = self;

        if length >= remain.get() {
            return (None, 0);
        }

        let new_task = Self {
            remain: NonZero::new(remain.get() - length).unwrap(),
            end,
        };

        return (Some(new_task), length);
    }

    ///创建新分段
    fn split_to_remain(&mut self, new_remain: NonZero<u64>) -> Self {
        if new_remain >= self.remain {
            panic!()
        }
        let start = self.process();

        let new_range_remain = self.remain.get() - new_remain;
        let new_range_end = self.end;
        self.remain = new_remain;
        self.end = start + new_remain.get();

        let new_range = Self {
            remain: NonZero::new(new_range_remain).unwrap(),
            end: new_range_end,
        };

        new_range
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
