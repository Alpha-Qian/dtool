//! 缓冲区复用池（大内存分配器）
//!
//! 通过在 `Vec<u8>` 与 `Box<[MaybeUninit<u8>]>` 之间进行零重分配转换，
//! 在单线程 `compio` 协程间高效复用 4KB 倍数容量的 I/O 缓冲区。

use std::iter;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::ptr;

use compio::buf::{IoBuf, IoBufMut, ReserveError, ReserveExactError, SetLen};

use super::freeze_vec::PinData;
use super::io_vector::WriteBuf;

/// 操作系统标准页大小（4KB）
pub const PAGE_SIZE: usize = 4096;

/// 默认池化缓冲区大小（64KB，4KB 的整数倍）
pub const DEFAULT_BUFFER_SIZE: usize = 64 * 1024;

/// 池中存储的未初始化字节内存块
pub type Mem = Box<[MaybeUninit<u8>]>;

/// 将字节大小向上对齐到 4KB 的整数倍（输入为 0 时返回 0）。
#[inline]
pub const fn align_up_4k(size: usize) -> usize {
    if size == 0 {
        return 0;
    }
    let pages = size.div_ceil(PAGE_SIZE);
    pages.saturating_mul(PAGE_SIZE)
}

/// 空闲的内存缓冲池。
///
/// 内部维护两套严格按内存布局隔离的复用池：
/// - `inner`：常规 `Vec<u8>`（全局分配器，`align = 1`）零开销转换的 [`Mem`]，供网络读写与普通缓冲复用；
/// - `aligned_pages`：真实 4096 字节地址对齐的 [`PinData`] 内存页，专供 Direct I/O 与零拷贝流式落盘复用。
pub struct MemPool {
    pub(crate) inner: Vec<Mem>,
    pub(crate) total_len: usize,
    pub(crate) aligned_pages: Vec<PinData>,
    pub(crate) aligned_total_len: usize,
    default_buf_size: usize,
}

impl Default for MemPool {
    fn default() -> Self {
        Self::new()
    }
}

impl MemPool {
    /// 创建一个空的缓冲池（缺省分配尺寸为 [`DEFAULT_BUFFER_SIZE`]）。
    pub fn new() -> Self {
        Self {
            inner: Vec::new(),
            total_len: 0,
            aligned_pages: Vec::new(),
            aligned_total_len: 0,
            default_buf_size: DEFAULT_BUFFER_SIZE,
        }
    }

    /// 预分配 `buffer_num` 个容量为 `align_up_4k(buffer_size)` 的缓冲区。
    pub fn new_with_capacity(buffer_num: usize, buffer_size: usize) -> Self {
        let aligned = if buffer_size == 0 {
            DEFAULT_BUFFER_SIZE
        } else {
            align_up_4k(buffer_size)
        };
        let mut inner = Vec::with_capacity(buffer_num);
        let mut total_len = 0usize;
        for _ in 0..buffer_num {
            let mem = vec_to_mem(Vec::with_capacity(aligned));
            total_len += mem.len();
            inner.push(mem);
        }
        Self {
            inner,
            total_len,
            aligned_pages: Vec::new(),
            aligned_total_len: 0,
            default_buf_size: aligned,
        }
    }

    /// 返回当前池中缓存的常规 `Vec<u8>` 总字节容量。
    #[inline]
    pub fn total_len(&self) -> usize {
        self.total_len
    }

    /// 返回当前池中空闲常规缓冲区的数量。
    #[inline]
    pub fn idle_count(&self) -> usize {
        self.inner.len()
    }

    /// 返回当前池中空闲 4KB 地址对齐内存页的数量。
    #[inline]
    pub fn aligned_idle_count(&self) -> usize {
        self.aligned_pages.len()
    }

    /// 返回当前池中缓存的 4KB 地址对齐内存页总字节容量。
    #[inline]
    pub fn aligned_total_len(&self) -> usize {
        self.aligned_total_len
    }

    /// 返回当前池的默认缓冲区大小。
    #[inline]
    pub fn default_buf_size(&self) -> usize {
        self.default_buf_size
    }

    /// 仅尝试从 4KB 对齐页池中弹出精确容量为 `align_up_4k(cap.max(PAGE_SIZE))` 的已缓存空闲页，
    /// 不触发新的堆分配（用于按需批量转移既有池化页给 H2/H3 连接而不过度预分配）。
    pub fn try_pop_aligned_page_with_capacity(&mut self, cap: usize) -> Option<PinData> {
        let target = align_up_4k(cap.max(PAGE_SIZE));
        let pos = self
            .aligned_pages
            .iter()
            .rposition(|p| p.capacity() == target)?;
        let mut page = self.aligned_pages.swap_remove(pos);
        self.aligned_total_len = self.aligned_total_len.saturating_sub(page.capacity());
        page.clear();
        Some(page)
    }

    /// 从 4KB 对齐页池获取一块精确容量为 `align_up_4k(cap.max(PAGE_SIZE))` 的空闲页（已清零、地址 4096 对齐）。
    pub fn aligned_page_with_capacity(&mut self, cap: usize) -> PinData {
        let target = align_up_4k(cap.max(PAGE_SIZE));
        self.try_pop_aligned_page_with_capacity(target)
            .unwrap_or_else(|| PinData::new_zeroed(target))
    }

    /// 获取一块默认容量（`default_buf_size`）的 4KB 地址对齐空闲页。
    pub fn new_aligned_page(&mut self) -> PinData {
        self.aligned_page_with_capacity(self.default_buf_size)
    }

    /// 归还单块 4KB 地址对齐内存页到对齐页池（自动过滤异常超大页）。
    pub fn recycle_aligned_page(&mut self, mut page: PinData) {
        page.clear();
        let cap = page.capacity();
        let max_cap = self
            .default_buf_size
            .saturating_mul(4)
            .max(DEFAULT_BUFFER_SIZE);
        if cap < PAGE_SIZE || !cap.is_multiple_of(PAGE_SIZE) || cap > max_cap {
            return;
        }
        self.aligned_total_len += cap;
        self.aligned_pages.push(page);
    }

    /// 批量归还 4KB 地址对齐内存页。
    pub fn extend_aligned(&mut self, iter: impl IntoIterator<Item = PinData>) {
        for page in iter {
            self.recycle_aligned_page(page);
        }
    }

    /// 按底层布局分别归还统一写入缓冲区（绝不混用 `align = 1` 与 `align = 4096`）。
    pub(crate) fn recycle_write_buf(&mut self, buf: WriteBuf) {
        match buf {
            WriteBuf::Vec(v) => self.recycle_buffer(v),
            WriteBuf::Aligned(p) => self.recycle_aligned_page(p),
        }
    }

    /// 批量归还统一写入缓冲区列表。
    pub(crate) fn extend_write_bufs(&mut self, iter: impl IntoIterator<Item = WriteBuf>) {
        for buf in iter {
            self.recycle_write_buf(buf);
        }
    }

    /// 仅尝试从空闲池弹出一个缓冲区，不触发新分配。
    pub fn try_pop_buffer(&mut self) -> Option<Vec<u8>> {
        let buf = self.inner.pop()?;
        self.total_len = self.total_len.saturating_sub(buf.len());
        Some(mem_to_vec(buf))
    }

    /// 获取一个可用的空缓冲区（若池为空则按 `default_buf_size` 新分配）。
    pub fn new_buffer(&mut self) -> Vec<u8> {
        if let Some(mut buf) = self.try_pop_buffer() {
            if buf.capacity() < self.default_buf_size {
                buf.reserve_exact(self.default_buf_size);
            }
            return buf;
        }
        Vec::with_capacity(self.default_buf_size)
    }

    /// 获取一个容量至少为 `align_up_4k(cap)` 的空缓冲区。
    pub fn buffer_with_capacity(&mut self, cap: usize) -> Vec<u8> {
        let target = if cap == 0 { 0 } else { align_up_4k(cap) };
        if let Some(mut v) = self.try_pop_buffer() {
            if target > v.capacity() {
                v.reserve(target);
            }
            return v;
        }
        Vec::with_capacity(target)
    }

    /// 获取一个容量尽可能贴近 `cap`（至少为 `cap`）的空缓冲区。
    pub fn buffer_with_capacity_exact(&mut self, cap: usize) -> Vec<u8> {
        if let Some(mut v) = self.try_pop_buffer() {
            if cap > v.capacity() {
                v.reserve_exact(cap);
            } else if v.capacity() > cap {
                v.shrink_to(cap);
            }
            return v;
        }
        Vec::with_capacity(cap)
    }

    /// 归还单个缓冲区到池中（自动过滤空缓冲、小于 4KB、非 4KB 倍数或异常超大的缓冲块）。
    pub fn recycle_buffer(&mut self, mut buffer: Vec<u8>) {
        buffer.clear();
        let cap = buffer.capacity();
        let max_cap = self
            .default_buf_size
            .saturating_mul(4)
            .max(DEFAULT_BUFFER_SIZE);
        if cap < PAGE_SIZE || !cap.is_multiple_of(PAGE_SIZE) || cap > max_cap {
            return;
        }
        let mem = vec_to_mem(buffer);
        self.total_len += mem.len();
        self.inner.push(mem);
    }

    /// 批量归还一批缓冲区。
    pub fn extend(&mut self, iter: impl IntoIterator<Item = Vec<u8>>) {
        for buf in iter {
            self.recycle_buffer(buf);
        }
    }

    /// 持续产出可用缓冲区的迭代器。
    pub fn new_some<'a>(&'a mut self) -> impl Iterator<Item = Vec<u8>> + use<'a> {
        iter::from_fn(|| Some(self.new_buffer()))
    }

    /// 持续产出指定容量缓冲区的迭代器。
    pub fn new_some_with_capacity<'a>(
        &'a mut self,
        cap: usize,
    ) -> impl Iterator<Item = Vec<u8>> + use<'a> {
        iter::from_fn(move || Some(self.buffer_with_capacity(cap)))
    }

    /// 持续产出精确容量缓冲区的迭代器。
    pub fn new_some_with_capacity_exact<'a>(
        &'a mut self,
        cap: usize,
    ) -> impl Iterator<Item = Vec<u8>> + use<'a> {
        iter::from_fn(move || Some(self.buffer_with_capacity_exact(cap)))
    }

    /// 弹出多余的空闲缓冲块，使池内保留总字节数不超过 `max_retain_bytes`。
    pub fn drain_exact(&mut self, max_retain_bytes: usize) -> impl Iterator<Item = Mem> + '_ {
        iter::from_fn(move || {
            if self.total_len <= max_retain_bytes {
                return None;
            }
            let mem = self.inner.pop()?;
            self.total_len = self.total_len.saturating_sub(mem.len());
            Some(mem)
        })
    }

    /// 裁剪空闲缓冲池，释放超出 `max_retain_bytes` 的缓冲块。
    pub fn reserve_exact(&mut self, max_retain_bytes: usize) {
        self.drain_exact(max_retain_bytes).for_each(drop);
    }
}

/// 分配一块容量按 4KB 向上取整的内存块。
pub fn get_4k_page(cap: usize) -> Mem {
    let aligned = align_up_4k(cap.max(PAGE_SIZE));
    vec_to_mem(Vec::with_capacity(aligned))
}

/// 将池化的 `Box<[MaybeUninit<u8>]>` 零开销转换回 `len == 0` 的 `Vec<u8>`。
pub(crate) fn mem_to_vec(mem: Mem) -> Vec<u8> {
    let cap = mem.len();
    if cap == 0 {
        return Vec::new();
    }
    let raw = Box::into_raw(mem);
    let ptr = raw.cast::<u8>();
    // SAFETY:
    // 1. `mem` 由全局分配器按 `Layout::array::<MaybeUninit<u8>>(cap)` 分配，
    //    与 `Layout::array::<u8>(cap)` 的尺寸和对齐（align = 1）完全一致。
    // 2. `Box::into_raw` 移交了堆所有权，`cap > 0` 且 `len = 0` 不要求任何元素已初始化。
    unsafe { Vec::from_raw_parts(ptr, 0, cap) }
}

/// 将 `Vec<u8>` 零开销转换为 `Box<[MaybeUninit<u8>]>` 以保留容量并重置已初始化长度。
pub(crate) fn vec_to_mem(v: Vec<u8>) -> Mem {
    let cap = v.capacity();
    if cap == 0 {
        return Box::from([]);
    }
    let mut v = ManuallyDrop::new(v);
    let ptr = v.as_mut_ptr().cast::<MaybeUninit<u8>>();
    let slice = ptr::slice_from_raw_parts_mut(ptr, cap);
    // SAFETY:
    // 1. `v` 通过 `ManuallyDrop` 放弃释放权，其底层内存由全局分配器按 `Layout::array::<u8>(cap)` 分配。
    // 2. `u8` 与 `MaybeUninit<u8>` 布局完全一致（size = 1, align = 1），
    //    且 `u8` 无需 `Drop`，因此按 `Box<[MaybeUninit<u8>]>` 接管并释放完全安全。
    unsafe { Box::from_raw(slice) }
}

/// 4096 字节对齐的内存页类型。
#[repr(align(4096))]
#[derive(Clone)]
pub struct Page4K(pub [MaybeUninit<u8>; PAGE_SIZE]);

/// 调试校验缓冲区长度是否为 4KB 的整数倍。
#[inline]
pub fn check_4k_align(buffer: &[u8]) {
    debug_assert_eq!(buffer.len() % PAGE_SIZE, 0);
}

/// `Vec<u8>` 的薄包装，确保每次 `reserve` 均按 4KB 整数倍扩展容量。
#[derive(Debug, Default, Clone)]
pub struct PagedBuffer(pub Vec<u8>);

impl PagedBuffer {
    /// 创建一个预分配 4KB 倍数容量的 `PagedBuffer`。
    pub fn with_capacity(cap: usize) -> Self {
        Self(Vec::with_capacity(align_up_4k(cap)))
    }

    /// 取出底层 `Vec<u8>`。
    pub fn into_inner(self) -> Vec<u8> {
        self.0
    }
}

impl IoBuf for PagedBuffer {
    fn as_init(&self) -> &[u8] {
        self.0.as_init()
    }
}

impl SetLen for PagedBuffer {
    unsafe fn set_len(&mut self, len: usize) {
        // SAFETY: 透传调用方对 `len <= capacity` 与已初始化前缀的安全契约。
        unsafe { self.0.set_len(len) };
    }
}

impl IoBufMut for PagedBuffer {
    fn as_uninit(&mut self) -> &mut [MaybeUninit<u8>] {
        self.0.as_uninit()
    }

    fn reserve(&mut self, len: usize) -> Result<(), ReserveError> {
        let need_capacity = align_up_4k(self.0.len().saturating_add(len));
        let additional = need_capacity.saturating_sub(self.0.len());
        <Vec<u8> as IoBufMut>::reserve(&mut self.0, additional)
    }

    fn reserve_exact(&mut self, len: usize) -> Result<(), ReserveExactError> {
        let need_capacity = align_up_4k(self.0.len().saturating_add(len));
        let additional = need_capacity.saturating_sub(self.0.len());
        <Vec<u8> as IoBufMut>::reserve_exact(&mut self.0, additional)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_pool_alloc_and_recycle_accounting() {
        let mut pool = MemPool::new_with_capacity(3, 5000);
        assert_eq!(pool.default_buf_size(), 8192);
        assert_eq!(pool.idle_count(), 3);
        assert_eq!(pool.total_len(), 3 * 8192);

        let mut b1 = pool.new_buffer();
        assert_eq!(b1.len(), 0);
        assert_eq!(b1.capacity(), 8192);
        assert_eq!(pool.idle_count(), 2);
        assert_eq!(pool.total_len(), 2 * 8192);

        b1.extend_from_slice(b"hello compio");
        let ptr_before = b1.as_ptr();
        pool.recycle_buffer(b1);
        assert_eq!(pool.idle_count(), 3);
        assert_eq!(pool.total_len(), 3 * 8192);

        // 零重分配复用同一堆内存地址，且 len 重置为 0
        let b2 = pool.new_buffer();
        assert_eq!(b2.len(), 0);
        assert_eq!(b2.as_ptr(), ptr_before);
        pool.recycle_buffer(b2);

        // 忽略空 Vec、小容量和非 4KB 对齐缓冲块，避免污染池化 4KB 缓冲
        pool.recycle_buffer(Vec::new());
        pool.recycle_buffer(Vec::with_capacity(8));
        pool.recycle_buffer(Vec::with_capacity(5000));
        pool.recycle_buffer(Vec::with_capacity(DEFAULT_BUFFER_SIZE * 8));
        assert_eq!(pool.idle_count(), 3);

        // 即使池内仅有较小的 4KB 页，new_buffer 也应保证返回容量不低于 default_buf_size
        pool.recycle_buffer(Vec::with_capacity(PAGE_SIZE));
        assert_eq!(pool.idle_count(), 4);
        let b3 = pool.new_buffer();
        assert!(b3.capacity() >= pool.default_buf_size());
        pool.recycle_buffer(b3);
        assert_eq!(pool.idle_count(), 4);

        // 裁剪池大小
        pool.reserve_exact(8192);
        assert_eq!(pool.idle_count(), 1);
        assert_eq!(pool.total_len(), 8192);
    }

    #[test]
    fn paged_buffer_reserves_in_4k_multiples() {
        let mut pb = PagedBuffer::with_capacity(1);
        assert_eq!(pb.0.capacity(), PAGE_SIZE);
        IoBufMut::reserve_exact(&mut pb, 5000).unwrap();
        assert_eq!(pb.0.capacity(), 2 * PAGE_SIZE);
    }

    #[test]
    fn mem_pool_aligned_pages_reuse_same_4k_ptr_and_isolate_from_vec_pool() {
        let mut pool = MemPool::new_with_capacity(2, 8192);
        assert_eq!(pool.idle_count(), 2);
        assert_eq!(pool.aligned_idle_count(), 0);

        let mut page = pool.aligned_page_with_capacity(8192);
        assert_eq!(page.capacity(), 8192);
        assert_eq!(page.as_ptr() as usize % PAGE_SIZE, 0);
        let ptr_before = page.as_ptr();

        let written = page
            .fill_spare::<()>(|spare| {
                assert_eq!(spare.len(), 8192);
                spare[..5].copy_from_slice(b"h3dio");
                Ok(5)
            })
            .unwrap();
        assert_eq!(written, 5);
        assert_eq!(page.as_ref(), b"h3dio");

        pool.recycle_write_buf(WriteBuf::Aligned(page));
        assert_eq!(pool.idle_count(), 2, "4KB 对齐页不得混入常规 Vec 池");
        assert_eq!(pool.aligned_idle_count(), 1);
        assert_eq!(pool.aligned_total_len(), 8192);

        let reused = pool.aligned_page_with_capacity(8192);
        assert_eq!(reused.len(), 0);
        assert_eq!(reused.as_ptr(), ptr_before, "归还后再次申请应零重分配复用同一 4KB 地址");
        pool.recycle_aligned_page(reused);
        assert_eq!(pool.aligned_idle_count(), 1);
    }
}
