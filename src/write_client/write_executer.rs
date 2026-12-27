//! 后台集中式写入执行协程。
//!
//! 消费 [`WriteChannel::flush_quene`] 中待刷盘的 [`WriteHandle`]，
//! 执行异步定位向量化写入（`write_vectored_all_at`），并将已写入的缓冲区批量归还 [`MemPool`]。

use std::cell::UnsafeCell;
use std::rc::Rc;

use slab::Slab;

use crate::download::client::ClientInner;
use crate::download::task::Task;
use crate::page_alloc::MemPool;
use crate::write_client::handle_client::{
    GatherScratch, HandleClient, HandleState, WriteChannel, write_batches_and_recycle,
};

/// 持续运行的后台写入协程，通过持有的 `Rc<ClientInner<C, D, H>>` 与写入句柄的 `task_id`
/// 访问对应 `Task` 中的目标文件句柄，直至 [`WriteChannel::shutdown`] 被置位且队列清空后退出。
pub(crate) async fn execute_forever<C, D, H>(client: Rc<ClientInner<C, D, H>>) {
    // SAFETY: 由单线程 `compio` 运行时调度，所有 `UnsafeCell` 借用均严格限制在同步代码块内。
    unsafe {
        execute_until_shutdown(
            &client.writer.handles,
            &client.writer.channel,
            &client.task_client,
            &client.mem_pool,
        )
        .await;
    }
}

/// 在借用的共享状态上运行写入循环，直至收到关闭信号且所有已入队句柄处理完毕。
///
/// # Safety
/// 调用方必须保证在单线程 `compio` 运行时中执行，且无其他协程跨 `.await` 持有这些 `UnsafeCell` 的可变借用。
pub(crate) async unsafe fn execute_until_shutdown(
    handles: &UnsafeCell<HandleClient>,
    channel: &UnsafeCell<WriteChannel>,
    tasks: &UnsafeCell<Slab<Task>>,
    mem_pool: &UnsafeCell<MemPool>,
) {
    let mut gather_scratch = GatherScratch::new();
    loop {
        let (mut write_quene, shutdown) = {
            // SAFETY: 单线程同步取出待刷盘队列与关闭标志，块结束即释放借用。
            let ch = unsafe { &mut *channel.get() };
            (ch.take_wirte_quene(), ch.shutdown)
        };

        if write_quene.is_empty() {
            // 后台文件写入端轮询到队列为空时检查集中缓冲区水位：
            // - 总积压严格小于软上限：顺便唤醒所有因背压挂起的写入句柄；
            // - 总积压仍达到软上限（例如多个句柄各自未满 `suggest_flush_size` 但总和超限，或经低层路径推入）：
            //   主动挑选积压最大的非空 `Idle` 句柄刷盘，彻底杜绝背压死锁。
            let picked_idle = {
                // SAFETY: 单线程同步检查并释放借用。
                let hc = unsafe { &mut *handles.get() };
                if hc.is_over_soft_limit() {
                    let largest_idle = hc
                        .handlers
                        .iter()
                        .filter(|(_, h)| matches!(h.state, HandleState::Idle) && h.total_len > 0)
                        .max_by_key(|(_, h)| h.total_len)
                        .map(|(idx, _)| idx);
                    if let Some(idx) = largest_idle {
                        hc.handlers[idx].state = HandleState::Queued;
                        write_quene.push(idx);
                        true
                    } else {
                        false
                    }
                } else {
                    hc.wake_all_backpressure();
                    false
                }
            };
            if !picked_idle {
                if shutdown {
                    // 退出前唤醒所有可能挂起的背压句柄，防止关机时出现孤儿等待协程
                    // SAFETY: 单线程同步唤醒并立即释放借用。
                    unsafe { (&mut *handles.get()).wake_all_backpressure() };
                    break;
                }
                // SAFETY: 单线程下休眠等待 `writer_waker` 唤醒。
                unsafe { WriteChannel::wait_on_channel(channel).await };
                continue;
            }
        }

        for handle_index in write_quene.drain(..) {
            // 同步校验状态、通过 `task_id` 从 `Slab<Task>` 获取目标 `File` 并取出待写入批次，
            // 切入 `Writing` 后立即释放所有 `UnsafeCell` 借用
            let job = {
                // SAFETY: 单线程同步访问 `HandleClient` 与 `Slab<Task>`，块结束即释放借用。
                let hc = unsafe { &mut *handles.get() };
                let job = if let Some(handle) = hc.handlers.get_mut(handle_index) {
                    if !matches!(handle.state, HandleState::Queued) {
                        None
                    } else if handle.total_len == 0 {
                        handle.state = HandleState::Idle;
                        None
                    } else {
                        // SAFETY: `tasks` 与 `handles` 指向不同对象，单线程同步只读查询目标 `Task`。
                        let task_slab = unsafe { &*tasks.get() };
                        if let Some(task) = task_slab.get(handle.task_id) {
                            handle.state = HandleState::Writing { requeued: false };
                            let file = task.file.clone();
                            let direct_file = task.direct_file.clone();
                            let pos = handle.position;
                            let batch_len = handle.total_len;
                            let bufs = handle.write_advance();
                            hc.total_len = hc.total_len.saturating_sub(batch_len);
                            Some((file, direct_file, pos, bufs, batch_len))
                        } else {
                            // 防御性分支：若任务槽位已不存在，立即回收待写缓冲并记录错误，杜绝 panic 与泄漏
                            let batch_len = handle.total_len;
                            let bufs = handle.write_advance();
                            hc.total_len = hc.total_len.saturating_sub(batch_len);
                            // SAFETY: `mem_pool` 与 `handles`/`tasks` 指向不同对象，单线程同步归还缓冲。
                            unsafe { (&mut *mem_pool.get()).extend_write_bufs(bufs) };
                            handle.state = HandleState::Failed(std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                format!("写入任务槽位 {} 已不存在", handle.task_id),
                            ));
                            handle.wake_backpressure();
                            None
                        }
                    }
                } else {
                    None
                };
                // 只要集中缓冲区总积压已回落至软上限以下，就在本次轮询中顺便唤醒所有挂起的写入句柄
                hc.wake_backpressure_if_below_limit();
                job
            };

            let Some((mut file, mut direct_file, pos, bufs, _batch_len)) = job else {
                continue;
            };

            // 跨越 `.await` 执行分批定位向量化写入（优先 Direct I/O）并立即归还所有缓冲区，期间不持有任何 `UnsafeCell` 引用
            // SAFETY: 单线程运行时分批落盘并回收池化缓冲。
            let res = unsafe {
                write_batches_and_recycle(
                    &mut file,
                    direct_file.as_mut(),
                    pos,
                    bufs,
                    mem_pool,
                    &mut gather_scratch,
                )
                .await
            };
            // 落盘完成后立刻释放局部 `File` 克隆引用，确保唤醒收尾协程前不延长文件句柄生命周期
            drop(direct_file);
            drop(file);

            // 根据当前状态机变体完成落盘后转换（推进状态、记录错误、唤醒收尾协程或清理已取消句柄）
            {
                // SAFETY: 单线程同步更新 `WriteHandle` 状态机。
                let hc = unsafe { &mut *handles.get() };
                if let Some(handle) = hc.handlers.get_mut(handle_index) {
                    let prev = std::mem::replace(&mut handle.state, HandleState::Idle);
                    match prev {
                        HandleState::Writing { requeued } => {
                            let failed = res.is_err();
                            handle.state = match res {
                                Err(e) => HandleState::Failed(e),
                                Ok(()) if requeued => HandleState::Queued,
                                Ok(()) => HandleState::Idle,
                            };
                            if failed {
                                handle.wake_backpressure();
                            }
                        }
                        HandleState::Closing(waker) => {
                            handle.state = match res {
                                Err(e) => HandleState::Failed(e),
                                Ok(()) => HandleState::Idle,
                            };
                            handle.wake_backpressure();
                            if let Some(w) = waker {
                                w.wake();
                            }
                        }
                        HandleState::Aborted => {
                            let mut dead = hc.handlers.remove(handle_index);
                            dead.wake_backpressure();
                            hc.total_len = hc.total_len.saturating_sub(dead.total_len);
                            // SAFETY: `mem_pool` 与 `handles` 指向不同对象，单线程同步归还残留缓冲。
                            unsafe { (&mut *mem_pool.get()).extend_write_bufs(dead.vector_iobuf) };
                        }
                        other @ (HandleState::Idle
                        | HandleState::Queued
                        | HandleState::Failed(_)
                        | HandleState::Poisoned) => {
                            debug_assert!(false, "在途写入结束时遇到非法状态");
                            handle.state = other;
                        }
                    }
                }
                hc.wake_backpressure_if_below_limit();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::client::{Client, DownloadConfig};
    use crate::download::task::ConnectType;
    use crate::transport::interface::{NoopCookie, SystemDns, TcpConnector};
    use crate::utils::type_alias::TaskId;
    use crate::write_client::handle_client::{
        DEFAULT_MAX_BUFFERED_SIZE, MAX_IOV_BUFFERS_PER_BATCH, WriteHandleGuard, WriterCore,
        flush_and_close_handle, push_buffer_and_maybe_wake,
    };
    use compio::fs::{File, OpenOptions};
    use http::Uri;
    use std::time::Duration;

    fn make_test_client_inner_with_limit(
        pool_initial_buffers: usize,
        buffer_size: usize,
        suggest_flush_size: usize,
        max_buffered_size: usize,
    ) -> Rc<ClientInner<NoopCookie, SystemDns, TcpConnector>> {
        Rc::new(ClientInner {
            cookie_jar: UnsafeCell::new(NoopCookie),
            dns: SystemDns,
            connector: TcpConnector,
            task_client: UnsafeCell::new(Slab::new()),
            mem_pool: UnsafeCell::new(MemPool::new_with_capacity(
                pool_initial_buffers,
                buffer_size,
            )),
            writer: WriterCore::new(suggest_flush_size, max_buffered_size),
            config: DownloadConfig::default(),
        })
    }

    fn make_test_client_inner(
        pool_initial_buffers: usize,
        buffer_size: usize,
        suggest_flush_size: usize,
    ) -> Rc<ClientInner<NoopCookie, SystemDns, TcpConnector>> {
        make_test_client_inner_with_limit(
            pool_initial_buffers,
            buffer_size,
            suggest_flush_size,
            DEFAULT_MAX_BUFFERED_SIZE,
        )
    }

    fn insert_test_task(
        client: &ClientInner<NoopCookie, SystemDns, TcpConnector>,
        file: File,
    ) -> TaskId {
        let uri: Uri = "http://127.0.0.1/test.bin".parse().unwrap();
        let task = Task::new(
            0,
            uri.clone(),
            uri,
            None,
            None,
            None,
            None,
            file,
            ConnectType::SingleConnect(0),
        );
        unsafe { (&mut *client.task_client.get()).insert(task) }
    }

    #[compio::test]
    async fn centralized_vectored_writer_flushes_multiple_handles_and_recycles_buffers() {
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

        let client = make_test_client_inner(8, 4096, 4096);
        let task_id = insert_test_task(&client, file.clone());

        let writer_fut = execute_forever(Rc::clone(&client));

        let mut payload0 = vec![0xAAu8; 8192];
        let mut payload1 = vec![0xBBu8; 8192];
        payload0[0] = 0x11;
        payload0[8191] = 0x22;
        payload1[0] = 0x33;
        payload1[8191] = 0x44;

        futures::future::join(writer_fut, async {
            // 注册两个指向同一 `task_id`、不同 4KB 偏移的写入句柄
            let (h0, h1) = unsafe {
                let hc = &mut *client.writer.handles.get();
                (hc.new_handle(task_id, 0), hc.new_handle(task_id, 8192))
            };

            for chunk in payload0.chunks(4096) {
                let mut b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
                b.extend_from_slice(chunk);
                unsafe {
                    push_buffer_and_maybe_wake(
                        &client.writer.handles,
                        &client.writer.channel,
                        &client.mem_pool,
                        h0,
                        b,
                    )
                    .unwrap()
                };
            }
            for chunk in payload1.chunks(4096) {
                let mut b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
                b.extend_from_slice(chunk);
                unsafe {
                    push_buffer_and_maybe_wake(
                        &client.writer.handles,
                        &client.writer.channel,
                        &client.mem_pool,
                        h1,
                        b,
                    )
                    .unwrap()
                };
            }

            unsafe {
                flush_and_close_handle(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.task_client,
                    &client.mem_pool,
                    h0,
                )
                .await
                .unwrap();
                flush_and_close_handle(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.task_client,
                    &client.mem_pool,
                    h1,
                )
                .await
                .unwrap();
                (&mut *client.writer.channel.get()).request_shutdown();
            }
        })
        .await;

        file.sync_all().await.unwrap();
        drop(file);
        unsafe { (&mut *client.task_client.get()).remove(task_id) };

        // 验证所有缓冲均已归还池中（无泄漏）
        let idle = unsafe { (&*client.mem_pool.get()).idle_count() };
        assert!(idle >= 8, "期望缓冲区全部归还，当前空闲数: {idle}");

        let on_disk = std::fs::read(&tmp_path).unwrap();
        let mut expected = Vec::with_capacity(16384);
        expected.extend_from_slice(&payload0);
        expected.extend_from_slice(&payload1);
        assert_eq!(on_disk, expected);

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[compio::test]
    async fn write_handle_guard_drop_and_large_iov_batch_are_safe() {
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

        // 故意设置极大刷盘字节阈值，检验超过 MAX_IOV_BUFFERS_PER_BATCH 块时的分批提交与触发
        let client = make_test_client_inner(16, 4096, 64 * 1024 * 1024);
        let task_id = insert_test_task(&client, file.clone());

        let writer_fut = execute_forever(Rc::clone(&client));
        let total_blocks = MAX_IOV_BUFFERS_PER_BATCH + 10;

        futures::future::join(writer_fut, async {
            // 1. 验证 WriteHandleGuard 异常 Drop 自动回收句柄与缓冲
            {
                let guard = WriteHandleGuard::new(
                    &client.writer,
                    &client.task_client,
                    &client.mem_pool,
                    task_id,
                    0,
                );
                let mut b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
                b.extend_from_slice(&[0x55u8; 4096]);
                unsafe {
                    push_buffer_and_maybe_wake(
                        &client.writer.handles,
                        &client.writer.channel,
                        &client.mem_pool,
                        guard.index(),
                        b,
                    )
                    .unwrap()
                };
                // 不调用 close，直接 Drop 模拟协程取消
            }
            let (remaining_handles, remaining_buffered) = unsafe {
                let hc = &*client.writer.handles.get();
                (hc.handlers.len(), hc.total_buffered_len())
            };
            assert_eq!(remaining_handles, 0, "取消 Drop 后句柄必须被立即清理");
            assert_eq!(remaining_buffered, 0, "取消 Drop 后全局缓冲统计必须归零");

            // 2. 验证超过 MAX_IOV_BUFFERS_PER_BATCH 个缓冲块的分批落盘正确性
            let guard = WriteHandleGuard::new(
                &client.writer,
                &client.task_client,
                &client.mem_pool,
                task_id,
                0,
            );
            for i in 0..total_blocks {
                let mut b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
                b.extend_from_slice(&[(i & 0xFF) as u8; 4096]);
                unsafe {
                    push_buffer_and_maybe_wake(
                        &client.writer.handles,
                        &client.writer.channel,
                        &client.mem_pool,
                        guard.index(),
                        b,
                    )
                    .unwrap()
                };
            }
            guard.flush_and_close().await.unwrap();

            unsafe { (&mut *client.writer.channel.get()).request_shutdown() };
        })
        .await;

        file.sync_all().await.unwrap();
        drop(file);
        unsafe { (&mut *client.task_client.get()).remove(task_id) };

        let on_disk = std::fs::read(&tmp_path).unwrap();
        assert_eq!(on_disk.len(), total_blocks * 4096);
        assert_eq!(on_disk[0], 0);
        assert_eq!(
            on_disk[(total_blocks - 1) * 4096],
            ((total_blocks - 1) & 0xFF) as u8
        );

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[compio::test]
    async fn handle_state_machine_handles_requeue_failed_and_cancel_while_closing() {
        use std::future::Future;
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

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

        let client = make_test_client_inner(8, 4096, 4096);
        let task_id = insert_test_task(&client, file.clone());

        // 1. 验证在 Writing 态继续推入数据只触发一次 requeued=true 并入队一次
        let guard = WriteHandleGuard::new(
            &client.writer,
            &client.task_client,
            &client.mem_pool,
            task_id,
            0,
        );
        let idx = guard.index();
        unsafe {
            (&mut *client.writer.handles.get()).handlers[idx].state =
                HandleState::Writing { requeued: false };
        }
        for _ in 0..2 {
            let mut b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
            b.extend_from_slice(&[0xABu8; 4096]);
            unsafe {
                push_buffer_and_maybe_wake(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.mem_pool,
                    idx,
                    b,
                )
                .unwrap()
            };
        }
        unsafe {
            let hc = &*client.writer.handles.get();
            let ch = &*client.writer.channel.get();
            assert!(matches!(
                hc.handlers[idx].state,
                HandleState::Writing { requeued: true }
            ));
            assert_eq!(ch.flush_quene.len(), 1, "Writing 期间重入队只能触发一次");
        }

        // 2. 验证在 flush_and_close 等待在途写入（Closing 态）期间被外部取消 Drop 时，
        //    状态必须切为 Aborted 而不会因为提前 self.closed=true 导致槽位泄漏
        {
            let mut flush_fut = pin!(guard.flush_and_close());
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            assert!(matches!(flush_fut.as_mut().poll(&mut cx), Poll::Pending));
            unsafe {
                let hc = &*client.writer.handles.get();
                assert!(matches!(
                    hc.handlers[idx].state,
                    HandleState::Closing(Some(_))
                ));
            }
            // 直接 Drop flush_fut 模拟外部取消
        }
        unsafe {
            let hc = &mut *client.writer.handles.get();
            assert!(
                matches!(hc.handlers[idx].state, HandleState::Aborted),
                "Closing 态被取消 Drop 后必须转为 Aborted 交由后台清理"
            );
            // 模拟后台写完后清理 Aborted 句柄并回收残留缓冲
            let dead = hc.handlers.remove(idx);
            hc.total_len = hc.total_len.saturating_sub(dead.total_len);
            (&mut *client.mem_pool.get()).extend_write_bufs(dead.vector_iobuf);
        }

        // 3. 验证 Failed 态推入新缓冲时返回错误、清空既有积压缓冲并切入终态 Poisoned（不再落盘）
        let guard2 = WriteHandleGuard::new(
            &client.writer,
            &client.task_client,
            &client.mem_pool,
            task_id,
            0,
        );
        let idx2 = guard2.index();
        let mut stale = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
        stale.extend_from_slice(&[0xEEu8; 4096]);
        unsafe {
            push_buffer_and_maybe_wake(
                &client.writer.handles,
                &client.writer.channel,
                &client.mem_pool,
                idx2,
                stale,
            )
            .unwrap();
            (&mut *client.writer.handles.get()).handlers[idx2].state =
                HandleState::Failed(std::io::Error::other("mock disk error"));
        }
        let mut b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
        b.extend_from_slice(&[0xCDu8; 4096]);
        let err = unsafe {
            push_buffer_and_maybe_wake(
                &client.writer.handles,
                &client.writer.channel,
                &client.mem_pool,
                idx2,
                b,
            )
        }
        .unwrap_err();
        assert_eq!(err.to_string(), "mock disk error");
        unsafe {
            let hc = &*client.writer.handles.get();
            assert!(matches!(hc.handlers[idx2].state, HandleState::Poisoned));
            assert_eq!(hc.handlers[idx2].total_len, 0);
            assert!(hc.handlers[idx2].vector_iobuf.is_empty());
        }
        // Poisoned 态下再次推入必须拒绝，flush_and_close 不得再写出任何字节
        let mut b2 = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
        b2.extend_from_slice(&[0xEFu8; 4096]);
        assert!(
            unsafe {
                push_buffer_and_maybe_wake(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.mem_pool,
                    idx2,
                    b2,
                )
            }
            .is_err()
        );
        guard2.flush_and_close().await.unwrap();

        let idle = unsafe { (&*client.mem_pool.get()).idle_count() };
        assert!(idle >= 8, "期望所有池化缓冲均已归还，当前空闲数: {idle}");
        drop(file);
        unsafe { (&mut *client.task_client.get()).remove(task_id) };
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[compio::test]
    async fn writer_routes_multiple_task_ids_to_distinct_files_and_handles_missing_task() {
        let path_a = std::env::temp_dir().join(format!(
            "dtool_write_task_a_{}.bin",
            std::process::id()
        ));
        let path_b = std::env::temp_dir().join(format!(
            "dtool_write_task_b_{}.bin",
            std::process::id()
        ));
        let file_a = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(&path_a)
            .await
            .unwrap();
        let file_b = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(&path_b)
            .await
            .unwrap();

        let client = make_test_client_inner(8, 4096, 4096);
        let task_a = insert_test_task(&client, file_a.clone());
        let task_b = insert_test_task(&client, file_b.clone());

        let writer_fut = execute_forever(Rc::clone(&client));

        futures::future::join(writer_fut, async {
            let guard_a = WriteHandleGuard::new(
                &client.writer,
                &client.task_client,
                &client.mem_pool,
                task_a,
                0,
            );
            let guard_b = WriteHandleGuard::new(
                &client.writer,
                &client.task_client,
                &client.mem_pool,
                task_b,
                0,
            );

            let mut ba = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
            ba.extend_from_slice(&[0x1Au8; 4096]);
            unsafe {
                push_buffer_and_maybe_wake(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.mem_pool,
                    guard_a.index(),
                    ba,
                )
                .unwrap()
            };

            let mut bb = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
            bb.extend_from_slice(&[0x2Bu8; 4096]);
            unsafe {
                push_buffer_and_maybe_wake(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.mem_pool,
                    guard_b.index(),
                    bb,
                )
                .unwrap()
            };

            guard_a.flush_and_close().await.unwrap();
            guard_b.flush_and_close().await.unwrap();

            // 1. 验证无效 TaskId 在后台刷盘路径（触发 flush_quene）下安全标记 Failed(NotFound) 且不泄漏缓冲
            let guard_missing_bg = WriteHandleGuard::new(
                &client.writer,
                &client.task_client,
                &client.mem_pool,
                9998,
                0,
            );
            let mut bm_bg = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
            bm_bg.extend_from_slice(&[0xEEu8; 4096]);
            unsafe {
                push_buffer_and_maybe_wake(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.mem_pool,
                    guard_missing_bg.index(),
                    bm_bg,
                )
                .unwrap()
            };
            // 主动让出一次调度以驱动后台 `execute_forever` 消费队列中的无效 TaskId
            compio::time::sleep(Duration::from_millis(10)).await;
            let err_bg = guard_missing_bg.flush_and_close().await.unwrap_err();
            assert_eq!(err_bg.kind(), std::io::ErrorKind::NotFound);

            // 2. 验证无效 TaskId 在收尾直刷路径（未达刷盘阈值，不经 flush_quene）下安全返回 NotFound 且不泄漏缓冲
            let guard_missing_direct = WriteHandleGuard::new(
                &client.writer,
                &client.task_client,
                &client.mem_pool,
                9999,
                0,
            );
            let mut bm_direct = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
            bm_direct.extend_from_slice(&[0xDDu8; 1024]);
            unsafe {
                push_buffer_and_maybe_wake(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.mem_pool,
                    guard_missing_direct.index(),
                    bm_direct,
                )
                .unwrap()
            };
            let err_direct = guard_missing_direct.flush_and_close().await.unwrap_err();
            assert_eq!(err_direct.kind(), std::io::ErrorKind::NotFound);

            unsafe { (&mut *client.writer.channel.get()).request_shutdown() };
        })
        .await;

        file_a.sync_all().await.unwrap();
        file_b.sync_all().await.unwrap();
        drop(file_a);
        drop(file_b);
        unsafe {
            let slab = &mut *client.task_client.get();
            slab.remove(task_a);
            slab.remove(task_b);
        }

        assert_eq!(std::fs::read(&path_a).unwrap(), vec![0x1Au8; 4096]);
        assert_eq!(std::fs::read(&path_b).unwrap(), vec![0x2Bu8; 4096]);
        let idle = unsafe { (&*client.mem_pool.get()).idle_count() };
        assert!(idle >= 8, "期望所有池化缓冲均已归还，当前空闲数: {idle}");

        let _ = std::fs::remove_file(&path_a);
        let _ = std::fs::remove_file(&path_b);
    }

    #[compio::test]
    async fn dropping_client_wakes_and_exits_writer_future() {
        let (client, writer_fut) = Client::with_defaults();
        // `writer_fut` 仍持有 `Rc<ClientInner>`，释放外部 `Client` 句柄必须触发 shutdown 唤醒写入协程退出
        drop(client);
        compio::time::timeout(Duration::from_secs(2), writer_fut)
            .await
            .expect("释放 Client 后集中式写入协程必须在超时前优雅退出");
    }

    #[compio::test]
    async fn direct_io_aligned_pages_and_partial_tail_write_and_recycle() {
        use crate::page_alloc::io_vector::WriteBuf;

        let tmp_path = std::env::temp_dir().join(format!(
            "dtool_direct_io_writer_test_{}.bin",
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
        // 总长 = 8192 (两整页) + 4096 (前缀整页) + 777 (非 4KB 尾块) = 13065 字节
        let total_size = 8192 + 4096 + 777;
        file.set_len(total_size as u64).await.unwrap();

        #[cfg(windows)]
        let direct_file = OpenOptions::new()
            .write(true)
            .custom_flags(0x2000_0000)
            .open(&tmp_path)
            .await
            .ok();
        #[cfg(target_os = "linux")]
        let direct_file = {
            #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
            const O_DIRECT: i32 = 0x10000;
            #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
            const O_DIRECT: i32 = 0x4000;
            OpenOptions::new()
                .write(true)
                .custom_flags(O_DIRECT)
                .open(&tmp_path)
                .await
                .ok()
        };
        #[cfg(not(any(windows, target_os = "linux")))]
        let direct_file: Option<File> = None;

        let client = make_test_client_inner(4, 8192, 8192);
        let uri: Uri = "https://127.0.0.1/direct.bin".parse().unwrap();
        let task = Task::new(
            0,
            uri.clone(),
            uri,
            None,
            None,
            Some(total_size as u64),
            None,
            file.clone(),
            ConnectType::SingleConnect(0),
        )
        .with_direct_file(direct_file);
        let task_id = unsafe { (&mut *client.task_client.get()).insert(task) };

        let writer_fut = execute_forever(Rc::clone(&client));
        let part1: Vec<u8> = (0..8192usize).map(|i| ((i * 7) & 0xFF) as u8).collect();
        let part2: Vec<u8> = (0..(4096 + 777)).map(|i| ((i * 13 + 3) & 0xFF) as u8).collect();

        futures::future::join(writer_fut, async {
            let guard = WriteHandleGuard::new(
                &client.writer,
                &client.task_client,
                &client.mem_pool,
                task_id,
                0,
            );

            // 1. 满 8192B 的 4KB 对齐页 -> 触发 Direct I/O 批量分支
            let mut p1 = unsafe { (&mut *client.mem_pool.get()).aligned_page_with_capacity(8192) };
            assert!(p1.try_extend_from_slice(&part1));
            unsafe {
                push_buffer_and_maybe_wake(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.mem_pool,
                    guard.index(),
                    WriteBuf::Aligned(p1),
                )
                .unwrap();
            }

            // 2. 4096B 整页前缀 + 777B 尾块的 4KB 对齐页 -> 触发前缀 Direct I/O + 尾块普通写入拆分分支
            let mut p2 = unsafe { (&mut *client.mem_pool.get()).aligned_page_with_capacity(8192) };
            assert!(p2.try_extend_from_slice(&part2));
            unsafe {
                push_buffer_and_maybe_wake(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.mem_pool,
                    guard.index(),
                    WriteBuf::Aligned(p2),
                )
                .unwrap();
            }

            guard.flush_and_close().await.unwrap();
            unsafe { (&mut *client.writer.channel.get()).request_shutdown() };
        })
        .await;

        file.sync_all().await.unwrap();
        drop(file);
        unsafe { (&mut *client.task_client.get()).remove(task_id) };

        let aligned_idle = unsafe { (&*client.mem_pool.get()).aligned_idle_count() };
        assert!(
            aligned_idle >= 1,
            "所有 4KB 对齐页落盘后必须归还 MemPool::aligned_pages，当前空闲数: {aligned_idle}"
        );

        let on_disk = std::fs::read(&tmp_path).unwrap();
        let mut expected = Vec::with_capacity(total_size);
        expected.extend_from_slice(&part1);
        expected.extend_from_slice(&part2);
        assert_eq!(on_disk, expected);

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[compio::test]
    async fn push_buf_backpressure_yields_and_unblocks_when_writer_drains() {
        use crate::write_client::handle_client::{PushHint, push_buffer_with_hint};

        let tmp_path = std::env::temp_dir().join(format!(
            "dtool_write_backpressure_test_{}.bin",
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

        // 刷盘阈值 8 KiB（2 块 4 KiB），集中缓冲区软上限 16 KiB（4 块 4 KiB）
        let client = make_test_client_inner_with_limit(4, 4096, 8192, 16384);
        let task_id = insert_test_task(&client, file.clone());

        // 1. 同步校验 PushHint 跃迁：Continue -> Yield -> Continue -> Backpressure -> Backpressure
        //    同时校验软上限语义：即使已达到软上限，第 5 块仍先 push 进缓冲区
        let g_hint = WriteHandleGuard::new(
            &client.writer,
            &client.task_client,
            &client.mem_pool,
            task_id,
            0,
        );
        let mut hints = Vec::new();
        for _ in 0..5 {
            let mut b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
            b.extend_from_slice(&[0x42u8; 4096]);
            let h = unsafe {
                push_buffer_with_hint(
                    &client.writer.handles,
                    &client.writer.channel,
                    &client.mem_pool,
                    g_hint.index(),
                    b,
                )
                .unwrap()
            };
            hints.push(h);
        }
        assert_eq!(
            hints,
            vec![
                PushHint::Continue,
                PushHint::Yield,
                PushHint::Continue,
                PushHint::Backpressure,
                PushHint::Backpressure,
            ]
        );
        let buffered = unsafe { (&*client.writer.handles.get()).total_buffered_len() };
        assert_eq!(
            buffered,
            5 * 4096,
            "软上限下达到上限时也必须先 push 进集中缓冲区"
        );
        g_hint.abort_and_close().await;

        // 2. 端到端异步校验：通过 WriteHandleGuard::push_buf 连续写入 64 KiB 触发多次 Yield / Backpressure，
        //    与后台 execute_forever 协同完成落盘且无死锁、无缓冲泄漏
        let writer_fut = execute_forever(Rc::clone(&client));
        futures::future::join(writer_fut, async {
            let guard = WriteHandleGuard::new(
                &client.writer,
                &client.task_client,
                &client.mem_pool,
                task_id,
                0,
            );
            for i in 0..16u8 {
                let mut b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
                b.extend_from_slice(&[i; 4096]);
                guard.push_buf(b).await.unwrap();
            }
            guard.flush_and_close().await.unwrap();
            unsafe { (&mut *client.writer.channel.get()).request_shutdown() };
        })
        .await;

        file.sync_all().await.unwrap();
        drop(file);
        unsafe { (&mut *client.task_client.get()).remove(task_id) };

        let on_disk = std::fs::read(&tmp_path).unwrap();
        assert_eq!(on_disk.len(), 64 * 1024);
        for i in 0..16usize {
            assert_eq!(on_disk[i * 4096], i as u8);
        }
        let idle = unsafe { (&*client.mem_pool.get()).idle_count() };
        assert!(idle >= 4, "所有缓冲必须归还，当前空闲数: {idle}");
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[compio::test]
    async fn centralized_soft_limit_parks_multiple_handles_and_writer_wakes_all_when_below_limit() {
        use std::future::Future;
        use std::pin::pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll, Wake, Waker};

        struct CountWaker(AtomicUsize);
        impl Wake for CountWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let tmp_path = std::env::temp_dir().join(format!(
            "dtool_central_backpressure_multi_{}.bin",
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

        // 单句柄刷盘阈值故意大于集中软上限（32 KiB > 12 KiB），验证多句柄总积压共享同一个软上限
        let client = make_test_client_inner_with_limit(8, 4096, 32768, 12288);
        let task_id = insert_test_task(&client, file.clone());

        let g0 = WriteHandleGuard::new(&client.writer, &client.task_client, &client.mem_pool, task_id, 0);
        let g1 = WriteHandleGuard::new(&client.writer, &client.task_client, &client.mem_pool, task_id, 8192);

        // 先向两个句柄各推入 4 KiB，总计 8 KiB < 12 KiB，均不触发背压
        let mut b0a = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
        b0a.extend_from_slice(&[0x11u8; 4096]);
        g0.push_buf(b0a).await.unwrap();

        let mut b1a = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
        b1a.extend_from_slice(&[0x33u8; 4096]);
        g1.push_buf(b1a).await.unwrap();
        assert_eq!(unsafe { (&*client.writer.handles.get()).total_buffered_len() }, 8192);

        // 句柄 0 与句柄 1 各自推入 4 KiB 触及/超过软上限并挂起，后台写入端消费至低于上限后顺便唤醒两者
        {
            let mut b0b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
            b0b.extend_from_slice(&[0x22u8; 4096]);
            let mut fut0 = pin!(g0.push_buf(b0b));
            let w0_counter = Arc::new(CountWaker(AtomicUsize::new(0)));
            let w0 = Waker::from(Arc::clone(&w0_counter));
            let mut cx0 = Context::from_waker(&w0);
            assert!(matches!(fut0.as_mut().poll(&mut cx0), Poll::Pending));
            unsafe {
                let hc = &*client.writer.handles.get();
                assert_eq!(hc.total_buffered_len(), 12288, "句柄 0 达到软上限时必须先 push 进缓");
                assert!(hc.handlers[g0.index()].backpressure_waker.is_some());
            }

            let mut b1b = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
            b1b.extend_from_slice(&[0x44u8; 4096]);
            let mut fut1 = pin!(g1.push_buf(b1b));
            let w1_counter = Arc::new(CountWaker(AtomicUsize::new(0)));
            let w1 = Waker::from(Arc::clone(&w1_counter));
            let mut cx1 = Context::from_waker(&w1);
            assert!(matches!(fut1.as_mut().poll(&mut cx1), Poll::Pending));
            unsafe {
                let hc = &*client.writer.handles.get();
                assert_eq!(hc.total_buffered_len(), 16384, "句柄 1 超过软上限时也必须先 push 进缓");
                assert!(hc.handlers[g1.index()].backpressure_waker.is_some());
            }

            // 启动后台文件写入端：取走批次使集中缓冲区低于 12 KiB 后，在轮询时顺便唤醒全部挂起的句柄
            let writer_fut = execute_forever(Rc::clone(&client));
            futures::future::join(writer_fut, async {
                // 先让后台写入协程至少消费一批数据并检查两个测试 Waker 已被顺便唤醒
                compio::time::sleep(Duration::from_millis(10)).await;
                assert!(
                    w0_counter.0.load(Ordering::Relaxed) >= 1,
                    "缓冲区低于上限后文件写入端必须唤醒句柄 0 的 backpressure_waker"
                );
                assert!(
                    w1_counter.0.load(Ordering::Relaxed) >= 1,
                    "缓冲区低于上限后文件写入端必须唤醒句柄 1 的 backpressure_waker"
                );

                fut0.await.unwrap();
                fut1.await.unwrap();
                unsafe { (&mut *client.writer.channel.get()).request_shutdown() };
            })
            .await;
        }

        g0.flush_and_close().await.unwrap();
        g1.flush_and_close().await.unwrap();

        file.sync_all().await.unwrap();
        drop(file);
        unsafe { (&mut *client.task_client.get()).remove(task_id) };

        let on_disk = std::fs::read(&tmp_path).unwrap();
        assert_eq!(on_disk.len(), 16384);
        assert_eq!(&on_disk[0..4096], &[0x11u8; 4096]);
        assert_eq!(&on_disk[4096..8192], &[0x22u8; 4096]);
        assert_eq!(&on_disk[8192..12288], &[0x33u8; 4096]);
        assert_eq!(&on_disk[12288..16384], &[0x44u8; 4096]);

        let idle = unsafe { (&*client.mem_pool.get()).idle_count() };
        assert!(idle >= 8, "所有缓冲必须归还，当前空闲数: {idle}");
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[compio::test]
    async fn backpressure_recovers_on_idle_handles_and_guard_drop() {
        use std::future::Future;
        use std::pin::pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll, Wake, Waker};

        struct CountWaker(AtomicUsize);
        impl Wake for CountWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let tmp_path = std::env::temp_dir().join(format!(
            "dtool_backpressure_drop_idle_{}.bin",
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

        let client = make_test_client_inner_with_limit(8, 4096, 32768, 8192);
        let task_id = insert_test_task(&client, file.clone());

        // 1. 句柄 A 持有 4 KiB (Idle)，句柄 B 推入 4 KiB 触及 8 KiB 软上限并挂起；
        //    丢弃句柄 A 释放其缓冲后，集中积压降回 4 KiB < 8 KiB，必须立即唤醒句柄 B
        let g_a = WriteHandleGuard::new(&client.writer, &client.task_client, &client.mem_pool, task_id, 0);
        let g_b = WriteHandleGuard::new(&client.writer, &client.task_client, &client.mem_pool, task_id, 4096);

        let mut ba = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
        ba.extend_from_slice(&[0xAAu8; 4096]);
        g_a.push_buf(ba).await.unwrap();

        {
            let mut bb = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
            bb.extend_from_slice(&[0xBBu8; 4096]);
            let mut fut_b = pin!(g_b.push_buf(bb));
            let wb_counter = Arc::new(CountWaker(AtomicUsize::new(0)));
            let wb = Waker::from(Arc::clone(&wb_counter));
            let mut cxb = Context::from_waker(&wb);
            assert!(matches!(fut_b.as_mut().poll(&mut cxb), Poll::Pending));

            drop(g_a);
            assert!(
                wb_counter.0.load(Ordering::Relaxed) >= 1,
                "句柄 A Drop 使集中缓冲区低于软上限后必须唤醒挂起的句柄 B"
            );
            assert!(matches!(fut_b.as_mut().poll(&mut cxb), Poll::Ready(Ok(()))));
        }
        g_b.abort_and_close().await;

        // 2. 验证 Idle 兜底刷盘：即使通过底层 HandleClient::push_buffer 直接塞满 8 KiB（未入队 flush_quene），
        //    后台写入端轮询时也能主动刷出 Idle 句柄并唤醒因背压挂起的新句柄，杜绝死锁
        let g_idle = WriteHandleGuard::new(&client.writer, &client.task_client, &client.mem_pool, task_id, 0);
        unsafe {
            let hc = &mut *client.writer.handles.get();
            for _ in 0..2 {
                let mut b = (&mut *client.mem_pool.get()).new_buffer();
                b.extend_from_slice(&[0x77u8; 4096]);
                hc.push_buffer(g_idle.index(), b).unwrap();
            }
            // 清空队列模拟极端场景，再手动唤醒后台写入协程
            (&mut *client.writer.channel.get()).flush_quene.clear();
        }

        let writer_fut = execute_forever(Rc::clone(&client));
        compio::time::timeout(
            Duration::from_secs(2),
            futures::future::join(writer_fut, async {
                let g_waiter = WriteHandleGuard::new(
                    &client.writer,
                    &client.task_client,
                    &client.mem_pool,
                    task_id,
                    8192,
                );
                let mut bw = unsafe { (&mut *client.mem_pool.get()).new_buffer() };
                bw.extend_from_slice(&[0x88u8; 4096]);
                g_waiter.push_buf(bw).await.unwrap();
                g_waiter.flush_and_close().await.unwrap();
                g_idle.flush_and_close().await.unwrap();
                unsafe { (&mut *client.writer.channel.get()).request_shutdown() };
            }),
        )
        .await
        .expect("Idle 句柄兜底刷盘机制必须解除集中缓冲背压，绝不死锁");

        file.sync_all().await.unwrap();
        drop(file);
        unsafe { (&mut *client.task_client.get()).remove(task_id) };

        let on_disk = std::fs::read(&tmp_path).unwrap();
        assert_eq!(on_disk.len(), 12288);
        assert_eq!(&on_disk[0..8192], &[0x77u8; 8192]);
        assert_eq!(&on_disk[8192..12288], &[0x88u8; 4096]);

        let idle = unsafe { (&*client.mem_pool.get()).idle_count() };
        assert!(idle >= 8, "所有缓冲必须归还，当前空闲数: {idle}");
        let _ = std::fs::remove_file(&tmp_path);
    }
}
