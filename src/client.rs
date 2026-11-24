//! 下载器单例
//!

use compio::{driver::BufferPool, fs::File, runtime::Runtime};
use slab::Slab;

use crate::{handle_slab::{HandleClient, WriteChannel, WriteHandle}, write_client::WriteClient};

struct Client {
    runtime: Runtime,
    buffer_pool: BufferPool,
    file_slab: Slab<File>,
    handle_client: HandleClient,
    write_channel: WriteChannel,
}

impl Client {

}
