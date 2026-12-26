//! 实现 `compio::buf::IoVectoredBuf` 的多缓冲区聚合包装，用于 O(1) 总长度查询与批量向量化写入。
//!
//! 统一支持标准池化 `Vec<u8>` 与 4096 字节真实地址对齐的 [`PinData`]（用于 Direct I/O 落盘）。

use compio::buf::{IoBuf, IoVectoredBuf};

use super::freeze_vec::PinData;

/// 集中式落盘通道承载的统一写入缓冲区（静态分发，零装箱、零 Layout 混用）。
pub(crate) enum WriteBuf {
    /// 常规池化 `Vec<u8>` 缓冲区（`align = 1`）
    Vec(Vec<u8>),
    /// 4096 字节真实地址对齐、容量 4KB 整数倍的内存页（优先走 Direct I/O）
    Aligned(PinData),
}

impl WriteBuf {
    /// 有效字节长度。
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Vec(v) => v.len(),
            Self::Aligned(p) => p.len(),
        }
    }

    /// 是否为空。
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 是否满足 Direct I/O 所需的 4096 字节地址对齐与 4KB 倍数长度要求。
    #[inline]
    pub(crate) fn is_direct_io_ready(&self) -> bool {
        matches!(self, Self::Aligned(p) if p.is_4k_aligned_len())
    }
}

impl From<Vec<u8>> for WriteBuf {
    #[inline]
    fn from(v: Vec<u8>) -> Self {
        Self::Vec(v)
    }
}

impl From<PinData> for WriteBuf {
    #[inline]
    fn from(p: PinData) -> Self {
        Self::Aligned(p)
    }
}

impl IoBuf for WriteBuf {
    #[inline]
    fn as_init(&self) -> &[u8] {
        match self {
            Self::Vec(v) => v.as_init(),
            Self::Aligned(p) => p.as_init(),
        }
    }
}

/// 实现了 [`IoVectoredBuf`] 可直接传给 `compio` 向量化写入的原语。
pub(crate) struct IoVector {
    buffers: Vec<WriteBuf>,
    len: usize,
}

#[allow(dead_code)]
impl IoVector {
    /// 根据缓冲列表自动计算总长度并构造 [`IoVector`]。
    pub(crate) fn new(buffers: Vec<WriteBuf>) -> Self {
        let len = buffers.iter().map(WriteBuf::len).sum();
        Self { buffers, len }
    }

    /// 使用调用方已知的总字节数构造 [`IoVector`]（O(1)）。
    pub(crate) fn with_len(buffers: Vec<WriteBuf>, len: usize) -> Self {
        debug_assert_eq!(buffers.iter().map(WriteBuf::len).sum::<usize>(), len);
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
    pub(crate) fn into_buffers(self) -> Vec<WriteBuf> {
        self.buffers
    }
}

impl IoVectoredBuf for IoVector {
    fn iter_slice(&self) -> impl Iterator<Item = &[u8]> {
        self.buffers.iter().map(IoBuf::as_init)
    }

    fn total_len(&self) -> usize {
        self.len
    }
}
