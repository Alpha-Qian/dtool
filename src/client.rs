//! 下载器单例
//!

use compio::{driver::BufferPool, runtime::Runtime};

struct Client {
    runtime: Runtime,
    buffer_pool: BufferPool,
}
