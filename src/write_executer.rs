//! 写入执行协程

use std::cell::UnsafeCell;

use compio::fs::File;
use slab::Slab;

use crate::handle_slab::{WriteChannel, WriteHandle};

type FileSlab = Slab<File>;

// TODO: 定义下载协程
async fn execute_forever(
    files: &UnsafeCell<FileSlab>,
    handlers: &UnsafeCell<WriteHandle>,
    channel: &UnsafeCell<WriteChannel>,
) -> Result<!, !> {

    let mem = todo!();
    loop {
        // 从这里开始被唤醒
        let write_quene: Vec<usize> = unsafe {
            let _channel = channel.as_mut_unchecked();
            _channel
            // TODO: 取出待写入句柄索引
            todo!()
        }
        
        while let Some(handle_index) = write_quene.pop() {
            unsafe {
                // TODO: 取出file_fd, 写入位置，VecIoBuf
            }
            // TODO: 执行异步写入IO
        }

        // TODO: 注册Waker并休眠

    }
}
