//! 下载器单例
//!
//!

use compio::{driver::BufferPool, fs::File, runtime::Runtime};
use slab::Slab;

use super::task::Task;
use crate::handle_client::{HandleClient, WriteChannel, WriteHandle};

struct Client {
    runtime: Runtime,
    task_client: Slab<Task>,
    buffer_pool: BufferPool,
    handle_client: HandleClient,
    write_channel: WriteChannel,
}

impl Client {}
