//! 缓冲区复用池
//! (大内存分配器)
use core::ptr::NonNull;
use core::slice;
use std::iter;
use std::mem::{ManuallyDrop, MaybeUninit};

use compio::buf::{IoBuf, IoBufMut};
pub type Mem = Box<[MaybeUninit<u8>]>;

///空闲的内存池
pub(crate) struct MemPool {
    inner: Vec<Box<[MaybeUninit<u8>]>>,
    total_len: usize,
    // page_len: usize,
}

impl MemPool {
    pub fn new() -> Self {
        Self {
            inner: Vec::new(),
            total_len: 0,
        }
    }

    pub fn new_with_capacity(buffer_num: usize, buffer_size: usize) -> Self {
        let inner = iter::repeat_with(|| Vec::with_capacity(buffer_size))
            .take(buffer_num)
            .collect();
        Self {
            inner,
            total_len: buffer_num * buffer_size,
        }
    }

    pub fn new_buffer(&mut self) -> Vec<u8> {
        if let Some(buf) = self.inner.pop() {
            return mem_to_vec(buf);
        }
        return Vec::new();
    }

    pub fn buffer_with_capacity(&mut self, cap: usize) -> Vec<u8> {
        if let Some(buf) = self.inner.pop() {
            let v = mem_to_vec(buf);
            if cap > v.capacity() {
                v.reserve(cap - v.capacity());
            }
            return v;
        }
        return Vec::with_capacity(cap);
    }

    pub fn buffer_with_capacity_exact(&mut self, cap: usize) -> Vec<u8> {
        if let Some(buf) = self.inner.pop() {
            let v = mem_to_vec(buf);
            if cap > v.capacity() {
                v.reserve_exact(cap - v.capacity());
            } else {
                v.shrink_to(cap);
            }
            return v;
        }
        return Vec::with_capacity(cap);
    }

    pub fn recycle_buffer(&mut self, buffer: Vec<u8>) {
        self.inner.push(vec_to_mem(buffer));
    }

    ///批量归还一批buffer
    pub fn extend(&mut self, iter: impl IntoIterator<Item = Vec<u8>>) {
        let iter = iter.into_iter();
        self.inner.extend(iter.map(vec_to_mem));
    }

    // TODO: 批量new_with_capacity迭代器

    pub fn new_some<'a>(&'a mut self) -> impl Iterator<Item = Vec<u8>> + use<'a> {
        iter::from_fn(|| {
            self.inner
                .pop()
                .map(mem_to_vec)
                .unwrap_or_else(|| Vec::new())
                .into()
        })
    }

    pub fn new_some_with_capacity<'a>(
        &'a mut self,
        cap: usize,
    ) -> impl Iterator<Item = Vec<u8>> + use<'a> {
        iter::from_fn(|| {
            self.inner
                .pop()
                .map(mem_to_vec)
                .map(|x| {
                    if cap > x.capacity() {
                        x.reserve(cap - x.capacity());
                    } else {
                        x.shrink_to(cap);
                    }
                    x
                })
                .unwrap_or_else(|| Vec::with_capacity(cap))
                .into()
        })
    }

    pub fn new_some_with_capacity_exact<'a>(
        &'a mut self,
        cap: usize,
    ) -> impl Iterator<Item = Vec<u8>> + use<'a> {
        iter::from_fn(|| {
            self.inner
                .pop()
                .map(mem_to_vec)
                .map(|x| {
                    if cap > x.capacity() {
                        x.reserve_exact(cap - x.capacity());
                    }
                    x
                })
                .unwrap_or_else(|| Vec::with_capacity(cap))
                .into()
        })
    }

    pub fn drain_exact(&mut self, len: usize) -> impl Iterator<Item = Box<[MaybeUninit<u8>]>> {
        iter::from_fn(move || {
            let last = self.inner.last()?;
            if self.total_len < len + last.len() {
                return None;
            }
            return Some(self.inner.pop());
        })
    }

    pub fn reserve_exact(&mut self, len: usize) {
        self.drain_exact(len).for_each(|_| {});
    }
}

pub fn get_4k_page(cap: usize) -> Mem {
    let page_num = (cap + 4093) / 4096;
    let v = Vec::<Page4K>::with_capacity(page_num);
    let v = unsafe { Vec::from_parts(v.as_ptr(), 0, page_num * 4096) };
    vec_to_mem(v)
}

pub(crate) fn mem_to_vec(mem: Box<[MaybeUninit<u8>]>) -> Vec<u8> {
    let (ptr, alloc) = Box::into_non_null_with_allocator(mem);
    let cap = ptr.len(); // NonNull<[T]>::len，切片长度即容量
    // SAFETY: 内存由同一个 allocator 按 Layout::array::<u8>(cap) 分配；
    // MaybeUninit<u8> 与 u8 布局一致；len = 0，不要求任何元素已初始化
    unsafe { Vec::from_parts_in(ptr.cast::<u8>(), 0, cap, alloc) }
}

pub(crate) fn vec_to_mem(v: Vec<u8>) -> Box<[MaybeUninit<u8>]> {
    let (ptr, _len, cap, alloc) = v.into_parts_with_allocator();
    let slice = NonNull::slice_from_raw_parts(ptr.cast::<MaybeUninit<u8>>(), cap);
    // SAFETY: 分配布局为 Layout::array::<u8>(cap)，与 Box<[MaybeUninit<u8>]> 释放时一致
    unsafe { Box::from_non_null_in(slice, alloc) }
}

#[repr(transparent, align(4096))]
#[derive(Clone)]
pub struct Page4K(pub [MaybeUninit<u8>; 4096]);

fn check_4k_align(buffer: Vec<u8>) {
    assert!(buffer.as_ptr() as usize / 4096 == 0);
    assert!(buffer.len() / 4096 == 0)
}

// 强制用4K大小分配的Vec<u8>

use compio::buf::{IoBuf, IoBufMut};

///Vec<u8>的薄包装，确保用4K大小分配
struct PagedBuffer(pub Vec<u8>);

impl IoBuf for PagedBuffer {
    fn as_init(&self) -> &[u8] {
        self.0.as_init()
    }
}
use compio::buf::{ReserveError, ReserveExactError};

impl IoBufMut for PagedBuffer {
    fn as_uninit(&mut self) -> &mut [std::mem::MaybeUninit<u8>] {
        self.0.as_uninit()
    }

    fn reserve(&mut self, len: usize) -> Result<(), ReserveError> {
        let need_capacity = (self.0.len() + len + 4095) / 4096 * 4096;
        <Vec<u8> as IoBufMut>::reserve(self.0, need_capacity - self.0.capacity())
    }

    fn reserve_exact(&mut self, len: usize) -> Result<(), ReserveExactError> {
        let need_capacity = (self.0.len() + len + 4095) / 4096 * 4096;
        <Vec<u8> as IoBufMut>::reserve_exact(self.0, need_capacity - self.0.capacity())
    }
}
