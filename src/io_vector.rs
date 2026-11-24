use std::collections::VecDeque;
use std::mem::swap;

use compio::fs::File;
use compio::buf::{IoBuf, IoVectoredBuf};
use compio::io::{AsyncWriteAt, AsyncWriteAtExt};
use slab::Slab;

///文件实例分配区
type FileSlab = Slab<File>;

type FileIndex = usize;

/// 实现了IoVectorBuf直接传给Compio VectorWrite的写入原语
struct IoVector{
    buffers: Vec<Vec<u8>>,
    len: usize,
}



impl IoVectoredBuf for IoVector {
    fn iter_slice(&self) -> impl Iterator<Item = &[u8]> {
        self.buffers.iter_slice()
    }

    fn total_len(&self) -> usize {
        self.len
    }
}
