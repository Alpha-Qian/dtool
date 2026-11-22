use compio::buf::{IoBuf, IoBufMut};


//
// struct PartVec{
//     inner: Vec<u8>,
//     start: usize,
// }
//
// impl IoBuf for PartVec{
//     fn as_init(&self) -> &[u8] {
//         &self.inner[self.start.. self.inner.len()]
//     }
// }
//
//
// impl IoBufMut for PartVec {
//
//     fn as_uninit(&mut self) -> &mut [std::mem::MaybeUninit<u8>] {
//         self.
//     }
// }
