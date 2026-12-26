//! Windows 平台原生异步分散/聚集写入（`WriteFileGather` + `compio` IOCP `OpCode`）。
//!
//! `compio-fs` 在 Windows 上未重写 `AsyncWriteAt::write_vectored_at`，默认退化为逐块串行 `WriteFile`。
//! 本模块直接将连续的 4KB 地址与长度对齐页封装为 Win32 `WriteFileGather` 异步操作提交到 `compio` IOCP，
//! 将整批 Direct I/O 落盘合并为单次内核提交与完成往返。

use std::io;
use std::sync::OnceLock;
use std::task::Poll;

use compio::buf::BufResult;
use compio::driver::{AsRawFd, OpCode, ToSharedFd};
use compio::fs::File;
use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_NOT_FOUND, GetLastError, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_SEGMENT_ELEMENT, WriteFileGather};
use windows_sys::Win32::System::IO::{CancelIoEx, OVERLAPPED};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

use crate::page_alloc::PAGE_SIZE;
use crate::page_alloc::io_vector::WriteBuf;

/// 单次 `WriteFileGather` 提交的最大字节数（4 MiB = 1024 页，远低于 `u32::MAX` 及常见存储驱动 MDL 上限）
pub(crate) const MAX_GATHER_BYTES: usize = 4 * 1024 * 1024;

/// 单次 `WriteFileGather` 提交的最大页数（1024 页）
const MAX_GATHER_PAGES: usize = MAX_GATHER_BYTES / PAGE_SIZE;

/// 缓存 Windows 操作系统内存页大小（只读硬件/OS 常量，避免热路径重复系统调用）。
#[inline]
pub(crate) fn system_page_size() -> usize {
    static OS_PAGE_SIZE: OnceLock<usize> = OnceLock::new();
    *OS_PAGE_SIZE.get_or_init(|| {
        let mut info: SYSTEM_INFO = unsafe {
            // SAFETY: `SYSTEM_INFO` 为纯 C POD 结构体，全零初始化后由 `GetSystemInfo` 填充。
            std::mem::zeroed()
        };
        // SAFETY: `info` 指向栈上有效可写 `SYSTEM_INFO` 内存。
        unsafe { GetSystemInfo(&mut info) };
        info.dwPageSize as usize
    })
}

/// 基于 `compio::driver::OpCode` 的 Windows `WriteFileGather` 异步操作。
///
/// 由 `compio::runtime::submit` 移入堆上托管直至 IOCP 真正完成（包含 Future 被取消 Drop 后的内核排干），
/// 确保 `fd`、`buffers` 指向的 4KB 对齐页与 `segments` 指针数组在内核 DMA 期间始终存活且地址稳定。
struct WriteFileGatherAt<S> {
    fd: S,
    offset: u64,
    buffers: Vec<WriteBuf>,
    segments: Vec<FILE_SEGMENT_ELEMENT>,
    segment_start: usize,
    total_bytes: u32,
}

// SAFETY: `WriteFileGatherAt` 持有 `fd`（`SharedFd`）、`buffers`（固定地址 4KB 对齐 `PinData` 集合）与 `segments`（堆上段数组），
// 在 `compio::runtime::submit` 托管至 IOCP 完成或取消排干前均不会移动或释放；
// `operate` 严格遵循 `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS` 契约：仅在返回 `ERROR_IO_PENDING` 时返回 `Poll::Pending`。
unsafe impl<S: AsRawFd> OpCode for WriteFileGatherAt<S> {
    type Control = ();

    unsafe fn operate(
        &mut self,
        _control: &mut Self::Control,
        optr: *mut OVERLAPPED,
    ) -> Poll<io::Result<usize>> {
        // SAFETY: `optr` 由 `compio` IOCP 驱动分配并在操作完成前保持有效；
        // 设置 64 位文件偏移并清零 `Internal`/`InternalHigh`（内核写入状态字）。
        unsafe {
            (*optr).Internal = 0;
            (*optr).InternalHigh = 0;
            (*optr).Anonymous.Anonymous.Offset = self.offset as u32;
            (*optr).Anonymous.Anonymous.OffsetHigh = (self.offset >> 32) as u32;
        }

        let handle: HANDLE = self.fd.as_raw_fd();
        // SAFETY: 调用方已保证 `self.segment_start + (self.total_bytes / PAGE_SIZE) < self.segments.len()`，
        // 区间内每个元素均为 4KB 对齐且可读至少 4KB 的 `PinData` 指针，末尾紧跟 `Alignment: 0` 哨兵；
        // `self.fd`、`self.buffers`、`self.segments` 在 IOCP 完成前均由 `compio` 持有不释放、不移动。
        let res = unsafe {
            let seg_ptr = self.segments.as_ptr().add(self.segment_start);
            WriteFileGather(handle, seg_ptr, self.total_bytes, std::ptr::null(), optr)
        };

        if res != 0 {
            // `compio` 已对绑定到 IOCP 的文件句柄启用 `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`，
            // 当 `WriteFileGather` 同步返回 TRUE 时内核不会投递完成包，必须直接返回 `Poll::Ready`。
            // SAFETY: `optr` 指向本次操作的 `OVERLAPPED`，同步完成时 `InternalHigh` 记录写入字节数。
            let written = unsafe { (*optr).InternalHigh };
            let n = if written > 0 {
                written
            } else {
                self.total_bytes as usize
            };
            return Poll::Ready(Ok(n));
        }

        // SAFETY: 紧随 Win32 API 返回 0 读取当前线程最后错误码。
        let err = unsafe { GetLastError() };
        if err == ERROR_IO_PENDING {
            Poll::Pending
        } else {
            Poll::Ready(Err(io::Error::from_raw_os_error(err as i32)))
        }
    }

    fn cancel(&mut self, _control: &mut Self::Control, optr: *mut OVERLAPPED) -> io::Result<()> {
        let handle: HANDLE = self.fd.as_raw_fd();
        // SAFETY: `handle` 由 `self.fd` 保活，`optr` 指向本次挂起操作对应的 `OVERLAPPED`。
        let res = unsafe { CancelIoEx(handle, optr) };
        if res == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                return Err(err);
            }
        }
        Ok(())
    }
}

/// 将一批已满足 4KB 地址与长度对齐的缓冲区通过 Windows `WriteFileGather` 完整写入 `direct_file`。
///
/// 无论成功或失败，均通过 [`BufResult`] 原样归还 `buffers`，避免泄漏池化 [`PinData`](crate::page_alloc::freeze_vec::PinData)。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn write_gather_all_at(
    direct_file: &File,
    buffers: Vec<WriteBuf>,
    start_pos: u64,
) -> BufResult<(), Vec<WriteBuf>> {
    let (res, buffers, _scratch) =
        write_gather_all_at_with_scratch(direct_file, buffers, start_pos, Vec::new()).await;
    BufResult(res, buffers)
}

/// 与 [`write_gather_all_at`] 语义一致，额外支持外部复用 `segments` 暂存数组以消除重复堆分配。
///
/// 返回 `(结果, 原样归还的 buffers, 可复用的 segments 暂存数组)`。
pub(crate) async fn write_gather_all_at_with_scratch(
    direct_file: &File,
    buffers: Vec<WriteBuf>,
    start_pos: u64,
    mut segments: Vec<FILE_SEGMENT_ELEMENT>,
) -> (io::Result<()>, Vec<WriteBuf>, Vec<FILE_SEGMENT_ELEMENT>) {
    if buffers.is_empty() {
        return (Ok(()), buffers, segments);
    }

    // `WriteFileGather` 要求每个段元素大小严格等于系统页大小；若运行在非 4KB 页系统上则平滑降级
    let os_page_size = system_page_size();
    if os_page_size != PAGE_SIZE {
        return (
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("系统内存页大小 {os_page_size} 与 4KB 对齐页不匹配，跳过 WriteFileGather"),
            )),
            buffers,
            segments,
        );
    }

    if !start_pos.is_multiple_of(PAGE_SIZE as u64) {
        return (
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("WriteFileGather 起始偏移 {start_pos} 未按 4KB 对齐"),
            )),
            buffers,
            segments,
        );
    }

    let mut total_pages: usize = 0;
    for buf in &buffers {
        if !buf.is_direct_io_ready() {
            return (
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "WriteFileGather 要求所有缓冲区均满足 4KB 地址与长度对齐",
                )),
                buffers,
                segments,
            );
        }
        total_pages += buf.len() / PAGE_SIZE;
    }

    if total_pages == 0 {
        return (Ok(()), buffers, segments);
    }

    // 展开所有 4KB 页指针并追加末尾 64 位全零终止哨兵
    segments.clear();
    segments.reserve(total_pages + 1);
    for buf in &buffers {
        let WriteBuf::Aligned(pin) = buf else {
            unreachable!("is_direct_io_ready 仅在 WriteBuf::Aligned 时为真");
        };
        let mut ptr = pin.as_ptr().cast_mut();
        let mut rem = pin.len();
        while rem >= PAGE_SIZE {
            // 先写 `Alignment: 0` 再写 `Buffer`，保证 32/64 位下联合体高 32 位恒为零且保留指针 provenance
            let mut elem = FILE_SEGMENT_ELEMENT { Alignment: 0 };
            elem.Buffer = ptr.cast();
            segments.push(elem);
            // SAFETY: `rem >= PAGE_SIZE`，`ptr.add(PAGE_SIZE)` 仍在 `pin` 有效内存区间（含尾后指针）内。
            ptr = unsafe { ptr.add(PAGE_SIZE) };
            rem -= PAGE_SIZE;
        }
    }
    segments.push(FILE_SEGMENT_ELEMENT { Alignment: 0 });

    let mut page_idx = 0usize;
    let mut cur_offset = start_pos;
    let mut buffers = buffers;

    while page_idx < total_pages {
        let remaining_pages = total_pages - page_idx;
        let chunk_pages = remaining_pages.min(MAX_GATHER_PAGES);
        let chunk_bytes = chunk_pages * PAGE_SIZE;
        let sentinel_idx = page_idx + chunk_pages;

        // 若本批不是最后一块，临时在 `sentinel_idx` 处写入全零哨兵，提交返回后再恢复原指针
        let saved_elem = segments[sentinel_idx];
        let patched_sentinel = sentinel_idx < total_pages;
        if patched_sentinel {
            segments[sentinel_idx] = FILE_SEGMENT_ELEMENT { Alignment: 0 };
        }

        let op = WriteFileGatherAt {
            fd: direct_file.to_shared_fd(),
            offset: cur_offset,
            buffers,
            segments,
            segment_start: page_idx,
            total_bytes: chunk_bytes as u32,
        };

        let BufResult(res, op) = compio::runtime::submit(op).await;
        buffers = op.buffers;
        segments = op.segments;

        if patched_sentinel {
            segments[sentinel_idx] = saved_elem;
        }

        match res {
            Ok(written) => {
                if written == 0 {
                    return (
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "WriteFileGather 返回 0 字节写入",
                        )),
                        buffers,
                        segments,
                    );
                }
                if written > chunk_bytes || !written.is_multiple_of(PAGE_SIZE) {
                    return (
                        Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "WriteFileGather 返回非预期写入长度 {written}（期望 4KB 对齐且不超过 {chunk_bytes}）"
                            ),
                        )),
                        buffers,
                        segments,
                    );
                }
                page_idx += written / PAGE_SIZE;
                cur_offset += written as u64;
            }
            Err(err) => {
                return (Err(err), buffers, segments);
            }
        }
    }

    (Ok(()), buffers, segments)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::cell::UnsafeCell;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use compio::fs::OpenOptions;

    use crate::page_alloc::MemPool;
    use crate::page_alloc::freeze_vec::PinData;
    use crate::write_client::handle_client::{GatherScratch, write_batches_and_recycle};

    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;

    fn make_pattern_page(len: usize, seed: u8) -> (PinData, Vec<u8>) {
        let mut raw = vec![0u8; len];
        for (idx, b) in raw.iter_mut().enumerate() {
            *b = seed.wrapping_add(((idx * 31) ^ (idx >> 7)) as u8);
        }
        let mut pin = PinData::new(len);
        assert!(pin.try_extend_from_slice(&raw));
        (pin, raw)
    }

    async fn open_pair(path: &std::path::Path, file_size: u64) -> (File, File) {
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(path)
            .await
            .unwrap();
        file.set_len(file_size).await.unwrap();
        let direct_file = OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING)
            .open(path)
            .await
            .unwrap();
        (file, direct_file)
    }

    #[compio::test]
    async fn write_gather_single_page_multi_block_and_over_4mib_roundtrip() {
        let tmp_path = std::env::temp_dir().join(format!(
            "dtool_win_gather_roundtrip_{}.bin",
            std::process::id()
        ));

        // 布局：4KB 单页 + 16×64KB (1 MiB) + 70×64KB + 4KB (> 4 MiB 触发分批哨兵切换)
        let single_len = PAGE_SIZE;
        let mid_blocks = 16usize;
        let block_size = 64 * 1024;
        let mid_len = mid_blocks * block_size;
        let big_blocks = 70usize;
        let big_len = big_blocks * block_size + PAGE_SIZE;
        let total_len = single_len + mid_len + big_len;

        let (file, direct_file) = open_pair(&tmp_path, total_len as u64).await;
        let mut expected = Vec::with_capacity(total_len);
        let mut scratch = Vec::new();

        // 1. 单页 4KB 写入（偏移 0）
        let (p0, raw0) = make_pattern_page(single_len, 0x11);
        expected.extend_from_slice(&raw0);
        let (res, bufs, s) = compio::time::timeout(
            Duration::from_secs(5),
            write_gather_all_at_with_scratch(&direct_file, vec![WriteBuf::Aligned(p0)], 0, scratch),
        )
        .await
        .expect("单页 WriteFileGather 不得挂起");
        res.unwrap();
        assert_eq!(bufs.len(), 1);
        scratch = s;

        // 2. 16×64KB = 1 MiB 多块批量写入（偏移 4096）
        let mut mid_bufs = Vec::with_capacity(mid_blocks);
        for i in 0..mid_blocks {
            let (p, raw) = make_pattern_page(block_size, 0x30u8.wrapping_add(i as u8));
            expected.extend_from_slice(&raw);
            mid_bufs.push(WriteBuf::Aligned(p));
        }
        let (res, bufs, s) = compio::time::timeout(
            Duration::from_secs(5),
            write_gather_all_at_with_scratch(&direct_file, mid_bufs, single_len as u64, scratch),
        )
        .await
        .expect("16×64KB WriteFileGather 不得挂起");
        res.unwrap();
        assert_eq!(bufs.len(), mid_blocks);
        scratch = s;

        // 3. > 4 MiB 超大批次（70×64KB + 4KB = 4591616B），检验 MAX_GATHER_BYTES 分批与哨兵恢复
        let mut big_bufs = Vec::with_capacity(big_blocks + 1);
        for i in 0..big_blocks {
            let (p, raw) = make_pattern_page(block_size, 0x80u8.wrapping_add(i as u8));
            expected.extend_from_slice(&raw);
            big_bufs.push(WriteBuf::Aligned(p));
        }
        let (p_last, raw_last) = make_pattern_page(PAGE_SIZE, 0xFE);
        expected.extend_from_slice(&raw_last);
        big_bufs.push(WriteBuf::Aligned(p_last));

        let (res, bufs, _s) = compio::time::timeout(
            Duration::from_secs(10),
            write_gather_all_at_with_scratch(
                &direct_file,
                big_bufs,
                (single_len + mid_len) as u64,
                scratch,
            ),
        )
        .await
        .expect("> 4 MiB WriteFileGather 不得挂起");
        res.unwrap();
        assert_eq!(bufs.len(), big_blocks + 1);

        file.sync_data().await.unwrap();
        drop(direct_file);
        drop(file);

        let on_disk = std::fs::read(&tmp_path).unwrap();
        assert_eq!(on_disk.len(), expected.len());
        assert_eq!(on_disk, expected);

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[compio::test]
    async fn write_gather_rejects_unaligned_inputs_and_returns_buffers() {
        let tmp_path = std::env::temp_dir().join(format!(
            "dtool_win_gather_invalid_{}.bin",
            std::process::id()
        ));
        let (file, direct_file) = open_pair(&tmp_path, 16384).await;

        // 空批次直接成功
        let BufResult(res, bufs) = write_gather_all_at(&direct_file, Vec::new(), 0).await;
        res.unwrap();
        assert!(bufs.is_empty());

        // 非 4KB 对齐偏移必须报错且原样归还缓冲区
        let (p1, _) = make_pattern_page(PAGE_SIZE, 0x22);
        let BufResult(res, bufs) =
            write_gather_all_at(&direct_file, vec![WriteBuf::Aligned(p1)], 123).await;
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(bufs.len(), 1);

        // 非对齐长度 PinData 必须报错且原样归还缓冲区
        let (p2, _) = make_pattern_page(PAGE_SIZE + 17, 0x33);
        let BufResult(res, bufs) =
            write_gather_all_at(&direct_file, vec![WriteBuf::Aligned(p2)], 0).await;
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(bufs.len(), 1);

        // 普通 Vec 必须报错且原样归还缓冲区
        let BufResult(res, bufs) =
            write_gather_all_at(&direct_file, vec![WriteBuf::Vec(vec![0xAAu8; PAGE_SIZE])], 0)
                .await;
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(bufs.len(), 1);

        drop(direct_file);
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[compio::test]
    async fn write_batches_and_recycle_mixed_gather_tail_and_fallback_zero_leak() {
        let tmp_path = std::env::temp_dir().join(format!(
            "dtool_win_gather_mixed_{}.bin",
            std::process::id()
        ));
        let block_size = 64 * 1024;
        let gather_blocks = 8usize;
        let tail_aligned = PAGE_SIZE;
        let tail_rem = 777usize;
        let vec_len = 1234usize;
        let total_len = gather_blocks * block_size + tail_aligned + tail_rem + vec_len;

        let (mut file, mut direct_file) = open_pair(&tmp_path, total_len as u64).await;
        let mem_pool = UnsafeCell::new(MemPool::new_with_capacity(4, block_size));
        let mut scratch = GatherScratch::new();

        let mut expected = Vec::with_capacity(total_len);
        let mut bufs = Vec::new();
        for i in 0..gather_blocks {
            let mut p = unsafe { (&mut *mem_pool.get()).aligned_page_with_capacity(block_size) };
            let raw: Vec<u8> = (0..block_size)
                .map(|j| (i as u8).wrapping_add((j * 13) as u8))
                .collect();
            assert!(p.try_extend_from_slice(&raw));
            expected.extend_from_slice(&raw);
            bufs.push(WriteBuf::Aligned(p));
        }
        // 带非 4KB 尾块的 4KB 对齐页（分支 B）
        {
            let mut p = unsafe { (&mut *mem_pool.get()).aligned_page_with_capacity(block_size) };
            let raw: Vec<u8> = (0..(tail_aligned + tail_rem))
                .map(|j| 0xA5u8.wrapping_add((j * 7) as u8))
                .collect();
            assert!(p.try_extend_from_slice(&raw));
            expected.extend_from_slice(&raw);
            bufs.push(WriteBuf::Aligned(p));
        }
        // 普通 Vec 尾块（分支 C）
        {
            let mut v = unsafe { (&mut *mem_pool.get()).new_buffer() };
            let raw: Vec<u8> = (0..vec_len).map(|j| (j & 0xFF) as u8).collect();
            v.extend_from_slice(&raw);
            expected.extend_from_slice(&raw);
            bufs.push(WriteBuf::Vec(v));
        }

        unsafe {
            write_batches_and_recycle(
                &mut file,
                Some(&mut direct_file),
                0,
                bufs,
                &mem_pool,
                &mut scratch,
            )
            .await
            .unwrap();
        }
        file.sync_data().await.unwrap();

        let aligned_idle = unsafe { (&*mem_pool.get()).aligned_idle_count() };
        assert_eq!(
            aligned_idle,
            gather_blocks + 1,
            "所有 4KB 对齐页落盘后必须全部归还 MemPool::aligned_pages"
        );
        let vec_idle = unsafe { (&*mem_pool.get()).idle_count() };
        assert_eq!(vec_idle, 4, "常规 Vec 缓冲必须全部归还 MemPool");

        drop(direct_file);
        drop(file);
        assert_eq!(std::fs::read(&tmp_path).unwrap(), expected);

        // 额外验证降级路径：向 `direct_file` 传入未开启 `FILE_FLAG_NO_BUFFERING` 的普通句柄，
        // `WriteFileGather` 会返回 `ERROR_INVALID_PARAMETER`，`write_batches_and_recycle` 必须无缝降级至普通句柄并零泄漏。
        let fb_path = std::env::temp_dir().join(format!(
            "dtool_win_gather_fallback_{}.bin",
            std::process::id()
        ));
        let mut fb_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(&fb_path)
            .await
            .unwrap();
        let mut fake_direct = fb_file.clone();
        let mut fb_bufs = Vec::new();
        let mut fb_expected = Vec::new();
        for i in 0..4usize {
            let mut p = unsafe { (&mut *mem_pool.get()).aligned_page_with_capacity(block_size) };
            let raw = vec![0x40u8 + i as u8; block_size];
            assert!(p.try_extend_from_slice(&raw));
            fb_expected.extend_from_slice(&raw);
            fb_bufs.push(WriteBuf::Aligned(p));
        }

        unsafe {
            write_batches_and_recycle(
                &mut fb_file,
                Some(&mut fake_direct),
                0,
                fb_bufs,
                &mem_pool,
                &mut scratch,
            )
            .await
            .unwrap();
        }
        fb_file.sync_data().await.unwrap();
        drop(fake_direct);
        drop(fb_file);

        assert_eq!(
            unsafe { (&*mem_pool.get()).aligned_idle_count() },
            gather_blocks + 1,
            "降级重放路径同样不得泄漏任何对齐页"
        );
        assert_eq!(std::fs::read(&fb_path).unwrap(), fb_expected);

        let _ = std::fs::remove_file(&tmp_path);
        let _ = std::fs::remove_file(&fb_path);
    }

    #[compio::test]
    async fn write_gather_cancel_safety_drop_while_in_flight() {
        let tmp_path = std::env::temp_dir().join(format!(
            "dtool_win_gather_cancel_{}.bin",
            std::process::id()
        ));
        let batch_blocks = 32usize;
        let block_size = 64 * 1024;
        let total_len = batch_blocks * block_size;
        let (file, direct_file) = open_pair(&tmp_path, total_len as u64).await;

        let mut cancelled_pending = 0usize;
        for round in 0..8usize {
            let mut bufs = Vec::with_capacity(batch_blocks);
            for i in 0..batch_blocks {
                let (p, _) =
                    make_pattern_page(block_size, (round as u8).wrapping_mul(17).wrapping_add(i as u8));
                bufs.push(WriteBuf::Aligned(p));
            }
            {
                let mut fut = pin!(write_gather_all_at(&direct_file, bufs, 0));
                let waker = Waker::noop();
                let mut cx = Context::from_waker(waker);
                if matches!(fut.as_mut().poll(&mut cx), Poll::Pending) {
                    cancelled_pending += 1;
                }
                // 离开作用域直接 Drop 正在 IOCP 在途的 Future，触发 `CancelIoEx` 并由 `compio` 排干后安全释放
            }
        }

        // 让运行时排干可能仍在途的取消完成包，随后执行一次完整落盘并校验数据完好无损
        compio::time::sleep(Duration::from_millis(20)).await;

        let mut final_bufs = Vec::with_capacity(batch_blocks);
        let mut expected = Vec::with_capacity(total_len);
        for i in 0..batch_blocks {
            let (p, raw) = make_pattern_page(block_size, 0xC0u8.wrapping_add(i as u8));
            expected.extend_from_slice(&raw);
            final_bufs.push(WriteBuf::Aligned(p));
        }
        let BufResult(res, returned) = compio::time::timeout(
            Duration::from_secs(5),
            write_gather_all_at(&direct_file, final_bufs, 0),
        )
        .await
        .expect("取消压力后后续 WriteFileGather 不得挂起");
        res.unwrap();
        assert_eq!(returned.len(), batch_blocks);

        file.sync_data().await.unwrap();
        drop(direct_file);
        drop(file);

        let on_disk = std::fs::read(&tmp_path).unwrap();
        assert_eq!(on_disk, expected);
        let _ = cancelled_pending;
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[compio::test]
    #[ignore = "手工性能对比基准：运行 cargo test --release --lib bench_windows_direct_io_write_throughput -- --ignored --nocapture"]
    async fn bench_windows_direct_io_write_throughput() {
        use std::time::Instant;

        use compio::io::AsyncWriteAtExt;

        use crate::page_alloc::io_vector::IoVector;

        const TOTAL_BYTES: usize = 128 * 1024 * 1024;
        const BATCH_BYTES: usize = 1024 * 1024;
        const BLOCK_BYTES: usize = 64 * 1024;
        const BLOCKS_PER_BATCH: usize = BATCH_BYTES / BLOCK_BYTES;
        const ROUNDS: usize = TOTAL_BYTES / BATCH_BYTES;

        let mib = TOTAL_BYTES as f64 / (1024.0 * 1024.0);
        let base = std::env::temp_dir();
        let pid = std::process::id();

        // 1. buffered write_all_at (1MB)
        {
            let path = base.join(format!("dtool_bench_buf_1m_{pid}.bin"));
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&path)
                .await
                .unwrap();
            file.set_len(TOTAL_BYTES as u64).await.unwrap();
            let mut buf = vec![0x5Au8; BATCH_BYTES];
            let t0 = Instant::now();
            for r in 0..ROUNDS {
                let BufResult(res, b) = file.write_all_at(buf, (r * BATCH_BYTES) as u64).await;
                res.unwrap();
                buf = b;
            }
            let write_ms = t0.elapsed().as_secs_f64() * 1000.0;
            file.sync_data().await.unwrap();
            let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "buffered write_all_at (1MB): write={write_ms:.2} ms ({:.1} MiB/s), +sync={total_ms:.2} ms ({:.1} MiB/s)",
                mib / (write_ms / 1000.0),
                mib / (total_ms / 1000.0),
            );
            drop(file);
            let _ = std::fs::remove_file(&path);
        }

        // 2. DirectIO write_all_at (1MB aligned)
        {
            let path = base.join(format!("dtool_bench_dio_1m_{pid}.bin"));
            let (file, mut direct_file) = open_pair(&path, TOTAL_BYTES as u64).await;
            let mut pin = PinData::new_zeroed(BATCH_BYTES);
            unsafe { compio::buf::SetLen::set_len(&mut pin, BATCH_BYTES) };
            let t0 = Instant::now();
            for r in 0..ROUNDS {
                let BufResult(res, p) = direct_file
                    .write_all_at(pin, (r * BATCH_BYTES) as u64)
                    .await;
                res.unwrap();
                pin = p;
            }
            let write_ms = t0.elapsed().as_secs_f64() * 1000.0;
            file.sync_data().await.unwrap();
            let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "DirectIO write_all_at (1MB aligned): write={write_ms:.2} ms ({:.1} MiB/s), +sync={total_ms:.2} ms ({:.1} MiB/s)",
                mib / (write_ms / 1000.0),
                mib / (total_ms / 1000.0),
            );
            drop(direct_file);
            drop(file);
            let _ = std::fs::remove_file(&path);
        }

        // 3. DirectIO write_vectored_all_at (16×64KB, 旧路径)
        {
            let path = base.join(format!("dtool_bench_dio_vec16x64k_{pid}.bin"));
            let (file, mut direct_file) = open_pair(&path, TOTAL_BYTES as u64).await;
            let mut bufs: Vec<WriteBuf> = (0..BLOCKS_PER_BATCH)
                .map(|_| {
                    let mut p = PinData::new_zeroed(BLOCK_BYTES);
                    unsafe { compio::buf::SetLen::set_len(&mut p, BLOCK_BYTES) };
                    WriteBuf::Aligned(p)
                })
                .collect();
            let t0 = Instant::now();
            for r in 0..ROUNDS {
                let io_vec = IoVector::with_len(bufs, BATCH_BYTES);
                let BufResult(res, io_vec) = direct_file
                    .write_vectored_all_at(io_vec, (r * BATCH_BYTES) as u64)
                    .await;
                res.unwrap();
                bufs = io_vec.into_buffers();
            }
            let write_ms = t0.elapsed().as_secs_f64() * 1000.0;
            file.sync_data().await.unwrap();
            let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "DirectIO write_vectored_all_at (16x64KB): write={write_ms:.2} ms ({:.1} MiB/s), +sync={total_ms:.2} ms ({:.1} MiB/s)",
                mib / (write_ms / 1000.0),
                mib / (total_ms / 1000.0),
            );
            drop(direct_file);
            drop(file);
            let _ = std::fs::remove_file(&path);
        }

        // 4. DirectIO WriteFileGather (16×64KB, 新路径)
        {
            let path = base.join(format!("dtool_bench_dio_gather16x64k_{pid}.bin"));
            let (file, direct_file) = open_pair(&path, TOTAL_BYTES as u64).await;
            let mut bufs: Vec<WriteBuf> = (0..BLOCKS_PER_BATCH)
                .map(|_| {
                    let mut p = PinData::new_zeroed(BLOCK_BYTES);
                    unsafe { compio::buf::SetLen::set_len(&mut p, BLOCK_BYTES) };
                    WriteBuf::Aligned(p)
                })
                .collect();
            let mut scratch = Vec::new();
            let t0 = Instant::now();
            for r in 0..ROUNDS {
                let (res, b, s) = write_gather_all_at_with_scratch(
                    &direct_file,
                    bufs,
                    (r * BATCH_BYTES) as u64,
                    scratch,
                )
                .await;
                res.unwrap();
                bufs = b;
                scratch = s;
            }
            let write_ms = t0.elapsed().as_secs_f64() * 1000.0;
            file.sync_data().await.unwrap();
            let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "DirectIO WriteFileGather (16x64KB): write={write_ms:.2} ms ({:.1} MiB/s), +sync={total_ms:.2} ms ({:.1} MiB/s)",
                mib / (write_ms / 1000.0),
                mib / (total_ms / 1000.0),
            );
            drop(direct_file);
            drop(file);
            let _ = std::fs::remove_file(&path);
        }
    }
}
