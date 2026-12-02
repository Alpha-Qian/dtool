use compio::buf::{IoBuf, IoBufMut, Slice};
use core::slice;
use std::{mem::MaybeUninit, ops::Deref, pin::Pin, ptr::NonNull};

#[repr(align(4096))]
struct Page(MaybeUninit<[u8; 4096]>);

struct PinMem {
    ptr: NonNull<u8>,
}

impl PinMem {
    // fn new_page(size: usize) -> Self {
    //
    //     let boxed = Box::<Page>::new
    //     Self::from_box(bo)
    // }

    fn from_box(boxed: Box<[u8]>) -> Self {
        Self {
            ptr: Box::leak(boxed).into(),
        }
    }

    unsafe fn assert_len(self, len: usize) -> PinData {
        PinData { ptr: self.ptr, len }
    }
}

/// 内存地址固定，容量有限，永不再分配
struct PinData {
    ptr: NonNull<u8>,
    len: usize,
}

impl PinData {
    // fn from_box(boxed: Box<>)

    unsafe fn assert_cap(self, capacity: usize) -> PinVec {
        PinVec(Vec::from_raw_parts(self.ptr.as_ptr(), self.len, capacity))
    }
}

#[repr(transparent)]
struct PinVec(pub(crate) Vec<u8>);

impl Deref for PinVec {
    type Target = Vec<u8>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// impl Deref for PinData {
//     fn a
// }

impl AsRef<[u8]> for PinData {
    fn as_ref(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl AsMut<[u8]> for PinData {
    fn as_mut(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.data, self.len) }
    }
}

impl AsRef<Vec<u8>> for PinVec {
    fn as_ref(&self) -> &Vec<u8> {
        &self.0
    }
}

impl AsRef<[u8]> for PinVec {
    fn as_ref(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.0.as_ptr(), self.0.len()) }
    }
}

impl AsMut<[u8]> for PinVec {
    fn as_mut(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.0.as_ptr(), self.0.len()) }
    }
}
