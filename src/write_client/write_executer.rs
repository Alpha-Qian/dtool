//! 后台集中式写入执行协程。
//!
//! 消费 [`WriteChannel::flush_quene`] 中待刷盘的 [`WriteHandle`]，
//! 执行异步定位向量化写入（`write_vectored_all_at`），并将已写入的缓冲区批量归还 [`MemPool`]。

use std::cell::UnsafeCell;
use std::rc::Rc;

use crate::page_alloc::MemPool;
use crate::write_client::handle_client::{
    HandleClient, HandleState, WriteChannel, WriterCore, write_batches_and_recycle,
};

/// 持续运行的后台写入协程，直至 [`WriteChannel::shutdown`] 被置位且队列清空后退出。
pub(crate) async fn execute_forever(
    writer: Rc<WriterCore>,
    mem_pool: Rc<UnsafeCell<MemPool>>,
) {
    // SAFETY: 由单线程 `compio` 运行时调度，所有 `UnsafeCell` 借用均严格限制在同步代码块内。
    unsafe {
        execute_until_shutdown(&writer.handles, &writer.channel, &mem_pool).await;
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
            // 同步校验状态并取出待写入批次，切入 `Writing`，立即释放 `UnsafeCell` 借用
            let job = {
                // SAFETY: 单线程同步访问 `HandleClient`，块结束即释放借用。
                let hc = unsafe { &mut *handles.get() };
                if let Some(handle) = hc.handlers.get_mut(handle_index) {
                    if !matches!(handle.state, HandleState::Queued) {
                        None
                    } else if handle.total_len == 0 {
                        handle.state = HandleState::Idle;
                        None
                    } else {
                        handle.state = HandleState::Writing { requeued: false };
                        let pos = handle.position;
                        let batch_len = handle.total_len;
                        let bufs = handle.write_advance();
                        hc.total_len = hc.total_len.saturating_sub(batch_len);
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

            // 根据当前状态机变体完成落盘后转换（推进状态、记录错误、唤醒收尾协程或清理已取消句柄）
            {
                // SAFETY: 单线程同步更新 `WriteHandle` 状态机。
                let hc = unsafe { &mut *handles.get() };
                if let Some(handle) = hc.handlers.get_mut(handle_index) {
                    let prev = std::mem::replace(&mut handle.state, HandleState::Idle);
                    match prev {
                        HandleState::Writing { requeued } => {
                            handle.state = match res {
                                Err(e) => HandleState::Failed(e),
                                Ok(()) if requeued => HandleState::Queued,
                                Ok(()) => HandleState::Idle,
                            };
                        }
                        HandleState::Closing(waker) => {
                            handle.state = match res {
                                Err(e) => HandleState::Failed(e),
                                Ok(()) => HandleState::Idle,
                            };
                            if let Some(w) = waker {
                                w.wake();
                            }
                        }
                        HandleState::Aborted => {
                            let dead = hc.handlers.remove(handle_index);
                            hc.total_len = hc.total_len.saturating_sub(dead.total_len);
                            // SAFETY: `mem_pool` 与 `handles` 指向不同对象，单线程同步归还残留缓冲。
                            unsafe { (&mut *mem_pool.get()).extend(dead.vector_iobuf) };
                        }
                        other @ (HandleState::Idle
                        | HandleState::Queued
                        | HandleState::Failed(_)) => {
                            debug_assert!(false, "在途写入结束时遇到非法状态");
                            handle.state = other;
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
            let writer = Rc::new(WriterCore::new(4096));

            let writer_task = compio::runtime::spawn(execute_forever(
                Rc::clone(&writer),
                Rc::clone(&pool),
            ));

            // 注册两个指向不同 4KB 偏移的写入句柄
            let (h0, h1) = unsafe {
                let hc = &mut *writer.handles.get();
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
                unsafe {
                    push_buffer_and_maybe_wake(&writer.handles, &writer.channel, &pool, h0, b)
                        .unwrap()
                };
            }
            for chunk in payload1.chunks(4096) {
                let mut b = unsafe { (&mut *pool.get()).new_buffer() };
                b.extend_from_slice(chunk);
                unsafe {
                    push_buffer_and_maybe_wake(&writer.handles, &writer.channel, &pool, h1, b)
                        .unwrap()
                };
            }

            unsafe {
                flush_and_close_handle(&writer.handles, &writer.channel, &pool, h0)
                    .await
                    .unwrap();
                flush_and_close_handle(&writer.handles, &writer.channel, &pool, h1)
                    .await
                    .unwrap();
                (&mut *writer.channel.get()).request_shutdown();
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
            // 故意设置极大刷盘字节阈值，检验超过 MAX_IOV_BUFFERS_PER_BATCH 块时的分批提交与触发
            let writer = Rc::new(WriterCore::new(64 * 1024 * 1024));

            let writer_task = compio::runtime::spawn(execute_forever(
                Rc::clone(&writer),
                Rc::clone(&pool),
            ));

            // 1. 验证 WriteHandleGuard 异常 Drop 自动回收句柄与缓冲
            {
                let guard = WriteHandleGuard::new(&writer, &pool, file.clone(), 0);
                let mut b = unsafe { (&mut *pool.get()).new_buffer() };
                b.extend_from_slice(&[0x55u8; 4096]);
                unsafe {
                    push_buffer_and_maybe_wake(
                        &writer.handles,
                        &writer.channel,
                        &pool,
                        guard.index(),
                        b,
                    )
                    .unwrap()
                };
                // 不调用 close，直接 Drop 模拟协程取消
            }
            let (remaining_handles, remaining_buffered) = unsafe {
                let hc = &*writer.handles.get();
                (hc.handlers.len(), hc.total_buffered_len())
            };
            assert_eq!(remaining_handles, 0, "取消 Drop 后句柄必须被立即清理");
            assert_eq!(remaining_buffered, 0, "取消 Drop 后全局缓冲统计必须归零");

            // 2. 验证超过 MAX_IOV_BUFFERS_PER_BATCH 个缓冲块的分批落盘正确性
            let guard = WriteHandleGuard::new(&writer, &pool, file.clone(), 0);
            let total_blocks = MAX_IOV_BUFFERS_PER_BATCH + 10;
            for i in 0..total_blocks {
                let mut b = unsafe { (&mut *pool.get()).new_buffer() };
                b.extend_from_slice(&[(i & 0xFF) as u8; 4096]);
                unsafe {
                    push_buffer_and_maybe_wake(
                        &writer.handles,
                        &writer.channel,
                        &pool,
                        guard.index(),
                        b,
                    )
                    .unwrap()
                };
            }
            guard.flush_and_close().await.unwrap();

            unsafe { (&mut *writer.channel.get()).request_shutdown() };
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

    #[test]
    fn handle_state_machine_handles_requeue_failed_and_cancel_while_closing() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let rt = compio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let tmp_path = std::env::temp_dir().join(format!(
                "dtool_handle_state_machine_test_{}.bin",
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

            let pool = Rc::new(UnsafeCell::new(MemPool::new_with_capacity(8, 4096)));
            let writer = Rc::new(WriterCore::new(4096));

            // 1. 验证在 Writing 态继续推入数据只触发一次 requeued=true 并入队一次
            let guard = WriteHandleGuard::new(&writer, &pool, file.clone(), 0);
            let idx = guard.index();
            unsafe {
                (&mut *writer.handles.get()).handlers[idx].state =
                    HandleState::Writing { requeued: false };
            }
            for _ in 0..2 {
                let mut b = unsafe { (&mut *pool.get()).new_buffer() };
                b.extend_from_slice(&[0xABu8; 4096]);
                unsafe {
                    push_buffer_and_maybe_wake(&writer.handles, &writer.channel, &pool, idx, b)
                        .unwrap()
                };
            }
            unsafe {
                let hc = &*writer.handles.get();
                let ch = &*writer.channel.get();
                assert!(matches!(
                    hc.handlers[idx].state,
                    HandleState::Writing { requeued: true }
                ));
                assert_eq!(ch.flush_quene.len(), 1, "Writing 期间重入队只能触发一次");
            }

            // 2. 验证在 flush_and_close 等待在途写入（Closing 态）期间被外部取消 Drop 时，
            //    状态必须切为 Aborted 而不会因为提前 self.closed=true 导致槽位泄漏
            {
                let mut flush_fut = Box::pin(guard.flush_and_close());
                let waker = Waker::noop();
                let mut cx = Context::from_waker(waker);
                assert!(matches!(flush_fut.as_mut().poll(&mut cx), Poll::Pending));
                unsafe {
                    let hc = &*writer.handles.get();
                    assert!(matches!(hc.handlers[idx].state, HandleState::Closing(Some(_))));
                }
                // 直接 Drop flush_fut 模拟外部取消
            }
            unsafe {
                let hc = &mut *writer.handles.get();
                assert!(
                    matches!(hc.handlers[idx].state, HandleState::Aborted),
                    "Closing 态被取消 Drop 后必须转为 Aborted 交由后台清理"
                );
                // 模拟后台写完后清理 Aborted 句柄并回收残留缓冲
                let dead = hc.handlers.remove(idx);
                hc.total_len = hc.total_len.saturating_sub(dead.total_len);
                (&mut *pool.get()).extend(dead.vector_iobuf);
            }

            // 3. 验证 Failed 态推入新缓冲时返回错误、归还新缓冲并重置为 Idle
            let guard2 = WriteHandleGuard::new(&writer, &pool, file.clone(), 0);
            let idx2 = guard2.index();
            unsafe {
                (&mut *writer.handles.get()).handlers[idx2].state =
                    HandleState::Failed(std::io::Error::other("mock disk error"));
            }
            let mut b = unsafe { (&mut *pool.get()).new_buffer() };
            b.extend_from_slice(&[0xCDu8; 4096]);
            let err = unsafe {
                push_buffer_and_maybe_wake(&writer.handles, &writer.channel, &pool, idx2, b)
            }
            .unwrap_err();
            assert_eq!(err.to_string(), "mock disk error");
            unsafe {
                assert!(matches!(
                    (&*writer.handles.get()).handlers[idx2].state,
                    HandleState::Idle
                ));
            }
            drop(guard2);

            let idle = unsafe { (&*pool.get()).idle_count() };
            assert!(idle >= 8, "期望所有池化缓冲均已归还，当前空闲数: {idle}");
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
        });
    }
}
