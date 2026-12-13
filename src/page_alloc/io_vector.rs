//! 实现 `compio::buf::IoVectoredBuf` 的多缓冲区聚合包装，用于 O(1) 总长度查询与批量向量化写入。

use compio::buf::{IoBuf, IoVectoredBuf};

/// 实现了 [`IoVectoredBuf`] 可直接传给 `compio` 向量化写入的原语。
pub(crate) struct IoVector {
    buffers: Vec<Vec<u8>>,
    len: usize,
}

#[allow(dead_code)]
impl IoVector {
    /// 根据缓冲列表自动计算总长度并构造 [`IoVector`]。
    pub(crate) fn new(buffers: Vec<Vec<u8>>) -> Self {
        let len = buffers.iter().map(|b| b.len()).sum();
        Self { buffers, len }
    }

    /// 使用调用方已知的总字节数构造 [`IoVector`]（O(1)）。
    pub(crate) fn with_len(buffers: Vec<Vec<u8>>, len: usize) -> Self {
        debug_assert_eq!(buffers.iter().map(|b| b.len()).sum::<usize>(), len);
        Self { buffers, len }
    }

    /// 返回总字节数。
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// 是否为空。
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 取出底层缓冲区列表以便批量归还 `MemPool`。
    #[inline]
    pub(crate) fn into_buffers(self) -> Vec<Vec<u8>> {
        self.buffers
    }
}

impl IoVectoredBuf for IoVector {
    fn iter_slice(&self) -> impl Iterator<Item = &[u8]> {
        self.buffers.iter().map(|b| b.as_init())
    }

    fn total_len(&self) -> usize {
        self.len
    }
}
