//! 固定地址、容量锁定且 4096 字节地址对齐的内存页原语。
//!
//! 所有内存均通过 `std::alloc::{alloc, dealloc}` 以 `align = 4096` 成对分配与释放，
//! 永不转换为标准 `Vec<u8>`，避免在 Windows MSVC / 各类全局分配器上产生 Layout 不匹配 UB。

use core::slice;
use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::ptr::NonNull;

use compio::buf::{IoBuf, IoBufMut, ReserveError, SetLen};

use super::mem_pool::{PAGE_SIZE, align_up_4k};

/// 4096 字节地址对齐的未初始化原始页内存块（地址固定，容量不可变）。
pub struct PinMem {
    ptr: NonNull<u8>,
    capacity: usize,
}

impl PinMem {
    /// 分配一块 4096 字节对齐、容量按 4KB 向上取整的未初始化内存页。
    pub fn new_page(min_size: usize) -> Self {
        let capacity = align_up_4k(min_size.max(PAGE_SIZE));
        let layout = Layout::from_size_align(capacity, PAGE_SIZE)
            .expect("4KB 对齐内存 Layout 构造失败");
        // SAFETY: `capacity >= PAGE_SIZE > 0` 且 `PAGE_SIZE` 为 2 的幂。
        let raw = unsafe { alloc(layout) };
        let Some(ptr) = NonNull::new(raw) else {
            handle_alloc_error(layout);
        };
        Self { ptr, capacity }
    }

    /// 分配一块 4096 字节对齐、容量按 4KB 向上取整且已清零的内存页（可直接暴露 `&mut [u8]` 供 `quiche` 等 API 写入）。
    pub fn new_zeroed_page(min_size: usize) -> PinData {
        let capacity = align_up_4k(min_size.max(PAGE_SIZE));
        let layout = Layout::from_size_align(capacity, PAGE_SIZE)
            .expect("4KB 对齐内存 Layout 构造失败");
        // SAFETY: `capacity >= PAGE_SIZE > 0` 且 `PAGE_SIZE` 为 2 的幂。
        let raw = unsafe { std::alloc::alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(raw) else {
            handle_alloc_error(layout);
        };
        PinData {
            ptr,
            len: 0,
            init_len: capacity,
            capacity,
        }
    }

    /// 返回固定容量（4KB 整数倍）。
    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 返回原始指针地址。
    #[inline]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    /// 转换为带初始化长度追踪的 [`PinData`]。
    ///
    /// # Safety
    /// 调用方必须保证前 `len` 字节已经初始化且 `len <= self.capacity`。
    pub unsafe fn assert_len(self, len: usize) -> PinData {
        assert!(len <= self.capacity, "PinMem::assert_len 超出容量");
        let this = std::mem::ManuallyDrop::new(self);
        PinData {
            ptr: this.ptr,
            len,
            init_len: len,
            capacity: this.capacity,
        }
    }

    /// 将所有权转交为初始长度为 0 的 [`PinData`]。
    pub fn into_data(self) -> PinData {
        // SAFETY: 长度为 0，不要求任何字节已初始化。
        unsafe { self.assert_len(0) }
    }
}

impl Drop for PinMem {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.capacity, PAGE_SIZE)
            .expect("PinMem Drop Layout 必然合法");
        // SAFETY: `self.ptr` 由相同 `layout` 经全局分配器分配，且仅在此处释放一次。
        unsafe { dealloc(self.ptr.as_ptr(), layout) };
    }
}

/// 内存地址固定、4096 字节对齐、容量有限且永不再分配的数据缓冲区。
pub struct PinData {
    ptr: NonNull<u8>,
    len: usize,
    /// 前 `init_len` 字节已保证初始化（归还池 `clear()` 时不重置，确保整块生命周期最多清零一次）
    init_len: usize,
    capacity: usize,
}

impl PinData {
    /// 分配一个新的 4096 字节对齐空缓冲区（延迟初始化）。
    pub fn new(min_size: usize) -> Self {
        PinMem::new_page(min_size).into_data()
    }

    /// 分配一个新的 4096 字节对齐且全容量已清零的空缓冲区（适合池化复用给 `&mut [u8]` 写入接口）。
    pub fn new_zeroed(min_size: usize) -> Self {
        PinMem::new_zeroed_page(min_size)
    }

    /// 返回底层 4096 对齐起始指针。
    #[inline]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    /// 已初始化且有效的字节长度。
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// 是否为空。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 固定总容量（4KB 整数倍）。
    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 剩余可写入容量。
    #[inline]
    pub fn remaining_capacity(&self) -> usize {
        self.capacity - self.len
    }

    /// 缓冲区是否已写满。
    #[inline]
    pub fn is_full(&self) -> bool {
        self.len == self.capacity
    }

    /// 当前数据块是否满足 Direct I/O 的地址与长度 4KB 对齐条件。
    #[inline]
    pub fn is_4k_aligned_len(&self) -> bool {
        self.len > 0
            && self.len.is_multiple_of(PAGE_SIZE)
            && (self.ptr.as_ptr() as usize).is_multiple_of(PAGE_SIZE)
    }

    /// 重置有效长度为 0（不释放内存，保留已初始化状态以便池化复用零清零开销）。
    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// 截断有效长度至不超过 `new_len`。
    #[inline]
    pub fn truncate(&mut self, new_len: usize) {
        if new_len < self.len {
            self.len = new_len;
        }
    }

    /// 将尾部剩余容量安全暴露为已初始化 `&mut [u8]` 供同步填充回调（如 `quiche::h3::Connection::recv_body`）直接写入，
    /// 回调返回实际写入字节数 `n` 后自动推进 `len += n`。
    pub fn fill_spare<E>(
        &mut self,
        f: impl FnOnce(&mut [u8]) -> Result<usize, E>,
    ) -> Result<usize, E> {
        let rem = self.capacity - self.len;
        if rem == 0 {
            return Ok(0);
        }
        if self.init_len < self.capacity {
            let uninit_bytes = self.capacity - self.init_len;
            // SAFETY: `[self.init_len..self.capacity]` 处于已分配内存区间内且持有 `&mut self` 独占访问。
            unsafe {
                std::ptr::write_bytes(self.ptr.as_ptr().add(self.init_len), 0, uninit_bytes);
            }
            self.init_len = self.capacity;
        }
        // SAFETY: `self.init_len == self.capacity`，`[self.len..self.capacity]` 全部已初始化且独占借用。
        let spare = unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr().add(self.len), rem) };
        let written = f(spare)?;
        assert!(written <= rem, "PinData::fill_spare 写入字节数超出剩余容量");
        self.len += written;
        Ok(written)
    }

    /// 尝试追加拷贝数据，若剩余容量不足返回 `false`。
    pub fn try_extend_from_slice(&mut self, src: &[u8]) -> bool {
        if src.len() > self.capacity - self.len {
            return false;
        }
        // SAFETY: `self.len + src.len() <= self.capacity`，且与 `src` 不重叠。
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.as_ptr().add(self.len), src.len());
        }
        self.len += src.len();
        if self.len > self.init_len {
            self.init_len = self.len;
        }
        true
    }
}

impl Drop for PinData {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.capacity, PAGE_SIZE)
            .expect("PinData Drop Layout 必然合法");
        // SAFETY: `self.ptr` 由 `PinMem::new_page` 以相同 `layout` 分配，仅在此释放一次。
        unsafe { dealloc(self.ptr.as_ptr(), layout) };
    }
}

impl AsRef<[u8]> for PinData {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: 前 `self.len` 字节已初始化且在有效分配区间内。
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl AsMut<[u8]> for PinData {
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: 前 `self.len` 字节已初始化，且持有 `&mut self` 独占访问。
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl IoBuf for PinData {
    fn as_init(&self) -> &[u8] {
        self.as_ref()
    }
}

impl SetLen for PinData {
    unsafe fn set_len(&mut self, len: usize) {
        debug_assert!(len <= self.capacity);
        self.len = len;
        if len > self.init_len {
            self.init_len = len;
        }
    }
}

impl IoBufMut for PinData {
    fn as_uninit(&mut self) -> &mut [MaybeUninit<u8>] {
        // SAFETY: 整个 `capacity` 范围均已由全局分配器分配，`MaybeUninit<u8>` 不要求初始化。
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr().cast::<MaybeUninit<u8>>(), self.capacity) }
    }

    fn reserve(&mut self, len: usize) -> Result<(), ReserveError> {
        if len <= self.capacity - self.len {
            Ok(())
        } else {
            // 地址固定且永不重新分配
            Err(ReserveError::NotSupported)
        }
    }
}

/// 语义包装类型，向外部提供与固定页缓冲区一致的只读切片解引用视图。
#[repr(transparent)]
pub struct PinVec(pub PinData);

impl Deref for PinVec {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.0.as_ref()
    }
}

impl AsRef<[u8]> for PinVec {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl AsMut<[u8]> for PinVec {
    fn as_mut(&mut self) -> &mut [u8] {
        self.0.as_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_data_is_4k_aligned_and_drops_safely() {
        let mut data = PinData::new(100);
        assert_eq!(data.capacity(), PAGE_SIZE);
        assert_eq!(data.as_ref().as_ptr() as usize % PAGE_SIZE, 0);
        assert!(data.try_extend_from_slice(b"aligned-4k-payload"));
        assert_eq!(data.as_ref(), b"aligned-4k-payload");
        assert!(IoBufMut::reserve(&mut data, PAGE_SIZE).is_err());

        let pv = PinVec(data);
        assert_eq!(&*pv, b"aligned-4k-payload");
    }
}
