//! 试试将Uri和File放在一起会怎么样，但好像不太好

use std::{cell::UnsafeCell, num::NonZero};

use clap::builder::Str;
use compio::fs::File;
use http::Uri;
use slab::Slab;

type TaskSlab = Slab<Task>;

type FileSlab = Slab<File>;

type TaskId = usize;


struct TaskClient{
    task: TaskSlab,

}

/// Task在TaskSlab中的生命周期由
struct Task {
    raw_url: Uri,
    final_url: Uri,

    etag: Option<String>,
    // last_motifield: Option<String>,

    // 记录HandleClient中打卡的Handle数量，用于延迟清理FileSlab
    opened_file_handle: usize,


    // Slab中的file_fd有Task管理
    // WARNING: Writer也需要使用file_fd
    file_index: usize,

    //缓存或硬盘中的数据大小
    download_len: u64,

    connect_info: ConnectType
}


enum ConnectType{
    SingeConnect{
        slice_info: SliceInfo,
    },
    MutiConnect{
        connects: Slab<SliceInfo>,
        idle_slice: Slab<SliceInfo>
    }
}

struct SliceInfo {
    remain: NonZero<u64>,
    end: u64,
}

impl Task {
    async fn new(file_slab: &UnsafeCell<FileSlab>, file: File) -> Self {
        Self {
            
        }
    }
}




