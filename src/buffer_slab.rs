//!里面装每一个实际运行的写入缓冲区条目
//!
//!

use std::collections::VecDeque;

use slab::Slab;
type FileIndex = usize;

//writer在空闲时会遍历每一个待写入的条目并写入
type BufferSlab = Slab<WaitWrite>;

type BufferIndex = usize;

///单个待写入条目
struct WaitWrite{
    file_index: FileIndex,
    buffer: Vec<u8>,
}

type WriteAlready = Vec<BufferIndex>;


///还是单例
struct BufferClient {
    buffers: BufferSlab,
    write_alraedy: WriteAlready,
}


////// 达到最小写入长度要求的列表
///type WriteQuene = VecDeque<BufferIndex>;
