//! 后台集中式写入执行协程。
//!
//! 消费 [`WriteChannel::flush_quene`] 中待刷盘的 [`WriteHandle`]，
//! 执行异步定位向量化写入（`write_vectored_all_at`），并将已写入的缓冲区批量归还 [`MemPool`]。

use std::cell::UnsafeCell;
use std::rc::Rc;

use crate::page_alloc::MemPool;
use crate::write_client::handle_client::{HandleClient, WriteChannel, write_batches_and_recycle};

/// 持续运行的后台写入协程，直至 [`WriteChannel::shutdown`] 被置位且队列清空后退出。
pub(crate) async fn execute_forever(
    handles: Rc<UnsafeCell<HandleClient>>,
    channel: Rc<UnsafeCell<WriteChannel>>,
    mem_pool: Rc<UnsafeCell<MemPool>>,
) {
    // SAFETY: 由单线程 `compio` 运行时调度，所有 `UnsafeCell` 借用均严格限制在同步代码块内。
    unsafe {
        execute_until_shutdown(&handles, &channel, &mem_pool).await;
    }
}

/// 在借用的共享状态上运行写入循环，直至收到关闭信号且所有已入队句柄处理完毕。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 运行时中执行，且无其他协程跨 `.await` 持有这些 `UnsafeCell` 的可变借用。
pub(crate) async unsafe fn execute_until_shutdown(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    mem_pool: &UnsafeCell<MemPool>,
) {
    loop {
        let (mut write_quene, shutdown) = {
            // SAFETY: 单线程同步取出待刷盘队列与关闭标志，块结束即释放借用。
            let ch = unsafe { &mut *channel.get() };
            (ch.take_wirte_quene(), ch.shutdown)
        };

        if write_quene.is_empty() {
            if shutdown {
                break;
            }
            // SAFETY: 单线程下休眠等待 `writer_waker` 唤醒。
            unsafe { WriteChannel::wait_on_channel(channel).await };
            continue;
        }

        for handle_index in write_quene.drain(..) {
            // 同步取出待写入批次并递增在途计数，立即释放 `UnsafeCell` 借用
            let job = {
                // SAFETY: 单线程同步访问 `HandleClient`，块结束即释放借用。
                let hc = unsafe { &mut *handles.get() };
                if let Some(handle) = hc.handlers.get_mut(handle_index) {
                    if !handle.queued
                        || handle.closing
                        || handle.last_error.is_some()
                        || handle.total_len == 0
                    {
                        handle.queued = false;
                        None
                    } else {
                        handle.queued = false;
                        let pos = handle.position;
                        let batch_len = handle.total_len;
                        let bufs = handle.write_advance();
                        hc.total_len = hc.total_len.saturating_sub(batch_len);
                        handle.in_flight_writes += 1;
                        Some((handle.file.clone(), pos, bufs, batch_len))
                    }
                } else {
                    None
                }
            };

            let Some((mut file, pos, bufs, _batch_len)) = job else {
                continue;
            };

            // 跨越 `.await` 执行分批定位向量化写入并立即归还所有缓冲区，期间不持有任何 `UnsafeCell` 引用
            // SAFETY: 单线程运行时分批落盘并回收池化缓冲。
            let res = unsafe { write_batches_and_recycle(&mut file, pos, bufs, mem_pool).await };

            // 更新在途计数、记录错误并唤醒等待关闭的流协程（或清理因异步取消而滞留的句柄）
            {
                // SAFETY: 单线程同步更新 `WriteHandle` 状态。
                let hc = unsafe { &mut *handles.get() };
                if let Some(handle) = hc.handlers.get_mut(handle_index) {
                    handle.in_flight_writes = handle.in_flight_writes.saturating_sub(1);
                    if let Err(e) = res
                        && handle.last_error.is_none()
                    {
                        handle.last_error = Some(e);
                    }
                    if handle.in_flight_writes == 0 {
                        if handle.aborted_on_drop {
                            let dead = hc.handlers.remove(handle_index);
                            hc.total_len = hc.total_len.saturating_sub(dead.total_len);
                            // SAFETY: `mem_pool` 与 `handles` 指向不同对象，单线程同步归还残留缓冲。
                            unsafe { (&mut *mem_pool.get()).extend(dead.vector_iobuf) };
                        } else if let Some(waker) = handle.close_waker.take() {
                            waker.wake();
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write_client::handle_client::{
        MAX_IOV_BUFFERS_PER_BATCH, WriteHandleGuard, flush_and_close_handle,
        push_buffer_and_maybe_wake,
    };
    use compio::fs::OpenOptions;

    #[test]
    fn centralized_vectored_writer_flushes_multiple_handles_and_recycles_buffers() {
        let rt = compio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let tmp_path = std::env::temp_dir().join(format!(
                "dtool_write_executer_test_{}.bin",
                std::process::id()
            ));
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .read(true)
                .open(&tmp_path)
                .await
                .unwrap();
            file.set_len(16384).await.unwrap();

            let pool = Rc::new(UnsafeCell::new(MemPool::new_with_capacity(8, 4096)));
            let handles = Rc::new(UnsafeCell::new(HandleClient::new()));
            let channel = Rc::new(UnsafeCell::new(WriteChannel::with_flush_size(4096)));

            let writer_task = compio::runtime::spawn(execute_forever(
                Rc::clone(&handles),
                Rc::clone(&channel),
                Rc::clone(&pool),
            ));

            // 注册两个指向不同 4KB 偏移的写入句柄
            let (h0, h1) = unsafe {
                let hc = &mut *handles.get();
                (hc.new_handle(file.clone(), 0), hc.new_handle(file.clone(), 8192))
            };

            let mut payload0 = vec![0xAAu8; 8192];
            let mut payload1 = vec![0xBBu8; 8192];
            payload0[0] = 0x11;
            payload0[8191] = 0x22;
            payload1[0] = 0x33;
            payload1[8191] = 0x44;

            for chunk in payload0.chunks(4096) {
                let mut b = unsafe { (&mut *pool.get()).new_buffer() };
                b.extend_from_slice(chunk);
                unsafe { push_buffer_and_maybe_wake(&handles, &channel, &pool, h0, b).unwrap() };
            }
            for chunk in payload1.chunks(4096) {
                let mut b = unsafe { (&mut *pool.get()).new_buffer() };
                b.extend_from_slice(chunk);
                unsafe { push_buffer_and_maybe_wake(&handles, &channel, &pool, h1, b).unwrap() };
            }

            unsafe {
                flush_and_close_handle(&handles, &channel, &pool, h0)
                    .await
                    .unwrap();
                flush_and_close_handle(&handles, &channel, &pool, h1)
                    .await
                    .unwrap();
                (&mut *channel.get()).request_shutdown();
            }

            writer_task.await.unwrap();
            file.sync_all().await.unwrap();
            drop(file);

            // 验证所有缓冲均已归还池中（无泄漏）
            let idle = unsafe { (&*pool.get()).idle_count() };
            assert!(idle >= 8, "期望缓冲区全部归还，当前空闲数: {idle}");

            let on_disk = std::fs::read(&tmp_path).unwrap();
            let mut expected = Vec::with_capacity(16384);
            expected.extend_from_slice(&payload0);
            expected.extend_from_slice(&payload1);
            assert_eq!(on_disk, expected);

            let _ = std::fs::remove_file(&tmp_path);
        });
    }

    #[test]
    fn write_handle_guard_drop_and_large_iov_batch_are_safe() {
        let rt = compio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let tmp_path = std::env::temp_dir().join(format!(
                "dtool_write_guard_batch_test_{}.bin",
                std::process::id()
            ));
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .read(true)
                .open(&tmp_path)
                .await
                .unwrap();

            let pool = Rc::new(UnsafeCell::new(MemPool::new_with_capacity(16, 4096)));
            let handles = Rc::new(UnsafeCell::new(HandleClient::new()));
            // 故意设置极大刷盘字节阈值，检验超过 MAX_IOV_BUFFERS_PER_BATCH 块时的分批提交与触发
            let channel = Rc::new(UnsafeCell::new(WriteChannel::with_flush_size(
                64 * 1024 * 1024,
            )));

            let writer_task = compio::runtime::spawn(execute_forever(
                Rc::clone(&handles),
                Rc::clone(&channel),
                Rc::clone(&pool),
            ));

            // 1. 验证 WriteHandleGuard 异常 Drop 自动回收句柄与缓冲
            {
                let guard = WriteHandleGuard::new(
                    Rc::clone(&handles),
                    Rc::clone(&channel),
                    Rc::clone(&pool),
                    file.clone(),
                    0,
                );
                let mut b = unsafe { (&mut *pool.get()).new_buffer() };
                b.extend_from_slice(&[0x55u8; 4096]);
                unsafe {
                    push_buffer_and_maybe_wake(&handles, &channel, &pool, guard.index(), b).unwrap()
                };
                // 不调用 close，直接 Drop 模拟协程取消
            }
            let (remaining_handles, remaining_buffered) = unsafe {
                let hc = &*handles.get();
                (hc.handlers.len(), hc.total_buffered_len())
            };
            assert_eq!(remaining_handles, 0, "取消 Drop 后句柄必须被立即清理");
            assert_eq!(remaining_buffered, 0, "取消 Drop 后全局缓冲统计必须归零");

            // 2. 验证超过 MAX_IOV_BUFFERS_PER_BATCH 个缓冲块的分批落盘正确性
            let guard = WriteHandleGuard::new(
                Rc::clone(&handles),
                Rc::clone(&channel),
                Rc::clone(&pool),
                file.clone(),
                0,
            );
            let total_blocks = MAX_IOV_BUFFERS_PER_BATCH + 10;
            for i in 0..total_blocks {
                let mut b = unsafe { (&mut *pool.get()).new_buffer() };
                b.extend_from_slice(&[(i & 0xFF) as u8; 4096]);
                unsafe {
                    push_buffer_and_maybe_wake(&handles, &channel, &pool, guard.index(), b).unwrap()
                };
            }
            guard.flush_and_close().await.unwrap();

            unsafe { (&mut *channel.get()).request_shutdown() };
            writer_task.await.unwrap();
            file.sync_all().await.unwrap();
            drop(file);

            let on_disk = std::fs::read(&tmp_path).unwrap();
            assert_eq!(on_disk.len(), total_blocks * 4096);
            assert_eq!(on_disk[0], 0);
            assert_eq!(on_disk[(total_blocks - 1) * 4096], ((total_blocks - 1) & 0xFF) as u8);

            let _ = std::fs::remove_file(&tmp_path);
        });
    }
}
