//! 4KB 页对齐缓冲区与内存复用池子系统。

pub mod freeze_vec;
pub(crate) mod io_vector;
pub mod mem_pool;

pub use mem_pool::{DEFAULT_BUFFER_SIZE, Mem, MemPool, PAGE_SIZE, Page4K, PagedBuffer, align_up_4k};
